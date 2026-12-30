// App-only integration surface: compiled to an empty target under the slim
// `loctree-consumer` profile (`--no-default-features`).
#![cfg(feature = "app")]

//! Local requests may start a hand-off, but only login and one-time
//! exchange responses can start a session.
//!
//! The in-process tests drive the public router over a private AICX_HOME, so
//! the real `session-secret` file is created and read. The last test runs the
//! real `aicx-mcp` binary.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use aicx::{
    auth::{AuthConfig, AuthSource},
    dashboard::DashboardScope,
    dashboard_server::{
        DashboardCorsPolicy, DashboardServerConfig, dashboard_router_deferred, login_url,
    },
};
use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Method, Request, StatusCode, header},
};
use std::{
    fs,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};
use tower::ServiceExt;

const PORT: u16 = 8045;
const TOKEN: &str = "master-token-that-must-never-leave-the-server";
const V4: &str = "127.0.0.1:49152";
const V6: &str = "[::1]:49152";
const REMOTE: &str = "203.0.113.5:49152";
const PATHS: [&str; 3] = ["/", "/auth", "/api/auth/local"];

/// A private AICX_HOME, removed on drop even when an assertion fails.
struct Home(PathBuf);

impl Home {
    fn new(name: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "aicx-local-signin-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).expect("fresh home");
        Self(root)
    }

    fn secret(&self) -> PathBuf {
        self.0.join("session-secret")
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn auth_config(token: &str) -> AuthConfig {
    AuthConfig {
        token: Some(token.to_string()),
        source: AuthSource::Cli,
    }
}

/// One server start: the token and the persisted secret are read here.
async fn start(home: &Path, bind: &str, token: &str) -> anyhow::Result<Router> {
    let host: IpAddr = bind.parse().expect("bind address");
    dashboard_router_deferred(
        DashboardServerConfig {
            aicx_home: home.to_path_buf(),
            scope: DashboardScope::default(),
            title: "Local sign-in".into(),
            preview_chars: 120,
            artifact_path: home.join("dashboard.html"),
            cors_policy: if host.is_loopback() {
                DashboardCorsPolicy::Local
            } else {
                DashboardCorsPolicy::Tailscale
            },
            host,
            port: PORT,
            auth: auth_config(token),
            allow_no_origin: true,
        },
        true,
    )
    .await
}

struct Reply {
    status: StatusCode,
    location: Option<String>,
    set_cookie: Option<String>,
}

impl Reply {
    /// `aicx_session=<value>`, ready to be sent back.
    fn cookie(&self) -> Option<&str> {
        self.set_cookie.as_deref()?.split(';').next()
    }
}

/// Send one request and prove on the way out that the master token is in
/// neither the headers nor the body.
async fn send(
    app: &Router,
    method: Method,
    uri: &str,
    peer: Option<&str>,
    headers: &[(&str, &str)],
    body: &str,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(Body::from(body.to_string())).expect("request");
    if let Some(peer) = peer {
        let peer: SocketAddr = peer.parse().expect("peer");
        request.extensions_mut().insert(ConnectInfo(peer));
    }
    let response = app.clone().oneshot(request).await.expect("response");
    let (parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, 8 * 1024 * 1024)
        .await
        .expect("body");
    let rendered = format!("{:?}{}", parts.headers, String::from_utf8_lossy(&bytes));
    assert!(
        !rendered.contains(TOKEN),
        "{uri}: response exposes the master token"
    );
    let text = |name: header::HeaderName| {
        parts
            .headers
            .get(name)
            .map(|value| value.to_str().expect("ascii header").to_string())
    };
    Reply {
        status: parts.status,
        location: text(header::LOCATION),
        set_cookie: text(header::SET_COOKIE),
    }
}

async fn api_status(app: &Router, name: &str, value: &str) -> StatusCode {
    send(
        app,
        Method::GET,
        "/api/status",
        Some(V4),
        &[(name, value)],
        "",
    )
    .await
    .status
}

async fn sign_in(app: &Router) -> String {
    let reply = send(
        app,
        Method::POST,
        "/api/auth/login",
        Some(V4),
        &[
            ("content-type", "application/json"),
            ("x-ai-contexters-action", "regenerate"),
        ],
        &serde_json::json!({"token":TOKEN}).to_string(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    let attributes = reply.set_cookie.as_deref().expect("signed in");
    for part in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=2592000"] {
        assert!(attributes.split("; ").any(|have| have == part));
    }
    reply.cookie().expect("login session").to_string()
}

type Row<'a> = (
    &'a str,
    Method,
    Option<&'a str>,
    Vec<(&'a str, &'a str)>,
    bool,
);

#[tokio::test]
async fn local_navigation_never_issues_a_session_without_credentials() {
    let host = ("host", "localhost:8045");
    let get = |name, peer, headers, eligible| (name, Method::GET, peer, headers, eligible);
    let rows: Vec<Row> = vec![
        get("v4 peer", Some(V4), vec![host], true),
        get("v6 peer", Some(V6), vec![host], true),
        get("missing peer", None, vec![host], false),
        get("remote peer", Some(REMOTE), vec![host], false),
        get(
            "Host 127.0.0.1",
            Some(V4),
            vec![("host", "127.0.0.1:8045")],
            true,
        ),
        get("Host [::1]", Some(V6), vec![("host", "[::1]:8045")], true),
        get(
            "wrong port",
            Some(V4),
            vec![("host", "localhost:8046")],
            false,
        ),
        get("missing port", Some(V4), vec![("host", "localhost")], false),
        get(
            "v6 literal, missing port",
            Some(V6),
            vec![("host", "[::1]")],
            false,
        ),
        get("missing Host", Some(V4), vec![], false),
        get(
            "foreign Host",
            Some(V4),
            vec![("host", "example.org:8045")],
            false,
        ),
        get(
            "foreign Host, loopback prefix",
            Some(V4),
            vec![("host", "localhost.example.org:8045")],
            false,
        ),
        get("duplicate Host", Some(V4), vec![host, host], false),
        get(
            "duplicate Host, foreign second",
            Some(V4),
            vec![host, ("host", "example.org:8045")],
            false,
        ),
        get(
            "Forwarded",
            Some(V4),
            vec![host, ("forwarded", "for=203.0.113.5")],
            false,
        ),
        get(
            "X-Forwarded-For",
            Some(V4),
            vec![host, ("x-forwarded-for", "203.0.113.5")],
            false,
        ),
        get(
            "X-Forwarded-For naming loopback",
            Some(V4),
            vec![host, ("x-forwarded-for", "127.0.0.1")],
            false,
        ),
        get(
            "X-Real-IP",
            Some(V4),
            vec![host, ("x-real-ip", "203.0.113.5")],
            false,
        ),
        get(
            "fetch site none",
            Some(V4),
            vec![host, ("sec-fetch-site", "none")],
            true,
        ),
        get(
            "fetch site same-origin",
            Some(V4),
            vec![host, ("sec-fetch-site", "same-origin")],
            true,
        ),
        get(
            "fetch site same-site",
            Some(V4),
            vec![host, ("sec-fetch-site", "same-site")],
            false,
        ),
        get(
            "fetch site cross-site",
            Some(V4),
            vec![host, ("sec-fetch-site", "cross-site")],
            false,
        ),
        get(
            "fetch site duplicated",
            Some(V4),
            vec![host, ("sec-fetch-site", "none"), ("sec-fetch-site", "none")],
            false,
        ),
        ("HEAD", Method::HEAD, Some(V4), vec![host], false),
        ("POST", Method::POST, Some(V4), vec![host], false),
    ];

    let home = Home::new("who");
    let app = start(&home.0, "127.0.0.1", TOKEN).await.expect("router");
    let mut wrong = Vec::new();
    for path in PATHS {
        for (name, method, peer, headers, eligible) in &rows {
            let reply = send(&app, method.clone(), path, *peer, headers, "").await;
            let mut ok = reply.set_cookie.is_none() && reply.location.is_none();
            if *eligible {
                // In-process routers have no bound desktop launcher.
                ok &= match path {
                    "/" | "/auth" => reply.status == StatusCode::OK,
                    _ => reply.status == StatusCode::SERVICE_UNAVAILABLE,
                };
            } else if path == "/api/auth/local" {
                // The frontend shows the paste form only when this is refused.
                ok &= reply.status
                    == if *method == Method::GET {
                        StatusCode::UNAUTHORIZED
                    } else {
                        StatusCode::METHOD_NOT_ALLOWED
                    };
            }
            if !ok {
                wrong.push(format!(
                    "{path} / {name}: expected no session, eligible={eligible}, got {} {:?}",
                    reply.status, reply.set_cookie
                ));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[tokio::test]
async fn wildcard_bind_never_starts_a_handoff() {
    let home = Home::new("wildcard");
    let app = start(&home.0, "0.0.0.0", TOKEN).await.expect("router");
    for path in PATHS {
        for (peer, host) in [
            (V4, "127.0.0.1:8045"),
            (REMOTE, "127.0.0.1:8045"),
            (REMOTE, "192.0.2.10:8045"),
            (V4, "0.0.0.0:8045"),
        ] {
            let reply = send(&app, Method::GET, path, Some(peer), &[("host", host)], "").await;
            assert!(reply.set_cookie.is_none(), "{path} peer={peer} host={host}");
            if path == "/api/auth/local" {
                assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
            }
        }
    }
}

#[tokio::test]
async fn sessions_outlive_a_restart_until_a_credential_rotates() {
    let home = Home::new("restart");
    let first = start(&home.0, "127.0.0.1", TOKEN)
        .await
        .expect("first start");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(home.secret()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "session-secret must be private");
    }
    let cookie = sign_in(&first).await;
    assert_eq!(api_status(&first, "cookie", &cookie).await, StatusCode::OK);
    drop(first);

    let again = start(&home.0, "127.0.0.1", TOKEN).await.expect("restart");
    assert_eq!(api_status(&again, "cookie", &cookie).await, StatusCode::OK);

    let new_token = start(&home.0, "127.0.0.1", "rotated-token").await.unwrap();
    assert_eq!(
        api_status(&new_token, "cookie", &cookie).await,
        StatusCode::UNAUTHORIZED,
        "a rotated token must end old sessions"
    );

    fs::remove_file(home.secret()).unwrap();
    let new_secret = start(&home.0, "127.0.0.1", TOKEN).await.unwrap();
    assert_eq!(
        api_status(&new_secret, "cookie", &cookie).await,
        StatusCode::UNAUTHORIZED,
        "a rotated session-secret must end old sessions"
    );
    let bearer = format!("Bearer {TOKEN}");
    assert_eq!(
        api_status(&new_secret, "authorization", &bearer).await,
        StatusCode::OK,
        "Bearer does not depend on the session secret"
    );
}

#[tokio::test]
async fn login_exchange_and_logout_never_echo_the_master_token() {
    let home = Home::new("flows");
    let app = start(&home.0, "127.0.0.1", TOKEN).await.expect("router");
    let action = ("x-ai-contexters-action", "regenerate");

    // `send` checks every body and header; the launch URL is checked here.
    let launch = login_url("127.0.0.1".parse().unwrap(), PORT, &auth_config(TOKEN));
    assert!(!launch.contains(TOKEN), "launch URL carries the token");
    let uri = launch.trim_start_matches("http://127.0.0.1:8045");
    let exchanged = send(&app, Method::GET, uri, Some(V4), &[], "").await;
    if cfg!(target_os = "linux") {
        // The in-process router has no client socket whose UID can be verified.
        assert_eq!(exchanged.location.as_deref(), Some("/auth"));
        assert!(exchanged.cookie().is_none());
        assert!(aicx::auth::consume_login_nonce(
            uri.split_once("code=").unwrap().1
        ));
    } else {
        assert_eq!(exchanged.location.as_deref(), Some("/"));
        assert!(exchanged.cookie().is_some());
    }

    let json = ("content-type", "application/json");
    for (token, expected) in [(TOKEN, StatusCode::OK), ("wrong", StatusCode::UNAUTHORIZED)] {
        let body = serde_json::json!({ "token": token }).to_string();
        let reply = send(
            &app,
            Method::POST,
            "/api/auth/login",
            Some(V4),
            &[action, json],
            &body,
        )
        .await;
        assert_eq!(reply.status, expected);
        assert_eq!(reply.cookie().is_some(), expected == StatusCode::OK);
    }

    let logout = send(
        &app,
        Method::POST,
        "/api/auth/logout",
        Some(V4),
        &[action],
        "",
    )
    .await;
    assert_eq!(logout.status, StatusCode::OK);
    assert_eq!(logout.cookie(), Some("aicx_session="));
    assert!(logout.set_cookie.unwrap().ends_with("Max-Age=0"));
    assert_eq!(
        api_status(&app, "cookie", "aicx_session=").await,
        StatusCode::UNAUTHORIZED
    );
}

/// The exchange refuses a request it cannot place on this machine, and the
/// refusal leaves the code for the owner. The listener never sees such a peer
/// on a loopback bind, so this is checked on the router.
#[tokio::test]
async fn a_refused_exchange_leaves_the_code_usable() {
    let home = Home::new("refused");
    let app = start(&home.0, "127.0.0.1", TOKEN).await.expect("router");
    for (method, peer) in [
        (Method::GET, Some(REMOTE)),
        (Method::GET, None),
        (Method::HEAD, Some(V4)),
    ] {
        let launch = login_url("127.0.0.1".parse().unwrap(), PORT, &auth_config(TOKEN));
        let uri = launch.trim_start_matches("http://127.0.0.1:8045");
        let reply = send(&app, method.clone(), uri, peer, &[], "").await;
        assert!(reply.set_cookie.is_none(), "{method} from {peer:?}");
        assert_ne!(reply.location.as_deref(), Some("/"));
        let code = uri.split_once("code=").unwrap().1;
        assert!(
            aicx::auth::consume_login_nonce(code),
            "{method} from {peer:?} used up the code"
        );
    }
}

/// A session value for `issued`, signed the way the server signs it.
fn session_cookie(secret: &Path, token: &str, issued: i64) -> String {
    use sha2::Digest;
    let mut key = [0; 32];
    let hex = fs::read_to_string(secret).unwrap();
    hex::decode_to_slice(hex.trim(), &mut key).unwrap();
    let mut mac = blake3::Hasher::new_keyed(&key);
    mac.update(b"aicx-dashboard-session-v2");
    mac.update(&sha2::Sha256::digest(token.as_bytes()));
    mac.update(&issued.to_be_bytes());
    format!("aicx_session={issued}.{}", mac.finalize().to_hex())
}

/// Each age has a minute of slack, and passing time only moves it further into
/// the asserted side, except for the "just under" rows.
#[tokio::test]
async fn a_session_renews_after_fifteen_days_and_ends_after_thirty() {
    const DAY: i64 = 24 * 60 * 60;
    let home = Home::new("ages");
    let app = start(&home.0, "127.0.0.1", TOKEN).await.expect("router");
    let craft = |issued| session_cookie(&home.secret(), TOKEN, issued);

    // The crafted value is the server's own value, not a lookalike.
    let issued = sign_in(&app).await;
    let stamp = issued.trim_start_matches("aicx_session=");
    let stamp = stamp.split_once('.').unwrap().0.parse().unwrap();
    assert_eq!(craft(stamp), issued);

    let now = chrono::Utc::now().timestamp();
    let visit = async |cookie: &str, method| {
        let headers = [("cookie", cookie)];
        send(&app, method, "/api/status", Some(V4), &headers, "").await
    };
    for (name, age, valid, renewed) in [
        ("new", 0, true, false),
        ("just under 15 days", 15 * DAY - 60, true, false),
        ("just over 15 days", 15 * DAY + 60, true, true),
        ("just under 30 days", 30 * DAY - 60, true, true),
        ("30 days", 30 * DAY, false, false),
        ("from the future", -60, false, false),
    ] {
        let cookie = craft(now - age);
        let reply = visit(&cookie, Method::GET).await;
        assert_eq!(reply.status == StatusCode::OK, valid, "{name}");
        assert_eq!(reply.set_cookie.is_some(), renewed, "{name}: renewal");
        if let Some(fresh) = reply.cookie() {
            assert_ne!(fresh, cookie, "{name}");
            let again = visit(fresh, Method::GET).await;
            assert_eq!(again.status, StatusCode::OK, "{name}: renewed session");
            assert!(again.set_cookie.is_none(), "{name}: renewed twice");
        }
    }

    // An old session cannot be made younger without the key.
    let old = craft(now - 31 * DAY);
    let mac = old.split_once('.').unwrap().1;
    let valid = craft(now);
    let flipped = if valid.ends_with('0') { "1" } else { "0" };
    for (name, cookie) in [
        ("altered time", format!("aicx_session={now}.{mac}")),
        (
            "altered MAC",
            format!("{}{flipped}", &valid[..valid.len() - 1]),
        ),
        ("short MAC", valid[..valid.len() - 1].to_string()),
        ("no MAC", format!("aicx_session={now}")),
        ("other token", session_cookie(&home.secret(), "other", now)),
    ] {
        let reply = visit(&cookie, Method::GET).await;
        assert_eq!(reply.status, StatusCode::UNAUTHORIZED, "{name}");
        assert!(reply.set_cookie.is_none(), "{name}");
    }
}

/// Servers that start together must agree on one token and one secret, both
/// when nothing exists yet and when a damaged secret has to be replaced.
#[test]
fn servers_started_together_share_one_token_and_one_secret() {
    for damaged in [false, true] {
        let home = Home::new("together");
        if damaged {
            private(&home.0.join("auth-token"), TOKEN);
            private(&home.secret(), "damaged");
        }
        let starting: Vec<_> = (0..12).map(|_| Server::spawn(&home.0)).collect();
        let servers: Vec<_> = starting.into_iter().map(Server::ready).collect();
        let token = fs::read_to_string(home.0.join("auth-token")).unwrap();
        let now = chrono::Utc::now().timestamp();
        let cookie = session_cookie(&home.secret(), token.trim(), now);
        for (index, server) in servers.iter().enumerate() {
            let bearer = format!("Authorization: Bearer {}\r\n", token.trim());
            assert_eq!(server.get("/api/status", &bearer).0, 200, "token {index}");
            let session = format!("Cookie: {cookie}\r\n");
            assert_eq!(server.get("/api/status", &session).0, 200, "secret {index}");
        }
    }
}

/// Repair malformed regular files, leave non-files alone and keep bearer access.
#[tokio::test]
async fn damaged_session_secret_keeps_bearer_available() {
    let valid = "ab".repeat(32);
    let non_hex = "zz".repeat(32);
    type Damage<'a> = Box<dyn Fn(&Path) + 'a>;
    let write = |content: String| -> Damage { Box::new(move |path| private(path, &content)) };
    let mut cases: Vec<(&str, Damage)> = vec![
        ("empty", write(String::new())),
        ("too short", write(valid[..63].to_string())),
        ("too long", write(format!("{valid}a"))),
        ("not hex", write(non_hex.clone())),
    ];
    cases.push(("directory", Box::new(|path| fs::create_dir(path).unwrap())));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        cases.push((
            "mode 0644",
            Box::new(|path| {
                private(path, &valid);
                fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
            }),
        ));
        cases.push((
            "symlink to a valid secret",
            Box::new(|path| {
                let target = path.with_file_name("elsewhere");
                private(&target, &valid);
                symlink(target, path).unwrap();
            }),
        ));
        cases.push((
            "dangling symlink",
            Box::new(|path| symlink(path.with_file_name("nowhere"), path).unwrap()),
        ));
    }

    for (name, damage) in &cases {
        let home = Home::new("damaged");
        damage(&home.secret());
        let before = fs::read(home.secret()).ok();
        let regular = fs::symlink_metadata(home.secret()).unwrap().is_file();
        private(&home.0.join("auth-token"), TOKEN);
        let server = Server::start(&home.0);
        let log = fs::read_to_string(&server.log).unwrap();
        assert!(
            log.contains(&home.secret().display().to_string()),
            "{name}: missing secret path"
        );
        for content in [&valid[..63], &non_hex[..]] {
            assert!(!log.contains(content), "{name}: warning prints the secret");
        }
        assert_eq!(
            server
                .get("/api/status", &format!("Authorization: Bearer {TOKEN}\r\n"))
                .0,
            200
        );
        let bearer = format!("Authorization: Bearer {TOKEN}\r\n");
        assert_ne!(server.get("/mcp", &bearer).0, 401, "{name}: MCP");
        let cookie = server.login();
        let session = format!("Cookie: {cookie}\r\n");
        assert_eq!(server.get("/api/status", &session).0, 200, "{name}");
        // A key that others could read or place there must not sign sessions.
        let now = chrono::Utc::now().timestamp();
        private(&home.0.join("known"), &valid);
        let forged = session_cookie(&home.0.join("known"), TOKEN, now);
        let forged = format!("Cookie: {forged}\r\n");
        assert_eq!(server.get("/api/status", &forged).0, 401, "{name}: old key");
        drop(server);
        let app = start(&home.0, "127.0.0.1", TOKEN).await.unwrap();
        if regular {
            assert_ne!(fs::read(home.secret()).ok(), before, "{name}: not replaced");
            let cookie = sign_in(&app).await;
            assert_eq!(api_status(&app, "cookie", &cookie).await, StatusCode::OK);
        } else {
            assert_eq!(
                fs::read(home.secret()).ok(),
                before,
                "{name}: entry changed"
            );
            assert!(!fs::symlink_metadata(home.secret()).unwrap().is_file());
            let cookie = sign_in(&app).await;
            assert_eq!(api_status(&app, "cookie", &cookie).await, StatusCode::OK);
        }
    }

    // Control: the same writer with a good value starts.
    let home = Home::new("intact");
    private(&home.secret(), &valid);
    assert!(start(&home.0, "127.0.0.1", TOKEN).await.is_ok(), "intact");
}

/// The browser side of a 401: ask the local endpoint once, retry once, and show
/// the paste form only when that did not help. Runs the served script in Node.
#[tokio::test]
async fn frontend_recovers_locally_before_it_shows_the_paste_form() {
    let home = Home::new("frontend");
    let app = start(&home.0, "127.0.0.1", TOKEN).await.expect("router");
    let request = Request::get("/").body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    let bytes = axum::body::to_bytes(response.into_body(), 8 * 1024 * 1024)
        .await
        .unwrap();
    let page = String::from_utf8(bytes.to_vec()).unwrap();
    let start = page.find("const waitForBrowser").expect("recovery state");
    let call = page[start..].find("const apiFetch").expect("apiFetch");
    let length = call
        + page[start + call..]
            .find("\n  };\n")
            .expect("end of apiFetch")
        + 6;
    let script = format!(
        r#"{}
        let calls, shown, session, local, checks;
        globalThis.document = {{ createElement: () => ({{ style: {{}}, remove() {{}} }}), body: {{ appendChild() {{}} }} }};
        const timer = setTimeout;
        globalThis.setTimeout = (f, ms) => timer(f, ms / 20);
        AbortSignal.timeout = ms => {{ const c = new AbortController(); timer(() => c.abort(), ms / 20); return c.signal; }};
        const showLogin = text => shown.push(text);
        globalThis.fetch = async url => {{
            calls.push(url);
            if (url === '/api/auth/session') {{
                if (local === 'opens' && ++checks === 3) session = true;
                return {{ ok: session }};
            }}
            if (url === '/api/auth/local' && ['opens', 'opens elsewhere'].includes(local)) return {{ status: 202 }};
            if (url === '/api/auth/local' && local === 'no desktop') return {{ status: 503 }};
            if (url === '/api/auth/local') {{
                if (local === 'grants') session = true;
                return {{ ok: local !== 'refuses', status: local === 'refuses' ? 401 : 204 }};
            }}
            return {{ status: session ? 200 : 401 }};
        }};
        const run = async (mode, signedIn, urls) => {{
            calls = []; shown = []; checks = 0; session = signedIn; local = mode;
            const done = await Promise.allSettled(urls.map(url => apiFetch(url)));
            return [done.map(d => d.value ? d.value.status : d.reason.status),
                calls.filter(url => url === '/api/auth/local').length, shown.length,
                shown.some(text => /expired/i.test(text))].join(' ');
        }};
        (async () => {{
            console.log(await run('grants', true, ['/a']));
            console.log(await run('grants', false, ['/a']));
            console.log(await run('grants', false, ['/a', '/b', '/c']));
            console.log(await run('refuses', false, ['/a']));
            console.log(await run('cookie-blocked', false, ['/a']));
            console.log(await run('opens', false, ['/a', '/b']));
            console.log(`${{await run('opens elsewhere', false, ['/a'])}} ${{/10 seconds/.test(shown[0])}}`);
            console.log(`${{await run('no desktop', false, ['/a'])}} ${{/No desktop/.test(shown[0])}}`);
        }})();"#,
        &page[start..start + length]
    );
    let Ok(output) = Command::new("node").arg("-e").arg(script).output() else {
        assert!(std::env::var_os("GITHUB_ACTIONS").is_none(), "CI has node");
        eprintln!("[skip] frontend recovery test: `node` not on PATH");
        return;
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // Columns: final statuses, local calls, paste forms shown, says "expired".
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        [
            "200 0 0 false",
            "200 1 0 false",
            "200,200,200 1 0 false",
            "401 1 1 false",
            "401 1 1 false",
            "200,200 1 0 false",
            "401 1 1 false true",
            "401 1 1 false true",
        ]
    );
}

fn private(path: &Path, content: &str) {
    fs::write(path, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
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

/// The real `aicx-mcp` process, stopped on drop.
struct Server {
    child: Child,
    home: PathBuf,
    port: u16,
    log: PathBuf,
}

impl Server {
    fn start(home: &Path) -> Self {
        Self::spawn(home).ready()
    }

    fn spawn(home: &Path) -> Self {
        let port = free_port("127.0.0.1");
        // Two servers can draw the same port. In a shared file the loser's
        // error would overwrite the line the winner is waiting for.
        static STARTED: AtomicUsize = AtomicUsize::new(0);
        let log = home.join(format!(
            "server-{}.log",
            STARTED.fetch_add(1, Ordering::Relaxed)
        ));
        let output = fs::File::create(&log).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_aicx-mcp"))
            .args(["--transport", "http", "--port", &port.to_string()])
            .env("AICX_HOME", home)
            .env("HOME", home)
            .env_remove("AICX_HTTP_AUTH_TOKEN")
            .env("AICX_ONBOARDING_NO_OPEN", "1")
            .stdin(Stdio::null())
            .stdout(output.try_clone().unwrap())
            .stderr(output)
            .spawn()
            .expect("start aicx-mcp");
        Self {
            child,
            home: home.to_path_buf(),
            port,
            log,
        }
    }

    fn ready(mut self) -> Self {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let log = fs::read_to_string(&self.log).unwrap();
            if log.contains(LISTENING) {
                return self;
            }
            let exited = self.child.try_wait().unwrap();
            if exited.is_some() && lost_the_port(&log) {
                return Self::start(&self.home);
            }
            assert!(
                exited.is_none() && Instant::now() < deadline,
                "aicx-mcp did not listen ({exited:?}): {log}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    fn login(&self) -> String {
        let headers = format!(
            "Content-Type: application/json\r\nx-ai-contexters-action: regenerate\r\nOrigin: http://127.0.0.1:{}\r\n",
            self.port
        );
        let body = serde_json::json!({ "token": TOKEN }).to_string();
        let (status, reply) = self.request("POST", "/api/auth/login", &headers, &body);
        assert_eq!(status, 200);
        reply
            .lines()
            .find_map(|line| line.strip_prefix("set-cookie: "))
            .and_then(|value| value.split(';').next())
            .expect("token login is signed in")
            .to_string()
    }

    /// Status code and raw response of one HTTP/1.1 GET over a real socket.
    fn get(&self, path: &str, header: &str) -> (u16, String) {
        self.request("GET", path, header, "")
    }

    fn request(&self, method: &str, path: &str, header: &str, body: &str) -> (u16, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\nContent-Length: {}\r\n{header}\r\n{body}",
            self.port,body.len()
        )
        .unwrap();
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).unwrap();
        let text = String::from_utf8_lossy(&raw).into_owned();
        assert!(!text.contains(TOKEN), "{path}: response exposes the token");
        let status = text.split(' ').nth(1).and_then(|code| code.parse().ok());
        (status.expect("status line"), text)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn real_server_keeps_sessions_over_a_restart_and_keeps_mcp_bearer_only() {
    let home = Home::new("binary");
    private(&home.0.join("auth-token"), TOKEN);

    let server = Server::start(&home.0);
    let (status, page) = server.get("/", "");
    assert_eq!(status, 200);
    assert!(!page.contains("set-cookie:"));
    let cookie = server.login();
    let session = format!("Cookie: {cookie}\r\n");
    let bearer = format!("Authorization: Bearer {TOKEN}\r\n");
    assert_eq!(server.get("/api/status", "").0, 401);
    assert_eq!(server.get("/api/status", &session).0, 200);
    assert_eq!(server.get("/api/status", &bearer).0, 200);
    assert_eq!(server.get("/mcp", &session).0, 401, "/mcp is Bearer-only");
    assert_ne!(server.get("/mcp", &bearer).0, 401, "/mcp accepts Bearer");
    drop(server);

    let server = Server::start(&home.0);
    assert_eq!(server.get("/api/status", &session).0, 200, "after restart");
    drop(server);

    private(&home.0.join("auth-token"), "rotated-token");
    let server = Server::start(&home.0);
    assert_eq!(server.get("/api/status", &session).0, 401, "token rotated");
    let log = fs::read_to_string(&server.log).unwrap();
    assert!(!log.contains(TOKEN), "server output prints the token");
}
