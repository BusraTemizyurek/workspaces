use std::sync::{Arc, Mutex};

use axum::{
    http::{HeaderMap, StatusCode},
    routing::post,
    Router,
};
use serde_json::{json, Value};
use tokio::{io::AsyncWriteExt, process::Command};

#[tokio::test]
async fn real_stdio_subprocess_handshakes_and_calls_only_scoped_finish() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let recorded = calls.clone();
    let app = Router::new().route(
        "/fixed-turn/finish",
        post(move |headers: HeaderMap, body: String| {
            let recorded = recorded.clone();
            async move {
                assert!(body.is_empty());
                assert_eq!(headers["authorization"], "Bearer narrow-capability");
                let mut calls = recorded.lock().unwrap();
                calls.push(());
                if calls.len() == 1 {
                    StatusCode::ACCEPTED
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!(
        "http://{}/fixed-turn/finish",
        listener.local_addr().unwrap()
    );
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut child = Command::new(env!("CARGO_BIN_EXE_agent-host"))
        .arg("mcp")
        .env_clear()
        .env("WORKSPACES_FINISH_URL", endpoint)
        .env("WORKSPACES_FINISH_CAPABILITY", "narrow-capability")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let requests = [
        json!({"jsonrpc":"2.0","id":0,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"finish_workspace","arguments":{"workspace":"other"}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"finish_workspace","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"finish_workspace","arguments":{}}}),
        json!({"jsonrpc":"2.0","id":6,"method":"unknown"}),
        json!({"jsonrpc":"2.0","id":7,"method":"ping"}),
    ];
    let mut stdin = child.stdin.take().unwrap();
    for request in requests {
        stdin
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
    }
    stdin.write_all(b"not-json\n").await.unwrap();
    drop(stdin);
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let replies: Vec<Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(replies.len(), 9);
    assert_eq!(replies[0]["error"]["code"], -32002);
    assert_eq!(replies[1]["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(replies[2]["result"]["tools"][0]["name"], "finish_workspace");
    assert_eq!(replies[3]["error"]["code"], -32602);
    assert_eq!(replies[4]["result"]["isError"], false);
    assert_eq!(replies[5]["result"]["isError"], true);
    assert!(replies[5]["result"]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("401"));
    assert_eq!(replies[6]["error"]["code"], -32601);
    assert_eq!(replies[7]["result"], json!({}));
    assert_eq!(replies[8]["error"]["code"], -32700);
    assert_eq!(calls.lock().unwrap().len(), 2);
    server.abort();
}

#[tokio::test]
async fn missing_capability_fails_without_host_startup_or_protocol_noise() {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-host"))
        .arg("mcp")
        .env_clear()
        .output()
        .await
        .unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("Missing finish URL"));
}
