//! `aicx maintain` — the native scheduled catalog refresh + index runner.
//!
//! One in-process pipeline replaces the shell / Python refresh loops that used
//! to live in launchd plists (and carried API keys with them):
//!
//! 1. take the index lock without waiting (another writer holding it is a
//!    normal outcome: one line, exit 0);
//! 2. hot catalog refresh; a full census only when the catalog is absent;
//! 3. the incremental lexical/semantic index in `Maintain` mode, which follows
//!    the configured embedder.
//!
//! Secrets come from `<AICX_HOME>/secrets.env` (loaded at process start), never
//! from the service definition.
//!
//! 𝚅𝚒𝚋𝚎𝚌𝚛𝚊𝚏𝚝𝚎𝚍. with AI Agents by Vetcoders (c)2024-2026 LibraxisAI

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;

use aicx::session_catalog::CatalogError;

/// `EX_CONFIG` (sysexits.h): a permission problem the operator fixes outside aicx.
const EX_CONFIG: i32 = 78;

#[derive(Debug, Serialize)]
struct MaintainReport<'a> {
    status: &'static str,
    reason: Option<&'a str>,
    catalog_rebuilt: bool,
    catalog_sessions: usize,
    index_lexical_docs: Option<usize>,
    index_unchanged: Option<bool>,
    embedding_paused: bool,
    dense_missing: usize,
    dense_missing_sessions: Vec<aicx::source_index::DenseMissingSession>,
    sources_deferred: Option<usize>,
    pending_count_known: bool,
    pending_census_ms: u64,
    freed_bytes: u64,
    wall_ms: u64,
}

/// Run one maintenance pass. Permission denials on source/home roots end the
/// process with exit code 78 and a single actionable stderr line.
pub(super) fn run_maintain(scheduled: bool, json: bool) -> Result<()> {
    match maintain(scheduled, json) {
        Ok(()) => Ok(()),
        Err(error) => handle_maintain_error(error, scheduled),
    }
}

/// Handle errors from `configure_source_root` or `maintain` with uniform TCC
/// exit-78 semantics and single-line scheduled failure formatting.
pub(super) fn handle_maintain_error(error: anyhow::Error, scheduled: bool) -> Result<()> {
    if is_permission_denied(&error) {
        eprintln!("{}", permission_denied_line(&error));
        std::process::exit(EX_CONFIG)
    }
    if scheduled {
        eprintln!("aicx maintain: failed: {error:#}");
        std::process::exit(1)
    }
    Err(error)
}

fn maintain(scheduled: bool, json: bool) -> Result<()> {
    let started = Instant::now();
    let aicx_home = aicx::aicx_home::resolve()?;
    let lock = match aicx::locks::acquire_exclusive_with_timeout(
        aicx::locks::index_lock_path()?,
        Duration::ZERO,
    ) {
        Ok(lock) => lock,
        Err(error) if is_lock_contention(&error) => {
            emit(
                json,
                &MaintainReport {
                    status: "skipped",
                    reason: Some("another index writer holds the lock"),
                    catalog_rebuilt: false,
                    catalog_sessions: 0,
                    index_lexical_docs: None,
                    index_unchanged: None,
                    embedding_paused: false,
                    dense_missing: 0,
                    dense_missing_sessions: Vec::new(),
                    sources_deferred: None,
                    pending_count_known: false,
                    pending_census_ms: 0,
                    freed_bytes: 0,
                    wall_ms: started.elapsed().as_millis() as u64,
                },
                "aicx maintain: another index writer holds the lock; skipping this run",
            )?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    if scheduled {
        aicx::source_index::check_index_disk_reserve(&aicx_home)?;
    }
    let user_home = aicx::source_path::discovery_home().context("No source home")?;
    let cutoff_ns = super::lookback_cutoff(super::INDEX_CENSUS_HOURS)
        .timestamp_nanos_opt()
        .map(|value| value.max(0) as u128)
        .unwrap_or(0);
    let refresh = aicx::catalog::refresh_hot(&aicx_home, &user_home, cutoff_ns)?;
    let (catalog_rebuilt, catalog_sessions) = if refresh.catalog_present {
        (false, refresh.total_sessions)
    } else {
        let rebuild = aicx::catalog::rebuild_with_progress(&aicx_home, &user_home, |_| {})?;
        (true, rebuild.total_sessions)
    };

    let reporter: Arc<dyn aicx::progress::Reporter> = if scheduled {
        Arc::new(aicx::progress::NoopReporter)
    } else {
        aicx::progress::select_reporter(json)
    };
    let index = aicx::source_index::build_with_mode(
        &aicx_home,
        &[],
        false,
        false,
        aicx::source_index::SourceIndexMode::Maintain,
        reporter,
    )?;
    drop(lock);

    let wall_ms = started.elapsed().as_millis() as u64;
    let mut pause_summary = String::new();
    if !json && index.embedding_paused {
        use std::fmt::Write as _;
        let _ = write!(
            pause_summary,
            " · embedding paused · missing passages={}",
            index.dense_missing
        );
        for session in &index.dense_missing_sessions {
            let _ = write!(
                pause_summary,
                "\n  {} {} — {} missing passage(s)",
                session.agent, session.session_id, session.passages
            );
        }
    }
    emit(
        json,
        &MaintainReport {
            status: "ok",
            reason: index.waiting.or(index.notice.as_deref()),
            catalog_rebuilt,
            catalog_sessions,
            index_lexical_docs: Some(index.lexical_docs),
            index_unchanged: Some(index.unchanged),
            embedding_paused: index.embedding_paused,
            dense_missing: index.dense_missing,
            dense_missing_sessions: index.dense_missing_sessions,
            sources_deferred: Some(index.sources_deferred),
            pending_count_known: index.pending_count_known,
            pending_census_ms: index.pending_census_ms,
            freed_bytes: index.freed_bytes,
            wall_ms,
        },
        &format!(
            "aicx maintain: catalog {catalog_sessions} session(s){} · index {} lexical doc(s){} · deferred={} freed_bytes={} · {wall_ms} ms {}{pause_summary}",
            if catalog_rebuilt { " (rebuilt)" } else { "" },
            index.lexical_docs,
            if index.waiting.is_some() {
                " (waiting for a stable session)"
            } else if index.unchanged {
                " (incremental no-op)"
            } else {
                ""
            },
            if index.pending_count_known {
                index.sources_deferred.to_string()
            } else {
                format!("unknown(min={})", index.sources_deferred)
            },
            index.freed_bytes,
            index.notice.as_deref().unwrap_or_default(),
        ),
    )
}

fn emit(json: bool, report: &MaintainReport<'_>, line: &str) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(report)?);
    } else {
        eprintln!("{line}");
    }
    Ok(())
}

/// The lock module reports a live holder as `timed out acquiring ...`; with a
/// zero wait that is exactly "someone else is writing right now".
fn is_lock_contention(error: &anyhow::Error) -> bool {
    error.to_string().contains("timed out acquiring")
}

fn is_permission_denied(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<io::Error>()
            .is_some_and(|io| io.kind() == io::ErrorKind::PermissionDenied)
            || cause
                .downcast_ref::<CatalogError>()
                .is_some_and(CatalogError::is_permission_denied)
    }) || {
        // Some layers flatten an `io::Error` into text; EPERM (1) and EACCES (13)
        // keep their numeric tail.
        let text = format!("{error:#}");
        text.contains("(os error 1)") || text.contains("(os error 13)")
    }
}

fn permission_denied_line(error: &anyhow::Error) -> String {
    let path: Option<PathBuf> = error
        .chain()
        .find_map(|cause| match cause.downcast_ref::<CatalogError>() {
            Some(CatalogError::Io { path, .. }) => Some(path.clone()),
            _ => None,
        })
        .or_else(aicx::source_path::discovery_home)
        .or_else(|| aicx::aicx_home::resolve().ok());
    let (shown, volumes) = match &path {
        Some(path) => (
            path.display().to_string(),
            if path.starts_with("/Volumes")
                || path
                    .canonicalize()
                    .is_ok_and(|canonical| canonical.starts_with("/Volumes"))
            {
                "path is under /Volumes: the Removable Volumes TCC grant applies"
            } else {
                "path is not under /Volumes"
            },
        ),
        None => ("<unresolved>".to_string(), "path unknown"),
    };
    let exe = std::env::current_exe()
        .map(|exe| exe.display().to_string())
        .unwrap_or_else(|_| "<unknown aicx binary>".to_string());
    format!(
        "aicx maintain: permission denied at {shown} ({volumes}); binary {exe}: grant it Full Disk Access (or Removable Volumes for /Volumes paths) in System Settings > Privacy & Security, or move [sources].root to a readable location"
    )
}
