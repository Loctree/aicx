// App-only integration surface: compiled to an empty target under the slim
// `loctree-consumer` profile (`--no-default-features --features loctree-consumer`).
#![cfg(feature = "app")]

//! Honest coverage & large-session streaming contract tests
//! (Centrala 12de4b17 + f0e2eea9).
//!
//! Pins:
//! 1. Empty results in `aicx search` / `aicx utterances` / MCP `aicx_search`
//!    are distinguishable from:
//!    (a) a source skipped whole,
//!    (b) a partial read (single skipped record while keeping the rest),
//!    (c) truncated text or extract,
//!    (d) a bounded candidate pool,
//!    each with a simple reason + counter and zero session-content leakage,
//!    while a normal result `--limit` is reported separately (not content loss).
//! 2. Large sessions do not vanish at the 64 MiB full-parse threshold or the
//!    32 MiB `utterances` byte budget: streaming bounded-memory reading keeps
//!    sessions findable by exact ID and exposes markers at start, middle, and
//!    end (past the former thresholds).
//! 3. Any source still skipped or read partially is surfaced as in (1), never
//!    as a clean empty result.
//!
//! All proposed additive JSON field names live in ONE helper (`schema.rs`).
//! Large sessions are generated at runtime under isolated scratch `AICX_HOME`
//! directories and removed on drop (no >1 MiB fixtures committed).

mod fixtures;
mod metrics;
mod schema;

use fixtures::{DEFAULT_DATE, DEFAULT_PROJECT, MIB_32, MIB_64, ScratchWorkspace, THRESHOLD_DELTA};
use schema::{CoverageView, assert_no_content_leak};
use serde_json::{Value, json};

const CLAUDE_COMPLETE_SID: &str = "11111111-1111-4111-8111-111111111111";
const CODEX_COMPLETE_SID: &str = "22222222-2222-4222-8222-222222222222";
const CLAUDE_CORRUPT_SID: &str = "33333333-3333-4333-8333-333333333333";
const CLAUDE_PARTIAL_SID: &str = "44444444-4444-4444-8444-444444444444";

/// Generous upper bound for streaming child peak RSS (1 GiB) so real memory
/// blowups fail while avoiding platform variance across macOS/Linux CI.
const MAX_STREAMING_RSS_BYTES: u64 = 1024 * 1024 * 1024;

fn items_contain_session(payload: &Value, session_id: &str) -> bool {
    payload
        .get("items")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.get("session_id").and_then(Value::as_str) == Some(session_id)
                    || item.get("session").and_then(Value::as_str) == Some(session_id)
            })
        })
}

fn items_len(payload: &Value) -> usize {
    payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0)
}

fn assert_rss_bounded(out: &metrics::MeasuredOutput, label: &str) {
    eprintln!("{}", out.report_line(label));
    if let Some(rss) = out.max_rss_bytes {
        assert!(
            rss <= MAX_STREAMING_RSS_BYTES,
            "{label}: peak RSS {rss} bytes exceeded ceiling {MAX_STREAMING_RSS_BYTES} bytes"
        );
    }
}

// ===========================================================================
// 1. Additive-only baseline & honest complete-empty coverage
// ===========================================================================

#[test]
fn baseline_complete_read_preserves_existing_search_json_contract() {
    let ws = ScratchWorkspace::new("baseline-schema");
    ws.seed_static_fixture(
        "complete_claude.jsonl",
        "claude",
        CLAUDE_COMPLETE_SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
    );
    ws.seed_static_fixture(
        "complete_codex.jsonl",
        "codex",
        CODEX_COMPLETE_SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
    );
    ws.run_index_json();

    // Non-empty hit check (existing CLI & MCP JSON keys stay intact)
    let (_, cli_hit) = ws.run_search_json(&[
        "COMPLETE_CLAUDE_MARKER_1001",
        "-p",
        DEFAULT_PROJECT,
        "--limit",
        "5",
    ]);
    assert!(items_contain_session(&cli_hit, CLAUDE_COMPLETE_SID));
    assert!(cli_hit.get("results").and_then(Value::as_u64).unwrap_or(0) >= 1);
    assert!(cli_hit.get("scanned").and_then(Value::as_u64).is_some());
    assert!(cli_hit.get("oracle_status").is_some());
    assert!(cli_hit.get("index_snapshot").is_some());
    assert_eq!(cli_hit["coverage"]["scanned_sessions"], 2);
    assert_eq!(cli_hit["coverage"]["total_sessions"], 2);
    assert_eq!(cli_hit["coverage"]["skipped"], json!({}));

    let (mcp_hit, _) = ws.call_mcp_search(json!({
        "query": "COMPLETE_CLAUDE_MARKER_1001",
        "project": DEFAULT_PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert!(items_contain_session(&mcp_hit, CLAUDE_COMPLETE_SID));
    assert!(mcp_hit.get("results").and_then(Value::as_u64).unwrap_or(0) >= 1);
    assert!(mcp_hit.get("oracle_status").is_some());
    assert!(mcp_hit.get("index_snapshot").is_some());

    // Empty hit check on complete corpus
    let (_, cli_empty) = ws.run_search_json(&[
        "nonexistent_canary_token_zz9911",
        "-p",
        DEFAULT_PROJECT,
        "--limit",
        "5",
    ]);
    assert_eq!(items_len(&cli_empty), 0);
    assert_eq!(cli_empty["results"], 0);
    assert_eq!(cli_empty["coverage"]["scanned_sessions"], 2);
    assert_eq!(cli_empty["coverage"]["total_sessions"], 2);
}

#[test]
fn complete_empty_search_reports_honest_complete_coverage_in_cli_and_mcp() {
    let ws = ScratchWorkspace::new("complete-empty");
    ws.seed_static_fixture(
        "complete_claude.jsonl",
        "claude",
        CLAUDE_COMPLETE_SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
    );
    ws.seed_static_fixture(
        "complete_codex.jsonl",
        "codex",
        CODEX_COMPLETE_SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
    );
    ws.run_index_json();

    let (_, cli_json) = ws.run_search_json(&[
        "nonexistent_canary_token_zz9911",
        "-p",
        DEFAULT_PROJECT,
        "--limit",
        "5",
    ]);
    assert_eq!(items_len(&cli_json), 0);

    let (mcp_json, _) = ws.call_mcp_search(json!({
        "query": "nonexistent_canary_token_zz9911",
        "project": DEFAULT_PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_json), 0);

    for (surface, payload) in [
        ("CLI aicx search", &cli_json),
        ("MCP aicx_search", &mcp_json),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            cov.is_complete(),
            "{surface}: complete read with 0 hits must report status=complete, got {cov:?}"
        );
        assert_eq!(cov.skipped_sources.count, 0, "{surface}: {cov:?}");
        assert_eq!(cov.partial_reads.count, 0, "{surface}: {cov:?}");
        assert_eq!(cov.partial_reads.skipped_records, 0, "{surface}: {cov:?}");
        assert_eq!(cov.truncations.count, 0, "{surface}: {cov:?}");
        assert!(!cov.candidate_pool.bounded, "{surface}: {cov:?}");
        assert_eq!(cov.result_limit.limit, 5, "{surface}: {cov:?}");
        assert!(!cov.result_limit.applied, "{surface}: {cov:?}");
    }
}

// ===========================================================================
// 1(a) & 3. Whole source skipped vs clean empty (CLI, MCP, utterances, no leak)
// ===========================================================================

#[test]
fn whole_skipped_source_distinguished_from_empty_without_leaking_content() {
    const SECRET_CANARY: &str = "PRIVATE_SKIPPED_CANARY_9012";

    let ws = ScratchWorkspace::new("whole-skipped");
    ws.seed_static_fixture(
        "complete_claude.jsonl",
        "claude",
        CLAUDE_COMPLETE_SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
    );
    ws.seed_static_fixture(
        "corrupt_unparseable_claude.jsonl",
        "claude",
        CLAUDE_CORRUPT_SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
    );
    let (_, index_report) = ws.run_index_json();
    assert_eq!(
        index_report["sources_skipped"], 1,
        "corrupt fixture should be skipped whole during index: {index_report}"
    );

    // CLI JSON search for a missing token must clearly report skipped_sources >= 1
    let (cli_out, cli_json) = ws.run_search_json(&[
        "zzabsentskippedsource9901",
        "-p",
        DEFAULT_PROJECT,
        "--limit",
        "5",
    ]);
    assert_eq!(items_len(&cli_json), 0);
    assert_no_content_leak(&cli_out.stdout_str(), SECRET_CANARY, "CLI search stdout");
    assert_no_content_leak(&cli_out.stderr_str(), SECRET_CANARY, "CLI search stderr");

    // MCP search for the same query must report the same skipped_sources state
    let (mcp_json, mcp_raw) = ws.call_mcp_search(json!({
        "query": "zzabsentskippedsource9901",
        "project": DEFAULT_PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_json), 0);
    assert_no_content_leak(&mcp_raw, SECRET_CANARY, "MCP aicx_search");

    for (surface, payload) in [
        ("CLI aicx search", &cli_json),
        ("MCP aicx_search", &mcp_json),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            !cov.is_complete(),
            "{surface}: whole skipped source must NOT report complete coverage: {cov:?}"
        );
        assert!(
            cov.skipped_sources.count >= 1,
            "{surface}: expected skipped_sources.count >= 1, got {cov:?}"
        );
        assert!(
            !cov.skipped_sources.reasons.is_empty(),
            "{surface}: skipped_sources must include a simple reason map, got {cov:?}"
        );
    }

    // Utterances must also surface the skipped source (never look like clean empty)
    let (_, utt) = ws.run_utterances(DEFAULT_PROJECT, DEFAULT_DATE, DEFAULT_DATE);
    assert_ne!(
        utt.exit_code,
        Some(0),
        "utterances with a skipped source must not report clean success:\n{}",
        utt.stdout
    );
    assert!(
        utt.reports_skipped_source(),
        "utterances must state why the source was skipped:\n{}",
        utt.combined_diagnostics()
    );
    assert_no_content_leak(&utt.stdout, SECRET_CANARY, "CLI utterances stdout");
    assert_no_content_leak(&utt.stderr, SECRET_CANARY, "CLI utterances stderr");
}

// ===========================================================================
// 1(b) & 3. Partial read (single record skipped while keeping the rest)
// ===========================================================================

#[test]
fn partial_read_malformed_record_keeps_rest_and_reports_skip_in_cli_mcp_utterances() {
    const MALFORMED_CANARY: &str = "PRIVATE_MALFORMED_RECORD_CANARY_3102";

    let ws = ScratchWorkspace::new("partial-malformed");
    ws.seed_static_fixture(
        "partial_malformed_record_claude.jsonl",
        "claude",
        CLAUDE_PARTIAL_SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
    );
    ws.run_index_json();

    // Surviving opening & closing turns MUST remain searchable
    for survivor in ["PARTIAL_SURVIVOR_OPEN_3101", "PARTIAL_SURVIVOR_CLOSE_3103"] {
        let (_, cli_hit) = ws.run_search_json(&[survivor, "-p", DEFAULT_PROJECT, "--limit", "5"]);
        assert!(
            items_contain_session(&cli_hit, CLAUDE_PARTIAL_SID),
            "surviving turn `{survivor}` must remain searchable despite 1 malformed line: {cli_hit}"
        );
    }

    // Querying for text from the skipped malformed line returns 0 hits,
    // and BOTH CLI and MCP must distinguish this from a complete empty search.
    let (cli_out, cli_empty) = ws.run_search_json(&[
        "zzabsentmalformedrecord9911",
        "-p",
        DEFAULT_PROJECT,
        "--limit",
        "5",
    ]);
    assert_eq!(items_len(&cli_empty), 0);
    assert_no_content_leak(&cli_out.stdout_str(), MALFORMED_CANARY, "CLI search stdout");
    assert_no_content_leak(&cli_out.stderr_str(), MALFORMED_CANARY, "CLI search stderr");

    let (mcp_empty, mcp_raw) = ws.call_mcp_search(json!({
        "query": "zzabsentmalformedrecord9911",
        "project": DEFAULT_PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_empty), 0);
    assert_no_content_leak(&mcp_raw, MALFORMED_CANARY, "MCP aicx_search");

    for (surface, payload) in [
        ("CLI aicx search", &cli_empty),
        ("MCP aicx_search", &mcp_empty),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            !cov.is_complete(),
            "{surface}: partial read must not report status=complete: {cov:?}"
        );
        assert_eq!(
            cov.skipped_sources.count, 0,
            "{surface}: session was partially read, not skipped whole: {cov:?}"
        );
        assert!(
            cov.partial_reads.count >= 1,
            "{surface}: expected partial_reads.count >= 1, got {cov:?}"
        );
        assert!(
            cov.partial_reads.skipped_records >= 1,
            "{surface}: expected partial_reads.skipped_records >= 1, got {cov:?}"
        );
        assert!(
            !cov.partial_reads.reasons.is_empty(),
            "{surface}: partial_reads must include a simple reason, got {cov:?}"
        );
    }

    // `aicx utterances` must preserve the surviving human turns AND report the partial read
    let (_, utt) = ws.run_utterances(DEFAULT_PROJECT, DEFAULT_DATE, DEFAULT_DATE);
    assert!(
        utt.reports_partial_read(),
        "utterances must report the partial read reason/count:\n{}",
        utt.combined_diagnostics()
    );
    let human = utt.human_section();
    assert!(
        human.contains("PARTIAL_SURVIVOR_OPEN_3101")
            && human.contains("PARTIAL_SURVIVOR_CLOSE_3103"),
        "utterances must keep surviving turns on a single-record skip instead of discarding the whole session.\nstdout:\n{}",
        utt.stdout
    );
    assert_no_content_leak(&utt.stdout, MALFORMED_CANARY, "CLI utterances stdout");
    assert_no_content_leak(&utt.stderr, MALFORMED_CANARY, "CLI utterances stderr");
}

#[test]
fn partial_read_oversized_jsonl_record_keeps_rest_and_reports_skip() {
    const SID: &str = "44444444-2222-4444-8444-444444444444";
    const HEAD_MARKER: &str = "zzoversizedhead3201";
    const OVERSIZED_CANARY: &str = "PRIVATE_OVERSIZED_REC_CANARY_3202";
    const TAIL_MARKER: &str = "zzoversizedtail3203";

    let ws = ScratchWorkspace::new("partial-oversized-record");
    ws.seed_claude_with_oversized_record(
        SID,
        DEFAULT_PROJECT,
        DEFAULT_DATE,
        HEAD_MARKER,
        OVERSIZED_CANARY,
        TAIL_MARKER,
    );
    ws.run_index_json();

    // Head and tail turns around the >8 MiB JSONL line must survive
    for marker in [HEAD_MARKER, TAIL_MARKER] {
        let (_, cli_hit) = ws.run_search_json(&[marker, "-p", DEFAULT_PROJECT, "--limit", "5"]);
        assert!(
            items_contain_session(&cli_hit, SID),
            "surviving marker `{marker}` must be indexed despite 1 oversized record: {cli_hit}"
        );
    }

    // Searching for the oversized record's content returns 0 hits and reports partial_reads
    let (cli_out, cli_empty) = ws.run_search_json(&[
        "zzabsentoversizedrecord9922",
        "-p",
        DEFAULT_PROJECT,
        "--limit",
        "5",
    ]);
    assert_eq!(items_len(&cli_empty), 0);
    assert_no_content_leak(&cli_out.stdout_str(), OVERSIZED_CANARY, "CLI search stdout");
    assert_no_content_leak(&cli_out.stderr_str(), OVERSIZED_CANARY, "CLI search stderr");

    let (mcp_empty, mcp_raw) = ws.call_mcp_search(json!({
        "query": "zzabsentoversizedrecord9922",
        "project": DEFAULT_PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_empty), 0);
    assert_no_content_leak(&mcp_raw, OVERSIZED_CANARY, "MCP aicx_search");

    for (surface, payload) in [
        ("CLI aicx search", &cli_empty),
        ("MCP aicx_search", &mcp_empty),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(!cov.is_complete(), "{surface}: {cov:?}");
        assert!(
            cov.partial_reads.count >= 1 && cov.partial_reads.skipped_records >= 1,
            "{surface}: oversized record skip must be reported under partial_reads, got {cov:?}"
        );
        assert!(
            !cov.partial_reads.reasons.is_empty(),
            "{surface}: partial_reads needs a reason, got {cov:?}"
        );
    }
}

// ===========================================================================
// 1(c). Truncated extract (> 4 MiB) & truncated message (> 256 KiB)
// ===========================================================================

#[test]
fn truncated_extract_over_4mib_distinguished_from_empty_in_cli_and_mcp() {
    const SID: &str = "55555555-1111-4555-8555-555555555555";
    const HEAD_MARKER: &str = "zzextracthead5101";
    const TAIL_MARKER: &str = "zzextracttail5102";

    let ws = ScratchWorkspace::new("truncated-extract");
    ws.seed_claude_truncated_extract(SID, DEFAULT_PROJECT, DEFAULT_DATE, HEAD_MARKER, TAIL_MARKER);
    ws.run_index_json();

    // Head marker survives before the 4 MiB extract cap
    let (_, head_hit) = ws.run_search_json(&[HEAD_MARKER, "-p", DEFAULT_PROJECT, "--limit", "5"]);
    assert!(
        items_contain_session(&head_hit, SID),
        "head marker before 4 MiB cap must be searchable: {head_hit}"
    );

    // Tail marker past 4 MiB is truncated (threshold stays at 4,194,304 chars),
    // and the empty search MUST report truncation in BOTH CLI and MCP.
    let (_, cli_empty) = ws.run_search_json(&[TAIL_MARKER, "-p", DEFAULT_PROJECT, "--limit", "5"]);
    assert_eq!(
        items_len(&cli_empty),
        0,
        "4 MiB extract cap must remain intact (only reported, not removed)"
    );

    let (mcp_empty, _) = ws.call_mcp_search(json!({
        "query": TAIL_MARKER,
        "project": DEFAULT_PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_empty), 0);

    for (surface, payload) in [
        ("CLI aicx search", &cli_empty),
        ("MCP aicx_search", &mcp_empty),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            !cov.is_complete(),
            "{surface}: truncated extract must not look like complete empty search: {cov:?}"
        );
        assert!(
            cov.truncations.count >= 1,
            "{surface}: expected truncations.count >= 1 for >4 MiB extract, got {cov:?}"
        );
        assert!(
            !cov.truncations.reasons.is_empty(),
            "{surface}: truncations must include a simple reason, got {cov:?}"
        );
    }
}

#[test]
fn truncated_message_over_256k_distinguished_from_empty_in_cli_and_mcp() {
    const SID: &str = "55555555-2222-4555-8555-555555555555";
    const HEAD_MARKER: &str = "zzmsghead5201";
    const TAIL_MARKER: &str = "zzmsgtail5202";

    let ws = ScratchWorkspace::new("truncated-message");
    ws.seed_claude_truncated_message(SID, DEFAULT_PROJECT, DEFAULT_DATE, HEAD_MARKER, TAIL_MARKER);
    ws.run_index_json();

    let (_, head_hit) = ws.run_search_json(&[HEAD_MARKER, "-p", DEFAULT_PROJECT, "--limit", "5"]);
    assert!(
        items_contain_session(&head_hit, SID),
        "head marker before 262144-char message cap must be searchable: {head_hit}"
    );

    let (_, cli_empty) = ws.run_search_json(&[TAIL_MARKER, "-p", DEFAULT_PROJECT, "--limit", "5"]);
    assert_eq!(
        items_len(&cli_empty),
        0,
        "262144-char message cap must remain intact (only reported, not removed)"
    );

    let (mcp_empty, _) = ws.call_mcp_search(json!({
        "query": TAIL_MARKER,
        "project": DEFAULT_PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_empty), 0);

    for (surface, payload) in [
        ("CLI aicx search", &cli_empty),
        ("MCP aicx_search", &mcp_empty),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(!cov.is_complete(), "{surface}: {cov:?}");
        assert!(
            cov.truncations.count >= 1,
            "{surface}: expected truncations.count >= 1 for >256 KiB message, got {cov:?}"
        );
        assert!(
            !cov.truncations.reasons.is_empty(),
            "{surface}: truncations must include a simple reason, got {cov:?}"
        );
    }
}

// ===========================================================================
// 1(d) & Normal result limit (separate from content loss)
// ===========================================================================

#[test]
fn bounded_candidate_pool_distinguished_from_empty_in_cli_and_mcp() {
    const PROJECT: &str = "loctree/honest-pool";
    let ws = ScratchWorkspace::new("candidate-pool");

    // 95 older sessions with high BM25 term density saturate the project-scoped
    // lexical candidate window (80) ahead of 5 newer sessions matching `--since`.
    for i in 0..95u32 {
        let sid = format!("66660000-0000-4666-8666-{i:012}");
        ws.seed_claude_session(
            &sid,
            PROJECT,
            "2026-10-01",
            "quartzpool quartzpool quartzpool quartzpool quartzpool quartzpool older batch",
            "quartzpool quartzpool quartzpool older response",
        );
    }
    for i in 0..5u32 {
        let sid = format!("6666ffff-0000-4666-8666-{i:012}");
        ws.seed_claude_session(
            &sid,
            PROJECT,
            "2026-10-15",
            "single mention of quartzpool inside newer window",
            "newer window answer without extra repetition",
        );
    }
    ws.run_index_json();

    let (_, cli_json) = ws.run_search_json(&[
        "quartzpool",
        "-p",
        PROJECT,
        "--since",
        "2026-10-10",
        "--limit",
        "5",
    ]);
    assert_eq!(
        items_len(&cli_json),
        0,
        "fixture is designed to exhaust the 80-candidate lexical window before post-filter: {cli_json}"
    );

    let (mcp_json, _) = ws.call_mcp_search(json!({
        "query": "quartzpool",
        "project": PROJECT,
        "since": "2026-10-10",
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_json), 0);

    for (surface, payload) in [
        ("CLI aicx search", &cli_json),
        ("MCP aicx_search", &mcp_json),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            !cov.is_complete(),
            "{surface}: bounded candidate pool with 0 surviving hits must not report complete: {cov:?}"
        );
        assert!(
            cov.candidate_pool.bounded,
            "{surface}: expected candidate_pool.bounded == true, got {cov:?}"
        );
        assert!(
            cov.candidate_pool.examined >= 80,
            "{surface}: expected examined >= 80, got {cov:?}"
        );
        assert!(
            cov.candidate_pool
                .reason
                .as_deref()
                .is_some_and(|r| !r.is_empty()),
            "{surface}: bounded candidate pool must provide a simple reason, got {cov:?}"
        );
        assert_eq!(cov.skipped_sources.count, 0, "{surface}: {cov:?}");
        assert_eq!(cov.partial_reads.count, 0, "{surface}: {cov:?}");
        assert_eq!(cov.truncations.count, 0, "{surface}: {cov:?}");
    }
}

#[test]
fn normal_result_limit_reported_separately_and_not_content_loss() {
    const PROJECT: &str = "loctree/honest-limit";
    let ws = ScratchWorkspace::new("result-limit");

    for i in 1..=5u32 {
        let sid = format!("77770000-0000-4777-8777-{i:012}");
        ws.seed_claude_session(
            &sid,
            PROJECT,
            DEFAULT_DATE,
            &format!("Session {i} mentions limitcanary_token_777 cleanly."),
            "Clean reply for display limit separation test.",
        );
    }
    ws.run_index_json();

    let (_, cli_json) =
        ws.run_search_json(&["limitcanary_token_777", "-p", PROJECT, "--limit", "2"]);
    assert_eq!(items_len(&cli_json), 2);

    let (mcp_json, _) = ws.call_mcp_search(json!({
        "query": "limitcanary_token_777",
        "project": PROJECT,
        "hours": 0,
        "limit": 2,
        "deep": false
    }));
    assert_eq!(items_len(&mcp_json), 2);

    for (surface, payload) in [
        ("CLI aicx search", &cli_json),
        ("MCP aicx_search", &mcp_json),
    ] {
        let cov = CoverageView::parse(payload, surface).unwrap_or_else(|err| panic!("{err}"));
        assert!(
            cov.is_complete(),
            "{surface}: normal --limit truncation is NOT content loss (status must stay complete): {cov:?}"
        );
        assert!(!cov.candidate_pool.bounded, "{surface}: {cov:?}");
        assert_eq!(cov.skipped_sources.count, 0, "{surface}: {cov:?}");
        assert_eq!(cov.partial_reads.count, 0, "{surface}: {cov:?}");
        assert_eq!(cov.truncations.count, 0, "{surface}: {cov:?}");
        assert_eq!(cov.result_limit.limit, 2, "{surface}: {cov:?}");
        assert!(
            cov.result_limit.applied,
            "{surface}: 5 matches capped to --limit 2 must report result_limit.applied == true: {cov:?}"
        );
        if let Some(available) = cov.result_limit.available {
            assert!(
                available >= 5,
                "{surface}: expected available >= 5, got {available}"
            );
        }
    }
}

// ===========================================================================
// 2. Threshold proofs: 32 MiB (just below, exact, just above)
// ===========================================================================

#[test]
fn threshold_32mib_below_and_exact_sessions_survive_utterances_and_search() {
    const PROJECT: &str = "loctree/honest-32m-baseline";
    let cases = [
        (
            "32mib_minus_4k",
            "32000001-1111-4320-8320-000000000001",
            MIB_32 - THRESHOLD_DELTA,
            ("zz32belowbegin01", "zz32belowmid02", "zz32belowend03"),
        ),
        (
            "32mib_exact",
            "32000002-1111-4320-8320-000000000002",
            MIB_32,
            ("zz32exactbegin01", "zz32exactmid02", "zz32exactend03"),
        ),
    ];

    for (label, sid, bytes, markers) in cases {
        let ws = ScratchWorkspace::new(label);
        ws.seed_exact_size_claude_session(sid, PROJECT, DEFAULT_DATE, bytes, markers);

        let (idx_out, idx_json) = ws.run_index_json();
        assert_rss_bounded(&idx_out, &format!("index {label} ({bytes}B)"));
        assert_eq!(idx_json["sources_skipped"], 0, "{label}: {idx_json}");

        let (utt_out, utt) = ws.run_utterances(PROJECT, DEFAULT_DATE, DEFAULT_DATE);
        assert_rss_bounded(&utt_out, &format!("utterances {label} ({bytes}B)"));
        assert_eq!(
            utt.exit_code,
            Some(0),
            "{label}: utterances must complete cleanly at <=32 MiB\nstdout:\n{}\nstderr:\n{}",
            utt.stdout,
            utt.stderr
        );
        let human = utt.human_section();
        for marker in [markers.0, markers.1, markers.2] {
            assert!(
                human.contains(marker),
                "{label}: utterances missing marker `{marker}`"
            );
        }

        // Exact ID + end marker findable via CLI & MCP
        let (_, cli_id) = ws.run_search_json(&[sid, "-p", PROJECT, "--limit", "5"]);
        assert!(
            items_contain_session(&cli_id, sid),
            "{label}: CLI search must find session by exact ID `{sid}`: {cli_id}"
        );
        let (mcp_id, _) = ws.call_mcp_search(json!({
            "query": sid,
            "project": PROJECT,
            "hours": 0,
            "limit": 5,
            "deep": false
        }));
        assert!(
            items_contain_session(&mcp_id, sid),
            "{label}: MCP search must find session by exact ID `{sid}`: {mcp_id}"
        );
        let (_, cli_end) = ws.run_search_json(&[markers.2, "-p", PROJECT, "--limit", "5"]);
        assert!(
            items_contain_session(&cli_end, sid),
            "{label}: CLI search must find END marker `{}`: {cli_end}",
            markers.2
        );
    }
}

#[test]
fn threshold_32mib_above_claude_and_codex_survive_utterances_without_omission() {
    const PROJECT: &str = "loctree/honest-32m-above";
    let target_bytes = MIB_32 + THRESHOLD_DELTA;

    let claude_sid = "32000003-1111-4320-8320-000000000003";
    let claude_markers = (
        "zz32aboveclaudebegin01",
        "zz32aboveclaudemid02",
        "zz32aboveclaudeend03",
    );
    let codex_sid = "32000004-1111-4320-8320-000000000004";
    let codex_markers = (
        "zz32abovecodexbegin01",
        "zz32abovecodexmid02",
        "zz32abovecodexend03",
    );

    let ws = ScratchWorkspace::new("32mib-above");
    ws.seed_exact_size_claude_session(
        claude_sid,
        PROJECT,
        DEFAULT_DATE,
        target_bytes,
        claude_markers,
    );
    ws.seed_exact_size_codex_session(
        codex_sid,
        PROJECT,
        DEFAULT_DATE,
        target_bytes,
        codex_markers,
    );

    let (idx_out, idx_json) = ws.run_index_json();
    assert_rss_bounded(&idx_out, "index 32mib_plus_4k (claude+codex)");
    assert_eq!(idx_json["sources_skipped"], 0, "{idx_json}");

    // Point 2: 32 MiB utterances budget must NOT omit the whole session;
    // streaming read must surface BEGIN, MIDDLE, and END markers past 32 MiB.
    let (utt_out, utt) = ws.run_utterances(PROJECT, DEFAULT_DATE, DEFAULT_DATE);
    assert_rss_bounded(&utt_out, "utterances 32mib_plus_4k (claude+codex)");
    assert!(
        !utt.reports_omitted_for_budget(),
        "utterances must stream >32 MiB sessions instead of omitting them whole:\n{}",
        utt.combined_diagnostics()
    );
    assert_eq!(
        utt.exit_code,
        Some(0),
        "utterances should settle cleanly for valid >32 MiB sessions\nstdout:\n{}\nstderr:\n{}",
        utt.stdout,
        utt.stderr
    );
    let human = utt.human_section();
    for marker in [
        claude_markers.0,
        claude_markers.1,
        claude_markers.2,
        codex_markers.0,
        codex_markers.1,
        codex_markers.2,
    ] {
        assert!(
            human.contains(marker),
            "utterances missing >32 MiB marker `{marker}`"
        );
    }

    // Both sessions must also be findable by exact ID in CLI and MCP
    for sid in [claude_sid, codex_sid] {
        let (_, cli_id) = ws.run_search_json(&[sid, "-p", PROJECT, "--limit", "5"]);
        assert!(items_contain_session(&cli_id, sid));
        let (mcp_id, _) = ws.call_mcp_search(json!({
            "query": sid,
            "project": PROJECT,
            "hours": 0,
            "limit": 5,
            "deep": false
        }));
        assert!(items_contain_session(&mcp_id, sid));
    }
}

// ===========================================================================
// 2. Threshold proofs: 64 MiB (just below, exact, just above)
// ===========================================================================

#[test]
fn threshold_64mib_below_and_exact_claude_survive_search_and_exact_id() {
    const PROJECT: &str = "loctree/honest-64m-baseline";
    let cases = [
        (
            "64mib_minus_4k",
            "64000001-1111-4640-8640-000000000001",
            MIB_64 - THRESHOLD_DELTA,
            ("zz64belowbegin01", "zz64belowmid02", "zz64belowend03"),
        ),
        (
            "64mib_exact",
            "64000002-1111-4640-8640-000000000002",
            MIB_64,
            ("zz64exactbegin01", "zz64exactmid02", "zz64exactend03"),
        ),
    ];

    for (label, sid, bytes, markers) in cases {
        let ws = ScratchWorkspace::new(label);
        ws.seed_exact_size_claude_session(sid, PROJECT, DEFAULT_DATE, bytes, markers);

        let (idx_out, idx_json) = ws.run_index_json();
        assert_rss_bounded(&idx_out, &format!("index {label} ({bytes}B)"));
        assert_eq!(idx_json["sources_skipped"], 0, "{label}: {idx_json}");

        let (cli_id_out, cli_id) = ws.run_search_json(&[sid, "-p", PROJECT, "--limit", "5"]);
        assert_rss_bounded(&cli_id_out, &format!("search_id {label}"));
        assert!(
            items_contain_session(&cli_id, sid),
            "{label}: CLI search must find session by exact ID `{sid}`: {cli_id}"
        );

        let (mcp_id, _) = ws.call_mcp_search(json!({
            "query": sid,
            "project": PROJECT,
            "hours": 0,
            "limit": 5,
            "deep": false
        }));
        assert!(
            items_contain_session(&mcp_id, sid),
            "{label}: MCP search must find session by exact ID `{sid}`: {mcp_id}"
        );

        for marker in [markers.0, markers.1, markers.2] {
            let (_, cli_m) = ws.run_search_json(&[marker, "-p", PROJECT, "--limit", "5"]);
            assert!(
                items_contain_session(&cli_m, sid),
                "{label}: CLI search missing marker `{marker}`: {cli_m}"
            );
        }
    }
}

#[test]
fn threshold_64mib_above_claude_streams_instead_of_disappearing() {
    const PROJECT: &str = "loctree/honest-64m-above-claude";
    const SIBLING_SID: &str = "64000000-0000-4640-8640-000000000000";
    const LARGE_SID: &str = "64000003-1111-4640-8640-000000000003";
    let target_bytes = MIB_64 + THRESHOLD_DELTA;
    let markers = (
        "zz64aboveclaudebegin01",
        "zz64aboveclaudemid02",
        "zz64aboveclaudeend03",
    );

    let ws = ScratchWorkspace::new("64mib-above-claude");
    // Pair with one tiny sibling so `aicx index` publishes CURRENT even on
    // `main` where >64 MiB Claude is skipped, reproducing silent disappearance.
    ws.seed_claude_session(
        SIBLING_SID,
        PROJECT,
        DEFAULT_DATE,
        "Healthy sibling session for 64 MiB threshold test.",
        "Healthy sibling reply.",
    );
    ws.seed_exact_size_claude_session(LARGE_SID, PROJECT, DEFAULT_DATE, target_bytes, markers);

    let (idx_out, idx_json) = ws.run_index_json();
    assert_rss_bounded(&idx_out, "index 64mib_plus_4k claude");
    assert_eq!(
        idx_json["sources_skipped"], 0,
        "Claude session at 64 MiB + 4 KiB ({target_bytes}B) must stream instead of being skipped: {idx_json}"
    );

    // Exact session ID lookup in CLI & MCP
    let (cli_id_out, cli_id) = ws.run_search_json(&[LARGE_SID, "-p", PROJECT, "--limit", "5"]);
    assert_rss_bounded(&cli_id_out, "search_id 64mib_plus_4k claude");
    assert!(
        items_contain_session(&cli_id, LARGE_SID),
        "CLI search must find >64 MiB Claude session by exact ID `{LARGE_SID}`: {cli_id}"
    );
    let (mcp_id, _) = ws.call_mcp_search(json!({
        "query": LARGE_SID,
        "project": PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert!(
        items_contain_session(&mcp_id, LARGE_SID),
        "MCP search must find >64 MiB Claude session by exact ID `{LARGE_SID}`: {mcp_id}"
    );

    // All three markers (including END past 64 MiB) must be searchable in CLI & MCP
    for marker in [markers.0, markers.1, markers.2] {
        let (_, cli_m) = ws.run_search_json(&[marker, "-p", PROJECT, "--limit", "5"]);
        assert!(
            items_contain_session(&cli_m, LARGE_SID),
            "CLI search missing >64 MiB marker `{marker}`: {cli_m}"
        );
        let (mcp_m, _) = ws.call_mcp_search(json!({
            "query": marker,
            "project": PROJECT,
            "hours": 0,
            "limit": 5,
            "deep": false
        }));
        assert!(
            items_contain_session(&mcp_m, LARGE_SID),
            "MCP search missing >64 MiB marker `{marker}`: {mcp_m}"
        );
    }

    // And `aicx utterances` must also expose all 3 markers past both 32 MiB & 64 MiB
    let (utt_out, utt) = ws.run_utterances(PROJECT, DEFAULT_DATE, DEFAULT_DATE);
    assert_rss_bounded(&utt_out, "utterances 64mib_plus_4k claude");
    assert!(
        !utt.reports_omitted_for_budget(),
        "utterances must not omit >64 MiB Claude session:\n{}",
        utt.combined_diagnostics()
    );
    let human = utt.human_section();
    for marker in [markers.0, markers.1, markers.2] {
        assert!(
            human.contains(marker),
            "utterances missing >64 MiB Claude marker `{marker}`"
        );
    }
}

#[test]
fn threshold_64mib_above_codex_streams_in_search_and_utterances() {
    const PROJECT: &str = "loctree/honest-64m-above-codex";
    const LARGE_SID: &str = "64000004-1111-4640-8640-000000000004";
    let target_bytes = MIB_64 + THRESHOLD_DELTA;
    let markers = (
        "zz64abovecodexbegin01",
        "zz64abovecodexmid02",
        "zz64abovecodexend03",
    );

    let ws = ScratchWorkspace::new("64mib-above-codex");
    ws.seed_exact_size_codex_session(LARGE_SID, PROJECT, DEFAULT_DATE, target_bytes, markers);

    let (idx_out, idx_json) = ws.run_index_json();
    assert_rss_bounded(&idx_out, "index 64mib_plus_4k codex");
    assert_eq!(idx_json["sources_skipped"], 0, "{idx_json}");

    // Exact ID + BEGIN/MIDDLE/END markers via CLI & MCP
    let (cli_id_out, cli_id) = ws.run_search_json(&[LARGE_SID, "-p", PROJECT, "--limit", "5"]);
    assert_rss_bounded(&cli_id_out, "search_id 64mib_plus_4k codex");
    assert!(
        items_contain_session(&cli_id, LARGE_SID),
        "CLI search must find >64 MiB Codex session by exact ID `{LARGE_SID}`: {cli_id}"
    );
    let (mcp_id, _) = ws.call_mcp_search(json!({
        "query": LARGE_SID,
        "project": PROJECT,
        "hours": 0,
        "limit": 5,
        "deep": false
    }));
    assert!(
        items_contain_session(&mcp_id, LARGE_SID),
        "MCP search must find >64 MiB Codex session by exact ID `{LARGE_SID}`: {mcp_id}"
    );
    for marker in [markers.0, markers.1, markers.2] {
        let (_, cli_m) = ws.run_search_json(&[marker, "-p", PROJECT, "--limit", "5"]);
        assert!(
            items_contain_session(&cli_m, LARGE_SID),
            "CLI search missing >64 MiB Codex marker `{marker}`: {cli_m}"
        );
    }

    // Utterances must ALSO stream the >64 MiB Codex session (not omit it at 32 MiB!)
    let (utt_out, utt) = ws.run_utterances(PROJECT, DEFAULT_DATE, DEFAULT_DATE);
    assert_rss_bounded(&utt_out, "utterances 64mib_plus_4k codex");
    assert!(
        !utt.reports_omitted_for_budget(),
        "utterances must stream >64 MiB Codex session instead of omitting at 32 MiB:\n{}",
        utt.combined_diagnostics()
    );
    assert_eq!(
        utt.exit_code,
        Some(0),
        "utterances should complete cleanly for >64 MiB Codex session\nstdout:\n{}\nstderr:\n{}",
        utt.stdout,
        utt.stderr
    );
    let human = utt.human_section();
    for marker in [markers.0, markers.1, markers.2] {
        assert!(
            human.contains(marker),
            "utterances missing >64 MiB Codex marker `{marker}`"
        );
    }
}
