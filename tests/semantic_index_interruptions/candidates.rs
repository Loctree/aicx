//! Finished candidates that were never published, and the switch of CURRENT.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use super::*;

const QUERIES: [&str; 3] = ["saffron harbour decision", "granite orchard", "thunder"];

fn searches(lab: &Lab) -> Vec<String> {
    let home = lab.home.to_str().unwrap();
    QUERIES
        .iter()
        .map(|query| format!("{:?}", lab.search(query)).replace(home, "HOME"))
        .collect()
}

fn files_below(dir: &Path) -> Vec<PathBuf> {
    entries(dir)
        .into_iter()
        .flat_map(|path| {
            if path.is_dir() {
                files_below(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

/// Damage every file of a finished candidate in turn. The next run has to
/// notice, rebuild without the embedder and give the same answers.
fn a_damaged_candidate_is_rebuilt(damage: impl Fn(&Path)) {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    let candidate = abandon_a_finished_candidate(&lab);
    let saved = lab.home.join("saved-index");
    copy_tree(&lab.home.join("indexed"), &saved);
    lab.semantic().succeeded();
    let control = (published_hashes(&lab), searches(&lab));

    let mut accepted = Vec::new();
    for file in files_below(&candidate_in(&saved, &candidate)) {
        let name = file.strip_prefix(&saved).unwrap().to_owned();
        let shown = name.file_name().unwrap().to_str().unwrap().to_owned();
        // Lock files are empty and carry no data.
        if fs::metadata(&file).unwrap().len() == 0 {
            continue;
        }
        fs::remove_dir_all(lab.home.join("indexed")).unwrap();
        copy_tree(&saved, &lab.home.join("indexed"));
        damage(&lab.home.join("indexed").join(&name));
        let run = lab.semantic().succeeded();
        assert!(run.asked.is_empty(), "{shown}");
        assert_eq!(published_hashes(&lab), control.0, "{shown}");
        assert_eq!(searches(&lab), control.1, "{shown}");
        assert_eq!(lab.generations(), [lab.generation()], "{shown}");
        if run.stderr.contains("resumed verified generation") {
            accepted.push(shown);
        }
    }
    // The receipt is written again on every admission. The other two hold no
    // content, and the answers above did not change.
    let without_content = ["source-coverage.v1.json", "manifest.json", ".managed.json"];
    accepted.retain(|name| !without_content.contains(&name.as_str()));
    assert!(
        accepted.is_empty(),
        "published although damaged: {accepted:?}"
    );
}

fn candidate_in(saved: &Path, candidate: &Path) -> PathBuf {
    saved
        .join("_all/hybrid/generations")
        .join(candidate.file_name().unwrap())
}

#[test]
fn a_candidate_with_one_flipped_bit_is_rebuilt() {
    a_damaged_candidate_is_rebuilt(|path| {
        let mut bytes = fs::read(path).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0x04;
        fs::write(path, bytes).unwrap();
    });
}

#[test]
fn a_candidate_with_a_truncated_file_is_rebuilt() {
    a_damaged_candidate_is_rebuilt(|path| {
        let len = fs::metadata(path).unwrap().len();
        let file = fs::OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(len / 2).unwrap();
    });
}

/// CURRENT is watched while builds are killed all around its switch, with
/// new input before every second build.
#[test]
fn current_stays_readable_while_builds_are_killed_around_the_switch() {
    let mut dice = Dice(0x1234_5677);
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let root = lab.hybrid();
    let (stop, reads) = (AtomicBool::new(false), AtomicUsize::new(0));
    std::thread::scope(|scope| {
        let watcher = scope.spawn(|| {
            while !stop.load(Ordering::SeqCst) {
                let current = aicx::vector_index::pin_current(&root).unwrap();
                assert_ne!(*current, *root, "CURRENT disappeared");
                let manifest =
                    aicx_retrieve::Manifest::read_from_path(&current.join("manifest.json"))
                        .unwrap();
                manifest.open_dense_payload(&current).unwrap();
                reads.fetch_add(1, Ordering::SeqCst);
            }
        });
        let stop_watching = StopOnDrop(&stop);
        let mut switched = 0;
        for round in 0..16 {
            if watcher.is_finished() {
                break;
            }
            if round % 2 == 0 {
                lab.session(10 + round, &[message(10 + round, 0)]);
            }
            let (known, before) = (lab.generations(), lab.current());
            let mut child = start(&lab, &SEMANTIC);
            wait_until("a manifest or the end", || {
                child.try_wait().unwrap().is_some()
                    || lab.current() != before
                    || lab
                        .generations()
                        .iter()
                        .any(|dir| !known.contains(dir) && dir.join("manifest.json").exists())
            });
            std::thread::sleep(Duration::from_micros(dice.below(30_000) as u64));
            let _ = child.kill();
            child.wait().unwrap();
            switched += usize::from(lab.current() != before);
            published_hashes(&lab);
            assert!(!searches(&lab)[0].is_empty());
        }
        drop(stop_watching);
        watcher.join().unwrap();
        eprintln!("{switched} of 16 builds switched CURRENT before the kill");
    });
    assert!(reads.load(Ordering::SeqCst) > 50);
    lab.semantic().succeeded();
    let run = lab.semantic().succeeded();
    assert!(run.asked.is_empty());
    assert_eq!(published_hashes(&lab).len(), 60 + 8);
    assert_eq!(lab.generations(), [lab.generation()]);
    assert!(lab.checkpoint_rows().is_empty());
}

#[test]
fn two_runs_at_once_publish_one_abandoned_candidate() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    let candidate = abandon_a_finished_candidate(&lab);
    lab.embedder.take_inputs();
    let mut both = [start(&lab, &SEMANTIC), start(&lab, &SEMANTIC)];
    for child in &mut both {
        assert!(child.wait().unwrap().success());
    }
    assert!(lab.embedder.take_inputs().is_empty());
    assert_eq!(lab.generation(), candidate);
    assert_eq!(lab.generations(), [candidate]);
    assert_eq!(published_hashes(&lab).len(), 60);
}

/// Without a pointer, the old generation is the only published copy of the
/// vectors. An abandoned candidate beside it must not cause its removal.
#[test]
fn a_recovery_copy_outlives_an_abandoned_candidate_beside_it() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let recovery = lab.generation();
    fs::remove_file(lab.hybrid().join("CURRENT")).unwrap();
    lab.run(&["index", "--json"]).succeeded();
    assert_eq!(lab.manifest().dense_count, 0);
    assert!(recovery.is_dir(), "the recovery copy is gone");

    lab.session(3, &[message(3, 0)]);
    let candidate = abandon_a_finished_candidate(&lab);
    assert!(recovery.is_dir() && candidate.is_dir());
    lab.session(4, &[message(4, 0)]);
    lab.run(&["index", "--json"]).succeeded();
    assert!(recovery.is_dir(), "removed before vectors are published");
    assert!(!candidate.exists(), "the stale candidate still takes space");
    lab.semantic().succeeded();
    assert_eq!(published_hashes(&lab).len(), 62);
    assert_eq!(lab.generations(), [lab.generation()]);
}

/// A process can die after the switch and before it takes the candidate mark
/// off. What is published then is no candidate, whatever runs next.
#[test]
fn a_published_generation_that_kept_its_candidate_mark_is_not_removed() {
    for command in [&["index", "--json"][..], &["search", "harbour"], &SEMANTIC] {
        let mut lab = new_lab();
        lab.corpus(2, 30);
        lab.semantic().succeeded();
        let current = lab.generation();
        fs::write(current.join(".aicx-candidate"), "0".repeat(64)).unwrap();
        lab.run(command).succeeded();
        assert_eq!(lab.generation(), current, "{command:?}");
        published_hashes(&lab);
        lab.session(3, &[message(3, 0)]);
        assert_eq!(lab.semantic().succeeded().asked.len(), 1);
        assert_eq!(published_hashes(&lab).len(), 61);
        assert_eq!(lab.generations(), [lab.generation()]);
    }
}

/// Something else put a file into a candidate that no longer matches. Keeping
/// the directory is right. Refusing every later run is not.
#[test]
fn a_stray_file_in_a_stale_candidate_does_not_stop_later_runs() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    lab.session(3, &[message(3, 0)]);
    let candidate = abandon_a_finished_candidate(&lab);
    let stray = candidate.join("notes.txt");
    fs::write(&stray, "not ours").unwrap();
    lab.session(4, &[message(4, 0)]);
    let run = lab.semantic();
    assert!(stray.exists(), "a foreign file was deleted");
    assert!(
        run.ok,
        "one stray file stops indexing: {}",
        run.stderr.lines().last().unwrap_or_default()
    );
    assert_eq!(
        run.stderr
            .matches("unrecognized generation entry notes.txt")
            .count(),
        1,
        "{}",
        run.stderr
    );
    assert_eq!(published_hashes(&lab).len(), 62);
}

/// The same leftover beside a healthy index that has nothing new to do.
#[test]
fn a_stray_file_in_a_stale_candidate_does_not_fail_an_unchanged_run() {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    lab.session(3, &[message(3, 0)]);
    let candidate = abandon_a_finished_candidate(&lab);
    fs::write(candidate.join("._manifest.json"), "metadata").unwrap();
    fs::write(candidate.join("tantivy_lex/.DS_Store"), "metadata").unwrap();
    lab.forget_session(3);
    let run = lab.run(&["maintain", "--scheduled", "--json"]);
    assert!(
        run.ok,
        "one stray file stops maintenance: {}",
        run.stderr.lines().last().unwrap_or_default()
    );
    assert!(!candidate.exists(), "metadata prevented cleanup");
    assert!(!run.stderr.contains("unrecognized generation entry"));
}

/// An old candidate that cannot be removed right now, for example because a
/// search still reads it, costs space. It must not cost the new index.
#[test]
fn an_old_candidate_that_cannot_be_removed_does_not_stop_the_build() {
    use std::os::unix::fs::PermissionsExt;
    let mut lab = new_lab();
    lab.corpus(1, 30);
    let candidate = abandon_a_finished_candidate(&lab);
    lab.session(2, &[message(2, 0)]);
    let mode = |mode| fs::set_permissions(&candidate, fs::Permissions::from_mode(mode)).unwrap();
    mode(0o555);
    let run = lab.semantic();
    mode(0o755);
    let run = run.succeeded();
    let name = candidate.file_name().unwrap().to_str().unwrap();
    assert!(run.stderr.contains(name), "no warning: {}", run.stderr);
    assert_eq!(published_hashes(&lab).len(), 31);
    lab.session(2, &[message(2, 1)]);
    lab.semantic().succeeded();
    assert_eq!(lab.generations(), [lab.generation()]);
}
