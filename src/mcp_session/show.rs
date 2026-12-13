//! Single-session open/extract path behind `aicx_session`.
//!
//! Separated from `mcp_session::mod` in Wave A `A0` so session resolution,
//! single-path metadata, and pagination live in a disjoint file from session
//! listing and continuity.

use std::collections::BTreeSet;
use std::path::Path;

use aicx_parser::engine::{
    EngineError, MIN_HUMAN_UTTERANCES, MIN_VISIBLE_TURNS, RefusalEvidence, RefusalReason,
};
use serde::Serialize;
use serde_json::json;

use crate::extraction::conversation::{apply_projection, project_conversation, spec_for_user_only};
use crate::extraction::{CollapseStubKind, ConversationMessage, MessageKind};
use crate::privacy_gate::PrivacyGate;
use crate::session_catalog::{
    self, AgentKind, CatalogCandidateSummary, CatalogError, CatalogIoStats, MatchKind,
    PhysicalLookup, ResolvedSource,
};
use crate::sessions::{self, SessionInfo};

use super::{SessionListItem, SessionSurfaceError, parse_optional_agent, session_item};

/// Default page size of the conversation markdown, in Unicode scalar values.
///
/// A conservative **starting design target**, not a published ChatGPT or
/// Voice limit: 20,000 chars is roughly 5k–10k tokens of mixed prose/code,
/// small enough for one text or Voice turn to read comfortably. It must be
/// verified empirically against ChatGPT Voice before it is treated as tuned.
pub const DEFAULT_SESSION_PAGE_CHARS: usize = 20_000;

/// Hard per-response cap of the conversation markdown, in Unicode scalar
/// values.
///
/// Derived from the OpenAI Secure MCP Tunnel's documented 10 MiB
/// (10,485,760 bytes) serialized-envelope limit: 1,000,000 chars is at most
/// 4,000,000 UTF-8 bytes, and even worst-case JSON escaping of control
/// characters (`\u00XX`, 6 bytes per char) stays at 6,000,000 bytes, leaving
/// headroom for framing, `message_map` and metadata. A larger request is
/// served up to this cap with `has_more`, `next_offset` and
/// `page_limit_reason: "envelope_cap"` — never silently truncated.
pub const MAX_SESSION_PAGE_CHARS: usize = 1_000_000;

/// Hex length of `prefix_digest` (128-bit truncated BLAKE3).
pub const PREFIX_DIGEST_HEX_LEN: usize = 32;

/// Body-less provenance of one conversation message whose rendered block
/// intersects the returned window. `char_start`/`char_len` address the block
/// (heading + body) in the full canonical markdown, in Unicode scalar values.
#[derive(Debug, Clone, Serialize)]
pub struct MessageMapEntry {
    pub index: usize,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    pub role: String,
    pub char_start: usize,
    pub char_len: usize,
    pub repo_project: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub message_kind: MessageKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub collapse_stub_kind: Option<CollapseStubKind>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ConversationPayload {
    pub message_count: usize,
    /// Provider-tagged identity of the conversation (W2-R1): Claude
    /// `session_id`, Codex tree `session_id` / `thread_id` /
    /// `forked_from_id` / `parent_thread_id`. The store id is a handle.
    pub conversation: aicx_parser::engine::ProviderConversationRef,
    /// Structural scope of the whole session, from its segments' recorded
    /// cwd and branch, the checkout their explicit tool-call workdirs
    /// resolved to (`scope_root`), and each segment's own verdict, where
    /// `unattributed` outranks `mixed_candidate`. The emitted grammar is
    /// `ScopeStatus::ALL`; `docs/OUTPUT_PROJECTION_CONTRACT.md` declares it.
    pub scope_status: aicx_parser::engine::ScopeStatus,
    /// Compaction boundaries inside the session (epochs, never sources).
    pub context_epochs: usize,
    /// Window start in chars of the canonical markdown.
    pub offset: usize,
    pub returned_chars: usize,
    pub total_chars: usize,
    pub has_more: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
    /// `has_more || offset > 0`: this response is not the whole conversation.
    pub truncated: bool,
    /// Why the window ended before `total_chars`: `"max_chars"` (requested or
    /// default page size) or `"envelope_cap"` ([`MAX_SESSION_PAGE_CHARS`]).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_limit_reason: Option<&'static str>,
    /// BLAKE3 (32 hex) of session identity + `user_only` + markdown chars
    /// `[0, offset + returned_chars)`. Pass it back with the next page.
    pub prefix_digest: String,
    /// The caller's `prefix_digest` no longer matches chars `[0, offset)`:
    /// earlier content changed (rewrite, compaction, dedupe or redaction
    /// shift), so pages cannot be stitched.
    pub prefix_changed: bool,
    /// Pages fetched so far cannot be combined with this one; restart from
    /// offset 0. Set together with `prefix_changed`.
    pub restart_required: bool,
    pub message_map: Vec<MessageMapEntry>,
    /// Timeline entries visible after the privacy filter, before projection.
    pub timeline_entries: usize,
    /// Timeline entries removed by the projection spec (`user_only` axis).
    pub projection_excluded: usize,
    /// Class-proven tool actions kept out of the speech view.
    pub shell_actions_dropped: usize,
    pub harness_noise_dropped: usize,
    pub exact_short_duplicates_dropped: usize,
    /// Distinct hidden checkouts whose frames were withheld (count only).
    pub privacy_hidden_scopes: usize,
    /// Secrets are redacted before offsets, spans and digests are computed.
    pub redaction_enabled: bool,
    /// The returned window of the canonical conversation markdown.
    pub markdown: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionShowPayload {
    pub ok: bool,
    pub session: SessionListItem,
    pub matched_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub substitution: Option<String>,
    pub catalog_candidates: usize,
    pub catalog_files_opened: usize,
    pub catalog_body_reads: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conversation: Option<ConversationPayload>,
    pub warnings: Vec<String>,
}

pub struct ShowSessionRequest<'a> {
    pub user_home: &'a Path,
    pub aicx_home: &'a Path,
    pub session: &'a str,
    pub agent: Option<&'a str>,
    pub conversation: bool,
    pub user_only: bool,
    /// Window start in chars (Unicode scalar values) of the canonical markdown.
    pub offset: usize,
    /// Page size in chars; `None` means [`DEFAULT_SESSION_PAGE_CHARS`].
    /// `Some(0)` is rejected; values above [`MAX_SESSION_PAGE_CHARS`] are capped.
    pub max_chars: Option<usize>,
    /// Conscious full fetch, capped at [`MAX_SESSION_PAGE_CHARS`].
    pub full: bool,
    /// Required when `offset > 0`: the previous page's `prefix_digest`.
    pub prefix_digest: Option<&'a str>,
}

/// Validated paging intent.
#[derive(Debug, Clone, Copy)]
struct PageRequest<'a> {
    offset: usize,
    limit: usize,
    /// True when `limit` is [`MAX_SESSION_PAGE_CHARS`] because of the cap
    /// (full fetch or an over-cap `max_chars`).
    limit_is_envelope_cap: bool,
    prefix_digest: Option<&'a str>,
}

fn page_request<'a>(req: &ShowSessionRequest<'a>) -> Result<PageRequest<'a>, SessionSurfaceError> {
    let invalid = |kind: &str, message: &str| {
        SessionSurfaceError::invalid(
            kind,
            message,
            json!({
                "session": req.session,
                "offset": req.offset,
                "max_chars": req.max_chars,
                "full": req.full,
                "prefix_digest": req.prefix_digest,
                "conversation": req.conversation,
            }),
        )
    };
    if !req.conversation
        && (req.offset > 0 || req.max_chars.is_some() || req.full || req.prefix_digest.is_some())
    {
        return Err(invalid(
            "conflicting_page_params",
            "offset, max_chars, full and prefix_digest page the conversation; they require conversation=true",
        ));
    }
    if req.full && (req.offset > 0 || req.max_chars.is_some() || req.prefix_digest.is_some()) {
        return Err(invalid(
            "conflicting_page_params",
            "full=true is a whole-conversation fetch; it cannot be combined with offset, max_chars or prefix_digest",
        ));
    }
    if req.max_chars == Some(0) {
        return Err(invalid(
            "invalid_max_chars",
            "max_chars must be at least 1; use full=true for a full fetch",
        ));
    }
    if let Some(digest) = req.prefix_digest
        && (digest.len() != PREFIX_DIGEST_HEX_LEN
            || !digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    {
        return Err(invalid(
            "invalid_prefix_digest",
            "prefix_digest must be the 32 lowercase hex chars returned with the previous page",
        ));
    }
    if req.offset == 0 && req.prefix_digest.is_some() {
        return Err(invalid(
            "conflicting_page_params",
            "prefix_digest verifies chars before offset; it requires offset > 0",
        ));
    }
    if req.offset > 0 && req.prefix_digest.is_none() {
        return Err(invalid(
            "prefix_digest_required",
            "offset > 0 requires the prefix_digest returned with the previous page, so an earlier-content change cannot go unnoticed",
        ));
    }
    let (limit, limit_is_envelope_cap) = if req.full {
        (MAX_SESSION_PAGE_CHARS, true)
    } else {
        let requested = req.max_chars.unwrap_or(DEFAULT_SESSION_PAGE_CHARS);
        if requested > MAX_SESSION_PAGE_CHARS {
            (MAX_SESSION_PAGE_CHARS, true)
        } else {
            (requested, false)
        }
    };
    Ok(PageRequest {
        offset: req.offset,
        limit,
        limit_is_envelope_cap,
        prefix_digest: req.prefix_digest,
    })
}

pub fn show_session(
    req: ShowSessionRequest<'_>,
) -> Result<SessionShowPayload, SessionSurfaceError> {
    if req.session.trim().is_empty() {
        return Err(SessionSurfaceError::invalid(
            "invalid_session_reference",
            "session id is empty",
            json!({ "session": req.session }),
        ));
    }
    let page = page_request(&req)?;
    let gate = PrivacyGate::load(req.aicx_home, req.user_home).map_err(|error| {
        SessionSurfaceError::Internal {
            message: format!("privacy policy: {error}"),
        }
    })?;
    let (hit, stats) = resolve_session_across_agents(req.user_home, req.session, req.agent, &gate)?;
    let VisibleHit {
        agent,
        resolved,
        info,
        metadata_warning,
    } = hit;
    let live_paths = BTreeSet::new();
    let mut warnings = Vec::new();
    warnings.extend(metadata_warning);
    let conversation = if req.conversation {
        Some(extract_conversation(
            ExtractRequest {
                resolved: &resolved,
                agent,
                user_only: req.user_only,
                gate: &gate,
                query: req.session,
                requested_agent: req.agent,
                scanned: stats.metadata_candidates,
                page,
            },
            &mut warnings,
        )?)
    } else {
        None
    };
    Ok(SessionShowPayload {
        ok: true,
        session: session_item(info, &live_paths),
        matched_by: format!("{:?}", resolved.matched_by),
        substitution: resolved.substitution_notice.clone(),
        catalog_candidates: stats.metadata_candidates,
        catalog_files_opened: stats.files_opened,
        catalog_body_reads: stats.body_reads,
        conversation,
        warnings,
    })
}

/// One privacy-admitted resolution: the catalog source plus metadata read
/// from that exact file.
struct VisibleHit {
    agent: AgentKind,
    resolved: ResolvedSource,
    info: SessionInfo,
    metadata_warning: Option<String>,
}

/// Privacy-admitted ambiguity candidate (hidden candidates never get here).
struct VisibleCandidate {
    agent: AgentKind,
    summary: CatalogCandidateSummary,
    info: SessionInfo,
    metadata_warning: Option<String>,
}

#[derive(Default)]
struct PhaseOutcome {
    hits: Vec<VisibleHit>,
    candidates: Vec<VisibleCandidate>,
}

impl PhaseOutcome {
    fn visible(&self) -> usize {
        self.hits.len() + self.candidates.len()
    }
}

/// Two-phase resolution across every root of every agent in scope.
///
/// Phase P asks every catalog for a physical answer (source coordinates and
/// the headers of matching files only). Phase F — the full bounded header
/// probe — runs only when Phase P left zero visible candidates. Neither
/// phase stops at the first root that answers: `sessions` and
/// `archived_sessions` (or the two omp/agy stores) are equal peers, and a
/// duplicate across them is ambiguity, never first-root shadowing.
///
/// Every hit and every ambiguity candidate passes
/// [`PrivacyGate::admits_session`] on its own single-file metadata BEFORE it
/// is counted, so a hidden candidate behaves exactly like an absent one.
/// `CatalogIoStats` are summed across both phases and every root.
fn resolve_session_across_agents(
    user_home: &Path,
    query: &str,
    agent: Option<&str>,
    gate: &PrivacyGate,
) -> Result<(VisibleHit, CatalogIoStats), SessionSurfaceError> {
    let requested = parse_optional_agent(agent)?;
    let agents: Vec<AgentKind> = requested
        .map(|agent| vec![agent])
        .unwrap_or_else(|| AgentKind::ALL.to_vec());
    let mut stats = CatalogIoStats::default();
    let mut catalogs = Vec::new();
    for agent in agents {
        for root in crate::source_path::provider_roots(agent, user_home) {
            if matches!(agent, AgentKind::Copilot | AgentKind::Omp | AgentKind::Agy) {
                match root.try_exists() {
                    Ok(false) => continue,
                    Ok(true) => {}
                    Err(error) => {
                        return Err(catalog_error(
                            agent,
                            CatalogError::Io {
                                path: root,
                                message: error.to_string(),
                            },
                            stats.metadata_candidates,
                        ));
                    }
                }
            } else if !root.is_dir() {
                continue;
            }
            let catalog = session_catalog::SessionCatalog::new(agent, &root)
                .map_err(|error| catalog_error(agent, error, stats.metadata_candidates))?;
            catalogs.push((agent, catalog));
        }
    }

    // Phase P: physical identity across every catalog.
    let mut outcome = PhaseOutcome::default();
    for (agent, catalog) in &catalogs {
        let lookup = catalog.resolve_physical_with_stats(query);
        add_stats(&mut stats, &lookup.stats);
        match lookup.result {
            Ok(PhysicalLookup::Resolved(resolved)) => {
                admit_hit(&mut outcome, *agent, *resolved, gate);
            }
            Ok(PhysicalLookup::Ambiguous(candidates)) => {
                admit_candidates(&mut outcome, *agent, candidates, gate);
            }
            Ok(PhysicalLookup::NoPhysicalMatch) | Err(CatalogError::Missing { .. }) => {}
            Err(error) => {
                return Err(catalog_error(*agent, error, stats.metadata_candidates));
            }
        }
    }

    // Phase F: full bounded header probe, only when nothing visible matched
    // physically anywhere.
    if outcome.visible() == 0 {
        outcome = PhaseOutcome::default();
        for (agent, catalog) in &catalogs {
            let lookup = catalog.resolve_with_stats(query);
            add_stats(&mut stats, &lookup.stats);
            match lookup.result {
                Ok(resolved) => admit_hit(&mut outcome, *agent, resolved, gate),
                Err(CatalogError::Ambiguous { candidates, .. }) => {
                    admit_candidates(&mut outcome, *agent, candidates, gate);
                }
                Err(CatalogError::Missing { .. }) => {}
                Err(error) => {
                    return Err(catalog_error(*agent, error, stats.metadata_candidates));
                }
            }
        }
    }

    match outcome.visible() {
        0 => Err(session_not_found(query, agent, stats.metadata_candidates)),
        1 => {
            if let Some(hit) = outcome.hits.pop() {
                return Ok((hit, stats));
            }
            // One visible candidate out of an ambiguity whose other members
            // are hidden: hidden acts as absent, so it resolves cleanly.
            let candidate = outcome
                .candidates
                .pop()
                .expect("exactly one visible candidate");
            let resolved = resolved_from_candidate(query, candidate.agent, &candidate.summary)?;
            Ok((
                VisibleHit {
                    agent: candidate.agent,
                    resolved,
                    info: candidate.info,
                    metadata_warning: candidate.metadata_warning,
                },
                stats,
            ))
        }
        count => {
            let mut rows = outcome
                .hits
                .iter()
                .map(|hit| {
                    (
                        hit.agent.as_str(),
                        hit.resolved.source.source_id.clone(),
                        hit.resolved.source.path.display().to_string(),
                    )
                })
                .chain(outcome.candidates.iter().map(|candidate| {
                    (
                        candidate.agent.as_str(),
                        candidate.summary.source_id.clone(),
                        candidate.summary.path.display().to_string(),
                    )
                }))
                .collect::<Vec<_>>();
            rows.sort();
            Err(SessionSurfaceError::invalid(
                "session_ambiguous",
                format!("session `{query}` matched {count} sources; use the full id and/or agent"),
                json!({
                    "session": query,
                    "agent": agent,
                    "candidates": rows.iter().map(|(agent, session_id, path)| json!({
                        "agent": agent,
                        "session_id": session_id,
                        "path": path,
                    })).collect::<Vec<_>>(),
                }),
            ))
        }
    }
}

fn admit_hit(
    outcome: &mut PhaseOutcome,
    agent: AgentKind,
    resolved: ResolvedSource,
    gate: &PrivacyGate,
) {
    let (info, metadata_warning) =
        session_info_for_source(agent, &resolved.source.path, &resolved.source.source_id);
    if gate.admits_session(&info) {
        outcome.hits.push(VisibleHit {
            agent,
            resolved,
            info,
            metadata_warning,
        });
    }
}

fn admit_candidates(
    outcome: &mut PhaseOutcome,
    agent: AgentKind,
    candidates: Vec<CatalogCandidateSummary>,
    gate: &PrivacyGate,
) {
    for summary in candidates {
        let (info, metadata_warning) =
            session_info_for_source(agent, &summary.path, &summary.source_id);
        if gate.admits_session(&info) {
            outcome.candidates.push(VisibleCandidate {
                agent,
                summary,
                info,
                metadata_warning,
            });
        }
    }
}

/// Rebuild a [`ResolvedSource`] for the single visible member of an
/// ambiguity. The match kind follows the catalog precedence table on the
/// identities the summary carries; anything but an exact source id is loud.
fn resolved_from_candidate(
    query: &str,
    agent: AgentKind,
    summary: &CatalogCandidateSummary,
) -> Result<ResolvedSource, SessionSurfaceError> {
    let eq = |id: &str| id.eq_ignore_ascii_case(query);
    let starts = |id: &str| {
        id.get(..query.len())
            .is_some_and(|head| head.eq_ignore_ascii_case(query))
    };
    let matched_by = if eq(&summary.source_id) {
        MatchKind::ExactSourceId
    } else if summary.logical_session_id.as_deref().is_some_and(eq) {
        MatchKind::ExactLogicalId
    } else if starts(&summary.source_id)
        || summary.logical_session_id.as_deref().is_some_and(starts)
    {
        MatchKind::UniquePrefix
    } else {
        MatchKind::ExactAlias
    };
    let fingerprint =
        session_catalog::source_bundle_fingerprint(&summary.path).map_err(|error| {
            SessionSurfaceError::Internal {
                message: format!("session catalog I/O at {}: {error}", summary.path.display()),
            }
        })?;
    let substitution_notice = (matched_by != MatchKind::ExactSourceId)
        .then(|| format!("substituted: {query} → {}", summary.source_id));
    Ok(ResolvedSource {
        query: query.to_string(),
        matched_by,
        source: session_catalog::CatalogSource {
            agent,
            source_id: summary.source_id.clone(),
            logical_session_id: summary.logical_session_id.clone(),
            aliases: Vec::new(),
            filename_aliases: Vec::new(),
            scoped_children: Vec::new(),
            path: summary.path.clone(),
            identity_inferred: summary.identity_inferred,
            fingerprint,
            header_truncated: false,
        },
        substitution_notice,
    })
}

fn add_stats(total: &mut CatalogIoStats, phase: &CatalogIoStats) {
    total.directories_visited += phase.directories_visited;
    total.metadata_candidates += phase.metadata_candidates;
    total.files_opened += phase.files_opened;
    total.header_lines_read += phase.header_lines_read;
    total.header_bytes_read += phase.header_bytes_read;
    total.body_reads += phase.body_reads;
    total.rejected_paths += phase.rejected_paths;
}

/// Metadata from exactly the resolved file via the agent's single-file
/// scanner. When the scanner cannot read it, a catalog-identity fallback is
/// returned together with an explicit warning — never another file's data.
fn session_info_for_source(
    agent: AgentKind,
    path: &Path,
    source_id: &str,
) -> (SessionInfo, Option<String>) {
    if let Some(info) = sessions::session_info_for_source(agent, path, source_id) {
        return (info, None);
    }
    let fallback = SessionInfo {
        session_id: source_id.to_string(),
        agent: agent.as_str().to_string(),
        project: None,
        repo_path: None,
        started_at: None,
        updated_at: None,
        message_count: 0,
        user_message_count: 0,
        agent_message_count: 0,
        title: None,
        source_path: path.to_path_buf(),
        association: sessions::Association::Unknown,
        temporal_confidence: sessions::TemporalConfidence::None,
        session_kind: None,
    };
    (
        fallback,
        Some(format!(
            "metadata_unavailable: the {} single-file scanner returned no metadata for this source; session fields show catalog identity only",
            agent.as_str()
        )),
    )
}

fn session_not_found(query: &str, agent: Option<&str>, scanned: usize) -> SessionSurfaceError {
    SessionSurfaceError::invalid(
        "session_not_found",
        format!("no session matched `{query}` ({scanned} candidate source(s) scanned)"),
        json!({
            "session": query,
            "candidates_scanned": scanned,
            "agent": agent,
        }),
    )
}

fn catalog_error(agent: AgentKind, error: CatalogError, scanned: usize) -> SessionSurfaceError {
    match error {
        CatalogError::InvalidQuery(query) => SessionSurfaceError::invalid(
            "invalid_session_reference",
            format!("session reference `{query}` is not a valid session identity"),
            json!({ "session": query, "agent": agent.as_str() }),
        ),
        CatalogError::Missing {
            query,
            candidates_scanned,
            ..
        } => SessionSurfaceError::invalid(
            "session_not_found",
            format!(
                "no {} session matched `{query}` ({} candidate source(s) scanned)",
                agent.as_str(),
                if scanned > 0 {
                    scanned
                } else {
                    candidates_scanned
                }
            ),
            json!({
                "session": query,
                "agent": agent.as_str(),
                "candidates_scanned": if scanned > 0 { scanned } else { candidates_scanned },
            }),
        ),
        CatalogError::Ambiguous { query, candidates } => SessionSurfaceError::invalid(
            "session_ambiguous",
            format!(
                "session `{query}` matched {} {} source(s); use the full id",
                candidates.len(),
                agent.as_str()
            ),
            json!({
                "session": query,
                "agent": agent.as_str(),
                "candidates": candidates.iter().map(|candidate| json!({
                    "session_id": candidate.source_id,
                    "path": candidate.path.display().to_string(),
                })).collect::<Vec<_>>(),
            }),
        ),
        CatalogError::Io { path, message } => SessionSurfaceError::Internal {
            message: format!("session catalog I/O at {}: {message}", path.display()),
        },
    }
}

struct ExtractRequest<'a> {
    resolved: &'a ResolvedSource,
    agent: AgentKind,
    user_only: bool,
    gate: &'a PrivacyGate,
    query: &'a str,
    requested_agent: Option<&'a str>,
    scanned: usize,
    page: PageRequest<'a>,
}

fn extract_conversation(
    req: ExtractRequest<'_>,
    warnings: &mut Vec<String>,
) -> Result<ConversationPayload, SessionSurfaceError> {
    let ExtractRequest {
        resolved,
        agent,
        user_only,
        gate,
        query,
        requested_agent,
        scanned,
        page,
    } = req;
    let parsed = crate::parser_dispatch::parse_file(
        agent.parser_kind(),
        &resolved.source.source_id,
        resolved.source.logical_session_id.clone(),
        &resolved.source.path,
    )
    .map_err(|error| parser_surface_error(&resolved.source.path, &error))?;
    let mut entries = crate::output::timeline_entries_from_model(parsed.model());
    // Frame-level privacy filter: after the timeline is built, before any
    // projection. Everything below — spans, offsets, digests — is computed
    // on the visible frames only.
    let privacy_receipt = gate.retain_visible_entries(&mut entries);
    if privacy_receipt.entries_before > 0 && privacy_receipt.entries_after == 0 {
        // Fully hidden is indistinguishable from missing.
        return Err(session_not_found(query, requested_agent, scanned));
    }
    let turns_before_filter = entries.len() as u64;
    // One projection decision (W2-T13): the MCP `--user-only` axis is the
    // same `ProjectionSpec` the CLI builds; no string-role reducer here.
    let spec = spec_for_user_only(user_only);
    apply_projection(&mut entries, &spec);
    let projection_excluded = (turns_before_filter as usize).saturating_sub(entries.len());
    if entries.is_empty() {
        let evidence = RefusalEvidence::from_coverage(
            &parsed.model().coverage,
            if user_only {
                MIN_HUMAN_UTTERANCES
            } else {
                MIN_VISIBLE_TURNS
            },
            0,
            vec![format!(
                "timeline_entries_before_filter={turns_before_filter}; user_only={user_only}"
            )],
        );
        let refusal = if user_only {
            RefusalReason::NoHumanUtterance {
                agent: agent.parser_kind(),
                session_id: resolved.source.source_id.clone(),
                evidence,
            }
        } else {
            RefusalReason::ProjectionFilteredAll {
                agent: agent.parser_kind(),
                session_id: resolved.source.source_id.clone(),
                turns_before_filter,
                filter: "timeline projection".to_owned(),
                evidence,
            }
        };
        return Err(refusal_surface_error(refusal));
    }
    let mut projection = project_conversation(&entries, &[], &spec);
    if projection.messages.is_empty() {
        let refusal = RefusalReason::ProjectionFilteredAll {
            agent: agent.parser_kind(),
            session_id: resolved.source.source_id.clone(),
            turns_before_filter: entries.len() as u64,
            filter: "conversation projection (harness/noise/dedupe)".to_owned(),
            evidence: RefusalEvidence::from_coverage(
                &parsed.model().coverage,
                MIN_VISIBLE_TURNS,
                0,
                vec![format!(
                    "timeline_entries={}; projected_messages=0; harness_noise_dropped={}",
                    entries.len(),
                    projection.harness_noise_dropped
                )],
            ),
        };
        return Err(refusal_surface_error(refusal));
    }
    for message in &mut projection.messages {
        message.message = crate::redact::redact_secrets(&message.message);
    }
    // Redaction happens per rendered block BEFORE any offset, span or digest
    // is computed, so every char position below addresses redacted text.
    let canonical = render_conversation_markdown(
        &resolved.source.source_id,
        agent.as_str(),
        &projection.messages,
    );
    let total_chars = canonical.total_chars;
    if page.offset > total_chars {
        return Err(SessionSurfaceError::invalid(
            "offset_out_of_range",
            format!(
                "offset {} is beyond the conversation end ({total_chars} chars)",
                page.offset
            ),
            json!({
                "session": query,
                "offset": page.offset,
                "total_chars": total_chars,
            }),
        ));
    }
    let identity = PageIdentity {
        agent: agent.as_str(),
        source_id: &resolved.source.source_id,
        user_only,
    };
    let markdown = canonical.markdown.as_str();
    let start_byte = byte_index_at_char(markdown, page.offset);
    let end_char = page.offset.saturating_add(page.limit).min(total_chars);
    let end_byte = byte_index_at_char(markdown, end_char);
    let returned_chars = end_char - page.offset;
    let has_more = end_char < total_chars;

    let prefix_changed = page
        .prefix_digest
        .is_some_and(|expected| prefix_digest(&identity, &markdown[..start_byte]) != expected);
    if prefix_changed {
        warnings.push(format!(
            "prefix_changed: the conversation before offset {} no longer matches the prefix_digest you passed (earlier content was rewritten, compacted, deduplicated or re-redacted). Pages already fetched cannot be stitched to this one; restart from offset 0.",
            page.offset
        ));
    }

    let message_map = canonical
        .spans
        .iter()
        .zip(&projection.messages)
        .enumerate()
        .filter(|(_, (span, _))| {
            returned_chars > 0
                && span.char_start < end_char
                && span.char_start + span.char_len > page.offset
        })
        .map(|(index, (span, message))| MessageMapEntry {
            index,
            timestamp: message.timestamp,
            role: message.role.clone(),
            char_start: span.char_start,
            char_len: span.char_len,
            repo_project: message.repo_project.clone(),
            source_path: message.source_path.clone(),
            branch: message.branch.clone(),
            message_kind: message.message_kind,
            collapse_stub_kind: message.collapse_stub_kind,
        })
        .collect();

    Ok(ConversationPayload {
        message_count: projection.messages.len(),
        conversation: parsed.model().conversation.clone(),
        scope_status: parsed.model().scope_status(),
        context_epochs: parsed.model().context_epochs.len(),
        offset: page.offset,
        returned_chars,
        total_chars,
        has_more,
        next_offset: has_more.then_some(end_char),
        truncated: has_more || page.offset > 0,
        page_limit_reason: has_more.then_some(if page.limit_is_envelope_cap {
            "envelope_cap"
        } else {
            "max_chars"
        }),
        prefix_digest: prefix_digest(&identity, &markdown[..end_byte]),
        prefix_changed,
        restart_required: prefix_changed,
        message_map,
        timeline_entries: turns_before_filter as usize,
        projection_excluded,
        shell_actions_dropped: projection.shell_actions_dropped,
        harness_noise_dropped: projection.harness_noise_dropped,
        exact_short_duplicates_dropped: projection.exact_short_duplicates_dropped,
        privacy_hidden_scopes: privacy_receipt.hidden_scopes,
        redaction_enabled: true,
        markdown: markdown[start_byte..end_byte].to_string(),
    })
}

fn parser_surface_error(path: &Path, error: &anyhow::Error) -> SessionSurfaceError {
    if let Some(refusal) = error
        .downcast_ref::<EngineError>()
        .and_then(|engine| match engine {
            EngineError::Validation(validation) => validation.refusal.as_deref().cloned(),
            _ => None,
        })
    {
        return refusal_surface_error(refusal);
    }
    SessionSurfaceError::Internal {
        message: format!(
            "unsupported or unreadable source {}: {error}",
            path.display()
        ),
    }
}

fn refusal_surface_error(refusal: RefusalReason) -> SessionSurfaceError {
    SessionSurfaceError::invalid(
        "conversation_refused",
        refusal.to_string(),
        json!({
            "refusal": refusal,
            "refusal_schema": aicx_parser::engine::REFUSAL_SCHEMA,
        }),
    )
}

/// Identity mixed into every `prefix_digest`, so a digest from another
/// session or from the other `user_only` view can never validate a page.
struct PageIdentity<'a> {
    agent: &'a str,
    source_id: &'a str,
    user_only: bool,
}

/// 32 lowercase hex chars of BLAKE3 over a domain tag, the page identity and
/// the markdown prefix. Length-prefixed fields keep the encoding injective.
fn prefix_digest(identity: &PageIdentity<'_>, prefix: &str) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"aicx.session.prefix_digest.v1\0");
    for field in [identity.agent, identity.source_id] {
        hasher.update(&(field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    hasher.update(&[u8::from(identity.user_only)]);
    hasher.update(&(prefix.len() as u64).to_le_bytes());
    hasher.update(prefix.as_bytes());
    hasher.finalize().to_hex()[..PREFIX_DIGEST_HEX_LEN].to_string()
}

/// Byte index of the `char_index`-th Unicode scalar value, or `text.len()`
/// at/after the end. Never splits a UTF-8 sequence.
fn byte_index_at_char(text: &str, char_index: usize) -> usize {
    text.char_indices()
        .nth(char_index)
        .map_or(text.len(), |(byte, _)| byte)
}

/// Char span of one message block inside the canonical markdown.
struct MessageSpan {
    char_start: usize,
    char_len: usize,
}

struct CanonicalMarkdown {
    markdown: String,
    total_chars: usize,
    /// One span per message, in message order.
    spans: Vec<MessageSpan>,
}

/// Render the canonical, append-friendly conversation markdown.
///
/// The header carries only stable identity (no message count), so appending a
/// turn appends a block and never rewrites earlier chars. Each piece is
/// secret-redacted on its own before it is measured, so spans and digests
/// address exactly the text that is served.
fn render_conversation_markdown(
    session_id: &str,
    agent: &str,
    messages: &[ConversationMessage],
) -> CanonicalMarkdown {
    let header = crate::redact::redact_secrets(&format!(
        "# Session extract\n\n- agent: {agent}\n- session: {session_id}\n\n"
    ));
    let mut total_chars = header.chars().count();
    let mut markdown = header;
    let mut spans = Vec::with_capacity(messages.len());
    for message in messages {
        let block = crate::redact::redact_secrets(&format!(
            "**[{}] {}:**\n\n{}\n\n",
            message.timestamp.format("%Y-%m-%dT%H:%M:%SZ"),
            message.role,
            message.message
        ));
        let char_len = block.chars().count();
        spans.push(MessageSpan {
            char_start: total_chars,
            char_len,
        });
        total_chars += char_len;
        markdown.push_str(&block);
    }
    CanonicalMarkdown {
        markdown,
        total_chars,
        spans,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_home(label: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "aicx-mcp-session-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        fs::create_dir_all(&root).expect("home");
        root
    }

    fn write_claude(home: &Path, encoded_cwd: &str, session_id: &str, cwd: &str, user: &str) {
        let dir = home.join(".claude").join("projects").join(encoded_cwd);
        fs::create_dir_all(&dir).expect("claude project");
        let path = dir.join(format!("{session_id}.jsonl"));
        let mut file = fs::File::create(path).expect("session");
        writeln!(
            file,
            r#"{{"type":"user","cwd":"{cwd}","sessionId":"{session_id}","message":{{"role":"user","content":"{user}"}},"timestamp":"2026-08-16T12:00:00.000Z"}}"#
        )
        .expect("write user");
        writeln!(
            file,
            r#"{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"ok"}}]}},"timestamp":"2026-08-16T12:00:01.000Z"}}"#
        )
        .expect("write assistant");
    }

    #[test]
    fn show_extracts_conversation_and_ambiguous_prefix_is_loud() {
        let home = temp_home("show");
        let aicx_home = home.join(".aicx");
        write_claude(
            &home,
            "-Volumes-vc-workspace-Loctree-aicx",
            "cccccccc-1111-2222-3333-444444444444",
            "/Volumes/vc-workspace/Loctree/aicx",
            "open the session chain",
        );
        write_claude(
            &home,
            "-Volumes-vc-workspace-Loctree-aicx",
            "cccccccc-aaaa-2222-3333-444444444444",
            "/Volumes/vc-workspace/Loctree/aicx",
            "second same prefix",
        );

        let shown = show_session(ShowSessionRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            session: "cccccccc-1111-2222-3333-444444444444",
            agent: Some("claude"),
            conversation: true,
            user_only: false,
            offset: 0,
            max_chars: None,
            full: false,
            prefix_digest: None,
        })
        .expect("show exact");
        assert_eq!(
            shown.session.session_id,
            "cccccccc-1111-2222-3333-444444444444"
        );
        let conversation = shown.conversation.expect("conversation");
        assert!(conversation.message_count >= 1);
        assert!(conversation.markdown.contains("open the session chain"));
        assert!(
            !conversation
                .markdown
                .to_ascii_lowercase()
                .contains("recover previous session")
        );

        let ambiguous = show_session(ShowSessionRequest {
            user_home: &home,
            aicx_home: &aicx_home,
            session: "cccccccc",
            agent: Some("claude"),
            conversation: false,
            user_only: false,
            offset: 0,
            max_chars: None,
            full: false,
            prefix_digest: None,
        });
        let err = ambiguous.expect_err("prefix must not auto-pick");
        match err {
            SessionSurfaceError::InvalidParams { payload, .. } => {
                assert_eq!(payload["error"], "session_ambiguous");
            }
            other => panic!("expected session_ambiguous, got {other:?}"),
        }

        let _ = fs::remove_dir_all(home);
    }
}
