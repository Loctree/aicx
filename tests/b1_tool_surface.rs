#![cfg(feature = "app")]

use aicx::mcp::MCP_TOOL_SURFACE;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "aicx-b1-surface-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(path.join(".claude/projects")).unwrap();
        Self(path)
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_aicx-mcp"));
        command
            .args(["--auth-token", "fixture-token"])
            .env("HOME", &self.0)
            .env("USERPROFILE", &self.0)
            .env("AICX_HOME", self.0.join("state-home"))
            .env("AICX_SOURCE_ROOT", &self.0)
            .env("AICX_MCP_AUDIT_LOG", "off")
            .env("AICX_ALLOW_TMP", "1")
            .env_remove("AICX_MCP_DISABLED_TOOLS");
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct StdioMcp {
    child: Child,
    input: ChildStdin,
    output: Receiver<Value>,
}

impl StdioMcp {
    fn start(mut command: Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, output) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let message = serde_json::from_str(&line.unwrap()).unwrap();
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            input,
            output,
        };
        let initialized = client.request(
            1,
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": {"name": "band-one-test", "version": "1"}
            }),
        );
        assert!(initialized.get("result").is_some(), "{initialized}");
        client.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        client
    }

    fn send(&mut self, message: Value) {
        writeln!(self.input, "{message}").unwrap();
        self.input.flush().unwrap();
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        loop {
            let response = self.output.recv_timeout(Duration::from_secs(10)).unwrap();
            if response["id"] == id {
                return response;
            }
        }
    }
}

impl Drop for StdioMcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn every_tool_advertises_read_only_hints() {
    let fixture = Fixture::new();
    let mut client = StdioMcp::start(fixture.command());
    let response = client.request(2, "tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), MCP_TOOL_SURFACE.len());
    for name in MCP_TOOL_SURFACE {
        let tool = tools.iter().find(|tool| tool["name"] == *name).unwrap();
        let hints = &tool["annotations"];
        assert_eq!(hints["readOnlyHint"], true, "{name}");
        assert_eq!(hints["destructiveHint"], false, "{name}");
        assert_eq!(hints["idempotentHint"], true, "{name}");
        assert!(
            hints["title"]
                .as_str()
                .is_some_and(|title| !title.is_empty()),
            "{name}"
        );
        if *name != "aicx_search" {
            assert_eq!(hints["openWorldHint"], false, "{name}");
        }
    }
}

#[test]
fn flag_env_and_config_hide_routes_from_listing_and_calling() {
    let fixture = Fixture::new();
    let state = fixture.0.join("state-home");
    std::fs::create_dir(&state).unwrap();
    std::fs::write(
        state.join("config.toml"),
        "[mcp]\ndisabled_tools=['aicx_session']\n",
    )
    .unwrap();
    let mut command = fixture.command();
    command
        .args(["--disable-tool", "aicx_read", "--disable-tool", "aicx_rank"])
        .env("AICX_MCP_DISABLED_TOOLS", " aicx_steer , aicx_read ");
    let mut client = StdioMcp::start(command);
    let response = client.request(2, "tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), MCP_TOOL_SURFACE.len() - 4);
    let unknown = client.request(
        3,
        "tools/call",
        json!({"name":"fixture_unknown","arguments":{}}),
    );
    for (index, name) in ["aicx_session", "aicx_steer", "aicx_read", "aicx_rank"]
        .into_iter()
        .enumerate()
    {
        assert!(!tools.iter().any(|tool| tool["name"] == name));
        let result = client.request(
            4 + index as u64,
            "tools/call",
            json!({"name":name,"arguments":{}}),
        );
        assert_eq!(result["error"]["code"], unknown["error"]["code"]);
        // Diagnostics may add a new per-call correlation ID to error.data.
        assert_eq!(result["error"]["message"], unknown["error"]["message"]);
        assert!(result["error"]["code"].is_number());
    }
}

#[test]
fn invalid_disable_policy_fails_startup() {
    let fixture = Fixture::new();
    for (names, expected) in [
        ("fixture_unknown".to_owned(), "unknown disabled MCP tool"),
        ("aicx_steer,".to_owned(), "must not be empty"),
        (MCP_TOOL_SURFACE.join(","), "cannot disable every MCP tool"),
    ] {
        let output = fixture
            .command()
            .env("AICX_MCP_DISABLED_TOOLS", names)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(expected));
    }
}

#[test]
fn steer_on_missing_index_does_not_create_files() {
    let fixture = Fixture::new();
    let state = fixture.0.join("state-home");
    assert!(!Path::exists(&state));
    let mut client = StdioMcp::start(fixture.command());
    let response = client.request(2, "tools/call", json!({"name":"aicx_steer","arguments":{}}));
    assert!(response.get("error").is_some(), "{response}");
    assert!(!state.exists());
}
