use anyhow::{Context, Result, anyhow};
use axum::{
    extract::{Query, State, rejection::QueryRejection},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    dashboard::{DashboardRecord, DashboardStats, project_matches_filter},
    sanitize,
};

use super::redacted_json;
use super::{DashboardServerState, ErrorResponse};

/// Lightweight record for browse listing (no search_blob, no detail_text).
#[derive(Debug, Serialize)]
struct BrowseRecord {
    id: usize,
    project: String,
    agent: String,
    date: String,
    time: String,
    kind: String,
    file_name: String,
    relative_path: String,
    absolute_path: String,
    bytes: u64,
    size_human: String,
    modified_utc: String,
    sort_ts: i64,
    entry_count: Option<usize>,
    preview: String,
    session_id: String,
    header: String,
    body: String,
    body_chars_total: usize,
    body_truncated: bool,
}

impl From<&DashboardRecord> for BrowseRecord {
    fn from(r: &DashboardRecord) -> Self {
        Self {
            id: r.id,
            project: r.project.clone(),
            agent: r.agent.clone(),
            date: r.date.clone(),
            time: r.time.clone(),
            kind: r.kind.clone(),
            file_name: r.file_name.clone(),
            relative_path: r.relative_path.clone(),
            absolute_path: r.absolute_path.clone(),
            bytes: r.bytes,
            size_human: r.size_human.clone(),
            modified_utc: r.modified_utc.clone(),
            sort_ts: r.sort_ts,
            entry_count: r.entry_count,
            preview: r.preview.clone(),
            session_id: r.session_id.clone(),
            header: r.header.clone(),
            body: r.preview.clone(),
            body_chars_total: r.body_chars_total,
            body_truncated: r.body_truncated,
        }
    }
}

#[derive(Debug, Serialize)]
struct BrowseResponse {
    ok: bool,
    generated_at: String,
    stats: DashboardStats,
    assumptions: Vec<String>,
    projects: Vec<String>,
    agents: Vec<String>,
    kinds: Vec<String>,
    total: usize,
    records: Vec<BrowseRecord>,
}

#[derive(Debug, Deserialize)]
pub(super) struct BrowseParams {
    project: Option<String>,
    agent: Option<String>,
    kind: Option<String>,
    #[serde(default = "default_browse_sort")]
    sort: String,
    since: Option<String>,
    /// Cap on `records` after filtering and sorting, clamped to
    /// `1..=BROWSE_LIMIT_MAX`. `projects`, `agents`, `kinds` and `stats` still
    /// describe the whole corpus.
    limit: Option<usize>,
    #[serde(default)]
    offset: usize,
    #[serde(default)]
    pub(super) catalog: bool,
}

/// Largest `?limit=` `/api/browse` honors.
const BROWSE_LIMIT_MAX: usize = 400;

fn default_browse_sort() -> String {
    "newest".to_string()
}

fn parse_relative_time(s: &str) -> Option<i64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let now = Utc::now().timestamp();
    let (num, unit) = if let Some(h) = s.strip_suffix('h') {
        (h.parse::<i64>().ok()?, 3600)
    } else if let Some(d) = s.strip_suffix('d') {
        (d.parse::<i64>().ok()?, 86400)
    } else {
        return None;
    };
    // saturate on overflow rather than panic; user input may be adversarial
    Some(now.saturating_sub(num.saturating_mul(unit)))
}

#[derive(Debug, Deserialize)]
pub(super) struct ChunkParams {
    id: Option<usize>,
    path: Option<String>,
}

#[derive(Debug, Serialize)]
struct ChunkResponse {
    ok: bool,
    id: Option<usize>,
    path: String,
    content: String,
    project: String,
    agent: String,
    kind: String,
    date: String,
    bytes: u64,
}

const CATALOG_ID: usize = if usize::BITS < 53 {
    1 << (usize::BITS - 1)
} else {
    (1u64 << 52) as usize
};

fn catalog_id(entry: &crate::catalog::CatalogEntry) -> usize {
    // Stay exactly representable in JavaScript and separate from legacy row numbers.
    let key = format!("{}\0{}", entry.agent, entry.session_id);
    let mut bytes = [0; size_of::<usize>()];
    bytes.copy_from_slice(&blake3::hash(key.as_bytes()).as_bytes()[..size_of::<usize>()]);
    CATALOG_ID | (usize::from_le_bytes(bytes) & (CATALOG_ID - 1))
}

fn catalog_rows(
    config: &super::DashboardServerConfig,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<(i64, crate::catalog::CatalogEntry)>> {
    let scope = config.scope.normalized();
    let home = &config.aicx_home;
    let visibility = crate::visibility::VisibilityPolicy::load_for_home(home)?;
    let mut rows = Vec::new();
    for entry in crate::catalog::read_entries_until(home, cancelled)? {
        anyhow::ensure!(!cancelled(), "browse cancelled");
        let project = entry.project.as_deref().unwrap_or("_unknown");
        if !project_matches_filter(project, scope.project.as_deref())
            || visibility.is_session_hidden(entry.cwd.as_deref(), Some(entry.source_path.as_str()))
        {
            continue;
        }
        let ts = entry
            .source_mtime_ns
            .map(|n| (n / 1_000_000_000) as i64)
            .or_else(|| {
                let date = crate::legacy_archive::expand_compact_date(entry.date.as_deref()?);
                Some(
                    chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                        .ok()?
                        .and_hms_opt(0, 0, 0)?
                        .and_utc()
                        .timestamp(),
                )
            });
        if crate::dashboard::sort_ts_matches_hours_scope(
            ts,
            entry.date.as_deref().unwrap_or_default(),
            scope.hours,
        ) {
            rows.push((ts.unwrap_or_default(), entry));
        }
    }
    Ok(rows)
}

fn catalog_session_by_id(
    config: &super::DashboardServerConfig,
    id: usize,
) -> Result<Option<crate::catalog::CatalogEntry>> {
    let mut matches = catalog_rows(config, &|| false)?
        .into_iter()
        .filter(|(_, entry)| catalog_id(entry) == id);
    let entry = matches.next();
    anyhow::ensure!(matches.next().is_none(), "ambiguous catalog id");
    Ok(entry.map(|(_, entry)| entry))
}

fn catalog_page(
    config: &super::DashboardServerConfig,
    params: BrowseParams,
    cancelled: impl Fn() -> bool,
) -> Result<BrowseResponse> {
    use std::collections::BTreeSet;
    let mut rows = catalog_rows(config, &cancelled)?;
    let mut projects = BTreeSet::new();
    let mut agents = BTreeSet::new();
    let mut days = BTreeSet::new();
    let index = crate::onboarding::inspect_index(&config.aicx_home);
    let hidden = rows.is_empty() && index.catalog_sessions > 0;
    let mut stats = DashboardStats {
        state_loaded: true,
        index_loaded: index.index_exists,
        total_files: rows.len(),
        search_backend: "catalog-live-source".into(),
        ..Default::default()
    };
    let since = params.since.as_deref().and_then(parse_relative_time);
    rows.retain(|(ts, e)| {
        let project = e.project.as_deref().unwrap_or("_unknown");
        projects.insert(project.to_owned());
        agents.insert(e.agent.clone());
        if let Some(day) = &e.date {
            days.insert((project.to_owned(), day.clone()));
        }
        stats.total_bytes = stats
            .total_bytes
            .saturating_add(e.source_len.unwrap_or_default());
        project_matches_filter(project, params.project.as_deref())
            && params
                .agent
                .as_ref()
                .is_none_or(|a| a.eq_ignore_ascii_case(&e.agent))
            && params.kind.as_ref().is_none_or(|k| k == "session")
            && since.is_none_or(|cutoff| *ts >= cutoff)
    });
    stats.total_projects = projects.len();
    stats.total_days = days.len();
    stats.agents_detected = agents.len();
    anyhow::ensure!(!cancelled(), "browse cancelled");
    rows.sort_by(|(a, x), (b, y)| {
        let order = if params.sort == "oldest" {
            a.cmp(b)
        } else {
            b.cmp(a)
        };
        order
            .then_with(|| x.agent.cmp(&y.agent))
            .then_with(|| x.session_id.cmp(&y.session_id))
    });
    let available = (!params.catalog)
        .then(|| crate::source_index::preview_availability(&config.aicx_home))
        .transpose()?;
    let mut total = 0usize;
    let default_limit = if params.catalog { 50 } else { BROWSE_LIMIT_MAX };
    let limit = params
        .limit
        .unwrap_or(default_limit)
        .clamp(1, BROWSE_LIMIT_MAX);
    // Offset counts readable sessions, never raw catalog slots. Only render
    // this page. For older indexes and changed files check visibility live.
    let mut records = Vec::with_capacity(limit);
    for (sort_ts, e) in rows {
        anyhow::ensure!(!cancelled(), "browse cancelled");
        let on_page = total >= params.offset && records.len() < limit;
        let note = if let Some(available) = &available {
            match available(&e) {
                Some(false) => continue,
                Some(true) if !on_page => None,
                None if !on_page => {
                    let Ok((_, frames, _)) =
                        crate::source_index::read_catalog_conversation_at(&config.aicx_home, &e)
                    else {
                        continue;
                    };
                    if !crate::dashboard::has_readable_turn(&frames) {
                        continue;
                    }
                    None
                }
                _ => {
                    let Some(note) = crate::dashboard::read_catalog_conversation_preview(
                        &config.aicx_home,
                        &e,
                        config.preview_chars,
                    ) else {
                        continue;
                    };
                    Some(note)
                }
            }
        } else {
            None
        };
        total += 1;
        if !on_page {
            continue;
        }
        let id = catalog_id(&e);
        let stamp = chrono::DateTime::from_timestamp(sort_ts, 0);
        let date = e.date.unwrap_or_else(|| {
            stamp
                .map(|s| s.date_naive().to_string())
                .unwrap_or_default()
        });
        // A catalog label is display text. Live reads go through the source allowlist.
        let file_name = e
            .source_path
            .rsplit(std::path::is_separator)
            .next()
            .unwrap_or_default()
            .to_owned();
        let project = e.project.unwrap_or_else(|| "_unknown".into());
        let header = if params.catalog {
            String::new()
        } else {
            crate::result_format::result_header(
                &project,
                &e.agent,
                "session",
                &date,
                None,
                &e.session_id,
            )
        };
        let preview = note.as_ref().map(|n| n.preview.clone()).unwrap_or_default();
        records.push(BrowseRecord {
            id,
            project,
            agent: e.agent,
            date,
            time: stamp.map(|s| s.time().to_string()).unwrap_or_default(),
            kind: "session".into(),
            file_name,
            relative_path: e.source_path.clone(),
            absolute_path: e.source_path,
            bytes: e.source_len.unwrap_or_default(),
            size_human: crate::dashboard::human_size(e.source_len.unwrap_or_default()),
            modified_utc: stamp.map(|s| s.to_rfc3339()).unwrap_or_default(),
            sort_ts,
            entry_count: note.as_ref().and_then(|n| n.entry_count),
            preview: preview.clone(),
            session_id: e.session_id,
            header,
            body: preview,
            body_chars_total: note.as_ref().map_or(0, |n| n.body_chars_total),
            body_truncated: note.is_none_or(|n| n.body_truncated),
        });
    }
    anyhow::ensure!(!cancelled(), "browse cancelled");
    Ok(BrowseResponse {
        ok: true,
        generated_at: Utc::now().to_rfc3339(),
        stats,
        assumptions: if hidden {
            vec!["No sessions are visible under the current scope and rules.".into()]
        } else {
            vec![]
        },
        projects: projects.into_iter().collect(),
        agents: agents.into_iter().collect(),
        kinds: vec!["session".into()],
        total,
        records,
    })
}

fn browse_error(error: impl std::fmt::Display) -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        redacted_json(ErrorResponse {
            ok: false,
            error: error.to_string(),
        }),
    )
        .into_response()
}

/// Browse all records with optional server-side filtering.
pub(super) async fn get_browse(
    State(state): State<Arc<DashboardServerState>>,
    params: Result<Query<BrowseParams>, QueryRejection>,
) -> Response {
    let params = match params {
        Ok(Query(p)) => p,
        Err(rejection) => {
            return (
                StatusCode::BAD_REQUEST,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: format!("Invalid query parameters: {rejection}"),
                }),
            )
                .into_response();
        }
    };

    if params.catalog || crate::catalog::sessions_path_for(&state.config.aicx_home).is_file() {
        // Dropping the request closes the receiver. A blocking worker is
        // otherwise detached on disconnect and would keep reading previews.
        let (reply, result) = tokio::sync::oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let page = catalog_page(&state.config, params, || reply.is_closed());
            let _ = reply.send(page);
        });
        return match result.await {
            Ok(Ok(page)) => redacted_json(page).into_response(),
            Ok(Err(e)) => browse_error(e),
            Err(e) => browse_error(e),
        };
    }

    let snapshot = match state.snapshot.try_read() {
        Ok(snapshot) => snapshot,
        Err(_) => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: "still_reading".to_string(),
                }),
            )
                .into_response();
        }
    };
    let visibility =
        match crate::visibility::VisibilityPolicy::load_for_home(&state.config.aicx_home) {
            Ok(policy) => policy,
            Err(error) => {
                return browse_error(format!(
                    "Cannot load .aicxignore policy for legacy browse: {error}"
                ));
            }
        };
    let since_ts = params.since.as_deref().and_then(parse_relative_time);
    let mut visible_projects = std::collections::BTreeSet::new();
    let mut visible_agents = std::collections::BTreeSet::new();
    let mut visible_kinds = std::collections::BTreeSet::new();
    let mut visible_days = std::collections::BTreeSet::new();
    let mut stats = snapshot.stats.clone();
    stats.total_files = 0;
    stats.total_bytes = 0;
    stats.total_entries_estimate = 0;

    let mut records: Vec<BrowseRecord> = snapshot
        .payload
        .records
        .iter()
        .filter(|r| {
            !visibility.is_store_path_hidden(&state.config.aicx_home.join(&r.relative_path))
        })
        .inspect(|r| {
            visible_projects.insert(r.project.clone());
            visible_agents.insert(r.agent.clone());
            visible_kinds.insert(r.kind.clone());
            if !r.date.is_empty() {
                visible_days.insert((r.project.clone(), r.date.clone()));
            }
            stats.total_files += 1;
            stats.total_bytes = stats.total_bytes.saturating_add(r.bytes);
            stats.total_entries_estimate = stats
                .total_entries_estimate
                .saturating_add(r.entry_count.unwrap_or(0));
        })
        .filter(|r| {
            if let Some(ref p) = params.project
                && !project_matches_filter(&r.project, Some(p))
            {
                return false;
            }
            if let Some(ref a) = params.agent
                && !r.agent.eq_ignore_ascii_case(a)
            {
                return false;
            }
            if let Some(ref k) = params.kind
                && r.kind != *k
            {
                return false;
            }
            if let Some(ts) = since_ts
                && r.sort_ts < ts
            {
                return false;
            }
            true
        })
        .map(BrowseRecord::from)
        .collect();
    stats.total_projects = visible_projects.len();
    stats.total_days = visible_days.len();
    stats.agents_detected = visible_agents.len();

    match params.sort.as_str() {
        "oldest" => records.sort_by_key(|r| r.sort_ts),
        _ => records.sort_by_key(|b| std::cmp::Reverse(b.sort_ts)),
    }
    let total = records.len();
    let records = records
        .into_iter()
        .skip(params.offset)
        .take(
            params
                .limit
                .unwrap_or(BROWSE_LIMIT_MAX)
                .clamp(1, BROWSE_LIMIT_MAX),
        )
        .collect();

    (
        StatusCode::OK,
        redacted_json(BrowseResponse {
            ok: true,
            total,
            generated_at: snapshot.payload.generated_at.clone(),
            stats,
            assumptions: snapshot.assumptions.clone(),
            projects: visible_projects.into_iter().collect(),
            agents: visible_agents.into_iter().collect(),
            kinds: visible_kinds.into_iter().collect(),
            records,
        }),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub(super) struct DetailParams {
    id: usize,
    /// Expand: reread the whole session instead of the bounded scan detail.
    full: Option<String>,
}

#[derive(Debug, Serialize)]
struct DetailResponse {
    ok: bool,
    id: usize,
    detail_text: String,
}

/// Fetch detail_text for a single record by id.
pub(super) async fn get_detail(
    State(state): State<Arc<DashboardServerState>>,
    params: Result<Query<DetailParams>, QueryRejection>,
) -> Response {
    let Query(params) = match params {
        Ok(q) => q,
        Err(rejection) => {
            return (
                StatusCode::BAD_REQUEST,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: format!("Invalid query parameters: {rejection}"),
                }),
            )
                .into_response();
        }
    };

    if params.id >= CATALOG_ID {
        let id = params.id;
        let result = tokio::task::spawn_blocking(move || -> Result<_> {
            let Some(entry) = catalog_session_by_id(&state.config, id)? else {
                return Ok(None);
            };
            let home = &state.config.aicx_home;
            Ok(if super::intents::truthy(&params.full) {
                crate::dashboard::read_catalog_conversation_full(home, &entry)
            } else {
                crate::dashboard::read_catalog_detail(home, &entry)
            })
        })
        .await;
        return match result {
            Ok(Ok(Some(detail_text))) => redacted_json(DetailResponse {
                ok: true,
                id,
                detail_text,
            })
            .into_response(),
            Ok(Ok(None)) => (
                StatusCode::NOT_FOUND,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: "Session unavailable".into(),
                }),
            )
                .into_response(),
            Ok(Err(e)) => browse_error(e),
            Err(e) => browse_error(e),
        };
    }
    let snapshot = state.snapshot.read().await;
    let visibility =
        match crate::visibility::VisibilityPolicy::load_for_home(&state.config.aicx_home) {
            Ok(policy) => policy,
            Err(error) => {
                return browse_error(format!(
                    "Cannot load .aicxignore policy for legacy detail: {error}"
                ));
            }
        };
    // Record IDs are 1-based (assigned during the legacy archive scan), so look up by
    // matching the id field rather than using it as a raw array index.
    if let Some(record) = snapshot
        .payload
        .records
        .iter()
        .find(|r| r.id == params.id)
        .filter(|r| {
            !visibility.is_store_path_hidden(&state.config.aicx_home.join(&r.relative_path))
        })
    {
        let bounded = record.detail_text.clone();
        // The scan detail stops at 80 turns / 32k chars even when the preview
        // did not, so Expand always rereads a catalog session in full.
        let full_source = super::intents::truthy(&params.full).then(|| record.clone());
        drop(snapshot);
        let detail_text = match full_source {
            Some(record) => {
                let aicx_home = state.config.aicx_home.clone();
                tokio::task::spawn_blocking(move || {
                    crate::dashboard::read_record_full_text(&aicx_home, &record)
                })
                .await
                .ok()
                .flatten()
                .unwrap_or(bounded)
            }
            None => bounded,
        };
        (
            StatusCode::OK,
            redacted_json(DetailResponse {
                ok: true,
                id: params.id,
                detail_text,
            }),
        )
            .into_response()
    } else {
        (
            StatusCode::NOT_FOUND,
            redacted_json(ErrorResponse {
                ok: false,
                error: format!("Record id {} not found", params.id),
            }),
        )
            .into_response()
    }
}

pub(super) async fn get_chunk(
    State(state): State<Arc<DashboardServerState>>,
    params: Result<Query<ChunkParams>, QueryRejection>,
) -> Response {
    let Query(params) = match params {
        Ok(q) => q,
        Err(rejection) => {
            return (
                StatusCode::BAD_REQUEST,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: format!("Invalid query parameters: {rejection}"),
                }),
            )
                .into_response();
        }
    };

    if let Some(id) = params.id.filter(|id| *id >= CATALOG_ID) {
        // Catalog IDs refer to sessions outside the legacy card store. Read
        // their scoped, redacted conversation, never the raw provider file.
        let result = tokio::task::spawn_blocking(move || -> Result<_> {
            let Some(entry) = catalog_session_by_id(&state.config, id)? else {
                return Ok(None);
            };
            let Some(content) =
                crate::dashboard::read_catalog_conversation_full(&state.config.aicx_home, &entry)
            else {
                return Ok(None);
            };
            Ok(Some(ChunkResponse {
                ok: true,
                id: Some(id),
                path: entry.source_path,
                bytes: content.len() as u64,
                content,
                project: entry.project.unwrap_or_else(|| "_unknown".into()),
                agent: entry.agent,
                kind: "session".into(),
                date: entry.date.unwrap_or_default(),
            }))
        })
        .await;
        return match result {
            Ok(Ok(Some(chunk))) => redacted_json(chunk).into_response(),
            Ok(Ok(None)) => (
                StatusCode::NOT_FOUND,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: "Session unavailable".into(),
                }),
            )
                .into_response(),
            Ok(Err(e)) => browse_error(e),
            Err(e) => browse_error(e),
        };
    }

    let snapshot = state.snapshot.read().await;
    let aicx_home = &state.config.aicx_home;

    let record = if let Some(id) = params.id {
        snapshot.payload.records.iter().find(|r| r.id == id)
    } else if let Some(ref rel_path) = params.path {
        snapshot
            .payload
            .records
            .iter()
            .find(|r| r.relative_path == *rel_path)
    } else {
        return (
            StatusCode::BAD_REQUEST,
            redacted_json(ErrorResponse {
                ok: false,
                error: "Either 'id' or 'path' parameter is required".to_string(),
            }),
        )
            .into_response();
    };

    let visibility = match crate::visibility::VisibilityPolicy::load_for_home(aicx_home) {
        Ok(policy) => policy,
        Err(error) => {
            return browse_error(format!(
                "Cannot load .aicxignore policy for legacy chunk: {error}"
            ));
        }
    };

    let Some(record) =
        record.filter(|r| !visibility.is_store_path_hidden(&aicx_home.join(&r.relative_path)))
    else {
        return (
            StatusCode::NOT_FOUND,
            redacted_json(ErrorResponse {
                ok: false,
                error: "Chunk not found".to_string(),
            }),
        )
            .into_response();
    };

    let file_path = aicx_home.join(&record.relative_path);
    let file_path = match resolve_bounded_path(aicx_home, &file_path) {
        Ok(p) => p,
        Err(err) => {
            return (
                StatusCode::FORBIDDEN,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: format!("Path resolution rejected: {err}"),
                }),
            )
                .into_response();
        }
    };

    let content = match sanitize::read_to_string_validated(&file_path) {
        Ok(c) => crate::redact::redact_secrets(&c),
        Err(err) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                redacted_json(ErrorResponse {
                    ok: false,
                    error: format!("Failed to read chunk: {err}"),
                }),
            )
                .into_response();
        }
    };

    (
        StatusCode::OK,
        redacted_json(ChunkResponse {
            ok: true,
            id: Some(record.id),
            path: record.relative_path.clone(),
            content,
            project: record.project.clone(),
            agent: record.agent.clone(),
            kind: record.kind.clone(),
            date: record.date.clone(),
            bytes: record.bytes,
        }),
    )
        .into_response()
}

fn resolve_bounded_path(root: &Path, target: &Path) -> Result<PathBuf> {
    let target_str = target.to_string_lossy();
    if target_str.contains("..") {
        return Err(anyhow!("Path contains traversal sequence"));
    }

    let canonical_root = root
        .canonicalize()
        .with_context(|| format!("Cannot canonicalize AICX home: {}", root.display()))?;

    if !target.exists() {
        return Err(anyhow!("Path does not exist: {}", target.display()));
    }

    let canonical_target = target
        .canonicalize()
        .with_context(|| format!("Cannot canonicalize target: {}", target.display()))?;

    if !canonical_target.starts_with(&canonical_root) {
        return Err(anyhow!(
            "Path escapes AICX home: {} is not under {}",
            canonical_target.display(),
            canonical_root.display()
        ));
    }

    Ok(canonical_target)
}
