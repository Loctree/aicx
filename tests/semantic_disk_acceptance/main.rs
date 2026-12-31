//! Acceptance tests for reusing vectors and bounding disk use in
//! `aicx index --semantic`. Each test drives the real command in its own home
//! with invented sessions and a local embedder.
#![cfg(all(unix, feature = "app", feature = "cloud-embedder"))]

mod lab;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::os::unix::process::ExitStatusExt;
use std::path::PathBuf;
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::sync::atomic::AtomicBool;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME as PAYLOAD;
use lab::*;
use serde_json::Value;

const DIM: usize = 16;
const QUERIES: [&str; 4] = [
    "saffron harbour decision",
    "Decision 7 in session 1",
    "granite orchard willow",
    "thunder",
];

fn new_lab() -> Lab {
    Lab::new(env!("CARGO_BIN_EXE_aicx"), DIM)
}

fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn hashes(texts: &[String]) -> BTreeSet<String> {
    texts.iter().map(|text| hash(text)).collect()
}

type Published = BTreeMap<String, PublishedRow>;

fn all_hashes(rows: &Published) -> BTreeSet<String> {
    rows.values().map(|row| row.text_hash.clone()).collect()
}

/// Everything a reader can get from an index, without its location.
#[derive(Debug, PartialEq)]
struct Answers {
    rows: Published,
    searches: Vec<Value>,
}

#[track_caller]
fn answers(lab: &Lab) -> Answers {
    let home = lab.home.to_str().unwrap();
    let searches = QUERIES
        .iter()
        .map(|query| {
            let items = Value::from(lab.search(query)).to_string();
            assert!(items.len() > 2, "no result for {query}");
            serde_json::from_str(&items.replace(home, "HOME")).unwrap()
        })
        .collect();
    Answers {
        rows: lab.published(),
        searches,
    }
}

/// The same corpus indexed once, without reuse or interruption.
fn from_scratch(fill: impl Fn(&mut Lab)) -> Answers {
    let mut lab = new_lab();
    fill(&mut lab);
    lab.semantic().succeeded();
    answers(&lab)
}

/// Run a semantic build and SIGKILL it when `ready` says so.
#[track_caller]
fn kill_when(lab: &Lab, what: &str, ready: impl FnMut() -> bool) {
    let mut child = lab
        .command(&["index", "--semantic", "--json"])
        // A killed program leaves a broken coverage profile behind.
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_until(what, ready);
    child.kill().unwrap();
    let status = child.wait().unwrap();
    assert_eq!(status.signal(), Some(libc::SIGKILL), "{what}: {status}");
    lab.embedder.answer_everything();
}

/// Hold the publication lock from the first embedding request onwards. The
/// build can then write its whole candidate, but cannot switch CURRENT.
fn block_pointer_switch(lab: &Lab) -> Arc<Mutex<Option<aicx::locks::LockHandle>>> {
    let held = Arc::new(Mutex::new(None));
    let (slot, path) = (held.clone(), lab.home.join("locks/lance.lock"));
    lab.embedder.on_call(move |_, _| {
        let mut slot = slot.lock().unwrap();
        if slot.is_none() {
            *slot = Some(aicx::locks::acquire_exclusive(&path).unwrap());
        }
        Reply::Vectors
    });
    held
}

fn replace_once(bytes: &mut [u8], from: &str, to: &str) {
    assert_eq!(from.len(), to.len());
    let found: Vec<_> = bytes
        .windows(from.len())
        .enumerate()
        .filter_map(|(at, window)| (window == from.as_bytes()).then_some(at))
        .collect();
    assert_eq!(found.len(), 1, "expected one `{from}`");
    bytes[found[0]..found[0] + to.len()].copy_from_slice(to.as_bytes());
}

/// Edit the published payload and seal it again. The checksum is then valid,
/// so only the identity checks can notice the difference.
fn edit_current(lab: &Lab, edit: impl FnOnce(&mut Vec<u8>, &mut aicx_retrieve::Manifest)) {
    let dir = lab.generation();
    let mut manifest = lab.manifest();
    let mut payload = fs::read(dir.join(PAYLOAD)).unwrap();
    edit(&mut payload, &mut manifest);
    fs::write(dir.join(PAYLOAD), payload).unwrap();
    manifest.seal_dense_payload(&dir).unwrap();
    manifest.write_to_path(&dir.join("manifest.json")).unwrap();
}

fn checkpoint_key(id: &str, text_hash: &str) -> String {
    let mut key = blake3::Hasher::new();
    key.update(&(id.len() as u64).to_le_bytes());
    key.update(id.as_bytes());
    key.update(text_hash.as_bytes());
    key.finalize().to_hex().to_string()
}

// Promise 1: what may be reused from CURRENT.

#[test]
fn each_generation_identity_field_alone_prevents_reuse() {
    type Change = fn(&mut Lab);
    let changes: [(&str, Change); 5] = [
        ("model", |lab| lab.configure("other-model", "v1", DIM, 2)),
        ("endpoint", |lab| lab.configure("test-model", "v2", DIM, 2)),
        ("dimension", |lab| {
            lab.configure("test-model", "v1", DIM * 2, 2)
        }),
        ("input contract", |lab| {
            edit_current(lab, |_, manifest| {
                manifest.semantic_input_contract = Some("signal-passages-v1:other".into())
            })
        }),
        ("distance", |lab| {
            edit_current(lab, |payload, manifest| {
                payload[20] = 2;
                manifest.embedder_distance = "euclidean".into();
            })
        }),
    ];
    for (field, change) in changes {
        let mut lab = new_lab();
        lab.corpus(1, 30);
        lab.semantic().succeeded();
        let all = all_hashes(&lab.published());
        assert_eq!(all.len(), 30, "one passage for each message");

        let same = lab.semantic_rescan().succeeded();
        assert_eq!(same.count("dense_reused"), 30, "{field}: baseline");
        assert!(same.asked.is_empty(), "{field}: baseline must reuse all");

        change(&mut lab);
        let (current, before) = (lab.current(), lab.published());
        lab.embedder.take_connections();
        lab.semantic_rescan().refused();
        lab.semantic().refused();
        assert_eq!(lab.embedder.take_connections(), 0, "{field}: not agreed");
        assert_eq!(lab.current(), current, "{field}");
        assert_eq!(lab.published(), before, "{field}");

        let run = lab.re_embed().succeeded();
        assert_eq!(run.count("dense_reused"), 0, "{field}");
        assert_eq!(hashes(&run.asked), all, "{field}");
        assert_eq!(all_hashes(&lab.published()), all, "{field}");
    }
}

#[test]
fn a_changed_row_identity_or_text_costs_exactly_that_row() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let before = lab.published();

    let target = message(1, 20);
    let (id, row) = before
        .iter()
        .find(|(id, _)| id.contains(&session_id(1)))
        .map(|(id, row)| (id.clone(), row.clone()))
        .unwrap();
    edit_current(&lab, |payload, _| {
        let renamed = format!("{}7", &id[..id.len() - 1]);
        replace_once(payload, &id, &renamed);
    });
    let run = lab.semantic_rescan().succeeded();
    assert_eq!(hashes(&run.asked), [row.text_hash].into(), "passage id");
    assert_eq!(lab.published(), before);

    // The stored id and vector still look right. Only the text differs.
    edit_current(&lab, |payload, _| {
        replace_once(
            payload,
            &target,
            &target.replacen("Decision", "Precision", 1)[1..],
        );
    });
    let run = lab.semantic_rescan().succeeded();
    assert_eq!(run.asked.len(), 1, "passage content: {:?}", run.asked);
    assert!(run.asked[0].contains(&target), "{:?}", run.asked);
    assert_eq!(run.count("dense_reused"), 59);
    assert_eq!(lab.published(), before);
}

#[test]
fn an_edited_message_costs_exactly_that_passage() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let mut messages: Vec<_> = (0..30).map(|n| message(1, n)).collect();
    messages[12] = "A different decision about the harbour and the lantern.".into();
    lab.session(1, &messages);
    let run = lab.semantic().succeeded();
    assert_eq!(run.asked.len(), 1, "{:?}", run.asked);
    assert!(run.asked[0].contains(&messages[12]));
    lab.published();
}

#[test]
fn current_is_locked_against_cleanup_while_its_vectors_are_read() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.semantic().succeeded();
    lab.session(2, &["One more short session about a compass.".into()]);
    let source = lab.generation();
    let refused = Arc::new(Mutex::new(None));
    let (slot, dir) = (refused.clone(), source.clone());
    // Cleanup needs this exclusive lock before it may remove a generation.
    lab.embedder.on_call(move |_, _| {
        let held = fs::File::open(&dir).unwrap().try_lock().is_err();
        *slot.lock().unwrap() = Some(held);
        Reply::Vectors
    });
    let run = lab.semantic().succeeded();
    assert_eq!((run.count("dense_reused"), run.asked.len()), (30, 1));
    assert_eq!(*refused.lock().unwrap(), Some(true));
    assert!(
        !source.exists(),
        "the replaced generation is released later"
    );
}

#[test]
fn search_after_reuse_equals_search_after_a_build_from_scratch() {
    let mut lab = new_lab();
    lab.corpus(3, 30);
    lab.semantic().succeeded();
    lab.session(4, &[message(4, 0), message(4, 1)]);
    lab.forget_session(2);
    let run = lab.semantic().succeeded();
    assert_eq!(run.count("dense_reused"), 60);
    let reused = answers(&lab);
    let scratch = from_scratch(|lab| {
        lab.session(1, &(0..30).map(|n| message(1, n)).collect::<Vec<_>>());
        lab.session(3, &(0..30).map(|n| message(3, n)).collect::<Vec<_>>());
        lab.session(4, &[message(4, 0), message(4, 1)]);
    });
    assert_eq!(reused, scratch);
}

// Promise 2: damaged checkpoint rows.

#[test]
fn a_damaged_checkpoint_row_is_a_miss_and_the_others_are_kept() {
    let mut lab = new_lab();
    lab.configure("test-model", "v1", DIM, 1);
    lab.corpus(1, 30);
    lab.semantic().succeeded();
    let control = answers(&lab);
    let text_of: BTreeMap<_, _> = control
        .rows
        .iter()
        .map(|(id, row)| (checkpoint_key(id, &row.text_hash), &row.text_hash))
        .collect();
    fs::remove_dir_all(lab.home.join("indexed")).unwrap();

    lab.embedder.on_call(|call, _| match call {
        12 => Reply::Fail,
        _ => Reply::Vectors,
    });
    lab.semantic().refused();
    lab.embedder.answer_everything();
    let rows = lab.checkpoint_rows();
    assert_eq!(rows.len(), 12);
    let size = 64 + 4 * DIM;
    let segment = &rows[0].segment;
    assert!(rows.iter().all(|row| row.segment == *segment));
    let mut bytes = fs::read(segment).unwrap();
    assert_eq!(bytes.len(), 12 * size);

    bytes[rows[0].offset] ^= 0x01;
    bytes[rows[1].offset + 32] ^= 0x01;
    bytes[rows[2].offset + 32 + 2 * DIM] ^= 0x01;
    bytes[rows[3].offset + size - 1] ^= 0x01;
    bytes[rows[4].offset..rows[4].offset + size].fill(0);
    // A shifted row inside the segment and a valid row at the wrong offset.
    bytes.copy_within(rows[5].offset + 1..rows[5].offset + size, rows[5].offset);
    bytes.copy_within(rows[10].offset..rows[10].offset + size, rows[6].offset);
    bytes.truncate(rows[11].offset + size - 1);
    fs::write(segment, bytes).unwrap();

    let intact: BTreeSet<_> = rows[7..11]
        .iter()
        .map(|r| text_of[&r.key].clone())
        .collect();
    let expected: BTreeSet<_> = &all_hashes(&control.rows) - &intact;
    let run = lab.semantic().succeeded();
    assert_eq!(hashes(&run.asked), expected);
    assert_eq!(answers(&lab), control);
    assert!(lab.checkpoint_rows().is_empty());
}

#[test]
fn checkpoint_rows_of_another_model_are_never_trusted() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.semantic().succeeded();
    let mut manifest = lab.manifest();
    fs::remove_dir_all(lab.home.join("indexed")).unwrap();
    lab.embedder.on_call(|call, _| match call {
        5 => Reply::Fail,
        _ => Reply::Vectors,
    });
    lab.semantic().refused();
    lab.embedder.answer_everything();
    assert_eq!(lab.checkpoint_rows().len(), 10);

    let ours = lab.legacy_path(&manifest).with_extension("bin-v2");
    manifest.embedder_model = "other-model".into();
    let theirs = lab.legacy_path(&manifest).with_extension("bin-v2");
    fs::rename(ours, theirs).unwrap();
    lab.configure("other-model", "v1", DIM, 2);
    let run = lab.semantic().succeeded();
    assert_eq!((run.count("dense_reused"), run.asked.len()), (0, 30));
}

// Killed processes.

#[test]
fn killed_between_batches_resumes_with_only_the_unfinished_passages() {
    let fill = |lab: &mut Lab| lab.corpus(1, 30);
    let control = from_scratch(fill);
    let mut lab = new_lab();
    fill(&mut lab);
    let finished = Arc::new(Mutex::new(Vec::new()));
    let (log, arrived) = (finished.clone(), Arc::new(AtomicI32::new(0)));
    let signal = arrived.clone();
    lab.embedder.on_call(move |call, texts| {
        if call < 4 {
            log.lock().unwrap().extend(texts.iter().cloned());
            return Reply::Vectors;
        }
        signal.store(1, Ordering::SeqCst);
        // The client is killed while it waits for this batch.
        std::thread::sleep(Duration::from_millis(500));
        Reply::HangUp
    });
    kill_when(&lab, "the fifth batch", || {
        arrived.load(Ordering::SeqCst) == 1
    });
    assert_eq!(lab.checkpoint_rows().len(), 8);
    assert_eq!(lab.current(), None);

    let run = lab.semantic().succeeded();
    let finished = hashes(&finished.lock().unwrap());
    assert_eq!(finished.len(), 8);
    assert_eq!(hashes(&run.asked), &all_hashes(&control.rows) - &finished);
    assert_eq!(answers(&lab), control);
    assert!(lab.checkpoint_rows().is_empty());
}

/// Kill builds as each part of their candidate appears, then finish them.
fn kill_during_publication(replacing: bool) {
    let fill = |lab: &mut Lab| {
        lab.corpus(1, 30);
        lab.session(2, &[message(2, 0)]);
    };
    let control = from_scratch(fill);
    let payload_tmp = format!("{PAYLOAD}.tmp");
    let interrupted = |stage: &str| {
        let mut lab = new_lab();
        lab.corpus(1, 30);
        let before = replacing.then(|| {
            lab.semantic().succeeded();
            (lab.current().unwrap(), answers(&lab))
        });
        fill(&mut lab);
        let known = lab.generations();
        let held = block_pointer_switch(&lab);
        kill_when(&lab, stage, || {
            lab.generations()
                .iter()
                .any(|dir| !known.contains(dir) && dir.join(stage).exists())
        });
        drop(held.lock().unwrap().take());
        match &before {
            Some((name, served)) => {
                assert_eq!(lab.current().as_ref(), Some(name), "{stage}");
                assert_eq!(&answers(&lab), served, "{stage}: CURRENT is damaged");
            }
            None => assert_eq!(lab.current(), None, "{stage}"),
        }

        let run = lab.semantic().succeeded();
        assert!(run.asked.is_empty(), "{stage}: {:?}", run.asked);
        assert_eq!(answers(&lab), control, "{stage}");
        assert_eq!(lab.generations(), [lab.generation()], "{stage}");
        assert!(lab.checkpoint_rows().is_empty(), "{stage}");
    };
    std::thread::scope(|scope| {
        for stage in [
            &payload_tmp,
            PAYLOAD,
            "tantivy_lex.building",
            "manifest.json",
        ] {
            let interrupted = &interrupted;
            scope.spawn(move || interrupted(stage));
        }
    });
}

#[test]
fn killed_during_the_first_publication_asks_for_nothing_again() {
    kill_during_publication(false);
}

#[test]
fn killed_during_a_replacement_keeps_current_and_asks_for_nothing_again() {
    kill_during_publication(true);
}

/// With no vectors in CURRENT, a complete candidate looks like a recovery
/// copy. Keeping it costs the disk space of a second whole index.
#[test]
fn a_candidate_killed_before_the_switch_does_not_occupy_the_next_build() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    let held = block_pointer_switch(&lab);
    kill_when(&lab, "a complete candidate", || {
        lab.generations()
            .iter()
            .any(|dir| dir.join("manifest.json").exists())
    });
    drop(held.lock().unwrap().take());
    let abandoned = lab.generations();
    assert_eq!((abandoned.len(), lab.current()), (1, None));

    // One new passage lets the test look at the disk during the next build.
    lab.session(2, &[message(2, 0)]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let (slot, dir) = (seen.clone(), lab.hybrid().join("generations"));
    lab.embedder.on_call(move |_, _| {
        *slot.lock().unwrap() = entries(&dir);
        Reply::Vectors
    });
    let run = lab.semantic().succeeded();
    assert_eq!(
        run.asked.len(),
        1,
        "finished passages stay in the checkpoint"
    );
    assert_eq!(
        *seen.lock().unwrap(),
        Vec::<PathBuf>::new(),
        "the unpublished candidate is still on disk while its replacement is built"
    );
}

#[test]
fn killed_after_the_pointer_switch_finishes_the_cleanup() {
    let fill = |lab: &mut Lab| lab.corpus(2, 40);
    let control = from_scratch(fill);
    for attempt in 0.. {
        let mut lab = new_lab();
        fill(&mut lab);
        kill_when(&lab, "the pointer switch", || lab.current().is_some());
        if lab.checkpoint_rows().is_empty() {
            assert!(attempt < 10, "never killed before the cleanup finished");
            continue;
        }
        let published = lab.current();
        let run = lab.semantic().succeeded();
        assert!(run.asked.is_empty(), "{:?}", run.asked);
        assert_eq!(answers(&lab), control);
        assert!(lab.checkpoint_rows().is_empty(), "rows CURRENT already has");
        if run.report["unchanged"] == true {
            assert_eq!(lab.current(), published);
        }
        return;
    }
}

// Promise 3 and 6: the old checkpoint format.

#[test]
fn a_legacy_file_survives_until_a_publication_and_its_rows_survive_that_too() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let control = answers(&lab);
    let manifest = lab.manifest();
    let rows: Vec<_> = control
        .rows
        .iter()
        .map(|(id, row)| (id, &row.text_hash))
        .collect();
    // Six passages are not usable: four absent, one corrupt, one unfinished.
    let (missing, covered) = rows.split_at(6);
    let gone = ("codex:gone:passage:0".to_owned(), hash("a deleted passage"));
    let legacy = lab.only_legacy(
        &manifest,
        covered.iter().copied().chain([(&gone.0, &gone.1)]),
    );
    let mut file = fs::OpenOptions::new().append(true).open(&legacy).unwrap();
    let mut corrupt = legacy_line(missing[0].0, missing[0].1, DIM);
    let digit = corrupt.iter().position(u8::is_ascii_digit).unwrap();
    let at = digit + corrupt[digit..].iter().position(|b| *b == b'[').unwrap() + 4;
    corrupt[at] = if corrupt[at] == b'1' { b'2' } else { b'1' };
    file.write_all(&corrupt).unwrap();
    let unfinished = legacy_line(missing[1].0, missing[1].1, DIM);
    file.write_all(&unfinished[..unfinished.len() - 1]).unwrap();
    drop(file);
    let original = fs::read(&legacy).unwrap();
    let untouched = |when: &str| {
        assert!(fs::read(&legacy).unwrap() == original, "{when} changed it");
    };

    let lexical = lab.run(&["index", "--json"]).succeeded();
    assert_eq!(lexical.count("dense_docs"), 0);
    assert!(lexical.asked.is_empty());
    untouched("a lexical-only run");

    lab.embedder.on_call(|call, _| match call {
        1 => Reply::Fail,
        _ => Reply::Vectors,
    });
    let failed = lab.semantic().refused();
    untouched("a failed run");
    assert_eq!(lab.checkpoint_rows().len(), 2);
    let first: Vec<_> = failed.asked;

    let finished = lab.checkpoint_rows();
    lab.run(&["index", "--full-rescan", "--json"]).succeeded();
    untouched("a second lexical-only run");
    assert_eq!(lab.checkpoint_rows(), finished, "lexical-only run");

    // A session grows while it is indexed, so this admission is partial.
    let growing = lab.session_path(2);
    lab.embedder.on_call(move |call, _| {
        if call == 0 {
            let row = serde_json::json!({"timestamp":"2026-10-01T12:00:00Z","type":"event_msg",
                "payload":{"type":"user_message","message":"A late remark about marble."}});
            let mut file = fs::OpenOptions::new().append(true).open(&growing).unwrap();
            writeln!(file, "{row}").unwrap();
        }
        Reply::Vectors
    });
    let partial = lab.semantic().succeeded();
    lab.embedder.answer_everything();
    assert_eq!(partial.count("sources_deferred"), 1);
    // Something is always waiting on a busy machine, so a partial admission
    // must give the space back. The row it could not publish moves, bit by bit.
    assert!(!legacy.exists(), "a waiting session keeps the old file");
    let kept = checkpoint_key(&gone.0, &gone.1);
    let rows = lab.checkpoint_rows();
    assert_eq!(rows.iter().filter(|row| row.key == kept).count(), 1);
    let expected: BTreeSet<_> = missing.iter().map(|(_, hash)| (*hash).clone()).collect();
    assert_eq!(partial.asked.len(), 4);
    assert!(hashes(&partial.asked).is_subset(&expected));
    assert_eq!(&hashes(&partial.asked) | &hashes(&first), expected);
    assert_eq!(lab.published(), control.rows);

    let full = lab.semantic().succeeded();
    assert_eq!(full.count("sources_deferred"), 0);
    assert!(!legacy.exists());
    assert!(lab.checkpoint_rows().iter().all(|row| row.key != kept));
    lab.published();
}

/// One session whose source file is gone counts as omitted in every run. That
/// must not keep the old file once each passage that still exists is published.
#[test]
fn one_missing_source_does_not_keep_the_legacy_file_for_ever() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let known = lab.published();
    let manifest = lab.manifest();
    lab.session(3, &[message(3, 0)]);
    lab.run(&["index", "--json"]).succeeded();
    let with_missing = lab.published();
    let (missing_id, missing) = with_missing
        .iter()
        .find(|(id, _)| !known.contains_key(*id))
        .unwrap();
    fs::remove_file(lab.session_path(3)).unwrap();

    let gone = ("codex:gone:passage:0".to_owned(), hash("a deleted passage"));
    let rows = known.iter().map(|(id, row)| (id, &row.text_hash));
    let legacy = lab.only_legacy(
        &manifest,
        rows.chain([(&gone.0, &gone.1), (missing_id, &missing.text_hash)]),
    );
    for _ in 0..3 {
        let run = lab.semantic().succeeded();
        assert!(run.asked.is_empty(), "{:?}", run.asked);
        assert_eq!(all_hashes(&lab.published()), all_hashes(&known));
    }
    assert!(
        !legacy.exists(),
        "every existing passage is published, but the old file is still there"
    );

    lab.session(3, &[message(3, 0)]);
    let restored = lab.semantic().succeeded();
    assert!(
        restored.asked.is_empty(),
        "the unreadable source's vector must survive migration"
    );
    assert_eq!(lab.published(), with_missing);
}

#[test]
fn a_legacy_header_that_differs_in_one_field_is_not_used() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.semantic().succeeded();
    let control = lab.published();
    let manifest = lab.manifest();
    for field in [
        "input_contract",
        "embedder_model",
        "embedder_url_hash",
        "dimension",
        "distance",
    ] {
        let rows = control.iter().map(|(id, row)| (id, &row.text_hash));
        let legacy = lab.only_legacy(&manifest, rows);
        let text = fs::read_to_string(&legacy).unwrap();
        let (header, rows) = text.split_once('\n').unwrap();
        let mut header: Value = serde_json::from_str(header).unwrap();
        header[field] = match field {
            "dimension" => Value::from(DIM + 1),
            _ => Value::from("other"),
        };
        let changed = format!("{header}\n{rows}");
        fs::write(&legacy, &changed).unwrap();
        let run = lab.semantic();
        // Refusing is fine, and so is a complete new embedding.
        assert_eq!(run.ok, run.asked.len() == 30, "{field}: {}", run.stderr);
        assert_eq!(fs::read_to_string(&legacy).unwrap(), changed, "{field}");
    }
}

#[test]
fn hidden_files_in_generations_are_ignored_silently() {
    let mut lab = new_lab();
    lab.corpus(1, 2);
    lab.semantic().succeeded();
    let dir = lab.hybrid().join("generations");
    let hidden = dir.join(".DS_Store");
    let foreign = dir.join("operator-notes");
    fs::write(&hidden, "Finder metadata").unwrap();
    fs::write(&foreign, "operator-owned").unwrap();
    let run = lab.semantic().succeeded();
    assert!(!run.stderr.contains(".DS_Store"));
    assert!(run.stderr.contains("operator-notes"));
    assert!(hidden.is_file() && foreign.is_file());
}

// Promise 4: a build that cannot fit.

#[test]
fn a_build_that_cannot_fit_is_refused_before_embedding() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.semantic().succeeded();
    let served = answers(&lab);
    let current = lab.current();

    lab.configure("huge-model", "v1", 1 << 40, 2);
    let run = lab.re_embed().refused();
    let (needed, available) = run.refusal();
    assert!(needed > available, "{}", run.stderr);
    assert!(needed >= 30 * 4 * (1 << 40), "{}", run.stderr);
    assert!(run.stderr.contains("on the volume containing"));
    assert!(run.asked.is_empty(), "nothing may be embedded");
    assert_eq!(lab.current(), current);
    assert_eq!(lab.generations(), [lab.generation()]);
    assert!(lab.checkpoint_rows().is_empty());

    lab.configure("test-model", "v1", DIM, 2);
    assert_eq!(answers(&lab), served);
}

#[cfg(target_os = "macos")]
mod scarce_space {
    use super::*;

    const REAL_DIM: usize = 4096;

    fn lab_on(volume: &Volume, dim: usize) -> Lab {
        Lab::inside(&volume.mount, env!("CARGO_BIN_EXE_aicx"), dim)
    }

    /// One preflight reports both the generation and any new checkpoint rows.
    #[track_caller]
    fn planned(volume: &Volume, lab: &Lab) -> u64 {
        volume.set_free(RESERVE + 4 * MIB);
        let run = lab.semantic().refused();
        assert!(run.asked.is_empty(), "refused after embedding started");
        let (needed, available) = run.refusal();
        assert!(run.stderr.contains("generation "));
        assert!(run.stderr.contains("checkpoint "));
        assert!(run.stderr.contains(&format!("{RESERVE}-byte reserve")));
        assert!(
            run.stderr
                .contains(&format!("free at least {} bytes", needed - available))
        );
        needed
    }

    /// The case this change exists for: no vectors in CURRENT, a large old
    /// checkpoint, and no room for the second copy that 0.17.7 wrote.
    #[test]
    fn a_large_legacy_checkpoint_is_rescued_within_the_plan() {
        let volume = Volume::new(1500);
        let mut lab = lab_on(&volume, REAL_DIM);
        lab.corpus(10, 80);
        // Learn the passage identities with short vectors.
        lab.configure("test-model", "v1", DIM, 64);
        lab.semantic().succeeded();
        let known = lab.published();
        let mut manifest = lab.manifest();
        manifest.embedder_dim = REAL_DIM;
        lab.configure("test-model", "v1", REAL_DIM, 8);
        let split = known.len() * 9 / 10;
        let covered = known.iter().take(split).map(|(id, r)| (id, &r.text_hash));
        let legacy = lab.only_legacy(&manifest, covered);
        let legacy_bytes = fs::metadata(&legacy).unwrap().len();
        let missing: BTreeSet<_> = known
            .values()
            .skip(split)
            .map(|r| r.text_hash.clone())
            .collect();

        let plan = planned(&volume, &lab);
        let payload = (known.len() * REAL_DIM * 4) as u64;
        assert!(
            plan - RESERVE < legacy_bytes + payload,
            "the plan still has room for a second legacy copy"
        );
        volume.set_free(plan + 256 * 1024);
        let start = free_bytes(&volume.mount);
        let (run, low) = lowest_free(&volume.mount, || lab.semantic());
        let run = run.succeeded();
        assert_eq!(hashes(&run.asked), missing);
        assert_eq!(run.count("dense_reused") as usize, split);
        assert_eq!(all_hashes(&lab.published()), all_hashes(&known));
        assert!(!legacy.exists());
        let peak = start - low;
        assert!(low >= RESERVE, "used {} of the reserve", RESERVE - low);
        assert!(
            peak <= plan - RESERVE,
            "peak {peak}, plan {}",
            plan - RESERVE
        );
    }

    /// Lists of short ids give the text index a new term for every few bytes.
    /// A build that passed the space check must then have enough space.
    #[test]
    fn the_plan_covers_text_made_of_short_unique_words() {
        let volume = Volume::new(1700);
        let mut lab = lab_on(&volume, 2);
        let mut next = 46_656u64;
        for n in 1..=16 {
            let messages: Vec<_> = (0..256)
                .map(|_| {
                    let mut ids = String::new();
                    while ids.len() < 4000 {
                        next += 7_919;
                        ids.push_str(&base36(next));
                        ids.push(' ');
                    }
                    ids
                })
                .collect();
            lab.session(n, &messages);
        }
        // Room for the extracts, but not for the index: this states the plan.
        let build = ["index", "--json"];
        volume.set_free(RESERVE + 60 * MIB);
        let (plan, _) = lab.run(&build).refused().refusal();
        let growth = plan - RESERVE;
        assert!(growth > 100 * MIB, "the invented text was filtered out");
        volume.set_free(plan + MIB);
        let start = free_bytes(&volume.mount);
        let (run, low) = lowest_free(&volume.mount, || lab.run(&build));
        let refusal = run.stderr.lines().last().unwrap_or_default();
        assert!(
            run.ok,
            "accepted with {growth} bytes planned, then stopped: {refusal}"
        );
        assert!(low >= RESERVE);
        eprintln!(
            "short unique terms: {growth} bytes planned, {} used at peak, {low} free at low point",
            start - low
        );
    }

    #[test]
    fn scheduled_text_update_fits_above_a_sixty_mib_reserve_margin() {
        let volume = Volume::new(1500);
        let mut lab = lab_on(&volume, 2);
        for session in 1..=16 {
            let messages: Vec<_> = (0..256)
                .map(|message_no| {
                    let mut text = String::new();
                    while text.len() < 4000 {
                        text.push_str(&message(session, message_no + text.len()));
                    }
                    text
                })
                .collect();
            lab.session(session, &messages);
        }
        lab.run(&["index", "--json"]).succeeded();
        let before = lab.current();
        lab.session(17, &["The new lighthouse signal is amber.".into()]);
        volume.set_free(RESERVE + 60 * MIB);
        let start = free_bytes(&volume.mount);
        let (run, low) = lowest_free(&volume.mount, || {
            lab.run(&["maintain", "--scheduled", "--json"])
        });
        run.succeeded();
        assert_ne!(before, lab.current());
        assert_eq!(lab.manifest().lexical_doc_count, 17);
        assert!(low >= RESERVE);
        eprintln!("scheduled update consumed {} bytes at peak", start - low);
    }

    fn base36(mut n: u64) -> String {
        let mut digits = Vec::new();
        while n > 0 {
            digits.push(char::from_digit((n % 36) as u32, 36).unwrap());
            n /= 36;
        }
        digits.into_iter().collect()
    }

    /// The same rescue, killed just before its result was published. The
    /// second run has no more room than the first one had.
    #[test]
    fn a_rescue_killed_before_the_switch_can_be_repeated_in_the_same_space() {
        let volume = Volume::new(1500);
        let mut lab = lab_on(&volume, REAL_DIM);
        lab.corpus(4, 60);
        let plan = planned(&volume, &lab);
        volume.set_free(plan + MIB);
        let held = block_pointer_switch(&lab);
        kill_when(&lab, "a complete candidate", || {
            lab.generations()
                .iter()
                .any(|dir| dir.join("manifest.json").exists())
        });
        drop(held.lock().unwrap().take());
        assert_eq!(lab.checkpoint_rows().len(), 240);
        let finished = lab.generations();
        assert_eq!(finished.len(), 1);
        let run = lab.semantic();
        let refusal = run.stderr.lines().last().unwrap_or_default();
        assert!(run.ok, "finished work cannot be published: {refusal}");
        assert!(run.asked.is_empty());
        assert_eq!([lab.generation()], finished.as_slice());
    }

    #[test]
    fn space_lost_between_batches_stops_the_run_and_keeps_finished_work() {
        let volume = Arc::new(Volume::new(1400));
        let mut lab = lab_on(&volume, REAL_DIM);
        lab.session(9, &["A published session about the harbour.".into()]);
        lab.semantic().succeeded();
        let served = (lab.current(), lab.search("harbour"));
        lab.corpus(1, 40);

        let disk = volume.clone();
        lab.embedder.on_call(move |call, _| {
            if call == 5 {
                disk.set_free(RESERVE + MIB);
            }
            Reply::Vectors
        });
        let run = lab.semantic().refused();
        lab.embedder.answer_everything();
        let (needed, available) = run.refusal();
        assert!(needed > available);
        assert!(free_bytes(&volume.mount) >= RESERVE, "the reserve was used");
        let kept = lab.checkpoint_rows().len();
        assert!((10..=12).contains(&kept), "kept {kept} finished rows");
        assert_eq!(run.asked.len(), 12, "no batch after the refusal");
        assert_eq!((lab.current(), lab.search("harbour")), served);
        assert_eq!(lab.generations(), [lab.generation()]);

        volume.set_free(RESERVE + 200 * MIB);
        let resumed = lab.semantic().succeeded();
        assert_eq!(resumed.asked.len(), 40 - kept);
        assert_eq!(lab.published().len(), 41);
    }

    #[test]
    fn space_lost_during_publication_leaves_no_candidate() {
        for attempt in 0.. {
            let volume = Volume::new(1500);
            let mut lab = lab_on(&volume, REAL_DIM);
            lab.corpus(5, 60);
            lab.semantic().succeeded();
            let served = (lab.current(), lab.search("harbour"));
            let known = lab.generations();
            let done = AtomicBool::new(false);
            // Filling the volume overshoots for a moment. Watch the reserve
            // only from the point where the filler has settled.
            let (run, low) = std::thread::scope(|scope| {
                let squeeze = scope.spawn(|| {
                    wait_until("a candidate", || lab.generations() != known);
                    volume.set_free(RESERVE + MIB);
                    let mut low = u64::MAX;
                    while !done.load(Ordering::SeqCst) {
                        low = low.min(free_bytes(&volume.mount));
                    }
                    low
                });
                let stop = StopOnDrop(&done);
                let run = lab.semantic_rescan();
                drop(stop);
                (run, squeeze.join().unwrap())
            });
            if run.ok {
                assert!(attempt < 5, "publication always won the race");
                continue;
            }
            assert!(run.asked.is_empty());
            let (needed, available) = run.refusal();
            assert!(needed > available);
            assert!(low >= RESERVE, "used {} of the reserve", RESERVE - low);
            assert_eq!((lab.current(), lab.search("harbour")), served);
            assert_eq!(lab.generations(), known, "a failed candidate was left");
            return;
        }
    }

    #[test]
    fn scheduled_maintenance_obeys_the_same_rule() {
        let volume = Volume::new(1400);
        let mut lab = lab_on(&volume, REAL_DIM);
        lab.corpus(1, 40);
        lab.semantic().succeeded();
        let served = (lab.current(), lab.search("harbour"));
        lab.corpus(2, 40);
        let catalog = fs::read(lab.home.join("catalog/sessions.jsonl")).unwrap();
        let scheduled = ["maintain", "--scheduled", "--json"];

        // The small refresh now fits in 8 MiB above the reserve. Exercise
        // both refusals at their actual boundaries with the same corpus.
        let plan = planned(&volume, &lab);
        assert!(plan < RESERVE + 8 * MIB);
        eprintln!("scheduled semantic refresh requires {plan} bytes including the reserve");
        for free in [RESERVE - 8 * MIB, plan - 512 * 1024] {
            volume.set_free(free);
            let run = lab.run(&scheduled).refused();
            let (needed, available) = run.refusal();
            assert!(needed > available);
            assert!(run.stderr.contains("on the volume containing"));
            assert!(run.asked.is_empty());
            assert_eq!((lab.current(), lab.search("harbour")), served);
            assert_eq!(lab.generations(), [lab.generation()]);
            assert_eq!(
                fs::read(lab.home.join("catalog/sessions.jsonl")).unwrap(),
                catalog
            );
        }

        volume.set_free(RESERVE + 200 * MIB);
        let run = lab.run(&scheduled).succeeded();
        assert_eq!(run.report["status"], "ok", "{}", run.report);
        assert_eq!(run.asked.len(), 40);
        assert_eq!(lab.published().len(), 80);
    }
}
