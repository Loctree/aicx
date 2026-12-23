//! AICX live-session dashboard generator.
//!
//! Builds a static or served dashboard from the durable catalog, hot live
//! delta, and clean conversation projection. Residual cards are a fallback
//! only when no catalog exists.
//!
//! Layout: Search -> List -> Content
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use anyhow::{Context, Result};
use chrono::{DateTime, TimeZone, Utc};
use serde::Serialize;
use std::path::{Path, PathBuf};

mod assets;
mod scan;
pub(crate) use scan::{
    has_readable_turn, human_size, read_catalog_conversation_full,
    read_catalog_conversation_preview, read_catalog_detail,
};
#[cfg(test)]
mod tests;

/// Optional dataset scope applied before dashboard generation or server startup.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DashboardScope {
    /// Case-insensitive substring match against canonical project/store bucket.
    pub project: Option<String>,
    /// Relative lookback window in hours; `None` means all time.
    pub hours: Option<u64>,
}

impl DashboardScope {
    /// Normalize empty project filters and treat `0` hours as "all time".
    pub fn normalized(&self) -> Self {
        Self {
            project: self
                .project
                .as_ref()
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty()),
            hours: self.hours.filter(|hours| *hours > 0),
        }
    }

    pub fn cutoff_date(&self) -> Option<String> {
        hours_scope_cutoff(self.normalized().hours)
            .map(|cutoff| cutoff.format("%Y-%m-%d").to_string())
    }
}

/// Strict project filter shared with `aicx::legacy_archive::project_filter_matches`.
///
/// Splits the canonical project slug into `<organization>/<repository>` (or
/// `("", bucket)` when the slug is a single segment) and routes the user
/// filter through the canonical helper. Substring matching is intentionally
/// gone: `-p olive` no longer matches `olive-portal`. An empty / None filter
/// keeps the legacy "no filter applied" behavior.
pub fn project_matches_filter(project: &str, filter: Option<&str>) -> bool {
    let Some(needle) = filter else {
        return true;
    };
    let needle = needle.trim();
    if needle.is_empty() {
        return true;
    }
    let (organization, repository) = project.split_once('/').unwrap_or(("", project));
    crate::legacy_archive::project_filter_matches(organization, repository, needle)
}

pub fn date_matches_hours_scope(date_iso: &str, hours: Option<u64>) -> bool {
    sort_ts_matches_hours_scope(None, date_iso, hours)
}

pub fn timestamp_matches_hours_scope(
    timestamp: Option<&str>,
    date_iso: &str,
    hours: Option<u64>,
) -> bool {
    timestamp_matches_hours_scope_at(timestamp, date_iso, hours, Utc::now())
}

pub fn sort_ts_matches_hours_scope(
    sort_ts: Option<i64>,
    date_iso: &str,
    hours: Option<u64>,
) -> bool {
    sort_ts_matches_hours_scope_at(sort_ts, date_iso, hours, Utc::now())
}

fn timestamp_matches_hours_scope_at(
    timestamp: Option<&str>,
    date_iso: &str,
    hours: Option<u64>,
    now: DateTime<Utc>,
) -> bool {
    let sort_ts = timestamp
        .and_then(parse_rfc3339_timestamp)
        .map(|parsed| parsed.timestamp());
    sort_ts_matches_hours_scope_at(sort_ts, date_iso, hours, now)
}

fn sort_ts_matches_hours_scope_at(
    sort_ts: Option<i64>,
    date_iso: &str,
    hours: Option<u64>,
    now: DateTime<Utc>,
) -> bool {
    let Some(cutoff) = hours_scope_cutoff_at(now, hours) else {
        return true;
    };

    if let Some(timestamp) = sort_ts.and_then(|ts| Utc.timestamp_opt(ts, 0).single()) {
        return timestamp >= cutoff;
    }

    date_iso >= cutoff.format("%Y-%m-%d").to_string().as_str()
}

fn hours_scope_cutoff(hours: Option<u64>) -> Option<DateTime<Utc>> {
    hours_scope_cutoff_at(Utc::now(), hours)
}

fn hours_scope_cutoff_at(now: DateTime<Utc>, hours: Option<u64>) -> Option<DateTime<Utc>> {
    hours
        .filter(|hours| *hours > 0)
        .map(|hours| now - chrono::Duration::hours(hours as i64))
}

fn parse_rfc3339_timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.with_timezone(&Utc))
}

/// Configuration for dashboard generation.
#[derive(Debug, Clone)]
pub struct DashboardConfig {
    /// AICX home directory (`~/.aicx`).
    pub aicx_home: PathBuf,
    /// HTML document title.
    pub title: String,
    /// Max characters in per-record preview.
    pub preview_chars: usize,
    /// Optional pre-filter applied before the payload is built.
    pub scope: DashboardScope,
}

/// Dashboard generation output.
#[derive(Debug, Clone)]
pub struct DashboardArtifact {
    /// Rendered HTML page.
    pub html: String,
    /// Aggregate stats shown in CLI output.
    pub stats: DashboardStats,
    /// Assumptions detected/labeled during scan.
    pub assumptions: Vec<String>,
}

/// Aggregate stats for dashboard payload.
#[derive(Debug, Clone, Default, Serialize)]
pub struct DashboardStats {
    pub total_projects: usize,
    pub total_days: usize,
    pub total_files: usize,
    pub total_bytes: u64,
    pub total_entries_estimate: usize,
    pub agents_detected: usize,
    pub malformed_session_files: usize,
    pub ignored_non_date_dirs: usize,
    pub ignored_non_archive_projects: usize,
    pub index_loaded: bool,
    pub state_loaded: bool,
    pub fuzzy_index_chars: usize,
    pub search_backend: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardPayload {
    pub generated_at: String,
    pub aicx_home: String,
    pub stats: DashboardStats,
    pub assumptions: Vec<String>,
    pub projects: Vec<String>,
    pub agents: Vec<String>,
    pub kinds: Vec<String>,
    pub records: Vec<DashboardRecord>,
}

#[derive(Debug, Clone, Serialize)]
pub struct DashboardRecord {
    pub id: usize,
    pub project: String,
    pub agent: String,
    pub date: String,
    pub time: String,
    pub kind: String,
    pub extension: String,
    pub file_name: String,
    pub relative_path: String,
    pub absolute_path: String,
    pub bytes: u64,
    pub size_human: String,
    pub modified_utc: String,
    pub sort_ts: i64,
    pub entry_count: Option<usize>,
    pub preview: String,
    pub search_blob: String,
    pub detail_text: String,
    pub session_id: String,
    pub header: String,
    pub body_chars_total: usize,
    pub body_truncated: bool,
    /// Server-side handle for Expand: rereads the whole session on demand.
    #[serde(skip)]
    pub catalog_entry: Option<crate::catalog::CatalogEntry>,
}

/// The whole readable session behind a record, reread on demand for Expand.
/// `None` when the record is not a catalog session or its source is gone.
pub(crate) fn read_record_full_text(aicx_home: &Path, record: &DashboardRecord) -> Option<String> {
    let entry = record.catalog_entry.as_ref()?;
    scan::read_catalog_conversation_full(aicx_home, entry)
}

#[derive(Debug, Clone)]
struct ScanResult {
    payload: DashboardPayload,
}

/// Build a complete HTML dashboard from current catalog/live truth.
pub fn build_dashboard(config: &DashboardConfig) -> Result<DashboardArtifact> {
    let scan = scan::scan_legacy_archive(&config.aicx_home, config.preview_chars, &config.scope)?;
    let html = render_dashboard_html(&scan.payload, &config.title)?;

    Ok(DashboardArtifact {
        html,
        stats: scan.payload.stats.clone(),
        assumptions: scan.payload.assumptions.clone(),
    })
}

/// Scan current catalog/live truth and return the raw payload (server mode).
pub fn scan_current_payload(aicx_home: &Path, preview_chars: usize) -> Result<DashboardPayload> {
    let scan = scan::scan_legacy_archive(aicx_home, preview_chars, &DashboardScope::default())?;
    Ok(scan.payload)
}

/// Scan current catalog/live truth with an explicit scope.
pub fn scan_current_payload_scoped(
    aicx_home: &Path,
    preview_chars: usize,
    scope: &DashboardScope,
) -> Result<DashboardPayload> {
    let scan = scan::scan_legacy_archive(aicx_home, preview_chars, scope)?;
    Ok(scan.payload)
}

#[doc(hidden)]
pub fn scan_legacy_archive_payload(
    aicx_home: &Path,
    preview_chars: usize,
) -> Result<DashboardPayload> {
    scan_current_payload(aicx_home, preview_chars)
}

#[doc(hidden)]
pub fn scan_legacy_archive_payload_scoped(
    aicx_home: &Path,
    preview_chars: usize,
    scope: &DashboardScope,
) -> Result<DashboardPayload> {
    scan_current_payload_scoped(aicx_home, preview_chars, scope)
}

/// Build a static HTML artifact from an already-scanned payload.
///
/// Reuses `payload` instead of scanning sources again — designed for server
/// mode where `scan_current_payload` has already run.
pub fn build_dashboard_from_payload(
    payload: &DashboardPayload,
    title: &str,
) -> Result<DashboardArtifact> {
    let html = render_dashboard_html(payload, title)?;
    Ok(DashboardArtifact {
        html,
        stats: payload.stats.clone(),
        assumptions: payload.assumptions.clone(),
    })
}

/// Loctree node-tree mark from `loctree-com/public/assets/loctree-logo.svg`,
/// inked with `currentColor` so the shell paints it bone on ink.
pub(crate) const AICX_MARK_SVG: &str = r#"<svg id="aicx-mark" class="brand-mark" xmlns="http://www.w3.org/2000/svg" viewBox="0 0 360 360" width="32" height="32" role="img" aria-label="Loctree" focusable="false"><g fill="currentColor"><circle cx="75" cy="50" r="16"/><circle cx="180" cy="50" r="16"/><circle cx="285" cy="50" r="16"/><circle cx="140" cy="120" r="16"/><circle cx="75" cy="190" r="16"/><circle cx="180" cy="190" r="16"/><circle cx="285" cy="190" r="16"/><circle cx="205" cy="310" r="16"/></g><line x1="210" y1="225" x2="210" y2="270" stroke="currentColor" stroke-width="10" stroke-linecap="round"/></svg>"#;

/// Render a lightweight HTML shell for server mode.
///
/// No data is embedded — the JavaScript fetches everything through API endpoints.
/// PWA-ready: includes manifest link and service worker registration.
pub fn render_server_shell_html(title: &str) -> String {
    render_server_shell_html_for(title, false, true)
}

/// Keep the setup hint hidden until authenticated readiness arrives.
pub fn render_server_shell_html_for(title: &str, _local_open: bool, show_survey: bool) -> String {
    let title = crate::redact::redact_secrets(title);
    let access_line = r#"<p class="meta"><span id="ctx-access">Bearer token required</span> · <a href="/auth">Sign in</a></p>"#;
    let onboarding_card = if show_survey {
        r#"          <p class="setup-hint" id="ctx-onboarding" hidden>
            <span id="ctx-setup-missing"></span>
            <a id="ctx-open-onboarding-studio" href='#setup'>Open wizard</a>
          </p>
"#
    } else {
        ""
    };
    let service_save = if show_survey {
        r#"<details hidden>
              <summary>Start here</summary>
              <p class="meta">Type the phrases you actually use in the fields above. Save stores them on this machine and installs the MCP service if the background service is missing.</p>
              <button id="ctx-onboarding-save" type="button" disabled>Save</button>
            </details>"#
    } else {
        ""
    };
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <meta name="theme-color" content="#0e0e0e" />
  <meta http-equiv="Content-Security-Policy" content="default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; base-uri 'none'; frame-ancestors 'none'; form-action 'none';">
  <link rel="manifest" href="/manifest.webmanifest" />
  <title>{}</title>
  <style>{}
.regen-btn {{ min-width: 2.25rem; }}
.regen-btn:disabled {{ opacity: 0.5; cursor: wait; }}
.time-row {{ flex-wrap: wrap; }}
.time-btn:hover {{ color: var(--text); }}
.sort-select {{ background: var(--panel); border: 1px solid var(--line); color: var(--text); border-radius: 8px; padding: 6px 10px; font-size: 0.82rem; }}
.score-group {{ display: flex; align-items: center; gap: 6px; margin-left: auto; }}
.score-group input[type="range"] {{ width: 100px; accent-color: var(--accent); }}
.score-group span {{ color: var(--muted); font-size: 0.82rem; min-width: 28px; }}
.md-rendered {{ font-size: 0.88rem; line-height: 1.55; }}
.md-rendered h1,.md-rendered h2,.md-rendered h3,.md-rendered h4 {{ margin: 0.8em 0 0.3em; color: var(--accent); }}
.md-rendered h1 {{ font-size: 1.2em; }} .md-rendered h2 {{ font-size: 1.1em; }} .md-rendered h3 {{ font-size: 1.0em; }}
.md-rendered pre {{ background: #0e0e0e; border: 1px solid var(--line); border-radius: 8px; padding: 10px; overflow-x: auto; }}
.md-rendered code {{ background: rgba(56,189,248,0.1); padding: 1px 4px; border-radius: 3px; font-size: 0.9em; }}
.md-rendered pre code {{ background: none; padding: 0; }}
.md-rendered blockquote {{ border-left: 3px solid var(--accent); margin: 0.5em 0; padding: 0.3em 1em; color: var(--muted); }}
.md-rendered ul,.md-rendered ol {{ padding-left: 1.5em; }}
.md-rendered hr {{ border: none; border-top: 1px solid var(--line); margin: 1em 0; }}
.md-rendered a {{ color: var(--accent-2); text-decoration: none; }}
.md-rendered a:hover {{ text-decoration: underline; }}
.detail-actions button:hover {{ border-color: var(--accent); }}
.detail-content {{ margin: 0; border: 0; background: transparent; border-radius: 0; padding: 14px; overflow: auto; flex: 1; min-height: 0; font-size: 0.86rem; line-height: 1.35; }}
.filter-row {{ display: grid; grid-template-columns: repeat(3, 1fr) auto; gap: 10px; }}
  </style>
</head>
<body class="server-dash">
  <div class="app-shell">
    <aside class="rail">
      <div class="rail-brand">
        {AICX_MARK_SVG}
        <span class="brand-word">AICX</span>
      </div>
      {access_line}
      <form class="rail-search" role="search" action="#" onsubmit="return false">
        <label class="sr" for="ctx-search">Search the corpus</label>
        <input id="ctx-search" type="search" placeholder="Search the corpus" autocomplete="off" enterkeyhint="search" />
        <div class="rail-search-tools">
          <label class="live-toggle" title="Search while typing">
            <input id="ctx-live" type="checkbox" /> <span>Live</span>
          </label>
          <button id="ctx-regenerate" type="button" class="regen-btn" title="Reload the corpus">&#8635;</button>
        </div>
      </form>
      <nav class="rail-nav" aria-label="Dashboard">
        <button type="button" class="rail-nav-item active" id="ctx-nav-sessions">Sessions</button>
        <button type="button" class="rail-nav-item" id="ctx-nav-intents">Intents</button>
        <button type="button" class="rail-nav-item" id="ctx-nav-setup" data-view="setup">Setup <span class="ob-status" id="ctx-ob-readiness">Checking</span></button>
      </nav>
      <div class="rail-scroll">
        <div class="rail-filters">
          <select id="ctx-project"><option value="">All projects</option></select>
          <select id="ctx-agent"><option value="">All agents/sources</option></select>
          <select id="ctx-kind"><option value="">All kinds</option></select>
          <select id="ctx-sort" class="sort-select">
            <option value="newest">Newest</option>
            <option value="oldest">Oldest</option>
            <option value="score">Score</option>
          </select>
          <div class="time-row">
            <button class="time-btn" data-since="1h" type="button">1h</button>
            <button class="time-btn" data-since="4h" type="button">4h</button>
            <button class="time-btn" data-since="24h" type="button">24h</button>
            <button class="time-btn" data-since="7d" type="button">7d</button>
            <button class="time-btn" data-since="30d" type="button">30d</button>
            <button class="time-btn active" data-since="" type="button">All</button>
          </div>
          <div class="score-group">
            <span>Score</span>
            <input type="range" id="ctx-score" min="0" max="100" value="0" />
            <span id="ctx-score-label">0</span>
          </div>
        </div>
        <section class="studio" id="ctx-studio">
{onboarding_card}          <details class="studio-card">
            <summary>Phrases</summary>
            <p class="meta">One list. Intent, task, decision, and the rest. Saved to this machine.</p>
            <textarea id="ctx-phrases" rows="8" spellcheck="false"></textarea>
            <button id="ctx-phrases-save" type="button">Save phrases</button>
            <p id="ctx-phrases-status" class="meta"></p>
          </details>
        </section>
      </div>
      <div class="studio-card studio-index">
        <button id="ctx-index" type="button">Build index</button>
        <p id="ctx-index-status" class="meta" role="status"></p>
      </div>
    </aside>

    <main class="stage">
      <header class="stage-top">
        <div>
          <p class="eyebrow">Corpus</p>
          <p class="stage-title" id="ctx-scope">This machine</p>
          <p class="meta" id="ctx-gen-info">Loading…</p>
        </div>
        <div class="header-stats">
          <div class="stat"><strong id="ctx-stat-files">-</strong><span id="ctx-stat-unit">sessions</span></div>
          <div class="stat"><strong id="ctx-stat-projects">-</strong><span>projects</span></div>
          <div class="stat"><strong id="ctx-stat-days">-</strong><span>days</span></div>
        </div>
      </header>
      <section class="summary-row" aria-label="Corpus summary">
        <article class="summary-card">
          <strong id="ctx-card-sessions">-</strong>
          <span>sessions</span>
        </article>
        <article class="summary-card">
          <strong id="ctx-card-projects">-</strong>
          <span>projects</span>
        </article>
        <article class="summary-card">
          <strong id="ctx-index-state">-</strong>
          <span>index</span>
        </article>
      </section>
      <div class="main-body">
        <section class="onboarding-studio" id="ctx-onboarding-studio" aria-labelledby="ctx-ob-title" hidden>
          <div id="ctx-ob-summary" hidden>
            Setup complete · <span id="ctx-ob-total"></span> indexed documents ·
            <a href='#setup/sources'>Open wizard</a>
            <button type="button" id="ctx-ob-continuity">Continue to Continuity</button>
          </div>
          <p class="meta" id="ctx-ob-index-notice" role="status" hidden></p>
          <header class="ob-welcome">
            <button id="ctx-ob-retry" type="button">Refresh setup status</button>
            <h1 id="ctx-ob-title" tabindex="-1">Setup</h1>
            <p id="ctx-ob-status" class="meta" role="status">Loading setup from this machine…</p>
          </header>
          <div class="ob-tabs" role="tablist" aria-label="Setup steps" hidden>
            <button type="button" role="tab" id="tab-sources" aria-controls="ctx-ob-sources">1 · Sources <span class="ob-status"></span></button>
            <button type="button" role="tab" id="tab-phrases" aria-controls="ctx-ob-phrases">2 · Phrases <span class="ob-status"></span></button>
            <button type="button" role="tab" id="tab-search" aria-controls="ctx-ob-embedder">3 · Search <span class="ob-status"></span></button>
            <button type="button" role="tab" id="tab-services" aria-controls="ctx-ob-services">4 · Services <span class="ob-status"></span></button>
            <button type="button" role="tab" id="tab-index" aria-controls="ctx-ob-finish">5 · Index <span class="ob-status"></span></button>
          </div>
          <article class="ob-pillar-card" id="ctx-ob-sources" role="tabpanel" tabindex="0" hidden>
            <h2 id="ctx-ob-sources-title">Detected Agent Sources &amp; Corpus</h2>
            <p>Directories and session file counts discovered on this machine. Missing sources stay visible so you can see what AICX looked for.</p>
            <p class="meta">AICX_HOME: <code id="ctx-ob-home">Checking…</code></p>
            <ul id="ctx-ob-source-list" class="ob-source-list"></ul>
          </article>
          <article class="ob-pillar-card" id="ctx-ob-phrases" role="tabpanel" tabindex="0" hidden>
            <h2 id="ctx-ob-phrases-title">Intent Phrases &amp; Will Declarations</h2>
            <p>The universal Polish + English dictionary is active out of the box. These matches come from your own sessions on disk.</p>
            <p id="ctx-ob-discovery-status" class="meta" role="status" aria-live="polite">Reading real session samples…</p>
            <details><summary>Session matches and suggested phrases</summary>
            <ul id="ctx-ob-matched-samples" class="ob-sample-list"></ul>
            <button id="ctx-ob-discover-phrases" type="button">Discover from my sessions</button>
            <p class="meta">Click a discovered opener to add it to the suggested category below, then save your personal phrases.</p>
            <div id="ctx-ob-candidates" class="ob-chips" aria-label="Discovered phrase openers"></div>
            </details>
            <p class="meta">Personal phrase file: <code id="ctx-ob-phrases-path">Checking…</code>. Add one phrase per line; built-in phrases remain active.</p>
            <div class="ob-fields">
              <label for="ctx-ob-intent-keywords">Intent keywords<textarea id="ctx-ob-intent-keywords" rows="2" spellcheck="false"></textarea></label>
              <label for="ctx-ob-task-heads">Task action heads<textarea id="ctx-ob-task-heads" rows="2" spellcheck="false"></textarea></label>
              <label for="ctx-ob-decision-policy">Decisions &amp; policy<textarea id="ctx-ob-decision-policy" rows="2" spellcheck="false"></textarea></label>
              <label for="ctx-ob-requirement-markers">Requirement markers<textarea id="ctx-ob-requirement-markers" rows="2" spellcheck="false"></textarea></label>
              <label for="ctx-ob-question-markers">Question markers<textarea id="ctx-ob-question-markers" rows="2" spellcheck="false"></textarea></label>
            </div>
            <button id="ctx-ob-save-phrases" type="button" disabled>Save personal phrases</button>
            {service_save}
            <p id="ctx-ob-phrase-status" class="meta" role="status" aria-live="polite"></p>
            <details><summary>Test phrases on sample lines</summary>
            <label for="ctx-ob-preview-input">Test phrases on sample lines<textarea id="ctx-ob-preview-input" rows="3" placeholder="Paste your own sample lines here"></textarea></label>
            <p class="meta">Preview uses the active dictionary. Save personal phrases first to test your additions.</p>
            <button id="ctx-ob-preview-btn" type="button">Test phrases on sample lines</button>
            <ul id="ctx-ob-preview-results" class="ob-sample-list" aria-live="polite"></ul>
            </details>
          </article>
          <article class="ob-pillar-card" id="ctx-ob-embedder" role="tabpanel" tabindex="0" hidden>
            <h2 id="ctx-ob-embedder-title">Search &amp; Embedder Configuration</h2>
            <p>Setup starts with keyword search (Tantivy BM25). Semantic search is optional. Choose Build index in the sidebar to enable it. Setup refreshes existing embeddings.</p>
            <label for="ctx-ob-backend">Dense embedding mode<select id="ctx-ob-backend">
              <option value="auto">Auto — try local GGUF, fallback to lexical</option>
              <option value="gguf">Local GGUF via llama.cpp — on this machine</option>
              <option value="cloud">Cloud / HTTP — OpenAI-compatible endpoint</option>
            </select></label>
            <div id="ctx-ob-local-fields">
              <label for="ctx-ob-profile">Local profile<select id="ctx-ob-profile">
                <option value="base">0.6B · 1024d · ~397 MB — fast daily default</option>
                <option value="dev">1.7B Q4_K_M · 2048d · ~1.1 GB</option>
                <option value="premium">1.7B Q6_K · 2048d · ~1.4 GB</option>
                <option value="large">4B Q4_K_M · 2560d · ~2.5 GB</option>
                <option value="max">8B Q4_K_M · 4096d · ~4.9 GB — max local</option>
              </select></label>
              <p id="ctx-ob-model-status" class="meta"></p>
            </div>
            <div id="ctx-ob-cloud-fields" hidden>
              <p class="meta">OpenAI / Voyage / Ollama / LM Studio. HTTP mode sends text to your configured endpoint.</p>
              <label for="ctx-ob-cloud-url">Endpoint URL<input id="ctx-ob-cloud-url" type="url" placeholder="https://api.openai.com/v1/embeddings" /></label>
              <label for="ctx-ob-cloud-model">Model<input id="ctx-ob-cloud-model" type="text" placeholder="text-embedding-3-small" /></label>
              <label for="ctx-ob-cloud-key-env">API key environment variable name<input id="ctx-ob-cloud-key-env" type="text" placeholder="OPENAI_API_KEY" autocomplete="off" /></label>
              <p id="ctx-ob-key-status" class="ob-status">Checking environment</p>
              <p class="meta">Enter the variable name only. AICX reads the key from its server environment.</p>
            </div>
            <p class="meta">Config: <code id="ctx-ob-config-path">Checking…</code></p>
          </article>
          <article class="ob-pillar-card" id="ctx-ob-services" role="tabpanel" tabindex="0" hidden>
            <h2 id="ctx-ob-services-title">Runtime Services &amp; MCP Client Wiring</h2>
            <p><code>com.loctree.aicx.mcp</code> · <code id="ctx-ob-mcp-address">127.0.0.1:8044</code> <span id="ctx-ob-mcp-status" class="ob-status">Checking</span></p>
            <p><code>com.loctree.aicx.reindex</code> <span id="ctx-ob-reindex-status" class="ob-status">Checking</span></p>
            <label class="ob-check"><input id="ctx-ob-install-services" type="checkbox" checked />Ensure MCP background service is installed</label>
            <label class="ob-check"><input id="ctx-ob-install-reindex" type="checkbox" checked />Install the background reindex schedule</label>
            <p class="meta">Select detected clients to wire AICX in their MCP configuration.</p>
            <div id="ctx-ob-mcp-clients" class="ob-client-list"></div>
          </article>
          <article class="ob-pillar-card" id="ctx-ob-finish" role="tabpanel" tabindex="0" hidden>
            <h2 id="ctx-ob-finish-title">Materialize Catalog &amp; Index</h2>
            <div class="ob-counts">
              <p><strong id="ctx-ob-catalog-count">—</strong> catalog sessions</p>
              <p><strong id="ctx-ob-index-count">—</strong> indexed documents</p>
            </div>
            <p>Save your choices and build the initial index from your discovered sessions.</p>
            <button id="ctx-ob-complete-btn" class="ob-primary" type="button" disabled>Complete Setup &amp; Build Index</button>
            <progress id="ctx-ob-progress" aria-label="Building catalog and index" hidden></progress>
            <p id="ctx-ob-finish-status" class="meta" role="status" aria-live="polite">Load setup status before continuing.</p>
          </article>
          <footer class="ob-nav" hidden>
            <button id="ctx-ob-back" type="button">Back</button>
            <span class="meta" id="ctx-ob-position"></span>
            <button id="ctx-ob-next" class="ob-primary" type="button">Next</button>
          </footer>
        </section>
        <section class="layout" id="ctx-layout">
          <aside class="list-pane">
            <div id="ctx-summary" class="summary"></div>
            <div id="ctx-list" class="result-list"></div>
          </aside>
          <div class="resize-handle" id="ctx-resize-handle" title="Drag to resize panels"></div>
          <article class="detail-pane">
            <div class="detail-head">
              <div>
                <h2 id="ctx-detail-title">No result selected</h2>
                <p id="ctx-detail-meta" class="detail-meta"></p>
              </div>
              <div class="detail-actions">
                <button id="ctx-expand" type="button" title="Expand full content">Expand</button>
                <button id="ctx-copy-path" type="button">Copy Path</button>
              </div>
            </div>
            <div id="ctx-detail-content" class="detail-content">Open a session.</div>
            <details class="assumptions">
              <summary>Assumptions</summary>
              <ul id="ctx-assumptions"></ul>
            </details>
          </article>
        </section>
      </div>
    </main>
  </div>

  <script>{}</script>
  <script>if('serviceWorker' in navigator)navigator.serviceWorker.register('/service-worker.js');</script>
</body>
</html>
"##,
        html_escape(&title),
        assets::DASHBOARD_CSS,
        format_args!(
            "{}\n{}\n{}",
            result_format_bootstrap(),
            assets::DASHBOARD_INLINE_MARKDOWN_SCRIPT,
            assets::DASHBOARD_SERVER_SCRIPT
        ),
        access_line = access_line,
        onboarding_card = onboarding_card,
        AICX_MARK_SVG = AICX_MARK_SVG,
    )
}

fn render_dashboard_html(payload: &DashboardPayload, title: &str) -> Result<String> {
    let title = crate::redact::redact_secrets(title);
    let mut value =
        serde_json::to_value(payload).context("Failed to serialize dashboard payload")?;
    crate::redact::redact_json_value(&mut value);
    let payload_json = value
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026")
        .replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029");

    Ok(format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>{}</title>
  <style>{}</style>
</head>
<body class="server-dash">
  <div class="app-shell">
    <aside class="rail">
      <div class="rail-brand">
        {AICX_MARK_SVG}
        <span class="brand-word">AICX</span>
      </div>
      <p class="meta">AI Context Browser</p>
      <form class="rail-search" role="search" onsubmit="return false">
        <label class="sr" for="ctx-search">Search the corpus</label>
        <input id="ctx-search" type="search" placeholder="Search the corpus" autocomplete="off" />
      </form>
      <div class="rail-scroll">
        <div class="rail-filters">
          <select id="ctx-project"><option value="">All projects</option></select>
          <select id="ctx-agent"><option value="">All agents/sources</option></select>
          <select id="ctx-kind"><option value="">All kinds</option></select>
        </div>
        <section class="studio" id="ctx-studio">
          <details class="studio-card" id="ctx-onboarding">
            <summary>Start here</summary>
            <p class="meta">Type the phrases you actually use, one per line. Save stores them on this machine. If the background service is missing, Save installs it.</p>
            <label class="meta" for="ctx-onboarding-phrases">Phrases you type, one per line</label>
            <textarea id="ctx-onboarding-phrases" rows="4" spellcheck="false" placeholder="I want this&#10;do not ship that"></textarea>
            <button id="ctx-onboarding-save" type="button">Save</button>
            <p id="ctx-onboarding-status" class="meta"></p>
          </details>
          <details class="studio-card">
            <summary>Phrases</summary>
            <p class="meta">One list. Intent, task, decision, and the rest. Saved to this machine.</p>
            <textarea id="ctx-phrases" rows="8" spellcheck="false"></textarea>
            <button id="ctx-phrases-save" type="button">Save phrases</button>
            <p id="ctx-phrases-status" class="meta"></p>
          </details>
          <div class="studio-card studio-index">
            <button id="ctx-index" type="button">Build index</button>
            <p id="ctx-index-status" class="meta"></p>
          </div>
        </section>
      </div>
    </aside>
    <main class="stage">
      <header class="stage-top">
        <div>
          <p class="eyebrow">Corpus</p>
          <p class="stage-title">Search -> List -> Content | {}</p>
          <p class="meta">Generated {}</p>
        </div>
        <div class="header-stats">
          <div class="stat"><strong>{}</strong><span>sessions</span></div>
          <div class="stat"><strong>{}</strong><span>projects</span></div>
          <div class="stat"><strong>{}</strong><span>days</span></div>
        </div>
      </header>
      <div class="main-body">
        <section class="layout" id="ctx-layout">
          <aside class="list-pane">
            <div id="ctx-summary" class="summary"></div>
            <div id="ctx-list" class="result-list"></div>
          </aside>
          <div class="resize-handle" id="ctx-resize-handle" title="Drag to resize panels"></div>
          <article class="detail-pane">
            <div class="detail-head">
              <div>
                <h2 id="ctx-detail-title">No result selected</h2>
                <p id="ctx-detail-meta" class="detail-meta"></p>
              </div>
              <div class="detail-actions">
                <button id="ctx-expand" type="button" title="Expand full content">Expand</button>
                <button id="ctx-copy-path" type="button">Copy Path</button>
              </div>
            </div>
            <p id="ctx-detail-path" class="detail-path"></p>
            <p id="ctx-detail-preview" class="detail-preview"></p>
            <pre id="ctx-detail-content" class="detail-content"></pre>
            <details class="assumptions">
              <summary>Assumptions</summary>
              <ul id="ctx-assumptions"></ul>
            </details>
          </article>
        </section>
      </div>
    </main>
  </div>

  <script id="ctx-data" type="application/json">{}</script>
  <script>{}</script>
  <script>{}</script>
</body>
</html>
"#,
        html_escape(&title),
        assets::DASHBOARD_CSS,
        html_escape(&crate::redact::redact_secrets(&payload.aicx_home)),
        html_escape(&payload.generated_at),
        payload.stats.total_files,
        payload.stats.total_projects,
        payload.stats.total_days,
        payload_json,
        result_format_bootstrap(),
        assets::DASHBOARD_SCRIPT,
        AICX_MARK_SVG = AICX_MARK_SVG,
    ))
}

fn result_format_bootstrap() -> String {
    format!(
        "window.AICX_RESULT_FORMAT={{bodyPreviewChars:{},listSnippetChars:{}}};",
        crate::result_format::RESULT_BODY_PREVIEW_CHARS,
        crate::result_format::RESULT_LIST_SNIPPET_CHARS
    )
}

fn html_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}
