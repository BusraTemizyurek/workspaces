mod client;
pub mod config;
mod routing;

use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

pub use client::{Jira, Workspaces};
pub use routing::project_of;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub enum Error {
    Config(String),
    Invalid(&'static str),
    Unauthorized,
    TooLarge,
    Upstream(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Config(detail) | Self::Upstream(detail) => f.write_str(detail),
            Self::Invalid(detail) => f.write_str(detail),
            Self::Unauthorized => f.write_str("invalid webhook signature"),
            Self::TooLarge => f.write_str("webhook exceeds Workspaces message text limit"),
        }
    }
}

impl std::error::Error for Error {}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let status = match self {
            Self::Config(_) | Self::Upstream(_) => {
                eprintln!("Jira integration: {self}");
                StatusCode::BAD_GATEWAY
            }
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            Self::TooLarge => StatusCode::PAYLOAD_TOO_LARGE,
        };
        (status, status.canonical_reason().unwrap_or("error")).into_response()
    }
}

pub struct Integration {
    pub config: config::Config,
    /// The integration user's Jira account id: its own events are ignored, and
    /// assigning an issue to it starts the issue.
    pub account_id: String,
    pub workspaces: Workspaces,
    pub webhook_secret: String,
}

pub fn router(integration: Integration) -> Router {
    Router::new()
        .route("/health", get(|| async { StatusCode::OK }))
        .route("/webhook", post(webhook))
        .layer(DefaultBodyLimit::max(512 * 1024))
        .with_state(Arc::new(integration))
}

pub fn verify_signature(secret: &[u8], signature: &str, body: &[u8]) -> Result<()> {
    let signature = signature
        .strip_prefix("sha256=")
        .filter(|s| s.len() == 64)
        .and_then(|s| hex::decode(s).ok())
        .ok_or(Error::Unauthorized)?;
    let mut mac = Hmac::<Sha256>::new_from_slice(secret).map_err(|_| Error::Unauthorized)?;
    mac.update(body);
    mac.verify_slice(&signature)
        .map_err(|_| Error::Unauthorized)
}

fn header<'a>(headers: &'a HeaderMap, name: &'static str) -> Result<&'a str> {
    let mut values = headers.get_all(name).iter();
    let value = values
        .next()
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.trim().is_empty())
        .ok_or(Error::Invalid("missing or invalid webhook header"))?;
    if values.next().is_some() {
        return Err(Error::Invalid("duplicate webhook header"));
    }
    Ok(value)
}

async fn webhook(
    State(integration): State<Arc<Integration>>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<StatusCode> {
    let signature = header(&headers, "x-hub-signature").map_err(|_| Error::Unauthorized)?;
    verify_signature(integration.webhook_secret.as_bytes(), signature, &body)?;
    // Same across retries of one delivery.
    let delivery = header(&headers, "x-atlassian-webhook-identifier")?;
    if delivery.len() > 256 || !delivery.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::Invalid("invalid webhook delivery id"));
    }
    let payload: Value =
        serde_json::from_slice(&body).map_err(|_| Error::Invalid("invalid webhook JSON"))?;
    integration
        .deliver(&format!("jira:{delivery}"), &payload)
        .await?;
    Ok(StatusCode::NO_CONTENT)
}

impl Integration {
    pub async fn deliver(&self, delivery: &str, payload: &Value) -> Result<()> {
        let Some(event) = payload.get("webhookEvent").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(key) = payload.pointer("/issue/key").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(project) = project_of(key).and_then(|p| self.config.project(p)) else {
            return Ok(());
        };
        if routing::actor(event, payload) == Some(self.account_id.as_str()) {
            return Ok(());
        }
        let start = project.start(self.config.start.as_ref());
        let Some(start) = routing::route(event, payload, &start, &self.account_id) else {
            return Ok(());
        };
        let text = format!(
            "Jira event: {event}\nIssue: {key} (https://{site}/browse/{key})\nWork on and push $WORKSPACE_BRANCH (or a branch suffixed with /<suffix>) in each repository you change; use that head branch when opening PRs so later events return to this workspace. Report progress and questions on the Jira issue.\n\n{}",
            serde_json::to_string(&routing::summary(event, payload))
                .map_err(|_| Error::Invalid("invalid event payload"))?,
            site = self.config.site,
        );
        if text.encode_utf16().count() > 100_000 {
            return Err(Error::TooLarge);
        }
        self.workspaces
            .deliver(
                &project.namespace,
                &format!("jira:{key}"),
                start.then(|| project.instructions(self.config.instructions.as_deref())),
                delivery,
                &text,
            )
            .await
    }
}
