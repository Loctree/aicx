use super::*;
use chrono::TimeZone;

#[test]
#[cfg(feature = "app")]
fn recent_fatal_completeness_is_classified_as_in_flight() {
    let now_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    assert!(is_in_flight_failure(
        now_nanos,
        "session parse failed with Fatal completeness"
    ));
    assert!(!is_in_flight_failure(
        now_nanos,
        "validation failed: opaque_boundary"
    ));
}

#[test]
#[cfg(feature = "app")]
fn stale_fatal_completeness_is_not_mislabeled_in_flight() {
    let old_nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .saturating_sub(StdDuration::from_secs(10 * 60))
        .as_nanos();
    assert!(!is_in_flight_failure(
        old_nanos,
        "session parse failed with Fatal completeness"
    ));
}

#[test]
#[cfg(feature = "app")]
fn duplicate_session_sources_are_ordered_freshest_first() {
    fn source(source_id: &str, modified_unix_nanos: u128) -> crate::session_catalog::CatalogSource {
        crate::session_catalog::CatalogSource {
            agent: crate::session_catalog::AgentKind::Codex,
            source_id: source_id.to_owned(),
            logical_session_id: Some("session-dup".to_owned()),
            aliases: Vec::new(),
            filename_aliases: Vec::new(),
            scoped_children: Vec::new(),
            path: std::path::PathBuf::from(format!("/tmp/{source_id}.jsonl")),
            identity_inferred: false,
            fingerprint: crate::session_catalog::SourceFingerprint {
                len: 1,
                modified_unix_nanos,
                bundle_fingerprint: None,
                physical_identity: Vec::new(),
            },
            header_truncated: false,
        }
    }
    let mut sources = vec![
        source("stale-archived-copy", 100),
        source("fresh-live-rollout", 300),
        source("middle-copy", 200),
    ];
    order_sources_freshest_first(&mut sources);
    let order: Vec<&str> = sources
        .iter()
        .map(|source| source.source_id.as_str())
        .collect();
    assert_eq!(
        order,
        vec!["fresh-live-rollout", "middle-copy", "stale-archived-copy"],
        "the freshest physical copy must be parsed first so the per-batch \
         session-id guard drops the older duplicates"
    );
}

#[test]
#[cfg(feature = "app")]
fn session_selection_uses_watermark_as_retry_window_floor() {
    let cutoff = Utc.with_ymd_and_hms(2026, 7, 13, 0, 0, 0).unwrap();
    let watermark = Utc.with_ymd_and_hms(2026, 7, 14, 0, 0, 0).unwrap();
    let config = ExtractionConfig {
        project_filter: Vec::new(),
        cutoff,
        include_assistant: true,
        watermark: Some(watermark),
    };
    let before = (watermark.timestamp_nanos_opt().unwrap() - 1) as u128;
    let after = (watermark.timestamp_nanos_opt().unwrap() + 1) as u128;
    assert!(!source_is_selected(before, &config));
    assert!(source_is_selected(after, &config));
}

#[test]
fn test_conversation_first_excludes_reasoning() {
    let entries = vec![
        TimelineEntry {
            timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 0, 0).unwrap(),
            agent: "claude".to_string(),
            session_id: "sess1".to_string(),
            role: "user".to_string(),
            message: "Fix the auth middleware".to_string(),
            branch: Some("main".to_string()),
            cwd: Some("/home/user/myrepo".to_string()),
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: None,
            source_path: None,
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
            frame_class: None,
            lineage_origin: None,
            frame_kind: None,
        },
        TimelineEntry {
            timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 0, 30).unwrap(),
            agent: "claude".to_string(),
            session_id: "sess1".to_string(),
            role: "assistant".to_string(),
            message: "I'll refactor the auth module to use JWT tokens.".to_string(),
            branch: Some("main".to_string()),
            cwd: Some("/home/user/myrepo".to_string()),
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: None,
            source_path: None,
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
            frame_class: None,
            lineage_origin: None,
            frame_kind: None,
        },
        TimelineEntry {
            timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 1, 0).unwrap(),
            agent: "codex".to_string(),
            session_id: "sess2".to_string(),
            role: "reasoning".to_string(),
            message: "Thinking about the best approach...".to_string(),
            branch: None,
            cwd: Some("/home/user/myrepo".to_string()),
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: None,
            source_path: None,
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
            frame_class: None,
            lineage_origin: None,
            frame_kind: None,
        },
        TimelineEntry {
            timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 1, 30).unwrap(),
            agent: "gemini".to_string(),
            session_id: "sess3".to_string(),
            role: "reasoning".to_string(),
            message: "**Analysis**: Checking dependencies".to_string(),
            branch: None,
            cwd: Some("/home/user/myrepo".to_string()),
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: None,
            source_path: None,
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
            frame_class: None,
            lineage_origin: None,
            frame_kind: None,
        },
    ];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 2);
    assert_eq!(conv[0].role, "user");
    assert_eq!(conv[0].message, "Fix the auth middleware");
    assert_eq!(conv[1].role, "assistant");
    assert_eq!(
        conv[1].message,
        "I'll refactor the auth module to use JWT tokens."
    );
    assert!(conv.iter().all(|m| m.role != "reasoning"));
}

#[test]
fn test_conversation_first_preserves_full_messages() {
    let long_msg = "A".repeat(50_000);
    let entries = vec![TimelineEntry {
        timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 0, 0).unwrap(),
        agent: "claude".to_string(),
        session_id: "sess1".to_string(),
        role: "user".to_string(),
        message: long_msg.clone(),
        branch: None,
        cwd: None,
        scope_conflict: false,
        scope_unattributed: false,
        scope_workdirs: Vec::new(),
        session_kind: None,
        timestamp_source: None,
        source_path: None,
        source_sha256: None,
        source_line_span: None,
        utterance_provenance: None,
        frame_class: None,
        lineage_origin: None,
        frame_kind: None,
    }];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 1);
    assert_eq!(conv[0].message.len(), 50_000);
    assert_eq!(conv[0].message, long_msg);
}

#[test]
fn test_conversation_first_repo_project_identity() {
    let entries = vec![
        TimelineEntry {
            timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 0, 0).unwrap(),
            agent: "claude".to_string(),
            session_id: "sess1".to_string(),
            role: "user".to_string(),
            message: "hello".to_string(),
            branch: None,
            cwd: Some("/Users/user/hosted/vetcoders/ai-contexters".to_string()),
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: None,
            source_path: None,
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
            frame_class: None,
            lineage_origin: None,
            frame_kind: None,
        },
        TimelineEntry {
            timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 1, 0).unwrap(),
            agent: "codex".to_string(),
            session_id: "sess2".to_string(),
            role: "assistant".to_string(),
            message: "world".to_string(),
            branch: None,
            cwd: None,
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: None,
            source_path: None,
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
            frame_class: None,
            lineage_origin: None,
            frame_kind: None,
        },
    ];

    let conv = to_conversation(&entries, &["ai-contexters".to_string()]);
    assert_eq!(conv[0].repo_project, "ai-contexters");
    assert_eq!(conv[1].repo_project, "ai-contexters");
    assert_eq!(
        conv[0].source_path.as_deref(),
        Some("/Users/user/hosted/vetcoders/ai-contexters")
    );
    assert!(conv[1].source_path.is_none());
}

#[test]
fn test_conversation_first_preserves_provenance() {
    let entries = vec![TimelineEntry {
        timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 14, 30, 0).unwrap(),
        agent: "claude".to_string(),
        session_id: "abc12345-6789-session-uuid".to_string(),
        role: "user".to_string(),
        message: "Deploy to production".to_string(),
        branch: Some("release/v2".to_string()),
        cwd: Some("/home/user/project".to_string()),
        scope_conflict: false,
        scope_unattributed: false,
        scope_workdirs: Vec::new(),
        session_kind: None,
        timestamp_source: None,
        source_path: None,
        source_sha256: None,
        source_line_span: None,
        utterance_provenance: None,
        frame_class: None,
        lineage_origin: None,
        frame_kind: None,
    }];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 1);
    let msg = &conv[0];
    assert_eq!(msg.session_id, "abc12345-6789-session-uuid");
    assert_eq!(msg.agent, "claude");
    assert_eq!(msg.branch.as_deref(), Some("release/v2"));
    assert_eq!(
        msg.timestamp,
        Utc.with_ymd_and_hms(2026, 3, 21, 14, 30, 0).unwrap()
    );
}

fn conversation_entry(session_id: &str, role: &str, message: &str, second: u32) -> TimelineEntry {
    conversation_entry_agent("claude", session_id, role, message, second)
}

fn conversation_entry_agent(
    agent: &str,
    session_id: &str,
    role: &str,
    message: &str,
    second: u32,
) -> TimelineEntry {
    TimelineEntry {
        timestamp: Utc.with_ymd_and_hms(2026, 3, 21, 10, 0, second).unwrap(),
        agent: agent.to_string(),
        session_id: session_id.to_string(),
        role: role.to_string(),
        message: message.to_string(),
        branch: None,
        cwd: None,
        scope_conflict: false,
        scope_unattributed: false,
        scope_workdirs: Vec::new(),
        session_kind: None,
        timestamp_source: None,
        source_path: None,
        source_sha256: None,
        source_line_span: None,
        utterance_provenance: None,
        frame_class: None,
        lineage_origin: None,
        frame_kind: None,
    }
}

#[test]
fn test_conversation_exact_short_duplicate_user_within_2s_is_dropped() {
    let entries = vec![
        conversation_entry("sess1", "user", "Hello agent", 0),
        conversation_entry("sess1", "user", "  Hello agent  ", 1),
    ];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 1);
    assert_eq!(conv[0].message, "Hello agent");
}

#[test]
fn test_conversation_extract_stats_counts_exact_short_duplicate_drop() {
    let entries = vec![
        conversation_entry("sess1", "user", "Hello agent", 0),
        conversation_entry("sess1", "user", "Hello agent", 1),
    ];

    let projection = to_conversation_with_stats(&entries, &[]);
    assert_eq!(projection.messages.len(), 1);
    assert_eq!(projection.exact_short_duplicates_dropped, 1);
}

#[test]
fn test_conversation_extract_stats_zero_without_duplicate() {
    let entries = vec![
        conversation_entry("sess1", "user", "Hello agent", 0),
        conversation_entry("sess1", "assistant", "Hello user", 1),
    ];

    let projection = to_conversation_with_stats(&entries, &[]);
    assert_eq!(projection.messages.len(), 2);
    assert_eq!(projection.exact_short_duplicates_dropped, 0);
}

#[test]
fn test_conversation_exact_short_duplicate_user_after_2s_is_kept() {
    let entries = vec![
        conversation_entry("sess1", "user", "Hello agent", 0),
        conversation_entry("sess1", "user", "Hello agent", 3),
    ];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 2);
}

#[test]
fn test_conversation_different_short_user_within_2s_is_kept() {
    let entries = vec![
        conversation_entry("sess1", "user", "Hello agent", 0),
        conversation_entry("sess1", "user", "Hello other agent", 1),
    ];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 2);
}

#[test]
fn test_conversation_long_exact_duplicate_user_within_2s_is_kept() {
    let long = "A".repeat(1001);
    let entries = vec![
        conversation_entry("sess1", "user", &long, 0),
        conversation_entry("sess1", "user", &long, 1),
    ];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 2);
}

#[test]
fn test_conversation_exact_short_duplicate_assistant_within_2s_is_kept() {
    let entries = vec![
        conversation_entry("sess1", "assistant", "Sure.", 0),
        conversation_entry("sess1", "assistant", "Sure.", 1),
    ];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 2);
}

#[test]
fn test_conversation_message_kind_defaults_to_conversation() {
    let entries = vec![conversation_entry("sess1", "user", "Hello agent", 0)];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv[0].message_kind, MessageKind::Conversation);
    assert_eq!(conv[0].collapse_stub_kind, None);
}

#[test]
fn test_conversation_message_kind_serializes_to_json_metadata() {
    let entries = vec![conversation_entry("sess1", "user", "Hello agent", 0)];

    let conv = to_conversation(&entries, &[]);
    let value = serde_json::to_value(&conv[0]).unwrap();
    assert_eq!(value["message_kind"], "conversation");
    assert!(value.get("collapse_stub_kind").is_none());
}

#[test]
fn test_conversation_message_kind_detects_workflow_prompt() {
    let message = "run_id: run-1\nprompt_id: prompt-1\nstatus: prompt\nPerform the vc-review task\nReport path: /tmp/report.md";
    let entries = vec![conversation_entry("sess1", "user", message, 0)];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv[0].message_kind, MessageKind::WorkflowPrompt);
    assert_eq!(conv[0].collapse_stub_kind, None);
}

#[test]
fn test_conversation_message_kind_detects_continuation_summary() {
    let entries = vec![conversation_entry(
        "sess1",
        "user",
        "This session is being continued from an earlier conversation.",
        0,
    )];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv[0].message_kind, MessageKind::ContinuationSummary);
    assert_eq!(conv[0].collapse_stub_kind, None);
}

#[test]
fn test_conversation_message_kind_detects_skill_ref_stub() {
    let entries = vec![conversation_entry(
        "sess1",
        "user",
        "  <skill-ref: repeated content>",
        0,
    )];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv[0].message_kind, MessageKind::CollapseStub);
    assert_eq!(conv[0].collapse_stub_kind, Some(CollapseStubKind::SkillRef));
}

#[test]
fn test_conversation_message_kind_detects_dedup_ref_stub() {
    let entries = vec![conversation_entry(
        "sess1",
        "assistant",
        "<dedup-ref: repeated content>",
        0,
    )];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv[0].message_kind, MessageKind::CollapseStub);
    assert_eq!(conv[0].collapse_stub_kind, Some(CollapseStubKind::DedupRef));
}

#[test]
fn test_conversation_message_kind_does_not_mark_inline_dedup_ref_as_stub() {
    let entries = vec![conversation_entry(
        "sess1",
        "user",
        "Normal text mentioning <dedup-ref: but not as a stub.",
        0,
    )];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv[0].message_kind, MessageKind::Conversation);
    assert_eq!(conv[0].collapse_stub_kind, None);
}

#[test]
fn test_conversation_exact_short_duplicate_key_includes_agent() {
    // Two extractors can emit the same fallback session id (for example
    // claude history and codex history both fall back to "history" when
    // no `sessionId` is present). Without the agent in the dedup key,
    // identical short prompts within 2 s from unrelated agent streams
    // would be merged. Verify both messages survive.
    let entries = vec![
        conversation_entry_agent("claude", "history", "user", "ping", 0),
        conversation_entry_agent("codex", "history", "user", "ping", 1),
    ];

    let conv = to_conversation(&entries, &[]);
    assert_eq!(conv.len(), 2, "agent must be part of the dedup key");
}

/// End-to-end: a message the operator submits while a turn is running reaches
/// `--conversation`. It exists in the Claude JSONL only as a `queue-operation`
/// enqueue record, so any loss between the adapter and this projection is
/// silent and permanent.
#[test]
#[cfg(feature = "app")]
fn test_conversation_recovers_mid_turn_queued_operator_message() {
    use aicx_parser::engine::{SourceArtifact, SourceFraming, SourceHandle};

    const SESSION: &str = "fa402f42-0000-4000-8000-35da5a4d8707";
    let body = [
        serde_json::json!({
            "type": "user",
            "message": {"role": "user", "content": "pokaz mi ten hook"},
            "sessionId": SESSION,
            "cwd": "/Users/user/Git/aicx",
            "timestamp": "2026-07-30T10:24:00.000Z",
        }),
        serde_json::json!({
            "type": "assistant",
            "message": {
                "role": "assistant",
                "model": "claude-opus-5",
                "content": [{"type": "text", "text": "Juz czytam."}],
            },
            "sessionId": SESSION,
            "timestamp": "2026-07-30T10:24:10.000Z",
        }),
        // Submitted while the assistant was still working.
        serde_json::json!({
            "type": "queue-operation",
            "operation": "enqueue",
            "content": "chodzmi mi o zawartosc, tresc tego co daje pre/post compact hook",
            "sessionId": SESSION,
            "timestamp": "2026-07-30T10:25:00.883Z",
        }),
        serde_json::json!({
            "type": "queue-operation",
            "operation": "remove",
            "content": "chodzmi mi o zawartosc, tresc tego co daje pre/post compact hook",
            "sessionId": SESSION,
            "timestamp": "2026-07-30T10:25:16.862Z",
        }),
    ]
    .iter()
    .fold(String::new(), |mut body, row| {
        body.push_str(&row.to_string());
        body.push('\n');
        body
    });

    let artifact =
        SourceArtifact::memory("session.jsonl", body.into_bytes(), SourceFraming::JsonLines)
            .expect("memory artifact");
    let handle = SourceHandle::new(
        aicx_parser::engine::AgentKind::Claude,
        SESSION,
        Some(SESSION.to_owned()),
        vec![artifact],
    )
    .expect("source handle");
    let session = crate::parser_dispatch::parse_handle(&handle).expect("parse");
    let entries = crate::output::timeline_entries_from_model(session.model());

    let conv = to_conversation(&entries, &[]);
    let user_messages: Vec<&str> = conv
        .iter()
        .filter(|message| message.role == "user")
        .map(|message| message.message.as_str())
        .collect();
    assert_eq!(
        user_messages,
        vec![
            "pokaz mi ten hook",
            "chodzmi mi o zawartosc, tresc tego co daje pre/post compact hook",
        ],
        "the mid-turn message must survive the whole extract pipeline"
    );
    let recovered = conv
        .iter()
        .find(|message| message.message.starts_with("chodzmi mi"))
        .expect("mid-turn message");
    assert_eq!(
        recovered.timestamp,
        Utc.with_ymd_and_hms(2026, 7, 30, 10, 25, 0).unwrap() + chrono::Duration::milliseconds(883),
        "it keeps the moment it was submitted, not the moment it was delivered"
    );
}
