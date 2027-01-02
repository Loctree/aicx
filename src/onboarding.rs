//! First `aicx` after install opens the dashboard on 127.0.0.1:8044.
//!
//! Onboarding finishes by writing the existing stores: `intent_phrases.toml`,
//! `[embedder]` in `config.toml`, the native loopback service, the reindex
//! schedule, and the `aicx` entry of each MCP client the person selected. It
//! does not run from npm. What's new is the current CHANGELOG section, the same
//! body `make release-prepare` writes to `dist/release-notes.md`.
//!
//! [`inspect_onboarding_readiness`] reads those stores back from this machine,
//! and [`discover_phrase_suggestions`] reads what this person actually typed.
//! Neither one invents a query, a session, or a default it cannot show.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};

use crate::session_catalog::AgentKind;

/// Bound for waiting until 127.0.0.1 accepts before opening the browser.
const LOOPBACK_READY_BUDGET: Duration = Duration::from_secs(5);

/// Carried inside the binary. npm install does not run this; a bare `aicx` does.
const EMBEDDED_MCP_SERVICE_INSTALLER: &str = include_str!("../tools/install-mcp-service.sh");
const EMBEDDED_LINUX_SERVICE_INSTALLER: &str =
    include_str!("../tools/install-mcp-service-linux.sh");
const EMBEDDED_WINDOWS_SERVICE_INSTALLER: &str = include_str!("../tools/install-mcp-service.ps1");
/// `tools/install-mcp-service.sh` finds its sibling through `$(dirname "$0")`,
/// which is the working directory under `bash -s`. The schedule has to travel
/// on its own for a binary installed without the `tools/` tree.
const EMBEDDED_REINDEX_SCHEDULE_INSTALLER: &str =
    include_str!("../tools/install-reindex-schedule.sh");
/// `bash -s` has no sibling `tools/` directory. The schedule installer finds
/// this helper through `AICX_PLIST_SECRET_HELPER`.
const EMBEDDED_PLIST_SECRET_HELPER: &str = include_str!("../tools/plist_secret_migrate.py");

struct ReindexSecretHelper(PathBuf);

impl Drop for ReindexSecretHelper {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn materialize_reindex_secret_helper() -> std::io::Result<ReindexSecretHelper> {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(std::io::Error::other)?
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "aicx-plist-secret-migrate-{}-{nanos}.py",
        std::process::id()
    ));
    std::fs::write(&path, EMBEDDED_PLIST_SECRET_HELPER)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(error) = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&path);
            return Err(error);
        }
    }
    Ok(ReindexSecretHelper(path))
}
const CHANGELOG: &str = include_str!("../CHANGELOG.md");

pub const DASHBOARD_URL: &str = "http://127.0.0.1:8044/";
const SERVICE_ERROR_REL: &str = "state/service-install-error";
const WHATS_NEW_OFFERED_REL: &str = "state/whats-new-offered";
const WHATS_NEW_ACKED_REL: &str = "state/whats-new-acked";
const INDEX_PENDING_REL: &str = "state/onboarding-index-pending";
const INDEX_NOTICE_REL: &str = "state/onboarding-index-notice";
const INDEX_ERROR_REL: &str = "state/onboarding-index-error";
const REINDEX_UNIT_REL: &str = "Library/LaunchAgents/com.loctree.aicx.reindex.plist";

/// Same hot window `aicx index` refreshes before it parses.
const INDEX_CENSUS_WINDOW: Duration = Duration::from_secs(48 * 60 * 60);

const DEFAULT_CLOUD_URL: &str = "https://api.openai.com/v1/embeddings";
const DEFAULT_CLOUD_MODEL: &str = "text-embedding-3-small";
const DEFAULT_CLOUD_API_KEY_ENV: &str = "OPENAI_API_KEY";

/// Readiness counts directory entries without `stat`, so it stays cheap on a
/// corpus of 85 000 files. Past either cap the row says `session_files_truncated`.
const SOURCE_FILE_CAP: usize = 2_000;
const SOURCE_ENTRY_CAP: usize = 20_000;
const SOURCE_WALK_DEPTH: usize = 8;

const SUGGESTION_SESSION_CAP: usize = 200;
const SUGGESTION_UTTERANCE_CAP: usize = 8_000;
const SUGGESTION_BUDGET: Duration = Duration::from_millis(2_500);
/// Enough for the opening turns of a session and small enough to parse inside
/// the budget. Active sessions run to many megabytes; their head still parses.
const SUGGESTION_HEAD_BYTES: u64 = 256 * 1024;
const RECENT_WALK_DEPTH: usize = 5;
const RECENT_DIR_FANOUT: usize = 16;
const RECENT_DIR_ENTRY_CAP: usize = 2_048;
/// A longer message is a worker prompt or a paste, not how this person talks.
const UTTERANCE_MESSAGE_BYTE_CAP: usize = 4_000;
const UTTERANCE_MESSAGE_LINE_CAP: usize = 12;
const UTTERANCE_LINE_CHAR_CAP: usize = 400;
const MATCHED_SAMPLE_CAP: usize = 16;
const MATCHED_SAMPLES_PER_TYPE: usize = 4;
const CANDIDATE_OPENER_CAP: usize = 24;
const EXCERPT_CHAR_CAP: usize = 160;
const PREVIEW_LINE_CAP: usize = 200;
const PREVIEW_LINE_CHAR_CAP: usize = 2_000;
const PHRASE_CHAR_CAP: usize = 120;
const INDEX_ERROR_CHAR_CAP: usize = 500;

/// `[section].key` for each phrase list onboarding reads and extends.
const PHRASE_CATEGORIES: [(&str, &str); 5] = [
    ("intent", "keywords"),
    ("task", "action_heads"),
    ("decision", "policy"),
    ("requirement", "markers"),
    ("question", "markers"),
];

/// The clients onboarding may wire. Paths come only from this table, never from
/// a request.
#[derive(Debug, Clone, Copy)]
struct McpClientSpec {
    id: &'static str,
    label: &'static str,
    /// Files this client reads MCP servers from, relative to the user's home.
    /// The first one is the path reported to the dashboard.
    config_rels: &'static [&'static str],
    format: McpConfigFormat,
    /// Keys that already count as wired when they hold our endpoint.
    accepted_url_keys: &'static [&'static str],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpConfigFormat {
    Json,
    Toml,
}

/// The files each client really reads (not a `settings.json` it ignores).
static MCP_CLIENTS: [McpClientSpec; 4] = [
    // Claude Code keeps user-scope MCP servers in `~/.claude.json`.
    McpClientSpec {
        id: "claude",
        label: "Claude Code",
        config_rels: &[".claude.json"],
        format: McpConfigFormat::Json,
        accepted_url_keys: &["url"],
    },
    // Codex reads `[mcp_servers.aicx]` from `~/.codex/config.toml`.
    McpClientSpec {
        id: "codex",
        label: "OpenAI Codex",
        config_rels: &[".codex/config.toml"],
        format: McpConfigFormat::Toml,
        accepted_url_keys: &["url"],
    },
    // Gemini CLI: `httpUrl` selects Streamable HTTP, `url` alone would be SSE.
    McpClientSpec {
        id: "gemini",
        label: "Gemini CLI",
        config_rels: &[".gemini/settings.json"],
        format: McpConfigFormat::Json,
        accepted_url_keys: &["httpUrl"],
    },
    // Antigravity keeps HTTP servers as `{ "serverUrl", "disabled" }` on disk,
    // in two places depending on the build.
    McpClientSpec {
        id: "agy",
        label: "Antigravity (AGY)",
        config_rels: &[
            ".gemini/config/mcp_config.json",
            ".gemini/antigravity/mcp_config.json",
        ],
        format: McpConfigFormat::Json,
        accepted_url_keys: &["serverUrl"],
    },
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstStart {
    Opened(FirstStartReport),
    AlreadyConfigured,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstStartReport {
    pub dashboard_url: String,
    pub service: String,
}

impl FirstStartReport {
    pub fn render(&self) -> String {
        format!(
            "aicx onboarding\nOpen the dashboard: {url}\nType the phrases you use. Save stores them on this machine and installs the background service when it is missing.\nService: {service}\nSearch still works if that install fails: aicx search '<query>'\n",
            url = self.dashboard_url,
            service = self.service,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceInstall {
    /// macOS LaunchAgent. This variant is launchd, and only launchd.
    Installed,
    /// Linux systemd or Windows service. Not a LaunchAgent.
    NativeInstalled,
    Skipped {
        reason: String,
    },
    Failed {
        reason: String,
    },
}

impl ServiceInstall {
    pub fn summary(&self) -> String {
        match self {
            Self::Installed => "launchd LaunchAgent installed (com.loctree.aicx.mcp)".to_string(),
            Self::NativeInstalled => {
                format!("native service installed on {}", std::env::consts::OS)
            }
            Self::Skipped { reason } => format!("skipped: {reason}"),
            Self::Failed { reason } => format!("failed: {reason}"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct InstallOptions {
    pub dry_run: bool,
    pub platform_is_macos: bool,
    pub script: Option<PathBuf>,
    pub bin: Option<PathBuf>,
    pub port: u16,
}

impl InstallOptions {
    pub fn from_env() -> Self {
        Self {
            dry_run: env_flag("AICX_ONBOARDING_DRY_RUN"),
            platform_is_macos: cfg!(target_os = "macos"),
            script: locate_service_installer(),
            bin: std::env::current_exe().ok(),
            port: std::env::var("AICX_MCP_PORT")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(8044),
        }
    }
}

/// ProgramArguments the loopback HTTP service must run (LaunchAgent / `aicx serve`).
///
/// Host is always `127.0.0.1` (never `0.0.0.0`). Bearer auth is always
/// enforced (the retired `--no-require-auth` opt-out is never emitted); the
/// token lives in `<AICX_HOME>/auth-token`, never in the service definition.
/// Index maintenance remains separate; the compatibility flag makes the
/// reader-only ownership explicit even against older binaries.
pub fn loopback_http_argv(port: u16) -> Vec<String> {
    vec![
        "--transport".into(),
        "http".into(),
        "--host".into(),
        "127.0.0.1".into(),
        "--port".into(),
        port.to_string(),
        "--no-auto-refresh".into(),
    ]
}

/// How production invokes `tools/install-mcp-service.sh` without spawning it.
///
/// When `InstallOptions.script` points at a real file, argv is that path under
/// `bash`. Otherwise stdin carries the embedded copy (`bash -s`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallerInvocation {
    pub program: &'static str,
    pub args: Vec<std::ffi::OsString>,
    pub stdin_embedded: bool,
    pub port: u16,
}

/// Resolve the macOS service installer command the survey save would run.
pub fn resolve_macos_installer_invocation(options: &InstallOptions) -> InstallerInvocation {
    if let Some(script_path) = options.script.as_ref().filter(|path| path.is_file()) {
        return InstallerInvocation {
            program: "bash",
            args: vec![script_path.as_os_str().to_os_string()],
            stdin_embedded: false,
            port: options.port,
        };
    }
    InstallerInvocation {
        program: "bash",
        args: vec![std::ffi::OsString::from("-s")],
        stdin_embedded: true,
        port: options.port,
    }
}

pub fn package_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn phrases_missing(home: &Path) -> bool {
    !home.join("intent_phrases.toml").is_file()
}

pub fn embedder_backend(home: &Path) -> Option<String> {
    let path = home.join("config.toml");
    let raw = std::fs::read_to_string(path).ok()?;
    let value: toml::Value = toml::from_str(&raw).ok()?;
    value
        .get("embedder")
        .and_then(|embedder| embedder.get("backend"))
        .and_then(|backend| backend.as_str())
        .map(str::trim)
        .filter(|backend| matches!(*backend, "gguf" | "auto" | "cloud"))
        .map(str::to_string)
}

/// Persist the embedder choice in the existing `config.toml`.
///
/// Local GGUF is the preselected backend. A cloud URL is optional and an API
/// key is not required to finish.
pub fn write_embedder_choice(home: &Path, backend: &str, cloud_url: Option<&str>) -> Result<()> {
    if !matches!(backend, "gguf" | "auto" | "cloud") {
        anyhow::bail!("embedder backend must be gguf, auto, or cloud");
    }
    // Basename is a fixed constant under operator-owned AICX_HOME (not request input).
    let path = home.join("config.toml");
    anyhow::ensure!(
        path.file_name().and_then(|name| name.to_str()) == Some("config.toml"),
        "refusing unexpected config path"
    );
    let raw = if path.is_file() {
        crate::sanitize::read_to_string_validated(&path)?
    } else {
        String::new()
    };
    let config: toml::Value = toml::from_str(&raw)?;
    let mut updated = config.clone();
    let embedder = updated
        .as_table_mut()
        .context("config.toml must be a table")?
        .entry("embedder")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .context("[embedder] must be a table")?;
    embedder.insert("backend".to_string(), backend.into());
    if backend != "cloud" {
        embedder.entry("profile").or_insert_with(|| "base".into());
    }
    let cloud_url = cloud_url.map(str::trim).filter(|url| !url.is_empty());
    let edit_cloud = backend == "cloud" && cloud_url.is_some();
    if edit_cloud && let Some(url) = cloud_url {
        let cloud = embedder
            .entry("cloud")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .context("[embedder.cloud] must be a table")?;
        cloud.insert("url".to_string(), url.into());
    }
    if let Some(rendered) = render_embedder_tables(&raw, &config, &updated, edit_cloud)? {
        write_user_file(&path, rendered.as_bytes())
            .with_context(|| format!("write {}", path.display()))?;
    }
    Ok(())
}

/// True for environment variable names that carry a credential
/// (`*_API_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, or the bare words).
/// Such names must never appear in a service definition; they belong in
/// `<AICX_HOME>/secrets.env`.
pub fn is_secret_env_key(name: &str) -> bool {
    let upper = name.trim().to_ascii_uppercase();
    ["API_KEY", "TOKEN", "SECRET", "PASSWORD"]
        .iter()
        .any(|word| {
            upper == *word
                || upper
                    .strip_suffix(word)
                    .is_some_and(|prefix| prefix.ends_with('_'))
        })
}

/// Secret-named environment keys declared in a launchd plist (`<key>NAME</key>`)
/// or a systemd unit (`Environment=NAME=value`). Names only, never values.
pub fn service_definition_secret_env_keys(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<key>") {
        let after = &rest[start + "<key>".len()..];
        let Some(end) = after.find("</key>") else {
            break;
        };
        let name = after[..end].trim();
        if is_secret_env_key(name) && !keys.iter().any(|known: &String| known == name) {
            keys.push(name.to_string());
        }
        rest = &after[end + "</key>".len()..];
    }
    for line in text.lines() {
        let Some(assignments) = line.trim().strip_prefix("Environment=") else {
            continue;
        };
        for token in assignments.split_whitespace() {
            let token = token.trim_matches('"').trim_matches('\'');
            if let Some((name, _value)) = token.split_once('=')
                && is_secret_env_key(name)
                && !keys.iter().any(|known| known == name)
            {
                keys.push(name.to_string());
            }
        }
    }
    keys
}

pub fn service_definition_meets_contract(text: &str) -> bool {
    let has = |needle: &str| text.contains(needle);
    has("--transport")
        && has("http")
        && has("--host")
        && has("127.0.0.1")
        && has("--port")
        && !has("--no-require-auth")
        && service_definition_secret_env_keys(text).is_empty()
        && !has("--experimental-auto-refresh")
        && !text.contains("--transport\n    <string>stdio")
        && !text.contains("--transport stdio")
        && !text.contains("\"stdio\"")
}

pub fn service_error(home: &Path) -> Option<String> {
    let text = std::fs::read_to_string(home.join(SERVICE_ERROR_REL)).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn write_service_error(home: &Path, error: Option<&str>) {
    let path = home.join(SERVICE_ERROR_REL);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    match error.map(str::trim).filter(|text| !text.is_empty()) {
        Some(text) => {
            let _ = std::fs::write(path, format!("{text}\n"));
        }
        None => {
            let _ = std::fs::remove_file(path);
        }
    }
}

pub fn service_meets_contract(home: &Path) -> bool {
    if service_error(home).is_some() {
        return false;
    }
    let Some(text) = read_service_definition() else {
        return false;
    };
    let _ = home;
    service_definition_meets_contract(&text)
}

pub fn survey_required(phrases_missing: bool, embedder: Option<&str>, service_ok: bool) -> bool {
    phrases_missing || embedder.is_none() || !service_ok
}

pub fn needs_full_survey(home: &Path) -> bool {
    survey_required(
        phrases_missing(home),
        embedder_backend(home).as_deref(),
        service_meets_contract(home),
    )
}

fn read_service_definition() -> Option<String> {
    if let Some(path) = std::env::var_os("AICX_SERVICE_UNIT") {
        return std::fs::read_to_string(path).ok();
    }
    let path = match std::env::consts::OS {
        "macos" => user_home()?.join("Library/LaunchAgents/com.loctree.aicx.mcp.plist"),
        "linux" => systemd_user_dir()?.join("aicx-mcp.service"),
        "windows" => user_home()?.join("AppData/Local/aicx/aicx-mcp-service.xml"),
        _ => return None,
    };
    let text = std::fs::read_to_string(path).ok()?;
    // Legacy SCM records described a console app that cannot run as a service.
    if cfg!(target_os = "windows") && !text.contains("<Task") {
        return None;
    }
    Some(text)
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
}

fn systemd_user_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| user_home().map(|home| home.join(".config")))?;
    Some(base.join("systemd/user"))
}

pub fn release_notes_body(changelog: &str, version: &str) -> String {
    let header = format!("## [{version}]");
    let Some(start) = changelog.find(&header) else {
        return "No detailed release notes were recorded for this version.".to_string();
    };
    let after = &changelog[start + header.len()..];
    let body = after
        .find("\n## [")
        .map(|index| &after[..index])
        .unwrap_or(after);
    let body = body
        .trim()
        .trim_start_matches(|ch: char| ch == '-' || ch.is_whitespace());
    let body = body.trim();
    if body.is_empty() {
        "No detailed release notes were recorded for this version.".to_string()
    } else {
        body.to_string()
    }
}

pub fn current_release_notes() -> String {
    if let Some(path) = std::env::var_os("AICX_RELEASE_NOTES")
        && let Ok(text) = std::fs::read_to_string(path)
    {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    release_notes_body(CHANGELOG, package_version())
}

pub fn whats_new_acked(home: &Path) -> bool {
    std::fs::read_to_string(home.join(WHATS_NEW_ACKED_REL))
        .ok()
        .is_some_and(|text| text.trim() == package_version())
}

pub fn ack_whats_new(home: &Path) -> Result<()> {
    write_state_line(home, WHATS_NEW_ACKED_REL, package_version())
}

fn whats_new_offered(home: &Path) -> bool {
    std::fs::read_to_string(home.join(WHATS_NEW_OFFERED_REL))
        .ok()
        .is_some_and(|text| text.trim() == package_version())
}

fn offer_whats_new(home: &Path) -> Result<()> {
    write_state_line(home, WHATS_NEW_OFFERED_REL, package_version())
}

pub const MARKER_REL: &str = "state/first-run-complete";

pub fn needs_onboarding(home: &Path) -> bool {
    !home.join(MARKER_REL).is_file() && !home.join("config.toml").is_file()
}

pub fn mark_complete(home: &Path) -> Result<()> {
    write_state_line(home, MARKER_REL, "first-run-complete")
}

fn write_state_line(home: &Path, rel: &str, line: &str) -> Result<()> {
    let path = home.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, format!("{line}\n"))?;
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortListener {
    pub pid: u32,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForeignListener {
    pub pid: u32,
    pub command: String,
    pub occupied_port: u16,
    pub alternate_port: u16,
}

impl ForeignListener {
    pub fn instructions(&self) -> String {
        format!(
            "port {occupied} is used by {command} (pid {pid}). AICX left that process running.\n\nFree {occupied} yourself:\n  kill {pid}\n\nInstall the AICX service on {alt} instead. The dashboard and MCP share that port:\n  AICX_MCP_PORT={alt} aicx\n",
            occupied = self.occupied_port,
            command = self.command,
            pid = self.pid,
            alt = self.alternate_port,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortPlan {
    pub port: u16,
    pub replaced_own_service: bool,
    pub foreign: Option<ForeignListener>,
}

impl PortPlan {
    fn keep(port: u16) -> Self {
        Self {
            port,
            replaced_own_service: false,
            foreign: None,
        }
    }
}

pub fn is_our_aicx_process(command: &str) -> bool {
    let lower = command.to_ascii_lowercase();
    if lower.contains("aicx-mcp") || lower.contains("com.loctree.aicx.mcp") {
        return true;
    }
    command.split_whitespace().any(|word| {
        let word = word.trim_matches(|ch: char| matches!(ch, '"' | '\'' | ','));
        word == "aicx"
            || word.ends_with("/aicx")
            || word.ends_with("\\aicx")
            || word.ends_with("/aicx-mcp")
            || word.ends_with("\\aicx-mcp")
    })
}

pub fn choose_service_port(listeners: &[PortListener], preferred: u16, busy: &[u16]) -> PortPlan {
    if listeners.is_empty()
        || listeners
            .iter()
            .all(|listener| is_our_aicx_process(&listener.command))
    {
        return PortPlan {
            port: preferred,
            replaced_own_service: !listeners.is_empty(),
            foreign: None,
        };
    }
    let foreign = listeners
        .iter()
        .find(|listener| !is_our_aicx_process(&listener.command))
        .expect("foreign listener");
    let alternate = (preferred.saturating_add(1)..)
        .take(64)
        .find(|port| *port != preferred && !busy.contains(port))
        .unwrap_or(preferred.saturating_add(1));
    PortPlan {
        port: alternate,
        replaced_own_service: false,
        foreign: Some(ForeignListener {
            pid: foreign.pid,
            command: foreign.command.clone(),
            occupied_port: preferred,
            alternate_port: alternate,
        }),
    }
}

fn resolve_service_port(preferred: u16) -> PortPlan {
    let listeners = listeners_on_port(preferred);
    let mut busy = Vec::new();
    if listeners
        .iter()
        .any(|listener| !is_our_aicx_process(&listener.command))
    {
        let mut candidate = preferred.saturating_add(1);
        for _ in 0..64 {
            if listeners_on_port(candidate).is_empty() {
                break;
            }
            busy.push(candidate);
            candidate = candidate.saturating_add(1);
        }
    }
    choose_service_port(&listeners, preferred, &busy)
}

fn listens_on_port(name: &str, port: u16) -> bool {
    let local = name.split("->").next().unwrap_or(name);
    local.ends_with(&format!(":{port}"))
}

fn listeners_on_port(port: u16) -> Vec<PortListener> {
    let output = Command::new("lsof")
        .args(["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpcn"])
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let mut listeners = Vec::new();
    let mut pid = 0u32;
    let mut command = String::new();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix('p') {
            pid = rest.parse().unwrap_or(0);
            command.clear();
        } else if let Some(rest) = line.strip_prefix('c') {
            command = rest.to_string();
        } else if let Some(rest) = line.strip_prefix('n')
            && listens_on_port(rest, port)
            && pid != 0
        {
            let full = process_command(pid).unwrap_or_else(|| command.clone());
            listeners.push(PortListener { pid, command: full });
        }
    }
    listeners
}

fn process_command(pid: u32) -> Option<String> {
    let output = Command::new("ps")
        .args(["-p", &pid.to_string(), "-o", "command="])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if text.is_empty() { None } else { Some(text) }
}

enum PortOccupancy {
    Free,
    Ours,
    Foreign(PortListener),
}

fn classify_port(port: u16) -> PortOccupancy {
    let listeners = listeners_on_port(port);
    if listeners.is_empty() {
        PortOccupancy::Free
    } else if listeners
        .iter()
        .all(|listener| is_our_aicx_process(&listener.command))
    {
        PortOccupancy::Ours
    } else {
        PortOccupancy::Foreign(
            listeners
                .into_iter()
                .find(|listener| !is_our_aicx_process(&listener.command))
                .expect("foreign listener"),
        )
    }
}

pub fn dashboard_url_for(port: u16) -> String {
    format!("http://127.0.0.1:{port}/")
}

pub fn maybe_first_start() -> Result<FirstStart> {
    let home = crate::aicx_home::resolve()?;
    if !bare_start_opens_dashboard(&home) {
        return Ok(FirstStart::AlreadyConfigured);
    }
    let survey = needs_full_survey(&home);
    let home = crate::aicx_home::ensure()?;
    open_first_start(&home, survey, InstallOptions::from_env())
}

/// Open the dashboard for this run.
///
/// Opening it finishes nothing. The completion marker belongs to the save that
/// finished onboarding, in [`apply_onboarding_request`].
fn open_first_start(home: &Path, survey: bool, mut options: InstallOptions) -> Result<FirstStart> {
    let plan = if options.dry_run {
        PortPlan::keep(options.port)
    } else {
        resolve_service_port(options.port)
    };
    options.port = plan.port;
    if let Some(foreign) = &plan.foreign {
        println!("{}", foreign.instructions());
    }
    let service = if survey {
        bring_service_onto_contract(home, &options)
    } else {
        ServiceInstall::Skipped {
            reason: "service already matches the loopback contract".to_string(),
        }
    };
    let url = dashboard_url_for(plan.port);
    let gui = gui_available();
    let loopback_ready = if options.dry_run {
        false
    } else {
        match ensure_loopback_server(plan.port) {
            Ok(()) => true,
            Err(err) => {
                write_service_error(home, Some(&err.to_string()));
                // Reason first, then the URL below — never open a dead page.
                println!("{err}");
                false
            }
        }
    };
    println!("{url}");
    if should_open_dashboard(gui, options.dry_run, loopback_ready) {
        // A missing browser is not a failure. The URL is already printed.
        let _ = open_dashboard(&url);
    }
    if !survey {
        offer_whats_new(home)?;
    }
    Ok(FirstStart::Opened(FirstStartReport {
        dashboard_url: url,
        service: service.summary(),
    }))
}

/// After this version is configured, bare `aicx` is the short CLI help.
///
/// It does not open a browser and it does not launch `aicx wizard`.
/// The browser opens only for first configuration and for What's new.
pub fn steady_state_opens_browser() -> bool {
    false
}

pub fn bare_start_opens_dashboard(home: &Path) -> bool {
    if needs_full_survey(home) || !whats_new_offered(home) {
        return true;
    }
    steady_state_opens_browser()
}

pub fn dashboard_url() -> String {
    let host = std::env::var("AICX_MCP_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("AICX_MCP_PORT").unwrap_or_else(|_| "8044".to_string());
    format!("http://{host}:{port}/")
}

pub fn install_launch_agent(options: &InstallOptions) -> ServiceInstall {
    if options.dry_run {
        return ServiceInstall::Skipped {
            reason: "dry-run; native service installer was not executed".to_string(),
        };
    }
    match std::env::consts::OS {
        "macos" if options.platform_is_macos => run_embedded_installer(
            "bash",
            &["-s"],
            EMBEDDED_MCP_SERVICE_INSTALLER,
            options,
            true,
        ),
        "linux" if !options.platform_is_macos => run_embedded_installer(
            "bash",
            &["-s"],
            EMBEDDED_LINUX_SERVICE_INSTALLER,
            options,
            true,
        ),
        "windows" if !options.platform_is_macos => run_embedded_installer(
            "powershell",
            &["-NoProfile", "-Command", "-"],
            EMBEDDED_WINDOWS_SERVICE_INSTALLER,
            options,
            true,
        ),
        "macos" => ServiceInstall::Skipped {
            reason: "dry platform override; launchd was not started".to_string(),
        },
        other => ServiceInstall::Failed {
            reason: format!(
                "native service was not installed on {other}. Search still works with `aicx search`."
            ),
        },
    }
}

fn run_embedded_installer(
    program: &str,
    args: &[&str],
    script: &str,
    options: &InstallOptions,
    _use_script_path: bool,
) -> ServiceInstall {
    if let Some(script_path) = options.script.as_ref().filter(|path| path.is_file()) {
        let script = script_path.as_os_str().to_os_string();
        let args = if program == "powershell" {
            vec![
                std::ffi::OsString::from("-NoProfile"),
                std::ffi::OsString::from("-File"),
                script,
            ]
        } else {
            vec![script]
        };
        return spawn_installer(program, &args, options, None);
    }
    let os_args: Vec<std::ffi::OsString> = args.iter().map(std::ffi::OsString::from).collect();
    spawn_installer(program, &os_args, options, Some(script))
}

fn spawn_installer(
    program: &str,
    args: &[std::ffi::OsString],
    options: &InstallOptions,
    stdin_body: Option<&str>,
) -> ServiceInstall {
    let secret_helper = if stdin_body == Some(EMBEDDED_REINDEX_SCHEDULE_INSTALLER) {
        match materialize_reindex_secret_helper() {
            Ok(helper) => Some(helper),
            Err(err) => {
                return ServiceInstall::Failed {
                    reason: format!("could not prepare secret migration: {err}"),
                };
            }
        }
    } else {
        None
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .env("AICX_SKIP_MCP_CLIENTS", "1")
        .env("AICX_MCP_PORT", options.port.to_string())
        .env_remove("AICX_MCP_HOST")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(helper) = secret_helper.as_ref() {
        command.env("AICX_PLIST_SECRET_HELPER", &helper.0);
    }
    if let Some(bin) = options.bin.as_ref() {
        command.env("AICX_BIN", bin);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => {
            return ServiceInstall::Failed {
                reason: format!("could not run the native service installer: {err}"),
            };
        }
    };
    if let Some(body) = stdin_body
        && let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(body.as_bytes())
    {
        return ServiceInstall::Failed {
            reason: format!("could not send the service installer: {err}"),
        };
    }
    let output = match child.wait_with_output() {
        Ok(output) => output,
        Err(err) => {
            return ServiceInstall::Failed {
                reason: format!("native service installer did not finish: {err}"),
            };
        }
    };
    if output.status.success() {
        // `Installed` is the LaunchAgent claim. A zero exit on Linux or
        // Windows is the native service, not launchd.
        return if std::env::consts::OS == "macos" {
            ServiceInstall::Installed
        } else {
            ServiceInstall::NativeInstalled
        };
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = format!("{stdout}{stderr}").trim().to_string();
    ServiceInstall::Failed {
        reason: if detail.is_empty() {
            format!("native service installer exited {}", output.status)
        } else {
            detail
        },
    }
}

pub(crate) fn gui_available() -> bool {
    if env_flag("AICX_ONBOARDING_NO_OPEN") || std::env::var_os("CI").is_some() {
        return false;
    }
    if std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some() {
        return false;
    }
    match std::env::consts::OS {
        "linux" => {
            std::env::var_os("DISPLAY").is_some() || std::env::var_os("WAYLAND_DISPLAY").is_some()
        }
        "macos" | "windows" => true,
        _ => false,
    }
}

fn ensure_loopback_server(port: u16) -> Result<()> {
    match classify_port(port) {
        PortOccupancy::Free => {
            let bin = std::env::current_exe().context("cannot resolve aicx binary")?;
            let log_dir = crate::aicx_home::resolve()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("logs");
            std::fs::create_dir_all(&log_dir).ok();
            let log = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(log_dir.join("aicx-serve-http.log"))
                .ok();
            let mut serve_args = vec!["serve".to_string()];
            serve_args.extend(loopback_http_argv(port));
            let mut command = Command::new(bin);
            command
                .args(&serve_args)
                .stdin(Stdio::null())
                .stdout(Stdio::null());
            if let Some(log) = log {
                command.stderr(log);
            } else {
                command.stderr(Stdio::null());
            }
            command
                .spawn()
                .context("could not start the loopback dashboard on 127.0.0.1:8044")?;
        }
        PortOccupancy::Ours => {
            // Launchd (or a prior spawn) already owns the port claim — still wait
            // until TCP accept works before the browser is allowed to open.
        }
        PortOccupancy::Foreign(listener) => {
            let plan = choose_service_port(std::slice::from_ref(&listener), port, &[]);
            let Some(foreign) = plan.foreign else {
                anyhow::bail!("port {port} is already taken");
            };
            anyhow::bail!("{}", foreign.instructions());
        }
    }
    wait_until_loopback_accepts(port, LOOPBACK_READY_BUDGET)
        .with_context(|| format!("timed out waiting for 127.0.0.1:{port} to accept connections"))?;
    Ok(())
}

/// Poll until something on 127.0.0.1:`port` accepts a TCP connect, or `budget` elapses.
fn wait_until_loopback_accepts(port: u16, budget: Duration) -> Result<()> {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let deadline = Instant::now() + budget;
    let mut last_err = None;
    while Instant::now() < deadline {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(100)) {
            Ok(_) => return Ok(()),
            Err(err) => last_err = Some(err),
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    match last_err {
        Some(err) => Err(err).context(format!("127.0.0.1:{port} did not accept within {budget:?}")),
        None => anyhow::bail!("127.0.0.1:{port} did not accept within {budget:?}"),
    }
}

/// Open the OS browser only when GUI is available, not dry-run, and loopback is ready.
fn should_open_dashboard(gui: bool, dry_run: bool, loopback_ready: bool) -> bool {
    gui && !dry_run && loopback_ready
}

/// Install the existing native service unit when this machine is off-contract.
///
/// Uses `tools/install-mcp-service*.sh` (embedded or `InstallOptions.script`).
/// Does not invent a second installer.
pub fn bring_service_onto_contract(home: &Path, options: &InstallOptions) -> ServiceInstall {
    if service_meets_contract(home) {
        return ServiceInstall::Skipped {
            reason: "service already matches the loopback contract".to_string(),
        };
    }
    let outcome = install_launch_agent(options);
    match &outcome {
        ServiceInstall::Failed { reason } => write_service_error(home, Some(reason)),
        ServiceInstall::Installed | ServiceInstall::NativeInstalled => {
            write_service_error(home, None);
        }
        ServiceInstall::Skipped { .. } => {}
    }
    outcome
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnboardingApply {
    pub phrases_path: PathBuf,
    pub service: ServiceInstall,
}

/// Write survey phrases into the existing phrase file, set the local embedder
/// when none is configured, then install the native service when the unit is
/// missing or off-contract. A failed install leaves the survey required.
pub fn apply_onboarding_survey(
    home: &Path,
    current: &str,
    extra: &[String],
    options: &InstallOptions,
) -> Result<OnboardingApply, String> {
    let rendered = merge_intent_keywords(current, extra)?;
    crate::parser::intent_phrases::reload_from_str(&rendered)?;
    let phrases_path = home.join("intent_phrases.toml");
    if let Some(parent) = phrases_path.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("write:{err}"))?;
    }
    std::fs::write(&phrases_path, rendered).map_err(|err| format!("write:{err}"))?;
    if embedder_backend(home).is_none() {
        write_embedder_choice(home, "gguf", None).map_err(|err| format!("write:{err}"))?;
    }
    let service = bring_service_onto_contract(home, options);
    if let ServiceInstall::Failed { reason } = &service {
        return Err(format!("install:{reason}"));
    }
    Ok(OnboardingApply {
        phrases_path,
        service,
    })
}

/// Append operator phrases to `[intent].keywords` in the existing phrase file.
///
/// This is the onboarding survey store. It does not create a second database.
pub fn merge_intent_keywords(current: &str, extra: &[String]) -> Result<String, String> {
    let mut value: toml::Value = toml::from_str(current).map_err(|err| err.to_string())?;
    let keywords = value
        .get_mut("intent")
        .and_then(|intent| intent.get_mut("keywords"))
        .and_then(|keywords| keywords.as_array_mut())
        .ok_or_else(|| "intent.keywords is missing from intent_phrases.toml".to_string())?;
    let mut added = 0usize;
    for phrase in extra {
        let phrase = phrase.trim();
        if phrase.is_empty() {
            continue;
        }
        let already = keywords.iter().any(|item| item.as_str() == Some(phrase));
        if !already {
            keywords.push(toml::Value::String(phrase.to_string()));
            added += 1;
        }
    }
    if added == 0 {
        return Err("add at least one new intent phrase".to_string());
    }
    toml::to_string_pretty(&value).map_err(|err| err.to_string())
}

// ── Embedder choice ─────────────────────────────────────────────────

/// What the person chose for `[embedder]`.
///
/// `profile` stays a string so this writer accepts the contract's names without
/// depending on the enum that reads them back.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct EmbedderOnboardingSelection {
    pub backend: String,
    pub profile: String,
    pub cloud_url: String,
    pub cloud_model: String,
    pub cloud_api_key_env: String,
}

/// One spelling reaches `config.toml`, whichever name the page sent.
fn canonical_embedder_profile(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "base" | "0.6b" | "f2llm-0.6b" => Some("base"),
        "dev" | "1.7b" | "f2llm-1.7b" => Some("dev"),
        "premium" | "1.7b-q6" => Some("premium"),
        "large" | "pro" | "4b" | "f2llm-4b" => Some("large"),
        "max" | "ultra" | "8b" | "f2llm-8b" => Some("max"),
        _ => None,
    }
}

/// A key pasted into the URL would land in a plain config file.
fn valid_cloud_url(url: &str) -> bool {
    let Some(rest) = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
    else {
        return false;
    };
    !rest.is_empty()
        && !rest.starts_with('/')
        && !url.contains(['@', '?', '#'])
        && !url.chars().any(|ch| ch.is_whitespace() || ch.is_control())
}

/// A key pasted into the variable name is refused, and never echoed back.
fn valid_env_var_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Render `config.toml` with this choice merged in. Writes nothing, so a bad
/// selection is refused before the first store changes.
fn render_embedder_config(
    home: &Path,
    selection: &EmbedderOnboardingSelection,
) -> Result<Option<String>> {
    let backend = match selection.backend.trim() {
        "" => "gguf",
        backend @ ("gguf" | "auto" | "cloud") => backend,
        _ => anyhow::bail!("embedder backend must be gguf, auto, or cloud"),
    };
    let profile = match selection.profile.trim() {
        "" => None,
        raw => Some(canonical_embedder_profile(raw).context(
            "embedder profile must be base, dev, premium, large, max, 0.6b, 1.7b, 1.7b-q6, 4b, or 8b",
        )?),
    };
    let cloud_url = selection.cloud_url.trim();
    anyhow::ensure!(
        cloud_url.is_empty() || valid_cloud_url(cloud_url),
        "cloud_url must be http(s) with no credentials or query string"
    );
    let cloud_model = selection.cloud_model.trim();
    anyhow::ensure!(
        !cloud_model.chars().any(char::is_control),
        "cloud_model must stay on one line"
    );
    let cloud_api_key_env = selection.cloud_api_key_env.trim();
    anyhow::ensure!(
        cloud_api_key_env.is_empty() || valid_env_var_name(cloud_api_key_env),
        "cloud_api_key_env must name an environment variable, not hold a key"
    );

    // Basename is a fixed constant under operator-owned AICX_HOME (not request input).
    let path = home.join("config.toml");
    let raw = if path.is_file() {
        crate::sanitize::read_to_string_validated(&path).context("read config.toml")?
    } else {
        String::new()
    };
    let config: toml::Value =
        toml::from_str(&raw).context("config.toml is not valid TOML; it was left untouched")?;
    let mut updated = config.clone();
    let embedder = updated
        .as_table_mut()
        .context("config.toml must be a table")?
        .entry("embedder")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
        .as_table_mut()
        .context("[embedder] must be a table")?;
    embedder.insert("backend".to_string(), backend.into());
    match profile {
        Some(profile) => {
            embedder.insert(
                "profile".to_string(),
                toml::Value::String(profile.to_string()),
            );
        }
        None if backend != "cloud" => {
            embedder
                .entry("profile")
                .or_insert_with(|| toml::Value::String("base".to_string()));
        }
        None => {}
    }
    let edit_cloud = backend == "cloud"
        || !cloud_url.is_empty()
        || !cloud_model.is_empty()
        || !cloud_api_key_env.is_empty();
    if edit_cloud {
        let cloud = embedder
            .entry("cloud")
            .or_insert_with(|| toml::Value::Table(toml::map::Map::new()))
            .as_table_mut()
            .context("[embedder.cloud] must be a table")?;
        for (key, text) in [
            ("url", cloud_url),
            ("model", cloud_model),
            ("api_key_env", cloud_api_key_env),
        ] {
            if !text.is_empty() {
                cloud.insert(key.to_string(), toml::Value::String(text.to_string()));
            }
        }
        if backend == "cloud" {
            for required in ["url", "model"] {
                anyhow::ensure!(
                    cloud
                        .get(required)
                        .and_then(toml::Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty()),
                    "the cloud embedder needs cloud_url and cloud_model"
                );
            }
        }
    }
    render_embedder_tables(&raw, &config, &updated, edit_cloud)
}

fn render_embedder_tables(
    raw: &str,
    config: &toml::Value,
    updated: &toml::Value,
    edit_cloud: bool,
) -> Result<Option<String>> {
    fn patch(
        text: &str,
        path: &[&str],
        old: Option<&toml::Value>,
        new: &toml::Value,
        keys: &[&str],
    ) -> Result<String> {
        let fields: Vec<_> = keys
            .iter()
            .filter_map(|&key| {
                let value = new.get(key)?;
                (old.and_then(|table| table.get(key)) != Some(value))
                    .then(|| (key, value.to_string()))
            })
            .collect();
        if fields.is_empty() && old.is_some() {
            return Ok(text.to_string());
        }
        upsert_toml_table(text, path, &fields, &[]).map_err(anyhow::Error::msg)
    }
    let old = config.get("embedder");
    let new = &updated["embedder"];
    let mut rendered = patch(raw, &["embedder"], old, new, &["backend", "profile"])?;
    if edit_cloud {
        rendered = patch(
            &rendered,
            &["embedder", "cloud"],
            old.and_then(|table| table.get("cloud")),
            &new["cloud"],
            &["url", "model", "api_key_env"],
        )?;
    }
    let parsed = toml::from_str::<toml::Value>(&rendered).ok();
    anyhow::ensure!(
        parsed.is_some_and(|parsed| parsed.to_string() == updated.to_string()),
        "config.toml could not be edited safely; it was left untouched"
    );
    Ok((rendered != raw).then_some(rendered))
}

/// Merge the canonical `[embedder]` choice into `config.toml`. Other sections
/// stay. The API key is named by its environment variable and never stored.
pub fn write_embedder_config(home: &Path, selection: &EmbedderOnboardingSelection) -> Result<()> {
    let Some(rendered) = render_embedder_config(home, selection)? else {
        return Ok(());
    };
    let path = home.join("config.toml");
    write_user_file(&path, rendered.as_bytes()).with_context(|| format!("write {}", path.display()))
}

/// Replace a file this person owns without tearing it.
///
/// The temporary copy is owner-only from its first byte, because the file may
/// hold tokens. It goes through a symlink rather than replacing it, and the
/// mode the file had before comes back after the swap.
fn write_user_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let previous = std::fs::metadata(&target)
        .ok()
        .map(|meta| meta.permissions());
    crate::legacy_archive::atomic_write::atomic_write_private(&target, bytes)?;
    if let Some(permissions) = previous {
        std::fs::set_permissions(&target, permissions)?;
    }
    Ok(())
}

// ── Reindex schedule ────────────────────────────────────────────────

fn reindex_unit_path(user_home: &Path) -> PathBuf {
    user_home.join(REINDEX_UNIT_REL)
}

fn same_path(left: &Path, right: &Path) -> bool {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(left) == canonical(right)
}

/// The job runs `aicx catalog refresh` and `aicx index`. `aicx-mcp` has neither.
fn reindex_job_binary(options: &InstallOptions) -> Option<PathBuf> {
    let bin = options.bin.as_ref()?;
    if bin.file_stem().and_then(|stem| stem.to_str()) == Some("aicx-mcp") {
        let sibling = bin.with_file_name("aicx");
        return sibling.is_file().then_some(sibling);
    }
    Some(bin.clone())
}

/// Install the background reindex schedule from the copy inside this binary.
pub fn install_reindex_schedule(home: &Path) -> ServiceInstall {
    let Some(user_home) = crate::os_user_home() else {
        return ServiceInstall::Failed {
            reason: "no home directory".to_string(),
        };
    };
    install_reindex_schedule_in(home, &user_home, &InstallOptions::from_env())
}

fn install_reindex_schedule_in(
    home: &Path,
    user_home: &Path,
    options: &InstallOptions,
) -> ServiceInstall {
    if options.dry_run {
        return ServiceInstall::Skipped {
            reason: "dry-run; the reindex schedule was not installed".to_string(),
        };
    }
    if !options.platform_is_macos || std::env::consts::OS != "macos" {
        return ServiceInstall::Skipped {
            reason: "launchd-only; run `aicx index` yourself on this platform".to_string(),
        };
    }
    // launchd starts the job without AICX_HOME, so it indexes the home a bare
    // `aicx` resolves. A schedule that updates a different home is worse than none.
    let scheduled_home = crate::aicx_home::resolve_from(None, Some(user_home)).ok();
    if !scheduled_home.is_some_and(|scheduled| same_path(&scheduled, home)) {
        return ServiceInstall::Skipped {
            reason: format!(
                "the schedule would index the default home, not {}",
                home.display()
            ),
        };
    }
    let Some(bin) = reindex_job_binary(options) else {
        return ServiceInstall::Skipped {
            reason: "no `aicx` binary next to this one; save again after install".to_string(),
        };
    };
    let options = InstallOptions {
        bin: Some(bin),
        ..options.clone()
    };
    let args = [std::ffi::OsString::from("-s")];
    match spawn_installer(
        "bash",
        &args,
        &options,
        Some(EMBEDDED_REINDEX_SCHEDULE_INSTALLER),
    ) {
        // The script exits 0 without writing when it cannot resolve the binary.
        ServiceInstall::Installed | ServiceInstall::NativeInstalled
            if !reindex_unit_path(user_home).is_file() =>
        {
            ServiceInstall::Failed {
                reason: "the schedule installer finished without writing its unit".to_string(),
            }
        }
        outcome => outcome,
    }
}

// ── MCP client wiring ───────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpWiringReport {
    /// Selected clients whose config now points at this service.
    pub wired: Vec<String>,
    /// Selected clients with no directory on this machine. Nothing was created.
    pub skipped: Vec<String>,
    /// `"<id>: <reason>"`. The client's file is exactly as it was.
    pub failed: Vec<String>,
}

fn client_mcp_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}/mcp")
}

/// The Bearer token the service enforces, for the client entries. The
/// persistent token file wins (it is what a LaunchAgent/systemd service reads),
/// then `AICX_HTTP_AUTH_TOKEN`. `None` means no token exists yet.
fn mcp_bearer_token() -> Option<String> {
    let resolved = crate::aicx_home::resolve().ok();
    mcp_bearer_token_at(resolved.as_deref())
}

fn mcp_bearer_token_at(aicx_home: Option<&Path>) -> Option<String> {
    let from_file = aicx_home
        .and_then(|home| crate::sanitize::read_to_string_validated(&home.join("auth-token")).ok());
    from_file
        .or_else(|| std::env::var("AICX_HTTP_AUTH_TOKEN").ok())
        .map(|raw| raw.trim().to_string())
        .filter(|token| !token.is_empty())
}

fn bearer_header(token: &str) -> String {
    format!("Bearer {token}")
}

fn url_is_ours(url: &str, port: u16) -> bool {
    let url = url.trim_end_matches('/');
    url == client_mcp_url(port) || url == format!("http://localhost:{port}/mcp")
}

fn is_local_http_url(url: &str) -> bool {
    // Match the entire authority, including any user info and port. Keep the
    // host spellings in sync with tools/configure_mcp_clients.py.
    static AUTHORITY: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(
            r"(?i-u)\A(?:[a-z0-9._~!$&'()*+,;=:%-]*@)?(?:127\.0\.0\.1|localhost|\[::1\])(?::([0-9]+))?\z",
        )
        .expect("valid loopback authority pattern")
    });
    let Some((scheme, rest)) = url.split_once("://") else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    AUTHORITY.captures(authority).is_some_and(|parts| {
        parts
            .get(1)
            .is_none_or(|port| port.as_str().parse::<u16>().is_ok())
    })
}

fn is_authorization(key: &str) -> bool {
    key.eq_ignore_ascii_case("Authorization")
}

fn has_variable_reference(value: &str) -> bool {
    value.match_indices('$').any(|(index, _)| {
        let rest = &value[index + 1..];
        if let Some(braced) = rest.strip_prefix('{') {
            braced.find('}').is_some_and(|end| end > 0)
        } else {
            rest.starts_with(|ch: char| ch.is_ascii_alphabetic() || ch == '_')
        }
    })
}

/// Whether the entry has its own credential source or the supplied literal.
fn accepts_http_credential<'a>(
    own_source: bool,
    mut authorization: impl Iterator<Item = Option<&'a str>>,
    token: Option<&str>,
) -> bool {
    if own_source {
        return true;
    }
    let first = authorization.next().flatten();
    let mut remaining = authorization.peekable();
    let current_literal = token.is_some_and(|token| {
        remaining.peek().is_none() && first == Some(bearer_header(token).as_str())
    });
    current_literal
        || first.is_some_and(has_variable_reference)
        || remaining.flatten().any(has_variable_reference)
}

/// Prefer an already connected entry when multiple names point at the service.
fn matching_mcp_entry<'a, T: 'a>(
    servers: impl Iterator<Item = (&'a String, &'a T)>,
    decision: impl Fn(&T) -> Option<bool>,
) -> Option<(&'a str, bool)> {
    servers
        .filter_map(|(name, entry)| Some((name.as_str(), decision(entry)?)))
        .min_by_key(|(_, wired)| !wired)
}

fn json_http_connection(
    entry: &serde_json::Value,
    spec: &McpClientSpec,
    port: u16,
    token: Option<&str>,
) -> Option<bool> {
    if entry.get("disabled").and_then(serde_json::Value::as_bool) == Some(true)
        || entry.get("enabled").and_then(serde_json::Value::as_bool) == Some(false)
        || entry.get("command").is_some()
        // Claude Code requires an explicit HTTP type. It accepts two names for it.
        || (spec.id == "claude"
            && !matches!(
                entry.get("type").and_then(serde_json::Value::as_str),
                Some("http" | "streamable-http")
            ))
        || !spec.accepted_url_keys.iter().any(|key| {
            entry
                .get(*key)
                .and_then(serde_json::Value::as_str)
                .is_some_and(|url| url_is_ours(url, port))
        })
    {
        return None;
    }
    Some(token.is_none() || json_accepts_http_credential(entry.as_object()?, token))
}

fn json_accepts_http_credential(
    entry: &serde_json::Map<String, serde_json::Value>,
    token: Option<&str>,
) -> bool {
    let own_source = entry
        .get("headersHelper")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|helper| !helper.trim().is_empty());
    let authorization = entry
        .get("headers")
        .and_then(serde_json::Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(key, _)| is_authorization(key))
        .map(|(_, value)| value.as_str());
    accepts_http_credential(own_source, authorization, token)
}

fn codex_http_connection(entry: &toml::Value, port: u16, token: Option<&str>) -> Option<bool> {
    if entry.get("enabled").and_then(toml::Value::as_bool) == Some(false)
        || entry.get("command").is_some()
        || !entry
            .get("url")
            .and_then(toml::Value::as_str)
            .is_some_and(|url| url_is_ours(url, port))
    {
        return None;
    }
    Some(token.is_none() || codex_accepts_http_credential(entry, token))
}

fn codex_accepts_http_credential(entry: &toml::Value, token: Option<&str>) -> bool {
    let own_source = entry
        .get("bearer_token_env_var")
        .and_then(toml::Value::as_str)
        .is_some_and(|name| !name.trim().is_empty())
        || entry
            .get("env_http_headers")
            .and_then(toml::Value::as_table)
            .is_some_and(|headers| {
                headers.iter().any(|(key, value)| {
                    is_authorization(key)
                        && value.as_str().is_some_and(|name| !name.trim().is_empty())
                })
            });
    let authorization = entry
        .get("http_headers")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flatten()
        .filter(|(key, _)| is_authorization(key))
        .map(|(_, value)| value.as_str());
    accepts_http_credential(own_source, authorization, token)
}

fn set_json_authorization(entry: &mut serde_json::Map<String, serde_json::Value>, token: &str) {
    let headers = entry.entry("headers").or_insert(serde_json::Value::Null);
    if !headers.is_object() {
        *headers = serde_json::Value::Object(serde_json::Map::new());
    }
    if let Some(headers) = headers.as_object_mut() {
        headers.retain(|key, _| !is_authorization(key));
        headers.insert("Authorization".to_string(), bearer_header(token).into());
    }
}

fn convert_json_entry(
    spec: &McpClientSpec,
    port: u16,
    token: Option<&str>,
    entry: &mut serde_json::Map<String, serde_json::Value>,
) {
    let keep_credential = !entry.contains_key("command")
        && spec.accepted_url_keys.iter().any(|key| {
            entry
                .get(*key)
                .and_then(serde_json::Value::as_str)
                .is_some_and(is_local_http_url)
        })
        // Without a new token, a literal one is the only credential there is.
        && (token.is_none() || json_accepts_http_credential(entry, None));
    if !keep_credential {
        for stale in CODEX_STDIO_KEYS {
            entry.remove(stale);
        }
    }
    for stale in ["url", "httpUrl", "serverUrl"] {
        entry.remove(stale);
    }
    if spec.id != "claude" && entry.get("type").and_then(serde_json::Value::as_str) == Some("stdio")
    {
        entry.remove("type");
    }
    let url = client_mcp_url(port);
    match spec.id {
        "claude" => {
            entry.insert("type".to_string(), "http".into());
            entry.insert("url".to_string(), url.into());
        }
        "gemini" => {
            entry.insert("httpUrl".to_string(), url.clone().into());
            entry.insert("url".to_string(), url.into());
        }
        _ => {
            entry.insert("serverUrl".to_string(), url.into());
        }
    }
    if spec.id == "agy" || entry.get("disabled").and_then(serde_json::Value::as_bool) == Some(true)
    {
        entry.insert("disabled".to_string(), false.into());
    }
    if entry.get("enabled").and_then(serde_json::Value::as_bool) == Some(false) {
        entry.insert("enabled".to_string(), true.into());
    }
    if !keep_credential {
        entry.remove("headersHelper");
        if let Some(token) = token {
            set_json_authorization(entry, token);
        } else if let Some(headers) = entry
            .get_mut("headers")
            .and_then(serde_json::Value::as_object_mut)
        {
            headers.retain(|key, _| !is_authorization(key));
        }
    }
}

/// Whether the client this config belongs to looks installed. `~/.claude.json`
/// sits in `$HOME`, so its parent always exists and cannot tell.
fn client_present(path: &Path, spec: &McpClientSpec) -> bool {
    if spec.id == "claude" {
        return path.is_file()
            || path
                .parent()
                .is_some_and(|home| home.join(".claude").is_dir());
    }
    path.parent().is_some_and(Path::is_dir)
}

fn client_is_wired(path: &Path, spec: &McpClientSpec, port: u16, token: Option<&str>) -> bool {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return false;
    };
    match spec.format {
        McpConfigFormat::Json => serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .is_some_and(|root| {
                root.get("mcpServers")
                    .and_then(serde_json::Value::as_object)
                    .and_then(|servers| {
                        matching_mcp_entry(servers.iter(), |entry| {
                            json_http_connection(entry, spec, port, token)
                        })
                    })
                    .is_some_and(|(_, wired)| wired)
            }),
        McpConfigFormat::Toml => toml::from_str::<toml::Value>(&raw)
            .ok()
            .is_some_and(|root| {
                root.get("mcp_servers")
                    .and_then(toml::Value::as_table)
                    .and_then(|servers| {
                        matching_mcp_entry(servers.iter(), |entry| {
                            codex_http_connection(entry, port, token)
                        })
                    })
                    .is_some_and(|(_, wired)| wired)
            }),
    }
}

/// Write a client config. The entry can hold the Bearer token, so the file is
/// replaced atomically and ends up `0600` whatever it was before.
fn write_client_config(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    crate::legacy_archive::atomic_write::atomic_write_private(&target, bytes)
}

/// Drop group/other permissions on an already-wired config that holds a token.
#[cfg(unix)]
fn tighten_client_config_mode(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Ok(meta) = std::fs::metadata(&target) else {
        return Ok(());
    };
    if meta.is_file() && (meta.permissions().mode() & 0o777) != 0o600 {
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn tighten_client_config_mode(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

/// Point one client at the service. `Ok(false)` means the client is not here.
///
/// A matching entry is left byte-for-byte alone (permissions tightened to `0600`
/// if it carries a token). A file this code cannot read as the client's format
/// is refused rather than overwritten.
fn wire_one_client(
    path: &Path,
    spec: &McpClientSpec,
    port: u16,
    token: Option<&str>,
) -> Result<bool, String> {
    if !client_present(path, spec) || !path.parent().is_some_and(Path::is_dir) {
        return Ok(false);
    }
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(err) => return Err(format!("cannot read {}: {err}", path.display())),
    };
    let bytes = match spec.format {
        McpConfigFormat::Json => wire_json_entry(path, &raw, spec, port, token)?,
        McpConfigFormat::Toml => wire_toml_entry(path, &raw, port, token)?,
    };
    let Some(bytes) = bytes else {
        if token.is_some() {
            tighten_client_config_mode(path)
                .map_err(|err| format!("cannot chmod {}: {err}", path.display()))?;
        }
        return Ok(true);
    };
    write_client_config(path, &bytes)
        .map_err(|err| format!("cannot write {}: {err}", path.display()))?;
    Ok(true)
}

/// New file bytes for a JSON client, or `None` when it is already wired.
fn wire_json_entry(
    path: &Path,
    raw: &str,
    spec: &McpClientSpec,
    port: u16,
    token: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let mut root = if raw.trim().is_empty() {
        serde_json::Value::Object(serde_json::Map::new())
    } else {
        serde_json::from_str::<serde_json::Value>(raw)
            .map_err(|_| format!("{} is not valid JSON; left untouched", path.display()))?
    };
    let Some(root_object) = root.as_object_mut() else {
        return Err(format!(
            "{} is not a JSON object; left untouched",
            path.display()
        ));
    };
    let servers = root_object
        .entry("mcpServers")
        .or_insert_with(|| serde_json::Value::Object(serde_json::Map::new()));
    let Some(servers) = servers.as_object_mut() else {
        return Err(format!(
            "mcpServers in {} is not an object; left untouched",
            path.display()
        ));
    };
    let matching = matching_mcp_entry(servers.iter(), |entry| {
        json_http_connection(entry, spec, port, token)
    });
    let (name, refresh) = match matching {
        Some((_, true)) => return Ok(None),
        Some((name, false)) => (name.to_string(), token),
        None => ("aicx".to_string(), None),
    };
    let slot = servers.entry(name).or_insert(serde_json::Value::Null);
    let mut entry = match std::mem::take(slot) {
        serde_json::Value::Object(entry) => entry,
        _ => serde_json::Map::new(),
    };
    if let Some(token) = refresh {
        set_json_authorization(&mut entry, token);
    } else {
        convert_json_entry(spec, port, token, &mut entry);
    }
    *slot = serde_json::Value::Object(entry);
    let mut bytes = serde_json::to_vec_pretty(&root)
        .map_err(|err| format!("cannot render {}: {err}", path.display()))?;
    bytes.push(b'\n');
    Ok(Some(bytes))
}

/// New file bytes for `~/.codex/config.toml`, or `None` when already wired.
fn wire_toml_entry(
    path: &Path,
    raw: &str,
    port: u16,
    token: Option<&str>,
) -> Result<Option<Vec<u8>>, String> {
    let parsed = toml::from_str::<toml::Value>(raw)
        .map_err(|_| format!("{} is not valid TOML; left untouched", path.display()))?;
    let servers = parsed.get("mcp_servers").and_then(toml::Value::as_table);
    let matching = servers.and_then(|servers| {
        matching_mcp_entry(servers.iter(), |entry| {
            codex_http_connection(entry, port, token)
        })
    });
    let name = match matching {
        Some((_, true)) => return Ok(None),
        Some((name, false)) => name,
        None => "aicx",
    };
    let mut updated = raw.to_string();
    let edit_error = || {
        format!(
            "{} could not be edited safely; left untouched",
            path.display()
        )
    };
    let parse_edited = |text: &str| toml::from_str::<toml::Value>(text).map_err(|_| edit_error());
    let converted;
    let mut keep_credential = false;
    let config = if matching.is_none() {
        let table = ["mcp_servers", "aicx"];
        let mut fields = vec![("url", toml_basic_string(&client_mcp_url(port)))];
        let entry = servers.and_then(|servers| servers.get("aicx"));
        keep_credential = entry.is_some_and(|entry| {
            entry.get("command").is_none()
                && entry
                    .get("url")
                    .and_then(toml::Value::as_str)
                    .is_some_and(is_local_http_url)
                && (token.is_none() || codex_accepts_http_credential(entry, None))
        });
        if entry
            .and_then(|entry| entry.get("enabled"))
            .and_then(toml::Value::as_bool)
            == Some(false)
        {
            fields.push(("enabled", "true".to_string()));
        }
        let mut stale = Vec::new();
        if !keep_credential {
            stale.extend(CODEX_STDIO_KEYS);
            stale.extend(CODEX_COMPETING_AUTH_KEYS);
        }
        updated = upsert_toml_table(raw, &table, &fields, &stale)
            .map_err(|reason| format!("{}: {reason}", path.display()))?;
        converted = parse_edited(&updated)?;
        &converted
    } else {
        &parsed
    };
    if !keep_credential {
        let entry = config
            .get("mcp_servers")
            .and_then(|servers| servers.get(name));
        let has_authorization = |key: &str| {
            entry
                .and_then(|entry| entry.get(key))
                .and_then(toml::Value::as_table)
                .is_some_and(|headers| headers.keys().any(|key| is_authorization(key)))
        };
        let authorization = token.map(bearer_header);
        if authorization.is_some() || has_authorization("http_headers") {
            updated = edit_codex_authorization(
                &updated,
                config,
                name,
                "http_headers",
                authorization.as_deref(),
            )
            .ok_or_else(edit_error)?;
        }
        if token.is_some() && has_authorization("env_http_headers") {
            // A matching entry reached this refresh because its source was empty.
            let refreshed = parse_edited(&updated)?;
            updated =
                edit_codex_authorization(&updated, &refreshed, name, "env_http_headers", None)
                    .ok_or_else(edit_error)?;
        }
    }
    // A valid but unsupported layout must never become an invalid config.
    parse_edited(&updated)?;
    Ok(Some(updated.into_bytes()))
}

/// Edit the authorization field in the layout that defines this entry.
fn edit_codex_authorization(
    raw: &str,
    config: &toml::Value,
    name: &str,
    header_key: &str,
    authorization: Option<&str>,
) -> Option<String> {
    let path = ["mcp_servers", name, header_key];
    let entry = config.get("mcp_servers")?.get(name)?;
    let previous_headers = entry.get(header_key).and_then(toml::Value::as_table);
    let mut headers = previous_headers.cloned().unwrap_or_default();
    headers.retain(|key, _| !is_authorization(key));
    if let Some(authorization) = authorization {
        headers.insert("Authorization".to_string(), authorization.into());
    }
    let headers = toml::Value::Table(headers);
    let infos = toml_lines(raw);
    if infos.iter().any(|info| {
        matches!(info, TomlLine::Header { parts, array: false }
            if parts.len() == path.len() && toml_path_starts_with(parts, &path))
    }) {
        let stale: Vec<_> = previous_headers
            .into_iter()
            .flat_map(|headers| headers.keys())
            .map(String::as_str)
            .filter(|key| is_authorization(key))
            .collect();
        let fields: Vec<_> = authorization
            .map(|value| ("Authorization", toml_basic_string(value)))
            .into_iter()
            .collect();
        return upsert_toml_table(raw, &path, &fields, &stale).ok();
    }

    let lines: Vec<_> = raw.split_inclusive('\n').collect();
    let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let mut scope: &[String] = &[];
    let mut edited = String::new();
    let mut inserted = false;
    let mut index = 0;
    while index < lines.len() {
        match &infos[index] {
            TomlLine::Header { parts, .. } => scope = parts,
            TomlLine::Key(parts) => {
                let full: Vec<_> = scope.iter().chain(parts).map(String::as_str).collect();
                let next = (index + 1..lines.len())
                    .find(|&index| infos[index] != TomlLine::Cont)
                    .unwrap_or(lines.len());
                if path.starts_with(&full) {
                    // Inline headers or an inline server: replace only the assignment
                    // that contains the header map, retaining all its other values.
                    let mut replacement = full
                        .iter()
                        .try_fold(config, |value, key| value.get(*key))?
                        .clone();
                    let remainder = &path[full.len()..];
                    if let Some((key, parent)) = remainder.split_last() {
                        let table = parent
                            .iter()
                            .try_fold(&mut replacement, |value, key| value.get_mut(*key))?;
                        table.as_table_mut()?.insert((*key).to_string(), headers);
                    } else {
                        replacement = headers;
                    }
                    let key = parts
                        .iter()
                        .map(|key| toml_key(key))
                        .collect::<Vec<_>>()
                        .join(".");
                    return Some(format!(
                        "{}{key} = {replacement}{newline}{}",
                        lines[..index].concat(),
                        lines[next..].concat()
                    ));
                }
                if full.starts_with(&path[..2]) && scope.len() <= 2 {
                    if !inserted && let Some(authorization) = authorization {
                        let key = path[scope.len()..]
                            .iter()
                            .map(|part| toml_key(part))
                            .collect::<Vec<_>>()
                            .join(".");
                        if previous_headers.is_some() {
                            edited.push_str(&format!(
                                "{key}.Authorization = {}{newline}",
                                toml_basic_string(authorization)
                            ));
                        } else {
                            edited.push_str(&format!("{key} = {headers}{newline}"));
                        }
                        inserted = true;
                    }
                    if full.starts_with(&path)
                        && full
                            .get(path.len())
                            .is_some_and(|key| is_authorization(key))
                    {
                        index = next;
                        continue;
                    }
                }
            }
            _ => {}
        }
        if authorization.is_some()
            || !toml_path_starts_with(scope, &path)
            || !scope
                .get(path.len())
                .is_some_and(|key| is_authorization(key))
            || infos[index] == TomlLine::Other
        {
            edited.push_str(lines[index]);
        }
        index += 1;
    }
    (inserted || authorization.is_none()).then_some(edited)
}

// ── Surgical TOML table updater ─────────────────────────────────────
//
// `toml::to_string` would reflow the user's whole config.toml and eat its
// comments. This edits one table's keys in place and leaves every other line,
// section and subsection (e.g. `[mcp_servers.aicx.tools.*]`) byte-for-byte.
// Mirrors `tools/configure_mcp_clients.py`.

/// Codex keys that only make sense for a stdio server.
const CODEX_STDIO_KEYS: [&str; 5] = ["command", "args", "env", "env_vars", "cwd"];
/// Credential sources that would compete with an `http_headers` Authorization.
const CODEX_COMPETING_AUTH_KEYS: [&str; 2] = ["env_http_headers", "bearer_token_env_var"];

fn toml_basic_string(value: &str) -> String {
    toml::Value::String(value.to_string()).to_string()
}

#[derive(Debug, PartialEq, Eq)]
enum TomlLine {
    Header {
        parts: Vec<String>,
        array: bool,
    },
    Key(Vec<String>),
    /// Continuation of a multi-line value.
    Cont,
    Other,
}

/// Scan state across lines: an open multi-line string delimiter, and the
/// bracket depth of a value that spans lines.
#[derive(Default)]
struct TomlScan {
    multiline: Option<&'static str>,
    depth: i32,
}

fn toml_advance(line: &str, state: &mut TomlScan) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(delim) = state.multiline {
            if delim == "\"\"\"" && bytes[i] == b'\\' {
                i += 2;
            } else if bytes[i..].starts_with(delim.as_bytes()) {
                state.multiline = None;
                i += 3;
            } else {
                i += 1;
            }
            continue;
        }
        match bytes[i] {
            b'#' => return,
            quote @ (b'"' | b'\'') => {
                if bytes[i..].starts_with(&[quote; 3]) {
                    state.multiline = Some(if quote == b'"' { "\"\"\"" } else { "'''" });
                    i += 3;
                } else if quote == b'"' {
                    i += 1;
                    while i < bytes.len() && bytes[i] != b'"' {
                        i += if bytes[i] == b'\\' { 2 } else { 1 };
                    }
                    i += 1;
                } else {
                    i = match line[i + 1..].find('\'') {
                        Some(end) => i + end + 2,
                        None => bytes.len(),
                    };
                }
            }
            b'[' | b'{' => {
                state.depth += 1;
                i += 1;
            }
            b']' | b'}' => {
                state.depth -= 1;
                i += 1;
            }
            _ => i += 1,
        }
    }
}

/// Parse a bare/quoted dotted key at `text[start..]`: the parts and the index
/// right after the key (whitespace skipped).
fn toml_key_path(text: &str, start: usize) -> Option<(Vec<String>, usize)> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut i = start;
    loop {
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        match *bytes.get(i)? {
            b'"' => {
                let mut j = i + 1;
                while j < bytes.len() && bytes[j] != b'"' {
                    j += if bytes[j] == b'\\' { 2 } else { 1 };
                }
                let quoted = text.get(i..=j)?;
                let key: toml::Table = toml::from_str(&format!("{quoted} = 0")).ok()?;
                parts.push(key.into_iter().next()?.0);
                i = j + 1;
            }
            b'\'' => {
                let end = i + 1 + text[i + 1..].find('\'')?;
                parts.push(text[i + 1..end].to_string());
                i = end + 1;
            }
            _ => {
                let mut j = i;
                while j < bytes.len()
                    && (bytes[j].is_ascii_alphanumeric() || matches!(bytes[j], b'_' | b'-'))
                {
                    j += 1;
                }
                if j == i {
                    return None;
                }
                parts.push(text[i..j].to_string());
                i = j;
            }
        }
        while i < bytes.len() && matches!(bytes[i], b' ' | b'\t') {
            i += 1;
        }
        if bytes.get(i) == Some(&b'.') {
            i += 1;
            continue;
        }
        return Some((parts, i));
    }
}

/// Classify a line that starts at bracket depth 0 outside any string.
fn toml_classify(line: &str) -> TomlLine {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return TomlLine::Other;
    }
    if trimmed.starts_with('[') {
        let array = trimmed.starts_with("[[");
        let closer = if array { "]]" } else { "]" };
        let Some((parts, end)) = toml_key_path(trimmed, closer.len()) else {
            return TomlLine::Other;
        };
        if !trimmed[end..].starts_with(closer) {
            return TomlLine::Other;
        }
        let rest = trimmed[end + closer.len()..].trim();
        if !rest.is_empty() && !rest.starts_with('#') {
            return TomlLine::Other;
        }
        return TomlLine::Header { parts, array };
    }
    match toml_key_path(trimmed, 0) {
        Some((parts, end)) if trimmed[end..].starts_with('=') => TomlLine::Key(parts),
        _ => TomlLine::Other,
    }
}

fn toml_path_starts_with(path: &[String], prefix: &[&str]) -> bool {
    path.len() >= prefix.len()
        && path
            .iter()
            .zip(prefix)
            .all(|(part, wanted)| part.as_str() == *wanted)
}

fn toml_lines(raw: &str) -> Vec<TomlLine> {
    let mut scan = TomlScan::default();
    let mut infos = Vec::new();
    for line in raw.split_inclusive('\n') {
        let info = if scan.multiline.is_none() && scan.depth == 0 {
            toml_classify(line)
        } else {
            TomlLine::Cont
        };
        infos.push(info);
        toml_advance(line, &mut scan);
    }
    infos
}

fn toml_key(key: &str) -> String {
    if !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        key.to_string()
    } else {
        toml_basic_string(key)
    }
}

/// Set `fields` (`key`, rendered value) under `[table]` and drop stale `drop`
/// keys. Keys already present are replaced in place, missing ones land right
/// under the header, a missing table is appended (before its own subsections
/// when only those exist). `Err` carries a reason and nothing is rewritten.
fn upsert_toml_table(
    raw: &str,
    table: &[&str],
    fields: &[(&str, String)],
    drop: &[&str],
) -> Result<String, String> {
    let newline = if raw.contains("\r\n") { "\r\n" } else { "\n" };
    let mut drop_section = false;
    let (lines, infos): (Vec<_>, Vec<_>) = raw
        .split_inclusive('\n')
        .zip(toml_lines(raw))
        .filter(|(_, info)| {
            if let TomlLine::Header { parts, .. } = info {
                drop_section = parts.len() > table.len()
                    && toml_path_starts_with(parts, table)
                    && drop.contains(&parts[table.len()].as_str());
            }
            !drop_section || matches!(info, TomlLine::Other)
        })
        .unzip();

    // `aicx = { .. }` under [mcp_servers] (or a dotted root key) would be
    // duplicated by a `[mcp_servers.aicx]` header, so refuse it.
    let mut current: Vec<String> = Vec::new();
    for info in &infos {
        match info {
            TomlLine::Header { parts, .. } => current = parts.clone(),
            TomlLine::Key(parts) => {
                let full: Vec<String> = current.iter().chain(parts.iter()).cloned().collect();
                if toml_path_starts_with(&full, table) && !toml_path_starts_with(&current, table) {
                    return Err(format!(
                        "{} is defined inline in the TOML; edit it by hand",
                        table.join(".")
                    ));
                }
            }
            _ => {}
        }
    }

    let set_lines: Vec<(&str, String)> = fields
        .iter()
        .map(|(key, value)| (*key, format!("{} = {value}{newline}", toml_key(key))))
        .collect();
    let is_managed =
        |key: &str| set_lines.iter().any(|(set, _)| *set == key) || drop.contains(&key);

    let start = infos.iter().position(|info| {
        matches!(info, TomlLine::Header { parts, array: false }
            if parts.len() == table.len() && toml_path_starts_with(parts, table))
    });

    let Some(start) = start else {
        let header = table
            .iter()
            .map(|key| toml_key(key))
            .collect::<Vec<_>>()
            .join(".");
        let mut block = vec![format!("[{header}]{newline}")];
        block.extend(set_lines.iter().map(|(_, line)| line.clone()));
        let sub = infos.iter().position(|info| {
            matches!(info, TomlLine::Header { parts, .. }
                if parts.len() > table.len() && toml_path_starts_with(parts, table))
        });
        let mut out: Vec<String> = lines.iter().map(|line| (*line).to_string()).collect();
        if let Some(sub) = sub {
            let tail = out.split_off(sub);
            out.extend(block);
            out.push(newline.to_string());
            out.extend(tail);
            return Ok(out.concat());
        }
        if let Some(last) = out.last_mut()
            && !last.ends_with(['\n', '\r'])
        {
            last.push_str(newline);
        }
        if out.last().is_some_and(|last| !last.trim().is_empty()) {
            out.push(newline.to_string());
        }
        out.extend(block);
        return Ok(out.concat());
    };

    if fields.is_empty() && drop.is_empty() {
        return Ok(raw.to_string());
    }
    let end = infos
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, info)| matches!(info, TomlLine::Header { .. }))
        .map_or(lines.len(), |(index, _)| index);

    let mut written: Vec<&str> = Vec::new();
    let mut body: Vec<String> = Vec::new();
    let mut index = start + 1;
    while index < end {
        if let TomlLine::Key(parts) = &infos[index]
            && is_managed(parts[0].as_str())
        {
            let key = parts[0].as_str();
            if parts.len() > 1 && !drop.contains(&key) {
                return Err(format!(
                    "{key} is defined as a dotted TOML key; edit it by hand"
                ));
            }
            let mut next = index + 1;
            while next < end && infos[next] == TomlLine::Cont {
                next += 1;
            }
            if parts.len() == 1
                && !written.contains(&key)
                && let Some((_, line)) = set_lines.iter().find(|(set, _)| *set == key)
            {
                body.push(line.clone());
                written.push(key);
            }
            index = next;
            continue;
        }
        body.push(lines[index].to_string());
        index += 1;
    }

    let mut header = lines[start].to_string();
    if !header.ends_with(['\n', '\r']) {
        header.push_str(newline);
    }
    let mut out: Vec<String> = lines[..start]
        .iter()
        .map(|line| (*line).to_string())
        .collect();
    out.push(header);
    out.extend(
        set_lines
            .iter()
            .filter(|(key, _)| !written.contains(key))
            .map(|(_, line)| line.clone()),
    );
    out.extend(body);
    out.extend(lines[end..].iter().map(|line| (*line).to_string()));
    Ok(out.concat())
}

/// Point the selected MCP clients at `http://127.0.0.1:<port>/mcp`. Idempotent.
/// Reuse an existing connection and its credential, refreshing a literal token
/// in place when needed. Every other server in those files stays.
pub fn wire_mcp_clients(port: u16, selected_clients: &[String]) -> McpWiringReport {
    match crate::os_user_home() {
        Some(user_home) => wire_mcp_clients_with_token(
            &user_home,
            port,
            selected_clients,
            mcp_bearer_token().as_deref(),
        ),
        None => McpWiringReport {
            failed: vec!["all: no home directory".to_string()],
            ..McpWiringReport::default()
        },
    }
}

fn wire_mcp_clients_in(
    aicx_home: &Path,
    user_home: &Path,
    port: u16,
    selected_clients: &[String],
) -> McpWiringReport {
    wire_mcp_clients_with_token(
        user_home,
        port,
        selected_clients,
        mcp_bearer_token_at(Some(aicx_home)).as_deref(),
    )
}

fn wire_mcp_clients_with_token(
    user_home: &Path,
    port: u16,
    selected_clients: &[String],
    token: Option<&str>,
) -> McpWiringReport {
    let mut report = McpWiringReport::default();
    for id in selected_clients {
        let id = id.trim();
        let Some(spec) = MCP_CLIENTS.iter().find(|spec| spec.id == id) else {
            report
                .failed
                .push(format!("{}: unknown MCP client", clamp_chars(id, 40)));
            continue;
        };
        let already_handled = report.wired.iter().any(|seen| seen == spec.id)
            || report.skipped.iter().any(|seen| seen == spec.id)
            || report
                .failed
                .iter()
                .any(|seen| seen.starts_with(&format!("{}:", spec.id)));
        if already_handled {
            continue;
        }
        let mut wired_any = false;
        let mut failed_any = false;
        for rel in spec.config_rels {
            match wire_one_client(&user_home.join(rel), spec, port, token) {
                Ok(true) => wired_any = true,
                Ok(false) => {}
                Err(reason) => {
                    failed_any = true;
                    report.failed.push(format!("{}: {reason}", spec.id));
                }
            }
        }
        if wired_any {
            report.wired.push(spec.id.to_string());
        } else if !failed_any {
            report.skipped.push(spec.id.to_string());
        }
    }
    report
}

// ── Readiness: what this machine actually has ───────────────────────

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingSource {
    pub agent: &'static str,
    pub label: &'static str,
    pub detected: bool,
    /// A bounded count of files on disk, not the catalog census. The census is
    /// `index.catalog_sessions`.
    pub session_files: usize,
    pub root_path: String,
    /// True when `session_files` stopped at the cap. The real number is higher.
    #[serde(skip_serializing_if = "is_false")]
    pub session_files_truncated: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct OnboardingPhrases {
    pub custom_file_exists: bool,
    pub intent_keywords: Vec<String>,
    pub task_action_heads: Vec<String>,
    pub decision_policy: Vec<String>,
    pub requirement_markers: Vec<String>,
    pub question_markers: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingEmbedder {
    pub backend: String,
    pub profile: String,
    pub model_cached: bool,
    pub cloud_url: String,
    pub cloud_model: String,
    pub cloud_api_key_env: String,
    /// Whether that variable is set. Its value never leaves the process.
    pub cloud_api_key_present: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingServices {
    pub mcp_service_installed: bool,
    pub mcp_service_healthy: bool,
    pub mcp_port: u16,
    pub reindex_schedule_installed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingMcpClient {
    pub id: &'static str,
    pub label: &'static str,
    pub config_path: String,
    pub detected: bool,
    pub wired: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingIndex {
    pub catalog_exists: bool,
    pub catalog_sessions: usize,
    pub index_exists: bool,
    pub indexed_documents: usize,
    /// A failed build that leaves no usable index.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    /// A failed refresh leaves an existing, searchable index in place.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// `GET /api/onboarding/state`.
#[derive(Debug, Clone, Serialize)]
pub struct OnboardingReadiness {
    pub survey_required: bool,
    pub phrases_configured: bool,
    pub embedder_configured: bool,
    pub service_configured: bool,
    pub ready: bool,
    pub home_dir: String,
    pub phrases_path: String,
    pub config_path: String,
    pub rebuilding: bool,
    pub sources: Vec<OnboardingSource>,
    pub phrases: OnboardingPhrases,
    pub embedder: OnboardingEmbedder,
    pub services: OnboardingServices,
    pub mcp_clients: Vec<OnboardingMcpClient>,
    pub index: OnboardingIndex,
}

/// Read every onboarding pillar from this machine.
pub fn inspect_onboarding_readiness(
    home: &Path,
    port: u16,
    rebuilding: bool,
) -> OnboardingReadiness {
    let user_home = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
    inspect_onboarding_readiness_in(home, &user_home, port, rebuilding)
}

fn inspect_onboarding_readiness_in(
    home: &Path,
    user_home: &Path,
    port: u16,
    rebuilding: bool,
) -> OnboardingReadiness {
    let phrases_configured = !phrases_missing(home);
    let backend = embedder_backend(home);
    let service_configured = service_meets_contract(home);
    let survey_required =
        survey_required(!phrases_configured, backend.as_deref(), service_configured);
    let index = inspect_index(home);
    let services = inspect_services(home, user_home, port);
    OnboardingReadiness {
        survey_required,
        phrases_configured,
        embedder_configured: backend.is_some(),
        service_configured,
        ready: !survey_required && index.catalog_exists && index.index_exists,
        home_dir: home.display().to_string(),
        phrases_path: home.join("intent_phrases.toml").display().to_string(),
        config_path: home.join("config.toml").display().to_string(),
        rebuilding,
        sources: inspect_sources(user_home),
        phrases: inspect_phrases(home),
        embedder: inspect_embedder(home),
        mcp_clients: inspect_mcp_clients(Some(home), user_home, services.mcp_port),
        services,
        index,
    }
}

/// Same shape rules as `AgentKind::accepts_extension` and
/// `is_primary_source_file`, which stay private to the catalog. A `session_files`
/// count is a readiness signal; the catalog stays the only census.
fn is_source_file(kind: AgentKind, path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let extension = path.extension().and_then(|ext| ext.to_str());
    match kind {
        AgentKind::Claude | AgentKind::Codex | AgentKind::Junie => extension == Some("jsonl"),
        AgentKind::Grok => name == "chat_history.jsonl",
        AgentKind::Kimi => name == "wire.jsonl",
        AgentKind::Gemini => {
            matches!(extension, Some("json" | "jsonl"))
                && path
                    .ancestors()
                    .skip(1)
                    .take(2)
                    .any(|dir| dir.file_name().and_then(|dir| dir.to_str()) == Some("chats"))
        }
        AgentKind::Cursor => {
            extension == Some("jsonl")
                && path.file_stem() == path.parent().and_then(Path::file_name)
                && path
                    .ancestors()
                    .nth(2)
                    .and_then(Path::file_name)
                    .and_then(|dir| dir.to_str())
                    == Some("agent-transcripts")
        }
        AgentKind::Copilot => crate::session_catalog::is_copilot_source_file(path),
        AgentKind::Omp => crate::session_catalog::is_omp_source_file(path),
        AgentKind::Agy => crate::session_catalog::is_agy_source_file(path),
    }
}

/// Count session files under `roots`. Returns the count and whether a cap cut it.
fn count_source_files(roots: &[PathBuf], kind: AgentKind) -> (usize, bool) {
    walk_source_files(roots, kind, true)
}

fn walk_source_files(roots: &[PathBuf], kind: AgentKind, bounded: bool) -> (usize, bool) {
    let mut files = 0usize;
    let mut entries_seen = 0usize;
    let mut depth_capped = false;
    let mut pending: Vec<(PathBuf, usize)> = roots.iter().map(|root| (root.clone(), 0)).collect();
    while let Some((dir, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if bounded && (files >= SOURCE_FILE_CAP || entries_seen >= SOURCE_ENTRY_CAP) {
                return (files, true);
            }
            entries_seen += 1;
            // Never follows a symlink, so a link cycle cannot trap the walk.
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if file_type.is_dir() {
                if !bounded || depth < SOURCE_WALK_DEPTH {
                    pending.push((path, depth + 1));
                } else {
                    depth_capped = true;
                }
            } else if file_type.is_file() && is_source_file(kind, &path) {
                files += 1;
            }
        }
    }
    (files, depth_capped)
}

fn inspect_sources(user_home: &Path) -> Vec<OnboardingSource> {
    source_counts(user_home, true)
}

pub(crate) fn source_counts(user_home: &Path, bounded: bool) -> Vec<OnboardingSource> {
    let agent_row = |kind: AgentKind, label: &'static str| {
        let roots = kind.session_roots(user_home);
        let (session_files, session_files_truncated) = if bounded {
            count_source_files(&roots, kind)
        } else {
            walk_source_files(&roots, kind, false)
        };
        source_row(
            kind.as_str(),
            label,
            &roots,
            session_files,
            session_files_truncated,
        )
    };
    let codescribe_roots = crate::importers::codescribe::transcriptions_roots(user_home);
    let codescribe_files =
        crate::importers::codescribe::discover_codescribe_transcripts(user_home).len();
    vec![
        agent_row(AgentKind::Claude, "Claude Code"),
        agent_row(AgentKind::Codex, "OpenAI Codex"),
        source_row(
            "codescribe",
            "Codescribe",
            &codescribe_roots,
            codescribe_files,
            false,
        ),
        agent_row(AgentKind::Cursor, "Cursor"),
        agent_row(AgentKind::Gemini, "Gemini CLI"),
        agent_row(AgentKind::Agy, "Antigravity"),
        agent_row(AgentKind::Grok, "Grok"),
        agent_row(AgentKind::Junie, "Junie"),
        agent_row(AgentKind::Kimi, "Kimi"),
        agent_row(AgentKind::Copilot, "GitHub Copilot"),
        agent_row(AgentKind::Omp, "Oh My Pi"),
    ]
}

fn source_row(
    agent: &'static str,
    label: &'static str,
    roots: &[PathBuf],
    session_files: usize,
    session_files_truncated: bool,
) -> OnboardingSource {
    let present = roots.iter().find(|root| root.is_dir());
    OnboardingSource {
        agent,
        label,
        detected: present.is_some(),
        session_files,
        root_path: present
            .or_else(|| roots.first())
            .map(|root| root.display().to_string())
            .unwrap_or_default(),
        session_files_truncated,
    }
}

fn phrase_category(value: &toml::Value, section: &str, key: &str) -> Vec<String> {
    value
        .get(section)
        .and_then(|table| table.get(key))
        .and_then(toml::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// How many phrases the five lists onboarding edits hold together.
fn phrase_total(source: &str) -> usize {
    let Ok(value) = toml::from_str::<toml::Value>(source) else {
        return 0;
    };
    PHRASE_CATEGORIES
        .iter()
        .map(|(section, key)| phrase_category(&value, section, key).len())
        .sum()
}

fn inspect_phrases(home: &Path) -> OnboardingPhrases {
    let path = home.join("intent_phrases.toml");
    let source = crate::parser::intent_phrases::read_operator_or_embedded(&path);
    let value = toml::from_str::<toml::Value>(&source)
        .or_else(
            |_| toml::from_str::<toml::Value>(crate::parser::intent_phrases::embedded_source()),
        )
        .unwrap_or_else(|_| toml::Value::Table(toml::map::Map::new()));
    OnboardingPhrases {
        custom_file_exists: path.is_file(),
        intent_keywords: phrase_category(&value, "intent", "keywords"),
        task_action_heads: phrase_category(&value, "task", "action_heads"),
        decision_policy: phrase_category(&value, "decision", "policy"),
        requirement_markers: phrase_category(&value, "requirement", "markers"),
        question_markers: phrase_category(&value, "question", "markers"),
    }
}

fn toml_text(table: Option<&toml::Value>, key: &str) -> Option<String> {
    table
        .and_then(|table| table.get(key))
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn embedder_model_cached(profile: &str) -> bool {
    let Some(profile) = crate::embedder::EmbeddingProfile::parse(profile) else {
        return false;
    };
    let spec = crate::embedder::profile_spec(profile);
    crate::embedder::find_cached_model_file(spec.repo, spec.filename).is_some()
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
fn embedder_model_cached(_profile: &str) -> bool {
    false
}

fn inspect_embedder(home: &Path) -> OnboardingEmbedder {
    let config = std::fs::read_to_string(home.join("config.toml"))
        .ok()
        .and_then(|raw| toml::from_str::<toml::Value>(&raw).ok());
    let embedder = config.as_ref().and_then(|config| config.get("embedder"));
    let cloud = embedder.and_then(|embedder| embedder.get("cloud"));
    let profile = toml_text(embedder, "profile").unwrap_or_else(|| "base".to_string());
    let cloud_api_key_env =
        toml_text(cloud, "api_key_env").unwrap_or_else(|| DEFAULT_CLOUD_API_KEY_ENV.to_string());
    OnboardingEmbedder {
        backend: embedder_backend(home).unwrap_or_else(|| "gguf".to_string()),
        model_cached: embedder_model_cached(&profile),
        profile,
        cloud_url: toml_text(cloud, "url").unwrap_or_else(|| DEFAULT_CLOUD_URL.to_string()),
        cloud_model: toml_text(cloud, "model").unwrap_or_else(|| DEFAULT_CLOUD_MODEL.to_string()),
        cloud_api_key_present: valid_env_var_name(&cloud_api_key_env)
            && std::env::var_os(&cloud_api_key_env).is_some_and(|value| !value.is_empty()),
        cloud_api_key_env,
    }
}

/// The port written into a service unit, in plist or command-line form.
fn service_definition_port(text: &str) -> Option<u16> {
    let after_flag = text.split("--port").nth(1)?;
    let digits: String = after_flag
        .chars()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

fn inspect_services(home: &Path, user_home: &Path, port: u16) -> OnboardingServices {
    let definition = read_service_definition();
    let mcp_port = definition
        .as_deref()
        .and_then(service_definition_port)
        .unwrap_or(port);
    let address = SocketAddr::from(([127, 0, 0, 1], mcp_port));
    OnboardingServices {
        mcp_service_installed: definition.is_some(),
        mcp_service_healthy: service_meets_contract(home)
            && TcpStream::connect_timeout(&address, Duration::from_millis(100)).is_ok(),
        mcp_port,
        reindex_schedule_installed: reindex_unit_path(user_home).is_file(),
    }
}

fn inspect_mcp_clients(
    aicx_home: Option<&Path>,
    user_home: &Path,
    port: u16,
) -> Vec<OnboardingMcpClient> {
    let token = mcp_bearer_token_at(aicx_home);
    MCP_CLIENTS
        .iter()
        .map(|spec| {
            let paths: Vec<PathBuf> = spec
                .config_rels
                .iter()
                .map(|rel| user_home.join(rel))
                .collect();
            let present: Vec<&PathBuf> = paths
                .iter()
                .filter(|path| client_present(path, spec))
                .collect();
            OnboardingMcpClient {
                id: spec.id,
                label: spec.label,
                detected: !present.is_empty(),
                // Every config this client has on this machine must be wired.
                wired: !present.is_empty()
                    && present
                        .iter()
                        .all(|path| client_is_wired(path, spec, port, token.as_deref())),
                config_path: paths[0].display().to_string(),
            }
        })
        .collect()
}

fn count_catalog_rows(home: &Path) -> usize {
    let path = crate::catalog::sessions_path_for(home);
    let Ok(file) = crate::source_path::open_under_aicx_home(home, &path) else {
        return 0;
    };
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|line| !line.trim().is_empty())
        .count()
}

/// All writers, including successful no-op runs, settle earlier dashboard errors.
/// Called under the index writer lock, never from a state read or dry run.
pub(crate) fn index_succeeded(home: &Path, built_semantic: bool, notice: Option<&str>) {
    for marker in [INDEX_ERROR_REL, INDEX_PENDING_REL, INDEX_NOTICE_REL] {
        if marker == INDEX_PENDING_REL
            && let Some(notice) = notice
        {
            if let Err(error) = write_state_line(home, INDEX_PENDING_REL, notice) {
                tracing::warn!(%error, marker, "could not save the dashboard index notice");
            }
            continue;
        }
        // A lexical publication or no-op proves nothing about model availability.
        if marker == INDEX_NOTICE_REL
            && !built_semantic
            && home.join(marker).is_file()
            && missing_model_notice().is_some()
        {
            continue;
        }
        if let Err(error) = std::fs::remove_file(home.join(marker))
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(%error, marker, "could not clear the previous dashboard index status");
        }
    }
}

pub(crate) fn inspect_index(home: &Path) -> OnboardingIndex {
    let catalog_exists = crate::catalog::sessions_path_for(home).is_file();
    let hybrid_root = home.join("indexed").join("_all").join("hybrid");
    let pinned = crate::vector_index::pin_current(&hybrid_root).ok();
    let manifest = pinned.as_ref().map(|dir| dir.join("manifest.json"));
    let indexed_documents = manifest
        .as_ref()
        .and_then(|path| aicx_retrieve::Manifest::read_from_path(path).ok())
        .map_or(0, |manifest| manifest.lexical_doc_count);
    let usable = catalog_exists && indexed_documents > 0;
    // Older writers did not clear the error. Only a strictly newer published
    // generation supersedes it when inspecting a home from before the upgrade.
    let path = home.join(INDEX_ERROR_REL);
    let modified = |file: &Path| std::fs::metadata(file).and_then(|m| m.modified()).ok();
    let error = std::fs::read_to_string(&path)
        .ok()
        .filter(|_| {
            indexed_documents == 0
                || !matches!((manifest.as_deref().and_then(modified), modified(&path)),
                (Some(published), Some(failed)) if published > failed)
        })
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let (last_error, refresh_error) = if usable { (None, error) } else { (error, None) };
    OnboardingIndex {
        catalog_exists,
        catalog_sessions: if catalog_exists {
            count_catalog_rows(home)
        } else {
            0
        },
        index_exists: indexed_documents > 0,
        indexed_documents,
        last_error,
        refresh_error,
        notice: std::fs::read_to_string(home.join(INDEX_PENDING_REL))
            .ok()
            .or_else(|| {
                usable
                    .then(|| std::fs::read_to_string(home.join(INDEX_NOTICE_REL)).ok())
                    .flatten()
                    .filter(|_| missing_model_notice().is_some())
            })
            .map(|text| text.trim().to_string())
            .filter(|text| !text.is_empty()),
    }
}

// ── Phrase suggestions from what this person typed ──────────────────

#[derive(Debug, Clone, Serialize)]
pub struct MatchedPhraseSample {
    pub text: String,
    pub entry_type: String,
    pub confidence: f32,
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateOpener {
    pub phrase: String,
    pub count: usize,
    pub suggested_bucket: &'static str,
    pub sample_line: String,
}

/// `GET /api/onboarding/phrase-suggestions`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PhraseSuggestions {
    pub scanned_sessions: usize,
    pub scanned_utterances: usize,
    pub matched_samples: Vec<MatchedPhraseSample>,
    pub candidate_openers: Vec<CandidateOpener>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhrasePreviewLine {
    pub line: String,
    pub matched: bool,
    pub entry_types: Vec<String>,
    pub max_confidence: f32,
}

/// `POST /api/onboarding/preview-phrases`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct PhrasePreview {
    pub results: Vec<PhrasePreviewLine>,
}

fn clamp_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_string(),
    }
}

/// Everything quoted back to the page passes through here first.
fn safe_excerpt(line: &str) -> String {
    clamp_chars(&crate::redact::redact_secrets(line), EXCERPT_CHAR_CAP)
}

struct RecentSession {
    modified: SystemTime,
    path: PathBuf,
    kind: AgentKind,
}

/// Follow the newest directories down instead of walking the tree. Bounded by
/// depth, fan-out, and entries read per directory, and it stops at `deadline`.
fn collect_recent_sessions(
    root: &Path,
    kind: AgentKind,
    deadline: Instant,
    found: &mut Vec<RecentSession>,
) {
    let mut frontier = vec![root.to_path_buf()];
    for _ in 0..RECENT_WALK_DEPTH {
        let mut next: Vec<(SystemTime, PathBuf)> = Vec::new();
        for dir in frontier.drain(..) {
            if Instant::now() >= deadline {
                return;
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten().take(RECENT_DIR_ENTRY_CAP) {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) else {
                    continue;
                };
                let path = entry.path();
                if file_type.is_dir() {
                    // Agent-written prompts, not this person's words.
                    if entry.file_name() != "subagents" {
                        next.push((modified, path));
                    }
                } else if file_type.is_file() && is_source_file(kind, &path) {
                    found.push(RecentSession {
                        modified,
                        path,
                        kind,
                    });
                }
            }
        }
        if next.is_empty() {
            return;
        }
        next.sort_by_key(|right| std::cmp::Reverse(right.0));
        next.truncate(RECENT_DIR_FANOUT);
        frontier = next.into_iter().map(|(_, path)| path).collect();
    }
}

enum SuggestionSource {
    Extract(PathBuf),
    Raw(RecentSession),
}

fn interleave_by_mtime<T>(mut buckets: Vec<Vec<(SystemTime, T)>>, cap: usize) -> Vec<T> {
    for bucket in &mut buckets {
        // Sort ascending so `pop()` yields newest-first in O(1).
        bucket.sort_by_key(|item| item.0);
    }
    // Order agents by their newest item first so the freshest agent starts.
    buckets.retain(|bucket| !bucket.is_empty());
    buckets.sort_by_key(|bucket| std::cmp::Reverse(bucket.last().map(|x| x.0)));

    let total: usize = buckets.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(cap.min(total));
    while out.len() < cap {
        let mut pushed = false;
        for bucket in &mut buckets {
            if out.len() >= cap {
                break;
            }
            if let Some((_, item)) = bucket.pop() {
                out.push(item);
                pushed = true;
            }
        }
        if !pushed {
            break;
        }
    }
    out
}

fn recent_sessions(user_home: &Path, deadline: Instant) -> Vec<RecentSession> {
    let mut buckets: Vec<Vec<(SystemTime, RecentSession)>> = Vec::new();
    for kind in AgentKind::ALL {
        if Instant::now() >= deadline {
            break;
        }
        // A SQLite store has no bounded read: it would be copied out whole.
        if matches!(kind, AgentKind::Agy) {
            continue;
        }
        let mut agent_found = Vec::new();
        for root in kind.session_roots(user_home) {
            collect_recent_sessions(&root, kind, deadline, &mut agent_found);
        }
        if !agent_found.is_empty() {
            buckets.push(agent_found.into_iter().map(|s| (s.modified, s)).collect());
        }
    }
    interleave_by_mtime(buckets, SUGGESTION_SESSION_CAP)
}

fn extract_suggestion_sources(home: &Path, deadline: Instant) -> Vec<SuggestionSource> {
    const EXTRACT_AGENTS: &[&str] = &[
        "codescribe",
        "claude",
        "codex",
        "agy",
        "gemini",
        "grok",
        "omp",
        "cursor",
        "copilot",
        "junie",
        "kimi",
    ];
    let extracts_root = home.join("extracts");
    if !extracts_root.is_dir() {
        return Vec::new();
    }
    let mut buckets: Vec<Vec<(SystemTime, SuggestionSource)>> = Vec::new();
    for agent in EXTRACT_AGENTS {
        if Instant::now() >= deadline {
            break;
        }
        let dir = extracts_root.join(agent);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut conv_files: Vec<(SystemTime, PathBuf)> = Vec::new();
        let mut md_files: Vec<(SystemTime, PathBuf)> = Vec::new();
        for entry in entries.flatten().take(RECENT_DIR_ENTRY_CAP * 4) {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.ends_with(".md") {
                continue;
            }
            let Ok(modified) = entry.metadata().and_then(|m| m.modified()) else {
                continue;
            };
            if name.ends_with("_conversation.md") {
                conv_files.push((modified, path));
            } else {
                md_files.push((modified, path));
            }
        }
        let chosen = if !conv_files.is_empty() {
            conv_files
        } else {
            md_files
        };
        if !chosen.is_empty() {
            buckets.push(
                chosen
                    .into_iter()
                    .map(|(modified, path)| (modified, SuggestionSource::Extract(path)))
                    .collect(),
            );
        }
    }
    interleave_by_mtime(buckets, SUGGESTION_SESSION_CAP)
}

fn suggestion_sources(home: &Path, user_home: &Path, deadline: Instant) -> Vec<SuggestionSource> {
    let mut sources = extract_suggestion_sources(home, deadline);
    if sources.len() >= SUGGESTION_SESSION_CAP || Instant::now() >= deadline {
        return sources;
    }
    let remaining = SUGGESTION_SESSION_CAP.saturating_sub(sources.len());
    let raw = recent_sessions(user_home, deadline);
    sources.extend(raw.into_iter().take(remaining).map(SuggestionSource::Raw));
    sources
}

fn extract_doc_user_messages(path: &Path) -> Option<Vec<String>> {
    let file = crate::sanitize::open_file_validated(path).ok()?;
    let mut bytes = Vec::new();
    let mut reader = file.take(SUGGESTION_HEAD_BYTES);
    reader.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    Some(crate::intents::extract_user_messages_from_document(&text))
}

/// Read up to `SUGGESTION_HEAD_BYTES`, cut back to a whole line.
/// Returns the bytes and whether the file continued past them.
fn read_session_head(path: &Path) -> Option<(Vec<u8>, bool)> {
    let file = crate::sanitize::open_file_validated(path).ok()?;
    let mut bytes = Vec::new();
    let mut reader = file.take(SUGGESTION_HEAD_BYTES + 1);
    reader.read_to_end(&mut bytes).ok()?;
    let truncated = bytes.len() as u64 > SUGGESTION_HEAD_BYTES;
    if truncated {
        let last_newline = bytes.iter().rposition(|byte| *byte == b'\n')?;
        bytes.truncate(last_newline + 1);
    }
    Some((bytes, truncated))
}

/// The messages this person typed in one session. `None` when the session
/// cannot be parsed from a bounded read, and then it is not counted as scanned.
fn session_user_messages(session: &RecentSession) -> Option<Vec<String>> {
    use aicx_parser::engine::{SourceArtifact, SourceFraming, SourceHandle};

    let (bytes, truncated) = read_session_head(&session.path)?;
    let whole_document = matches!(session.kind, AgentKind::Gemini)
        && session.path.extension().and_then(|ext| ext.to_str()) == Some("json");
    // One JSON document cannot be cut in half and still parse.
    if whole_document && truncated {
        return None;
    }
    let framing = if whole_document {
        SourceFraming::WholeDocument
    } else {
        SourceFraming::JsonLines
    };
    let artifact_name = session
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.starts_with('.'))
        .unwrap_or("source.jsonl");
    let artifact = SourceArtifact::memory(artifact_name, bytes, framing).ok()?;
    let handle = SourceHandle::new(
        session.kind.parser_kind(),
        "onboarding-probe",
        None,
        vec![artifact],
    )
    .ok()?;
    let parsed = crate::parser_dispatch::parse_handle(&handle).ok()?;
    Some(
        crate::output::timeline_entries_from_model(parsed.model())
            .into_iter()
            .filter(|entry| {
                entry.frame_kind == Some(crate::timeline::FrameKind::UserMsg)
                    && crate::intents::is_user_role(&entry.role)
                    && !crate::extraction::conversation::is_harness_injected_noise(
                        &entry.role,
                        &entry.message,
                    )
                    && !crate::sanitize::is_self_echo(&entry.message)
                    && !crate::intents::is_dispatch_brief(&entry.message)
            })
            .map(|entry| entry.message)
            .collect(),
    )
}

fn is_boilerplate_utterance_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("from:")
        || lower.starts_with("kind:")
        || lower.starts_with("severity:")
        || lower.starts_with("wall time:")
        || lower.starts_with("addressed to:")
        || lower.starts_with("queue copy:")
        || lower.starts_with("other live channels")
        || lower.starts_with("[also sent to:")
        || lower.starts_with("also sent to:")
        || lower.starts_with("no text is attached to this queue notice")
        || lower.starts_with("read the output file to retrieve the result:")
        || lower.starts_with("briefly inform the user about the task result")
        || lower.starts_with("extra usage or upgrade your plan:")
        || lower.starts_with("if this persists, run")
        || lower.starts_with("learn more about ")
        || (lower.starts_with("used ") && trimmed.contains(" · "))
}

/// The lines of a message that read as something a person typed.
fn utterance_lines(message: &str) -> Vec<&str> {
    use crate::extraction::conversation::{IntentLineModality, intent_line_modality};

    if message.len() > UTTERANCE_MESSAGE_BYTE_CAP {
        return Vec::new();
    }
    let lines: Vec<&str> = message
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    if lines.len() > UTTERANCE_MESSAGE_LINE_CAP {
        return Vec::new();
    }
    lines
        .into_iter()
        .filter(|line| {
            line.chars().count() <= UTTERANCE_LINE_CHAR_CAP
                && intent_line_modality("user", line) != IntentLineModality::PastedReference
                && !is_boilerplate_utterance_line(line)
        })
        .collect()
}

#[derive(Debug, Default)]
struct OpenerTally {
    count: usize,
    question_lines: usize,
    surface_counts: HashMap<String, usize>,
    sample_line: String,
}

impl OpenerTally {
    fn preferred_surface(&self, fallback: &str) -> String {
        self.surface_counts
            .iter()
            .max_by(|(left_phrase, left_count), (right_phrase, right_count)| {
                left_count
                    .cmp(right_count)
                    .then_with(|| (!left_phrase.is_ascii()).cmp(&(!right_phrase.is_ascii())))
                    .then_with(|| right_phrase.cmp(left_phrase))
            })
            .map(|(phrase, _)| phrase.clone())
            .unwrap_or_else(|| fallback.to_string())
    }
}

/// Tally the first two and three words of a line under their diacritic-folded
/// key while retaining surface-form counts so the most common spelling wins as
/// the display label. Stops at the first token that is not a plain prose word,
/// so metadata keys (`from:`, `Severity:`), mentions (`@all`), paths, and code
/// never become a phrase.
fn tally_openers(line: &str, openers: &mut HashMap<String, OpenerTally>) {
    const PROSE_EDGE_PUNCT: &[char] = &[
        ',', '.', '?', '!', ';', '"', '\'', '(', ')', '„', '”', '«', '»', '—', '–',
    ];
    if line
        .split_whitespace()
        .take(3)
        .any(|word| word.ends_with(':'))
    {
        return;
    }
    let surface_words: Vec<String> = line
        .split_whitespace()
        .take(3)
        .map(|word| word.trim_matches(PROSE_EDGE_PUNCT))
        .take_while(|word| {
            !word.is_empty()
                && word.chars().all(char::is_alphabetic)
                && !(word.chars().count() >= 2 && word.chars().all(char::is_uppercase))
        })
        .map(str::to_lowercase)
        .collect();
    if surface_words.len() < 2 {
        return;
    }
    let folded_words: Vec<String> = surface_words
        .iter()
        .map(|word| crate::sanitize::fold_diacritics(word))
        .collect();
    let is_question = line.ends_with('?');
    for size in 2..=surface_words.len() {
        let folded_key = folded_words[..size].join(" ");
        let surface_phrase = surface_words[..size].join(" ");
        let tally = openers.entry(folded_key).or_default();
        tally.count += 1;
        *tally.surface_counts.entry(surface_phrase).or_insert(0) += 1;
        if is_question {
            tally.question_lines += 1;
        }
        if tally.sample_line.is_empty() {
            tally.sample_line = safe_excerpt(line);
        }
    }
}

/// Openers worth offering: said at least twice, not already in the dictionary.
/// When every "zważ później" continues as "zważ później jabłka", the longer
/// phrase is the one that was really said, so the prefix drops out.
fn rank_openers(
    openers: &HashMap<String, OpenerTally>,
    known: &BTreeSet<String>,
) -> Vec<CandidateOpener> {
    let known_folded: BTreeSet<String> = known
        .iter()
        .map(|phrase| crate::sanitize::fold_diacritics(phrase.trim()))
        .collect();
    let mut ranked: Vec<CandidateOpener> = openers
        .iter()
        .filter(|(phrase, tally)| {
            let longer_prefix = format!("{phrase} ");
            tally.count >= 2
                && !known_folded.contains(phrase.as_str())
                && !openers.iter().any(|(longer, other)| {
                    other.count == tally.count && longer.starts_with(&longer_prefix)
                })
        })
        .map(|(folded_phrase, tally)| CandidateOpener {
            phrase: tally.preferred_surface(folded_phrase),
            count: tally.count,
            suggested_bucket: if tally.question_lines * 2 > tally.count {
                "question_markers"
            } else {
                "intent_keywords"
            },
            sample_line: tally.sample_line.clone(),
        })
        .collect();
    ranked.sort_by(|left, right| {
        right
            .count
            .cmp(&left.count)
            .then_with(|| left.phrase.cmp(&right.phrase))
    });
    ranked.truncate(CANDIDATE_OPENER_CAP);
    ranked
}

/// What the current dictionary finds in this person's recent sessions, and what
/// they keep saying that it misses. Everything here comes from their own files:
/// no sessions means empty lists, never examples.
pub fn discover_phrase_suggestions(home: &Path) -> PhraseSuggestions {
    let user_home = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
    discover_phrase_suggestions_in(home, &user_home, SUGGESTION_BUDGET)
}

fn discover_phrase_suggestions_in(
    home: &Path,
    user_home: &Path,
    budget: Duration,
) -> PhraseSuggestions {
    let started = Instant::now();
    let deadline = started + budget;
    let mut suggestions = PhraseSuggestions::default();
    let mut samples_per_type: HashMap<&'static str, usize> = HashMap::new();
    let mut openers: HashMap<String, OpenerTally> = HashMap::new();
    // At most half the budget for discovering sessions, leaving the rest for
    // parsing and classifying utterances.
    for source in suggestion_sources(home, user_home, started + budget / 2) {
        if suggestions.scanned_utterances >= SUGGESTION_UTTERANCE_CAP
            || (suggestions.scanned_sessions > 0 && Instant::now() >= deadline)
        {
            break;
        }
        let messages = match &source {
            SuggestionSource::Extract(path) => extract_doc_user_messages(path),
            SuggestionSource::Raw(session) => session_user_messages(session),
        };
        let Some(messages) = messages else {
            continue;
        };
        suggestions.scanned_sessions += 1;
        for message in &messages {
            for line in utterance_lines(message) {
                if suggestions.scanned_utterances >= SUGGESTION_UTTERANCE_CAP {
                    break;
                }
                suggestions.scanned_utterances += 1;
                match crate::intents::classify_line_entry_type(line, true) {
                    Some((entry_type, confidence)) => {
                        let entry_type = entry_type.as_str();
                        let seen = samples_per_type.entry(entry_type).or_insert(0);
                        if *seen < MATCHED_SAMPLES_PER_TYPE
                            && suggestions.matched_samples.len() < MATCHED_SAMPLE_CAP
                        {
                            *seen += 1;
                            suggestions.matched_samples.push(MatchedPhraseSample {
                                text: safe_excerpt(line),
                                entry_type: entry_type.to_string(),
                                confidence,
                            });
                        }
                    }
                    None => tally_openers(line, &mut openers),
                }
            }
        }
    }
    let phrases = inspect_phrases(home);
    let known: BTreeSet<String> = [
        phrases.intent_keywords,
        phrases.task_action_heads,
        phrases.decision_policy,
        phrases.requirement_markers,
        phrases.question_markers,
    ]
    .into_iter()
    .flatten()
    .map(|phrase| crate::sanitize::fold_diacritics(phrase.trim()))
    .collect();
    suggestions.candidate_openers = rank_openers(&openers, &known);
    suggestions
}

/// Classify lines against the dictionary this process has loaded. A line gets
/// one type, the one the classifier decides on. Writes nothing.
pub fn preview_phrases_on_lines(lines: &[String]) -> PhrasePreview {
    PhrasePreview {
        results: lines
            .iter()
            .take(PREVIEW_LINE_CAP)
            .map(|line| {
                let line = clamp_chars(line, PREVIEW_LINE_CHAR_CAP);
                match crate::intents::classify_line_entry_type(&line, true) {
                    Some((entry_type, confidence)) => PhrasePreviewLine {
                        line,
                        matched: true,
                        entry_types: vec![entry_type.as_str().to_string()],
                        max_confidence: confidence,
                    },
                    None => PhrasePreviewLine {
                        line,
                        matched: false,
                        entry_types: Vec::new(),
                        max_confidence: 0.0,
                    },
                }
            })
            .collect(),
    }
}

// ── Finishing onboarding ────────────────────────────────────────────

/// Body of `POST /api/onboarding`. Every field is optional. `{ "phrases": [...] }`
/// alone is the shape the survey page has always sent, and it keeps its behavior.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct OnboardingRequest {
    pub phrases: Vec<String>,
    pub intent_keywords: Vec<String>,
    pub task_action_heads: Vec<String>,
    pub decision_policy: Vec<String>,
    pub requirement_markers: Vec<String>,
    pub question_markers: Vec<String>,
    pub embedder: Option<EmbedderOnboardingSelection>,
    pub install_services: Option<bool>,
    pub install_reindex_schedule: Option<bool>,
    pub wire_mcp_clients: Option<bool>,
    pub selected_mcp_clients: Option<Vec<String>>,
    pub build_initial_index: Option<bool>,
}

impl OnboardingRequest {
    fn is_legacy_survey(&self) -> bool {
        self.intent_keywords.is_empty()
            && self.task_action_heads.is_empty()
            && self.decision_policy.is_empty()
            && self.requirement_markers.is_empty()
            && self.question_markers.is_empty()
            && self.embedder.is_none()
            && self.install_services.is_none()
            && self.install_reindex_schedule.is_none()
            && self.wire_mcp_clients.is_none()
            && self.selected_mcp_clients.is_none()
            && self.build_initial_index.is_none()
    }

    fn phrase_additions(&self) -> [(&'static str, &'static str, &[String]); 6] {
        [
            ("intent", "keywords", self.phrases.as_slice()),
            ("intent", "keywords", self.intent_keywords.as_slice()),
            ("task", "action_heads", self.task_action_heads.as_slice()),
            ("decision", "policy", self.decision_policy.as_slice()),
            (
                "requirement",
                "markers",
                self.requirement_markers.as_slice(),
            ),
            ("question", "markers", self.question_markers.as_slice()),
        ]
    }
}

#[derive(Debug, Clone)]
pub struct OnboardingOutcome {
    pub added: usize,
    /// Phrases across the five lists onboarding edits, after this save.
    pub total: usize,
    pub phrases_path: PathBuf,
    pub config_path: PathBuf,
    pub service: ServiceInstall,
    pub services_installed: bool,
    pub reindex_installed: bool,
    pub wired_clients: Vec<String>,
    /// Requested work that did not happen, in words the page can show.
    pub warnings: Vec<String>,
    /// Whether a requested index build has any session file to read.
    pub session_files_found: bool,
}

/// Append phrases to their lists. Markers keep trailing spaces, because a
/// marker like `"jak "` means something different from `"jak"`.
fn merge_phrase_categories(
    current: &str,
    additions: &[(&str, &str, &[String])],
) -> Result<String, String> {
    let mut value: toml::Value = toml::from_str(current).map_err(|err| err.to_string())?;
    for (section, key, phrases) in additions {
        if phrases.is_empty() {
            continue;
        }
        let list = value
            .get_mut(*section)
            .and_then(|table| table.get_mut(*key))
            .and_then(|list| list.as_array_mut())
            .ok_or_else(|| format!("{section}.{key} is missing from intent_phrases.toml"))?;
        for phrase in phrases.iter() {
            let phrase = if *section == "intent" {
                phrase.trim()
            } else {
                phrase.trim_start()
            };
            if phrase.trim().is_empty() {
                continue;
            }
            if phrase.chars().count() > PHRASE_CHAR_CAP || phrase.chars().any(char::is_control) {
                return Err(format!(
                    "{section}.{key}: a phrase is one line of at most {PHRASE_CHAR_CAP} characters"
                ));
            }
            if !list.iter().any(|item| item.as_str() == Some(phrase)) {
                list.push(toml::Value::String(phrase.to_string()));
            }
        }
    }
    toml::to_string_pretty(&value).map_err(|err| err.to_string())
}

/// Write phrases, embedder, and service for the full payload. A selection the
/// page got wrong is refused before the first store changes.
fn apply_full_configuration(
    home: &Path,
    phrases_path: &Path,
    current: &str,
    request: &OnboardingRequest,
    options: &InstallOptions,
) -> Result<ServiceInstall, String> {
    let rendered_config = match &request.embedder {
        Some(selection) => {
            render_embedder_config(home, selection).map_err(|err| format!("embedder:{err:#}"))?
        }
        None => None,
    };
    let additions = request.phrase_additions();
    let merged = if additions.iter().any(|(_, _, phrases)| !phrases.is_empty()) {
        Some(merge_phrase_categories(current, &additions)?)
    } else {
        None
    };
    let grew = merged
        .as_deref()
        .filter(|rendered| phrase_total(rendered) > phrase_total(current));
    if let Some(rendered) = grew {
        crate::parser::intent_phrases::reload_from_str(rendered)?;
        write_user_file(phrases_path, rendered.as_bytes()).map_err(|err| format!("write:{err}"))?;
    } else if !phrases_path.is_file() {
        write_user_file(phrases_path, current.as_bytes()).map_err(|err| format!("write:{err}"))?;
    }
    match rendered_config {
        Some(rendered) => write_user_file(&home.join("config.toml"), rendered.as_bytes())
            .map_err(|err| format!("write:{err}"))?,
        None if request.embedder.is_none() && embedder_backend(home).is_none() => {
            write_embedder_choice(home, "gguf", None).map_err(|err| format!("write:{err}"))?;
        }
        None => {}
    }
    let service = if request.install_services.unwrap_or(true) {
        bring_service_onto_contract(home, options)
    } else {
        ServiceInstall::Skipped {
            reason: "the background service was not requested".to_string(),
        }
    };
    if let ServiceInstall::Failed { reason } = &service {
        return Err(format!("install:{reason}"));
    }
    Ok(service)
}

/// Apply one onboarding save and mark onboarding complete.
///
/// `Err` strings carry the stable prefixes `write:`, `install:`, and `embedder:`.
/// A failed write or service install leaves onboarding unfinished. A schedule
/// or client that could not be set up is a warning, because what it needs can
/// be fixed with one more save.
pub fn apply_onboarding_request(
    home: &Path,
    request: &OnboardingRequest,
    options: &InstallOptions,
) -> Result<OnboardingOutcome, String> {
    let user_home = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
    apply_onboarding_request_in(home, &user_home, request, options)
}

fn apply_onboarding_request_in(
    home: &Path,
    user_home: &Path,
    request: &OnboardingRequest,
    options: &InstallOptions,
) -> Result<OnboardingOutcome, String> {
    let phrases_path = home.join("intent_phrases.toml");
    let current = crate::parser::intent_phrases::read_operator_or_embedded(&phrases_path);
    let total_before = phrase_total(&current);
    let service = if request.is_legacy_survey() {
        apply_onboarding_survey(home, &current, &request.phrases, options)?.service
    } else {
        apply_full_configuration(home, &phrases_path, &current, request, options)?
    };

    let mut warnings = Vec::new();
    if request.install_reindex_schedule == Some(true) {
        match install_reindex_schedule_in(home, user_home, options) {
            ServiceInstall::Failed { reason } | ServiceInstall::Skipped { reason } => {
                warnings.push(format!("reindex schedule: {reason}"));
            }
            ServiceInstall::Installed | ServiceInstall::NativeInstalled => {}
        }
    }
    let mut wired_clients = Vec::new();
    if request.wire_mcp_clients == Some(true) {
        let port = read_service_definition()
            .as_deref()
            .and_then(service_definition_port)
            .unwrap_or(options.port);
        let selected = request
            .selected_mcp_clients
            .clone()
            .unwrap_or_else(|| MCP_CLIENTS.iter().map(|spec| spec.id.to_string()).collect());
        let report = wire_mcp_clients_in(home, user_home, port, &selected);
        warnings.extend(
            report
                .skipped
                .iter()
                .map(|id| format!("{id}: not found on this machine, so it was not wired")),
        );
        warnings.extend(
            report
                .failed
                .iter()
                .map(|failure| format!("MCP wiring failed for {failure}")),
        );
        wired_clients = report.wired;
    }
    mark_complete(home).map_err(|err| format!("write:{err}"))?;

    let total = phrase_total(&crate::parser::intent_phrases::read_operator_or_embedded(
        &phrases_path,
    ));
    Ok(OnboardingOutcome {
        added: total.saturating_sub(total_before),
        total,
        phrases_path,
        config_path: home.join("config.toml"),
        services_installed: matches!(
            service,
            ServiceInstall::Installed | ServiceInstall::NativeInstalled
        ) || service_meets_contract(home),
        service,
        reindex_installed: reindex_unit_path(user_home).is_file(),
        wired_clients,
        warnings,
        session_files_found: request.build_initial_index == Some(true)
            && inspect_sources(user_home)
                .iter()
                .any(|source| source.session_files > 0),
    })
}

/// Both dashboard actions run the census under the same writer reservation.
fn refresh_dashboard_catalog(home: &Path, user_home: &Path) -> Result<()> {
    let total_sessions = if crate::catalog::sessions_path_for(home).is_file() {
        let cutoff = SystemTime::now()
            .checked_sub(INDEX_CENSUS_WINDOW)
            .and_then(|at| at.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map_or(0, |since| since.as_nanos());
        crate::catalog::refresh_hot_for_index(home, user_home, cutoff)?.total_sessions
    } else {
        crate::catalog::rebuild_with_progress(home, user_home, |_| {})?.total_sessions
    };
    anyhow::ensure!(
        total_sessions > 0,
        "No agent session files found. Check the directories listed in Sources."
    );
    Ok(())
}

/// Only an absent local model allows a lexical refresh. Leave partial caches,
/// load errors and configured HTTP providers to the normal semantic builder.
#[cfg(feature = "native-embedder")]
fn missing_model_notice() -> Option<String> {
    use crate::embedder::{BackendPreference, EmbeddingConfig};
    use aicx_embeddings::hf_cache::{HfCacheMiss, find_snapshot_with_file_verbose};

    let config = EmbeddingConfig::from_env();
    match config.backend {
        BackendPreference::Gguf => {}
        BackendPreference::Auto if config.cloud.is_none() => {}
        _ => return None,
    }
    let model = config.resolved_model();
    if let Some(path) = config.model_path {
        return (path.try_exists().ok() == Some(false)).then(|| format!(
            "The local model is missing. Restore {} at the configured path or update AICX_EMBEDDER_PATH, then retry Build index.",
            model.filename
        ));
    }
    match find_snapshot_with_file_verbose(&model.repo, &model.filename) {
        Err(HfCacheMiss::NotPresent) => Some(format!(
            "The local model is missing. Run `hf download {} {}` and retry Build index.",
            model.repo, model.filename
        )),
        _ => None,
    }
}

#[cfg(not(feature = "native-embedder"))]
fn missing_model_notice() -> Option<String> {
    #[cfg(feature = "cloud-embedder")]
    if crate::embedder::EmbeddingConfig::from_env().cloud.is_some() {
        return None;
    }
    Some(
        "This build has no local model. Configure an embedding provider for semantic search."
            .into(),
    )
}

enum DashboardIndexAction {
    Setup,
    BuildIndex,
}

pub(crate) fn build_dashboard_index(home: &Path) -> Result<()> {
    let user_home = crate::source_path::discovery_home().context("No source home directory")?;
    build_index_for_action(home, &user_home, DashboardIndexAction::BuildIndex)
}

fn build_initial_index(home: &Path, user_home: &Path) -> Result<()> {
    build_index_for_action(home, user_home, DashboardIndexAction::Setup)
}

fn build_index_for_action(
    home: &Path,
    user_home: &Path,
    action: DashboardIndexAction,
) -> Result<()> {
    refresh_dashboard_catalog(home, user_home)?;
    use crate::source_index::SourceIndexMode;
    let paused = crate::source_index::current_embedding_pause(home)?.is_some();
    let has_vectors = crate::vector_index::current_has_semantic_index();
    // Saving a provider in Setup does not authorize sending sessions to it.
    // Only Build index may start a new semantic index.
    let semantic = has_vectors || matches!(action, DashboardIndexAction::BuildIndex);
    let missing = (semantic && !paused).then(missing_model_notice).flatten();
    let preserve = has_vectors && missing.is_some();
    if !preserve {
        let mode = if paused {
            SourceIndexMode::Maintain
        } else if semantic && missing.is_none() {
            SourceIndexMode::Semantic
        } else {
            SourceIndexMode::Lexical
        };
        let report = crate::source_index::build_with_mode(
            home,
            &[],
            false,
            false,
            mode,
            crate::progress::select_reporter(true),
        )?;
        if let Some(reason) = report.waiting.or(report.notice.as_deref()) {
            let _ = std::fs::remove_file(home.join(INDEX_ERROR_REL));
            return write_state_line(home, INDEX_PENDING_REL, reason);
        }
    }
    if let Some(hint) = missing {
        let outcome = if preserve {
            "Kept the existing semantic index. Neither keyword nor semantic search was refreshed. New sessions are not indexed."
        } else {
            "Keyword index available. Semantic search is unavailable."
        };
        let notice = crate::redact::redact_secrets(&format!("{outcome} {hint}"));
        write_state_line(home, INDEX_NOTICE_REL, &notice)?;
    }
    Ok(())
}

/// Setup has already replied to the browser. Persist failures for the state endpoint.
pub fn run_onboarding_index_job(home: &Path) {
    track_index_result(home, || {
        let user_home = crate::source_path::discovery_home().context("No source home directory")?;
        build_initial_index(home, &user_home)
    });
}

pub(crate) fn track_index_result(home: &Path, build: impl FnOnce() -> Result<()>) {
    if let Err(error) = build() {
        let _ = std::fs::remove_file(home.join(INDEX_PENDING_REL));
        if missing_model_notice().is_none() {
            let _ = std::fs::remove_file(home.join(INDEX_NOTICE_REL));
        }
        tracing::error!(%error, "dashboard index build failed");
        let detail = clamp_chars(
            &crate::redact::redact_secrets(&format!("{error:#}")),
            INDEX_ERROR_CHAR_CAP,
        );
        let _ = write_state_line(home, INDEX_ERROR_REL, &detail);
    }
}

pub fn locate_service_installer() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os("AICX_MCP_SERVICE_INSTALLER") {
        let path = PathBuf::from(value);
        if path.is_file() {
            return Some(path);
        }
    }
    let filename = match std::env::consts::OS {
        "macos" => "install-mcp-service.sh",
        "linux" => "install-mcp-service-linux.sh",
        "windows" => "install-mcp-service.ps1",
        _ => return None,
    };
    let mut candidates = Vec::new();
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("../../tools").join(filename));
        candidates.push(dir.join("../tools").join(filename));
    }
    candidates.push(PathBuf::from("tools").join(filename));
    candidates.into_iter().find(|path| path.is_file())
}

fn env_flag(name: &str) -> bool {
    matches!(
        std::env::var(name).ok().as_deref(),
        Some("1" | "true" | "yes")
    )
}

/// Both onboarding and the async server use the same HTTP handler.
#[cfg(not(windows))]
pub(crate) fn dashboard_opener(url: &str) -> std::io::Result<Command> {
    #[cfg(target_os = "macos")]
    let mut command = {
        // Send only a small, generated URL to Launch Services over stdin.
        // Close the writer before spawning so the child immediately sees EOF.
        if url.len() > 256 || url.contains(['"', '\\']) || url.chars().any(char::is_control) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let (reader, mut writer) = std::io::pipe()?;
        writeln!(writer, "open location \"{url}\"")?;
        let mut command = Command::new("osascript");
        command.arg("-").stdin(reader);
        command
    };
    #[cfg(not(target_os = "macos"))]
    let mut command = {
        // Linux redemption independently checks the client socket's UID.
        let mut command = Command::new("xdg-open");
        command.arg(url).stdin(Stdio::null());
        command
    };
    command.stdout(Stdio::null()).stderr(Stdio::null());
    Ok(command)
}

#[cfg(not(windows))]
fn open_dashboard(url: &str) -> bool {
    dashboard_opener(url)
        .and_then(|mut command| command.status())
        .is_ok_and(|status| status.success())
}

#[cfg(windows)]
pub(crate) fn open_dashboard(url: &str) -> bool {
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

    // Ask the registered HTTP handler directly. No cmd.exe command line.
    let url: Vec<u16> = url.encode_utf16().chain([0]).collect();
    // SAFETY: NUL-terminated URL lives through the call. All optional
    // arguments are null. ShellExecute returns a value above 32 on success.
    unsafe {
        ShellExecuteW(
            null_mut(),
            null(),
            url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        ) as isize
            > 32
    }
}

/// Serializes tests that mutate process-global `AICX_SERVICE_UNIT`.
#[cfg(test)]
pub(crate) static SERVICE_UNIT_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bare_home_needs_onboarding_until_marker_or_config() {
        let root =
            std::env::temp_dir().join(format!("aicx-onboarding-{}-{}", std::process::id(), "bare"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(needs_onboarding(&root));

        std::fs::write(root.join("config.toml"), "[embedder]\n").unwrap();
        assert!(!needs_onboarding(&root));
        std::fs::remove_file(root.join("config.toml")).unwrap();
        assert!(needs_onboarding(&root));

        mark_complete(&root).unwrap();
        assert!(!needs_onboarding(&root));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn survey_appends_intent_keywords_into_the_existing_phrase_file() {
        let current = crate::parser::intent_phrases::embedded_source();
        let merged =
            merge_intent_keywords(current, &["ship the hybrid listener".into()]).expect("merge");
        assert!(merged.contains("ship the hybrid listener"));
        assert!(merged.contains("[intent]"));
        crate::parser::intent_phrases::reload_from_str(&merged).expect("merged phrases parse");
        let again = merge_intent_keywords(&merged, &["ship the hybrid listener".into()]);
        assert!(again.is_err(), "a repeated phrase is not a second store");
        crate::parser::intent_phrases::reload_from_str(
            crate::parser::intent_phrases::embedded_source(),
        )
        .expect("restore embedded phrases");
    }

    #[test]
    fn survey_writes_phrases_and_invokes_installer_when_service_is_missing() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "aicx-onboarding-apply-{}-{}",
            std::process::id(),
            "survey"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("ran");
        let bin = dir.join("aicx-under-test");
        let script = if cfg!(windows) {
            dir.join("install-mcp-service.ps1")
        } else {
            dir.join("install-mcp-service.sh")
        };
        let body = if cfg!(windows) {
            format!(
                "$utf8 = New-Object System.Text.UTF8Encoding $false\n[System.IO.File]::WriteAllText('{}', $env:AICX_BIN, $utf8)\nexit 0\n",
                log.display().to_string().replace('\'', "''")
            )
        } else {
            format!(
                "#!/bin/sh\nprintf '%s' \"$AICX_BIN\" > '{}'\n",
                log.display().to_string().replace('\'', "'\\''")
            )
        };
        std::fs::write(&script, body).unwrap();
        let missing_unit = dir.join("missing-service-unit");
        let prev_unit = std::env::var_os("AICX_SERVICE_UNIT");
        unsafe {
            std::env::set_var("AICX_SERVICE_UNIT", &missing_unit);
        }
        let applied = apply_onboarding_survey(
            &dir,
            crate::parser::intent_phrases::embedded_source(),
            &["ship the loopback dashboard".into()],
            &InstallOptions {
                dry_run: false,
                platform_is_macos: cfg!(target_os = "macos"),
                script: Some(script),
                bin: Some(bin.clone()),
                port: 8044,
            },
        )
        .expect("apply");
        unsafe {
            match prev_unit {
                Some(value) => std::env::set_var("AICX_SERVICE_UNIT", value),
                None => std::env::remove_var("AICX_SERVICE_UNIT"),
            }
        }
        let written = std::fs::read_to_string(&applied.phrases_path).unwrap();
        assert!(written.contains("ship the loopback dashboard"));
        assert!(applied.phrases_path.ends_with("intent_phrases.toml"));
        if cfg!(target_os = "macos") {
            assert_eq!(applied.service, ServiceInstall::Installed);
        } else {
            assert_eq!(applied.service, ServiceInstall::NativeInstalled);
        }
        let recorded = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            Path::new(recorded.trim().trim_start_matches('\u{feff}')),
            bin.as_path()
        );
        crate::parser::intent_phrases::reload_from_str(
            crate::parser::intent_phrases::embedded_source(),
        )
        .expect("restore embedded phrases");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_save_finishes_survey_with_phrases_local_embedder_and_installer() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "aicx-onboarding-finish-{}-{}",
            std::process::id(),
            "survey"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("ran");
        let bin = dir.join("aicx-under-test");
        let unit = dir.join("service-unit");
        let script = if cfg!(windows) {
            dir.join("install-mcp-service.ps1")
        } else {
            dir.join("install-mcp-service.sh")
        };
        let body = if cfg!(windows) {
            format!(
                "$utf8 = New-Object System.Text.UTF8Encoding $false\n[System.IO.File]::WriteAllText('{}', $env:AICX_BIN, $utf8)\n[System.IO.File]::WriteAllText($env:AICX_SERVICE_UNIT, \"--transport http --host 127.0.0.1 --port 8044 --no-auto-refresh`n\", $utf8)\nexit 0\n",
                log.display().to_string().replace('\'', "''")
            )
        } else {
            format!(
                "#!/bin/sh\nprintf '%s' \"$AICX_BIN\" > '{}'\nprintf '%s\\n' '--transport http --host 127.0.0.1 --port 8044 --no-auto-refresh' > \"$AICX_SERVICE_UNIT\"\n",
                log.display().to_string().replace('\'', "'\\''")
            )
        };
        std::fs::write(&script, body).unwrap();
        assert!(
            needs_full_survey(&dir),
            "unconfigured home must still require the survey"
        );
        let prev_unit = std::env::var_os("AICX_SERVICE_UNIT");
        unsafe {
            std::env::set_var("AICX_SERVICE_UNIT", &unit);
        }
        let applied = apply_onboarding_survey(
            &dir,
            crate::parser::intent_phrases::embedded_source(),
            &["finish the first-start survey".into()],
            &InstallOptions {
                dry_run: false,
                platform_is_macos: cfg!(target_os = "macos"),
                script: Some(script),
                bin: Some(bin.clone()),
                port: 8044,
            },
        )
        .expect("one save must finish when the installer succeeds");
        let survey_done = !needs_full_survey(&dir);
        unsafe {
            match prev_unit {
                Some(value) => std::env::set_var("AICX_SERVICE_UNIT", value),
                None => std::env::remove_var("AICX_SERVICE_UNIT"),
            }
        }
        let written = std::fs::read_to_string(&applied.phrases_path).unwrap();
        assert!(written.contains("finish the first-start survey"));
        assert_eq!(embedder_backend(&dir).as_deref(), Some("gguf"));
        let config = std::fs::read_to_string(dir.join("config.toml")).unwrap();
        assert!(!config.contains("OPENAI_API_KEY"));
        assert!(!config.contains("api_key"));
        if cfg!(target_os = "macos") {
            assert_eq!(applied.service, ServiceInstall::Installed);
        } else {
            assert_eq!(applied.service, ServiceInstall::NativeInstalled);
        }
        let recorded = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            Path::new(recorded.trim().trim_start_matches('\u{feff}')),
            bin.as_path()
        );
        assert!(
            survey_done,
            "after one successful save, needs_full_survey must be false"
        );
        crate::parser::intent_phrases::reload_from_str(
            crate::parser::intent_phrases::embedded_source(),
        )
        .expect("restore embedded phrases");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn installer_failure_leaves_needs_full_survey_true() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let dir = std::env::temp_dir().join(format!(
            "aicx-onboarding-fail-{}-{}",
            std::process::id(),
            "survey"
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = if cfg!(windows) {
            dir.join("install-mcp-service.ps1")
        } else {
            dir.join("install-mcp-service.sh")
        };
        let body = if cfg!(windows) {
            "Write-Error 'installer boom'\nexit 1\n".to_string()
        } else {
            "#!/bin/sh\necho installer boom >&2\nexit 1\n".to_string()
        };
        std::fs::write(&script, body).unwrap();
        let missing_unit = dir.join("missing-service-unit");
        let prev_unit = std::env::var_os("AICX_SERVICE_UNIT");
        unsafe {
            std::env::set_var("AICX_SERVICE_UNIT", &missing_unit);
        }
        let err = apply_onboarding_survey(
            &dir,
            crate::parser::intent_phrases::embedded_source(),
            &["keep the survey open on install failure".into()],
            &InstallOptions {
                dry_run: false,
                platform_is_macos: cfg!(target_os = "macos"),
                script: Some(script),
                bin: Some(dir.join("aicx-under-test")),
                port: 8044,
            },
        )
        .expect_err("a failed installer must not finish onboarding");
        let still_required = needs_full_survey(&dir);
        let install_error = service_error(&dir);
        unsafe {
            match prev_unit {
                Some(value) => std::env::set_var("AICX_SERVICE_UNIT", value),
                None => std::env::remove_var("AICX_SERVICE_UNIT"),
            }
        }
        assert!(
            err.starts_with("install:"),
            "failure must surface as install:…, got {err}"
        );
        assert!(
            still_required,
            "a failed install must leave needs_full_survey true"
        );
        assert!(
            install_error.is_some(),
            "failed install must leave the service error marker"
        );
        assert!(dir.join("intent_phrases.toml").is_file());
        assert_eq!(embedder_backend(&dir).as_deref(), Some("gguf"));
        crate::parser::intent_phrases::reload_from_str(
            crate::parser::intent_phrases::embedded_source(),
        )
        .expect("restore embedded phrases");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_macos_and_dry_run_do_not_pretend_launchd_installed() {
        let skipped = install_launch_agent(&InstallOptions {
            dry_run: false,
            platform_is_macos: false,
            script: None,
            bin: None,
            port: 8044,
        });
        assert_ne!(
            skipped,
            ServiceInstall::Installed,
            "a non-macOS override must not claim the LaunchAgent was installed"
        );

        let dry = install_launch_agent(&InstallOptions {
            dry_run: true,
            platform_is_macos: true,
            script: Some(PathBuf::from("/nope/install-mcp-service.sh")),
            bin: None,
            port: 8044,
        });
        assert!(
            dry.summary().contains("dry-run"),
            "dry-run must not execute the installer"
        );
    }

    #[test]
    fn loopback_service_contract_accepts_readers_and_rejects_embedded_writer() {
        let reader = "--transport http --host 127.0.0.1 --port 8044";
        assert!(service_definition_meets_contract(reader));
        assert!(service_definition_meets_contract(&format!(
            "{reader} --no-auto-refresh"
        )));
        assert!(!service_definition_meets_contract(&format!(
            "{reader} --no-require-auth"
        )));
        assert!(!service_definition_meets_contract(&format!(
            "{reader} --experimental-auto-refresh"
        )));
        assert!(!service_definition_meets_contract(
            "--transport http --host 0.0.0.0 --port 8044"
        ));
        assert!(!service_definition_meets_contract(&format!(
            "{reader}\n<key>EnvironmentVariables</key><dict><key>LIBRAXIS_API_KEY</key><string>x</string></dict>"
        )));
    }

    #[test]
    fn installer_invocation_uses_the_service_script() {
        let dir = std::env::temp_dir().join(format!("aicx-install-stub-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("ran");
        let bin = dir.join("aicx-under-test");
        let script = if cfg!(windows) {
            dir.join("install-mcp-service.ps1")
        } else {
            dir.join("install-mcp-service.sh")
        };
        let body = if cfg!(windows) {
            format!(
                "$utf8 = New-Object System.Text.UTF8Encoding $false\n[System.IO.File]::WriteAllText('{}', $env:AICX_BIN, $utf8)\nexit 0\n",
                log.display().to_string().replace('\'', "''")
            )
        } else {
            format!(
                "#!/bin/sh\nprintf '%s' \"$AICX_BIN\" > '{}'\n",
                log.display().to_string().replace('\'', "'\\''")
            )
        };
        std::fs::write(&script, body).unwrap();
        let outcome = install_launch_agent(&InstallOptions {
            dry_run: false,
            platform_is_macos: cfg!(target_os = "macos"),
            script: Some(script),
            bin: Some(bin.clone()),
            port: 8044,
        });
        if cfg!(target_os = "macos") {
            assert_eq!(outcome, ServiceInstall::Installed);
        } else {
            assert_ne!(
                outcome,
                ServiceInstall::Installed,
                "a non-macOS installer must not claim the LaunchAgent was installed"
            );
            assert_eq!(outcome, ServiceInstall::NativeInstalled);
        }
        let recorded = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            Path::new(recorded.trim().trim_start_matches('\u{feff}')),
            bin.as_path()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_installer_without_override_keeps_configured_storage_home() {
        // Stay outside the checkout. A repo-local config is outside the
        // Windows user allowlist (D:\ runner vs C:\Users) and dirties git status
        // for the provenance test.
        let root = std::env::temp_dir().join(format!(
            "aicx-service-home-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        let configured = root.join("configured-corpus");
        std::fs::create_dir_all(root.join(".aicx")).unwrap();
        std::fs::write(
            root.join(".aicx/config.toml"),
            format!("[storage]\nhome = '{}'\n", configured.display()),
        )
        .unwrap();
        assert_eq!(
            crate::aicx_home::resolve_from(None, Some(&root)).unwrap(),
            configured
        );
        assert_eq!(
            crate::aicx_home::resolve_from(Some(std::ffi::OsString::new()), Some(&root)).unwrap(),
            configured
        );
        assert!(
            EMBEDDED_WINDOWS_SERVICE_INSTALLER
                .contains("Remove-Item Env:AICX_HOME -ErrorAction SilentlyContinue")
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn production_installer_resolves_loopback_argv_without_launchctl() {
        let script = locate_service_installer()
            .expect("repo checkout must resolve the native service installer without a test stub");
        let (filename, embedded) = match std::env::consts::OS {
            "linux" => (
                "install-mcp-service-linux.sh",
                EMBEDDED_LINUX_SERVICE_INSTALLER,
            ),
            "windows" => (
                "install-mcp-service.ps1",
                EMBEDDED_WINDOWS_SERVICE_INSTALLER,
            ),
            _ => ("install-mcp-service.sh", EMBEDDED_MCP_SERVICE_INSTALLER),
        };
        assert_eq!(
            script.file_name().and_then(|name| name.to_str()),
            Some(filename)
        );
        assert!(
            script
                .components()
                .any(|component| component.as_os_str() == "tools"),
            "installer path must stay under tools/, got {}",
            script.display()
        );

        let options = InstallOptions {
            dry_run: true,
            platform_is_macos: true,
            script: Some(script.clone()),
            bin: None,
            port: 8044,
        };
        let invocation = resolve_macos_installer_invocation(&options);
        assert_eq!(invocation.program, "bash");
        assert_eq!(
            invocation.args,
            vec![script.as_os_str().to_os_string()],
            "production must exec the real installer path, not a stub"
        );
        assert!(!invocation.stdin_embedded);
        assert_eq!(invocation.port, 8044);

        let argv = loopback_http_argv(8044);
        assert_eq!(
            argv,
            vec![
                "--transport".to_string(),
                "http".to_string(),
                "--host".to_string(),
                "127.0.0.1".to_string(),
                "--port".to_string(),
                "8044".to_string(),
                "--no-auto-refresh".to_string(),
            ]
        );
        assert!(!argv.iter().any(|arg| arg == "0.0.0.0"));
        assert!(!argv.iter().any(|arg| arg == "--experimental-auto-refresh"));
        assert!(!argv.iter().any(|arg| arg == "--no-require-auth"));

        let body = std::fs::read_to_string(&script).expect("read installer");
        assert_eq!(body, embedded);
        if cfg!(target_os = "macos") {
            assert!(body.contains("HOST=\"${AICX_MCP_HOST:-127.0.0.1}\""));
            assert!(body.contains("PORT=\"${AICX_MCP_PORT:-8044}\""));
        }
        assert!(body.contains("--no-auto-refresh"));
        assert!(!body.contains("--no-require-auth"));
        assert!(!body.contains("0.0.0.0"));
        let program_args = EMBEDDED_MCP_SERVICE_INSTALLER
            .split("<key>ProgramArguments</key>")
            .nth(1)
            .and_then(|rest| rest.split("</array>").next())
            .expect("ProgramArguments array");
        assert!(
            !program_args.contains("--experimental-auto-refresh"),
            "LaunchAgent argv must not enable the embedded writer"
        );
        assert!(program_args.contains("--no-auto-refresh"));
        assert!(program_args.contains("$HOST_XML"));
        assert!(program_args.contains("$PORT_XML"));
        assert!(program_args.contains("<string>serve</string>"));

        let skipped = install_launch_agent(&options);
        assert!(
            skipped.summary().contains("dry-run"),
            "this lock must not call launchctl"
        );
    }

    #[test]
    fn first_start_report_names_the_dashboard_survey() {
        let report = FirstStartReport {
            dashboard_url: "http://127.0.0.1:8044/".into(),
            service: "skipped: dry-run; launchd installer was not executed".into(),
        };
        let rendered = report.render();
        assert!(rendered.contains("onboarding"));
        assert!(rendered.contains("http://127.0.0.1:8044/"));
        assert!(rendered.contains("Type the phrases you use"));
        assert!(rendered.contains("Save stores them on this machine"));
        assert!(rendered.contains("background service"));
        assert!(!rendered.contains("intent_phrases.toml"));
        assert!(!rendered.contains("config.toml"));
        assert!(!rendered.contains("Usage: aicx"));
    }

    #[test]
    fn our_old_service_is_replaced_on_8044() {
        let listeners = [PortListener {
            pid: 9,
            command: "/opt/homebrew/bin/aicx-mcp --host 100.64.0.1 --port 8044".into(),
        }];
        let plan = choose_service_port(&listeners, 8044, &[]);
        assert!(plan.replaced_own_service);
        assert_eq!(plan.port, 8044);
        assert!(plan.foreign.is_none());
    }

    #[test]
    fn foreign_listener_keeps_the_process_and_names_another_port() {
        let listeners = [PortListener {
            pid: 4242,
            command: "nginx: master process".into(),
        }];
        let plan = choose_service_port(&listeners, 8044, &[8045]);
        let foreign = plan.foreign.expect("foreign");
        assert_eq!(plan.port, 8046);
        assert!(!is_our_aicx_process(&foreign.command));
        let text = foreign.instructions();
        assert!(text.contains("nginx: master process"));
        assert!(text.contains("pid 4242"));
        assert!(text.contains("kill 4242"));
        assert!(text.contains("AICX_MCP_PORT=8046 aicx"));
        assert!(text.contains("left that process running"));
    }

    #[test]
    fn empty_home_opens_the_dashboard_path() {
        let root = std::env::temp_dir().join(format!("aicx-first-start-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(
            bare_start_opens_dashboard(&root),
            "no first-run marker must still open/print the dashboard"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn marked_configured_home_stays_on_short_help() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let root = std::env::temp_dir().join(format!("aicx-configured-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("state")).unwrap();
        std::fs::write(root.join("intent_phrases.toml"), "phrases = [\"find\"]\n").unwrap();
        write_embedder_choice(&root, "gguf", None).unwrap();
        std::fs::write(
            root.join("state/whats-new-offered"),
            format!("{}\n", package_version()),
        )
        .unwrap();
        mark_complete(&root).unwrap();
        let unit = root.join("aicx-mcp.plist");
        std::fs::write(
            &unit,
            "--transport http --host 127.0.0.1 --port 18044 --no-auto-refresh\n",
        )
        .unwrap();
        let previous_unit = std::env::var_os("AICX_SERVICE_UNIT");
        unsafe {
            std::env::set_var("AICX_SERVICE_UNIT", &unit);
        }
        let opens = bare_start_opens_dashboard(&root);
        unsafe {
            match previous_unit {
                Some(value) => std::env::set_var("AICX_SERVICE_UNIT", value),
                None => std::env::remove_var("AICX_SERVICE_UNIT"),
            }
        }
        assert!(
            !opens,
            "after this version is configured, bare aicx must not reopen the dashboard"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn configured_version_does_not_open_the_browser() {
        assert!(!steady_state_opens_browser());
        assert!(!survey_required(false, Some("gguf"), true));
    }

    #[test]
    fn local_embedder_choice_does_not_require_an_api_key() {
        let root = std::env::temp_dir().join(format!("aicx-embed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        write_embedder_choice(&root, "gguf", None).unwrap();
        let text = std::fs::read_to_string(root.join("config.toml")).unwrap();
        assert!(text.contains("backend = \"gguf\"") || text.contains("backend = 'gguf'"));
        assert!(!text.contains("OPENAI_API_KEY"));
        assert_eq!(embedder_backend(&root).as_deref(), Some("gguf"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn open_is_skipped_until_loopback_accepts_and_after_timeout() {
        // Ephemeral port — never touch the operator's real 8044.
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let port = probe.local_addr().expect("addr").port();
        drop(probe);

        let timed_out = wait_until_loopback_accepts(port, Duration::from_millis(250));
        assert!(
            timed_out.is_err(),
            "nothing listening must time out: {timed_out:?}"
        );
        assert!(
            !should_open_dashboard(true, false, timed_out.is_ok()),
            "timeout must not open the browser"
        );

        let listener = std::net::TcpListener::bind(("127.0.0.1", port)).expect("bind fake");
        let acceptor = std::thread::spawn(move || {
            let _ = listener.accept();
        });
        let ready = wait_until_loopback_accepts(port, Duration::from_secs(2));
        assert!(
            ready.is_ok(),
            "fake listener must satisfy the ready wait: {ready:?}"
        );
        assert!(
            should_open_dashboard(true, false, ready.is_ok()),
            "open is allowed only after accept"
        );
        assert!(
            !should_open_dashboard(true, true, true),
            "dry-run must still skip open"
        );
        assert!(
            !should_open_dashboard(false, false, true),
            "no-GUI must still skip open"
        );
        // Never call open_dashboard / launchctl — the gate is the contract under test.
        let _ = acceptor.join();
    }

    fn scratch_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "aicx-onboarding-pillars-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(path: &Path, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn read_toml(path: &Path) -> toml::Value {
        toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn dry_run_options() -> InstallOptions {
        InstallOptions {
            dry_run: true,
            platform_is_macos: cfg!(target_os = "macos"),
            script: None,
            bin: None,
            port: 8044,
        }
    }

    fn restore_embedded_phrases() {
        crate::parser::intent_phrases::reload_from_str(
            crate::parser::intent_phrases::embedded_source(),
        )
        .expect("restore embedded phrases");
    }

    /// Point `AICX_SERVICE_UNIT` at `unit` for one test, and put it back even on
    /// panic. Hold `SERVICE_UNIT_ENV_LOCK` for as long as this lives.
    struct ServiceUnitOverride(Option<std::ffi::OsString>);

    impl ServiceUnitOverride {
        fn set(unit: &Path) -> Self {
            let previous = std::env::var_os("AICX_SERVICE_UNIT");
            unsafe {
                std::env::set_var("AICX_SERVICE_UNIT", unit);
            }
            Self(previous)
        }
    }

    impl Drop for ServiceUnitOverride {
        fn drop(&mut self) {
            unsafe {
                match self.0.take() {
                    Some(value) => std::env::set_var("AICX_SERVICE_UNIT", value),
                    None => std::env::remove_var("AICX_SERVICE_UNIT"),
                }
            }
        }
    }

    fn write_claude_session(user_home: &Path, lines: &[&str]) {
        let session = "99999999-9999-4999-8999-999999999999";
        let mut body = String::new();
        for (index, text) in lines.iter().enumerate() {
            let row = serde_json::json!({
                "type": "user",
                "cwd": "/tmp/demo",
                "sessionId": session,
                "timestamp": format!("2026-07-13T10:00:{index:02}.000Z"),
                "message": { "role": "user", "content": text },
            });
            body.push_str(&format!("{row}\n"));
        }
        let reply = serde_json::json!({
            "type": "assistant",
            "sessionId": session,
            "timestamp": "2026-07-13T10:01:00.000Z",
            "message": {
                "role": "assistant",
                "model": "claude-opus-4-8",
                "content": [{ "type": "text", "text": "Odpowiedz." }],
            },
        });
        body.push_str(&format!("{reply}\n"));
        write_file(
            &user_home
                .join(".claude/projects/-tmp-demo")
                .join(format!("{session}.jsonl")),
            &body,
        );
    }

    #[test]
    fn opening_the_dashboard_does_not_finish_onboarding() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let home = scratch_dir("no-premature-mark");
        let _unit = ServiceUnitOverride::set(&home.join("missing-unit"));
        let opened = open_first_start(&home, true, dry_run_options()).unwrap();
        assert!(matches!(opened, FirstStart::Opened(_)));
        assert!(
            !home.join(MARKER_REL).exists(),
            "only a finished save may write the completion marker"
        );
        assert!(needs_onboarding(&home));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn embedder_profiles_accept_every_contract_name() {
        for (sent, stored) in [
            ("base", "base"),
            ("0.6b", "base"),
            ("dev", "dev"),
            ("1.7b", "dev"),
            ("premium", "premium"),
            ("1.7b-q6", "premium"),
            ("large", "large"),
            ("pro", "large"),
            ("4b", "large"),
            ("f2llm-4b", "large"),
            ("max", "max"),
            ("ultra", "max"),
            ("8b", "max"),
            ("f2llm-8b", "max"),
            (" 1.7B ", "dev"),
        ] {
            assert_eq!(canonical_embedder_profile(sent), Some(stored), "{sent}");
        }
        assert_eq!(canonical_embedder_profile("huge"), None);
    }

    #[test]
    fn embedder_choice_lands_in_the_canonical_section_beside_other_config() {
        let home = scratch_dir("embedder");
        write_file(
            &home.join("config.toml"),
            "[storage]\nhome = \"/elsewhere\"\n\n[embedder]\nthreads = 4\n",
        );
        write_embedder_config(
            &home,
            &EmbedderOnboardingSelection {
                backend: "gguf".into(),
                profile: "1.7b".into(),
                ..Default::default()
            },
        )
        .unwrap();
        let config = read_toml(&home.join("config.toml"));
        assert_eq!(config["embedder"]["backend"].as_str(), Some("gguf"));
        assert_eq!(config["embedder"]["profile"].as_str(), Some("dev"));
        assert_eq!(config["embedder"]["threads"].as_integer(), Some(4));
        assert_eq!(config["storage"]["home"].as_str(), Some("/elsewhere"));
        assert!(config["embedder"].get("cloud").is_none());
        assert_eq!(embedder_backend(&home).as_deref(), Some("gguf"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn cloud_choice_names_the_key_variable_and_refuses_anything_that_holds_a_secret() {
        let home = scratch_dir("embedder-cloud");
        let cloud = EmbedderOnboardingSelection {
            backend: "cloud".into(),
            cloud_url: "https://embed.example.test/v1/embeddings".into(),
            cloud_model: "embed-small".into(),
            cloud_api_key_env: "AICX_TEST_EMBED_KEY".into(),
            ..Default::default()
        };
        write_embedder_config(&home, &cloud).unwrap();
        let path = home.join("config.toml");
        let config = read_toml(&path);
        let section = &config["embedder"]["cloud"];
        assert_eq!(
            section["url"].as_str(),
            Some("https://embed.example.test/v1/embeddings")
        );
        assert_eq!(section["model"].as_str(), Some("embed-small"));
        assert_eq!(section["api_key_env"].as_str(), Some("AICX_TEST_EMBED_KEY"));
        let before = std::fs::read_to_string(&path).unwrap();

        let refused = [
            EmbedderOnboardingSelection {
                cloud_api_key_env: "sk-pasted-secret-value".into(),
                ..cloud.clone()
            },
            EmbedderOnboardingSelection {
                cloud_url: "https://user:hunter2@embed.example.test/v1".into(),
                ..cloud.clone()
            },
            EmbedderOnboardingSelection {
                cloud_url: "https://embed.example.test/v1?key=hunter2".into(),
                ..cloud.clone()
            },
            EmbedderOnboardingSelection {
                backend: "mystery".into(),
                ..cloud.clone()
            },
            EmbedderOnboardingSelection {
                profile: "huge".into(),
                ..cloud.clone()
            },
        ];
        for selection in &refused {
            let error = format!("{:#}", write_embedder_config(&home, selection).unwrap_err());
            assert!(!error.contains("sk-pasted"), "secret echoed: {error}");
            assert!(!error.contains("hunter2"), "secret echoed: {error}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), before);
        }

        let bare = scratch_dir("embedder-cloud-bare");
        let without_url = EmbedderOnboardingSelection {
            backend: "cloud".into(),
            ..Default::default()
        };
        assert!(write_embedder_config(&bare, &without_url).is_err());
        assert!(!bare.join("config.toml").exists());
        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&bare);
    }

    #[test]
    fn wiring_points_selected_clients_at_the_service_and_keeps_everything_else() {
        let user_home = scratch_dir("wire");
        let aicx_home = scratch_dir("wire-aicx");
        write_file(&aicx_home.join("auth-token"), "unit-test-token\n");
        let claude = user_home.join(".claude.json");
        write_file(
            &claude,
            r#"{"theme":"dark","mcpServers":{"aicx":{"command":"/old/aicx-mcp","args":[]},"other":{"command":"keep-me"}}}"#,
        );
        let codex = user_home.join(".codex/config.toml");
        write_file(
            &codex,
            "[mcp_servers.other]\nurl = \"https://other.example/mcp\"\n\n[mcp_servers.aicx]\ncommand = \"/old/aicx-mcp\"\nargs = [\"serve\"]\n\n[mcp_servers.aicx.tools.aicx_search]\napproval_mode = \"approve\"\n",
        );
        let agy_cfg = user_home.join(".gemini/config/mcp_config.json");
        write_file(
            &agy_cfg,
            r#"{"mcpServers":{"aicx":{"disabled":true,"serverUrl":"http://127.0.0.1:1/mcp"},"context7":{"disabled":false,"serverUrl":"https://example.test/mcp"}}}"#,
        );
        let agy_antigravity = user_home.join(".gemini/antigravity/mcp_config.json");
        write_file(&agy_antigravity, "{}\n");
        let selected: Vec<String> = ["claude", "codex", "gemini", "agy"]
            .into_iter()
            .map(String::from)
            .collect();

        let report = wire_mcp_clients_in(&aicx_home, &user_home, 18044, &selected);
        assert_eq!(report.wired, ["claude", "codex", "gemini", "agy"]);
        assert!(report.skipped.is_empty(), "{:?}", report.skipped);
        assert!(report.failed.is_empty(), "{:?}", report.failed);

        let expected_headers = serde_json::json!({ "Authorization": "Bearer unit-test-token" });
        let wired = read_json(&claude);
        assert_eq!(
            wired["mcpServers"]["aicx"],
            serde_json::json!({
                "type": "http",
                "url": "http://127.0.0.1:18044/mcp",
                "headers": expected_headers,
            })
        );
        assert_eq!(wired["mcpServers"]["other"]["command"], "keep-me");
        assert_eq!(wired["theme"], "dark");

        let codex_raw = std::fs::read_to_string(&codex).unwrap();
        let codex_toml = read_toml(&codex);
        assert_eq!(
            codex_toml["mcp_servers"]["aicx"]["url"].as_str(),
            Some("http://127.0.0.1:18044/mcp")
        );
        assert_eq!(
            codex_toml["mcp_servers"]["aicx"]["http_headers"]["Authorization"].as_str(),
            Some("Bearer unit-test-token")
        );
        assert!(codex_toml["mcp_servers"]["aicx"].get("command").is_none());
        assert_eq!(
            codex_toml["mcp_servers"]["aicx"]["tools"]["aicx_search"]["approval_mode"].as_str(),
            Some("approve"),
            "Codex [mcp_servers.aicx.tools.*] subsection must be preserved"
        );
        assert_eq!(
            codex_toml["mcp_servers"]["other"]["url"].as_str(),
            Some("https://other.example/mcp")
        );

        let gemini = user_home.join(".gemini/settings.json");
        assert_eq!(
            read_json(&gemini)["mcpServers"]["aicx"],
            serde_json::json!({
                "httpUrl": "http://127.0.0.1:18044/mcp",
                "url": "http://127.0.0.1:18044/mcp",
                "headers": expected_headers,
            })
        );
        for agy_path in [&agy_cfg, &agy_antigravity] {
            let wired = read_json(agy_path);
            assert_eq!(
                wired["mcpServers"]["aicx"],
                serde_json::json!({
                    "serverUrl": "http://127.0.0.1:18044/mcp",
                    "headers": expected_headers,
                    "disabled": false,
                })
            );
        }
        assert_eq!(
            read_json(&agy_cfg)["mcpServers"]["context7"]["serverUrl"],
            "https://example.test/mcp"
        );

        let before: Vec<String> = [&claude, &codex, &gemini, &agy_cfg, &agy_antigravity]
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect();
        let again = wire_mcp_clients_in(&aicx_home, &user_home, 18044, &selected);
        assert_eq!(again, report, "wiring twice changes nothing");
        let after: Vec<String> = [&claude, &codex, &gemini, &agy_cfg, &agy_antigravity]
            .iter()
            .map(|path| std::fs::read_to_string(path).unwrap())
            .collect();
        assert_eq!(before, after);
        assert_eq!(std::fs::read_to_string(&codex).unwrap(), codex_raw);

        let clients = inspect_mcp_clients(Some(&aicx_home), &user_home, 18044);
        let ids: Vec<&str> = clients.iter().map(|client| client.id).collect();
        assert_eq!(ids, ["claude", "codex", "gemini", "agy"]);
        assert!(clients.iter().all(|client| client.detected && client.wired));
        assert!(
            inspect_mcp_clients(Some(&aicx_home), &user_home, 18045)
                .iter()
                .all(|client| !client.wired),
            "an entry on another port is not wired to this service"
        );

        // An absent client (including Claude whose parent is $HOME) is skipped, not created.
        let empty_user = scratch_dir("wire-empty-user");
        let empty_report = wire_mcp_clients_in(&aicx_home, &empty_user, 18044, &selected);
        assert!(empty_report.wired.is_empty());
        assert_eq!(empty_report.skipped, ["claude", "codex", "gemini", "agy"]);
        assert!(!empty_user.join(".claude.json").exists());
        assert!(!empty_user.join(".codex").exists());
        let _ = std::fs::remove_dir_all(&user_home);
        let _ = std::fs::remove_dir_all(&aicx_home);
        let _ = std::fs::remove_dir_all(&empty_user);
    }

    /// Somebody already connected this client and chose where its credential
    /// comes from. Writing the token in plain text there would be a downgrade.
    #[test]
    fn wiring_leaves_a_client_that_brings_its_own_credential() {
        let url = "http://127.0.0.1:18044/mcp";
        let cases = [
            (
                "claude",
                ".claude.json",
                format!(
                    r#"{{"mcpServers":{{"aicx":{{"type":"http","url":"{url}","headersHelper":"/opt/helper"}}}}}}"#
                ),
            ),
            (
                "claude",
                ".claude.json",
                format!(
                    r#"{{"mcpServers":{{"memory":{{"type":"streamable-http","url":"{url}","headersHelper":"/opt/helper"}}}}}}"#
                ),
            ),
            (
                "claude",
                ".claude.json",
                format!(
                    r#"{{"mcpServers":{{"aicx":{{"type":"http","url":"{url}","headers":{{"Authorization":"Bearer ${{AICX_TOKEN}}"}}}}}}}}"#
                ),
            ),
            (
                "codex",
                ".codex/config.toml",
                format!(
                    "# mine\n[mcp_servers.aicx]\nurl = \"{url}\"\nbearer_token_env_var = \"AICX_TOKEN\"\n"
                ),
            ),
            (
                "codex",
                ".codex/config.toml",
                format!(
                    "[mcp_servers.aicx]\nurl = \"{url}\"\nenv_http_headers = {{ Authorization = \"AICX_HEADER\" }}\n"
                ),
            ),
        ];
        for (client, rel, body) in cases {
            let user_home = scratch_dir("wire-own-credential");
            let aicx_home = scratch_dir("wire-own-credential-aicx");
            write_file(&aicx_home.join("auth-token"), "unit-test-token\n");
            let path = user_home.join(rel);
            write_file(&path, &body);
            let report = wire_mcp_clients_in(&aicx_home, &user_home, 18044, &[client.to_string()]);
            assert_eq!(report.wired, [client], "{body}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
            let wired = inspect_mcp_clients(Some(&aicx_home), &user_home, 18044)
                .into_iter()
                .any(|row| row.id == client && row.wired);
            assert!(wired, "the dashboard must show it as connected: {body}");
            let _ = std::fs::remove_dir_all(&user_home);
            let _ = std::fs::remove_dir_all(&aicx_home);
        }
    }

    /// Our own entry can need repair: another port, switched off, or no type.
    /// Whoever set it up still decides where its credential comes from.
    #[test]
    fn repairing_an_entry_keeps_its_own_credential() {
        let url = "http://127.0.0.1:18044/mcp";
        let json = |entry: &str| format!(r#"{{"mcpServers":{{"aicx":{entry}}}}}"#);
        let helper = r#""headersHelper":"/opt/helper""#;
        let variable = r#""headers":{"Authorization":"Bearer ${AICX_TOKEN}","X-Team":"blue"}"#;
        let mut cases = Vec::new();
        for own in [helper, variable] {
            for entry in [
                format!(r#"{{"type":"http","url":"http://localhost:18099/mcp",{own}}}"#),
                format!(r#"{{"type":"http","url":"{url}","disabled":true,{own}}}"#),
                format!(r#"{{"url":"{url}",{own}}}"#),
            ] {
                cases.push(("claude", ".claude.json", json(&entry), own.to_string()));
            }
        }
        for own in [
            "bearer_token_env_var = \"AICX_TOKEN\"",
            "env_http_headers = { Authorization = \"AICX_HEADER\" }",
        ] {
            for head in [
                "url = \"http://127.0.0.1:18099/mcp\"".to_string(),
                format!("url = \"{url}\"\nenabled = false"),
            ] {
                let body = format!("# mine\n[mcp_servers.aicx]\n{head}\n{own}\n");
                cases.push(("codex", ".codex/config.toml", body, own.to_string()));
            }
        }
        for (client, rel, body, own) in cases {
            for token in [Some("unit-test-token"), None] {
                let user_home = scratch_dir("wire-repair");
                let path = user_home.join(rel);
                write_file(&path, &body);
                let clients = [client.to_string()];
                let report = wire_mcp_clients_with_token(&user_home, 18044, &clients, token);
                assert_eq!(report.wired, [client], "{body}");
                let raw = std::fs::read_to_string(&path).unwrap();
                assert!(!raw.contains("unit-test-token"), "{body}\n---\n{raw}");
                if client == "claude" {
                    let entry = read_json(&path)["mcpServers"]["aicx"].clone();
                    assert_eq!(entry["type"], "http", "{raw}");
                    assert_eq!(entry["url"], url, "{raw}");
                    assert_ne!(entry["disabled"], true, "{raw}");
                    let own: serde_json::Value =
                        serde_json::from_str(&format!("{{{own}}}")).unwrap();
                    for (key, value) in own.as_object().unwrap() {
                        assert_eq!(&entry[key], value, "{raw}");
                    }
                } else {
                    assert!(raw.starts_with("# mine\n") && raw.contains(&own), "{raw}");
                    let entry = read_toml(&path)["mcp_servers"]["aicx"].clone();
                    assert_eq!(entry["url"].as_str(), Some(url), "{raw}");
                    let enabled = entry.get("enabled").and_then(toml::Value::as_bool);
                    assert_ne!(enabled, Some(false), "{raw}");
                }
                // Repaired once, so a second run has nothing left to do.
                wire_mcp_clients_with_token(&user_home, 18044, &clients, token);
                assert_eq!(std::fs::read_to_string(&path).unwrap(), raw);
                let _ = std::fs::remove_dir_all(&user_home);
            }
        }
    }

    /// An empty name leads to no credential, so the client is not connected.
    #[test]
    fn an_empty_credential_source_does_not_count() {
        let user_home = scratch_dir("wire-empty-source");
        let codex = user_home.join(".codex/config.toml");
        write_file(
            &codex,
            "[mcp_servers.aicx]\nurl = \"http://127.0.0.1:18044/mcp\"\nenv_http_headers = { Authorization = \" \" }\n",
        );
        let clients = ["codex".to_string()];
        wire_mcp_clients_with_token(&user_home, 18044, &clients, Some("unit-test-token"));
        let entry = read_toml(&codex)["mcp_servers"]["aicx"].clone();
        assert_eq!(
            entry["http_headers"]["Authorization"].as_str(),
            Some("Bearer unit-test-token")
        );
        let _ = std::fs::remove_dir_all(&user_home);
    }

    /// Saving the same choice again must work in every valid layout.
    #[test]
    fn saving_the_same_embedder_accepts_inline_tables() {
        let home = scratch_dir("embedder-inline");
        let path = home.join("config.toml");
        let same = EmbedderOnboardingSelection {
            backend: "cloud".into(),
            cloud_url: "https://embed.example.test".into(),
            cloud_model: "m".into(),
            ..Default::default()
        };
        for body in [
            "[embedder]\nbackend = \"cloud\"\ncloud = { url = \"https://embed.example.test\", model = \"m\" }\n",
            "[embedder]\nbackend = \"cloud\"\ncloud.url = \"https://embed.example.test\"\ncloud.model = \"m\"\n",
        ] {
            write_file(&path, body);
            write_embedder_config(&home, &same).unwrap();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A credential meant for another server must never reach this one.
    #[test]
    fn replacing_a_remote_entry_drops_its_credential() {
        let user_home = scratch_dir("wire-remote");
        let claude = user_home.join(".claude.json");
        write_file(
            &claude,
            r#"{"mcpServers":{"aicx":{"type":"http","url":"https://memory.example.test/mcp","headersHelper":"/opt/helper"}}}"#,
        );
        let codex = user_home.join(".codex/config.toml");
        write_file(
            &codex,
            "[mcp_servers.aicx]\nurl = \"http://127.0.0.1.example.test:18044/mcp\"\nbearer_token_env_var = \"REMOTE_TOKEN\"\n",
        );
        wire_mcp_clients_with_token(
            &user_home,
            18044,
            &["claude".to_string(), "codex".to_string()],
            Some("unit-test-token"),
        );
        let entry = read_json(&claude)["mcpServers"]["aicx"].clone();
        assert!(entry.get("headersHelper").is_none(), "{entry}");
        assert_eq!(entry["headers"]["Authorization"], "Bearer unit-test-token");
        let entry = read_toml(&codex)["mcp_servers"]["aicx"].clone();
        assert!(entry.get("bearer_token_env_var").is_none(), "{entry}");
        assert_eq!(
            entry["http_headers"]["Authorization"].as_str(),
            Some("Bearer unit-test-token")
        );
        let _ = std::fs::remove_dir_all(&user_home);
    }

    #[test]
    fn wiring_does_not_register_the_same_service_twice() {
        let url = "http://localhost:18044/mcp";
        let cases = [
            (
                "claude",
                ".claude.json",
                format!(
                    r#"{{"mcpServers":{{"aicx-local":{{"type":"http","url":"{url}","headersHelper":"/opt/helper"}}}}}}"#
                ),
            ),
            (
                "gemini",
                ".gemini/settings.json",
                format!(
                    r#"{{"mcpServers":{{"memory":{{"httpUrl":"{url}","headers":{{"Authorization":"Bearer unit-test-token"}}}}}}}}"#
                ),
            ),
            (
                "codex",
                ".codex/config.toml",
                format!(
                    "[mcp_servers.aicx-local]\nurl = \"{url}\"\nbearer_token_env_var = \"AICX_TOKEN\"\n"
                ),
            ),
        ];
        for (client, rel, body) in cases {
            let user_home = scratch_dir("wire-alias");
            let path = user_home.join(rel);
            write_file(&path, &body);
            let report = wire_mcp_clients_with_token(
                &user_home,
                18044,
                &[client.to_string()],
                Some("unit-test-token"),
            );
            assert_eq!(report.wired, [client], "{body}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), body);

            // Another service, or a switched-off entry, is not this connection.
            write_file(&path, &body.replace("18044", "18045"));
            wire_mcp_clients_with_token(
                &user_home,
                18044,
                &[client.to_string()],
                Some("unit-test-token"),
            );
            let raw = std::fs::read_to_string(&path).unwrap();
            assert!(raw.contains("http://127.0.0.1:18044/mcp"), "{raw}");
            assert!(raw.contains("http://localhost:18045/mcp"), "{raw}");
            let _ = std::fs::remove_dir_all(&user_home);
        }
    }

    #[test]
    fn wiring_refreshes_an_old_token_and_nothing_else() {
        let user_home = scratch_dir("wire-refresh");
        let claude = user_home.join(".claude.json");
        write_file(
            &claude,
            r#"{"mcpServers":{"aicx":{"type":"http","url":"http://127.0.0.1:18044/mcp","timeout":90000,"headers":{"Authorization":"Bearer old","X-Team":"blue"}}}}"#,
        );
        let codex = user_home.join(".codex/config.toml");
        write_file(
            &codex,
            "[mcp_servers.aicx]\nurl = \"http://127.0.0.1:18044/mcp\"\nstartup_timeout_sec = 20\nhttp_headers = { Authorization = \"Bearer old\", X-Team = \"blue\" }\n",
        );
        let report = wire_mcp_clients_with_token(
            &user_home,
            18044,
            &["claude".to_string(), "codex".to_string()],
            Some("unit-test-token"),
        );
        assert_eq!(report.wired, ["claude", "codex"]);
        assert_eq!(
            read_json(&claude)["mcpServers"]["aicx"],
            serde_json::json!({
                "type": "http",
                "url": "http://127.0.0.1:18044/mcp",
                "timeout": 90000,
                "headers": { "Authorization": "Bearer unit-test-token", "X-Team": "blue" },
            })
        );
        let entry = read_toml(&codex)["mcp_servers"]["aicx"].clone();
        assert_eq!(entry["startup_timeout_sec"].as_integer(), Some(20));
        assert_eq!(
            entry["http_headers"]["Authorization"].as_str(),
            Some("Bearer unit-test-token")
        );
        assert_eq!(entry["http_headers"]["X-Team"].as_str(), Some("blue"));
        let _ = std::fs::remove_dir_all(&user_home);
    }

    #[test]
    fn saving_the_embedder_keeps_comments_and_order() {
        let home = scratch_dir("embedder-comments");
        let path = home.join("config.toml");
        let body = "# my notes\n[retrieval.decision]\nurl = \"https://decide.example.test\" # do not touch\nmodel = \"m\"\n\n[embedder]\nthreads = 4\nbackend = \"gguf\" # local\nprofile = \"base\"\n\n[embedder.cloud]\nurl = \"https://old.example.test\"\napi_key_env = \"KEY\"\n\n[another]\nz = 1\na = 2\n";
        write_file(&path, body);
        let same = EmbedderOnboardingSelection {
            backend: "gguf".into(),
            ..Default::default()
        };
        write_embedder_config(&home, &same).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);

        write_embedder_choice(&home, "cloud", Some("https://new.example.test")).unwrap();
        let after = std::fs::read_to_string(&path).unwrap();
        for kept in [
            "# my notes\n[retrieval.decision]\nurl = \"https://decide.example.test\" # do not touch\nmodel = \"m\"\n",
            "threads = 4\n",
            "api_key_env = \"KEY\"\n",
            "[another]\nz = 1\na = 2\n",
        ] {
            assert!(after.contains(kept), "{kept}\n---\n{after}");
        }
        let config = read_toml(&path);
        assert_eq!(config["embedder"]["backend"].as_str(), Some("cloud"));
        assert_eq!(
            config["embedder"]["cloud"]["url"].as_str(),
            Some("https://new.example.test")
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn wiring_keeps_an_existing_token_on_a_matching_entry() {
        let user_home = scratch_dir("wire-token");
        let claude = user_home.join(".claude.json");
        let body = r#"{"mcpServers":{"aicx":{"type":"http","url":"http://127.0.0.1:18044/mcp","headers":{"Authorization":"Bearer unit-test-token"}}}}"#;
        write_file(&claude, body);
        let report = wire_mcp_clients_with_token(&user_home, 18044, &["claude".to_string()], None);
        assert_eq!(report.wired, ["claude"]);
        assert_eq!(std::fs::read_to_string(&claude).unwrap(), body);

        let moved = wire_mcp_clients_with_token(&user_home, 18045, &["claude".to_string()], None);
        assert_eq!(moved.wired, ["claude"]);
        let entry = read_json(&claude)["mcpServers"]["aicx"].clone();
        assert_eq!(entry["type"], "http");
        assert_eq!(entry["url"], "http://127.0.0.1:18045/mcp");
        assert_eq!(entry["headers"]["Authorization"], "Bearer unit-test-token");
        let _ = std::fs::remove_dir_all(&user_home);
    }

    #[test]
    fn wiring_refuses_what_it_cannot_read_and_ignores_unknown_clients() {
        let user_home = scratch_dir("wire-refuse");
        let broken = user_home.join(".codex/config.toml");
        write_file(&broken, "[mcp_servers\nnot valid toml");
        let not_object = user_home.join(".claude.json");
        write_file(&not_object, "[1, 2]");
        let report = wire_mcp_clients_with_token(
            &user_home,
            18044,
            &[
                "codex".to_string(),
                "claude".to_string(),
                "../../etc/passwd".to_string(),
            ],
            Some("unit-test-token"),
        );
        assert!(report.wired.is_empty());
        assert_eq!(report.failed.len(), 3, "{:?}", report.failed);
        assert!(report.failed[0].starts_with("codex:"));
        assert!(report.failed[1].starts_with("claude:"));
        assert!(report.failed[2].contains("unknown MCP client"));
        assert_eq!(
            std::fs::read_to_string(&broken).unwrap(),
            "[mcp_servers\nnot valid toml"
        );
        assert_eq!(std::fs::read_to_string(&not_object).unwrap(), "[1, 2]");
        let _ = std::fs::remove_dir_all(&user_home);
    }

    #[cfg(unix)]
    #[test]
    fn wiring_writes_through_a_symlink_and_tightens_mode_to_0600() {
        use std::os::unix::fs::PermissionsExt;

        let user_home = scratch_dir("wire-symlink");
        let real = user_home.join("dotfiles/claude.json");
        write_file(&real, "{}\n");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = user_home.join(".claude.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let report = wire_mcp_clients_with_token(
            &user_home,
            18044,
            &["claude".to_string()],
            Some("unit-test-token"),
        );
        assert_eq!(report.wired, ["claude"]);
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            read_json(&real)["mcpServers"]["aicx"]["url"],
            "http://127.0.0.1:18044/mcp"
        );
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );

        // Even if permissions loosen later while the entry stays wired, a rerun re-tightens to 0600.
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o644)).unwrap();
        let rerun = wire_mcp_clients_with_token(
            &user_home,
            18044,
            &["claude".to_string()],
            Some("unit-test-token"),
        );
        assert_eq!(rerun.wired, ["claude"]);
        assert_eq!(
            std::fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let _ = std::fs::remove_dir_all(&user_home);
    }

    #[test]
    fn source_shape_follows_the_catalog_rules() {
        let session = "99999999-9999-4999-8999-999999999999";
        for (kind, path, expected) in [
            (
                AgentKind::Claude,
                "/h/.claude/projects/p/s.jsonl".to_string(),
                true,
            ),
            (
                AgentKind::Claude,
                "/h/.claude/projects/p/notes.txt".to_string(),
                false,
            ),
            (
                AgentKind::Grok,
                "/h/.grok/sessions/x/chat_history.jsonl".to_string(),
                true,
            ),
            (
                AgentKind::Grok,
                "/h/.grok/sessions/x/updates.jsonl".to_string(),
                false,
            ),
            (
                AgentKind::Kimi,
                "/h/.kimi-code/sessions/x/wire.jsonl".to_string(),
                true,
            ),
            (
                AgentKind::Kimi,
                "/h/.kimi-code/sessions/x/other.jsonl".to_string(),
                false,
            ),
            (
                AgentKind::Gemini,
                "/h/.gemini/tmp/p/chats/session-1.json".to_string(),
                true,
            ),
            (
                AgentKind::Gemini,
                "/h/.gemini/tmp/p/logs.json".to_string(),
                false,
            ),
            (
                AgentKind::Cursor,
                format!("/h/.cursor/projects/p/agent-transcripts/{session}/{session}.jsonl"),
                true,
            ),
            (
                AgentKind::Cursor,
                "/h/.cursor/projects/p/agent-tools/t.jsonl".to_string(),
                false,
            ),
        ] {
            assert_eq!(is_source_file(kind, Path::new(&path)), expected, "{path}");
        }
    }

    #[test]
    fn source_count_stops_at_its_cap_and_says_so() {
        let root = scratch_dir("source-cap");
        let session_dir = root.join("project");
        std::fs::create_dir_all(&session_dir).unwrap();
        for index in 0..=SOURCE_FILE_CAP {
            std::fs::write(session_dir.join(format!("{index}.jsonl")), "").unwrap();
        }
        assert_eq!(
            count_source_files(std::slice::from_ref(&root), AgentKind::Claude),
            (SOURCE_FILE_CAP, true)
        );
        assert_eq!(
            count_source_files(&[root.join("absent")], AgentKind::Claude),
            (0, false)
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn service_port_reads_plist_and_command_line_units() {
        let plist = "<string>--port</string>\n    <string>8044</string>\n    <string>--no-require-auth</string>";
        assert_eq!(service_definition_port(plist), Some(8044));
        assert_eq!(
            service_definition_port("--transport http --port 18044 --no-require-auth"),
            Some(18044)
        );
        assert_eq!(service_definition_port("--transport http"), None);
    }

    #[test]
    fn readiness_reads_the_machine_instead_of_guessing() {
        crate::test_home::isolated_home!();
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let root = scratch_dir("readiness");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        write_file(&user_home.join(".claude/projects/p/one.jsonl"), "{}\n");
        write_file(&user_home.join(".claude/projects/p/notes.txt"), "");
        write_file(&user_home.join(".grok/sessions/s/chat_history.jsonl"), "");
        write_file(&user_home.join(".grok/sessions/s/updates.jsonl"), "");

        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let service_port = listener.local_addr().unwrap().port();
        let unit = root.join("service-unit");
        write_file(
            &unit,
            &format!("--transport http --host 127.0.0.1 --port {service_port} --no-auto-refresh\n"),
        );
        let _unit = ServiceUnitOverride::set(&unit);
        write_file(&reindex_unit_path(&user_home), "<plist/>\n");
        write_file(
            &user_home.join(".claude.json"),
            &format!(
                r#"{{"mcpServers":{{"aicx":{{"type":"http","url":"{}"}}}}}}"#,
                client_mcp_url(service_port)
            ),
        );
        write_file(&crate::catalog::sessions_path_for(&home), "{}\n{}\n\n");

        let state = inspect_onboarding_readiness_in(&home, &user_home, 8044, true);
        assert!(state.survey_required, "no phrase file and no embedder yet");
        assert!(!state.ready);
        assert!(state.rebuilding);
        assert_eq!(state.home_dir, home.display().to_string());

        let agents: Vec<&str> = state.sources.iter().map(|source| source.agent).collect();
        assert_eq!(
            agents,
            [
                "claude",
                "codex",
                "codescribe",
                "cursor",
                "gemini",
                "agy",
                "grok",
                "junie",
                "kimi",
                "copilot",
                "omp"
            ]
        );
        let row = |agent: &str| state.sources.iter().find(|s| s.agent == agent).unwrap();
        assert!(row("claude").detected);
        assert_eq!(row("claude").session_files, 1);
        assert_eq!(row("grok").session_files, 1);
        assert!(!row("codex").detected);
        assert_eq!(row("codex").session_files, 0);
        assert!(row("codex").root_path.ends_with("sessions"));

        assert!(!state.phrases.custom_file_exists);
        assert!(!state.phrases.intent_keywords.is_empty());
        assert!(!state.phrases.question_markers.is_empty());

        assert_eq!(state.embedder.backend, "gguf");
        assert_eq!(state.embedder.profile, "base");
        assert_eq!(state.embedder.cloud_url, DEFAULT_CLOUD_URL);
        assert_eq!(state.embedder.cloud_model, DEFAULT_CLOUD_MODEL);
        assert_eq!(state.embedder.cloud_api_key_env, DEFAULT_CLOUD_API_KEY_ENV);

        assert!(state.services.mcp_service_installed);
        assert!(state.services.mcp_service_healthy);
        assert_eq!(state.services.mcp_port, service_port);
        assert!(state.services.reindex_schedule_installed);
        drop(listener);

        assert!(state.mcp_clients[0].wired, "wired on the unit's port");
        assert!(state.index.catalog_exists);
        assert_eq!(state.index.catalog_sessions, 2);
        assert!(!state.index.index_exists);
        assert_eq!(state.index.indexed_documents, 0);

        let rendered = serde_json::to_value(&state).unwrap();
        assert!(
            rendered["sources"][0]
                .get("session_files_truncated")
                .is_none(),
            "the additive field only appears when a count was cut"
        );
        assert!(rendered["index"].get("last_error").is_none());

        write_file(&home.join("intent_phrases.toml"), "");
        write_embedder_choice(&home, "gguf", None).unwrap();
        let configured = inspect_onboarding_readiness_in(&home, &user_home, 8044, false);
        assert!(!configured.survey_required);
        assert!(!configured.ready, "no published index yet");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn suggestions_come_only_from_what_this_person_typed() {
        let root = scratch_dir("suggestions");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        write_claude_session(
            &user_home,
            &[
                "decision: keep the loopback contract",
                "qwerty asdf zxcv sk-abcdefghijklmnopqrstuvwxyz0123456789",
                "qwerty asdf zxcv beta",
                "src/main.rs: this path is not an opener",
            ],
        );

        let found = discover_phrase_suggestions_in(&home, &user_home, Duration::from_secs(60));
        assert_eq!(found.scanned_sessions, 1);
        assert_eq!(found.scanned_utterances, 4);

        let decision = found
            .matched_samples
            .iter()
            .find(|sample| sample.entry_type == "decision")
            .expect("the dictionary-independent decision line matches");
        assert_eq!(decision.text, "decision: keep the loopback contract");
        assert!((decision.confidence - 0.95).abs() < f32::EPSILON);

        let openers: Vec<&str> = found
            .candidate_openers
            .iter()
            .map(|opener| opener.phrase.as_str())
            .collect();
        assert_eq!(
            openers,
            ["qwerty asdf zxcv"],
            "the two-word prefix drops out when every use continues the same way"
        );
        let opener = &found.candidate_openers[0];
        assert_eq!(opener.count, 2);
        assert_eq!(opener.suggested_bucket, "intent_keywords");
        assert!(opener.sample_line.starts_with("qwerty asdf zxcv"));
        assert!(
            !opener.sample_line.contains("sk-abcdef"),
            "a sample is redacted before it leaves the process"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_machine_with_no_sessions_gets_no_invented_suggestions() {
        let root = scratch_dir("suggestions-empty");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();
        let found = discover_phrase_suggestions_in(&home, &user_home, Duration::from_secs(60));
        assert_eq!(found.scanned_sessions, 0);
        assert_eq!(found.scanned_utterances, 0);
        assert!(found.matched_samples.is_empty());
        assert!(found.candidate_openers.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn long_messages_and_pastes_are_not_how_a_person_talks() {
        let prompt = (0..=UTTERANCE_MESSAGE_LINE_CAP)
            .map(|line| format!("step {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(utterance_lines(&prompt).is_empty());
        assert!(utterance_lines(&"x".repeat(UTTERANCE_MESSAGE_BYTE_CAP + 1)).is_empty());
        assert_eq!(
            utterance_lines("  pierwsza linia \n\n druga linia"),
            ["pierwsza linia", "druga linia"]
        );
    }

    #[test]
    fn openers_hold_plain_words_only_and_skip_the_dictionary() {
        let mut openers = HashMap::new();
        tally_openers("./tools/run.sh --now", &mut openers);
        tally_openers("v2 is out", &mut openers);
        tally_openers("solo", &mut openers);
        assert!(openers.is_empty(), "{openers:?}");

        tally_openers("Zważ, później gruszki ze skrzyni", &mut openers);
        tally_openers("zważ później wiśnie z kosza", &mut openers);
        tally_openers("czemu ta waga miga?", &mut openers);
        tally_openers("czemu ta waga piszczy?", &mut openers);
        let known = BTreeSet::from(["zważ później".to_string()]);
        let ranked = rank_openers(&openers, &known);
        let phrases: Vec<&str> = ranked.iter().map(|o| o.phrase.as_str()).collect();
        assert_eq!(phrases, ["czemu ta waga"]);
        assert_eq!(ranked[0].suggested_bucket, "question_markers");
    }

    #[test]
    fn preview_reports_the_classifiers_verdict_and_writes_nothing() {
        let preview =
            preview_phrases_on_lines(&["decision: ship it".to_string(), "qwerty asdf".to_string()]);
        assert!(preview.results[0].matched);
        assert_eq!(preview.results[0].entry_types, ["decision"]);
        assert!((preview.results[0].max_confidence - 0.95).abs() < f32::EPSILON);
        assert!(!preview.results[1].matched);
        assert!(preview.results[1].entry_types.is_empty());
        assert_eq!(preview.results[1].max_confidence, 0.0);

        let many = vec!["qwerty asdf".to_string(); PREVIEW_LINE_CAP + 1];
        assert_eq!(
            preview_phrases_on_lines(&many).results.len(),
            PREVIEW_LINE_CAP
        );
    }

    #[test]
    fn marker_phrases_keep_the_trailing_space_that_gives_them_meaning() {
        let current = crate::parser::intent_phrases::embedded_source();
        let keywords = ["  spaced keyword  ".to_string()];
        let markers = ["  czemu ".to_string()];
        let merged = merge_phrase_categories(
            current,
            &[
                ("intent", "keywords", keywords.as_slice()),
                ("question", "markers", markers.as_slice()),
            ],
        )
        .unwrap();
        let value: toml::Value = toml::from_str(&merged).unwrap();
        let intent = phrase_category(&value, "intent", "keywords");
        assert!(intent.iter().any(|phrase| phrase == "spaced keyword"));
        let question = phrase_category(&value, "question", "markers");
        assert!(question.iter().any(|phrase| phrase == "czemu "));

        let again =
            merge_phrase_categories(&merged, &[("question", "markers", markers.as_slice())])
                .unwrap();
        assert_eq!(phrase_total(&again), phrase_total(&merged));

        let too_long = ["x".repeat(PHRASE_CHAR_CAP + 1)];
        assert!(
            merge_phrase_categories(current, &[("intent", "keywords", too_long.as_slice())])
                .is_err()
        );
    }

    #[test]
    fn full_payload_writes_every_requested_pillar_and_finishes_onboarding() {
        crate::test_home::isolated_home!();
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let root = scratch_dir("full-payload");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(user_home.join(".claude")).unwrap();
        std::fs::create_dir_all(user_home.join(".gemini/config")).unwrap();
        let _unit = ServiceUnitOverride::set(&root.join("missing-unit"));
        let request: OnboardingRequest = serde_json::from_value(serde_json::json!({
            "phrases": ["full payload opener"],
            "intent_keywords": ["full payload keyword"],
            "task_action_heads": ["dopnij to"],
            "decision_policy": ["od dziś zawsze"],
            "requirement_markers": ["koniecznie "],
            "question_markers": ["czemu "],
            "embedder": {
                "backend": "gguf",
                "profile": "1.7b",
                "cloud_url": "",
                "cloud_model": "",
                "cloud_api_key_env": "",
            },
            "install_services": true,
            "install_reindex_schedule": true,
            "wire_mcp_clients": true,
            "selected_mcp_clients": ["claude", "codex", "agy"],
            "build_initial_index": true,
        }))
        .unwrap();

        let outcome =
            apply_onboarding_request_in(&home, &user_home, &request, &dry_run_options()).unwrap();

        let embedded = crate::parser::intent_phrases::embedded_source();
        assert_eq!(outcome.added, 6);
        assert_eq!(outcome.total, phrase_total(embedded) + 6);
        assert_eq!(outcome.phrases_path, home.join("intent_phrases.toml"));
        assert_eq!(outcome.config_path, home.join("config.toml"));
        assert!(matches!(outcome.service, ServiceInstall::Skipped { .. }));
        assert!(!outcome.services_installed, "dry-run installed nothing");
        assert!(!outcome.reindex_installed);
        assert_eq!(outcome.wired_clients, ["claude", "agy"]);
        assert!(!outcome.session_files_found);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("reindex schedule: dry-run"))
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("codex: not found"))
        );

        assert!(home.join(MARKER_REL).is_file());
        let phrases = inspect_phrases(&home);
        assert!(phrases.custom_file_exists);
        assert!(
            phrases
                .intent_keywords
                .iter()
                .any(|p| p == "full payload opener")
        );
        assert!(
            phrases
                .intent_keywords
                .iter()
                .any(|p| p == "full payload keyword")
        );
        assert!(phrases.task_action_heads.iter().any(|p| p == "dopnij to"));
        assert!(
            phrases
                .decision_policy
                .iter()
                .any(|p| p == "od dziś zawsze")
        );
        assert!(
            phrases
                .requirement_markers
                .iter()
                .any(|p| p == "koniecznie ")
        );
        assert!(phrases.question_markers.iter().any(|p| p == "czemu "));
        assert_eq!(
            read_toml(&outcome.config_path)["embedder"]["profile"].as_str(),
            Some("dev")
        );
        assert_eq!(
            read_json(&user_home.join(".claude.json"))["mcpServers"]["aicx"]["url"],
            "http://127.0.0.1:8044/mcp"
        );
        assert_eq!(
            read_json(&user_home.join(".claude.json"))["mcpServers"]["aicx"]["type"],
            "http"
        );
        restore_embedded_phrases();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn phrases_only_payload_keeps_its_strict_contract() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let root = scratch_dir("legacy-payload");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        let _unit = ServiceUnitOverride::set(&root.join("missing-unit"));
        let request: OnboardingRequest =
            serde_json::from_value(serde_json::json!({ "phrases": ["legacy save opener"] }))
                .unwrap();

        let outcome =
            apply_onboarding_request_in(&home, &user_home, &request, &dry_run_options()).unwrap();
        assert_eq!(outcome.added, 1);
        assert!(outcome.warnings.is_empty());
        assert_eq!(embedder_backend(&home).as_deref(), Some("gguf"));
        assert!(home.join(MARKER_REL).is_file());

        let repeated = apply_onboarding_request_in(&home, &user_home, &request, &dry_run_options())
            .unwrap_err();
        assert_eq!(repeated, "add at least one new intent phrase");
        restore_embedded_phrases();
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_save_with_no_new_phrases_still_finishes_and_keeps_the_dictionary_file() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let root = scratch_dir("no-new-phrases");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        let _unit = ServiceUnitOverride::set(&root.join("missing-unit"));
        let request: OnboardingRequest =
            serde_json::from_value(serde_json::json!({ "install_services": false })).unwrap();

        let outcome =
            apply_onboarding_request_in(&home, &user_home, &request, &dry_run_options()).unwrap();
        assert_eq!(outcome.added, 0);
        assert_eq!(
            std::fs::read_to_string(&outcome.phrases_path).unwrap(),
            crate::parser::intent_phrases::embedded_source()
        );
        assert_eq!(embedder_backend(&home).as_deref(), Some("gguf"));
        assert!(home.join(MARKER_REL).is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn failed_service_install_leaves_onboarding_unfinished() {
        let _unit_guard = SERVICE_UNIT_ENV_LOCK
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let root = scratch_dir("full-install-fails");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(user_home.join(".claude")).unwrap();
        let _unit = ServiceUnitOverride::set(&root.join("missing-unit"));
        let script = root.join("install-mcp-service.sh");
        write_file(&script, "#!/bin/sh\necho installer boom >&2\nexit 1\n");
        let request: OnboardingRequest = serde_json::from_value(serde_json::json!({
            "wire_mcp_clients": true,
            "selected_mcp_clients": ["claude"],
        }))
        .unwrap();

        let error = apply_onboarding_request_in(
            &home,
            &user_home,
            &request,
            &InstallOptions {
                dry_run: false,
                platform_is_macos: cfg!(target_os = "macos"),
                script: Some(script),
                bin: Some(root.join("aicx-under-test")),
                port: 8044,
            },
        )
        .unwrap_err();
        assert!(error.starts_with("install:"), "{error}");
        assert!(!home.join(MARKER_REL).exists());
        assert!(
            !user_home.join(".claude.json").exists(),
            "no client is wired to a service that did not install"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reindex_schedule_stays_away_from_launchd_when_it_should() {
        assert!(EMBEDDED_REINDEX_SCHEDULE_INSTALLER.contains("com.loctree.aicx.reindex"));
        let root = scratch_dir("reindex");
        let home = root.join("custom-home");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();

        let dry = install_reindex_schedule_in(&home, &user_home, &dry_run_options());
        assert!(
            matches!(&dry, ServiceInstall::Skipped { reason } if reason.contains("dry-run")),
            "{dry:?}"
        );
        // A home the launchd job would not index. Never reaches launchctl: the
        // job runs without AICX_HOME, and non-macOS stops at the platform check.
        let live = InstallOptions {
            dry_run: false,
            ..dry_run_options()
        };
        let elsewhere = install_reindex_schedule_in(&home, &user_home, &live);
        assert!(
            matches!(elsewhere, ServiceInstall::Skipped { .. }),
            "{elsewhere:?}"
        );
        let not_mac = InstallOptions {
            dry_run: false,
            platform_is_macos: false,
            ..dry_run_options()
        };
        let other_platform = install_reindex_schedule_in(&home, &user_home, &not_mac);
        assert!(
            matches!(&other_platform, ServiceInstall::Skipped { reason } if reason.contains("launchd-only")),
            "{other_platform:?}"
        );
        assert!(!reindex_unit_path(&user_home).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reindex_job_runs_the_cli_binary_not_the_mcp_server() {
        let root = scratch_dir("reindex-bin");
        let cli = root.join("aicx");
        let server = root.join("aicx-mcp");
        write_file(&server, "");
        let options = |bin: PathBuf| InstallOptions {
            bin: Some(bin),
            ..dry_run_options()
        };
        assert_eq!(reindex_job_binary(&options(server.clone())), None);
        write_file(&cli, "");
        assert_eq!(reindex_job_binary(&options(server)), Some(cli.clone()));
        assert_eq!(reindex_job_binary(&options(cli.clone())), Some(cli));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn initial_build_refuses_a_machine_with_no_sessions() {
        crate::test_home::isolated_home!();
        let root = scratch_dir("empty-index");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&user_home).unwrap();
        assert!(build_initial_index(&home, &user_home).is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn openers_merge_diacritic_and_ascii_counts_and_keep_most_common_surface() {
        let mut openers = HashMap::new();
        tally_openers("zróbmy nowy regał", &mut openers);
        tally_openers("Zróbmy nowy spis", &mut openers);
        tally_openers("zrobmy nowy koszyk", &mut openers);
        tally_openers("From: User (typed)", &mut openers);
        tally_openers("Also sent to: 5 (demo)", &mut openers);
        tally_openers("OTHER LIVE CHANNELS AT CAPTURE CLOSE", &mut openers);

        let known = BTreeSet::new();
        let ranked = rank_openers(&openers, &known);
        assert_eq!(ranked.len(), 1, "{ranked:?}");
        assert_eq!(ranked[0].phrase, "zróbmy nowy");
        assert_eq!(ranked[0].count, 3);

        // Filtering against `known` works across diacritic/ASCII differences.
        let known_ascii = BTreeSet::from(["zrobmy nowy".to_string()]);
        assert!(rank_openers(&openers, &known_ascii).is_empty());
    }

    #[test]
    fn discovery_scans_beyond_legacy_30_session_and_400_utterance_caps() {
        let root = scratch_dir("beyond-caps");
        let home = root.join("aicx");
        let user_home = root.join("user");
        std::fs::create_dir_all(&home).unwrap();

        // Write 35 Claude sessions with 15 lines each (525 utterances total) across
        // 3 project directories. Put the recurring unknown opener in the oldest 5
        // sessions (sessions 0..5, i.e., past the old 30-session and 400-utterance caps!).
        let base_time = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for idx in 0..35usize {
            let dir = user_home.join(format!(".claude/projects/proj-{}", idx % 3));
            std::fs::create_dir_all(&dir).unwrap();
            let session_id = format!("99999999-9999-4999-8999-{idx:012}");
            let path = dir.join(format!("{session_id}.jsonl"));
            let mut body = String::new();
            for line_idx in 0..15usize {
                let text = if idx < 5 && line_idx == 0 {
                    if idx % 2 == 0 {
                        "zważmy teraz ten wózek"
                    } else {
                        "zwazmy teraz ten wozek"
                    }
                } else {
                    "ok"
                };
                let row = serde_json::json!({
                    "type": "user",
                    "cwd": "/tmp/demo",
                    "sessionId": session_id,
                    "timestamp": format!("2026-12-18T10:00:{line_idx:02}.000Z"),
                    "message": { "role": "user", "content": text },
                });
                body.push_str(&format!("{row}\n"));
            }
            std::fs::write(&path, body).unwrap();
            let mtime = filetime::FileTime::from_system_time(
                base_time + Duration::from_secs((idx as u64) * 60),
            );
            filetime::set_file_mtime(&path, mtime).unwrap();
        }

        let found = discover_phrase_suggestions_in(&home, &user_home, Duration::from_secs(10));
        assert_eq!(found.scanned_sessions, 35);
        assert_eq!(found.scanned_utterances, 525);
        let opener = found
            .candidate_openers
            .iter()
            .find(|c| c.phrase == "zważmy teraz ten")
            .expect("merged opener from sessions past the old cap should surface");
        assert_eq!(opener.count, 5);
        let _ = std::fs::remove_dir_all(&root);
    }
}
