# ws-jira

Standalone Jira Cloud webhook adapter, binary `workspaces-jira`. It verifies
webhooks, routes issues to namespaces and calls only the public Workspaces
HTTP API, like [ws-github](../github/README.md). It has no dependency on core,
boxes, stores or agent execution.

One workspace per issue, key `jira:<PROJ-123>`. The agent works on branch
`ws/jira/PROJ-123` (`WORKSPACE_BRANCH`) in each repository it changes, so the
GitHub adapter routes that branch's PR events back to the same workspace.
**Map those repositories to the same namespace as the Jira project**: the
namespace and key together identify the workspace.

## Run

1. Copy `jira.config.example.json` from the repository root to
   `jira.config.json`. Declare the referenced namespaces in the **server's**
   config separately, with an `init` that clones the project's repositories.
2. Create a Jira user for the agent and an API token for it. Set `user` to its
   email and `JIRA_TOKEN` to the token. At startup the adapter looks up that
   user's account id (`GET /rest/api/3/myself`); it fails to start if the
   lookup fails.
3. In Jira (Settings → System → WebHooks), create a webhook with URL
   `https://<integration-host>/webhook`, a secret, and the events **Issue
   created**, **Issue updated** and **Comment created**. Optionally limit it
   with a JQL filter such as `project in (PROJ, API)`. Set
   `JIRA_WEBHOOK_SECRET` to the same secret. Secrets in JSON must be
   `{"env":"VARIABLE"}`, never inline strings.
4. Run `cargo run -p ws-jira --bin workspaces-jira`.

Environment:

| Variable | Default | Purpose |
| --- | --- | --- |
| `JIRA_CONFIG` | `./jira.config.json` | Integration config path |
| `JIRA_HOST` | `127.0.0.1` | Listen IP (use `0.0.0.0` behind ingress) |
| `JIRA_PORT` | `8091` | Listen port |
| `WORKSPACES_URL` | `http://127.0.0.1:8080` | Service origin/base URL |
| `WORKSPACES_API_TOKEN` | unset | Public API bearer token; required with server OIDC auth |

Config is validated before listening: `site` is a host name, `user` and the
secrets are not empty, project keys are valid (`PROJ`, uppercase) and unique,
namespace names are valid, and each project's start rule can start something.
Unknown fields are rejected. `instructions` (global, or per project overriding
it; default `"Use the playbook skill."`, at most 100,000 characters) is sent as
the workspace's `instructions` when an event creates it. `start` (global, or
per project overriding it; default `{"assignee": true}`) sets when an issue
starts: `assignee` when it's assigned to the integration user, `label` when it
has that label.

## Routing and delivery

| Event | Delivered when | Creates the workspace |
| --- | --- | --- |
| `jira:issue_created` | the issue meets its start rule | yes |
| `jira:issue_updated` | assignee, labels, status, resolution, summary or description changed | if the issue meets its start rule |
| `comment_created` | always | if the issue meets its start rule |

Otherwise the event is dropped, and so is a message for a workspace that
doesn't exist. Events from other projects, other event types and events caused
by the integration user (the comment's author, else the webhook's `user`) are
ignored, so the agent's own comments and edits don't start turns.

No event terminates a workspace. Resolving an issue is an ordinary update; its
work ends with its pull requests (see the GitHub adapter) or the workspace's
TTL. Unassigning is delivered like any other update.

The message text names the event, the issue and its browse URL, and holds a
trimmed copy of the payload: summary, description, type, status, priority,
labels, assignee and reporter names, the changed fields, and the comment's
author and body. Account ids, emails and custom fields are left out. The
`X-Atlassian-Webhook-Identifier` header, which Jira keeps across retries, is
the message `idempotencyKey` (prefixed `jira:`).

The webhook body limit is 512 KiB; a resulting message over the service's
100,000-character limit returns 413. A missing or invalid `X-Hub-Signature`
(`sha256=<hex HMAC of the body>`) returns 401, a missing delivery id 400.
Upstream failures return 502 and are logged without bodies or secrets; Jira
retries failed deliveries.

## Not yet

- **Reporting back.** Boxes have no Jira credentials, so the agent can't
  comment on or transition the issue yet. Until then it reports on its pull
  requests.
- **Jira Data Center** is untested; only the Jira Cloud payloads are covered.

## Validate

`cargo test -p ws-jira`

`cargo clippy -p ws-jira --all-targets -- -D warnings`
