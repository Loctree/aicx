//! Dashboard module regression tests.

use super::scan::{
    classify_extension_kind_ref, collect_json_strings, extract_latest_timestamp_from_json,
    extract_latest_timestamp_from_text, scan_legacy_archive,
};
use super::*;
use chrono::{TimeZone, Utc};
use regex::Regex;
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use std::process::Command;

fn parse_session_filename(file_name: &str, re: &Regex) -> Option<(String, String, String)> {
    let caps = re.captures(file_name)?;

    let time = caps.name("time")?.as_str().to_string();
    let agent = caps
        .name("agent")
        .map(|m| m.as_str().to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let suffix = caps
        .name("suffix")
        .map(|m| m.as_str().to_string())
        .unwrap_or_default();
    let ext = caps
        .name("ext")
        .map(|m| m.as_str().to_ascii_lowercase())
        .unwrap_or_default();

    let kind = if suffix == "context" && ext == "json" {
        "context-json"
    } else if suffix == "context" {
        "context-note"
    } else if suffix.chars().all(|c| c.is_ascii_digit()) {
        "chunk"
    } else {
        classify_extension_kind_ref(&ext)
    }
    .to_string();

    Some((time, agent, kind))
}

fn mk_tmp_dir(name: &str) -> PathBuf {
    let dir = std::env::current_dir()
        .expect("cwd")
        .join("target")
        .join("test-tmp")
        .join(format!("{}_{}", name, Utc::now().timestamp_micros()));
    fs::create_dir_all(&dir).expect("create dir");
    dir
}

/// Run the inline-markdown JS module via `node`. Returns `None` if Node.js
/// is not on PATH (gracefully skip — `cargo test` stays runnable on
/// minimal Rust-only environments). Caller short-circuits the test.
fn inline_markdown_via_node(markdown: &str) -> Option<String> {
    let module_path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/dashboard_inline_markdown.js"
    );
    let output = Command::new("node")
        .arg("-e")
        .arg(
            "const { pathToFileURL } = require('url'); (async () => { await import(pathToFileURL(process.argv[1])); const md = globalThis.AicxMarkdown; process.stdout.write(md.inlineMarkdown(process.argv[2])); })().catch((err) => { console.error(err); process.exit(1); });",
        )
        .arg(module_path)
        .arg(markdown)
        .output()
        .ok()?;
    assert!(
        output.status.success(),
        "node inlineMarkdown failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Some(String::from_utf8(output.stdout).expect("node output is utf8"))
}

/// Helper: emit a skip notice + return early when `node` isn't installed.
macro_rules! skip_if_no_node {
    ($call:expr) => {
        match $call {
            Some(v) => v,
            None => {
                eprintln!("[skip] dashboard inline-markdown behavior test: `node` not on PATH");
                return;
            }
        }
    };
}

#[test]
fn parses_session_filename_variants() {
    let re = Regex::new(
        r"^(?P<time>\d{6})_(?P<agent>[A-Za-z0-9][A-Za-z0-9_-]*?)(?:-(?P<suffix>context|\d{3}|[A-Za-z0-9_-]+))?\.(?P<ext>md|json|txt|markdown)$",
    )
    .expect("regex");

    let a = parse_session_filename("034519_claude-context.json", &re).expect("a");
    assert_eq!(a.0, "034519");
    assert_eq!(a.1, "claude");
    assert_eq!(a.2, "context-json");

    let b = parse_session_filename("185442_codex-003.md", &re).expect("b");
    assert_eq!(b.1, "codex");
    assert_eq!(b.2, "chunk");
}

#[test]
fn scans_store_and_builds_payload() {
    let root = mk_tmp_dir("ai_ctx_dashboard_scan");
    let proj = root
        .join("store")
        .join("local")
        .join("demo-project")
        .join("2026_0224")
        .join("conversations")
        .join("codex");
    fs::create_dir_all(&proj).expect("proj");

    fs::write(
        proj.join("2026_0224_codex_dashjson001_001.json"),
        r#"[
            {"timestamp":"2026-02-24T10:11:12Z","agent":"codex","role":"user","message":"hello world"}
        ]"#,
    )
    .expect("json");
    fs::write(
        proj.join("2026_0224_codex_dashmd001_001.md"),
        "# demo\n\n### 2026-02-24 10:11:12 UTC | user\n> hello world\n",
    )
    .expect("md");

    fs::write(
        root.join("index.json"),
        r#"{"projects":{},"last_updated":"2026-02-24T00:00:00Z"}"#,
    )
    .expect("index");
    fs::write(
        root.join("state.json"),
        r#"{"last_processed":{},"seen_hashes":{},"runs":[]}"#,
    )
    .expect("state");

    let scan = scan_legacy_archive(&root, 120, &DashboardScope::default()).expect("scan");
    assert_eq!(scan.payload.stats.total_projects, 1);
    assert_eq!(scan.payload.stats.total_files, 2);
    assert_eq!(scan.payload.stats.search_backend, "raw-notes-fuzzy");
    assert!(
        scan.payload
            .records
            .iter()
            .any(|r| r.kind == "conversations")
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn builds_dashboard_html_with_simple_layout() {
    let root = mk_tmp_dir("ai_ctx_dashboard_html");
    let proj = root
        .join("store")
        .join("local")
        .join("demo")
        .join("2026_0224")
        .join("conversations")
        .join("claude");
    fs::create_dir_all(&proj).expect("proj");
    fs::write(
        proj.join("2026_0224_claude_dashhtml001_001.md"),
        "# demo | claude | 2026-02-24\n\n### 2026-02-24 12:00:00 UTC | user\n> hi\n",
    )
    .expect("md");

    let cfg = DashboardConfig {
        aicx_home: root.clone(),
        title: "AI Context Dashboard".to_string(),
        preview_chars: 100,
        scope: DashboardScope::default(),
    };

    let artifact = build_dashboard(&cfg).expect("dashboard");
    assert!(artifact.html.contains("AI Context Browser"));
    assert!(
        artifact.html.contains("Search -&gt; List -&gt; Content")
            || artifact.html.contains("Search -> List -> Content")
    );
    assert!(artifact.html.contains("ctx-data"));
    assert!(artifact.html.contains("AIContextersDashboard"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn server_shell_includes_highlight_styles_and_wiring() {
    let html = render_server_shell_html("AI Context Browser");

    assert!(html.contains("mark.hl"));
    assert!(html.contains("mark.hl-fuzzy"));
    assert!(html.contains("const escapeRegex = (s) =>"));
    assert!(html.contains("const highlightTerms = (text, query) => {"));
    assert!(html.contains("ui.detailTitle.innerHTML = highlightTerms(title, state.query);"));
    assert!(html.contains("ui.detailMeta.innerHTML = highlightTerms(meta, state.query);"));
    assert!(html.contains("n.innerHTML = highlightTerms(String(txt || ''), state.query);"));
    assert!(html.contains("name.innerHTML = highlightTerms(fname, state.query);"));
    assert!(html.contains(".result-preview {"));
    assert!(html.contains("preview.className = 'result-preview';"));
    assert!(html.contains("preview.innerHTML = highlightTerms(truncated, state.query);"));
    assert!(html.contains("id=\"ctx-onboarding\""));
    assert!(html.contains("id=\"ctx-phrases\""));
    assert!(html.contains("id=\"ctx-index\""));
    assert!(!html.contains("id=\"ctx-onboarding-save\""));
    assert!(html.contains("id=\"ctx-ob-save-phrases\""));
    assert!(!html.contains("aicx_onboarding_dismissed"));
    assert!(!html.contains("id=\"ctx-onboarding-dismiss\""));
    assert!(html.contains("theme-color\" content=\"#0e0e0e\""));
}

#[test]
fn server_shell_exposes_full_stage_setup_for_first_run_and_configured_homes() {
    for survey_required in [true, false] {
        let html = render_server_shell_html_for("AICX Dashboard", true, survey_required);
        for id in [
            "ctx-nav-setup",
            "ctx-onboarding-studio",
            "ctx-ob-sources",
            "ctx-ob-phrases",
            "ctx-ob-embedder",
            "ctx-ob-services",
            "ctx-ob-finish",
            "ctx-ob-complete-btn",
            "ctx-ob-discover-phrases",
            "ctx-ob-preview-input",
            "ctx-ob-preview-btn",
            "ctx-ob-preview-results",
        ] {
            assert_eq!(html.matches(&format!("id=\"{id}\"")).count(), 1, "{id}");
        }
        assert!(html.contains("id=\"ctx-nav-setup\" data-view=\"setup\""));
        assert!(
            html.contains("id=\"ctx-onboarding-studio\" aria-labelledby=\"ctx-ob-title\" hidden")
        );
        assert!(html.contains("Complete Setup &amp; Build Index"));
        assert!(html.contains("Tantivy BM25"));
        for profile_opt in [
            "value=\"base\"",
            "value=\"dev\"",
            "value=\"premium\"",
            "value=\"large\"",
            "value=\"max\"",
        ] {
            assert!(
                html.contains(profile_opt),
                "missing profile option {profile_opt}"
            );
        }
        assert_eq!(html.contains("id=\"ctx-onboarding\""), survey_required);
        assert_eq!(
            html.contains("id=\"ctx-open-onboarding-studio\""),
            survey_required
        );
    }
}

#[test]
fn server_onboarding_uses_frozen_api_contract_and_waits_for_readiness() {
    let html = render_server_shell_html("AICX Dashboard");
    for endpoint in [
        "/api/onboarding/state",
        "/api/onboarding/phrase-suggestions",
        "/api/onboarding/preview-phrases",
    ] {
        assert!(html.contains(&format!("onboardingJson('{endpoint}'")));
    }
    assert!(html.contains("data.survey_required === true && !onboarding.autoOpened"));
    assert!(html.contains("data.matched_samples.forEach"));
    assert!(html.contains("data.candidate_openers.forEach"));
    assert!(html.contains("build_initial_index: true"));
    assert!(html.contains("selected_mcp_clients: clients"));
    assert!(html.contains("onboarding.building = data.rebuilding === true"));
    assert!(html.contains("if (data.ready && !data.survey_required)"));
    assert!(html.contains("if (state.view === 'setup') showSessions()"));
    assert!(html.contains("Preview uses the active dictionary"));
    // Discovery payloads are private user text: render as text, never markup.
    assert!(html.contains("item.textContent = sample.text"));
    assert!(html.contains("chip.title = candidate.sample_line"));
    assert!(!html.contains("innerHTML = sample.text"));
}

#[test]
fn server_onboarding_dom_references_resolve_in_both_shell_variants() {
    let ids = Regex::new(r#"\$\('(ctx-ob-[a-z-]+)'\)"#).unwrap();
    for survey_required in [true, false] {
        let html = render_server_shell_html_for("AICX Dashboard", true, survey_required);
        for captures in ids.captures_iter(assets::DASHBOARD_SERVER_SCRIPT) {
            let id = &captures[1];
            assert!(
                html.contains(&format!("id=\"{id}\"")),
                "missing DOM target {id}"
            );
        }
    }
}

#[test]
fn server_shell_includes_browser_session_cookie_auth_wiring() {
    let html = render_server_shell_html("AI Context Browser");

    // Cookie-session auth path: master token is exchanged at /api/auth/login
    // for an HttpOnly cookie and never persisted in localStorage or injected
    // into script-managed Authorization headers.
    assert!(!html.contains("localStorage.setItem('aicx_dashboard_token'"));
    assert!(!html.contains("localStorage.getItem('aicx_dashboard_token'"));
    assert!(!html.contains("headers['Authorization'] = 'Bearer '"));
    assert!(html.contains("localStorage.removeItem('aicx_dashboard_token')"));
    assert!(html.contains("credentials: 'same-origin'"));
    assert!(html.contains("fetch('/api/auth/login'"));
    assert!(html.contains("fetch('/api/auth/logout'"));
    assert!(html.contains("const apiFetch = (url, opts) => {"));
    assert!(html.contains("const showLogin = (msg) => {"));
    assert!(html.contains("aicx-auth-overlay"));
    assert!(html.contains("const scrubLegacyToken = () => {"));
    assert!(html.contains("data.reason || data.error"));
    assert!(html.contains("data.recommendation"));
    assert!(html.contains("const boot = () => {"));
    assert!(html.contains("scanStatus: 'unknown'"));
    assert!(html.contains("data.scan_status === 'not_scanned'"));
    assert!(html.contains("ui.genInfo.textContent = 'Not scanned yet'"));
    assert!(html.contains("const deferredScan = state.scanStatus === 'not_scanned'"));
    assert!(html.contains("const controller = deferredScan ? null : new AbortController()"));
    assert!(!html.contains("new Date(data.generated_at"));
    // All corpus calls must go through apiFetch, not bare fetch.
    assert!(html.contains("apiFetch('/api/browse'"));
    assert!(html.contains("apiFetch('/api/search/semantic?'"));
    assert!(html.contains("apiFetch('/api/regenerate'"));
    assert!(html.contains(".aicx-auth-overlay {"));
    assert!(html.contains("version: '6.1.0-pwa-auth'"));
}

#[test]
fn static_dashboard_includes_highlight_styles_and_wiring() {
    let payload = DashboardPayload {
        generated_at: "2026-04-02T17:43:00Z".to_string(),
        aicx_home: "/tmp/aicx".to_string(),
        records: Vec::new(),
        stats: DashboardStats::default(),
        assumptions: Vec::new(),
        projects: Vec::new(),
        agents: Vec::new(),
        kinds: Vec::new(),
    };

    let html = render_dashboard_html(&payload, "AI Context Browser").expect("static html");

    assert!(html.contains("mark.hl"));
    assert!(html.contains("mark.hl-fuzzy"));
    assert!(html.contains("const escapeRegex = (s) =>"));
    assert!(html.contains("const highlightTerms = (text, query) => {"));
    assert!(html.contains("queryRaw: ''"));
    assert!(html.contains("const highlightQuery = () => state.queryRaw || state.query;"));
    assert!(
        html.contains("ui.detailTitle.innerHTML = highlightTerms(detailTitle, highlightQuery());")
    );
    assert!(
        html.contains("ui.detailMeta.innerHTML = highlightTerms(detailMeta, highlightQuery());")
    );
    assert!(
        html.contains("ui.detailPath.innerHTML = highlightTerms(detailPath, highlightQuery());")
    );
    assert!(html.contains("node.innerHTML = highlightTerms(String(txt || ''), highlightQuery());"));
    assert!(html.contains("name.innerHTML = highlightTerms(nameText, highlightQuery());"));
    assert!(html.contains(".result-preview {"));
    assert!(html.contains("preview.className = 'result-preview';"));
    assert!(html.contains("preview.innerHTML = highlightTerms(listText, highlightQuery());"));
    assert!(html.contains("state.queryRaw = ui.search.value || '';"));
}

#[test]
fn static_dashboard_includes_polish_normalization_map_for_l_stroke() {
    let payload = DashboardPayload {
        generated_at: "2026-04-02T17:43:00Z".to_string(),
        aicx_home: "/tmp/aicx".to_string(),
        records: Vec::new(),
        stats: DashboardStats::default(),
        assumptions: Vec::new(),
        projects: Vec::new(),
        agents: Vec::new(),
        kinds: Vec::new(),
    };

    let html = render_dashboard_html(&payload, "AI Context Browser").expect("static html");

    assert!(html.contains("const normalizeText = (text) => {"));
    assert!(html.contains("'\\u0141':'L','\\u0142':'l'"));
    assert!(html.contains("normalizeText(value)"));
    assert!(html.contains("const normalizedText = normalizeText(text);"));
    assert!(html.contains("terms.map(normalizeText).filter(Boolean).forEach((term) => {"));
    assert!(!html.contains("const normalizedText = normalize(text);"));
}

#[test]
fn server_shell_includes_polish_normalization_map_for_l_stroke() {
    let html = render_server_shell_html("AI Context Browser");

    assert!(html.contains("const normalizeText = (text) => {"));
    assert!(html.contains("'\\u0141':'L','\\u0142':'l'"));
    assert!(html.contains("const normalizedText = normalizeText(text);"));
    assert!(html.contains("terms.map(normalizeText).filter(Boolean).forEach(function(term) {"));
    assert!(!html.contains("const normalizedText = normalize(text);"));
}

#[test]
fn extract_json_search_collects_strings() {
    let value: Value = serde_json::json!({
        "a": "hello",
        "b": ["world", {"c": "notes"}],
        "n": 123
    });

    let mut out = Vec::new();
    let mut chars = 0usize;
    collect_json_strings(&value, &mut out, &mut chars, 50, 1000);
    let joined = out.join(" ");
    assert!(joined.contains("hello"));
    assert!(joined.contains("world"));
    assert!(joined.contains("notes"));
}

#[cfg(unix)]
#[test]
fn scan_skips_symlinked_files() {
    let root = mk_tmp_dir("ai_ctx_dashboard_symlink_root");
    let proj = root
        .join("store")
        .join("local")
        .join("demo")
        .join("2026_0224")
        .join("conversations")
        .join("codex");
    fs::create_dir_all(&proj).expect("proj");

    let outside = mk_tmp_dir("ai_ctx_dashboard_symlink_outside");
    let outside_file = outside.join("2026_0224_codex_outside001_001.md");
    fs::write(
        &outside_file,
        "outside file that should not be scanned via symlink",
    )
    .expect("outside");

    fs::write(
        proj.join("2026_0224_codex_inside001_001.md"),
        "inside file that should be scanned",
    )
    .expect("inside");

    let symlink_path = proj.join("2026_0224_codex_symlink001_001.md");
    std::os::unix::fs::symlink(&outside_file, &symlink_path).expect("symlink");

    let scan = scan_legacy_archive(&root, 120, &DashboardScope::default()).expect("scan");
    assert_eq!(scan.payload.stats.total_files, 1);
    assert!(
        scan.payload
            .records
            .iter()
            .all(|r| r.file_name != "2026_0224_codex_symlink001_001.md")
    );

    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(outside);
}

#[test]
fn scan_legacy_archive_scope_filters_by_project_and_hours() {
    let root = mk_tmp_dir("ai_ctx_dashboard_scope");
    let recent = Utc::now() - chrono::Duration::hours(1);
    let alpha_date = recent.format("%Y_%m%d").to_string();
    let alpha_timestamp = recent.format("%Y-%m-%d %H:%M:%S").to_string();
    let stale = Utc::now() - chrono::Duration::days(30);
    let beta_date = stale.format("%Y_%m%d").to_string();
    let beta_timestamp = stale.format("%Y-%m-%d %H:%M:%S").to_string();

    let alpha = root
        .join("store")
        .join("local")
        .join("alpha-project")
        .join(&alpha_date)
        .join("conversations")
        .join("codex");
    fs::create_dir_all(&alpha).expect("alpha dirs");
    fs::write(
        alpha.join(format!("{alpha_date}_codex_scopealpha001_001.md")),
        format!("# alpha\n\n### {alpha_timestamp} UTC | user\n> alpha kept\n"),
    )
    .expect("alpha file");

    let beta = root
        .join("store")
        .join("local")
        .join("beta-project")
        .join(&beta_date)
        .join("conversations")
        .join("claude");
    fs::create_dir_all(&beta).expect("beta dirs");
    fs::write(
        beta.join(format!("{beta_date}_claude_scopebeta001_001.md")),
        format!("# beta\n\n### {beta_timestamp} UTC | user\n> beta excluded\n"),
    )
    .expect("beta file");

    // Bug #27/#28 regression: the startup scope filter is now strict
    // (routes through `aicx::legacy_archive::project_filter_matches`). The old
    // assertion used `Some("alpha")` and relied on substring matching
    // against canonical slug `local/alpha-project` — that was the
    // very leak the strict filter is designed to kill. The strict
    // matcher accepts `alpha-project` (cross-org repo-name match),
    // `local/alpha-project` (exact slug), `local/` (org wildcard),
    // or `/alpha-project` (repo wildcard).
    let scoped = scan_legacy_archive(
        &root,
        120,
        &DashboardScope {
            project: Some("alpha-project".to_string()),
            hours: Some(72),
        },
    )
    .expect("scoped scan");

    assert_eq!(scoped.payload.records.len(), 1);
    assert_eq!(scoped.payload.records[0].project, "local/alpha-project");
    assert!(scoped.payload.assumptions.iter().any(|line| {
        line.contains("legacy archive view to project buckets containing: alpha-project")
    }));
    assert!(
        scoped
            .payload
            .assumptions
            .iter()
            .any(|line| line.contains("last 72 hour(s)"))
    );

    // Bug #27 positive guard: the substring-only filter `alpha` MUST
    // NOT match canonical `local/alpha-project` under strict
    // semantics. The dashboard layer used to silently leak this.
    let substring_leak = scan_legacy_archive(
        &root,
        120,
        &DashboardScope {
            project: Some("alpha".to_string()),
            hours: Some(72),
        },
    )
    .expect("substring-leak scoped scan");
    assert!(
        substring_leak.payload.records.is_empty(),
        "strict filter must NOT match `alpha` against `local/alpha-project`; got {} records",
        substring_leak.payload.records.len()
    );

    let _ = fs::remove_dir_all(root);
}

#[test]
fn hours_scope_uses_precise_same_day_timestamps_when_available() {
    let now = Utc.with_ymd_and_hms(2026, 4, 17, 12, 0, 0).unwrap();
    let recent = Utc.with_ymd_and_hms(2026, 4, 17, 11, 30, 0).unwrap();
    let stale_same_day = Utc.with_ymd_and_hms(2026, 4, 17, 7, 0, 0).unwrap();

    assert!(sort_ts_matches_hours_scope_at(
        Some(recent.timestamp()),
        "2026-04-17",
        Some(2),
        now,
    ));
    assert!(!sort_ts_matches_hours_scope_at(
        Some(stale_same_day.timestamp()),
        "2026-04-17",
        Some(2),
        now,
    ));
    assert!(!timestamp_matches_hours_scope_at(
        Some("2026-04-17T07:00:00Z"),
        "2026-04-17",
        Some(2),
        now,
    ));
}

#[test]
fn extract_latest_timestamp_helpers_prefer_newest_event_time() {
    let json_ts = Utc
        .with_ymd_and_hms(2026, 4, 17, 9, 0, 0)
        .unwrap()
        .timestamp();
    let markdown = "\
# sample

### 2026-04-17 09:15:00 UTC | user
> hello

### 2026-04-17 11:45:00 UTC | assistant
> updated
";
    assert_eq!(
        extract_latest_timestamp_from_text(markdown),
        Some(
            Utc.with_ymd_and_hms(2026, 4, 17, 11, 45, 0)
                .unwrap()
                .timestamp()
        )
    );

    let value = serde_json::json!({
        "items": [
            {"timestamp": "2026-04-17T08:00:00Z"},
            {"ts": json_ts}
        ],
        "completed_at": "2026-04-17T10:30:00Z"
    });
    assert_eq!(
        extract_latest_timestamp_from_json(&value),
        Some(
            Utc.with_ymd_and_hms(2026, 4, 17, 10, 30, 0)
                .unwrap()
                .timestamp()
        )
    );
}

#[test]
fn test_inline_markdown_javascript_scheme_renders_as_text() {
    let html = skip_if_no_node!(inline_markdown_via_node("[x](javascript:alert(1))"));
    assert_eq!(html, "[x](javascript:alert(1))");
    assert!(!html.contains("<a "));
}

#[test]
fn test_inline_markdown_data_scheme_renders_as_text() {
    let html = skip_if_no_node!(inline_markdown_via_node("[x](data:text/html,boom)"));
    assert_eq!(html, "[x](data:text/html,boom)");
    assert!(!html.contains("<a "));
}

#[test]
fn test_inline_markdown_quote_break_attempt_does_not_inject_attribute() {
    let html = skip_if_no_node!(inline_markdown_via_node(
        "[x](https://example.com/\" onclick=\"alert(1))"
    ));
    assert!(html.contains("<a href=\"https://example.com/&quot; onclick=&quot;alert(1\""));
    assert!(!html.contains("\" onclick=\""));
}

#[test]
fn test_render_server_shell_html_contains_csp_meta() {
    let html = render_server_shell_html("test");
    assert!(html.contains("<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'; form-action 'none';\">"));
    assert!(html.contains("id=\"aicx-mark\""));
    assert!(html.contains("aria-label=\"Loctree\""));
}

#[test]
fn local_open_shell_states_this_machine_and_does_not_offer_sign_in() {
    let html = render_server_shell_html_for("AICX Dashboard", true, true);
    assert!(html.contains("Bearer token required"));
    assert!(!html.contains("This machine. No sign-in."));
    assert!(html.contains("href=\"/auth\">Sign in"));
    assert!(html.contains("class=\"server-dash\""));
    assert!(html.contains("class=\"main-body\""));
    assert!(html.contains("class=\"rail-search\""));
    assert!(html.contains("id=\"ctx-search\""));
    assert_eq!(html.matches("id=\"ctx-search\"").count(), 1);
    let search_at = html.find("id=\"ctx-search\"").expect("search");
    let list_at = html.find("id=\"ctx-list\"").expect("list");
    assert!(search_at < list_at);
    assert!(!html.contains("id=\"ctx-onboarding-save\""));
    assert!(html.contains("id=\"ctx-ob-save-phrases\""));
    assert!(!html.contains("id=\"ctx-onboarding-dismiss\""));
    assert!(!html.contains("Hide this"));
    assert!(html.contains("id=\"ctx-ob-save-with-service\""));
    assert!(html.contains("id=\"ctx-setup-missing\""));
    assert!(!html.contains("id=\"ctx-onboarding-phrases\""));
    assert!(html.contains("Still reading the corpus"));
    assert!(!html.contains("intent_phrases.toml"));
    assert!(!html.contains("Save intent phrases"));
    assert!(!html.contains("intent keywords"));
    assert!(!html.contains("Build the index"));
    assert!(!html.contains("NEXT STEP"));
    assert!(!html.contains("placeholder=\"i want"));
    assert!(html.contains("id=\"ctx-phrases\""));
}

#[test]
fn configured_home_shell_omits_survey_markup() {
    let _unit_guard = crate::onboarding::SERVICE_UNIT_ENV_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let home = std::env::temp_dir().join(format!(
        "aicx-dash-configured-{}-{}",
        std::process::id(),
        "survey-gate"
    ));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    fs::write(
        home.join("intent_phrases.toml"),
        crate::parser::intent_phrases::embedded_source(),
    )
    .unwrap();
    fs::write(
        home.join("config.toml"),
        "[embedder]\nbackend = \"gguf\"\nprofile = \"base\"\n",
    )
    .unwrap();
    let unit = home.join("service-unit");
    fs::write(
        &unit,
        "--transport http --host 127.0.0.1 --port 8044 --no-auto-refresh\n",
    )
    .unwrap();
    let prev_unit = std::env::var_os("AICX_SERVICE_UNIT");
    unsafe {
        std::env::set_var("AICX_SERVICE_UNIT", &unit);
    }
    assert!(
        !crate::onboarding::needs_full_survey(&home),
        "configured home must not require the survey"
    );
    let html = render_server_shell_html_for(
        "AICX Dashboard",
        true,
        crate::onboarding::needs_full_survey(&home),
    );
    unsafe {
        match prev_unit {
            Some(value) => std::env::set_var("AICX_SERVICE_UNIT", value),
            None => std::env::remove_var("AICX_SERVICE_UNIT"),
        }
    }
    assert!(!html.contains("id=\"ctx-onboarding\""));
    assert!(!html.contains(">Save</button>"));
    assert!(!html.contains("Start here"));
    assert!(html.contains("id=\"ctx-search\""));
    assert!(html.contains("class=\"rail-filters\""));
    assert!(html.contains("id=\"ctx-phrases\""));
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn unconfigured_home_shell_links_to_wizard_instead_of_duplicating_survey() {
    let _unit_guard = crate::onboarding::SERVICE_UNIT_ENV_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let home = std::env::temp_dir().join(format!(
        "aicx-dash-bare-{}-{}",
        std::process::id(),
        "survey-gate"
    ));
    let _ = fs::remove_dir_all(&home);
    fs::create_dir_all(&home).unwrap();
    let unit = home.join("service-unit");
    let script = if cfg!(windows) {
        home.join("install-mcp-service.ps1")
    } else {
        home.join("install-mcp-service.sh")
    };
    let stub = if cfg!(windows) {
        "$utf8 = New-Object System.Text.UTF8Encoding $false\n[System.IO.File]::WriteAllText($env:AICX_SERVICE_UNIT, \"--transport http --host 127.0.0.1 --port 8044 --no-auto-refresh`n\", $utf8)\nexit 0\n"
            .to_string()
    } else {
        "#!/bin/sh\nprintf '%s\\n' '--transport http --host 127.0.0.1 --port 8044 --no-auto-refresh' > \"$AICX_SERVICE_UNIT\"\n"
            .to_string()
    };
    fs::write(&script, stub).unwrap();
    let prev_unit = std::env::var_os("AICX_SERVICE_UNIT");
    unsafe {
        std::env::set_var("AICX_SERVICE_UNIT", &unit);
    }
    assert!(
        crate::onboarding::needs_full_survey(&home),
        "empty home must require the survey"
    );
    let html = render_server_shell_html_for(
        "AICX Dashboard",
        true,
        crate::onboarding::needs_full_survey(&home),
    );
    assert!(html.contains("id=\"ctx-onboarding\""));
    assert!(!html.contains("Start here"));
    assert!(html.contains(">Open wizard</a>"));
    assert!(!html.contains("id=\"ctx-onboarding-save\""));
    assert!(!html.contains("id=\"ctx-onboarding-dismiss\""));
    assert!(html.contains("id=\"ctx-ob-save-with-service\""));
    assert!(html.contains("id=\"ctx-setup-missing\""));
    assert!(!html.contains("id=\"ctx-onboarding-phrases\""));
    assert!(!html.contains("intent_phrases.toml"));
    assert!(html.contains("id=\"ctx-search\""));

    crate::onboarding::apply_onboarding_survey(
        &home,
        crate::parser::intent_phrases::embedded_source(),
        &["phrases I actually use".into()],
        &crate::onboarding::InstallOptions {
            dry_run: false,
            platform_is_macos: cfg!(target_os = "macos"),
            script: Some(script),
            bin: Some(home.join("aicx-under-test")),
            port: 8044,
        },
    )
    .expect("stubbed installer must finish the survey");
    assert!(
        !crate::onboarding::needs_full_survey(&home),
        "after save the survey must be finished"
    );
    let after = render_server_shell_html_for(
        "AICX Dashboard",
        true,
        crate::onboarding::needs_full_survey(&home),
    );
    unsafe {
        match prev_unit {
            Some(value) => std::env::set_var("AICX_SERVICE_UNIT", value),
            None => std::env::remove_var("AICX_SERVICE_UNIT"),
        }
    }
    assert!(!after.contains("id=\"ctx-onboarding\""));
    assert!(!after.contains("<summary>Start here</summary>"));
    assert!(after.contains("id=\"ctx-search\""));
    crate::parser::intent_phrases::reload_from_str(
        crate::parser::intent_phrases::embedded_source(),
    )
    .expect("restore embedded phrases");
    let _ = fs::remove_dir_all(&home);
}

#[test]
fn remote_or_auth_shell_still_offers_sign_in() {
    let html = render_server_shell_html("AICX Dashboard");
    assert!(html.contains("href=\"/auth\">Sign in"));
    assert!(html.contains(
        "<span id=\"ctx-access\">Bearer token required</span> · <a href=\"/auth\">Sign in</a>"
    ));
    assert!(!html.contains("This machine. No sign-in."));
}

#[test]
fn strip_dashboard_pollution_keeps_the_operator_ask() {
    let raw = "<rules>\nThe rules section has a number of possible rules.\n<always_applied_workspace_rule name=\"Agents.md\">\nslice before edit\n</always_applied_workspace_rule>\n</rules>\n\nHelp me repro the bug.";
    let cleaned = super::scan::strip_dashboard_pollution(raw);
    assert!(!cleaned.contains("<rules>"));
    assert!(!cleaned.contains("rules section"));
    assert!(!cleaned.contains("slice before edit"));
    assert!(cleaned.contains("Help me repro the bug"));
}
