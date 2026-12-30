//! Seeing what a semantic build would do, and building only from the vectors
//! that already exist. Neither may contact the embedder, because every
//! request carries the text of somebody's sessions.
//!
//! The report names, in every semantic run:
//! `dense_missing`, `dense_missing_sessions` (`agent`, `session_id`,
//! `passages`) and `embedding_paused`. A preview adds `semantic_preview`.

use std::collections::BTreeMap;
use std::time::UNIX_EPOCH;

use super::*;

const PREVIEW: [&str; 4] = ["index", "--semantic", "--dry-run", "--json"];
const READY_ONLY: [&str; 4] = ["index", "--semantic", "--ready-only", "--json"];
const ORDINARY: [&str; 2] = ["index", "--json"];
const SCHEDULED: [&str; 3] = ["maintain", "--scheduled", "--json"];

/// Content and time of every file below the home directory.
fn tree(root: &Path) -> BTreeMap<PathBuf, (String, u128)> {
    let mut found = BTreeMap::new();
    let mut open = vec![root.to_owned()];
    while let Some(dir) = open.pop() {
        for path in entries(&dir) {
            if path.is_dir() {
                found.insert(path.join(""), Default::default());
                open.push(path);
                continue;
            }
            let time = path.metadata().unwrap().modified().unwrap();
            let time = time.duration_since(UNIX_EPOCH).unwrap().as_nanos();
            let bytes = blake3::hash(&fs::read(&path).unwrap());
            found.insert(path, (bytes.to_hex().to_string(), time));
        }
    }
    found
}

/// Run without one connection to the embedder.
#[track_caller]
fn offline(lab: &Lab, args: &[&str]) -> Run {
    lab.embedder.take_connections();
    let run = lab.run(args);
    let connections = lab.embedder.take_connections();
    assert_eq!(connections, 0, "{args:?} contacted the embedder");
    run
}

/// A preview also leaves every byte where it was.
#[track_caller]
fn preview(lab: &Lab) -> Run {
    let before = tree(&lab.home);
    let run = offline(lab, &PREVIEW).succeeded();
    let after = tree(&lab.home);
    let changed: Vec<_> = before
        .iter()
        .filter(|(path, state)| after.get(*path) != Some(state))
        .map(|(path, _)| path)
        .chain(after.keys().filter(|path| !before.contains_key(*path)))
        .collect();
    assert!(changed.is_empty(), "the preview changed {changed:?}");
    run
}

#[track_caller]
fn plan(run: &Run, field: &str) -> u64 {
    run.report["semantic_preview"][field]
        .as_u64()
        .unwrap_or_else(|| panic!("no {field} in {}\n{}", run.report, run.stderr))
}

/// Missing passages by session number.
#[track_caller]
fn missing(run: &Run) -> BTreeMap<String, u64> {
    let sessions = run.report["dense_missing_sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("no sessions in {}\n{}", run.report, run.stderr));
    let found: BTreeMap<_, _> = sessions
        .iter()
        .map(|row| {
            assert_eq!(row["agent"], "codex");
            let id = row["session_id"].as_str().unwrap().to_owned();
            (id, row["passages"].as_u64().unwrap())
        })
        .collect();
    assert_eq!(found.len(), sessions.len(), "a session is listed twice");
    assert_eq!(found.values().sum::<u64>(), run.count("dense_missing"));
    found
}

fn says_nothing_private(run: &Run) {
    let text = format!("{}{}", run.report, run.stderr);
    for word in ["Decision", "harbour", "lantern", "saffron", "granite"] {
        assert!(!text.contains(word), "`{word}` from a session was printed");
    }
}

/// An index of sessions 1 and 2, then one new session and one changed message.
fn published_and_changed() -> Lab {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let mut rows: Vec<_> = (0..30).map(|n| message(1, n)).collect();
    rows[20] = rows[20].replacen("Decision", "Correction", 1);
    lab.session(1, &rows);
    lab.session(3, &(0..30).map(|n| message(3, n)).collect::<Vec<_>>());
    lab
}

/// What an operator of 0.17.7 has after an interrupted first build: the old
/// checkpoint file, no published vectors, and one session that is newer.
fn interrupted_first_build() -> Lab {
    let mut lab = new_lab();
    lab.corpus(2, 30);
    lab.semantic().succeeded();
    let (known, manifest) = (lab.published(), lab.manifest());
    lab.only_legacy(&manifest, known.iter().map(|(id, r)| (id, &r.text_hash)));
    lab.session(3, &(0..30).map(|n| message(3, n)).collect::<Vec<_>>());
    lab
}

// The preview.

#[test]
fn a_preview_counts_what_is_ready_and_why_the_rest_is_missing() {
    let lab = published_and_changed();
    let run = preview(&lab);
    assert_eq!(plan(&run, "passages"), 90);
    assert_eq!(plan(&run, "ready"), 59);
    assert_eq!(plan(&run, "missing_new"), 30);
    assert_eq!(plan(&run, "missing_changed"), 1);
    assert_eq!(plan(&run, "missing_other_embedder"), 0);
    assert_eq!(run.count("dense_missing"), 31);
    assert_eq!(
        missing(&run),
        [(session_id(1), 1), (session_id(3), 30)].into()
    );
    let new: usize = (0..30).map(|n| message(3, n).len()).sum();
    let changed = message(1, 20).len() + "Correction".len() - "Decision".len();
    let bytes = plan(&run, "missing_text_bytes");
    assert!(bytes >= (new + changed) as u64, "{bytes}");
    assert!(bytes < 2 * (new + changed) as u64, "{bytes}");
    says_nothing_private(&run);

    // The build then asks for exactly those passages.
    let run = lab.semantic().succeeded();
    assert_eq!(run.asked.len(), 31);
    assert_eq!(run.count("dense_missing"), 0);
    let run = preview(&lab);
    assert_eq!((plan(&run, "ready"), plan(&run, "passages")), (90, 90));
    assert!(missing(&run).is_empty());
}

#[test]
fn a_preview_reads_the_old_checkpoint_and_leaves_it_alone() {
    let lab = interrupted_first_build();
    let run = preview(&lab);
    assert_eq!((plan(&run, "ready"), plan(&run, "passages")), (60, 90));
    assert_eq!(missing(&run), [(session_id(3), 30)].into());
}

#[test]
fn a_preview_leaves_an_abandoned_build_alone() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.semantic().succeeded();
    lab.corpus(2, 30);
    let candidate = abandon_a_finished_candidate(&lab);
    let run = preview(&lab);
    assert_eq!((plan(&run, "ready"), plan(&run, "passages")), (60, 60));
    assert!(candidate.join("manifest.json").exists());
}

#[test]
fn a_preview_of_a_first_build_needs_no_index() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    let run = preview(&lab);
    assert_eq!((plan(&run, "ready"), plan(&run, "missing_new")), (0, 30));
}

/// The operator decides from this where private text would go.
#[test]
fn a_preview_names_the_destination_without_its_credentials() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    let address = lab.embedder.address;
    fs::write(
        lab.home.join("embedder.toml"),
        format!(
            "[embedder]\nbackend = \"cloud\"\n[embedder.cloud]\nurl = \"http://someone:pass%40word@{address}/v1/embeddings?key=querysecret\"\nmodel = \"test-model\"\ndimension = {DIM}\napi_key_env = \"AICX_TEST_KEY_THAT_IS_NOT_SET\"\n"
        ),
    )
    .unwrap();
    for args in [&PREVIEW[..], &PREVIEW[..3]] {
        let output = lab.command(args).output().unwrap();
        assert!(output.status.success(), "a preview needs no key");
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(&address.to_string()), "{text}");
        assert!(text.contains("test-model"), "{text}");
        for secret in ["someone", "pass%40word", "pass@word", "querysecret"] {
            assert!(!text.contains(secret), "part of the address was printed");
        }
    }
    let run = preview(&lab);
    let shown = &run.report["semantic_preview"];
    assert_eq!(shown["model"], "test-model");
    assert_eq!(shown["dimension"], DIM);
    assert!(
        shown["destination"]
            .as_str()
            .unwrap()
            .contains(&address.to_string())
    );
    assert!(plan(&run, "bytes_required") > RESERVE);
    assert!(plan(&run, "bytes_available") > 0);
}

/// The number shown before must be the number the build then insists on.
#[cfg(target_os = "macos")]
#[test]
fn a_preview_asks_for_the_same_space_as_the_build() {
    let volume = Volume::new(1500);
    let mut lab = Lab::inside(&volume.mount, env!("CARGO_BIN_EXE_aicx"), 4096);
    lab.corpus(4, 200);
    volume.set_free(RESERVE + 300 * MIB);
    lab.run(&ORDINARY).succeeded();
    volume.set_free(RESERVE + 2 * MIB);
    let free = free_bytes(&volume.mount);
    let run = preview(&lab);
    let shown = plan(&run, "bytes_required");
    assert!(plan(&run, "bytes_available").abs_diff(free) < MIB);
    assert!(shown > free);
    let (needed, _) = lab.semantic().refused().refusal();
    assert!(
        shown.abs_diff(needed) < MIB,
        "{shown} shown, {needed} asked"
    );
}

// Only ready vectors.

#[test]
fn ready_only_publishes_the_old_checkpoint_and_lists_the_rest() {
    let lab = interrupted_first_build();
    let run = offline(&lab, &READY_ONLY).succeeded();
    assert_eq!(run.count("dense_docs"), 60);
    assert_eq!(run.count("dense_reused"), 60);
    assert_eq!(run.count("dense_embedded"), 0);
    assert_eq!(run.count("lexical_docs"), 3);
    assert_eq!(missing(&run), [(session_id(3), 30)].into());
    assert_eq!(run.report["embedding_paused"], true);
    says_nothing_private(&run);
    assert_eq!(published_hashes(&lab).len(), 60);

    // Words of the missing session are found, vectors serve the others.
    let found = lab.search("harbour");
    assert!(!found.is_empty());
    let found = lab.search("session 3");
    let text = serde_json::to_string(&found).unwrap();
    assert!(text.contains(&session_id(3)), "{text}");
}

#[test]
fn ready_only_needs_no_key_for_the_embedder() {
    let lab = interrupted_first_build();
    let config = lab.home.join("embedder.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(
        &config,
        text + "api_key_env = \"AICX_TEST_KEY_THAT_IS_NOT_SET\"\n",
    )
    .unwrap();
    let run = offline(&lab, &READY_ONLY).succeeded();
    assert_eq!(run.count("dense_docs"), 60);
}

/// The choice has to outlive the command. Otherwise the next scheduled run
/// sends exactly what the operator has just kept at home.
#[test]
fn nothing_is_sent_after_ready_only_until_someone_asks_for_it() {
    let mut lab = published_and_changed();
    let run = offline(&lab, &READY_ONLY).succeeded();
    assert_eq!(run.count("dense_missing"), 31);
    for args in [&ORDINARY[..], &SCHEDULED[..], &READY_ONLY[..]] {
        offline(&lab, args).succeeded();
    }
    assert_eq!(published_hashes(&lab).len(), 59);

    // New text is indexed for words, still without a request.
    for (n, args) in [
        (4, &ORDINARY[..]),
        (5, &SCHEDULED[..]),
        (6, &READY_ONLY[..]),
    ] {
        lab.session(n, &[message(n, 0)]);
        offline(&lab, args).succeeded();
        let text = serde_json::to_string(&lab.search(&message(n, 0))).unwrap();
        assert!(text.contains(&session_id(n)), "{args:?}: {text}");
    }
    assert_eq!(published_hashes(&lab).len(), 59);
    let run = offline(&lab, &ORDINARY).succeeded();
    assert_eq!(run.report["embedding_paused"], true);
    let run = offline(&lab, &ORDINARY).succeeded();
    assert_eq!(run.count("dense_missing"), 34);

    // Rebuilding everything is not a request to send anything either.
    offline(&lab, &["index", "--full-rescan", "--json"]).succeeded();
    assert_eq!(published_hashes(&lab).len(), 59);

    // The sources have not changed. The command still has work to do.
    let run = lab.semantic().succeeded();
    assert_eq!(run.asked.len(), 34);
    assert_eq!(run.report["embedding_paused"], false);
    assert_eq!(published_hashes(&lab).len(), 93);
    lab.session(7, &[message(7, 0)]);
    assert_eq!(lab.run(&SCHEDULED).succeeded().asked.len(), 1);
}

#[test]
fn a_paused_index_says_so_in_the_preview_and_in_doctor() {
    let lab = interrupted_first_build();
    assert_eq!(preview(&lab).report["embedding_paused"], false);
    offline(&lab, &READY_ONLY).succeeded();
    assert_eq!(preview(&lab).report["embedding_paused"], true);
    let doctor = |lab: &Lab| {
        let output = lab.command(&["doctor"]).output().unwrap();
        String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr)
    };
    let text = doctor(&lab);
    assert!(text.contains("aicx index --semantic"), "{text}");
    assert!(text.contains("paused"), "{text}");
    lab.semantic().succeeded();
    let text = doctor(&lab);
    assert!(!text.contains("paused"), "{text}");
}

/// Vectors of a source that is away now must survive a build without it.
#[test]
fn ready_only_keeps_vectors_of_a_missing_source() {
    let lab = published_and_changed();
    let path = lab.session_path(2);
    fs::rename(&path, path.with_extension("away")).unwrap();
    offline(&lab, &READY_ONLY).succeeded();
    fs::rename(path.with_extension("away"), &path).unwrap();
    let run = offline(&lab, &READY_ONLY).succeeded();
    assert_eq!(
        missing(&run),
        [(session_id(1), 1), (session_id(3), 30)].into()
    );
    assert_eq!(published_hashes(&lab).len(), 59);
}

/// A finished partial candidate must never be adopted as the complete index.
#[test]
fn a_killed_ready_only_run_does_not_pass_for_a_complete_one() {
    let mut dice = Dice(0x51ab_90c7);
    for _ in 0..6 {
        let lab = interrupted_first_build();
        let mut child = start(&lab, &READY_ONLY);
        std::thread::sleep(std::time::Duration::from_millis(dice.below(400) as u64));
        let _ = child.kill();
        child.wait().unwrap();
        let run = lab.semantic().succeeded();
        assert_eq!(run.asked.len(), 30);
        assert_eq!(published_hashes(&lab).len(), 90);
    }
}

#[test]
fn ready_only_without_any_ready_vector_is_refused() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.run(&ORDINARY).succeeded();
    let current = lab.current();
    let run = offline(&lab, &READY_ONLY).refused();
    assert!(run.stderr.contains("no ready vectors"), "{}", run.stderr);
    assert_eq!(lab.current(), current);
}

// Another embedder.

type Change = (&'static str, fn(&mut Lab));
const CHANGES: [Change; 3] = [
    ("model", |lab| lab.configure("other-model", "v1", DIM, 2)),
    ("address", |lab| lab.configure("test-model", "v2", DIM, 2)),
    ("dimension", |lab| {
        lab.configure("test-model", "v1", 2 * DIM, 2)
    }),
];

#[test]
fn another_embedder_stops_every_run_and_names_the_difference() {
    for (what, change) in CHANGES {
        let mut lab = new_lab();
        lab.corpus(2, 30);
        lab.semantic().succeeded();
        let (current, before) = (lab.current(), lab.published());
        change(&mut lab);
        for args in [&SEMANTIC[..], &READY_ONLY[..]] {
            let run = offline(&lab, args).refused();
            assert!(run.stderr.contains(what), "{what}: {}", run.stderr);
            assert!(run.stderr.contains("--re-embed"), "{}", run.stderr);
        }
        assert_eq!(lab.current(), current, "{what}");
        assert_eq!(lab.published(), before, "{what}");

        let run = preview(&lab);
        assert_eq!(plan(&run, "ready"), 0, "{what}");
        assert_eq!(plan(&run, "missing_other_embedder"), 60, "{what}");

        let run = lab.re_embed().succeeded();
        assert_eq!(run.asked.len(), 60, "{what}");
        assert!(offline(&lab, &SEMANTIC).succeeded().asked.is_empty());
    }
}

/// The same promise before anything was published.
#[test]
fn an_old_checkpoint_of_another_embedder_stops_the_run_too() {
    for (what, change) in CHANGES {
        let mut lab = interrupted_first_build();
        let legacy = {
            let dir = lab.hybrid().join("dense-checkpoints");
            entries(&dir).remove(0)
        };
        let original = fs::read(&legacy).unwrap();
        change(&mut lab);
        for args in [&SEMANTIC[..], &READY_ONLY[..]] {
            let run = offline(&lab, args).refused();
            assert!(run.stderr.contains(what), "{what}: {}", run.stderr);
        }
        preview(&lab);
        assert!(fs::read(&legacy).unwrap() == original, "{what}");
        assert_eq!(lab.re_embed().succeeded().asked.len(), 90, "{what}");
        assert!(fs::read(&legacy).unwrap() == original, "{what}");
    }
}

/// Somebody used a local server for a while and changed to another address.
/// Vectors of the present address are there, so nothing is mixed up.
#[test]
fn an_older_checkpoint_beside_the_matching_one_does_not_matter() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.configure("test-model", "v2", DIM, 2);
    lab.semantic().succeeded();
    let (known, manifest) = (lab.published(), lab.manifest());
    let other = lab.only_legacy(&manifest, known.iter().map(|(id, r)| (id, &r.text_hash)));
    let kept = lab.home.join("kept.ndjson");
    fs::copy(&other, &kept).unwrap();

    lab.corpus(2, 30);
    lab.configure("test-model", "v1", DIM, 2);
    lab.re_embed().succeeded();
    let (known, manifest) = (lab.published(), lab.manifest());
    let ours = lab.only_legacy(&manifest, known.iter().map(|(id, r)| (id, &r.text_hash)));
    assert_ne!(ours, other);
    fs::copy(&kept, &other).unwrap();
    lab.session(3, &[message(3, 0)]);

    let run = preview(&lab);
    assert_eq!((plan(&run, "ready"), plan(&run, "missing_new")), (60, 1));
    assert_eq!(plan(&run, "missing_other_embedder"), 0);
    let run = offline(&lab, &READY_ONLY).succeeded();
    assert_eq!(run.count("dense_docs"), 60);
    assert!(!ours.exists(), "the published copy still takes space");
    assert!(fs::read(&kept).unwrap() == fs::read(&other).unwrap());
    assert_eq!(lab.semantic().succeeded().asked.len(), 1);
}

/// An interrupted change of the embedder keeps what was already paid for.
#[test]
fn an_agreed_change_resumes_where_it_stopped() {
    let mut lab = new_lab();
    lab.corpus(1, 30);
    lab.semantic().succeeded();
    lab.configure("other-model", "v1", DIM, 2);
    lab.embedder.on_call(|call, _| match call {
        0..=4 => Reply::Vectors,
        _ => Reply::Fail,
    });
    lab.re_embed().refused();
    lab.embedder.answer_everything();
    assert_eq!(lab.re_embed().succeeded().asked.len(), 20);
}
