//! Codex rollout adapter for the deterministic parser kernel.
//!
//! This module consumes exactly the [`SourceHandle`] supplied by the caller.
//! It never discovers sessions, reads siblings, or consults process state.

#![allow(dead_code)]

use super::{
    AdapterError, AgentAdapter, ClassifiedDisposition, ClassifiedUnit, RawUnitLevel, sealed,
};
use crate::engine::frames::{
    self, FrameClass, InjectKind, Retained, ShellExecutor, TransportFrame, TransportKind,
    TransportPayload, TransportRole,
};
use crate::engine::frames_rules;
use crate::engine::scope_evidence::{
    WindowScope, WorkdirEvidence, effective_window_scope, recorded_workdir, tool_call_workdirs,
};
use crate::engine::{
    AgentKind, BoundaryFlags, ConsumedUnit, ContextEpochRef, CounterSemantics, CoverageReport,
    CoverageWarning, Known, ParseStatus, Provenance, ProviderConversationRef, RawUnitRef,
    ReportedCost, ScopeStatus, Segment, SessionModel, SkillInvocation, SkippedReason, SkippedUnit,
    SourceHandle, SourceRead, TokenComponents, ToolEvent, ToolEventKind, Turn, TurnKind, TurnRange,
    TurnRole, UnitBoundary, UnvalidatedParse, UsageEvent, VisibleCompleteness, WarningKind,
    evidence_event_id_from_hash, ordinal_locator, sha256_hex,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub const CODEX_ADAPTER_VERSION: &str = "codex-rollout-v4";

#[derive(Debug, Clone, Copy, Default)]
pub struct CodexAdapter;

impl sealed::Sealed for CodexAdapter {}

impl AgentAdapter for CodexAdapter {
    fn agent(&self) -> AgentKind {
        AgentKind::Codex
    }

    fn adapter_version(&self) -> &'static str {
        CODEX_ADAPTER_VERSION
    }

    fn classify(
        &self,
        source: &SourceHandle,
        read: &SourceRead,
    ) -> Result<Vec<ClassifiedUnit>, AdapterError> {
        if source.artifacts().len() != 1 {
            return Err(AdapterError::new(
                "classify",
                "a Codex rollout is exactly one explicit JSONL artifact",
            ));
        }
        if source.artifacts()[0].framing() != crate::engine::SourceFraming::JsonLines {
            return Err(AdapterError::new(
                "classify",
                "Codex rollout artifacts must use json_lines framing",
            ));
        }
        let session_id = source
            .logical_session_id()
            .unwrap_or_else(|| source.source_id());
        let mut classified = read
            .units
            .iter()
            .map(|raw| classify_raw(source, session_id, raw))
            .collect::<Result<Vec<_>, _>>()?;
        let mut next_ordinal = classified.len() as u64 + 1;
        let mut seen_replay_hashes = BTreeSet::new();
        for raw in &read.units {
            if raw.boundary == UnitBoundary::Oversized {
                continue;
            }
            let Ok(value) = serde_json::from_slice::<Value>(&raw.bytes) else {
                continue;
            };
            if let Some(logical) = classify_logical(source, session_id, raw, &value, next_ordinal)?
            {
                classified.push(logical);
                next_ordinal += 1;
            }
            let replay = classify_compaction_replays(
                source,
                session_id,
                raw,
                &value,
                next_ordinal,
                &mut seen_replay_hashes,
            )?;
            next_ordinal += replay.len() as u64;
            classified.extend(replay);
        }
        Ok(classified)
    }

    fn assemble(
        &self,
        source: &SourceHandle,
        read: &SourceRead,
        classified: Vec<ClassifiedUnit>,
    ) -> Result<UnvalidatedParse, AdapterError> {
        assemble_codex(source, read, classified)
    }
}

fn classify_logical(
    source: &SourceHandle,
    session_id: &str,
    raw: &crate::engine::RawUnit,
    event: &Value,
    ordinal: u64,
) -> Result<Option<ClassifiedUnit>, AdapterError> {
    let event_type = string_at(event, &["type"]).unwrap_or("");
    let payload = &event["payload"];
    let payload_type = string_at(payload, &["type"]).unwrap_or("");
    let (unit_kind, disposition) = match (event_type, payload_type) {
        ("event_msg", "token_count") => (
            "token_count",
            ClassifiedDisposition::Consumed {
                kind: "token_count".to_owned(),
            },
        ),
        ("response_item", "message") => (
            "message",
            ClassifiedDisposition::Consumed {
                kind: "message".to_owned(),
            },
        ),
        ("response_item", "agent_message") => (
            "agent_message",
            ClassifiedDisposition::Consumed {
                kind: "agent_message".to_owned(),
            },
        ),
        ("response_item", "function_call") => (
            "function_call",
            ClassifiedDisposition::Consumed {
                kind: "function_call".to_owned(),
            },
        ),
        ("response_item", "function_call_output") => (
            "function_call_output",
            ClassifiedDisposition::Consumed {
                kind: "function_call_output".to_owned(),
            },
        ),
        ("response_item", "encrypted_reasoning") => (
            "encrypted_reasoning",
            ClassifiedDisposition::Skipped {
                reason: SkippedReason::EncryptedOpaque,
                visible: false,
            },
        ),
        ("response_item", "reasoning") if payload.get("encrypted_content").is_some() => (
            "encrypted_reasoning",
            ClassifiedDisposition::Skipped {
                reason: SkippedReason::EncryptedOpaque,
                visible: false,
            },
        ),
        ("response_item", "reasoning") => (
            "reasoning",
            ClassifiedDisposition::Consumed {
                kind: "reasoning".to_owned(),
            },
        ),
        _ => return Ok(None),
    };
    let bytes = serde_json::to_vec(payload)
        .map_err(|error| AdapterError::new("classify", error.to_string()))?;
    let content_hash = sha256_hex(&bytes);
    let locator = format!("{}:payload", ordinal_locator(raw.physical_ordinal));
    let evidence_event_id = evidence_event_id_from_hash(
        source.agent(),
        session_id,
        &locator,
        unit_kind,
        &content_hash,
    )
    .map_err(|error| AdapterError::new("classify", error.to_string()))?;
    Ok(Some(ClassifiedUnit {
        ordinal,
        level: RawUnitLevel::Logical {
            parent_ordinal: raw.coverage_ordinal,
        },
        evidence: RawUnitRef {
            evidence_event_id,
            coverage_ordinal: ordinal,
            physical_ordinal: raw.physical_ordinal,
            locator,
            unit_kind: unit_kind.to_owned(),
            artifact: raw.artifact_name.clone(),
            content_hash,
            original_bytes: bytes.len() as u64,
        },
        disposition,
    }))
}

fn classify_compaction_replays(
    source: &SourceHandle,
    session_id: &str,
    raw: &crate::engine::RawUnit,
    event: &Value,
    first_ordinal: u64,
    seen_hashes: &mut BTreeSet<String>,
) -> Result<Vec<ClassifiedUnit>, AdapterError> {
    let payload = event.get("payload").unwrap_or(event);
    let is_compaction = string_at(event, &["type"]) == Some("compacted")
        || (string_at(event, &["type"]) == Some("response_item")
            && string_at(payload, &["type"]) == Some("compacted"));
    if !is_compaction {
        return Ok(Vec::new());
    }
    let Some(history) = payload.get("replacement_history").and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    history
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let bytes = serde_json::to_vec(item)
                .map_err(|error| AdapterError::new("classify", error.to_string()))?;
            let content_hash = sha256_hex(&bytes);
            let reason = if seen_hashes.insert(content_hash.clone()) {
                SkippedReason::CompactionReplay
            } else {
                SkippedReason::DuplicateBody
            };
            let unit_kind = reason.as_str();
            let ordinal = first_ordinal + index as u64;
            let locator = format!(
                "{}:payload.replacement_history[{index}]",
                ordinal_locator(raw.physical_ordinal)
            );
            let evidence_event_id = evidence_event_id_from_hash(
                source.agent(),
                session_id,
                &locator,
                unit_kind,
                &content_hash,
            )
            .map_err(|error| AdapterError::new("classify", error.to_string()))?;
            Ok(ClassifiedUnit {
                ordinal,
                level: RawUnitLevel::Logical {
                    parent_ordinal: raw.coverage_ordinal,
                },
                evidence: RawUnitRef {
                    evidence_event_id,
                    coverage_ordinal: ordinal,
                    physical_ordinal: raw.physical_ordinal,
                    locator,
                    unit_kind: unit_kind.to_owned(),
                    artifact: raw.artifact_name.clone(),
                    content_hash,
                    original_bytes: bytes.len() as u64,
                },
                disposition: ClassifiedDisposition::Skipped {
                    reason,
                    visible: false,
                },
            })
        })
        .collect()
}

fn classify_raw(
    source: &SourceHandle,
    session_id: &str,
    raw: &crate::engine::RawUnit,
) -> Result<ClassifiedUnit, AdapterError> {
    let locator = ordinal_locator(raw.physical_ordinal);
    let parsed = serde_json::from_slice::<Value>(&raw.bytes);
    let (unit_kind, disposition) = if raw.boundary == UnitBoundary::Oversized {
        (
            "oversized".to_owned(),
            ClassifiedDisposition::Skipped {
                reason: SkippedReason::Oversized,
                visible: true,
            },
        )
    } else if let Ok(value) = parsed {
        let event_type = string_at(&value, &["type"]).unwrap_or("");
        match event_type {
            "session_meta" | "turn_context" | "event_msg" | "response_item" | "compacted" => (
                event_type.to_owned(),
                ClassifiedDisposition::Consumed {
                    kind: event_type.to_owned(),
                },
            ),
            // Envelopes Codex started emitting on 2026-07-11 that carry
            // session state rather than conversation: `world_state` repeats
            // the whole AGENTS.md, and the inter-agent record is a routing
            // flag. Known and deliberately dropped — not a coverage gap, so
            // they must not inflate the visible-skip count the way an
            // genuinely unrecognized payload should.
            "world_state" | "inter_agent_communication_metadata" => (
                event_type.to_owned(),
                ClassifiedDisposition::Skipped {
                    reason: SkippedReason::Unsupported,
                    visible: false,
                },
            ),
            _ => (
                "unknown_payload".to_owned(),
                ClassifiedDisposition::Skipped {
                    reason: SkippedReason::UnknownPayloadType,
                    visible: true,
                },
            ),
        }
    } else {
        (
            "malformed".to_owned(),
            ClassifiedDisposition::Skipped {
                reason: SkippedReason::Malformed,
                visible: true,
            },
        )
    };
    let evidence_event_id = evidence_event_id_from_hash(
        source.agent(),
        session_id,
        &locator,
        &unit_kind,
        &raw.content_hash,
    )
    .map_err(|error| AdapterError::new("classify", error.to_string()))?;
    Ok(ClassifiedUnit {
        ordinal: raw.coverage_ordinal,
        level: RawUnitLevel::Physical,
        evidence: RawUnitRef {
            evidence_event_id,
            coverage_ordinal: raw.coverage_ordinal,
            physical_ordinal: raw.physical_ordinal,
            locator,
            unit_kind: unit_kind.clone(),
            artifact: raw.artifact_name.clone(),
            content_hash: raw.content_hash.clone(),
            original_bytes: raw.original_bytes,
        },
        disposition,
    })
}

fn assemble_codex(
    source: &SourceHandle,
    read: &SourceRead,
    classified: Vec<ClassifiedUnit>,
) -> Result<UnvalidatedParse, AdapterError> {
    let mut state = Assembly::new(source, read);
    // TB parity: when any response_item.message (user/assistant) exists, the
    // matching event_msg.user_message / agent_message units are footprint-only.
    state.have_response_item_chat = read.units.iter().any(|raw| {
        let Ok(value) = serde_json::from_slice::<Value>(&raw.bytes) else {
            return false;
        };
        string_at(&value, &["type"]) == Some("response_item")
            && string_at(&value, &["payload", "type"]) == Some("message")
            && matches!(
                string_at(&value, &["payload", "role"]),
                Some("user") | Some("assistant")
            )
    });
    state.have_response_item_agent_message = read.units.iter().any(|raw| {
        let Ok(value) = serde_json::from_slice::<Value>(&raw.bytes) else {
            return false;
        };
        string_at(&value, &["type"]) == Some("response_item")
            && string_at(&value, &["payload", "type"]) == Some("agent_message")
    });
    for (raw, classified) in read.units.iter().zip(
        classified
            .iter()
            .filter(|unit| unit.level == RawUnitLevel::Physical),
    ) {
        if raw.boundary == UnitBoundary::UnterminatedTail {
            state.malformed_tail = true;
            state.visible_lost = true;
            state.warn(WarningKind::UnterminatedTail, raw.coverage_ordinal);
        }
        match &classified.disposition {
            ClassifiedDisposition::Consumed { .. } => {
                let value: Value = serde_json::from_slice(&raw.bytes)
                    .map_err(|error| AdapterError::new("assemble", error.to_string()))?;
                state.consume(&value, classified.evidence.clone())?;
            }
            ClassifiedDisposition::Skipped { reason, visible } => {
                // A unit that never became a `Value` never reaches
                // `push_tool_turn`, so its workdir is invisible to this lane.
                // Two ways in: an over-cap unit is drained without parsing,
                // and a malformed one fails to parse at all. Neither is
                // evidence that nothing moved repos — the difference between
                // them is only WHY we could not read it, which is no
                // difference at all from the scope's point of view. Record the
                // ignorance so the window fails closed. Without it the
                // surrounding messages keep the baseline cwd and a foreign
                // workdir leaks into the parent project.
                if matches!(reason, SkippedReason::Oversized | SkippedReason::Malformed) {
                    state.note_opaque_window(&raw.bytes);
                }
                state.observe_skip(classified, *reason, *visible, raw.boundary);
            }
        }
    }
    state.finish(classified)
}

struct Assembly<'a> {
    read: &'a SourceRead,
    session_id: String,
    model: Known<String>,
    cli_version: Known<String>,
    cwd: Known<String>,
    branch: Known<String>,
    started_at: Known<String>,
    ended_at: Known<String>,
    current_cwd: Known<String>,
    /// The latest `turn_context` carried no cwd. That is not a legacy source
    /// that never records one: the rollout names each turn's directory and
    /// withheld it here, so the turn is unplaced, never the session's.
    turn_cwd_withheld: bool,
    current_branch: Known<String>,
    segment_started_at: Known<String>,
    segments: Vec<SegmentDraft>,
    /// Explicit tool-call `workdir` evidence of the open turn window; stronger
    /// than the `turn_context` baseline when it points at another repo.
    window_workdirs: Vec<WorkdirEvidence>,
    turns: Vec<Turn>,
    tools: Vec<ToolEvent>,
    tool_names: BTreeMap<String, String>,
    /// `call_id` -> turn of an agent shell call still waiting for its output.
    /// Call and output are separate records; see `pair_shell_result`.
    shell_calls: BTreeMap<String, usize>,
    usage: Vec<UsageEvent>,
    skills: Vec<SkillInvocation>,
    warnings: Vec<CoverageWarning>,
    opaque_reasoning: bool,
    unsupported_visible: bool,
    malformed_tail: bool,
    visible_lost: bool,
    session_meta_seen: bool,
    /// True when the session contains response_item.message chat ownership.
    have_response_item_chat: bool,
    /// True when response_item.agent_message owns the inter-agent envelope.
    have_response_item_agent_message: bool,
    /// At least one compaction marker was consumed (TB context_compacted class).
    compaction_boundary_present: bool,
    /// Content identity for sticky compaction history; transport ids rotate.
    seen_replay_hashes: BTreeSet<String>,
    /// Provider identity from `session_meta.payload`; `None` until
    /// the meta record has been read.
    conversation: Option<ProviderConversationRef>,
    /// Compaction boundaries, in order, with the physical ordinal of the
    /// record that carried each boundary (to locate the first turn after).
    context_epochs: Vec<(ContextEpochRef, u64)>,
    provider_event_ids: BTreeMap<u64, String>,
}

#[derive(Clone)]
struct SegmentDraft {
    cwd: Known<String>,
    /// Host-resolved repository identity for this window; never folded into
    /// `cwd`, which stays the recorded fact. See `Segment::scope_root`.
    scope_root: Option<String>,
    branch: Known<String>,
    started_at: Known<String>,
    ended_at: Known<String>,
    start_turn: u64,
    /// The window's explicit workdir evidence pointed at more than one repo
    /// identity — mixed/unattributed, never guessed into a project bucket.
    scope_conflict: bool,
    /// The window's explicit workdir evidence does not resolve and is not the
    /// baseline — durable "unknown, do not inherit" state.
    scope_unattributed: bool,
    /// Recorded workdirs of every window folded into this draft. See
    /// `Segment::scope_workdirs`.
    scope_workdirs: Vec<String>,
}

impl<'a> Assembly<'a> {
    fn new(source: &'a SourceHandle, read: &'a SourceRead) -> Self {
        Self {
            read,
            session_id: source
                .logical_session_id()
                .unwrap_or_else(|| source.source_id())
                .to_owned(),
            model: Known::unknown(),
            cli_version: Known::unknown(),
            cwd: Known::unknown(),
            branch: Known::unknown(),
            started_at: Known::unknown(),
            ended_at: Known::unknown(),
            current_cwd: Known::unknown(),
            turn_cwd_withheld: false,
            current_branch: Known::unknown(),
            segment_started_at: Known::unknown(),
            segments: Vec::new(),
            window_workdirs: Vec::new(),
            turns: Vec::new(),
            tools: Vec::new(),
            tool_names: BTreeMap::new(),
            shell_calls: BTreeMap::new(),
            usage: Vec::new(),
            skills: Vec::new(),
            warnings: Vec::new(),
            opaque_reasoning: false,
            unsupported_visible: false,
            malformed_tail: false,
            visible_lost: false,
            session_meta_seen: false,
            have_response_item_chat: false,
            have_response_item_agent_message: false,
            compaction_boundary_present: false,
            seen_replay_hashes: BTreeSet::new(),
            conversation: None,
            context_epochs: Vec::new(),
            provider_event_ids: BTreeMap::new(),
        }
    }

    fn consume(&mut self, event: &Value, evidence: RawUnitRef) -> Result<(), AdapterError> {
        let timestamp = known_string(string_at(event, &["timestamp"]));
        if matches!(self.started_at, Known::Unknown(_)) {
            self.started_at = timestamp.clone();
        }
        if matches!(timestamp, Known::Value(_)) {
            self.ended_at = timestamp.clone();
        }
        match string_at(event, &["type"]).unwrap_or("") {
            "session_meta" => self.session_meta(event, timestamp, evidence),
            "turn_context" => self.turn_context(event, timestamp),
            "event_msg" => self.event_msg(event, timestamp, evidence),
            "response_item" => self.response_item(event, timestamp, evidence),
            // Top-level Codex compaction envelope (TB counts as context_compacted).
            "compacted" => {
                self.compaction_boundary_present = true;
                self.consume_compaction_replay(event, timestamp, evidence)
            }
            _ => Ok(()),
        }
    }

    fn session_meta(
        &mut self,
        event: &Value,
        timestamp: Known<String>,
        evidence: RawUnitRef,
    ) -> Result<(), AdapterError> {
        if self.session_meta_seen {
            return Ok(());
        }
        self.session_meta_seen = true;
        // The resolved SourceHandle owns the STORE identity. Direct-file mode
        // has no catalog and may use a filename-derived physical id; an
        // embedded session_meta id is payload data, not authority to rewrite
        // or reject the already-selected source. It IS, however, the
        // provider's own statement of which conversation this is:
        // `session_id` = tree root, `id` = this thread, `forked_from_id` =
        // fork origin, `parent_thread_id` = sub-agent parent.
        self.cwd = known_string(string_at(event, &["payload", "cwd"]));
        self.current_cwd = self.cwd.clone();
        self.current_branch = known_string(string_at(event, &["payload", "git", "branch"]));
        self.branch = self.current_branch.clone();
        self.model = known_string(string_at(event, &["payload", "model"]));
        self.cli_version = known_string(string_at(event, &["payload", "cli_version"]));

        let field = |key: &str| {
            string_at(event, &["payload", key])
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let thread_id = field("id");
        let tree_session_id = field("session_id")
            .or_else(|| thread_id.clone())
            .unwrap_or_else(|| self.session_id.clone());
        let forked_from_id = field("forked_from_id");
        let parent_thread_id = field("parent_thread_id");
        let window_id = string_at(event, &["payload", "context_window", "window_id"])
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned);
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
        self.conversation = Some(ProviderConversationRef::Codex {
            tree_session_id,
            thread_id: thread_id.clone(),
            forked_from_id: forked_from_id.clone(),
            parent_thread_id,
            window_id,
            unobserved,
        });

        // A declared fork origin is lineage speech for the frame classifier
        // (`FrameClass::LineageMeta`), not a local system note.
        if forked_from_id.is_some() {
            let frame = TransportFrame {
                agent: AgentKind::Codex,
                transport_kind: TransportKind::Lineage,
                timestamp,
                payload: TransportPayload::Lineage {
                    session_id: thread_id.unwrap_or_else(|| self.session_id.clone()),
                    forked_from_id,
                },
                evidence,
            };
            self.push_classified_frame(frame)?;
        }
        Ok(())
    }

    fn turn_context(
        &mut self,
        event: &Value,
        timestamp: Known<String>,
    ) -> Result<(), AdapterError> {
        let cwd = known_string(string_at(event, &["payload", "cwd"]));
        let branch = known_string(string_at(event, &["payload", "branch"]));
        let model = known_string(string_at(event, &["payload", "model"]));
        if matches!(model, Known::Value(_)) {
            self.model = model;
        }
        // Every turn_context closes the current turn window for effective-scope
        // purposes, even without cwd/branch drift: explicit tool-call workdirs
        // are scoped to the window they ran in. Adjacent windows with identical
        // effective scope merge back at `finish`, so the segment count only
        // grows where the scope actually changed.
        self.finalize_window();
        self.close_segment(timestamp.clone());
        self.window_workdirs.clear();
        // Without a cwd the turn's frames would carry none, and a frame with
        // no cwd inherits the session's bucket downstream: the very turn this
        // record refused to place. It starts unattributed instead.
        self.turn_cwd_withheld = matches!(cwd, Known::Unknown(_));
        self.current_cwd = cwd;
        self.current_branch = branch;
        self.segment_started_at = timestamp;
        if !self.turns.is_empty() {
            let draft = SegmentDraft {
                cwd: self.current_cwd.clone(),
                scope_root: None,
                branch: self.current_branch.clone(),
                started_at: self.segment_started_at.clone(),
                ended_at: Known::unknown(),
                start_turn: self.turns.len() as u64,
                scope_conflict: false,
                scope_unattributed: self.turn_cwd_withheld,
                scope_workdirs: Vec::new(),
            };
            // A draft that never received a turn is not a segment — this
            // `turn_context` supersedes it. Keeping both would emit two
            // windows with the same `start_turn`, and `finish` derives each
            // window's end from the NEXT window's start: the first would end
            // one turn before it began and validation would reject the whole
            // rollout over an empty window nobody can observe.
            match self.segments.last_mut() {
                Some(last) if last.start_turn == draft.start_turn => *last = draft,
                _ => self.segments.push(draft),
            }
        }
        Ok(())
    }

    /// Stamp the closing turn window with its effective scope: a window whose
    /// explicit workdirs all normalize to one repo identity belongs to that
    /// repo (even when the `turn_context` baseline says otherwise); proven
    /// divergence marks the window conflicted, while unresolved foreign
    /// evidence leaves a durable do-not-inherit mark.
    fn finalize_window(&mut self) {
        if self.window_workdirs.is_empty() {
            return;
        }
        let Some(segment) = self.segments.last_mut() else {
            return;
        };
        let baseline = match &segment.cwd {
            Known::Value(cwd) => Some(cwd.as_str()),
            Known::Unknown(_) => None,
        };
        let (scope, path) = effective_window_scope(&self.window_workdirs, baseline);
        for workdir in self
            .window_workdirs
            .iter()
            .filter_map(WorkdirEvidence::path)
        {
            let recorded = recorded_workdir(workdir, baseline);
            if !segment.scope_workdirs.contains(&recorded) {
                segment.scope_workdirs.push(recorded);
            }
        }
        match scope {
            WindowScope::Consistent => {
                if let Some(path) = path {
                    // The RECORDED cwd stays untouched: it is what the rollout
                    // said, and the canonical fingerprint is built from it. The
                    // resolved identity is host-specific evidence and travels
                    // beside it.
                    segment.scope_root = Some(path);
                    // The calls placed the window, so a withheld cwd no longer
                    // leaves it unplaced.
                    segment.scope_unattributed = false;
                }
            }
            // The recorded cwd survives a conflict for the same reason it
            // survives a re-scope: it is a fact of the rollout, and whether
            // two workdirs are two checkouts is a question about THIS disk.
            // Consumers that bucket by scope read `scope_conflict` and refuse
            // the span; they never read the cwd as its project.
            WindowScope::Conflict => {
                segment.scope_conflict = true;
            }
            // Unresolved foreign evidence is a durable "do not inherit" mark:
            // the window keeps its baseline cwd for structure, but downstream
            // filters must never count it as positive project evidence.
            WindowScope::Unattributed => {
                segment.scope_unattributed = true;
            }
            WindowScope::Baseline => {}
        }
    }

    fn event_msg(
        &mut self,
        event: &Value,
        timestamp: Known<String>,
        evidence: RawUnitRef,
    ) -> Result<(), AdapterError> {
        let payload_type = string_at(event, &["payload", "type"]).unwrap_or("");
        match payload_type {
            // Compaction marker: consumed, no visible turn, not "unsupported".
            "context_compacted" => {
                self.compaction_boundary_present = true;
                Ok(())
            }
            // Dual-envelope: response_item.message owns chat; event_msg is footprint.
            "user_message" if self.have_response_item_chat => Ok(()),
            "agent_message"
                if self.have_response_item_chat || self.have_response_item_agent_message =>
            {
                Ok(())
            }
            "user_message" => self.push_classified_frame(text_frame(
                TransportKind::DirectMessage,
                TransportRole::User,
                text_at(event, &["payload", "message"]),
                timestamp,
                evidence,
            )),
            "agent_message" => self.push_classified_frame(text_frame(
                TransportKind::AssistantMessage,
                TransportRole::Assistant,
                text_at(event, &["payload", "message"]),
                timestamp,
                evidence,
            )),
            "agent_reasoning" | "thinking" | "thinking_delta" => self.push_turn(
                TurnRole::Assistant,
                TurnKind::InternalThought,
                first_text(
                    event,
                    &[
                        ["payload", "text"].as_slice(),
                        ["payload", "message"].as_slice(),
                    ],
                ),
                timestamp,
                Known::unknown(),
                evidence,
                None,
            ),
            "token_count" => {
                self.push_usage(event, timestamp, evidence);
                Ok(())
            }
            "function_call" | "tool_call" | "mcp_tool_call" => {
                self.push_tool_turn(event, timestamp, evidence, ToolEventKind::Call)
            }
            // `mcp_tool_call_end` / `web_search_end` are the current names for
            // what this adapter first learned as `mcp_tool_call_response` /
            // `web_search_complete`. Both spellings stay accepted so old
            // archives keep parsing.
            "tool_result" | "mcp_tool_call_response" | "mcp_tool_call_end" => {
                self.push_tool_turn(event, timestamp, evidence, ToolEventKind::Result)
            }
            // Codex applies edits through this event; the payload carries the
            // whole stdout and per-file change bodies, so the turn records the
            // outcome and the files, not the diff.
            "patch_apply_end" => self.push_turn(
                TurnRole::System,
                TurnKind::SystemNote,
                patch_apply_summary(&event["payload"]),
                timestamp,
                Known::unknown(),
                evidence,
                None,
            ),
            // Codex fans out to subagents now. Without this the transcript of
            // a session that dispatched a dozen of them reads as one agent
            // working alone.
            "sub_agent_activity" => self.push_turn(
                TurnRole::System,
                TurnKind::SystemNote,
                sub_agent_summary(&event["payload"]),
                timestamp,
                Known::unknown(),
                evidence,
                None,
            ),
            "thread_goal_updated" => self.push_turn(
                TurnRole::System,
                TurnKind::SystemNote,
                thread_goal_summary(&event["payload"]),
                timestamp,
                Known::unknown(),
                evidence,
                None,
            ),
            // An interrupted turn is operator behaviour worth keeping.
            "turn_aborted" => self.push_turn(
                TurnRole::System,
                TurnKind::SystemNote,
                format!(
                    "turn aborted: {}",
                    string_at(&event["payload"], &["reason"]).unwrap_or("unknown reason")
                ),
                timestamp,
                Known::unknown(),
                evidence,
                None,
            ),
            // Thread configuration echo — consumed, carries no conversation.
            "thread_settings_applied" => Ok(()),
            "task_started"
            | "task_complete"
            | "error"
            | "notification"
            | "web_search"
            | "web_search_complete"
            | "web_search_end" => self.push_turn(
                TurnRole::System,
                TurnKind::SystemNote,
                payload_text(&event["payload"]),
                timestamp,
                Known::unknown(),
                evidence,
                None,
            ),
            _ => {
                self.unsupported_visible = true;
                self.warn(
                    WarningKind::UnsupportedVisibleEvent,
                    evidence.coverage_ordinal,
                );
                Ok(())
            }
        }
    }

    fn response_item(
        &mut self,
        event: &Value,
        timestamp: Known<String>,
        evidence: RawUnitRef,
    ) -> Result<(), AdapterError> {
        let payload = &event["payload"];
        match string_at(payload, &["type"]).unwrap_or("") {
            "message" => {
                if let Some(id) = rollout_message_id(payload) {
                    self.provider_event_ids
                        .insert(evidence.physical_ordinal, id);
                }
                let role = match string_at(payload, &["role"]).unwrap_or("system") {
                    "user" => TransportRole::User,
                    "assistant" => TransportRole::Assistant,
                    "tool" => TransportRole::Tool,
                    _ => TransportRole::System,
                };
                let text = content_text(&payload["content"]);
                // The 2026-08 Codex schema change began serializing user-run
                // shell actions and internal control payloads as ordinary
                // `role=user` input_text messages. The schema says `user`; the
                // product semantics say tool/control event, and the adapter
                // owns that normalization — see
                // `push_user_message_frames`.
                if role == TransportRole::User {
                    return self.push_user_message_frames(text, timestamp, evidence);
                }
                let kind = if role == TransportRole::Assistant {
                    TransportKind::AssistantMessage
                } else {
                    TransportKind::DirectMessage
                };
                self.push_classified_frame(text_frame(kind, role, text, timestamp, evidence))
            }
            // Agent-to-agent dispatch: `author` hands a task to `recipient`.
            // A third chat envelope, distinct from `message`, so the
            // dual-envelope suppression above does not apply and this is the
            // only place the payload survives.
            "agent_message" => {
                let content = content_text(&payload["content"]);
                let frame = TransportFrame {
                    agent: AgentKind::Codex,
                    transport_kind: TransportKind::AgentMessage,
                    timestamp,
                    payload: TransportPayload::InterAgent {
                        sender: labeled_field(&content, "Sender")
                            .or_else(|| string_at(payload, &["author"]).map(str::to_owned))
                            .unwrap_or_else(|| "unknown".to_owned()),
                        task: labeled_field(&content, "Task name")
                            .or_else(|| string_at(payload, &["recipient"]).map(str::to_owned))
                            .unwrap_or_else(|| "unknown".to_owned()),
                        message_type: labeled_field(&content, "Message Type")
                            .unwrap_or_else(|| "unknown".to_owned()),
                        content,
                    },
                    evidence,
                };
                self.push_classified_frame(frame)
            }
            "function_call" | "custom_tool_call" | "web_search_call" => {
                self.push_tool_turn(event, timestamp, evidence, ToolEventKind::Call)
            }
            "function_call_output" | "custom_tool_call_output" => {
                self.push_tool_turn(event, timestamp, evidence, ToolEventKind::Result)
            }
            "reasoning" if payload.get("encrypted_content").is_some() => {
                // A modern Codex reasoning item may carry both an encrypted
                // body and a visible summary. The logical classifier marks
                // the opaque unit as EncryptedOpaque in both cases, so the
                // boundary flag must be set regardless of summary shape.
                self.opaque_reasoning = true;
                self.warn(WarningKind::OpaqueReasoning, evidence.coverage_ordinal);
                let visible = reasoning_text_visible(payload);
                if visible.is_empty() {
                    Ok(())
                } else {
                    self.push_turn(
                        TurnRole::Assistant,
                        TurnKind::InternalThought,
                        visible,
                        timestamp,
                        Known::unknown(),
                        evidence,
                        None,
                    )
                }
            }
            "reasoning" => self.push_turn(
                TurnRole::Assistant,
                TurnKind::InternalThought,
                reasoning_text_visible(payload),
                timestamp,
                Known::unknown(),
                evidence,
                None,
            ),
            "encrypted_reasoning" => {
                self.opaque_reasoning = true;
                self.warn(WarningKind::OpaqueReasoning, evidence.coverage_ordinal);
                Ok(())
            }
            // response_item.compacted — TB footprint/context_compacted class.
            "compacted" => {
                self.compaction_boundary_present = true;
                self.consume_compaction_replay(payload, timestamp, evidence)
            }
            _ => {
                self.unsupported_visible = true;
                self.warn(
                    WarningKind::UnsupportedVisibleEvent,
                    evidence.coverage_ordinal,
                );
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_turn(
        &mut self,
        role: TurnRole,
        kind: TurnKind,
        text: String,
        timestamp: Known<String>,
        tool_name: Known<String>,
        evidence: RawUnitRef,
        frame_class: Option<FrameClass>,
    ) -> Result<(), AdapterError> {
        if text.is_empty() {
            return Ok(());
        }
        self.ensure_segment();
        let turn_idx = self.turns.len() as u64;
        let segment_id = self.segments.len().saturating_sub(1) as u32;
        self.capture_skill_markers(turn_idx, &text, &timestamp);
        self.turns.push(Turn {
            turn_idx,
            role,
            timestamp,
            kind,
            text_hash: sha256_hex(text.as_bytes()),
            text_chars: text.chars().count() as u64,
            text,
            tool_name,
            segment_id,
            raw_unit_refs: vec![evidence],
            frame_class,
        });
        Ok(())
    }

    /// Consume the frame classifier's decision into the session model. This is
    /// projection plumbing, not a second content classifier: role and lane
    /// come from the class (`turn_role` / `turn_kind`), and the class itself
    /// rides on the turn.
    fn push_classified_frame(&mut self, frame: TransportFrame) -> Result<(), AdapterError> {
        let classified = frames::classify(&frame);
        let timestamp = classified.seal.seal_ts.clone();
        let evidence = classified.origin.evidence.clone();
        let role = classified.class.turn_role();
        let class_for_turn = Some(classified.class.clone());
        match classified.class {
            FrameClass::Human { .. }
            | FrameClass::EchoSeal { .. }
            | FrameClass::AssistantFinal
            | FrameClass::InterAgent { .. } => self.push_turn(
                role,
                classified
                    .turn_kind
                    .expect("speech and inter-agent classes have a turn lane"),
                classified.content,
                timestamp,
                Known::unknown(),
                evidence,
                class_for_turn,
            ),
            FrameClass::ShellAction {
                ref cmd,
                ref result,
                // Codex reaches this arm only from the `<user_shell_command>`
                // envelope, so the executor is Human; it travels to the model
                // on `class_for_turn` below.
                executor: _,
            } => {
                let marker = shell_action_marker(cmd);
                let result = result.clone();
                self.push_turn(
                    TurnRole::Tool,
                    TurnKind::ToolCall,
                    marker.clone(),
                    timestamp.clone(),
                    Known::value("user_shell_command".to_owned()),
                    evidence.clone(),
                    class_for_turn,
                )?;
                let call_idx = self.turns.len() as u64 - 1;
                self.tools.push(ToolEvent {
                    kind: ToolEventKind::Call,
                    turn_idx: call_idx,
                    tool_name: "user_shell_command".to_owned(),
                    correlation_id: Known::unknown(),
                    payload_hash: sha256_hex(marker.as_bytes()),
                    payload_bytes: marker.len() as u64,
                    raw_unit_refs: vec![evidence.clone()],
                });
                if !result.text.is_empty() {
                    self.push_turn(
                        TurnRole::Tool,
                        TurnKind::ToolResult,
                        result.text.clone(),
                        timestamp,
                        Known::value("user_shell_command".to_owned()),
                        evidence.clone(),
                        None,
                    )?;
                    let result_idx = self.turns.len() as u64 - 1;
                    self.tools.push(ToolEvent {
                        kind: ToolEventKind::Result,
                        turn_idx: result_idx,
                        tool_name: "user_shell_command".to_owned(),
                        correlation_id: Known::unknown(),
                        payload_hash: result.hash,
                        payload_bytes: result.text.len() as u64,
                        raw_unit_refs: vec![evidence],
                    });
                }
                Ok(())
            }
            // Replayed history is referenced by the context epoch
            // (`consume_compaction_replay`), never re-emitted as speech.
            FrameClass::Inject {
                kind: InjectKind::CompactionReplay,
            } => Ok(()),
            FrameClass::Inject { .. } | FrameClass::LineageMeta { .. } => self.push_turn(
                role,
                classified
                    .turn_kind
                    .expect("metadata classes have a turn kind"),
                classified.content,
                timestamp,
                Known::unknown(),
                evidence,
                class_for_turn,
            ),
        }
    }

    fn consume_compaction_replay(
        &mut self,
        event_or_payload: &Value,
        timestamp: Known<String>,
        evidence: RawUnitRef,
    ) -> Result<(), AdapterError> {
        let payload = event_or_payload.get("payload").unwrap_or(event_or_payload);
        // Every compaction record is one context epoch of THIS conversation
        // the boundary is recorded even when no history is replayed.
        let trigger = string_at(payload, &["reason"])
            .map_or_else(Known::unknown, |value| Known::value(value.to_owned()));
        let mut epoch = ContextEpochRef {
            compaction_index: self.context_epochs.len() as u32,
            summary_provenance: evidence.evidence_event_id.clone(),
            replacement_refs: Vec::new(),
            trigger,
            first_turn_after: None,
        };
        if let Some(history) = payload.get("replacement_history").and_then(Value::as_array) {
            for item in history {
                let content = serde_json::to_string(item)
                    .map_err(|error| AdapterError::new("assemble", error.to_string()))?;
                let frame = TransportFrame {
                    agent: AgentKind::Codex,
                    transport_kind: TransportKind::InjectedContext,
                    timestamp: timestamp.clone(),
                    payload: TransportPayload::Inject {
                        tag: "compacted.replacement_history".to_owned(),
                        content,
                    },
                    evidence: evidence.clone(),
                };
                let classified = frames::classify(&frame);
                epoch.replacement_refs.push(classified.content_hash.clone());
                if self.seen_replay_hashes.insert(classified.content_hash) {
                    self.push_classified_frame(frame)?;
                }
            }
        }
        self.context_epochs.push((epoch, evidence.physical_ordinal));
        Ok(())
    }

    /// Record that this window contains evidence we could not read.
    fn note_opaque_window(&mut self, bytes: &[u8]) {
        let prefix = String::from_utf8_lossy(bytes);
        if crate::engine::truncated_record_is_tool_call(&prefix)
            && !self.window_workdirs.contains(&WorkdirEvidence::Opaque)
        {
            self.window_workdirs.push(WorkdirEvidence::Opaque);
        }
    }

    fn push_tool_turn(
        &mut self,
        event: &Value,
        timestamp: Known<String>,
        evidence: RawUnitRef,
        kind: ToolEventKind,
    ) -> Result<(), AdapterError> {
        let payload = &event["payload"];
        if kind == ToolEventKind::Call {
            for workdir in tool_call_workdirs(payload) {
                if !self.window_workdirs.contains(&workdir) {
                    self.window_workdirs.push(workdir);
                }
            }
        }
        let correlation_raw = string_at(payload, &["call_id"])
            .or_else(|| string_at(payload, &["id"]))
            .map(str::to_owned);
        let explicit_name = string_at(payload, &["name"])
            .or_else(|| string_at(payload, &["tool_name"]))
            .map(str::to_owned);
        let name = explicit_name
            .or_else(|| {
                correlation_raw
                    .as_ref()
                    .and_then(|call_id| self.tool_names.get(call_id).cloned())
            })
            .or_else(|| {
                (string_at(payload, &["type"]) == Some("web_search_call"))
                    .then(|| "web_search".to_owned())
            })
            .unwrap_or_else(|| "unknown_tool".to_owned());
        if kind == ToolEventKind::Call
            && let Some(call_id) = &correlation_raw
        {
            self.tool_names.insert(call_id.clone(), name.clone());
        }
        let correlation = known_string(correlation_raw.as_deref());
        let body = match kind {
            ToolEventKind::Call => payload.get("arguments").or_else(|| payload.get("input")),
            ToolEventKind::Result => payload.get("output"),
        }
        .map(value_text)
        .unwrap_or_else(|| payload_text(payload));
        let turn_kind = if kind == ToolEventKind::Call {
            TurnKind::ToolCall
        } else {
            TurnKind::ToolResult
        };
        // An agent shell call carries its class; the body stays the recorded
        // arguments, so text hash and canonical fingerprint do not move. The
        // output record is joined into that class by `call_id`.
        let shell_class = match kind {
            ToolEventKind::Call => agent_shell_command(&name, payload)
                .map(|command| agent_shell_action(command, String::new())),
            ToolEventKind::Result => {
                if let Some(call_idx) = correlation_raw
                    .as_ref()
                    .and_then(|call_id| self.shell_calls.remove(call_id))
                {
                    self.pair_shell_result(call_idx, &body);
                }
                None
            }
        };
        let awaits_result = shell_class.is_some();
        let turns_before = self.turns.len();
        self.push_turn(
            TurnRole::Tool,
            turn_kind,
            body.clone(),
            timestamp,
            Known::value(name.clone()),
            evidence.clone(),
            shell_class,
        )?;
        if awaits_result
            && self.turns.len() > turns_before
            && let Some(call_id) = &correlation_raw
        {
            self.shell_calls.insert(call_id.clone(), turns_before);
        }
        let turn_idx = self.turns.len() as u64 - 1;
        self.tools.push(ToolEvent {
            kind,
            turn_idx,
            tool_name: name,
            correlation_id: correlation,
            payload_hash: sha256_hex(body.as_bytes()),
            payload_bytes: body.len() as u64,
            raw_unit_refs: vec![evidence],
        });
        Ok(())
    }

    /// Join an output record to the agent shell call it answers.
    ///
    /// The class minted at the call holds an empty result until its `call_id`
    /// comes back; outputs of parallel calls need not be adjacent. Then the
    /// class holds both halves and the output turn stays the class-less
    /// `ToolResult` twin `fold_shell_results` skips. Only the class changes.
    fn pair_shell_result(&mut self, call_idx: usize, output: &str) {
        let Some(call) = self.turns.get_mut(call_idx) else {
            return;
        };
        let cmd = match &call.frame_class {
            Some(FrameClass::ShellAction { cmd, .. }) => cmd.clone(),
            _ => return,
        };
        call.frame_class = Some(agent_shell_action(cmd, output.to_owned()));
    }

    /// Classify a `role=user` message body before it reaches the turn stream.
    ///
    /// A plain human message passes through byte-identical to the legacy
    /// path. A body carrying reserved Codex control envelopes (see
    /// [`match_envelope_open`]) is split: a plain `echo` envelope is an
    /// operator utterance sealed at the envelope timestamp (`UserMsg`);
    /// every other `<user_shell_command>` block becomes a `ToolCall` marker
    /// (`$ cmd`) followed by a `ToolResult` holding the whole envelope
    /// verbatim, each with a registered [`ToolEvent`]; control envelopes
    /// (`codex_internal_context`, `INSTRUCTIONS`, …) become
    /// `System`/`SystemNote` turns, and any genuine human prose around them
    /// survives as `UserMsg` turns in order. The substrate keeps the full
    /// result; projections filter on frame kind, so reclassified envelopes
    /// vanish from `--conversation` while full extraction retains them.
    fn push_user_message_frames(
        &mut self,
        text: String,
        timestamp: Known<String>,
        evidence: RawUnitRef,
    ) -> Result<(), AdapterError> {
        let Some(frames) = normalize_user_envelopes(&text, &timestamp, &evidence) else {
            // Fast path: no envelope anywhere — emit the original body
            // unchanged so ordinary messages keep byte-identical hashes.
            return self.push_classified_frame(text_frame(
                TransportKind::DirectMessage,
                TransportRole::User,
                text,
                timestamp,
                evidence,
            ));
        };
        for frame in frames {
            self.push_classified_frame(frame)?;
        }
        Ok(())
    }

    fn push_usage(&mut self, event: &Value, timestamp: Known<String>, evidence: RawUnitRef) {
        let info = &event["payload"]["info"];
        let model = string_at(info, &["model"])
            .or_else(|| string_at(event, &["payload", "model"]))
            .or_else(|| known_value(&self.model));
        let provider = string_at(info, &["provider"])
            .or_else(|| string_at(event, &["payload", "provider"]))
            .unwrap_or("openai");
        let cost = reported_cost(info);
        let mut emitted = false;

        for (field, semantics) in [
            ("total_token_usage", CounterSemantics::Cumulative),
            ("last_token_usage", CounterSemantics::Delta),
            ("token_usage", CounterSemantics::Snapshot),
        ] {
            if let Some(tokens) = info.get(field).filter(|value| value.is_object()) {
                self.usage.push(usage_event(
                    provider,
                    model,
                    tokens,
                    if emitted {
                        Known::unknown()
                    } else {
                        cost.clone()
                    },
                    timestamp.clone(),
                    semantics,
                    evidence.clone(),
                ));
                emitted = true;
            }
        }

        // Older snapshots flatten token components directly into `info`.
        if !emitted && has_usage_component(info) {
            self.usage.push(usage_event(
                provider,
                model,
                info,
                cost,
                timestamp,
                CounterSemantics::Snapshot,
                evidence,
            ));
        }
    }

    fn capture_skill_markers(&mut self, turn_idx: u64, text: &str, timestamp: &Known<String>) {
        for token in text.split_whitespace() {
            let trimmed = token.trim_matches(|c: char| {
                !c.is_alphanumeric() && c != '/' && c != '-' && c != '_' && c != '$'
            });
            let name = trimmed
                .strip_prefix("/vc-")
                .map(|v| format!("vc-{v}"))
                .or_else(|| trimmed.strip_prefix("$vc-").map(|v| format!("vc-{v}")))
                .or_else(|| trimmed.starts_with("vc-").then(|| trimmed.to_owned()));
            if let Some(skill_name) = name.filter(|name| name.len() > 3)
                && !self
                    .skills
                    .iter()
                    .any(|skill| skill.turn_idx == turn_idx && skill.skill_name == skill_name)
            {
                self.skills.push(SkillInvocation {
                    turn_idx,
                    skill_name,
                    payload_hash: sha256_hex(text.as_bytes()),
                    payload_bytes: text.len() as u64,
                    first_invoked_at: timestamp.clone(),
                });
            }
        }
    }

    fn ensure_segment(&mut self) {
        if self.segments.is_empty() {
            self.segments.push(SegmentDraft {
                cwd: self.current_cwd.clone(),
                scope_root: None,
                branch: self.current_branch.clone(),
                started_at: self.segment_started_at.clone(),
                ended_at: Known::unknown(),
                start_turn: 0,
                scope_conflict: false,
                scope_unattributed: self.turn_cwd_withheld,
                scope_workdirs: Vec::new(),
            });
        }
    }

    fn close_segment(&mut self, ended_at: Known<String>) {
        if let Some(segment) = self.segments.last_mut() {
            segment.ended_at = ended_at;
        }
    }

    /// Merge adjacent finalized turn windows with identical effective scope so
    /// per-`turn_context` windowing never multiplies the session's segment
    /// count on its own. Returns the merged drafts plus the old→new index
    /// remap used to retarget `Turn::segment_id`.
    fn merge_scope_windows(drafts: &[SegmentDraft]) -> (Vec<SegmentDraft>, Vec<u32>) {
        let mut merged: Vec<SegmentDraft> = Vec::new();
        let mut remap = Vec::with_capacity(drafts.len());
        for draft in drafts {
            let mergeable = matches!(
                merged.last(),
                Some(last)
                    if last.cwd == draft.cwd
                        && last.scope_root == draft.scope_root
                        && last.branch == draft.branch
                        && last.scope_conflict == draft.scope_conflict
                        && last.scope_unattributed == draft.scope_unattributed
            );
            if mergeable {
                if let Some(last) = merged.last_mut() {
                    last.ended_at = draft.ended_at.clone();
                    for workdir in &draft.scope_workdirs {
                        if !last.scope_workdirs.contains(workdir) {
                            last.scope_workdirs.push(workdir.clone());
                        }
                    }
                }
                remap.push(merged.len().saturating_sub(1) as u32);
            } else {
                remap.push(merged.len() as u32);
                merged.push(draft.clone());
            }
        }
        (merged, remap)
    }

    fn observe_skip(
        &mut self,
        unit: &ClassifiedUnit,
        reason: SkippedReason,
        visible: bool,
        boundary: UnitBoundary,
    ) {
        let kind = match reason {
            SkippedReason::UnknownPayloadType => WarningKind::UnknownPayloadType,
            SkippedReason::Malformed => WarningKind::MalformedUnit,
            SkippedReason::Oversized => WarningKind::OversizedUnit,
            SkippedReason::EncryptedOpaque => WarningKind::OpaqueReasoning,
            SkippedReason::Unsupported => WarningKind::UnsupportedVisibleEvent,
            SkippedReason::CompactionReplay | SkippedReason::DuplicateBody => return,
        };
        self.warn(kind, unit.ordinal);
        if boundary == UnitBoundary::UnterminatedTail {
            self.malformed_tail = true;
            self.visible_lost |= visible;
            self.warn(WarningKind::UnterminatedTail, unit.ordinal);
        }
        if matches!(reason, SkippedReason::Malformed | SkippedReason::Oversized) && visible {
            self.visible_lost = true;
        }
        if visible
            && matches!(
                reason,
                SkippedReason::UnknownPayloadType | SkippedReason::Unsupported
            )
        {
            self.unsupported_visible = true;
        }
    }

    fn warn(&mut self, kind: WarningKind, ordinal: u64) {
        if let Some(warning) = self
            .warnings
            .iter_mut()
            .find(|warning| warning.kind == kind)
        {
            warning.count += 1;
            warning.first_ordinal = warning.first_ordinal.min(ordinal);
        } else {
            self.warnings.push(CoverageWarning {
                kind,
                count: 1,
                first_ordinal: ordinal,
            });
        }
    }

    fn finish(mut self, classified: Vec<ClassifiedUnit>) -> Result<UnvalidatedParse, AdapterError> {
        // Take this before `finalize_window` stamps the open window and
        // before `finish` drops the empty draft a closing `turn_context`
        // leaves behind. That draft starts at the current turn count, so a
        // later tool call has no earlier message in this window to re-scope.
        // A window that already holds turns is still open.
        let open_turn_window = match self.segments.last() {
            Some(segment) => self.turns.len() as u64 > segment.start_turn,
            None => !self.turns.is_empty(),
        };
        self.finalize_window();
        if let Some(last) = self.segments.last_mut() {
            last.ended_at = self.ended_at.clone();
        }
        let mut consumed = Vec::new();
        let mut skipped = Vec::new();
        for unit in classified {
            match unit.disposition {
                ClassifiedDisposition::Consumed { kind } => consumed.push(ConsumedUnit {
                    ordinal: unit.ordinal,
                    kind,
                    evidence: unit.evidence,
                }),
                ClassifiedDisposition::Skipped { reason, visible } => skipped.push(SkippedUnit {
                    ordinal: unit.ordinal,
                    bytes: unit.evidence.original_bytes,
                    reason,
                    visible,
                    evidence: unit.evidence,
                }),
            }
        }
        self.warnings.sort_by_key(|warning| warning.first_ordinal);
        let warnings = self.warnings;
        let status = ParseStatus {
            visible_completeness: if self.visible_lost || self.malformed_tail {
                VisibleCompleteness::PartialVisible
            } else {
                VisibleCompleteness::CompleteVisible
            },
            boundary_flags: BoundaryFlags {
                opaque_reasoning_present: self.opaque_reasoning,
                unsupported_visible_event: self.unsupported_visible,
                compaction_boundary_present: self.compaction_boundary_present,
                open_turn_window,
            },
            malformed_tail_present: self.malformed_tail,
            visible_event_lost: self.visible_lost,
        };
        let coverage = CoverageReport::with_raw_line_count(
            self.read.units.len() as u64,
            consumed.len() as u64 + skipped.len() as u64,
            consumed,
            skipped,
            warnings,
            status,
        );
        let provenance = Provenance {
            agent: AgentKind::Codex,
            model: self.model,
            cli_version: self.cli_version,
            cwd: self.cwd,
            branch: self.branch,
            started_at: self.started_at,
            ended_at: self.ended_at,
            original_source_hash: self.read.source_hash.clone(),
            original_source_bytes: self.read.source_bytes,
        };
        let mut model = SessionModel::new(self.session_id, provenance, coverage);
        if let Some(conversation) = self.conversation {
            model.conversation = conversation;
        }
        // Epochs learn their first following turn once the turn stream is
        // final: the boundary's own record carries no turn.
        let mut context_epochs = Vec::with_capacity(self.context_epochs.len());
        for (mut epoch, boundary_ordinal) in self.context_epochs {
            epoch.first_turn_after = self
                .turns
                .iter()
                .find(|turn| {
                    turn.raw_unit_refs
                        .iter()
                        .any(|reference| reference.physical_ordinal > boundary_ordinal)
                })
                .map(|turn| turn.turn_idx);
            context_epochs.push(epoch);
        }
        model.context_epochs = context_epochs;
        model.provider_event_ids = self.provider_event_ids;
        model.turns = self.turns;
        model.tool_events = self.tools;
        model.usage_events = self.usage;
        model.skill_invocations = self.skills;
        if !model.turns.is_empty() {
            let (drafts, remap) = Self::merge_scope_windows(&self.segments);
            for turn in &mut model.turns {
                if let Some(mapped) = remap.get(turn.segment_id as usize) {
                    turn.segment_id = *mapped;
                }
            }
            model.segments = drafts
                .into_iter()
                .enumerate()
                .filter_map(|(id, segment)| {
                    let end = model.turns.len() as u64 - 1;
                    // A conflict window is mixed by construction. Otherwise
                    // cwd/branch are constant inside a Codex segment (the
                    // effective scope was resolved per turn window), so the
                    // verdict is homogeneous-or-unknown.
                    let scope_status = if segment.scope_conflict {
                        ScopeStatus::MixedCandidate
                    } else if segment.scope_unattributed {
                        ScopeStatus::Unattributed
                    } else {
                        ScopeStatus::from_evidence(
                            match &segment.cwd {
                                Known::Value(cwd) => Some(cwd.as_str()),
                                Known::Unknown(_) => None,
                            },
                            match &segment.branch {
                                Known::Value(branch) => Some(branch.as_str()),
                                Known::Unknown(_) => None,
                            },
                        )
                    };
                    (segment.start_turn <= end).then_some(Segment {
                        segment_id: id as u32,
                        cwd: segment.cwd,
                        scope_root: segment.scope_root,
                        branch: segment.branch,
                        started_at: segment.started_at,
                        ended_at: segment.ended_at,
                        turn_range: TurnRange {
                            start: segment.start_turn,
                            end,
                        },
                        scope_status,
                        scope_conflict: segment.scope_conflict,
                        scope_workdirs: segment.scope_workdirs,
                    })
                })
                .collect();
            for index in 0..model.segments.len() {
                let next = model
                    .segments
                    .get(index + 1)
                    .map(|s| s.turn_range.start - 1)
                    .unwrap_or(model.turns.len() as u64 - 1);
                model.segments[index].turn_range.end = next;
            }
        }
        Ok(UnvalidatedParse::from_model(model))
    }
}

fn string_at<'a>(value: &'a Value, path: &[&str]) -> Option<&'a str> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str()
}
fn text_at(value: &Value, path: &[&str]) -> String {
    string_at(value, path).unwrap_or("").to_owned()
}
fn first_text(value: &Value, paths: &[&[&str]]) -> String {
    paths
        .iter()
        .find_map(|path| string_at(value, path))
        .unwrap_or("")
        .to_owned()
}
fn known_string(value: Option<&str>) -> Known<String> {
    value
        .filter(|v| !v.is_empty())
        .map(|v| Known::value(v.to_owned()))
        .unwrap_or_else(Known::unknown)
}
fn known_value(value: &Known<String>) -> Option<&str> {
    match value {
        Known::Value(value) => Some(value),
        Known::Unknown(_) => None,
    }
}
fn known_u64(value: Option<&Value>) -> Known<u64> {
    value
        .and_then(Value::as_u64)
        .map(Known::value)
        .unwrap_or_else(Known::unknown)
}
fn reported_cost(info: &Value) -> Known<ReportedCost> {
    match info.get("reported_cost").or_else(|| info.get("cost")) {
        Some(Value::Object(cost)) => match (
            cost.get("amount").and_then(Value::as_f64),
            cost.get("currency").and_then(Value::as_str),
        ) {
            (Some(amount), Some(currency)) => Known::value(ReportedCost {
                amount,
                currency: currency.to_owned(),
            }),
            _ => Known::unknown(),
        },
        Some(Value::Number(amount)) => amount.as_f64().map_or_else(Known::unknown, |amount| {
            Known::value(ReportedCost {
                amount,
                currency: string_at(info, &["currency"]).unwrap_or("USD").to_owned(),
            })
        }),
        _ => info
            .get("cost_usd")
            .and_then(Value::as_f64)
            .map_or_else(Known::unknown, |amount| {
                Known::value(ReportedCost {
                    amount,
                    currency: "USD".to_owned(),
                })
            }),
    }
}
fn has_usage_component(value: &Value) -> bool {
    [
        "input_tokens",
        "output_tokens",
        "reasoning_output_tokens",
        "cached_input_tokens",
        "cache_creation_tokens",
    ]
    .iter()
    .any(|key| value.get(*key).and_then(Value::as_u64).is_some())
}
fn usage_event(
    provider: &str,
    model: Option<&str>,
    tokens: &Value,
    cost: Known<ReportedCost>,
    timestamp: Known<String>,
    counter_semantics: CounterSemantics,
    evidence: RawUnitRef,
) -> UsageEvent {
    UsageEvent {
        provider: provider.to_owned(),
        model: known_string(model),
        tokens: TokenComponents {
            input: known_u64(tokens.get("input_tokens")),
            output: known_u64(tokens.get("output_tokens")),
            reasoning: known_u64(tokens.get("reasoning_output_tokens")),
            cache_read: known_u64(tokens.get("cached_input_tokens")),
            cache_creation: known_u64(tokens.get("cache_creation_tokens")),
        },
        cost,
        timestamp,
        span: Known::unknown(),
        counter_semantics,
        evidence,
    }
}
fn value_text(value: &Value) -> String {
    value
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_default())
}
fn payload_text(payload: &Value) -> String {
    ["message", "text", "content", "error", "query", "result"]
        .iter()
        .find_map(|key| payload.get(*key))
        .map(value_text)
        .unwrap_or_else(|| value_text(payload))
}
/// `patch_apply_end` carries stdout plus a per-file change map whose bodies
/// are whole file contents. The transcript keeps the outcome and the paths;
/// the diff itself lives in the repository, not in a session record.
fn patch_apply_summary(payload: &Value) -> String {
    let outcome = match payload.get("success").and_then(Value::as_bool) {
        Some(true) => "ok",
        Some(false) => "failed",
        None => "unknown",
    };
    let mut summary = match payload.get("changes").and_then(Value::as_object) {
        Some(changes) if !changes.is_empty() => {
            let mut paths: Vec<&str> = changes.keys().map(String::as_str).collect();
            paths.sort_unstable();
            format!("patch apply {outcome}: {}", paths.join(", "))
        }
        _ => format!("patch apply {outcome}"),
    };
    if let Some(stderr) = payload.get("stderr").and_then(Value::as_str)
        && let Some(first) = stderr.lines().find(|line| !line.trim().is_empty())
    {
        summary.push_str(" — ");
        summary.push_str(first.trim());
    }
    summary
}

/// One line per subagent lifecycle event: enough to see the fan-out shape of
/// a session without carrying the child's own transcript.
fn sub_agent_summary(payload: &Value) -> String {
    let kind = string_at(payload, &["kind"]).unwrap_or("activity");
    match string_at(payload, &["agent_path"]) {
        Some(path) => format!("subagent {kind}: {path}"),
        None => format!("subagent {kind}"),
    }
}

/// The goal objective is operator intent stated in prose — the single most
/// retrievable thing in the payload.
fn thread_goal_summary(payload: &Value) -> String {
    match string_at(payload, &["goal", "objective"]) {
        Some(objective) => format!("thread goal: {objective}"),
        None => "thread goal updated".to_owned(),
    }
}

fn text_frame(
    transport_kind: TransportKind,
    role: TransportRole,
    content: String,
    timestamp: Known<String>,
    evidence: RawUnitRef,
) -> TransportFrame {
    TransportFrame {
        agent: AgentKind::Codex,
        transport_kind,
        timestamp,
        payload: TransportPayload::Text { role, content },
        evidence,
    }
}

fn labeled_field(content: &str, label: &str) -> Option<String> {
    content.lines().find_map(|line| {
        line.trim()
            .strip_prefix(label)
            .and_then(|tail| tail.strip_prefix(':'))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    })
}

/// Extract the command payload from a Codex `user_shell_command` envelope.
///
/// This parser is deliberately narrower than a shell parser: the Codex
/// envelope is the grammar boundary, and only a complete `<command>` element
/// is admitted. Malformed envelopes fail closed to a placeholder marker; the
/// envelope body itself is still retained as the tool result.
fn user_shell_command(body: &str) -> Option<&str> {
    let command = body.split_once("<command>")?.1;
    let command = command.split_once("</command>")?.0.trim();
    (!command.is_empty()).then_some(command)
}

/// The command an agent tool call runs, when the call is a shell execution.
///
/// Read verbatim from the record, never re-guessed from the body text:
/// - `exec` (code-mode `custom_tool_call`): the script in `input` — what
///   actually ran; the `tools.exec_command` calls inside it stay in it.
/// - `exec_command`: the `cmd` argument.
/// - `shell` / `shell_command` / `container.exec`: the `command` argument,
///   a string or an argv array.
///
/// `None` for every other tool (`apply_patch`, `write_stdin`, MCP calls, …)
/// and for a shell call whose record names no command.
fn agent_shell_command(name: &str, payload: &Value) -> Option<String> {
    let command = match name {
        "exec" => payload
            .get("input")
            .and_then(Value::as_str)
            .map(str::to_owned),
        "exec_command" => string_at(&call_arguments(payload)?, &["cmd"]).map(str::to_owned),
        "shell" | "shell_command" | "container.exec" => {
            match call_arguments(payload)?.get("command")? {
                Value::String(command) => Some(command.clone()),
                Value::Array(argv) => argv_command_line(argv),
                _ => None,
            }
        }
        _ => None,
    }?;
    let command = command.trim();
    (!command.is_empty()).then(|| command.to_owned())
}

/// `arguments` as an object: Codex writes them as a JSON string, older
/// rollouts as an inline object.
fn call_arguments(payload: &Value) -> Option<Value> {
    match payload.get("arguments")? {
        Value::String(raw) => serde_json::from_str(raw).ok(),
        object @ Value::Object(_) => Some(object.clone()),
        _ => None,
    }
}

/// A recorded argv as one command line, every word kept and quoted where the
/// shell would split it (`["bash", "-lc", "cargo test"]` ->
/// `bash -lc 'cargo test'`). No word is dropped: which part is "the command"
/// is the reader's call, not the parser's.
fn argv_command_line(argv: &[Value]) -> Option<String> {
    let words = argv
        .iter()
        .map(|word| word.as_str().map(shell_word))
        .collect::<Option<Vec<_>>>()?;
    Some(words.join(" "))
}

fn shell_word(word: &str) -> String {
    let plain = !word.is_empty()
        && word.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    '-' | '_' | '.' | '/' | ':' | '=' | '@' | '%' | '+' | ','
                )
        });
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The agent's shell action, built here instead of by `frames::classify`.
///
/// Reuse would be wrong: `# codex` turns echo promotion on for the operator's
/// `<user_shell_command>` echo bus, and the classifier applies that rule per
/// agent, not per transport. An agent's own `echo …` would come back as
/// `EchoSeal` — operator speech minted from an agent run. A function or
/// custom tool call is the agent's tool lane, so the executor is `Agent` by
/// transport, never by reading the command.
fn agent_shell_action(cmd: String, result: String) -> FrameClass {
    FrameClass::ShellAction {
        cmd,
        result: Retained {
            chars: result.chars().count() as u64,
            hash: sha256_hex(result.as_bytes()),
            text: result,
        },
        executor: ShellExecutor::Agent,
    }
}

fn shell_action_marker(command: &str) -> String {
    let first_line = command
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(str::trim)
        .unwrap_or("user_shell_command (malformed)");
    let continuation = command.lines().skip(1).any(|line| !line.trim().is_empty());
    format!("$ {first_line}{}", if continuation { " …" } else { "" })
}

/// Typed, whole-envelope opening-tag matcher.
///
/// Returns `(tag, is_tool, closes_on_same_line)` when the trimmed line is a
/// complete opening tag for a known envelope: `<tag>` or `<tag attrs…>`,
/// optionally terminated by the matching `</tag>` on the same line. A line
/// where the tag is followed by same-line prose is NOT an envelope — that is
/// a human mentioning the literal tag, and it stays in the conversation.
fn match_envelope_open(trimmed: &str) -> Option<(&'static str, bool, bool)> {
    if !trimmed.starts_with('<') {
        return None;
    }
    let candidates = std::iter::once(("user_shell_command", true)).chain(
        frames_rules::rules_for(AgentKind::Codex)
            .inject_tags
            .iter()
            .map(|rule| (rule.tag, false)),
    );
    for (tag, is_tool) in candidates {
        let after = match trimmed[1..].strip_prefix(tag) {
            Some(after) => after,
            None => continue,
        };
        // The character after the tag name must terminate or extend the tag
        // (`>` or whitespace before attributes) — `<user_shell_commandX>`
        // must not match.
        let attrs_ok = match after.chars().next() {
            Some('>') => true,
            Some(c) if c.is_whitespace() => true,
            _ => false,
        };
        if !attrs_ok {
            continue;
        }
        // The opening tag must close on this line.
        let Some(gt) = after.find('>') else { continue };
        let tail = after[gt + 1..].trim();
        if tail.is_empty() {
            return Some((tag, is_tool, false));
        }
        let close = format!("</{tag}>");
        if tail.ends_with(close.as_str()) {
            return Some((tag, is_tool, true));
        }
        // Opening tag followed by same-line prose: human mention, not an
        // envelope.
    }
    None
}

/// Split a `role=user` message body into prose and whole-envelope segments.
///
/// Line-anchored and fence-aware: an envelope starts only at a line that is a
/// complete opening tag (see [`match_envelope_open`]) outside a markdown code
/// fence, and runs through the line holding its matching close tag. Inline
/// mentions of the literal tag never match. An unterminated envelope runs to
/// the end of the message — fail closed: leaking a shell result is worse than
/// over-classifying a malformed envelope.
fn normalize_user_envelopes(
    text: &str,
    timestamp: &Known<String>,
    evidence: &RawUnitRef,
) -> Option<Vec<TransportFrame>> {
    fn push_envelope(
        output: &mut Vec<TransportFrame>,
        tag: &'static str,
        is_shell: bool,
        body: String,
        timestamp: &Known<String>,
        evidence: &RawUnitRef,
    ) {
        let payload = if is_shell {
            TransportPayload::Shell {
                command: user_shell_command(&body)
                    .unwrap_or("user_shell_command (malformed)")
                    .to_owned(),
                result: body,
            }
        } else {
            TransportPayload::Inject {
                tag: tag.to_owned(),
                content: body,
            }
        };
        output.push(TransportFrame {
            agent: AgentKind::Codex,
            transport_kind: if is_shell {
                TransportKind::UserShellCommand
            } else {
                TransportKind::InjectedContext
            },
            timestamp: timestamp.clone(),
            payload,
            evidence: evidence.clone(),
        });
    }

    let mut output = Vec::new();
    let mut prose = String::new();
    let mut open: Option<(&'static str, bool, String)> = None;
    let mut in_fence = false;
    let mut saw_envelope = false;
    for line in text.lines() {
        if let Some((tag, _, body)) = open.as_mut() {
            body.push_str(line);
            body.push('\n');
            if line.trim() == format!("</{tag}>") {
                let (tag, is_shell, body) = open.take().expect("open envelope");
                push_envelope(&mut output, tag, is_shell, body, timestamp, evidence);
            }
            continue;
        }
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            prose.push_str(line);
            prose.push('\n');
            continue;
        }
        if !in_fence && let Some((tag, is_shell, closes_inline)) = match_envelope_open(trimmed) {
            saw_envelope = true;
            if !prose.trim().is_empty() {
                output.push(text_frame(
                    TransportKind::DirectMessage,
                    TransportRole::User,
                    std::mem::take(&mut prose).trim().to_owned(),
                    timestamp.clone(),
                    evidence.clone(),
                ));
            } else {
                prose.clear();
            }
            let mut body = String::from(line);
            body.push('\n');
            if closes_inline {
                push_envelope(&mut output, tag, is_shell, body, timestamp, evidence);
            } else {
                open = Some((tag, is_shell, body));
            }
            continue;
        }
        prose.push_str(line);
        prose.push('\n');
    }
    if let Some((tag, is_shell, body)) = open.take() {
        push_envelope(&mut output, tag, is_shell, body, timestamp, evidence);
    }
    if !prose.trim().is_empty() {
        output.push(text_frame(
            TransportKind::DirectMessage,
            TransportRole::User,
            prose.trim().to_owned(),
            timestamp.clone(),
            evidence.clone(),
        ));
    }
    saw_envelope.then_some(output)
}

pub fn rollout_message_id(payload: &Value) -> Option<String> {
    string_at(payload, &["id"])
        .filter(|id| !id.is_empty())
        .map(|id| sha256_hex(id.as_bytes()))
}

/// Classify a chat record retained by the bounded rollout reader. Selection,
/// scope tracking and resource limits belong to that reader.
pub fn classify_rollout_chat(
    payload: &Value,
    role: TransportRole,
    fallback: bool,
    evidence: RawUnitRef,
) -> Vec<frames::ClassifiedFrame> {
    let text = if fallback {
        text_at(payload, &["message"])
    } else {
        content_text(&payload["content"])
    };
    let timestamp = Known::unknown();
    if !fallback
        && role == TransportRole::User
        && let Some(frames) = normalize_user_envelopes(&text, &timestamp, &evidence)
    {
        return frames.iter().map(frames::classify).collect();
    }
    let kind = if role == TransportRole::Assistant {
        TransportKind::AssistantMessage
    } else {
        TransportKind::DirectMessage
    };
    vec![frames::classify(&text_frame(
        kind, role, text, timestamp, evidence,
    ))]
}

fn content_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .or_else(|| item.get("text").and_then(Value::as_str).map(str::to_owned))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => value_text(content),
    }
}
fn reasoning_text_visible(payload: &Value) -> String {
    payload
        .get("summary")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        RawUnitReader, ReaderPolicy, SourceArtifact, SourceFraming, ValidatedParse, validate_parse,
    };
    use std::path::Path;
    use std::time::Instant;

    fn parse(bytes: &[u8], id: &str) -> SessionModel {
        let source = SourceHandle::new(
            AgentKind::Codex,
            id,
            Some(id.to_owned()),
            vec![
                SourceArtifact::memory("rollout.jsonl", bytes.to_vec(), SourceFraming::JsonLines)
                    .unwrap(),
            ],
        )
        .unwrap();
        let read = RawUnitReader::new(ReaderPolicy::default())
            .read(&source)
            .unwrap();
        let adapter = CodexAdapter;
        let classified = adapter.classify(&source, &read).unwrap();
        let ValidatedParse::Session(parsed) = validate_parse(
            adapter
                .assemble(&source, &read, classified)
                .expect("Codex assembly"),
        )
        .expect("Codex kernel validation") else {
            panic!("session")
        };
        parsed.into_model()
    }

    fn parse_with_unit_cap(bytes: &[u8], id: &str, max_unit_bytes: usize) -> SessionModel {
        let source = SourceHandle::new(
            AgentKind::Codex,
            id,
            Some(id.to_owned()),
            vec![
                SourceArtifact::memory("rollout.jsonl", bytes.to_vec(), SourceFraming::JsonLines)
                    .unwrap(),
            ],
        )
        .unwrap();
        let policy = ReaderPolicy {
            max_unit_bytes,
            ..ReaderPolicy::default()
        };
        let read = RawUnitReader::new(policy).read(&source).unwrap();
        let adapter = CodexAdapter;
        let classified = adapter.classify(&source, &read).unwrap();
        let ValidatedParse::Session(parsed) = validate_parse(
            adapter
                .assemble(&source, &read, classified)
                .expect("Codex assembly"),
        )
        .expect("Codex kernel validation") else {
            panic!("session")
        };
        parsed.into_model()
    }

    /// An over-cap tool call is drained, never parsed, so its workdir never
    /// reaches the window. Leaving the window looking clean kept the baseline
    /// cwd on the surrounding messages — a foreign workdir leaking into the
    /// parent project. The bounded index reader already fails closed here;
    /// the full-parser lane must not disagree with it.
    #[test]
    fn an_oversized_tool_call_makes_its_window_unattributed() {
        let oversized = format!(
            r#"{{"timestamp":"2026-07-13T00:00:03Z","type":"response_item","payload":{{"type":"function_call","name":"shell","arguments":"{}"}}}}"#,
            "x".repeat(2048)
        );
        let bytes = [
            r#"{"timestamp":"2026-07-13T00:00:00Z","type":"session_meta","payload":{"id":"33333333-3333-4333-8333-333333333333","timestamp":"2026-07-13T00:00:00Z","cwd":"/repo/alpha","model":"gpt-test"}}"#,
            r#"{"timestamp":"2026-07-13T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/repo/alpha","model":"gpt-test"}}"#,
            r#"{"timestamp":"2026-07-13T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Run something big."}}"#,
            &oversized,
            r#"{"timestamp":"2026-07-13T00:00:04Z","type":"event_msg","payload":{"type":"agent_message","message":"Done."}}"#,
        ]
        .join("\n")
            + "\n";

        let model = parse_with_unit_cap(
            bytes.as_bytes(),
            "33333333-3333-4333-8333-333333333333",
            512,
        );

        assert!(
            model
                .segments
                .iter()
                .any(|segment| segment.scope_status == ScopeStatus::Unattributed),
            "an unreadable tool call must leave its window unattributed, got {:?}",
            model
                .segments
                .iter()
                .map(|segment| segment.scope_status)
                .collect::<Vec<_>>()
        );
    }

    /// The session join let `MixedCandidate` outrank
    /// `Unattributed`, so an ordinary branch switch in one checkout erased a
    /// window whose evidence this host could not place — and handed the
    /// session the one status that no longer refuses attribution.
    #[test]
    fn branch_drift_does_not_hide_an_unattributed_window() {
        let oversized = format!(
            r#"{{"timestamp":"2026-07-13T00:00:03Z","type":"response_item","payload":{{"type":"function_call","name":"shell","arguments":"{}"}}}}"#,
            "x".repeat(2048)
        );
        let bytes = [
            r#"{"timestamp":"2026-07-13T00:00:00Z","type":"session_meta","payload":{"id":"44444444-4444-4444-8444-444444444444","timestamp":"2026-07-13T00:00:00Z","cwd":"/repo/alpha","model":"gpt-test"}}"#,
            r#"{"timestamp":"2026-07-13T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/repo/alpha","branch":"main","model":"gpt-test"}}"#,
            r#"{"timestamp":"2026-07-13T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Run something big."}}"#,
            &oversized,
            r#"{"timestamp":"2026-07-13T00:00:05Z","type":"turn_context","payload":{"turn_id":"t2","cwd":"/repo/alpha","branch":"feature","model":"gpt-test"}}"#,
            r#"{"timestamp":"2026-07-13T00:00:06Z","type":"event_msg","payload":{"type":"user_message","message":"Now on the feature branch."}}"#,
        ]
        .join("\n")
            + "\n";

        let model = parse_with_unit_cap(
            bytes.as_bytes(),
            "44444444-4444-4444-8444-444444444444",
            512,
        );
        assert!(
            model
                .segments
                .iter()
                .any(|segment| segment.scope_status == ScopeStatus::Unattributed),
            "fixture must carry an unattributed window: {:?}",
            model.segments
        );
        assert_eq!(
            model.scope_status(),
            ScopeStatus::Unattributed,
            "branch drift must not outrank unplaceable evidence"
        );
    }

    /// A malformed tool call never becomes a `Value` either, so its workdir
    /// is just as invisible as an over-cap one. Only the oversized case was
    /// routed through the opaque path, so a truncated envelope carrying the
    /// window's only foreign workdir left the window looking clean and the
    /// surrounding messages kept the baseline cwd.
    #[test]
    fn a_malformed_tool_call_makes_its_window_unattributed() {
        // Under the cap, but unparseable: the envelope is cut mid-record.
        let malformed = concat!(
            r#"{"timestamp":"2026-07-13T00:00:03Z","type":"response_item","payload":"#,
            r#"{"type":"function_call","name":"shell","arguments":"{\"workdir\":\"/repo/beta\""#
        );
        let bytes = [
            r#"{"timestamp":"2026-07-13T00:00:00Z","type":"session_meta","payload":{"id":"44444444-4444-4444-8444-444444444444","timestamp":"2026-07-13T00:00:00Z","cwd":"/repo/alpha","model":"gpt-test"}}"#,
            r#"{"timestamp":"2026-07-13T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/repo/alpha","model":"gpt-test"}}"#,
            r#"{"timestamp":"2026-07-13T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Run something."}}"#,
            malformed,
            r#"{"timestamp":"2026-07-13T00:00:04Z","type":"event_msg","payload":{"type":"agent_message","message":"Done."}}"#,
        ]
        .join("\n")
            + "\n";

        let model = parse(bytes.as_bytes(), "44444444-4444-4444-8444-444444444444");

        assert!(
            model
                .segments
                .iter()
                .any(|segment| segment.scope_status == ScopeStatus::Unattributed),
            "an unreadable tool call must leave its window unattributed, got {:?}",
            model
                .segments
                .iter()
                .map(|segment| segment.scope_status)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn minimal_oracle_and_explicit_source() {
        let bytes = include_bytes!("../../../../tests/fixtures/parser_engine/codex/minimal.jsonl");
        let model = parse(bytes, "11111111-1111-4111-8111-111111111111");
        assert_eq!(model.turns.len(), 2);
        assert_eq!(model.turns[0].role, TurnRole::User);
        assert_eq!(model.coverage.raw_line_count, 4);
        assert_eq!(model.coverage.skipped_count, 0);
    }

    /// Two `turn_context` records with no turn between them used to leave a
    /// zero-turn window. `finish` derives each window's end from the NEXT
    /// window's start, so that window ended one turn before it began and
    /// kernel validation rejected an otherwise parseable rollout outright.
    #[test]
    fn consecutive_turn_contexts_do_not_break_an_otherwise_parseable_rollout() {
        let bytes = concat!(
            r#"{"timestamp":"2026-07-13T00:00:00Z","type":"session_meta","payload":{"id":"22222222-2222-4222-8222-222222222222","timestamp":"2026-07-13T00:00:00Z","cwd":"/repo/alpha","model":"gpt-test"}}"#,
            "\n",
            r#"{"timestamp":"2026-07-13T00:00:01Z","type":"turn_context","payload":{"turn_id":"t1","cwd":"/repo/alpha","model":"gpt-test"}}"#,
            "\n",
            r#"{"timestamp":"2026-07-13T00:00:02Z","type":"event_msg","payload":{"type":"user_message","message":"Work in alpha."}}"#,
            "\n",
            r#"{"timestamp":"2026-07-13T00:00:03Z","type":"turn_context","payload":{"turn_id":"t2","cwd":"/repo/beta","model":"gpt-test"}}"#,
            "\n",
            r#"{"timestamp":"2026-07-13T00:00:04Z","type":"turn_context","payload":{"turn_id":"t3","cwd":"/repo/gamma","model":"gpt-test"}}"#,
            "\n",
            r#"{"timestamp":"2026-07-13T00:00:05Z","type":"event_msg","payload":{"type":"user_message","message":"Now work in gamma."}}"#,
            "\n",
        )
        .as_bytes();

        // `parse` panics on kernel validation failure — surviving it IS the
        // assertion this finding is about.
        let model = parse(bytes, "22222222-2222-4222-8222-222222222222");
        assert_eq!(model.turns.len(), 2);
        for segment in &model.segments {
            assert!(
                segment.turn_range.end >= segment.turn_range.start,
                "a window must not end before it starts: {:?}",
                segment.turn_range
            );
        }
        // The superseded `beta` context never held a turn; the last context
        // before the turn is the one that scopes it.
        let scopes: Vec<Option<&str>> = model
            .segments
            .iter()
            .map(|segment| match &segment.cwd {
                Known::Value(cwd) => Some(cwd.as_str()),
                Known::Unknown(_) => None,
            })
            .collect();
        assert!(
            !scopes.contains(&Some("/repo/beta")),
            "a context with no turn must not become a segment: {scopes:?}"
        );
    }

    #[test]
    fn adapter_contains_no_discovery_or_subprocess_path() {
        let source = include_str!("codex.rs")
            .split("#[cfg(test)]")
            .next()
            .expect("production adapter prefix");
        for forbidden in [
            "read_dir",
            "walkdir",
            "glob(",
            "Command::new",
            "std::process",
            ".codex/sessions",
        ] {
            assert!(
                !source.contains(forbidden),
                "Codex adapter must accept an explicit SourceHandle, found {forbidden}"
            );
        }
    }

    #[test]
    fn usage_opaque_tools_segments_and_skips_are_typed() {
        let bytes = br#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/a","model":"gpt-5"}}
{"timestamp":"2026-01-01T00:00:01Z","type":"turn_context","payload":{"cwd":"/b","branch":"main"}}
{"timestamp":"2026-01-01T00:00:02Z","type":"response_item","payload":{"type":"function_call","name":"shell","call_id":"c1","arguments":"{}"}}
{"timestamp":"2026-01-01T00:00:03Z","type":"response_item","payload":{"type":"encrypted_reasoning","encrypted_content":"opaque"}}
{"timestamp":"2026-01-01T00:00:04Z","type":"event_msg","payload":{"type":"token_count","info":{"total_token_usage":{"input_tokens":10,"cached_input_tokens":4,"output_tokens":3,"reasoning_output_tokens":2}}}}
"#;
        let model = parse(bytes, "s1");
        assert_eq!(model.tool_events.len(), 1);
        assert_eq!(model.usage_events.len(), 1);
        assert!(
            model
                .coverage
                .status
                .boundary_flags
                .opaque_reasoning_present
        );
        assert_eq!(
            model.coverage.status.visible_completeness,
            VisibleCompleteness::CompleteVisible
        );
        assert_eq!(
            model.usage_events[0].counter_semantics,
            CounterSemantics::Cumulative
        );
    }

    #[test]
    fn evidence_ids_are_append_and_relocation_stable_and_mutation_scoped() {
        let base =
            include_bytes!("../../../../tests/fixtures/parser_engine/contract/identity_base.jsonl");
        let appended = include_bytes!(
            "../../../../tests/fixtures/parser_engine/contract/identity_append.jsonl"
        );
        let mutated = include_bytes!(
            "../../../../tests/fixtures/parser_engine/contract/identity_mutated.jsonl"
        );
        let ids = |bytes: &[u8]| {
            let model = parse(bytes, "0d3adbe6-1111-7000-8000-000000000001");
            let physical = model.coverage.raw_line_count;
            model
                .coverage
                .consumed
                .into_iter()
                .filter(|unit| unit.ordinal <= physical)
                .map(|u| u.evidence.evidence_event_id)
                .collect::<Vec<_>>()
        };
        let base_ids = ids(base);
        let append_ids = ids(appended);
        let mutation_ids = ids(mutated);
        assert_eq!(base_ids, append_ids[..base_ids.len()]);
        assert_eq!(
            base_ids
                .iter()
                .zip(mutation_ids.iter())
                .filter(|(a, b)| a != b)
                .count(),
            1
        );
        assert!(base_ids.iter().all(|id| !id.contains('/')));
    }

    /// Substitute a filesystem path into a JSONL fixture: a Windows path is
    /// `C:\Users\user\...`, and pasting it raw into a JSON string literal produces
    /// invalid escapes (`\U`), so the record silently fails to parse.
    fn json_path(path: &Path) -> String {
        let quoted = Value::String(path.display().to_string()).to_string();
        quoted[1..quoted.len() - 1].to_string()
    }

    fn temp_repo(label: &str) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("aicx-codex-scope-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join(".git")).expect("temp repo git dir");
        root
    }

    /// 60b7-shaped: the session baseline stays `olive` in every turn_context,
    /// but one turn window runs its executable tool calls with an explicit
    /// foreign workdir. The whole window — including the message BEFORE the
    /// first tool call — takes the workdir's repo scope.
    ///
    /// The scope lands in `scope_root`, NOT in `cwd`: `cwd` is what the
    /// rollout recorded and feeds the canonical fingerprint, while the repo
    /// root is this host's resolution of the workdir and must stay out of it.
    #[test]
    fn tool_call_workdir_rescopes_the_whole_turn_window() {
        let fleet = temp_repo("fleet");
        // Identities are canonical, so the stamped scope is the canonical
        // root (a temp dir is commonly reached through a symlink).
        let fleet_str = std::fs::canonicalize(&fleet)
            .unwrap_or_else(|_| fleet.clone())
            .to_string_lossy()
            .into_owned();
        let template = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"olive opening question"}]}}
{"timestamp":"2026-01-01T00:02:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:02:05Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Biore fleet task"}]}}
{"timestamp":"2026-01-01T00:02:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"const r = await tools.exec_command({cmd:\"npm test\",\"workdir\":\"@FLEET@\"});"}}
{"timestamp":"2026-01-01T00:03:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"fleet summary"}]}}
{"timestamp":"2026-01-01T00:04:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:04:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"back to olive"}]}}
"#;
        let bytes = template.replace("@FLEET@", &json_path(&fleet));
        let model = parse(bytes.as_bytes(), "s1");
        assert_eq!(model.segments.len(), 3, "{:?}", model.segments);
        let seg_cwds: Vec<Option<&str>> = model
            .segments
            .iter()
            .map(|segment| known_value(&segment.cwd))
            .collect();
        assert_eq!(
            seg_cwds,
            vec![
                Some("/sessions/olive"),
                Some("/sessions/olive"),
                Some("/sessions/olive")
            ],
            "the recorded baseline is a fact and is never overwritten"
        );
        let seg_scopes: Vec<Option<&str>> = model
            .segments
            .iter()
            .map(|segment| segment.scope_root.as_deref())
            .collect();
        assert_eq!(
            seg_scopes,
            vec![None, Some(fleet_str.as_str()), None],
            "the resolved repo identity rides the non-canonical field"
        );
        // Every recorded cwd is `olive`, so a session verdict
        // read from `cwd` alone called this one checkout with no drift.
        assert_eq!(
            model.scope_status(),
            ScopeStatus::MixedCandidate,
            "a session that worked in two checkouts is not one with no drift"
        );
        let fleet_window_turns: Vec<&Turn> = model
            .turns
            .iter()
            .filter(|turn| turn.segment_id == 1)
            .collect();
        assert!(
            fleet_window_turns
                .iter()
                .any(|turn| turn.text.contains("Biore fleet task")),
            "message before the first tool call shares the window scope"
        );
        let _ = std::fs::remove_dir_all(&fleet);
    }

    /// A tool call appended into the current window re-scopes messages that
    /// are already in it. The window stays open until the next `turn_context`.
    #[test]
    fn an_unclosed_turn_window_stays_open_until_the_next_turn_context() {
        let open = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"DECISION: preserve the olive claim in src/olive.rs"}]}}
"#;
        let model = parse(open.as_bytes(), "s1");
        assert!(
            model.coverage.status.boundary_flags.open_turn_window,
            "a message with no following turn_context can still be rescoped"
        );
        let closed = format!(
            "{open}{{\"timestamp\":\"2026-01-01T00:02:00Z\",\"type\":\"turn_context\",\"payload\":{{\"cwd\":\"/sessions/olive\"}}}}\n"
        );
        let model = parse(closed.as_bytes(), "s1");
        assert!(
            !model.coverage.status.boundary_flags.open_turn_window,
            "the next turn_context closes the window that held the message"
        );
    }

    /// A readable tool call is a turn, so a window whose only record is one
    /// still opens its own segment: the next `turn_context` does not replace
    /// its draft, and `finish` keeps it even as the rollout's last window.
    /// Its foreign workdir must reach the session verdict either way.
    #[test]
    fn a_window_whose_only_record_is_a_readable_call_keeps_its_scope() {
        let fleet = temp_repo("fleet-call-only");
        let fleet_str = std::fs::canonicalize(&fleet)
            .unwrap_or_else(|_| fleet.clone())
            .to_string_lossy()
            .into_owned();
        let template = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"olive opening question"}]}}
{"timestamp":"2026-01-01T00:02:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:02:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"await tools.exec_command({cmd:\"ls\",\"workdir\":\"@FLEET@\"});"}}
{"timestamp":"2026-01-01T00:03:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:03:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"back to olive"}]}}
{"timestamp":"2026-01-01T00:04:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:04:10Z","type":"response_item","payload":{"type":"function_call","name":"shell","call_id":"c2","arguments":"{\"command\":[\"ls\"],\"workdir\":\"@FLEET_ARG@\"}"}}
"#;
        // `arguments` is JSON inside a JSON string, so the path is escaped twice.
        let once = json_path(&fleet);
        let quoted = Value::String(once.clone()).to_string();
        let bytes = template
            .replace("@FLEET_ARG@", &quoted[1..quoted.len() - 1])
            .replace("@FLEET@", &once);
        let model = parse(bytes.as_bytes(), "s1");
        let seg_scopes: Vec<Option<&str>> = model
            .segments
            .iter()
            .map(|segment| segment.scope_root.as_deref())
            .collect();
        assert_eq!(
            seg_scopes,
            vec![
                None,
                Some(fleet_str.as_str()),
                None,
                Some(fleet_str.as_str())
            ],
            "a call-only window keeps its segment, mid-rollout and last: {:?}",
            model.segments
        );
        assert_eq!(model.scope_status(), ScopeStatus::MixedCandidate);
        let _ = std::fs::remove_dir_all(&fleet);
    }

    /// Two explicit workdirs resolving to two real repo roots inside one turn
    /// window: mixed/unattributed, never guessed into either project.
    #[test]
    fn conflicting_workdirs_mark_the_window_mixed() {
        let repo_a = temp_repo("conflict-a");
        let repo_b = temp_repo("conflict-b");
        let template = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"const a = await tools.exec_command({cmd:\"ls\",\"workdir\":\"@A@\"});"}}
{"timestamp":"2026-01-01T00:01:20Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c2","input":"const b = await tools.exec_command({cmd:\"ls\",\"workdir\":\"@B@\"});"}}
{"timestamp":"2026-01-01T00:02:00Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"worked in two repos"}]}}
"#;
        let bytes = template
            .replace("@A@", &json_path(&repo_a))
            .replace("@B@", &json_path(&repo_b));
        let model = parse(bytes.as_bytes(), "s1");
        assert_eq!(model.segments.len(), 1, "{:?}", model.segments);
        assert!(model.segments[0].scope_conflict);
        assert_eq!(model.segments[0].scope_status, ScopeStatus::MixedCandidate);
        assert_eq!(model.segments[0].scope_root, None);
        // The recorded baseline is a fact of the rollout; the conflict is a
        // judgement about this disk and lives in `scope_conflict` only.
        assert_eq!(known_value(&model.segments[0].cwd), Some("/sessions/olive"));
        // Both workdirs survive as recorded evidence, so a privacy filter can
        // still judge the checkouts that caused the conflict.
        let recorded: Vec<String> = [&repo_a, &repo_b]
            .iter()
            .map(|repo| recorded_workdir(&repo.to_string_lossy(), None))
            .collect();
        assert_eq!(model.segments[0].scope_workdirs, recorded);
        let _ = std::fs::remove_dir_all(&repo_a);
        let _ = std::fs::remove_dir_all(&repo_b);
    }

    fn canonical_of(bytes: &[u8], id: &str) -> String {
        let source = SourceHandle::new(
            AgentKind::Codex,
            id,
            Some(id.to_owned()),
            vec![
                SourceArtifact::memory("rollout.jsonl", bytes.to_vec(), SourceFraming::JsonLines)
                    .unwrap(),
            ],
        )
        .unwrap();
        let read = RawUnitReader::new(ReaderPolicy::default())
            .read(&source)
            .unwrap();
        let adapter = CodexAdapter;
        let classified = adapter.classify(&source, &read).unwrap();
        let ValidatedParse::Session(parsed) =
            validate_parse(adapter.assemble(&source, &read, classified).unwrap()).unwrap()
        else {
            panic!("session")
        };
        crate::engine::canonical_fingerprint(&parsed).expect("canonical fingerprint")
    }

    /// The canonical fingerprint is a function of the source bytes, not of
    /// the disk they are parsed on. The same rollout is parsed before and
    /// after the checkouts its workdirs name exist: the scope verdicts flip
    /// (unattributed → conflict, baseline → nested checkout) and so does the
    /// model's segmentation, but the canonical projection must not move.
    #[test]
    fn scope_verdicts_never_move_the_canonical_fingerprint() {
        let base =
            std::env::temp_dir().join(format!("aicx-codex-canonical-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let parent = base.join("parent");
        let nested = parent.join("nested");
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        for dir in [&nested, &repo_a, &repo_b] {
            std::fs::create_dir_all(dir).expect("scratch dir");
        }
        std::fs::create_dir_all(parent.join(".git")).expect("parent checkout");
        let template = r#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"@PARENT@"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"@PARENT@"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"start in parent"}]}}
{"timestamp":"2026-01-01T00:02:00Z","type":"turn_context","payload":{"cwd":"@PARENT@"}}
{"timestamp":"2026-01-01T00:02:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c1","input":"await tools.exec_command({cmd:\"ls\",\"workdir\":\"@NESTED@\"});"}}
{"timestamp":"2026-01-01T00:02:20Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"inside nested"}]}}
{"timestamp":"2026-01-01T00:03:00Z","type":"turn_context","payload":{"cwd":"@PARENT@"}}
{"timestamp":"2026-01-01T00:03:10Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c2","input":"await tools.exec_command({cmd:\"ls\",\"workdir\":\"@A@\"});"}}
{"timestamp":"2026-01-01T00:03:20Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"c3","input":"await tools.exec_command({cmd:\"ls\",\"workdir\":\"@B@\"});"}}
{"timestamp":"2026-01-01T00:03:30Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"two repos"}]}}
{"timestamp":"2026-01-01T00:04:00Z","type":"turn_context","payload":{"cwd":"@PARENT@"}}
{"timestamp":"2026-01-01T00:04:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"back in parent"}]}}
"#;
        let bytes = template
            .replace("@PARENT@", &json_path(&parent))
            .replace("@NESTED@", &json_path(&nested))
            .replace("@A@", &json_path(&repo_a))
            .replace("@B@", &json_path(&repo_b));

        let before_model = parse(bytes.as_bytes(), "s1");
        let before = canonical_of(bytes.as_bytes(), "s1");

        for dir in [&nested, &repo_a, &repo_b] {
            std::fs::create_dir_all(dir.join(".git")).expect("checkout marker");
        }
        let after_model = parse(bytes.as_bytes(), "s1");
        let after = canonical_of(bytes.as_bytes(), "s1");

        assert!(
            after_model
                .segments
                .iter()
                .any(|segment| segment.scope_conflict),
            "the scenario must actually flip a verdict: {:?}",
            after_model.segments
        );
        assert_ne!(
            before_model.segments.len(),
            after_model.segments.len(),
            "the scenario must actually move the model's segmentation"
        );
        assert_eq!(before, after, "disk state moved the canonical fingerprint");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// Turn windows never multiply segments on their own: repeated
    /// turn_context records with one homogeneous scope merge back into the
    /// single segment the session had before windowing.
    #[test]
    fn homogeneous_windows_merge_back_into_one_segment() {
        let bytes = br#"{"timestamp":"2026-01-01T00:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:01:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"first question"}]}}
{"timestamp":"2026-01-01T00:02:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:02:10Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"first answer"}]}}
{"timestamp":"2026-01-01T00:03:00Z","type":"turn_context","payload":{"cwd":"/sessions/olive"}}
{"timestamp":"2026-01-01T00:03:10Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"second question"}]}}
"#;
        let model = parse(bytes, "s1");
        assert_eq!(model.segments.len(), 1, "{:?}", model.segments);
        assert_eq!(known_value(&model.segments[0].cwd), Some("/sessions/olive"));
        assert!(model.turns.iter().all(|turn| turn.segment_id == 0));
    }

    #[test]
    #[ignore = "requires an external performance fixture"]
    fn private_large_rollout_stays_below_two_seconds_and_stable() {
        let path = Path::new(
            "/Users/user/.codex/sessions/2026/04/10/rollout-2026-04-10T17-42-48-fade4d2d-0000-7000-8000-37cf7ec7a51d.jsonl",
        );
        let run = || {
            let artifact =
                SourceArtifact::validated_file("rollout.jsonl", path, SourceFraming::JsonLines)
                    .unwrap();
            let source = SourceHandle::new(
                AgentKind::Codex,
                "fade4d2d-0000-7000-8000-37cf7ec7a51d",
                Some("fade4d2d-0000-7000-8000-37cf7ec7a51d".to_owned()),
                vec![artifact],
            )
            .unwrap();
            let started = Instant::now();
            let read = RawUnitReader::new(ReaderPolicy::default())
                .read(&source)
                .expect("large rollout bounded read");
            let adapter = CodexAdapter;
            let classified = adapter
                .classify(&source, &read)
                .expect("large rollout classification");
            validate_parse(
                adapter
                    .assemble(&source, &read, classified)
                    .expect("large rollout assembly"),
            )
            .expect("large rollout validation");
            started.elapsed()
        };
        let _warmup = run();
        let first = run();
        let second = run();
        assert!(first.as_millis() <= 2_000, "first run: {first:?}");
        assert!(second.as_millis() <= 2_000, "second run: {second:?}");
        let slower = first.max(second).as_nanos() as f64;
        let faster = first.min(second).as_nanos() as f64;
        assert!(
            slower / faster <= 1.25,
            "run drift: {first:?} vs {second:?}"
        );
        eprintln!(
            "{{\"first_ms\":{},\"second_ms\":{},\"threshold_ms\":2000}}",
            first.as_millis(),
            second.as_millis()
        );
    }
}
