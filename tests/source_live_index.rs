//! Publication of stable sessions while other catalog sources change.
#![cfg(feature = "app")]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use aicx::progress::{NoopReporter, Phase, PhaseOutcome, Reporter};
use aicx::source_index::{SourceIndexMode, SourceIndexReport};
use aicx_parser::engine::DEFAULT_MAX_SOURCE_BYTES;
use serde_json::{Value, json};

static SERIAL: Mutex<()> = Mutex::new(());

struct ClearSourceHook;
impl Drop for ClearSourceHook {
    fn drop(&mut self) {
        aicx::source_index::set_after_source_read_hook(None);
    }
}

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
    test_home::isolated_home!();
    let _guard = SERIAL.lock().unwrap();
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
    assert_eq!(first.sources_carried_forward, 0);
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

    let replacement = Arc::new(AtPublish {
        path: sources[1].clone(),
        phase: "index_admission",
        replacement: true,
        bytes: std::fs::read(&sources[1]).unwrap(),
        fired: AtomicBool::new(false),
    });
    let third =
        aicx::source_index::build_with_reporter(&root, &[], false, true, false, replacement)
            .unwrap();
    assert_eq!(
        third.sources_deferred, 1,
        "physical replacement must be deferred"
    );
    assert_eq!(third.sources_carried_forward, 1);
    assert_eq!(third.lexical_docs, 2);
    let third_chunks = aicx::vector_index::current_lexical_chunks().unwrap();
    assert!(third_chunks.iter().any(|chunk| {
        chunk.text.contains("fresh appended message")
            && chunk.metadata.get("carried_forward") == Some(&json!(true))
    }));
    let fourth = aicx::source_index::build_with_reporter(
        &root,
        &[],
        false,
        false,
        false,
        Arc::new(NoopReporter),
    )
    .unwrap();
    assert_eq!(fourth.sources_deferred, 0);
    assert_eq!(fourth.sources_carried_forward, 0);
    assert_eq!(fourth.lexical_docs, 2);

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

fn append_user_message(path: &Path, message: &str) {
    let line = format!(
        "{}\n",
        json!({"timestamp":"2026-10-01T10:00:04Z","type":"event_msg","payload":{"type":"user_message","message":message}})
    );
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    file.write_all(line.as_bytes()).unwrap();
}

fn write_codex_source(path: &Path, sid: &str, message: &str) {
    let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let rows = [
        json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":{"id":sid,"cwd":cwd,"timestamp":"2026-10-01T10:00:00Z"}}),
        json!({"timestamp":"2026-10-01T10:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
        json!({"timestamp":"2026-10-01T10:00:02Z","type":"event_msg","payload":{"type":"user_message","message":message}}),
    ];
    std::fs::write(
        path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
}

fn write_codex_session(root: &Path, n: u32, message: &str) -> PathBuf {
    let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sid = format!("00000000-0000-4000-8000-{n:012}");
    let path = root.join(format!("{sid}.jsonl"));
    write_codex_source(&path, &sid, message);
    catalog_session(
        root,
        json!({"schema":"aicx.catalog.session.v1","agent":"codex","session_id":sid,"source_path":path,"project":"loctree/aicx","cwd":cwd,"date":"2026-10-01"}),
    );
    path
}

/// A catalog date can be compact while the source frames retain their dashed
/// ISO days. Keep both encodings in this fixture because published search
/// must scope by the session's whole activity interval, not exact metadata.
fn write_codex_session_with_activity(
    root: &Path,
    n: u32,
    catalog_date: &str,
    activity: &[(&str, &str)],
) -> String {
    assert!(!activity.is_empty());
    let cwd = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let sid = format!("00000000-0000-4000-8000-{n:012}");
    let path = root.join(format!("{sid}.jsonl"));
    let first_day = activity[0].0;
    let mut rows = vec![
        json!({"timestamp":format!("{first_day}T10:00:00Z"),"type":"session_meta","payload":{"id":sid,"cwd":cwd,"timestamp":format!("{first_day}T10:00:00Z")}}),
        json!({"timestamp":format!("{first_day}T10:00:01Z"),"type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
    ];
    for (offset, (day, message)) in activity.iter().enumerate() {
        rows.push(json!({"timestamp":format!("{day}T10:00:{:02}Z", offset + 2),"type":"event_msg","payload":{"type":"user_message","message":message}}));
    }
    std::fs::write(
        &path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    catalog_session(
        root,
        json!({"schema":"aicx.catalog.session.v1","agent":"codex","session_id":sid,"source_path":path,"project":"loctree/aicx","cwd":cwd,"date":catalog_date}),
    );
    sid
}

/// A Claude session of another project and a later day than the Codex ones.
fn write_claude_session(root: &Path, n: u32, message: &str) -> PathBuf {
    let cwd = "/synthetic/fixture/other";
    let sid = format!("00000000-0000-4000-8000-{n:012}");
    let path = root.join(format!("{sid}.jsonl"));
    let rows = [
        json!({"type":"user","uuid":format!("{sid}-u"),"sessionId":sid,"cwd":cwd,"timestamp":"2026-11-05T10:00:00Z","message":{"role":"user","content":message}}),
        json!({"type":"assistant","uuid":format!("{sid}-a"),"sessionId":sid,"cwd":cwd,"timestamp":"2026-11-05T10:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"Noted."}]}}),
    ];
    std::fs::write(
        &path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    catalog_session(
        root,
        json!({"schema":"aicx.catalog.session.v1","agent":"claude","session_id":sid,"source_path":path,"project":"fixture/other","cwd":cwd,"date":"2026-11-05"}),
    );
    path
}

fn catalog_session(root: &Path, row: Value) {
    let mut catalog = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("catalog/sessions.jsonl"))
        .unwrap();
    writeln!(catalog, "{row}").unwrap();
}

fn temp_aicx_home(label: &str) -> (PathBuf, Option<std::ffi::OsString>) {
    let root = std::env::temp_dir().join(format!(
        "aicx-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(root.join("catalog")).unwrap();
    let previous = std::env::var_os("AICX_HOME");
    unsafe { std::env::set_var("AICX_HOME", &root) };
    (root, previous)
}

fn restore_aicx_home(root: &Path, previous: Option<std::ffi::OsString>) {
    match previous {
        Some(value) => unsafe { std::env::set_var("AICX_HOME", value) },
        None => unsafe { std::env::remove_var("AICX_HOME") },
    }
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn deferred_session_keeps_last_complete_version_then_reparses() {
    test_home::isolated_home!();
    let _guard = SERIAL.lock().unwrap();
    let _hook = ClearSourceHook;
    let (root, previous) = temp_aicx_home("carry-forward");
    let source = write_codex_session(&root, 1, "Original carried message");
    let first = aicx::source_index::build(&root, &[], false, false, false).unwrap();
    assert_eq!(first.sources_deferred, 0);
    assert_eq!(first.sources_carried_forward, 0);
    assert_eq!(first.lexical_docs, 1);

    // Move the snapshot off CURRENT so this run cannot short-circuit, then
    // change the source again after it has been read.
    append_user_message(&source, "Visible only after reparse");
    let watched = source.clone();
    aicx::source_index::set_after_source_read_hook(Some(Arc::new(move |path: &Path| {
        if path.file_name() == watched.file_name() {
            append_user_message(path, "Changed during parse");
        }
    })));
    let second = aicx::source_index::build(&root, &[], false, false, false).unwrap();
    assert_eq!(second.sources_deferred, 1);
    assert_eq!(second.sources_carried_forward, 1);
    assert_eq!(second.lexical_docs, 1);
    let carried = aicx::vector_index::current_lexical_chunks().unwrap();
    assert_eq!(carried.len(), 1);
    assert!(carried[0].text.contains("Original carried message"));
    assert!(!carried[0].text.contains("Visible only after reparse"));
    assert!(!carried[0].text.contains("Changed during parse"));
    assert_eq!(
        carried[0].metadata.get("carried_forward"),
        Some(&json!(true))
    );

    aicx::source_index::set_after_source_read_hook(None);
    let third = aicx::source_index::build(&root, &[], false, false, false).unwrap();
    assert_eq!(third.sources_deferred, 0);
    assert_eq!(third.sources_carried_forward, 0);
    assert_eq!(third.lexical_docs, 1);
    let reparsed = aicx::vector_index::current_lexical_chunks().unwrap();
    assert!(reparsed[0].text.contains("Changed during parse"));
    assert!(reparsed[0].text.contains("Visible only after reparse"));
    assert_ne!(
        reparsed[0].metadata.get("carried_forward"),
        Some(&json!(true))
    );
    restore_aicx_home(&root, previous);
}

#[test]
fn deferred_session_without_a_prior_record_is_absent() {
    test_home::isolated_home!();
    let _guard = SERIAL.lock().unwrap();
    let _hook = ClearSourceHook;
    let (root, previous) = temp_aicx_home("carry-absent");
    let _stable = write_codex_session(&root, 1, "Stable session");
    let changing = write_codex_session(&root, 2, "Brand new session");
    let watched = changing.clone();
    aicx::source_index::set_after_source_read_hook(Some(Arc::new(move |path: &Path| {
        if path.file_name() == watched.file_name() {
            append_user_message(path, "Changed before any extract existed");
        }
    })));
    let report = aicx::source_index::build(&root, &[], false, false, false).unwrap();
    assert_eq!(report.sources_deferred, 1);
    assert_eq!(report.sources_carried_forward, 0);
    assert_eq!(report.lexical_docs, 1);
    let chunks = aicx::vector_index::current_lexical_chunks().unwrap();
    assert_eq!(chunks.len(), 1);
    assert!(chunks[0].text.contains("Stable session"));
    assert!(
        chunks
            .iter()
            .all(|chunk| !chunk.id.ends_with("000000000002"))
    );
    restore_aicx_home(&root, previous);
}

/// Give one isolated case a private HOME and store. `isolated_home!` runs the
/// case alone in a child process, so the variables need no restoring.
fn private_store(home: &Path) -> PathBuf {
    let store = home.join(".aicx");
    std::fs::create_dir_all(store.join("catalog")).unwrap();
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("AICX_HOME", &store);
    }
    store
}

fn command(store: &Path, binary: &str) -> Command {
    let mut command = Command::new(binary);
    command
        .env("HOME", store.parent().unwrap())
        .env("USERPROFILE", store.parent().unwrap())
        .env("AICX_HOME", store)
        .env_remove("AICX_EMBEDDER_CONFIG")
        .env_remove("AICX_EMBEDDER_BACKEND")
        .stdin(Stdio::null());
    command
}

/// Run maintenance while `source` grows during admission of the first candidate.
fn publish_with_admission_drift(store: &Path, source: &Path, message: &str) -> SourceIndexReport {
    let row = json!({"timestamp":"2026-10-01T10:00:05Z","type":"event_msg","payload":{"type":"user_message","message":message}});
    let drift = Arc::new(AtPublish {
        path: source.to_path_buf(),
        phase: "index_admission",
        replacement: false,
        bytes: format!("{row}\n").into_bytes(),
        fired: AtomicBool::new(false),
    });
    aicx::source_index::build_with_mode(store, &[], false, true, SourceIndexMode::Maintain, drift)
        .unwrap()
}

/// Trigger real source drift after parsing so the receipt records the signal
/// span observed before publication rejects that source.
fn publish_with_post_read_drift(store: &Path, source: &Path, message: &str) -> SourceIndexReport {
    let _clear_hook = ClearSourceHook;
    let watched = source.file_name().unwrap().to_owned();
    let message = message.to_owned();
    aicx::source_index::set_after_source_read_hook(Some(Arc::new(move |path: &Path| {
        if path.file_name() == Some(watched.as_ref()) {
            append_user_message(path, &message);
        }
    })));
    aicx::source_index::build_with_mode(
        store,
        &[],
        false,
        true,
        SourceIndexMode::Maintain,
        Arc::new(NoopReporter),
    )
    .unwrap()
}

/// The CURRENT metadata check as `aicx doctor` prints it: JSON from the fast
/// and deep passes, then the text line of each.
fn doctor_current_checks(store: &Path) -> Vec<(&'static str, String, String)> {
    let mut checks = Vec::new();
    for (pass, args) in [
        ("fast json", &["doctor", "--format", "json"][..]),
        ("deep json", &["doctor", "--deep", "--format", "json"][..]),
        ("fast text", &["doctor"][..]),
        ("deep text", &["doctor", "--deep"][..]),
    ] {
        // Other checks decide the exit code, so only the report is read.
        let output = command(store, env!("CARGO_BIN_EXE_aicx"))
            .args(args)
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        let (severity, detail) = if pass.ends_with("json") {
            let report: Value = serde_json::from_str(&stdout).unwrap_or_else(|error| {
                panic!(
                    "{pass}: {error}: {}",
                    String::from_utf8_lossy(&output.stderr)
                )
            });
            let check = &report["steer_lance"];
            (
                check["severity"].as_str().unwrap().to_owned(),
                check["detail"].as_str().unwrap().to_owned(),
            )
        } else {
            let line = stdout
                .lines()
                .find(|line| line.contains("] steer_current_metadata: "))
                .unwrap_or_else(|| panic!("{pass}: {stdout}"));
            let (severity, detail) = line.split_once("] steer_current_metadata: ").unwrap();
            (
                severity.trim_start_matches('[').to_lowercase(),
                detail.to_owned(),
            )
        };
        checks.push((pass, severity, detail));
    }
    checks
}

#[test]
fn doctor_warns_about_one_deferred_source_with_and_without_a_prior_extract() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    let _stable = write_codex_session(&store, 1, "Stable session");
    let changing = write_codex_session(&store, 2, "Changing session");

    let omitted = publish_with_admission_drift(&store, &changing, "First drift");
    assert_eq!(
        (omitted.sources_deferred, omitted.sources_carried_forward),
        (1, 0)
    );
    for (pass, severity, detail) in doctor_current_checks(&store) {
        assert!(
            ["warning", "critical"].contains(&severity.as_str()),
            "{pass} must warn about the omitted source: [{severity}] {detail}"
        );
        assert!(
            detail
                .contains("deferred sources: 1 (changed during indexing, 0 using prior extracts)"),
            "{pass}: {detail}"
        );
    }

    // A clean pass gives the source an extract and must also clear the warning.
    let stable = aicx::source_index::build(&store, &[], false, false, false).unwrap();
    assert_eq!((stable.sources_deferred, stable.lexical_docs), (0, 2));
    for (pass, severity, detail) in doctor_current_checks(&store) {
        assert_eq!(severity, "green", "{pass}: {detail}");
        assert!(!detail.contains("deferred"), "{pass}: {detail}");
    }

    let carried = publish_with_admission_drift(&store, &changing, "Second drift");
    assert_eq!(
        (carried.sources_deferred, carried.sources_carried_forward),
        (1, 1)
    );
    for (pass, severity, detail) in doctor_current_checks(&store) {
        assert!(
            ["warning", "critical"].contains(&severity.as_str()),
            "{pass} must warn about the stale extract: [{severity}] {detail}"
        );
        assert!(
            detail
                .contains("deferred sources: 1 (changed during indexing, 1 using prior extracts)"),
            "{pass}: {detail}"
        );
    }
}

#[test]
#[cfg_attr(
    windows,
    ignore = "NTFS does not keep the 2 GiB source sparse; the case takes 14 minutes there"
)]
fn doctor_separates_size_and_parse_skips_from_drift_and_keeps_critical() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    let _stable = write_codex_session(&store, 1, "Stable session");
    let changing = write_codex_session(&store, 2, "Changing session");
    // Sparse, so the reader limit is crossed without writing the bytes.
    let oversized = write_claude_session(&store, 3, "Oversized session");
    std::fs::OpenOptions::new()
        .write(true)
        .open(oversized)
        .unwrap()
        .set_len(DEFAULT_MAX_SOURCE_BYTES as u64 + 1)
        .unwrap();
    let malformed = write_claude_session(&store, 4, "Malformed session");
    std::fs::write(malformed, [0xff, 0xfe, b'\n']).unwrap();

    let report = publish_with_admission_drift(&store, &changing, "Drift");
    assert_eq!((report.sources_deferred, report.sources_skipped), (1, 2));
    let findings = [
        "deferred sources: 1 (changed during indexing, 0 using prior extracts)",
        "skipped sources (size limit): 1",
        "skipped sources (read or parse failure): 1",
    ];
    let assert_findings = |expected_severity: &str| {
        for (pass, severity, detail) in doctor_current_checks(&store) {
            assert_eq!(severity, expected_severity, "{pass}: {detail}");
            for finding in findings {
                assert!(
                    detail.contains(finding),
                    "{pass} lacks `{finding}`: {detail}"
                );
            }
        }
    };
    assert_findings("warning");

    // An unreadable lexical index is Critical by itself. The coverage findings
    // join it and must not replace or soften it.
    let generation =
        aicx::vector_index::resolve_hybrid_generation_dir(&store.join("indexed/_all/hybrid"));
    let meta = generation
        .join(aicx_retrieve::TANTIVY_INDEX_DIR)
        .join("meta.json");
    assert!(meta.is_file(), "{}", meta.display());
    std::fs::write(meta, "{broken").unwrap();
    assert_findings("critical");
}

fn search_cli(store: &Path, query: &str, scope: &[&str]) -> Value {
    let output = command(store, env!("CARGO_BIN_EXE_aicx"))
        .args(["search", query, "--json"])
        .args(scope)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn scheduled_pass_indexes_a_source_deferred_during_admission() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    // The scheduled pass refreshes the catalog itself, so the sessions live
    // where discovery finds them.
    let sessions = home.join(".codex/sessions/2026/10/01");
    std::fs::create_dir_all(&sessions).unwrap();
    let [_stable, changing] = [(1, "Stable session"), (2, "Changing session")].map(|(n, text)| {
        let sid = format!("00000000-0000-4000-8000-{n:012}");
        let path = sessions.join(format!("rollout-2026-10-01T10-00-00-{sid}.jsonl"));
        write_codex_source(&path, &sid, text);
        path
    });
    aicx::catalog::rebuild(&store, &home).unwrap();

    // The first deferral has no extract to fall back on, the second a stale one.
    for (token, reason) in [
        ("xylophone", "source_changed_during_read"),
        ("zeppelin", "source_changed_using_prior_extract"),
    ] {
        let report = publish_with_admission_drift(&store, &changing, token);
        assert_eq!(report.sources_deferred, 1, "{token}");
        let deferred = search_cli(&store, token, &[]);
        assert_eq!(deferred["results"], 0, "{token} is not indexed yet");
        assert_eq!(
            deferred["coverage"]["deferred_sources"],
            json!({"count": 1, "reasons": {reason: 1}}),
            "{token}: {}",
            deferred["coverage"]
        );

        // The source is frozen from here on.
        let output = command(&store, env!("CARGO_BIN_EXE_aicx"))
            .args(["maintain", "--scheduled", "--json"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pass: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(pass["catalog_rebuilt"], false, "{pass}");
        assert_eq!(pass["index_unchanged"], false, "{pass}");

        let retried = search_cli(&store, token, &[]);
        assert_eq!(
            retried["results"], 1,
            "{token} must be searchable: {retried}"
        );
        assert_ne!(
            retried["coverage"]["generation_id"],
            deferred["coverage"]["generation_id"]
        );
        assert_eq!(
            retried["coverage"]["deferred_sources"],
            json!({"count": 0, "reasons": {}})
        );
        assert_eq!(retried["coverage"]["status"], "complete");
    }
}

/// Call `aicx_search` through the real stdio server. `scope` adds to the query.
fn search_mcp(store: &Path, query: &str, scope: Value) -> Value {
    let mut arguments = json!({"query": query, "hours": 0});
    arguments
        .as_object_mut()
        .unwrap()
        .extend(scope.as_object().unwrap().clone());
    let mut child = command(store, env!("CARGO_BIN_EXE_aicx-mcp"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (sender, receiver) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(message) = serde_json::from_str::<Value>(&line) {
                let _ = sender.send(message);
            }
        }
    });
    let mut stdin = child.stdin.take().unwrap();
    for message in [
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"deferral-scope","version":"1"}}}),
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"aicx_search","arguments":arguments}}),
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    let response = loop {
        match receiver.recv_timeout(Duration::from_secs(25)) {
            Ok(message) if message["id"] == 2 => break Ok(message),
            Ok(_) => continue,
            Err(error) => break Err(error),
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    reader.join().unwrap();
    let response = response.expect("MCP search response");
    let text = response["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("{response}"));
    serde_json::from_str(text).unwrap()
}

/// The same scope through both surfaces.
fn search_both_for(
    store: &Path,
    query: &str,
    cli: &[&str],
    mcp: Value,
) -> [(&'static str, Value); 2] {
    [
        ("CLI", search_cli(store, query, cli)),
        ("MCP", search_mcp(store, query, mcp)),
    ]
}

/// The same `telescope` scope used by the deferral coverage cases.
fn search_both(store: &Path, cli: &[&str], mcp: Value) -> [(&'static str, Value); 2] {
    search_both_for(store, "telescope", cli, mcp)
}

fn served_generation(store: &Path) -> PathBuf {
    aicx::vector_index::resolve_hybrid_generation_dir(&store.join("indexed/_all/hybrid"))
}

fn coverage_receipt_path(generation: &Path) -> PathBuf {
    generation.join("source-coverage.v1.json")
}

fn rewrite_catalog_date(store: &Path, session_id: &str, date: &str) {
    let path = store.join("catalog/sessions.jsonl");
    let mut entries = std::fs::read_to_string(&path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    let entry = entries
        .iter_mut()
        .find(|entry| entry["session_id"] == session_id)
        .unwrap_or_else(|| panic!("missing catalog session {session_id}"));
    entry["date"] = json!(date);
    std::fs::write(
        path,
        entries
            .iter()
            .map(|entry| format!("{entry}\n"))
            .collect::<String>(),
    )
    .unwrap();
}

fn set_receipt_activity(receipt: &mut Value, session_id: &str, first: &str, last: Option<&str>) {
    receipt["activity"] = json!({
        format!("codex:{session_id}"): {"first": first, "last": last},
    });
}

fn assert_search_ids_and_coverage(
    found: &Value,
    expected_ids: &[&str],
    scanned: usize,
    total: usize,
    status: &str,
    deferred: Value,
    label: &str,
) {
    assert_eq!(found["results"], expected_ids.len(), "{label}: {found}");
    let mut ids = found["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{label}: {found}"))
        .iter()
        .map(|item| {
            item["session_id"]
                .as_str()
                .unwrap_or_else(|| panic!("{label}: {item}"))
        })
        .collect::<Vec<_>>();
    ids.sort_unstable();
    let mut expected = expected_ids.to_vec();
    expected.sort_unstable();
    assert_eq!(ids, expected, "{label}: {found}");
    let coverage = &found["coverage"];
    assert_eq!(coverage["scanned_sessions"], scanned, "{label}: {coverage}");
    assert_eq!(coverage["total_sessions"], total, "{label}: {coverage}");
    assert_eq!(coverage["status"], status, "{label}: {coverage}");
    assert_eq!(
        coverage["deferred_sources"], deferred,
        "{label}: {coverage}"
    );
}

#[test]
fn search_reports_a_deferral_only_inside_the_requested_scope() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    let _stable = write_codex_session(&store, 1, "Stable telescope");
    let changing = write_codex_session(&store, 2, "Changing telescope");
    let _foreign = write_claude_session(&store, 3, "Foreign telescope");

    // (scope, CLI arguments, MCP arguments) for the drifted Codex session and
    // for the settled Claude session.
    let affected = [
        (
            "project",
            vec!["-p", "loctree/aicx"],
            json!({"project":"loctree/aicx"}),
        ),
        ("agent", vec!["--agent", "codex"], json!({"agent":"codex"})),
        (
            "date",
            vec!["--date", "2026-09-30..2026-10-02"],
            json!({"date":"2026-09-30..2026-10-02"}),
        ),
    ];
    let unrelated = [
        (
            "project",
            vec!["-p", "fixture/other"],
            json!({"project":"fixture/other"}),
        ),
        (
            "agent",
            vec!["--agent", "claude"],
            json!({"agent":"claude"}),
        ),
        (
            "date",
            vec!["--date", "2026-11-04..2026-11-06"],
            json!({"date":"2026-11-04..2026-11-06"}),
        ),
    ];

    for (carried, reason) in [
        (false, "source_changed_during_read"),
        (true, "source_changed_using_prior_extract"),
    ] {
        if carried {
            aicx::source_index::build(&store, &[], false, false, false).unwrap();
        }
        let report = publish_with_admission_drift(&store, &changing, "Drift");
        assert_eq!(
            (report.sources_deferred, report.sources_carried_forward),
            (1, usize::from(carried))
        );
        for (scope, cli, mcp) in &affected {
            for (surface, found) in search_both(&store, cli, mcp.clone()) {
                let coverage = &found["coverage"];
                assert_eq!(
                    coverage["deferred_sources"],
                    json!({"count": 1, "reasons": {reason: 1}}),
                    "{surface} {scope}: {coverage}"
                );
                assert_eq!(coverage["status"], "incomplete", "{surface} {scope}");
                assert_eq!(coverage["total_sessions"], 2, "{surface} {scope}");
                // A prior extract is stale but searchable, so nothing is skipped.
                let (hits, skipped) = if carried { (2, 0) } else { (1, 1) };
                assert_eq!(found["results"], hits, "{surface} {scope}: {found}");
                assert_eq!(
                    coverage["skipped_sources"]["count"], skipped,
                    "{surface} {scope}: {coverage}"
                );
            }
        }
        for (scope, cli, mcp) in &unrelated {
            for (surface, found) in search_both(&store, cli, mcp.clone()) {
                let coverage = &found["coverage"];
                assert_eq!(
                    coverage["deferred_sources"],
                    json!({"count": 0, "reasons": {}}),
                    "{surface} {scope}: {coverage}"
                );
                assert_eq!(coverage["status"], "complete", "{surface} {scope}");
                assert_eq!(coverage["total_sessions"], 1, "{surface} {scope}");
                assert_eq!(found["results"], 1, "{surface} {scope}: {found}");
            }
        }
    }
}

#[test]
fn single_day_date_scope_returns_all_sessions_active_that_day_via_cli_and_mcp() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    let marker = "telescope";
    let first = write_codex_session_with_activity(
        &store,
        101,
        "20261001",
        &[(
            "2026-10-01",
            "Stable telescope records the first full observation.",
        )],
    );
    let spanning = write_codex_session_with_activity(
        &store,
        102,
        "2026-10-01",
        &[
            (
                "2026-10-01",
                "The telescope records the first day of a full observation.",
            ),
            (
                "2026-10-20",
                "The telescope records the next full observation.",
            ),
        ],
    );
    let _later = write_codex_session_with_activity(
        &store,
        103,
        "2026-10-21",
        &[(
            "2026-10-21",
            "The telescope records a later full observation.",
        )],
    );
    aicx::source_index::build(&store, &[], false, false, false).unwrap();

    let mut expected = vec![first, spanning];
    expected.sort_unstable();
    for (scope, cli, mcp) in [
        (
            "single day",
            vec!["--date", "2026-10-01"],
            json!({"date":"2026-10-01"}),
        ),
        (
            "single-day range",
            vec!["--date", "2026-10-01..2026-10-01"],
            json!({"date":"2026-10-01..2026-10-01"}),
        ),
    ] {
        for (surface, found) in search_both_for(&store, marker, &cli, mcp) {
            assert_eq!(found["results"], 2, "{surface} {scope}: {found}");
            let mut ids = found["items"]
                .as_array()
                .unwrap_or_else(|| panic!("{surface} {scope}: {found}"))
                .iter()
                .map(|item| {
                    item["session_id"]
                        .as_str()
                        .unwrap_or_else(|| panic!("{surface} {scope}: {item}"))
                        .to_owned()
                })
                .collect::<Vec<_>>();
            ids.sort_unstable();
            assert_eq!(ids, expected, "{surface} {scope}: {found}");

            let coverage = &found["coverage"];
            assert_eq!(
                coverage["scanned_sessions"], 2,
                "{surface} {scope}: {coverage}"
            );
            assert_eq!(
                coverage["total_sessions"], 2,
                "{surface} {scope}: {coverage}"
            );
            assert_eq!(
                coverage["status"], "complete",
                "{surface} {scope}: {coverage}"
            );
        }
    }
}

#[test]
fn legacy_mixed_date_receipts_keep_spans_ordered_without_rewriting_them() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    let session_id = write_codex_session_with_activity(
        &store,
        201,
        "2026-10-01",
        &[
            ("2026-10-01", "The telescope records the first observation."),
            ("2026-10-20", "The telescope records the last observation."),
        ],
    );
    aicx::source_index::build(&store, &[], false, false, false).unwrap();
    let generation = served_generation(&store);
    let receipt_path = coverage_receipt_path(&generation);
    let published_receipt = std::fs::read(&receipt_path).unwrap();
    let no_deferrals = json!({"count": 0, "reasons": {}});

    // Older receipts carry no activity. Their span is reconstructed from the
    // catalog start and the published Tantivy date; both date encodings must
    // produce the same inclusive interval.
    for catalog_date in ["2026-10-01", "20261001"] {
        rewrite_catalog_date(&store, &session_id, catalog_date);
        let mut legacy: Value = serde_json::from_slice(&published_receipt).unwrap();
        legacy.as_object_mut().unwrap().remove("activity");
        std::fs::write(&receipt_path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let before_search = std::fs::read(&receipt_path).unwrap();

        for day in ["2026-10-01", "2026-10-11", "2026-10-20"] {
            let found = search_cli(&store, "telescope", &["--date", day]);
            assert_search_ids_and_coverage(
                &found,
                &[&session_id],
                1,
                1,
                "complete",
                no_deferrals.clone(),
                &format!("legacy {catalog_date} {day}"),
            );
        }
        let after = search_cli(&store, "telescope", &["--date", "2026-10-21"]);
        assert_search_ids_and_coverage(
            &after,
            &[],
            0,
            0,
            "complete",
            no_deferrals.clone(),
            &format!("legacy {catalog_date} after end"),
        );
        assert_eq!(std::fs::read(&receipt_path).unwrap(), before_search);
    }

    // A published pre-fix receipt can persist the same bounds inverted. Read
    // repair must normalize it in memory, leaving its on-disk bytes intact.
    rewrite_catalog_date(&store, &session_id, "20261001");
    let mut inverted: Value = serde_json::from_slice(&published_receipt).unwrap();
    set_receipt_activity(&mut inverted, &session_id, "2026-10-20", Some("20261001"));
    std::fs::write(&receipt_path, serde_json::to_vec(&inverted).unwrap()).unwrap();
    let before_search = std::fs::read(&receipt_path).unwrap();
    for day in ["2026-10-01", "2026-10-11", "2026-10-20"] {
        let found = search_cli(&store, "telescope", &["--date", day]);
        assert_search_ids_and_coverage(
            &found,
            &[&session_id],
            1,
            1,
            "complete",
            no_deferrals.clone(),
            &format!("inverted receipt {day}"),
        );
    }
    let after = search_cli(&store, "telescope", &["--date", "2026-10-21"]);
    assert_search_ids_and_coverage(
        &after,
        &[],
        0,
        0,
        "complete",
        no_deferrals.clone(),
        "inverted receipt after end",
    );
    assert_eq!(std::fs::read(&receipt_path).unwrap(), before_search);

    // The omission path must apply the identical repair before coverage is
    // scoped, even though no matching passage can be returned.
    std::fs::remove_dir_all(&store).unwrap();
    std::fs::create_dir_all(store.join("catalog")).unwrap();
    let _stable = write_codex_session_with_activity(
        &store,
        204,
        "2026-11-01",
        &[(
            "2026-11-01",
            "A stable control session stays outside the October scope.",
        )],
    );
    let omitted_id = write_codex_session_with_activity(
        &store,
        202,
        "20261001",
        &[
            ("2026-10-01", "The telescope starts before publication."),
            ("2026-10-20", "The telescope is still active later."),
        ],
    );
    let source = store.join(format!("{omitted_id}.jsonl"));
    let report = publish_with_post_read_drift(&store, &source, "changed after source read");
    assert_eq!(report.sources_deferred, 1);
    let generation = served_generation(&store);
    let receipt_path = coverage_receipt_path(&generation);
    let mut omitted: Value =
        serde_json::from_slice(&std::fs::read(&receipt_path).unwrap()).unwrap();
    let activity_key = format!("codex:{omitted_id}");
    assert_eq!(omitted["activity"][&activity_key]["first"], "2026-10-01");
    assert_eq!(omitted["activity"][&activity_key]["last"], "2026-10-20");
    let deferred = json!({"count": 1, "reasons": {"source_changed_during_read": 1}});
    let fresh_bytes = std::fs::read(&receipt_path).unwrap();
    for day in ["2026-10-01", "2026-10-11", "2026-10-20"] {
        let found = search_cli(&store, "telescope", &["--date", day]);
        assert_search_ids_and_coverage(
            &found,
            &[],
            0,
            1,
            "incomplete",
            deferred.clone(),
            &format!("omitted fresh receipt {day}"),
        );
    }
    let after = search_cli(&store, "telescope", &["--date", "2026-10-21"]);
    assert_search_ids_and_coverage(
        &after,
        &[],
        0,
        0,
        "complete",
        no_deferrals.clone(),
        "omitted fresh receipt after end",
    );
    assert_eq!(std::fs::read(&receipt_path).unwrap(), fresh_bytes);

    set_receipt_activity(&mut omitted, &omitted_id, "2026-10-20", Some("20261001"));
    std::fs::write(&receipt_path, serde_json::to_vec(&omitted).unwrap()).unwrap();
    let before_search = std::fs::read(&receipt_path).unwrap();
    for day in ["2026-10-01", "2026-10-11", "2026-10-20"] {
        let found = search_cli(&store, "telescope", &["--date", day]);
        assert_search_ids_and_coverage(
            &found,
            &[],
            0,
            1,
            "incomplete",
            deferred.clone(),
            &format!("omitted inverted receipt {day}"),
        );
    }
    let after = search_cli(&store, "telescope", &["--date", "2026-10-21"]);
    assert_search_ids_and_coverage(
        &after,
        &[],
        0,
        0,
        "complete",
        no_deferrals,
        "omitted inverted receipt after end",
    );
    assert_eq!(std::fs::read(&receipt_path).unwrap(), before_search);
}

#[test]
fn deferred_unknown_end_is_bounded_by_the_served_publication_day() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    let _stable = write_codex_session_with_activity(
        &store,
        205,
        "2025-01-01",
        &[(
            "2025-01-01",
            "A stable control session is outside every asserted scope.",
        )],
    );
    let session_id = write_codex_session_with_activity(
        &store,
        203,
        "2026-10-01",
        &[(
            "2026-10-01",
            "The telescope is deferred before publication.",
        )],
    );
    let source = store.join(format!("{session_id}.jsonl"));
    let report = publish_with_admission_drift(&store, &source, "changed during publication");
    assert_eq!(report.sources_deferred, 1);
    let generation = served_generation(&store);
    let manifest_path = generation.join("manifest.json");
    let mut manifest: Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["build_completed_at"] = json!("2026-12-01T10:01:00Z");
    std::fs::write(
        &manifest_path,
        serde_json::to_vec_pretty(&manifest).unwrap(),
    )
    .unwrap();
    let generation_id = manifest["generation_id"].clone();
    assert_eq!(manifest["build_completed_at"], "2026-12-01T10:01:00Z");

    let receipt_path = coverage_receipt_path(&generation);
    let published_receipt = std::fs::read(&receipt_path).unwrap();
    let deferred = json!({"count": 1, "reasons": {"source_changed_during_read": 1}});
    let no_deferrals = json!({"count": 0, "reasons": {}});
    for (variant, use_stored_activity) in [("legacy", false), ("stored null", true)] {
        let mut receipt: Value = serde_json::from_slice(&published_receipt).unwrap();
        if use_stored_activity {
            set_receipt_activity(&mut receipt, &session_id, "2026-10-01", None);
        } else {
            receipt.as_object_mut().unwrap().remove("activity");
        }
        std::fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        let before_search = std::fs::read(&receipt_path).unwrap();

        for day in ["2026-11-06", "2026-12-01"] {
            let found = search_cli(&store, "telescope", &["--date", day]);
            assert_eq!(
                found["coverage"]["generation_id"], generation_id,
                "{variant} {day}"
            );
            assert_search_ids_and_coverage(
                &found,
                &[],
                0,
                1,
                "incomplete",
                deferred.clone(),
                &format!("{variant} in publication {day}"),
            );
        }
        for day in ["2026-09-30", "2026-12-02", "2026-12-15", "2030-01-01"] {
            let found = search_cli(&store, "telescope", &["--date", day]);
            assert_eq!(
                found["coverage"]["generation_id"], generation_id,
                "{variant} {day}"
            );
            assert_search_ids_and_coverage(
                &found,
                &[],
                0,
                0,
                "complete",
                no_deferrals.clone(),
                &format!("{variant} outside publication {day}"),
            );
        }
        assert_eq!(std::fs::read(&receipt_path).unwrap(), before_search);
    }
}

#[test]
fn date_scope_reports_a_deferred_session_on_its_last_active_day() {
    let home = test_home::isolated_home!();
    let store = private_store(&home);
    let _stable = write_codex_session(&store, 1, "Stable telescope");
    let multiday = write_codex_session(&store, 2, "First day");
    let later = |message: &str| {
        format!(
            "{}\n",
            json!({"timestamp":"2026-10-20T10:00:00Z","type":"event_msg","payload":{"type":"user_message","message":message}})
        )
    };
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(&multiday)
        .unwrap();
    file.write_all(later("Second day telescope").as_bytes())
        .unwrap();
    let scope = || {
        search_both(
            &store,
            &["--date", "2026-10-19..2026-10-21"],
            json!({"date":"2026-10-19..2026-10-21"}),
        )
    };

    aicx::source_index::build(&store, &[], false, false, false).unwrap();
    let mut problems = Vec::new();
    for (surface, found) in scope() {
        // The index dates the session by its last frame, so the hit is in range.
        assert_eq!(found["results"], 1, "{surface}: {found}");
        if found["coverage"]["total_sessions"] == 0 {
            problems.push(format!(
                "{surface} settled: 1 hit, coverage {}",
                found["coverage"]
            ));
        }
    }

    std::fs::remove_dir_all(store.join("indexed")).unwrap();
    std::fs::remove_dir_all(store.join("extracts")).unwrap();
    let drift = Arc::new(AtPublish {
        path: multiday.clone(),
        phase: "index_admission",
        replacement: false,
        bytes: later("Drift").into_bytes(),
        fired: AtomicBool::new(false),
    });
    let report =
        aicx::source_index::build_with_reporter(&store, &[], false, true, false, drift).unwrap();
    assert_eq!(
        (report.sources_deferred, report.sources_carried_forward),
        (1, 0)
    );
    for (surface, found) in scope() {
        if found["coverage"]["status"] != "incomplete" {
            problems.push(format!(
                "{surface} deferred: coverage {}",
                found["coverage"]
            ));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
}

#[path = "../src/test_home.rs"]
mod test_home;
