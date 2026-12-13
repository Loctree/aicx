//! MCP (Model Context Protocol) server for aicx.
//!
//! Exposes aicx functionality as MCP tools so agents can search canonical
//! chunks, rank artifacts, and retrieve steer metadata.
//!
//! Supports stdio and streamable HTTP transports.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use clap::ValueEnum;
use rmcp::schemars::{self, JsonSchema};
use rmcp::{
    ErrorData as McpError, handler::server::tool::ToolRouter, handler::server::wrapper::Parameters,
    model::*, tool, tool_router,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    error::Error,
    fmt,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use crate::api;
use crate::auth::{self, AuthConfig};
use crate::intents::{self, IntentKind, IntentsConfig};
use crate::legacy_archive;
use crate::mcp_call_log::{
    AuditError, AuditRecord, AuditTool, AuditTransport, CORRELATION_HEADER, CORRELATION_KEY,
    IncompleteReason, McpAuditLog, McpCorrelationId,
};
use crate::mcp_session;
use crate::oracle::OracleStatus;
use crate::rank;
use crate::timeline::{FrameKind, Kind};

use rmcp::transport::streamable_http_server::session::{
    RestoreOutcome, ServerSseMessage, SessionId, SessionManager,
    local::{LocalSessionManager, LocalSessionManagerError, SessionConfig, SessionTransport},
};

mod session_tool;

pub use session_tool::SessionParams;

// ============================================================================
// Tool parameter & result types
// ============================================================================

const MCP_SESSION_IDLE_TTL: Duration = Duration::from_secs(30 * 60);
const MCP_SESSION_MAX_SESSIONS: usize = 1000;
const MCP_SESSION_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MCP_IDLE_MEMORY_SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// Cadence used when an embedded catalog/index writer is explicitly requested.
///
/// This is not a default. `McpLifecycleConfig::default()` is reader-only and
/// leaves index maintenance to a separate process owner; the value below only
/// applies once a caller deliberately opts in.
pub const MCP_AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// The same cadence in whole seconds, for CLI surfaces that take a `u64`
/// seconds argument. Derived so no binary restates the number.
pub const MCP_AUTO_REFRESH_INTERVAL_SECONDS: u64 = MCP_AUTO_REFRESH_INTERVAL.as_secs();
pub const MCP_AUTO_REFRESH_HOURS: u64 = 48;

/// Default time without an MCP tool request before request-derived memory is
/// reclaimed. Search/index/corpus data is loaded inside each request rather
/// than cached by the server, so the reclaim pass clears the small retained
/// lifecycle state and asks the platform allocator to return its now-empty
/// arenas. The next request follows the normal lazy-load path.
pub const MCP_IDLE_MEMORY_DROP_AFTER: Duration = Duration::from_secs(15 * 60);

/// D-6: once the embedder fails to load (model not hydrated, cloud creds
/// missing, ...) the MCP server short-circuits subsequent semantic search
/// requests for this long so a flapping endpoint cannot retry-storm the
/// embedder. 5 minutes balances "recover quickly when the operator fixes
/// the config" against "stop hammering the same broken path".
const MCP_EMBEDDER_NEGATIVE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpLifecycleConfig {
    pub idle_memory_drop_after: Duration,
    /// `Some(interval)` makes this server own periodic catalog/index refresh.
    /// `None` — the default — keeps it a reader.
    pub auto_refresh_interval: Option<Duration>,
    pub auto_refresh_hours: u64,
    pub disabled_tools: Vec<String>,
}

impl Default for McpLifecycleConfig {
    /// Reader-only by default: a normal long-lived MCP server never owns
    /// periodic index maintenance. Embedded refresh stays available, but only
    /// when a caller sets `auto_refresh_interval` to `Some(interval)` on purpose.
    fn default() -> Self {
        Self {
            idle_memory_drop_after: MCP_IDLE_MEMORY_DROP_AFTER,
            auto_refresh_interval: None,
            auto_refresh_hours: MCP_AUTO_REFRESH_HOURS,
            disabled_tools: Vec::new(),
        }
    }
}

/// Shared transport policy for the experimental embedded-writer opt-in.
///
/// Both `aicx serve` and the standalone `aicx-mcp` binary refuse
/// `--experimental-auto-refresh` unless the server is the long-lived HTTP one:
/// an ephemeral stdio server must never take periodic catalog/index ownership.
pub fn validate_experimental_auto_refresh(
    transport_is_http: bool,
    experimental_auto_refresh: bool,
) -> Result<(), &'static str> {
    if experimental_auto_refresh && !transport_is_http {
        return Err("--experimental-auto-refresh requires --transport http");
    }
    Ok(())
}

fn refresh_catalog_and_index(hours: u64) -> anyhow::Result<()> {
    let aicx_home = crate::aicx_home::resolve()?;
    let user_home = crate::source_path::discovery_home()
        .ok_or_else(|| anyhow::anyhow!("cannot resolve user home for MCP auto-refresh"))?;
    let cutoff = chrono::Utc::now() - chrono::Duration::hours(hours.min(720) as i64);
    let cutoff_ns = cutoff
        .timestamp_nanos_opt()
        .map(|value| value.max(0) as u128)
        .unwrap_or(0);
    let refresh = crate::catalog::refresh_hot(&aicx_home, &user_home, cutoff_ns)?;
    // A policy edit moves the source fingerprint even without catalog changes.
    // The builder checks that fingerprint before loading an embedder.
    let _lock = match crate::locks::acquire_exclusive_with_timeout(
        crate::locks::index_lock_path()?,
        Duration::from_millis(500),
    ) {
        Ok(handle) => handle,
        Err(err) if err.to_string().contains("timed out") => {
            tracing::debug!(target: "mcp.refresh", "MCP auto-refresh skipped: indexing already in progress");
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    let report = crate::source_index::build_with_mode(
        &aicx_home,
        &[],
        false,
        false,
        crate::source_index::SourceIndexMode::Maintain,
        std::sync::Arc::new(crate::progress::NoopReporter),
    )?;
    tracing::info!(
        target: "mcp.refresh",
        changed_sessions = refresh.changed_sessions,
        admitted_sessions = refresh.admitted_sessions,
        reattributed_sessions = refresh.reattributed_sessions,
        lexical_docs = report.lexical_docs,
        unchanged = report.unchanged,
        wall_ms = report.wall_ms,
        dense_docs = report.dense_docs,
        "MCP auto-refresh completed"
    );
    Ok(())
}

fn spawn_mcp_auto_refresh(interval: Duration, hours: u64) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            match tokio::task::spawn_blocking(move || refresh_catalog_and_index(hours)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    tracing::warn!(target: "mcp.refresh", %error, "MCP auto-refresh failed")
                }
                Err(error) => {
                    tracing::warn!(target: "mcp.refresh", %error, "MCP auto-refresh worker failed")
                }
            }
        }
    });
}

#[derive(Debug)]
struct McpIdleMemoryState {
    last_request_at: Option<Instant>,
    active_requests: usize,
    reclaimed_since_last_request: bool,
    reclaim_count: u64,
}

#[derive(Debug)]
struct McpIdleMemoryManager {
    idle_after: Duration,
    state: Mutex<McpIdleMemoryState>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct McpIdleMemoryDrop {
    idle_for: Duration,
    allocator_bytes_released: usize,
}

struct McpRequestActivity {
    manager: Arc<McpIdleMemoryManager>,
}

impl Drop for McpRequestActivity {
    fn drop(&mut self) {
        self.manager.finish_request_at(Instant::now());
    }
}

impl McpIdleMemoryManager {
    fn new(idle_after: Duration) -> Self {
        Self {
            idle_after,
            state: Mutex::new(McpIdleMemoryState {
                last_request_at: None,
                active_requests: 0,
                reclaimed_since_last_request: false,
                reclaim_count: 0,
            }),
        }
    }

    fn state_guard(&self) -> std::sync::MutexGuard<'_, McpIdleMemoryState> {
        self.state.lock().expect(
            "MCP idle-memory mutex poisoned; lifecycle state is only mutated by AicxMcpServer",
        )
    }

    fn begin_request(self: &Arc<Self>) -> McpRequestActivity {
        self.begin_request_at(Instant::now());
        McpRequestActivity {
            manager: self.clone(),
        }
    }

    fn begin_request_at(&self, now: Instant) {
        let mut state = self.state_guard();
        state.last_request_at = Some(now);
        state.active_requests += 1;
        state.reclaimed_since_last_request = false;
    }

    fn finish_request_at(&self, now: Instant) {
        let mut state = self.state_guard();
        state.active_requests = state.active_requests.saturating_sub(1);
        state.last_request_at = Some(now);
    }

    fn reclaim_if_idle(&self) -> Option<McpIdleMemoryDrop> {
        self.reclaim_if_idle_at(Instant::now())
    }

    fn reclaim_if_idle_at(&self, now: Instant) -> Option<McpIdleMemoryDrop> {
        let idle_for = {
            let mut state = self.state_guard();
            let last_request_at = state.last_request_at?;
            let idle_for = now
                .checked_duration_since(last_request_at)
                .unwrap_or_default();
            if state.active_requests != 0
                || idle_for < self.idle_after
                || state.reclaimed_since_last_request
            {
                return None;
            }

            // Request-owned corpus, index and embedding data has already
            // dropped by this point. Mark this idle period before asking the
            // allocator to return the empty arenas left by that working set.
            state.reclaimed_since_last_request = true;
            state.reclaim_count += 1;
            idle_for
        };

        Some(McpIdleMemoryDrop {
            idle_for,
            allocator_bytes_released: release_idle_process_memory(),
        })
    }
}

#[cfg(target_os = "macos")]
fn release_idle_process_memory() -> usize {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }

    // SAFETY: macOS documents a null zone as "all malloc zones" and a zero
    // goal as maximal pressure relief. This only releases allocator-owned free
    // pages; live Rust allocations remain untouched.
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) }
}

#[cfg(not(target_os = "macos"))]
fn release_idle_process_memory() -> usize {
    0
}

fn spawn_mcp_idle_memory_cleanup(manager: Arc<McpIdleMemoryManager>, interval: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Some(drop) = manager.reclaim_if_idle() {
                tracing::info!(
                    target: "mcp.lifecycle",
                    idle_for_seconds = drop.idle_for.as_secs(),
                    allocator_bytes_released = drop.allocator_bytes_released,
                    "MCP idle memory reclaimed; the next request will lazy-load its working set"
                );
            }
        }
    });
}

#[derive(Debug)]
struct AicxSessionManager {
    inner: LocalSessionManager,
    idle_ttl: Duration,
    max_sessions: usize,
    last_seen: tokio::sync::RwLock<HashMap<SessionId, Instant>>,
}

#[derive(Debug)]
enum AicxSessionManagerError {
    Inner(LocalSessionManagerError),
    SessionLimitExceeded(usize),
}

impl fmt::Display for AicxSessionManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inner(err) => write!(f, "{err}"),
            Self::SessionLimitExceeded(max) => {
                write!(f, "MCP session limit exceeded ({max} active sessions)")
            }
        }
    }
}

impl Error for AicxSessionManagerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Inner(err) => Some(err),
            Self::SessionLimitExceeded(_) => None,
        }
    }
}

impl From<LocalSessionManagerError> for AicxSessionManagerError {
    fn from(err: LocalSessionManagerError) -> Self {
        Self::Inner(err)
    }
}

impl AicxSessionManager {
    fn new(idle_ttl: Duration, max_sessions: usize) -> Self {
        let mut session_config = SessionConfig::default();
        session_config.keep_alive = Some(idle_ttl);
        let mut inner = LocalSessionManager::default();
        inner.session_config = session_config;
        Self {
            // rmcp exposes idle timeout through SessionConfig::keep_alive, but
            // does not expose a max-session knob; this wrapper adds that cap.
            inner,
            idle_ttl,
            max_sessions,
            last_seen: tokio::sync::RwLock::new(HashMap::new()),
        }
    }

    async fn session_count(&self) -> usize {
        self.inner.sessions.read().await.len()
    }

    async fn touch_session(&self, id: &SessionId) {
        self.last_seen
            .write()
            .await
            .insert(id.clone(), Instant::now());
    }

    async fn sweep_idle_sessions(&self) -> Result<usize, AicxSessionManagerError> {
        self.sweep_idle_sessions_at(Instant::now()).await
    }

    async fn sweep_idle_sessions_at(&self, now: Instant) -> Result<usize, AicxSessionManagerError> {
        let expired = {
            let last_seen = self.last_seen.read().await;
            last_seen
                .iter()
                .filter_map(|(id, last)| {
                    let idle_for = now.checked_duration_since(*last).unwrap_or_default();
                    (idle_for >= self.idle_ttl).then(|| id.clone())
                })
                .collect::<Vec<_>>()
        };

        let mut closed = 0usize;
        for id in expired {
            let still_expired = {
                let last_seen = self.last_seen.read().await;
                last_seen.get(&id).is_some_and(|last| {
                    now.checked_duration_since(*last).unwrap_or_default() >= self.idle_ttl
                })
            };
            if still_expired {
                self.close_session(&id).await?;
                closed += 1;
            }
        }
        Ok(closed)
    }

    async fn ensure_session_capacity(&self) -> Result<(), AicxSessionManagerError> {
        self.sweep_idle_sessions().await?;
        let active = self.session_count().await;
        if active >= self.max_sessions {
            return Err(AicxSessionManagerError::SessionLimitExceeded(
                self.max_sessions,
            ));
        }
        Ok(())
    }
}

impl SessionManager for AicxSessionManager {
    type Error = AicxSessionManagerError;
    type Transport = SessionTransport;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        self.ensure_session_capacity().await?;
        let (id, transport) = self.inner.create_session().await?;
        self.touch_session(&id).await;
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        let response = self.inner.initialize_session(id, message).await?;
        self.touch_session(id).await;
        Ok(response)
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        self.last_seen.write().await.remove(id);
        self.inner.close_session(id).await?;
        Ok(())
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        let exists = self.inner.has_session(id).await?;
        if exists {
            self.touch_session(id).await;
        } else {
            self.last_seen.write().await.remove(id);
        }
        Ok(exists)
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl futures::Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let stream = self.inner.create_stream(id, message).await?;
        self.touch_session(id).await;
        Ok(stream)
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.inner.accept_message(id, message).await?;
        self.touch_session(id).await;
        Ok(())
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl futures::Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let stream = self.inner.create_standalone_stream(id).await?;
        self.touch_session(id).await;
        Ok(stream)
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl futures::Stream<Item = ServerSseMessage> + Send + 'static, Self::Error> {
        let stream = self.inner.resume(id, last_event_id).await?;
        self.touch_session(id).await;
        Ok(stream)
    }

    async fn restore_session(
        &self,
        id: SessionId,
    ) -> Result<RestoreOutcome<Self::Transport>, Self::Error> {
        self.ensure_session_capacity().await?;
        let outcome = self.inner.restore_session(id.clone()).await?;
        match &outcome {
            RestoreOutcome::Restored(_) | RestoreOutcome::AlreadyPresent => {
                self.touch_session(&id).await;
            }
            RestoreOutcome::NotSupported => {
                self.last_seen.write().await.remove(&id);
            }
            _ => {}
        }
        Ok(outcome)
    }
}

fn configured_mcp_session_manager() -> Arc<AicxSessionManager> {
    Arc::new(AicxSessionManager::new(
        MCP_SESSION_IDLE_TTL,
        MCP_SESSION_MAX_SESSIONS,
    ))
}

fn spawn_mcp_session_cleanup(manager: Arc<AicxSessionManager>, interval: Duration) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Err(err) = manager.sweep_idle_sessions().await {
                tracing::warn!("MCP session cleanup failed: {err}");
            }
        }
    });
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ValueEnum)]
pub enum McpTransport {
    Stdio,
    #[value(alias = "sse")]
    Http,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpHttpConfig {
    pub host: IpAddr,
    pub port: u16,
    pub allowed_hosts: Vec<String>,
    pub allow_any_host: bool,
}

impl McpHttpConfig {
    pub fn new(host: IpAddr, port: u16) -> Self {
        Self {
            host,
            port,
            allowed_hosts: Vec::new(),
            allow_any_host: false,
        }
    }

    pub fn localhost(port: u16) -> Self {
        Self::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    /// True when the operator bound all interfaces without naming any allowed
    /// Host header. Clients then arrive with real interface addresses
    /// (Tailscale/LAN IPs) that no static list can predict, so Host
    /// validation is disabled and `/mcp` stays Bearer-auth gated instead
    /// (`validate_http_auth_policy` refuses no-auth non-loopback binds).
    pub fn open_all_interfaces_bind(&self) -> bool {
        self.host.is_unspecified() && self.allowed_hosts.is_empty() && !self.allow_any_host
    }

    pub fn allowed_hosts_for_rmcp(&self) -> Vec<String> {
        let mut allowed = Vec::new();
        push_allowed_host(&mut allowed, "localhost");
        push_allowed_host(&mut allowed, "127.0.0.1");
        push_allowed_host(&mut allowed, "::1");
        push_allowed_host(&mut allowed, self.host.to_string());
        for host in &self.allowed_hosts {
            push_allowed_host(&mut allowed, host.trim());
        }
        allowed
    }
}

fn push_allowed_host(allowed: &mut Vec<String>, host: impl AsRef<str>) {
    let host = host.as_ref();
    if host.is_empty() {
        return;
    }
    if !allowed.iter().any(|existing| existing == host) {
        allowed.push(host.to_string());
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchParams {
    /// Search query text
    pub query: String,
    /// Max results to return (default: 10 — matches CLI `aicx search`).
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    /// Optional exact project filter. A bare repo name must be unique; prefer
    /// `projects` for explicit cross-project search.
    pub project: Option<String>,
    /// Optional project filters for cross-project search.
    pub projects: Option<Vec<String>>,
    /// Project identity matching: `exact` (default) or explicit `fuzzy` family search.
    pub project_match: Option<String>,
    /// Minimum score threshold (0-100)
    pub score: Option<u8>,
    /// Hours to look back (0 = all time)
    pub hours: Option<u64>,
    /// Optional agent filter
    pub agent: Option<String>,
    /// Optional date filter (single day or range)
    pub date: Option<String>,
    /// Optional lower date bound or single-day shorthand
    pub since: Option<String>,
    /// Optional upper date bound
    pub until: Option<String>,
    /// Optional sort order: newest, oldest, score
    pub sort: Option<String>,
    /// Frame filters are currently refused: the search index stores conversation-level documents.
    pub frame_kind: Option<FrameKind>,
    /// Optional canonical corpus kind filter: conversations, plans, reports, other
    pub kind: Option<String>,
    /// Return an evidence packet re-ranked by answer/support signals.
    #[serde(default)]
    pub evidence: bool,
    /// Return only metadata without full snippet content
    #[serde(default = "default_true")]
    pub slim: bool,
    /// Return snippet + full evidence
    #[serde(default)]
    pub verbose: bool,
    /// Return a structured error instead of filesystem-fuzzy fallback when
    /// semantic preconditions are missing.
    #[serde(default)]
    pub strict_semantic: bool,
    /// Omit to select fusion when CURRENT contains vectors. Set false for lexical search.
    #[serde(default)]
    #[schemars(with = "bool")]
    pub deep: Option<bool>,
    /// Use the configured cross-encoder on the filtered candidate pool.
    #[serde(default)]
    #[schemars(with = "bool")]
    pub rerank: Option<bool>,
    /// Assess evidence sufficiency and optionally refine the query once.
    #[serde(default)]
    #[schemars(with = "bool")]
    pub decide: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadParams {
    /// Absolute path, store-relative path, file name, or compact chunk reference
    pub reference: String,
    /// Truncate chunk content to this many UTF-8 characters
    pub max_chars: Option<usize>,
}

/// CLI `aicx search` defaults to 10 when `--limit` is omitted. MCP must match
/// so agents that omit `limit` do not get a different ranking window than
/// humans typing the same query in the terminal.
fn default_search_limit() -> usize {
    10
}

/// MCP-only quality rank surface (no CLI `rank` command). Keep a wider default
/// so operators scanning recent density still see a useful board without
/// forcing an explicit limit on every call.
fn default_rank_limit() -> usize {
    20
}

fn default_true() -> bool {
    true
}

fn search_project_scopes(
    aicx_home: &std::path::Path,
    projects: &[String],
    match_mode: legacy_archive::ProjectMatchMode,
    privacy: &crate::search_engine::IndexPrivacy,
) -> Result<Vec<Option<String>>, McpError> {
    if projects.is_empty() {
        return Ok(vec![None]);
    }
    let resolution = resolve_visible_mcp_projects(aicx_home, projects, match_mode, true, privacy)?;
    Ok(resolution.selected.into_iter().map(Some).collect())
}

fn parse_project_match(value: Option<&str>) -> Result<legacy_archive::ProjectMatchMode, McpError> {
    match value
        .unwrap_or("exact")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "exact" => Ok(legacy_archive::ProjectMatchMode::Exact),
        "fuzzy" => Ok(legacy_archive::ProjectMatchMode::Fuzzy),
        other => Err(McpError::invalid_params(
            format!("unknown project_match {other:?}; expected exact or fuzzy"),
            Some(serde_json::json!({
                "ok": false,
                "error": "invalid_project_match",
                "project_match": other,
                "expected": ["exact", "fuzzy"],
            })),
        )),
    }
}

fn project_resolution_mcp_error(error: legacy_archive::ProjectResolutionError) -> McpError {
    let payload = serde_json::json!({
        "ok": false,
        "error": error.kind(),
        "filter": error.filter(),
        "candidates": error.candidates(),
    });
    McpError::invalid_params(format!("Project filter: {error}"), Some(payload))
}

fn load_index_privacy(
    home: &std::path::Path,
) -> Result<crate::search_engine::IndexPrivacy, McpError> {
    crate::search_engine::IndexPrivacy::load(home)
        .map_err(|_| McpError::internal_error("unable to load live AICX privacy policy", None))
}

fn resolve_visible_mcp_projects(
    home: &std::path::Path,
    projects: &[String],
    match_mode: legacy_archive::ProjectMatchMode,
    include_index: bool,
    privacy: &crate::search_engine::IndexPrivacy,
) -> Result<legacy_archive::ProjectIdentityResolution, McpError> {
    let mut corpus = std::collections::BTreeSet::new();
    if home.is_dir() {
        corpus.extend(
            legacy_archive::scan_context_files_at(home)
                .map_err(|_| McpError::internal_error("unable to read visible AICX store", None))?
                .into_iter()
                .map(|file| file.project),
        );
    }
    if include_index {
        corpus.extend(
            privacy
                .visible_catalog()
                .filter_map(|entry| entry.project.clone()),
        );
    }
    let corpus: Vec<_> = corpus.into_iter().collect();
    legacy_archive::require_project_resolution(projects, &corpus, match_mode)
        .map_err(project_resolution_mcp_error)
}

fn flag_live_privacy(payload: String, changed: bool) -> Result<String, McpError> {
    if !changed {
        return Ok(payload);
    }
    let mut value: serde_json::Value = serde_json::from_str(&payload)
        .map_err(|_| McpError::internal_error("serialize AICX privacy status", None))?;
    value[crate::search_engine::LIVE_PRIVACY_REASON] = serde_json::Value::Bool(true);
    Ok(value.to_string())
}

#[cfg(test)]
fn resolve_mcp_projects(
    aicx_home: &std::path::Path,
    projects: &[String],
    match_mode: legacy_archive::ProjectMatchMode,
    include_index: bool,
) -> Result<legacy_archive::ProjectIdentityResolution, McpError> {
    let corpus = if include_index {
        legacy_archive::project_identities_for_search_at(aicx_home)
    } else {
        legacy_archive::project_identities_in_store_at(aicx_home)
    }
    .map_err(|error| McpError::internal_error(format!("Project catalog error: {error}"), None))?;
    legacy_archive::require_project_resolution(projects, &corpus, match_mode)
        .map_err(project_resolution_mcp_error)
}

fn dedup_metadata_by_path(items: &mut Vec<serde_json::Value>) {
    let mut seen = std::collections::BTreeSet::new();
    items.retain(|item| {
        let key = item
            .get("path")
            .or_else(|| item.get("source_chunk"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| item.to_string());
        seen.insert(key)
    });
}

const MAX_SCORE_FILTER: u8 = 100;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RankParams {
    /// Project name (required)
    pub project: String,
    /// Project identity matching: `exact` (default) or explicit `fuzzy` family search.
    pub project_match: Option<String>,
    /// Hours to look back (default: 72, 0 = all time)
    #[serde(default = "default_rank_hours")]
    pub hours: u64,
    /// Only show chunks scoring >= 5
    #[serde(default)]
    pub strict: bool,
    /// Optional agent filter
    pub agent: Option<String>,
    /// Optional lower date bound or single-day shorthand
    pub since: Option<String>,
    /// Optional upper date bound
    pub until: Option<String>,
    /// Optional sort order: newest, oldest, score
    pub sort: Option<String>,
    /// Show only top N bundles
    pub top: Option<usize>,
    /// Max results to return (default: 20)
    #[serde(default = "default_rank_limit")]
    pub limit: usize,
    /// Return only metadata without full snippet content
    #[serde(default = "default_true")]
    pub slim: bool,
    /// Return snippet + full evidence
    #[serde(default)]
    pub verbose: bool,
}

fn default_rank_hours() -> u64 {
    72
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SteerParams {
    /// Filter by run_id (exact match against sidecar metadata)
    pub run_id: Option<String>,
    /// Filter by prompt_id (exact match against sidecar metadata)
    pub prompt_id: Option<String>,
    /// Filter by agent name: claude, codex, cursor, gemini, junie, kimi, grok, copilot, omp, agy (case-insensitive)
    pub agent: Option<String>,
    /// Filter by kind: conversations, plans, reports, other
    pub kind: Option<String>,
    /// Filter by frame/channel: user_msg, agent_reply, internal_thought, tool_call
    pub frame_kind: Option<FrameKind>,
    /// Filter by project using strict canonical `<organization>/<repository>`
    /// matching (case-insensitive). Bare names match either an organization
    /// or a repository token; `owner/` matches every repo under that owner;
    /// `/repo` matches that repo across all owners. Substring matching is
    /// intentionally not supported — `vista` does NOT match `vista-portal`.
    pub project: Option<String>,
    /// Optional project filters for cross-project steering. Each entry uses
    /// the same strict canonical semantics as `project`.
    pub projects: Option<Vec<String>>,
    /// Project identity matching: `exact` (default) or explicit `fuzzy` family search.
    pub project_match: Option<String>,
    /// Filter by date (YYYY-MM-DD, or range like 2026-03-20..2026-03-28)
    pub date: Option<String>,
    /// Max results (default: 10 — matches CLI `aicx steer`)
    #[serde(default = "default_steer_limit")]
    pub limit: usize,
    /// Minimum score threshold (0-100)
    pub score: Option<u8>,
    /// Sort order (newest, oldest, score)
    pub sort: Option<String>,
    /// Date boundary
    pub since: Option<String>,
    /// Date boundary
    pub until: Option<String>,
    /// Return only metadata without full snippet content
    #[serde(default = "default_true")]
    pub slim: bool,
    /// Return snippet + full evidence
    #[serde(default)]
    pub verbose: bool,
}

fn default_steer_limit() -> usize {
    10
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IntentsParams {
    /// Optional strict project filter. Bare names match an exact organization
    /// or repository token; `owner/` and `/repo` are explicit wildcards.
    /// Empty/None scans all projects.
    #[serde(default)]
    pub project: Option<String>,
    /// Optional project filters for cross-project intent extraction.
    pub projects: Option<Vec<String>>,
    /// Project identity matching: `exact` (default) or explicit `fuzzy` family search.
    pub project_match: Option<String>,
    /// Hours to look back (default: 720 = 30 days, 0 = all time). Matches CLI default.
    #[serde(default = "default_intents_hours")]
    pub hours: u64,
    /// Strict mode: only emit high-confidence intents (default: false)
    #[serde(default)]
    pub strict: bool,
    /// Optional kind filter: decision, intent, outcome, task
    pub kind: Option<String>,
    /// Optional frame/channel filter: user_msg, agent_reply, internal_thought, tool_call
    pub frame_kind: Option<FrameKind>,
    /// Filter to intent entries lacking a matching outcome in the same session
    #[serde(default)]
    pub unresolved: bool,
    /// Mode for filtering unresolved entries: session (default) or intent
    #[serde(default)]
    pub unresolved_mode: Option<intents::UnresolvedMode>,
    /// Minimum confidence threshold (1..5)
    pub min_confidence: Option<u8>,
    /// Collapse multiple intents from the same session into one entry with count
    #[serde(default)]
    pub collapse_session: bool,
    /// Optional agent filter (claude, codex, cursor, gemini, junie, kimi, grok, copilot)
    pub agent: Option<String>,
    /// Optional lower date bound (YYYY-MM-DD or single-day shorthand like 2026-04-23..)
    pub since: Option<String>,
    /// Optional upper date bound (YYYY-MM-DD)
    pub until: Option<String>,
    /// Parse every selected catalog source instead of deferring legacy scope
    /// holes. Expensive; parser safety bounds still apply.
    #[serde(default)]
    pub full_rescan: bool,
    /// Return the whole osnowa. Default false keeps the shared 3000-character preview.
    #[serde(default)]
    pub full: bool,
    /// Sort order: newest (default), oldest
    pub sort: Option<String>,
    /// Max records to return (default: 20, capped at 500)
    #[serde(default = "default_intents_limit")]
    pub limit: usize,
    /// Output format: json, markdown (default). Matches CLI `emit` naming.
    #[serde(default = "default_intents_emit")]
    pub emit: String,
    /// Return only metadata without full snippet content
    #[serde(default = "default_true")]
    pub slim: bool,
    /// Return snippet + full evidence
    #[serde(default)]
    pub verbose: bool,
}

fn default_intents_hours() -> u64 {
    720
}

fn default_intents_limit() -> usize {
    20
}

fn default_intents_emit() -> String {
    "markdown".to_string()
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct IndexStatusParams {
    /// Optional project bucket filter. Omit (or pass null) to query the
    /// cross-project `_all` bucket. Matches the same canonical lowercase
    /// slug rules the index writer uses on disk.
    #[serde(default)]
    pub project: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SessionsParams {
    /// Exact project filter (`owner/repo`, `owner/`, `/repo`, or a unique bare name).
    /// Empty result for a resolved project means that project has no sessions,
    /// not that discovery failed. Ambiguous or unknown bare names fail closed.
    pub project: Option<String>,
    /// Optional additional exact project filters.
    pub projects: Option<Vec<String>>,
    /// Project identity matching: `exact` (default) or explicit `fuzzy`.
    pub project_match: Option<String>,
    /// Filter by agent: claude, codex, cursor, gemini, junie, kimi, grok, copilot, omp, agy.
    pub agent: Option<String>,
    /// Hours to look back (default 720 = 30 days, 0 = all time).
    #[serde(default = "mcp_session::default_list_hours")]
    pub hours: u64,
    /// Optional lower date bound (YYYY-MM-DD).
    pub since: Option<String>,
    /// Max sessions to return (default 20, 0 = all).
    #[serde(default = "mcp_session::default_list_limit")]
    pub limit: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ContinuityParams {
    /// Inclusive RFC3339 window end; defaults to current UTC time.
    pub until: Option<String>,
    /// Exact project filter. Required — MCP cannot infer the operator checkout.
    pub project: Option<String>,
    /// Optional additional exact project filters.
    pub projects: Option<Vec<String>>,
    /// Project identity matching: `exact` (default) or explicit `fuzzy`.
    pub project_match: Option<String>,
    /// Window in hours (default 24, matching `aicx continuity show`).
    #[serde(default = "mcp_session::default_continuity_hours")]
    pub hours: u64,
    /// Bound the markdown to the prompt-inject budget.
    #[serde(default)]
    pub for_inject: bool,
    /// Distill mixed-workstream sessions instead of withholding them (and
    /// refusing a window of only such work), same as `--distill-mixed`.
    #[serde(default)]
    pub distill_mixed: bool,
    /// Include cross-project Codescribe bus speech addressed to this name
    /// (case/diacritic-insensitive). Dictation has no addressee and is excluded.
    #[serde(rename = "as")]
    pub addressee: Option<String>,
}

#[derive(Debug, Serialize)]
struct RankResponse {
    project: String,
    hours: u64,
    strict: bool,
    results: usize,
    items: Vec<RankItem>,
}

#[derive(Debug, Serialize)]
struct RankItem {
    file: String,
    project: String,
    date: String,
    timestamp: Option<String>,
    kind: String,
    agent: String,
    score: u8,
    label: String,
    signal: usize,
    noise: usize,
    total: usize,
    density: String,
}

#[derive(Debug, Serialize)]
struct SteerResponse {
    oracle_status: OracleStatus,
    results: usize,
    items: Vec<serde_json::Value>,
}

#[cfg(test)]
fn background_refresh_args(hours: u64, project: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "all".to_string(),
        "-H".to_string(),
        hours.to_string(),
        "--emit".to_string(),
        "none".to_string(),
    ];

    if let Some(project) = project {
        args.push("-p".to_string());
        args.push(project.to_string());
    }

    args
}

// ============================================================================
// MCP Server
// ============================================================================

fn validate_string_len(val: Option<&str>, max: usize, field: &str) -> Result<(), McpError> {
    if let Some(v) = val
        && v.len() > max
    {
        return Err(McpError::invalid_params(
            format!("Field '{}' exceeds max length {} bytes", field, max),
            None,
        ));
    }
    Ok(())
}

#[derive(Debug)]
struct McpSemanticFilterBuild {
    post_filters: crate::search_engine::SemanticSearchFilters,
}

fn build_mcp_semantic_filters(
    params: &SearchParams,
    score: Option<u8>,
    now: chrono::DateTime<chrono::Utc>,
) -> McpSemanticFilterBuild {
    // Date filter (explicit `date` or shorthand `since`) wins over
    // `--hours`, preserving the legacy precedence.
    let date_effective = params.date.clone().or(params.since.clone());
    let (date_lo, date_hi) = if let Some(ref date_filter) = date_effective {
        parse_date_filter_mcp(date_filter)
    } else {
        (None, params.until.clone())
    };
    let hours = params.hours.unwrap_or(0);
    let hours_cutoff = if hours > 0 && date_lo.is_none() && date_hi.is_none() {
        let cutoff = now - chrono::Duration::hours(hours as i64);
        Some(cutoff.format("%Y-%m-%d").to_string())
    } else {
        None
    };

    McpSemanticFilterBuild {
        post_filters: crate::search_engine::SemanticSearchFilters {
            agent: params.agent.clone(),
            score_min: score,
            date_lo,
            date_hi,
            hours_cutoff,
            legacy_dense: false,
            deep: params.deep.unwrap_or_else(|| {
                crate::aicx_home::resolve()
                    .ok()
                    .and_then(|home| crate::vector_index::hybrid_root_dir_at(&home, None).ok())
                    .and_then(|root| {
                        aicx_retrieve::Manifest::read_from_path(
                            &crate::vector_index::resolve_hybrid_generation_dir(&root)
                                .join("manifest.json"),
                        )
                        .ok()
                    })
                    .is_some_and(|manifest| {
                        manifest.dense_kind == aicx_retrieve::MMAP_DENSE_KIND
                            && manifest.dense_count > 0
                    })
            }),
        },
    }
}

fn inject_mcp_filter_pushdown_payload(
    rendered: &str,
    diagnostic: Option<&crate::search_engine::FilterPushdownDiagnostic>,
) -> Result<String, McpError> {
    crate::search_engine::inject_filter_pushdown_diagnostic(rendered, diagnostic)
        .map_err(|e| McpError::internal_error(format!("Inject filter_pushdown JSON: {e}"), None))
}

#[derive(Debug, Clone)]
struct McpSemanticFallbackNotice {
    kind: String,
    reason: String,
    recommendation: String,
}

impl McpSemanticFallbackNotice {
    fn from_error(err: &crate::search_engine::SemanticError) -> Self {
        Self {
            kind: err.kind().to_string(),
            reason: err.reason().to_string(),
            recommendation: err.recommendation().to_string(),
        }
    }
}

fn mcp_semantic_unavailable_error(fallback: &McpSemanticFallbackNotice) -> McpError {
    let payload = serde_json::json!({
        "ok": false,
        "error": "semantic_search_unavailable",
        "kind": fallback.kind,
        "reason": fallback.reason,
        "recommendation": fallback.recommendation,
    });
    McpError::invalid_params(
        format!(
            "semantic search unavailable [{}]: {} — recommendation: {}",
            fallback.kind, fallback.reason, fallback.recommendation
        ),
        Some(payload),
    )
}

fn inject_mcp_semantic_fallback_payload(
    rendered: &str,
    fallback: &McpSemanticFallbackNotice,
) -> Result<String, McpError> {
    let mut value: serde_json::Value = serde_json::from_str(rendered).map_err(|e| {
        McpError::internal_error(format!("Inject semantic_fallback JSON: {e}"), None)
    })?;
    let obj = value.as_object_mut().ok_or_else(|| {
        McpError::internal_error(
            "Inject semantic_fallback JSON: rendered search payload is not an object",
            None,
        )
    })?;
    obj.insert(
        "semantic_fallback".to_string(),
        serde_json::json!({
            "used": true,
            "backend": "filesystem_fuzzy",
            "kind": fallback.kind,
            "reason": fallback.reason,
            "recommendation": fallback.recommendation,
        }),
    );
    serde_json::to_string(&value).map_err(|e| {
        McpError::internal_error(format!("Serialize semantic_fallback JSON: {e}"), None)
    })
}

/// Shared inputs for the MCP filesystem-fuzzy fallback. Groups the search
/// parameters so the renderer keeps a 2-argument shape (request + fallback
/// notice) and both fallback call sites build one value instead of threading
/// eight positional args.
struct McpFuzzyFallbackRequest<'a> {
    aicx_home: &'a std::path::Path,
    query: &'a str,
    limit: usize,
    project_scopes: &'a [Option<&'a str>],
    frame_kind: Option<FrameKind>,
    kind_filter: Option<&'a str>,
    post_filters: &'a crate::search_engine::SemanticSearchFilters,
    sort: Option<&'a str>,
}

fn render_mcp_fuzzy_fallback_payload(
    req: &McpFuzzyFallbackRequest<'_>,
    fallback: &McpSemanticFallbackNotice,
) -> Result<String, McpError> {
    // Shared retrieval + post-filter + finalize primitives keep this MCP
    // fallback byte-identical to the CLI `aicx search` fuzzy path.
    let (results, scanned) = crate::search_engine::fuzzy_search_with_post_filters(
        req.aicx_home,
        req.query,
        req.limit,
        req.project_scopes,
        req.frame_kind,
        req.post_filters,
    )
    .map_err(|e| McpError::internal_error(format!("Filesystem fuzzy search: {e}"), None))?;
    let results =
        crate::search_engine::finalize_fuzzy_results(results, req.kind_filter, req.sort, req.limit);
    let source_paths_verified = crate::oracle::verify_paths(
        results
            .iter()
            .map(|result| std::path::Path::new(&result.path).to_path_buf()),
    );
    // Typed retrieval outcome (W1-01): this fallback is a degraded hybrid
    // request served by the lexical/filesystem leg, and the status says so.
    let retrieval = crate::search_engine::lexical_retrieval_outcome(
        Some(format!("{}: {}", fallback.kind, fallback.reason)),
        scanned,
        results.len(),
        !source_paths_verified,
    );
    let oracle_status = crate::search_engine::search_oracle_status_from_retrieval(
        req.aicx_home,
        &retrieval,
        None,
        results.len(),
        source_paths_verified,
    );
    let rendered =
        rank::render_search_json_with_oracle(req.aicx_home, &results, scanned, oracle_status)
            .map_err(|e| {
                McpError::internal_error(format!("Serialize fallback search JSON: {e}"), None)
            })?;
    inject_mcp_semantic_fallback_payload(&rendered, fallback)
}

#[derive(Clone)]
pub struct AicxMcpServer {
    tool_router: ToolRouter<Self>,
    embedder_unavailable_until: Arc<Mutex<Option<Instant>>>,
    idle_memory: Arc<McpIdleMemoryManager>,
    audit_log: Option<Arc<McpAuditLog>>,
}

impl Default for AicxMcpServer {
    fn default() -> Self {
        Self::new()
    }
}

#[tool_router]
impl AicxMcpServer {
    pub fn new() -> Self {
        Self::with_idle_memory(Arc::new(McpIdleMemoryManager::new(
            MCP_IDLE_MEMORY_DROP_AFTER,
        )))
    }

    fn with_idle_memory(idle_memory: Arc<McpIdleMemoryManager>) -> Self {
        Self {
            tool_router: Self::tool_router() + Self::session_tool_router(),
            embedder_unavailable_until: Arc::new(Mutex::new(None)),
            idle_memory,
            audit_log: crate::aicx_home::resolve()
                .ok()
                .and_then(|home| McpAuditLog::from_home(&home))
                .map(Arc::new),
        }
    }

    fn embedder_unavailable_guard(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.embedder_unavailable_until.lock().expect(
            "embedder_unavailable_until mutex poisoned; negative-cache state is only mutated by AicxMcpServer",
        )
    }

    /// D-6: returns remaining negative-cache TTL when the embedder was
    /// flagged unavailable. Side effect: lazily clears the entry when it
    /// has expired so a subsequent retry hits the embedder again.
    fn embedder_negative_cache_remaining(&self, now: Instant) -> Option<Duration> {
        let mut guard = self.embedder_unavailable_guard();
        match *guard {
            Some(until) if until > now => Some(until.duration_since(now)),
            Some(_) => {
                *guard = None;
                None
            }
            None => None,
        }
    }

    /// D-6: arm the negative cache for `ttl` from `now`. Called after a
    /// real embedder failure so subsequent requests fail-fast.
    fn note_semantic_failure(&self, error: &crate::search_engine::SemanticError) {
        if error.kind() == "embedder_unavailable" {
            self.mark_embedder_unavailable(Instant::now(), MCP_EMBEDDER_NEGATIVE_TTL);
        }
    }

    fn mark_embedder_unavailable(&self, now: Instant, ttl: Duration) {
        *self.embedder_unavailable_guard() = Some(now + ttl);
    }

    #[tool(
        name = "aicx_search",
        annotations(
            title = "Search AICX",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        ),
        description = "Search the CURRENT source/extract index. Automatically uses lexical plus semantic passage fusion when CURRENT contains vectors. Set deep=false for lexical search. Filesystem-fuzzy fallback applies only when the hybrid index is missing (IndexNotBuilt), with an explicit `semantic_fallback` payload. A dense or model failure can serve the verified published Tantivy index with a diagnostic. A base validation error fails the request. strict_semantic=true also refuses the filesystem fallback. Filter pushdown (agent/score/date/hours) iterates a bounded semantic retrieval pool (up to 10x the requested limit) so a corpus whose top-N raw hits all sit outside the filter window still surfaces inside-window matches further down the ranking instead of returning silent-empty. When the cap is examined without satisfying the limit, the response carries a `filter_pushdown` payload with `kind=\"filter_yielded_partial\"` so callers can distinguish bounded under-delivery from a genuinely empty corpus."
    )]
    async fn search(
        &self,
        Parameters(params): Parameters<SearchParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();

        validate_string_len(Some(params.query.as_str()), 4096, "query")?;
        validate_string_len(params.project.as_deref(), 4096, "project")?;
        validate_string_len(params.agent.as_deref(), 4096, "agent")?;
        validate_string_len(params.date.as_deref(), 4096, "date")?;
        validate_string_len(params.since.as_deref(), 4096, "since")?;
        validate_string_len(params.until.as_deref(), 4096, "until")?;
        validate_string_len(params.project_match.as_deref(), 32, "project_match")?;
        validate_string_len(params.sort.as_deref(), 4096, "sort")?;
        if let Err(err) = crate::search_engine::validate_search_frame_kind(params.frame_kind) {
            let payload = serde_json::to_value(&err).map_err(|e| {
                McpError::internal_error(format!("Serialize frame filter refusal: {e}"), None)
            })?;
            return Err(McpError::invalid_params(err.to_string(), Some(payload)));
        }
        if let Some(projects) = &params.projects {
            for (i, p) in projects.iter().enumerate() {
                validate_string_len(Some(p), 4096, &format!("projects[{}]", i))?;
            }
        }

        let score = validate_score_filter(params.score)?;
        let filter_build = build_mcp_semantic_filters(&params, score, chrono::Utc::now());
        let frame_kind = params.frame_kind;
        let kind_filter = match params.kind.as_deref() {
            Some(kind) => match Kind::parse(kind) {
                Some(kind) => Some(kind),
                None => {
                    let payload = serde_json::json!({
                        "ok": false,
                        "error": "invalid_kind_filter",
                        "kind": kind,
                        "expected": ["conversations", "plans", "reports", "other"],
                    });
                    return Err(McpError::invalid_params(
                        format!(
                            "invalid kind filter `{kind}`; expected conversations, plans, reports, or other"
                        ),
                        Some(payload),
                    ));
                }
            },
            None => None,
        };
        let kind_filter_dir = kind_filter.map(|kind| kind.dir_name());
        let query = params.query;
        let limit = params.limit.min(50);
        let strict_semantic = params.strict_semantic;
        let project_match = parse_project_match(params.project_match.as_deref())?;
        let project = params.project;
        let owned_projects = params
            .projects
            .clone()
            .filter(|projects| !projects.is_empty())
            .unwrap_or_else(|| project.clone().into_iter().collect());
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let privacy = Arc::new(load_index_privacy(&aicx_home)?);
        let project_scopes_owned =
            search_project_scopes(&aicx_home, &owned_projects, project_match, &privacy)?;
        let project_scopes: Vec<Option<&str>> = project_scopes_owned
            .iter()
            .map(|scope| scope.as_deref())
            .collect();

        let post_filters = filter_build.post_filters;

        // The filesystem fallback is available only for an unpublished index.
        let fallback_request = McpFuzzyFallbackRequest {
            aicx_home: &aicx_home,
            query: &query,
            limit,
            project_scopes: &project_scopes,
            frame_kind,
            kind_filter: kind_filter_dir,
            post_filters: &post_filters,
            sort: params.sort.as_deref(),
        };

        let quality =
            crate::retrieval_quality::QualityConfig::load(&aicx_home, params.rerank, params.decide);
        let mut telemetry = crate::retrieval_quality::SearchTelemetry::new(&quality, &query);
        let request = crate::search_engine::PublishedSearch {
            home: aicx_home.clone(),
            projects: project_scopes_owned.clone(),
            limit,
            frame: frame_kind,
            kind: kind_filter_dir,
            filters: post_filters.clone(),
            embedder_cached_unavailable: post_filters.deep
                && self
                    .embedder_negative_cache_remaining(Instant::now())
                    .is_some(),
        };
        let first_request = request.clone();
        let first_query = query.clone();
        let first_privacy = privacy.clone();
        let retrieval = tokio::task::spawn_blocking(move || {
            first_request.retrieve_with_privacy(&first_query, &first_privacy, true)
        })
        .await
        .map_err(|_| McpError::internal_error("published search worker failed", None))?;
        let attach = |info: &crate::retrieval_quality::SearchTelemetry, payload| {
            info.attach(payload)
                .map_err(|_| McpError::internal_error("serialize retrieval quality", None))
        };
        let mut pass = match retrieval {
            Ok(pass) => pass,
            Err(err) => {
                self.note_semantic_failure(&err);
                let fallback = McpSemanticFallbackNotice::from_error(&err);
                if strict_semantic || !err.allows_filesystem_fallback() {
                    return Err(mcp_semantic_unavailable_error(&fallback));
                }
                telemetry.skip("published index unavailable; serving the filesystem fallback");
                let payload = render_mcp_fuzzy_fallback_payload(&fallback_request, &fallback)?;
                return Ok(CallToolResult::success(vec![ContentBlock::text(attach(
                    &telemetry, payload,
                )?)]));
            }
        };
        if pass.dense_failure == Some("embedder_unavailable") {
            self.mark_embedder_unavailable(Instant::now(), MCP_EMBEDDER_NEGATIVE_TTL);
        }
        let snapshot = pass.filtered.outcome.retrieval_status.clone();
        let privacy_changed = snapshot.as_ref().is_some_and(|status| {
            status.freshness_reason == crate::search_engine::LIVE_PRIVACY_REASON
        });
        pass.filtered
            .outcome
            .results
            .retain(|hit| privacy.admits_result(hit));
        telemetry.apply(&quality, &query, &request, &mut pass).await;
        pass.filtered
            .outcome
            .results
            .retain(|hit| privacy.admits_result(hit));
        if pass
            .filtered
            .outcome
            .retrieval_status
            .as_ref()
            .map(|status| status.generation_id.as_str())
            != snapshot
                .as_ref()
                .map(|status| status.generation_id.as_str())
        {
            pass.filtered.outcome.retrieval_status = None;
            pass.filtered.outcome.scanned = pass.filtered.outcome.results.len();
            pass.filtered.diagnostic = None;
        } else if let Some(snapshot) = snapshot
            && let Some(status) = pass.filtered.outcome.retrieval_status.as_mut()
        {
            status.source_chunk_count = snapshot.source_chunk_count;
            status.lexical_doc_count = snapshot.lexical_doc_count;
            status.dense_count = snapshot.dense_count;
        }
        let crate::search_engine::FilteredSemanticOutcome {
            outcome,
            diagnostic: pushdown_diagnostic,
        } = pass.filtered;
        let scanned = outcome.scanned;
        let backend_label = outcome.backend_label;
        let retrieval_status = outcome.retrieval_status.clone();
        let results = outcome.results;

        if params.evidence {
            let report = telemetry.evidence(&query, results, limit);
            let source_paths_verified = crate::oracle::verify_paths(
                crate::evidence::evidence_source_paths(&report).map(std::path::Path::to_path_buf),
            );
            // Typed retrieval outcome (W1-01): oracle_status derives from
            // execution evidence, never from manifest presence alone.
            let retrieval = {
                let base = crate::search_engine::semantic_retrieval_outcome(
                    backend_label,
                    retrieval_status.as_ref(),
                    scanned,
                    report.results,
                    !source_paths_verified,
                );
                let base = telemetry.retrieval(base);
                if pushdown_diagnostic.is_some() {
                    base.mark_partial()
                } else {
                    base
                }
            };
            let oracle_status = crate::search_engine::search_oracle_status_from_retrieval(
                &aicx_home,
                &retrieval,
                retrieval_status.as_ref(),
                report.results,
                source_paths_verified,
            );
            let rendered = crate::evidence::render_evidence_json(&report, scanned, oracle_status)
                .map_err(|e| {
                McpError::internal_error(format!("Serialize evidence search JSON: {e}"), None)
            })?;
            let payload =
                inject_mcp_filter_pushdown_payload(&rendered, pushdown_diagnostic.as_ref())?;

            let payload =
                crate::search_engine::attach_index_snapshot(payload, retrieval_status.as_ref())
                    .map_err(|e| {
                        McpError::internal_error(format!("Attach index snapshot: {e}"), None)
                    })?;
            return Ok(CallToolResult::success(vec![ContentBlock::text(attach(
                &telemetry,
                flag_live_privacy(payload, privacy_changed)?,
            )?)]));
        }

        // Shared finalize keeps MCP success ordering identical to the CLI and
        // the fuzzy fallback. Kind is already pushed into the semantic query,
        // but we still pass it as a defensive retain (matching the CLI tail) so
        // an off-kind hit cannot slip through if the semantic backend regresses.
        let results = telemetry.finalize(results, kind_filter_dir, params.sort.as_deref(), limit);

        let source_paths_verified = crate::oracle::verify_paths(
            results
                .iter()
                .map(|result| std::path::Path::new(&result.path).to_path_buf()),
        );
        // Typed retrieval outcome (W1-01): oracle_status derives from
        // execution evidence, never from manifest presence alone.
        let retrieval = {
            let base = crate::search_engine::semantic_retrieval_outcome(
                backend_label,
                retrieval_status.as_ref(),
                scanned,
                results.len(),
                !source_paths_verified,
            );
            let base = telemetry.retrieval(base);
            if pushdown_diagnostic.is_some() {
                base.mark_partial()
            } else {
                base
            }
        };
        let oracle_status = crate::search_engine::search_oracle_status_from_retrieval(
            &aicx_home,
            &retrieval,
            retrieval_status.as_ref(),
            results.len(),
            source_paths_verified,
        );
        let rendered =
            rank::render_search_json_with_oracle(&aicx_home, &results, scanned, oracle_status)
                .map_err(|e| {
                    McpError::internal_error(format!("Serialize search JSON: {e}"), None)
                })?;
        let payload = inject_mcp_filter_pushdown_payload(&rendered, pushdown_diagnostic.as_ref())?;
        let payload =
            crate::search_engine::attach_index_snapshot(payload, retrieval_status.as_ref())
                .map_err(|e| {
                    McpError::internal_error(format!("Attach index snapshot: {e}"), None)
                })?;

        Ok(CallToolResult::success(vec![ContentBlock::text(attach(
            &telemetry,
            flag_live_privacy(payload, privacy_changed)?,
        )?)]))
    }

    #[tool(
        name = "aicx_read",
        annotations(
            title = "Read an AICX chunk",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Read one canonical AICX chunk by path, file name, or compact reference. Use after aicx_search, aicx_steer, or CLI refs/search output to pull the actual chunk content into context."
    )]
    async fn read_chunk(
        &self,
        Parameters(params): Parameters<ReadParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        let chunk = legacy_archive::read_context_chunk(&params.reference, params.max_chars)
            .map_err(|e| McpError::internal_error(format!("Read chunk: {e}"), None))?;
        let json = serde_json::to_string(&chunk)
            .map_err(|e| McpError::internal_error(format!("Serialize chunk JSON: {e}"), None))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "aicx_rank",
        annotations(
            title = "Rank AICX chunks",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Rank stored AI session chunks by content quality. Shows signal density, noise ratio, and quality labels (HIGH/MEDIUM/LOW/NOISE) per chunk. Use --strict to filter noise."
    )]
    async fn rank_artifacts(
        &self,
        Parameters(params): Parameters<RankParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        validate_string_len(Some(params.project.as_str()), 4096, "project")?;
        validate_string_len(params.agent.as_deref(), 4096, "agent")?;
        validate_string_len(params.since.as_deref(), 4096, "since")?;
        validate_string_len(params.until.as_deref(), 4096, "until")?;
        validate_string_len(params.sort.as_deref(), 4096, "sort")?;
        validate_string_len(params.project_match.as_deref(), 32, "project_match")?;

        let requested_project = params.project;
        let project_match = parse_project_match(params.project_match.as_deref())?;
        let hours = params.hours;
        let strict = params.strict;
        const MAX_TOP: usize = 1000;
        let top = params.top.map(|t| t.min(MAX_TOP));

        let cutoff = if hours == 0 {
            std::time::UNIX_EPOCH
        } else {
            std::time::SystemTime::now()
                - std::time::Duration::from_secs(hours.saturating_mul(3600).min(365 * 24 * 3600))
        };
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let privacy = load_index_privacy(&aicx_home)?;
        let resolution = resolve_visible_mcp_projects(
            &aicx_home,
            std::slice::from_ref(&requested_project),
            project_match,
            false,
            &privacy,
        )?;
        let mut scored = Vec::new();

        let (lo, hi) = if let Some(ref d) = params.since {
            parse_date_filter_mcp(d)
        } else {
            (None, params.until.clone())
        };

        let mut files = Vec::new();
        for project in &resolution.selected {
            files.extend(
                legacy_archive::context_files_since(cutoff, Some(project))
                    .map_err(|e| McpError::internal_error(format!("Store error: {e}"), None))?,
            );
        }
        files.sort_by(|left, right| left.path.cmp(&right.path));
        files.dedup_by(|left, right| left.path == right.path);

        for file in files {
            if file.path.extension().is_none_or(|ext| ext != "md") {
                continue;
            }
            if let Some(ref agent_filter) = params.agent
                && file.agent != *agent_filter
            {
                continue;
            }
            if lo.as_deref().is_some_and(|lo| file.date_iso.as_str() < lo)
                || hi.as_deref().is_some_and(|hi| file.date_iso.as_str() > hi)
            {
                continue;
            }

            let cs = rank::score_chunk_file(&file.path);
            if strict && cs.score < 5 {
                continue;
            }

            let sidecar_path = file.path.with_extension("meta.json");
            let timestamp = if sidecar_path.exists() {
                crate::sanitize::read_to_string_validated(&sidecar_path)
                    .ok()
                    .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok())
                    .and_then(|v| {
                        v.get("started_at")
                            .and_then(|s| s.as_str())
                            .map(String::from)
                            .or_else(|| {
                                v.get("timestamp")
                                    .and_then(|s| s.as_str())
                                    .map(String::from)
                            })
                    })
            } else {
                None
            };
            let final_timestamp = timestamp.or_else(|| {
                file.path
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .map(chrono::DateTime::<chrono::Utc>::from)
                    .map(|d| d.to_rfc3339())
            });

            scored.push(RankItem {
                file: file
                    .path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string(),
                project: file.project,
                date: file.date_iso,
                timestamp: final_timestamp,
                kind: file.kind.dir_name().to_string(),
                agent: file.agent,
                score: cs.score,
                label: cs.label.to_string(),
                signal: cs.signal_lines,
                noise: cs.noise_lines,
                total: cs.total_lines,
                density: format!("{:.0}%", cs.density * 100.0),
            });
        }

        if let Some(sort_order) = params.sort.as_deref() {
            scored.sort_by(|a, b| {
                let t_a = a.timestamp.as_deref().unwrap_or(a.date.as_str());
                let t_b = b.timestamp.as_deref().unwrap_or(b.date.as_str());
                match sort_order {
                    "newest" => t_b.cmp(t_a),
                    "oldest" => t_a.cmp(t_b),
                    "score" => b.score.cmp(&a.score).then(t_b.cmp(t_a)),
                    _ => t_b.cmp(t_a),
                }
            });
        } else {
            scored.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.date.cmp(&a.date)));
        }

        if let Some(n) = top {
            scored.truncate(n);
        }

        let json = serde_json::to_string(&RankResponse {
            project: resolution.selected.join(","),
            hours,
            strict,
            results: scored.len(),
            items: scored,
        })
        .map_err(|e| McpError::internal_error(format!("Serialize rank JSON: {e}"), None))?;

        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "aicx_steer",
        annotations(
            title = "Find AICX steering records",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Retrieve chunks by steering metadata. project/projects are exact by default and ambiguous bare names fail with candidates; set project_match=fuzzy explicitly for family search. Supports run_id, prompt_id, agent, kind, frame_kind, and date filters."
    )]
    async fn steer(
        &self,
        Parameters(params): Parameters<SteerParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        validate_string_len(params.run_id.as_deref(), 4096, "run_id")?;
        validate_string_len(params.prompt_id.as_deref(), 4096, "prompt_id")?;
        validate_string_len(params.agent.as_deref(), 4096, "agent")?;
        validate_string_len(params.kind.as_deref(), 4096, "kind")?;
        validate_string_len(params.project.as_deref(), 4096, "project")?;
        validate_string_len(params.date.as_deref(), 4096, "date")?;
        validate_string_len(params.since.as_deref(), 4096, "since")?;
        validate_string_len(params.until.as_deref(), 4096, "until")?;
        validate_string_len(params.project_match.as_deref(), 32, "project_match")?;
        if let Some(projects) = &params.projects {
            for (i, p) in projects.iter().enumerate() {
                validate_string_len(Some(p), 4096, &format!("projects[{}]", i))?;
            }
        }

        let limit = params.limit.min(100);

        let date_effective = params.date.or(params.since.clone());
        let (date_lo, date_hi) = if let Some(ref d) = date_effective {
            parse_date_filter_mcp(d)
        } else {
            (None, params.until.clone())
        };

        let owned_projects = params
            .projects
            .clone()
            .filter(|projects| !projects.is_empty())
            .unwrap_or_else(|| params.project.clone().into_iter().collect());
        let project_match = parse_project_match(params.project_match.as_deref())?;
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let privacy = load_index_privacy(&aicx_home)?;
        let project_scopes =
            search_project_scopes(&aicx_home, &owned_projects, project_match, &privacy)?;
        let mut metadatas = Vec::new();
        let mut policy_changed = false;

        for project in project_scopes {
            let filter = crate::steer_index::SteerFilter {
                run_id: params.run_id.as_deref(),
                prompt_id: params.prompt_id.as_deref(),
                agent: params.agent.as_deref(),
                kind: params.kind.as_deref(),
                frame_kind: params.frame_kind,
                project: project.as_deref(),
                date_lo: date_lo.as_deref(),
                date_hi: date_hi.as_deref(),
            };
            let (mut batch, changed) = crate::steer_index::search_steer_index_visible(
                &aicx_home, &privacy, &filter, limit,
            )
            .map_err(|e| McpError::internal_error(format!("Index error: {e}"), None))?;
            policy_changed |= changed;
            metadatas.append(&mut batch);
        }
        dedup_metadata_by_path(&mut metadatas);

        if let Some(min_score) = params.score {
            metadatas.retain(|m| {
                let score = m.get("score").and_then(|v| v.as_u64()).unwrap_or(0) as u8;
                score >= min_score
            });
        }

        if let Some(sort_order) = params.sort.as_deref() {
            metadatas.sort_by(|a, b| {
                let t_a = a
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .or_else(|| a.get("date").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let t_b = b
                    .get("timestamp")
                    .and_then(|v| v.as_str())
                    .or_else(|| b.get("date").and_then(|v| v.as_str()))
                    .unwrap_or("");
                match sort_order {
                    "newest" => t_b.cmp(t_a),
                    "oldest" => t_a.cmp(t_b),
                    "score" => {
                        let s_a = a.get("score").and_then(|v| v.as_u64()).unwrap_or(0);
                        let s_b = b.get("score").and_then(|v| v.as_u64()).unwrap_or(0);
                        s_b.cmp(&s_a).then(t_b.cmp(t_a))
                    }
                    _ => t_b.cmp(t_a),
                }
            });
        }
        metadatas.truncate(limit);

        let oracle_status = OracleStatus::metadata_steer(
            &aicx_home,
            metadatas.len(),
            metadatas.len(),
            crate::oracle::verify_paths(metadatas.iter().filter_map(|m| {
                m.get("path")
                    .or_else(|| m.get("source_chunk"))
                    .and_then(|value| value.as_str())
                    .map(std::path::PathBuf::from)
            })),
        );

        let json = if params.slim && !params.verbose {
            let items: Vec<_> = metadatas.iter().map(|m| {
                serde_json::json!({
                    "path": m.get("path").or_else(|| m.get("source_chunk")).unwrap_or(&serde_json::Value::Null),
                    "agent": m.get("agent").unwrap_or(&serde_json::Value::Null),
                    "date": m.get("date").unwrap_or(&serde_json::Value::Null),
                    "kind": m.get("kind").unwrap_or(&serde_json::Value::Null),
                    "score": m.get("score").unwrap_or(&serde_json::Value::Null),
                    "snippet_preview": "",
                })
            }).collect();
            serde_json::to_string(&SteerResponse {
                oracle_status: oracle_status.clone(),
                results: items.len(),
                items,
            })
            .map_err(|e| McpError::internal_error(format!("Serialize steer JSON: {e}"), None))?
        } else {
            serde_json::to_string(&SteerResponse {
                oracle_status,
                results: metadatas.len(),
                items: metadatas,
            })
            .map_err(|e| McpError::internal_error(format!("Serialize steer JSON: {e}"), None))?
        };

        Ok(CallToolResult::success(vec![ContentBlock::text(
            flag_live_privacy(json, policy_changed)?,
        )]))
    }

    #[tool(
        name = "aicx_intents",
        annotations(
            title = "Read AICX intents",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Retrieve structured intents, decisions, outcomes, and tasks from the durable catalog plus allowlisted session sources. Supports project/projects and source_chunk back-references."
    )]
    async fn intents(
        &self,
        Parameters(params): Parameters<IntentsParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        validate_string_len(params.project.as_deref(), 4096, "project")?;
        validate_string_len(params.project_match.as_deref(), 32, "project_match")?;
        if let Some(projects) = &params.projects {
            for (index, project) in projects.iter().enumerate() {
                validate_string_len(Some(project), 4096, &format!("projects[{index}]"))?;
            }
        }
        let kind_filter = match params.kind.as_deref() {
            None => None,
            Some(s) => match s.to_lowercase().as_str() {
                "decision" => Some(IntentKind::Decision),
                "intent" => Some(IntentKind::Intent),
                "outcome" => Some(IntentKind::Outcome),
                "task" => Some(IntentKind::Task),
                other => {
                    return Err(McpError::invalid_params(
                        format!(
                            "Unknown intent kind: '{other}'. Expected one of: decision, intent, outcome, task"
                        ),
                        None,
                    ));
                }
            },
        };

        let sort = match params.sort.as_deref() {
            None => None,
            Some(s) => match s.to_lowercase().as_str() {
                "newest" => Some(intents::IntentSortOrder::Newest),
                "oldest" => Some(intents::IntentSortOrder::Oldest),
                other => {
                    return Err(McpError::invalid_params(
                        format!("Unknown sort order: '{other}'. Expected: newest, oldest"),
                        None,
                    ));
                }
            },
        };

        let owned_projects = params
            .projects
            .clone()
            .filter(|projects| !projects.is_empty())
            .unwrap_or_else(|| params.project.clone().into_iter().collect());
        let project_match = parse_project_match(params.project_match.as_deref())?;
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let privacy = load_index_privacy(&aicx_home)?;
        let project_resolution = if owned_projects.is_empty() {
            legacy_archive::ProjectIdentityResolution {
                selected: Vec::new(),
                candidates: Vec::new(),
                unresolved_filters: Vec::new(),
                match_mode: project_match,
            }
        } else {
            resolve_visible_mcp_projects(
                &aicx_home,
                &owned_projects,
                project_match,
                true,
                &privacy,
            )?
        };
        let effective_projects = project_resolution.selected.clone();

        let config = IntentsConfig {
            project: effective_projects.first().cloned().unwrap_or_default(),
            hours: params.hours,
            strict: params.strict,
            min_confidence: params.min_confidence,
            kind_filter,
            frame_kind: params.frame_kind,
            live: IntentsConfig::auto_live(params.hours),
        };

        let source_filter = intents::IntentSourceFilter {
            agent: params.agent.clone(),
            date_lo: params.since.clone(),
            date_hi: params.until.clone(),
            full_source_scan: params.full_rescan
                || !privacy.can_use_reader_cache().map_err(|_| {
                    McpError::internal_error("unable to load live AICX privacy policy", None)
                })?,
        };
        let mut extraction =
            intents::extract_intents_from_root_at_for_projects_with_stats_filtered(
                &config,
                &effective_projects,
                &source_filter,
                &aicx_home,
                chrono::Utc::now(),
            )
            .map_err(|e| McpError::internal_error(format!("Extract intents: {e}"), None))?;
        privacy
            .retain_visible_intent_sources(&mut extraction)
            .map_err(|_| {
                McpError::internal_error("unable to read visible AICX intent sources", None)
            })?;
        let records = extraction.records;

        let limit_capped = params.limit.min(500);

        let display_filters = intents::IntentDisplayFilters {
            unresolved: params.unresolved,
            unresolved_mode: params.unresolved_mode.unwrap_or_default(),
            collapse_session: params.collapse_session,
            agent: params.agent,
            date_lo: params.since,
            date_hi: params.until,
            sort,
            limit: Some(limit_capped),
        };

        let display = intents::apply_display_filters_with_completeness(records, &display_filters);
        let records = display.records;

        let body = match params.emit.as_str() {
            "markdown" | "md" => {
                let mut body = intents::format_intents_markdown_with(&records, params.full);
                if let Some(note) = extraction.stats.withheld_scope_note() {
                    body.push_str(&note);
                }
                body
            }
            _ => {
                let oracle_status =
                    if extraction.stats.identity_source == intents::CATALOG_IDENTITY_SOURCE {
                        OracleStatus::catalog_source_scan(
                            &aicx_home,
                            extraction.stats.scanned_count,
                            extraction.stats.candidate_count,
                            extraction.stats.source_paths_verified,
                        )
                    } else {
                        OracleStatus::canonical_corpus_scan(
                            &aicx_home,
                            extraction.stats.scanned_count,
                            extraction.stats.candidate_count,
                            extraction.stats.source_paths_verified,
                        )
                    };
                let completeness = extraction
                    .stats
                    .completeness(display.requested_limit, display.available_before_limit)
                    .with_project_scope(
                        project_resolution.match_mode.as_str(),
                        project_resolution.selected.clone(),
                        project_resolution.candidates.clone(),
                    );
                intents::format_intents_oracle_json_with_completeness_and_body(
                    &records,
                    oracle_status,
                    completeness,
                    params.full,
                )
                .map_err(|e| {
                    McpError::internal_error(format!("Serialize intents JSON: {e}"), None)
                })?
            }
        };

        Ok(CallToolResult::success(vec![ContentBlock::text(body)]))
    }

    #[tool(
        name = "aicx_index_status",
        annotations(
            title = "Check AICX index status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Report the truthful state of the AICX index relative to what search uses. Prefers hybrid CURRENT (lexical-first source generation under indexed/_all/hybrid) when present — same surface as `aicx search`. Falls back to residual store-card + embeddings.ndjson status only when CURRENT is absent. Returns readiness (ready/stale_chunks/stale_index/pending/missing), backend (hybrid_lexical|hybrid|ndjson), catalog session counts, pending_chunks, project_bucket, committed_at."
    )]
    async fn index_status(
        &self,
        Parameters(params): Parameters<IndexStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let status = api::visible_index_status_at(&aicx_home, params.project.as_deref())
            .map_err(|e| McpError::internal_error(format!("index status: {e}"), None))?;
        let json = serde_json::to_string(&status).map_err(|e| {
            McpError::internal_error(format!("Serialize index status JSON: {e}"), None)
        })?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "aicx_sessions",
        annotations(
            title = "List AICX sessions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "List live agent sessions the way `aicx sessions list` does: agent, project/root, id, title, updated, live. Project filters are exact (owner/repo, owner/, /repo, unique bare name). An empty list for a resolved project means that project has no sessions in the window — scanned/matched counts are always returned. Unknown or ambiguous project ids fail closed; this is not an index search and does not rebuild anything."
    )]
    async fn sessions_list(
        &self,
        Parameters(params): Parameters<SessionsParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        validate_string_len(params.project.as_deref(), 4096, "project")?;
        validate_string_len(params.agent.as_deref(), 64, "agent")?;
        validate_string_len(params.since.as_deref(), 32, "since")?;
        validate_string_len(params.project_match.as_deref(), 32, "project_match")?;
        if let Some(projects) = &params.projects {
            for (i, project) in projects.iter().enumerate() {
                validate_string_len(Some(project), 4096, &format!("projects[{i}]"))?;
            }
        }
        let project_match = parse_project_match(params.project_match.as_deref())?;
        let user_home = crate::source_path::discovery_home()
            .ok_or_else(|| McpError::internal_error("No operator home directory", None))?;
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let projects = params.projects.unwrap_or_default();
        let payload = mcp_session::list_sessions(mcp_session::ListSessionsRequest {
            user_home: &user_home,
            aicx_home: &aicx_home,
            project: params.project.as_deref(),
            projects: &projects,
            project_match,
            agent: params.agent.as_deref(),
            hours: params.hours,
            since: params.since.as_deref(),
            limit: params.limit,
        })
        .map_err(mcp_session::SessionSurfaceError::into_mcp)?;
        let json = serde_json::to_string(&payload)
            .map_err(|e| McpError::internal_error(format!("Serialize sessions JSON: {e}"), None))?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }

    #[tool(
        name = "aicx_continuity",
        annotations(
            title = "Read AICX continuity",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        ),
        description = "Render the multi-agent continuity pack (NOW / PEERS / DECISIONS / TASKS / SOURCES / INDEX HEALTH) from a live parse, same as `aicx continuity show`. Project filter is required and exact. Optional `as` adds ADDRESSED TO <NAME>: cross-project Codescribe bus speech matching structured recipients/audience (case/diacritic-insensitive); dictation has no addressee and is excluded. The pack is context transport only: it never selects native resume and never tells the agent to recover or continue a previous provider session."
    )]
    async fn continuity(
        &self,
        Parameters(params): Parameters<ContinuityParams>,
    ) -> Result<CallToolResult, McpError> {
        let _request_activity = self.idle_memory.begin_request();
        validate_string_len(params.project.as_deref(), 4096, "project")?;
        validate_string_len(params.project_match.as_deref(), 32, "project_match")?;
        validate_string_len(params.addressee.as_deref(), 256, "as")?;
        if let Some(projects) = &params.projects {
            for (i, project) in projects.iter().enumerate() {
                validate_string_len(Some(project), 4096, &format!("projects[{i}]"))?;
            }
        }
        let project_match = parse_project_match(params.project_match.as_deref())?;
        let aicx_home = crate::aicx_home::resolve()
            .map_err(|e| McpError::internal_error(format!("AICX home error: {e}"), None))?;
        let projects = params.projects.unwrap_or_default();
        let payload = mcp_session::continuity_pack_as(
            mcp_session::ContinuityRequest {
                until: params
                    .until
                    .as_deref()
                    .map(|time| {
                        chrono::DateTime::parse_from_rfc3339(time)
                            .map(|t| t.with_timezone(&chrono::Utc))
                    })
                    .transpose()
                    .map_err(|_| {
                        McpError::invalid_params("until must be an RFC3339 timestamp", None)
                    })?,
                aicx_home: &aicx_home,
                project: params.project.as_deref(),
                projects: &projects,
                project_match,
                hours: params.hours,
                for_inject: params.for_inject,
                distill_mixed: params.distill_mixed,
            },
            params.addressee.as_deref(),
        )
        .map_err(mcp_session::SessionSurfaceError::into_mcp)?;
        let json = serde_json::to_string(&payload).map_err(|e| {
            McpError::internal_error(format!("Serialize continuity JSON: {e}"), None)
        })?;
        Ok(CallToolResult::success(vec![ContentBlock::text(json)]))
    }
}

// ============================================================================
// ServerHandler impl
// ============================================================================

#[rmcp::tool_handler(router = self.tool_router)]
impl rmcp::handler::server::ServerHandler for AicxMcpServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_tool_list_changed()
                .build(),
        )
        .with_server_info(Implementation::new("aicx-mcp", crate::BUILD_VERSION))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let http_parts = context.extensions.get::<axum::http::request::Parts>();
        let transport = if http_parts.is_some() {
            AuditTransport::Http
        } else {
            AuditTransport::Stdio
        };
        let correlation_id = match http_parts
            .and_then(|parts| parts.extensions.get::<McpCorrelationId>())
        {
            Some(id) => id.clone(),
            None => McpCorrelationId::mint()
                .map_err(|_| McpError::internal_error("unable to mint MCP correlation ID", None))?,
        };
        let tool = AuditTool::from_route(
            self.tool_router
                .get(request.name.as_ref())
                .map(|tool| tool.name.as_ref()),
        );
        let context = rmcp::handler::server::tool::ToolCallContext::new(self, request, context);
        let start = Instant::now();
        let mut response = self.tool_router.call(context).await;
        let duration = start.elapsed();
        let (error_code, response_bytes, incomplete_reasons) = match &mut response {
            Ok(CallToolResponse::Complete(result)) => {
                redact_tool_result(result);
                let reasons = correlate_tool_result(result, &correlation_id);
                (
                    (result.is_error == Some(true)).then_some(AuditError::ToolError),
                    json_bytes(result),
                    reasons,
                )
            }
            Ok(_) => (None, 0, vec![IncompleteReason::Coverage]),
            Err(error) => {
                error.message = crate::redact::redact_secrets(&error.message).into();
                let mut data = error
                    .data
                    .take()
                    .map_or_else(serde_json::Map::new, |mut data| {
                        crate::redact::redact_json_value(&mut data);
                        match data {
                            serde_json::Value::Object(object) => object,
                            detail => serde_json::Map::from_iter([("detail".to_owned(), detail)]),
                        }
                    });
                let mut reasons = Vec::new();
                collect_incomplete_reasons(&data, &mut reasons);
                data.insert(CORRELATION_KEY.into(), correlation_value(&correlation_id));
                error.data = Some(serde_json::Value::Object(data));
                (Some(error.code.into()), json_bytes(error), reasons)
            }
        };
        if let Some(log) = self.audit_log.clone() {
            let record = AuditRecord::new(
                correlation_id,
                transport,
                tool,
                duration,
                error_code,
                response_bytes,
                incomplete_reasons,
            );
            let _ = tokio::task::spawn_blocking(move || log.write(&record)).await;
        }
        response
    }
}

fn correlation_value(id: &McpCorrelationId) -> serde_json::Value {
    serde_json::Value::String(id.as_str().to_owned())
}

fn correlate_tool_result(
    result: &mut CallToolResult,
    id: &McpCorrelationId,
) -> Vec<IncompleteReason> {
    let mut reasons = Vec::new();
    result
        .meta
        .get_or_insert_with(MetaObject::new)
        .0
        .insert(CORRELATION_KEY.into(), correlation_value(id));

    if let Some(serde_json::Value::Object(object)) = result.structured_content.as_mut() {
        collect_incomplete_reasons(object, &mut reasons);
        object.insert(CORRELATION_KEY.into(), correlation_value(id));
    }
    let mut append_correlation = result.content.is_empty();
    for block in &mut result.content {
        let ContentBlock::Text(text) = block else {
            continue;
        };
        if let Ok(serde_json::Value::Object(mut object)) = serde_json::from_str(&text.text) {
            collect_incomplete_reasons(&object, &mut reasons);
            object.insert(CORRELATION_KEY.into(), correlation_value(id));
            text.text = if text.text.contains('\n') {
                format!("{:#}", serde_json::Value::Object(object))
            } else {
                serde_json::Value::Object(object).to_string()
            };
        } else {
            append_correlation = true;
        }
    }
    if append_correlation {
        let mut object = serde_json::Map::new();
        object.insert(CORRELATION_KEY.into(), correlation_value(id));
        result.content.push(ContentBlock::text(
            serde_json::Value::Object(object).to_string(),
        ));
    }
    reasons
}

#[cfg(test)]
#[test]
fn markdown_correlation_appends_a_separate_block_without_changing_content() {
    let source = "# Synthetic intent\n\n- Keep formatting exactly as rendered.\n";
    let id = McpCorrelationId::mint().unwrap();
    let mut result = CallToolResult::success(vec![ContentBlock::text(source)]);
    assert!(correlate_tool_result(&mut result, &id).is_empty());
    assert_eq!(result.content.len(), 2);
    let [ContentBlock::Text(markdown), ContentBlock::Text(receipt)] = result.content.as_slice()
    else {
        panic!("expected markdown followed by a text receipt");
    };
    assert_eq!(markdown.text, source);
    let receipt: serde_json::Value = serde_json::from_str(&receipt.text).unwrap();
    assert_eq!(receipt[CORRELATION_KEY], id.as_str());
    assert_eq!(result.meta.unwrap().0[CORRELATION_KEY], id.as_str());
}

#[test]
fn incomplete_reasons_detect_nested_conversation_pagination_and_prefix_change() {
    let payload = serde_json::json!({
        "session": { "id": "demo" },
        "conversation": {
            "has_more": true,
            "next_offset": 20_000,
            "truncated": true,
            "prefix_changed": true,
            "restart_required": true
        }
    });
    let mut reasons = Vec::new();
    collect_incomplete_reasons(payload.as_object().unwrap(), &mut reasons);
    assert!(reasons.contains(&IncompleteReason::Page));
    assert!(reasons.contains(&IncompleteReason::Truncated));
    assert!(reasons.contains(&IncompleteReason::PrefixChanged));
}

fn collect_incomplete_reasons(
    payload: &serde_json::Map<String, serde_json::Value>,
    reasons: &mut Vec<IncompleteReason>,
) {
    use serde_json::Value;
    let active = |value: &Value| match value {
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_u64().is_some_and(|count| count > 0),
        Value::String(value) => !value.is_empty(),
        Value::Array(values) => !values.is_empty(),
        Value::Object(object) => !object.is_empty(),
        Value::Null => false,
    };
    let flag = |object: &serde_json::Map<String, Value>, key| object.get(key).is_some_and(active);
    let mut record = |reason, present| {
        if present && !reasons.contains(&reason) {
            reasons.push(reason);
        }
    };
    let nested = [
        "page",
        "pagination",
        "conversation",
        "coverage",
        "completeness",
        "oracle_status",
        "retrieval",
    ]
    .into_iter()
    .filter_map(|field| payload.get(field).and_then(Value::as_object));
    for object in std::iter::once(payload).chain(nested) {
        record(
            IncompleteReason::Page,
            object.get("next_offset").is_some_and(Value::is_number)
                || flag(object, "next_cursor")
                || flag(object, "has_more"),
        );
        record(IncompleteReason::Truncated, flag(object, "truncated"));
        record(
            IncompleteReason::SemanticFallback,
            flag(object, "semantic_fallback"),
        );
        record(
            IncompleteReason::FilterPartial,
            flag(object, "filter_pushdown"),
        );
        record(
            IncompleteReason::SourceErrors,
            flag(object, "source_errors"),
        );
        record(IncompleteReason::Warnings, flag(object, "warnings"));
        record(
            IncompleteReason::PrefixChanged,
            flag(object, "prefix_changed")
                || object.get("error").and_then(Value::as_str) == Some("prefix_changed"),
        );
        record(
            IncompleteReason::PrivacyPolicyNewerThanIndex,
            flag(object, crate::search_engine::LIVE_PRIVACY_REASON),
        );
        record(
            IncompleteReason::Coverage,
            flag(object, "incomplete")
                || flag(object, "partial")
                || object.get("complete").and_then(Value::as_bool) == Some(false)
                || object
                    .get("completeness")
                    .and_then(Value::as_str)
                    .is_some_and(|value| matches!(value, "partial" | "incomplete")),
        );
    }
}

fn json_bytes(value: &impl Serialize) -> usize {
    struct ByteCounter(usize);
    impl std::io::Write for ByteCounter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value).map_or(0, |()| counter.0)
}

fn redact_tool_result(result: &mut CallToolResult) {
    if let Some(value) = &mut result.structured_content {
        crate::redact::redact_json_value(value);
    }
    for block in &mut result.content {
        let ContentBlock::Text(text) = block else {
            continue;
        };
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&text.text) {
            crate::redact::redact_json_value(&mut value);
            text.text = if text.text.contains('\n') {
                format!("{value:#}")
            } else {
                value.to_string()
            };
        } else {
            text.text = crate::redact::redact_secrets(&text.text);
        }
    }
}

// ============================================================================
// Server runners
// ============================================================================

/// Names of all tool handlers wired into `AicxMcpServer`. Used at startup
/// to log the audit surface (F-P3-18) and in tests to confirm the list
/// stays in sync with the actual `#[tool]` annotations on the impl block.
pub const MCP_TOOL_SURFACE: &[&str] = &[
    "aicx_search",
    "aicx_read",
    "aicx_rank",
    "aicx_steer",
    "aicx_intents",
    "aicx_index_status",
    "aicx_sessions",
    "aicx_session",
    "aicx_continuity",
];

#[derive(Default, Deserialize)]
#[serde(default)]
struct McpToolSettings {
    mcp: McpToolPolicy,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct McpToolPolicy {
    disabled_tools: Vec<String>,
}

fn disabled_tools_at(home: &std::path::Path, cli: &[String]) -> anyhow::Result<Vec<&'static str>> {
    let settings = match std::fs::read_to_string(home.join("config.toml")) {
        Ok(config) => toml::from_str::<McpToolSettings>(&config)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => McpToolSettings::default(),
        Err(error) => return Err(error.into()),
    };
    let env = match std::env::var("AICX_MCP_DISABLED_TOOLS") {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(error) => return Err(error.into()),
    };
    let mut disabled = Vec::new();
    for name in cli
        .iter()
        .chain(&settings.mcp.disabled_tools)
        .map(String::as_str)
        .chain(env.iter().flat_map(|value| value.split(',')))
        .map(str::trim)
    {
        anyhow::ensure!(!name.is_empty(), "disabled MCP tool name must not be empty");
        let Some(&known_name) = MCP_TOOL_SURFACE.iter().find(|&&known| known == name) else {
            anyhow::bail!("unknown disabled MCP tool name: {name:?}");
        };
        if !disabled.contains(&known_name) {
            disabled.push(known_name);
        }
    }
    anyhow::ensure!(
        disabled.len() < MCP_TOOL_SURFACE.len(),
        "cannot disable every MCP tool"
    );
    Ok(disabled)
}

fn configured_mcp_server(
    lifecycle: &McpLifecycleConfig,
    home: &std::path::Path,
) -> anyhow::Result<AicxMcpServer> {
    let disabled = disabled_tools_at(home, &lifecycle.disabled_tools)?;
    let idle_memory = Arc::new(McpIdleMemoryManager::new(lifecycle.idle_memory_drop_after));
    let mut server = AicxMcpServer::with_idle_memory(idle_memory.clone());
    server.audit_log = McpAuditLog::from_home(home).map(Arc::new);
    for name in disabled {
        anyhow::ensure!(
            server.tool_router.disable_route(name),
            "missing MCP route: {name}"
        );
    }
    spawn_mcp_idle_memory_cleanup(idle_memory, MCP_IDLE_MEMORY_SWEEP_INTERVAL);
    Ok(server)
}

fn init_mcp_tracing() {
    let filter = if std::env::var_os("RUST_LOG").is_none() {
        tracing_subscriber::EnvFilter::new("error,mcp.audit=info")
    } else {
        tracing_subscriber::EnvFilter::from_default_env()
    };
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
}

fn log_mcp_startup_surface(active_tools: &[std::borrow::Cow<'static, str>]) {
    // The parent CLI may already own the global subscriber. Preserve the
    // startup surface receipt with the default filter in that case too.
    if std::env::var_os("RUST_LOG").is_none()
        && !tracing::enabled!(target: "mcp.audit", tracing::Level::INFO)
    {
        use std::io::Write as _;
        let _ = writeln!(
            std::io::stderr().lock(),
            "INFO mcp.audit: active MCP tools {active_tools:?}"
        );
    }
}

async fn correlate_mcp_http(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    let Ok(id) = McpCorrelationId::mint() else {
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    };
    request.headers_mut().remove(CORRELATION_HEADER);
    let header = axum::http::HeaderValue::from_str(id.as_str())
        .expect("server-generated hex is a valid HTTP header value");
    request.extensions_mut().insert(id);
    let mut response = next.run(request).await;
    response.headers_mut().insert(CORRELATION_HEADER, header);
    response
}

/// Run MCP server over stdio transport.
pub async fn run_stdio() -> anyhow::Result<()> {
    run_stdio_with_lifecycle(McpLifecycleConfig::default()).await
}

/// Run MCP server over stdio with explicit lifecycle configuration.
pub async fn run_stdio_with_lifecycle(lifecycle: McpLifecycleConfig) -> anyhow::Result<()> {
    init_mcp_tracing();

    let home = crate::aicx_home::resolve()?;
    let server = configured_mcp_server(&lifecycle, &home)?;
    let active_tools: Vec<_> = server
        .tool_router
        .list_all()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    log_mcp_startup_surface(&active_tools);

    // F-P3-18: stdio bypasses HTTP auth (no network surface) — log it so
    // the audit trail captures the security posture explicitly.
    tracing::info!(
        target: "mcp.audit",
        auth = "stdio_no_network",
        tools = ?active_tools,
        "mcp server starting (stdio)"
    );

    let service = match rmcp::ServiceExt::serve(server, rmcp::transport::io::stdio()).await {
        Ok(service) => service,
        Err(rmcp::service::ServerInitializeError::ConnectionClosed(_)) => {
            // A client is allowed to close stdin before initialize (for
            // example, when its own startup aborts). EOF is normal stdio
            // lifecycle, not a server failure.
            tracing::info!(target: "mcp.lifecycle", "MCP stdio closed before initialize");
            return Ok(());
        }
        Err(err) => return Err(anyhow::anyhow!("MCP stdio serve failed: {err}")),
    };

    eprintln!("aicx MCP server running (stdio)");
    let quit_reason = service
        .waiting()
        .await
        .map_err(|e| anyhow::anyhow!("MCP server error: {e}"))?;
    tracing::info!(target: "mcp.lifecycle", ?quit_reason, "MCP stdio stopped");
    Ok(())
}

/// Run MCP server over streamable HTTP transport on localhost with the given auth state.
pub async fn run_http(port: u16, auth_config: AuthConfig) -> anyhow::Result<()> {
    run_http_config(McpHttpConfig::localhost(port), auth_config).await
}

/// Run MCP server over streamable HTTP transport on the given host/port with the given auth state.
pub async fn run_http_on(host: IpAddr, port: u16, auth_config: AuthConfig) -> anyhow::Result<()> {
    run_http_config(McpHttpConfig::new(host, port), auth_config).await
}

/// Run MCP server over streamable HTTP transport with explicit bind and Host validation config.
pub async fn run_http_config(
    http_config: McpHttpConfig,
    auth_config: AuthConfig,
) -> anyhow::Result<()> {
    run_http_config_with_lifecycle(http_config, auth_config, McpLifecycleConfig::default()).await
}

/// Run MCP HTTP with explicit lifecycle configuration. Unlike stdio, HTTP
/// deliberately has no stdin/EOF shutdown path; it is a long-lived service.
pub async fn run_http_config_with_lifecycle(
    http_config: McpHttpConfig,
    auth_config: AuthConfig,
    lifecycle: McpLifecycleConfig,
) -> anyhow::Result<()> {
    init_mcp_tracing();

    let addr = SocketAddr::new(http_config.host, http_config.port);
    let allowed_hosts = http_config.allowed_hosts_for_rmcp();

    let auth_source_label = auth_config.source.describe();
    let auth_enforced = auth_config.is_enforced();
    validate_http_auth_policy(http_config.host, &auth_config)?;
    let aicx_home = crate::aicx_home::resolve()?;
    let server = configured_mcp_server(&lifecycle, &aicx_home)?;
    let active_tools: Vec<_> = server
        .tool_router
        .list_all()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    log_mcp_startup_surface(&active_tools);
    crate::aicx_home::ensure()?;

    // F-P3-18: emit the truthful auth posture + tool surface as a single
    // tracing event so security review can audit boot configuration
    // without parsing free-form eprintln! lines.
    tracing::info!(
        target: "mcp.audit",
        auth_enabled = auth_enforced,
        auth_source = %auth_source_label,
        tools = ?active_tools,
        host = %http_config.host,
        port = http_config.port,
        allow_any_host = http_config.allow_any_host,
        allowed_hosts = ?allowed_hosts,
        "mcp server starting (http)"
    );

    let config = if http_config.allow_any_host || http_config.open_all_interfaces_bind() {
        rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default()
            .disable_allowed_hosts()
    } else {
        rmcp::transport::streamable_http_server::StreamableHttpServerConfig::default()
            .with_allowed_hosts(allowed_hosts.clone())
    };
    let session_manager = configured_mcp_session_manager();
    spawn_mcp_session_cleanup(session_manager.clone(), MCP_SESSION_SWEEP_INTERVAL);
    if let Some(interval) = lifecycle.auto_refresh_interval {
        spawn_mcp_auto_refresh(interval, lifecycle.auto_refresh_hours);
    }
    let service = rmcp::transport::streamable_http_server::StreamableHttpService::new(
        move || {
            let mut session_server = server.clone();
            session_server.embedder_unavailable_until = Arc::new(Mutex::new(None));
            Ok(session_server)
        },
        session_manager,
        config,
    );

    let health_router = axum::Router::new().route("/health", axum::routing::get(mcp_health));
    let mcp_router = axum::Router::new().route(
        "/mcp",
        axum::routing::any(move |req: axum::http::Request<axum::body::Body>| {
            let svc = service.clone();
            async move { svc.handle(req).await }
        }),
    );

    let app = hybrid_http_app(
        http_config.clone(),
        auth_config.clone(),
        health_router.merge(
            auth::require_auth_layer(mcp_router, auth_config)
                .layer(axum::middleware::from_fn(correlate_mcp_http)),
        ),
        aicx_home,
    )
    .await?;

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .map_err(|e| anyhow::anyhow!("Failed to bind MCP server on {addr}: {e}"))?;

    eprintln!("aicx HTTP service running (dashboard + MCP)");
    eprintln!("  Dashboard: http://{addr}/");
    eprintln!("  Endpoint: http://{addr}/mcp");
    eprintln!("  Health: http://{addr}/health");
    eprintln!("  Transport: Streamable HTTP (POST + GET /mcp)");
    if http_config.allow_any_host {
        eprintln!("  Host validation: DISABLED (--allow-any-host)");
    } else if http_config.open_all_interfaces_bind() {
        eprintln!(
            "  Host validation: DISABLED because --host is an all-interfaces bind without --allowed-host; /mcp remains Bearer-auth gated"
        );
    } else {
        eprintln!(
            "  Host validation: allowed Host headers: {}",
            allowed_hosts.join(", ")
        );
    }
    eprintln!("  Auth: Bearer required on /mcp (source: {auth_source_label})");

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
    )
    .await
    .map_err(|e| anyhow::anyhow!("MCP HTTP server error: {e}"))
}

async fn hybrid_http_app(
    http_config: McpHttpConfig,
    auth_config: AuthConfig,
    mcp_app: axum::Router,
    aicx_home: std::path::PathBuf,
) -> anyhow::Result<axum::Router> {
    let (cors, explicit) = crate::dashboard_server::policy_for_hybrid_bind(http_config.host);
    crate::dashboard_server::validate_dashboard_host_policy(
        http_config.host,
        &cors,
        explicit,
        &auth_config,
    )?;
    let dashboard = crate::dashboard_server::DashboardServerConfig {
        aicx_home: aicx_home.clone(),
        scope: crate::dashboard::DashboardScope::default(),
        title: "AICX".to_string(),
        preview_chars: crate::result_format::RESULT_BODY_PREVIEW_CHARS,
        artifact_path: aicx_home.join("aicx-dashboard.html"),
        cors_policy: cors,
        host: http_config.host,
        port: http_config.port,
        auth: auth_config,
        allow_no_origin: false,
    };
    let dashboard = crate::dashboard_server::dashboard_router_deferred(dashboard, false).await?;
    Ok(dashboard.merge(mcp_app))
}

fn validate_http_auth_policy(
    host: std::net::IpAddr,
    auth_config: &AuthConfig,
) -> anyhow::Result<()> {
    if auth_config.is_enforced() {
        return Ok(());
    }

    anyhow::bail!(
        "Refusing to bind MCP HTTP without auth on {host}. \
         Configure AICX_HOME/auth-token or provide --auth-token / AICX_HTTP_AUTH_TOKEN."
    );
}

async fn mcp_health() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "ok": true,
        "service": "aicx-mcp",
        "version": crate::BUILD_VERSION,
    }))
}

/// Legacy compatibility wrapper for callers that still use the old `run_sse` name.
pub async fn run_sse(port: u16, auth_config: AuthConfig) -> anyhow::Result<()> {
    run_http(port, auth_config).await
}

/// Run the selected MCP transport. Stdio bypasses HTTP auth (no network surface).
pub async fn run_transport(
    transport: McpTransport,
    http_config: McpHttpConfig,
    auth_config: AuthConfig,
) -> anyhow::Result<()> {
    run_transport_with_lifecycle(
        transport,
        http_config,
        auth_config,
        McpLifecycleConfig::default(),
    )
    .await
}

/// Run the selected MCP transport with explicit lifecycle configuration.
pub async fn run_transport_with_lifecycle(
    transport: McpTransport,
    http_config: McpHttpConfig,
    auth_config: AuthConfig,
    lifecycle: McpLifecycleConfig,
) -> anyhow::Result<()> {
    match transport {
        McpTransport::Stdio => run_stdio_with_lifecycle(lifecycle).await,
        McpTransport::Http => {
            run_http_config_with_lifecycle(http_config, auth_config, lifecycle).await
        }
    }
}

/// Parse a date filter string into (optional_low, optional_high) bounds.
///
/// Accepted formats:
/// - `2026-03-28` → exact day
/// - `2026-03-20..2026-03-28` → inclusive range
/// - `2026-03-20..` → open-ended (from date onward)
/// - `..2026-03-28` → open-ended (up to date)
fn parse_date_filter_mcp(date: &str) -> (Option<String>, Option<String>) {
    if let Some((lo, hi)) = date.split_once("..") {
        let lo = if lo.is_empty() {
            None
        } else {
            Some(lo.to_string())
        };
        let hi = if hi.is_empty() {
            None
        } else {
            Some(hi.to_string())
        };
        (lo, hi)
    } else {
        (Some(date.to_string()), Some(date.to_string()))
    }
}

// `inject_filter_pushdown_diagnostic` extracted to `aicx::search_engine`
// — shared with the CLI path in `src/main.rs` (gemini-code-assist
// review on PR #9: DRY).

fn validate_score_filter(score: Option<u8>) -> Result<Option<u8>, McpError> {
    match score {
        Some(score) if score > MAX_SCORE_FILTER => Err(McpError::invalid_params(
            format!("score must be between 0 and {MAX_SCORE_FILTER}"),
            None,
        )),
        _ => Ok(score),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AicxMcpServer, AicxSessionManager, AicxSessionManagerError, MAX_SCORE_FILTER,
        MCP_AUTO_REFRESH_HOURS, MCP_AUTO_REFRESH_INTERVAL, MCP_EMBEDDER_NEGATIVE_TTL,
        MCP_SESSION_IDLE_TTL, MCP_SESSION_MAX_SESSIONS, MCP_SESSION_SWEEP_INTERVAL, McpHttpConfig,
        McpIdleMemoryManager, McpLifecycleConfig, McpSemanticFallbackNotice, McpTransport,
        RankItem, RankResponse, SearchParams, SteerResponse, background_refresh_args,
        build_mcp_semantic_filters, configured_mcp_session_manager,
        inject_mcp_filter_pushdown_payload, inject_mcp_semantic_fallback_payload,
        parse_date_filter_mcp, parse_project_match, resolve_mcp_projects,
        spawn_mcp_session_cleanup, validate_experimental_auto_refresh, validate_http_auth_policy,
        validate_score_filter, validate_string_len,
    };

    use crate::auth::{AuthConfig, AuthSource};
    use crate::oracle::OracleStatus;
    use clap::ValueEnum as _;
    use rmcp::transport::streamable_http_server::session::SessionManager as _;
    use std::{
        fs,
        net::{IpAddr, Ipv4Addr},
        path::PathBuf,
        sync::Arc,
        time::{Duration, Instant, SystemTime, UNIX_EPOCH},
    };

    #[test]
    fn experimental_auto_refresh_is_http_only() {
        assert_eq!(
            validate_experimental_auto_refresh(true, true),
            Ok(()),
            "the long-lived HTTP service is the only place the embedded writer may be requested"
        );
        assert_eq!(
            validate_experimental_auto_refresh(false, true),
            Err("--experimental-auto-refresh requires --transport http"),
            "an ephemeral stdio server must never take embedded writer ownership"
        );
        assert_eq!(
            validate_experimental_auto_refresh(true, false),
            Ok(()),
            "without the opt-in every transport stays reader-only"
        );
        assert_eq!(validate_experimental_auto_refresh(false, false), Ok(()));
    }

    #[test]
    fn lifecycle_defaults_to_reader_only() {
        let lifecycle = McpLifecycleConfig::default();
        assert_eq!(
            lifecycle.auto_refresh_interval, None,
            "default MCP lifecycle must never own periodic index maintenance"
        );
        assert_eq!(lifecycle.auto_refresh_hours, MCP_AUTO_REFRESH_HOURS);
    }

    #[test]
    fn explicit_lifecycle_can_still_request_embedded_refresh() {
        let lifecycle = McpLifecycleConfig {
            auto_refresh_interval: Some(MCP_AUTO_REFRESH_INTERVAL),
            ..McpLifecycleConfig::default()
        };
        assert_eq!(
            lifecycle.auto_refresh_interval,
            Some(MCP_AUTO_REFRESH_INTERVAL)
        );
    }

    fn project_store_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "aicx-mcp-project-resolver-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos()
        ))
    }

    #[test]
    fn mcp_project_resolution_fails_closed_with_structured_candidates() {
        let root = project_store_root("ambiguous");
        for slug in ["A/vista", "B/vista", "B/vista-portal"] {
            fs::create_dir_all(root.join("store").join(slug)).expect("create project bucket");
        }

        let error = resolve_mcp_projects(
            &root,
            &["vista".to_string()],
            crate::legacy_archive::ProjectMatchMode::Exact,
            false,
        )
        .expect_err("MCP must reject ambiguous bare project");
        let data = error.data.expect("structured invalid_params data");
        assert_eq!(data["error"], "ambiguous_project");
        assert_eq!(data["filter"], "vista");
        assert_eq!(
            data["candidates"],
            serde_json::json!(["A/vista", "B/vista"])
        );

        fs::remove_dir_all(root).expect("remove MCP resolver fixture");
    }

    #[test]
    fn mcp_project_resolution_has_explicit_fuzzy_mode() {
        let root = project_store_root("fuzzy");
        for slug in ["B/vista", "B/vista-portal"] {
            fs::create_dir_all(root.join("store").join(slug)).expect("create project bucket");
        }

        let exact = resolve_mcp_projects(
            &root,
            &["vista".to_string()],
            parse_project_match(None).unwrap(),
            false,
        )
        .expect("default exact mode");
        assert_eq!(exact.selected, ["B/vista"]);
        let fuzzy = resolve_mcp_projects(
            &root,
            &["vista".to_string()],
            parse_project_match(Some("fuzzy")).unwrap(),
            false,
        )
        .expect("explicit fuzzy mode");
        assert_eq!(fuzzy.selected, ["B/vista", "B/vista-portal"]);

        fs::remove_dir_all(root).expect("remove MCP resolver fixture");
    }

    fn minimal_search_params() -> SearchParams {
        SearchParams {
            query: "dashboard".to_string(),
            limit: 10,
            project: None,
            projects: None,
            project_match: None,
            score: None,
            hours: None,
            agent: None,
            date: None,
            since: None,
            until: None,
            sort: None,
            frame_kind: None,
            kind: None,
            evidence: false,
            slim: true,
            verbose: false,
            strict_semantic: false,
            deep: Some(false),
            rerank: None,
            decide: None,
        }
    }

    #[tokio::test]
    async fn honest_count_mcp_refuses_frame_filter_before_index_or_embedder_checks() {
        use crate::parser::FrameKind;
        use rmcp::handler::server::wrapper::Parameters;

        let server = AicxMcpServer::new();
        server.mark_embedder_unavailable(Instant::now(), MCP_EMBEDDER_NEGATIVE_TTL);
        for kind in [
            FrameKind::UserMsg,
            FrameKind::AgentReply,
            FrameKind::InternalThought,
            FrameKind::ToolCall,
            FrameKind::SystemNote,
        ] {
            let mut params = minimal_search_params();
            params.frame_kind = Some(kind);
            let err = server
                .search(Parameters(params))
                .await
                .expect_err("unsupported filter");
            let data = err.data.expect("typed refusal payload");
            assert_eq!(data["kind"], "unsupported_frame_kind");
            assert_eq!(data["indexed_granularity"], "conversation");
            assert_eq!(data["requested_frame_kind"], kind.as_str());
            let reason = data["reason"].as_str().unwrap();
            assert!(reason.contains("conversation"), "{reason}");
            assert!(reason.contains(kind.as_str()), "{reason}");
            assert!(!data["recommendation"].as_str().unwrap().is_empty());
            assert!(data.get("completeness").is_none());
        }
    }

    fn fixed_utc_now() -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::parse_from_rfc3339("2026-05-24T12:00:00Z")
            .expect("fixed timestamp")
            .with_timezone(&chrono::Utc)
    }

    #[test]
    fn background_refresh_args_use_all_and_quiet_stdout() {
        assert_eq!(
            background_refresh_args(24, None),
            vec![
                "all".to_string(),
                "-H".to_string(),
                "24".to_string(),
                "--emit".to_string(),
                "none".to_string(),
            ]
        );
    }

    #[test]
    fn parse_date_filter_mcp_exact_day() {
        let (lo, hi) = parse_date_filter_mcp("2026-03-28");
        assert_eq!(lo.as_deref(), Some("2026-03-28"));
        assert_eq!(hi.as_deref(), Some("2026-03-28"));
    }

    #[test]
    fn parse_date_filter_mcp_range() {
        let (lo, hi) = parse_date_filter_mcp("2026-03-20..2026-03-28");
        assert_eq!(lo.as_deref(), Some("2026-03-20"));
        assert_eq!(hi.as_deref(), Some("2026-03-28"));
    }

    #[test]
    fn parse_date_filter_mcp_open_ended() {
        let (lo, hi) = parse_date_filter_mcp("2026-03-20..");
        assert_eq!(lo.as_deref(), Some("2026-03-20"));
        assert!(hi.is_none());

        let (lo, hi) = parse_date_filter_mcp("..2026-03-28");
        assert!(lo.is_none());
        assert_eq!(hi.as_deref(), Some("2026-03-28"));
    }

    #[test]
    fn background_refresh_args_include_project_filter() {
        assert_eq!(
            background_refresh_args(72, Some("ai-contexters")),
            vec![
                "all".to_string(),
                "-H".to_string(),
                "72".to_string(),
                "--emit".to_string(),
                "none".to_string(),
                "-p".to_string(),
                "ai-contexters".to_string(),
            ]
        );
    }

    #[test]
    fn rank_response_serializes_as_compact_json() {
        let json = serde_json::to_string(&RankResponse {
            project: "vetcoders/ai-contexters".to_string(),
            hours: 72,
            strict: true,
            results: 1,
            items: vec![RankItem {
                file: "chunk.md".to_string(),
                project: "vetcoders/ai-contexters".to_string(),
                date: "2026-03-31".to_string(),
                timestamp: Some("2026-03-31T10:00:00Z".to_string()),
                kind: "reports".to_string(),
                agent: "codex".to_string(),
                score: 8,
                label: "HIGH".to_string(),
                signal: 14,
                noise: 2,
                total: 20,
                density: "70%".to_string(),
            }],
        })
        .expect("rank response should serialize");

        assert!(!json.contains('\n'));

        let payload: serde_json::Value =
            serde_json::from_str(&json).expect("rank JSON should parse");
        assert_eq!(payload["results"], 1);
        assert_eq!(payload["items"][0]["score"], 8);
        assert_eq!(payload["items"][0]["label"], "HIGH");
    }

    #[test]
    fn steer_response_serializes_as_compact_json() {
        let json = serde_json::to_string(&SteerResponse {
            oracle_status: OracleStatus::metadata_steer(std::path::Path::new("/tmp"), 1, 1, true),
            results: 1,
            items: vec![serde_json::json!({
                "path": "/tmp/chunk.md",
                "project": "vetcoders/ai-contexters",
                "agent": "codex",
                "kind": "reports",
            })],
        })
        .expect("steer response should serialize");

        assert!(!json.contains('\n'));

        let payload: serde_json::Value =
            serde_json::from_str(&json).expect("steer JSON should parse");
        assert_eq!(payload["results"], 1);
        assert_eq!(payload["oracle_status"]["backend"], "steer_metadata");
        assert_eq!(payload["oracle_status"]["index_kind"], "metadata_steer");
        assert_eq!(payload["oracle_status"]["loctree_scope_safe"], true);
        assert_eq!(payload["items"][0]["path"], "/tmp/chunk.md");
        assert_eq!(payload["items"][0]["agent"], "codex");
    }

    #[test]
    fn steer_response_with_nan_score_serializes_without_panic() {
        let json = serde_json::to_string(&SteerResponse {
            oracle_status: OracleStatus::metadata_steer(std::path::Path::new("/tmp"), 1, 1, true),
            results: 1,
            items: vec![serde_json::json!({
                "path": "/tmp/chunk.md",
                "score": f32::NAN,
            })],
        })
        .expect("serde_json normalizes non-finite Value numbers instead of panicking");

        let payload: serde_json::Value =
            serde_json::from_str(&json).expect("steer JSON should parse");
        assert!(payload["items"][0]["score"].is_null());
    }

    #[test]
    fn search_params_roundtrip_include_new_optional_filters() {
        let params: SearchParams =
            serde_json::from_str(r#"{"query":"dashboard"}"#).expect("search params should parse");
        assert_eq!(
            params.limit, 10,
            "MCP search default limit must match CLI `aicx search` (10)"
        );
        assert!(params.project.is_none());
        assert!(params.score.is_none());
        assert!(params.hours.is_none());
        assert!(params.date.is_none());
        assert!(!params.evidence);
        assert!(!params.strict_semantic);
    }

    #[test]
    fn search_params_roundtrip_accepts_evidence_mode() {
        let params: SearchParams = serde_json::from_str(r#"{"query":"dashboard","evidence":true}"#)
            .expect("search params should parse evidence mode");

        assert!(params.evidence);
    }

    #[test]
    fn search_params_can_opt_back_into_strict_semantic() {
        let params: SearchParams =
            serde_json::from_str(r#"{"query":"dashboard","strict_semantic":true}"#)
                .expect("search params should parse");
        assert!(params.strict_semantic);
    }

    #[test]
    fn mcp_deep_is_explicit_and_reaches_retrieval_filters() {
        let ordinary: SearchParams =
            serde_json::from_str(r#"{"query":"checkpoint","deep":false}"#).unwrap();
        assert!(
            !build_mcp_semantic_filters(&ordinary, None, fixed_utc_now())
                .post_filters
                .deep
        );
        let deep: SearchParams =
            serde_json::from_str(r#"{"query":"checkpoint","deep":true}"#).unwrap();
        assert!(
            build_mcp_semantic_filters(&deep, None, fixed_utc_now())
                .post_filters
                .deep
        );
    }

    #[test]
    fn mcp_search_filter_build_uses_hours_when_no_date_bounds_exist() {
        let mut params = minimal_search_params();
        params.hours = Some(48);

        let built = build_mcp_semantic_filters(&params, None, fixed_utc_now());

        assert_eq!(
            built.post_filters.hours_cutoff.as_deref(),
            Some("2026-05-22")
        );
        assert!(built.post_filters.date_lo.is_none());
        assert!(built.post_filters.date_hi.is_none());
    }

    #[test]
    fn mcp_search_filter_build_date_range_wins_over_hours() {
        let mut params = minimal_search_params();
        params.hours = Some(168);
        params.date = Some("2026-03-20..2026-03-28".to_string());
        params.agent = Some("codex".to_string());

        let built = build_mcp_semantic_filters(&params, Some(80), fixed_utc_now());

        assert_eq!(built.post_filters.date_lo.as_deref(), Some("2026-03-20"));
        assert_eq!(built.post_filters.date_hi.as_deref(), Some("2026-03-28"));
        assert!(built.post_filters.hours_cutoff.is_none());
        assert_eq!(built.post_filters.agent.as_deref(), Some("codex"));
        assert_eq!(built.post_filters.score_min, Some(80));
    }

    #[test]
    fn mcp_search_filter_build_until_bound_wins_over_hours() {
        let mut params = minimal_search_params();
        params.hours = Some(168);
        params.until = Some("2026-05-20".to_string());

        let built = build_mcp_semantic_filters(&params, None, fixed_utc_now());

        assert!(built.post_filters.date_lo.is_none());
        assert_eq!(built.post_filters.date_hi.as_deref(), Some("2026-05-20"));
        assert!(built.post_filters.hours_cutoff.is_none());
    }

    #[test]
    fn mcp_search_payload_includes_filter_pushdown_diagnostic() {
        let diagnostic = crate::search_engine::FilterPushdownDiagnostic {
            kind: "filter_yielded_partial",
            examined: 50,
            matched: 2,
            requested_limit: 10,
            examined_cap_ratio: 10,
        };

        let payload = inject_mcp_filter_pushdown_payload(
            r#"{"oracle_status":{"backend":"hybrid_rrf"},"results":2,"items":[]}"#,
            Some(&diagnostic),
        )
        .expect("diagnostic payload should inject");
        let json: serde_json::Value =
            serde_json::from_str(&payload).expect("payload should stay valid JSON");

        assert_eq!(json["results"], 2);
        assert_eq!(json["filter_pushdown"]["kind"], "filter_yielded_partial");
        assert_eq!(json["filter_pushdown"]["examined"], 50);
        assert_eq!(json["filter_pushdown"]["matched"], 2);
        assert_eq!(json["filter_pushdown"]["requested_limit"], 10);
        assert_eq!(json["filter_pushdown"]["examined_cap_ratio"], 10);
    }

    #[test]
    fn mcp_search_payload_includes_semantic_fallback_diagnostic() {
        let fallback = McpSemanticFallbackNotice {
            kind: "index_not_built".to_string(),
            reason: "index missing".to_string(),
            recommendation: "run `aicx index`".to_string(),
        };

        let payload = inject_mcp_semantic_fallback_payload(
            r#"{"oracle_status":{"backend":"filesystem_fuzzy"},"results":0,"items":[]}"#,
            &fallback,
        )
        .expect("fallback payload should inject");
        let json: serde_json::Value =
            serde_json::from_str(&payload).expect("payload should stay valid JSON");

        assert_eq!(json["results"], 0);
        assert_eq!(json["semantic_fallback"]["used"], true);
        assert_eq!(json["semantic_fallback"]["backend"], "filesystem_fuzzy");
        assert_eq!(json["semantic_fallback"]["kind"], "index_not_built");
        assert_eq!(json["semantic_fallback"]["reason"], "index missing");
        assert_eq!(
            json["semantic_fallback"]["recommendation"],
            "run `aicx index`"
        );
    }

    #[test]
    fn mcp_search_payload_invalid_json_maps_to_internal_error() {
        let diagnostic = crate::search_engine::FilterPushdownDiagnostic {
            kind: "filter_yielded_partial",
            examined: 50,
            matched: 2,
            requested_limit: 10,
            examined_cap_ratio: 10,
        };

        let err = inject_mcp_filter_pushdown_payload("{not json", Some(&diagnostic))
            .expect_err("invalid rendered JSON should map to MCP internal error");

        assert_eq!(err.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
        assert!(
            err.message.contains("Inject filter_pushdown JSON"),
            "unexpected error message: {}",
            err.message
        );
        assert!(err.data.is_none());
    }

    #[test]
    fn string_len_validation_rejects_oversized_fields() {
        let err = validate_string_len(Some("abcd"), 3, "query")
            .expect_err("oversized field should be rejected");

        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
        assert!(
            err.message
                .contains("Field 'query' exceeds max length 3 bytes"),
            "unexpected error message: {}",
            err.message
        );
        assert!(err.data.is_none());
    }

    #[test]
    fn score_filter_rejects_values_above_max() {
        let err = validate_score_filter(Some(MAX_SCORE_FILTER + 1))
            .expect_err("score above 100 should be rejected");
        assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    }

    #[test]
    fn mcp_tool_surface_lists_all_handlers() {
        // F-P3-18: any new #[tool] handler MUST add itself to MCP_TOOL_SURFACE
        // so the startup audit log includes it. This test fails when a new
        // tool is added without updating the surface list.
        let expected = [
            "aicx_search",
            "aicx_read",
            "aicx_rank",
            "aicx_steer",
            "aicx_intents",
            "aicx_index_status",
            "aicx_sessions",
            "aicx_session",
            "aicx_continuity",
        ];
        assert_eq!(
            super::MCP_TOOL_SURFACE.len(),
            expected.len(),
            "MCP_TOOL_SURFACE drifted from expected handler set: {:?} vs {expected:?}",
            super::MCP_TOOL_SURFACE
        );
        for name in expected {
            assert!(
                super::MCP_TOOL_SURFACE.contains(&name),
                "MCP_TOOL_SURFACE missing handler `{name}`"
            );
        }
    }

    #[test]
    fn aicx_intents_json_payload_carries_claim_honesty_and_completeness() {
        // B2: the `aicx_intents` JSON branch serializes through
        // `intents::format_intents_oracle_json`; this locks the exact payload
        // the MCP tool returns so every consumer sees the honesty frame —
        // historical claims at session close, not verified by aicx.
        let records = vec![crate::intents::IntentRecord {
            provenance: None,
            kind: crate::intents::IntentKind::Intent,
            summary: "expose honesty frame over MCP".to_string(),
            context: None,
            evidence: vec![],
            project: "Loctree/aicx".to_string(),
            agent: "claude".to_string(),
            date: "2026-07-02".to_string(),
            timestamp: None,
            session_id: "sess-mcp-b2".to_string(),
            count: None,
            first_chunk: None,
            last_chunk: None,
            source_chunk: "/tmp/aicx/mcp-b2.md".to_string(),
            source: None,
            honesty: crate::oracle::ClaimHonesty::canonical(),
        }];
        let oracle_status = crate::oracle::OracleStatus::canonical_corpus_scan(
            std::path::Path::new("/tmp/aicx"),
            1,
            1,
            true,
        );

        let stats = crate::intents::IntentExtractionStats {
            scanned_count: 3,
            candidate_count: 3,
            source_paths_verified: true,
            source_errors: 0,
            candidate_cap: 5_000,
            dropped_candidates: 2,
            dropped_task_events: 0,
            matched_project_buckets: vec![
                "one/aicx".to_string(),
                "two/aicx".to_string(),
                "three/aicx".to_string(),
            ],
            identity_source: crate::intents::PERSISTED_IDENTITY_SOURCE.to_string(),
            path_heuristic_records: 0,
            live_sessions: 0,
            legacy_scope_unproven: 0,
            mixed_scope_sessions: 0,
            unplaced_frames: 0,
        };
        let completeness = stats.completeness(Some(1), 3).with_project_scope(
            "exact",
            vec!["two/aicx".to_string()],
            vec!["two/aicx".to_string()],
        );
        let body = crate::intents::format_intents_oracle_json_with_completeness(
            &records,
            oracle_status,
            completeness,
        )
        .expect("serialize intents payload");
        let payload: serde_json::Value =
            serde_json::from_str(&body).expect("intents payload parses");

        // Envelope-level frame is always present with canonical values.
        assert_eq!(payload["claim_honesty"]["claim_scope"], "session_close");
        assert_eq!(payload["claim_honesty"]["freshness_contract"], "historical");
        assert_eq!(
            payload["claim_honesty"]["verification_state"],
            "not_verified_by_aicx"
        );
        // Record-level flat keys surface when the source card sidecar has them.
        assert_eq!(payload["items"][0]["claim_scope"], "session_close");
        assert_eq!(
            payload["items"][0]["verification_state"],
            "not_verified_by_aicx"
        );
        assert_eq!(payload["completeness"]["complete"], false);
        assert_eq!(payload["completeness"]["candidate_cap_reached"], true);
        assert_eq!(payload["completeness"]["dropped_candidates"], 2);
        assert_eq!(
            payload["completeness"]["matched_project_buckets"],
            serde_json::json!(["one/aicx", "two/aicx", "three/aicx"])
        );
        assert!(
            payload["completeness"]
                .as_object()
                .is_some_and(|value| !value.contains_key("skipped_project_buckets"))
        );
        assert_eq!(
            payload["completeness"]["warnings"],
            serde_json::json!([
                "candidate cap of 5000 reached; 2 candidate(s) and 0 task event(s) dropped"
            ])
        );
        assert_eq!(payload["completeness"]["limit_saturated"], true);
        assert_eq!(
            payload["completeness"]["identity_source"],
            crate::intents::PERSISTED_IDENTITY_SOURCE
        );
        assert_eq!(payload["completeness"]["scope"]["match_mode"], "exact");
        assert_eq!(
            payload["completeness"]["scope"]["selected"],
            serde_json::json!(["two/aicx"])
        );
        assert_eq!(
            payload["completeness"]["scope"]["candidates"],
            serde_json::json!(["two/aicx"])
        );
    }

    #[test]
    fn embedder_negative_ttl_is_five_minutes() {
        // D-6: production TTL is five minutes; a regression to the test-only
        // 30s value would let a flapping endpoint retry-storm an unhealthy
        // embedder six times faster than intended.
        assert_eq!(MCP_EMBEDDER_NEGATIVE_TTL, Duration::from_secs(5 * 60));
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn invalid_embedding_input_does_not_poison_mcp_backend_health() {
        use aicx_embeddings::EmbeddingInputError;
        let server = AicxMcpServer::new();
        for input in [
            EmbeddingInputError::TokenLimit {
                actual: 513,
                limit: 512,
            },
            EmbeddingInputError::ByteLimit {
                actual: 32769,
                limit: 32768,
            },
            EmbeddingInputError::Empty,
            EmbeddingInputError::Nul,
            EmbeddingInputError::NoTokens,
        ] {
            let error = crate::search_engine::query_embedding_failure(
                anyhow::Error::new(input).context("GGUF embed input rejected"),
            );
            assert_eq!(error.kind(), "invalid_query");
            server.note_semantic_failure(&error);
            assert!(
                server
                    .embedder_negative_cache_remaining(Instant::now())
                    .is_none()
            );
            let response = super::mcp_semantic_unavailable_error(
                &McpSemanticFallbackNotice::from_error(&error),
            );
            assert_eq!(response.code.0, -32602);
            assert_eq!(response.data.unwrap()["kind"], "invalid_query");
        }
        let outage =
            crate::search_engine::query_embedding_failure(anyhow::anyhow!("endpoint disconnected"));
        server.note_semantic_failure(&outage);
        assert!(
            server
                .embedder_negative_cache_remaining(Instant::now())
                .is_some()
        );
    }

    #[test]
    fn mark_embedder_unavailable_arms_cache() {
        // D-6: mark + check cycle works end-to-end without external state.
        let server = AicxMcpServer::new();
        let now = Instant::now();
        assert!(server.embedder_negative_cache_remaining(now).is_none());
        server.mark_embedder_unavailable(now, Duration::from_secs(120));
        let remaining = server
            .embedder_negative_cache_remaining(now)
            .expect("cache should be armed after mark");
        assert!(remaining.as_secs() >= 119 && remaining.as_secs() <= 120);
        // After TTL elapsed, cache lazily clears.
        assert!(
            server
                .embedder_negative_cache_remaining(now + Duration::from_secs(121))
                .is_none()
        );
    }

    #[test]
    fn embedder_negative_cache_expires_by_ttl() {
        let server = AicxMcpServer::new();
        let now = Instant::now();
        server.mark_embedder_unavailable(now, MCP_EMBEDDER_NEGATIVE_TTL);

        let remaining = server
            .embedder_negative_cache_remaining(now + Duration::from_secs(10))
            .expect("cache should still be active");
        assert!(remaining.as_secs() >= MCP_EMBEDDER_NEGATIVE_TTL.as_secs() - 11);

        assert!(
            server
                .embedder_negative_cache_remaining(
                    now + MCP_EMBEDDER_NEGATIVE_TTL + Duration::from_secs(1)
                )
                .is_none()
        );
    }

    #[test]
    fn idle_memory_drop_waits_for_request_completion_and_rearms() {
        let manager = McpIdleMemoryManager::new(Duration::from_millis(10));
        let started = Instant::now();
        manager.begin_request_at(started);

        assert!(
            manager
                .reclaim_if_idle_at(started + Duration::from_secs(1))
                .is_none(),
            "active requests must never be reclaimed, even past the threshold"
        );

        let finished = started + Duration::from_secs(2);
        manager.finish_request_at(finished);
        assert!(
            manager
                .reclaim_if_idle_at(finished + Duration::from_millis(9))
                .is_none()
        );
        let first_drop = manager
            .reclaim_if_idle_at(finished + Duration::from_millis(11))
            .expect("idle state should be reclaimed after the configured threshold");
        assert_eq!(first_drop.idle_for, Duration::from_millis(11));
        {
            let state = manager.state_guard();
            assert_eq!(state.active_requests, 0);
            assert!(state.reclaimed_since_last_request);
            assert_eq!(state.reclaim_count, 1);
        }
        assert!(
            manager
                .reclaim_if_idle_at(finished + Duration::from_secs(1))
                .is_none(),
            "one idle period must trigger only one reclaim pass"
        );

        let second_request = finished + Duration::from_secs(2);
        manager.begin_request_at(second_request);
        manager.finish_request_at(second_request);
        manager
            .reclaim_if_idle_at(second_request + Duration::from_millis(11))
            .expect("a new request should re-arm idle reclamation");
        let state = manager.state_guard();
        assert_eq!(state.reclaim_count, 2);
    }

    #[test]
    fn test_mcp_session_manager_configures_idle_ttl_and_cap() {
        let manager = configured_mcp_session_manager();

        assert_eq!(
            manager.inner.session_config.keep_alive,
            Some(MCP_SESSION_IDLE_TTL)
        );
        assert_eq!(manager.max_sessions, MCP_SESSION_MAX_SESSIONS);
        assert_eq!(MCP_SESSION_SWEEP_INTERVAL, Duration::from_secs(60));
    }

    #[test]
    fn test_mcp_http_config_allows_explicit_non_loopback_host() {
        let host = std::net::IpAddr::from([100u8, 75, 30, 90]);
        let config = McpHttpConfig::new(host, 8044);
        let allowed = config.allowed_hosts_for_rmcp();

        assert!(allowed.iter().any(|allowed| allowed == "127.0.0.1"));
        assert!(allowed.iter().any(|allowed| allowed == "100.75.30.90"));
        assert!(!config.open_all_interfaces_bind());
    }

    #[test]
    fn test_mcp_http_config_disables_host_guard_for_all_interfaces_bind() {
        let host = std::net::IpAddr::from([0u8, 0, 0, 0]);
        let config = McpHttpConfig::new(host, 8044);

        assert!(
            config.open_all_interfaces_bind(),
            "0.0.0.0 without --allowed-host needs to accept real interface Host headers such as Tailscale IPs"
        );

        let mut with_list = McpHttpConfig::new(host, 8044);
        with_list.allowed_hosts = vec!["mcp.example.internal".to_string()];
        assert!(
            !with_list.open_all_interfaces_bind(),
            "an explicit --allowed-host list re-enables strict Host validation"
        );
    }

    #[test]
    fn test_mcp_http_policy_allows_loopback_without_auth() {
        let host = std::net::IpAddr::from([127u8, 0, 0, 1]);
        assert!(validate_http_auth_policy(host, &AuthConfig::disabled()).is_err());
        let auth = AuthConfig {
            token: Some("loopback-token".to_string()),
            source: AuthSource::Cli,
        };
        assert!(validate_http_auth_policy(host, &auth).is_ok());
    }

    #[test]
    fn test_mcp_http_policy_refuses_non_loopback_without_auth() {
        for host in [
            std::net::IpAddr::from([100u8, 75, 30, 90]),
            std::net::IpAddr::from([0u8, 0, 0, 0]),
        ] {
            let err = validate_http_auth_policy(host, &AuthConfig::disabled())
                .expect_err("non-loopback no-auth bind must fail closed");
            assert!(
                err.to_string()
                    .contains("Refusing to bind MCP HTTP without auth"),
                "unexpected error: {err:#}"
            );
        }
    }

    #[test]
    fn test_mcp_http_policy_allows_non_loopback_with_auth_token() {
        let host = std::net::IpAddr::from([100u8, 75, 30, 90]);
        let auth = AuthConfig {
            token: Some("tailnet-token".to_string()),
            source: AuthSource::Cli,
        };
        assert!(validate_http_auth_policy(host, &auth).is_ok());
    }

    #[test]
    fn test_mcp_session_count_capped() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let manager = AicxSessionManager::new(Duration::from_secs(30), 1);
            let (_id, _transport) = manager.create_session().await.expect("first session");
            let err = match manager.create_session().await {
                Ok(_) => panic!("second session must exceed cap"),
                Err(err) => err,
            };

            assert!(matches!(
                err,
                AicxSessionManagerError::SessionLimitExceeded(1)
            ));
        });
    }

    #[test]
    fn test_mcp_session_idle_ttl_cleans_up() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let manager = AicxSessionManager::new(Duration::from_millis(10), 1000);
            let (id, _transport) = manager.create_session().await.expect("create session");
            assert_eq!(manager.session_count().await, 1);

            let closed = manager
                .sweep_idle_sessions_at(Instant::now() + Duration::from_millis(11))
                .await
                .expect("sweep idle sessions");

            assert_eq!(closed, 1);
            assert_eq!(manager.session_count().await, 0);
            assert!(!manager.has_session(&id).await.expect("has_session"));
        });
    }

    #[test]
    fn test_mcp_session_cleanup_task_can_be_spawned() {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let manager = Arc::new(AicxSessionManager::new(Duration::from_millis(1), 1000));
            spawn_mcp_session_cleanup(manager, Duration::from_secs(60));
        });
    }

    #[test]
    fn mcp_transport_prefers_http_but_accepts_legacy_sse_alias() {
        let possible = McpTransport::value_variants()
            .iter()
            .map(|variant| {
                variant
                    .to_possible_value()
                    .expect("possible value")
                    .get_name()
                    .to_string()
            })
            .collect::<Vec<_>>();

        assert_eq!(possible, vec!["stdio".to_string(), "http".to_string()]);
        assert_eq!(McpTransport::from_str("http", true), Ok(McpTransport::Http));
        assert_eq!(McpTransport::from_str("sse", true), Ok(McpTransport::Http));
    }

    #[test]
    fn mcp_http_config_keeps_loopback_and_adds_remote_allowed_hosts() {
        let mut config = McpHttpConfig::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 9000);
        config.allowed_hosts = vec![
            "mcp.example.internal".to_string(),
            "127.0.0.1".to_string(),
            "mcp.example.internal".to_string(),
        ];

        assert_eq!(
            config.allowed_hosts_for_rmcp(),
            vec![
                "localhost".to_string(),
                "127.0.0.1".to_string(),
                "::1".to_string(),
                "0.0.0.0".to_string(),
                "mcp.example.internal".to_string(),
            ]
        );
    }

    #[test]
    fn hybrid_listener_serves_dashboard_and_keeps_remote_auth() {
        use tower::ServiceExt;

        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async {
            let home = std::env::temp_dir().join(format!("aicx-hybrid-{}", std::process::id()));
            let _ = fs::remove_dir_all(&home);
            fs::create_dir_all(&home).expect("home");
            let mcp = axum::Router::new().route("/mcp", axum::routing::get(|| async { "mcp" }));
            let app = super::hybrid_http_app(
                McpHttpConfig::localhost(8044),
                AuthConfig {
                    token: Some("hybrid-loopback-token".to_string()),
                    source: AuthSource::Cli,
                },
                mcp,
                home.clone(),
            )
            .await
            .expect("loopback hybrid router");
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), axum::http::StatusCode::OK);
            let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
                .await
                .unwrap();
            let html = String::from_utf8(bytes.to_vec()).unwrap();
            assert!(html.contains("id=\"ctx-onboarding\""));
            assert!(html.contains(">Save</button>"));
            assert!(html.contains("Type the phrases you actually use"));
            assert!(!html.contains("intent_phrases.toml"));

            let mut unauth_status = axum::http::Request::builder()
                .uri("/api/status")
                .body(axum::body::Body::empty())
                .unwrap();
            unauth_status
                .extensions_mut()
                .insert(axum::extract::connect_info::ConnectInfo(
                    std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
                ));
            let unauth_resp = app.clone().oneshot(unauth_status).await.unwrap();
            assert_eq!(unauth_resp.status(), axum::http::StatusCode::UNAUTHORIZED);

            let mut status_request = axum::http::Request::builder()
                .uri("/api/status")
                .header(
                    axum::http::header::AUTHORIZATION,
                    "Bearer hybrid-loopback-token",
                )
                .body(axum::body::Body::empty())
                .unwrap();
            status_request
                .extensions_mut()
                .insert(axum::extract::connect_info::ConnectInfo(
                    std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
                ));
            let status = app.oneshot(status_request).await.unwrap();
            assert_eq!(status.status(), axum::http::StatusCode::OK);
            let bytes = axum::body::to_bytes(status.into_body(), 64 * 1024)
                .await
                .unwrap();
            let status: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(status["scan_status"], "not_scanned");
            assert_eq!(status["build_count"], 0);
            assert!(status["stats"].is_null());

            let open_tailnet = super::hybrid_http_app(
                McpHttpConfig::new("100.82.232.70".parse().unwrap(), 8044),
                AuthConfig::disabled(),
                axum::Router::new(),
                home.clone(),
            )
            .await;
            assert!(
                open_tailnet.is_err(),
                "the Tailscale bind must not become an open dashboard"
            );

            let authed = super::hybrid_http_app(
                McpHttpConfig::new("100.82.232.70".parse().unwrap(), 8044),
                AuthConfig {
                    token: Some("secret".to_string()),
                    source: AuthSource::Cli,
                },
                axum::Router::new().route("/mcp", axum::routing::get(|| async { "mcp" })),
                home.clone(),
            )
            .await
            .expect("bearer-gated tailscale hybrid router");
            let mut api_request = axum::http::Request::builder()
                .uri("/api/status")
                .body(axum::body::Body::empty())
                .unwrap();
            api_request
                .extensions_mut()
                .insert(axum::extract::connect_info::ConnectInfo(
                    std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
                ));
            let api = authed.clone().oneshot(api_request).await.unwrap();
            assert_eq!(
                api.status(),
                axum::http::StatusCode::UNAUTHORIZED,
                "non-loopback /api stays bearer-gated"
            );
            let shell = authed
                .oneshot(
                    axum::http::Request::builder()
                        .uri("/")
                        .body(axum::body::Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(shell.status(), axum::http::StatusCode::OK);
            let _ = fs::remove_dir_all(&home);
        });
    }
}
