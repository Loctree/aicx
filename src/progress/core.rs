use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::failures::FailureRecord;

#[derive(Clone, Debug)]
pub enum PhaseOutcome {
    Ok {
        elapsed_ms: u64,
        summary: String,
    },
    Failed {
        elapsed_ms: u64,
        error: String,
        recovery_hint: Option<String>,
    },
}

impl PhaseOutcome {
    pub fn elapsed_ms(&self) -> u64 {
        match self {
            PhaseOutcome::Ok { elapsed_ms, .. } | PhaseOutcome::Failed { elapsed_ms, .. } => {
                *elapsed_ms
            }
        }
    }

    pub fn is_ok(&self) -> bool {
        matches!(self, PhaseOutcome::Ok { .. })
    }
}

pub trait Reporter: Send + Sync {
    fn phase_start(&self, phase: &Phase);
    fn phase_tick(&self, phase: &Phase, current: u64);
    fn phase_finish(&self, phase: &Phase, outcome: &PhaseOutcome);
}

#[derive(Clone)]
pub struct Phase {
    pub name: &'static str,
    pub started_at: Instant,
    pub total: Option<u64>,
    pub(super) completed: Arc<Mutex<u64>>,
    pub(super) reporter: Arc<dyn Reporter>,
}

impl Phase {
    pub fn start(reporter: Arc<dyn Reporter>, name: &'static str, total: Option<u64>) -> Self {
        let phase = Self {
            name,
            started_at: Instant::now(),
            total,
            completed: Arc::new(Mutex::new(0)),
            reporter,
        };
        phase.reporter.phase_start(&phase);
        phase
    }

    pub fn tick(&self, current: u64) {
        let mut completed = self.completed.lock().unwrap_or_else(|e| e.into_inner());
        if current > *completed {
            *completed = current;
        }
        self.reporter.phase_tick(self, current);
    }

    /// Heartbeat tick for a phase with a known total: repeats only the highest
    /// real completed count (from [`Phase::tick`] or [`Heartbeat::raise_floor`]),
    /// serialized with [`Phase::tick`] so ticks never reorder backwards.
    pub(super) fn emit_heartbeat_for_total(&self, floor: u64) {
        let mut completed = self.completed.lock().unwrap_or_else(|e| e.into_inner());
        if floor > *completed {
            *completed = floor;
        }
        let value = *completed;
        self.reporter.phase_tick(self, value);
    }

    /// Heartbeat tick for a phase without a known total: keeps the monotonic
    /// liveness counter floored by any real progress.
    pub(super) fn emit_heartbeat_unbounded(&self, floor: u64, count: u64) {
        let completed = self.completed.lock().unwrap_or_else(|e| e.into_inner());
        let value = count.max(floor).max(*completed);
        self.reporter.phase_tick(self, value);
    }

    pub fn finish_ok(self, summary: impl Into<String>) -> PhaseOutcome {
        let outcome = PhaseOutcome::Ok {
            elapsed_ms: self.started_at.elapsed().as_millis() as u64,
            summary: summary.into(),
        };
        self.reporter.phase_finish(&self, &outcome);
        outcome
    }

    pub fn finish_err(
        self,
        error: impl std::fmt::Display,
        recovery_hint: Option<&'static str>,
    ) -> FailureRecord {
        let elapsed_ms = self.started_at.elapsed().as_millis() as u64;
        let outcome = PhaseOutcome::Failed {
            elapsed_ms,
            error: error.to_string(),
            recovery_hint: recovery_hint.map(str::to_string),
        };
        self.reporter.phase_finish(&self, &outcome);
        FailureRecord {
            phase: self.name,
            elapsed_ms,
            error: error.to_string(),
            recovery_hint: recovery_hint.map(str::to_string),
        }
    }
}

/// Default recovery hint for a known phase. Returns `None` for unknown
/// phase names so callers can decide whether to fall back to a generic
/// hint or omit the line entirely.
pub fn recovery_hint_for(phase: &str) -> Option<&'static str> {
    match phase {
        "steer_sync" | "bm25_sync" => Some("aicx doctor --rebuild-steer-index"),
        // Card-mill `aicx store` is deleted. Corpus recovery is catalog +
        // source-driven index (optional extract cache).
        "source_scan" | "dedup" | "self_echo" | "segment" | "render" => {
            Some("aicx catalog rebuild && aicx index --cache-extracts")
        }
        _ => None,
    }
}
