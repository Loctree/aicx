//! Isolated scratch workspace, static fixture loaders, runtime large-session
//! generators, and CLI + MCP stdio runners for honest-coverage contract tests.
//!
//! Never reads or writes the operator's live `~/.aicx` or `$HOME`.

use crate::metrics::{MeasuredOutput, run_measured};
use crate::schema::UtterancesView;
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DEFAULT_PROJECT: &str = "loctree/honest-coverage";
pub const DEFAULT_CWD: &str = "/workspace/loctree/honest-coverage";
pub const DEFAULT_DATE: &str = "2026-10-01";

pub const MIB_32: u64 = 32 * 1024 * 1024;
pub const MIB_64: u64 = 64 * 1024 * 1024;
pub const THRESHOLD_DELTA: u64 = 4096;

pub const MAX_EXTRACT_CHARS_LIMIT: usize = 4 * 1024 * 1024;
pub const MAX_MESSAGE_CHARS_LIMIT: usize = 256 * 1024;
pub const OVERSIZED_JSONL_RECORD_BYTES: usize = 8 * 1024 * 1024 + 64 * 1024;

pub fn static_fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("honest_coverage")
        .join(name)
}

/// Self-cleaning isolated `HOME` + `AICX_HOME` directory under `temp_dir()`.
pub struct ScratchWorkspace {
    pub root: PathBuf,
    pub aicx_home: PathBuf,
}

impl ScratchWorkspace {
    pub fn new(label: &str) -> Self {
        let unique = format!(
            "aicx-honest-cov-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock")
                .as_nanos()
        );
        let root = std::env::temp_dir().join(unique);
        let aicx_home = root.join(".aicx");
        fs::create_dir_all(aicx_home.join("sources")).expect("create scratch sources dir");
        fs::create_dir_all(aicx_home.join("catalog")).expect("create scratch catalog dir");
        Self { root, aicx_home }
    }

    pub fn aicx_command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_aicx"));
        cmd.args(args)
            .env("AICX_HOME", &self.aicx_home)
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("AICX_ALLOW_TMP", "1")
            .env("AICX_NO_MUTATION_WARN", "1");
        cmd
    }

    pub fn run_aicx(&self, args: &[&str]) -> MeasuredOutput {
        let mut cmd = self.aicx_command(args);
        run_measured(&mut cmd)
    }

    pub fn run_index_json(&self) -> (MeasuredOutput, Value) {
        let output = self.run_aicx(&["index", "--json", "--full-rescan"]);
        assert!(
            output.status.success(),
            "aicx index --json --full-rescan failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            output.stdout_str(),
            output.stderr_str()
        );
        let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "invalid index JSON: {err}\nstdout:\n{}\nstderr:\n{}",
                output.stdout_str(),
                output.stderr_str()
            )
        });
        (output, json)
    }

    pub fn run_search_json(&self, extra_args: &[&str]) -> (MeasuredOutput, Value) {
        let mut args = vec!["search"];
        args.extend_from_slice(extra_args);
        args.push("--json");
        let output = self.run_aicx(&args);
        assert!(
            output.status.success(),
            "aicx {:?} failed\nstatus: {}\nstdout:\n{}\nstderr:\n{}",
            args,
            output.status,
            output.stdout_str(),
            output.stderr_str()
        );
        let json: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
            panic!(
                "invalid search JSON: {err}\nstdout:\n{}\nstderr:\n{}",
                output.stdout_str(),
                output.stderr_str()
            )
        });
        (output, json)
    }

    pub fn run_utterances(
        &self,
        project: &str,
        since: &str,
        until: &str,
    ) -> (MeasuredOutput, UtterancesView) {
        let output = self.run_aicx(&[
            "utterances",
            "-p",
            project,
            "--since",
            since,
            "--until",
            until,
        ]);
        let view = UtterancesView::from_output(
            output.status.code(),
            output.stdout_str(),
            output.stderr_str(),
        );
        (output, view)
    }

    /// Invoke real `aicx-mcp` binary over stdio JSON-RPC for `aicx_search`.
    pub fn call_mcp_search(&self, arguments: Value) -> (Value, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aicx-mcp"))
            .env("AICX_HOME", &self.aicx_home)
            .env("HOME", &self.root)
            .env("USERPROFILE", &self.root)
            .env("AICX_ALLOW_TMP", "1")
            .env("AICX_NO_MUTATION_WARN", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn aicx-mcp");

        let stdout = child.stdout.take().expect("mcp stdout");
        let (tx, rx) = mpsc::channel();
        let reader = thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(value);
                }
            }
        });

        let mut stdin = child.stdin.take().expect("mcp stdin");
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": {"name": "honest-coverage-test", "version": "1"}
                }
            })
        )
        .expect("write initialize");
        stdin.flush().expect("flush initialize");

        let init = rx.recv_timeout(Duration::from_secs(20));
        if init.is_err() {
            let _ = child.kill();
        }
        assert_eq!(init.expect("MCP initialize response")["id"], 1);

        writeln!(
            stdin,
            "{}",
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"})
        )
        .expect("write initialized notification");
        writeln!(
            stdin,
            "{}",
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": {
                    "name": "aicx_search",
                    "arguments": arguments
                }
            })
        )
        .expect("write tools/call");
        stdin.flush().expect("flush tools/call");

        let response = loop {
            match rx.recv_timeout(Duration::from_secs(30)) {
                Ok(value) if value["id"] == 2 => break Ok(value),
                Ok(_) => continue,
                Err(err) => break Err(err),
            }
        };

        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        reader.join().expect("join mcp stdout reader");

        let response = response.expect("MCP aicx_search response within timeout");
        assert!(response.get("error").is_none(), "MCP RPC error: {response}");
        assert_ne!(
            response["result"]["isError"], true,
            "MCP aicx_search returned tool error: {response}"
        );
        let raw_text = response["result"]["content"]
            .as_array()
            .expect("MCP content array")
            .iter()
            .find_map(|block| block["text"].as_str())
            .expect("MCP text block")
            .to_string();
        let parsed: Value = serde_json::from_str(&raw_text)
            .unwrap_or_else(|err| panic!("invalid MCP search JSON: {err}\nraw:\n{raw_text}"));
        (parsed, raw_text)
    }

    /// Copy one of the small committed static fixtures into scratch `sources/`
    /// and append its `CatalogEntry` to `catalog/sessions.jsonl`.
    pub fn seed_static_fixture(
        &self,
        fixture_name: &str,
        agent: &str,
        session_id: &str,
        project: &str,
        date: &str,
    ) -> PathBuf {
        let dst = self
            .aicx_home
            .join("sources")
            .join(format!("{agent}-{session_id}.jsonl"));
        fs::copy(static_fixture_path(fixture_name), &dst).expect("copy static fixture");
        self.append_catalog_entry(agent, session_id, project, DEFAULT_CWD, date, &dst);
        dst
    }

    pub fn append_catalog_entry(
        &self,
        agent: &str,
        session_id: &str,
        project: &str,
        cwd: &str,
        date: &str,
        source_path: &Path,
    ) {
        let (source_len, source_mtime_ns) =
            aicx::catalog::live_source_fingerprint(source_path).expect("source fingerprint");
        let entry = aicx::catalog::CatalogEntry {
            schema: aicx::catalog::CATALOG_SCHEMA.to_string(),
            session_id: session_id.to_string(),
            agent: agent.to_string(),
            project: Some(project.to_string()),
            date: Some(date.to_string()),
            cwd: Some(cwd.to_string()),
            source_path: source_path.display().to_string(),
            source_len: Some(source_len),
            source_mtime_ns: Some(source_mtime_ns),
            source_bundle_fingerprint: None,
            title: Some(format!("fixture {session_id}")),
            machine: Some("scratch".to_string()),
            logical_session_id: None,
            session_kind: None,
        };
        let catalog_path = aicx::catalog::sessions_path_for(&self.aicx_home);
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&catalog_path)
            .expect("open scratch catalog");
        writeln!(
            file,
            "{}",
            serde_json::to_string(&entry).expect("serialize catalog entry")
        )
        .expect("write catalog entry");
    }

    /// Seed a tiny valid Claude session with custom text (useful as a healthy
    /// sibling or for candidate-pool corpora).
    pub fn seed_claude_session(
        &self,
        session_id: &str,
        project: &str,
        date: &str,
        user_text: &str,
        assistant_text: &str,
    ) -> PathBuf {
        let dst = self
            .aicx_home
            .join("sources")
            .join(format!("claude-{session_id}.jsonl"));
        let ts_user = format!("{date}T10:00:00Z");
        let ts_asst = format!("{date}T10:00:05Z");
        let lines = [
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "gitBranch": "main",
                "timestamp": ts_user,
                "uuid": format!("{session_id}-u1"),
                "message": {"role": "user", "content": user_text}
            }),
            json!({
                "type": "assistant",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "gitBranch": "main",
                "timestamp": ts_asst,
                "uuid": format!("{session_id}-a1"),
                "message": {
                    "role": "assistant",
                    "model": "claude-test",
                    "content": [{"type": "text", "text": assistant_text}]
                }
            }),
        ];
        let mut file = BufWriter::new(File::create(&dst).expect("create claude session"));
        for line in &lines {
            writeln!(file, "{line}").expect("write claude line");
        }
        file.flush().expect("flush claude session");
        self.append_catalog_entry("claude", session_id, project, DEFAULT_CWD, date, &dst);
        dst
    }

    /// Seed a Claude session with ONE oversized JSONL record (> 8 MiB,
    /// exceeding both the 2 MiB streaming cap and 8 MiB full-parser unit cap)
    /// between surviving head and tail turns.
    pub fn seed_claude_with_oversized_record(
        &self,
        session_id: &str,
        project: &str,
        date: &str,
        head_marker: &str,
        oversized_canary: &str,
        tail_marker: &str,
    ) -> PathBuf {
        let dst = self
            .aicx_home
            .join("sources")
            .join(format!("claude-oversized-rec-{session_id}.jsonl"));
        let mut file = BufWriter::new(File::create(&dst).expect("create oversized-record session"));
        writeln!(
            file,
            "{}",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "timestamp": format!("{date}T10:00:00Z"),
                "uuid": format!("{session_id}-u1"),
                "message": {"role": "user", "content": format!("Surviving head turn {head_marker}.")}
            })
        )
        .expect("write head turn");

        // Build one >8 MiB JSONL record containing `oversized_canary`.
        write!(
            file,
            r#"{{"type":"user","sessionId":"{session_id}","cwd":"{DEFAULT_CWD}","timestamp":"{date}T10:01:00Z","uuid":"{session_id}-big","message":{{"role":"user","content":"{oversized_canary} "#
        )
        .expect("write oversized prefix");
        let chunk = "oversized record filler words here ".repeat(256); // ~9 KiB with spaces
        let mut written = 0usize;
        while written < OVERSIZED_JSONL_RECORD_BYTES {
            file.write_all(chunk.as_bytes())
                .expect("write oversized chunk");
            written += chunk.len();
        }
        writeln!(file, r#""}}}}"#).expect("write oversized suffix");

        writeln!(
            file,
            "{}",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "timestamp": format!("{date}T10:02:00Z"),
                "uuid": format!("{session_id}-u2"),
                "message": {"role": "user", "content": format!("Surviving tail turn {tail_marker}.")}
            })
        )
        .expect("write tail turn");
        file.flush().expect("flush oversized-record session");
        self.append_catalog_entry("claude", session_id, project, DEFAULT_CWD, date, &dst);
        dst
    }

    /// Seed a Claude session whose clean rendered extract exceeds
    /// `MAX_EXTRACT_CHARS` (4,194,304 chars) while keeping every individual
    /// message well below `MAX_MESSAGE_CHARS` (262,144 chars) and every line
    /// short (< 200 chars).
    pub fn seed_claude_truncated_extract(
        &self,
        session_id: &str,
        project: &str,
        date: &str,
        head_marker: &str,
        tail_marker: &str,
    ) -> PathBuf {
        let dst = self
            .aicx_home
            .join("sources")
            .join(format!("claude-trunc-extract-{session_id}.jsonl"));
        let mut file = BufWriter::new(File::create(&dst).expect("create truncated extract file"));

        // Turn 0: head marker
        writeln!(
            file,
            "{}",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "timestamp": format!("{date}T10:00:00Z"),
                "uuid": format!("{session_id}-u0"),
                "message": {"role": "user", "content": format!("Extract head survives {head_marker}.")}
            })
        )
        .expect("write head turn");

        // 24 turns * ~200 KiB = ~4.8 MiB clean prose (> 4 MiB MAX_EXTRACT_CHARS),
        // each turn below 256 KiB MAX_MESSAGE_CHARS.
        let line =
            "Normal conversation prose line for extract budget verification in synthetic test.\n";
        let per_turn_body = line.repeat(2_500); // ~205 KiB
        assert!(per_turn_body.len() < MAX_MESSAGE_CHARS_LIMIT);
        let turns = (MAX_EXTRACT_CHARS_LIMIT / per_turn_body.len()) + 3;
        for idx in 1..=turns {
            let secs = idx as u32;
            let mins = secs / 60;
            let rem = secs % 60;
            writeln!(
                file,
                "{}",
                json!({
                    "type": "user",
                    "sessionId": session_id,
                    "cwd": DEFAULT_CWD,
                    "timestamp": format!("{date}T10:{mins:02}:{rem:02}Z"),
                    "uuid": format!("{session_id}-u{idx}"),
                    "message": {"role": "user", "content": format!("Turn {idx}\n{per_turn_body}")}
                })
            )
            .expect("write prose turn");
        }

        // Final turn past 4 MiB extract limit
        writeln!(
            file,
            "{}",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "timestamp": format!("{date}T10:59:59Z"),
                "uuid": format!("{session_id}-tail"),
                "message": {"role": "user", "content": format!("Extract tail past cap {tail_marker}.")}
            })
        )
        .expect("write tail turn");
        file.flush().expect("flush truncated extract file");
        self.append_catalog_entry("claude", session_id, project, DEFAULT_CWD, date, &dst);
        dst
    }

    /// Seed a Claude session with ONE user message exceeding
    /// `MAX_MESSAGE_CHARS` (262,144 chars), with short lines (< 120 chars).
    pub fn seed_claude_truncated_message(
        &self,
        session_id: &str,
        project: &str,
        date: &str,
        head_marker: &str,
        tail_marker: &str,
    ) -> PathBuf {
        let dst = self
            .aicx_home
            .join("sources")
            .join(format!("claude-trunc-msg-{session_id}.jsonl"));
        let line = "Message truncation prose line with normal word spacing for clean_message.\n";
        let repeats = (MAX_MESSAGE_CHARS_LIMIT / line.len()) + 128;
        let mut body = String::with_capacity(MAX_MESSAGE_CHARS_LIMIT + 16_384);
        body.push_str(&format!("Message head survives {head_marker}.\n"));
        for _ in 0..repeats {
            body.push_str(line);
        }
        body.push_str(&format!("Message tail past 256k cap {tail_marker}.\n"));
        assert!(body.len() > MAX_MESSAGE_CHARS_LIMIT);

        let mut file = BufWriter::new(File::create(&dst).expect("create truncated message file"));
        writeln!(
            file,
            "{}",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "timestamp": format!("{date}T10:00:00Z"),
                "uuid": format!("{session_id}-u1"),
                "message": {"role": "user", "content": body}
            })
        )
        .expect("write oversized message");
        file.flush().expect("flush truncated message file");
        self.append_catalog_entry("claude", session_id, project, DEFAULT_CWD, date, &dst);
        dst
    }

    /// Generate a Claude JSONL session whose exact file size on disk equals
    /// `target_bytes`, with three human utterance markers placed at the
    /// beginning, middle (~50%), and end (~100%, past the old threshold).
    ///
    /// Padding uses realistic `tool_result` JSONL records (~16 KiB each, well
    /// below the 2 MiB JSONL record cap) so the clean signal extract remains
    /// small (< 4 MiB `MAX_EXTRACT_CHARS`) while the raw session file hits the
    /// exact byte threshold (`32 MiB ± 4 KiB` or `64 MiB ± 4 KiB`).
    pub fn seed_exact_size_claude_session(
        &self,
        session_id: &str,
        project: &str,
        date: &str,
        target_bytes: u64,
        markers: (&str, &str, &str),
    ) -> PathBuf {
        let (begin_marker, middle_marker, end_marker) = markers;
        let dst = self
            .aicx_home
            .join("sources")
            .join(format!("claude-exact-{target_bytes}-{session_id}.jsonl"));

        let begin_line = format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "gitBranch": "main",
                "timestamp": format!("{date}T10:00:00Z"),
                "uuid": format!("{session_id}-begin"),
                "message": {"role": "user", "content": format!("Beginning utterance marker {begin_marker}.")}
            })
        );
        let middle_line = format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "gitBranch": "main",
                "timestamp": format!("{date}T10:30:00Z"),
                "uuid": format!("{session_id}-middle"),
                "message": {"role": "user", "content": format!("Middle utterance marker {middle_marker}.")}
            })
        );
        let end_line = format!(
            "{}\n",
            json!({
                "type": "user",
                "sessionId": session_id,
                "cwd": DEFAULT_CWD,
                "gitBranch": "main",
                "timestamp": format!("{date}T10:59:00Z"),
                "uuid": format!("{session_id}-end"),
                "message": {"role": "user", "content": format!("Ending utterance marker {end_marker}.")}
            })
        );

        let fixed_bytes = (begin_line.len() + middle_line.len() + end_line.len()) as u64;
        assert!(
            target_bytes > fixed_bytes + 4096,
            "target_bytes ({target_bytes}) too small for exact padding"
        );
        let pad_total = (target_bytes - fixed_bytes) as usize;
        let pad_first = pad_total / 2;
        let pad_second = pad_total - pad_first;

        let mut writer = BufWriter::with_capacity(
            256 * 1024,
            File::create(&dst).expect("create exact claude file"),
        );
        writer
            .write_all(begin_line.as_bytes())
            .expect("write begin");
        write_claude_tool_padding(&mut writer, session_id, date, "p1", pad_first);
        writer
            .write_all(middle_line.as_bytes())
            .expect("write middle");
        write_claude_tool_padding(&mut writer, session_id, date, "p2", pad_second);
        writer.write_all(end_line.as_bytes()).expect("write end");
        writer.flush().expect("flush exact claude file");

        let actual = fs::metadata(&dst).expect("stat exact claude file").len();
        assert_eq!(
            actual, target_bytes,
            "exact-size Claude generator must match target_bytes={target_bytes}, got {actual}"
        );
        self.append_catalog_entry("claude", session_id, project, DEFAULT_CWD, date, &dst);
        dst
    }

    /// Generate a Codex JSONL rollout whose exact file size on disk equals
    /// `target_bytes`, with three user utterance markers placed at the
    /// beginning, middle (~50%), and end (~100%).
    pub fn seed_exact_size_codex_session(
        &self,
        session_id: &str,
        project: &str,
        date: &str,
        target_bytes: u64,
        markers: (&str, &str, &str),
    ) -> PathBuf {
        let (begin_marker, middle_marker, end_marker) = markers;
        let dst = self
            .aicx_home
            .join("sources")
            .join(format!("codex-exact-{target_bytes}-{session_id}.jsonl"));

        let header = format!(
            "{}\n{}\n{}\n",
            json!({
                "timestamp": format!("{date}T10:00:00Z"),
                "type": "session_meta",
                "payload": {"id": session_id, "cwd": DEFAULT_CWD, "model": "gpt-test", "timestamp": format!("{date}T10:00:00Z")}
            }),
            json!({
                "timestamp": format!("{date}T10:00:01Z"),
                "type": "turn_context",
                "payload": {"turn_id": "t1", "cwd": DEFAULT_CWD}
            }),
            json!({
                "timestamp": format!("{date}T10:00:02Z"),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": format!("Beginning utterance marker {begin_marker}.")}]
                }
            }),
        );
        let middle_line = format!(
            "{}\n",
            json!({
                "timestamp": format!("{date}T10:30:00Z"),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": format!("Middle utterance marker {middle_marker}.")}]
                }
            })
        );
        let end_line = format!(
            "{}\n",
            json!({
                "timestamp": format!("{date}T10:59:00Z"),
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": format!("Ending utterance marker {end_marker}.")}]
                }
            })
        );

        let fixed_bytes = (header.len() + middle_line.len() + end_line.len()) as u64;
        assert!(
            target_bytes > fixed_bytes + 4096,
            "target_bytes ({target_bytes}) too small for exact codex padding"
        );
        let pad_total = (target_bytes - fixed_bytes) as usize;
        let pad_first = pad_total / 2;
        let pad_second = pad_total - pad_first;

        let mut writer = BufWriter::with_capacity(
            256 * 1024,
            File::create(&dst).expect("create exact codex file"),
        );
        writer.write_all(header.as_bytes()).expect("write header");
        write_codex_tool_padding(&mut writer, date, "p1", pad_first);
        writer
            .write_all(middle_line.as_bytes())
            .expect("write middle");
        write_codex_tool_padding(&mut writer, date, "p2", pad_second);
        writer.write_all(end_line.as_bytes()).expect("write end");
        writer.flush().expect("flush exact codex file");

        let actual = fs::metadata(&dst).expect("stat exact codex file").len();
        assert_eq!(
            actual, target_bytes,
            "exact-size Codex generator must match target_bytes={target_bytes}, got {actual}"
        );
        self.append_catalog_entry("codex", session_id, project, DEFAULT_CWD, date, &dst);
        dst
    }
}

impl Drop for ScratchWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Emit valid Claude `tool_result` JSONL records summing to EXACTLY `exact_bytes`.
fn write_claude_tool_padding<W: Write>(
    writer: &mut W,
    session_id: &str,
    date: &str,
    tag: &str,
    exact_bytes: usize,
) {
    const CHUNK_TARGET: usize = 512 * 1024;
    let filler_unit = "tool output padding segment ";
    let mut remaining = exact_bytes;
    let mut seq = 0u64;

    while remaining > 0 {
        seq += 1;
        let prefix = format!(
            r#"{{"type":"user","sessionId":"{session_id}","cwd":"{DEFAULT_CWD}","timestamp":"{date}T10:15:00Z","uuid":"{tag}-{seq:06}","message":{{"role":"user","content":[{{"type":"tool_result","tool_use_id":"tu-{tag}-{seq:06}","content":""#
        );
        let suffix = "\"}]}}\n";
        let overhead = prefix.len() + suffix.len();
        assert!(
            remaining >= overhead,
            "padding remainder {remaining} smaller than Claude envelope overhead {overhead}"
        );

        let payload_len = if remaining > CHUNK_TARGET + overhead * 2 {
            CHUNK_TARGET - overhead
        } else {
            remaining - overhead
        };

        writer.write_all(prefix.as_bytes()).expect("write prefix");
        write_ascii_filler(writer, filler_unit, payload_len);
        writer.write_all(suffix.as_bytes()).expect("write suffix");
        remaining -= overhead + payload_len;
    }
}

/// Emit valid Codex `function_call_output` JSONL records summing to EXACTLY `exact_bytes`.
fn write_codex_tool_padding<W: Write>(writer: &mut W, date: &str, tag: &str, exact_bytes: usize) {
    const CHUNK_TARGET: usize = 512 * 1024;
    let filler_unit = "codex tool output padding segment ";
    let mut remaining = exact_bytes;
    let mut seq = 0u64;

    while remaining > 0 {
        seq += 1;
        let prefix = format!(
            r#"{{"timestamp":"{date}T10:15:00Z","type":"response_item","payload":{{"type":"function_call_output","call_id":"call-{tag}-{seq:06}","output":""#
        );
        let suffix = "\"}}\n";
        let overhead = prefix.len() + suffix.len();
        assert!(
            remaining >= overhead,
            "padding remainder {remaining} smaller than Codex envelope overhead {overhead}"
        );

        let payload_len = if remaining > CHUNK_TARGET + overhead * 2 {
            CHUNK_TARGET - overhead
        } else {
            remaining - overhead
        };

        writer.write_all(prefix.as_bytes()).expect("write prefix");
        write_ascii_filler(writer, filler_unit, payload_len);
        writer.write_all(suffix.as_bytes()).expect("write suffix");
        remaining -= overhead + payload_len;
    }
}

fn write_ascii_filler<W: Write>(writer: &mut W, unit: &str, mut len: usize) {
    let bytes = unit.as_bytes();
    while len >= bytes.len() {
        writer.write_all(bytes).expect("write filler unit");
        len -= bytes.len();
    }
    if len > 0 {
        writer.write_all(&bytes[..len]).expect("write filler tail");
    }
}
