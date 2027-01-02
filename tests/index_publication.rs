//! What a publication may record, and what cleanup may delete, while sessions,
//! rules and readers move.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders
#![cfg(all(feature = "app", unix))]

use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicBool, Ordering},
};

use aicx::progress::{NoopReporter, Phase, PhaseOutcome, Reporter};
use aicx::source_index::{SourceIndexMode, SourceIndexReport};
use aicx_retrieve::{
    DenseChunkRef, EmbedderFingerprint, LexicalIndex, LexicalQuery, Manifest, TantivyAdapter,
};
use serde_json::{Value, json};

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

fn ledger(store: &Path, n: u32) -> Value {
    let raw = fs::read(store.join("indexed/_all/source_parse_state.v1.json")).unwrap();
    let state: Value = serde_json::from_slice(&raw).unwrap();
    let rows = state["sessions"].as_object().unwrap();
    let row = rows.iter().find(|(key, _)| key.ends_with(&session_id(n)));
    row.unwrap().1.clone()
}

fn hybrid(store: &Path) -> PathBuf {
    store.join("indexed/_all/hybrid")
}

fn current(store: &Path) -> String {
    let name = fs::read_to_string(hybrid(store).join("CURRENT")).unwrap();
    name.trim().to_string()
}

/// What the live generation says about the sources it was built from.
fn receipt(store: &Path) -> Value {
    let live = hybrid(store).join("generations").join(current(store));
    serde_json::from_slice(&fs::read(live.join("source-coverage.v1.json")).unwrap()).unwrap()
}

/// What the live generation says it left out, one entry per session.
fn skipped_records(store: &Path) -> Vec<Value> {
    let receipt = receipt(store);
    let details = receipt["details"].as_object().unwrap().values();
    let partial = details.map(|row| row["partial_records"].clone());
    partial.filter(|row| *row != json!({})).collect()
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

/// Publishes the live text again, with a vector for every passage.
fn publish_vectors(source: &str) {
    let chunks = aicx::vector_index::current_lexical_chunks().unwrap();
    let vectors: Vec<_> = chunks
        .iter()
        .map(|chunk| DenseChunkRef {
            chunk: chunk.clone(),
            embedding: vec![0.6, 0.8],
        })
        .collect();
    let model = EmbedderFingerprint {
        model: "test-model".into(),
        url_hash: "test".into(),
        dim: 2,
        distance: "cosine".into(),
    };
    aicx::vector_index::publish_source_hybrid_generation(&chunks, &vectors, source, &model)
        .unwrap();
}

/// Sets the flag when it goes out of scope, also when a test fails. A scope
/// waits for its threads, so a watcher that never sees the flag would hang the
/// test and hide why it failed.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Hidden text must not be published by a build that began before the rule.
#[test]
fn a_rule_added_during_a_build_publishes_nothing() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    session(&store, 2, "a second message");
    let before = current(&store);
    for (phase, file) in [
        ("index_parse", ".aicxignore"),
        ("index_publish", ".aicxignore"),
        ("index_admission", ".aicxignore"),
        ("index_admission", ".megaignore"),
    ] {
        let rules = store.join(file);
        let written = rules.clone();
        let rule = format!("{}\n", env!("CARGO_MANIFEST_DIR"));
        let reporter = at(phase, move || fs::write(&written, &rule).unwrap());
        let error = build(&store, reporter).expect_err(phase);
        let error = format!("{error:#}");
        assert!(error.contains("privacy policy changed"), "{phase}: {error}");
        assert_eq!(current(&store), before, "{phase} {file}");
        assert_eq!(generations(&store).len(), 1, "{phase} {file}: leftovers");
        fs::remove_file(rules).unwrap();
    }
    assert_eq!(index(&store).lexical_docs, 2);
}

/// The ledger decides whether the next run reads a source again. A newer
/// signature beside older text would hide the change for good.
#[test]
fn a_change_after_the_read_keeps_the_signature_of_the_indexed_bytes() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    let grown = session(&store, 1, "grown original");
    let replaced = session(&store, 2, "swapped original");
    let vanished = session(&store, 3, "vanished original");
    session(&store, 4, "stable original");
    let read = [&grown, &replaced].map(|path| fs::metadata(path).unwrap());
    let act = {
        let (grown, replaced) = (grown.clone(), replaced.clone());
        move || {
            append(&grown, &message("grown later"));
            let other = replaced.with_extension("other");
            fs::write(&other, content(2, "swapped renewed!")).unwrap();
            fs::rename(other, &replaced).unwrap();
            fs::remove_file(&vanished).unwrap();
        }
    };
    let first = build(&store, at("index_admission", act)).unwrap();
    assert_eq!((first.lexical_docs, first.sources_deferred), (4, 3));
    assert!(first.pending_count_known);
    for (n, meta) in [(1, &read[0]), (2, &read[1])] {
        assert_eq!(ledger(&store, n)["source_len"], meta.len(), "session {n}");
        assert!(text_of(n).contains("original"), "session {n}");
    }
    assert!(!text_of(1).contains("grown later"));
    let receipt = receipt(&store).to_string();
    assert_eq!(receipt.matches("source_changed_after_read").count(), 3);

    let second = index(&store);
    assert_eq!((second.lexical_docs, second.sources_deferred), (4, 0));
    assert!(text_of(1).contains("grown later"));
    assert!(text_of(2).contains("swapped renewed!"));
    let length = fs::metadata(&grown).unwrap().len();
    assert_eq!(ledger(&store, 1)["source_len"], length);
    assert!(index(&store).unchanged, "nothing moved since");
}

/// A record cut in half is not text, and it must not cost the machine a new
/// index on every pass either.
#[test]
fn a_cut_last_record_settles_and_returns_once_it_is_complete() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let torn = session(&store, 2, "a complete message");
    let last = message("the finished sentence");
    append(&torn, &last[..last.len() - 20]);

    let first = index(&store);
    assert_eq!((first.lexical_docs, first.sources_deferred), (1, 1));
    let second = index(&store);
    assert_eq!((second.lexical_docs, second.sources_deferred), (2, 0));
    assert!(text_of(2).contains("a complete message"));
    assert!(!text_of(2).contains("finished"));
    let receipt = receipt(&store);
    let details = receipt["details"].as_object().unwrap();
    let cut = details
        .iter()
        .find(|(key, _)| key.ends_with(&session_id(2)));
    let cut = cut.expect("the cut session has details").1;
    assert!(cut["partial_records"].is_object(), "{cut}");
    let doubts = cut["uncertain"].as_object();
    assert!(doubts.is_none_or(|doubts| doubts.is_empty()), "{cut}");
    assert!(index(&store).unchanged, "the cut record is settled");

    append(&torn, &last[last.len() - 20..]);
    index(&store);
    assert!(text_of(2).contains("the finished sentence"));
    assert!(index(&store).unchanged);
}

#[test]
fn cleanup_removes_only_what_nobody_uses_or_wrote() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let all = hybrid(&store).join("generations");
    let outside = home.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep"), "mine").unwrap();
    let name = |n: u32| format!("g-2026-01-0{n}T00-00-00Z-0000000{n}");

    let unused = copy_of_current(&store, &name(1));
    fs::write(unused.join(".DS_Store"), "finder").unwrap();
    let half = copy_of_current(&store, &name(2));
    fs::remove_file(half.join("manifest.json")).unwrap();
    fs::remove_file(half.join("tantivy_lex/meta.json")).unwrap();
    fs::create_dir(all.join(name(3))).unwrap();
    let used = copy_of_current(&store, &name(4));
    let reader = TantivyAdapter::open_existing(used).unwrap();
    let noted = copy_of_current(&store, &name(5));
    fs::write(noted.join("notes.txt"), "mine").unwrap();
    let linked = copy_of_current(&store, &name(6));
    symlink(&outside, linked.join("tantivy_lex/link")).unwrap();
    symlink(&outside, all.join(name(7))).unwrap();
    copy_of_current(&store, "g-before-the-move");

    session(&store, 2, "a second message");
    let report = index(&store);
    assert!(report.freed_bytes > 0);
    let mut expected = BTreeSet::from([4, 5, 6, 7].map(name));
    expected.extend([current(&store), "g-before-the-move".into()]);
    assert_eq!(generations(&store), expected);
    assert_eq!(fs::read(outside.join("keep")).unwrap(), b"mine");
    assert_eq!(fs::read(noted.join("notes.txt")).unwrap(), b"mine");

    drop(reader);
    let report = index(&store);
    assert!(report.unchanged && report.freed_bytes > 0);
    expected.remove(&name(4));
    assert_eq!(generations(&store), expected, "its reader has left");
}

/// CURRENT is gone and the run fails after cleanup. The newest index must
/// still be there, because it may be the only one that can be recovered.
#[test]
fn a_failed_run_without_current_leaves_the_newest_index() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let newest = current(&store);
    // An older publication under a name that sorts last.
    let older = copy_of_current(&store, "g-2030-01-01T00-00-00Z-0000000a");
    let path = older.join("manifest.json");
    let mut manifest = Manifest::read_from_path(&path).unwrap();
    manifest.build_completed_at -= chrono::Duration::days(1);
    manifest.write_to_path(&path).unwrap();
    fs::remove_file(hybrid(&store).join("CURRENT")).unwrap();

    let blocked = store.join(".megaignore");
    fs::create_dir(&blocked).unwrap();
    build(&store, Arc::new(NoopReporter)).expect_err("rules cannot be read");
    assert_eq!(generations(&store), BTreeSet::from([newest]));

    fs::remove_dir(blocked).unwrap();
    assert_eq!(index(&store).lexical_docs, 1);
    assert_eq!(generations(&store), BTreeSet::from([current(&store)]));
}

/// A readable manifest does not make the vectors usable. While CURRENT has none
/// that open, the newest copy that does must stay, whatever its age.
#[test]
fn a_damaged_vector_payload_keeps_the_last_usable_one() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    publish_vectors("one");
    let names = ["a", "b"].map(|end| format!("g-2026-01-01T00-00-00Z-0000000{end}"));
    for (name, days) in names.iter().zip([2, 1]) {
        let path = copy_of_current(&store, name).join("manifest.json");
        let mut manifest = Manifest::read_from_path(&path).unwrap();
        manifest.build_completed_at -= chrono::Duration::days(days);
        manifest.write_to_path(&path).unwrap();
    }
    let live = hybrid(&store).join("generations").join(current(&store));
    let payload = live.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME);
    fs::write(payload, "cut").unwrap();

    session(&store, 2, "a second message");
    let _ = build(&store, Arc::new(NoopReporter));
    let left = generations(&store);
    assert!(
        left.contains(&names[1]),
        "the last usable vectors: {left:?}"
    );
    assert!(!left.contains(&names[0]), "one copy is enough: {left:?}");
}

/// The lock belongs to the open directory, so threads stand for processes.
#[test]
fn readers_follow_publications_without_an_error_or_an_empty_answer() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let chunks = aicx::vector_index::current_lexical_chunks().unwrap();
    let done = AtomicBool::new(false);
    let reads = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let mut reads = 0;
                    while !done.load(Ordering::SeqCst) {
                        let found = aicx::vector_index::current_lexical_chunks();
                        assert_eq!(found.expect("a live index").len(), 1);
                        reads += 1;
                    }
                    reads
                })
            })
            .collect();
        let stop = StopOnDrop(&done);
        for n in 0..60 {
            let source = format!("publication {n}");
            aicx::vector_index::publish_source_lexical_generation(&chunks, &source).unwrap();
        }
        drop(stop);
        readers
            .into_iter()
            .map(|reader| reader.join().unwrap())
            .sum::<usize>()
    });
    assert!(reads > 60, "only {reads} reads met 60 publications");
    index(&store);
    assert_eq!(generations(&store), BTreeSet::from([current(&store)]));
}

/// With vectors in CURRENT nothing is held in reserve, so the reader's own
/// lock is all that protects what it has open.
#[test]
fn a_publication_keeps_the_index_a_reader_has_open() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    publish_vectors("one");
    let open = aicx::vector_index::pin_current(&hybrid(&store)).unwrap();
    let used = current(&store);
    publish_vectors("two");
    let expected = BTreeSet::from([used, current(&store)]);
    assert_eq!(expected.len(), 2);
    assert_eq!(generations(&store), expected);
    assert!(open.join("manifest.json").is_file());

    drop(open);
    publish_vectors("three");
    assert_eq!(generations(&store), BTreeSet::from([current(&store)]));
}

/// CURRENT can move between reading it and locking its target. The generation
/// it left is locked for removal at once. Real ones are seconds apart, and no
/// name returns while a reader could still hold it.
#[test]
fn a_reader_follows_current_when_its_first_choice_is_retired() {
    let home = test_home::isolated_home!();
    let root = hybrid(&store(&home));
    let dirs: Vec<_> = (10..26)
        .map(|n| root.join(format!("generations/g-2026-01-01T00-00-00Z-000000{n}")))
        .collect();
    let publish = |dir: &Path| {
        let name = dir.file_name().unwrap().to_str().unwrap();
        fs::write(root.join("next"), name).unwrap();
        fs::rename(root.join("next"), root.join("CURRENT")).unwrap();
    };
    let retire = |dir: &Path| {
        let file = fs::File::open(dir).unwrap();
        file.lock().unwrap();
        file
    };
    for dir in &dirs {
        fs::create_dir_all(dir).unwrap();
    }
    publish(&dirs[0]);
    let mut retired: Vec<_> = dirs[1..].iter().map(|dir| retire(dir)).collect();
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        if let Err(error) = aicx::vector_index::pin_current(&root) {
                            return Some(format!("{error:#}"));
                        }
                    }
                    None
                })
            })
            .collect();
        let stop = StopOnDrop(&done);
        for n in 1..40 {
            drop(retired.remove(0));
            publish(&dirs[n % dirs.len()]);
            retired.push(retire(&dirs[(n - 1) % dirs.len()]));
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        drop(stop);
        for reader in readers {
            assert_eq!(reader.join().unwrap(), None);
        }
    });
}

/// Sparse files: enormous by their length, empty on the disk.
#[test]
fn a_build_that_cannot_fit_stops_before_it_reads() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let before = current(&store);
    let sparse: Vec<_> = (10..26).map(|n| session(&store, n, "huge")).collect();
    for path in &sparse {
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(15 << 40).unwrap();
        assert!(fs::metadata(path).unwrap().blocks() < 1024);
    }
    let reporter = at("index_parse", || panic!("the build began"));
    let error = build(&store, reporter).expect_err("it cannot fit");
    let error = format!("{error:#}");
    assert!(error.contains("insufficient disk space"), "{error}");
    assert_eq!(current(&store), before);
    for path in &sparse {
        fs::write(path, content(10, "small again")).unwrap();
    }
    assert_eq!(index(&store).lexical_docs, 17);
}

/// The store may live elsewhere through a link. Only the store moves: neither
/// its neighbours nor what its own links point at become reachable.
#[test]
fn a_linked_store_opens_nothing_else_on_its_volume() {
    use aicx_parser::sanitize::{validate_read_path as read, validate_write_path as write};
    test_home::isolated_home!();
    // Temporary directories are always allowed under a test, so stay outside.
    let base = Path::new(env!("CARGO_TARGET_TMPDIR"));
    let base = base.join(format!("linked-store-{}", std::process::id()));
    let (home, volume) = (base.join("home"), base.join("volume"));
    let real = volume.join("store");
    for dir in [&home, &real.join("indexed"), &volume.join("private")] {
        fs::create_dir_all(dir).unwrap();
    }
    fs::write(real.join("inside"), "x").unwrap();
    fs::write(volume.join("private/secret"), "x").unwrap();
    symlink(volume.join("private"), real.join("way-out")).unwrap();
    let store = home.join(".aicx");
    symlink(&real, &store).unwrap();
    for name in ["XDG_CACHE_HOME", "XDG_DATA_HOME"] {
        unsafe { std::env::remove_var(name) };
    }
    unsafe { std::env::set_var("HOME", &home) };

    for configured in [None, Some(&store)] {
        match configured {
            Some(store) => unsafe { std::env::set_var("AICX_HOME", store) },
            None => unsafe { std::env::remove_var("AICX_HOME") },
        }
        assert!(read(&store.join("inside")).is_ok(), "{configured:?}");
        assert!(write(&store.join("indexed/new")).is_ok(), "{configured:?}");
        for refused in [
            store.join("way-out/secret"),
            store.join("../../volume/private/secret"),
            volume.join("private/secret"),
            real.join("inside"),
        ] {
            assert!(read(&refused).is_err(), "read {}", refused.display());
            assert!(write(&refused).is_err(), "write {}", refused.display());
        }
        for refused in [store.join("way-out/new"), volume.join("new")] {
            assert!(write(&refused).is_err(), "create {}", refused.display());
        }
    }
    fs::remove_dir_all(base).unwrap();
}

/// A kill between the write and the rename of any file leaves its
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
        "source-coverage.v1.md.tmp",
        ".manifest.json.tmp.12.34.5",
        ".source-coverage.v1.json.tmp.12.34.5",
        "tantivy_lex/.tmpAb12Cd",
    ];
    for (n, name) in left.iter().enumerate() {
        let dir = copy_of_current(&store, &format!("g-2026-01-01T00-00-00Z-0000000{n}"));
        fs::remove_file(dir.join("manifest.json")).unwrap();
        fs::write(dir.join(name), "cut").unwrap();
    }
    let foreign = [
        ".tmpAb12Cd",
        ".manifest.json.tmp.12.34",
        ".manifest.json.tmp.12.34.5.6",
        ".manifest.json.tmp.12.34.x",
        ".notes.json.tmp.12.34.5",
        "manifest.json.tmp.old",
        "tantivy_lex/.tmpAb12Cd9",
    ];
    let mut expected = BTreeSet::new();
    for (n, name) in foreign.iter().enumerate() {
        let id = format!("g-2026-01-02T00-00-00Z-0000000{n}");
        fs::write(copy_of_current(&store, &id).join(name), "mine").unwrap();
        expected.insert(id);
    }
    session(&store, 2, "a second message");
    index(&store);
    expected.insert(current(&store));
    assert_eq!(generations(&store), expected);
}

/// One generation nobody can read must not stop the removal of others.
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
    assert_eq!(generations(&store), BTreeSet::from([current(&store)]));
}

/// CURRENT cannot be searched, an older index can. A run that fails after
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
    // Newer, but neither can stand in for CURRENT.
    let short = "g-2026-01-02T00-00-00Z-0000000b";
    let path = copy_of_current(&store, short).join("manifest.json");
    let mut manifest = Manifest::read_from_path(&path).unwrap();
    manifest.lexical_doc_count += 1;
    manifest.write_to_path(&path).unwrap();
    let cut = "g-2026-01-03T00-00-00Z-0000000c";
    fs::write(copy_of_current(&store, cut).join("manifest.json"), "{").unwrap();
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
    let left = generations(&store);
    assert!(left.contains(older), "nothing usable is left: {left:?}");
    assert!(left.contains(cut), "no healthy CURRENT yet: {left:?}");
}

/// Nothing moves, so nothing may be built again.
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
    assert!(skipped_records(&store).is_empty());

    append(&path, &format!("\n{}", message("one more message")));
    index(&store);
    assert!(text_of(2).contains("one more message"));
}

/// The same for a damaged line that more text follows.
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
    assert!(text_of(2).contains("the last message"));
    assert_eq!(skipped_records(&store), [json!({"malformed": 1})]);

    let mended = fs::read_to_string(&path).unwrap();
    let mended = mended.replace("{\"broken\n", &message("the mended line"));
    fs::write(&path, mended).unwrap();
    index(&store);
    assert!(text_of(2).contains("the mended line"));
    assert!(skipped_records(&store).is_empty());
}

/// The extract still has the text, the index loses it.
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
    fs::remove_file(&path).unwrap();
    session(&store, 3, "another message");
    index(&store);
    assert!(text_of(2).contains("an earlier message"));
    assert!(text_of(2).contains("a later message"));

    fs::write(&path, content(2, "a different message")).unwrap();
    index(&store);
    assert!(text_of(2).contains("a different message"));
    assert!(!text_of(2).contains("a later message"));
    fs::remove_file(&path).unwrap();
    index(&store);
    assert!(text_of(2).contains("a different message"));
}

/// The extract of a deleted session is a copy, not a way around the rules.
#[test]
fn a_rule_or_a_link_retires_the_text_of_a_deleted_session() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    let paths = [1, 2, 3].map(|n| session(&store, n, &format!("message number {n}")));
    index(&store);
    append(&paths[1], &message("a later message"));
    index(&store);
    let outside = home.join("outside.jsonl");
    fs::rename(&paths[2], &outside).unwrap();
    symlink(&outside, &paths[2]).unwrap();
    fs::remove_file(&paths[1]).unwrap();
    index(&store);
    let texts = [1, 2, 3].map(text_of);
    assert!(texts[1].contains("a later message"));
    assert_eq!(texts[2], "", "the link leaves every allowed root");

    let elsewhere = home.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    fs::write(
        &paths[0],
        content(1, "message number 1")
            .replace(env!("CARGO_MANIFEST_DIR"), elsewhere.to_str().unwrap()),
    )
    .unwrap();
    let rule = format!("{}\n", env!("CARGO_MANIFEST_DIR"));
    fs::write(store.join(".aicxignore"), rule).unwrap();
    let _ = build(&store, Arc::new(NoopReporter));
    assert_eq!(text_of(2), "", "a rule hides the saved text too");
}

/// Exit 0 without an index is only for sources that are still being written.
#[test]
fn a_first_run_waits_only_for_a_session_that_is_being_written() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    build(&store, Arc::new(NoopReporter)).expect_err("no session at all");
    let path = session(&store, 1, "the first message");
    append(&path, "{\"type\":\"event_msg\",\"payl");
    let report = index(&store);
    assert!(report.waiting.is_some());
    assert_eq!((report.sources_deferred, report.lexical_docs), (1, 0));
    assert!(!hybrid(&store).join("CURRENT").exists());
    let report = index(&store);
    assert_eq!((report.waiting, report.lexical_docs), (None, 1));
    assert!(text_of(1).contains("the first message"));

    fs::remove_dir_all(store.join("indexed")).unwrap();
    fs::write(&path, "").unwrap();
    let _ = build(&store, Arc::new(NoopReporter));
    build(&store, Arc::new(NoopReporter)).expect_err("the file stays empty");
}

/// One unfinished session is worth waiting for. Beside a source that has no
/// usable text the first run has to say so, not report success without an index.
#[test]
fn a_first_run_does_not_wait_when_another_source_has_no_text() {
    let home = test_home::isolated_home!();
    type AddSource = fn(&Path);
    let others: [(&str, AddSource); 4] = [
        ("empty", |store| {
            fs::write(session(store, 2, "never kept"), "").unwrap();
        }),
        ("silent", |store| {
            let path = session(store, 2, "never kept");
            let full = fs::read_to_string(&path).unwrap();
            let header = full.lines().next().unwrap();
            fs::write(path, format!("{header}\n")).unwrap();
        }),
        ("gone", |store| {
            fs::remove_file(session(store, 2, "never kept")).unwrap();
        }),
        // Rejected before it can get a catalog row of its own.
        ("rejected", |store| {
            let day = store.parent().unwrap().join(".codex/sessions/2026/10/01");
            fs::create_dir_all(&day).unwrap();
            let name = format!("rollout-2026-10-01T10-00-00-{}.jsonl", session_id(2));
            fs::write(day.join(name), [0xff; 64]).unwrap();
        }),
    ];
    for (what, add) in others {
        let store = store(&home.join(what));
        let path = session(&store, 1, "the first message");
        append(&path, "{\"type\":\"event_msg\",\"payl");
        add(&store);
        let error = build(&store, Arc::new(NoopReporter)).expect_err(what);
        let error = format!("{error:#}");
        assert!(error.contains("1 unfinished session"), "{what}: {error}");
        assert!(!hybrid(&store).join("CURRENT").exists(), "{what}");

        // The other source must not hold up the session once it is complete.
        fs::write(&path, content(1, "the finished message")).unwrap();
        index(&store);
        assert!(text_of(1).contains("the finished message"), "{what}");
    }
}

/// CURRENT opens, but no search can read it. A run that finds nothing new
/// reports success, so it must not delete the copy that still works.
#[test]
fn a_current_nobody_can_search_keeps_the_usable_copy() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let older = "g-2026-01-01T00-00-00Z-0000000a";
    let kept = copy_of_current(&store, older);
    let live = hybrid(&store).join("generations").join(current(&store));
    for entry in fs::read_dir(live.join("tantivy_lex")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|end| end == "pos") {
            let half = fs::read(&path).unwrap();
            fs::write(path, &half[..half.len() / 2]).unwrap();
        }
    }
    let search = |dir: &Path| {
        let dir = dir.to_owned();
        std::panic::catch_unwind(move || {
            let index = TantivyAdapter::open_existing(dir).ok()?;
            let query = LexicalQuery {
                text: "message".into(),
                limit: 5,
                filters: Default::default(),
            };
            Some(index.query(&query).ok()?.len())
        })
        .ok()
        .flatten()
        .unwrap_or(0)
    };
    assert_eq!((search(&live), search(&kept)), (0, 1));
    let _ = build(&store, Arc::new(NoopReporter));
    let now = hybrid(&store).join("generations").join(current(&store));
    assert!(
        kept.exists() || search(&now) > 0,
        "the only copy that search can read is gone"
    );
}

/// One source root is away, for example an unmounted volume. Its sessions
/// were not deleted, and their verified extracts are still here.
#[test]
fn a_source_root_that_is_away_keeps_its_text() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let old = session(&store, 2, "a message on the volume");
    let root = home.join(".codex/sessions");
    fs::create_dir_all(&root).unwrap();
    let path = root.join(old.file_name().unwrap());
    fs::rename(&old, &path).unwrap();
    let catalog = store.join("catalog/sessions.jsonl");
    let rows = fs::read_to_string(&catalog).unwrap();
    let rows = rows.replace(old.to_str().unwrap(), path.to_str().unwrap());
    fs::write(&catalog, rows).unwrap();
    index(&store);
    assert!(text_of(2).contains("a message on the volume"));
    fs::rename(&root, home.join("away")).unwrap();
    session(&store, 3, "another message");
    for _ in 0..2 {
        let report = index(&store);
        assert!(text_of(2).contains("a message on the volume"));
        // Nothing was left out, so there is nothing to warn about.
        assert_eq!(report.notice, None);
        assert!(!store.join("state/onboarding-index-pending").exists());
    }
}

/// One session on a root that is away cannot be checked against its saved
/// text. That must not stop every other session from being indexed.
#[test]
fn one_unverifiable_session_on_a_missing_root_does_not_stop_the_build() {
    let home = test_home::isolated_home!().canonicalize().unwrap();
    for what in ["damaged text", "moved project"] {
        let home = home.join(what.replace(' ', "-"));
        let store = store(&home);
        session(&store, 1, "a stable message");
        let root = home.join(".codex/sessions");
        session_under(&store, &root, 2, "a message nobody can verify");
        session_under(&store, &root, 3, "a verified message on the volume");
        index(&store);
        let saved = store.join(ledger(&store, 2)["extract_relpath"].as_str().unwrap());
        if what == "damaged text" {
            append(&saved, "damaged");
        } else {
            let catalog = store.join("catalog/sessions.jsonl");
            let rows: Vec<String> = fs::read_to_string(&catalog)
                .unwrap()
                .lines()
                .map(|line| {
                    let mut row: Value = serde_json::from_str(line).unwrap();
                    if row["session_id"] == session_id(2) {
                        row["cwd"] = home.join("elsewhere").to_str().unwrap().into();
                    }
                    format!("{row}\n")
                })
                .collect();
            fs::write(&catalog, rows.concat()).unwrap();
        }
        fs::rename(&root, home.join("away")).unwrap();
        session(&store, 4, "a new message");

        let report = index(&store);
        assert!(text_of(1).contains("a stable message"), "{what}");
        assert!(
            text_of(3).contains("a verified message on the volume"),
            "{what}"
        );
        assert!(text_of(4).contains("a new message"), "{what}");
        assert_eq!(text_of(2), "", "{what}: unverified text is not published");
        assert!(saved.is_file(), "{what}: it can be the only copy left");
        let notice = report.notice.expect("say that something is missing");
        assert!(
            notice.contains(root.to_str().unwrap()),
            "{what}: name the missing directory: {notice}"
        );
        assert_eq!(
            receipt(&store)["omitted"][format!("codex:{}", session_id(2))],
            "source_root_unavailable",
            "{what}"
        );

        // The next run, still without the root, must work too.
        session(&store, 5, "one more message");
        index(&store);
        assert!(text_of(5).contains("one more message"), "{what}");
        assert!(saved.is_file(), "{what}");

        fs::rename(home.join("away"), &root).unwrap();
        index(&store);
        assert!(text_of(2).contains("a message nobody can verify"), "{what}");
    }
}

/// CURRENT names a generation without a manifest. The text can be built
/// again from the sources, so one ordinary run must repair it.
#[test]
fn a_current_without_a_manifest_is_built_again() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    let live = hybrid(&store).join("generations").join(current(&store));
    fs::remove_file(live.join("manifest.json")).unwrap();
    build(&store, Arc::new(NoopReporter)).expect("the sources are all here");
    assert!(text_of(1).contains("the first message"));
}

/// Nothing here is being written, there is just nothing to index.
#[test]
fn a_first_run_with_only_an_empty_file_fails() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    let path = session(&store, 1, "the first message");
    fs::write(path, "").unwrap();
    build(&store, Arc::new(NoopReporter)).expect_err("no session to wait for");
}

/// A session that lives in `root`, with the catalog pointing there.
fn session_under(store: &Path, root: &Path, n: u32, text: &str) {
    let old = session(store, n, text);
    fs::create_dir_all(root).unwrap();
    let path = root.join(old.file_name().unwrap());
    fs::rename(&old, &path).unwrap();
    let catalog = store.join("catalog/sessions.jsonl");
    let rows = fs::read_to_string(&catalog).unwrap();
    let rows = rows.replace(old.to_str().unwrap(), path.to_str().unwrap());
    fs::write(&catalog, rows).unwrap();
}

/// An index written before the update has no record of linked roots. Its
/// first run may come while the volume is away.
#[test]
fn an_index_from_before_the_update_keeps_a_linked_root_that_is_away() {
    let home = test_home::isolated_home!().canonicalize().unwrap();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let volume = home.join("volume");
    session_under(&store, &volume, 2, "a message on the volume");
    fs::create_dir_all(home.join(".codex")).unwrap();
    symlink(&volume, home.join(".codex/sessions")).unwrap();
    index(&store);
    assert!(text_of(2).contains("a message on the volume"));
    let live = hybrid(&store).join("generations").join(current(&store));
    let mut known = receipt(&store);
    known.as_object_mut().unwrap().remove("provider_links");
    fs::write(live.join("source-coverage.v1.json"), known.to_string()).unwrap();
    fs::rename(&volume, home.join("away")).unwrap();
    index(&store);
    assert!(text_of(2).contains("a message on the volume"));
}

/// The same when one link leads to the next, as with a link to a link that
/// names the volume.
#[test]
fn an_index_from_before_the_update_keeps_a_root_behind_two_links() {
    let home = test_home::isolated_home!().canonicalize().unwrap();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let volume = home.join("volume");
    session_under(&store, &volume, 2, "a message on the volume");
    fs::create_dir_all(home.join(".codex")).unwrap();
    symlink(&volume, home.join("sessions")).unwrap();
    symlink(home.join("sessions"), home.join(".codex/sessions")).unwrap();
    index(&store);
    assert!(text_of(2).contains("a message on the volume"));
    let live = hybrid(&store).join("generations").join(current(&store));
    let mut known = receipt(&store);
    known.as_object_mut().unwrap().remove("provider_links");
    fs::write(live.join("source-coverage.v1.json"), known.to_string()).unwrap();
    fs::rename(&volume, home.join("away")).unwrap();
    index(&store);
    assert!(text_of(2).contains("a message on the volume"));
}

#[test]
fn a_file_in_place_of_a_source_root_keeps_its_text() {
    let home = test_home::isolated_home!().canonicalize().unwrap();
    let store = store(&home);
    session(&store, 1, "a stable message");
    let root = home.join(".codex/sessions");
    session_under(&store, &root, 2, "a message in the root");
    index(&store);
    fs::rename(&root, home.join("away")).unwrap();
    fs::write(&root, "not a directory").unwrap();
    index(&store);
    assert!(text_of(2).contains("a message in the root"));
}

/// A second generation must not stop the repair that works without one.
#[test]
fn a_new_session_replaces_a_damaged_current_beside_an_older_copy() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    copy_of_current(&store, "g-2026-01-01T00-00-00Z-0000000a");
    let live = hybrid(&store).join("generations").join(current(&store));
    for entry in fs::read_dir(live.join("tantivy_lex")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_some_and(|end| end == "pos") {
            let half = fs::read(&path).unwrap();
            fs::write(path, &half[..half.len() / 2]).unwrap();
        }
    }
    session(&store, 2, "a later message");
    build(&store, Arc::new(NoopReporter)).expect("every source is readable");
    assert!(text_of(2).contains("a later message"));
}

/// Search prints `aicx index --full-rescan` for this state.
#[test]
fn the_printed_command_repairs_a_pointer_full_of_zeros() {
    let home = test_home::isolated_home!();
    let store = store(&home);
    session(&store, 1, "the first message");
    index(&store);
    fs::write(hybrid(&store).join("CURRENT"), [0; 32]).unwrap();
    let quiet = Arc::new(NoopReporter);
    aicx::source_index::build_with_mode(&store, &[], false, true, SourceIndexMode::Lexical, quiet)
        .expect("the printed command must repair it");
    assert!(text_of(1).contains("the first message"));
}

#[path = "../src/test_home.rs"]
mod test_home;
