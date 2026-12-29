//! Semantic search dispatch with typed diagnostics.
//!
//! The library primitive is **semantic-by-contract**: a query is encoded
//! through the in-process embedder ([`crate::embedder`], which re-exports
//! the local [`aicx_embeddings`] crate's GGUF + cloud HTTP stack) and
//! matched against the published catalog-and-extract retrieval generation.
//!
//! The primitive never pretends fuzzy results are semantic. When a precondition is missing
//! (embedder unhydrated, index not built, empty/low-signal corpus,
//! dimension mismatch between query and index), [`try_semantic_search`]
//! returns a typed [`SemanticError`] with a human-readable `reason` AND
//! an actionable `recommendation`. The CLI may then explicitly degrade to
//! filesystem-fuzzy while surfacing the semantic failure in its rendered output.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

std::thread_local! {
    /// CLI-only recovery selection. The process executes one command, while
    /// library/MCP callers pass `SemanticSearchFilters::legacy_dense` directly.
    pub static LEGACY_DENSE_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde::Serialize;

use aicx_retrieve::{
    ExecutedPath, LexicalEvidenceClass, RequestedMode, RetrievalCompleteness, RetrievalEvidence,
    RetrievalOutcome, classify_lexical_evidence, is_lexical_boilerplate,
};

use crate::extraction::projection::{ProjectionKind, ProjectionSpec, ProjectionWindow, ResultBody};
use crate::rank::FuzzyResult;
use crate::sanitize::normalize_query;
use crate::source_index::{
    SearchCoverage, SearchCoverageGeneration, search_coverage_for_generation,
};
use crate::timeline::FrameKind;

mod query_dates;
mod utterance_search;
pub use query_dates::extract_date_from_query;
pub use utterance_search::UtteranceSource;
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
use utterance_search::question_input;
pub(crate) use utterance_search::{Found, UtteranceSearch, asks_a_question};

/// Search options that control rendering. Limits, sorting and retrieval
/// filters select hits before this projection is applied.
#[derive(Debug, Clone)]
pub struct SearchProjectionFlags<'a> {
    pub projects: &'a [String],
    /// CLI `-H` (`0` = all time -> unbounded window).
    pub hours: u64,
    pub since: Option<&'a str>,
    pub until: Option<&'a str>,
    pub score: Option<u8>,
    /// `--frame-kind`, mapped through `ProjectionKind::from_legacy_frame_kind`.
    pub frame_kind: Option<FrameKind>,
    pub dialog: bool,
    pub result: ResultBody,
    pub lineage_depth: Option<usize>,
}

/// Build the `ProjectionSpec` for `aicx search`.
///
/// Without `--frame-kind`, include every frame the index admitted.
/// The separate `--kind` filter selects a document class such as
/// `conversations` or `plans`.
pub fn projection_spec_for_search(flags: &SearchProjectionFlags<'_>) -> ProjectionSpec {
    let mut spec = ProjectionSpec::full();
    spec.result = flags.result;
    spec.dialog = flags.dialog;
    spec.lineage_depth = flags.lineage_depth;
    spec.project = flags.projects.to_vec();
    spec.score = flags.score;
    spec.window = ProjectionWindow {
        hours: (flags.hours > 0).then_some(flags.hours),
        since: flags.since.map(str::to_string),
        until: flags.until.map(str::to_string),
    };
    if let Some(kind) = flags
        .frame_kind
        .and_then(|kind| ProjectionKind::from_legacy_frame_kind(kind.as_str()))
    {
        spec.kinds = vec![kind];
    }
    spec
}

/// Apply the output projection to a finalized hit set. View-only: the index
/// and the stored chunks are untouched; a hit is kept or dropped, and a
/// `tool_call` hit's matched lines render as stub / head / full per
/// `spec.result` (`$ cmd [N lines, sha256:…]` is the razor).
pub fn project_search_results(
    results: Vec<FuzzyResult>,
    spec: &ProjectionSpec,
) -> Vec<FuzzyResult> {
    results
        .into_iter()
        .filter(|hit| spec.score.is_none_or(|floor| hit.score >= floor))
        .filter(|hit| {
            match hit
                .frame_kind
                .as_deref()
                .and_then(ProjectionKind::from_legacy_frame_kind)
            {
                Some(kind) => spec.emits_kind(kind),
                // A frame filter does not apply to documents such as plans or reports.
                None => true,
            }
        })
        .map(|mut hit| {
            let is_shell = hit
                .frame_kind
                .as_deref()
                .and_then(ProjectionKind::from_legacy_frame_kind)
                == Some(ProjectionKind::ShellAction);
            if is_shell {
                let command = hit.matched_lines.first().cloned().unwrap_or_default();
                let body = hit
                    .matched_lines
                    .iter()
                    .skip(1)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n");
                let hash = aicx_parser::engine::sha256_hex(body.as_bytes());
                hit.matched_lines = spec
                    .project_shell_result(command.trim_end_matches('\n'), &body, &hash)
                    .lines()
                    .map(str::to_string)
                    .collect();
            } else if spec.max_message_chars != 0 {
                hit.matched_lines = hit
                    .matched_lines
                    .iter()
                    .map(|line| spec.project_message_body(line))
                    .collect();
            }
            hit
        })
        .collect()
}

/// Stderr note for a non-razor projection on search, so the operator sees
/// which view produced the hits. `--lineage` is accepted on search for
/// grammar parity but hits are chunks, not sessions: the walk is an
/// extract-side operation and is reported as not applied here.
pub fn render_search_projection_note(spec: &ProjectionSpec) -> Option<String> {
    let mut parts = Vec::new();
    if spec.dialog {
        parts.push("dialog=on".to_string());
    }
    match spec.result {
        ResultBody::None => {}
        ResultBody::Head(n) => parts.push(format!("result=head:{n}")),
        ResultBody::Full => parts.push("result=full".to_string()),
    }
    if let Some(depth) = spec.lineage_depth {
        let depth = if depth == usize::MAX {
            "unbounded".to_string()
        } else {
            depth.to_string()
        };
        parts.push(format!(
            "lineage={depth} (not applied to search hits; use extract --lineage)"
        ));
    }
    if parts.is_empty() {
        None
    } else {
        Some(format!("projection: {}", parts.join(" ")))
    }
}

/// Successful semantic search outcome with rendering-ready data.
#[derive(Debug)]
pub struct SemanticSearchOutcome {
    /// Top-N results ranked by cosine similarity to the query embedding.
    pub results: Vec<FuzzyResult>,
    /// Total candidate chunks the engine considered before truncating to
    /// the requested `limit`.
    pub scanned: usize,
    /// Stable backend label for `oracle_status` JSON / stderr output.
    /// Currently always `"embedded_semantic"`, reserved for future
    /// distinctions such as `"cloud_semantic"` once a cloud provider lands.
    pub backend_label: &'static str,
    /// Embedder model identifier surfaced for operator diagnostics
    /// (e.g. `"F2LLM-v2-0.6B.Q4_K_M.gguf"`).
    pub model_id: String,
    /// Manifest-backed hybrid retrieval status, when the live path is the
    /// committed hybrid stack rather than a legacy vector scan.
    pub retrieval_status: Option<HybridRetrievalStatus>,
}

#[cfg(test)]
type BeforeSearchCoverage = Box<dyn FnOnce() + Send>;

#[cfg(test)]
static BEFORE_SEARCH_COVERAGE: LazyLock<Mutex<HashMap<PathBuf, BeforeSearchCoverage>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Run a one-shot callback after retrieval and before reading its coverage.
/// Keyed by the isolated fixture home so it also works on MCP blocking workers.
#[cfg(test)]
pub fn set_before_search_coverage_hook(aicx_home: PathBuf, hook: BeforeSearchCoverage) {
    BEFORE_SEARCH_COVERAGE
        .lock()
        .unwrap()
        .insert(aicx_home, hook);
}

/// Result of a semantic search call.
pub type SemanticOutcome = SemanticSearchOutcome;

#[derive(Debug, Clone, Copy, Default)]
struct CandidateBoundary {
    examined: usize,
    saturated: bool,
}

#[derive(Debug)]
struct SearchCandidates {
    outcome: SemanticOutcome,
    boundary: CandidateBoundary,
    coverage_generation: Option<SearchCoverageGeneration>,
    /// Kept so that the utterance lane does not embed the query again.
    query_embedding: Option<Vec<f32>>,
}

const BACKEND_HYBRID_RRF: &str = "hybrid_rrf";
const BACKEND_HYBRID_RRF_GLOBAL_SCOPED: &str = "hybrid_rrf_global_scoped";
const BACKEND_LEXICAL: &str = "lexical_tantivy";
const BACKEND_LEXICAL_GLOBAL_SCOPED: &str = "lexical_tantivy_global_scoped";
const BACKEND_SEMANTIC_DENSE_ONLY: &str = "semantic_dense_only";
const BACKEND_SEMANTIC_DENSE_ONLY_GLOBAL_SCOPED: &str = "semantic_dense_only_global_scoped";
const BACKEND_SEMANTIC_LEGACY_DENSE: &str = "semantic_legacy_dense";
const BACKEND_SEMANTIC_LEGACY_DENSE_GLOBAL_SCOPED: &str = "semantic_legacy_dense_global_scoped";
/// First token is the greppable oracle label `fallback=semantic_not_built`.
pub(crate) const SEMANTIC_NOT_BUILT_REASON: &str =
    "semantic_not_built: configured embedder has no dense data in CURRENT";
/// One sentence, once per search, when semantic search was configured but never built.
pub const SEMANTIC_INDEX_HINT: &str = "semantic index not built: run 'aicx index --semantic' once; scheduled maintain keeps it current afterwards";
/// Retired multi-shard fan-out budget (kept for regression tests only).
#[cfg(all(test, any(feature = "native-embedder", feature = "cloud-embedder")))]
const GLOBAL_SHARD_BUDGET: usize = 16;

#[cfg(all(test, any(feature = "native-embedder", feature = "cloud-embedder")))]
fn bounded_global_shards(available: &[String]) -> (&[String], bool) {
    let selected = &available[..available.len().min(GLOBAL_SHARD_BUDGET)];
    (selected, available.len() > selected.len())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HybridRetrievalStatus {
    pub generation_id: String,
    pub source_chunk_count: usize,
    pub dense_count: usize,
    pub lexical_doc_count: usize,
    pub fusion_algorithm: String,
    pub dense_kind: String,
    pub corpus_freshness: String,
    pub freshness_reason: &'static str,
}

/// What re-admits a generation after a privacy-policy change. A lexical-only
/// generation (no dense vectors) is rebuilt by plain `aicx index`; pointing it
/// at `--semantic` would ask for an embedder it never used.
fn privacy_policy_recommendation(manifest: &aicx_retrieve::Manifest) -> String {
    if manifest.dense_count == 0 {
        "review .aicxignore, then run aicx index to publish under the current privacy policy".into()
    } else {
        "review .aicxignore, then run aicx index --semantic to publish under the current privacy policy"
            .into()
    }
}

pub(crate) fn verify_generation_policy(
    home: &Path,
    manifest_path: &Path,
    manifest: &aicx_retrieve::Manifest,
) -> Result<(), SemanticError> {
    let stale = |reason: &str, recommendation: String| SemanticError::RetrievalManifestStale {
        path: manifest_path.to_path_buf(),
        reason: reason.into(),
        recommendation,
    };
    match (manifest.schema_version.as_str(), &manifest.source_policy_fingerprint) {
        ("2.0" | "3.0", Some(expected)) => {
            let current = crate::source_index::current_policy_fingerprint(home).map_err(|_| {
                stale(
                    "cannot read or validate the current .aicxignore checkout policy; stored text cannot be served",
                    "check that .aicxignore is readable and its checkout paths are valid, then rerun aicx doctor".into(),
                )
            })?;
            if current != *expected {
                return Err(stale(
                    "privacy policy changed since this generation (.aicxignore or matcher version fingerprint mismatch); stored text cannot be served",
                    privacy_policy_recommendation(manifest),
                ));
            }
            Ok(())
        }
        ("2.0", None) => Ok(()), // Historical policy-less snapshots report unknown freshness.
        _ => Err(stale(
            "cannot verify the published generation's schema or privacy policy receipt",
            "inspect the published generation and verify that the index writer and reader versions match".into(),
        )),
    }
}

/// Default budget for the live-source freshness probe.
const FRESHNESS_PROBE_TIMEOUT_MS_DEFAULT: u64 = 1500;
/// Hard ceiling for `AICX_FRESHNESS_PROBE_TIMEOUT_MS` so a typo cannot stall search.
const FRESHNESS_PROBE_TIMEOUT_MS_MAX: u64 = 30_000;
/// How long a finished observation is reused. `AICX_FRESHNESS_CACHE_TTL_MS`
/// overrides this. `0` disables reuse.
const FRESHNESS_CACHE_TTL_MS_DEFAULT: u64 = 60_000;
/// Probe threads allowed to be stuck at once. A source root on a volume the
/// process cannot open can block a thread inside the kernel with no way to
/// cancel it; past this many, a *new* key reports a timeout without spawning.
/// Callers that share a key wait on the single probe already running.
const FRESHNESS_PROBES_MAX_IN_FLIGHT: usize = 4;

type FreshnessObservation = (&'static str, &'static str);

const FRESHNESS_OBSERVATION_TIMED_OUT: FreshnessObservation = ("unknown", "source_probe_timed_out");
const FRESHNESS_OBSERVATION_UNAVAILABLE: FreshnessObservation =
    ("unknown", "source_observation_unavailable");

static FRESHNESS_PROBES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

fn freshness_probe_timeout() -> Duration {
    #[cfg(test)]
    if let Some(timeout) = freshness_timeout_override() {
        return timeout;
    }
    let millis = std::env::var("AICX_FRESHNESS_PROBE_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(FRESHNESS_PROBE_TIMEOUT_MS_DEFAULT)
        .min(FRESHNESS_PROBE_TIMEOUT_MS_MAX);
    Duration::from_millis(millis)
}

fn freshness_cache_ttl_from(raw: Option<&str>) -> Duration {
    let millis = raw
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(FRESHNESS_CACHE_TTL_MS_DEFAULT);
    Duration::from_millis(millis)
}

fn freshness_cache_ttl() -> Duration {
    #[cfg(test)]
    if let Some(ttl) = freshness_ttl_override() {
        return ttl;
    }
    let raw = std::env::var("AICX_FRESHNESS_CACHE_TTL_MS").ok();
    freshness_cache_ttl_from(raw.as_deref())
}

/// Releases a probe slot even if the probe panics.
struct FreshnessProbeSlot;

impl Drop for FreshnessProbeSlot {
    fn drop(&mut self) {
        FRESHNESS_PROBES_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    }
}

fn reserve_probe_slot() -> bool {
    let previous = FRESHNESS_PROBES_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    if previous >= FRESHNESS_PROBES_MAX_IN_FLIGHT {
        FRESHNESS_PROBES_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
        false
    } else {
        true
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct FreshnessProbeKey {
    home: PathBuf,
    generation_id: String,
    policy_fingerprint: String,
}

struct CachedFreshness {
    observation: FreshnessObservation,
    stored_at: Instant,
}

#[derive(Clone, Copy)]
enum FlightState {
    Running,
    Ready(FreshnessObservation),
    Abandoned,
}

struct FreshnessFlight {
    state: Mutex<FlightState>,
    cv: Condvar,
}

impl FreshnessFlight {
    fn running() -> Self {
        Self {
            state: Mutex::new(FlightState::Running),
            cv: Condvar::new(),
        }
    }
}

struct FreshnessRegistry {
    cache: HashMap<FreshnessProbeKey, CachedFreshness>,
    inflight: HashMap<FreshnessProbeKey, Arc<FreshnessFlight>>,
}

impl FreshnessRegistry {
    fn sweep_expired(&mut self, ttl: Duration) {
        self.cache
            .retain(|_, entry| entry.stored_at.elapsed() < ttl);
    }

    fn cached(&mut self, key: &FreshnessProbeKey, ttl: Duration) -> Option<FreshnessObservation> {
        self.sweep_expired(ttl);
        self.cache.get(key).map(|entry| entry.observation)
    }
}

static FRESHNESS_REGISTRY: LazyLock<Mutex<FreshnessRegistry>> = LazyLock::new(|| {
    Mutex::new(FreshnessRegistry {
        cache: HashMap::new(),
        inflight: HashMap::new(),
    })
});

fn lock_freshness_registry() -> MutexGuard<'static, FreshnessRegistry> {
    FRESHNESS_REGISTRY
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn lock_flight(flight: &FreshnessFlight) -> MutexGuard<'_, FlightState> {
    flight
        .state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn freshness_probe_home() -> PathBuf {
    #[cfg(test)]
    if let Some(home) = FRESHNESS_HOME_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
    {
        return home;
    }
    crate::aicx_home::resolve().unwrap_or_default()
}

fn freshness_probe_key(manifest: &aicx_retrieve::Manifest) -> FreshnessProbeKey {
    FreshnessProbeKey {
        home: freshness_probe_home(),
        generation_id: manifest.generation_id.clone(),
        policy_fingerprint: manifest
            .source_policy_fingerprint
            .clone()
            .unwrap_or_default(),
    }
}

/// Removes the in-flight marker on every exit, including panic.
struct InFlightGuard {
    key: FreshnessProbeKey,
    flight: Arc<FreshnessFlight>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        {
            let mut registry = lock_freshness_registry();
            if registry
                .inflight
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.flight))
            {
                registry.inflight.remove(&self.key);
            }
        }
        let mut state = lock_flight(&self.flight);
        if matches!(*state, FlightState::Running) {
            *state = FlightState::Abandoned;
            self.flight.cv.notify_all();
        }
    }
}

fn publish_cached_observation(
    key: &FreshnessProbeKey,
    flight: &FreshnessFlight,
    observation: FreshnessObservation,
) {
    {
        let mut registry = lock_freshness_registry();
        let ttl = freshness_cache_ttl();
        registry.sweep_expired(ttl);
        if !ttl.is_zero() {
            registry.cache.insert(
                key.clone(),
                CachedFreshness {
                    observation,
                    stored_at: Instant::now(),
                },
            );
        }
    }
    let mut state = lock_flight(flight);
    *state = FlightState::Ready(observation);
    flight.cv.notify_all();
}

fn wait_for_freshness(flight: &FreshnessFlight, timeout: Duration) -> FreshnessObservation {
    let mut state = lock_flight(flight);
    let deadline = Instant::now() + timeout;
    loop {
        match *state {
            FlightState::Ready(observation) => return observation,
            FlightState::Abandoned => return FRESHNESS_OBSERVATION_UNAVAILABLE,
            FlightState::Running => {
                let now = Instant::now();
                if now >= deadline {
                    return FRESHNESS_OBSERVATION_TIMED_OUT;
                }
                let (guard, _) = flight
                    .cv
                    .wait_timeout(state, deadline - now)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                state = guard;
            }
        }
    }
}

fn run_freshness_observation(manifest: &aicx_retrieve::Manifest) -> FreshnessObservation {
    #[cfg(test)]
    if let Some(hook) = installed_freshness_hook() {
        return hook.invoke();
    }
    crate::source_index::generation_freshness_observation(manifest)
}

enum FreshnessAdmission {
    Done(FreshnessObservation),
    Join(Arc<FreshnessFlight>),
    Start(Arc<FreshnessFlight>, FreshnessProbeSlot),
}

/// Source freshness of a published generation, without stalling search on a
/// duplicate walk.
///
/// One probe runs at a time for a given `(AICX_HOME, generation_id,
/// source_policy_fingerprint)`. Later searches wait up to
/// `AICX_FRESHNESS_PROBE_TIMEOUT_MS` (default 1500 ms, ceiling 30 s) for that
/// probe. A finished observation is reused for `AICX_FRESHNESS_CACHE_TTL_MS`
/// (default 60 s), including when an earlier waiter already moved on with
/// `source_probe_timed_out`. The timeout itself is not cached.
///
/// The walk still stats every admitted source. A stuck volume can block the
/// worker in the kernel, so distinct keys share a cap of
/// [`FRESHNESS_PROBES_MAX_IN_FLIGHT`]. A panic releases that slot and the
/// in-flight marker.
fn bounded_generation_freshness(manifest: &aicx_retrieve::Manifest) -> FreshnessObservation {
    observe_generation_freshness(manifest, true)
}

fn observe_generation_freshness(
    manifest: &aicx_retrieve::Manifest,
    use_cached: bool,
) -> FreshnessObservation {
    if manifest.source_policy_fingerprint.is_none() {
        return ("unknown", "missing_policy_fingerprint");
    }
    let key = freshness_probe_key(manifest);
    let timeout = freshness_probe_timeout();
    let ttl = freshness_cache_ttl();
    let admission = {
        let mut registry = lock_freshness_registry();
        if use_cached && let Some(observation) = registry.cached(&key, ttl) {
            FreshnessAdmission::Done(observation)
        } else if let Some(flight) = registry.inflight.get(&key).cloned() {
            FreshnessAdmission::Join(flight)
        } else if !reserve_probe_slot() {
            FreshnessAdmission::Done(FRESHNESS_OBSERVATION_TIMED_OUT)
        } else {
            let flight = Arc::new(FreshnessFlight::running());
            registry.inflight.insert(key.clone(), Arc::clone(&flight));
            FreshnessAdmission::Start(flight, FreshnessProbeSlot)
        }
    };

    match admission {
        FreshnessAdmission::Done(observation) => observation,
        FreshnessAdmission::Join(flight) => wait_for_freshness(&flight, timeout),
        FreshnessAdmission::Start(flight, slot) => {
            let wait_on = Arc::clone(&flight);
            let owned = manifest.clone();
            let guard = InFlightGuard { key, flight };
            let spawned = std::thread::Builder::new()
                .name("aicx-freshness-probe".to_string())
                .spawn(move || {
                    let slot = slot;
                    let guard = guard;
                    #[cfg(test)]
                    let hooked = installed_freshness_hook();
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        run_freshness_observation(&owned)
                    }));
                    if let Ok(observation) = outcome {
                        publish_cached_observation(&guard.key, &guard.flight, observation);
                    }
                    drop(slot);
                    drop(guard);
                    #[cfg(test)]
                    if let Some(hook) = hooked {
                        hook.mark_finished();
                    }
                });
            let Ok(_join) = spawned else {
                // The unspawned closure dropped its slot and in-flight guard.
                return FRESHNESS_OBSERVATION_UNAVAILABLE;
            };
            let observation = wait_for_freshness(&wait_on, timeout);
            drop(_join);
            observation
        }
    }
}

#[cfg(test)]
static FRESHNESS_TIMEOUT_OVERRIDE: Mutex<Option<Duration>> = Mutex::new(None);
#[cfg(test)]
static FRESHNESS_TTL_OVERRIDE: Mutex<Option<Duration>> = Mutex::new(None);
#[cfg(test)]
static FRESHNESS_HOME_OVERRIDE: Mutex<Option<PathBuf>> = Mutex::new(None);
#[cfg(test)]
static FRESHNESS_PROBE_HOOK: Mutex<Option<Arc<FreshnessProbeHook>>> = Mutex::new(None);
#[cfg(test)]
static FRESHNESS_TEST_GATE: Mutex<()> = Mutex::new(());

#[cfg(test)]
fn freshness_timeout_override() -> Option<Duration> {
    *FRESHNESS_TIMEOUT_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
fn freshness_ttl_override() -> Option<Duration> {
    *FRESHNESS_TTL_OVERRIDE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
struct FreshnessProbeHook {
    starts: AtomicUsize,
    finished: AtomicUsize,
    entered: Mutex<usize>,
    entered_cv: Condvar,
    release: Mutex<bool>,
    release_cv: Condvar,
    block: std::sync::atomic::AtomicBool,
    panic_on_run: std::sync::atomic::AtomicBool,
    result: Mutex<FreshnessObservation>,
}

#[cfg(test)]
impl FreshnessProbeHook {
    fn new(block: bool, result: FreshnessObservation) -> Self {
        Self {
            starts: AtomicUsize::new(0),
            finished: AtomicUsize::new(0),
            entered: Mutex::new(0),
            entered_cv: Condvar::new(),
            release: Mutex::new(false),
            release_cv: Condvar::new(),
            block: std::sync::atomic::AtomicBool::new(block),
            panic_on_run: std::sync::atomic::AtomicBool::new(false),
            result: Mutex::new(result),
        }
    }

    fn invoke(&self) -> FreshnessObservation {
        self.starts.fetch_add(1, Ordering::SeqCst);
        {
            let mut entered = self
                .entered
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *entered += 1;
            self.entered_cv.notify_all();
        }
        if self.block.load(Ordering::SeqCst) {
            let mut released = self
                .release
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*released {
                released = self
                    .release_cv
                    .wait(released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }
        if self.panic_on_run.swap(false, Ordering::SeqCst) {
            panic!("freshness probe hook panic");
        }
        *self
            .result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn entered_count(&self) -> usize {
        *self
            .entered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn release_probe(&self) {
        let mut released = self
            .release
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *released = true;
        self.release_cv.notify_all();
    }

    fn mark_finished(&self) {
        self.finished.fetch_add(1, Ordering::SeqCst);
    }
}

#[cfg(test)]
fn installed_freshness_hook() -> Option<Arc<FreshnessProbeHook>> {
    FRESHNESS_PROBE_HOOK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[cfg(test)]
fn clear_freshness_coordination_for_test() {
    let mut registry = lock_freshness_registry();
    registry.cache.clear();
    registry.inflight.clear();
}

#[cfg(test)]
fn freshness_cache_len_for_test() -> usize {
    lock_freshness_registry().cache.len()
}

#[cfg(test)]
struct FreshnessProbeTest {
    hook: Arc<FreshnessProbeHook>,
    _gate: MutexGuard<'static, ()>,
}

#[cfg(test)]
impl FreshnessProbeTest {
    fn install(block: bool, result: FreshnessObservation) -> Self {
        let gate = FRESHNESS_TEST_GATE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(
            FRESHNESS_PROBES_IN_FLIGHT.load(Ordering::SeqCst),
            0,
            "a freshness probe slot leaked into this test"
        );
        clear_freshness_coordination_for_test();
        *FRESHNESS_TIMEOUT_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Duration::from_secs(2));
        *FRESHNESS_TTL_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Duration::from_secs(60));
        *FRESHNESS_HOME_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(PathBuf::from("/tmp/aicx-freshness-home-a"));
        let hook = Arc::new(FreshnessProbeHook::new(block, result));
        *FRESHNESS_PROBE_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&hook));
        Self { hook, _gate: gate }
    }

    fn starts(&self) -> usize {
        self.hook.starts.load(Ordering::SeqCst)
    }

    fn entered(&self) -> usize {
        self.hook.entered_count()
    }

    fn release(&self) {
        self.hook.release_probe();
    }

    fn set_timeout(&self, timeout: Duration) {
        *FRESHNESS_TIMEOUT_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(timeout);
    }

    fn set_home(&self, home: PathBuf) {
        *FRESHNESS_HOME_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(home);
    }

    fn set_panic(&self) {
        self.hook.panic_on_run.store(true, Ordering::SeqCst);
    }

    fn wait_entered(&self, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.hook.entered_count() < count {
            assert!(Instant::now() < deadline, "freshness probe did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn wait_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let started = self.hook.starts.load(Ordering::SeqCst);
            let finished = self.hook.finished.load(Ordering::SeqCst);
            let slots = FRESHNESS_PROBES_IN_FLIGHT.load(Ordering::SeqCst);
            if started > 0 && finished >= started && slots == 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        panic!("freshness probe did not finish");
    }
}

#[cfg(test)]
impl Drop for FreshnessProbeTest {
    fn drop(&mut self) {
        self.hook.release_probe();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let started = self.hook.starts.load(Ordering::SeqCst);
            let finished = self.hook.finished.load(Ordering::SeqCst);
            let slots = FRESHNESS_PROBES_IN_FLIGHT.load(Ordering::SeqCst);
            if finished >= started && slots == 0 {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        *FRESHNESS_PROBE_HOOK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *FRESHNESS_TIMEOUT_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *FRESHNESS_TTL_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        *FRESHNESS_HOME_OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        clear_freshness_coordination_for_test();
    }
}

impl HybridRetrievalStatus {
    pub fn freshness_warning(&self) -> Option<&'static str> {
        match self.freshness_reason {
            "missing_policy_fingerprint" => {
                Some("This index predates privacy fingerprints. Its freshness cannot be verified.")
            }
            "source_fingerprint_changed" => {
                Some("Catalog or source data changed after this index was published.")
            }
            "source_observation_unavailable" => Some(
                "AICX could not read the current catalog, sources or policy to verify freshness.",
            ),
            "source_probe_timed_out" => Some(
                "Checking the source files for changes timed out (a slow or unreadable source volume). Results come from the published index; freshness is unverified.",
            ),
            _ => None,
        }
    }
}

/// Fail-fast typed error for semantic-search preconditions. Each variant
/// captures the diagnostic the operator needs to fix the problem and
/// retry.
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SemanticError {
    /// This query cannot be encoded; other queries remain retryable immediately.
    InvalidQuery {
        reason: String,
        recommendation: String,
    },
    /// The current index stores conversations, not independently searchable frames.
    UnsupportedFrameKind {
        requested_frame_kind: String,
        indexed_granularity: String,
        reason: String,
        recommendation: String,
    },
    /// Binary was compiled without any embedder feature flag.
    EmbedderFeatureMissing {
        reason: String,
        recommendation: String,
    },
    /// Embedder feature is compiled in but [`crate::embedder::EmbeddingEngine::new`]
    /// returned an error (model not hydrated, cloud endpoint unreachable, ...).
    EmbedderUnavailable {
        reason: String,
        recommendation: String,
    },
    /// `index_path(project)` does not exist on disk yet — operator never ran
    /// `aicx index`.
    IndexNotBuilt {
        path: std::path::PathBuf,
        reason: String,
        recommendation: String,
    },
    /// Index exists but is currently locked by an active writer.
    IndexBusy {
        path: std::path::PathBuf,
        reason: String,
        recommendation: String,
    },
    /// Index artifacts could not be opened due to filesystem permissions or a
    /// read-only/sandboxed execution environment (`EPERM`/`EACCES`/`EROFS`).
    /// Distinct from [`Self::IndexCorrupt`]: do not suggest rebuilding a healthy
    /// index when access is blocked.
    IndexAccessDenied {
        path: std::path::PathBuf,
        reason: String,
        recommendation: String,
    },
    /// Index file exists but cannot be read or parsed.
    IndexCorrupt {
        path: std::path::PathBuf,
        reason: String,
        recommendation: String,
    },
    /// The committed vector artifact exists, but the hybrid manifest that
    /// binds lexical+dense generations is missing.
    RetrievalManifestMissing {
        path: std::path::PathBuf,
        reason: String,
        recommendation: String,
    },
    /// The hybrid manifest exists but no longer matches the dense/lexical
    /// artifacts, embedder fingerprint, or committed source hash.
    RetrievalManifestStale {
        path: std::path::PathBuf,
        reason: String,
        recommendation: String,
    },
    /// Index file dimension does not match the current embedder dimension.
    /// The corpus was indexed with a different model — semantic similarity
    /// across the boundary is meaningless. Force a rebuild.
    DimensionMismatch {
        path: std::path::PathBuf,
        index_dim: usize,
        embedder_dim: usize,
        reason: String,
        recommendation: String,
    },
    /// Index file exists but contains zero entries (empty NDJSON body).
    EmptyIndex {
        path: std::path::PathBuf,
        reason: String,
        recommendation: String,
    },
    /// Index returned 0 hits for this query — distinct from EmptyIndex.
    /// Indicates the corpus has chunks but none scored above threshold.
    /// (Currently we surface ALL hits regardless of score, so this only
    /// fires when the corpus is empty post-filter.)
    NoResults {
        path: std::path::PathBuf,
        scanned: usize,
        reason: String,
        recommendation: String,
    },
}

impl SemanticError {
    /// One-line reason for terse logs / oracle_status.
    pub fn reason(&self) -> &str {
        match self {
            Self::InvalidQuery { reason, .. }
            | Self::UnsupportedFrameKind { reason, .. }
            | Self::EmbedderFeatureMissing { reason, .. }
            | Self::EmbedderUnavailable { reason, .. }
            | Self::IndexNotBuilt { reason, .. }
            | Self::IndexBusy { reason, .. }
            | Self::IndexAccessDenied { reason, .. }
            | Self::IndexCorrupt { reason, .. }
            | Self::RetrievalManifestMissing { reason, .. }
            | Self::RetrievalManifestStale { reason, .. }
            | Self::DimensionMismatch { reason, .. }
            | Self::EmptyIndex { reason, .. }
            | Self::NoResults { reason, .. } => reason,
        }
    }

    /// Actionable recommendation the operator can paste into their shell.
    pub fn recommendation(&self) -> &str {
        match self {
            Self::InvalidQuery { recommendation, .. }
            | Self::UnsupportedFrameKind { recommendation, .. }
            | Self::EmbedderFeatureMissing { recommendation, .. }
            | Self::EmbedderUnavailable { recommendation, .. }
            | Self::IndexNotBuilt { recommendation, .. }
            | Self::IndexBusy { recommendation, .. }
            | Self::IndexAccessDenied { recommendation, .. }
            | Self::IndexCorrupt { recommendation, .. }
            | Self::RetrievalManifestMissing { recommendation, .. }
            | Self::RetrievalManifestStale { recommendation, .. }
            | Self::DimensionMismatch { recommendation, .. }
            | Self::EmptyIndex { recommendation, .. }
            | Self::NoResults { recommendation, .. } => recommendation,
        }
    }

    /// Stable kind label for `oracle_status: backend=fail_fast kind=...`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::InvalidQuery { .. } => "invalid_query",
            Self::UnsupportedFrameKind { .. } => "unsupported_frame_kind",
            Self::EmbedderFeatureMissing { .. } => "embedder_feature_missing",
            Self::EmbedderUnavailable { .. } => "embedder_unavailable",
            Self::IndexNotBuilt { .. } => "index_not_built",
            Self::IndexBusy { .. } => "index_busy",
            Self::IndexAccessDenied { .. } => "index_access_denied",
            Self::IndexCorrupt { .. } => "index_corrupt",
            Self::RetrievalManifestMissing { .. } => "retrieval_manifest_missing",
            Self::RetrievalManifestStale { .. } => "retrieval_manifest_stale",
            Self::DimensionMismatch { .. } => "dimension_mismatch",
            Self::EmptyIndex { .. } => "empty_index",
            Self::NoResults { .. } => "no_results",
        }
    }

    /// Whether CLI/MCP may degrade to filesystem-fuzzy for this error.
    ///
    /// Filesystem fallback applies only to [`Self::IndexNotBuilt`].
    /// Preserve typed errors for invalid indexes and embedder failures.
    pub fn allows_filesystem_fallback(&self) -> bool {
        matches!(self, Self::IndexNotBuilt { .. })
    }
}

/// Preserve typed input rejections through backend context wrappers.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(crate) fn query_embedding_failure(error: anyhow::Error) -> SemanticError {
    if error
        .downcast_ref::<aicx_embeddings::EmbeddingInputError>()
        .is_some()
    {
        SemanticError::InvalidQuery {
            reason: format!("semantic embedder rejected query: {error:#}"),
            recommendation: "shorten or rephrase the query; remove any NUL bytes and retry".into(),
        }
    } else {
        SemanticError::EmbedderUnavailable {
            reason: format!("semantic embedder could not encode query: {error:#}"),
            recommendation: "check `aicx config show` for resolved backend; if unhealthy run `aicx doctor` then retry".into(),
        }
    }
}

impl std::fmt::Display for SemanticError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "semantic search unavailable: {}\n  recommendation: {}",
            self.reason(),
            self.recommendation()
        )
    }
}

impl std::error::Error for SemanticError {}

/// Refuse a frame filter before querying conversation-level documents. Shared
/// with MCP so a cached backend failure cannot obscure the unsupported request.
pub(crate) fn validate_search_frame_kind(
    frame_kind: Option<FrameKind>,
) -> std::result::Result<(), SemanticError> {
    if let Some(kind) = frame_kind {
        return Err(SemanticError::UnsupportedFrameKind {
            requested_frame_kind: kind.as_str().to_string(),
            indexed_granularity: "conversation".to_string(),
            reason: format!(
                "frame_kind={} cannot be honored: the search index contains conversation-level documents, not individual frames",
                kind.as_str(),
            ),
            recommendation: "omit frame_kind to search conversations; use `aicx extract <agent> --session <id> --conversation` to inspect a selected session's frames".to_string(),
        });
    }
    Ok(())
}

/// A query whose text holds no searchable terms is a request problem with an
/// actionable fix, never index corruption. Owns the
/// `RetrieveError::InvalidQuery` → `SemanticError::InvalidQuery` mapping for
/// every lexical/hybrid query path.
fn invalid_lexical_query(err: &anyhow::Error) -> Option<SemanticError> {
    match err.downcast_ref::<aicx_retrieve::RetrieveError>()? {
        aicx_retrieve::RetrieveError::InvalidQuery { detail } => {
            Some(SemanticError::InvalidQuery {
                reason: format!("lexical query rejected: {detail}"),
                recommendation: "search with words or identifiers; wrap literal punctuation in \
                             double quotes (\"like:this\") or drop the stray symbols, then retry"
                    .into(),
            })
        }
        _ => None,
    }
}

fn is_io_access_denied(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
    )
}

fn index_access_denied_error(path: &Path, detail: impl std::fmt::Display) -> SemanticError {
    SemanticError::IndexAccessDenied {
        path: path.to_path_buf(),
        reason: format!("published index is blocked by permissions or sandbox: {detail}"),
        recommendation: "do not rebuild the index — check sandbox or filesystem permissions on the published index path and retry in an unrestricted terminal".into(),
    }
}

fn index_query_error(path: &std::path::Path, err: anyhow::Error) -> SemanticError {
    if let Some(invalid) = invalid_lexical_query(&err) {
        return invalid;
    }
    if aicx_retrieve::is_access_denied_error(&err) {
        return index_access_denied_error(path, format_args!("{err:#}"));
    }
    let reason = format!("index query failed: {err}");
    if reason.contains("timed out acquiring shared lock") {
        return SemanticError::IndexBusy {
            path: path.to_path_buf(),
            reason,
            recommendation: format!(
                "index is being written; wait for the active `aicx index` process to finish, \
                 then retry. Check the writer with `ps -p $(awk -F= '/^pid=/ {{print $2}}' {}) -o pid,etime,command`",
                crate::locks::lance_lock_path()
                    .unwrap_or_else(|_| std::path::PathBuf::from("~/.aicx/locks/lance.lock"))
                    .display()
            ),
        };
    }

    SemanticError::IndexCorrupt {
        path: path.to_path_buf(),
        reason,
        recommendation: format!(
            "delete and rebuild: `rm -f {} && aicx index`",
            path.display()
        ),
    }
}

/// Run a semantic search against the persistent vector index. Fails fast
/// with a typed [`SemanticError`] when any precondition is missing — no
/// silent fuzzy fallback. Each error variant carries an actionable
/// `recommendation` the operator can paste into their shell.
///
/// This function never panics and never spawns external processes.
pub fn try_semantic_search(
    store_root: &Path,
    query: &str,
    limit: usize,
    project_filters: &[Option<&str>],
    frame_kind_filter: Option<FrameKind>,
    kind_filter: Option<&str>,
) -> std::result::Result<SemanticOutcome, SemanticError> {
    try_semantic_search_with_boundary(
        store_root,
        query,
        limit,
        project_filters,
        frame_kind_filter,
        kind_filter,
        None,
    )
    .map(|candidates| candidates.outcome)
}

fn try_semantic_search_with_boundary(
    store_root: &Path,
    query: &str,
    limit: usize,
    project_filters: &[Option<&str>],
    frame_kind_filter: Option<FrameKind>,
    kind_filter: Option<&str>,
    candidate_filters: Option<&SemanticSearchFilters>,
) -> Result<SearchCandidates, SemanticError> {
    validate_search_frame_kind(frame_kind_filter)?;
    // Query the published global generation once. Filtering its metadata
    // avoids opening a separate index for each project.
    let global_query =
        project_filters.is_empty() || (project_filters.len() == 1 && project_filters[0].is_none());
    let scopes: Vec<Option<&str>> = if global_query {
        vec![None]
    } else {
        project_filters.to_vec()
    };
    let per_scope_limit = limit.max(1);
    let deep = candidate_filters.map(|f| f.deep).unwrap_or(false);
    let legacy_dense = candidate_filters.map(|f| f.legacy_dense).unwrap_or(false);
    let mut merged_results = Vec::new();
    let mut scanned = 0usize;
    let mut model_id = None;
    let mut hybrid_statuses = Vec::new();
    let mut any_dense_only = false;
    let mut any_legacy_dense = false;
    let mut any_lexical = false;
    let mut any_global_project_scope = false;
    let mut boundary = CandidateBoundary::default();
    let mut coverage_generation = None;
    let mut query_embedding = None;
    for (index, scope) in scopes.into_iter().enumerate() {
        let SearchCandidates {
            mut outcome,
            boundary: scope_boundary,
            coverage_generation: scope_generation,
            query_embedding: scope_embedding,
        } = crate::vector_index::generations::decode_lexical(|| {
            let search = if deep || legacy_dense {
                try_semantic_search_native
            } else {
                try_lexical_search_native
            };
            search(
                store_root,
                query,
                per_scope_limit,
                scope,
                frame_kind_filter,
                kind_filter,
                candidate_filters,
            )
        })
        .map_err(|_| SemanticError::IndexCorrupt {
            path: store_root.to_owned(),
            reason: "could not decode lexical index".into(),
            recommendation: "rebuild with `aicx index --full-rescan`".into(),
        })??;
        boundary.examined = boundary.examined.saturating_add(scope_boundary.examined);
        boundary.saturated |= scope_boundary.saturated;
        if outcome
            .backend_label
            .starts_with(BACKEND_SEMANTIC_DENSE_ONLY)
            || outcome
                .backend_label
                .starts_with(BACKEND_SEMANTIC_LEGACY_DENSE)
        {
            any_dense_only = true;
        }
        if outcome
            .backend_label
            .starts_with(BACKEND_SEMANTIC_LEGACY_DENSE)
        {
            any_legacy_dense = true;
        }
        if outcome.backend_label.starts_with(BACKEND_LEXICAL) {
            any_lexical = true;
        }
        if outcome.backend_label.ends_with("_global_scoped") {
            any_global_project_scope = true;
        }
        scanned += outcome.scanned;
        model_id.get_or_insert(outcome.model_id.clone());
        if let Some(status) = outcome.retrieval_status.clone() {
            hybrid_statuses.push(status);
        }
        query_embedding = query_embedding.or(scope_embedding);
        if index == 0 {
            coverage_generation = scope_generation;
        } else if coverage_generation != scope_generation {
            coverage_generation = None;
        }
        merged_results.append(&mut outcome.results);
    }
    apply_recency_prior(&mut merged_results);
    merged_results.sort_by(|a, b| {
        cmp_public_project_tier(query, a, b)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| b.date.cmp(&a.date))
    });
    let mut merged_results = dedupe_semantic_results(merged_results);
    merged_results.truncate(limit);
    // Read-side guard. Generations published before the index redacted at
    // write time still hold credentials in stored text and preview metadata;
    // every lexical, dense and hybrid result leaves through this point, so
    // nothing reaches a terminal, an MCP client or a reranker unredacted.
    for result in &mut merged_results {
        for line in &mut result.matched_lines {
            *line = crate::redact::redact_secrets(line);
        }
    }
    Ok(SearchCandidates {
        outcome: SemanticOutcome {
            results: merged_results,
            scanned,
            backend_label: if any_legacy_dense && any_global_project_scope {
                BACKEND_SEMANTIC_LEGACY_DENSE_GLOBAL_SCOPED
            } else if any_legacy_dense {
                BACKEND_SEMANTIC_LEGACY_DENSE
            } else if any_dense_only && any_global_project_scope {
                BACKEND_SEMANTIC_DENSE_ONLY_GLOBAL_SCOPED
            } else if any_dense_only {
                BACKEND_SEMANTIC_DENSE_ONLY
            } else if any_lexical && any_global_project_scope {
                BACKEND_LEXICAL_GLOBAL_SCOPED
            } else if any_lexical {
                BACKEND_LEXICAL
            } else if any_global_project_scope {
                BACKEND_HYBRID_RRF_GLOBAL_SCOPED
            } else {
                BACKEND_HYBRID_RRF
            },
            model_id: model_id.unwrap_or_else(|| "unknown".to_string()),
            retrieval_status: merge_hybrid_statuses(&hybrid_statuses),
        },
        boundary,
        coverage_generation,
        query_embedding,
    })
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
#[derive(Debug)]
struct SemanticBucketScope<'a> {
    index_project: Option<&'a str>,
    retrieval_project_filter: Option<&'a str>,
    index_path: std::path::PathBuf,
    used_global_project_scope: bool,
}

#[derive(Clone, Copy)]
struct SemanticRetrievalFilters<'a> {
    kind: Option<&'a str>,
    frame_kind: Option<FrameKind>,
    project: Option<&'a str>,
    agent: Option<&'a str>,
    date: Option<&'a str>,
    candidate_filters: Option<&'a SemanticSearchFilters>,
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn index_not_built_error(path: std::path::PathBuf, project_filter: Option<&str>) -> SemanticError {
    let recommendation = match project_filter {
        Some(p) => format!(
            "run `aicx index --semantic` to publish the global semantic generation used by `search -p {p} --deep`"
        ),
        None => "run `aicx index --semantic` to publish a semantic generation".to_string(),
    };
    let legacy_hint = legacy_index_hint(project_filter, &path)
        .map(|hint| format!(" {hint}"))
        .unwrap_or_default();
    SemanticError::IndexNotBuilt {
        path: path.clone(),
        reason: format!(
            "vector index not yet materialized at {}{}",
            path.display(),
            legacy_hint
        ),
        recommendation,
    }
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn legacy_index_hint(project_filter: Option<&str>, canonical_path: &Path) -> Option<String> {
    let legacy_path = crate::os_user_home()?
        .join("index")
        .join(crate::vector_index::index_bucket_name(project_filter))
        .join("embeddings.ndjson");
    if legacy_path.exists() && legacy_path != canonical_path {
        Some(format!(
            "Found legacy index at {}; current AICX uses {}.",
            legacy_path.display(),
            canonical_path.display()
        ))
    } else {
        None
    }
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn select_semantic_bucket_scope<'a>(
    project_filter: Option<&'a str>,
    project_index_path: std::path::PathBuf,
    all_index_path: std::path::PathBuf,
) -> std::result::Result<SemanticBucketScope<'a>, SemanticError> {
    // Prefer the global `_all` generation for every query. Project is a
    // metadata filter on that corpus, not a separate index requirement.
    // Optional per-project shards remain usable as a local cache when the
    // global bucket is missing (migration / partial rollouts).
    if all_index_path.exists() {
        return Ok(SemanticBucketScope {
            index_project: None,
            retrieval_project_filter: project_filter,
            index_path: all_index_path,
            used_global_project_scope: project_filter.is_some(),
        });
    }

    if project_index_path.exists() {
        return Ok(SemanticBucketScope {
            index_project: project_filter,
            retrieval_project_filter: project_filter,
            index_path: project_index_path,
            used_global_project_scope: false,
        });
    }

    Err(index_not_built_error(
        if project_filter.is_some() {
            project_index_path
        } else {
            all_index_path
        },
        project_filter,
    ))
}

/// Controlled conflict for a CURRENT generation whose lexical schema drifted
/// from this binary. The classic cause is a file-sync tool (e.g. MEGA)
/// replicating the machine-local `indexed/` directory between hosts running
/// different aicx builds — name it instead of reporting mystery corruption.
fn lexical_schema_conflict_error(
    manifest_path: &Path,
    err: &aicx_retrieve::RetrieveError,
) -> SemanticError {
    let recommendation = match err {
        aicx_retrieve::RetrieveError::LexicalSchemaTooNew { .. } => {
            "this index was published by a newer aicx — upgrade this binary; \
             do not rebuild, or you will downgrade the shared generation"
                .to_string()
        }
        _ => "run `aicx index` to republish a supported generation, and exclude \
              the machine-local index dir from any file sync (MEGA: add `-dN:indexed` \
              to the sync root's .megaignore) so another host cannot overwrite it"
            .to_string(),
    };
    SemanticError::RetrievalManifestStale {
        path: manifest_path.to_path_buf(),
        reason: format!("published CURRENT generation conflicts with this binary: {err}"),
        recommendation,
    }
}

fn manifest_repair_advice(error: &anyhow::Error) -> String {
    if error
        .downcast_ref::<serde_json::Error>()
        .is_some_and(serde_json::Error::is_eof)
    {
        "repair the truncated manifest with `aicx index --full-rescan`".into()
    } else {
        "check the writer version or restore the hybrid index from backup. An unrecognized manifest cannot be repaired automatically".into()
    }
}

fn open_published_lexical(
    directory: &Path,
    manifest: &aicx_retrieve::Manifest,
) -> Result<aicx_retrieve::TantivyAdapter, SemanticError> {
    use aicx_retrieve::LexicalIndex;
    let meta = directory
        .join(aicx_retrieve::TANTIVY_INDEX_DIR)
        .join("meta.json");
    let invalid = |reason: String| SemanticError::IndexCorrupt {
        path: meta.clone(),
        reason,
        recommendation: "rebuild with `aicx index --full-rescan`".into(),
    };
    // The adapter also serves writers and would initialize an absent directory.
    // A reader must only open an already committed generation.
    match std::fs::metadata(&meta) {
        Ok(stat) if stat.is_file() => {}
        Ok(_) => {
            return Err(invalid(
                "published Tantivy meta.json is not a regular file".into(),
            ));
        }
        Err(err) if is_io_access_denied(&err) => {
            return Err(index_access_denied_error(&meta, err));
        }
        Err(err) => {
            return Err(invalid(format!(
                "published Tantivy meta.json is missing or unreadable: {err}"
            )));
        }
    }
    let lexical =
        aicx_retrieve::TantivyAdapter::open_existing(directory.to_owned()).map_err(|err| {
            if aicx_retrieve::is_access_denied_error(&err) {
                index_access_denied_error(&meta, format_args!("{err:#}"))
            } else {
                invalid(format!("published Tantivy index failed to open: {err:#}"))
            }
        })?;
    if lexical.commit_id().0 != manifest.lexical_commit_id
        || lexical.doc_count() != manifest.lexical_doc_count
    {
        return Err(invalid(format!(
            "published Tantivy index does not match its manifest (commit={} vs {}, docs={} vs {})",
            lexical.commit_id().0,
            manifest.lexical_commit_id,
            lexical.doc_count(),
            manifest.lexical_doc_count
        )));
    }
    Ok(lexical)
}

/// Doctor and lexical search use the same read-only admission checks.
pub(crate) fn open_current_lexical_generation(
    home: &Path,
) -> Result<
    (
        PathBuf,
        aicx_retrieve::Manifest,
        aicx_retrieve::TantivyAdapter,
    ),
    SemanticError,
> {
    // Always the global `_all` hybrid root — project is a filter, not a bucket.
    let hybrid_root = crate::vector_index::hybrid_root_dir_at(home, None).map_err(|err| {
        SemanticError::IndexNotBuilt {
            path: std::path::PathBuf::new(),
            reason: format!("could not resolve hybrid root: {err}"),
            recommendation: "ensure $AICX_HOME (or $HOME) is writable, then run `aicx index`"
                .to_string(),
        }
    })?;
    let current = hybrid_root.join("CURRENT");
    let corrupt = |detail: String| SemanticError::IndexCorrupt {
        path: hybrid_root.clone(),
        reason: detail,
        recommendation: "rebuild with `aicx index --full-rescan`".into(),
    };
    let map_fs_err = |path: &Path, err: std::io::Error| {
        if is_io_access_denied(&err) {
            index_access_denied_error(path, err)
        } else {
            corrupt(format!(
                "published lexical generation or its manifest is unreadable: {err}"
            ))
        }
    };
    let published = match std::fs::symlink_metadata(&current) {
        Ok(_) => true,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => false,
        Err(err) => return Err(map_fs_err(&current, err)),
    };
    let pinned = crate::vector_index::pin_current(&hybrid_root).map_err(|error| {
        if aicx_retrieve::is_access_denied_error(&error) {
            index_access_denied_error(&current, format_args!("{error:#}"))
        } else if crate::vector_index::build_base(&hybrid_root, true).is_err() {
            SemanticError::IndexCorrupt {
                path: hybrid_root.clone(),
                reason: format!("{error:#}"),
                recommendation: "automatic repair is unsafe. Move the hybrid index directory aside, keep it for recovery and run `aicx index`".into(),
            }
        } else {
            corrupt(format!("{error:#}"))
        }
    })?;
    let gen_dir = pinned.to_path_buf();
    if published && gen_dir == hybrid_root {
        return Err(corrupt(
            "published CURRENT pointer could not be resolved to a generation directory".into(),
        ));
    }
    let manifest_path = gen_dir.join("manifest.json");
    if !manifest_path
        .try_exists()
        .map_err(|err| map_fs_err(&manifest_path, err))?
    {
        let tantivy_dir = gen_dir.join(aicx_retrieve::TANTIVY_INDEX_DIR);
        if published
            || tantivy_dir
                .try_exists()
                .map_err(|err| map_fs_err(&tantivy_dir, err))?
        {
            return Err(corrupt(format!(
                "published lexical generation is missing its manifest at {}",
                manifest_path.display()
            )));
        }
        return Err(SemanticError::IndexNotBuilt {
            path: manifest_path.clone(),
            reason: format!(
                "no published hybrid generation at {} (CURRENT + generations/)",
                hybrid_root.display()
            ),
            recommendation: "run `aicx index` to publish a hybrid generation with tantivy_lex"
                .to_string(),
        });
    }

    let manifest = aicx_retrieve::Manifest::read_from_path(&manifest_path).map_err(|err| {
        if aicx_retrieve::is_access_denied_error(&err) {
            return index_access_denied_error(&manifest_path, format_args!("{err:#}"));
        }
        SemanticError::RetrievalManifestStale {
            path: manifest_path.clone(),
            reason: format!("could not read retrieval manifest: {err}"),
            recommendation: manifest_repair_advice(&err),
        }
    })?;

    // The published lexical schema and admission policy govern stored text.
    // Dense integrity receipts only govern use of the optional vector payload.
    verify_generation_policy(home, &manifest_path, &manifest)?;
    manifest
        .ensure_lexical_schema_supported(aicx_retrieve::TANTIVY_SCHEMA_VERSION)
        .map_err(|err| lexical_schema_conflict_error(&manifest_path, &err))?;

    // Preserve the refusal for a legacy dense root without a committed CURRENT pointer.
    if gen_dir == hybrid_root && manifest.dense_kind == aicx_retrieve::BRUTE_FORCE_KIND {
        return Err(SemanticError::RetrievalManifestStale {
            path: manifest_path.clone(),
            reason: "published hybrid manifest names the retired NDJSON dense adapter \
                     and no CURRENT generation pointer is available"
                .to_string(),
            recommendation:
                "run `aicx index` to publish an mmap generation, or pass `--legacy-dense` only for recovery"
                    .to_string(),
        });
    }

    let lexical = open_published_lexical(&gen_dir, &manifest)?;
    Ok((gen_dir, manifest, lexical))
}

/// Lexical-first retrieval against the published `_all` hybrid CURRENT
/// generation (Tantivy only). No embedder bootstrap, no dense mmap, no
/// primary-NDJSON rehash. Project/kind/frame/agent filters are metadata
/// pushdown. Dense re-rank lives behind `--deep` / `SemanticSearchFilters::deep`.
fn try_lexical_search_native(
    store_root: &Path,
    query: &str,
    limit: usize,
    project_filter: Option<&str>,
    frame_kind_filter: Option<FrameKind>,
    kind_filter: Option<&str>,
    candidate_filters: Option<&SemanticSearchFilters>,
) -> Result<SearchCandidates, SemanticError> {
    if query.trim().is_empty() {
        return Err(SemanticError::NoResults {
            path: std::path::PathBuf::new(),
            scanned: 0,
            reason: "query is empty or whitespace-only".to_string(),
            recommendation:
                "pass a non-empty query, e.g. `aicx search 'how does the noise filter work'`"
                    .to_string(),
        });
    }

    let (gen_dir, manifest, lexical) = open_current_lexical_generation(store_root)?;

    let mut coverage_generation = SearchCoverageGeneration::new(&gen_dir, &manifest);
    load_search_activity(store_root, &mut coverage_generation, candidate_filters)?;
    let retrieval_filters = SemanticRetrievalFilters {
        kind: kind_filter,
        frame_kind: frame_kind_filter,
        project: project_filter,
        agent: candidate_filters.and_then(|filters| filters.agent.as_deref()),
        // Even a single day is an overlap query. A scalar equality term
        // rejects other date encodings and sessions spanning that day.
        date: None,
        candidate_filters,
    };
    let filters = hybrid_filters(retrieval_filters);
    // Recency is a re-ranker, so it needs a wider lexical candidate set than
    // the final result count. This used to be expensive because every
    // candidate triggered a store-file preview read; conversation previews
    // now come from indexed metadata and the top set performs no source I/O.
    // A 500-hit global floor keeps the intended fresh *and* relevant July
    // result in view. Exact project pushdown needs only 100 candidates and
    // avoids cold page-fault cost on the scoped sub-second path.
    let window = lexical_rerank_window(limit, project_filter.is_some());

    // Push project (and other equality filters) into Tantivy so BM25 ranks
    // *inside* the project, not post-filters a global top-N (which silently
    // emptied project-scoped queries when the project sat outside that window).
    let mut query_filters = filters.clone();
    // Client-side project_filter_matches still handles bare/wildcard forms;
    // for exact owner/repo prefer the indexed project_filter field.
    if project_filter.is_some_and(|p| p.contains('/') && !p.starts_with('/') && !p.ends_with('/')) {
        // already in hybrid_filters
    } else {
        // Bare / wildcard: do not pin project_filter; client retain below.
        query_filters.values.remove("project");
    }

    let raw = aicx_retrieve::LexicalIndex::query(
        &lexical,
        &aicx_retrieve::LexicalQuery {
            text: query.to_string(),
            limit: window,
            filters: query_filters,
        },
    )
    .map_err(|err| {
        if let Some(invalid) = invalid_lexical_query(&err) {
            return invalid;
        }
        if aicx_retrieve::is_access_denied_error(&err) {
            return index_access_denied_error(&gen_dir, format_args!("{err:#}"));
        }
        SemanticError::IndexCorrupt {
            path: gen_dir.clone(),
            reason: format!("lexical query failed: {err:#}"),
            recommendation: "rebuild with `aicx index --full-rescan`".to_string(),
        }
    })?;

    let examined = raw.len();
    let mut hits: Vec<aicx_retrieve::Hit> = raw
        .into_iter()
        .filter(|hit| {
            metadata_matches_filters(&hit.metadata, &filters)
                && candidate_filters.is_none_or(|f| {
                    published_candidate_matches(&hit.metadata, f, coverage_generation.as_ref())
                })
        })
        .collect();

    // Project filter may be a bare name / wildcard form resolved by the CLI
    // into a concrete slug; also accept case-insensitive equality on the
    // stored project metadata string.
    if let Some(project) = project_filter {
        hits.retain(|hit| {
            hit.metadata
                .get("project")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|stored| search_project_matches(stored, project))
        });
    }

    let used_global = project_filter.is_some();
    let backend_label = if used_global {
        BACKEND_LEXICAL_GLOBAL_SCOPED
    } else {
        BACKEND_LEXICAL
    };
    // Keep the Tantivy id beside the public path so the first cheap rank pass
    // can ask the index for exact body snippets only for its leading set.
    let mut chunk_ids_by_path = HashMap::with_capacity(hits.len());
    // Build results without per-hit source-file I/O. Timestamp (when present)
    // drives the recency prior; fall back to date.
    let mut results: Vec<FuzzyResult> = hits
        .into_iter()
        .map(|h| {
            let path = hit_path(&h);
            let path_string = path.to_string_lossy().to_string();
            chunk_ids_by_path.insert(path_string.clone(), h.chunk_id.clone());
            let score_pct = lexical_score_pct(h.score);
            let lexical_echo_only = hit_lexical_echo_only(&h);
            let date = hit_metadata_string(&h, "date");
            let timestamp = hit_metadata_optional_string(&h, "timestamp")
                .or_else(|| hit_metadata_optional_string(&h, "session_date"))
                .or_else(|| {
                    if date.is_empty() || date == "-" {
                        None
                    } else {
                        Some(date.clone())
                    }
                });
            FuzzyResult {
                file: path_string.clone(),
                path: path_string,
                project: hit_metadata_string(&h, "project"),
                kind: hit_metadata_string(&h, "kind"),
                frame_kind: hit_metadata_optional_string(&h, "frame_kind"),
                agent: hit_metadata_string(&h, "agent"),
                date,
                timestamp,
                score: score_pct,
                label: format!("{backend_label}:{}", h.chunk_id),
                density: if lexical_echo_only {
                    -h.score.abs()
                } else {
                    h.score
                },
                matched_lines: hit_metadata_lines(&h, "preview_lines"),
                session_id: hit_metadata_optional_string(&h, "logical_session_id")
                    .or_else(|| hit_metadata_optional_string(&h, "session_id")),
                cwd: hit_metadata_optional_string(&h, "cwd"),
                retrieved_project_tier: hit_retrieved_project_tier(&h),
                lexical_echo_only,
            }
        })
        .collect();

    // Select enrichment candidates from Tantivy's raw retrieval score. Compact
    // first-lines are often an old compaction summary and can bury the actual
    // matched body before we have inspected it. Recency and quality apply
    // after the exact body context has been attached.
    results.sort_by(|a, b| {
        b.density
            .total_cmp(&a.density)
            .then_with(|| b.date.cmp(&a.date))
    });
    let snippet_ids = results
        .iter()
        .take(LEXICAL_SNIPPET_RERANK_LIMIT)
        .filter_map(|result| chunk_ids_by_path.get(&result.path).cloned())
        .collect::<Vec<_>>();
    let snippets = lexical.query_snippets(query, &snippet_ids).map_err(|err| {
        if aicx_retrieve::is_access_denied_error(&err) {
            index_access_denied_error(&gen_dir, format_args!("{err:#}"))
        } else {
            SemanticError::IndexCorrupt {
                path: gen_dir.clone(),
                reason: format!("lexical snippet enrichment failed: {err:#}"),
                recommendation: "rebuild with `aicx index --full-rescan`".to_string(),
            }
        }
    })?;
    for result in results.iter_mut().take(LEXICAL_SNIPPET_RERANK_LIMIT) {
        let Some(chunk_id) = chunk_ids_by_path.get(&result.path) else {
            continue;
        };
        if let Some(lines) = snippets.get(chunk_id) {
            result.matched_lines.clone_from(lines);
        }
    }
    // Re-run from the raw BM25 density so the preview-based first pass does
    // not double-add priors. This final pass ranks the actual matched context.
    rank_lexical_candidates(query, &mut results);
    let mut results = dedupe_semantic_results(results);
    results.truncate(limit);
    let retrieval_status = HybridRetrievalStatus::from(&manifest);
    let source_probe_timed_out = retrieval_status.freshness_reason == "source_probe_timed_out";
    // Prefer indexed preview metadata. Only open source files when preview is
    // empty, the path exists, and the source freshness probe did not time out —
    // otherwise a wedged volume (e.g. TCC-blocked `/Volumes/*`) would stall
    // search right after the bounded probe timed out.
    if !source_probe_timed_out {
        for result in &mut results {
            if !result.matched_lines.is_empty() {
                continue;
            }
            if result.frame_kind.as_deref() == Some("conversation") {
                continue;
            }
            let path = std::path::Path::new(&result.path);
            if path.exists() {
                result.matched_lines = semantic_preview_lines(path);
                sanitize_lexical_preview_lines(result);
            }
        }
    }

    let retrieval_status = Some(retrieval_status);
    let boundary = CandidateBoundary {
        examined,
        saturated: examined >= window && results.len() < limit,
    };

    Ok(SearchCandidates {
        outcome: SemanticOutcome {
            results,
            scanned: examined,
            backend_label,
            model_id: manifest.embedder_model.clone(),
            retrieval_status,
        },
        boundary,
        coverage_generation,
        query_embedding: None,
    })
}

fn metadata_matches_filters(
    metadata: &serde_json::Value,
    filters: &aicx_retrieve::FilterSet,
) -> bool {
    filters.values.iter().all(|(key, expected)| {
        if key == "project" {
            // Project uses richer matching in the caller.
            return true;
        }
        metadata.get(key) == Some(expected)
    })
}

/// Map raw BM25 onto a monotonic display score without a saturation ceiling.
fn lexical_score_pct(score: f32) -> u8 {
    let score = score.max(0.0);
    if score == 0.0 {
        return 0;
    }
    // A rational curve retains relative BM25 discrimination at high values;
    // the old linear clamp collapsed the strongest live top-10 to score=100.
    ((score / (score + 12.0) * 95.0).round() as i32).clamp(1, 94) as u8
}

const LEXICAL_SNIPPET_RERANK_LIMIT: usize = 24;

fn lexical_query_terms(query: &str) -> Vec<String> {
    normalize_query(query)
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| word.len() >= 3)
        .map(ToOwned::to_owned)
        .collect()
}

/// Same prefix window as snippet extraction. A five-character stem keeps
/// Polish inflection (`żaglówki`) as body evidence. Project identity
/// stays exact-token and does not use this predicate.
fn folded_text_mentions_term(folded: &str, term: &str) -> bool {
    if folded.contains(term) {
        return true;
    }
    if term.chars().count() < 5 {
        return false;
    }
    let prefix: String = term.chars().take(5).collect();
    folded.contains(&prefix)
}

fn lexical_body_mentions_query(query: &str, lines: &[String]) -> bool {
    let terms = lexical_query_terms(query);
    if terms.is_empty() {
        return false;
    }
    lines.iter().any(|line| {
        let trimmed = line.trim();
        if trimmed.starts_with("project match:") {
            return false;
        }
        let folded = normalize_query(trimmed);
        terms
            .iter()
            .any(|term| folded_text_mentions_term(&folded, term))
    })
}

/// 2 = project identity and a real body line, 1 = identity only, 0 = text.
/// A self-echo stays at 0 so a matching project cannot rescue a benchmark quote.
/// Retrieval may already know the body matched when the visible lines are only
/// the six-line preview. That hint can raise the tier. It cannot hide an echo.
fn project_rank_tier(query: &str, result: &FuzzyResult) -> u8 {
    if result.lexical_echo_only || result.density.is_sign_negative() {
        return 0;
    }
    let from_lines = if !aicx_retrieve::project_identity_matches(
        &result.project,
        result.cwd.as_deref(),
        query,
    ) {
        0
    } else if lexical_body_mentions_query(query, &result.matched_lines) {
        2
    } else {
        1
    };
    result.retrieved_project_tier.unwrap_or(0).max(from_lines)
}

/// Project tier for a published lexical hit. A hybrid label keeps the tier
/// copied from the overlapping lexical session. Other backends stay at 0.
pub(crate) fn public_project_tier(query: &str, result: &FuzzyResult) -> u8 {
    if result.label.starts_with(BACKEND_LEXICAL) {
        return project_rank_tier(query, result);
    }
    if result.lexical_echo_only || result.density.is_sign_negative() {
        return 0;
    }
    result.retrieved_project_tier.unwrap_or(0)
}

fn cmp_public_project_tier(
    query: &str,
    earlier: &FuzzyResult,
    later: &FuzzyResult,
) -> std::cmp::Ordering {
    public_project_tier(query, later).cmp(&public_project_tier(query, earlier))
}

fn is_generated_project_match_snippet(result: &FuzzyResult) -> bool {
    let mut saw_label = false;
    for line in &result.matched_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with("project match:") {
            return false;
        }
        saw_label = true;
    }
    saw_label
}

fn apply_project_match_snippet(query: &str, result: &mut FuzzyResult) {
    if result.lexical_echo_only
        || result.density.is_sign_negative()
        || result.retrieved_project_tier == Some(2)
        || lexical_body_mentions_query(query, &result.matched_lines)
    {
        return;
    }
    if let Some(label) =
        aicx_retrieve::project_match_label(&result.project, result.cwd.as_deref(), query)
    {
        result.matched_lines = vec![label];
    }
}

fn rank_lexical_candidates(query: &str, results: &mut [FuzzyResult]) {
    for result in results.iter_mut() {
        // Rebuild from the raw Tantivy score on every pass. The first pass
        // uses compact indexed previews to choose the snippet set; the second
        // uses actual matched body context without double-counting priors.
        let self_echo = result.lexical_echo_only
            || result.density.is_sign_negative()
            || is_search_benchmark_context(result);
        sanitize_lexical_preview_lines(result);
        result.score = if self_echo {
            0
        } else {
            lexical_score_pct(result.density)
        };
        if self_echo {
            // A transcript quoting the search command/acceptance is evidence
            // about this benchmark, not an answer to the operator's question.
            // It must lose even when the quoted phrase gives it perfect BM25.
            result.density = -result.density.abs();
        }
    }
    for result in results.iter_mut() {
        apply_project_match_snippet(query, result);
    }
    apply_lexical_quality_prior(query, results);
    results.sort_by(|a, b| {
        project_rank_tier(query, b)
            .cmp(&project_rank_tier(query, a))
            .then_with(|| {
                lexical_result_evidence_class(query, b)
                    .cmp(&lexical_result_evidence_class(query, a))
            })
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| b.density.total_cmp(&a.density))
            .then_with(|| b.date.cmp(&a.date))
    });
}

pub(crate) fn lexical_result_evidence_class(
    query: &str,
    result: &FuzzyResult,
) -> LexicalEvidenceClass {
    if result.density.is_sign_negative() {
        return LexicalEvidenceClass::Noise;
    }
    let normalized_query = normalize_query(query);
    let query_terms = normalized_query
        .split_whitespace()
        .filter(|term| term.len() >= 3)
        .collect::<Vec<_>>();
    if query_terms.is_empty() {
        return LexicalEvidenceClass::Noise;
    }
    let signal_term_floor = query_terms.len().min(2);
    result
        .matched_lines
        .iter()
        .filter_map(|line| {
            let normalized_line = normalize_query(line);
            let matched_terms = query_terms
                .iter()
                .filter(|term| {
                    normalized_line.contains(**term)
                        || (term.chars().count() >= 5
                            && normalized_line.contains(&term.chars().take(5).collect::<String>()))
                })
                .count();
            if matched_terms == 0 {
                return None;
            }
            let class = classify_lexical_evidence(line);
            Some(if matched_terms >= signal_term_floor {
                class
            } else {
                class.min(LexicalEvidenceClass::Substantive)
            })
        })
        .max()
        .unwrap_or(LexicalEvidenceClass::Noise)
}

fn lexical_rerank_window(limit: usize, project_scoped: bool) -> usize {
    // Project equality is pushed into Tantivy when the filter is exact
    // `owner/repo`, so a modest window is enough. Global search needs a wider
    // floor for the recency re-ranker to still surface a fresh near-match.
    limit.max(if project_scoped { 80 } else { 500 })
}

/// A seven-day decay favors fresh conversations over repeated older
/// mentions with similar lexical relevance.
///
/// Scores are intentionally allowed to exceed 100 after the boost. The old
/// `.min(100)` clamp erased the prior whenever BM25 already sat near the
/// display ceiling (common for short operator queries), so same-day and
/// ten-day-old hits tied at 100 and ranking fell back to date noise.
fn apply_recency_prior(results: &mut [FuzzyResult]) {
    let today = chrono::Utc::now().date_naive();
    for result in results.iter_mut() {
        let raw = result
            .timestamp
            .as_deref()
            .map(|ts| ts.get(..10).unwrap_or(ts))
            .unwrap_or(result.date.as_str());
        if raw.is_empty() || raw == "-" {
            continue;
        }
        let Ok(date) = chrono::NaiveDate::parse_from_str(raw, "%Y-%m-%d") else {
            continue;
        };
        let age_days = (today - date).num_days().max(0) as f32;
        let boost = (45.0 * (-age_days / 7.0).exp()).round() as u8;
        // Cap at 145 (100 lexical + max 45 recency) — keeps relative ranking
        // while still fitting the historical u8 score field.
        result.score = result.score.saturating_add(boost).min(145);
    }
}

/// Drop thought-token / pure event-stream lines from operator-facing previews.
///
/// Pre-filter index generations stored raw `runtime_runs` token streams in
/// `preview_lines`. Leaving them in the result body made search look like the
/// mill still owned the product surface even when BM25 hit the right session.
/// When a line is an `item.completed` envelope carrying `agent_message` text,
/// unwrap that text so ranking and display use the human answer, not the JSON
/// wrapper (works even before the next signal-filter rebuild).
fn sanitize_lexical_preview_lines(result: &mut FuzzyResult) {
    if result.matched_lines.is_empty() {
        return;
    }
    let cleaned: Vec<String> = result
        .matched_lines
        .iter()
        .filter_map(|line| normalize_preview_line(line))
        .collect();
    result.matched_lines = cleaned;
}

fn normalize_preview_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    if is_lexical_boilerplate(trimmed) {
        return None;
    }
    if is_search_benchmark_echo(trimmed) {
        return None;
    }
    if is_thought_token_or_event_noise_line(trimmed) {
        return None;
    }
    if let Some(text) = unwrap_agent_message_event(trimmed) {
        let text = text.trim();
        if text.is_empty() {
            return None;
        }
        return Some(text.chars().take(240).collect());
    }
    Some(trimmed.to_string())
}

fn is_search_benchmark_echo(line: &str) -> bool {
    if line.contains('\u{1b}') || crate::sanitize::is_self_echo(line) {
        return true;
    }
    let lower = normalize_query(line);
    lower.contains("search '")
        || lower.contains("search \"")
        || lower.contains("search `")
        || lower.contains("search -p ")
        || lower.contains("search --project ")
        || lower.contains("search time")
        || lower.contains("golden quer")
        || (lower.contains("top =") && lower.contains(" s"))
        || (lower.contains("search")
            && (lower.contains("warm")
                || lower.contains("latency")
                || lower.contains("wall time")
                || lower.contains("golden")
                || lower.contains("acceptance")))
        || (lower.contains("warm")
            && (lower.contains(" -p ") || lower.contains("`-p") || lower.contains("aicx")))
}

fn is_search_benchmark_context(result: &FuzzyResult) -> bool {
    if result
        .matched_lines
        .iter()
        .any(|line| is_search_benchmark_echo(line))
    {
        return true;
    }
    let project = result.project.to_ascii_lowercase();
    let aicx_project = project.contains("aicx");
    let generated_or_aicx = result.agent.eq_ignore_ascii_case("vibecrafted") || aicx_project;
    if !generated_or_aicx {
        return false;
    }
    let text = normalize_query(&result.matched_lines.join(" "));
    ["latency", "golden", "right doc", "top doc", "warm search"]
        .iter()
        .any(|marker| text.contains(marker))
        || (text.contains("current")
            && (text.contains("rank")
                || text.contains("ranking")
                || text.contains("pozycji")
                || text.contains("top "))
            && (text.contains("index") || text.contains("indeks")))
}

fn unwrap_agent_message_event(line: &str) -> Option<String> {
    // Indexed previews are often truncated to 240 chars, so full JSON parse
    // fails on the majority of live hits. Prefer a structural parse when the
    // line is complete; fall back to a bounded `"text":"..."` scrape that
    // still works on truncated agent_message envelopes.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
        let ty = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ty == "item.completed"
            && let Some(item) = value.get("item")
        {
            let item_ty = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if matches!(item_ty, "agent_message" | "message")
                && let Some(text) = item.get("text").and_then(|v| v.as_str())
            {
                return Some(text.to_string());
            }
        } else if matches!(ty, "agent_message" | "message")
            && let Some(text) = value.get("text").and_then(|v| v.as_str())
        {
            return Some(text.to_string());
        }
    }
    scrape_agent_message_text_field(line)
}

/// Best-effort extract of the human `text` field from a (possibly truncated)
/// vibecrafted `item.completed` / `agent_message` JSON line.
fn scrape_agent_message_text_field(line: &str) -> Option<String> {
    let looks_like_agent = line.contains("\"agent_message\"")
        || line.contains("\"type\":\"message\"")
        || line.contains("\"type\": \"message\"");
    if !looks_like_agent {
        return None;
    }
    // Locate `"text":"` (with optional space) and take until the next unescaped
    // quote or end-of-line. Truncated previews rarely close the string.
    let markers = ["\"text\":\"", "\"text\": \""];
    let start = markers
        .iter()
        .find_map(|marker| line.find(marker).map(|idx| idx + marker.len()))?;
    let rest = &line[start..];
    let mut out = String::new();
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    'n' => out.push('\n'),
                    't' => out.push('\t'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            }
            continue;
        }
        if ch == '"' {
            break;
        }
        out.push(ch);
        if out.chars().count() >= 240 {
            break;
        }
    }
    let trimmed = out.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn is_thought_token_or_event_noise_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    // Compact JSON thought tokens from vibecrafted runtime_runs.
    if trimmed.contains("\"type\":\"thought\"") || trimmed.contains("\"type\": \"thought\"") {
        return true;
    }
    // Generic event envelopes with no human prose (thread.started, turn.*, item.started).
    if trimmed.starts_with('{')
        && (trimmed.contains("\"type\":\"thread.")
            || trimmed.contains("\"type\":\"turn.")
            || trimmed.contains("\"type\":\"item.started\"")
            || trimmed.contains("\"type\": \"thread.")
            || trimmed.contains("\"type\": \"turn.")
            || trimmed.contains("\"type\": \"item.started\""))
    {
        return true;
    }
    // item.completed error / step shells without agent_message body.
    if trimmed.starts_with('{')
        && (trimmed.contains("\"type\":\"item.completed\"")
            || trimmed.contains("\"type\": \"item.completed\""))
        && !trimmed.contains("\"agent_message\"")
        && !trimmed.contains("\"type\":\"message\"")
    {
        return true;
    }
    // Single-token thought fragments: {"type":"thought","data":"The"}
    if trimmed.starts_with('{')
        && trimmed.contains("\"type\"")
        && trimmed.contains("thought")
        && trimmed.contains("\"data\"")
        && trimmed.chars().count() < 120
    {
        return true;
    }
    false
}

/// Demote low-signal lexical hits and lightly boost query-term evidence in
/// the preview body. Signal class remains the primary rank key; recency is
/// used only as the final tie-break for materially equal evidence.
fn apply_lexical_quality_prior(query: &str, results: &mut [FuzzyResult]) {
    let normalized_query = normalize_query(query);
    let query_terms: Vec<&str> = normalized_query
        .split_whitespace()
        .filter(|term| term.len() >= 3)
        .collect();
    for result in results.iter_mut() {
        if low_signal_semantic_result(result) {
            result.score = result.score.saturating_sub(30);
        }
        if thought_token_preview_ratio(result) >= 0.5 {
            result.score = result.score.saturating_sub(40);
        }
        if query_terms.is_empty() {
            continue;
        }
        let haystack = normalize_query(&result.matched_lines.join(" "));
        let matched = query_terms
            .iter()
            .filter(|term| haystack.contains(**term))
            .count();
        if matched > 0 {
            result.score = result
                .score
                .saturating_add((matched.saturating_mul(4).min(16)) as u8)
                .min(145);
        } else if !haystack.is_empty() {
            // Preview present but zero query terms → soft demotion so pure
            // recency cannot park an unrelated transcript on top.
            result.score = result.score.saturating_sub(8);
        }
    }
}

fn thought_token_preview_ratio(result: &FuzzyResult) -> f32 {
    if result.matched_lines.is_empty() {
        return 0.0;
    }
    let noisy = result
        .matched_lines
        .iter()
        .filter(|line| is_thought_token_or_event_noise_line(line))
        .count();
    // After sanitize, ratio is usually 0; compute against original would be
    // better, but post-sanitize emptiness of remaining lines is handled by
    // low_signal. Keep ratio for any residual unfiltered noise patterns.
    noisy as f32 / result.matched_lines.len() as f32
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
fn try_semantic_search_native(
    _store_root: &Path,
    _query: &str,
    _limit: usize,
    _project: Option<&str>,
    _frame: Option<FrameKind>,
    _kind: Option<&str>,
    _filters: Option<&SemanticSearchFilters>,
) -> Result<SearchCandidates, SemanticError> {
    Err(SemanticError::EmbedderFeatureMissing {
        reason: "no embedder feature in this binary".into(),
        recommendation: "use lexical retrieval or install a release with an embedder".into(),
    })
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn try_semantic_search_native(
    store_root: &Path,
    query: &str,
    limit: usize,
    project_filter: Option<&str>,
    frame_kind_filter: Option<FrameKind>,
    kind_filter: Option<&str>,
    candidate_filters: Option<&SemanticSearchFilters>,
) -> Result<SearchCandidates, SemanticError> {
    // Resolve + verify the committed index FIRST, BEFORE paying the
    // (potentially heavy) embedder bootstrap. On a host with no local index
    // (e.g. a read mirror, which serves semantic from a remote mesh host and
    // keeps `indexed/` empty by design) this makes `aicx search` / the MCP
    // `aicx_search` fail-fast with `IndexNotBuilt` WITHOUT loading the
    // embedder — so a client retrying a deterministically-missing index does
    // not pay a model/config bootstrap (the most expensive step) on every
    // call. Functionally identical to checking after; the order is what saves
    // the CPU.
    let legacy_dense = candidate_filters.is_some_and(|filters| filters.legacy_dense);
    // The source publisher commits a manifest + mmap generation, without a
    // primary NDJSON. Only explicit legacy recovery may require that old file.
    let mut pins = Vec::new();
    let mut resolve_path = |project| {
        if legacy_dense {
            Ok(crate::vector_index::index_path_for(store_root, project))
        } else {
            crate::vector_index::hybrid_root_dir_at(store_root, project).and_then(|root| {
                let pinned = crate::vector_index::pin_current(&root)?;
                let path = pinned.join("manifest.json");
                pins.push(pinned);
                Ok(path)
            })
        }
    };
    let project_index_path =
        resolve_path(project_filter).map_err(|err| SemanticError::IndexNotBuilt {
            path: std::path::PathBuf::new(),
            reason: format!("could not resolve index path: {err}"),
            recommendation:
                "ensure $AICX_HOME (or $HOME) is writable, then run `aicx index --semantic`"
                    .to_string(),
        })?;
    let all_index_path = if project_filter.is_some() {
        resolve_path(None).map_err(|err| SemanticError::IndexNotBuilt {
            path: std::path::PathBuf::new(),
            reason: format!("could not resolve _all index path: {err}"),
            recommendation:
                "ensure $AICX_HOME (or $HOME) is writable, then run `aicx index --semantic`"
                    .to_string(),
        })?
    } else {
        project_index_path.clone()
    };
    let scope = select_semantic_bucket_scope(project_filter, project_index_path, all_index_path)?;
    let path = scope.index_path.clone();

    // Touch the file once to surface IO errors early with a readable
    // recommendation.
    if let Err(err) = std::fs::metadata(&path) {
        if is_io_access_denied(&err) {
            return Err(index_access_denied_error(&path, err));
        }
        return Err(SemanticError::IndexCorrupt {
            path: path.clone(),
            reason: format!("cannot stat index file: {err}"),
            recommendation:
                "verify index file permissions and inspect `aicx index status` before retrying"
                    .to_string(),
        });
    }

    // Index exists — NOW probe the embedder (the expensive bootstrap step).
    let mut engine = match crate::embedder::EmbeddingEngine::new() {
        Ok(engine) => engine,
        Err(err) => {
            let msg = err.to_string();
            let recommendation = if msg.contains("hydrated") || msg.contains("cache") {
                "run `hf download mradermacher/F2LLM-v2-0.6B-GGUF F2LLM-v2-0.6B.Q4_K_M.gguf` \
                 (or set `AICX_EMBEDDER_PATH=/path/to/your.gguf`), then retry"
                    .to_string()
            } else if msg.contains("cloud") || msg.contains("url") {
                "verify `~/.aicx/config.toml` `[embedder.cloud]` url + api_key_env are set, \
                 export the api key, retry"
                    .to_string()
            } else {
                "check `aicx config show` for resolved backend; if unhealthy run `aicx doctor` \
                 then retry"
                    .to_string()
            };
            return Err(SemanticError::EmbedderUnavailable {
                reason: format!("semantic embedder unavailable (optional): {msg}"),
                recommendation,
            });
        }
    };

    let info = engine.info().clone();
    let embedder_dim = info.dimension;

    // Read header line first so we can detect dimension mismatch BEFORE
    // touching any vectors.
    if legacy_dense && let Some(header) = read_index_header(&path) {
        if header.dimension != embedder_dim {
            return Err(SemanticError::DimensionMismatch {
                path: path.clone(),
                index_dim: header.dimension,
                embedder_dim,
                reason: format!(
                    "index built with dimension={} (model {}), current embedder is dimension={} (model {})",
                    header.dimension, header.model_id, embedder_dim, info.model_id
                ),
                recommendation: format!(
                    "rebuild the index with the current embedder: `rm -f {} && aicx index`",
                    path.display()
                ),
            });
        }
        if header.entry_count == 0 && index_appears_empty(&path) {
            return Err(SemanticError::EmptyIndex {
                path: path.clone(),
                reason: format!(
                    "index file at {} contains 0 entries — corpus may be empty or all chunks failed to embed",
                    path.display()
                ),
                recommendation: "run `aicx extract --all` to populate the canonical corpus, \
                     then rebuild: `aicx index`"
                    .to_string(),
            });
        }
    }

    // The embedder may be a remote service: the query leaves the process
    // only after redaction. Lexical lanes keep the original text locally.
    let embed_text = crate::redact::redact_secrets(query);
    // Reject caller input without poisoning the backend health cache.
    aicx_embeddings::enforce_embed_input_budget(&embed_text).map_err(query_embedding_failure)?;
    // Utterances are looked up with the wording the model expects of a
    // question. Sessions keep the plain query. One request embeds both.
    let mut inputs = vec![embed_text];
    inputs.extend(question_input(&info.model_id, query, &inputs[0]));
    let mut embedded = engine
        .embed_batch(&inputs)
        .map_err(query_embedding_failure)?
        .into_iter();
    let query_embedding = embedded
        .next()
        .ok_or_else(|| query_embedding_failure(anyhow::anyhow!("the embedder returned nothing")))?;
    let question_embedding = embedded.next();

    let retrieval_filters = SemanticRetrievalFilters {
        kind: kind_filter,
        frame_kind: frame_kind_filter,
        project: scope.retrieval_project_filter,
        agent: candidate_filters.and_then(|filters| filters.agent.as_deref()),
        // Even a single day is an overlap query. A scalar equality term
        // rejects other date encodings and sessions spanning that day.
        date: None,
        candidate_filters,
    };

    // Recovery is an explicit operator choice. It bypasses the versioned
    // hybrid generation entirely and truthfully reports the old primary
    // NDJSON reader as a degraded dense-only execution path.
    if legacy_dense {
        let backend_label = if scope.used_global_project_scope {
            BACKEND_SEMANTIC_LEGACY_DENSE_GLOBAL_SCOPED
        } else {
            BACKEND_SEMANTIC_LEGACY_DENSE
        };
        return query_dense_only_from_primary_filtered(
            &path,
            &query_embedding,
            embedder_dim,
            limit,
            retrieval_filters,
            &info.model_id,
            backend_label,
        )
        .map(|outcome| SearchCandidates {
            outcome,
            boundary: CandidateBoundary::default(),
            coverage_generation: None,
            query_embedding: None,
        });
    }

    // The selected published manifest is authoritative. Never silently query
    // an old NDJSON when the generation is absent, stale, or corrupt.
    let hybrid = load_hybrid_index(&path, &info)?;
    let manifest = hybrid.manifest().cloned();
    if let Some(ref manifest) = manifest {
        let home =
            crate::aicx_home::resolve().map_err(|error| SemanticError::RetrievalManifestStale {
                path: path.clone(),
                reason: format!(
                    "cannot resolve AICX home for the published privacy policy: {error}"
                ),
                recommendation: "check AICX_HOME and rerun aicx doctor".into(),
            })?;
        // The hybrid reader has already validated the dense manifest and its receipts.
        verify_generation_policy(&home, &path, manifest)?;
        if let Some(expected) = &manifest.semantic_input_contract {
            let recorded = aicx_retrieve::EmbedderFingerprint::from_hash(
                &manifest.embedder_model,
                &manifest.embedder_url_hash,
                manifest.embedder_dim,
                &manifest.embedder_distance,
            );
            let current =
                crate::source_index::semantic_input_contract(&engine).map_err(|error| {
                    SemanticError::EmbedderUnavailable {
                        reason: format!("cannot verify embedding input contract: {error:#}"),
                        recommendation: "inspect the configured model and retry".into(),
                    }
                })?;
            // The document build contract includes provider-specific input
            // limits and quantized weight bytes. A query need not rebuild the
            // document passages when it moves within a known embedding space.
            // Exact input/weight receipts still govern cache reuse and writes.
            if *expected != current
                && !crate::vector_index::hybrid_embedder_fingerprint(&info)
                    .shares_embedding_space(&recorded)
            {
                return Err(SemanticError::RetrievalManifestStale {
                    path: path.clone(),
                    reason: "embedding weights or input contract changed".into(),
                    recommendation: "run aicx index --semantic with the intended model".into(),
                });
            }
        }
    }
    // The global source publisher writes the catalog coverage receipt.
    let mut coverage_generation = if scope.index_project.is_none() {
        manifest
            .as_ref()
            .and_then(|manifest| SearchCoverageGeneration::new(path.parent()?, manifest))
    } else {
        None
    };
    load_search_activity(store_root, &mut coverage_generation, candidate_filters)?;
    let filters = hybrid_filters(retrieval_filters);
    let extra_filter_active = candidate_filters.is_some_and(supported_candidate_filter_active);
    let query_result = match hybrid.query_hybrid_with_budget_and_filter(
        aicx_retrieve::HybridQueryInput {
            query_text: query,
            query_embedding: &query_embedding,
            filters,
            limit,
        },
        aicx_retrieve::DEFAULT_FILTER_REFILL_BUDGET,
        extra_filter_active,
        |metadata| {
            candidate_filters.is_none_or(|filters| {
                published_candidate_matches(metadata, filters, coverage_generation.as_ref())
            })
        },
    ) {
        Ok(result) => result,
        Err(err) => return Err(index_query_error(&path, err)),
    };
    let boundary = CandidateBoundary {
        examined: query_result.examined_count,
        saturated: query_result.retrieval_outcome.completeness == RetrievalCompleteness::Partial,
    };
    let hits = query_result.hits;
    let chunk_ids: Vec<String> = hits
        .iter()
        .take(limit)
        .map(|hit| hit.chunk_id.clone())
        .collect();
    // Bound full-session reads to preview-only candidates. Semantic passages
    // already carry focused evidence, and the lexical floor has its own snippets.
    let snippet_ids: Vec<String> = hits
        .iter()
        .take(limit)
        .filter(|hit| {
            hit.metadata
                .get("semantic_passage_lines")
                .and_then(serde_json::Value::as_array)
                .is_none_or(|lines| lines.iter().all(|line| !line.is_string()))
        })
        .take(LEXICAL_SNIPPET_RERANK_LIMIT)
        .map(|hit| hit.chunk_id.clone())
        .collect();
    let query_context = if snippet_ids.is_empty() {
        Default::default()
    } else {
        hybrid
            .query_snippets(query, &snippet_ids)
            .map_err(|err| index_query_error(&path, err))?
    };

    let retrieval_status = manifest.as_ref().map(HybridRetrievalStatus::from);
    let scanned = boundary.examined;
    let mut results: Vec<FuzzyResult> = hits
        .into_iter()
        .take(limit)
        .map(|h| {
            let path = hit_path(&h);
            let score_pct = hybrid_score_pct(h.score);
            let passage = hit_metadata_lines(&h, "semantic_passage_lines");
            let matched_lines = if passage.is_empty() {
                hit_metadata_lines(&h, "preview_lines")
            } else {
                passage
            };
            let label_backend = if scope.used_global_project_scope {
                BACKEND_HYBRID_RRF_GLOBAL_SCOPED
            } else {
                BACKEND_HYBRID_RRF
            };
            let label = format!("{label_backend}:{}", h.chunk_id);
            FuzzyResult {
                file: path.to_string_lossy().to_string(),
                path: path.to_string_lossy().to_string(),
                project: hit_metadata_string(&h, "project"),
                kind: hit_metadata_string(&h, "kind"),
                frame_kind: hit_metadata_optional_string(&h, "frame_kind"),
                agent: hit_metadata_string(&h, "agent"),
                date: hit_metadata_string(&h, "date"),
                timestamp: None,
                score: score_pct,
                label,
                density: h.score,
                matched_lines,
                session_id: hit_metadata_optional_string(&h, "session_id"),
                cwd: hit_metadata_optional_string(&h, "cwd"),
                retrieved_project_tier: hit_retrieved_project_tier(&h),
                lexical_echo_only: hit_lexical_echo_only(&h),
            }
        })
        .collect();
    for (result, chunk_id) in results.iter_mut().zip(chunk_ids) {
        let Some(lines) = query_context.get(&chunk_id) else {
            continue;
        };
        let mut focused = result.clone();
        focused.matched_lines.clone_from(lines);
        if lexical_result_evidence_class(query, &focused)
            > lexical_result_evidence_class(query, result)
        {
            *result = focused;
        }
    }

    Ok(SearchCandidates {
        outcome: SemanticOutcome {
            results,
            scanned,
            backend_label: if scope.used_global_project_scope {
                BACKEND_HYBRID_RRF_GLOBAL_SCOPED
            } else {
                BACKEND_HYBRID_RRF
            },
            model_id: info.model_id,
            retrieval_status,
        },
        boundary,
        coverage_generation,
        query_embedding: question_embedding.or(Some(query_embedding)),
    })
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn load_hybrid_index(
    manifest_path: &Path,
    info: &crate::embedder::EmbeddingModelInfo,
) -> std::result::Result<aicx_retrieve::HybridIndex, SemanticError> {
    // The published manifest is the sole adapter resolver. Parse it before
    // opening either payload so malformed metadata cannot make readers touch
    // stale sibling artifacts.
    let manifest = aicx_retrieve::Manifest::read_from_path(manifest_path).map_err(|err| {
        SemanticError::RetrievalManifestStale {
            path: manifest_path.to_path_buf(),
            reason: format!("could not read retrieval manifest: {err}"),
            recommendation: manifest_repair_advice(&err),
        }
    })?;
    manifest
        .ensure_lexical_schema_supported(aicx_retrieve::TANTIVY_SCHEMA_VERSION)
        .map_err(|err| lexical_schema_conflict_error(manifest_path, &err))?;
    let manifest_dir =
        manifest_path
            .parent()
            .ok_or_else(|| SemanticError::RetrievalManifestStale {
                path: manifest_path.to_path_buf(),
                reason: "published manifest has no generation directory".into(),
                recommendation: "run `aicx index` to rebuild the hybrid retrieval bucket"
                    .to_string(),
            })?;
    // Do NOT re-hash the multi-GB primary NDJSON on the search hot path —
    // that alone made global search hang for tens of seconds. Generation
    // bindings (lexical commit, dense count/kind, embedder fingerprint)
    // still validate the published CURRENT generation.
    let lexical = Box::new(open_published_lexical(manifest_dir, &manifest)?);

    let dense: Box<dyn aicx_retrieve::DenseIndex> = match manifest.dense_kind.as_str() {
        aicx_retrieve::MMAP_DENSE_KIND => {
            Box::new(manifest.open_dense_payload(manifest_dir).map_err(|err| {
                SemanticError::RetrievalManifestStale {
                    path: manifest_path.to_path_buf(),
                    reason: format!("could not open hybrid dense mmap artifact: {err:#}"),
                    recommendation: "run `aicx index` to rebuild the committed hybrid artifacts"
                        .to_string(),
                }
            })?)
        }
        aicx_retrieve::BRUTE_FORCE_KIND => {
            return Err(SemanticError::RetrievalManifestStale {
                path: manifest_path.to_path_buf(),
                reason: "published hybrid manifest names the retired NDJSON dense adapter"
                    .to_string(),
                recommendation: "run `aicx index` to publish an mmap generation, or explicitly use `aicx search --legacy-dense` for recovery"
                    .to_string(),
            });
        }
        other => {
            return Err(SemanticError::RetrievalManifestStale {
                path: manifest_path.to_path_buf(),
                reason: format!("unsupported dense index kind: {other}"),
                recommendation: "run `aicx index` to rebuild the committed hybrid artifacts"
                    .to_string(),
            });
        }
    };

    let fusion = Box::new(aicx_retrieve::ReciprocalRankFusion::default());
    let fingerprint = crate::vector_index::hybrid_embedder_fingerprint(info);
    aicx_retrieve::HybridIndex::load_from_manifest(
        lexical,
        dense,
        fusion,
        manifest_dir,
        fingerprint,
        None,
    )
    .map_err(|err| SemanticError::RetrievalManifestStale {
        path: manifest_path.to_path_buf(),
        reason: format!("hybrid retrieval manifest does not match live artifacts: {err:#}"),
        recommendation:
            "run `aicx index` to rebuild lexical+dense artifacts from the canonical corpus"
                .to_string(),
    })
}

/// Dense-only semantic fallback that reads the PRIMARY committed index
/// (`index_path` = `vector_index::index_path`, i.e. `indexed/<bucket>/embeddings.ndjson`)
/// directly, bypassing the hybrid manifest + tantivy lexical layer entirely.
///
/// Production retrieval uses this reader only when the operator explicitly
/// selects `--legacy-dense`. Normal deep retrieval requires a published
/// generation and fails closed instead of reading stale primary vectors.
///
/// The backend identifies an explicit search over stored embeddings via
/// `backend_label = "semantic_dense_only"` or `"semantic_legacy_dense"`.
#[cfg(all(any(feature = "native-embedder", feature = "cloud-embedder"), test))]
fn query_dense_only_from_primary(
    index_path: &std::path::Path,
    query_embedding: &[f32],
    dim: usize,
    limit: usize,
    filters: SemanticRetrievalFilters<'_>,
    model_id: &str,
    used_global_project_scope: bool,
) -> std::result::Result<SemanticOutcome, SemanticError> {
    query_dense_only_from_primary_filtered(
        index_path,
        query_embedding,
        dim,
        limit,
        filters,
        model_id,
        if used_global_project_scope {
            BACKEND_SEMANTIC_DENSE_ONLY_GLOBAL_SCOPED
        } else {
            BACKEND_SEMANTIC_DENSE_ONLY
        },
    )
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn query_dense_only_from_primary_filtered(
    index_path: &std::path::Path,
    query_embedding: &[f32],
    dim: usize,
    limit: usize,
    filters: SemanticRetrievalFilters<'_>,
    model_id: &str,
    backend_label: &'static str,
) -> std::result::Result<SemanticOutcome, SemanticError> {
    use aicx_retrieve::{BruteForceAdapter, ChunkRef, DenseChunkRef, DenseIndex, Distance};

    let used_global_project_scope = backend_label.ends_with("_global_scoped");

    let (header, mut entries) = crate::vector_index::read_committed_index_entries_matching_project(
        index_path,
        filters.project,
    )
    .map_err(|err| SemanticError::IndexCorrupt {
        path: index_path.to_path_buf(),
        reason: format!("dense-only fallback could not read committed index: {err:#}"),
        recommendation: format!(
            "delete and rebuild: `rm -f {} && aicx index`",
            index_path.display()
        ),
    })?;

    // A model change can leave stored embeddings incompatible with the
    // active query vector. Refuse to score mismatched dimensions.
    if header.dimension != dim {
        return Err(SemanticError::DimensionMismatch {
            path: index_path.to_path_buf(),
            index_dim: header.dimension,
            embedder_dim: dim,
            reason: format!(
                "dense-only fallback: committed index dimension={} (model {}), current embedder dimension={}",
                header.dimension, header.model_id, dim
            ),
            recommendation: format!(
                "rebuild with the current embedder: `rm -f {} && aicx index`",
                index_path.display()
            ),
        });
    }

    if header.entry_count == 0 {
        return Err(SemanticError::EmptyIndex {
            path: index_path.to_path_buf(),
            reason: format!(
                "dense-only fallback: committed index at {} contains 0 entries",
                index_path.display()
            ),
            recommendation: "run `aicx extract --all` to populate the corpus, then `aicx index`"
                .to_string(),
        });
    }

    if let Some(candidate_filters) = filters.candidate_filters {
        entries.retain(|entry| {
            let metadata = crate::vector_index::index_entry_metadata_json(entry);
            semantic_candidate_metadata_matches(&metadata, candidate_filters)
        });
    }

    if entries.is_empty() {
        return Ok(SemanticOutcome {
            results: Vec::new(),
            scanned: 0,
            backend_label,
            model_id: model_id.to_string(),
            retrieval_status: None,
        });
    }

    let scanned = entries.len();
    let dense_chunks: Vec<DenseChunkRef> = entries
        .into_iter()
        .map(|entry| {
            let metadata = crate::vector_index::index_entry_metadata_json(&entry);
            DenseChunkRef {
                chunk: ChunkRef {
                    id: entry.id,
                    source_path: entry.path.to_string_lossy().to_string(),
                    // Dense ranking scores embeddings, not text — keep the
                    // body out of memory (227k chunks otherwise).
                    text: String::new(),
                    metadata,
                },
                embedding: entry.embedding,
            }
        })
        .collect();

    let mut dense = BruteForceAdapter::new(dim).with_distance(Distance::Cosine);
    DenseIndex::build(&mut dense, &dense_chunks).map_err(|err| SemanticError::IndexCorrupt {
        path: index_path.to_path_buf(),
        reason: format!("dense-only fallback could not build in-memory dense index: {err:#}"),
        recommendation: format!(
            "delete and rebuild: `rm -f {} && aicx index`",
            index_path.display()
        ),
    })?;

    let filter_set = hybrid_filters(filters);
    let hits = DenseIndex::query(&dense, query_embedding, limit, &filter_set).map_err(|err| {
        SemanticError::IndexCorrupt {
            path: index_path.to_path_buf(),
            reason: format!("dense-only fallback query failed: {err:#}"),
            recommendation: "rebuild with `aicx index --full-rescan`".to_string(),
        }
    })?;

    let results: Vec<FuzzyResult> = hits
        .into_iter()
        .map(|h| {
            let path = hit_path(&h);
            let score_pct = dense_score_pct(h.score);
            let matched_lines = semantic_preview_lines(&path);
            let label = if used_global_project_scope {
                format!("dense_only_global_scoped:{}", h.chunk_id)
            } else {
                format!("dense_only:{}", h.chunk_id)
            };
            FuzzyResult {
                file: path.to_string_lossy().to_string(),
                path: path.to_string_lossy().to_string(),
                project: hit_metadata_string(&h, "project"),
                kind: hit_metadata_string(&h, "kind"),
                frame_kind: hit_metadata_optional_string(&h, "frame_kind"),
                agent: hit_metadata_string(&h, "agent"),
                date: hit_metadata_string(&h, "date"),
                timestamp: None,
                score: score_pct,
                label,
                density: h.score,
                matched_lines,
                session_id: hit_metadata_optional_string(&h, "session_id"),
                cwd: hit_metadata_optional_string(&h, "cwd"),
                retrieved_project_tier: hit_retrieved_project_tier(&h),
                lexical_echo_only: hit_lexical_echo_only(&h),
            }
        })
        .collect();

    Ok(SemanticOutcome {
        results,
        scanned,
        backend_label,
        model_id: model_id.to_string(),
        retrieval_status: None,
    })
}

/// Map a brute-force Cosine **similarity** (`[-1.0, 1.0]`, higher = closer)
/// to a `[0, 100]` percentage. Distinct from [`hybrid_score_pct`], which
/// scales an RRF-fused score — the dense-only leg is not RRF-fused, so it
/// must not borrow that scaling.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn dense_score_pct(cosine_similarity: f32) -> u8 {
    let clamped = cosine_similarity.clamp(-1.0, 1.0);
    (((clamped + 1.0) * 0.5 * 100.0).round() as i32).clamp(0, 100) as u8
}

fn hybrid_filters(filters: SemanticRetrievalFilters<'_>) -> aicx_retrieve::FilterSet {
    let mut set = aicx_retrieve::FilterSet::default();
    if let Some(project) = filters.project {
        set.values.insert(
            "project".to_string(),
            serde_json::Value::String(project.to_string()),
        );
    }
    if let Some(kind) = filters.kind {
        if kind == "distill:decision" {
            // A card.v3 document carries this scalar. Older documents
            // enter the decision filter only after reindexing.
            set.values.insert(
                "has_decisions".to_string(),
                serde_json::Value::String("true".to_string()),
            );
        } else {
            set.values.insert(
                "kind".to_string(),
                serde_json::Value::String(kind.to_string()),
            );
        }
    }
    if let Some(frame_kind) = filters.frame_kind {
        set.values.insert(
            "frame_kind".to_string(),
            serde_json::Value::String(frame_kind.as_str().to_string()),
        );
    }
    if let Some(agent) = filters.agent {
        set.values.insert(
            "agent".to_string(),
            serde_json::Value::String(canonical_agent_slug(agent)),
        );
    }
    if let Some(date) = filters.date {
        set.values.insert(
            "date".to_string(),
            serde_json::Value::String(date.replace('-', "")),
        );
    }
    set
}

fn hit_path(hit: &aicx_retrieve::Hit) -> std::path::PathBuf {
    hit.metadata
        .get("source_path")
        .and_then(serde_json::Value::as_str)
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(&hit.chunk_id))
}

fn hit_metadata_string(hit: &aicx_retrieve::Hit, key: &str) -> String {
    hit_metadata_optional_string(hit, key).unwrap_or_else(|| "-".to_string())
}

fn hit_metadata_optional_string(hit: &aicx_retrieve::Hit, key: &str) -> Option<String> {
    match hit.metadata.get(key)? {
        serde_json::Value::String(value) if !value.is_empty() => Some(value.clone()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        serde_json::Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn hit_metadata_lines(hit: &aicx_retrieve::Hit, key: &str) -> Vec<String> {
    hit.metadata
        .get(key)
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_string)
        .collect()
}

fn hit_retrieved_project_tier(hit: &aicx_retrieve::Hit) -> Option<u8> {
    hit.metadata
        .get(aicx_retrieve::LEXICAL_PROJECT_TIER_META)
        .and_then(serde_json::Value::as_u64)
        .and_then(|tier| u8::try_from(tier).ok())
}

fn hit_lexical_echo_only(hit: &aicx_retrieve::Hit) -> bool {
    hit.metadata
        .get(aicx_retrieve::LEXICAL_ECHO_ONLY_META)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn hybrid_score_pct(score: f32) -> u8 {
    let max_rrf = 2.0 / (aicx_retrieve::RRF_K_DEFAULT as f32 + 1.0);
    ((score.max(0.0) / max_rrf * 100.0).round() as u8).min(100)
}

impl From<&aicx_retrieve::Manifest> for HybridRetrievalStatus {
    fn from(manifest: &aicx_retrieve::Manifest) -> Self {
        let (freshness, freshness_reason) = bounded_generation_freshness(manifest);
        Self {
            generation_id: manifest.generation_id.clone(),
            source_chunk_count: manifest.source_chunk_count,
            dense_count: manifest.dense_count,
            lexical_doc_count: manifest.lexical_doc_count,
            fusion_algorithm: manifest.fusion_algorithm.clone(),
            dense_kind: manifest.dense_kind.clone(),
            corpus_freshness: freshness.into(),
            freshness_reason,
        }
    }
}

/// How the caller asked for this search, separate from the backend that ran.
///
/// The unflagged [`semantic_retrieval_outcome`] wrapper passes both flags
/// false so existing evidence-mapping tests keep their labels. CLI and MCP
/// pass the real request.
#[derive(Debug, Clone, Copy)]
pub struct SemanticRetrievalRequest {
    /// `--no-semantic`, or MCP `deep=false`. A default search that stayed
    /// lexical because CURRENT has no vectors is not an explicit request.
    pub explicit_lexical: bool,
    /// Configured embedder is cloud, native GGUF, or auto.
    pub embedder_wants_semantic: bool,
}

/// True when the configured embedder is one that can build a dense index.
///
/// Candle is unsupported and does not count. With no embedder features the
/// answer is false.
pub fn configured_embedder_wants_semantic() -> bool {
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    {
        matches!(
            crate::embedder::EmbeddingConfig::from_env().backend,
            crate::embedder::BackendPreference::Cloud
                | crate::embedder::BackendPreference::Gguf
                | crate::embedder::BackendPreference::Auto
        )
    }
    #[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
    {
        false
    }
}

fn hybrid_status_has_dense(status: &HybridRetrievalStatus) -> bool {
    status.dense_count > 0 && status.dense_kind != "optional_not_built"
}

/// Map an executed semantic outcome onto the typed [`RetrievalOutcome`].
///
/// Same as [`semantic_retrieval_outcome_for`] with both request flags false.
/// That preserves callers which only describe what executed.
pub fn semantic_retrieval_outcome(
    backend_label: &str,
    retrieval_status: Option<&HybridRetrievalStatus>,
    examined_count: usize,
    matched_count: usize,
    stale_evidence: bool,
) -> RetrievalOutcome {
    semantic_retrieval_outcome_for(
        backend_label,
        retrieval_status,
        examined_count,
        matched_count,
        stale_evidence,
        SemanticRetrievalRequest {
            explicit_lexical: false,
            embedder_wants_semantic: false,
        },
    )
}

/// Map an executed semantic outcome onto the typed [`RetrievalOutcome`].
///
/// Evidence-only mapping: a dense-only backend label maps to the dense leg,
/// a hybrid manifest maps to fused execution, and a semantic success with
/// neither (legacy vector scan) maps to explicit unknown — never healthy.
///
/// A published lexical result is `operator_requested` only when the caller
/// asked for lexical search. Cloud or native search with no dense data in
/// CURRENT is `semantic_not_built` and stays `executed_path=lexical_only`.
pub fn semantic_retrieval_outcome_for(
    backend_label: &str,
    retrieval_status: Option<&HybridRetrievalStatus>,
    examined_count: usize,
    matched_count: usize,
    stale_evidence: bool,
    request: SemanticRetrievalRequest,
) -> RetrievalOutcome {
    let legacy_dense = backend_label.starts_with(BACKEND_SEMANTIC_LEGACY_DENSE);
    let dense_only = backend_label.starts_with(BACKEND_SEMANTIC_DENSE_ONLY);
    let lexical = backend_label.starts_with(BACKEND_LEXICAL);
    let (executed_path, fallback_reason, requested_mode) = if legacy_dense {
        (
            Some(ExecutedPath::DenseOnly),
            Some(
                "operator_selected_legacy_dense: served brute-force cosine from the committed primary NDJSON index"
                    .to_string(),
            ),
            RequestedMode::Hybrid,
        )
    } else if dense_only {
        (
            Some(ExecutedPath::DenseOnly),
            Some(
                "hybrid_unavailable: lexical fusion leg missing or stale; served dense-only \
                 cosine from the committed primary index"
                    .to_string(),
            ),
            RequestedMode::Hybrid,
        )
    } else if lexical {
        let dense_built = retrieval_status.is_some_and(hybrid_status_has_dense);
        if !request.explicit_lexical && request.embedder_wants_semantic && !dense_built {
            (
                Some(ExecutedPath::LexicalOnly),
                Some(SEMANTIC_NOT_BUILT_REASON.to_string()),
                RequestedMode::Hybrid,
            )
        } else {
            (
                Some(ExecutedPath::LexicalOnly),
                None,
                RequestedMode::Lexical,
            )
        }
    } else if retrieval_status.is_some() {
        (
            Some(ExecutedPath::HybridFusion),
            None,
            RequestedMode::Hybrid,
        )
    } else {
        (
            None,
            Some(format!(
                "execution_evidence_missing: semantic backend '{backend_label}' returned no \
                 hybrid manifest evidence"
            )),
            RequestedMode::Hybrid,
        )
    };
    RetrievalOutcome::from_evidence(
        requested_mode,
        RetrievalEvidence {
            executed_path,
            examined_count: Some(examined_count),
            matched_count,
            fallback_reason,
            stale_evidence: stale_evidence
                || retrieval_status.is_some_and(|s| s.corpus_freshness != "current"),
        },
    )
}

impl SemanticSearchOutcome {
    /// Typed execution status for this outcome. See [`semantic_retrieval_outcome`].
    pub fn retrieval_outcome(
        &self,
        matched_count: usize,
        stale_evidence: bool,
    ) -> RetrievalOutcome {
        semantic_retrieval_outcome(
            self.backend_label,
            self.retrieval_status.as_ref(),
            self.scanned,
            matched_count,
            stale_evidence,
        )
    }
}

/// Typed execution status for the lexical/filesystem leg. A present
/// `semantic_fallback_reason` marks a degraded fallback out of a failed
/// hybrid request; `None` marks an operator-requested lexical run.
pub fn lexical_retrieval_outcome(
    semantic_fallback_reason: Option<String>,
    examined_count: usize,
    matched_count: usize,
    stale_evidence: bool,
) -> RetrievalOutcome {
    let requested_mode = if semantic_fallback_reason.is_some() {
        RequestedMode::Hybrid
    } else {
        RequestedMode::Lexical
    };
    RetrievalOutcome::from_evidence(
        requested_mode,
        RetrievalEvidence {
            executed_path: Some(ExecutedPath::LexicalOnly),
            examined_count: Some(examined_count),
            matched_count,
            fallback_reason: semantic_fallback_reason,
            stale_evidence,
        },
    )
}

/// Single owner mapping the typed [`RetrievalOutcome`] onto an
/// [`crate::oracle::OracleStatus`] for every search JSON surface (CLI
/// search/evidence, MCP search/evidence). No caller may bucket on manifest
/// presence or backend label strings again.
pub fn search_oracle_status_from_retrieval(
    aicx_home: &Path,
    retrieval: &RetrievalOutcome,
    hybrid_status: Option<&HybridRetrievalStatus>,
    candidate_count: usize,
    source_paths_verified: bool,
) -> crate::oracle::OracleStatus {
    use crate::oracle::OracleStatus;
    let fallback_reason = || {
        retrieval
            .fallback_reason
            .clone()
            .unwrap_or_else(|| aicx_retrieve::FALLBACK_REASON_EVIDENCE_MISSING.to_string())
    };
    let status = match (retrieval.executed_path, hybrid_status) {
        (ExecutedPath::HybridFusion, Some(hybrid)) => {
            OracleStatus::hybrid_rrf(aicx_home, hybrid, candidate_count, source_paths_verified)
        }
        // Fusion without manifest evidence should be unreachable; fail closed
        // instead of synthesizing a healthy hybrid claim.
        (ExecutedPath::HybridFusion, None) | (ExecutedPath::None, _) => {
            OracleStatus::retrieval_unknown(
                aicx_home,
                retrieval.examined_count,
                candidate_count,
                fallback_reason(),
            )
        }
        (ExecutedPath::DenseOnly, _) => OracleStatus::semantic_dense_only(
            aicx_home,
            retrieval.examined_count,
            candidate_count,
            source_paths_verified,
            fallback_reason(),
        ),
        (ExecutedPath::LexicalOnly, hybrid) => {
            // Intentional lexical-first (default) always carries a hybrid
            // generation status when the Tantivy leg answered. True
            // filesystem-fuzzy (no generation / semantic failed closed) has
            // no hybrid status and usually a fallback_reason — keep that
            // labeled fuzzy so oracle honesty is not re-written as index.
            match hybrid {
                Some(_) => OracleStatus::lexical_tantivy(
                    aicx_home,
                    retrieval.examined_count,
                    candidate_count,
                    source_paths_verified,
                    hybrid,
                ),
                None if retrieval.fallback_reason.is_none()
                    && retrieval.requested_mode == aicx_retrieve::RequestedMode::Lexical =>
                {
                    OracleStatus::lexical_tantivy(
                        aicx_home,
                        retrieval.examined_count,
                        candidate_count,
                        source_paths_verified,
                        None,
                    )
                }
                None => OracleStatus::filesystem_fuzzy(
                    aicx_home,
                    retrieval.examined_count,
                    candidate_count,
                    source_paths_verified,
                ),
            }
        }
    };
    status.with_retrieval(retrieval.clone())
}

fn merge_hybrid_statuses(statuses: &[HybridRetrievalStatus]) -> Option<HybridRetrievalStatus> {
    match statuses {
        [] => None,
        [status] => Some(status.clone()),
        many => {
            // One known stale generation makes a combined result stale, even
            // when another generation cannot prove its own freshness.
            let observation = many
                .iter()
                .find(|s| s.corpus_freshness == "stale")
                .or_else(|| many.iter().find(|s| s.corpus_freshness != "current"))
                .unwrap_or(&many[0]);
            Some(HybridRetrievalStatus {
                generation_id: "multiple".to_string(),
                corpus_freshness: observation.corpus_freshness.clone(),
                freshness_reason: observation.freshness_reason,
                source_chunk_count: many.iter().map(|status| status.source_chunk_count).sum(),
                dense_count: many.iter().map(|status| status.dense_count).sum(),
                lexical_doc_count: many.iter().map(|status| status.lexical_doc_count).sum(),
                fusion_algorithm: many
                    .first()
                    .map(|status| status.fusion_algorithm.clone())
                    .unwrap_or_else(|| "rrf".to_string()),
                dense_kind: if many
                    .iter()
                    .all(|status| status.dense_kind == many[0].dense_kind)
                {
                    many[0].dense_kind.clone()
                } else {
                    "mixed".to_string()
                },
            })
        }
    }
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn read_index_header(path: &std::path::Path) -> Option<crate::vector_index::IndexHeader> {
    use std::io::BufReader;
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let first =
        crate::sanitize::read_line_capped(&mut reader, crate::sanitize::MAX_VALIDATED_BYTES)
            .ok()??;
    if first.exceeded {
        return None;
    }
    serde_json::from_str(first.line.trim()).ok()
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn index_appears_empty(path: &std::path::Path) -> bool {
    use std::io::BufReader;
    let Ok(file) = std::fs::File::open(path) else {
        return true;
    };
    let mut reader = BufReader::new(file);
    // Skip header (first line); if no second line, index is empty.
    if crate::sanitize::read_line_capped(&mut reader, crate::sanitize::MAX_VALIDATED_BYTES)
        .ok()
        .flatten()
        .is_none()
    {
        return true;
    }
    loop {
        match crate::sanitize::read_line_capped(&mut reader, crate::sanitize::MAX_VALIDATED_BYTES) {
            Ok(Some(line)) if !line.line.trim().is_empty() => return false,
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return true,
        }
    }
}

fn semantic_preview_lines(path: &std::path::Path) -> Vec<String> {
    const MAX_LINES: usize = 6;
    let Ok(content) = crate::sanitize::read_to_string_validated(path) else {
        return Vec::new();
    };
    crate::card_header::card_body(&content)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter(|line| !crate::card_header::is_bracket_header_line(line))
        .filter(|line| *line != "[signals]" && *line != "[/signals]")
        .filter(|line| !line.starts_with("id: "))
        .take(MAX_LINES)
        .map(|line| line.strip_prefix("content: ").unwrap_or(line).to_string())
        .collect()
}

/// Caller-supplied filters applied INSIDE the retrieval primitive by
/// [`try_semantic_search_filtered`]. Previously the CLI / MCP / dashboard
/// paths fetched a top-N pool from the index and applied these checks
/// afterward, so a corpus whose top-N all sat outside the user's filter
/// window returned a silent empty result even when valid hits existed
/// further down the ranking. Pushing the filters into the retrieval
/// wrapper closes that gap.
#[derive(Debug, Default, Clone)]
pub struct SemanticSearchFilters {
    /// Exact-match agent slug (e.g. `"claude"`, `"codex"`).
    pub agent: Option<String>,
    /// Minimum chunk score on the canonical 0..=100 scale.
    pub score_min: Option<u8>,
    /// Inclusive lower date bound, day granularity (`YYYY-MM-DD`).
    pub date_lo: Option<String>,
    /// Inclusive upper date bound, day granularity (`YYYY-MM-DD`).
    pub date_hi: Option<String>,
    /// Pre-computed `YYYY-MM-DD` lower bound derived from `--hours`,
    /// applied only when neither `date_lo` nor `date_hi` is set so the
    /// explicit date filter wins (matching legacy precedence).
    pub hours_cutoff: Option<String>,
    /// Use legacy NDJSON reader for dense vector search instead of versioned mmap.
    pub legacy_dense: bool,
    /// When true, run dense re-rank (hybrid RRF). Default false is lexical-first
    /// over the published `_all` CURRENT tantivy generation with a recency prior.
    pub deep: bool,
}

/// Canonical agent slug for filter comparisons: accepted aliases collapse to
/// the stored discovery name; unknown strings pass through unchanged (they
/// simply match nothing, same as before).
pub fn canonical_agent_slug(raw: &str) -> String {
    aicx_parser::engine::AgentKind::parse(raw)
        .map(|kind| kind.as_str().to_owned())
        .unwrap_or_else(|| raw.to_owned())
}

impl SemanticSearchFilters {
    /// True iff at least one post-fetch filter is active.
    pub fn is_active(&self) -> bool {
        self.agent.is_some()
            || self.score_min.is_some()
            || self.date_lo.is_some()
            || self.date_hi.is_some()
            || self.hours_cutoff.is_some()
    }
}

fn supported_candidate_filter_active(filters: &SemanticSearchFilters) -> bool {
    filters.agent.is_some()
        || filters.date_lo.is_some()
        || filters.date_hi.is_some()
        || filters.hours_cutoff.is_some()
}

fn search_project_matches(stored: &str, project: &str) -> bool {
    let (org, repo) = stored.split_once('/').unwrap_or(("", stored));
    stored.eq_ignore_ascii_case(project)
        || crate::legacy_archive::project_filter_matches(org, repo, project)
}

fn load_search_activity(
    home: &Path,
    generation: &mut Option<SearchCoverageGeneration>,
    filters: Option<&SemanticSearchFilters>,
) -> Result<(), SemanticError> {
    if let Some(generation) = generation
        && filters
            .is_some_and(|f| f.date_lo.is_some() || f.date_hi.is_some() || f.hours_cutoff.is_some())
    {
        generation
            .load_activity(home)
            .map_err(|error| index_query_error(home, error))?;
    }
    Ok(())
}

fn published_candidate_matches(
    metadata: &serde_json::Value,
    filters: &SemanticSearchFilters,
    generation: Option<&SearchCoverageGeneration>,
) -> bool {
    let agent = metadata.get("agent").and_then(serde_json::Value::as_str);
    if let (Some(generation), Some(agent), Some(session)) = (
        generation,
        agent,
        metadata
            .get("session_id")
            .and_then(serde_json::Value::as_str),
    ) && let Some(span) = generation.activity(&format!("{agent}:{session}"))
    {
        return candidate_scope_matches(Some(agent), None, Some(span), filters);
    }
    semantic_candidate_metadata_matches(metadata, filters)
}

fn semantic_candidate_metadata_matches(
    metadata: &serde_json::Value,
    filters: &SemanticSearchFilters,
) -> bool {
    candidate_scope_matches(
        metadata.get("agent").and_then(serde_json::Value::as_str),
        metadata.get("date").and_then(serde_json::Value::as_str),
        None,
        filters,
    )
}

fn candidate_scope_matches(
    stored_agent: Option<&str>,
    stored_date: Option<&str>,
    span: Option<(&str, &str)>,
    filters: &SemanticSearchFilters,
) -> bool {
    if let Some(agent) = filters.agent.as_deref() {
        let canonical = canonical_agent_slug(agent);
        if stored_agent != Some(canonical.as_str()) {
            return false;
        }
    }

    let date_filter_active =
        filters.date_lo.is_some() || filters.date_hi.is_some() || filters.hours_cutoff.is_some();
    if !date_filter_active {
        return true;
    }
    // Closed UTC day intervals overlap iff neither ends before the other starts.
    let Some((first, last)) = span.or_else(|| stored_date.map(|day| (day, day))) else {
        return false;
    };
    // A catalog start after the publication bound leaves no covered days.
    if first > last {
        return false;
    }
    let normalize = |value: &str| value.replace('-', "");

    if filters.date_lo.is_some() || filters.date_hi.is_some() {
        filters
            .date_lo
            .as_deref()
            .is_none_or(|lo| normalize(last) >= normalize(lo))
            && filters
                .date_hi
                .as_deref()
                .is_none_or(|hi| normalize(first) <= normalize(hi))
    } else {
        filters
            .hours_cutoff
            .as_deref()
            .is_none_or(|cutoff| normalize(last) >= normalize(cutoff))
    }
}

/// Diagnostic emitted when filter pushdown examined the full bounded
/// pool but still failed to satisfy the user's `limit`. The presence of
/// this payload tells the caller "we ran out of candidates inside the
/// cap, not because the underlying corpus is empty." Surfaced to JSON +
/// stderr so operators can decide whether to widen filters or raise the
/// cap rather than misreading the partial set as "nothing exists."
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FilterPushdownDiagnostic {
    pub kind: &'static str,
    pub examined: usize,
    pub matched: usize,
    pub requested_limit: usize,
    pub examined_cap_ratio: usize,
}

/// Result of [`try_semantic_search_filtered`]. `outcome.results` carries
/// the FILTERED candidate set (NOT truncated to user `limit`) so the
/// caller can apply its own sort order before taking the final slice.
#[derive(Debug)]
pub struct FilteredSemanticOutcome {
    pub outcome: SemanticSearchOutcome,
    pub diagnostic: Option<FilterPushdownDiagnostic>,
}

/// Frozen, resolved request scope shared by the first pass and any refinement.
#[derive(Clone)]
pub struct PublishedSearch {
    pub home: std::path::PathBuf,
    pub projects: Vec<Option<String>>,
    pub limit: usize,
    pub kind: Option<&'static str>,
    pub frame: Option<FrameKind>,
    pub filters: SemanticSearchFilters,
    pub embedder_cached_unavailable: bool,
}

pub struct PublishedHits {
    coverage_scope: Option<PublishedSearch>,
    pub filtered: FilteredSemanticOutcome,
    pub dense_failure: Option<&'static str>,
    coverage_generation: Option<SearchCoverageGeneration>,
    query_embedding: Option<Vec<f32>>,
}

impl PublishedHits {
    /// Hand the exact served generation to the utterance lane.
    pub fn take_utterance_source(&mut self) -> UtteranceSource {
        UtteranceSource {
            generation: self.coverage_generation.take(),
            current: self
                .filtered
                .outcome
                .retrieval_status
                .as_ref()
                .is_some_and(|status| status.corpus_freshness == "current"),
            query_embedding: self.query_embedding.take(),
            dense_failure: self.dense_failure,
        }
    }

    pub fn search_coverage(&self, aicx_home: &Path) -> SearchCoverage {
        #[cfg(test)]
        {
            let hook = BEFORE_SEARCH_COVERAGE.lock().unwrap().remove(aicx_home);
            if let Some(hook) = hook {
                hook();
            }
        }
        let backend = self.filtered.outcome.backend_label;
        match &self.coverage_generation {
            Some(generation) => search_coverage_for_generation(
                aicx_home,
                generation,
                backend,
                self.coverage_scope.as_ref(),
            ),
            None => SearchCoverage::unbound(backend),
        }
    }

    pub fn used_semantic(&self) -> bool {
        !self
            .filtered
            .outcome
            .backend_label
            .starts_with(BACKEND_LEXICAL)
    }
}

impl PublishedSearch {
    // A missing session has no score or frame to filter. Only apply the
    // request predicates that can be established from the catalog.
    pub(crate) fn covers_entry(
        &self,
        entry: &crate::catalog::CatalogEntry,
        span: Option<(&str, &str)>,
    ) -> bool {
        candidate_scope_matches(
            Some(&entry.agent),
            entry.date.as_deref(),
            span,
            &self.filters,
        ) && (self.projects.is_empty()
            || self.projects.iter().any(|project| {
                project.as_deref().is_none_or(|filter| {
                    entry
                        .project
                        .as_deref()
                        .is_some_and(|stored| search_project_matches(stored, filter))
                })
            }))
    }

    pub(crate) fn covers_project(&self, stored: &str) -> bool {
        self.projects.is_empty()
            || self.projects.iter().any(|project| {
                project
                    .as_deref()
                    .is_none_or(|filter| search_project_matches(stored, filter))
            })
    }

    pub fn retrieve(&self, query: &str) -> Result<PublishedHits, SemanticError> {
        validate_search_frame_kind(self.frame)?;
        if query.trim().is_empty() || query.contains('\0') {
            return Err(SemanticError::InvalidQuery {
                reason: "empty query or embedded NUL".into(),
                recommendation: "provide a nonempty search phrase without NUL bytes".into(),
            });
        }
        let scopes = self
            .projects
            .iter()
            .map(Option::as_deref)
            .collect::<Vec<_>>();
        let retrieve = |filters: &SemanticSearchFilters| {
            let ServedCandidates {
                mut filtered,
                coverage_generation,
                query_embedding,
            } = search_filtered_with_generation(
                &self.home, query, self.limit, &scopes, self.frame, self.kind, filters,
            )?;
            // The distill axis is an indexed scalar, already enforced by retrieval.
            if let Some(kind) = self.kind.filter(|kind| *kind != "distill:decision") {
                filtered.outcome.results.retain(|hit| hit.kind == kind);
            }
            Ok::<_, SemanticError>(PublishedHits {
                coverage_scope: (supported_candidate_filter_active(filters)
                    || self.projects.iter().any(Option::is_some))
                .then(|| self.clone()),
                filtered,
                dense_failure: None,
                coverage_generation,
                query_embedding,
            })
        };
        // Explicit primary-index recovery works even when CURRENT is absent or
        // invalid. Normal hybrid requests still validate the lexical floor.
        if self.filters.legacy_dense {
            if self.embedder_cached_unavailable {
                return Err(SemanticError::EmbedderUnavailable {
                    reason: "embedding provider is in the failure cooldown".into(),
                    recommendation: "retry after the provider recovers".into(),
                });
            }
            return retrieve(&self.filters);
        }
        let lexical = SemanticSearchFilters {
            deep: false,
            legacy_dense: false,
            ..self.filters.clone()
        };
        // Capture a validated, usable floor before attempting any optional
        // model work. A failed enhancement must not require another read of a
        // generation that might have changed in the meantime.
        let mut base = retrieve(&lexical)?;
        if !self.filters.deep {
            return Ok(base);
        }
        let failure = if self.embedder_cached_unavailable {
            "embedder_negative_cache"
        } else {
            match retrieve(&self.filters) {
                Ok(mut hybrid) => {
                    // Semantic retrieval augments the validated lexical pool;
                    // it must not hide a strong Tantivy answer from reranking.
                    merge_lexical_candidates(
                        query,
                        &base.filtered.outcome.results,
                        &mut hybrid.filtered.outcome.results,
                    );
                    // The lexical floor and dense pass can observe different
                    // generations during publication. Their merged results
                    // cannot inherit either generation's coverage in that case.
                    if hybrid.coverage_generation != base.coverage_generation {
                        hybrid.coverage_generation = None;
                    }
                    return Ok(hybrid);
                }
                Err(err) => err.kind(),
            }
        };
        base.dense_failure = Some(failure);
        Ok(base)
    }
}

fn merge_lexical_candidates(query: &str, lexical: &[FuzzyResult], hybrid: &mut Vec<FuzzyResult>) {
    let capacity = hybrid.len().max(lexical.len());
    for candidate in lexical {
        let existing =
            hybrid
                .iter_mut()
                .find(|fused| match (&fused.session_id, &candidate.session_id) {
                    (Some(a), Some(b)) if !a.is_empty() && !b.is_empty() => {
                        a == b && fused.project == candidate.project
                    }
                    _ => fused.path == candidate.path && fused.project == candidate.project,
                });
        if let Some(fused) = existing {
            if fused.matched_lines.is_empty() && !candidate.matched_lines.is_empty() {
                fused.matched_lines.clone_from(&candidate.matched_lines);
            }
            // The fused row keeps its semantic passages and its hybrid label.
            // The lexical tier still has to travel with the session, or a
            // project-only lexical hit sorts above this project-and-body one.
            // A benchmark demotion often exists only as negative density.
            // Copying the tier without that demotion promotes the session again.
            let demoted = candidate.lexical_echo_only || candidate.density.is_sign_negative();
            if demoted {
                fused.lexical_echo_only = true;
                if !fused.density.is_sign_negative() {
                    fused.density = -fused.density.abs();
                }
                fused.retrieved_project_tier = Some(0);
            } else if let Some(tier) = candidate.retrieved_project_tier.filter(|tier| *tier > 0) {
                let current = fused.retrieved_project_tier.unwrap_or(0);
                if tier > current {
                    fused.retrieved_project_tier = Some(tier);
                }
            }
        } else {
            hybrid.push(candidate.clone());
        }
    }
    hybrid.sort_by(|a, b| {
        cmp_public_project_tier(query, a, b)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| b.date.cmp(&a.date))
    });
    *hybrid = dedupe_semantic_results(std::mem::take(hybrid));
    hybrid.truncate(capacity);
}

/// Merge an optional `filter_pushdown` diagnostic into a JSON payload
/// rendered by `rank::render_search_json_with_oracle` (or any
/// equivalent caller). Additive shape: callers that ignore the field
/// see the canonical search response untouched.
///
/// Shared between `aicx search` (CLI, `src/main.rs`) and `aicx_search`
/// (MCP, `src/mcp.rs`) so both surfaces emit byte-identical diagnostic
/// JSON.
pub fn inject_filter_pushdown_diagnostic(
    rendered: &str,
    diagnostic: Option<&FilterPushdownDiagnostic>,
) -> Result<String, serde_json::Error> {
    let Some(diag) = diagnostic else {
        return Ok(rendered.to_string());
    };
    let mut value: serde_json::Value = serde_json::from_str(rendered)?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert("filter_pushdown".to_string(), serde_json::to_value(diag)?);
    }
    serde_json::to_string(&value)
}

/// Bounded examined-pool ratio. The retrieval wrapper fetches at most
/// `max(user_limit * RATIO, MIN)` candidates from the hybrid index, then
/// applies post-filters across that pool. Anything beyond the cap is
/// considered "underlying pool exhausted" relative to this query, even
/// if the corpus has more chunks — the bound exists so a very tight
/// filter cannot pin the embedder / index against a multi-million-chunk
/// store.
pub const FILTER_EXAMINED_CAP_RATIO: usize = 10;
/// Floor for the examined pool size so tiny user limits (e.g. `--limit 1`)
/// still have enough material for filter pushdown to be meaningful.
pub const FILTER_EXAMINED_CAP_MIN: usize = 50;

fn default_search_quality_active(frame_kind_filter: Option<FrameKind>) -> bool {
    frame_kind_filter.is_none()
}

fn semantic_fetch_limit(
    user_limit: usize,
    frame_kind_filter: Option<FrameKind>,
    post_filters: &SemanticSearchFilters,
) -> usize {
    if post_filters.is_active() || default_search_quality_active(frame_kind_filter) {
        user_limit
            .saturating_mul(FILTER_EXAMINED_CAP_RATIO)
            .max(FILTER_EXAMINED_CAP_MIN)
    } else {
        user_limit.max(1)
    }
}

/// Filter-aware semantic retrieval. Wraps [`try_semantic_search`] with a
/// bounded examined-pool fetch + canonical post-filter application so
/// CLI (`aicx search`) and MCP (`aicx_search`) share one truth for the
/// pushdown shape. Returns up to `examined_cap` filtered candidates,
/// already restricted to the filter window; the caller is responsible
/// for the final sort + `take(user_limit)`.
///
/// When filters are active and the wrapper exhausted the cap without
/// satisfying `user_limit`, the diagnostic flags `filter_yielded_partial`
/// so the caller can surface the situation to operators instead of
/// rendering a misleading silent empty.
pub fn try_semantic_search_filtered(
    aicx_home: &Path,
    query: &str,
    user_limit: usize,
    project_filters: &[Option<&str>],
    frame_kind_filter: Option<FrameKind>,
    kind_filter: Option<&str>,
    post_filters: &SemanticSearchFilters,
) -> std::result::Result<FilteredSemanticOutcome, SemanticError> {
    search_filtered_with_generation(
        aicx_home,
        query,
        user_limit,
        project_filters,
        frame_kind_filter,
        kind_filter,
        post_filters,
    )
    .map(|served| served.filtered)
}

struct ServedCandidates {
    filtered: FilteredSemanticOutcome,
    coverage_generation: Option<SearchCoverageGeneration>,
    query_embedding: Option<Vec<f32>>,
}

fn search_filtered_with_generation(
    aicx_home: &Path,
    query: &str,
    user_limit: usize,
    project_filters: &[Option<&str>],
    frame_kind_filter: Option<FrameKind>,
    kind_filter: Option<&str>,
    post_filters: &SemanticSearchFilters,
) -> Result<ServedCandidates, SemanticError> {
    let fetch_limit = semantic_fetch_limit(user_limit, frame_kind_filter, post_filters);

    let SearchCandidates {
        outcome,
        boundary: candidate_boundary,
        coverage_generation,
        query_embedding,
    } = try_semantic_search_with_boundary(
        aicx_home,
        query,
        fetch_limit,
        project_filters,
        frame_kind_filter,
        kind_filter,
        Some(post_filters),
    )?;

    let SemanticSearchOutcome {
        results,
        scanned,
        backend_label,
        model_id,
        retrieval_status,
    } = outcome;

    let examined = results.len();
    let quality_filtered = apply_default_semantic_quality(results, query, frame_kind_filter);
    // Both candidate paths already checked activity. Reapplying date bounds
    // to the single display date would discard overlapping sessions.
    let filtered = apply_semantic_post_filters(
        quality_filtered,
        &SemanticSearchFilters {
            score_min: post_filters.score_min,
            ..Default::default()
        },
    );
    let matched = filtered.len();
    let diagnostic = partial_pushdown_diagnostic(
        post_filters.is_active() || default_search_quality_active(frame_kind_filter),
        examined,
        matched,
        user_limit,
        fetch_limit,
    )
    .or_else(|| {
        candidate_boundary
            .saturated
            .then_some(FilterPushdownDiagnostic {
                kind: "filter_yielded_partial",
                examined: candidate_boundary.examined,
                matched,
                requested_limit: user_limit,
                examined_cap_ratio: FILTER_EXAMINED_CAP_RATIO,
            })
    });

    let filtered = FilteredSemanticOutcome {
        outcome: SemanticSearchOutcome {
            results: filtered,
            scanned,
            backend_label,
            model_id,
            retrieval_status,
        },
        diagnostic,
    };
    Ok(ServedCandidates {
        filtered,
        coverage_generation,
        query_embedding,
    })
}

fn apply_default_semantic_quality(
    mut results: Vec<FuzzyResult>,
    query: &str,
    frame_kind_filter: Option<FrameKind>,
) -> Vec<FuzzyResult> {
    if frame_kind_filter.is_none() {
        results.retain(default_visible_frame);
    }

    for result in &mut results {
        result.score = semantic_quality_score(query, result);
    }
    results.sort_by(|a, b| {
        cmp_public_project_tier(query, a, b)
            .then_with(|| b.score.cmp(&a.score))
            .then_with(|| b.density.total_cmp(&a.density))
            .then_with(|| b.date.cmp(&a.date))
    });
    dedupe_semantic_results(results)
}

fn default_visible_frame(result: &FuzzyResult) -> bool {
    match result.frame_kind.as_deref().and_then(FrameKind::parse) {
        Some(FrameKind::UserMsg | FrameKind::AgentReply) | None => true,
        Some(FrameKind::InternalThought | FrameKind::ToolCall | FrameKind::SystemNote) => false,
    }
}

pub(crate) fn project_query_overlap(query: &str, result: &FuzzyResult) -> usize {
    let query = normalize_query(query);
    let query_terms: std::collections::HashSet<_> = query
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| term.chars().count() >= 3)
        .collect();
    let project = normalize_query(&result.project);
    let project_terms: std::collections::HashSet<_> = project
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|term| term.chars().count() >= 3)
        .collect();
    query_terms.intersection(&project_terms).count()
}

fn semantic_quality_score(query: &str, result: &FuzzyResult) -> u8 {
    let lexical = result.label.starts_with("lexical_tantivy");
    // Reserve half the working range for evidence in the matched context.
    // The final lexical score is then calibrated into non-overlapping signal
    // bands so narration cannot outrank a subject-bearing decision by being
    // newer or repeating the query more often.
    let mut score = if lexical {
        ((result.score as i32 * 50 + 72) / 145) as i16
    } else {
        (i16::from(result.score) * 55 + 50) / 100
    };
    score += match result.frame_kind.as_deref().and_then(FrameKind::parse) {
        Some(FrameKind::UserMsg) => 6,
        Some(FrameKind::AgentReply) => 5,
        None => 1,
        Some(FrameKind::InternalThought | FrameKind::ToolCall | FrameKind::SystemNote) => -20,
    };

    let project_overlap = project_query_overlap(query, result);
    score += if lexical {
        (project_overlap * 16).min(32) as i16
    } else {
        (project_overlap * 5).min(10) as i16
    };
    let normalized_query = normalize_query(query);
    let query_terms: Vec<&str> = normalized_query
        .split_whitespace()
        .filter(|term| term.len() >= 3)
        .collect();
    let mut full_query_coverage = false;
    let mut matched_terms_count = 0usize;
    let haystack = semantic_result_haystack(result);
    let anchors = query_anchors(&normalized_query);
    if !normalized_query.is_empty() && haystack.contains(&normalized_query) {
        let literal_passage = !lexical
            && result
                .matched_lines
                .iter()
                .any(|line| normalize_query(line).contains(&normalized_query));
        score += if literal_passage { 27 } else { 12 };
    }
    let anchor_delta = anchor_quality_delta(&anchors, &haystack);
    let answer_delta = informative_agent_reply_delta(result, &anchors, &haystack);
    score += if lexical {
        anchor_delta.clamp(-20, 24)
    } else {
        anchor_delta
    };
    score += if lexical {
        answer_delta.min(12)
    } else {
        answer_delta
    };
    if !query_terms.is_empty() {
        let matched_terms = query_terms
            .iter()
            .filter(|term| {
                haystack.contains(**term)
                    || (lexical
                        && term.chars().count() >= 5
                        && haystack.contains(&term.chars().take(5).collect::<String>()))
            })
            .count();
        matched_terms_count = matched_terms;
        full_query_coverage = matched_terms >= 2 && matched_terms == query_terms.len();
        score += (matched_terms.saturating_mul(3).min(12)) as i16;
        if lexical && matched_terms >= 2 {
            score += 10 + ((matched_terms - 2).min(2) as i16 * 4);
        }
        if matched_terms == 0 {
            score -= 15;
        }
    }
    if lexical && matched_answer_section(result) {
        score += 10;
    }
    if lexical && result.density.is_sign_negative() {
        score -= 60;
    }
    if low_signal_semantic_result(result) {
        score -= 8;
    }

    let score = score.clamp(0, if lexical { 95 } else { 100 }) as u8;
    if !lexical {
        return score;
    }

    let evidence_class = lexical_result_evidence_class(query, result);
    let (floor, ceiling) = match evidence_class {
        LexicalEvidenceClass::Noise => (0, 19),
        LexicalEvidenceClass::Substantive => (20, 59),
        LexicalEvidenceClass::SubjectDecision => (60, 84),
        LexicalEvidenceClass::ExplicitInvariant => (85, 95),
    };
    let calibrated = floor + ((u16::from(score) * u16::from(ceiling - floor)) / 95) as u8;
    // `--score` is also a relevance filter. A historical quote that covers
    // every meaningful query term must be able to pass the
    // `--score 70` threshold without being mislabeled as a decision.
    if evidence_class == LexicalEvidenceClass::Substantive && full_query_coverage {
        calibrated.max(70)
    } else if evidence_class == LexicalEvidenceClass::Substantive
        && matched_terms_count >= 2
        && answer_delta >= 8
    {
        // An agent reply that actually explains the subject (causal answer
        // markers, real length) must be able to clear the
        // `--score 60` threshold even without a decision marker — otherwise
        // any shouted header outranks the best genuine answer forever. The
        // floor sits at 65, not 60, to clear that threshold with margin
        // while staying below the full-coverage floor of 70 above.
        calibrated.max(65)
    } else {
        calibrated
    }
}

fn matched_answer_section(result: &FuzzyResult) -> bool {
    let text = normalize_query(&result.matched_lines.join(" "));
    [
        "# raport",
        "docelowy model",
        "werdykt",
        "what landed",
        "what changed",
        "root cause",
        "diagnoza",
        "conclusion",
    ]
    .iter()
    .any(|marker| text.contains(marker))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QueryAnchor {
    token: String,
    parts: Vec<String>,
    strong: bool,
}

fn query_anchors(normalized_query: &str) -> Vec<QueryAnchor> {
    let mut seen = HashSet::new();
    let mut anchors = Vec::new();

    for raw_token in normalized_query.split_whitespace() {
        let token = raw_token
            .trim_matches(|ch: char| !is_anchor_char(ch))
            .to_string();
        if token.len() < 3 || !seen.insert(token.clone()) {
            continue;
        }

        let parts = split_anchor_parts(&token);
        let has_separator = token.chars().any(is_anchor_separator);
        let has_digit = token.chars().any(|ch| ch.is_ascii_digit());
        let strong = token.len() >= 5 && ((has_separator && parts.len() >= 2) || has_digit);

        anchors.push(QueryAnchor {
            token,
            parts,
            strong,
        });
    }

    anchors
}

fn is_anchor_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '/' | ':' | '.')
}

fn is_anchor_separator(ch: char) -> bool {
    matches!(ch, '-' | '_' | '/' | ':' | '.')
}

fn split_anchor_parts(token: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    token
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|part| part.len() >= 3)
        .filter_map(|part| {
            let part = part.to_string();
            seen.insert(part.clone()).then_some(part)
        })
        .collect()
}

fn anchor_quality_delta(anchors: &[QueryAnchor], haystack: &str) -> i16 {
    let strong_anchors: Vec<&QueryAnchor> = anchors.iter().filter(|anchor| anchor.strong).collect();
    if strong_anchors.is_empty() {
        return 0;
    }

    let mut exact_matches = 0usize;
    let mut full_part_matches = 0usize;
    let mut matched_parts = HashSet::new();

    for anchor in strong_anchors {
        if haystack.contains(&anchor.token) {
            exact_matches += 1;
        }

        let matched_count = anchor
            .parts
            .iter()
            .filter(|part| {
                let matched = haystack.contains(part.as_str());
                if matched {
                    matched_parts.insert((*part).clone());
                }
                matched
            })
            .count();

        if anchor.parts.len() >= 2 && matched_count == anchor.parts.len() {
            full_part_matches += 1;
        }
    }

    let mut delta = 0i16;
    delta += (exact_matches.saturating_mul(28).min(56)) as i16;
    delta += (full_part_matches.saturating_mul(18).min(36)) as i16;
    delta += (matched_parts.len().saturating_mul(4).min(16)) as i16;

    if exact_matches == 0 && full_part_matches == 0 {
        if matched_parts.is_empty() {
            delta -= 30;
        } else {
            delta -= 8;
        }
    }

    delta
}

fn informative_agent_reply_delta(
    result: &FuzzyResult,
    anchors: &[QueryAnchor],
    haystack: &str,
) -> i16 {
    if result.frame_kind.as_deref().and_then(FrameKind::parse) != Some(FrameKind::AgentReply) {
        return 0;
    }
    if !has_strong_anchor_evidence(anchors, haystack) {
        return 0;
    }

    let text = normalize_query(&result.matched_lines.join(" "));
    let word_count = text
        .split_whitespace()
        .filter(|word| word.chars().filter(|ch| ch.is_ascii_alphabetic()).count() >= 3)
        .count();
    if word_count < 10 {
        return 0;
    }

    let answer_markers = [
        "to jest to",
        "chodzi o",
        "dlatego",
        "poniewaz",
        "przyczyna",
        "diagnoza",
        "wniosek",
        "incydent",
        "root cause",
        "because",
        "reason",
        "summary",
        "diagnosis",
        "conclusion",
    ];
    if answer_markers.iter().any(|marker| text.contains(marker)) {
        22
    } else if word_count >= 22 {
        8
    } else {
        0
    }
}

fn has_strong_anchor_evidence(anchors: &[QueryAnchor], haystack: &str) -> bool {
    anchors.iter().any(|anchor| {
        anchor.strong
            && (haystack.contains(&anchor.token)
                || (anchor.parts.len() >= 2
                    && anchor
                        .parts
                        .iter()
                        .all(|part| haystack.contains(part.as_str()))))
    })
}

fn semantic_result_haystack(result: &FuzzyResult) -> String {
    normalize_query(&format!(
        "{} {} {} {} {} {} {}",
        result.project,
        result.kind,
        result.frame_kind.as_deref().unwrap_or_default(),
        result.agent,
        result.date,
        result.path,
        result.matched_lines.join(" ")
    ))
}

fn low_signal_semantic_result(result: &FuzzyResult) -> bool {
    let joined = result.matched_lines.join(" ");
    let normalized = normalize_query(&joined);
    if normalized.trim().is_empty() {
        return true;
    }
    let noisy_needles = [
        "last_token_usage",
        "input_tokens",
        "reasoning_output_tokens",
        "model_context_window",
        "toolu_",
        "web_search",
        "open_page",
        "no matching deferred tools found",
        "type thought",
        "type thread started",
        "type turn started",
        "type item started",
        "type item completed",
        "skill descriptions were shortened",
    ];
    if noisy_needles
        .iter()
        .any(|needle| normalized.contains(needle))
    {
        return true;
    }
    // Raw vibecrafted token streams often survive as short JSON lines.
    if result
        .matched_lines
        .iter()
        .filter(|line| is_thought_token_or_event_noise_line(line))
        .count()
        * 2
        >= result.matched_lines.len().max(1)
    {
        return true;
    }
    let content_chars = normalized
        .chars()
        .filter(|ch| ch.is_ascii_alphabetic())
        .count();
    content_chars < 8
}

fn dedupe_semantic_results(results: Vec<FuzzyResult>) -> Vec<FuzzyResult> {
    let mut seen_sessions = HashSet::new();
    let mut seen_snippets = HashSet::new();
    let mut deduped = Vec::with_capacity(results.len());
    for result in results {
        let session_duplicate = result
            .session_id
            .as_deref()
            .filter(|session_id| !session_id.is_empty())
            .is_some_and(|session_id| {
                !seen_sessions.insert(format!(
                    "{}|{}|{}",
                    result.project,
                    result.frame_kind.as_deref().unwrap_or("-"),
                    session_id
                ))
            });
        let snippet_key = normalize_query(&result.matched_lines.join("\n"));
        // A generated project label is identical for every session in that
        // project. Snippet dedupe would collapse them into one hit. Session
        // identity still collapses real duplicates.
        let snippet_duplicate = !is_generated_project_match_snippet(&result)
            && snippet_key.len() >= 24
            && !seen_snippets.insert(format!(
                "{}|{}|{}",
                result.project,
                result.frame_kind.as_deref().unwrap_or("-"),
                snippet_key
            ));
        if session_duplicate || snippet_duplicate {
            continue;
        }
        deduped.push(result);
    }
    deduped
}

/// Pure helper for the post-fetch filter pass. Kept `pub(crate)` so unit
/// tests can drive it without spinning up the embedder + hybrid index.
pub(crate) fn apply_semantic_post_filters(
    mut results: Vec<FuzzyResult>,
    filters: &SemanticSearchFilters,
) -> Vec<FuzzyResult> {
    if let Some(min) = filters.score_min {
        results.retain(|r| r.score >= min);
    }
    if let Some(ref agent) = filters.agent {
        // Aliases ("cursor-agent", "gemini-antigravity") must match canonical
        // stored slugs; raw equality made alias filters silently empty.
        let want = canonical_agent_slug(agent);
        results.retain(|r| r.agent == want);
    }
    if filters.date_lo.is_some() || filters.date_hi.is_some() {
        let lo = filters.date_lo.as_deref();
        let hi = filters.date_hi.as_deref();
        results.retain(|r| {
            lo.is_none_or(|lo| r.date.as_str() >= lo) && hi.is_none_or(|hi| r.date.as_str() <= hi)
        });
    } else if let Some(ref cutoff) = filters.hours_cutoff {
        let cutoff = cutoff.as_str();
        results.retain(|r| r.date.as_str() >= cutoff);
    }
    results
}

/// Decide whether to emit a `filter_yielded_partial` diagnostic. Encoded
/// as a standalone helper so the decision rule is unit-testable without
/// reaching into the retrieval primitive.
pub(crate) fn partial_pushdown_diagnostic(
    filters_active: bool,
    examined: usize,
    matched: usize,
    user_limit: usize,
    fetch_limit: usize,
) -> Option<FilterPushdownDiagnostic> {
    if !filters_active {
        return None;
    }
    if matched >= user_limit {
        return None;
    }
    // We only flag "partial under cap" when the wrapper fetched the full
    // examined cap without satisfying the limit. A short pool (examined
    // < fetch_limit) means the index itself ran out of candidates, which
    // is a corpus-side signal — not a pushdown-cap signal.
    if examined < fetch_limit {
        return None;
    }
    Some(FilterPushdownDiagnostic {
        kind: "filter_yielded_partial",
        examined,
        matched,
        requested_limit: user_limit,
        examined_cap_ratio: FILTER_EXAMINED_CAP_RATIO,
    })
}

/// Compose the canonical `oracle_status` line emitted to stderr after a
/// search call. Health (prefix, index, fallback, scope safety) derives ONLY
/// from the typed [`RetrievalOutcome`]; the backend label contributes the
/// display name and the global-scope display token, never the health.
pub fn render_semantic_status_line(
    backend_label: &str,
    model_id: Option<&str>,
    retrieval: &RetrievalOutcome,
    retrieval_status: Option<&HybridRetrievalStatus>,
) -> String {
    let manifest = retrieval_status
        .map(|status| {
            format!(
                " manifest_generation={} source_chunks={} dense_count={} dense_kind={} lexical_doc_count={} fusion={} corpus_freshness={} freshness_reason={}",
                status.generation_id,
                status.source_chunk_count,
                status.dense_count,
                status.dense_kind,
                status.lexical_doc_count,
                status.fusion_algorithm,
                status.corpus_freshness, status.freshness_reason
            )
        })
        .unwrap_or_default();
    let (prefix, completeness_label) = match retrieval.completeness {
        RetrievalCompleteness::Complete => ("", "complete"),
        RetrievalCompleteness::Partial => ("[partial] ", "partial"),
        RetrievalCompleteness::Degraded => ("[degraded] ", "degraded"),
        RetrievalCompleteness::Unknown => ("[unknown] ", "unknown"),
    };
    let index_label = match retrieval.executed_path {
        ExecutedPath::HybridFusion => "hybrid",
        ExecutedPath::DenseOnly => "dense_only",
        ExecutedPath::LexicalOnly => "none",
        ExecutedPath::None => "unknown",
    };
    // First token of the fallback reason keeps the line greppable
    // (`hybrid_unavailable`, `execution_evidence_missing`, error kinds).
    let fallback_label = match (&retrieval.fallback_reason, retrieval.requested_mode) {
        (Some(reason), _) => reason
            .split(':')
            .next()
            .unwrap_or("unspecified")
            .to_string(),
        (None, RequestedMode::Lexical) => "operator_requested".to_string(),
        (None, _) => "none".to_string(),
    };
    let scope_safe = matches!(
        retrieval.executed_path,
        ExecutedPath::HybridFusion | ExecutedPath::DenseOnly
    ) && !retrieval.stale_evidence;
    let chunk_noun = if retrieval.executed_path == ExecutedPath::LexicalOnly {
        "scanned"
    } else {
        "candidate"
    };
    let model = model_id
        .map(|model_id| format!(" model={model_id}"))
        .unwrap_or_default();
    let scope_label = if backend_label.ends_with("_global_scoped") {
        " scope=global_project_filter"
    } else {
        ""
    };
    format!(
        "{}{} result(s) from {} {} chunks. oracle_status: backend={} index={} fallback={} completeness={}{} loctree_scope_safe={}{}{}",
        prefix,
        retrieval.matched_count,
        retrieval.examined_count,
        chunk_noun,
        backend_label,
        index_label,
        fallback_label,
        completeness_label,
        model,
        scope_safe,
        scope_label,
        manifest
    )
}

/// The one bootstrap sentence when this outcome is lexical because semantic
/// search was configured and CURRENT has no dense data. `None` for every
/// other fallback, including an explicit lexical request.
pub fn semantic_index_hint(retrieval: &RetrievalOutcome) -> Option<&'static str> {
    let token = retrieval
        .fallback_reason
        .as_deref()?
        .split(':')
        .next()?
        .trim();
    if token == "semantic_not_built" {
        Some(SEMANTIC_INDEX_HINT)
    } else {
        None
    }
}

/// Insert [`SEMANTIC_INDEX_HINT`] once. Payloads that already carry the field,
/// and outcomes that are not `semantic_not_built`, are unchanged.
pub fn attach_semantic_index_hint(
    payload: String,
    retrieval: &RetrievalOutcome,
) -> anyhow::Result<String> {
    let Some(hint) = semantic_index_hint(retrieval) else {
        return Ok(payload);
    };
    let mut value: serde_json::Value = serde_json::from_str(&payload).map_err(|e| {
        anyhow::anyhow!("parse rendered search payload for semantic_index_hint: {e}")
    })?;
    if let Some(obj) = value.as_object_mut()
        && !obj.contains_key("semantic_index_hint")
    {
        obj.insert(
            "semantic_index_hint".to_string(),
            serde_json::Value::String(hint.to_string()),
        );
    }
    serde_json::to_string(&value)
        .map_err(|e| anyhow::anyhow!("serialize search payload with semantic_index_hint: {e}"))
}

/// Bounded fetch limit for fuzzy retrieval. When post-filters are active we
/// over-fetch up to `FILTER_EXAMINED_CAP_RATIO`× the requested limit (floored
/// at `FILTER_EXAMINED_CAP_MIN`) so inside-window matches that sit below the
/// raw top-N still surface instead of being lost to a silent-empty result.
pub fn fuzzy_fetch_limit(user_limit: usize, filters_active: bool) -> usize {
    if filters_active {
        user_limit
            .saturating_mul(FILTER_EXAMINED_CAP_RATIO)
            .max(FILTER_EXAMINED_CAP_MIN)
    } else {
        user_limit
    }
}

/// Apply the shared score/agent/date/hours post-filters to a fuzzy result set
/// in place. Date bounds win over the `--hours` cutoff to match legacy
/// precedence.
fn apply_fuzzy_post_filters(
    results: &mut Vec<crate::rank::FuzzyResult>,
    post_filters: &SemanticSearchFilters,
) {
    if let Some(min_score) = post_filters.score_min {
        results.retain(|r| r.score >= min_score);
    }
    if let Some(ref agent_filter) = post_filters.agent {
        let want = canonical_agent_slug(agent_filter);
        results.retain(|r| r.agent == want);
    }
    if post_filters.date_lo.is_some() || post_filters.date_hi.is_some() {
        let lo = post_filters.date_lo.as_deref();
        let hi = post_filters.date_hi.as_deref();
        results.retain(|r| {
            lo.is_none_or(|lo| r.date.as_str() >= lo) && hi.is_none_or(|hi| r.date.as_str() <= hi)
        });
    } else if let Some(ref cutoff) = post_filters.hours_cutoff {
        let cutoff = cutoff.as_str();
        results.retain(|r| r.date.as_str() >= cutoff);
    }
}

/// Shared fuzzy retrieval + post-filter primitive. Both the CLI `aicx search`
/// fallback and the MCP `aicx_search` fallback route through this so the two
/// surfaces cannot drift in *what* they retrieve and filter. Fetches a bounded
/// pool then applies the post-filters; ordering/truncation is the caller's job
/// via [`finalize_fuzzy_results`].
pub fn fuzzy_search_with_post_filters(
    aicx_home: &Path,
    query: &str,
    limit: usize,
    project_scopes: &[Option<&str>],
    frame_kind: Option<FrameKind>,
    post_filters: &SemanticSearchFilters,
) -> anyhow::Result<(Vec<crate::rank::FuzzyResult>, usize)> {
    let (results, scanned, _) = fuzzy_search_with_coverage(
        aicx_home,
        query,
        limit,
        project_scopes,
        frame_kind,
        post_filters,
    )?;
    Ok((results, scanned))
}

pub fn fuzzy_search_with_coverage(
    aicx_home: &Path,
    query: &str,
    limit: usize,
    project_scopes: &[Option<&str>],
    frame_kind: Option<FrameKind>,
    post_filters: &SemanticSearchFilters,
) -> anyhow::Result<(
    Vec<crate::rank::FuzzyResult>,
    usize,
    Option<FilterPushdownDiagnostic>,
)> {
    let fetch_limit = fuzzy_fetch_limit(limit, post_filters.is_active());
    let (mut results, scanned) =
        crate::rank::fuzzy_search_store(aicx_home, query, fetch_limit, project_scopes, frame_kind)?;
    let examined = results.len();
    apply_fuzzy_post_filters(&mut results, post_filters);
    let diagnostic = partial_pushdown_diagnostic(
        post_filters.is_active(),
        examined,
        results.len(),
        limit,
        fetch_limit,
    );
    // When no hybrid index exists, prefer recent literal matches so that
    // duplicated old records cannot crowd out new material.
    apply_recency_prior(&mut results);
    results.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.date.cmp(&a.date)));
    Ok((results, scanned, diagnostic))
}

/// Shared "finalize" step for fuzzy/semantic result sets: optional kind retain,
/// then sort, then truncate to `limit`. Both CLI and MCP search call this so
/// ordering and limit semantics stay byte-identical across surfaces. `sort`
/// accepts `"newest"` / `"oldest"` / `"score"`. `None` falls back to descending
/// score; any unknown token falls back to `"newest"` (timestamp/date
/// descending), matching the unit test below.
///
/// Default and `"score"` order keep a lexical project tier ahead of score.
/// `"newest"` and `"oldest"` stay chronological: the operator asked for time.
pub fn finalize_fuzzy_results(
    query: &str,
    mut results: Vec<crate::rank::FuzzyResult>,
    kind_filter: Option<&str>,
    sort: Option<&str>,
    limit: usize,
) -> Vec<crate::rank::FuzzyResult> {
    if let Some(kind_filter) = kind_filter {
        results.retain(|r| r.kind == kind_filter);
    }
    match sort {
        Some(sort_order) => results.sort_by(|a, b| {
            let t_a = a.timestamp.as_deref().unwrap_or(a.date.as_str());
            let t_b = b.timestamp.as_deref().unwrap_or(b.date.as_str());
            match sort_order {
                "newest" => t_b.cmp(t_a),
                "oldest" => t_a.cmp(t_b),
                "score" => cmp_public_project_tier(query, a, b)
                    .then_with(|| b.score.cmp(&a.score))
                    .then(t_b.cmp(t_a)),
                _ => t_b.cmp(t_a),
            }
        }),
        // Default: project tier, then score, then recency. Fuzzy fallback
        // labels are not lexical, so they still sort by score and date.
        None => results.sort_by(|a, b| {
            let t_a = a.timestamp.as_deref().unwrap_or(a.date.as_str());
            let t_b = b.timestamp.as_deref().unwrap_or(b.date.as_str());
            cmp_public_project_tier(query, a, b)
                .then_with(|| b.score.cmp(&a.score))
                .then_with(|| t_b.cmp(t_a))
        }),
    }
    results.into_iter().take(limit).collect()
}

/// Attach the committed snapshot size and its independent freshness observation.
pub fn inject_index_snapshot_hint(
    rendered: &str,
    source_chunks: usize,
    freshness: &str,
) -> anyhow::Result<String> {
    inject_index_snapshot_observation(rendered, source_chunks, freshness, None)
}

pub fn attach_index_snapshot(
    payload: String,
    status: Option<&HybridRetrievalStatus>,
) -> anyhow::Result<String> {
    match status {
        Some(status) => inject_index_snapshot_observation(
            &payload,
            status.source_chunk_count,
            &status.corpus_freshness,
            Some(status.freshness_reason),
        ),
        None => Ok(payload),
    }
}

fn inject_index_snapshot_observation(
    rendered: &str,
    source_chunks: usize,
    freshness: &str,
    reason: Option<&str>,
) -> anyhow::Result<String> {
    let mut value: serde_json::Value = serde_json::from_str(rendered).map_err(|e| {
        anyhow::anyhow!("parse rendered search payload for index_snapshot hint: {e}")
    })?;
    if let Some(obj) = value.as_object_mut() {
        obj.insert(
            "index_snapshot".to_string(),
            serde_json::json!({
                "source_chunks": source_chunks,
                "freshness_verified": freshness == "current",
                "freshness": freshness,
                "freshness_reason": reason,
                "note": "Results reflect the published index. Run `aicx index status` for pending catalog sessions.",
            }),
        );
    }
    serde_json::to_string(&value)
        .map_err(|e| anyhow::anyhow!("serialize search payload with index_snapshot hint: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn fuzzy(score: u8, kind: &str, date: &str, ts: Option<&str>) -> crate::rank::FuzzyResult {
        crate::rank::FuzzyResult {
            file: "f".to_string(),
            path: "p".to_string(),
            project: "proj".to_string(),
            kind: kind.to_string(),
            frame_kind: None,
            agent: "claude".to_string(),
            date: date.to_string(),
            timestamp: ts.map(|s| s.to_string()),
            score,
            label: "l".to_string(),
            density: 0.0,
            matched_lines: Vec::new(),
            session_id: None,
            cwd: None,
            retrieved_project_tier: None,
            lexical_echo_only: false,
        }
    }

    #[test]
    fn dedupe_collapses_seven_physical_copies() {
        let copies = (0..7)
            .map(|index| {
                let mut result = fuzzy(100 - index, "conversations", "2026-07-27", None);
                result.path = format!("/extracts/copy-{index}.md");
                result.file.clone_from(&result.path);
                result.label = format!("copy-{index}");
                result.frame_kind = Some("conversation".to_string());
                result.session_id = Some(format!("physical-session-{index}"));
                result.matched_lines = vec![
                    "Test modelu na jeziorze potwierdził, że łodka RC pokonuje trasę pod wiatr."
                        .to_string(),
                ];
                result
            })
            .collect();

        let deduped = dedupe_semantic_results(copies);

        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].label, "copy-0", "best-ranked copy must win");
    }

    #[test]
    fn dedupe_keeps_distinct_sessions_that_share_a_project_match_label() {
        let mut first = fuzzy(40, "conversations", "2026-08-01", None);
        first.project = "zaglowka".to_string();
        first.frame_kind = Some("conversation".to_string());
        first.session_id = Some("session-a".to_string());
        first.path = "/extracts/a.md".to_string();
        first.file.clone_from(&first.path);
        first.matched_lines = vec!["project match: zaglowka".to_string()];
        let mut second = first.clone();
        second.session_id = Some("session-b".to_string());
        second.path = "/extracts/b.md".to_string();
        second.file.clone_from(&second.path);
        second.score = 30;
        let mut same_session = first.clone();
        same_session.path = "/extracts/a-copy.md".to_string();
        same_session.file.clone_from(&same_session.path);
        same_session.score = 10;

        let deduped = dedupe_semantic_results(vec![first, second, same_session]);

        assert_eq!(
            deduped
                .iter()
                .filter_map(|result| result.session_id.as_deref())
                .collect::<Vec<_>>(),
            vec!["session-a", "session-b"],
            "{deduped:?}"
        );
    }

    #[test]
    fn recency_prior_prefers_a_fresh_close_match_over_a_stale_repeat() {
        let today = chrono::Utc::now().date_naive();
        let fresh_date = today.format("%Y-%m-%d").to_string();
        let stale_date = (today - chrono::Duration::days(10))
            .format("%Y-%m-%d")
            .to_string();
        let mut results = vec![
            fuzzy(50, "conversations", &fresh_date, None),
            fuzzy(70, "conversations", &stale_date, None),
        ];

        apply_recency_prior(&mut results);

        assert!(
            results[0].score > results[1].score,
            "a current close match should beat a ten-day-old repeated mention"
        );
    }

    #[test]
    fn recency_prior_still_separates_when_lexical_scores_are_already_capped() {
        // Short queries can saturate several BM25 scores simultaneously.
        let today = chrono::Utc::now().date_naive();
        let fresh_date = today.format("%Y-%m-%d").to_string();
        let stale_date = (today - chrono::Duration::days(7))
            .format("%Y-%m-%d")
            .to_string();
        let mut results = vec![
            fuzzy(100, "conversations", &stale_date, None),
            fuzzy(100, "conversations", &fresh_date, None),
        ];

        apply_recency_prior(&mut results);
        results.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| b.date.cmp(&a.date)));

        assert!(
            results[0].date == fresh_date && results[0].score > results[1].score,
            "fresh capped hit must outrank stale capped hit; got scores {} ({}), {} ({})",
            results[0].score,
            results[0].date,
            results[1].score,
            results[1].date
        );
        assert!(
            results[0].score > 100,
            "recency boost must be allowed past the old display ceiling of 100"
        );
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn lexical_rerank_window_keeps_a_wide_recency_candidate_pool() {
        assert_eq!(lexical_rerank_window(1, false), 500);
        assert_eq!(lexical_rerank_window(50, false), 500);
        assert_eq!(lexical_rerank_window(1, true), 80);
        assert_eq!(lexical_rerank_window(50, true), 80);
        assert_eq!(lexical_rerank_window(750, true), 750);
    }

    #[test]
    fn sanitize_lexical_preview_drops_thought_tokens_keeps_prose() {
        let mut result = fuzzy(100, "conversations", "2026-07-22", None);
        result.matched_lines = vec![
            "<recommended_plugins>".to_string(),
            "- source: `/Users/user/.codex/sessions/depot-log.jsonl`".to_string(),
            "\u{1b}[0m Search times: parcels took 1.8 s.".to_string(),
            r#"{"type":"thought","data":"The"}"#.to_string(),
            r#"{"type":"thread.started","thread_id":"abc"}"#.to_string(),
            "Depot ticket D7-S-5c covers routing przesyłek półki.".to_string(),
        ];
        sanitize_lexical_preview_lines(&mut result);
        assert_eq!(result.matched_lines.len(), 1);
        assert!(result.matched_lines[0].contains("D7-S-5c"));
    }

    #[test]
    fn sanitize_lexical_preview_unwraps_item_completed_agent_message() {
        let mut result = fuzzy(100, "conversations", "2026-07-22", None);
        result.matched_lines = vec![
            r#"{"type":"item.completed","item":{"id":"item_0","type":"error","message":"Skill descriptions were shortened"}}"#.to_string(),
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"D7-S-5c specifies routing przesyłek."}}"#.to_string(),
        ];
        sanitize_lexical_preview_lines(&mut result);
        assert_eq!(result.matched_lines.len(), 1);
        assert_eq!(
            result.matched_lines[0],
            "D7-S-5c specifies routing przesyłek."
        );
    }

    #[test]
    fn sanitize_lexical_preview_scrapes_truncated_agent_message_json() {
        // Live CURRENT stores 240-char truncated preview lines that are not
        // valid JSON — still must surface the human text for ranking.
        let mut result = fuzzy(100, "conversations", "2026-07-22", None);
        result.matched_lines = vec![
            r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"I’m drawing the `mast` component in brass. The next view will show the pulley and a pair of steel cables attached to the ..."#.to_string(),
        ];
        sanitize_lexical_preview_lines(&mut result);
        assert_eq!(result.matched_lines.len(), 1);
        assert!(
            result.matched_lines[0].starts_with("I’m drawing the `mast`"),
            "got {:?}",
            result.matched_lines[0]
        );
        assert!(!result.matched_lines[0].contains("item.completed"));
    }

    #[test]
    fn sanitize_lexical_preview_drops_aicx_search_echo_but_keeps_answer() {
        let mut result = fuzzy(100, "conversations", "2026-07-24", None);
        result.matched_lines = vec![
            "Acceptance: `aicx search 'routing przesyłek półki'` must return D7-S-5c.".to_string(),
            "Answer: D7-S-5c sends fragile parcels to the padded shelves.".to_string(),
        ];

        sanitize_lexical_preview_lines(&mut result);

        assert_eq!(
            result.matched_lines,
            vec!["Answer: D7-S-5c sends fragile parcels to the padded shelves."]
        );
    }

    #[test]
    fn lexical_rank_demotes_benchmark_self_echo_below_the_answer() {
        let mut echo = fuzzy(100, "conversations", "2026-07-24", None);
        echo.label = "echo".to_string();
        echo.density = 30.0;
        echo.matched_lines =
            vec!["| Warm `-p example/depot 'routing przesyłek półki'` | 0.27 s |".to_string()];
        let mut answer = fuzzy(80, "conversations", "2026-07-22", None);
        answer.label = "answer".to_string();
        answer.density = 20.0;
        answer.matched_lines =
            vec!["Raport: routing przypisuje przesyłki do półki według kodu.".to_string()];

        let mut results = vec![echo, answer];
        rank_lexical_candidates("routing przesyłek półki", &mut results);

        assert_eq!(results[0].label, "answer", "{results:?}");
        assert!(
            results
                .iter()
                .find(|result| result.label == "echo")
                .is_some_and(|result| result.density.is_sign_negative()),
            "benchmark echo must retain an internal demotion marker: {results:?}"
        );
    }

    #[test]
    fn lexical_rank_demotes_aicx_current_ranking_diagnostics() {
        let mut echo = fuzzy(100, "conversations", "2026-07-24", None);
        echo.label = "echo".to_string();
        echo.project = "aicx".to_string();
        echo.density = 40.0;
        echo.matched_lines = vec!["W CURRENT paczka testowa kończy na pozycji 42.".to_string()];
        let mut answer = fuzzy(70, "conversations", "2026-07-22", None);
        answer.label = "answer".to_string();
        answer.density = 20.0;
        answer.matched_lines =
            vec!["Raport: routing przypisuje przesyłki do półki według kodu.".to_string()];

        let mut results = vec![echo, answer];
        rank_lexical_candidates("routing przesyłek półki", &mut results);

        assert_eq!(results[0].label, "answer", "{results:?}");
    }

    #[test]
    fn lexical_rank_keeps_unrelated_routing_ids_as_evidence() {
        let mut hit = fuzzy(90, "conversations", "2026-07-24", None);
        hit.project = "aicx".to_string();
        hit.density = 40.0;
        hit.matched_lines = vec!["D7-S-5c controls parcel routing in the depot.".to_string()];

        rank_lexical_candidates("D7-S-5c parcel routing", std::slice::from_mut(&mut hit));

        assert!(hit.density.is_sign_positive());
        assert!(hit.score > 0);
    }

    #[test]
    fn lexical_rank_demotes_current_aicx_prompt_echo() {
        let mut echo = fuzzy(100, "conversations", "2026-07-24", None);
        echo.label = "echo".to_string();
        echo.project = "aicx".to_string();
        echo.density = 40.0;
        echo.matched_lines = vec![
            "AICX latency report for D7-S-5c compares parcels by routing distance.".to_string(),
        ];
        let mut answer = fuzzy(70, "conversations", "2026-07-22", None);
        answer.label = "answer".to_string();
        answer.project = "example/depot".to_string();
        answer.density = 20.0;
        answer.matched_lines =
            vec!["Decision: D7-S-5c must handle parcels routing for depot shelves.".to_string()];

        let mut results = vec![echo, answer];
        rank_lexical_candidates("D7-S-5c parcels routing", &mut results);

        assert_eq!(results[0].label, "answer", "{results:?}");
        assert!(results[1].density.is_sign_negative());
    }

    #[test]
    fn lexical_public_quality_score_preserves_headroom_below_one_hundred() {
        let mut result = fuzzy(145, "conversations", "2026-07-24", None);
        result.label = "lexical_tantivy:answer".to_string();
        result.project = "sampleorg/depot-log".to_string();
        result.matched_lines =
            vec!["Decision: D7-S-5c must reserve depot shelves for glass.".to_string()];

        let score = semantic_quality_score("D7-S-5c shelves hold glass", &result);

        assert!(score < 100, "lexical evidence must not saturate: {score}");
        assert!(score >= 85, "marked invariant scored too low: {score}");
    }

    #[test]
    fn lexical_substantive_dictation_variants_can_pass_score_seventy() {
        for query in [
            "łódka rc lekki maszt",
            "łodka rc masztaluminiowy",
            "lodka rc maszt aluminiowy",
        ] {
            let mut result = fuzzy(139, "conversations", "2026-07-27", None);
            result.label = "lexical_tantivy:historical".to_string();
            result.frame_kind = Some("conversation".to_string());
            result.matched_lines =
                vec!["„lekki masztaluminiowy pasuje do modelu łodka RC…”".to_string()];

            assert_eq!(
                lexical_result_evidence_class(query, &result),
                LexicalEvidenceClass::Substantive
            );
            let score = semantic_quality_score(query, &result);
            assert!(
                score >= 70,
                "{query:?} scored {score}; a complete historical passage must survive --score 70"
            );
        }
    }

    #[test]
    fn lexical_bm25_display_score_keeps_high_values_discriminated() {
        let lower = lexical_score_pct(25.0);
        let higher = lexical_score_pct(40.0);

        assert!(
            higher > lower,
            "raw BM25 order collapsed: {higher} <= {lower}"
        );
        assert!(higher < 100, "display score must retain headroom: {higher}");
    }

    #[test]
    fn lexical_rank_puts_matching_project_above_a_single_mention() {
        let mut both = fuzzy(40, "conversations", "2026-07-01", None);
        both.label = "both".to_string();
        both.project = "zaglowka".to_string();
        both.cwd = Some("/Users/user/models/ZAGLOWKA".to_string());
        both.density = 8.0;
        both.matched_lines = vec!["ZAGLOWKA contains the mast assembly drawing.".to_string()];

        let mut project_only = fuzzy(9, "conversations", "2026-08-01", None);
        project_only.label = "project-only".to_string();
        project_only.project = "zaglowka".to_string();
        project_only.cwd = Some("/Users/user/models/ZAGLOWKA".to_string());
        project_only.density = 1.3;

        let mut mention = fuzzy(40, "conversations", "2026-08-02", None);
        mention.label = "mention".to_string();
        mention.project = "other-notes".to_string();
        mention.density = 9.0;
        mention.matched_lines =
            vec!["The model catalog lists ZAGLOWKA as its third kit.".to_string()];

        let mut results = vec![mention, project_only, both];
        rank_lexical_candidates("żaglówka", &mut results);

        assert_eq!(
            results
                .iter()
                .map(|result| result.label.as_str())
                .collect::<Vec<_>>(),
            vec!["both", "project-only", "mention"],
            "{results:?}"
        );
        assert_eq!(
            results[1].matched_lines,
            vec!["project match: zaglowka".to_string()]
        );
        assert_eq!(
            results[2].matched_lines,
            vec!["The model catalog lists ZAGLOWKA as its third kit.".to_string()]
        );
    }

    #[test]
    fn lexical_rank_explains_cwd_tail_and_does_not_rescue_a_self_echo() {
        let mut cwd_only = fuzzy(9, "conversations", "2026-08-01", None);
        cwd_only.label = "cwd-only".to_string();
        cwd_only.project = "boat-models".to_string();
        cwd_only.cwd = Some("/Users/user/models/ZAGLOWKA".to_string());
        cwd_only.density = 1.2;
        cwd_only.matched_lines = vec!["The model needs a longer rudder.".to_string()];

        let mut echo = fuzzy(90, "conversations", "2026-08-03", None);
        echo.label = "echo".to_string();
        echo.project = "zaglowka".to_string();
        echo.density = -4.0;
        echo.matched_lines =
            vec!["A previous catalog lookup appears in the transcript.".to_string()];

        let mut mention = fuzzy(40, "conversations", "2026-08-02", None);
        mention.label = "mention".to_string();
        mention.project = "other-notes".to_string();
        mention.density = 9.0;
        mention.matched_lines =
            vec!["The model catalog lists ZAGLOWKA as its third kit.".to_string()];

        let mut results = vec![echo, mention, cwd_only];
        rank_lexical_candidates("żaglówka", &mut results);

        assert_eq!(results[0].label, "cwd-only", "{results:?}");
        assert_eq!(
            results[0].matched_lines,
            vec!["project match: zaglowka".to_string()]
        );
        assert_eq!(results[1].label, "mention");
        assert_eq!(results[2].label, "echo");
        assert_eq!(
            results[2].matched_lines,
            vec!["A previous catalog lookup appears in the transcript.".to_string()]
        );
    }

    #[test]
    fn lexical_rank_keeps_an_inflected_excerpt_above_a_project_label() {
        let mut inflected = fuzzy(20, "conversations", "2026-07-01", None);
        inflected.label = "inflected".to_string();
        inflected.project = "zaglowka".to_string();
        inflected.density = 4.0;
        inflected.matched_lines = vec!["Do żaglówki dołączono zapasowy maszt.".to_string()];

        let mut project_only = fuzzy(40, "conversations", "2026-08-01", None);
        project_only.label = "project-only".to_string();
        project_only.project = "zaglowka".to_string();
        project_only.density = 8.0;

        let mut results = vec![project_only, inflected];
        rank_lexical_candidates("żaglówka", &mut results);

        assert_eq!(results[0].label, "inflected", "{results:?}");
        assert_eq!(
            results[0].matched_lines,
            vec!["Do żaglówki dołączono zapasowy maszt.".to_string()]
        );
        assert_eq!(
            results[1].matched_lines,
            vec!["project match: zaglowka".to_string()]
        );
    }

    #[test]
    fn lexical_rank_does_not_promote_an_echo_only_project_session() {
        let mut echo = fuzzy(90, "conversations", "2026-08-03", None);
        echo.label = "echo".to_string();
        echo.project = "zaglowka".to_string();
        echo.density = 12.0;
        echo.matched_lines = vec!["aicx search 'zaglowka'".to_string()];

        let mut mention = fuzzy(40, "conversations", "2026-08-02", None);
        mention.label = "mention".to_string();
        mention.project = "other-notes".to_string();
        mention.density = 9.0;
        mention.matched_lines =
            vec!["The model catalog lists ZAGLOWKA as its third kit.".to_string()];

        let mut results = vec![echo, mention];
        rank_lexical_candidates("żaglówka", &mut results);

        assert_eq!(results[0].label, "mention", "{results:?}");
        assert_eq!(results[1].label, "echo");
        assert!(
            results[1].density.is_sign_negative(),
            "echo density must stay demoted: {}",
            results[1].density
        );
        assert!(
            results[1]
                .matched_lines
                .iter()
                .all(|line| !line.starts_with("project match:")),
            "a matching project must not replace the echo: {:?}",
            results[1].matched_lines
        );
    }

    #[test]
    fn lexical_rank_keeps_body_tier_when_the_preview_misses_the_occurrence() {
        let mut buried = fuzzy(10, "conversations", "2026-07-01", None);
        buried.label = "lexical_tantivy:buried".to_string();
        buried.project = "zaglowka".to_string();
        buried.density = 1.0;
        buried.retrieved_project_tier = Some(2);
        buried.matched_lines = (0..6)
            .map(|line| format!("Assembly step {line} uses a brass fitting."))
            .collect();

        let mut mention = fuzzy(90, "conversations", "2026-08-02", None);
        mention.label = "lexical_tantivy:mention".to_string();
        mention.project = "other-notes".to_string();
        mention.density = 9.0;
        mention.matched_lines =
            vec!["The model catalog lists ZAGLOWKA as its third kit.".to_string()];

        let mut results = vec![mention, buried];
        rank_lexical_candidates("żaglówka", &mut results);

        assert_eq!(results[0].label, "lexical_tantivy:buried", "{results:?}");
        assert!(
            results[0]
                .matched_lines
                .iter()
                .all(|line| !line.starts_with("project match:")),
            "a later body match must not be replaced by a project label: {:?}",
            results[0].matched_lines
        );
    }

    #[test]
    fn lexical_rank_demotes_an_echo_whose_command_is_past_the_preview() {
        let mut echo = fuzzy(90, "conversations", "2026-08-03", None);
        echo.label = "lexical_tantivy:echo".to_string();
        echo.project = "zaglowka".to_string();
        echo.density = 12.0;
        echo.lexical_echo_only = true;
        echo.matched_lines = (0..6)
            .map(|line| format!("Assembly step {line} uses a brass fitting."))
            .collect();

        let mut mention = fuzzy(40, "conversations", "2026-08-02", None);
        mention.label = "lexical_tantivy:mention".to_string();
        mention.project = "other-notes".to_string();
        mention.density = 9.0;
        mention.matched_lines =
            vec!["The model catalog lists ZAGLOWKA as its third kit.".to_string()];

        let mut results = vec![echo, mention];
        rank_lexical_candidates("żaglówka", &mut results);

        assert_eq!(results[0].label, "lexical_tantivy:mention", "{results:?}");
        assert!(
            results[1].density.is_sign_negative(),
            "{}",
            results[1].density
        );
        assert!(
            results[1]
                .matched_lines
                .iter()
                .all(|line| !line.starts_with("project match:")),
            "echo status must survive a preview that hides the command: {:?}",
            results[1].matched_lines
        );
    }

    #[test]
    fn deep_merge_keeps_lexical_project_tier_on_a_hybrid_overlap() {
        let mut lexical_body = fuzzy(20, "conversations", "2026-07-01", None);
        lexical_body.label = "lexical_tantivy:both".to_string();
        lexical_body.project = "zaglowka".to_string();
        lexical_body.session_id = Some("session-both".to_string());
        lexical_body.retrieved_project_tier = Some(2);
        lexical_body.matched_lines = vec!["Do żaglówki dołączono zapasowy maszt.".to_string()];

        let mut project_only = fuzzy(90, "conversations", "2026-08-01", None);
        project_only.label = "lexical_tantivy:project-only".to_string();
        project_only.project = "zaglowka".to_string();
        project_only.session_id = Some("session-only".to_string());
        project_only.retrieved_project_tier = Some(1);
        project_only.matched_lines = vec!["project match: zaglowka".to_string()];

        let mut hybrid_body = fuzzy(15, "conversations", "2026-07-01", None);
        hybrid_body.label = "hybrid_rrf:both".to_string();
        hybrid_body.project = "zaglowka".to_string();
        hybrid_body.session_id = Some("session-both".to_string());
        hybrid_body.score = 15;
        hybrid_body.matched_lines = vec!["A model sailboat needs a lightweight hull.".to_string()];

        let mut unrelated = fuzzy(100, "conversations", "2026-08-04", None);
        unrelated.label = "hybrid_rrf:unrelated".to_string();
        unrelated.project = "other-notes".to_string();
        unrelated.session_id = Some("session-unrelated".to_string());
        unrelated.score = 100;
        unrelated.matched_lines = vec!["A blueprint for a toy submarine.".to_string()];

        let mut hybrid = vec![unrelated, hybrid_body];
        merge_lexical_candidates("żaglówka", &[lexical_body, project_only], &mut hybrid);

        assert_eq!(hybrid[0].label, "hybrid_rrf:both", "{hybrid:?}");
        assert_eq!(hybrid[0].retrieved_project_tier, Some(2));
        assert_eq!(
            hybrid[0].matched_lines,
            vec!["A model sailboat needs a lightweight hull.".to_string()]
        );
        assert!(
            hybrid
                .iter()
                .any(|hit| hit.label == "lexical_tantivy:project-only"),
            "{hybrid:?}"
        );
        assert!(
            hybrid.iter().all(|hit| hit.label != "hybrid_rrf:unrelated"),
            "the limit must drop the unrelated row, not the project-and-body overlap: {hybrid:?}"
        );
    }

    #[test]
    fn deep_merge_propagates_a_benchmark_demotion_that_has_no_echo_flag() {
        let mut demoted = fuzzy(80, "conversations", "2026-08-03", None);
        demoted.label = "lexical_tantivy:bench".to_string();
        demoted.project = "zaglowka".to_string();
        demoted.session_id = Some("session-bench".to_string());
        demoted.density = -4.0;
        demoted.lexical_echo_only = false;
        demoted.retrieved_project_tier = Some(2);
        demoted.matched_lines = vec!["depot latency golden query".to_string()];

        let mut project_only = fuzzy(40, "conversations", "2026-08-01", None);
        project_only.label = "lexical_tantivy:project-only".to_string();
        project_only.project = "zaglowka".to_string();
        project_only.session_id = Some("session-only".to_string());
        project_only.retrieved_project_tier = Some(1);
        project_only.matched_lines = vec!["project match: zaglowka".to_string()];

        let mut hybrid_bench = fuzzy(90, "conversations", "2026-08-03", None);
        hybrid_bench.label = "hybrid_rrf:bench".to_string();
        hybrid_bench.project = "zaglowka".to_string();
        hybrid_bench.session_id = Some("session-bench".to_string());
        hybrid_bench.score = 90;
        hybrid_bench.density = 6.0;
        hybrid_bench.retrieved_project_tier = Some(2);
        hybrid_bench.matched_lines = vec!["Semantic passage about the benchmark.".to_string()];

        let mut hybrid = vec![hybrid_bench];
        merge_lexical_candidates("żaglówka", &[demoted, project_only], &mut hybrid);

        assert_eq!(
            hybrid[0].label, "lexical_tantivy:project-only",
            "{hybrid:?}"
        );
        let fused = hybrid
            .iter()
            .find(|hit| hit.label == "hybrid_rrf:bench")
            .expect("overlap stays in the pool");
        assert!(
            fused.density.is_sign_negative(),
            "hybrid density must carry the lexical demotion: {}",
            fused.density
        );
        assert_eq!(public_project_tier("żaglówka", fused), 0);
        assert_eq!(
            fused.matched_lines,
            vec!["Semantic passage about the benchmark.".to_string()]
        );
    }

    #[test]
    fn public_search_keeps_project_tier_ahead_of_a_body_mention() {
        let mut project_only = fuzzy(5, "conversations", "2026-08-01", None);
        project_only.label = "lexical_tantivy:project-only".to_string();
        project_only.project = "zaglowka".to_string();
        project_only.density = 1.3;
        project_only.matched_lines = vec!["project match: zaglowka".to_string()];
        project_only.session_id = Some("project-session".to_string());

        let mut mention = fuzzy(90, "conversations", "2026-08-02", None);
        mention.label = "lexical_tantivy:mention".to_string();
        mention.project = "other-notes".to_string();
        mention.density = 9.0;
        mention.matched_lines =
            vec!["The model catalog lists ZAGLOWKA as its third kit.".to_string()];
        mention.session_id = Some("mention-session".to_string());

        let ranked = apply_default_semantic_quality(
            vec![mention.clone(), project_only.clone()],
            "żaglówka",
            None,
        );
        assert_eq!(
            ranked[0].label, "lexical_tantivy:project-only",
            "{ranked:?}"
        );

        let finalized =
            finalize_fuzzy_results("żaglówka", vec![mention, project_only], None, None, 1);
        assert_eq!(finalized.len(), 1);
        assert_eq!(finalized[0].label, "lexical_tantivy:project-only");
    }

    #[test]
    fn lexical_rank_puts_subject_decision_above_newer_narration() {
        let mut narration = fuzzy(100, "conversations", "2026-07-24", None);
        narration.label = "narration".to_string();
        narration.density = 42.0;
        narration.matched_lines =
            vec!["I am checking parcel routing for depot D7-S-5c.".to_string()];

        let mut decision = fuzzy(40, "conversations", "2026-07-22", None);
        decision.label = "decision".to_string();
        decision.density = 12.0;
        decision.matched_lines =
            vec!["Decision: D7-S-5c must handle parcel routing for depot shelves.".to_string()];

        let mut results = vec![narration, decision];
        rank_lexical_candidates("D7-S-5c parcel routing", &mut results);

        assert_eq!(results[0].label, "decision", "{results:?}");
        assert_eq!(
            lexical_result_evidence_class("D7-S-5c parcel routing", &results[0]),
            LexicalEvidenceClass::ExplicitInvariant
        );
    }

    #[test]
    fn lexical_signal_class_requires_multi_term_query_coverage() {
        let mut incidental = fuzzy(80, "conversations", "2026-07-24", None);
        incidental.density = 30.0;
        incidental.matched_lines =
            vec!["Decision: validate_artifacts must preserve routing metadata.".to_string()];

        assert_eq!(
            lexical_result_evidence_class("routing przesyłek półki", &incidental),
            LexicalEvidenceClass::Substantive,
            "one incidental query term must not inherit the decision band"
        );
    }

    #[test]
    fn lexical_rank_uses_recency_only_after_equal_signal_and_relevance() {
        let mut older = fuzzy(50, "conversations", "2026-07-22", None);
        older.label = "older".to_string();
        older.density = 20.0;
        older.matched_lines = vec!["Parcel routing depends on available shelves.".to_string()];

        let mut newer = older.clone();
        newer.label = "newer".to_string();
        newer.date = "2026-07-24".to_string();

        let mut results = vec![older, newer];
        rank_lexical_candidates("parcel routing shelves", &mut results);

        assert_eq!(results[0].label, "newer", "{results:?}");
    }

    #[test]
    fn lexical_public_quality_score_matches_polish_inflection_prefixes() {
        let mut inflected = fuzzy(70, "conversations", "2026-07-22", None);
        inflected.label = "lexical_tantivy:inflected".to_string();
        inflected.matched_lines = vec!["Półki na rampie mieszczą przesyłki.".to_string()];
        let mut partial = inflected.clone();
        partial.label = "lexical_tantivy:partial".to_string();
        partial.matched_lines = vec!["Półki stoją przy rampie.".to_string()];

        let inflected_score = semantic_quality_score("routing przesyłek półki", &inflected);
        let partial_score = semantic_quality_score("routing przesyłek półki", &partial);

        assert!(
            inflected_score > partial_score,
            "Polish inflection should count as term coverage: {inflected_score} <= {partial_score}"
        );
    }

    #[test]
    fn lexical_quality_prior_demotes_thought_spam_below_readable_answer() {
        let mut results = vec![
            {
                let mut noisy = fuzzy(100, "conversations", "2026-07-22", None);
                noisy.matched_lines = vec![
                    r#"{"type":"thought","data":"The"}"#.to_string(),
                    r#"{"type":"thought","data":" user"}"#.to_string(),
                    r#"{"type":"thought","data":" wants"}"#.to_string(),
                ];
                noisy.label = "noise".to_string();
                noisy
            },
            {
                let mut clean = fuzzy(80, "conversations", "2026-07-22", None);
                clean.matched_lines = vec![
                    "Operator asked about routing przesyłek półki.".to_string(),
                    "Answer: D7-S-5c in depot-tools.".to_string(),
                ];
                clean.label = "signal".to_string();
                clean
            },
        ];
        for result in &mut results {
            sanitize_lexical_preview_lines(result);
        }
        apply_lexical_quality_prior("routing przesyłek półki", &mut results);
        results.sort_by_key(|b| std::cmp::Reverse(b.score));
        assert_eq!(
            results[0].label,
            "signal",
            "readable query-matched answer must outrank thought-token spam; scores signal={} noise={}",
            results
                .iter()
                .find(|r| r.label == "signal")
                .map(|r| r.score)
                .unwrap_or(0),
            results
                .iter()
                .find(|r| r.label == "noise")
                .map(|r| r.score)
                .unwrap_or(0),
        );
    }

    #[test]
    fn fuzzy_fetch_limit_over_fetches_only_when_filters_active() {
        // Inactive filters: fetch exactly the requested limit.
        assert_eq!(fuzzy_fetch_limit(5, false), 5);
        // Active filters: over-fetch CAP_RATIO× the limit, floored at CAP_MIN.
        assert_eq!(
            fuzzy_fetch_limit(20, true),
            20 * FILTER_EXAMINED_CAP_RATIO // 200, above the floor
        );
        assert_eq!(fuzzy_fetch_limit(1, true), FILTER_EXAMINED_CAP_MIN);
    }

    #[test]
    fn finalize_fuzzy_results_defaults_to_descending_score() {
        let input = vec![
            fuzzy(10, "decision", "2026-01-01", None),
            fuzzy(50, "decision", "2026-01-01", None),
            fuzzy(30, "decision", "2026-01-01", None),
        ];
        let out = finalize_fuzzy_results("", input, None, None, 10);
        assert_eq!(
            out.iter().map(|r| r.score).collect::<Vec<_>>(),
            vec![50, 30, 10]
        );
    }

    #[test]
    fn finalize_fuzzy_results_honors_newest_and_oldest() {
        let input = vec![
            fuzzy(10, "decision", "2026-01-01", Some("2026-01-01T00:00:00Z")),
            fuzzy(10, "decision", "2026-01-03", Some("2026-01-03T00:00:00Z")),
            fuzzy(10, "decision", "2026-01-02", Some("2026-01-02T00:00:00Z")),
        ];
        let newest = finalize_fuzzy_results("", input.clone(), None, Some("newest"), 10);
        assert_eq!(
            newest.iter().map(|r| r.date.clone()).collect::<Vec<_>>(),
            vec!["2026-01-03", "2026-01-02", "2026-01-01"]
        );
        let oldest = finalize_fuzzy_results("", input, None, Some("oldest"), 10);
        assert_eq!(
            oldest.iter().map(|r| r.date.clone()).collect::<Vec<_>>(),
            vec!["2026-01-01", "2026-01-02", "2026-01-03"]
        );
    }

    #[test]
    fn finalize_fuzzy_results_retains_kind_then_truncates() {
        let input = vec![
            fuzzy(90, "decision", "2026-01-01", None),
            fuzzy(80, "task", "2026-01-01", None),
            fuzzy(70, "decision", "2026-01-01", None),
            fuzzy(60, "decision", "2026-01-01", None),
        ];
        let out = finalize_fuzzy_results("", input, Some("decision"), None, 2);
        assert_eq!(out.len(), 2, "kind retain then truncate to limit");
        assert!(out.iter().all(|r| r.kind == "decision"));
        assert_eq!(
            out.iter().map(|r| r.score).collect::<Vec<_>>(),
            vec![90, 70]
        );
    }

    #[test]
    fn finalize_fuzzy_results_unknown_sort_token_falls_back_to_newest() {
        // The shared primitive treats any unknown sort token as "newest" so a
        // caller passing an out-of-contract string degrades gracefully instead
        // of panicking or diverging from the MCP surface.
        let input = vec![
            fuzzy(10, "decision", "2026-01-01", Some("2026-01-01T00:00:00Z")),
            fuzzy(10, "decision", "2026-01-02", Some("2026-01-02T00:00:00Z")),
        ];
        let out = finalize_fuzzy_results("", input, None, Some("nonsense"), 10);
        assert_eq!(
            out.iter().map(|r| r.date.clone()).collect::<Vec<_>>(),
            vec!["2026-01-02", "2026-01-01"]
        );
    }

    #[test]
    fn inject_index_snapshot_hint_marks_freshness_unverified() {
        let payload = inject_index_snapshot_hint(
            r#"{"oracle_status":{"backend":"hybrid_rrf"},"results":2,"items":[]}"#,
            11906,
            "unknown",
        )
        .expect("index_snapshot hint should inject");
        let json: serde_json::Value =
            serde_json::from_str(&payload).expect("payload stays valid JSON");
        assert_eq!(json["results"], 2);
        assert_eq!(json["index_snapshot"]["source_chunks"], 11906);
        assert_eq!(json["index_snapshot"]["freshness_verified"], false);
        assert!(
            json["index_snapshot"]["note"]
                .as_str()
                .unwrap()
                .contains("aicx index status")
        );
    }
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn coverage_test_chunk(id: &str, session_id: &str, text: &str) -> aicx_retrieve::ChunkRef {
        aicx_retrieve::ChunkRef {
            // Coverage keys are `<agent>:<session_id>`, while retrieval ids are
            // otherwise opaque. Keeping them equal proves the coverage census
            // belongs to the generation that served this fixture hit.
            id: id.to_string(),
            source_path: format!("/synthetic/{session_id}.jsonl"),
            text: text.to_string(),
            metadata: serde_json::json!({
                "agent": "codex",
                "date": "20261222",
                "project": "loctree/aicx",
                "kind": "conversations",
                "session_id": session_id,
                "preview_lines": [text],
            }),
        }
    }

    fn write_coverage_test_catalog(home: &Path) {
        let entry = crate::catalog::CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "captured-a".to_string(),
            agent: "codex".to_string(),
            project: Some("loctree/aicx".to_string()),
            date: Some("2026-12-22".to_string()),
            cwd: None,
            source_path: "/synthetic/captured-a.jsonl".to_string(),
            source_len: None,
            source_mtime_ns: None,
            source_bundle_fingerprint: None,
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let path = crate::catalog::sessions_path_for(home);
        fs::create_dir_all(path.parent().expect("catalog parent"))
            .expect("create isolated catalog directory");
        fs::write(
            path,
            format!(
                "{}\n",
                serde_json::to_string(&entry).expect("serialize synthetic catalog entry")
            ),
        )
        .expect("write isolated catalog");
    }

    #[test]
    fn coverage_stays_bound_to_retrieved_generation_during_current_switch() {
        const CHILD_MARKER: &str = "AICX_COVERAGE_SWITCH_CHILD";
        const CHILD_MARKER_VALUE: &str = "1";
        const CHILD_RECEIPT: &str = "child-assertions-complete";

        match std::env::var(CHILD_MARKER) {
            Ok(value) => {
                assert_eq!(
                    value, CHILD_MARKER_VALUE,
                    "coverage child marker must be the exact expected value"
                );
                coverage_stays_bound_to_retrieved_generation_in_child(CHILD_RECEIPT);
                return;
            }
            Err(std::env::VarError::NotPresent) => {}
            Err(error) => panic!("read coverage child marker: {error}"),
        }

        // `publish_source_lexical_generation` intentionally resolves its
        // home from the process environment. Changing AICX_HOME in this
        // process races the default parallel test harness (and poisons its
        // mutex after a panic), so keep that mutation inside a one-test child.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock before unix epoch")
            .as_nanos();
        let home = std::env::temp_dir().join(format!(
            "aicx-coverage-switch-child-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir(&home).expect("atomically create isolated child fixture root");
        let receipt = home.join(CHILD_RECEIPT);
        let status = std::process::Command::new(std::env::current_exe().expect("test executable"))
            .arg("search_engine::tests::coverage_stays_bound_to_retrieved_generation_during_current_switch")
            .arg("--exact")
            .arg("--nocapture")
            .env(CHILD_MARKER, CHILD_MARKER_VALUE)
            .env("AICX_HOME", &home)
            // Scoped to the disposable child only: its explicit AICX_HOME is
            // the fixture root and publication needs a temporary CURRENT file.
            .env("AICX_ALLOW_TMP", "1")
            .status();
        let child_completed_assertions = receipt.is_file();
        fs::remove_dir_all(&home).expect("remove parent-created child fixture root");
        let status = status.expect("start isolated coverage test child");
        assert!(
            status.success(),
            "isolated coverage test child failed with {status}"
        );
        assert!(
            child_completed_assertions,
            "isolated coverage child exited successfully without completing its assertions"
        );
    }

    fn coverage_stays_bound_to_retrieved_generation_in_child(receipt_name: &str) {
        use std::sync::mpsc;

        const TIMEOUT: Duration = Duration::from_secs(15);

        let home = PathBuf::from(
            std::env::var_os("AICX_HOME").expect("isolated child requires explicit AICX_HOME"),
        );
        let temp_root = std::env::temp_dir();
        assert!(home.is_absolute(), "fixture home must be absolute");
        assert!(
            home.parent() == Some(temp_root.as_path()),
            "fixture home must be directly under the system temp root: {}",
            home.display()
        );
        assert!(
            home.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("aicx-coverage-switch-child-")),
            "fixture home must have the parent-created coverage prefix: {}",
            home.display()
        );
        assert!(home.is_dir(), "parent must create the child fixture root");
        write_coverage_test_catalog(&home);

        let a = crate::vector_index::publish_source_lexical_generation(
            &[coverage_test_chunk(
                "codex:captured-a",
                "captured-a",
                "captured generation A marker",
            )],
            "coverage-generation-A",
        )
        .expect("publish captured generation A");
        let captured_dir = crate::vector_index::hybrid_index_dir(None)
            .expect("resolve captured generation A directory");
        assert!(
            captured_dir.is_dir(),
            "generation A must exist before retrieval"
        );

        let request = PublishedSearch {
            home: home.clone(),
            projects: vec![None],
            limit: 10,
            kind: None,
            frame: None,
            filters: SemanticSearchFilters::default(),
            embedder_cached_unavailable: false,
        };
        let (arrived_tx, arrived_rx) = mpsc::sync_channel(0);
        let (release_tx, release_rx) = mpsc::sync_channel(0);
        let writer = std::thread::spawn(move || {
            arrived_rx
                .recv_timeout(TIMEOUT)
                .expect("retrieval did not reach the post-retrieval hook");
            let published = crate::vector_index::publish_source_lexical_generation(
                &[
                    coverage_test_chunk(
                        "codex:current-b-1",
                        "current-b-1",
                        "new CURRENT generation B first marker",
                    ),
                    coverage_test_chunk(
                        "codex:current-b-2",
                        "current-b-2",
                        "new CURRENT generation B second marker",
                    ),
                ],
                "coverage-generation-B",
            )
            .expect("publish distinguishable generation B");
            release_tx
                .send(())
                .expect("search coverage hook stopped waiting");
            published
        });

        set_before_search_coverage_hook(
            home.clone(),
            Box::new(move || {
                arrived_tx
                    .send(())
                    .expect("coverage writer stopped before hook arrival");
                release_rx
                    .recv_timeout(TIMEOUT)
                    .expect("coverage writer did not publish B in time");
            }),
        );

        let hits = request
            .retrieve("captured generation A")
            .expect("retrieve fixture A before hook");
        assert!(
            hits.filtered
                .outcome
                .results
                .iter()
                .any(|hit| hit.session_id.as_deref() == Some("captured-a")),
            "the captured result set must contain A before CURRENT changes"
        );
        let served_backend = hits.filtered.outcome.backend_label;
        let coverage = hits.search_coverage(&home);
        let b = writer.join().expect("generation B writer panicked");

        let current = aicx_retrieve::Manifest::read_from_path(
            &crate::vector_index::hybrid_index_dir(None)
                .expect("resolve CURRENT after writer publication")
                .join("manifest.json"),
        )
        .expect("read generation B manifest from CURRENT");
        assert_eq!(current.generation_id, b.generation_id);
        assert_eq!(
            crate::vector_index::current_lexical_doc_count().expect("read CURRENT doc count"),
            Some(2),
            "CURRENT must now describe B's two documents, not captured A's one"
        );

        let coverage_json = serde_json::to_value(&coverage).expect("serialize coverage");
        assert_eq!(coverage_json["backend"], served_backend);
        assert_eq!(coverage_json["generation_id"], a.generation_id);
        assert_eq!(coverage_json["total_sessions"], 1);
        assert_eq!(coverage_json["scanned_sessions"], 1);

        // A live result pins its evidence across subsequent publications.
        let c = crate::vector_index::publish_source_lexical_generation(
            &[coverage_test_chunk(
                "codex:current-c",
                "current-c",
                "later CURRENT generation C marker",
            )],
            "coverage-generation-C",
        )
        .expect("publish generation C while A is pinned");
        assert!(captured_dir.is_dir(), "the active result still needs A");
        // Simulate external damage independently of cooperative retirement.
        fs::remove_file(captured_dir.join("manifest.json")).unwrap();
        let current = aicx_retrieve::Manifest::read_from_path(
            &crate::vector_index::hybrid_index_dir(None)
                .expect("resolve CURRENT after C")
                .join("manifest.json"),
        )
        .expect("read generation C manifest from CURRENT");
        assert_eq!(current.generation_id, c.generation_id);

        let unavailable = serde_json::to_value(hits.search_coverage(&home))
            .expect("serialize unavailable captured coverage");
        assert_eq!(unavailable["generation_id"], a.generation_id);
        assert_eq!(unavailable["backend"], served_backend);
        assert_eq!(
            unavailable["uncertain"]["result_generation_unavailable"], 1,
            "pruned A must not substitute CURRENT C coverage"
        );
        fs::write(
            home.join(receipt_name),
            b"coverage child assertions completed\n",
        )
        .expect("record completed child assertions");
    }

    #[test]
    fn filesystem_fuzzy_coverage_reports_its_own_scanned_count_without_generation() {
        let coverage = serde_json::to_value(SearchCoverage::filesystem_fuzzy(17))
            .expect("serialize filesystem fallback coverage");
        assert_eq!(coverage["backend"], "filesystem_fuzzy");
        assert_eq!(coverage["scanned_files"], 17);
        assert!(
            coverage.get("generation_id").is_none(),
            "filesystem fallback must not borrow a generation from CURRENT"
        );
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    fn test_semantic_filters<'a>(project: Option<&'a str>) -> SemanticRetrievalFilters<'a> {
        SemanticRetrievalFilters {
            kind: None,
            frame_kind: None,
            project,
            agent: None,
            date: None,
            candidate_filters: None,
        }
    }

    #[test]
    fn honest_count_search_refuses_frame_filters_in_shared_retrieval() {
        for kind in [
            FrameKind::UserMsg,
            FrameKind::AgentReply,
            FrameKind::InternalThought,
            FrameKind::ToolCall,
            FrameKind::SystemNote,
        ] {
            let err =
                try_semantic_search(Path::new("unused"), "query", 10, &[None], Some(kind), None)
                    .expect_err("conversation documents cannot honor frame filters");
            assert_eq!(err.kind(), "unsupported_frame_kind");
            assert!(err.reason().contains("conversation"));
            assert!(err.reason().contains(kind.as_str()));
            assert!(!err.allows_filesystem_fallback());
        }
    }

    #[test]
    fn fail_fast_carries_actionable_recommendation() {
        let home = crate::test_home::isolated_home!();
        // In any test environment we either lack the feature flag, lack a
        // hydrated embedder, or lack a built index. The function must
        // never panic, and the typed error must carry both a non-empty
        // `reason` AND a non-empty `recommendation` so the operator
        // knows what to do next.
        let result = try_semantic_search(&home, "any query", 10, &[None], None, None);

        match result {
            Err(err) => {
                assert!(
                    !err.reason().is_empty(),
                    "fail-fast reason must not be empty"
                );
                assert!(
                    !err.recommendation().is_empty(),
                    "fail-fast recommendation must not be empty"
                );
                // `kind` is always a stable lowercase snake_case label.
                assert!(
                    !err.kind().is_empty()
                        && err
                            .kind()
                            .chars()
                            .all(|c| c.is_ascii_lowercase() || c == '_'),
                    "kind label must be snake_case lowercase: {:?}",
                    err.kind()
                );
            }
            Ok(_) => {
                // Only legal when a fully wired index exists in this
                // test env (developer host). Don't fail in that case;
                // the success branch is also a valid contract.
            }
        }
    }

    #[test]
    fn lock_timeout_is_index_busy_not_corrupt() {
        crate::test_home::isolated_home!();
        let err = index_query_error(
            Path::new("/tmp/aicx/indexed/_all/embeddings.ndjson"),
            anyhow::anyhow!("timed out acquiring shared lock: /tmp/aicx/locks/lance.lock"),
        );

        assert_eq!(err.kind(), "index_busy");
        assert!(err.reason().contains("timed out acquiring shared lock"));
        assert!(!err.recommendation().contains("rm -f"));
        assert!(err.recommendation().contains("aicx index"));
    }

    #[test]
    fn filesystem_fallback_only_for_index_not_built() {
        let missing = SemanticError::IndexNotBuilt {
            path: PathBuf::from("/tmp/aicx/indexed/_all/hybrid"),
            reason: "no hybrid generation".into(),
            recommendation: "run `aicx index`".into(),
        };
        assert!(missing.allows_filesystem_fallback());

        let busy = SemanticError::IndexBusy {
            path: PathBuf::from("/tmp/aicx/indexed/_all/hybrid"),
            reason: "writer holds lock".into(),
            recommendation: "wait for index".into(),
        };
        let denied = SemanticError::IndexAccessDenied {
            path: PathBuf::from("/tmp/aicx/indexed/_all/hybrid"),
            reason: "sandbox EPERM".into(),
            recommendation: "do not rebuild".into(),
        };
        let corrupt = SemanticError::IndexCorrupt {
            path: PathBuf::from("/tmp/aicx/indexed/_all/hybrid"),
            reason: "manifest unreadable".into(),
            recommendation: "rebuild".into(),
        };
        let stale = SemanticError::RetrievalManifestStale {
            path: PathBuf::from("/tmp/aicx/indexed/_all/hybrid/CURRENT"),
            reason: "fingerprint drift".into(),
            recommendation: "rebuild".into(),
        };
        let embedder = SemanticError::EmbedderUnavailable {
            reason: "model missing".into(),
            recommendation: "hydrate embedder".into(),
        };
        for err in [&busy, &denied, &corrupt, &stale, &embedder] {
            assert!(
                !err.allows_filesystem_fallback(),
                "{} must not fall back to filesystem fuzzy",
                err.kind()
            );
        }
    }

    #[test]
    fn permission_denied_query_error_is_index_access_denied_not_corrupt() {
        let err = index_query_error(
            Path::new("/tmp/aicx/indexed/_all/hybrid/generations/g-1/tantivy_lex"),
            anyhow::Error::from(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Operation not permitted (os error 1)",
            ))
            .context("open existing tantivy index"),
        );

        assert_eq!(err.kind(), "index_access_denied");
        assert!(!err.allows_filesystem_fallback());
        assert!(err.reason().contains("Operation not permitted"));
        assert!(
            err.recommendation().contains("do not rebuild"),
            "permission error must never tell operator to rebuild: {}",
            err.recommendation()
        );
    }

    #[cfg(unix)]
    #[test]
    fn lexical_search_succeeds_on_readonly_generation_and_classifies_unreadable_meta_honestly() {
        use aicx_retrieve::{ChunkRef, LexicalIndex, Manifest, TANTIVY_INDEX_DIR, TantivyAdapter};
        use chrono::Utc;
        use std::os::unix::fs::PermissionsExt;

        let root =
            std::env::temp_dir().join(format!("aicx-readonly-lexical-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let hybrid_root = root.join("indexed/_all/hybrid");
        let gen_id = "g-readonly-lexical-test";
        let gen_dir = hybrid_root.join("generations").join(gen_id);
        std::fs::create_dir_all(&gen_dir).expect("create gen_dir");
        std::fs::write(hybrid_root.join("CURRENT"), format!("{gen_id}\n")).expect("write CURRENT");

        let mut writer = TantivyAdapter::new(gen_dir.clone()).expect("create writer");
        let commit = writer
            .build(&[ChunkRef {
                id: "chunk-ro-1".into(),
                source_path: root.join("session.md").to_string_lossy().into_owned(),
                text: "model sailboat assembly diagram token".into(),
                metadata: serde_json::json!({
                    "agent": "codex",
                    "date": "20261219",
                    "project": "Loctree/aicx",
                    "kind": "conversations",
                    "preview_lines": ["model sailboat assembly diagram token"],
                }),
            }])
            .expect("build lexical");
        let doc_count = writer.doc_count();
        drop(writer);

        let now = Utc::now();
        let manifest = Manifest {
            schema_version: "2.0".into(),
            generation_id: gen_id.into(),
            writer_version: "0.17.3".into(),
            build_id: "0.17.3".into(),
            source_chunk_count: doc_count,
            source_hash_blake3: "deadbeef".into(),
            semantic_input_contract: None,
            source_policy_fingerprint: None,
            dense_payload_blake3: None,
            dense_payload_identity: None,
            embedder_model: "none".into(),
            embedder_url_hash: "none".into(),
            embedder_dim: 0,
            embedder_distance: "cosine".into(),
            dense_count: 0,
            dense_kind: "none".into(),
            lexical_commit_id: commit.0,
            lexical_doc_count: doc_count,
            build_started_at: now,
            build_completed_at: now,
            build_wall_seconds: 0,
            fusion_algorithm: "rrf".into(),
            fusion_k: 60,
        };
        manifest
            .write_to_path(&gen_dir.join("manifest.json"))
            .expect("write manifest");

        let tantivy_dir = gen_dir.join(TANTIVY_INDEX_DIR);
        let meta_lock = tantivy_dir.join(".tantivy-meta.lock");
        if meta_lock.exists() {
            std::fs::remove_file(&meta_lock).expect("remove lock");
        }
        for entry in std::fs::read_dir(&tantivy_dir).expect("read tantivy_dir") {
            let path = entry.expect("entry").path();
            if path.is_file() {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
                    .expect("chmod file 0444");
            }
        }
        std::fs::set_permissions(&tantivy_dir, std::fs::Permissions::from_mode(0o555))
            .expect("chmod dir 0555");

        let search_res = try_lexical_search_native(
            &root,
            "model sailboat assembly diagram",
            5,
            None,
            None,
            None,
            None,
        );
        let lock_created = meta_lock.exists();

        // Restore dir write permission so we can test unreadable meta.json and clean up.
        std::fs::set_permissions(&tantivy_dir, std::fs::Permissions::from_mode(0o755))
            .expect("restore dir perms");
        for entry in std::fs::read_dir(&tantivy_dir).expect("read tantivy_dir") {
            let path = entry.expect("entry").path();
            if path.is_file() {
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))
                    .expect("restore file perms");
            }
        }

        let outcome = search_res
            .expect("read-only published generation must be searchable")
            .outcome;
        assert_eq!(outcome.results.len(), 1);
        assert!(
            !lock_created,
            "read-only lexical search must not create .tantivy-meta.lock"
        );

        // Now block read access to meta.json and verify we classify it as
        // index_access_denied rather than index_corrupt (skip if running as root).
        let meta_path = tantivy_dir.join("meta.json");
        std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o000))
            .expect("chmod meta.json 0000");
        let actually_unreadable = std::fs::File::open(&meta_path).is_err();
        let blocked_res = if actually_unreadable {
            Some(try_lexical_search_native(
                &root,
                "model sailboat assembly diagram",
                5,
                None,
                None,
                None,
                None,
            ))
        } else {
            None
        };
        std::fs::set_permissions(&meta_path, std::fs::Permissions::from_mode(0o644))
            .expect("restore meta.json perms");
        let _ = std::fs::remove_dir_all(&root);

        if let Some(res) = blocked_res {
            let err = res.expect_err("unreadable meta.json must fail closed");
            assert_eq!(
                err.kind(),
                "index_access_denied",
                "expected index_access_denied, got {} ({})",
                err.kind(),
                err.reason()
            );
            assert!(!err.allows_filesystem_fallback());
        }
    }

    /// Legacy semantic label with NO hybrid manifest evidence must render as
    /// explicit unknown — never as a healthy `index=hybrid fallback=none`.
    #[test]
    fn semantic_status_line_marks_backend_and_index() {
        let retrieval = semantic_retrieval_outcome("embedded_semantic", None, 11_237, 0, false);
        let line = render_semantic_status_line(
            "embedded_semantic",
            Some("F2LLM-v2-0.6B.Q4_K_M.gguf"),
            &retrieval,
            None,
        );
        assert!(line.contains("backend=embedded_semantic"));
        assert!(
            line.contains("index=unknown") && line.contains("completeness=unknown"),
            "no execution evidence must render as unknown, not hybrid: {line}"
        );
        assert!(
            line.contains("fallback=execution_evidence_missing"),
            "line was: {line}"
        );
        assert!(line.contains("model=F2LLM-v2-0.6B.Q4_K_M.gguf"));
        assert!(
            line.contains("loctree_scope_safe=false"),
            "unknown execution must not claim scope safety: {line}"
        );
    }

    /// Patch 3 / Bug B+ observability: the dense-only degraded path must NOT
    /// render as a healthy hybrid query. It must say so out loud (operator
    /// sees the quality drop), not silently claim `index=hybrid fallback=none`.
    #[test]
    fn semantic_status_line_flags_dense_only_as_degraded() {
        let retrieval = semantic_retrieval_outcome("semantic_dense_only", None, 227_290, 5, false);
        let line = render_semantic_status_line(
            "semantic_dense_only",
            Some("qwen3-embedding-8b"),
            &retrieval,
            None,
        );
        assert!(line.contains("backend=semantic_dense_only"));
        assert!(
            !line.contains("index=hybrid"),
            "dense-only must not claim index=hybrid: {line}"
        );
        assert!(
            !line.contains("fallback=none"),
            "dense-only is a fallback; must not claim fallback=none: {line}"
        );
        assert!(
            line.contains("degraded") && line.contains("fallback=hybrid_unavailable"),
            "dense-only must surface degraded status explicitly: {line}"
        );
        assert!(line.contains("completeness=degraded"), "line was: {line}");
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn known_stale_scope_survives_combination_with_an_unknown_scope() {
        let unknown = HybridRetrievalStatus {
            generation_id: "legacy".into(),
            corpus_freshness: "unknown".into(),
            freshness_reason: "missing_policy_fingerprint",
            source_chunk_count: 1,
            dense_count: 1,
            lexical_doc_count: 1,
            fusion_algorithm: "rrf".into(),
            dense_kind: aicx_retrieve::MMAP_DENSE_KIND.into(),
        };
        let stale = HybridRetrievalStatus {
            generation_id: "modified".into(),
            corpus_freshness: "stale".into(),
            freshness_reason: "source_fingerprint_changed",
            ..unknown.clone()
        };
        let combined = merge_hybrid_statuses(&[unknown, stale]).unwrap();
        assert_eq!(combined.corpus_freshness, "stale");
        assert_eq!(combined.freshness_reason, "source_fingerprint_changed");
        assert_eq!(combined.source_chunk_count, 2);
    }

    #[test]
    fn semantic_status_line_marks_hybrid_global_project_scope() {
        let status = HybridRetrievalStatus {
            corpus_freshness: "current".into(),
            freshness_reason: "source_fingerprint_matches",
            generation_id: "g-global".to_string(),
            source_chunk_count: 259_007,
            dense_count: 259_007,
            lexical_doc_count: 258_990,
            fusion_algorithm: "rrf".to_string(),
            dense_kind: aicx_retrieve::MMAP_DENSE_KIND.to_string(),
        };
        let retrieval = semantic_retrieval_outcome(
            BACKEND_HYBRID_RRF_GLOBAL_SCOPED,
            Some(&status),
            259_007,
            10,
            false,
        );
        let line = render_semantic_status_line(
            BACKEND_HYBRID_RRF_GLOBAL_SCOPED,
            Some("qwen3-embedding:8b"),
            &retrieval,
            Some(&status),
        );

        assert!(line.contains("backend=hybrid_rrf_global_scoped"));
        assert!(line.contains("index=hybrid"));
        assert!(line.contains("fallback=none"));
        assert!(line.contains("completeness=complete"));
        assert!(line.contains("scope=global_project_filter"));
        assert!(
            !line.contains("degraded"),
            "global-scoped hybrid search should not claim degraded dense-only: {line}"
        );
    }

    /// World-model contract: the typed mapping refuses to invent execution
    /// evidence. Legacy semantic success without a manifest is unknown, the
    /// dense-only label is degraded with a reason, hybrid+manifest is complete.
    #[test]
    fn semantic_retrieval_outcome_maps_evidence_not_labels_to_health() {
        let legacy = semantic_retrieval_outcome("embedded_semantic", None, 100, 5, false);
        assert_eq!(legacy.completeness, RetrievalCompleteness::Unknown);
        assert_eq!(legacy.executed_path, ExecutedPath::None);

        let dense = semantic_retrieval_outcome(BACKEND_SEMANTIC_DENSE_ONLY, None, 1000, 5, false);
        assert_eq!(dense.completeness, RetrievalCompleteness::Degraded);
        assert_eq!(dense.executed_path, ExecutedPath::DenseOnly);
        assert!(
            dense
                .fallback_reason
                .as_deref()
                .unwrap()
                .starts_with("hybrid_unavailable")
        );

        let status = HybridRetrievalStatus {
            corpus_freshness: "current".into(),
            freshness_reason: "source_fingerprint_matches",
            generation_id: "g".to_string(),
            source_chunk_count: 10,
            dense_count: 10,
            lexical_doc_count: 10,
            fusion_algorithm: "rrf".to_string(),
            dense_kind: aicx_retrieve::MMAP_DENSE_KIND.to_string(),
        };
        let hybrid = semantic_retrieval_outcome(BACKEND_HYBRID_RRF, Some(&status), 10, 3, false);
        assert_eq!(hybrid.completeness, RetrievalCompleteness::Complete);
        assert_eq!(hybrid.executed_path, ExecutedPath::HybridFusion);
        assert_eq!(hybrid.fallback_reason, None);
    }

    fn lexical_without_dense() -> HybridRetrievalStatus {
        HybridRetrievalStatus {
            corpus_freshness: "current".into(),
            freshness_reason: "source_fingerprint_matches",
            generation_id: "g-lexical".to_string(),
            source_chunk_count: 10,
            dense_count: 0,
            lexical_doc_count: 10,
            fusion_algorithm: "rrf".to_string(),
            dense_kind: "optional_not_built".to_string(),
        }
    }

    /// Configured cloud/native search with no dense data must not claim the
    /// operator asked for lexical-only. An explicit lexical request still does.
    #[test]
    fn configured_semantic_without_dense_is_not_operator_requested() {
        let status = lexical_without_dense();
        let wants = SemanticRetrievalRequest {
            explicit_lexical: false,
            embedder_wants_semantic: true,
        };
        let retrieval =
            semantic_retrieval_outcome_for(BACKEND_LEXICAL, Some(&status), 10, 1, false, wants);
        let line = render_semantic_status_line(BACKEND_LEXICAL, None, &retrieval, Some(&status));
        assert!(
            line.contains("fallback=semantic_not_built"),
            "configured semantic with no dense must say so: {line}"
        );
        assert!(line.contains("index=none"), "line was: {line}");
        assert!(
            !line.contains("fallback=operator_requested"),
            "line was: {line}"
        );
        assert_eq!(retrieval.executed_path, ExecutedPath::LexicalOnly);
        assert_eq!(retrieval.requested_mode, RequestedMode::Hybrid);
        assert_eq!(retrieval.completeness, RetrievalCompleteness::Degraded);
        assert_eq!(semantic_index_hint(&retrieval), Some(SEMANTIC_INDEX_HINT));

        let once = attach_semantic_index_hint(r#"{"ok":true}"#.to_string(), &retrieval).unwrap();
        let twice = attach_semantic_index_hint(once.clone(), &retrieval).unwrap();
        assert_eq!(once, twice, "the hint is attached once");
        assert_eq!(once.matches("semantic_index_hint").count(), 1);
        assert!(once.contains(SEMANTIC_INDEX_HINT));

        let explicit = semantic_retrieval_outcome_for(
            BACKEND_LEXICAL,
            Some(&status),
            10,
            1,
            false,
            SemanticRetrievalRequest {
                explicit_lexical: true,
                embedder_wants_semantic: true,
            },
        );
        let explicit_line =
            render_semantic_status_line(BACKEND_LEXICAL, None, &explicit, Some(&status));
        assert!(
            explicit_line.contains("fallback=operator_requested"),
            "explicit lexical request keeps operator_requested: {explicit_line}"
        );
        assert_eq!(explicit.executed_path, ExecutedPath::LexicalOnly);
        assert_eq!(explicit.requested_mode, RequestedMode::Lexical);
        assert_eq!(semantic_index_hint(&explicit), None);
        let plain = attach_semantic_index_hint(r#"{"ok":true}"#.to_string(), &explicit).unwrap();
        assert!(!plain.contains("semantic_index_hint"));

        let unflagged = semantic_retrieval_outcome(BACKEND_LEXICAL, Some(&status), 10, 1, false);
        let unflagged_line =
            render_semantic_status_line(BACKEND_LEXICAL, None, &unflagged, Some(&status));
        assert!(
            unflagged_line.contains("fallback=operator_requested"),
            "callers that do not pass a semantic request keep the old label: {unflagged_line}"
        );
    }

    /// Project-filter queries use the global `_all` generation with metadata
    /// pushdown when the project shard is absent.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn project_bucket_missing_falls_back_to_global_with_filter() {
        let dir =
            std::env::temp_dir().join(format!("aicx-semantic-global-scope-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let project_index_path = dir.join("example_olive").join("embeddings.ndjson");
        let all_index_path = dir.join("_all").join("embeddings.ndjson");
        std::fs::create_dir_all(all_index_path.parent().unwrap()).expect("create all bucket");
        std::fs::write(&all_index_path, "{}\n").expect("touch all index");

        let scope = select_semantic_bucket_scope(
            Some("example/olive"),
            project_index_path.clone(),
            all_index_path.clone(),
        )
        .expect("global fallback");

        assert_eq!(scope.index_path, all_index_path);
        assert_eq!(scope.index_project, None);
        assert_eq!(scope.retrieval_project_filter, Some("example/olive"));
        assert!(scope.used_global_project_scope);

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Global `_all` is preferred over a project shard when both exist.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn global_bucket_preferred_over_project_shard() {
        let dir =
            std::env::temp_dir().join(format!("aicx-project-shard-select-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project_index_path = dir.join("target").join("embeddings.ndjson");
        let all_index_path = dir.join("_all").join("embeddings.ndjson");
        std::fs::create_dir_all(project_index_path.parent().unwrap()).expect("project dir");
        std::fs::create_dir_all(all_index_path.parent().unwrap()).expect("global dir");
        std::fs::write(&project_index_path, "target\n").expect("project index");
        std::fs::write(&all_index_path, "foreign\n").expect("global index");

        let scope = select_semantic_bucket_scope(
            Some("example/target"),
            project_index_path,
            all_index_path.clone(),
        )
        .expect("global preferred");

        assert_eq!(scope.index_path, all_index_path);
        assert_eq!(scope.index_project, None);
        assert_eq!(scope.retrieval_project_filter, Some("example/target"));
        assert!(scope.used_global_project_scope);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn global_shard_budget_is_explicit_and_reports_saturation() {
        let projects: Vec<String> = (0..GLOBAL_SHARD_BUDGET + 1)
            .map(|index| format!("org/project-{index:02}"))
            .collect();
        let (selected, saturated) = bounded_global_shards(&projects);

        assert_eq!(selected.len(), GLOBAL_SHARD_BUDGET);
        assert!(saturated, "an omitted shard must make retrieval partial");
        assert_eq!(selected[0], "org/project-00");
        assert_eq!(selected[GLOBAL_SHARD_BUDGET - 1], "org/project-15");
    }

    /// A published but corrupt manifest is a typed stale-generation error.
    /// The caller propagates this error and may only use the primary NDJSON
    /// path when the operator explicitly chose --legacy-dense.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn corrupt_published_manifest_fails_before_any_adapter_is_opened() {
        let dir = std::env::temp_dir().join(format!(
            "aicx-corrupt-retrieval-manifest-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("tempdir");
        let manifest_path = dir.join("manifest.json");
        std::fs::write(&manifest_path, b"{not-json").expect("corrupt manifest");
        let info = crate::embedder::EmbeddingModelInfo {
            model_id: "test-model".to_string(),
            dimension: 3,
            backend: "test".to_string(),
            profile: aicx_embeddings::EmbeddingProfile::Base,
            source: aicx_embeddings::NativeEmbeddingSource::ExplicitPath(dir.join("model.gguf")),
        };

        let err = load_hybrid_index(&manifest_path, &info)
            .expect_err("corrupt published manifest must fail closed");
        assert!(matches!(err, SemanticError::RetrievalManifestStale { .. }));
        assert!(err.reason().contains("could not read retrieval manifest"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// When dense-only fallback queries the global `_all` index,
    /// project filtering must happen inside retrieval before top-N selection. A
    /// very close hit from another project must not crowd out the requested
    /// project.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn dense_only_global_index_project_filter_is_strict_before_limit() {
        use crate::vector_index::{IndexEntry, IndexHeader};
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "aicx-dense-only-project-filter-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let olive_chunk = dir.join("olive.md");
        let other_chunk = dir.join("other.md");
        std::fs::write(&olive_chunk, "olive oil batch inventory").expect("write olive");
        std::fs::write(&other_chunk, "other project with near identical embedding")
            .expect("write other");

        let header = IndexHeader {
            schema_version: "1".to_string(),
            model_id: "test-model".to_string(),
            model_profile: "test".to_string(),
            dimension: 3,
            generated_at: "2026-06-03T00:00:00Z".to_string(),
            entry_count: 2,
        };
        let mk_entry =
            |id: &str, project: &str, path: &std::path::Path, emb: Vec<f32>| IndexEntry {
                id: id.to_string(),
                project: project.to_string(),
                agent: "claude".to_string(),
                date: "20260603".to_string(),
                path: path.to_path_buf(),
                kind: "conversations".to_string(),
                session_id: format!("sess-{id}"),
                frame_kind: Some("agent_reply".to_string()),
                cwd: None,
                embedding: emb,
            };
        let other = mk_entry(
            "other-hit",
            "example/other",
            &other_chunk,
            vec![1.0, 0.0, 0.0],
        );
        let other_bad_dim = mk_entry(
            "other-bad-dim",
            "example/other",
            &other_chunk,
            vec![1.0, 0.0],
        );
        let olive = mk_entry(
            "olive-hit",
            "example/olive",
            &olive_chunk,
            vec![0.8, 0.2, 0.0],
        );
        let index_path = dir.join("embeddings.ndjson");
        {
            let mut f = std::fs::File::create(&index_path).expect("create index");
            writeln!(f, "{}", serde_json::to_string(&header).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&other).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&other_bad_dim).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&olive).unwrap()).unwrap();
        }

        let query = vec![1.0_f32, 0.0, 0.0];
        let outcome = query_dense_only_from_primary(
            &index_path,
            &query,
            3,
            1,
            test_semantic_filters(Some("example/olive")),
            "test-model",
            false,
        )
        .expect("dense-only global query should retain requested project hits");

        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].project, "example/olive");
        assert!(
            outcome.results[0].label.contains("olive-hit"),
            "expected requested project hit, got {}",
            outcome.results[0].label
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn dense_only_missing_project_is_true_empty_not_empty_index() {
        use crate::vector_index::{IndexEntry, IndexHeader};
        use std::io::Write;

        let dir =
            std::env::temp_dir().join(format!("aicx-dense-only-true-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let chunk_path = dir.join("other.md");
        std::fs::write(&chunk_path, "other project").expect("write chunk");
        let index_path = dir.join("embeddings.ndjson");
        let header = IndexHeader {
            schema_version: "1".to_string(),
            model_id: "test-model".to_string(),
            model_profile: "test".to_string(),
            dimension: 3,
            generated_at: "2026-07-22T00:00:00Z".to_string(),
            entry_count: 1,
        };
        let entry = IndexEntry {
            id: "other-hit".to_string(),
            project: "foreign/project".to_string(),
            agent: "codex".to_string(),
            date: "20260722".to_string(),
            path: chunk_path,
            kind: "conversations".to_string(),
            session_id: "session-other".to_string(),
            frame_kind: Some("agent_reply".to_string()),
            cwd: None,
            embedding: vec![1.0, 0.0, 0.0],
        };
        {
            let mut file = std::fs::File::create(&index_path).expect("create index");
            writeln!(file, "{}", serde_json::to_string(&header).unwrap()).unwrap();
            writeln!(file, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
        }

        let outcome = query_dense_only_from_primary(
            &index_path,
            &[1.0, 0.0, 0.0],
            3,
            5,
            test_semantic_filters(Some("target/project")),
            "test-model",
            true,
        )
        .expect("missing project inside a populated global index is a true empty outcome");

        assert!(outcome.results.is_empty());
        assert_eq!(outcome.scanned, 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Patch 3 / Bug B+: when the hybrid stack is unavailable, semantic
    /// search must degrade to dense-only ranking over the PRIMARY committed
    /// index instead of hard-failing. This proves the dense leg reads the
    /// committed `embeddings.ndjson` directly, ranks by cosine, labels itself
    /// `semantic_dense_only`, and surfaces the closest embedding first.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn dense_only_from_primary_ranks_by_cosine_without_hybrid() {
        use crate::vector_index::{IndexEntry, IndexHeader};
        use std::io::Write;

        let dir =
            std::env::temp_dir().join(format!("aicx-dense-only-ranks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let chunk_a = dir.join("a.md");
        let chunk_b = dir.join("b.md");
        std::fs::write(&chunk_a, "alpha chunk body about the noise filter").expect("write a");
        std::fs::write(&chunk_b, "beta chunk body about something unrelated").expect("write b");

        let header = IndexHeader {
            schema_version: "1".to_string(),
            model_id: "test-model".to_string(),
            model_profile: "test".to_string(),
            dimension: 3,
            generated_at: "2026-06-01T00:00:00Z".to_string(),
            entry_count: 2,
        };
        let mk_entry = |id: &str, path: &std::path::Path, emb: Vec<f32>| IndexEntry {
            id: id.to_string(),
            project: "test/repo".to_string(),
            agent: "claude".to_string(),
            date: "20260601".to_string(),
            path: path.to_path_buf(),
            kind: "conversations".to_string(),
            session_id: format!("sess-{id}"),
            frame_kind: Some("agent_reply".to_string()),
            cwd: None,
            embedding: emb,
        };
        let entry_a = mk_entry("chunk-a", &chunk_a, vec![1.0, 0.0, 0.0]);
        let entry_b = mk_entry("chunk-b", &chunk_b, vec![0.0, 1.0, 0.0]);

        let index_path = dir.join("embeddings.ndjson");
        {
            let mut f = std::fs::File::create(&index_path).expect("create index");
            writeln!(f, "{}", serde_json::to_string(&header).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&entry_a).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&entry_b).unwrap()).unwrap();
        }

        // Query closest to entry_a's [1, 0, 0].
        let query = vec![0.9_f32, 0.1, 0.0];
        let outcome = query_dense_only_from_primary(
            &index_path,
            &query,
            3,
            10,
            test_semantic_filters(None),
            "test-model",
            false,
        )
        .expect("dense-only query should succeed on a valid primary index");

        assert_eq!(
            outcome.backend_label, "semantic_dense_only",
            "dense-only path must label itself explicitly, not as hybrid"
        );
        assert!(
            !outcome.results.is_empty(),
            "a valid dense index must yield at least one hit"
        );
        assert!(
            outcome.results[0].label.contains("chunk-a"),
            "closest embedding (chunk-a) must rank first, got label: {}",
            outcome.results[0].label
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn dense_only_global_scope_labels_backend_explicitly() {
        use crate::vector_index::{IndexEntry, IndexHeader};
        use std::io::Write;

        let dir =
            std::env::temp_dir().join(format!("aicx-dense-only-all-label-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let chunk_path = dir.join("olive.md");
        std::fs::write(&chunk_path, "olive fallback chunk").expect("write chunk");
        let index_path = dir.join("embeddings.ndjson");

        let header = IndexHeader {
            schema_version: "1".to_string(),
            model_id: "test-model".to_string(),
            model_profile: "test".to_string(),
            dimension: 3,
            generated_at: "2026-06-04T00:00:00Z".to_string(),
            entry_count: 1,
        };
        let entry = IndexEntry {
            id: "olive-hit".to_string(),
            project: "example/olive".to_string(),
            agent: "claude".to_string(),
            date: "20260604".to_string(),
            path: chunk_path,
            kind: "conversations".to_string(),
            session_id: "sess-olive-hit".to_string(),
            frame_kind: Some("agent_reply".to_string()),
            cwd: None,
            embedding: vec![1.0, 0.0, 0.0],
        };

        {
            let mut f = std::fs::File::create(&index_path).expect("create index");
            writeln!(f, "{}", serde_json::to_string(&header).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
        }

        let outcome = query_dense_only_from_primary(
            &index_path,
            &[1.0, 0.0, 0.0],
            3,
            10,
            test_semantic_filters(Some("example/olive")),
            "test-model",
            true,
        )
        .expect("dense-only global scoped query should succeed");

        assert_eq!(
            outcome.backend_label,
            BACKEND_SEMANTIC_DENSE_ONLY_GLOBAL_SCOPED
        );
        assert!(
            outcome.results[0]
                .label
                .starts_with("dense_only_global_scoped:"),
            "global-scoped hit label should be explicit, got {}",
            outcome.results[0].label
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Dense-only retrieval must surface a dimension mismatch after a model
    /// change, before attempting cosine similarity.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn dense_only_rejects_dimension_mismatch_instead_of_ranking_garbage() {
        use crate::vector_index::{IndexEntry, IndexHeader};
        use std::io::Write;

        let dir = std::env::temp_dir().join(format!(
            "aicx-dense-only-dimmismatch-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let chunk = dir.join("c.md");
        std::fs::write(&chunk, "body").expect("write");

        // Committed index was built at dimension 2 (older model)...
        let header = IndexHeader {
            schema_version: "1".to_string(),
            model_id: "old-2d-model".to_string(),
            model_profile: "test".to_string(),
            dimension: 2,
            generated_at: "2026-06-01T00:00:00Z".to_string(),
            entry_count: 1,
        };
        let entry = IndexEntry {
            id: "c".to_string(),
            project: "test/repo".to_string(),
            agent: "claude".to_string(),
            date: "20260601".to_string(),
            path: chunk.clone(),
            kind: "conversations".to_string(),
            session_id: "s".to_string(),
            frame_kind: None,
            cwd: None,
            embedding: vec![1.0, 0.0],
        };
        let index_path = dir.join("embeddings.ndjson");
        {
            let mut f = std::fs::File::create(&index_path).unwrap();
            writeln!(f, "{}", serde_json::to_string(&header).unwrap()).unwrap();
            writeln!(f, "{}", serde_json::to_string(&entry).unwrap()).unwrap();
        }

        // ...but the current embedder is dimension 3.
        let query = vec![1.0_f32, 0.0, 0.0];
        let err = query_dense_only_from_primary(
            &index_path,
            &query,
            3,
            10,
            test_semantic_filters(None),
            "qwen3-3d",
            false,
        )
        .expect_err("dimension mismatch must error, not rank cross-model garbage");
        assert_eq!(
            err.kind(),
            "dimension_mismatch",
            "expected dimension_mismatch, got kind={} reason={}",
            err.kind(),
            err.reason()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A committed index with a header but zero data rows must surface
    /// EmptyIndex (actionable), never panic or return an empty-but-Ok outcome.
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    #[test]
    fn dense_only_empty_index_is_typed_error_not_panic() {
        use crate::vector_index::IndexHeader;
        use std::io::Write;

        let dir =
            std::env::temp_dir().join(format!("aicx-dense-only-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let header = IndexHeader {
            schema_version: "1".to_string(),
            model_id: "m".to_string(),
            model_profile: "test".to_string(),
            dimension: 3,
            generated_at: "2026-06-01T00:00:00Z".to_string(),
            entry_count: 0,
        };
        let index_path = dir.join("embeddings.ndjson");
        {
            let mut f = std::fs::File::create(&index_path).unwrap();
            writeln!(f, "{}", serde_json::to_string(&header).unwrap()).unwrap();
        }

        let query = vec![1.0_f32, 0.0, 0.0];
        let err = query_dense_only_from_primary(
            &index_path,
            &query,
            3,
            10,
            test_semantic_filters(None),
            "m",
            false,
        )
        .expect_err("empty committed index must error");
        assert_eq!(err.kind(), "empty_index");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fake_hit(rank: usize, date: &str, agent: &str, score: u8) -> FuzzyResult {
        fake_hit_with_frame(rank, date, agent, score, None, vec![format!("rank {rank}")])
    }

    fn fake_hit_with_frame(
        rank: usize,
        date: &str,
        agent: &str,
        score: u8,
        frame_kind: Option<&str>,
        matched_lines: Vec<String>,
    ) -> FuzzyResult {
        FuzzyResult {
            file: format!("rank-{rank}.md"),
            path: format!("rank-{rank}.md"),
            project: "test/repo".to_string(),
            kind: "conversations".to_string(),
            frame_kind: frame_kind.map(ToString::to_string),
            agent: agent.to_string(),
            date: date.to_string(),
            timestamp: None,
            score,
            label: format!("test:{rank}"),
            density: 0.5,
            matched_lines,
            session_id: None,
            cwd: None,
            retrieved_project_tier: None,
            lexical_echo_only: false,
        }
    }

    #[test]
    fn default_semantic_quality_drops_machine_frames_and_recovers_human_hits() {
        let pool = vec![
            fake_hit_with_frame(
                0,
                "2026-06-01",
                "codex",
                99,
                Some("tool_call"),
                vec!["[12:00:00] tool: id: toolu_01abc".to_string()],
            ),
            fake_hit_with_frame(
                1,
                "2026-06-01",
                "codex",
                98,
                Some("system_note"),
                vec![r#"[12:00:01] system: {"last_token_usage":{"input_tokens":123}}"#.to_string()],
            ),
            fake_hit_with_frame(
                2,
                "2026-06-01",
                "claude",
                82,
                Some("user_msg"),
                vec!["[12:00:02] user: dodaj do modelu mast fittings (śruby i obejmy)".to_string()],
            ),
            fake_hit_with_frame(
                3,
                "2026-06-01",
                "claude",
                81,
                Some("agent_reply"),
                vec!["[12:00:03] assistant: brass mast fittings fit both models".to_string()],
            ),
        ];

        let filtered = apply_default_semantic_quality(pool, "mast fittings", None);
        let frames: Vec<Option<&str>> = filtered
            .iter()
            .map(|result| result.frame_kind.as_deref())
            .collect();

        assert_eq!(
            frames,
            vec![Some("user_msg"), Some("agent_reply")],
            "default operator search should hide machine frames from top results"
        );
        assert!(
            filtered[0].score > 82,
            "literal human match should get a quality boost, got {}",
            filtered[0].score
        );
    }

    #[test]
    fn default_semantic_quality_prioritizes_hyphenated_anchor_overlap() {
        let pool = vec![
            fake_hit_with_frame(
                0,
                "2026-06-01",
                "codex",
                93,
                Some("agent_reply"),
                vec![
                    "[10:00:00] assistant: Zmierzę szerokość kadłuba i dobiorę długość wiosła."
                        .to_string(),
                ],
            ),
            fake_hit_with_frame(
                1,
                "2026-06-01",
                "claude",
                68,
                Some("agent_reply"),
                vec![
                    "[10:01:00] assistant: W katalogu sail i trim są osobno. Formularz ma nazwę trim-sail-chart."
                        .to_string(),
                ],
            ),
        ];

        let filtered = apply_default_semantic_quality(pool, "sail-trim gdzie jest tabelka?", None);

        assert_eq!(
            filtered[0].label, "test:1",
            "hyphenated query anchors should beat higher dense-score vibe matches"
        );
        assert!(
            filtered[0].score > filtered[1].score,
            "anchor-bearing hit should outrank no-anchor hit: {filtered:?}"
        );
    }

    #[test]
    fn default_semantic_quality_prioritizes_underscore_anchor_overlap() {
        let pool = vec![
            fake_hit_with_frame(
                0,
                "2026-06-01",
                "codex",
                91,
                Some("agent_reply"),
                vec!["[10:00:00] assistant: hull color and paint finish".to_string()],
            ),
            fake_hit_with_frame(
                1,
                "2026-06-01",
                "claude",
                64,
                Some("agent_reply"),
                vec![
                    "[10:01:00] assistant: Set mast_height in millimeters before cutting the spar."
                        .to_string(),
                ],
            ),
        ];

        let filtered = apply_default_semantic_quality(pool, "mast_height hull length", None);

        assert_eq!(
            filtered[0].label, "test:1",
            "underscore/code-ish anchors should carry lexical evidence weight"
        );
    }

    #[test]
    fn default_semantic_quality_prioritizes_digit_code_anchor_overlap() {
        let pool = vec![
            fake_hit_with_frame(
                0,
                "2026-06-01",
                "codex",
                88,
                Some("agent_reply"),
                vec!["[10:00:00] assistant: pier-a and pier-b have matching ladders".to_string()],
            ),
            fake_hit_with_frame(
                1,
                "2026-06-01",
                "claude",
                57,
                Some("agent_reply"),
                vec![
                    "[10:01:00] assistant: pier-b uses sonar3 depth readings for the tide chart"
                        .to_string(),
                ],
            ),
        ];

        let filtered = apply_default_semantic_quality(pool, "sonar3-depth pier-b pier-a", None);

        assert_eq!(
            filtered[0].label, "test:1",
            "digit/code anchors should prevent generic pier mentions from winning"
        );
    }

    #[test]
    fn default_semantic_quality_prefers_answer_like_agent_reply_over_anchor_echo() {
        let pool = vec![
            fake_hit_with_frame(
                0,
                "2026-06-01",
                "codex",
                76,
                Some("user_msg"),
                vec![
                    "[10:00:00] user: Czy w zestawie jest jeszcze jedna karta trim-sail-chart?"
                        .to_string(),
                ],
            ),
            fake_hit_with_frame(
                1,
                "2026-06-01",
                "claude",
                60,
                Some("agent_reply"),
                vec![
                    "[10:01:00] assistant: Chodzi o ustawienie żagla przy bocznym wietrze. Odczytaj kąt z karty trim-sail-chart i przesuń zaczep na drugi otwór."
                        .to_string(),
                ],
            ),
        ];

        let filtered = apply_default_semantic_quality(pool, "sail-trim gdzie szukać tabeli?", None);

        assert_eq!(
            filtered[0].label, "test:1",
            "answer-like agent replies with the same anchor evidence should beat short anchor echoes"
        );
    }

    #[test]
    fn explicit_frame_kind_keeps_requested_machine_frame() {
        let pool = vec![
            fake_hit_with_frame(
                0,
                "2026-06-01",
                "codex",
                92,
                Some("tool_call"),
                vec!["[12:00:00] tool: rg frame_kind".to_string()],
            ),
            fake_hit_with_frame(
                1,
                "2026-06-01",
                "codex",
                80,
                Some("user_msg"),
                vec!["[12:00:03] user: frame kind please".to_string()],
            ),
        ];

        let filtered =
            apply_default_semantic_quality(pool, "frame_kind", Some(FrameKind::ToolCall));

        assert!(
            filtered
                .iter()
                .any(|result| result.frame_kind.as_deref() == Some("tool_call")),
            "explicit frame-kind search must still allow tool_call results"
        );
    }

    #[test]
    fn default_semantic_quality_expands_examined_pool_without_user_filters() {
        let filters = SemanticSearchFilters::default();

        assert_eq!(
            semantic_fetch_limit(10, None, &filters),
            10 * FILTER_EXAMINED_CAP_RATIO,
            "default human-facing quality gate needs a wider pool than the displayed limit"
        );
        assert_eq!(
            semantic_fetch_limit(10, Some(FrameKind::ToolCall), &filters),
            10,
            "explicit frame-kind queries should not pay the default quality-pool expansion"
        );
    }

    #[test]
    fn candidate_metadata_filters_compose_agent_and_date_before_ranking() {
        let filters = SemanticSearchFilters {
            agent: Some("codex".to_string()),
            date_lo: Some("2026-07-20".to_string()),
            date_hi: Some("2026-07-22".to_string()),
            ..Default::default()
        };

        assert!(semantic_candidate_metadata_matches(
            &serde_json::json!({"agent": "codex", "date": "20260721"}),
            &filters,
        ));
        assert!(!semantic_candidate_metadata_matches(
            &serde_json::json!({"agent": "claude", "date": "20260721"}),
            &filters,
        ));
        assert!(!semantic_candidate_metadata_matches(
            &serde_json::json!({"agent": "codex", "date": "20260723"}),
            &filters,
        ));

        let exact = hybrid_filters(SemanticRetrievalFilters {
            kind: Some("conversations"),
            frame_kind: Some(FrameKind::AgentReply),
            project: Some("target/project"),
            agent: filters.agent.as_deref(),
            date: Some("2026-07-21"),
            candidate_filters: Some(&filters),
        });
        assert_eq!(
            exact.values.get("project"),
            Some(&serde_json::json!("target/project"))
        );
        assert_eq!(exact.values.get("agent"), Some(&serde_json::json!("codex")));
        assert_eq!(
            exact.values.get("date"),
            Some(&serde_json::json!("20260721"))
        );
    }

    #[test]
    fn copilot_alias_filters_keep_native_provider_identity() {
        for agent in [
            "copilot",
            "copilot-cli",
            "github-copilot",
            "github-copilot-cli",
        ] {
            let filters = SemanticSearchFilters {
                agent: Some(agent.into()),
                ..Default::default()
            };
            assert!(semantic_candidate_metadata_matches(
                &serde_json::json!({"agent": "copilot", "model": "claude-sonnet"}),
                &filters,
            ));
            assert!(!semantic_candidate_metadata_matches(
                &serde_json::json!({"agent": "claude", "model": "claude-sonnet"}),
                &filters,
            ));
            let pushdown = hybrid_filters(SemanticRetrievalFilters {
                kind: None,
                frame_kind: None,
                project: None,
                agent: Some(agent),
                date: None,
                candidate_filters: Some(&filters),
            });
            assert_eq!(
                pushdown.values.get("agent"),
                Some(&serde_json::json!("copilot"))
            );
        }
    }

    /// Bug #31 regression: top-N raw semantic hits sit outside the
    /// filter window, but valid hits exist further down the pool. The
    /// pushdown wrapper must surface the inside-window hits at user
    /// `limit=10`, not silently return zero.
    #[test]
    fn filter_pushdown_recovers_hits_when_top_n_sit_outside_window() {
        // 50-chunk pool: ranks 0..10 dated 2026-05-22 (outside the
        // "since 2026-05-23" window), ranks 10..30 dated 2026-05-23
        // (inside), ranks 30..50 dated 2026-05-21 (also outside).
        let pool: Vec<FuzzyResult> = (0..50)
            .map(|rank| {
                let date = if rank < 10 {
                    "2026-05-22"
                } else if rank < 30 {
                    "2026-05-23"
                } else {
                    "2026-05-21"
                };
                fake_hit(rank, date, "claude", 50)
            })
            .collect();

        // Honesty check: without filters, the pool's top 10 are all
        // outside the 2026-05-23 window — proves the test corpus is
        // shaped to expose the pre-fix bug.
        let untouched =
            apply_semantic_post_filters(pool.clone(), &SemanticSearchFilters::default());
        let pre_fix_top_ten: Vec<&str> =
            untouched.iter().take(10).map(|r| r.date.as_str()).collect();
        assert!(
            pre_fix_top_ten.iter().all(|d| *d == "2026-05-22"),
            "test corpus precondition failed: top-10 should all be 2026-05-22, got {:?}",
            pre_fix_top_ten
        );

        // Pushdown: hours cutoff at 2026-05-23 should retain ranks
        // 10..30 (20 hits), all inside the window.
        let filters = SemanticSearchFilters {
            hours_cutoff: Some("2026-05-23".to_string()),
            ..Default::default()
        };
        let filtered = apply_semantic_post_filters(pool.clone(), &filters);
        assert_eq!(
            filtered.len(),
            20,
            "expected 20 inside-window hits to survive, got {}",
            filtered.len()
        );
        for r in filtered.iter().take(10) {
            assert_eq!(
                r.date.as_str(),
                "2026-05-23",
                "filter survivor outside window: {}",
                r.date
            );
        }

        // No partial diagnostic: matched (20) >= user_limit (10).
        let diag = partial_pushdown_diagnostic(
            filters.is_active(),
            pool.len(),
            filtered.len(),
            10,
            FILTER_EXAMINED_CAP_MIN,
        );
        assert!(
            diag.is_none(),
            "expected no partial diagnostic when limit satisfied, got {diag:?}"
        );
    }

    /// Pool fully examined but filters yield fewer than user limit →
    /// wrapper must emit `filter_yielded_partial` so the caller can
    /// surface "examined the cap, found N < limit" instead of pretending
    /// the corpus is empty.
    #[test]
    fn filter_pushdown_emits_partial_when_cap_examined_under_limit() {
        let user_limit = 10;
        let fetch_limit = FILTER_EXAMINED_CAP_MIN; // 50
        let examined = fetch_limit; // pool returned the full cap
        let matched = 3;

        let diag = partial_pushdown_diagnostic(true, examined, matched, user_limit, fetch_limit)
            .expect("expected partial diagnostic when cap examined and filters under-deliver");
        assert_eq!(diag.kind, "filter_yielded_partial");
        assert_eq!(diag.examined, examined);
        assert_eq!(diag.matched, matched);
        assert_eq!(diag.requested_limit, user_limit);
        assert_eq!(diag.examined_cap_ratio, FILTER_EXAMINED_CAP_RATIO);
    }

    #[test]
    fn inject_filter_pushdown_none_is_byte_preserving_pass_through() {
        let rendered = "{this is intentionally not json";

        let injected = inject_filter_pushdown_diagnostic(rendered, None)
            .expect("None diagnostic should not parse or mutate rendered payload");

        assert_eq!(injected, rendered);
    }

    #[test]
    fn inject_filter_pushdown_some_adds_object_field() {
        let diag = FilterPushdownDiagnostic {
            kind: "filter_yielded_partial",
            examined: 50,
            matched: 3,
            requested_limit: 10,
            examined_cap_ratio: FILTER_EXAMINED_CAP_RATIO,
        };

        let injected = inject_filter_pushdown_diagnostic(r#"{"results":3}"#, Some(&diag))
            .expect("object payload should accept filter_pushdown diagnostic");
        let payload: serde_json::Value =
            serde_json::from_str(&injected).expect("injected payload should remain JSON");

        assert_eq!(payload["results"], 3);
        assert_eq!(payload["filter_pushdown"]["kind"], "filter_yielded_partial");
        assert_eq!(payload["filter_pushdown"]["examined"], 50);
        assert_eq!(payload["filter_pushdown"]["matched"], 3);
        assert_eq!(payload["filter_pushdown"]["requested_limit"], 10);
        assert_eq!(
            payload["filter_pushdown"]["examined_cap_ratio"],
            FILTER_EXAMINED_CAP_RATIO
        );
    }

    #[test]
    fn inject_filter_pushdown_some_leaves_non_object_root_shape() {
        let diag = FilterPushdownDiagnostic {
            kind: "filter_yielded_partial",
            examined: 50,
            matched: 3,
            requested_limit: 10,
            examined_cap_ratio: FILTER_EXAMINED_CAP_RATIO,
        };

        let injected = inject_filter_pushdown_diagnostic(r#"[{"results":3}]"#, Some(&diag))
            .expect("non-object root should still round-trip as JSON");
        let payload: serde_json::Value =
            serde_json::from_str(&injected).expect("round-tripped payload should parse");

        assert!(payload.is_array());
        assert_eq!(payload[0]["results"], 3);
        assert!(payload.get("filter_pushdown").is_none());
    }

    #[test]
    fn inject_filter_pushdown_some_overwrites_existing_field() {
        let diag = FilterPushdownDiagnostic {
            kind: "filter_yielded_partial",
            examined: 100,
            matched: 9,
            requested_limit: 25,
            examined_cap_ratio: FILTER_EXAMINED_CAP_RATIO,
        };

        let injected = inject_filter_pushdown_diagnostic(
            r#"{"filter_pushdown":{"kind":"stale"},"results":9}"#,
            Some(&diag),
        )
        .expect("existing diagnostic field should be replaced by current diagnostic");
        let payload: serde_json::Value =
            serde_json::from_str(&injected).expect("injected payload should remain JSON");

        assert_eq!(payload["filter_pushdown"]["kind"], "filter_yielded_partial");
        assert_eq!(payload["filter_pushdown"]["examined"], 100);
        assert_eq!(payload["filter_pushdown"]["matched"], 9);
        assert_eq!(payload["filter_pushdown"]["requested_limit"], 25);
    }

    /// Short pool (corpus-side exhaustion) is NOT a partial-cap event —
    /// the diagnostic stays silent so the caller can distinguish
    /// "examined cap, still under-delivered" from "corpus genuinely
    /// small" and surface different operator guidance.
    #[test]
    fn filter_pushdown_silent_when_pool_shorter_than_cap() {
        let user_limit = 10;
        let fetch_limit = FILTER_EXAMINED_CAP_MIN;
        let examined = 12; // index ran out of candidates well below the cap
        let matched = 2;

        let diag = partial_pushdown_diagnostic(true, examined, matched, user_limit, fetch_limit);
        assert!(
            diag.is_none(),
            "short-pool exhaustion must not raise the partial-cap diagnostic, got {diag:?}"
        );
    }

    /// Inactive filter set is a pass-through: no diagnostic, no retain
    /// pruning. Verifies the wrapper does not pay any cost when the
    /// caller has no filters to push down.
    #[test]
    fn filter_pushdown_no_filters_is_pass_through() {
        let pool: Vec<FuzzyResult> = (0..5)
            .map(|rank| fake_hit(rank, "2026-05-23", "claude", 50))
            .collect();
        let filters = SemanticSearchFilters::default();
        let filtered = apply_semantic_post_filters(pool.clone(), &filters);
        assert_eq!(filtered.len(), pool.len(), "pass-through must keep all");
        let diag = partial_pushdown_diagnostic(filters.is_active(), 5, 5, 10, 50);
        assert!(diag.is_none());
    }

    /// Date range + agent + score compose correctly inside the wrapper
    /// so the CLI / MCP do not need to re-implement the predicate
    /// stack. Locks the precedence: explicit date range wins over the
    /// `--hours` cutoff (matches legacy ordering preserved by the
    /// wrapper).
    #[test]
    fn filter_pushdown_composes_agent_date_score() {
        let pool = vec![
            fake_hit(0, "2026-05-20", "claude", 80),
            fake_hit(1, "2026-05-22", "claude", 40),
            fake_hit(2, "2026-05-23", "codex", 90),
            fake_hit(3, "2026-05-23", "claude", 90),
            fake_hit(4, "2026-05-24", "claude", 95),
        ];
        let filters = SemanticSearchFilters {
            agent: Some("claude".to_string()),
            score_min: Some(75),
            date_lo: Some("2026-05-23".to_string()),
            date_hi: Some("2026-05-24".to_string()),
            // hours_cutoff is set but ignored because date_lo/hi wins.
            hours_cutoff: Some("2026-05-01".to_string()),
            legacy_dense: false,
            deep: false,
        };
        let filtered = apply_semantic_post_filters(pool, &filters);
        let ids: Vec<&str> = filtered.iter().map(|r| r.label.as_str()).collect();
        assert_eq!(ids, vec!["test:3", "test:4"]);
    }

    #[test]
    fn semantic_status_line_surfaces_hybrid_manifest_counts() {
        let status = HybridRetrievalStatus {
            corpus_freshness: "current".into(),
            freshness_reason: "source_fingerprint_matches",
            generation_id: "g-test".to_string(),
            source_chunk_count: 123,
            dense_count: 123,
            lexical_doc_count: 122,
            fusion_algorithm: "rrf".to_string(),
            dense_kind: aicx_retrieve::MMAP_DENSE_KIND.to_string(),
        };
        let retrieval = semantic_retrieval_outcome("hybrid_rrf", Some(&status), 123, 3, false);
        let line =
            render_semantic_status_line("hybrid_rrf", Some("model"), &retrieval, Some(&status));
        assert!(line.contains("backend=hybrid_rrf"));
        assert!(line.contains("manifest_generation=g-test"));
        assert!(line.contains("source_chunks=123"));
        assert!(line.contains("dense_count=123"));
        assert!(line.contains("dense_kind=exact_mmap_v1"));
        assert!(line.contains("lexical_doc_count=122"));
    }

    #[test]
    fn lexical_winner_joins_hybrid_candidates_before_reranking() {
        let mut lexical = fuzzy(95, "conversations", "2026-11-25", None);
        lexical.path = "lexical-winner".into();
        lexical.project = "loctree/aicx".into();
        lexical.session_id = Some("lexical-winner".into());
        lexical.matched_lines = vec!["The complete matching answer".into()];
        let mut hybrid: Vec<_> = (0..12)
            .map(|n| {
                let mut hit = fuzzy(60, "conversations", "2026-11-20", None);
                hit.path = format!("hybrid-{n}");
                hit.session_id = Some(format!("hybrid-{n}"));
                hit
            })
            .collect();
        merge_lexical_candidates("query", std::slice::from_ref(&lexical), &mut hybrid);
        assert_eq!(hybrid[0].session_id.as_deref(), Some("lexical-winner"));
        assert_eq!(hybrid[0].matched_lines, lexical.matched_lines);
        assert_eq!(hybrid.len(), 12);
    }

    fn stub_manifest(generation_id: &str, dense_count: usize) -> aicx_retrieve::Manifest {
        let now = chrono::Utc::now();
        aicx_retrieve::Manifest {
            schema_version: "3.0".to_string(),
            generation_id: generation_id.to_string(),
            writer_version: String::new(),
            build_id: String::new(),
            source_chunk_count: 10,
            source_hash_blake3: "0".repeat(64),
            semantic_input_contract: None,
            source_policy_fingerprint: None,
            dense_payload_blake3: None,
            dense_payload_identity: None,
            embedder_model: "test-model".to_string(),
            embedder_url_hash: String::new(),
            embedder_dim: 0,
            embedder_distance: "cosine".to_string(),
            dense_count,
            dense_kind: String::new(),
            lexical_commit_id: "commit-1".to_string(),
            lexical_doc_count: 10,
            build_started_at: now,
            build_completed_at: now,
            build_wall_seconds: 1,
            fusion_algorithm: "rrf".to_string(),
            fusion_k: 60,
        }
    }

    #[test]
    fn privacy_policy_recommendation_matches_generation_mode() {
        let mut manifest = stub_manifest("g-lexical", 0);
        let lexical_rec = privacy_policy_recommendation(&manifest);
        assert!(
            lexical_rec.contains("aicx index"),
            "lexical generation should recommend `aicx index`, got: {lexical_rec}"
        );
        assert!(
            !lexical_rec.contains("--semantic"),
            "lexical generation must not push `--semantic`, got: {lexical_rec}"
        );

        manifest.dense_count = 42;
        let dense_rec = privacy_policy_recommendation(&manifest);
        assert!(
            dense_rec.contains("aicx index --semantic"),
            "dense generation should recommend `aicx index --semantic`, got: {dense_rec}"
        );
    }

    #[test]
    fn bounded_freshness_probe_fast_paths_missing_policy_and_warns_on_timeout() {
        let manifest = stub_manifest("g-no-policy", 0);
        assert_eq!(
            bounded_generation_freshness(&manifest),
            ("unknown", "missing_policy_fingerprint")
        );

        let status = HybridRetrievalStatus {
            corpus_freshness: "unknown".into(),
            freshness_reason: "source_probe_timed_out",
            generation_id: "g-timeout".to_string(),
            source_chunk_count: 10,
            dense_count: 0,
            lexical_doc_count: 10,
            fusion_algorithm: "lexical".to_string(),
            dense_kind: String::new(),
        };
        let warning = status
            .freshness_warning()
            .expect("source_probe_timed_out must produce an operator warning");
        assert!(warning.contains("timed out"));
        assert_eq!(status.corpus_freshness, "unknown");
        assert_eq!(status.freshness_reason, "source_probe_timed_out");
    }

    fn policy_manifest(generation_id: &str) -> aicx_retrieve::Manifest {
        let mut manifest = stub_manifest(generation_id, 0);
        manifest.source_policy_fingerprint = Some("policy-a".to_string());
        manifest
    }

    #[test]
    fn freshness_cache_ttl_parses_override_and_keeps_default() {
        assert_eq!(
            freshness_cache_ttl_from(None),
            Duration::from_millis(60_000)
        );
        assert_eq!(
            freshness_cache_ttl_from(Some("1500")),
            Duration::from_millis(1500)
        );
        assert_eq!(
            freshness_cache_ttl_from(Some("  0 ")),
            Duration::from_millis(0)
        );
        assert_eq!(
            freshness_cache_ttl_from(Some("nope")),
            Duration::from_millis(60_000)
        );
    }

    #[test]
    fn concurrent_freshness_callers_share_one_probe() {
        let expected = ("current", "source_fingerprint_matches");
        let harness = FreshnessProbeTest::install(true, expected);
        let manifest = policy_manifest("gen-shared");
        let arrived = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for _ in 0..8 {
                let arrived = Arc::clone(&arrived);
                let manifest = manifest.clone();
                handles.push(scope.spawn(move || {
                    arrived.fetch_add(1, Ordering::SeqCst);
                    bounded_generation_freshness(&manifest)
                }));
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while arrived.load(Ordering::SeqCst) < 8 || harness.entered() < 1 {
                assert!(
                    Instant::now() < deadline,
                    "callers did not reach the shared freshness probe"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(
                harness.starts(),
                1,
                "concurrent callers on one generation started more than one probe"
            );
            harness.release();
            for handle in handles {
                assert_eq!(handle.join().expect("freshness caller"), expected);
            }
        });
        assert_eq!(harness.starts(), 1);
    }

    #[test]
    fn freshness_cache_serves_second_call_within_ttl() {
        let expected = ("current", "source_fingerprint_matches");
        let harness = FreshnessProbeTest::install(false, expected);
        let manifest = policy_manifest("gen-ttl");
        assert_eq!(bounded_generation_freshness(&manifest), expected);
        assert_eq!(bounded_generation_freshness(&manifest), expected);
        assert_eq!(
            harness.starts(),
            1,
            "a second call inside the TTL started a probe"
        );
    }

    #[test]
    fn late_freshness_result_fills_cache_after_timeout() {
        let expected = ("stale", "source_fingerprint_changed");
        let harness = FreshnessProbeTest::install(true, expected);
        harness.set_timeout(Duration::from_millis(40));
        let manifest = policy_manifest("gen-late");
        assert_eq!(
            bounded_generation_freshness(&manifest),
            ("unknown", "source_probe_timed_out")
        );
        harness.wait_entered(1);
        assert_eq!(harness.starts(), 1);
        harness.release();
        harness.wait_idle();
        assert_eq!(freshness_cache_len_for_test(), 1);
        harness.set_timeout(Duration::from_secs(2));
        assert_eq!(bounded_generation_freshness(&manifest), expected);
        assert_eq!(
            harness.starts(),
            1,
            "the late observation must satisfy the next search from cache"
        );
    }

    #[test]
    fn different_generation_starts_its_own_freshness_probe() {
        let expected = ("current", "source_fingerprint_matches");
        let harness = FreshnessProbeTest::install(false, expected);
        let first = policy_manifest("gen-a");
        let mut second = policy_manifest("gen-b");
        assert_eq!(bounded_generation_freshness(&first), expected);
        assert_eq!(harness.starts(), 1);
        assert_eq!(bounded_generation_freshness(&second), expected);
        assert_eq!(
            harness.starts(),
            2,
            "a different generation_id must start its own probe"
        );
        assert_eq!(bounded_generation_freshness(&first), expected);
        assert_eq!(harness.starts(), 2, "the first generation must stay cached");

        second.generation_id = first.generation_id.clone();
        second.source_policy_fingerprint = Some("policy-b".to_string());
        assert_eq!(bounded_generation_freshness(&second), expected);
        assert_eq!(
            harness.starts(),
            3,
            "a different source_policy_fingerprint must start its own probe"
        );

        harness.set_home(PathBuf::from("/tmp/aicx-freshness-home-b"));
        assert_eq!(bounded_generation_freshness(&first), expected);
        assert_eq!(
            harness.starts(),
            4,
            "a different AICX_HOME must start its own probe"
        );
    }

    #[test]
    fn freshness_probe_panic_releases_inflight_marker() {
        let expected = ("current", "source_fingerprint_matches");
        let harness = FreshnessProbeTest::install(false, expected);
        harness.set_panic();
        let manifest = policy_manifest("gen-panic");
        assert_eq!(
            bounded_generation_freshness(&manifest),
            ("unknown", "source_observation_unavailable")
        );
        harness.wait_idle();
        assert_eq!(harness.starts(), 1);
        assert_eq!(
            freshness_cache_len_for_test(),
            0,
            "a panicked probe must not fill the cache"
        );
        assert_eq!(bounded_generation_freshness(&manifest), expected);
        assert_eq!(
            harness.starts(),
            2,
            "the in-flight marker must be clear so the next search can probe again"
        );
    }
}
