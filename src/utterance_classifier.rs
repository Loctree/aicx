//! Shared interpretation of utterance text after the caller establishes its lane.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

use crate::intents::{
    classify_prose_entry_type, is_code_fragment_line, looks_like_commit_hash,
    looks_like_intent_line,
};
use crate::timeline::UtteranceAuthor;
use crate::types::EntryType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpeechLane {
    Human,
    Assistant,
    Control,
    Unknown,
}

impl From<UtteranceAuthor> for SpeechLane {
    fn from(author: UtteranceAuthor) -> Self {
        match author {
            UtteranceAuthor::HumanOperator => Self::Human,
            UtteranceAuthor::Assistant => Self::Assistant,
            UtteranceAuthor::SystemOrTool => Self::Control,
            UtteranceAuthor::Unknown => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UtteranceClass {
    Instruction,
    DecisionCandidate,
    Reference,
    Other,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClassificationBasis {
    ControlLane,
    DispatchEnvelope,
    HarnessEnvelope,
    ForwardedEnvelope,
    Charter,
    QuoteMarker,
    PasteMarker,
    CodeMarkup,
    CommitList,
    ExplicitDirective,
    ExplicitDecision,
    PolicyPhrase,
    IntentPhrase,
    UnmarkedProse,
    UnknownSpeaker,
    ProjectionLoss,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassifiedSpan {
    /// UTF-8 byte range in the exact string passed to [classify_spans].
    pub range: Range<usize>,
    pub class: UtteranceClass,
    pub basis: ClassificationBasis,
}

pub(crate) fn starts_with_marker(text: &str, marker: &str) -> bool {
    text.get(..marker.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(marker))
}

pub(crate) fn charter_head_markers() -> &'static [&'static str] {
    &[
        "# AGENTS.md instructions",
        "# CLAUDE.md instructions",
        "<INSTRUCTIONS>",
        "<!-- loctree-doctrine",
        "<!-- loctree-advise",
        "# Vetcoders Global Agent Charter",
        "# Vetcoders Agent Operating Guide",
        "# Loctree + AICX + Vibecrafted Agent Operating Guide",
        "# The Vibecrafted Manifesto",
        "## **LOCTREE + AICX + VIBECRAFTED",
    ]
}

pub(crate) fn is_dispatch_brief(message: &str) -> bool {
    let head = message.trim_start();
    [
        "You are running under Vibecrafted core runtime.",
        "Read and follow the private task file: ",
    ]
    .iter()
    .any(|marker| starts_with_marker(head, marker))
}

pub(crate) fn is_reingested_charter_block(message: &str) -> bool {
    let head = message.trim_start();
    charter_head_markers()
        .iter()
        .any(|marker| starts_with_marker(head, marker))
}

pub(crate) fn is_typed_directive(line: &str) -> bool {
    let head = line.trim_start();
    ["zadanie:", "task:", "intent:", "[intent]"]
        .iter()
        .any(|marker| starts_with_marker(head, marker))
}

pub(crate) fn head_reference(line: &str) -> Option<ClassificationBasis> {
    let head = line.trim_start();
    let head = ["- ", "* ", "+ "]
        .into_iter()
        .find_map(|bullet| head.strip_prefix(bullet))
        .unwrap_or(head)
        .trim_start();
    if head.starts_with('>') {
        return Some(ClassificationBasis::QuoteMarker);
    }
    if head.starts_with("[Pasted text #") {
        return Some(ClassificationBasis::PasteMarker);
    }
    None
}

pub(crate) fn has_explicit_decision(folded: &str, code: &[(usize, usize)]) -> bool {
    folded.trim_start().starts_with("decision:")
        || contains_outside_code(folded, code, "[decision]")
}

/// A first-person adoption or explicit decision label. Match at the start of
/// prose only, after the caller has ruled out reference and control lanes.
/// Return the original body so subjects and citations retain their spelling.
pub(crate) fn adoption_body(line: &str) -> Option<&str> {
    let line = prose_without_voice_tags(line.trim());
    if line.ends_with('?') {
        return None;
    }
    const HEADS: &[&str] = &[
        "decision:",
        "[decision]",
        "decyzja:",
        "[decyzja]",
        "we decided:",
        "i decided:",
        "we decided to ",
        "i decided to ",
        "we decided that ",
        "i decided that ",
        "we agreed to ",
        "we agreed that ",
        "i approved ",
        "we approved ",
        "we adopted ",
        "from now on, ",
        "from now on ",
        "ustalilismy:",
        "ustalam:",
        "zdecydowalismy:",
        "zdecydowalam:",
        "zdecydowalem:",
        "zdecydowalismy, ze ",
        "zdecydowalam, ze ",
        "zdecydowalem, ze ",
        "ustalilismy, ze ",
        "ustalamy, ze ",
        "zdecydowalismy sie ",
        "wybieramy ",
        "przyjmujemy ",
        "od teraz ",
    ];
    let folded = crate::sanitize::fold_diacritics(line);
    let prefix = HEADS.iter().find(|prefix| folded.starts_with(**prefix))?;
    let boundary = if line.is_ascii() {
        prefix.len()
    } else {
        // The folded prefix can have a different byte length. Find its end
        // in the original rather than slicing the evidence at a folded index.
        let mut folded_len = 0;
        let (index, ch) = line.char_indices().find(|&(_, ch)| {
            let mut utf8 = [0; 4];
            folded_len += crate::sanitize::fold_diacritics(ch.encode_utf8(&mut utf8)).len();
            folded_len >= prefix.len()
        })?;
        index + ch.len_utf8()
    };
    let body = line[boundary..].trim();
    let folded_body = folded[prefix.len()..].trim();
    (!body.is_empty()
        && !body.starts_with(['"', '\'', '“', '„', '>', '`'])
        && ![
            "proposal:",
            "draft:",
            "whether ",
            "propozycja:",
            "projekt:",
            "czy ",
        ]
        .iter()
        .any(|prefix| folded_body.starts_with(prefix)))
    .then_some(body)
}

pub(crate) fn has_policy_phrase(folded: &str, code: &[(usize, usize)]) -> bool {
    crate::parser::intent_phrases::phrases()
        .folded()
        .decision_policy
        .iter()
        .any(|marker| contains_outside_code(folded, code, marker))
}

fn contains_outside_code(text: &str, code: &[(usize, usize)], marker: &str) -> bool {
    text.match_indices(marker).any(|(start, _)| {
        let end = start + marker.len();
        code.iter()
            .all(|&(left, right)| end <= left || start >= right)
    })
}

/// Match inline backtick runs with a closing run of the same length.
pub(crate) fn code_span_ranges(line: &str) -> Vec<(usize, usize)> {
    let mut runs = Vec::new();
    let mut bytes = line.bytes().enumerate().peekable();
    while let Some((start, byte)) = bytes.next() {
        if byte != b'`' {
            continue;
        }
        let mut end = start + 1;
        while bytes.next_if(|&(_, byte)| byte == b'`').is_some() {
            end += 1;
        }
        runs.push((start, end));
    }
    let mut next_by_width = HashMap::new();
    let mut closing_runs = vec![None; runs.len()];
    for (index, &(start, end)) in runs.iter().enumerate().rev() {
        closing_runs[index] = next_by_width.insert(end - start, index);
    }
    let mut ranges = Vec::new();
    let mut index = 0;
    while index < runs.len() {
        if let Some(close) = closing_runs[index] {
            ranges.push((runs[index].0, runs[close].1));
            index = close + 1;
        } else {
            index += 1;
        }
    }
    ranges
}

#[derive(Default)]
pub(crate) struct CodeFence(Option<(u8, usize)>);

impl CodeFence {
    /// Return whether this line is a delimiter or inside a fenced block.
    pub(crate) fn contains_line(&mut self, line: &str) -> bool {
        let head = line.trim_start();
        let marker = head.as_bytes().first().copied();
        let run = marker
            .filter(|&byte| matches!(byte, b'`' | b'~'))
            .map_or(0, |byte| head.bytes().take_while(|&ch| ch == byte).count());
        if let Some((open, width)) = self.0 {
            if marker == Some(open) && run >= width && head[run..].trim().is_empty() {
                self.0 = None;
            }
            return true;
        }
        if let Some(byte) = marker
            && run >= 3
            && (byte == b'~' || !head[run..].contains('`'))
        {
            self.0 = Some((byte, run));
            return true;
        }
        false
    }
}

/// Markdown's other code block: lines indented by four columns after a blank
/// line. An indented paragraph under a list item continues that item instead.
#[derive(Default)]
struct IndentedBlock {
    open: bool,
    in_list: bool,
    after_text: bool,
}

impl IndentedBlock {
    fn contains_line(&mut self, line: &str) -> bool {
        let head = line.trim_start();
        if head.is_empty() {
            self.after_text = false;
            return false;
        }
        let deep = line.starts_with("    ") || line.starts_with('\t');
        self.open = deep && !self.in_list && (self.open || !self.after_text);
        if !deep {
            self.in_list = is_list_item(head);
        }
        self.after_text = true;
        self.open
    }
}

fn is_list_item(head: &str) -> bool {
    head.strip_prefix(['-', '*', '+', '•'])
        .is_some_and(|rest| rest.starts_with([' ', '\t']))
        || head
            .trim_start_matches(|ch: char| ch.is_ascii_digit())
            .strip_prefix(['.', ')'])
            .is_some_and(|rest| rest.len() < head.len() - 1 && rest.starts_with(' '))
}

/// `[Pasted text #1 +40 lines]` usually stands in for text that is absent.
/// When at least that many lines follow, the paste was expanded in place.
fn inline_paste_lines(marker: &str, following: usize) -> usize {
    marker
        .split_once(" +")
        .and_then(|(_, rest)| rest.split_once(" lines]"))
        .and_then(|(count, _)| count.parse().ok())
        .filter(|&count| count <= following)
        .unwrap_or(0)
}

fn is_code_markup(line: &str) -> bool {
    ["//", "*/", "+++ ", "--- "]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        || (line
            .split_once('(')
            .is_none_or(|(callee, _)| !callee.contains(char::is_whitespace))
            && is_code_fragment_line(line))
}

fn local_command_close(head: &str) -> Option<&'static str> {
    [
        ("<local-command-caveat>", "</local-command-caveat>"),
        ("<bash-input>", "</bash-input>"),
        ("<bash-stdout>", "</bash-stdout>"),
        ("<bash-stderr>", "</bash-stderr>"),
    ]
    .into_iter()
    .find_map(|(open, close)| head.starts_with(open).then_some(close))
}

fn prose_without_voice_tags(line: &str) -> &str {
    let head = line.strip_prefix("<codescribe>").unwrap_or(line);
    head.strip_suffix("</codescribe>").unwrap_or(head).trim()
}

/// Identify structural references and classify the remaining prose once.
/// A decision candidate is a text classification, independent of author
/// verification, adoption, scope and whether audio was accurately transcribed.
pub fn classify_spans(text: &str, lane: SpeechLane) -> Vec<ClassifiedSpan> {
    use ClassificationBasis as Basis;
    use UtteranceClass as Class;

    if text.trim().is_empty() {
        return Vec::new();
    }
    let head = prose_without_voice_tags(text.trim());
    let envelope = if lane == SpeechLane::Control {
        Some(Basis::ControlLane)
    } else if head.starts_with("x9bus · ") || head.starts_with("Codescribe · ") {
        // The text itself cannot verify a delivery. Even a linked wake is a
        // reference to the separately replayed ledger event.
        Some(Basis::ForwardedEnvelope)
    } else if matches!(lane, SpeechLane::Human | SpeechLane::Unknown) {
        if is_dispatch_brief(head) {
            Some(Basis::DispatchEnvelope)
        } else if is_reingested_charter_block(head) {
            Some(Basis::Charter)
        } else if local_command_close(head).is_none()
            && crate::extraction::is_harness_injected_noise("user", head)
        {
            Some(Basis::HarnessEnvelope)
        } else {
            None
        }
    } else {
        None
    };
    if let Some(basis) = envelope {
        return vec![ClassifiedSpan {
            range: 0..text.len(),
            class: if basis == Basis::ForwardedEnvelope {
                Class::Reference
            } else {
                Class::Unknown
            },
            basis,
        }];
    }

    let mut fence = CodeFence::default();
    let mut comment_close = None;
    let mut command_close = None;
    let mut diff = false;
    let mut pasted = 0usize;
    let mut block = IndentedBlock::default();
    let mut offset = 0;
    let lines: Vec<_> = text.lines().collect();
    let commit_block = commit_block_indices(&lines);
    text.split_inclusive('\n')
        .enumerate()
        .map(|(index, raw)| {
            let start = offset;
            offset += raw.len();
            let line = raw
                .strip_suffix('\n')
                .map_or(raw, |line| line.strip_suffix('\r').unwrap_or(line));
            let head = prose_without_voice_tags(line.trim());
            let indented = block.contains_line(line);
            let (class, basis) = if pasted > 0 {
                pasted -= 1;
                (Class::Reference, Basis::PasteMarker)
            } else if let Some(close) = command_close {
                command_close = (!head.contains(close)).then_some(close);
                (Class::Reference, Basis::HarnessEnvelope)
            } else if let Some(close) = comment_close {
                comment_close = (!head.contains(close)).then_some(close);
                (Class::Reference, Basis::CodeMarkup)
            } else if fence.contains_line(head) {
                (Class::Reference, Basis::CodeMarkup)
            } else if let Some(close) = local_command_close(head) {
                command_close = (!head.contains(close)).then_some(close);
                (Class::Reference, Basis::HarnessEnvelope)
            } else if head.starts_with("<!--") || head.starts_with("/*") {
                let close = if head.starts_with("<!--") {
                    "-->"
                } else {
                    "*/"
                };
                comment_close = (!head.contains(close)).then_some(close);
                (Class::Reference, Basis::CodeMarkup)
            } else if head.starts_with("diff --git ") || head.starts_with("@@") {
                diff = true;
                (Class::Reference, Basis::CodeMarkup)
            } else if diff && line.starts_with(['+', '-', ' ', '\\']) {
                (Class::Reference, Basis::CodeMarkup)
            } else {
                diff = false;
                if let Some(basis) = head_reference(head) {
                    if basis == Basis::PasteMarker {
                        pasted = inline_paste_lines(head, lines.len() - index - 1);
                    }
                    (Class::Reference, basis)
                } else if indented {
                    (Class::Reference, Basis::CodeMarkup)
                } else if commit_block.contains(&index) {
                    (Class::Reference, Basis::CommitList)
                } else if is_code_markup(head) {
                    (Class::Reference, Basis::CodeMarkup)
                } else {
                    classify_prose(head, lane)
                }
            };
            ClassifiedSpan {
                range: start..start + line.len(),
                class,
                basis,
            }
        })
        .collect()
}

fn classify_prose(line: &str, lane: SpeechLane) -> (UtteranceClass, ClassificationBasis) {
    use ClassificationBasis as Basis;
    use UtteranceClass as Class;

    if lane == SpeechLane::Unknown {
        return (Class::Unknown, Basis::UnknownSpeaker);
    }
    if adoption_body(line).is_some() {
        return (Class::DecisionCandidate, Basis::ExplicitDecision);
    }
    let is_human = lane == SpeechLane::Human;
    if let Some((entry_type, _)) = classify_prose_entry_type(line, is_human) {
        match entry_type {
            EntryType::Decision => {
                let folded = crate::sanitize::fold_diacritics(line);
                let code = code_span_ranges(&folded);
                let basis = if has_explicit_decision(&folded, &code) {
                    Basis::ExplicitDecision
                } else {
                    Basis::PolicyPhrase
                };
                return (Class::DecisionCandidate, basis);
            }
            EntryType::Intent | EntryType::Task | EntryType::Question | EntryType::Why
                if is_human =>
            {
                let basis = if is_typed_directive(line) {
                    Basis::ExplicitDirective
                } else {
                    Basis::IntentPhrase
                };
                return (Class::Instruction, basis);
            }
            _ => {}
        }
    }
    if is_human && looks_like_intent_line(line) {
        return (Class::Instruction, Basis::IntentPhrase);
    }
    (Class::Other, Basis::UnmarkedProse)
}

/// Capitalized English commit-subject verbs (git/changelog/conventional-commit
/// imperative mood). Case-sensitive: real commit subjects are Capitalized, so
/// lowercase prose ("add a retry") is not matched here.
const COMMIT_SUBJECT_VERBS: &[&str] = &[
    "Add",
    "Fix",
    "Update",
    "Remove",
    "Refactor",
    "Implement",
    "Create",
    "Delete",
    "Move",
    "Rename",
    "Drop",
    "Bump",
    "Split",
    "Harden",
    "Allow",
    "Stabilize",
    "Port",
    "Merge",
    "Revert",
    "Close",
    "Resolve",
    "Improve",
    "Switch",
    "Enable",
    "Disable",
    "Replace",
    "Extract",
    "Introduce",
    "Wire",
    "Guard",
    "Expose",
    "Prevent",
    "Support",
];

const CONVENTIONAL_COMMIT_TYPES: &[&str] = &[
    "feat", "fix", "chore", "docs", "refactor", "test", "perf", "build", "ci", "style", "revert",
    "ops", "polish", "release",
];

/// `type: subject` or `type(scope): subject` conventional-commit prefix.
fn is_conventional_commit_prefix(s: &str) -> bool {
    let Some((head, rest)) = s.split_once(": ") else {
        return false;
    };
    if rest.trim().is_empty() {
        return false;
    }
    let type_word = head.split_once('(').map(|(t, _)| t).unwrap_or(head);
    // scope form must actually close its paren
    if head.contains('(') && !head.ends_with(')') {
        return false;
    }
    CONVENTIONAL_COMMIT_TYPES.contains(&type_word)
}

/// `true` when a line reads like a git-log / changelog entry: a leading commit
/// hash, a conventional-commit prefix, or a capitalized commit-subject verb.
/// Used only as a per-line signal; a single such line is NOT enough to suppress
/// it (see [`commit_block_indices`]).
fn looks_like_commit_log_line(line: &str) -> bool {
    let s = line.trim().trim_start_matches(['-', '*', '+', '>']).trim();
    if s.is_empty() {
        return false;
    }
    if let Some((first, rest)) = s.split_once(char::is_whitespace)
        && !rest.trim().is_empty()
        && looks_like_commit_hash(first)
    {
        return true;
    }
    if is_conventional_commit_prefix(s) {
        return true;
    }
    if let Some((first, rest)) = s.split_once(char::is_whitespace)
        && !rest.trim().is_empty()
        && COMMIT_SUBJECT_VERBS.contains(&first)
    {
        return true;
    }
    false
}

/// Document-role awareness: indices of lines that belong to a
/// pasted commit-list / changelog BLOCK — a run of >=2 consecutive
/// commit-log-like lines. A lone imperative is left alone (it may be a real
/// task); only a run is treated as historical reference.
pub(crate) fn commit_block_indices(lines: &[impl AsRef<str>]) -> HashSet<usize> {
    let flags: Vec<bool> = lines
        .iter()
        .map(|l| looks_like_commit_log_line(l.as_ref()))
        .collect();
    let mut block = HashSet::new();
    let mut i = 0;
    while i < flags.len() {
        if flags[i] {
            let start = i;
            while i < flags.len() && flags[i] {
                i += 1;
            }
            if i - start >= 2 {
                block.extend(start..i);
            }
        } else {
            i += 1;
        }
    }
    block
}
