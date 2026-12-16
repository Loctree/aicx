//! Clap grammar for the `aicx` binary: `Cli`, `Commands` and every argument
//! group, subcommand enum and value enum they use. Moved verbatim out of
//! `main.rs`; only visibility changed so the rest of the binary can reach it.

use aicx::mcp::{MCP_AUTO_REFRESH_INTERVAL_SECONDS, McpTransport};
use aicx::timeline;
use clap::{ArgAction, Args, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use std::path::{Path, PathBuf};

use super::cli_config;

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
pub(crate) struct Cli {
    /// Verbose diagnostics: echo per-file extractor warnings to stderr.
    ///
    /// Default behavior aggregates warnings into a per-extractor SUMMARY
    /// (≤5 lines) at end of run; structured per-run detail is always written
    /// to `~/.aicx/state/diagnostics-<run-id>.log`. Pass `--verbose` to
    /// restore the pre-G-4 per-file echo for debugging individual sessions.
    #[arg(long, short = 'v', global = true)]
    pub(crate) verbose: bool,

    /// Opt in to project-family matching. By default project filters are exact
    /// and an ambiguous bare repository name fails closed.
    #[arg(long, global = true)]
    pub(crate) project_fuzzy: bool,

    /// Read provider logs under this home-shaped directory (e.g. .codex/sessions).
    /// Overrides AICX_SOURCE_ROOT and [sources].root without moving AICX_HOME.
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) source_root: Option<PathBuf>,

    /// Show every command, including the power-user surfaces hidden from
    /// the short help (catalog internals, per-agent extractors, intents,
    /// migrations, archive readers).
    #[arg(long)]
    pub(crate) help_full: bool,

    #[command(subcommand)]
    pub(crate) command: Option<Commands>,
}

#[derive(Clone, Copy, Debug, Args)]
pub(crate) struct RedactionArgs {
    /// Redact secrets (tokens/keys) from outputs before writing/syncing.
    ///
    /// Use `--no-redact-secrets` to disable (not recommended).
    #[arg(
        long = "no-redact-secrets",
        action = ArgAction::SetFalse,
        default_value_t = true
    )]
    pub(crate) redact_secrets: bool,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum StdoutEmit {
    /// Print legacy archive chunk paths (one per line).
    Paths,
    /// Print JSON report (includes the compatibility `store_paths` field).
    Json,
    /// Print nothing to stdout.
    None,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum RefsEmit {
    /// Print a compact per-project summary.
    Summary,
    /// Print raw file paths (one per line).
    Paths,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum CorpusEmit {
    /// Print a readable text report.
    Text,
    /// Print compact JSON.
    Json,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum OverlayFormat {
    Json,
}

/// Canonical extraction agents. The agent is a required `aicx extract`
/// subcommand — there is no `--agent`/`--format` flag grammar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExtractAgent {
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
    pub(crate) const fn label(self) -> &'static str {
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

    pub(crate) const fn catalog_kind(self) -> aicx::session_catalog::AgentKind {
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

    pub(crate) const fn parser_kind(self) -> aicx::parser::engine::AgentKind {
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
    pub(crate) fn session_roots(self, home: &Path) -> Vec<PathBuf> {
        aicx::source_path::provider_roots(self.catalog_kind(), home)
    }

    pub(crate) fn from_str(value: &str) -> Option<Self> {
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
pub(crate) enum ExtractTarget {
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
    pub(crate) fn split(self) -> (ExtractAgent, ExtractAgentArgs) {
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
pub(crate) struct ExtractAllArgs {
    #[command(flatten)]
    pub(crate) redaction: RedactionArgs,

    /// Restrict the pass to these providers (repeatable / comma list).
    /// Default: every provider the parser registry claims.
    ///
    /// Spelled `--provider`, not `--agent`: `--agent` is the removed
    /// flag-grammar spelling of the per-session form and must not come back
    /// carrying a different meaning.
    #[arg(long, value_delimiter = ',', value_name = "PROVIDER")]
    pub(crate) provider: Vec<String>,

    /// Project/repo filter, repeatable (OR across projects, AND with the
    /// other axes). A session whose cwd is unknown is filtered out, not
    /// guessed into the result.
    #[arg(short, long, value_delimiter = ',')]
    pub(crate) project: Vec<String>,

    /// Hours to look back over *event* timestamps (0 = unbounded). One cutoff
    /// is captured when the command starts and every session shares it.
    #[arg(short = 'H', long, default_value = "0")]
    pub(crate) hours: u64,

    /// Only user messages.
    #[arg(long, conflicts_with = "agent_only")]
    pub(crate) user_only: bool,

    /// Only assistant answers (`assistant_final`).
    #[arg(long)]
    pub(crate) agent_only: bool,

    /// Only shell commands the human submitted.
    #[arg(long)]
    pub(crate) user_commands: bool,

    /// Only tool / shell invocations the agent made.
    #[arg(long)]
    pub(crate) agent_commands: bool,

    /// Throne kind filter (repeatable / comma list), same vocabulary as
    /// `aicx extract <agent> --kind`.
    #[arg(long, value_delimiter = ',', value_name = "KIND")]
    pub(crate) kind: Vec<String>,

    /// Retained shell result body: none (default) | head=N | full.
    #[arg(long, default_value = "none", value_name = "none|head=N|full")]
    pub(crate) result: String,

    /// Conversation-first rendering.
    #[arg(long)]
    pub(crate) conversation: bool,

    /// Maximum message characters (0 = no truncation).
    #[arg(long, default_value = "0")]
    pub(crate) max_message_chars: usize,

    /// Output root for the extracts. Defaults to `<AICX_HOME>/extracts`.
    #[arg(short, long, value_name = "DIR")]
    pub(crate) output: Option<PathBuf>,

    /// Re-materialize every selected session, ignoring the incremental state.
    #[arg(long, visible_alias = "force")]
    pub(crate) rebuild: bool,

    /// Plan only: report what each source would become, write nothing.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Emit the run manifest as JSON on stdout instead of the human summary.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Args)]
pub(crate) struct ExtractAgentArgs {
    #[command(flatten)]
    pub(crate) redaction: RedactionArgs,

    /// Session id: source id, logical id, alias, UUID suffix (≥8 chars), or
    /// unique prefix. Resolved through the session catalog before any parse.
    #[arg(long, conflicts_with = "file")]
    pub(crate) session: Option<String>,

    /// Direct source file. Builds a source handle from this path only — no
    /// catalog scan, no global AICX state. Requires `-o/--output`.
    #[arg(long)]
    pub(crate) file: Option<PathBuf>,

    /// Output file path. Required with `--file`; defaults to
    /// `~/.aicx/extracts/<agent>/<session_id>[_conversation][_user].md`
    /// in session mode.
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,

    /// Project/repo filter, repeatable or comma-separated (OR across
    /// projects, AND with every other axis). Entries are kept when their
    /// recorded cwd belongs to one of them; an entry with no known cwd is
    /// filtered out rather than guessed. A single value also names the
    /// output's project identity, as before.
    #[arg(short, long, value_delimiter = ',')]
    pub(crate) project: Vec<String>,

    /// Only include user messages (exclude assistant + reasoning)
    #[arg(long, conflicts_with = "agent_only")]
    pub(crate) user_only: bool,

    /// Only include assistant answers (`assistant_final`). Reasoning,
    /// inter-agent traffic and lineage metadata are excluded: they are not
    /// the assistant speaking to the operator.
    #[arg(long)]
    pub(crate) agent_only: bool,

    /// Only shell commands the human submitted (e.g. Codex
    /// `<user_shell_command>`). A command quoted in prose is not an execution.
    #[arg(long)]
    pub(crate) user_commands: bool,

    /// Only tool / shell invocations the agent made.
    #[arg(long)]
    pub(crate) agent_commands: bool,

    /// Maximum message characters in markdown (0 = no truncation)
    #[arg(long, default_value = "0")]
    pub(crate) max_message_chars: usize,

    /// Conversation-first mode: emit denoised user/assistant transcript only
    #[arg(long)]
    pub(crate) conversation: bool,

    /// Hours to look back inside the session view (0 = unbounded). A window
    /// on the projection, not a re-parse; absence is never a silent default.
    #[arg(short = 'H', long, default_value = "0")]
    pub(crate) hours: u64,

    /// Throne kind filter (repeatable / comma list): human | echo_seal |
    /// shell_action | inject | assistant_final | lineage_meta | inter_agent.
    /// `inter_agent` opens the inter-agent lane; it is never rendered as
    /// assistant and stays outside --conversation / --dialog by default.
    #[arg(long, value_delimiter = ',', value_name = "KIND")]
    pub(crate) kind: Vec<String>,

    /// Dialogue view: human speech (direct + delayed echo-bus / queued, with
    /// their seals) plus assistant-final answers.
    #[arg(long)]
    pub(crate) dialog: bool,

    /// Distilled handoff brief (inverted pyramid, one section per segment):
    /// outcome first, then decision candidates, gates, open questions and
    /// handoff signals, each with an evidence locator into the substrate.
    /// Rendered from the agent's distiller lane (`GenericLane` fail-open);
    /// mixed sessions get a multi-workstream header, never averaged outcomes.
    #[arg(long, conflicts_with_all = ["conversation", "dialog", "user_only", "agent_only", "user_commands", "agent_commands"])]
    pub(crate) brief: bool,

    /// Walk parent sessions through `session_meta.forked_from_id` (session
    /// catalog lookup, never filename guessing). Bare `--lineage` = unbounded;
    /// `--lineage=N` = at most N parents. Needs --session (catalog).
    #[arg(long, num_args = 0..=1, default_missing_value = "unbounded", require_equals = true, value_name = "DEPTH")]
    pub(crate) lineage: Option<String>,

    /// Retained shell result body: none (`$ cmd [N lines, sha256:…]`, default)
    /// | head=N | full. The body stays in the substrate either way.
    #[arg(long, default_value = "none", value_name = "none|head=N|full")]
    pub(crate) result: String,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
pub(crate) enum SortOrder {
    Newest,
    Oldest,
    Score,
}

#[derive(Clone, Copy, Debug, ValueEnum, PartialEq, Eq)]
#[value(rename_all = "snake_case")]
pub(crate) enum FrameKindArg {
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
pub(crate) enum UnresolvedModeArg {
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

pub(crate) const DEFAULT_DASHBOARD_TITLE: &str = "AICX Dashboard";
pub(crate) const DEFAULT_REPORTS_TITLE: &str = "AICX Report Explorer";

#[derive(Debug, Clone, ValueEnum)]
pub(crate) enum IngestSource {
    OperatorMd,
    LoctContextPack,
}

impl IngestSource {
    pub(crate) fn as_agent(&self) -> &'static str {
        match self {
            Self::OperatorMd => "operator-md",
            Self::LoctContextPack => "loct-context-pack",
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub(crate) enum SourceProtectionBackend {
    #[value(name = "git-local")]
    GitLocal,
}

impl SourceProtectionBackend {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::GitLocal => "git-local",
        }
    }
}

#[derive(Debug, Subcommand)]
pub(crate) enum SessionsCommand {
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
pub(crate) enum ClaimsCommand {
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
pub(crate) enum ResultsCommand {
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
pub(crate) enum SourcesCommands {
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
pub(crate) struct RetrievalFilters {
    /// Maximum number of results to return. Default is command-specific:
    /// search/steer 10, tail 20, intents unlimited (full roadmap).
    #[arg(long)]
    pub(crate) limit: Option<usize>,

    /// Sort order applied after filtering. Default: command-specific.
    #[arg(long, value_enum)]
    pub(crate) sort: Option<SortOrder>,

    /// Minimum score threshold (0-100; semantic match confidence).
    #[arg(long)]
    pub(crate) score: Option<u8>,

    /// Agent name filter: claude | codex | gemini | junie | grok | kimi | cursor | copilot | omp | agy | codescribe.
    #[arg(long)]
    pub(crate) agent: Option<String>,

    /// Lower date bound: YYYY-MM-DD or relative (e.g., 2026-04-23..).
    #[arg(long)]
    pub(crate) since: Option<String>,

    /// Upper date bound: YYYY-MM-DD.
    #[arg(long)]
    pub(crate) until: Option<String>,

    /// Frame channel filter: user_msg | agent_reply | internal_thought | tool_call.
    #[arg(long, value_enum)]
    pub(crate) frame_kind: Option<FrameKindArg>,
}

pub(crate) const MAX_CLI_SEARCH_LIMIT: usize = 10_000;

/// Default `--limit` for bounded retrieval commands (`search`, `steer`) when
/// the operator passes none. `tail` defaults to 20 and `intents` to unlimited
/// — see [`RetrievalFilters::limit`].
pub(crate) const DEFAULT_RETRIEVAL_LIMIT: usize = 10;

#[derive(Debug, Clone, Args)]
pub(crate) struct DashboardArgs {
    /// Run the live local HTTP dashboard instead of generating a static HTML file
    #[arg(long, conflicts_with = "generate_html")]
    pub(crate) serve: bool,

    /// Generate a standalone HTML file (default mode when no mode flag is passed)
    #[arg(long)]
    pub(crate) generate_html: bool,

    /// AICX home directory (default: ~/.aicx)
    #[arg(long = "aicx-home", value_name = "PATH")]
    pub(crate) aicx_home: Option<PathBuf>,

    /// Exact project scope. A bare repository name must resolve uniquely.
    #[arg(short, long)]
    pub(crate) project: Option<String>,

    /// Narrow the dashboard dataset to the last N hours (omit for all time)
    #[arg(short = 'H', long)]
    pub(crate) hours: Option<u64>,

    /// Output HTML path (default: ~/.aicx/aicx-dashboard.html)
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,

    /// Bind host IP address (default: 127.0.0.1, server mode only)
    #[arg(long, requires = "serve")]
    pub(crate) host: Option<String>,

    /// Bind TCP port (default: 9478, server mode only)
    #[arg(long, requires = "serve")]
    pub(crate) port: Option<u16>,

    /// Suppress automatic browser open on startup (server mode only)
    #[arg(long, requires = "serve")]
    pub(crate) no_open: bool,

    /// Detach the dashboard server into the background (`--serve` implies `--no-open`)
    #[arg(long, requires = "serve")]
    pub(crate) bg: bool,

    /// CORS origin policy for server mode: `local` (default), `tailscale`, `all`, or an explicit URL
    #[arg(long, requires = "serve", value_name = "PRESET|URL")]
    pub(crate) allow_cors_origins: Option<String>,

    /// Optional explicit auth token (overrides env / file / generated). Server mode only.
    #[arg(long, requires = "serve", value_name = "TOKEN")]
    pub(crate) auth_token: Option<String>,

    /// Bearer auth on dashboard `/api/*` is always enforced (default: true). Setting it to
    /// false was retired in 0.17.1 and is ignored with a warning.
    #[arg(long, requires = "serve", default_value_t = true, action = clap::ArgAction::Set)]
    pub(crate) require_auth: bool,

    /// Allow mutating dashboard API calls without Origin or Referer (tooling escape hatch).
    #[arg(long, requires = "serve")]
    pub(crate) allow_no_origin: bool,

    /// Document title
    #[arg(long, default_value = DEFAULT_DASHBOARD_TITLE)]
    pub(crate) title: String,

    /// Max osnowa characters per record (0 = no truncation). Default is the shared result preview.
    #[arg(long, default_value_t = aicx::result_format::RESULT_BODY_PREVIEW_CHARS)]
    pub(crate) preview_chars: usize,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct ReportsArgs {
    /// Vibecrafted artifact root (default: ~/.vibecrafted/artifacts)
    #[arg(long)]
    pub(crate) artifacts_root: Option<PathBuf>,

    /// Artifact organization bucket
    #[arg(long, default_value = "Vetcoders")]
    pub(crate) org: String,

    /// Repository bucket (defaults to the current directory name)
    #[arg(long)]
    pub(crate) repo: Option<String>,

    /// Workflow filter (matches workflow label, skill code, run/prompt IDs, lane, and title)
    #[arg(long)]
    pub(crate) workflow: Option<String>,

    /// Inclusive start date (YYYY-MM-DD or YYYY_MMDD)
    #[arg(long)]
    pub(crate) date_from: Option<String>,

    /// Inclusive end date (YYYY-MM-DD or YYYY_MMDD)
    #[arg(long)]
    pub(crate) date_to: Option<String>,

    /// Output HTML path (default: ~/.aicx/aicx-reports.html)
    #[arg(short, long)]
    pub(crate) output: Option<PathBuf>,

    /// Optional JSON bundle output path for later import/merge
    #[arg(long)]
    pub(crate) bundle_output: Option<PathBuf>,

    /// Overwrite existing HTML/bundle outputs. Without this flag, the command
    /// refuses to clobber a pre-existing file at either output path.
    #[arg(long, default_value_t = false)]
    pub(crate) force: bool,

    /// Derive `generated_at` from the latest record timestamp instead of
    /// `Utc::now()`. Also enabled via `AICX_REPORTS_DETERMINISTIC=1` env var.
    #[arg(long, default_value_t = false)]
    pub(crate) deterministic: bool,

    /// Document title
    #[arg(long, default_value = DEFAULT_REPORTS_TITLE)]
    pub(crate) title: String,

    /// Max preview characters per record (0 = no truncation)
    #[arg(long, default_value = "280")]
    pub(crate) preview_chars: usize,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CorpusArgs {
    #[command(subcommand)]
    pub(crate) command: CorpusCommand,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CorpusRootArgs {
    /// Corpus root(s) to scan. Defaults to $HOME/.aicx, $HOME/.ai-contexters, and optional $HOME/.xcia.
    #[arg(long, num_args = 1..)]
    pub(crate) root: Vec<PathBuf>,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CorpusAuditArgs {
    #[command(flatten)]
    pub(crate) roots: CorpusRootArgs,

    /// Output format: text or json.
    #[arg(long, value_enum, default_value_t = CorpusEmit::Text)]
    pub(crate) emit: CorpusEmit,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CorpusRepairArgs {
    #[command(flatten)]
    pub(crate) roots: CorpusRootArgs,

    /// Scan and report changes without modifying files. This is the default when --apply is omitted.
    #[arg(long)]
    pub(crate) dry_run: bool,

    /// Apply deterministic markdown repairs.
    #[arg(long, conflicts_with = "dry_run")]
    pub(crate) apply: bool,

    /// Write backups before applying repairs.
    #[arg(long)]
    pub(crate) backup: bool,

    /// Write the repair manifest to an explicit path, including dry-run previews.
    #[arg(long)]
    pub(crate) manifest: Option<PathBuf>,

    /// Output format: text or json.
    #[arg(long, value_enum, default_value_t = CorpusEmit::Text)]
    pub(crate) emit: CorpusEmit,
}

#[derive(Debug, Clone, Args)]
pub(crate) struct CorpusValidateCardsArgs {
    /// Store subtree or markdown card to validate. Defaults to the corpus roots used by audit.
    pub(crate) root: Option<PathBuf>,

    /// Exit non-zero when hard validation errors are present.
    #[arg(long)]
    pub(crate) strict: bool,

    /// Emit compact JSON instead of readable text.
    #[arg(long)]
    pub(crate) json: bool,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum CorpusCommand {
    /// Audit derived markdown corpora for Claude signature/thinking leakage and tool JSON noise.
    Audit(CorpusAuditArgs),

    /// Repair derived markdown without inventing or summarizing semantic content.
    Repair(CorpusRepairArgs),

    /// Validate card schema v1/v2 sidecars, headers, hashes, and signal parity.
    ValidateCards(CorpusValidateCardsArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct DashboardServeLegacyArgs {
    /// AICX home directory (default: ~/.aicx)
    #[arg(long = "aicx-home", value_name = "PATH")]
    pub(crate) aicx_home: Option<PathBuf>,

    /// Bind host IP address (loopback only; example: 127.0.0.1)
    #[arg(long, default_value = "127.0.0.1")]
    pub(crate) host: String,

    /// Bind TCP port
    #[arg(long, default_value = "9478")]
    pub(crate) port: u16,

    /// Suppress automatic browser open on startup
    #[arg(long)]
    pub(crate) no_open: bool,

    /// Legacy compatibility path retained for status surfaces; not written in server mode
    #[arg(long, hide = true)]
    pub(crate) artifact: Option<PathBuf>,

    /// Document title
    #[arg(long, default_value = DEFAULT_DASHBOARD_TITLE)]
    pub(crate) title: String,

    /// Max osnowa characters per record (0 = no truncation). Default is the shared result preview.
    #[arg(long, default_value_t = aicx::result_format::RESULT_BODY_PREVIEW_CHARS)]
    pub(crate) preview_chars: usize,
}

#[derive(Debug, Clone, Subcommand)]
pub(crate) enum IndexAction {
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
pub(crate) enum EvalAction {
    /// Run/list the operator search quality seed matrix.
    SearchQuality(SearchQualityEvalArgs),
}

#[derive(Debug, Clone, Args)]
pub(crate) struct SearchQualityEvalArgs {
    /// Execute the matrix against the active AICX runtime. Omit to only list cases.
    #[arg(long)]
    pub(crate) run: bool,

    /// Only evaluate selected case ids. Repeat or pass comma-separated values.
    #[arg(long = "case", value_delimiter = ',')]
    pub(crate) cases: Vec<String>,

    /// Number of evidence hits inspected per case.
    #[arg(long, default_value_t = 3)]
    pub(crate) top: usize,

    /// Search limit passed to `aicx search --evidence`.
    #[arg(long, default_value_t = 10)]
    pub(crate) limit: usize,

    /// Load a custom search-quality seed TOML. Defaults to the embedded curated seed.
    #[arg(long)]
    pub(crate) seed: Option<PathBuf>,

    /// Emit JSON instead of plain text.
    #[arg(short = 'j', long)]
    pub(crate) json: bool,

    /// Exit non-zero when any case fails. Useful for CI or local gates.
    #[arg(long)]
    pub(crate) strict: bool,

    /// Override the aicx binary used by --run.
    #[arg(long, hide = true)]
    pub(crate) aicx_bin: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub(crate) enum ContinuityAction {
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
pub(crate) enum CatalogAction {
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
pub(crate) enum Commands {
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

        /// Prune unreferenced `ov1:*.json` overlay snapshots under
        /// `$AICX_HOME/overlay-index-v1/` (any snapshot not matching its
        /// bucket's valid `materialized-output-v1.json` receipt). Safe:
        /// derived cache only; honors `--dry-run`.
        #[arg(long)]
        prune_overlay_cache: bool,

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
                "prune_overlay_cache",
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
