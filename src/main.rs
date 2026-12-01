//! AI Contexters — the operator front door for agent session logs.
//!
//! `aicx` catalogs live agent sources, renders readable session extracts, and
//! publishes a lexical-first retrieval index. Materialization is explicit.
//!
//! Runtime architecture:
//!   1. **Catalog** (`~/.aicx/catalog/sessions.jsonl`) — session identity and attribution.
//!   2. **Extracts** (`~/.aicx/extracts/`) — optional readable session-level cache.
//!   3. **Index** (`~/.aicx/indexed/_all/hybrid`) — Tantivy by default; dense is optional.
//!
//! Supported sources:
//! - Claude Code: ~/.claude/projects/*/*.jsonl
//! - Codex: ~/.codex/history.jsonl
//! - Cursor: ~/.cursor/projects/*/agent-transcripts/<uuid>/<uuid>.jsonl
//! - Gemini: ~/.gemini/tmp/<hash>/chats/session-*.json
//! - Gemini Antigravity: ~/.gemini/antigravity/{conversations/<uuid>.pb,brain/<uuid>/}
//! - Junie: ~/.junie/sessions/session-*/events.jsonl
//! - Codescribe: ~/.codescribe/transcriptions/YYYY-MM-DD/*.{txt,md,json}
//! - Operator markdown: ~/Downloads/*.md, ~/.vibecrafted/inbox/*.md
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand, ValueEnum};
use clap_complete::{Shell, generate};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

mod cli_config;
#[path = "main/maintenance.rs"]
mod maintenance;
mod secrets_env;

use aicx::corpus;
use aicx::dashboard::{self, DashboardConfig, DashboardScope};
use aicx::dashboard_server::{self, DashboardCorsPolicy, DashboardServerConfig};
use aicx::extraction::conversation::{self as conv, LineageEdgeKind, LineageGraph};
use aicx::extraction::projection::{
    LINEAGE_UNBOUNDED, ProjectionRole, ProjectionSpec, ProjectionWindow,
};
use aicx::extraction::{self as sources, ExtractionConfig};
use aicx::intents;
use aicx::legacy_archive;
use aicx::mcp::{
    self, MCP_AUTO_REFRESH_INTERVAL_SECONDS, McpHttpConfig, McpLifecycleConfig, McpTransport,
};
use aicx::output::{self, OutputConfig, OutputFormat, OutputMode, ReportMetadata};
use aicx::parser::engine::{MIN_VISIBLE_TURNS, RefusalEvidence, RefusalReason};
use aicx::rank;
use aicx::reports_extractor::{self, ReportsExtractorConfig};
use aicx::sessions;
use aicx::state::StateManager;
use aicx::timeline;
use aicx::utterances;

fn print_intent_schema_migration_report(report: &intents::MigrationReport) {
    eprintln!("=== Intent Schema Migration (dry run) ===");
    eprintln!("Chunks scanned:   {}", report.total_chunks);
    eprintln!("Entries found:    {}", report.entries_found);
    eprintln!("Unresolved:       {}", report.unresolved_count);
    eprintln!();
    eprintln!("Per type:");
    let mut types: Vec<_> = report.per_type.iter().collect();
    types.sort_by(|a, b| b.1.cmp(a.1));
    for (t, count) in &types {
        eprintln!("  {:<12} {}", t, count);
    }
    eprintln!();
    eprintln!("Per project:");
    let mut projects: Vec<_> = report.per_project.iter().collect();
    projects.sort_by(|a, b| b.1.cmp(a.1));
    for (p, count) in &projects {
        eprintln!("  {:<30} {}", p, count);
    }
}

/// aicx — operator front door for agent session logs.
///
/// Operator-driven pipeline:
///   Catalog: map live agent sessions to projects and source paths.
///   Extracts: render one readable user/assistant transcript per session.
///   Index: lexical-first Tantivy over extracts; dense rerank is optional.
/// Quick start:
///   aicx index                 # census + incremental parse + publish (one command)
///   aicx search '<query>'
/// Power-user surfaces (catalog, extracts, intents, migrations): aicx --help-full
/// A bare first start opens the dashboard onboarding survey.
#[derive(Debug, Parser)]
#[command(name = "aicx")]
#[command(author = "(c)2026 Vetcoders")]
#[command(version = env!("AICX_BUILD_VERSION"))]
#[command(verbatim_doc_comment)]
struct Cli {
    /// Verbose diagnostics: echo per-file extractor warnings to stderr.
    ///
    /// Default behavior aggregates warnings into a per-extractor SUMMARY
    /// (≤5 lines) at end of run; structured per-run detail is always written
    /// to `~/.aicx/state/diagnostics-<run-id>.log`. Pass `--verbose` to
    /// restore the pre-G-4 per-file echo for debugging individual sessions.
    #[arg(long, short = 'v', global = true)]
    verbose: bool,

    /// Opt in to project-family matching. By default project filters are exact
    /// and an ambiguous bare repository name fails closed.
    #[arg(long, global = true)]
    project_fuzzy: bool,

    /// Read provider logs under this home-shaped directory (e.g. .codex/sessions).
    /// Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME.
    #[arg(long, global = true, value_name = "PATH")]
    source_root: Option<PathBuf>,

    /// Show every command, including the power-user surfaces hidden from
    /// the short help (catalog internals, per-agent extractors, intents,
    /// migrations, archive readers).
    #[arg(long)]
    help_full: bool,

    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Clone, Copy, Debug, Args)]
struct RedactionArgs {
    /// Redact secrets (tokens/keys) from outputs before writing/syncing.
    ///
    /// Use `--no-redact-secrets` to disable (not recommended).
    #[arg(
        long = "no-redact-secrets",
        action = ArgAction::SetFalse,
        default_value_t = true
    )]
    redact_secrets: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum StdoutEmit {
    /// Print legacy archive chunk paths (one per line).
    Paths,
    /// Print JSON report (includes the compatibility `store_paths` field).
    Json,
    /// Print nothing to stdout.
    None,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum RefsEmit {
    /// Print a compact per-project summary.
    Summary,
    /// Print raw file paths (one per line).
    Paths,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum CorpusEmit {
    /// Print a readable text report.
    Text,
    /// Print compact JSON.
    Json,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum OverlayFormat {
    Json,
}

/// Canonical extraction agents. The agent is a required `aicx extract`
/// subcommand — there is no `--agent`/`--format` flag grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtractAgent {
    Codex,
    Claude,
    Cursor,
    Gemini,
    Grok,
    Junie,
    Kimi,
    Copilot,
    Omp,
    Agy,
}

impl ExtractAgent {
    const fn label(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Claude => "claude",
            Self::Cursor => "cursor",
            Self::Gemini => "gemini",
            Self::Grok => "grok",
            Self::Junie => "junie",
            Self::Kimi => "kimi",
            Self::Copilot => "copilot",
            Self::Omp => "omp",
            Self::Agy => "agy",
        }
    }

    const fn catalog_kind(self) -> aicx::session_catalog::AgentKind {
        match self {
            Self::Codex => aicx::session_catalog::AgentKind::Codex,
            Self::Claude => aicx::session_catalog::AgentKind::Claude,
            Self::Cursor => aicx::session_catalog::AgentKind::Cursor,
            Self::Gemini => aicx::session_catalog::AgentKind::Gemini,
            Self::Grok => aicx::session_catalog::AgentKind::Grok,
            Self::Junie => aicx::session_catalog::AgentKind::Junie,
            Self::Kimi => aicx::session_catalog::AgentKind::Kimi,
            Self::Copilot => aicx::session_catalog::AgentKind::Copilot,
            Self::Omp => aicx::session_catalog::AgentKind::Omp,
            Self::Agy => aicx::session_catalog::AgentKind::Agy,
        }
    }

    const fn parser_kind(self) -> aicx::parser::engine::AgentKind {
        match self {
            Self::Codex => aicx::parser::engine::AgentKind::Codex,
            Self::Claude => aicx::parser::engine::AgentKind::Claude,
            Self::Cursor => aicx::parser::engine::AgentKind::Cursor,
            Self::Gemini => aicx::parser::engine::AgentKind::Gemini,
            Self::Grok => aicx::parser::engine::AgentKind::Grok,
            Self::Junie => aicx::parser::engine::AgentKind::Junie,
            Self::Kimi => aicx::parser::engine::AgentKind::Kimi,
            Self::Copilot => aicx::parser::engine::AgentKind::Copilot,
            Self::Omp => aicx::parser::engine::AgentKind::Omp,
            Self::Agy => aicx::parser::engine::AgentKind::Agy,
        }
    }

    /// Every on-disk store this agent may occupy. omp also reads upstream pi.
    /// agy reads the CLI store and the IDE store.
    fn session_roots(self, home: &Path) -> Vec<PathBuf> {
        aicx::source_path::provider_roots(self.catalog_kind(), home)
    }

    fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "codex" => Some(Self::Codex),
            "claude" => Some(Self::Claude),
            "cursor" | "cursor-agent" => Some(Self::Cursor),
            "gemini" | "gemini-antigravity" => Some(Self::Gemini),
            "grok" => Some(Self::Grok),
            "junie" => Some(Self::Junie),
            "kimi" => Some(Self::Kimi),
            "copilot" | "copilot-cli" | "github-copilot" | "github-copilot-cli" => {
                Some(Self::Copilot)
            }
            "omp" | "pi" | "oh-my-pi" => Some(Self::Omp),
            "agy" | "antigravity" | "antigravity-cli" => Some(Self::Agy),
            _ => None,
        }
    }
}

#[derive(Debug, Subcommand)]
enum ExtractTarget {
    /// OpenAI Codex CLI rollouts (~/.codex/sessions)
    Codex(ExtractAgentArgs),
    /// Claude Code sessions (~/.claude/projects)
    Claude(ExtractAgentArgs),
    /// Cursor agent transcripts (~/.cursor/projects/*/agent-transcripts)
    Cursor(ExtractAgentArgs),
    /// Gemini CLI chats (~/.gemini/tmp/<hash>/chats)
    Gemini(ExtractAgentArgs),
    /// Grok CLI sessions (~/.grok)
    Grok(ExtractAgentArgs),
    /// JetBrains Junie event logs (~/.junie/sessions)
    Junie(ExtractAgentArgs),
    /// Kimi Code CLI wire files (~/.kimi-code/sessions)
    Kimi(ExtractAgentArgs),
    /// GitHub Copilot CLI sessions (~/.copilot/session-state)
    #[command(aliases = ["copilot-cli", "github-copilot", "github-copilot-cli"])]
    Copilot(ExtractAgentArgs),
    /// oh-my-pi / pi sessions (~/.omp/agent/sessions and ~/.pi/agent/sessions)
    #[command(aliases = ["pi", "oh-my-pi"])]
    Omp(ExtractAgentArgs),
    /// Antigravity CLI conversations (~/.gemini/antigravity-cli/conversations)
    /// and the IDE store (~/.gemini/antigravity/conversations).
    #[command(aliases = ["antigravity", "antigravity-cli"])]
    Agy(ExtractAgentArgs),
    /// Every compatible source on this machine, in one incremental pass.
    All(ExtractAllArgs),
}

impl ExtractTarget {
    fn split(self) -> (ExtractAgent, ExtractAgentArgs) {
        match self {
            Self::Codex(args) => (ExtractAgent::Codex, args),
            Self::Claude(args) => (ExtractAgent::Claude, args),
            Self::Cursor(args) => (ExtractAgent::Cursor, args),
            Self::Gemini(args) => (ExtractAgent::Gemini, args),
            Self::Grok(args) => (ExtractAgent::Grok, args),
            Self::Junie(args) => (ExtractAgent::Junie, args),
            Self::Kimi(args) => (ExtractAgent::Kimi, args),
            Self::Copilot(args) => (ExtractAgent::Copilot, args),
            Self::Omp(args) => (ExtractAgent::Omp, args),
            Self::Agy(args) => (ExtractAgent::Agy, args),
            Self::All(_) => unreachable!("`extract all` is dispatched before split()"),
        }
    }
}

/// `aicx extract all` — the bulk axes.
///
/// The projection flags are deliberately the *same* words as the per-agent
/// form, resolved by the same `apply_axis_flags`. A second vocabulary for
/// bulk would be a second contract to keep true.
#[derive(Debug, Args)]
struct ExtractAllArgs {
    #[command(flatten)]
    redaction: RedactionArgs,

    /// Restrict the pass to these providers (repeatable / comma list).
    /// Default: every provider the parser registry claims.
    ///
    /// Spelled `--provider`, not `--agent`: `--agent` is the removed
    /// flag-grammar spelling of the per-session form and must not come back
    /// carrying a different meaning.
    #[arg(long, value_delimiter = ',', value_name = "PROVIDER")]
    provider: Vec<String>,

    /// Project/repo filter, repeatable (OR across projects, AND with the
    /// other axes). A session whose cwd is unknown is filtered out, not
    /// guessed into the result.
    #[arg(short, long, value_delimiter = ',')]
    project: Vec<String>,

    /// Hours to look back over *event* timestamps (0 = unbounded). One cutoff
    /// is captured when the command starts and every session shares it.
    #[arg(short = 'H', long, default_value = "0")]
    hours: u64,

    /// Only user messages.
    #[arg(long, conflicts_with = "agent_only")]
    user_only: bool,

    /// Only assistant answers (`assistant_final`).
    #[arg(long)]
    agent_only: bool,

    /// Only shell commands the human submitted.
    #[arg(long)]
    user_commands: bool,

    /// Only tool / shell invocations the agent made.
    #[arg(long)]
    agent_commands: bool,

    /// Throne kind filter (repeatable / comma list), same vocabulary as
    /// `aicx extract <agent> --kind`.
    #[arg(long, value_delimiter = ',', value_name = "KIND")]
    kind: Vec<String>,

    /// Retained shell result body: none (default) | head=N | full.
    #[arg(long, default_value = "none", value_name = "none|head=N|full")]
    result: String,

    /// Conversation-first rendering.
    #[arg(long)]
    conversation: bool,

    /// Maximum message characters (0 = no truncation).
    #[arg(long, default_value = "0")]
    max_message_chars: usize,

    /// Output root for the extracts. Defaults to `<AICX_HOME>/extracts`.
    #[arg(short, long, value_name = "DIR")]
    output: Option<PathBuf>,

    /// Re-materialize every selected session, ignoring the incremental state.
    #[arg(long, visible_alias = "force")]
    rebuild: bool,

    /// Plan only: report what each source would become, write nothing.
    #[arg(long)]
    dry_run: bool,

    /// Emit the run manifest as JSON on stdout instead of the human summary.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Args)]
struct ExtractAgentArgs {
    #[command(flatten)]
    redaction: RedactionArgs,

    /// Session id: source id, logical id, alias, UUID suffix (≥8 chars), or
    /// unique prefix. Resolved through the session catalog before any parse.
    #[arg(long, conflicts_with = "file")]
    session: Option<String>,

    /// Direct source file. Builds a source handle from this path only — no
    /// catalog scan, no global AICX state. Requires `-o/--output`.
    #[arg(long)]
    file: Option<PathBuf>,

    /// Output file path. Required with `--file`; defaults to
    /// `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md`
    /// in session mode.
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Project/repo filter, repeatable or comma-separated (OR across
    /// projects, AND with every other axis). Entries are kept when their
    /// recorded cwd belongs to one of them; an entry with no known cwd is
    /// filtered out rather than guessed. A single value also names the
    /// output's project identity, as before.
    #[arg(short, long, value_delimiter = ',')]
    project: Vec<String>,

    /// Only include user messages (exclude assistant + reasoning)
    #[arg(long, conflicts_with = "agent_only")]
    user_only: bool,

    /// Only include assistant answers (`assistant_final`). Reasoning,
    /// inter-agent traffic and lineage metadata are excluded: they are not
    /// the assistant speaking to the operator.
    #[arg(long)]
    agent_only: bool,

    /// Only shell commands the human submitted (e.g. Codex
    /// `<user_shell_command>`). A command quoted in prose is not an execution.
    #[arg(long)]
    user_commands: bool,

    /// Only tool / shell invocations the agent made.
    #[arg(long)]
    agent_commands: bool,

    /// Maximum message characters in markdown (0 = no truncation)
    #[arg(long, default_value = "0")]
    max_message_chars: usize,

    /// Conversation-first mode: emit denoised user/assistant transcript only
    #[arg(long)]
    conversation: bool,

    /// Hours to look back inside the session view (0 = unbounded). A window
    /// on the projection, not a re-parse; absence is never a silent default.
    #[arg(short = 'H', long, default_value = "0")]
    hours: u64,

    /// Throne kind filter (repeatable / comma list): human | echo_seal |
    /// shell_action | inject | assistant_final | lineage_meta | inter_agent.
    /// `inter_agent` opens the inter-agent lane; it is never rendered as
    /// assistant and stays outside --conversation / --dialog by default.
    #[arg(long, value_delimiter = ',', value_name = "KIND")]
    kind: Vec<String>,

    /// Dialogue view: human speech (direct + delayed echo-bus / queued, with
    /// their seals) plus assistant-final answers.
    #[arg(long)]
    dialog: bool,

    /// Distilled handoff brief (inverted pyramid, one section per segment):
    /// outcome first, then decision candidates, gates, open questions and
    /// handoff signals, each with an evidence locator into the substrate.
    /// Rendered from the agent's distiller lane (`GenericLane` fail-open);
    /// mixed sessions get a multi-workstream header, never averaged outcomes.
    #[arg(long, conflicts_with_all = ["conversation", "dialog", "user_only", "agent_only", "user_commands", "agent_commands"])]
    brief: bool,

    /// Walk parent sessions through `session_meta.forked_from_id` (session
    /// catalog lookup, never filename guessing). Bare `--lineage` = unbounded;
    /// `--lineage=N` = at most N parents. Needs --session (catalog).
    #[arg(long, num_args = 0..=1, default_missing_value = "unbounded", require_equals = true, value_name = "DEPTH")]
    lineage: Option<String>,

    /// Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default)
    /// | head=N | full. The body stays in the substrate either way.
    #[arg(long, default_value = "none", value_name = "none|head=N|full")]
    result: String,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
enum SortOrder {
    Newest,
    Oldest,
    Score,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
enum FrameKindArg {
    UserMsg,
    AgentReply,
    InternalThought,
    ToolCall,
}

impl From<FrameKindArg> for timeline::FrameKind {
    fn from(value: FrameKindArg) -> Self {
        match value {
            FrameKindArg::UserMsg => Self::UserMsg,
            FrameKindArg::AgentReply => Self::AgentReply,
            FrameKindArg::InternalThought => Self::InternalThought,
            FrameKindArg::ToolCall => Self::ToolCall,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
enum UnresolvedModeArg {
    Session,
    Intent,
}

impl From<UnresolvedModeArg> for aicx::intents::UnresolvedMode {
    fn from(value: UnresolvedModeArg) -> Self {
        match value {
            UnresolvedModeArg::Session => Self::Session,
            UnresolvedModeArg::Intent => Self::Intent,
        }
    }
}

const DEFAULT_DASHBOARD_TITLE: &str = "AICX Dashboard";
const DEFAULT_REPORTS_TITLE: &str = "AICX Report Explorer";

#[derive(Debug, Clone, ValueEnum)]
enum IngestSource {
    OperatorMd,
    LoctContextPack,
}

impl IngestSource {
    fn as_agent(&self) -> &'static str {
        match self {
            Self::OperatorMd => "operator-md",
            Self::LoctContextPack => "loct-context-pack",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum SourceProtectionBackend {
    #[value(name = "git-local")]
    GitLocal,
}

impl SourceProtectionBackend {
    fn as_str(self) -> &'static str {
        match self {
            Self::GitLocal => "git-local",
        }
    }
}

#[derive(Debug, Subcommand)]
enum SessionsCommand {
    /// Print the current agent session id for commit trailers and handoffs.
    Current {
        /// Emit JSON with source metadata instead of the bare session id
        #[arg(short = 'j', long)]
        json: bool,
    },

    /// List discovered agent sessions, newest first.
    List {
        /// Restrict to sessions whose repo/cwd matches the current directory.
        #[arg(long)]
        cwd: bool,

        /// Exact project filter, same shapes as search/intents/MCP:
        /// `owner/repo`, `/repo` (cross-org repo), `owner/` (org wildcard),
        /// or a unique bare `name`. Empty is a numbered miss, not silence.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Filter by agent (claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy).
        #[arg(long, value_parser = ["claude", "codex", "gemini", "junie", "grok", "kimi", "cursor", "cursor-agent", "copilot", "copilot-cli", "github-copilot", "github-copilot-cli", "omp", "pi", "oh-my-pi", "agy", "antigravity", "antigravity-cli"])]
        agent: Option<String>,

        /// Only sessions updated on/after this date (YYYY-MM-DD). Defaults to the
        /// last 30 days; pass --all to scan the full history.
        #[arg(long)]
        since: Option<String>,

        /// Scan the full session history (slower) instead of the default
        /// last-30-days window.
        #[arg(long)]
        all: bool,

        /// Max sessions to show (0 = all).
        #[arg(long, default_value_t = 20)]
        limit: usize,

        /// Output format: table | json.
        #[arg(long, default_value = "table")]
        format: String,

        /// Alias for `--format json` (vc-frame / plugin assimilation).
        #[arg(short = 'j', long)]
        json: bool,
    },

    /// Show one session's metadata, located by id (or a unique prefix).
    Show {
        /// Session id (or a unique prefix).
        session_id: String,

        /// Output format: markdown | json.
        #[arg(long, default_value = "markdown")]
        format: String,

        /// Alias for `--format json` (vc-frame / plugin assimilation).
        #[arg(short = 'j', long)]
        json: bool,
    },

    /// Unified truth report for one session: human intents (Lane 1), agent
    /// claims + evidence verification (Lanes 2-3), contract fractures (Lane 4)
    /// and clarify decisions (Lane 5) in a single rendering.
    Report {
        /// Session id (or a unique prefix).
        session_id: String,

        /// Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session
        /// id when omitted.
        #[arg(long)]
        agent: Option<String>,

        /// Hours to look back when locating the session (default 720).
        #[arg(long, default_value_t = 720)]
        hours: u64,

        /// Repo root evidence is checked against (default: current directory).
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Max clarify questions (hard-capped at 5).
        #[arg(long, default_value_t = 5, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=5))]
        max: usize,

        /// Output format: markdown | json.
        #[arg(long, default_value = "markdown")]
        format: String,
    },
}

#[derive(Debug, Subcommand)]
enum ClaimsCommand {
    /// Extract Unverified claims (Lane 2) from a session's conversation.
    Extract {
        /// Session id (or unique prefix).
        #[arg(long)]
        session: String,

        /// Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session id
        /// when omitted.
        #[arg(long)]
        agent: Option<String>,

        /// Hours to look back when locating the session (default 720).
        #[arg(long, default_value = "720")]
        hours: u64,

        /// Output format: json | summary.
        #[arg(long, default_value = "json")]
        format: String,
    },
}

#[derive(Debug, Subcommand)]
enum ResultsCommand {
    /// Collect repo evidence (artifact existence) for a session's claims and
    /// fold it into verification statuses (Lane 3).
    Collect {
        /// Session id (or unique prefix).
        #[arg(long)]
        session: String,

        /// Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session id
        /// when omitted.
        #[arg(long)]
        agent: Option<String>,

        /// Hours to look back when locating the session (default 720).
        #[arg(long, default_value = "720")]
        hours: u64,

        /// Repo root evidence is checked against (default: current directory).
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Output format: json | summary.
        #[arg(long, default_value = "json")]
        format: String,
    },
}

#[derive(Debug, Subcommand)]
enum SourcesCommands {
    /// Opt in to local source-root protection.
    Protect {
        /// Source root to protect. Must be an existing directory.
        #[arg(long)]
        root: PathBuf,

        /// Protection backend to use.
        #[arg(long, value_enum, default_value_t = SourceProtectionBackend::GitLocal)]
        backend: SourceProtectionBackend,

        /// Apply the plan. Omit for a dry run.
        #[arg(long)]
        apply: bool,

        /// Create an initial local commit after git-local setup.
        #[arg(long)]
        initial_snapshot: bool,

        /// Do not add safe local .gitignore suggestions.
        #[arg(long)]
        no_gitignore: bool,
    },
}

/// Shared retrieval grammar (B-P1-11) used by `aicx search`,
/// `aicx steer`, `aicx intents`, and `aicx tail`. One struct, one
/// set of `help` bodies — so every retrieval command renders the same
/// vocabulary in `--help` output.
#[derive(Debug, Args, Clone)]
struct RetrievalFilters {
    /// Maximum number of results to return. Default is command-specific:
    /// search/steer 10, tail 20, intents unlimited (full roadmap).
    #[arg(long)]
    limit: Option<usize>,

    /// Sort order applied after filtering. Default: command-specific.
    #[arg(long, value_enum)]
    sort: Option<SortOrder>,

    /// Minimum score threshold (0-100; semantic match confidence).
    #[arg(long)]
    score: Option<u8>,

    /// Agent name filter: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy | codescribe.
    #[arg(long)]
    agent: Option<String>,

    /// Lower date bound: YYYY-MM-DD or relative (e.g., 2026-04-23..).
    #[arg(long)]
    since: Option<String>,

    /// Upper date bound: YYYY-MM-DD.
    #[arg(long)]
    until: Option<String>,

    /// Frame channel filter: user_msg | agent_reply | internal_thought | tool_call.
    #[arg(long, value_enum)]
    frame_kind: Option<FrameKindArg>,
}

const MAX_CLI_SEARCH_LIMIT: usize = 10_000;

/// Default `--limit` for bounded retrieval commands (`search`, `steer`) when
/// the operator passes none. `tail` defaults to 20 and `intents` to unlimited
/// — see [`RetrievalFilters::limit`].
const DEFAULT_RETRIEVAL_LIMIT: usize = 10;

#[derive(Debug, Clone, Args)]
struct DashboardArgs {
    /// Run the live local HTTP dashboard instead of generating a static HTML file
    #[arg(long, conflicts_with = "generate_html")]
    serve: bool,

    /// Generate a standalone HTML file (default mode when no mode flag is passed)
    #[arg(long)]
    generate_html: bool,

    /// AICX home directory (default: ~/.aicx)
    #[arg(long = "aicx-home", value_name = "PATH")]
    aicx_home: Option<PathBuf>,

    /// Exact project scope. A bare repository name must resolve uniquely.
    #[arg(short, long)]
    project: Option<String>,

    /// Narrow the dashboard dataset to the last N hours (omit for all time)
    #[arg(short = 'H', long)]
    hours: Option<u64>,

    /// Output HTML path (default: ~/.aicx/aicx-dashboard.html)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Bind host IP address (default: 127.0.0.1, server mode only)
    #[arg(long, requires = "serve")]
    host: Option<String>,

    /// Bind TCP port (default: 9478, server mode only)
    #[arg(long, requires = "serve")]
    port: Option<u16>,

    /// Suppress automatic browser open on startup (server mode only)
    #[arg(long, requires = "serve")]
    no_open: bool,

    /// Detach the dashboard server into the background (`--serve` implies `--no-open`)
    #[arg(long, requires = "serve")]
    bg: bool,

    /// CORS origin policy for server mode: `local` (default), `tailscale`, `all`, or an explicit URL
    #[arg(long, requires = "serve", value_name = "PRESET|URL")]
    allow_cors_origins: Option<String>,

    /// Optional explicit auth token (overrides env / file / generated). Server mode only.
    #[arg(long, requires = "serve", value_name = "TOKEN")]
    auth_token: Option<String>,

    /// Bearer auth on dashboard `/api/*` is always enforced (default: true). Setting it to
    /// false was retired in 0.17.1 and is ignored with a warning.
    #[arg(long, requires = "serve", default_value_t = true, action = clap::ArgAction::Set)]
    require_auth: bool,

    /// Allow mutating dashboard API calls without Origin or Referer (tooling escape hatch).
    #[arg(long, requires = "serve")]
    allow_no_origin: bool,

    /// Document title
    #[arg(long, default_value = DEFAULT_DASHBOARD_TITLE)]
    title: String,

    /// Max osnowa characters per record (0 = no truncation). Default is the shared result preview.
    #[arg(long, default_value_t = aicx::result_format::RESULT_BODY_PREVIEW_CHARS)]
    preview_chars: usize,
}

#[derive(Debug, Clone, Args)]
struct ReportsArgs {
    /// Vibecrafted artifact root (default: ~/.vibecrafted/artifacts)
    #[arg(long)]
    artifacts_root: Option<PathBuf>,

    /// Artifact organization bucket
    #[arg(long, default_value = "Vetcoders")]
    org: String,

    /// Repository bucket (defaults to the current directory name)
    #[arg(long)]
    repo: Option<String>,

    /// Workflow filter (matches workflow label, skill code, run/prompt IDs, lane, and title)
    #[arg(long)]
    workflow: Option<String>,

    /// Inclusive start date (YYYY-MM-DD or YYYY_MMDD)
    #[arg(long)]
    date_from: Option<String>,

    /// Inclusive end date (YYYY-MM-DD or YYYY_MMDD)
    #[arg(long)]
    date_to: Option<String>,

    /// Output HTML path (default: ~/.aicx/aicx-reports.html)
    #[arg(short, long)]
    output: Option<PathBuf>,

    /// Optional JSON bundle output path for later import/merge
    #[arg(long)]
    bundle_output: Option<PathBuf>,

    /// Overwrite existing HTML/bundle outputs. Without this flag, the command
    /// refuses to clobber a pre-existing file at either output path.
    #[arg(long, default_value_t = false)]
    force: bool,

    /// Derive `generated_at` from the latest record timestamp instead of
    /// `Utc::now()`. Also enabled via `AICX_REPORTS_DETERMINISTIC=1` env var.
    #[arg(long, default_value_t = false)]
    deterministic: bool,

    /// Document title
    #[arg(long, default_value = DEFAULT_REPORTS_TITLE)]
    title: String,

    /// Max preview characters per record (0 = no truncation)
    #[arg(long, default_value = "280")]
    preview_chars: usize,
}

#[derive(Debug, Clone, Args)]
struct CorpusArgs {
    #[command(subcommand)]
    command: CorpusCommand,
}

#[derive(Debug, Clone, Args)]
struct CorpusRootArgs {
    /// Corpus root(s) to scan. Defaults to $HOME/.aicx, $HOME/.ai-contexters, and optional $HOME/.xcia.
    #[arg(long, num_args = 1..)]
    root: Vec<PathBuf>,
}

#[derive(Debug, Clone, Args)]
struct CorpusAuditArgs {
    #[command(flatten)]
    roots: CorpusRootArgs,

    /// Output format: text or json.
    #[arg(long, value_enum, default_value_t = CorpusEmit::Text)]
    emit: CorpusEmit,
}

#[derive(Debug, Clone, Args)]
struct CorpusRepairArgs {
    #[command(flatten)]
    roots: CorpusRootArgs,

    /// Scan and report changes without modifying files. This is the default when --apply is omitted.
    #[arg(long)]
    dry_run: bool,

    /// Apply deterministic markdown repairs.
    #[arg(long, conflicts_with = "dry_run")]
    apply: bool,

    /// Write backups before applying repairs.
    #[arg(long)]
    backup: bool,

    /// Write the repair manifest to an explicit path, including dry-run previews.
    #[arg(long)]
    manifest: Option<PathBuf>,

    /// Output format: text or json.
    #[arg(long, value_enum, default_value_t = CorpusEmit::Text)]
    emit: CorpusEmit,
}

#[derive(Debug, Clone, Args)]
struct CorpusValidateCardsArgs {
    /// Store subtree or markdown card to validate. Defaults to the corpus roots used by audit.
    root: Option<PathBuf>,

    /// Exit non-zero when hard validation errors are present.
    #[arg(long)]
    strict: bool,

    /// Emit compact JSON instead of readable text.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Clone, Subcommand)]
enum CorpusCommand {
    /// Audit derived markdown corpora for Claude signature/thinking leakage and tool JSON noise.
    Audit(CorpusAuditArgs),

    /// Repair derived markdown without inventing or summarizing semantic content.
    Repair(CorpusRepairArgs),

    /// Validate card schema v1/v2 sidecars, headers, hashes, and signal parity.
    ValidateCards(CorpusValidateCardsArgs),
}

#[derive(Debug, Clone, Args)]
struct DashboardServeLegacyArgs {
    /// AICX home directory (default: ~/.aicx)
    #[arg(long = "aicx-home", value_name = "PATH")]
    aicx_home: Option<PathBuf>,

    /// Bind host IP address (loopback only; example: 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// Bind TCP port
    #[arg(long, default_value = "9478")]
    port: u16,

    /// Suppress automatic browser open on startup
    #[arg(long)]
    no_open: bool,

    /// Legacy compatibility path retained for status surfaces; not written in server mode
    #[arg(long, hide = true)]
    artifact: Option<PathBuf>,

    /// Document title
    #[arg(long, default_value = DEFAULT_DASHBOARD_TITLE)]
    title: String,

    /// Max osnowa characters per record (0 = no truncation). Default is the shared result preview.
    #[arg(long, default_value_t = aicx::result_format::RESULT_BODY_PREVIEW_CHARS)]
    preview_chars: usize,
}

#[derive(Debug, Clone, Subcommand)]
enum IndexAction {
    /// Show freshness and pending-corpus status for the semantic index.
    Status {
        /// Strict project filter, repeatable. Same shapes as `aicx index`:
        ///   `-p owner/repo`   strict `<owner>/<repo>` slug match
        ///   `-p owner/`       all repos under that owner (org wildcard)
        ///   `-p /repo`        same repo name across every owner
        ///   `-p name`         name matches an owner OR a repo (cross-org)
        ///
        /// Routed through the same canonical resolver as `aicx index`
        /// (`resolve_filters_to_slugs` / `project_filter_matches`), so
        /// `aicx index status -p X` and `aicx index -p X` always agree on
        /// which buckets exist for the same `-p`.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Emit JSON status instead of plain text
        #[arg(short = 'j', long)]
        json: bool,
    },
    /// Derive project-scoped semantic buckets from the existing `_all` index without re-embedding.
    Derive {
        /// Strict project filter, repeatable. Omit only with --all-projects.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Derive buckets for every project present in the existing `_all` index.
        #[arg(long, conflicts_with = "project")]
        all_projects: bool,

        /// Emit JSON report instead of plain text.
        #[arg(short = 'j', long)]
        json: bool,
    },
}

#[derive(Debug, Clone, Subcommand)]
enum EvalAction {
    /// Run/list the operator search quality seed matrix.
    SearchQuality(SearchQualityEvalArgs),
}

#[derive(Debug, Clone, Args)]
struct SearchQualityEvalArgs {
    /// Execute the matrix against the active AICX runtime. Omit to only list cases.
    #[arg(long)]
    run: bool,

    /// Only evaluate selected case ids. Repeat or pass comma-separated values.
    #[arg(long = "case", value_delimiter = ',')]
    cases: Vec<String>,

    /// Number of evidence hits inspected per case.
    #[arg(long, default_value_t = 3)]
    top: usize,

    /// Search limit passed to `aicx search --evidence`.
    #[arg(long, default_value_t = 10)]
    limit: usize,

    /// Load a custom search-quality seed TOML. Defaults to the embedded curated seed.
    #[arg(long)]
    seed: Option<PathBuf>,

    /// Emit JSON instead of plain text.
    #[arg(short = 'j', long)]
    json: bool,

    /// Exit non-zero when any case fails. Useful for CI or local gates.
    #[arg(long)]
    strict: bool,

    /// Override the aicx binary used by --run.
    #[arg(long, hide = true)]
    aicx_bin: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum ContinuityAction {
    /// Render the continuity pack to stdout.
    Show {
        /// Catalog project filters (union). Fail-closed identity: bare or
        /// unknown names error with candidates instead of returning silence.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,
        /// Window in hours.
        #[arg(short = 'H', long, default_value = "24")]
        hours: u64,
        /// Inclusive UTC window end (RFC3339); defaults to the current time.
        #[arg(long)]
        until: Option<chrono::DateTime<chrono::Utc>>,
        /// Output mode (`pack`, `inject`, `handoff`, `summary`).
        #[arg(long = "for", value_enum, value_name = "MODE")]
        r#for: Option<aicx::continuity::ContinuityMode>,
        /// Bound the output to a prompt-inject budget (~6k tokens).
        #[arg(long)]
        for_inject: bool,
        /// Skip the bounded catalog hot refresh performed before rendering.
        #[arg(long)]
        no_refresh: bool,
        /// Distill mixed-workstream sessions into the pack instead of
        /// withholding them (and refusing a window of only such work). The
        /// pack states that it did.
        #[arg(long, visible_alias = "distill_mixed")]
        distill_mixed: bool,
        /// Target agent/session/addressee selectors (repeatable or comma-separated):
        /// Codescribe bus addressee names (`--as Andrzej`), session IDs or prefixes
        /// (`--as 79c9a5ab`), `<agent>/<session_id>` (`--as agy/79c9a5ab`), or
        /// provider names (`--as agy`).
        #[arg(long = "as", value_name = "NAME", value_delimiter = ',')]
        addressees: Vec<String>,
    },
    /// Write or append the continuity pack/handoff/summary to a file (append-only, deduplicated).
    Write {
        /// Catalog project filters (union).
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,
        /// Window in hours.
        #[arg(short = 'H', long, default_value = "24")]
        hours: u64,
        /// Inclusive UTC window end (RFC3339); defaults to the current time.
        #[arg(long)]
        until: Option<chrono::DateTime<chrono::Utc>>,
        /// Output mode (`pack`, `inject`, `handoff`, `summary`).
        #[arg(long = "for", value_enum, value_name = "MODE")]
        r#for: Option<aicx::continuity::ContinuityMode>,
        /// Bound the output to a prompt-inject budget (~6k tokens).
        #[arg(long)]
        for_inject: bool,
        /// Output path.
        #[arg(short, long, default_value = "CONTINUITY.md")]
        output: PathBuf,
        /// Skip the bounded catalog hot refresh performed before rendering.
        #[arg(long)]
        no_refresh: bool,
        /// Distill mixed-workstream sessions into the pack instead of
        /// withholding them (and refusing a window of only such work). The
        /// pack states that it did.
        #[arg(long, visible_alias = "distill_mixed")]
        distill_mixed: bool,
        /// Target agent/session/addressee selectors (repeatable or comma-separated):
        /// Codescribe bus addressee names (`--as Andrzej`), session IDs or prefixes
        /// (`--as 79c9a5ab`), `<agent>/<session_id>` (`--as agy/79c9a5ab`), or
        /// provider names (`--as agy`).
        #[arg(long = "as", value_name = "NAME", value_delimiter = ',')]
        addressees: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
enum CatalogAction {
    /// Walk all source roots and rewrite `~/.aicx/catalog/sessions.jsonl`.
    Rebuild {
        /// Emit JSON report to stdout.
        #[arg(long)]
        json: bool,
        /// After rewriting the catalog, drain pending chunks through
        /// `aicx index` (lexical CURRENT) and print the remaining lag.
        #[arg(long)]
        with_chunks: bool,
    },
    /// Admit new or changed sessions from a bounded hot window.
    ///
    /// Requires one prior full rebuild; never turns a partial window into the
    /// initial durable census.
    Refresh {
        /// Window in hours.
        #[arg(short = 'H', long, default_value = "48", value_parser = clap::value_parser!(u64).range(1..=720))]
        hours: u64,
        /// Emit JSON report to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Compare durable catalog fingerprints to live agent sources (no write).
    ///
    /// Granular classes: current / stale / unadmitted / missing_source /
    /// fingerprint_unknown. Orthogonal to `aicx index status` (index vs catalog).
    Status {
        /// Emit JSON (`aicx.catalog.status.v1`).
        #[arg(long)]
        json: bool,
    },
    /// Resolve one session id from the durable catalog.
    Resolve {
        /// Session id (exact, logical, or unique prefix).
        session: String,
        /// Emit JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Generate shell completions for the canonical CLI grammar.
    #[command(hide = true)]
    Completions { shell: Shell },

    /// Join catalog typed intents to the current Loctree anchor catalog.
    ///
    /// Emits `loctree.overlay.intent.v1`. Primary feed is extract-era catalog
    /// sessions → typed intent records (`aicx catalog rebuild`). Residual C6
    /// `canonical-projection-v1` fixtures are a fallback only — the write mill
    /// is **retired**. There is no palette command named "canonical ingest".
    /// Recovery: `aicx catalog rebuild` then `aicx intents -p <owner/repo>`,
    /// then re-run overlay. `aicx ingest` is operator-md / loct-context-pack only.
    #[command(hide = true)]
    Overlay {
        /// Repository whose `loct anchors` catalog is the attribution target.
        #[arg(long)]
        repo: PathBuf,

        /// Machine-readable overlay contract format.
        #[arg(long, value_enum, default_value_t = OverlayFormat::Json)]
        format: OverlayFormat,

        /// Re-evaluate every typed claim while preserving persisted intent ids.
        #[arg(long)]
        rebuild: bool,
    },

    // ── Layer 1: Canonical corpus ─────────────────────────────────────
    /// Extract Claude sessions into local reports.
    ///
    /// Reads claude-code session files, then
    /// writes readable Markdown/JSON reports only when an output is requested.
    #[command(hide = true, display_order = 2)]
    Claude {
        #[command(flatten)]
        redaction: RedactionArgs,

        /// Source cwd/project filter(s): narrows session discovery before repo segmentation
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back (default: 48, 0 = all time)
        #[arg(short = 'H', long, default_value = "48")]
        hours: u64,

        /// Output directory for explicit report files
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output format: md, json, both
        #[arg(short, long, default_value = "both")]
        format: String,

        /// Append to a single timeline file instead of creating new files
        #[arg(long)]
        append_to: Option<PathBuf>,

        /// Keep only last N output files (0 = unlimited)
        #[arg(long, default_value = "0")]
        rotate: usize,

        /// Ignore the stored watermark and previously-seen hashes for this run
        #[arg(long)]
        full_rescan: bool,

        /// Legacy no-op: incremental mode is now the default
        #[arg(long, hide = true, conflicts_with = "full_rescan")]
        incremental: bool,

        /// Only include user messages (exclude assistant + reasoning)
        #[arg(long)]
        user_only: bool,

        /// Include assistant messages (legacy flag; now default)
        #[arg(long, hide = true, conflicts_with = "user_only")]
        include_assistant: bool,

        /// Include loctree snapshot in output
        #[arg(long)]
        loctree: bool,

        /// Project root for loctree snapshot (defaults to cwd)
        #[arg(long)]
        project_root: Option<PathBuf>,

        /// Force full extraction, ignore dedup hashes
        #[arg(long)]
        force: bool,

        /// What to print to stdout: paths, json, none (default: none)
        #[arg(long, value_enum, default_value_t = StdoutEmit::None)]
        emit: StdoutEmit,

        /// Conversation-first mode: emit denoised user/assistant transcript only
        #[arg(long)]
        conversation: bool,
    },

    /// Extract Codex sessions into local reports.
    ///
    /// Reads codex session files, then
    /// writes readable Markdown/JSON reports only when an output is requested.
    #[command(hide = true, display_order = 3)]
    Codex {
        #[command(flatten)]
        redaction: RedactionArgs,

        /// Source cwd/project filter(s): narrows session discovery before repo segmentation
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back (default: 48, 0 = all time)
        #[arg(short = 'H', long, default_value = "48")]
        hours: u64,

        /// Output directory for explicit report files
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Output format: md, json, both
        #[arg(short, long, default_value = "both")]
        format: String,

        /// Append to a single timeline file
        #[arg(long)]
        append_to: Option<PathBuf>,

        /// Keep only last N output files (0 = unlimited)
        #[arg(long, default_value = "0")]
        rotate: usize,

        /// Ignore the stored watermark and previously-seen hashes for this run
        #[arg(long)]
        full_rescan: bool,

        /// Legacy no-op: incremental mode is now the default
        #[arg(long, hide = true, conflicts_with = "full_rescan")]
        incremental: bool,

        /// Only include user messages (exclude assistant + reasoning)
        #[arg(long)]
        user_only: bool,

        /// Include assistant messages (legacy flag; now default)
        #[arg(long, hide = true, conflicts_with = "user_only")]
        include_assistant: bool,

        /// Include loctree snapshot
        #[arg(long)]
        loctree: bool,

        /// Project root for loctree snapshot
        #[arg(long)]
        project_root: Option<PathBuf>,

        /// Force full extraction, ignore dedup hashes
        #[arg(long)]
        force: bool,

        /// What to print to stdout: paths, json, none (default: none)
        #[arg(long, value_enum, default_value_t = StdoutEmit::None)]
        emit: StdoutEmit,

        /// Conversation-first mode: emit denoised user/assistant transcript only
        #[arg(long)]
        conversation: bool,
    },

    /// Extract sessions from all supported agents into local reports.
    ///
    /// The daily-driver command: runs each extractor, deduplicates, chunks, and
    /// writes steerable markdown to ~/.aicx/. By default, uses per-source
    /// watermarks to skip already-processed entries. Use --full-rescan to
    /// ignore the watermark and scan the full lookback window again.
    #[command(hide = true, display_order = 1)]
    All {
        #[command(flatten)]
        redaction: RedactionArgs,

        /// Source cwd/project filter(s): narrows session discovery before repo segmentation
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back (default: 48, 0 = all time)
        #[arg(short = 'H', long, default_value = "48")]
        hours: u64,

        /// Output directory for explicit report files
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Append to a single timeline file
        #[arg(long)]
        append_to: Option<PathBuf>,

        /// Keep only last N output files (0 = unlimited)
        #[arg(long, default_value = "0")]
        rotate: usize,

        /// Ignore the stored watermark and previously-seen hashes for this run
        #[arg(long)]
        full_rescan: bool,

        /// Legacy no-op: incremental mode is now the default
        #[arg(long, hide = true, conflicts_with = "full_rescan")]
        incremental: bool,

        /// Only include user messages (exclude assistant + reasoning)
        #[arg(long)]
        user_only: bool,

        /// Include assistant messages (legacy flag; now default)
        #[arg(long, hide = true, conflicts_with = "user_only")]
        include_assistant: bool,

        /// Include loctree snapshot
        #[arg(long)]
        loctree: bool,

        /// Project root for loctree snapshot
        #[arg(long)]
        project_root: Option<PathBuf>,

        /// Force full extraction, ignore dedup hashes
        #[arg(long)]
        force: bool,

        /// What to print to stdout: paths, json, none (default: none)
        #[arg(long, value_enum, default_value_t = StdoutEmit::None)]
        emit: StdoutEmit,

        /// Conversation-first mode: emit denoised user/assistant transcript only
        #[arg(long)]
        conversation: bool,
    },

    /// Extract sessions — one at a time, or every compatible source at once.
    ///
    /// Canonical grammar (the target is a required subcommand):
    ///   aicx extract all [-p PROJECT]... [-H HOURS] [--provider NAME]... [--rebuild]
    ///   aicx extract {codex|claude|cursor|gemini|grok|junie|kimi|copilot|omp|agy} --session <id> [--conversation] [-o FILE]
    ///   aicx extract {codex|claude|cursor|gemini|grok|junie|kimi|copilot|omp|agy} --file <path> --conversation -o <path>
    ///
    /// `all` walks every registered agent, projects each session through the
    /// same filters, and writes a run manifest under
    /// `<AICX_HOME>/extracts/_bulk/`. It is incremental: an unchanged source
    /// under an unchanged parser and filter set is reported `unchanged` and
    /// re-materialized only by `--rebuild`.
    ///
    /// `--session` resolves the session catalog first (bounded identity headers,
    /// no body parse), then parses exactly one resolved source. `--file` builds a
    /// direct source handle from the supplied path with no catalog scan and no
    /// global AICX state. Default output paths encode the mode axes:
    /// `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user][_<variant>].md`,
    /// where `<variant>` is the projection fingerprint of any further narrowing
    /// so two filter sets never overwrite each other.
    ///
    /// Projection axes (identical on both forms): `--user-only` / `--agent-only`
    /// select a speaker; `--user-commands` / `--agent-commands` select the
    /// shell lane by who executed; `--kind` and `--result` stay the throne
    /// vocabulary. Contradictory combinations fail with a named reason rather
    /// than returning an empty result.
    #[command(display_order = 5)]
    Extract {
        #[command(subcommand)]
        target: Option<ExtractTarget>,

        /// Removed flag grammar (pre-C7). Present only to emit a structured
        /// migration hint instead of a bare clap error.
        #[arg(long, hide = true)]
        agent: Option<String>,

        #[arg(long, hide = true, alias = "input-format")]
        format: Option<String>,

        #[arg(long, hide = true)]
        session: Option<String>,

        #[arg(short, long, hide = true)]
        output: Option<PathBuf>,

        #[arg(short, long, hide = true)]
        project: Option<String>,

        #[arg(short = 'H', long, hide = true)]
        hours: Option<u64>,

        #[arg(long, hide = true)]
        conversation: bool,

        #[arg(long, hide = true)]
        user_only: bool,

        #[arg(long, hide = true)]
        include_assistant: bool,

        #[arg(long, hide = true)]
        max_message_chars: Option<usize>,

        #[arg(hide = true)]
        input: Option<PathBuf>,
    },

    /// Batch-export conversation JSON files without writing per-frame card files.
    ///
    /// Thin wrapper around `aicx extract --conversation` semantics: scans source
    /// sessions, groups by session_id, and writes one JSON file per session.
    #[command(hide = true, display_order = 6)]
    Conversations {
        #[command(flatten)]
        redaction: RedactionArgs,

        /// Source agent for batch conversation export.
        #[arg(long, default_value = "claude")]
        agent: String,

        /// Source cwd/project filter(s): narrows session discovery before export.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back when scanning source sessions (default: 1 year).
        #[arg(short = 'H', long, default_value = "8760")]
        hours: u64,

        /// Output directory. Files are written as
        /// `<out-dir>/<agent>/<sanitized-session-id>.json`. Session ids
        /// that contain characters other than `[A-Za-z0-9._-]` are
        /// sanitized; a SipHash suffix is appended to keep distinct ids
        /// from colliding after sanitization.
        #[arg(long)]
        out_dir: PathBuf,

        /// Maximum number of sessions to write, after deterministic session sorting.
        #[arg(long)]
        limit: Option<usize>,

        /// Preview discovery without writing; emits a JSON envelope on
        /// stdout (sessions_discovered, by_kind, by_agent, filters_applied)
        /// and a human-readable summary banner on stderr.
        ///
        /// Pipe-friendly: `aicx conversations --dry-run --out-dir /tmp | jq .`
        /// returns valid JSON; the operator banner still prints on stderr.
        #[arg(long)]
        dry_run: bool,
    },

    /// Rebuild the durable extract-era session catalog (no per-frame cards).
    ///
    /// Walks live agent source roots (claude/codex/cursor/gemini/grok/junie/kimi/copilot/omp +
    /// vibecrafted runtime_runs) and writes `~/.aicx/catalog/sessions.jsonl`.
    /// Does not materialize card files under `~/.aicx/store/`.
    ///
    /// `store` is a restored alias for muscle memory: the legacy `aicx store`
    /// name now points at this catalog engine (readable extract-era catalog,
    /// no `~/.aicx/store/` card materialization) rather than the removed
    /// card-writing engine.
    #[command(hide = true, display_order = 3, visible_alias = "store")]
    Catalog {
        #[command(subcommand)]
        action: CatalogAction,
    },

    /// Ingest operator-owned source documents into the canonical corpus.
    #[command(hide = true, display_order = 5)]
    Ingest {
        #[command(flatten)]
        redaction: RedactionArgs,

        /// Source adapter to ingest
        #[arg(long, value_enum)]
        source: IngestSource,

        /// Source cwd/project filter(s): narrows source discovery before repo segmentation
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back when --since is omitted (default: 720 = 30 days, 0 = all time)
        #[arg(short = 'H', long, default_value = "720")]
        hours: u64,

        /// Lower date bound (YYYY-MM-DD or YYYY_MMDD)
        #[arg(long)]
        since: Option<String>,

        /// Ignore the stored watermark and previously-seen hashes for this run
        #[arg(long)]
        full_rescan: bool,

        /// Disable structural-noise filter
        #[arg(long)]
        no_noise_filter: bool,

        /// What to print to stdout: paths, json, none (default: none)
        #[arg(long, value_enum, default_value_t = StdoutEmit::None)]
        emit: StdoutEmit,

        /// Source path for explicit ingests: markdown file/directory for --source operator-md,
        /// pack directory for --source loct-context-pack
        input: Option<PathBuf>,
    },

    // ── Layer 1: Query & inspect ──────────────────────────────────────
    /// List raw agent session sources on disk (pre-extraction inputs).
    ///
    /// Shows Claude Code, Codex, Gemini, Junie, and Grok log paths, plus Cursor,
    /// Kimi, GitHub Copilot CLI, oh-my-pi / pi, and Antigravity CLI, with session
    /// counts and sizes. This is what extractors will read from — use
    /// `catalog resolve` / `extract` to inspect identity and readable transcripts.
    #[command(hide = true, display_order = 10)]
    List,

    /// Audit and explicitly protect raw source roots.
    #[command(hide = true, display_order = 10)]
    Sources {
        #[command(subcommand)]
        command: SourcesCommands,
    },

    /// Discover and list agent sessions on disk (session surface).
    #[command(display_order = 6, alias = "session")]
    Sessions {
        #[command(subcommand)]
        command: SessionsCommand,
    },

    /// Lane 2: extract agent claims (audit targets) from a session.
    #[command(hide = true, display_order = 6)]
    Claims {
        #[command(subcommand)]
        command: ClaimsCommand,
    },

    /// Lane 3: collect repo evidence for a session's claims and verify them.
    #[command(hide = true, display_order = 6)]
    Results {
        #[command(subcommand)]
        command: ResultsCommand,
    },

    /// Lane 5: generate at most 5 A/B/C decision questions from verified gaps.
    #[command(hide = true, display_order = 6)]
    Clarify {
        /// Session id (or unique prefix).
        #[arg(long)]
        session: String,

        /// Agent: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy. Inferred from the session id
        /// when omitted.
        #[arg(long)]
        agent: Option<String>,

        /// Hours to look back when locating the session (default 720).
        #[arg(long, default_value = "720")]
        hours: u64,

        /// Repo root evidence is checked against (default: current directory).
        #[arg(long)]
        repo: Option<PathBuf>,

        /// Max questions (hard-capped at 5).
        #[arg(long, default_value_t = 5, value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..=5))]
        max: usize,

        /// Output format: markdown | json.
        #[arg(long, default_value = "markdown")]
        format: String,
    },

    /// Interactive daily-driver entrypoint for catalog, extracts, index, and doctor.
    ///
    /// Start directly in Search for vc-frame / plugin assimilation:
    /// `aicx wizard --view search --query "…" [--project p] [--agent a]`.
    /// Missing index is a banner inside the TUI — never a stdin prompt.
    #[command(display_order = 9)]
    Wizard {
        /// Render one frame and exit; used by automated smoke tests.
        #[arg(long, hide = true)]
        smoke_test: bool,

        /// Open a specific screen: corpus | doctor | intents | rebuild | search
        #[arg(long, value_name = "VIEW")]
        view: Option<String>,

        /// Initial search query when `--view search` (or global prefill for Search)
        #[arg(long, value_name = "QUERY")]
        query: Option<String>,

        /// Optional project filter for Search/Intents entry (exact, fail-closed)
        #[arg(long, short = 'p', value_name = "PROJECT")]
        project: Option<String>,

        /// Optional agent filter for Search/Intents entry
        #[arg(long, short = 'a', value_name = "AGENT")]
        agent: Option<String>,
    },

    /// List recent extract/catalog inventory under ~/.aicx/.
    ///
    /// Shows what the extract-era identity path has already materialised
    /// (extracts cache and legacy card trees if still present on disk).
    #[command(hide = true, display_order = 11)]
    Refs {
        /// Hours to look back (filter by canonical chunk date)
        #[arg(short = 'H', long, default_value = "48")]
        hours: u64,

        /// Strict project filter: `owner/repo`, `/repo` (cross-org repo
        /// name), `owner/` (org wildcard), or a unique exact `name`.
        /// Substring matching is intentionally disabled — `-p vista`
        /// no longer leaks into `vista-portal`/`vista-datasets`.
        #[arg(short, long)]
        project: Option<String>,

        /// What to print to stdout: summary, paths (default: summary)
        #[arg(long, value_enum, default_value_t = RefsEmit::Summary)]
        emit: RefsEmit,

        /// Legacy alias for `--emit summary`
        #[arg(short, long, hide = true)]
        summary: bool,

        /// Filter out low-signal noise (<15 lines, task-notifications only)
        #[arg(long)]
        strict: bool,
    },

    /// Manage extraction dedup state (watermarks and hashes).
    #[command(hide = true)]
    State {
        /// Reset all dedup hashes
        #[arg(long)]
        reset: bool,

        /// Project filter (applies to --info as well as --reset).
        /// Supports the standard shapes: `-p owner/repo`, `-p owner/`,
        /// `-p /repo`, or a bare `-p name` that must resolve uniquely.
        #[arg(short, long)]
        project: Option<String>,

        /// Show state info/statistics
        #[arg(long)]
        info: bool,
    },

    /// Generate a searchable HTML dashboard from extracts/catalog, or serve it locally.
    #[command(hide = true)]
    Dashboard(#[command(flatten)] DashboardArgs),

    /// Extract Vibecrafted workflow and marbles reports into a standalone HTML explorer.
    #[command(hide = true)]
    Reports(#[command(flatten)] ReportsArgs),

    /// Audit or repair derived corpus markdown.
    #[command(hide = true)]
    Corpus(#[command(flatten)] CorpusArgs),

    /// Deprecated compatibility shim for `aicx reports`.
    #[command(name = "reports-extractor", hide = true)]
    ReportsExtractorLegacy(#[command(flatten)] ReportsArgs),

    /// Deprecated compatibility shim for `aicx dashboard --serve`.
    #[command(name = "dashboard-serve", hide = true)]
    DashboardServeLegacy(#[command(flatten)] DashboardServeLegacyArgs),

    /// List human utterances in a project window, or refuse.
    ///
    /// Exit 0 only when every matching session was read whole, the list
    /// contains at least one human utterance, and the newest admitted
    /// utterance reaches the window's end date. Catalog date does not skip a
    /// session. A source file whose mtime is older than the window start
    /// minus 24 h cannot hold an in-window frame: it is not read and is
    /// counted as skipped_before_window. Sources inside that 24 h margin are
    /// still read and can still refuse. Code-shaped lines and agent replies
    /// are printed under "machine text". This command does not classify
    /// decisions.
    Utterances {
        /// Catalog project filters. Omit to scan all projects.
        /// Repeated `-p` flags or a comma list (`-p a,b`) form a union.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back when `--since` is omitted (default: 720 = 30 days, 0 = all time).
        #[arg(short = 'H', long, default_value = "720")]
        hours: u64,

        /// Inclusive window start, YYYY-MM-DD UTC. Overrides `--hours`.
        #[arg(long)]
        since: Option<String>,

        /// Inclusive window end, YYYY-MM-DD UTC. Omit to end at now.
        #[arg(long)]
        until: Option<String>,
    },

    /// Extract structured intents from the durable catalog and allowlisted session sources.
    #[command(hide = true)]
    Intents {
        /// Catalog project filters. Omit to scan all projects.
        /// Repeated `-p` flags or comma list (`-p a,b`) form a union.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back (default: 720 = 30 days)
        #[arg(short = 'H', long, default_value = "720")]
        hours: u64,

        #[command(flatten)]
        filters: RetrievalFilters,

        /// Return only intent entries without a matching outcome.
        ///
        /// The unresolved filter can operate at session level or intent level,
        /// configured via `--unresolved-mode`.
        #[arg(long)]
        unresolved: bool,

        /// Mode for filtering unresolved entries: session (default) or intent.
        ///
        /// session: Keep entries from sessions that do not contain an outcome. This is session-level closure.
        /// intent: Keep intent entries where no matching outcome closes that intent. This is per-intent roadmap closure.
        #[arg(long, value_enum, default_value_t = UnresolvedModeArg::Session)]
        unresolved_mode: UnresolvedModeArg,

        /// Collapse multiple intents from the same session into one entry
        #[arg(long)]
        collapse_session: bool,

        /// Output format: markdown or json (json includes oracle_status)
        #[arg(long, default_value = "markdown", value_parser = ["markdown", "json"])]
        emit: String,

        /// Only show high-confidence intents
        #[arg(long)]
        strict: bool,

        /// Minimum confidence threshold (1..5) to keep (overrides --strict if both specified)
        #[arg(long)]
        min_confidence: Option<u8>,

        /// Filter by kind: decision, intent, outcome, task
        #[arg(long, value_parser = ["decision", "intent", "outcome", "task"])]
        kind: Option<String>,

        /// Force the live source-root scan regardless of the window size.
        /// (Windows of ≤ 48h scan live sources automatically.)
        #[arg(long, conflicts_with = "no_live")]
        live: bool,

        /// Disable the automatic live scan for hot (≤ 48h) windows.
        #[arg(long)]
        no_live: bool,

        /// Parse every selected catalog source instead of deferring legacy
        /// scope holes. Expensive; parser safety bounds still apply.
        #[arg(long)]
        full_rescan: bool,

        /// Print the whole osnowa. Default keeps the shared 3000-character preview.
        #[arg(long)]
        full: bool,
    },

    /// Multi-agent continuity pack: NOW / PEERS / DECISIONS / TASKS /
    /// SOURCES / INDEX HEALTH for a project window. Live parse first,
    /// census second — never blocked on the embedder.
    Continuity {
        #[command(subcommand)]
        action: ContinuityAction,
    },

    /// Print recent intents/chunks (snapshot mode); add --follow to stream new arrivals.
    #[command(hide = true)]
    Tail {
        /// Catalog project filters. Omit to scan all projects.
        /// Repeated `-p` flags or comma list (`-p a,b`) form a union.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back (default: 48)
        #[arg(short = 'H', long, default_value = "48")]
        hours: u64,

        /// Subscribe to filesystem events and stream new entries
        #[arg(long)]
        follow: bool,

        /// Filter by kind: decision, intent, outcome, task
        #[arg(short, long)]
        kind: Option<String>,

        #[command(flatten)]
        filters: RetrievalFilters,
    },

    /// HTTP serves the dashboard at / and MCP at /mcp on one listener. stdio stays MCP-only.
    Serve {
        /// Transport: stdio (default) or http. Legacy alias: sse.
        #[arg(long, value_enum, default_value_t = McpTransport::Stdio)]
        transport: McpTransport,

        /// Bind address for streamable HTTP transport (default: 127.0.0.1)
        #[arg(long, default_value = "127.0.0.1")]
        host: std::net::IpAddr,

        /// Port for streamable HTTP transport (default: 8044)
        #[arg(long, default_value = "8044")]
        port: u16,

        /// Allowed HTTP Host header for streamable HTTP clients. Repeat for remote hostnames/IPs.
        #[arg(long = "allowed-host", value_name = "HOST")]
        allowed_hosts: Vec<String>,

        /// Disable HTTP Host header validation. Not recommended outside trusted networks.
        #[arg(long)]
        allow_any_host: bool,

        /// Optional explicit auth token (overrides env / file / generated). HTTP transport only.
        #[arg(long, value_name = "TOKEN")]
        auth_token: Option<String>,

        /// Bearer auth on HTTP transport is always enforced (default: true).
        /// The opt-out was retired in 0.17.1 and is ignored with a warning.
        #[arg(
            long,
            default_value_t = true,
            action = clap::ArgAction::Set,
            conflicts_with = "no_require_auth"
        )]
        require_auth: bool,

        /// Retired in 0.17.1 and ignored: Bearer auth is always enforced.
        #[arg(long = "no-require-auth", action = clap::ArgAction::SetTrue)]
        no_require_auth: bool,

        /// Explicitly opt in to the legacy embedded HTTP catalog/index writer.
        ///
        /// A normal long-lived MCP service is reader-only and index maintenance
        /// has a separate process owner. This flag is experimental and
        /// intentionally loud: it hands periodic index ownership back to the
        /// server process.
        #[arg(long, conflicts_with = "no_auto_refresh")]
        experimental_auto_refresh: bool,

        /// Accepted for compatibility; ignored unless
        /// `--experimental-auto-refresh` is set.
        ///
        /// With `--experimental-auto-refresh` it tunes the embedded refresh
        /// cadence. On its own it changes nothing and never grants writer
        /// ownership.
        #[arg(
            long,
            default_value_t = MCP_AUTO_REFRESH_INTERVAL_SECONDS,
            value_parser = clap::value_parser!(u64).range(10..)
        )]
        refresh_interval_seconds: u64,

        /// Deprecated compatibility flag: auto-refresh is already disabled by default.
        #[arg(long, conflicts_with = "experimental_auto_refresh")]
        no_auto_refresh: bool,
    },

    #[command(
        hide = true,
        about = "Retired compatibility shim; prints migration guidance",
        long_about = "aicx init has been retired.\n\nContext initialisation is now handled by /vc-init inside Claude Code.\nSee: https://vibecrafted.io/\n\nLegacy flags are still accepted for compatibility, but they have no effect."
    )]
    Init {
        /// Project name override
        #[arg(short, long, hide = true)]
        project: Option<String>,

        /// Agent override: claude or codex
        #[arg(short, long, hide = true)]
        agent: Option<String>,

        /// Model override (optional; if omitted uses agent default)
        #[arg(long, hide = true)]
        model: Option<String>,

        /// Hours to look back for context (default: 4800)
        #[arg(short = 'H', long, default_value = "4800", hide = true)]
        hours: u64,

        /// Maximum lines per context section in the prompt
        #[arg(long, default_value = "1200", hide = true)]
        max_lines: usize,

        /// Only include user messages in context (exclude assistant + reasoning)
        #[arg(long, hide = true)]
        user_only: bool,

        /// Include assistant messages (legacy flag; now default)
        #[arg(long, hide = true, conflicts_with = "user_only")]
        include_assistant: bool,

        /// Action focus appended to the prompt
        #[arg(long, hide = true)]
        action: Option<String>,

        /// Additional agent prompt appended after core rules (verbatim)
        #[arg(long, hide = true)]
        agent_prompt: Option<String>,

        /// Read additional agent prompt from a file (verbatim)
        #[arg(long, hide = true)]
        agent_prompt_file: Option<PathBuf>,

        /// Build context/prompt only, do not run an agent
        #[arg(long, hide = true)]
        no_run: bool,

        /// Skip "Run? (y)es / (n)o" confirmation
        #[arg(long, hide = true)]
        no_confirm: bool,

        /// Do not auto-modify `.gitignore`
        #[arg(long, hide = true)]
        no_gitignore: bool,
    },

    /// Search the CURRENT source/extract index. Automatically combine lexical and semantic matches
    /// when the published index contains vectors. When no index exists, the only
    /// fallback is a bounded recency-ranked filesystem search.
    #[command(display_order = 12)]
    Search {
        /// Search query string
        query: String,

        /// Project filter. Omit to search every project.
        ///
        /// Accepted forms (case-insensitive, repeatable):
        ///   `-p owner/repo`   strict `<owner>/<repo>` slug match
        ///   `-p owner/`       all repos under that owner (org wildcard)
        ///   `-p /repo`        same repo name across every owner
        ///   `-p name`         unique exact owner or repo name; ambiguity fails
        ///
        /// Multiple `-p` flags or a comma list (`-p a,b`) form a union.
        /// Substring matching is intentionally not supported — `-p vista`
        /// no longer matches `vista-portal` / `vista-docs`. Use `-p vetcoders/Vista`
        /// or `-p /Vista` if you want exactness.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Hours to look back (0 = all time)
        #[arg(short = 'H', long, default_value = "0")]
        hours: u64,

        /// Filter by date: single day (2026-03-28), range (2026-03-20..2026-03-28),
        /// or open-ended (2026-03-20.. or ..2026-03-28)
        #[arg(short, long)]
        date: Option<String>,

        #[command(flatten)]
        filters: RetrievalFilters,

        /// Filter by indexed document kind: conversations, plans, reports,
        /// other — or a distilled card.v3 axis: `decision` (documents whose
        /// session distilled at least one decision candidate).
        #[arg(long, value_parser = ["conversations", "conversation", "plans", "plan", "reports", "report", "other", "decision", "decisions"])]
        kind: Option<String>,

        /// Search passages inside one catalog session instead of ranking sessions.
        #[arg(long)]
        session: Option<String>,

        /// Match an exact, identifier-boundary substring inside --session.
        #[arg(long, requires = "session")]
        literal: bool,

        /// Context lines before and after each passage match (default: 2).
        #[arg(long, requires = "session", value_name = "N")]
        context: Option<usize>,

        /// Force lexical-only retrieval from the published CURRENT index.
        #[arg(long, conflicts_with = "evidence")]
        no_semantic: bool,

        /// Return an evidence packet: semantic candidates re-ranked by
        /// answer/support signals, with source sections and diagnostics.
        #[arg(long)]
        evidence: bool,

        /// Emit compact JSON instead of plain text
        #[arg(short = 'j', long)]
        json: bool,

        /// Use legacy NDJSON reader for dense vector search instead of versioned mmap.
        #[arg(long)]
        legacy_dense: bool,

        /// Explicitly request dense re-ranking. Ordinary search selects it automatically when available.
        #[arg(long)]
        deep: bool,

        /// Rerank published candidates with the configured cross-encoder.
        #[arg(long, conflicts_with = "session")]
        rerank: bool,

        /// Assess evidence with the configured decision model.
        #[arg(long, conflicts_with = "session")]
        decide: bool,

        /// Dialogue view of hits: delayed human speech (echo-bus / queue)
        /// rendered as speech, with its seals.
        #[arg(long)]
        dialog: bool,

        /// Shell result body on tool_call hits: none (stub `$ cmd [N lines,
        /// sha256:…]`, default) | head=N | full.
        #[arg(long, default_value = "none", value_name = "none|head=N|full")]
        result: String,

        /// Accepted for grammar parity with `extract`; hits are chunks, so
        /// the parent walk is reported as not applied here.
        #[arg(long, num_args = 0..=1, default_missing_value = "unbounded", require_equals = true, value_name = "DEPTH")]
        lineage: Option<String>,
    },

    /// Run local evaluation helpers for retrieval/search quality.
    #[command(hide = true, display_order = 13)]
    Eval {
        #[command(subcommand)]
        action: EvalAction,
    },

    /// Build the source-driven lexical index (default) or opt-in dense CURRENT
    /// with `--semantic`. Use `--dry-run` to preview lexical parsing only.
    ///
    /// Default behaviour is incremental by catalog snapshot: when the catalog
    /// is unchanged, AICX reuses CURRENT without parsing session bodies. Run
    /// `aicx catalog rebuild` to admit new or changed source sessions; the next
    /// index run parses that snapshot, filters tool/internal/system noise, and
    /// atomically publishes a fresh Tantivy generation. With no `-p`, this is
    /// the `_all` index used by both global search and project-scoped
    /// `search -p` queries. Dense vectors require `--semantic` on an owner host.
    #[command(display_order = 14)]
    Index {
        #[command(subcommand)]
        action: Option<IndexAction>,

        /// Project filter for `--dry-run` inspection only. Persistent indexing
        /// always publishes the global `_all` catalog; `search -p` filters it.
        ///
        /// Accepted forms (case-insensitive, repeatable):
        ///   `-p owner/repo`   strict `<owner>/<repo>` slug match
        ///   `-p owner/`       all repos under that owner (org wildcard)
        ///   `-p /repo`        same repo name across every owner
        ///   `-p name`         unique exact owner or repo name; ambiguity fails
        ///
        /// Multiple `-p` flags or a comma list (`-p a,b`) form a union.
        /// Substring matching is intentionally not supported — `-p vista`
        /// no longer matches `vista-portal` / `vista-docs`.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Retired compatibility flag; source indexing always scans the selected catalog.
        #[arg(long, default_value = "0")]
        sample: usize,

        /// Emit JSON stats instead of plain text
        #[arg(short = 'j', long)]
        json: bool,

        /// Preview only. Omit this flag to materialize the persistent
        /// lexical CURRENT used by `aicx search`. Incompatible with `--semantic`.
        #[arg(
            long,
            default_value_t = false,
            default_missing_value = "true",
            num_args = 0..=1,
            value_parser = clap::builder::BoolishValueParser::new()
        )]
        dry_run: bool,

        /// Ignore the source fingerprint and rebuild the selected lexical
        /// generation from every cataloged source.
        #[arg(long)]
        full_rescan: bool,

        /// Compatibility no-op: extracts and the reuse ledger are always
        /// written now, so a second `aicx index` re-parses only changed
        /// sessions. Accepted so wizard and scripts keep working.
        #[arg(long, hide = true)]
        cache_extracts: bool,

        /// Start semantic passage indexing or change its embedder. Later ordinary
        /// index runs maintain the published passages with the same embedder.
        #[arg(long)]
        semantic: bool,
    },

    /// Run one maintenance pass: hot catalog refresh (full census only when the
    /// catalog is absent), then the incremental index.
    ///
    /// Native replacement for shell/Python refresh loops; the launchd schedule
    /// runs `aicx maintain --scheduled`. Takes the index lock without waiting:
    /// when another writer holds it, one line is printed and the exit code is 0.
    /// Secrets come from `<AICX_HOME>/secrets.env`, never from the service unit.
    #[command(display_order = 15)]
    Maintain {
        /// Quiet scheduler mode: no progress output, one summary line. A
        /// permission denial (macOS TCC) prints one actionable line and exits 78.
        #[arg(long)]
        scheduled: bool,

        /// Emit the maintenance report as JSON on stdout.
        #[arg(short = 'j', long)]
        json: bool,
    },

    /// Manage `$HOME/.aicx/config.toml` for embedders and endpoints.
    #[command(display_order = 4)]
    Config {
        #[command(subcommand)]
        action: cli_config::ConfigAction,
    },

    /// Read one legacy archive chunk by path, file name, or `chunk:<id>` reference.
    ///
    /// This closes the discover -> read loop: pass a path from `aicx search`,
    /// `aicx refs --emit paths`, dashboard `/api/chunk`, or MCP search results.
    #[command(hide = true, display_order = 14, visible_alias = "open")]
    Read {
        /// Absolute path, archive-relative path, file name, legacy compact ref, or `chunk:<id>`
        reference: String,

        /// Truncate chunk content to this many UTF-8 characters
        #[arg(long)]
        max_chars: Option<usize>,

        /// Emit compact JSON instead of readable text
        #[arg(short = 'j', long)]
        json: bool,
    },

    /// Retrieve chunks by metadata from the published CURRENT index.
    #[command(hide = true)]
    Steer {
        /// Filter by run_id (exact match)
        #[arg(long)]
        run_id: Option<String>,

        /// Filter by prompt_id (exact match)
        #[arg(long)]
        prompt_id: Option<String>,

        /// Filter by kind: conversations, plans, reports, other
        #[arg(short, long)]
        kind: Option<String>,

        /// Catalog project filters. Omit to search all projects.
        /// Repeated `-p` flags or comma list (`-p a,b`) form a union.
        #[arg(short, long, value_delimiter = ',')]
        project: Vec<String>,

        /// Filter by date: single day (2026-03-28), range (2026-03-20..2026-03-28),
        /// or open-ended (2026-03-20.. or ..2026-03-28)
        #[arg(short, long)]
        date: Option<String>,

        /// Emit compact JSON with oracle_status instead of readable text
        #[arg(short = 'j', long)]
        json: bool,

        #[command(flatten)]
        filters: RetrievalFilters,
    },

    /// Migrate legacy ~/.ai-contexters/ artifacts into the AICX legacy archive.
    #[command(hide = true)]
    Migrate {
        /// Dry run: show what would be moved without modifying files
        #[arg(long)]
        dry_run: bool,

        /// Override legacy input archive root (default: ~/.ai-contexters)
        #[arg(long)]
        legacy_root: Option<PathBuf>,

        /// Override AICX home (default: ~/.aicx)
        #[arg(long = "aicx-home", value_name = "PATH")]
        store_root: Option<PathBuf>,

        /// Skip post-migration intent schema scan on the legacy archive
        #[arg(long, default_value_t = false)]
        no_intent_schema: bool,

        /// Upgrade legacy archive cards v1 -> v2 in place (sidecar schema/honesty
        /// fields, bracket header -> YAML frontmatter; body bytes never
        /// change). Optional ROOT overrides the walked directory (default:
        /// legacy archive dir). Dry-run by default; pass --apply to write.
        #[arg(long, value_name = "ROOT", num_args = 0..=1)]
        cards_v2: Option<Option<PathBuf>>,

        /// Write the cards-v2 migration (without it, --cards-v2 is a dry run)
        #[arg(long, requires = "cards_v2", conflicts_with = "dry_run")]
        apply: bool,
    },

    /// Classify legacy archive chunks into 11-type intent entries and report counts.
    #[command(hide = true, name = "migrate-intent-schema")]
    MigrateIntentSchema {
        /// Strict project filter: `owner/repo`, `/repo` (cross-org repo
        /// name), `owner/` (org wildcard), or a unique exact `name`.
        /// Omit to scan the whole legacy archive. Substring matching is
        /// intentionally disabled.
        #[arg(short, long)]
        project: Option<String>,

        /// Override AICX home (default: ~/.aicx)
        #[arg(long = "aicx-home", value_name = "PATH")]
        store_root: Option<PathBuf>,

        /// Dry run: show classification counts without writing sidecars
        #[arg(long, default_value_t = true)]
        dry_run: bool,
    },

    /// Diagnose and optionally repair AICX home health (index, state, legacy archive).
    ///
    /// Runs integrity checks on the published CURRENT metadata/lexical index,
    /// state.json, sidecar coverage, and residual corpus bucket names. With
    /// `--clean-retired-steer`, obsolete steer-only artifacts are removed;
    /// CURRENT is rebuilt exclusively by `aicx index`. Other remediations live
    /// behind dedicated flags (`--prune-empty-bodies`, `--fix-buckets`).
    /// Prefer `aicx catalog rebuild` + `aicx index` for the extract-era
    /// identity path.
    ///
    /// Exit codes: 0 on green/warning or after successful rebuild; 1 if
    /// critical issues are detected without remediation.
    #[command(display_order = 12)]
    #[command(group(
        clap::ArgGroup::new("doctor_apply_target")
            .args(["prune_empty_bodies", "migrate_identities"])
            .multiple(true)
    ))]
    Doctor {
        /// Remove obsolete steer-only artifacts. This never mutates or
        /// rebuilds CURRENT; use `aicx index` for the canonical retrieval
        /// generation.
        ///
        /// Legacy aliases: `--rebuild-steer-index` and `--fix` are accepted
        /// with a deprecation warning and will be removed in v1.0.
        #[arg(
            long = "clean-retired-steer",
            aliases = ["rebuild-steer-index", "fix"]
        )]
        rebuild_steer_index: bool,

        /// Move suspicious top-level corpus buckets to $HOME/.aicx/quarantine/.
        /// Buckets that are merely CamelCase (legitimate GitHub orgs like
        /// `LibraxisAI`, `Vetcoders`, `Loctree`, `Sampleorg`) are
        /// canonicalized in place to lowercase instead of quarantined,
        /// merging into existing lowercase buckets if present.
        #[arg(long)]
        fix_buckets: bool,

        /// With --fix-buckets, preview the planned canonicalize/quarantine
        /// actions without modifying the filesystem. Output entries are
        /// prefixed with `[dry-run]`. Use this before running `--fix-buckets`
        /// against a large legacy archive to verify the classification before commit.
        #[arg(long)]
        dry_run: bool,

        /// Emit a reviewable bash script for missing sidecar backfill
        #[arg(long)]
        rebuild_sidecars: bool,

        /// Emit a reviewable bash script for moving empty-body chunks to quarantine
        #[arg(long)]
        prune_empty_bodies: bool,

        /// Plan the one-time project-identity migration: persisted index.json
        /// key casing → GitHub nameWithOwner canon (lowercase, the
        /// fresh-derivation form), legacy `store/` directory normalization,
        /// historical-card alias map (annotate-only, cards never rewritten),
        /// and a typo-twin bucket report. Dry-run by default — writes
        /// migration/identity-manifest.json + identity-report.md with zero
        /// archive mutation; add --apply to execute the planned renames.
        #[arg(long)]
        migrate_identities: bool,

        /// With --prune-empty-bodies, move empty-body chunks into recoverable
        /// quarantine. With --migrate-identities, execute the planned
        /// identity renames. Refuses to combine with --dry-run: on a
        /// archive-mutating surface the preview flag must always win, so the
        /// ambiguous combination is a parse error.
        #[arg(long, requires = "doctor_apply_target", conflicts_with = "dry_run")]
        apply: bool,

        /// Restore files from a quarantine manifest slug.
        #[arg(long, value_name = "SLUG")]
        restore_quarantine: Option<String>,

        /// Assume yes on doctor cleanup prompts.
        #[arg(short = 'y', long)]
        yes: bool,

        /// Repair the macOS background runtime in one pass: preserve the
        /// existing MCP bind configuration, point launchd at the public AICX
        /// launcher, disable in-process refresh, reload the service, and
        /// install the short-lived catalog/index scheduler (every 8640s).
        #[arg(
            long,
            conflicts_with_all = [
                "rebuild_steer_index",
                "fix_buckets",
                "dry_run",
                "rebuild_sidecars",
                "prune_empty_bodies",
                "migrate_identities",
                "apply",
                "restore_quarantine",
                "yes",
                "force",
                "check_dedup",
                "verbose",
                "smoke",
                "deep",
                "oracle"
            ]
        )]
        repair_runtime: bool,

        /// Skip dry-run preview and prompts; intended for CI cleanup runs.
        #[arg(long)]
        force: bool,

        /// Report duplicate content_sha256 groups across legacy archive and context-corpus
        #[arg(long)]
        check_dedup: bool,

        /// Print recommendations for green checks too
        #[arg(short, long)]
        verbose: bool,

        /// Run actual real HTTP POST / embedder tests instead of skipping them.
        /// Doctor stays fast and cheap by default; this flag exercises the AI provider.
        #[arg(long)]
        smoke: bool,

        /// Run the full forensic pass: recursive legacy archive scans, semantic-index
        /// reconciliation, and payload-level checks. Emits progress phases
        /// with heartbeats and an explicit estimated scope; Ctrl-C cancels
        /// cleanly between operations. Without this flag (and without fix /
        /// full-scan flags, which imply it) doctor answers from the bounded
        /// fast health pass — metadata, leases, manifests, and sampled
        /// invariants only; anything it cannot prove is reported as
        /// `unknown`, never as healthy.
        #[arg(long)]
        deep: bool,

        /// Output format: text (default), json
        #[arg(long, default_value = "text")]
        format: String,

        /// Report AICX Oracle readiness: ready | degraded | unsafe_for_loctree_scope.
        ///
        /// Severity vocabulary mapping (B-P1-06):
        ///   ready                    ← all checks Green
        ///   degraded                 ← any Warning, or non-Green dashboard route
        ///   unsafe_for_loctree_scope ← any Critical in canonical / sidecars / content
        ///
        /// Doctor's per-check `severity` field uses TitleCase variants
        /// (Green / Warning / Critical / NotConfigured / Skipped /
        /// Unknown). The JSON serde renders them lowercase
        /// (`"green"`/`"warning"`/...) so machine consumers can match
        /// on stable tokens.
        #[arg(long, verbatim_doc_comment)]
        oracle: bool,
    },

    /// Emit the bounded AICX health report as JSON for automation.
    ///
    /// Fast by contract: metadata, leases, manifests, lock state, and
    /// sampled invariants only — never a recursive legacy archive scan, never a
    /// diagnostics write. Checks whose truth needs the recursive pass are
    /// reported with `"severity": "unknown"` plus the exact deep command
    /// (`aicx doctor --deep`); unknown is never upgraded to healthy.
    #[command(hide = true, display_order = 11)]
    Health,

    /// Warm/probe the configured local embedder before interactive search.
    #[command(hide = true, display_order = 15)]
    Warmup {
        /// Emit JSON instead of readable text
        #[arg(short = 'j', long)]
        json: bool,
    },
}

/// Doctor mode routing: any remediation, script-rendering, full-scan
/// analysis (`--check-dedup`), or oracle-readiness request needs the deep
/// forensic pass — the fast pass can neither fix nor certify. Everything
/// else answers from the bounded fast health pass, which reports what it
/// cannot prove as `unknown` instead of scanning the legacy archive recursively.
fn doctor_needs_deep_pass(deep: bool, oracle: bool, opts: &aicx::doctor::DoctorOptions) -> bool {
    deep || oracle
        || opts.rebuild_steer_index
        || opts.fix_buckets
        || opts.rebuild_sidecars
        || opts.prune_empty_bodies
        || opts.migrate_identities
        || opts.check_dedup
}

/// Index of the top-level subcommand token: the first argument that is not
/// a leading global flag. AICX exposes exactly one global flag
/// (`--verbose`/`-v`, boolean — see [`Cli`]), so the first token that does
/// not start with `-` is the subcommand. Returns `None` when every argument
/// is a flag. Used by the pre-clap hint detectors so they fire only on the
/// actual subcommand, never on a word that reappears later as an argument or
/// search term (e.g. `aicx search ingest`).
fn first_subcommand_index(args: &[String]) -> Option<usize> {
    args.iter().position(|a| !a.starts_with('-'))
}

/// Detect `aicx <cmd>` invocations that clap would otherwise reject with
/// a generic "the following required arguments were not provided" or
/// "missing required subcommand" error. Returns a `(cmd_name,
/// StructuredFailure)` pair when the canonical bad shape is present,
/// `None` otherwise.
///
/// Covers (Wave C §3.2):
/// - `aicx ingest` with no `--source <SOURCE>`
/// - `aicx conversations` with no `--out-dir <DIR>`
/// - `aicx sources` with no subcommand
///
/// Heuristic only: we exit early when we see `--help`/`-h`/`--version`
/// so clap's own help rendering wins.
fn detect_missing_required_boundary<I>(
    args: I,
) -> Option<(&'static str, aicx::cli::failure::StructuredFailure)>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    if args
        .iter()
        .any(|a| a == "--help" || a == "-h" || a == "--version" || a == "-V")
    {
        return None;
    }

    // Locate the top-level subcommand (first non-flag token; global flags
    // like `aicx --verbose ingest` are accepted before it). Only emit a
    // hint when THAT token is a boundary subcommand — otherwise the same
    // words appearing later (e.g. `aicx search ingest`) would be hijacked.
    let cmd_idx = first_subcommand_index(&args)?;

    let cmd = args[cmd_idx].as_str();
    if !matches!(cmd, "ingest" | "conversations" | "sources") {
        return None;
    }
    let tail = &args[cmd_idx + 1..];

    match cmd {
        "ingest" => {
            // `--source` is required (no default).
            if tail
                .iter()
                .any(|a| a == "--source" || a.starts_with("--source="))
            {
                return None;
            }
            Some((
                "aicx ingest",
                aicx::cli::failure::StructuredFailure::new(
                    "missing_required_arg",
                    "argument --source <SOURCE> is required",
                    "rerun with --source <name>, e.g. aicx ingest --source loct-context-pack <PACK_DIR>",
                )
                .with_fallback("aicx ingest --source loct-context-pack <PACK_DIR>"),
            ))
        }
        "conversations" => {
            // `--out-dir` is required (no default).
            if tail
                .iter()
                .any(|a| a == "--out-dir" || a.starts_with("--out-dir="))
            {
                return None;
            }
            Some((
                "aicx conversations",
                aicx::cli::failure::StructuredFailure::new(
                    "missing_required_arg",
                    "argument --out-dir <DIR> is required",
                    "rerun with --out-dir <path>, e.g. aicx conversations --out-dir ~/.aicx/conversations",
                )
                .with_fallback("aicx conversations --out-dir ~/.aicx/conversations"),
            ))
        }
        "sources" => {
            // First positional after `sources` must be a known subcommand.
            // `help` is clap's own — skip so it renders normally.
            if let Some(next) = tail.iter().find(|a| !a.starts_with('-')) {
                if matches!(next.as_str(), "protect" | "help") {
                    return None;
                }
                None
            } else {
                // No further positional → subcommand missing.
                Some((
                    "aicx sources",
                    aicx::cli::failure::StructuredFailure::new(
                        "missing_subcommand",
                        "aicx sources requires a subcommand (protect)",
                        "pick the action you want, e.g. aicx sources protect --root <PATH>",
                    )
                    .with_fallback("aicx sources protect --root <PATH>"),
                ))
            }
        }
        _ => None,
    }
}

/// Detect the `aicx config --show` mistake before clap rejects it with a
/// generic "unexpected argument" error. Returns a [`StructuredFailure`]
/// when the canonical bad shape is present, `None` otherwise.
///
/// Bad shape: a positional `config` followed (eventually) by `--show`,
/// with no intervening `show`/`init` positional that would mean the user
/// already picked a subcommand. We accept arbitrary top-level flags
/// before `config` (e.g. `aicx --verbose config --show`) and arbitrary
/// flags after `--show` (e.g. `aicx config --show --json`).
fn detect_config_show_flag_mistake<I>(args: I) -> Option<aicx::cli::failure::StructuredFailure>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();

    // Step 1: the top-level subcommand must BE `config`. Use the first
    // non-flag token so `config` reappearing later as a search term
    // (`aicx search config --show`) is never mistaken for the subcommand.
    let config_idx = first_subcommand_index(&args)?;
    if args[config_idx] != "config" {
        return None;
    }

    // Step 2: walk forward; if we hit `show`/`init` first, the user is
    // already on a valid subcommand path → no mistake.
    for arg in &args[config_idx + 1..] {
        if arg == "show" || arg == "init" {
            return None;
        }
        if arg == "--show" {
            return Some(
                aicx::cli::failure::StructuredFailure::new(
                    "flag_not_recognized",
                    "'--show' is not a valid flag for 'aicx config'",
                    "use the subcommand form: aicx config show",
                )
                .with_fallback("aicx config show"),
            );
        }
    }
    None
}

#[cfg(unix)]
fn restore_default_sigpipe() {
    unsafe {
        // SAFETY: restore the process SIGPIPE disposition to the platform default
        // before the CLI starts worker threads or installs custom handlers.
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

#[cfg(not(unix))]
fn restore_default_sigpipe() {}

/// Lifecycle configuration for `aicx serve`.
///
/// Reader-only unless the operator explicitly opts in with
/// `--experimental-auto-refresh`. `--refresh-interval-seconds` on its own only
/// configures cadence and can never hand index ownership to the server.
fn serve_lifecycle(
    experimental_auto_refresh: bool,
    refresh_interval_seconds: u64,
) -> McpLifecycleConfig {
    McpLifecycleConfig {
        auto_refresh_interval: experimental_auto_refresh
            .then(|| Duration::from_secs(refresh_interval_seconds)),
        ..McpLifecycleConfig::default()
    }
}

/// `--experimental-auto-refresh` only makes sense for the long-lived HTTP
/// service. A stdio server is per-client and short-lived, so an embedded writer
/// there would hand periodic index ownership to an ephemeral reader.
fn validate_serve_auto_refresh_transport(
    transport: McpTransport,
    experimental_auto_refresh: bool,
) -> Result<()> {
    mcp::validate_experimental_auto_refresh(
        matches!(transport, McpTransport::Http),
        experimental_auto_refresh,
    )
    .map_err(|message| anyhow::anyhow!(message))
}

fn main() -> Result<()> {
    restore_default_sigpipe();
    // First, while the process is still single-threaded: `<AICX_HOME>/secrets.env`
    // feeds API keys without any secret living in a launchd/systemd unit.
    secrets_env::load_secrets_env();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive("ai_contexters=info".parse().unwrap()),
        )
        .init();

    // Pre-parse intercept (B-P1-12): `aicx config --show` is a common
    // discoverability mistake — `--show` is a subcommand-positional, not
    // a flag. Catch it before clap and emit the structured hint pointing
    // at `aicx config show`. We only fire when the args follow the
    // canonical bad shape so that legitimate parses are never affected.
    if let Some(failure) = detect_config_show_flag_mistake(std::env::args().skip(1)) {
        let json = aicx::cli::failure::want_json_envelope(false);
        aicx::cli::failure::emit_and_error("aicx config", json, failure);
        std::process::exit(2);
    }

    // Pre-parse intercept (B-P1-08): clap-default "missing required
    // argument" rendering doesn't match the structured failure-as-state
    // identity (Wave B §1.2). For the boundary cases where the surface
    // is most likely to be hit by new operators — `aicx ingest`,
    // `aicx conversations`, `aicx sources` — emit the structured
    // envelope and exit 2 instead of letting clap own the output.
    if let Some((cmd_name, failure)) = detect_missing_required_boundary(std::env::args().skip(1)) {
        let json = aicx::cli::failure::want_json_envelope(false);
        aicx::cli::failure::emit_and_error(cmd_name, json, failure);
        std::process::exit(2);
    }

    let cli = Cli::parse();
    if cli.help_full {
        let mut full = full_help_command();
        if let Err(error) = full.print_long_help() {
            eprintln!("aicx: cannot render full help: {error}");
            std::process::exit(2);
        }
        return Ok(());
    }

    if let Err(error) = aicx::source_path::configure_source_root(cli.source_root) {
        if let Some(Commands::Maintain { scheduled, .. }) = &cli.command {
            return maintenance::handle_maintain_error(error, *scheduled);
        }
        return Err(error);
    }
    let diagnostics_state_dir = aicx::aicx_home::ensure().ok().map(|d| d.join("state"));
    let _ = aicx::diagnostics::init(cli.verbose, diagnostics_state_dir);

    if let Ok(home) = aicx::aicx_home::resolve()
        && let Err(error) = aicx::parser::intent_phrases::load_operator_or_embedded(
            &home.join("intent_phrases.toml"),
        )
    {
        eprintln!("aicx: invalid operator intent phrases; using embedded defaults: {error}");
    }

    let result = run_command(cli.command, cli.project_fuzzy);
    aicx::diagnostics::emit_summary();
    result
}

fn run_command(command: Option<Commands>, project_fuzzy: bool) -> Result<()> {
    let project_match = if project_fuzzy {
        legacy_archive::ProjectMatchMode::Fuzzy
    } else {
        legacy_archive::ProjectMatchMode::Exact
    };
    match command {
        Some(Commands::Completions { shell }) => {
            let mut command = Cli::command();
            generate(shell, &mut command, "aicx", &mut io::stdout());
        }
        Some(Commands::Overlay {
            repo,
            format: OverlayFormat::Json,
            rebuild,
        }) => {
            let (overlay, stats) = aicx::overlay::build_overlay(&aicx::overlay::OverlayOptions {
                repo,
                rebuild,
                loct_bin: None,
                aicx_home: None,
                index_root: None,
            })?;
            serde_json::to_writer_pretty(io::stdout().lock(), &overlay)?;
            println!();
            eprintln!(
                "overlay: cards={} new={} retained={} attributions={} unresolved={} files_opened={} raw_session_files_opened={} source_sessions_parsed={} source_sessions_reused={} feed_cache_hit={}",
                stats.canonical_cards_seen,
                stats.new_intents,
                stats.retained_intents,
                stats.emitted_attributions,
                stats.unresolved_attributions,
                stats.files_opened,
                stats.raw_session_files_opened,
                stats.source_sessions_parsed,
                stats.source_sessions_reused,
                stats.feed_cache_hit,
            );
        }
        Some(Commands::Claude {
            redaction,
            project,
            hours,
            output,
            format,
            append_to,
            rotate,
            full_rescan,
            incremental,
            user_only,
            include_assistant: include_assistant_flag,
            loctree,
            project_root,
            force,
            emit,
            conversation,
        }) => {
            let include_assistant = include_assistant_flag || !user_only;
            warn_incremental_legacy_flag(incremental);
            warn_pending_mutation("claude");
            run_extraction(ExtractionParams {
                agents: &["claude"],
                project,
                hours,
                output_dir: output.as_deref(),
                format: &format,
                append_to,
                rotate,
                full_rescan,
                include_assistant,
                include_loctree: loctree,
                project_root,
                force,
                redact_secrets: redaction.redact_secrets,
                emit,
                conversation,
            })?;
        }
        Some(Commands::Codex {
            redaction,
            project,
            hours,
            output,
            format,
            append_to,
            rotate,
            full_rescan,
            incremental,
            user_only,
            include_assistant: include_assistant_flag,
            loctree,
            project_root,
            force,
            emit,
            conversation,
        }) => {
            let include_assistant = include_assistant_flag || !user_only;
            warn_incremental_legacy_flag(incremental);
            warn_pending_mutation("codex");
            run_extraction(ExtractionParams {
                agents: &["codex"],
                project,
                hours,
                output_dir: output.as_deref(),
                format: &format,
                append_to,
                rotate,
                full_rescan,
                include_assistant,
                include_loctree: loctree,
                project_root,
                force,
                redact_secrets: redaction.redact_secrets,
                emit,
                conversation,
            })?;
        }
        Some(Commands::All {
            redaction,
            project,
            hours,
            output,
            append_to,
            rotate,
            full_rescan,
            incremental,
            user_only,
            include_assistant: include_assistant_flag,
            loctree,
            project_root,
            force,
            emit,
            conversation,
        }) => {
            let include_assistant = include_assistant_flag || !user_only;
            warn_incremental_legacy_flag(incremental);
            warn_pending_mutation("all");
            run_extraction(ExtractionParams {
                agents: &[
                    "claude",
                    "codex",
                    "gemini",
                    "junie",
                    "grok",
                    "kimi",
                    "cursor",
                    "copilot",
                    "omp",
                    "agy",
                    "codescribe",
                ],
                project,
                hours,
                output_dir: output.as_deref(),
                format: "both",
                append_to,
                rotate,
                full_rescan,
                include_assistant,
                include_loctree: loctree,
                project_root,
                force,
                redact_secrets: redaction.redact_secrets,
                emit,
                conversation,
            })?;
        }
        Some(Commands::Extract {
            target,
            agent,
            format,
            session,
            output,
            project,
            hours,
            conversation,
            user_only,
            include_assistant,
            max_message_chars,
            input,
        }) => {
            let json = aicx::cli::failure::want_json_envelope(false);

            // `--agent <a>` is a DEPRECATED ALIAS for the agent subcommand
            // (restored 2026-07-16: hard removal broke fleet-wide silent
            // consumers — hooks with `|| true` never read the migration hint).
            // `--format` stays removed; `hours`/`include_assistant` have no
            // new-grammar equivalent, so they still route to the hard error.
            let alias_eligible = agent.is_some()
                && target.is_none()
                && format.is_none()
                && hours.is_none()
                && !include_assistant;
            if alias_eligible {
                let agent_name = agent.as_deref().unwrap_or_default();
                if let Some(extract_agent) = ExtractAgent::from_str(agent_name) {
                    let label = extract_agent.label();
                    eprintln!(
                        "note: `--agent {label}` is a deprecated alias; canonical form: `aicx extract {label} ...`"
                    );
                    let args = ExtractAgentArgs {
                        redaction: RedactionArgs {
                            redact_secrets: true,
                        },
                        session,
                        file: input,
                        output,
                        // The removed flag grammar only ever carried one -p.
                        project: project.into_iter().collect(),
                        user_only,
                        agent_only: false,
                        user_commands: false,
                        agent_commands: false,
                        max_message_chars: max_message_chars.unwrap_or(0),
                        conversation,
                        hours: 0,
                        kind: Vec::new(),
                        dialog: false,
                        lineage: None,
                        result: "none".to_string(),
                        brief: false,
                    };
                    run_extract_target(extract_agent, args)?;
                    return Ok(());
                }
            }

            // Removed flag grammar (--format, or legacy flags without a
            // resolvable --agent): reject with a structured migration hint.
            let legacy_flags_used = agent.is_some()
                || format.is_some()
                || session.is_some()
                || output.is_some()
                || project.is_some()
                || hours.is_some()
                || conversation
                || user_only
                || include_assistant
                || max_message_chars.is_some()
                || input.is_some();
            if legacy_flags_used {
                let suggested_agent = agent
                    .as_deref()
                    .or(format.as_deref())
                    .and_then(ExtractAgent::from_str)
                    .map_or("codex", ExtractAgent::label);
                let migration = if input.is_some() {
                    format!("aicx extract {suggested_agent} --file <path> --conversation -o <path>")
                } else {
                    format!("aicx extract {suggested_agent} --session <id> --conversation")
                };
                aicx::cli::failure::emit_and_error(
                    "aicx extract",
                    json,
                    aicx::cli::failure::StructuredFailure::new(
                        "legacy_flag_grammar",
                        "legacy --format flag grammar was removed; the agent is a required subcommand (`--agent <a>` is accepted as a deprecated alias)",
                        format!("rerun as `{migration}`"),
                    )
                    .with_fallback(migration),
                );
                std::process::exit(2);
            }

            let Some(target) = target else {
                aicx::cli::failure::emit_and_error(
                    "aicx extract",
                    json,
                    aicx::cli::failure::StructuredFailure::new(
                        "missing_agent_subcommand",
                        "extract requires a target: all | codex | claude | cursor | gemini | grok | junie | kimi | copilot | omp | agy",
                        "rerun as `aicx extract all`, `aicx extract codex --session <id> --conversation`, or `aicx extract codex --file <path> --conversation -o <path>`",
                    )
                    .with_fallback("aicx extract all"),
                );
                std::process::exit(2);
            };

            if let ExtractTarget::All(all_args) = target {
                run_extract_all(all_args)?;
                return Ok(());
            }
            let (extract_agent, args) = target.split();
            run_extract_target(extract_agent, args)?;
        }
        Some(Commands::Conversations {
            redaction,
            agent,
            project,
            hours,
            out_dir,
            limit,
            dry_run,
        }) => {
            run_conversations_batch(ConversationsBatchOptions {
                agent,
                project_filter: project,
                hours,
                out_dir,
                limit,
                dry_run,
                redact_secrets: redaction.redact_secrets,
            })?;
        }
        Some(Commands::Catalog { action }) => match action {
            CatalogAction::Rebuild { json, with_chunks } => {
                run_catalog_rebuild(json, with_chunks)?;
            }
            CatalogAction::Refresh { hours, json } => {
                run_catalog_refresh(hours, json)?;
            }
            CatalogAction::Status { json } => {
                run_catalog_status(json)?;
            }
            CatalogAction::Resolve { session, json } => {
                run_catalog_resolve(&session, json)?;
            }
        },
        Some(Commands::Ingest {
            redaction,
            source,
            project,
            hours,
            since,
            full_rescan,
            no_noise_filter,
            emit,
            input,
        }) => {
            if matches!(source, IngestSource::LoctContextPack) {
                let input = match input.as_deref() {
                    Some(p) => p,
                    None => {
                        let json = aicx::cli::failure::want_json_envelope(false);
                        aicx::cli::failure::emit_and_error(
                            "aicx ingest",
                            json,
                            aicx::cli::failure::StructuredFailure::new(
                                "input_path_required",
                                "aicx ingest --source loct-context-pack requires <PACK_DIR>",
                                "append the pack directory path, e.g. aicx ingest --source loct-context-pack ~/.vibecrafted/inbox/loct-context-pack-2026-05-25",
                            )
                            .with_fallback("aicx ingest --source loct-context-pack <PACK_DIR>"),
                        );
                        std::process::exit(2);
                    }
                };
                let summary = legacy_archive::ingest_loct_context_pack(input)?;
                match emit {
                    StdoutEmit::Paths => println!("{}", summary.target_dir.display()),
                    StdoutEmit::Json => println!("{}", serde_json::to_string_pretty(&summary)?),
                    StdoutEmit::None => {}
                }
                eprintln!(
                    "aicx ingest: {} chunks new, {} deduped → {}",
                    summary.raw_written,
                    summary.deduped_chunks,
                    summary.target_dir.display()
                );
                return Ok(());
            }
            // Card mill / `aicx store` is deleted. Agent session identity and
            // search now flow: catalog rebuild → extract → source-driven index.
            let _ = (
                redaction,
                project,
                hours,
                since,
                full_rescan,
                no_noise_filter,
                emit,
                input,
            );
            let json = aicx::cli::failure::want_json_envelope(false);
            aicx::cli::failure::emit_and_error(
                "aicx ingest",
                json,
                aicx::cli::failure::StructuredFailure::new(
                    "card_mill_removed",
                    format!(
                        "per-frame store mill is removed; `aicx ingest --source {}` no longer writes ~/.aicx/store cards",
                        source.as_agent()
                    ),
                    "run `aicx catalog rebuild`, then `aicx extract <agent> --session <id>`, then `aicx index`",
                )
                .with_fallback(
                    "aicx catalog rebuild && aicx index   # source-driven lexical CURRENT",
                ),
            );
            std::process::exit(2);
        }
        Some(Commands::List) => {
            let sources = sources::list_available_sources()?;
            if sources.is_empty() {
                println!("No AI agent session sources found.");
            } else {
                println!("=== Available Sources ===\n");
                for info in &sources {
                    let size_mb = info.size_bytes as f64 / 1024.0 / 1024.0;
                    let protection = if info.protected_by_git {
                        format!(
                            "protected by {} at {}{}",
                            info.protection_backend,
                            info.protection_root
                                .as_deref()
                                .map(Path::display)
                                .map(|display| display.to_string())
                                .unwrap_or_else(|| "<unknown>".to_string()),
                            if info.git_remote_count > 0 {
                                format!("; {} remote line(s)", info.git_remote_count)
                            } else {
                                "; no remote".to_string()
                            }
                        )
                    } else {
                        info.protection_warning
                            .clone()
                            .unwrap_or_else(|| "unprotected source material".to_string())
                    };
                    println!(
                        "  [{:>14}] {} ({} sessions, {:.1} MB) - {}",
                        info.agent,
                        info.path.display(),
                        info.sessions,
                        size_mb,
                        protection,
                    );
                }
            }
        }
        Some(Commands::Sources { command }) => run_sources_command(command)?,
        Some(Commands::Sessions { command }) => run_sessions_command(command, project_match)?,
        Some(Commands::Claims { command }) => run_claims_command(command)?,
        Some(Commands::Results { command }) => run_results_command(command)?,
        Some(Commands::Clarify {
            session,
            agent,
            hours,
            repo,
            max,
            format,
        }) => run_clarify(&session, agent, hours, repo, max, &format)?,
        Some(Commands::Wizard {
            smoke_test,
            view,
            query,
            mut project,
            agent,
        }) => {
            if smoke_test {
                aicx::wizard::smoke_test()?;
            } else {
                run_catalog_refresh(168, false)?;
                if project.is_none() {
                    project = Some(current_checkout_project()?);
                }
                if let Some(filter) = project.as_ref() {
                    let resolution = resolve_intents_project_filters(
                        std::slice::from_ref(filter),
                        project_match,
                    )?;
                    project = resolution.selected.into_iter().next();
                }
                let view = match view.as_deref() {
                    None => None,
                    Some(name) => Some(aicx::wizard::Screen::parse(name).ok_or_else(|| {
                        anyhow::anyhow!(
                            "unknown wizard --view `{name}`; expected corpus|doctor|intents|refresh|search"
                        )
                    })?),
                };
                aicx::wizard::run_with_launch(aicx::wizard::WizardLaunch {
                    view,
                    query,
                    project,
                    agent,
                })?;
            }
        }
        Some(Commands::Init { .. }) => {
            eprintln!("aicx init has been retired.");
            eprintln!("Context initialisation is now handled by /vc-init inside Claude Code.");
            eprintln!("See: https://vibecrafted.io/");
        }
        Some(Commands::Refs {
            hours,
            project,
            emit,
            summary,
            strict,
        }) => {
            let emit = if summary { RefsEmit::Summary } else { emit };
            run_refs(hours, project, emit, strict, project_match)?;
        }
        Some(Commands::State {
            reset,
            project,
            info,
        }) => {
            run_state(reset, project, info, project_match)?;
        }
        Some(Commands::Dashboard(args)) => {
            run_dashboard_command(args, project_match)?;
        }
        Some(Commands::Reports(args)) => {
            run_reports_command(args)?;
        }
        Some(Commands::Corpus(args)) => {
            run_corpus_command(args)?;
        }
        Some(Commands::ReportsExtractorLegacy(args)) => {
            warn_legacy_subcommand("reports-extractor", "reports");
            run_reports_command(args)?;
        }
        Some(Commands::DashboardServeLegacy(args)) => {
            warn_legacy_subcommand("dashboard-serve", "dashboard --serve");
            run_dashboard_server(DashboardServerRunArgs {
                aicx_home: args.aicx_home,
                scope: DashboardScope::default(),
                host: args.host,
                port: args.port,
                no_open: args.no_open,
                bg: false,
                allow_cors_origins: None,
                auth_token: None,
                require_auth: true,
                allow_no_origin: false,
                artifact: args.artifact.unwrap_or(default_dashboard_output_path()?),
                title: args.title,
                preview_chars: args.preview_chars,
            })?;
        }
        Some(Commands::Utterances {
            project,
            hours,
            since,
            until,
        }) => {
            run_utterances(&project, hours, since, until, project_match)?;
        }
        Some(Commands::Intents {
            project,
            hours,
            filters,
            unresolved,
            unresolved_mode,
            collapse_session,
            emit,
            strict,
            min_confidence,
            kind,
            live,
            no_live,
            full_rescan,
            full,
        }) => {
            let live_mode = live || (intents::IntentsConfig::auto_live(hours) && !no_live);
            run_intents(
                &project,
                hours,
                filters,
                project_match,
                IntentsDisplayOptions {
                    emit: &emit,
                    strict,
                    min_confidence,
                    kind: kind.as_deref(),
                    unresolved,
                    unresolved_mode: unresolved_mode.into(),
                    collapse_session,
                    full,
                },
                live_mode,
                full_rescan,
            )?;
        }
        Some(Commands::Continuity { action }) => {
            let (
                projects,
                hours,
                until,
                mode,
                for_inject,
                output,
                no_refresh,
                distill_mixed,
                addressees,
            ) = match action {
                ContinuityAction::Show {
                    project,
                    hours,
                    until,
                    r#for,
                    for_inject,
                    no_refresh,
                    distill_mixed,
                    addressees,
                } => (
                    project,
                    hours,
                    until,
                    r#for.unwrap_or_default(),
                    for_inject,
                    None,
                    no_refresh,
                    distill_mixed,
                    addressees,
                ),
                ContinuityAction::Write {
                    project,
                    hours,
                    until,
                    r#for,
                    for_inject,
                    output,
                    no_refresh,
                    distill_mixed,
                    addressees,
                } => (
                    project,
                    hours,
                    until,
                    r#for.unwrap_or_default(),
                    for_inject,
                    Some(output),
                    no_refresh,
                    distill_mixed,
                    addressees,
                ),
            };
            let projects = if projects.is_empty() {
                vec![current_checkout_project()?]
            } else {
                projects
            };
            if !no_refresh {
                run_catalog_refresh(hours.clamp(48, 720), false)?;
            }
            let resolution = resolve_intents_project_filters(&projects, project_match)?;
            let aicx_home = aicx::aicx_home::ensure()?;
            let written_at = chrono::Utc::now();
            let pack = aicx::continuity::build_with_scope_at(
                &aicx_home,
                &resolution.selected,
                hours,
                distill_mixed,
                until.unwrap_or(written_at),
            )?;
            match output {
                Some(path) => {
                    let report = aicx::continuity::write_continuity_file(
                        &path,
                        &pack,
                        mode,
                        for_inject,
                        &addressees,
                        written_at,
                    )
                    .with_context(|| format!("write continuity pack {}", path.display()))?;
                    eprintln!(
                        "continuity {} {}: {} ({} bytes, {} live session(s), {} new claim(s), {} deduplicated prior claim(s), written_at={})",
                        match mode {
                            aicx::continuity::ContinuityMode::Pack => "pack",
                            aicx::continuity::ContinuityMode::Inject => "inject pack",
                            aicx::continuity::ContinuityMode::Handoff => "handoff",
                            aicx::continuity::ContinuityMode::Summary => "summary",
                        },
                        if report.appended {
                            "appended"
                        } else {
                            "written"
                        },
                        path.display(),
                        report.content.len(),
                        pack.live_sessions,
                        report.new_claims,
                        report.deduplicated_claims,
                        report.written_at
                    );
                }
                None => {
                    let rendered = aicx::continuity::render_for_targets(
                        &pack,
                        mode,
                        for_inject,
                        &addressees,
                        written_at,
                    )?;
                    print!("{rendered}");
                }
            }
        }
        Some(Commands::Tail {
            project,
            hours,
            follow,
            kind,
            filters,
        }) => {
            run_tail(
                &project,
                hours,
                follow,
                kind.as_deref(),
                filters,
                project_match,
            )?;
        }
        Some(Commands::Serve {
            transport,
            host,
            port,
            allowed_hosts,
            allow_any_host,
            auth_token,
            require_auth,
            no_require_auth,
            experimental_auto_refresh,
            refresh_interval_seconds,
            // Deprecated compatibility flag; the default is already reader-only,
            // so safety must never depend on it being passed.
            no_auto_refresh: _,
        }) => {
            validate_serve_auto_refresh_transport(transport, experimental_auto_refresh)?;
            let require_auth = require_auth && !no_require_auth;
            let auth_config = aicx::auth::load_auth_config(auth_token.as_deref(), require_auth)?;
            if matches!(transport, McpTransport::Http) && !require_auth {
                eprintln!(
                    "! Warning: --no-require-auth is retired in 0.17.1 and ignored; Bearer auth stays enforced."
                );
            }
            if matches!(transport, McpTransport::Http) && allow_any_host {
                eprintln!("! Warning: MCP HTTP Host validation disabled (--allow-any-host).");
            }
            if matches!(transport, McpTransport::Http) && experimental_auto_refresh {
                eprintln!(
                    "! Warning: EXPERIMENTAL embedded auto-refresh writer enabled — a normal HTTP MCP server is reader-only."
                );
            }
            let http_config = McpHttpConfig {
                host,
                port,
                allowed_hosts,
                allow_any_host,
            };
            let rt = tokio::runtime::Runtime::new()?;
            let lifecycle = serve_lifecycle(experimental_auto_refresh, refresh_interval_seconds);
            rt.block_on(async {
                mcp::run_transport_with_lifecycle(transport, http_config, auth_config, lifecycle)
                    .await
            })?;
        }
        Some(Commands::Search {
            query,
            project,
            hours,
            date,
            filters,
            kind,
            session,
            literal,
            context,
            no_semantic,
            evidence,
            json,
            legacy_dense,
            deep,
            rerank,
            decide,
            dialog,
            result,
            lineage,
        }) => {
            aicx::search_engine::LEGACY_DENSE_ACTIVE.with(|active| active.set(legacy_dense));
            let result_body = conv::parse_result_body_token(&result).map_err(anyhow::Error::msg)?;
            let lineage_depth =
                parse_lineage_depth(lineage.as_deref()).map_err(anyhow::Error::msg)?;
            let projection = aicx::search_engine::projection_spec_for_search(
                &aicx::search_engine::SearchProjectionFlags {
                    projects: &project,
                    hours,
                    since: filters.since.as_deref(),
                    until: filters.until.as_deref(),
                    score: filters.score,
                    frame_kind: filters.frame_kind.map(Into::into),
                    dialog,
                    result: result_body,
                    lineage_depth,
                },
            );
            run_search(SearchRunArgs {
                query: &query,
                projects: &project,
                hours,
                date: date.as_deref(),
                json,
                filters,
                kind: kind.as_deref(),
                session: session.as_deref(),
                literal,
                context: context.unwrap_or(2),
                no_semantic,
                evidence,
                deep,
                rerank,
                decide,
                project_match,
                projection,
            })?;
        }
        Some(Commands::Eval { action }) => match action {
            EvalAction::SearchQuality(args) => run_eval_search_quality(args)?,
        },
        Some(Commands::Index {
            action,
            project,
            sample,
            json,
            dry_run,
            full_rescan,
            cache_extracts: _always_on,
            semantic,
        }) => match action {
            Some(IndexAction::Status { project, json }) => {
                run_index_status(&project, json)?;
            }
            Some(IndexAction::Derive {
                project,
                all_projects,
                json,
            }) => {
                run_index_derive(&project, all_projects, json)?;
            }
            None => {
                if !dry_run {
                    warn_pending_mutation(if semantic {
                        "index --semantic"
                    } else {
                        "index"
                    });
                }
                run_index(&project, sample, json, dry_run, full_rescan, semantic)?
            }
        },
        Some(Commands::Maintain { scheduled, json }) => {
            maintenance::run_maintain(scheduled, json)?;
        }
        Some(Commands::Config { action }) => {
            cli_config::run_config(action)?;
        }
        Some(Commands::Read {
            reference,
            max_chars,
            json,
        }) => {
            run_read(&reference, max_chars, json)?;
        }
        Some(Commands::Steer {
            run_id,
            prompt_id,
            kind,
            project,
            date,
            json,
            filters,
        }) => {
            run_steer(SteerRunArgs {
                run_id: run_id.as_deref(),
                prompt_id: prompt_id.as_deref(),
                kind: kind.as_deref(),
                projects: &project,
                date: date.as_deref(),
                json,
                filters,
                project_match,
            })?;
        }
        Some(Commands::Migrate {
            dry_run,
            legacy_root,
            store_root,
            no_intent_schema,
            cards_v2,
            apply,
        }) => {
            if let Some(root) = cards_v2 {
                // Cards-v2 arm: dry-run by default, --apply writes. The
                // legacy sweep and the intent-schema scan stay out of this
                // path — it only upgrades existing cards in place.
                let cards_dry_run = !apply;
                if !cards_dry_run {
                    warn_pending_mutation("migrate --cards-v2");
                }
                aicx::legacy_archive::run_cards_v2_migration(cards_dry_run, root)?;
                return Ok(());
            }
            if !dry_run {
                warn_pending_mutation("migrate");
            }
            let manifest = aicx::legacy_archive::run_migration_with_paths(
                dry_run,
                legacy_root,
                store_root.clone(),
            )?;
            if !no_intent_schema {
                let intent_report = intents::migrate_intent_schema_dry_run_at(
                    &PathBuf::from(&manifest.store_root).join(legacy_archive::LEGACY_CARDS_DIRNAME),
                    None,
                )?;
                print_intent_schema_migration_report(&intent_report);
            }
        }
        Some(Commands::MigrateIntentSchema {
            project,
            store_root,
            dry_run,
        }) => {
            if !dry_run {
                warn_pending_mutation("migrate-intent-schema");
            }
            let report = if let Some(store_root) = store_root {
                intents::migrate_intent_schema_dry_run_at(
                    &store_root.join(legacy_archive::LEGACY_CARDS_DIRNAME),
                    project.as_deref(),
                )?
            } else {
                intents::migrate_intent_schema_dry_run(project.as_deref())?
            };
            if dry_run {
                print_intent_schema_migration_report(&report);
            }
            let json = serde_json::to_string_pretty(&report)?;
            println!("{json}");
        }
        Some(Commands::Doctor {
            rebuild_steer_index,
            fix_buckets,
            dry_run,
            rebuild_sidecars,
            prune_empty_bodies,
            migrate_identities,
            apply,
            restore_quarantine,
            yes,
            repair_runtime,
            force,
            check_dedup,
            verbose,
            smoke,
            deep,
            format,
            oracle,
        }) => {
            if repair_runtime {
                let report = aicx::doctor::repair_runtime()?;
                match format.as_str() {
                    "json" => println!("{}", serde_json::to_string_pretty(&report)?),
                    _ => print!("{}", aicx::doctor::format_runtime_repair_text(&report)),
                }
                return Ok(());
            }
            if let Some(slug) = restore_quarantine {
                let report = aicx::doctor::restore_quarantine(&slug)?;
                match format.as_str() {
                    "json" => println!("{}", serde_json::to_string_pretty(&report)?),
                    _ => print!("{}", aicx::doctor::format_restore_text(&report)),
                }
                std::process::exit(if report.failures.is_empty() { 0 } else { 1 });
            }

            let fix = rebuild_steer_index;
            let legacy_or_readonly = fix
                || fix_buckets
                || dry_run
                || rebuild_sidecars
                || prune_empty_bodies
                || migrate_identities
                || apply
                || check_dedup
                || oracle
                || deep
                || format == "json";
            if force || yes {
                let rt = tokio::runtime::Runtime::new()
                    .context("Failed to start tokio runtime for doctor cleanup")?;
                let base = aicx::aicx_home::ensure().context("Failed to resolve AICX home")?;
                let cleanup = rt.block_on(aicx::doctor::run_automated_cleanup_at(
                    &base,
                    force,
                    verbose,
                    smoke,
                    format != "json",
                ))?;
                match format.as_str() {
                    "json" => println!("{}", serde_json::to_string_pretty(&cleanup)?),
                    _ => print!("{}", aicx::doctor::format_cleanup_run_text(&cleanup)),
                }
                let failed = cleanup.applied.iter().any(|phase| phase.status != "ok");
                std::process::exit(
                    if failed || cleanup.final_report.overall == aicx::doctor::Severity::Critical {
                        1
                    } else {
                        0
                    },
                );
            }

            if !legacy_or_readonly && io::stdin().is_terminal() {
                let rt = tokio::runtime::Runtime::new()
                    .context("Failed to start tokio runtime for doctor interactive cleanup")?;
                let base = aicx::aicx_home::ensure().context("Failed to resolve AICX home")?;
                let cleanup = rt.block_on(aicx::doctor::run_interactive_cleanup_at(
                    &base, verbose, smoke,
                ))?;
                print!("{}", aicx::doctor::format_cleanup_run_text(&cleanup));
                let failed = cleanup.applied.iter().any(|phase| phase.status != "ok");
                std::process::exit(
                    if failed || cleanup.final_report.overall == aicx::doctor::Severity::Critical {
                        1
                    } else {
                        0
                    },
                );
            }

            // Surface both retired names as deprecated. Clap normalizes aliases
            // into one bool, so inspect raw argv solely to select the warning.
            if rebuild_steer_index
                && std::env::args().any(|arg| arg == "--fix" || arg == "--rebuild-steer-index")
            {
                eprintln!(
                    "aicx doctor: warning: '--fix' and '--rebuild-steer-index' are deprecated; use '--clean-retired-steer'. The old flags will be removed in v1.0."
                );
            }
            let opts = aicx::doctor::DoctorOptions {
                rebuild_steer_index,
                fix_buckets,
                dry_run,
                rebuild_sidecars,
                prune_empty_bodies,
                apply_prune_empty_bodies: apply && prune_empty_bodies,
                migrate_identities,
                apply_migrate_identities: apply && migrate_identities,
                check_dedup,
                verbose,
                smoke,
            };
            let deep_pass = doctor_needs_deep_pass(deep, oracle, &opts);
            let rt = tokio::runtime::Runtime::new()
                .context("Failed to start tokio runtime for doctor")?;
            let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let reporter: std::sync::Arc<dyn aicx::progress::Reporter> = if deep_pass {
                aicx::progress::select_reporter(format == "json")
            } else {
                std::sync::Arc::new(aicx::progress::NoopReporter)
            };
            if deep_pass {
                // Cooperative cancellation: first Ctrl-C flips the flag and
                // the run winds down cleanly between operations (read-only
                // scans are abandoned; remediations are recoverable moves
                // that either completed or never started).
                let cancel_signal = cancel.clone();
                rt.spawn(async move {
                    if tokio::signal::ctrl_c().await.is_ok() {
                        cancel_signal.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                });
            }
            let run_outcome = rt.block_on(aicx::doctor::run(
                None,
                &opts,
                deep_pass,
                reporter,
                cancel.clone(),
            ));
            let report = match run_outcome {
                Ok(Some(report)) => report,
                Ok(None) => {
                    eprintln!(
                        "aicx doctor: cancelled by operator; completed phases remain valid, \
                         quarantine moves are recoverable, nothing was left mid-write."
                    );
                    std::process::exit(130);
                }
                Err(err) => {
                    // CLI-boundary failure-as-state for doctor. Catch the
                    // historical `--prune-empty-bodies` crash class (chunk
                    // path outside aicx root) and any other run failure
                    // here so the surface stays uniform with the rest of
                    // the family (per Wave B §1.2 / Cut D2 contract).
                    let json = aicx::cli::failure::want_json_envelope(format == "json");
                    let message = format!("{err:#}");
                    let kind = if message.contains("outside aicx canonical root")
                        || message.contains("outside archive root")
                    {
                        "path_outside_aicx_root"
                    } else {
                        "doctor_run_failed"
                    };
                    let failure = aicx::cli::failure::StructuredFailure::new(
                        kind,
                        message,
                        "rerun with --verbose to see per-check details; \
                         if the path is genuinely outside ~/.aicx report it \
                         to the operator (possible archive corruption or misconfigured roots)",
                    );
                    let wrapped = aicx::cli::failure::emit_and_error("aicx doctor", json, failure);
                    return Err(wrapped);
                }
            };

            if oracle {
                let status = aicx::doctor::oracle_readiness(&report);
                if format == "json" {
                    println!("{}", serde_json::to_string_pretty(&status)?);
                } else {
                    println!("{}", status.readiness_label);
                    print!("{}", aicx::doctor::format_oracle_readiness_text(&status));
                }
                std::process::exit(match status.readiness {
                    aicx::oracle::OracleReadiness::Ready
                    | aicx::oracle::OracleReadiness::Degraded => 0,
                    aicx::oracle::OracleReadiness::UnsafeForLoctreeScope => 1,
                });
            }

            match format.as_str() {
                "json" => {
                    let json = serde_json::to_string_pretty(&report)?;
                    println!("{json}");
                }
                _ => {
                    print!("{}", aicx::doctor::format_report_text(&report, verbose));
                }
            }

            let exit_code = match report.overall {
                aicx::doctor::Severity::Critical => 1,
                _ => 0,
            };
            std::process::exit(exit_code);
        }
        Some(Commands::Health) => {
            let opts = aicx::doctor::DoctorOptions {
                rebuild_steer_index: false,
                fix_buckets: false,
                dry_run: false,
                rebuild_sidecars: false,
                prune_empty_bodies: false,
                apply_prune_empty_bodies: false,
                migrate_identities: false,
                apply_migrate_identities: false,
                check_dedup: false,
                verbose: true,
                smoke: false,
            };
            let rt = tokio::runtime::Runtime::new()
                .context("Failed to start tokio runtime for health")?;
            // Health is the bounded fast pass by contract: read-only, no
            // recursive scan, no diagnostics write, no cancellation surface.
            let report = rt
                .block_on(aicx::doctor::run(
                    None,
                    &opts,
                    false,
                    std::sync::Arc::new(aicx::progress::NoopReporter),
                    std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
                ))?
                .expect("fast health has no cancel source");
            println!("{}", serde_json::to_string_pretty(&report)?);
            std::process::exit(match report.overall {
                aicx::doctor::Severity::Critical => 1,
                _ => 0,
            });
        }
        Some(Commands::Warmup { json }) => {
            run_warmup(json)?;
        }
        None => match aicx::onboarding::maybe_first_start()? {
            aicx::onboarding::FirstStart::Opened(report) => {
                print!("{}", report.render());
            }
            aicx::onboarding::FirstStart::AlreadyConfigured => {
                Cli::command().print_help()?;
            }
        },
    }

    Ok(())
}

fn run_claims_command(command: ClaimsCommand) -> Result<()> {
    match command {
        ClaimsCommand::Extract {
            session,
            agent,
            hours,
            format,
        } => run_claims_extract(&session, agent, hours, &format),
    }
}

/// Everything the lane CLIs (claims / results / clarify) share: the session's
/// claims plus the temporal export-envelope context (P0 contract).
struct LaneSessionContext {
    canonical_id: String,
    agent: String,
    project: String,
    repo: Option<String>,
    source_files: Vec<String>,
    coverage: Option<intents::TimeCoverage>,
    warnings: Vec<String>,
    extracted_at: String,
    claims: Vec<intents::ClaimRecord>,
    user_intents: Vec<intents::UserIntentLine>,
}

impl LaneSessionContext {
    /// Wrap a lane payload in the machine-export envelope (schema_version,
    /// absolute generated_at, time coverage, timezone assumptions, warnings).
    /// `role_filter` declares which roles fed the payload: the claim-only
    /// lanes pass `agent_only`, the unified report passes `all`.
    fn envelope<T: serde::Serialize>(
        &self,
        mode: &str,
        role_filter: &str,
        payload: T,
    ) -> intents::LaneExport<T> {
        intents::LaneExport {
            schema_version: intents::LANE_SCHEMA_VERSION.to_string(),
            generated_at: self.extracted_at.clone(),
            project: self.project.clone(),
            repo: self.repo.clone(),
            session_id: Some(self.canonical_id.clone()),
            source_time_coverage: self.coverage.clone(),
            source_files: self.source_files.clone(),
            extraction_mode: mode.to_string(),
            role_filter: role_filter.to_string(),
            timezone_assumptions: intents::UTC_TIMEZONE_ASSUMPTION.to_string(),
            warnings: self.warnings.clone(),
            payload,
        }
    }
}

/// Build the lane-export [`intents::TimeCoverage`] from source timestamps:
/// earliest..latest, normalized to UTC and rendered RFC3339 with a literal
/// `Z` suffix. The envelope declares UTC (`timezone_assumptions`), so the
/// coverage bounds must never carry a local offset. Generic over the input
/// zone so the normalization itself is exercisable in tests.
fn lane_time_coverage<Tz: TimeZone>(
    timestamps: impl IntoIterator<Item = DateTime<Tz>>,
) -> Option<intents::TimeCoverage> {
    let mut earliest: Option<DateTime<Utc>> = None;
    let mut latest: Option<DateTime<Utc>> = None;
    for ts in timestamps {
        let ts = ts.with_timezone(&Utc);
        earliest = Some(earliest.map_or(ts, |cur| cur.min(ts)));
        latest = Some(latest.map_or(ts, |cur| cur.max(ts)));
    }
    let render = |t: DateTime<Utc>| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    earliest.zip(latest).map(|(a, b)| intents::TimeCoverage {
        earliest: render(a),
        latest: render(b),
    })
}

/// Locate a session (catalog-first, zero body reads), parse exactly the one
/// resolved source, and run Lane 2 claim extraction with full temporal
/// metadata. Shared by claims/results/clarify.
fn load_session_claims(
    session: &str,
    agent: Option<String>,
    hours: u64,
) -> Result<LaneSessionContext> {
    let home = aicx::os_user_home().context("No home dir")?;
    let agent_str = match agent {
        Some(a) => a,
        None => sessions::find_session_by_id(&home, session)
            .map(|s| s.agent.clone())
            .context("could not infer agent from session id; pass --agent")?,
    };
    let extract_agent = ExtractAgent::from_str(&agent_str).with_context(|| {
        format!(
            "unknown agent '{agent_str}' (claude|codex|cursor|gemini|junie|grok|kimi|copilot|omp)"
        )
    })?;

    let (_catalog, resolved, _stats) = resolve_extract_session(extract_agent, &home, session)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let canonical_id = resolved.source.source_id.clone();

    let handle = source_handle_for_file(
        extract_agent,
        &resolved.source.source_id,
        resolved.source.logical_session_id.clone(),
        &resolved.source.path,
    )?;
    // Claims / results / clarify lanes read every role and kind: full view,
    // still one `ProjectionSpec`, never a bare `true`.
    let entries = parse_selected_source_once(&handle, &ProjectionSpec::full(), Utc::now())?;
    if entries.is_empty() {
        anyhow::bail!(
            "no entries for session '{session}' (agent {agent_str}, source {}); the source parsed empty within --hours {hours}",
            resolved.source.path.display(),
        );
    }

    // Project = last path segment of the recorded cwd, else agent/id.
    let repo = entries
        .iter()
        .find_map(|e| e.cwd.as_deref())
        .map(String::from);
    let project = repo
        .as_deref()
        .and_then(|c| c.trim_end_matches('/').rsplit('/').find(|s| !s.is_empty()))
        .map(String::from)
        .unwrap_or_else(|| format!("{agent_str}/{canonical_id}"));

    let extracted_at = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    let coverage = lane_time_coverage(entries.iter().map(|e| e.timestamp));
    let source_files = vec![resolved.source.path.display().to_string()];

    // Role filtering happens HERE, at the source build — not only inside the
    // lane stages (which re-guard as defense in depth, using the SAME shared
    // predicates). enumerate() runs BEFORE the filter so `source_ref` indices
    // keep pointing at positions in the full entry stream. Lane 1 takes the
    // strict user allowlist, Lane 2 the agent predicate — system/tool rows
    // enter neither lane.
    let to_source = |i: usize, e: &timeline::TimelineEntry| intents::ClaimSource {
        role: e.role.clone(),
        text: e.message.clone(),
        project: project.clone(),
        session_id: canonical_id.clone(),
        agent: Some(e.agent.clone()),
        source_ref: format!("{}#{i}", e.timestamp.to_rfc3339()),
        timestamp: Some(e.timestamp.to_rfc3339()),
        timestamp_partial: e.timestamp_source.is_some(),
    };
    let claim_sources: Vec<intents::ClaimSource> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| intents::is_agent_role(&e.role))
        .map(|(i, e)| to_source(i, e))
        .collect();
    // Lane 1 reuses the SAME harness-noise gate as `--conversation` denoising:
    // a "user"-role row that is really an injected skill body, `! command`
    // stdout, or a hook reminder must never feed the human-intent lane.
    let user_sources: Vec<intents::ClaimSource> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            intents::is_user_role(&e.role)
                && !sources::is_harness_injected_noise(&e.role, &e.message)
        })
        .map(|(i, e)| to_source(i, e))
        .collect();

    let claims = intents::extract_claims(&claim_sources, &extracted_at);
    let user_intents = intents::extract_user_intent_lines(&user_sources, &extracted_at);

    let mut warnings = Vec::new();
    let partial = claims.iter().filter(|c| c.timestamp_partial).count();
    if partial > 0 {
        warnings.push(format!(
            "{partial} claim(s) carry a partial/inferred source timestamp"
        ));
    }
    if source_files.is_empty() {
        warnings.push("source session file not resolved; provenance is session-id only".into());
    }

    Ok(LaneSessionContext {
        canonical_id,
        agent: agent_str,
        project,
        repo,
        source_files,
        coverage,
        warnings,
        extracted_at,
        claims,
        user_intents,
    })
}

fn run_claims_extract(
    session: &str,
    agent: Option<String>,
    hours: u64,
    format: &str,
) -> Result<()> {
    let ctx = load_session_claims(session, agent, hours)?;
    match format {
        "summary" => {
            println!(
                "{} claim(s) from session {} ({})",
                ctx.claims.len(),
                ctx.canonical_id,
                ctx.agent
            );
            for c in &ctx.claims {
                let flag = if c.risk_flags.is_empty() {
                    ""
                } else {
                    " [HIGH-RISK]"
                };
                println!(
                    "- {} (unverified){}: {}",
                    c.claim_type.label(),
                    flag,
                    truncate_table_cell(&c.claim_text, 90)
                );
            }
        }
        _ => {
            let export = ctx.envelope("claims", "agent_only", &ctx.claims);
            println!("{}", serde_json::to_string_pretty(&export)?);
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct ResultsPayload {
    claims: Vec<intents::ClaimRecord>,
    results: Vec<intents::ResultRecord>,
}

fn run_results_command(command: ResultsCommand) -> Result<()> {
    match command {
        ResultsCommand::Collect {
            session,
            agent,
            hours,
            repo,
            format,
        } => run_results_collect(&session, agent, hours, repo, &format),
    }
}

/// Lane 3 chain shared by `results collect` and `clarify`: extract claims,
/// collect artifact evidence against the repo, fold it into verification.
fn collect_and_verify(
    session: &str,
    agent: Option<String>,
    hours: u64,
    repo: Option<PathBuf>,
) -> Result<(LaneSessionContext, PathBuf, Vec<intents::ResultRecord>)> {
    let mut ctx = load_session_claims(session, agent, hours)?;
    let repo_root = match repo {
        Some(p) => p,
        None => std::env::current_dir().context("cannot resolve current dir; pass --repo")?,
    };
    let results = intents::collect_artifact_evidence(&ctx.claims, &repo_root, &ctx.extracted_at);
    intents::verify_claims(&mut ctx.claims, &results);
    Ok((ctx, repo_root, results))
}

fn run_results_collect(
    session: &str,
    agent: Option<String>,
    hours: u64,
    repo: Option<PathBuf>,
    format: &str,
) -> Result<()> {
    let (ctx, repo_root, results) = collect_and_verify(session, agent, hours, repo)?;
    match format {
        "summary" => {
            println!(
                "{} claim(s), {} evidence result(s) against {}",
                ctx.claims.len(),
                results.len(),
                repo_root.display()
            );
            for c in &ctx.claims {
                println!(
                    "- [{}] {}: {}",
                    format!("{:?}", c.verification_status).to_lowercase(),
                    c.claim_type.label(),
                    truncate_table_cell(&c.claim_text, 80)
                );
            }
        }
        _ => {
            let export = ctx.envelope(
                "results",
                "agent_only",
                ResultsPayload {
                    claims: ctx.claims.clone(),
                    results,
                },
            );
            println!("{}", serde_json::to_string_pretty(&export)?);
        }
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct ClarifyPayload {
    fractures: Vec<intents::ContractFracture>,
    questions: Vec<intents::ClarifyQuestion>,
}

fn run_clarify(
    session: &str,
    agent: Option<String>,
    hours: u64,
    repo: Option<PathBuf>,
    max: usize,
    format: &str,
) -> Result<()> {
    let (ctx, _repo_root, _results) = collect_and_verify(session, agent, hours, repo)?;
    let fractures = intents::detect_fractures(&ctx.claims);
    let questions = intents::generate_clarify(&fractures, max);
    match format {
        "json" => {
            let export = ctx.envelope(
                "clarify",
                "agent_only",
                ClarifyPayload {
                    fractures,
                    questions,
                },
            );
            println!("{}", serde_json::to_string_pretty(&export)?);
        }
        _ => {
            println!("# Clarify — session {}\n", ctx.canonical_id);
            println!("- generated_at: {}", ctx.extracted_at);
            println!("- fractures: {}", fractures.len());
            println!("- questions: {} (cap 5)\n", questions.len());
            if questions.is_empty() {
                println!("No unresolved decisions — no contradicted or unbacked claims found.");
            }
            for (i, q) in questions.iter().enumerate() {
                println!("## {}. {}\n", i + 1, q.question);
                println!("why now: {}\n", q.why_now);
                for fact in &q.known_facts {
                    println!("- {fact}");
                }
                println!();
                for opt in &q.options {
                    println!("  {opt}");
                }
                println!("\n  default: {}", q.default_recommendation);
                println!("  cost of not deciding: {}\n", q.cost_of_not_deciding);
            }
        }
    }
    Ok(())
}

fn run_sessions_command(
    command: SessionsCommand,
    project_match: legacy_archive::ProjectMatchMode,
) -> Result<()> {
    match command {
        SessionsCommand::Current { json } => run_sessions_current(json),
        SessionsCommand::List {
            cwd,
            project,
            agent,
            since,
            all,
            limit,
            format,
            json,
        } => {
            let format = if json { "json".to_string() } else { format };
            run_sessions_list(
                cwd,
                agent,
                since,
                all,
                limit,
                &format,
                Some((project, project_match)),
            )
        }
        SessionsCommand::Show {
            session_id,
            format,
            json,
        } => {
            let format = if json { "json".to_string() } else { format };
            run_session_show(session_id, &format)
        }
        SessionsCommand::Report {
            session_id,
            agent,
            hours,
            repo,
            max,
            format,
        } => run_session_report(&session_id, agent, hours, repo, max, &format),
    }
}

#[derive(Debug, Clone, Serialize)]
struct CurrentSessionPayload {
    session_id: String,
    source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    repo_path: Option<String>,
}

#[derive(serde::Serialize)]
struct SessionReportPayload {
    user_intents: Vec<intents::UserIntentLine>,
    claims: Vec<intents::ClaimRecord>,
    results: Vec<intents::ResultRecord>,
    fractures: Vec<intents::ContractFracture>,
    questions: Vec<intents::ClarifyQuestion>,
}

/// Unified per-session truth report: all five lanes in one rendering, so an
/// agent (or operator) entering a repo can answer in one pass — what the human
/// wanted, what the agent claimed, what evidence verified, what is
/// fake-complete, and what decision is still open.
fn run_session_report(
    session: &str,
    agent: Option<String>,
    hours: u64,
    repo: Option<PathBuf>,
    max: usize,
    format: &str,
) -> Result<()> {
    let (ctx, repo_root, results) = collect_and_verify(session, agent, hours, repo)?;
    let fractures = intents::detect_fractures(&ctx.claims);
    let questions = intents::generate_clarify(&fractures, max);
    if format == "json" {
        let export = ctx.envelope(
            "report",
            "all",
            SessionReportPayload {
                user_intents: ctx.user_intents.clone(),
                claims: ctx.claims.clone(),
                results,
                fractures,
                questions,
            },
        );
        println!("{}", serde_json::to_string_pretty(&export)?);
        return Ok(());
    }

    println!(
        "# Session truth report — {} ({})\n",
        ctx.canonical_id, ctx.agent
    );
    println!("- project: {}", ctx.project);
    println!("- repo evidence root: {}", repo_root.display());
    println!("- generated_at: {} (UTC)", ctx.extracted_at);
    if let Some(c) = &ctx.coverage {
        println!("- source time coverage: {} .. {}", c.earliest, c.latest);
    }
    for w in &ctx.warnings {
        println!("- warning: {w}");
    }

    println!("\n## Lane 1 — human intent ({})\n", ctx.user_intents.len());
    if ctx.user_intents.is_empty() {
        println!(
            "(no classified user intent lines; raw user text may still carry direction — see `aicx extract <agent> --session <id> --conversation --user-only`)"
        );
    }
    for ui in &ctx.user_intents {
        println!(
            "- [{}] {} — {}",
            ui.entry_type,
            ui.timestamp.as_deref().unwrap_or("(no timestamp)"),
            truncate_table_cell(&ui.raw_text, 100)
        );
    }

    println!(
        "\n## Lanes 2-3 — agent claims vs evidence ({})\n",
        ctx.claims.len()
    );
    for c in &ctx.claims {
        let status = format!("{:?}", c.verification_status).to_lowercase();
        let flag = if c.risk_flags.is_empty() {
            ""
        } else {
            " [HIGH-RISK]"
        };
        println!(
            "- [{status}]{flag} {}: {}",
            c.claim_type.label(),
            truncate_table_cell(&c.claim_text, 90)
        );
    }
    let fake_complete: Vec<_> = ctx
        .claims
        .iter()
        .filter(|c| {
            matches!(
                c.verification_status,
                intents::VerificationStatus::Contradicted
            ) || (!c.risk_flags.is_empty()
                && !matches!(c.verification_status, intents::VerificationStatus::Verified))
        })
        .collect();
    println!("\n### Fake-complete candidates ({})\n", fake_complete.len());
    for c in &fake_complete {
        println!(
            "- {}: {}",
            c.claim_type.label(),
            truncate_table_cell(&c.claim_text, 90)
        );
    }

    println!("\n## Lane 4 — contract fractures ({})\n", fractures.len());
    for f in &fractures {
        println!(
            "- [{:?}] {} — promised: {} | runtime: {}",
            f.severity,
            f.claim_id,
            truncate_table_cell(&f.promised_surface, 60),
            truncate_table_cell(&f.runtime_surface, 60)
        );
    }

    println!(
        "\n## Lane 5 — clarify ({} question(s), cap 5)\n",
        questions.len()
    );
    if questions.is_empty() {
        println!("No unresolved human decisions detected from this session's claims.");
    }
    for (i, q) in questions.iter().enumerate() {
        println!("{}. {}", i + 1, q.question);
        for opt in &q.options {
            println!("   {opt}");
        }
        println!("   default: {}", q.default_recommendation);
    }
    Ok(())
}

fn run_session_show(session_id: String, format: &str) -> Result<()> {
    let home = aicx::os_user_home().context("No home dir")?;
    let Some(info) = sessions::find_session_by_id(&home, &session_id) else {
        anyhow::bail!("no session found matching id '{session_id}'");
    };
    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&info)?),
        _ => {
            let ts = |t: Option<chrono::DateTime<Utc>>| {
                t.map(|t| t.to_rfc3339())
                    .unwrap_or_else(|| "(unknown)".to_string())
            };
            println!("# Session {}\n", info.session_id);
            println!("- agent: {}", info.agent);
            println!("- project: {}", info.project.as_deref().unwrap_or("-"));
            println!("- repo: {}", info.repo_path.as_deref().unwrap_or("-"));
            println!("- started: {}", ts(info.started_at));
            println!("- updated: {}", ts(info.updated_at));
            println!(
                "- messages: {} ({} user / {} agent)",
                info.message_count, info.user_message_count, info.agent_message_count
            );
            println!("- association: {:?}", info.association);
            println!("- temporal_confidence: {:?}", info.temporal_confidence);
            println!("- source: {}", info.source_path.display());
            if let Some(t) = &info.title {
                println!("- title: {t}");
            }
            println!(
                "\n## extract\n\n    aicx extract {} --session {} --conversation",
                info.agent, info.session_id
            );
        }
    }
    Ok(())
}

const CURRENT_SESSION_ENV_KEYS: &[(&str, Option<&str>)] = &[
    ("AICX_SESSION_ID", None),
    ("CODEX_THREAD_ID", Some("codex")),
    ("CODEX_SESSION_ID", Some("codex")),
    ("CLAUDE_SESSION_ID", Some("claude")),
    ("CLAUDE_CODE_SESSION_ID", Some("claude")),
    ("CURSOR_CONVERSATION_ID", Some("cursor")),
    ("GEMINI_SESSION_ID", Some("gemini")),
    ("AGY_SESSION_ID", Some("agy")),
    ("ANTIGRAVITY_SESSION_ID", Some("agy")),
    ("ANTIGRAVITY_CONVERSATION_ID", Some("agy")),
    ("JUNIE_SESSION_ID", Some("junie")),
    ("KIMI_SESSION_ID", Some("kimi")),
    ("COPILOT_SESSION_ID", Some("copilot")),
    ("OMP_SESSION_ID", Some("omp")),
    ("PI_SESSION_ID", Some("omp")),
    ("GROK_SESSION_ID", Some("grok")),
    ("GROK_THREAD_ID", Some("grok")),
];

fn run_sessions_current(json: bool) -> Result<()> {
    let current = current_session_from_env()
        .or_else(current_session_from_agy_active)
        .or_else(current_session_from_grok_active)
        .or_else(|| current_session_from_disk().ok().flatten());
    let Some(current) = current else {
        anyhow::bail!(
            "could not resolve current session id from env or recent sessions for this cwd"
        );
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&current)?);
    } else {
        println!("{}", current.session_id);
    }
    Ok(())
}

fn current_session_from_env() -> Option<CurrentSessionPayload> {
    current_session_from_env_lookup(|key| std::env::var(key).ok())
}

/// When running inside Antigravity (`ANTIGRAVITY_AGENT`, `ANTIGRAVITY_APP_DATA_DIR`,
/// or `ANTIGRAVITY_CLI_ALIAS` set in env), prefer the newest `agy` conversation DB
/// for the current checkout before falling back to the cross-agent disk scan.
fn current_session_from_agy_active() -> Option<CurrentSessionPayload> {
    let agy_env_present = [
        "ANTIGRAVITY_AGENT",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_CLI_ALIAS",
    ]
    .iter()
    .any(|key| {
        std::env::var(key)
            .ok()
            .is_some_and(|val| !val.trim().is_empty())
    });
    if !agy_env_present {
        return None;
    }
    let home = aicx::os_user_home()?;
    let here = std::env::current_dir().ok()?.to_string_lossy().into_owned();
    let since_dt = Utc::now() - chrono::Duration::days(7);
    let modified_after = std::time::SystemTime::UNIX_EPOCH
        + std::time::Duration::from_secs(since_dt.timestamp().max(0) as u64);
    let mut roots = aicx::session_catalog::agy_session_roots(&home);
    if let Ok(app_data) = std::env::var("ANTIGRAVITY_APP_DATA_DIR") {
        let trimmed = app_data.trim();
        if !trimmed.is_empty() {
            let conv_root = PathBuf::from(trimmed).join("conversations");
            if !roots.contains(&conv_root) {
                roots.insert(0, conv_root);
            }
        }
    }
    let mut discovered = Vec::new();
    for root in roots {
        discovered.extend(sessions::discover_agy_sessions(
            &root,
            Some(modified_after),
            Some(&here),
        ));
    }
    let mut selected =
        sessions::select_sessions(discovered, Some(&here), Some("agy"), Some(since_dt), 1);
    let info = selected.pop()?;
    Some(CurrentSessionPayload {
        session_id: info.session_id,
        source: "agy:active-conversations".to_string(),
        agent: Some("agy".to_string()),
        repo_path: info.repo_path,
    })
}

/// Grok explicitly tracks the live session (with cwd) in ~/.grok/active_sessions.json.
/// This gives a reliable "current" even if the transcript jsonl files use a different
/// shape than codex rollouts (chat_history etc. don't always have session_meta).
fn current_session_from_grok_active() -> Option<CurrentSessionPayload> {
    let home = aicx::os_user_home()?;
    let active_path = home.join(".grok").join("active_sessions.json");
    let content = std::fs::read_to_string(&active_path).ok()?;
    let active: Vec<serde_json::Value> = serde_json::from_str(&content).ok()?;
    let here = std::env::current_dir().ok()?.to_string_lossy().into_owned();
    for entry in active {
        if let Some(cwd) = entry.get("cwd").and_then(|v| v.as_str())
            && cwd == here
            && let Some(id) = entry.get("session_id").and_then(|v| v.as_str())
            && !id.trim().is_empty()
        {
            return Some(CurrentSessionPayload {
                session_id: id.trim().to_string(),
                source: "grok:active_sessions.json".to_string(),
                agent: Some("grok".to_string()),
                repo_path: Some(cwd.to_string()),
            });
        }
    }
    None
}

fn current_session_from_env_lookup(
    mut get: impl FnMut(&str) -> Option<String>,
) -> Option<CurrentSessionPayload> {
    for (key, agent) in CURRENT_SESSION_ENV_KEYS {
        let Some(value) = get(key).map(|value| value.trim().to_string()) else {
            continue;
        };
        if value.is_empty() {
            continue;
        };
        return Some(CurrentSessionPayload {
            session_id: value,
            source: format!("env:{key}"),
            agent: agent.map(str::to_string),
            repo_path: None,
        });
    }
    if let Some(raw) = get("ANTIGRAVITY_SOURCE_METADATA")
        && let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        let conv_id = parsed
            .pointer("/tool/conversationId")
            .or_else(|| parsed.pointer("/conversationId"))
            .or_else(|| parsed.pointer("/sessionId"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(id) = conv_id {
            return Some(CurrentSessionPayload {
                session_id: id.to_string(),
                source: "env:ANTIGRAVITY_SOURCE_METADATA".to_string(),
                agent: Some("agy".to_string()),
                repo_path: None,
            });
        }
    }
    None
}

fn current_session_from_disk() -> Result<Option<CurrentSessionPayload>> {
    let home = aicx::os_user_home().context("No home dir")?;
    let here = std::env::current_dir()?.to_string_lossy().into_owned();
    let since_dt = Utc::now() - chrono::Duration::days(7);
    let modified_after = std::time::SystemTime::UNIX_EPOCH
        + std::time::Duration::from_secs(since_dt.timestamp().max(0) as u64);

    let mut discovered = Vec::new();
    discovered.extend(sessions::discover_claude_sessions(
        &home.join(".claude").join("projects"),
        Some(modified_after),
        Some(&here),
    ));
    discovered.extend(sessions::discover_codex_sessions(
        &home.join(".codex").join("sessions"),
        Some(modified_after),
    ));
    discovered.extend(sessions::discover_cursor_sessions(
        &home.join(".cursor").join("projects"),
        Some(modified_after),
        Some(&here),
    ));
    discovered.extend(sessions::discover_gemini_sessions(
        &home.join(".gemini").join("tmp"),
        Some(modified_after),
        Some(&here),
    ));
    discovered.extend(sessions::discover_junie_sessions(
        &home.join(".junie").join("sessions"),
        Some(modified_after),
    ));
    discovered.extend(sessions::discover_grok_sessions(
        &home.join(".grok").join("sessions"),
        Some(modified_after),
        Some(&here),
    ));

    discovered.extend(sessions::discover_copilot_sessions(
        &aicx::session_catalog::copilot_session_root(&home),
        Some(modified_after),
        Some(&here),
    ));
    for root in aicx::session_catalog::omp_session_roots(&home) {
        discovered.extend(sessions::discover_omp_sessions(
            &root,
            Some(modified_after),
            Some(&here),
        ));
    }
    for root in aicx::session_catalog::agy_session_roots(&home) {
        discovered.extend(sessions::discover_agy_sessions(
            &root,
            Some(modified_after),
            Some(&here),
        ));
    }

    // Only sessions that can be tied to this checkout. Kimi stores no cwd,
    // and its workspace slug is not a path, so it is not a candidate here.
    // A `[kimi/...]` commit supplies KIMI_SESSION_ID instead of borrowing
    // another project's transcript.
    let mut selected = sessions::select_sessions(discovered, Some(&here), None, Some(since_dt), 1);
    let Some(info) = selected.pop() else {
        return Ok(None);
    };
    Ok(Some(CurrentSessionPayload {
        session_id: info.session_id,
        source: "disk:newest-cwd".to_string(),
        agent: Some(info.agent),
        repo_path: info.repo_path,
    }))
}

fn parse_since_date(s: &str) -> Result<DateTime<Utc>> {
    let nd = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .with_context(|| format!("invalid --since date '{s}' (expected YYYY-MM-DD)"))?;
    // NaiveTime::MIN is midnight — no panicking unwrap path.
    Ok(nd.and_time(chrono::NaiveTime::MIN).and_utc())
}

fn run_sessions_list(
    cwd_only: bool,
    agent: Option<String>,
    since: Option<String>,
    all: bool,
    limit: usize,
    format: &str,
    project: Option<(Vec<String>, legacy_archive::ProjectMatchMode)>,
) -> Result<()> {
    let agent = agent.map(|name| {
        ExtractAgent::from_str(&name).map_or(name.clone(), |agent| agent.label().to_owned())
    });
    // Recency window: default to the last 30 days so the scan stays fast on
    // large histories; --since sets it explicitly, --all scans everything.
    let since_dt: Option<DateTime<Utc>> = if all {
        None
    } else if let Some(s) = &since {
        Some(parse_since_date(s)?)
    } else {
        Some(Utc::now() - chrono::Duration::days(30))
    };
    // Cheap mtime pre-filter mirrors the window so old files are skipped before
    // the expensive full parse.
    let modified_after: Option<std::time::SystemTime> = since_dt.map(|dt| {
        let secs = dt.timestamp().max(0) as u64;
        std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs)
    });

    // Resolve cwd BEFORE discovery: Claude encodes the cwd in its project dir
    // name, so passing it down lets discovery prune non-matching dirs without
    // reading a single file — the fast path for `--cwd`.
    let here = if cwd_only {
        Some(std::env::current_dir()?.to_string_lossy().into_owned())
    } else {
        None
    };

    let home = aicx::source_path::discovery_home().context("No source home")?;
    // Gate discovery by --agent so e.g. `--agent gemini` scans only gemini
    // instead of reading every claude+codex file and filtering afterwards.
    let want_agent = agent.as_deref();
    let mut discovered = Vec::new();
    if want_agent.is_none_or(|a| a == "claude") {
        discovered.extend(sessions::discover_claude_sessions(
            &home.join(".claude").join("projects"),
            modified_after,
            here.as_deref(),
        ));
    }
    if want_agent.is_none_or(|a| a == "codex") {
        discovered.extend(sessions::discover_codex_sessions(
            &home.join(".codex").join("sessions"),
            modified_after,
        ));
    }
    if want_agent.is_none_or(|a| a == "cursor" || a == "cursor-agent") {
        discovered.extend(sessions::discover_cursor_sessions(
            &home.join(".cursor").join("projects"),
            modified_after,
            here.as_deref(),
        ));
    }
    if want_agent.is_none_or(|a| a == "gemini") {
        discovered.extend(sessions::discover_gemini_sessions(
            &home.join(".gemini").join("tmp"),
            modified_after,
            here.as_deref(),
        ));
    }
    if want_agent.is_none_or(|a| a == "grok") {
        discovered.extend(sessions::discover_grok_sessions(
            &home.join(".grok").join("sessions"),
            modified_after,
            here.as_deref(),
        ));
    }
    if want_agent.is_none_or(|a| a == "junie") {
        // Junie has no cwd in its dir layout (the dir name is a timestamp), so
        // there is no pre-read prune; select_sessions applies the --cwd filter
        // against the recorded CurrentDirectoryUpdatedEvent cwd afterwards.
        discovered.extend(sessions::discover_junie_sessions(
            &home.join(".junie").join("sessions"),
            modified_after,
        ));
    }
    if want_agent.is_none_or(|a| a == "kimi") {
        // Kimi encodes the workspace in the `wd_<slug>_<hex>` grandparent
        // dir; the slug is lossy (dashes inside path components), so --cwd
        // filtering stays on the post-discovery select_sessions pass.
        discovered.extend(sessions::discover_kimi_sessions(
            &home.join(".kimi-code").join("sessions"),
            modified_after,
        ));
    }

    if want_agent.is_none_or(|a| ExtractAgent::from_str(a) == Some(ExtractAgent::Copilot)) {
        discovered.extend(sessions::discover_copilot_sessions(
            &aicx::session_catalog::copilot_session_root(&home),
            modified_after,
            here.as_deref(),
        ));
    }
    if want_agent.is_none_or(|a| ExtractAgent::from_str(a) == Some(ExtractAgent::Omp)) {
        for root in aicx::session_catalog::omp_session_roots(&home) {
            discovered.extend(sessions::discover_omp_sessions(
                &root,
                modified_after,
                here.as_deref(),
            ));
        }
    }
    if want_agent.is_none_or(|a| ExtractAgent::from_str(a) == Some(ExtractAgent::Agy)) {
        for root in aicx::session_catalog::agy_session_roots(&home) {
            discovered.extend(sessions::discover_agy_sessions(
                &root,
                modified_after,
                here.as_deref(),
            ));
        }
    }

    let scanned = discovered.len();
    let project_filters = project
        .as_ref()
        .map(|(filters, _)| filters)
        .filter(|filters| !filters.is_empty());
    let mut selected = sessions::select_sessions(
        discovered,
        here.as_deref(),
        agent.as_deref(),
        since_dt,
        if project_filters.is_some() { 0 } else { limit },
    );
    if let Some((filters, project_match)) = project.as_ref()
        && !filters.is_empty()
    {
        let aicx_home = aicx::aicx_home::ensure()?;
        let resolved = aicx::mcp_session::resolve_session_project_filters(
            filters,
            &selected,
            &aicx_home,
            *project_match,
        )
        .map_err(|error| anyhow::anyhow!("{error}"))?;
        selected.retain(|session| aicx::mcp_session::session_matches_project(session, &resolved));
        if limit > 0 && selected.len() > limit {
            selected.truncate(limit);
        }
        if selected.is_empty() {
            eprintln!(
                "aicx: sessions: scanned={scanned}; matched=0 for project filter {} — this is a project miss, not a missing source tree",
                filters.join(",")
            );
        }
    }

    match format {
        "json" => println!("{}", serde_json::to_string_pretty(&selected)?),
        _ => {
            if selected.is_empty() {
                eprintln!("No sessions found.");
                return Ok(());
            }
            let session_width = selected
                .iter()
                .map(|s| s.session_id.chars().count())
                .max()
                .unwrap_or(0)
                .max("SESSION".len());
            println!(
                "{:<session_width$}  {:<6}  {:<18}  {:<18}  {:<20}  {:>8}  USR",
                "SESSION", "AGENT", "PROJECT", "PATH", "UPDATED (TZ)", "MSGS"
            );
            for s in &selected {
                let sid = session_id_table_value(&s.session_id);
                let project = session_project_label(s);
                let user = session_user_label(s);
                let path = s
                    .repo_path
                    .as_deref()
                    .map(compact_repo_path)
                    .unwrap_or_else(|| "-".to_string());
                let updated = s
                    .updated_at
                    .map(format_session_table_time)
                    .unwrap_or_else(|| "(no timestamp)".to_string());
                let messages = format!("{}({}u)", s.message_count, s.user_message_count);
                println!(
                    "{:<session_width$}  {:<6}  {:<18}  {:<18}  {:<20}  {:>8}  {}",
                    sid,
                    s.agent,
                    truncate_table_cell(&project, 18),
                    truncate_table_cell(&path, 18),
                    updated,
                    messages,
                    user,
                );
            }
        }
    }
    Ok(())
}

/// Full session id for the sessions table. This command is the operator's
/// discovery surface for copy/pasting ids into `show`, `report`, and `extract`.
fn session_id_table_value(id: &str) -> String {
    id.to_string()
}

fn session_project_label(session: &sessions::SessionInfo) -> String {
    session.project.clone().unwrap_or_else(|| "-".to_string())
}

fn compact_repo_path(path: &str) -> String {
    let normalized = if let Some(home) =
        aicx::os_user_home().and_then(|path| path.into_os_string().into_string().ok())
        && let Some(stripped) = path.strip_prefix(&format!("{home}/"))
    {
        format!("~/{stripped}")
    } else {
        path.to_string()
    };

    let Some(stripped) = normalized.strip_prefix("~/") else {
        return normalized;
    };
    let parts = stripped
        .split('/')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>();
    if parts.len() < 3 {
        return normalized;
    }
    let mut compact = String::from("~");
    for part in &parts[..parts.len() - 1] {
        compact.push('/');
        compact.push(part.chars().next().unwrap_or('-'));
    }
    compact.push('/');
    compact.push_str(parts.last().copied().unwrap_or("-"));
    compact
}

fn session_user_label(session: &sessions::SessionInfo) -> String {
    session
        .repo_path
        .as_deref()
        .and_then(user_from_users_path)
        .unwrap_or_else(|| "-".to_string())
}

fn user_from_users_path(path: &str) -> Option<String> {
    let mut parts = Path::new(path).components().peekable();
    while let Some(component) = parts.next() {
        if component.as_os_str().to_string_lossy() == "Users"
            && let Some(user) = parts.next()
        {
            let user = user.as_os_str().to_string_lossy();
            if !user.is_empty() {
                return Some(user.to_string());
            }
        }
    }
    None
}

fn format_session_table_time(time: DateTime<Utc>) -> String {
    format!("{}(+0)", time.format("%Y-%m-%dT%H:%M"))
}

/// Char-boundary-safe cell truncation for table output (never byte-slices a
/// multibyte char — that path panics, cf. the thread-index UTF-8 crash).
fn truncate_table_cell(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let clipped: String = s.chars().take(max.saturating_sub(1)).collect();
        format!("{clipped}…")
    }
}

fn run_sources_command(command: SourcesCommands) -> Result<()> {
    match command {
        SourcesCommands::Protect {
            root,
            backend,
            apply,
            initial_snapshot,
            no_gitignore,
        } => run_source_protect(root, backend, apply, initial_snapshot, no_gitignore),
    }
}

fn run_source_protect(
    root: PathBuf,
    backend: SourceProtectionBackend,
    apply: bool,
    initial_snapshot: bool,
    no_gitignore: bool,
) -> Result<()> {
    let root = root
        .canonicalize()
        .with_context(|| format!("source root does not exist: {}", root.display()))?;
    if !root.is_dir() {
        anyhow::bail!("source root must be a directory: {}", root.display());
    }

    let git_dir = root.join(".git");
    let already_protected = git_dir.is_dir();
    let will_init_git = matches!(backend, SourceProtectionBackend::GitLocal) && !already_protected;
    let will_write_gitignore =
        matches!(backend, SourceProtectionBackend::GitLocal) && !no_gitignore;

    println!("=== Source Protection Plan ===");
    println!("Root: {}", root.display());
    println!("Backend: {}", backend.as_str());
    println!("Mode: {}", if apply { "apply" } else { "dry-run" });
    println!(
        "Status: {}",
        if already_protected {
            "source root protected"
        } else {
            "unprotected source material"
        }
    );
    println!(
        "Create local .git: {}",
        if will_init_git { "yes" } else { "no" }
    );
    println!(
        "Add safe .gitignore suggestions: {}",
        if will_write_gitignore { "yes" } else { "no" }
    );
    println!("Create remote: no (AICX never configures a remote by default)");
    println!(
        "Initial local snapshot: {}",
        if initial_snapshot { "yes" } else { "no" }
    );

    if !apply {
        println!();
        println!("Dry run only. Re-run with --apply to modify this source root.");
        return Ok(());
    }

    match backend {
        SourceProtectionBackend::GitLocal => {
            if will_init_git {
                run_git(&root, &["init"])?;
            }
            if will_write_gitignore {
                add_source_protection_gitignore(&root)?;
            }
            if initial_snapshot {
                create_initial_source_snapshot(&root)?;
            }
        }
    }

    println!("source root protected: {}", root.display());
    println!("remote configured: no");
    Ok(())
}

fn run_git(root: &Path, args: &[&str]) -> Result<()> {
    let output = aicx::git_env::git_command_isolated()
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .with_context(|| format!("failed to run git in {}", root.display()))?;

    if !output.status.success() {
        anyhow::bail!(
            "git {:?} failed in {}\nstdout:\n{}\nstderr:\n{}",
            args,
            root.display(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(())
}

fn add_source_protection_gitignore(root: &Path) -> Result<()> {
    const MARKER: &str = "# AICX source protection local git";
    const SUGGESTIONS: &str =
        "\n# AICX source protection local git\n.DS_Store\n*.tmp\ntarget/\nnode_modules/\n";

    let path = root.join(".gitignore");
    let existing = aicx::sanitize::read_to_string_validated(&path).unwrap_or_default();
    if existing.contains(MARKER) {
        return Ok(());
    }

    let mut next = existing;
    if !next.is_empty() && !next.ends_with('\n') {
        next.push('\n');
    }
    next.push_str(SUGGESTIONS);
    let mut file = aicx::sanitize::create_file_validated(&path)
        .with_context(|| format!("open {}", path.display()))?;
    file.write_all(next.as_bytes())
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn create_initial_source_snapshot(root: &Path) -> Result<()> {
    run_git(root, &["add", "-A"])?;
    let diff_status = aicx::git_env::git_command_isolated()
        .arg("-C")
        .arg(root)
        .args(["diff", "--cached", "--quiet"])
        .status()
        .with_context(|| format!("failed to inspect staged snapshot in {}", root.display()))?;

    if diff_status.success() {
        println!("initial snapshot skipped: no staged changes");
        return Ok(());
    }

    run_git(
        root,
        &["commit", "-m", "aicx source protection initial snapshot"],
    )
}

/// Display toggles for `run_intents`. Packed so the caller reads like a struct
/// literal instead of a positional 8-tuple.
struct IntentsDisplayOptions<'a> {
    emit: &'a str,
    strict: bool,
    min_confidence: Option<u8>,
    kind: Option<&'a str>,
    unresolved: bool,
    unresolved_mode: aicx::intents::UnresolvedMode,
    collapse_session: bool,
    full: bool,
}

#[derive(Debug)]
struct IntentPackSection {
    title: &'static str,
    records: Vec<intents::IntentRecord>,
}

#[derive(Debug)]
struct IntentPackKeywordHit {
    section: &'static str,
    keyword: &'static str,
    date: String,
    agent: String,
    summary: String,
    source_chunk: String,
}

const DEFAULT_INTENTS_PACK_LIMIT: usize = 20;

#[derive(Debug, Clone, PartialEq, Eq)]
struct BucketHint {
    slug: String,
    chunks: usize,
}

fn resolve_intents_project_filters(
    projects: &[String],
    match_mode: legacy_archive::ProjectMatchMode,
) -> Result<legacy_archive::ProjectIdentityResolution> {
    let aicx_home = aicx::aicx_home::ensure()?;
    resolve_intents_project_filters_at(projects, &aicx_home, match_mode)
}

fn resolve_intents_project_filters_at(
    projects: &[String],
    aicx_home: &Path,
    match_mode: legacy_archive::ProjectMatchMode,
) -> Result<legacy_archive::ProjectIdentityResolution> {
    if projects.is_empty() {
        return Ok(legacy_archive::ProjectIdentityResolution {
            selected: Vec::new(),
            candidates: Vec::new(),
            unresolved_filters: Vec::new(),
            match_mode,
        });
    }
    let corpus = legacy_archive::project_identities_for_search_at(aicx_home)?;
    let mut resolution = legacy_archive::require_project_resolution(projects, &corpus, match_mode)?;
    let mut seen = BTreeSet::new();
    resolution
        .selected
        .retain(|project| seen.insert(project.to_ascii_lowercase()));
    Ok(resolution)
}

/// Resolve the operator's current checkout to the canonical owner/repo bucket.
///
/// This is intentionally a CLI-entry concern, not historical attribution:
/// persisted sessions keep their catalog identity, while an interactive
/// `continuity`/`wizard` invocation may use the live checkout to choose which
/// already-persisted bucket to query.
fn current_checkout_project() -> Result<String> {
    let cwd = std::env::current_dir().context("resolve current checkout directory")?;
    let output = aicx::git_env::git_command_isolated()
        .arg("-C")
        .arg(&cwd)
        .args(["remote", "get-url", "origin"])
        .output()
        .with_context(|| format!("read git origin from {}", cwd.display()))?;
    if !output.status.success() {
        anyhow::bail!(
            "cannot infer exact continuity project: current checkout has no readable `origin`; pass `-p owner/repo`"
        );
    }
    let remote = String::from_utf8_lossy(&output.stdout);
    aicx::catalog::project_slug_from_remote(remote.trim()).ok_or_else(|| {
        anyhow::anyhow!(
            "cannot infer owner/repo from git origin `{}`; pass `-p owner/repo`",
            remote.trim()
        )
    })
}

fn split_slug(slug: &str) -> Option<(&str, &str)> {
    let (org, repo) = slug.split_once('/')?;
    (!org.is_empty() && !repo.is_empty()).then_some((org, repo))
}

fn project_alias_key(value: &str) -> String {
    let mut value = value.trim().to_ascii_lowercase();
    for suffix in [
        "_deprecated",
        "-deprecated",
        ".deprecated",
        " deprecated",
        "_depr",
        "-depr",
        ".depr",
        " depr",
    ] {
        if let Some(stripped) = value.strip_suffix(suffix) {
            value = stripped.to_string();
            break;
        }
    }
    value
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect()
}

fn collect_recent_bucket_counts(aicx_home: &Path, hours: u64) -> Result<BTreeMap<String, usize>> {
    let cutoff = if hours == 0 {
        DateTime::<Utc>::from_timestamp(0, 0).expect("Unix epoch timestamp is valid")
    } else {
        let cutoff_hours = hours.min(i64::MAX as u64) as i64;
        Utc::now() - chrono::Duration::hours(cutoff_hours)
    };
    let mut counts = BTreeMap::new();
    let catalog_entries = aicx::catalog::read_entries_at(aicx_home)?;
    if !catalog_entries.is_empty() {
        for entry in catalog_entries {
            let Some(project) = entry.project else {
                continue;
            };
            let timestamp = entry
                .date
                .as_deref()
                .and_then(|date| NaiveDate::parse_from_str(date, "%Y-%m-%d").ok())
                .and_then(|date| date.and_hms_opt(0, 0, 0))
                .map(|datetime| DateTime::<Utc>::from_naive_utc_and_offset(datetime, Utc));
            if timestamp.is_some_and(|timestamp| timestamp >= cutoff) {
                *counts.entry(project).or_insert(0) += 1;
            }
        }
        return Ok(counts);
    }

    for file in legacy_archive::scan_context_files_at(aicx_home)? {
        if file.path.extension().and_then(|ext| ext.to_str()) != Some("md") {
            continue;
        }
        let timestamp = file
            .path
            .metadata()
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .map(DateTime::<Utc>::from)
            .or_else(|| {
                NaiveDate::parse_from_str(&file.date_iso, "%Y-%m-%d")
                    .ok()
                    .and_then(|date| date.and_hms_opt(0, 0, 0))
                    .map(|dt| DateTime::<Utc>::from_naive_utc_and_offset(dt, Utc))
            });
        if timestamp.is_some_and(|ts| ts >= cutoff) {
            *counts.entry(file.project).or_insert(0) += 1;
        }
    }
    Ok(counts)
}

fn nearby_bucket_hints(filters: &[String], counts: &BTreeMap<String, usize>) -> Vec<BucketHint> {
    let filter_aliases: Vec<String> = filters
        .iter()
        .map(|filter| project_alias_key(filter))
        .filter(|filter| !filter.is_empty())
        .collect();
    let mut hints: Vec<BucketHint> = counts
        .iter()
        .filter(|(_, count)| **count > 0)
        .filter(|(slug, _)| {
            if filters
                .iter()
                .any(|filter| slug.eq_ignore_ascii_case(filter.trim()))
            {
                return false;
            }
            let slug_alias = project_alias_key(slug);
            let repo_alias = split_slug(slug).map(|(_, repo)| project_alias_key(repo));
            filter_aliases.iter().any(|filter| {
                slug_alias.contains(filter)
                    || filter.contains(&slug_alias)
                    || repo_alias
                        .as_ref()
                        .is_some_and(|repo| repo.contains(filter) || filter.contains(repo))
            })
        })
        .map(|(slug, count)| BucketHint {
            slug: slug.clone(),
            chunks: *count,
        })
        .collect();
    hints.sort_by(|left, right| {
        right
            .chunks
            .cmp(&left.chunks)
            .then_with(|| left.slug.cmp(&right.slug))
    });
    hints.truncate(5);
    hints
}

fn print_no_intents_message(
    projects: &[String],
    hours: u64,
    unresolved_note: Option<&str>,
) -> Result<()> {
    if projects.is_empty() {
        eprintln!("No intents found for all projects in last {hours} hours.");
        if let Some(note) = unresolved_note {
            eprintln!("{note}");
        }
        return Ok(());
    }

    eprintln!(
        "No intents found for project filter: {} in last {} hours.",
        project_scope_label(projects),
        hours
    );
    if let Some(note) = unresolved_note {
        eprintln!("{note}");
    }

    let aicx_home = aicx::aicx_home::ensure()?;
    let hints = nearby_bucket_hints(projects, &collect_recent_bucket_counts(&aicx_home, hours)?);
    if !hints.is_empty() {
        eprintln!("Did you mean a nearby bucket with recent data?");
        for hint in &hints {
            eprintln!(
                "- {} ({} source sessions in last {}h)",
                hint.slug, hint.chunks, hours
            );
        }
        eprintln!("Try:");
        eprintln!("  aicx intents -p {} --hours {}", hints[0].slug, hours);
    }
    Ok(())
}

/// Age of the durable catalog census in hours (None when no catalog exists).
fn catalog_lag_hours() -> Option<f64> {
    let home = aicx::aicx_home::resolve().ok()?;
    let mtime = std::fs::metadata(aicx::catalog::sessions_path_for(&home))
        .ok()?
        .modified()
        .ok()?;
    let age = std::time::SystemTime::now().duration_since(mtime).ok()?;
    Some(age.as_secs_f64() / 3600.0)
}

/// P0 live-window report header: never let a hot query masquerade as a pure
/// census read. Printed on text surfaces only (JSON carries the same truth
/// inside `completeness.live_sessions`).
fn print_live_window_header(live_sessions: usize) {
    println!("live_sessions: {live_sessions}");
    match catalog_lag_hours() {
        Some(lag) => println!("index_lag_hours: {lag:.1}"),
        None => println!("index_lag_hours: unknown (no catalog census)"),
    }
    let mode = if live_sessions > 0 {
        "hybrid_live"
    } else {
        "catalog_index (live scan: 0 newer than census)"
    };
    println!("mode: {mode}\n");
}

fn run_utterances(
    projects: &[String],
    hours: u64,
    since: Option<String>,
    until: Option<String>,
    project_match: legacy_archive::ProjectMatchMode,
) -> Result<()> {
    let since = parse_cli_date(since.as_deref(), "--since")?;
    let until = parse_cli_date(until.as_deref(), "--until")?;
    let now = Utc::now();
    let window = utterances::window_from_bounds(now, hours, since, until);
    if window.start > window.end {
        anyhow::bail!("utterances window starts after it ends");
    }
    let resolution = resolve_intents_project_filters(projects, project_match)?;
    let filters: &[String] = if resolution.selected.is_empty() {
        projects
    } else {
        &resolution.selected
    };
    let aicx_home = aicx::aicx_home::ensure()?;
    let settlement = utterances::settle_catalog(&aicx_home, filters, window)?;
    print!("{}", settlement.render());
    io::stdout().flush()?;
    if !settlement.complete() {
        std::process::exit(utterances::REFUSAL_EXIT_CODE);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_intents(
    projects: &[String],
    hours: u64,
    filters: RetrievalFilters,
    project_match: legacy_archive::ProjectMatchMode,
    display: IntentsDisplayOptions<'_>,
    live: bool,
    full_source_scan: bool,
) -> Result<()> {
    let IntentsDisplayOptions {
        emit,
        strict,
        min_confidence,
        kind,
        unresolved,
        unresolved_mode,
        collapse_session,
        full,
    } = display;
    let kind_filter = kind.map(|k| match k {
        "decision" => intents::IntentKind::Decision,
        "intent" => intents::IntentKind::Intent,
        "outcome" => intents::IntentKind::Outcome,
        "task" => intents::IntentKind::Task,
        _ => unreachable!("clap validates this"),
    });

    // F2 / dead `--unresolved`: the unresolved filter marks a session "resolved"
    // when it contains an Outcome. If a `--kind` filter strips Outcomes at
    // extraction time, the filter sees none and silently no-ops (output is
    // byte-identical to unfiltered). When `--unresolved` is active we defer the
    // kind filter: extract WITHOUT it so Outcomes survive the resolution check,
    // then re-apply it after the unresolved narrowing.
    let post_kind = if unresolved { kind_filter } else { None };
    let project_resolution = resolve_intents_project_filters(projects, project_match)?;
    let effective_projects = project_resolution.selected.clone();

    if should_render_intents_pack(&filters, emit, kind, unresolved, collapse_session) {
        run_intents_pack(
            &effective_projects,
            hours,
            &filters,
            strict,
            min_confidence,
            live,
            full_source_scan,
            full,
        )?;
        return Ok(());
    }

    let config = intents::IntentsConfig {
        project: effective_projects.first().cloned().unwrap_or_default(),
        hours,
        strict,
        min_confidence,
        kind_filter: if unresolved { None } else { kind_filter },
        frame_kind: filters.frame_kind.map(Into::into),
        live,
    };

    let (date_lo, date_hi) = intent_date_bounds(&filters)?;
    let source_filter = intents::IntentSourceFilter {
        agent: filters.agent.clone(),
        date_lo: date_lo.clone(),
        date_hi: date_hi.clone(),
        full_source_scan,
    };
    let extraction = intents::extract_intents_with_stats_for_projects_filtered(
        &config,
        &effective_projects,
        &source_filter,
    )?;
    let records = extraction.records;

    let display_filters = intents::IntentDisplayFilters {
        unresolved,
        unresolved_mode,
        collapse_session,
        agent: filters.agent.clone(),
        date_lo,
        date_hi,
        sort: filters.sort.map(|s| match s {
            SortOrder::Newest => intents::IntentSortOrder::Newest,
            SortOrder::Oldest => intents::IntentSortOrder::Oldest,
            // Score sort isn't meaningful for intents (no score field); fall back to newest.
            SortOrder::Score => intents::IntentSortOrder::Newest,
        }),
        // F3 / default-limit clip (P2-11): `--limit` is a true Option now.
        // None means "no limit" so a full intents roadmap (often 20-30
        // planned items) survives by default, while an explicit `--limit 10`
        // is honored instead of being mistaken for a default sentinel.
        limit: filters.limit,
    };

    // Apply all narrowing except the final result limit first so the envelope
    // can report how many records existed before truncation. This also keeps
    // deferred `--kind + --unresolved` filtering inside the measured set.
    let requested_limit = display_filters.limit;
    let mut unbounded_display_filters = display_filters.clone();
    unbounded_display_filters.limit = None;
    let mut records = intents::apply_display_filters(records, &unbounded_display_filters);

    // F2: re-apply the kind filter we deferred so `--unresolved` could see Outcomes.
    if let Some(k) = post_kind {
        records.retain(|r| r.kind == k);
    }
    let available_before_limit = records.len();
    if let Some(limit) = requested_limit {
        records.truncate(limit);
    }

    // P2.8 fail-closed: an empty result served from a census older than half
    // the requested window, with nothing admitted live, is indistinguishable
    // from "nothing happened" — and that silence is a lie. Refuse it.
    if records.is_empty()
        && hours > 0
        && extraction.stats.live_sessions == 0
        && let Some(lag) = catalog_lag_hours()
        && lag > (hours as f64) / 2.0
    {
        anyhow::bail!(
            "stale_context_engine: 0 records in the last {hours}h, but the catalog census is {lag:.1}h old and the live scan admitted 0 sessions\n\
             hint: run `aicx catalog rebuild` (then `aicx index`); an empty result from a stale engine is a bug, not \"no intent\""
        );
    }

    if records.is_empty() && emit != "json" {
        // Honesty even when empty: a hot window with zero records must show
        // whether the live scan actually ran and how stale the census is —
        // "no intents" and "stale engine" are different truths.
        if live {
            print_live_window_header(extraction.stats.live_sessions);
        }
        let unresolved_note = (unresolved
            && unresolved_mode == aicx::intents::UnresolvedMode::Session
            && post_kind == Some(intents::IntentKind::Intent))
        .then_some("Note: --unresolved defaults to session-level mode. If you want to find unresolved intents at the intent level (matching intent to outcome by content), try: --unresolved-mode intent");
        if unresolved
            && unresolved_mode == aicx::intents::UnresolvedMode::Session
            && post_kind == Some(intents::IntentKind::Intent)
        {
            print_no_intents_message(projects, hours, unresolved_note)?;
        } else {
            print_no_intents_message(projects, hours, None)?;
        }
        // An answer the project filters emptied is not "no intents": the
        // Markdown answer still says what they withheld.
        if let Some(note) = extraction.stats.withheld_scope_note() {
            print!("{note}");
        }
        return Ok(());
    }

    match emit {
        "json" => {
            let aicx_home = aicx::aicx_home::ensure()?;
            let oracle_status =
                if extraction.stats.identity_source == intents::CATALOG_IDENTITY_SOURCE {
                    aicx::oracle::OracleStatus::catalog_source_scan(
                        &aicx_home,
                        extraction.stats.scanned_count,
                        extraction.stats.candidate_count,
                        extraction.stats.source_paths_verified,
                    )
                } else {
                    aicx::oracle::OracleStatus::canonical_corpus_scan(
                        &aicx_home,
                        extraction.stats.scanned_count,
                        extraction.stats.candidate_count,
                        extraction.stats.source_paths_verified,
                    )
                };
            let completeness = extraction
                .stats
                .completeness(requested_limit, available_before_limit)
                .with_project_scope(
                    project_resolution.match_mode.as_str(),
                    project_resolution.selected.clone(),
                    project_resolution.candidates.clone(),
                );
            let json = intents::format_intents_oracle_json_with_completeness_and_body(
                &records,
                oracle_status,
                completeness,
                full,
            )?;
            println!("{}", json);
        }
        _ => {
            if live {
                print_live_window_header(extraction.stats.live_sessions);
            }
            let md = intents::format_intents_markdown_with(&records, full);
            print!("{}", md);
            if let Some(note) = extraction.stats.withheld_scope_note() {
                print!("{note}");
            }
        }
    }

    Ok(())
}

fn should_render_intents_pack(
    filters: &RetrievalFilters,
    emit: &str,
    kind: Option<&str>,
    unresolved: bool,
    collapse_session: bool,
) -> bool {
    emit == "markdown"
        && kind.is_none()
        && !unresolved
        && !collapse_session
        && filters.frame_kind.is_none()
}

#[allow(clippy::too_many_arguments)]
fn run_intents_pack(
    projects: &[String],
    hours: u64,
    filters: &RetrievalFilters,
    strict: bool,
    min_confidence: Option<u8>,
    live: bool,
    full_source_scan: bool,
    full: bool,
) -> Result<()> {
    let lane_sort = filters.sort.unwrap_or(SortOrder::Newest);
    let lane_limit = filters.limit.or(Some(DEFAULT_INTENTS_PACK_LIMIT));
    let (decisions, stats_a) = extract_intents_pack_lane(
        projects,
        hours,
        filters,
        strict,
        min_confidence,
        Some(intents::IntentKind::Decision),
        None,
        false,
        false,
        lane_sort,
        lane_limit,
        live,
        full_source_scan,
    )?;
    let (tasks, stats_b) = extract_intents_pack_lane(
        projects,
        hours,
        filters,
        strict,
        min_confidence,
        Some(intents::IntentKind::Task),
        None,
        true,
        false,
        lane_sort,
        lane_limit,
        live,
        full_source_scan,
    )?;
    let (user_msg, stats_c) = extract_intents_pack_lane(
        projects,
        hours,
        filters,
        strict,
        min_confidence,
        Some(intents::IntentKind::Intent),
        Some(timeline::FrameKind::UserMsg),
        true,
        false,
        lane_sort,
        lane_limit,
        live,
        full_source_scan,
    )?;
    let (agent_reply, stats_d) = extract_intents_pack_lane(
        projects,
        hours,
        filters,
        strict,
        min_confidence,
        Some(intents::IntentKind::Outcome),
        Some(timeline::FrameKind::AgentReply),
        true,
        false,
        lane_sort,
        lane_limit,
        live,
        full_source_scan,
    )?;
    let (unresolved, stats_e) = extract_intents_pack_lane(
        projects,
        hours,
        filters,
        strict,
        min_confidence,
        Some(intents::IntentKind::Intent),
        None,
        false,
        true,
        lane_sort,
        lane_limit,
        live,
        full_source_scan,
    )?;
    // Lanes overlap on the same sessions — the widest lane is the honest count.
    let lanes = [stats_a, stats_b, stats_c, stats_d, stats_e];
    let live_sessions = lanes
        .iter()
        .map(|stats| stats.live_sessions)
        .max()
        .unwrap_or(0);
    if live {
        print_live_window_header(live_sessions);
    }

    let sections = vec![
        IntentPackSection {
            title: "Decisions",
            records: decisions,
        },
        IntentPackSection {
            title: "Tasks",
            records: tasks,
        },
        IntentPackSection {
            title: "Human Intent",
            records: user_msg,
        },
        IntentPackSection {
            title: "Agent Claims / Self-Reports",
            records: agent_reply,
        },
        IntentPackSection {
            title: "Unresolved Human Intent",
            records: unresolved,
        },
    ];
    let project_label = if projects.is_empty() {
        "(all projects)".to_string()
    } else {
        projects.join(", ")
    };
    print!(
        "{}",
        format_intents_pack_markdown(&project_label, hours, lane_limit, &sections, full)
    );
    // What the project filters withheld, counted on the widest lane as well:
    // every lane notes the same sessions, and a lane without a frame kind sees
    // every unplaced frame.
    if let Some(note) = lanes
        .iter()
        .max_by_key(|stats| (stats.mixed_scope_sessions, stats.unplaced_frames))
        .and_then(|stats| stats.withheld_scope_note())
    {
        print!("\n{note}");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn extract_intents_pack_lane(
    projects: &[String],
    hours: u64,
    filters: &RetrievalFilters,
    strict: bool,
    min_confidence: Option<u8>,
    kind_filter: Option<intents::IntentKind>,
    frame_kind: Option<timeline::FrameKind>,
    collapse_session: bool,
    unresolved: bool,
    sort: SortOrder,
    limit: Option<usize>,
    live: bool,
    full_source_scan: bool,
) -> Result<(Vec<intents::IntentRecord>, intents::IntentExtractionStats)> {
    let config = intents::IntentsConfig {
        project: projects.first().cloned().unwrap_or_default(),
        hours,
        strict,
        min_confidence,
        kind_filter: if unresolved { None } else { kind_filter },
        frame_kind,
        live,
    };
    let (date_lo, date_hi) = intent_date_bounds(filters)?;
    let source_filter = intents::IntentSourceFilter {
        agent: filters.agent.clone(),
        date_lo: date_lo.clone(),
        date_hi: date_hi.clone(),
        full_source_scan,
    };
    let extraction = intents::extract_intents_with_stats_for_projects_filtered(
        &config,
        projects,
        &source_filter,
    )?;
    let mut records = intents::apply_display_filters(
        extraction.records,
        &intents::IntentDisplayFilters {
            unresolved,
            unresolved_mode: intents::UnresolvedMode::Session,
            collapse_session,
            agent: filters.agent.clone(),
            date_lo,
            date_hi,
            sort: Some(match sort {
                SortOrder::Newest | SortOrder::Score => intents::IntentSortOrder::Newest,
                SortOrder::Oldest => intents::IntentSortOrder::Oldest,
            }),
            limit,
        },
    );
    if unresolved && let Some(kind) = kind_filter {
        records.retain(|record| record.kind == kind);
    }
    Ok((records, extraction.stats))
}

fn intent_date_bounds(filters: &RetrievalFilters) -> Result<(Option<String>, Option<String>)> {
    let (lo, hi) = if let Some(ref date) = filters.since {
        if date.contains("..") {
            parse_date_filter(date)?
        } else {
            // --since is a lower bound; --date keeps the single-day selector.
            (Some(date.clone()), None)
        }
    } else {
        (None, None)
    };
    Ok((lo, hi.or_else(|| filters.until.clone())))
}

fn format_intents_pack_markdown(
    project_label: &str,
    hours: u64,
    per_section_limit: Option<usize>,
    sections: &[IntentPackSection],
    full: bool,
) -> String {
    let mut out = String::new();
    out.push_str("# Intent Report\n\n");
    out.push_str(&format!("- project: {project_label}\n"));
    out.push_str(&format!("- window_hours: {hours}\n"));
    if let Some(limit) = per_section_limit {
        out.push_str(&format!("- per_section_limit: {limit}\n"));
    }
    out.push_str(
        "- source: durable catalog + allowlisted session sources (legacy archive only when the catalog is absent)\n",
    );
    out.push_str(&format!(
        "- {}\n\n",
        aicx::oracle::ClaimHonesty::canonical().display_line()
    ));

    for section in sections {
        out.push_str(&format!("## {}\n\n", section.title));
        if section.records.is_empty() {
            out.push_str("_No records._\n\n");
            continue;
        }
        for record in &section.records {
            format_pack_record(&mut out, record, full);
        }
    }

    let hits = collect_intents_pack_keyword_hits(sections);
    out.push_str("## Mission Keyword Hits\n\n");
    if hits.is_empty() {
        out.push_str("_No mission keyword hits._\n");
    } else {
        for hit in hits {
            let shown = if full {
                hit.summary.clone()
            } else {
                aicx::result_format::cut_result_body(
                    &hit.summary,
                    aicx::result_format::RESULT_BODY_PREVIEW_CHARS,
                )
                .body
            };
            out.push_str(&format!(
                "- `{}` in {} | {} | {}: {}\n",
                hit.keyword, hit.section, hit.date, hit.agent, shown
            ));
            for source_chunk in unique_source_chunks(&hit.source_chunk) {
                out.push_str(&format!("  source_chunk: {source_chunk}\n"));
            }
        }
    }

    out
}

fn format_pack_record(out: &mut String, record: &intents::IntentRecord, full: bool) {
    let shown = intents::intent_display_body(record, full);
    out.push_str(&format!("### {}\n", intents::intent_display_header(record)));
    out.push_str(&format!("{}: {}\n", record.kind.heading(), shown.body));
    out.push_str(&format!(
        "WHY: {}\n",
        record.context.as_deref().unwrap_or("not captured")
    ));
    out.push_str("EVIDENCE:\n");
    for source_chunk in unique_source_chunks(&record.source_chunk) {
        out.push_str(&format!("- source_chunk: {source_chunk}\n"));
    }
    for evidence in &record.evidence {
        out.push_str(&format!("- {}\n", evidence));
    }
    out.push('\n');
}

fn unique_source_chunks(source_chunk: &str) -> Vec<&str> {
    let mut seen = BTreeSet::new();
    source_chunk
        .split(", ")
        .filter_map(|chunk| {
            let chunk = chunk.trim();
            if chunk.is_empty() || !seen.insert(chunk) {
                None
            } else {
                Some(chunk)
            }
        })
        .collect()
}

fn collect_intents_pack_keyword_hits(sections: &[IntentPackSection]) -> Vec<IntentPackKeywordHit> {
    const KEYWORDS: &[&str] = &[
        "clean repo",
        "public seed",
        "fresh history",
        "vista-leak",
        "privacy",
        "secret",
        "depr",
        "push",
        "public flip",
        "fresh-clone",
        "p0",
        "p1",
        "p2",
        "p3",
        "p4",
    ];

    let mut hits = Vec::new();
    let mut seen = BTreeSet::new();
    for section in sections {
        for record in &section.records {
            let haystack = format!(
                "{}\n{}\n{}\n{}",
                record.summary,
                record.context.as_deref().unwrap_or(""),
                record.evidence.join("\n"),
                record.source_chunk
            )
            .to_lowercase();
            for keyword in KEYWORDS {
                if !haystack.contains(keyword) {
                    continue;
                }
                let seen_key = (
                    section.title,
                    *keyword,
                    record.date.as_str(),
                    record.agent.as_str(),
                    record.summary.as_str(),
                );
                if !seen.insert(seen_key) {
                    continue;
                }
                hits.push(IntentPackKeywordHit {
                    section: section.title,
                    keyword,
                    date: record.date.clone(),
                    agent: record.agent.clone(),
                    summary: record.summary.clone(),
                    source_chunk: record.source_chunk.clone(),
                });
            }
        }
    }
    hits
}

fn run_tail(
    projects: &[String],
    hours: u64,
    follow: bool,
    kind: Option<&str>,
    mut filters: RetrievalFilters,
    project_match: legacy_archive::ProjectMatchMode,
) -> Result<()> {
    if !follow {
        // One-shot mode: default to 20 when no explicit --limit was passed
        // (an explicit `--limit 10` now means 10 — P2-11).
        if filters.limit.is_none() {
            filters.limit = Some(20);
        }
        filters.sort = Some(SortOrder::Newest);
        return run_intents(
            projects,
            hours,
            filters,
            project_match,
            IntentsDisplayOptions {
                emit: "markdown",
                strict: false,
                min_confidence: None,
                kind,
                unresolved: false,
                unresolved_mode: aicx::intents::UnresolvedMode::Session,
                collapse_session: false,
                full: false,
            },
            intents::IntentsConfig::auto_live(hours),
            false,
        );
    }

    let kind_filter = kind.map(|k| match k {
        "decision" => intents::IntentKind::Decision,
        "intent" => intents::IntentKind::Intent,
        "outcome" => intents::IntentKind::Outcome,
        "task" => intents::IntentKind::Task,
        _ => unreachable!("clap validates this"),
    });

    let project_resolution = resolve_intents_project_filters(projects, project_match)?;
    let effective_projects = project_resolution.selected;
    let mut config = intents::IntentsConfig {
        project: effective_projects.first().cloned().unwrap_or_default(),
        hours,
        strict: false,
        min_confidence: None,
        kind_filter,
        frame_kind: filters.frame_kind.map(Into::into),
        live: intents::IntentsConfig::auto_live(hours),
    };

    let (date_lo, date_hi) = intent_date_bounds(&filters)?;
    let source_filter = intents::IntentSourceFilter {
        agent: filters.agent.clone(),
        date_lo: date_lo.clone(),
        date_hi: date_hi.clone(),
        full_source_scan: false,
    };
    let mut last_seen = std::collections::HashSet::new();
    eprintln!(
        "Watching for new intents in {}...",
        project_scope_label(&effective_projects)
    );

    loop {
        if let Ok(extraction) = intents::extract_intents_with_stats_for_projects_filtered(
            &config,
            &effective_projects,
            &source_filter,
        ) {
            let mut records = extraction.records;
            // Apply filtering identical to run_intents
            if let Some(agent_filter) = &filters.agent {
                let want = aicx::search_engine::canonical_agent_slug(agent_filter);
                records.retain(|r| r.agent == want);
            }
            let (lo, hi) = (&date_lo, &date_hi);
            if lo.is_some() || hi.is_some() {
                records.retain(|r| {
                    lo.as_ref().is_none_or(|lo| r.date.as_str() >= lo.as_str())
                        && hi.as_ref().is_none_or(|hi| r.date.as_str() <= hi.as_str())
                });
            }

            records.sort_by(|a, b| {
                let t_a = a.timestamp.as_deref().unwrap_or(a.date.as_str());
                let t_b = b.timestamp.as_deref().unwrap_or(b.date.as_str());
                t_a.cmp(t_b) // Oldest to newest for streaming
            });

            let mut new_records = Vec::new();
            for rec in records {
                let key = format!(
                    "{}|{}|{}|{}",
                    rec.source_chunk,
                    rec.timestamp.as_deref().unwrap_or(""),
                    rec.summary,
                    rec.agent
                );
                if last_seen.insert(key) {
                    new_records.push(rec);
                }
            }

            if !new_records.is_empty() {
                for rec in new_records {
                    let mut out = String::new();
                    let shown = intents::intent_display_body(&rec, false);
                    out.push_str(&format!("### {}\n", intents::intent_display_header(&rec)));
                    out.push_str(&format!("{}: {}\n", rec.kind.heading(), shown.body));
                    out.push_str(&format!(
                        "WHY: {}\n",
                        rec.context.as_deref().unwrap_or("not captured")
                    ));
                    out.push_str("EVIDENCE:\n");
                    out.push_str(&format!("- source_chunk: {}\n", rec.source_chunk));
                    for evidence in &rec.evidence {
                        out.push_str(&format!("- {}\n", evidence));
                    }
                    println!("{}\n", out);
                }
            }
        }

        std::thread::sleep(std::time::Duration::from_secs(2));
        config.hours = 1; // shrink window after first pass
    }
}

/// Output-shaping toggles shared by the extract render paths. Keeps the
/// constructor-like call readable without an argument-list ceiling waiver.
struct ExtractFileOptions {
    include_assistant: bool,
    max_message_chars: usize,
    redact_secrets: bool,
    conversation: bool,
    /// The one decision record for what leaves the substrate (W2-T13).
    /// `include_assistant` / `max_message_chars` above are the legacy axes
    /// the same flags also feed; the spec is what the render paths consult.
    projection: ProjectionSpec,
    /// `--brief`: distilled handoff rendering instead of the timeline
    /// projection (W2-01; brief and card read the same distillate).
    brief: bool,
    /// `now` captured once when the command started. Every session, and every
    /// `--lineage` parent, is windowed against this same instant — re-reading
    /// the clock per parse would give a long run a drifting `-H` boundary.
    cutoff: DateTime<Utc>,
}

/// Resolve the default output path for `aicx extract --session ...`:
/// `~/.aicx/extracts/<agent>/<session_id>.md`.
const DEFAULT_SESSION_EXTRACT_FILENAME_STEM_MAX_BYTES: usize = 180;

fn safe_session_extract_stem(session_id: &str) -> String {
    let is_already_safe = !session_id.is_empty()
        && session_id.len() <= DEFAULT_SESSION_EXTRACT_FILENAME_STEM_MAX_BYTES
        && !session_id.chars().all(|c| c == '.')
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if is_already_safe {
        return session_id.to_string();
    }

    if session_id.is_empty() {
        return "session".to_string();
    }

    let mut safe = String::new();
    let mut previous_was_separator = false;

    for ch in session_id.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            ch
        } else {
            '_'
        };

        if mapped == '_' {
            if !previous_was_separator {
                safe.push(mapped);
            }
            previous_was_separator = true;
        } else {
            safe.push(mapped);
            previous_was_separator = false;
        }
    }

    let safe = safe.trim_matches(|ch| ch == '_' || ch == '.');
    let base = if safe.is_empty() { "session" } else { safe };
    let base_max_len = DEFAULT_SESSION_EXTRACT_FILENAME_STEM_MAX_BYTES - 17;
    let capped_base = if base.len() > base_max_len {
        &base[..base_max_len]
    } else {
        base
    };

    use siphasher::sip::SipHasher13;
    use std::hash::{Hash, Hasher};
    let mut hasher = SipHasher13::new();
    session_id.hash(&mut hasher);
    let suffix = hasher.finish();
    format!("{capped_base}-{suffix:016x}")
}

fn default_session_extract_path_for_stem(agent_label: &str, stem: &str) -> Result<PathBuf> {
    let base = aicx::aicx_home::ensure()?;
    Ok(base
        .join("extracts")
        .join(agent_label)
        .join(format!("{stem}.md")))
}

/// Compose the default session-extract path for a given mode pair. The stem
/// encodes BOTH axes so the four modes never collide on disk:
///   * full, both roles            -> `<stem>.md`
///   * full, user-only             -> `<stem>_user.md`
///   * conversation, both roles    -> `<stem>_conversation.md`
///   * conversation, user-only     -> `<stem>_conversation_user.md`
fn default_session_extract_path_for(
    agent_label: &str,
    session_id: &str,
    conversation: bool,
    user_only: bool,
) -> Result<PathBuf> {
    let mut stem = safe_session_extract_stem(session_id);
    if conversation {
        stem.push_str("_conversation");
    }
    if user_only {
        stem.push_str("_user");
    }
    default_session_extract_path_for_stem(agent_label, &stem)
}

struct ConversationsBatchOptions {
    agent: String,
    project_filter: Vec<String>,
    hours: u64,
    out_dir: PathBuf,
    limit: Option<usize>,
    dry_run: bool,
    redact_secrets: bool,
}

struct ConversationBatchWriteOptions<'a> {
    agent_label: &'a str,
    entries: Vec<timeline::TimelineEntry>,
    project_filter: Vec<String>,
    out_dir: PathBuf,
    limit: Option<usize>,
    dry_run: bool,
    redaction_enabled: bool,
}

#[derive(Debug)]
struct ConversationBatchSummary {
    sessions_discovered: usize,
    sessions_written: usize,
    messages_total: usize,
    output_dir: PathBuf,
    failed_sessions: usize,
}

fn conversation_batch_safe_session_filename(session_id: &str) -> String {
    // Empty input has no original characters to disambiguate against, so
    // skip the hash suffix and use the fixed fallback. Realistically this
    // signals an upstream bug; we keep the existing observable contract.
    if session_id.is_empty() {
        return "session".to_string();
    }
    // Already-safe ids (alphanumeric plus `- _ .`) round-trip verbatim.
    // Previously this function collapsed runs of underscores and trimmed
    // leading/trailing ones for *every* input, which meant safe ids like
    // "a__b" and "a_b" — both valid on disk — would map to the same
    // filename and silently overwrite each other (no hash suffix was
    // added because no character was actually replaced).
    let is_already_safe = session_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if is_already_safe {
        return session_id.to_string();
    }

    // Otherwise the id contains characters we cannot put on disk. Replace
    // them with `_`, collapse resulting runs of underscores, trim leading
    // and trailing ones, and append a 64-bit SipHash fingerprint of the
    // original id so distinct unsafe ids that collapse to the same base
    // (e.g. "a/b" vs "a:b" both become "a_b") cannot overwrite each other.
    let mut safe = String::new();
    let mut previous_was_separator = false;

    for ch in session_id.chars() {
        let mapped = if ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.') {
            ch
        } else {
            '_'
        };

        if mapped == '_' {
            if !previous_was_separator {
                safe.push(mapped);
            }
            previous_was_separator = true;
        } else {
            safe.push(mapped);
            previous_was_separator = false;
        }
    }

    let safe = safe.trim_matches('_');
    let base = if safe.is_empty() { "session" } else { safe };

    use siphasher::sip::SipHasher13;
    use std::hash::{Hash, Hasher};
    let mut hasher = SipHasher13::new();
    session_id.hash(&mut hasher);
    let suffix = hasher.finish();
    format!("{base}-{suffix:016x}")
}

fn conversation_batch_output_path(out_dir: &Path, agent_label: &str, session_id: &str) -> PathBuf {
    out_dir.join(agent_label).join(format!(
        "{}.json",
        conversation_batch_safe_session_filename(session_id)
    ))
}

fn run_conversations_batch(mut options: ConversationsBatchOptions) -> Result<()> {
    let agent = aicx::session_catalog::AgentKind::parse(&options.agent)
        .ok_or_else(|| anyhow::anyhow!("unsupported conversations agent `{}`", options.agent))?;
    options.agent = agent.as_str().to_owned();

    let cutoff = lookback_cutoff(options.hours);
    let config = ExtractionConfig {
        project_filter: options.project_filter.clone(),
        cutoff,
        include_assistant: true,
        watermark: None,
    };

    let batch = sources::extract_agent_sessions(agent, &config)?;
    emit_session_batch_summary(agent.as_str(), &batch);
    // Unified all-skipped contract (O4): every batch surface exits 3 when
    // every selected session was skipped by diagnostics, with the same
    // condition as `run_extraction` (`skipped == selected`;
    // `-p`-filtered sessions live outside `selected`). An empty window
    // stays exit 0.
    if batch.selected_sessions > 0
        && batch.ingested_sessions == 0
        && batch.skipped.len() == batch.selected_sessions
    {
        eprintln!(
            "all {} selected session(s) were skipped; no invalid session was ingested",
            batch.selected_sessions
        );
        eprintln!("  hint: inspect the per-session recover hints above");
        std::process::exit(3);
    }
    let entries = batch.entries;

    // Pre-compute discovery-aware histograms so dry-run can emit a
    // pipe-friendly JSON envelope alongside the human banner (Wave D
    // Cut D1 / B-P0-04 dual-channel parity with
    // `migrate-intent-schema --dry-run`).
    let by_kind = conversations_discovery_by_kind(&entries);
    let by_agent = conversations_discovery_by_agent(&entries);

    let dry_run = options.dry_run;
    let hours = options.hours;
    let limit = options.limit;
    let project_filter_snapshot = options.project_filter.clone();
    let agent_label = options.agent.clone();

    let summary = write_conversation_batch_outputs(ConversationBatchWriteOptions {
        agent_label: &options.agent,
        entries,
        project_filter: options.project_filter,
        out_dir: options.out_dir,
        limit: options.limit,
        dry_run,
        redaction_enabled: options.redact_secrets,
    })?;

    if dry_run {
        // Dual-channel emission (B-P0-04): JSON envelope on stdout for
        // pipeline consumers (`aicx conversations --dry-run | jq .`),
        // styled human banner on stderr for operators. Mirror the
        // `migrate-intent-schema --dry-run` gold-pattern.
        let envelope = serde_json::json!({
            "dry_run": true,
            "agent": agent_label,
            "sessions_discovered": summary.sessions_discovered,
            "messages_total": summary.messages_total,
            "by_kind": by_kind,
            "by_agent": by_agent,
            "filters_applied": {
                "project": project_filter_snapshot,
                "hours": hours,
                "limit": limit,
            },
            "output_dir": summary.output_dir.display().to_string(),
        });
        match serde_json::to_string_pretty(&envelope) {
            Ok(rendered) => println!("{rendered}"),
            Err(_) => println!("{envelope}"),
        }

        eprintln!("=== Conversations Dry-Run ===");
        eprintln!("Agent:              {}", agent_label);
        eprintln!("Sessions discovered: {}", summary.sessions_discovered);
        eprintln!("Messages total:      {}", summary.messages_total);
        eprintln!(
            "Output dir (would write to): {}",
            summary.output_dir.display()
        );
        if !by_kind.is_empty() {
            eprintln!();
            eprintln!("Per frame_kind:");
            let mut kinds: Vec<(&String, &usize)> = by_kind.iter().collect();
            kinds.sort_by(|a, b| b.1.cmp(a.1));
            for (kind, count) in kinds {
                eprintln!("  {:<24} {}", kind, count);
            }
        }
    } else {
        eprintln!("sessions_discovered={}", summary.sessions_discovered);
        eprintln!("sessions_written={}", summary.sessions_written);
        eprintln!("messages_total={}", summary.messages_total);
        eprintln!("output_dir={}", summary.output_dir.display());
        eprintln!("failed_sessions={}", summary.failed_sessions);
    }

    Ok(())
}

/// Frame-kind histogram across the extracted timeline entries.
///
/// Used by the dry-run JSON envelope (B-P0-04). Entries without a
/// `frame_kind` are bucketed under `"unknown"` so operators see the
/// "noise floor" for sessions where the parser could not classify.
fn conversations_discovery_by_kind(entries: &[timeline::TimelineEntry]) -> BTreeMap<String, usize> {
    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries {
        let bucket = entry
            .frame_kind
            .map(|kind| kind.as_str().to_string())
            .unwrap_or_else(|| "unknown".to_string());
        *by_kind.entry(bucket).or_insert(0) += 1;
    }
    by_kind
}

/// Agent histogram across the extracted timeline entries.
///
/// The histogram follows each entry's canonical provider.
fn conversations_discovery_by_agent(
    entries: &[timeline::TimelineEntry],
) -> BTreeMap<String, usize> {
    let mut by_agent: BTreeMap<String, usize> = BTreeMap::new();
    for entry in entries {
        *by_agent.entry(entry.agent.clone()).or_insert(0) += 1;
    }
    by_agent
}

fn write_conversation_batch_outputs(
    options: ConversationBatchWriteOptions<'_>,
) -> Result<ConversationBatchSummary> {
    let ConversationBatchWriteOptions {
        agent_label,
        entries,
        project_filter,
        out_dir,
        limit,
        dry_run,
        redaction_enabled,
    } = options;

    let mut grouped: BTreeMap<String, Vec<timeline::TimelineEntry>> = BTreeMap::new();
    for entry in entries {
        grouped
            .entry(entry.session_id.clone())
            .or_default()
            .push(entry);
    }

    let sessions_discovered = grouped.len();
    if !dry_run {
        fs::create_dir_all(out_dir.join(agent_label)).with_context(|| {
            format!(
                "Failed to create conversation output dir: {}",
                out_dir.join(agent_label).display()
            )
        })?;
    }

    let mut sessions_written = 0;
    let mut messages_total = 0;
    let mut failed_sessions = 0;
    let max_sessions = limit.unwrap_or(usize::MAX);

    for (session_id, mut session_entries) in grouped.into_iter().take(max_sessions) {
        let result = write_conversation_batch_session(
            agent_label,
            &project_filter,
            &out_dir,
            &session_id,
            &mut session_entries,
            dry_run,
            redaction_enabled,
        );

        match result {
            Ok(messages_written) => {
                if !dry_run {
                    sessions_written += 1;
                }
                messages_total += messages_written;
            }
            Err(error) => {
                failed_sessions += 1;
                eprintln!("failed_session={} error={error:#}", session_id);
            }
        }
    }

    Ok(ConversationBatchSummary {
        sessions_discovered,
        sessions_written,
        messages_total,
        output_dir: out_dir,
        failed_sessions,
    })
}

fn write_conversation_batch_session(
    agent_label: &str,
    project_filter: &[String],
    out_dir: &Path,
    session_id: &str,
    entries: &mut Vec<timeline::TimelineEntry>,
    dry_run: bool,
    redaction_enabled: bool,
) -> Result<usize> {
    entries.sort_by_key(|entry| entry.timestamp);
    let (mut entries, _) = aicx_parser::collapse_repeats(
        std::mem::take(entries),
        aicx_parser::DEFAULT_THRESHOLD_LINES,
    );

    if redaction_enabled {
        for entry in &mut entries {
            entry.message = aicx::redact::redact_secrets(&entry.message);
        }
    }

    let inferred_repos = sources::repo_labels_from_entries(&entries, &[]);
    let project_identity = if !project_filter.is_empty() {
        project_filter.join("+")
    } else if inferred_repos.is_empty() {
        format!("{agent_label}/{session_id}")
    } else {
        inferred_repos.join("+")
    };

    let hours_back = entries
        .first()
        .map(|entry| (Utc::now() - entry.timestamp).num_hours().max(0) as u64)
        .unwrap_or(0);

    let metadata = ReportMetadata {
        generated_at: Utc::now(),
        project_filter: Some(project_identity.clone()),
        hours_back,
        total_entries: entries.len(),
        sessions: vec![session_id.to_string()],
    };
    let projection = sources::to_conversation_with_stats(&entries, &[project_identity]);
    let extract_stats = output::ConversationExtractStats {
        aicx_version: env!("CARGO_PKG_VERSION"),
        redaction_enabled,
        raw_entries: entries.len(),
        conversation_messages: projection.messages.len(),
        conversation_projection: "user_assistant_only",
        exact_short_duplicates_dropped: projection.exact_short_duplicates_dropped,
        harness_noise_dropped: projection.harness_noise_dropped,
    };

    if !dry_run {
        let output_path = conversation_batch_output_path(out_dir, agent_label, session_id);
        output::write_conversation_json_with_redaction(
            &output_path,
            &projection.messages,
            &metadata,
            &extract_stats,
            false,
        )?;
    }

    Ok(projection.messages.len())
}

/// Parse `--lineage` / `--lineage=N`: bare flag = unbounded parent walk.
fn parse_lineage_depth(raw: Option<&str>) -> Result<Option<usize>, String> {
    match raw {
        None => Ok(None),
        Some("unbounded") | Some("") => Ok(Some(LINEAGE_UNBOUNDED)),
        Some(depth) => depth.parse::<usize>().map(Some).map_err(|_| {
            format!("--lineage={depth} is not a depth; use bare --lineage or --lineage=N")
        }),
    }
}

/// Flags -> `ProjectionSpec` for `aicx extract <agent>` (contract:
/// `docs/OUTPUT_PROJECTION_CONTRACT.md`, "Flag -> field (extract)").
/// Unknown `--kind` / `--result` / `--lineage` tokens refuse loudly; the view
/// is never silently widened or narrowed.
fn projection_spec_for_extract(
    args: &ExtractAgentArgs,
) -> Result<ProjectionSpec, aicx::cli::failure::StructuredFailure> {
    let mut spec = ProjectionSpec::default();
    // One resolver for `extract <agent>` and `extract all`: the words mean the
    // same thing on both surfaces, and a contradiction is refused loudly
    // instead of returning a silently empty projection.
    conv::apply_axis_flags(
        &mut spec,
        &conv::AxisFlags {
            user_only: args.user_only,
            agent_only: args.agent_only,
            user_commands: args.user_commands,
            agent_commands: args.agent_commands,
            kinds: args.kind.clone(),
            conversation: args.conversation,
        },
    )
    .map_err(|conflict| {
        aicx::cli::failure::StructuredFailure::new(conflict.code, conflict.message, conflict.fix)
    })?;
    spec.dialog = args.dialog;
    spec.result = conv::parse_result_body_token(&args.result).map_err(|reason| {
        aicx::cli::failure::StructuredFailure::new(
            "invalid_result_token",
            reason,
            "use --result none | head=N | full",
        )
    })?;
    spec.lineage_depth = parse_lineage_depth(args.lineage.as_deref()).map_err(|reason| {
        aicx::cli::failure::StructuredFailure::new(
            "invalid_lineage_depth",
            reason,
            "use bare --lineage or --lineage=N",
        )
    })?;
    spec.max_message_chars = args.max_message_chars;
    spec.window = ProjectionWindow {
        hours: (args.hours > 0).then_some(args.hours),
        since: None,
        until: None,
    };
    spec.project = args.project.clone();
    Ok(spec)
}

/// The output's project identity label from a repeatable `-p`.
///
/// Exactly one filter names the identity unambiguously. With several, the
/// label is left to inference from the entries themselves — asserting the
/// first one would silently pick a winner the operator never chose.
fn single_project_label(projects: &[String]) -> Option<String> {
    match projects {
        [only] => Some(only.clone()),
        _ => None,
    }
}

/// Dispatch one canonical `aicx extract <agent> ...` invocation.
///
/// Exactly one addressing mode is accepted: `--session <id>` (catalog
/// locate-before-parse) or `--file <path>` (direct handle, no discovery).
fn run_extract_target(agent: ExtractAgent, args: ExtractAgentArgs) -> Result<()> {
    let json = aicx::cli::failure::want_json_envelope(false);
    // One clock read for the whole command (Decision 4).
    let cutoff = Utc::now();
    let projection = match projection_spec_for_extract(&args) {
        Ok(spec) => spec,
        Err(failure) => {
            aicx::cli::failure::emit_and_error(
                &format!("aicx extract {}", agent.label()),
                json,
                failure,
            );
            std::process::exit(2);
        }
    };
    let options = ExtractFileOptions {
        include_assistant: !args.user_only,
        max_message_chars: args.max_message_chars,
        redact_secrets: args.redaction.redact_secrets,
        conversation: args.conversation,
        projection,
        brief: args.brief,
        cutoff,
    };
    match (args.session, args.file) {
        (Some(session), None) => {
            let label = single_project_label(&args.project);
            run_extract_session(agent, &session, args.output, label, options)
        }
        (None, Some(file)) => {
            // Same default as `--session`: without -o the extract lands in the
            // central store, `<AICX_HOME>/extracts/<agent>/<source_id>[…].md`,
            // keyed by the file's own identity (stem plus a short path hash,
            // or the Grok session-dir UUID). An explicit -o keeps direct-file
            // mode free of any global AICX state, which the C7H compact-recall
            // contract relies on.
            let output = match args.output {
                Some(path) => path,
                None => default_session_extract_path_for(
                    agent.label(),
                    &default_output_source_id(agent, &file),
                    options.conversation,
                    !options.include_assistant,
                )?,
            };
            let label = single_project_label(&args.project);
            run_extract_direct_file(agent, file, output, label, options)
        }
        _ => {
            aicx::cli::failure::emit_and_error(
                &format!("aicx extract {}", agent.label()),
                json,
                aicx::cli::failure::StructuredFailure::new(
                    "missing_addressing_mode",
                    "extract requires exactly one of --session <id> or --file <path>",
                    format!(
                        "rerun as `aicx extract {} --session <id> --conversation` or `aicx extract {} --file <path> --conversation -o <path>`",
                        agent.label(),
                        agent.label()
                    ),
                ),
            );
            std::process::exit(2);
        }
    }
}

/// Run `aicx extract all`: one incremental projection pass over every
/// compatible source on this machine.
///
/// Call chain per source:
/// `SessionCatalog::scan` -> `source_handle_for_file` -> `parse_handle`
/// -> `timeline_entries_from_model` -> `fold_shell_results`
/// -> `apply_projection_at(cutoff)` -> `write_extract_outputs`.
///
/// Everything the pass decides is recorded in the manifest, including the
/// sources it deliberately did nothing to.
fn run_extract_all(args: ExtractAllArgs) -> Result<()> {
    use aicx::extraction::bulk;

    let json_failure = aicx::cli::failure::want_json_envelope(false);
    // Decision 4: one clock read, shared by every session in the run.
    let cutoff = Utc::now();

    let agents = match resolve_bulk_agents(&args.provider) {
        Ok(agents) => agents,
        Err(failure) => {
            aicx::cli::failure::emit_and_error("aicx extract all", json_failure, failure);
            std::process::exit(2);
        }
    };

    let projection = match projection_spec_for_extract_all(&args) {
        Ok(spec) => spec,
        Err(failure) => {
            aicx::cli::failure::emit_and_error("aicx extract all", json_failure, failure);
            std::process::exit(2);
        }
    };

    let extracts_root = match &args.output {
        Some(dir) => dir.clone(),
        None => aicx::aicx_home::ensure()?.join("extracts"),
    };
    let projection_fingerprint = bulk::projection_fingerprint(&projection, args.conversation);
    let mut state = bulk::load_state(&extracts_root);
    let mut rows: Vec<bulk::ManifestEntry> = Vec::new();

    let options = ExtractFileOptions {
        include_assistant: !args.user_only,
        max_message_chars: args.max_message_chars,
        redact_secrets: args.redaction.redact_secrets,
        conversation: args.conversation,
        projection: projection.clone(),
        brief: false,
        cutoff,
    };

    for agent in &agents {
        let extract_agent = bulk_agent_to_extract_agent(*agent);
        let home = aicx::os_user_home().context("No home dir")?;
        let mut saw_dir = false;
        let mut saw_error = false;
        for root in extract_agent.session_roots(&home) {
            let present = if matches!(extract_agent, ExtractAgent::Copilot | ExtractAgent::Omp) {
                match root.try_exists() {
                    Ok(value) => value,
                    Err(error) => {
                        saw_error = true;
                        rows.push(bulk::ManifestEntry {
                            provider: agent.to_string(),
                            source_id: format!("<{agent}-catalog>"),
                            logical_session_id: None,
                            source_path: root.display().to_string(),
                            source_fingerprint: String::new(),
                            parser_version: parser_version_for(*agent).to_owned(),
                            outcome: bulk::SourceOutcome::Failed {
                                reason: error.to_string(),
                                recover: format!("aicx catalog rebuild --agent {agent}"),
                            },
                        });
                        continue;
                    }
                }
            } else {
                root.is_dir()
            };
            if !present {
                continue;
            }
            if !root.is_dir() {
                saw_error = true;
                rows.push(bulk::ManifestEntry {
                    provider: agent.to_string(),
                    source_id: format!("<{agent}-catalog>"),
                    logical_session_id: None,
                    source_path: root.display().to_string(),
                    source_fingerprint: String::new(),
                    parser_version: parser_version_for(*agent).to_owned(),
                    outcome: bulk::SourceOutcome::Failed {
                        reason: format!("session root is not a directory: {}", root.display()),
                        recover: format!("aicx catalog rebuild --agent {agent}"),
                    },
                });
                continue;
            }
            saw_dir = true;
            let sources = match aicx::session_catalog::SessionCatalog::new(*agent, &root) {
                Ok(catalog) => match catalog.scan_with_stats().result {
                    Ok(sources) => sources,
                    Err(error) => {
                        eprintln!("extract all: {agent}: catalog scan failed: {error}");
                        rows.push(bulk::ManifestEntry {
                            provider: agent.to_string(),
                            source_id: format!("<{agent}-catalog>"),
                            logical_session_id: None,
                            source_path: root.display().to_string(),
                            source_fingerprint: String::new(),
                            parser_version: parser_version_for(*agent).to_owned(),
                            outcome: bulk::SourceOutcome::Failed {
                                reason: error.to_string(),
                                recover: format!("aicx catalog rebuild --agent {agent}"),
                            },
                        });
                        continue;
                    }
                },
                Err(error) => {
                    rows.push(bulk::ManifestEntry {
                        provider: agent.to_string(),
                        source_id: format!("<{agent}-catalog>"),
                        logical_session_id: None,
                        source_path: root.display().to_string(),
                        source_fingerprint: String::new(),
                        parser_version: parser_version_for(*agent).to_owned(),
                        outcome: bulk::SourceOutcome::Failed {
                            reason: error.to_string(),
                            recover: format!("aicx catalog rebuild --agent {agent}"),
                        },
                    });
                    continue;
                }
            };

            eprintln!(
                "extract all: {agent}: {} source(s) discovered under {}",
                sources.len(),
                root.display()
            );

            for source in sources {
                let row = extract_one_source_for_bulk(
                    extract_agent,
                    *agent,
                    &source,
                    &options,
                    &extracts_root,
                    &projection_fingerprint,
                    &mut state,
                    args.rebuild,
                    args.dry_run,
                );
                rows.push(row);
            }
        }
        if !saw_dir && !saw_error {
            // A provider that never ran on this host contributes zero sources.
            // That is not "unsupported" and not a failure — it is silence, and
            // the manifest shows it as an absent provider rather than a lie.
            let listed = extract_agent
                .session_roots(&home)
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!(
                "extract all: {agent}: no session root at {listed} (provider never used here)"
            );
        }
    }

    let filters = bulk::ManifestFilters {
        roles: projection
            .roles
            .iter()
            .map(|role| role.as_cli_token().to_owned())
            .collect(),
        kinds: projection
            .kinds
            .iter()
            .map(|kind| kind.as_cli_token().to_owned())
            .collect(),
        shell_executors: projection
            .shell_executors
            .iter()
            .map(|executor| executor.as_str().to_owned())
            .collect(),
        projects: projection.project.clone(),
        hours: projection.window.hours,
        result_body: args.result.clone(),
        conversation: args.conversation,
        cutoff_utc: cutoff.to_rfc3339(),
        projection_fingerprint: projection_fingerprint.clone(),
    };
    let manifest = bulk::build_manifest(cutoff, &agents, filters, rows);
    debug_assert!(
        manifest.totals.reconciles(),
        "every discovered source must land in exactly one bucket"
    );

    if !args.dry_run {
        bulk::save_state(&extracts_root, &state)?;
        let manifest_path = bulk::save_manifest(&extracts_root, &manifest)?;
        eprintln!("extract all: manifest -> {}", manifest_path.display());
    }

    if args.json {
        println!("{}", serde_json::to_string_pretty(&manifest)?);
    } else {
        print_bulk_summary(&manifest, &extracts_root, args.dry_run);
    }

    let code = manifest.exit_code();
    if code != 0 {
        // Partial is never overall success: automation must be able to see
        // "some sources are broken" without parsing prose.
        eprintln!(
            "extract all: PARTIAL — {} of {} selected source(s) failed (exit {code})",
            manifest.totals.failed, manifest.totals.selected
        );
        std::process::exit(code);
    }
    Ok(())
}

/// Human-readable run summary on stdout: the useful result, not diagnostics.
fn print_bulk_summary(
    manifest: &aicx::extraction::bulk::BulkManifest,
    extracts_root: &Path,
    dry_run: bool,
) {
    use aicx::extraction::bulk::SourceOutcome;
    let totals = &manifest.totals;
    if dry_run {
        println!("aicx extract all — DRY RUN (nothing written)");
    }
    println!(
        "discovered {} · extracted {} · unchanged {} · empty-after-filter {} · filtered-out {} · unsupported {} · failed {}",
        totals.discovered,
        totals.extracted,
        totals.unchanged,
        totals.empty_after_filter,
        totals.filtered_out,
        totals.unsupported,
        totals.failed
    );
    if totals.discovered == 0 {
        println!(
            "no sessions found for the requested agents — this is an empty archive, not an error"
        );
        return;
    }
    for row in &manifest.entries {
        if let SourceOutcome::Extracted {
            output_path,
            entries,
        } = &row.outcome
        {
            println!(
                "{}\t{}\t{entries} entries\t{output_path}",
                row.provider, row.source_id
            );
        }
    }
    for row in &manifest.entries {
        if let SourceOutcome::Failed { reason, recover } = &row.outcome {
            println!(
                "FAILED\t{}\t{}\t{reason}\n  recover: {recover}",
                row.provider, row.source_id
            );
        }
    }
    // Unsupported sources get a bounded per-provider rollup, never a path
    // dump: on a real archive this bucket is dominated by log and checkpoint
    // files that merely live in the provider's directory, and printing 32 of
    // them would bury the failures directly above. The manifest holds the
    // paths.
    let mut unsupported_by_provider: BTreeMap<&str, u64> = BTreeMap::new();
    for row in &manifest.entries {
        if matches!(row.outcome, SourceOutcome::Unsupported { .. }) {
            *unsupported_by_provider
                .entry(row.provider.as_str())
                .or_default() += 1;
        }
    }
    for (provider, count) in unsupported_by_provider {
        println!(
            "unsupported\t{provider}\t{count} source(s) held nothing the adapter claims as a conversation (paths in the manifest)"
        );
    }
    if !dry_run {
        println!(
            "manifest: {}",
            extracts_root
                .join("_bulk")
                .join("manifest-latest.json")
                .display()
        );
    }
}

/// Adapter version string reported in the manifest and used as half of the
/// incremental cache key: a parser change invalidates cached extracts.
fn parser_version_for(agent: aicx::session_catalog::AgentKind) -> &'static str {
    aicx::parser::adapters::registered_adapter(bulk_agent_to_parser_agent(agent)).adapter_version()
}

const fn bulk_agent_to_parser_agent(
    agent: aicx::session_catalog::AgentKind,
) -> aicx::parser::engine::AgentKind {
    match agent {
        aicx::session_catalog::AgentKind::Claude => aicx::parser::engine::AgentKind::Claude,
        aicx::session_catalog::AgentKind::Codex => aicx::parser::engine::AgentKind::Codex,
        aicx::session_catalog::AgentKind::Gemini => aicx::parser::engine::AgentKind::Gemini,
        aicx::session_catalog::AgentKind::Grok => aicx::parser::engine::AgentKind::Grok,
        aicx::session_catalog::AgentKind::Junie => aicx::parser::engine::AgentKind::Junie,
        aicx::session_catalog::AgentKind::Kimi => aicx::parser::engine::AgentKind::Kimi,
        aicx::session_catalog::AgentKind::Cursor => aicx::parser::engine::AgentKind::Cursor,
        aicx::session_catalog::AgentKind::Copilot => aicx::parser::engine::AgentKind::Copilot,
        aicx::session_catalog::AgentKind::Omp => aicx::parser::engine::AgentKind::Omp,
        aicx::session_catalog::AgentKind::Agy => aicx::parser::engine::AgentKind::Agy,
    }
}

const fn bulk_agent_to_extract_agent(agent: aicx::session_catalog::AgentKind) -> ExtractAgent {
    match agent {
        aicx::session_catalog::AgentKind::Claude => ExtractAgent::Claude,
        aicx::session_catalog::AgentKind::Codex => ExtractAgent::Codex,
        aicx::session_catalog::AgentKind::Gemini => ExtractAgent::Gemini,
        aicx::session_catalog::AgentKind::Grok => ExtractAgent::Grok,
        aicx::session_catalog::AgentKind::Junie => ExtractAgent::Junie,
        aicx::session_catalog::AgentKind::Kimi => ExtractAgent::Kimi,
        aicx::session_catalog::AgentKind::Cursor => ExtractAgent::Cursor,
        aicx::session_catalog::AgentKind::Copilot => ExtractAgent::Copilot,
        aicx::session_catalog::AgentKind::Omp => ExtractAgent::Omp,
        aicx::session_catalog::AgentKind::Agy => ExtractAgent::Agy,
    }
}

/// `--provider` selection, or every registered provider when absent.
fn resolve_bulk_agents(
    requested: &[String],
) -> Result<Vec<aicx::session_catalog::AgentKind>, aicx::cli::failure::StructuredFailure> {
    use aicx::extraction::bulk::ALL_AGENTS;
    if requested.is_empty() {
        return Ok(ALL_AGENTS.to_vec());
    }
    let mut agents = Vec::with_capacity(requested.len());
    for token in requested {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let Some(agent) = ExtractAgent::from_str(token) else {
            return Err(aicx::cli::failure::StructuredFailure::new(
                "unknown_provider",
                format!("`{token}` is not a supported provider"),
                "pass one of: claude, codex, cursor, gemini, grok, junie, kimi, copilot, omp",
            ));
        };
        let agent = agent.catalog_kind();
        if !agents.contains(&agent) {
            agents.push(agent);
        }
    }
    if agents.is_empty() {
        return Err(aicx::cli::failure::StructuredFailure::new(
            "empty_provider_selection",
            "--provider was given but selected no provider",
            "drop --provider to select every provider, or name at least one",
        ));
    }
    Ok(agents)
}

/// The bulk spec: same axis resolver as the per-agent form, so the flags
/// cannot mean two different things on two surfaces.
fn projection_spec_for_extract_all(
    args: &ExtractAllArgs,
) -> Result<ProjectionSpec, aicx::cli::failure::StructuredFailure> {
    let mut spec = ProjectionSpec::default();
    conv::apply_axis_flags(
        &mut spec,
        &conv::AxisFlags {
            user_only: args.user_only,
            agent_only: args.agent_only,
            user_commands: args.user_commands,
            agent_commands: args.agent_commands,
            kinds: args.kind.clone(),
            conversation: args.conversation,
        },
    )
    .map_err(|conflict| {
        aicx::cli::failure::StructuredFailure::new(conflict.code, conflict.message, conflict.fix)
    })?;
    spec.result = conv::parse_result_body_token(&args.result).map_err(|reason| {
        aicx::cli::failure::StructuredFailure::new(
            "invalid_result_token",
            reason,
            "use --result none | head=N | full",
        )
    })?;
    spec.max_message_chars = args.max_message_chars;
    spec.window = ProjectionWindow {
        hours: (args.hours > 0).then_some(args.hours),
        since: None,
        until: None,
    };
    spec.project = args.project.clone();
    Ok(spec)
}

/// One source, start to finish, never propagating a failure out of the batch.
#[allow(clippy::too_many_arguments)]
fn extract_one_source_for_bulk(
    extract_agent: ExtractAgent,
    agent: aicx::session_catalog::AgentKind,
    source: &aicx::session_catalog::CatalogSource,
    options: &ExtractFileOptions,
    extracts_root: &Path,
    projection_fingerprint: &str,
    state: &mut aicx::extraction::bulk::BulkState,
    rebuild: bool,
    dry_run: bool,
) -> aicx::extraction::bulk::ManifestEntry {
    use aicx::extraction::bulk::{self, ManifestEntry, SourceOutcome};

    let provider = agent.to_string();
    let parser_version = parser_version_for(agent).to_owned();
    let mut source_fingerprint = bulk::source_fingerprint(
        source.fingerprint.len,
        source.fingerprint.modified_unix_nanos,
    );
    if let Some(bundle) = &source.fingerprint.bundle_fingerprint {
        source_fingerprint.push('b');
        source_fingerprint.push_str(bundle);
    }
    let row = |outcome: SourceOutcome| ManifestEntry {
        provider: provider.clone(),
        source_id: source.source_id.clone(),
        logical_session_id: source.logical_session_id.clone(),
        source_path: source.path.display().to_string(),
        source_fingerprint: source_fingerprint.clone(),
        parser_version: parser_version.clone(),
        outcome,
    };

    // Deduction before work: an mtime older than the `-H` lower bound proves
    // the source cannot hold an in-window event, so it is neither opened nor
    // cached. Recorded with its proof so the manifest does not conflate it
    // with "parsed and found nothing".
    if bulk::window_proves_empty(
        source.fingerprint.modified_unix_nanos,
        options.projection.window.hours,
        options.cutoff,
    ) {
        return row(SourceOutcome::EmptyAfterFilter {
            reason: bulk::EMPTY_BY_WINDOW_PROOF.to_owned(),
        });
    }

    let output_path = bulk_output_path(
        extracts_root,
        extract_agent.label(),
        &source.source_id,
        options,
        projection_fingerprint,
    );
    let key = bulk::state_key(&provider, &source.source_id, projection_fingerprint);

    // Incremental skip: same bytes, same parser, same view, output still there.
    if !rebuild
        && let Some(previous) = state.entries.get(&key)
        && previous.source_fingerprint == source_fingerprint
        && previous.parser_version == parser_version
        && Path::new(&previous.output_path).exists()
    {
        return row(SourceOutcome::Unchanged {
            output_path: previous.output_path.clone(),
        });
    }

    // Handle construction is the structural support boundary: a shape the
    // engine has no framing for is unsupported, not broken.
    let handle = match aicx::parser_dispatch::source_handle_for_file(
        extract_agent.parser_kind(),
        &source.source_id,
        source.logical_session_id.clone(),
        &source.path,
    ) {
        Ok(handle) => handle,
        Err(error) => {
            return row(SourceOutcome::Unsupported {
                reason: one_line(&error.to_string()),
            });
        }
    };

    let parsed = match parse_selected_source_with_basis(
        &handle,
        &options.projection,
        options.cutoff,
    ) {
        Ok(parsed) => parsed,
        Err(refusal) => {
            let text = refusal.to_string();
            // Handle construction (above) is only the *shape* boundary: a
            // `.json` under a provider directory gets a handle whatever it
            // holds. Whether the adapter ever claimed the payload as its
            // own is a separate question, and only its coverage ledger can
            // answer it — see `ParseRefusal::is_structural_non_match`.
            if refusal.is_structural_non_match() {
                let (raw, _, skipped) = refusal.evidence().unwrap_or((0, 0, String::new()));
                return row(SourceOutcome::Unsupported {
                    reason: format!(
                        "not a {} conversation: 0 of {raw} raw unit(s) claimed by the adapter ({skipped})",
                        extract_agent.label()
                    ),
                });
            }
            let in_flight = aicx::extraction::is_in_flight_failure(
                source.fingerprint.modified_unix_nanos,
                &text,
            );
            // Publish how far the adapter actually got, so triage never
            // has to re-run the parse to find out.
            let progress = refusal
                .evidence()
                .map(|(raw, consumed, skipped)| {
                    let trail = if skipped.is_empty() {
                        String::new()
                    } else {
                        format!("; skipped {skipped}")
                    };
                    format!(" ({consumed} of {raw} raw unit(s) consumed{trail})")
                })
                .unwrap_or_default();
            let reason = if in_flight {
                format!(
                    "in-flight: source is still being written ({}){progress}",
                    one_line(&text)
                )
            } else {
                format!("{}{progress}", one_line(&text))
            };
            return row(SourceOutcome::Failed {
                reason,
                recover: format!(
                    "aicx extract {} --file '{}' --conversation -o <output>",
                    extract_agent.label(),
                    source.path.display()
                ),
            });
        }
    };

    if parsed.entries.is_empty() {
        return row(SourceOutcome::EmptyAfterFilter {
            reason: bulk::EMPTY_AFTER_PROJECTION.to_owned(),
        });
    }

    if dry_run {
        return row(SourceOutcome::Extracted {
            output_path: output_path.display().to_string(),
            entries: parsed.entries.len(),
        });
    }

    let entries = parsed.entries.len();
    let render = ExtractRender {
        agent: extract_agent,
        entries: parsed.entries,
        sessions: Some(vec![source.source_id.clone()]),
        explicit_project: single_project_label(&options.projection.project),
        fallback_identity: format!("{}/{}", extract_agent.label(), source.source_id),
        output_path: output_path.clone(),
        options: ExtractFileOptions {
            projection: options.projection.clone(),
            ..*options
        },
    };
    match write_extract_outputs(render) {
        Ok(()) => {
            state.schema = bulk::BULK_STATE_SCHEMA.to_owned();
            state.entries.insert(
                key,
                bulk::BulkStateEntry {
                    source_fingerprint: source_fingerprint.clone(),
                    parser_version: parser_version.clone(),
                    output_path: output_path.display().to_string(),
                    extracted_at: options.cutoff.to_rfc3339(),
                },
            );
            row(SourceOutcome::Extracted {
                output_path: output_path.display().to_string(),
                entries,
            })
        }
        Err(error) => row(SourceOutcome::Failed {
            reason: one_line(&error.to_string()),
            recover: format!(
                "aicx extract {} --file '{}' --conversation -o <output>",
                extract_agent.label(),
                source.path.display()
            ),
        }),
    }
}

/// Where one bulk extract lands.
///
/// The projection fingerprint is appended whenever the view is narrower than
/// the razor default, so `--agent-only` and `--user-commands` runs over the
/// same session never overwrite each other's file.
fn bulk_output_path(
    extracts_root: &Path,
    agent_label: &str,
    session_id: &str,
    options: &ExtractFileOptions,
    projection_fingerprint: &str,
) -> PathBuf {
    let user_only = !options.include_assistant;
    let default_fingerprint = aicx::extraction::bulk::projection_fingerprint(
        &ProjectionSpec::default(),
        options.conversation,
    );
    let extra = (projection_fingerprint != default_fingerprint).then_some(projection_fingerprint);
    let stem = aicx::extraction::bulk::variant_stem(
        &safe_session_extract_stem(session_id),
        options.conversation,
        user_only,
        extra,
    );
    extracts_root.join(agent_label).join(format!("{stem}.md"))
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Map a catalog resolution failure into the structured CLI failure surface.
fn emit_catalog_failure(agent: ExtractAgent, error: aicx::session_catalog::CatalogError) -> ! {
    use aicx::session_catalog::CatalogError;
    let json = aicx::cli::failure::want_json_envelope(false);
    let cmd = format!("aicx extract {}", agent.label());
    let failure = match &error {
        CatalogError::InvalidQuery(query) => aicx::cli::failure::StructuredFailure::new(
            "invalid_session_reference",
            format!("session reference `{query}` is not a valid session identity"),
            "pass a session id, alias, UUID suffix (>=8 chars), or unique prefix",
        ),
        CatalogError::Missing {
            query,
            candidates_scanned,
            ..
        } => aicx::cli::failure::StructuredFailure::new(
            "session_not_found",
            format!(
                "no {} session matched `{query}` ({candidates_scanned} candidate source(s) scanned)",
                agent.label()
            ),
            "use the full session id, or list sessions with `aicx sessions list`",
        ),
        CatalogError::Ambiguous { query, candidates } => {
            let shown = candidates
                .iter()
                .take(8)
                .map(|candidate| format!("{} ({})", candidate.source_id, candidate.path.display()))
                .collect::<Vec<_>>()
                .join("; ");
            aicx::cli::failure::StructuredFailure::new(
                "session_ambiguous",
                format!(
                    "session reference `{query}` matched {} sources: {shown}",
                    candidates.len()
                ),
                "use the full session id",
            )
        }
        CatalogError::Io { path, message } => aicx::cli::failure::StructuredFailure::new(
            "session_catalog_io",
            format!("session catalog I/O error at {}: {message}", path.display()),
            "verify the source root exists and is readable",
        ),
    };
    aicx::cli::failure::emit_and_error(&cmd, json, failure);
    std::process::exit(2);
}

/// Build a direct `SourceHandle` for one already-selected artifact path.
///
/// This is the bounded first-class consumer contract (C0A §7): after the path
/// is supplied there is no discovery, no corpus scan, and no store access.
///
/// Note: multi-artifact Grok handles (chat_history + summary.json) currently
/// trip the kernel's classification evidence check on live pretty-printed
/// summaries. Cwd is recovered via path decode in the adapter; summary fusion
/// is a follow-up once WholeDocument evidence parity is fixed.
fn source_handle_for_file(
    agent: ExtractAgent,
    source_id: &str,
    logical_session_id: Option<String>,
    path: &Path,
) -> Result<aicx::parser::engine::SourceHandle> {
    aicx::parser_dispatch::source_handle_for_file(
        agent.parser_kind(),
        source_id,
        logical_session_id,
        path,
    )
}

/// For Grok `…/<uuid>/chat_history.jsonl`, prefer the parent directory UUID as
/// the source identity instead of the filename stem `chat_history`.
/// Identity of a direct-file source: the Grok session-dir UUID when the file is
/// `chat_history.jsonl` (the stem alone would be the meaningless
/// `chat_history`), otherwise the file stem. Shared by the parse path and the
/// default output path so both name the same session.
fn direct_source_id(agent: ExtractAgent, input: &Path) -> String {
    grok_direct_source_id(agent, input).unwrap_or_else(|| {
        input
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.is_empty())
            .unwrap_or("direct-source")
            .to_string()
    })
}

/// Central-store identity for `--file` without `-o`. The direct source id is
/// a bare file stem for non-Grok inputs, so two different files with the same
/// stem (`/tmp/foo/session.jsonl`, `/tmp/bar/session.jsonl`) would map to the
/// same central-store path and the later run would silently overwrite the
/// earlier extract. Suffix a short stable hash of the canonical path so
/// distinct files keep distinct extracts while re-extracting the same file
/// still lands on the same path. Grok's session-dir UUID is already unique
/// and stays unsuffixed.
fn default_output_source_id(agent: ExtractAgent, input: &Path) -> String {
    if let Some(uuid) = grok_direct_source_id(agent, input) {
        return uuid;
    }
    let stem = direct_source_id(agent, input);
    let canonical = input.canonicalize().unwrap_or_else(|_| input.to_path_buf());
    // FNV-1a, folded to 32 bits: stable across releases and platforms,
    // unlike `DefaultHasher`.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in canonical.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let short = (hash as u32) ^ ((hash >> 32) as u32);
    format!("{stem}-{short:08x}")
}

fn grok_direct_source_id(agent: ExtractAgent, path: &Path) -> Option<String> {
    if agent != ExtractAgent::Grok {
        return None;
    }
    if path.file_name().and_then(|n| n.to_str()) != Some("chat_history.jsonl") {
        return None;
    }
    let parent = path.parent()?.file_name()?.to_str()?;
    // UUID shape: 8-4-4-4-12 hex with dashes.
    if parent.len() == 36
        && parent.as_bytes().iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
    {
        Some(parent.to_ascii_lowercase())
    } else {
        None
    }
}

/// Parse the artifacts of one resolved `SourceHandle` exactly once.
///
/// This is the single C7-owned parse seam: session mode and direct-file mode
/// both come through here after resolution, so one handle can never be parsed
/// twice. Runtime dispatch currently routes through the sealed session
/// boundary (fail-closed until the per-agent adapter cuts land); C5X rewires
/// this seam to `ParserEngine::parse` + registered adapters without touching
/// the callers.
/// Parse one already-selected source exactly once.
///
/// This is the single C7-owned parse seam: session mode, direct-file mode, and
/// the claims/results/clarify lanes all come through here AFTER resolution, so
/// one selected source is never parsed twice and no bulk `extract(all) ->
/// retain(one)` path exists. `SourceHandle` seals its validated path inside
/// the parser crate, so the CLI carries the resolved path alongside the handle
/// it validated. Runtime dispatch currently routes through the sealed session
/// boundary (fail-closed until the per-agent adapter cuts land); C5X rewires
/// this seam to `ParserEngine::parse` + registered adapters without touching
/// the callers.
fn parse_selected_source_once(
    handle: &aicx::parser::engine::SourceHandle,
    projection: &ProjectionSpec,
    cutoff: DateTime<Utc>,
) -> Result<Vec<timeline::TimelineEntry>> {
    parse_selected_source_with_basis(handle, projection, cutoff)
        .map(|parsed| parsed.entries)
        .map_err(anyhow::Error::from)
}

/// The projected entries of one source plus the evidence a typed refusal
/// needs when the projection comes back empty (W2-T12 guardian on the
/// `extract --file` / `--session` seam: no silent `Wrote 0 entries`).
struct ProjectedSource {
    entries: Vec<timeline::TimelineEntry>,
    agent: aicx::parser::engine::AgentKind,
    session_id: String,
    coverage: aicx::parser::engine::CoverageReport,
    turns_before_filter: u64,
}

impl ProjectedSource {
    /// Typed refusal for an empty projection: no speech at all in the model
    /// is `EmptyConversation`; speech that the spec filtered away is
    /// `ProjectionFilteredAll`. Both carry the coverage evidence.
    fn refusal_if_empty(&self, projection: &ProjectionSpec) -> Option<RefusalReason> {
        if !self.entries.is_empty() {
            return None;
        }
        Some(if self.turns_before_filter == 0 {
            RefusalReason::empty_conversation(self.agent, self.session_id.clone(), &self.coverage)
        } else {
            RefusalReason::ProjectionFilteredAll {
                agent: self.agent,
                session_id: self.session_id.clone(),
                turns_before_filter: self.turns_before_filter,
                filter: format!(
                    "kinds={:?} roles={:?} dialog={} user_only={}",
                    projection.kinds,
                    projection.roles,
                    projection.dialog,
                    !projection.emits_role(ProjectionRole::Assistant)
                ),
                evidence: RefusalEvidence::from_coverage(
                    &self.coverage,
                    MIN_VISIBLE_TURNS,
                    0,
                    vec![format!(
                        "timeline_entries_before_filter={}",
                        self.turns_before_filter
                    )],
                ),
            }
        })
    }
}

fn parse_selected_source_with_basis(
    handle: &aicx::parser::engine::SourceHandle,
    projection: &ProjectionSpec,
    cutoff: DateTime<Utc>,
) -> std::result::Result<ProjectedSource, aicx::parser_dispatch::ParseRefusal> {
    let session = aicx::parser_dispatch::parse_handle_detailed(handle)?;
    let model = session.model();
    let entries = aicx::output::timeline_entries_from_model(model);
    let turns_before_filter = entries.len() as u64;
    // Shell actions fold with their retained result first (so the stub /
    // head / full rendering is one entry), then the spec decides what stays.
    // No role-string reducer here (W2-T13).
    let mut entries = conv::fold_shell_results(entries, projection);
    conv::apply_projection_at(&mut entries, projection, cutoff);
    Ok(ProjectedSource {
        entries,
        agent: model.provenance.agent,
        session_id: model.session_id.clone(),
        coverage: model.coverage.clone(),
        turns_before_filter,
    })
}

/// One resolved parent of the `--lineage` walk: the catalog source to parse
/// and the edge that led to it.
struct LineageHop {
    node_id: String,
    child_id: String,
    kind: LineageEdgeKind,
    source: aicx::session_catalog::CatalogSource,
}

/// Bounded header read: the provider's own statement of which conversation
/// a source is (W2-R1 `ProviderConversationRef`). Codex: `session_meta`
/// (`session_id`, `id`, `forked_from_id`, `parent_thread_id`,
/// `context_window.window_id`). Claude: first row's `sessionId` / `agentId`
/// — no session-level parent pointer exists (`parentUuid` is a per-record
/// chain shared by a fork and its origin). Meta only — never the filename.
fn read_conversation_ref(
    agent: aicx::parser::engine::AgentKind,
    store_id: &str,
    path: &Path,
) -> aicx::parser::engine::ProviderConversationRef {
    use aicx::parser::engine::ProviderConversationRef;
    const HEADER_RECORDS: usize = 8;
    const MAX_HEADER_LINE_BYTES: usize = 16 * 1024 * 1024;
    let fallback = ProviderConversationRef::from_store_id(agent, store_id);
    let Ok(file) = fs::File::open(path) else {
        return fallback;
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let field = |value: &serde_json::Value, keys: &[&str]| -> Option<String> {
        let mut current = value;
        for key in keys {
            current = current.get(*key)?;
        }
        current
            .as_str()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    };
    for _ in 0..HEADER_RECORDS {
        line.clear();
        let Ok(read) = reader.read_line(&mut line) else {
            break;
        };
        if read == 0 {
            break;
        }
        if line.len() > MAX_HEADER_LINE_BYTES {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line.trim_end()) else {
            continue;
        };
        match agent {
            aicx::parser::engine::AgentKind::Codex => {
                if value.get("type").and_then(serde_json::Value::as_str) != Some("session_meta") {
                    continue;
                }
                let thread_id = field(&value, &["payload", "id"]);
                let forked_from_id = field(&value, &["payload", "forked_from_id"])
                    .or_else(|| field(&value, &["forked_from_id"]));
                let parent_thread_id = field(&value, &["payload", "parent_thread_id"]);
                let window_id = field(&value, &["payload", "context_window", "window_id"]);
                let mut unobserved = Vec::new();
                for (name, present) in [
                    ("thread_id", thread_id.is_some()),
                    ("forked_from_id", forked_from_id.is_some()),
                    ("parent_thread_id", parent_thread_id.is_some()),
                    ("window_id", window_id.is_some()),
                ] {
                    if !present {
                        unobserved.push(name.to_owned());
                    }
                }
                return ProviderConversationRef::Codex {
                    tree_session_id: field(&value, &["payload", "session_id"])
                        .or_else(|| thread_id.clone())
                        .unwrap_or_else(|| store_id.to_owned()),
                    thread_id,
                    forked_from_id,
                    parent_thread_id,
                    window_id,
                    unobserved,
                };
            }
            aicx::parser::engine::AgentKind::Claude => {
                let Some(session_id) =
                    field(&value, &["sessionId"]).or_else(|| field(&value, &["session_id"]))
                else {
                    continue;
                };
                let agent_id = field(&value, &["agentId"]);
                let unobserved = if agent_id.is_some() {
                    Vec::new()
                } else {
                    vec!["agent_id".to_owned()]
                };
                return ProviderConversationRef::Claude {
                    session_id,
                    agent_id,
                    unobserved,
                };
            }
            _ => return fallback,
        }
    }
    fallback
}

/// Walk declared parents (`forked_from_id`, then `parent_thread_id`) through
/// the session catalog into a [`LineageGraph`]. `depth` is the number of
/// parents to expand (`LINEAGE_UNBOUNDED` = until a root). Cycles and
/// unresolvable parents stop the walk and are recorded on the graph.
/// Claude sources declare no parent; their shared-prefix fork is reported as
/// such (detection needs a catalog prefix index, not guessed here).
fn walk_lineage(
    catalog: &aicx::session_catalog::SessionCatalog,
    agent: aicx::parser::engine::AgentKind,
    root: &aicx::session_catalog::CatalogSource,
    depth: usize,
) -> (LineageGraph, Vec<LineageHop>) {
    let root_ref = read_conversation_ref(agent, &root.source_id, &root.path);
    let mut graph = LineageGraph::new(root_ref.clone(), Vec::new());
    let mut hops: Vec<LineageHop> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    seen.insert(root.source_id.clone());
    // (child node id, child source, child ref, level)
    let mut frontier = vec![(
        root_ref.node_id().to_owned(),
        root.clone(),
        root_ref,
        0usize,
    )];
    while let Some((child_id, _child_source, child_ref, level)) = frontier.pop() {
        for (pointer, parent_id) in child_ref.declared_parents() {
            let kind = match pointer {
                "parent_thread_id" => LineageEdgeKind::ParentThread,
                _ => LineageEdgeKind::DeclaredFork,
            };
            if level >= depth {
                eprintln!(
                    "extract: lineage depth {depth} reached; parent `{parent_id}` not expanded"
                );
                graph.attach_unresolved(&child_id, parent_id, kind);
                continue;
            }
            if seen.contains(parent_id) {
                eprintln!("extract: lineage cycle at `{parent_id}`; walk stopped");
                continue;
            }
            match catalog.resolve(parent_id) {
                Ok(resolved) => {
                    let parent_ref = read_conversation_ref(
                        agent,
                        &resolved.source.source_id,
                        &resolved.source.path,
                    );
                    let parent_node = parent_ref.node_id().to_owned();
                    seen.insert(resolved.source.source_id.clone());
                    if graph.attach_parent(&child_id, parent_ref.clone(), kind, true, Vec::new()) {
                        hops.push(LineageHop {
                            node_id: parent_node.clone(),
                            child_id: child_id.clone(),
                            kind,
                            source: resolved.source.clone(),
                        });
                        frontier.push((parent_node, resolved.source, parent_ref, level + 1));
                    }
                }
                Err(_) => graph.attach_unresolved(&child_id, parent_id, kind),
            }
        }
    }
    (graph, hops)
}

/// Resolve one session across every store the agent occupies.
///
/// omp keeps `~/.omp` ahead of upstream `~/.pi`. A missing root is skipped.
/// `Missing` tries the next root. `Ambiguous` and I/O fail immediately.
/// Permission errors on Copilot and omp are not treated as an empty store.
fn resolve_extract_session(
    agent: ExtractAgent,
    home: &Path,
    query: &str,
) -> Result<
    (
        aicx::session_catalog::SessionCatalog,
        aicx::session_catalog::ResolvedSource,
        aicx::session_catalog::CatalogIoStats,
    ),
    aicx::session_catalog::CatalogError,
> {
    use aicx::session_catalog::{CatalogError, SessionCatalog};
    let mut scanned = 0usize;
    for root in agent.session_roots(home) {
        let present = if matches!(agent, ExtractAgent::Copilot | ExtractAgent::Omp) {
            match root.try_exists() {
                Ok(value) => value,
                Err(error) => {
                    return Err(CatalogError::Io {
                        path: root,
                        message: error.to_string(),
                    });
                }
            }
        } else {
            root.is_dir()
        };
        if !present {
            continue;
        }
        let catalog = SessionCatalog::new(agent.catalog_kind(), &root)?;
        let lookup = catalog.resolve_with_stats(query);
        scanned += lookup.stats.metadata_candidates;
        match lookup.result {
            Ok(resolved) => return Ok((catalog, resolved, lookup.stats)),
            Err(CatalogError::Missing { .. }) => continue,
            Err(error) => return Err(error),
        }
    }
    Err(CatalogError::Missing {
        query: query.to_string(),
        agent: agent.catalog_kind(),
        candidates_scanned: scanned,
    })
}

/// Run `aicx extract <agent> --session <id>`: resolve the session catalog
/// first (bounded identity headers, zero body reads), then parse exactly the
/// one resolved source and project it. The default output path encodes both
/// the `--conversation` and `--user-only` axes so the four modes never
/// collide:
///
/// * `~/.aicx/extracts/<agent>/<session_id>.md`
/// * `~/.aicx/extracts/<agent>/<session_id>_user.md` (`--user-only`)
/// * `~/.aicx/extracts/<agent>/<session_id>_conversation.md` (`--conversation`)
/// * `~/.aicx/extracts/<agent>/<session_id>_conversation_user.md` (both)
fn run_extract_session(
    agent: ExtractAgent,
    session_reference: &str,
    output: Option<PathBuf>,
    explicit_project: Option<String>,
    options: ExtractFileOptions,
) -> Result<()> {
    let home = aicx::source_path::discovery_home().context("No source home")?;
    let (catalog, resolved, lookup_stats) =
        resolve_extract_session(agent, &home, session_reference)
            .unwrap_or_else(|error| emit_catalog_failure(agent, error));
    if let Some(notice) = &resolved.substitution_notice {
        eprintln!("{notice}");
    }
    // Locate-before-parse proof surface (instrumented CLI contract): the
    // catalog inspected bounded headers only, and exactly one source moves on
    // to the single parse pass below.
    eprintln!(
        "extract: resolved `{}` -> `{}` via {:?} ({})",
        session_reference,
        resolved.source.source_id,
        resolved.matched_by,
        resolved.source.path.display()
    );
    eprintln!(
        "extract: catalog_candidates={} catalog_files_opened={} catalog_body_reads={} sources_parsed=1",
        lookup_stats.metadata_candidates, lookup_stats.files_opened, lookup_stats.body_reads
    );

    // Contract discipline: the resolved source must produce a valid direct
    // handle (validated path, explicit finite artifact list) before parsing.
    let handle = source_handle_for_file(
        agent,
        &resolved.source.source_id,
        resolved.source.logical_session_id.clone(),
        &resolved.source.path,
    )?;
    // Grok may attach sibling summary.json for cwd/title/timestamps; other
    // agents stay single-artifact.
    debug_assert!(!handle.artifacts().is_empty());

    if options.brief {
        let output = match output {
            Some(path) => path,
            None => {
                let stem = format!(
                    "{}_brief",
                    safe_session_extract_stem(&resolved.source.source_id)
                );
                default_session_extract_path_for_stem(agent.label(), &stem)?
            }
        };
        return run_extract_brief(&handle, &output, options.redact_secrets);
    }

    let mut entries = parse_selected_source_once(&handle, &options.projection, options.cutoff)?;
    if entries.is_empty() {
        anyhow::bail!(
            "Resolved session `{}` to `{}`, but no entries were extractable from {} for agent `{}`.",
            session_reference,
            resolved.source.source_id,
            resolved.source.path.display(),
            agent.label(),
        );
    }

    // `--lineage[=N]`: parent sessions from `session_meta.forked_from_id`,
    // resolved through the same catalog (meta, not names). Parents are
    // parsed once each through the same projection; the walk itself is
    // emitted as `LineageMeta` entries the spec already admits.
    let mut session_ids = vec![resolved.source.source_id.clone()];
    if let Some(depth) = options.projection.lineage_depth {
        let (mut graph, hops) =
            walk_lineage(&catalog, agent.parser_kind(), &resolved.source, depth);
        if graph.is_root_only() {
            eprintln!(
                "extract: lineage: `{}` declares no parent in its session meta ({} sources carry none at session level; codex rollouts do — a Claude fork shares its origin's record prefix and is reported as shared_prefix only when both files are laid together)",
                resolved.source.source_id,
                agent.label()
            );
        }
        // Parents are parsed once each through the same projection and laid
        // under the child WITHOUT doubling inherited history: shared records
        // stay once (tagged `inherited_from`), the parent's own branch is
        // tagged `parent_only`, compactions stay epochs of their node.
        let own_before = entries.len();
        let root_id = graph.root.clone();
        if let Some(root) = graph.node_mut(&root_id) {
            root.own_entries = own_before;
        }
        for hop in &hops {
            let parent_handle = source_handle_for_file(
                agent,
                &hop.source.source_id,
                hop.source.logical_session_id.clone(),
                &hop.source.path,
            )?;
            let parent_entries =
                parse_selected_source_once(&parent_handle, &options.projection, options.cutoff)?;
            let parent_ref = graph
                .node(&hop.node_id)
                .map(|node| node.conversation.clone())
                .unwrap_or_else(|| {
                    aicx::parser::engine::ProviderConversationRef::from_store_id(
                        agent.parser_kind(),
                        &hop.source.source_id,
                    )
                });
            let merged = conv::merge_inherited(
                std::mem::take(&mut entries),
                parent_entries,
                &parent_ref,
                hop.kind,
            );
            eprintln!(
                "extract: lineage parent `{}` <- `{}`: {} inherited (counted once), {} parent-only ({})",
                hop.node_id,
                hop.child_id,
                merged.inherited_from_parent,
                merged.parent_only,
                hop.source.path.display()
            );
            if let Some(child) = graph.node_mut(&hop.child_id) {
                child.inherited_entries += merged.inherited_from_parent;
                child.own_entries = child
                    .own_entries
                    .saturating_sub(merged.inherited_from_parent);
            }
            if let Some(parent) = graph.node_mut(&hop.node_id) {
                parent.own_entries = merged.parent_only + merged.inherited_from_parent;
            }
            entries = merged.entries;
            session_ids.push(hop.source.source_id.clone());
        }
        for line in graph.render_lines() {
            eprintln!("extract: {line}");
        }
        let anchor = entries
            .iter()
            .map(|entry| entry.timestamp)
            .min()
            .unwrap_or_else(Utc::now);
        entries.extend(conv::lineage_entries(agent.label(), &graph, anchor));
    }

    let output_path = match output {
        Some(path) => path,
        // `user_only` is a distinct output axis: a user-only extract must not
        // overwrite the both-roles extract of the same session/mode.
        None => default_session_extract_path_for(
            agent.label(),
            &resolved.source.source_id,
            options.conversation,
            !options.include_assistant,
        )?,
    };

    let session_label = resolved.source.source_id.clone();
    write_extract_outputs(ExtractRender {
        agent,
        entries,
        sessions: Some(session_ids),
        explicit_project,
        fallback_identity: format!("{}/{}", agent.label(), session_label),
        output_path: output_path.clone(),
        options,
    })?;

    eprintln!(
        "Extracted session `{}` ({}) -> {}",
        session_label,
        agent.label(),
        output_path.display()
    );
    Ok(())
}

/// Run `aicx extract <agent> --file <path> -o <out>`: direct handle from the
/// supplied path, no catalog scan, no global AICX state, single parse pass.
/// `extract … --brief`: parse once to the [`SessionModel`], distill through
/// the agent's registered lane (`GenericLane` fail-open for lanes that have
/// not landed), and write the inverted-pyramid brief. The distillate values
/// are the same ones the card/index materialization consumes — one
/// implementation, two consumers (`docs/DISTILL_CONTRACT.md`).
fn run_extract_brief(
    handle: &aicx::parser::engine::SourceHandle,
    output: &Path,
    redact: bool,
) -> Result<()> {
    let session = aicx::parser_dispatch::parse_handle(handle)?;
    let model = session.into_model();
    let registry = aicx::extraction::distill::LaneRegistry::with_default_lanes();
    let lane = registry.lane_for(model.provenance.agent);
    let distillates = lane.distill(&model);
    let brief = aicx::extraction::brief::render_brief(&model, &distillates);
    // --brief inherits the default-on redaction contract: the distillate
    // text must not persist source secrets the timeline path would scrub.
    let brief = if redact {
        aicx::redact::redact_secrets(&brief)
    } else {
        brief
    };
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(output, &brief)
        .with_context(|| format!("cannot write brief to {}", output.display()))?;
    println!(
        "Wrote brief: {} ({} segment(s), lane `{}`)",
        output.display(),
        distillates.len(),
        lane.lane_name()
    );
    Ok(())
}

fn run_extract_direct_file(
    agent: ExtractAgent,
    input: PathBuf,
    output_path: PathBuf,
    explicit_project: Option<String>,
    options: ExtractFileOptions,
) -> Result<()> {
    let file_label = input
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_else(|| "(unknown)".to_string());
    let source_id = direct_source_id(agent, &input);

    // Direct mode accepts exactly one finite parser artifact. Directory
    // discovery belongs to the catalog/importer boundary.
    if input.is_dir() {
        anyhow::bail!(
            "directory session inputs are not parser artifacts; select the concrete session file"
        );
    }
    let handle = source_handle_for_file(agent, &source_id, Some(source_id.clone()), &input)?;
    debug_assert!(!handle.artifacts().is_empty());
    eprintln!("extract: catalog_files_opened=0 sources_parsed=1");

    if options.projection.lineage_depth.is_some() {
        eprintln!(
            "extract: lineage: --file has no session catalog; the forked_from_id walk needs --session"
        );
    }
    if options.brief {
        return run_extract_brief(&handle, &output_path, options.redact_secrets);
    }
    let parsed = parse_selected_source_with_basis(&handle, &options.projection, options.cutoff)
        .map_err(anyhow::Error::from)?;
    if let Some(refusal) = parsed.refusal_if_empty(&options.projection) {
        // Typed refusal instead of a silent `Wrote 0 entries` (W2-T12 on the
        // direct-file seam; oracle `grok-019fdeca-typed-refusal`).
        return Err(anyhow::Error::new(refusal));
    }
    let entries = parsed.entries;

    let fallback_identity = if options.conversation {
        "file input".to_string()
    } else {
        format!("file: {file_label}")
    };
    write_extract_outputs(ExtractRender {
        agent,
        entries,
        sessions: None,
        explicit_project,
        fallback_identity,
        output_path,
        options,
    })
}

/// One fully-parsed extraction ready for rendering.
struct ExtractRender {
    agent: ExtractAgent,
    entries: Vec<timeline::TimelineEntry>,
    /// Session ids for the report header; derived from entries when `None`.
    sessions: Option<Vec<String>>,
    explicit_project: Option<String>,
    fallback_identity: String,
    output_path: PathBuf,
    options: ExtractFileOptions,
}

/// Render one parsed extraction to Markdown or JSON, in conversation or
/// full-report mode. Projection only: the raw source is never re-opened here,
/// and nothing is written to the legacy card archive. Output is written only
/// after the parse succeeded, so a fatal parse can never leave partial files.
fn write_extract_outputs(render: ExtractRender) -> Result<()> {
    let ExtractRender {
        agent,
        entries,
        sessions,
        explicit_project,
        fallback_identity,
        output_path,
        options,
    } = render;
    let mut entries = entries;
    entries.sort_by_key(|entry| entry.timestamp);

    let (mut entries, collapse_stats) =
        aicx_parser::collapse_repeats(entries, aicx_parser::DEFAULT_THRESHOLD_LINES);
    if collapse_stats.messages_collapsed > 0 {
        eprintln!(
            "Collapsed {} repeated message body/bodies (saved {} bytes)",
            collapse_stats.messages_collapsed, collapse_stats.bytes_saved,
        );
    }

    if options.redact_secrets {
        for entry in &mut entries {
            entry.message = aicx::redact::redact_secrets(&entry.message);
        }
    }

    let sessions = sessions.unwrap_or_else(|| {
        let mut ids: Vec<String> = entries.iter().map(|e| e.session_id.clone()).collect();
        ids.sort();
        ids.dedup();
        ids
    });

    let inferred_repos = sources::repo_labels_from_entries(&entries, &[]);
    let project_identity = explicit_project.unwrap_or_else(|| {
        if inferred_repos.is_empty() {
            fallback_identity
        } else {
            inferred_repos.join("+")
        }
    });

    let hours_back = entries
        .first()
        .map(|entry| (Utc::now() - entry.timestamp).num_hours().max(0) as u64)
        .unwrap_or(0);

    let metadata = ReportMetadata {
        generated_at: Utc::now(),
        project_filter: Some(project_identity.clone()),
        hours_back,
        total_entries: entries.len(),
        sessions,
    };

    let ext = output_path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("md")
        .to_lowercase();

    if options.conversation {
        let projection =
            conv::project_conversation(&entries, &[project_identity], &options.projection);
        let extract_stats = output::ConversationExtractStats {
            aicx_version: env!("CARGO_PKG_VERSION"),
            redaction_enabled: options.redact_secrets,
            raw_entries: entries.len(),
            conversation_messages: projection.messages.len(),
            conversation_projection: conv::PROJECTION_LABEL,
            exact_short_duplicates_dropped: projection.exact_short_duplicates_dropped,
            harness_noise_dropped: projection.harness_noise_dropped,
        };
        if ext == "json" {
            output::write_conversation_json_with_redaction(
                &output_path,
                &projection.messages,
                &metadata,
                &extract_stats,
                false,
            )?;
        } else {
            output::write_conversation_markdown_with_redaction(
                &output_path,
                &projection.messages,
                &metadata,
                false,
            )?;
        }
    } else if ext == "json" {
        output::write_json_report_to_path(&output_path, &entries, &metadata)?;
    } else {
        output::write_markdown_report_to_path(
            &output_path,
            &entries,
            &metadata,
            options.max_message_chars,
            None,
        )?;
    }

    let output_lines = BufReader::new(
        fs::File::open(&output_path)
            .with_context(|| format!("Failed to open extract: {}", output_path.display()))?,
    )
    .lines()
    .try_fold(0usize, |count, line| line.map(|_| count + 1))
    .with_context(|| format!("Failed to count extract lines: {}", output_path.display()))?;

    eprintln!(
        "Wrote {} entries / {} lines ({}) -> {}",
        entries.len(),
        output_lines,
        agent.label(),
        output_path.display()
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
struct StoreScopeSurface {
    requested_source_filters: Option<Vec<String>>,
    resolved_repositories: Vec<String>,
    includes_non_repository_contexts: bool,
    resolved_store_buckets: BTreeMap<String, BTreeMap<String, usize>>,
}

impl StoreScopeSurface {
    fn empty(requested_filters: &[String]) -> Self {
        Self {
            requested_source_filters: normalized_requested_source_filters(requested_filters),
            resolved_repositories: Vec::new(),
            includes_non_repository_contexts: false,
            resolved_store_buckets: BTreeMap::new(),
        }
    }
}

fn normalized_requested_source_filters(requested_filters: &[String]) -> Option<Vec<String>> {
    if requested_filters.is_empty() {
        None
    } else {
        Some(requested_filters.to_vec())
    }
}

fn render_requested_source_filters(requested_filters: &[String]) -> String {
    if requested_filters.is_empty() {
        "(all sources)".to_string()
    } else {
        requested_filters.join(", ")
    }
}

const INCREMENTAL_LEGACY_NOTE: &str =
    "# Note: --incremental is now the default and will be removed in 0.8.0";
const LEGACY_ALL_WATERMARK_AGENTS: &[&str] =
    &["claude", "codex", "gemini", "junie", "grok", "codescribe"];
const LEGACY_ALL_WATERMARK_KEY: &str = "claude+codex+gemini+junie+grok+codescribe";
/// The `all` composition since kimi joined the extractor fleet. Watermarks
/// keyed by the older composition migrate forward through
/// [`extraction_source_key_aliases`], so the first kimi-aware `all` run stays
/// incremental instead of rescanning every source from scratch.
const ALL_WATERMARK_AGENTS: &[&str] = &[
    "claude",
    "codex",
    "gemini",
    "junie",
    "grok",
    "kimi",
    "cursor",
    "copilot",
    "omp",
    "agy",
    "codescribe",
];

/// The `all` composition the kimi-aware build recorded under (normalized:
/// sorted + `+`-joined). The first cursor-aware `all` run inherits this
/// watermark through [`extraction_source_key_aliases`] instead of rescanning
/// every incumbent provider from scratch.
const KIMI_ALL_WATERMARK_KEY: &str = "claude+codescribe+codex+gemini+grok+junie+kimi";
/// Incumbent composition before Copilot joined. Its watermark never covers Copilot.
const CURSOR_ALL_WATERMARK_KEY: &str = "claude+codescribe+codex+cursor+gemini+grok+junie+kimi";
/// Incumbent composition before omp joined. Its watermark never covers omp.
const COPILOT_ALL_WATERMARK_KEY: &str =
    "claude+codescribe+codex+copilot+cursor+gemini+grok+junie+kimi";
/// Incumbent composition before agy joined. Its watermark never covers agy.
const OMP_ALL_WATERMARK_KEY: &str =
    "claude+codescribe+codex+copilot+cursor+gemini+grok+junie+kimi+omp";

fn normalized_source_key_parts<'a>(parts: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut normalized = parts
        .into_iter()
        .map(str::to_ascii_lowercase)
        .collect::<Vec<_>>();
    normalized.sort_unstable();
    normalized
}

fn normalized_project_source_key(project: &[String]) -> String {
    if project.is_empty() {
        "all".to_string()
    } else {
        normalized_source_key_parts(project.iter().map(String::as_str)).join("+")
    }
}

fn normalized_agent_source_key(agents: &[&str]) -> String {
    let normalized_agents = normalized_source_key_parts(agents.iter().copied());
    let legacy_all_agents =
        normalized_source_key_parts(LEGACY_ALL_WATERMARK_AGENTS.iter().copied());
    if normalized_agents == legacy_all_agents {
        LEGACY_ALL_WATERMARK_KEY.to_string()
    } else {
        normalized_agents.join("+")
    }
}

fn extraction_source_key(agents: &[&str], project: &[String]) -> String {
    let agent_key = normalized_agent_source_key(agents);
    let project_key = normalized_project_source_key(project);
    format!("{agent_key}:{project_key}")
}

fn extraction_source_key_aliases(agents: &[&str], project: &[String]) -> Vec<String> {
    let project_key = normalized_project_source_key(project);
    let mut aliases = Vec::new();
    let requested = normalized_source_key_parts(agents.iter().copied());
    if requested == normalized_source_key_parts(ALL_WATERMARK_AGENTS.iter().copied()) {
        // The current `all` inherits the newest watermark any older `all`
        // composition recorded; without this the upgrade would force a full
        // rescan of every provider it already processed. The inherited
        // watermark covers only the agents named in the recording key —
        // `watermark_covered_agents` exempts the newcomer, or its whole
        // pre-upgrade history would be skipped as if already ingested.
        aliases.push(format!("{OMP_ALL_WATERMARK_KEY}:{project_key}"));
        aliases.push(format!("{COPILOT_ALL_WATERMARK_KEY}:{project_key}"));
        aliases.push(format!("{CURSOR_ALL_WATERMARK_KEY}:{project_key}"));
        aliases.push(format!("{KIMI_ALL_WATERMARK_KEY}:{project_key}"));
        aliases.push(format!("{LEGACY_ALL_WATERMARK_KEY}:{project_key}"));
        aliases.push(format!(
            "claude+codex+gemini+junie+codescribe:{project_key}"
        ));
        aliases.push(format!("claude+codex+gemini:{project_key}"));
        aliases.push(format!("claude+codex+gemini+junie:{project_key}"));
        return aliases;
    }
    if requested == normalized_source_key_parts(LEGACY_ALL_WATERMARK_AGENTS.iter().copied()) {
        aliases.push(format!(
            "claude+codex+gemini+junie+codescribe:{project_key}"
        ));
        aliases.push(format!(
            "claude+codex+gemini+junie+grok+codescribe:{project_key}"
        ));
        aliases.push(format!("claude+codex+gemini:{project_key}"));
        aliases.push(format!("claude+codex+gemini+junie:{project_key}"));
    }
    aliases
}

/// Agent names the stored watermark for `source_key` honestly covers.
///
/// A composite watermark key (`claude+codex+…:all`) claims coverage only for
/// the agents named in the key that recorded it. When the `all` composition
/// grows, alias migration carries the old watermark forward for the
/// incumbents, but a newcomer has no extraction history behind that
/// timestamp — its sources must fall back to the raw cutoff, or their whole
/// pre-upgrade history is skipped as if already ingested.
fn watermark_covered_agents(
    state: &StateManager,
    source_key: &str,
    source_aliases: &[String],
) -> BTreeSet<String> {
    if state.get_watermark(source_key).is_some() {
        return agent_names_in_watermark_key(source_key);
    }
    source_aliases
        .iter()
        .filter(|alias| state.get_watermark(alias).is_some())
        .flat_map(|alias| agent_names_in_watermark_key(alias))
        .collect()
}

fn agent_names_in_watermark_key(key: &str) -> BTreeSet<String> {
    let agents = key.split_once(':').map_or(key, |(agents, _)| agents);
    agents.split('+').map(str::to_owned).collect()
}

fn warn_incremental_legacy_flag(flag_used: bool) {
    if flag_used {
        eprintln!("{INCREMENTAL_LEGACY_NOTE}");
    }
}

/// Default delay (seconds) after emitting a mutation warning, giving the
/// operator a window to Ctrl-C before any filesystem writes start. The
/// delay is configurable via the `AICX_MUTATION_WARN_DELAY_SECONDS` env
/// var so CI / wrappers can shorten it. Set to `0` for no pause.
const MUTATION_WARN_DELAY_SECONDS_DEFAULT: u64 = 3;

/// Emit a non-blocking note before a subcommand starts mutating the
/// resolved AICX home, then sleep briefly so the operator can Ctrl-C if they
/// invoked the command by accident.
///
/// Mutating commands can write reports, migration recovery, state, or index
/// artifacts under AICX home. Operators occasionally
/// trigger them by accident (typoed subcommand, muscle-memory from a
/// different repo, etc.). This warning gives a 3-second confirmation
/// window without changing the dry-run-default polarity (that lands in
/// D4 if approved).
///
/// Suppressed entirely when `AICX_NO_MUTATION_WARN=1` is set so shipped
/// scripts (`vc-init`, `vibecrafted-mcp`, `install.sh`, automation) can
/// invoke `aicx` programmatically without the pause.
///
/// The delay (default 3s) is configurable via
/// `AICX_MUTATION_WARN_DELAY_SECONDS`. A value of `0` keeps the warning
/// but skips the sleep entirely.
/// Legacy spellings kept only so old scripts keep resolving; they never show
/// up in any help, short or full.
const ALWAYS_HIDDEN_COMMANDS: &[&str] = &["dashboard-serve", "reports-extractor"];

/// Daily drivers stay on `--help`; every power-user surface is one flag away
/// (`--help-full`) instead of being deleted, so scripts and the wizard keep
/// working while the front door lists what a newcomer needs.
fn full_help_command() -> clap::Command {
    Cli::command().mut_subcommands(|sub| {
        let legacy = ALWAYS_HIDDEN_COMMANDS.contains(&sub.get_name());
        sub.hide(legacy)
    })
}

fn warn_pending_mutation(cmd: &str) {
    if mutation_warn_suppressed() {
        return;
    }
    let delay = mutation_warn_delay_seconds();
    let root = mutation_warn_root_display();
    if delay == 0 {
        eprintln!(
            "aicx {cmd}: note: about to write to {root}. Pass --dry-run to preview \
             (where supported) or set AICX_NO_MUTATION_WARN=1 to silence this note."
        );
        return;
    }
    eprintln!(
        "aicx {cmd}: note: about to write to {root}. Pass --dry-run to preview \
         (where supported) or Ctrl-C within {delay}s to abort. \
         Set AICX_NO_MUTATION_WARN=1 to silence this note."
    );
    std::thread::sleep(std::time::Duration::from_secs(delay));
}

fn mutation_warn_root_display() -> String {
    aicx::aicx_home::resolve()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|err| format!("<unresolved AICX_HOME: {err:#}>"))
}

fn mutation_warn_suppressed() -> bool {
    std::env::var("AICX_NO_MUTATION_WARN")
        .map(|value| !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false"))
        .unwrap_or(false)
}

fn mutation_warn_delay_seconds() -> u64 {
    std::env::var("AICX_MUTATION_WARN_DELAY_SECONDS")
        .ok()
        .and_then(|raw| raw.trim().parse::<u64>().ok())
        .unwrap_or(MUTATION_WARN_DELAY_SECONDS_DEFAULT)
}

fn warn_legacy_subcommand(legacy: &str, replacement: &str) {
    eprintln!("# Note: `aicx {legacy}` is deprecated; use `aicx {replacement}` instead.");
}

fn report_dedup_progress<F>(progress: &mut F, idx: usize, total: usize)
where
    F: FnMut(usize),
{
    const TICK_EVERY: usize = 500;
    let scanned = idx + 1;
    if scanned.is_multiple_of(TICK_EVERY) || scanned == total {
        progress(scanned);
    }
}

/// Per-canonical-repo dedup for the post-segmentation pipeline.
///
/// Each segment carries its own canonical repo identity via
/// `SemanticSegment::project_label()`. We dedup each segment's entries
/// against `seen_hashes` keyed on that label (and `_overlap:{label}` for
/// the cross-agent overlap bucket) instead of the legacy `_global` /
/// `project.join("+")` keys. Cross-repo content collisions therefore no
/// longer falsely dedup.
///
/// Legacy `_global` / `_overlap:_global` buckets in `state.json` are
/// ignored by this path and evicted naturally by `prune_old_hashes`.
fn dedup_segments_per_repo<F>(
    segments: Vec<timeline::SemanticSegment>,
    state: &mut StateManager,
    full_rescan: bool,
    mut progress: F,
) -> Vec<timeline::SemanticSegment>
where
    F: FnMut(usize),
{
    let total_entries: usize = segments.iter().map(|s| s.entries.len()).sum();
    let mut total_scanned: usize = 0;
    let mut out = Vec::with_capacity(segments.len());

    // Cross-segment dedup state for `--full-rescan`: indexed by
    // canonical repo slug so duplicates appearing in different segments
    // of the same repo (e.g. multiple sessions touching the same repo)
    // are deduplicated together, matching the incremental code path that
    // uses `state.is_new(&project_label, ...)` for the same purpose.
    //
    // Before this fix, the HashSets were re-created per segment, so
    // full_rescan saw segment-local dedup only — a regression vs the
    // incremental path that prompted the chatgpt-codex-connector P1
    // review comment on PR #8.
    let mut full_rescan_exact_seen: std::collections::HashMap<
        String,
        std::collections::HashSet<String>,
    > = std::collections::HashMap::new();
    let mut full_rescan_overlap_seen: std::collections::HashMap<
        String,
        std::collections::HashSet<String>,
    > = std::collections::HashMap::new();

    for seg in segments {
        let project_label = seg.project_label();
        let overlap_project = format!("_overlap:{project_label}");
        let timeline::SemanticSegment {
            repo,
            source_tier,
            kind,
            agent,
            session_id,
            entries,
        } = seg;

        let mut kept = Vec::with_capacity(entries.len());
        // Borrow a per-repo dedup bucket out of the run-wide maps so the
        // inner loop can `.insert(...)` against persistent state for
        // every segment in the same canonical repo.
        let exact_seen_this_run = full_rescan_exact_seen
            .entry(project_label.clone())
            .or_default();
        let overlap_seen_this_run = full_rescan_overlap_seen
            .entry(overlap_project.clone())
            .or_default();

        for entry in entries {
            total_scanned += 1;

            let exact = StateManager::content_hash(
                &entry.agent,
                entry.timestamp.timestamp(),
                &entry.message,
            );
            if full_rescan {
                if !exact_seen_this_run.insert(exact.clone()) {
                    report_dedup_progress(&mut progress, total_scanned - 1, total_entries);
                    continue;
                }
            } else if !state.is_new(&project_label, &exact) {
                report_dedup_progress(&mut progress, total_scanned - 1, total_entries);
                continue;
            }

            let overlap = StateManager::overlap_hash(entry.timestamp.timestamp(), &entry.message);
            if full_rescan {
                if !overlap_seen_this_run.insert(overlap.clone()) {
                    report_dedup_progress(&mut progress, total_scanned - 1, total_entries);
                    continue;
                }
            } else if !state.is_new(&overlap_project, &overlap) {
                report_dedup_progress(&mut progress, total_scanned - 1, total_entries);
                continue;
            }

            if !full_rescan {
                state.mark_seen(&project_label, exact);
                state.mark_seen(&overlap_project, overlap);
            }
            kept.push(entry);
            report_dedup_progress(&mut progress, total_scanned - 1, total_entries);
        }

        if !kept.is_empty() {
            out.push(timeline::SemanticSegment {
                repo,
                source_tier,
                kind,
                agent,
                session_id,
                entries: kept,
            });
        }
    }

    progress(total_entries);
    out
}

struct ExtractionParams<'a> {
    agents: &'a [&'a str],
    project: Vec<String>,
    hours: u64,
    output_dir: Option<&'a Path>,
    format: &'a str,
    append_to: Option<PathBuf>,
    rotate: usize,
    full_rescan: bool,
    include_assistant: bool,
    include_loctree: bool,
    project_root: Option<PathBuf>,
    force: bool,
    conversation: bool,
    redact_secrets: bool,
    emit: StdoutEmit,
}

fn all_time_cutoff() -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp(0, 0).expect("Unix epoch timestamp is valid")
}

/// Convert a lookback window (in hours) to a UTC cutoff timestamp.
///
/// Canonical time-window helper for every CLI/MCP path that asks "what is the
/// cutoff for `--hours N`?". One function, one set of semantics.
///
/// - `hours == 0` → [`all_time_cutoff`] (operator convention: 0 means all time).
/// - `hours > 0`  → `Utc::now() - hours`, with the hour count clamped to
///   `[1, i32::MAX]` (~245k years) so a wildly large `u64` cannot silently wrap
///   `as i64` to a negative value and place the cutoff in the future.
fn lookback_cutoff(hours: u64) -> DateTime<Utc> {
    if hours == 0 {
        return all_time_cutoff();
    }
    const MAX_SAFE_HOURS: i64 = i32::MAX as i64;
    let hours_i64 = i64::try_from(hours)
        .unwrap_or(MAX_SAFE_HOURS)
        .clamp(1, MAX_SAFE_HOURS);
    Utc::now() - chrono::Duration::hours(hours_i64)
}

fn emit_session_batch_summary(agent: &str, batch: &sources::SessionExtractionBatch) {
    for skip in &batch.skipped {
        eprintln!(
            "  [skip] agent={} session_id={} path={} reason={}",
            agent,
            skip.session_id,
            skip.source_path.display(),
            skip.reason
        );
        eprintln!("    recover: {}", skip.recover);
    }
    if batch.selected_sessions > 0 || !batch.skipped.is_empty() || batch.filtered_out_sessions > 0 {
        if batch.duplicate_sources > 0 {
            eprintln!(
                "  [{}] session ingest summary: ingested={} skipped={} filtered_out={} duplicate_sources={}",
                agent,
                batch.ingested_sessions,
                batch.skipped.len(),
                batch.filtered_out_sessions,
                batch.duplicate_sources
            );
        } else {
            eprintln!(
                "  [{}] session ingest summary: ingested={} skipped={} filtered_out={}",
                agent,
                batch.ingested_sessions,
                batch.skipped.len(),
                batch.filtered_out_sessions
            );
        }
    }
}

fn run_extraction(params: ExtractionParams<'_>) -> Result<()> {
    let ExtractionParams {
        agents,
        project,
        hours,
        output_dir,
        format,
        append_to,
        rotate,
        full_rescan,
        include_assistant,
        include_loctree,
        project_root,
        force,
        conversation,
        redact_secrets,
        emit,
    } = params;

    // Hold the state lock across the full read-modify-write cycle so two
    // concurrent runs cannot clobber each other's watermarks or seen hashes.
    let _state_guard = aicx::locks::acquire_exclusive(aicx::locks::state_lock_path()?)?;

    // Load state for incremental/dedup
    let mut state = StateManager::load()?;

    let cutoff = lookback_cutoff(hours);

    // Default behavior is incremental. --full-rescan and the legacy --force
    // escape hatch both mean "scan the full lookback window".
    let source_key = extraction_source_key(agents, &project);
    let source_aliases = extraction_source_key_aliases(agents, &project);
    // Compute coverage BEFORE migration writes the canonical key: a watermark
    // covers only the agents named in the key that recorded it.
    let watermark_covered = watermark_covered_agents(&state, &source_key, &source_aliases);
    state.migrate_watermark_aliases(&source_key, &source_aliases);
    let watermark = if full_rescan || force {
        None
    } else {
        state.get_watermark(&source_key)
    };

    let config = ExtractionConfig {
        project_filter: project.clone(),
        cutoff,
        include_assistant,
        watermark,
    };
    eprintln!(
        "  Requested source filters: {}",
        render_requested_source_filters(&project)
    );

    let structured_emit = matches!(emit, StdoutEmit::Json);
    let reporter = aicx::progress::select_reporter(structured_emit);
    let failures = aicx::progress::FailureLog::new();

    // ──────────────────────────────────────────────────────────────────
    // Extract phase — phased UX so `aicx all`, `aicx claude`, `aicx codex`
    // etc. don't stall silently for 15-20 minutes during a --full-rescan/-H 0
    // sweep of agent session roots.
    // Heartbeat uses exponential backoff (2s → 60s cap) so long
    // single-agent extracts emit a handful of ticks, not hundreds.
    // ──────────────────────────────────────────────────────────────────
    let source_scan_phase =
        aicx::progress::Phase::start(reporter.clone(), "source_scan", Some(agents.len() as u64));
    let mut entries = Vec::new();
    let mut selected_sessions = 0usize;
    let mut ingested_sessions = 0usize;
    let mut skipped_sessions = 0usize;
    let mut agents_done: u64 = 0;
    for &agent in agents {
        let hb = aicx::progress::Heartbeat::spawn_with_backoff(
            source_scan_phase.clone(),
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(60),
        );
        // A watermark recorded before this agent joined the composition says
        // nothing about its sources: they scan against the raw cutoff, or the
        // run silently skips the agent's whole pre-upgrade history (kimi
        // lanes on the first kimi-aware `all` run).
        let uncovered_config;
        let full_window_scan = matches!(agent, "copilot" | "omp");
        let agent_config = if watermark.is_some()
            && (!watermark_covered.contains(agent) || full_window_scan)
        {
            if full_window_scan {
                // Native events can append with the same timestamp. The
                // existing content dedup below owns incremental admission;
                // a global wall-clock watermark cannot prove source position.
                eprintln!("  [{agent}] scanning the full window for append-safe content dedup");
            } else {
                eprintln!(
                    "  [{agent}] no extraction watermark covers this agent yet; scanning the full window"
                );
            }
            uncovered_config = ExtractionConfig {
                watermark: None,
                ..config.clone()
            };
            &uncovered_config
        } else {
            &config
        };
        let agent_entries_result = match agent {
            "claude" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Claude,
                agent_config,
            ),
            "codex" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Codex,
                agent_config,
            ),
            "gemini" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Gemini,
                agent_config,
            ),
            "junie" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Junie,
                agent_config,
            ),
            "kimi" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Kimi,
                agent_config,
            ),
            "copilot" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Copilot,
                agent_config,
            ),
            "omp" => {
                sources::extract_agent_sessions(aicx::session_catalog::AgentKind::Omp, agent_config)
            }
            "agy" => {
                sources::extract_agent_sessions(aicx::session_catalog::AgentKind::Agy, agent_config)
            }
            "cursor" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Cursor,
                agent_config,
            ),
            "grok" => sources::extract_agent_sessions(
                aicx::session_catalog::AgentKind::Grok,
                agent_config,
            ),
            "codescribe" => aicx::importers::extract_codescribe(agent_config)
                .map(sources::SessionExtractionBatch::from_entries),
            "operator-md" => aicx::importers::extract_operator_markdown(agent_config)
                .map(sources::SessionExtractionBatch::from_entries),
            _ => Ok(sources::SessionExtractionBatch::default()),
        };
        hb.stop();
        let agent_batch = match agent_entries_result {
            Ok(batch) => batch,
            Err(e) => {
                let record = source_scan_phase
                    .finish_err(&e, aicx::progress::recovery_hint_for("source_scan"));
                failures.record(record);
                let _ = aicx::progress::render_failure_tail(&failures);
                return Err(e);
            }
        };
        emit_session_batch_summary(agent, &agent_batch);
        selected_sessions += agent_batch.selected_sessions;
        ingested_sessions += agent_batch.ingested_sessions;
        skipped_sessions += agent_batch.skipped.len();
        let agent_entries = agent_batch.entries;
        eprintln!("  [{}] {} entries", agent, agent_entries.len());
        entries.extend(agent_entries);
        agents_done += 1;
        source_scan_phase.tick(agents_done);
    }
    if selected_sessions > 0 && ingested_sessions == 0 && skipped_sessions == selected_sessions {
        let error = anyhow::anyhow!(
            "all {selected_sessions} selected session(s) were skipped; no invalid session was ingested"
        );
        let record = source_scan_phase
            .finish_err(&error, Some("inspect the per-session recover hints above"));
        failures.record(record);
        let _ = aicx::progress::render_failure_tail(&failures);
        std::process::exit(3);
    }
    source_scan_phase.finish_ok(format!(
        "{} agents → {} entries; ingested={} skipped={}",
        agents.len(),
        entries.len(),
        ingested_sessions,
        skipped_sessions
    ));

    // Sort by timestamp — done early so the watermark capture and
    // segmentation both see entries in canonical order.
    entries.sort_by_key(|a| a.timestamp);

    // ──────────────────────────────────────────────────────────────────
    // Watermark capture (#19): record the latest raw-extract timestamp
    // BEFORE any filtering. The post-filter survivor list cannot be
    // trusted as a watermark source — dedup or self-echo can drop the
    // tail, leaving a watermark that re-extracts the same tail forever.
    // ──────────────────────────────────────────────────────────────────
    let raw_extract_latest: Option<DateTime<Utc>> = if skipped_sessions == 0 {
        entries.last().map(|e| e.timestamp)
    } else {
        eprintln!(
            "  Watermark held: {skipped_sessions} skipped session(s) remain eligible for retry"
        );
        None
    };

    // ──────────────────────────────────────────────────────────────────
    // Redact phase (#6): redaction must happen BEFORE dedup so the hash
    // domain converges across incremental and --full-rescan/force paths.
    // ──────────────────────────────────────────────────────────────────
    if redact_secrets {
        for e in &mut entries {
            e.message = aicx::redact::redact_secrets(&e.message);
        }
    }

    // ──────────────────────────────────────────────────────────────────
    // Segment phase — moved UP so per-canonical-repo dedup (#8) can key
    // on each segment's repo identity. Progress denominator = entry
    // count so operators see real percentage during long rescans.
    // ──────────────────────────────────────────────────────────────────
    let segment_total = entries.len() as u64;
    let segment_phase =
        aicx::progress::Phase::start(reporter.clone(), "segment", Some(segment_total));
    let segments = {
        let hb = aicx::progress::Heartbeat::spawn_with_backoff(
            segment_phase.clone(),
            std::time::Duration::from_secs(2),
            std::time::Duration::from_secs(60),
        );
        let result = aicx::segmentation::semantic_segments_with_progress(&entries, |processed| {
            hb.raise_floor(processed as u64)
        });
        hb.stop();
        result
    };
    let pre_dedup: usize = segments.iter().map(|s| s.entries.len()).sum();
    let segment_count_pre = segments.len();
    segment_phase.finish_ok(format!(
        "{} entries → {} segments",
        pre_dedup, segment_count_pre
    ));

    // ──────────────────────────────────────────────────────────────────
    // Dedup phase (#8): per-canonical-repo, skipped entirely when
    // `--force` is set. Otherwise it honors `full_rescan` for intra-run
    // dedup vs cross-run state lookup.
    // ──────────────────────────────────────────────────────────────────
    let segments = if force {
        segments
    } else {
        let dedup_phase =
            aicx::progress::Phase::start(reporter.clone(), "dedup", Some(pre_dedup as u64));
        let deduped = dedup_segments_per_repo(segments, &mut state, full_rescan, |scanned| {
            dedup_phase.tick(scanned as u64)
        });
        let post = deduped.iter().map(|s| s.entries.len()).sum::<usize>();
        let skipped = pre_dedup.saturating_sub(post);
        dedup_phase.finish_ok(format!("kept {post} / {pre_dedup} (skipped {skipped})"));
        if skipped > 0 {
            eprintln!("  Dedup: {pre_dedup} → {post} entries (skipped {skipped} seen)");
        }
        deduped
    };

    // ──────────────────────────────────────────────────────────────────
    // Self-echo phase (per-segment): aicx tool-echo entries get dropped
    // within each segment; empty segments are then dropped wholesale.
    // ──────────────────────────────────────────────────────────────────
    let pre_echo: usize = segments.iter().map(|s| s.entries.len()).sum();
    let echo_phase =
        aicx::progress::Phase::start(reporter.clone(), "self_echo", Some(pre_echo as u64));
    let segments = {
        const ECHO_TICK_EVERY: usize = 500;
        let mut scanned: usize = 0;
        let mut out = Vec::with_capacity(segments.len());
        for mut seg in segments {
            seg.entries.retain(|e| {
                scanned += 1;
                if scanned.is_multiple_of(ECHO_TICK_EVERY) {
                    echo_phase.tick(scanned as u64);
                }
                !aicx::sanitize::is_self_echo(&e.message)
            });
            if !seg.entries.is_empty() {
                out.push(seg);
            }
        }
        echo_phase.tick(scanned as u64);
        out
    };
    let post_echo: usize = segments.iter().map(|s| s.entries.len()).sum();
    let echo_filtered = pre_echo.saturating_sub(post_echo);
    echo_phase.finish_ok(format!(
        "kept {post_echo} / {pre_echo} (filtered {echo_filtered})"
    ));
    if echo_filtered > 0 {
        eprintln!("  Filtered {echo_filtered} self-echo entries");
    }

    // Reassemble a flat, timestamp-ordered Vec for downstream formatters
    // (sessions list, markdown/json reports, conversation projection).
    // We clone — segments still own the canonical entries for the
    // store_segments_at call below.
    let mut output_entries: Vec<timeline::TimelineEntry> = segments
        .iter()
        .flat_map(|s| s.entries.iter().cloned())
        .collect();
    output_entries.sort_by_key(|e| e.timestamp);

    let mut sessions: Vec<String> = output_entries
        .iter()
        .map(|e| e.session_id.clone())
        .collect();
    sessions.sort();
    sessions.dedup();

    let metadata = ReportMetadata {
        generated_at: Utc::now(),
        project_filter: if project.is_empty() {
            None
        } else {
            Some(project.join(", "))
        },
        hours_back: hours,
        total_entries: output_entries.len(),
        sessions,
    };

    let all_written_paths: Vec<std::path::PathBuf> = Vec::new();
    let written_empty_body_skipped = 0usize;
    let scope_surface = StoreScopeSurface::empty(&project);

    if !output_entries.is_empty() {
        // Chunk phase — segments were prepared upstream (per-canonical-repo
        // dedup + self_echo). Denominator is segments so `current/total`
        // reflects actual write progress.
        //
        // Card mill deleted: never write ~/.aicx/store cards. Entries stay
        // in memory for optional local reports only.
        eprintln!(
            "  Card mill removed: not writing ~/.aicx/store cards ({} entries kept in memory for reports only).",
            output_entries.len()
        );
        eprintln!("  Identity path: `aicx catalog rebuild` → `aicx extract` → `aicx index`");
    }

    // stdout emission (integration-friendly).
    match emit {
        StdoutEmit::Paths => {
            // agent-readable paths (one per line)
            for path in &all_written_paths {
                println!("{}", path.display());
            }
        }
        StdoutEmit::Json => {
            let store_paths: Vec<String> = all_written_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();

            if conversation {
                #[derive(Serialize)]
                struct JsonConvStdout<'a> {
                    generated_at: chrono::DateTime<Utc>,
                    project_filter: &'a Option<String>,
                    hours_back: u64,
                    total_messages: usize,
                    sessions: &'a [String],
                    #[serde(flatten)]
                    scope: &'a StoreScopeSurface,
                    messages: Vec<timeline::ConversationMessage>,
                    store_paths: Vec<String>,
                    written_empty_body_skipped: usize,
                }

                let conv_msgs = sources::to_conversation(&output_entries, &project);
                let report = JsonConvStdout {
                    generated_at: metadata.generated_at,
                    project_filter: &metadata.project_filter,
                    hours_back: metadata.hours_back,
                    total_messages: conv_msgs.len(),
                    sessions: &metadata.sessions,
                    scope: &scope_surface,
                    messages: conv_msgs,
                    store_paths,
                    written_empty_body_skipped,
                };
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                #[derive(Serialize)]
                struct JsonStdoutReport<'a> {
                    generated_at: chrono::DateTime<Utc>,
                    project_filter: &'a Option<String>,
                    hours_back: u64,
                    total_entries: usize,
                    sessions: &'a [String],
                    #[serde(flatten)]
                    scope: &'a StoreScopeSurface,
                    entries: &'a [timeline::TimelineEntry],
                    store_paths: Vec<String>,
                    written_empty_body_skipped: usize,
                }

                let report = JsonStdoutReport {
                    generated_at: metadata.generated_at,
                    project_filter: &metadata.project_filter,
                    hours_back: metadata.hours_back,
                    total_entries: metadata.total_entries,
                    sessions: &metadata.sessions,
                    scope: &scope_surface,
                    entries: &output_entries,
                    store_paths,
                    written_empty_body_skipped,
                };
                println!("{}", serde_json::to_string_pretty(&report)?);
            }
        }
        StdoutEmit::None => {}
    }

    // ── Optional local output (only when -o explicitly passed) ──
    if let Some(local_dir) = output_dir {
        if conversation {
            // Conversation-first mode: denoised transcript output
            let projection = sources::to_conversation_with_stats(&output_entries, &project);
            let extract_stats = output::ConversationExtractStats {
                aicx_version: env!("CARGO_PKG_VERSION"),
                redaction_enabled: redact_secrets,
                raw_entries: output_entries.len(),
                conversation_messages: projection.messages.len(),
                conversation_projection: "user_assistant_only",
                exact_short_duplicates_dropped: projection.exact_short_duplicates_dropped,
                harness_noise_dropped: projection.harness_noise_dropped,
            };
            let date_str = metadata.generated_at.format("%Y%m%d_%H%M%S");
            let prefix = metadata.project_filter.as_deref().unwrap_or("all");

            let out_format = match format {
                "md" => OutputFormat::Markdown,
                "json" => OutputFormat::Json,
                _ => OutputFormat::Both,
            };

            fs::create_dir_all(local_dir)?;

            if out_format == OutputFormat::Markdown || out_format == OutputFormat::Both {
                let md_path = local_dir.join(format!("{}_conversation_{}.md", prefix, date_str));
                output::write_conversation_markdown_with_redaction(
                    &md_path,
                    &projection.messages,
                    &metadata,
                    false,
                )?;
            }
            if out_format == OutputFormat::Json || out_format == OutputFormat::Both {
                let json_path =
                    local_dir.join(format!("{}_conversation_{}.json", prefix, date_str));
                output::write_conversation_json_with_redaction(
                    &json_path,
                    &projection.messages,
                    &metadata,
                    &extract_stats,
                    false,
                )?;
            }
        } else {
            let out_format = match format {
                "md" => OutputFormat::Markdown,
                "json" => OutputFormat::Json,
                _ => OutputFormat::Both,
            };

            let mode = if let Some(ref path) = append_to {
                OutputMode::AppendTimeline(path.clone())
            } else {
                OutputMode::NewFile
            };

            let out_config = OutputConfig {
                dir: local_dir.to_path_buf(),
                format: out_format,
                mode,
                max_files: rotate,
                max_message_chars: 0,
                include_loctree,
                project_root,
            };

            let written = output::write_report(&out_config, &output_entries, &metadata)?;
            for path in &written {
                eprintln!("  → {}", path.display());
            }

            // Rotation
            if rotate > 0 {
                let prefix = agents.join("_");
                let deleted = output::rotate_outputs(local_dir, &prefix, rotate)?;
                if deleted > 0 {
                    eprintln!("  Rotated: deleted {} old files", deleted);
                }
            }
        }
    }

    // Canonical projection under ~/.aicx/store is retired (extracts-store).
    // Session identity lives in catalog; content is extract-on-demand.

    // ──────────────────────────────────────────────────────────────────
    // Watermark write (#19): advance from `raw_extract_latest` captured
    // BEFORE filtering, not from the post-filter survivor list. This
    // closes the self-echo-tail re-extract loop.
    // ──────────────────────────────────────────────────────────────────
    if let Some(latest) = raw_extract_latest {
        state.update_watermark(&source_key, latest);
    }

    // For --force (dedup bypassed) and --full-rescan (dedup uses
    // intra-run only), mark surviving entries under their canonical
    // repo slug so future incremental runs honor what just landed.
    // Incremental (!force, !full_rescan) runs already marked via
    // dedup_segments_per_repo during the filter pass.
    if force || full_rescan {
        for seg in &segments {
            let project_label = seg.project_label();
            let overlap_project = format!("_overlap:{project_label}");
            for e in &seg.entries {
                let exact =
                    StateManager::content_hash(&e.agent, e.timestamp.timestamp(), &e.message);
                let overlap = StateManager::overlap_hash(e.timestamp.timestamp(), &e.message);
                state.mark_seen(&project_label, exact);
                state.mark_seen(&overlap_project, overlap);
            }
        }
    }

    state.record_run(
        output_entries.len(),
        agents.iter().map(|s| s.to_string()).collect(),
    );
    state.prune_old_hashes(50_000);
    state.save()?;

    if output_entries.is_empty() {
        eprintln!(
            "✓ 0 entries from {} sessions ({})",
            metadata.sessions.len(),
            agents.join("+"),
        );
    }

    if aicx::progress::render_failure_tail(&failures) {
        std::process::exit(2);
    }

    Ok(())
}

fn is_noise_artifact(path: &std::path::Path) -> bool {
    if !path.is_file() || path.extension().is_none_or(|ext| ext != "md") {
        return false;
    }
    let Ok(content) = aicx::sanitize::read_to_string_validated(path) else {
        return false;
    };

    let lines: Vec<&str> = content.lines().collect();
    if lines.len() >= 15 {
        return false; // Not short enough to be considered noise
    }

    // Check if it's task-notification only. The card header (bracket or
    // frontmatter) is stripped structurally so its meta lines never count
    // as signal; the length gate above stays on the full content.
    let mut is_noise = true;
    for line in aicx::card_header::card_body(&content).lines() {
        let l = line.trim().to_lowercase();
        if l.is_empty()
            || aicx::card_header::is_bracket_header_line(&l)
            || l.starts_with("[signals")
            || l.starts_with("[/signals")
            || l.starts_with("-") // checklist/signals
            || (l.starts_with("[") && l.contains("] ") && l.contains("tool:")) // e.g. [14:30:00] assistant: Tool: ...
            || l.contains("task-notification")
            || l.contains("background command")
            || l.contains("task killed")
            || l.contains("task update")
            || l.contains("ran command")
            || l.contains("ran find")
            || l.contains("called loctree")
            || l.contains("killed process")
        {
            continue;
        } else {
            // Found some actual signal line that is not a known noise pattern
            is_noise = false;
            break;
        }
    }

    is_noise
}

/// Month names → number, supports English + Polish.
fn month_number(s: &str) -> Option<u32> {
    match s {
        "january" | "jan" | "styczen" | "stycznia" | "styczeń" => Some(1),
        "february" | "feb" | "luty" | "lutego" => Some(2),
        "march" | "mar" | "marzec" | "marca" => Some(3),
        "april" | "apr" | "kwiecien" | "kwietnia" | "kwiecień" => Some(4),
        "may" | "maj" | "maja" => Some(5),
        "june" | "jun" | "czerwiec" | "czerwca" => Some(6),
        "july" | "jul" | "lipiec" | "lipca" => Some(7),
        "august" | "aug" | "sierpien" | "sierpnia" | "sierpień" => Some(8),
        "september" | "sep" | "wrzesien" | "września" | "wrzesień" => Some(9),
        "october" | "oct" | "pazdziernik" | "października" | "październik" => Some(10),
        "november" | "nov" | "listopad" | "listopada" => Some(11),
        "december" | "dec" | "grudzien" | "grudnia" | "grudzień" => Some(12),
        _ => None,
    }
}

/// Extract inline date hints from query, returning (cleaned_query, Option<date_filter>).
/// Recognises: "january 2026", "march 2026", "2026-03", "2026-01-15".
fn extract_date_from_query(query: &str) -> (String, Option<String>) {
    let words: Vec<&str> = query.split_whitespace().collect();
    let lower: Vec<String> = words.iter().map(|w| w.to_lowercase()).collect();
    let mut used = vec![false; words.len()];
    let mut date_filter: Option<String> = None;

    // Pattern 1: "<month> <year>" e.g. "january 2026"
    for i in 0..words.len().saturating_sub(1) {
        if let Some(m) = month_number(&lower[i])
            && let Ok(y) = lower[i + 1].parse::<u32>()
            && (2020..=2099).contains(&y)
        {
            let days = days_in_month(y, m);
            let lo = format!("{y:04}-{m:02}-01");
            let hi = format!("{y:04}-{m:02}-{days:02}");
            date_filter = Some(format!("{lo}..{hi}"));
            used[i] = true;
            used[i + 1] = true;
        }
    }

    // Pattern 2: "<year> <month>" e.g. "2026 january"
    if date_filter.is_none() {
        for i in 0..words.len().saturating_sub(1) {
            if let Ok(y) = lower[i].parse::<u32>()
                && (2020..=2099).contains(&y)
                && let Some(m) = month_number(&lower[i + 1])
            {
                let days = days_in_month(y, m);
                let lo = format!("{y:04}-{m:02}-01");
                let hi = format!("{y:04}-{m:02}-{days:02}");
                date_filter = Some(format!("{lo}..{hi}"));
                used[i] = true;
                used[i + 1] = true;
            }
        }
    }

    // Pattern 3: YYYY-MM (no day) e.g. "2026-01"
    if date_filter.is_none() {
        let re_ym = regex::Regex::new(r"^(\d{4})-(\d{2})$").unwrap();
        for (i, w) in lower.iter().enumerate() {
            if let Some(caps) = re_ym.captures(w) {
                let y: u32 = caps[1].parse().unwrap();
                let m: u32 = caps[2].parse().unwrap();
                if (1..=12).contains(&m) {
                    let days = days_in_month(y, m);
                    let lo = format!("{y:04}-{m:02}-01");
                    let hi = format!("{y:04}-{m:02}-{days:02}");
                    date_filter = Some(format!("{lo}..{hi}"));
                    used[i] = true;
                }
            }
        }
    }

    // Pattern 4: full ISO date YYYY-MM-DD → single day
    if date_filter.is_none() {
        let re_ymd = regex::Regex::new(r"^(\d{4}-\d{2}-\d{2})$").unwrap();
        for (i, w) in lower.iter().enumerate() {
            if re_ymd.is_match(w) {
                date_filter = Some(w.clone());
                used[i] = true;
            }
        }
    }

    let cleaned: Vec<&str> = words
        .iter()
        .enumerate()
        .filter(|(i, _)| !used[*i])
        .map(|(_, w)| *w)
        .collect();

    (cleaned.join(" "), date_filter)
}

fn days_in_month(year: u32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if year.is_multiple_of(4) && (!year.is_multiple_of(100) || year.is_multiple_of(400)) {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// Parse a date filter string into (Option<start>, Option<end>) inclusive bounds.
/// Formats: "2026-03-28", "2026-03-20..2026-03-28", "2026-03-20..", "..2026-03-28"
fn parse_date_filter(s: &str) -> Result<(Option<String>, Option<String>)> {
    if let Some((left, right)) = s.split_once("..") {
        let lo = if left.is_empty() {
            None
        } else {
            Some(left.to_string())
        };
        let hi = if right.is_empty() {
            None
        } else {
            Some(right.to_string())
        };
        Ok((lo, hi))
    } else {
        // single day
        Ok((Some(s.to_string()), Some(s.to_string())))
    }
}

fn run_catalog_rebuild(json: bool, with_chunks: bool) -> Result<()> {
    let aicx_home = aicx::aicx_home::resolve()?;
    let aicx_home_for_status = aicx_home.clone();
    let user_home = aicx::source_path::discovery_home().context("No source home")?;
    let progress = Arc::new(Mutex::new(aicx::catalog::RebuildProgress::preparing()));
    let worker_progress = Arc::clone(&progress);
    let worker = thread::spawn(move || {
        aicx::catalog::rebuild_with_progress(&aicx_home, &user_home, |update| {
            if let Ok(mut current) = worker_progress.lock() {
                *current = update.clone();
            }
        })
    });

    let interactive = io::stderr().is_terminal();
    let started = Instant::now();
    let mut last_stage = None;
    let mut last_log = Instant::now()
        .checked_sub(Duration::from_secs(10))
        .unwrap_or_else(Instant::now);
    loop {
        let snapshot = progress
            .lock()
            .map(|current| current.clone())
            .unwrap_or_else(|_| aicx::catalog::RebuildProgress::preparing());
        let stage_changed = last_stage != Some(snapshot.stage);
        if interactive || stage_changed || last_log.elapsed() >= Duration::from_secs(10) {
            render_catalog_progress(&snapshot, started.elapsed(), interactive)?;
            last_stage = Some(snapshot.stage);
            last_log = Instant::now();
        }
        if worker.is_finished() {
            break;
        }
        thread::sleep(Duration::from_secs(1));
    }
    let worker_result = worker
        .join()
        .map_err(|_| anyhow::anyhow!("catalog rebuild worker panicked"))?;
    if interactive {
        eprintln!();
    }
    let mut report = worker_result?;
    report.pending_chunks = aicx::api::index_status_at(&aicx_home_for_status, None)
        .map(|status| status.pending_chunks)
        .unwrap_or(0);
    if with_chunks && report.pending_chunks > 0 {
        eprintln!(
            "aicx catalog rebuild: draining {} pending chunk(s) via `aicx index`",
            report.pending_chunks
        );
        run_index(&[], 0, json, false, false, false)?;
        report.pending_chunks = aicx::api::index_status_at(&aicx_home_for_status, None)
            .map(|status| status.pending_chunks)
            .unwrap_or(report.pending_chunks);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        eprintln!(
            "aicx catalog rebuild: {} session(s) in {} ms",
            report.total_sessions, report.wall_ms
        );
        eprintln!("  catalog: {}", report.catalog_path);
        eprintln!("  cards_written: {} (must stay 0)", report.cards_written);
        eprintln!("  pending_chunks: {}", report.pending_chunks);
        if report.pending_chunks > 0 && !with_chunks {
            eprintln!(
                "  warning: rebuild does not drain chunks; run `aicx catalog rebuild --with-chunks` or `aicx index`"
            );
        }
        eprintln!("  per agent:");
        for (agent, count) in &report.agents {
            eprintln!("    {agent:<12} {count}");
        }
        if !report.projects.is_empty() {
            eprintln!("  top projects:");
            let mut ranked: Vec<_> = report.projects.iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
            for (project, count) in ranked.into_iter().take(20) {
                eprintln!("    {project:<40} {count}");
            }
        }
    }
    Ok(())
}

fn render_catalog_progress(
    progress: &aicx::catalog::RebuildProgress,
    elapsed: Duration,
    interactive: bool,
) -> Result<()> {
    use aicx::catalog::RebuildStage;

    let elapsed_secs = elapsed.as_secs();
    let message = match progress.stage {
        RebuildStage::Preparing => {
            format!("aicx catalog rebuild · preparing source roots · {elapsed_secs}s")
        }
        RebuildStage::ScanningSources => format!(
            "aicx catalog rebuild · sources {}/{} {} · {} dirs · {} candidates · {} headers · {} sessions · {}s",
            progress.agent_index,
            progress.agent_total,
            progress.agent.unwrap_or("unknown"),
            progress.io.directories_visited,
            progress.io.metadata_candidates,
            progress.io.files_opened,
            progress.sessions,
            elapsed_secs
        ),
        RebuildStage::EnrichingSessions => format!(
            "aicx catalog rebuild · enriching project/title metadata · {} sessions · {}s",
            progress.sessions, elapsed_secs
        ),
        RebuildStage::SnapshottingRuntimeRuns => format!(
            "aicx catalog rebuild · snapshotting runtime-run identities · {} sessions · {}s",
            progress.sessions, elapsed_secs
        ),
        RebuildStage::Serializing => format!(
            "aicx catalog rebuild · serializing catalog · {} sessions · {}s",
            progress.sessions, elapsed_secs
        ),
        RebuildStage::Writing => format!(
            "aicx catalog rebuild · atomically writing sessions.jsonl · {} sessions · {}s",
            progress.sessions, elapsed_secs
        ),
        RebuildStage::Complete => format!(
            "aicx catalog rebuild · complete · {} sessions · {}s",
            progress.sessions, elapsed_secs
        ),
    };

    if interactive {
        eprint!("\r\x1b[2K{message}");
        io::stderr().flush()?;
    } else {
        eprintln!("{message}");
    }
    Ok(())
}

fn run_catalog_refresh(hours: u64, json: bool) -> Result<()> {
    let aicx_home = aicx::aicx_home::resolve()?;
    let user_home = aicx::source_path::discovery_home().context("No source home")?;
    let cutoff = lookback_cutoff(hours);
    let cutoff_ns = cutoff
        .timestamp_nanos_opt()
        .map(|value| value.max(0) as u128)
        .unwrap_or(0);
    let report = aicx::catalog::refresh_hot(&aicx_home, &user_home, cutoff_ns)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }
    eprintln!(
        "aicx catalog refresh · hot={}h · changed={} admitted={} reattributed={} total={} · {} ms",
        hours,
        report.changed_sessions,
        report.admitted_sessions,
        report.reattributed_sessions,
        report.total_sessions,
        report.wall_ms
    );
    if let Some(recommendation) = &report.recommendation {
        eprintln!("  {recommendation}");
    }
    Ok(())
}

fn run_catalog_status(json: bool) -> Result<()> {
    let aicx_home = aicx::aicx_home::resolve()?;
    let user_home = aicx::source_path::discovery_home().context("No source home")?;
    let report = aicx::catalog::status(&aicx_home, &user_home)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    let readiness = match report.readiness {
        aicx::catalog::CatalogReadiness::Missing => "missing",
        aicx::catalog::CatalogReadiness::Empty => "empty",
        aicx::catalog::CatalogReadiness::Fresh => "fresh",
        aicx::catalog::CatalogReadiness::NeedsRebuild => "needs_rebuild",
        aicx::catalog::CatalogReadiness::SourcesMissing => "sources_missing",
    };
    eprintln!(
        "aicx catalog status · readiness={readiness} · {} ms",
        report.wall_ms
    );
    eprintln!("  catalog: {}", report.catalog_path);
    if let Some(mtime) = &report.catalog_mtime {
        eprintln!("  catalog_mtime: {mtime}");
    }
    eprintln!(
        "  sessions: catalog={} live={}",
        report.catalog_sessions, report.live_sessions
    );
    eprintln!(
        "  classes: current={} stale={} unadmitted={} missing_source={} fingerprint_unknown={}",
        report.counts.current,
        report.counts.stale,
        report.counts.unadmitted,
        report.counts.missing_source,
        report.counts.fingerprint_unknown
    );
    if !report.by_agent.is_empty() {
        eprintln!("  by agent:");
        for (agent, counts) in &report.by_agent {
            eprintln!(
                "    {agent:<12} current={} stale={} unadmitted={} missing={}",
                counts.current, counts.stale, counts.unadmitted, counts.missing_source
            );
        }
    }
    if !report.by_machine.is_empty() {
        eprintln!("  by machine (catalog stamp):");
        for (machine, count) in &report.by_machine {
            eprintln!("    {machine:<16} {count}");
        }
    }
    if !report.samples.is_empty() {
        eprintln!("  samples (up to {}):", report.samples.len());
        for sample in &report.samples {
            eprintln!(
                "    [{class}] {agent} {session}  {path}",
                class = sample.class,
                agent = sample.agent,
                session = sample.session_id,
                path = sample.source_path
            );
        }
    }
    if !report.recommendations.is_empty() {
        eprintln!("  next:");
        for line in &report.recommendations {
            eprintln!("    - {line}");
        }
    }
    if !report.notes.is_empty() {
        eprintln!("  topology notes:");
        for line in &report.notes {
            eprintln!("    · {line}");
        }
    }
    Ok(())
}

fn run_catalog_resolve(session: &str, json: bool) -> Result<()> {
    let aicx_home = aicx::aicx_home::resolve()?;
    match aicx::catalog::resolve_session(&aicx_home, session)? {
        Some(entry) => {
            if json {
                println!("{}", serde_json::to_string_pretty(&entry)?);
            } else {
                println!(
                    "{}  {}  {}",
                    entry.agent, entry.session_id, entry.source_path
                );
                if let Some(project) = entry.project {
                    println!("  project: {project}");
                }
                if let Some(cwd) = entry.cwd {
                    println!("  cwd: {cwd}");
                }
            }
        }
        None => anyhow::bail!(
            "session `{session}` not in durable catalog; run `aicx catalog rebuild` first"
        ),
    }
    Ok(())
}

fn project_scopes(projects: &[String]) -> Vec<Option<&str>> {
    if projects.is_empty() {
        vec![None]
    } else {
        projects.iter().map(String::as_str).map(Some).collect()
    }
}

/// Canonical project resolver shared by `aicx index` and `aicx index
/// status`. Routes raw user `-p` filters through
/// `resolve_project_filters_or_error` (and ultimately
/// `aicx::legacy_archive::project_filter_matches`) so both commands canonicalize
/// the same filter the same way and therefore agree on the resulting
/// bucket set. Without this single chokepoint, `aicx index status -p X`
/// could compute a bucket like `_codescribe` that `aicx index -p X`
/// never built (bug #36).
///
/// `None` represents the `_all` cross-project bucket; `Some(slug)` is a
/// canonical `<owner>/<repo>` slug exactly as `index` builds buckets for.
fn resolve_index_scopes(projects: &[String]) -> Result<Vec<Option<String>>> {
    let resolved =
        resolve_project_filters_or_error(projects, legacy_archive::ProjectMatchMode::Exact, true)?;
    Ok(if resolved.selected.is_empty() {
        vec![None]
    } else {
        resolved.selected.into_iter().map(Some).collect()
    })
}

/// Resolve user `-p` filters into canonical `<owner>/<repo>` slugs by
/// enumerating the on-disk store. Empty input → empty output (caller treats
/// it as "all projects"). Non-empty input that matches zero projects returns
/// an error with the user-visible filter list, so search/index never silently
/// resolve to `_all` after a typo.
fn resolve_project_filters_or_error(
    projects: &[String],
    match_mode: legacy_archive::ProjectMatchMode,
    include_index: bool,
) -> Result<legacy_archive::ProjectIdentityResolution> {
    if projects.is_empty() {
        return Ok(legacy_archive::ProjectIdentityResolution {
            selected: Vec::new(),
            candidates: Vec::new(),
            unresolved_filters: Vec::new(),
            match_mode,
        });
    }
    let aicx_home = aicx::aicx_home::ensure()?;
    // Search doctrine: never stream retired multi-GB embeddings.ndjson for
    // `-p` resolution. Exact `owner/repo` forms pass through; bare names use
    // shallow store dirs + indexed bucket names + durable catalog.
    let corpus = if include_index {
        legacy_archive::project_identities_for_search_at(&aicx_home)?
    } else {
        legacy_archive::project_identities_in_store_at(&aicx_home)?
    };
    // Accept already-canonical owner/repo filters even when the local store
    // layout is empty (operator trashed cards): project is metadata on the
    // hybrid generation, not a directory precondition.
    let mut resolution = legacy_archive::resolve_project_identities(projects, &corpus, match_mode)?;
    let mut still_unresolved = Vec::new();
    for filter in resolution.unresolved_filters.drain(..) {
        let trimmed = filter.trim();
        if let Some((owner, repo)) = trimmed.split_once('/')
            && !owner.is_empty()
            && !repo.is_empty()
            && !owner.ends_with('/')
            && !repo.contains('/')
            && match_mode == legacy_archive::ProjectMatchMode::Exact
        {
            resolution.selected.push(trimmed.to_string());
            continue;
        }
        still_unresolved.push(filter);
    }
    resolution.unresolved_filters = still_unresolved;
    if !projects.is_empty() && !resolution.unresolved_filters.is_empty() {
        return Err(legacy_archive::ProjectResolutionError::NoMatch {
            filters: resolution.unresolved_filters,
        }
        .into());
    }
    resolution.selected.sort();
    resolution.selected.dedup();
    Ok(resolution)
}

fn project_scope_label(projects: &[String]) -> String {
    if projects.is_empty() {
        "all projects".to_string()
    } else {
        projects.join(", ")
    }
}

/// Lexical-first retrieval across the published CURRENT index. Filesystem
/// fuzzy is used only for the default mode when no index exists;
/// `--no-semantic` means a strict lexical-only CURRENT read and never routes
/// into the retired filesystem-fuzzy path.
struct SearchRunArgs<'a> {
    query: &'a str,
    projects: &'a [String],
    hours: u64,
    date: Option<&'a str>,
    json: bool,
    filters: RetrievalFilters,
    kind: Option<&'a str>,
    session: Option<&'a str>,
    literal: bool,
    context: usize,
    no_semantic: bool,
    evidence: bool,
    deep: bool,
    rerank: bool,
    decide: bool,
    project_match: legacy_archive::ProjectMatchMode,
    /// Output projection for hit rendering (W2-T13). Retrieval flags stay
    /// retrieval; this only decides how an admitted hit looks.
    projection: ProjectionSpec,
}

fn validate_cli_search_limit(limit: usize) -> Result<()> {
    if limit > MAX_CLI_SEARCH_LIMIT {
        anyhow::bail!(
            "search --limit {limit} exceeds the hard cap of {MAX_CLI_SEARCH_LIMIT}; \
             narrow the query/filter or run multiple smaller searches"
        );
    }
    Ok(())
}

fn run_session_passage_search(
    aicx_home: &Path,
    session: &str,
    query: &str,
    context: usize,
    literal: bool,
    json: bool,
) -> Result<()> {
    let report = match aicx::source_index::search_session_passages(
        aicx_home, session, query, context, literal,
    ) {
        Ok(report) => report,
        Err(error) => {
            eprintln!(
                "{}",
                aicx::source_index::SearchCoverage::single_session(false, "session").render_line()
            );
            return Err(error);
        }
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if report.passages.is_empty() {
        println!(
            "No {} passages for {:?} in session {}.",
            report.mode, report.query, report.session_id
        );
    } else {
        println!(
            "Session {} · agent={} · mode={} · context=±{}",
            report.session_id, report.agent, report.mode, report.context
        );
        for passage in &report.passages {
            println!(
                "\nPassage {} · lines {}-{} · source {}",
                passage.passage,
                passage.line_span.start,
                passage.line_span.end,
                passage.source_path
            );
            for (offset, line) in passage.text.lines().enumerate() {
                println!("{:>6} | {}", passage.line_span.start + offset, line);
            }
        }
    }
    eprintln!("{}", report.coverage.render_line());
    Ok(())
}

fn inject_search_coverage(
    payload: &str,
    coverage: &aicx::source_index::SearchCoverage,
) -> Result<String> {
    let mut value: serde_json::Value = serde_json::from_str(payload)?;
    let object = value
        .as_object_mut()
        .ok_or_else(|| anyhow::anyhow!("search JSON renderer returned a non-object payload"))?;
    object.insert("coverage".to_string(), serde_json::to_value(coverage)?);
    Ok(serde_json::to_string(&value)?)
}

fn run_eval_search_quality(args: SearchQualityEvalArgs) -> Result<()> {
    let SearchQualityEvalArgs {
        run,
        cases,
        top,
        limit,
        seed,
        json,
        strict,
        aicx_bin,
    } = args;

    validate_cli_search_limit(limit)?;
    let seed = aicx::search_eval::load_search_quality_seed(seed.as_deref())?;
    let selected = aicx::search_eval::select_search_quality_cases(&seed, &cases)?;

    if !run {
        if json {
            println!("{}", serde_json::to_string_pretty(&selected)?);
        } else {
            print!("{}", aicx::search_eval::render_seed_cases_text(&selected));
        }
        return Ok(());
    }

    let bin = aicx_bin.unwrap_or(std::env::current_exe()?);
    let aicx_home = aicx::aicx_home::ensure()?;
    let project_filters = aicx::search_eval::discover_projects_for_cases(&aicx_home, &selected)?;
    let mut evaluations = Vec::new();

    for case in selected {
        let projects = project_filters.get(&case.id).cloned().unwrap_or_default();
        if projects.is_empty() {
            evaluations.push(aicx::search_eval::project_resolution_error_evaluation(
                case,
                format!(
                    "no project buckets found for anchored map_id(s): {}",
                    case.anchors
                        .iter()
                        .map(|anchor| anchor.map_id.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            ));
            continue;
        }

        let mut command = ProcessCommand::new(&bin);
        command
            .arg("search")
            .arg(&case.query)
            .arg("--evidence")
            .arg("--json")
            .arg("--limit")
            .arg(limit.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for project in &projects {
            command.arg("-p").arg(project);
        }
        let output = command.output().with_context(|| {
            format!(
                "run search-quality case {} using {}",
                case.id,
                bin.display()
            )
        })?;

        if !output.status.success() {
            evaluations.push(aicx::search_eval::command_error_evaluation(
                case,
                projects,
                output.status.code(),
                &output.stderr,
            ));
            continue;
        }

        match serde_json::from_slice::<serde_json::Value>(&output.stdout) {
            Ok(payload) => evaluations.push(aicx::search_eval::evaluate_evidence_payload(
                case, projects, &payload, top,
            )),
            Err(err) => evaluations.push(aicx::search_eval::invalid_json_evaluation(
                case,
                projects,
                &err,
                &output.stdout,
            )),
        }
    }

    let report = aicx::search_eval::build_run_report(aicx_home.display().to_string(), evaluations);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", aicx::search_eval::render_run_report_text(&report));
    }

    if strict && report.failed > 0 {
        anyhow::bail!(
            "search-quality eval failed: {}/{} case(s) failed",
            report.failed,
            report.total
        );
    }

    Ok(())
}

fn run_search(args: SearchRunArgs<'_>) -> Result<()> {
    let SearchRunArgs {
        query,
        projects,
        hours,
        date,
        json,
        filters,
        kind,
        session,
        literal,
        context,
        no_semantic,
        evidence,
        deep,
        rerank,
        decide,
        project_match,
        projection,
    } = args;
    if let Some(session) = session {
        if rerank || decide {
            anyhow::bail!(
                "--session searches passages directly; --rerank and --decide require indexed search"
            );
        }
        let root = aicx::aicx_home::resolve()?;
        return run_session_passage_search(&root, session, query, context, literal, json);
    }
    let limit = filters.limit.unwrap_or(DEFAULT_RETRIEVAL_LIMIT);
    validate_cli_search_limit(limit)?;
    if evidence && no_semantic {
        anyhow::bail!("search --evidence requires semantic search; remove --no-semantic");
    }
    // card.v3 distill axes bypass the document-class vocabulary: they
    // translate to flat metadata scalars the index materializes (W2-02).
    let distill_kind = matches!(kind, Some("decision" | "decisions"));
    if distill_kind {
        eprintln!(
            "search: --kind decision selects card.v3 documents (has_decisions=true);              documents indexed before the distill cut are v2 and invisible on this axis —              coverage grows incrementally with `aicx index` (see distill line in its report)"
        );
    }
    let kind = if distill_kind { None } else { kind };
    let kind_filter = kind.and_then(aicx::timeline::Kind::parse);
    // Extract inline date hints from query if no explicit --date given
    let (effective_query, inline_date) = if date.is_none() {
        extract_date_from_query(query)
    } else {
        (query.to_string(), None)
    };
    let effective_date = date.map(String::from).or(inline_date);
    let search_query = if effective_date.is_some() && effective_query.is_empty() {
        // date-only query: match everything, rely on date filter
        "*".to_string()
    } else if !effective_query.is_empty() {
        effective_query
    } else {
        query.to_string()
    };

    let root = aicx::aicx_home::ensure()?;
    let coverage = aicx::source_index::current_search_coverage(&root);

    // Build the canonical filter pushdown for the retrieval primitive.
    // The explicit date filter wins over `--hours`, matching legacy
    // precedence preserved by the wrapper.
    let (date_lo, date_hi) = if let Some(ref d) = effective_date {
        parse_date_filter(d)?
    } else {
        (filters.since.clone(), filters.until.clone())
    };
    let hours_cutoff = if hours > 0 && date_lo.is_none() && date_hi.is_none() {
        Some(lookback_cutoff(hours).format("%Y-%m-%d").to_string())
    } else {
        None
    };
    let legacy_dense = aicx::search_engine::LEGACY_DENSE_ACTIVE.with(|active| active.get());
    let post_filters = aicx::search_engine::SemanticSearchFilters {
        agent: filters.agent.clone(),
        score_min: filters.score,
        date_lo: date_lo.clone(),
        date_hi: date_hi.clone(),
        hours_cutoff: hours_cutoff.clone(),
        legacy_dense,
        // --legacy-dense implies the dense recovery path (deep enough).
        deep: deep || legacy_dense,
    };

    let project_resolution = resolve_project_filters_or_error(projects, project_match, true)?;
    let scopes = project_scopes(&project_resolution.selected);

    let mut index_filters = post_filters.clone();
    if !no_semantic && !index_filters.deep {
        index_filters.deep = aicx::vector_index::current_has_semantic_index();
    }
    if no_semantic {
        index_filters.deep = false;
        index_filters.legacy_dense = false;
    }
    let quality = aicx::retrieval_quality::QualityConfig::load(
        &root,
        rerank.then_some(true),
        decide.then_some(true),
    );
    let mut telemetry = aicx::retrieval_quality::SearchTelemetry::new(&quality, &search_query);
    let request = aicx::search_engine::PublishedSearch {
        home: root.clone(),
        projects: scopes.iter().map(|p| p.map(str::to_owned)).collect(),
        limit,
        frame: filters.frame_kind.map(Into::into),
        kind: if distill_kind {
            Some("distill:decision")
        } else {
            kind_filter.map(|k| k.dir_name())
        },
        filters: index_filters,
        embedder_cached_unavailable: false,
    };
    let (results, scanned, semantic_status, pushdown_diagnostic, semantic_fallback) = match request
        .retrieve(&search_query)
    {
        Ok(mut pass) => {
            telemetry.record_base(&pass);
            if quality.active() {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => {
                        runtime.block_on(telemetry.apply(
                            &quality,
                            &search_query,
                            &request,
                            &mut pass,
                        ));
                    }
                    Err(_) => telemetry.skip("could not initialize optional HTTP runtime"),
                }
            }
            let aicx::search_engine::FilteredSemanticOutcome {
                outcome,
                diagnostic,
            } = pass.filtered;
            let status = (
                outcome.backend_label,
                outcome.model_id.clone(),
                outcome.scanned,
                outcome.retrieval_status.clone(),
            );
            (
                outcome.results,
                outcome.scanned,
                Some(status),
                diagnostic,
                None,
            )
        }
        Err(err) => {
            if no_semantic {
                eprintln!("{}", coverage.render_line());
                anyhow::bail!(
                    "aicx search --no-semantic requires the published CURRENT lexical index: \
                         {} ({})\n  recommendation: {}",
                    err.kind(),
                    err.reason(),
                    err.recommendation()
                );
            }
            // Filesystem-fuzzy ONLY when no hybrid index exists.
            // Corrupt / stale / busy / embedder / empty → honest error.
            if !err.allows_filesystem_fallback() {
                if !json {
                    eprintln!("aicx search: hybrid retrieval failed (no fuzzy swallow).");
                    eprintln!("  kind:           {}", err.kind());
                    eprintln!("  reason:         {}", err.reason());
                    eprintln!("  recommendation: {}", err.recommendation());
                }
                eprintln!("{}", coverage.render_line());
                anyhow::bail!(
                    "aicx search failed: {} ({})\n  recommendation: {}",
                    err.kind(),
                    err.reason(),
                    err.recommendation()
                );
            }
            telemetry.skip("published index unavailable; serving the filesystem fallback");
            let fallback = SemanticFallbackNotice::from_error(&err);
            let (results, scanned) = aicx::search_engine::fuzzy_search_with_post_filters(
                &root,
                &search_query,
                limit,
                &scopes,
                filters.frame_kind.map(Into::into),
                &post_filters,
            )?;
            if !json {
                eprintln!(
                    "aicx search: index not built; falling back to filesystem fuzzy (recency-ranked)."
                );
                eprintln!("  kind:           {}", err.kind());
                eprintln!("  reason:         {}", err.reason());
                eprintln!("  recommendation: {}", err.recommendation());
            }
            (results, scanned, None, None, Some(fallback))
        }
    };

    if !json {
        telemetry.print_summary();
    }

    // Defensive kind retain ahead of the evidence path: the shared finalize
    // below retains too, but `--evidence` consumes `results` before finalize
    // and must never leak off-kind hits into the evidence report.
    let mut results = results;
    if let Some(kind_filter) = kind_filter {
        results.retain(|r| r.kind == kind_filter.dir_name());
    }

    if evidence {
        let report = telemetry.evidence(&search_query, results, limit);
        let source_paths_verified = aicx::oracle::verify_paths(
            aicx::evidence::evidence_source_paths(&report).map(Path::to_path_buf),
        );
        // One typed retrieval outcome (W1-01); the JSON oracle_status and the
        // stderr status line below both render from this same value.
        let retrieval = {
            let base = match semantic_status.as_ref() {
                Some((backend_label, _, semantic_scanned, retrieval_status)) => {
                    aicx::search_engine::semantic_retrieval_outcome(
                        backend_label,
                        retrieval_status.as_ref(),
                        *semantic_scanned,
                        report.results,
                        !source_paths_verified,
                    )
                }
                None => aicx::search_engine::lexical_retrieval_outcome(
                    semantic_fallback
                        .as_ref()
                        .map(|notice| format!("{}: {}", notice.kind, notice.reason)),
                    scanned,
                    report.results,
                    !source_paths_verified,
                ),
            };
            let base = telemetry.retrieval(base);
            if pushdown_diagnostic.is_some() {
                base.mark_partial()
            } else {
                base
            }
        };
        let hybrid_status = semantic_status
            .as_ref()
            .and_then(|(_, _, _, retrieval_status)| retrieval_status.as_ref());
        let oracle_status = aicx::search_engine::search_oracle_status_from_retrieval(
            &root,
            &retrieval,
            hybrid_status,
            report.results,
            source_paths_verified,
        );

        if json {
            let rendered = aicx::evidence::render_evidence_json(&report, scanned, oracle_status)?;
            let mut payload = aicx::search_engine::inject_filter_pushdown_diagnostic(
                &rendered,
                pushdown_diagnostic.as_ref(),
            )?;
            payload = aicx::search_engine::attach_index_snapshot(payload, hybrid_status)?;
            if let Some(ref fallback) = semantic_fallback {
                let mut value: serde_json::Value = serde_json::from_str(&payload)?;
                if let Some(obj) = value.as_object_mut() {
                    obj.insert(
                        "semantic_fallback".to_string(),
                        serde_json::json!({
                            "used": true,
                            "backend": "filesystem_fuzzy",
                            "kind": fallback.kind,
                            "reason": fallback.reason,
                            "recommendation": fallback.recommendation,
                        }),
                    );
                }
                payload = serde_json::to_string(&value)?;
            }
            payload = inject_search_coverage(&payload, &coverage)?;
            eprintln!("{}", coverage.render_line());
            println!("{}", telemetry.attach(payload)?);
            return Ok(());
        }

        if report.items.is_empty() {
            if let Some(warning) = hybrid_status.and_then(|s| s.freshness_warning()) {
                eprintln!("{warning} Run `aicx index status` for pending sessions.");
            }
            eprintln!(
                "No evidence for {:?} (examined {} candidates).",
                query, report.candidates_examined
            );
            eprintln!("{}", coverage.render_line());
            return Ok(());
        }

        print!(
            "{}",
            aicx::evidence::render_evidence_text(&report, io::stdout().is_terminal())
        );
        let _ = io::stdout().flush();

        if io::stderr().is_terminal() {
            let (backend_label, model_id) = match semantic_status.as_ref() {
                Some((backend_label, model_id, _, _)) => (*backend_label, Some(model_id.as_str())),
                None => ("filesystem_fuzzy", None),
            };
            let base_line = aicx::search_engine::render_semantic_status_line(
                backend_label,
                model_id,
                &retrieval,
                hybrid_status,
            );
            let suffix = pushdown_diagnostic
                .as_ref()
                .map(|d| {
                    format!(
                        " filter_pushdown={} examined={} matched={} requested_limit={}",
                        d.kind, d.examined, d.matched, d.requested_limit
                    )
                })
                .unwrap_or_default();
            eprintln!(
                "\n{} evidence_mode=post_fusion candidates_examined={} suppressed={}{}",
                base_line,
                report.candidates_examined,
                report.suppressed.len(),
                suffix
            );
        }
        eprintln!("{}", coverage.render_line());
        return Ok(());
    }

    // Shared finalize (kind retain + sort + truncate) keeps CLI and MCP search
    // ordering/limit semantics identical across surfaces. The defensive kind
    // retain also guards against a future index regression smuggling off-kind
    // hits past the operator.
    let sort_label = filters.sort.map(|order| match order {
        SortOrder::Newest => "newest",
        SortOrder::Oldest => "oldest",
        SortOrder::Score => "score",
    });
    let results = telemetry.finalize(
        results,
        kind_filter.map(|kind| kind.dir_name()),
        sort_label,
        limit,
    );
    // View over the finalized hits: score floor, frame-kind axis, shell
    // stub / head / full. The index is untouched.
    let results = aicx::search_engine::project_search_results(results, &projection);
    if let Some(note) = aicx::search_engine::render_search_projection_note(&projection) {
        eprintln!("{note}");
    }

    // One typed retrieval outcome (W1-01); CLI JSON oracle_status and the
    // stderr status line both render from this same value.
    let source_paths_verified = aicx::oracle::verify_paths(
        results
            .iter()
            .map(|result| std::path::Path::new(&result.path).to_path_buf()),
    );
    let retrieval = {
        let base = match semantic_status.as_ref() {
            Some((backend_label, _, semantic_scanned, retrieval_status)) => {
                aicx::search_engine::semantic_retrieval_outcome(
                    backend_label,
                    retrieval_status.as_ref(),
                    *semantic_scanned,
                    results.len(),
                    !source_paths_verified,
                )
            }
            None => aicx::search_engine::lexical_retrieval_outcome(
                semantic_fallback
                    .as_ref()
                    .map(|notice| format!("{}: {}", notice.kind, notice.reason)),
                scanned,
                results.len(),
                !source_paths_verified,
            ),
        };
        let base = telemetry.retrieval(base);
        if pushdown_diagnostic.is_some() {
            base.mark_partial()
        } else {
            base
        }
    };
    let hybrid_status = semantic_status
        .as_ref()
        .and_then(|(_, _, _, retrieval_status)| retrieval_status.as_ref());

    if json {
        let oracle_status = aicx::search_engine::search_oracle_status_from_retrieval(
            &root,
            &retrieval,
            hybrid_status,
            results.len(),
            source_paths_verified,
        );
        let rendered =
            rank::render_search_json_with_oracle(&root, &results, scanned, oracle_status)?;
        let mut payload = aicx::search_engine::inject_filter_pushdown_diagnostic(
            &rendered,
            pushdown_diagnostic.as_ref(),
        )?;
        payload = aicx::search_engine::attach_index_snapshot(payload, hybrid_status)?;
        if let Some(ref fallback) = semantic_fallback {
            let mut value: serde_json::Value = serde_json::from_str(&payload)?;
            if let Some(obj) = value.as_object_mut() {
                obj.insert(
                    "semantic_fallback".to_string(),
                    serde_json::json!({
                        "used": true,
                        "backend": "filesystem_fuzzy",
                        "kind": fallback.kind,
                        "reason": fallback.reason,
                        "recommendation": fallback.recommendation,
                    }),
                );
            }
            payload = serde_json::to_string(&value)?;
        }
        payload = inject_search_coverage(&payload, &coverage)?;
        eprintln!("{}", coverage.render_line());
        println!("{}", telemetry.attach(payload)?);
        return Ok(());
    }

    if results.is_empty() {
        if let Some(warning) = hybrid_status.and_then(|s| s.freshness_warning()) {
            eprintln!("{warning} Run `aicx index status` for pending sessions.");
        }
        eprintln!("No matches for {:?} (scanned {} chunks).", query, scanned);
        if let Some(ref diag) = pushdown_diagnostic {
            eprintln!(
                "  filter_pushdown: kind={} examined={} matched={} requested_limit={} cap_ratio={}x",
                diag.kind,
                diag.examined,
                diag.matched,
                diag.requested_limit,
                diag.examined_cap_ratio
            );
            eprintln!(
                "  hint: examined the bounded retrieval cap; widen the filter \
                 or rebuild the index if the corpus is expected to satisfy it."
            );
        }
        eprintln!("{}", coverage.render_line());
        return Ok(());
    }

    print!(
        "{}",
        rank::render_search_text(&results, io::stdout().is_terminal())
    );
    let _ = io::stdout().flush();

    if io::stderr().is_terminal() {
        let (backend_label, model_id) = match semantic_status.as_ref() {
            Some((backend_label, model_id, _, _)) => (*backend_label, Some(model_id.as_str())),
            None => ("filesystem_fuzzy", None),
        };
        let base_line = aicx::search_engine::render_semantic_status_line(
            backend_label,
            model_id,
            &retrieval,
            hybrid_status,
        );
        let suffix = pushdown_diagnostic
            .as_ref()
            .map(|d| {
                format!(
                    " filter_pushdown={} examined={} matched={} requested_limit={}",
                    d.kind, d.examined, d.matched, d.requested_limit
                )
            })
            .unwrap_or_default();
        eprintln!("\n{}{}", base_line, suffix);
    }
    eprintln!("{}", coverage.render_line());
    Ok(())
}

#[derive(Debug, Clone)]
struct SemanticFallbackNotice {
    kind: String,
    reason: String,
    recommendation: String,
}

impl SemanticFallbackNotice {
    fn from_error(err: &aicx::search_engine::SemanticError) -> Self {
        Self {
            kind: err.kind().to_string(),
            reason: err.reason().to_string(),
            recommendation: err.recommendation().to_string(),
        }
    }
}

/// Build (or preview) the source-driven lexical index.
///
/// The catalog plus live sources are the corpus. The producer renders one
/// in-memory extract per session and publishes Tantivy directly; it writes
/// readable extract files only with `--cache-extracts`, and never materializes
/// per-frame cards or embedding NDJSON intermediates.
/// Hot window for the census `aicx index` runs before parsing. Mirrors the
/// wizard's refresh screen so both entry points admit the same sessions.
const INDEX_CENSUS_HOURS: u64 = 48;

/// `aicx index` is the one rebuild command. Before parsing it refreshes the
/// session census itself (a missing catalog gets the full first census), so
/// nobody has to remember `catalog refresh` as a separate step — running
/// only the refresh and seeing no new search hits was the most common
/// "aicx does nothing" report.
fn run_index_census(aicx_home: &Path, reporter: Arc<dyn aicx::progress::Reporter>) -> Result<()> {
    let user_home = aicx::source_path::discovery_home().context("No source home")?;
    let catalog_matches = aicx::catalog::sessions_path_for(aicx_home).is_file()
        && (!aicx::source_path::source_root_is_explicit()
            || aicx::catalog::read_entries_at(aicx_home)?
                .iter()
                .all(|entry| Path::new(&entry.source_path).starts_with(&user_home)));
    let phase = aicx::progress::Phase::start(reporter, "census", None);
    let hb = aicx::progress::Heartbeat::spawn_with_backoff(
        phase.clone(),
        Duration::from_secs(2),
        Duration::from_secs(15),
    );
    let outcome = if catalog_matches {
        let cutoff_ns = lookback_cutoff(INDEX_CENSUS_HOURS)
            .timestamp_nanos_opt()
            .map(|value| value.max(0) as u128)
            .unwrap_or(0);
        aicx::catalog::refresh_hot(aicx_home, &user_home, cutoff_ns).map(|report| {
            format!(
                "hot={INDEX_CENSUS_HOURS}h changed={} admitted={} total={}",
                report.changed_sessions, report.admitted_sessions, report.total_sessions
            )
        })
    } else {
        aicx::catalog::rebuild_with_progress(aicx_home, &user_home, |_| {})
            .map(|report| format!("first census: {} session(s)", report.total_sessions))
    };
    hb.stop();
    match outcome {
        Ok(summary) => {
            phase.finish_ok(summary);
            Ok(())
        }
        Err(error) => {
            phase.finish_err(&error, aicx::progress::recovery_hint_for("census"));
            Err(error)
        }
    }
}

fn run_index(
    projects: &[String],
    _sample: usize,
    json: bool,
    dry_run: bool,
    full_rescan: bool,
    semantic: bool,
) -> Result<()> {
    let resolved_scopes = resolve_index_scopes(projects)?;
    let filters: Vec<String> = resolved_scopes.into_iter().flatten().collect();
    let aicx_home = aicx::aicx_home::resolve()?;
    // Terminal: live `[aicx][phase=...]` lines with a heartbeat. --json keeps
    // stdout for the report and moves the phase events to stderr.
    let reporter = aicx::progress::select_reporter(json);
    if !dry_run {
        run_index_census(&aicx_home, reporter.clone())?;
    }
    let _lock = if dry_run {
        None
    } else {
        Some(aicx::locks::acquire_exclusive(
            aicx::locks::index_lock_path()?,
        )?)
    };
    let report = aicx::source_index::build_with_mode(
        &aicx_home,
        &filters,
        dry_run,
        full_rescan,
        if semantic {
            aicx::source_index::SourceIndexMode::Semantic
        } else {
            aicx::source_index::SourceIndexMode::Maintain
        },
        reporter,
    )?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let mode = if report.semantic_requested {
            "index --semantic"
        } else {
            "index"
        };
        eprintln!(
            "aicx {mode}: {} lexical session document(s) in {} ms{}",
            report.lexical_docs,
            report.wall_ms,
            if report.unchanged {
                " (incremental no-op)"
            } else if dry_run {
                " (dry run)"
            } else {
                ""
            }
        );
        eprintln!(
            "  sources: total={} parsed={} reused={} skipped={} deferred={}",
            report.sources_total,
            report.sources_parsed,
            report.sources_reused,
            report.sources_skipped,
            report.sources_deferred
        );
        eprintln!(
            "  frames: raw={} signal={} filtered={}",
            report.raw_frames, report.signal_frames, report.filtered_frames
        );
        eprintln!("  extracts_written: {}", report.extracts_written);
        eprintln!(
            "  distill (card.v3): {} doc(s) materialized this run; reused docs stay v2 until re-parsed",
            report.distill_docs
        );
        eprintln!(
            "  dense: kind={} passages={} reused={} embedded={}",
            report.dense_kind, report.dense_docs, report.dense_reused, report.dense_embedded
        );
        if let Some(path) = &report.manifest_path {
            eprintln!("  manifest: {path}");
        }
        if report.semantic_requested && report.dense_docs > 0 {
            eprintln!("  next: aicx search '<query>' combines lexical and semantic results");
        } else if !report.semantic_requested {
            eprintln!(
                "  lexical index ready for `aicx search`. Dense rerank is opt-in: `aicx index --semantic`."
            );
        }
    }
    Ok(())
}

fn run_index_derive(projects: &[String], all_projects: bool, json: bool) -> Result<()> {
    if projects.is_empty() && !all_projects {
        anyhow::bail!(
            "`aicx index derive` requires at least one `-p/--project` filter or `--all-projects`"
        );
    }
    let reports = if all_projects {
        derive_project_bucket_reports(&[])?
    } else {
        let resolved_scopes = resolve_index_scopes(projects)?;
        let mut projects_to_derive = Vec::with_capacity(resolved_scopes.len());
        for scope in resolved_scopes {
            let Some(project) = scope else {
                anyhow::bail!(
                    "`aicx index derive` cannot derive `_all`; pass one or more projects with `-p`"
                );
            };
            projects_to_derive.push(project);
        }
        derive_project_bucket_reports(&projects_to_derive)?
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&reports)?);
    } else {
        print_index_derive_reports(&reports);
    }

    Ok(())
}

fn derive_project_bucket_reports(projects: &[String]) -> Result<Vec<serde_json::Value>> {
    let derived_reports = aicx::vector_index::derive_project_indexes_from_all(projects)
        .with_context(|| "derive project semantic indexes from `_all`")?;
    let mut reports = Vec::with_capacity(derived_reports.len());
    for derived in derived_reports {
        let project = derived.project.clone();
        let manifest = aicx::vector_index::repair_hybrid_from_committed(Some(&project))
            .with_context(|| format!("build hybrid artifacts for derived project `{project}`"))?;
        reports.push(serde_json::json!({
            "project": project,
            "derived": derived,
            "hybrid": {
                "generation_id": manifest.generation_id,
                "source_chunk_count": manifest.source_chunk_count,
                "dense_count": manifest.dense_count,
                "lexical_doc_count": manifest.lexical_doc_count,
                "fusion_algorithm": manifest.fusion_algorithm,
            }
        }));
    }
    Ok(reports)
}

fn print_index_derive_reports(reports: &[serde_json::Value]) {
    for (idx, report) in reports.iter().enumerate() {
        if idx > 0 {
            eprintln!();
        }
        let project = report["project"].as_str().unwrap_or("<unknown>");
        let derived = &report["derived"];
        let hybrid = &report["hybrid"];
        eprintln!("aicx index derive");
        eprintln!("  project:               {project}");
        eprintln!(
            "  entries_written:       {}",
            derived["entries_written"].as_u64().unwrap_or(0)
        );
        eprintln!(
            "  elapsed_ms:            {}",
            derived["elapsed_ms"].as_u64().unwrap_or(0)
        );
        eprintln!(
            "  index_path:            {}",
            derived["index_path"].as_str().unwrap_or("<unknown>")
        );
        eprintln!(
            "  hybrid_source_chunks:  {}",
            hybrid["source_chunk_count"].as_u64().unwrap_or(0)
        );
        eprintln!(
            "  hybrid_dense_count:    {}",
            hybrid["dense_count"].as_u64().unwrap_or(0)
        );
        eprintln!(
            "  hybrid_lexical_docs:   {}",
            hybrid["lexical_doc_count"].as_u64().unwrap_or(0)
        );
        eprintln!(
            "  hybrid_generation:     {}",
            hybrid["generation_id"].as_str().unwrap_or("<unknown>")
        );
    }
}

fn run_index_status(projects: &[String], json: bool) -> Result<()> {
    let resolved_scopes = resolve_index_scopes(projects)?;
    let client = aicx::Aicx::from_env()?;

    let mut reports: Vec<(Option<String>, aicx::IndexStatus)> =
        Vec::with_capacity(resolved_scopes.len());
    for scope in &resolved_scopes {
        let status = client.index_status(scope.as_deref())?;
        reports.push((scope.clone(), status));
    }

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&index_status_json_payload(&reports))?
        );
    } else {
        for (idx, (scope, status)) in reports.iter().enumerate() {
            if reports.len() > 1 {
                if idx > 0 {
                    eprintln!();
                }
                eprintln!(
                    "scope: {}",
                    scope
                        .as_deref()
                        .filter(|value| !value.is_empty())
                        .unwrap_or("_all")
                );
            }
            print_index_status_text(status);
        }
    }
    Ok(())
}

fn index_status_json_payload(reports: &[(Option<String>, aicx::IndexStatus)]) -> serde_json::Value {
    serde_json::Value::Array(
        reports
            .iter()
            .map(|(scope, status)| {
                serde_json::json!({
                    "project": scope
                        .as_deref()
                        .filter(|value| !value.is_empty())
                        .unwrap_or("_all"),
                    "status": status,
                })
            })
            .collect(),
    )
}

fn print_index_status_text(status: &aicx::IndexStatus) {
    eprintln!("aicx index status");
    eprintln!(
        "  readiness:              {}",
        match status.readiness {
            aicx::IndexReadiness::Ready => "ready",
            aicx::IndexReadiness::StaleChunks => "stale_chunks (sessions newer than chunks)",
            aicx::IndexReadiness::StaleIndex => {
                "stale_index (catalog sessions not yet in CURRENT lexical)"
            }
            aicx::IndexReadiness::Pending => "pending (only temp checkpoint)",
            aicx::IndexReadiness::Missing => "missing",
            aicx::IndexReadiness::PendingScanTimeout => "pending_scan_timeout",
        }
    );
    eprintln!("  backend:                {}", status.backend);
    eprintln!("  lexical_status:         {}", status.lexical_status);
    eprintln!("  dense_status:           {}", status.dense_status);
    eprintln!(
        "  dense_kind/count:       {} / {}",
        status.dense_kind, status.dense_count
    );
    if let Some(rec) = &status.dense_recommendation {
        eprintln!("  dense_recommendation:   {rec}");
    }
    eprintln!("  project_bucket:         {}", status.project_bucket);
    eprintln!("  canonical_chunks:       {}", status.canonical_chunks);
    eprintln!(
        "  semantic_index_present: {}",
        status.semantic_index_present
    );
    eprintln!(
        "  semantic_index_path:    {}",
        status.semantic_index_path.as_deref().unwrap_or("<none>")
    );
    eprintln!("  semantic_index_rows:    {}", status.semantic_index_rows);
    eprintln!(
        "  committed_at:           {}",
        status.committed_at.as_deref().unwrap_or("<none>")
    );
    eprintln!(
        "  newest_chunk_mtime:     {}",
        status.newest_chunk_mtime.as_deref().unwrap_or("<none>")
    );
    eprintln!("  source_sessions:        {}", status.source_sessions);
    eprintln!(
        "  newest_session_updated: {}",
        status
            .newest_session_updated_at
            .as_deref()
            .unwrap_or("<none>")
    );
    eprintln!(
        "  sessions_newer_than_chunks: {}",
        status.sessions_newer_than_chunks
    );
    eprintln!(
        "  sessions_without_timestamps: {}",
        status.sessions_without_timestamps
    );
    eprintln!(
        "  chunking_lag_secs:      {}",
        status
            .chunking_lag_secs
            .map(|value| value.to_string())
            .unwrap_or_else(|| "<unknown>".to_string())
    );
    eprintln!(
        "  semantic_index_mtime:   {}",
        status.semantic_index_mtime.as_deref().unwrap_or("<none>")
    );
    eprintln!(
        "  semantic_lag_secs:      {}",
        status
            .semantic_lag_secs
            .map(|value| value.to_string())
            .unwrap_or_else(|| "<unknown>".to_string())
    );
    eprintln!("  pending_chunks:         {}", status.pending_chunks);
    eprintln!("  temp_index_present:     {}", status.temp_index_present);
    eprintln!(
        "  temp_index_path:        {}",
        status.temp_index_path.as_deref().unwrap_or("<none>")
    );
    eprintln!("  temp_index_rows:        {}", status.temp_index_rows);
    eprintln!(
        "  temp_index_mtime:       {}",
        status.temp_index_mtime.as_deref().unwrap_or("<none>")
    );
    eprintln!(
        "  temp_index_bytes:       {}",
        status
            .temp_index_bytes
            .map(|value| value.to_string())
            .unwrap_or_else(|| "<none>".to_string())
    );
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn run_warmup(json: bool) -> Result<()> {
    let cfg = aicx::embedder::EmbeddingConfig::from_env();
    if cfg.backend == aicx::embedder::BackendPreference::Cloud
        && cfg.cloud.as_ref().is_some_and(|cloud| {
            !cloud.url.contains("localhost:")
                && !cloud.url.contains("127.0.0.1:")
                && !cloud.url.contains("0.0.0.0:")
        })
    {
        let payload = serde_json::json!({
            "skipped": true,
            "reason": "remote cloud backend; warmth probe skipped to avoid paid/noisy calls",
            "time_to_first_vector_ms": null,
        });
        if json {
            println!("{}", serde_json::to_string_pretty(&payload)?);
        } else {
            eprintln!("aicx warmup skipped: remote cloud backend");
        }
        return Ok(());
    }

    let start = std::time::Instant::now();
    let stats = aicx::vector_index::dry_run_index(None, 1)?;
    let elapsed = start.elapsed();
    let payload = serde_json::json!({
        "skipped": false,
        "time_to_first_vector_ms": elapsed.as_millis(),
        "embedded_chunks": stats.embeddings_computed,
        "model_id": stats.model_id,
        "model_profile": stats.model_profile,
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else {
        eprintln!(
            "aicx warmup: first vector in {} ms ({} chunk probe)",
            elapsed.as_millis(),
            stats.embeddings_computed
        );
    }
    Ok(())
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
fn run_warmup(json: bool) -> Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "skipped": true,
                "reason": "binary built without embedder features",
                "time_to_first_vector_ms": null,
            }))?
        );
    } else {
        eprintln!("aicx warmup unavailable: binary built without embedder features");
    }
    Ok(())
}

/// Read one canonical chunk and print metadata plus content.
fn run_read(reference: &str, max_chars: Option<usize>, json: bool) -> Result<()> {
    let chunk = legacy_archive::read_context_chunk(reference, max_chars)?;

    if json {
        println!("{}", serde_json::to_string(&chunk)?);
        return Ok(());
    }

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    writeln!(
        out,
        "{} | {} | {} | {} | chunk {:03}",
        chunk.project, chunk.agent, chunk.date, chunk.kind, chunk.chunk
    )?;
    writeln!(out, "session: {}", chunk.session_id)?;
    writeln!(out, "path: {}", chunk.path.display())?;
    writeln!(out, "relative: {}", chunk.relative_path)?;
    writeln!(out, "bytes: {}", chunk.bytes)?;
    if chunk.truncated {
        writeln!(out, "truncated: true")?;
    }
    writeln!(out)?;
    write!(out, "{}", chunk.content)?;
    if !chunk.content.ends_with('\n') {
        writeln!(out)?;
    }
    out.flush()?;

    Ok(())
}

/// Retrieve chunks by steering metadata (frontmatter sidecar fields).
struct SteerRunArgs<'a> {
    run_id: Option<&'a str>,
    prompt_id: Option<&'a str>,
    kind: Option<&'a str>,
    projects: &'a [String],
    date: Option<&'a str>,
    json: bool,
    filters: RetrievalFilters,
    project_match: legacy_archive::ProjectMatchMode,
}

fn run_steer(args: SteerRunArgs<'_>) -> Result<()> {
    let SteerRunArgs {
        run_id,
        prompt_id,
        kind,
        projects,
        date,
        json,
        filters,
        project_match,
    } = args;
    let rt = tokio::runtime::Runtime::new()?;
    let limit = filters.limit.unwrap_or(DEFAULT_RETRIEVAL_LIMIT);

    let effective_date = date;
    let (date_lo, date_hi) = if let Some(d) = effective_date {
        let bounds = parse_date_filter(d)?;
        (bounds.0, bounds.1)
    } else {
        (filters.since.clone(), filters.until.clone())
    };

    let frame_kind = filters.frame_kind.map(Into::into);
    let project_resolution = resolve_project_filters_or_error(projects, project_match, true)?;
    let scopes = project_scopes(&project_resolution.selected);
    let mut metadatas = Vec::new();
    for project in scopes {
        let filter = aicx::steer_index::SteerFilter {
            run_id,
            prompt_id,
            agent: filters.agent.as_deref(),
            kind,
            frame_kind,
            project,
            date_lo: date_lo.as_deref(),
            date_hi: date_hi.as_deref(),
        };
        let mut batch = rt.block_on(aicx::steer_index::search_steer_index(&filter, limit))?;
        metadatas.append(&mut batch);
    }
    dedup_steer_metadata(&mut metadatas);

    if let Some(sort_order) = filters.sort {
        metadatas.sort_by(|a, b| {
            let t_a = a
                .get("timestamp")
                .and_then(|v| v.as_str())
                .or_else(|| a.get("date").and_then(|v| v.as_str()))
                .unwrap_or("");
            let t_b = b
                .get("timestamp")
                .and_then(|v| v.as_str())
                .or_else(|| b.get("date").and_then(|v| v.as_str()))
                .unwrap_or("");
            match sort_order {
                SortOrder::Newest => t_b.cmp(t_a),
                SortOrder::Oldest => t_a.cmp(t_b),
                SortOrder::Score => std::cmp::Ordering::Equal, // steer_index has no score natively, ignore
            }
        });
    }
    metadatas.truncate(limit);

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let color = stdout.is_terminal();
    let matched = metadatas.len();
    let aicx_home = aicx::aicx_home::ensure()?;
    let oracle_status = aicx::oracle::OracleStatus::metadata_steer(
        &aicx_home,
        matched,
        matched,
        aicx::oracle::verify_paths(metadatas.iter().filter_map(|meta| {
            meta.get("path")
                .or_else(|| meta.get("source_chunk"))
                .and_then(|value| value.as_str())
                .map(std::path::PathBuf::from)
        })),
    );

    if json {
        let json = serde_json::to_string_pretty(&aicx::oracle::OracleEnvelope {
            oracle_status,
            claim_honesty: aicx::oracle::ClaimHonesty::canonical(),
            results: metadatas.len(),
            items: &metadatas,
        })?;
        println!("{json}");
        return Ok(());
    }

    for meta in metadatas {
        let path = meta.get("path").and_then(|v| v.as_str()).unwrap_or("?");
        let p = meta.get("project").and_then(|v| v.as_str()).unwrap_or("?");
        let a = meta.get("agent").and_then(|v| v.as_str()).unwrap_or("?");
        let d = meta.get("date").and_then(|v| v.as_str()).unwrap_or("?");
        let k = meta.get("kind").and_then(|v| v.as_str()).unwrap_or("?");
        let run_str = meta.get("run_id").and_then(|v| v.as_str()).unwrap_or("-");
        let prompt_str = meta
            .get("prompt_id")
            .and_then(|v| v.as_str())
            .unwrap_or("-");
        let model_str = meta
            .get("agent_model")
            .and_then(|v| v.as_str())
            .unwrap_or("-");

        if color {
            let _ = writeln!(
                out,
                "\x1b[1;36m{}\x1b[0m | \x1b[35m{}\x1b[0m | \x1b[90m{}\x1b[0m | {}",
                p, a, d, k
            );
            let _ = writeln!(
                out,
                "  run_id: \x1b[33m{run_str}\x1b[0m  prompt_id: \x1b[33m{prompt_str}\x1b[0m  model: \x1b[90m{model_str}\x1b[0m"
            );
            let _ = writeln!(out, "  \x1b[90;4m{}\x1b[0m", path);
            let _ = writeln!(out);
        } else {
            let _ = writeln!(out, "{} | {} | {} | {}", p, a, d, k);
            let _ = writeln!(
                out,
                "  run_id: {run_str}  prompt_id: {prompt_str}  model: {model_str}"
            );
            let _ = writeln!(out, "  {}", path);
            let _ = writeln!(out);
        }
    }

    let _ = out.flush();
    if io::stderr().is_terminal() {
        eprintln!(
            "{matched} match(es) from steer index. oracle_status: backend=steer_metadata index=metadata_steer derived=rebuildable_from_canonical_chunks loctree_scope_safe={}",
            oracle_status.loctree_scope_safe
        );
    }

    Ok(())
}

fn dedup_steer_metadata(metadatas: &mut Vec<serde_json::Value>) {
    let mut seen = BTreeSet::new();
    metadatas.retain(|meta| {
        let key = meta
            .get("path")
            .or_else(|| meta.get("source_chunk"))
            .and_then(|value| value.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| meta.to_string());
        seen.insert(key)
    });
}

fn refs_cutoff(hours: u64) -> std::time::SystemTime {
    if hours == 0 {
        std::time::UNIX_EPOCH
    } else {
        std::time::SystemTime::now() - std::time::Duration::from_secs(hours.saturating_mul(3600))
    }
}

/// List residual legacy archive chunks, filtered by recency.
fn run_refs(
    hours: u64,
    project: Option<String>,
    emit: RefsEmit,
    strict: bool,
    project_match: legacy_archive::ProjectMatchMode,
) -> Result<()> {
    let cutoff = refs_cutoff(hours);
    let projects = project.into_iter().collect::<Vec<_>>();
    let resolution = resolve_project_filters_or_error(&projects, project_match, false)?;
    let mut files = Vec::new();
    for scope in project_scopes(&resolution.selected) {
        files.extend(legacy_archive::context_files_since(cutoff, scope)?);
    }
    files.sort_by(|left, right| left.path.cmp(&right.path));
    files.dedup_by(|left, right| left.path == right.path);
    if strict {
        files.retain(|file| !is_noise_artifact(&file.path));
    }

    if files.is_empty() {
        eprintln!("No context files found within last {} hours.", hours);
    } else {
        match emit {
            RefsEmit::Summary => print_refs_summary(&files)?,
            RefsEmit::Paths => {
                let stdout = io::stdout();
                let mut out = io::BufWriter::new(stdout.lock());
                for f in &files {
                    if let Err(err) = writeln!(out, "{}", f.path.display()) {
                        if err.kind() == io::ErrorKind::BrokenPipe {
                            return Ok(());
                        }
                        return Err(err.into());
                    }
                }
                if let Err(err) = out.flush() {
                    if err.kind() == io::ErrorKind::BrokenPipe {
                        return Ok(());
                    }
                    return Err(err.into());
                }
                if io::stderr().is_terminal() {
                    eprintln!("({} files)", files.len());
                }
            }
        }
    }

    Ok(())
}

#[derive(Default)]
struct RefsAgentSummary {
    files: usize,
    days: BTreeSet<String>,
}

#[derive(Default)]
struct RefsProjectSummary {
    total_files: usize,
    min_date: Option<String>,
    max_date: Option<String>,
    latest: Option<String>,
    agents: BTreeMap<String, RefsAgentSummary>,
}

fn print_refs_summary(files: &[legacy_archive::StoredContextFile]) -> Result<()> {
    let mut by_project: BTreeMap<String, RefsProjectSummary> = BTreeMap::new();

    for path in files {
        let file_name = path
            .path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("unknown-file")
            .to_string();
        let date = path.date_iso.clone();
        let project = path.project.clone();
        let latest_rel = format!("{}/{}/{}", date, path.kind.dir_name(), file_name);
        let agent = path.agent.to_ascii_lowercase();

        let project_summary = by_project.entry(project).or_default();
        project_summary.total_files += 1;

        if project_summary
            .min_date
            .as_ref()
            .is_none_or(|min_date| &date < min_date)
        {
            project_summary.min_date = Some(date.clone());
        }
        if project_summary
            .max_date
            .as_ref()
            .is_none_or(|max_date| &date > max_date)
        {
            project_summary.max_date = Some(date.clone());
        }
        if project_summary
            .latest
            .as_ref()
            .is_none_or(|latest| &latest_rel > latest)
        {
            project_summary.latest = Some(latest_rel);
        }

        let agent_summary = project_summary.agents.entry(agent).or_default();
        agent_summary.files += 1;
        agent_summary.days.insert(date);
    }

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for (project, summary) in &by_project {
        let date_range = match (&summary.min_date, &summary.max_date) {
            (Some(min), Some(max)) => format!("{min} .. {max}"),
            _ => "unknown".to_string(),
        };

        let agent_details = summary
            .agents
            .iter()
            .map(|(agent, data)| format!("{agent}: {} files/{} days", data.files, data.days.len()))
            .collect::<Vec<_>>()
            .join(", ");

        let latest = summary.latest.as_deref().unwrap_or("unknown");

        if let Err(err) = writeln!(
            out,
            "{}: {} files ({}) [{}] latest: {}",
            project, summary.total_files, date_range, agent_details, latest
        ) {
            if err.kind() == io::ErrorKind::BrokenPipe {
                return Ok(());
            }
            return Err(err.into());
        }
    }

    if let Err(err) = out.flush() {
        if err.kind() == io::ErrorKind::BrokenPipe {
            return Ok(());
        }
        return Err(err.into());
    }

    Ok(())
}

/// Manage dedup state.
fn run_state(
    reset: bool,
    project: Option<String>,
    info: bool,
    project_match: legacy_archive::ProjectMatchMode,
) -> Result<()> {
    let _state_guard = aicx::locks::acquire_exclusive(aicx::locks::state_lock_path()?)?;
    let mut state = StateManager::load()?;

    let project_filters = project.into_iter().collect::<Vec<_>>();
    let corpus = state.seen_hashes.keys().cloned().collect::<Vec<_>>();
    let project_resolution = if project_filters.is_empty() {
        legacy_archive::ProjectIdentityResolution {
            selected: Vec::new(),
            candidates: Vec::new(),
            unresolved_filters: Vec::new(),
            match_mode: project_match,
        }
    } else {
        legacy_archive::require_project_resolution(&project_filters, &corpus, project_match)?
    };

    if info {
        // B-P1-13: honor `--project` filter on --info as well as on --reset.
        // When set, narrow the seen-hash listing (and totals) to buckets that
        // match the filter via the canonical project_filter_matches resolver
        // (`<owner>/<repo>` strict, `<owner>/` org wildcard, `/<repo>` repo
        // wildcard, bare `name` cross-org). Watermarks and runs are global
        // and remain unfiltered.
        eprintln!("=== State Info ===");
        if !project_resolution.selected.is_empty() {
            eprintln!(
                "Filtered by project: {}",
                project_resolution.selected.join(", ")
            );
        }
        if !project_resolution.selected.is_empty() {
            let matched: Vec<(&String, &aicx::state::SeenHashSet)> = state
                .seen_hashes
                .iter()
                .filter(|(bucket, _)| project_resolution.selected.contains(bucket))
                .collect();
            let total: usize = matched.iter().map(|(_, set)| set.len()).sum();
            eprintln!("  Total hashes (filtered): {}", total);
            eprintln!("  Projects (filtered):     {}", matched.len());
            for (proj, set) in &matched {
                eprintln!("    {}: {} hashes", proj, set.len());
            }
        } else {
            eprintln!("  Total hashes: {}", state.total_hashes());
            eprintln!("  Projects: {}", state.seen_hashes.len());
            for (proj, set) in &state.seen_hashes {
                eprintln!("    {}: {} hashes", proj, set.len());
            }
        }
        eprintln!("  Watermarks: {}", state.last_processed.len());
        for (src, ts) in &state.last_processed {
            eprintln!("    {}: {}", src, ts);
        }
        eprintln!("  Runs: {}", state.runs.len());
        return Ok(());
    }

    if reset {
        if !project_resolution.selected.is_empty() {
            for project in &project_resolution.selected {
                state.reset_project(project);
            }
            state.save()?;
            eprintln!(
                "Reset hashes for project: {}",
                project_resolution.selected.join(", ")
            );
        } else {
            state.reset_all();
            state.save()?;
            eprintln!("Reset all dedup hashes.");
        }
        return Ok(());
    }

    eprintln!("Use --info to show state or --reset to clear. See --help.");
    Ok(())
}

struct DashboardServerRunArgs {
    aicx_home: Option<PathBuf>,
    scope: DashboardScope,
    host: String,
    port: u16,
    no_open: bool,
    bg: bool,
    allow_cors_origins: Option<String>,
    auth_token: Option<String>,
    require_auth: bool,
    allow_no_origin: bool,
    artifact: PathBuf,
    title: String,
    preview_chars: usize,
}

/// Run dashboard server mode with lightweight HTML shell and API-backed regeneration.
fn run_dashboard_server(args: DashboardServerRunArgs) -> Result<()> {
    let root = if let Some(path) = args.aicx_home {
        path
    } else {
        aicx::aicx_home::ensure()?
    };
    let host: std::net::IpAddr = args.host.parse().with_context(|| {
        format!(
            "Invalid --host IP address '{}'. Example valid value: 127.0.0.1",
            args.host
        )
    })?;
    let cors_policy = DashboardCorsPolicy::from_cli(args.allow_cors_origins.as_deref())?;
    let auth_config = aicx::auth::load_auth_config(args.auth_token.as_deref(), args.require_auth)?;
    dashboard_server::validate_dashboard_host_policy(
        host,
        &cors_policy,
        args.allow_cors_origins.is_some(),
        &auth_config,
    )?;
    let artifact_path = args.artifact;

    if args.bg {
        return spawn_dashboard_server_background(DashboardServerBackgroundArgs {
            aicx_home: root,
            scope: args.scope,
            host,
            port: args.port,
            title: &args.title,
            preview_chars: args.preview_chars,
            allow_cors_origins: args.allow_cors_origins.as_deref(),
            auth_token: args.auth_token.as_deref(),
            require_auth: args.require_auth,
            allow_no_origin: args.allow_no_origin,
        });
    }

    if !host.is_loopback() {
        eprintln!(
            "! Warning: dashboard server is binding beyond loopback on http://{}:{}",
            host, args.port
        );
        eprintln!("  CORS policy: {}", cors_policy.label());
    }

    let config = DashboardServerConfig {
        aicx_home: root,
        scope: args.scope,
        title: args.title,
        preview_chars: args.preview_chars,
        artifact_path,
        cors_policy,
        host,
        port: args.port,
        auth: auth_config,
        allow_no_origin: args.allow_no_origin,
    };

    // Loopback only: the `#token=` fragment logs the browser in without the
    // token ever being printed or sent as part of an HTTP request.
    if !args.no_open && host.is_loopback() {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        let url = dashboard_server::login_url(host, args.port, &config.auth);
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open").arg(&url).spawn();
        }
        #[cfg(target_os = "linux")]
        {
            let _ = std::process::Command::new("xdg-open").arg(&url).spawn();
        }
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("Failed to create tokio runtime for dashboard server")?;

    runtime.block_on(dashboard_server::run_dashboard_server(config))
}

struct DashboardServerBackgroundArgs<'a> {
    aicx_home: PathBuf,
    scope: DashboardScope,
    host: std::net::IpAddr,
    port: u16,
    title: &'a str,
    preview_chars: usize,
    allow_cors_origins: Option<&'a str>,
    auth_token: Option<&'a str>,
    require_auth: bool,
    allow_no_origin: bool,
}

fn spawn_dashboard_server_background(args: DashboardServerBackgroundArgs<'_>) -> Result<()> {
    let current_exe = std::env::current_exe().context("Resolve current aicx executable")?;
    let mut command = std::process::Command::new(&current_exe);
    command
        .arg("dashboard")
        .arg("--serve")
        .arg("--no-open")
        .arg("--host")
        .arg(args.host.to_string())
        .arg("--port")
        .arg(args.port.to_string())
        .arg("--aicx-home")
        .arg(args.aicx_home.as_os_str());

    if let Some(project) = args.scope.project.as_deref() {
        command.arg("--project").arg(project);
    }
    if let Some(hours) = args.scope.hours {
        command.arg("--hours").arg(hours.to_string());
    }
    if let Some(policy) = args.allow_cors_origins {
        command.arg("--allow-cors-origins").arg(policy);
    }
    if let Some(token) = args.auth_token {
        command.arg("--auth-token").arg(token);
    }
    command
        .arg("--require-auth")
        .arg(if args.require_auth { "true" } else { "false" });
    if args.allow_no_origin {
        command.arg("--allow-no-origin");
    }
    if args.title != DEFAULT_DASHBOARD_TITLE {
        command.arg("--title").arg(args.title);
    }
    if args.preview_chars != aicx::result_format::RESULT_BODY_PREVIEW_CHARS {
        command
            .arg("--preview-chars")
            .arg(args.preview_chars.to_string());
    }

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }

    let child = command.spawn().with_context(|| {
        format!(
            "Spawn background dashboard server via {}",
            current_exe.display()
        )
    })?;

    eprintln!("✓ Dashboard server launched in background");
    eprintln!("  PID: {}", child.id());
    eprintln!("  URL: http://{}:{}", args.host, args.port);
    eprintln!("  AICX home: {}", args.aicx_home.display());
    Ok(())
}

/// Build and write an AI context dashboard HTML file.
struct DashboardRunArgs {
    aicx_home: Option<PathBuf>,
    scope: DashboardScope,
    output: PathBuf,
    title: String,
    preview_chars: usize,
}

fn default_dashboard_output_path() -> Result<PathBuf> {
    Ok(aicx::aicx_home::ensure()?.join("aicx-dashboard.html"))
}

fn run_dashboard_command(
    mut args: DashboardArgs,
    project_match: legacy_archive::ProjectMatchMode,
) -> Result<()> {
    if args.serve && args.generate_html {
        return Err(anyhow::anyhow!(
            "Choose either --serve or --generate-html, not both."
        ));
    }

    let root = args
        .aicx_home
        .clone()
        .map(Ok)
        .unwrap_or_else(aicx::aicx_home::ensure)?;
    if aicx::catalog::sessions_path_for(&root).is_file() {
        let user_home = aicx::os_user_home().context("No home dir")?;
        let refresh_hours = args.hours.unwrap_or(168).clamp(48, 720);
        let cutoff_ns = lookback_cutoff(refresh_hours)
            .timestamp_nanos_opt()
            .map(|value| value.max(0) as u128)
            .unwrap_or(0);
        let refresh = aicx::catalog::refresh_hot(&root, &user_home, cutoff_ns)?;
        eprintln!(
            "dashboard catalog refresh: changed={} admitted={} reattributed={} ({} ms)",
            refresh.changed_sessions,
            refresh.admitted_sessions,
            refresh.reattributed_sessions,
            refresh.wall_ms
        );
    }
    if args.project.is_none() {
        args.project = current_checkout_project().ok();
    }
    if let Some(filter) = args.project.as_ref() {
        let mut corpus = aicx::catalog::project_identities_from_catalog_at(&root)?;
        if corpus.is_empty() {
            corpus = legacy_archive::project_identities_in_store_at(&root)?;
        }
        let filters = vec![filter.clone()];
        let resolution =
            legacy_archive::require_project_resolution(&filters, &corpus, project_match)?;
        if resolution.selected.len() != 1 {
            anyhow::bail!(
                "dashboard project scope must resolve to one project; candidates:\n  - {}",
                resolution.selected.join("\n  - ")
            );
        }
        args.project = resolution.selected.into_iter().next();
    }

    if args.serve {
        if args.output.is_some() {
            return Err(anyhow::anyhow!(
                "--output is only valid with generated HTML mode. Use `aicx dashboard --generate-html -o <path>`."
            ));
        }

        return run_dashboard_server(DashboardServerRunArgs {
            aicx_home: args.aicx_home,
            scope: DashboardScope {
                project: args.project,
                hours: args.hours,
            },
            host: args.host.unwrap_or_else(|| "127.0.0.1".to_string()),
            port: args.port.unwrap_or(9478),
            no_open: args.no_open,
            bg: args.bg,
            allow_cors_origins: args.allow_cors_origins,
            auth_token: args.auth_token,
            require_auth: args.require_auth,
            allow_no_origin: args.allow_no_origin,
            artifact: default_dashboard_output_path()?,
            title: args.title,
            preview_chars: args.preview_chars,
        });
    }

    if args.host.is_some()
        || args.port.is_some()
        || args.no_open
        || args.bg
        || args.allow_cors_origins.is_some()
        || args.auth_token.is_some()
    {
        return Err(anyhow::anyhow!(
            "--host, --port, --no-open, --bg, --allow-cors-origins, and --auth-token are only valid with --serve."
        ));
    }

    if !args.generate_html {
        eprintln!("# Tip: add --serve for live HTTP server mode");
    }

    run_dashboard(DashboardRunArgs {
        aicx_home: args.aicx_home,
        scope: DashboardScope {
            project: args.project,
            hours: args.hours,
        },
        output: args.output.unwrap_or(default_dashboard_output_path()?),
        title: args.title,
        preview_chars: args.preview_chars,
    })
}

/// Build and write an AI context dashboard HTML file.
fn run_dashboard(args: DashboardRunArgs) -> Result<()> {
    let root = if let Some(path) = args.aicx_home {
        path
    } else {
        aicx::aicx_home::ensure()?
    };

    let config = DashboardConfig {
        aicx_home: root.clone(),
        title: args.title,
        preview_chars: args.preview_chars,
        scope: args.scope,
    };

    let artifact = dashboard::build_dashboard(&config)?;

    let mut output_path = aicx::sanitize::validate_write_path(&args.output)?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create output directory: {}", parent.display()))?;
    }
    output_path = aicx::sanitize::validate_write_path(&output_path)?;
    fs::write(&output_path, artifact.html)
        .with_context(|| format!("Failed to write dashboard: {}", output_path.display()))?;

    eprintln!("✓ Dashboard generated");
    eprintln!("  Output: {}", output_path.display());
    eprintln!("  Store: {}", root.display());
    eprintln!(
        "  Stats: {} projects, {} days, {} files, {} agents",
        artifact.stats.total_projects,
        artifact.stats.total_days,
        artifact.stats.total_files,
        artifact.stats.agents_detected
    );
    eprintln!("  Backend: {}", artifact.stats.search_backend);
    eprintln!(
        "  Estimated timeline entries: {}",
        artifact.stats.total_entries_estimate
    );
    if !artifact.assumptions.is_empty() {
        eprintln!("  Assumptions:");
        for assumption in artifact.assumptions.iter().take(8) {
            eprintln!("    - {}", assumption);
        }
    }

    println!("{}", output_path.display());
    Ok(())
}

/// Build a standalone HTML explorer for Vibecrafted report artifacts.
struct ReportsExtractorRunArgs {
    artifacts_root: Option<PathBuf>,
    org: String,
    repo: Option<String>,
    workflow: Option<String>,
    date_from: Option<String>,
    date_to: Option<String>,
    output: PathBuf,
    bundle_output: Option<PathBuf>,
    title: String,
    preview_chars: usize,
    force: bool,
    deterministic: bool,
}

fn default_reports_output_path() -> Result<PathBuf> {
    Ok(aicx::aicx_home::ensure()?.join("aicx-reports.html"))
}

fn run_reports_command(args: ReportsArgs) -> Result<()> {
    // Env var hook keeps CI/scripts reproducible without rewiring CLI flags.
    let deterministic = args.deterministic
        || matches!(
            std::env::var("AICX_REPORTS_DETERMINISTIC")
                .ok()
                .as_deref()
                .map(str::trim),
            Some("1") | Some("true") | Some("TRUE") | Some("yes") | Some("YES")
        );
    run_reports_extractor(ReportsExtractorRunArgs {
        artifacts_root: args.artifacts_root,
        org: args.org,
        repo: args.repo,
        workflow: args.workflow,
        date_from: args.date_from,
        date_to: args.date_to,
        output: args.output.unwrap_or(default_reports_output_path()?),
        bundle_output: args.bundle_output,
        title: args.title,
        preview_chars: args.preview_chars,
        force: args.force,
        deterministic,
    })
}

fn run_corpus_command(args: CorpusArgs) -> Result<()> {
    match args.command {
        CorpusCommand::Audit(audit_args) => {
            let report = corpus::audit(&corpus::CorpusAuditOptions {
                roots: audit_args.roots.root,
            })?;
            if matches!(audit_args.emit, CorpusEmit::Json) {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", corpus::format_audit_text(&report));
            }
        }
        CorpusCommand::Repair(repair_args) => {
            let repair_manifest = corpus::repair(&corpus::CorpusRepairOptions {
                roots: repair_args.roots.root,
                dry_run: repair_args.dry_run,
                apply: repair_args.apply,
                backup: repair_args.backup,
                manifest_path: repair_args.manifest,
            })?;
            if matches!(repair_args.emit, CorpusEmit::Json) {
                println!("{}", serde_json::to_string_pretty(&repair_manifest)?);
            } else {
                print!("{}", corpus::format_repair_text(&repair_manifest));
            }
        }
        CorpusCommand::ValidateCards(validate_args) => {
            let roots = validate_args.root.into_iter().collect();
            let report = corpus::validate_cards(&corpus::CorpusValidateOptions {
                roots,
                strict: validate_args.strict,
            })?;
            if validate_args.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", corpus::format_validate_cards_text(&report));
            }
            if report.strict && !report.passed {
                anyhow::bail!(
                    "corpus validate-cards found {} hard violation(s)",
                    report.totals.hard_violations
                );
            }
        }
    }

    Ok(())
}

fn run_reports_extractor(args: ReportsExtractorRunArgs) -> Result<()> {
    let artifacts_root = if let Some(path) = args.artifacts_root {
        path
    } else {
        default_vibecrafted_artifacts_root()?
    };
    let repo = if let Some(repo) = args.repo {
        repo
    } else {
        sources::infer_repo_name_from_current_dir()?
    };
    let date_from = parse_cli_date(args.date_from.as_deref(), "--date-from")?;
    let date_to = parse_cli_date(args.date_to.as_deref(), "--date-to")?;
    let bundle_output = args
        .bundle_output
        .clone()
        .unwrap_or_else(|| default_reports_bundle_path(&args.output));
    let config = ReportsExtractorConfig {
        artifacts_root: artifacts_root.clone(),
        org: args.org,
        repo: repo.clone(),
        date_from,
        date_to,
        workflow: args.workflow,
        title: args.title,
        preview_chars: args.preview_chars,
        deterministic: args.deterministic,
    };

    let artifact = reports_extractor::build_reports_explorer(&config)?;
    write_text_output(
        &args.output,
        &artifact.html,
        "report explorer HTML",
        args.force,
    )?;
    write_text_output(
        &bundle_output,
        &artifact.bundle_json,
        "report explorer JSON bundle",
        args.force,
    )?;

    eprintln!("✓ Vibecrafted reports extracted");
    eprintln!("  Repo: {}/{}", config.org, repo);
    eprintln!("  Artifacts: {}", artifacts_root.display());
    eprintln!("  HTML: {}", args.output.display());
    eprintln!("  Bundle: {}", bundle_output.display());
    eprintln!(
        "  Stats: {} records, {} completed, {} incomplete, {} workflows",
        artifact.stats.total_records,
        artifact.stats.completed_records,
        artifact.stats.incomplete_records,
        artifact.stats.total_workflows
    );
    println!("{}", args.output.display());
    Ok(())
}

fn default_vibecrafted_artifacts_root() -> Result<PathBuf> {
    let home =
        aicx::os_user_home().ok_or_else(|| anyhow::anyhow!("Cannot determine home directory"))?;
    Ok(home.join(".vibecrafted").join("artifacts"))
}

fn default_reports_bundle_path(output: &Path) -> PathBuf {
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let stem = output
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("aicx-reports");
    parent.join(format!("{stem}.bundle.json"))
}

fn parse_cli_date(value: Option<&str>, flag_name: &str) -> Result<Option<NaiveDate>> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let formats = ["%Y-%m-%d", "%Y_%m%d"];
    for format in formats {
        if let Ok(date) = NaiveDate::parse_from_str(value, format) {
            return Ok(Some(date));
        }
    }
    Err(anyhow::anyhow!(
        "Invalid {} value '{}'. Use YYYY-MM-DD or YYYY_MMDD.",
        flag_name,
        value
    ))
}

fn write_text_output(path: &Path, content: &str, label: &str, force: bool) -> Result<()> {
    let mut validated = aicx::sanitize::validate_write_path(path)?;
    if let Some(parent) = validated.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create output directory: {}", parent.display()))?;
    }
    validated = aicx::sanitize::validate_write_path(&validated)?;
    if !force && validated.exists() {
        return Err(anyhow::anyhow!(
            "Refusing to overwrite existing {label} at {}: pass --force to replace it.",
            validated.display()
        ));
    }
    fs::write(&validated, content)
        .with_context(|| format!("Failed to write {}: {}", label, validated.display()))
}

#[cfg(test)]
#[path = "main/tests.rs"]
mod tests;
