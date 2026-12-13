#![cfg(feature = "app")]

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Client {
    child: Child,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    next_id: u64,
}

impl Client {
    fn start(home: &std::path::Path, state: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aicx-mcp"))
            .args(["--auth-token", "fixture-token"])
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("AICX_HOME", state)
            .env("AICX_ALLOW_TMP", "1")
            .env("AICX_SOURCE_ROOT", home)
            .env("AICX_MCP_AUDIT_LOG", "off")
            .env_remove("AICX_MCP_DISABLED_TOOLS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let input = child.stdin.take().unwrap();
        let output = BufReader::new(child.stdout.take().unwrap());
        let mut client = Self {
            child,
            input,
            output,
            next_id: 0,
        };
        let response = client.request(
            "initialize",
            json!({
                "protocolVersion":"2025-03-26", "capabilities":{},
                "clientInfo":{"name":"privacy-fixture","version":"1"}
            }),
        );
        assert!(response.get("result").is_some(), "{response}");
        writeln!(
            client.input,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        client
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.next_id += 1;
        writeln!(
            self.input,
            "{}",
            json!({
                "jsonrpc":"2.0", "id":self.next_id, "method":method, "params":params
            })
        )
        .unwrap();
        self.input.flush().unwrap();
        loop {
            let mut line = String::new();
            assert!(self.output.read_line(&mut line).unwrap() > 0);
            let response: Value = serde_json::from_str(&line).unwrap();
            if response["id"] == self.next_id {
                return response;
            }
        }
    }

    fn call(&mut self, name: &str, arguments: Value) -> Value {
        self.request("tools/call", json!({"name":name,"arguments":arguments}))
    }

    fn payload(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.call(name, arguments);
        let text = response["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or_else(|| panic!("{name} failed: {response}"));
        serde_json::from_str(text).unwrap()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn one_stdio_server_observes_policy_edits_without_reindexing() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "aicx-b1-index-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    )));
    fs::create_dir(&fixture.0).unwrap();
    let home = fixture.0.canonicalize().unwrap();
    let state = home.join(".aicx");
    let sources = home.join(".claude/projects/fixture");
    fs::create_dir_all(state.join("catalog")).unwrap();
    fs::create_dir_all(&sources).unwrap();
    unsafe {
        std::env::set_var("AICX_HOME", &state);
    }
    aicx::source_path::configure_source_root(Some(home.clone())).unwrap();

    let mut catalog = String::new();
    let mut hidden_card = PathBuf::new();
    for (name, id) in [
        ("visible", "11111111-1111-4111-8111-111111111111"),
        ("hidden", "22222222-2222-4222-8222-222222222222"),
    ] {
        let project = format!("fixture-org/{name}");
        let cwd = home.join(&project);
        fs::create_dir_all(&cwd).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&cwd)
                .status()
                .unwrap()
                .success()
        );
        let source = sources.join(format!("{id}.jsonl"));
        fs::write(&source, format!("{}\n", json!({
            "type":"user", "sessionId":id, "cwd":cwd,
            "timestamp":"2026-01-02T11:00:00Z",
            "message":{"role":"user","content":format!("Decision: greencanary marker {name} passage")}
        }))).unwrap();
        catalog.push_str(&format!(
            "{}\n",
            json!({
                "schema":aicx::catalog::CATALOG_SCHEMA,"session_id":id,"agent":"claude",
                "project":project,"cwd":cwd,"source_path":source,"date":"2026-01-02"
            })
        ));
        let card = state.join(format!(
            "store/{project}/2026_0102/reports/claude/2026_0102_claude_fixture-{name}_001.md"
        ));
        fs::create_dir_all(card.parent().unwrap()).unwrap();
        fs::write(&card, format!("Decision: greencanary {name} legacy card\n")).unwrap();
        fs::write(
            card.with_extension("meta.json"),
            json!({"cwd":cwd,"project":project}).to_string(),
        )
        .unwrap();
        if name == "hidden" {
            hidden_card = card;
        }
    }
    fs::write(aicx::catalog::sessions_path_for(&state), catalog).unwrap();
    let index = aicx::source_index::build(&state, &[], false, false, false).unwrap();
    assert_eq!(index.lexical_docs, 2);
    let mut client = Client::start(&home, &state);
    let policy = state.join(".aicxignore");
    let reference = hidden_card.strip_prefix(&state).unwrap().to_string_lossy();

    for denied in [false, true, false] {
        if denied {
            fs::write(
                &policy,
                format!("{}\n", home.join("fixture-org/hidden").display()),
            )
            .unwrap();
        } else if policy.exists() {
            fs::remove_file(&policy).unwrap();
        }
        let search = client.payload(
            "aicx_search",
            json!({"query":"greencanary","deep":false,"limit":10}),
        );
        assert!(search.to_string().contains("visible"), "{search}");
        assert_eq!(
            search.to_string().contains("hidden passage"),
            !denied,
            "{search}"
        );
        assert_eq!(
            search.get("privacy_policy_newer_than_index").is_some(),
            denied
        );

        let steer = client.payload("aicx_steer", json!({"verbose":true}));
        assert!(steer.to_string().contains("fixture-org/visible"), "{steer}");
        assert_eq!(
            steer.to_string().contains("fixture-org/hidden"),
            !denied,
            "{steer}"
        );
        assert_eq!(
            steer.get("privacy_policy_newer_than_index").is_some(),
            denied
        );

        let rank = client.call(
            "aicx_rank",
            json!({"project":"fixture-org/hidden","hours":0}),
        );
        let read = client.call("aicx_read", json!({"reference":reference}));
        assert_eq!(rank.get("error").is_some(), denied, "{rank}");
        assert_eq!(read.get("error").is_some(), denied, "{read}");

        let status = client.payload("aicx_index_status", json!({}));
        assert_eq!(
            status["source_sessions"],
            if denied { 1 } else { 2 },
            "{status}"
        );
        assert_eq!(
            status["canonical_chunks"],
            if denied { 1 } else { 2 },
            "{status}"
        );
        if denied {
            let mut hidden =
                client.payload("aicx_index_status", json!({"project":"fixture-org/hidden"}));
            let mut unknown = client.payload(
                "aicx_index_status",
                json!({"project":"fixture-org/unknown"}),
            );
            hidden.as_object_mut().unwrap().remove("correlation_id");
            unknown.as_object_mut().unwrap().remove("correlation_id");
            assert_eq!(hidden, unknown);
        }
    }
}
