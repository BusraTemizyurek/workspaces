use std::time::Duration;

use reqwest::{Client, Method, StatusCode, Url};
use serde_json::{json, Value};

use crate::{Error, Result};

fn client() -> Result<Client> {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| Error::Config("failed to build HTTP client".into()))
}

fn base_url(base: &str) -> Result<Url> {
    let mut url = Url::parse(base).map_err(|_| Error::Config("invalid API URL".into()))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::Config(
            "API URL must be an HTTP(S) base URL without credentials/query/fragment".into(),
        ));
    }
    if !url.path().ends_with('/') {
        url.set_path(&format!("{}/", url.path()));
    }
    Ok(url)
}

fn endpoint(base: &Url, segments: &[&str]) -> Url {
    let mut url = base.clone();
    url.path_segments_mut()
        .expect("validated HTTP URL")
        .pop_if_empty()
        .extend(segments);
    url
}

async fn send(request: reqwest::RequestBuilder, operation: &str) -> Result<reqwest::Response> {
    request
        .send()
        .await
        .map_err(|_| Error::Upstream(format!("{operation}: network request failed")))
}

fn unexpected(operation: &str, status: StatusCode) -> Error {
    Error::Upstream(format!("{operation}: unexpected HTTP {status}"))
}

pub struct Workspaces {
    client: Client,
    base: Url,
    token: Option<String>,
}

impl Workspaces {
    pub fn new(base: &str, token: Option<String>) -> Result<Self> {
        if token.as_ref().is_some_and(|s| s.trim().is_empty()) {
            return Err(Error::Config(
                "WORKSPACES_API_TOKEN must not be empty".into(),
            ));
        }
        Ok(Self {
            client: client()?,
            base: base_url(base)?,
            token,
        })
    }

    fn request(&self, namespace: &str, key: &str, message: bool) -> reqwest::RequestBuilder {
        let mut segments = vec!["api", "v1", "namespaces", namespace, "workspaces", key];
        if message {
            segments.push("messages");
        }
        let request = self
            .client
            .request(Method::POST, endpoint(&self.base, &segments));
        match &self.token {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    /// Creates the workspace first when `start` holds its instructions; a message
    /// for a missing workspace without `start` is dropped.
    pub async fn deliver(
        &self,
        namespace: &str,
        key: &str,
        start: Option<&str>,
        delivery: &str,
        text: &str,
    ) -> Result<()> {
        if let Some(instructions) = start {
            let response = send(
                self.request(namespace, key, false)
                    .json(&json!({"instructions": instructions})),
                "create workspace",
            )
            .await?;
            if !matches!(
                response.status(),
                StatusCode::CREATED | StatusCode::CONFLICT
            ) {
                return Err(unexpected("create workspace", response.status()));
            }
        }
        let response = send(
            self.request(namespace, key, true)
                .json(&json!({"text": text, "idempotencyKey": delivery})),
            "post message",
        )
        .await?;
        match response.status() {
            StatusCode::OK | StatusCode::CREATED | StatusCode::CONFLICT => Ok(()),
            StatusCode::NOT_FOUND if start.is_none() => Ok(()),
            status => Err(unexpected("post message", status)),
        }
    }
}

/// The Jira REST API, used once at startup to look up the integration user.
pub struct Jira {
    client: Client,
    base: Url,
}

impl Jira {
    pub fn new(base: &str) -> Result<Self> {
        Ok(Self {
            client: client()?,
            base: base_url(base)?,
        })
    }

    /// The account id of the user `email` authenticates as.
    pub async fn account_id(&self, email: &str, token: &str) -> Result<String> {
        let response = send(
            self.client
                .get(endpoint(&self.base, &["rest", "api", "3", "myself"]))
                .basic_auth(email, Some(token))
                .header("Accept", "application/json"),
            "Jira API",
        )
        .await?;
        if !response.status().is_success() {
            return Err(unexpected("Jira API", response.status()));
        }
        let me: Value = response
            .json()
            .await
            .map_err(|_| Error::Upstream("Jira API: invalid JSON response".into()))?;
        me.get("accountId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(String::from)
            .ok_or_else(|| Error::Upstream("Jira myself response has no accountId".into()))
    }
}
