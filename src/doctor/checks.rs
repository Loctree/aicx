//! Diagnostic checks and the doctor run orchestrator.
//!
//! `run` is the CLI entrypoint and picks between two contracts:
//!
//! - **fast health** (`deep = false`): bounded metadata / lease / manifest
//!   reads plus sampled invariants under an explicit filesystem-call budget
//!   ([`FAST_HEALTH_FS_BUDGET`]) — never a recursive payload scan, so the
//!   first result lands well under two seconds even on a multi-gigabyte
//!   store. Facts the fast pass cannot prove within the budget are reported
//!   as `Unknown` together with the exact deep command; unknown is never
//!   upgraded to healthy.
//! - **deep forensics** (`deep = true`): every integrity check plus the
//!   requested remediations, wrapped in progress phases with heartbeats,
//!   an explicit estimated scope, and cooperative cancellation.
//!
//! `run_at` keeps the historical silent-deep contract for in-crate callers
//! (cleanup orchestration, the API boundary, and tests).

use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::legacy_archive;
use crate::legacy_archive::canonical_projection::StageInventoryEntry;
use crate::progress::{Heartbeat, NoopReporter, Phase, Reporter};
use crate::sanitize;
use crate::validation::{is_valid_repo_bucket_name, is_valid_repo_project_slug};

use super::quarantine::{
    apply_empty_body_quarantine, empty_body_report, quarantine_bucket,
    quarantine_bucket_with_timestamp, render_prune_empty_bodies_script,
    render_rebuild_sidecars_script,
};
use super::report::max_severity;
use super::types::{CheckResult, DoctorOptions, DoctorReport, Severity, doctor_home_label};

/// CLI doctor/health entrypoint (only `main.rs` calls this).
///
/// `deep = false` runs the bounded fast health pass; `deep = true` runs the
/// full forensic pass with progress reported through `reporter` and
/// cooperative cancellation via `cancel`. Returns `Ok(None)` when the run
/// was cancelled — every completed phase remains valid, nothing was left in
/// an unrecoverable state (deep checks are read-only; remediations are
/// recoverable quarantine moves that either completed or did not start).
pub async fn run(
    base_override: Option<&Path>,
    opts: &DoctorOptions,
    deep: bool,
    reporter: Arc<dyn Reporter>,
    cancel: Arc<AtomicBool>,
) -> Result<Option<DoctorReport>> {
    let base = match base_override {
        Some(base) => base.to_path_buf(),
        None => crate::aicx_home::ensure().context("Failed to resolve AICX home")?,
    };
    if deep {
        run_deep_impl(&base, opts, reporter, cancel).await
    } else {
        let mut budget = FsBudget::new(FAST_HEALTH_FS_BUDGET);
        Ok(Some(run_fast_impl(&base, opts, &mut budget).await))
    }
}

/// Historical silent-deep contract: full checks, no progress surface, not
/// cancellable. Kept stable for cleanup orchestration, `api.rs`, and tests.
pub async fn run_at(base: &Path, opts: &DoctorOptions) -> Result<DoctorReport> {
    let report = run_deep_impl(
        base,
        opts,
        Arc::new(NoopReporter),
        Arc::new(AtomicBool::new(false)),
    )
    .await?;
    Ok(report.expect("doctor run without a cancel source cannot be cancelled"))
}

/// Poll-based cancellable wrapper for a blocking, read-only check. The check
/// runs on a helper thread; on cancellation the thread is abandoned (it
/// finishes in the background — checks never write, so abandonment cannot
/// corrupt state) and `None` is returned immediately.
fn run_check_cancellable<T: Send + 'static>(
    cancel: &AtomicBool,
    f: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let handle = std::thread::spawn(f);
    loop {
        if handle.is_finished() {
            return match handle.join() {
                Ok(value) => Some(value),
                Err(panic) => std::panic::resume_unwind(panic),
            };
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Bounded estimate of canonical-chunk scope from `index.json` alone (one
/// file read, no store traversal). `None` when the manifest is missing or
/// unreadable — callers must report "unknown", never guess.
fn index_tuple_count(base: &Path) -> Option<usize> {
    let raw = sanitize::read_to_string_validated(&base.join("index.json")).ok()?;
    let index = serde_json::from_str::<legacy_archive::StoreIndex>(&raw).ok()?;
    let mut tuples = 0usize;
    for (_, project_index) in index.projects {
        for (_, agent_index) in project_index.agents {
            tuples += agent_index.dates.len();
        }
    }
    Some(tuples)
}

async fn run_deep_impl(
    base: &Path,
    opts: &DoctorOptions,
    reporter: Arc<dyn Reporter>,
    cancel: Arc<AtomicBool>,
) -> Result<Option<DoctorReport>> {
    let estimated_tuples = index_tuple_count(base);

    // Local shorthand: run one blocking check inside the current phase or
    // bail out of the whole deep run on cancellation, closing the phase and
    // stopping its heartbeat first.
    macro_rules! check {
        ($phase:expr, $hb:expr, $f:expr) => {
            match run_check_cancellable(cancel.as_ref(), $f) {
                Some(value) => value,
                None => {
                    $hb.stop();
                    $phase.finish_err("cancelled by operator", None);
                    return Ok(None);
                }
            }
        };
    }

    // ---- doctor_quick: bounded checks (no store traversal) ----
    let phase = Phase::start(reporter.clone(), "doctor_quick", Some(9));
    let hb = Heartbeat::spawn_with_backoff(
        phase.clone(),
        Duration::from_millis(500),
        Duration::from_secs(5),
    );
    let aicx_home = check_aicx_home(base);
    phase.tick(1);
    let mut state = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_state(&base))
    };
    phase.tick(2);
    if cancel.load(Ordering::Relaxed) {
        hb.stop();
        phase.finish_err("cancelled by operator", None);
        return Ok(None);
    }
    let mut steer_lance = check_steer_lance(base).await;
    phase.tick(3);
    let mut steer_bm25 = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_steer_bm25(&base))
    };
    phase.tick(4);
    let mut semantic_health = {
        let opts = opts.clone();
        let home = base.to_path_buf();
        check!(phase, hb, move || check_semantic_health(&opts, &home, true))
    };
    phase.tick(5);
    let mut embedder_warmth = {
        let opts = opts.clone();
        check!(phase, hb, move || check_embedder_warmth(&opts))
    };
    phase.tick(6);
    let mut corpus_buckets = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_corpus_buckets(&base))
    };
    phase.tick(7);
    let binary_pair = check!(phase, hb, check_binary_pair);
    phase.tick(8);
    let http_auth_token = check_http_auth_token();
    phase.tick(9);
    hb.stop();
    phase.finish_ok("bounded checks complete");

    // ---- doctor_store_scan: recursive canonical-store inventory ----
    let scope_summary = match estimated_tuples {
        Some(tuples) => format!("estimated scope: {tuples} chunk tuple(s) per index.json"),
        None => "estimated scope: unknown (no readable index.json)".to_string(),
    };
    let phase = Phase::start(
        reporter.clone(),
        "doctor_store_scan",
        estimated_tuples.map(|t| t as u64),
    );
    let hb = Heartbeat::spawn_with_backoff(
        phase.clone(),
        Duration::from_millis(500),
        Duration::from_secs(10),
    );
    let mut canonical_store = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_canonical_store(&base))
    };
    hb.stop();
    phase.finish_ok(format!("{}; {scope_summary}", canonical_store.detail));

    // ---- doctor_index_scan: semantic index freshness + consistency ----
    let phase = Phase::start(reporter.clone(), "doctor_index_scan", Some(2));
    let hb = Heartbeat::spawn_with_backoff(
        phase.clone(),
        Duration::from_millis(500),
        Duration::from_secs(10),
    );
    let mut index_freshness = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_index_freshness(&base))
    };
    phase.tick(1);
    let mut index_consistency = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_index_consistency(&base))
    };
    phase.tick(2);
    hb.stop();
    phase.finish_ok("index scans complete");

    // ---- doctor_content_scan: sidecars, noise, payload-level checks ----
    let phase = Phase::start(reporter.clone(), "doctor_content_scan", Some(5));
    let hb = Heartbeat::spawn_with_backoff(
        phase.clone(),
        Duration::from_millis(500),
        Duration::from_secs(10),
    );
    let mut sidecars = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_sidecar_coverage(&base))
    };
    phase.tick(1);
    let mut noise_health = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_noise_health(&base))
    };
    phase.tick(2);
    let mut empty_body_chunks = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_empty_body_chunks(&base))
    };
    phase.tick(3);
    let mut content_dedup = if opts.check_dedup {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_content_dedup(&base))
    } else {
        CheckResult {
            name: "content_dedup".to_string(),
            severity: Severity::Green,
            detail: "not requested".to_string(),
            recommendation: None,
        }
    };
    phase.tick(4);
    let mut context_corpus = {
        let base = base.to_path_buf();
        check!(phase, hb, move || check_context_corpus(&base))
    };
    phase.tick(5);
    hb.stop();
    phase.finish_ok("content scans complete");
    let mut fixes_applied = Vec::new();
    let wants_fixes = opts.rebuild_steer_index
        || opts.fix_buckets
        || opts.migrate_identities
        || (opts.prune_empty_bodies && opts.apply_prune_empty_bodies);
    let mut fix_phase = if wants_fixes {
        let phase = Phase::start(reporter.clone(), "doctor_fix", None);
        let hb = Heartbeat::spawn_with_backoff(
            phase.clone(),
            Duration::from_millis(500),
            Duration::from_secs(10),
        );
        Some((phase, hb))
    } else {
        None
    };
    // Cooperative cancel point between remediation blocks: each block is a
    // recoverable quarantine/rebuild that either completed or did not start.
    macro_rules! fix_cancel_point {
        () => {
            if cancel.load(Ordering::Relaxed) {
                if let Some((phase, hb)) = fix_phase.take() {
                    hb.stop();
                    phase.finish_err("cancelled by operator", None);
                }
                return Ok(None);
            }
        };
    }
    fix_cancel_point!();
    let rebuild_sidecars_script = if opts.rebuild_sidecars {
        Some(render_rebuild_sidecars_script(base)?)
    } else {
        None
    };
    let prune_empty_bodies_script = if opts.prune_empty_bodies && !opts.apply_prune_empty_bodies {
        Some(render_prune_empty_bodies_script(base)?)
    } else {
        None
    };
    let apply_empty_bodies = opts.prune_empty_bodies && opts.apply_prune_empty_bodies;

    if opts.rebuild_steer_index
        && (steer_lance.severity == Severity::Critical || steer_bm25.severity == Severity::Critical)
    {
        match attempt_steer_rebuild(base).await {
            Ok(msg) => fixes_applied.push(msg),
            Err(e) => fixes_applied.push(format!("rebuild attempted but failed: {e}")),
        }
    }

    if opts.fix_buckets {
        let store_root = base.join("store");
        let dry = opts.dry_run;
        let prefix = if dry { "[dry-run] " } else { "" };
        match scan_corpus_buckets(&store_root) {
            Ok(suspicious) if suspicious.is_empty() => {
                fixes_applied.push("no suspicious corpus buckets to quarantine".to_string());
            }
            Ok(suspicious) => {
                let timestamp = chrono::Utc::now().format("%Y%m%d_%H%M%S").to_string();
                let single_bucket = suspicious.len() == 1;
                for bucket_name in &suspicious {
                    if dry {
                        fixes_applied.push(format!(
                            "{prefix}would quarantine corpus bucket `{bucket_name}`"
                        ));
                        continue;
                    }
                    let result = if single_bucket {
                        quarantine_bucket(&store_root, bucket_name)
                    } else {
                        quarantine_bucket_with_timestamp(&store_root, bucket_name, &timestamp)
                    };
                    match result {
                        Ok(dst) => fixes_applied.push(format!(
                            "quarantined corpus bucket `{bucket_name}` to {}",
                            dst.display()
                        )),
                        Err(e) => fixes_applied.push(format!(
                            "failed to quarantine corpus bucket `{bucket_name}`: {e}"
                        )),
                    }
                }
            }
            Err(e) => fixes_applied.push(format!("{prefix}bucket scan skipped: {e}")),
        }

        // Same recoverable-quarantine contract for dead canonical-projection
        // stages: rename into `<base>/quarantine/projection-stages-<ts>/`
        // with a restore manifest. Live/stale/unproven owners are left in
        // place — doctor never force-kills and never deletes.
        match super::quarantine::quarantine_projection_stages_at(base, dry) {
            Ok(stage_report) => {
                if stage_report.moved.is_empty()
                    && stage_report.failures.is_empty()
                    && stage_report.left_in_place.is_empty()
                {
                    fixes_applied.push("no canonical-projection stages to quarantine".to_string());
                } else {
                    fixes_applied.extend(stage_report.moved);
                    for line in stage_report.left_in_place {
                        fixes_applied.push(format!("left projection stage in place — {line}"));
                    }
                    for line in stage_report.failures {
                        fixes_applied
                            .push(format!("failed to quarantine projection stage — {line}"));
                    }
                    if let Some(manifest_path) = stage_report.manifest_path {
                        fixes_applied.push(format!(
                            "wrote projection-stage quarantine manifest {}",
                            manifest_path.display()
                        ));
                    }
                }
            }
            Err(e) => {
                fixes_applied.push(format!("{prefix}projection-stage quarantine skipped: {e}"));
            }
        }
    }

    if opts.migrate_identities {
        let apply_identities = opts.apply_migrate_identities;
        match crate::legacy_archive::migration::run_identity_migration_at(base, apply_identities) {
            Ok(outcome) => {
                let prefix = if outcome.applied { "" } else { "[dry-run] " };
                fixes_applied.push(format!(
                    "{prefix}identity migration: {} index key rename(s), {} store dir rename(s), {} card alias(es) [annotate-only], {} typo-twin pair(s) [report-only], {} conflict(s)",
                    outcome.manifest.index_key_renames.len(),
                    outcome.manifest.dir_renames.len(),
                    outcome.manifest.card_aliases.len(),
                    outcome.manifest.typo_twins.len(),
                    outcome.manifest.conflicts.len(),
                ));
                fixes_applied.push(format!(
                    "identity migration manifest: {}",
                    outcome.manifest_path.display()
                ));
                fixes_applied.push(format!(
                    "identity migration report: {}",
                    outcome.report_path.display()
                ));
                if !apply_identities {
                    fixes_applied.push(
                        "run `aicx doctor --migrate-identities --apply` to execute the planned renames"
                            .to_string(),
                    );
                }
            }
            Err(e) => fixes_applied.push(format!("identity migration skipped: {e}")),
        }
    }

    if apply_empty_bodies {
        match apply_empty_body_quarantine(base) {
            Ok(report) if report.moved_chunks == 0 && report.failures.is_empty() => {
                fixes_applied.push("no empty-body chunks to quarantine".to_string());
            }
            Ok(report) => {
                if report.moved_chunks > 0 {
                    let quarantine_root = report
                        .quarantine_root
                        .as_ref()
                        .map(|path| path.display().to_string())
                        .unwrap_or_else(|| "unknown quarantine root".to_string());
                    fixes_applied.push(format!(
                        "quarantined {} empty-body chunk(s) and {} sidecar(s) to {}",
                        report.moved_chunks, report.moved_sidecars, quarantine_root
                    ));
                    if let Some(manifest_path) = report.manifest_path {
                        fixes_applied.push(format!(
                            "wrote quarantine manifest {}",
                            manifest_path.display()
                        ));
                    }
                }
                for failure in report.failures.iter().take(10) {
                    fixes_applied.push(format!("failed to quarantine empty-body chunk: {failure}"));
                }
                if report.failures.len() > 10 {
                    fixes_applied.push(format!(
                        "additional empty-body quarantine failures omitted: {}",
                        report.failures.len() - 10
                    ));
                }
            }
            Err(e) => fixes_applied.push(format!("empty-body quarantine skipped: {e}")),
        }
    }

    if let Some((phase, hb)) = fix_phase.take() {
        hb.stop();
        phase.finish_ok(format!("{} remediation line(s)", fixes_applied.len()));
    }

    if opts.rebuild_steer_index
        || opts.fix_buckets
        || apply_empty_bodies
        || (opts.migrate_identities && opts.apply_migrate_identities)
    {
        let phase = Phase::start(reporter.clone(), "doctor_recheck", Some(13));
        let hb = Heartbeat::spawn_with_backoff(
            phase.clone(),
            Duration::from_millis(500),
            Duration::from_secs(10),
        );
        canonical_store = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_canonical_store(&base))
        };
        phase.tick(1);
        if cancel.load(Ordering::Relaxed) {
            hb.stop();
            phase.finish_err("cancelled by operator", None);
            return Ok(None);
        }
        steer_lance = check_steer_lance(base).await;
        phase.tick(2);
        steer_bm25 = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_steer_bm25(&base))
        };
        phase.tick(3);
        state = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_state(&base))
        };
        phase.tick(4);
        sidecars = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_sidecar_coverage(&base))
        };
        phase.tick(5);
        corpus_buckets = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_corpus_buckets(&base))
        };
        phase.tick(6);
        noise_health = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_noise_health(&base))
        };
        phase.tick(7);
        semantic_health = {
            let opts = opts.clone();
            let home = base.to_path_buf();
            check!(phase, hb, move || check_semantic_health(&opts, &home, true))
        };
        phase.tick(8);
        index_freshness = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_index_freshness(&base))
        };
        phase.tick(9);
        index_consistency = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_index_consistency(&base))
        };
        phase.tick(10);
        embedder_warmth = {
            let opts = opts.clone();
            check!(phase, hb, move || check_embedder_warmth(&opts))
        };
        phase.tick(11);
        empty_body_chunks = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_empty_body_chunks(&base))
        };
        phase.tick(12);
        content_dedup = if opts.check_dedup {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_content_dedup(&base))
        } else {
            content_dedup
        };
        context_corpus = {
            let base = base.to_path_buf();
            check!(phase, hb, move || check_context_corpus(&base))
        };
        phase.tick(13);
        hb.stop();
        phase.finish_ok("post-fix recheck complete");
    }

    let sidecar_coverage = sidecars.clone();
    let continuity_freshness = {
        let base = base.to_path_buf();
        check_continuity_freshness(&base)
    };

    let overall = max_severity(&[
        canonical_store.severity,
        steer_lance.severity,
        steer_bm25.severity,
        state.severity,
        sidecars.severity,
        corpus_buckets.severity,
        noise_health.severity,
        semantic_health.severity,
        index_freshness.severity,
        index_consistency.severity,
        embedder_warmth.severity,
        empty_body_chunks.severity,
        content_dedup.severity,
        context_corpus.severity,
        continuity_freshness.severity,
    ]);

    Ok(Some(DoctorReport {
        schema_version: 2,
        canonical_store,
        steer_lance,
        steer_bm25,
        state,
        sidecars,
        corpus_buckets,
        noise_health,
        semantic_health,
        index_freshness,
        index_consistency,
        sidecar_coverage,
        embedder_warmth,
        empty_body_chunks,
        content_dedup,
        context_corpus,
        continuity_freshness,
        aicx_home,
        binary_pair,
        http_auth_token,
        rebuild_sidecars_script,
        prune_empty_bodies_script,
        fixes_applied,
        overall,
    }))
}

/// Filesystem-call budget for the fast health pass. Every directory listing,
/// metadata probe, and bounded file read charges the budget; once exhausted
/// the fast pass stops touching the filesystem and reports what it could not
/// prove as `Unknown`. The cap is sized so a worst-case fast run stays well
/// under the two-second latency bound on cold caches.
pub(crate) const FAST_HEALTH_FS_BUDGET: usize = 8192;

/// Sidecar sample ceiling for the fast pass when the bounded walk could not
/// finish the whole store within budget.
const FAST_SIDECAR_SAMPLE: usize = 64;

/// Instrumented filesystem-call budget. `charge` returns `false` once the
/// budget is exhausted so callers can stop traversing instead of scanning on.
pub(crate) struct FsBudget {
    used: usize,
    limit: usize,
}

impl FsBudget {
    pub(crate) fn new(limit: usize) -> Self {
        Self { used: 0, limit }
    }

    fn charge(&mut self, n: usize) -> bool {
        self.used = self.used.saturating_add(n);
        self.used <= self.limit
    }

    fn exhausted(&self) -> bool {
        self.used > self.limit
    }

    #[cfg(test)]
    pub(crate) fn used(&self) -> usize {
        self.used
    }
}

/// Outcome of the bounded store walk: chunk files found so far and whether
/// the walk covered the whole tree before hitting the budget.
struct BoundedWalk {
    chunk_files: Vec<PathBuf>,
    complete: bool,
}

/// Budgeted, depth-capped walk over the canonical store collecting chunk
/// files (`*.md`). Dot-prefixed directories (projection stages, hidden
/// scratch) are skipped — stage inventory has its own bounded reader. The
/// walk stops the moment the budget is exhausted and reports `complete =
/// false`; it never degrades into the recursive full scan.
fn bounded_store_walk(root: &Path, budget: &mut FsBudget) -> BoundedWalk {
    const MAX_DEPTH: usize = 8;
    let mut chunk_files = Vec::new();
    if !budget.charge(1) || !root.is_dir() {
        return BoundedWalk {
            chunk_files,
            complete: !budget.exhausted(),
        };
    }
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = stack.pop() {
        if !budget.charge(1) {
            return BoundedWalk {
                chunk_files,
                complete: false,
            };
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !budget.charge(1) {
                return BoundedWalk {
                    chunk_files,
                    complete: false,
                };
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let path = entry.path();
            let is_dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
            if is_dir {
                if name.starts_with('.') {
                    continue;
                }
                if depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                }
            } else if path.extension().is_some_and(|ext| ext == "md") {
                chunk_files.push(path);
            }
        }
    }
    BoundedWalk {
        chunk_files,
        complete: true,
    }
}

/// Fast-pass placeholder for a check whose truth requires a recursive scan.
/// Unknown is a hard floor: fast health never upgrades it to healthy, and
/// the recommendation carries the exact deep command.
fn unmeasured_in_fast(name: &str, what: &str) -> CheckResult {
    CheckResult {
        name: name.to_string(),
        severity: Severity::Unknown,
        detail: format!("{what} not measured by fast health (bounded run)"),
        recommendation: Some("Run `aicx doctor --deep` for the full recursive scan".to_string()),
    }
}

/// Bounded canonical-store check: projection-stage lease inventory (metadata
/// only) plus a chunk inventory that is either proven by a completed bounded
/// walk or taken from `index.json`; when neither source answers, the check
/// reports unknown with the deep command instead of guessing.
fn check_canonical_store_fast(
    base: &Path,
    walk: &BoundedWalk,
    budget: &mut FsBudget,
) -> CheckResult {
    let store_root = base.join("store");
    budget.charge(1);
    if !store_root.exists() {
        return CheckResult {
            name: "canonical_store".to_string(),
            severity: Severity::Warning,
            detail: format!("Canonical store does not exist at {}", store_root.display()),
            recommendation: Some(
                "Run `aicx catalog rebuild` then `aicx index --cache-extracts` to populate"
                    .to_string(),
            ),
        };
    }
    let stages =
        crate::legacy_archive::canonical_projection::inspect_projection_stages_at(&store_root);
    budget.charge(1 + stages.len().saturating_mul(4));
    let (inventory, inventory_known) = if walk.complete {
        (
            format!(
                "{} chunk file(s) counted by bounded walk",
                walk.chunk_files.len()
            ),
            true,
        )
    } else {
        budget.charge(1);
        match index_tuple_count(base) {
            Some(tuples) => (
                format!(
                    "index.json lists {tuples} project/agent/date tuple(s) (payload not scanned)"
                ),
                true,
            ),
            None => (
                "chunk inventory unknown (bounded walk hit budget, index.json unreadable)"
                    .to_string(),
                false,
            ),
        }
    };
    let stage_summary = summarize_projection_stages(&stages);
    let (severity, recommendation) = match &stage_summary {
        Some(summary) => (summary.severity, summary.recommendation.clone()),
        None if inventory_known => (Severity::Green, None),
        None => (
            Severity::Unknown,
            Some("Run `aicx doctor --deep` for the full store scan".to_string()),
        ),
    };
    let detail = match &stage_summary {
        Some(summary) => format!(
            "{inventory}; {} projection stage(s): {}; sample: {}",
            summary.count, summary.breakdown, summary.sample
        ),
        None => inventory,
    };
    CheckResult {
        name: "canonical_store".to_string(),
        severity,
        detail,
        recommendation,
    }
}

/// Bounded sidecar check: full verification when the bounded walk finished
/// the store within budget, otherwise a sampled invariant. A missing sidecar
/// in the sample degrades to Warning (fail-closed upward); a clean sample
/// stays `Unknown` — a sample is not coverage proof.
fn check_sidecars_fast(walk: &BoundedWalk, budget: &mut FsBudget) -> CheckResult {
    let mut checked = 0usize;
    let mut missing = 0usize;
    let mut verification_complete = walk.complete;
    for chunk in &walk.chunk_files {
        if !walk.complete && checked >= FAST_SIDECAR_SAMPLE {
            break;
        }
        if !budget.charge(1) {
            verification_complete = false;
            break;
        }
        checked += 1;
        if !legacy_archive::sidecar_path_for_chunk(chunk).exists() {
            missing += 1;
        }
    }
    if missing > 0 {
        return CheckResult {
            name: "sidecars".to_string(),
            severity: Severity::Warning,
            detail: format!(
                "{missing}/{checked} sampled chunk(s) missing sidecars (fast sample)"
            ),
            recommendation: Some(
                "Run `aicx doctor --deep` for full coverage, then `aicx catalog rebuild` and `aicx index --full-rescan --cache-extracts` to backfill"
                    .to_string(),
            ),
        };
    }
    if verification_complete && checked == walk.chunk_files.len() {
        return CheckResult {
            name: "sidecars".to_string(),
            severity: Severity::Green,
            detail: if checked == 0 {
                "no chunks to check".to_string()
            } else {
                format!("{checked}/{checked} chunks have sidecars (verified within fast budget)")
            },
            recommendation: None,
        };
    }
    CheckResult {
        name: "sidecars".to_string(),
        severity: Severity::Unknown,
        detail: if checked == 0 {
            "no chunks sampled (budget exhausted before any chunk)".to_string()
        } else {
            format!("sampled {checked} chunk(s): all sidecars present (sample, not coverage)")
        },
        recommendation: Some(
            "Run `aicx doctor --deep` for the full sidecar coverage scan".to_string(),
        ),
    }
}

/// Bounded context-corpus check: existence-level truth only; a populated
/// corpus tree requires the deep batch walk.
fn check_context_corpus_fast(base: &Path, budget: &mut FsBudget) -> CheckResult {
    let corpus_root = base.join(legacy_archive::CONTEXT_CORPUS_DIRNAME);
    budget.charge(1);
    if !corpus_root.exists() {
        return CheckResult {
            name: "context_corpus".to_string(),
            severity: Severity::Green,
            detail: format!(
                "context-corpus: empty (will be created on first `aicx ingest --source loct-context-pack`) at {}",
                corpus_root.display()
            ),
            recommendation: None,
        };
    }
    unmeasured_in_fast("context_corpus", "context-corpus batch walk")
}

/// The bounded fast health pass. Reads metadata, leases, manifests, lock
/// state, and sampled invariants under `budget`; never a recursive payload
/// scan. Exposed with an explicit budget for the instrumented tests.
pub(crate) async fn run_fast_impl(
    base: &Path,
    opts: &DoctorOptions,
    budget: &mut FsBudget,
) -> DoctorReport {
    let store_root = base.join("store");
    let walk = bounded_store_walk(&store_root, budget);

    let canonical_store = check_canonical_store_fast(base, &walk, budget);
    let steer_lance = check_steer_lance(base).await;
    let steer_bm25 = check_steer_bm25(base);
    let state = check_state(base);
    let sidecars = check_sidecars_fast(&walk, budget);
    let corpus_buckets = check_corpus_buckets(base);
    let noise_health = unmeasured_in_fast("noise_health", "sidecar noise aggregation");
    let semantic_health = check_semantic_health(opts, base, false);
    let index_freshness = unmeasured_in_fast("index_freshness", "recursive store mtime scan");
    let index_consistency =
        unmeasured_in_fast("index_consistency", "index.json vs store reconciliation");
    let embedder_warmth = check_embedder_warmth(opts);
    let empty_body_chunks = unmeasured_in_fast("empty_body_chunks", "chunk payload scan");
    let content_dedup = if opts.check_dedup {
        unmeasured_in_fast("content_dedup", "content hash sweep")
    } else {
        CheckResult {
            name: "content_dedup".to_string(),
            severity: Severity::Green,
            detail: "not requested".to_string(),
            recommendation: None,
        }
    };
    let context_corpus = check_context_corpus_fast(base, budget);
    let continuity_freshness = check_continuity_freshness(base);
    let aicx_home = check_aicx_home(base);
    let binary_pair = check_binary_pair();
    let http_auth_token = check_http_auth_token();

    let sidecar_coverage = sidecars.clone();
    let overall = max_severity(&[
        canonical_store.severity,
        steer_lance.severity,
        steer_bm25.severity,
        state.severity,
        sidecars.severity,
        corpus_buckets.severity,
        noise_health.severity,
        semantic_health.severity,
        index_freshness.severity,
        index_consistency.severity,
        embedder_warmth.severity,
        empty_body_chunks.severity,
        content_dedup.severity,
        context_corpus.severity,
        continuity_freshness.severity,
    ]);

    DoctorReport {
        schema_version: 2,
        canonical_store,
        steer_lance,
        steer_bm25,
        state,
        sidecars,
        corpus_buckets,
        noise_health,
        semantic_health,
        index_freshness,
        index_consistency,
        sidecar_coverage,
        embedder_warmth,
        empty_body_chunks,
        content_dedup,
        context_corpus,
        continuity_freshness,
        aicx_home,
        binary_pair,
        http_auth_token,
        rebuild_sidecars_script: None,
        prune_empty_bodies_script: None,
        fixes_applied: Vec::new(),
        overall,
    }
}

/// Shared projection-stage rollup used by both the deep canonical-store
/// check and the fast variant, so their severity/wording cannot drift.
struct StageSummary {
    severity: Severity,
    count: usize,
    breakdown: String,
    sample: String,
    recommendation: Option<String>,
}

fn summarize_projection_stages(stages: &[StageInventoryEntry]) -> Option<StageSummary> {
    if stages.is_empty() {
        return None;
    }
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for stage in stages {
        *counts.entry(stage.class.as_str()).or_insert(0) += 1;
    }
    let breakdown = counts
        .iter()
        .map(|(class, count)| format!("{class}={count}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sample = stages
        .iter()
        .take(3)
        .map(|stage| {
            format!(
                "{} [{}: {}]",
                stage.path.display(),
                stage.class.as_str(),
                stage.reason
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let quarantine_eligible = stages
        .iter()
        .filter(|stage| stage.class.quarantine_eligible())
        .count();
    let unproven = stages.iter().any(|stage| {
        matches!(
            stage.class,
            crate::legacy_archive::canonical_projection::StageClass::Stale
                | crate::legacy_archive::canonical_projection::StageClass::UnknownOwner
        )
    });

    let severity = if quarantine_eligible > 0 || unproven {
        Severity::Warning
    } else {
        Severity::Green
    };
    let recommendation = if quarantine_eligible > 0 {
        Some(
            "Dead/drifted canonical-projection stage(s) hold unpromoted payload. Run `aicx doctor --fix-buckets --dry-run` to preview, then `aicx doctor --fix-buckets` for a recoverable quarantine move; final deletion stays with the operator via the quarantine manifest."
                .to_string(),
        )
    } else if unproven {
        Some(
            "Projection stage ownership is stale or cannot be proven; the stage is left in place. Inspect the stage lease (stage.json) manually before acting."
                .to_string(),
        )
    } else {
        None
    };

    Some(StageSummary {
        severity,
        count: stages.len(),
        breakdown,
        sample,
        recommendation,
    })
}

/// Informational: report the resolved AICX_HOME, whether it is pinned via the
/// environment, and whether the source-driven index or a retired card archive
/// exists under it.
pub(crate) fn check_aicx_home(base: &Path) -> CheckResult {
    let env_pin = std::env::var_os("AICX_HOME").filter(|value| !value.is_empty());
    let resolved = base.display().to_string();
    let home_present = base.is_dir();
    let legacy_archive_present = base.join(legacy_archive::LEGACY_CARDS_DIRNAME).exists();
    let indexed_present = base.join("indexed").exists();
    let source = match &env_pin {
        Some(value) => format!("pinned via AICX_HOME={}", PathBuf::from(value).display()),
        None => "default (bootstrap config or ~/.aicx)".to_string(),
    };
    let detail = format!(
        "resolved home: {resolved} [{source}]; home {}, legacy card archive {}, indexed/ {}",
        if home_present { "present" } else { "missing" },
        if legacy_archive_present {
            "present"
        } else {
            "absent"
        },
        if indexed_present {
            "present"
        } else {
            "missing"
        },
    );
    let (mut severity, mut recommendation) = if home_present {
        (Severity::Green, None)
    } else {
        (
            Severity::Warning,
            Some(format!(
                "AICX home {resolved} does not exist. Run `aicx catalog rebuild`, or set AICX_HOME to the intended home before running aicx (default is ~/.aicx)."
            )),
        )
    };
    let mut detail = detail;
    let source_root = source_root_readability();
    detail.push_str(&format!("; {}", source_root.summary()));
    if let Some(remedy) = source_root.remediation() {
        severity = max_severity(&[severity, Severity::Warning]);
        recommendation = Some(match recommendation {
            Some(existing) => format!("{existing} {remedy}"),
            None => remedy,
        });
    }
    CheckResult {
        name: "aicx_home".to_string(),
        severity,
        detail,
        recommendation,
    }
}

/// Outcome of probing the provider directories under the active source root.
struct SourceRootReadability {
    root: Option<PathBuf>,
    origin: crate::source_path::SourceRootOrigin,
    /// Provider directories (relative) or the root itself (`.`) that the OS
    /// refused to list (`EPERM` / `EACCES`).
    denied: Vec<String>,
    readable: usize,
}

impl SourceRootReadability {
    fn summary(&self) -> String {
        let root = self.root.as_ref().map_or_else(
            || "<unresolved>".to_string(),
            |root| root.display().to_string(),
        );
        let origin = self.origin.as_str();
        if self.denied.is_empty() {
            format!(
                "source root {root} [{origin}]: {} provider dir(s) readable",
                self.readable
            )
        } else {
            format!(
                "source root {root} [{origin}]: permission denied on {}",
                self.denied.join(", ")
            )
        }
    }

    fn remediation(&self) -> Option<String> {
        if self.denied.is_empty() {
            return None;
        }
        let exe = std::env::current_exe()
            .map(|exe| exe.display().to_string())
            .unwrap_or_else(|_| "the running aicx binary".to_string());
        Some(format!(
            "Source root is not readable (macOS TCC / permissions): grant Full Disk Access \
             (or Removable Volumes for /Volumes paths) to {exe} in System Settings > Privacy & \
             Security, or point [sources].root / AICX_SOURCE_ROOT at a readable location."
        ))
    }
}

/// Read-only probe: opens (never walks) the source root and each provider
/// directory and records only `PermissionDenied`. Absent directories are normal.
fn source_root_readability() -> SourceRootReadability {
    let root = crate::source_path::discovery_home();
    let origin = crate::source_path::active_source_root_origin();
    let mut report = SourceRootReadability {
        root: root.clone(),
        origin,
        denied: Vec::new(),
        readable: 0,
    };
    let Some(root) = root else {
        return report;
    };
    let is_denied = |path: &Path| {
        matches!(
            std::fs::read_dir(path),
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied
        )
    };
    if is_denied(&root) {
        report.denied.push(".".to_string());
        return report;
    }
    for relative in crate::source_path::DEFAULT_SOURCE_ROOT_RELATIVE {
        match std::fs::read_dir(root.join(relative)) {
            Ok(_) => report.readable += 1,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                report.denied.push((*relative).to_string());
            }
            Err(_) => {}
        }
    }
    report
}

/// Informational: compare the running aicx CLI version against the aicx-mcp
/// companion resolved on PATH and against the live background service `/health`
/// endpoint when a service unit (or explicit port env) is configured. Surfaces
/// the "fresh CLI, stale MCP" drift class where a long-running MCP service
/// answers health checks while serving older behavior. Diagnostic only — not
/// part of `overall`.
pub(crate) fn check_binary_pair() -> CheckResult {
    let home = crate::os_user_home();
    check_binary_pair_for_home(home.as_deref())
}

pub(crate) fn check_binary_pair_for_home(home: Option<&Path>) -> CheckResult {
    let cli_version = crate::BUILD_VERSION;
    let probed = std::process::Command::new("aicx-mcp")
        .arg("--version")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string());
    let mut result = match probed {
        None => CheckResult {
            name: "binary_pair".to_string(),
            severity: Severity::Warning,
            detail: format!("aicx CLI {cli_version}; aicx-mcp not found on PATH"),
            recommendation: Some(
                "Install the matching aicx-mcp so `aicx serve` MCP behavior tracks the CLI."
                    .to_string(),
            ),
        },
        Some(version_line) => {
            // `aicx-mcp --version` prints "aicx-mcp <semver>"; pick the first
            // token that starts with a digit so a trailing build suffix
            // ("0.9.4 (abc)") or a different binary-name prefix cannot corrupt
            // the comparison.
            let mcp_version = version_line
                .split_whitespace()
                .find(|token| token.chars().next().is_some_and(|c| c.is_ascii_digit()))
                .unwrap_or(version_line.as_str());
            if mcp_version == cli_version {
                CheckResult {
                    name: "binary_pair".to_string(),
                    severity: Severity::Green,
                    detail: format!(
                        "aicx CLI {cli_version} matches aicx-mcp {mcp_version} on PATH"
                    ),
                    recommendation: None,
                }
            } else {
                CheckResult {
                    name: "binary_pair".to_string(),
                    severity: Severity::Warning,
                    detail: format!(
                        "version drift: aicx CLI {cli_version} vs aicx-mcp {mcp_version} on PATH"
                    ),
                    recommendation: Some(
                        "Reinstall so both binaries match; a stale aicx-mcp service can serve old search behavior while looking healthy."
                            .to_string(),
                    ),
                }
            }
        }
    };

    if let Some((host, port)) = configured_service_endpoint(home) {
        let url = format_health_url(&host, port);
        if let Some(service_version) = probe_running_service_version(&host, port) {
            if service_version == cli_version {
                result.detail.push_str(&format!(
                    "; running service {service_version} ({url}) matches CLI"
                ));
            } else {
                result.severity = Severity::Warning;
                result.detail.push_str(&format!(
                    "; running service version drift: aicx CLI {cli_version} vs running service {service_version} ({url})"
                ));
                let repair_hint = if cfg!(target_os = "macos") {
                    format!(
                        "Run `aicx doctor --repair-runtime` to restart the background service on {cli_version} (currently serving {service_version})."
                    )
                } else {
                    format!(
                        "Restart the background `aicx serve` service so it runs {cli_version} instead of {service_version} (for systemd: `systemctl --user restart aicx-mcp.service`)."
                    )
                };
                result.recommendation = Some(match result.recommendation {
                    Some(existing) => format!("{repair_hint} {existing}"),
                    None => repair_hint,
                });
            }
        }
    }

    if let Some(home_dir) = home
        && let Ok(cli_exe) = std::env::current_exe()
    {
        let runtime_bin = std::env::var("AICX_RUNTIME_BIN").ok();
        if let Some((service_owner, cli_owner, switch_cmd)) =
            managed_npm_prefix_divergence(home_dir, &cli_exe, runtime_bin.as_deref())
        {
            result.severity = Severity::Warning;
            result.detail.push_str(&format!(
                "; npm prefix drift: service is owned by {service_owner}, CLI runs from {cli_owner}"
            ));
            let switch_hint = format!(
                "To switch the background service to this npm installation, run `{switch_cmd}`."
            );
            result.recommendation = Some(match result.recommendation {
                Some(existing) => format!("{switch_hint} {existing}"),
                None => switch_hint,
            });
        }
    }

    result
}

/// Extract the canonical npm prefix before the first `/node_modules/@loctree/`
/// segment so nested and hoisted layouts under the same prefix share one owner.
fn npm_prefix_owner_for_binary(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy().replace('\\', "/");
    let marker = "/node_modules/@loctree/";
    let idx = raw.find(marker)?;
    let prefix = &raw[..idx];
    if prefix.is_empty() {
        return None;
    }
    let prefix_path = Path::new(prefix);
    let canonical =
        std::fs::canonicalize(prefix_path).unwrap_or_else(|_| prefix_path.to_path_buf());
    Some(canonical.to_string_lossy().replace('\\', "/"))
}

/// Detect when the running CLI comes from a different npm prefix than the
/// installation that owns `~/.aicx/bin/aicx` (recorded in `aicx.owner` or
/// inferred from the managed symlink).
fn managed_npm_prefix_divergence(
    home: &Path,
    cli_exe: &Path,
    runtime_bin_hint: Option<&str>,
) -> Option<(String, String, String)> {
    let canonical_cli = std::fs::canonicalize(cli_exe).unwrap_or_else(|_| cli_exe.to_path_buf());
    let cli_owner = npm_prefix_owner_for_binary(&canonical_cli)?;

    let link_dir = home.join(".aicx").join("bin");
    let owner_file = link_dir.join("aicx.owner");
    let link_path = link_dir.join("aicx");

    let service_owner = std::fs::read_to_string(&owner_file)
        .ok()
        .map(|raw| raw.trim().to_string())
        .filter(|value| !value.is_empty())
        .map(|value| {
            let p = Path::new(&value);
            std::fs::canonicalize(p)
                .unwrap_or_else(|_| p.to_path_buf())
                .to_string_lossy()
                .replace('\\', "/")
        })
        .or_else(|| {
            std::fs::read_link(&link_path)
                .ok()
                .and_then(|target| npm_prefix_owner_for_binary(&target))
        })?;

    if service_owner == cli_owner {
        return None;
    }

    let switch_bin = runtime_bin_hint
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| canonical_cli.display().to_string());
    let switch_cmd = format!("AICX_BIN=\"{switch_bin}\" aicx doctor --repair-runtime");
    Some((service_owner, cli_owner, switch_cmd))
}

fn configured_service_endpoint(home: Option<&Path>) -> Option<(String, u16)> {
    if let Ok(port_raw) = std::env::var("AICX_MCP_PORT") {
        let port_raw = port_raw.trim();
        if let Ok(port) = port_raw.parse::<u16>()
            && port > 0
        {
            let host = std::env::var("AICX_MCP_HOST")
                .ok()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "127.0.0.1".to_string());
            return Some((normalize_probe_host(&host), port));
        }
    }
    let home = home?;
    let launch_agents = home.join("Library").join("LaunchAgents");
    for name in ["com.loctree.aicx.mcp.plist", "io.vetcoders.aicx.mcp.plist"] {
        if let Ok(text) = std::fs::read_to_string(launch_agents.join(name))
            && let Some(args) = plist_program_arguments(&text)
        {
            let host = arg_value(&args, "--host").unwrap_or("127.0.0.1");
            let port = arg_value(&args, "--port")
                .and_then(|value| value.parse::<u16>().ok())
                .filter(|port| *port > 0)
                .unwrap_or(8044);
            return Some((normalize_probe_host(host), port));
        }
    }
    let systemd_unit = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
        .join("systemd")
        .join("user")
        .join("aicx-mcp.service");
    if let Ok(text) = std::fs::read_to_string(systemd_unit)
        && let Some(exec) = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("ExecStart="))
    {
        let args: Vec<String> = exec
            .split_whitespace()
            .map(|token| token.trim_matches('"').to_string())
            .collect();
        let host = arg_value(&args, "--host").unwrap_or("127.0.0.1");
        let port = arg_value(&args, "--port")
            .and_then(|value| value.parse::<u16>().ok())
            .filter(|port| *port > 0)
            .unwrap_or(8044);
        return Some((normalize_probe_host(host), port));
    }
    None
}

fn normalize_probe_host(host: &str) -> String {
    let trimmed = host.trim().trim_start_matches('[').trim_end_matches(']');
    if trimmed.is_empty() || trimmed == "0.0.0.0" || trimmed == "::" {
        "127.0.0.1".to_string()
    } else {
        trimmed.to_string()
    }
}

fn format_health_url(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("http://[{host}]:{port}/health")
    } else {
        format!("http://{host}:{port}/health")
    }
}

fn plist_program_arguments(text: &str) -> Option<Vec<String>> {
    let start = text.find("<key>ProgramArguments</key>")?;
    let after = &text[start..];
    let array_start = after.find("<array>")? + "<array>".len();
    let array_end = after[array_start..].find("</array>")?;
    let body = &after[array_start..array_start + array_end];
    let mut args = Vec::new();
    let mut cursor = 0usize;
    while let Some(open) = body[cursor..].find("<string>") {
        let value_start = cursor + open + "<string>".len();
        let Some(close) = body[value_start..].find("</string>") else {
            break;
        };
        args.push(body[value_start..value_start + close].trim().to_string());
        cursor = value_start + close + "</string>".len();
    }
    (!args.is_empty()).then_some(args)
}

fn arg_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let idx = args.iter().position(|arg| arg == flag)?;
    args.get(idx + 1).map(String::as_str)
}

fn probe_running_service_version(host: &str, port: u16) -> Option<String> {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};

    let addr = (host, port).to_socket_addrs().ok()?.next()?;
    let timeout = Duration::from_millis(400);
    let mut stream = TcpStream::connect_timeout(&addr, timeout).ok()?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!(
        "GET /health HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).ok()?;
    let mut response = Vec::with_capacity(1024);
    let _ = stream.take(16 * 1024).read_to_end(&mut response);
    let text = String::from_utf8_lossy(&response);
    let (headers, body) = text.split_once("\r\n\r\n")?;
    let status_line = headers.lines().next()?;
    if !status_line.contains(" 200") {
        return None;
    }
    let body = body.trim();
    let json_body = body
        .find('{')
        .and_then(|start| body.rfind('}').map(|end| &body[start..=end]))?;
    let parsed: serde_json::Value = serde_json::from_str(json_body).ok()?;
    if parsed.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    parsed
        .get("version")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

/// Informational: report where the HTTP auth token resolves from, without
/// reading the token value or generating one. Diagnostic only.
pub(crate) fn check_http_auth_token() -> CheckResult {
    let home = crate::os_user_home();
    check_http_auth_token_for_home(home.as_deref())
}

pub(crate) fn check_http_auth_token_for_home(home: Option<&Path>) -> CheckResult {
    let probe = crate::auth::probe_token_source();
    let mut detail = format!("HTTP auth token source: {}", probe.describe());
    let findings = home.map(service_hygiene_findings).unwrap_or_default();
    if findings.is_empty() {
        return CheckResult {
            name: "http_auth_token".to_string(),
            severity: Severity::Green,
            detail,
            recommendation: None,
        };
    }
    for finding in &findings {
        detail.push_str(&format!(
            "; service unit {}: {}",
            finding.unit,
            finding.problems.join(", ")
        ));
    }
    let action = if cfg!(target_os = "macos") {
        "Run `aicx doctor --repair-runtime` to rewrite the service units"
    } else {
        "Edit or reinstall the listed service units"
    };
    CheckResult {
        name: "http_auth_token".to_string(),
        severity: Severity::Warning,
        detail,
        recommendation: Some(format!(
            "{action} (Bearer auth is always enforced; secrets belong in <AICX_HOME>/secrets.env, \
             never in a plist or systemd unit)."
        )),
    }
}

/// One service definition that violates the runtime contract. Key names only,
/// never values.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ServiceHygieneFinding {
    pub(crate) unit: String,
    pub(crate) problems: Vec<String>,
}

/// Read-only scan of per-user AICX LaunchAgents (`*aicx*.plist`) and systemd
/// user units (`aicx*.service`) under `user_home`. Reports secret-named
/// environment keys, a first program argument that is not `aicx`/`aicx-mcp`
/// (for example a Python refresh loop), and the retired `--no-require-auth`.
pub(crate) fn service_hygiene_findings(user_home: &Path) -> Vec<ServiceHygieneFinding> {
    let mut findings = Vec::new();
    let directories = [
        (user_home.join("Library").join("LaunchAgents"), ".plist"),
        (
            user_home.join(".config").join("systemd").join("user"),
            ".service",
        ),
    ];
    for (directory, suffix) in directories {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        let mut names: Vec<String> = entries
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.contains("aicx") && name.ends_with(suffix))
            .collect();
        names.sort();
        for name in names {
            let Ok(text) = std::fs::read_to_string(directory.join(&name)) else {
                continue;
            };
            let mut problems = Vec::new();
            let secret_keys = crate::onboarding::service_definition_secret_env_keys(&text);
            if !secret_keys.is_empty() {
                problems.push(format!("secret env key(s) {}", secret_keys.join("/")));
            }
            if let Some(program) = service_first_program(&text) {
                if !is_aicx_program(&program) {
                    problems.push(format!("first program argument is not aicx ({program})"));
                } else if program.contains("/node_modules/@loctree/aicx")
                    || program.contains("\\node_modules\\@loctree\\aicx")
                {
                    problems.push(
                        "points directly into npm node_modules layout (breaks or drifts on npm update)"
                            .to_string(),
                    );
                }
            }
            if text.contains("--no-require-auth") {
                problems.push("retired --no-require-auth present".to_string());
            }
            if !problems.is_empty() {
                findings.push(ServiceHygieneFinding {
                    unit: name,
                    problems,
                });
            }
        }
    }
    findings
}

fn is_aicx_program(program: &str) -> bool {
    let base = program.rsplit(['/', '\\']).next().unwrap_or(program);
    matches!(base, "aicx" | "aicx.exe" | "aicx-mcp" | "aicx-mcp.exe")
}

/// First executable of a launchd plist (`ProgramArguments[0]`) or a systemd
/// unit (`ExecStart=`, looking through an `env` wrapper).
fn service_first_program(text: &str) -> Option<String> {
    if let Some(start) = text.find("<key>ProgramArguments</key>") {
        let after = &text[start..];
        let open = after.find("<string>")? + "<string>".len();
        let close = after[open..].find("</string>")?;
        return Some(after[open..open + close].trim().to_string());
    }
    let exec = text
        .lines()
        .find_map(|line| line.trim().strip_prefix("ExecStart="))?;
    let mut tokens = exec.split_whitespace().map(|token| {
        token
            .trim_matches('"')
            .trim_start_matches(['-', '@', '+', '!'])
    });
    let first = tokens.next()?;
    if first.rsplit('/').next() == Some("env") {
        return tokens
            .find(|token| !token.contains('=') && !token.starts_with('-'))
            .map(str::to_string);
    }
    Some(first.to_string())
}

pub(crate) fn check_context_corpus(base: &Path) -> CheckResult {
    let corpus_root = base.join(legacy_archive::CONTEXT_CORPUS_DIRNAME);
    if !corpus_root.exists() {
        return CheckResult {
            name: "context_corpus".to_string(),
            severity: Severity::Green,
            detail: format!(
                "context-corpus: empty (will be created on first `aicx ingest --source loct-context-pack`) at {}",
                corpus_root.display()
            ),
            recommendation: None,
        };
    }
    let files = match legacy_archive::scan_context_corpus_files_at(base) {
        Ok(files) => files,
        Err(err) => {
            return CheckResult {
                name: "context_corpus".to_string(),
                severity: Severity::Warning,
                detail: format!(
                    "context-corpus: scan failed at {}: {err}",
                    corpus_root.display()
                ),
                recommendation: Some(format!(
                    "Inspect {}/context-corpus/ for permission or filesystem issues",
                    doctor_home_label()
                )),
            };
        }
    };
    if files.is_empty() {
        return CheckResult {
            name: "context_corpus".to_string(),
            severity: Severity::Green,
            detail: format!(
                "context-corpus: empty (no batches yet; tree exists at {})",
                corpus_root.display()
            ),
            recommendation: None,
        };
    }
    let mut batches: BTreeSet<PathBuf> = BTreeSet::new();
    let mut repos: BTreeSet<PathBuf> = BTreeSet::new();
    for file in &files {
        if let Some(batch_dir) = file.raw_path.parent().and_then(|p| p.parent()) {
            batches.insert(batch_dir.to_path_buf());
            // batch_dir layout: <repo>/<date>/loct-context-pack/<batch>
            // strip <date>/loct-context-pack/<batch> to find <org>/<repo>
            if let Some(repo_dir) = batch_dir.ancestors().nth(3).map(|p| p.to_path_buf())
                && repo_dir != corpus_root
                && repo_dir.starts_with(&corpus_root)
            {
                repos.insert(repo_dir);
            }
        }
    }
    CheckResult {
        name: "context_corpus".to_string(),
        severity: Severity::Green,
        detail: format!(
            "context-corpus: {} chunks across {} batch(es) / {} repo(s) at {}",
            files.len(),
            batches.len(),
            repos.len(),
            corpus_root.display()
        ),
        recommendation: None,
    }
}

/// Semantic capability check. Fast health stays bounded: it proves the
/// configured backend from config and model-file presence alone. Loading the
/// native GGUF engine (model mmap + Metal warm-up) is paid only under
/// `--smoke` or `--deep`; the cloud HTTP probe only under `--smoke`.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(crate) fn check_semantic_health(opts: &DoctorOptions, home: &Path, deep: bool) -> CheckResult {
    let cfg = crate::embedder::EmbeddingConfig::from_env();
    semantic_health_with(&cfg, opts, home, deep, native_embedder_ping)
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn semantic_inventory_suffix(
    cfg: &crate::embedder::EmbeddingConfig,
    home: &Path,
    full_validation: bool,
) -> String {
    let dense = crate::vector_index::dense_payload_inventory_at(home, full_validation);
    format!("; backend={} current_dense={dense}", cfg.backend.as_str())
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
struct CloudKeyReport {
    blocks: bool,
    note: String,
    recommendation: Option<String>,
}

/// Report where `env_var_name` resolves. Names and paths only; never a value.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn cloud_key_report(home: &Path, env_var_name: Option<&str>) -> CloudKeyReport {
    let Some(env_name) = env_var_name.map(str::trim).filter(|name| !name.is_empty()) else {
        return CloudKeyReport {
            blocks: false,
            note: String::new(),
            recommendation: None,
        };
    };
    if !crate::secrets_file::is_env_name(env_name) {
        return CloudKeyReport {
            blocks: true,
            note: " cloud env var name is invalid".to_string(),
            recommendation: Some(
                "Set [embedder.cloud].api_key_env to an environment variable name, not a value"
                    .to_string(),
            ),
        };
    }
    let path = crate::aicx_home::secrets_env_path(home);
    let remediation = format!(
        "set {env_name} in the environment or in {} (mode 0600)",
        path.display()
    );
    match crate::secrets_file::env_var_source(home, env_name) {
        crate::secrets_file::EnvVarSource::ProcessEnv => CloudKeyReport {
            blocks: false,
            note: format!(" api_key_env={env_name} key_source=process_env"),
            recommendation: None,
        },
        crate::secrets_file::EnvVarSource::SecretsFile => CloudKeyReport {
            blocks: false,
            note: format!(" api_key_env={env_name} key_source=secrets_env"),
            recommendation: None,
        },
        crate::secrets_file::EnvVarSource::Missing { ignored } => {
            let why = ignored
                .map(|reason| format!(" ({reason})"))
                .unwrap_or_default();
            CloudKeyReport {
                blocks: true,
                note: format!(" ${env_name} is unset{why}"),
                recommendation: Some(remediation),
            }
        }
        crate::secrets_file::EnvVarSource::EmptyInProcess => CloudKeyReport {
            blocks: true,
            note: format!(" ${env_name} is set but empty"),
            recommendation: Some(remediation),
        },
    }
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn semantic_health_with(
    cfg: &crate::embedder::EmbeddingConfig,
    opts: &DoctorOptions,
    home: &Path,
    deep: bool,
    engine_ping: impl FnOnce() -> std::result::Result<String, String>,
) -> CheckResult {
    let inventory = semantic_inventory_suffix(cfg, home, deep || opts.smoke);
    match cfg.backend {
        crate::embedder::BackendPreference::Cloud => {
            let Some(cloud) = cfg.cloud.as_ref() else {
                return CheckResult {
                    name: "semantic_health".to_string(),
                    severity: Severity::NotConfigured,
                    detail: format!(
                        "cloud backend selected but [embedder.cloud] is not configured{inventory}"
                    ),
                    recommendation: Some(
                        "Run `aicx config init` and set provider details".to_string(),
                    ),
                };
            };
            #[cfg(feature = "cloud-embedder")]
            let destination = cloud
                .destination()
                .unwrap_or_else(|_| "<invalid endpoint>".to_owned());
            #[cfg(not(feature = "cloud-embedder"))]
            let destination = "<configured endpoint>";
            let key = cloud_key_report(home, cloud.api_key_env.as_deref());
            if key.blocks {
                return CheckResult {
                    name: "semantic_health".to_string(),
                    severity: Severity::Warning,
                    detail: format!(
                        "cloud backend configured for {}, but{}{inventory}",
                        destination, key.note
                    ),
                    recommendation: key.recommendation,
                };
            }
            if !opts.smoke {
                return CheckResult {
                    name: "semantic_health".to_string(),
                    severity: Severity::Green,
                    detail: format!(
                        "cloud backend configured for {} (pass --smoke for real HTTP probe){}{inventory}",
                        destination, key.note
                    ),
                    recommendation: None,
                };
            }
            match cloud_embedder_probe(&cloud.url, &cloud.model) {
                Ok(detail) => CheckResult {
                    name: "semantic_health".to_string(),
                    severity: Severity::Green,
                    detail: format!(
                        "cloud backend reachable: {} ({}) - {detail}{}{inventory}",
                        destination, cloud.model, key.note
                    ),
                    recommendation: None,
                },
                Err(failure) => CheckResult {
                    name: "semantic_health".to_string(),
                    severity: Severity::Critical,
                    detail: format!(
                        "cloud backend URL probe failed for {}: {}{}{inventory}",
                        destination, failure, key.note
                    ),
                    recommendation: Some(
                        "Start the embedder service or correct [embedder.cloud].url".to_string(),
                    ),
                },
            }
        }
        crate::embedder::BackendPreference::Gguf | crate::embedder::BackendPreference::Auto => {
            let resolved = cfg.resolved_model();
            let found = cfg
                .model_path
                .as_ref()
                .filter(|path| path.exists())
                .cloned()
                .or_else(|| {
                    crate::embedder::find_cached_model_file(&resolved.repo, &resolved.filename)
                });
            if let Some(path) = found {
                if !opts.smoke && !deep {
                    return CheckResult {
                        name: "semantic_health".to_string(),
                        severity: Severity::Green,
                        detail: format!(
                            "native model available at {} (pass --smoke for engine probe){inventory}",
                            path.display()
                        ),
                        recommendation: None,
                    };
                }
                match engine_ping() {
                    Ok(detail) => CheckResult {
                        name: "semantic_health".to_string(),
                        severity: Severity::Green,
                        detail: format!(
                            "native model available at {}; {detail}{inventory}",
                            path.display()
                        ),
                        recommendation: None,
                    },
                    Err(err) => CheckResult {
                        name: "semantic_health".to_string(),
                        severity: Severity::Warning,
                        detail: format!(
                            "native model available at {}, but embedder info probe failed: {err}{inventory}",
                            path.display()
                        ),
                        recommendation: Some(
                            "Run `aicx warmup` for a full embedder probe".to_string(),
                        ),
                    },
                }
            } else {
                CheckResult {
                    name: "semantic_health".to_string(),
                    severity: Severity::Warning,
                    detail: format!(
                        "native semantic model not found (optional capability): {}/{}{inventory}",
                        resolved.repo, resolved.filename
                    ),
                    recommendation: Some(
                        "Hydrate the model cache or switch [embedder].backend = \"cloud\". Semantic features will be skipped until available."
                            .to_string(),
                    ),
                }
            }
        }
        crate::embedder::BackendPreference::Candle => CheckResult {
            name: "semantic_health".to_string(),
            severity: Severity::Critical,
            detail: format!("legacy candle backend is not supported by this build{inventory}"),
            recommendation: Some("Use backend = \"cloud\" or backend = \"gguf\"".to_string()),
        },
    }
}

#[cfg(feature = "native-embedder")]
pub(crate) fn native_embedder_ping() -> std::result::Result<String, String> {
    crate::embedder::EmbeddingEngine::new()
        .map(|engine| format!("native engine info responded: {}", engine.info().model_id))
        .map_err(|err| err.to_string())
}

#[cfg(feature = "cloud-embedder")]
fn cloud_embedder_probe(url: &str, model: &str) -> std::result::Result<String, String> {
    crate::embedder::cloud::probe(url, model)
}

/// A native-only build still parses a `backend = "cloud"` config; it must
/// report the missing capability instead of failing to compile.
#[cfg(all(feature = "native-embedder", not(feature = "cloud-embedder")))]
fn cloud_embedder_probe(_url: &str, _model: &str) -> std::result::Result<String, String> {
    Err("binary built without the cloud-embedder feature".to_string())
}

#[cfg(not(feature = "native-embedder"))]
pub(crate) fn native_embedder_ping() -> std::result::Result<String, String> {
    Ok("native engine info probe skipped; native-embedder feature is disabled".to_string())
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub(crate) fn check_semantic_health(
    _opts: &DoctorOptions,
    _home: &Path,
    _deep: bool,
) -> CheckResult {
    CheckResult {
        name: "semantic_health".to_string(),
        severity: Severity::Critical,
        detail: "binary built without embedder features".to_string(),
        recommendation: Some("Rebuild with cloud-embedder or native-embedder".to_string()),
    }
}

/// Enumerate per-bucket subdirectories under `<aicx_home>/indexed/`.
///
/// Each bucket holds a `embeddings.ndjson` (atomically committed) and
/// optionally a `embeddings.ndjson.tmp` checkpoint. Buckets are either
/// `_all` (cross-project query target) or a `canonical_bucket_name`
/// derived from `<owner>/<repo>` per `api::semantic_index_path_for_bucket`.
pub(crate) fn list_indexed_buckets(indexed_root: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(indexed_root) else {
        return Vec::new();
    };
    let mut buckets: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().to_str().map(String::from))
        .collect();
    buckets.sort();
    buckets
}

/// Bug #37: doctor freshness must inspect the SEMANTIC index that
/// `aicx index` actually writes — `<aicx_home>/indexed/<bucket>/embeddings.ndjson`
/// (see `api::semantic_index_path_for_bucket`). The legacy check used
/// `steer_db` / `steer_bm25` mtimes (metadata steer indexes), so it
/// reported "fresh" while the real semantic corpus was missing or stale.
///
/// Recovery hint uses the canonical flag set: `aicx index` for
/// incremental refresh, `aicx index --full-rescan` for a from-zero
/// rebuild. Path interpolation flows through `doctor_home_label` so the
/// recommendation tracks `$AICX_HOME` like the other 8 doctor strings.
/// Product check: doctor Green must not ignore a live 24h window that
/// continuity cannot serve. Pending chunks or a stale newest-session
/// stamp while sources are still hot is a warning, not a quiet pass.
pub(crate) fn check_continuity_freshness(base: &Path) -> CheckResult {
    const HOT_WINDOW: Duration = Duration::from_secs(24 * 3600);
    let now = SystemTime::now();
    let cutoff = now
        .checked_sub(HOT_WINDOW)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let entries = crate::catalog::read_entries_at(base).unwrap_or_default();
    let mut hot_sources = 0usize;
    for entry in &entries {
        let mtime_ns = crate::catalog::live_source_fingerprint(Path::new(&entry.source_path))
            .map(|(_, ns)| ns)
            .or(entry.source_mtime_ns);
        if mtime_ns.is_some_and(|ns| unix_ns_at_or_after(ns, cutoff)) {
            hot_sources += 1;
        }
    }

    let status = crate::api::index_status_at(base, None).ok();
    let pending = status.as_ref().map(|s| s.pending_chunks).unwrap_or(0);
    let newer = status
        .as_ref()
        .map(|s| s.sessions_newer_than_chunks)
        .unwrap_or(0);

    if hot_sources == 0 {
        return CheckResult {
            name: "continuity_freshness".to_string(),
            severity: Severity::Green,
            detail: "no live session sources inside the 24h hot window".to_string(),
            recommendation: None,
        };
    }

    if pending > 0 || newer > 0 {
        return CheckResult {
            name: "continuity_freshness".to_string(),
            severity: Severity::Warning,
            detail: format!(
                "{hot_sources} live source(s) in 24h window, but index lag pending_chunks={pending} sessions_newer_than_chunks={newer}"
            ),
            recommendation: Some(
                "Run `aicx index` (census + incremental parse; only changed sessions are re-read)"
                    .to_string(),
            ),
        };
    }

    CheckResult {
        name: "continuity_freshness".to_string(),
        severity: Severity::Green,
        detail: format!("{hot_sources} live source(s) in 24h window; pending_chunks=0"),
        recommendation: None,
    }
}

fn unix_ns_at_or_after(mtime_ns: u64, cutoff: SystemTime) -> bool {
    let secs = mtime_ns / 1_000_000_000;
    let nanos = (mtime_ns % 1_000_000_000) as u32;
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::new(secs, nanos))
        .is_some_and(|mtime| mtime >= cutoff)
}

pub(crate) fn check_index_freshness(base: &Path) -> CheckResult {
    let mut result = check_index_freshness_inner(base);
    if let Ok(Some(pause)) = crate::source_index::current_embedding_pause(base) {
        let missing: usize = pause
            .missing_sessions
            .iter()
            .map(|session| session.passages)
            .sum();
        result.detail.push_str(&format!(
            ". Embedding is paused ({missing} missing passages). Run `aicx index --semantic` to resume embedding"
        ));
        if result.severity == Severity::Green {
            result.severity = Severity::Warning;
        }
    }
    result
}

fn check_index_freshness_inner(base: &Path) -> CheckResult {
    let indexed_root = base.join("indexed");
    let newest_chunk = newest_mtime(&base.join("store"))
        .into_iter()
        .chain(newest_mtime(&base.join("non-repository-contexts")))
        .max();

    let Some(newest_chunk) = newest_chunk else {
        return CheckResult {
            name: "index_freshness".to_string(),
            severity: Severity::Green,
            detail: "no canonical chunks found; no index lag".to_string(),
            recommendation: None,
        };
    };

    let buckets = list_indexed_buckets(&indexed_root);
    if buckets.is_empty() {
        return CheckResult {
            name: "index_freshness".to_string(),
            severity: Severity::Critical,
            detail: format!(
                "canonical chunks exist but no semantic index buckets under {}/indexed/",
                doctor_home_label()
            ),
            recommendation: Some(format!(
                "Run `aicx index` to materialize {}/indexed/<bucket>/embeddings.ndjson \
                 (use `aicx index --full-rescan` for a from-zero rebuild)",
                doctor_home_label()
            )),
        };
    }

    let mut missing: Vec<String> = Vec::new();
    let mut max_lag = Duration::ZERO;
    let mut stale_count = 0usize;
    let mut fresh_count = 0usize;

    for bucket in &buckets {
        let index_path = indexed_root.join(bucket).join("embeddings.ndjson");
        match index_path.metadata().and_then(|m| m.modified()) {
            Err(_) => missing.push(bucket.clone()),
            Ok(index_mtime) => {
                let lag = newest_chunk
                    .duration_since(index_mtime)
                    .unwrap_or(Duration::ZERO);
                if lag > Duration::ZERO {
                    stale_count += 1;
                    if lag > max_lag {
                        max_lag = lag;
                    }
                } else {
                    fresh_count += 1;
                }
            }
        }
    }

    if !missing.is_empty() {
        return CheckResult {
            name: "index_freshness".to_string(),
            severity: Severity::Critical,
            detail: format!(
                "semantic index missing for {} bucket(s): {}",
                missing.len(),
                missing.join(", ")
            ),
            recommendation: Some(format!(
                "Run `aicx index` to materialize {}/indexed/<bucket>/embeddings.ndjson \
                 (use `aicx index --full-rescan` for a from-zero rebuild)",
                doctor_home_label()
            )),
        };
    }

    if stale_count > 0 {
        let severity = if max_lag > Duration::from_secs(72 * 3600) {
            Severity::Critical
        } else {
            Severity::Warning
        };
        return CheckResult {
            name: "index_freshness".to_string(),
            severity,
            detail: format!(
                "semantic index stale in {stale_count} bucket(s); max lag {} seconds",
                max_lag.as_secs()
            ),
            recommendation: Some(format!(
                "Run `aicx index` to refresh {}/indexed/<bucket>/embeddings.ndjson \
                 (use `aicx index --full-rescan` to rebuild from zero)",
                doctor_home_label()
            )),
        };
    }

    CheckResult {
        name: "index_freshness".to_string(),
        severity: Severity::Green,
        detail: format!("semantic index fresh across {fresh_count} bucket(s)"),
        recommendation: None,
    }
}

pub(crate) fn check_index_consistency(base: &Path) -> CheckResult {
    let files = legacy_archive::scan_context_files_at(base).unwrap_or_default();
    let chunk_keys = files
        .iter()
        .map(|file| {
            (
                file.project.clone(),
                file.agent.clone(),
                file.date_compact.clone(),
            )
        })
        .collect::<BTreeSet<_>>();
    let index_path = base.join("index.json");
    if !index_path.exists() {
        return CheckResult {
            name: "index_consistency".to_string(),
            severity: if chunk_keys.is_empty() {
                Severity::Green
            } else {
                Severity::Warning
            },
            detail: format!(
                "index.json missing; {} store project/agent/date tuple(s) discovered",
                chunk_keys.len()
            ),
            recommendation: if chunk_keys.is_empty() {
                None
            } else {
                Some(format!(
                    "Run `aicx catalog rebuild` then `aicx index --full-rescan --cache-extracts` to rebuild lexical CURRENT (legacy {}/index.json is residual)",
                    doctor_home_label()
                ))
            },
        };
    }
    let raw = match sanitize::read_to_string_validated(&index_path) {
        Ok(raw) => raw,
        Err(err) => {
            return CheckResult {
                name: "index_consistency".to_string(),
                severity: Severity::Critical,
                detail: format!("Failed to read index.json: {err}"),
                recommendation: Some(format!(
                    "Check filesystem permissions on {}/index.json",
                    doctor_home_label()
                )),
            };
        }
    };
    let index = match serde_json::from_str::<legacy_archive::StoreIndex>(&raw) {
        Ok(index) => index,
        Err(err) => {
            return CheckResult {
                name: "index_consistency".to_string(),
                severity: Severity::Critical,
                detail: format!("index.json is malformed JSON: {err}"),
                recommendation: Some(format!(
                    "Backup residual {}/index.json; rebuild via `aicx catalog rebuild` + `aicx index --full-rescan --cache-extracts`",
                    doctor_home_label()
                )),
            };
        }
    };
    let mut index_keys = BTreeSet::new();
    for (project, project_index) in index.projects {
        for (agent, agent_index) in project_index.agents {
            for date in agent_index.dates {
                index_keys.insert((project.clone(), agent.clone(), date));
            }
        }
    }
    let orphaned = index_keys
        .difference(&chunk_keys)
        .cloned()
        .collect::<Vec<_>>();
    let missing = chunk_keys
        .difference(&index_keys)
        .cloned()
        .collect::<Vec<_>>();
    let sample = |items: &[(String, String, String)]| {
        items
            .iter()
            .take(3)
            .map(|(project, agent, date)| format!("{project}/{agent}/{date}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    CheckResult {
        name: "index_consistency".to_string(),
        severity: if orphaned.is_empty() && missing.is_empty() {
            Severity::Green
        } else {
            Severity::Warning
        },
        detail: if orphaned.is_empty() && missing.is_empty() {
            format!(
                "index.json matches {} store project/agent/date tuple(s)",
                chunk_keys.len()
            )
        } else {
            format!(
                "{} orphaned index tuple(s), {} missing index tuple(s); orphaned sample: {}; missing sample: {}",
                orphaned.len(),
                missing.len(),
                if orphaned.is_empty() {
                    "none".to_string()
                } else {
                    sample(&orphaned)
                },
                if missing.is_empty() {
                    "none".to_string()
                } else {
                    sample(&missing)
                }
            )
        },
        recommendation: if orphaned.is_empty() && missing.is_empty() {
            None
        } else {
            Some(format!(
                "Run `aicx catalog rebuild` + `aicx index --full-rescan --cache-extracts` to rebuild CURRENT (legacy {}/index.json is residual)",
                doctor_home_label()
            ))
        },
    }
}

pub(crate) fn newest_mtime(root: &Path) -> Option<SystemTime> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut newest = root.metadata().ok().and_then(|meta| meta.modified().ok());
    for entry in entries.flatten() {
        let path = entry.path();
        let candidate = if path.is_dir() {
            newest_mtime(&path)
        } else {
            entry.metadata().ok().and_then(|meta| meta.modified().ok())
        };
        newest = newest.into_iter().chain(candidate).max();
    }
    newest
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(crate) fn check_embedder_warmth(opts: &DoctorOptions) -> CheckResult {
    let cfg = crate::embedder::EmbeddingConfig::from_env();
    if cfg.backend == crate::embedder::BackendPreference::Cloud {
        let local = cfg
            .cloud
            .as_ref()
            .is_some_and(|cloud| is_local_embedder_url(&cloud.url));
        if !local && !opts.smoke {
            return CheckResult {
                name: "embedder_warmth".to_string(),
                severity: Severity::Skipped,
                detail: "warmth probe skipped; pass --smoke to enable".to_string(),
                recommendation: None,
            };
        }

        if opts.smoke
            && let Some(cloud) = cfg.cloud.as_ref()
        {
            let start = std::time::Instant::now();
            match cloud_embedder_probe(&cloud.url, &cloud.model) {
                Ok(_) => {
                    let elapsed = start.elapsed();
                    let severity = if elapsed < Duration::from_millis(500) {
                        Severity::Green
                    } else if elapsed < Duration::from_secs(3) {
                        Severity::Warning
                    } else {
                        Severity::Critical
                    };
                    return CheckResult {
                        name: "embedder_warmth".to_string(),
                        severity,
                        detail: format!("cloud embedder replied in {}ms", elapsed.as_millis()),
                        recommendation: None,
                    };
                }
                Err(e) => {
                    return CheckResult {
                        name: "embedder_warmth".to_string(),
                        severity: Severity::Critical,
                        detail: format!("cloud warmth probe failed: {e}"),
                        recommendation: None,
                    };
                }
            }
        }
    } else if opts.smoke {
        #[cfg(feature = "native-embedder")]
        {
            let start = std::time::Instant::now();
            match crate::embedder::EmbeddingEngine::new() {
                Ok(mut engine) => {
                    let _ = engine.embed_batch(&["aicx doctor probe".to_string()]);
                    let elapsed = start.elapsed();
                    let severity = if elapsed < Duration::from_millis(500) {
                        Severity::Green
                    } else if elapsed < Duration::from_secs(3) {
                        Severity::Warning
                    } else {
                        Severity::Critical
                    };
                    return CheckResult {
                        name: "embedder_warmth".to_string(),
                        severity,
                        detail: format!("native embedder replied in {}ms", elapsed.as_millis()),
                        recommendation: None,
                    };
                }
                Err(e) => {
                    return CheckResult {
                        name: "embedder_warmth".to_string(),
                        severity: Severity::Critical,
                        detail: format!("native warmth probe failed: {e}"),
                        recommendation: None,
                    };
                }
            }
        }
    }

    CheckResult {
        name: "embedder_warmth".to_string(),
        severity: if opts.smoke {
            Severity::Green
        } else {
            Severity::Skipped
        },
        detail: if opts.smoke {
            "warmth probe ran".to_string()
        } else {
            "warmth probe skipped".to_string()
        },
        recommendation: Some(
            "Run `aicx warmup` before one-shot semantic search after idle".to_string(),
        ),
    }
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub(crate) fn check_embedder_warmth(_opts: &DoctorOptions) -> CheckResult {
    CheckResult {
        name: "embedder_warmth".to_string(),
        severity: Severity::NotConfigured,
        detail: "binary built without embedder features".to_string(),
        recommendation: None,
    }
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(crate) fn is_local_embedder_url(url: &str) -> bool {
    url.contains("localhost:")
        || url.contains("127.0.0.1:")
        || url.contains("0.0.0.0:")
        || url.contains("[::1]:")
}

pub(crate) fn check_canonical_store(base: &Path) -> CheckResult {
    let store_root = base.join("store");
    if !store_root.exists() {
        return CheckResult {
            name: "canonical_store".to_string(),
            severity: Severity::Warning,
            detail: format!("Canonical store does not exist at {}", store_root.display()),
            recommendation: Some(
                "Run `aicx catalog rebuild` then `aicx index --cache-extracts` to populate"
                    .to_string(),
            ),
        };
    }
    let files = legacy_archive::scan_context_files_at(base).unwrap_or_default();
    // Fast inventory of in-flight/orphaned canonical-projection stages:
    // lease metadata only, payload is never read. A dead stage can retain
    // tens of gigabytes with no owner — surface it, never delete it.
    let stages =
        crate::legacy_archive::canonical_projection::inspect_projection_stages_at(&store_root);
    let Some(summary) = summarize_projection_stages(&stages) else {
        return CheckResult {
            name: "canonical_store".to_string(),
            severity: Severity::Green,
            detail: format!("{} chunk files indexed", files.len()),
            recommendation: None,
        };
    };

    CheckResult {
        name: "canonical_store".to_string(),
        severity: summary.severity,
        detail: format!(
            "{} chunk files indexed; {} projection stage(s): {}; sample: {}",
            files.len(),
            summary.count,
            summary.breakdown,
            summary.sample,
        ),
        recommendation: summary.recommendation,
    }
}

pub(crate) async fn check_steer_lance(base: &Path) -> CheckResult {
    let generation = match crate::vector_index::pin_current(&base.join("indexed/_all/hybrid")) {
        Ok(generation) => generation,
        Err(error) => {
            return CheckResult {
                name: "steer_current_metadata".into(),
                severity: Severity::Critical,
                detail: format!("published CURRENT metadata probe failed: {error:#}"),
                recommendation: Some(
                    "Check CURRENT and the generation directory permissions".into(),
                ),
            };
        }
    };
    let manifest_path = generation.join("manifest.json");
    if !manifest_path.is_file() {
        return CheckResult {
            name: "steer_current_metadata".to_string(),
            severity: Severity::NotConfigured,
            detail: format!(
                "published CURRENT metadata index is not built at {}",
                manifest_path.display()
            ),
            recommendation: Some("Build it with `aicx index`".to_string()),
        };
    }

    let warning = crate::source_index::source_coverage_warning(base, &generation);
    let mut result = match crate::vector_index::generations::usable_generation(&generation) {
        Ok(manifest) => CheckResult {
            name: "steer_current_metadata".to_string(),
            severity: Severity::Green,
            detail: format!(
                "published CURRENT metadata is queryable ({} documents)",
                manifest.lexical_doc_count
            ),
            recommendation: None,
        },
        Err(error) => {
            let recommendation = if aicx_retrieve::is_access_denied_error(&error) {
                "Do not rebuild the index — check sandbox or filesystem read permissions on CURRENT"
            } else {
                "Repair damaged CURRENT with `aicx index --full-rescan` or rebuild vectors with `aicx index --semantic --full-rescan`"
            };
            CheckResult {
                name: "steer_current_metadata".to_string(),
                severity: Severity::Critical,
                detail: format!("published CURRENT metadata probe failed: {error:#}"),
                recommendation: Some(recommendation.to_string()),
            }
        }
    };
    if let Some(warning) = warning {
        result.detail.push_str(&format!("; {warning}"));
        if result.severity == Severity::Green {
            result.severity = Severity::Warning;
            result.recommendation = Some(
                "Maintenance retries deferred sources. Inspect skipped or partially read sources and run `aicx index` after correcting them."
                    .into(),
            );
        }
    }
    result
}

pub(crate) fn check_steer_bm25(base: &Path) -> CheckResult {
    use crate::search_engine::{SemanticError, open_current_lexical_generation};

    match open_current_lexical_generation(base) {
        Ok((_, manifest, _)) => CheckResult {
            name: "steer_current_lexical".to_string(),
            severity: Severity::Green,
            detail: format!(
                "published CURRENT lexical artifact is compatible (commit={})",
                manifest.lexical_commit_id
            ),
            recommendation: None,
        },
        Err(error) => CheckResult {
            name: "steer_current_lexical".to_string(),
            severity: if matches!(error, SemanticError::IndexNotBuilt { .. }) {
                Severity::NotConfigured
            } else {
                Severity::Critical
            },
            detail: error.reason().to_string(),
            recommendation: Some(error.recommendation().to_string()),
        },
    }
}

pub(crate) fn check_state(base: &Path) -> CheckResult {
    let state_path = base.join("state.json");
    if !state_path.exists() {
        return CheckResult {
            name: "state".to_string(),
            severity: Severity::Warning,
            detail: "state.json does not exist (no extraction watermarks)".to_string(),
            recommendation: Some(
                "Will be created on first `aicx catalog rebuild` + `aicx index` run".to_string(),
            ),
        };
    }
    // state.json has a dedicated 128 MiB cap (see sanitize::MAX_STATE_JSON_BYTES);
    // the generic 8 MiB validated reader rejects realistic dedup histories
    // (200k+ chunks → state.json ~25 MB). Use the state-specific reader.
    let raw = match sanitize::read_state_json_validated(&state_path) {
        Ok(s) => s,
        Err(e) => {
            return CheckResult {
                name: "state".to_string(),
                severity: Severity::Critical,
                detail: format!("Failed to read state.json: {e}"),
                recommendation: Some(format!(
                    "Check filesystem permissions on {}/state.json",
                    doctor_home_label()
                )),
            };
        }
    };
    match serde_json::from_str::<serde_json::Value>(&raw) {
        Ok(_) => CheckResult {
            name: "state".to_string(),
            severity: Severity::Green,
            detail: format!("state.json parses cleanly ({} bytes)", raw.len()),
            recommendation: None,
        },
        Err(e) => CheckResult {
            name: "state".to_string(),
            severity: Severity::Critical,
            detail: format!("state.json is malformed JSON: {e}"),
            recommendation: Some(format!(
                "Backup and remove {}/state.json; will rebuild on next run",
                doctor_home_label()
            )),
        },
    }
}

pub(crate) fn check_sidecar_coverage(base: &Path) -> CheckResult {
    let files = legacy_archive::scan_context_files_at(base).unwrap_or_default();
    let context_corpus_files =
        legacy_archive::scan_context_corpus_files_at(base).unwrap_or_default();
    let total = files.len() + context_corpus_files.len();
    if total == 0 {
        return CheckResult {
            name: "sidecars".to_string(),
            severity: Severity::Green,
            detail: "no chunks to check".to_string(),
            recommendation: None,
        };
    }
    let mut missing = 0usize;
    for f in &files {
        let sidecar = legacy_archive::sidecar_path_for_chunk(&f.path);
        if !sidecar.exists() {
            missing += 1;
        }
    }
    for f in &context_corpus_files {
        if !f.sidecar_path.exists() {
            missing += 1;
        }
    }
    let coverage_pct = (((total - missing) as f64 / total as f64) * 100.0) as u32;
    let severity = if missing == 0 {
        Severity::Green
    } else if missing < total / 10 {
        Severity::Warning
    } else {
        Severity::Critical
    };
    CheckResult {
        name: "sidecars".to_string(),
        severity,
        detail: format!(
            "{}/{} chunks have sidecars ({}%)",
            total - missing,
            total,
            coverage_pct
        ),
        recommendation: if missing > 0 {
            Some(format!(
                "{} residual chunks missing sidecars; prefer `aicx catalog rebuild` + `aicx index --full-rescan --cache-extracts` over the retired card mill",
                missing
            ))
        } else {
            None
        },
    }
}

pub(crate) fn check_content_dedup(base: &Path) -> CheckResult {
    let mut seen: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for file in legacy_archive::scan_context_files_at(base).unwrap_or_default() {
        if let Some(sidecar) = legacy_archive::load_sidecar(&file.path)
            && let Some(hash) = sidecar.content_sha256
        {
            seen.entry(hash)
                .or_default()
                .push(file.path.display().to_string());
        }
    }
    for file in legacy_archive::scan_context_corpus_files_at(base).unwrap_or_default() {
        if let Some(hash) = file.sidecar.content_sha256 {
            seen.entry(hash)
                .or_default()
                .push(file.raw_path.display().to_string());
        }
    }
    let duplicates: Vec<_> = seen.values().filter(|paths| paths.len() > 1).collect();
    let duplicate_chunks: usize = duplicates.iter().map(|paths| paths.len()).sum();
    let duplicate_groups = duplicates.len();
    CheckResult {
        name: "content_dedup".to_string(),
        severity: if duplicate_groups == 0 {
            Severity::Green
        } else {
            Severity::Warning
        },
        detail: format!("{duplicate_groups} duplicate hash group(s), {duplicate_chunks} chunk(s)"),
        recommendation: if duplicate_groups > 0 {
            Some("Prefer `aicx catalog rebuild` + `aicx index --full-rescan --cache-extracts`; residual card-mill rebuild is retired".to_string())
        } else {
            None
        },
    }
}

pub(crate) fn check_empty_body_chunks(base: &Path) -> CheckResult {
    let report = empty_body_report(base);
    let total = report.total;
    if total == 0 {
        return CheckResult {
            name: "empty_body_chunks".to_string(),
            severity: Severity::Green,
            detail: "no chunks to inspect".to_string(),
            recommendation: None,
        };
    }

    let pct = (report.empty as f64 / total as f64) * 100.0;
    let severity = if pct > 5.0 {
        Severity::Critical
    } else if pct >= 0.5 {
        Severity::Warning
    } else {
        Severity::Green
    };
    let top_frames = report
        .by_frame_kind
        .iter()
        .take(5)
        .map(|(kind, count)| format!("{kind}:{count}"))
        .collect::<Vec<_>>()
        .join(", ");
    let sample = report
        .sample_paths
        .iter()
        .take(3)
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");

    CheckResult {
        name: "empty_body_chunks".to_string(),
        severity,
        detail: format!(
            "{} empty-body candidate(s) / {} chunks ({pct:.2}%); frame_kind: {}; sample: {}",
            report.empty,
            total,
            if top_frames.is_empty() {
                "none"
            } else {
                &top_frames
            },
            if sample.is_empty() { "none" } else { &sample }
        ),
        recommendation: if report.empty > 0 {
            Some(
                "Run `aicx doctor --prune-empty-bodies --apply` to move empty-body chunks to quarantine, or omit `--apply` for a reviewable script"
                    .to_string(),
            )
        } else {
            None
        },
    }
}

/// Aggregate noise filter activity across all sidecars in the canonical
/// store. Surfaces upstream emitters that produce excessive structural
/// scaffolding. Sidecars without `noise_lines_dropped` (older than commit
/// `ffe288a`) contribute `0` and are counted under `pre_filter_chunks`.
///
/// Severity policy:
/// - `Green` when no chunks have any dropped noise (clean corpus or
///   pre-filter-only).
/// - `Warning` when >50% of post-filter chunks recorded >10 dropped noise
///   lines — operator should investigate which agents/runs produced the
///   scaffolding.
/// - `Green` for any milder signal (filter doing its job invisibly).
pub(crate) fn check_noise_health(base: &Path) -> CheckResult {
    let files = legacy_archive::scan_context_files_at(base).unwrap_or_default();
    let total = files.len();
    if total == 0 {
        return CheckResult {
            name: "noise_health".to_string(),
            severity: Severity::Green,
            detail: "no chunks to inspect".to_string(),
            recommendation: None,
        };
    }

    let mut total_dropped: u64 = 0;
    let mut chunks_with_drops: usize = 0;
    let mut chunks_with_heavy_drops: usize = 0;
    let mut sidecars_read: usize = 0;
    let mut sidecars_pre_filter: usize = 0;

    for f in &files {
        let sidecar_path = f.path.with_extension("meta.json");
        let Ok(bytes) = std::fs::read(&sidecar_path) else {
            continue;
        };
        sidecars_read += 1;
        let Ok(sidecar) = serde_json::from_slice::<aicx_parser::ChunkMetadataSidecar>(&bytes)
        else {
            continue;
        };
        if sidecar.noise_lines_dropped == 0 {
            // Either pre-filter-era sidecar (field absent → 0) or genuinely
            // clean chunk. Indistinguishable here without a probe; surface
            // as informational.
            sidecars_pre_filter += 1;
            continue;
        }
        total_dropped += sidecar.noise_lines_dropped as u64;
        chunks_with_drops += 1;
        if sidecar.noise_lines_dropped > 10 {
            chunks_with_heavy_drops += 1;
        }
    }

    let post_filter_chunks = sidecars_read.saturating_sub(sidecars_pre_filter);
    let heavy_pct = if post_filter_chunks > 0 {
        (chunks_with_heavy_drops as f64 / post_filter_chunks as f64) * 100.0
    } else {
        0.0
    };

    let severity = if post_filter_chunks > 0 && heavy_pct > 50.0 {
        Severity::Warning
    } else {
        Severity::Green
    };

    let detail = format!(
        "{total_dropped} noise lines dropped across {chunks_with_drops}/{post_filter_chunks} post-filter chunks ({heavy_pct:.0}% heavy >10 lines); {sidecars_pre_filter} pre-filter sidecars"
    );

    let recommendation = if matches!(severity, Severity::Warning) {
        Some(
            "Heavy structural scaffolding in upstream emitters. Investigate which agents/runs produced the noise (check `aicx doctor --verbose` and ingestion sources).".to_string(),
        )
    } else {
        None
    };

    CheckResult {
        name: "noise_health".to_string(),
        severity,
        detail,
        recommendation,
    }
}

pub(crate) fn check_corpus_buckets(base: &Path) -> CheckResult {
    let store_root = base.join("store");
    if !store_root.exists() {
        return CheckResult {
            name: "corpus_buckets".to_string(),
            severity: Severity::Green,
            detail: format!("No corpus store exists at {}", store_root.display()),
            recommendation: None,
        };
    }

    let bucket_count = match count_corpus_buckets(&store_root) {
        Ok(count) => count,
        Err(e) => {
            return CheckResult {
                name: "corpus_buckets".to_string(),
                severity: Severity::Critical,
                detail: format!("Failed to read corpus buckets: {e}"),
                recommendation: Some(format!(
                    "Check filesystem permissions on {}",
                    store_root.display()
                )),
            };
        }
    };

    match scan_corpus_buckets(&store_root) {
        Ok(suspicious) if suspicious.is_empty() => CheckResult {
            name: "corpus_buckets".to_string(),
            severity: Severity::Green,
            detail: format!("All {bucket_count} top-level org buckets pass schema check"),
            recommendation: None,
        },
        Ok(suspicious) => CheckResult {
            name: "corpus_buckets".to_string(),
            severity: Severity::Warning,
            detail: format!(
                "{} suspicious bucket(s): {}",
                suspicious.len(),
                suspicious
                    .iter()
                    .take(5)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            recommendation: Some(
                "Run `aicx doctor --fix-buckets --dry-run` to preview the quarantine plan, \
                 then `aicx doctor --fix-buckets` to move text-extracted-junk and template \
                 placeholder buckets to $HOME/.aicx/quarantine/<timestamp>/"
                    .to_string(),
            ),
        },
        Err(e) => CheckResult {
            name: "corpus_buckets".to_string(),
            severity: Severity::Critical,
            detail: format!("Failed to read corpus buckets: {e}"),
            recommendation: Some(format!(
                "Check filesystem permissions on {}",
                store_root.display()
            )),
        },
    }
}

pub(crate) fn count_corpus_buckets(store_root: &Path) -> Result<usize> {
    let mut count = 0usize;
    for entry in
        crate::sanitize::read_dir_validated(store_root).context("read legacy corpus root")?
    {
        let entry = entry.context("read corpus store entry")?;
        if entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false) {
            count += 1;
        }
    }
    Ok(count)
}

/// Scan top-level corpus buckets and return only the **suspicious** ones —
/// folder names that fail [`is_valid_repo_bucket_name`] / [`is_valid_repo_project_slug`].
///
/// Preserve case and leading dots or underscores. Report template placeholders,
/// embedded shell punctuation, newlines and invalid path components.
pub(crate) fn scan_corpus_buckets(store_root: &Path) -> Result<Vec<String>> {
    let mut suspicious = Vec::new();
    if !store_root.exists() {
        return Ok(suspicious);
    }

    for org_entry in
        crate::sanitize::read_dir_validated(store_root).context("read legacy corpus root")?
    {
        let org_entry = org_entry.context("read corpus store entry")?;
        if !org_entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false) {
            continue;
        }
        let Ok(org) = org_entry.file_name().into_string() else {
            continue;
        };

        if !is_valid_repo_bucket_name(&org) {
            suspicious.push(org);
            continue;
        }

        // Org folder is valid → check each repo subfolder.
        for repo_entry in crate::sanitize::read_dir_validated(&org_entry.path())
            .with_context(|| format!("read corpus org bucket `{org}`"))?
        {
            let repo_entry = repo_entry.context("read corpus repo entry")?;
            if !repo_entry
                .file_type()
                .map(|ty| ty.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let Ok(repo) = repo_entry.file_name().into_string() else {
                continue;
            };
            let slug = format!("{org}/{repo}");
            if !is_valid_repo_project_slug(&slug) {
                suspicious.push(slug);
            }
        }
    }

    suspicious.sort();
    Ok(suspicious)
}

pub(crate) async fn attempt_steer_rebuild(base: &Path) -> Result<String> {
    let steer_db = base.join("steer_db");
    let steer_bm25 = base.join("steer_bm25");
    let steer_meta = base.join("steer_index_meta.json");

    let mut removed = Vec::new();
    if steer_db.exists() {
        std::fs::remove_dir_all(&steer_db).context("remove steer_db")?;
        removed.push("steer_db");
    }
    if steer_bm25.exists() {
        std::fs::remove_dir_all(&steer_bm25).context("remove steer_bm25")?;
        removed.push("steer_bm25");
    }
    if steer_meta.exists() {
        std::fs::remove_file(&steer_meta).context("remove steer_index_meta.json")?;
        removed.push("steer_index_meta.json");
    }

    Ok(format!(
        "removed retired steer artifacts: {}; CURRENT is owned by `aicx index`",
        if removed.is_empty() {
            "nothing".to_string()
        } else {
            removed.join(", ")
        }
    ))
}

#[cfg(test)]
mod fast_health_budget_tests {
    use super::*;

    #[test]
    fn no_service_endpoint_without_configuration() {
        // Isolate process-wide variables and check the decision before any
        // socket is opened. Never try to bind or probe a default service.
        const CHILD: &str = "AICX_DOCTOR_ENDPOINT_TEST_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let home = std::env::temp_dir().join(format!("empty-home-{}", std::process::id()));
            assert!(!home.exists());
            assert_eq!(configured_service_endpoint(Some(&home)), None);
            return;
        }
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "no_service_endpoint_without_configuration",
                "--test-threads=1",
            ])
            .env(CHILD, "1")
            .env_remove("AICX_MCP_PORT")
            .env_remove("XDG_CONFIG_HOME")
            .status()
            .unwrap();
        assert!(status.success());
    }

    fn opts() -> DoctorOptions {
        DoctorOptions {
            rebuild_steer_index: false,
            fix_buckets: false,
            dry_run: false,
            rebuild_sidecars: false,
            prune_empty_bodies: false,
            apply_prune_empty_bodies: false,
            migrate_identities: false,
            apply_migrate_identities: false,
            check_dedup: false,
            verbose: false,
            smoke: false,
        }
    }

    fn fixture(tag: &str, dirs: usize, files_per_dir: usize) -> PathBuf {
        let base = std::env::temp_dir().join(format!(
            "aicx-doctor-budget-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        for d in 0..dirs {
            let dir = base
                .join("store")
                .join("sampleorg")
                .join(format!("repo-{d}"));
            std::fs::create_dir_all(&dir).unwrap();
            for f in 0..files_per_dir {
                let chunk = dir.join(format!("chunk-{f}.md"));
                std::fs::write(&chunk, "# chunk\n").unwrap();
                std::fs::write(chunk.with_extension("meta.json"), "{}").unwrap();
            }
        }
        base
    }

    #[test]
    fn fast_pass_respects_the_fs_call_budget_and_degrades_to_unknown() {
        crate::test_home::isolated_home!();
        // red-first instrumentation: with a budget far below the tree
        // size the fast pass must stop traversing (bounded call count) and
        // refuse to certify — unknown, never a silent full scan.
        let base = fixture("tiny-budget", 6, 6);
        let limit = 10usize;
        let mut budget = FsBudget::new(limit);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let report = rt.block_on(run_fast_impl(&base, &opts(), &mut budget));

        assert!(
            budget.used() <= limit + 8,
            "fast pass kept charging after exhaustion: used {} vs limit {limit}",
            budget.used()
        );
        assert_eq!(
            report.canonical_store.severity,
            Severity::Unknown,
            "with no walk and no index.json the store inventory is unknown: {:?}",
            report.canonical_store
        );
        assert!(
            report
                .canonical_store
                .recommendation
                .as_deref()
                .is_some_and(|rec| rec.contains("aicx doctor --deep")),
            "unknown inventory must point at the deep command"
        );
        assert_eq!(report.index_freshness.severity, Severity::Unknown);
        assert_eq!(report.sidecars.severity, Severity::Unknown);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fast_pass_fully_verifies_small_stores_within_budget() {
        crate::test_home::isolated_home!();
        let base = fixture("small", 2, 3);
        let mut budget = FsBudget::new(FAST_HEALTH_FS_BUDGET);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let report = rt.block_on(run_fast_impl(&base, &opts(), &mut budget));

        assert_eq!(report.canonical_store.severity, Severity::Green);
        assert!(
            report
                .canonical_store
                .detail
                .contains("6 chunk file(s) counted by bounded walk"),
            "completed bounded walk must yield the exact chunk count: {}",
            report.canonical_store.detail
        );
        assert_eq!(report.sidecars.severity, Severity::Green);
        assert!(budget.used() <= FAST_HEALTH_FS_BUDGET);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn fast_pass_missing_sampled_sidecar_fails_closed_to_warning() {
        crate::test_home::isolated_home!();
        let base = fixture("missing-sidecar", 1, 3);
        // Remove one sidecar: the sampled invariant must degrade, not shrug.
        let victim = base
            .join("store")
            .join("sampleorg")
            .join("repo-0")
            .join("chunk-1.meta.json");
        std::fs::remove_file(&victim).unwrap();
        let mut budget = FsBudget::new(FAST_HEALTH_FS_BUDGET);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let report = rt.block_on(run_fast_impl(&base, &opts(), &mut budget));
        assert_eq!(report.sidecars.severity, Severity::Warning);
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A GGUF config pinned to a real file on disk, built by hand so the
    /// check never consults the host's env, `config.toml`, or HF cache.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    fn present_gguf_model(
        tag: &str,
        backend: crate::embedder::BackendPreference,
    ) -> (PathBuf, crate::embedder::EmbeddingConfig) {
        let base = fixture(tag, 0, 0);
        std::fs::create_dir_all(&base).unwrap();
        let model = base.join("model.Q4_K_M.gguf");
        std::fs::write(&model, b"not-a-real-gguf").unwrap();
        let cfg = crate::embedder::EmbeddingConfig {
            backend,
            model_path: Some(model),
            ..Default::default()
        };
        (base, cfg)
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn fast_semantic_health_trusts_model_presence_without_loading_the_engine() {
        // Issue #88: fast health loaded the GGUF model (and warmed Metal)
        // whenever the file existed, blowing its latency bound.
        for backend in [
            crate::embedder::BackendPreference::Gguf,
            crate::embedder::BackendPreference::Auto,
        ] {
            let (base, cfg) = present_gguf_model("semantic-fast", backend);
            let pings = std::cell::Cell::new(0usize);
            let result = semantic_health_with(&cfg, &opts(), &base, false, || {
                pings.set(pings.get() + 1);
                Ok("engine loaded".to_string())
            });

            assert_eq!(
                pings.get(),
                0,
                "fast health must not load the native engine"
            );
            assert_eq!(result.severity, Severity::Green, "{result:?}");
            assert_eq!(
                result.detail,
                format!(
                    "native model available at {} (pass --smoke for engine probe); backend={} current_dense=not_built",
                    cfg.model_path.as_ref().unwrap().display(),
                    backend.as_str()
                )
            );
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn smoke_and_deep_semantic_health_still_probe_the_engine() {
        let smoke = DoctorOptions {
            smoke: true,
            ..opts()
        };
        for (label, run_opts, deep) in [("smoke", smoke, false), ("deep", opts(), true)] {
            let (base, cfg) = present_gguf_model(label, crate::embedder::BackendPreference::Gguf);
            let pings = std::cell::Cell::new(0usize);
            let result = semantic_health_with(&cfg, &run_opts, &base, deep, || {
                pings.set(pings.get() + 1);
                Err("model load failed".to_string())
            });

            assert_eq!(pings.get(), 1, "{label} must probe the engine exactly once");
            assert_eq!(result.severity, Severity::Warning, "{label}: {result:?}");
            assert!(
                result
                    .detail
                    .contains("embedder info probe failed: model load failed"),
                "{label} must surface the engine failure"
            );
            let _ = std::fs::remove_dir_all(&base);
        }
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn cloud_semantic_health_warns_when_the_api_key_is_missing_and_never_prints_it() {
        let env_name = "AICX_DOCTOR_FIXTURE_EMBED_KEY";
        let previous = std::env::var_os(env_name);
        unsafe { std::env::remove_var(env_name) };
        let base = fixture("cloud-missing-key", 0, 0);
        std::fs::create_dir_all(&base).unwrap();
        let cfg = crate::embedder::EmbeddingConfig {
            backend: crate::embedder::BackendPreference::Cloud,
            cloud: Some(crate::embedder::CloudEmbeddingConfig {
                url: "http://127.0.0.1:9/v1/embeddings".to_string(),
                model: "fixture-model".to_string(),
                api_key_env: Some(env_name.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let missing = semantic_health_with(&cfg, &opts(), &base, false, || {
            panic!("a missing key must not open a network probe");
        });
        assert_eq!(missing.severity, Severity::Warning);
        assert!(
            missing.detail.contains(env_name),
            "warning must name the env var"
        );
        assert!(
            missing.detail.contains("backend=cloud"),
            "detail must name the backend"
        );
        assert!(
            missing.detail.contains("current_dense=not_built"),
            "detail must say dense data is absent"
        );
        let recommendation = missing
            .recommendation
            .expect("missing key needs one remediation");
        assert!(recommendation.contains(env_name));
        assert!(recommendation.contains("secrets.env"));
        assert!(recommendation.contains("0600"));

        let fixture_val = "super-fixture-value";
        let secrets = base.join("secrets.env");
        std::fs::write(&secrets, format!("{env_name}={fixture_val}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o644)).unwrap();
            let loose = semantic_health_with(&cfg, &opts(), &base, false, || {
                panic!("a world-readable secrets.env must not count as a key");
            });
            assert_eq!(loose.severity, Severity::Warning);
            let rendered = format!("{} {:?}", loose.detail, loose.recommendation);
            assert!(!rendered.contains(fixture_val));
            std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let resolved = semantic_health_with(&cfg, &opts(), &base, false, || {
            panic!("a resolved key on the fast path must not open a network probe");
        });
        assert_eq!(resolved.severity, Severity::Green);
        assert!(
            resolved.detail.contains("key_source=secrets_env"),
            "key present only in secrets.env must say so"
        );
        assert!(resolved.detail.contains("backend=cloud"));
        assert!(resolved.detail.contains("current_dense=not_built"));
        let rendered = format!("{} {:?}", resolved.detail, resolved.recommendation);
        assert!(!rendered.contains(fixture_val));

        match previous {
            Some(value) => unsafe { std::env::set_var(env_name, value) },
            None => unsafe { std::env::remove_var(env_name) },
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn fast_semantic_inventory_uses_bounded_header_and_identity_without_whole_payload_hash() {
        use aicx_retrieve::{
            ChunkRef, DenseChunkRef, DenseIndex, Distance, MMAP_DENSE_KIND,
            MMAP_DENSE_PAYLOAD_FILE_NAME, Manifest, MmapDenseAdapter, source_hash_bytes,
        };
        use chrono::Utc;

        let (base, cfg) =
            present_gguf_model("dense-bounded", crate::embedder::BackendPreference::Gguf);
        let hybrid_root = base.join("indexed/_all/hybrid");
        let gen_id = "g-bounded-test";
        let gen_dir = hybrid_root.join("generations").join(gen_id);
        std::fs::create_dir_all(&gen_dir).unwrap();
        std::fs::write(hybrid_root.join("CURRENT"), format!("{gen_id}\n")).unwrap();

        let source_hash = "deadbeef";
        let payload_path = gen_dir.join(MMAP_DENSE_PAYLOAD_FILE_NAME);
        let mut adapter = MmapDenseAdapter::create(
            &payload_path,
            2,
            Distance::Cosine,
            source_hash_bytes(source_hash),
        );
        adapter
            .build(&[DenseChunkRef {
                chunk: ChunkRef {
                    id: "c1".to_string(),
                    source_path: "s1".to_string(),
                    text: "bounded inventory fixture".to_string(),
                    metadata: serde_json::json!({}),
                },
                embedding: vec![1.0, 0.0],
            }])
            .unwrap();

        let now = Utc::now();
        let mut manifest = Manifest {
            schema_version: "2.0".to_string(),
            generation_id: gen_id.to_string(),
            writer_version: "0.17.2".to_string(),
            build_id: "0.17.2".to_string(),
            source_chunk_count: 1,
            source_hash_blake3: hex::encode(source_hash_bytes(source_hash)),
            semantic_input_contract: None,
            source_policy_fingerprint: None,
            dense_payload_blake3: None,
            dense_payload_identity: None,
            embedder_model: "fixture".to_string(),
            embedder_url_hash: "local".to_string(),
            embedder_dim: 2,
            embedder_distance: "cosine".to_string(),
            dense_count: 1,
            dense_kind: MMAP_DENSE_KIND.to_string(),
            lexical_commit_id: "tantivy_lexical_v3_folded_dictation".to_string(),
            lexical_doc_count: 1,
            build_started_at: now,
            build_completed_at: now,
            build_wall_seconds: 0,
            fusion_algorithm: "rrf".to_string(),
            fusion_k: 60,
        };
        manifest.seal_dense_payload(&gen_dir).unwrap();
        manifest
            .write_to_path(&gen_dir.join("manifest.json"))
            .unwrap();

        // Sealed payload with matching identity + header reports built on fast path.
        let fast_built = semantic_health_with(&cfg, &opts(), &base, false, || Ok("ok".into()));
        assert!(fast_built.detail.contains("current_dense=built"));

        // Missing identity receipt avoids whole-payload hashing on fast path -> unknown,
        // while deep validation opens and verifies the payload -> built.
        manifest.dense_payload_identity = None;
        manifest
            .write_to_path(&gen_dir.join("manifest.json"))
            .unwrap();
        let fast_unknown = semantic_health_with(&cfg, &opts(), &base, false, || Ok("ok".into()));
        assert!(fast_unknown.detail.contains("current_dense=unknown"));
        let deep_built = semantic_health_with(&cfg, &opts(), &base, true, || Ok("ok".into()));
        assert!(deep_built.detail.contains("current_dense=built"));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn check_steer_lance_never_creates_empty_tantivy_index_when_meta_missing() {
        let root = std::env::temp_dir().join(format!(
            "aicx-doctor-readonly-meta-missing-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let hybrid_root = root.join("indexed/_all/hybrid");
        let gen_id = "g-missing-tantivy-meta";
        let gen_dir = hybrid_root.join("generations").join(gen_id);
        std::fs::create_dir_all(&gen_dir).expect("create gen_dir");
        std::fs::write(hybrid_root.join("CURRENT"), format!("{gen_id}\n")).expect("write CURRENT");
        std::fs::write(gen_dir.join("manifest.json"), "{}").expect("write manifest placeholder");

        let tantivy_dir = gen_dir.join(aicx_retrieve::TANTIVY_INDEX_DIR);
        assert!(!tantivy_dir.exists());

        let result = check_steer_lance(&root).await;
        assert_eq!(result.severity, Severity::Critical);
        assert!(
            !tantivy_dir.exists(),
            "doctor must never create tantivy_lex/ or an empty meta.json when probing a broken generation"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn managed_npm_prefix_divergence_allows_same_prefix_layout_shift_and_warns_across_prefixes() {
        let root = std::env::temp_dir().join(format!(
            "aicx-doctor-npm-prefix-drift-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");
        let link_dir = home.join(".aicx/bin");
        let p1_nested = root.join("prefix-a/lib/node_modules/@loctree/aicx/node_modules/@loctree/aicx-darwin-arm64/bin/aicx");
        let p1_hoisted = root.join("prefix-a/lib/node_modules/@loctree/aicx-darwin-arm64/bin/aicx");
        let p2_hoisted = root.join("prefix-b/lib/node_modules/@loctree/aicx-darwin-arm64/bin/aicx");
        for path in [&p1_nested, &p1_hoisted, &p2_hoisted] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"bin").unwrap();
        }
        std::fs::create_dir_all(&link_dir).unwrap();
        let owner_a = npm_prefix_owner_for_binary(&p1_nested).expect("owner a");
        std::fs::write(link_dir.join("aicx.owner"), format!("{owner_a}\n")).unwrap();

        // Same prefix across nested -> hoisted layout change: no drift.
        assert_eq!(
            managed_npm_prefix_divergence(&home, &p1_hoisted, None),
            None
        );

        // Different npm prefix: reports both prefixes and an explicit switch command.
        let shim_b = root.join("prefix-b/bin/aicx");
        let (service_owner, cli_owner, switch_cmd) =
            managed_npm_prefix_divergence(&home, &p2_hoisted, Some(&shim_b.to_string_lossy()))
                .expect("different npm prefix must report divergence");
        assert_eq!(service_owner, owner_a);
        assert_ne!(service_owner, cli_owner);
        assert!(switch_cmd.contains("AICX_BIN="));
        assert!(switch_cmd.contains("aicx doctor --repair-runtime"));
        assert!(switch_cmd.contains("prefix-b/bin/aicx"));

        let _ = std::fs::remove_dir_all(&root);
    }
}
