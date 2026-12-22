use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    extract::{OriginalUri, State},
    http::{HeaderMap, Method, StatusCode},
    response::IntoResponse,
    routing::any,
    Json, Router,
};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use ws_jira::{
    config::Config, project_of, router, verify_signature, Integration, Jira, Workspaces,
};

const AGENT: &str = "agent-account";

fn raw_config() -> Value {
    json!({
        "site": "acme.atlassian.net",
        "user": "agent@acme.com",
        "token": {"env": "JIRA_TOKEN"},
        "webhookSecret": {"env": "JIRA_WEBHOOK_SECRET"},
        "projects": [{"project": "PROJ", "namespace": "acme-app"}]
    })
}

fn config(value: Value) -> Config {
    Config::parse(&value.to_string()).unwrap()
}

#[test]
fn configuration_defaults_overrides_and_validation() {
    let cfg = config(raw_config());
    let project = cfg.project("PROJ").unwrap();
    assert!(cfg.project("proj").is_none());
    assert_eq!(project.instructions(None), "Use the playbook skill.");

    let mut raw = raw_config();
    raw["instructions"] = json!("global");
    let cfg = config(raw.clone());
    let project = cfg.project("PROJ").unwrap();
    assert_eq!(project.instructions(cfg.instructions.as_deref()), "global");
    raw["projects"][0]["instructions"] = json!("mine");
    let cfg = config(raw.clone());
    let project = cfg.project("PROJ").unwrap();
    assert_eq!(project.instructions(cfg.instructions.as_deref()), "mine");

    assert!(cfg
        .token
        .resolve(&|_| None)
        .unwrap_err()
        .to_string()
        .contains("JIRA_TOKEN"));
    assert!(cfg.token.resolve(&|_| Some(" ".into())).is_err());

    for (pointer, value) in [
        ("/site", json!("https://acme.atlassian.net")),
        ("/site", json!("acme")),
        ("/site", json!("acme.atlassian.net/")),
        ("/user", json!(" ")),
        ("/projects/0/project", json!("proj")),
        ("/projects/0/project", json!("1PROJ")),
        ("/projects/0/namespace", json!("UPPER")),
        ("/projects/0/instructions", json!("x".repeat(100_001))),
    ] {
        let mut invalid = raw_config();
        invalid["projects"][0]["instructions"] = json!("ok");
        *invalid.pointer_mut(pointer).unwrap() = value;
        assert!(Config::parse(&invalid.to_string()).is_err(), "{pointer}");
    }
    let mut duplicate = raw_config();
    duplicate["projects"]
        .as_array_mut()
        .unwrap()
        .push(json!({"project": "PROJ", "namespace": "other"}));
    assert!(Config::parse(&duplicate.to_string()).is_err());
    let mut empty = raw_config();
    empty["projects"] = json!([]);
    assert!(Config::parse(&empty.to_string()).is_err());
    let mut unknown = raw_config();
    unknown["unknown"] = json!(true);
    assert!(Config::parse(&unknown.to_string()).is_err());
    assert!(Workspaces::new("file:///work", None).is_err());
    assert!(Jira::new("https://user@acme.atlassian.net").is_err());
}

#[test]
fn configuration_rejects_removed_start_settings() {
    for pointer in ["", "/projects/0"] {
        let mut raw = raw_config();
        raw.pointer_mut(pointer).unwrap()["start"] = json!({"assignee": true, "label": "agent"});
        assert!(Config::parse(&raw.to_string()).is_err(), "{pointer}");
    }
}

#[test]
fn issue_keys_map_to_projects() {
    assert_eq!(project_of("PROJ-123"), Some("PROJ"));
    assert_eq!(project_of("MY_APP2-7"), Some("MY_APP2"));
    for key in [
        "proj-1", "PROJ", "PROJ-", "PROJ-0", "PROJ-01", "PROJ-1a", "-1", "PROJ-1-2",
    ] {
        assert_eq!(project_of(key), None, "{key}");
    }
}

fn signature(body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(b"secret").unwrap();
    mac.update(body);
    format!("sha256={}", hex::encode(mac.finalize().into_bytes()))
}

#[test]
fn signature_authenticates_exact_raw_bytes() {
    let body = b"{ \"webhookEvent\": \"jira:issue_created\" }\n";
    let sig = signature(body);
    assert!(verify_signature(b"secret", &sig, body).is_ok());
    assert!(verify_signature(b"secret", &sig, b"{}").is_err());
    assert!(verify_signature(b"wrong", &sig, body).is_err());
    for invalid in ["", "sha1=ab", "sha256=zz", &sig[7..]] {
        assert!(verify_signature(b"secret", invalid, body).is_err());
    }
}

#[derive(Clone, Debug)]
struct Call {
    method: Method,
    path: String,
    headers: HeaderMap,
    body: Value,
}

type Handler = dyn Fn(&Call) -> (StatusCode, Value) + Send + Sync;

struct Mock {
    calls: Mutex<Vec<Call>>,
    handler: Box<Handler>,
}

async fn mock(
    State(mock): State<Arc<Mock>>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    body: Bytes,
) -> impl IntoResponse {
    let call = Call {
        method,
        path: uri.path().to_string(),
        headers,
        body: if body.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&body).unwrap()
        },
    };
    let response = (mock.handler)(&call);
    mock.calls.lock().unwrap().push(call);
    (response.0, Json(response.1))
}

struct Server {
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn server(app: Router) -> Server {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server { url, task }
}

async fn upstream(
    handler: impl Fn(&Call) -> (StatusCode, Value) + Send + Sync + 'static,
) -> (Server, Arc<Mock>) {
    let state = Arc::new(Mock {
        calls: Mutex::new(Vec::new()),
        handler: Box::new(handler),
    });
    let app = Router::new().fallback(any(mock)).with_state(state.clone());
    (server(app).await, state)
}

fn created(_: &Call) -> (StatusCode, Value) {
    (StatusCode::CREATED, json!({}))
}

fn integration(base: &str, cfg: Config) -> Integration {
    Integration {
        config: cfg,
        account_id: AGENT.into(),
        workspaces: Workspaces::new(base, Some("service-token".into())).unwrap(),
        webhook_secret: "secret".into(),
    }
}

fn issue(event: &str, assignee: Option<&str>, labels: &[&str]) -> Value {
    json!({
        "webhookEvent": event,
        "user": {"accountId": "human", "displayName": "Ada", "emailAddress": "ada@acme.com"},
        "issue": {
            "key": "PROJ-123",
            "fields": {
                "summary": "Fix login",
                "description": "Login fails on Safari.",
                "status": {"name": "To Do", "statusCategory": {"key": "new"}},
                "assignee": assignee.map(|a| json!({"accountId": a, "displayName": "Agent"})),
                "labels": labels,
                "project": {"key": "PROJ"},
                "customfield_10001": "internal"
            }
        }
    })
}

fn updated(assignee: Option<&str>, labels: &[&str], field: &str) -> Value {
    let mut payload = issue("jira:issue_updated", assignee, labels);
    payload["changelog"] = json!({"items": [{"field": field, "fromString": "a", "toString": "b"}]});
    payload
}

const WORKSPACE: &str = "/api/v1/namespaces/acme-app/workspaces/jira:PROJ-123";

#[tokio::test]
async fn issue_creates_its_workspace_with_a_trimmed_payload() {
    let (api, state) = upstream(created).await;
    let adapter = integration(&api.url, config(raw_config()));
    adapter
        .deliver("d-1", &issue("jira:issue_created", Some(AGENT), &[]))
        .await
        .unwrap();
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].method, Method::POST);
    assert_eq!(calls[0].path, WORKSPACE);
    assert_eq!(
        calls[0].body,
        json!({"instructions": "Use the playbook skill."})
    );
    assert_eq!(calls[1].path, format!("{WORKSPACE}/messages"));
    assert_eq!(calls[1].body["idempotencyKey"], "d-1");
    assert_eq!(calls[1].headers["authorization"], "Bearer service-token");
    let text = calls[1].body["text"].as_str().unwrap();
    assert!(text.starts_with("Jira event: jira:issue_created\nIssue: PROJ-123 (https://acme.atlassian.net/browse/PROJ-123)"));
    assert!(text.contains("WORKSPACE_BRANCH"));
    assert!(text.contains("\"summary\":\"Fix login\""));
    assert!(text.contains("\"description\":\"Login fails on Safari.\""));
    assert!(text.contains("\"by\":\"Ada\""));
    for private in [AGENT, "human", "ada@acme.com", "customfield", "internal"] {
        assert!(!text.contains(private), "{private}");
    }
}

#[tokio::test]
async fn issues_create_workspaces_regardless_of_assignee_or_labels() {
    let mut raw = raw_config();
    raw["instructions"] = json!("global");
    raw["projects"][0]["instructions"] = json!("project instructions");
    let (api, state) = upstream(created).await;
    let adapter = integration(&api.url, config(raw));
    for (assignee, labels) in [
        (None, vec![]),
        (Some("human"), vec![]),
        (Some(AGENT), vec!["other"]),
    ] {
        adapter
            .deliver("d-1", &issue("jira:issue_created", assignee, &labels))
            .await
            .unwrap();
    }
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 6);
    for pair in calls.as_chunks::<2>().0 {
        assert_eq!(pair[0].path, WORKSPACE);
        assert_eq!(
            pair[0].body,
            json!({"instructions": "project instructions"})
        );
        assert_eq!(pair[1].path, format!("{WORKSPACE}/messages"));
    }
}

#[tokio::test]
async fn relevant_updates_create_workspaces_without_assignment_or_labels() {
    let (api, state) = upstream(created).await;
    let adapter = integration(&api.url, config(raw_config()));
    for field in [
        "assignee",
        "labels",
        "Status",
        "resolution",
        "summary",
        "description",
    ] {
        adapter
            .deliver("d-1", &updated(None, &[], field))
            .await
            .unwrap();
    }
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 12);
    for pair in calls.as_chunks::<2>().0 {
        assert_eq!(pair[0].path, WORKSPACE);
        assert_eq!(pair[1].path, format!("{WORKSPACE}/messages"));
        assert_eq!(pair[1].body["idempotencyKey"], "d-1");
    }
    let text = calls.last().unwrap().body["text"].as_str().unwrap();
    assert!(text.contains("\"changes\":[{\"field\":\"description\",\"from\":\"a\",\"to\":\"b\"}]"));
}

#[tokio::test]
async fn comments_create_workspaces_but_noise_and_own_events_are_ignored() {
    let (api, state) = upstream(created).await;
    let adapter = integration(&api.url, config(raw_config()));
    let mut comment = issue("comment_created", None, &[]);
    comment["comment"] = json!({"author": {"accountId": "human", "displayName": "Ada"}, "body": "Use the new endpoint."});
    adapter.deliver("d-1", &comment).await.unwrap();
    {
        let calls = state.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].path, WORKSPACE);
        assert_eq!(calls[1].path, format!("{WORKSPACE}/messages"));
        assert!(calls[1].body["text"]
            .as_str()
            .unwrap()
            .contains("\"comment\":{\"author\":\"Ada\",\"body\":\"Use the new endpoint.\"}"));
    }
    let mut own_comment = comment.clone();
    own_comment["comment"]["author"]["accountId"] = json!(AGENT);
    let mut own_update = updated(Some(AGENT), &[], "status");
    own_update["user"]["accountId"] = json!(AGENT);
    let mut own_issue = issue("jira:issue_created", None, &[]);
    own_issue["user"]["accountId"] = json!(AGENT);
    let mut other_project = issue("jira:issue_created", Some(AGENT), &[]);
    other_project["issue"]["key"] = json!("OTHER-1");
    for payload in [
        own_comment,
        own_update,
        own_issue,
        other_project,
        updated(Some(AGENT), &[], "Rank"),
        updated(Some(AGENT), &[], "Sprint"),
        issue("jira:issue_updated", None, &[]),
        {
            let mut payload = updated(None, &[], "summary");
            payload["changelog"]["items"] = json!([]);
            payload
        },
        issue("jira:issue_deleted", Some(AGENT), &[]),
        issue("comment_updated", Some(AGENT), &[]),
        json!({"webhookEvent": "jira:issue_created"}),
        json!({"webhookEvent": "jira:issue_created", "issue": {"key": "bad"}}),
    ] {
        adapter.deliver("ignored", &payload).await.unwrap();
    }
    assert_eq!(state.calls.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn existing_workspaces_deliver_or_drop_terminated_messages_but_missing_is_an_error() {
    for status in [
        StatusCode::CREATED,
        StatusCode::CONFLICT,
        StatusCode::NOT_FOUND,
    ] {
        let (api, state) = upstream(move |call| {
            if call.path.ends_with("/messages") {
                (status, json!({}))
            } else {
                (StatusCode::CONFLICT, json!({}))
            }
        })
        .await;
        let result = integration(&api.url, config(raw_config()))
            .deliver("d-1", &updated(Some("human"), &[], "description"))
            .await;
        assert_eq!(result.is_ok(), status != StatusCode::NOT_FOUND);
        let calls = state.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].path, WORKSPACE);
        assert_eq!(calls[1].path, format!("{WORKSPACE}/messages"));
    }
}

#[tokio::test]
async fn webhook_endpoint_checks_signature_and_uses_the_delivery_id() {
    let (api, state) = upstream(created).await;
    let adapter = server(router(integration(&api.url, config(raw_config())))).await;
    let body = issue("jira:issue_created", Some(AGENT), &[]).to_string();
    let http = reqwest::Client::new();
    let post = |sig: Option<String>, id: Option<&str>| {
        let mut request = http
            .post(format!("{}/webhook", adapter.url))
            .body(body.clone());
        if let Some(sig) = sig {
            request = request.header("x-hub-signature", sig);
        }
        if let Some(id) = id {
            request = request.header("x-atlassian-webhook-identifier", id);
        }
        request.send()
    };
    assert_eq!(post(None, Some("1")).await.unwrap().status(), 401);
    assert_eq!(
        post(Some(signature(b"other")), Some("1"))
            .await
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        post(Some(signature(body.as_bytes())), None)
            .await
            .unwrap()
            .status(),
        400
    );
    assert!(state.calls.lock().unwrap().is_empty());
    assert_eq!(
        post(Some(signature(body.as_bytes())), Some("abc-1"))
            .await
            .unwrap()
            .status(),
        204
    );
    let calls = state.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].body["idempotencyKey"], "jira:abc-1");
}

#[tokio::test]
async fn upstream_failures_are_bad_gateway() {
    let (api, _) = upstream(|_| (StatusCode::INTERNAL_SERVER_ERROR, json!({}))).await;
    let adapter = server(router(integration(&api.url, config(raw_config())))).await;
    let body = issue("jira:issue_created", Some(AGENT), &[]).to_string();
    let response = reqwest::Client::new()
        .post(format!("{}/webhook", adapter.url))
        .header("x-hub-signature", signature(body.as_bytes()))
        .header("x-atlassian-webhook-identifier", "1")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 502);
}

#[tokio::test]
async fn looks_up_the_integration_users_account_id() {
    let (api, state) = upstream(|call| {
        if call.headers.get("authorization").is_some() {
            (StatusCode::OK, json!({"accountId": "agent-account"}))
        } else {
            (StatusCode::UNAUTHORIZED, json!({}))
        }
    })
    .await;
    let jira = Jira::new(&api.url).unwrap();
    assert_eq!(
        jira.account_id("agent@acme.com", "token").await.unwrap(),
        "agent-account"
    );
    {
        let calls = state.calls.lock().unwrap();
        assert_eq!(calls[0].method, Method::GET);
        assert_eq!(calls[0].path, "/rest/api/3/myself");
        // Basic base64("agent@acme.com:token")
        assert_eq!(
            calls[0].headers["authorization"],
            "Basic YWdlbnRAYWNtZS5jb206dG9rZW4="
        );
    }
    let (bad, _) = upstream(|_| (StatusCode::OK, json!({}))).await;
    assert!(Jira::new(&bad.url)
        .unwrap()
        .account_id("a", "b")
        .await
        .is_err());
}
