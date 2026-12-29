//! Source-driven lexical index.
//!
//! The durable corpus is the session catalog plus live source files. This
//! module parses each cataloged source once, keeps only user/assistant signal,
//! writes at most one readable extract per session, and publishes Tantivy
//! directly. It never reads or writes per-frame store cards or embedding
//! NDJSON intermediates.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::SecondsFormat;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use aicx_parser::engine::scope_evidence::{
    WindowScope, WorkdirEvidence, effective_window_scope, is_tool_call_payload_type,
    normalize_workdir, recorded_workdir, scope_layout_evidence, tool_call_workdirs,
};

use crate::catalog::CatalogEntry;
use crate::importers::codescribe_bus::{
    BusDeliveryLookup, mark_unlinked_delivery, replay_bus_reader,
};
use crate::progress::{Heartbeat, NoopReporter, Phase, Reporter};
use crate::timeline::{FrameKind, TimelineEntry, UtteranceProvenance};
use crate::utterance_classifier::{
    ClassificationBasis, ClassifiedSpan, UtteranceClass, classify_spans,
};
use crate::utterance_register::{RegisterCoverage, RegisterDraft, UtteranceDocument};

mod bounded;
mod semantic;
use semantic::embed_chunks_for_semantic;
pub use semantic::{
    SOURCE_DENSE_CHECKPOINT_DIR, SOURCE_DENSE_CHECKPOINT_SCHEMA, SourceDenseCheckpointHeader,
    SourceDenseCheckpointRow, source_chunk_content_hash, source_dense_checkpoint_path,
};

type AfterSourceReadHook = Arc<dyn Fn(&Path) + Send + Sync>;

thread_local! {
    static AFTER_SOURCE_READ: RefCell<Option<AfterSourceReadHook>> = const { RefCell::new(None) };
}

/// Install a hook that runs after a catalog source is parsed and before the
/// live-byte stability check. Production leaves it unset. Tests use it to
/// change a source during that read so the session is deferred.
#[doc(hidden)]
pub fn set_after_source_read_hook(hook: Option<AfterSourceReadHook>) {
    AFTER_SOURCE_READ.with(|slot| *slot.borrow_mut() = hook);
}

fn notify_after_source_read(path: &Path) {
    let hook = AFTER_SOURCE_READ.with(|slot| slot.borrow().clone());
    if let Some(hook) = hook {
        hook(path);
    }
}

const MAX_MESSAGE_CHARS: usize = 256 * 1024;
const MAX_EXTRACT_CHARS: usize = 4 * 1024 * 1024;
const MAX_UNBROKEN_TOKEN_CHARS: usize = 4096;
const MAX_FULL_PARSE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_JSONL_RECORD_BYTES: usize = 2 * 1024 * 1024;

/// Bump whenever signal filtering or extract body shaping changes.
///
/// The catalog fingerprint alone is not enough: a CURRENT generation built
/// before thought-token stripping still matched the same catalog bytes and
/// short-circuited forever, leaving search previews full of
/// `{"type":"thought","data":"..."}` spam. Including this constant forces a
/// one-shot rebuild so index truth tracks filter truth.
///
/// v8: secret redaction entered the signal boundary. Extracts written by an
/// earlier version may hold credentials verbatim, so none of them is reusable.
pub(crate) const SIGNAL_FILTER_VERSION: &str = "signal-v11-native-queue-receipts";
const LEGACY_REDACTED_FILTER_VERSION: &str = "signal-v9-secret-redaction";
const LEGACY_NATIVE_FILTER_VERSION: &str = "signal-v10-native-chat-parity";

pub(crate) const UTTERANCE_PROJECTION_VERSION: &str = "aicx.source_utterances.v3";
/// Written before message origins were read. Its quotes stay valid.
const PRIOR_UTTERANCE_PROJECTION_VERSION: &str = "aicx.source_utterances.v2";
pub(crate) const UTTERANCE_PROJECTION_METADATA: &str = "utterance_projection";

const PARSE_STATE_SCHEMA: &str = "aicx.source_parse_state.v1";
const PARSE_STATE_RELPATH: &str = "indexed/_all/source_parse_state.v1.json";

/// Coverage of a cached conversation, not a promise about the original source.
/// A settled bounded projection retains its limitation explicitly; transient
/// partial reads and time-dependent timestamp inference are never cacheable.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) enum ConversationCoverage {
    WithDetails {
        base: Box<ConversationCoverage>,
        details: CoverageDetails,
    },
    CompleteVisible,
    BoundedProjection {
        skipped_records: usize,
    },
    /// A pre-coverage parse ledger still proves source bytes, policy, layout and
    /// extract checksum, but cannot prove the parser saw the whole conversation.
    LegacyUnknown,
    Uncacheable,
}

impl ConversationCoverage {
    pub(crate) fn cacheable(&self) -> bool {
        matches!(
            self.base(),
            Self::CompleteVisible | Self::BoundedProjection { .. }
        )
    }

    pub(crate) fn base(&self) -> &Self {
        match self {
            Self::WithDetails { base, .. } => base,
            state => state,
        }
    }

    fn with_details(self, extra: CoverageDetails) -> Self {
        if extra == CoverageDetails::default() {
            return self;
        }
        let (base, mut details) = match self {
            Self::WithDetails { base, details } => (base, details),
            state => {
                let prior = state.details();
                (Box::new(state), prior)
            }
        };
        details.merge(&extra);
        Self::WithDetails { base, details }
    }

    fn recorded(self) -> Self {
        if matches!(self, Self::WithDetails { .. }) {
            self
        } else {
            let details = self.details();
            Self::WithDetails {
                base: Box::new(self),
                details,
            }
        }
    }

    fn published_details(&self) -> CoverageDetails {
        match self {
            Self::CompleteVisible => CoverageDetails::uncertain("legacy_text_coverage"),
            _ => self.details(),
        }
    }

    pub(crate) fn details(&self) -> CoverageDetails {
        match self {
            Self::WithDetails { details, .. } => details.clone(),
            Self::BoundedProjection { skipped_records } => CoverageDetails {
                partial_records: BTreeMap::from([(
                    "record_limit_or_legacy_projection".into(),
                    *skipped_records,
                )])
                .into_iter()
                .filter(|(_, count)| *count != 0)
                .collect(),
                ..CoverageDetails::default()
            },
            Self::LegacyUnknown => CoverageDetails::uncertain("legacy_coverage"),
            Self::Uncacheable => CoverageDetails::uncertain("incomplete_or_unstable_parse"),
            Self::CompleteVisible => CoverageDetails::default(),
        }
    }

    fn with_omitted_frames(self, omitted_frames: usize) -> Self {
        if omitted_frames == 0 || matches!(&self, Self::Uncacheable | Self::LegacyUnknown) {
            return self;
        }
        let skipped_records = match self {
            Self::WithDetails { base, details } => {
                return base
                    .with_omitted_frames(omitted_frames)
                    .with_details(details);
            }
            Self::CompleteVisible => omitted_frames,
            Self::BoundedProjection { skipped_records } => {
                skipped_records.saturating_add(omitted_frames)
            }
            Self::LegacyUnknown | Self::Uncacheable => unreachable!("returned above"),
        };
        Self::BoundedProjection { skipped_records }
    }

    pub(crate) fn receipt_label(&self) -> String {
        match self.base() {
            Self::WithDetails { .. } => unreachable!("base coverage"),
            Self::CompleteVisible => "complete_visible".to_string(),
            Self::BoundedProjection { skipped_records } => {
                format!("bounded_projection:skipped_records={skipped_records}")
            }
            Self::LegacyUnknown => "legacy_unknown".to_string(),
            Self::Uncacheable => "uncacheable".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SourceIndexReport {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<&'static str>,
    pub catalog_path: String,
    pub sources_total: usize,
    pub sources_parsed: usize,
    /// Sessions whose extract was reused without re-parsing the live source.
    pub sources_reused: usize,
    pub sources_skipped: usize,
    /// Sources whose bytes changed during this build.
    pub sources_deferred: usize,
    /// False means sources_deferred is only a lower bound.
    pub pending_count_known: bool,
    pub pending_census_ms: u64,
    pub freed_bytes: u64,
    /// Deferred sources published from the previous complete extract.
    ///
    /// Their ledger row keeps that extract's source fingerprint, so the next
    /// run's live-fingerprint gate fails and the source is read again.
    /// Chunk metadata carries `"carried_forward": true`.
    pub sources_carried_forward: usize,
    pub raw_frames: usize,
    pub signal_frames: usize,
    pub filtered_frames: usize,
    pub extracts_written: usize,
    /// Documents this run materialized with the card.v3 distill block.
    /// Reused cached extracts stay v2 until re-parsed, so this is
    /// the incremental coverage delta, not the corpus total.
    #[serde(default)]
    pub distill_docs: usize,
    pub lexical_docs: usize,
    /// Dense vectors published when `semantic` was requested; 0 for lexical-only.
    #[serde(default)]
    pub dense_docs: usize,
    /// Durable embeddings used without a provider call, including after corpus changes.
    pub dense_reused: usize,
    pub dense_embedded: usize,
    /// Statements of the human operator that decision questions can quote.
    #[serde(default)]
    pub utterances: usize,
    /// Vectors a first semantic build computes for them. Known without an
    /// embedder; equal texts share one vector.
    #[serde(default)]
    pub utterance_vectors_needed: usize,
    #[serde(default)]
    pub utterance_vectors_reused: usize,
    #[serde(default)]
    pub utterance_vectors_embedded: usize,
    /// `optional_not_built` | `exact_mmap_v1` | …
    #[serde(default)]
    pub dense_kind: String,
    /// Whether this run requested `aicx index --semantic`.
    #[serde(default)]
    pub semantic_requested: bool,
    pub unchanged: bool,
    pub wall_ms: u64,
    pub manifest_path: Option<String>,
    pub skipped_by_agent: BTreeMap<String, usize>,
}

/// Counts only. The coverage payload never carries session text or paths.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct CoverageDetails {
    pub(crate) partial_records: BTreeMap<String, usize>,
    pub(crate) truncated: BTreeMap<String, usize>,
    pub(crate) uncertain: BTreeMap<String, usize>,
}

impl CoverageDetails {
    fn uncertain(reason: &str) -> Self {
        Self {
            uncertain: BTreeMap::from([(reason.to_string(), 1)]),
            ..Self::default()
        }
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        for (target, source) in [
            (&mut self.partial_records, &other.partial_records),
            (&mut self.truncated, &other.truncated),
            (&mut self.uncertain, &other.uncertain),
        ] {
            for (reason, count) in source {
                *target.entry(reason.clone()).or_default() += count;
            }
        }
    }
}

/// Corpus and retrieval coverage shared by the search surfaces.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchCoverage {
    pub scanned_sessions: usize,
    pub total_sessions: usize,
    pub skipped: BTreeMap<String, usize>,
    deferred: Option<BTreeMap<String, usize>>,
    backend: Option<&'static str>,
    generation_id: Option<String>,
    scanned_files: Option<usize>,
    details: CoverageDetails,
    partial_sessions: usize,
    empty_sessions: usize,
    candidate_pool: Option<crate::search_engine::FilterPushdownDiagnostic>,
    result_limit: Option<ResultLimitCoverage>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResultLimitCoverage {
    requested: usize,
    eligible: usize,
}

impl Serialize for SearchCoverage {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        let pool = self.candidate_pool.as_ref();
        let limit = self.result_limit.as_ref();
        let mut value = serde_json::json!({
            "scanned_sessions": self.scanned_sessions,
            "total_sessions": self.total_sessions,
            "skipped": self.skipped,
            "status": self.status(),
            "empty_sessions": self.empty_sessions,
            "skipped_sources": {
                "count": self.skipped.values().sum::<usize>(),
                "reasons": self.skipped,
            },
            "partial_reads": {
                "count": self.partial_sessions,
                "skipped_records": self.details.partial_records.values().sum::<usize>(),
                "reasons": self.details.partial_records,
            },
            "truncations": {
                "count": self.details.truncated.values().sum::<usize>(),
                "reasons": self.details.truncated,
            },
            "uncertain": self.details.uncertain,
            "candidate_pool": {
                "bounded": pool.is_some(),
                "examined": pool.map_or(0, |pool| pool.examined),
                "cap": pool.map(|pool| pool.examined),
                "reason": pool.map(|pool| pool.kind),
            },
            "result_limit": {
                "limit": limit.map_or(0, |limit| limit.requested),
                "applied": limit.is_some_and(|limit| limit.eligible > limit.requested),
                "available": limit.filter(|_| pool.is_none()).map(|limit| limit.eligible),
            },
        });
        // Absence of a receipt is not evidence that zero sources were deferred.
        if let Some(deferred) = &self.deferred {
            value["deferred_sources"] = serde_json::json!({
                "count": deferred.values().sum::<usize>(),
                "reasons": deferred,
            });
        }
        if let Some(backend) = self.backend {
            value["backend"] = serde_json::json!(backend);
        }
        if let Some(generation_id) = &self.generation_id {
            value["generation_id"] = serde_json::json!(generation_id);
        }
        if let Some(scanned_files) = self.scanned_files {
            value["scanned_files"] = serde_json::json!(scanned_files);
        }
        value.serialize(serializer)
    }
}

impl SearchCoverage {
    pub(crate) fn unbound(backend: &'static str) -> Self {
        Self {
            backend: Some(backend),
            details: CoverageDetails::uncertain("coverage_not_bound_to_result"),
            ..Self::default()
        }
    }

    pub fn filesystem_fuzzy(scanned_files: usize) -> Self {
        Self {
            backend: Some("filesystem_fuzzy"),
            scanned_files: Some(scanned_files),
            details: CoverageDetails::uncertain("filesystem_session_coverage_unavailable"),
            ..Self::default()
        }
    }

    /// Explain an IndexNotBuilt error using only the catalog and the failed
    /// retrieval attempt. A concurrent publication cannot supply coverage.
    pub fn missing_published_index(aicx_home: &Path) -> Self {
        let mut coverage = Self {
            details: CoverageDetails::uncertain("published_index_unavailable"),
            ..Self::default()
        };
        match crate::catalog::read_entries_at(aicx_home) {
            Ok(entries) => {
                coverage.total_sessions = entries.len();
                for entry in entries {
                    let agent = coverage_agent_key(&entry.agent);
                    *coverage
                        .skipped
                        .entry(format!("{agent}_unindexed"))
                        .or_default() += 1;
                }
            }
            Err(_) => {
                coverage.skipped.insert("catalog_unreadable".into(), 1);
            }
        }
        coverage
    }

    pub fn single_session(scanned: bool, agent: &str) -> Self {
        let mut skipped = BTreeMap::new();
        if !scanned {
            skipped.insert(format!("{}_unreadable", coverage_agent_key(agent)), 1);
        }
        Self {
            scanned_sessions: usize::from(scanned),
            total_sessions: 1,
            skipped,
            ..Self::default()
        }
    }

    pub(crate) fn merge_source_details(&mut self, details: &CoverageDetails) {
        self.partial_sessions += usize::from(!details.partial_records.is_empty());
        self.details.merge(details);
    }

    fn status(&self) -> &'static str {
        if self.skipped.is_empty()
            && self.deferred.as_ref().is_none_or(BTreeMap::is_empty)
            && self.details == CoverageDetails::default()
            && self.candidate_pool.is_none()
        {
            "complete"
        } else {
            "incomplete"
        }
    }

    pub fn record_query(
        &mut self,
        candidate_pool: Option<&crate::search_engine::FilterPushdownDiagnostic>,
        requested: usize,
        eligible: usize,
    ) {
        self.candidate_pool = candidate_pool.cloned();
        self.result_limit = Some(ResultLimitCoverage {
            requested,
            eligible,
        });
    }

    pub fn attach(&self, payload: &str) -> serde_json::Result<String> {
        let mut value: serde_json::Value = serde_json::from_str(payload)?;
        value["coverage"] = serde_json::to_value(self)?;
        serde_json::to_string(&value)
    }

    pub fn render_line(&self) -> String {
        fn counts(values: &BTreeMap<String, usize>) -> String {
            if values.is_empty() {
                return "none".into();
            }
            values
                .iter()
                .map(|(reason, count)| format!("{reason}={count}"))
                .collect::<Vec<_>>()
                .join(", ")
        }
        let scanned = self.scanned_files.map_or_else(
            || {
                format!(
                    "scanned {} of {} sessions",
                    self.scanned_sessions, self.total_sessions
                )
            },
            |files| format!("scanned {files} stored files"),
        );
        let mut line = format!(
            "{scanned}; skipped: {}; coverage: {}; partial records: {}; truncated: {}; unknown coverage: {}",
            counts(&self.skipped),
            self.status(),
            counts(&self.details.partial_records),
            counts(&self.details.truncated),
            counts(&self.details.uncertain),
        );
        if let Some(deferred) = self.deferred.as_ref().filter(|counts| !counts.is_empty()) {
            line.push_str(&format!(
                "; deferred sources: {} ({})",
                deferred.values().sum::<usize>(),
                counts(deferred)
            ));
        }
        if let Some(backend) = self.backend {
            line.push_str(&format!("; backend: {backend}"));
        }
        if let Some(generation_id) = &self.generation_id {
            line.push_str(&format!("; generation: {generation_id}"));
        }
        if self.empty_sessions != 0 {
            line.push_str(&format!(
                "; read without searchable text: {}",
                self.empty_sessions
            ));
        }
        if let Some(pool) = &self.candidate_pool {
            line.push_str(&format!(
                "; candidate pool: {} examined={} matched={}",
                pool.kind, pool.examined, pool.matched
            ));
        }
        if let Some(limit) = &self.result_limit {
            line.push_str(&format!(
                "; result limit: requested={} omitted={}",
                limit.requested,
                limit.eligible.saturating_sub(limit.requested)
            ));
        }
        line
    }
}

const COVERAGE_RECEIPT: &str = "source-coverage.v1.json";

#[derive(Clone, Default, Serialize, Deserialize)]
struct SourceCoverageReceipt {
    /// Keyed by the verified source and privacy signature. No session text.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    previews: BTreeMap<String, bool>,
    /// SessionCatalog records canonical paths even when the provider
    /// directory was a mount link. Preserve that association across outages.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    provider_links: BTreeMap<PathBuf, PathBuf>,
    /// Retry evidence only. Never used as the signature of indexed text.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    unfinished_tails: BTreeMap<String, String>,
    /// Absent on older generations. Single-day sessions normally need no
    /// override of their catalog and document dates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    activity: Option<ActivitySpans>,
    omitted: BTreeMap<String, String>,
    empty: BTreeSet<String>,
    details: BTreeMap<String, CoverageDetails>,
}

type ActivitySpans = BTreeMap<String, ActivitySpan>;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct ActivitySpan {
    first: String,
    // Keep an unobserved end distinct from a measured last signal day.
    last: Option<String>,
}

impl ActivitySpan {
    fn normalized(first: &str, last: Option<&str>) -> Self {
        use crate::legacy_archive::expand_compact_date;

        // Catalog and index dates can use different encodings. Only compare
        // days after both endpoints have the same YYYY-MM-DD representation.
        let mut first = expand_compact_date(first);
        let mut last = last.map(expand_compact_date);
        if let Some(end) = &mut last
            && *end < first
        {
            std::mem::swap(&mut first, end);
        }
        Self { first, last }
    }
}

fn record_activity(
    spans: &mut ActivitySpans,
    key: &str,
    start: Option<&str>,
    latest: Option<&str>,
) {
    if start == latest && latest.is_some() {
        return;
    }
    let span = ActivitySpan::normalized(start.or(latest).unwrap_or_default(), latest);
    spans.insert(key.to_owned(), span);
}

const AFTER_READ: &str = "source_changed_after_read";
const CHANGED: &str = "source_changed_during_read";
const CARRIED: &str = "source_changed_using_prior_extract";

impl SourceCoverageReceipt {
    // These are two outcomes of the same retryable source drift. An older
    // extract is still searchable, so it must not count as a skipped session.
    fn deferrals(&self, in_scope: impl Fn(&str) -> bool) -> BTreeMap<String, usize> {
        let omitted = self
            .omitted
            .iter()
            .filter(|(key, reason)| reason.as_str() == CHANGED && in_scope(key))
            .count();
        let carried = self
            .details
            .iter()
            .filter(|(key, details)| details.uncertain.contains_key(CARRIED) && in_scope(key))
            .count();
        let later = self
            .details
            .iter()
            .filter(|(key, details)| details.uncertain.contains_key(AFTER_READ) && in_scope(key))
            .count();
        [(CHANGED, omitted), (CARRIED, carried), (AFTER_READ, later)]
            .into_iter()
            .filter(|(_, count)| *count != 0)
            .map(|(reason, count)| (reason.to_owned(), count))
            .collect()
    }
}

fn partial_reason_label(reason: &str) -> &str {
    match reason {
        "malformed" => "malformed record",
        "oversized_record" => "oversized record",
        "invalid_utf8" => "invalid UTF-8",
        "unfinished_source_tail" => "unfinished tail",
        "incomplete_or_unstable_parse" => "incomplete parse",
        "line_limit" => "line limit",
        "extract_limit" => "extract size limit",
        "binary_or_unbroken_token" => "binary or unbroken token",
        "legacy_coverage" => "legacy coverage",
        other => other,
    }
}

/// Read the receipt from the directory already selected by the doctor probe.
/// Report deferred, partially read, and skipped sources with their reasons.
pub(crate) fn source_coverage_warning(home: &Path, generation: &Path) -> Option<String> {
    let Some(receipt) = read_coverage_receipt(home, generation) else {
        return generation
            .join(COVERAGE_RECEIPT)
            .exists()
            .then(|| "source coverage receipt unreadable".into());
    };
    let deferred = receipt.deferrals(|_| true);
    let mut skipped = BTreeMap::new();
    for reason in receipt.omitted.values() {
        let category = match reason.as_str() {
            CHANGED => continue,
            "source_reader_limit" => "size limit",
            "branch_topology_limit" => "branch topology limit",
            "source_unreadable" => "unreadable",
            _ => "read or parse failure",
        };
        *skipped.entry(category).or_insert(0usize) += 1;
    }
    let mut partial_sources = 0usize;
    let mut partial_reasons = BTreeMap::new();
    for details in receipt.details.values() {
        let mut source_partial = false;
        for reason in details.partial_records.keys() {
            source_partial = true;
            *partial_reasons
                .entry(partial_reason_label(reason))
                .or_insert(0usize) += 1;
        }
        for reason in details.truncated.keys() {
            source_partial = true;
            *partial_reasons
                .entry(partial_reason_label(reason))
                .or_insert(0usize) += 1;
        }
        for reason in details.uncertain.keys() {
            if matches!(reason.as_str(), CARRIED | AFTER_READ) {
                continue;
            }
            source_partial = true;
            *partial_reasons
                .entry(partial_reason_label(reason))
                .or_insert(0usize) += 1;
        }
        if source_partial {
            partial_sources += 1;
        }
    }
    let mut findings = Vec::new();
    if !deferred.is_empty() {
        let mut reason_parts = Vec::new();
        let unfinished_tails = receipt
            .unfinished_tails
            .keys()
            .filter(|key| receipt.omitted.get(*key).map(String::as_str) == Some(CHANGED))
            .count();
        let changed_during_read = deferred
            .get(CHANGED)
            .copied()
            .unwrap_or_default()
            .saturating_sub(unfinished_tails);
        if changed_during_read > 0 {
            reason_parts.push(format!("changed during read={changed_during_read}"));
        }
        if unfinished_tails > 0 {
            reason_parts.push(format!("unfinished tail={unfinished_tails}"));
        }
        if let Some(&carried) = deferred.get(CARRIED)
            && carried > 0
        {
            reason_parts.push(format!("prior extract carried forward={carried}"));
        }
        if let Some(&after_read) = deferred.get(AFTER_READ)
            && after_read > 0
        {
            reason_parts.push(format!("changed after read={after_read}"));
        }
        let mut entry = format!(
            "deferred sources: {} (changed during indexing, {} using prior extracts)",
            deferred.values().sum::<usize>(),
            deferred.get(CARRIED).copied().unwrap_or_default()
        );
        if !reason_parts.is_empty() {
            entry.push_str(&format!(" [{}]", reason_parts.join(", ")));
        }
        findings.push(entry);
    }
    if partial_sources > 0 {
        let reasons = partial_reasons
            .into_iter()
            .map(|(reason, count)| format!("{reason}={count}"))
            .collect::<Vec<_>>()
            .join(", ");
        findings.push(format!(
            "partially read sources: {partial_sources} ({reasons})"
        ));
    }
    for (reason, count) in skipped {
        findings.push(format!("skipped sources ({reason}): {count}"));
    }
    (!findings.is_empty()).then(|| findings.join("; "))
}

fn read_coverage_receipt(aicx_home: &Path, generation: &Path) -> Option<SourceCoverageReceipt> {
    let path = generation.join(COVERAGE_RECEIPT);
    let bytes = crate::source_path::SourceAllowlist::from_roots([aicx_home.join("indexed")])
        .read_bytes(&path)
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn preview_signature(
    entry: &CatalogEntry,
    observed: &(bool, crate::session_catalog::SourceFingerprint),
    policy: &str,
) -> String {
    fingerprint_snapshot(
        b"preview-v1",
        std::slice::from_ref(entry),
        std::slice::from_ref(observed),
        policy,
    )
}

fn published_previews(home: &Path) -> BTreeMap<String, bool> {
    crate::vector_index::hybrid_root_dir_at(home, None)
        .ok()
        .and_then(|root| crate::vector_index::pin_current(&root).ok())
        .and_then(|dir| read_coverage_receipt(home, &dir))
        .map(|receipt| receipt.previews)
        .unwrap_or_default()
}

/// Only a current, permitted source can contribute to the preview count.
/// Stale or missing receipts require checking the live conversation.
pub(crate) fn preview_availability(home: &Path) -> Result<impl Fn(&CatalogEntry) -> Option<bool>> {
    let user = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
    let allow = crate::source_path::SourceAllowlist::for_operator(&user, home);
    let policy = crate::visibility::VisibilityPolicy::load_at(home, &user)?
        .repo_matcher()
        .fingerprint();
    let previews = published_previews(home);
    Ok(move |entry: &CatalogEntry| {
        let Ok(path) = allow.resolve_file(&entry.source_path) else {
            return Some(false);
        };
        let observed = (true, crate::catalog::live_source_bundle_fingerprint(&path)?);
        previews
            .get(&preview_signature(entry, &observed, &policy))
            .copied()
    })
}

/// One stable, source-ordered passage from a catalog session.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionPassage {
    pub passage: usize,
    pub line_span: LineSpan,
    pub match_lines: Vec<usize>,
    pub text: String,
    pub source_path: String,
    pub document_path: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LineSpan {
    pub start: usize,
    pub end: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionPassageReport {
    pub session_id: String,
    pub agent: String,
    pub query: String,
    pub mode: &'static str,
    pub context: usize,
    pub cache_hit: bool,
    pub passages: Vec<SessionPassage>,
    pub coverage: SearchCoverage,
}

#[derive(Debug)]
struct SessionDocument {
    body: String,
    source_path: String,
    document_path: PathBuf,
    cache_hit: bool,
    details: CoverageDetails,
}

/// Durable per-session parse ledger for true incremental index builds.
///
/// Whole-catalog fingerprint short-circuit covers the no-op case. When the
/// catalog grows (new sessions) this ledger lets the indexer re-parse only the
/// changed rows and reuse cached extracts for the rest — the audit failure was
/// "+28 sessions → full multi-ten-minute reparse".
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SourceParseState {
    schema: String,
    signal_filter_version: String,
    /// Hash of normalized checkout prefixes from `$AICX_HOME/.aicxignore`.
    /// Old ledgers deserialize to empty and are deliberately not reusable.
    #[serde(default)]
    repo_path_ignore_fingerprint: String,
    sessions: BTreeMap<String, SessionParseRecord>,
}

mod parse_state_coverage {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use super::{ConversationCoverage, CoverageDetails};

    // Keep the existing ledger field readable by older binaries and clients.
    // The counters travel in an additive field alongside that receipt.
    #[derive(Serialize, Deserialize)]
    struct Fields {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coverage: Option<ConversationCoverage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source_coverage: Option<CoverageDetails>,
    }

    pub(super) fn serialize<S: Serializer>(
        coverage: &Option<ConversationCoverage>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let fields = match coverage {
            Some(ConversationCoverage::WithDetails { base, details }) => Fields {
                coverage: Some(base.as_ref().clone()),
                source_coverage: Some(details.clone()),
            },
            _ => Fields {
                coverage: coverage.clone(),
                source_coverage: None,
            },
        };
        fields.serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<ConversationCoverage>, D::Error> {
        let fields = Fields::deserialize(deserializer)?;
        Ok(match (fields.coverage, fields.source_coverage) {
            (Some(base), Some(details)) => Some(ConversationCoverage::WithDetails {
                base: Box::new(base),
                details,
            }),
            (coverage, _) => coverage,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionParseRecord {
    source_path: String,
    /// Live source size when this extract was produced (bytes).
    #[serde(default)]
    source_len: u64,
    /// Live source mtime when this extract was produced (unix nanoseconds).
    #[serde(default)]
    source_mtime_ns: u64,
    /// Physical identity beyond len+mtime. Empty on legacy ledgers; those rows
    /// may be served only with explicit unknown coverage until rebuilt.
    #[serde(default)]
    source_physical_identity: Vec<u64>,
    /// Distinct bundled-artifact evidence. Old Copilot ledgers have no
    /// receipt and must reparse once instead of trusting size+latest mtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source_bundle_fingerprint: Option<String>,
    extract_relpath: String,
    extract_sha256: String,
    raw_frames: usize,
    signal_frames: usize,
    filtered_frames: usize,
    project: Option<String>,
    date: Option<String>,
    cwd: Option<String>,
    /// Whole-session mixed-workstream verdict at parse time; reused chunks
    /// re-stamp it into metadata so the intents index lane can fall back to
    /// the census for mixed sessions.
    #[serde(default)]
    scope_conflict: bool,
    /// Any frame carried unresolved foreign workdir evidence; reused chunks
    /// re-stamp it so the index lane falls back to the census lane, which
    /// applies the do-not-inherit filter per frame.
    #[serde(default)]
    scope_unattributed: bool,
    /// Subagent provenance (e.g. `subagent:guardian`); reused chunks re-stamp
    /// it so the intents index lane can exclude control-plane sessions.
    #[serde(default)]
    session_kind: Option<String>,
    /// Identity of the FILESYSTEM the scope verdicts above were computed
    /// against (see [`ScopeLayoutProbe::fingerprint`]).
    ///
    /// Those verdicts resolve repository identity on this host, so they can
    /// go stale while the source bytes and the catalog row stay byte-identical
    /// — a nested checkout created or removed, a `.gitmodules` edited. Old
    /// ledgers deserialize to empty, which never matches and so never reuses.
    #[serde(default)]
    scope_environment: String,
    /// Every working directory the source RECORDED — each span's cwd as
    /// written and each turn window's tool workdirs — collected at the parse,
    /// before the signal filter, `.aicxignore` and scope reduction. The
    /// fingerprint above is recomputed from these. A reduced list (the scope
    /// report's cwds) forgets precisely the paths that matter: a workdir its
    /// baseline absorbed leaves no cwd behind, so a checkout later created
    /// there never moved the fingerprint. Local ledger state beside the
    /// `.aicxignore` that already names any hidden path; never published.
    #[serde(default)]
    scope_paths: Vec<String>,
    /// Parser/extract coverage behind the published body. Old ledgers carry no
    /// receipt and therefore cannot authorize a complete indexed answer.
    #[serde(flatten, with = "parse_state_coverage")]
    coverage: Option<ConversationCoverage>,
    /// Whole-session scope report, built before signal projection. Index bodies
    /// cannot reconstruct branches, hidden scopes, or removed tool-call paths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scope: Option<crate::extraction::conversation::ScopeReport>,
    /// Missing on legacy extracts. Reuse those for browsing, and backfill
    /// source-backed receipts on the next live parse.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    utterance_projection: Option<Box<SourceUtteranceProjection>>,
    /// `.aicxignore` withheld every frame the session recorded: there is no
    /// extract and no chunk, and this record is the session's only trace in
    /// the index lane. Without it the session vanished from CURRENT and from
    /// this ledger alike while the census still reported it, so search
    /// coverage counted it as never indexed and every build parsed it again.
    #[serde(default)]
    withheld: bool,
    /// Date (`%Y-%m-%d`) of the session's latest signal frame, counted before
    /// `.aicxignore` withheld any ([`SignalSession::recency`]). A flagged
    /// chunk is published under it, on parse and on reuse alike
    /// ([`chunk_date`]). Ledgers written before it carry none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recency: Option<String>,
}

fn maintenance_record_reusable(record: &SessionParseRecord) -> bool {
    record_dates_its_chunk(record)
        && record
            .coverage
            .as_ref()
            .is_none_or(ConversationCoverage::cacheable)
}

fn maintenance_record_settled(record: &SessionParseRecord) -> bool {
    if !record_dates_its_chunk(record) {
        return false;
    }
    if record.source_physical_identity.is_empty() {
        return record.coverage.is_none();
    }
    record
        .coverage
        .as_ref()
        .is_some_and(ConversationCoverage::cacheable)
}

#[derive(Debug, Clone)]
pub(crate) struct ValidatedSourceExtract {
    aicx_home: PathBuf,
    pub extract_path: PathBuf,
    pub metadata: serde_json::Value,
    pub coverage: ConversationCoverage,
    pub scope: Option<crate::extraction::conversation::ScopeReport>,
    extract_sha256: String,
    source_path: PathBuf,
    source_fingerprint: crate::session_catalog::SourceFingerprint,
    repo_path_ignore_fingerprint: String,
    scope_entry: CatalogEntry,
    scope_receipt: ConversationScopeReceipt,
}

pub(crate) struct ValidatedSourceExtracts {
    pub extracts: HashMap<(String, String), ValidatedSourceExtract>,
    pub legacy_scope_unproven: BTreeSet<(String, String)>,
    pub ledger_unproven: BTreeSet<(String, String)>,
}

impl ValidatedSourceExtract {
    fn verify_policy_and_scope(&self, phase: &str) -> Result<()> {
        let user_home = crate::os_user_home().unwrap_or_else(|| self.aicx_home.clone());
        let visibility = crate::visibility::VisibilityPolicy::load_at(&self.aicx_home, &user_home)?;
        if visibility.repo_matcher().fingerprint() != self.repo_path_ignore_fingerprint {
            anyhow::bail!("validated intent privacy policy changed {phase} extract read");
        }
        if !conversation_scope_receipt_is_current(&self.scope_entry, &self.scope_receipt) {
            anyhow::bail!("validated intent repository layout changed {phase} extract read");
        }
        Ok(())
    }

    pub(crate) fn read_verified_body(&self) -> Result<String> {
        let user_home = crate::os_user_home().unwrap_or_else(|| self.aicx_home.clone());
        let allow = crate::source_path::SourceAllowlist::for_operator(&user_home, &self.aicx_home);
        let resolved = allow.resolve_file(&self.source_path)?;
        if resolved != self.source_path || allow.open_file(&resolved).is_err() {
            anyhow::bail!("validated intent source changed readability or resolved path");
        }
        let Some(before) = crate::catalog::live_source_bundle_fingerprint(&resolved) else {
            anyhow::bail!("validated intent source fingerprint is unavailable");
        };
        if before != self.source_fingerprint {
            anyhow::bail!("validated intent source changed before extract read");
        }
        self.verify_policy_and_scope("before")?;
        let body = crate::source_path::read_under_aicx_home(&self.aicx_home, &self.extract_path)?;
        if body.trim().is_empty() || sha256_hex(body.as_bytes()) != self.extract_sha256 {
            anyhow::bail!("validated intent extract checksum mismatch");
        }
        let Some(after) = crate::catalog::live_source_bundle_fingerprint(&resolved) else {
            anyhow::bail!("validated intent source fingerprint disappeared after extract read");
        };
        if after != before {
            anyhow::bail!("validated intent source changed during extract read");
        }
        self.verify_policy_and_scope("after")?;
        // The checksum proves the file is the one the ledger recorded, not
        // that it was written by a redacting version.
        Ok(crate::redact::redact_secrets(&body))
    }
}

/// Scope-layout evidence captured before signal projection. The reduced
/// `ScopeReport` cannot reconstruct tool-only or absorbed workdirs.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct ConversationScopeReceipt {
    pub recorded_workdirs: Vec<String>,
    pub scope_environment: String,
    /// `Some(true)` means the parser proved every turn window was closed, so
    /// a later tool-call workdir cannot re-scope the frames in this slot.
    /// `Some(false)` is an open Codex window. `None` is a slot from before
    /// this proof existed and is not proof. Busy fallback requires `Some(true)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_windows_closed: Option<bool>,
}

#[derive(Default)]
pub(crate) struct ConversationScopeValidator {
    layout: ScopeLayoutProbe,
}

impl ConversationScopeValidator {
    pub(crate) fn is_current(
        &mut self,
        entry: &CatalogEntry,
        receipt: &ConversationScopeReceipt,
    ) -> bool {
        self.layout
            .fingerprint(entry.cwd.as_deref(), &receipt.recorded_workdirs)
            == receipt.scope_environment
    }
}

pub(crate) fn conversation_scope_receipt_is_current(
    entry: &CatalogEntry,
    receipt: &ConversationScopeReceipt,
) -> bool {
    ConversationScopeValidator::default().is_current(entry, receipt)
}

/// Memoized repository-layout identity for one index build.
///
/// Scope verdicts read this host's filesystem — which `.git` ancestor a path
/// has, what `.gitmodules` declares — so a cache keyed on source bytes and
/// catalog fields alone serves verdicts the layout no longer supports.
/// [`scope_layout_evidence`] names what the verdicts read for one path; this
/// hashes it for every path a session recorded. Thousands of sessions share
/// a handful of working directories, and each lookup walks ancestors on disk,
/// so one build probes each path once. A build is one snapshot: create a
/// fresh probe per build, never keep one across builds.
#[derive(Default)]
struct ScopeLayoutProbe {
    seen: HashMap<String, String>,
}

impl ScopeLayoutProbe {
    fn layout(&mut self, path: &str) -> &str {
        self.seen
            .entry(path.to_owned())
            .or_insert_with(|| hex::encode(Sha256::digest(scope_layout_evidence(path))))
            .as_str()
    }

    /// Layout identity of one session: its catalog baseline plus every path
    /// it recorded, each with what the verdicts read about it today.
    fn fingerprint(&mut self, baseline: Option<&str>, scope_paths: &[String]) -> String {
        let mut paths: Vec<&str> = baseline
            .into_iter()
            .chain(scope_paths.iter().map(String::as_str))
            .map(str::trim)
            .filter(|path| !path.is_empty())
            .collect();
        paths.sort_unstable();
        paths.dedup();
        let mut hasher = Sha256::new();
        hasher.update(b"aicx.scope_environment.v2\0");
        for path in paths {
            hasher.update(b"path\0");
            hasher.update(path.as_bytes());
            hasher.update([0]);
            hasher.update(self.layout(path).as_bytes());
            hasher.update([0]);
        }
        hex::encode(hasher.finalize())
    }

    /// Do the scope verdicts CURRENT was published with still hold here?
    ///
    /// The generation fingerprint covers source bytes, the catalog and the
    /// privacy rules, not the layout the verdicts read, so on its own it
    /// served `unchanged` across a nested checkout appearing or a
    /// `.gitmodules` edit and never reached the per-session reuse gate. The
    /// ledger is written only beside a successful publish, so it describes
    /// the layout CURRENT was built against. An empty ledger proves nothing,
    /// and so is not current.
    fn ledger_is_current(&mut self, ledger: &SourceParseState) -> bool {
        !ledger.sessions.is_empty()
            && ledger.sessions.values().all(|record| {
                record.scope_environment
                    == self.fingerprint(record.cwd.as_deref(), &record.scope_paths)
            })
    }
}

/// Build or preview the global lexical index from the durable catalog.
///
/// Incremental truth is bounded by catalog rows that carry live source
/// fingerprints (size + mtime-ns). When the catalog snapshot and every
/// selected source fingerprint match the CURRENT generation, reuse is free.
/// A catalog rebuild that re-stats sources admits appends/edits; per-session
/// parse state reuses only extracts whose source fingerprint still matches.
/// Silent form of [`build_with_reporter`] for callers with no terminal (MCP
/// auto-refresh, scheduler): progress goes nowhere, the report is identical.
pub fn build(
    aicx_home: &Path,
    project_filters: &[String],
    dry_run: bool,
    full_rescan: bool,
    semantic: bool,
) -> Result<SourceIndexReport> {
    build_with_reporter(
        aicx_home,
        project_filters,
        dry_run,
        full_rescan,
        semantic,
        Arc::new(NoopReporter),
    )
}

/// Build the source-driven index and narrate it through `reporter`: an
/// `index_parse` phase ticking once per cataloged source (heartbeat keeps a
/// slow parse visibly alive) and an `index_publish` phase for the generation
/// flip. A full pass over ~14k sessions is a six-to-twelve minute job; before
/// this the command printed nothing between the mutation note and the summary.
///
/// Extracts and the reuse ledger are always written: without the ledger every
/// run re-parsed the whole catalog (`reused=0`), which is what made `index`
/// feel broken on every laptop.
pub fn build_with_reporter(
    aicx_home: &Path,
    project_filters: &[String],
    dry_run: bool,
    full_rescan: bool,
    semantic: bool,
    reporter: Arc<dyn Reporter>,
) -> Result<SourceIndexReport> {
    let mode = if semantic {
        SourceIndexMode::Semantic
    } else {
        SourceIndexMode::Lexical
    };
    build_with_mode(
        aicx_home,
        project_filters,
        dry_run,
        full_rescan,
        mode,
        reporter,
    )
}

/// Ordinary writers maintain the mode of the published index. Starting a new
/// semantic index or changing its model or input contract requires explicit opt-in.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SourceIndexMode {
    Lexical,
    Semantic,
    Maintain,
}

fn current_source_manifest(
    full_rescan: bool,
) -> Result<(
    Option<crate::vector_index::BuildPointer>,
    Option<aicx_retrieve::Manifest>,
)> {
    use crate::vector_index::BuildPointer;
    let root = crate::vector_index::hybrid_root_dir(None)?;
    let (pointer, base) = crate::vector_index::build_base(&root, full_rescan)?;
    let Some(dir) = base else {
        return Ok((pointer, None));
    };
    let path = dir.join("manifest.json");
    if !path.try_exists()? {
        return Ok((pointer, None));
    }
    let bytes =
        crate::source_path::read_bytes_under_aicx_home(&crate::aicx_home::resolve()?, &path)?;
    let manifest: aicx_retrieve::Manifest = match serde_json::from_slice(&bytes) {
        Ok(manifest) => manifest,
        Err(error) if error.is_eof() => {
            anyhow::ensure!(full_rescan, "truncated CURRENT manifest. Repair with `aicx index --full-rescan`");
            let name = match pointer {
                Some(BuildPointer::Name(name)) => Some(name),
                _ => None,
            };
            return Ok((Some(BuildPointer::Truncated(name, blake3::hash(&bytes))), None));
        }
        Err(error) => return Err(error).context("unrecognized CURRENT manifest. Check the writer version or restore the hybrid index from a backup"),
    };
    manifest
        .validate_against(&manifest)
        .context("CURRENT uses an unsupported generation contract")?;
    Ok((pointer, Some(manifest)))
}

pub fn build_with_mode(
    aicx_home: &Path,
    project_filters: &[String],
    dry_run: bool,
    full_rescan: bool,
    mode: SourceIndexMode,
    reporter: Arc<dyn Reporter>,
) -> Result<SourceIndexReport> {
    let started = Instant::now();
    if !dry_run && !project_filters.is_empty() {
        anyhow::bail!(
            "project-scoped index publishing is retired; run `aicx index` once for the global \
             catalog, then filter queries with `aicx search -p <project>` (use `aicx index -p \
             <project> --dry-run` only to inspect a project slice)"
        );
    }
    if mode == SourceIndexMode::Semantic && dry_run {
        anyhow::bail!(
            "`aicx index --semantic --dry-run` cannot preview dense embedding without writing; \
             drop --dry-run to embed, or run lexical `aicx index --dry-run` alone"
        );
    }
    let (pointer, manifest) = if dry_run {
        (None, None)
    } else {
        current_source_manifest(full_rescan)?
    };
    let index_root = crate::vector_index::hybrid_root_dir_at(aicx_home, None)?;
    let repairing = pointer.is_some() && manifest.is_none();
    if repairing {
        eprintln!("aicx: incomplete CURRENT, rebuilding from sources");
    }
    let cleanup = if dry_run || repairing {
        Default::default()
    } else {
        crate::vector_index::generations::report_cleanup((|| {
            let _lock = crate::locks::acquire_exclusive(crate::locks::lance_lock_path()?)?;
            crate::vector_index::generations::prune(&index_root)
        })())
    };
    let mut freed_bytes = cleanup.freed_bytes;
    let sync_rules = || -> Result<_> {
        let path = aicx_home.join(".megaignore");
        if path.try_exists()? {
            Ok(Some(crate::source_path::read_bytes_under_aicx_home(
                aicx_home, &path,
            )?))
        } else {
            Ok(None)
        }
    };
    let initial_rules = sync_rules()?;
    let catalog_path = crate::catalog::sessions_path_for(aicx_home);
    let catalog_before_read =
        crate::source_path::read_bytes_under_aicx_home(aicx_home, &catalog_path)?;
    let entries = crate::catalog::read_entries_at(aicx_home)?;
    if entries.is_empty() {
        anyhow::bail!(
            "session catalog is empty at {}; no agent sessions were discovered under the known \
             roots (see `aicx sources`)",
            catalog_path.display()
        );
    }

    anyhow::ensure!(
        entries
            .iter()
            .all(|e| e.schema == crate::catalog::CATALOG_SCHEMA),
        "unsupported catalog schema"
    );
    let selected: Vec<CatalogEntry> = entries
        .into_iter()
        .filter(|entry| project_selected(entry.project.as_deref(), project_filters))
        .collect();
    let user_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
    let visibility = crate::visibility::VisibilityPolicy::load_at(aicx_home, &user_home)?;
    let repo_path_ignore_fingerprint = visibility.repo_matcher().fingerprint();
    let store_ignore_fingerprint = visibility.store_matcher().fingerprint();
    let mut source_allow = crate::source_path::SourceAllowlist::for_operator(&user_home, aicx_home);
    // Digest includes LIVE size+mtime so appends without catalog rebuild still
    // move the generation fingerprint (source-change incremental).
    let catalog_snapshot =
        crate::source_path::read_bytes_under_aicx_home(aicx_home, &catalog_path)?;
    anyhow::ensure!(
        catalog_snapshot == catalog_before_read,
        "source catalog changed during indexing setup; retry index"
    );
    let mut source_snapshot: Vec<_> = selected
        .iter()
        .map(|entry| source_observation(entry, &source_allow))
        .collect();
    let mut provider_links = BTreeMap::new();
    for root in source_allow.roots() {
        if root == aicx_home {
            continue;
        }
        let target = if crate::source_path::provider_unavailable(root) {
            crate::source_path::offline_link_target(root)
        } else {
            root.canonicalize().ok()
        };
        if let Some(target) = target.filter(|target| target != root) {
            provider_links.insert(root.clone(), target);
        }
    }
    let mut links_changed = false;
    if !provider_links.is_empty() || source_snapshot.iter().any(|(live, _)| !live) {
        let previous = crate::vector_index::pin_current(&index_root)
            .ok()
            .and_then(|dir| read_coverage_receipt(aicx_home, &dir))
            .unwrap_or_default();
        for root in source_allow.roots().to_vec() {
            if root == aicx_home || !crate::source_path::provider_unavailable(&root) {
                continue;
            }
            // Prefer the last confirmed destination if the link itself moved.
            if let Some(target) = previous
                .provider_links
                .get(&root)
                .or_else(|| provider_links.get(&root))
            {
                source_allow.remember_unavailable_target(target.clone());
                provider_links.insert(root, target.clone());
            }
        }
        // Upgrade earlier receipts even if all session bytes are unchanged.
        links_changed = provider_links != previous.provider_links;
    }
    let unavailable = selected
        .iter()
        .zip(&source_snapshot)
        .filter(|(entry, observation)| {
            !observation.0 && source_allow.root_unavailable(&entry.source_path)
        })
        .count();
    if unavailable > 0 && unavailable == selected.len() && !dry_run {
        cleanup.require_searchable()?;
        let (dense_kind, dense_docs) = current_dense_stats();
        return Ok(SourceIndexReport {
            notice: Some(
                "Session source roots unavailable. Index unchanged. Reconnect the volume and retry.",
            ),
            unchanged: true,
            catalog_path: catalog_path.display().to_string(),
            sources_total: selected.len(),
            lexical_docs: manifest.as_ref().map_or(0, |m| m.lexical_doc_count),
            dense_kind,
            dense_docs,
            freed_bytes,
            wall_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        });
    }
    let notice = (unavailable > 0)
        .then_some("Some session roots are unavailable. Using verified extracts where possible.");
    let source_fingerprint = fingerprint_snapshot(
        &catalog_snapshot,
        &selected,
        &source_snapshot,
        &repo_path_ignore_fingerprint,
    );
    // Incremental short-circuit applies to both publish and dry-run. A matching
    // live+catalog digest means CURRENT already reflects this snapshot —
    // re-parsing ~10k sources on every `index --dry-run` recreated the mill
    // latency the extracts-store cut was meant to kill. Use `--full-rescan` to
    // force a walk. Live source drift (append without catalog rebuild) moves
    // the digest so recent frames cannot stay invisible forever.
    //
    // `--semantic` refuses the lexical-only short-circuit when dense is absent
    // so operators can attach dense to an otherwise current corpus without
    // `--full-rescan`.
    //
    // Scope verdicts also read the repository layout on this host, which the
    // digest cannot see; the ledger records it per session, so a layout
    // change refuses the short-circuit and lets the reuse gate below re-parse
    // exactly the sessions whose verdicts it could move.
    let prior_state = if full_rescan {
        SourceParseState::default()
    } else {
        load_parse_state(aicx_home, &repo_path_ignore_fingerprint)
    };
    let mut layout = ScopeLayoutProbe::default();
    let dense_missing = crate::vector_index::current_dense_not_built().unwrap_or(true);
    #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
    let mut prepared_engine = None;
    let maintain_passages = manifest
        .as_ref()
        .filter(|m| mode == SourceIndexMode::Maintain && m.schema_version == "3.0");
    let semantic = mode == SourceIndexMode::Semantic || maintain_passages.is_some();
    // A failed probe rules out reporting an unchanged index as healthy.
    // New input can still replace it after an independent candidate proof.
    if !full_rescan
        && manifest.as_ref().is_some_and(|m| {
            m.source_hash_blake3 == aicx_retrieve::source_hash_blake3(&source_fingerprint)
        })
        && !(semantic && dense_missing)
    {
        cleanup.require_searchable()?;
    }
    let mut utterance_counts = (0, 0);
    let current_matches = !cleanup.damaged_current
        && !full_rescan
        && project_filters.is_empty()
        && !repairing
        && !links_changed
        && crate::vector_index::source_lexical_generation_matches(&source_fingerprint)?
        && crate::vector_index::pin_current(&index_root)
            .ok()
            .is_some_and(|generation| {
                // Store rules decide which sessions the register may quote. They
                // are not part of the corpus digest, so compare them here.
                crate::utterance_register::UtteranceRegister::load(&generation)
                    .ok()
                    .flatten()
                    .is_some_and(|register| {
                        utterance_counts = register.counts();
                        register.matches_policy(&visibility)
                    })
            })
        && layout.ledger_is_current(&prior_state)
        && prior_state
            .sessions
            .values()
            .all(maintenance_record_settled);
    if current_matches && !(semantic && dense_missing) && {
        // An explicit semantic request can migrate models on unchanged input.
        // A maintenance no-op neither embeds nor selects a new model.
        #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
        {
            if mode == SourceIndexMode::Semantic {
                let engine = crate::embedder::EmbeddingEngine::new()?;
                let matches =
                    crate::vector_index::hybrid_manifest_matches_embedder(None, engine.info())
                        && current_source_manifest(full_rescan)?
                            .1
                            .and_then(|m| m.semantic_input_contract)
                            .as_deref()
                            == Some(semantic::input_contract(&engine)?.as_str());
                prepared_engine = Some(engine);
                matches
            } else {
                true
            }
        }
        #[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
        {
            mode != SourceIndexMode::Semantic
        }
    } {
        let (dense_kind, dense_docs) = current_dense_stats();
        let lexical_docs = crate::vector_index::current_lexical_doc_count()?.unwrap_or(0);
        if !dry_run {
            crate::onboarding::index_succeeded(aicx_home, false);
        }
        return Ok(SourceIndexReport {
            waiting: None,
            notice,
            catalog_path: catalog_path.display().to_string(),
            sources_total: selected.len(),
            sources_parsed: 0,
            sources_reused: 0,
            sources_skipped: 0,
            sources_deferred: 0,
            pending_count_known: true,
            pending_census_ms: 0,
            freed_bytes,
            sources_carried_forward: 0,
            raw_frames: 0,
            signal_frames: 0,
            filtered_frames: 0,
            extracts_written: 0,
            distill_docs: 0,
            lexical_docs,
            dense_docs,
            dense_reused: dense_docs,
            dense_embedded: 0,
            utterances: utterance_counts.0,
            utterance_vectors_needed: utterance_counts.1,
            utterance_vectors_reused: 0,
            utterance_vectors_embedded: 0,
            dense_kind,
            semantic_requested: semantic,
            unchanged: true,
            wall_ms: started.elapsed().as_millis() as u64,
            manifest_path: crate::vector_index::hybrid_manifest_path(None)
                .ok()
                .map(|path| path.display().to_string()),
            skipped_by_agent: BTreeMap::new(),
        });
    }

    // Disk ledger, independent of `full_rescan`. That flag empties `prior_state`
    // so this run re-reads sources, but a session that moves during the run
    // still has a previous extract on disk to publish.
    let carry_ledger = load_parse_state(aicx_home, &repo_path_ignore_fingerprint);
    if !dry_run {
        let bytes = source_snapshot
            .iter()
            .fold(0u64, |total, (_, fp)| total.saturating_add(fp.len));
        let growth = selected
            .iter()
            .zip(&source_snapshot)
            .fold(0u64, |total, (entry, (_, fp))| {
                let previous = carry_ledger
                    .sessions
                    .get(&session_state_key(&entry.agent, &entry.session_id))
                    .map_or(0, |row| row.source_len);
                total.saturating_add(fp.len.saturating_sub(previous))
            });
        crate::vector_index::generations::check_space(&index_root, bytes, growth)?;
    }
    if let Some(_published) = maintain_passages {
        anyhow::ensure!(
            !dense_missing,
            "published semantic payload failed validation. Repair with `aicx index --semantic --full-rescan`"
        );
        #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
        {
            let engine = crate::embedder::EmbeddingEngine::new()?;
            anyhow::ensure!(
                crate::vector_index::hybrid_manifest_matches_embedder(None, engine.info())
                    && _published.semantic_input_contract.as_deref()
                        == Some(semantic::input_contract(&engine)?.as_str()),
                "configured embedder or passage contract changed; run aicx index --semantic to select it explicitly; CURRENT retained"
            );
            prepared_engine = Some(engine);
        }
        #[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
        anyhow::bail!("refreshing the published semantic index requires an embedder-enabled build");
    }

    let mut deferred = BTreeSet::new();
    let mut carried: BTreeSet<String> = BTreeSet::new();
    let mut chunks = Vec::with_capacity(selected.len());
    let mut sources_parsed = 0usize;
    let mut sources_reused = 0usize;
    let mut sources_skipped = 0usize;
    let mut raw_frames = 0usize;
    let mut signal_frames = 0usize;
    let mut filtered_frames = 0usize;
    let mut extracts_written = 0usize;
    let mut distill_docs = 0usize;
    let mut skipped_by_agent = BTreeMap::new();
    let mut previous_tails = None;
    let mut prior_previews = None;
    let mut coverage_receipt = SourceCoverageReceipt {
        provider_links,
        ..Default::default()
    };
    let mut activity = ActivitySpans::new();
    let mut next_state = SourceParseState {
        schema: PARSE_STATE_SCHEMA.to_string(),
        signal_filter_version: SIGNAL_FILTER_VERSION.to_string(),
        repo_path_ignore_fingerprint: repo_path_ignore_fingerprint.clone(),
        sessions: BTreeMap::new(),
    };
    let delivery_sources = bus_delivery_sources(&selected, &source_allow, &visibility);
    let delivery_revision = delivery_sources.revision();

    let parse_phase = Phase::start(reporter.clone(), "index_parse", Some(selected.len() as u64));
    let parse_hb = Heartbeat::spawn_with_backoff(
        parse_phase.clone(),
        Duration::from_secs(2),
        Duration::from_secs(15),
    );
    let reused_from_current = if semantic && current_matches {
        match crate::vector_index::current_lexical_chunks() {
            Ok(loaded) if !loaded.is_empty() => Some(loaded),
            Ok(_) | Err(_) => None,
        }
    } else {
        None
    };

    if let Some(loaded) = reused_from_current {
        chunks = loaded;
        let generation = crate::vector_index::pin_current(&index_root)?;
        coverage_receipt = read_coverage_receipt(aicx_home, &generation).unwrap_or_default();
        sources_reused = selected.len();
        next_state = prior_state;
        for record in next_state.sessions.values() {
            raw_frames += record.raw_frames;
            signal_frames += record.signal_frames;
            filtered_frames += record.filtered_frames;
        }
        parse_hb.stop();
        parse_phase.tick(selected.len() as u64);
        parse_phase.finish_ok(format!(
            "parsed=0 reused={sources_reused} skipped=0 (reused matching lexical generation)"
        ));
    } else {
        let delivery_lookup = delivery_sources.read(&source_allow);
        for (entry, observed) in selected.iter().zip(&mut source_snapshot) {
            parse_phase
                .tick((sources_parsed + sources_reused + sources_skipped + deferred.len()) as u64);
            let session_key = session_state_key(&entry.agent, &entry.session_id);
            // A busy source may already have grown since the no-op probe.
            // Start the read window here so it can still make progress.
            let initial = std::mem::replace(observed, source_observation(entry, &source_allow));
            if initial.0 && !observed.0 {
                deferred.insert(session_key);
                continue;
            }

            // A full rescan can reread live sources, but the verified extract
            // may be the only copy left for a deleted catalog session.
            let ledger = if observed.0 {
                &prior_state
            } else {
                &carry_ledger
            };
            let ledger_has_current_contract =
                ledger.sessions.get(&session_key).is_some_and(|record| {
                    maintenance_record_reusable(record)
                        && (!observed.0
                            || record.withheld
                            || record
                                .utterance_projection
                                .as_ref()
                                .is_some_and(|projection| {
                                    projection.version == UTTERANCE_PROJECTION_VERSION
                                        && projection
                                            .delivery_revision
                                            .as_deref()
                                            .is_none_or(|revision| revision == delivery_revision)
                                }))
                });
            // A withheld session reuses its marker and publishes nothing.
            let reused = ledger_has_current_contract
                .then(|| {
                    reusable_record(
                        entry,
                        ledger,
                        &session_key,
                        &source_allow,
                        &repo_path_ignore_fingerprint,
                        &mut layout,
                    )
                })
                .flatten()
                .and_then(|record| {
                    if record.withheld {
                        Some((record, None))
                    } else {
                        cached_chunk(aicx_home, entry, record).map(|chunk| (record, Some(chunk)))
                    }
                });
            if let Some((record, mut chunk)) = reused {
                if source_observation(entry, &source_allow) != *observed {
                    deferred.insert(session_key);
                    continue;
                }
                let signature = preview_signature(entry, observed, &repo_path_ignore_fingerprint);
                if let Some(&readable) = prior_previews
                    .get_or_insert_with(|| published_previews(aicx_home))
                    .get(&signature)
                {
                    coverage_receipt.previews.insert(signature, readable);
                }
                let mut record = record.clone();
                normalize_legacy_coverage(&mut record, chunk.as_mut());
                if !observed.0 {
                    record.utterance_projection = None;
                    if let Some(chunk) = &mut chunk {
                        chunk.metadata[UTTERANCE_PROJECTION_METADATA] = serde_json::Value::Null;
                    }
                }
                raw_frames += record.raw_frames;
                signal_frames += record.signal_frames;
                filtered_frames += record.filtered_frames;
                sources_reused += 1;
                next_state.sessions.insert(session_key, record);
                chunks.extend(chunk);
                continue;
            }

            // Never replace a published session with an omission just because
            // its volume is away and its saved extract cannot be verified.
            if !observed.0
                && source_allow.root_unavailable(&entry.source_path)
                && carry_ledger.sessions.contains_key(&session_key)
                && !dry_run
            {
                anyhow::bail!(
                    "source root unavailable and prior extract could not be verified. CURRENT retained"
                );
            }

            // Resolve under approved roots before any parse/open.
            // Pass the catalog string through AsRef<Path> so Path::new lives only
            // inside the allowlist resolver (canonicalize + containment).
            let source_path = match source_allow.resolve_file(entry.source_path.as_str()) {
                Ok(path) => path,
                Err(error) => {
                    crate::diagnostics::log_describe(&format!(
                        "source_index_skip agent={} session_id={} path={} error={error:#}",
                        entry.agent, entry.session_id, entry.source_path
                    ));
                    coverage_receipt
                        .omitted
                        .insert(session_key, "source_unreadable".into());
                    sources_skipped += 1;
                    *skipped_by_agent.entry(entry.agent.clone()).or_default() += 1;
                    continue;
                }
            };
            // Capture the baseline before the parser resolves repository boundaries.
            if let Some(cwd) = &entry.cwd {
                layout.layout(cwd);
            }
            let live = crate::catalog::live_source_bundle_fingerprint(&source_path);
            if live.is_none() && observed.1.physical_identity.is_empty() {
                // A consistently unstatable bundle has no verifiable bytes.
                // Its first real fingerprint invalidates this omission.
                coverage_receipt
                    .omitted
                    .insert(session_key, "source_unreadable".into());
                sources_skipped += 1;
                *skipped_by_agent.entry(entry.agent.clone()).or_default() += 1;
                continue;
            }
            if live.as_ref() != Some(&observed.1) {
                deferred.insert(session_key);
                continue;
            }
            let (mut parsed_source, mut coverage) =
                match parse_catalog_source_checked(entry, &source_path, &source_allow) {
                    Ok(parsed) => parsed,
                    Err(error) => {
                        if source_observation(entry, &source_allow) != *observed {
                            deferred.insert(session_key);
                            continue;
                        }
                        crate::diagnostics::log_describe(&format!(
                            "source_index_skip agent={} session_id={} path={} error={error:#}",
                            entry.agent,
                            entry.session_id,
                            source_path.display()
                        ));
                        coverage_receipt
                            .omitted
                            .insert(session_key, source_failure_reason(&error).into());
                        sources_skipped += 1;
                        *skipped_by_agent.entry(entry.agent.clone()).or_default() += 1;
                        continue;
                    }
                };
            for frame in &mut parsed_source.frames {
                delivery_lookup.link_frame(frame);
            }
            notify_after_source_read(&source_path);
            let unstable_scope = layout
                .fingerprint(entry.cwd.as_deref(), &parsed_source.recorded_workdirs)
                != ScopeLayoutProbe::default()
                    .fingerprint(entry.cwd.as_deref(), &parsed_source.recorded_workdirs);
            if unstable_scope
                || crate::catalog::live_source_bundle_fingerprint(&source_path).as_ref()
                    != Some(&observed.1)
                || !observed.0
                || source_observation(entry, &source_allow) != *observed
            {
                // A changed source cannot publish a ledger row. Keep only its
                // observed days for the generation's coverage calculation.
                let last = parsed_source
                    .frames
                    .iter()
                    .filter(|frame| is_signal_frame(frame))
                    .map(|frame| frame.timestamp)
                    .max()
                    .map(|at| at.format("%Y-%m-%d").to_string());
                record_activity(
                    &mut activity,
                    &session_key,
                    entry.date.as_deref(),
                    last.as_deref(),
                );
                deferred.insert(session_key);
                continue;
            }
            // The parser excluded the unfinished final unit. Only settle the
            // complete prefix after a quiet minute or two identical observations
            // across publications. Movement inside this read always wins above.
            let mut details = coverage.details();
            if details.uncertain.remove("unfinished_source_tail").is_some() {
                let age = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .saturating_sub(observed.1.modified_unix_nanos);
                if observed.1.len > 0 && age < Duration::from_secs(60).as_nanos() {
                    let signature = fingerprint_snapshot(
                        &[],
                        std::slice::from_ref(entry),
                        std::slice::from_ref(observed),
                        &repo_path_ignore_fingerprint,
                    );
                    let previous = previous_tails.get_or_insert_with(|| {
                        crate::vector_index::pin_current(&index_root)
                            .ok()
                            .and_then(|dir| read_coverage_receipt(aicx_home, &dir))
                            .unwrap_or_default()
                            .unfinished_tails
                    });
                    if previous.get(&session_key) != Some(&signature) {
                        coverage_receipt
                            .unfinished_tails
                            .insert(session_key.clone(), signature);
                        deferred.insert(session_key);
                        continue;
                    }
                }
                details.uncertain.remove("incomplete_or_unstable_parse");
                // Most adapters already counted that unit as malformed.
                if details.partial_records.is_empty() {
                    details
                        .partial_records
                        .insert("unfinished_source_tail".into(), 1);
                }
                let skipped_records = details.partial_records.values().sum();
                coverage = ConversationCoverage::WithDetails {
                    base: Box::new(ConversationCoverage::BoundedProjection { skipped_records }),
                    details,
                };
            }
            sources_parsed += 1;
            let mut indexed = index_parsed_session(
                aicx_home,
                entry,
                (&source_path, observed.1.clone()),
                (parsed_source, coverage),
                visibility.repo_matcher(),
                dry_run,
                &mut layout,
            )?;
            if let Some(projection) = indexed
                .record
                .as_mut()
                .and_then(|record| record.utterance_projection.as_mut())
                && entry.agent != crate::importers::codescribe::CODESCRIBE_AGENT
                && projection.views.iter().any(|view| {
                    matches!(
                        view.provenance.author_basis,
                        crate::timeline::AuthorBasis::LedgerDelivery
                            | crate::timeline::AuthorBasis::UnverifiedDelivery
                    )
                })
            {
                projection.delivery_revision = Some(delivery_revision.clone());
                if let Some(chunk) = &mut indexed.chunk {
                    chunk.metadata[UTTERANCE_PROJECTION_METADATA] =
                        serde_json::to_value(projection)?;
                }
            }
            coverage_receipt.previews.insert(
                preview_signature(entry, observed, &repo_path_ignore_fingerprint),
                indexed.has_preview,
            );
            raw_frames += indexed.raw_frames;
            signal_frames += indexed.signal_frames;
            filtered_frames += indexed.filtered_frames;
            extracts_written += usize::from(indexed.extract_written);
            distill_docs += usize::from(indexed.distilled);
            chunks.extend(indexed.chunk);
            if let Some(record) = indexed.record {
                next_state.sessions.insert(session_key, record);
            } else {
                coverage_receipt.empty.insert(session_key.clone());
                if indexed.empty_details != CoverageDetails::default() {
                    coverage_receipt
                        .details
                        .insert(session_key, indexed.empty_details);
                }
            }
        }
        // Freeze both fresh and reused activity before publication may drop
        // a drifted session or substitute a prior extract.
        for (key, record) in &next_state.sessions {
            if let Some(last) = record.recency.as_deref() {
                record_activity(&mut activity, key, record.date.as_deref(), Some(last));
            }
        }
        coverage_receipt.activity = Some(activity);
        // Settle paths that changed while other sessions were being parsed
        // before embedding. Prior extracts must pass the fresh scope gate too.
        let mut current_layout = ScopeLayoutProbe::default();
        for (key, record) in &next_state.sessions {
            if record.scope_environment
                != current_layout.fingerprint(record.cwd.as_deref(), &record.scope_paths)
            {
                deferred.insert(key.clone());
            }
        }
        // Parse-time defers are not in `chunks` yet. Put a reusable prior
        // extract back before embedding so a semantic run can keep its vectors.
        restore_deferred_priors(
            aicx_home,
            &selected,
            &deferred,
            &mut carried,
            &carry_ledger,
            &repo_path_ignore_fingerprint,
            &mut current_layout,
            &mut chunks,
            &mut next_state,
            true,
        )
        .account(&mut raw_frames, &mut signal_frames, &mut filtered_frames);
        parse_hb.stop();
        parse_phase.finish_ok(format!(
            "parsed={sources_parsed} reused={sources_reused} skipped={sources_skipped} deferred={} carried_forward={}",
            deferred.len(),
            carried.len()
        ));
    }

    if chunks.is_empty()
        && !coverage_receipt.unfinished_tails.is_empty()
        && manifest.is_none()
        && !dry_run
    {
        // Leave retry evidence, even when another invalid source prevents
        // a clean wait. No unverified session is entered in the ledger.
        write_if_changed(
            aicx_home,
            &index_root.join(COVERAGE_RECEIPT),
            &serde_json::to_vec(&coverage_receipt)?,
        )?;
        let tails = coverage_receipt.unfinished_tails.len();
        anyhow::ensure!(
            tails == selected.len(),
            "no index published. {tails} unfinished session(s), {} other source(s) without usable text ({} unreadable or rejected, {} empty or without signal)",
            selected.len() - tails,
            coverage_receipt.omitted.len(),
            coverage_receipt.empty.len()
        );
        // A binary or unreadable header can be rejected before the catalog
        // has a row for it. Only this first empty build needs a second look.
        let discovery = crate::source_path::discovery_home().unwrap_or_else(|| user_home.clone());
        let (_, rejected) = crate::catalog::live_delta_with_rejections(aicx_home, &discovery, 0)?;
        anyhow::ensure!(
            rejected == 0,
            "no index published. {tails} unfinished session(s), {rejected} source header(s) unreadable or rejected"
        );
        return Ok(SourceIndexReport {
            waiting: Some("waiting for a stable session before publishing the first index"),
            catalog_path: catalog_path.display().to_string(),
            sources_total: selected.len(),
            sources_parsed,
            sources_reused,
            sources_skipped,
            sources_deferred: deferred.len(),
            pending_count_known: true,
            freed_bytes,
            raw_frames,
            signal_frames,
            filtered_frames,
            extracts_written,
            distill_docs,
            dense_kind: "optional_not_built".into(),
            semantic_requested: semantic,
            wall_ms: started.elapsed().as_millis() as u64,
            skipped_by_agent,
            ..Default::default()
        });
    }
    if chunks.is_empty() {
        anyhow::bail!(
            "source-driven index produced zero signal extracts from {} cataloged source(s)",
            selected.len()
        );
    }

    let source_fingerprint = fingerprint_snapshot(
        &catalog_snapshot,
        &selected,
        &source_snapshot,
        &repo_path_ignore_fingerprint,
    );
    let mut pending = deferred.clone();
    let mut pending_count_known = true;
    let mut pending_census_ms = 0;
    let mut publication_lock = None;
    let check_contract = || -> Result<()> {
        let (current_pointer, current) = current_source_manifest(full_rescan)?;
        anyhow::ensure!(
            pointer == current_pointer
                && manifest.as_ref().map(|m| &m.generation_id)
                    == current.as_ref().map(|m| &m.generation_id),
            "CURRENT changed during maintenance; retaining the newer generation; retry index"
        );
        let live_visibility = crate::visibility::VisibilityPolicy::load_at(aicx_home, &user_home)?;
        anyhow::ensure!(
            live_visibility.repo_matcher().fingerprint() == repo_path_ignore_fingerprint
                && live_visibility.store_matcher().fingerprint() == store_ignore_fingerprint
                && sync_rules()? == initial_rules,
            "privacy policy changed before generation admission; CURRENT retained; retry index"
        );
        anyhow::ensure!(
            delivery_sources.is_current(&source_allow),
            "bus delivery sources changed before generation admission; CURRENT retained; retry index"
        );
        Ok(())
    };
    if !dry_run {
        check_contract()?;
    }
    let register = RegisterDraft::collect(utterance_documents(
        (&selected, &source_snapshot),
        &chunks,
        &next_state,
        (&source_allow, &visibility),
    ));
    let semantic_payload = if semantic && !dry_run {
        Some(embed_chunks_for_semantic(
            aicx_home,
            &source_fingerprint,
            &chunks,
            &register.vector_inputs,
            reporter.clone(),
            #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
            prepared_engine,
        )?)
    } else {
        None
    };
    let publish_phase = Phase::start(reporter.clone(), "index_publish", None);
    let publish_hb = Heartbeat::spawn_with_backoff(
        publish_phase.clone(),
        Duration::from_secs(2),
        Duration::from_secs(15),
    );
    let publication: Result<_> = (|| {
        if dry_run {
            return Ok((
                None,
                0usize,
                if semantic {
                    "would_build_semantic".to_string()
                } else {
                    "optional_not_built".to_string()
                },
            ));
        }
        check_contract()?;
        let published_fingerprint = if deferred.is_empty() {
            source_fingerprint.clone()
        } else {
            // A partial generation must not match the live corpus digest.
            format!("deferred:{}", source_fingerprint)
        };
        let validate_admission =
            |(manifest, generation): (&aicx_retrieve::Manifest, &Path)| -> Result<()> {
                // Also exposes this final boundary to progress consumers.
                let phase = Phase::start(reporter.clone(), "index_admission", None);
                let checked = (|| -> Result<()> {
                    // This immutable candidate describes completed reads. A later
                    // append invalidates reuse on the next pass, never this read.
                    let started = Instant::now();
                    let live = crate::catalog::read_entries_at(aicx_home);
                    if let Ok(rows) = &live {
                        anyhow::ensure!(
                            rows.iter()
                                .all(|e| e.schema == crate::catalog::CATALOG_SCHEMA),
                            "unsupported catalog schema"
                        );
                    }
                    let census = (|| -> Result<()> {
                        let live = live?;
                        let mut rows: BTreeMap<_, _> = live
                            .iter()
                            .map(|e| (session_state_key(&e.agent, &e.session_id), e))
                            .collect();
                        let mut fresh_layout = ScopeLayoutProbe::default();
                        for (entry, observed) in selected.iter().zip(&source_snapshot) {
                            let key = session_state_key(&entry.agent, &entry.session_id);
                            let moved = next_state.sessions.get(&key).is_some_and(|r| {
                                r.scope_environment
                                    != fresh_layout.fingerprint(r.cwd.as_deref(), &r.scope_paths)
                            });
                            if rows.remove(&key) != Some(entry)
                                || moved
                                || source_observation(entry, &source_allow) != *observed
                            {
                                pending.insert(key);
                            }
                        }
                        pending.extend(rows.into_keys());
                        // Only the scheduled admission window can bring new rows
                        // into the next pass. Cold history needs a full census.
                        let cutoff = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .saturating_sub(Duration::from_secs(
                                crate::catalog::INDEX_CENSUS_HOURS * 3600,
                            ));
                        let delta = crate::catalog::live_delta_uncached(
                            aicx_home,
                            &crate::source_path::discovery_home()
                                .unwrap_or_else(|| user_home.clone()),
                            cutoff.as_nanos(),
                        )?;
                        for entry in delta.unadmitted {
                            if source_allow.resolve_file(&entry.source_path).is_ok() {
                                pending.insert(session_state_key(&entry.agent, &entry.session_id));
                            }
                        }
                        Ok(())
                    })();
                    pending_census_ms = started.elapsed().as_millis() as u64;
                    if let Err(error) = census {
                        pending_count_known = false;
                        eprintln!(
                            "aicx: pending count unknown (at least {}): {error:#}",
                            pending.len()
                        );
                    }
                    let mut receipt = coverage_receipt.clone();
                    for key in &deferred {
                        if !carried.contains(key) {
                            receipt.empty.remove(key);
                            receipt.details.remove(key);
                            receipt.omitted.insert(key.clone(), CHANGED.into());
                        }
                    }
                    for chunk in &chunks {
                        let details = chunk
                            .metadata
                            .get("source_coverage")
                            .cloned()
                            .and_then(|value| serde_json::from_value::<CoverageDetails>(value).ok())
                            .unwrap_or_else(|| CoverageDetails::uncertain("legacy_coverage"));
                        receipt.details.insert(chunk.id.clone(), details);
                        if carried.contains(&chunk.id) {
                            receipt
                                .details
                                .entry(chunk.id.clone())
                                .or_default()
                                .uncertain
                                .insert(CARRIED.into(), 1);
                        }
                    }
                    for key in pending.difference(&deferred) {
                        receipt
                            .details
                            .entry(key.clone())
                            .or_default()
                            .uncertain
                            .insert(AFTER_READ.into(), 1);
                    }
                    write_if_changed(
                        aicx_home,
                        &generation.join(COVERAGE_RECEIPT),
                        &serde_json::to_vec(&receipt)?,
                    )?;
                    let coverage = utterance_coverage(
                        (&selected, &source_snapshot),
                        &chunks,
                        &next_state,
                        (&receipt, &pending, pending_count_known),
                    );
                    let previous = crate::vector_index::pin_current(&index_root).ok();
                    register.publish(
                        manifest,
                        generation,
                        previous.as_deref(),
                        &visibility,
                        coverage,
                        semantic_payload
                            .as_ref()
                            .map(|payload| payload.utterance_vectors(&register.vector_inputs))
                            .transpose()?,
                    )?;
                    if cleanup.damaged_current || repairing || full_rescan {
                        crate::vector_index::generations::usable_generation(generation)
                            .context("replacement failed search validation, CURRENT retained")?;
                    }
                    // Hold through the pointer rename and ledger write. A
                    // competing publication during discovery must still win.
                    publication_lock = Some(crate::locks::acquire_exclusive(
                        crate::locks::lance_lock_path()?,
                    )?);
                    check_contract()
                })();
                match &checked {
                    Ok(()) => {
                        phase.finish_ok(format!("source snapshot validated pending_count_known={pending_count_known} pending_census_ms={pending_census_ms}"));
                    }
                    Err(error) => {
                        phase.finish_err(error, None);
                    }
                }
                checked
            };
        let candidate = if semantic {
            let payload = semantic_payload
                .as_ref()
                .expect("semantic payload prepared");
            crate::vector_index::publish_source_hybrid_generation_checked(
                &chunks,
                payload.dense_rows(&chunks)?,
                &published_fingerprint,
                &payload.fingerprint,
                Some(&payload.contract),
                Some(&repo_path_ignore_fingerprint),
                validate_admission,
            )
        } else {
            crate::vector_index::publish_source_lexical_generation_checked(
                &chunks,
                &published_fingerprint,
                Some(&repo_path_ignore_fingerprint),
                full_rescan,
                validate_admission,
            )
        };
        let (manifest, reclaimed) = candidate?;
        freed_bytes = freed_bytes.saturating_add(reclaimed);
        // Compaction is an optimization. Only an admitted complete run
        // can prove that omitted checkpoint rows are obsolete; a partial
        // run retains both previous and newly appended embedding work.
        // Later appends and discovery hints do not omit any checkpoint
        // rows from this verified read. Only actual deferrals do.
        if deferred.is_empty()
            && let Some(payload) = semantic_payload.as_ref()
            && let Err(error) = payload.compact(&chunks, &register.vector_inputs)
        {
            crate::diagnostics::log_describe(&format!(
                "source_index_checkpoint_compaction_failed error={error:#}"
            ));
        }
        // A ledger never leads CURRENT: failed candidates do not update it.
        if project_filters.is_empty() {
            write_parse_state(aicx_home, &next_state)?;
        }
        let path = crate::vector_index::hybrid_manifest_path(None)?
            .display()
            .to_string();
        Ok((
            Some(path).filter(|_| manifest.lexical_doc_count == chunks.len()),
            manifest.dense_count,
            manifest.dense_kind,
        ))
    })();
    drop(publication_lock);
    publish_hb.stop();
    let (manifest_path, dense_docs, dense_kind) = match publication {
        Ok(published) => published,
        Err(error) => {
            let recovery = if matches!(
                error.downcast_ref::<aicx_retrieve::RetrieveError>(),
                Some(aicx_retrieve::RetrieveError::SemanticGenerationDowngrade { .. })
            ) {
                "run aicx index --semantic; the new source corpus has not been published"
            } else {
                "retry aicx index after checking the generation artifacts"
            };
            publish_phase.finish_err(&error, Some(recovery));
            return Err(error);
        }
    };
    let keyword_recovery = repairing || (pointer.is_none() && cleanup.retained_vectors);
    let notice = if keyword_recovery && dense_docs == 0 && manifest_path.is_some() {
        Some(
            "Repaired the keyword index only. Semantic search is unavailable. Run `aicx index --semantic` to rebuild vectors.",
        )
    } else {
        notice
    };
    if !dry_run {
        crate::onboarding::index_succeeded(aicx_home, semantic);
    }
    publish_phase.finish_ok(format!(
        "lexical_docs={} dense_docs={dense_docs} deferred={} carried_forward={}{}",
        chunks.len(),
        pending.len(),
        carried.len(),
        if dry_run { " (dry run)" } else { "" }
    ));

    let (dense_reused, dense_embedded) = semantic_payload
        .as_ref()
        .map_or((0, 0), |payload| payload.passage_counts());
    let (utterance_vectors_reused, utterance_vectors_embedded) = semantic_payload
        .as_ref()
        .map_or((0, 0), |payload| payload.utterance_counts());
    Ok(SourceIndexReport {
        waiting: None,
        notice,
        catalog_path: catalog_path.display().to_string(),
        sources_total: selected.len(),
        sources_parsed,
        sources_reused,
        sources_skipped,
        sources_deferred: pending.len(),
        pending_count_known,
        pending_census_ms,
        freed_bytes,
        sources_carried_forward: carried.len(),
        raw_frames,
        signal_frames,
        filtered_frames,
        extracts_written,
        distill_docs,
        lexical_docs: chunks.len(),
        dense_docs,
        dense_reused,
        dense_embedded,
        utterances: register.len(),
        utterance_vectors_needed: register.vector_inputs.len(),
        utterance_vectors_reused,
        utterance_vectors_embedded,
        dense_kind,
        semantic_requested: semantic,
        unchanged: false,
        wall_ms: started.elapsed().as_millis() as u64,
        manifest_path,
        skipped_by_agent,
    })
}

type SourceObservation = (bool, crate::session_catalog::SourceFingerprint);

/// The sessions whose utterances may be quoted. A session that grew after it
/// was read stays in: what was read is still what was said.
fn utterance_documents<'a>(
    (selected, observations): (&'a [CatalogEntry], &'a [SourceObservation]),
    chunks: &'a [aicx_retrieve::ChunkRef],
    state: &'a SourceParseState,
    (allow, visibility): (
        &'a crate::source_path::SourceAllowlist,
        &'a crate::visibility::VisibilityPolicy,
    ),
) -> impl Iterator<Item = UtteranceDocument<'a>> {
    let by_id: HashMap<_, _> = chunks
        .iter()
        .map(|chunk| (chunk.id.as_str(), chunk))
        .collect();
    selected
        .iter()
        .zip(observations)
        .filter_map(move |(catalog, (_, fingerprint))| {
            let key = session_state_key(&catalog.agent, &catalog.session_id);
            let chunk = *by_id.get(key.as_str())?;
            let record = state.sessions.get(&key)?;
            // A source on an unplugged volume can still be quoted from its
            // extract. The answer then says that the file is out of reach.
            let resolved_source = allow
                .resolve_file(&catalog.source_path)
                .unwrap_or_else(|_| PathBuf::from(&catalog.source_path));
            let hidden = visibility
                .is_session_hidden(catalog.cwd.as_deref(), Some(&catalog.source_path))
                || visibility.is_source_path_hidden(&resolved_source)
                || visibility.is_store_path_hidden(Path::new(&chunk.source_path))
                || record
                    .scope_paths
                    .iter()
                    .any(|path| visibility.is_cwd_hidden(Some(path)));
            (!hidden).then_some(UtteranceDocument {
                chunk,
                catalog,
                resolved_source,
                fingerprint,
                scope_paths: &record.scope_paths,
            })
        })
}

/// Count what an answer has to admit it did not see.
fn utterance_coverage(
    (selected, observations): (&[CatalogEntry], &[SourceObservation]),
    chunks: &[aicx_retrieve::ChunkRef],
    state: &SourceParseState,
    (receipt, pending, pending_known): (&SourceCoverageReceipt, &BTreeSet<String>, bool),
) -> RegisterCoverage {
    let indexed: HashSet<_> = chunks.iter().map(|chunk| chunk.id.as_str()).collect();
    let mut coverage = RegisterCoverage {
        unread_count_known: pending_known,
        ..RegisterCoverage::default()
    };
    let mut unlisted = pending.clone();
    for (catalog, (live, _)) in selected.iter().zip(observations) {
        let key = session_state_key(&catalog.agent, &catalog.session_id);
        let record = state.sessions.get(&key);
        if record.is_some_and(|record| {
            record.withheld
                || record
                    .scope
                    .as_ref()
                    .is_some_and(|scope| scope.hidden_scopes > 0)
        }) {
            let project = catalog.project.as_deref().unwrap_or("_unknown");
            *coverage
                .hidden_sessions
                .entry(project.to_ascii_lowercase())
                .or_default() += 1;
        }
        let withheld = record.is_some_and(|record| record.withheld);
        let partial = receipt
            .details
            .get(&key)
            .is_some_and(|details| *details != CoverageDetails::default());
        let absent = !indexed.contains(key.as_str()) && !receipt.empty.contains(&key) && !withheld;
        if unlisted.remove(&key) || !live || partial || absent || receipt.omitted.contains_key(&key)
        {
            coverage.unread(catalog.project.as_deref());
        }
    }
    coverage.unread_sessions_unscoped += unlisted.len();
    coverage
}

/// What indexing one freshly parsed session produced.
struct IndexedSession {
    has_preview: bool,
    /// The session's searchable document, when any of it survives.
    chunk: Option<aicx_retrieve::ChunkRef>,
    /// Its parse-ledger row: beside a chunk, or alone for a session
    /// `.aicxignore` withheld whole ([`SessionParseRecord::withheld`]).
    record: Option<SessionParseRecord>,
    raw_frames: usize,
    signal_frames: usize,
    filtered_frames: usize,
    /// The extract on disk changed.
    extract_written: bool,
    /// The chunk carries the card.v3 distill block.
    distilled: bool,
    empty_details: CoverageDetails,
}

/// Reduce one freshly parsed catalog session to its signal frames, write its
/// extract, and build the chunk and the ledger row that publish it.
///
/// A session `.aicxignore` emptied keeps a ledger row and gets no chunk.
/// Dropping both took the hidden scopes it had just counted with them: the
/// index lane kept no trace of a session the census reports, search coverage
/// called it never indexed, and every build parsed it again. A session with
/// no signal frames and nothing hidden leaves no trace, as before.
fn index_parsed_session(
    aicx_home: &Path,
    entry: &CatalogEntry,
    (source_path, fingerprint): (&Path, crate::session_catalog::SourceFingerprint),
    (parsed, mut coverage): (ParsedCatalogSource, ConversationCoverage),
    ignore: &crate::legacy_archive::RepoPathIgnoreMatcher,
    dry_run: bool,
    layout: &mut ScopeLayoutProbe,
) -> Result<IndexedSession> {
    let ParsedCatalogSource {
        frames,
        distill,
        recorded_workdirs,
        scope_windows_closed: _,
    } = parsed;
    let raw_frames = frames.len();
    // Same one step as the intent lane: whatever `.aicxignore` hides is
    // counted into the report here, or this chunk's scope silently forgets
    // the session's own baseline.
    let SignalSession {
        mut frames,
        mut scope,
        unattributed: session_unattributed,
        recency,
        details,
    } = signal_session(frames, ignore);
    if ignore.ignores_cwd(Some(entry.source_path.as_str()))
        || ignore.ignores_cwd(Some(&source_path.to_string_lossy()))
    {
        frames.clear();
        scope.hidden_scopes = scope.hidden_scopes.max(1);
    }
    coverage = coverage.with_details(details);
    let mut indexed = IndexedSession {
        has_preview: crate::dashboard::has_readable_turn(&frames),
        chunk: None,
        record: None,
        raw_frames,
        signal_frames: frames.len(),
        filtered_frames: raw_frames.saturating_sub(frames.len()),
        extract_written: false,
        distilled: false,
        empty_details: CoverageDetails::default(),
    };
    // No signal and nothing hidden: no document, nothing to account for.
    if frames.is_empty() && scope.hidden_scopes == 0 {
        indexed.empty_details = coverage.details();
        return Ok(indexed);
    }
    // Whole-session chunks cannot express per-frame scope, so this flag
    // routes the session to the per-frame census lane. It must mean
    // "more than one scope", not "MixedCandidate": a same-repo branch
    // switch is mixed by status and perfectly servable as one bucket.
    // It must also catch the homogeneous case: every frame re-scoped to
    // ONE foreign checkout is a consistent session that belongs to another
    // repository, and serving it whole would stamp all of it with this
    // catalog row's project.
    let session_mixed = scope.scope_foreign_to(entry.cwd.as_deref());
    // Frames carry the provenance resolved at the source, which is the
    // only lane that can see it for a catalog row cataloged before the
    // column existed.
    let resolved_kind = frames
        .iter()
        .find_map(|frame| frame.session_kind.clone())
        .or_else(|| entry.session_kind.clone());
    let recency = recency.map(|at| at.format("%Y-%m-%d").to_string());
    // The extract a chunk was published from, and the date it carries.
    let published = if frames.is_empty() {
        None
    } else {
        let rendered = render_extract(entry, &frames);
        coverage = extract_coverage(coverage, rendered.omitted_frames);
        let utterance_projection = rendered.utterance_projection;
        let extract = rendered.body;
        if extract.trim().is_empty() {
            indexed.empty_details = coverage.details();
            return Ok(indexed);
        }
        let extract_path = extract_path_for(aicx_home, &entry.agent, &entry.session_id);
        indexed.extract_written =
            !dry_run && write_if_changed(aicx_home, &extract_path, extract.as_bytes())?;
        let indexed_path = if !dry_run {
            extract_path.clone()
        } else {
            source_path.to_path_buf()
        };
        let shown = frames
            .last()
            .map(|frame| frame.timestamp.format("%Y-%m-%d").to_string());
        let date = chunk_date(
            session_mixed || session_unattributed,
            recency.as_deref(),
            shown.as_deref(),
            entry.date.as_deref(),
        );
        let project = entry
            .project
            .clone()
            .unwrap_or_else(|| "_unknown".to_string());
        let mut metadata = serde_json::json!({
            "source_path": indexed_path.to_string_lossy(),
            "project": project,
            "agent": entry.agent,
            "date": date,
            "kind": "conversations",
            "session_id": entry.session_id,
            "logical_session_id": entry.logical_session_id,
            "frame_kind": "conversation",
            "cwd": entry.cwd,
            "source_catalog_path": entry.source_path,
            "preview_lines": extract_preview_lines(&frames),
            "scope_conflict": session_mixed,
            "scope_unattributed": session_unattributed,
            "session_kind": resolved_kind.clone(),
            "conversation_coverage": coverage.base(),
            "source_coverage": coverage.details(),
        });
        metadata[UTTERANCE_PROJECTION_METADATA] = serde_json::to_value(&utterance_projection)?;
        if let Some(distill) = &distill {
            // card.v3: distill block + flat filter scalars. Reused
            // cached extracts skip this branch, so their documents stay v2
            // until re-parsed — incremental coverage, reported not faked.
            distill.merge_into(&mut metadata);
            // Distillates come from the parsed model, not from the cleaned
            // frames: gate commands and decision text carry whatever the
            // session typed, credentials included.
            if let Some(block) = metadata.get_mut("distill") {
                crate::redact::redact_json_value(block);
            }
            indexed.distilled = true;
        }
        indexed.chunk = Some(aicx_retrieve::ChunkRef {
            id: format!("{}:{}", entry.agent, entry.session_id),
            source_path: indexed_path.display().to_string(),
            text: extract.clone(),
            metadata,
        });
        let rel = extract_path
            .strip_prefix(aicx_home)
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|_| extract_path.clone());
        Some((
            rel.to_string_lossy().replace('\\', "/"),
            utterance_projection.extract_sha256.clone(),
            date,
            Some(Box::new(utterance_projection)),
        ))
    };
    // The verified read owns this signature even if the extract write raced an append.
    let withheld = published.is_none();
    let (extract_relpath, extract_sha256, date, utterance_projection) =
        published.unwrap_or_default();
    indexed.record = Some(SessionParseRecord {
        source_path: entry.source_path.clone(),
        source_len: fingerprint.len,
        source_mtime_ns: fingerprint.modified_unix_nanos as u64,
        source_physical_identity: fingerprint.physical_identity,
        source_bundle_fingerprint: fingerprint.bundle_fingerprint,
        extract_relpath,
        extract_sha256,
        raw_frames: indexed.raw_frames,
        signal_frames: indexed.signal_frames,
        filtered_frames: indexed.filtered_frames,
        project: entry.project.clone(),
        date: entry.date.clone().or((!withheld).then_some(date)),
        cwd: entry.cwd.clone(),
        scope_conflict: session_mixed,
        scope_unattributed: session_unattributed,
        session_kind: resolved_kind,
        scope_environment: layout.fingerprint(entry.cwd.as_deref(), &recorded_workdirs),
        scope_paths: recorded_workdirs,
        coverage: Some(coverage.recorded()),
        scope: Some(scope),
        utterance_projection,
        withheld,
        recency,
    });
    Ok(indexed)
}

/// The date a chunk is published under: `dated`, else `fallback`, unless the
/// chunk is flagged.
///
/// Readers cut chunks by date before they read anything else about them. A
/// flagged chunk — mixed scope, an unplaceable window, a scope `.aicxignore`
/// hid — is routed by its flags, and dated by its last surviving frame it
/// fell outside a window exactly when the frames `.aicxignore` hid were the
/// recent ones: the flag went unread with them. A flagged chunk is dated by
/// the session's own `recency`, hidden frames included, on parse and on
/// reuse alike.
fn chunk_date(
    flagged: bool,
    recency: Option<&str>,
    dated: Option<&str>,
    fallback: Option<&str>,
) -> String {
    flagged
        .then_some(recency)
        .flatten()
        .or(dated)
        .or(fallback)
        .unwrap_or_default()
        .to_string()
}

fn current_dense_stats() -> (String, usize) {
    let Ok(generation) = crate::vector_index::pin_project(None) else {
        return ("missing".to_string(), 0);
    };
    let path = generation.join("manifest.json");
    if !path.is_file() {
        return ("missing".to_string(), 0);
    }
    match aicx_retrieve::Manifest::read_from_path(&path) {
        Ok(m) => (m.dense_kind, m.dense_count),
        Err(_) => ("unreadable".to_string(), 0),
    }
}

/// Identity of the immutable generation directory used by retrieval.
#[derive(Debug)]
pub(crate) struct SearchCoverageGeneration {
    _lease: fs::File,
    activity: ActivitySpans,
    publication_day: String,
    directory: PathBuf,
    generation_id: String,
    lexical_commit_id: String,
    lexical_doc_count: usize,
}

impl PartialEq for SearchCoverageGeneration {
    fn eq(&self, other: &Self) -> bool {
        self.directory == other.directory
            && self.generation_id == other.generation_id
            && self.lexical_commit_id == other.lexical_commit_id
            && self.lexical_doc_count == other.lexical_doc_count
            && self.activity == other.activity
            && self.publication_day == other.publication_day
    }
}
impl Eq for SearchCoverageGeneration {}

impl SearchCoverageGeneration {
    pub(crate) fn directory(&self) -> &Path {
        &self.directory
    }

    pub(crate) fn new(directory: &Path, manifest: &aicx_retrieve::Manifest) -> Option<Self> {
        // The pre-CURRENT layout stores its artifacts in a mutable root.
        // Only versioned publication directories bind coverage to retrieval.
        if directory.parent().and_then(Path::file_name)?
            != crate::vector_index::HYBRID_GENERATIONS_DIR_NAME
        {
            return None;
        }
        Some(Self {
            _lease: crate::vector_index::generations::pin(directory).ok()?,
            activity: ActivitySpans::new(),
            publication_day: manifest.build_completed_at.date_naive().to_string(),
            directory: directory.to_path_buf(),
            generation_id: manifest.generation_id.clone(),
            lexical_commit_id: manifest.lexical_commit_id.clone(),
            lexical_doc_count: manifest.lexical_doc_count,
        })
    }

    /// Resolve once from the same immutable directory that supplies hits.
    /// Old commits have the last day in Tantivy and the start in the catalog.
    pub(crate) fn load_activity(&mut self, home: &Path) -> Result<()> {
        let Some(receipt) = read_coverage_receipt(home, &self.directory) else {
            return Ok(());
        };
        if let Some(mut activity) = receipt.activity {
            // Older writers could invert mixed compact and dashed bounds.
            // Repair them in memory without rewriting a published generation.
            for span in activity.values_mut() {
                *span = ActivitySpan::normalized(&span.first, span.last.as_deref());
            }
            self.activity = activity;
            return Ok(());
        }
        let dates = aicx_retrieve::TantivyAdapter::open_existing(self.directory.clone())?
            .scan_chunk_dates()?;
        for entry in crate::catalog::read_entries_at(home)? {
            let key = session_state_key(&entry.agent, &entry.session_id);
            if let Some(day) = dates.get(&key) {
                record_activity(&mut self.activity, &key, entry.date.as_deref(), Some(day));
            } else if receipt
                .omitted
                .get(&key)
                .is_some_and(|reason| reason == CHANGED)
            {
                record_activity(&mut self.activity, &key, entry.date.as_deref(), None);
            }
        }
        Ok(())
    }

    /// Resolve unknown ends against the served generation, never the query
    /// clock. Both stored spans and legacy reconstructions share this bound.
    pub(crate) fn activity(&self, key: &str) -> Option<(&str, &str)> {
        let span = self.activity.get(key)?;
        let last = span.last.as_deref().unwrap_or(&self.publication_day);
        Some((&span.first, last))
    }

    fn indexed_session_keys(&self) -> Result<HashSet<String>> {
        use aicx_retrieve::LexicalIndex;

        let manifest =
            aicx_retrieve::Manifest::read_from_path(&self.directory.join("manifest.json"))?;
        anyhow::ensure!(
            manifest.generation_id == self.generation_id,
            "search generation changed"
        );
        let lexical = aicx_retrieve::TantivyAdapter::open_existing(self.directory.clone())?;
        anyhow::ensure!(
            lexical.commit_id().0 == self.lexical_commit_id
                && lexical.doc_count() == self.lexical_doc_count,
            "search generation lexical index changed"
        );
        Ok(lexical.scan_chunk_ids()?.into_iter().collect())
    }
}

/// Compare the live catalog with the committed document identities and source
/// receipt from the generation that served the query.
pub(crate) fn search_coverage_for_generation(
    aicx_home: &Path,
    generation: &SearchCoverageGeneration,
    backend: &'static str,
    scope: Option<&crate::search_engine::PublishedSearch>,
) -> SearchCoverage {
    let mut coverage = SearchCoverage {
        backend: Some(backend),
        generation_id: Some(generation.generation_id.clone()),
        ..SearchCoverage::default()
    };
    let entries = match crate::catalog::read_entries_at(aicx_home) {
        Ok(entries) => entries,
        Err(_) => {
            coverage.skipped.insert("catalog_unreadable".into(), 1);
            return coverage;
        }
    };
    let Ok(indexed) = generation.indexed_session_keys() else {
        // Publication can prune the generation after retrieval. There is no
        // safe substitute for its coverage evidence.
        coverage.details = CoverageDetails::uncertain("result_generation_unavailable");
        return coverage;
    };
    coverage.total_sessions = entries.len();
    let receipt = read_coverage_receipt(aicx_home, &generation.directory);
    if receipt.is_none() {
        coverage.details = CoverageDetails::uncertain("result_generation_receipt_unavailable");
    }
    let withheld = match withheld_sessions(
        aicx_home,
        entries
            .iter()
            .filter(|entry| !indexed.contains(&session_state_key(&entry.agent, &entry.session_id))),
    ) {
        Ok(withheld) => withheld,
        Err(_) => {
            *coverage
                .details
                .uncertain
                .entry("aicxignore_unreadable".into())
                .or_default() += 1;
            HashSet::new()
        }
    };

    let mut catalog_keys = HashSet::with_capacity(entries.len());
    let mut excluded = HashSet::new();
    for entry in &entries {
        let key = session_state_key(&entry.agent, &entry.session_id);
        if scope.is_some_and(|scope| !scope.covers_entry(entry, generation.activity(&key))) {
            coverage.total_sessions -= 1;
            excluded.insert(key);
            continue;
        }
        if indexed.contains(&key) {
            coverage.scanned_sessions += 1;
            let source = receipt
                .as_ref()
                .and_then(|receipt| receipt.details.get(&key));
            if let Some(source) = source {
                coverage.merge_source_details(source);
            } else {
                *coverage
                    .details
                    .uncertain
                    .entry("legacy_coverage".into())
                    .or_default() += 1;
            }
        } else if let Some(reason) = receipt
            .as_ref()
            .and_then(|receipt| receipt.omitted.get(&key))
        {
            *coverage.skipped.entry(reason.clone()).or_default() += 1;
        } else if receipt
            .as_ref()
            .is_some_and(|receipt| receipt.empty.contains(&key))
        {
            coverage.empty_sessions += 1;
            if let Some(source) = receipt
                .as_ref()
                .and_then(|receipt| receipt.details.get(&key))
            {
                coverage.merge_source_details(source);
            }
        } else if withheld.contains(&key) {
            *coverage
                .skipped
                .entry("aicxignore_withheld".to_string())
                .or_default() += 1;
        } else {
            *coverage
                .skipped
                .entry(format!(
                    "{}_unindexed",
                    coverage_agent_key(entry.agent.as_str())
                ))
                .or_default() += 1;
        }
        catalog_keys.insert(key);
    }
    if let Some(receipt) = &receipt {
        coverage.deferred =
            Some(receipt.deferrals(|key| scope.is_none() || catalog_keys.contains(key)));
    }
    // Orphans have no catalog metadata to establish project, agent or date.
    if scope.is_some() {
        let missing = |key: &String| !catalog_keys.contains(key) && !excluded.contains(key);
        if indexed.iter().any(missing)
            || receipt
                .as_ref()
                .is_some_and(|r| r.omitted.keys().any(missing))
        {
            coverage
                .details
                .uncertain
                .insert("source_scope_unknown".into(), 1);
        }
        return coverage;
    }
    // A catalog update can remove a source before the response is rendered.
    // Keep omissions from the served generation visible in that response.
    if let Some(receipt) = &receipt {
        for (key, reason) in &receipt.omitted {
            if !catalog_keys.contains(key) && !indexed.contains(key) {
                coverage.total_sessions += 1;
                *coverage.skipped.entry(reason.clone()).or_default() += 1;
            }
        }
    }
    let indexed_orphans = indexed.len().saturating_sub(coverage.scanned_sessions);
    if indexed_orphans > 0 {
        coverage
            .skipped
            .insert("index_orphaned".to_string(), indexed_orphans);
    }

    coverage
}

/// The sessions among `entries` that `.aicxignore` withheld whole, as the
/// parse ledger records them for their current source bytes
/// ([`SessionParseRecord::withheld`]).
///
/// Such a session has no document in CURRENT by design. Counted as unindexed,
/// it told the operator to re-run an index that withholds it again, forever.
/// A marker whose source changed since proves nothing about the new bytes,
/// and that session stays unindexed until a build reads them.
fn withheld_sessions<'a>(
    aicx_home: &Path,
    entries: impl IntoIterator<Item = &'a CatalogEntry>,
) -> Result<HashSet<String>> {
    let mut entries = entries.into_iter().peekable();
    if entries.peek().is_none() {
        return Ok(HashSet::new());
    }
    let user_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
    let visibility = crate::visibility::VisibilityPolicy::load_at(aicx_home, &user_home)?;
    if visibility.is_repo_empty() {
        return Ok(HashSet::new());
    }
    let ignore_fingerprint = visibility.repo_matcher().fingerprint();
    let ledger = load_parse_state(aicx_home, &ignore_fingerprint);
    let source_allow = crate::source_path::SourceAllowlist::for_operator(&user_home, aicx_home);
    let mut layout = ScopeLayoutProbe::default();
    Ok(entries
        .filter_map(|entry| {
            let key = session_state_key(&entry.agent, &entry.session_id);
            reusable_record(
                entry,
                &ledger,
                &key,
                &source_allow,
                &ignore_fingerprint,
                &mut layout,
            )
            .is_some_and(|record| record.withheld)
            .then_some(key)
        })
        .collect())
}

fn coverage_agent_key(agent: &str) -> String {
    let normalized: String = agent
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let normalized = normalized.trim_matches('_');
    if normalized.is_empty() {
        "unknown".to_string()
    } else {
        normalized.to_string()
    }
}

/// Search every matching passage inside one catalog session.
///
/// Cached extracts are read first. When no cache exists, the source is parsed
/// through the same signal-only parser and renderer used by `aicx index`; this
/// fallback is read-only and never materializes a cache file.
pub fn search_session_passages(
    aicx_home: &Path,
    session: &str,
    query: &str,
    context: usize,
    literal: bool,
) -> Result<SessionPassageReport> {
    if query.trim().is_empty() {
        anyhow::bail!("session passage query must not be empty");
    }
    let entry = crate::catalog::resolve_session(aicx_home, session)?.ok_or_else(|| {
        anyhow::anyhow!(
            "session `{session}` not in durable catalog; run `aicx catalog rebuild` first"
        )
    })?;
    let Some(document) = read_session_document(aicx_home, &entry)? else {
        anyhow::bail!("session `{session}` not found");
    };
    let hit_lines = matching_line_numbers(&document.body, query, literal)?;
    let spans = merge_context_spans(&hit_lines, document.body.lines().count(), context);
    let lines: Vec<&str> = document.body.lines().collect();
    let source_path = document.source_path;
    let document_path = document.document_path.display().to_string();
    let passages = spans
        .into_iter()
        .enumerate()
        .map(|(index, (start, end, match_lines))| SessionPassage {
            passage: index + 1,
            line_span: LineSpan { start, end },
            match_lines,
            text: lines[start - 1..end].join("\n"),
            source_path: source_path.clone(),
            document_path: document_path.clone(),
        })
        .collect();

    let mut coverage = SearchCoverage::single_session(true, &entry.agent);
    coverage.merge_source_details(&document.details);
    Ok(SessionPassageReport {
        session_id: entry.session_id,
        agent: entry.agent.clone(),
        query: query.to_string(),
        mode: if literal { "literal" } else { "token" },
        context,
        cache_hit: document.cache_hit,
        passages,
        coverage,
    })
}

/// Read a source-index search reference through the existing checked session
/// reader. Only catalog-admitted source/cache coordinates are candidates;
/// arbitrary files under extracts are not admitted by their pathname alone.
pub(crate) fn read_catalog_chunk_reference_at(
    aicx_home: &Path,
    reference: &crate::legacy_archive::ChunkRefSpec,
    max_chars: Option<usize>,
) -> Result<Option<crate::legacy_archive::ReadContextChunk>> {
    use crate::legacy_archive::{Kind, StoredContextFile};
    let entries = crate::catalog::read_entries_at(aicx_home)?;
    let user_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
    let source_allow = crate::source_path::SourceAllowlist::for_operator(&user_home, aicx_home);
    let mut candidates = Vec::new();
    for entry in &entries {
        let mut paths = vec![extract_path_for(aicx_home, &entry.agent, &entry.session_id)];
        if let Ok(source_path) = source_allow.resolve_file(entry.source_path.as_str()) {
            paths.push(source_path);
        }
        for path in paths {
            let file = StoredContextFile {
                path,
                project: entry.project.clone().unwrap_or_else(|| "_unknown".into()),
                repo: None,
                date_compact: entry.date.as_deref().unwrap_or_default().replace('-', ""),
                date_iso: entry.date.clone().unwrap_or_default(),
                kind: Kind::Conversations,
                agent: entry.agent.clone(),
                session_id: entry.session_id.clone(),
                chunk: 1,
            };
            if crate::legacy_archive::context_file_matches_spec(aicx_home, &file, reference) {
                candidates.push(file);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    let first = &candidates[0];
    anyhow::ensure!(
        candidates
            .iter()
            .all(|candidate| candidate.agent == first.agent
                && candidate.session_id == first.session_id),
        "ambiguous catalog chunk reference; use a full source or extract path"
    );
    let file = crate::legacy_archive::resolve_context_chunk_file(aicx_home, candidates, reference)?;
    let entry = entries
        .iter()
        .find(|entry| entry.agent == file.agent && entry.session_id == file.session_id)
        .ok_or_else(|| anyhow::anyhow!("resolved catalog session disappeared"))?;
    // Cache hash, live source fingerprint, repository scope and ignore rules
    // are checked by this shared path; stale cache files cannot override source.
    let Some(document) = read_session_document(aicx_home, entry)? else {
        return Ok(None);
    };
    let bytes = document.body.len() as u64;
    let content = crate::redact::redact_secrets(&document.body);
    let (content, truncated) = crate::legacy_archive::truncate_chars(content, max_chars);
    Ok(Some(crate::legacy_archive::ReadContextChunk {
        relative_path: file
            .path
            .strip_prefix(aicx_home)
            .unwrap_or(&file.path)
            .to_string_lossy()
            .replace('\\', "/"),
        path: file.path,
        project: file.project,
        date: file.date_iso,
        kind: file.kind.dir_name().into(),
        agent: file.agent,
        session_id: file.session_id,
        chunk: file.chunk,
        bytes,
        content,
        truncated,
    }))
}

fn read_session_document(
    aicx_home: &Path,
    entry: &CatalogEntry,
) -> Result<Option<SessionDocument>> {
    let user_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
    let visibility = crate::visibility::VisibilityPolicy::load_at(aicx_home, &user_home)?;
    if visibility.is_session_hidden(entry.cwd.as_deref(), Some(entry.source_path.as_str())) {
        return Ok(None);
    }
    let repo_path_ignore_fingerprint = visibility.repo_matcher().fingerprint();
    let cache_path = extract_path_for(aicx_home, &entry.agent, &entry.session_id);
    let source_allow = crate::source_path::SourceAllowlist::for_operator(&user_home, aicx_home);
    let prior_state = load_parse_state(aicx_home, &repo_path_ignore_fingerprint);
    let session_key = session_state_key(&entry.agent, &entry.session_id);
    if let Some(chunk) = try_reuse_cached_extract(
        aicx_home,
        entry,
        &prior_state,
        &session_key,
        &source_allow,
        &repo_path_ignore_fingerprint,
        &mut ScopeLayoutProbe::default(),
    ) {
        return Ok(Some(SessionDocument {
            body: crate::redact::redact_secrets(&chunk.text),
            source_path: entry.source_path.clone(),
            document_path: cache_path,
            cache_hit: true,
            details: chunk
                .metadata
                .get("source_coverage")
                .cloned()
                .and_then(|value| serde_json::from_value(value).ok())
                .unwrap_or_else(|| CoverageDetails::uncertain("legacy_coverage")),
        }));
    }
    let source_path = source_allow
        .resolve_file(entry.source_path.as_str())
        .with_context(|| {
            format!(
                "resolve catalog source agent={} session_id={}",
                entry.agent, entry.session_id
            )
        })?;
    let (parsed, coverage) = parse_catalog_source_checked(entry, &source_path, &source_allow)?;
    let SignalSession {
        frames,
        scope,
        details,
        ..
    } = signal_session(parsed.frames, visibility.repo_matcher());
    if frames.is_empty() && scope.hidden_scopes > 0 {
        return Ok(None);
    }
    let rendered = render_extract(entry, &frames);
    let details =
        extract_coverage(coverage.with_details(details), rendered.omitted_frames).details();
    Ok(Some(SessionDocument {
        body: rendered.body,
        source_path: entry.source_path.clone(),
        document_path: source_path,
        cache_hit: false,
        details,
    }))
}

/// Validate published per-session extracts against the same ledger and live
/// evidence used by incremental index builds. Missing/legacy/unverifiable rows
/// are omitted so callers can re-source them through the canonical reader.
pub(crate) fn validated_cached_extracts_at(
    aicx_home: &Path,
    entries: &[CatalogEntry],
) -> Result<ValidatedSourceExtracts> {
    let user_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
    let visibility = crate::visibility::VisibilityPolicy::load_at(aicx_home, &user_home)?;
    let repo_path_ignore_fingerprint = visibility.repo_matcher().fingerprint();
    let source_allow = crate::source_path::SourceAllowlist::for_operator(&user_home, aicx_home);
    let prior_state = load_parse_state(aicx_home, &repo_path_ignore_fingerprint);
    let mut layout = ScopeLayoutProbe::default();
    let mut validated = HashMap::new();
    let mut legacy_scope_unproven = BTreeSet::new();
    let mut ledger_unproven = BTreeSet::new();

    for entry in entries {
        let session_key = session_state_key(&entry.agent, &entry.session_id);
        let Some(record) = prior_state.sessions.get(&session_key) else {
            ledger_unproven.insert((entry.agent.clone(), entry.session_id.clone()));
            continue;
        };
        // Intent reads may never fall back to catalog-stamped fingerprints:
        // deletion, unreadability, or allowlist drift must invalidate the body.
        let Ok(live_path) = source_allow.resolve_file(entry.source_path.as_str()) else {
            continue;
        };
        if source_allow.open_file(&live_path).is_err() {
            continue;
        }
        let Some(live) = crate::catalog::live_source_bundle_fingerprint(&live_path) else {
            continue;
        };
        if live.len != record.source_len
            || live.modified_unix_nanos as u64 != record.source_mtime_ns
            || (!record.source_physical_identity.is_empty()
                && live.physical_identity != record.source_physical_identity)
            || live.bundle_fingerprint != record.source_bundle_fingerprint
        {
            continue;
        }
        let legacy = record.source_physical_identity.is_empty();
        let scope_layout_current = record.scope_environment
            == layout.fingerprint(entry.cwd.as_deref(), &record.scope_paths);
        if legacy
            && record.source_path == entry.source_path
            && (record.cwd != entry.cwd || !scope_layout_current)
        {
            legacy_scope_unproven.insert((entry.agent.clone(), entry.session_id.clone()));
            continue;
        }
        let Some(chunk) = try_reuse_cached_extract(
            aicx_home,
            entry,
            &prior_state,
            &session_key,
            &source_allow,
            &repo_path_ignore_fingerprint,
            &mut layout,
        ) else {
            continue;
        };
        let Some(after) = crate::catalog::live_source_bundle_fingerprint(&live_path) else {
            continue;
        };
        if after != live {
            continue;
        }
        let coverage = record
            .source_physical_identity
            .is_empty()
            .then_some(ConversationCoverage::LegacyUnknown)
            .or_else(|| record.coverage.clone())
            .unwrap_or(ConversationCoverage::LegacyUnknown);
        if matches!(coverage.base(), ConversationCoverage::Uncacheable) {
            continue;
        }
        let coverage = if coverage.details() == CoverageDetails::default() {
            coverage.base().clone()
        } else {
            coverage
        };
        validated.insert(
            (entry.agent.clone(), entry.session_id.clone()),
            ValidatedSourceExtract {
                aicx_home: aicx_home.to_path_buf(),
                extract_path: PathBuf::from(chunk.source_path),
                metadata: serde_json::json!({
                    "scope_conflict": chunk.metadata.get("scope_conflict").cloned(),
                    "scope_unattributed": chunk.metadata.get("scope_unattributed").cloned(),
                    "session_kind": chunk.metadata.get("session_kind").cloned(),
                }),
                coverage,
                scope: record.scope.clone(),
                extract_sha256: record.extract_sha256.clone(),
                source_path: live_path,
                source_fingerprint: live,
                repo_path_ignore_fingerprint: repo_path_ignore_fingerprint.clone(),
                scope_entry: entry.clone(),
                scope_receipt: ConversationScopeReceipt {
                    recorded_workdirs: record.scope_paths.clone(),
                    scope_environment: record.scope_environment.clone(),
                    scope_windows_closed: None,
                },
            },
        );
    }
    Ok(ValidatedSourceExtracts {
        extracts: validated,
        legacy_scope_unproven,
        ledger_unproven,
    })
}

fn matching_line_numbers(body: &str, query: &str, literal: bool) -> Result<Vec<usize>> {
    if literal {
        return Ok(body
            .lines()
            .enumerate()
            .filter(|(_, line)| contains_boundary_literal(line, query))
            .map(|(index, _)| index + 1)
            .collect());
    }

    let query_tokens = lexical_tokens(query);
    if query_tokens.is_empty() {
        anyhow::bail!("token query must contain at least one letter or digit");
    }
    Ok(body
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let line_tokens: HashSet<String> = lexical_tokens(line).into_iter().collect();
            query_tokens.iter().any(|token| line_tokens.contains(token))
        })
        .map(|(index, _)| index + 1)
        .collect())
}

fn lexical_tokens(value: &str) -> Vec<String> {
    value
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(|token| token.to_lowercase())
        .collect()
}

fn contains_boundary_literal(line: &str, query: &str) -> bool {
    let Some(first) = query.chars().next() else {
        return false;
    };
    let Some(last) = query.chars().next_back() else {
        return false;
    };
    line.match_indices(query).any(|(start, matched)| {
        let end = start + matched.len();
        let before = line[..start].chars().next_back();
        let after = line[end..].chars().next();
        (!is_identifier_char(first) || before.is_none_or(|ch| !is_identifier_char(ch)))
            && (!is_identifier_char(last) || after.is_none_or(|ch| !is_identifier_char(ch)))
    })
}

fn is_identifier_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn merge_context_spans(
    hit_lines: &[usize],
    total_lines: usize,
    context: usize,
) -> Vec<(usize, usize, Vec<usize>)> {
    let mut spans: Vec<(usize, usize, Vec<usize>)> = Vec::new();
    for &line in hit_lines {
        let start = line.saturating_sub(context).max(1);
        let end = line.saturating_add(context).min(total_lines);
        if let Some((_, previous_end, previous_hits)) = spans.last_mut()
            && start <= previous_end.saturating_add(1)
        {
            *previous_end = (*previous_end).max(end);
            previous_hits.push(line);
        } else {
            spans.push((start, end, vec![line]));
        }
    }
    spans
}

/// One parsed catalog source: the signal timeline plus, when the source went
/// through the full session parser, the card.v3 distillate materialization.
/// Signal-only fast paths (vibecrafted transcripts, oversized codex
/// rollouts) carry no model, so they stay v2-coverage — reported, not faked.
struct ParsedCatalogSource {
    frames: Vec<TimelineEntry>,
    distill: Option<crate::extraction::distill::materialize::IndexDistillate>,
    /// Every working directory the source recorded, sorted and distinct:
    /// what the index ledger fingerprints the repository layout from. Taken
    /// at the source, because frames alone lose it — a re-scoped window's
    /// frames carry the resolved checkout, not the cwd the turn recorded.
    recorded_workdirs: Vec<String>,
    /// False when a Codex turn window is still open. A tool call appended
    /// into that window re-scopes messages already parsed. Other agents and
    /// a Codex file whose last window was closed by `turn_context` are true.
    scope_windows_closed: bool,
}

/// Every working directory a parsed session RECORDED: each span's cwd as
/// written and each turn window's tool workdirs, whatever the verdict.
fn model_recorded_workdirs(model: &aicx_parser::engine::SessionModel) -> Vec<String> {
    let mut paths = BTreeSet::new();
    for segment in &model.segments {
        if let aicx_parser::engine::Known::Value(cwd) = &segment.cwd {
            paths.insert(cwd.clone());
        }
        paths.extend(segment.scope_workdirs.iter().cloned());
    }
    paths.into_iter().collect()
}

#[cfg(test)]
fn parse_catalog_source(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
) -> Result<ParsedCatalogSource> {
    Ok(parse_catalog_source_checked(entry, path, allow)?.0)
}

#[derive(Debug)]
struct SourceOpenFailure;

impl std::fmt::Display for SourceOpenFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("open catalog source")
    }
}

pub(crate) fn source_failure_reason(error: &anyhow::Error) -> &'static str {
    if error.is::<SourceOpenFailure>() {
        return "source_unreadable";
    }
    if error.is::<bounded::ProjectionTopologyLimit>() {
        return "branch_topology_limit";
    }
    use aicx_parser::engine::EngineError;
    use aicx_parser::engine::ReaderError;
    let reader =
        error
            .downcast_ref::<ReaderError>()
            .or_else(|| match error.downcast_ref::<EngineError>() {
                Some(EngineError::Reader(reader)) => Some(reader),
                _ => None,
            });
    match reader {
        Some(ReaderError::SourceTooLarge { .. } | ReaderError::ArtifactTooLarge { .. }) => {
            "source_reader_limit"
        }
        Some(ReaderError::Open { .. } | ReaderError::Read { .. }) => "source_unreadable",
        _ => "source_unreadable_or_unparseable",
    }
}

fn parse_catalog_source_checked(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
    parse_catalog_source_with_budget(entry, path, allow, MAX_FULL_PARSE_BYTES)
}

fn parse_catalog_source_with_budget(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
    full_parse_budget: u64,
) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
    let (mut parsed, coverage) = parse_source_frames(entry, path, allow, full_parse_budget)?;
    // A rollout says once, in its header, how the whole session was started.
    // Stamped here, both the full and the bounded reader carry it.
    if entry.agent == "codex"
        && let Some(header) =
            crate::sessions::codex_session_metadata_from_source(&allow.resolve_file(path)?)
    {
        for frame in &mut parsed.frames {
            if let Some(provenance) = &mut frame.utterance_provenance
                && provenance.author == crate::timeline::UtteranceAuthor::HumanOperator
                && provenance.author_basis == crate::timeline::AuthorBasis::ProviderFrame
            {
                provenance.origin = header.origin;
            }
        }
    }
    Ok((parsed, coverage))
}

fn parse_source_frames(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
    full_parse_budget: u64,
) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
    // Canonicalize + prove containment under approved source roots before any open.
    let path = allow
        .resolve_file(path)
        .with_context(|| format!("resolve catalog source {}", path.display()))?;
    // Provenance is established where the source is opened — the catalog
    // column only caches it, and cold rows never get refreshed by a hot-window
    // pass. Bounded header read, and only for rows that lack the column.
    let session_kind =
        crate::sessions::resolve_session_kind(&entry.agent, entry.session_kind.as_deref(), &path);

    if entry.agent == "vibecrafted" {
        let mut details = CoverageDetails::default();
        let file = allow
            .open_file(&path)
            .with_context(|| format!("open runtime transcript {}", path.display()))?;
        let message = if file.metadata()?.len() > full_parse_budget {
            read_bounded_runtime_transcript(BufReader::new(file), &mut details)?
        } else {
            use std::io::Read;
            let mut body = String::new();
            file.take(full_parse_budget + 1).read_to_string(&mut body)?;
            if body.len() as u64 > full_parse_budget {
                read_bounded_runtime_transcript(
                    BufReader::new(allow.open_file(&path)?),
                    &mut details,
                )?
            } else {
                let mut visible = RuntimeTranscript::default();
                for line in body.lines() {
                    visible.push(line);
                }
                clean_message_with_coverage(&visible.body, &mut details)
            }
        };
        // Token-stream runtime_runs logs interleave thought fragments with
        // visible text. Indexing the raw body made search surface
        // `{"type":"thought","data":"The"}` spam over real operator answers.
        if message.trim().is_empty() {
            return Ok((
                ParsedCatalogSource {
                    frames: Vec::new(),
                    distill: None,
                    recorded_workdirs: Vec::new(),
                    scope_windows_closed: true,
                },
                ConversationCoverage::CompleteVisible.with_details(details),
            ));
        }
        let modified = fs::metadata(&path)
            .ok()
            .and_then(|metadata| metadata.modified().ok());
        let (timestamp, timestamp_source, coverage) =
            vibecrafted_timestamp(modified, chrono::Utc::now());
        return Ok((
            ParsedCatalogSource {
                distill: None,
                recorded_workdirs: entry.cwd.iter().cloned().collect(),
                scope_windows_closed: true,
                frames: vec![TimelineEntry {
                    timestamp,
                    agent: entry.agent.clone(),
                    session_id: entry.session_id.clone(),
                    role: "assistant".to_string(),
                    message,
                    frame_class: None,
                    lineage_origin: None,
                    frame_kind: Some(FrameKind::AgentReply),
                    branch: None,
                    cwd: entry.cwd.clone(),
                    scope_conflict: false,
                    scope_unattributed: false,
                    scope_workdirs: Vec::new(),
                    session_kind: session_kind.clone(),
                    timestamp_source: Some(timestamp_source.to_owned()),
                    source_path: Some(entry.source_path.clone()),
                    source_sha256: None,
                    source_line_span: None,
                    utterance_provenance: None,
                }],
            },
            coverage.with_details(details),
        ));
    }

    if entry.agent == crate::importers::codescribe::CODESCRIBE_AGENT {
        if entry.session_id.starts_with("bus-") {
            return parse_codescribe_bus_source(entry, &path, allow, session_kind);
        }
        return parse_codescribe_transcript_source(entry, &path, session_kind);
    }

    let agent = match entry.agent.as_str() {
        "claude" => aicx_parser::engine::AgentKind::Claude,
        "codex" => aicx_parser::engine::AgentKind::Codex,
        "cursor" => aicx_parser::engine::AgentKind::Cursor,
        "gemini" => aicx_parser::engine::AgentKind::Gemini,
        "grok" => aicx_parser::engine::AgentKind::Grok,
        "junie" => aicx_parser::engine::AgentKind::Junie,
        "kimi" => aicx_parser::engine::AgentKind::Kimi,
        "copilot" => aicx_parser::engine::AgentKind::Copilot,
        "omp" | "pi" | "oh-my-pi" => aicx_parser::engine::AgentKind::Omp,
        "agy" | "antigravity" | "antigravity-cli" => aicx_parser::engine::AgentKind::Agy,
        other => anyhow::bail!("unsupported catalog agent `{other}`"),
    };
    let source_bytes = fs::metadata(&path)
        .with_context(|| format!("stat source {}", path.display()))?
        .len();
    if source_bytes > full_parse_budget && agent != aicx_parser::engine::AgentKind::Agy {
        return if agent == aicx_parser::engine::AgentKind::Codex {
            let (source, coverage) =
                parse_large_codex_signal_checked(entry, &path, allow, session_kind.as_deref())?;
            let mut details = coverage.details();
            if let Some(count) = details
                .partial_records
                .remove("record_limit_or_legacy_projection")
            {
                details
                    .partial_records
                    .insert("oversized_codex_record".into(), count);
                Ok((
                    source,
                    ConversationCoverage::WithDetails {
                        base: Box::new(coverage.base().clone()),
                        details,
                    },
                ))
            } else {
                Ok((source, coverage))
            }
        } else {
            bounded::project(entry, &path, allow, agent, session_kind.as_deref())
        };
    }
    let parsed = crate::parser_dispatch::parse_file(
        agent,
        &entry.session_id,
        entry.logical_session_id.clone(),
        &path,
    )?;
    let model = parsed.model();
    let coverage = coverage_from_model(model);
    let distillates = crate::extraction::distill::materialize::session_distillates(parsed.model());
    let distill = Some(crate::extraction::distill::materialize::index_metadata(
        &distillates,
    ));
    let mut frames = crate::output::timeline_entries_from_model(parsed.model());
    for frame in &mut frames {
        frame.session_kind = session_kind.clone();
    }
    Ok((
        ParsedCatalogSource {
            frames,
            distill,
            recorded_workdirs: model_recorded_workdirs(parsed.model()),
            scope_windows_closed: !parsed
                .model()
                .coverage
                .status
                .boundary_flags
                .open_turn_window,
        },
        coverage,
    ))
}

fn coverage_from_model(model: &aicx_parser::engine::SessionModel) -> ConversationCoverage {
    let mut details = CoverageDetails::default();
    // Some adapters warn about every missing terminator, including a complete
    // JSON object at EOF. Require positive consumption of that exact unit.
    if model.coverage.status.malformed_tail_present
        && !model.coverage.warnings.iter().any(|w| {
            w.kind == aicx_parser::engine::WarningKind::UnterminatedTail
                && model
                    .coverage
                    .consumed
                    .iter()
                    .any(|unit| unit.ordinal == w.first_ordinal)
        })
    {
        details.uncertain.insert("unfinished_source_tail".into(), 1);
    }
    for skipped in &model.coverage.skipped {
        use aicx_parser::engine::SkippedReason;
        if !skipped.reason.is_known_content()
            && (skipped.visible
                || matches!(
                    skipped.reason,
                    SkippedReason::Oversized | SkippedReason::Malformed
                ))
        {
            *details
                .partial_records
                .entry(skipped.reason.as_str().into())
                .or_default() += 1;
        }
    }
    // A consumed EOF unit needs no retry. A skipped malformed line is
    // deterministic for these bytes. Preserve the skipped count, and leave
    // unfinished tails and clock-dependent parses to their own retry paths.
    if !details.uncertain.contains_key("unfinished_source_tail")
        && (model.coverage.status.malformed_tail_present
            || details.partial_records.contains_key("malformed"))
        && !uses_wall_clock(model)
    {
        let skipped_records = details.partial_records.values().sum();
        return if skipped_records == 0 {
            ConversationCoverage::CompleteVisible
        } else {
            ConversationCoverage::WithDetails {
                base: Box::new(ConversationCoverage::BoundedProjection { skipped_records }),
                details,
            }
        };
    }
    model_conversation_coverage(model).with_details(details)
}

fn model_conversation_coverage(model: &aicx_parser::engine::SessionModel) -> ConversationCoverage {
    let status = &model.coverage.status;
    let complete = status.visible_completeness
        == aicx_parser::engine::VisibleCompleteness::CompleteVisible
        && !status.malformed_tail_present
        && !status.visible_event_lost;
    if complete && !uses_wall_clock(model) {
        ConversationCoverage::CompleteVisible
    } else {
        ConversationCoverage::Uncacheable
    }
}

fn uses_wall_clock(model: &aicx_parser::engine::SessionModel) -> bool {
    // Grok reserves Unknown start provenance for invalid non-empty created_at
    // that selected its wall-clock fallback. Other adapters (notably stable
    // Gemini Antigravity) may legitimately have no session-level start while
    // carrying deterministic timestamps on every turn.
    model.provenance.agent == aicx_parser::engine::AgentKind::Grok
        && matches!(
            model.provenance.started_at,
            aicx_parser::engine::Known::Unknown(_)
        )
}

fn vibecrafted_timestamp(
    modified: Option<std::time::SystemTime>,
    wall_clock: chrono::DateTime<chrono::Utc>,
) -> (
    chrono::DateTime<chrono::Utc>,
    &'static str,
    ConversationCoverage,
) {
    match modified {
        Some(modified) => (
            chrono::DateTime::<chrono::Utc>::from(modified),
            "source_mtime",
            ConversationCoverage::CompleteVisible,
        ),
        None => (
            wall_clock,
            "wall_clock_fallback",
            ConversationCoverage::Uncacheable,
        ),
    }
}

/// Read one cataloged session through the same allowlisted, signal-only parser
/// used by the lexical index.
///
/// Intent retrieval uses this path directly instead of reconstructing evidence
/// from retired per-frame cards. The returned path is canonical and proven to
/// live under the operator allowlist.
/// The requested frames PLUS the scope report of the whole session.
///
/// Scope is a property of the session, not of one role: the kind filter drops
/// the opposite role, so a report computed after it can see at most half the
/// evidence. A session whose assistant turns ran in a foreign checkout while
/// its user turns carry the baseline would then look homogeneous to both
/// passes — unreported as mixed, and cwd-less frames inheriting the catalog
/// project on the strength of evidence that was filtered away.
///
/// `.aicxignore` narrows the same evidence one layer deeper, so the count of
/// scopes it hid travels with the report: an ignored BASELINE would otherwise
/// leave a foreign cwd looking like the session's only scope.
#[cfg(test)]
pub(crate) fn read_catalog_signal_with_scope_at(
    aicx_home: &Path,
    entry: &CatalogEntry,
    frame_kind: FrameKind,
) -> Result<(
    PathBuf,
    Vec<TimelineEntry>,
    crate::extraction::conversation::ScopeReport,
)> {
    // The report arrives already built, on the whole session and on the
    // evidence the privacy filter removed; there is nothing here to re-attach.
    let (source_path, mut frames, scope) = read_catalog_conversation_at(aicx_home, entry)?;
    frames.retain(|frame| frame_matches_kind(frame, frame_kind));
    Ok((source_path, frames, scope))
}

/// Read one cataloged session as the clean user/assistant conversation used by
/// current operator surfaces. System prompts, tool payloads, and thought
/// frames are removed before callers build previews or retrieval records.
pub(crate) fn read_catalog_conversation_at(
    aicx_home: &Path,
    entry: &CatalogEntry,
) -> Result<(
    PathBuf,
    Vec<TimelineEntry>,
    crate::extraction::conversation::ScopeReport,
)> {
    let (path, frames, scope, _) = read_catalog_conversation_checked_at(aicx_home, entry)?;
    Ok((path, frames, scope))
}

/// Same reader as the public conversation path, with parser coverage retained
/// for callers that persist derived claims. Partial visible reads remain usable
/// for this request, but must not become a trusted warm cache.
pub(crate) fn read_catalog_conversation_checked_at(
    aicx_home: &Path,
    entry: &CatalogEntry,
) -> Result<(
    PathBuf,
    Vec<TimelineEntry>,
    crate::extraction::conversation::ScopeReport,
    ConversationCoverage,
)> {
    let (path, frames, scope, coverage, _) =
        read_catalog_conversation_checked_with_scope_receipt_at(aicx_home, entry)?;
    Ok((path, frames, scope, coverage))
}

pub(crate) fn read_catalog_conversation_checked_with_scope_receipt_at(
    aicx_home: &Path,
    entry: &CatalogEntry,
) -> Result<(
    PathBuf,
    Vec<TimelineEntry>,
    crate::extraction::conversation::ScopeReport,
    ConversationCoverage,
    ConversationScopeReceipt,
)> {
    read_conversation_with_budget(aicx_home, entry, MAX_FULL_PARSE_BYTES)
}

pub(crate) fn read_conversation_with_budget(
    aicx_home: &Path,
    entry: &CatalogEntry,
    full_parse_budget: u64,
) -> Result<(
    PathBuf,
    Vec<TimelineEntry>,
    crate::extraction::conversation::ScopeReport,
    ConversationCoverage,
    ConversationScopeReceipt,
)> {
    let user_home = crate::os_user_home().unwrap_or_else(|| aicx_home.to_path_buf());
    let source_allow = crate::source_path::SourceAllowlist::for_operator(&user_home, aicx_home);
    let source_path = source_allow
        .resolve_file(entry.source_path.as_str())
        .context(SourceOpenFailure)?;
    let (mut parsed_source, coverage) =
        parse_catalog_source_with_budget(entry, &source_path, &source_allow, full_parse_budget)?;
    let scope_windows_closed = parsed_source.scope_windows_closed;
    let recorded_workdirs = parsed_source.recorded_workdirs.clone();
    let visibility = crate::visibility::VisibilityPolicy::load_at(aicx_home, &user_home)?;
    if parsed_source.frames.iter().any(|frame| {
        frame.utterance_provenance.as_ref().is_some_and(|proof| {
            proof.author_basis == crate::timeline::AuthorBasis::UnverifiedDelivery
        })
    }) {
        let lookup = load_bus_delivery_lookup(&visibility);
        for frame in &mut parsed_source.frames {
            lookup.link_frame(frame);
        }
    }
    let SignalSession {
        mut frames,
        mut scope,
        details,
        ..
    } = signal_session(parsed_source.frames, visibility.repo_matcher());
    if visibility.is_cwd_hidden(Some(entry.source_path.as_str()))
        || visibility.is_source_path_hidden(&source_path)
    {
        frames.clear();
        scope.hidden_scopes = scope.hidden_scopes.max(1);
    }
    let coverage = coverage.with_details(details);
    let scope_environment =
        ScopeLayoutProbe::default().fingerprint(entry.cwd.as_deref(), &recorded_workdirs);
    Ok((
        source_path,
        frames,
        scope,
        coverage,
        ConversationScopeReceipt {
            recorded_workdirs,
            scope_environment,
            scope_windows_closed: Some(scope_windows_closed),
        },
    ))
}

/// A parsed session reduced to its signal frames, with the scope of every
/// frame it parsed.
struct SignalSession {
    /// User and assistant frames, cleaned, with the denied ones removed.
    frames: Vec<TimelineEntry>,
    scope: crate::extraction::conversation::ScopeReport,
    /// Some turn window of the session could not be placed.
    unattributed: bool,
    /// The latest signal frame the session recorded, before `.aicxignore`
    /// withheld any: the session's own recency, which dates a flagged chunk
    /// ([`chunk_date`]).
    recency: Option<chrono::DateTime<chrono::Utc>>,
    details: CoverageDetails,
}

/// Sort a parsed session, judge its scope and privacy, then project it onto
/// signal frames.
///
/// The order is the point. A turn window whose only foreign workdir sits on a
/// tool call has no user or assistant frame to carry it, so a report built
/// after the signal projection forgot that checkout: the session looked
/// homogeneous, the index published it whole under its catalog project, and a
/// cwd-less frame inherited that bucket in intents. The same holds for a
/// window that could not be placed, and for a denied cwd seen only on a call.
fn signal_session(
    mut frames: Vec<TimelineEntry>,
    ignore: &crate::legacy_archive::RepoPathIgnoreMatcher,
) -> SignalSession {
    frames.sort_by_key(|frame| frame.timestamp);
    let recency = frames
        .iter()
        .rev()
        .find(|frame| is_signal_frame(frame))
        .map(|frame| frame.timestamp);
    let scope = filter_ignored_frames(&mut frames, ignore);
    let unattributed = frames.iter().any(|frame| frame.scope_unattributed);
    let mut details = CoverageDetails::default();
    frames.retain(|frame| {
        if is_signal_frame(frame) {
            return true;
        }
        if matches!(
            frame.frame_kind,
            Some(FrameKind::UserMsg | FrameKind::AgentReply)
        ) && looks_like_binary_payload(&frame.message)
        {
            *details
                .truncated
                .entry("binary_or_unbroken_token".into())
                .or_default() += 1;
        }
        false
    });
    for frame in &mut frames {
        clean_signal_frame(frame, &mut details);
    }
    frames.retain(|frame| !frame.message.trim().is_empty());
    SignalSession {
        frames,
        scope,
        unattributed,
        recency,
        details,
    }
}

/// Drop frames whose cwd the operator hid, and report the session's scope.
///
/// The privacy filter and the scope report are deliberately ONE step. A report
/// built after the filter has already lost the hidden evidence, and a caller
/// that has to remember to re-attach it is a caller that can forget: that is
/// precisely how a session whose baseline is hidden comes back looking
/// homogeneous, letting its remaining frames inherit the cataloged project.
///
/// A frame is judged on every checkout its turn window touched, not only on
/// its `cwd`: the window's recorded workdirs are tested too. A conflict window
/// has no `cwd` to test at all, and a window absorbed into its baseline still
/// ran inside the paths it names — judging `cwd` alone published exactly the
/// denied checkout that made the window mixed.
///
/// The hidden repositories are counted, never named — scope honesty must not
/// re-publish a path `.aicxignore` exists to hide. Each denied path counts as
/// the checkout it resolves to here, so one repository reached through its
/// root and a subdirectory is one hidden scope, not two.
pub(crate) fn filter_ignored_frames(
    frames: &mut Vec<TimelineEntry>,
    ignore: &crate::legacy_archive::RepoPathIgnoreMatcher,
) -> crate::extraction::conversation::ScopeReport {
    filter_ignored_frames_with_session_cwd(frames, None, ignore)
}

/// Filter frames excluded by `.aicxignore`, judging every frame's `cwd` and
/// `scope_workdirs` (plus `session_cwd` as a fallback for frames carrying
/// neither) and returning the scope report with hidden scope count.
pub fn filter_ignored_frames_with_session_cwd(
    frames: &mut Vec<TimelineEntry>,
    session_cwd: Option<&str>,
    ignore: &crate::legacy_archive::RepoPathIgnoreMatcher,
) -> crate::extraction::conversation::ScopeReport {
    if ignore.is_empty() {
        return crate::extraction::conversation::scope_report_for_entries(frames);
    }
    let session_cwd_ignored = ignore.ignores_cwd(session_cwd);
    let mut identities: BTreeMap<String, String> = BTreeMap::new();
    let mut hidden = std::collections::BTreeSet::new();
    frames.retain(|frame| {
        let mut denied: Vec<&str> = frame
            .cwd
            .as_deref()
            .into_iter()
            .chain(frame.scope_workdirs.iter().map(String::as_str))
            .map(str::trim)
            .filter(|path| !path.is_empty() && ignore.ignores_cwd(Some(path)))
            .collect();
        let has_explicit_scope = frame
            .cwd
            .as_deref()
            .map(str::trim)
            .is_some_and(|p| !p.is_empty())
            || frame.scope_workdirs.iter().any(|p| !p.trim().is_empty());
        if denied.is_empty()
            && !has_explicit_scope
            && session_cwd_ignored
            && let Some(cwd) = session_cwd.map(str::trim).filter(|p| !p.is_empty())
        {
            denied.push(cwd);
        }
        for path in &denied {
            let identity = identities
                .entry((*path).to_owned())
                .or_insert_with(|| normalize_workdir(path, None).scope_path());
            hidden.insert(identity.clone());
        }
        denied.is_empty()
    });
    let mut report = crate::extraction::conversation::scope_report_for_entries(frames);
    report.hidden_scopes = hidden.len();
    report
}

pub(crate) fn frame_matches_kind(frame: &TimelineEntry, requested: FrameKind) -> bool {
    frame.frame_kind.unwrap_or(match frame.role.as_str() {
        "user" => FrameKind::UserMsg,
        "assistant" => FrameKind::AgentReply,
        _ => FrameKind::SystemNote,
    }) == requested
}

/// Record that the current turn window holds a record this reader could not
/// parse — drained over-cap or malformed — whose visible bytes may be a tool
/// call, and so may hide the window's only foreign workdir. The window then
/// fails closed to unattributed, exactly as the full Codex adapter's
/// `note_opaque_window` decides for the same two cases.
///
/// Returns whether the record may have been a call. A window whose only call
/// is one this reader cannot read still ran a call, and still has to carry
/// its verdict into the session's report: without a carrier frame the window
/// flushes empty and the opaque evidence goes with it.
fn note_opaque_record(window_workdirs: &mut Vec<WorkdirEvidence>, line: &str) -> bool {
    if !aicx_parser::engine::truncated_record_is_tool_call(line) {
        return false;
    }
    if !window_workdirs.contains(&WorkdirEvidence::Opaque) {
        window_workdirs.push(WorkdirEvidence::Opaque);
    }
    true
}

/// The `timestamp` an unreadable record still shows in its visible head, or
/// now — the fallback a readable record without one gets as well. Codex
/// writes the envelope's timestamp first, so it survives the cap.
fn visible_head_timestamp(line: &str) -> chrono::DateTime<chrono::Utc> {
    static TIMESTAMP_RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = TIMESTAMP_RE.get_or_init(|| {
        regex::Regex::new(r#""timestamp"\s*:\s*"([^"]{1,64})""#).expect("valid regex")
    });
    re.captures(line)
        .and_then(|caps| chrono::DateTime::parse_from_rfc3339(&caps[1]).ok())
        .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
        .unwrap_or_else(chrono::Utc::now)
}

/// Bounded signal-only reader for oversized Codex rollouts.
///
/// Historical rollouts can exceed hundreds of MB because tool results and
/// pasted artifacts share the JSONL. The full canonical projection pays for
/// all of that noise. This path drains over-cap records without allocating
/// them and deserializes only bounded message records. The one other frame it
/// keeps is a single, empty tool-call frame for a turn window that ran calls
/// and holds no message: the carrier of that window's verdict.
#[cfg(test)]
fn parse_large_codex_signal(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
    session_kind: Option<&str>,
) -> Result<ParsedCatalogSource> {
    Ok(parse_large_codex_signal_checked(entry, path, allow, session_kind)?.0)
}

fn parse_large_codex_signal_checked(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
    session_kind: Option<&str>,
) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
    // `path` is already resolve_file'd by the caller; open through the allowlist.
    let mut file = allow
        .open_file(path)
        .with_context(|| format!("open source {}", path.display()))?;
    // read_line_capped drains oversized records without exposing whether the
    // drained tail was terminated. Check EOF on this same descriptor first.
    use std::io::{Read, Seek, SeekFrom};
    let mut stable = true;
    if file.metadata()?.len() > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8];
        file.read_exact(&mut last)?;
        stable = last[0] == b'\n';
        file.seek(SeekFrom::Start(0))?;
    }
    let unterminated = !stable;
    let mut missing_timestamp = false;
    let mut tail_parsed = false;
    let mut reader = BufReader::new(file);
    let mut frames = Vec::new();
    let mut line_no = 0u64;
    let mut skipped_records = 0usize;
    let mut malformed_records = 0usize;
    let mut truncated = CoverageDetails::default();
    let mut retained_bytes = 0usize;
    let mut retained_omissions = 0usize;
    let mut response_chat = false;
    let mut response_agent_message = false;
    // Turn-window effective scope: message frames buffer per window between
    // `turn_context` records; explicit tool-call workdirs collected inside the
    // window can re-scope the whole window (never per-frame flip-flop).
    let mut baseline_cwd = entry.cwd.clone();
    // The latest `turn_context` withheld its cwd: see `flush_scope_window`.
    let mut baseline_withheld = false;
    let mut window_frames: Vec<TimelineEntry> = Vec::new();
    let mut window_workdirs: Vec<WorkdirEvidence> = Vec::new();
    // The window's first tool call, readable or not. A window that ran calls
    // and said nothing still has to carry its verdict into the session's
    // scope report, which the full adapter does through its tool-call frames:
    // this reader keeps ONE call frame for such a window, never one per call.
    let mut window_call: Option<(chrono::DateTime<chrono::Utc>, u64)> = None;
    let mut recorded_workdirs = BTreeSet::new();
    let frame = |role: &str,
                 frame_kind: FrameKind,
                 message: String,
                 timestamp: chrono::DateTime<chrono::Utc>,
                 line_no: u64,
                 cwd: Option<String>| TimelineEntry {
        timestamp,
        agent: entry.agent.clone(),
        session_id: entry.session_id.clone(),
        role: role.to_string(),
        message,
        frame_class: None,
        lineage_origin: None,
        frame_kind: Some(frame_kind),
        branch: None,
        cwd,
        scope_conflict: false,
        scope_unattributed: false,
        scope_workdirs: Vec::new(),
        session_kind: session_kind.map(str::to_owned),
        timestamp_source: Some("record".to_string()),
        source_path: Some(entry.source_path.clone()),
        source_sha256: None,
        source_line_span: Some((line_no, line_no)),
        utterance_provenance: None,
    };
    let call_frame = |call: Option<(chrono::DateTime<chrono::Utc>, u64)>, cwd: Option<String>| {
        call.map(|(timestamp, line)| {
            frame(
                "tool",
                FrameKind::ToolCall,
                String::new(),
                timestamp,
                line,
                cwd,
            )
        })
    };
    let record_timestamp = |value: &serde_json::Value| {
        value
            .get("timestamp")
            .and_then(serde_json::Value::as_str)
            .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
            .map(|timestamp| timestamp.with_timezone(&chrono::Utc))
    };
    loop {
        line_no += 1;
        let record = match crate::sanitize::read_line_capped(&mut reader, MAX_JSONL_RECORD_BYTES) {
            Ok(Some(record)) => {
                tail_parsed = false;
                record
            }
            Ok(None) => break,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                tail_parsed = false;
                malformed_records += 1;
                stable = false;
                if !window_workdirs.contains(&WorkdirEvidence::Opaque) {
                    window_workdirs.push(WorkdirEvidence::Opaque);
                }
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if record.exceeded {
            skipped_records += 1;
            // An over-cap record is drained, never parsed. When its visible
            // head says it was a tool-call envelope, the window MIGHT have
            // moved repos and this reader will never know: record unreadable
            // evidence so the window fails closed to unattributed instead of
            // silently keeping the baseline project.
            if note_opaque_record(&mut window_workdirs, &record.line) {
                window_call.get_or_insert_with(|| (visible_head_timestamp(&record.line), line_no));
            }
            continue;
        }
        if record.line.trim().is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&record.line) else {
            malformed_records += 1;
            stable = false;
            // A malformed record never becomes a value either, so its workdir
            // is just as invisible: the full adapter treats both alike.
            if note_opaque_record(&mut window_workdirs, &record.line) {
                window_call.get_or_insert_with(|| (visible_head_timestamp(&record.line), line_no));
            }
            continue;
        };
        tail_parsed = true;
        if value.get("type").and_then(serde_json::Value::as_str) == Some("turn_context") {
            if window_frames.is_empty() {
                window_frames.extend(call_frame(window_call, baseline_cwd.clone()));
            }
            window_call = None;
            flush_scope_window(
                &mut window_frames,
                &mut window_workdirs,
                baseline_cwd.as_deref(),
                baseline_withheld,
                &mut frames,
                &mut recorded_workdirs,
            );
            // A `turn_context` REPLACES the baseline, exactly as in the full
            // adapter: one without a cwd says this turn's directory is
            // unknown. Keeping the previous cwd instead guessed that the turn
            // stayed put, admitted it under the earlier checkout, and resolved
            // its relative workdirs against a stale baseline.
            baseline_cwd = value
                .get("payload")
                .and_then(|payload| payload.get("cwd"))
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|cwd| !cwd.is_empty())
                .map(str::to_owned);
            baseline_withheld = baseline_cwd.is_none();
            continue;
        }
        // Tool calls arrive in BOTH Codex envelopes: `response_item` and
        // `event_msg`. The full adapter accepts both (`push_tool_turn` is
        // reached from either), so a bounded reader that only looked at
        // `response_item` lost every workdir of an `event_msg`-shaped rollout
        // and left its foreign turns inheriting the baseline project.
        let record_type = value.get("type").and_then(serde_json::Value::as_str);
        if !matches!(record_type, Some("response_item") | Some("event_msg")) {
            continue;
        }
        let Some(payload) = value.get("payload") else {
            continue;
        };
        let payload_type = payload.get("type").and_then(serde_json::Value::as_str);
        if payload_type.is_some_and(is_tool_call_payload_type) {
            for workdir in tool_call_workdirs(payload) {
                if !window_workdirs.contains(&workdir) {
                    window_workdirs.push(workdir);
                }
            }
            // A carrier's wall-clock fallback does not make the projection
            // time-dependent: the signal projection drops tool-call frames
            // before anything is served or cached, and the scope report their
            // verdict feeds is built from sets and counts, not order.
            window_call.get_or_insert_with(|| {
                (
                    record_timestamp(&value).unwrap_or_else(chrono::Utc::now),
                    line_no,
                )
            });
            continue;
        }
        let (role, fallback) = match (record_type, payload_type) {
            (Some("response_item"), Some("message")) => {
                let Some(role @ ("user" | "assistant")) =
                    payload.get("role").and_then(serde_json::Value::as_str)
                else {
                    continue;
                };
                response_chat = true;
                (role, false)
            }
            (Some("response_item"), Some("agent_message")) => {
                response_agent_message = true;
                // Inter-agent envelopes are control traffic, never human speech.
                continue;
            }
            (Some("event_msg"), Some("user_message")) if !response_chat => ("user", true),
            (Some("event_msg"), Some("agent_message"))
                if !response_chat && !response_agent_message =>
            {
                ("assistant", true)
            }
            _ => continue,
        };
        use aicx_parser::adapters::codex::{classify_rollout_chat, rollout_message_id};
        use aicx_parser::engine::{FrameClass, RawUnitRef, TransportRole};
        let transport_role = if role == "user" {
            TransportRole::User
        } else {
            TransportRole::Assistant
        };
        let evidence = RawUnitRef {
            evidence_event_id: String::new(),
            coverage_ordinal: line_no,
            physical_ordinal: line_no,
            locator: String::new(),
            unit_kind: String::new(),
            artifact: String::new(),
            content_hash: String::new(),
            original_bytes: record.line.len() as u64,
        };
        let recorded_time = record_timestamp(&value);
        let provider_event_id = (!fallback).then(|| rollout_message_id(payload)).flatten();
        let mut source_part = 0u32;
        for classified in classify_rollout_chat(payload, transport_role, fallback, evidence) {
            let part = source_part;
            source_part += match &classified.class {
                FrameClass::ShellAction { result, .. } if !result.text.is_empty() => 2,
                _ if classified.content.is_empty() => 0,
                _ => 1,
            };
            let (role, frame_kind) = match &classified.class {
                FrameClass::Human { .. } | FrameClass::EchoSeal { .. } => {
                    ("user", FrameKind::UserMsg)
                }
                FrameClass::AssistantFinal => ("assistant", FrameKind::AgentReply),
                _ => continue,
            };
            if classified.content.trim().is_empty() {
                continue;
            }
            // Keep the original in memory only for the existing capped record
            // budget. The shared signal projection performs the redaction.
            let size = std::mem::size_of::<TimelineEntry>()
                + std::mem::size_of::<crate::timeline::UtteranceProvenance>()
                + classified.content.len()
                + entry.source_path.len()
                + entry.session_id.len()
                + baseline_cwd.as_ref().map_or(0, String::len)
                + 180; // Event key and provider event ID allocations.
            if retained_bytes.saturating_add(size) > crate::utterances::SESSION_BYTE_BUDGET as usize
            {
                retained_omissions += 1;
                continue;
            }
            retained_bytes += size;
            let timestamp = recorded_time.unwrap_or_else(|| {
                stable = false;
                missing_timestamp = true;
                chrono::DateTime::UNIX_EPOCH
            });
            let mut message_frame = frame(
                role,
                frame_kind,
                classified.content,
                timestamp,
                line_no,
                baseline_cwd.clone(),
            );
            message_frame.frame_class = Some(classified.class);
            message_frame.session_id = entry
                .logical_session_id
                .clone()
                .unwrap_or_else(|| crate::parser_dispatch::safe_source_id(&entry.session_id));
            message_frame.attach_native_provenance(
                recorded_time,
                None,
                part,
                provider_event_id.clone(),
            );
            mark_unlinked_delivery(&mut message_frame);
            message_frame.timestamp_source = Some(
                match (fallback, recorded_time.is_some()) {
                    (true, true) => "stream_fallback_record",
                    (true, false) => "stream_fallback_unknown",
                    (false, true) => "record",
                    (false, false) => "unknown",
                }
                .to_owned(),
            );
            window_frames.push(message_frame);
        }
    }
    // The final flush drains the window that a `turn_context` never closed.
    // A later tool call in that window re-scopes the messages already in it.
    let scope_windows_closed = window_frames.is_empty() && window_call.is_none();
    if window_frames.is_empty() {
        window_frames.extend(call_frame(window_call, baseline_cwd.clone()));
    }
    flush_scope_window(
        &mut window_frames,
        &mut window_workdirs,
        baseline_cwd.as_deref(),
        baseline_withheld,
        &mut frames,
        &mut recorded_workdirs,
    );
    // Native Codex suppresses the event envelopes only if a canonical chat
    // envelope was actually present somewhere in the source.
    frames.retain_mut(|frame| {
        let source = frame.timestamp_source.as_deref();
        if matches!(
            source,
            Some("stream_fallback_record" | "stream_fallback_unknown")
        ) {
            if response_chat || (frame.role == "assistant" && response_agent_message) {
                return false;
            }
            frame.timestamp_source = Some(if source == Some("stream_fallback_record") {
                "record".to_owned()
            } else {
                "unknown".to_owned()
            });
        }
        true
    });
    if retained_omissions > 0 {
        truncated
            .truncated
            .insert("retained_projection_limit".into(), retained_omissions);
    }
    Ok((
        ParsedCatalogSource {
            frames,
            distill: None,
            recorded_workdirs: recorded_workdirs.into_iter().collect(),
            scope_windows_closed,
        },
        if stable {
            ConversationCoverage::BoundedProjection { skipped_records }.with_details(truncated)
        } else {
            let mut details = CoverageDetails::default();
            if unterminated && !tail_parsed {
                details.uncertain.insert("unfinished_source_tail".into(), 1);
            }
            if skipped_records > 0 {
                details
                    .partial_records
                    .insert("record_limit_or_legacy_projection".into(), skipped_records);
            }
            if malformed_records > 0 {
                details
                    .partial_records
                    .insert("malformed".into(), malformed_records);
            }
            details.merge(&truncated);
            if !missing_timestamp && (!unterminated || tail_parsed) {
                ConversationCoverage::WithDetails {
                    base: Box::new(ConversationCoverage::BoundedProjection {
                        skipped_records: skipped_records + malformed_records,
                    }),
                    details,
                }
            } else if details == CoverageDetails::default() {
                ConversationCoverage::Uncacheable
            } else {
                ConversationCoverage::Uncacheable.with_details(details)
            }
        },
    ))
}

/// Stamp a buffered turn window with its effective scope and drain it into the
/// session frame list: one consistent foreign repo re-scopes the whole window
/// (including messages before the first tool call); proven-divergent evidence
/// marks every frame conflicted, while unresolved foreign evidence leaves a
/// durable do-not-inherit mark on every frame of the window. Every frame also
/// carries the window's recorded workdirs, whatever the verdict, and the
/// recorded baseline whenever the verdict takes it out of `cwd`, so the
/// `.aicxignore` filter judges each checkout the window touched.
///
/// `withheld` says the window's `turn_context` carried no cwd. Its frames then
/// have none either, and a frame without a cwd inherits the session's bucket
/// downstream — the very turn the record refused to place. Unless the window's
/// calls place it, it is unattributed, as in the full adapter. A source that
/// never records a per-turn cwd is not withheld and keeps that inheritance.
///
/// `session_workdirs` collects the baseline and recorded workdirs of every
/// window that produced frames: the paths whose layout its verdict read,
/// which a re-scoped frame's resolved cwd no longer spells.
fn flush_scope_window(
    window_frames: &mut Vec<TimelineEntry>,
    window_workdirs: &mut Vec<WorkdirEvidence>,
    baseline: Option<&str>,
    withheld: bool,
    frames: &mut Vec<TimelineEntry>,
    session_workdirs: &mut BTreeSet<String>,
) {
    if !window_frames.is_empty() {
        let recorded: Vec<String> = window_workdirs
            .iter()
            .filter_map(WorkdirEvidence::path)
            .map(|workdir| recorded_workdir(workdir, baseline))
            .fold(Vec::new(), |mut acc, workdir| {
                if !acc.contains(&workdir) {
                    acc.push(workdir);
                }
                acc
            });
        session_workdirs.extend(baseline.map(str::to_owned));
        session_workdirs.extend(recorded.iter().cloned());
        let (scope, path) = effective_window_scope(window_workdirs, baseline);
        // A re-scope moves `cwd` to the workdirs' root and a conflict clears
        // it, yet the window still ran in its recorded baseline: the baseline
        // joins the paths the deny list judges, standing in for the `cwd` it
        // no longer is.
        let judged = match baseline {
            Some(baseline)
                if matches!(scope, WindowScope::Consistent | WindowScope::Conflict)
                    && !recorded.iter().any(|path| path == baseline) =>
            {
                std::iter::once(baseline.to_owned())
                    .chain(recorded.iter().cloned())
                    .collect()
            }
            _ => recorded,
        };
        for frame in window_frames.iter_mut() {
            frame.scope_workdirs.clone_from(&judged);
        }
        match scope {
            WindowScope::Consistent => {
                if let Some(path) = path {
                    for frame in window_frames.iter_mut() {
                        frame.cwd = Some(path.clone());
                    }
                }
            }
            WindowScope::Conflict => {
                for frame in window_frames.iter_mut() {
                    frame.cwd = None;
                    frame.scope_conflict = true;
                }
            }
            // Unresolved foreign evidence: durable do-not-inherit mark. The
            // baseline cwd stays for structure, but the frame never counts as
            // positive project evidence downstream.
            WindowScope::Unattributed => {
                for frame in window_frames.iter_mut() {
                    frame.scope_unattributed = true;
                }
            }
            WindowScope::Baseline if withheld => {
                for frame in window_frames.iter_mut() {
                    frame.scope_unattributed = true;
                }
            }
            WindowScope::Baseline => {}
        }
        for frame in window_frames.iter_mut() {
            if let Some(provenance) = &mut frame.utterance_provenance {
                provenance.scope_basis =
                    if frame.scope_conflict || frame.scope_unattributed || frame.cwd.is_none() {
                        crate::timeline::UtteranceScopeBasis::Unknown
                    } else {
                        crate::timeline::UtteranceScopeBasis::ProviderWorkdir
                    };
            }
        }
        frames.append(window_frames);
    }
    window_workdirs.clear();
}

fn is_signal_frame(frame: &TimelineEntry) -> bool {
    let signal_kind = match frame.frame_kind {
        Some(FrameKind::UserMsg | FrameKind::AgentReply) => true,
        Some(FrameKind::ToolCall | FrameKind::InternalThought | FrameKind::SystemNote) => false,
        None => matches!(frame.role.as_str(), "user" | "assistant"),
    };
    signal_kind
        && !crate::extraction::is_harness_injected_noise(&frame.role, &frame.message)
        && !looks_like_binary_payload(&frame.message)
}

/// One Codescribe bus catalog session: the ledger replayed and narrowed to
/// the receiving agent session the row names. The operator's words become
/// `user` frames, the receiver's own bus replies `assistant` frames. A row the
/// ledger no longer delivers to yields no frames rather than someone else's.
fn parse_codescribe_bus_source(
    entry: &CatalogEntry,
    path: &Path,
    allow: &crate::source_path::SourceAllowlist,
    session_kind: Option<String>,
) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
    let file = allow
        .open_file(path)
        .with_context(|| format!("open codescribe bus ledger {}", path.display()))?;
    let replay = crate::importers::codescribe_bus::replay_bus_reader(file)
        .with_context(|| format!("read codescribe bus ledger {}", path.display()))?;
    let mut frames = crate::importers::codescribe_bus::bus_session_frames(
        path,
        &replay,
        &entry.session_id,
        entry.cwd.as_deref(),
    )
    .unwrap_or_default();
    for frame in &mut frames {
        frame.session_kind = session_kind.clone();
    }
    let coverage = match replay.skipped_records() {
        0 => ConversationCoverage::CompleteVisible,
        skipped_records => ConversationCoverage::BoundedProjection { skipped_records },
    };
    Ok((
        ParsedCatalogSource {
            frames,
            distill: None,
            recorded_workdirs: entry.cwd.iter().cloned().collect(),
            scope_windows_closed: true,
        },
        coverage,
    ))
}

struct BusDeliverySources<'a> {
    ledgers: BTreeMap<
        &'a str,
        (
            Option<crate::session_catalog::SourceFingerprint>,
            Vec<&'a str>,
        ),
    >,
}

fn bus_delivery_sources<'a>(
    entries: &'a [CatalogEntry],
    allow: &crate::source_path::SourceAllowlist,
    visibility: &crate::visibility::VisibilityPolicy,
) -> BusDeliverySources<'a> {
    let mut ledgers = BTreeMap::new();
    for entry in entries {
        if entry.agent != crate::importers::codescribe::CODESCRIBE_AGENT
            || !entry.session_id.starts_with("bus-")
            || visibility.is_session_hidden(entry.cwd.as_deref(), Some(&entry.source_path))
        {
            continue;
        }
        let Ok(path) = allow.resolve_file(&entry.source_path) else {
            continue;
        };
        if visibility.is_source_path_hidden(&path) {
            continue;
        }
        let (_, recipients) = ledgers
            .entry(entry.source_path.as_str())
            .or_insert_with(|| {
                (
                    crate::catalog::live_source_bundle_fingerprint(&path),
                    Vec::new(),
                )
            });
        recipients.push(entry.session_id.as_str());
    }
    BusDeliverySources { ledgers }
}

impl BusDeliverySources<'_> {
    fn revision(&self) -> String {
        let identities: Vec<_> = self
            .ledgers
            .iter()
            .map(|(path, (fingerprint, recipients))| {
                (
                    *path,
                    fingerprint.as_ref().map(|fp| {
                        (
                            fp.len,
                            fp.modified_unix_nanos,
                            &fp.physical_identity,
                            &fp.bundle_fingerprint,
                        )
                    }),
                    recipients,
                )
            })
            .collect();
        sha256_hex(&serde_json::to_vec(&identities).expect("bus source snapshot serializes"))
    }

    /// A live bus gains messages during a long build. Receipts come from the
    /// first `len` bytes only, so growth leaves them valid, and the next build
    /// sees a new revision. A removed, replaced, shortened or rewritten ledger
    /// does not count as current.
    fn is_current(&self, allow: &crate::source_path::SourceAllowlist) -> bool {
        self.ledgers.iter().all(|(path, (expected, _))| {
            let live = allow
                .resolve_file(path)
                .ok()
                .and_then(|path| crate::catalog::live_source_bundle_fingerprint(&path));
            match (expected, &live) {
                (Some(expected), Some(live)) => expected == live || expected.grew_into(live),
                (expected, live) => expected.is_none() && live.is_none(),
            }
        })
    }

    fn read(&self, allow: &crate::source_path::SourceAllowlist) -> BusDeliveryLookup {
        use std::io::Read;
        const MAX_LINK_LEDGER_BYTES: u64 = 64 * 1024 * 1024;
        let mut lookup = BusDeliveryLookup::default();
        let mut read_bytes = 0u64;
        let mut ledgers: Vec<_> = self.ledgers.iter().collect();
        ledgers.sort_by_key(|(_, (fingerprint, _))| {
            std::cmp::Reverse(fingerprint.as_ref().map(|fp| fp.modified_unix_nanos))
        });
        for (path, (expected, recipients)) in ledgers {
            let Some(expected) = expected.as_ref() else {
                lookup.require_explicit_delivery_id();
                continue;
            };
            if read_bytes.saturating_add(expected.len) > MAX_LINK_LEDGER_BYTES {
                lookup.require_explicit_delivery_id();
                continue;
            }
            let Ok(path) = allow.resolve_file(path) else {
                lookup.require_explicit_delivery_id();
                continue;
            };
            if !crate::catalog::live_source_bundle_fingerprint(&path)
                .is_some_and(|live| *expected == live || expected.grew_into(&live))
            {
                lookup.require_explicit_delivery_id();
                continue;
            }
            let Ok(file) = allow.open_file(&path) else {
                lookup.require_explicit_delivery_id();
                continue;
            };
            read_bytes += expected.len;
            let Ok(replay) = replay_bus_reader(file.take(expected.len)) else {
                lookup.require_explicit_delivery_id();
                continue;
            };
            if !crate::catalog::live_source_bundle_fingerprint(&path)
                .is_some_and(|live| *expected == live || expected.grew_into(&live))
            {
                lookup.require_explicit_delivery_id();
                continue;
            }
            if replay.skipped_records() != 0 {
                lookup.require_explicit_delivery_id();
            }
            for recipient in recipients {
                lookup.add_session(&path, &replay, recipient);
            }
        }
        lookup
    }
}

pub(crate) fn load_bus_delivery_lookup(
    visibility: &crate::visibility::VisibilityPolicy,
) -> BusDeliveryLookup {
    let home = visibility.aicx_home();
    let user_home = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
    let allow = crate::source_path::SourceAllowlist::for_operator(&user_home, home);
    crate::catalog::read_entries_at(home).map_or_else(
        |_| BusDeliveryLookup::default(),
        |entries| bus_delivery_sources(&entries, &allow, visibility).read(&allow),
    )
}

/// One dictated Codescribe take, parsed by the existing transcript importer
/// with no project filter and no time cutoff: the catalog row already chose
/// the take, and windows are applied downstream per utterance.
fn parse_codescribe_transcript_source(
    entry: &CatalogEntry,
    path: &Path,
    session_kind: Option<String>,
) -> Result<(ParsedCatalogSource, ConversationCoverage)> {
    let date = entry
        .date
        .as_deref()
        .and_then(|date| chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
        .with_context(|| format!("codescribe take {} has no catalog date", path.display()))?;
    let config = crate::timeline::ExtractionConfig {
        project_filter: Vec::new(),
        cutoff: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        include_assistant: true,
        watermark: None,
    };
    let mut frames = crate::importers::parse_codescribe_transcript(path, date, &config)?;
    for frame in &mut frames {
        frame.session_kind = session_kind.clone();
    }
    Ok((
        ParsedCatalogSource {
            frames,
            distill: None,
            recorded_workdirs: Vec::new(),
            scope_windows_closed: true,
        },
        ConversationCoverage::CompleteVisible,
    ))
}

/// Collapse a vibecrafted `runtime_runs/*/transcript.log` into indexable text.
///
/// Keeps visible `text` tokens and nested `agent_message` bodies; drops pure
/// `thought` token streams. Non-JSON lines (plain markdown transcripts) pass
/// through unchanged.
#[cfg(test)]
fn vibecrafted_signal_body(body: &str) -> String {
    let mut visible = RuntimeTranscript::default();
    for line in body.lines() {
        visible.push(line);
    }
    clean_message(&visible.body)
}

#[derive(Default)]
struct RuntimeTranscript {
    body: String,
    saw_json_line: bool,
}

impl RuntimeTranscript {
    fn push(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            if !self.saw_json_line {
                self.body.push_str(line);
                self.body.push('\n');
            }
            return;
        };
        self.saw_json_line = true;
        let Some(ty) = value.get("type").and_then(serde_json::Value::as_str) else {
            return;
        };
        match ty {
            "thought" => (),
            "text" => {
                if let Some(data) = value.get("data").and_then(serde_json::Value::as_str) {
                    self.body.push_str(data);
                }
            }
            "item.completed" => {
                if let Some(item) = value.get("item") {
                    let item_ty = item.get("type").and_then(serde_json::Value::as_str);
                    if matches!(item_ty, Some("agent_message") | Some("message"))
                        && let Some(text) = item.get("text").and_then(serde_json::Value::as_str)
                    {
                        if !self.body.is_empty() && !self.body.ends_with('\n') {
                            self.body.push('\n');
                        }
                        self.body.push_str(text);
                        self.body.push('\n');
                    }
                }
            }
            "agent_message" | "message" => {
                if let Some(text) = value.get("text").and_then(serde_json::Value::as_str) {
                    if !self.body.is_empty() && !self.body.ends_with('\n') {
                        self.body.push('\n');
                    }
                    self.body.push_str(text);
                    self.body.push('\n');
                }
            }
            _ => {}
        }
    }
}

fn read_bounded_runtime_transcript(
    mut reader: impl std::io::BufRead,
    details: &mut CoverageDetails,
) -> Result<String> {
    let mut visible = RuntimeTranscript::default();
    loop {
        match crate::sanitize::read_line_capped(&mut reader, MAX_JSONL_RECORD_BYTES) {
            Ok(Some(record)) if record.exceeded => {
                *details
                    .partial_records
                    .entry("oversized_runtime_record".into())
                    .or_default() += 1;
            }
            Ok(Some(record)) => {
                let before = visible.body.len();
                visible.push(record.line.trim_end_matches(['\r', '\n']));
                if visible.body.len() > crate::utterances::SESSION_BYTE_BUDGET as usize {
                    visible.body.truncate(before);
                    *details
                        .truncated
                        .entry("retained_projection_limit".into())
                        .or_default() += 1;
                }
            }
            Ok(None) => break,
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {
                *details
                    .partial_records
                    .entry("malformed".into())
                    .or_default() += 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(clean_message_with_coverage(&visible.body, details))
}

fn looks_like_binary_payload(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    if lower.contains("data:image/") && lower.contains(";base64,") {
        return true;
    }
    message
        .split_whitespace()
        .any(|token| token.chars().count() > MAX_UNBROKEN_TOKEN_CHARS)
}

/// The one boundary every indexed message crosses. Secrets are redacted here,
/// on the whole message and before line shaping, with the same redactor
/// `aicx extract` uses: multi-line key blocks need the full text, and nothing
/// downstream (extract cache, Tantivy, embeddings, previews) may see raw
/// credentials.
#[cfg(test)]
fn clean_message(message: &str) -> String {
    clean_message_with_coverage(message, &mut CoverageDetails::default())
}

fn clean_message_with_coverage(message: &str, coverage: &mut CoverageDetails) -> String {
    clean_signal_text(message, coverage).0
}

fn clean_signal_frame(frame: &mut TimelineEntry, coverage: &mut CoverageDetails) {
    let (message, classification_safe) = clean_signal_text(&frame.message, coverage);
    if let Some(provenance) = &mut frame.utterance_provenance {
        provenance.classification_safe &= classification_safe;
    }
    frame.message = message;
}

fn clean_signal_text(message: &str, coverage: &mut CoverageDetails) -> (String, bool) {
    let stripped = strip_known_harness_blocks(message);
    let mut classification_safe = stripped == message;
    let message = crate::redact::redact_secrets(&stripped);
    classification_safe &= message.lines().count() == stripped.lines().count();
    let mut cleaned = String::new();
    let mut chars = 0;
    for line in message.lines() {
        let line_chars = line.chars().count();
        if line_chars > MAX_UNBROKEN_TOKEN_CHARS
            || (line.to_ascii_lowercase().contains("base64")
                && line_chars > MAX_UNBROKEN_TOKEN_CHARS / 2)
        {
            *coverage.truncated.entry("line_limit".into()).or_default() += 1;
            classification_safe = false;
            continue;
        }
        if chars + line_chars + 1 > MAX_MESSAGE_CHARS {
            *coverage
                .truncated
                .entry("message_limit".into())
                .or_default() += 1;
            cleaned.push_str("\n[message truncated by source index]\n");
            classification_safe = false;
            break;
        }
        chars += line_chars + 1;
        cleaned.push_str(line);
        cleaned.push('\n');
    }
    // The existing rendering trim can strip indentation from a leading
    // code block. The locator survives, while interpretation stays unknown.
    // A stray leading space marks nothing.
    classification_safe &= !cleaned.trim_start_matches(['\n', '\r']).starts_with("    ")
        && !cleaned.trim_start_matches(['\n', '\r']).starts_with('\t');
    (cleaned.trim().to_string(), classification_safe)
}

fn strip_known_harness_blocks(message: &str) -> String {
    let mut cleaned = message.to_string();
    for tag in ["user_info", "git_status"] {
        let opening = format!("<{tag}>");
        let closing = format!("</{tag}>");
        while let Some(start) = cleaned.find(&opening) {
            let content_start = start + opening.len();
            let Some(relative_end) = cleaned[content_start..].find(&closing) else {
                break;
            };
            let end = content_start + relative_end + closing.len();
            cleaned.replace_range(start..end, "");
        }
    }
    cleaned
}

fn extract_coverage(coverage: ConversationCoverage, omitted: usize) -> ConversationCoverage {
    if omitted == 0 {
        return coverage;
    }
    let mut details = coverage.details();
    details.truncated.insert("extract_limit".into(), omitted);
    let base = coverage.base().clone().with_omitted_frames(omitted);
    ConversationCoverage::WithDetails {
        base: Box::new(base),
        details,
    }
}

struct RenderedExtract {
    body: String,
    omitted_frames: usize,
    utterance_projection: SourceUtteranceProjection,
}

/// Source-backed rows tied to the exact redacted extract bytes. Offsets are
/// UTF-8 byte ranges in that extract. The source receipt uses physical units
/// instead, so redaction or trimming never shifts its locator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceUtteranceProjection {
    pub version: String,
    pub extract_sha256: String,
    pub views: Vec<IndexedUtteranceView>,
    /// Rendered frames missing usable source evidence.
    pub unlocated_frames: usize,
    /// Classification spans beyond the per-extract metadata budget.
    pub omitted_spans: usize,
    /// Catalog-scoped ledger snapshot used to corroborate native copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_revision: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexedUtteranceView {
    pub provenance: UtteranceProvenance,
    /// Project carried by the matching catalog workdir. A recipient-route
    /// basis is a routing hint and cannot establish the utterance's scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_project: Option<String>,
    pub extract_body: std::ops::Range<usize>,
    pub classifications: Vec<ClassifiedSpan>,
}

impl SourceUtteranceProjection {
    /// Decode from an exact lexical document. Absent metadata and stale or
    /// invalid projections provide no verified provenance.
    pub fn from_extract(metadata: &serde_json::Value, extract: &str) -> Option<Self> {
        let projection: Self =
            serde_json::from_value(metadata.get(UTTERANCE_PROJECTION_METADATA)?.clone()).ok()?;
        (matches!(
            projection.version.as_str(),
            UTTERANCE_PROJECTION_VERSION | PRIOR_UTTERANCE_PROJECTION_VERSION
        ) && projection.extract_sha256 == sha256_hex(extract.as_bytes())
            && projection.views.iter().all(|view| {
                extract.get(view.extract_body.clone()).is_some()
                    && view.classifications.iter().all(|span| {
                        span.range.start >= view.extract_body.start
                            && span.range.end <= view.extract_body.end
                            && extract.get(span.range.clone()).is_some()
                    })
            }))
        .then_some(projection)
    }
}

#[cfg(test)]
use crate::redact::redact_json_value as redact_json_strings;

fn render_extract(entry: &CatalogEntry, frames: &[TimelineEntry]) -> RenderedExtract {
    let mut out = format!(
        "# AICX session extract\n\n- session: `{}`\n- agent: `{}`\n- project: `{}`\n- source: `{}`\n\n",
        entry.session_id,
        entry.agent,
        entry.project.as_deref().unwrap_or("_unknown"),
        entry.source_path
    );
    let mut rendered_frames = 0usize;
    let mut chars = out.chars().count();
    let mut views = Vec::new();
    let mut unlocated_frames = 0;
    let mut omitted_spans = 0;
    let mut spans_left = 8192usize;
    for frame in frames {
        let role = if frame.role == "user" {
            "user"
        } else {
            "assistant"
        };
        let header = format!(
            "## {} · {}\n\n",
            frame.timestamp.to_rfc3339_opts(SecondsFormat::Millis, true),
            role
        );
        let mut message = String::new();
        for line in frame.message.trim().split_inclusive('\n') {
            if line
                .trim_end_matches(['\r', '\n'])
                .strip_prefix("## ")
                .and_then(|heading| heading.split_once(" · "))
                .is_some_and(|(stamp, role)| {
                    matches!(role.trim(), "user" | "assistant")
                        && chrono::DateTime::parse_from_rfc3339(stamp.trim()).is_ok()
                })
            {
                // A message can quote a frame heading without opening a new turn.
                message.push_str("> ");
            }
            message.push_str(line);
        }
        let frame_chars = header.chars().count() + message.chars().count();
        if chars + frame_chars > MAX_EXTRACT_CHARS {
            out.push_str("\n[session extract truncated by source index]\n");
            break;
        }
        out.push_str(&header);
        let start = out.len();
        out.push_str(&message);
        if let Some(provenance) = &frame.utterance_provenance {
            let mut classifications = if provenance.classification_safe {
                classify_spans(&message, provenance.author.into())
            } else {
                vec![ClassifiedSpan {
                    range: 0..message.len(),
                    class: UtteranceClass::Unknown,
                    basis: ClassificationBasis::ProjectionLoss,
                }]
            };
            omitted_spans += classifications.len().saturating_sub(spans_left);
            classifications.truncate(spans_left);
            if !classifications.is_empty() {
                spans_left -= classifications.len();
                for span in &mut classifications {
                    span.range.start += start;
                    span.range.end += start;
                }
                views.push(IndexedUtteranceView {
                    provenance: (**provenance).clone(),
                    scope_project: match provenance.scope_basis {
                        crate::timeline::UtteranceScopeBasis::ProviderWorkdir
                        | crate::timeline::UtteranceScopeBasis::RecipientRoute
                            if frame.cwd.is_some() && frame.cwd == entry.cwd =>
                        {
                            entry.project.clone()
                        }
                        _ => None,
                    },
                    extract_body: start..out.len(),
                    classifications,
                });
            }
        } else {
            unlocated_frames += 1;
        }
        out.push_str("\n\n");
        chars += frame_chars + 2;
        rendered_frames += 1;
    }
    RenderedExtract {
        utterance_projection: SourceUtteranceProjection {
            version: UTTERANCE_PROJECTION_VERSION.to_owned(),
            extract_sha256: sha256_hex(out.as_bytes()),
            views,
            unlocated_frames,
            omitted_spans,
            delivery_revision: None,
        },
        body: out,
        omitted_frames: frames.len().saturating_sub(rendered_frames),
    }
}

fn extract_preview_lines(frames: &[TimelineEntry]) -> Vec<String> {
    frames
        .iter()
        .flat_map(|frame| frame.message.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(6)
        .map(|line| line.chars().take(240).collect())
        .collect()
}

fn project_selected(project: Option<&str>, filters: &[String]) -> bool {
    filters.is_empty()
        || project.is_some_and(|project| {
            filters
                .iter()
                .any(|filter| project.eq_ignore_ascii_case(filter))
        })
}

fn session_state_key(agent: &str, session_id: &str) -> String {
    format!("{agent}:{session_id}")
}

fn parse_state_path(aicx_home: &Path) -> PathBuf {
    aicx_home.join(PARSE_STATE_RELPATH)
}

fn load_parse_state(aicx_home: &Path, repo_path_ignore_fingerprint: &str) -> SourceParseState {
    let path = parse_state_path(aicx_home);
    if !path.is_file() {
        return SourceParseState::default();
    }
    let Ok(raw) = crate::source_path::SourceAllowlist::from_roots([aicx_home.join("indexed")])
        .read_to_string(&path)
    else {
        return SourceParseState::default();
    };
    let Ok(state) = serde_json::from_str::<SourceParseState>(&raw) else {
        return SourceParseState::default();
    };
    if state.schema != PARSE_STATE_SCHEMA
        || !redacted_parse_version(&state.signal_filter_version)
        || state.repo_path_ignore_fingerprint != repo_path_ignore_fingerprint
    {
        return SourceParseState::default();
    }
    state
}

fn redacted_parse_version(version: &str) -> bool {
    matches!(
        version,
        SIGNAL_FILTER_VERSION | LEGACY_NATIVE_FILTER_VERSION | LEGACY_REDACTED_FILTER_VERSION
    )
}

fn write_parse_state(aicx_home: &Path, state: &SourceParseState) -> Result<()> {
    let path = parse_state_path(aicx_home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parse-state dir {}", parent.display()))?;
    }
    let body = serde_json::to_vec_pretty(state).context("serialize source parse state")?;
    let write_path = crate::sanitize::validate_write_path(&path)
        .with_context(|| format!("validate parse-state path {}", path.display()))?;
    let tmp = path.with_extension("json.tmp");
    let tmp_write = crate::sanitize::validate_write_path(&tmp)
        .with_context(|| format!("validate parse-state tmp {}", tmp.display()))?;
    fs::write(&tmp_write, body)
        .with_context(|| format!("write parse-state tmp {}", tmp_write.display()))?;
    fs::rename(&tmp_write, &write_path).with_context(|| {
        format!(
            "publish parse-state {} -> {}",
            tmp_write.display(),
            write_path.display()
        )
    })?;
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

/// The cached chunk a prior parse published for this session, when its
/// ledger row still proves it ([`reusable_record`]). A withheld session
/// published none.
fn try_reuse_cached_extract(
    aicx_home: &Path,
    entry: &CatalogEntry,
    prior: &SourceParseState,
    session_key: &str,
    source_allow: &crate::source_path::SourceAllowlist,
    repo_path_ignore_fingerprint: &str,
    layout: &mut ScopeLayoutProbe,
) -> Option<aicx_retrieve::ChunkRef> {
    reusable_record(
        entry,
        prior,
        session_key,
        source_allow,
        repo_path_ignore_fingerprint,
        layout,
    )
    .filter(|record| !record.withheld)
    .and_then(|record| cached_chunk(aicx_home, entry, record))
}

/// The ledger row of a prior parse, when everything its verdicts read is
/// unchanged: filter and privacy rules, catalog row, repository layout and
/// the live source bytes.
fn reusable_record<'a>(
    entry: &CatalogEntry,
    prior: &'a SourceParseState,
    session_key: &str,
    source_allow: &crate::source_path::SourceAllowlist,
    repo_path_ignore_fingerprint: &str,
    layout: &mut ScopeLayoutProbe,
) -> Option<&'a SessionParseRecord> {
    let record = durable_record(
        entry,
        prior,
        session_key,
        repo_path_ignore_fingerprint,
        layout,
    )?;
    live_source_matches_record(entry, record, source_allow).then_some(record)
}

/// A prior ledger row whose policy, catalog identity, and scope layout still
/// hold. The live source fingerprint is intentionally not required: a session
/// that moved during this run can still publish this row.
fn durable_record<'a>(
    entry: &CatalogEntry,
    prior: &'a SourceParseState,
    session_key: &str,
    repo_path_ignore_fingerprint: &str,
    layout: &mut ScopeLayoutProbe,
) -> Option<&'a SessionParseRecord> {
    if !redacted_parse_version(&prior.signal_filter_version)
        || prior.repo_path_ignore_fingerprint != repo_path_ignore_fingerprint
    {
        return None;
    }
    let record = prior.sessions.get(session_key)?;
    if record.source_path != entry.source_path {
        return None;
    }
    // The stored scope verdicts were computed against the catalog cwd of the
    // parse that produced them, and this path re-stamps them verbatim. An
    // unchanged source under a MOVED catalog cwd is a different scope
    // question, so reusing those flags would serve a now-foreign session
    // unflagged and bypass per-frame filtering entirely.
    if record.cwd != entry.cwd {
        return None;
    }
    // Provenance is resolved at parse with the catalog column first
    // (`resolve_session_kind`), so the record holds what the column said then.
    // A column that says otherwise now was refreshed since, over the same
    // bytes: re-stamping the stored kind would serve a session the catalog now
    // knows is a guardian as ordinary, and its wrapper prompts would reach
    // intents. An empty column leaves the kind the source gave at parse, and
    // unchanged bytes still give it.
    if entry.session_kind.is_some() && entry.session_kind != record.session_kind {
        return None;
    }
    // The verdicts also depend on the repository layout on this host, which
    // can change without the source or the catalog row changing at all.
    if record.scope_environment != layout.fingerprint(entry.cwd.as_deref(), &record.scope_paths) {
        return None;
    }
    // Zeroed legacy records (pre-fingerprint schema) never reuse.
    if record.source_len == 0 || record.source_mtime_ns == 0 {
        return None;
    }
    if entry.agent == "copilot" && record.source_bundle_fingerprint.is_none() {
        return None;
    }
    if !record_dates_its_chunk(record) {
        return None;
    }
    Some(record)
}

/// LIVE source fingerprint is the reuse gate. Catalog-embedded size/mtime
/// lag until rebuild; requiring them to match the ledger forced full
/// reparse after a source-change index that already stamped live stats.
fn live_source_matches_record(
    entry: &CatalogEntry,
    record: &SessionParseRecord,
    source_allow: &crate::source_path::SourceAllowlist,
) -> bool {
    if let Ok(live_path) = source_allow.resolve_file(entry.source_path.as_str()) {
        let Some(live) = crate::catalog::live_source_bundle_fingerprint(&live_path) else {
            return false;
        };
        live.len == record.source_len
            && live.modified_unix_nanos as u64 == record.source_mtime_ns
            && (record.source_physical_identity.is_empty()
                || live.physical_identity == record.source_physical_identity)
            && live.bundle_fingerprint == record.source_bundle_fingerprint
    } else {
        // The catalog can predate an append that was already indexed.
        // For a confirmed deletion, durable_record checked the path, policy
        // and scope. cached_chunk still verifies the actual extract checksum.
        // The absent observation in the digest forces a reread on reappearance.
        entry.project == record.project
            && (source_allow.root_unavailable(&entry.source_path)
                || source_allow.missing_under_root(Path::new(&entry.source_path)))
            && (!record.source_physical_identity.is_empty()
                || (entry.source_len == Some(record.source_len)
                    && entry.source_mtime_ns == Some(record.source_mtime_ns)
                    && entry.source_bundle_fingerprint == record.source_bundle_fingerprint))
    }
}

/// Can this ledger row date its chunk as a fresh parse would ([`chunk_date`])?
/// A flagged row written before `recency` existed cannot: re-stamped with the
/// session's catalog date, its flag would again fall outside the windows the
/// hidden frames were in. It is parsed once more instead.
fn record_dates_its_chunk(record: &SessionParseRecord) -> bool {
    record.withheld
        || !(record.scope_conflict || record.scope_unattributed)
        || record.recency.is_some()
}

/// The chunk a ledger row published, read back from its checked extract.
fn cached_chunk(
    aicx_home: &Path,
    entry: &CatalogEntry,
    record: &SessionParseRecord,
) -> Option<aicx_retrieve::ChunkRef> {
    let extract_path = aicx_home.join(&record.extract_relpath);
    let body = crate::source_path::read_under_aicx_home(aicx_home, &extract_path).ok()?;
    if sha256_hex(body.as_bytes()) != record.extract_sha256 {
        return None;
    }
    if body.trim().is_empty() {
        return None;
    }
    let project = entry
        .project
        .clone()
        .or_else(|| record.project.clone())
        .unwrap_or_else(|| "_unknown".to_string());
    let date = chunk_date(
        record.scope_conflict || record.scope_unattributed,
        record.recency.as_deref(),
        entry.date.as_deref(),
        record.date.as_deref(),
    );
    let preview_lines: Vec<String> = body
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .take(6)
        .map(|line| line.chars().take(240).collect())
        .collect();
    let mut metadata = serde_json::json!({
        "source_path": extract_path.to_string_lossy(),
        "project": project,
        "agent": entry.agent,
        "date": date,
        "kind": "conversations",
        "session_id": entry.session_id,
        "frame_kind": "conversation",
        "cwd": entry.cwd.clone().or_else(|| record.cwd.clone()),
        "source_catalog_path": entry.source_path,
        "preview_lines": preview_lines,
        "incremental_reuse": true,
        "scope_conflict": record.scope_conflict,
        "scope_unattributed": record.scope_unattributed,
        "session_kind": record.session_kind.clone().or_else(|| entry.session_kind.clone()),
        "conversation_coverage": record.coverage.as_ref().map(ConversationCoverage::base),
        "source_coverage": record.coverage.as_ref().unwrap_or(&ConversationCoverage::LegacyUnknown).published_details(),
    });
    metadata[UTTERANCE_PROJECTION_METADATA] =
        serde_json::to_value(&record.utterance_projection).ok()?;
    Some(aicx_retrieve::ChunkRef {
        id: format!("{}:{}", entry.agent, entry.session_id),
        source_path: extract_path.display().to_string(),
        text: body,
        metadata,
    })
}

struct CarriedFrames {
    raw: usize,
    signal: usize,
    filtered: usize,
}

impl CarriedFrames {
    fn account(self, raw: &mut usize, signal: &mut usize, filtered: &mut usize) {
        *raw += self.raw;
        *signal += self.signal;
        *filtered += self.filtered;
    }
}

fn mark_carried_forward(chunk: &mut aicx_retrieve::ChunkRef) {
    if let Some(metadata) = chunk.metadata.as_object_mut() {
        metadata.insert("carried_forward".to_string(), serde_json::Value::Bool(true));
        metadata.insert(
            UTTERANCE_PROJECTION_METADATA.to_owned(),
            serde_json::Value::Null,
        );
    }
}

fn normalize_legacy_coverage(
    record: &mut SessionParseRecord,
    chunk: Option<&mut aicx_retrieve::ChunkRef>,
) {
    if record.source_physical_identity.is_empty() {
        // Pre-physical-identity extracts remain useful, but normal
        // maintenance may never upgrade yesterday's body with today's
        // proof. Keep the receipt explicitly unknown until full-rescan.
        record.coverage = None;
        if let Some(metadata) = chunk.and_then(|chunk| chunk.metadata.as_object_mut()) {
            metadata.insert("conversation_coverage".to_string(), serde_json::Value::Null);
            metadata.remove("source_coverage");
        }
    }
}

fn carry_forward_prior(
    aicx_home: &Path,
    entry: &CatalogEntry,
    ledger: &SourceParseState,
    session_key: &str,
    repo_path_ignore_fingerprint: &str,
    layout: &mut ScopeLayoutProbe,
) -> Option<(SessionParseRecord, aicx_retrieve::ChunkRef)> {
    let record = durable_record(
        entry,
        ledger,
        session_key,
        repo_path_ignore_fingerprint,
        layout,
    )?;
    if record.withheld {
        return None;
    }
    let mut record = record.clone();
    record.utterance_projection = None;
    let mut chunk = cached_chunk(aicx_home, entry, &record)?;
    normalize_legacy_coverage(&mut record, Some(&mut chunk));
    mark_carried_forward(&mut chunk);
    Some((record, chunk))
}

/// Publish the previous extract for sessions whose live bytes moved during
/// this run. Keys already carried are left alone, so a later admission retry
/// does not insert them twice. `allow_insert_missing` is false once semantic
/// vectors have been built: a chunk that was never embedded, or whose text
/// no longer matches the embedded text, stays omitted.
#[allow(clippy::too_many_arguments)]
fn restore_deferred_priors(
    aicx_home: &Path,
    selected: &[CatalogEntry],
    deferred: &BTreeSet<String>,
    carried: &mut BTreeSet<String>,
    ledger: &SourceParseState,
    repo_path_ignore_fingerprint: &str,
    layout: &mut ScopeLayoutProbe,
    chunks: &mut Vec<aicx_retrieve::ChunkRef>,
    next_state: &mut SourceParseState,
    allow_insert_missing: bool,
) -> CarriedFrames {
    let mut frames = CarriedFrames {
        raw: 0,
        signal: 0,
        filtered: 0,
    };
    let keys: Vec<String> = deferred.iter().cloned().collect();
    for key in keys {
        if carried.contains(&key) {
            continue;
        }
        let Some(entry) = selected
            .iter()
            .find(|entry| session_state_key(&entry.agent, &entry.session_id) == key)
        else {
            drop_deferred_key(chunks, next_state, &key);
            continue;
        };
        let Some((record, chunk)) = carry_forward_prior(
            aicx_home,
            entry,
            ledger,
            &key,
            repo_path_ignore_fingerprint,
            layout,
        ) else {
            drop_deferred_key(chunks, next_state, &key);
            continue;
        };
        if let Some(idx) = chunks.iter().position(|existing| existing.id == key) {
            if !allow_insert_missing && chunks[idx].text != chunk.text {
                chunks.remove(idx);
                next_state.sessions.remove(&key);
            } else {
                chunks[idx] = chunk;
                next_state.sessions.insert(key.clone(), record);
                carried.insert(key);
            }
        } else if allow_insert_missing {
            frames.raw += record.raw_frames;
            frames.signal += record.signal_frames;
            frames.filtered += record.filtered_frames;
            next_state.sessions.insert(key.clone(), record);
            chunks.push(chunk);
            carried.insert(key);
        } else {
            next_state.sessions.remove(&key);
        }
    }
    chunks.retain(|chunk| !deferred.contains(&chunk.id) || carried.contains(&chunk.id));
    next_state
        .sessions
        .retain(|key, _| !deferred.contains(key) || carried.contains(key));
    frames
}

fn drop_deferred_key(
    chunks: &mut Vec<aicx_retrieve::ChunkRef>,
    next_state: &mut SourceParseState,
    key: &str,
) {
    chunks.retain(|chunk| chunk.id != key);
    next_state.sessions.remove(key);
}

fn source_fingerprint(
    aicx_home: &Path,
    catalog_path: &Path,
    entries: &[CatalogEntry],
    source_allow: &crate::source_path::SourceAllowlist,
    repo_path_ignore_fingerprint: &str,
) -> Result<String> {
    let catalog = crate::source_path::read_bytes_under_aicx_home(aicx_home, catalog_path)
        .with_context(|| format!("read catalog {}", catalog_path.display()))?;
    let observations: Vec<_> = entries
        .iter()
        .map(|entry| source_observation(entry, source_allow))
        .collect();
    Ok(fingerprint_snapshot(
        &catalog,
        entries,
        &observations,
        repo_path_ignore_fingerprint,
    ))
}

fn source_observation(
    entry: &CatalogEntry,
    allow: &crate::source_path::SourceAllowlist,
) -> (bool, crate::session_catalog::SourceFingerprint) {
    (
        allow.resolve_file(entry.source_path.as_str()).is_ok(),
        live_or_catalog_fingerprint(entry, allow),
    )
}

fn fingerprint_snapshot(
    catalog: &[u8],
    entries: &[CatalogEntry],
    observations: &[(bool, crate::session_catalog::SourceFingerprint)],
    repo_path_ignore_fingerprint: &str,
) -> String {
    let mut hasher = Sha256::new();
    // Filter generation first so a catalog-identical CURRENT cannot hide a
    // pre-filter corpus after signal-body rules change.
    hasher.update(SIGNAL_FILTER_VERSION.as_bytes());
    hasher.update(UTTERANCE_PROJECTION_VERSION.as_bytes());
    hasher.update(crate::utterance_register::VERSION.as_bytes());
    hasher.update(semantic::PASSAGE_INPUT_VERSION.as_bytes());
    hasher.update([0]);
    // Privacy rules are part of corpus identity. A rule edit must invalidate
    // CURRENT even when the catalog and every source file are unchanged.
    hasher.update(repo_path_ignore_fingerprint.as_bytes());
    hasher.update([0]);
    // Catalog membership (session ids + project attribution) is part of the
    // digest so new rows always admit a rebuild even when live stats match.
    hasher.update(catalog);
    // Per-source live size+mtime is the change detector. Catalog-embedded
    // fingerprints lag until rebuild; hashing LIVE stats means an append to
    // an existing JSONL moves the generation digest without inventing a new
    // session id even when the session count stays constant.
    for (entry, (resolved, fingerprint)) in entries.iter().zip(observations) {
        hasher.update(entry.agent.as_bytes());
        hasher.update([0]);
        hasher.update(entry.session_id.as_bytes());
        hasher.update([0]);
        hasher.update(entry.source_path.as_bytes());
        hasher.update([0]);
        // A disappeared source must differ even when catalog fallback stats
        // happen to equal its last live fingerprint.
        hasher.update([u8::from(*resolved)]);
        hasher.update(fingerprint.len.to_le_bytes());
        hasher.update((fingerprint.modified_unix_nanos as u64).to_le_bytes());
        for value in &fingerprint.physical_identity {
            hasher.update(value.to_le_bytes());
        }
        if let Some(bundle) = &fingerprint.bundle_fingerprint {
            hasher.update(b"source_bundle\0");
            hasher.update(bundle.as_bytes());
            hasher.update([0]);
        }
    }
    hex::encode(hasher.finalize())
}

/// Snapshot freshness is distinct from successful index execution and valid
/// vector bytes. Unknown is explicit for legacy manifests and unreadable state.
pub(crate) fn generation_freshness(manifest: &aicx_retrieve::Manifest) -> &'static str {
    generation_freshness_observation(manifest).0
}

pub(crate) fn generation_freshness_observation(
    manifest: &aicx_retrieve::Manifest,
) -> (&'static str, &'static str) {
    if manifest.source_policy_fingerprint.is_none() {
        return ("unknown", "missing_policy_fingerprint");
    }
    let observed: Result<String> = (|| {
        let home = crate::aicx_home::resolve()?;
        let user_home = crate::os_user_home().unwrap_or_else(|| home.clone());
        let entries = crate::catalog::read_entries_at(&home)?;
        let allow = crate::source_path::SourceAllowlist::for_operator(&user_home, &home);
        let visibility = crate::visibility::VisibilityPolicy::load_at(&home, &user_home)?;
        source_fingerprint(
            &home,
            &crate::catalog::sessions_path_for(&home),
            &entries,
            &allow,
            &visibility.repo_matcher().fingerprint(),
        )
    })();
    match observed {
        Ok(hash) if aicx_retrieve::source_hash_blake3(&hash) == manifest.source_hash_blake3 => {
            ("current", "source_fingerprint_matches")
        }
        Ok(_) => ("stale", "source_fingerprint_changed"),
        Err(_) => ("unknown", "source_observation_unavailable"),
    }
}

pub(crate) fn current_policy_fingerprint(home: &Path) -> Result<String> {
    let visibility = crate::visibility::VisibilityPolicy::load_for_home(home)?;
    Ok(visibility.repo_matcher().fingerprint())
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(crate) fn semantic_input_contract(engine: &crate::embedder::EmbeddingEngine) -> Result<String> {
    semantic::input_contract(engine)
}

/// Prefer live size+mtime; fall back to catalog-admitted values when the file
/// is temporarily unreadable (quarantine races, transient IO).
fn live_or_catalog_fingerprint(
    entry: &CatalogEntry,
    source_allow: &crate::source_path::SourceAllowlist,
) -> crate::session_catalog::SourceFingerprint {
    if let Ok(path) = source_allow.resolve_file(entry.source_path.as_str())
        && let Some(live) = crate::catalog::live_source_bundle_fingerprint(&path)
    {
        return live;
    }
    crate::session_catalog::SourceFingerprint {
        len: entry.source_len.unwrap_or(0),
        modified_unix_nanos: entry.source_mtime_ns.unwrap_or(0) as u128,
        physical_identity: Vec::new(),
        bundle_fingerprint: entry.source_bundle_fingerprint.clone(),
    }
}

#[cfg(test)]
fn resolve_entry_fingerprint(
    entry: &CatalogEntry,
    source_path: &Path,
) -> crate::session_catalog::SourceFingerprint {
    if let (Some(len), Some(mtime)) = (entry.source_len, entry.source_mtime_ns) {
        return crate::session_catalog::SourceFingerprint {
            len,
            modified_unix_nanos: mtime as u128,
            physical_identity: Vec::new(),
            bundle_fingerprint: entry.source_bundle_fingerprint.clone(),
        };
    }
    crate::catalog::live_source_bundle_fingerprint(source_path).unwrap_or(
        crate::session_catalog::SourceFingerprint {
            len: 0,
            modified_unix_nanos: 0,
            physical_identity: Vec::new(),
            bundle_fingerprint: None,
        },
    )
}

fn extract_path_for(aicx_home: &Path, agent: &str, session_id: &str) -> PathBuf {
    let mut safe: String = session_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    safe = safe.trim_matches(['.', '_']).to_string();
    if safe.is_empty() || safe.len() > 180 {
        let digest = Sha256::digest(session_id.as_bytes());
        safe = format!("session-{}", &hex::encode(digest)[..16]);
    }
    aicx_home
        .join("extracts")
        .join(agent)
        .join(format!("{safe}_conversation.md"))
}

fn write_if_changed(aicx_home: &Path, path: &Path, bytes: &[u8]) -> Result<bool> {
    // Extracts live under aicx_home/extracts — prove containment before any IO.
    let allow = crate::source_path::SourceAllowlist::from_roots([aicx_home.to_path_buf()]);
    if path.exists() {
        let existing = allow.read_bytes(path).ok();
        if existing.as_deref() == Some(bytes) {
            return Ok(false);
        }
    }
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("extract path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create extract dir {}", parent.display()))?;
    let tmp = path.with_extension("md.tmp");
    // Write path is derived solely from aicx_home + agent + sanitized session id
    // (see extract_path_for); validate the final destination under aicx_home.
    let write_path = crate::sanitize::validate_write_path(path)
        .with_context(|| format!("validate extract write path {}", path.display()))?;
    let tmp_write = crate::sanitize::validate_write_path(&tmp)
        .with_context(|| format!("validate extract tmp path {}", tmp.display()))?;
    fs::write(&tmp_write, bytes)
        .with_context(|| format!("write extract tmp {}", tmp_write.display()))?;
    fs::rename(&tmp_write, &write_path).with_context(|| {
        format!(
            "publish extract {} -> {}",
            tmp_write.display(),
            write_path.display()
        )
    })?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vibecrafted_wall_clock_fallback_is_labeled_and_uncacheable() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-09-03T12:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        let (fallback, source, coverage) = vibecrafted_timestamp(None, now);
        assert_eq!(fallback, now);
        assert_eq!(source, "wall_clock_fallback");
        assert_eq!(coverage, ConversationCoverage::Uncacheable);

        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(123);
        let (timestamp, source, coverage) = vibecrafted_timestamp(Some(modified), now);
        assert_eq!(timestamp.timestamp(), 123);
        assert_eq!(source, "source_mtime");
        assert_eq!(coverage, ConversationCoverage::CompleteVisible);
    }

    #[test]
    fn gemini_antigravity_unknown_session_start_remains_cacheable() {
        use aicx_parser::engine::{
            ParserEngine, SourceArtifact, SourceFraming, SourceHandle, ValidatedParse,
        };
        let parse = || {
            let artifact = SourceArtifact::memory(
                "gemini_antigravity_conversation.json",
                include_bytes!("../tests/fixtures/frame_kind/gemini_antigravity_conversation.json")
                    .to_vec(),
                SourceFraming::WholeDocument,
            )
            .unwrap();
            let handle = SourceHandle::new(
                aicx_parser::engine::AgentKind::Gemini,
                "antigravity-cache",
                Some("antigravity-cache".to_owned()),
                vec![artifact],
            )
            .unwrap();
            match ParserEngine::default().parse_registered(&handle).unwrap() {
                ValidatedParse::Session(session) => session.into_model(),
                ValidatedParse::Fatal(_) => panic!("Antigravity fixture must parse"),
            }
        };
        let first = parse();
        assert!(matches!(
            first.provenance.started_at,
            aicx_parser::engine::Known::Unknown(_)
        ));
        assert_eq!(
            model_conversation_coverage(&first),
            ConversationCoverage::CompleteVisible
        );
        let second = parse();
        assert_eq!(
            serde_json::to_value(crate::output::timeline_entries_from_model(&first)).unwrap(),
            serde_json::to_value(crate::output::timeline_entries_from_model(&second)).unwrap()
        );
    }

    #[test]
    fn grok_wall_clock_timestamp_fallback_is_not_cacheable_until_repaired() {
        use aicx_parser::engine::{
            ParserEngine, SourceArtifact, SourceFraming, SourceHandle, ValidatedParse,
        };
        let parse = || {
            let chat = SourceArtifact::memory(
                "chat_history.jsonl",
                b"{\"type\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"DECISION: keep Grok evidence\"}]}\n".to_vec(),
                SourceFraming::JsonLines,
            )
            .unwrap();
            let handle = SourceHandle::new(
                aicx_parser::engine::AgentKind::Grok,
                "grok-cache",
                Some("grok-cache".to_owned()),
                vec![chat],
            )
            .unwrap();
            match ParserEngine::default().parse_registered(&handle).unwrap() {
                ValidatedParse::Session(session) => session.into_model(),
                ValidatedParse::Fatal(_) => panic!("Grok fixture must emit a current result"),
            }
        };

        // Adapter provenance uses Unknown when invalid non-empty created_at
        // selected a wall-clock base (covered at the adapter boundary). This
        // canonical state must remain visible but never trusted as cache input.
        let mut inferred = parse();
        inferred.provenance.started_at = aicx_parser::engine::Known::unknown();
        assert!(!crate::output::timeline_entries_from_model(&inferred).is_empty());
        assert_eq!(
            model_conversation_coverage(&inferred),
            ConversationCoverage::Uncacheable
        );

        let repaired = parse();
        assert_eq!(
            model_conversation_coverage(&repaired),
            ConversationCoverage::CompleteVisible
        );
        let repaired_again = parse();
        assert_eq!(
            serde_json::to_value(crate::output::timeline_entries_from_model(&repaired)).unwrap(),
            serde_json::to_value(crate::output::timeline_entries_from_model(&repaired_again))
                .unwrap(),
            "repaired timestamp must yield a stable warm-cache input"
        );
    }

    #[test]
    fn persistent_project_slice_cannot_replace_the_global_generation() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-project-safety-{}",
            std::process::id()
        ));
        let error = build(
            &root,
            &["vetcoders/vibecrafted".to_string()],
            false,
            false,
            false,
        )
        .expect_err("project-scoped publish must fail before touching the index");

        assert!(
            error
                .to_string()
                .contains("project-scoped index publishing is retired")
        );
    }

    #[test]
    fn vibecrafted_signal_body_drops_thought_tokens_and_keeps_visible_text() {
        let raw = r#"{"type":"thought","data":"The"}
{"type":"thought","data":" user"}
{"type":"text","data":"I'll"}
{"type":"text","data":" start"}
{"type":"text","data":" with"}
{"type":"text","data":" catalog"}
{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"D7-S-5c specifies routing przesyłek."}}
"#;
        let cleaned = vibecrafted_signal_body(raw);
        assert!(
            cleaned.contains("I'll start with catalog"),
            "visible text tokens must reassemble; got {cleaned:?}"
        );
        assert!(
            cleaned.contains("D7-S-5c specifies routing przesyłek."),
            "agent_message bodies must survive; got {cleaned:?}"
        );
        assert!(
            !cleaned.contains("thought") && !cleaned.contains("\"data\":\"The\""),
            "thought token streams must not enter the index; got {cleaned:?}"
        );
    }

    #[test]
    fn vibecrafted_signal_body_keeps_plain_markdown_transcripts() {
        let raw = "# implement report\n\nD7-S-5c documents routing przesyłek półki.\n";
        let cleaned = vibecrafted_signal_body(raw);
        assert!(cleaned.contains("D7-S-5c documents routing przesyłek półki."));
    }

    #[test]
    fn clean_message_strips_workspace_bootstrap_blocks() {
        let raw = "<user_info>\nOS Version: macos\n</user_info>\n\
                   <git_status>\nM src/main.rs\n</git_status>\n\
                   Build the live continuity path.";
        let cleaned = clean_message(raw);
        assert_eq!(cleaned, "Build the live continuity path.");
    }

    #[test]
    fn clean_message_redacts_secrets_before_anything_is_indexed() {
        let key = format!("sk-ant-api03-{}", "A".repeat(24));
        let raw = format!("deploy with {key}\nexport STRIPE_WEBHOOK_SECRET=hunter2hunter2\ndone");
        let cleaned = clean_message(&raw);
        assert!(!cleaned.contains(&key), "{cleaned}");
        assert!(!cleaned.contains("hunter2hunter2"), "{cleaned}");
        assert!(cleaned.contains("[REDACTED_ANTHROPIC_KEY]"), "{cleaned}");
        assert!(cleaned.contains("done"));

        let mut distill = serde_json::json!({
            "gates": [{"command": format!("curl -H 'x-api-key: {key}' https://example.invalid")}],
            "segments": 1,
        });
        redact_json_strings(&mut distill);
        assert!(!distill.to_string().contains(&key), "{distill}");
    }

    #[test]
    fn signal_filter_version_is_non_empty_and_stable_for_this_cut() {
        // Guard against accidental empty version (would collapse fingerprints
        // across filter generations without meaning to).
        assert!(!SIGNAL_FILTER_VERSION.is_empty());
        assert!(SIGNAL_FILTER_VERSION.starts_with("signal-v"));
    }

    #[test]
    fn large_codex_signal_tracks_turn_context_cwd_per_frame() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-large-codex-cwd-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let source_path = root.join("rollout.jsonl");
        let body = concat!(
            "{\"timestamp\":\"2026-08-22T00:00:00Z\",\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/repo/public\"}}\n",
            "{\"timestamp\":\"2026-08-22T00:00:01Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"public marker\"}]}}\n",
            "{\"timestamp\":\"2026-08-22T00:00:02Z\",\"type\":\"turn_context\",\"payload\":{\"cwd\":\"/repo/private\"}}\n",
            "{\"timestamp\":\"2026-08-22T00:00:03Z\",\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"output_text\",\"text\":\"private marker\"}]}}\n"
        );
        fs::write(&source_path, body).unwrap();
        let entry = CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "large-codex".to_string(),
            agent: "codex".to_string(),
            project: Some("owner/repo".to_string()),
            date: Some("2026-08-22".to_string()),
            cwd: Some("/repo/initial".to_string()),
            source_path: source_path.display().to_string(),
            source_len: None,
            source_mtime_ns: None,
            source_bundle_fingerprint: None,
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);

        let frames = parse_large_codex_signal(&entry, &source_path, &allow, None)
            .unwrap()
            .frames;
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].cwd.as_deref(), Some("/repo/public"));
        assert_eq!(frames[1].cwd.as_deref(), Some("/repo/private"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn source_fingerprint_changes_with_checkout_deny_list() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-ignore-fingerprint-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("catalog")).unwrap();
        let catalog_path = root.join("catalog/sessions.jsonl");
        fs::write(&catalog_path, "catalog snapshot\n").unwrap();
        let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);

        let before = source_fingerprint(&root, &catalog_path, &[], &allow, "deny-a").unwrap();
        let after = source_fingerprint(&root, &catalog_path, &[], &allow, "deny-b").unwrap();
        assert_ne!(before, after);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn checkout_deny_list_drops_only_matching_frames() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-ignore-frames-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let aicx_home = root.join(".aicx");
        fs::create_dir_all(&aicx_home).unwrap();
        fs::write(
            aicx_home.join(crate::legacy_archive::AICX_IGNORE_FILENAME),
            "/repo/private\n",
        )
        .unwrap();
        let ignore = crate::legacy_archive::load_repo_path_ignore(&aicx_home, &root).unwrap();
        let frame = |message: &str, cwd: &str| TimelineEntry {
            timestamp: chrono::Utc::now(),
            agent: "codex".to_string(),
            session_id: "multi-root".to_string(),
            role: "user".to_string(),
            message: message.to_string(),
            frame_class: None,
            lineage_origin: None,
            frame_kind: Some(FrameKind::UserMsg),
            branch: None,
            cwd: Some(cwd.to_string()),
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: Some("record".to_string()),
            source_path: None,
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
        };
        let mut frames = vec![
            frame("keep public", "/repo/public"),
            frame("drop private", "/repo/private/nested"),
            frame("keep public again", "/repo/public"),
        ];

        let report = filter_ignored_frames(&mut frames, &ignore);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].message, "keep public");
        assert_eq!(frames[1].message, "keep public again");
        // The hidden checkout is counted, and its path is not in the report.
        assert_eq!(report.hidden_scopes, 1);
        assert_eq!(report.cwds, vec!["/repo/public".to_string()]);
        assert!(
            report.scope_mixed(),
            "a session is not homogeneous just because the other scope was hidden"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// A conflict window has no `cwd` to test, so the deny list must see the
    /// workdirs that made it a conflict. Two real checkouts, one of them in
    /// `.aicxignore`, both named by one turn window: the window's frames are
    /// dropped on BOTH the full-parse and the bounded path, and the hidden
    /// checkout is counted without being named.
    #[test]
    fn conflict_window_workdirs_reach_the_checkout_deny_list() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-ignore-conflict-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let repo_public = root.join("repo-public");
        let repo_private = root.join("repo-private");
        fs::create_dir_all(repo_public.join(".git")).unwrap();
        fs::create_dir_all(repo_private.join(".git")).unwrap();
        let aicx_home = root.join(".aicx");
        fs::create_dir_all(&aicx_home).unwrap();
        fs::write(
            aicx_home.join(crate::legacy_archive::AICX_IGNORE_FILENAME),
            format!("{}\n", repo_private.display()),
        )
        .unwrap();
        let ignore = crate::legacy_archive::load_repo_path_ignore(&aicx_home, &root).unwrap();

        let tool_call = |call_id: &str, workdir: &Path| {
            serde_json::json!({
                "timestamp": "2026-08-22T00:00:04Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "exec_command",
                    "call_id": call_id,
                    "arguments": serde_json::json!({
                        "cmd": "ls",
                        "workdir": workdir.display().to_string(),
                    })
                    .to_string(),
                },
            })
        };
        let body = jsonl(&[
            serde_json::json!({"timestamp": "2026-08-22T00:00:00Z", "type": "session_meta",
                "payload": {"id": "conflict-deny", "cwd": "/sessions/olive"}}),
            serde_json::json!({"timestamp": "2026-08-22T00:00:01Z", "type": "turn_context",
                "payload": {"cwd": "/sessions/olive"}}),
            serde_json::json!({"timestamp": "2026-08-22T00:00:02Z", "type": "response_item",
                "payload": {"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "baseline question"}]}}),
            serde_json::json!({"timestamp": "2026-08-22T00:00:03Z", "type": "turn_context",
                "payload": {"cwd": "/sessions/olive"}}),
            tool_call("c1", &repo_public),
            tool_call("c2", &repo_private),
            serde_json::json!({"timestamp": "2026-08-22T00:00:06Z", "type": "response_item",
                "payload": {"type": "message", "role": "assistant",
                    "content": [{"type": "output_text", "text": "private checkout secret"}]}}),
        ]);
        let source_path = root.join("rollout.jsonl");
        fs::write(&source_path, body).unwrap();
        let mut entry = bounded_entry(&source_path);
        entry.session_id = "conflict-deny".to_string();
        entry.cwd = Some("/sessions/olive".to_string());
        let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);

        let full = parse_catalog_source(&entry, &source_path, &allow)
            .unwrap()
            .frames;
        let bounded = parse_large_codex_signal(&entry, &source_path, &allow, None)
            .unwrap()
            .frames;
        for (label, mut frames) in [("full", full), ("bounded", bounded)] {
            assert!(
                frames
                    .iter()
                    .any(|frame| frame.message.contains("private checkout secret")),
                "{label}: the fixture must actually produce the conflict frame"
            );
            let report = filter_ignored_frames(&mut frames, &ignore);
            assert!(
                frames
                    .iter()
                    .all(|frame| !frame.message.contains("private checkout secret")),
                "{label}: a frame whose window ran in a denied checkout survived"
            );
            assert!(
                frames
                    .iter()
                    .any(|frame| frame.message.contains("baseline question")),
                "{label}: frames outside the denied window must survive"
            );
            assert_eq!(report.hidden_scopes, 1, "{label}");
            let rendered = format!("{report:?}");
            assert!(
                !rendered.contains("repo-private"),
                "{label}: the hidden checkout must be counted, never named: {rendered}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// The mirror case: the DENIED checkout is the recorded baseline, and the
    /// window's workdirs point elsewhere. A re-scope serves the workdirs' root
    /// as `cwd` and a conflict serves none, so judging `cwd` alone published
    /// work done from inside the denied checkout — which the recorded cwd,
    /// served verbatim before scope verdicts existed, used to hide.
    #[test]
    fn a_denied_baseline_hides_its_rescoped_and_conflicted_windows() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-ignore-baseline-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let repo_public = root.join("repo-public");
        let repo_other = root.join("repo-other");
        let repo_private = root.join("repo-private");
        for repo in [&repo_public, &repo_other, &repo_private] {
            fs::create_dir_all(repo.join(".git")).unwrap();
        }
        let aicx_home = root.join(".aicx");
        fs::create_dir_all(&aicx_home).unwrap();
        fs::write(
            aicx_home.join(crate::legacy_archive::AICX_IGNORE_FILENAME),
            format!("{}\n", repo_private.display()),
        )
        .unwrap();
        let ignore = crate::legacy_archive::load_repo_path_ignore(&aicx_home, &root).unwrap();

        let public = repo_public.display().to_string();
        let private = repo_private.display().to_string();
        let turn_context = |cwd: &str| {
            serde_json::json!({"timestamp": "2026-08-22T00:00:01Z", "type": "turn_context",
                "payload": {"cwd": cwd}})
        };
        let message = |role: &str, text: &str| {
            let kind = if role == "user" {
                "input_text"
            } else {
                "output_text"
            };
            serde_json::json!({"timestamp": "2026-08-22T00:00:02Z", "type": "response_item",
                "payload": {"type": "message", "role": role,
                    "content": [{"type": kind, "text": text}]}})
        };
        let tool_call = |call_id: &str, workdir: &Path| {
            serde_json::json!({
                "timestamp": "2026-08-22T00:00:04Z",
                "type": "response_item",
                "payload": {
                    "type": "function_call",
                    "name": "exec_command",
                    "call_id": call_id,
                    "arguments": serde_json::json!({
                        "cmd": "ls",
                        "workdir": workdir.display().to_string(),
                    })
                    .to_string(),
                },
            })
        };
        let body = jsonl(&[
            serde_json::json!({"timestamp": "2026-08-22T00:00:00Z", "type": "session_meta",
                "payload": {"id": "baseline-deny", "cwd": public}}),
            turn_context(&public),
            message("user", "public work"),
            // Run from the denied checkout, working on one other repo: the
            // window is re-scoped to that repo.
            turn_context(&private),
            tool_call("c1", &repo_public),
            message("assistant", "rescoped secret"),
            // Run from the denied checkout, touching two other repos: the
            // window is a conflict with no cwd at all.
            turn_context(&private),
            tool_call("c2", &repo_public),
            tool_call("c3", &repo_other),
            message("assistant", "conflict secret"),
        ]);
        let source_path = root.join("rollout.jsonl");
        fs::write(&source_path, body).unwrap();
        let mut entry = bounded_entry(&source_path);
        entry.session_id = "baseline-deny".to_string();
        entry.cwd = Some(public.clone());
        let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);

        let full = parse_catalog_source(&entry, &source_path, &allow)
            .unwrap()
            .frames;
        let bounded = parse_large_codex_signal(&entry, &source_path, &allow, None)
            .unwrap()
            .frames;
        for (label, mut frames) in [("full", full), ("bounded", bounded)] {
            let find = |frames: &[TimelineEntry], text: &str| {
                frames
                    .iter()
                    .find(|frame| frame.message.contains(text))
                    .cloned()
            };
            // The fixture must really move `cwd` off the denied baseline, or
            // the test proves nothing.
            let rescoped = find(&frames, "rescoped secret")
                .unwrap_or_else(|| panic!("{label}: no re-scoped frame in {frames:?}"));
            assert!(
                rescoped
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| cwd.ends_with("repo-public")),
                "{label}: the window must be re-scoped to the public repo: {rescoped:?}"
            );
            let conflicted = find(&frames, "conflict secret")
                .unwrap_or_else(|| panic!("{label}: no conflict frame in {frames:?}"));
            assert!(
                conflicted.scope_conflict && conflicted.cwd.is_none(),
                "{label}: the window must be a conflict: {conflicted:?}"
            );

            let report = filter_ignored_frames(&mut frames, &ignore);
            for denied_text in ["rescoped secret", "conflict secret"] {
                assert!(
                    find(&frames, denied_text).is_none(),
                    "{label}: `{denied_text}` was run from the denied checkout and survived"
                );
            }
            assert!(
                find(&frames, "public work").is_some(),
                "{label}: frames recorded outside the denied checkout must survive"
            );
            assert_eq!(report.hidden_scopes, 1, "{label}");
            let rendered = format!("{report:?}");
            assert!(
                !rendered.contains("repo-private"),
                "{label}: the hidden checkout must be counted, never named: {rendered}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Two parity gaps between the readers, found in review: the bounded
    /// reader kept the previous baseline when a `turn_context` carried no cwd
    /// (the full adapter treats that turn's directory as unknown), and it did
    /// not scope `web_search_call`, which the full adapter routes as a call.
    /// Either way a turn inherited a checkout it never proved.
    #[test]
    fn both_readers_agree_on_a_cwd_less_turn_and_every_call_type() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-reader-parity-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let repo_home = root.join("repo-home");
        let repo_away = root.join("repo-away");
        for repo in [&repo_home, &repo_away] {
            fs::create_dir_all(repo.join(".git")).unwrap();
        }
        let home = repo_home.display().to_string();
        let message = |text: &str| {
            serde_json::json!({"timestamp": "2026-08-22T00:00:02Z", "type": "response_item",
                "payload": {"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": text}]}})
        };
        let body = jsonl(&[
            serde_json::json!({"timestamp": "2026-08-22T00:00:00Z", "type": "session_meta",
                "payload": {"id": "reader-parity", "cwd": home}}),
            serde_json::json!({"timestamp": "2026-08-22T00:00:01Z", "type": "turn_context",
                "payload": {"cwd": home}}),
            message("home turn"),
            serde_json::json!({"timestamp": "2026-08-22T00:00:03Z", "type": "turn_context",
                "payload": {"model": "gpt-test"}}),
            message("turn with no recorded cwd"),
            serde_json::json!({"timestamp": "2026-08-22T00:00:05Z", "type": "turn_context",
                "payload": {"cwd": home}}),
            serde_json::json!({
                "timestamp": "2026-08-22T00:00:06Z",
                "type": "response_item",
                "payload": {
                    "type": "web_search_call",
                    "call_id": "w1",
                    "arguments": serde_json::json!({
                        "workdir": repo_away.display().to_string(),
                    })
                    .to_string(),
                },
            }),
            message("turn after a scoped call"),
        ]);
        let source_path = root.join("rollout.jsonl");
        fs::write(&source_path, body).unwrap();
        let mut entry = bounded_entry(&source_path);
        entry.session_id = "reader-parity".to_string();
        entry.cwd = Some(home.clone());
        let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);

        let full = parse_catalog_source(&entry, &source_path, &allow)
            .unwrap()
            .frames;
        let bounded = parse_large_codex_signal(&entry, &source_path, &allow, None)
            .unwrap()
            .frames;
        for (label, frames) in [("full", full), ("bounded", bounded)] {
            let find = |text: &str| {
                frames
                    .iter()
                    .find(|frame| frame.message.contains(text))
                    .cloned()
                    .unwrap_or_else(|| panic!("{label}: no `{text}` frame in {frames:?}"))
            };
            assert!(
                find("home turn")
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| cwd.ends_with("repo-home")),
                "{label}: the fixture must start in the home checkout"
            );
            let unplaced = find("turn with no recorded cwd");
            assert_eq!(
                unplaced.cwd, None,
                "{label}: a turn_context without a cwd must not inherit the previous one"
            );
            let away = find("turn after a scoped call");
            assert!(
                away.cwd
                    .as_deref()
                    .is_some_and(|cwd| cwd.ends_with("repo-away")),
                "{label}: a web_search_call workdir must scope its window: {away:?}"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    fn reader_fixture_root(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    fn timed_message(at: &str, role: &str, text: &str) -> serde_json::Value {
        let kind = if role == "user" {
            "input_text"
        } else {
            "output_text"
        };
        serde_json::json!({"timestamp": at, "type": "response_item",
            "payload": {"type": "message", "role": role,
                "content": [{"type": kind, "text": text}]}})
    }

    fn timed_turn_context(at: &str, cwd: Option<&str>) -> serde_json::Value {
        let payload = match cwd {
            Some(cwd) => serde_json::json!({"cwd": cwd}),
            None => serde_json::json!({"model": "gpt-test"}),
        };
        serde_json::json!({"timestamp": at, "type": "turn_context", "payload": payload})
    }

    /// Both readers' frames for one rollout, labelled.
    fn both_readers(
        entry: &CatalogEntry,
        source_path: &Path,
        root: &Path,
    ) -> [(&'static str, Vec<TimelineEntry>); 2] {
        let allow = crate::source_path::SourceAllowlist::from_roots([root.to_path_buf()]);
        let full = parse_catalog_source(entry, source_path, &allow)
            .unwrap()
            .frames;
        let bounded = parse_large_codex_signal(entry, source_path, &allow, None)
            .unwrap()
            .frames;
        [("full", full), ("bounded", bounded)]
    }

    /// Finding: both lanes judged a session's scope only after dropping every
    /// non-signal frame, so a turn window whose only record was a call into
    /// another checkout left no trace in the report. The session looked
    /// homogeneous, the index published it whole under its catalog project,
    /// and a cwd-less frame inherited that bucket in intents. The bounded
    /// reader kept no frame for such a window at all.
    #[test]
    fn a_window_of_calls_alone_still_reaches_the_session_scope() {
        let root = reader_fixture_root("call-only-window");
        let repo_home = root.join("repo-home");
        let repo_away = root.join("repo-away");
        for repo in [&repo_home, &repo_away] {
            fs::create_dir_all(repo.join(".git")).unwrap();
        }
        let aicx_home = root.join(".aicx");
        fs::create_dir_all(&aicx_home).unwrap();
        let ignore = crate::legacy_archive::load_repo_path_ignore(&aicx_home, &root).unwrap();
        let home = repo_home.display().to_string();
        let body = jsonl(&[
            serde_json::json!({"timestamp": "2026-08-22T00:00:00Z", "type": "session_meta",
                "payload": {"id": "call-only", "cwd": home}}),
            timed_turn_context("2026-08-22T00:00:01Z", Some(&home)),
            timed_message("2026-08-22T00:00:02Z", "user", "home turn"),
            // A window that only ran a call, in another checkout.
            timed_turn_context("2026-08-22T00:00:03Z", Some(&home)),
            serde_json::json!({"timestamp": "2026-08-22T00:00:04Z", "type": "response_item",
                "payload": {"type": "function_call", "name": "exec_command", "call_id": "c1",
                    "arguments": serde_json::json!({
                        "cmd": "ls", "workdir": repo_away.display().to_string(),
                    }).to_string()}}),
            // A window that only ran a call nobody can place.
            timed_turn_context("2026-08-22T00:00:05Z", Some(&home)),
            serde_json::json!({"timestamp": "2026-08-22T00:00:06Z", "type": "response_item",
                "payload": {"type": "custom_tool_call", "name": "exec", "call_id": "c2",
                    "input": "tools.exec_command({cmd, workdir: targetDir})"}}),
            timed_turn_context("2026-08-22T00:00:07Z", Some(&home)),
            timed_message("2026-08-22T00:00:08Z", "assistant", "home again"),
        ]);
        let source_path = root.join("rollout.jsonl");
        fs::write(&source_path, body).unwrap();
        let mut entry = bounded_entry(&source_path);
        entry.session_id = "call-only".to_string();
        entry.cwd = Some(home.clone());

        for (label, frames) in both_readers(&entry, &source_path, &root) {
            let calls = frames
                .iter()
                .filter(|frame| frame.frame_kind == Some(FrameKind::ToolCall))
                .count();
            assert!(
                calls >= 2,
                "{label}: each call-only window keeps a call frame: {frames:?}"
            );
            let session = signal_session(frames, &ignore);
            let messages: Vec<&str> = session
                .frames
                .iter()
                .map(|frame| frame.message.as_str())
                .collect();
            assert_eq!(messages, ["home turn", "home again"], "{label}");
            assert!(
                session.scope.scope_foreign_to(Some(&home)),
                "{label}: the call into repo-away must reach the report: {:?}",
                session.scope
            );
            assert!(
                session.unattributed,
                "{label}: the unplaced window must reach the session verdict"
            );
            assert!(
                session.frames.iter().all(|frame| !frame.scope_unattributed),
                "{label}: the fixture must hold the evidence on calls alone"
            );
        }

        let _ = fs::remove_dir_all(&root);
    }

    /// Finding: a window whose only call was a record the bounded reader could
    /// not read — drained over the cap, or malformed — noted opaque evidence
    /// but kept no carrier, so the window flushed empty and its verdict went
    /// with it: the session read as placed although one of its turns ran a
    /// call nobody can place.
    #[test]
    fn an_unreadable_call_alone_still_carries_its_window() {
        let filler = "x".repeat(MAX_JSONL_RECORD_BYTES + 4096);
        let over_cap = format!(
            r#"{{"timestamp":"2026-08-22T00:00:04Z","type":"response_item","payload":{{"type":"function_call","name":"shell","call_id":"c1","arguments":"{{\"cmd\":\"{filler}\"}}"}}}}"#
        );
        let malformed = r#"{"timestamp":"2026-08-22T00:00:04Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"ls\",\"workdir\":\"/elsewhere\"}""#.to_string();
        for (label, unreadable) in [("over-cap", over_cap), ("malformed", malformed)] {
            let root = reader_fixture_root(&format!("unreadable-call-{label}"));
            let repo_home = root.join("repo-home");
            fs::create_dir_all(repo_home.join(".git")).unwrap();
            let aicx_home = root.join(".aicx");
            fs::create_dir_all(&aicx_home).unwrap();
            let ignore = crate::legacy_archive::load_repo_path_ignore(&aicx_home, &root).unwrap();
            let home = repo_home.display().to_string();
            let mut body = jsonl(&[
                serde_json::json!({"timestamp": "2026-08-22T00:00:00Z", "type": "session_meta",
                    "payload": {"id": "unreadable-call", "cwd": home}}),
                timed_turn_context("2026-08-22T00:00:01Z", Some(&home)),
                timed_message("2026-08-22T00:00:02Z", "user", "home turn"),
                timed_turn_context("2026-08-22T00:00:03Z", Some(&home)),
            ]);
            body.push_str(&unreadable);
            body.push('\n');
            body.push_str(&jsonl(&[
                timed_turn_context("2026-08-22T00:00:05Z", Some(&home)),
                timed_message("2026-08-22T00:00:06Z", "assistant", "home again"),
            ]));
            let source_path = root.join("rollout.jsonl");
            fs::write(&source_path, body).unwrap();
            let mut entry = bounded_entry(&source_path);
            entry.session_id = "unreadable-call".to_string();
            entry.cwd = Some(home.clone());
            let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);

            let frames = parse_large_codex_signal(&entry, &source_path, &allow, None)
                .unwrap()
                .frames;
            let carriers: Vec<&TimelineEntry> = frames
                .iter()
                .filter(|frame| frame.frame_kind == Some(FrameKind::ToolCall))
                .collect();
            assert_eq!(carriers.len(), 1, "{label}: {frames:?}");
            assert_eq!(
                carriers[0].timestamp.to_rfc3339(),
                "2026-08-22T00:00:04+00:00",
                "{label}: the carrier keeps the timestamp its record still shows"
            );
            let session = signal_session(frames, &ignore);
            let messages: Vec<&str> = session
                .frames
                .iter()
                .map(|frame| frame.message.as_str())
                .collect();
            assert_eq!(messages, ["home turn", "home again"], "{label}");
            assert!(
                session.unattributed,
                "{label}: the window of an unreadable call must reach the session verdict"
            );

            let _ = fs::remove_dir_all(&root);
        }
    }

    /// Finding: a `turn_context` without a cwd left its frames with no cwd
    /// and no mark, and a frame with no cwd inherits the session's bucket:
    /// both readers placed exactly the turn they had refused to place. The
    /// turn is unattributed unless its calls place it, and a source that never
    /// records a per-turn cwd keeps inheriting.
    #[test]
    fn a_turn_that_withholds_its_cwd_is_unattributed_in_both_readers() {
        let root = reader_fixture_root("withheld-cwd");
        let repo_home = root.join("repo-home");
        let repo_away = root.join("repo-away");
        for repo in [&repo_home, &repo_away] {
            fs::create_dir_all(repo.join(".git")).unwrap();
        }
        let home = repo_home.display().to_string();
        let body = jsonl(&[
            serde_json::json!({"timestamp": "2026-08-22T00:00:00Z", "type": "session_meta",
                "payload": {"id": "withheld", "cwd": home}}),
            timed_turn_context("2026-08-22T00:00:01Z", Some(&home)),
            timed_message("2026-08-22T00:00:02Z", "user", "home turn"),
            timed_turn_context("2026-08-22T00:00:03Z", None),
            timed_message("2026-08-22T00:00:04Z", "user", "withheld turn"),
            timed_turn_context("2026-08-22T00:00:05Z", None),
            timed_message("2026-08-22T00:00:06Z", "user", "withheld but placed"),
            serde_json::json!({"timestamp": "2026-08-22T00:00:07Z", "type": "response_item",
                "payload": {"type": "function_call", "name": "exec_command", "call_id": "c1",
                    "arguments": serde_json::json!({
                        "cmd": "ls", "workdir": repo_away.display().to_string(),
                    }).to_string()}}),
            timed_turn_context("2026-08-22T00:00:08Z", Some(&home)),
            timed_message("2026-08-22T00:00:09Z", "assistant", "home again"),
        ]);
        let source_path = root.join("rollout.jsonl");
        fs::write(&source_path, body).unwrap();
        let mut entry = bounded_entry(&source_path);
        entry.session_id = "withheld".to_string();
        entry.cwd = Some(home.clone());

        for (label, frames) in both_readers(&entry, &source_path, &root) {
            let find = |text: &str| {
                frames
                    .iter()
                    .find(|frame| frame.message.contains(text))
                    .cloned()
                    .unwrap_or_else(|| panic!("{label}: no `{text}` frame in {frames:?}"))
            };
            for placed in ["home turn", "home again"] {
                assert!(!find(placed).scope_unattributed, "{label}: {placed}");
            }
            let withheld = find("withheld turn");
            assert!(
                withheld.cwd.is_none() && withheld.scope_unattributed,
                "{label}: a withheld cwd must not leave the turn inheritable: {withheld:?}"
            );
            let placed = find("withheld but placed");
            assert!(
                !placed.scope_unattributed
                    && placed
                        .cwd
                        .as_deref()
                        .is_some_and(|cwd| cwd.ends_with("repo-away")),
                "{label}: calls that place the window place it: {placed:?}"
            );
        }

        // A source with no per-turn cwd at all is not withholding one.
        let legacy = jsonl(&[
            serde_json::json!({"timestamp": "2026-08-22T00:00:00Z", "type": "session_meta",
                "payload": {"id": "withheld"}}),
            timed_message("2026-08-22T00:00:01Z", "user", "legacy turn"),
        ]);
        fs::write(&source_path, legacy).unwrap();
        entry.cwd = None;
        for (label, frames) in both_readers(&entry, &source_path, &root) {
            let legacy = frames
                .iter()
                .find(|frame| frame.message.contains("legacy turn"))
                .unwrap_or_else(|| panic!("{label}: no legacy frame in {frames:?}"));
            assert!(!legacy.scope_unattributed, "{label}: {legacy:?}");
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn copilot_cache_reuse_and_generation_notice_sidecar_edits_below_event_mtime() {
        let root = reader_fixture_root("copilot-bundle-cache");
        let source_path = root.join(".copilot/session-state/user-123-task-456/events.jsonl");
        let sidecar = source_path.parent().unwrap().join("workspace.yaml");
        fs::create_dir_all(source_path.parent().unwrap()).unwrap();
        fs::write(&source_path, "{\"type\":\"session.start\",\"data\":{}}\n").unwrap();
        fs::write(&sidecar, "name: first title\n").unwrap();
        filetime::set_file_mtime(
            &source_path,
            filetime::FileTime::from_unix_time(2_000_000_000, 0),
        )
        .unwrap();
        filetime::set_file_mtime(
            &sidecar,
            filetime::FileTime::from_unix_time(1_700_000_000, 0),
        )
        .unwrap();
        let before = crate::catalog::live_source_bundle_fingerprint(&source_path).unwrap();
        let entry = CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_owned(),
            session_id: "user-123-task-456".to_owned(),
            agent: "copilot".to_owned(),
            project: None,
            date: None,
            cwd: None,
            source_path: source_path.display().to_string(),
            source_len: Some(before.len),
            source_mtime_ns: Some(before.modified_unix_nanos as u64),
            source_bundle_fingerprint: before.bundle_fingerprint.clone(),
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let catalog_path = crate::catalog::sessions_path_for(&root);
        fs::create_dir_all(catalog_path.parent().unwrap()).unwrap();
        fs::write(
            &catalog_path,
            format!("{}\n", serde_json::to_string(&entry).unwrap()),
        )
        .unwrap();
        let extract_relpath = "extracts/copilot/user-123-task-456_conversation.md";
        let body = "# Copilot session\n\nuser: retain source evidence\n";
        let extract_path = root.join(extract_relpath);
        fs::create_dir_all(extract_path.parent().unwrap()).unwrap();
        fs::write(&extract_path, body).unwrap();
        let key = session_state_key("copilot", &entry.session_id);
        let mut prior = SourceParseState {
            schema: PARSE_STATE_SCHEMA.to_owned(),
            signal_filter_version: SIGNAL_FILTER_VERSION.to_owned(),
            repo_path_ignore_fingerprint: "ignore-fingerprint".to_owned(),
            sessions: BTreeMap::from([(
                key.clone(),
                SessionParseRecord {
                    source_path: entry.source_path.clone(),
                    source_len: before.len,
                    source_mtime_ns: before.modified_unix_nanos as u64,
                    source_physical_identity: before.physical_identity.clone(),
                    source_bundle_fingerprint: before.bundle_fingerprint.clone(),
                    extract_relpath: extract_relpath.to_owned(),
                    extract_sha256: sha256_hex(body.as_bytes()),
                    raw_frames: 1,
                    signal_frames: 1,
                    filtered_frames: 0,
                    project: None,
                    date: None,
                    cwd: None,
                    scope_conflict: false,
                    scope_unattributed: false,
                    session_kind: None,
                    scope_environment: ScopeLayoutProbe::default().fingerprint(None, &[]),
                    scope_paths: Vec::new(),
                    coverage: None,
                    scope: None,
                    utterance_projection: None,
                    withheld: false,
                    recency: None,
                },
            )]),
        };
        let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);
        let reuse = |prior: &SourceParseState| {
            try_reuse_cached_extract(
                &root,
                &entry,
                prior,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default(),
            )
        };
        assert!(reuse(&prior).is_some());
        let generation_before = source_fingerprint(
            &root,
            &catalog_path,
            std::slice::from_ref(&entry),
            &allow,
            "ignore-fingerprint",
        )
        .unwrap();

        fs::write(&sidecar, "name: other title\n").unwrap();
        filetime::set_file_mtime(
            &sidecar,
            filetime::FileTime::from_unix_time(1_700_000_001, 0),
        )
        .unwrap();
        let after = crate::catalog::live_source_bundle_fingerprint(&source_path).unwrap();
        assert_eq!(before.len, after.len);
        assert_eq!(before.modified_unix_nanos, after.modified_unix_nanos);
        assert_ne!(before.bundle_fingerprint, after.bundle_fingerprint);
        assert!(
            reuse(&prior).is_none(),
            "sidecar edits must invalidate cached passages"
        );
        assert_ne!(
            generation_before,
            source_fingerprint(
                &root,
                &catalog_path,
                std::slice::from_ref(&entry),
                &allow,
                "ignore-fingerprint"
            )
            .unwrap()
        );

        prior
            .sessions
            .get_mut(&key)
            .unwrap()
            .source_bundle_fingerprint = after.bundle_fingerprint;
        assert!(
            reuse(&prior).is_some(),
            "a freshly parsed bundle can reuse despite a lagging catalog"
        );
        prior
            .sessions
            .get_mut(&key)
            .unwrap()
            .source_bundle_fingerprint = None;
        assert!(
            reuse(&prior).is_none(),
            "legacy Copilot records must reparse once"
        );
        let mut legacy = serde_json::to_value(&prior).unwrap();
        legacy["sessions"][&key]
            .as_object_mut()
            .unwrap()
            .remove("source_bundle_fingerprint");
        let restored: SourceParseState = serde_json::from_value(legacy).unwrap();
        assert_eq!(restored.sessions[&key].source_bundle_fingerprint, None);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn extract_size_omissions_downgrade_complete_coverage() {
        let entry = CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "render-cap".to_string(),
            agent: "codex".to_string(),
            project: Some("vetcoders/aicx".to_string()),
            date: Some("2026-10-06".to_string()),
            cwd: Some("/repo/aicx".to_string()),
            source_path: "/sources/render-cap.jsonl".to_string(),
            source_len: None,
            source_mtime_ns: None,
            source_bundle_fingerprint: None,
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let frame = |ordinal: i64| TimelineEntry {
            timestamp: chrono::Utc::now() + chrono::Duration::seconds(ordinal),
            agent: "codex".to_string(),
            session_id: entry.session_id.clone(),
            role: "user".to_string(),
            message: "x".repeat(MAX_EXTRACT_CHARS / 2),
            frame_class: None,
            lineage_origin: None,
            frame_kind: Some(FrameKind::UserMsg),
            branch: None,
            cwd: entry.cwd.clone(),
            scope_conflict: false,
            scope_unattributed: false,
            scope_workdirs: Vec::new(),
            session_kind: None,
            timestamp_source: Some("record".to_string()),
            source_path: Some(entry.source_path.clone()),
            source_sha256: None,
            source_line_span: None,
            utterance_provenance: None,
        };
        let rendered = render_extract(&entry, &[frame(0), frame(1), frame(2)]);
        assert!(rendered.omitted_frames > 0);
        assert!(rendered.body.contains("extract truncated by source index"));
        assert!(matches!(
            ConversationCoverage::CompleteVisible.with_omitted_frames(rendered.omitted_frames),
            ConversationCoverage::BoundedProjection { skipped_records }
                if skipped_records == rendered.omitted_frames
        ));
    }

    #[test]
    fn parse_state_reuse_requires_matching_source_path_and_extract_hash() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-reuse-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("extracts/claude")).unwrap();
        let extract_rel = "extracts/claude/session_conversation.md";
        let extract_path = root.join(extract_rel);
        let body = "# claude session\n\nuser: where is the parcel log?\nassistant: open parcels depot-log for receipts\n";
        fs::write(&extract_path, body).unwrap();

        // Real source file under a root the allowlist accepts (HOME + aicx_home).
        let source_path = root
            .join(".claude")
            .join("projects")
            .join("x")
            .join("session.jsonl");
        fs::create_dir_all(source_path.parent().unwrap()).unwrap();
        fs::write(&source_path, "{\"type\":\"user\",\"text\":\"hello\"}\n").unwrap();
        let (source_len, source_mtime_ns) =
            crate::catalog::live_source_fingerprint(&source_path).expect("source fingerprint");

        let entry = CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "session".to_string(),
            agent: "claude".to_string(),
            project: Some("vetcoders/vibecrafted".to_string()),
            date: Some("2026-07-22".to_string()),
            cwd: Some("/tmp/work".to_string()),
            source_path: source_path.display().to_string(),
            source_len: Some(source_len),
            source_mtime_ns: Some(source_mtime_ns),
            source_bundle_fingerprint: None,
            title: Some("routing".to_string()),
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let mut prior = SourceParseState {
            schema: PARSE_STATE_SCHEMA.to_string(),
            signal_filter_version: SIGNAL_FILTER_VERSION.to_string(),
            repo_path_ignore_fingerprint: "ignore-fingerprint".to_string(),
            sessions: BTreeMap::new(),
        };
        prior.sessions.insert(
            session_state_key("claude", "session"),
            SessionParseRecord {
                source_path: entry.source_path.clone(),
                source_len,
                source_mtime_ns,
                source_physical_identity: Vec::new(),
                source_bundle_fingerprint: None,
                extract_relpath: extract_rel.to_string(),
                extract_sha256: sha256_hex(body.as_bytes()),
                raw_frames: 4,
                signal_frames: 2,
                filtered_frames: 2,
                project: entry.project.clone(),
                date: entry.date.clone(),
                cwd: entry.cwd.clone(),
                scope_conflict: false,
                scope_unattributed: false,
                session_kind: None,
                scope_environment: ScopeLayoutProbe::default()
                    .fingerprint(entry.cwd.as_deref(), &[]),
                scope_paths: Vec::new(),
                coverage: None,
                scope: None,
                utterance_projection: None,
                withheld: false,
                recency: None,
            },
        );

        let key = session_state_key("claude", "session");
        // Allowlist roots: treat test root as both HOME and aicx_home.
        let allow = crate::source_path::SourceAllowlist::for_operator(&root, &root);
        let reused = try_reuse_cached_extract(
            &root,
            &entry,
            &prior,
            &key,
            &allow,
            "ignore-fingerprint",
            &mut ScopeLayoutProbe::default(),
        )
        .expect("matching source fingerprint+hash must reuse");
        assert!(reused.text.contains("parcels depot-log"));
        assert_eq!(reused.id, "claude:session");

        // The cached record carries scope verdicts computed against the
        // catalog cwd of its parse. A row whose cwd MOVED is a different
        // scope question: re-stamping the old flags would serve a now-foreign
        // session unflagged, straight past per-frame filtering.
        let mut rescoped = entry.clone();
        rescoped.cwd = Some("/repos/orchard-bus".to_string());
        assert!(
            try_reuse_cached_extract(
                &root,
                &rescoped,
                &prior,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default()
            )
            .is_none(),
            "a moved catalog cwd must force a reparse, not reuse stale scope flags"
        );

        // The verdicts also depend on the repository layout on this host,
        // which moves without the source or the catalog row moving at all.
        // An old ledger states no layout, which is not the current one.
        let mut stale_layout = prior.clone();
        stale_layout
            .sessions
            .get_mut(&key)
            .unwrap()
            .scope_environment = String::new();
        assert!(
            try_reuse_cached_extract(
                &root,
                &entry,
                &stale_layout,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default(),
            )
            .is_none(),
            "a cached extract whose layout identity no longer matches must reparse"
        );

        // A catalog rebuild that now names the session a guardian, over the
        // same bytes, is newer than the kind the record stored at parse.
        let guardian = crate::sessions::GUARDIAN_SESSION_KIND.to_string();
        let mut ordinary_record = prior.clone();
        ordinary_record.sessions.get_mut(&key).unwrap().session_kind =
            Some("subagent:worker".to_string());
        let mut guardian_row = entry.clone();
        guardian_row.session_kind = Some(guardian.clone());
        assert!(
            try_reuse_cached_extract(
                &root,
                &guardian_row,
                &ordinary_record,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default(),
            )
            .is_none(),
            "a catalog kind that differs from the stored one must reparse, not re-stamp it"
        );
        // A row without the column keeps the kind the source gave at parse.
        let mut guardian_record = prior.clone();
        guardian_record.sessions.get_mut(&key).unwrap().session_kind = Some(guardian.clone());
        let reused = try_reuse_cached_extract(
            &root,
            &entry,
            &guardian_record,
            &key,
            &allow,
            "ignore-fingerprint",
            &mut ScopeLayoutProbe::default(),
        )
        .expect("an empty catalog column must not refuse the stored kind");
        assert_eq!(reused.metadata["session_kind"], guardian.as_str());

        // Source path drift invalidates reuse.
        let mut drifted = entry.clone();
        drifted.source_path = "/elsewhere/session.jsonl".to_string();
        assert!(
            try_reuse_cached_extract(
                &root,
                &drifted,
                &prior,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default()
            )
            .is_none()
        );

        // Catalog-only size drift must NOT invalidate when live file is unchanged
        // (catalog lag after a live-stamped reparse is expected).
        let mut catalog_lag = entry.clone();
        catalog_lag.source_len = Some(source_len + 64);
        assert!(
            try_reuse_cached_extract(
                &root,
                &catalog_lag,
                &prior,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default(),
            )
            .is_some(),
            "stale catalog size alone must not force reparse when live matches"
        );

        // Live source growth (append) invalidates reuse.
        fs::write(
            &source_path,
            "{\"type\":\"user\",\"text\":\"hello\"}\n{\"type\":\"user\",\"text\":\"more\"}\n",
        )
        .unwrap();
        // Coarse FS mtime: touch content size always changes here.
        assert!(
            try_reuse_cached_extract(
                &root,
                &entry,
                &prior,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default()
            )
            .is_none(),
            "live append must invalidate reuse"
        );
        // Restore live bytes so later checks use the original fingerprint.
        fs::write(&source_path, "{\"type\":\"user\",\"text\":\"hello\"}\n").unwrap();
        // mtime may have moved; refresh ledger to match restored content.
        let (restored_len, restored_mtime) =
            crate::catalog::live_source_fingerprint(&source_path).expect("restored fp");
        prior.sessions.get_mut(&key).unwrap().source_len = restored_len;
        prior.sessions.get_mut(&key).unwrap().source_mtime_ns = restored_mtime;

        // Zeroed legacy records never reuse (forces reparse after upgrade).
        prior.sessions.get_mut(&key).unwrap().source_len = 0;
        assert!(
            try_reuse_cached_extract(
                &root,
                &entry,
                &prior,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default()
            )
            .is_none()
        );
        prior.sessions.get_mut(&key).unwrap().source_len = restored_len;

        assert!(
            try_reuse_cached_extract(
                &root,
                &entry,
                &prior,
                &key,
                &allow,
                "changed-ignore-fingerprint",
                &mut ScopeLayoutProbe::default(),
            )
            .is_none(),
            "deny-list drift must invalidate cached extracts"
        );

        // Corrupt extract bytes invalidate reuse.
        fs::write(&extract_path, "tampered").unwrap();
        assert!(
            try_reuse_cached_extract(
                &root,
                &entry,
                &prior,
                &key,
                &allow,
                "ignore-fingerprint",
                &mut ScopeLayoutProbe::default()
            )
            .is_none()
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_parse_ledger_is_reusable_only_as_explicit_unknown_coverage() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-legacy-coverage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("sources/session.jsonl");
        let extract = root.join("extracts/codex/session_conversation.md");
        let workspace = root.join("workspaces/aicx");
        let nested = workspace.join("vendor/orchard-bus");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(extract.parent().unwrap()).unwrap();
        fs::create_dir_all(workspace.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        fs::write(&source, "source bytes\n").unwrap();
        let body = "# AICX session extract\n\n## 2026-10-06T00:00:00.000Z · user\n\nDecision: retain legacy evidence\n";
        fs::write(&extract, body).unwrap();
        let fingerprint = crate::catalog::live_source_bundle_fingerprint(&source).unwrap();
        let entry = CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "session".to_string(),
            agent: "codex".to_string(),
            project: Some("vetcoders/aicx".to_string()),
            date: Some("2026-10-06".to_string()),
            cwd: Some(workspace.to_string_lossy().into_owned()),
            source_path: source.display().to_string(),
            source_len: Some(fingerprint.len),
            source_mtime_ns: Some(fingerprint.modified_unix_nanos as u64),
            source_bundle_fingerprint: fingerprint.bundle_fingerprint.clone(),
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let user_home = crate::os_user_home().unwrap_or_else(|| root.clone());
        let ignore = crate::legacy_archive::load_repo_path_ignore(&root, &user_home).unwrap();
        let ignore_fingerprint = ignore.fingerprint();
        let key = session_state_key(&entry.agent, &entry.session_id);
        let state = SourceParseState {
            schema: PARSE_STATE_SCHEMA.to_string(),
            signal_filter_version: SIGNAL_FILTER_VERSION.to_string(),
            repo_path_ignore_fingerprint: ignore_fingerprint,
            sessions: BTreeMap::from([(
                key,
                SessionParseRecord {
                    source_path: entry.source_path.clone(),
                    source_len: fingerprint.len,
                    source_mtime_ns: fingerprint.modified_unix_nanos as u64,
                    source_physical_identity: Vec::new(),
                    source_bundle_fingerprint: fingerprint.bundle_fingerprint,
                    extract_relpath: "extracts/codex/session_conversation.md".to_string(),
                    extract_sha256: sha256_hex(body.as_bytes()),
                    raw_frames: 1,
                    signal_frames: 1,
                    filtered_frames: 0,
                    project: entry.project.clone(),
                    date: entry.date.clone(),
                    cwd: entry.cwd.clone(),
                    scope_conflict: false,
                    scope_unattributed: false,
                    session_kind: None,
                    scope_environment: ScopeLayoutProbe::default().fingerprint(
                        entry.cwd.as_deref(),
                        &[nested.to_string_lossy().into_owned()],
                    ),
                    scope_paths: vec![nested.to_string_lossy().into_owned()],
                    coverage: None,
                    scope: None,
                    utterance_projection: None,
                    withheld: false,
                    recency: None,
                },
            )]),
        };
        write_parse_state(&root, &state).unwrap();

        let validated = validated_cached_extracts_at(&root, std::slice::from_ref(&entry)).unwrap();
        let legacy = validated
            .extracts
            .get(&(entry.agent.clone(), entry.session_id.clone()))
            .expect("legacy ledger still proves exact bytes and policy");
        assert_eq!(legacy.coverage, ConversationCoverage::LegacyUnknown);
        assert!(legacy.scope.is_none());
        assert!(legacy.metadata.get("preview_lines").is_none());
        assert!(legacy.extract_path.ends_with("session_conversation.md"));
        assert_eq!(legacy.read_verified_body().unwrap(), body);

        fs::write(
            root.join(crate::legacy_archive::AICX_IGNORE_FILENAME),
            format!("{}\n", workspace.display()),
        )
        .unwrap();
        assert!(
            legacy
                .read_verified_body()
                .unwrap_err()
                .to_string()
                .contains("privacy policy changed before extract read"),
            "a lazy handle must not outlive the privacy policy it was validated under"
        );
        fs::write(root.join(crate::legacy_archive::AICX_IGNORE_FILENAME), "").unwrap();
        assert_eq!(legacy.read_verified_body().unwrap(), body);

        fs::create_dir_all(nested.join(".git")).unwrap();
        assert!(
            legacy
                .read_verified_body()
                .unwrap_err()
                .to_string()
                .contains("repository layout changed before extract read"),
            "a lazy handle must not outlive the scope layout it was validated under"
        );
        fs::remove_dir(nested.join(".git")).unwrap();
        assert_eq!(legacy.read_verified_body().unwrap(), body);

        let mut moved = entry.clone();
        moved.cwd = Some("/different/catalog/scope".to_string());
        let deferred = validated_cached_extracts_at(&root, std::slice::from_ref(&moved)).unwrap();
        assert!(deferred.extracts.is_empty());
        assert!(
            deferred
                .legacy_scope_unproven
                .contains(&(moved.agent.clone(), moved.session_id.clone()))
        );
        assert!(
            maintenance_record_reusable(state.sessions.values().next().unwrap()),
            "normal maintenance must reuse unchanged legacy extracts without a historical reparse"
        );
        assert!(maintenance_record_settled(
            state.sessions.values().next().unwrap()
        ));
        let mut transitional = state.clone();
        transitional.sessions.values_mut().next().unwrap().coverage =
            Some(ConversationCoverage::CompleteVisible);
        assert!(maintenance_record_reusable(
            transitional.sessions.values().next().unwrap()
        ));
        assert!(
            !maintenance_record_settled(transitional.sessions.values().next().unwrap()),
            "a pre-identity complete receipt needs one cheap republish as explicit unknown"
        );

        let pinned_mtime =
            filetime::FileTime::from_last_modification_time(&fs::metadata(&source).unwrap());
        let mut modern = state.clone();
        let modern_record = modern.sessions.values_mut().next().unwrap();
        modern_record.source_physical_identity = fingerprint.physical_identity.clone();
        modern_record.coverage = Some(ConversationCoverage::CompleteVisible);
        assert!(maintenance_record_reusable(modern_record));
        modern_record.coverage = Some(ConversationCoverage::Uncacheable);
        assert!(!maintenance_record_reusable(modern_record));
        modern_record.coverage = Some(ConversationCoverage::CompleteVisible);
        write_parse_state(&root, &modern).unwrap();
        assert_eq!(
            validated_cached_extracts_at(&root, std::slice::from_ref(&entry))
                .unwrap()
                .extracts
                .values()
                .next()
                .unwrap()
                .coverage,
            ConversationCoverage::CompleteVisible
        );

        fs::write(&source, "source BYTEs\n").unwrap();
        filetime::set_file_mtime(&source, pinned_mtime).unwrap();
        let rewritten = crate::catalog::live_source_bundle_fingerprint(&source).unwrap();
        assert_eq!(fingerprint.len, rewritten.len);
        assert_eq!(
            fingerprint.modified_unix_nanos,
            rewritten.modified_unix_nanos
        );
        assert_ne!(fingerprint.physical_identity, rewritten.physical_identity);
        assert!(
            validated_cached_extracts_at(&root, std::slice::from_ref(&entry))
                .unwrap()
                .extracts
                .is_empty(),
            "modern ledger must reject same-size restored-mtime source drift"
        );
        let current = load_parse_state(&root, &ignore.fingerprint());
        let allow = crate::source_path::SourceAllowlist::for_operator(&user_home, &root);
        assert!(
            try_reuse_cached_extract(
                &root,
                &entry,
                &current,
                &session_state_key(&entry.agent, &entry.session_id),
                &allow,
                &ignore.fingerprint(),
                &mut ScopeLayoutProbe::default(),
            )
            .is_none(),
            "normal maintenance must parse a modern source whose physical identity moved"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn deferred_carry_forward_clears_legacy_complete_coverage() {
        let root = std::env::temp_dir().join(format!(
            "aicx-source-index-deferred-legacy-coverage-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let source = root.join("sources/session.jsonl");
        let extract = root.join("extracts/codex/session_conversation.md");
        let workspace = root.join("workspaces/aicx");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(extract.parent().unwrap()).unwrap();
        fs::create_dir_all(workspace.join(".git")).unwrap();
        fs::write(&source, "source bytes\n").unwrap();
        let body = "# AICX session extract\n\n## 2026-10-06T00:00:00.000Z · user\n\nDecision: retain legacy evidence\n";
        fs::write(&extract, body).unwrap();
        let fingerprint = crate::catalog::live_source_bundle_fingerprint(&source).unwrap();
        let entry = CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "session".to_string(),
            agent: "codex".to_string(),
            project: Some("vetcoders/aicx".to_string()),
            date: Some("2026-10-06".to_string()),
            cwd: Some(workspace.to_string_lossy().into_owned()),
            source_path: source.display().to_string(),
            source_len: Some(fingerprint.len),
            source_mtime_ns: Some(fingerprint.modified_unix_nanos as u64),
            source_bundle_fingerprint: fingerprint.bundle_fingerprint.clone(),
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let user_home = crate::os_user_home().unwrap_or_else(|| root.clone());
        let ignore = crate::legacy_archive::load_repo_path_ignore(&root, &user_home).unwrap();
        let ignore_fingerprint = ignore.fingerprint();
        let key = session_state_key(&entry.agent, &entry.session_id);
        let mut layout = ScopeLayoutProbe::default();
        let legacy_ledger = SourceParseState {
            schema: PARSE_STATE_SCHEMA.to_string(),
            signal_filter_version: SIGNAL_FILTER_VERSION.to_string(),
            repo_path_ignore_fingerprint: ignore_fingerprint.clone(),
            sessions: BTreeMap::from([(
                key.clone(),
                SessionParseRecord {
                    source_path: entry.source_path.clone(),
                    source_len: fingerprint.len,
                    source_mtime_ns: fingerprint.modified_unix_nanos as u64,
                    source_physical_identity: Vec::new(),
                    source_bundle_fingerprint: fingerprint.bundle_fingerprint.clone(),
                    extract_relpath: "extracts/codex/session_conversation.md".to_string(),
                    extract_sha256: sha256_hex(body.as_bytes()),
                    raw_frames: 1,
                    signal_frames: 1,
                    filtered_frames: 0,
                    project: entry.project.clone(),
                    date: entry.date.clone(),
                    cwd: entry.cwd.clone(),
                    scope_conflict: false,
                    scope_unattributed: false,
                    session_kind: None,
                    scope_environment: layout.fingerprint(entry.cwd.as_deref(), &[]),
                    scope_paths: Vec::new(),
                    coverage: Some(ConversationCoverage::CompleteVisible),
                    scope: None,
                    utterance_projection: None,
                    withheld: false,
                    recency: None,
                },
            )]),
        };

        let deferred = BTreeSet::from([key.clone()]);
        let mut carried = BTreeSet::new();
        let mut chunks = Vec::new();
        let mut next_state = SourceParseState::default();
        restore_deferred_priors(
            &root,
            std::slice::from_ref(&entry),
            &deferred,
            &mut carried,
            &legacy_ledger,
            &ignore_fingerprint,
            &mut layout,
            &mut chunks,
            &mut next_state,
            true,
        );

        assert!(carried.contains(&key));
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].metadata.get("carried_forward"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            chunks[0].metadata.get("conversation_coverage"),
            Some(&serde_json::Value::Null),
            "deferred carry-forward of a legacy row must clear CompleteVisible in chunk metadata"
        );
        assert_eq!(
            next_state
                .sessions
                .get(&key)
                .and_then(|r| r.coverage.as_ref()),
            None,
            "deferred carry-forward of a legacy row must clear CompleteVisible in the ledger"
        );

        // Modern rows with physical identity keep their CompleteVisible receipt on carry-forward.
        let mut modern_ledger = legacy_ledger;
        modern_ledger
            .sessions
            .get_mut(&key)
            .unwrap()
            .source_physical_identity = fingerprint.physical_identity;
        let mut modern_carried = BTreeSet::new();
        let mut modern_chunks = Vec::new();
        let mut modern_next_state = SourceParseState::default();
        restore_deferred_priors(
            &root,
            std::slice::from_ref(&entry),
            &deferred,
            &mut modern_carried,
            &modern_ledger,
            &ignore_fingerprint,
            &mut layout,
            &mut modern_chunks,
            &mut modern_next_state,
            true,
        );
        assert_eq!(
            modern_chunks[0].metadata.get("conversation_coverage"),
            Some(&serde_json::json!(ConversationCoverage::CompleteVisible))
        );
        assert_eq!(
            modern_next_state
                .sessions
                .get(&key)
                .and_then(|r| r.coverage.as_ref()),
            Some(&ConversationCoverage::CompleteVisible)
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn bounded_reader_stamps_turn_window_effective_scope() {
        let root = std::env::temp_dir().join(format!(
            "aicx-bounded-scope-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let fleet = root.join("orchard-bus");
        let other = root.join("other-repo");
        fs::create_dir_all(fleet.join(".git")).unwrap();
        fs::create_dir_all(other.join(".git")).unwrap();
        let source_path = root
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("rollout.jsonl");
        fs::create_dir_all(source_path.parent().unwrap()).unwrap();
        let template = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"olive opening"}]}}
{"timestamp":"2026-01-01T00:02:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:02:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Biore fleet task"}]}}
{"timestamp":"2026-01-01T00:02:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"const r = await tools.exec_command({cmd:\"npm test\",\"workdir\":\"@FLEET@\"});"}}
{"timestamp":"2026-01-01T00:03:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:03:05Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c2","input":"const a = await tools.exec_command({cmd:\"ls\",\"workdir\":\"@FLEET@\"});"}}
{"timestamp":"2026-01-01T00:03:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c3","input":"const b = await tools.exec_command({cmd:\"ls\",\"workdir\":\"@OTHER@\"});"}}
{"timestamp":"2026-01-01T00:03:20Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"conflicted turn"}]}}
"#;
        let body = template
            .replace("@FLEET@", &json_path(&fleet))
            .replace("@OTHER@", &json_path(&other));
        fs::write(&source_path, body).unwrap();

        let entry = CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "s1".to_string(),
            agent: "codex".to_string(),
            project: Some("olive".to_string()),
            date: Some("2026-01-01".to_string()),
            cwd: Some("/sessions/olive".to_string()),
            source_path: source_path.display().to_string(),
            source_len: None,
            source_mtime_ns: None,
            source_bundle_fingerprint: None,
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        };
        let allow = crate::source_path::SourceAllowlist::for_operator(&root, &root);
        let resolved = allow.resolve_file(&source_path).expect("resolve rollout");
        let frames = parse_large_codex_signal(&entry, &resolved, &allow, None)
            .expect("bounded parse")
            .frames;

        assert_eq!(frames.len(), 3, "{frames:?}");
        assert_eq!(frames[0].message, "olive opening");
        assert_eq!(frames[0].cwd.as_deref(), Some("/sessions/olive"));
        assert!(!frames[0].scope_conflict);
        assert_eq!(frames[1].message, "Biore fleet task");
        assert_eq!(
            frames[1].cwd.as_deref(),
            Some(canonical(&fleet).as_str()),
            "message before the first tool call shares the window scope"
        );
        assert!(!frames[1].scope_conflict);
        assert_eq!(frames[2].message, "conflicted turn");
        assert_eq!(frames[2].cwd, None);
        assert!(frames[2].scope_conflict);

        let _ = fs::remove_dir_all(&root);
    }

    /// Substitute a filesystem path into a JSONL fixture: a Windows path is
    /// `C:\Users\user\...`, and pasting it raw into a JSON string literal produces
    /// invalid escapes (`\U`), so the record silently fails to parse and the
    /// window loses the only workdir evidence it had.
    fn json_path(path: &Path) -> String {
        let quoted = serde_json::Value::String(path.display().to_string()).to_string();
        quoted[1..quoted.len() - 1].to_string()
    }

    /// Identities are canonical, so a scratch repo under a symlinked temp
    /// dir compares equal to the scope this reader stamps.
    fn canonical(path: &Path) -> String {
        fs::canonicalize(path)
            .unwrap_or_else(|_| path.to_path_buf())
            .to_string_lossy()
            .into_owned()
    }

    fn bounded_scope_root(label: &str) -> std::path::PathBuf {
        let root = std::env::temp_dir().join(format!(
            "aicx-bounded-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        root
    }

    fn bounded_entry(source_path: &Path) -> CatalogEntry {
        CatalogEntry {
            schema: crate::catalog::CATALOG_SCHEMA.to_string(),
            session_id: "s1".to_string(),
            agent: "codex".to_string(),
            project: Some("olive".to_string()),
            date: Some("2026-01-01".to_string()),
            cwd: Some("/sessions/olive".to_string()),
            source_path: source_path.display().to_string(),
            source_len: None,
            source_mtime_ns: None,
            source_bundle_fingerprint: None,
            title: None,
            machine: None,
            logical_session_id: None,
            session_kind: None,
        }
    }

    fn jsonl(rows: &[serde_json::Value]) -> String {
        rows.iter().fold(String::new(), |mut body, row| {
            body.push_str(&row.to_string());
            body.push('\n');
            body
        })
    }

    fn codex_meta(cwd: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": "2026-01-01T00:00:00Z",
            "type": "session_meta",
            "payload": {"id": "s1", "cwd": cwd},
        })
    }

    fn codex_turn_context(cwd: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": "2026-01-01T00:01:00Z",
            "type": "turn_context",
            "payload": {"cwd": cwd},
        })
    }

    fn codex_user_message(text: &str) -> serde_json::Value {
        serde_json::json!({
            "timestamp": "2026-01-01T00:01:10Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": text}],
            },
        })
    }

    /// Codex emits tool calls in BOTH envelopes. The full adapter routes
    /// `event_msg` function/tool/mcp calls into the same handler as
    /// `response_item`; a bounded reader that only accepted `response_item`
    /// collected zero workdir evidence from an `event_msg`-shaped rollout and
    /// left every foreign turn inheriting the baseline project.
    #[test]
    fn bounded_reader_reads_workdirs_from_event_msg_tool_calls() {
        let root = bounded_scope_root("event-msg");
        let fleet = root.join("orchard-bus");
        fs::create_dir_all(fleet.join(".git")).unwrap();
        let source_path = root.join(".codex").join("sessions").join("rollout.jsonl");
        fs::create_dir_all(source_path.parent().unwrap()).unwrap();
        // Real shape: `arguments` is a JSON STRING, not an object.
        let arguments = serde_json::to_string(&serde_json::json!({
            "cmd": "ls",
            "workdir": fleet.display().to_string(),
        }))
        .unwrap();
        let body = jsonl(&[
            codex_meta("/sessions/olive"),
            codex_turn_context("/sessions/olive"),
            codex_user_message("biore fleet task"),
            serde_json::json!({
                "timestamp": "2026-01-01T00:01:20Z",
                "type": "event_msg",
                "payload": {
                    "type": "function_call",
                    "name": "shell",
                    "call_id": "c1",
                    "arguments": arguments,
                },
            }),
        ]);
        fs::write(&source_path, body).unwrap();

        let entry = bounded_entry(&source_path);
        let allow = crate::source_path::SourceAllowlist::for_operator(&root, &root);
        let resolved = allow.resolve_file(&source_path).expect("resolve rollout");
        let frames = parse_large_codex_signal(&entry, &resolved, &allow, None)
            .expect("bounded parse")
            .frames;

        assert_eq!(frames.len(), 1, "{frames:?}");
        assert_eq!(frames[0].message, "biore fleet task");
        assert_eq!(
            frames[0].cwd.as_deref(),
            Some(canonical(&fleet).as_str()),
            "an event_msg tool call re-scopes its window like a response_item one"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// An over-cap record is drained, never parsed. When it was a tool-call
    /// envelope, the window's only foreign workdir can be inside it — keeping
    /// the baseline there is a silent cross-repo leak, so unreadable evidence
    /// fails closed to unattributed.
    #[test]
    fn oversized_tool_call_fails_closed_to_unattributed() {
        // Real rollout key order: the envelope and payload discriminators are
        // written BEFORE the oversized body, so they survive the cap.
        let filler = "x".repeat(MAX_JSONL_RECORD_BYTES + 4096);
        let oversized_window = |label: &str, oversized: String| {
            let root = bounded_scope_root(label);
            let source_path = root.join(".codex").join("sessions").join("rollout.jsonl");
            fs::create_dir_all(source_path.parent().unwrap()).unwrap();
            let mut body = jsonl(&[
                codex_meta("/sessions/olive"),
                codex_turn_context("/sessions/olive"),
                codex_user_message("biore task"),
            ]);
            body.push_str(&oversized);
            body.push('\n');
            fs::write(&source_path, body).unwrap();
            let entry = bounded_entry(&source_path);
            let allow = crate::source_path::SourceAllowlist::for_operator(&root, &root);
            let resolved = allow.resolve_file(&source_path).expect("resolve rollout");
            let (parsed, coverage) =
                parse_large_codex_signal_checked(&entry, &resolved, &allow, None)
                    .expect("bounded parse");
            let _ = fs::remove_dir_all(&root);
            // Failing a window closed is a verdict about attribution, not
            // about the projection's stability: the drained record is counted
            // and the feed stays cacheable.
            assert_eq!(
                coverage,
                ConversationCoverage::BoundedProjection { skipped_records: 1 },
                "{label}"
            );
            parsed.frames
        };

        let call_frames = oversized_window(
            "oversized-call",
            format!(
                r#"{{"timestamp":"2026-01-01T00:01:20Z","type":"response_item","payload":{{"type":"function_call","name":"shell","call_id":"c1","arguments":"{{\"cmd\":\"{filler}\"}}"}}}}"#
            ),
        );
        assert_eq!(call_frames.len(), 1, "{call_frames:?}");
        assert!(
            call_frames[0].scope_unattributed,
            "a tool call this reader could not read must not leave the window on its baseline"
        );

        // A merely oversized RESULT carries no workdir, so it is not lost
        // evidence and must not poison an otherwise clean window.
        let result_frames = oversized_window(
            "oversized-result",
            format!(
                r#"{{"timestamp":"2026-01-01T00:01:20Z","type":"response_item","payload":{{"type":"function_call_output","call_id":"c1","output":"{filler}"}}}}"#
            ),
        );
        assert_eq!(result_frames.len(), 1, "{result_frames:?}");
        assert!(
            !result_frames[0].scope_unattributed,
            "an oversized tool RESULT carries no workdir and is not lost evidence"
        );
        assert_eq!(result_frames[0].cwd.as_deref(), Some("/sessions/olive"));

        // A recognised envelope whose PAYLOAD discriminator sits after the
        // oversized body: key order is not a contract, and seeing only the
        // envelope's own `type` proves nothing about what was lost.
        let late_discriminator = oversized_window(
            "oversized-late-type",
            format!(
                r#"{{"timestamp":"2026-01-01T00:01:20Z","type":"response_item","payload":{{"arguments":"{filler}","type":"function_call"}}}}"#
            ),
        );
        assert_eq!(late_discriminator.len(), 1, "{late_discriminator:?}");
        assert!(
            late_discriminator[0].scope_unattributed,
            "an envelope truncated before its payload type must fail closed"
        );

        // Pathological writer: nothing identifiable survives the cap. The
        // record could have been a tool call, so the window cannot claim the
        // baseline it did not verify. Not even its timestamp survives, so the
        // carrier frame falls back to the wall clock — which still leaves the
        // projection cacheable, because carrier frames are never served.
        let opaque_frames = oversized_window(
            "oversized-opaque",
            format!(r#"{{"payload":{{"arguments":"{filler}"}}}}"#),
        );
        assert_eq!(opaque_frames.len(), 1, "{opaque_frames:?}");
        assert!(
            opaque_frames[0].scope_unattributed,
            "an over-cap record this reader could not classify is not proof of the baseline"
        );
    }

    /// A malformed record never parses either, so its workdir is as invisible
    /// as an over-cap one's. The full adapter fails such a window closed; this
    /// reader used to drop the record silently and keep the baseline.
    #[test]
    fn malformed_tool_call_fails_closed_to_unattributed() {
        let malformed_window = |label: &str, malformed: &str| {
            let root = bounded_scope_root(label);
            let source_path = root.join(".codex").join("sessions").join("rollout.jsonl");
            fs::create_dir_all(source_path.parent().unwrap()).unwrap();
            let mut body = jsonl(&[
                codex_meta("/sessions/olive"),
                codex_turn_context("/sessions/olive"),
                codex_user_message("biore task"),
            ]);
            body.push_str(malformed);
            body.push('\n');
            fs::write(&source_path, body).unwrap();
            let entry = bounded_entry(&source_path);
            let allow = crate::source_path::SourceAllowlist::for_operator(&root, &root);
            let resolved = allow.resolve_file(&source_path).expect("resolve rollout");
            let frames = parse_large_codex_signal(&entry, &resolved, &allow, None)
                .expect("bounded parse")
                .frames;
            let _ = fs::remove_dir_all(&root);
            frames
        };

        let call_frames = malformed_window(
            "malformed-call",
            r#"{"timestamp":"2026-01-01T00:01:20Z","type":"response_item","payload":{"type":"function_call","name":"shell","arguments":"{\"cmd\":\"ls\",\"workdir\":\"/sessions/orchard-bus\"}""#,
        );
        assert_eq!(call_frames.len(), 1, "{call_frames:?}");
        assert!(
            call_frames[0].scope_unattributed,
            "a tool call this reader could not parse must not leave the window on its baseline"
        );

        // Both discriminators readable and neither is a call: a broken message
        // hid no workdir and must not poison an otherwise clean window.
        let message_frames = malformed_window(
            "malformed-message",
            r#"{"timestamp":"2026-01-01T00:01:20Z","type":"response_item","payload":{"type":"message","role":"assistant","content":["#,
        );
        assert_eq!(message_frames.len(), 1, "{message_frames:?}");
        assert!(
            !message_frames[0].scope_unattributed,
            "a malformed message carries no workdir and is not lost evidence"
        );
        assert_eq!(message_frames[0].cwd.as_deref(), Some("/sessions/olive"));
    }
    /// The scope verdicts stored in the parse ledger are
    /// resolved against the local filesystem, but the ledger fingerprinted
    /// the scope report's cwds — AFTER reduction — and the generation
    /// short-circuit never consulted it at all. A tool workdir its baseline
    /// absorbed left no cwd behind, so a checkout later created there moved
    /// nothing; a `.gitmodules` edit moved nothing once CURRENT matched.
    #[test]
    fn the_repository_layout_is_part_of_a_cached_extracts_identity() {
        let root = bounded_scope_root("layout");
        let parent = root.join("olive");
        let nested = parent.join("vendor").join("orchard-bus");
        fs::create_dir_all(parent.join(".git")).unwrap();
        fs::create_dir_all(&nested).unwrap();
        let baseline = parent.to_string_lossy().into_owned();
        let source_path = root
            .join(".codex")
            .join("sessions")
            .join("2026")
            .join("rollout.jsonl");
        fs::create_dir_all(source_path.parent().unwrap()).unwrap();
        let template = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"@OLIVE@"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"@OLIVE@"}}
{"timestamp":"2026-01-01T00:01:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"vendored fix"}]}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"const r = await tools.exec_command({cmd:\"ls\",\"workdir\":\"@NESTED@\"});"}}
"#;
        let body = template
            .replace("@OLIVE@", &json_path(&parent))
            .replace("@NESTED@", &json_path(&nested));
        fs::write(&source_path, body).unwrap();
        let mut entry = bounded_entry(&source_path);
        entry.cwd = Some(baseline.clone());
        let allow = crate::source_path::SourceAllowlist::for_operator(&root, &root);
        let resolved = allow.resolve_file(&source_path).expect("resolve rollout");
        let parsed =
            parse_large_codex_signal(&entry, &resolved, &allow, None).expect("bounded parse");

        // The workdir sits inside the parent checkout, so the verdict absorbs
        // it and no frame spells it — yet it is exactly the path whose layout
        // decides that verdict.
        assert_eq!(parsed.frames.len(), 1, "{:?}", parsed.frames);
        assert_eq!(parsed.frames[0].cwd.as_deref(), Some(baseline.as_str()));
        assert!(!parsed.frames[0].scope_conflict && !parsed.frames[0].scope_unattributed);
        let nested_path = nested.to_string_lossy().into_owned();
        assert!(
            parsed.recorded_workdirs.contains(&nested_path),
            "the absorbed workdir must survive into the ledger: {:?}",
            parsed.recorded_workdirs
        );

        let current =
            |ledger: &SourceParseState| ScopeLayoutProbe::default().ledger_is_current(ledger);
        let mut ledger = SourceParseState::default();
        assert!(!current(&ledger), "an empty ledger proves no layout");
        ledger.sessions.insert(
            session_state_key("codex", "s1"),
            SessionParseRecord {
                source_path: entry.source_path.clone(),
                source_len: 1,
                source_mtime_ns: 1,
                source_physical_identity: Vec::new(),
                source_bundle_fingerprint: None,
                extract_relpath: "extracts/codex/s1.md".to_string(),
                extract_sha256: String::new(),
                raw_frames: 1,
                signal_frames: 1,
                filtered_frames: 0,
                project: entry.project.clone(),
                date: entry.date.clone(),
                cwd: entry.cwd.clone(),
                scope_conflict: false,
                scope_unattributed: false,
                session_kind: None,
                scope_environment: ScopeLayoutProbe::default()
                    .fingerprint(entry.cwd.as_deref(), &parsed.recorded_workdirs),
                scope_paths: parsed.recorded_workdirs.clone(),
                coverage: None,
                scope: None,
                utterance_projection: None,
                withheld: false,
                recency: None,
            },
        );
        assert!(current(&ledger), "an untouched layout is current");

        // A nested checkout appears under the absorbed workdir: that path is
        // now a repository of its own and the frame stops belonging to the
        // parent, with no source byte moved.
        fs::create_dir_all(nested.join(".git")).unwrap();
        assert!(
            !current(&ledger),
            "a new nested checkout must refuse the `unchanged` short-circuit"
        );
        fs::remove_dir_all(nested.join(".git")).unwrap();
        assert!(current(&ledger), "the same layout is the same identity");

        // `.gitmodules` decides whether a vanished path is its own
        // repository, so its CONTENT is part of the layout.
        fs::write(
            parent.join(".gitmodules"),
            "[submodule \"orchard-bus\"]\n\tpath = vendor/orchard-bus\n",
        )
        .unwrap();
        assert!(!current(&ledger), "a submodule declaration is a change");

        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod continuity_clock_contract {
    use super::*;
    #[test]
    fn continuity_contract_large_codex_missing_record_time_is_unknown() {
        let root = std::env::temp_dir().join(format!(
            "aicx-large-codex-clock-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        fs::create_dir_all(&root).unwrap();
        let path = root.join("session.jsonl");
        fs::write(&path, format!("{}\n", serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Decision: retain undated audio policy."}]}}))).unwrap();
        let entry: CatalogEntry = serde_json::from_value(serde_json::json!({"schema":crate::catalog::CATALOG_SCHEMA,"session_id":"11111111-2222-3333-4444-555555555555","agent":"codex","project":"Loctree/aicx","cwd":"/fixtures/Loctree/aicx","source_path":path})).unwrap();
        let allow = crate::source_path::SourceAllowlist::from_roots([root.clone()]);
        let (parsed, coverage) =
            parse_large_codex_signal_checked(&entry, &path, &allow, None).unwrap();
        assert_eq!(parsed.frames.len(), 1);
        assert_eq!(coverage, ConversationCoverage::Uncacheable);
        assert_eq!(
            parsed.frames[0].timestamp_source.as_deref(),
            Some("unknown")
        );
        assert_eq!(parsed.frames[0].timestamp, chrono::DateTime::UNIX_EPOCH);
        fs::remove_dir_all(root).unwrap();
    }
}

/// Index-lane accounting for sessions `.aicxignore` filters (issue #88, C).
#[cfg(test)]
mod aicxignore_index_lane {
    use super::*;

    struct Fixture {
        root: PathBuf,
        ignore: crate::legacy_archive::RepoPathIgnoreMatcher,
        allow: crate::source_path::SourceAllowlist,
        entry: CatalogEntry,
    }

    impl Fixture {
        /// An AICX home hiding `/repo/private`, and one cataloged claude
        /// session whose source lives under it, started on `2026-06-30` in
        /// `/repo/public`.
        fn new(label: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "aicx-ignore-lane-{label}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            ));
            let _ = fs::remove_dir_all(&root);
            fs::create_dir_all(root.join("sources")).unwrap();
            fs::write(
                root.join(crate::legacy_archive::AICX_IGNORE_FILENAME),
                "/repo/private\n",
            )
            .unwrap();
            let source = root.join("sources/session.jsonl");
            fs::write(&source, "{\"type\":\"user\",\"text\":\"recorded\"}\n").unwrap();
            // The production readers expand `~` against the operator's home.
            let user_home = crate::os_user_home().unwrap_or_else(|| root.clone());
            let ignore = crate::legacy_archive::load_repo_path_ignore(&root, &user_home).unwrap();
            let allow = crate::source_path::SourceAllowlist::for_operator(&user_home, &root);
            let entry = CatalogEntry {
                schema: crate::catalog::CATALOG_SCHEMA.to_string(),
                session_id: "session".to_string(),
                agent: "claude".to_string(),
                project: Some("vetcoders/public".to_string()),
                date: Some("2026-06-30".to_string()),
                cwd: Some("/repo/public".to_string()),
                source_path: source.display().to_string(),
                source_len: None,
                source_mtime_ns: None,
                source_bundle_fingerprint: None,
                title: None,
                machine: None,
                logical_session_id: None,
                session_kind: None,
            };
            Self {
                root,
                ignore,
                allow,
                entry,
            }
        }

        fn frame(&self, at: &str, cwd: &str, message: &str) -> TimelineEntry {
            TimelineEntry {
                timestamp: chrono::DateTime::parse_from_rfc3339(at)
                    .unwrap()
                    .with_timezone(&chrono::Utc),
                agent: "claude".to_string(),
                session_id: "session".to_string(),
                role: "user".to_string(),
                message: message.to_string(),
                frame_class: None,
                lineage_origin: None,
                frame_kind: Some(FrameKind::UserMsg),
                branch: None,
                cwd: Some(cwd.to_string()),
                scope_conflict: false,
                scope_unattributed: false,
                scope_workdirs: Vec::new(),
                session_kind: None,
                timestamp_source: Some("record".to_string()),
                source_path: None,
                source_sha256: None,
                source_line_span: None,
                utterance_provenance: None,
            }
        }

        fn index(&self, frames: Vec<TimelineEntry>) -> IndexedSession {
            let mut recorded_workdirs: Vec<String> = frames
                .iter()
                .filter_map(|frame| frame.cwd.clone())
                .collect();
            recorded_workdirs.sort();
            recorded_workdirs.dedup();
            let parsed = ParsedCatalogSource {
                frames,
                distill: None,
                recorded_workdirs,
                scope_windows_closed: true,
            };
            index_parsed_session(
                &self.root,
                &self.entry,
                (
                    Path::new(&self.entry.source_path),
                    resolve_entry_fingerprint(&self.entry, Path::new(&self.entry.source_path)),
                ),
                (parsed, ConversationCoverage::CompleteVisible),
                &self.ignore,
                true,
                &mut ScopeLayoutProbe::default(),
            )
            .unwrap()
        }

        /// A ledger holding `record`, written where the index writes it.
        fn ledger(&self, record: SessionParseRecord) -> SourceParseState {
            let state = SourceParseState {
                schema: PARSE_STATE_SCHEMA.to_string(),
                signal_filter_version: SIGNAL_FILTER_VERSION.to_string(),
                repo_path_ignore_fingerprint: self.ignore.fingerprint(),
                sessions: BTreeMap::from([(self.key(), record)]),
            };
            let path = parse_state_path(&self.root);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, serde_json::to_vec(&state).unwrap()).unwrap();
            state
        }

        fn key(&self) -> String {
            session_state_key(&self.entry.agent, &self.entry.session_id)
        }

        fn reuse(&self, state: &SourceParseState) -> Option<aicx_retrieve::ChunkRef> {
            try_reuse_cached_extract(
                &self.root,
                &self.entry,
                state,
                &self.key(),
                &self.allow,
                &self.ignore.fingerprint(),
                &mut ScopeLayoutProbe::default(),
            )
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// Finding: a session `.aicxignore` emptied left the indexer through the
    /// `frames.is_empty()` branch with the hidden scopes it had just counted:
    /// no chunk and no ledger row. The census reported the session while the
    /// index lane kept no trace of it, search coverage counted it as never
    /// indexed, and every build parsed it again.
    #[test]
    fn a_session_aicxignore_emptied_keeps_its_place_in_the_ledger() {
        let fixture = Fixture::new("emptied");
        let indexed = fixture.index(vec![
            fixture.frame("2026-07-01T10:00:00Z", "/repo/private", "first hidden"),
            fixture.frame("2026-07-02T10:00:00Z", "/repo/private", "second hidden"),
        ]);
        assert!(indexed.chunk.is_none(), "nothing hidden is published");
        assert_eq!(
            (
                indexed.raw_frames,
                indexed.signal_frames,
                indexed.filtered_frames
            ),
            (2, 0, 2)
        );
        let record = indexed
            .record
            .expect("the withheld session is accounted for");
        assert!(record.withheld);
        assert!(record.extract_relpath.is_empty() && record.extract_sha256.is_empty());
        assert!(record.scope_conflict, "a hidden scope is a mixed scope");
        let scope = record.scope.as_ref().expect("the scope travels");
        assert_eq!(scope.hidden_scopes, 1);
        assert!(
            scope.cwds.is_empty(),
            "a hidden path is counted, never named"
        );
        // The marker settles like any other row, so it neither forces a
        // rebuild forever nor stands in for a chunk.
        assert!(maintenance_record_settled(&record) && maintenance_record_reusable(&record));

        let state = fixture.ledger(record);
        assert!(
            fixture.reuse(&state).is_none(),
            "a withheld session publishes nothing"
        );
        let reused = reusable_record(
            &fixture.entry,
            &state,
            &fixture.key(),
            &fixture.allow,
            &fixture.ignore.fingerprint(),
            &mut ScopeLayoutProbe::default(),
        )
        .expect("an unchanged source reuses its marker instead of parsing again");
        assert!(reused.withheld);
        // Coverage names it withheld, not unindexed.
        assert_eq!(
            withheld_sessions(&fixture.root, [&fixture.entry]).unwrap(),
            HashSet::from([fixture.key()])
        );
        // New bytes are not withheld until a build reads them.
        fs::write(
            &fixture.entry.source_path,
            "{\"type\":\"user\",\"text\":\"recorded\"}\n{\"type\":\"user\",\"text\":\"more\"}\n",
        )
        .unwrap();
        assert!(
            withheld_sessions(&fixture.root, [&fixture.entry])
                .unwrap()
                .is_empty()
        );
    }

    /// A session with no signal at all, and nothing hidden, stays untraced.
    #[test]
    fn a_session_without_signal_or_hidden_scope_leaves_no_trace() {
        let fixture = Fixture::new("silent");
        let mut tool = fixture.frame("2026-07-01T10:00:00Z", "/repo/public", "ls");
        tool.role = "tool".to_string();
        tool.frame_kind = Some(FrameKind::ToolCall);
        let indexed = fixture.index(vec![tool]);
        assert!(indexed.chunk.is_none() && indexed.record.is_none());
    }

    /// Finding: a partially filtered session was dated by its last
    /// SURVIVING frame. When `.aicxignore` hid the recent frames, a reader
    /// that cuts chunks by date dropped the chunk before it read the
    /// `scope_conflict` flag the hidden frames had raised. A flagged chunk is
    /// dated by the session's own recency, on parse and on reuse alike.
    #[test]
    fn a_flagged_chunk_is_dated_by_the_frames_aicxignore_hid() {
        let fixture = Fixture::new("recency");
        let frames = || {
            vec![
                fixture.frame("2026-07-01T10:00:00Z", "/repo/public", "visible plan"),
                fixture.frame("2026-07-09T10:00:00Z", "/repo/private", "hidden follow-up"),
            ]
        };
        let indexed = fixture.index(frames());
        let chunk = indexed.chunk.expect("the visible frame is published");
        assert!(!chunk.text.contains("hidden follow-up"));
        assert_eq!(chunk.metadata["scope_conflict"], true);
        assert_eq!(chunk.metadata["date"], "2026-07-09");
        let record = indexed.record.expect("published sessions keep a row");
        assert_eq!(record.recency.as_deref(), Some("2026-07-09"));
        assert!(!record.withheld);

        // Reuse re-stamps the same date, not the catalog's session start.
        let extract = fixture.root.join(&record.extract_relpath);
        fs::create_dir_all(extract.parent().unwrap()).unwrap();
        fs::write(&extract, &chunk.text).unwrap();
        let state = fixture.ledger(record.clone());
        let reused = fixture.reuse(&state).expect("an unchanged source reuses");
        assert_eq!(reused.metadata["date"], "2026-07-09");
        assert_eq!(reused.metadata["scope_conflict"], true);

        // A flagged row written before `recency` existed cannot date its
        // chunk, so it is parsed once more instead of re-dated by the
        // session's start, and it does not let the build short-circuit.
        let mut legacy = record;
        legacy.recency = None;
        assert!(!maintenance_record_settled(&legacy) && !maintenance_record_reusable(&legacy));
        assert!(fixture.reuse(&fixture.ledger(legacy)).is_none());
    }

    /// An unflagged chunk is still dated by what it shows.
    #[test]
    fn an_unflagged_chunk_keeps_the_date_of_its_last_frame() {
        let fixture = Fixture::new("unflagged");
        let indexed = fixture.index(vec![
            fixture.frame("2026-07-01T10:00:00Z", "/repo/public", "first"),
            fixture.frame("2026-07-03T10:00:00Z", "/repo/public/api", "second"),
        ]);
        let chunk = indexed.chunk.expect("published");
        assert_eq!(chunk.metadata["scope_conflict"], false);
        assert_eq!(chunk.metadata["date"], "2026-07-03");
        assert_eq!(
            chunk_date(false, Some("2026-07-09"), Some("2026-07-03"), None),
            "2026-07-03"
        );
        assert_eq!(
            chunk_date(true, None, Some("2026-07-03"), Some("2026-06-30")),
            "2026-07-03"
        );
    }
}
