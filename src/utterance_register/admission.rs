//! Which parts of a user message are a person's own words.
//!
//! The user lane also carries what programs put there. The signs used here are
//! the recorded origin of the message, markup that wraps a block, the shape of
//! the text and the fixed markers clients write. No sign is a word somebody
//! would say. What stays in doubt is kept with a lower standing.

use std::collections::{BTreeMap, HashSet};
use std::ops::Range;

use super::{LeftOut, Passage, Standing};
use crate::source_index::IndexedUtteranceView;
use crate::timeline::{MessageOrigin, UtteranceTransport};

/// A message above this size with many or marked lines reads as a document.
const DOCUMENT_BYTES: usize = 1_500;
const DOCUMENT_LINES: usize = 12;
/// Above this size plain prose is in doubt as well, and nobody types a
/// structured text by hand.
const LONG_TEXT_BYTES: usize = 6_000;
/// Shorter passages are not measured: "D2 -> 1" is a full answer.
const MEASURED_BYTES: usize = 40;
/// Tags whose content is what the person said.
const PERSON_TAGS: [&str; 2] = ["codescribe", "user_query"];
/// Lines that clients insert for a picture or an interruption.
const CLIENT_LABELS: [&str; 2] = ["[Image", "[Request interrupted"];

#[derive(Debug, Default)]
pub(super) struct Layout {
    /// Blocks that no person typed, in order.
    foreign: Vec<(Range<usize>, LeftOut)>,
    doubtful: Vec<Range<usize>>,
}

impl Layout {
    pub(super) fn read(extract: &str, view: &IndexedUtteranceView) -> Self {
        let body = view.extract_body.clone();
        let voice = view.provenance.transport == UtteranceTransport::TranscriptVoice;
        let mut layout = Self::default();
        let mut unclosed: HashSet<&str> = HashSet::new();
        // One "note: ..." can be dictated. Several fields on top are a header.
        let header = extract[body.clone()]
            .lines()
            .map(str::trim)
            .take_while(|line| line.is_empty() || is_field(line))
            .filter(|line| !line.is_empty())
            .count();
        let several = extract[body.clone()]
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count()
            > 2;
        let mut frame_header = voice && header > 2;
        let mut cursor = body.start;
        while cursor < body.end {
            let rest = &extract[cursor..body.end];
            let line = &rest[..rest.find('\n').map_or(rest.len(), |end| end + 1)];
            let text = line.trim();
            let mut end = cursor + line.len();
            let mut reason = None;
            if let Some(tag) = Tag::read(text) {
                let close = format!("</{}>", tag.name);
                let closed = (!tag.person() && !unclosed.contains(tag.name))
                    .then(|| rest.find(&close))
                    .flatten();
                match closed {
                    Some(at) => {
                        let content = &rest[..at];
                        end = cursor + at + close.len();
                        if tag.machine(content) {
                            reason = Some(LeftOut::Envelope);
                        } else {
                            layout.doubtful.push(cursor..end);
                        }
                    }
                    None if tag.person() => {}
                    None => {
                        unclosed.insert(tag.name);
                        if tag.alone {
                            reason = Some(LeftOut::Envelope);
                        }
                    }
                }
            } else if frame_header && is_field(text) {
                reason = Some(LeftOut::TranscriptFrame);
            } else if text.ends_with(']')
                && CLIENT_LABELS.iter().any(|label| text.starts_with(label))
            {
                reason = Some(LeftOut::StatusLine);
            } else if several && is_heading(text) {
                reason = Some(LeftOut::Heading);
            }
            frame_header &= text.is_empty() || reason == Some(LeftOut::TranscriptFrame);
            if let Some(reason) = reason {
                layout.foreign.push((cursor..end, reason));
            }
            cursor = end;
        }
        layout
    }

    /// Why the line that starts here is not the person's, if it is not.
    pub(super) fn foreign(&self, start: usize) -> Option<(usize, LeftOut)> {
        let index = self
            .foreign
            .partition_point(|(range, _)| range.end <= start);
        let (range, reason) = self.foreign.get(index)?;
        (range.start <= start).then_some((index, *reason))
    }

    /// Set how far each passage of one message is shown to be the person's,
    /// and drop the status lines of a document.
    pub(super) fn grade(
        &self,
        extract: &str,
        view: &IndexedUtteranceView,
        passages: &mut Vec<Passage>,
        left_out: &mut BTreeMap<LeftOut, usize>,
    ) {
        let shape = if is_voice(view) {
            Shape::Message
        } else {
            Shape::of(extract, passages)
        };
        let document = shape != Shape::Message;
        let last = passages.len().saturating_sub(1);
        let mut index = 0;
        passages.retain_mut(|passage| {
            let edge = index == 0 || index == last;
            index += 1;
            let text = &extract[passage.range.clone()];
            let symbols = text.len() >= MEASURED_BYTES && letters(text) < 0.65;
            if document && symbols && !passage.spoken {
                count(left_out, LeftOut::StatusLine, 1);
                return false;
            }
            let wrapped = self
                .doubtful
                .iter()
                .any(|block| block.start < passage.range.end && passage.range.start < block.end);
            let inside = document && !passage.spoken && !(edge && text.lines().all(is_plain));
            if inside && shape == Shape::LongDocument {
                count(left_out, LeftOut::Document, 1);
                return false;
            }
            if symbols || wrapped || inside || view.provenance.origin == MessageOrigin::Unattended {
                passage.standing = Standing::Doubtful;
            }
            true
        });
    }
}

/// Why none of a message is a person's, judged from who sent it.
pub(super) fn refused_message(
    extract: &str,
    view: &IndexedUtteranceView,
    passages: &[Passage],
) -> Option<LeftOut> {
    match view.provenance.origin {
        MessageOrigin::Program => Some(LeftOut::ProgramMessage),
        MessageOrigin::Unattended if Shape::of(extract, passages) != Shape::Message => {
            Some(LeftOut::ScriptedBrief)
        }
        _ => None,
    }
}

pub(super) fn count(left_out: &mut BTreeMap<LeftOut, usize>, reason: LeftOut, parts: usize) {
    if parts > 0 {
        *left_out.entry(reason).or_default() += parts;
    }
}

fn is_voice(view: &IndexedUtteranceView) -> bool {
    matches!(
        view.provenance.transport,
        UtteranceTransport::BusVoice | UtteranceTransport::TranscriptVoice
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Message,
    /// Many lines, lists or tables, or a very long plain text.
    Document,
    LongDocument,
}

impl Shape {
    /// Speech is long without being pasted, so only typed passages count.
    fn of(extract: &str, passages: &[Passage]) -> Self {
        let (mut bytes, mut lines, mut marked) = (0, 0, 0);
        let mut screen = false;
        for passage in passages.iter().filter(|passage| !passage.spoken) {
            let text = &extract[passage.range.clone()];
            bytes += text.len();
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                lines += 1;
                marked += usize::from(is_marked(line));
                screen |= is_screen(line);
            }
        }
        let structured = lines > DOCUMENT_LINES && marked * 8 >= lines || marked * 4 >= lines;
        match bytes {
            0..=DOCUMENT_BYTES if screen => Self::Document,
            0..=DOCUMENT_BYTES => Self::Message,
            LONG_TEXT_BYTES.. if structured => Self::LongDocument,
            LONG_TEXT_BYTES.. => Self::Document,
            _ if screen || structured || lines > DOCUMENT_LINES => Self::Document,
            _ => Self::Message,
        }
    }
}

struct Tag<'a> {
    name: &'a str,
    attributes: bool,
    /// Nothing else stands on the line.
    alone: bool,
}

impl<'a> Tag<'a> {
    /// The tag that opens a line, if one does.
    fn read(line: &'a str) -> Option<Self> {
        let inner = line.strip_prefix('<')?;
        let length = inner
            .find(|ch: char| !(ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')))
            .filter(|length| *length > 0)?;
        let end = inner.find('>')?;
        let attributes = inner[length..end].trim_end_matches('/');
        (inner.starts_with(|ch: char| ch.is_ascii_lowercase())
            && (attributes.is_empty() || attributes.starts_with(char::is_whitespace)))
        .then(|| Self {
            name: &inner[..length],
            attributes: !attributes.trim().is_empty(),
            alone: end + 1 == inner.len(),
        })
    }

    fn person(&self) -> bool {
        PERSON_TAGS.contains(&self.name)
    }

    /// Programs name their blocks with separators, give them attributes or
    /// nest fields in them.
    fn machine(&self, content: &str) -> bool {
        self.attributes
            || self.name.contains(['-', '_'])
            || content
                .split_once('>')
                .is_some_and(|(_, content)| content.trim_start().starts_with('<'))
    }
}

/// `source_file: take.wav`
fn is_field(line: &str) -> bool {
    line.split_once(':').is_some_and(|(key, _)| {
        !key.is_empty()
            && key
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
    }) || line == "---"
}

fn is_heading(line: &str) -> bool {
    let text = line.trim_start_matches('#');
    (1..=6).contains(&(line.len() - text.len())) && text.starts_with(' ')
}

fn is_marked(line: &str) -> bool {
    let line = line.trim();
    let numbered = line.trim_start_matches(|ch: char| ch.is_ascii_digit());
    [
        "- ", "* ", "• ", "#", "|", ">", "**", "[", "{", "}", "$ ", "`", "<",
    ]
    .iter()
    .any(|mark| line.starts_with(mark))
        || numbered.len() < line.len() && numbered.starts_with(['.', ')'])
        || line.ends_with(['{', '}', ';', '|'])
        || line
            .chars()
            .next()
            .is_some_and(|ch| ('\u{2500}'..='\u{27bf}').contains(&ch))
        || is_screen(line)
}

/// Prompts, bullets and frames that terminal programs draw. Nobody types them,
/// so one such line shows that a screen was copied.
fn is_screen(line: &str) -> bool {
    line.trim_start()
        .starts_with(|ch| matches!(ch, '⏺' | '⎿' | '⏵' | '❯' | '\u{2500}'..='\u{257f}'))
}

fn is_plain(line: &str) -> bool {
    !is_marked(line) && letters(line) >= 0.85 && line.split_whitespace().nth(1).is_some()
}

/// Share of letters and spaces.
fn letters(text: &str) -> f32 {
    let (mut all, mut letters) = (0u32, 0u32);
    for ch in text.chars() {
        all += 1;
        letters += u32::from(ch.is_alphabetic() || ch.is_whitespace());
    }
    letters as f32 / all.max(1) as f32
}

#[cfg(test)]
mod tests {
    use chrono::{TimeZone, Utc};

    use super::super::own_passages;
    use super::*;
    use crate::source_index::IndexedUtteranceView;
    use crate::timeline::{
        AuthorBasis, EventTimeBasis, UtteranceAuthor, UtteranceProvenance, UtteranceScopeBasis,
    };
    use crate::utterance_classifier::classify_spans;

    fn view(
        text: &str,
        transport: UtteranceTransport,
        origin: MessageOrigin,
    ) -> IndexedUtteranceView {
        let author = UtteranceAuthor::HumanOperator;
        IndexedUtteranceView {
            provenance: UtteranceProvenance {
                event_key: "native.v1:example".into(),
                author,
                author_basis: AuthorBasis::ProviderFrame,
                verified_person: None,
                transport,
                origin,
                event_time: Utc.with_ymd_and_hms(2026, 3, 1, 9, 0, 0).single(),
                time_basis: EventTimeBasis::ProviderRecord,
                scope_basis: UtteranceScopeBasis::ProviderWorkdir,
                source_span: (1, 1),
                source_block: None,
                source_part: 0,
                classification_safe: true,
                provider_event_id: None,
                delivery_time: None,
                native_delivery: None,
                acoustically_certified: None,
            },
            scope_project: None,
            extract_body: 0..text.len(),
            classifications: classify_spans(text, author.into()),
        }
    }

    type Admitted<'a> = (Vec<(&'a str, Standing)>, BTreeMap<LeftOut, usize>);

    fn admitted(text: &str, transport: UtteranceTransport, origin: MessageOrigin) -> Admitted<'_> {
        let view = view(text, transport, origin);
        let mut left_out = BTreeMap::new();
        let passages = own_passages(text, &view, &mut left_out);
        if let Some(reason) = refused_message(text, &view, &passages) {
            count(&mut left_out, reason, passages.len());
            return (Vec::new(), left_out);
        }
        let kept = passages
            .into_iter()
            .map(|passage| (&text[passage.range], passage.standing))
            .collect();
        (kept, left_out)
    }

    fn typed(text: &str) -> Admitted<'_> {
        admitted(
            text,
            UtteranceTransport::NativeMessage,
            MessageOrigin::Unstated,
        )
    }

    fn plan(items: usize) -> String {
        (1..=items)
            .map(|item| format!("- [ ] Step {item}: move the export worker behind the queue\n"))
            .collect()
    }

    #[test]
    fn the_origin_of_a_message_decides_before_its_words() {
        let text = "keep the nightly export as it is";
        let from = |origin| admitted(text, UtteranceTransport::NativeMessage, origin);
        assert_eq!(from(MessageOrigin::Person).0, [(text, Standing::Own)]);
        assert_eq!(from(MessageOrigin::Unstated).0, [(text, Standing::Own)]);
        // A line typed into a side conversation stays, below the others.
        assert_eq!(
            from(MessageOrigin::Unattended).0,
            [(text, Standing::Doubtful)]
        );
        let (kept, left_out) = from(MessageOrigin::Program);
        assert!(kept.is_empty());
        assert_eq!(left_out, [(LeftOut::ProgramMessage, 1)].into());
        let brief = plan(40);
        let (kept, left_out) = admitted(
            &brief,
            UtteranceTransport::NativeMessage,
            MessageOrigin::Unattended,
        );
        assert!(kept.is_empty() && left_out[&LeftOut::ScriptedBrief] > 0);
    }

    #[test]
    fn typed_lines_around_a_long_document_stay() {
        for items in [40, 200] {
            let text = format!(
                "take this plan but skip the last step\n\n{}\nand ship it on Friday please",
                plan(items)
            );
            let (kept, left_out) = typed(&text);
            let own: Vec<_> = kept
                .iter()
                .filter(|(_, standing)| *standing == Standing::Own)
                .map(|(text, _)| *text)
                .collect();
            assert_eq!(
                own,
                [
                    "take this plan but skip the last step",
                    "and ship it on Friday please"
                ]
            );
            // A long one gives up its inside, a shorter one only its rank.
            assert_eq!(left_out.contains_key(&LeftOut::Document), items == 200);
            assert_eq!(kept.len() > 2, items == 40);
        }
    }

    #[test]
    fn a_short_list_and_a_long_dictation_are_a_persons_own() {
        let answers = "Friday's review:\n- D1: yes, keep it\n- D2 -> drop the importer,\n  and its tests\n\
                       - D3: ask again in May";
        assert_eq!(
            typed(answers).0,
            [
                "Friday's review:",
                "- D1: yes, keep it",
                "- D2 -> drop the importer,\n  and its tests",
                "- D3: ask again in May",
            ]
            .map(|text| (text, Standing::Own))
        );
        for whole in [
            "buy:\n- milk\n- bread",
            "I said\n- we keep it for now, and that is all of it",
        ] {
            assert_eq!(typed(whole).0, [(whole, Standing::Own)]);
        }
        let speech = "so we leave the importer alone and look at the export first. ".repeat(150);
        for (transport, standing) in [
            (UtteranceTransport::BusVoice, Standing::Own),
            (UtteranceTransport::NativeMessage, Standing::Doubtful),
        ] {
            let (kept, left_out) = admitted(&speech, transport, MessageOrigin::Unstated);
            assert_eq!(kept[3].1, standing);
            assert!(left_out.is_empty());
        }
    }

    #[test]
    fn machine_envelopes_go_and_personal_ones_open() {
        let text = "<task-note id=\"7\">\nworker 7 finished\n</task-note>\nfine, merge it\n\
                    <codescribe>and tag the release</codescribe>\n[Image #2]";
        let (kept, left_out) = typed(text);
        assert_eq!(
            kept,
            [
                ("fine, merge it", Standing::Own),
                ("and tag the release", Standing::Own)
            ]
        );
        assert_eq!(
            left_out,
            [(LeftOut::Envelope, 1), (LeftOut::StatusLine, 1)].into()
        );
        // An unknown plain tag may hold somebody's words.
        let (kept, _) = typed("<idea>\nput the import behind a flag\n</idea>");
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].1, Standing::Doubtful);
        // A comparison is not a tag.
        assert_eq!(typed("a <b and c> d").0[0].1, Standing::Own);
    }

    #[test]
    fn a_transcript_header_is_not_speech() {
        let text = "kind: transcript\nsource_file: take.wav\nduration_ms: 900\n\nwe keep SQLite";
        let voice = |text| {
            admitted(
                text,
                UtteranceTransport::TranscriptVoice,
                MessageOrigin::Person,
            )
        };
        let (kept, left_out) = voice(text);
        assert_eq!(kept, [("we keep SQLite", Standing::Own)]);
        assert_eq!(left_out, [(LeftOut::TranscriptFrame, 3)].into());
        assert_eq!(voice("note: we keep SQLite").0.len(), 1);
    }

    #[test]
    fn headings_and_screens_give_way_to_sentences() {
        let text = "## Summary\nthe importer stays\n\n\
                    ████████░░░░ 62% | 12:04:31 | 88/142 | 0x7f3a9 | ##########";
        let (kept, left_out) = typed(text);
        assert_eq!(kept[0], ("the importer stays", Standing::Own));
        assert_eq!(kept[1].1, Standing::Doubtful);
        assert_eq!(left_out, [(LeftOut::Heading, 1)].into());
        assert_eq!(typed("D2 -> 1, D3 -> 2").0[0].1, Standing::Own);
    }

    #[test]
    fn a_reply_behind_an_arrow_is_not_the_copied_line() {
        let text = "The importer could read both formats at once\n\
                    or we could convert every file before the import <- no, one format only\n\
                    A second worker would halve the time of the export <- fine\n\
                    and start on Monday";
        assert_eq!(
            typed(text).0,
            [
                (
                    "The importer could read both formats at once",
                    Standing::Doubtful
                ),
                (
                    "or we could convert every file before the import",
                    Standing::Doubtful
                ),
                ("no, one format only", Standing::Own),
                (
                    "A second worker would halve the time of the export",
                    Standing::Doubtful
                ),
                ("fine", Standing::Own),
                ("and start on Monday", Standing::Own),
            ]
        );
        let view = view(
            text,
            UtteranceTransport::NativeMessage,
            MessageOrigin::Unstated,
        );
        let passages = own_passages(text, &view, &mut BTreeMap::new());
        assert_eq!(
            passages[4].quoted.clone().map(|range| &text[range]),
            Some("A second worker would halve the time of the export")
        );
        for whole in ["D2 <- keep it", "send the result back through count <- "] {
            assert_eq!(typed(whole).0, [(whole.trim(), Standing::Own)]);
        }
    }

    #[test]
    fn a_copied_terminal_screen_is_in_doubt() {
        let text = "why does it say this\n\n\
                    ⏺ I will remove the importer and keep the export.\n  ⎿  Done\n\n\
                    we did not agree on that";
        let standings: Vec<_> = typed(text)
            .0
            .iter()
            .map(|(_, standing)| *standing)
            .collect();
        assert_eq!(
            standings,
            [Standing::Own, Standing::Doubtful, Standing::Own]
        );
    }
}
