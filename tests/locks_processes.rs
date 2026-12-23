// App-only integration surface. POSIX record locks belong to a process, so
// what the lock keeps out is only visible from a second one.
#![cfg(all(feature = "app", unix))]

//! `aicx::locks` between threads of this process and another process.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use aicx::locks::{
    LockHandle, acquire_exclusive_with_timeout, acquire_shared_with_timeout, release,
};
use std::{
    fs,
    io::{BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const PATH: &str = "AICX_TEST_LOCK_PATH";
const MODE: &str = "AICX_TEST_LOCK_MODE";
const NOW: Duration = Duration::ZERO;
const PATIENT: Duration = Duration::from_secs(20);
/// Long enough for a waiter to start waiting.
const A_MOMENT: Duration = Duration::from_millis(300);

type Acquire = fn(&Path, Duration) -> anyhow::Result<LockHandle>;
const SHARED: Acquire = |path, timeout| acquire_shared_with_timeout(path, timeout);
const EXCLUSIVE: Acquire = |path, timeout| acquire_exclusive_with_timeout(path, timeout);

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("aicx-locks-{}-{name}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn lock(&self) -> PathBuf {
        self.0.join("index.lock")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The other process. Does nothing in a normal test run.
#[test]
fn other_process() {
    let Some(path) = std::env::var_os(PATH) else {
        return;
    };
    let acquire = match std::env::var(MODE).as_deref() {
        Ok("shared") => SHARED,
        _ => EXCLUSIVE,
    };
    let lock = acquire(Path::new(&path), NOW);
    println!("\n{}", if lock.is_ok() { "granted" } else { "refused" });
    // Hold it until the parent closes the pipe.
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
}

struct Other(Child);

impl Other {
    /// Ask from another process, without waiting. `None` when refused.
    fn asks(path: &Path, mode: &str) -> Option<Self> {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "other_process", "--nocapture"])
            .env(PATH, path)
            .env(MODE, mode)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let answer = lines
            .by_ref()
            .map(Result::unwrap)
            .find(|line| line == "granted" || line == "refused")
            .expect("an answer from the other process");
        // Keep draining, or the child's last words would hit a closed pipe.
        thread::spawn(move || lines.for_each(drop));
        let other = Self(child);
        (answer == "granted").then_some(other)
    }
}

impl Drop for Other {
    fn drop(&mut self) {
        drop(self.0.stdin.take());
        let _ = self.0.wait();
    }
}

fn granted_elsewhere(path: &Path, mode: &str) -> bool {
    Other::asks(path, mode).is_some()
}

/// Closing any handle to a file drops the process's record locks on it, so the
/// first of two readers to finish used to let foreign writers in.
#[test]
fn other_processes_stay_out_until_the_last_reader_leaves() {
    let dir = Dir::new("readers");
    let path = dir.lock();
    let first = SHARED(&path, NOW).unwrap();
    let second = SHARED(&path, NOW).unwrap();
    release(first);
    assert!(!granted_elsewhere(&path, "exclusive"), "one reader is left");
    assert!(granted_elsewhere(&path, "shared"), "readers share");
    // A newcomer keeps it when the older reader goes.
    let third = SHARED(&path, NOW).unwrap();
    release(second);
    assert!(!granted_elsewhere(&path, "exclusive"), "the newcomer reads");
    release(third);
    assert!(granted_elsewhere(&path, "exclusive"), "nobody is left");
}

#[test]
fn a_refused_local_owner_does_not_free_the_lock() {
    let dir = Dir::new("refused");
    let path = dir.lock();
    for held in [EXCLUSIVE, SHARED] {
        let owner = held(&path, NOW).unwrap();
        assert!(EXCLUSIVE(&path, NOW).is_err());
        assert!(EXCLUSIVE(&path, Duration::from_millis(60)).is_err());
        assert!(!granted_elsewhere(&path, "exclusive"), "still held");
        release(owner);
        assert!(granted_elsewhere(&path, "exclusive"), "released");
    }
}

/// Every way to fail gives back the reservation inside this process, too.
#[test]
fn a_failed_acquisition_leaves_nothing_behind() {
    let dir = Dir::new("failed");
    let path = dir.lock();
    let usable = |what: &str| {
        for acquire in [SHARED, EXCLUSIVE] {
            let lock = acquire(&path, NOW);
            assert!(lock.is_ok(), "{what}: {:?}", lock.err());
        }
        assert!(granted_elsewhere(&path, "exclusive"), "{what}");
    };
    for timeout in [NOW, Duration::from_millis(60)] {
        for acquire in [SHARED, EXCLUSIVE] {
            let other = Other::asks(&path, "exclusive").expect("the lock is free");
            assert!(acquire(&path, timeout).is_err(), "{timeout:?}");
            drop(other);
            usable("after another process held it");
        }
    }

    // Someone already queued behind the one that gives up gets the lock.
    for gives_up in [SHARED, EXCLUSIVE] {
        let other = Other::asks(&path, "exclusive").expect("the lock is free");
        let first = {
            let path = path.clone();
            thread::spawn(move || gives_up(&path, A_MOMENT * 2).is_err())
        };
        thread::sleep(A_MOMENT);
        let queued = {
            let path = path.clone();
            thread::spawn(move || EXCLUSIVE(&path, PATIENT).map(release))
        };
        assert!(first.join().unwrap(), "the other process has it");
        drop(other);
        queued.join().unwrap().expect("the queue moves on");
    }

    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    for acquire in [SHARED, EXCLUSIVE] {
        let error = acquire(&path, NOW).unwrap_err().to_string();
        assert!(error.contains("open lock file"), "{error}");
    }
    fs::remove_dir(&path).unwrap();
    usable("after the file could not be opened");

    // The lock is taken first, then the holder record beside it is written.
    let holder = dir.0.join("index.lock.holder");
    fs::create_dir(&holder).unwrap();
    let error = EXCLUSIVE(&path, NOW).unwrap_err().to_string();
    assert!(error.contains("holder"), "{error}");
    assert!(granted_elsewhere(&path, "shared"), "the lock was kept");
    fs::remove_dir(&holder).unwrap();
    usable("after the holder record could not be written");
}

#[test]
fn waiting_readers_and_writers_get_their_turn() {
    let dir = Dir::new("turns");
    let path = dir.lock();
    let other = Other::asks(&path, "exclusive").expect("the lock is free");
    let (sender, owners) = mpsc::channel();
    let wait = |acquire: Acquire| {
        let (path, sender) = (path.clone(), sender.clone());
        thread::spawn(move || sender.send(acquire(&path, PATIENT)).unwrap());
        thread::sleep(A_MOMENT);
    };
    // The second reader waits for the first, which waits for the other process.
    wait(SHARED);
    wait(SHARED);
    let asked = Instant::now();
    assert!(SHARED(&path, NOW).is_err(), "no lock to share yet");
    assert!(asked.elapsed() < Duration::from_secs(1), "zero means now");
    assert!(owners.try_recv().is_err(), "the other process has it");
    drop(other);
    let mut readers: Vec<_> = (0..2)
        .map(|_| owners.recv_timeout(PATIENT).unwrap().unwrap())
        .collect();

    wait(EXCLUSIVE);
    release(readers.pop().unwrap());
    thread::sleep(A_MOMENT);
    assert!(owners.try_recv().is_err(), "a reader is left");
    assert!(!granted_elsewhere(&path, "exclusive"), "a reader is left");
    release(readers.pop().unwrap());
    let writer = owners.recv_timeout(PATIENT).unwrap().unwrap();
    assert!(!granted_elsewhere(&path, "shared"), "the writer has it");
    release(writer);
    assert!(granted_elsewhere(&path, "exclusive"), "released");
}
