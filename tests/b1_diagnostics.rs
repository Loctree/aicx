#![cfg(feature = "app")]

use reqwest::header::{ACCEPT, CONTENT_TYPE};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const CANARY: &str = "diagnostics_private_canary_71edfb51";
const TOKEN: &str = "fixture-test-token";
const CORRELATION: &str = "x-aicx-correlation-id";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn correlation(response: &reqwest::Response) -> String {
    let value = response.headers()[CORRELATION].to_str().unwrap();
    assert_eq!(value.len(), 32);
    assert!(
        value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    );
    value.to_owned()
}

async fn rpc_body(response: reqwest::Response, id: u64) -> Value {
    let body = response.text().await.unwrap();
    if let Ok(value) = serde_json::from_str::<Value>(&body) {
        return value;
    }
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
        .find(|response| response["id"] == id)
        .unwrap_or_else(|| panic!("missing response {id} in SSE body {body}"))
}

#[tokio::test]
async fn http_correlates_zero_content_audit_records() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "aicx-b1-audit-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    )));
    let state = fixture.0.join(".aicx");
    let relative =
        "store/fixture-org/demo/2026_0102/conversations/claude/2026_0102_claude_fixture_001.md";
    let card = state.join(relative);
    fs::create_dir_all(card.parent().unwrap()).unwrap();
    fs::create_dir_all(fixture.0.join(".claude/projects")).unwrap();
    fs::write(
        &card,
        format!("Decision: keep {CANARY} inside this synthetic conversation."),
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_aicx-mcp"))
            .args([
                "--transport",
                "http",
                "--port",
                &port.to_string(),
                "--auth-token",
                TOKEN,
            ])
            .env("HOME", &fixture.0)
            .env("USERPROFILE", &fixture.0)
            .env("AICX_HOME", &state)
            .env("AICX_ALLOW_TMP", "1")
            .env("AICX_SOURCE_ROOT", &fixture.0)
            .env_remove("AICX_MCP_DISABLED_TOOLS")
            .env_remove("AICX_MCP_AUDIT_LOG")
            .env_remove("RUST_LOG")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(12))
        .build()
        .unwrap();
    let url = format!("http://127.0.0.1:{port}/mcp");
    let health = format!("http://127.0.0.1:{port}/health");
    let start = Instant::now();
    loop {
        if client
            .get(&health)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
        {
            break;
        }
        assert!(
            server.0.try_wait().unwrap().is_none(),
            "test server exited before health"
        );
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "test server not healthy"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let post = || {
        client
            .post(&url)
            .header(CONTENT_TYPE, "application/json")
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CORRELATION, CANARY)
    };
    let unauthorized = post().body("{}").send().await.unwrap();
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    let unauthorized_id = correlation(&unauthorized);
    assert_ne!(unauthorized_id, CANARY);

    let initialize = post()
        .bearer_auth(TOKEN)
        .body(
            json!({
                "jsonrpc":"2.0", "id":1, "method":"initialize", "params":{
                    "protocolVersion":"2025-03-26", "capabilities":{},
                    "clientInfo":{"name":"audit-fixture","version":"1"}
                }
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    let session = initialize.headers().get("mcp-session-id").unwrap().clone();
    assert_ne!(correlation(&initialize), unauthorized_id);
    let hello = rpc_body(initialize, 1).await;
    let protocol = hello["result"]["protocolVersion"].as_str().unwrap();
    let session_post = || {
        post()
            .bearer_auth(TOKEN)
            .header("mcp-session-id", session.clone())
            .header("mcp-protocol-version", protocol)
    };
    let initialized = session_post()
        .body(
            json!({
                "jsonrpc":"2.0","method":"notifications/initialized"
            })
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert!(
        initialized.status().is_success(),
        "{}",
        initialized.status()
    );

    let cases = [
        (
            "aicx_read",
            json!({"reference":relative}),
            "ok",
            "aicx_read",
        ),
        (
            "aicx_read",
            json!({"reference":relative,"max_chars":8}),
            "partial",
            "aicx_read",
        ),
        (
            "aicx_read",
            json!({"reference":CANARY}),
            "error",
            "aicx_read",
        ),
        (CANARY, json!({"argument":CANARY}), "error", "unknown_tool"),
        (
            "aicx_search",
            json!({"query":CANARY,"deep":false}),
            "partial",
            "aicx_search",
        ),
    ];
    let mut expected = Vec::new();
    for (index, (name, arguments, state, logged_name)) in cases.into_iter().enumerate() {
        let rpc_id = 2 + index as u64;
        let response = session_post()
            .body(
                json!({
                    "jsonrpc":"2.0", "id":rpc_id, "method":"tools/call",
                    "params":{"name":name,"arguments":arguments}
                })
                .to_string(),
            )
            .send()
            .await
            .unwrap();
        let id = correlation(&response);
        assert_ne!(id, CANARY);
        let body = rpc_body(response, rpc_id).await;
        if state == "error" {
            assert_eq!(body["error"]["data"]["correlation_id"], id, "{body}");
        } else {
            let text = body["result"]["content"][0]["text"].as_str().unwrap();
            let payload: Value = serde_json::from_str(text).unwrap();
            if state == "ok" {
                assert!(
                    text.contains(CANARY),
                    "fixture conversation must reach the client"
                );
            }
            assert_eq!(payload["correlation_id"], id, "{name}");
            assert_eq!(body["result"]["_meta"]["correlation_id"], id, "{name}");
        }
        expected.push((id, state, logged_name));
    }

    let path = state.join("state/mcp-audit.jsonl");
    let raw = fs::read_to_string(&path).unwrap();
    assert!(!raw.contains(CANARY));
    let records: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(records.len(), expected.len());
    let keys = BTreeSet::from([
        "schema",
        "ts",
        "correlation_id",
        "transport",
        "tool_name",
        "duration_ms",
        "status",
        "error_code",
        "response_bytes",
        "incomplete",
        "incomplete_reasons",
    ]);
    for (record, (id, status, tool_name)) in records.iter().zip(expected) {
        assert_eq!(
            record
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect::<BTreeSet<_>>(),
            keys
        );
        assert_eq!(record["schema"], "aicx.mcp_audit.v1");
        assert_eq!(record["transport"], "http");
        assert_eq!(record["correlation_id"], id);
        assert_eq!(record["status"], status);
        assert_eq!(record["tool_name"], tool_name);
        assert!(record["response_bytes"].as_u64().unwrap() > 0);
        assert_eq!(record["error_code"].is_string(), status == "error");
    }
    assert_eq!(records[1]["incomplete_reasons"], json!(["truncated"]));
    assert_ne!(records[0]["correlation_id"], records[1]["correlation_id"]);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
}
