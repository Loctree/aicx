//! Codescribe Transcript Bus as a source of operator speech.
//!
//! The operator talks (or types) to named agents through the bus of the x9bus
//! app (`~/.x9bus/agent-bridge/buses`; before the rename
//! `~/.codescribe/agent-bridge/buses`, still read for its history). An agent
//! reads each delivery with `x9bus --read-pending` (formerly `cs-bus`), so
//! inside the agent's own transcript the operator's
//! words exist only as a tool result — a lane `aicx intents` never reads, and
//! must not, because tool output is not speech. The bus ledger is the record of
//! what was said and to whom: this module replays it and recovers every
//! delivered message, keyed to the agent session that received it.
//!
//! Replay follows the bridge's own rule (`scripts/bus-demux.py`,
//! `EvidenceNormalizer`): `rendered_text` is an immutable full snapshot, so a
//! channel take is the latest snapshot of its session, delivered once the take
//! is closed — a non-open `channel-session` row, a newer open on the same
//! channel, or `session_ended`. A take still open where the ledger ends was not
//! delivered and is only counted. Text is never compared, merged or inferred
//! here. Chunked storage records (`codescribe.bus-chunk.v1`) are counted, not
//! reassembled.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::extraction::{MAX_LINE_BYTES, TimelineEntryMeta, build_timeline_entry};
use crate::sanitize;
use crate::timeline::{
    AuthorBasis, EventTimeBasis, FrameKind, MessageOrigin, TimelineEntry, UtteranceAuthor,
    UtteranceProvenance, UtteranceScopeBasis, UtteranceTransport,
};

use super::codescribe::CODESCRIBE_AGENT;

mod delivery;
pub(crate) use delivery::{BusDeliveryLookup, mark_unlinked_delivery};

/// Bus roots under the operator home, the current product first; each is also
/// an approved source root. The app has written under `~/.x9bus` since the
/// x9bus rename; `~/.codescribe` keeps the ledgers from before it.
pub const BUS_ROOTS_RELATIVE: [&str; 2] = [
    ".x9bus/agent-bridge/buses",
    ".codescribe/agent-bridge/buses",
];

const EVIDENCE_SCHEMA: &str = "codescribe.transcript-evidence.v1";
const CHANNEL_SESSION_SCHEMA: &str = "codescribe.channel-session.v1";
const AGENT_USER_MESSAGE_SCHEMA: &str = "codescribe.agent-user-message.v1";
const AGENT_REPLY_SCHEMA: &str = "codescribe.agent-reply.v1";
const BUS_CHUNK_SCHEMA: &str = "codescribe.bus-chunk.v1";
const PUBLICATION_SCHEMA: &str = "codescribe.transcript-publication.v1";
const TERMINAL_SEAL: &str = "record_ledger_terminal_seal";
const SESSION_ENDED: &str = "session_ended";
const CHANNEL_SESSION_PREFIX: &str = "agent-channel-";
const TIMESTAMP_SOURCE: &str = "codescribe_bus";

#[derive(Deserialize)]
struct LedgerRowSchema {
    #[serde(default)]
    schema: String,
}

/// One end of a bus delivery: an agent session as the bridge names it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BusParty {
    pub provider: String,
    pub session: String,
    pub name: Option<String>,
    lease_id: Option<String>,
}

impl BusParty {
    /// Catalog agent label of the provider holding this session.
    pub fn catalog_agent(&self) -> Option<&'static str> {
        match self.provider.trim().to_ascii_lowercase().as_str() {
            "claude" | "claude-code" => Some("claude"),
            "codex" => Some("codex"),
            "gemini" | "gemini-cli" => Some("gemini"),
            "grok" => Some("grok"),
            "junie" => Some("junie"),
            "kimi" => Some("kimi"),
            "cursor" | "cursor-agent" => Some("cursor"),
            "copilot" | "copilot-cli" => Some("copilot"),
            "omp" | "pi" | "oh-my-pi" => Some("omp"),
            "agy" | "antigravity" | "antigravity-cli" => Some("agy"),
            _ => None,
        }
    }

    fn from_object(object: &Map<String, Value>) -> Option<Self> {
        let provider = str_field(object, "provider")?.trim();
        let session = str_field(object, "provider_session_id")?.trim();
        if provider.is_empty() || session.is_empty() {
            return None;
        }
        Some(Self {
            provider: provider.to_owned(),
            session: session.to_owned(),
            name: str_field(object, "name")
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            lease_id: str_field(object, "lease_id")
                .filter(|id| valid_id(id))
                .map(str::to_owned),
        })
    }

    fn same_session(&self, other: &Self) -> bool {
        self.provider == other.provider && self.session == other.session
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BusMessageKind {
    /// A sealed voice take. `certified` is false when the acoustic ledger
    /// refused terminal coverage: the words were delivered, the take was not
    /// certified (`coverage: refused` on the bridge envelope).
    Spoken { certified: bool },
    /// Text the operator typed into the bus.
    Typed,
    /// An agent's own reply on the bus.
    AgentReply,
}

impl BusMessageKind {
    pub const fn is_human(self) -> bool {
        matches!(self, Self::Spoken { .. } | Self::Typed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusMessage {
    pub kind: BusMessageKind,
    pub at: DateTime<Utc>,
    pub text: String,
    /// Stable bus take identity, independent of the ledger storing its copy.
    /// Old readers also use the channel session ID as a legacy fallback.
    pub take_id: Option<String>,
    /// Sessions the message was addressed to.
    pub recipients: Vec<BusParty>,
    /// Explicit bus audience, independent of recipient session metadata.
    pub audience: Option<String>,
    /// Author of an agent reply.
    pub sender: Option<BusParty>,
    source: BusSourceReceipt,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct BusSourceReceipt {
    /// Native take or typed/reply message ID, within the producer namespace.
    stable_id: Option<String>,
    payload_line: u64,
    delivery_at: Option<DateTime<Utc>>,
    first_observed: bool,
    /// Original route phase and message IDs for verifying native copies.
    phase: Option<String>,
    wire_message: Option<String>,
}

/// Everything one ledger delivered, with the records it could not account
/// for counted instead of dropped.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BusReplay {
    pub messages: Vec<BusMessage>,
    /// Lines that were not a JSON object.
    pub malformed_lines: usize,
    /// Chunked storage records, counted and not reassembled.
    pub chunk_records: usize,
    /// Delivered messages without a readable timestamp.
    pub undated_messages: usize,
    /// Channel takes still open where the ledger ends: not delivered.
    pub open_takes: usize,
}

impl BusReplay {
    /// Records the replay saw but could not turn into messages.
    pub fn skipped_records(&self) -> usize {
        self.malformed_lines + self.chunk_records + self.undated_messages
    }
}

struct TakeSnapshot {
    take_id: Option<String>,
    revision: i64,
    text: String,
    started_at: Option<DateTime<Utc>>,
    recipients: Vec<BusParty>,
    audience: Option<String>,
    terminal: bool,
    source: BusSourceReceipt,
    closing_publish: bool,
}

#[derive(Default)]
struct Replayer {
    replay: BusReplay,
    takes: HashMap<String, TakeSnapshot>,
    settled: HashSet<String>,
    open_by_channel: HashMap<String, (String, DateTime<Utc>)>,
    controller_sessions: HashSet<String>,
    line: u64,
}

impl Replayer {
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        kind: BusMessageKind,
        at: Option<DateTime<Utc>>,
        text: &str,
        recipients: Vec<BusParty>,
        audience: Option<String>,
        sender: Option<BusParty>,
        take_id: Option<&str>,
        source: BusSourceReceipt,
    ) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let Some(at) = at else {
            self.replay.undated_messages += 1;
            return;
        };
        self.replay.messages.push(BusMessage {
            kind,
            at,
            text: text.to_owned(),
            take_id: take_id
                .filter(|id| !id.trim().is_empty())
                .map(str::to_owned),
            recipients,
            audience,
            sender,
            source,
        });
    }

    fn close_take(&mut self, session: &str, at: Option<DateTime<Utc>>) {
        if !self.settled.insert(session.to_owned()) {
            return;
        }
        let controller = self.controller_sessions.remove(session);
        if let Some(take) = self.takes.remove(session) {
            if controller && !take.closing_publish {
                return;
            }
            self.push(
                BusMessageKind::Spoken {
                    certified: take.terminal,
                },
                take.started_at,
                &take.text,
                take.recipients,
                take.audience,
                None,
                take.take_id.as_deref().or(Some(session)),
                BusSourceReceipt {
                    delivery_at: at.into_iter().chain(take.source.delivery_at).max(),
                    ..take.source
                },
            );
        }
    }

    fn evidence(&mut self, row: &Map<String, Value>) {
        let session = str_field(row, "session_id").unwrap_or_default().to_owned();
        let action = str_field(row, "reducer_action");
        if action == Some(SESSION_ENDED) {
            self.close_take(&session, timestamp_field(row, "emitted_at"));
            return;
        }
        let Some(text) = str_field(row, "rendered_text") else {
            return;
        };
        let addressed = str_field(row, "audience").is_some_and(|audience| !audience.is_empty());
        if channel_of_session(&session).is_some() && addressed {
            if self.settled.contains(&session) {
                return;
            }
            let revision = row
                .get("reducer_revision")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let emitted = timestamp_field(row, "emitted_at");
            let recipients = parties(row.get("recipients"));
            let audience = str_field(row, "audience").map(str::to_owned);
            let terminal = action == Some(TERMINAL_SEAL);
            let stable_id = stable_channel_id(&session).map(str::to_owned).or_else(|| {
                str_field(row, "take_id")
                    .filter(|id| valid_id(id) && !session.is_empty())
                    .map(|id| provenance_key(&["channel-take", &session, id]))
            });
            let take = self
                .takes
                .entry(session.clone())
                .or_insert_with(|| TakeSnapshot {
                    take_id: str_field(row, "take_id").map(str::to_owned),
                    revision: i64::MIN,
                    text: String::new(),
                    started_at: None,
                    recipients: Vec::new(),
                    audience: None,
                    terminal: false,
                    source: BusSourceReceipt::default(),
                    closing_publish: false,
                });
            take.started_at = match (take.started_at, emitted) {
                (Some(known), Some(seen)) => Some(known.min(seen)),
                (known, seen) => known.or(seen),
            };
            let closing_publish = str_field(row, "closing_decision") == Some("publish")
                && str_field(row, "status") == Some("transcript_sealed");
            if closing_publish || (!take.closing_publish && revision >= take.revision) {
                if let Some(id) = str_field(row, "take_id").filter(|id| !id.trim().is_empty()) {
                    take.take_id = Some(id.to_owned());
                }
                take.revision = revision;
                take.text = text.to_owned();
                take.terminal = match str_field(row, "coverage") {
                    Some("refused" | "direct") => false,
                    _ => terminal || take.terminal,
                };
                take.closing_publish = closing_publish;
                take.source.payload_line = self.line;
                take.source.delivery_at = timestamp_field(row, "hold_until").or(emitted);
                take.source.first_observed = true;
                if let Some(stable_id) = stable_id {
                    take.source.stable_id = Some(stable_id);
                }
                take.source.phase = Some(bridge_id(&["channel-message-seal", &session]));
                take.source.wire_message = Some(bridge_id(&["channel-message", &session]));
                if audience.is_some() {
                    take.audience = audience;
                }
                if !recipients.is_empty() {
                    take.recipients = recipients;
                }
            }
        } else if action == Some(TERMINAL_SEAL) {
            // A named (non-channel) utterance: its terminal row is the delivery.
            // A session can contain several named utterances.
            let phase = bridge_id(&[
                "terminal-seal",
                &session,
                &revision_part(row),
                TERMINAL_SEAL,
            ]);
            let take_id = str_field(row, "take_id")
                .filter(|id| valid_id(id))
                .filter(|_| !session.is_empty())
                .map(|id| provenance_key(&["named-take", &session, id]))
                .or_else(|| {
                    (!session.is_empty()
                        && row
                            .get("reducer_revision")
                            .and_then(Value::as_i64)
                            .is_some())
                    .then(|| phase.clone())
                });
            if take_id
                .as_ref()
                .is_some_and(|id| !self.settled.insert(format!("named:{id}")))
            {
                return;
            }
            self.push(
                BusMessageKind::Spoken { certified: true },
                timestamp_field(row, "emitted_at"),
                text,
                parties(row.get("recipients")),
                str_field(row, "audience").map(str::to_owned),
                None,
                str_field(row, "take_id").or(take_id.as_deref()),
                BusSourceReceipt {
                    stable_id: take_id.clone(),
                    payload_line: self.line,
                    delivery_at: timestamp_field(row, "hold_until")
                        .or_else(|| timestamp_field(row, "emitted_at")),
                    first_observed: false,
                    phase: take_id.as_ref().map(|_| phase),
                    wire_message: None,
                },
            );
        }
    }

    fn channel_session(&mut self, row: &Map<String, Value>) {
        let session = str_field(row, "session_id").unwrap_or_default();
        let channel = str_field(row, "channel").unwrap_or_default();
        if session.is_empty() || channel_of_session(session) != Some(channel) {
            return;
        }
        if str_field(row, "publication") == Some("controller") {
            self.controller_sessions.insert(session.to_owned());
        }
        if str_field(row, "state") != Some("open") {
            let session = session.to_owned();
            self.close_take(&session, timestamp_field(row, "emitted_at"));
            return;
        }
        let Some(opened) = timestamp_field(row, "opened_at") else {
            return;
        };
        let previous = self
            .open_by_channel
            .insert(channel.to_owned(), (session.to_owned(), opened));
        if let Some((previous, previous_opened)) = previous
            && previous != session
            && previous_opened < opened
        {
            self.close_take(&previous, Some(opened));
        }
    }

    fn finish(mut self) -> BusReplay {
        self.replay.open_takes = self.takes.len();
        self.replay.messages.sort_by_key(|message| message.at);
        self.replay
    }

    fn replay_line(&mut self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let Ok(probe) = serde_json::from_str::<LedgerRowSchema>(line) else {
            self.replay.malformed_lines += 1;
            return;
        };
        match probe.schema.as_str() {
            BUS_CHUNK_SCHEMA => {
                self.replay.chunk_records += 1;
                return;
            }
            EVIDENCE_SCHEMA
            | CHANNEL_SESSION_SCHEMA
            | PUBLICATION_SCHEMA
            | AGENT_USER_MESSAGE_SCHEMA
            | AGENT_REPLY_SCHEMA => {}
            _ => return,
        }
        let Ok(Value::Object(row)) = serde_json::from_str::<Value>(line) else {
            self.replay.malformed_lines += 1;
            return;
        };
        match probe.schema.as_str() {
            EVIDENCE_SCHEMA => self.evidence(&row),
            CHANNEL_SESSION_SCHEMA => self.channel_session(&row),
            PUBLICATION_SCHEMA
                if str_field(&row, "status") == Some("channel_publication_refused") =>
            {
                if let Some(session) = str_field(&row, "session_id") {
                    self.takes.remove(session);
                    self.controller_sessions.remove(session);
                    self.settled.insert(session.to_owned());
                }
            }
            AGENT_USER_MESSAGE_SCHEMA => {
                let mut recipients = parties(row.get("recipients"));
                if recipients.is_empty() {
                    recipients.extend(BusParty::from_object(&row));
                }
                self.push(
                    BusMessageKind::Typed,
                    timestamp_field(&row, "emitted_at"),
                    str_field(&row, "text").unwrap_or_default(),
                    recipients,
                    str_field(&row, "audience").map(str::to_owned),
                    None,
                    None,
                    record_source(&row, "message_id", self.line),
                );
            }
            AGENT_REPLY_SCHEMA => {
                let sender = row
                    .get("sender")
                    .and_then(Value::as_object)
                    .and_then(BusParty::from_object)
                    .or_else(|| BusParty::from_object(&row));
                self.push(
                    BusMessageKind::AgentReply,
                    timestamp_field(&row, "emitted_at"),
                    str_field(&row, "text").unwrap_or_default(),
                    parties(row.get("recipients")),
                    str_field(&row, "audience").map(str::to_owned),
                    sender,
                    None,
                    record_source(&row, "reply_id", self.line),
                );
            }
            _ => {}
        }
    }
}

/// Replay one bus ledger body (a generation file or a live channel file).
pub fn replay_bus_ledger(body: &str) -> BusReplay {
    let mut replayer = Replayer::default();
    for (offset, line) in body.lines().enumerate() {
        replayer.line = offset as u64 + 1;
        replayer.replay_line(line);
    }
    replayer.finish()
}

/// Stream and replay one bus ledger reader with bounded per-line memory.
///
/// Archived x9bus event ledgers carrying `codescribe.bus-chunk.v1` or attachment
/// rows can exceed 64 MiB on disk while individual JSONL records stay well
/// within [`MAX_LINE_BYTES`]. Streaming line-by-line avoids whole-file heap
/// allocations and never aborts `aicx continuity` or drops valid speech from
/// large archived generations.
pub fn replay_bus_reader(reader: impl Read) -> anyhow::Result<BusReplay> {
    let mut reader = BufReader::new(reader);
    let mut replayer = Replayer::default();
    loop {
        replayer.line += 1;
        match sanitize::read_line_capped(&mut reader, MAX_LINE_BYTES) {
            Ok(None) => break,
            Ok(Some(capped)) => {
                if capped.exceeded {
                    replayer.replay.malformed_lines += 1;
                    continue;
                }
                replayer.replay_line(&capped.line);
            }
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                replayer.replay.malformed_lines += 1;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Ok(replayer.finish())
}

/// Every bus root for one operator home, the current product first.
pub fn bus_roots(user_home: &Path) -> Vec<PathBuf> {
    crate::source_path::resolve_relative_roots(user_home, &BUS_ROOTS_RELATIVE)
}

/// Every bus ledger on disk under every bus root: live channel files and
/// archived generations. A ledger reachable under more than one root (one
/// root linked to the other) is listed once, under the first root that
/// reaches it.
pub fn discover_bus_ledgers(user_home: &Path) -> Vec<PathBuf> {
    let mut ledgers = Vec::new();
    for root in bus_roots(user_home) {
        collect_ledgers(&root, &mut ledgers);
        if let Ok(days) = std::fs::read_dir(root.join("events")) {
            for day in days.flatten() {
                let path = day.path();
                if path.is_dir() {
                    collect_ledgers(&path, &mut ledgers);
                }
            }
        }
    }
    let mut seen = HashSet::new();
    ledgers.retain(|ledger| {
        seen.insert(std::fs::canonicalize(ledger).unwrap_or_else(|_| ledger.clone()))
    });
    ledgers.sort();
    ledgers
}

fn collect_ledgers(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && ledger_stem(&path).is_some() {
            out.push(path);
        }
    }
}

fn ledger_stem(ledger: &Path) -> Option<&str> {
    let name = ledger.file_name()?.to_str()?;
    let stem = name.strip_suffix(".jsonl")?;
    Some(stem.strip_suffix(".compressed").unwrap_or(stem))
}

/// Stream and replay one ledger on disk with bounded per-line memory.
pub fn read_bus_ledger(ledger: &Path) -> anyhow::Result<BusReplay> {
    let file = sanitize::open_file_validated(ledger)?;
    replay_bus_reader(file)
}

fn ledger_is_under_x9bus(canonical_ledger: &Path) -> bool {
    let components: Vec<_> = canonical_ledger
        .components()
        .filter_map(|component| component.as_os_str().to_str())
        .collect();
    components
        .windows(3)
        .any(|window| window == [".x9bus", "agent-bridge", "buses"])
}

/// Root-neutral `<stem>-<agent>-<session>` tail of a bus catalog `session_id`.
pub(crate) fn bus_session_recipient_tail(session_id: &str) -> Option<&str> {
    session_id
        .strip_prefix("bus-x9bus-")
        .or_else(|| session_id.strip_prefix("bus-"))
}

fn bus_ledger_prefix(ledger: &Path) -> &'static str {
    let canonical = std::fs::canonicalize(ledger).unwrap_or_else(|_| ledger.to_path_buf());
    if ledger_is_under_x9bus(&canonical) {
        "bus-x9bus"
    } else {
        "bus"
    }
}

fn bus_session_id_with_prefix(prefix: &str, stem: &str, recipient: &BusParty) -> Option<String> {
    let agent = recipient.catalog_agent()?;
    Some(format!(
        "{prefix}-{}-{agent}-{}",
        id_part(stem),
        id_part(&recipient.session)
    ))
}

/// Catalog identity of the messages one ledger delivered to one session.
///
/// Separate `.x9bus` and legacy `.codescribe` ledgers with the same filename
/// (`channel-5.jsonl`) receive distinct catalog identities while preserving
/// existing `.codescribe` IDs and linked-path equivalence.
pub fn bus_session_id(ledger: &Path, recipient: &BusParty) -> Option<String> {
    let stem = ledger_stem(ledger)?;
    bus_session_id_with_prefix(bus_ledger_prefix(ledger), stem, recipient)
}

fn id_part(value: &str) -> String {
    value
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// One catalog session to admit: a ledger's human messages to one recipient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BusSessionSeed {
    pub session_id: String,
    pub recipient: BusParty,
    /// Catalog agent of the recipient session (`claude`, `codex`, …).
    pub recipient_agent: &'static str,
    pub source_path: PathBuf,
    pub human_messages: usize,
    pub last_at: DateTime<Utc>,
}

/// Seed one catalog session per ledger and recipient that received human
/// speech. `modified_since_ns` skips ledgers untouched since a hot-window
/// cutoff; `None` replays every ledger (full rebuild).
pub fn bus_session_seeds(user_home: &Path, modified_since_ns: Option<u128>) -> Vec<BusSessionSeed> {
    let mut seeds = Vec::new();
    for ledger in discover_bus_ledgers(user_home) {
        if let Some(cutoff) = modified_since_ns {
            let modified = std::fs::metadata(&ledger)
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|age| age.as_nanos());
            if modified.is_some_and(|modified| modified < cutoff) {
                continue;
            }
        }
        let Ok(replay) = read_bus_ledger(&ledger) else {
            continue;
        };
        seeds.extend(seeds_for_ledger(&ledger, &replay));
    }
    seeds
}

fn seeds_for_ledger(ledger: &Path, replay: &BusReplay) -> Vec<BusSessionSeed> {
    let Some(stem) = ledger_stem(ledger) else {
        return Vec::new();
    };
    let prefix = bus_ledger_prefix(ledger);
    let mut by_session: BTreeMap<String, BusSessionSeed> = BTreeMap::new();
    for message in replay.messages.iter().filter(|m| m.kind.is_human()) {
        for recipient in &message.recipients {
            let (Some(session_id), Some(recipient_agent)) = (
                bus_session_id_with_prefix(prefix, stem, recipient),
                recipient.catalog_agent(),
            ) else {
                continue;
            };
            let seed = by_session
                .entry(session_id.clone())
                .or_insert_with(|| BusSessionSeed {
                    session_id,
                    recipient: recipient.clone(),
                    recipient_agent,
                    source_path: ledger.to_path_buf(),
                    human_messages: 0,
                    last_at: message.at,
                });
            seed.human_messages += 1;
            seed.last_at = seed.last_at.max(message.at);
        }
    }
    by_session.into_values().collect()
}

/// Frames of one bus catalog session: the human messages its recipient
/// received, and that recipient's own replies, in time order.
///
/// `None` when no recipient in the ledger owns `session_id` — a stale
/// catalog row, never a reason to attribute someone else's messages.
pub fn bus_session_frames(
    ledger: &Path,
    replay: &BusReplay,
    session_id: &str,
    cwd: Option<&str>,
) -> Option<Vec<TimelineEntry>> {
    let recipient = bus_session_recipient(ledger, replay, session_id)?;
    let source_path = ledger.display().to_string();
    let frames = replay
        .messages
        .iter()
        .filter_map(|message| {
            let (role, frame_kind) = if message.kind.is_human() {
                message_recipient(message, recipient)?;
                ("user", FrameKind::UserMsg)
            } else if message
                .sender
                .as_ref()
                .is_some_and(|sender| sender.same_session(recipient))
            {
                ("assistant", FrameKind::AgentReply)
            } else {
                return None;
            };
            let mut frame = build_timeline_entry(
                message.at,
                CODESCRIBE_AGENT,
                session_id,
                role,
                frame_text(message),
                TimelineEntryMeta {
                    cwd: cwd.map(str::to_owned),
                    frame_kind: Some(frame_kind),
                    timestamp_source: Some(TIMESTAMP_SOURCE.to_owned()),
                    source_path: Some(source_path.clone()),
                    source_line_span: Some((
                        message.source.payload_line,
                        message.source.payload_line,
                    )),
                    ..TimelineEntryMeta::default()
                },
            );
            frame.utterance_provenance = Some(Box::new(message_provenance(message, ledger, cwd)));
            Some(frame)
        })
        .collect();
    Some(frames)
}

fn bus_session_recipient<'a>(
    ledger: &Path,
    replay: &'a BusReplay,
    session_id: &str,
) -> Option<&'a BusParty> {
    let stem = ledger_stem(ledger)?;
    let prefix = bus_ledger_prefix(ledger);
    replay
        .messages
        .iter()
        .flat_map(|message| &message.recipients)
        .find(|party| {
            bus_session_id_with_prefix(prefix, stem, party).as_deref() == Some(session_id)
        })
}

fn message_recipient<'a>(message: &'a BusMessage, recipient: &BusParty) -> Option<&'a BusParty> {
    message
        .recipients
        .iter()
        .find(|party| party.same_session(recipient))
}

/// Frame body in the shapes the intents classifier already reads.
///
/// Speech is wrapped in the `<codescribe>` envelope dictation carries into
/// agent prompts, so a bus take gets the same `voice_transcript` provenance,
/// `[voice]` marker and ASR garble gate. Typed text stays verbatim: the bus
/// records no boundary between what the operator wrote and what they pasted,
/// so only markup the operator typed (`>` quotes, fences) marks a reference.
fn frame_text(message: &BusMessage) -> String {
    match message.kind {
        BusMessageKind::Spoken { .. } => format!("<codescribe>{}</codescribe>", message.text),
        BusMessageKind::Typed | BusMessageKind::AgentReply => message.text.clone(),
    }
}

fn channel_of_session(session: &str) -> Option<&str> {
    let rest = session.strip_prefix(CHANNEL_SESSION_PREFIX)?;
    let (digits, _) = rest.split_once('-')?;
    (!digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())).then_some(digits)
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn stable_channel_id(session: &str) -> Option<&str> {
    let channel = channel_of_session(session)?;
    let uuid = session.get(CHANNEL_SESSION_PREFIX.len() + channel.len() + 1..)?;
    (uuid.len() == 36
        && uuid.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        }))
    .then_some(session)
}

fn transport_id(id: &str) -> bool {
    id.len() == 24
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn record_source(row: &Map<String, Value>, field: &str, payload_line: u64) -> BusSourceReceipt {
    let stable_id = str_field(row, field)
        .filter(|id| transport_id(id) && str_field(row, "source_event_id") == Some(*id))
        .map(str::to_owned);
    BusSourceReceipt {
        phase: stable_id.clone(),
        wire_message: stable_id.clone(),
        stable_id,
        payload_line,
        delivery_at: timestamp_field(row, "hold_until")
            .or_else(|| timestamp_field(row, "emitted_at")),
        first_observed: false,
    }
}

fn message_provenance(
    message: &BusMessage,
    ledger: &Path,
    cwd: Option<&str>,
) -> UtteranceProvenance {
    let (author, transport, time_basis, acoustically_certified, namespace) = match message.kind {
        BusMessageKind::Spoken { certified } => (
            UtteranceAuthor::HumanOperator,
            UtteranceTransport::BusVoice,
            if message.source.first_observed {
                EventTimeBasis::LedgerFirstObserved
            } else {
                EventTimeBasis::LedgerRecorded
            },
            Some(certified),
            "voice",
        ),
        BusMessageKind::Typed => (
            UtteranceAuthor::HumanOperator,
            UtteranceTransport::BusText,
            EventTimeBasis::LedgerRecorded,
            None,
            "typed",
        ),
        BusMessageKind::AgentReply => (
            UtteranceAuthor::Assistant,
            UtteranceTransport::BusText,
            EventTimeBasis::LedgerRecorded,
            None,
            "reply",
        ),
    };
    let source = &message.source;
    let key = if let Some(id) = &source.stable_id {
        provenance_key(&["codescribe-bus", namespace, id])
    } else {
        let line = source.payload_line.to_string();
        provenance_key(&[
            "codescribe-bus",
            namespace,
            "row",
            &ledger.to_string_lossy(),
            &line,
        ])
    };
    UtteranceProvenance {
        event_key: key,
        author,
        author_basis: AuthorBasis::LedgerDelivery,
        verified_person: None,
        transport,
        origin: if author == UtteranceAuthor::HumanOperator {
            MessageOrigin::Person
        } else {
            MessageOrigin::Unstated
        },
        event_time: Some(message.at),
        time_basis,
        scope_basis: if cwd.is_some() {
            UtteranceScopeBasis::RecipientRoute
        } else {
            UtteranceScopeBasis::Unknown
        },
        source_span: (source.payload_line, source.payload_line),
        source_block: None,
        source_part: 0,
        provider_event_id: None,
        delivery_time: source.delivery_at,
        native_delivery: None,
        acoustically_certified,
        classification_safe: true,
    }
}

fn provenance_key(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }
    format!("bus:{:x}", hasher.finalize())
}

fn bridge_id(parts: &[&str]) -> String {
    format!("{:x}", Sha256::digest(parts.join("\0")))[..24].to_owned()
}

fn revision_part(row: &Map<String, Value>) -> String {
    row.get("reducer_revision")
        .and_then(Value::as_i64)
        .map(|revision| revision.to_string())
        .unwrap_or_default()
}

fn str_field<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key).and_then(Value::as_str)
}

fn timestamp_field(object: &Map<String, Value>, key: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(str_field(object, key)?.trim())
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

fn parties(value: Option<&Value>) -> Vec<BusParty> {
    let mut parties: Vec<BusParty> = value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .filter_map(BusParty::from_object)
        .collect();
    parties.sort();
    parties.dedup_by(|left, right| left.same_session(right));
    parties
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ALPHA: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const BETA: &str = "bbbbbbbb-0000-4000-8000-000000000002";
    const TAKE: &str = "agent-channel-0-cccccccc-0000-4000-8000-000000000003";
    const SPOKEN: &str = "Let's ship the synthetic voice lane today and keep the gates green";

    fn recipients() -> Value {
        json!([
            {"name": "alpha", "provider": "claude-code", "provider_session_id": ALPHA, "channel": "1"},
            {"name": "beta", "provider": "codex", "provider_session_id": BETA, "channel": "2"},
        ])
    }

    fn evidence(revision: i64, action: &str, text: &str, at: &str) -> Value {
        json!({
            "schema": EVIDENCE_SCHEMA,
            "session_id": TAKE,
            "audience": "*",
            "reducer_revision": revision,
            "reducer_action": action,
            "rendered_text": text,
            "emitted_at": at,
            "recipients": recipients(),
        })
    }

    fn channel_row(state: &str, at: &str) -> Value {
        json!({
            "schema": CHANNEL_SESSION_SCHEMA,
            "kind": "channel_session",
            "session_id": TAKE,
            "channel": "0",
            "state": state,
            "opened_at": "2026-01-02T10:00:00.000000Z",
            "emitted_at": at,
        })
    }

    fn ledger(rows: &[Value]) -> String {
        rows.iter().map(|row| format!("{row}\n")).collect()
    }

    /// Shape of a real broadcast take: growing snapshots, two coverage
    /// revisions of the full text, the close, then the receiver's reply.
    fn broadcast_take() -> String {
        ledger(&[
            channel_row("open", "2026-01-02T10:00:00.000000Z"),
            evidence(
                1,
                "apply_ledger_decision",
                "Let's ship the synthetic",
                "2026-01-02T10:00:05.000000Z",
            ),
            evidence(
                2,
                "apply_ledger_decision",
                "Let's ship the synthetic voice lane",
                "2026-01-02T10:00:09.000000Z",
            ),
            evidence(10, "seal_coverage", SPOKEN, "2026-01-02T10:00:20.000000Z"),
            evidence(11, "seal_coverage", SPOKEN, "2026-01-02T10:00:20.500000Z"),
            channel_row("sealed", "2026-01-02T10:00:23.000000Z"),
            json!({
                "schema": AGENT_REPLY_SCHEMA,
                "kind": "agent_reply",
                "name": "alpha",
                "provider": "claude-code",
                "provider_session_id": ALPHA,
                "text": "Shipping the synthetic lane now.",
                "emitted_at": "2026-01-02T10:00:40Z",
                "recipients": recipients(),
            }),
        ])
    }

    #[test]
    fn closed_take_delivers_its_latest_snapshot_once() {
        let replay = replay_bus_ledger(&broadcast_take());
        let spoken: Vec<_> = replay
            .messages
            .iter()
            .filter(|message| message.kind.is_human())
            .collect();
        assert_eq!(spoken.len(), 1);
        assert_eq!(spoken[0].text, SPOKEN);
        // Ledger refused terminal certification: words delivered, uncertified.
        assert_eq!(spoken[0].kind, BusMessageKind::Spoken { certified: false });
        // The take is dated when the operator started speaking.
        assert_eq!(spoken[0].at.to_rfc3339(), "2026-01-02T10:00:05+00:00");
        assert_eq!(spoken[0].recipients.len(), 2);
        assert_eq!(replay.open_takes, 0);
        assert_eq!(replay.skipped_records(), 0);
    }

    #[test]
    fn open_take_is_counted_not_delivered() {
        let body = ledger(&[
            channel_row("open", "2026-01-02T10:00:00Z"),
            evidence(
                1,
                "apply_ledger_decision",
                "still speaking",
                "2026-01-02T10:00:05Z",
            ),
        ]);
        let replay = replay_bus_ledger(&body);
        assert!(replay.messages.is_empty());
        assert_eq!(replay.open_takes, 1);
    }

    #[test]
    fn terminal_seal_certifies_the_take() {
        let body = ledger(&[
            evidence(4, TERMINAL_SEAL, "make it testable", "2026-01-02T11:00:00Z"),
            channel_row("sealed", "2026-01-02T11:00:02Z"),
        ]);
        let replay = replay_bus_ledger(&body);
        assert_eq!(
            replay.messages[0].kind,
            BusMessageKind::Spoken { certified: true }
        );
    }

    #[test]
    fn typed_messages_and_unreadable_records_are_accounted() {
        let body = format!(
            "{}not json\n{}\n",
            ledger(&[json!({
                "schema": AGENT_USER_MESSAGE_SCHEMA,
                "source": "typed",
                "name": "beta",
                "provider": "codex",
                "provider_session_id": BETA,
                "text": "run the install target",
                "emitted_at": "2026-01-02T12:00:00Z",
            })]),
            json!({"schema": BUS_CHUNK_SCHEMA, "part": 0, "parts": 2}),
        );
        let replay = replay_bus_ledger(&body);
        assert_eq!(replay.messages.len(), 1);
        assert_eq!(replay.messages[0].kind, BusMessageKind::Typed);
        assert_eq!(replay.messages[0].recipients[0].session, BETA);
        assert_eq!(replay.malformed_lines, 1);
        assert_eq!(replay.chunk_records, 1);
    }

    #[test]
    fn each_recipient_gets_its_own_session_with_only_its_messages() {
        let path = Path::new("/bus/events/2026_0102/dddddddd-0000.compressed.jsonl");
        let replay = replay_bus_ledger(&broadcast_take());
        let seeds = seeds_for_ledger(path, &replay);
        let ids: Vec<_> = seeds.iter().map(|seed| seed.session_id.clone()).collect();
        assert_eq!(
            ids,
            [
                format!("bus-dddddddd-0000-claude-{ALPHA}"),
                format!("bus-dddddddd-0000-codex-{BETA}"),
            ]
        );

        let alpha_session = format!("bus-dddddddd-0000-claude-{ALPHA}");
        let frames = bus_session_frames(path, &replay, &alpha_session, Some("/repo/demo")).unwrap();
        let shape: Vec<_> = frames
            .iter()
            .map(|frame| (frame.role.as_str(), frame.frame_kind))
            .collect();
        assert_eq!(
            shape,
            vec![
                ("user", Some(FrameKind::UserMsg)),
                ("assistant", Some(FrameKind::AgentReply)),
            ]
        );
        assert!(frames.iter().all(|frame| frame.agent == CODESCRIBE_AGENT
            && frame.cwd.as_deref() == Some("/repo/demo")
            && frame.timestamp_source.as_deref() == Some(TIMESTAMP_SOURCE)));
        assert_eq!(
            frames[0].message,
            format!("<codescribe>{SPOKEN}</codescribe>")
        );
        assert_eq!(frames[1].message, "Shipping the synthetic lane now.");

        // Beta heard the take but did not send the reply.
        let beta_session = format!("bus-dddddddd-0000-codex-{BETA}");
        let frames = bus_session_frames(path, &replay, &beta_session, None).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].role, "user");

        assert!(bus_session_frames(path, &replay, "bus-unknown", None).is_none());
    }

    #[test]
    fn typed_text_stays_verbatim_and_only_speech_gets_the_voice_envelope() {
        let typed = BusMessage {
            kind: BusMessageKind::Typed,
            take_id: None,
            at: Utc::now(),
            text:
                "Please do these tasks:\n1. Fix terminal colors.\n2. Preserve my existing session."
                    .to_owned(),
            recipients: Vec::new(),
            audience: None,
            sender: None,
            source: BusSourceReceipt::default(),
        };
        assert_eq!(frame_text(&typed), typed.text);
        let spoken = BusMessage {
            kind: BusMessageKind::Spoken { certified: true },
            text: "make it testable".to_owned(),
            ..typed
        };
        assert_eq!(
            frame_text(&spoken),
            "<codescribe>make it testable</codescribe>"
        );
    }

    #[test]
    fn every_bus_and_transcription_root_is_an_approved_source_root() {
        let transcriptions = crate::importers::codescribe::TRANSCRIPTIONS_ROOTS_RELATIVE;
        for root in BUS_ROOTS_RELATIVE.into_iter().chain(transcriptions) {
            assert!(
                crate::source_path::DEFAULT_SOURCE_ROOT_RELATIVE.contains(&root),
                "{root} must be an approved source root"
            );
        }
    }

    fn scratch_home(name: &str) -> PathBuf {
        let home = std::env::temp_dir().join(format!(
            "aicx-bus-roots-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time before unix epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&home).expect("create scratch home");
        home
    }

    fn touch(path: &Path) {
        std::fs::create_dir_all(path.parent().expect("ledger has a parent")).expect("create dir");
        std::fs::write(path, "").expect("write ledger");
    }

    #[test]
    fn ledgers_under_the_x9bus_and_the_codescribe_root_are_both_discovered() {
        let home = scratch_home("both");
        let current = home.join(".x9bus/agent-bridge/buses");
        let legacy = home.join(".codescribe/agent-bridge/buses");
        touch(&current.join("channel-5.jsonl"));
        touch(&current.join("events/2026_1126/channel-5.compressed.jsonl"));
        touch(&legacy.join("channel-5.jsonl"));
        touch(&legacy.join("events/2026_1110/channel-1.compressed.jsonl"));

        let ledgers = discover_bus_ledgers(&home);
        assert_eq!(ledgers.len(), 4, "{ledgers:?}");
        assert!(ledgers.contains(&current.join("channel-5.jsonl")));
        assert!(ledgers.contains(&legacy.join("channel-5.jsonl")));
        assert!(ledgers.contains(&current.join("events/2026_1126/channel-5.compressed.jsonl")));
        assert!(ledgers.contains(&legacy.join("events/2026_1110/channel-1.compressed.jsonl")));
        std::fs::remove_dir_all(&home).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_ledger_reachable_under_both_roots_is_listed_once() {
        let home = scratch_home("linked");
        let current = home.join(".x9bus/agent-bridge/buses");
        touch(&current.join("channel-5.jsonl"));
        std::fs::create_dir_all(home.join(".codescribe/agent-bridge")).expect("create legacy dir");
        std::os::unix::fs::symlink(&current, home.join(".codescribe/agent-bridge/buses"))
            .expect("link legacy bus root to the current one");

        let ledgers = discover_bus_ledgers(&home);
        assert_eq!(ledgers, vec![current.join("channel-5.jsonl")]);
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn same_named_ledgers_across_separate_roots_receive_distinct_session_ids() {
        let home = scratch_home("distinct-ids");
        let current = home.join(".x9bus/agent-bridge/buses/channel-5.jsonl");
        let legacy = home.join(".codescribe/agent-bridge/buses/channel-5.jsonl");
        let body = broadcast_take();
        std::fs::create_dir_all(current.parent().unwrap()).unwrap();
        std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
        std::fs::write(&current, &body).unwrap();
        std::fs::write(&legacy, &body).unwrap();

        let seeds = bus_session_seeds(&home, None);
        let alpha_ids: std::collections::BTreeSet<_> = seeds
            .iter()
            .filter(|seed| seed.recipient.session == ALPHA)
            .map(|seed| seed.session_id.clone())
            .collect();
        assert_eq!(
            alpha_ids,
            std::collections::BTreeSet::from([
                format!("bus-channel-5-claude-{ALPHA}"),
                format!("bus-x9bus-channel-5-claude-{ALPHA}"),
            ])
        );
        std::fs::remove_dir_all(&home).ok();
    }

    #[test]
    fn channel_session_ids_parse_only_the_channel_shape() {
        assert_eq!(channel_of_session(TAKE), Some("0"));
        assert_eq!(channel_of_session("agent-channel-12-x"), Some("12"));
        assert_eq!(channel_of_session("agent-channel--x"), None);
        assert_eq!(channel_of_session("dictation-1"), None);
    }

    #[test]
    fn streaming_reader_skips_non_utf8_rows_and_incomplete_tail_without_aborting() {
        let first = format!(
            "{}\n",
            json!({
                "schema": AGENT_USER_MESSAGE_SCHEMA,
                "source": "typed",
                "name": "beta",
                "provider": "codex",
                "provider_session_id": BETA,
                "text": "before corrupt row",
                "emitted_at": "2026-01-02T12:00:00Z",
            })
        );
        let second = format!(
            "{}\n",
            json!({
                "schema": AGENT_USER_MESSAGE_SCHEMA,
                "source": "typed",
                "name": "beta",
                "provider": "codex",
                "provider_session_id": BETA,
                "text": "after corrupt row",
                "emitted_at": "2026-01-02T12:01:00Z",
            })
        );
        let mut raw = Vec::new();
        raw.extend_from_slice(first.as_bytes());
        raw.extend_from_slice(b"{\"bad_utf8\": \"\xff\xfe\"}\n");
        raw.extend_from_slice(second.as_bytes());
        raw.extend_from_slice(b"{\"incomplete_tail\": \"\xf0\x9f");

        let replay = replay_bus_reader(std::io::Cursor::new(raw)).expect("stream replay");
        assert_eq!(replay.messages.len(), 2);
        assert_eq!(replay.messages[0].text, "before corrupt row");
        assert_eq!(replay.messages[1].text, "after corrupt row");
        assert_eq!(replay.malformed_lines, 2);
    }
}
