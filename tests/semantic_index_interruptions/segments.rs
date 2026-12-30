//! The checkpoint segments: finished vectors that wait for publication.

use std::collections::BTreeSet;
use std::process::Command;
use std::time::Duration;

use super::*;

fn segment_files(lab: &Lab) -> Vec<PathBuf> {
    entries(&lab.checkpoint_dir())
        .iter()
        .filter(|dir| dir.extension().is_some_and(|ext| ext == "bin-v2"))
        .flat_map(|dir| entries(dir))
        .filter(|path| path.extension().is_some_and(|ext| ext == "seg"))
        .collect()
}

/// Embed everything, then fail before publication. Returns all passages.
#[track_caller]
fn finish_without_publishing(lab: &Lab) -> BTreeSet<String> {
    let held = block_pointer_switch(lab);
    let mut child = start(lab, &SEMANTIC);
    wait_until("a complete candidate", || {
        lab.generations()
            .iter()
            .any(|dir| dir.join("manifest.json").exists())
    });
    child.kill().unwrap();
    child.wait().unwrap();
    drop(held.lock().unwrap().take());
    lab.embedder.answer_everything();
    hashes(&lab.embedder.take_inputs())
}

/// Kill the same build again and again at unrelated moments. Only the group
/// in flight may be asked for twice.
#[test]
fn a_run_killed_at_any_moment_loses_at_most_the_group_in_flight() {
    for seed in 1..=4u64 {
        let mut dice = Dice(seed * 0x9e37_79b9);
        let mut lab = new_lab();
        lab.configure("test-model", "v1", 1024, 4);
        lab.corpus(1, 60);
        let mut finished = BTreeSet::new();
        for kill in 0..7 {
            let batches = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
            let seen = batches.clone();
            lab.embedder.on_call(move |_, texts| {
                seen.lock().unwrap().push(texts.to_vec());
                Reply::Vectors
            });
            let mut child = start(&lab, &SEMANTIC);
            let wanted = 1 + dice.below(3);
            wait_until("some batches", || {
                batches.lock().unwrap().len() >= wanted || child.try_wait().unwrap().is_some()
            });
            std::thread::sleep(Duration::from_micros(dice.below(25_000) as u64));
            let _ = child.kill();
            child.wait().unwrap();
            let batches = batches.lock().unwrap();
            for batch in batches.iter() {
                let again = &hashes(batch) & &finished;
                assert!(again.is_empty(), "seed {seed}, kill {kill}: asked again");
            }
            // The next request leaves only after the last answer is on disk.
            let safe = batches.len().saturating_sub(1);
            finished.extend(batches[..safe].iter().flat_map(hashes));
        }
        lab.embedder.answer_everything();
        let run = lab.semantic().succeeded();
        assert!(hashes(&run.asked).is_disjoint(&finished), "seed {seed}");
        assert_eq!(published_hashes(&lab).len(), 60);
        assert!(lab.checkpoint_rows().is_empty());
    }
}

/// `ulimit -f` cuts one write at an exact byte. Without a handler the signal
/// kills the process there, with one the write fails like on a full disk.
#[test]
fn a_write_cut_at_an_exact_byte_costs_only_the_rows_it_did_not_finish() {
    const ROW: u64 = 64 + 4 * 1500;
    for (blocks, survive_signal) in [(120, false), (131, true), (190, false), (201, true)] {
        let mut lab = new_lab();
        lab.configure("test-model", "v1", 1500, 5);
        lab.corpus(1, 40);
        let inner = lab.command(&SEMANTIC);
        let trap = if survive_signal { "trap '' XFSZ; " } else { "" };
        let mut limited = Command::new("/bin/sh");
        limited
            .env_clear()
            .arg("-c")
            .arg(format!("{trap}ulimit -f {blocks}; exec \"$0\" \"$@\""))
            .arg(inner.get_program())
            .args(inner.get_args())
            .envs(inner.get_envs().filter_map(|(k, v)| Some((k, v?))))
            // The limit would cut the coverage profile as well.
            .env("LLVM_PROFILE_FILE", "/dev/null");
        let output = limited.output().unwrap();
        assert!(!output.status.success(), "the limit was never reached");
        let files = segment_files(&lab);
        assert_eq!(files.len(), 1);
        let len = fs::metadata(&files[0]).unwrap().len();
        // One block is 512 or 1024 bytes, depending on the shell.
        assert!([blocks * 512, blocks * 1024].contains(&len), "not cut");
        assert_ne!(len % ROW, 0, "choose a limit inside a row");

        let first = hashes(&lab.embedder.take_inputs());
        let run = lab.semantic().succeeded();
        let repeated = &hashes(&run.asked) & &first;
        let complete = (len / ROW) as usize;
        assert_eq!(repeated.len(), first.len() - complete, "{blocks} blocks");
        assert_eq!(published_hashes(&lab).len(), 40);
    }
}

/// Random damage to two segments. Exactly the damaged rows are embedded
/// again, also when the repair itself is interrupted.
#[test]
fn random_damage_costs_exactly_the_damaged_rows() {
    const ROW: usize = 64 + 4 * DIM;
    const ROWS: usize = 1100;
    let mut lab = new_lab();
    lab.configure("test-model", "v1", DIM, 64);
    lab.corpus(1, ROWS);
    finish_without_publishing(&lab);
    let files = segment_files(&lab);
    let originals: Vec<_> = files.iter().map(|path| fs::read(path).unwrap()).collect();
    let sizes: Vec<_> = originals.iter().map(|bytes| bytes.len() / ROW).collect();
    assert_eq!(sizes, [1024, ROWS - 1024], "two segments");

    for seed in 1..=14u64 {
        let mut dice = Dice(seed * 0x51_7cc1_b727);
        let mut bytes = originals.clone();
        for _ in 0..1 + dice.below(4) {
            let file = dice.below(2);
            let rows = bytes[file].len() / ROW;
            if rows < 2 {
                continue;
            }
            let (a, b) = (dice.below(rows) * ROW, dice.below(rows) * ROW);
            match dice.below(7) {
                0 => {
                    let at = a + dice.below(ROW);
                    bytes[file][at] ^= 1 << dice.below(8);
                }
                1 => bytes[file][a..a + ROW].fill(0),
                2 => bytes[file].copy_within(a..a + ROW, b),
                3 => {
                    let len = bytes[file].len() - 1 - dice.below(3 * ROW);
                    bytes[file].truncate(len);
                }
                4 => {
                    let extra = 1 + dice.below(2 * ROW);
                    bytes[file].extend((0..extra).map(|n| n as u8));
                }
                5 => {
                    let row = bytes[1 - file].get(..ROW).unwrap().to_vec();
                    bytes[file][a..a + ROW].copy_from_slice(&row);
                }
                _ => bytes.swap(0, 1),
            }
        }
        let mut intact = 0;
        for (damaged, original) in bytes.iter().zip(&originals) {
            let pairs = damaged.chunks_exact(ROW).zip(original.chunks_exact(ROW));
            intact += pairs.filter(|(now, then)| now == then).count();
        }
        fs::remove_dir_all(lab.home.join("indexed")).unwrap();
        fs::create_dir_all(files[0].parent().unwrap()).unwrap();
        for (path, bytes) in files.iter().zip(&bytes) {
            fs::write(path, bytes).unwrap();
        }

        let mut damaged = ROWS - intact;
        if seed % 2 == 0 && damaged > 64 {
            // One group is repaired, then the run stops.
            lab.embedder.on_call(|call, _| match call {
                0 => Reply::Vectors,
                _ => Reply::Fail,
            });
            lab.semantic().refused();
            lab.embedder.answer_everything();
            damaged -= 64;
        }
        let run = lab.semantic().succeeded();
        assert_eq!(run.asked.len(), damaged, "seed {seed}");
        assert_eq!(published_hashes(&lab).len(), ROWS, "seed {seed}");
        assert!(segment_files(&lab).is_empty(), "seed {seed}");
    }
}

/// Segments of another vector length or model, moved into our directory.
#[test]
fn segments_of_another_dimension_are_never_trusted() {
    for (dim, model) in [(48, "test-model"), (8, "test-model"), (DIM, "other-model")] {
        let mut lab = new_lab();
        lab.corpus(1, 30);
        lab.semantic().succeeded();
        let ours = lab.legacy_path(&lab.manifest()).with_extension("bin-v2");
        fs::remove_dir_all(lab.home.join("indexed")).unwrap();
        lab.configure(model, "v1", dim, 2);
        finish_without_publishing(&lab);
        let theirs = segment_files(&lab)[0].parent().unwrap().to_owned();
        assert_ne!(ours, theirs);
        fs::rename(&theirs, &ours).unwrap();
        lab.configure("test-model", "v1", DIM, 2);
        let run = lab.semantic().succeeded();
        assert_eq!(run.asked.len(), 30, "dimension {dim}, {model}");
        assert_eq!(published_hashes(&lab).len(), 30);
    }
}

/// Two of four sessions disappear before publication. Their rows share
/// segments with published ones, so the segments are compacted. Kills land
/// all over that step.
#[test]
fn compaction_killed_at_any_moment_keeps_every_unpublished_vector() {
    let mut dice = Dice(0x2545_f491);
    let mut lab = new_lab();
    lab.configure("test-model", "v1", 256, 64);
    lab.corpus(4, 700);
    finish_without_publishing(&lab);
    assert_eq!(segment_files(&lab).len(), 3);
    let saved = lab.home.join("saved-index");
    copy_tree(&lab.home.join("indexed"), &saved);
    for attempt in 0..8 {
        fs::remove_dir_all(lab.home.join("indexed")).unwrap();
        copy_tree(&saved, &lab.home.join("indexed"));
        let away: Vec<_> = [2, 4].map(|n| lab.session_path(n)).into();
        for path in &away {
            fs::rename(path, path.with_extension("away")).unwrap();
        }
        let mut child = start(&lab, &SEMANTIC);
        wait_until("the pointer switch", || lab.current().is_some());
        std::thread::sleep(Duration::from_micros(dice.below(60_000) as u64));
        let _ = child.kill();
        child.wait().unwrap();
        // A crash inside the atomic replacement leaves such a file behind.
        let dir = segment_files(&lab)[0].parent().unwrap().to_owned();
        let temporary = dir.join(".0000000000000001.seg.tmp.1.2.3");
        fs::write(&temporary, b"unfinished").unwrap();

        let run = lab.semantic().succeeded();
        assert!(run.asked.is_empty(), "attempt {attempt}");
        assert_eq!(published_hashes(&lab).len(), 1400);
        assert_eq!(lab.checkpoint_rows().len(), 1400, "attempt {attempt}");
        for path in &away {
            fs::rename(path.with_extension("away"), path).unwrap();
        }
        let run = lab.semantic().succeeded();
        assert!(run.asked.is_empty(), "attempt {attempt}: a vector was lost");
        assert_eq!(published_hashes(&lab).len(), 2800);
        assert!(!temporary.exists() && lab.checkpoint_rows().is_empty());
    }
}

#[test]
fn two_builds_at_once_share_the_work() {
    let mut lab = new_lab();
    lab.configure("test-model", "v1", DIM, 4);
    lab.corpus(2, 60);
    let mut both = [start(&lab, &SEMANTIC), start(&lab, &SEMANTIC)];
    for child in &mut both {
        assert!(child.wait().unwrap().success());
    }
    let asked = lab.embedder.take_inputs();
    assert_eq!(asked.len(), 120, "a passage was embedded twice");
    assert_eq!(published_hashes(&lab).len(), 120);
    assert_eq!(lab.generations(), [lab.generation()]);
}

/// The source of a published session disappears for a while and another
/// session changes in between. Its vectors must outlive that generation.
#[test]
fn vectors_of_an_unreadable_source_survive_the_next_publication() {
    let mut lab = new_lab();
    lab.corpus(3, 30);
    lab.semantic().succeeded();
    let path = lab.session_path(3);
    fs::rename(&path, path.with_extension("away")).unwrap();
    lab.session(1, &[message(1, 900)]);
    lab.semantic().succeeded();
    lab.session(1, &[message(1, 901)]);
    lab.semantic().succeeded();
    fs::rename(path.with_extension("away"), &path).unwrap();
    let run = lab.semantic().succeeded();
    assert!(run.asked.is_empty(), "{} asked again", run.asked.len());
    assert_eq!(published_hashes(&lab).len(), 1 + 30 + 30);
}
