//! Interruptions, damage and scarce space around `aicx index --semantic`.
//! Each test drives the real command in its own home with invented sessions
//! and a local embedder. A vector is a function of its text, so
//! `Lab::published` fails if a passage carries the vector of another one.
#![cfg(all(unix, feature = "app", feature = "cloud-embedder"))]

#[path = "../semantic_disk_acceptance/lab.rs"]
mod lab;

mod candidates;
#[cfg(target_os = "macos")]
mod disk;
mod embedder;
mod old_formats;
mod ready_vectors;
mod segments;

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};

use lab::*;

const DIM: usize = 16;
const SEMANTIC: [&str; 3] = ["index", "--semantic", "--json"];

fn new_lab() -> Lab {
    Lab::new(env!("CARGO_BIN_EXE_aicx"), DIM)
}

fn hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex().to_string()
}

fn hashes<'a>(texts: impl IntoIterator<Item = &'a String>) -> BTreeSet<String> {
    texts.into_iter().map(|text| hash(text)).collect()
}

/// Text hashes of every published passage. Checks each vector on the way.
#[track_caller]
fn published_hashes(lab: &Lab) -> BTreeSet<String> {
    lab.published().into_values().map(|r| r.text_hash).collect()
}

fn start(lab: &Lab, args: &[&str]) -> Child {
    lab.command(args)
        // A program killed while it exits leaves a broken coverage profile.
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// A repeatable sequence, so that a failing seed can be run again.
struct Dice(u64);

impl Dice {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit as u64) as usize
    }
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

/// Leave a complete candidate that never became CURRENT. Needs a missing
/// vector, because the lock is taken at the first embedding request.
#[track_caller]
fn abandon_a_finished_candidate(lab: &Lab) -> PathBuf {
    let known = lab.generations();
    let held = block_pointer_switch(lab);
    let mut child = start(lab, &SEMANTIC);
    let mut found = None;
    wait_until("a complete candidate", || {
        found = lab
            .generations()
            .into_iter()
            .find(|dir| !known.contains(dir) && dir.join("manifest.json").exists());
        found.is_some()
    });
    child.kill().unwrap();
    child.wait().unwrap();
    drop(held.lock().unwrap().take());
    lab.embedder.answer_everything();
    found.unwrap()
}

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for path in entries(from) {
        let target = to.join(path.file_name().unwrap());
        if path.is_dir() {
            copy_tree(&path, &target);
        } else {
            fs::copy(&path, &target).unwrap();
        }
    }
}
