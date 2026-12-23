// App-only integration surface. Windows opens the browser through the shell
// API, which a program on PATH cannot stand in for.
#![cfg(all(feature = "app", unix))]

//! The desktop hand-off of the real `aicx-mcp` listener. A program on PATH
//! stands in for the desktop opener and records what it was given, so no
//! browser window opens. Only that program may ever see the one-time code.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

const TOKEN: &str = "handoff-master-token-that-stays-on-the-server";
const PATHS: [&str; 3] = ["/", "/auth", "/api/auth/local"];
const VISIBLE_FORM: &str = "<section >";
/// Only the hand-off page carries this. The dashboard script has the same words.
const WAITING_PAGE: &str = "<h1>Opening AICX in your browser…</h1>";

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "aicx-handoff-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        for dir in ["bin", "launches", "aicx"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        let home = Self(root);
        home.write("auth-token", TOKEN, 0o600);
        home.opener("exit 0");
        home
    }

    fn aicx(&self) -> PathBuf {
        self.0.join("aicx")
    }

    fn write(&self, name: &str, content: &str, mode: u32) {
        let path = self.aicx().join(name);
        fs::write(&path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Record argv and stdin, then behave as `outcome` says.
    fn opener(&self, outcome: &str) {
        for name in ["osascript", "open", "xdg-open"] {
            let path = self.0.join("bin").join(name);
            let launches = self.0.join("launches");
            let script = format!(
                "#!/bin/sh\nout='{0}'/$$\n{{ echo \"argv:${{0##*/}} $*\"; echo \"stdin:$(cat)\"; }} > \"$out.part\"\nmv \"$out.part\" \"$out.done\"\n{outcome}\n",
                launches.display()
            );
            fs::write(&path, script).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    fn launches(&self) -> Vec<String> {
        fs::read_dir(self.0.join("launches"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "done"))
            .map(|path| fs::read_to_string(path).unwrap())
            .collect()
    }

    /// The code from the only launch so far.
    fn code(&self) -> String {
        let launches = self.launches();
        assert_eq!(launches.len(), 1, "expected one launch: {launches:?}");
        code_in(&launches[0]).expect("launch carries a code")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::set_permissions(self.aicx(), fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn code_in(text: &str) -> Option<String> {
    let rest = text.split_once("/auth/exchange?code=")?.1;
    Some(rest.chars().take_while(char::is_ascii_hexdigit).collect())
}

/// Free at this moment. A server that loses it is started again.
fn free_port(host: &str) -> u16 {
    let listener = TcpListener::bind((host, 0)).expect("free port");
    listener.local_addr().unwrap().port()
}

/// The server prints this once it owns the port. A successful connection is
/// weaker evidence: something else may answer there.
const LISTENING: &str = "aicx HTTP service running";

fn lost_the_port(log: &str) -> bool {
    ["48", "98", "10048"]
        .iter()
        .any(|code| log.contains(&format!("(os error {code})")))
}

struct Server {
    child: Child,
    host: &'static str,
    port: u16,
    log: PathBuf,
}

impl Server {
    fn start(home: &Home) -> Self {
        Self::start_with(home, |_| {}).unwrap_or_else(|log| panic!("aicx-mcp did not start: {log}"))
    }

    /// `Err` carries the output of a server that never listened.
    fn start_with(home: &Home, adjust: fn(&mut Command)) -> Result<Self, String> {
        Self::start_on(home, "127.0.0.1", adjust)
    }

    fn start_on(home: &Home, host: &'static str, adjust: fn(&mut Command)) -> Result<Self, String> {
        let port = free_port(host);
        let log = home.0.join("server.log");
        let output = fs::File::create(&log).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_aicx-mcp"));
        command
            .args(["--transport", "http", "--host", host])
            .args(["--port", &port.to_string()])
            .env("AICX_HOME", home.aicx())
            .env("HOME", &home.0)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", home.0.join("bin").display()),
            )
            .env("DISPLAY", ":fake")
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output);
        for name in [
            "AICX_HTTP_AUTH_TOKEN",
            "AICX_ONBOARDING_NO_OPEN",
            "CI",
            "SSH_CONNECTION",
            "SSH_TTY",
        ] {
            command.env_remove(name);
        }
        adjust(&mut command);
        let mut child = command.spawn().expect("start aicx-mcp");
        let deadline = Instant::now() + Duration::from_secs(60);
        while !fs::read_to_string(&log).unwrap().contains(LISTENING) {
            if child.try_wait().unwrap().is_some() || Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                let log = fs::read_to_string(&log).unwrap();
                if lost_the_port(&log) {
                    return Self::start_on(home, host, adjust);
                }
                return Err(log);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        Ok(Self {
            child,
            host,
            port,
            log,
        })
    }

    /// One request as this machine's own browser would send it.
    fn visit(&self, path: &str) -> Reply {
        self.send("GET", path, &self.host(), "")
    }

    fn authority(&self) -> String {
        SocketAddr::new(self.host.parse().unwrap(), self.port).to_string()
    }

    fn host(&self) -> String {
        format!("Host: {}\r\n", self.authority())
    }

    fn redeem(&self, code: &str) -> Reply {
        self.visit(&format!("/auth/exchange?code={code}"))
    }

    fn send(&self, method: &str, path: &str, headers: &str, body: &str) -> Reply {
        let mut stream = TcpStream::connect((self.host, self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\n{headers}Connection: close\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let raw = String::from_utf8_lossy(&raw).into_owned();
        assert!(!raw.contains(TOKEN), "{path}: response exposes the token");
        Reply(raw)
    }

    fn bearer(&self, path: &str) -> u16 {
        let headers = format!("{}Authorization: Bearer {TOKEN}\r\n", self.host());
        self.send("GET", path, &headers, "").status()
    }

    fn login(&self) -> Reply {
        let headers = format!(
            "{0}Origin: http://127.0.0.1:{1}\r\nx-ai-contexters-action: regenerate\r\nContent-Type: application/json\r\n",
            self.host(),
            self.port
        );
        let body = serde_json::json!({ "token": TOKEN }).to_string();
        self.send("POST", "/api/auth/login", &headers, &body)
    }

    fn opens_data(&self, cookie: &str) -> bool {
        let headers = format!("{}Cookie: {cookie}\r\n", self.host());
        self.send("GET", "/api/status", &headers, "").status() == 200
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct Reply(String);

impl Reply {
    fn status(&self) -> u16 {
        self.0.split(' ').nth(1).unwrap().parse().unwrap()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.0
            .split("\r\n\r\n")
            .next()?
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(": "))
    }

    fn cookie(&self) -> Option<&str> {
        self.header("set-cookie")?.split(';').next()
    }

    /// Nothing a client could turn into a session.
    fn assert_empty_handed(&self, what: &str) {
        assert!(self.header("set-cookie").is_none(), "{what}: sets a cookie");
        assert!(
            !self.0.contains("/auth/exchange") && !self.0.contains("code="),
            "{what}: names the exchange"
        );
    }
}

#[test]
fn only_the_desktop_opener_receives_the_one_time_link() {
    for path in PATHS {
        let home = Home::new();
        let server = Server::start(&home);

        // Requests that are not a direct local visit open nothing.
        let own = server.host();
        for headers in [
            format!("{own}X-Forwarded-For: 203.0.113.5\r\n"),
            format!("{own}X-Real-IP: 203.0.113.5\r\n"),
            format!("{own}Forwarded: for=203.0.113.5\r\n"),
            format!("{own}Sec-Fetch-Site: cross-site\r\n"),
            format!("{own}Sec-Fetch-Site: same-site\r\n"),
            format!("{own}{own}"),
            format!("Host: dash.example.org:{}\r\n", server.port),
            "Host: 127.0.0.1\r\n".to_string(),
        ] {
            let reply = server.send("GET", path, &headers, "");
            reply.assert_empty_handed(&headers);
            assert!(!reply.0.contains(WAITING_PAGE), "{path} {headers}");
            let refused = if path == "/api/auth/local" { 401 } else { 200 };
            assert_eq!(reply.status(), refused, "{path} {headers}");
            assert!(home.launches().is_empty(), "{path} opened for {headers}");
        }
        for method in ["HEAD", "POST"] {
            let reply = server.send(method, path, &own, "");
            reply.assert_empty_handed(method);
        }
        assert!(home.launches().is_empty(), "{path}: {:?}", home.launches());

        let reply = server.visit(path);
        reply.assert_empty_handed(path);
        if path == "/api/auth/local" {
            assert_eq!(reply.status(), 202);
        } else {
            assert_eq!(reply.status(), 200);
            assert!(reply.0.contains(WAITING_PAGE));
            assert!(!reply.0.contains(VISIBLE_FORM), "{path}: form shown early");
        }
        let launch = home.launches().join("");
        let code = home.code();
        assert_eq!(code.len(), 64);
        assert!(launch.contains(&format!(
            "http://127.0.0.1:{}/auth/exchange?code={code}",
            server.port
        )));
        if cfg!(target_os = "macos") {
            // Every account can list process arguments.
            let argv = launch.lines().next().unwrap();
            assert_eq!(argv, "argv:osascript -");
        }
        assert!(
            !reply.0.contains(&code),
            "{path}: response carries the code"
        );

        // While the link is live, further visits wait for the same launch.
        for other in PATHS {
            let waiting = server.visit(other);
            waiting.assert_empty_handed("second visit");
            assert!(!waiting.0.contains(&code), "{other}: carries the code");
            let expected = if other == "/api/auth/local" { 202 } else { 200 };
            assert_eq!(waiting.status(), expected);
        }
        assert_eq!(home.launches().len(), 1);

        // HEAD does not spend the code; the first GET does.
        let head = server.send("HEAD", &format!("/auth/exchange?code={code}"), &own, "");
        assert_eq!(head.status(), 405);
        let signed_in = server.redeem(&code);
        assert_eq!(signed_in.status(), 303);
        assert_eq!(signed_in.header("location"), Some("/"));
        let cookie = signed_in.cookie().expect("the opener's tab is signed in");
        assert!(server.opens_data(cookie));
        let replay = server.redeem(&code);
        assert_eq!(replay.header("location"), Some("/auth"));
        assert!(replay.cookie().is_none(), "a code works once");

        // A signed-in visit is served without a cookie or another launch.
        let session = format!("{own}Cookie: {cookie}\r\n");
        let visit = server.send("GET", path, &session, "");
        visit.assert_empty_handed("signed-in visit");
        assert!(!visit.0.contains(WAITING_PAGE));
        for other in PATHS {
            server.visit(other).assert_empty_handed("after redemption");
        }
        assert_eq!(home.launches().len(), 1, "one launch per 30 s");
        assert!(!server.log().contains(&code), "the log carries the code");
    }
}

/// Real time, because the limit and the code lifetime are both 30 s.
#[test]
fn a_code_expires_and_the_next_launch_waits_thirty_seconds() {
    let homes = [Home::new(), Home::new()];
    let servers = homes.each_ref().map(Server::start);
    let begun = Instant::now();
    for server in &servers {
        assert_eq!(server.visit("/api/auth/local").status(), 202);
    }
    let codes = homes.each_ref().map(Home::code);
    // The second browser signs in at once. That must not shorten the wait.
    assert!(servers[1].redeem(&codes[1]).cookie().is_some());
    while begun.elapsed() < Duration::from_secs(28) {
        for (home, server) in homes.iter().zip(&servers) {
            server.visit("/");
            assert_eq!(home.launches().len(), 1, "at {:?}", begun.elapsed());
        }
        std::thread::sleep(Duration::from_secs(3));
    }
    std::thread::sleep(Duration::from_secs(33).saturating_sub(begun.elapsed()));
    assert!(
        servers[0].redeem(&codes[0]).cookie().is_none(),
        "an expired code signed somebody in"
    );
    for (home, server) in homes.iter().zip(&servers) {
        assert_eq!(server.visit("/api/auth/local").status(), 202);
        assert_eq!(home.launches().len(), 2, "a later visit may launch again");
    }
}

#[test]
fn without_a_working_desktop_the_token_form_is_shown() {
    type Case = (&'static str, &'static str, fn(&mut Command), usize);
    let cases: [Case; 3] = [
        ("opener fails", "exit 1", |_| {}, 1),
        (
            "no opener",
            "exit 0",
            |c| {
                c.env("PATH", "/nowhere");
            },
            0,
        ),
        (
            "SSH session",
            "exit 0",
            |c| {
                c.env("SSH_CONNECTION", "x");
            },
            0,
        ),
    ];
    for (name, outcome, adjust, launches) in cases {
        let home = Home::new();
        home.opener(outcome);
        let server = Server::start_with(&home, adjust).unwrap();
        let page = server.visit("/");
        page.assert_empty_handed(name);
        assert!(page.0.contains(VISIBLE_FORM), "{name}: no token form");
        assert!(page.0.contains("id=\"login-token\""), "{name}");
        assert!(page.0.contains("No desktop browser"), "{name}: no reason");
        assert_eq!(server.visit("/api/auth/local").status(), 503, "{name}");
        assert_eq!(home.launches().len(), launches, "{name}");
        if launches > 0 {
            let reply = server.redeem(&home.code());
            assert!(reply.cookie().is_none(), "{name}: a failed launch's code");
        }
        let login = server.login();
        assert!(server.opens_data(login.cookie().expect(name)), "{name}");
    }
}

/// `xdg-open` without a desktop environment returns only when the browser
/// closes. That must not hold up the page or the token sign-in.
#[test]
fn an_opener_that_does_not_return_does_not_block_sign_in() {
    let home = Home::new();
    home.opener("sleep 15");
    let server = Server::start(&home);
    let begun = Instant::now();
    server.visit("/").assert_empty_handed("slow opener");
    let login = server.login();
    assert!(server.opens_data(login.cookie().expect("token sign-in")));
    assert!(begun.elapsed() < Duration::from_secs(12));
}

/// The address of the link the opener received, without the code.
fn link_authority(launch: &str) -> &str {
    let link = launch.split_once("http://").unwrap().1;
    link.split_once("/auth/exchange?code=").unwrap().0
}

/// Another process may hold a lock on the directory or on the lock file. An
/// existing token must start the server anyway, soon, and nothing may be
/// repaired or created without the lock.
#[test]
fn a_held_lock_does_not_stop_an_existing_token() {
    let secret = "ab".repeat(32);
    let hold = |path: PathBuf| {
        let file = fs::File::open(path).unwrap();
        file.lock().unwrap();
        file
    };
    let timed = |home: &Home| {
        let begun = Instant::now();
        let server = Server::start_with(home, |_| {});
        (server, begun.elapsed())
    };
    // About 2 s for the locks, on top of what a start takes on this machine.
    // The rest is room for a busy one.
    let (free, usual) = timed(&Home::new());
    drop(free.unwrap());
    let limit = usual + Duration::from_secs(4);
    for stored in [Some(secret.as_str()), Some("damaged"), None] {
        let home = Home::new();
        home.write(".credentials.lock", "", 0o600);
        if let Some(content) = stored {
            home.write("session-secret", content, 0o600);
        }
        let _lock = hold(home.aicx().join(".credentials.lock"));
        let _directory = hold(home.aicx());
        let (server, waited) = timed(&home);
        let server = server.unwrap_or_else(|log| panic!("{stored:?}: {log}"));
        assert!(waited < limit, "{stored:?}: {waited:?}");
        assert_eq!(server.bearer("/api/status"), 200, "{stored:?}");
        assert_ne!(server.bearer("/mcp"), 401, "{stored:?}");
        let login = server.login();
        let cookie = login.cookie().expect("sign-in").to_string();
        assert!(server.opens_data(&cookie), "{stored:?}");
        let now = fs::read_to_string(home.aicx().join("session-secret")).ok();
        assert_eq!(now.as_deref(), stored, "changed without the lock");
        let temporary = server.log().contains("process-only key");
        assert_eq!(temporary, stored != Some(&secret), "{stored:?}");
        drop(server);
        // A valid key was really used: the session outlives the process.
        let again = Server::start(&home);
        assert_eq!(again.opens_data(&cookie), !temporary, "{stored:?}");
    }

    // Without a token there is nothing safe to do. Fail soon and say where.
    let home = Home::new();
    fs::remove_file(home.aicx().join("auth-token")).unwrap();
    home.write(".credentials.lock", "", 0o600);
    let lock = hold(home.aicx().join(".credentials.lock"));
    let (server, waited) = timed(&home);
    let log = server.err().expect("started without a token");
    assert!(waited < limit, "{waited:?}");
    assert!(log.contains(".credentials.lock"), "{log}");
    assert!(!home.aicx().join("auth-token").exists());
    drop(lock);
    // A lock on the directory alone, which other accounts can take, is no
    // obstacle even to a first start.
    let _directory = hold(home.aicx());
    Server::start(&home);
    assert!(home.aicx().join("auth-token").exists());
}

#[test]
fn a_symlink_is_never_used_as_the_lock() {
    for token in [true, false] {
        let home = Home::new();
        let target = home.0.join("target");
        symlink(&target, home.aicx().join(".credentials.lock")).unwrap();
        if !token {
            fs::remove_file(home.aicx().join("auth-token")).unwrap();
        }
        let server = Server::start_with(&home, |_| {});
        assert!(!target.exists(), "created a file through the symlink");
        assert!(!home.aicx().join("session-secret").exists());
        match server {
            Ok(server) => {
                assert!(token, "created a token without the lock");
                assert_eq!(server.bearer("/api/status"), 200);
            }
            Err(log) => {
                assert!(!token, "{log}");
                assert!(log.contains(".credentials.lock"), "{log}");
                assert!(!home.aicx().join("auth-token").exists());
            }
        }
    }
}

/// `xdg-open` may run the browser in the foreground. The link must outlive the
/// wait for the opener, and only a real failure may revoke it.
#[test]
fn a_slow_opener_keeps_its_link_until_it_fails() {
    let home = Home::new();
    home.opener("sleep 15");
    let server = Server::start(&home);
    let page = server.visit("/");
    std::thread::sleep(Duration::from_secs(1));
    let signed_in = server.redeem(&home.code());
    assert!(
        signed_in.cookie().is_some(),
        "the opened tab got a dead link"
    );
    assert!(page.0.contains(WAITING_PAGE), "a browser did open");

    let home = Home::new();
    home.opener("sleep 5; exit 1");
    let server = Server::start(&home);
    assert_eq!(server.visit("/api/auth/local").status(), 202);
    let deadline = Instant::now() + Duration::from_secs(15);
    while server.visit("/api/auth/local").status() != 503 {
        assert!(Instant::now() < deadline, "the late failure went unnoticed");
        std::thread::sleep(Duration::from_millis(200));
    }
    assert!(
        server.redeem(&home.code()).cookie().is_none(),
        "not revoked"
    );
    assert_eq!(home.launches().len(), 1);
    // The opener names its record after its own process id. An exited child
    // keeps that id until the server collects it.
    let record = fs::read_dir(home.0.join("launches")).unwrap().next();
    let pid = record.unwrap().unwrap().path();
    let pid = pid.file_stem().unwrap().to_str().unwrap().parse().unwrap();
    // SAFETY: signal 0 only asks whether the process id is in use.
    let gone = unsafe { libc::kill(pid, 0) } == -1;
    assert!(gone, "the finished opener was not collected");
}

/// A link on another site must not open tabs here, and must not ask a
/// signed-in visitor to sign in.
#[test]
fn a_visit_from_another_site_launches_only_after_a_click() {
    let home = Home::new();
    let server = Server::start(&home);
    let login = server.login();
    let cookie = login.cookie().unwrap();
    let mut script = String::new();
    for path in ["/", "/auth"] {
        for site in ["cross-site", "same-site"] {
            let from = format!("{}Sec-Fetch-Site: {site}\r\n", server.host());
            let page = server.send("GET", path, &from, "");
            page.assert_empty_handed(site);
            assert_eq!(page.status(), 200);
            // The dashboard shell recovers from a 401 by asking for a launch.
            assert!(!page.0.contains("/api/auth/local"), "{path} {site}");
            for part in [
                "Open AICX in this browser",
                "<form action=\"/auth\" method=\"get\">",
                "id=\"login-token\"",
            ] {
                assert!(page.0.contains(part), "{path} {site}: no {part}");
            }
            assert_eq!(page.header("x-frame-options"), Some("DENY"));
            script = page.0.split("<script>").last().unwrap().to_string();

            let session = format!("{from}Cookie: {cookie}\r\n");
            let visit = server.send("GET", path, &session, "");
            visit.assert_empty_handed("signed-in visit");
            if path == "/" {
                assert_eq!(visit.status(), 200);
                assert!(!visit.0.contains("login-token"), "{site}: asks to sign in");
            } else {
                assert_eq!(visit.header("location"), Some("/"));
            }
        }
    }
    assert!(home.launches().is_empty(), "opened without a click");
    let click = format!("{}Sec-Fetch-Site: same-origin\r\n", server.host());
    let page = server.send("GET", "/auth?", &click, "");
    assert!(page.0.contains(WAITING_PAGE));
    assert_eq!(home.launches().len(), 1, "the button starts the hand-off");

    // Strict cookies are missing on the first request, so the page asks once.
    let script = script.split("</script>").next().unwrap();
    let output = node(&format!(
        r#"const run = async answer => {{
            const calls = [], gone = [], section = {{ hidden: true }}, h1 = {{}};
            const document = {{ querySelector: q => q === 'section' ? section : h1 }};
            const location = {{ replace: to => gone.push(to) }};
            const fetch = async url => {{ calls.push(url); return answer(); }};
            {script}
            await new Promise(resolve => setTimeout(resolve, 50));
            console.log(`${{calls}} -> ${{gone}}, form: ${{!section.hidden}}`);
        }};
        (async () => {{
            await run(() => ({{ status: 204 }}));
            await run(() => ({{ status: 401 }}));
            await run(() => {{ throw new TypeError('blocked'); }});
        }})();"#
    ));
    if let Some(output) = output {
        assert_eq!(
            output,
            "/api/auth/session -> /, form: false\n\
             /api/auth/session -> , form: true\n\
             /api/auth/session -> , form: true\n"
        );
    }
}

/// The waiting tab signs in only when the link has a name it can share cookies
/// with, and a request header must never reach the link.
#[test]
fn the_link_uses_a_known_loopback_name() {
    for host in ["127.0.0.1", "::1"] {
        if TcpListener::bind((host, 0)).is_err() {
            eprintln!("[skip] this machine has no {host}");
            continue;
        }
        for name in ["", "localhost", "LocalHost"] {
            let home = Home::new();
            let server = Server::start_on(&home, host, |_| {}).unwrap();
            let literal = server.authority();
            let localhost = format!("localhost:{}", server.port);
            let port = server.port;
            let other = if host == "::1" { "127.0.0.1" } else { "[::1]" };
            for foreign in [
                format!("{other}:{port}"),
                format!("localhost.example.org:{port}"),
                format!("localhost:{port}/x:{port}"),
                format!("user@localhost:{port}"),
            ] {
                let reply = server.send(
                    "GET",
                    "/api/auth/local",
                    &format!("Host: {foreign}\r\n"),
                    "",
                );
                assert_ne!(reply.status(), 202, "{foreign}");
            }
            assert!(home.launches().is_empty());
            let opened = if name.is_empty() {
                literal.clone()
            } else {
                format!("{name}:{port}")
            };
            // The server may first send the browser to another name.
            let mut waiting = opened.clone();
            let mut page = server.send("GET", "/", &format!("Host: {opened}\r\n"), "");
            if let Some(target) = page.header("location") {
                let target = target.strip_prefix("http://").expect(&opened);
                waiting = target.trim_end_matches('/').to_string();
                page = server.send("GET", "/", &format!("Host: {waiting}\r\n"), "");
            }
            assert!(page.0.contains(WAITING_PAGE), "{opened}");
            let launch = home.launches().join("");
            let link = link_authority(&launch);
            assert_eq!(
                link,
                waiting.to_lowercase(),
                "the waiting tab cannot sign in"
            );
            assert!([&localhost, &literal].contains(&&link.to_string()));
            let path = format!("/auth/exchange?code={}", home.code());
            let signed_in = server.send("GET", &path, &format!("Host: {link}\r\n"), "");
            assert!(server.opens_data(signed_in.cookie().expect(&opened)));
        }
    }
}

/// `None` when this machine has no Node. Hosted CI must have it.
fn node(script: &str) -> Option<String> {
    let Ok(output) = Command::new("node").arg("-e").arg(script).output() else {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "CI has node");
        eprintln!("[skip] page script: `node` not on PATH");
        return None;
    };
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{errors}");
    Some(String::from_utf8(output.stdout).unwrap())
}

/// The waiting page, run in Node on a virtual clock.
#[test]
fn waiting_page_continues_by_itself_or_shows_the_form_after_ten_seconds() {
    let home = Home::new();
    let page = Server::start(&home).visit("/auth").0;
    let script = page.split("<script>").last().unwrap();
    let script = script.split("</script>").next().unwrap();
    let harness = format!(
        r#"const run = async signedInAt => {{
            let now = 0, gone = null, formAt = null; const queue = [];
            const section = {{ get hidden() {{ return formAt === null; }}, set hidden(v) {{ if (!v) formAt = now; }} }};
            const h1 = {{ textContent: '' }};
            const document = {{ querySelector: q => q === 'section' ? section : h1 }};
            const location = {{ replace: to => {{ gone = `${{to}} at ${{now}}`; }} }};
            const setTimeout = (f, d) => {{ const t = {{ f, at: now + d }}; queue.push(t); return t; }};
            const clearTimeout = t => queue.splice(queue.indexOf(t), 1);
            const fetch = async () => ({{ ok: now >= signedInAt }});
            {script}
            while (queue.length && gone === null) {{
                queue.sort((a, b) => a.at - b.at);
                const t = queue.shift(); now = t.at; t.f();
                await new Promise(r => setImmediate(r));
            }}
            console.log(`gone: ${{gone}}, form: ${{formAt}}, reason: ${{h1.textContent !== ''}}`);
        }};
        (async () => {{ await run(1200); await run(Infinity); }})();"#
    );
    if let Some(output) = node(&harness) {
        assert_eq!(
            output,
            "gone: / at 1500, form: null, reason: false\ngone: null, form: 10000, reason: true\n"
        );
    }
}

/// Every token file 0.17.5 could read must survive the upgrade untouched.
#[test]
fn an_existing_token_keeps_working_whatever_its_mode() {
    type Prepare = fn(&Home);
    let link: Prepare = |home| {
        home.write("kept-elsewhere", TOKEN, 0o600);
        fs::remove_file(home.aicx().join("auth-token")).unwrap();
        symlink("kept-elsewhere", home.aicx().join("auth-token")).unwrap();
    };
    let read_only: Prepare =
        |home| fs::set_permissions(home.aicx(), fs::Permissions::from_mode(0o500)).unwrap();
    let cases: [(&str, Prepare, bool); 5] = [
        ("0600", |home| home.write("auth-token", TOKEN, 0o600), false),
        ("0644", |home| home.write("auth-token", TOKEN, 0o644), true),
        ("0640", |home| home.write("auth-token", TOKEN, 0o640), true),
        ("symlink", link, false),
        ("read-only home", read_only, false),
    ];
    for (name, prepare, warns) in cases {
        let home = Home::new();
        prepare(&home);
        let path = home.aicx().join("auth-token");
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        let linked = fs::read_link(&path).ok();
        let server =
            Server::start_with(&home, |_| {}).unwrap_or_else(|log| panic!("{name}: {log}"));
        assert_eq!(server.bearer("/api/status"), 200, "{name}");
        assert_ne!(server.bearer("/mcp"), 401, "{name}");
        let login = server.login();
        assert!(server.opens_data(login.cookie().expect(name)), "{name}");
        let log = server.log();
        let warned = log
            .lines()
            .any(|line| line.contains(&path.display().to_string()) && line.contains("chmod 600"));
        assert_eq!(warned, warns, "{name}: {log}");
        assert!(!log.contains(TOKEN), "{name}: the log prints the token");
        assert_eq!(fs::read_to_string(&path).unwrap(), TOKEN, "{name}");
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode(), mode);
        assert_eq!(fs::read_link(&path).ok(), linked, "{name}");
    }
}

#[test]
fn a_new_token_is_never_written_through_a_symlink() {
    for target_exists in [false, true] {
        let home = Home::new();
        let target = home.0.join("target");
        if target_exists {
            fs::write(&target, "").unwrap();
        }
        fs::remove_file(home.aicx().join("auth-token")).unwrap();
        symlink(&target, home.aicx().join("auth-token")).unwrap();
        // Starting or refusing are both acceptable here. Writing is not.
        let _server = Server::start_with(&home, |_| {});
        let written = fs::read_to_string(&target).unwrap_or_default();
        assert_eq!(written, "", "a token went through the symlink");
        assert_eq!(target.exists(), target_exists);
    }
}

/// On Linux a browser may expose the link in its arguments, so another account
/// can hold a valid code. It must neither work there nor be used up.
#[cfg(target_os = "linux")]
#[test]
fn another_account_cannot_redeem_or_spend_the_code() {
    // SAFETY: geteuid has no preconditions.
    let root = unsafe { libc::geteuid() } == 0;
    if !root && std::env::var_os("GITHUB_ACTIONS").is_none() {
        eprintln!("[skip] needs root or a hosted CI runner to act as another account");
        return;
    }
    for host in ["127.0.0.1", "::1"] {
        if TcpListener::bind((host, 0)).is_err() {
            eprintln!("[skip] this machine has no {host}");
            continue;
        }
        let home = Home::new();
        let server = Server::start_on(&home, host, |_| {}).unwrap();
        assert_eq!(server.visit("/api/auth/local").status(), 202);
        let code = home.code();
        let url = format!("http://{}/auth/exchange?code={code}", server.authority());
        let curl = ["-s", "-i", "--max-time", "20", &url];
        let output = if root {
            use std::os::unix::process::CommandExt;
            Command::new("curl").args(curl).uid(65534).output()
        } else {
            Command::new("sudo")
                .args(["-n", "-u", "nobody", "curl"])
                .args(curl)
                .output()
        }
        .expect("run curl as another account");
        let reply = String::from_utf8_lossy(&output.stdout).to_lowercase();
        assert!(reply.contains("location: /auth\r\n"), "{output:?}");
        assert!(!reply.contains("set-cookie"), "another account signed in");
        assert!(
            server.redeem(&code).cookie().is_some(),
            "the refusal used up the owner's code"
        );
    }
}

/// C1. "localhost" covers two addresses and the server owns only one. Another
/// account can listen on the other and receive the code, so a link must name
/// the address the server is bound to.
#[test]
fn a_link_never_names_an_address_the_server_does_not_own() {
    let home = Home::new();
    let server = Server::start(&home);
    let headers = format!("Host: localhost:{}\r\n", server.port);
    server.send("GET", "/api/auth/local", &headers, "");
    for launch in home.launches() {
        assert_eq!(link_authority(&launch), server.authority());
    }
}
