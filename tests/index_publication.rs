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
use aicx_retrieve::{DenseChunkRef, EmbedderFingerprint, Manifest, TantivyAdapter};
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
        for n in 0..60 {
            let source = format!("publication {n}");
            aicx::vector_index::publish_source_lexical_generation(&chunks, &source).unwrap();
        }
        done.store(true, Ordering::SeqCst);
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
        for n in 1..150 {
            drop(retired.remove(0));
            publish(&dirs[n % dirs.len()]);
            retired.push(retire(&dirs[(n - 1) % dirs.len()]));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        done.store(true, Ordering::SeqCst);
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

#[path = "../src/test_home.rs"]
mod test_home;
