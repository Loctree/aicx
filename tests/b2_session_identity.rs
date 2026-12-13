#![cfg(feature = "app")]

//! Band 2 identity contract for `aicx_session` (`mcp_session::show_session`):
//! physical identity resolves at O(1) header opens, metadata comes from the
//! exact resolved file, and duplicates across roots are ambiguity — never
//! first-root shadowing.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use aicx::mcp_session::{SessionSurfaceError, ShowSessionRequest, show_session};

const PARENT_ID: &str = "0b2b0000-1111-7111-8111-000000000001";
const SUBAGENT_ID: &str = "agent-a1b2c3d4";
const CODEX_ID: &str = "0b2b0000-2222-7222-8222-000000000002";
const CURSOR_ID: &str = "0b2b0000-3333-7333-8333-000000000003";

struct TempHome(PathBuf);

impl TempHome {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "aicx-b2-identity-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temp home");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn aicx_home(&self) -> PathBuf {
        self.0.join(".aicx")
    }

    fn write(&self, relative: impl AsRef<Path>, content: &str) -> PathBuf {
        let path = self.0.join(relative);
        fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        fs::write(&path, content).expect("write");
        path
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn request<'a>(
    home: &'a Path,
    aicx_home: &'a Path,
    session: &'a str,
    agent: Option<&'a str>,
) -> ShowSessionRequest<'a> {
    ShowSessionRequest {
        user_home: home,
        aicx_home,
        session,
        agent,
        conversation: false,
        user_only: false,
        offset: 0,
        max_chars: None,
        full: false,
        prefix_digest: None,
    }
}

fn claude_line(session_id: &str, text: &str, sidechain: bool) -> String {
    let mut value = serde_json::json!({
        "type": "user",
        "cwd": "/Volumes/work/repo",
        "sessionId": session_id,
        "message": {"role": "user", "content": text},
        "timestamp": "2026-12-13T10:00:00.000Z",
    });
    if sidechain {
        value["isSidechain"] = serde_json::json!(true);
        value["agentId"] = serde_json::json!(SUBAGENT_ID.trim_start_matches("agent-"));
    }
    format!("{value}\n")
}

fn write_claude_tree(home: &TempHome) -> PathBuf {
    let project = ".claude/projects/-Volumes-work-repo";
    home.write(
        format!("{project}/{PARENT_ID}.jsonl"),
        &claude_line(PARENT_ID, "parent prompt", false),
    );
    // Many unrelated Claude sessions: none of them may be opened.
    for index in 0..40_u32 {
        let id = format!("0b2b9999-bbbb-7ccc-8ddd-{index:012x}");
        home.write(
            format!("{project}/{id}.jsonl"),
            &claude_line(&id, "unrelated", false),
        );
    }
    // Subagent whose header carries the PARENT's sessionId.
    home.write(
        format!("{project}/{PARENT_ID}/subagents/{SUBAGENT_ID}.jsonl"),
        &claude_line(PARENT_ID, "subagent task", true),
    )
}

#[test]
fn subagent_id_opens_one_header_with_and_without_agent_filter() {
    let home = TempHome::new("subagent-o1");
    let subagent = write_claude_tree(&home);
    let aicx_home = home.aicx_home();
    for agent in [Some("claude"), None] {
        let shown = show_session(request(home.path(), &aicx_home, SUBAGENT_ID, agent))
            .unwrap_or_else(|error| panic!("agent={agent:?}: {error:?}"));
        assert!(
            shown.catalog_files_opened <= 1,
            "agent={agent:?}: opened {} headers",
            shown.catalog_files_opened
        );
        assert_eq!(shown.catalog_body_reads, 0, "agent={agent:?}");
        assert_eq!(shown.matched_by, "ExactSourceId");
        assert_eq!(shown.session.session_id, SUBAGENT_ID);
        assert_eq!(
            Path::new(&shown.session.source_path),
            subagent.canonicalize().expect("canonical subagent path")
        );
    }
}

#[test]
fn subagent_metadata_comes_from_the_subagent_file_not_the_parent() {
    let home = TempHome::new("subagent-meta");
    let subagent = write_claude_tree(&home);
    let aicx_home = home.aicx_home();
    let shown = show_session(request(
        home.path(),
        &aicx_home,
        SUBAGENT_ID,
        Some("claude"),
    ))
    .expect("subagent resolves");
    assert_eq!(shown.session.session_id, SUBAGENT_ID);
    assert_eq!(shown.session.agent, "claude");
    assert!(
        shown
            .session
            .source_path
            .ends_with(&format!("{PARENT_ID}/subagents/{SUBAGENT_ID}.jsonl")),
        "metadata source must be the subagent file: {}",
        shown.session.source_path
    );
    assert_eq!(
        Path::new(&shown.session.source_path),
        subagent.canonicalize().unwrap()
    );
    assert!(shown.warnings.is_empty(), "{:?}", shown.warnings);

    // The parent id still resolves to the parent transcript.
    let parent = show_session(request(home.path(), &aicx_home, PARENT_ID, Some("claude")))
        .expect("parent resolves");
    assert_eq!(parent.session.session_id, PARENT_ID);
    assert!(!parent.session.source_path.contains("subagents"));
}

#[test]
fn duplicate_codex_id_across_sessions_and_archived_sessions_is_ambiguous() {
    let home = TempHome::new("codex-dup");
    let meta = format!(
        "{}\n",
        serde_json::json!({
            "timestamp": "2026-12-13T10:00:00.000Z",
            "type": "session_meta",
            "payload": {"id": CODEX_ID, "cwd": "/Volumes/work/repo"},
        })
    );
    home.write(
        format!(".codex/sessions/2026/12/13/rollout-2026-12-13T10-00-00-{CODEX_ID}.jsonl"),
        &meta,
    );
    home.write(
        format!(".codex/archived_sessions/rollout-2026-12-13T10-00-00-{CODEX_ID}.jsonl"),
        &meta,
    );
    let aicx_home = home.aicx_home();
    for agent in [Some("codex"), None] {
        let error = show_session(request(home.path(), &aicx_home, CODEX_ID, agent))
            .expect_err("duplicate physical id must not resolve to the first root");
        let SessionSurfaceError::InvalidParams { payload, .. } = error else {
            panic!("expected invalid params, got {error:?}");
        };
        assert_eq!(payload["error"], "session_ambiguous", "{payload}");
        let candidates = payload["candidates"].as_array().expect("candidates");
        assert_eq!(candidates.len(), 2, "{payload}");
        assert!(
            candidates.iter().any(|candidate| candidate["path"]
                .as_str()
                .is_some_and(|path| path.contains("archived_sessions"))),
            "{payload}"
        );
    }
}

#[test]
fn cursor_session_metadata_is_populated_from_its_transcript() {
    let home = TempHome::new("cursor-meta");
    let transcript = home.write(
        format!(
            ".cursor/projects/Volumes-work-repo/agent-transcripts/{CURSOR_ID}/{CURSOR_ID}.jsonl"
        ),
        concat!(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"hello cursor"}]}}"#,
            "\n",
            r#"{"role":"assistant","message":{"content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
        ),
    );
    let aicx_home = home.aicx_home();
    let shown = show_session(request(home.path(), &aicx_home, CURSOR_ID, Some("cursor")))
        .expect("cursor resolves");
    assert_eq!(shown.session.session_id, CURSOR_ID);
    assert_eq!(shown.session.user_message_count, 1);
    assert_eq!(shown.session.agent_message_count, 1);
    assert_eq!(shown.session.title.as_deref(), Some("hello cursor"));
    assert!(shown.session.repo_path.is_some(), "slug decodes to a cwd");
    assert_eq!(
        Path::new(&shown.session.source_path),
        transcript.canonicalize().unwrap()
    );
    assert!(
        shown.warnings.is_empty(),
        "populated metadata needs no fallback warning: {:?}",
        shown.warnings
    );
}

#[test]
fn missing_id_is_session_not_found() {
    let home = TempHome::new("missing");
    write_claude_tree(&home);
    let aicx_home = home.aicx_home();
    let error = show_session(request(
        home.path(),
        &aicx_home,
        "0b2b0000-dead-7ead-8ead-00000000dead",
        None,
    ))
    .expect_err("missing id");
    let SessionSurfaceError::InvalidParams { payload, .. } = error else {
        panic!("expected invalid params, got {error:?}");
    };
    assert_eq!(payload["error"], "session_not_found", "{payload}");
}
