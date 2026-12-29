//! Claude Code project-session adapter for the deterministic parser kernel.
//!
//! Source truth: one `~/.claude/projects/<encoded-cwd>/<uuid>.jsonl` file,
//! JSONL-framed. Every physical line terminates as exactly one
//! `consumed(kind)` XOR `skipped(reason)`; recognized `message.content[]`
//! blocks of assistant/user rows become logical raw units per the frozen
//! taxonomy (`tests/parser_oracle/raw_unit_taxonomy.toml`).
//!
//! Explicit non-session contract: `~/.claude/history.jsonl` rows
//! (`display`/`pastedContents`, no `type`, no `sessionId`) are NOT a Claude
//! session. This adapter never conflates them: rows without a recognized
//! `type` are skipped as unknown payloads, and a source in which no parsed
//! row carries a `sessionId` terminates as a fatal parse (donor rule:
//! "no sessionId found — not a Claude session"). History import, if it is
//! ever revived, is a separate non-session importer behind the locator
//! boundary — never this adapter.
//!
//! Divergences from the donor (`tb_core/claude_jsonl.py`), each deliberate:
//! - Donor truncates skill-invocation payloads to a 200-char preview; the
//!   kernel keeps full turn text (previews are projection-layer, and literal
//!   operator content is never dropped by the parser).
//! - Donor consumes Cowork/desktop `rate_limit_event`/`result` rows; the
//!   frozen normative taxonomy does not declare them for the session adapter, so
//!   they terminate as skipped(unknown_payload_type) with a typed warning.
//! - Donor does not model usage; `message.usage` becomes typed `UsageEvent`s
//!   with delta semantics per the parser contract §4 normative extension.
//! - Donor drops `queue-operation` bodies; the kernel keeps the record's
//!   `metadata_record` consumption AND hands `enqueue` text to the frame classifier as a
//!   `queue_operation` frame (classified `EchoSeal{channel: Queue}`, sealed
//!   with the enqueue timestamp). Operator messages typed while a turn is
//!   running exist in the JSONL only as that record — they never become a
//!   `type:"user"` row unless the harness delivers them after the turn ends —
//!   so dropping the body is a silent loss of literal operator input.
//!
//! Frame classifier contract: this adapter never decides what is human speech.
//! Every conversational payload (user/assistant/system text, queued text,
//! harness injections) is normalized into an `engine::frames::TransportFrame`
//! and classified by `engine::frames::classify`; the resulting `turn_kind`
//! and seal are what `push_turn` records. Transport idioms (which tags are
//! injections) live as data in `engine::frames_rules` under `# claude`.
//! Tool-use / tool-result / thinking blocks are not speech and stay on the
//! direct tool lane. One exception carries a class: a `tool_use` with a
//! verbatim `input.command` is the agent's shell action, classified by the
//! frame classifier as `ShellAction { executor: Agent }`; its `tool_result` (a separate
//! row) is joined into that class by `tool_use` id and stays on the lane as
//! the class-less result twin.

use super::{AdapterError, AgentAdapter, ClassifiedDisposition, ClassifiedUnit, RawUnitLevel};
use crate::engine::frames::{
    self, FrameClass, TransportFrame, TransportKind, TransportPayload, TransportRole,
};
use crate::engine::frames_rules::rules_for;
use crate::engine::{
    AgentKind, BoundaryFlags, ConsumedUnit, ContextEpochRef, CounterSemantics, CoverageReport,
    CoverageWarning, Known, MessageOrigin, ParseStatus, Provenance, ProviderConversationRef,
    RawUnit, RawUnitRef, ReportedCost, ScopeStatus, Segment, SessionModel, SkillInvocation,
    SkippedReason, SkippedUnit, SourceFraming, SourceHandle, SourceRead, TokenComponents,
    ToolEvent, ToolEventKind, Turn, TurnKind, TurnRange, TurnRole, UnitBoundary, UnvalidatedParse,
    UsageEvent, VisibleCompleteness, WarningKind, evidence_event_id_from_hash, ordinal_locator,
    sha256_hex,
};
use crate::skill_collapse::detect_skill_marker;
use chrono::{DateTime, FixedOffset, TimeDelta};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};

pub const CLAUDE_ADAPTER_VERSION: &str = "claude-adapter-v5";

/// A bounded physical delivery window, also respected by the source reader
/// when cutting large Claude sessions into parser batches.
pub const QUEUE_WINDOW_ROWS: u64 = 64;
const QUEUE_DELIVERY_GAP: TimeDelta = TimeDelta::seconds(30);

/// Inject tag for the `isCompactSummary` row (see `emit_compaction_summary`).
const COMPACTION_SUMMARY_TAG: &str = "compact_summary";

/// Anthropic usage provider token for typed `UsageEvent`s.
const USAGE_PROVIDER: &str = "anthropic";

/// Locally synthesized turns (interrupts, API-error placeholders) carry this
/// model marker; it is not real provenance.
const SYNTHETIC_MODEL: &str = "<synthetic>";

/// Recognized non-conversational record types, consumed as `metadata_record`
/// (frozen taxonomy list — recognized means consumed, never skipped).
const METADATA_TYPES: [&str; 10] = [
    "summary",
    "attachment",
    "file-history-snapshot",
    // Younger sibling of the snapshot: the harness moved file-history tracking
    // from whole snapshots to per-message deltas. Pure rewind/backup
    // bookkeeping (backup descriptor, message ids, tracking path) — no
    // conversation content. Recognizing it stops a modern session from
    // degrading its own parse status with harness noise.
    "file-history-delta",
    "pr-link",
    "queue-operation",
    "ai-title",
    "mode",
    "permission-mode",
    "last-prompt",
];

/// Metadata record the harness writes when the operator submits a message
/// while a turn is still running.
const QUEUE_OPERATION_TYPE: &str = "queue-operation";

/// Queue operation carrying the operator's literal text. `remove`, `dequeue`
/// and `popAll` are bookkeeping over text that was already enqueued.
const QUEUE_ENQUEUE_OPERATION: &str = "enqueue";

#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeAdapter;

impl super::sealed::Sealed for ClaudeAdapter {}

impl AgentAdapter for ClaudeAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn adapter_version(&self) -> &'static str {
        CLAUDE_ADAPTER_VERSION
    }

    fn classify(
        &self,
        source: &SourceHandle,
        read: &SourceRead,
    ) -> Result<Vec<ClassifiedUnit>, AdapterError> {
        Ok(analyze(source, read)?.classified)
    }

    fn assemble(
        &self,
        source: &SourceHandle,
        read: &SourceRead,
        classified: Vec<ClassifiedUnit>,
    ) -> Result<UnvalidatedParse, AdapterError> {
        let analysis = analyze(source, read)?;
        if analysis.classified != classified {
            return Err(AdapterError::new(
                "assemble",
                "classified units drifted between classify and assemble",
            ));
        }
        Ok(analysis.into_parse(source, read))
    }
}

// ---------------------------------------------------------------------------
// Deterministic single-pass analysis
// ---------------------------------------------------------------------------

struct Analysis {
    classified: Vec<ClassifiedUnit>,
    consumed: Vec<ConsumedUnit>,
    skipped: Vec<SkippedUnit>,
    warnings: Vec<CoverageWarning>,
    turns: Vec<Turn>,
    provider_event_ids: BTreeMap<u64, String>,
    message_origins: BTreeMap<u64, MessageOrigin>,
    queue_delivery_times: BTreeMap<u64, String>,
    tool_events: Vec<ToolEvent>,
    usage_events: Vec<UsageEvent>,
    skill_invocations: Vec<SkillInvocation>,
    segments: Vec<SegmentDraft>,
    session_id_seen: bool,
    /// `sessionId` as the rows write it (provider identity). The
    /// store id stays the resolver's; this is what the file says about
    /// itself.
    row_session_id: Option<String>,
    /// `agentId` when the rows belong to a sub-agent lane.
    row_agent_id: Option<String>,
    /// Compaction boundaries (`isCompactSummary` rows), in order.
    context_epochs: Vec<ContextEpochRef>,
    model: Known<String>,
    cli_version: Known<String>,
    first_cwd: Known<String>,
    first_branch: Known<String>,
    started_at: Known<String>,
    ended_at: Known<String>,
    opaque_reasoning_present: bool,
    unsupported_visible_event: bool,
    malformed_tail_present: bool,
    visible_event_lost: bool,
}

struct SegmentDraft {
    cwd: Known<String>,
    branch: Known<String>,
    first_turn: Option<u64>,
    last_turn: u64,
    started_at: Known<String>,
    ended_at: Known<String>,
    /// Every distinct `gitBranch` observed while this draft was open.
    /// Branch drift without a cwd change does not split the segment; it
    /// marks it `ScopeStatus::MixedCandidate`.
    branches_seen: Vec<String>,
}

struct Ctx<'a> {
    agent: AgentKind,
    session_id: &'a str,
    next_logical_ordinal: u64,
    tool_names: BTreeMap<String, String>,
    /// `tool_use` id -> turn of a command-bearing call still waiting for its
    /// `tool_result`. The two halves are separate rows; see `pair_shell_result`.
    shell_calls: BTreeMap<String, u64>,
    queue: VecDeque<QueuedTurn>,
    queue_session: Option<String>,
    queue_agent: Option<String>,
}

struct QueuedTurn {
    turn_idx: u64,
    ordinal: u64,
    submitted_at: DateTime<FixedOffset>,
    drained_at: Option<DateTime<FixedOffset>>,
}

fn analyze(source: &SourceHandle, read: &SourceRead) -> Result<Analysis, AdapterError> {
    if source.artifacts().len() != 1 {
        return Err(AdapterError::new(
            "classify",
            "a Claude session is exactly one JSONL artifact; multi-artifact grouping is locator-owned",
        ));
    }
    if source.artifacts()[0].framing() != SourceFraming::JsonLines {
        return Err(AdapterError::new(
            "classify",
            "claude session artifacts must use json_lines framing",
        ));
    }

    let session_id = source
        .logical_session_id()
        .unwrap_or_else(|| source.source_id());
    let mut ctx = Ctx {
        agent: source.agent(),
        session_id,
        next_logical_ordinal: read.units.len() as u64 + 1,
        tool_names: BTreeMap::new(),
        shell_calls: BTreeMap::new(),
        queue: VecDeque::new(),
        queue_session: None,
        queue_agent: None,
    };
    let mut analysis = Analysis {
        classified: Vec::new(),
        consumed: Vec::new(),
        skipped: Vec::new(),
        warnings: Vec::new(),
        turns: Vec::new(),
        provider_event_ids: BTreeMap::new(),
        message_origins: BTreeMap::new(),
        queue_delivery_times: BTreeMap::new(),
        tool_events: Vec::new(),
        usage_events: Vec::new(),
        skill_invocations: Vec::new(),
        segments: Vec::new(),
        session_id_seen: false,
        row_session_id: None,
        row_agent_id: None,
        context_epochs: Vec::new(),
        model: Known::unknown(),
        cli_version: Known::unknown(),
        first_cwd: Known::unknown(),
        first_branch: Known::unknown(),
        started_at: Known::unknown(),
        ended_at: Known::unknown(),
        opaque_reasoning_present: false,
        unsupported_visible_event: false,
        malformed_tail_present: false,
        visible_event_lost: false,
    };
    analysis.segments.push(SegmentDraft {
        cwd: Known::unknown(),
        branch: Known::unknown(),
        first_turn: None,
        last_turn: 0,
        started_at: Known::unknown(),
        ended_at: Known::unknown(),
        branches_seen: Vec::new(),
    });

    // Logical units must come after every physical ordinal, so the walk
    // buffers logical classifications and appends them after the physical run.
    let mut logical: Vec<ClassifiedUnit> = Vec::new();
    for raw in &read.units {
        walk_physical_unit(raw, &mut ctx, &mut analysis, &mut logical)?;
    }
    analysis.classified.extend(logical);
    Ok(analysis)
}

fn walk_physical_unit(
    raw: &RawUnit,
    ctx: &mut Ctx<'_>,
    analysis: &mut Analysis,
    logical: &mut Vec<ClassifiedUnit>,
) -> Result<(), AdapterError> {
    while ctx
        .queue
        .front()
        .is_some_and(|entry| raw.physical_ordinal - entry.ordinal > QUEUE_WINDOW_ROWS)
    {
        ctx.queue.pop_front();
    }
    if raw.boundary == UnitBoundary::Oversized {
        ctx.queue.clear();
        // The bounded bytes are a prefix; content is lost for parsing.
        analysis.visible_event_lost = true;
        warn(analysis, WarningKind::OversizedUnit, raw.coverage_ordinal);
        return skip_physical(
            raw,
            "oversized",
            SkippedReason::Oversized,
            true,
            ctx,
            analysis,
        );
    }

    let text = std::str::from_utf8(&raw.bytes).ok();
    let parsed = text.and_then(|value| serde_json::from_str::<Value>(value).ok());
    let is_blank = text.is_some_and(|value| value.trim().is_empty());
    let unterminated = raw.boundary == UnitBoundary::UnterminatedTail;

    let Some(value) = parsed else {
        if is_blank {
            // A blank line carries no visible event; it is an unknown payload,
            // not a loss.
            warn(
                analysis,
                WarningKind::UnknownPayloadType,
                raw.coverage_ordinal,
            );
            return skip_physical(
                raw,
                "unknown",
                SkippedReason::UnknownPayloadType,
                false,
                ctx,
                analysis,
            );
        }
        ctx.queue.clear();
        // Malformed JSON is concrete visible loss; at an unterminated tail it
        // is the truncated-write signature.
        if unterminated {
            analysis.malformed_tail_present = true;
        } else {
            analysis.visible_event_lost = true;
        }
        warn(analysis, WarningKind::MalformedUnit, raw.coverage_ordinal);
        return skip_physical(
            raw,
            "malformed",
            SkippedReason::Malformed,
            true,
            ctx,
            analysis,
        );
    };

    if unterminated {
        // Parsed cleanly despite the missing terminator: preserved, flagged.
        warn(
            analysis,
            WarningKind::UnterminatedTail,
            raw.coverage_ordinal,
        );
    }

    let Some(object) = value.as_object() else {
        ctx.queue.clear();
        analysis.unsupported_visible_event = true;
        warn(
            analysis,
            WarningKind::UnknownPayloadType,
            raw.coverage_ordinal,
        );
        return skip_physical(
            raw,
            "unknown",
            SkippedReason::UnknownPayloadType,
            true,
            ctx,
            analysis,
        );
    };

    if let Some(session_id) =
        string_field(object, "sessionId").or_else(|| string_field(object, "session_id"))
    {
        if ctx.queue_session.as_deref() != Some(session_id) {
            ctx.queue.clear();
            ctx.queue_session = Some(session_id.to_owned());
        }
        analysis.session_id_seen = true;
        if analysis.row_session_id.is_none() {
            analysis.row_session_id = Some(session_id.to_owned());
        }
    }
    if let Some(agent_id) = string_field(object, "agentId") {
        if ctx.queue_agent.as_deref() != Some(agent_id) {
            ctx.queue.clear();
            ctx.queue_agent = Some(agent_id.to_owned());
        }
        analysis
            .row_agent_id
            .get_or_insert_with(|| agent_id.to_owned());
    }
    if analysis.cli_version == Known::unknown()
        && let Some(version) = string_field(object, "version")
    {
        analysis.cli_version = Known::value(version.to_owned());
    }
    if analysis.first_cwd == Known::unknown()
        && let Some(cwd) = string_field(object, "cwd")
    {
        analysis.first_cwd = Known::value(cwd.to_owned());
    }
    if analysis.first_branch == Known::unknown()
        && let Some(branch) = string_field(object, "gitBranch")
    {
        analysis.first_branch = Known::value(branch.to_owned());
    }
    let timestamp = known_timestamp(string_field(object, "timestamp"));
    if let Known::Value(ts) = &timestamp {
        if analysis.started_at == Known::unknown() {
            analysis.started_at = Known::value(ts.clone());
        }
        analysis.ended_at = Known::value(ts.clone());
    }

    let top_type = string_field(object, "type").unwrap_or_default();
    if matches!(top_type, "user" | "assistant" | QUEUE_OPERATION_TYPE)
        && let Some(id) = string_field(object, "uuid").filter(|id| !id.is_empty())
    {
        analysis
            .provider_event_ids
            .insert(raw.physical_ordinal, sha256_hex(id.as_bytes()));
    }
    if top_type == "user"
        && let Some(origin) = message_origin(object)
    {
        analysis
            .message_origins
            .insert(raw.physical_ordinal, origin);
    }
    match top_type {
        "user" | "assistant" => {
            consume_physical(raw, top_type, ctx, analysis)?;
            let segment_count = analysis.segments.len();
            maybe_split_segment(object, analysis);
            if segment_count != analysis.segments.len()
                || object.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
                || (object.get("isSidechain").and_then(Value::as_bool) == Some(true)
                    && ctx.queue_agent.is_none())
            {
                ctx.queue.clear();
            } else if top_type == "user"
                && !ctx.queue.is_empty()
                && join_queue_delivery(raw, object, &timestamp, ctx, analysis)?
            {
                return Ok(());
            }
            let first_turn = analysis.turns.len();
            walk_conversational_row(raw, object, top_type, &timestamp, ctx, analysis, logical)?;
            if top_type == "user"
                && analysis.turns[first_turn..]
                    .iter()
                    .any(is_direct_human_turn)
            {
                // A new human turn closes the old delivery window. Tool
                // results and harness injections do not open human turns.
                ctx.queue.clear();
            }
        }
        "system" => {
            // Consumed as session context metadata, never a chat turn.
            consume_physical(raw, "system", ctx, analysis)?;
            backfill_segment(object, analysis);
            if string_field(object, "subtype") == Some("compact_boundary") {
                ctx.queue.clear();
            }
        }
        kind if METADATA_TYPES.contains(&kind) => {
            consume_physical(raw, "metadata_record", ctx, analysis)?;
            backfill_segment(object, analysis);
            if kind == QUEUE_OPERATION_TYPE {
                walk_queue_operation(raw, object, &timestamp, ctx, analysis)?;
            }
        }
        _ => {
            ctx.queue.clear();
            analysis.unsupported_visible_event = true;
            warn(
                analysis,
                WarningKind::UnknownPayloadType,
                raw.coverage_ordinal,
            );
            skip_physical(
                raw,
                "unknown",
                SkippedReason::UnknownPayloadType,
                true,
                ctx,
                analysis,
            )?;
        }
    }
    Ok(())
}

/// What the row itself says about who entered it. Older rows say nothing.
fn message_origin(object: &Map<String, Value>) -> Option<MessageOrigin> {
    let flag = |key| object.get(key).and_then(Value::as_bool) == Some(true);
    let sender = object
        .get("origin")
        .and_then(|origin| origin.get("kind"))
        .and_then(Value::as_str);
    let prompt = string_field(object, "promptSource");
    if sender.is_some_and(|kind| kind != "human") || prompt == Some("system") {
        Some(MessageOrigin::Program)
    } else if flag("isMeta")
        || flag("isSidechain")
        || string_field(object, "entrypoint").is_some_and(|entry| entry.starts_with("sdk"))
    {
        Some(MessageOrigin::Unattended)
    } else if sender.is_some() || prompt.is_some() {
        Some(MessageOrigin::Person)
    } else {
        None
    }
}

fn walk_conversational_row(
    raw: &RawUnit,
    object: &serde_json::Map<String, Value>,
    top_type: &str,
    timestamp: &Known<String>,
    ctx: &mut Ctx<'_>,
    analysis: &mut Analysis,
    logical: &mut Vec<ClassifiedUnit>,
) -> Result<(), AdapterError> {
    let physical_ref = physical_evidence(raw, top_type, ctx)?;
    let Some(message) = object.get("message").and_then(Value::as_object) else {
        if object.get("message").is_some() {
            analysis.unsupported_visible_event = true;
            warn(
                analysis,
                WarningKind::UnknownPayloadType,
                raw.coverage_ordinal,
            );
        }
        return Ok(());
    };

    if top_type == "assistant" {
        if analysis.model == Known::unknown()
            && let Some(model) = string_field(message, "model")
            && model != SYNTHETIC_MODEL
        {
            analysis.model = Known::value(model.to_owned());
        }
        emit_usage_event(object, message, timestamp, &physical_ref, analysis);
    }

    // Compaction boundary (`isCompactSummary` + `compactMetadata`): the row
    // that follows is the summary that replaced earlier context. Recorded
    // as a context epoch of THIS conversation — never a second source.
    let compaction_summary = object.get("isCompactSummary").and_then(Value::as_bool) == Some(true);
    if compaction_summary {
        let trigger = object
            .get("compactMetadata")
            .and_then(Value::as_object)
            .and_then(|meta| string_field(meta, "trigger"))
            .map_or_else(Known::unknown, |value| Known::value(value.to_owned()));
        analysis.context_epochs.push(ContextEpochRef {
            compaction_index: analysis.context_epochs.len() as u32,
            summary_provenance: physical_ref.evidence_event_id.clone(),
            replacement_refs: Vec::new(),
            trigger,
            first_turn_after: Some(analysis.turns.len() as u64),
        });
    }

    let role = string_field(message, "role").unwrap_or(top_type);
    // The summary rides the user lane, but the model that compacted the
    // context wrote it: it retells what the operator asked in the agent's
    // words. As human speech it surfaced in `aicx intents` as fresh
    // decisions and intents stamped with the compaction time.
    if compaction_summary && top_type == "user" {
        match message.get("content") {
            Some(Value::String(text)) => {
                emit_compaction_summary(text, timestamp, vec![physical_ref], analysis);
                return Ok(());
            }
            Some(Value::Array(blocks)) => {
                for (index, block) in blocks.iter().enumerate() {
                    let text_block = block
                        .as_object()
                        .filter(|object| string_field(object, "type") == Some("text"))
                        .and_then(|object| string_field(object, "text"));
                    if let Some(text) = text_block {
                        emit_compaction_summary(
                            text,
                            timestamp,
                            vec![physical_ref.clone()],
                            analysis,
                        );
                    } else {
                        walk_content_block(
                            raw,
                            &physical_ref,
                            top_type,
                            role,
                            index,
                            block,
                            timestamp,
                            ctx,
                            analysis,
                            logical,
                        )?;
                    }
                }
                return Ok(());
            }
            _ => {}
        }
    }
    match message.get("content") {
        None => Ok(()),
        Some(Value::String(text)) => {
            emit_text_turn(role, text, timestamp, vec![physical_ref], analysis);
            Ok(())
        }
        Some(Value::Array(blocks)) => {
            for (index, block) in blocks.iter().enumerate() {
                walk_content_block(
                    raw,
                    &physical_ref,
                    top_type,
                    role,
                    index,
                    block,
                    timestamp,
                    ctx,
                    analysis,
                    logical,
                )?;
            }
            Ok(())
        }
        Some(_) => {
            analysis.unsupported_visible_event = true;
            warn(
                analysis,
                WarningKind::UnknownPayloadType,
                raw.coverage_ordinal,
            );
            Ok(())
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn walk_content_block(
    raw: &RawUnit,
    physical_ref: &RawUnitRef,
    top_type: &str,
    role: &str,
    block_index: usize,
    block: &Value,
    timestamp: &Known<String>,
    ctx: &mut Ctx<'_>,
    analysis: &mut Analysis,
    logical: &mut Vec<ClassifiedUnit>,
) -> Result<(), AdapterError> {
    // Bare string elements are the donor's synthetic text blocks: turn truth
    // lives in the physical line, no separate logical unit exists.
    if let Value::String(text) = block {
        emit_text_turn(role, text, timestamp, vec![physical_ref.clone()], analysis);
        return Ok(());
    }
    let Some(object) = block.as_object() else {
        analysis.unsupported_visible_event = true;
        warn(
            analysis,
            WarningKind::UnknownPayloadType,
            raw.coverage_ordinal,
        );
        return Ok(());
    };
    let block_type = string_field(object, "type").unwrap_or_default();

    match (top_type, block_type) {
        ("user", "text") => {
            // Frozen taxonomy declares text_block only under assistant rows;
            // user text is physical-line truth without a logical unit.
            if let Some(text) = string_field(object, "text") {
                emit_text_turn(role, text, timestamp, vec![physical_ref.clone()], analysis);
            } else {
                analysis.unsupported_visible_event = true;
                warn(
                    analysis,
                    WarningKind::UnknownPayloadType,
                    raw.coverage_ordinal,
                );
            }
            Ok(())
        }
        ("assistant", "text") => {
            let evidence = consume_logical(
                raw,
                block,
                block_index,
                "text_block",
                ctx,
                logical,
                analysis,
            )?;
            if let Some(text) = string_field(object, "text") {
                emit_text_turn(
                    role,
                    text,
                    timestamp,
                    vec![physical_ref.clone(), evidence],
                    analysis,
                );
            } else {
                analysis.unsupported_visible_event = true;
                warn(
                    analysis,
                    WarningKind::UnknownPayloadType,
                    raw.coverage_ordinal,
                );
            }
            Ok(())
        }
        ("assistant", "thinking") => {
            let evidence = consume_logical(
                raw,
                block,
                block_index,
                "thinking_block",
                ctx,
                logical,
                analysis,
            )?;
            // `thinking` present as a string is a KNOWN block, whether or not
            // it carries a body. Only a missing or non-string field is an
            // unrecognized shape.
            match object.get("thinking").and_then(Value::as_str) {
                Some(text) if !text.trim().is_empty() => {
                    push_turn(
                        TurnRole::Assistant,
                        TurnKind::InternalThought,
                        text.trim(),
                        timestamp,
                        Known::unknown(),
                        vec![physical_ref.clone(), evidence],
                        None,
                        analysis,
                    );
                }
                // A signature-only block contains no visible reasoning. Consume
                // it as an empty text block so the unsupported-event flag stays
                // reserved for payloads the parser cannot interpret.
                Some(_) => {}
                None => {
                    analysis.unsupported_visible_event = true;
                    warn(
                        analysis,
                        WarningKind::UnknownPayloadType,
                        raw.coverage_ordinal,
                    );
                }
            }
            Ok(())
        }
        ("assistant", "tool_use") => {
            let evidence = consume_logical(
                raw,
                block,
                block_index,
                "tool_use_block",
                ctx,
                logical,
                analysis,
            )?;
            let name = string_field(object, "name").unwrap_or_default();
            let call_id = string_field(object, "id").unwrap_or_default();
            if !name.is_empty() && !call_id.is_empty() {
                ctx.tool_names.insert(call_id.to_owned(), name.to_owned());
            }
            // Verbatim `input.command` (Bash and shell-shaped tools) is
            // raw-source truth: surfacing it as the turn body lets the
            // shell-action projection render `$ cmd [N lines, sha256:…]`
            // instead of an empty `$ `. Other tools keep an empty body —
            // a synthesized summary would be heuristic, and heuristics
            // never enter the kernel (parser contract §1.1).
            //
            // The same command makes the turn the agent's shell action: a
            // `tool_use` block is the agent's own invocation, so the frame classifier
            // classifies it from `AgentToolCall` and `--agent-commands` can
            // prove the executor. Its result is joined by `tool_use` id when
            // the `tool_result` row arrives (`pair_shell_result`).
            let input = object.get("input").unwrap_or(&Value::Null);
            let command = input
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or_default();
            let shell_class = (!command.is_empty())
                .then(|| agent_shell_class(command, String::new(), timestamp, &evidence))
                .flatten();
            let awaits_result = shell_class.is_some();
            let turn_idx = push_turn(
                TurnRole::Assistant,
                TurnKind::ToolCall,
                command,
                timestamp,
                known_nonempty(name),
                vec![physical_ref.clone(), evidence.clone()],
                shell_class,
                analysis,
            );
            if awaits_result && !call_id.is_empty() {
                ctx.shell_calls.insert(call_id.to_owned(), turn_idx);
            }
            let payload = canonical_json(input);
            analysis.tool_events.push(ToolEvent {
                kind: ToolEventKind::Call,
                turn_idx,
                tool_name: nonempty_or(name, "unknown_tool"),
                correlation_id: known_nonempty(call_id),
                payload_hash: sha256_hex(&payload),
                payload_bytes: payload.len() as u64,
                raw_unit_refs: vec![physical_ref.clone(), evidence],
            });
            Ok(())
        }
        ("user", "tool_result") => {
            let evidence = consume_logical(
                raw,
                block,
                block_index,
                "tool_result_block",
                ctx,
                logical,
                analysis,
            )?;
            let correlation = string_field(object, "tool_use_id").unwrap_or_default();
            let tool_name = ctx.tool_names.get(correlation).cloned();
            let text = tool_result_text(object.get("content"));
            if let Some(call_idx) = ctx.shell_calls.remove(correlation) {
                pair_shell_result(analysis, call_idx, &text, timestamp, &evidence);
            }
            let turn_idx = push_turn(
                TurnRole::Tool,
                TurnKind::ToolResult,
                &text,
                timestamp,
                known_nonempty(tool_name.as_deref().unwrap_or_default()),
                vec![physical_ref.clone(), evidence.clone()],
                None,
                analysis,
            );
            let payload = canonical_json(object.get("content").unwrap_or(&Value::Null));
            analysis.tool_events.push(ToolEvent {
                kind: ToolEventKind::Result,
                turn_idx,
                tool_name: nonempty_or(tool_name.as_deref().unwrap_or_default(), "unknown_tool"),
                correlation_id: known_nonempty(correlation),
                payload_hash: sha256_hex(&payload),
                payload_bytes: payload.len() as u64,
                raw_unit_refs: vec![physical_ref.clone(), evidence],
            });
            Ok(())
        }
        (_, "redacted_thinking") => {
            // Known opaque reasoning: never parsed, never a loss by itself.
            analysis.opaque_reasoning_present = true;
            warn(analysis, WarningKind::OpaqueReasoning, raw.coverage_ordinal);
            skip_logical(
                raw,
                block,
                block_index,
                "redacted_thinking",
                SkippedReason::EncryptedOpaque,
                false,
                ctx,
                logical,
                analysis,
            )
        }
        _ => {
            // Unknown or misplaced block shape: preserved as data, flagged,
            // never silently dropped (donor spec §7 discipline).
            analysis.unsupported_visible_event = true;
            warn(
                analysis,
                WarningKind::UnknownPayloadType,
                raw.coverage_ordinal,
            );
            skip_logical(
                raw,
                block,
                block_index,
                "unknown",
                SkippedReason::UnknownPayloadType,
                true,
                ctx,
                logical,
                analysis,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Turn / segment / skill assembly
// ---------------------------------------------------------------------------

/// Transport role of a Claude row/block, as written by the harness.
fn transport_role(role: &str) -> TransportRole {
    match role {
        "user" => TransportRole::User,
        "system" => TransportRole::System,
        _ => TransportRole::Assistant,
    }
}

/// Recognize a harness injection at the head of an operator-lane payload.
///
/// Pure transport-shape recognition: the tag list is data owned by
/// `engine::frames_rules` (`# claude` block); what an injection *means* is
/// the frame classifier's decision. A payload is an injection only when it opens with
/// `<tag>` or `<tag ` — a mention later in prose is content.
fn inject_tag(text: &str) -> Option<&'static str> {
    rules_for(AgentKind::Claude)
        .inject_tags
        .iter()
        .map(|rule| rule.tag)
        .find(|tag| {
            text.strip_prefix('<')
                .and_then(|rest| rest.strip_prefix(tag))
                .is_some_and(|rest| rest.starts_with('>') || rest.starts_with(char::is_whitespace))
        })
}

/// Build the transport frame for one text payload. `None` means no frame:
/// an empty payload is not an event on any lane.
fn text_frame(
    transport_kind: TransportKind,
    role: &str,
    text: &str,
    timestamp: &Known<String>,
    evidence: &RawUnitRef,
) -> Option<TransportFrame> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    // A leading indent of four columns opens a code block. Dropping it would
    // turn quoted code into the speaker's own prose.
    let first_line = text.trim_start_matches(['\n', '\r']);
    let content = if first_line.starts_with("    ") || first_line.starts_with('\t') {
        first_line.trim_end()
    } else {
        trimmed
    };
    let role = transport_role(role);
    let payload = match (role, inject_tag(trimmed)) {
        (TransportRole::User, Some(tag)) => TransportPayload::Inject {
            tag: tag.to_owned(),
            content: trimmed.to_owned(),
        },
        _ => TransportPayload::Text {
            role,
            content: content.to_owned(),
        },
    };
    Some(TransportFrame {
        agent: AgentKind::Claude,
        transport_kind,
        timestamp: timestamp.clone(),
        payload,
        evidence: evidence.clone(),
    })
}

/// The only path from a conversational payload to `push_turn`.
///
/// The frame classifier classifies; this records what it said: class (carried whole
/// on the turn), lane (`turn_kind`), role (`turn_role`), sealed timestamp
/// and content. No role or lane is decided here.
fn emit_frame(
    frame: &TransportFrame,
    refs: Vec<RawUnitRef>,
    analysis: &mut Analysis,
) -> Option<u64> {
    let classified = frames::classify(frame);
    let kind = classified.turn_kind?;
    let role = classified.class.turn_role();
    let turn_idx = push_turn(
        role,
        kind,
        &classified.content,
        &classified.seal.seal_ts,
        Known::unknown(),
        refs,
        Some(classified.class.clone()),
        analysis,
    );
    if matches!(
        classified.class,
        FrameClass::Human { .. } | FrameClass::EchoSeal { .. }
    ) && let Some(skill_name) = detect_skill_marker(&classified.content)
    {
        analysis.skill_invocations.push(SkillInvocation {
            turn_idx,
            skill_name,
            payload_hash: sha256_hex(classified.content.as_bytes()),
            payload_bytes: classified.content.len() as u64,
            first_invoked_at: classified.seal.seal_ts.clone(),
        });
    }
    Some(turn_idx)
}

/// Normalize one direct-message text payload and hand it to the frame classifier.
fn emit_text_turn(
    role: &str,
    text: &str,
    timestamp: &Known<String>,
    refs: Vec<RawUnitRef>,
    analysis: &mut Analysis,
) {
    let evidence = refs
        .first()
        .expect("a text payload always carries its physical evidence");
    if let Some(frame) = text_frame(
        TransportKind::DirectMessage,
        role,
        text,
        timestamp,
        evidence,
    ) {
        emit_frame(&frame, refs, analysis);
    }
}

/// Hand a compaction summary to the frame classifier as injected context.
///
/// The tag is assigned from the row's `isCompactSummary` structure, never
/// read off the text, so the summary cannot leak onto the human lane however
/// it is phrased. `# claude` maps the tag to `CompactionReplay`.
fn emit_compaction_summary(
    text: &str,
    timestamp: &Known<String>,
    refs: Vec<RawUnitRef>,
    analysis: &mut Analysis,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    let evidence = refs
        .first()
        .expect("a compaction summary always carries its physical evidence")
        .clone();
    let frame = TransportFrame {
        agent: AgentKind::Claude,
        transport_kind: TransportKind::InjectedContext,
        timestamp: timestamp.clone(),
        payload: TransportPayload::Inject {
            tag: COMPACTION_SUMMARY_TAG.to_owned(),
            content: trimmed.to_owned(),
        },
        evidence,
    };
    emit_frame(&frame, refs, analysis);
}

/// Project the enqueue immediately. Drain records narrow the scope for a
/// later user row; they are neither independent speech nor cancellations.
///
/// The record itself stays consumed as `metadata_record` (frozen taxonomy);
/// this only recovers its body. A message submitted while a turn is running
/// lives in the JSONL nowhere else — the harness writes a `type:"user"` row
/// only for what it delivers between turns — so without this frame the
/// literal operator input is lost for every downstream consumer.
fn walk_queue_operation(
    raw: &RawUnit,
    object: &Map<String, Value>,
    timestamp: &Known<String>,
    ctx: &mut Ctx<'_>,
    analysis: &mut Analysis,
) -> Result<(), AdapterError> {
    let operation = string_field(object, "operation");
    // `.content` is the current shape; `.prompt` is the older field name.
    let text = string_field(object, "content").or_else(|| string_field(object, "prompt"));
    if operation != Some(QUEUE_ENQUEUE_OPERATION) {
        let Some(drained_at) = queue_timestamp(timestamp) else {
            return Ok(());
        };
        match operation {
            Some("dequeue" | "remove") => {
                if let Some(entry) = ctx.queue.iter_mut().find(|entry| {
                    entry.drained_at.is_none()
                        && entry.submitted_at <= drained_at
                        && match text {
                            Some(text) => {
                                analysis.turns[entry.turn_idx as usize].text == text.trim()
                            }
                            None => operation == Some("dequeue"),
                        }
                }) {
                    entry.drained_at = Some(drained_at);
                }
            }
            Some("popAll") => {
                for entry in &mut ctx.queue {
                    if entry.submitted_at <= drained_at {
                        entry.drained_at.get_or_insert(drained_at);
                    }
                }
            }
            _ => ctx.queue.clear(),
        }
        return Ok(());
    }
    let Some(text) = text else {
        return Ok(());
    };
    // Same locator + kind + content hash as the record's own consumption, so
    // the reference resolves to evidence the coverage report already carries.
    let evidence = physical_evidence(raw, "metadata_record", ctx)?;
    let Some(frame) = text_frame(
        TransportKind::QueueOperation,
        "user",
        text,
        timestamp,
        &evidence,
    ) else {
        return Ok(());
    };
    if let Some(turn_idx) = emit_frame(&frame, vec![evidence], analysis)
        && analysis.turns[turn_idx as usize].kind == TurnKind::UserMsg
        && let Some(submitted_at) = queue_timestamp(timestamp)
    {
        ctx.queue.push_back(QueuedTurn {
            turn_idx,
            ordinal: raw.physical_ordinal,
            submitted_at,
            drained_at: None,
        });
    }
    Ok(())
}

fn queue_timestamp(timestamp: &Known<String>) -> Option<DateTime<FixedOffset>> {
    match timestamp {
        Known::Value(timestamp) => DateTime::parse_from_rfc3339(timestamp).ok(),
        Known::Unknown(_) => None,
    }
}

fn is_direct_human_turn(turn: &Turn) -> bool {
    matches!(
        turn.frame_class,
        Some(FrameClass::Human {
            channel: frames::HumanChannel::Direct
        })
    )
}

fn standalone_user_text(object: &Map<String, Value>) -> Option<&str> {
    let message = object.get("message")?.as_object()?;
    if string_field(message, "role").is_some_and(|role| role != "user") {
        return None;
    }
    match message.get("content")? {
        Value::String(text) => Some(text),
        Value::Array(values) => match values.as_slice() {
            [Value::String(text)] => Some(text),
            [Value::Object(block)] if string_field(block, "type") == Some("text") => {
                string_field(block, "text")
            }
            _ => None,
        },
        _ => None,
    }
}

fn join_queue_delivery(
    raw: &RawUnit,
    object: &Map<String, Value>,
    timestamp: &Known<String>,
    ctx: &mut Ctx<'_>,
    analysis: &mut Analysis,
) -> Result<bool, AdapterError> {
    let Some(text) = standalone_user_text(object) else {
        return Ok(false);
    };
    let Some(delivered_at) = queue_timestamp(timestamp) else {
        return Ok(false);
    };
    let delivery_id = analysis.provider_event_ids.get(&raw.physical_ordinal);
    let matches_body = |entry: &QueuedTurn| {
        let queue_id = analysis.provider_event_ids.get(&entry.ordinal);
        (delivery_id.is_none() || queue_id.is_none() || delivery_id == queue_id)
            && analysis.turns[entry.turn_idx as usize].text == text.trim()
            && entry.submitted_at <= delivered_at
    };
    let linked = ctx.queue.iter().position(|entry| {
        delivery_id.is_some()
            && analysis.provider_event_ids.get(&entry.ordinal) == delivery_id
            && matches_body(entry)
    });
    let drained = || {
        ctx.queue.iter().position(|entry| {
            entry.drained_at.is_some_and(|drain| {
                (TimeDelta::zero()..=QUEUE_DELIVERY_GAP).contains(&(delivered_at - drain))
            }) && matches_body(entry)
        })
    };
    let adjacent = || {
        let entry = ctx.queue.back()?;
        (entry.ordinal + 1 == raw.physical_ordinal
            && delivered_at - entry.submitted_at <= QUEUE_DELIVERY_GAP
            && matches_body(entry))
        .then_some(ctx.queue.len() - 1)
    };
    let Some(index) = linked.or_else(drained).or_else(adjacent) else {
        return Ok(false);
    };
    let delivery = physical_evidence(raw, "user", ctx)?;
    // A user row can carry harness text. Only join an independently
    // classified direct human frame and preserve both raw receipts.
    let Some(frame) = text_frame(
        TransportKind::DirectMessage,
        "user",
        text,
        timestamp,
        &delivery,
    ) else {
        return Ok(false);
    };
    if !matches!(
        frames::classify(&frame).class,
        FrameClass::Human {
            channel: frames::HumanChannel::Direct
        }
    ) {
        return Ok(false);
    }
    let entry = ctx
        .queue
        .remove(index)
        .expect("matched an existing queue entry");
    analysis.turns[entry.turn_idx as usize]
        .raw_unit_refs
        .push(delivery);
    if let Known::Value(timestamp) = timestamp {
        analysis
            .queue_delivery_times
            .insert(raw.physical_ordinal, timestamp.clone());
    }
    Ok(true)
}

/// The agent's shell action for a command-bearing `tool_use` (`Bash`,
/// `Monitor`, …), decided by the frame classifier. The transport proves the executor:
/// a `tool_use` block is the agent's own invocation (`AgentToolCall`), never
/// a command the operator typed. `None` when the frame classifier answers with any
/// other class; the turn then stays class-less, exactly as before.
fn agent_shell_class(
    command: &str,
    result: String,
    timestamp: &Known<String>,
    evidence: &RawUnitRef,
) -> Option<FrameClass> {
    let classified = frames::classify(&TransportFrame {
        agent: AgentKind::Claude,
        transport_kind: TransportKind::AgentToolCall,
        timestamp: timestamp.clone(),
        payload: TransportPayload::Shell {
            command: command.to_owned(),
            result,
        },
        evidence: evidence.clone(),
    });
    matches!(classified.class, FrameClass::ShellAction { .. }).then_some(classified.class)
}

/// Join a `tool_result` to the shell `tool_use` it answers.
///
/// The two halves are separate JSONL rows, often not adjacent (parallel
/// calls answer in a batch), so the class minted at the call carries an empty
/// result until its `tool_use` id comes back. The class then holds both
/// halves and the result row stays a class-less `ToolResult` twin — the shape
/// `fold_shell_results` renders from, as for Junie and the Codex envelope.
/// Only the class changes: turn text and hash, and so the canonical
/// fingerprint, stay what the call row recorded.
fn pair_shell_result(
    analysis: &mut Analysis,
    call_idx: u64,
    result: &str,
    timestamp: &Known<String>,
    evidence: &RawUnitRef,
) {
    let Some(call) = analysis.turns.get_mut(call_idx as usize) else {
        return;
    };
    let cmd = match &call.frame_class {
        Some(FrameClass::ShellAction { cmd, .. }) => cmd.clone(),
        _ => return,
    };
    if let Some(class) = agent_shell_class(&cmd, result.to_owned(), timestamp, evidence) {
        call.frame_class = Some(class);
    }
}

#[allow(clippy::too_many_arguments)]
fn push_turn(
    role: TurnRole,
    kind: TurnKind,
    text: &str,
    timestamp: &Known<String>,
    tool_name: Known<String>,
    refs: Vec<RawUnitRef>,
    frame_class: Option<FrameClass>,
    analysis: &mut Analysis,
) -> u64 {
    let turn_idx = analysis.turns.len() as u64;
    let segment_id = analysis.segments.len() as u32 - 1;
    analysis.turns.push(Turn {
        turn_idx,
        role,
        timestamp: timestamp.clone(),
        kind,
        text: text.to_owned(),
        text_hash: sha256_hex(text.as_bytes()),
        text_chars: text.chars().count() as u64,
        tool_name,
        segment_id,
        raw_unit_refs: refs,
        frame_class,
    });
    let segment = analysis
        .segments
        .last_mut()
        .expect("analysis always holds one segment draft");
    if segment.first_turn.is_none() {
        segment.first_turn = Some(turn_idx);
        segment.started_at = timestamp.clone();
    }
    segment.last_turn = turn_idx;
    if let Known::Value(_) = timestamp {
        segment.ended_at = timestamp.clone();
    }
    turn_idx
}

fn maybe_split_segment(object: &serde_json::Map<String, Value>, analysis: &mut Analysis) {
    let cwd = string_field(object, "cwd");
    let branch = string_field(object, "gitBranch");
    let current = analysis
        .segments
        .last_mut()
        .expect("analysis always holds one segment draft");
    if let (Some(new_cwd), Known::Value(existing)) = (cwd, current.cwd.as_ref())
        && current.first_turn.is_some()
        && new_cwd != existing.as_str()
    {
        analysis.segments.push(SegmentDraft {
            cwd: Known::value(new_cwd.to_owned()),
            branch: branch.map_or_else(Known::unknown, |value| Known::value(value.to_owned())),
            first_turn: None,
            last_turn: 0,
            started_at: Known::unknown(),
            ended_at: Known::unknown(),
            branches_seen: Vec::new(),
        });
        return;
    }
    if current.cwd == Known::unknown()
        && let Some(cwd) = cwd
    {
        current.cwd = Known::value(cwd.to_owned());
    }
    match (&current.branch, branch) {
        (Known::Unknown(_), Some(branch)) => current.branch = Known::value(branch.to_owned()),
        // Branch drift inside one cwd: evidence for `MixedCandidate`, not a
        // new segment (the cwd is still one place).
        (Known::Value(existing), Some(branch))
            if existing != branch && !current.branches_seen.iter().any(|seen| seen == branch) =>
        {
            current.branches_seen.push(branch.to_owned());
        }
        _ => {}
    }
}

fn backfill_segment(object: &serde_json::Map<String, Value>, analysis: &mut Analysis) {
    // Metadata rows may backfill an unset cwd/branch but never open a segment.
    let current = analysis
        .segments
        .last_mut()
        .expect("analysis always holds one segment draft");
    if current.cwd == Known::unknown()
        && let Some(cwd) = string_field(object, "cwd")
    {
        current.cwd = Known::value(cwd.to_owned());
    }
    if current.branch == Known::unknown()
        && let Some(branch) = string_field(object, "gitBranch")
    {
        current.branch = Known::value(branch.to_owned());
    }
}

// ---------------------------------------------------------------------------
// Usage
// ---------------------------------------------------------------------------

fn emit_usage_event(
    row: &serde_json::Map<String, Value>,
    message: &serde_json::Map<String, Value>,
    timestamp: &Known<String>,
    evidence: &RawUnitRef,
    analysis: &mut Analysis,
) {
    let usage = message.get("usage").and_then(Value::as_object);
    let cost = row
        .get("costUSD")
        .and_then(Value::as_f64)
        .filter(|amount| amount.is_finite() && *amount >= 0.0);
    let tokens = TokenComponents {
        input: usage_component(usage, "input_tokens"),
        output: usage_component(usage, "output_tokens"),
        reasoning: Known::unknown(),
        cache_read: usage_component(usage, "cache_read_input_tokens"),
        cache_creation: usage_component(usage, "cache_creation_input_tokens"),
    };
    let has_tokens = [
        &tokens.input,
        &tokens.output,
        &tokens.cache_read,
        &tokens.cache_creation,
    ]
    .iter()
    .any(|component| matches!(component, Known::Value(_)));
    if !has_tokens && cost.is_none() {
        return;
    }
    let model = string_field(message, "model")
        .filter(|value| *value != SYNTHETIC_MODEL)
        .map_or_else(Known::unknown, |value| Known::value(value.to_owned()));
    analysis.usage_events.push(UsageEvent {
        provider: USAGE_PROVIDER.to_owned(),
        model,
        tokens,
        cost: cost.map_or_else(Known::unknown, |amount| {
            Known::value(ReportedCost {
                amount,
                currency: "USD".to_owned(),
            })
        }),
        timestamp: timestamp.clone(),
        span: Known::unknown(),
        counter_semantics: CounterSemantics::Delta,
        evidence: evidence.clone(),
    });
}

fn usage_component(usage: Option<&serde_json::Map<String, Value>>, key: &str) -> Known<u64> {
    usage
        .and_then(|object| object.get(key))
        .and_then(Value::as_u64)
        .map_or_else(Known::unknown, Known::value)
}

// ---------------------------------------------------------------------------
// Classification plumbing
// ---------------------------------------------------------------------------

fn physical_evidence(
    raw: &RawUnit,
    unit_kind: &str,
    ctx: &Ctx<'_>,
) -> Result<RawUnitRef, AdapterError> {
    let locator = ordinal_locator(raw.physical_ordinal);
    let evidence_event_id = evidence_event_id_from_hash(
        ctx.agent,
        ctx.session_id,
        &locator,
        unit_kind,
        &raw.content_hash,
    )
    .map_err(|error| AdapterError::new("classify", error.to_string()))?;
    Ok(RawUnitRef {
        evidence_event_id,
        coverage_ordinal: raw.coverage_ordinal,
        physical_ordinal: raw.physical_ordinal,
        locator,
        unit_kind: unit_kind.to_owned(),
        artifact: raw.artifact_name.clone(),
        content_hash: raw.content_hash.clone(),
        original_bytes: raw.original_bytes,
    })
}

fn logical_evidence(
    raw: &RawUnit,
    block: &Value,
    block_index: usize,
    unit_kind: &str,
    ordinal: u64,
    ctx: &Ctx<'_>,
) -> Result<RawUnitRef, AdapterError> {
    let locator = format!("{:06}:blk:{block_index}", raw.physical_ordinal);
    let payload = canonical_json(block);
    let content_hash = sha256_hex(&payload);
    let evidence_event_id = evidence_event_id_from_hash(
        ctx.agent,
        ctx.session_id,
        &locator,
        unit_kind,
        &content_hash,
    )
    .map_err(|error| AdapterError::new("classify", error.to_string()))?;
    Ok(RawUnitRef {
        evidence_event_id,
        coverage_ordinal: ordinal,
        physical_ordinal: raw.physical_ordinal,
        locator,
        unit_kind: unit_kind.to_owned(),
        artifact: raw.artifact_name.clone(),
        content_hash,
        original_bytes: payload.len() as u64,
    })
}

fn consume_physical(
    raw: &RawUnit,
    kind: &str,
    ctx: &Ctx<'_>,
    analysis: &mut Analysis,
) -> Result<(), AdapterError> {
    let evidence = physical_evidence(raw, kind, ctx)?;
    analysis.classified.push(ClassifiedUnit {
        ordinal: raw.coverage_ordinal,
        level: RawUnitLevel::Physical,
        evidence: evidence.clone(),
        disposition: ClassifiedDisposition::Consumed {
            kind: kind.to_owned(),
        },
    });
    analysis.consumed.push(ConsumedUnit {
        ordinal: raw.coverage_ordinal,
        kind: kind.to_owned(),
        evidence,
    });
    Ok(())
}

fn skip_physical(
    raw: &RawUnit,
    unit_kind: &str,
    reason: SkippedReason,
    visible: bool,
    ctx: &Ctx<'_>,
    analysis: &mut Analysis,
) -> Result<(), AdapterError> {
    let evidence = physical_evidence(raw, unit_kind, ctx)?;
    analysis.classified.push(ClassifiedUnit {
        ordinal: raw.coverage_ordinal,
        level: RawUnitLevel::Physical,
        evidence: evidence.clone(),
        disposition: ClassifiedDisposition::Skipped { reason, visible },
    });
    analysis.skipped.push(SkippedUnit {
        ordinal: raw.coverage_ordinal,
        reason,
        bytes: raw.original_bytes,
        visible,
        evidence,
    });
    Ok(())
}

fn consume_logical(
    raw: &RawUnit,
    block: &Value,
    block_index: usize,
    kind: &str,
    ctx: &mut Ctx<'_>,
    logical: &mut Vec<ClassifiedUnit>,
    analysis: &mut Analysis,
) -> Result<RawUnitRef, AdapterError> {
    let ordinal = ctx.next_logical_ordinal;
    ctx.next_logical_ordinal += 1;
    let evidence = logical_evidence(raw, block, block_index, kind, ordinal, ctx)?;
    logical.push(ClassifiedUnit {
        ordinal,
        level: RawUnitLevel::Logical {
            parent_ordinal: raw.coverage_ordinal,
        },
        evidence: evidence.clone(),
        disposition: ClassifiedDisposition::Consumed {
            kind: kind.to_owned(),
        },
    });
    analysis.consumed.push(ConsumedUnit {
        ordinal,
        kind: kind.to_owned(),
        evidence: evidence.clone(),
    });
    Ok(evidence)
}

#[allow(clippy::too_many_arguments)]
fn skip_logical(
    raw: &RawUnit,
    block: &Value,
    block_index: usize,
    unit_kind: &str,
    reason: SkippedReason,
    visible: bool,
    ctx: &mut Ctx<'_>,
    logical: &mut Vec<ClassifiedUnit>,
    analysis: &mut Analysis,
) -> Result<(), AdapterError> {
    let ordinal = ctx.next_logical_ordinal;
    ctx.next_logical_ordinal += 1;
    let evidence = logical_evidence(raw, block, block_index, unit_kind, ordinal, ctx)?;
    logical.push(ClassifiedUnit {
        ordinal,
        level: RawUnitLevel::Logical {
            parent_ordinal: raw.coverage_ordinal,
        },
        evidence: evidence.clone(),
        disposition: ClassifiedDisposition::Skipped { reason, visible },
    });
    analysis.skipped.push(SkippedUnit {
        ordinal,
        reason,
        bytes: evidence.original_bytes,
        visible,
        evidence,
    });
    Ok(())
}

fn warn(analysis: &mut Analysis, kind: WarningKind, ordinal: u64) {
    match analysis
        .warnings
        .iter_mut()
        .find(|warning| warning.kind == kind)
    {
        Some(warning) => warning.count += 1,
        None => analysis.warnings.push(CoverageWarning {
            kind,
            count: 1,
            first_ordinal: ordinal,
        }),
    }
}

// ---------------------------------------------------------------------------
// Final parse assembly
// ---------------------------------------------------------------------------

impl Analysis {
    fn into_parse(mut self, source: &SourceHandle, read: &SourceRead) -> UnvalidatedParse {
        let fatal = !self.session_id_seen;
        let visible_completeness = if fatal {
            VisibleCompleteness::Fatal
        } else if self.malformed_tail_present || self.visible_event_lost {
            VisibleCompleteness::PartialVisible
        } else {
            VisibleCompleteness::CompleteVisible
        };
        let status = ParseStatus {
            visible_completeness,
            boundary_flags: BoundaryFlags {
                opaque_reasoning_present: self.opaque_reasoning_present,
                unsupported_visible_event: self.unsupported_visible_event,
                compaction_boundary_present: false,
                open_turn_window: false,
            },
            malformed_tail_present: self.malformed_tail_present,
            visible_event_lost: self.visible_event_lost,
        };
        let mut warnings = self.warnings;
        warnings.sort_by_key(|warning| warning.first_ordinal);
        let coverage = CoverageReport::with_raw_line_count(
            read.units.len() as u64,
            self.classified.len() as u64,
            self.consumed,
            self.skipped,
            warnings,
            status,
        );
        if fatal {
            return UnvalidatedParse::fatal(coverage);
        }

        let session_id = source
            .logical_session_id()
            .unwrap_or_else(|| source.source_id());
        let provenance = Provenance {
            agent: source.agent(),
            model: self.model,
            cli_version: self.cli_version,
            cwd: self.first_cwd,
            branch: self.first_branch,
            started_at: self.started_at,
            ended_at: self.ended_at,
            original_source_hash: read.source_hash.clone(),
            original_source_bytes: read.source_bytes,
        };
        let mut model = SessionModel::new(session_id, provenance, coverage);
        // Provider identity as the rows state it. The store id above
        // is the resolver's handle; `sessionId` is what the file says.
        let mut unobserved = Vec::new();
        if self.row_agent_id.is_none() {
            unobserved.push("agent_id".to_owned());
        }
        model.conversation = ProviderConversationRef::Claude {
            session_id: self
                .row_session_id
                .unwrap_or_else(|| model.session_id.clone()),
            agent_id: self.row_agent_id,
            unobserved,
        };
        model.context_epochs = self.context_epochs;
        model.provider_event_ids = self.provider_event_ids;
        model.message_origins = self.message_origins;
        model.queue_delivery_times = self.queue_delivery_times;
        model.segments = finalize_segments(std::mem::take(&mut self.segments), &self.turns);
        model.turns = self.turns;
        model.tool_events = self.tool_events;
        model.usage_events = self.usage_events;
        model.skill_invocations = self.skill_invocations;
        UnvalidatedParse::from_model(model)
    }
}

fn finalize_segments(drafts: Vec<SegmentDraft>, turns: &[Turn]) -> Vec<Segment> {
    if turns.is_empty() {
        return Vec::new();
    }
    // A new draft opens only after the current one holds a turn, so an empty
    // draft can only be the trailing one. Dropping it never shifts survivor
    // indexes, and turn.segment_id (assigned as the draft index) stays valid.
    drafts
        .into_iter()
        .filter(|draft| draft.first_turn.is_some())
        .enumerate()
        .map(|(index, draft)| Segment {
            segment_id: index as u32,
            scope_root: None,
            scope_workdirs: Vec::new(),
            scope_status: draft.scope_status(),
            // Only the Codex adapter observes explicit tool-call workdirs.
            scope_conflict: false,
            cwd: draft.cwd,
            branch: draft.branch,
            started_at: draft.started_at,
            ended_at: draft.ended_at,
            turn_range: TurnRange {
                start: draft.first_turn.expect("survivor draft has turns"),
                end: draft.last_turn,
            },
        })
        .collect()
}

impl SegmentDraft {
    /// Structural scope of the draft: the cwd is constant by construction
    /// (a cwd change opens a new draft); branch drift inside the draft is
    /// the mixed-candidate signal this adapter can observe.
    fn scope_status(&self) -> ScopeStatus {
        let cwd = match &self.cwd {
            Known::Value(cwd) => Some(cwd.as_str()),
            Known::Unknown(_) => None,
        };
        let mut branches: Vec<&str> = self.branches_seen.iter().map(String::as_str).collect();
        if let Known::Value(branch) = &self.branch {
            branches.push(branch.as_str());
        }
        ScopeStatus::from_evidence(cwd, branches)
    }
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn string_field<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    object
        .get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

fn known_timestamp(raw: Option<&str>) -> Known<String> {
    match raw {
        Some(value) if chrono::DateTime::parse_from_rfc3339(value).is_ok() => {
            Known::value(value.to_owned())
        }
        _ => Known::unknown(),
    }
}

fn known_nonempty(value: &str) -> Known<String> {
    if value.is_empty() {
        Known::unknown()
    } else {
        Known::value(value.to_owned())
    }
}

fn nonempty_or(value: &str, fallback: &str) -> String {
    if value.is_empty() {
        fallback.to_owned()
    } else {
        value.to_owned()
    }
}

fn canonical_json(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).expect("serde_json::Value serialization cannot fail")
}

fn tool_result_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => {
            let mut parts: Vec<String> = Vec::new();
            let mut non_text_kinds: Vec<String> = Vec::new();
            for block in blocks {
                match block {
                    Value::String(text) => parts.push(text.clone()),
                    Value::Object(object) => match string_field(object, "type") {
                        Some("text") => {
                            if let Some(text) = string_field(object, "text") {
                                parts.push(text.to_owned());
                            }
                        }
                        Some(kind) if !non_text_kinds.iter().any(|seen| seen == kind) => {
                            non_text_kinds.push(kind.to_owned());
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            let mut text = parts.join("\n\n").trim().to_owned();
            if !non_text_kinds.is_empty() {
                // Recognized non-text result blocks stay visible via a
                // descriptive sentinel, never silently dropped.
                let note = format!(
                    "[tool_result non-text content: {}]",
                    non_text_kinds.join(", ")
                );
                if text.is_empty() {
                    text = note;
                } else {
                    text.push_str("\n\n");
                    text.push_str(&note);
                }
            }
            text
        }
        _ => String::new(),
    }
}
