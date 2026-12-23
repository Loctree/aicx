//! PR #132, open contracts. Every test here fails on dcdc2dd3. D2, D3 and D5 pass on main.
#![cfg(all(feature = "app", unix))]

use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
};

use aicx::progress::{NoopReporter, Phase, PhaseOutcome, Reporter};
use aicx::source_index::{SourceIndexMode, SourceIndexReport};
use aicx_retrieve::Manifest;
use serde_json::json;

/// Runs `act` once, when the named build phase starts.
struct At<F> {
    phase: &'static str,
    act: F,
    fired: AtomicBool,
}

impl<F: Fn() + Send + Sync> Reporter for At<F> {
    fn phase_start(&self, phase: &Phase) {
        if phase.name == self.phase && !self.fired.swap(true, Ordering::SeqCst) {
            (self.act)();
        }
    }
    fn phase_tick(&self, _: &Phase, _: u64) {}
    fn phase_finish(&self, _: &Phase, _: &PhaseOutcome) {}
}

fn at(phase: &'static str, act: impl Fn() + Send + Sync + 'static) -> Arc<dyn Reporter> {
    let fired = AtomicBool::new(false);
    Arc::new(At { phase, act, fired })
}

/// A private store. `isolated_home!` runs each test alone in a child process.
fn store(home: &Path) -> PathBuf {
    let store = home.join(".aicx");
    fs::create_dir_all(store.join("catalog")).unwrap();
    unsafe {
        std::env::set_var("HOME", home);
        std::env::set_var("AICX_HOME", &store);
    }
    store
}

fn message(text: &str) -> String {
    let payload = json!({"type":"user_message","message":text});
    let row = json!({"timestamp":"2026-10-01T10:00:02Z","type":"event_msg","payload":payload});
    format!("{row}\n")
}

fn content(n: u32, text: &str) -> String {
    let cwd = env!("CARGO_MANIFEST_DIR");
    let meta = json!({"id":session_id(n),"cwd":cwd,"timestamp":"2026-10-01T10:00:00Z"});
    let row = json!({"timestamp":"2026-10-01T10:00:00Z","type":"session_meta","payload":meta});
    format!("{row}\n{}", message(text))
}

fn session_id(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

fn session(store: &Path, n: u32, text: &str) -> PathBuf {
    let path = store.join(format!("{}.jsonl", session_id(n)));
    fs::write(&path, content(n, text)).unwrap();
    let meta = fs::metadata(&path).unwrap();
    let modified = meta.mtime() * 1_000_000_000 + meta.mtime_nsec();
    let row = json!({
        "schema": "aicx.catalog.session.v1", "agent": "codex", "session_id": session_id(n),
        "source_path": path, "project": "loctree/aicx", "cwd": env!("CARGO_MANIFEST_DIR"),
        "date": "2026-10-01", "source_len": meta.len(), "source_mtime_ns": modified,
    });
    append(&store.join("catalog/sessions.jsonl"), &format!("{row}\n"));
    path
}

fn append(path: &Path, text: &str) {
    let mut file = fs::OpenOptions::new();
    let mut file = file.create(true).append(true).open(path).unwrap();
    file.write_all(text.as_bytes()).unwrap();
}

fn build(store: &Path, reporter: Arc<dyn Reporter>) -> anyhow::Result<SourceIndexReport> {
    aicx::source_index::build_with_mode(
        store,
        &[],
        false,
        false,
        SourceIndexMode::Maintain,
        reporter,
    )
}

fn index(store: &Path) -> SourceIndexReport {
    build(store, Arc::new(NoopReporter)).unwrap()
}

fn text_of(n: u32) -> String {
    let chunks = aicx::vector_index::current_lexical_chunks().unwrap();
    let chunk = chunks
        .iter()
        .find(|chunk| chunk.id.ends_with(&session_id(n)));
    chunk.map(|chunk| chunk.text.clone()).unwrap_or_default()
}

fn hybrid(store: &Path) -> PathBuf {
    store.join("indexed/_all/hybrid")
}

fn current(store: &Path) -> String {
    let name = fs::read_to_string(hybrid(store).join("CURRENT")).unwrap();
    name.trim().to_string()
}

fn generations(store: &Path) -> BTreeSet<String> {
    let entries = fs::read_dir(hybrid(store).join("generations")).unwrap();
    entries
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// A complete copy of CURRENT under another generation name.
fn copy_of_current(store: &Path, name: &str) -> PathBuf {
    let all = hybrid(store).join("generations");
    let (from, to) = (all.join(current(store)), all.join(name));
    fs::create_dir_all(to.join("tantivy_lex")).unwrap();
    for dir in ["", "tantivy_lex"] {
        for entry in fs::read_dir(from.join(dir)).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_file() {
                fs::copy(entry.path(), to.join(dir).join(entry.file_name())).unwrap();
            }
        }
    }
    to
}

/// D1. A kill between the write and the rename of any file leaves its
/// temporary name. That must not keep a whole generation for good.
#[test]
fn a_generation_killed_during_a_write_is_removed() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let left = [
        "manifest.json.tmp",
        "dense.exact_mmap_v1.bin.tmp",
        "tantivy_lex/.tmpAb12Cd",
    ];
    for (n, name) in left.iter().enumerate() {
        let dir = copy_of_current(&store, &format!("g-2026-01-01T00-00-00Z-0000000{n}"));
        fs::remove_file(dir.join("manifest.json")).unwrap();
        fs::write(dir.join(name), "cut").unwrap();
    }
    session(&store, 2, "a second message");
    index(&store);
    assert_eq!(generations(&store), BTreeSet::from([current(&store)]));
}

/// D2. One generation nobody can read must not stop the removal of others.
#[test]
fn an_unreadable_manifest_does_not_stop_cleanup() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let bad = copy_of_current(&store, "g-2026-01-01T00-00-00Z-0000000a");
    fs::write(bad.join("manifest.json"), "{").unwrap();
    for n in 2..5 {
        session(&store, n, "another message");
        index(&store);
    }
    let left = generations(&store);
    assert!(left.len() <= 2, "three runs left {left:?}");
}

/// D3. CURRENT cannot be searched, an older index can. A run that fails after
/// its cleanup must leave that one.
#[test]
fn a_damaged_text_index_keeps_the_last_usable_one() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let older = "g-2026-01-01T00-00-00Z-0000000a";
    let path = copy_of_current(&store, older).join("manifest.json");
    let mut manifest = Manifest::read_from_path(&path).unwrap();
    manifest.build_completed_at -= chrono::Duration::days(1);
    manifest.write_to_path(&path).unwrap();
    let live = hybrid(&store).join("generations").join(current(&store));
    for entry in fs::read_dir(live.join("tantivy_lex")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|end| end == "term") {
            fs::write(path, "cut").unwrap();
        }
    }
    aicx::vector_index::current_lexical_chunks().expect_err("CURRENT cannot be read");
    session(&store, 2, "a second message");
    let rules = store.join(".aicxignore");
    let act = move || fs::write(&rules, "/nowhere\n").unwrap();
    let error = build(&store, at("index_publish", act)).expect_err("a new rule");
    let error = format!("{error:#}");
    assert!(error.contains("privacy policy changed"), "{error}");
    assert!(
        generations(&store).contains(older),
        "nothing usable is left"
    );
}

/// D4. Nothing moves, so nothing may be built again.
#[test]
fn a_session_without_a_final_newline_reaches_the_no_op() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let path = session(&store, 2, "a complete message");
    append(&path, message("the last message").trim_end());
    index(&store);
    index(&store);
    assert!(text_of(2).contains("the last message"));
    assert!(index(&store).unchanged, "built again without a change");
}

/// D4. The same for a damaged line that more text follows.
#[test]
fn a_session_with_one_damaged_line_reaches_the_no_op() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let path = session(&store, 2, "a complete message");
    append(
        &path,
        &format!("{{\"broken\n{}", message("the last message")),
    );
    index(&store);
    index(&store);
    assert!(index(&store).unchanged, "built again without a change");
}

/// D7, also on main. The extract still has the text, the index loses it.
#[test]
fn a_session_that_grew_and_vanished_keeps_its_text() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let path = session(&store, 2, "an earlier message");
    index(&store);
    append(&path, &message("a later message"));
    index(&store);
    assert!(text_of(2).contains("a later message"));
    fs::remove_file(path).unwrap();
    session(&store, 3, "another message");
    index(&store);
    assert!(text_of(2).contains("an earlier message"));
}

#[path = "../src/test_home.rs"]
mod test_home;
