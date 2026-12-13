#![cfg(feature = "app")]

use aicx::legacy_archive::{ProjectMatchMode, read_context_chunk_at};
use aicx::mcp_session::{ContinuityRequest, ListSessionsRequest, SessionSurfaceError};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

const VISIBLE: &str = "11111111-1111-4111-8111-111111111111";
const HIDDEN: &str = "22222222-2222-4222-8222-222222222222";
const FRAME_ONLY: &str = "33333333-3333-4333-8333-333333333333";
const MISSING: &str = "44444444-4444-4444-8444-444444444444";

struct Fixture(PathBuf);

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn live_session_policy_hides_census_chunks_and_addressed_bus() {
    let fixture = Fixture(std::env::temp_dir().join(format!(
        "aicx-b1-session-{}-{}",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap()
    )));
    let sources = fixture.0.join(".claude/projects/fixture");
    let aicx_home = fixture.0.join(".aicx");
    let visible = fixture.0.join("fixture-org/visible");
    let hidden = fixture.0.join("fixture-org/hidden");
    let ledger_dir = fixture.0.join(".x9bus/agent-bridge/buses");
    for directory in [
        &sources,
        &ledger_dir,
        &visible,
        &hidden,
        &aicx_home.join("catalog"),
    ] {
        fs::create_dir_all(directory).unwrap();
    }
    let fixture_root = fixture.0.canonicalize().unwrap();
    // This integration target uses a single fixture and owns its process source roots.
    unsafe {
        std::env::set_var("AICX_HOME", aicx_home.canonicalize().unwrap());
    }
    aicx::source_path::configure_source_root(Some(fixture_root.clone())).unwrap();

    let mut catalog = String::new();
    for (id, project, catalog_cwd, recorded_cwd) in [
        (VISIBLE, "fixture-org/visible", &visible, &visible),
        (HIDDEN, "fixture-org/hidden", &hidden, &hidden),
        (FRAME_ONLY, "fixture-org/visible", &visible, &hidden),
    ] {
        let source = sources.join(format!("{id}.jsonl"));
        let row = json!({
            "type":"user", "sessionId":id, "cwd":recorded_cwd,
            "timestamp":"2026-01-02T11:00:00Z",
            "message":{"role":"user","content":"Decision: retain this synthetic value"}
        });
        fs::write(&source, format!("{row}\n")).unwrap();
        catalog.push_str(&format!(
            "{}\n",
            json!({
                "schema": aicx::catalog::CATALOG_SCHEMA, "session_id": id, "agent": "claude",
                "project":project, "cwd":catalog_cwd, "source_path":source, "date":"2026-01-02"
            })
        ));
    }
    fs::write(aicx::catalog::sessions_path_for(&aicx_home), catalog).unwrap();
    let policy = aicx_home.join(".aicxignore");
    fs::write(&policy, format!("{}\n", hidden.display())).unwrap();

    let list = |project| {
        aicx::mcp_session::list_sessions(ListSessionsRequest {
            user_home: &fixture_root,
            aicx_home: &aicx_home,
            project,
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            agent: Some("claude"),
            hours: 0,
            since: None,
            limit: 20,
        })
    };
    let all = list(None).unwrap();
    assert_eq!(all.scanned, 1);
    assert_eq!(all.sessions[0].session_id, VISIBLE);
    for project in ["hidden", "unknown"] {
        let SessionSurfaceError::InvalidParams { payload, .. } = list(Some(project)).unwrap_err()
        else {
            panic!("expected project lookup error");
        };
        assert_eq!(payload["error"], "project_not_found");
        assert_eq!(payload["candidates"], json!([]));
    }
    assert!(
        read_context_chunk_at(&aicx_home, &format!("{VISIBLE}.jsonl"), None)
            .unwrap()
            .content
            .contains("retain this synthetic value")
    );
    for id in [HIDDEN, FRAME_ONLY, MISSING] {
        let error = read_context_chunk_at(&aicx_home, &format!("{id}.jsonl"), None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            error.replace(id, "fixture-id"),
            "chunk not found: fixture-id.jsonl"
        );
    }

    let typed = |id: &str, text: &str| {
        json!({
            "schema":"codescribe.agent-user-message.v1", "name":"Reader",
            "provider":"claude-code", "provider_session_id":id,
            "recipients":[{"name":"Reader","provider":"claude-code","provider_session_id":id}],
            "emitted_at":"2026-01-02T11:20:00Z", "text":text
        })
    };
    fs::write(
        ledger_dir.join("channel-2.jsonl"),
        format!(
            "{}\n{}\n",
            typed(VISIBLE, "visible addressed example"),
            typed(HIDDEN, "hidden addressed example")
        ),
    )
    .unwrap();
    let pack = aicx::mcp_session::continuity_pack_as(
        ContinuityRequest {
            aicx_home: &aicx_home,
            project: Some("fixture-org/visible"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            hours: 24,
            until: Some("2026-01-02T12:00:00Z".parse().unwrap()),
            for_inject: false,
            distill_mixed: false,
        },
        Some("Reader"),
    )
    .unwrap();
    assert!(pack.markdown.contains("visible addressed example"));
    assert!(!pack.markdown.contains("hidden addressed example"));

    for malformed in [b"~/hidden/*\n".as_slice(), b"[invalid\n", b"\xff"] {
        fs::write(&policy, malformed).unwrap();
        assert!(list(None).is_err());
    }
    #[cfg(unix)]
    {
        fs::remove_file(&policy).unwrap();
        std::os::unix::fs::symlink(aicx_home.join("absent-policy"), &policy).unwrap();
        assert!(list(None).is_err());
        assert!(aicx::legacy_archive::load_ignore_matcher_at(&aicx_home).is_err());
    }
}
