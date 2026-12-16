//! Publication of stable sessions while other catalog sources change.
#![cfg(feature = "app")]

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use aicx::progress::{NoopReporter, Phase, PhaseOutcome, Reporter};
use serde_json::json;

static SERIAL: Mutex<()> = Mutex::new(());

struct AtPublish {
    path: PathBuf,
    phase: &'static str,
    replacement: bool,
    bytes: Vec<u8>,
    fired: AtomicBool,
}

impl Reporter for AtPublish {
    fn phase_start(&self, phase: &Phase) {
        if phase.name != self.phase || self.fired.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.replacement {
            let replacement = self.path.with_extension("replacement");
            std::fs::write(&replacement, &self.bytes).unwrap();
            std::fs::rename(replacement, &self.path).unwrap();
        } else {
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)
                .unwrap();
            file.write_all(&self.bytes).unwrap();
        }
    }
    fn phase_tick(&self, _: &Phase, _: u64) {}
    fn phase_finish(&self, _: &Phase, _: &PhaseOutcome) {}
}

#[test]
fn live_sources_are_deferred_then_indexed_and_policy_changes_refuse_publication() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = std::env::temp_dir().join(format!(
        "aicx-live-index-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("catalog")).unwrap();
    let previous = std::env::var_os("AICX_HOME");
    unsafe {
        std::env::set_var("AICX_HOME", &root);
    }
    let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut catalog = String::new();
    let mut sources = Vec::new();
    for n in 1..=2 {
        let sid = format!("00000000-0000-4000-8000-{n:012}");
        let path = root.join(format!("{sid}.jsonl"));
        let rows = [
            json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":sid,"cwd":cwd,"timestamp":"2026-10-01T10:00:00Z"}}),
            json!({"timestamp":"2026-10-01T10:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
            json!({"timestamp":"2026-10-01T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":format!("Original message {n}")}}),
        ];
        std::fs::write(
            &path,
            rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
        catalog.push_str(&format!("{}\n", json!({"schema":"aicx.catalog.session.v1","agent":"codex","session_id":sid,"source_path":path,"project":"loctree/aicx","cwd":cwd,"date":"2026-10-01"})));
        sources.push(path);
    }
    std::fs::write(root.join("catalog/sessions.jsonl"), catalog).unwrap();
    let appended = format!(
        "{}\n",
        json!({"timestamp":"2026-10-01T10:00:03Z","type":"event_msg","payload":{"type":"user_message","message":"fresh appended message"}})
    );
    let changing = Arc::new(AtPublish {
        path: sources[1].clone(),
        phase: "index_publish",
        replacement: false,
        bytes: appended.into_bytes(),
        fired: AtomicBool::new(false),
    });
    let first =
        aicx::source_index::build_with_reporter(&root, &[], false, false, false, changing).unwrap();
    assert_eq!(first.sources_deferred, 1);
    assert_eq!(first.lexical_docs, 1);
    let chunks = aicx::vector_index::current_lexical_chunks().unwrap();
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].text.contains("Original message 1"));
    let second = aicx::source_index::build_with_reporter(
        &root,
        &[],
        false,
        false,
        false,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert!(!second.unchanged);
    assert_eq!(second.sources_deferred, 0);
    assert_eq!(second.lexical_docs, 2);
    assert!(
        aicx::vector_index::current_lexical_chunks()
            .unwrap()
            .iter()
            .any(|chunk| chunk.text.contains("fresh appended message"))
    );

    // Modifying or physically replacing an active session *during*
    // generation admission (after parse + Tantivy build) must NOT discard the
    // consistent snapshot generation. It must publish as CURRENT, and the
    // modified session must converge as an incremental delta on the next run.
    let mut late_bytes = std::fs::read(&sources[1]).unwrap();
    late_bytes.extend_from_slice(
        format!(
            "{}\n",
            json!({"timestamp":"2026-10-01T10:00:04Z","type":"event_msg","payload":{"type":"user_message","message":"late admission delta message"}})
        )
        .as_bytes(),
    );
    let replacement = Arc::new(AtPublish {
        path: sources[1].clone(),
        phase: "index_admission",
        replacement: true,
        bytes: late_bytes,
        fired: AtomicBool::new(false),
    });
    let third =
        aicx::source_index::build_with_reporter(&root, &[], false, true, false, replacement)
            .unwrap();
    assert_eq!(
        third.sources_deferred, 0,
        "already-built snapshot must be admitted as CURRENT instead of discarding work"
    );
    assert_eq!(third.lexical_docs, 2);
    assert!(
        !aicx::vector_index::current_lexical_chunks()
            .unwrap()
            .iter()
            .any(|chunk| chunk.text.contains("late admission delta message")),
        "CURRENT holds the consistent t=0 snapshot"
    );
    let fourth = aicx::source_index::build_with_reporter(
        &root,
        &[],
        false,
        false,
        false,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert!(
        !fourth.unchanged,
        "in-flight edit must be detected as a delta on the next run"
    );
    assert_eq!(fourth.sources_reused, 1);
    assert_eq!(fourth.sources_parsed, 1);
    assert_eq!(fourth.lexical_docs, 2);
    assert!(
        aicx::vector_index::current_lexical_chunks()
            .unwrap()
            .iter()
            .any(|chunk| chunk.text.contains("late admission delta message"))
    );

    let current_before = aicx::vector_index::hybrid_manifest_path(None).unwrap();
    let policy = Arc::new(AtPublish {
        path: root.join(".aicxignore"),
        phase: "index_admission",
        replacement: false,
        bytes: b"/private-example\n".to_vec(),
        fired: AtomicBool::new(false),
    });
    let err = aicx::source_index::build_with_reporter(&root, &[], false, true, false, policy)
        .unwrap_err();
    assert!(format!("{err:#}").contains("privacy policy changed"));
    assert_eq!(
        aicx::vector_index::hybrid_manifest_path(None).unwrap(),
        current_before
    );
    match previous {
        Some(value) => unsafe { std::env::set_var("AICX_HOME", value) },
        None => unsafe { std::env::remove_var("AICX_HOME") },
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn continuous_admission_writes_across_sessions_converge_without_livelock() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = std::env::temp_dir().join(format!(
        "aicx-live-converge-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("catalog")).unwrap();
    let previous = std::env::var_os("AICX_HOME");
    unsafe {
        std::env::set_var("AICX_HOME", &root);
    }
    let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut catalog = String::new();
    let mut sources = Vec::new();
    for n in 1..=5 {
        let sid = format!("00000000-0000-4000-8001-{n:012}");
        let path = root.join(format!("{sid}.jsonl"));
        let rows = [
            json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":sid,"cwd":cwd,"timestamp":"2026-10-01T10:00:00Z"}}),
            json!({"timestamp":"2026-10-01T10:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
            json!({"timestamp":"2026-10-01T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":format!("Initial session {n}")}}),
        ];
        std::fs::write(
            &path,
            rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
        catalog.push_str(&format!("{}\n", json!({"schema":"aicx.catalog.session.v1","agent":"codex","session_id":sid,"source_path":path,"project":"loctree/aicx","cwd":cwd,"date":"2026-10-01"})));
        sources.push(path);
    }
    std::fs::write(root.join("catalog/sessions.jsonl"), catalog).unwrap();

    // Even when a different active session is written during `index_admission`
    // on EVERY run (>3 runs in a row), every run publishes CURRENT and
    // converges the previous run's delta without ever aborting.
    for (round, target) in sources.iter().take(4).enumerate() {
        let hook = Arc::new(AtPublish {
            path: target.clone(),
            phase: "index_admission",
            replacement: false,
            bytes: format!(
                "{}\n",
                json!({"timestamp":"2026-10-01T10:01:00Z","type":"event_msg","payload":{"type":"user_message","message":format!("Admission-time write round {round}")}})
            )
            .into_bytes(),
            fired: AtomicBool::new(false),
        });
        let report = aicx::source_index::build_with_mode(
            &root,
            &[],
            false,
            false,
            aicx::source_index::SourceIndexMode::Maintain,
            hook,
        )
        .expect("admission-time writes must never fail or discard the generation");
        assert_eq!(report.lexical_docs, 5);
        assert_eq!(report.sources_deferred, 0);
        if round > 0 {
            assert_eq!(report.sources_reused, 4);
            assert_eq!(report.sources_parsed, 1);
            assert!(
                aicx::vector_index::current_lexical_chunks()
                    .unwrap()
                    .iter()
                    .any(|chunk| chunk
                        .text
                        .contains(&format!("Admission-time write round {}", round - 1))),
                "previous round's in-flight write must land in the next incremental pass"
            );
        }
    }

    let settle = aicx::source_index::build_with_mode(
        &root,
        &[],
        false,
        false,
        aicx::source_index::SourceIndexMode::Maintain,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert_eq!(settle.sources_reused, 4);
    assert_eq!(settle.sources_parsed, 1);
    assert!(
        aicx::vector_index::current_lexical_chunks()
            .unwrap()
            .iter()
            .any(|chunk| chunk.text.contains("Admission-time write round 3"))
    );
    let noop = aicx::source_index::build_with_mode(
        &root,
        &[],
        false,
        false,
        aicx::source_index::SourceIndexMode::Maintain,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert!(noop.unchanged);

    match previous {
        Some(value) => unsafe { std::env::set_var("AICX_HOME", value) },
        None => unsafe { std::env::remove_var("AICX_HOME") },
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn unchanged_fatal_and_oversized_sources_use_persistent_skip_cache() {
    let _guard = SERIAL.lock().unwrap_or_else(|p| p.into_inner());
    let root = std::env::temp_dir().join(format!(
        "aicx-skip-cache-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let logs_dir = root.join("logs");
    std::fs::create_dir_all(root.join("catalog")).unwrap();
    std::fs::create_dir_all(&logs_dir).unwrap();
    aicx::diagnostics::init(false, Some(logs_dir.clone())).unwrap();
    let previous = std::env::var_os("AICX_HOME");
    unsafe {
        std::env::set_var("AICX_HOME", &root);
    }
    let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    let valid_sid = "00000000-0000-4000-8002-000000000001";
    let valid_path = root.join(format!("{valid_sid}.jsonl"));
    let write_valid = |msg: &str| {
        let rows = [
            json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":valid_sid,"cwd":cwd,"timestamp":"2026-10-01T10:00:00Z"}}),
            json!({"timestamp":"2026-10-01T10:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
            json!({"timestamp":"2026-10-01T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":msg}}),
        ];
        std::fs::write(
            &valid_path,
            rows.iter().map(|r| format!("{r}\n")).collect::<String>(),
        )
        .unwrap();
    };
    write_valid("Valid session initial message");

    // A broken file whose parse fails with `Fatal completeness`.
    let fatal_sid = "00000000-0000-4000-8002-000000000002";
    let fatal_path = root.join(format!("{fatal_sid}.jsonl"));
    std::fs::write(&fatal_path, "{broken json line\n").unwrap();

    // An oversized non-Codex/non-AGY file (>64 MiB sparse file) hitting bounded full-parser limit.
    let oversized_sid = "00000000-0000-4000-8002-000000000003";
    let oversized_path = root.join(format!("{oversized_sid}.jsonl"));
    {
        let file = std::fs::File::create(&oversized_path).unwrap();
        file.set_len(64 * 1024 * 1024 + 1024).unwrap();
    }

    let catalog = [
        json!({"schema":"aicx.catalog.session.v1","agent":"codex","session_id":valid_sid,"source_path":valid_path,"project":"loctree/aicx","cwd":cwd,"date":"2026-10-01"}),
        json!({"schema":"aicx.catalog.session.v1","agent":"claude","session_id":fatal_sid,"source_path":fatal_path,"project":"loctree/aicx","cwd":cwd,"date":"2026-10-01"}),
        json!({"schema":"aicx.catalog.session.v1","agent":"claude","session_id":oversized_sid,"source_path":oversized_path,"project":"loctree/aicx","cwd":cwd,"date":"2026-10-01"}),
    ]
    .iter()
    .map(|row| format!("{row}\n"))
    .collect::<String>();
    std::fs::write(root.join("catalog/sessions.jsonl"), catalog).unwrap();

    let first = aicx::source_index::build_with_mode(
        &root,
        &[],
        false,
        false,
        aicx::source_index::SourceIndexMode::Maintain,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert_eq!(first.lexical_docs, 1);
    assert_eq!(first.sources_parsed, 1);
    assert_eq!(first.sources_skipped, 2);

    let state: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("indexed/_all/source_parse_state.v1.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(state["skipped"].as_object().map(|m| m.len()), Some(2));

    let skip_log_hits = || {
        aicx::diagnostics::emit_summary();
        std::fs::read_dir(&logs_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("diagnostics-"))
            .map(|e| {
                std::fs::read_to_string(e.path())
                    .unwrap_or_default()
                    .matches("source_index_skip ")
                    .count()
            })
            .sum::<usize>()
    };
    assert_eq!(
        skip_log_hits(),
        2,
        "initial run must log both skipped sources once"
    );

    // Mutate only the valid file so the next run enters the incremental parse
    // loop, while leaving the broken & oversized files unchanged.
    write_valid("Valid session updated message");
    let second = aicx::source_index::build_with_mode(
        &root,
        &[],
        false,
        false,
        aicx::source_index::SourceIndexMode::Maintain,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert_eq!(second.sources_parsed, 1);
    assert_eq!(second.sources_skipped, 2);
    assert_eq!(
        skip_log_hits(),
        2,
        "unchanged skipped sources must hit O(1) skip cache without re-parsing or spamming logs"
    );

    // Now repair the fatal file (changing its size + mtime) -> it must
    // automatically leave the skip cache and re-enter the parser!
    std::fs::write(
        &fatal_path,
        format!(
            "{}\n",
            json!({"type":"user","sessionId":fatal_sid,"timestamp":"2026-10-01T10:05:00Z","cwd":cwd,"message":{"role":"user","content":"Repaired claude message"}})
        ),
    )
    .unwrap();
    let third = aicx::source_index::build_with_mode(
        &root,
        &[],
        false,
        false,
        aicx::source_index::SourceIndexMode::Maintain,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert_eq!(third.sources_reused, 1);
    assert_eq!(third.sources_parsed, 1);
    assert_eq!(third.sources_skipped, 1);
    assert_eq!(third.lexical_docs, 2);
    assert_eq!(
        skip_log_hits(),
        2,
        "repaired file must parse cleanly without emitting another skip log"
    );
    assert!(
        aicx::vector_index::current_lexical_chunks()
            .unwrap()
            .iter()
            .any(|chunk| chunk.text.contains("Repaired claude message"))
    );

    match previous {
        Some(value) => unsafe { std::env::set_var("AICX_HOME", value) },
        None => unsafe { std::env::remove_var("AICX_HOME") },
    }
    std::fs::remove_dir_all(root).unwrap();
}
