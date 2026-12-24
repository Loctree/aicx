//! MCP session chain: list → show/extract → continuity.
//!
//! These functions are the library core behind `aicx_sessions`, `aicx_session`,
//! and `aicx_continuity`. The MCP router in `mcp.rs` stays a thin wrapper.
//! Discovery is live (operator home), project identity is exact and
//! fail-closed, and empty/ambiguous outcomes are numbered — never silent.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use aicx_parser::engine::{
    EngineError, MIN_HUMAN_UTTERANCES, MIN_VISIBLE_TURNS, RefusalEvidence, RefusalReason,
};
use anyhow::Result;
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use serde::Serialize;
use serde_json::{Value, json};

use crate::extraction::conversation::{apply_projection, project_conversation, spec_for_user_only};
use crate::extraction::{self, ConversationMessage};
use crate::legacy_archive::{self, ProjectMatchMode, ProjectResolutionError};
use crate::session_catalog::{self, AgentKind, CatalogError, CatalogIoStats, ResolvedSource};
use crate::sessions::{self, SessionInfo};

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
    fn invalid(kind: &str, message: impl Into<String>, extra: Value) -> Self {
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
pub struct ConversationPayload {
    pub message_count: usize,
    pub harness_noise_dropped: usize,
    /// Provider-tagged identity of the conversation: Claude
    /// `session_id`, Codex tree `session_id` / `thread_id` /
    /// `forked_from_id` / `parent_thread_id`. The store id is a handle.
    pub conversation: aicx_parser::engine::ProviderConversationRef,
    /// Structural scope of the whole session, from its segments' recorded
    /// cwd and branch, the checkout their explicit tool-call workdirs
    /// resolved to (`scope_root`), and each segment's own verdict, where
    /// `unattributed` outranks `mixed_candidate`. The emitted grammar is
    /// `ScopeStatus::ALL`; `docs/OUTPUT_PROJECTION_CONTRACT.md` declares it.
    pub scope_status: aicx_parser::engine::ScopeStatus,
    /// Compaction boundaries inside the session (epochs, never sources).
    pub context_epochs: usize,
    pub messages: Vec<ConversationMessage>,
    pub markdown: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionShowPayload {
    pub ok: bool,
    pub session: SessionListItem,
    pub matched_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substitution: Option<String>,
    pub catalog_candidates: usize,
    pub catalog_files_opened: usize,
    pub catalog_body_reads: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<ConversationPayload>,
    pub warnings: Vec<String>,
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

pub struct ShowSessionRequest<'a> {
    pub user_home: &'a Path,
    pub session: &'a str,
    pub agent: Option<&'a str>,
    pub conversation: bool,
    pub user_only: bool,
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
    let cwd = std::env::current_dir().ok();
    list_sessions_with_cwd(req, cwd.as_deref())
}

pub fn list_sessions_with_cwd(
    req: ListSessionsRequest<'_>,
    cwd: Option<&Path>,
) -> Result<SessionListPayload, SessionSurfaceError> {
    let agent = parse_optional_agent(req.agent)?;
    let filters = collect_project_filters(req.project, req.projects);
    let since_dt = lower_bound(req.hours, req.since)?;
    let modified_after = since_dt.map(datetime_to_system_time);
    let ignore =
        legacy_archive::load_repo_path_ignore(req.aicx_home, req.user_home).map_err(|error| {
            SessionSurfaceError::Internal {
                message: format!("load .aicxignore: {error}"),
            }
        })?;
    let mut discovered = sessions::discover_sessions_at(
        req.user_home,
        modified_after,
        None,
        agent.map(AgentKind::as_str),
    );
    discovered.retain(|session| !sessions::session_is_ignored(&ignore, session));
    let scanned = discovered.len();
    let project_lookup = crate::catalog::CanonicalSessionProjectLookup::load(req.aicx_home);
    let filters_to_apply = resolve_session_project_filters_with_cwd(
        &filters,
        &discovered,
        req.aicx_home,
        req.project_match,
        cwd,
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

pub fn show_session(
    req: ShowSessionRequest<'_>,
) -> Result<SessionShowPayload, SessionSurfaceError> {
    let aicx_home =
        crate::aicx_home::resolve_from(std::env::var_os("AICX_HOME"), Some(req.user_home))
            .unwrap_or_else(|_| req.user_home.join(".aicx"));
    show_session_at(req, &aicx_home)
}

pub fn show_session_at(
    req: ShowSessionRequest<'_>,
    aicx_home: &Path,
) -> Result<SessionShowPayload, SessionSurfaceError> {
    if req.session.trim().is_empty() {
        return Err(SessionSurfaceError::invalid(
            "invalid_session_reference",
            "session id is empty",
            json!({ "session": req.session }),
        ));
    }
    let ignore =
        legacy_archive::load_repo_path_ignore(aicx_home, req.user_home).map_err(|error| {
            SessionSurfaceError::Internal {
                message: format!("load .aicxignore: {error}"),
            }
        })?;
    let (agent, resolved, stats) =
        resolve_session_across_agents(req.user_home, req.session, req.agent)?;
    let info = session_info_for_resolved(req.user_home, agent, &resolved);
    if sessions::session_is_ignored(&ignore, &info) {
        return Err(SessionSurfaceError::invalid(
            "session_not_found",
            format!("no {} session matched `{}`", agent.as_str(), req.session),
            json!({
                "session": req.session,
                "agent": agent.as_str(),
            }),
        ));
    }
    let live_paths = BTreeSet::new();
    let warnings = Vec::new();
    let conversation = if req.conversation {
        Some(extract_conversation(
            &resolved,
            agent,
            req.user_only,
            &ignore,
        )?)
    } else {
        None
    };
    Ok(SessionShowPayload {
        ok: true,
        session: session_item(info, &live_paths),
        matched_by: format!("{:?}", resolved.matched_by),
        substitution: resolved.substitution_notice.clone(),
        catalog_candidates: stats.metadata_candidates,
        catalog_files_opened: stats.files_opened,
        catalog_body_reads: stats.body_reads,
        conversation,
        warnings,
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
    let cwd = std::env::current_dir().ok();
    continuity_pack_as_with_cwd(req, addressee, cwd.as_deref())
}

pub fn continuity_pack_as_with_cwd(
    req: ContinuityRequest<'_>,
    addressee: Option<&str>,
    cwd: Option<&Path>,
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
    let selected = resolve_session_project_filters_with_cwd(
        &filters,
        &[],
        req.aicx_home,
        req.project_match,
        cwd,
    )?;
    let pack = crate::continuity::build_with_scope_at(
        req.aicx_home,
        &selected,
        req.hours,
        req.distill_mixed,
        req.until.unwrap_or_else(chrono::Utc::now),
    )
    .map_err(|error| SessionSurfaceError::Internal {
        message: format!("continuity pack: {error}"),
    })?;
    let mut markdown = crate::continuity::render_as(&pack, false, addressee).map_err(|error| {
        SessionSurfaceError::Internal {
            message: format!("addressed speech: {error}"),
        }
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

fn parse_optional_agent(agent: Option<&str>) -> Result<Option<AgentKind>, SessionSurfaceError> {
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

pub fn resolve_session_project_filters(
    filters: &[String],
    sessions: &[SessionInfo],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
) -> Result<Vec<String>, SessionSurfaceError> {
    let cwd = std::env::current_dir().ok();
    resolve_session_project_filters_with_cwd(
        filters,
        sessions,
        aicx_home,
        match_mode,
        cwd.as_deref(),
    )
}

pub fn resolve_session_project_filters_with_cwd(
    filters: &[String],
    sessions: &[SessionInfo],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
    cwd: Option<&Path>,
) -> Result<Vec<String>, SessionSurfaceError> {
    if filters.is_empty() {
        return Ok(Vec::new());
    }
    let corpus = identity_corpus(sessions, aicx_home);
    let mut resolution = match legacy_archive::resolve_project_identities_with_cwd(
        filters, &corpus, match_mode, cwd,
    ) {
        Ok(resolution) => resolution,
        Err(error) => return Err(project_error(error)),
    };
    augment_resolution_with_checkout_aliases_with_cwd(
        filters,
        &corpus,
        aicx_home,
        match_mode,
        &mut resolution,
        cwd,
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

/// Expand local checkout directory basenames (e.g. `garden-services` ->
/// `libraxisai/garden-api`) and the `/xbus` -> `/x9bus` shorthand against
/// identities already present in `corpus`.
pub fn augment_resolution_with_checkout_aliases(
    filters: &[String],
    corpus: &[String],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
    resolution: &mut legacy_archive::ProjectIdentityResolution,
) -> std::result::Result<(), ProjectResolutionError> {
    let cwd = std::env::current_dir().ok();
    augment_resolution_with_checkout_aliases_with_cwd(
        filters,
        corpus,
        aicx_home,
        match_mode,
        resolution,
        cwd.as_deref(),
    )
}

pub fn augment_resolution_with_checkout_aliases_with_cwd(
    filters: &[String],
    corpus: &[String],
    aicx_home: &Path,
    match_mode: ProjectMatchMode,
    resolution: &mut legacy_archive::ProjectIdentityResolution,
    cwd: Option<&Path>,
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
            for alias in
                crate::catalog::remote_aliases_for_filter_at_with_cwd(aicx_home, filter, cwd)
            {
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
        for alias in
            crate::catalog::remote_aliases_for_filter_at_with_cwd(aicx_home, &unresolved, cwd)
        {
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
            if let Some(resolved) =
                legacy_archive::disambiguate_candidates_with_cwd(&alias_hits, cwd)
            {
                if !resolution.selected.contains(&resolved) {
                    resolution.selected.push(resolved);
                }
                continue;
            }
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

fn identity_corpus(sessions: &[SessionInfo], aicx_home: &Path) -> Vec<String> {
    let mut identities = BTreeSet::new();
    let mut seen_lower = BTreeSet::new();
    let mut push_dedup = |candidate: String| {
        if seen_lower.insert(candidate.to_ascii_lowercase()) {
            identities.insert(candidate);
        }
    };
    if let Ok(from_index) = legacy_archive::project_identities_for_search_at(aicx_home) {
        for item in from_index {
            push_dedup(item);
        }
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

fn session_item(session: SessionInfo, live_paths: &BTreeSet<PathBuf>) -> SessionListItem {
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

fn resolve_session_across_agents(
    user_home: &Path,
    query: &str,
    agent: Option<&str>,
) -> Result<(AgentKind, ResolvedSource, CatalogIoStats), SessionSurfaceError> {
    let requested = parse_optional_agent(agent)?;
    let agents: Vec<AgentKind> = requested
        .map(|agent| vec![agent])
        .unwrap_or_else(|| AgentKind::ALL.to_vec());
    let mut hits = Vec::new();
    let mut scanned = 0usize;
    let mut last_missing: Option<(AgentKind, CatalogError)> = None;
    for agent in agents {
        let mut agent_hit = None;
        for root in crate::source_path::provider_roots(agent, user_home) {
            if matches!(agent, AgentKind::Copilot | AgentKind::Omp | AgentKind::Agy) {
                match root.try_exists() {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(error) => {
                        return Err(catalog_error(
                            agent,
                            CatalogError::Io {
                                path: root,
                                message: error.to_string(),
                            },
                            scanned,
                        ));
                    }
                }
            } else if !root.is_dir() {
                continue;
            }
            let catalog = session_catalog::SessionCatalog::new(agent, &root)
                .map_err(|error| catalog_error(agent, error, scanned))?;
            let lookup = catalog.resolve_with_stats(query);
            scanned += lookup.stats.metadata_candidates;
            match lookup.result {
                Ok(resolved) => {
                    agent_hit = Some((agent, resolved, lookup.stats));
                    break;
                }
                Err(CatalogError::Missing { .. }) => {
                    last_missing = Some((
                        agent,
                        CatalogError::Missing {
                            query: query.to_string(),
                            agent,
                            candidates_scanned: lookup.stats.metadata_candidates,
                        },
                    ));
                }
                Err(CatalogError::Ambiguous { query, candidates }) => {
                    return Err(catalog_error(
                        agent,
                        CatalogError::Ambiguous { query, candidates },
                        lookup.stats.metadata_candidates,
                    ));
                }
                Err(error) => {
                    return Err(catalog_error(
                        agent,
                        error,
                        lookup.stats.metadata_candidates,
                    ));
                }
            }
        }
        if let Some(hit) = agent_hit {
            hits.push(hit);
        }
    }
    match hits.len() {
        1 => Ok(hits.remove(0)),
        0 => {
            if let Some((agent, error)) = last_missing {
                return Err(catalog_error(agent, error, scanned));
            }
            Err(SessionSurfaceError::invalid(
                "session_not_found",
                format!("no session matched `{query}` ({scanned} candidate source(s) scanned)"),
                json!({
                    "session": query,
                    "candidates_scanned": scanned,
                    "agent": agent,
                }),
            ))
        }
        _ => Err(SessionSurfaceError::invalid(
            "session_ambiguous",
            format!(
                "session `{query}` matched {} sources across agents; use the full id and/or agent",
                hits.len()
            ),
            json!({
                "session": query,
                "candidates": hits.iter().map(|(agent, resolved, _)| json!({
                    "agent": agent.as_str(),
                    "session_id": resolved.source.source_id,
                    "path": resolved.source.path.display().to_string(),
                })).collect::<Vec<_>>(),
            }),
        )),
    }
}

fn catalog_error(agent: AgentKind, error: CatalogError, scanned: usize) -> SessionSurfaceError {
    match error {
        CatalogError::InvalidQuery(query) => SessionSurfaceError::invalid(
            "invalid_session_reference",
            format!("session reference `{query}` is not a valid session identity"),
            json!({ "session": query, "agent": agent.as_str() }),
        ),
        CatalogError::Missing {
            query,
            candidates_scanned,
            ..
        } => SessionSurfaceError::invalid(
            "session_not_found",
            format!(
                "no {} session matched `{query}` ({} candidate source(s) scanned)",
                agent.as_str(),
                if scanned > 0 {
                    scanned
                } else {
                    candidates_scanned
                }
            ),
            json!({
                "session": query,
                "agent": agent.as_str(),
                "candidates_scanned": if scanned > 0 { scanned } else { candidates_scanned },
            }),
        ),
        CatalogError::Ambiguous { query, candidates } => SessionSurfaceError::invalid(
            "session_ambiguous",
            format!(
                "session `{query}` matched {} {} source(s); use the full id",
                candidates.len(),
                agent.as_str()
            ),
            json!({
                "session": query,
                "agent": agent.as_str(),
                "candidates": candidates.iter().map(|candidate| json!({
                    "session_id": candidate.source_id,
                    "path": candidate.path.display().to_string(),
                })).collect::<Vec<_>>(),
            }),
        ),
        CatalogError::Io { path, message } => SessionSurfaceError::Internal {
            message: format!("session catalog I/O at {}: {message}", path.display()),
        },
    }
}

fn session_info_for_resolved(
    user_home: &Path,
    agent: AgentKind,
    resolved: &ResolvedSource,
) -> SessionInfo {
    let path = &resolved.source.path;
    let fallback = SessionInfo {
        session_id: resolved
            .source
            .logical_session_id
            .clone()
            .unwrap_or_else(|| resolved.source.source_id.clone()),
        agent: agent.as_str().to_string(),
        project: None,
        repo_path: None,
        started_at: None,
        updated_at: None,
        message_count: 0,
        user_message_count: 0,
        agent_message_count: 0,
        title: None,
        source_path: path.clone(),
        association: sessions::Association::Unknown,
        temporal_confidence: sessions::TemporalConfidence::None,
        session_kind: None,
    };
    sessions::find_session_by_id(user_home, &fallback.session_id)
        .or_else(|| {
            sessions::find_session_by_id(&guess_user_home(path, agent), &fallback.session_id)
        })
        .unwrap_or(fallback)
}

fn guess_user_home(source: &Path, agent: AgentKind) -> PathBuf {
    let markers: &[&str] = match agent {
        AgentKind::Claude => &[".claude"],
        AgentKind::Codex => &[".codex"],
        AgentKind::Cursor => &[".cursor"],
        AgentKind::Gemini => &[".gemini"],
        AgentKind::Grok => &[".grok"],
        AgentKind::Junie => &[".junie"],
        AgentKind::Kimi => &[".kimi-code"],
        AgentKind::Copilot => &[".copilot"],
        AgentKind::Omp => &[".omp", ".pi"],
        AgentKind::Agy => &[".gemini"],
    };
    let mut current = source;
    while let Some(parent) = current.parent() {
        if current
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| markers.contains(&name))
        {
            return parent.to_path_buf();
        }
        current = parent;
    }
    source.parent().unwrap_or(Path::new("/")).to_path_buf()
}

fn extract_conversation(
    resolved: &ResolvedSource,
    agent: AgentKind,
    user_only: bool,
    ignore: &legacy_archive::RepoPathIgnoreMatcher,
) -> Result<ConversationPayload, SessionSurfaceError> {
    let parsed = crate::parser_dispatch::parse_file(
        agent.parser_kind(),
        &resolved.source.source_id,
        resolved.source.logical_session_id.clone(),
        &resolved.source.path,
    )
    .map_err(|error| parser_surface_error(&resolved.source.path, &error))?;
    let mut entries = crate::output::timeline_entries_from_model(parsed.model());
    let scope = crate::source_index::filter_ignored_frames(&mut entries, ignore);
    if entries.is_empty() && scope.hidden_scopes > 0 {
        return Err(SessionSurfaceError::invalid(
            "session_not_found",
            format!(
                "no {} session matched `{}`",
                agent.as_str(),
                resolved.source.source_id
            ),
            json!({
                "session": resolved.source.source_id,
                "agent": agent.as_str(),
            }),
        ));
    }
    let turns_before_filter = entries.len() as u64;
    // One projection decision: the MCP `--user-only` axis is the
    // same `ProjectionSpec` the CLI builds; no string-role reducer here.
    let spec = spec_for_user_only(user_only);
    apply_projection(&mut entries, &spec);
    if entries.is_empty() {
        let evidence = RefusalEvidence::from_coverage(
            &parsed.model().coverage,
            if user_only {
                MIN_HUMAN_UTTERANCES
            } else {
                MIN_VISIBLE_TURNS
            },
            0,
            vec![format!(
                "timeline_entries_before_filter={turns_before_filter}; user_only={user_only}"
            )],
        );
        let refusal = if user_only {
            RefusalReason::NoHumanUtterance {
                agent: agent.parser_kind(),
                session_id: resolved.source.source_id.clone(),
                evidence,
            }
        } else {
            RefusalReason::ProjectionFilteredAll {
                agent: agent.parser_kind(),
                session_id: resolved.source.source_id.clone(),
                turns_before_filter,
                filter: "timeline projection".to_owned(),
                evidence,
            }
        };
        return Err(refusal_surface_error(refusal));
    }
    let mut projection = project_conversation(&entries, &[], &spec);
    if projection.messages.is_empty() {
        let refusal = RefusalReason::ProjectionFilteredAll {
            agent: agent.parser_kind(),
            session_id: resolved.source.source_id.clone(),
            turns_before_filter: entries.len() as u64,
            filter: "conversation projection (harness/noise/dedupe)".to_owned(),
            evidence: RefusalEvidence::from_coverage(
                &parsed.model().coverage,
                MIN_VISIBLE_TURNS,
                0,
                vec![format!(
                    "timeline_entries={}; projected_messages=0; harness_noise_dropped={}",
                    entries.len(),
                    projection.harness_noise_dropped
                )],
            ),
        };
        return Err(refusal_surface_error(refusal));
    }
    for message in &mut projection.messages {
        message.message = crate::redact::redact_secrets(&message.message);
    }
    let markdown = render_conversation_markdown(
        &resolved.source.source_id,
        agent.as_str(),
        &projection.messages,
    );
    Ok(ConversationPayload {
        message_count: projection.messages.len(),
        harness_noise_dropped: projection.harness_noise_dropped,
        conversation: parsed.model().conversation.clone(),
        scope_status: parsed.model().scope_status(),
        context_epochs: parsed.model().context_epochs.len(),
        messages: projection.messages,
        markdown: crate::redact::redact_secrets(&markdown),
    })
}

fn parser_surface_error(path: &Path, error: &anyhow::Error) -> SessionSurfaceError {
    if let Some(refusal) = error
        .downcast_ref::<EngineError>()
        .and_then(|engine| match engine {
            EngineError::Validation(validation) => validation.refusal.as_deref().cloned(),
            _ => None,
        })
    {
        return refusal_surface_error(refusal);
    }
    SessionSurfaceError::Internal {
        message: format!(
            "unsupported or unreadable source {}: {error}",
            path.display()
        ),
    }
}

fn refusal_surface_error(refusal: RefusalReason) -> SessionSurfaceError {
    SessionSurfaceError::invalid(
        "conversation_refused",
        refusal.to_string(),
        json!({
            "refusal": refusal,
            "refusal_schema": aicx_parser::engine::REFUSAL_SCHEMA,
        }),
    )
}

fn render_conversation_markdown(
    session_id: &str,
    agent: &str,
    messages: &[ConversationMessage],
) -> String {
    let mut out = String::new();
    out.push_str("# Session extract\n\n");
    out.push_str(&format!("- agent: {agent}\n"));
    out.push_str(&format!("- session: {session_id}\n"));
    out.push_str(&format!("- messages: {}\n\n", messages.len()));
    for message in messages {
        out.push_str(&format!(
            "**[{}] {}:**\n\n{}\n\n",
            message.timestamp.format("%Y-%m-%dT%H:%M:%SZ"),
            message.role,
            message.message
        ));
    }
    out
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
        let ours = cursor_session("/Users/user/libraxis/mlx/batch/server");
        let foreign = cursor_session("/users/user/other/otherorg/mlx/batch/server");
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
        crate::test_home::isolated_home!();
        let home = temp_home("list");
        let aicx_home = home.join(".aicx");
        fs::create_dir_all(&aicx_home).expect("aicx home");
        write_claude(
            &home,
            "-Volumes-demo-workspace-Loctree-aicx",
            "aaaaaaaa-1111-2222-3333-444444444444",
            "/Volumes/demo-workspace/Loctree/aicx",
            "work on aicx mcp",
        );
        write_claude(
            &home,
            "-Users-someone-Downloads-ChatGPT-export",
            "bbbbbbbb-1111-2222-3333-444444444444",
            "/Users/user/Downloads/ChatGPT-export",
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
        crate::test_home::isolated_home!();
        let home = temp_home("grok-filter");
        let aicx_home = home.join(".aicx");
        fs::create_dir_all(&aicx_home).expect("aicx home");
        let dir = home
            .join(".grok")
            .join("sessions")
            .join("%2FVolumes%2Fdemo-workspace%2FLoctree%2Faicx")
            .join("fac467d3-0000-7000-8000-939a13dd6d05");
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
            "fac467d3-0000-7000-8000-939a13dd6d05"
        );
        assert_eq!(
            listed.sessions[0].repo_path.as_deref(),
            Some("/Volumes/demo-workspace/Loctree/aicx")
        );
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn show_extracts_conversation_and_ambiguous_prefix_is_loud() {
        let home = temp_home("show");
        write_claude(
            &home,
            "-Volumes-demo-workspace-Loctree-aicx",
            "cccccccc-1111-2222-3333-444444444444",
            "/Volumes/demo-workspace/Loctree/aicx",
            "open the session chain",
        );
        write_claude(
            &home,
            "-Volumes-demo-workspace-Loctree-aicx",
            "cccccccc-aaaa-2222-3333-444444444444",
            "/Volumes/demo-workspace/Loctree/aicx",
            "second same prefix",
        );

        let shown = show_session(ShowSessionRequest {
            user_home: &home,
            session: "cccccccc-1111-2222-3333-444444444444",
            agent: Some("claude"),
            conversation: true,
            user_only: false,
        })
        .expect("show exact");
        assert_eq!(
            shown.session.session_id,
            "cccccccc-1111-2222-3333-444444444444"
        );
        let conversation = shown.conversation.expect("conversation");
        assert!(conversation.message_count >= 1);
        assert!(conversation.markdown.contains("open the session chain"));
        assert!(
            !conversation
                .markdown
                .to_ascii_lowercase()
                .contains("recover previous session")
        );

        let ambiguous = show_session(ShowSessionRequest {
            user_home: &home,
            session: "cccccccc",
            agent: Some("claude"),
            conversation: false,
            user_only: false,
        });
        let err = ambiguous.expect_err("prefix must not auto-pick");
        match err {
            SessionSurfaceError::InvalidParams { payload, .. } => {
                assert_eq!(payload["error"], "session_ambiguous");
            }
            other => panic!("expected session_ambiguous, got {other:?}"),
        }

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

    /// The refusal told the operator to pass
    /// `distill_mixed`, and no surface forwarded it — MCP hardcoded `false`.
    #[test]
    fn continuity_pack_distills_a_mixed_only_window_on_request() {
        crate::test_home::isolated_home!();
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
        crate::test_home::isolated_home!();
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

        let nested_cwd = root.join("hosted/garden-services/src/api");
        let mixed_wt = root.join(".vibecrafted/worktrees/LibraxisAI/garden-api/2026_1209/task-1");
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

        let git_path = root.join("hosted/garden-services/.git");
        fs::write(
            aicx_home.join("catalog/remotes.json"),
            serde_json::to_string(&json!({
                "schema": "aicx.catalog.remotes.v1",
                "entries": {
                    nested_cwd.to_string_lossy().to_string(): {
                        "git_path": git_path.to_string_lossy().to_string(),
                        "git_mtime_ns": 1,
                        "project": "libraxisai/garden-api"
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        // 1. Exact filter `garden-services` resolves via RemoteMemo checkout root to
        // `libraxisai/garden-api` AND matches the session recorded in `.../garden-services/src/api`.
        let by_alias = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("garden-services"),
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

        // 2. Mixed-case `LibraxisAI/garden-api` worktree + lowercase `libraxisai/garden-api`
        // memo must case-fold into a single identity without triggering ambiguity on `garden-api`.
        let by_repo = list_sessions(ListSessionsRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            project: Some("garden-api"),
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

    #[test]
    fn resolve_session_project_filters_disambiguates_via_cwd_and_fails_closed_outside() {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "aicx-mcp-session-cwd-{}-{nonce}",
            std::process::id()
        ));
        let home = root.join("home");
        let aicx_home = home.join(".aicx");
        fs::create_dir_all(aicx_home.join("store/vetcoders/x9bus")).unwrap();
        fs::create_dir_all(aicx_home.join("store/x9bus/macos")).unwrap();

        let checkout = root.join("vetcoders-x9bus");
        let unrelated = root.join("other-repo");
        for (dir, remote) in [
            (&checkout, "https://github.com/vetcoders/x9bus.git"),
            (&unrelated, "https://github.com/Loctree/aicx.git"),
        ] {
            fs::create_dir_all(dir).unwrap();
            assert!(
                crate::git_env::git_command_isolated()
                    .arg("-C")
                    .arg(dir)
                    .args(["init", "--quiet"])
                    .status()
                    .unwrap()
                    .success()
            );
            assert!(
                crate::git_env::git_command_isolated()
                    .arg("-C")
                    .arg(dir)
                    .args(["remote", "add", "origin", remote])
                    .status()
                    .unwrap()
                    .success()
            );
        }

        let disambiguated = resolve_session_project_filters_with_cwd(
            &["x9bus".to_string()],
            &[],
            &aicx_home,
            ProjectMatchMode::Exact,
            Some(&checkout),
        )
        .expect("checkout CWD should disambiguate x9bus");
        assert_eq!(disambiguated, ["vetcoders/x9bus"]);

        let explicit = resolve_session_project_filters_with_cwd(
            &["x9bus/macos".to_string()],
            &[],
            &aicx_home,
            ProjectMatchMode::Exact,
            Some(&checkout),
        )
        .expect("explicit x9bus/macos must stay isolated from CWD");
        assert_eq!(explicit, ["x9bus/macos"]);

        let err = resolve_session_project_filters_with_cwd(
            &["x9bus".to_string()],
            &[],
            &aicx_home,
            ProjectMatchMode::Exact,
            Some(&unrelated),
        )
        .expect_err("unrelated CWD must stay ambiguous");
        match err {
            SessionSurfaceError::InvalidParams { payload, .. } => {
                assert_eq!(payload["error"], "ambiguous_project");
                assert_eq!(
                    payload["candidates"],
                    json!(["vetcoders/x9bus", "x9bus/macos"])
                );
            }
            other => panic!("expected InvalidParams ambiguity, got {other:?}"),
        }

        let _ = fs::remove_dir_all(root);
    }
}
