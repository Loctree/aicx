use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::core::Phase;

struct StopSignal {
    stopped: Mutex<bool>,
    cvar: Condvar,
}

impl StopSignal {
    fn new() -> Self {
        Self {
            stopped: Mutex::new(false),
            cvar: Condvar::new(),
        }
    }

    fn signal(&self) {
        let mut stopped = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        *stopped = true;
        self.cvar.notify_all();
    }

    /// Wait until `duration` elapses or `signal()` is called.
    /// Returns `true` when stopped before the deadline.
    fn wait_or_stop(&self, duration: Duration) -> bool {
        let deadline = Instant::now() + duration;
        let mut stopped = self.stopped.lock().unwrap_or_else(|e| e.into_inner());
        while !*stopped {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, wait_result) = self
                .cvar
                .wait_timeout(stopped, remaining)
                .unwrap_or_else(|e| e.into_inner());
            stopped = guard;
            if wait_result.timed_out() {
                return *stopped;
            }
        }
        true
    }
}

/// Background heartbeat that ticks `phase` on a fixed cadence until
/// dropped (or [`Heartbeat::stop`] is called). Used to keep the operator
/// surface alive during opaque sub-calls — large source scans, slow
/// segmentation passes, or any phase where inline per-item progress is
/// inconvenient to thread through.
///
/// When `phase.total` is `Some(_)`, heartbeats repeat only the real
/// completed count (`0` until real progress is reported via [`Phase::tick`]
/// or [`Heartbeat::raise_floor`]) so slow work never appears further along
/// than it really is. When `phase.total` is `None`, heartbeats emit their
/// monotonically increasing liveness counter (floored by any real progress)
/// to keep throttled logs and spinners moving.
pub struct Heartbeat {
    handle: Option<JoinHandle<()>>,
    stop: Arc<StopSignal>,
    floor: Arc<AtomicU64>,
}

impl Heartbeat {
    /// Spawn a heartbeat that ticks every `interval`. `interval` is
    /// clamped to at least 250ms so a stray zero from a caller doesn't
    /// hot-spin a thread.
    pub fn spawn(phase: Phase, interval: Duration) -> Self {
        // Constant-interval variant is a degenerate backoff where the
        // upper bound equals the initial value. Delegating keeps the
        // backoff loop the single source of truth.
        Self::spawn_with_backoff(phase, interval, interval)
    }

    /// Spawn a heartbeat that ticks on an exponential-backoff schedule:
    /// `initial`, `2*initial`, `4*initial`, ..., capped at `max`. Use
    /// this for long opaque phases (multi-minute segmentation, large
    /// extract scans) where a constant 2s tick floods the structured
    /// log without telling the operator anything new past the first few
    /// ticks. Initial ticks land fast so operators see the phase came
    /// alive; later ticks settle to the cap so a 20-minute phase emits
    /// ~20 heartbeat lines instead of ~600.
    ///
    /// `initial` is clamped to ≥250ms (anti hot-spin) and `max` is
    /// clamped to ≥`initial` (so callers can't accidentally invert
    /// the schedule).
    pub fn spawn_with_backoff(phase: Phase, initial: Duration, max: Duration) -> Self {
        let initial = initial.max(Duration::from_millis(250));
        let max = max.max(initial);
        let stop = Arc::new(StopSignal::new());
        let floor = Arc::new(AtomicU64::new(0));
        let stop_clone = stop.clone();
        let floor_clone = floor.clone();
        let phase_clone = phase.clone();
        let handle = thread::spawn(move || {
            let mut count: u64 = 0;
            let mut interval = initial;
            while !stop_clone.wait_or_stop(interval) {
                let f = floor_clone.load(Ordering::Relaxed);
                if phase_clone.total.is_some() {
                    phase_clone.emit_heartbeat_for_total(f);
                } else {
                    count = count.saturating_add(1);
                    phase_clone.emit_heartbeat_unbounded(f, count);
                }
                // Double the interval for the next sleep, capped at `max`.
                interval = interval.checked_mul(2).unwrap_or(max).min(max);
            }
        });
        Self {
            handle: Some(handle),
            stop,
            floor,
        }
    }

    /// Raise the floor for the next heartbeat tick. Use this when real
    /// progress lands (e.g. an agent's extract just returned N entries)
    /// so the next emitted heartbeat tick reflects accumulated work
    /// instead of regressing to the raw heartbeat count.
    pub fn raise_floor(&self, value: u64) {
        self.floor.fetch_max(value, Ordering::Relaxed);
    }

    /// Stop the heartbeat eagerly and join the thread. Equivalent to
    /// dropping, but explicit at the call site.
    pub fn stop(mut self) {
        self.stop.signal();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.stop.signal();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}
