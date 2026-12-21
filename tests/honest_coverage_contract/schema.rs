//! Single centralized JSON/text contract helper for honest-coverage assertions.
//!
//! Integrator note: every proposed additive JSON key name in this test suite
//! is defined in ONE place below. If the parallel implementation adopts
//! different field names or nesting under `coverage`, update ONLY this module
//! to align all contract tests at once.
//!
//! Proposed additive schema under top-level `"coverage"` (present on BOTH
//! CLI `aicx search --json` and MCP `aicx_search`; existing keys
//! `scanned_sessions`, `total_sessions`, `skipped` remain untouched):
//!
//! ```json
//! {
//!   "coverage": {
//!     "scanned_sessions": 2,
//!     "total_sessions": 3,
//!     "skipped": { "claude_unindexed": 1 },
//!     "status": "complete" | "incomplete",
//!     "skipped_sources": {
//!       "count": 1,
//!       "reasons": { "parse_failed": 1 }
//!     },
//!     "partial_reads": {
//!       "count": 1,
//!       "skipped_records": 1,
//!       "reasons": { "malformed_record": 1 }
//!     },
//!     "truncations": {
//!       "count": 1,
//!       "reasons": { "extract_truncated": 1 }
//!     },
//!     "candidate_pool": {
//!       "bounded": true,
//!       "examined": 80,
//!       "cap": 80,
//!       "reason": "candidate_pool_capped"
//!     },
//!     "result_limit": {
//!       "limit": 2,
//!       "applied": true,
//!       "available": 5
//!     }
//!   }
//! }
//! ```

use serde_json::Value;
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// Single source of truth for proposed additive JSON field names
// ---------------------------------------------------------------------------

pub const KEY_COVERAGE: &str = "coverage";
pub const KEY_STATUS: &str = "status";
pub const STATUS_COMPLETE: &str = "complete";

pub const KEY_SKIPPED_SOURCES: &str = "skipped_sources";
pub const KEY_PARTIAL_READS: &str = "partial_reads";
pub const KEY_TRUNCATIONS: &str = "truncations";
pub const KEY_CANDIDATE_POOL: &str = "candidate_pool";
pub const KEY_RESULT_LIMIT: &str = "result_limit";

pub const KEY_COUNT: &str = "count";
pub const KEY_REASONS: &str = "reasons";
pub const KEY_SKIPPED_RECORDS: &str = "skipped_records";
pub const KEY_BOUNDED: &str = "bounded";
pub const KEY_EXAMINED: &str = "examined";
pub const KEY_CAP: &str = "cap";
pub const KEY_REASON: &str = "reason";
pub const KEY_LIMIT: &str = "limit";
pub const KEY_APPLIED: &str = "applied";
pub const KEY_AVAILABLE: &str = "available";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasonCounter {
    pub count: u64,
    pub reasons: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartialReadSummary {
    pub count: u64,
    pub skipped_records: u64,
    pub reasons: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidatePoolSummary {
    pub bounded: bool,
    pub examined: u64,
    pub cap: Option<u64>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultLimitSummary {
    pub limit: u64,
    pub applied: bool,
    pub available: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageView {
    pub status: String,
    pub skipped_sources: ReasonCounter,
    pub partial_reads: PartialReadSummary,
    pub truncations: ReasonCounter,
    pub candidate_pool: CandidatePoolSummary,
    pub result_limit: ResultLimitSummary,
}

impl CoverageView {
    /// Parse the proposed additive honest-coverage contract from either a CLI
    /// `aicx search --json` payload or an MCP `aicx_search` JSON payload.
    pub fn parse(payload: &Value, surface: &str) -> Result<Self, String> {
        let coverage = payload.get(KEY_COVERAGE).ok_or_else(|| {
            format!("{surface}: missing top-level `{KEY_COVERAGE}` object in payload: {payload}")
        })?;
        let status = coverage
            .get(KEY_STATUS)
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!("{surface}: missing string `{KEY_COVERAGE}.{KEY_STATUS}` in {coverage}")
            })?
            .to_string();

        let skipped_sources = parse_reason_counter(coverage, KEY_SKIPPED_SOURCES, surface)?;
        let partial_reads = parse_partial_reads(coverage, surface)?;
        let truncations = parse_reason_counter(coverage, KEY_TRUNCATIONS, surface)?;
        let candidate_pool = parse_candidate_pool(coverage, surface)?;
        let result_limit = parse_result_limit(coverage, surface)?;

        Ok(Self {
            status,
            skipped_sources,
            partial_reads,
            truncations,
            candidate_pool,
            result_limit,
        })
    }

    pub fn is_complete(&self) -> bool {
        self.status == STATUS_COMPLETE
    }
}

fn parse_reasons_map(
    parent: &Value,
    path: &str,
    surface: &str,
) -> Result<BTreeMap<String, u64>, String> {
    let map = parent
        .get(KEY_REASONS)
        .and_then(Value::as_object)
        .ok_or_else(|| format!("{surface}: missing object `{path}.{KEY_REASONS}` in {parent}"))?;
    let mut out = BTreeMap::new();
    for (reason, value) in map {
        let count = value.as_u64().ok_or_else(|| {
            format!("{surface}: `{path}.{KEY_REASONS}.{reason}` must be u64, got {value}")
        })?;
        out.insert(reason.clone(), count);
    }
    Ok(out)
}

fn parse_reason_counter(
    coverage: &Value,
    key: &str,
    surface: &str,
) -> Result<ReasonCounter, String> {
    let path = format!("{KEY_COVERAGE}.{key}");
    let node = coverage
        .get(key)
        .ok_or_else(|| format!("{surface}: missing `{path}` in {coverage}"))?;
    let count = node
        .get(KEY_COUNT)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{surface}: missing u64 `{path}.{KEY_COUNT}` in {node}"))?;
    let reasons = parse_reasons_map(node, &path, surface)?;
    Ok(ReasonCounter { count, reasons })
}

fn parse_partial_reads(coverage: &Value, surface: &str) -> Result<PartialReadSummary, String> {
    let path = format!("{KEY_COVERAGE}.{KEY_PARTIAL_READS}");
    let node = coverage
        .get(KEY_PARTIAL_READS)
        .ok_or_else(|| format!("{surface}: missing `{path}` in {coverage}"))?;
    let count = node
        .get(KEY_COUNT)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{surface}: missing u64 `{path}.{KEY_COUNT}` in {node}"))?;
    let skipped_records = node
        .get(KEY_SKIPPED_RECORDS)
        .and_then(Value::as_u64)
        .ok_or_else(|| {
            format!("{surface}: missing u64 `{path}.{KEY_SKIPPED_RECORDS}` in {node}")
        })?;
    let reasons = parse_reasons_map(node, &path, surface)?;
    Ok(PartialReadSummary {
        count,
        skipped_records,
        reasons,
    })
}

fn parse_candidate_pool(coverage: &Value, surface: &str) -> Result<CandidatePoolSummary, String> {
    let path = format!("{KEY_COVERAGE}.{KEY_CANDIDATE_POOL}");
    let node = coverage
        .get(KEY_CANDIDATE_POOL)
        .ok_or_else(|| format!("{surface}: missing `{path}` in {coverage}"))?;
    let bounded = node
        .get(KEY_BOUNDED)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{surface}: missing bool `{path}.{KEY_BOUNDED}` in {node}"))?;
    let examined = node
        .get(KEY_EXAMINED)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{surface}: missing u64 `{path}.{KEY_EXAMINED}` in {node}"))?;
    let cap = node.get(KEY_CAP).and_then(Value::as_u64);
    let reason = node
        .get(KEY_REASON)
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(CandidatePoolSummary {
        bounded,
        examined,
        cap,
        reason,
    })
}

fn parse_result_limit(coverage: &Value, surface: &str) -> Result<ResultLimitSummary, String> {
    let path = format!("{KEY_COVERAGE}.{KEY_RESULT_LIMIT}");
    let node = coverage
        .get(KEY_RESULT_LIMIT)
        .ok_or_else(|| format!("{surface}: missing `{path}` in {coverage}"))?;
    let limit = node
        .get(KEY_LIMIT)
        .and_then(Value::as_u64)
        .ok_or_else(|| format!("{surface}: missing u64 `{path}.{KEY_LIMIT}` in {node}"))?;
    let applied = node
        .get(KEY_APPLIED)
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("{surface}: missing bool `{path}.{KEY_APPLIED}` in {node}"))?;
    let available = node.get(KEY_AVAILABLE).and_then(Value::as_u64);
    Ok(ResultLimitSummary {
        limit,
        applied,
        available,
    })
}

/// Assert that `payload` (both raw JSON string and parsed `coverage` object)
/// never leaks any private session content canary.
pub fn assert_no_content_leak(raw_surface: &str, canary: &str, surface: &str) {
    assert!(
        !raw_surface.contains(canary),
        "{surface}: session content canary `{canary}` leaked into coverage/error output:\n{raw_surface}"
    );
}

/// Parsed view of `aicx utterances` CLI output so utterances assertions also
/// live behind one helper.
#[derive(Debug, Clone)]
pub struct UtterancesView {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl UtterancesView {
    pub fn from_output(exit_code: Option<i32>, stdout: String, stderr: String) -> Self {
        Self {
            exit_code,
            stdout,
            stderr,
        }
    }

    pub fn human_section(&self) -> &str {
        self.stdout
            .split_once("human:\n")
            .and_then(|(_, rest)| rest.split_once("machine text:\n"))
            .map(|(human, _)| human)
            .unwrap_or("")
    }

    pub fn combined_diagnostics(&self) -> String {
        let header = self
            .stdout
            .split_once("human:\n")
            .map(|(head, _)| head)
            .unwrap_or(&self.stdout);
        format!("{header}\n{}", self.stderr)
    }

    pub fn reports_omitted_for_budget(&self) -> bool {
        let diag = self.combined_diagnostics().to_ascii_lowercase();
        diag.contains("over the session byte budget") || diag.contains("omitted whole")
    }

    pub fn reports_skipped_source(&self) -> bool {
        let diag = self.combined_diagnostics().to_ascii_lowercase();
        diag.contains("could not be read")
            || diag.contains("skipped")
            || diag.contains("unreadable")
            || diag.contains("omitted")
    }

    pub fn reports_partial_read(&self) -> bool {
        let diag = self.combined_diagnostics().to_ascii_lowercase();
        diag.contains("partial")
            || diag.contains("skipped_records")
            || diag.contains("not read whole")
    }
}
