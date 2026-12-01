//! Operator surfaces on the dashboard: phrase file and index trigger.

use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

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
    if spawn_index_operation(state, move || {
        let reporter = crate::progress::select_reporter(true);
        if let Err(error) =
            crate::source_index::build_with_reporter(&home, &[], false, false, true, reporter)
        {
            tracing::error!(%error, "dashboard index build failed");
        }
    })
    .is_none()
    {
        return (
            StatusCode::CONFLICT,
            redacted_json(JsonError {
                error: "operation_in_progress",
                detail: "A dashboard scan or index build is already in progress.".to_string(),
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
    headers: HeaderMap,
) -> Html<String> {
    let page = AUTH_HTML
        .replace("<!--mark-->", crate::dashboard::AICX_MARK_SVG)
        .replace("Continue with ", "Not yet supported: ");
    // The passphrase form is a local paste of the bearer token. A non-loopback
    // bind, including 0.0.0.0, must not render it even if the Host header says
    // 127.0.0.1.
    let passphrase = if state.config.host.is_loopback() && passphrase_on_loopback(&headers) {
        PASSPHRASE_HTML
    } else {
        ""
    };
    Html(page.replace("<!--passphrase-->", passphrase))
}

/// The six onboarding pillars, read from this machine.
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
            index_started = spawn_index_operation(state.clone(), move || {
                crate::onboarding::run_onboarding_index_job(&home);
            })
            .is_some();
            if !index_started {
                warnings.push("index not started: a build is already running".to_string());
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

pub(super) async fn auth_tailscale(headers: HeaderMap) -> Response {
    let login = headers
        .get("tailscale-user-login")
        .and_then(|value| value.to_str().ok());
    let Some(identity) = login.and_then(tailscale_identity) else {
        return (
            StatusCode::UNAUTHORIZED,
            Html(
                "<p>Tailscale Serve did not present Tailscale-User-Login. Publish this dashboard with <code>tailscale serve</code>. There is no separate Tailscale OAuth app.</p>",
            ),
        )
            .into_response();
    };
    session_unavailable(&identity)
}

pub(super) async fn auth_google_start(headers: HeaderMap) -> Response {
    oauth_start(
        "google",
        "https://accounts.google.com/o/oauth2/v2/auth",
        "openid email",
        "AICX_GOOGLE_CLIENT_ID",
        &headers,
    )
}

pub(super) async fn auth_github_start(headers: HeaderMap) -> Response {
    oauth_start(
        "github",
        "https://github.com/login/oauth/authorize",
        "read:user user:email",
        "AICX_GITHUB_CLIENT_ID",
        &headers,
    )
}

struct OauthProvider {
    name: &'static str,
    token_url: &'static str,
    identity_url: &'static str,
    client_env: &'static str,
    secret_env: &'static str,
    identity_of: fn(&str) -> Option<String>,
}

const GOOGLE_PROVIDER: OauthProvider = OauthProvider {
    name: "google",
    token_url: "https://oauth2.googleapis.com/token",
    identity_url: "https://openidconnect.googleapis.com/v1/userinfo",
    client_env: "AICX_GOOGLE_CLIENT_ID",
    secret_env: "AICX_GOOGLE_CLIENT_SECRET",
    identity_of: google_identity,
};

const GITHUB_PROVIDER: OauthProvider = OauthProvider {
    name: "github",
    token_url: "https://github.com/login/oauth/access_token",
    identity_url: "https://api.github.com/user",
    client_env: "AICX_GITHUB_CLIENT_ID",
    secret_env: "AICX_GITHUB_CLIENT_SECRET",
    identity_of: github_identity,
};

pub(super) async fn auth_google_callback(
    headers: HeaderMap,
    Query(query): Query<OauthQuery>,
) -> Response {
    finish_oauth(&GOOGLE_PROVIDER, &headers, &query).await
}

pub(super) async fn auth_github_callback(
    headers: HeaderMap,
    Query(query): Query<OauthQuery>,
) -> Response {
    finish_oauth(&GITHUB_PROVIDER, &headers, &query).await
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct OauthQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

pub(crate) fn oauth_authorize_url(
    base: &str,
    client_id: &str,
    redirect: &str,
    scope: &str,
    state: &str,
) -> String {
    format!(
        "{base}?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}",
        urlencoding_min(client_id),
        urlencoding_min(redirect),
        urlencoding_min(scope),
        urlencoding_min(state)
    )
}

pub(crate) fn tailscale_identity(login: &str) -> Option<String> {
    let login = login.trim();
    if login.is_empty() || login.len() > 200 {
        return None;
    }
    if !login.bytes().all(|byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'@' | b'.' | b'_' | b'-' | b'+')
    }) {
        return None;
    }
    Some(format!("tailscale:{login}"))
}

pub(crate) fn google_identity(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let id = value
        .get("email")
        .and_then(|item| item.as_str())
        .filter(|item| !item.is_empty())
        .or_else(|| value.get("sub").and_then(|item| item.as_str()))?;
    Some(format!("google:{id}"))
}

pub(crate) fn github_identity(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let login = value
        .get("login")
        .and_then(|item| item.as_str())
        .filter(|item| !item.is_empty())?;
    Some(format!("github:{login}"))
}

fn oauth_start(
    provider: &str,
    base: &str,
    scope: &str,
    client_env: &str,
    headers: &HeaderMap,
) -> Response {
    let Some(client_id) = std::env::var(client_env)
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Html(format!(
                "<p>{provider} is not configured. Set {client_env}.</p>"
            )),
        )
            .into_response();
    };
    let origin = public_origin(headers);
    let redirect = format!("{origin}/auth/{provider}/callback");
    let state = random_hex(16);
    let url = oauth_authorize_url(base, &client_id, &redirect, scope, &state);
    let mut response_headers = HeaderMap::new();
    if let Ok(location) = HeaderValue::from_str(&url) {
        response_headers.insert(header::LOCATION, location);
    }
    append_cookie(
        &mut response_headers,
        &format!("aicx_oauth_state={state}; HttpOnly; SameSite=Lax; Path=/; Max-Age=600"),
    );
    append_cookie(
        &mut response_headers,
        &format!(
            "aicx_oauth_redirect={}; HttpOnly; SameSite=Lax; Path=/; Max-Age=600",
            hex::encode(redirect.as_bytes())
        ),
    );
    (StatusCode::FOUND, response_headers).into_response()
}

async fn finish_oauth(
    provider: &OauthProvider,
    headers: &HeaderMap,
    query: &OauthQuery,
) -> Response {
    if query
        .error
        .as_deref()
        .is_some_and(|value| !value.is_empty())
    {
        return html_status(
            StatusCode::BAD_REQUEST,
            "<p>The provider refused the sign-in.</p>",
        );
    }
    let Some(code) = query.code.as_deref().filter(|value| !value.is_empty()) else {
        return html_status(
            StatusCode::BAD_REQUEST,
            "<p>Missing authorization code.</p>",
        );
    };
    let Some(state) = query.state.as_deref().filter(|value| !value.is_empty()) else {
        return html_status(StatusCode::BAD_REQUEST, "<p>Missing OAuth state.</p>");
    };
    let Some(state_cookie) = cookie_value(headers, "aicx_oauth_state") else {
        return html_status(
            StatusCode::BAD_REQUEST,
            "<p>Missing OAuth state cookie.</p>",
        );
    };
    if !eq_secret(state, &state_cookie) {
        return html_status(StatusCode::BAD_REQUEST, "<p>OAuth state did not match.</p>");
    }
    let Some(redirect) = cookie_value(headers, "aicx_oauth_redirect")
        .and_then(|value| hex::decode(value).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok())
    else {
        return html_status(StatusCode::BAD_REQUEST, "<p>Missing OAuth redirect.</p>");
    };
    let Some(client_id) = std::env::var(provider.client_env)
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return html_status(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!(
                "<p>{} is not configured. Set {}.</p>",
                provider.name, provider.client_env
            ),
        );
    };
    let Some(secret) = std::env::var(provider.secret_env)
        .ok()
        .filter(|value| !value.is_empty())
    else {
        return html_status(
            StatusCode::SERVICE_UNAVAILABLE,
            &format!(
                "<p>{} callback needs {} before a code can be exchanged.</p>",
                provider.name, provider.secret_env
            ),
        );
    };
    let identity = exchange_identity(
        provider.token_url,
        provider.identity_url,
        &client_id,
        &secret,
        code,
        &redirect,
        provider.identity_of,
    )
    .await;
    session_or_refuse(identity)
}

fn session_or_refuse(identity: Result<String, String>) -> Response {
    match identity {
        Ok(identity) => session_unavailable(&identity),
        Err(_) => html_status(
            StatusCode::BAD_GATEWAY,
            "<p>The provider did not return an identity. No session was created.</p>",
        ),
    }
}

async fn exchange_identity(
    token_url: &str,
    identity_url: &str,
    client_id: &str,
    secret: &str,
    code: &str,
    redirect: &str,
    identity_of: fn(&str) -> Option<String>,
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|_| "oauth client unavailable".to_string())?;
    let body = format!(
        "code={}&client_id={}&client_secret={}&redirect_uri={}&grant_type=authorization_code",
        urlencoding_min(code),
        urlencoding_min(client_id),
        urlencoding_min(secret),
        urlencoding_min(redirect)
    );
    let token_text = client
        .post(token_url)
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|_| "token exchange failed".to_string())?
        .error_for_status()
        .map_err(|_| "token exchange refused".to_string())?
        .text()
        .await
        .map_err(|_| "token response was empty".to_string())?;
    let token: serde_json::Value =
        serde_json::from_str(&token_text).map_err(|_| "token response was not json".to_string())?;
    let access = token
        .get("access_token")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "no access token".to_string())?;
    let profile = client
        .get(identity_url)
        .header(header::AUTHORIZATION, format!("Bearer {access}"))
        .header(header::USER_AGENT, "aicx")
        .header(header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|_| "identity request failed".to_string())?
        .error_for_status()
        .map_err(|_| "identity request refused".to_string())?
        .text()
        .await
        .map_err(|_| "identity response was empty".to_string())?;
    identity_of(&profile).ok_or_else(|| "provider returned no identity".to_string())
}

fn session_unavailable(_identity: &str) -> Response {
    // Provider identity alone does not authorize access to this machine's corpus.
    // Keep bearer authentication and its mutation/CSRF contract unchanged until
    // account authorization and trusted-proxy policy exist.
    html_status(
        StatusCode::NOT_IMPLEMENTED,
        "<p>Provider sign-in is not supported yet. No dashboard session was created. Use the existing dashboard bearer token.</p>",
    )
}

fn public_origin(headers: &HeaderMap) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1");
    let https = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("https"));
    let scheme = if https { "https" } else { "http" };
    format!("{scheme}://{host}")
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    getrandom::fill(&mut buf).expect("oauth state");
    hex::encode(buf)
}

fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let prefix = format!("{name}=");
    headers
        .get(header::COOKIE)
        .and_then(|value| value.to_str().ok())
        .and_then(|cookie| {
            cookie.split(';').find_map(|part| {
                let part = part.trim();
                part.strip_prefix(&prefix).map(str::to_string)
            })
        })
}

fn append_cookie(headers: &mut HeaderMap, cookie: &str) {
    if let Ok(value) = HeaderValue::from_str(cookie) {
        headers.append(header::SET_COOKIE, value);
    }
}

fn html_status(status: StatusCode, body: &str) -> Response {
    (status, Html(body.to_string())).into_response()
}

fn eq_secret(left: &str, right: &str) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.bytes().zip(right.bytes()) {
        diff |= a ^ b;
    }
    diff == 0
}

pub(super) fn urlencoding_min(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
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

const AUTH_HTML: &str = r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>aicx auth</title>
<style>
body{margin:0;background:#0e0e0e;color:#f5f1e7;font-family:Inter,system-ui,sans-serif}
main{max-width:22rem;margin:4rem auto;padding:1.5rem;text-align:center}
h1{font-family:"Instrument Serif","Iowan Old Style",Palatino,Georgia,serif;font-weight:400;font-size:2rem;margin:0 0 .5rem}
p{margin:.4rem 0 1rem;line-height:1.4}
.brand-pair{display:flex;align-items:center;justify-content:center;gap:.55rem;margin:0 0 1rem}
.brand-word{font-family:"Instrument Serif","Iowan Old Style",Palatino,Georgia,serif;font-weight:400;font-size:1.35rem;line-height:1;letter-spacing:.04em;color:#f5f1e7}
#aicx-mark{display:block;width:28px;height:28px;margin:0;color:#f5f1e7;background:transparent}
.pills{display:flex;flex-direction:column;align-items:center;gap:.45rem}
.pills>a,.pills>button.pill{display:inline-flex;align-items:center;justify-content:center;gap:.55rem;box-sizing:border-box;width:14.5rem;height:2.25rem;margin:0;padding:0 .75rem;border:1px solid rgba(255,255,255,.16);border-radius:999px;background:transparent;color:#f5f1e7;font-family:inherit;font-size:.84rem;font-weight:400;line-height:1;text-decoration:none;white-space:nowrap;cursor:pointer;appearance:none}
.pills>a svg,.pills>button.pill svg{width:14px;height:14px;flex:0 0 14px}
.pills>a:hover,.pills>button.pill:hover{border-color:#3d7a72}
.note{width:14.5rem;margin:.15rem 0 .35rem;color:rgba(245,241,231,.64);font-size:.75rem}
#passphrase-go{display:inline-flex;align-items:center;justify-content:center;box-sizing:border-box;width:100%;margin:0;padding:.45rem .7rem;border:1px solid rgba(255,255,255,.16);border-radius:999px;background:transparent;color:#f5f1e7;font:inherit;font-size:.84rem;cursor:pointer;appearance:none}
#passphrase-go:hover{border-color:#3d7a72}
#passphrase-modal{position:fixed;inset:0;background:rgba(0,0,0,.55);display:flex;align-items:center;justify-content:center}
#passphrase-modal[hidden]{display:none}
#passphrase-modal form{width:16rem;padding:1rem;background:#161616;border:1px solid rgba(255,255,255,.16);border-radius:12px;text-align:left}
#passphrase-modal label{display:block;margin:0 0 .4rem;font-size:.75rem;color:rgba(245,241,231,.64)}
#passphrase-modal input{width:100%;box-sizing:border-box;margin:0 0 .6rem;padding:.45rem .6rem;border:1px solid rgba(255,255,255,.16);border-radius:8px;background:#0e0e0e;color:#f5f1e7;font:inherit}
#passphrase-err{margin:0 0 .5rem;color:#e0a090;font-size:.75rem}
#passphrase-err[hidden]{display:none}
</style></head>
<body><main>
<div class="brand-pair"><!--mark--><span class="brand-word">AICX</span></div>
<h1>Sign in</h1>
<p>Search stays on this machine. Dashboard access requires the existing bearer token; provider sign-in is not supported yet.</p>
<div class="pills">
<a href="/auth/tailscale"><svg class="auth-mark" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M24 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0zm-9 9a3 3 0 1 1-6 0 3 3 0 0 1 6 0zm0-9a3 3 0 1 1-6 0 3 3 0 0 1 6 0zm6-6a3 3 0 1 1 0-6 3 3 0 0 1 0 6zm0-.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5zM3 24a3 3 0 1 1 0-6 3 3 0 0 1 0 6zm0-.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5zm18 .5a3 3 0 1 1 0-6 3 3 0 0 1 0 6zm0-.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5zM6 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0zm9-9a3 3 0 1 1-6 0 3 3 0 0 1 6 0zm-3 2.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5zM6 3a3 3 0 1 1-6 0 3 3 0 0 1 6 0zM3 5.5a2.5 2.5 0 1 0 0-5 2.5 2.5 0 0 0 0 5z"/></svg>Continue with Tailscale</a>
<p class="note">Tailscale Serve sends Tailscale-User-Login. No separate Tailscale app.</p>
<a href="/auth/google"><svg class="auth-mark" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M12.24 10.29V14.4h6.81c-.28 1.76-2.06 5.17-6.81 5.17-4.1 0-7.44-3.39-7.44-7.57S8.14 4.43 12.24 4.43c2.33 0 3.89.99 4.79 1.85l3.25-3.14C18.19 1.19 15.48 0 12.24 0 5.48 0 0 5.48 0 12.24S5.48 24.48 12.24 24.48c7.06 0 11.75-4.96 11.75-11.96 0-.8-.09-1.41-.19-2.23H12.24z"/></svg>Continue with Google</a>
<a href="/auth/github"><svg class="auth-mark" viewBox="0 0 24 24" aria-hidden="true"><path fill="currentColor" d="M12 .3C5.37.3 0 5.67 0 12.3c0 5.3 3.44 9.8 8.21 11.39.6.11.82-.26.82-.58 0-.28-.01-1.04-.02-2.04-3.34.72-4.04-1.61-4.04-1.61-.55-1.39-1.33-1.76-1.33-1.76-1.09-.74.08-.73.08-.73 1.2.08 1.84 1.24 1.84 1.24 1.07 1.83 2.81 1.3 3.5 1 .1-.78.42-1.3.76-1.6-2.67-.3-5.47-1.33-5.47-5.93 0-1.31.47-2.38 1.24-3.22-.13-.3-.54-1.52.1-3.18 0 0 1.01-.32 3.3 1.23a11.5 11.5 0 0 1 6 0c2.28-1.55 3.29-1.23 3.29-1.23.64 1.66.23 2.88.12 3.18.77.84 1.23 1.91 1.23 3.22 0 4.61-2.81 5.62-5.48 5.92.43.37.81 1.1.81 2.22 0 1.61-.01 2.9-.01 3.29 0 .32.22.69.83.57A12.3 12.3 0 0 0 24 12.3C24 5.67 18.63.3 12 .3z"/></svg>Continue with GitHub</a>
<!--passphrase-->
</div>
</main></body></html>"#;

const PASSPHRASE_HTML: &str = r#"<button type="button" class="pill" id="passphrase-open"><svg class="auth-mark" viewBox="0 0 360 360" aria-hidden="true"><g fill="currentColor"><circle cx="75" cy="50" r="16"/><circle cx="180" cy="50" r="16"/><circle cx="285" cy="50" r="16"/><circle cx="140" cy="120" r="16"/><circle cx="75" cy="190" r="16"/><circle cx="180" cy="190" r="16"/><circle cx="285" cy="190" r="16"/><circle cx="205" cy="310" r="16"/></g><line x1="210" y1="225" x2="210" y2="270" stroke="currentColor" stroke-width="10" stroke-linecap="round"/></svg>Enter passphrase</button>
<div id="passphrase-modal" hidden>
<form id="passphrase-form">
<label for="passphrase-token">Token</label>
<input id="passphrase-token" type="password" autocomplete="off" spellcheck="false">
<p id="passphrase-err" hidden></p>
<button type="submit" class="pill" id="passphrase-go">Go</button>
</form>
</div>
<script>
(function () {
  if (location.hostname !== "127.0.0.1") {
    var stray = document.getElementById("passphrase-open");
    if (stray) stray.remove();
    return;
  }
  var open = document.getElementById("passphrase-open");
  var modal = document.getElementById("passphrase-modal");
  var form = document.getElementById("passphrase-form");
  var input = document.getElementById("passphrase-token");
  var err = document.getElementById("passphrase-err");
  var go = document.getElementById("passphrase-go");
  open.addEventListener("click", function () {
    modal.hidden = false;
    input.focus();
  });
  modal.addEventListener("click", function (event) {
    if (event.target === modal) modal.hidden = true;
  });
  form.addEventListener("submit", function (event) {
    event.preventDefault();
    var token = (input.value || "").trim();
    if (!token) return;
    go.disabled = true;
    err.hidden = true;
    fetch("/api/status", { headers: { Authorization: "Bearer " + token } })
      .then(function (response) {
        if (!response.ok) {
          err.textContent = "Token refused.";
          err.hidden = false;
          return;
        }
        localStorage.setItem("aicx_dashboard_token", token);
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
            .route("/auth/tailscale", get(auth_tailscale))
            .route("/auth/google", get(auth_google_start))
            .route("/auth/github", get(auth_github_start))
            .route("/auth/google/callback", get(auth_google_callback))
            .route("/auth/github/callback", get(auth_github_callback))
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
    fn auth_routes_respond() {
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
            assert!(html.contains("aria-label=\"Loctree\""));
            assert!(html.contains("class=\"brand-word\">AICX</span>"));
            assert_eq!(html.matches("id=\"aicx-mark\"").count(), 1);
            assert!(html.contains("/auth/tailscale"));
            assert!(html.contains("/auth/google"));
            assert!(html.contains("/auth/github"));
            assert!(html.contains("Tailscale-User-Login"));
            assert!(html.contains("provider sign-in is not supported yet"));
            assert!(html.contains("Not yet supported: Tailscale"));
            assert!(html.contains("Not yet supported: Google"));
            assert!(html.contains("Not yet supported: GitHub"));
            assert!(!html.contains("Continue with "));
            assert_eq!(html.matches("auth-mark").count(), 3);
            assert!(html.contains("M24 12a3 3 0"));
            assert!(html.contains("background:transparent"));
            assert!(html.contains("text-align:center"));
            assert!(!html.contains("passphrase-open"));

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
            assert!(local_html.contains("id=\"passphrase-open\""));
            assert!(local_html.contains("id=\"passphrase-token\""));
            assert!(local_html.contains("id=\"passphrase-go\""));
            assert!(local_html.contains("aicx_dashboard_token"));
            assert_eq!(local_html.matches("auth-mark").count(), 4);
            assert_eq!(local_html.matches("id=\"aicx-mark\"").count(), 1);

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
            assert!(!remote_html.contains("passphrase-open"));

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
                !spoofed_html.contains("passphrase-open"),
                "0.0.0.0 must not render the passphrase form"
            );

            let missing = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/auth/tailscale")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
            assert!(session_cookie(&missing).is_none());

            let signed = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/auth/tailscale")
                        .header("Tailscale-User-Login", "ada@example.com")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(signed.status(), StatusCode::NOT_IMPLEMENTED);
            assert!(session_cookie(&signed).is_none());
            assert!(text_of(signed).await.contains("No dashboard session"));

            for path in ["/auth/google/callback", "/auth/github/callback"] {
                let refused = app
                    .clone()
                    .oneshot(
                        axum::http::Request::builder()
                            .uri(path)
                            .body(Body::empty())
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
                assert!(session_cookie(&refused).is_none());
            }
        });
    }

    #[test]
    fn failed_exchange_does_not_mint_a_session() {
        let response = session_or_refuse(Err("no identity".to_string()));
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        assert!(session_cookie(&response).is_none());
    }

    #[test]
    fn successful_exchange_does_not_mint_unsupported_session() {
        let response = session_or_refuse(Ok("github:operator".to_string()));
        assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
        assert!(session_cookie(&response).is_none());
        assert!(!response.headers().contains_key(header::LOCATION));
    }

    #[test]
    fn provider_identity_parsers() {
        assert_eq!(
            google_identity(r#"{"email":"ada@example.com"}"#).as_deref(),
            Some("google:ada@example.com")
        );
        assert_eq!(
            github_identity(r#"{"login":"ada"}"#).as_deref(),
            Some("github:ada")
        );
        assert!(google_identity("{}").is_none());
        assert!(tailscale_identity("").is_none());
        let url = oauth_authorize_url(
            "https://accounts.google.com/o/oauth2/v2/auth",
            "client",
            "https://host/auth/google/callback",
            "openid email",
            "state",
        );
        assert!(url.contains("client_id=client"));
        assert!(url.contains("scope=openid%20email"));
    }
}
