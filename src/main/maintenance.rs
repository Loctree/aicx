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
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::Serialize;

use aicx::session_catalog::CatalogError;

/// `EX_CONFIG` (sysexits.h): a permission problem the operator fixes outside aicx.
const EX_CONFIG: i32 = 78;

/// Hard minimum free-space floor (256 MiB) before `maintain` refreshes the
/// catalog or writes a new Tantivy generation.
const MIN_MAINTAIN_FREE_BYTES: u64 = 256 * 1024 * 1024;
/// Extra headroom above the size of the live `CURRENT` generation (64 MiB) so
/// building the next immutable generation beside `CURRENT` does not exhaust the
/// disk mid-commit (`ENOSPC`).
const MAINTAIN_HEADROOM_PADDING_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Serialize)]
struct MaintainReport {
    status: &'static str,
    reason: Option<&'static str>,
    catalog_rebuilt: bool,
    catalog_sessions: usize,
    index_lexical_docs: Option<usize>,
    index_unchanged: Option<bool>,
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
    maintain_with_min_free_bytes(scheduled, json, MIN_MAINTAIN_FREE_BYTES)
}

fn maintain_with_min_free_bytes(scheduled: bool, json: bool, min_free_bytes: u64) -> Result<()> {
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
                    wall_ms: started.elapsed().as_millis() as u64,
                },
                "aicx maintain: another index writer holds the lock; skipping this run",
            )?;
            return Ok(());
        }
        Err(error) => return Err(error),
    };

    if let Some(avail) = available_disk_bytes(&aicx_home) {
        let required = required_maintain_free_bytes(&aicx_home, min_free_bytes);
        if avail < required {
            drop(lock);
            let avail_mib = avail / (1024 * 1024);
            let required_mib = required.div_ceil(1024 * 1024);
            emit(
                json,
                &MaintainReport {
                    status: "skipped",
                    reason: Some("insufficient free disk space"),
                    catalog_rebuilt: false,
                    catalog_sessions: 0,
                    index_lexical_docs: None,
                    index_unchanged: None,
                    wall_ms: started.elapsed().as_millis() as u64,
                },
                &format!(
                    "aicx maintain: insufficient free disk space at {} ({avail_mib} MiB available, need at least {required_mib} MiB); skipping this run",
                    aicx_home.display()
                ),
            )?;
            return Ok(());
        }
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
    emit(
        json,
        &MaintainReport {
            status: "ok",
            reason: None,
            catalog_rebuilt,
            catalog_sessions,
            index_lexical_docs: Some(index.lexical_docs),
            index_unchanged: Some(index.unchanged),
            wall_ms,
        },
        &format!(
            "aicx maintain: catalog {catalog_sessions} session(s){} · index {} lexical doc(s){} · {wall_ms} ms",
            if catalog_rebuilt { " (rebuilt)" } else { "" },
            index.lexical_docs,
            if index.unchanged {
                " (incremental no-op)"
            } else {
                ""
            },
        ),
    )
}

fn emit(json: bool, report: &MaintainReport, line: &str) -> Result<()> {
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

fn existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if candidate.exists() {
            return Some(candidate.to_path_buf());
        }
        current = candidate.parent();
    }
    None
}

#[cfg(unix)]
fn available_disk_bytes(path: &Path) -> Option<u64> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let probe = existing_ancestor(path)?;
    let c_path = CString::new(probe.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return None;
    }
    let bytes = u128::from(stat.f_bavail).saturating_mul(u128::from(stat.f_frsize));
    Some(bytes.min(u128::from(u64::MAX)) as u64)
}

#[cfg(not(unix))]
fn available_disk_bytes(_path: &Path) -> Option<u64> {
    None
}

fn required_maintain_free_bytes(aicx_home: &Path, floor_bytes: u64) -> u64 {
    let current_bytes = current_hybrid_generation_bytes(aicx_home);
    current_bytes
        .saturating_add(MAINTAIN_HEADROOM_PADDING_BYTES)
        .max(floor_bytes)
}

fn current_hybrid_generation_bytes(aicx_home: &Path) -> u64 {
    let hybrid_root = aicx_home.join("indexed").join("_all").join("hybrid");
    let pointer = hybrid_root.join("CURRENT");
    let Ok(name) = std::fs::read_to_string(pointer) else {
        return 0;
    };
    let name = name.trim();
    if name.is_empty() || name.contains(['/', '\\', '\0']) || name == "." || name == ".." {
        return 0;
    }
    let gen_dir = hybrid_root.join("generations").join(name);
    shallow_dir_bytes(&gen_dir, 2)
}

fn shallow_dir_bytes(dir: &Path, depth: usize) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_file() {
            if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        } else if file_type.is_dir() && depth > 0 {
            total = total.saturating_add(shallow_dir_bytes(&entry.path(), depth - 1));
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn maintain_skips_cleanly_when_free_disk_space_is_below_floor() {
        let root =
            std::env::temp_dir().join(format!("aicx-maintain-disk-guard-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let previous = std::env::var_os("AICX_HOME");
        unsafe {
            std::env::set_var("AICX_HOME", &root);
        }

        let avail = available_disk_bytes(&root).expect("statvfs must succeed on temp_dir");
        assert!(avail > 0);
        // Require 1 byte more than actually available so the pre-flight guard
        // triggers deterministically without filling the host filesystem.
        maintain_with_min_free_bytes(true, true, avail.saturating_add(1))
            .expect("low-disk pre-flight must skip cleanly instead of failing or looping");
        assert!(
            !root.join("catalog/sessions.jsonl").exists(),
            "low-disk pre-flight must bail before touching catalog or index"
        );

        match previous {
            Some(value) => unsafe { std::env::set_var("AICX_HOME", value) },
            None => unsafe { std::env::remove_var("AICX_HOME") },
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
