// App-only integration surface. The fixtures use Unix modes, symlinks and a
// desktop opener on PATH.
#![cfg(all(feature = "app", feature = "cloud-embedder", unix))]

//! Dashboard Setup against the real `aicx-mcp`: index builds, lock contention,
//! source counts and the five-step page. Each server gets its own home.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

const TOKEN: &str = "setup-master-token-that-stays-on-the-server";
/// A build of three tiny sessions takes about a second. Waiting on the
/// publication lock takes sixty, so this limit tells the two apart.
const BUILD_LIMIT: Duration = Duration::from_secs(40);
const LISTENING: &str = "aicx HTTP service running";
const LOCK: &str = "locks/index.lock";
const FAILURE: &str = "state/onboarding-index-error";
#[cfg(feature = "native-embedder")]
const LOCAL_MODEL: &str = "[embedder]\nbackend = \"gguf\"\n";

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        Self::named("")
    }

    fn named(suffix: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "aicx-setup-{}-{}{suffix}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["bin", "launches", "aicx"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let root = root.canonicalize().unwrap();
        let home = Self(root);
        let token = home.aicx().join("auth-token");
        fs::write(&token, TOKEN).unwrap();
        fs::set_permissions(token, fs::Permissions::from_mode(0o600)).unwrap();
        for name in ["osascript", "open", "xdg-open"] {
            let path = home.0.join("bin").join(name);
            let script = format!(
                "#!/bin/sh\ncat > '{}'/$$\n",
                home.0.join("launches").display()
            );
            fs::write(&path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        home
    }

    fn aicx(&self) -> PathBuf {
        self.0.join("aicx")
    }

    fn launches(&self) -> usize {
        fs::read_dir(self.0.join("launches")).unwrap().count()
    }

    fn claude(&self) -> PathBuf {
        self.0.join(".claude/projects/fixture")
    }

    fn sessions(&self, ids: std::ops::Range<u32>) {
        for id in ids {
            self.session(id, &format!("I want this wizard to ship, take {id}"));
        }
    }

    fn session(&self, id: u32, text: &str) {
        self.session_in(id, &[(&self.0, text)]);
    }

    /// One session whose turns name the directory each was written in.
    fn session_in(&self, id: u32, turns: &[(&Path, &str)]) {
        fs::create_dir_all(self.claude()).unwrap();
        let session = format!("{id:08x}-1111-4111-8111-111111111111");
        let turns = turns.iter().enumerate().map(|(n, (cwd, text))| {
            let turn = json!({
                "type": "user", "sessionId": session, "cwd": cwd, "uuid": format!("u{n}"),
                "timestamp": chrono::Utc::now().to_rfc3339(),
                "message": { "role": "user", "content": text },
            });
            format!("{turn}\n")
        });
        let path = self.claude().join(format!("{session}.jsonl"));
        fs::write(path, turns.collect::<String>()).unwrap();
    }

    /// What a dashboard build that failed at `when` leaves for the state.
    fn failed_build(&self, when: SystemTime) -> PathBuf {
        let marker = self.aicx().join(FAILURE);
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, "an earlier failure\n").unwrap();
        let file = fs::File::options().write(true).open(&marker).unwrap();
        file.set_modified(when).unwrap();
        marker
    }

    /// Everything Setup saves, with an embedder that answers on this machine.
    fn embedder(&self, address: SocketAddr) {
        fs::write(
            self.aicx().join("config.toml"),
            format!(
                "[embedder]\nbackend = \"cloud\"\n[embedder.cloud]\nurl = \"http://{address}/v1/embeddings\"\nmodel = \"test-model\"\ndimension = 2\n"
            ),
        )
        .unwrap();
    }

    fn command(&self, binary: &str) -> Command {
        let mut command = Command::new(binary);
        command
            .env("AICX_HOME", self.aicx())
            .env("HOME", &self.0)
            .env("AICX_SERVICE_UNIT", self.0.join("service"))
            .env("HF_HUB_OFFLINE", "1")
            .env("DISPLAY", ":fake")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.0.join("bin").display()),
            )
            .stdin(Stdio::null());
        for name in [
            "AICX_HTTP_AUTH_TOKEN",
            "AICX_ONBOARDING_NO_OPEN",
            "AICX_EMBEDDER_BACKEND",
            "AICX_EMBEDDER_PATH",
            "HF_HOME",
            "HF_HUB_CACHE",
            "HUGGINGFACE_HUB_CACHE",
            "XDG_CACHE_HOME",
            "CI",
            "SSH_CONNECTION",
            "SSH_TTY",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn cli(&self, args: &[&str]) -> Output {
        let output = self.command(env!("CARGO_BIN_EXE_aicx")).args(args).output();
        output.expect("run aicx")
    }

    /// Every file below the AICX home with its content, lock files aside.
    fn files(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut pending = vec![self.aicx()];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    pending.push(path);
                } else if path.extension().is_none_or(|ext| ext != "lock") {
                    // Closing any handle to a lock file would release a lock
                    // this process holds on it.
                    files.insert(path.clone(), fs::read(path).unwrap());
                }
            }
        }
        files
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server {
    child: Child,
    port: u16,
}

impl Server {
    fn start(home: &Home) -> Self {
        let log = home.0.join("server.log");
        loop {
            let free = TcpListener::bind("127.0.0.1:0").unwrap();
            let port = free.local_addr().unwrap().port();
            drop(free);
            let output = fs::File::create(&log).unwrap();
            let child = home
                .command(env!("CARGO_BIN_EXE_aicx-mcp"))
                .args(["--transport", "http", "--host", "127.0.0.1", "--port"])
                .arg(port.to_string())
                .stdout(output.try_clone().unwrap())
                .stderr(output)
                .spawn()
                .expect("start aicx-mcp");
            let mut server = Self { child, port };
            let deadline = Instant::now() + Duration::from_secs(60);
            // The banner comes after the bind, so it is this server that answers.
            while !fs::read_to_string(&log).unwrap().contains(LISTENING) {
                if server.child.try_wait().unwrap().is_some() || Instant::now() > deadline {
                    break;
                }
                thread::sleep(Duration::from_millis(25));
            }
            let text = fs::read_to_string(&log).unwrap();
            if text.contains(LISTENING) {
                return server;
            }
            let port_taken = ["48", "98"].map(|code| format!("(os error {code})"));
            assert!(
                port_taken.iter().any(|code| text.contains(code)),
                "aicx-mcp did not start: {text}"
            );
        }
    }

    fn send(&self, method: &str, path: &str, headers: &str, body: &str) -> (u16, String) {
        let (head, body) = self.exchange(method, path, headers, body);
        (head.split(' ').nth(1).unwrap().parse().unwrap(), body)
    }

    fn exchange(&self, method: &str, path: &str, headers: &str, body: &str) -> (String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{headers}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            self.port,
            body.len()
        )
        .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        assert!(!raw.contains(TOKEN), "{path}: response exposes the token");
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        (head.to_string(), body.to_string())
    }

    /// The session cookie a browser gets for the token.
    fn sign_in(&self) -> String {
        let body = json!({ "token": TOKEN }).to_string();
        let (head, _) = self.exchange("POST", "/api/auth/login", &self.owner(), &body);
        let mut lines = head.lines();
        let cookie = lines.find_map(|line| line.strip_prefix("set-cookie: "));
        let cookie = cookie.expect("a session cookie").split(';').next();
        cookie.unwrap().to_string()
    }

    fn owner(&self) -> String {
        format!(
            "Authorization: Bearer {TOKEN}\r\nOrigin: http://127.0.0.1:{}\r\nx-ai-contexters-action: regenerate\r\nContent-Type: application/json\r\n",
            self.port
        )
    }

    fn get(&self, path: &str) -> (u16, String) {
        self.send("GET", path, &self.owner(), "")
    }

    fn post(&self, path: &str, body: &Value) -> (u16, Value) {
        let (status, body) = self.send("POST", path, &self.owner(), &body.to_string());
        (
            status,
            serde_json::from_str(&body).unwrap_or(Value::String(body)),
        )
    }

    /// Setup's final button, without touching services or MCP clients.
    fn complete_setup(&self) -> (u16, Value) {
        self.post(
            "/api/onboarding",
            &json!({
                "intent_keywords": ["ship it"], "install_services": false,
                "install_reindex_schedule": false, "wire_mcp_clients": false,
                "build_initial_index": true,
            }),
        )
    }

    fn build_index(&self) -> (u16, Value) {
        self.post("/api/index", &Value::Null)
    }

    fn state(&self) -> Value {
        loop {
            let (status, body) = self.get("/api/onboarding/state");
            // The listener also limits the request rate. That is not an answer.
            if status == 429 {
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            assert_eq!(status, 200, "{body}");
            return serde_json::from_str(&body).unwrap();
        }
    }

    /// The state once no build runs any more.
    fn settled(&self) -> Value {
        self.settled_with_limit(BUILD_LIMIT)
    }

    fn settled_with_limit(&self, limit: Duration) -> Value {
        let started = Instant::now();
        loop {
            let state = self.state();
            if state["rebuilding"] == false {
                return state;
            }
            assert!(
                started.elapsed() < limit,
                "the build never finished: {}",
                state["index"]
            );
            thread::sleep(Duration::from_millis(700));
        }
    }

    fn assert_indexed(&self, documents: u64, what: &str) {
        let index = &self.settled()["index"];
        assert_eq!(index["last_error"], Value::Null, "{what}");
        assert_eq!(index["refresh_error"], Value::Null, "{what}");
        assert_eq!(index["indexed_documents"], documents, "{what}: {index}");
    }

    fn finds(&self, word: &str) -> bool {
        let reply = self.read(&format!("/api/search/semantic?q={word}"));
        reply["results"].to_string().contains(word)
    }

    fn read(&self, path: &str) -> Value {
        loop {
            let (status, body) = self.get(path);
            if status == 429 {
                thread::sleep(Duration::from_secs(1));
                continue;
            }
            assert_eq!(status, 200, "{path}: {body}");
            return serde_json::from_str(&body).unwrap();
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Answers every embedding request with the same direction, until the test ends.
fn local_embedder() -> SocketAddr {
    counted_embedder().0
}

/// The embedder with the number of connections it was asked to serve.
fn counted_embedder() -> (SocketAddr, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let asked = Arc::new(AtomicUsize::new(0));
    let count = asked.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            count.fetch_add(1, Ordering::SeqCst);
            thread::spawn(move || answer_embeddings(stream));
        }
    });
    (address, asked)
}

fn answer_embeddings(stream: TcpStream) -> Option<()> {
    let mut reader = BufReader::new(stream);
    let mut length = 0;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).ok()?;
        let line = line.trim().to_ascii_lowercase();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("content-length:") {
            length = value.trim().parse().ok()?;
        }
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body).ok()?;
    let request: Value = serde_json::from_slice(&body).ok()?;
    let inputs = request["input"].as_array().map_or(1, Vec::len);
    let data: Vec<_> = (0..inputs)
        .map(|index| json!({ "index": index, "embedding": [0.6, 0.8] }))
        .collect();
    let reply = json!({ "data": data }).to_string();
    let mut stream = reader.into_inner();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
        reply.len()
    )
    .ok()
}

fn count_of<'a>(rows: &'a Value, agent: &str) -> &'a Value {
    let mut rows = rows.as_array().unwrap().iter();
    rows.find(|row| row["agent"] == agent).unwrap()
}

/// A build that also held the publication lock waited for itself for a minute,
/// then failed.
#[test]
fn first_builds_from_setup_and_the_sidebar_finish() {
    let home = Home::new();
    home.sessions(0..3);
    let server = Server::start(&home);
    let (status, reply) = server.complete_setup();
    assert_eq!(
        (status, &reply["index_started"]),
        (200, &json!(true)),
        "{reply}"
    );
    server.assert_indexed(3, "Setup");

    home.embedder(local_embedder());
    home.sessions(3..5);
    assert!(home.cli(&["catalog", "rebuild"]).status.success());
    assert_eq!(server.build_index().0, 202);
    server.assert_indexed(5, "Build index");
}

/// Only one writer publishes at a time, and nobody loses a document.
#[test]
fn a_dashboard_build_can_race_terminal_writers() {
    let home = Home::new();
    home.sessions(0..3);
    let server = Server::start(&home);
    server.complete_setup();
    server.settled();
    for round in 1..=3 {
        home.sessions(round * 3..round * 3 + 3);
        thread::scope(|scope| {
            for args in [["index"], ["maintain"]] {
                let home = &home;
                scope.spawn(move || {
                    let output = home.cli(&args);
                    assert!(output.status.success(), "{args:?}: {output:?}");
                });
            }
            let (status, reply) = server.complete_setup();
            assert_eq!(status, 200, "{reply}");
        });
        let error = &server.settled()["index"]["last_error"];
        assert_eq!(*error, Value::Null, "round {round}");
    }
    assert!(home.cli(&["index"]).status.success());
    server.assert_indexed(12, "after the races");
}

#[test]
fn a_held_writer_lock_is_reported_at_once_and_writes_nothing() {
    let home = Home::new();
    home.sessions(0..3);
    let server = Server::start(&home);
    server.complete_setup();
    server.settled();
    home.embedder(local_embedder());
    home.sessions(3..4);
    assert!(home.cli(&["catalog", "rebuild"]).status.success());

    // This test is the other process.
    let writer = aicx::locks::acquire_exclusive(home.aicx().join(LOCK)).unwrap();
    let holder = format!("(PID {})", std::process::id());
    let before = home.files();
    let asked = Instant::now();
    let (status, refused) = server.build_index();
    let (saved, setup) = server.complete_setup();
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "waited for the lock"
    );
    assert_eq!(
        (status, &refused["error"]),
        (409, &json!("operation_in_progress"))
    );
    assert!(
        refused["detail"].as_str().unwrap().contains(&holder),
        "{refused}"
    );
    // Setup keeps the settings and says why nothing is being built.
    assert_eq!(
        (saved, &setup["index_started"]),
        (200, &json!(false)),
        "{setup}"
    );
    assert!(setup["warnings"].to_string().contains(&holder), "{setup}");
    thread::sleep(Duration::from_millis(500));
    let after = home.files();
    for name in ["catalog", "extracts", "indexed", "state", "locks"] {
        let part = |files: &BTreeMap<PathBuf, Vec<u8>>| {
            let mut files = files.clone();
            files.retain(|path, _| path.starts_with(home.aicx().join(name)));
            files
        };
        assert!(
            part(&before) == part(&after),
            "{name} changed under another writer"
        );
    }
    assert_eq!(server.state()["rebuilding"], false);

    drop(writer);
    assert_eq!(server.build_index().0, 202);
    server.assert_indexed(4, "after release");
}

#[test]
fn a_holder_file_without_a_lock_blocks_nothing() {
    let home = Home::new();
    home.sessions(0..3);
    fs::create_dir_all(home.aicx().join("locks")).unwrap();
    let stale =
        "pid=1\ntimestamp=2026-01-01T00:00:00Z\nrun_kind=aicx index\nmode=exclusive\ntoken=x\n";
    fs::write(home.aicx().join("locks/index.lock.holder"), stale).unwrap();
    let server = Server::start(&home);
    assert_eq!(server.complete_setup().1["index_started"], true);
    server.assert_indexed(3, "stale holder file");
}

/// The build fails after the reply has gone, so the state has to tell.
#[test]
fn a_late_build_failure_reaches_the_state_and_the_next_build_clears_it() {
    let secret = format!("sk-{}", "a".repeat(32));
    let home = Home::named(&format!("-{secret}"));
    home.sessions(0..3);
    home.embedder(local_embedder());
    let blocker = home.aicx().join("indexed");
    let server = Server::start(&home);
    for sidebar in [false, true] {
        let build = || match sidebar {
            true => assert_eq!(server.build_index().0, 202),
            false => assert_eq!(server.complete_setup().1["index_started"], true),
        };
        let _ = fs::remove_dir_all(&blocker);
        fs::write(&blocker, "not a directory").unwrap();
        build();
        let state = server.settled();
        let error = state["index"]["last_error"].as_str();
        assert!(!error.expect("the failure is reported").is_empty());
        assert!(
            !state.to_string().contains(&secret),
            "a secret leaked: {state}"
        );
        fs::remove_file(&blocker).unwrap();
        build();
        server.assert_indexed(3, "after the cause is gone");
    }
}

/// 0.17.5 left a failure behind in every home whose first build ran in Setup.
/// The state may outrank it, but only a successful writer removes it.
#[test]
fn any_successful_build_settles_an_earlier_dashboard_failure() {
    let long_ago = SystemTime::now() - Duration::from_secs(3_600);
    let home = Home::new();
    home.sessions(0..3);
    let marker = home.failed_build(long_ago);
    let server = Server::start(&home);
    let index = &server.state()["index"];
    assert_eq!(index["last_error"], "an earlier failure", "nothing to use");

    assert!(home.cli(&["index"]).status.success());
    assert!(!marker.exists(), "`aicx index` published");
    home.failed_build(long_ago);
    server.assert_indexed(3, "a failure older than the index");
    assert!(marker.exists(), "reading the state deletes nothing");

    let shown = |what: &str| {
        let index = &server.state()["index"];
        assert_eq!(index["refresh_error"], "an earlier failure", "{what}");
        assert_eq!(index["last_error"], Value::Null, "{what}: still usable");
    };
    // Without new sessions both commands succeed and publish nothing.
    for writer in ["index", "maintain"] {
        home.failed_build(SystemTime::now());
        shown("a failure newer than the index");
        assert!(home.cli(&["index", "--dry-run"]).status.success());
        shown("after a dry run");
        assert!(home.cli(&[writer]).status.success());
        assert!(!marker.exists(), "`aicx {writer}` had nothing to do");
        server.assert_indexed(3, writer);
    }
    home.failed_build(SystemTime::now());
    server.complete_setup();
    server.assert_indexed(3, "Setup");
    assert!(!marker.exists(), "Setup's own build");
}

/// Setup's own button is not the only way to a first index, and a recent
/// search must not hide the sessions written since.
#[test]
fn build_index_needs_no_catalog_and_sees_sessions_written_a_moment_ago() {
    let home = Home::new();
    home.embedder(local_embedder());
    let server = Server::start(&home);
    assert_eq!(server.build_index().0, 202);
    let index = &server.settled()["index"];
    let error = index["last_error"].as_str().expect("nothing to index");
    assert!(error.contains("Sources"), "{error}");

    home.sessions(0..3);
    assert_eq!(server.build_index().0, 202);
    server.assert_indexed(3, "first Build index");
    for (id, word) in [(3, "zanzibar"), (4, "kilimanjaro")] {
        assert!(!server.finds(word), "{word} before it was written");
        home.session(id, &format!("Please keep the {word} in the plan"));
        assert_eq!(server.build_index().0, 202);
        server.assert_indexed(u64::from(id) + 1, word);
        assert!(server.finds(word), "{word} after Build index");
    }
}

/// Keyword search needs no model. An index that has vectors keeps them, and
/// then nothing is refreshed: the notice has to say so for as long as it holds.
#[cfg(feature = "native-embedder")]
#[test]
fn build_index_without_the_local_model_says_what_it_did() {
    let home = Home::new();
    let config = home.aicx().join("config.toml");
    home.sessions(0..3);
    let server = Server::start(&home);
    server.complete_setup();
    server.assert_indexed(3, "Setup");
    let build = |indexed: u64, what: &str| {
        assert_eq!(server.build_index().0, 202, "{what}");
        server.assert_indexed(indexed, what);
        server.state()["index"]["notice"].clone()
    };
    fs::write(&config, LOCAL_MODEL).unwrap();
    home.session(3, "Please keep the zanzibar in the plan");
    let notice = build(4, "no model, no vectors").to_string();
    assert!(notice.contains("Keyword index available"), "{notice}");
    assert!(notice.contains("hf download"), "{notice}");
    assert!(server.finds("zanzibar"));

    home.embedder(local_embedder());
    assert_eq!(build(4, "an embedder answers"), Value::Null);

    fs::write(&config, LOCAL_MODEL).unwrap();
    home.session(4, "Please keep the kilimanjaro in the plan");
    let published = || {
        let mut files = home.files();
        files.retain(|path, _| path.starts_with(home.aicx().join("indexed")));
        files
    };
    let before = published();
    let kept = build(4, "no model, vectors").to_string();
    assert!(kept.contains("New sessions are not indexed"), "{kept}");
    assert!(before == published(), "the published index changed");
    assert_eq!(server.state()["index"]["catalog_sessions"], 5);
    assert!(!server.finds("kilimanjaro"), "the notice is true");
    // The terminal cannot index it either, so the notice stays.
    assert!(!home.cli(&["maintain"]).status.success());
    assert_eq!(server.state()["index"]["notice"].to_string(), kept);

    home.embedder(local_embedder());
    assert_eq!(build(5, "an embedder answers again"), Value::Null);
    assert!(server.finds("kilimanjaro"));
}

/// Saving a provider in Setup is not a request to send sessions to it. Build
/// index is, and from then on both buttons keep the vectors up to date.
#[test]
fn setup_asks_no_provider_until_build_index_adds_vectors() {
    let home = Home::new();
    home.sessions(0..3);
    let (address, asked) = counted_embedder();
    home.embedder(address);
    let server = Server::start(&home);
    for (id, word) in [(3, "kilimanjaro"), (4, "zanzibar")] {
        home.session(id, &format!("Please keep the {word} in the plan"));
        assert_eq!(server.complete_setup().1["index_started"], true);
        server.assert_indexed(u64::from(id) + 1, "Setup without vectors");
        assert!(server.finds(word));
        assert_eq!(asked.load(Ordering::SeqCst), 0, "Setup asked the provider");
    }

    assert_eq!(server.build_index().0, 202);
    server.assert_indexed(5, "Build index");
    let built = asked.load(Ordering::SeqCst);
    assert!(built > 0, "Build index adds the vectors");

    home.session(5, "Please keep the serengeti in the plan");
    assert_eq!(server.complete_setup().1["index_started"], true);
    server.assert_indexed(6, "Setup with vectors");
    assert!(asked.load(Ordering::SeqCst) > built);
    assert!(server.finds("serengeti"));
}

/// The page reads the live catalog: a new rule hides a session at once, in
/// the list and behind an address the browser already has.
#[test]
fn sessions_pages_filters_and_details_follow_the_rules() {
    let home = Home::new();
    let [open, hidden] = ["open", "hidden"].map(|name| home.0.join(name));
    for dir in [&open, &hidden] {
        fs::create_dir_all(dir).unwrap();
    }
    let server = Server::start(&home);
    let empty = server.read("/api/browse?catalog=true");
    assert_eq!(
        (&empty["total"], &empty["records"]),
        (&json!(0), &json!([]))
    );

    home.session_in(0, &[(&open, "first open turn")]);
    home.session_in(1, &[(&hidden, "marigold turn")]);
    home.session_in(
        2,
        &[(&open, "second open turn"), (&hidden, "marigold later")],
    );
    assert!(home.cli(&["index"]).status.success());
    let ids = |query: &str| {
        let page = server.read(&format!("/api/browse?catalog=true{query}"));
        let rows = page["records"].as_array().unwrap().iter();
        let ids: BTreeMap<_, _> = rows
            .map(|row| {
                let session = row["session_id"].as_str().unwrap();
                (session[7..8].to_string(), row["id"].as_u64().unwrap())
            })
            .collect();
        (page["total"].as_u64().unwrap(), ids)
    };
    let (total, all) = ids("");
    assert_eq!((total, all.len()), (3, 3));
    let pages: Vec<_> = (0..3)
        .map(|n| ids(&format!("&limit=1&offset={n}")))
        .collect();
    assert!(
        pages
            .iter()
            .all(|(total, page)| (*total, page.len()) == (3, 1))
    );
    let seen: BTreeMap<_, _> = pages.into_iter().flat_map(|(_, page)| page).collect();
    assert_eq!(seen, all, "every session is on exactly one page");
    assert_eq!(
        ids("&agent=claude&limit=2").0,
        3,
        "the total is not the page"
    );
    assert_eq!(ids("&agent=codex").0, 0);
    let detail = |id: u64, full: &str| server.read(&format!("/api/detail?id={id}{full}"));
    let chunk = |id: u64| server.read(&format!("/api/chunk?id={id}"))["content"].to_string();
    assert!(chunk(all["2"]).contains("marigold later"));
    assert!(detail(all["2"], "").to_string().contains("marigold later"));

    fs::write(
        home.aicx().join(".aicxignore"),
        format!("{}\n", hidden.display()),
    )
    .unwrap();
    let (total, left) = ids("");
    assert_eq!(total, 2);
    assert!(!left.contains_key("1"));
    assert!(!chunk(all["2"]).contains("marigold"));
    let gone = server.get(&format!("/api/chunk?id={}", all["1"]));
    assert_eq!(gone.0, 404, "{}", gone.1);
    let older = server.read("/api/browse");
    assert_eq!(older["records"].as_array().unwrap().len(), 2);
    assert!(!older.to_string().contains("marigold"), "{older}");
    for full in ["", "&full=1"] {
        let gone = server.get(&format!("/api/detail?id={}{full}", all["1"]));
        assert_eq!(gone.0, 404, "{}", gone.1);
        let mixed = detail(all["2"], full).to_string();
        assert!(mixed.contains("second open turn"), "{mixed}");
        assert!(!mixed.contains("marigold"), "{mixed}");
    }
}

/// A client that knows no paging asked for every record and gets one page,
/// without a word that there is more to ask for.
#[test]
fn a_client_without_paging_still_gets_every_record() {
    let home = Home::new();
    home.sessions(0..60);
    assert!(home.cli(&["index"]).status.success());
    let server = Server::start(&home);
    let reply = server.read("/api/browse");
    let records = reply["records"].as_array().unwrap();
    assert_eq!(records.len(), 60);
}

/// Without paging the answer read 400 sessions at most. Reading every file
/// of a large store on one request takes minutes and nothing can stop it.
#[test]
fn a_client_without_paging_does_not_read_the_whole_store() {
    let home = Home::new();
    home.sessions(0..450);
    assert!(home.cli(&["index"]).status.success());
    let server = Server::start(&home);
    let reply = server.read("/api/browse");
    assert_eq!(reply["records"].as_array().unwrap().len(), 400);
}

/// A session without a message has no preview, on whichever page it falls.
#[test]
fn every_page_reports_the_same_total() {
    let home = Home::new();
    home.sessions(0..12);
    assert!(home.cli(&["index"]).status.success());
    for id in [2, 3, 9] {
        let path = home
            .claude()
            .join(format!("{id:08x}-1111-4111-8111-111111111111.jsonl"));
        fs::write(
            path,
            "{\"type\":\"summary\",\"summary\":\"nothing said\"}\n",
        )
        .unwrap();
    }
    let server = Server::start(&home);
    let pages: Vec<_> = [0, 4, 8]
        .map(|at| server.read(&format!("/api/browse?limit=4&offset={at}")))
        .into();
    let shown: usize = pages
        .iter()
        .map(|page| page["records"].as_array().unwrap().len())
        .sum();
    assert_eq!(shown, 9);
    let totals: Vec<_> = pages.iter().map(|page| page["total"].clone()).collect();
    assert_eq!(totals, [json!(9), json!(9), json!(9)]);
}

/// Only an absent model is excused. The index stays usable, the reason shows.
#[cfg(feature = "native-embedder")]
#[test]
fn a_broken_model_or_a_silent_service_is_still_an_error() {
    let home = Home::new();
    home.sessions(0..3);
    assert!(home.cli(&["index"]).status.success());
    let model = home.0.join("broken.gguf");
    fs::write(&model, "not a model").unwrap();
    let server = Server::start(&home);
    fs::write(home.aicx().join("config.toml"), LOCAL_MODEL).unwrap();
    assert_eq!(server.build_index().0, 202);
    assert_ne!(server.settled()["index"]["notice"], Value::Null, "absent");
    let closed = TcpListener::bind("127.0.0.1:0").unwrap();
    let silent = closed.local_addr().unwrap();
    drop(closed);
    for (what, broken) in [("broken.gguf", true), ("Connection refused", false)] {
        if broken {
            let path = json!(model);
            let config = format!("{LOCAL_MODEL}path = {path}\n");
            fs::write(home.aicx().join("config.toml"), config).unwrap();
        } else {
            home.embedder(silent);
        }
        assert_eq!(server.build_index().0, 202);
        // A missing cloud endpoint is now transient until the 180-second
        // retry window expires. A broken local model still fails promptly.
        let limit = if broken {
            BUILD_LIMIT
        } else {
            Duration::from_secs(200)
        };
        let index = &server.settled_with_limit(limit)["index"];
        let error = index["refresh_error"].as_str().expect(what);
        assert!(error.contains(what), "{error}");
        if !broken {
            assert!(error.contains("within the retry window"), "{error}");
        }
        assert_eq!(index["last_error"], Value::Null, "{what}");
        assert_eq!(index["notice"], Value::Null, "{what}");
        assert_eq!(index["indexed_documents"], 3, "{what}");
    }
}

#[test]
fn source_counts_are_exact_and_need_a_sign_in() {
    let home = Home::new();
    home.sessions(0..3);
    let deep = |root: &str, files: usize| {
        let dir = home.0.join(root).join("1/2/3/4/5/6/7/8/9/10/11");
        fs::create_dir_all(&dir).unwrap();
        for file in 0..files {
            fs::write(dir.join(format!("{file}.jsonl")), "").unwrap();
        }
    };
    // Claude passes the file cap, Codex only the depth limit.
    let wide = home.claude();
    for file in 0..2_004 {
        fs::write(wide.join(format!("{file}.jsonl")), "").unwrap();
    }
    deep(".codex/sessions", 4);
    // Links to the parent, to itself and to the other source add nothing.
    symlink(home.0.join(".claude"), wide.join("loop")).unwrap();
    symlink("self", wide.join("self")).unwrap();
    symlink(home.0.join(".codex"), wide.join("other")).unwrap();
    let server = Server::start(&home);

    let state = server.state();
    for agent in ["claude", "codex"] {
        let row = count_of(&state["sources"], agent);
        assert_eq!(row["session_files_truncated"], true, "{row}");
    }
    let path = "/api/onboarding/source-counts";
    let (status, rows) = server.get(path);
    let rows: Value = serde_json::from_str(&rows).unwrap();
    assert_eq!(status, 200);
    for (agent, exact) in [("claude", 2_007), ("codex", 4)] {
        let row = count_of(&rows, agent);
        assert_eq!(row["session_files"], exact, "{row}");
        // Absent means exact.
        assert_ne!(row["session_files_truncated"], true, "{row}");
    }

    let own_page = "Sec-Fetch-Site: same-origin\r\n";
    for headers in [
        "",
        own_page,
        "Authorization: Bearer wrong\r\n",
        "Cookie: aicx_session=1.2\r\n",
    ] {
        let (status, body) = server.send("GET", path, headers, "");
        assert_eq!(status, 401, "{headers}");
        assert!(!body.contains("session_files"), "{headers}: {body}");
    }
}

/// One walk at a time: the others are told to come back, and then succeed.
#[test]
fn a_second_count_at_the_same_time_is_refused() {
    let home = Home::new();
    for dir in 0..60 {
        let dir = home.claude().join(dir.to_string());
        fs::create_dir_all(&dir).unwrap();
        for file in 0..150 {
            fs::write(dir.join(format!("{file}.jsonl")), "").unwrap();
        }
    }
    let server = Server::start(&home);
    let path = "/api/onboarding/source-counts";
    let started = Instant::now();
    loop {
        let replies: Vec<_> = thread::scope(|scope| {
            let threads: Vec<_> = (0..4).map(|_| scope.spawn(|| server.get(path))).collect();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect()
        });
        let refused = |reply: &&(u16, String)| reply.0 == 429 && reply.1.contains("in progress");
        assert!(replies.iter().any(|reply| reply.0 == 200), "nobody counted");
        if replies.iter().any(|reply| refused(&reply)) {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "never refused: {replies:?}"
        );
        thread::sleep(Duration::from_secs(2));
    }
    thread::sleep(Duration::from_secs(1));
    let (status, rows) = server.get(path);
    assert_eq!(status, 200, "{rows}");
    let rows: Value = serde_json::from_str(&rows).unwrap();
    assert_eq!(count_of(&rows, "claude")["session_files"], 9_000);
}

/// `None` when this machine has no Node. Hosted CI must have it.
fn node(dir: &Path, script: &str) -> Option<()> {
    let file = dir.join("page-test.js");
    fs::write(&file, script).unwrap();
    let Ok(output) = Command::new("node").arg(file).output() else {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "CI has node");
        eprintln!("[skip] page script: `node` not on PATH");
        return None;
    };
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "done\n",
        "{errors}"
    );
    Some(())
}

/// Run `scenario` against the served page and the server's own state.
fn on_the_page(scenario: &str) {
    let home = Home::new();
    home.sessions(0..3);
    let server = Server::start(&home);
    let cookie = format!("Cookie: {}\r\n", server.sign_in());
    let (status, html) = server.send("GET", "/", &cookie, "");
    assert_eq!(status, 200);
    let script = format!(
        "{}\nconst html = {}; const live = {};\n(async () => {{ {scenario}\nconsole.log('done'); process.exit(0); }})().catch(e => {{ console.error(e); process.exit(1); }});",
        include_str!("dashboard_setup_dom.js"),
        json!(html),
        server.state()
    );
    node(&home.0, &script);
}

#[test]
fn setup_opens_at_the_first_unfinished_step_and_follows_links_and_keys() {
    on_the_page(
        r#"
        const steps = ['sources', 'phrases', 'search', 'services', 'index'];
        const undo = [s => { s.sources.forEach(r => { r.session_files = 0; }); }, s => { s.phrases_configured = false; }, s => { s.embedder_configured = false; },
            s => { s.service_configured = false; }, s => { s.index.index_exists = false; }];
        for (const [i, step] of steps.entries()) {
            const state = ready(live); undo.slice(i).forEach(f => f(state));
            for (const hash of ['#setup', '#setup/', '#setup/bogus', '#setup/INDEX', '#setup/%E0%A4%A']) {
                const page = open(html, { state }, hash); await page.settle();
                equal([page.step(), page.panels(), page.location.hash], [step, step, '#setup/' + step], hash);
            }
            const hint = open(html, { state }); await hint.settle();
            if (!state.survey_required) equal([hint.at('ctx-onboarding').shown, hint.at('ctx-open-onboarding-studio').href], [true, '#setup/' + step]);
        }
        const page = open(html, { state: ready(live) }, '#setup/search'); await page.settle();
        equal([page.step(), page.panels()], ['search', 'search']);
        page.at('tab-search').focus();
        for (const [key, step] of [['ArrowRight', 'services'], ['End', 'index'], ['ArrowRight', 'sources'], ['ArrowLeft', 'index'], ['Home', 'sources'], ['x', 'sources']]) {
            await page.key(key);
            equal([page.step(), page.panels(), page.at('tab-' + step).tabIndex], [step, step, 0], key);
            equal(steps.filter(s => page.at('tab-' + s).tabIndex === 0), [step], key);
        }
        await page.click('ctx-ob-next'); equal(page.step(), 'phrases');
        await page.click('ctx-ob-back'); equal(page.step(), 'sources');
        await page.go('#setup/services'); equal(page.step(), 'services');
        for (const step of steps) {
            const tab = page.at('tab-' + step), panel = page.at(tab.getAttribute('aria-controls'));
            equal([tab.getAttribute('role'), panel.getAttribute('role'), panel.getAttribute('aria-labelledby')], ['tab', 'tabpanel', tab.id]);
        }"#,
    );
}

#[test]
fn setup_calls_itself_complete_only_when_all_five_steps_are() {
    on_the_page(
        r#"
        const all = open(html, { state: ready(live) }, '#setup'); await all.settle();
        equal([all.summary(), all.panels(), all.badges()], [true, '', Array(5).fill('Done')]);
        equal(all.at('ctx-onboarding').hidden, true);
        for (const undo of [s => { s.sources.forEach(r => { r.session_files = 0; }); }, s => { s.phrases_configured = false; }, s => { s.embedder_configured = false; },
            s => { s.service_configured = false; }, s => { s.index.index_exists = false; }, s => { s.index.catalog_exists = false; }, s => { s.rebuilding = true; }, s => { s.index.last_error = 'disk full'; }]) {
            const state = ready(live); undo(state);
            const page = open(html, { state }, '#setup'); await page.settle();
            equal([page.summary(), page.badges().filter(b => b !== 'Done').length], [false, 1], String(undo));
            equal(page.at('ctx-ob-readiness').textContent, 'Setup needed');
            // Phrase discovery redraws the badges on its own.
            await page.click('tab-phrases'); equal(page.badges().filter(b => b !== 'Done').length, 1, 'after a redraw: ' + undo);
        }
        // A finished setup that breaks again reopens the step that broke.
        const machine = { state: ready(live) };
        const page = open(html, machine, '#setup'); await page.settle(); equal(page.summary(), true);
        machine.state.service_configured = false; page.at('ctx-ob-retry').click(); await page.settle();
        equal([page.summary(), page.step()], [false, 'services']);"#,
    );
}

#[test]
fn unsaved_edits_survive_steps_refreshes_and_saves_send_every_field() {
    on_the_page(
        r#"
        const state = ready(live); state.service_configured = false;
        const page = open(html, { state }, '#setup/phrases', { '/api/onboarding': reply => reply({ ok: true, service: 'installed', index_started: true }) }); await page.settle();
        const edits = { 'ctx-ob-intent-keywords': 'mine', 'ctx-ob-task-heads': 'heads', 'ctx-ob-decision-policy': 'policy', 'ctx-ob-requirement-markers': 'req',
            'ctx-ob-question-markers': 'why', 'ctx-ob-backend': 'cloud', 'ctx-ob-cloud-url': 'http://e/v1', 'ctx-ob-cloud-model': 'm', 'ctx-ob-cloud-key-env': 'KEY' };
        for (const [id, value] of Object.entries(edits)) await page.type(id, value);
        page.at('ctx-ob-install-reindex').checked = false; page.at('ctx-ob-install-reindex').dispatch('change');
        const kept = what => equal([Object.fromEntries(Object.keys(edits).map(id => [id, page.at(id).value])), page.at('ctx-ob-install-reindex').checked], [edits, false], what);
        for (const step of ['search', 'services', 'index', 'sources', 'phrases']) { await page.click('tab-' + step); kept(step); }
        state.phrases = { intent_keywords: ['changed on disk'] };
        await page.click('ctx-ob-retry'); kept('refresh');
        await page.click('ctx-nav-sessions'); await page.click('ctx-nav-setup'); kept('leaving Setup');
        await page.go('#setup/nowhere'); kept('a wrong link');

        const phrases = { intent_keywords: ['mine'], task_action_heads: ['heads'], decision_policy: ['policy'], requirement_markers: ['req'], question_markers: ['why'] };
        const sent = () => { const [path, body] = page.posts.pop(); equal(path, '/api/onboarding'); return JSON.parse(body); };
        const only = service => ({ ...phrases, install_services: service, install_reindex_schedule: false, wire_mcp_clients: false, selected_mcp_clients: [], build_initial_index: false });
        await page.click('tab-phrases'); await page.click('ctx-ob-save-phrases'); equal(sent(), only(false)); kept('saving phrases');
        await page.click('ctx-onboarding-save'); equal(sent(), only(true));
        await page.click('tab-index'); await page.click('ctx-ob-complete-btn');
        const { embedder, selected_mcp_clients, wire_mcp_clients, ...rest } = sent();
        equal(rest, { ...phrases, install_services: true, install_reindex_schedule: false, build_initial_index: true });
        equal([embedder.backend, embedder.cloud_url, embedder.cloud_model, embedder.cloud_api_key_env], ['cloud', 'http://e/v1', 'm', 'KEY']);
        equal(wire_mcp_clients, selected_mcp_clients.length > 0);
        await page.click('ctx-nav-sessions'); page.at('ctx-phrases').value = 'raw file'; await page.click('ctx-phrases-save');
        equal(page.posts.pop(), ['/api/phrases', 'raw file']);"#,
    );
}

#[test]
fn build_failures_show_in_both_places_until_a_build_succeeds() {
    on_the_page(
        r#"
        const places = page => ['ctx-index-status', 'ctx-ob-finish-status'].map(id => page.at(id).textContent);
        const both = (page, text) => places(page).forEach(place => equal(place.includes(text), true, `"${place}" lacks "${text}"`));
        // Refused at once: the holder is named beside both buttons.
        const refusal = 'Index lock held by aicx index (PID 7) since now.';
        for (const [button, route, answer] of [['ctx-index', '/api/index', reply => reply({ error: 'operation_in_progress', detail: refusal }, 409)],
            ['ctx-ob-complete-btn', '/api/onboarding', reply => reply({ ok: true, index_started: false, warnings: ['index not started: ' + refusal] })]]) {
            const machine = { state: ready(live) }; const routes = { [route]: answer };
            const page = open(html, machine, button === 'ctx-index' ? '' : '#setup/index', routes); await page.settle();
            await page.click(button); both(page, refusal); equal(page.badges()[4], 'Error');
            routes[route] = reply => { machine.state.rebuilding = true; return reply({ ok: true, index_started: true }, button === 'ctx-index' ? 202 : 200); };
            await page.click(button); equal(page.badges()[4], 'Running');
            // It fails after the reply.
            machine.state.rebuilding = false; machine.state.index.last_error = 'disk full'; await page.settle();
            both(page, 'disk full'); equal(page.badges()[4], 'Error');
            if (button !== 'ctx-index') equal(page.at('ctx-ob-complete-btn').disabled, false);
            await page.click(button); delete machine.state.index.last_error; machine.state.rebuilding = false; await page.settle();
            places(page).forEach(place => equal(/disk full|PID 7/.test(place), false, place)); equal(page.badges()[4], 'Done');
        }"#,
    );
}

#[test]
fn a_failed_refresh_or_a_missing_model_shows_beside_a_finished_setup() {
    on_the_page(
        r#"
        for (const [field, text] of [['refresh_error', 'disk full'], ['notice', 'Neither search was refreshed.']]) {
            const machine = { state: ready(live) }; machine.state.index[field] = text;
            const page = open(html, machine, '#setup', { '/api/index': reply => { machine.state.rebuilding = true; return reply({ ok: true }, 202); } }); await page.settle();
            const shown = (what, summary) => {
                equal([page.summary(), page.badges(), page.at('ctx-ob-readiness').textContent], [summary, Array(5).fill('Done'), 'Configured'], what);
                equal([page.at('ctx-ob-index-notice').shown, page.at('ctx-ob-index-notice').textContent.includes(text)], [true, true], what);
                ['ctx-index-status', 'ctx-ob-finish-status'].forEach(id => equal(page.at(id).textContent.includes(text), true, what + ': ' + id));
            };
            shown(field, true);
            // A build opens the last step, which then tells the same.
            await page.click('ctx-index'); equal(page.at('ctx-ob-index-notice').shown, false, 'while it builds');
            machine.state.rebuilding = false; await page.settle(); shown('after a build: ' + field, false);
            delete machine.state.index[field]; page.at('ctx-ob-retry').click(); await page.settle();
            equal([page.at('ctx-ob-index-notice').shown, page.at('ctx-index-status').textContent.includes(text), page.at('ctx-ob-finish-status').textContent.includes(text)], [false, false, false]);
        }"#,
    );
}

#[test]
fn a_capped_count_is_never_shown_as_a_total() {
    on_the_page(
        r#"
        const state = ready(live); Object.assign(state.sources[0], { session_files: 2000, session_files_truncated: true });
        const exact = structuredClone(state.sources); Object.assign(exact[0], { session_files: 2007, session_files_truncated: false });
        const path = '/api/onboarding/source-counts'; const routes = { [path]: reply => reply('Source scan in progress', 429) };
        const page = open(html, { state }, '#setup/search', routes); await page.settle();
        const shown = () => page.at('ctx-ob-source-list').children[0].querySelector('.ob-status').textContent;
        const capped = () => equal([/2000\+/.test(shown()), /capped/.test(shown())], [true, true], shown());
        capped(); equal(page.asked.includes(path), false, 'only Sources needs the full walk');
        await page.click('tab-sources'); capped();
        equal(page.at('ctx-ob-status').textContent.includes('429'), true);
        routes[path] = reply => reply(exact);
        await page.click('ctx-ob-retry'); equal(shown(), '2007 session files on disk');
        equal(page.at('ctx-ob-status').textContent.includes('429'), false);"#,
    );
}

/// The browser may hold back the cookie on the first request, so the page asks
/// again from its own origin. The visit itself must open nothing.
#[test]
fn a_direct_visit_checks_the_session_before_it_opens_a_tab() {
    let home = Home::new();
    let server = Server::start(&home);
    let direct = "Sec-Fetch-Site: none\r\n";
    let own_page = "Sec-Fetch-Site: same-origin\r\n";
    let mut pages = Vec::new();
    for path in ["/", "/auth", "/?q=needle"] {
        let (status, page) = server.send("GET", path, direct, "");
        assert_eq!(status, 200);
        assert!(!page.contains("code="), "{path}");
        pages.push(page);
    }
    // From elsewhere the page neither asks nor opens anything.
    for headers in ["cross-site", "same-site"] {
        let headers = format!("Sec-Fetch-Site: {headers}\r\n");
        let (_, page) = server.send("GET", "/", &headers, "");
        assert!(!page.contains("/api/auth/local"), "{headers}");
        assert_eq!(server.send("GET", "/api/auth/local", &headers, "").0, 401);
    }
    for proxy in ["X-Forwarded-For", "X-Real-IP", "Forwarded"] {
        for site in [direct, own_page] {
            let headers = format!("{site}{proxy}: 203.0.113.5\r\n");
            assert_eq!(server.send("GET", "/api/auth/local", &headers, "").0, 401);
            let (_, page) = server.send("GET", "/", &headers, "");
            assert!(!page.contains("Checking session"), "{headers}");
        }
    }
    assert_eq!(home.launches(), 0);

    let signed_in = format!("{own_page}Cookie: {}\r\n", server.sign_in());
    assert_eq!(server.send("GET", "/api/auth/local", &signed_in, "").0, 204);
    assert_eq!(home.launches(), 0, "a signed-in browser needs no link");
    for _ in 0..3 {
        assert_eq!(server.send("GET", "/api/auth/local", own_page, "").0, 202);
    }
    assert_eq!(home.launches(), 1);

    let script = format!(
        r#"const pages = {};
        const run = async (page, path, status, session) => {{
            let now = 0, formAt = null; const queue = [], gone = [], asked = [];
            const section = {{ get hidden() {{ return formAt === null; }}, set hidden(v) {{ if (!v && formAt === null) formAt = now; }} }};
            const document = {{ querySelector: q => q === 'section' ? section : {{}} }};
            const [pathname, query] = path.split('?');
            const location = {{ pathname, search: query ? '?' + query : '', replace: to => gone.push(to) }};
            const setTimeout = (f, d) => {{ const t = {{ f, at: now + d }}; queue.push(t); return t; }};
            const clearTimeout = t => {{ const i = queue.indexOf(t); if (i >= 0) queue.splice(i, 1); }};
            const fetch = async url => {{ asked.push(url); return url === '/api/auth/local' ? {{ status, ok: status < 300 }} : {{ ok: now >= session }}; }};
            const code = page.split('<script>').pop().split('</script>')[0];
            new Function('document', 'location', 'setTimeout', 'clearTimeout', 'fetch', code)(document, location, setTimeout, clearTimeout, fetch);
            for (let i = 0; i < 200; i++) {{
                await new Promise(r => setImmediate(r));
                if (gone.length || !queue.length) continue;
                queue.sort((a, b) => a.at - b.at); const t = queue.shift(); now = t.at; t.f();
            }}
            return [asked[0], asked.filter(u => u === '/api/auth/local').length, gone, formAt];
        }};
        const local = '/api/auth/local', equal = require('node:assert').deepStrictEqual;
        (async () => {{
            for (const [i, [path, home]] of [['/', '/'], ['/auth', '/'], ['/?q=needle', '/?q=needle']].entries()) {{
                equal(await run(pages[i], path, 204, Infinity), [local, 1, [home], null]);
                equal(await run(pages[i], path, 202, 1200), [local, 1, [home], null]);
                equal(await run(pages[i], path, 202, Infinity), [local, 1, [], 10000]); // cookies blocked
                for (const refused of [401, 503]) equal(await run(pages[i], path, refused, Infinity), [local, 1, [], 0]);
            }}
            console.log('done');
        }})().catch(e => {{ console.error(e); process.exit(1); }});"#,
        json!(pages)
    );
    node(&home.0, &script);
}
