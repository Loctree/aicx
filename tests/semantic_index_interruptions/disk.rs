//! Runs on a small volume: the text budget, a full disk, a migration that
//! does not fit. macOS only, because the volume is a disk image.

use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

const REAL_DIM: usize = 4096;
/// Space beyond the plan. `set_free` is exact to 128 KiB, so a test that adds
/// no more than that can get less than the plan.
const SPARE: u64 = 256 * 1024;
const LEXICAL: [&str; 2] = ["index", "--json"];

fn lab_on(volume: &Volume, dim: usize) -> Lab {
    Lab::inside(&volume.mount, env!("CARGO_BIN_EXE_aicx"), dim)
}

/// Give the command exactly what it asks for, plus `SPARE`. Once it has been
/// given that, it has to finish and leave the reserve alone. Returns the
/// growth it asked for and the growth that was seen.
#[track_caller]
fn finishes_in_the_space_it_asks_for(volume: &Volume, lab: &Lab, args: &[&str]) -> (u64, u64) {
    let mut free = RESERVE + 3 * MIB;
    for _ in 0..6 {
        volume.set_free(free);
        let start = free_bytes(&volume.mount);
        let (run, low) = lowest_free(&volume.mount, || lab.run(args));
        if run.ok {
            assert!(low >= RESERVE, "used {} of the reserve", RESERVE - low);
            return (free - RESERVE, start - low);
        }
        let (needed, available) = run.refusal();
        if needed + SPARE <= free {
            // It was accepted. Learn what it would really have taken.
            volume.set_free(RESERVE + 400 * MIB);
            let start = free_bytes(&volume.mount);
            let (run, low) = lowest_free(&volume.mount, || lab.run(args));
            panic!(
                "accepted with {} bytes above the reserve, then stopped {} above it. \
                 With more space it succeeds ({}) and takes {} bytes",
                free - RESERVE,
                available - RESERVE,
                run.ok,
                start - low
            );
        }
        free = needed + SPARE;
    }
    panic!("the requirement kept growing");
}

/// Keep the reusable extracts while measuring the cost of a new index.
fn forget_the_index(volume: &Volume, lab: &Lab, args: &[&str]) {
    volume.set_free(RESERVE + 400 * MIB);
    lab.run(args).succeeded();
    fs::remove_dir_all(lab.home.join("indexed")).unwrap();
}

/// Index `sessions` sessions of `messages` messages from an empty start.
#[track_caller]
fn budget_holds(what: &str, sessions: usize, messages: usize, text: impl Fn(&mut Dice) -> String) {
    let volume = Volume::new(1900);
    let mut lab = lab_on(&volume, 2);
    let mut dice = Dice(0xdead_beef);
    let mut bytes = 0;
    for n in 1..=sessions {
        let rows: Vec<_> = (0..messages).map(|_| text(&mut dice)).collect();
        bytes += rows.iter().map(String::len).sum::<usize>();
        lab.session(n, &rows);
    }
    forget_the_index(&volume, &lab, &LEXICAL);
    let (plan, peak) = finishes_in_the_space_it_asks_for(&volume, &lab, &LEXICAL);
    let indexed = lab.manifest().lexical_doc_count;
    eprintln!("{what}: {bytes} bytes of text, {indexed} sessions, plan {plan}, peak {peak}");
    assert_eq!(indexed, sessions);
}

fn fill(size: usize, mut word: impl FnMut() -> String) -> String {
    let mut text = String::with_capacity(size + 64);
    while text.len() < size {
        text.push_str(&word());
        text.push(' ');
    }
    text
}

fn letters(dice: &mut Dice, alphabet: &[char], len: usize) -> String {
    (0..len)
        .map(|_| alphabet[dice.below(alphabet.len())])
        .collect()
}

fn alphabet(text: &str) -> Vec<char> {
    text.chars().collect()
}

#[test]
fn the_budget_covers_long_unique_words() {
    let latin = alphabet("abcdefghijklmnopqrstuvwxyz0123456789");
    budget_holds("words of 38 letters", 12, 256, |dice| {
        fill(4000, || letters(dice, &latin, 38))
    });
}

/// Too long for the index, but still stored with the document.
#[test]
fn the_budget_covers_words_too_long_to_be_indexed() {
    let latin = alphabet("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789");
    budget_holds("words of 90 letters", 12, 256, |dice| {
        fill(4000, || letters(dice, &latin, 90))
    });
}

#[test]
fn the_budget_covers_polish() {
    let polish = alphabet("aąbcćdeęfghijklłmnńoóprsśtuwyzźż");
    budget_holds("Polish", 12, 256, |dice| {
        fill(4000, || {
            let len = 3 + dice.below(9);
            letters(dice, &polish, len)
        })
    });
}

#[test]
fn the_budget_covers_chinese() {
    let han: Vec<char> = ('\u{4e00}'..='\u{9fa5}').collect();
    budget_holds("Chinese", 12, 256, |dice| {
        fill(4000, || {
            let len = 2 + dice.below(11);
            letters(dice, &han, len) + "，"
        })
    });
}

#[test]
fn the_budget_covers_emoji_between_short_words() {
    let faces: Vec<char> = ('\u{1f600}'..='\u{1f64f}').collect();
    let latin = alphabet("abcdefghijklmnopqrstuvwxyz");
    budget_holds("emoji", 12, 256, |dice| {
        fill(4000, || {
            format!("{}{}", letters(dice, &latin, 4), letters(dice, &faces, 1))
        })
    });
}

#[test]
fn the_budget_covers_code() {
    let latin = alphabet("abcdefghijklmnopqrstuvwxyz");
    budget_holds("code", 12, 256, |dice| {
        fill(4000, || {
            let name = letters(dice, &latin, 5);
            let field = letters(dice, &latin, 3);
            let number = dice.below(100_000);
            format!("let {name}_{field} = self.{field}[{number}]?.{name}();\n")
        })
    });
}

#[test]
fn the_budget_covers_many_tiny_sessions() {
    budget_holds("tiny sessions", 500, 1, |dice| {
        format!("Remark {} about the harbour.", dice.below(1 << 30))
    });
}

#[test]
fn the_budget_covers_one_very_large_session() {
    let latin = alphabet("abcdefghijklmnopqrstuvwxyz");
    budget_holds("one large session", 1, 5000, |dice| {
        fill(4000, || letters(dice, &latin, 6))
    });
}

/// Vectors, passages with escaped metadata and checkpoint rows together.
#[test]
fn the_semantic_plan_covers_text_that_grows_in_metadata() {
    let volume = Volume::new(1600);
    let mut lab = lab_on(&volume, 256);
    lab.configure("test-model", "v1", 256, 64);
    let han: Vec<char> = ('\u{4e00}'..='\u{9fa5}').collect();
    let mut dice = Dice(0xfeed);
    for n in 1..=6 {
        let rows: Vec<_> = (0..120)
            .map(|_| {
                fill(3000, || {
                    let word = letters(&mut dice, &han, 4);
                    format!("\"{word}\"\\\t😀")
                })
            })
            .collect();
        lab.session(n, &rows);
    }
    forget_the_index(&volume, &lab, &SEMANTIC);
    let (plan, peak) = finishes_in_the_space_it_asks_for(&volume, &lab, &SEMANTIC);
    let rows = published_hashes(&lab).len();
    eprintln!("semantic: {rows} passages, plan {plan}, peak {peak}");
}

/// Small updates of a larger index, one after another. The requirement must
/// not creep up and a short remark must not need more than the index itself.
#[test]
fn small_updates_finish_in_the_space_they_ask_for() {
    let volume = Volume::new(1700);
    let mut lab = lab_on(&volume, 2);
    let latin = alphabet("abcdefghijklmnopqrstuvwxyz");
    let mut dice = Dice(0xabcd);
    for n in 1..=8 {
        let rows: Vec<_> = (0..200)
            .map(|_| fill(4000, || letters(&mut dice, &latin, 5)))
            .collect();
        lab.session(n, &rows);
    }
    lab.run(&LEXICAL).succeeded();
    let mut plans = Vec::new();
    for n in 20..26 {
        lab.session(n, &[message(n, 0)]);
        plans.push(finishes_in_the_space_it_asks_for(&volume, &lab, &LEXICAL));
    }
    eprintln!("plan and peak of each update: {plans:?}");
    assert_eq!(lab.manifest().lexical_doc_count, 14);
    let (first, last) = (plans[0].0, plans[5].0);
    assert!(last < first + first / 10, "from {first} to {last}");
}

#[test]
fn an_ordinary_text_update_fits_its_plan() {
    let volume = Volume::new(2000);
    let mut lab = lab_on(&volume, 2);
    for session in 1..=36 {
        let rows: Vec<_> = (0..256)
            .map(|message_no| {
                let mut part = 0;
                fill(4000, || {
                    part += 1;
                    message(session, message_no * 50 + part)
                })
            })
            .collect();
        lab.session(session, &rows);
    }
    lab.run(&LEXICAL).succeeded();
    lab.session(37, &["The new lighthouse signal is amber.".into()]);
    let (plan, peak) = finishes_in_the_space_it_asks_for(&volume, &lab, &LEXICAL);
    eprintln!("ordinary text update: plan {plan}, peak {peak}");
    assert_eq!(lab.manifest().lexical_doc_count, 37);
}

#[test]
fn the_first_semantic_refusal_prices_extracts_and_vectors() {
    let volume = Volume::new(1450);
    let mut lab = lab_on(&volume, REAL_DIM);
    lab.configure("test-model", "v1", REAL_DIM, 32);
    lab.corpus(2, 60);
    volume.set_free(RESERVE - MIB);
    let run = lab.semantic().refused();
    let (plan, available) = run.refusal();
    assert!(available < RESERVE && plan > RESERVE + 5 * MIB);
    assert!(run.stderr.contains("generation "));
    assert!(run.stderr.contains("checkpoint "));
    assert!(run.stderr.contains("extracts and source metadata "));
    assert!(run.asked.is_empty());
    assert!(lab.current().is_none());
    assert!(!lab.home.join("extracts").exists(), "{}", run.stderr);

    // The remaining plan is checked again after every batch, and the file
    // system itself can take more than `SPARE` during the run.
    volume.set_free(plan + 2 * MIB);
    let (_, low) = lowest_free(&volume.mount, || lab.semantic().succeeded());
    assert!(low >= RESERVE);
    assert_eq!(lab.published().len(), 120);
}

#[test]
fn a_resumed_candidate_waits_for_write_headroom() {
    let volume = Volume::new(1450);
    let mut lab = lab_on(&volume, REAL_DIM);
    lab.corpus(2, 30);
    let candidate = abandon_a_finished_candidate(&lab);
    volume.set_free(RESERVE + MIB);

    let refused = lab.semantic().refused();
    let (plan, available) = refused.refusal();
    assert!(available < plan);
    assert!(refused.stderr.contains("extra write headroom"));
    assert!(refused.asked.is_empty());
    assert!(lab.current().is_none());
    assert_eq!(lab.generations(), std::slice::from_ref(&candidate));

    volume.set_free(plan + SPARE);
    let run = lab.semantic().succeeded();
    assert!(run.asked.is_empty());
    assert_eq!(lab.generation(), candidate);
}

/// Another program takes the very last byte while vectors are being saved.
#[test]
fn a_disk_that_fills_up_completely_keeps_every_finished_vector() {
    let volume = Arc::new(Volume::new(1500));
    let mut lab = lab_on(&volume, REAL_DIM);
    lab.configure("test-model", "v1", REAL_DIM, 8);
    lab.corpus(1, 160);
    let mut finished = BTreeSet::new();
    for attempt in 0..3 {
        volume.set_free(RESERVE + 120 * MIB);
        let full = Arc::new(AtomicBool::new(false));
        let batches = Arc::new(Mutex::new(Vec::<Vec<String>>::new()));
        let (disk, flag, seen) = (volume.clone(), full.clone(), batches.clone());
        lab.embedder.on_call(move |call, texts| {
            if call == 2 {
                let (path, flag) = (disk.mount.join("greedy"), flag.clone());
                std::thread::spawn(move || {
                    let mut file = fs::File::create(path).unwrap();
                    let block = vec![1u8; 4 * MIB as usize];
                    while file.write_all(&block).is_ok() {}
                    for _ in 0..200 {
                        let _ = file.write_all(&block[..4096]);
                    }
                    flag.store(true, Ordering::SeqCst);
                });
            }
            seen.lock().unwrap().push(texts.to_vec());
            Reply::Vectors
        });
        let run = lab.semantic().refused();
        wait_until("a full disk", || full.load(Ordering::SeqCst));
        lab.embedder.answer_everything();
        fs::remove_file(volume.mount.join("greedy")).unwrap();
        wait_until("the space to return", || {
            free_bytes(&volume.mount) > RESERVE + 60 * MIB
        });
        let batches = batches.lock().unwrap();
        assert!(batches.len() >= 3, "{}", run.stderr);
        for batch in batches.iter() {
            assert!(hashes(batch).is_disjoint(&finished), "attempt {attempt}");
        }
        let safe = batches.len() - 1;
        finished.extend(batches[..safe].iter().flat_map(hashes));
    }
    volume.set_free(RESERVE + 120 * MIB);
    let run = lab.semantic().succeeded();
    assert!(hashes(&run.asked).is_disjoint(&finished));
    assert_eq!(published_hashes(&lab).len(), 160);
}

/// The rows of a missing source have to move to the new format, but only
/// some of them fit.
#[test]
fn a_migration_that_does_not_fit_keeps_the_old_file_and_every_vector() {
    const ROWS: usize = 1000;
    let volume = Volume::new(1500);
    let mut lab = lab_on(&volume, DIM);
    lab.configure("test-model", "v1", DIM, 64);
    lab.corpus(1, 30);
    lab.session(3, &(0..ROWS).map(|n| message(3, n)).collect::<Vec<_>>());
    lab.semantic().succeeded();
    let known = lab.published();
    let mut manifest = lab.manifest();
    manifest.embedder_dim = REAL_DIM;
    lab.configure("test-model", "v1", REAL_DIM, 64);
    let legacy = lab.only_legacy(&manifest, known.iter().map(|(id, r)| (id, &r.text_hash)));
    let original = blake3::hash(&fs::read(&legacy).unwrap());
    let path = lab.session_path(3);
    fs::rename(&path, path.with_extension("away")).unwrap();

    volume.set_free(RESERVE + 11 * MIB);
    for attempt in 0..3 {
        let (run, low) = lowest_free(&volume.mount, || lab.semantic());
        let run = run.succeeded();
        assert!(run.asked.is_empty());
        assert!(low >= RESERVE, "attempt {attempt}: used the reserve");
        assert_eq!(blake3::hash(&fs::read(&legacy).unwrap()), original);
        let moved = lab.checkpoint_rows().len();
        assert!((1..ROWS).contains(&moved), "attempt {attempt}: {moved}");
    }
    volume.set_free(RESERVE + 60 * MIB);
    lab.semantic().succeeded();
    assert!(!legacy.exists(), "there was enough space for the rest");
    fs::rename(path.with_extension("away"), &path).unwrap();
    let run = lab.semantic().succeeded();
    assert!(
        run.asked.is_empty(),
        "{} vectors were lost",
        run.asked.len()
    );
    assert_eq!(published_hashes(&lab).len(), 30 + ROWS);
}

/// A session is written to while the first run saves its vectors, as on any
/// machine in use. That run may keep the old file. The next one then needs
/// room for a new index, and the old file must not be what takes it away.
#[test]
fn the_old_file_does_not_block_the_run_that_would_remove_it() {
    for busy in [false, true] {
        let volume = Volume::new(1500);
        let mut lab = lab_on(&volume, DIM);
        lab.configure("test-model", "v1", DIM, 64);
        lab.corpus(2, 400);
        lab.semantic().succeeded();
        let known = lab.published();
        let mut manifest = lab.manifest();
        manifest.embedder_dim = REAL_DIM;
        lab.configure("test-model", "v1", REAL_DIM, 64);
        // Two vectors are missing and one belongs to a text that was edited.
        let edited = ("codex:edited:passage:0".to_owned(), hash("an older text"));
        let rows = known.iter().skip(2).map(|(id, row)| (id, &row.text_hash));
        let legacy = lab.only_legacy(&manifest, rows.chain([(&edited.0, &edited.1)]));

        volume.set_free(RESERVE + 4 * MIB);
        let (plan, _) = lab.semantic().refused().refusal();
        volume.set_free(plan + MIB);
        let growing = lab.session_path(2);
        lab.embedder.on_call(move |call, _| {
            if busy && call == 0 {
                let row = serde_json::json!({"timestamp": "2026-10-01T23:00:00Z",
                    "type": "event_msg",
                    "payload": {"type": "user_message", "message": "A late remark."}});
                let mut file = fs::OpenOptions::new().append(true).open(&growing).unwrap();
                writeln!(file, "{row}").unwrap();
            }
            Reply::Vectors
        });
        let first = lab.semantic().succeeded();
        lab.embedder.answer_everything();
        assert_eq!(first.count("sources_deferred"), u64::from(busy));
        assert_eq!(published_hashes(&lab).len(), 800);
        let old_bytes = fs::metadata(&legacy).map_or(0, |meta| meta.len());

        lab.session(3, &[message(3, 0)]);
        let second = lab.semantic();
        assert!(
            second.ok,
            "busy={busy}: refused, while {old_bytes} bytes of the old file stay: {}",
            second.stderr.lines().last().unwrap_or_default()
        );
        assert!(!legacy.exists(), "busy={busy}");
    }
}
