//! The checkpoint of 0.17.7 and the 0.17.7 command itself.

use std::io::Write;
use std::time::Duration;

use super::*;

/// Three sessions. The third one was indexed once and its source is missing,
/// so its rows in the old file have to move before that file may go.
fn old_file_with_unpublished_rows(rows: usize) -> (Lab, PathBuf) {
    let mut lab = new_lab();
    lab.configure("test-model", "v1", 256, 64);
    lab.corpus(2, 30);
    lab.session(3, &(0..rows).map(|n| message(3, n)).collect::<Vec<_>>());
    lab.semantic().succeeded();
    let known = lab.published();
    let manifest = lab.manifest();
    let legacy = lab.only_legacy(&manifest, known.iter().map(|(id, r)| (id, &r.text_hash)));
    let path = lab.session_path(3);
    fs::rename(&path, path.with_extension("away")).unwrap();
    (lab, legacy)
}

#[track_caller]
fn source_returns(lab: &Lab, rows: usize) {
    let path = lab.session_path(3);
    fs::rename(path.with_extension("away"), &path).unwrap();
    let run = lab.semantic().succeeded();
    assert!(
        run.asked.is_empty(),
        "{} vectors were lost",
        run.asked.len()
    );
    assert_eq!(published_hashes(lab).len(), 60 + rows);
}

#[test]
fn a_migration_killed_again_and_again_loses_nothing() {
    const ROWS: usize = 1500;
    let mut dice = Dice(0x7f4a_7c15);
    let (lab, legacy) = old_file_with_unpublished_rows(ROWS);
    let original = fs::read(&legacy).unwrap();
    let mut during = 0;
    for _ in 0..12 {
        let before = lab.checkpoint_rows().len();
        let mut child = start(&lab, &SEMANTIC);
        wait_until("the migration", || {
            child.try_wait().unwrap().is_some() || lab.checkpoint_rows().len() > before
        });
        std::thread::sleep(Duration::from_micros(dice.below(15_000) as u64));
        let _ = child.kill();
        child.wait().unwrap();
        assert!(lab.checkpoint_rows().len() >= before);
        if !legacy.exists() {
            break;
        }
        during += 1;
        assert!(
            fs::read(&legacy).unwrap() == original,
            "the old file changed"
        );
    }
    assert!(during > 0, "never killed during the migration");
    lab.semantic().succeeded();
    assert!(!legacy.exists());
    assert_eq!(lab.checkpoint_rows().len(), ROWS);
    source_returns(&lab, ROWS);
}

/// Damaged and unfinished lines hold nothing of value. Every other line of a
/// missing source does.
#[test]
fn damaged_lines_do_not_stop_the_migration_of_the_others() {
    let (lab, legacy) = old_file_with_unpublished_rows(50);
    let text = fs::read_to_string(&legacy).unwrap();
    let mut lines: Vec<_> = text.lines().map(str::to_owned).collect();
    let mine: Vec<_> = (1..lines.len())
        .filter(|&n| lines[n].contains("000000000003"))
        .collect();
    assert_eq!(mine.len(), 50);
    lines[mine[7]] = lines[mine[7]].replace("\"embedding\":[", "\"embedding\":[9.5,");
    lines[mine[20]].truncate(300);
    let mut file = fs::File::create(&legacy).unwrap();
    file.write_all((lines.join("\n") + "\n{\"chunk_id\":\"cut").as_bytes())
        .unwrap();
    drop(file);
    assert!(lab.semantic().succeeded().asked.is_empty());
    assert!(!legacy.exists());
    let path = lab.session_path(3);
    fs::rename(path.with_extension("away"), &path).unwrap();
    assert_eq!(lab.semantic().succeeded().asked.len(), 2);
    assert_eq!(published_hashes(&lab).len(), 110);
}

/// The operator has to be able to find the file the message is about.
#[test]
fn a_damaged_header_names_the_file() {
    let (lab, legacy) = old_file_with_unpublished_rows(50);
    let text = fs::read_to_string(&legacy).unwrap();
    fs::write(&legacy, text.replacen("{\"schema\"", "#\"schema\"", 1)).unwrap();
    let run = lab.semantic().refused();
    let name = legacy.file_name().unwrap().to_str().unwrap();
    assert!(run.stderr.contains(name), "{}", run.stderr);
    assert!(legacy.exists());
}

/// An operator goes back to 0.17.7 for a while and then forward again.
#[test]
#[ignore = "set AICX_OLD_BINARY to an installed 0.17.7 aicx"]
fn going_back_to_the_old_release_and_forward_again_is_safe() {
    let old = std::env::var("AICX_OLD_BINARY").expect("AICX_OLD_BINARY");
    let new = env!("CARGO_BIN_EXE_aicx");
    let stop_after = |lab: &Lab, calls: usize| {
        lab.embedder.on_call(move |call, _| {
            if call < calls {
                Reply::Vectors
            } else {
                Reply::Fail
            }
        });
        lab.semantic().refused();
        lab.embedder.answer_everything();
    };
    for abandoned in [false, true] {
        let mut lab = new_lab();
        lab.corpus(1, 40);
        lab.semantic().succeeded();
        lab.corpus(2, 40);
        if abandoned {
            abandon_a_finished_candidate(&lab);
        } else {
            stop_after(&lab, 5);
        }
        let ours = lab.checkpoint_rows();
        assert_eq!(ours.len(), if abandoned { 40 } else { 10 });

        // The old command stops half way as well, then finishes.
        lab.use_binary(&old);
        stop_after(&lab, 8);
        lab.search("harbour");
        lab.semantic().succeeded();
        assert_eq!(published_hashes(&lab).len(), 80);
        assert_eq!(lab.checkpoint_rows(), ours, "0.17.7 touched the segments");
        lab.search("harbour");

        lab.use_binary(new);
        let before = lab.current();
        let run = lab.semantic().succeeded();
        assert!(run.asked.is_empty(), "abandoned={abandoned}");
        assert_eq!(lab.current(), before, "the newer index was replaced");
        lab.session(5, &[message(5, 0)]);
        assert_eq!(lab.semantic().succeeded().asked.len(), 1);
        assert_eq!(published_hashes(&lab).len(), 81);
        assert_eq!(lab.generations(), [lab.generation()], "{abandoned}");
        assert!(lab.checkpoint_rows().is_empty(), "abandoned={abandoned}");
    }
}
