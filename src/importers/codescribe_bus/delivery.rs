//! Correlation of native copies against already admitted bus ledger rows.

use super::{
    BusMessage, BusMessageKind, BusParty, BusReplay, bridge_id, bus_session_recipient,
    message_provenance, message_recipient, str_field, transport_id,
};
use crate::timeline::{
    AuthorBasis, EventTimeBasis, FrameKind, TimelineEntry, UtteranceAuthor, UtteranceProvenance,
    UtteranceScopeBasis, UtteranceTransport,
};
use chrono::{DateTime, Utc};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;

const LEGACY_DELIVERY_WINDOW_SECS: i64 = 120;
const MAX_DELIVERY_RECEIPTS: usize = 100_000;

/// Holds ephemeral exact-payload fingerprints for approved recipient views.
/// It must never be serialized or built from ledgers outside visibility policy.
#[derive(Default)]
pub(crate) struct BusDeliveryLookup {
    by_payload: HashMap<[u8; 32], Vec<Receipt>>,
    count: usize,
    incomplete: bool,
    legacy_incomplete: bool,
}

struct Receipt {
    provider: &'static str,
    recipient: String,
    delivery_id: Option<String>,
    message_id: Option<String>,
    provenance: UtteranceProvenance,
}

impl BusDeliveryLookup {
    pub(crate) fn require_explicit_delivery_id(&mut self) {
        self.legacy_incomplete = true;
    }

    /// Add only the recipient of this visibility-approved catalog session.
    pub(crate) fn add_session(&mut self, ledger: &Path, replay: &BusReplay, bus_session_id: &str) {
        if self.incomplete {
            return;
        }
        let Some(recipient) = bus_session_recipient(ledger, replay, bus_session_id) else {
            return;
        };
        let Some(provider) = recipient.catalog_agent() else {
            return;
        };
        for message in replay
            .messages
            .iter()
            .filter(|message| message.kind.is_human())
        {
            let Some(owner) = message_recipient(message, recipient) else {
                continue;
            };
            if self.count == MAX_DELIVERY_RECEIPTS {
                self.by_payload.clear();
                self.incomplete = true;
                return;
            }
            self.by_payload
                .entry(payload_digest(&message.text))
                .or_default()
                .push(Receipt {
                    provider,
                    recipient: recipient.session.clone(),
                    delivery_id: delivery_id(message, owner),
                    message_id: message.source.wire_message.clone(),
                    provenance: message_provenance(message, ledger, None),
                });
            self.count += 1;
        }
    }

    /// Attach the same event identity to the copy and leave its transport lane
    /// and physical locator intact. Tool results stay tool frames.
    pub(crate) fn link_frame(&self, frame: &mut TimelineEntry) {
        if self.incomplete {
            mark_unlinked_delivery(frame);
            return;
        }
        let linked = self.find_frame(frame).cloned();
        let Some(linked) = linked else {
            mark_unlinked_delivery(frame);
            return;
        };
        let Some(current) = &mut frame.utterance_provenance else {
            return;
        };
        let scope_basis =
            if frame.cwd.is_some() && !frame.scope_conflict && !frame.scope_unattributed {
                UtteranceScopeBasis::RecipientRoute
            } else {
                UtteranceScopeBasis::Unknown
            };
        // An unlinked wake is unsafe only because its author was unknown. The
        // ledger matched its exact words, so that doubt ends with the link.
        let classification_safe = linked.classification_safe
            && (current.classification_safe
                || current.author_basis == AuthorBasis::UnverifiedDelivery);
        **current = UtteranceProvenance {
            source_span: current.source_span,
            source_block: current.source_block,
            source_part: current.source_part,
            provider_event_id: current.provider_event_id.clone(),
            delivery_time: current.delivery_time.or(current.event_time),
            native_delivery: current.native_delivery.clone(),
            scope_basis,
            classification_safe,
            ..linked
        };
    }

    fn find_frame(&self, frame: &TimelineEntry) -> Option<&UtteranceProvenance> {
        let current = frame.utterance_provenance.as_ref()?;
        if matches!(
            frame.frame_kind,
            Some(FrameKind::UserMsg | FrameKind::SystemNote)
        ) && let Some(copy) = wake_copy(&frame.message)
        {
            let receipts = self.by_payload.get(&payload_digest(copy.text))?;
            let matches = |receipt: &&Receipt| {
                receipt.provider == frame.agent
                    && receipt.recipient == frame.session_id
                    && copy
                        .transport
                        .is_none_or(|transport| receipt.provenance.transport == transport)
            };
            // A positive owner/phase ID can identify a replay far after its
            // original delivery, including an intact compaction copy.
            let identified = receipts
                .iter()
                .filter(matches)
                .filter(|receipt| receipt.delivery_id.as_deref() == Some(copy.delivery));
            match unique_event(identified) {
                Match::One(receipt) => return Some(&receipt.provenance),
                Match::Ambiguous => return None,
                Match::None => {}
            }
            if self.legacy_incomplete {
                return None;
            }
            // The older wire form may omit enough routing metadata to
            // recompute the ID. Exact bytes can only corroborate a unique,
            // near-time delivery to this receiving session.
            let delivery_time = current.delivery_time.or(current.event_time)?;
            let nearby = receipts
                .iter()
                .filter(matches)
                .filter(|receipt| in_delivery_window(delivery_time, &receipt.provenance));
            return match unique_event(nearby) {
                Match::One(receipt) if receipt.delivery_id.is_none() => Some(&receipt.provenance),
                _ => None,
            };
        }
        if frame.frame_kind != Some(FrameKind::ToolCall) {
            return None;
        }
        let envelope = single_mailbox_delivery(&frame.message, &frame.agent, &frame.session_id)?;
        let object = envelope.as_object()?;
        let text = str_field(object, "text")?.trim();
        let delivery = str_field(object, "delivery_id").filter(|id| transport_id(id))?;
        let message = str_field(object, "message_id");
        let transport = match (
            str_field(object, "producer_schema")?,
            str_field(object, "kind")?,
        ) {
            ("codescribe.agent-user-message.v1", "message") => UtteranceTransport::BusText,
            ("codescribe.transcript-evidence.v1", "seal") => UtteranceTransport::BusVoice,
            _ => return None,
        };
        let delivery_time = current.delivery_time.or(current.event_time);
        let receipts = self
            .by_payload
            .get(&payload_digest(text))?
            .iter()
            .filter(|receipt| {
                receipt.provider == frame.agent
                    && receipt.recipient == frame.session_id
                    && receipt.provenance.transport == transport
                    && (receipt.delivery_id.as_deref() == Some(delivery)
                        || (!self.legacy_incomplete
                            && receipt.delivery_id.is_none()
                            && message.is_some()
                            && receipt.message_id.as_deref() == message
                            && delivery_time
                                .is_some_and(|at| in_delivery_window(at, &receipt.provenance))))
            });
        unique_event(receipts).provenance()
    }
}

fn delivery_id(message: &BusMessage, owner: &BusParty) -> Option<String> {
    let phase = message.source.phase.as_deref()?;
    let lease = owner.lease_id.as_deref()?;
    let audience = message.audience.as_deref()?;
    let (kind, audience) = match message.kind {
        BusMessageKind::Spoken { .. } => ("seal", audience.to_lowercase()),
        BusMessageKind::Typed => ("message", audience.to_owned()),
        BusMessageKind::AgentReply => return None,
    };
    Some(bridge_id(&[
        "native_bus_demux",
        lease,
        phase,
        kind,
        &audience,
    ]))
}

fn payload_digest(text: &str) -> [u8; 32] {
    Sha256::digest(text.as_bytes()).into()
}

fn in_delivery_window(at: DateTime<Utc>, proof: &UtteranceProvenance) -> bool {
    let Some(expected) = proof.delivery_time.or(proof.event_time) else {
        return false;
    };
    let seconds = (at - expected).num_seconds();
    (-5..=LEGACY_DELIVERY_WINDOW_SECS).contains(&seconds)
}

enum Match<'a> {
    None,
    One(&'a Receipt),
    Ambiguous,
}

impl<'a> Match<'a> {
    fn provenance(self) -> Option<&'a UtteranceProvenance> {
        match self {
            Self::One(receipt) => Some(&receipt.provenance),
            Self::None | Self::Ambiguous => None,
        }
    }
}

fn unique_event<'a>(mut receipts: impl Iterator<Item = &'a Receipt>) -> Match<'a> {
    let Some(mut earliest) = receipts.next() else {
        return Match::None;
    };
    for candidate in receipts {
        if earliest.provenance.event_key != candidate.provenance.event_key {
            return Match::Ambiguous;
        }
        if candidate.provenance.event_time < earliest.provenance.event_time {
            earliest = candidate;
        }
    }
    Match::One(earliest)
}

struct WakeCopy<'a> {
    delivery: &'a str,
    text: &'a str,
    transport: Option<UtteranceTransport>,
}

fn wake_header(text: &str) -> Option<(&str, &str)> {
    let (header, tail) = text.trim().split_once('\n')?;
    let (address, delivery) = wake_header_body(header)?.rsplit_once(" · delivery ")?;
    (address.contains('/') && transport_id(delivery.trim())).then_some((delivery.trim(), tail))
}

fn wake_header_body(header: &str) -> Option<&str> {
    header
        .strip_prefix("x9bus · ")
        .or_else(|| header.strip_prefix("Codescribe · "))
}

fn wake_copy(text: &str) -> Option<WakeCopy<'_>> {
    let (delivery, tail) = wake_header(text)?;
    let (payload, footer) = tail.rsplit_once("\n\nQueue copy: check ")?;
    if !footer.contains("--read-pending")
        || !(footer.ends_with("Follow the x9bus skill.")
            || footer.ends_with("Follow the codescribe skill."))
    {
        return None;
    }
    let mut body = payload;
    let mut transport = None;
    for _ in 0..4 {
        let Some((line, remaining)) = body.split_once('\n') else {
            break;
        };
        if line == "from: User (voice)" || line == "from: User (typed)" {
            transport = Some(if line.ends_with("(voice)") {
                UtteranceTransport::BusVoice
            } else {
                UtteranceTransport::BusText
            });
            body = remaining;
            break;
        }
        if !["ADDRESSED TO: ", "OTHER LIVE CHANNELS ", "Also sent to: "]
            .iter()
            .any(|prefix| line.starts_with(prefix))
        {
            break;
        }
        body = remaining;
    }
    let text = body.trim();
    (!text.is_empty()).then_some(WakeCopy {
        delivery,
        text,
        transport,
    })
}

/// With no authoritative delivery match, an apparent provider user message
/// is a transport copy with an unknown author. Keep the existing browse lane.
pub(crate) fn mark_unlinked_delivery(frame: &mut TimelineEntry) {
    let first_line = frame
        .message
        .trim_start()
        .lines()
        .next()
        .unwrap_or_default();
    if frame.frame_kind != Some(FrameKind::UserMsg)
        || !wake_header_body(first_line).is_some_and(|body| body.contains(" · delivery "))
    {
        return;
    }
    if let Some(provenance) = &mut frame.utterance_provenance
        && provenance.author_basis != AuthorBasis::LedgerDelivery
    {
        provenance.author = UtteranceAuthor::Unknown;
        provenance.author_basis = AuthorBasis::UnverifiedDelivery;
        provenance.verified_person = None;
        provenance.transport = UtteranceTransport::NativeQueue;
        provenance.delivery_time = provenance.delivery_time.or(provenance.event_time.take());
        provenance.time_basis = EventTimeBasis::Unknown;
        provenance.scope_basis = UtteranceScopeBasis::Unknown;
        provenance.classification_safe = false;
    }
}

fn single_mailbox_delivery(text: &str, agent: &str, recipient: &str) -> Option<Value> {
    let body = text.trim();
    let body = body
        .split_once("\nFinal output:\n")
        .or_else(|| body.split_once("\nOutput:\n"))
        .map_or(body, |(_, payload)| payload);
    let mut read: Value = serde_json::from_str(body).ok()?;
    if read["kind"] != "pending_read"
        || read["provider"] != agent
        || read["provider_session_id"] != recipient
    {
        return None;
    }
    let deliveries = read["deliveries"].as_array_mut()?;
    (deliveries.len() == 1).then(|| deliveries.remove(0))
}
