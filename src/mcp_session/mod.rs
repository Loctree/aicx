//! MCP session chain: list → show/extract → continuity.
//!
//! These functions are the library core behind `aicx_sessions`, `aicx_session`,
//! and `aicx_continuity`. The MCP router in `mcp.rs` stays a thin wrapper.
//! Discovery is live (operator home), project identity is exact and
//! fail-closed, and empty/ambiguous outcomes are numbered — never silent.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::Serialize;
use serde_json::{Value, json};

use crate::extraction;
use crate::legacy_archive::{self, ProjectMatchMode, ProjectResolutionError};
use crate::session_catalog::AgentKind;
use crate::sessions::{self, SessionInfo};

mod show;

pub use show::{
    ConversationPayload, DEFAULT_SESSION_PAGE_CHARS, MAX_SESSION_PAGE_CHARS, MessageMapEntry,
    PREFIX_DIGEST_HEX_LEN, SessionShowPayload, ShowSessionRequest, show_session,
};

const DEFAULT_LIST_HOURS: u64 = 720;
const DEFAULT_LIST_LIMIT: usize = 20;
const DEFAULT_CONTINUITY_HOURS: u64 = 24;
const CONTINUITY_MODE: &str = "context_pack";
const CONTINUITY_BANNER: &str = "_Context pack only. Native provider attach is off unless the operator already supplied a session id._\n\n";

#[derive(Debug)]
pub enum SessionSurfaceError {
    InvalidParams { message: String, payload: Value },
    Internal { message: String },
}

impl std::fmt::Display for SessionSurfaceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidParams { message, .. } | Self::Internal { message } => {
                formatter.write_str(message)
            }
        }
    }
}

impl std::error::Error for SessionSurfaceError {}

impl SessionSurfaceError {
    pub(super) fn invalid(kind: &str, message: impl Into<String>, extra: Value) -> Self {
        let message = message.into();
        let mut payload = extra;
        if let Some(object) = payload.as_object_mut() {
            object.insert("ok".into(), json!(false));
            object.insert("error".into(), json!(kind));
        }
        Self::InvalidParams { message, payload }
    }

    pub fn into_mcp(self) -> rmcp::ErrorData {
        match self {
            Self::InvalidParams { message, payload } => {
                rmcp::ErrorData::invalid_params(message, Some(payload))
            }
            Self::Internal { message } => rmcp::ErrorData::internal_error(message, None),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionListItem {
    pub session_id: String,
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    pub live: bool,
    pub message_count: usize,
    pub user_message_count: usize,
    pub agent_message_count: usize,
    pub association: sessions::Association,
    pub temporal_confidence: sessions::TemporalConfidence,
    pub source_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionListPayload {
    pub ok: bool,
    pub empty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub empty_kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    pub projects: Vec<String>,
    pub scanned: usize,
    pub matched: usize,
    pub limit: usize,
    pub hours: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    pub sessions: Vec<SessionListItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ContinuityPayload {
    pub ok: bool,
    pub mode: &'static str,
    pub native_resume: bool,
    pub project: String,
    pub projects: Vec<String>,
    pub hours: u64,
    pub live_sessions: usize,
    pub markdown: String,
    pub warnings: Vec<String>,
}

pub struct ListSessionsRequest<'a> {
    pub user_home: &'a Path,
    pub aicx_home: &'a Path,
    pub project: Option<&'a str>,
    pub projects: &'a [String],
    pub project_match: ProjectMatchMode,
    pub agent: Option<&'a str>,
    pub hours: u64,
    pub since: Option<&'a str>,
    pub limit: usize,
}

pub struct ContinuityRequest<'a> {
    pub until: Option<chrono::DateTime<chrono::Utc>>,
    pub aicx_home: &'a Path,
    pub project: Option<&'a str>,
    pub projects: &'a [String],
    pub project_match: ProjectMatchMode,
    pub hours: u64,
    pub for_inject: bool,
    /// Operator override: distill mixed-workstream sessions into the pack.
    pub distill_mixed: bool,
}

pub fn default_list_hours() -> u64 {
    DEFAULT_LIST_HOURS
}

pub fn default_list_limit() -> usize {
    DEFAULT_LIST_LIMIT
}

pub fn default_continuity_hours() -> u64 {
    DEFAULT_CONTINUITY_HOURS
}

pub fn list_sessions(
    req: ListSessionsRequest<'_>,
) -> Result<SessionListPayload, SessionSurfaceError> {
    let agent = parse_optional_agent(req.agent)?;
    let filters = collect_project_filters(req.project, req.projects);
    let since_dt = lower_bound(req.hours, req.since)?;
    let modified_after = since_dt.map(datetime_to_system_time);
    let gate = crate::privacy_gate::PrivacyGate::load(req.aicx_home, req.user_home)
        .map_err(privacy_policy_error)?;
    let mut discovered = sessions::discover_sessions_at(
        req.user_home,
        modified_after,
        None,
        agent.map(AgentKind::as_str),
    );
    discovered.retain(|session| gate.admits_session(session));
    let scanned = discovered.len();
    let project_lookup = crate::catalog::CanonicalSessionProjectLookup::load(req.aicx_home);
    let filters_to_apply = resolve_visible_session_projects(
        &filters,
        &discovered,
        req.aicx_home,
        req.project_match,
        &gate,
    )?;
    let live_paths = live_source_paths(req.aicx_home, req.user_home, since_dt);
    let mut selected = if filters_to_apply.is_empty() {
        discovered
    } else {
        discovered
            .into_iter()
            .filter(|session| {
                session_matches_project_at(session, &filters_to_apply, &project_lookup)
            })
            .collect()
    };
    selected = sessions::select_sessions(
        selected,
        None,
        agent.map(AgentKind::as_str),
        since_dt,
        req.limit,
    );
    let items: Vec<SessionListItem> = selected
        .into_iter()
        .map(|session| session_item(session, &live_paths))
        .collect();
    let matched = items.len();
    let (empty_kind, warning) = list_empty_signal(scanned, matched, !filters.is_empty());
    Ok(SessionListPayload {
        ok: true,
        empty: matched == 0,
        empty_kind,
        warning,
        project: req.project.map(str::to_string),
        projects: filters,
        scanned,
        matched,
        limit: req.limit,
        hours: req.hours,
        agent: req.agent.map(str::to_string),
        sessions: items,
    })
}

pub fn continuity_pack(
    req: ContinuityRequest<'_>,
) -> Result<ContinuityPayload, SessionSurfaceError> {
    continuity_pack_as(req, None)
}

/// The addressed variant preserves the unaddressed request API used by
/// in-process consumers while adding the CLI's cross-project bus view.
pub fn continuity_pack_as(
    req: ContinuityRequest<'_>,
    addressee: Option<&str>,
) -> Result<ContinuityPayload, SessionSurfaceError> {
    let filters = collect_project_filters(req.project, req.projects);
    if filters.is_empty() {
        return Err(SessionSurfaceError::invalid(
            "project_required",
            "aicx_continuity requires an exact project filter; MCP cannot infer the operator checkout",
            json!({
                "hint": "pass project=\"owner/repo\" or project=\"/repo\"",
            }),
        ));
    }
    let user_home =
        crate::source_path::discovery_home().unwrap_or_else(|| req.aicx_home.to_path_buf());
    let gate = crate::privacy_gate::PrivacyGate::load(req.aicx_home, &user_home)
        .map_err(privacy_policy_error)?;
    let selected =
        resolve_visible_session_projects(&filters, &[], req.aicx_home, req.project_match, &gate)?;
    let pack = crate::continuity::build_pack_at(
        req.aicx_home,
        &selected,
        req.hours,
        req.distill_mixed,
        req.until.unwrap_or_else(chrono::Utc::now),
        Some(&gate),
    )
    .map_err(|error| SessionSurfaceError::Internal {
        message: format!("continuity pack: {error}"),
    })?;
    let mut markdown =
        crate::continuity::render_as_at(&pack, false, addressee, req.aicx_home, &user_home, &gate)
            .map_err(|error| SessionSurfaceError::Internal {
                message: format!("addressed speech: {error}"),
            })?;
    if let Some(idx) = markdown.find('\n') {
        markdown.insert(idx + 1, '\n');
        markdown.insert_str(idx + 2, CONTINUITY_BANNER);
    } else {
        markdown.push('\n');
        markdown.push_str(CONTINUITY_BANNER);
    }
    if req.for_inject {
        markdown = crate::continuity::bounded_inject(markdown);
    }
    let mut warnings = Vec::new();
    if pack.source_errors > 0 {
        warnings.push(format!("coverage: {} source errors", pack.source_errors));
    }
    if pack.dropped_candidates > 0 || pack.dropped_task_events > 0 {
        warnings.push(format!(
            "coverage: candidate budget dropped {} candidates and {} task events",
            pack.dropped_candidates, pack.dropped_task_events
        ));
    }
    if (!pack.mixed_scope.is_empty() && !pack.distilled_mixed) || !pack.unplaced_scope.is_empty() {
        warnings.push("coverage: mixed or unplaced scope was withheld; index readiness does not prove complete coverage".into());
    }
    if pack.distilled_mixed && !pack.mixed_scope.is_empty() {
        warnings.push(format!(
            "scope: {} mixed-workstream session(s) distilled on explicit request; their history may braid workstreams",
            pack.mixed_scope.len()
        ));
    }
    if pack
        .selection
        .iter()
        .any(|source| source.unknown_time_frames > 0)
    {
        warnings.push(
            if pack.hours == 0 {
                "coverage: undated history is retained only as unknown-time candidates"
            } else {
                "coverage: unknown conversation timestamps withheld"
            }
            .into(),
        );
    }
    if pack.live_sessions == 0 {
        warnings.push(format!(
            "continuity window {}h for {} produced 0 live sessions; empty NOW/PEERS is not proof of a quiet window",
            req.hours,
            selected.join(", ")
        ));
    }
    if pack.index_health.pending > 0 || pack.index_health.sessions_newer_than_chunks > 0 {
        warnings.push(format!(
            "index lag pending={} sessions_newer_than_chunks={}",
            pack.index_health.pending, pack.index_health.sessions_newer_than_chunks
        ));
    }
    Ok(ContinuityPayload {
        ok: true,
        mode: CONTINUITY_MODE,
        native_resume: false,
        project: selected.join(", "),
        projects: selected,
        hours: req.hours,
        live_sessions: pack.live_sessions,
        markdown,
        warnings,
    })
}

fn collect_project_filters(project: Option<&str>, projects: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(project) = project {
        let trimmed = project.trim();
        if !trimmed.is_empty() {
            out.push(trimmed.to_string());
        }
    }
    for project in projects {
        let trimmed = project.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_string());
        }
    }
    out
}

pub(super) fn parse_optional_agent(
    agent: Option<&str>,
) -> Result<Option<AgentKind>, SessionSurfaceError> {
    match agent {
        None => Ok(None),
        Some(value) => AgentKind::parse(value).map(Some).ok_or_else(|| {
            SessionSurfaceError::invalid(
                "invalid_agent",
                format!(
                    "unknown agent `{value}`; expected claude, codex, gemini, junie, grok, kimi, cursor, copilot, omp, or agy"
                ),
                json!({
                    "agent": value,
                    "expected": ["claude", "codex", "gemini", "junie", "grok", "kimi", "cursor", "copilot", "omp", "pi", "oh-my-pi", "agy", "antigravity", "antigravity-cli"],
                }),
            )
        }),
    }
}

fn lower_bound(
    hours: u64,
    since: Option<&str>,
) -> Result<Option<DateTime<Utc>>, SessionSurfaceError> {
    if let Some(since) = since {
        return parse_since_date(since).map(Some);
    }
    if hours == 0 {
        return Ok(None);
    }
    Ok(Some(
        Utc::now() - chrono::Duration::hours(hours.min(i64::MAX as u64) as i64),
    ))
}

fn parse_since_date(value: &str) -> Result<DateTime<Utc>, SessionSurfaceError> {
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").map_err(|_| {
        SessionSurfaceError::invalid(
            "invalid_since",
            format!("since `{value}` is not YYYY-MM-DD"),
            json!({ "since": value }),
        )
    })?;
    date.and_hms_opt(0, 0, 0)
        .map(|naive| Utc.from_utc_datetime(&naive))
        .ok_or_else(|| {
            SessionSurfaceError::invalid(
                "invalid_since",
                format!("since `{value}` is not a valid date"),
                json!({ "since": value }),
            )
        })
}

fn datetime_to_system_time(dt: DateTime<Utc>) -> std::time::SystemTime {
    let secs = dt.timestamp().max(0) as u64;
    std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)
}

fn privacy_policy_error(_: anyhow::Error) -> SessionSurfaceError {
    SessionSurfaceError::Internal {
        message: "unable to load AICX privacy policy".into(),
    }
}

fn resolve_visible_session_projects(
    filters: &[String],
    sessions: &[SessionInfo],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
    gate: &crate::privacy_gate::PrivacyGate,
) -> Result<Vec<String>, SessionSurfaceError> {
    if filters.is_empty() {
        return Ok(Vec::new());
    }
    let identities = crate::catalog::read_entries_at(aicx_home)
        .map_err(privacy_policy_error)?
        .into_iter()
        .filter(|entry| gate.admits_catalog_entry(entry))
        .filter_map(|entry| entry.project)
        .collect();
    let corpus = identity_corpus(sessions, aicx_home, identities);
    resolve_session_project_filters_in(filters, aicx_home, match_mode, &corpus)
}

pub fn resolve_session_project_filters(
    filters: &[String],
    sessions: &[SessionInfo],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
) -> Result<Vec<String>, SessionSurfaceError> {
    if filters.is_empty() {
        return Ok(Vec::new());
    }
    let identities =
        legacy_archive::project_identities_for_search_at(aicx_home).unwrap_or_default();
    let corpus = identity_corpus(sessions, aicx_home, identities);
    resolve_session_project_filters_in(filters, aicx_home, match_mode, &corpus)
}

fn resolve_session_project_filters_in(
    filters: &[String],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
    corpus: &[String],
) -> Result<Vec<String>, SessionSurfaceError> {
    let mut resolution =
        match legacy_archive::resolve_project_identities(filters, corpus, match_mode) {
            Ok(resolution) => resolution,
            Err(error) => return Err(project_error(error)),
        };
    augment_resolution_with_checkout_aliases(
        filters,
        corpus,
        aicx_home,
        match_mode,
        &mut resolution,
    )
    .map_err(project_error)?;
    if !resolution.unresolved_filters.is_empty() {
        let only_shaped = resolution
            .unresolved_filters
            .iter()
            .all(|filter| filter.contains('/'));
        if only_shaped {
            return Ok(resolution
                .unresolved_filters
                .into_iter()
                .chain(resolution.selected)
                .collect());
        }
        return Err(project_error(ProjectResolutionError::NoMatch {
            filters: resolution.unresolved_filters,
        }));
    }
    Ok(if resolution.selected.is_empty() {
        filters.to_vec()
    } else {
        resolution.selected
    })
}

/// Expand local checkout directory basenames (e.g. `lbrx-services` ->
/// `libraxisai/libraxis-api`) and the `/xbus` -> `/x9bus` shorthand against
/// identities already present in `corpus`.
pub fn augment_resolution_with_checkout_aliases(
    filters: &[String],
    corpus: &[String],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
    resolution: &mut legacy_archive::ProjectIdentityResolution,
) -> std::result::Result<(), ProjectResolutionError> {
    let corpus_match = |slug: &str| -> Vec<String> {
        corpus
            .iter()
            .filter(|item| item.eq_ignore_ascii_case(slug))
            .cloned()
            .collect()
    };
    let shorthand_matches = |raw: &str| -> Vec<String> {
        let trimmed = raw.trim();
        let bare = trimmed.strip_prefix('/').unwrap_or(trimmed).trim();
        if !bare.eq_ignore_ascii_case("xbus") {
            return Vec::new();
        }
        corpus
            .iter()
            .filter(|identity| {
                let (_, repo) = identity.split_once('/').unwrap_or(("", identity.as_str()));
                repo.eq_ignore_ascii_case("x9bus")
            })
            .cloned()
            .collect()
    };

    for filter in filters {
        if match_mode == ProjectMatchMode::Fuzzy {
            for alias in crate::catalog::remote_aliases_for_filter_at(aicx_home, filter) {
                for hit in corpus_match(&alias) {
                    if !resolution.selected.contains(&hit) {
                        resolution.selected.push(hit);
                    }
                }
            }
            for hit in shorthand_matches(filter) {
                if !resolution.selected.contains(&hit) {
                    resolution.selected.push(hit);
                }
            }
        }
    }

    let mut still_unresolved = Vec::new();
    for unresolved in std::mem::take(&mut resolution.unresolved_filters) {
        let mut alias_hits = Vec::new();
        for alias in crate::catalog::remote_aliases_for_filter_at(aicx_home, &unresolved) {
            for hit in corpus_match(&alias) {
                if !alias_hits.contains(&hit) {
                    alias_hits.push(hit);
                }
            }
        }
        if alias_hits.is_empty() {
            for hit in shorthand_matches(&unresolved) {
                if !alias_hits.contains(&hit) {
                    alias_hits.push(hit);
                }
            }
        }
        if alias_hits.is_empty() {
            still_unresolved.push(unresolved);
            continue;
        }
        if match_mode == ProjectMatchMode::Exact
            && !unresolved.trim().contains('/')
            && alias_hits.len() > 1
        {
            return Err(ProjectResolutionError::Ambiguous {
                filter: unresolved,
                candidates: alias_hits,
            });
        }
        for hit in alias_hits {
            if !resolution.selected.contains(&hit) {
                resolution.selected.push(hit);
            }
        }
    }
    resolution.unresolved_filters = still_unresolved;
    resolution.selected.sort();
    resolution.selected.dedup();
    Ok(())
}

fn identity_corpus(
    sessions: &[SessionInfo],
    aicx_home: &Path,
    initial: Vec<String>,
) -> Vec<String> {
    let mut identities = BTreeSet::new();
    let mut seen_lower = BTreeSet::new();
    let mut push_dedup = |candidate: String| {
        if seen_lower.insert(candidate.to_ascii_lowercase()) {
            identities.insert(candidate);
        }
    };
    for item in initial {
        push_dedup(item);
    }
    let project_lookup = crate::catalog::CanonicalSessionProjectLookup::load(aicx_home);
    for session in sessions {
        if let Some(canonical) =
            project_lookup.resolve_for_session(&session.source_path, session.repo_path.as_deref())
        {
            push_dedup(crate::catalog::canonicalize_project_slug(canonical));
        }
        if let Some(path) = session.repo_path.as_deref()
            && let Some(identity) = identity_from_repo_path(path)
        {
            push_dedup(identity);
        }
        if let Some(project) = session.project.as_deref()
            && project.contains('/')
        {
            push_dedup(crate::catalog::canonicalize_project_slug(project));
        }
    }
    identities.into_iter().collect()
}

fn identity_from_repo_path(path: &str) -> Option<String> {
    if let Some((owner, repo)) = crate::sessions::worktree_owner_repo(path) {
        return Some(crate::catalog::canonicalize_project_slug(&format!(
            "{owner}/{repo}"
        )));
    }
    let segments: Vec<&str> = path
        .split(['/', '\\'])
        .filter(|segment| !segment.is_empty())
        .collect();
    let repo = segments.last()?;
    let owner = segments.get(segments.len().checked_sub(2)?)?;
    if owner.eq_ignore_ascii_case("Users")
        || owner.eq_ignore_ascii_case("home")
        || owner.eq_ignore_ascii_case("tmp")
        || owner.eq_ignore_ascii_case("var")
    {
        return None;
    }
    Some(crate::catalog::canonicalize_project_slug(&format!(
        "{owner}/{repo}"
    )))
}

pub fn session_matches_project_at(
    session: &SessionInfo,
    filters: &[String],
    lookup: &crate::catalog::CanonicalSessionProjectLookup,
) -> bool {
    if session_matches_project(session, filters) {
        return true;
    }
    if let Some(canonical) =
        lookup.resolve_for_session(&session.source_path, session.repo_path.as_deref())
        && extraction::project_filter_matches_path(canonical, filters)
    {
        return true;
    }
    false
}

pub fn session_matches_project(session: &SessionInfo, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    if let Some(path) = session.repo_path.as_deref()
        && extraction::project_filter_matches_path(path, filters)
    {
        return true;
    }
    if let Some(project) = session.project.as_deref()
        && extraction::project_filter_matches_path(project, filters)
    {
        return true;
    }
    // Cursor slugs are lossy: every non-alphanumeric run became `-`, so a
    // hyphenated repo name (`mlx-batch-server`) decoded into path segments
    // and neither the label nor the decoded path can ever match the filter.
    // Fall back to ENCODED-space containment, mirroring the discovery prune.
    if session.agent == "cursor"
        && session.association == crate::sessions::Association::Inferred
        && let Some(path) = session.repo_path.as_deref()
    {
        for filter in filters {
            let trimmed = filter.trim();
            // Org wildcards (`owner/`) carry no repo name to encode.
            if trimmed.ends_with('/') {
                continue;
            }
            // Slash-shaped exact filters (`owner/repo`) keep the FULL needle:
            // encoded, `owner/repo` becomes `owner-repo`, anchoring the org so
            // one owner's `mlx-batch-server` cannot match another's when the
            // decoded path fails. Repo-only matching stays for bare names and
            // `/repo` wildcards.
            let slash_shaped = trimmed.contains('/') && !trimmed.starts_with('/');
            let needle = if slash_shaped {
                Some(trimmed)
            } else {
                trimmed.rsplit('/').find(|seg| !seg.is_empty())
            };
            if let Some(needle) = needle
                && crate::sessions::encoded_slug_contains_repo(path, needle)
            {
                return true;
            }
        }
    }
    false
}

fn live_source_paths(
    aicx_home: &Path,
    user_home: &Path,
    since: Option<DateTime<Utc>>,
) -> BTreeSet<PathBuf> {
    let cutoff_ns = since
        .and_then(|dt| dt.timestamp_nanos_opt())
        .map(|nanos| nanos.max(0) as u128)
        .unwrap_or(0);
    crate::catalog::live_delta(aicx_home, user_home, cutoff_ns)
        .map(|delta| {
            delta
                .unadmitted
                .into_iter()
                .map(|entry| PathBuf::from(entry.source_path))
                .collect()
        })
        .unwrap_or_default()
}

pub(super) fn session_item(
    session: SessionInfo,
    live_paths: &BTreeSet<PathBuf>,
) -> SessionListItem {
    let live = live_paths.contains(&session.source_path);
    SessionListItem {
        session_id: session.session_id,
        agent: session.agent,
        project: session.project,
        repo_path: session.repo_path,
        title: session.title.as_deref().map(crate::redact::redact_secrets),
        started_at: session.started_at.map(|ts| ts.to_rfc3339()),
        updated_at: session.updated_at.map(|ts| ts.to_rfc3339()),
        live,
        message_count: session.message_count,
        user_message_count: session.user_message_count,
        agent_message_count: session.agent_message_count,
        association: session.association,
        temporal_confidence: session.temporal_confidence,
        source_path: session.source_path.display().to_string(),
    }
}

fn list_empty_signal(
    scanned: usize,
    matched: usize,
    project_filtered: bool,
) -> (Option<&'static str>, Option<String>) {
    if matched > 0 {
        return (None, None);
    }
    if scanned == 0 {
        return (
            Some("no_sources_discovered"),
            Some(
                "scanned=0 session files under the operator home; this is not a project miss — no agent sources were readable"
                    .to_string(),
            ),
        );
    }
    if project_filtered {
        return (
            Some("no_sessions_for_project"),
            Some(format!(
                "scanned={scanned} session(s); matched=0 for this exact project filter — the project has no sessions in the window"
            )),
        );
    }
    (
        Some("no_sessions_in_window"),
        Some(format!(
            "scanned={scanned} session(s); matched=0 after agent/time filters (no project filter was set)"
        )),
    )
}

fn project_error(error: ProjectResolutionError) -> SessionSurfaceError {
    SessionSurfaceError::invalid(
        error.kind(),
        error.to_string(),
        json!({
            "filter": error.filter(),
            "candidates": error.candidates(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_home(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "aicx-mcp-session-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("home");
        root
    }

    fn write_claude(home: &Path, encoded_cwd: &str, session_id: &str, cwd: &str, user: &str) {
        let dir = home.join(".claude").join("projects").join(encoded_cwd);
        fs::create_dir_all(&dir).expect("claude project");
        let path = dir.join(format!("{session_id}.jsonl"));
        let mut file = fs::File::create(path).expect("session");
        writeln!(
            file,
            r#"{{"type":"user","cwd":"{cwd}","sessionId":"{session_id}","message":{{"role":"user","content":"{user}"}},"timestamp":"2026-08-16T12:00:00.000Z"}}"#
        )
        .expect("write user");
        writeln!(
            file,
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}]}},"timestamp":"2026-08-16T12:00:01.000Z"}}"#
        )
        .expect("write assistant");
    }

    #[test]
    fn cursor_encoded_fallback_anchors_owner_for_slash_shaped_filters() {
        let cursor_session = |repo_path: &str| SessionInfo {
            session_id: "s".into(),
            agent: "cursor".into(),
            project: None,
            repo_path: Some(repo_path.into()),
            started_at: None,
            updated_at: None,
            message_count: 0,
            user_message_count: 0,
            agent_message_count: 0,
            title: None,
            source_path: PathBuf::from("/tmp/x.jsonl"),
            association: crate::sessions::Association::Inferred,
            temporal_confidence: crate::sessions::TemporalConfidence::None,
            session_kind: None,
        };
        // Decoded cursor paths lost the real hyphens; only the encoded
        // fallback can re-find the filter at all.
        let ours = cursor_session("/users/x/libraxis/mlx/batch/server");
        let foreign = cursor_session("/users/y/otherorg/mlx/batch/server");
        let exact = vec!["libraxis/mlx-batch-server".to_string()];
        assert!(session_matches_project(&ours, &exact));
        assert!(
            !session_matches_project(&foreign, &exact),
            "owner/repo filter must not cross-match another owner's repo (Copilot PR #81)"
        );
        // Bare names and /repo wildcards keep repo-only matching.
        let bare = vec!["mlx-batch-server".to_string()];
        assert!(session_matches_project(&ours, &bare));
        assert!(session_matches_project(&foreign, &bare));
        let wildcard = vec!["/mlx-batch-server".to_string()];
        assert!(session_matches_project(&ours, &wildcard));
        assert!(session_matches_project(&foreign, &wildcard));
    }

    #[test]
    fn list_exact_project_is_loud_empty_not_foreign_sessions() {
        let home = temp_home("list");
        let aicx_home = home.join(".aicx");
        fs::create_dir_all(&aicx_home).expect("aicx home");
        write_claude(
            &home,
            "-Volumes-vc-workspace-Loctree-aicx",
            "aaaaaaaa-1111-2222-3333-444444444444",
            "/Volumes/vc-workspace/Loctree/aicx",
            "work on aicx mcp",
        );
        write_claude(
            &home,
            "-Users-someone-Downloads-ChatGPT-export",
            "bbbbbbbb-1111-2222-3333-444444444444",
            "/Users/tester/Downloads/ChatGPT-export",
            "chatgpt dump",
        );

        let aicx = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("/aicx"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            agent: None,
            hours: 0,
            since: None,
            limit: 20,
        })
        .expect("list /aicx");
        assert!(!aicx.empty, "{aicx:?}");
        assert_eq!(aicx.matched, 1);
        assert_eq!(aicx.scanned, 2);
        assert_eq!(
            aicx.sessions[0].session_id,
            "aaaaaaaa-1111-2222-3333-444444444444"
        );
        assert!(
            aicx.sessions[0]
                .repo_path
                .as_deref()
                .is_some_and(|path| path.ends_with("Loctree/aicx"))
        );

        let empty = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("vetcoders/vibecrafted"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            agent: None,
            hours: 0,
            since: None,
            limit: 20,
        })
        .expect("list missing project");
        assert!(empty.empty);
        assert_eq!(empty.empty_kind, Some("no_sessions_for_project"));
        assert_eq!(empty.scanned, 2);
        assert_eq!(empty.matched, 0);
        assert!(
            empty
                .warning
                .as_deref()
                .is_some_and(|warning| warning.contains("scanned=2"))
        );

        let unknown = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("not-a-real-bucket"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            agent: None,
            hours: 0,
            since: None,
            limit: 20,
        });
        let err = unknown.expect_err("bare unknown project must fail closed");
        match err {
            SessionSurfaceError::InvalidParams { payload, .. } => {
                assert_eq!(payload["error"], "project_not_found");
            }
            other => panic!("expected project_not_found, got {other:?}"),
        }

        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn list_percent_encoded_grok_matches_cross_org_repo_filter() {
        let home = temp_home("grok-filter");
        let aicx_home = home.join(".aicx");
        fs::create_dir_all(&aicx_home).expect("aicx home");
        let dir = home
            .join(".grok")
            .join("sessions")
            .join("%2FVolumes%2Fvc-workspace%2FLoctree%2Faicx")
            .join("01a00c9a-2344-70f1-8446-c31b4ca80d0e");
        fs::create_dir_all(&dir).expect("grok session");
        fs::write(
            dir.join("chat_history.jsonl"),
            concat!(
                r#"{"type":"user","content":[{"type":"text","text":"fix /aicx filter"}]}"#,
                "\n",
                r#"{"type":"assistant","content":"ok"}"#,
                "\n"
            ),
        )
        .expect("write grok");

        let listed = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("/aicx"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            agent: Some("grok"),
            hours: 0,
            since: None,
            limit: 20,
        })
        .expect("list /aicx grok");
        assert!(!listed.empty, "{listed:?}");
        assert_eq!(listed.matched, 1);
        assert_eq!(
            listed.sessions[0].session_id,
            "01a00c9a-2344-70f1-8446-c31b4ca80d0e"
        );
        assert_eq!(
            listed.sessions[0].repo_path.as_deref(),
            Some("/Volumes/vc-workspace/Loctree/aicx")
        );
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn continuity_pack_is_context_only() {
        let home = temp_home("continuity");
        let aicx_home = home.join(".aicx");
        fs::create_dir_all(&aicx_home).expect("aicx home");
        let pack = continuity_pack(ContinuityRequest {
            until: None,
            aicx_home: &aicx_home,
            project: Some("Loctree/aicx"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            hours: 24,
            for_inject: false,
            distill_mixed: false,
        })
        .expect("continuity");
        assert!(pack.ok);
        assert!(!pack.native_resume);
        assert_eq!(pack.mode, "context_pack");
        assert!(pack.markdown.contains("## NOW"));
        assert!(pack.markdown.contains("## PEERS"));
        assert!(pack.markdown.contains("## DECISIONS"));
        assert!(pack.markdown.contains("## TASKS"));
        assert!(pack.markdown.contains("## SOURCES"));
        assert!(pack.markdown.contains("## INDEX HEALTH"));
        assert!(pack.markdown.contains("Context pack only"));
        let lower = pack.markdown.to_ascii_lowercase();
        assert!(!lower.contains("recover previous session"));
        assert!(!lower.contains("continue that session"));
        assert!(!lower.contains("claude --resume"));

        let missing_project = continuity_pack(ContinuityRequest {
            until: None,
            aicx_home: &aicx_home,
            project: None,
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            hours: 24,
            for_inject: false,
            distill_mixed: false,
        });
        let err = missing_project.expect_err("project required");
        match err {
            SessionSurfaceError::InvalidParams { payload, .. } => {
                assert_eq!(payload["error"], "project_required");
            }
            other => panic!("expected project_required, got {other:?}"),
        }
        let _ = fs::remove_dir_all(home);
    }

    /// One Codex rollout launched in repository `alpha` whose second turn ran
    /// its tool calls in repository `beta`, and whose third carried
    /// conflicting workdirs from `beta` and `gamma`: a single session proving
    /// more than one scope, and the only work in its window.
    fn write_mixed_only_continuity_home(label: &str) -> (PathBuf, PathBuf) {
        let home = temp_home(label);
        let repo = |name: &str| {
            let repo = home.join("workspaces").join(name);
            fs::create_dir_all(repo.join(".git")).expect("repo .git");
            serde_json::Value::String(repo.display().to_string())
        };
        let (alpha, beta, gamma) = (repo("alpha"), repo("beta"), repo("gamma"));
        let session_id = "11111111-2222-3333-4444-555555555555";
        let lines = [
            json!({"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":session_id,"cwd":alpha}}),
            json!({"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":alpha}}),
            json!({"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Decision: keep the alpha opening decision"}]}}),
            json!({"timestamp":"2026-01-01T00:02:00Z","type":"turn_context","payload":{"cwd":alpha}}),
            json!({"timestamp":"2026-01-01T00:02:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Decision: keep the beta bus decision"}]}}),
            json!({"timestamp":"2026-01-01T00:02:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":format!("const r = await tools.exec_command({{cmd:\"npm test\",\"workdir\":{beta}}});")}}),
            json!({"timestamp":"2026-01-01T00:03:00Z","type":"turn_context","payload":{"cwd":alpha}}),
            json!({"timestamp":"2026-01-01T00:03:05Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c2","input":format!("const a = await tools.exec_command({{cmd:\"ls\",\"workdir\":{beta}}});")}}),
            json!({"timestamp":"2026-01-01T00:03:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c3","input":format!("const b = await tools.exec_command({{cmd:\"ls\",\"workdir\":{gamma}}});")}}),
        ];
        // The reader serves sources under the AICX home, never a stray
        // temp path, so the rollout lives there and the catalog names it.
        let aicx_home = home.join(".aicx");
        let source = aicx_home.join(format!("synthetic/rollout-{session_id}.jsonl"));
        fs::create_dir_all(source.parent().expect("source parent")).expect("source dir");
        let body: String = lines.iter().map(|line| format!("{line}\n")).collect();
        fs::write(&source, body).expect("write rollout");
        let entry = crate::catalog::CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: session_id.to_string(),
            agent: "codex".to_string(),
            project: Some("workspaces/alpha".to_string()),
            date: Some("2026-01-01".to_string()),
            cwd: alpha.as_str().map(Into::into),
            source_path: source.display().to_string(),
            source_len: None,
            source_mtime_ns: None,
            source_bundle_fingerprint: None,
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let catalog_path = crate::catalog::sessions_path_for(&aicx_home);
        fs::create_dir_all(catalog_path.parent().expect("catalog parent")).expect("catalog dir");
        fs::write(
            &catalog_path,
            format!("{}\n", serde_json::to_string(&entry).expect("catalog row")),
        )
        .expect("write catalog");
        (home, aicx_home)
    }

    /// Finding (Issue #88, round 8): the refusal told the operator to pass
    /// `distill_mixed`, and no surface forwarded it — MCP hardcoded `false`.
    #[test]
    fn continuity_pack_distills_a_mixed_only_window_on_request() {
        let (home, aicx_home) = write_mixed_only_continuity_home("continuity-mixed");
        let until: DateTime<Utc> = "2026-01-01T12:00:00Z".parse().expect("until");
        let hours = 24;
        let cutoff_ns = crate::intents::window_cutoff(until, hours)
            .timestamp_nanos_opt()
            .map(|nanos| nanos.max(0) as u128)
            .unwrap_or(0);
        crate::catalog::prime_live_delta_cache_for_tests(
            &aicx_home,
            &home,
            cutoff_ns,
            crate::catalog::LiveDelta::default(),
        );
        let request = |distill_mixed| ContinuityRequest {
            until: Some(until),
            aicx_home: &aicx_home,
            project: Some("workspaces/alpha"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            hours,
            for_inject: false,
            distill_mixed,
        };

        // Default: the only work in the window is mixed, so the pack refuses
        // and names the switch that overrides it.
        match continuity_pack(request(false)) {
            Err(SessionSurfaceError::Internal { message }) => {
                assert!(
                    message.contains("1 mixed-workstream session(s)"),
                    "{message}"
                );
                assert!(
                    message.contains(
                        "pass --distill-mixed (MCP: distill_mixed) to distill their 1 record(s)"
                    ),
                    "{message}"
                );
            }
            other => panic!("a mixed-only window must refuse by default, got {other:?}"),
        }

        // Override: the session is distilled, the pack says so, and its
        // records are cited like any other source.
        let pack = continuity_pack(request(true)).expect("distill_mixed overrides the refusal");
        assert!(pack.ok);
        for line in [
            "keep the alpha opening decision",
            "mixed-workstream candidates: 1 session(s) distilled on request; 1 with retained records",
            "mixed_distilled=true (explicit request)",
            "rollout-11111111-2222-3333-4444-555555555555.jsonl",
        ] {
            assert!(
                pack.markdown.contains(line),
                "missing {line}:\n{}",
                pack.markdown
            );
        }
        let sources = pack.markdown.split("## SOURCES").nth(1).unwrap_or_default();
        assert!(
            sources.contains("rollout-11111111-2222-3333-4444-555555555555.jsonl"),
            "a distilled session keeps its source receipt:\n{sources}"
        );
        // The override admits the session, not frames its scope gate withheld.
        assert!(
            !pack.markdown.contains("beta bus decision"),
            "{}",
            pack.markdown
        );
        assert!(
            pack.warnings
                .iter()
                .any(|warning| warning.contains("distilled on explicit request")),
            "{:?}",
            pack.warnings
        );
        assert!(
            !pack
                .warnings
                .iter()
                .any(|warning| warning.contains("was withheld")),
            "nothing was withheld: {:?}",
            pack.warnings
        );
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn list_sessions_matches_nested_checkout_alias_and_case_folds_worktree_identities() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "aicx-mcp-nested-alias-{}-{nonce}",
            std::process::id()
        ));
        let home = root.join("home");
        let aicx_home = home.join(".aicx");
        let codex_dir = home.join(".codex/sessions/2026/12/09");
        fs::create_dir_all(&codex_dir).unwrap();
        fs::create_dir_all(aicx_home.join("catalog")).unwrap();

        let nested_cwd = root.join("hosted/lbrx-services/src/api");
        let mixed_wt = root.join(".vibecrafted/worktrees/LibraxisAI/libraxis-api/2026_1209/task-1");
        let id_nested = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let id_wt = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";

        for (id, cwd_path) in [(id_nested, &nested_cwd), (id_wt, &mixed_wt)] {
            let body = [
                json!({"timestamp":"2026-12-09T09:00:00Z","type":"session_meta","payload":{"id":id,"cwd":cwd_path,"timestamp":"2026-12-09T09:00:00Z"}}),
                json!({"timestamp":"2026-12-09T09:00:01Z","type":"event_msg","payload":{"type":"user_message","message":"nested checkout test"}}),
            ]
            .map(|r| r.to_string())
            .join("\n")
                + "\n";
            fs::write(
                codex_dir.join(format!("rollout-2026-12-09T09-00-00-{id}.jsonl")),
                body,
            )
            .unwrap();
        }

        let git_path = root.join("hosted/lbrx-services/.git");
        fs::write(
            aicx_home.join("catalog/remotes.json"),
            serde_json::to_string(&json!({
                "schema": "aicx.catalog.remotes.v1",
                "entries": {
                    nested_cwd.to_string_lossy().to_string(): {
                        "git_path": git_path.to_string_lossy().to_string(),
                        "git_mtime_ns": 1,
                        "project": "libraxisai/libraxis-api"
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // 1. Exact filter `lbrx-services` resolves via RemoteMemo checkout root to
        // `libraxisai/libraxis-api` AND matches the session recorded in `.../lbrx-services/src/api`.
        let by_alias = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("lbrx-services"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            agent: Some("codex"),
            hours: 0,
            since: None,
            limit: 20,
        })
        .expect("nested checkout alias should resolve cleanly");
        let ids: Vec<&str> = by_alias
            .sessions
            .iter()
            .map(|s| s.session_id.as_str())
            .collect();
        assert!(ids.contains(&id_nested), "missing nested session: {ids:?}");
        assert!(ids.contains(&id_wt), "missing worktree session: {ids:?}");

        // 2. Mixed-case `LibraxisAI/libraxis-api` worktree + lowercase `libraxisai/libraxis-api`
        // memo must case-fold into a single identity without triggering ambiguity on `libraxis-api`.
        let by_repo = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("libraxis-api"),
            projects: &[],
            project_match: ProjectMatchMode::Exact,
            agent: Some("codex"),
            hours: 0,
            since: None,
            limit: 20,
        })
        .expect("case-folded identities must not report ambiguity");
        assert_eq!(by_repo.matched, 2);

        let _ = fs::remove_dir_all(root);
    }
}
