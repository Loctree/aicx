#[path = "../src/session_catalog.rs"]
mod session_catalog;
#[path = "../src/uuid_shape.rs"]
mod uuid_shape;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use session_catalog::{
    AgentKind, CatalogError, MAX_HEADER_BYTES, MatchKind, PhysicalLookup, SessionCatalog,
};

const UUID_A: &str = "019f0000-1111-7111-8111-000000000001";
const UUID_B: &str = "019f0000-2222-7222-8222-000000000002";
const UUID_C: &str = "019f9999-3333-7333-8333-000000000003";

struct TestRoot(PathBuf);

impl TestRoot {
    fn new(label: &str) -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "aicx-session-catalog-{label}-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, relative: impl AsRef<Path>, content: &str) -> PathBuf {
        let path = self.0.join(relative);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for TestRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn codex_meta(id: &str) -> String {
    format!(r#"{{"type":"session_meta","payload":{{"id":"{id}"}}}}"#)
}

#[test]
fn exact_suffix_filename_alias_prefix_ambiguity_and_missing_are_deterministic() {
    let root = TestRoot::new("resolution-table");
    let stem_a = format!("rollout-2026-07-13T01-02-03-{UUID_A}");
    root.write(
        format!("2026/07/13/{stem_a}.jsonl"),
        &codex_meta("logical-a"),
    );

    let catalog = SessionCatalog::new(AgentKind::Codex, root.path()).unwrap();
    let filename_a = format!("{stem_a}.jsonl");
    let cases = [
        (UUID_A, MatchKind::ExactSourceId),
        (stem_a.as_str(), MatchKind::ExactFilenameAlias),
        (filename_a.as_str(), MatchKind::ExactFilenameAlias),
        ("000000000001", MatchKind::UuidSuffix),
        ("019f0000-1", MatchKind::UniquePrefix),
        ("logical-a", MatchKind::ExactLogicalId),
    ];
    for (query, expected) in cases {
        let resolved = catalog.resolve(query).unwrap();
        assert_eq!(resolved.source.source_id, UUID_A);
        assert_eq!(resolved.matched_by, expected, "query={query}");
    }

    let missing = catalog.resolve("not-present").unwrap_err();
    assert!(matches!(missing, CatalogError::Missing { .. }));

    root.write(
        format!("2026/07/14/rollout-2026-07-14T01-02-03-{UUID_B}.jsonl"),
        &codex_meta("logical-b"),
    );
    let ambiguous = catalog.resolve("019f0000").unwrap_err();
    let CatalogError::Ambiguous { candidates, .. } = ambiguous else {
        panic!("expected ambiguity");
    };
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.source_id.as_str())
            .collect::<Vec<_>>(),
        vec![UUID_A, UUID_B]
    );
}

#[test]
fn filename_uuid_owns_source_while_root_drift_and_children_stay_explicit() {
    let root = TestRoot::new("drift-matrix");
    root.write(
        format!("{UUID_A}.jsonl"),
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"root-before-compact\"}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"child-agent-id\",\"isSidechain\":true,\"parentSessionId\":\"root-before-compact\"}\n",
            "{\"type\":\"user\",\"sessionId\":\"root-after-resume\"}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"root-after-compact\"}\n",
        ),
    );
    root.write(
        "physical-without-uuid.jsonl",
        concat!(
            "{\"type\":\"user\",\"sessionId\":\"first-root-id\"}\n",
            "{\"type\":\"assistant\",\"sessionId\":\"later-root-id\"}\n",
        ),
    );

    let catalog = SessionCatalog::new(AgentKind::Claude, root.path()).unwrap();
    let mut progress = Vec::new();
    let scan = catalog.scan_with_stats_and_progress(|stats| progress.push(stats.clone()));
    let scanned = scan.result.unwrap();
    assert_eq!(scanned.len(), 2);
    assert_eq!(scan.stats.files_opened, 2);
    assert_eq!(scan.stats.body_reads, 0);
    assert!(
        progress.windows(2).all(
            |pair| pair[0].directories_visited <= pair[1].directories_visited
                && pair[0].files_opened <= pair[1].files_opened
        ),
        "progress counters must be monotonic: {progress:?}"
    );
    assert_eq!(progress.last(), Some(&scan.stats));
    let drifted = catalog.resolve("root-after-compact").unwrap();
    assert_eq!(drifted.source.source_id, UUID_A);
    assert_eq!(
        drifted.source.logical_session_id.as_deref(),
        Some("root-before-compact")
    );
    assert_eq!(
        drifted.source.aliases,
        vec!["root-after-resume", "root-after-compact"]
    );
    assert_eq!(drifted.source.scoped_children.len(), 1);
    assert_eq!(drifted.source.scoped_children[0].id, "child-agent-id");
    assert_eq!(
        drifted.source.scoped_children[0].parent_id.as_deref(),
        Some("root-before-compact")
    );
    assert!(catalog.resolve("child-agent-id").is_err());

    let no_uuid = catalog.resolve("later-root-id").unwrap();
    assert_eq!(no_uuid.source.source_id, "first-root-id");
    assert_eq!(no_uuid.source.aliases, vec!["later-root-id"]);
    assert!(!no_uuid.source.identity_inferred);
}

#[test]
fn missing_record_id_uses_validated_source_identity_without_fabricating_logical_id() {
    let root = TestRoot::new("missing-id");
    root.write(
        "189-missing-id.jsonl",
        "{\"type\":\"user\",\"message\":{}}\n",
    );

    let catalog = SessionCatalog::new(AgentKind::Claude, root.path()).unwrap();
    let resolved = catalog.resolve("189-missing-id").unwrap();
    assert_eq!(resolved.source.source_id, "189-missing-id");
    assert!(resolved.source.logical_session_id.is_none());
    assert!(resolved.source.aliases.is_empty());
    assert!(resolved.source.identity_inferred);
}

#[test]
fn alias_collision_is_an_error_with_sorted_candidates_regardless_of_creation_order() {
    let orders = [[UUID_B, UUID_A], [UUID_A, UUID_B]];
    let mut observed = Vec::new();
    for (run, order) in orders.into_iter().enumerate() {
        let root = TestRoot::new(&format!("alias-order-{run}"));
        for (index, id) in order.into_iter().enumerate() {
            root.write(
                format!("dir-{index}/rollout-2026-07-13T01-02-0{index}-{id}.jsonl"),
                &codex_meta("shared-resume-alias"),
            );
        }
        let catalog = SessionCatalog::new(AgentKind::Codex, root.path()).unwrap();
        let CatalogError::Ambiguous { candidates, .. } =
            catalog.resolve("shared-resume-alias").unwrap_err()
        else {
            panic!("expected alias collision");
        };
        observed.push(
            candidates
                .into_iter()
                .map(|candidate| candidate.source_id)
                .collect::<Vec<_>>(),
        );
    }
    assert_eq!(observed[0], vec![UUID_A, UUID_B]);
    assert_eq!(observed[0], observed[1]);
}

#[test]
fn exact_filename_uuid_opens_only_the_selected_header_among_3000_unrelated_sources() {
    let root = TestRoot::new("scale");
    for index in 0..3000_u32 {
        let id = format!("aaaaaaaa-bbbb-7ccc-8ddd-{index:012x}");
        root.write(format!("bulk/{id}.jsonl"), "{}\n");
    }
    root.write(
        format!("target/{UUID_C}.jsonl"),
        &codex_meta("target-logical"),
    );

    let catalog = SessionCatalog::new(AgentKind::Codex, root.path()).unwrap();
    let lookup = catalog.resolve_with_stats(UUID_C);
    assert_eq!(lookup.result.unwrap().source.source_id, UUID_C);
    assert_eq!(lookup.stats.metadata_candidates, 3001);
    assert_eq!(lookup.stats.files_opened, 1);
    assert!(lookup.stats.header_bytes_read <= MAX_HEADER_BYTES);
    assert_eq!(lookup.stats.body_reads, 0);
}

#[test]
fn bounded_header_reader_never_crosses_byte_cap() {
    let root = TestRoot::new("bounded-header");
    let huge = format!("{{\"padding\":\"{}\"}}\n", "x".repeat(MAX_HEADER_BYTES * 2));
    root.write("huge-header.jsonl", &huge);

    let catalog = SessionCatalog::new(AgentKind::Claude, root.path()).unwrap();
    let lookup = catalog.resolve_with_stats("huge-header");
    let resolved = lookup.result.unwrap();
    assert!(resolved.source.identity_inferred);
    assert!(resolved.source.header_truncated);
    assert_eq!(lookup.stats.files_opened, 1);
    assert!(lookup.stats.header_bytes_read <= MAX_HEADER_BYTES);
    assert_eq!(lookup.stats.body_reads, 0);
}

#[cfg(unix)]
#[test]
fn symlinks_and_traversal_queries_are_rejected_without_following_targets() {
    use std::os::unix::fs::symlink;

    let root = TestRoot::new("path-adversarial");
    let outside = TestRoot::new("outside-target");
    let target = outside.write("outside.jsonl", &codex_meta(UUID_A));
    symlink(&target, root.path().join(format!("{UUID_A}.jsonl"))).unwrap();

    let catalog = SessionCatalog::new(AgentKind::Codex, root.path()).unwrap();
    let traversal = catalog.resolve("../outside").unwrap_err();
    assert!(matches!(traversal, CatalogError::InvalidQuery(_)));

    let lookup = catalog.resolve_with_stats(UUID_A);
    assert!(matches!(lookup.result, Err(CatalogError::Missing { .. })));
    assert_eq!(lookup.stats.files_opened, 0);
    assert_eq!(lookup.stats.rejected_paths, 1);
}

#[test]
fn every_lookup_refreshes_metadata_so_add_remove_rename_and_rewrite_cannot_go_stale() {
    let root = TestRoot::new("refresh");
    let first = root.write(format!("{UUID_A}.jsonl"), &codex_meta("alias-old"));
    let catalog = SessionCatalog::new(AgentKind::Codex, root.path()).unwrap();

    let initial = catalog.resolve("alias-old").unwrap();
    let initial_fingerprint = initial.source.fingerprint;
    fs::write(
        &first,
        format!("{}\n{}", codex_meta("alias-new"), "{}".repeat(8)),
    )
    .unwrap();
    let rewritten = catalog.resolve("alias-new").unwrap();
    assert_ne!(rewritten.source.fingerprint, initial_fingerprint);
    assert!(catalog.resolve("alias-old").is_err());

    fs::remove_file(&first).unwrap();
    let second = root.write(format!("{UUID_B}.jsonl"), &codex_meta("second-alias"));
    assert!(catalog.resolve(UUID_A).is_err());
    assert_eq!(catalog.resolve(UUID_B).unwrap().source.source_id, UUID_B);

    let renamed = root.path().join(format!("{UUID_C}.jsonl"));
    fs::rename(second, &renamed).unwrap();
    assert!(catalog.resolve(UUID_B).is_err());
    assert_eq!(catalog.resolve(UUID_C).unwrap().source.source_id, UUID_C);
}

#[test]
fn grok_session_dir_prefers_chat_history_over_telemetry_streams() {
    let root = TestRoot::new("grok-multistream");
    let encoded_cwd = "%2FVolumes%2Fvc-workspace%2Fvetcoders%2Fcodescribe";
    let session_rel = format!("{encoded_cwd}/{UUID_A}");
    // Conversation stream — no embedded session id; identity is the parent dir.
    root.write(
        format!("{session_rel}/chat_history.jsonl"),
        r#"{"type":"user","content":"hello from chat"}
{"type":"assistant","content":"hi back"}
"#,
    );
    // Telemetry streams that *do* embed session_id — must never win identity.
    root.write(
        format!("{session_rel}/events.jsonl"),
        &format!(
            r#"{{"ts":"2026-07-23T00:00:00Z","type":"turn_started","session_id":"{UUID_A}"}}
{{"ts":"2026-07-23T00:00:01Z","type":"phase_changed","phase":"idle"}}
"#
        ),
    );
    root.write(
        format!("{session_rel}/hunk_records.jsonl"),
        &format!(r#"{{"sessionId":"{UUID_A}","hunkId":"h1","filePath":"/tmp/x"}}"#),
    );
    root.write(
        format!("{session_rel}/updates.jsonl"),
        &format!(r#"{{"timestamp":1,"method":"x","params":{{"sessionId":"{UUID_A}"}}}}"#),
    );

    let catalog = SessionCatalog::new(AgentKind::Grok, root.path()).unwrap();
    let resolved = catalog.resolve(UUID_A).unwrap();
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(resolved.source.source_id, UUID_A);
    assert!(
        resolved
            .source
            .path
            .ends_with(format!("{UUID_A}/chat_history.jsonl")),
        "expected chat_history primary, got {}",
        resolved.source.path.display()
    );

    let scanned = catalog.scan_with_stats().result.unwrap();
    assert_eq!(scanned.len(), 1, "only chat_history must be cataloged");
    assert!(scanned[0].path.file_name().and_then(|n| n.to_str()) == Some("chat_history.jsonl"));
}

#[test]
fn scan_matrix_covers_all_agent_header_shapes() {
    let fixtures = [
        (
            AgentKind::Codex,
            UUID_A,
            codex_meta("codex-logical"),
            "codex-logical",
        ),
        (
            AgentKind::Claude,
            "claude-file",
            "{\"sessionId\":\"claude-logical\"}".to_string(),
            "claude-logical",
        ),
        (
            AgentKind::Gemini,
            "gemini-file",
            "{\"sessionId\":\"gemini-logical\"}".to_string(),
            "gemini-logical",
        ),
        (
            AgentKind::Junie,
            "junie-file",
            "{\"session_id\":\"junie-logical\"}".to_string(),
            "junie-logical",
        ),
    ];

    for (agent, stem, content, logical) in fixtures {
        let root = TestRoot::new(agent.as_str());
        // Gemini conversations live under `<project>/chats/`; a `.json` at any
        // other depth is a log or a checkpoint and is not a catalog candidate.
        let relative = if agent == AgentKind::Gemini {
            format!("proj/chats/{stem}.json")
        } else {
            format!("{stem}.jsonl")
        };
        root.write(relative, &content);
        let catalog = SessionCatalog::new(agent, root.path()).unwrap();
        let resolved = catalog.resolve(logical).unwrap();
        assert_eq!(
            resolved.source.logical_session_id.as_deref(),
            Some(logical),
            "agent={agent}"
        );
    }

    // Grok: primary stream is always `chat_history.jsonl`; session identity is
    // the parent directory UUID (body lines carry no session_id).
    let root = TestRoot::new("grok-header-shape");
    root.write(
        format!("{UUID_A}/chat_history.jsonl"),
        r#"{"type":"user","content":"grok-header"}
{"type":"assistant","content":"ack"}
"#,
    );
    let catalog = SessionCatalog::new(AgentKind::Grok, root.path()).unwrap();
    let resolved = catalog.resolve(UUID_A).unwrap();
    assert_eq!(resolved.source.source_id, UUID_A);
    assert!(
        resolved
            .source
            .path
            .ends_with(format!("{UUID_A}/chat_history.jsonl"))
    );
}

#[test]
fn cursor_transcript_identity_lives_on_filename_under_agent_transcripts() {
    let root = TestRoot::new("cursor-transcript-shape");
    let project_rel = "Volumes-vc-workspace-vetcoders-vc-frame";
    root.write(
        format!("{project_rel}/agent-transcripts/{UUID_A}/{UUID_A}.jsonl"),
        r#"{"role":"user","message":{"content":[{"type":"text","text":"hej"}]}}
{"role":"assistant","message":{"content":[{"type":"text","text":"ack"}]}}
{"type":"turn_ended","status":"success"}
"#,
    );
    // Sibling project material is never a candidate: agent-tools output is a
    // jsonl OUTSIDE agent-transcripts, repo.json fails the extension filter.
    root.write(
        format!("{project_rel}/agent-tools/{UUID_B}.jsonl"),
        r#"{"tool":"call","output":"noise"}"#,
    );
    root.write(format!("{project_rel}/repo.json"), r#"{"repo":"meta"}"#);

    let catalog = SessionCatalog::new(AgentKind::Cursor, root.path()).unwrap();
    let scanned = catalog.scan_with_stats().result.unwrap();
    assert_eq!(scanned.len(), 1, "only the agent-transcripts stream admits");

    // Round-trip contract: the transcript filename IS the session id.
    let resolved = catalog.resolve(UUID_A).unwrap();
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(resolved.source.source_id, UUID_A);
    assert!(
        resolved.source.path.ends_with(format!(
            "{project_rel}/agent-transcripts/{UUID_A}/{UUID_A}.jsonl"
        )),
        "expected transcript stream, got {}",
        resolved.source.path.display()
    );

    // The agent-tools jsonl never became identity: its uuid resolves nowhere.
    assert!(matches!(
        catalog.resolve(UUID_B),
        Err(CatalogError::Missing { .. })
    ));
}

#[test]
fn cursor_exact_id_across_projects_keeps_newest_copy_and_distinct_prefix_stays_ambiguous() {
    let root = TestRoot::new("cursor-project-copies");
    let transcript = r#"{"role":"user","message":{"content":[{"type":"text","text":"hej"}]}}
{"role":"assistant","message":{"content":[{"type":"text","text":"ack"}]}}
{"type":"turn_ended","status":"success"}
"#;
    // Newer copy sorts after the stale one, so a path-order pick fails this test.
    let older = root.write(
        format!("aaa-stale-project/agent-transcripts/{UUID_A}/{UUID_A}.jsonl"),
        transcript,
    );
    let newer = root.write(
        format!("zzz-live-project/agent-transcripts/{UUID_A}/{UUID_A}.jsonl"),
        transcript,
    );
    set_mtime(&older, 1_700_000_000);
    set_mtime(&newer, 1_800_000_000);
    root.write(
        format!("mmm-other-project/agent-transcripts/{UUID_B}/{UUID_B}.jsonl"),
        transcript,
    );

    let catalog = SessionCatalog::new(AgentKind::Cursor, root.path()).unwrap();
    let lookup = catalog.resolve_with_stats(UUID_A);
    let resolved = lookup
        .result
        .expect("exact full id across cursor project copies must not be Ambiguous");
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(resolved.source.source_id, UUID_A);
    assert!(
        resolved.source.path.ends_with(format!(
            "zzz-live-project/agent-transcripts/{UUID_A}/{UUID_A}.jsonl"
        )),
        "expected newest project copy, got {}",
        resolved.source.path.display()
    );
    let notice = resolved
        .substitution_notice
        .expect("project-copy choice must be named");
    assert!(
        notice.contains("most complete of 2 cursor project copies"),
        "notice must name how many project copies existed"
    );
    let kept = notice.split("→ ").nth(1).map(str::trim).map(Path::new);
    assert!(
        kept.is_some_and(|path| notice_names_kept_copy(path, "zzz-live-project", UUID_A)),
        "notice must name the kept project copy"
    );
    assert_eq!(
        lookup.stats.files_opened, 2,
        "both copy headers are compared"
    );

    let ambiguous = catalog.resolve("019f0000").unwrap_err();
    let CatalogError::Ambiguous { candidates, .. } = ambiguous else {
        panic!("shared prefix of two different session ids must stay Ambiguous, got {ambiguous:?}");
    };
    let mut ids = candidates
        .iter()
        .map(|candidate| candidate.source_id.as_str())
        .collect::<Vec<_>>();
    ids.sort();
    ids.dedup();
    assert_eq!(ids, vec![UUID_A, UUID_B]);
}

#[test]
fn cursor_exact_id_prefers_complete_older_transcript_over_newer_partial_copy() {
    let root = TestRoot::new("cursor-completeness");
    let turn =
        "{\"role\":\"user\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"ask\"}]}}\n";
    let completed = format!(
        "{}{{\"role\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"complete-copy-final-answer\"}}]}}}}\n",
        turn.repeat(12)
    );
    let complete = root.write(
        format!(".cursor/projects/older-project/agent-transcripts/{UUID_A}/{UUID_A}.jsonl"),
        &completed,
    );
    let partial = root.write(
        format!(".cursor/projects/newer-project/agent-transcripts/{UUID_A}/{UUID_A}.jsonl"),
        &format!(
            "{{\"role\":\"user\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"{}\"}}]}}}}\n",
            "one-long-message ".repeat(2000)
        ),
    );
    assert!(fs::metadata(&partial).unwrap().len() > fs::metadata(&complete).unwrap().len());
    set_mtime(&complete, 1_700_000_000);
    set_mtime(&partial, 1_800_000_000);

    let catalog =
        SessionCatalog::new(AgentKind::Cursor, root.path().join(".cursor/projects")).unwrap();
    let lookup = catalog.resolve_with_stats(UUID_A);
    let resolved = lookup.result.unwrap();
    // Catalog paths are canonical. macOS prefixes `/var` with `/private`, and
    // Windows uses `\\?\` plus the long name, so compare the same file.
    assert_eq!(
        std::fs::canonicalize(&resolved.source.path).expect("canonicalize resolved copy"),
        std::fs::canonicalize(&complete).expect("canonicalize complete copy"),
        "kept copy must be the older complete transcript"
    );
    assert!(
        resolved
            .substitution_notice
            .unwrap()
            .contains("most complete")
    );
    assert_eq!(lookup.stats.files_opened, 2);
    assert_eq!(lookup.stats.body_reads, 0);

    #[cfg(feature = "app")]
    {
        let output_path = root.path().join("conversation.md");
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_aicx"))
            .env("HOME", root.path())
            .env("USERPROFILE", root.path())
            .env("AICX_HOME", root.path().join(".aicx"))
            .env("AICX_ALLOW_TMP", "1")
            .env("AICX_NO_MUTATION_WARN", "1")
            .args([
                "extract",
                "cursor",
                "--session",
                UUID_A,
                "--conversation",
                "-o",
            ])
            .arg(&output_path)
            .output()
            .expect("run real extract CLI");
        assert!(
            output.status.success(),
            "extract failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            fs::read_to_string(output_path)
                .unwrap()
                .contains("complete-copy-final-answer")
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("most complete of 2 cursor project copies")
        );
    }
}

fn notice_names_kept_copy(path: &Path, project: &str, session_id: &str) -> bool {
    let mut parts = path
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let Some(file) = parts.pop() else {
        return false;
    };
    let Some(directory) = parts.pop() else {
        return false;
    };
    let Some(bucket) = parts.pop() else {
        return false;
    };
    let Some(kept_project) = parts.pop() else {
        return false;
    };
    file == format!("{session_id}.jsonl")
        && directory == session_id
        && bucket == "agent-transcripts"
        && kept_project == project
}

fn set_mtime(path: &Path, unix_secs: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(unix_secs))
        .unwrap();
}

#[test]
fn kimi_wire_identity_lives_on_session_dir_scoped_by_lane() {
    let root = TestRoot::new("kimi-wire-shape");
    let session_rel = format!("wd_proj_deadbeef/session_{UUID_A}");
    root.write(
        format!("{session_rel}/agents/main/wire.jsonl"),
        r#"{"type":"metadata","protocol_version":"1.5","created_at":1789296071162}
{"type":"context.append_message","agentId":"main","message":{"role":"user","content":[{"type":"text","text":"hej"}]},"time":1789296071200}
"#,
    );
    root.write(
        format!("{session_rel}/agents/agent-0/wire.jsonl"),
        r#"{"type":"metadata","protocol_version":"1.5","created_at":1789296071162}
"#,
    );
    // Non-conversation material inside the session dir is never a candidate.
    root.write(
        format!("{session_rel}/state.json"),
        r#"{"session":"state"}"#,
    );
    root.write(
        format!("{session_rel}/logs/kimi-code.log"),
        "2026-09-13 log line",
    );

    let catalog = SessionCatalog::new(AgentKind::Kimi, root.path()).unwrap();
    let scanned = catalog.scan_with_stats().result.unwrap();
    assert_eq!(scanned.len(), 2, "one source per agent lane wire");

    // The bare session uuid resolves exactly to the operator (main) lane.
    let resolved = catalog.resolve(UUID_A).unwrap();
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(resolved.source.source_id, UUID_A);
    assert!(
        resolved
            .source
            .path
            .ends_with(format!("{session_rel}/agents/main/wire.jsonl")),
        "expected main lane wire, got {}",
        resolved.source.path.display()
    );

    // Subagent lanes keep their own append-only wire under a scoped id.
    let scoped = format!("{UUID_A}:agent-0");
    let resolved = catalog.resolve(&scoped).unwrap();
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(resolved.source.source_id, scoped);
    assert!(
        resolved
            .source
            .path
            .ends_with(format!("{session_rel}/agents/agent-0/wire.jsonl")),
        "expected subagent lane wire, got {}",
        resolved.source.path.display()
    );
}

#[test]
fn junie_session_identity_lives_on_session_dir() {
    let root = TestRoot::new("junie-session-shape");
    let session_id = "260917-071328-172v";
    let session_rel = format!("session-{session_id}");
    root.write(
        format!("{session_rel}/events.jsonl"),
        r#"{"type":"event","timestamp":"2026-09-17T07:13:28Z","payload":{"kind":"session.start"}}
{"type":"event","timestamp":"2026-09-17T07:13:29Z","payload":{"kind":"user.message","text":"hej"}}
"#,
    );
    // Sibling material in the session dir is never a candidate (.md extension).
    root.write(format!("{session_rel}/transcript.md"), "# transcript\n");

    let catalog = SessionCatalog::new(AgentKind::Junie, root.path()).unwrap();
    let scanned = catalog.scan_with_stats().result.unwrap();
    assert_eq!(scanned.len(), 1, "one source per junie session dir");

    // Round-trip contract: the bare id every catalog surface prints resolves
    // exactly, without any `session-` prefix archaeology.
    let resolved = catalog.resolve(session_id).unwrap();
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(resolved.source.source_id, session_id);
    assert!(
        resolved
            .source
            .path
            .ends_with(format!("{session_rel}/events.jsonl")),
        "expected session events stream, got {}",
        resolved.source.path.display()
    );

    // The prefixed directory name stays paste-friendly as a filename alias.
    let resolved = catalog.resolve(&session_rel).unwrap();
    assert_eq!(resolved.matched_by, MatchKind::ExactFilenameAlias);
    assert_eq!(resolved.source.source_id, session_id);
}

#[test]
fn hot_window_scan_probes_only_fresh_candidates() {
    let root = TestRoot::new("hot-window");
    root.write(
        format!("{UUID_A}.jsonl"),
        "{\"sessionId\":\"hot-logical\"}\n",
    );

    let catalog = SessionCatalog::new(AgentKind::Claude, root.path()).unwrap();

    // Cutoff at epoch: everything is fresh and gets probed.
    let all_fresh = catalog.scan_hot_window(0).unwrap();
    assert_eq!(all_fresh.total_candidates, 1);
    assert_eq!(all_fresh.fresh_sources.len(), 1);
    assert!(all_fresh.newest_modified_unix_nanos.is_some());
    assert_eq!(
        all_fresh.fresh_sources[0].logical_session_id.as_deref(),
        Some("hot-logical")
    );

    // Cutoff in the far future: the walk still counts candidates and reports
    // the newest mtime, but no bounded headers are opened.
    let none_fresh = catalog.scan_hot_window(u128::MAX).unwrap();
    assert_eq!(none_fresh.total_candidates, 1);
    assert!(none_fresh.fresh_sources.is_empty());
    assert_eq!(
        none_fresh.newest_modified_unix_nanos,
        all_fresh.newest_modified_unix_nanos
    );
}

#[test]
fn gemini_catalog_admits_only_conversations_under_chats() {
    // Real `~/.gemini/tmp/<project>/` layout, measured 2026-09-10: 365 of 397
    // JSON files were conversations under `chats/` (top-level `session-*.json`
    // and resumed `chats/<uuid>/<id>.json`); the other 32 were `logs.json`,
    // checkpoints, extraction state and formatted context living next to
    // `chats/`. None of those 32 is a session, and every one of them used to
    // reach the adapter only to be refused as `unknown_payload_type`.
    let root = TestRoot::new("gemini-chats-only");
    let session = |id: &str| {
        format!(
            r#"{{"sessionId":"{id}","startTime":"2026-03-09T19:37:43.121Z","lastUpdated":"2026-03-09T19:40:00.000Z","messages":[{{"type":"user","content":"hi"}}]}}"#
        )
    };
    let top_level = "proj/chats/session-2026-03-09T19-37-aaaa1111.json";
    let nested = format!("proj/chats/{UUID_B}/8a8cyl.json");
    root.write(top_level, &session(UUID_A));
    root.write(&nested, &session("8a8cyl"));
    root.write(
        "proj/logs.json",
        r#"[{"sessionId":"x","messageId":1,"type":"user","message":"hi","timestamp":"2026-03-09T19:37:43.121Z"}]"#,
    );
    root.write("proj/checkpoint-pr-544-p1.json", "[]");
    root.write("proj/.extraction-state.json", "{}");
    root.write("proj/formatted_context.json", "{}");
    root.write("proj/notes.jsonl", "{\"sessionId\":\"not-a-chat\"}\n");

    let catalog = SessionCatalog::new(AgentKind::Gemini, root.path()).unwrap();
    let scanned = catalog.scan_with_stats_and_progress(|_| {}).result.unwrap();
    // Catalog paths are validated (canonical); the temp root may be a symlink
    // alias of the same directory, so compare under the canonical root.
    let canonical_root = root.path().canonicalize().unwrap();
    let mut relative: Vec<String> = scanned
        .iter()
        .map(|source| {
            source
                .path
                .strip_prefix(&canonical_root)
                .unwrap()
                .to_string_lossy()
                // Catalog paths are OS-native; the expectation below is
                // written with `/`, so normalize for Windows.
                .replace('\\', "/")
        })
        .collect();
    relative.sort();
    assert_eq!(relative, vec![nested, top_level.to_string()]);
}

#[test]
fn agent_kind_exposes_session_roots_and_parser_kinds() {
    assert_eq!(AgentKind::ALL.len(), 10);
    assert_eq!(AgentKind::parse("claude"), Some(AgentKind::Claude));
    assert_eq!(AgentKind::parse("cursor"), Some(AgentKind::Cursor));
    assert_eq!(AgentKind::parse("cursor-agent"), Some(AgentKind::Cursor));
    assert_eq!(
        AgentKind::parse("gemini-antigravity"),
        Some(AgentKind::Gemini)
    );
    assert!(AgentKind::parse("chatgpt").is_none());
    let home = Path::new("/tmp/home");
    assert_eq!(
        AgentKind::Claude.session_root(home),
        home.join(".claude").join("projects")
    );
    assert_eq!(
        AgentKind::Cursor.session_root(home),
        home.join(".cursor").join("projects")
    );
    assert_eq!(
        AgentKind::Grok.session_root(home),
        home.join(".grok").join("sessions")
    );
    assert_eq!(
        AgentKind::Kimi.session_root(home),
        home.join(".kimi-code").join("sessions")
    );
    assert_eq!(
        AgentKind::Cursor.session_root(home),
        home.join(".cursor").join("projects")
    );
    assert_eq!(
        AgentKind::Claude.parser_kind(),
        aicx::parser::engine::AgentKind::Claude
    );
    assert_eq!(
        AgentKind::Cursor.parser_kind(),
        aicx::parser::engine::AgentKind::Cursor
    );
    assert_eq!(AgentKind::parse("omp"), Some(AgentKind::Omp));
    assert_eq!(AgentKind::parse("pi"), Some(AgentKind::Omp));
    assert_eq!(AgentKind::parse("oh-my-pi"), Some(AgentKind::Omp));
    assert_eq!(
        AgentKind::Omp.parser_kind(),
        aicx::parser::engine::AgentKind::Omp
    );
    assert_eq!(
        AgentKind::Omp.session_root(home),
        home.join(".omp").join("agent").join("sessions")
    );
    assert_eq!(
        AgentKind::Omp.session_roots(home),
        session_catalog::omp_session_roots(home)
    );
    assert_eq!(
        session_catalog::omp_session_roots(home),
        vec![
            home.join(".omp").join("agent").join("sessions"),
            session_catalog::pi_session_root(home),
        ]
    );
    assert_eq!(AgentKind::Copilot.session_roots(home).len(), 1);
    assert_eq!(AgentKind::parse("agy"), Some(AgentKind::Agy));
    assert_eq!(AgentKind::parse("antigravity"), Some(AgentKind::Agy));
    assert_eq!(AgentKind::parse("antigravity-cli"), Some(AgentKind::Agy));
    assert_eq!(
        AgentKind::parse("gemini-antigravity"),
        Some(AgentKind::Gemini)
    );
    assert_eq!(
        AgentKind::Agy.parser_kind(),
        aicx::parser::engine::AgentKind::Agy
    );
    assert_eq!(
        AgentKind::Agy.session_root(home),
        home.join(".gemini")
            .join("antigravity-cli")
            .join("conversations")
    );
    assert_eq!(
        AgentKind::Agy.session_roots(home),
        session_catalog::agy_session_roots(home)
    );
}

// ---------------------------------------------------------------------------
// Band 2 / Cut 2.1: physical identity + exact-alias fast path.
// ---------------------------------------------------------------------------

#[test]
fn claude_subagent_stem_is_physical_identity_and_never_steals_parent_session_id() {
    let root = TestRoot::new("claude-subagent-physical");
    let project = "-Volumes-work-repo";
    // Parent transcript and a subagent whose header repeats the parent's
    // `sessionId` WITHOUT sidechain markers (the worst case for stealing).
    root.write(
        format!("{project}/{UUID_A}.jsonl"),
        &format!("{{\"type\":\"user\",\"sessionId\":\"{UUID_A}\"}}\n"),
    );
    let subagent = root.write(
        format!("{project}/{UUID_A}/subagents/agent-a1b2c3d4.jsonl"),
        &format!("{{\"type\":\"user\",\"sessionId\":\"{UUID_A}\"}}\n"),
    );
    for index in 0..64_u32 {
        root.write(
            format!("{project}/bulk/aaaaaaaa-bbbb-7ccc-8ddd-{index:012x}.jsonl"),
            "{}\n",
        );
    }

    let catalog = SessionCatalog::new(AgentKind::Claude, root.path()).unwrap();
    let lookup = catalog.resolve_with_stats("agent-a1b2c3d4");
    let resolved = lookup.result.unwrap();
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(resolved.source.source_id, "agent-a1b2c3d4");
    assert_eq!(resolved.source.path, subagent.canonicalize().unwrap());
    assert!(resolved.substitution_notice.is_none());
    assert_eq!(lookup.stats.files_opened, 1);
    assert_eq!(lookup.stats.body_reads, 0);

    // The parent UUID still lands on the parent file, never the subagent.
    let parent = catalog.resolve(UUID_A).unwrap();
    assert_eq!(parent.source.source_id, UUID_A);
    assert!(parent.source.path.ends_with(format!("{UUID_A}.jsonl")));
    assert!(!parent.source.path.to_string_lossy().contains("subagents"));

    // Full scan: the subagent keeps its own source id as well.
    let scanned = catalog.scan_with_stats().result.unwrap();
    assert!(
        scanned
            .iter()
            .any(|source| source.source_id == "agent-a1b2c3d4")
    );
    assert_eq!(
        scanned
            .iter()
            .filter(|source| source.source_id.eq_ignore_ascii_case(UUID_A))
            .count(),
        1
    );
}

#[test]
fn physical_phase_opens_only_matching_headers_and_defers_everything_else() {
    let root = TestRoot::new("physical-phase");
    for index in 0..200_u32 {
        let id = format!("aaaaaaaa-bbbb-7ccc-8ddd-{index:012x}");
        root.write(
            format!("2026/07/13/rollout-2026-07-13T01-02-03-{id}.jsonl"),
            &codex_meta(&format!("logical-{index}")),
        );
    }
    let stem = format!("rollout-2026-07-14T01-02-03-{UUID_C}");
    root.write(
        format!("2026/07/14/{stem}.jsonl"),
        &codex_meta("target-logical"),
    );
    let catalog = SessionCatalog::new(AgentKind::Codex, root.path()).unwrap();

    // Exact physical id.
    let physical = catalog.resolve_physical_with_stats(UUID_C);
    let PhysicalLookup::Resolved(resolved) = physical.result.unwrap() else {
        panic!("expected physical resolution");
    };
    assert_eq!(resolved.matched_by, MatchKind::ExactSourceId);
    assert_eq!(physical.stats.files_opened, 1);
    assert_eq!(physical.stats.body_reads, 0);

    // Exact filename alias of a physical source: still one header, loud notice.
    for query in [stem.clone(), format!("{stem}.jsonl")] {
        let lookup = catalog.resolve_with_stats(&query);
        let resolved = lookup.result.unwrap();
        assert_eq!(resolved.matched_by, MatchKind::ExactFilenameAlias);
        assert_eq!(resolved.source.source_id, UUID_C);
        assert!(
            resolved
                .substitution_notice
                .as_deref()
                .is_some_and(|notice| notice.contains(UUID_C)),
            "alias resolution must stay loud"
        );
        assert_eq!(lookup.stats.files_opened, 1, "query={query}");
        assert_eq!(lookup.stats.body_reads, 0);
    }

    // A logical id is not decidable from coordinates: zero opens, then the
    // full probe decides it.
    let undecided = catalog.resolve_physical_with_stats("target-logical");
    assert_eq!(undecided.result.unwrap(), PhysicalLookup::NoPhysicalMatch);
    assert_eq!(undecided.stats.files_opened, 0);
    let logical = catalog.resolve("target-logical").unwrap();
    assert_eq!(logical.matched_by, MatchKind::ExactLogicalId);
    assert_eq!(logical.source.source_id, UUID_C);
    assert!(
        logical
            .substitution_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("target-logical") && notice.contains(UUID_C)),
        "logical id that differs from the source id must carry a notice"
    );

    // Invalid references fail before any walk.
    assert!(matches!(
        catalog.resolve_physical_with_stats("../escape").result,
        Err(CatalogError::InvalidQuery(_))
    ));
}

#[test]
fn physical_duplicate_ids_are_ambiguous_without_opening_any_header() {
    let root = TestRoot::new("physical-dup");
    root.write(format!("a/{UUID_A}.jsonl"), &codex_meta("one"));
    root.write(
        format!("b/rollout-2026-07-13T01-02-03-{UUID_A}.jsonl"),
        &codex_meta("two"),
    );
    let catalog = SessionCatalog::new(AgentKind::Codex, root.path()).unwrap();
    let lookup = catalog.resolve_physical_with_stats(UUID_A);
    let PhysicalLookup::Ambiguous(candidates) = lookup.result.unwrap() else {
        panic!("duplicate physical ids must be ambiguous");
    };
    assert_eq!(candidates.len(), 2);
    assert_eq!(lookup.stats.files_opened, 0);
    assert!(matches!(
        catalog.resolve(UUID_A),
        Err(CatalogError::Ambiguous { .. })
    ));
}

#[test]
fn copilot_lookup_completes_bundle_fingerprint_only_for_the_probed_source() {
    let root = TestRoot::new("copilot-deferred");
    let session_state = root.path().join(".copilot").join("session-state");
    for id in [UUID_A, UUID_B] {
        root.write(
            format!(".copilot/session-state/{id}/events.jsonl"),
            &format!("{{\"type\":\"session.start\",\"data\":{{\"sessionId\":\"{id}\"}}}}\n"),
        );
        root.write(
            format!(".copilot/session-state/{id}/workspace.yaml"),
            "name: title\n",
        );
    }
    let catalog = SessionCatalog::new(AgentKind::Copilot, &session_state).unwrap();
    let lookup = catalog.resolve_with_stats(UUID_B);
    let resolved = lookup.result.unwrap();
    assert_eq!(resolved.source.source_id, UUID_B);
    assert_eq!(lookup.stats.files_opened, 1);
    assert!(
        resolved.source.fingerprint.bundle_fingerprint.is_some(),
        "the probed source carries its completed bundle fingerprint"
    );
    let scanned = catalog.scan_with_stats().result.unwrap();
    let scanned_b = scanned
        .iter()
        .find(|source| source.source_id == UUID_B)
        .unwrap();
    assert_eq!(scanned_b.fingerprint, resolved.source.fingerprint);
}
