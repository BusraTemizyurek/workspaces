//! A single-purpose MCP stdio server. It never receives the host's box token.

use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const TOOL: &str = "finish_workspace";
const MAX_LINE: u64 = 65_536;

pub fn config(command: &str, endpoint: &str, token: &str, copilot: bool) -> Value {
    let mut server = json!({
        "type": "stdio",
        "command": command,
        "args": ["mcp"],
        "env": {
            "WORKSPACES_FINISH_URL": endpoint,
            "WORKSPACES_FINISH_CAPABILITY": token
        }
    });
    if copilot {
        server["tools"] = json!([TOOL]);
    }
    json!({"mcpServers": {"workspaces": server}})
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Newline-delimited JSON-RPC as specified by MCP's stdio transport.
pub async fn serve<R: AsyncBufRead + Unpin, W: AsyncWrite + Unpin>(
    mut input: R,
    mut output: W,
    endpoint: &str,
    token: &str,
) -> Result<(), String> {
    let url = reqwest::Url::parse(endpoint).map_err(|_| "Invalid finish URL")?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || token.is_empty()
    {
        return Err("Invalid finish configuration".into());
    }
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let mut initialized = false;
    loop {
        let mut line = Vec::new();
        let n = (&mut input)
            .take(MAX_LINE + 1)
            .read_until(b'\n', &mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(());
        }
        if n as u64 > MAX_LINE {
            return Err("MCP request exceeds 64 KiB".into());
        }
        let response = match serde_json::from_slice::<Value>(&line) {
            Err(_) => error(Value::Null, -32700, "Parse error"),
            Ok(request) => {
                let id = request.get("id").cloned().unwrap_or(Value::Null);
                let method = request.get("method").and_then(Value::as_str);
                if request["jsonrpc"] != "2.0" || method.is_none() {
                    error(id, -32600, "Invalid Request")
                } else if request.get("id").is_none() {
                    // JSON-RPC notifications never receive replies.
                    continue;
                } else {
                    let result = match method {
                        Some("initialize") => {
                            let version =
                                request["params"]["protocolVersion"].as_str().unwrap_or("");
                            let version = match version {
                                "2024-11-05" | "2025-03-26" | "2025-06-18" | "2025-11-25" => {
                                    version
                                }
                                _ => "2025-03-26",
                            };
                            initialized = true;
                            Ok(json!({
                                "protocolVersion": version,
                                "capabilities": {"tools": {}},
                                "serverInfo": {"name": "workspaces", "version": env!("CARGO_PKG_VERSION")},
                                "instructions": "When all work is finished and all related pull requests are closed or merged, call finish_workspace, then end your turn. Completion is deferred until your successful result is saved. New work or a failed turn cancels it."
                            }))
                        }
                        Some("ping") => Ok(json!({})),
                        _ if !initialized => Err((-32002, "Server not initialized")),
                        Some("tools/list") => Ok(json!({"tools": [{
                            "name": TOOL,
                            "description": "Request graceful completion of this workspace after this turn succeeds. Only call when no work remains and all related PRs are merged or closed. A failure or new work cancels the request.",
                            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
                        }]})),
                        Some("tools/call") => {
                            let args = &request["params"]["arguments"];
                            if request["params"]["name"] != TOOL
                                || !(args.is_null()
                                    || args.as_object().is_some_and(|o| o.is_empty()))
                            {
                                Err((-32602, "Unknown tool or invalid arguments"))
                            } else {
                                let (failed, text) = match client.post(url.clone()).bearer_auth(token).send().await {
                                    Ok(res) if res.status() == 202 => (false, "Completion requested; end this turn successfully to finish the workspace.".to_string()),
                                    Ok(res) => (true, format!("Completion rejected (HTTP {}). The workspace has not been finished.", res.status().as_u16())),
                                    Err(_) => (true, "Completion request failed. Retry the tool; the request is idempotent.".to_string()),
                                };
                                Ok(
                                    json!({"isError": failed, "content": [{"type": "text", "text": text}]}),
                                )
                            }
                        }
                        _ => Err((-32601, "Method not found")),
                    };
                    match result {
                        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                        Err((code, message)) => error(id, code, message),
                    }
                }
            }
        };
        let mut bytes = response.to_string().into_bytes();
        bytes.push(b'\n');
        output.write_all(&bytes).await.map_err(|e| e.to_string())?;
        output.flush().await.map_err(|e| e.to_string())?;
    }
}

pub async fn stdio() -> Result<(), String> {
    let endpoint = std::env::var("WORKSPACES_FINISH_URL").map_err(|_| "Missing finish URL")?;
    let token =
        std::env::var("WORKSPACES_FINISH_CAPABILITY").map_err(|_| "Missing finish capability")?;
    serve(
        tokio::io::BufReader::new(tokio::io::stdin()),
        tokio::io::stdout(),
        &endpoint,
        &token,
    )
    .await
}
