use serde_json::{json, Map, Value};

use crate::config::{valid_project_key, Start};

/// Issue changes worth a turn; edits to other fields (rank, sprint, ...) are ignored.
const FIELDS: [&str; 6] = [
    "assignee",
    "labels",
    "status",
    "resolution",
    "summary",
    "description",
];

/// The project key of an issue key such as `PROJ-123`.
pub fn project_of(issue: &str) -> Option<&str> {
    let (project, number) = issue.rsplit_once('-')?;
    (valid_project_key(project)
        && !number.is_empty()
        && number.len() <= 18
        && number.bytes().all(|b| b.is_ascii_digit())
        && !number.starts_with('0'))
    .then_some(project)
}

/// Whether the issue meets its project's start rule.
fn started(issue: &Value, start: &Start, account: &str) -> bool {
    let fields = issue.get("fields");
    let assigned = start.assignee
        && fields
            .and_then(|f| f.pointer("/assignee/accountId"))
            .and_then(Value::as_str)
            == Some(account);
    let labeled = start.label.as_deref().is_some_and(|label| {
        fields
            .and_then(|f| f.get("labels"))
            .and_then(Value::as_array)
            .is_some_and(|labels| labels.iter().any(|l| l.as_str() == Some(label)))
    });
    assigned || labeled
}

/// `None` drops the event; `Some(start)` delivers it, creating the workspace first when `start`.
pub(crate) fn route(event: &str, payload: &Value, start: &Start, account: &str) -> Option<bool> {
    let issue = payload.get("issue")?;
    let now = started(issue, start, account);
    match event {
        // A new issue has no workspace yet; only one that meets the rule needs a turn.
        "jira:issue_created" => now.then_some(true),
        "jira:issue_updated" => {
            let relevant = payload
                .pointer("/changelog/items")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("field")
                            .and_then(Value::as_str)
                            .is_some_and(|f| FIELDS.iter().any(|x| f.eq_ignore_ascii_case(x)))
                    })
                });
            relevant.then_some(now)
        }
        "comment_created" => Some(now),
        _ => None,
    }
}

/// The account that caused the event: the comment's author, else the webhook user.
pub(crate) fn actor<'a>(event: &str, payload: &'a Value) -> Option<&'a str> {
    let pointer = if event.starts_with("comment_") {
        "/comment/author/accountId"
    } else {
        "/user/accountId"
    };
    payload.pointer(pointer).and_then(Value::as_str)
}

fn pick(value: Option<&Value>, pointer: &str) -> Value {
    value
        .and_then(|v| v.pointer(pointer))
        .cloned()
        .unwrap_or(Value::Null)
}

/// The parts of a webhook an agent needs, without account ids, emails or custom fields.
pub(crate) fn summary(event: &str, payload: &Value) -> Value {
    let issue = payload.get("issue");
    let fields = issue.and_then(|i| i.get("fields"));
    let mut out = Map::new();
    out.insert("webhookEvent".into(), json!(event));
    out.insert(
        "issue".into(),
        json!({
            "key": pick(issue, "/key"),
            "summary": pick(fields, "/summary"),
            "description": pick(fields, "/description"),
            "type": pick(fields, "/issuetype/name"),
            "status": pick(fields, "/status/name"),
            "statusCategory": pick(fields, "/status/statusCategory/key"),
            "priority": pick(fields, "/priority/name"),
            "labels": pick(fields, "/labels"),
            "assignee": pick(fields, "/assignee/displayName"),
            "reporter": pick(fields, "/reporter/displayName"),
        }),
    );
    if let Some(items) = payload
        .pointer("/changelog/items")
        .and_then(Value::as_array)
    {
        let changes: Vec<_> = items
            .iter()
            .map(|item| {
                json!({
                    "field": pick(Some(item), "/field"),
                    "from": pick(Some(item), "/fromString"),
                    "to": pick(Some(item), "/toString"),
                })
            })
            .collect();
        out.insert("changes".into(), Value::Array(changes));
    }
    if let Some(comment) = payload.get("comment") {
        out.insert(
            "comment".into(),
            json!({
                "author": pick(Some(comment), "/author/displayName"),
                "body": pick(Some(comment), "/body"),
            }),
        );
    }
    if let Some(user) = payload.pointer("/user/displayName") {
        out.insert("by".into(), user.clone());
    }
    Value::Object(out)
}
