//! Operator surfaces on the dashboard: phrase file, index trigger and the
//! sign-in session (login, logout, one-time loopback exchange).

use std::sync::{Arc, atomic::Ordering};

use axum::{
    Json,
    extract::{Query, State, rejection::JsonRejection},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
};
use serde::{Deserialize, Serialize};

use super::{
    DashboardServerState, REGENERATE_HEADER_NAME, REGENERATE_HEADER_VALUE, forbidden_response,
    redacted_json,
};
use crate::auth;
use crate::parser::intent_phrases;

pub(super) fn phrases_path(state: &DashboardServerState) -> std::path::PathBuf {
    state.config.aicx_home.join("intent_phrases.toml")
}

pub(super) async fn get_phrases(State(state): State<Arc<DashboardServerState>>) -> Response {
    let path = phrases_path(&state);
    let body = crate::redact::redact_secrets(&intent_phrases::read_operator_or_embedded(&path));
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        body,
    )
        .into_response()
}

pub(super) async fn put_phrases(
    State(state): State<Arc<DashboardServerState>>,
    headers: HeaderMap,
    body: String,
) -> Response {
    if let Some(response) = reject_mutation(&state, &headers) {
        return response;
    }
    if let Err(err) = intent_phrases::reload_from_str(&body) {
        return (
            StatusCode::BAD_REQUEST,
            redacted_json(JsonError {
                error: "invalid_phrases",
                detail: err,
            }),
        )
            .into_response();
    }
    let path = phrases_path(&state);
    if let Some(parent) = path.parent()
        && let Err(err) = std::fs::create_dir_all(parent)
    {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            redacted_json(JsonError {
                error: "write_failed",
                detail: err.to_string(),
            }),
        )
            .into_response();
    }
    if let Err(err) = std::fs::write(&path, body) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            redacted_json(JsonError {
                error: "write_failed",
                detail: err.to_string(),
            }),
        )
            .into_response();
    }
    (
        StatusCode::OK,
        redacted_json(JsonOk {
            ok: true,
            path: path.display().to_string(),
        }),
    )
        .into_response()
}

pub(super) async fn post_index(
    State(state): State<Arc<DashboardServerState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = reject_mutation(&state, &headers) {
        return response;
    }
    let home = state.config.aicx_home.clone();
    if let Err((status, detail)) = start_index(state, move || {
        let reporter = crate::progress::select_reporter(true);
        crate::onboarding::track_index_result(&home, || {
            crate::source_index::build_with_reporter(&home, &[], false, false, true, reporter)?;
            Ok(())
        });
    })
    .await
    {
        return (
            status,
            redacted_json(JsonError {
                error: if status == StatusCode::CONFLICT {
                    "operation_in_progress"
                } else {
                    "index_failed"
                },
                detail,
            }),
        )
            .into_response();
    }
    (
        StatusCode::ACCEPTED,
        redacted_json(JsonOk {
            ok: true,
            path: "index".to_string(),
        }),
    )
        .into_response()
}

/// Acknowledge only once the blocking worker holds both the dashboard
/// reservation and the same writer lock used by CLI maintenance.
async fn start_index(
    state: Arc<DashboardServerState>,
    build: impl FnOnce() + Send + 'static,
) -> Result<(), (StatusCode, String)> {
    let home = state.config.aicx_home.clone();
    let (started, result) = tokio::sync::oneshot::channel();
    spawn_index_operation(state, move || {
        let _writer = match crate::locks::try_index_writer(&home) {
            Ok(lock) => lock,
            Err(error) => {
                let detail = error.to_string();
                let status = if error.kind() == std::io::ErrorKind::WouldBlock {
                    StatusCode::CONFLICT
                } else {
                    StatusCode::INTERNAL_SERVER_ERROR
                };
                let _ = started.send(Err((status, detail)));
                return;
            }
        };
        let _ = started.send(Ok(()));
        build();
    })
    .ok_or_else(|| {
        (
            StatusCode::CONFLICT,
            "A dashboard scan or index build is already in progress.".to_string(),
        )
    })?;
    result.await.unwrap_or_else(|_| {
        Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            "Index worker stopped before startup.".to_string(),
        ))
    })
}

struct IndexOperationGuard(Arc<DashboardServerState>);

impl Drop for IndexOperationGuard {
    fn drop(&mut self) {
        self.0.rebuilding.store(false, Ordering::SeqCst);
    }
}

fn spawn_index_operation(
    state: Arc<DashboardServerState>,
    build: impl FnOnce() + Send + 'static,
) -> Option<tokio::task::JoinHandle<()>> {
    state
        .rebuilding
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .ok()?;
    let guard = IndexOperationGuard(state);
    Some(tokio::task::spawn_blocking(move || {
        // Keep ownership in the blocking task, even if the request is cancelled.
        let _guard = guard;
        build();
    }))
}

pub(super) async fn get_auth_page(
    State(state): State<Arc<DashboardServerState>>,
    request: axum::extract::Request,
) -> Response {
    let local_form = state.config.host.is_loopback() && passphrase_on_loopback(request.headers());
    if let Some(response) = handoff_page(&state, request).await {
        return response;
    }
    // The token form is a local paste of the bearer token. A non-loopback
    // bind, including 0.0.0.0, must not render it even if the Host header says
    // 127.0.0.1.
    let login = if local_form {
        LOGIN_FORM_HTML
    } else {
        REMOTE_NOTE_HTML
    };
    sign_in_page("Sign in", login, "")
}

/// Only the Sources tab requests the full walk. Keep concurrent scans bounded.
pub(super) async fn get_source_counts(State(state): State<Arc<DashboardServerState>>) -> Response {
    static WALK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let Ok(permit) = WALK.try_acquire() else {
        return (StatusCode::TOO_MANY_REQUESTS, "Source scan in progress").into_response();
    };
    let user_home = crate::os_user_home().unwrap_or_else(|| state.config.aicx_home.clone());
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        crate::onboarding::source_counts(&user_home, false)
    })
    .await
    {
        Ok(rows) => redacted_json(rows).into_response(),
        Err(err) => inspection_failed(err),
    }
}

/// The onboarding pillars, read from this machine.
pub(super) async fn get_onboarding_state(
    State(state): State<Arc<DashboardServerState>>,
) -> Response {
    let home = state.config.aicx_home.clone();
    let port = state.config.port;
    let rebuilding = state.rebuilding.load(Ordering::SeqCst);
    match tokio::task::spawn_blocking(move || {
        crate::onboarding::inspect_onboarding_readiness(&home, port, rebuilding)
    })
    .await
    {
        Ok(readiness) => (StatusCode::OK, redacted_json(readiness)).into_response(),
        Err(err) => inspection_failed(err),
    }
}

/// What the dictionary finds in this person's recent sessions, and what it misses.
pub(super) async fn get_phrase_suggestions(
    State(state): State<Arc<DashboardServerState>>,
) -> Response {
    let home = state.config.aicx_home.clone();
    match tokio::task::spawn_blocking(move || crate::onboarding::discover_phrase_suggestions(&home))
        .await
    {
        Ok(suggestions) => (StatusCode::OK, redacted_json(suggestions)).into_response(),
        Err(err) => inspection_failed(err),
    }
}

fn inspection_failed(err: tokio::task::JoinError) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        redacted_json(JsonError {
            error: "inspection_failed",
            detail: err.to_string(),
        }),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(super) struct PreviewPhrasesRequest {
    #[serde(default)]
    lines: Vec<String>,
}

/// Classification only: it changes nothing on disk or in memory, so it takes no
/// mutation header.
pub(super) async fn post_preview_phrases(
    request: Result<Json<PreviewPhrasesRequest>, JsonRejection>,
) -> Response {
    let request = match request {
        Ok(Json(request)) => request,
        Err(rejection) => return json_rejection(rejection),
    };
    (
        StatusCode::OK,
        redacted_json(crate::onboarding::preview_phrases_on_lines(&request.lines)),
    )
        .into_response()
}

fn json_rejection(rejection: JsonRejection) -> Response {
    (
        rejection.status(),
        redacted_json(JsonError {
            error: "invalid_json_request",
            detail: "Send a JSON body matching the dashboard request schema.".to_string(),
        }),
    )
        .into_response()
}

#[derive(Serialize)]
struct OnboardingResponse {
    ok: bool,
    added: usize,
    total: usize,
    path: String,
    config_path: String,
    service: String,
    services_installed: bool,
    reindex_installed: bool,
    wired_clients: Vec<String>,
    index_started: bool,
    rebuilding: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
}

pub(super) async fn post_onboarding(
    State(state): State<Arc<DashboardServerState>>,
    headers: HeaderMap,
    request: Result<Json<crate::onboarding::OnboardingRequest>, JsonRejection>,
) -> Response {
    if let Some(response) = reject_mutation(&state, &headers) {
        return response;
    }
    let request = match request {
        Ok(Json(request)) => request,
        Err(rejection) => return json_rejection(rejection),
    };
    let home = state.config.aicx_home.clone();
    let wants_index = request.build_initial_index == Some(true);
    // The dashboard and the MCP service share one port. A first start that moved
    // off a taken 8044 runs here, and the service has to land on that same port.
    let serving_port = state.config.host.is_loopback().then_some(state.config.port);
    let applied = match tokio::task::spawn_blocking(move || {
        let mut options = crate::onboarding::InstallOptions::from_env();
        if let Some(port) = serving_port {
            options.port = port;
        }
        crate::onboarding::apply_onboarding_request(&home, &request, &options)
    })
    .await
    {
        Ok(Ok(applied)) => applied,
        Ok(Err(err)) if err.starts_with("embedder:") => {
            return (
                StatusCode::BAD_REQUEST,
                redacted_json(JsonError {
                    error: "invalid_embedder",
                    detail: err.trim_start_matches("embedder:").to_string(),
                }),
            )
                .into_response();
        }
        Ok(Err(err)) if err.starts_with("write:") => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                redacted_json(JsonError {
                    error: "write_failed",
                    detail: err.trim_start_matches("write:").to_string(),
                }),
            )
                .into_response();
        }
        Ok(Err(err)) if err.starts_with("install:") => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                redacted_json(JsonError {
                    error: "install_failed",
                    detail: err.trim_start_matches("install:").to_string(),
                }),
            )
                .into_response();
        }
        Ok(Err(err)) => {
            return (
                StatusCode::BAD_REQUEST,
                redacted_json(JsonError {
                    error: "invalid_phrases",
                    detail: err,
                }),
            )
                .into_response();
        }
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                redacted_json(JsonError {
                    error: "write_failed",
                    detail: err.to_string(),
                }),
            )
                .into_response();
        }
    };
    let mut warnings = applied.warnings;
    let mut index_started = false;
    if wants_index {
        if !applied.session_files_found {
            warnings.push("index not started: no session files on this machine yet".to_string());
        } else {
            let home = state.config.aicx_home.clone();
            match start_index(state.clone(), move || {
                crate::onboarding::run_onboarding_index_job(&home);
            })
            .await
            {
                Ok(()) => index_started = true,
                Err((_, detail)) => warnings.push(format!("index not started: {detail}")),
            }
        }
    }
    (
        StatusCode::OK,
        redacted_json(OnboardingResponse {
            ok: true,
            added: applied.added,
            total: applied.total,
            path: applied.phrases_path.display().to_string(),
            config_path: applied.config_path.display().to_string(),
            service: applied.service.summary(),
            services_installed: applied.services_installed,
            reindex_installed: applied.reindex_installed,
            wired_clients: applied.wired_clients,
            index_started,
            rebuilding: state.rebuilding.load(Ordering::SeqCst),
            warnings,
        }),
    )
        .into_response()
}

/// The passphrase control is a local paste of the existing bearer token.
/// It is rendered only when the browser asked for this host by its loopback name.
fn passphrase_on_loopback(headers: &HeaderMap) -> bool {
    let Some(host) = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    let host = host.trim();
    let name = host.split_once(':').map(|(name, _)| name).unwrap_or(host);
    name == "127.0.0.1"
}

#[derive(Debug, Deserialize)]
pub(super) struct LoginRequest {
    token: String,
}

#[derive(Debug, Deserialize, Default)]
pub(super) struct ExchangeQuery {
    code: Option<String>,
}

/// Mark a response `no-store` and optionally set a cookie on it. The cookie
/// values built here are ASCII hex plus fixed attributes, so the header
/// conversion cannot fail.
fn with_cookie(mut response: Response, cookie: Option<&str>) -> Response {
    if let Some(value) = cookie.and_then(|cookie| HeaderValue::from_str(cookie).ok()) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

/// `POST /api/auth/login` with `{"token": "..."}`.
///
/// A correct master token starts an `HttpOnly` session; the browser never has
/// to hold the token in script-readable storage. A wrong token, a malformed
/// body and a server with no token all answer the same 401.
pub(super) async fn post_auth_login(
    State(state): State<Arc<DashboardServerState>>,
    headers: HeaderMap,
    payload: Result<Json<LoginRequest>, JsonRejection>,
) -> Response {
    if let Some(response) = reject_mutation(&state, &headers) {
        return response;
    }
    let key = &state.session_secret;
    let config = &state.config.auth;
    let accepted = match (&payload, config.token.as_deref()) {
        (Ok(Json(login)), Some(master))
            if auth::master_token_matches(config, login.token.trim()) =>
        {
            Some(master)
        }
        _ => None,
    };
    let Some(master) = accepted else {
        return with_cookie(
            (
                StatusCode::UNAUTHORIZED,
                redacted_json(JsonError {
                    error: "unauthorized",
                    detail: "the token was not accepted".to_string(),
                }),
            )
                .into_response(),
            None,
        );
    };
    with_cookie(
        (
            StatusCode::OK,
            redacted_json(serde_json::json!({ "ok": true })),
        )
            .into_response(),
        Some(key.set_cookie(master).as_str()),
    )
}

/// `POST /api/auth/logout`: end the browser session.
pub(super) async fn post_auth_logout(
    State(state): State<Arc<DashboardServerState>>,
    headers: HeaderMap,
) -> Response {
    if let Some(response) = reject_mutation(&state, &headers) {
        return response;
    }
    with_cookie(
        (
            StatusCode::OK,
            redacted_json(serde_json::json!({ "ok": true })),
        )
            .into_response(),
        Some(auth::session_clear_cookie().as_str()),
    )
}

fn loopback_get_peer(request: &axum::extract::Request) -> Option<std::net::SocketAddr> {
    if request.method() != axum::http::Method::GET {
        return None;
    }
    let peer = request
        .extensions()
        .get::<axum::extract::ConnectInfo<std::net::SocketAddr>>()?
        .0;
    peer.ip().is_loopback().then_some(peer)
}

fn automatic_visit(headers: &HeaderMap) -> bool {
    let mut sites = headers.get_all("sec-fetch-site").iter();
    if let Some(site) = sites.next()
        && (!matches!(site.as_bytes(), b"none" | b"same-origin") || sites.next().is_some())
    {
        return false;
    }
    true
}

fn eligible_for_handoff(state: &DashboardServerState, request: &axum::extract::Request) -> bool {
    automatic_visit(request.headers()) && local_visit(state, request).is_some()
}

fn local_visit(
    state: &DashboardServerState,
    request: &axum::extract::Request,
) -> Option<LoopbackName> {
    let headers = request.headers();
    if !state.config.host.is_loopback()
        || loopback_get_peer(request).is_none()
        || !state.config.auth.is_enforced()
        || ["forwarded", "x-forwarded-for", "x-real-ip"]
            .iter()
            .any(|name| headers.contains_key(*name))
    {
        return None;
    }
    let bound = request.extensions().get::<super::DashboardListener>();
    let port = bound.map_or(state.config.port, |listener| listener.0.port());
    loopback_name(headers, port).filter(|name| match name {
        LoopbackName::Localhost => bound.is_none_or(|listener| listener.0.ip().is_loopback()),
        LoopbackName::Literal(ip) => bound.is_none_or(|listener| listener.0.ip() == *ip),
    })
}

enum LoopbackName {
    Localhost,
    Literal(std::net::IpAddr),
}

// Select a known name, never interpolate a request header into a launch URL.
fn loopback_name(headers: &HeaderMap, port: u16) -> Option<LoopbackName> {
    let mut hosts = headers.get_all(header::HOST).iter();
    let (name, requested_port) = hosts.next()?.to_str().ok()?.rsplit_once(':')?;
    if hosts.next().is_some() || requested_port != port.to_string() {
        return None;
    }
    match name {
        "127.0.0.1" => Some(LoopbackName::Literal(std::net::Ipv4Addr::LOCALHOST.into())),
        "[::1]" => Some(LoopbackName::Literal(std::net::Ipv6Addr::LOCALHOST.into())),
        _ if name.eq_ignore_ascii_case("localhost") => Some(LoopbackName::Localhost),
        _ => None,
    }
}

/// Only the desktop launcher receives the URL. HTTP clients receive a status.
pub(super) async fn launch_browser(bound: super::DashboardListener) -> bool {
    if !bound.0.ip().is_loopback() || !crate::onboarding::gui_available() {
        return false;
    }
    let code = match auth::reserve_handoff() {
        auth::Handoff::Launch(code) => code,
        auth::Handoff::Waiting => return true,
        auth::Handoff::Unavailable => return false,
    };
    let url = super::exchange_url(bound.0, &code);
    // A foreground browser may keep xdg-open alive until the browser closes.
    // Time out only the HTTP wait. The task still reaps the child and revokes
    // an unused code on a late failure, even if the request was disconnected.
    let launch = tokio::spawn(async move {
        #[cfg(not(windows))]
        let launched = match crate::onboarding::dashboard_opener(&url) {
            Ok(command) => tokio::process::Command::from(command)
                .status()
                .await
                .is_ok_and(|status| status.success()),
            Err(_) => false,
        };
        #[cfg(windows)]
        let launched = tokio::task::spawn_blocking(move || crate::onboarding::open_dashboard(&url))
            .await
            .unwrap_or(false);
        if !launched {
            auth::cancel_handoff(&code);
        }
        launched
    });
    match tokio::time::timeout(std::time::Duration::from_secs(3), launch).await {
        Ok(result) => result.unwrap_or(false),
        Err(_) => true,
    }
}

async fn handoff(state: &DashboardServerState, request: axum::extract::Request) -> StatusCode {
    if !eligible_for_handoff(state, &request) {
        return StatusCode::UNAUTHORIZED;
    }
    let key = &state.session_secret;
    if key.signed_in(&state.config.auth, request.headers()) {
        return StatusCode::NO_CONTENT;
    }
    if let Some(bound) = request
        .extensions()
        .get::<super::DashboardListener>()
        .copied()
        && launch_browser(bound).await
    {
        StatusCode::ACCEPTED
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

pub(super) async fn handoff_page(
    state: &DashboardServerState,
    request: axum::extract::Request,
) -> Option<Response> {
    // localhost can resolve to a different listener. Move the waiting tab
    // onto our socket's origin before checking cookies or issuing a link.
    if let LoopbackName::Localhost = local_visit(state, &request)?
        && let Some(super::DashboardListener(bound)) = request.extensions().get()
    {
        let path = request.uri().path_and_query()?.as_str();
        let target = format!("http://{bound}{path}");
        return Some(with_cookie(
            axum::response::Redirect::temporary(&target).into_response(),
            None,
        ));
    }
    let on_auth_page = request.uri().path() == "/auth";
    let status = if !automatic_visit(request.headers()) {
        // Strict cookies can be absent on the initial navigation. Check once
        // before loading the shell, whose 401 recovery can launch a browser.
        if !state
            .session_secret
            .signed_in(&state.config.auth, request.headers())
        {
            let login = format!("{OPEN_IN_BROWSER}{LOGIN_FORM_HTML}");
            return Some(sign_in_page("Checking session…", &login, CHECK_SESSION));
        }
        StatusCode::NO_CONTENT
    } else if request
        .headers()
        .get("sec-fetch-site")
        .is_some_and(|site| site == "none")
        && !state
            .session_secret
            .signed_in(&state.config.auth, request.headers())
    {
        // A direct localhost redirect still reports "none", but Chromium can
        // withhold the listener's Strict cookie. Let the same-origin request
        // to handoff check it before deciding whether to launch.
        let script = WAIT_SCRIPT.replace("/*before-wait*/", CHECK_LOCAL);
        return Some(sign_in_page("Checking session…", LOGIN_FORM_HTML, &script));
    } else {
        handoff(state, request).await
    };
    let (heading, script) = match status {
        StatusCode::NO_CONTENT if on_auth_page => {
            return Some(with_cookie(
                axum::response::Redirect::to("/").into_response(),
                None,
            ));
        }
        StatusCode::ACCEPTED => ("Opening AICX in your browser…", WAIT_SCRIPT),
        StatusCode::SERVICE_UNAVAILABLE => (
            "No desktop browser could be opened. Sign in with a token.",
            "",
        ),
        _ => return None,
    };
    Some(sign_in_page(heading, LOGIN_FORM_HTML, script))
}

fn sign_in_page(heading: &str, login: &str, script: &str) -> Response {
    let page = AUTH_HTML
        .replace("<!--mark-->", crate::dashboard::AICX_MARK_SVG)
        .replace("<!--heading-->", heading)
        .replace(
            "<!--hidden-->",
            if script.is_empty() { "" } else { "hidden" },
        )
        .replace("<!--login-->", login)
        .replace("<!--wait-->", script);
    let mut response = with_cookie(Html(page).into_response(), None);
    response
        .headers_mut()
        .insert("x-frame-options", HeaderValue::from_static("DENY"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

pub(super) async fn local_auto_auth(
    State(state): State<Arc<DashboardServerState>>,
    request: axum::extract::Request,
) -> Response {
    with_cookie(handoff(&state, request).await.into_response(), None)
}

/// `GET /auth/exchange?code=<one-time code>`: the loopback browser launch.
///
/// A valid, unexpired, unused code becomes an `HttpOnly` session and a 303 to
/// the dashboard. Anything else lands on the sign-in page. Only a confirmed loopback
/// peer can redeem a code.
pub(super) async fn get_auth_exchange(
    State(state): State<Arc<DashboardServerState>>,
    Query(query): Query<ExchangeQuery>,
    request: axum::extract::Request,
) -> Response {
    let session_master = state
        .config
        .auth
        .token
        .as_deref()
        .filter(|_| state.config.auth.is_enforced());
    let peer = loopback_get_peer(&request);
    let eligible =
        session_master.is_some() && query.code.as_ref().is_some_and(|code| code.len() == 64);
    #[cfg(target_os = "linux")]
    let eligible = if eligible
        && let Some(peer) = peer
        && let Some(&super::DashboardListener(bound)) = request.extensions().get()
    {
        tokio::task::spawn_blocking(move || super::exchange_peer::same_user(peer, bound))
            .await
            .unwrap_or(false)
    } else {
        false
    };
    #[cfg(not(target_os = "linux"))]
    let eligible = eligible && peer.is_some();
    // A denied or unverified client must leave the code for the owner.
    let redeemed = eligible && query.code.as_deref().is_some_and(auth::consume_login_nonce);
    let (target, cookie) = match session_master {
        Some(master) if redeemed => ("/", Some(state.session_secret.set_cookie(master))),
        _ => ("/auth", None),
    };
    let response = (
        StatusCode::SEE_OTHER,
        [
            (header::LOCATION, target),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
    )
        .into_response();
    with_cookie(response, cookie.as_deref())
}

fn reject_mutation(state: &DashboardServerState, headers: &HeaderMap) -> Option<Response> {
    let header_ok = headers
        .get(REGENERATE_HEADER_NAME)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case(REGENERATE_HEADER_VALUE));
    if !header_ok {
        return Some(forbidden_response(
            "missing_or_invalid_action_header",
            format!("expected {REGENERATE_HEADER_NAME}: {REGENERATE_HEADER_VALUE}"),
        ));
    }
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let referer = headers
        .get(header::REFERER)
        .and_then(|value| value.to_str().ok());
    let source = origin.or(referer);
    if source.is_none() && !state.config.allow_no_origin {
        return Some(forbidden_response(
            "missing_origin_or_referer",
            "mutating dashboard request had neither Origin nor Referer",
        ));
    }
    if let Some(source) = source
        && !state.config.cors_policy.allows_origin(source)
    {
        return Some(forbidden_response(
            "origin_or_referer_rejected",
            format!("source={source}"),
        ));
    }
    None
}

#[derive(Serialize)]
struct JsonError {
    error: &'static str,
    detail: String,
}

#[derive(Serialize)]
struct JsonOk {
    ok: bool,
    path: String,
}

const CHECK_SESSION: &str = r#"<script>
(async () => {
  try {
    const session = await fetch("/api/auth/session", {
      mode: "same-origin", credentials: "same-origin", cache: "no-store",
      redirect: "error", signal: AbortSignal.timeout(5000)
    });
    if (session.status === 204) {
      return location.replace(location.pathname === "/" ? "/" + location.search : "/");
    }
  } catch { /* Leave sign-in to the user. */ }
  document.querySelector("h1").textContent = "Sign in to AICX";
  document.querySelector("section").hidden = false;
})();
</script>"#;

const CHECK_LOCAL: &str = r#"
  try {
    const local = await fetch("/api/auth/local", {
      mode: "same-origin", credentials: "same-origin", cache: "no-store",
      redirect: "error", signal: AbortSignal.timeout(5000)
    });
    if (local.status === 204) return openDashboard();
    if (local.status !== 202) throw new Error();
    document.querySelector("h1").textContent = "Opening AICX in your browser…";
  } catch {
    document.querySelector("h1").textContent = "Could not open AICX automatically. Sign in with a token.";
    section.hidden = false;
    return;
  }
"#;

const WAIT_SCRIPT: &str = r#"<script>
(async () => {
  const section = document.querySelector("section");
  if (!section.hidden) return;
  const openDashboard = () => location.replace(location.pathname === "/" ? "/" + location.search : "/");
  /*before-wait*/
  const timer = setTimeout(() => {
    document.querySelector("h1").textContent = "No sign-in reached this browser within 10 seconds. Sign in with a token.";
    section.hidden = false;
  }, 10000);
  while (section.hidden) {
    await new Promise(resolve => setTimeout(resolve, 500));
    try {
      const session = await fetch("/api/auth/session", { credentials: "same-origin", cache: "no-store" });
      if (session.ok) {
        clearTimeout(timer);
        openDashboard();
        return;
      }
    } catch { /* Keep waiting until the deadline. */ }
  }
})();
</script>"#;

const AUTH_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>aicx sign in</title>
<style>
body{margin:0;background:#0e0e0e;color:#f5f1e7;font-family:Inter,system-ui,sans-serif}
main{max-width:22rem;margin:4rem auto;padding:1.5rem;text-align:center}
h1{font-family:"Instrument Serif","Iowan Old Style",Palatino,Georgia,serif;font-weight:400;font-size:2rem;margin:0 0 .5rem}
p{margin:.4rem 0 1rem;line-height:1.4}
code{font-size:.85em}
.brand-pair{display:flex;align-items:center;justify-content:center;gap:.55rem;margin:0 0 1rem}
.brand-word{font-family:"Instrument Serif","Iowan Old Style",Palatino,Georgia,serif;font-weight:400;font-size:1.35rem;line-height:1;letter-spacing:.04em;color:#f5f1e7}
#aicx-mark{display:block;width:28px;height:28px;margin:0;color:#f5f1e7;background:transparent}
.note{margin:.15rem 0 .35rem;color:rgba(245,241,231,.64);font-size:.8rem}
#login-form{text-align:left}
#login-form label{display:block;margin:0 0 .4rem;font-size:.75rem;color:rgba(245,241,231,.64)}
#login-form input{width:100%;box-sizing:border-box;margin:0 0 .6rem;padding:.45rem .6rem;border:1px solid rgba(255,255,255,.16);border-radius:8px;background:#0e0e0e;color:#f5f1e7;font:inherit}
#login-go,#open-browser{display:inline-flex;align-items:center;justify-content:center;box-sizing:border-box;width:100%;margin:0;padding:.45rem .7rem;border:1px solid rgba(255,255,255,.16);border-radius:999px;background:transparent;color:#f5f1e7;font:inherit;font-size:.85rem;cursor:pointer}
#open-browser{margin-bottom:1rem}
#login-go:hover,#open-browser:hover{border-color:#3d7a72}
#login-err{margin:0 0 .5rem;color:#e0a090;font-size:.75rem}
#login-err[hidden]{display:none}
</style></head>
<body><main>
<div class="brand-pair"><!--mark--><span class="brand-word">AICX</span></div>
<h1><!--heading--></h1>
<section <!--hidden-->>
<p>Search stays on this machine. Dashboard access needs the Bearer token from <code>AICX_HOME/auth-token</code> (<code>~/.aicx/auth-token</code> by default).</p>
<!--login-->
</section>
<!--wait-->
</main></body></html>"#;

const OPEN_IN_BROWSER: &str = r#"<form action="/auth" method="get">
<button type="submit" id="open-browser">Open AICX in this browser</button>
</form>"#;

/// The token form. It posts to `/api/auth/login`; the server answers with an
/// `HttpOnly` session cookie, so the token is never kept in page storage.
const LOGIN_FORM_HTML: &str = r#"<form id="login-form">
<label for="login-token">Bearer token</label>
<input id="login-token" type="password" autocomplete="off" spellcheck="false" autofocus>
<p id="login-err" hidden></p>
<button type="submit" id="login-go">Sign in</button>
</form>
<script>
(function () {
  var form = document.getElementById("login-form");
  var input = document.getElementById("login-token");
  var err = document.getElementById("login-err");
  var go = document.getElementById("login-go");
  form.addEventListener("submit", function (event) {
    event.preventDefault();
    var token = (input.value || "").trim();
    if (!token) return;
    go.disabled = true;
    err.hidden = true;
    fetch("/api/auth/login", {
      method: "POST",
      credentials: "same-origin",
      headers: { "content-type": "application/json", "x-ai-contexters-action": "regenerate" },
      body: JSON.stringify({ token: token })
    })
      .then(function (response) {
        if (!response.ok) {
          err.textContent = "Token refused.";
          err.hidden = false;
          return;
        }
        input.value = "";
        location.assign("/");
      })
      .catch(function () {
        err.textContent = "Could not reach this machine.";
        err.hidden = false;
      })
      .finally(function () { go.disabled = false; });
  });
})();
</script>"#;

/// Shown instead of the form when the server is bound beyond loopback: a Bearer
/// token should not be typed into a page served over plain HTTP to the network.
const REMOTE_NOTE_HTML: &str = r#"<p class="note">This server is bound beyond loopback, so the token form is not served here. Open the dashboard from this machine at <code>http://127.0.0.1</code>, or call the API with <code>Authorization: Bearer &lt;token&gt;</code>.</p>"#;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime")
    }

    fn auth_router(host: std::net::IpAddr) -> Router {
        Router::new()
            .route("/auth", get(get_auth_page))
            .route(
                "/auth/exchange",
                get(get_auth_exchange).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
            )
            .route("/api/auth/login", axum::routing::post(post_auth_login))
            .route("/api/auth/logout", axum::routing::post(post_auth_logout))
            .with_state(super::super::test_server_state(host))
    }

    async fn text_of(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .expect("body");
        String::from_utf8(bytes.to_vec()).expect("utf8")
    }

    #[test]
    fn index_operation_excludes_concurrent_work_and_releases_on_success_and_panic() {
        runtime().block_on(async {
            let state = super::super::test_server_state("127.0.0.1".parse().unwrap());
            let (release, wait) = std::sync::mpsc::channel();
            let operation = spawn_index_operation(state.clone(), move || {
                wait.recv().unwrap();
            })
            .expect("first operation");
            let second = spawn_index_operation(state.clone(), || {});
            let mut headers = HeaderMap::new();
            headers.insert(
                REGENERATE_HEADER_NAME,
                HeaderValue::from_static(REGENERATE_HEADER_VALUE),
            );
            let rejected = post_index(State(state.clone()), headers.clone()).await;
            let regenerate =
                super::super::regenerate_dashboard(State(state.clone()), headers).await;
            release.send(()).unwrap();
            operation.await.unwrap();
            assert!(second.is_none());
            assert_eq!(rejected.status(), StatusCode::CONFLICT);
            assert_eq!(regenerate.status(), StatusCode::CONFLICT);
            assert!(!state.rebuilding.load(Ordering::SeqCst));

            let failed = spawn_index_operation(state.clone(), || panic!("simulated build failure"))
                .expect("guard released after completion");
            assert!(failed.await.unwrap_err().is_panic());
            assert!(!state.rebuilding.load(Ordering::SeqCst));
            spawn_index_operation(state.clone(), || {})
                .expect("guard released after failure")
                .await
                .unwrap();
            assert!(!state.rebuilding.load(Ordering::SeqCst));
        });
    }

    #[test]
    fn index_operation_does_not_bypass_mutation_gate() {
        runtime().block_on(async {
            let state = super::super::test_server_state("127.0.0.1".parse().unwrap());
            let response = post_index(State(state.clone()), HeaderMap::new()).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
            assert!(!state.rebuilding.load(Ordering::SeqCst));
        });
    }

    fn onboarding_home(label: &str) -> std::path::PathBuf {
        let home = std::env::temp_dir().join(format!(
            "aicx-onboarding-route-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        home
    }

    fn onboarding_app(state: Arc<DashboardServerState>) -> Router {
        super::super::assemble_router(state, false)
    }

    fn onboarding_state(home: &std::path::Path) -> Arc<DashboardServerState> {
        super::super::test_server_state_at("127.0.0.1".parse().unwrap(), home.to_path_buf())
    }

    fn with_test_peer(mut req: axum::http::Request<Body>) -> axum::http::Request<Body> {
        req.extensions_mut().insert(axum::extract::ConnectInfo(
            "127.0.0.1:49152".parse::<std::net::SocketAddr>().unwrap(),
        ));
        req
    }

    fn get_request(uri: &str) -> axum::http::Request<Body> {
        with_test_peer(
            axum::http::Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer test-dashboard-token")
                .body(Body::empty())
                .unwrap(),
        )
    }

    fn json_post(uri: &str, body: &serde_json::Value) -> axum::http::Request<Body> {
        with_test_peer(
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer test-dashboard-token")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    }

    fn mutating_post(uri: &str, body: &serde_json::Value) -> axum::http::Request<Body> {
        with_test_peer(
            axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer test-dashboard-token")
                .header(header::CONTENT_TYPE, "application/json")
                .header(REGENERATE_HEADER_NAME, REGENERATE_HEADER_VALUE)
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
    }

    async fn json_of(response: Response) -> serde_json::Value {
        let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
            .await
            .expect("body");
        serde_json::from_slice(&bytes).expect("json body")
    }

    /// Set one variable for one test, and put it back even on panic. Hold
    /// `SERVICE_UNIT_ENV_LOCK` for as long as this lives.
    struct EnvOverride {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvOverride {
        fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
            let previous = std::env::var_os(key);
            unsafe {
                std::env::set_var(key, value);
            }
            Self { key, previous }
        }
    }

    impl Drop for EnvOverride {
        fn drop(&mut self) {
            unsafe {
                match self.previous.take() {
                    Some(value) => std::env::set_var(self.key, value),
                    None => std::env::remove_var(self.key),
                }
            }
        }
    }

    fn restore_embedded_phrases() {
        intent_phrases::reload_from_str(intent_phrases::embedded_source())
            .expect("restore embedded phrases");
    }

    #[test]
    fn onboarding_state_route_serves_every_contract_field() {
        let home = onboarding_home("state");
        runtime().block_on(async {
            let response = onboarding_app(onboarding_state(&home))
                .oneshot(get_request("/api/onboarding/state"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_of(response).await;

            for key in [
                "survey_required",
                "ready",
                "home_dir",
                "phrases_path",
                "config_path",
                "rebuilding",
                "sources",
                "phrases",
                "embedder",
                "services",
                "mcp_clients",
                "index",
            ] {
                assert!(body.get(key).is_some(), "state is missing {key}");
            }
            for (pillar, keys) in [
                (
                    "phrases",
                    &[
                        "custom_file_exists",
                        "intent_keywords",
                        "task_action_heads",
                        "decision_policy",
                        "requirement_markers",
                        "question_markers",
                    ][..],
                ),
                (
                    "embedder",
                    &[
                        "backend",
                        "profile",
                        "model_cached",
                        "cloud_url",
                        "cloud_model",
                        "cloud_api_key_env",
                        "cloud_api_key_present",
                    ][..],
                ),
                (
                    "services",
                    &[
                        "mcp_service_installed",
                        "mcp_service_healthy",
                        "mcp_port",
                        "reindex_schedule_installed",
                    ][..],
                ),
                (
                    "index",
                    &[
                        "catalog_exists",
                        "catalog_sessions",
                        "index_exists",
                        "indexed_documents",
                    ][..],
                ),
            ] {
                for key in keys {
                    assert!(
                        body[pillar].get(*key).is_some(),
                        "{pillar} is missing {key}"
                    );
                }
            }

            let agents: Vec<&str> = body["sources"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["agent"].as_str().unwrap())
                .collect();
            assert_eq!(
                agents,
                [
                    "claude",
                    "codex",
                    "codescribe",
                    "cursor",
                    "gemini",
                    "agy",
                    "grok",
                    "junie",
                    "kimi",
                    "copilot",
                    "omp"
                ]
            );
            for key in ["label", "detected", "session_files", "root_path"] {
                assert!(body["sources"][0].get(key).is_some(), "source lacks {key}");
            }
            let clients: Vec<&str> = body["mcp_clients"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["id"].as_str().unwrap())
                .collect();
            assert_eq!(clients, ["claude", "codex", "gemini", "agy"]);
            for key in ["label", "config_path", "detected", "wired"] {
                assert!(
                    body["mcp_clients"][0].get(key).is_some(),
                    "client lacks {key}"
                );
            }
            assert_eq!(body["home_dir"], home.display().to_string());
            assert_eq!(body["survey_required"], true);
            assert_eq!(body["ready"], false);
            assert_eq!(body["rebuilding"], false);
        });
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn phrase_suggestions_route_reports_what_it_scanned() {
        let home = onboarding_home("suggestions");
        runtime().block_on(async {
            let response = onboarding_app(onboarding_state(&home))
                .oneshot(get_request("/api/onboarding/phrase-suggestions"))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_of(response).await;
            assert!(body["scanned_sessions"].is_u64());
            assert!(body["scanned_utterances"].is_u64());
            assert!(body["matched_samples"].is_array());
            assert!(body["candidate_openers"].is_array());
        });
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn preview_route_classifies_without_the_mutation_header_and_writes_nothing() {
        let home = onboarding_home("preview");
        runtime().block_on(async {
            let response = onboarding_app(onboarding_state(&home))
                .oneshot(json_post(
                    "/api/onboarding/preview-phrases",
                    &serde_json::json!({ "lines": ["decision: ship it", "qwerty asdf"] }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_of(response).await;
            let matched = &body["results"][0];
            assert_eq!(matched["line"], "decision: ship it");
            assert_eq!(matched["matched"], true);
            assert_eq!(matched["entry_types"], serde_json::json!(["decision"]));
            assert!((matched["max_confidence"].as_f64().unwrap() - 0.95).abs() < 1e-6);
            let missed = &body["results"][1];
            assert_eq!(missed["matched"], false);
            assert_eq!(missed["entry_types"], serde_json::json!([]));
        });
        assert!(!home.join("intent_phrases.toml").exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn onboarding_save_does_not_bypass_the_mutation_gate() {
        let home = onboarding_home("gate");
        runtime().block_on(async {
            let response = onboarding_app(onboarding_state(&home))
                .oneshot(json_post(
                    "/api/onboarding",
                    &serde_json::json!({ "phrases": ["blocked before any write"] }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::FORBIDDEN);
        });
        assert!(!home.join("intent_phrases.toml").exists());
        assert!(!home.join(crate::onboarding::MARKER_REL).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn phrases_only_post_keeps_the_survey_contract_and_finishes_onboarding() {
        let _unit_guard = crate::onboarding::SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let home = onboarding_home("legacy");
        let _unit = EnvOverride::set("AICX_SERVICE_UNIT", home.join("missing-unit"));
        let _dry_run = EnvOverride::set("AICX_ONBOARDING_DRY_RUN", "1");
        let survey = serde_json::json!({ "phrases": ["phrases only route opener"] });
        runtime().block_on(async {
            let state = onboarding_state(&home);
            let response = onboarding_app(state.clone())
                .oneshot(mutating_post("/api/onboarding", &survey))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_of(response).await;
            assert_eq!(body["ok"], true);
            assert_eq!(body["added"], 1);
            assert!(body["total"].as_u64().unwrap() > 1);
            assert!(
                body["path"]
                    .as_str()
                    .unwrap()
                    .ends_with("intent_phrases.toml")
            );
            assert!(
                body["config_path"]
                    .as_str()
                    .unwrap()
                    .ends_with("config.toml")
            );
            // The shipped page reads `ok`, `detail`, and `service`.
            assert!(body["service"].as_str().unwrap().contains("dry-run"));
            assert_eq!(body["services_installed"], false);
            // Read from this machine's LaunchAgents, so only its shape is the contract.
            assert!(body["reindex_installed"].is_boolean());
            assert_eq!(body["wired_clients"], serde_json::json!([]));
            assert_eq!(body["index_started"], false);
            assert_eq!(body["rebuilding"], false);
            assert!(home.join(crate::onboarding::MARKER_REL).is_file());

            let repeated = onboarding_app(state)
                .oneshot(mutating_post("/api/onboarding", &survey))
                .await
                .unwrap();
            assert_eq!(repeated.status(), StatusCode::BAD_REQUEST);
            assert_eq!(json_of(repeated).await["error"], "invalid_phrases");
        });
        restore_embedded_phrases();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn full_save_writes_what_was_asked_and_nothing_else() {
        let home = onboarding_home("full");
        runtime().block_on(async {
            let response = onboarding_app(onboarding_state(&home))
                .oneshot(mutating_post(
                    "/api/onboarding",
                    &serde_json::json!({
                        "intent_keywords": ["full route opener"],
                        "embedder": { "backend": "gguf", "profile": "4b" },
                        "install_services": false,
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_of(response).await;
            assert_eq!(body["ok"], true);
            assert_eq!(body["added"], 1);
            assert_eq!(body["wired_clients"], serde_json::json!([]));
            assert_eq!(body["index_started"], false);
        });
        let config: toml::Value =
            toml::from_str(&std::fs::read_to_string(home.join("config.toml")).unwrap()).unwrap();
        assert_eq!(config["embedder"]["backend"].as_str(), Some("gguf"));
        assert_eq!(config["embedder"]["profile"].as_str(), Some("large"));
        assert!(home.join(crate::onboarding::MARKER_REL).is_file());
        restore_embedded_phrases();
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn bad_embedder_is_refused_before_any_store_changes() {
        let home = onboarding_home("bad-embedder");
        runtime().block_on(async {
            let response = onboarding_app(onboarding_state(&home))
                .oneshot(mutating_post(
                    "/api/onboarding",
                    &serde_json::json!({
                        "intent_keywords": ["never written opener"],
                        "embedder": { "backend": "mystery" },
                        "install_services": false,
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            assert_eq!(json_of(response).await["error"], "invalid_embedder");
        });
        assert!(!home.join("intent_phrases.toml").exists());
        assert!(!home.join("config.toml").exists());
        assert!(!home.join(crate::onboarding::MARKER_REL).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn save_does_not_start_a_second_index_build() {
        let home = onboarding_home("single-flight");
        runtime().block_on(async {
            let state = onboarding_state(&home);
            // The build this test must not start would read this machine's
            // sessions. The occupied guard is what keeps it from running.
            state.rebuilding.store(true, Ordering::SeqCst);
            let response = onboarding_app(state.clone())
                .oneshot(mutating_post(
                    "/api/onboarding",
                    &serde_json::json!({
                        "install_services": false,
                        "build_initial_index": true,
                    }),
                ))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let body = json_of(response).await;
            assert_eq!(body["index_started"], false);
            assert_eq!(body["rebuilding"], true);
            assert!(body["warnings"].as_array().is_some_and(|w| !w.is_empty()));
            assert!(state.rebuilding.load(Ordering::SeqCst));
        });
        let _ = std::fs::remove_dir_all(&home);
    }

    fn session_cookie(response: &Response) -> Option<String> {
        response
            .headers()
            .get_all(header::SET_COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .find(|value| value.starts_with("aicx_session="))
            .map(|value| {
                value
                    .trim_start_matches("aicx_session=")
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
    }

    #[test]
    fn auth_page_is_bearer_only_and_enforces_loopback_boundary() {
        runtime().block_on(async {
            let app = auth_router("127.0.0.1".parse().unwrap());
            let page = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/auth")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(page.status(), StatusCode::OK);
            let html = text_of(page).await;
            assert!(html.contains("id=\"aicx-mark\""));
            assert!(html.contains("class=\"brand-word\">AICX</span>"));
            assert!(!html.contains("/auth/tailscale"));
            assert!(!html.contains("/auth/google"));
            assert!(!html.contains("/auth/github"));
            assert!(!html.contains("Continue with "));
            assert!(!html.contains("Not yet supported:"));
            assert!(!html.contains("aicx_dashboard_token"));
            assert!(!html.contains("id=\"login-form\""));

            let local = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/auth")
                        .header("host", "127.0.0.1:50110")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let local_html = text_of(local).await;
            assert!(local_html.contains("id=\"login-form\""));
            assert!(local_html.contains("id=\"login-token\""));
            assert!(local_html.contains("id=\"login-go\""));
            assert!(local_html.contains("/api/auth/login"));
            assert!(!local_html.contains("localStorage"));
            assert!(!local_html.contains("aicx_dashboard_token"));

            let remote = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/auth")
                        .header("host", "100.82.232.70:50110")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let remote_html = text_of(remote).await;
            assert!(!remote_html.contains("id=\"login-form\""));

            let public_bind = auth_router("0.0.0.0".parse().unwrap());
            let spoofed = public_bind
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/auth")
                        .header("host", "127.0.0.1:50110")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let spoofed_html = text_of(spoofed).await;
            assert!(
                !spoofed_html.contains("id=\"login-form\""),
                "0.0.0.0 must not render the login form"
            );

            for removed in [
                "/auth/tailscale",
                "/auth/google",
                "/auth/github",
                "/auth/google/callback",
                "/auth/github/callback",
            ] {
                let res = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(removed)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(
                    res.status(),
                    StatusCode::NOT_FOUND,
                    "phantom OAuth route {removed} must be 404"
                );
                assert!(session_cookie(&res).is_none());
            }
        });
    }

    #[test]
    fn local_dashboard_and_recovery_require_direct_loopback_get() {
        runtime().block_on(async {
            let app = onboarding_app(super::super::test_server_state(
                "127.0.0.1".parse().unwrap(),
            ));
            for uri in ["/", "/auth", "/api/auth/local"] {
                for (method, host, forwarded, expected) in [
                    ("GET", "localhost:9", false, true),
                    ("GET", "localhost:9", true, false),
                    ("GET", "example.org:9", false, false),
                    ("HEAD", "localhost:9", false, false),
                ] {
                    let mut req = axum::http::Request::builder()
                        .method(method)
                        .uri(uri)
                        .header(header::HOST, host);
                    if forwarded {
                        req = req.header("forwarded", "for=proxy");
                    }
                    let req = with_test_peer(req.body(Body::empty()).unwrap());
                    let state = super::super::test_server_state("127.0.0.1".parse().unwrap());
                    assert_eq!(eligible_for_handoff(&state, &req), expected);
                    let res = app.clone().oneshot(req).await.unwrap();
                    assert!(
                        !res.headers().contains_key(header::SET_COOKIE),
                        "{method} {uri} {host}"
                    );
                }
            }
        });
    }

    #[test]
    fn loopback_exchange_is_single_use_rejects_head_and_remote_peers() {
        runtime().block_on(async {
            let app = auth_router("127.0.0.1".parse().unwrap());
            let state = super::super::test_server_state("127.0.0.1".parse().unwrap());
            let launch =
                super::super::login_url("127.0.0.1".parse().unwrap(), 8044, &state.config.auth);
            assert!(
                launch.starts_with("http://127.0.0.1:8044/auth/exchange?code="),
                "loopback login_url must use /auth/exchange?code=, got {launch}"
            );
            assert!(
                !launch.contains("test-dashboard-token"),
                "master Bearer token must never appear in login_url"
            );
            let uri = launch.trim_start_matches("http://127.0.0.1:8044");

            // HEAD must return 405 WITHOUT burning the single-use code.
            let head = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method(axum::http::Method::HEAD)
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(head.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert!(session_cookie(&head).is_none());

            // Non-loopback ConnectInfo must never redeem the code.
            let mut remote_req = axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            remote_req
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(
                    "203.0.113.5:51000".parse::<std::net::SocketAddr>().unwrap(),
                ));
            let remote_res = app.clone().oneshot(remote_req).await.unwrap();
            assert_eq!(remote_res.status(), StatusCode::SEE_OTHER);
            assert_eq!(remote_res.headers().get(header::LOCATION).unwrap(), "/auth");
            assert!(session_cookie(&remote_res).is_none());

            // Valid loopback GET redeems the code once and sets an HttpOnly cookie.
            let mut ok_req = axum::http::Request::builder()
                .uri(uri)
                .body(Body::empty())
                .unwrap();
            // A synthetic loopback address no longer proves ownership on Linux.
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let bound = listener.local_addr().unwrap();
            let client = std::net::TcpStream::connect(bound).unwrap();
            let (_connection, peer) = listener.accept().unwrap();
            ok_req
                .extensions_mut()
                .insert(super::super::DashboardListener(bound));
            ok_req
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(peer));
            let ok_res = app.clone().oneshot(ok_req).await.unwrap();
            drop(client);
            assert_eq!(ok_res.status(), StatusCode::SEE_OTHER);
            assert_eq!(ok_res.headers().get(header::LOCATION).unwrap(), "/");
            assert_eq!(
                ok_res.headers().get(header::REFERRER_POLICY).unwrap(),
                "no-referrer"
            );
            assert_eq!(
                ok_res.headers().get(header::CACHE_CONTROL).unwrap(),
                "no-store"
            );
            let set_cookie = ok_res
                .headers()
                .get(header::SET_COOKIE)
                .and_then(|v| v.to_str().ok())
                .expect("Set-Cookie header");
            assert!(set_cookie.contains("HttpOnly"));
            assert!(set_cookie.contains("SameSite=Strict"));
            assert!(set_cookie.contains("Path=/"));
            assert!(!set_cookie.contains("test-dashboard-token"));

            // Replay of the same code fails cleanly with 303 -> /auth and no cookie.
            let replay = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(replay.status(), StatusCode::SEE_OTHER);
            assert_eq!(replay.headers().get(header::LOCATION).unwrap(), "/auth");
            assert!(session_cookie(&replay).is_none());
        });
    }

    #[test]
    fn api_auth_login_logout_and_cookie_vs_bearer_separation() {
        runtime().block_on(async {
            let app = auth_router("127.0.0.1".parse().unwrap());

            // Missing action header -> 403 CSRF guard.
            let no_csrf = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .body(Body::from(r#"{"token":"test-dashboard-token"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
            assert!(session_cookie(&no_csrf).is_none());

            // Wrong token and malformed JSON return identical 401 bodies.
            let bad_tok = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(REGENERATE_HEADER_NAME, REGENERATE_HEADER_VALUE)
                        .body(Body::from(r#"{"token":"wrong"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad_tok.status(), StatusCode::UNAUTHORIZED);
            let bad_tok_body = text_of(bad_tok).await;

            let bad_json = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(REGENERATE_HEADER_NAME, REGENERATE_HEADER_VALUE)
                        .body(Body::from("not json"))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad_json.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(text_of(bad_json).await, bad_tok_body);

            // Valid token sets HttpOnly session cookie.
            let login = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/auth/login")
                        .header(header::CONTENT_TYPE, "application/json")
                        .header(REGENERATE_HEADER_NAME, REGENERATE_HEADER_VALUE)
                        .body(Body::from(r#"{"token":"test-dashboard-token"}"#))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(login.status(), StatusCode::OK);
            let cookie = session_cookie(&login).expect("session cookie");
            assert!(!cookie.is_empty());
            assert_ne!(cookie, "test-dashboard-token");

            // Logout clears the session cookie with Max-Age=0.
            let logout = app
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri("/api/auth/logout")
                        .header(REGENERATE_HEADER_NAME, REGENERATE_HEADER_VALUE)
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(logout.status(), StatusCode::OK);
            let clear = logout
                .headers()
                .get(header::SET_COOKIE)
                .and_then(|v| v.to_str().ok())
                .expect("clear cookie");
            assert!(clear.contains("Max-Age=0"));

            // Session cookie works on dashboard routes,
            // including when preceded by an empty `aicx_session=` cookie,
            // and is REJECTED on Bearer-only /mcp (require_auth_layer).
            let auth_cfg = super::super::test_server_state("127.0.0.1".parse().unwrap())
                .config
                .auth
                .clone();
            let ok_handler = || async { StatusCode::OK };
            let dash_api = auth::layer_auth(
                Router::new().route("/api/ping", get(ok_handler)),
                auth_cfg.clone(),
                Some(&auth::SessionSecret::fixture()),
            );
            let mcp_api =
                auth::require_auth_layer(Router::new().route("/mcp", get(ok_handler)), auth_cfg);

            let with_peer = |mut req: axum::http::Request<Body>| {
                req.extensions_mut().insert(axum::extract::ConnectInfo(
                    "127.0.0.1:51000".parse::<std::net::SocketAddr>().unwrap(),
                ));
                req
            };

            let with_cookie = dash_api
                .clone()
                .oneshot(with_peer(
                    axum::http::Request::builder()
                        .uri("/api/ping")
                        .header(
                            header::COOKIE,
                            format!("aicx_session=; aicx_session={cookie}"),
                        )
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(with_cookie.status(), StatusCode::OK);

            let missing_auth = dash_api
                .clone()
                .oneshot(with_peer(
                    axum::http::Request::builder()
                        .uri("/api/ping")
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(missing_auth.status(), StatusCode::UNAUTHORIZED);
            let missing_body = text_of(missing_auth).await;

            let invalid_cookie = dash_api
                .oneshot(with_peer(
                    axum::http::Request::builder()
                        .uri("/api/ping")
                        .header(header::COOKIE, "aicx_session=bogus")
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(invalid_cookie.status(), StatusCode::UNAUTHORIZED);
            assert_eq!(
                text_of(invalid_cookie).await,
                missing_body,
                "invalid cookie and missing auth must return identical 401 bodies"
            );

            let mcp_with_cookie = mcp_api
                .oneshot(with_peer(
                    axum::http::Request::builder()
                        .uri("/mcp")
                        .header(header::COOKIE, format!("aicx_session={cookie}"))
                        .body(Body::empty())
                        .unwrap(),
                ))
                .await
                .unwrap();
            assert_eq!(
                mcp_with_cookie.status(),
                StatusCode::UNAUTHORIZED,
                "/mcp must remain Bearer-only and reject browser session cookies"
            );
        });
    }

    #[test]
    fn browse_honors_and_clamps_limit_while_preserving_corpus_stats() {
        runtime().block_on(async {
            let state = super::super::test_server_state("127.0.0.1".parse().unwrap());
            {
                let mut snap = state.snapshot.write().await;
                snap.payload.records = (0..5)
                    .map(|idx| crate::dashboard::DashboardRecord {
                        id: idx,
                        project: "proj".to_string(),
                        agent: "claude".to_string(),
                        date: format!("2026-12-0{}", idx + 1),
                        time: "10:00".to_string(),
                        kind: "conversations".to_string(),
                        extension: "md".to_string(),
                        file_name: format!("f{idx}.md"),
                        relative_path: format!("proj/f{idx}.md"),
                        absolute_path: format!("/tmp/proj/f{idx}.md"),
                        bytes: 100,
                        size_human: "100 B".to_string(),
                        modified_utc: "2026-12-01T10:00:00Z".to_string(),
                        sort_ts: 1000 + idx as i64,
                        entry_count: Some(1),
                        preview: "preview".to_string(),
                        session_id: format!("s{idx}"),
                        header: format!("h{idx}"),
                        search_blob: String::new(),
                        detail_text: String::new(),
                        body_chars_total: 7,
                        body_truncated: false,
                        catalog_entry: None,
                    })
                    .collect();
                snap.payload.stats.total_files = 5;
                snap.stats.total_files = 5;
                snap.payload.projects = vec!["proj".to_string()];
            }
            let app = Router::new()
                .route("/api/browse", get(super::super::browse::get_browse))
                .with_state(state);

            let res = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/api/browse?limit=2")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(res.status(), StatusCode::OK);
            let body: serde_json::Value = serde_json::from_str(&text_of(res).await).unwrap();
            assert_eq!(body["records"].as_array().unwrap().len(), 2);
            assert_eq!(body["stats"]["total_files"], 5);
            assert_eq!(body["projects"], serde_json::json!(["proj"]));

            let clamped = app
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/api/browse?limit=0")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(clamped.status(), StatusCode::OK);
            let clamped_body: serde_json::Value =
                serde_json::from_str(&text_of(clamped).await).unwrap();
            assert_eq!(clamped_body["records"].as_array().unwrap().len(), 1);
        });
    }
}
