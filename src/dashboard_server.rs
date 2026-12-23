//! AI Contexters dashboard HTTP server runtime.
//!
//! Serves the local dashboard UI and supports live search/regeneration APIs.

use anyhow::{Context, Result};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use chrono::{DateTime, Utc};
use serde::Serialize;
use std::{
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::RwLock;

#[cfg(test)]
use std::path::Path;
#[cfg(test)]
use std::{fs, io::Write};

use crate::auth::{self, AuthConfig};
use crate::dashboard::{self, DashboardPayload, DashboardScope, DashboardStats};

mod browse;
mod continuity;
mod cors;
#[cfg(target_os = "linux")]
mod exchange_peer;
mod intents;
mod operator;
mod search;
use cors::dashboard_cors_middleware;
pub use cors::{DashboardCorsPolicy, policy_for_hybrid_bind, validate_dashboard_host_policy};

const REGENERATE_HEADER_NAME: &str = "x-ai-contexters-action";
const REGENERATE_HEADER_VALUE: &str = "regenerate";

/// Runtime configuration for dashboard server mode.
#[derive(Debug, Clone)]
pub struct DashboardServerConfig {
    pub aicx_home: PathBuf,
    pub scope: DashboardScope,
    pub title: String,
    pub preview_chars: usize,
    /// Legacy compatibility path surfaced in status; server mode does not write it.
    pub artifact_path: PathBuf,
    pub cors_policy: DashboardCorsPolicy,
    pub host: IpAddr,
    pub port: u16,
    pub auth: AuthConfig,
    pub allow_no_origin: bool,
}

#[derive(Debug, Clone)]
struct DashboardSnapshot {
    /// Scanned payload (records, projects, agents, kinds, stats).
    payload: DashboardPayload,
    generated_at: DateTime<Utc>,
    stats: DashboardStats,
    assumptions: Vec<String>,
    build_count: u64,
    last_error: Option<String>,
    scan_status: DashboardScanStatus,
}

impl DashboardSnapshot {
    fn from_build(build: BuildOutput) -> Self {
        Self {
            stats: build.payload.stats.clone(),
            assumptions: build.payload.assumptions.clone(),
            payload: build.payload,
            generated_at: build.generated_at,
            build_count: 1,
            last_error: None,
            scan_status: DashboardScanStatus::Ready,
        }
    }

    fn deferred(config: &DashboardServerConfig) -> Self {
        let assumption =
            "Dashboard data has not been scanned; request /api/browse or POST /api/regenerate to load it."
                .to_string();
        Self {
            payload: DashboardPayload {
                generated_at: String::new(),
                aicx_home: config.aicx_home.display().to_string(),
                stats: DashboardStats::default(),
                assumptions: vec![assumption.clone()],
                projects: Vec::new(),
                agents: Vec::new(),
                kinds: Vec::new(),
                records: Vec::new(),
            },
            generated_at: Utc::now(),
            stats: DashboardStats::default(),
            assumptions: vec![assumption],
            build_count: 0,
            last_error: None,
            scan_status: DashboardScanStatus::NotScanned,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DashboardScanStatus {
    NotScanned,
    Ready,
}

impl DashboardScanStatus {
    fn label(self) -> &'static str {
        match self {
            Self::NotScanned => "not_scanned",
            Self::Ready => "ready",
        }
    }
}

#[derive(Debug)]
struct DashboardServerState {
    session_secret: auth::SessionSecret,
    config: DashboardServerConfig,
    snapshot: RwLock<DashboardSnapshot>,
    rebuilding: AtomicBool,
}

#[derive(Debug)]
struct BuildOutput {
    payload: DashboardPayload,
    generated_at: DateTime<Utc>,
}

#[derive(Debug, Serialize)]
struct DashboardStatusResponse {
    ok: bool,
    mode: &'static str,
    rebuilding: bool,
    scan_status: &'static str,
    generated_at: Option<String>,
    build_count: u64,
    aicx_home: String,
    artifact_path: String,
    artifact_written: bool,
    title: String,
    preview_chars: usize,
    stats: Option<DashboardStats>,
    assumptions: Vec<String>,
    last_error: Option<String>,
    survey_required: bool,
}

#[derive(Debug, Serialize)]
struct DashboardRegenerateResponse {
    ok: bool,
    mode: &'static str,
    regenerated_at: String,
    build_count: u64,
    artifact_path: String,
    artifact_written: bool,
    stats: DashboardStats,
}

#[derive(Debug, Serialize)]
struct ErrorResponse {
    ok: bool,
    error: String,
}

fn redacted_json(payload: impl Serialize) -> Json<serde_json::Value> {
    let mut value = serde_json::to_value(payload).unwrap_or_else(|_| {
        tracing::error!("failed to serialize dashboard response");
        serde_json::json!({"ok": false, "error": "could not serialize dashboard response"})
    });
    crate::redact::redact_json_value(&mut value);
    Json(value)
}

fn forbidden_response(reason: &'static str, detail: impl std::fmt::Display) -> Response {
    tracing::warn!(
        reason,
        detail = %crate::redact::redact_secrets(&detail.to_string()),
        "dashboard security check rejected request"
    );
    (
        StatusCode::FORBIDDEN,
        redacted_json(ErrorResponse {
            ok: false,
            error: "Forbidden".to_string(),
        }),
    )
        .into_response()
}

struct RebuildFlagGuard<'a> {
    flag: &'a AtomicBool,
}

impl<'a> RebuildFlagGuard<'a> {
    fn new(flag: &'a AtomicBool) -> Self {
        Self { flag }
    }
}

impl Drop for RebuildFlagGuard<'_> {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Run dashboard server and block until process is terminated.
pub async fn run_dashboard_server(config: DashboardServerConfig) -> Result<()> {
    run_dashboard_server_with_browser(config, false).await
}

/// Only a real listener can request a desktop hand-off. Never construct the
/// destination from a request header or launch before a successful bind.
#[derive(Clone, Copy)]
pub(crate) struct DashboardListener(pub SocketAddr);

pub async fn run_dashboard_server_with_browser(
    config: DashboardServerConfig,
    open: bool,
) -> Result<()> {
    validate_dashboard_host_policy(config.host, &config.cors_policy, true, &config.auth)?;

    let app = dashboard_router(config.clone(), true, false).await?;

    let auth_source_label = config.auth.source.describe();

    let addr = SocketAddr::new(config.host, config.port);
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("Failed to bind dashboard server on http://{addr}"))?;

    eprintln!("✓ Dashboard server started (PWA shell)");
    eprintln!("  URL: http://{addr}");
    eprintln!("  Browse:    GET  http://{addr}/api/browse?sort=newest&since=24h&project=<p>");
    eprintln!("  Detail:    GET  http://{addr}/api/detail?id=<n>");
    eprintln!("  Chunk:     GET  http://{addr}/api/chunk?id=<n>");
    eprintln!("  Context:   GET  http://{addr}/api/context");
    eprintln!("  Status:    GET  http://{addr}/api/status");
    eprintln!("  Regenerate: POST http://{addr}/api/regenerate");
    eprintln!(
        "  Semantic:  GET  http://{addr}/api/search/semantic?q=<query>&project=<p>&score=<min>"
    );
    eprintln!("  Steer:     GET  http://{addr}/api/search/steer?run_id=<id>&project=<p>");
    eprintln!("  PWA:       GET  http://{addr}/manifest.webmanifest");
    eprintln!(
        "  Required header: {}: {}",
        REGENERATE_HEADER_NAME, REGENERATE_HEADER_VALUE
    );
    if config.allow_no_origin {
        eprintln!("  Mutation origin gate: allow no-Origin/no-Referer requests");
    } else {
        eprintln!("  Mutation origin gate: require Origin or Referer");
    }
    eprintln!("  AICX home: {}", config.aicx_home.display());
    eprintln!("  CORS: {}", config.cors_policy.label());
    eprintln!("  Auth: Bearer required on data routes (source: {auth_source_label})");
    eprintln!(
        "  Browser: direct local browsers sign in automatically; remote or proxied access needs a Bearer token"
    );
    if let Some(msg) = auth::proxy_rate_limit_warning(config.host) {
        eprintln!("  ⚠ Rate-limit (proxy): {msg}");
    }

    let bound = DashboardListener(listener.local_addr()?);
    let app = app.layer(axum::Extension(bound));
    if open && config.auth.is_enforced() && config.host.is_loopback() {
        tokio::spawn(operator::launch_browser(bound));
    }
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .context("Dashboard server runtime terminated unexpectedly")
}

fn exchange_url(addr: SocketAddr, code: &str) -> String {
    format!("http://{addr}/auth/exchange?code={code}")
}

/// Browser launch URL.
///
/// On loopback with auth enforced this is a one-time `/auth/exchange` link: a
/// random code (30 s, single use) that the server turns into an `HttpOnly`
/// session cookie. The master token is never put in the URL, so it cannot leak
/// through `argv` (`ps`), shell history or the browser address bar.
/// Registering the code lives in this process, so the launcher and the server
/// must be the same process, as they are for `aicx dashboard`.
pub fn login_url(host: IpAddr, port: u16, auth: &AuthConfig) -> String {
    let addr = SocketAddr::new(host, port);
    if auth.is_enforced()
        && host.is_loopback()
        && let Some(code) = auth::issue_login_nonce()
    {
        exchange_url(addr, &code)
    } else {
        format!("http://{addr}/")
    }
}

/// Dashboard routes for a dedicated server or the hybrid HTTP listener.
///
/// `mount_health` is false on the hybrid listener because MCP already owns
/// `/health`. `allow_empty_scan` keeps that listener up when the corpus scan
/// cannot run; the shell and onboarding survey still bind.
pub async fn dashboard_router(
    config: DashboardServerConfig,
    mount_health: bool,
    allow_empty_scan: bool,
) -> Result<Router> {
    let initial = match rebuild_dashboard(&config) {
        Ok(build) => build,
        Err(err) if allow_empty_scan => {
            tracing::warn!(
                error = %err,
                "dashboard scan failed; serving an empty shell with onboarding"
            );
            empty_build(&config)
        }
        Err(err) => return Err(err.context("Initial dashboard build failed")),
    };
    Ok(assemble_router(
        Arc::new(DashboardServerState {
            session_secret: auth::SessionSecret::load(&config.aicx_home)?,
            config,
            snapshot: RwLock::new(DashboardSnapshot::from_build(initial)),
            rebuilding: AtomicBool::new(false),
        }),
        mount_health,
    ))
}

/// Build the hybrid MCP/dashboard router without touching the corpus.
///
/// MCP health and tools must bind independently from the optional dashboard
/// dataset. The first explicit browse or regenerate request performs the scan.
pub async fn dashboard_router_deferred(
    config: DashboardServerConfig,
    mount_health: bool,
) -> Result<Router> {
    let initial = DashboardSnapshot::deferred(&config);
    let state = Arc::new(DashboardServerState {
        session_secret: auth::SessionSecret::load(&config.aicx_home)?,
        config,
        snapshot: RwLock::new(initial),
        rebuilding: AtomicBool::new(false),
    });
    Ok(assemble_router(state, mount_health))
}

fn assemble_router(state: Arc<DashboardServerState>, mount_health: bool) -> Router {
    let mut public_router: Router<Arc<DashboardServerState>> = Router::new()
        .route("/", get(get_dashboard_html))
        .route("/manifest.webmanifest", get(get_manifest))
        .route("/service-worker.js", get(get_service_worker))
        .route("/auth", get(operator::get_auth_page))
        .route(
            "/api/auth/local",
            get(operator::local_auto_auth).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route(
            "/auth/exchange",
            get(operator::get_auth_exchange).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        );
    if mount_health {
        public_router = public_router
            .route("/health", get(get_health))
            .route("/api/health", get(get_health));
    } else {
        public_router = public_router.route("/api/health", get(get_health));
    }

    let api_router: Router<Arc<DashboardServerState>> = Router::new()
        .route("/api/status", get(get_status))
        .route(
            "/api/auth/session",
            get(|| async { StatusCode::NO_CONTENT }),
        )
        .route("/api/browse", get(get_browse_on_demand))
        .route("/api/intents", get(intents::get_intents))
        .route("/api/detail", get(browse::get_detail))
        .route("/api/chunk", get(browse::get_chunk))
        .route("/api/context", get(get_context))
        .route("/api/continuity", get(continuity::get_continuity))
        .route("/api/regenerate", post(regenerate_dashboard))
        .route("/api/search/semantic", get(search::get_semantic_search))
        .route("/api/search/cross", get(search::cross_search_gone))
        .route("/api/search/steer", get(search::steer_search))
        .route(
            "/api/phrases",
            get(operator::get_phrases).put(operator::put_phrases),
        )
        .route("/api/onboarding", post(operator::post_onboarding))
        .route(
            "/api/onboarding/source-counts",
            get(operator::get_source_counts),
        )
        .route("/api/onboarding/state", get(operator::get_onboarding_state))
        .route(
            "/api/onboarding/phrase-suggestions",
            get(operator::get_phrase_suggestions),
        )
        .route(
            "/api/onboarding/preview-phrases",
            post(operator::post_preview_phrases),
        )
        .route("/api/index", post(operator::post_index));

    let api_router = auth::layer_auth(
        api_router,
        state.config.auth.clone(),
        Some(&state.session_secret),
    );

    // Login and logout are the only unauthenticated POSTs. They sit outside the
    // auth layer (nobody has a session yet) but inside the rate limit.
    let session_router: Router<Arc<DashboardServerState>> = auth::rate_limited(
        Router::new()
            .route("/api/auth/login", post(operator::post_auth_login))
            .route("/api/auth/logout", post(operator::post_auth_logout)),
    );

    public_router
        .merge(session_router)
        .merge(api_router)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            dashboard_cors_middleware,
        ))
        .with_state(state)
}

fn empty_build(config: &DashboardServerConfig) -> BuildOutput {
    BuildOutput {
        payload: DashboardPayload {
            generated_at: Utc::now().to_rfc3339(),
            aicx_home: config.aicx_home.display().to_string(),
            stats: DashboardStats::default(),
            assumptions: vec![
                "Dashboard scan was unavailable; the shell still serves the onboarding survey."
                    .to_string(),
            ],
            projects: Vec::new(),
            agents: Vec::new(),
            kinds: Vec::new(),
            records: Vec::new(),
        },
        generated_at: Utc::now(),
    }
}

#[cfg(test)]
fn test_server_state(host: std::net::IpAddr) -> Arc<DashboardServerState> {
    test_server_state_at(host, std::env::temp_dir())
}

#[cfg(test)]
fn test_server_state_at(
    host: std::net::IpAddr,
    aicx_home: std::path::PathBuf,
) -> Arc<DashboardServerState> {
    let config = DashboardServerConfig {
        aicx_home,
        scope: DashboardScope::default(),
        title: "test".to_string(),
        preview_chars: 320,
        artifact_path: std::env::temp_dir().join("aicx-dashboard.html"),
        cors_policy: DashboardCorsPolicy::Local,
        host,
        port: 9,
        auth: AuthConfig {
            token: Some("test-dashboard-token".to_string()),
            source: auth::AuthSource::Cli,
        },
        allow_no_origin: true,
    };
    let initial = empty_build(&config);
    Arc::new(DashboardServerState {
        session_secret: auth::SessionSecret::fixture(),
        config,
        snapshot: RwLock::new(DashboardSnapshot::from_build(initial)),
        rebuilding: AtomicBool::new(false),
    })
}

async fn get_dashboard_html(
    State(state): State<Arc<DashboardServerState>>,
    request: axum::extract::Request,
) -> impl IntoResponse {
    if let Some(response) = operator::handoff_page(&state, request).await {
        return response;
    }
    let shell_html = dashboard::render_server_shell_html_for(&state.config.title, false, true);
    let mut headers = HeaderMap::new();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert(
        "permissions-policy",
        HeaderValue::from_static("interest-cohort=()"),
    );
    (headers, Html(shell_html)).into_response()
}

async fn get_health() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "service": "aicx-dashboard",
        "version": crate::BUILD_VERSION,
    }))
}

async fn get_status(State(state): State<Arc<DashboardServerState>>) -> Json<serde_json::Value> {
    let survey_required = crate::onboarding::needs_full_survey(&state.config.aicx_home);
    let rebuilding = state.rebuilding.load(Ordering::SeqCst);
    match state.snapshot.try_read() {
        Ok(snapshot) => redacted_json(DashboardStatusResponse {
            ok: true,
            mode: "server-shell",
            rebuilding,
            scan_status: snapshot.scan_status.label(),
            generated_at: (snapshot.scan_status == DashboardScanStatus::Ready)
                .then(|| snapshot.generated_at.to_rfc3339()),
            build_count: snapshot.build_count,
            aicx_home: state.config.aicx_home.display().to_string(),
            artifact_path: state.config.artifact_path.display().to_string(),
            artifact_written: false,
            title: state.config.title.clone(),
            preview_chars: state.config.preview_chars,
            stats: (snapshot.scan_status == DashboardScanStatus::Ready)
                .then(|| snapshot.stats.clone()),
            assumptions: snapshot.assumptions.clone(),
            last_error: snapshot.last_error.clone(),
            survey_required,
        }),
        Err(_) => redacted_json(DashboardStatusResponse {
            ok: true,
            mode: "server-shell",
            rebuilding: true,
            scan_status: "unavailable",
            generated_at: None,
            build_count: 0,
            aicx_home: state.config.aicx_home.display().to_string(),
            artifact_path: state.config.artifact_path.display().to_string(),
            artifact_written: false,
            title: state.config.title.clone(),
            preview_chars: state.config.preview_chars,
            stats: None,
            assumptions: Vec::new(),
            last_error: None,
            survey_required,
        }),
    }
}

async fn rebuild_snapshot(
    state: &Arc<DashboardServerState>,
) -> std::result::Result<DashboardRegenerateResponse, String> {
    let config = state.config.clone();
    let rebuilt = tokio::task::spawn_blocking(move || rebuild_dashboard(&config)).await;
    let build = match rebuilt {
        Ok(Ok(build)) => build,
        Ok(Err(err)) => {
            let message = format!("{err:#}");
            state.snapshot.write().await.last_error = Some(message.clone());
            return Err(message);
        }
        Err(err) => {
            let message = format!("Regeneration task join failure: {err}");
            state.snapshot.write().await.last_error = Some(message.clone());
            return Err(message);
        }
    };

    let mut snapshot = state.snapshot.write().await;
    snapshot.stats = build.payload.stats.clone();
    snapshot.assumptions = build.payload.assumptions.clone();
    snapshot.payload = build.payload;
    snapshot.generated_at = build.generated_at;
    snapshot.build_count = snapshot.build_count.saturating_add(1);
    snapshot.last_error = None;
    snapshot.scan_status = DashboardScanStatus::Ready;

    Ok(DashboardRegenerateResponse {
        ok: true,
        mode: "server-shell",
        regenerated_at: snapshot.generated_at.to_rfc3339(),
        build_count: snapshot.build_count,
        artifact_path: state.config.artifact_path.display().to_string(),
        artifact_written: false,
        stats: snapshot.stats.clone(),
    })
}

async fn get_browse_on_demand(
    State(state): State<Arc<DashboardServerState>>,
    params: std::result::Result<
        axum::extract::Query<browse::BrowseParams>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    if params.is_err()
        || params.as_ref().is_ok_and(|q| q.catalog)
        || crate::catalog::sessions_path_for(&state.config.aicx_home).is_file()
    {
        return browse::get_browse(State(state), params).await;
    }
    let scan_deferred = state.snapshot.read().await.scan_status == DashboardScanStatus::NotScanned;
    if scan_deferred {
        if state.rebuilding.swap(true, Ordering::SeqCst) {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: "still_reading".to_string(),
                }),
            )
                .into_response();
        }
        let _flag_guard = RebuildFlagGuard::new(&state.rebuilding);
        if let Err(error) = rebuild_snapshot(&state).await {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                redacted_json(ErrorResponse { ok: false, error }),
            )
                .into_response();
        }
    }

    browse::get_browse(State(state), params).await
}

async fn regenerate_dashboard(
    State(state): State<Arc<DashboardServerState>>,
    headers: HeaderMap,
) -> Response {
    // Mutation gate: require the action header, Bearer auth, and by default an
    // Origin/Referer that matches the configured dashboard origin policy.
    let header_ok = headers
        .get(REGENERATE_HEADER_NAME)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.eq_ignore_ascii_case(REGENERATE_HEADER_VALUE));

    if !header_ok {
        return forbidden_response(
            "missing_or_invalid_action_header",
            format!("expected {REGENERATE_HEADER_NAME}: {REGENERATE_HEADER_VALUE}"),
        );
    }

    let origin_str = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let referer_str = headers.get(header::REFERER).and_then(|v| v.to_str().ok());
    let source_url = origin_str.or(referer_str);

    if source_url.is_none() && !state.config.allow_no_origin {
        return forbidden_response(
            "missing_origin_or_referer",
            "mutating dashboard request had neither Origin nor Referer",
        );
    }

    if let Some(source_url) = source_url
        && !state.config.cors_policy.allows_origin(source_url)
    {
        return forbidden_response(
            "origin_or_referer_rejected",
            format!(
                "source={source_url}; policy={}",
                state.config.cors_policy.label()
            ),
        );
    }

    if state.rebuilding.swap(true, Ordering::SeqCst) {
        return (
            StatusCode::CONFLICT,
            redacted_json(ErrorResponse {
                ok: false,
                error: "Dashboard regeneration already in progress.".to_string(),
            }),
        )
            .into_response();
    }
    let _flag_guard = RebuildFlagGuard::new(&state.rebuilding);

    match rebuild_snapshot(&state).await {
        Ok(response) => (StatusCode::OK, redacted_json(response)).into_response(),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            redacted_json(ErrorResponse { ok: false, error }),
        )
            .into_response(),
    }
}

// ============================================================================
// Context / PWA endpoints
// ============================================================================

async fn get_context(State(state): State<Arc<DashboardServerState>>) -> Json<serde_json::Value> {
    let snapshot = state.snapshot.read().await;
    redacted_json(serde_json::json!({
        "ok": true,
        "version": crate::BUILD_VERSION,
        "aicx_home": state.config.aicx_home.display().to_string(),
        "host": state.config.host.to_string(),
        "port": state.config.port,
        "scan_status": snapshot.scan_status.label(),
        "generated_at": (snapshot.scan_status == DashboardScanStatus::Ready)
            .then(|| snapshot.generated_at.to_rfc3339()),
        "build_count": snapshot.build_count,
        "stats": (snapshot.scan_status == DashboardScanStatus::Ready)
            .then(|| snapshot.stats.clone()),
    }))
}

async fn get_manifest() -> Response {
    let manifest = serde_json::json!({
        "name": "aicx Dashboard",
        "short_name": "aicx",
        "description": "AI Context Browser \u{2014} operator retrieval dashboard",
        "start_url": "/",
        "scope": "/",
        "display": "standalone",
        "theme_color": "#0e0e0e",
        "background_color": "#0e0e0e",
        "icons": []
    });
    let body = serde_json::to_string_pretty(&manifest).unwrap_or_default();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/manifest+json"),
    );
    (headers, body).into_response()
}

async fn get_service_worker() -> Response {
    let sw_js = concat!(
        "const CACHE_NAME='aicx-shell-v",
        env!("AICX_BUILD_VERSION"),
        "-auth';\
const SHELL_URLS=['/','/manifest.webmanifest'];\
self.addEventListener('install',e=>{e.waitUntil(caches.open(CACHE_NAME)\
.then(c=>c.addAll(SHELL_URLS)));self.skipWaiting();});\
self.addEventListener('activate',e=>{e.waitUntil(caches.keys()\
.then(ks=>Promise.all(ks.filter(k=>k.startsWith('aicx-shell-')&&k!==CACHE_NAME).map(k=>caches.delete(k))))\
.then(()=>self.clients.claim()));});\
self.addEventListener('fetch',e=>{const u=new URL(e.request.url);\
if(e.request.method!=='GET'||u.origin!==self.location.origin||u.search||!SHELL_URLS.includes(u.pathname))return;\
e.respondWith(fetch(e.request).then(resp=>{if(resp.ok){const copy=resp.clone();\
caches.open(CACHE_NAME).then(c=>c.put(e.request,copy)).catch(()=>{});}return resp;}).catch(()=>caches.match(e.request).then(r=>{if(r)return r;\
if(e.request.mode==='navigate')\
return new Response('<html><body style=\"background:#0e0e0e;color:#f5f1e7;\
font-family:system-ui;display:flex;align-items:center;justify-content:center;\
height:100vh;margin:0\"><div style=\"text-align:center\"><h1>aicx archive not \
reachable</h1><p>Start the server with <code>aicx dashboard --serve</code></p>\
</div></body></html>',{headers:{'Content-Type':'text/html'}});return Response.error();})));});"
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/javascript; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    (headers, sw_js).into_response()
}

fn rebuild_dashboard(config: &DashboardServerConfig) -> Result<BuildOutput> {
    // Server mode: scan only — no static HTML rendering, no artifact write.
    // The server shell HTML is pre-built once at startup; all data reaches
    // clients through the /api/* endpoints.
    let payload = dashboard::scan_current_payload_scoped(
        &config.aicx_home,
        config.preview_chars,
        &config.scope,
    )?;

    Ok(BuildOutput {
        payload,
        generated_at: Utc::now(),
    })
}

#[cfg(test)]
fn write_dashboard_artifact(path: &Path, html: &str) -> Result<()> {
    let mut output_path = crate::sanitize::validate_write_path(path)?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create output directory: {}", parent.display()))?;
    }
    output_path = crate::sanitize::validate_write_path(&output_path)?;

    let base_name = output_path
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or("dashboard-artifact");

    let mut temp_slot = None;
    for attempt in 0..32u32 {
        let stamp = Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let tmp_path = output_path.with_file_name(format!(
            ".{}.{}.{}.tmp",
            base_name,
            std::process::id(),
            stamp.saturating_add(i64::from(attempt))
        ));

        crate::sanitize::validate_write_path(&tmp_path).with_context(|| {
            format!(
                "Temporary artifact path failed validation: {}",
                tmp_path.display()
            )
        })?;

        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                temp_slot = Some((tmp_path, file));
                break;
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "Failed to create temporary artifact: {}",
                        tmp_path.display()
                    )
                });
            }
        }
    }

    let (tmp_path, mut tmp_file) = temp_slot
        .ok_or_else(|| anyhow::anyhow!("Failed to allocate unique temporary artifact path"))?;

    tmp_file
        .write_all(html.as_bytes())
        .with_context(|| format!("Failed to write temporary artifact: {}", tmp_path.display()))?;
    tmp_file
        .sync_all()
        .with_context(|| format!("Failed to sync temporary artifact: {}", tmp_path.display()))?;
    drop(tmp_file);

    if let Err(rename_err) = fs::rename(&tmp_path, &output_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(rename_err).with_context(|| {
            format!(
                "Failed to atomically replace dashboard artifact: {}",
                output_path.display()
            )
        });
    }

    Ok(())
}

#[cfg(test)]
mod tests;
