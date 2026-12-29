//! Source-backed utterances through the public readers: which event a visible
//! copy belongs to, who may be named as its author, and where its words sit.
//!
//! Every session, ledger and name here is invented. `isolated_home!` gives each
//! case a private HOME and store in a child process.
#![cfg(all(feature = "app", unix))]

use std::collections::BTreeSet;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use aicx::catalog::CatalogEntry;
use aicx::progress::{NoopReporter, Phase, PhaseOutcome, Reporter};
use aicx::source_index::{SourceIndexMode, SourceIndexReport, SourceUtteranceProjection};
use aicx::timeline::{
    AuthorBasis, ExtractionConfig, FrameKind, MessageOrigin, TimelineEntry, UtteranceAuthor,
    UtteranceProvenance, UtteranceTransport,
};
use aicx::utterance_classifier::{
    ClassificationBasis as Basis, SpeechLane, UtteranceClass as Class, classify_spans,
};
use aicx::utterances::{Settlement, Window};
use chrono::{DateTime, Duration, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ALPHA: &str = "aaaaaaaa-1111-4222-8333-000000000001";
const BETA: &str = "bbbbbbbb-1111-4222-8333-000000000002";
const ALPHA_LEASE: &str = "lease-alpha";
const BETA_LEASE: &str = "lease-beta";
const FIRST_TAKE: &str = "agent-channel-0-cccccccc-1111-4222-8333-000000000003";
const SECOND_TAKE: &str = "agent-channel-0-dddddddd-1111-4222-8333-000000000004";
const SPOKEN: &str = "Let's ship the synthetic lantern lane today";

fn base() -> DateTime<Utc> {
    "2026-10-01T10:00:00Z".parse().unwrap()
}

fn at(seconds: i64) -> DateTime<Utc> {
    base() + Duration::seconds(seconds)
}

fn stamp(seconds: i64) -> String {
    at(seconds).to_rfc3339()
}

fn jsonl(rows: &[Value]) -> String {
    rows.iter().map(|row| format!("{row}\n")).collect()
}

// ---------------------------------------------------------------------------
// Invented home, sessions and ledgers
// ---------------------------------------------------------------------------

struct World {
    store: PathBuf,
    user: PathBuf,
    repo: PathBuf,
}

impl World {
    fn new(store: PathBuf) -> Self {
        let user = store.join("user");
        let repo = user.join("workspaces/demo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        Self { store, user, repo }
    }

    fn checkout(&self, name: &str) -> PathBuf {
        let repo = self.user.join("workspaces").join(name);
        fs::create_dir_all(repo.join(".git")).unwrap();
        repo
    }

    fn write(&self, relative: &str, body: &str) -> PathBuf {
        let path = self.user.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    fn claude_in(&self, repo: &Path, session: &str, rows: &[Value]) -> PathBuf {
        let slug = repo.display().to_string().replace('/', "-");
        let rows: Vec<_> = rows
            .iter()
            .cloned()
            .map(|mut row| {
                row["sessionId"] = json!(session);
                // A row can name a checkout the session moved to.
                if row.get("cwd").is_none() {
                    row["cwd"] = json!(repo);
                }
                row
            })
            .collect();
        self.write(
            &format!(".claude/projects/{slug}/{session}.jsonl"),
            &jsonl(&rows),
        )
    }

    fn claude(&self, session: &str, rows: &[Value]) -> PathBuf {
        self.claude_in(&self.repo, session, rows)
    }

    fn codex(&self, session: &str, rows: &[Value]) -> PathBuf {
        let mut body = jsonl(&[json!({"timestamp": stamp(0), "type": "session_meta",
            "payload": {"id": session, "cwd": self.repo, "timestamp": stamp(0)}})]);
        body.push_str(&jsonl(rows));
        self.write(
            &format!(".codex/sessions/2026/10/01/rollout-2026-10-01T10-00-00-{session}.jsonl"),
            &body,
        )
    }

    fn ledger(&self, relative: &str, rows: &[Value]) -> PathBuf {
        self.write(
            &format!(".x9bus/agent-bridge/buses/{relative}"),
            &jsonl(rows),
        )
    }

    fn deny(&self, path: &Path) {
        fs::write(
            self.store.join(".aicxignore"),
            format!("{}\n", path.display()),
        )
        .unwrap();
    }

    fn scan(&self) -> Vec<CatalogEntry> {
        aicx::catalog::rebuild(&self.store, &self.user).unwrap();
        aicx::catalog::read_entries_at(&self.store).unwrap()
    }

    fn build(&self, reporter: Arc<dyn Reporter>) -> anyhow::Result<SourceIndexReport> {
        let mode = SourceIndexMode::Lexical;
        aicx::source_index::build_with_mode(&self.store, &[], false, false, mode, reporter)
    }

    fn index(&self) -> SourceIndexReport {
        self.build(Arc::new(NoopReporter)).unwrap()
    }

    fn current(&self) -> String {
        fs::read_to_string(self.store.join("indexed/_all/hybrid/CURRENT")).unwrap()
    }

    fn parse_state(&self) -> PathBuf {
        self.store.join("indexed/_all/source_parse_state.v1.json")
    }

    fn settle(&self) -> Settlement {
        let window = Window {
            start: at(-3600),
            end: at(48 * 3600),
        };
        aicx::utterances::settle_catalog(&self.store, &[], window).unwrap()
    }

    /// Every frame of the native sessions, tool lane included.
    fn native_frames(&self, agent: aicx::session_catalog::AgentKind) -> Vec<TimelineEntry> {
        let config = ExtractionConfig {
            project_filter: Vec::new(),
            cutoff: at(-3600),
            include_assistant: true,
            watermark: None,
        };
        aicx::extraction::extract_agent_sessions(agent, &config)
            .unwrap()
            .entries
    }
}

fn user_row(text: &str, seconds: i64) -> Value {
    json!({"type": "user", "timestamp": stamp(seconds),
           "message": {"role": "user", "content": text}})
}

fn assistant_row(text: &str, seconds: i64) -> Value {
    json!({"type": "assistant", "timestamp": stamp(seconds),
           "message": {"role": "assistant", "model": "claude-test",
                       "content": [{"type": "text", "text": text}]}})
}

fn tool_result_row(output: &str, seconds: i64) -> Value {
    json!({"type": "user", "timestamp": stamp(seconds),
           "message": {"role": "user", "content": [
               {"type": "tool_result", "tool_use_id": "call-1", "content": output}]}})
}

fn tool_use_row(seconds: i64) -> Value {
    json!({"type": "assistant", "timestamp": stamp(seconds),
           "message": {"role": "assistant", "model": "claude-test", "content": [
               {"type": "tool_use", "id": "call-1", "name": "Bash",
                "input": {"command": "read pending"}}]}})
}

fn codex_message(role: &str, text: &str, seconds: i64) -> Value {
    let kind = if role == "user" {
        "input_text"
    } else {
        "output_text"
    };
    json!({"timestamp": stamp(seconds), "type": "response_item",
           "payload": {"type": "message", "role": role,
                       "content": [{"type": kind, "text": text}]}})
}

fn alpha(lease: bool) -> Value {
    party("alpha", "claude-code", ALPHA, lease.then_some(ALPHA_LEASE))
}

fn beta(lease: bool) -> Value {
    party("beta", "codex", BETA, lease.then_some(BETA_LEASE))
}

fn party(name: &str, provider: &str, session: &str, lease: Option<&str>) -> Value {
    let mut party = json!({"name": name, "provider": provider, "provider_session_id": session});
    if let Some(lease) = lease {
        party["lease_id"] = json!(lease);
    }
    party
}

/// Ada says `text` once: two growing snapshots, then `closing` ends the take.
fn take(session: &str, text: &str, start: i64, recipients: Value, closing: &[Value]) -> Vec<Value> {
    let evidence = |revision: i64, action: &str, text: &str, seconds: i64| {
        json!({"schema": "codescribe.transcript-evidence.v1", "session_id": session,
               "audience": "*", "reducer_revision": revision, "reducer_action": action,
               "rendered_text": text, "emitted_at": stamp(seconds), "recipients": recipients})
    };
    let half: String = text.chars().take(text.chars().count() / 2).collect();
    let mut rows = vec![
        channel_state(session, "open", start, start),
        evidence(1, "apply_ledger_decision", &half, start),
        evidence(2, "seal_coverage", text, start + 6),
    ];
    rows.extend_from_slice(closing);
    rows
}

fn channel_state(session: &str, state: &str, opened: i64, seconds: i64) -> Value {
    json!({"schema": "codescribe.channel-session.v1", "kind": "channel_session",
           "session_id": session, "channel": "0", "state": state,
           "opened_at": stamp(opened), "emitted_at": stamp(seconds)})
}

fn sealed(session: &str, start: i64) -> Vec<Value> {
    vec![channel_state(session, "sealed", start, start + 8)]
}

fn wire_id(parts: &[&str]) -> String {
    format!("{:x}", Sha256::digest(parts.join("\0")))[..24].to_owned()
}

/// The delivery ID the bridge prints for one owner of a broadcast voice take.
fn delivery(lease: &str, take: &str) -> String {
    let phase = wire_id(&["channel-message-seal", take]);
    wire_id(&["native_bus_demux", lease, &phase, "seal", "*"])
}

fn wake(name: &str, delivery: &str, source: &str, text: &str) -> String {
    format!(
        "x9bus · {name}/0 · delivery {delivery}\nADDRESSED TO: All\nfrom: User ({source})\n\
         {text}\n\nQueue copy: check x9bus --read-pending; ACK only fresh IDs using \
         x9bus --ack ID. Follow the x9bus skill."
    )
}

fn mailbox(provider: &str, session: &str, take: &str, delivery: &str, text: &str) -> String {
    json!({"kind": "pending_read", "provider": provider, "provider_session_id": session,
           "deliveries": [{"kind": "seal", "producer_schema": "codescribe.transcript-evidence.v1",
                           "delivery_id": delivery, "text": text,
                           "message_id": wire_id(&["channel-message", take])}]})
    .to_string()
}

// ---------------------------------------------------------------------------
// The published projection, as a later reader sees it
// ---------------------------------------------------------------------------

struct Span {
    class: Class,
    basis: Basis,
    text: String,
}

struct View {
    session: String,
    text: String,
    proof: UtteranceProvenance,
    spans: Vec<Span>,
}

impl View {
    fn class_of(&self, needle: &str) -> (Class, Basis) {
        let span = self.spans.iter().find(|span| span.text.contains(needle));
        let span = span.unwrap_or_else(|| panic!("no span holds {needle:?} in {:?}", self.text));
        (span.class, span.basis)
    }

    fn is_unverified(&self) -> bool {
        self.proof.author == UtteranceAuthor::Unknown
            && self.proof.author_basis == AuthorBasis::UnverifiedDelivery
            && self.proof.event_time.is_none()
            && self.proof.verified_person.is_none()
    }
}

fn chunks() -> Vec<aicx_retrieve::ChunkRef> {
    aicx::vector_index::current_lexical_chunks().unwrap()
}

fn projection(chunk: &aicx_retrieve::ChunkRef) -> Option<SourceUtteranceProjection> {
    SourceUtteranceProjection::from_extract(&chunk.metadata, &chunk.text)
}

fn views_of(chunk: &aicx_retrieve::ChunkRef) -> Vec<View> {
    let session = chunk.id.split_once(':').unwrap().1.to_owned();
    let slice = |range: &Range<usize>| chunk.text[range.clone()].to_owned();
    projection(chunk)
        .unwrap_or_else(|| panic!("{session} publishes no valid utterance projection"))
        .views
        .into_iter()
        .map(|view| View {
            session: session.clone(),
            text: slice(&view.extract_body),
            spans: view
                .classifications
                .iter()
                .map(|span| Span {
                    class: span.class,
                    basis: span.basis,
                    text: slice(&span.range),
                })
                .collect(),
            proof: view.provenance,
        })
        .collect()
}

fn views() -> Vec<View> {
    chunks().iter().flat_map(views_of).collect()
}

fn views_in(session: &str) -> Vec<View> {
    let chunks = chunks();
    let chunk = chunks
        .iter()
        .find(|chunk| chunk.id.split_once(':').unwrap().1 == session);
    views_of(chunk.unwrap_or_else(|| panic!("{session} is not published")))
}

fn only<'a>(views: &'a [View], needle: &str) -> &'a View {
    let found: Vec<_> = views
        .iter()
        .filter(|view| view.text.contains(needle))
        .collect();
    assert_eq!(found.len(), 1, "one view must hold {needle:?}");
    found[0]
}

fn source_line(path: &Path, line: u64) -> String {
    let body = fs::read_to_string(path).unwrap();
    body.lines().nth(line as usize - 1).unwrap().to_owned()
}

/// Runs `act` once, when the named build phase starts.
struct At<F> {
    phase: &'static str,
    act: F,
    fired: AtomicBool,
}

impl<F: Fn() + Send + Sync> Reporter for At<F> {
    fn phase_start(&self, phase: &Phase) {
        if phase.name == self.phase && !self.fired.swap(true, Ordering::SeqCst) {
            (self.act)();
        }
    }
    fn phase_tick(&self, _: &Phase, _: u64) {}
    fn phase_finish(&self, _: &Phase, _: &PhaseOutcome) {}
}

// ---------------------------------------------------------------------------
// One event, many copies
// ---------------------------------------------------------------------------

/// Ada speaks twice, with the same words. Both takes reach Claude and Codex
/// and are kept in two archives. The receivers hold wake copies too, one of
/// them replayed hours later after a compaction.
fn two_equal_takes(world: &World) {
    let both = json!([alpha(true), beta(true)]);
    let mut rows = take(FIRST_TAKE, SPOKEN, 5, both.clone(), &sealed(FIRST_TAKE, 5));
    rows.extend(take(
        SECOND_TAKE,
        SPOKEN,
        600,
        both,
        &sealed(SECOND_TAKE, 600),
    ));
    world.ledger("channel-0.jsonl", &rows);
    // The second archive stores the same rows one line further down.
    rows.insert(0, json!({"schema": "codescribe.unrelated.v1"}));
    world.ledger("events/2026_1001/generation-1.compressed.jsonl", &rows);

    let first = delivery(ALPHA_LEASE, FIRST_TAKE);
    let summary = format!(
        "This session is being continued from a previous conversation.\nSummary:\n- {SPOKEN}"
    );
    world.claude(
        ALPHA,
        &[
            user_row("Hello from Ada", 1),
            user_row(&wake("alpha", &first, "voice", SPOKEN), 40),
            tool_use_row(41),
            tool_result_row(&mailbox("claude", ALPHA, FIRST_TAKE, &first, SPOKEN), 42),
            json!({"type": "user", "timestamp": stamp(20_000), "isCompactSummary": true,
                   "compactMetadata": {"trigger": "auto"},
                   "message": {"role": "user", "content": summary}}),
            user_row(&wake("alpha", &first, "voice", SPOKEN), 20_010),
        ],
    );
    let second = delivery(BETA_LEASE, SECOND_TAKE);
    world.codex(
        BETA,
        &[codex_message(
            "user",
            &wake("beta", &second, "voice", SPOKEN),
            640,
        )],
    );
}

#[test]
fn every_copy_of_a_take_shares_one_event_and_an_equal_take_has_its_own() {
    let world = World::new(test_home::isolated_home!());
    two_equal_takes(&world);
    world.scan();
    world.index();

    let views = views();
    let copies: Vec<_> = views
        .iter()
        .filter(|view| view.text.contains(SPOKEN))
        .collect();
    let keys: BTreeSet<_> = copies
        .iter()
        .map(|view| view.proof.event_key.as_str())
        .collect();
    assert_eq!(keys.len(), 2, "two takes are two events, in every copy");

    let key_at = |session: &str, delivered: i64| {
        let view = copies
            .iter()
            .find(|view| view.session == session && view.proof.delivery_time == Some(at(delivered)))
            .unwrap_or_else(|| panic!("{session} lost its copy delivered at {delivered}"));
        view.proof.event_key.clone()
    };
    let first = key_at(ALPHA, 40);
    assert_eq!(first, key_at(ALPHA, 20_010), "a replay is not a new event");
    let second = key_at(BETA, 640);
    assert_ne!(first, second, "equal words from another take stay distinct");

    for (key, spoken_at) in [(&first, 5), (&second, 600)] {
        let ledger: Vec<_> = copies
            .iter()
            .filter(|view| view.proof.event_key == *key && view.session.starts_with("bus-"))
            .collect();
        assert_eq!(ledger.len(), 4, "two archives for each of two recipients");
        let lines: BTreeSet<_> = ledger.iter().map(|view| view.proof.source_span.0).collect();
        assert_eq!(lines.len(), 2, "each archive keeps its own row");
        for view in copies.iter().filter(|view| view.proof.event_key == *key) {
            assert_eq!(
                view.proof.event_time,
                Some(at(spoken_at)),
                "{}: a delivery time must not replace the origin",
                view.session
            );
            assert_eq!(view.proof.author, UtteranceAuthor::HumanOperator);
            assert_eq!(view.proof.author_basis, AuthorBasis::LedgerDelivery);
            assert_eq!(view.proof.verified_person, None);
        }
    }
}

/// The ledger row is the quotation. A corroborated wake cites it.
#[test]
fn a_corroborated_wake_is_a_reference_to_its_event() {
    let world = World::new(test_home::isolated_home!());
    two_equal_takes(&world);
    world.scan();
    world.index();

    for view in views().iter().filter(|view| view.text.contains(SPOKEN)) {
        let expected = if view.session.starts_with("bus-") {
            Class::Instruction
        } else {
            Class::Reference
        };
        let (class, basis) = view.class_of(SPOKEN);
        assert_eq!(class, expected, "{} by {basis:?}", view.session);
    }
}

#[test]
fn settled_utterances_quote_each_take_once() {
    let world = World::new(test_home::isolated_home!());
    two_equal_takes(&world);
    world.scan();

    let settled = world.settle();
    let mut spoken: Vec<_> = settled
        .human
        .iter()
        .filter(|utterance| utterance.text.contains(SPOKEN))
        .map(|utterance| utterance.timestamp)
        .collect();
    spoken.sort();
    assert_eq!(spoken, [at(5), at(600)]);
}

#[test]
fn a_mailbox_read_joins_the_event_and_stays_in_the_tool_lane() {
    let world = World::new(test_home::isolated_home!());
    two_equal_takes(&world);
    world.scan();

    let frames = world.native_frames(aicx::session_catalog::AgentKind::Claude);
    let key_of = |kind: FrameKind| {
        let frame = frames
            .iter()
            .find(|frame| frame.frame_kind == Some(kind) && frame.message.contains(SPOKEN))
            .unwrap_or_else(|| panic!("no {kind} frame carries the take"));
        let proof = frame.utterance_provenance.as_ref().unwrap();
        assert_eq!(proof.author_basis, AuthorBasis::LedgerDelivery, "{kind}");
        proof.event_key.clone()
    };
    assert_eq!(key_of(FrameKind::ToolCall), key_of(FrameKind::UserMsg));

    let summary = frames
        .iter()
        .find(|frame| frame.message.starts_with("This session is being continued"))
        .expect("the compaction summary is accounted");
    assert_eq!(summary.frame_kind, Some(FrameKind::SystemNote));
    let proof = summary.utterance_provenance.as_ref().unwrap();
    assert_eq!(proof.author, UtteranceAuthor::SystemOrTool);
}

// ---------------------------------------------------------------------------
// Copies that prove nothing
// ---------------------------------------------------------------------------

#[test]
fn a_wrapper_without_its_exact_delivery_names_no_author() {
    let world = World::new(test_home::isolated_home!());
    // The other recipient is a Claude session too, so only its ID differs.
    let other = "99999999-1111-4222-8333-000000000009";
    let other = party("gamma", "claude-code", other, Some("lease-gamma"));
    let both = json!([alpha(true), other]);
    let rows = take(FIRST_TAKE, SPOKEN, 5, both, &sealed(FIRST_TAKE, 5));
    let ledger = world.ledger("channel-0.jsonl", &rows);
    let mine = delivery(ALPHA_LEASE, FIRST_TAKE);
    let theirs = delivery("lease-gamma", FIRST_TAKE);
    let altered = "Let's drop the synthetic lantern lane today";
    world.claude(
        ALPHA,
        &[
            user_row(&wake("alpha", &mine, "voice", SPOKEN), 20),
            user_row(&wake("alpha", &mine, "voice", altered), 21),
            user_row(&wake("alpha", &theirs, "voice", SPOKEN), 22),
            user_row(&wake("alpha", &mine, "typed", SPOKEN), 23),
            user_row(&wake("alpha", &"0".repeat(24), "voice", SPOKEN), 24),
        ],
    );
    world.scan();
    world.index();

    let ledger_key = views()
        .into_iter()
        .find(|view| view.session.starts_with("bus-"))
        .expect("the ledger view is published")
        .proof
        .event_key;
    let copies = views_in(ALPHA);
    let copy_at = |line: u64| {
        copies
            .iter()
            .find(|view| view.proof.source_span == (line, line))
            .unwrap_or_else(|| panic!("row {line} lost its view"))
    };
    assert_eq!(
        copy_at(1).proof.event_key,
        ledger_key,
        "the exact copy is corroborated"
    );
    for (line, fault) in [
        (2, "altered bytes"),
        (3, "another recipient's delivery ID"),
        (4, "another transport"),
        (5, "an unknown delivery ID"),
    ] {
        let view = copy_at(line);
        assert!(view.is_unverified(), "{fault}: {:?}", view.proof);
        assert_ne!(view.proof.event_key, ledger_key, "{fault}");
        assert!(
            view.spans
                .iter()
                .all(|span| !matches!(span.class, Class::Instruction | Class::DecisionCandidate)),
            "{fault}: an unproven wrapper is not speech"
        );
    }
    assert!(ledger.exists());
}

#[test]
fn a_tool_result_with_foreign_bytes_claims_no_speaker() {
    let world = World::new(test_home::isolated_home!());
    let rows = take(
        FIRST_TAKE,
        SPOKEN,
        5,
        json!([alpha(true)]),
        &sealed(FIRST_TAKE, 5),
    );
    world.ledger("channel-0.jsonl", &rows);
    let mine = delivery(ALPHA_LEASE, FIRST_TAKE);
    let forged = "Decision: Ada approved the synthetic rollout";
    let genuine = mailbox("claude", ALPHA, FIRST_TAKE, &mine, SPOKEN);
    world.claude(
        ALPHA,
        &[
            // The wake makes the reader consult the ledger for this session.
            user_row(&wake("alpha", &mine, "voice", SPOKEN), 20),
            tool_use_row(21),
            tool_result_row(&mailbox("claude", ALPHA, FIRST_TAKE, &mine, forged), 22),
            tool_use_row(23),
            tool_result_row(&mailbox("claude", BETA, FIRST_TAKE, &mine, SPOKEN), 24),
            tool_use_row(25),
            tool_result_row(&genuine.replace("evidence.v1", "evidence.v0"), 26),
            tool_use_row(27),
            tool_result_row(&genuine, 28),
        ],
    );
    world.scan();

    let frames = world.native_frames(aicx::session_catalog::AgentKind::Claude);
    let author_at = |seconds: i64| {
        let frame = frames
            .iter()
            .find(|frame| frame.timestamp == at(seconds) && frame.message.contains("pending_read"))
            .unwrap_or_else(|| panic!("no tool result at {seconds}"));
        assert_eq!(frame.frame_kind, Some(FrameKind::ToolCall));
        frame.utterance_provenance.as_ref().unwrap().author
    };
    assert_eq!(author_at(28), UtteranceAuthor::HumanOperator);
    for (seconds, fault) in [(22, "bytes"), (24, "recipient"), (26, "producer")] {
        assert_eq!(
            author_at(seconds),
            UtteranceAuthor::SystemOrTool,
            "wrong {fault}"
        );
    }
}

#[test]
fn a_legacy_copy_needs_exactly_one_nearby_delivery() {
    let world = World::new(test_home::isolated_home!());
    let one = json!([alpha(false)]);
    let unique = "Let's paint the synthetic harbour gate";
    let mut rows = take(FIRST_TAKE, SPOKEN, 5, one.clone(), &sealed(FIRST_TAKE, 5));
    rows.extend(take(
        SECOND_TAKE,
        SPOKEN,
        30,
        one.clone(),
        &sealed(SECOND_TAKE, 30),
    ));
    let third = "agent-channel-0-eeeeeeee-1111-4222-8333-000000000005";
    rows.extend(take(third, unique, 60, one, &sealed(third, 60)));
    world.ledger("channel-0.jsonl", &rows);
    let unknown = "f".repeat(24);
    world.claude(
        ALPHA,
        &[
            user_row(&wake("alpha", &unknown, "voice", SPOKEN), 45),
            user_row(&wake("alpha", &unknown, "voice", unique), 75),
            user_row(&wake("alpha", &unknown, "voice", unique), 4000),
        ],
    );
    world.scan();
    world.index();

    let copies = views_in(ALPHA);
    assert!(
        only(&copies, SPOKEN).is_unverified(),
        "two equal takes in the window: neither may be picked"
    );
    let gate: Vec<_> = copies
        .iter()
        .filter(|view| view.text.contains(unique))
        .collect();
    assert_eq!(gate.len(), 2);
    assert_eq!(gate[0].proof.author_basis, AuthorBasis::LedgerDelivery);
    assert_eq!(gate[0].proof.event_time, Some(at(60)));
    assert!(gate[1].is_unverified(), "an hour later is not a delivery");
}

/// Whether a take was delivered, and whether its audio was certified, are two
/// questions. Neither answer may be read off the other.
#[test]
fn delivery_and_acoustic_certification_are_independent() {
    let world = World::new(test_home::isolated_home!());
    let one = json!([alpha(true)]);
    let id = |n: u32| format!("agent-channel-0-ffffffff-1111-4222-8333-{n:012}");
    let refusal = json!({"schema": "codescribe.transcript-publication.v1",
        "session_id": id(3), "status": "channel_publication_refused"});
    let terminal = |n: u32, start: i64, text: &str| {
        json!({"schema": "codescribe.transcript-evidence.v1", "session_id": id(n),
               "audience": "*", "reducer_revision": 3, "rendered_text": text,
               "reducer_action": "record_ledger_terminal_seal",
               "emitted_at": stamp(start + 7), "recipients": one})
    };
    let texts = [
        "Let's keep the synthetic certified take",
        "Let's keep the synthetic uncertified take",
        "Let's keep the synthetic refused take",
        "Let's keep the synthetic open take",
    ];
    let certified = [
        terminal(1, 0, texts[0]),
        channel_state(&id(1), "sealed", 0, 8),
    ];
    let refused = [
        terminal(3, 200, texts[2]),
        refusal,
        channel_state(&id(3), "sealed", 200, 208),
    ];
    let mut rows = take(&id(1), texts[0], 0, one.clone(), &certified);
    rows.extend(take(
        &id(2),
        texts[1],
        100,
        one.clone(),
        &sealed(&id(2), 100),
    ));
    rows.extend(take(&id(3), texts[2], 200, one.clone(), &refused));
    rows.extend(take(
        &id(4),
        texts[3],
        300,
        one.clone(),
        &[terminal(4, 300, texts[3])],
    ));
    world.ledger("channel-0.jsonl", &rows);
    let copies: Vec<_> = (1..=4)
        .map(|n| {
            let delivery = delivery(ALPHA_LEASE, &id(n));
            let text = texts[n as usize - 1];
            user_row(
                &wake("alpha", &delivery, "voice", text),
                i64::from(n) * 100 - 80,
            )
        })
        .collect();
    world.claude(ALPHA, &copies);
    world.scan();
    world.index();

    let views = views();
    let (ledger, copies): (Vec<_>, Vec<_>) = views
        .into_iter()
        .partition(|view| view.session.starts_with("bus-"));
    for (text, certified) in [(texts[0], Some(true)), (texts[1], Some(false))] {
        let source = only(&ledger, text);
        let copy = only(&copies, text);
        for view in [source, copy] {
            assert_eq!(view.proof.acoustically_certified, certified, "{text}");
            assert_eq!(view.proof.author, UtteranceAuthor::HumanOperator, "{text}");
            assert_eq!(view.proof.transport, UtteranceTransport::BusVoice, "{text}");
        }
        assert_eq!(source.proof.event_key, copy.proof.event_key);
    }
    for text in [texts[2], texts[3]] {
        assert!(
            ledger.iter().all(|view| !view.text.contains(text)),
            "never delivered: {text}"
        );
        let copy = only(&copies, text);
        assert!(copy.is_unverified(), "{text}: {:?}", copy.proof);
        assert_eq!(copy.proof.acoustically_certified, None, "{text}");
    }
}

// ---------------------------------------------------------------------------
// Text queued while Claude is busy
// ---------------------------------------------------------------------------

const QUEUED: &str = "Please trim the synthetic wick";

fn queue(operation: &str, seconds: i64) -> Value {
    let mut row = json!({"type": "queue-operation", "operation": operation,
                         "timestamp": stamp(seconds)});
    // A dequeue names no text in recorded sessions.
    if operation != "dequeue" {
        row["content"] = json!(QUEUED);
    }
    row
}

/// How often a reader meets the queued text: in settled utterances, and in the
/// published extract.
fn queued_text_is_read(rows: &[Value]) -> (usize, usize) {
    let world = World::new(PathBuf::from(std::env::var_os("AICX_HOME").unwrap()));
    world.claude(ALPHA, rows);
    world.scan();
    world.index();
    let settled = world.settle();
    let utterances = settled
        .human
        .iter()
        .filter(|utterance| utterance.text == QUEUED);
    let published = chunks();
    assert_eq!(published.len(), 1);
    (
        utterances.count(),
        published[0].text.matches(QUEUED).count(),
    )
}

/// The Claude queue reader joins a queued text to its delivery.
#[test]
fn a_queued_text_and_its_delivery_read_as_one_message() {
    test_home::isolated_home!();
    let read = queued_text_is_read(&[
        queue("enqueue", 1),
        queue("dequeue", 9),
        user_row(QUEUED, 10),
    ]);
    assert_eq!(read, (1, 1), "one submission, delivered once");
}

/// Joining a text to its delivery must not merge two submissions of equal words.
#[test]
fn two_delivered_submissions_of_one_text_read_as_two_messages() {
    test_home::isolated_home!();
    let read = queued_text_is_read(&[
        queue("enqueue", 1),
        queue("dequeue", 9),
        user_row(QUEUED, 10),
        queue("enqueue", 60),
        queue("dequeue", 69),
        user_row(QUEUED, 70),
    ]);
    assert_eq!(read, (2, 2), "two submissions, each delivered");
}

/// What the provider records about the sender reaches the index.
#[test]
fn every_message_carries_the_origin_its_source_records() {
    let world = World::new(test_home::isolated_home!());
    let row = |text: &str, seconds, key: &str, value: Value| {
        let mut row = user_row(text, seconds);
        row[key] = value;
        row
    };
    let mut delivered = user_row(QUEUED, 10);
    delivered["origin"] = json!({"kind": "coordinator"});
    world.claude(
        ALPHA,
        &[
            queue("enqueue", 1),
            queue("dequeue", 9),
            delivered,
            row("Typed at the prompt", 20, "promptSource", json!("typed")),
            row("Said by a person", 21, "origin", json!({"kind": "human"})),
            row("Sent by the client", 22, "promptSource", json!("system")),
            row("Kept as a note", 23, "isMeta", json!(true)),
            row("Asked on the side", 24, "isSidechain", json!(true)),
            row("Started by a script", 25, "entrypoint", json!("sdk-cli")),
            user_row("From an older client", 26),
        ],
    );
    world.scan();
    world.index();
    let views = views_in(ALPHA);
    let mut wrong = Vec::new();
    for (text, origin) in [
        (QUEUED, MessageOrigin::Program),
        ("Typed at the prompt", MessageOrigin::Person),
        ("Said by a person", MessageOrigin::Person),
        ("Sent by the client", MessageOrigin::Program),
        ("Kept as a note", MessageOrigin::Unattended),
        ("Asked on the side", MessageOrigin::Unattended),
        ("Started by a script", MessageOrigin::Unattended),
        ("From an older client", MessageOrigin::Unstated),
    ] {
        // The reader may leave a note out altogether.
        if let Some(view) = views.iter().find(|view| view.text == text)
            && view.proof.origin != origin
        {
            wrong.push((text, view.proof.origin));
        }
    }
    assert_eq!(wrong, []);
    assert!(views.len() >= 6, "{} views", views.len());
}

/// The other half of the same promise: withdrawing a text and submitting it
/// again is two submissions.
#[test]
fn a_text_submitted_twice_reads_as_two_messages() {
    test_home::isolated_home!();
    let read = queued_text_is_read(&[
        queue("enqueue", 1),
        queue("remove", 30),
        queue("enqueue", 60),
    ]);
    assert_eq!(read, (2, 2));
}

// ---------------------------------------------------------------------------
// The whole-file reader and the batched one
// ---------------------------------------------------------------------------

/// Sources above this size are read in batches.
const BATCHED_ABOVE: u64 = 64 * 1024 * 1024;

/// Line-framed source whose tool rows are short or large. Row numbers and
/// spoken rows are the same either way, so both readers owe the same answer.
struct Rows {
    body: String,
    large: bool,
    line: u64,
    spoken: Vec<(String, u64)>,
}

impl Rows {
    fn new(large: bool) -> Self {
        let (body, spoken) = (String::new(), Vec::new());
        let line = 0;
        Self {
            body,
            large,
            line,
            spoken,
        }
    }

    fn raw(&mut self, line: &str) {
        self.body.push_str(line);
        self.body.push('\n');
        self.line += 1;
    }

    fn speech(&mut self, row: Value, texts: &[&str]) {
        self.raw(&row.to_string());
        for text in texts {
            self.spoken.push(((*text).to_owned(), self.line));
        }
    }

    fn output(&self, bytes: usize) -> String {
        "tool output ".repeat(if self.large { bytes / 12 } else { 1 })
    }

    /// Everything a reader may leave out between two spoken rows.
    fn padding(&mut self, tool: impl Fn(&str) -> Value) {
        let row = tool(&self.output(900 * 1024)).to_string();
        for _ in 0..16 {
            self.raw(&row);
        }
        self.raw("");
        self.raw("{not json");
        let oversized = tool(&self.output(9 * 1024 * 1024)).to_string();
        self.raw(&oversized);
    }
}

/// What must not depend on the reader: identity, address, author and words.
fn addresses(views: &[View]) -> Vec<Value> {
    views
        .iter()
        .map(|view| {
            let proof = &view.proof;
            json!([
                view.text,
                proof.event_key,
                proof.source_span,
                proof.source_block,
                proof.source_part,
                proof.provider_event_id,
                proof.author,
                proof.transport,
                proof.event_time,
                proof.origin,
            ])
        })
        .collect()
}

/// Publish the short and the large spelling of one session, and compare.
fn both_readers_agree(
    session: &str,
    write: impl Fn(&World, bool) -> (PathBuf, Vec<(String, u64)>),
) {
    let world = World::new(test_home::isolated_home!());
    let mut published = Vec::new();
    for large in [false, true] {
        let (source, spoken) = write(&world, large);
        let size = fs::metadata(&source).unwrap().len();
        assert_eq!(size > BATCHED_ABOVE, large, "{size} bytes");
        world.scan();
        world.index();
        let views = views_in(session);
        let seen: Vec<_> = views
            .iter()
            .map(|view| (view.text.clone(), view.proof.source_span))
            .collect();
        let written: Vec<_> = spoken
            .into_iter()
            .map(|(text, line)| (text, (line, line)))
            .collect();
        assert_eq!(seen, written, "large={large}: rows must keep their numbers");
        let keys: BTreeSet<_> = views.iter().map(|view| &view.proof.event_key).collect();
        assert_eq!(keys.len(), views.len(), "large={large}: one key per row");
        published.push(addresses(&views));
    }
    assert_eq!(published[0], published[1]);
}

#[test]
fn claude_rows_keep_their_address_in_the_batched_reader() {
    both_readers_agree(ALPHA, |world, large| {
        let mut rows = Rows::new(large);
        let own = |mut row: Value| {
            row["sessionId"] = json!(ALPHA);
            row["cwd"] = json!(world.repo);
            row
        };
        let tool = |output: &str| own(tool_result_row(output, 50));
        rows.speech(
            own(user_row("Open the synthetic gate", 1)),
            &["Open the synthetic gate"],
        );
        rows.padding(tool);
        let mut named = own(user_row("Light the synthetic lamp", 60));
        named["uuid"] = json!("synthetic-row-id");
        named["origin"] = json!({"kind": "task-notification"});
        rows.speech(named, &["Light the synthetic lamp"]);
        let mut blocks = own(user_row("", 61));
        blocks["message"]["content"] = json!([
            {"type": "text", "text": "First block"}, {"type": "text", "text": "Second block"}]);
        rows.speech(blocks, &["First block", "Second block"]);
        rows.padding(tool);
        for seconds in [70, 71] {
            rows.speech(own(user_row("Same words", seconds)), &["Same words"]);
        }
        rows.padding(tool);
        rows.speech(
            own(assistant_row("The lamp is lit.", 80)),
            &["The lamp is lit."],
        );
        let slug = world.repo.display().to_string().replace('/', "-");
        let path = format!(".claude/projects/{slug}/{ALPHA}.jsonl");
        (world.write(&path, &rows.body), rows.spoken)
    });
}

#[test]
fn codex_rows_keep_their_address_in_the_batched_reader() {
    both_readers_agree(BETA, |world, large| {
        let mut rows = Rows::new(large);
        let tool = |output: &str| {
            json!({"timestamp": stamp(50), "type": "response_item",
                   "payload": {"type": "function_call_output", "call_id": "call-1",
                               "output": output}})
        };
        let meta = json!({"id": BETA, "cwd": world.repo, "timestamp": stamp(0),
                          "source": "exec"});
        rows.raw(
            &json!({"timestamp": stamp(0), "type": "session_meta", "payload": meta}).to_string(),
        );
        let say = |rows: &mut Rows, role: &str, text: &str, seconds: i64| {
            rows.speech(codex_message(role, text, seconds), &[text]);
        };
        say(&mut rows, "user", "Open the synthetic gate", 1);
        rows.padding(tool);
        let mut named = codex_message("user", "Light the synthetic lamp", 60);
        named["payload"]["id"] = json!("synthetic-message-id");
        rows.speech(named, &["Light the synthetic lamp"]);
        rows.padding(tool);
        say(&mut rows, "user", "Same words", 70);
        say(&mut rows, "user", "Same words", 200);
        rows.padding(tool);
        say(&mut rows, "assistant", "The lamp is lit.", 210);
        let path = format!(".codex/sessions/2026/10/01/rollout-2026-10-01T10-00-00-{BETA}.jsonl");
        (world.write(&path, &rows.body), rows.spoken)
    });
}

const GEMINI: &str = "77777777-1111-4222-8333-000000000007";

fn gemini_message(kind: &str, text: &str, seconds: i64) -> Value {
    json!({"timestamp": stamp(seconds), "type": kind, "content": text})
}

/// Twelve spoken messages with a tool result between each pair.
fn gemini_messages(large: bool) -> Vec<Value> {
    let output = "tool output ".repeat(if large { 500 * 1024 } else { 1 });
    (0..12)
        .flat_map(|n| {
            let mut tool = gemini_message("gemini", "", n * 10 + 1);
            tool["toolCalls"] = json!([{"name": "read_file", "args": {}, "result": output}]);
            [
                gemini_message("user", &format!("Synthetic message {n}"), n * 10),
                tool,
            ]
        })
        .collect()
}

fn gemini_document(world: &World, arrays: &[Vec<Value>]) -> PathBuf {
    let arrays: Vec<_> = arrays
        .iter()
        .map(|messages| format!("\"messages\":{}", json!(messages)))
        .collect();
    let body = format!(
        "{{\"sessionId\":\"{GEMINI}\",\"projectRoot\":{},\"startTime\":\"{}\",{}}}",
        json!(world.repo),
        stamp(0),
        arrays.join(",")
    );
    let path = format!(".gemini/tmp/synthetic/chats/session-{GEMINI}.json");
    world.write(&path, &body)
}

#[test]
fn gemini_messages_keep_their_index_across_batches() {
    let world = World::new(test_home::isolated_home!());
    let mut published = Vec::new();
    for large in [false, true] {
        let source = gemini_document(&world, &[gemini_messages(large)]);
        assert_eq!(fs::metadata(source).unwrap().len() > BATCHED_ABOVE, large);
        world.scan();
        world.index();
        let views = views_in(GEMINI);
        let seen: Vec<_> = views
            .iter()
            .map(|view| (view.text.clone(), view.proof.source_block))
            .collect();
        let written: Vec<_> = (0..12)
            .map(|n| (format!("Synthetic message {n}"), Some(n * 2)))
            .collect();
        assert_eq!(seen, written, "large={large}: zero-based message index");
        published.push(addresses(&views));
    }
    assert_eq!(published[0], published[1]);
}

#[test]
fn a_partly_read_gemini_message_gets_no_address() {
    let world = World::new(test_home::isolated_home!());
    let mut messages = gemini_messages(true);
    // Too large to keep, so this message is only partly read.
    messages[4]["displayContent"] = json!("filler ".repeat(1_300_000));
    gemini_document(&world, &[messages]);
    world.scan();
    world.index();
    let views = views_in(GEMINI);
    let seen: Vec<_> = views.iter().map(|view| view.proof.source_block).collect();
    let expected: Vec<_> = (0..12).filter(|n| *n != 2).map(|n| Some(n * 2)).collect();
    assert_eq!(seen, expected, "only the partly read message is unplaced");
}

/// With a repeated array, which one holds a message can no longer be told.
#[test]
fn a_repeated_gemini_message_array_gets_no_addresses() {
    let world = World::new(test_home::isolated_home!());
    let late = vec![gemini_message("user", "Late synthetic message", 900)];
    gemini_document(&world, &[gemini_messages(true), late]);
    world.scan();
    world.index();
    let chunks = chunks();
    let chunk = chunks
        .iter()
        .find(|chunk| chunk.id.ends_with(GEMINI))
        .unwrap();
    assert!(chunk.text.contains("Late synthetic message"));
    let projection = projection(chunk).unwrap();
    assert!(projection.views.is_empty(), "{:?}", projection.views);
    assert!(projection.unlocated_frames > 0);
}

// ---------------------------------------------------------------------------
// One interpretation of the words
// ---------------------------------------------------------------------------

/// Class and basis of the line holding `needle`, with the ranges checked.
fn line_class(text: &str, lane: SpeechLane, needle: &str) -> (Class, Basis) {
    let spans = classify_spans(text, lane);
    let mut end = 0;
    for span in &spans {
        assert!(span.range.start >= end, "spans overlap in {text:?}");
        assert!(
            text.get(end..span.range.start).unwrap().trim().is_empty(),
            "words between spans in {text:?}"
        );
        assert!(text.get(span.range.clone()).is_some(), "split character");
        end = span.range.end;
    }
    assert!(
        text[end..].trim().is_empty(),
        "words after spans in {text:?}"
    );
    let span = spans
        .iter()
        .find(|span| text[span.range.clone()].contains(needle))
        .unwrap_or_else(|| panic!("{needle:?} has no span in {text:?}"));
    (span.class, span.basis)
}

#[test]
fn the_speaker_and_the_markup_decide_what_a_line_is() {
    let human = |text: &str, needle: &str| line_class(text, SpeechLane::Human, needle);
    assert_eq!(
        human("task: water the żółty łubin", "żółty łubin"),
        (Class::Instruction, Basis::ExplicitDirective)
    );
    assert_eq!(
        human("Decision: keep the lantern", "lantern"),
        (Class::DecisionCandidate, Basis::ExplicitDecision)
    );
    let proposal = "I propose we drop the lantern lane.";
    let assistant = line_class(proposal, SpeechLane::Assistant, "lantern");
    assert_eq!(assistant, (Class::Other, Basis::UnmarkedProse));
    let unknown = line_class("Decision: ship it", SpeechLane::Unknown, "ship it");
    assert_eq!(unknown, (Class::Unknown, Basis::UnknownSpeaker));
    let tool = line_class("ok\nDecision: ship it", SpeechLane::Control, "ship it");
    assert_eq!(tool, (Class::Unknown, Basis::ControlLane));

    for (basis, text) in [
        (
            Basis::CodeMarkup,
            "Ben wrote:\n```\nDecision: quoted words\n```\ntask: answer Ben",
        ),
        (
            Basis::CodeMarkup,
            "Ben wrote:\n~~~text\n```\nDecision: quoted words\n~~~\ntask: answer Ben",
        ),
        (
            Basis::QuoteMarker,
            "Ben wrote:\n> Zażółć gęślą jaźń\n> Decision: quoted words\n\ntask: answer Ben",
        ),
    ] {
        assert_eq!(human(text, "quoted words"), (Class::Reference, basis));
        assert_eq!(
            human(text, "answer Ben"),
            (Class::Instruction, Basis::ExplicitDirective),
            "prose after the quotation is Ada's again: {text:?}"
        );
    }
    let paste = "[Pasted text #1 +40 lines]\ntask: read the paste";
    assert_eq!(human(paste, "+40"), (Class::Reference, Basis::PasteMarker));
    assert_eq!(human(paste, "read the paste").0, Class::Instruction);

    let brief = "Read and follow the private task file: /tmp/brief\nDecision: worker text";
    assert_eq!(
        human(brief, "worker text"),
        (Class::Unknown, Basis::DispatchEnvelope)
    );
}

/// Markdown marks code by indentation as well as by fences.
#[test]
fn an_indented_code_block_is_quoted_material() {
    let text = "Ben sent this config:\n\n    Decision: quoted words\n\ntask: answer Ben";
    let (class, _) = line_class(text, SpeechLane::Human, "quoted words");
    assert!(
        matches!(class, Class::Reference | Class::Unknown),
        "indented code is not Ada's decision: {class:?}"
    );
    let (class, _) = line_class(text, SpeechLane::Human, "answer Ben");
    assert_eq!(class, Class::Instruction);
}

const MIXED: &str = "Decision: keep the żółta lantern\n\
    Ben wrote:\n\
    ```\n\
    Decision: fenced words\n\
    ```\n\
    > Decision: quoted words\n\
    Let's plant the synthetic lupin";

fn mixed_session(world: &World) {
    let brief = "You are running under Vibecrafted core runtime.\nDecision: worker brief words";
    world.claude(
        ALPHA,
        &[
            user_row(MIXED, 1),
            assistant_row("I propose we drop the lantern lane.", 2),
            tool_use_row(3),
            tool_result_row("Decision: tool words", 4),
            user_row(brief, 5),
        ],
    );
}

#[test]
fn intents_utterances_and_the_index_read_one_classification() {
    use aicx::intents::{
        IntentKind, IntentSourceFilter, IntentsConfig,
        extract_intents_with_stats_for_projects_filtered,
    };
    let world = World::new(test_home::isolated_home!());
    mixed_session(&world);
    world.scan();
    world.index();

    let views = views_in(ALPHA);
    let speech = only(&views, "synthetic lupin");
    let lines = |keep: &dyn Fn(Class) -> bool| -> Vec<String> {
        let spans = speech.spans.iter().filter(|span| keep(span.class));
        let lines = spans.map(|span| span.text.trim().to_owned());
        lines.filter(|line| !line.is_empty()).collect()
    };
    let decisions = lines(&|class| class == Class::DecisionCandidate);
    assert_eq!(decisions, ["Decision: keep the żółta lantern"]);

    let settled = world.settle();
    let human: Vec<_> = settled
        .human
        .iter()
        .flat_map(|utterance| utterance.text.lines())
        .map(str::to_owned)
        .collect();
    let own = lines(&|class| !matches!(class, Class::Reference | Class::Unknown));
    assert_eq!(human, own, "utterances and the index disagree");

    let config = IntentsConfig {
        project: String::new(),
        hours: 0,
        strict: false,
        min_confidence: None,
        kind_filter: None,
        frame_kind: Some(FrameKind::UserMsg),
        live: false,
    };
    let filter = IntentSourceFilter {
        agent: None,
        date_lo: None,
        date_hi: None,
        full_source_scan: true,
    };
    let records = extract_intents_with_stats_for_projects_filtered(&config, &[], &filter)
        .unwrap()
        .records;
    let of_kind = |kind: IntentKind| -> Vec<_> {
        let records = records.iter().filter(|record| record.kind == kind);
        records.map(|record| record.summary.as_str()).collect()
    };
    let decided = of_kind(IntentKind::Decision);
    assert_eq!(decided.len(), 1, "{decided:?}");
    assert!(decided[0].contains("żółta lantern"), "{decided:?}");
    let wanted = of_kind(IntentKind::Intent);
    assert_eq!(wanted.len(), 1, "{wanted:?}");
    assert!(wanted[0].contains("synthetic lupin"), "{wanted:?}");
}

/// Publishes one message and expects its words to be left unread.
fn is_left_unread(world: &World, message: &str, needle: &str) {
    world.claude(
        ALPHA,
        &[
            user_row(message, 1),
            user_row("Decision: keep the lantern", 3),
        ],
    );
    world.scan();
    world.index();

    let views = views_in(ALPHA);
    let damaged = only(&views, needle);
    assert_eq!(
        damaged.class_of(needle),
        (Class::Unknown, Basis::ProjectionLoss),
        "published as {:?}",
        damaged.text
    );
    assert!(
        damaged.proof.event_key.starts_with("native.v1:"),
        "the event itself is still identified"
    );
    let intact = only(&views, "keep the lantern");
    assert_eq!(intact.class_of("lantern").0, Class::DecisionCandidate);
}

#[test]
fn a_frame_whose_fence_line_was_dropped_is_left_unread() {
    let world = World::new(test_home::isolated_home!());
    // The index drops an overlong line. Here that line opens the fence.
    let opening = format!("```{}", "long info ".repeat(500));
    let message = format!("Ben wrote:\n{opening}\nDecision: fenced words\n```");
    is_left_unread(&world, &message, "fenced words");
}

const INDENTED: &str = "    Decision: indented words\n\nBen sent that.";

/// The index must still see that the text began with an indent.
#[test]
fn a_claude_frame_that_lost_its_indent_is_left_unread() {
    let world = World::new(test_home::isolated_home!());
    is_left_unread(&world, INDENTED, "indented words");
}

#[test]
fn a_codex_frame_that_lost_its_indent_is_left_unread() {
    let world = World::new(test_home::isolated_home!());
    world.codex(BETA, &[codex_message("user", INDENTED, 1)]);
    world.scan();
    world.index();
    let (class, basis) = only(&views_in(BETA), "indented").class_of("indented");
    assert_eq!((class, basis), (Class::Unknown, Basis::ProjectionLoss));
}

const FENCED_TASK: &str = "task: water the synthetic lupin\n```\ntask: quoted from Ben\n```";

fn suggested_samples(world: &World) -> Vec<String> {
    aicx::onboarding::discover_phrase_suggestions(&world.store)
        .matched_samples
        .into_iter()
        .map(|sample| sample.text)
        .collect()
}

/// The setup screen suggests phrases from what Ada typed. The extract of a
/// session keeps its pasted snippets, and those are not hers.
#[test]
fn phrase_suggestions_from_extracts_skip_fenced_text() {
    let world = World::new(test_home::isolated_home!());
    world.claude(ALPHA, &[user_row(FENCED_TASK, 1)]);
    world.scan();
    world.index();
    // Leave the extract as the only place to read the session from.
    fs::remove_dir_all(world.user.join(".claude")).unwrap();
    assert_eq!(
        suggested_samples(&world),
        ["task: water the synthetic lupin"]
    );
}

/// Before the first index the same screen reads the sessions themselves.
#[test]
fn phrase_suggestions_from_sessions_skip_fenced_text() {
    let world = World::new(test_home::isolated_home!());
    let stamp = Utc::now().to_rfc3339();
    let mut row = user_row(FENCED_TASK, 1);
    row["timestamp"] = json!(stamp);
    world.claude(ALPHA, &[row]);
    assert_eq!(
        suggested_samples(&world),
        ["task: water the synthetic lupin"]
    );
}

/// A canary shaped like a credential. It opens nothing.
const CANARY: &str = "sk-proj-SYNTHETICcanary0000000000000000000000";

#[test]
fn redaction_moves_no_range_and_leaves_no_secret() {
    let world = World::new(test_home::isolated_home!());
    let native = format!("\n\nThe żółty key is {CANARY}\ntask: rotate the zażółć key  \n");
    let spoken = format!("Let's retire the synthetic key {CANARY} after lunch");
    let rows = take(
        FIRST_TAKE,
        &spoken,
        5,
        json!([alpha(true)]),
        &sealed(FIRST_TAKE, 5),
    );
    let ledger = world.ledger("channel-0.jsonl", &rows);
    let mine = delivery(ALPHA_LEASE, FIRST_TAKE);
    let source = world.claude(
        ALPHA,
        &[
            user_row(&native, 1),
            user_row(&wake("alpha", &mine, "voice", &spoken), 20),
        ],
    );
    world.scan();
    world.index();

    for chunk in chunks() {
        let published = serde_json::to_string(&chunk).unwrap();
        assert!(!published.contains(CANARY), "{} leaks the canary", chunk.id);
    }
    let state = fs::read_to_string(world.parse_state()).unwrap();
    assert!(!state.contains(CANARY), "the parse ledger leaks the canary");

    let views = views();
    let own = only(&views, "rotate the");
    let directive = own
        .spans
        .iter()
        .find(|span| span.class == Class::Instruction)
        .expect("the directive survives redaction");
    assert_eq!(directive.text.trim(), "task: rotate the zażółć key");
    // The locator addresses the source as written, not the redacted extract.
    assert!(source_line(&source, own.proof.source_span.0).contains(CANARY));

    let (ledger_views, copies): (Vec<_>, Vec<_>) = views
        .iter()
        .filter(|view| view.text.contains("retire the synthetic key"))
        .partition(|view| view.session.starts_with("bus-"));
    assert_eq!((ledger_views.len(), copies.len()), (1, 1));
    assert_eq!(
        copies[0].proof.event_key, ledger_views[0].proof.event_key,
        "the copy is matched on the words Ada said, before redaction"
    );
    let row = source_line(&ledger, ledger_views[0].proof.source_span.0);
    assert!(row.contains(CANARY), "the ledger locator names its payload");
}

// ---------------------------------------------------------------------------
// Hidden origins
// ---------------------------------------------------------------------------

/// Alpha starts in a private checkout, then moves to a visible one and gets a
/// wake there. The ledger session keeps the checkout alpha started in.
#[test]
fn a_denied_checkout_neither_appears_nor_vouches_for_a_copy() {
    let world = World::new(test_home::isolated_home!());
    let private = world.checkout("private");
    let one = json!([alpha(true)]);
    let rows = take(FIRST_TAKE, SPOKEN, 5, one, &sealed(FIRST_TAKE, 5));
    world.ledger("channel-0.jsonl", &rows);
    let mine = delivery(ALPHA_LEASE, FIRST_TAKE);
    let mut moved = user_row(&wake("alpha", &mine, "voice", SPOKEN), 20);
    moved["cwd"] = json!(world.repo);
    let rows = [user_row("A hidden synthetic note", 1), moved];
    world.claude_in(&private, ALPHA, &rows);
    world.scan();
    world.index();
    assert_eq!(
        only(&views_in(ALPHA), SPOKEN).proof.author_basis,
        AuthorBasis::LedgerDelivery,
        "with nothing denied the ledger does corroborate this copy"
    );

    world.deny(&private);
    world.scan();
    world.index();
    for chunk in chunks() {
        let published = serde_json::to_string(&chunk).unwrap();
        assert!(!published.contains("hidden synthetic note"), "{}", chunk.id);
        assert!(!chunk.id.contains("bus-"), "{} is private", chunk.id);
    }
    let views = views();
    assert!(views.iter().all(|view| view.session == ALPHA));
    let copy = only(&views, SPOKEN);
    assert!(copy.is_unverified(), "a hidden origin names an author");
}

#[test]
fn a_denied_ledger_vouches_for_nothing_under_any_spelling() {
    let world = World::new(test_home::isolated_home!());
    let rows = take(
        FIRST_TAKE,
        SPOKEN,
        5,
        json!([alpha(true)]),
        &sealed(FIRST_TAKE, 5),
    );
    let ledger = world.ledger("events/2026_1001/generation-1.compressed.jsonl", &rows);
    // The catalog reaches the same file through the older root as well.
    let legacy = world.user.join(".codescribe/agent-bridge");
    fs::create_dir_all(&legacy).unwrap();
    std::os::unix::fs::symlink(
        world.user.join(".x9bus/agent-bridge/buses"),
        legacy.join("buses"),
    )
    .unwrap();
    let mine = delivery(ALPHA_LEASE, FIRST_TAKE);
    world.claude(
        ALPHA,
        &[
            user_row("Hello from Ada", 1),
            user_row(&wake("alpha", &mine, "voice", SPOKEN), 20),
        ],
    );
    world.scan();
    world.index();
    assert_eq!(
        only(&views_in(ALPHA), SPOKEN).proof.author_basis,
        AuthorBasis::LedgerDelivery,
        "a visible ledger does corroborate this copy"
    );

    let alias = legacy.join("buses/events/2026_1001/generation-1.compressed.jsonl");
    for denied in [&ledger, &alias] {
        world.deny(denied);
        world.index();
        let views = views();
        assert!(
            views.iter().all(|view| view.session == ALPHA),
            "denying {} must hide the ledger session",
            denied.display()
        );
        assert!(
            only(&views, SPOKEN).is_unverified(),
            "a ledger denied as {} still names an author",
            denied.display()
        );
    }
}

// ---------------------------------------------------------------------------
// Older generations, interrupted ones and missing sources
// ---------------------------------------------------------------------------

/// A session with speech of its own and one corroborated copy.
fn linked_session(world: &World) -> (PathBuf, PathBuf) {
    let rows = take(
        FIRST_TAKE,
        SPOKEN,
        5,
        json!([alpha(true)]),
        &sealed(FIRST_TAKE, 5),
    );
    let ledger = world.ledger("channel-0.jsonl", &rows);
    let mine = delivery(ALPHA_LEASE, FIRST_TAKE);
    let source = world.claude(
        ALPHA,
        &[
            user_row("Decision: keep the lantern", 1),
            user_row(&wake("alpha", &mine, "voice", SPOKEN), 20),
        ],
    );
    (source, ledger)
}

#[test]
fn an_extract_from_before_the_projection_is_backfilled_not_reused() {
    let world = World::new(test_home::isolated_home!());
    linked_session(&world);
    world.scan();
    world.index();

    // Put the store back to what the previous release left behind.
    let mut legacy = chunks();
    for chunk in &mut legacy {
        let metadata = chunk.metadata.as_object_mut().unwrap();
        metadata.remove("utterance_projection").unwrap();
    }
    aicx::vector_index::publish_source_lexical_generation(&legacy, "synthetic-older-release")
        .unwrap();
    let mut state: Value = serde_json::from_slice(&fs::read(world.parse_state()).unwrap()).unwrap();
    state["signal_filter_version"] = json!("signal-v9-secret-redaction");
    for record in state["sessions"].as_object_mut().unwrap().values_mut() {
        let record = record.as_object_mut().unwrap();
        record.remove("utterance_projection").unwrap();
    }
    fs::write(world.parse_state(), state.to_string()).unwrap();
    assert!(
        chunks().iter().all(|chunk| projection(chunk).is_none()),
        "an older extract proves nothing"
    );

    let report = world.index();
    assert!(!report.unchanged, "identical bytes, but a stale projection");
    assert_eq!(views_in(ALPHA).len(), 2);
    let settled = world.current();
    assert!(world.index().unchanged, "a current projection is a no-op");
    assert_eq!(world.current(), settled);
}

#[test]
fn a_ledger_rewritten_during_a_build_leaves_current_alone() {
    let world = World::new(test_home::isolated_home!());
    let (source, ledger) = linked_session(&world);
    world.scan();
    world.index();
    let before = world.current();
    let read = || serde_json::to_string(&chunks()).unwrap();
    let published = read();

    let mut session = fs::read_to_string(&source).unwrap();
    let mut later = user_row("task: trim the synthetic wick", 300);
    later["sessionId"] = json!(ALPHA);
    later["cwd"] = json!(world.repo);
    session.push_str(&format!("{later}\n"));
    fs::write(&source, session).unwrap();
    world.scan();
    let build = |change: fn(String) -> String| {
        let ledger = ledger.clone();
        let act = move || {
            let body = fs::read_to_string(&ledger).unwrap();
            fs::write(&ledger, change(body)).unwrap();
        };
        let fired = AtomicBool::new(false);
        let phase = "index_publish";
        world.build(Arc::new(At { phase, act, fired }))
    };
    let shortened = build(|body| body.lines().take(1).collect());
    assert!(shortened.is_err(), "the receipts lost their ledger");
    assert_eq!(world.current(), before);
    assert_eq!(read(), published, "CURRENT still serves the old generation");

    // A live bus gains messages all the time. What was read is still there.
    let grown = build(|body| body + "{\"schema\":\"codescribe.unrelated.v1\"}\n");
    assert!(grown.is_ok(), "{grown:?}");
    assert_ne!(world.current(), before);
    only(&views_in(ALPHA), "synthetic wick");
}

#[test]
fn a_removed_ledger_takes_its_proof_with_it() {
    let world = World::new(test_home::isolated_home!());
    let (_, ledger) = linked_session(&world);
    world.scan();
    world.index();
    assert_eq!(
        only(&views_in(ALPHA), SPOKEN).proof.author_basis,
        AuthorBasis::LedgerDelivery
    );

    fs::remove_file(ledger).unwrap();
    world.index();
    assert!(
        only(&views_in(ALPHA), SPOKEN).is_unverified(),
        "nothing on disk corroborates the copy any more"
    );
    for chunk in chunks().iter().filter(|chunk| chunk.id.contains("bus-")) {
        assert!(projection(chunk).is_none(), "{} is offline", chunk.id);
    }
}

#[test]
fn a_session_whose_source_is_gone_is_readable_but_unproven() {
    let world = World::new(test_home::isolated_home!());
    let (source, _) = linked_session(&world);
    world.scan();
    world.index();

    fs::remove_dir_all(source.parent().unwrap()).unwrap();
    world.index();
    let chunks = chunks();
    let carried = chunks
        .iter()
        .find(|chunk| chunk.id.ends_with(&format!("claude:{ALPHA}")))
        .expect("the last extract stays readable");
    assert!(carried.text.contains("keep the lantern"));
    assert!(projection(carried).is_none(), "no source, no proof");
}

#[path = "../src/test_home.rs"]
mod test_home;
