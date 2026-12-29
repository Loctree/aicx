//! Shared timeline and segmentation data types.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use chrono::{DateTime, Utc};
#[cfg(feature = "json-schema")]
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::PathBuf;

/// Canonical kind for a session segment in the store.
///
/// Kind determines the subdirectory under `<project>/<date>/` and is part
/// of the canonical store path. Classification is conservative: when in
/// doubt, segments fall through to `Other`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Conversations,
    Plans,
    Reports,
    #[default]
    Other,
}

impl Kind {
    /// Directory name used in the canonical store layout.
    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Conversations => "conversations",
            Self::Plans => "plans",
            Self::Reports => "reports",
            Self::Other => "other",
        }
    }

    /// Parse from a string (case-insensitive, accepts both singular and plural).
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "conversations" | "conversation" => Some(Self::Conversations),
            "plans" | "plan" => Some(Self::Plans),
            "reports" | "report" => Some(Self::Reports),
            "other" => Some(Self::Other),
            _ => None,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.dir_name())
    }
}

/// Canonical stream/frame classification for a timeline entry or stored chunk.
///
/// This axis is intentionally orthogonal to `role`: source formats drift in how
/// they spell assistant reasoning or tool payloads, but downstream retrieval
/// needs one stable vocabulary for "which channel is this?".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum FrameKind {
    UserMsg,
    AgentReply,
    InternalThought,
    ToolCall,
    SystemNote,
}

impl FrameKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserMsg => "user_msg",
            Self::AgentReply => "agent_reply",
            Self::InternalThought => "internal_thought",
            Self::ToolCall => "tool_call",
            Self::SystemNote => "system_note",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "user_msg" | "user" => Some(Self::UserMsg),
            "agent_reply" | "assistant" | "reply" => Some(Self::AgentReply),
            "internal_thought" | "thought" | "thinking" | "reasoning" => {
                Some(Self::InternalThought)
            }
            "tool_call" | "tool" | "tool_result" | "function_call" => Some(Self::ToolCall),
            "system_note" | "system" | "note" | "notification" | "error" => Some(Self::SystemNote),
            _ => None,
        }
    }
}

impl fmt::Display for FrameKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Neutral metadata for conversation JSON consumers.
///
/// This is descriptive only: it does not decide indexing policy, filtering, or
/// chunking behavior.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum MessageKind {
    #[default]
    Conversation,
    WorkflowPrompt,
    ContinuationSummary,
    CollapseStub,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "json-schema", derive(JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum CollapseStubKind {
    SkillRef,
    DedupRef,
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UtteranceAuthor {
    HumanOperator,
    Assistant,
    SystemOrTool,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthorBasis {
    ProviderFrame,
    LedgerDelivery,
    TranscriptImport,
    UnverifiedDelivery,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UtteranceTransport {
    NativeMessage,
    NativeQueue,
    NativeEcho,
    NativeControl,
    BusVoice,
    BusText,
    TranscriptVoice,
    Unknown,
}

/// How a message on the user lane got into its session, as far as the provider
/// recorded it. The lane alone does not say so: harness notes, prompts of
/// scripted sessions and messages of other agents arrive on it as well.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageOrigin {
    /// The source records nothing about it. Most providers never do.
    #[default]
    Unstated,
    /// Entered by somebody at an interactive session.
    Person,
    /// Nothing shows that somebody typed it here: the prompt of a scripted
    /// session, a side conversation, a note marked as metadata. A person's
    /// words can still be among them.
    Unattended,
    /// Recorded as sent by a program or another agent.
    Program,
}

impl MessageOrigin {
    fn is_unstated(&self) -> bool {
        *self == Self::Unstated
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventTimeBasis {
    ProviderRecord,
    LedgerFirstObserved,
    LedgerRecorded,
    TranscriptFilenameOffset,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UtteranceScopeBasis {
    ProviderWorkdir,
    RecipientRoute,
    Unknown,
}

/// Physical receipt for a user row corroborating a native queue submission
/// in the same artifact. It does not change the event's source locator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeDeliveryReceipt {
    pub source_line: u64,
    pub source_row_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_event_id: Option<String>,
}

/// Evidence for the event behind one view of a source message.
///
/// The source span locates physical units in this view's source artifact.
/// For line-framed sources it gives one-based, inclusive line numbers.
/// Block and part distinguish multiple frames inside a physical unit.
/// Text offsets in a rendered extract use a separate coordinate system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UtteranceProvenance {
    pub event_key: String,
    pub author: UtteranceAuthor,
    pub author_basis: AuthorBasis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_person: Option<String>,
    pub transport: UtteranceTransport,
    #[serde(default, skip_serializing_if = "MessageOrigin::is_unstated")]
    pub origin: MessageOrigin,
    pub event_time: Option<DateTime<Utc>>,
    pub time_basis: EventTimeBasis,
    pub scope_basis: UtteranceScopeBasis,
    pub source_span: (u64, u64),
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_block: Option<u64>,
    pub source_part: u32,
    /// False when shaping removed content that could have set quote or code
    /// boundaries. The event identity remains available in either case.
    #[serde(default)]
    pub classification_safe: bool,
    /// Hashed provider event ID when the original record supplied one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_time: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_delivery: Option<NativeDeliveryReceipt>,
    /// Ledger evidence about the acoustic seal, independent of author class.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acoustically_certified: Option<bool>,
}

impl UtteranceProvenance {
    /// Translate a native frame from a bounded batch to the original source.
    pub fn rebase_native(
        &mut self,
        agent: &str,
        session_id: &str,
        source_span: (u64, u64),
        source_block: Option<u64>,
    ) {
        self.source_span = source_span;
        self.source_block = source_block;
        // The row and part identify an occurrence. Equal words in two rows
        // are independent, and appending a row preserves every existing key.
        let address = serde_json::to_vec(&(
            agent,
            session_id,
            self.provider_event_id.is_none().then_some(source_span),
            &self.provider_event_id,
            source_block,
            self.source_part,
        ))
        .expect("native event address is serializable");
        self.event_key = format!("native.v1:{}", crate::engine::sha256_hex(&address));
    }
}

/// Unified timeline entry from any AI agent source.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimelineEntry {
    pub timestamp: DateTime<Utc>,
    pub agent: String,
    pub session_id: String,
    pub role: String,
    pub message: String,
    /// Frame classifier class of the turn this entry projects. `None` for
    /// entries that never went through the model (store chunks, importers,
    /// legacy archives); consumers then fall back to `frame_kind` + `role`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_class: Option<crate::engine::FrameClass>,
    /// Which conversation this entry is native to when several are laid out
    /// together (`--lineage`). `None` = single-conversation view.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lineage_origin: Option<crate::engine::EntryOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame_kind: Option<FrameKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The turn window's explicit workdir evidence pointed at more than one
    /// repo identity — mixed/unattributed scope, never assigned to a project
    /// bucket by inheritance.
    #[serde(default, skip_serializing_if = "is_false")]
    pub scope_conflict: bool,
    /// Explicit workdir evidence exists but does not resolve and is not the
    /// session baseline — durable "unknown scope" state: the frame must never
    /// inherit a project bucket.
    #[serde(default, skip_serializing_if = "is_false")]
    pub scope_unattributed: bool,
    /// Explicit tool-call workdirs the entry's turn window recorded (see
    /// `Segment::scope_workdirs`), plus the window's recorded cwd whenever
    /// the scope verdict took it out of `cwd` (a re-scope serves the
    /// resolved root, a conflict serves nothing). Read by the `.aicxignore`
    /// filter before anything is written, so a checkout the operator denied
    /// is judged even when it is not, or is no longer, the entry's `cwd`.
    /// Never serialized: the paths are filter input, not output, and a
    /// stored entry has already been filtered.
    #[serde(skip)]
    pub scope_workdirs: Vec<String>,
    /// Structural subagent provenance of the session (e.g. `subagent:guardian`)
    /// when known from the catalog; harness-wrapper classification keys on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_line_span: Option<(u64, u64)>,
    /// Absent on legacy rows and frames with no source locator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utterance_provenance: Option<Box<UtteranceProvenance>>,
}

impl TimelineEntry {
    /// Attach provenance from a parsed source frame, never from display roles
    /// alone. The same constructor serves native and bounded projections.
    pub fn attach_native_provenance(
        &mut self,
        event_time: Option<DateTime<Utc>>,
        source_block: Option<u64>,
        source_part: u32,
        provider_event_id: Option<String>,
    ) {
        use crate::engine::{FrameClass, HumanChannel};
        let Some(source_span) = self.source_line_span else {
            return;
        };
        let (author, transport) = match self.frame_class.as_ref() {
            Some(FrameClass::Human { channel } | FrameClass::EchoSeal { channel, .. }) => (
                UtteranceAuthor::HumanOperator,
                match channel {
                    HumanChannel::Direct => UtteranceTransport::NativeMessage,
                    HumanChannel::Queue => UtteranceTransport::NativeQueue,
                    HumanChannel::EchoBus => UtteranceTransport::NativeEcho,
                },
            ),
            Some(FrameClass::AssistantFinal) => (
                UtteranceAuthor::Assistant,
                UtteranceTransport::NativeMessage,
            ),
            Some(_) => (
                UtteranceAuthor::SystemOrTool,
                UtteranceTransport::NativeControl,
            ),
            None => match self.frame_kind {
                Some(FrameKind::ToolCall | FrameKind::SystemNote | FrameKind::InternalThought) => (
                    UtteranceAuthor::SystemOrTool,
                    UtteranceTransport::NativeControl,
                ),
                _ => (UtteranceAuthor::Unknown, UtteranceTransport::Unknown),
            },
        };
        let mut receipt = UtteranceProvenance {
            event_key: String::new(),
            author,
            author_basis: if author == UtteranceAuthor::Unknown {
                AuthorBasis::Unknown
            } else {
                AuthorBasis::ProviderFrame
            },
            verified_person: None,
            transport,
            origin: MessageOrigin::Unstated,
            event_time,
            time_basis: if event_time.is_some() {
                EventTimeBasis::ProviderRecord
            } else {
                EventTimeBasis::Unknown
            },
            scope_basis: if self.scope_conflict || self.scope_unattributed || self.cwd.is_none() {
                UtteranceScopeBasis::Unknown
            } else {
                UtteranceScopeBasis::ProviderWorkdir
            },
            source_span,
            source_block,
            source_part,
            classification_safe: true,
            provider_event_id,
            delivery_time: None,
            native_delivery: None,
            acoustically_certified: None,
        };
        receipt.rebase_native(&self.agent, &self.session_id, source_span, source_block);
        self.utterance_provenance = Some(Box::new(receipt));
    }
}

/// Denoised conversation message — the canonical projection of a TimelineEntry
/// containing only user/assistant messages with repo-centric identity.
///
/// This is the primary unit for "recover the conversation" workflows.
/// Tool calls, tool results, reasoning/thoughts, system noise, and artifact
/// payloads are excluded. Artifact paths may appear as references only.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConversationMessage {
    pub timestamp: DateTime<Utc>,
    pub agent: String,
    pub session_id: String,
    /// Only "user" or "assistant" — reasoning and system roles are excluded.
    pub role: String,
    /// Raw, untrimmed, untruncated message body.
    pub message: String,
    /// Canonical project/repo identity (derived from cwd + project filter).
    pub repo_project: String,
    /// Secondary provenance: source working directory path.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    /// Git branch at time of message (when available).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Neutral descriptive metadata for JSON consumers.
    #[serde(default)]
    pub message_kind: MessageKind,
    /// Present only when `message_kind` is `collapse_stub`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_stub_kind: Option<CollapseStubKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub utterance_provenance: Option<Box<UtteranceProvenance>>,
}

/// Configuration for extraction.
#[derive(Debug, Clone)]
pub struct ExtractionConfig {
    pub project_filter: Vec<String>,
    pub cutoff: DateTime<Utc>,
    pub include_assistant: bool,
    pub watermark: Option<DateTime<Utc>>,
}

/// Info about an available source directory/file.
#[derive(Debug, Clone, Serialize)]
pub struct SourceInfo {
    pub agent: String,
    pub path: PathBuf,
    pub sessions: usize,
    pub size_bytes: u64,
    pub protected_by_git: bool,
    pub protection_backend: String,
    pub protection_root: Option<PathBuf>,
    pub git_remote_count: usize,
    pub git_remotes: Vec<String>,
    pub protection_warning: Option<String>,
}

/// Explicit trust tier for a repo identity signal.
///
/// Not all evidence for "which repo is this?" is equal. A git remote URL
/// is canonical truth; a directory layout is a strong hint; a hex hash is
/// opaque noise. This enum makes the distinction machine-readable so the
/// store can decide whether to assert identity or route to fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum SourceTier {
    /// Git remote URL or explicit GitHub/GitLab link in message text.
    /// The strongest signal — the repo literally named itself.
    Primary,
    /// Local git repo discovered on disk (via `.git/` traversal + known layout),
    /// or a projectHash resolved through a trustworthy local mapping file.
    Secondary,
    /// Known directory layout (e.g. `~/hosted/<org>/<repo>`) without a `.git/`
    /// directory or remote confirmation. Plausible but not proven.
    Fallback,
    /// Hex hash, opaque identifier, or source that is explicitly not a
    /// conversation (e.g. `.pb` protobuf, step-output). Must never assert
    /// repo identity on its own.
    Opaque,
}

impl SourceTier {
    /// Whether this tier is strong enough to assert repo identity for
    /// canonical store placement (under `store/<org>/<repo>/`).
    pub fn is_assertable(self) -> bool {
        matches!(self, Self::Primary | Self::Secondary)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoIdentity {
    pub organization: String,
    pub repository: String,
}

impl RepoIdentity {
    pub fn slug(&self) -> String {
        format!("{}/{}", self.organization, self.repository)
    }
}

#[derive(Debug, Clone)]
pub struct SemanticSegment {
    pub repo: Option<RepoIdentity>,
    /// The trust tier of the strongest signal that produced `repo`.
    /// `None` when `repo` is `None`.
    pub source_tier: Option<SourceTier>,
    pub kind: Kind,
    pub agent: String,
    pub session_id: String,
    pub entries: Vec<TimelineEntry>,
}

impl SemanticSegment {
    pub fn project_label(&self) -> String {
        self.repo
            .as_ref()
            .map(RepoIdentity::slug)
            .unwrap_or_else(|| "non-repository-contexts".to_string())
    }

    /// Whether the repo identity is strong enough for canonical store placement.
    /// Returns `false` for `None` repo or Fallback/Opaque tiers.
    pub fn has_assertable_identity(&self) -> bool {
        self.source_tier.is_some_and(SourceTier::is_assertable)
    }
}
