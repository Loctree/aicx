//! A disposable AICX home, a local embedder and a small scratch volume.
//!
//! Every vector is a function of the text it stands for. A row that carries
//! the vector of another passage is therefore visible in the published index.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use aicx::source_index::{
    SOURCE_DENSE_CHECKPOINT_SCHEMA, SourceDenseCheckpointHeader, SourceDenseCheckpointRow,
    source_dense_checkpoint_path,
};
use aicx_retrieve::{DenseIndex, EmbedderFingerprint, Manifest, MmapDenseAdapter};
use serde_json::{Value, json};

pub const RESERVE: u64 = 1024 * 1024 * 1024;
pub const MIB: u64 = 1024 * 1024;

pub fn vector_for(text_hash: &blake3::Hash, dim: usize) -> Vec<f32> {
    let mut bytes = vec![0u8; dim * 4];
    blake3::Hasher::new()
        .update(text_hash.as_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    let scale = (dim as f32).sqrt();
    bytes
        .chunks_exact(4)
        .map(|b| {
            let unit = u32::from_le_bytes(b.try_into().unwrap()) as f32 / u32::MAX as f32;
            (unit * 2.0 - 1.0) / scale
        })
        .collect()
}

pub enum Reply {
    Vectors,
    Fail,
    HangUp,
}

type Hook = Box<dyn FnMut(usize, &[String]) -> Reply + Send>;

#[derive(Default)]
struct Shared {
    dim: AtomicUsize,
    calls: AtomicUsize,
    /// Every accepted socket, also one that never sends a request.
    connections: AtomicUsize,
    barriers: AtomicUsize,
    inputs: Mutex<Vec<String>>,
    hook: Mutex<Option<Hook>>,
    stop: AtomicBool,
}

pub struct Embedder {
    pub address: SocketAddr,
    shared: Arc<Shared>,
    server: Option<JoinHandle<()>>,
}

impl Embedder {
    fn start(dim: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let shared = Arc::new(Shared::default());
        shared.dim.store(dim, Ordering::SeqCst);
        let state = shared.clone();
        let server = std::thread::spawn(move || {
            for stream in listener.incoming() {
                if state.stop.load(Ordering::SeqCst) {
                    break;
                }
                // A killed client closes its socket. That is not our failure.
                if let Ok(stream) = stream {
                    state.connections.fetch_add(1, Ordering::SeqCst);
                    let _ = answer(stream, &state);
                }
            }
        });
        Self {
            address,
            shared,
            server: Some(server),
        }
    }

    /// Called with the zero-based request number, before the reply is sent.
    pub fn on_call(&self, hook: impl FnMut(usize, &[String]) -> Reply + Send + 'static) {
        self.shared.calls.store(0, Ordering::SeqCst);
        *self.shared.hook.lock().unwrap() = Some(Box::new(hook));
    }

    pub fn answer_everything(&self) {
        *self.shared.hook.lock().unwrap() = None;
    }

    /// Connections since the last call. Sockets are accepted in order, so our
    /// own last one proves that all earlier ones have been counted.
    pub fn take_connections(&self) -> usize {
        let before = self.shared.barriers.load(Ordering::SeqCst);
        let mut stream = TcpStream::connect(self.address).unwrap();
        stream.write_all(b"BARRIER\r\n\r\n").unwrap();
        drop(stream);
        wait_until("the barrier", || {
            self.shared.barriers.load(Ordering::SeqCst) > before
        });
        self.shared.connections.swap(0, Ordering::SeqCst)
    }

    pub fn take_inputs(&self) -> Vec<String> {
        std::mem::take(&mut self.shared.inputs.lock().unwrap())
    }
}

impl Drop for Embedder {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.address);
        if let Some(server) = self.server.take() {
            let _ = server.join();
        }
    }
}

fn answer(stream: TcpStream, state: &Shared) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut length = 0;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if line == "BARRIER\r\n" {
            state.connections.fetch_sub(1, Ordering::SeqCst);
            state.barriers.fetch_add(1, Ordering::SeqCst);
            return Ok(());
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = value.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    let request: Value = serde_json::from_slice(&body)?;
    let texts: Vec<String> = request["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|text| text.as_str().map(str::to_owned))
        .collect();
    state.inputs.lock().unwrap().extend(texts.iter().cloned());
    let call = state.calls.fetch_add(1, Ordering::SeqCst);
    let reply = match state.hook.lock().unwrap().as_mut() {
        Some(hook) => hook(call, &texts),
        None => Reply::Vectors,
    };
    let mut writer = BufWriter::new(stream);
    match reply {
        Reply::HangUp => return Ok(()),
        Reply::Fail => writer.write_all(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )?,
        Reply::Vectors => {
            #[derive(serde::Serialize)]
            struct Entry {
                embedding: Vec<f32>,
            }
            #[derive(serde::Serialize)]
            struct Response {
                data: Vec<Entry>,
            }
            let dim = state.dim.load(Ordering::SeqCst);
            let body = serde_json::to_vec(&Response {
                data: texts
                    .iter()
                    .map(|text| Entry {
                        embedding: vector_for(&blake3::hash(text.as_bytes()), dim),
                    })
                    .collect(),
            })?;
            write!(
                writer,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            )?;
            writer.write_all(&body)?;
        }
    }
    writer.flush()
}

#[derive(Debug)]
pub struct Run {
    pub ok: bool,
    pub report: Value,
    pub stderr: String,
    /// Exact texts sent to the embedder during this run, sorted.
    pub asked: Vec<String>,
}

impl Run {
    pub fn count(&self, field: &str) -> u64 {
        self.report[field]
            .as_u64()
            .unwrap_or_else(|| panic!("no {field} in {}\n{}", self.report, self.stderr))
    }

    #[track_caller]
    pub fn succeeded(self) -> Self {
        assert!(self.ok, "index run failed: {}", self.stderr);
        self
    }

    #[track_caller]
    pub fn refused(self) -> Self {
        assert!(!self.ok, "index run was expected to fail: {}", self.report);
        self
    }

    /// Bytes named by a refusal: needed including the reserve, then available.
    #[track_caller]
    pub fn refusal(&self) -> (u64, u64) {
        let number = |label: &str| {
            let at = self
                .stderr
                .find(label)
                .unwrap_or_else(|| panic!("no `{label}` in: {}", self.stderr));
            self.stderr[at + label.len()..]
                .split_whitespace()
                .next()
                .and_then(|word| word.parse().ok())
                .unwrap_or_else(|| panic!("no number after `{label}`: {}", self.stderr))
        };
        (number("need "), number("available "))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PublishedRow {
    pub text_hash: String,
    pub vector: Vec<f32>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct CheckpointRow {
    pub segment: PathBuf,
    pub offset: usize,
    pub key: String,
}

pub struct Lab {
    pub home: PathBuf,
    pub embedder: Embedder,
    binary: PathBuf,
    dim: usize,
    catalog: Vec<(usize, PathBuf)>,
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

pub fn unique(prefix: &str) -> String {
    format!(
        "{prefix}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    )
}

impl Lab {
    pub fn new(binary: &str, dim: usize) -> Self {
        Self::inside(&std::env::temp_dir(), binary, dim)
    }

    pub fn inside(parent: &Path, binary: &str, dim: usize) -> Self {
        let home = parent.join(unique("aicx-disk"));
        fs::create_dir_all(home.join("catalog")).unwrap();
        let mut lab = Self {
            home: home.canonicalize().unwrap(),
            embedder: Embedder::start(dim),
            binary: binary.into(),
            dim,
            catalog: Vec::new(),
        };
        lab.configure("test-model", "v1", dim, 2);
        lab
    }

    pub fn configure(&mut self, model: &str, endpoint: &str, dim: usize, batch: usize) {
        self.dim = dim;
        self.embedder.shared.dim.store(dim, Ordering::SeqCst);
        fs::write(
            self.home.join("embedder.toml"),
            format!(
                "[embedder]\nbackend = \"cloud\"\n[embedder.cloud]\nurl = \"http://{}/{endpoint}/embeddings\"\nmodel = \"{model}\"\ndimension = {dim}\nbatch_size = {batch}\ntimeout_secs = 120\n",
                self.embedder.address
            ),
        )
        .unwrap();
    }

    /// Continue in the same home with another build of the command.
    pub fn use_binary(&mut self, binary: &str) {
        self.binary = binary.into();
    }

    pub fn session_path(&self, n: usize) -> PathBuf {
        self.home.join(format!("{}.jsonl", session_id(n)))
    }

    /// Replace one invented session. Long sessions give one passage a message.
    pub fn session(&mut self, n: usize, messages: &[String]) {
        let sid = session_id(n);
        let cwd = env!("CARGO_MANIFEST_DIR");
        let path = self.session_path(n);
        let mut out = BufWriter::new(fs::File::create(&path).unwrap());
        let start = "2026-10-01T10:00:00Z";
        for row in [
            json!({"timestamp":start,"type":"session_meta","payload":{"id":sid,"cwd":cwd,"timestamp":start}}),
            json!({"timestamp":start,"type":"turn_context","payload":{"turn_id":"t1","cwd":cwd}}),
        ] {
            writeln!(out, "{row}").unwrap();
        }
        for (i, message) in messages.iter().enumerate() {
            let stamp = format!(
                "2026-10-01T{:02}:{:02}:{:02}Z",
                10 + i / 3600,
                i / 60 % 60,
                i % 60
            );
            let kind = if i % 2 == 0 {
                "user_message"
            } else {
                "agent_message"
            };
            let row = json!({"timestamp":stamp,"type":"event_msg","payload":{"type":kind,"message":message}});
            writeln!(out, "{row}").unwrap();
        }
        out.flush().unwrap();
        self.catalog.retain(|(known, _)| *known != n);
        self.catalog.push((n, path));
        self.write_catalog();
    }

    /// `sessions` long sessions of `messages` messages, one passage each.
    pub fn corpus(&mut self, sessions: usize, messages: usize) {
        for n in 1..=sessions {
            let rows: Vec<_> = (0..messages).map(|m| message(n, m)).collect();
            self.session(n, &rows);
        }
    }

    pub fn forget_session(&mut self, n: usize) {
        self.catalog.retain(|(known, _)| *known != n);
        self.write_catalog();
    }

    fn write_catalog(&self) {
        let rows: String = self
            .catalog
            .iter()
            .map(|(n, path)| {
                let row = json!({"schema":"aicx.catalog.session.v1","agent":"codex",
                    "session_id":session_id(*n),"source_path":path,"project":"loctree/aicx",
                    "cwd":env!("CARGO_MANIFEST_DIR"),"date":"2026-10-01"});
                format!("{row}\n")
            })
            .collect();
        fs::write(self.home.join("catalog/sessions.jsonl"), rows).unwrap();
    }

    /// The child sees none of the caller's settings, sessions or index.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(&self.binary);
        command.args(args).env_clear();
        for key in ["PATH", "TMPDIR", "LLVM_PROFILE_FILE"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        command
            .env("HOME", &self.home)
            .env("AICX_HOME", &self.home)
            .env("AICX_EMBEDDER_CONFIG", self.home.join("embedder.toml"))
            .env("AICX_EMBEDDER_BACKEND", "cloud")
            .env("AICX_NO_MUTATION_WARN", "1")
            .stdin(Stdio::null());
        command
    }

    pub fn run(&self, args: &[&str]) -> Run {
        self.embedder.take_inputs();
        let output = self.command(args).output().unwrap();
        let mut asked = self.embedder.take_inputs();
        asked.sort();
        Run {
            ok: output.status.success(),
            report: serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            asked,
        }
    }

    pub fn semantic(&self) -> Run {
        self.run(&["index", "--semantic", "--json"])
    }

    /// Rebuild even if CURRENT already describes these sources.
    pub fn semantic_rescan(&self) -> Run {
        self.run(&["index", "--semantic", "--full-rescan", "--json"])
    }

    /// Agree to pay for every vector again after a change of the embedder.
    pub fn re_embed(&self) -> Run {
        self.run(&[
            "index",
            "--semantic",
            "--re-embed",
            "--full-rescan",
            "--json",
        ])
    }

    pub fn hybrid(&self) -> PathBuf {
        self.home.join("indexed/_all/hybrid")
    }

    pub fn current(&self) -> Option<String> {
        fs::read_to_string(self.hybrid().join("CURRENT"))
            .ok()
            .map(|name| name.trim().to_owned())
    }

    pub fn generation(&self) -> PathBuf {
        self.hybrid()
            .join("generations")
            .join(self.current().expect("published generation"))
    }

    pub fn generations(&self) -> Vec<PathBuf> {
        entries(&self.hybrid().join("generations"))
    }

    pub fn manifest(&self) -> Manifest {
        Manifest::read_from_path(&self.generation().join("manifest.json")).unwrap()
    }

    pub fn dense(&self) -> MmapDenseAdapter {
        self.manifest()
            .open_dense_payload(&self.generation())
            .unwrap()
    }

    /// Every published row, checked against the vector its text must have.
    #[track_caller]
    pub fn published(&self) -> BTreeMap<String, PublishedRow> {
        let dense = self.dense();
        let rows: BTreeMap<_, _> = (0..dense.count())
            .map(|row| {
                let (id, _, hash) = dense.semantic_row_identity(row).unwrap().unwrap();
                let vector = dense.read_embedding(row).unwrap();
                assert_eq!(
                    vector,
                    vector_for(&hash, vector.len()),
                    "{id} was published with the vector of another text"
                );
                let text_hash = hash.to_hex().to_string();
                (id, PublishedRow { text_hash, vector })
            })
            .collect();
        assert_eq!(rows.len(), dense.count(), "duplicate passage identity");
        rows
    }

    pub fn checkpoint_dir(&self) -> PathBuf {
        self.hybrid().join("dense-checkpoints")
    }

    /// Complete checkpoint records, in segment and append order.
    pub fn checkpoint_rows(&self) -> Vec<CheckpointRow> {
        let width = 64 + self.dim * 4;
        let mut rows = Vec::new();
        for namespace in entries(&self.checkpoint_dir()) {
            if namespace.extension().is_some_and(|ext| ext == "bin-v2") {
                for segment in entries(&namespace) {
                    if segment.extension().is_some_and(|ext| ext == "seg") {
                        let bytes = fs::read(&segment).unwrap();
                        for (index, record) in bytes.chunks_exact(width).enumerate() {
                            let key = blake3::Hash::from_bytes(record[..32].try_into().unwrap());
                            rows.push(CheckpointRow {
                                segment: segment.clone(),
                                offset: index * width,
                                key: key.to_hex().to_string(),
                            });
                        }
                    }
                }
            }
        }
        rows
    }

    pub fn legacy_header(manifest: &Manifest) -> SourceDenseCheckpointHeader {
        SourceDenseCheckpointHeader {
            schema: SOURCE_DENSE_CHECKPOINT_SCHEMA.into(),
            input_contract: manifest.semantic_input_contract.clone().unwrap(),
            embedder_model: manifest.embedder_model.clone(),
            embedder_url_hash: manifest.embedder_url_hash.clone(),
            dimension: manifest.embedder_dim,
            distance: manifest.embedder_distance.clone(),
        }
    }

    pub fn legacy_path(&self, manifest: &Manifest) -> PathBuf {
        source_dense_checkpoint_path(
            &self.hybrid(),
            manifest.semantic_input_contract.as_ref().unwrap(),
            &EmbedderFingerprint {
                model: manifest.embedder_model.clone(),
                url_hash: manifest.embedder_url_hash.clone(),
                dim: manifest.embedder_dim,
                distance: manifest.embedder_distance.clone(),
            },
        )
    }

    /// Leave only an old-format checkpoint with these rows. The index, the
    /// parse ledger and all binary rows are gone, the sources remain.
    pub fn only_legacy<'a>(
        &self,
        manifest: &Manifest,
        rows: impl IntoIterator<Item = (&'a String, &'a String)>,
    ) -> PathBuf {
        let path = self.legacy_path(manifest);
        fs::remove_dir_all(self.home.join("indexed")).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut out = BufWriter::new(fs::File::create(&path).unwrap());
        serde_json::to_writer(&mut out, &Self::legacy_header(manifest)).unwrap();
        out.write_all(b"\n").unwrap();
        for (id, hash) in rows {
            out.write_all(&legacy_line(id, hash, manifest.embedder_dim))
                .unwrap();
        }
        out.flush().unwrap();
        path
    }

    /// Ranked search answers without fields that name a build or a clock.
    #[track_caller]
    pub fn search(&self, query: &str) -> Vec<Value> {
        let run = self.run(&["search", query, "--json"]).succeeded();
        assert_eq!(
            run.report["oracle_status"]["retrieval"]["executed_path"], "hybrid_fusion",
            "vectors were not used: {}",
            run.report
        );
        run.report["items"].as_array().unwrap().clone()
    }
}

pub fn session_id(n: usize) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

const WORDS: [&str; 16] = [
    "harbour", "lantern", "meadow", "copper", "timber", "river", "saffron", "granite", "orchard",
    "willow", "compass", "thunder", "velvet", "marble", "canyon", "ember",
];

pub fn message(session: usize, n: usize) -> String {
    let digest = blake3::hash(format!("{session}/{n}").as_bytes());
    let words: Vec<_> = digest.as_bytes()[..20]
        .iter()
        .map(|byte| WORDS[usize::from(byte % 16)])
        .collect();
    format!("Decision {n} in session {session}: {}.", words.join(" "))
}

pub fn legacy_line(id: &str, hash: &str, dim: usize) -> Vec<u8> {
    let embedding = vector_for(&blake3::Hash::from_hex(hash).unwrap(), dim);
    let mut checksum = blake3::Hasher::new();
    checksum.update(id.as_bytes());
    checksum.update(&[0]);
    checksum.update(hash.as_bytes());
    checksum.update(&[0]);
    for component in &embedding {
        checksum.update(&component.to_le_bytes());
    }
    let mut line = serde_json::to_vec(&SourceDenseCheckpointRow {
        chunk_id: id.into(),
        content_hash_blake3: hash.into(),
        embedding,
        checksum_blake3: checksum.finalize().to_hex().to_string(),
    })
    .unwrap();
    line.push(b'\n');
    line
}

pub fn entries(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .collect();
    found.sort();
    found
}

#[track_caller]
pub fn wait_until(what: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !ready() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_micros(200));
    }
}

pub fn free_bytes(path: &Path) -> u64 {
    fs4::available_space(path).unwrap()
}

/// Sets the flag when it goes out of scope, also when a test fails. A scope
/// waits for its threads, so a watcher that never sees the flag would hang the
/// test and hide why it failed.
pub struct StopOnDrop<'a>(pub &'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Lowest free space seen while a closure runs.
pub fn lowest_free<T>(path: &Path, work: impl FnOnce() -> T) -> (T, u64) {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let sampler = scope.spawn(|| {
            let mut low = u64::MAX;
            while !done.load(Ordering::SeqCst) {
                low = low.min(free_bytes(path));
                std::thread::sleep(Duration::from_micros(500));
            }
            low
        });
        let stop = StopOnDrop(&done);
        let result = work();
        drop(stop);
        (result, sampler.join().unwrap())
    })
}

/// A sparse disk image, so that a test can really run out of space.
#[cfg(target_os = "macos")]
pub struct Volume {
    pub mount: PathBuf,
    image: PathBuf,
    device: String,
}

#[cfg(target_os = "macos")]
impl Volume {
    pub fn new(mebibytes: u64) -> Self {
        let name = unique("aicx-volume");
        let image = std::env::temp_dir().join(format!("{name}.sparseimage"));
        // Images cannot be mounted below every external volume.
        let mount = Path::new("/private/tmp").join(&name);
        fs::create_dir(&mount).unwrap();
        let mut volume = Self {
            mount,
            image,
            device: String::new(),
        };
        hdiutil(&[
            "create",
            "-quiet",
            "-size",
            &format!("{mebibytes}m"),
            "-fs",
            "APFS",
            "-type",
            "SPARSE",
            "-volname",
            &name,
            volume.image.to_str().unwrap(),
        ]);
        let attached = hdiutil(&[
            "attach",
            "-nobrowse",
            "-mountpoint",
            volume.mount.to_str().unwrap(),
            volume.image.to_str().unwrap(),
        ]);
        // The first line names the whole disk, the last one its volume.
        volume.device = attached
            .split_whitespace()
            .find(|word| word.starts_with("/dev/disk"))
            .expect("attached device")
            .into();
        // Spotlight and the file event log write to a new volume at any time,
        // which would take space from the index under test.
        fs::write(volume.mount.join(".metadata_never_index"), "").unwrap();
        fs::create_dir_all(volume.mount.join(".fseventsd")).unwrap();
        fs::write(volume.mount.join(".fseventsd/no_log"), "").unwrap();
        volume
    }

    /// Fill or release space until `free` bytes remain, give or take 128 KiB.
    pub fn set_free(&self, free: u64) {
        let ballast = self.mount.join("ballast");
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&ballast)
            .unwrap();
        // Each round measures what the round before it achieved, so the last
        // one only measures.
        const ROUNDS: usize = 40;
        for round in 0..=ROUNDS {
            let now = free_bytes(&self.mount);
            if now.abs_diff(free) <= 128 * 1024 {
                return;
            }
            if round == ROUNDS {
                panic!("could not leave {free} bytes free, have {now}");
            }
            let size = file.metadata().unwrap().len();
            if now > free {
                let block = vec![0x5a; MIB as usize];
                let mut left = now - free;
                while left > 0 {
                    let part = left.min(MIB);
                    file.write_all(&block[..part as usize]).unwrap();
                    left -= part;
                }
                // APFS allocates ahead of an appended file, even after it is
                // closed. Only a change of length returns the surplus.
                let size = file.metadata().unwrap().len();
                file.set_len(size + 1).unwrap();
                file.set_len(size).unwrap();
            } else {
                let give_back = free - now;
                assert!(give_back <= size, "volume is too small for this test");
                file.set_len(size - give_back).unwrap();
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn hdiutil(args: &[&str]) -> String {
    let output = Command::new("/usr/bin/hdiutil")
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "hdiutil {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[cfg(target_os = "macos")]
impl Drop for Volume {
    fn drop(&mut self) {
        let image = self.image.canonicalize().ok();
        for _ in 0..5 {
            if self.device.is_empty() {
                break;
            }
            let Ok(info) = Command::new("/usr/bin/hdiutil").arg("info").output() else {
                return;
            };
            if !info.status.success() {
                return;
            }
            let info = String::from_utf8_lossy(&info.stdout);
            let matching = info
                .split("================================================")
                .any(|entry| {
                    let path = entry.lines().find_map(|line| {
                        let (key, value) = line.split_once(':')?;
                        (key.trim() == "image-path").then(|| Path::new(value.trim()))
                    });
                    image.as_ref().is_some_and(|image| {
                        path.and_then(|path| path.canonicalize().ok()).as_ref() == Some(image)
                    }) && entry
                        .lines()
                        .any(|line| line.split_whitespace().next() == Some(self.device.as_str()))
                });
            if !matching {
                return;
            }
            let detached = Command::new("/usr/bin/hdiutil")
                .args(["detach", "-quiet", "-force"])
                .arg(&self.device)
                .status();
            if detached.is_ok_and(|status| status.success()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        let _ = fs::remove_file(&self.image);
        let _ = fs::remove_dir(&self.mount);
    }
}
