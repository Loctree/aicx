//! Decision lookup uses the same pinned publication as the search context.
//! Its source spans have their own selection and support criteria, independent
//! of the scores assigned to whole sessions or by an optional reranker.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{
    PublishedSearch, candidate_scope_matches, observe_generation_freshness, query_anchors,
    search_project_matches,
};
use crate::decision_register::{DecisionEntry, DecisionRegister, DecisionState};
use crate::sanitize::normalize_query;
use crate::source_index::SearchCoverageGeneration;
use crate::timeline::UtteranceProvenance;
use crate::visibility::VisibilityPolicy;

const MAX_PROFILE_BYTES: u64 = 16 * 1024;
const MAX_COMPETING_DECISIONS: usize = 32;
const MAX_REPLACEMENT_CHAIN: usize = 32;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GateProfile {
    calibration_id: String,
    min_matched_anchors: usize,
    min_anchor_coverage: f64,
    min_score_gap: f64,
}

impl Default for GateProfile {
    fn default() -> Self {
        Self {
            calibration_id: "builtin-v1".into(),
            min_matched_anchors: 1,
            min_anchor_coverage: 2.0 / 3.0,
            min_score_gap: 0.2,
        }
    }
}

impl GateProfile {
    fn load(home: &Path) -> anyhow::Result<Self> {
        let path = home.join("decision-gate.json");
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => anyhow::ensure!(metadata.is_file(), "invalid gate profile path"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        }
        let mut bytes = Vec::new();
        crate::sanitize::open_file_validated(&path)?
            .take(MAX_PROFILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        anyhow::ensure!(
            bytes.len() as u64 <= MAX_PROFILE_BYTES,
            "gate profile too large"
        );
        let profile: Self = serde_json::from_slice(&bytes)?;
        anyhow::ensure!(
            !profile.calibration_id.is_empty()
                && profile.calibration_id.len() <= 80
                && profile.calibration_id.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.')
                })
                && profile.min_matched_anchors > 0
                && profile.min_anchor_coverage > 0.0
                && profile.min_anchor_coverage <= 1.0
                && profile.min_score_gap > 0.0
                && profile.min_score_gap <= 1.0,
            "invalid gate profile thresholds"
        );
        Ok(profile)
    }
}

/// The optional publication lease survives until both output shapes have
/// selected their evidence. Filesystem and mixed-generation reads lack one.
#[derive(Default)]
pub struct DecisionSearchSource {
    pub(super) generation: Option<SearchCoverageGeneration>,
    pub(super) current: bool,
}

#[derive(Serialize)]
struct Citation {
    decision_id: String,
    subject: String,
    quote: String,
    decided_at: chrono::DateTime<chrono::Utc>,
    project: String,
    basis: crate::utterance_classifier::ClassificationBasis,
    state: DecisionState,
    replaced_by: Option<String>,
    agent: String,
    session_id: String,
    source_path: PathBuf,
    chunk_id: String,
    extract_range: std::ops::Range<usize>,
    provenance: UtteranceProvenance,
}

impl From<&DecisionEntry> for Citation {
    fn from(entry: &DecisionEntry) -> Self {
        Self {
            decision_id: entry.decision_id.clone(),
            subject: entry.subject.clone(),
            quote: entry.quote.clone(),
            decided_at: entry.decided_at,
            project: entry.project.clone(),
            basis: entry.basis,
            state: entry.state,
            replaced_by: entry.replaced_by.clone(),
            agent: entry.source.agent.clone(),
            session_id: entry.source.session_id.clone(),
            source_path: entry.source.source_path.clone(),
            chunk_id: entry.source.chunk_id.clone(),
            extract_range: entry.source.extract_range.clone(),
            provenance: entry.provenance.clone(),
        }
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Reason {
    DecisionEvidence,
    RegisterUnavailable,
    CoverageGap,
    InsufficientMatch,
    UnknownSpeaker,
    SourceMissing,
    ConflictingOrUnresolved,
    Uncalibrated,
    ScopeUnknown,
}

impl Reason {
    fn explanation(self) -> &'static str {
        match self {
            Self::DecisionEvidence => "Source-backed operator decision",
            Self::RegisterUnavailable => {
                "decisions are unverified in this index. Run `aicx index` to build the decision register."
            }
            Self::CoverageGap => {
                "this search cannot verify the relevant decision history in the published index."
            }
            Self::InsufficientMatch => {
                "no source-backed operator decision matches the question closely enough."
            }
            Self::UnknownSpeaker => "the source does not verify the person named in the question.",
            Self::SourceMissing => "the decision source or its replacement could not be verified.",
            Self::ConflictingOrUnresolved => {
                "the decision or its replacement is unresolved in the available sources."
            }
            Self::Uncalibrated => "the decision gate profile is invalid.",
            Self::ScopeUnknown => {
                "the decision could not be verified within the requested search filters."
            }
        }
    }
}

/// The same verdict and locators are attached to CLI and MCP responses.
#[derive(Serialize)]
pub struct Answerability {
    status: &'static str,
    reason: Reason,
    message: String,
    calibration_id: Option<String>,
    evidence_refs: Vec<Citation>,
}

impl Answerability {
    fn insufficient(reason: Reason, profile: Option<&GateProfile>) -> Self {
        Self {
            status: "insufficient",
            reason,
            message: format!("I do not know. {}", reason.explanation()),
            calibration_id: profile.map(|profile| profile.calibration_id.clone()),
            evidence_refs: Vec::new(),
        }
    }

    fn supported(chain: Vec<&DecisionEntry>, profile: &GateProfile) -> Self {
        let message = match chain[0].state {
            DecisionState::InForce => "Decision in force",
            DecisionState::Replaced => "Replaced decision",
            DecisionState::Unresolved => "Decision unresolved",
        };
        Self {
            status: "sufficient",
            reason: Reason::DecisionEvidence,
            message: message.into(),
            calibration_id: Some(profile.calibration_id.clone()),
            evidence_refs: chain.into_iter().map(Citation::from).collect(),
        }
    }

    pub fn render_text(&self, has_context: bool) -> String {
        let mut out = String::new();
        if self.evidence_refs.is_empty() {
            let _ = writeln!(out, "{}", self.message);
        }
        for (index, citation) in self.evidence_refs.iter().enumerate() {
            if index != 0 {
                let relationship = if citation.state == DecisionState::InForce {
                    "Replaced by (in force)"
                } else {
                    "Replaced by (later replaced)"
                };
                let _ = writeln!(out, "\n{relationship}");
            }
            for line in citation.quote.lines() {
                let safe = line.replace(char::is_control, "\u{fffd}");
                let _ = writeln!(out, "> {safe}");
            }
            if index == 0 {
                let _ = writeln!(out, "{}", self.message);
            }
            let speaker = citation
                .provenance
                .verified_person
                .as_deref()
                .unwrap_or("Operator (name unverified)");
            let (first, last) = citation.provenance.source_span;
            let _ = writeln!(
                out,
                "{speaker} · {} · {} · {} session {} · {}:{first}-{last} · {}",
                citation
                    .decided_at
                    .to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
                citation.project,
                citation.agent,
                citation.session_id,
                citation.source_path.display(),
                citation.decision_id,
            );
        }
        if has_context {
            out.push_str("\nSearch context\n\n");
        }
        out
    }

    pub fn attach(answer: Option<&Self>, payload: String) -> serde_json::Result<String> {
        let Some(answer) = answer else {
            return Ok(payload);
        };
        let mut value: serde_json::Value = serde_json::from_str(&payload)?;
        value["answerability"] = serde_json::to_value(answer)?;
        serde_json::to_string(&value)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TimeIntent {
    Current,
    Original,
    Previous,
}

struct Question {
    explicit: bool,
    can_promote_short_topic: bool,
    anchors: BTreeSet<String>,
    named_person: Option<String>,
    asks_who: bool,
    asks_why: bool,
    time_intent: TimeIntent,
}

fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

fn stop_word(word: &str) -> bool {
    const QUERY_WORDS: &str = "what which was were did does why how about the for and our that this \
        with from you they have has been can could tell show find previously previous prior old originally \
        original first current currently latest now decision decisions decide decided policy policies \
        rule rules agreed agree agreement choice choose chose settled settle replaced superseded \
        who when made take force czy jaki jaka jakie jak kto kiedy byla bylo jest nasza nasze mamy \
        sprawie temat dotyczaca dotyczace tego decyzja decyzje decyzji polityka polityke polityki \
        ustalenia ustalenie ustalono zdecydowano zdecydowala zdecydowal ustalila ustalil \
        wybralismy wybrano przyjeto obowiazuje obowiazujaca aktualna aktualnie teraz obecna \
        obecnie dlaczego czemu approve poprzednia poprzednio wczesniej pierwsza pierwotnie pierwotna zastapiona";
    QUERY_WORDS
        .split_ascii_whitespace()
        .any(|stop| stop == word)
        || word.starts_with("ustalilis")
        || word.starts_with("zdecydowalis")
}

impl Question {
    fn parse(query: &str, explicit_filter: bool) -> Self {
        let folded = normalize_query(query);
        let tokens: Vec<_> = words(&folded).collect();
        let explicit = explicit_filter
            || tokens.iter().any(|token| {
                matches!(
                    *token,
                    "decision"
                        | "decisions"
                        | "decide"
                        | "decided"
                        | "policy"
                        | "policies"
                        | "rule"
                        | "rules"
                        | "agreed"
                        | "choose"
                        | "chose"
                        | "decyzja"
                        | "decyzje"
                        | "decyzji"
                        | "polityka"
                        | "polityki"
                        | "ustalono"
                        | "obowiazuje"
                        | "zdecydowano"
                        | "ustalenia"
                ) || token.starts_with("zdecydowal")
                    || token.starts_with("ustalil")
            })
            || tokens.windows(2).any(|words| words == ["in", "force"]);
        let time_intent = if tokens.iter().any(|token| {
            matches!(
                *token,
                "original" | "originally" | "first" | "pierwsza" | "pierwotnie" | "pierwotna"
            )
        }) {
            TimeIntent::Original
        } else if tokens.iter().any(|token| {
            matches!(
                *token,
                "previous"
                    | "previously"
                    | "prior"
                    | "old"
                    | "replaced"
                    | "superseded"
                    | "poprzednia"
                    | "poprzednio"
                    | "wczesniej"
                    | "zastapiona"
            )
        }) {
            TimeIntent::Previous
        } else {
            TimeIntent::Current
        };
        let named_person = tokens.windows(3).find_map(|tokens| match tokens {
            [
                "did",
                person,
                "decide" | "agree" | "choose" | "approve" | "make",
            ] if !matches!(*person, "we" | "i" | "you" | "they") => Some(*person),
            [person, "s", "decision" | "choice"] | ["decision" | "choice", "by", person] => {
                Some(*person)
            }
            [
                "co" | "czy",
                person,
                "zdecydowala" | "zdecydowal" | "ustalila" | "ustalil",
            ] => Some(*person),
            [
                "co",
                "zdecydowala" | "zdecydowal" | "ustalila" | "ustalil",
                person,
            ] => Some(*person),
            _ => None,
        });
        let anchors = query_anchors(&folded)
            .into_iter()
            .flat_map(|anchor| anchor.parts)
            .chain(
                tokens
                    .iter()
                    .filter(|word| word.bytes().all(|b| b.is_ascii_digit()))
                    .map(|word| (*word).to_owned()),
            )
            .filter(|anchor| !stop_word(anchor) && named_person != Some(anchor.as_str()))
            .collect::<BTreeSet<_>>();
        Self {
            explicit,
            can_promote_short_topic: (1..=4).contains(&tokens.len())
                && !query.trim_end().ends_with('?'),
            anchors,
            named_person: named_person.map(str::to_owned),
            asks_who: matches!(tokens.first(), Some(&("who" | "kto"))),
            asks_why: matches!(tokens.first(), Some(&("why" | "dlaczego" | "czemu"))),
            time_intent,
        }
    }

    fn support(&self, entry: &DecisionEntry) -> Option<Support> {
        let project = normalize_query(&entry.project);
        let project_words: BTreeSet<_> = words(&project).collect();
        let quote = normalize_query(&entry.quote);
        let quote_words: BTreeSet<_> = words(&quote).collect();
        if self.asks_why
            && !quote_words
                .iter()
                .any(|word| matches!(*word, "because" | "reason" | "poniewaz" | "bo" | "gdyz"))
        {
            return None;
        }
        let mut matched = 0;
        let mut required = 0;
        for anchor in &self.anchors {
            let present = quote_words.contains(anchor.as_str())
                || (anchor.len() >= 5 && quote_words.iter().any(|word| same_stem(anchor, word)));
            // A project token may locate the scope. It cannot be the only
            // match, even if the speaker repeats the project name in the quote.
            if project_words.contains(anchor.as_str()) {
                continue;
            }
            required += 1;
            if present {
                matched += 1;
            } else if anchor.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
        }
        (matched > 0).then(|| Support {
            matched,
            coverage: matched as f64 / required as f64,
        })
    }
}

fn same_stem(left: &str, right: &str) -> bool {
    // Use whole normalized tokens and allow short inflectional endings.
    // Never use arbitrary substring matches inside a longer word.
    let prefix = left
        .bytes()
        .zip(right.bytes())
        .take_while(|(l, r)| l == r)
        .count();
    prefix >= 5 && left.len() - prefix <= 3 && right.len() - prefix <= 3
}

#[derive(Clone, Copy)]
struct Support {
    matched: usize,
    coverage: f64,
}

impl Support {
    fn passes(self, profile: &GateProfile) -> bool {
        self.matched >= profile.min_matched_anchors && self.coverage >= profile.min_anchor_coverage
    }
}

impl PublishedSearch {
    pub(crate) fn is_explicit_decision_question(&self, query: &str) -> bool {
        Question::parse(query, self.kind == Some("distill:decision")).explicit
    }

    /// Form a separate selection of exact decision spans. Optional model
    /// refinement is already finished, and cannot supply authority or change
    /// what the original question means. Exploratory results remain context.
    pub fn decision_answer(
        &self,
        query: &str,
        source: &DecisionSearchSource,
    ) -> Option<Answerability> {
        let question = Question::parse(query, self.kind == Some("distill:decision"));
        if !question.explicit && !question.can_promote_short_topic {
            return None;
        }
        let unavailable = |reason| {
            question
                .explicit
                .then(|| Answerability::insufficient(reason, None))
        };
        let Some(generation) = &source.generation else {
            return unavailable(Reason::RegisterUnavailable);
        };
        if self.frame.is_some()
            || self
                .kind
                .is_some_and(|kind| !matches!(kind, "distill:decision" | "conversations"))
            || self.filters.score_min.is_some()
        {
            return unavailable(Reason::ScopeUnknown);
        }
        let register = match DecisionRegister::load(generation.directory()) {
            Ok(Some(register)) => register,
            Ok(None) => return unavailable(Reason::RegisterUnavailable),
            Err(_) => return unavailable(Reason::CoverageGap),
        };
        let profile = match GateProfile::load(&self.home) {
            Ok(profile) => profile,
            Err(_) => return unavailable(Reason::Uncalibrated),
        };
        let insufficient = |reason| Some(Answerability::insufficient(reason, Some(&profile)));
        let entries = match self.projects.as_slice() {
            [Some(project)]
                if project.contains('/')
                    && !project.ends_with('/')
                    && !project.starts_with('/') =>
            {
                register.project_entries(project)
            }
            _ => register.entries.as_slice(),
        };
        let scoped = entries.iter().filter(|entry| {
            let date = entry.decided_at.date_naive().to_string();
            (self.projects.is_empty()
                || self.projects.iter().any(|scope| {
                    scope
                        .as_deref()
                        .is_none_or(|scope| search_project_matches(&entry.project, scope))
                }))
                && candidate_scope_matches(
                    Some(&entry.source.agent),
                    Some(&date),
                    None,
                    &self.filters,
                )
        });
        let mut matches = Vec::new();
        for entry in scoped {
            if let Some(support) = question.support(entry) {
                matches.push((entry, support));
            }
        }
        matches.sort_unstable_by(|(left, a), (right, b)| {
            b.coverage
                .total_cmp(&a.coverage)
                .then_with(|| b.matched.cmp(&a.matched))
                .then_with(|| left.decision_id.cmp(&right.decision_id))
        });
        let Some((_, top_support)) = matches.first() else {
            return if question.explicit {
                insufficient(if source.current {
                    Reason::InsufficientMatch
                } else {
                    Reason::CoverageGap
                })
            } else {
                None
            };
        };
        if !top_support.passes(&profile) {
            return question
                .explicit
                .then(|| Answerability::insufficient(Reason::InsufficientMatch, Some(&profile)));
        }
        let in_competition = matches.iter().take_while(|(_, support)| {
            top_support.coverage - support.coverage < profile.min_score_gap
        });
        let mut competing: Vec<_> = in_competition
            .take(MAX_COMPETING_DECISIONS + 1)
            .map(|(entry, _)| *entry)
            .collect();
        if competing.len() > MAX_COMPETING_DECISIONS {
            return insufficient(Reason::ConflictingOrUnresolved);
        }
        if question.named_person.is_some() || question.asks_who {
            competing.retain(|entry| {
                entry
                    .provenance
                    .verified_person
                    .as_deref()
                    .is_some_and(|name| {
                        question
                            .named_person
                            .as_ref()
                            .is_none_or(|person| normalize_query(name) == *person)
                    })
            });
            if competing.is_empty() {
                return insufficient(Reason::UnknownSpeaker);
            }
        }
        let chain = match select_chain(&register, &competing, question.time_intent) {
            Ok(chain) => chain,
            Err(reason) => return insufficient(reason),
        };
        if !question
            .support(chain[0])
            .is_some_and(|support| support.passes(&profile))
        {
            return insufficient(Reason::InsufficientMatch);
        }
        if !register.is_complete_for(&chain[0].project) {
            return insufficient(Reason::CoverageGap);
        }
        let Ok(visibility) = VisibilityPolicy::load_for_home(&self.home) else {
            return insufficient(Reason::SourceMissing);
        };
        if !register.visibility_matches(&visibility) {
            return insufficient(Reason::CoverageGap);
        }
        let Ok(manifest) =
            aicx_retrieve::Manifest::read_from_path(&generation.directory().join("manifest.json"))
        else {
            return insufficient(Reason::CoverageGap);
        };
        // The general browsing status may use a cached census. Check again
        // before reporting which decision is in force.
        if observe_generation_freshness(&manifest, false).0 != "current"
            || crate::vector_index::hybrid_index_dir(None).ok().as_deref()
                != Some(generation.directory())
        {
            return insufficient(Reason::CoverageGap);
        }
        if chain
            .iter()
            .any(|entry| !entry.source.is_current(&self.home, &visibility))
        {
            return insufficient(Reason::SourceMissing);
        }
        Some(Answerability::supported(chain, &profile))
    }
}

fn select_chain<'a>(
    register: &'a DecisionRegister,
    competing: &[&'a DecisionEntry],
    time_intent: TimeIntent,
) -> Result<Vec<&'a DecisionEntry>, Reason> {
    // A replacement may be outside the query's date or provider filters.
    // Follow lifecycle edges before presenting the selected historical span.
    let mut chains = Vec::new();
    for &entry in competing {
        let mut cursor = entry;
        let mut chain = Vec::new();
        loop {
            if chain.len() == MAX_REPLACEMENT_CHAIN || cursor.state == DecisionState::Unresolved {
                return Err(Reason::ConflictingOrUnresolved);
            }
            chain.push(cursor);
            let Some(successor) = &cursor.replaced_by else {
                break;
            };
            let next = register.entry(successor).ok_or(Reason::SourceMissing)?;
            if next.decided_at <= cursor.decided_at || next.project != cursor.project {
                return Err(Reason::ConflictingOrUnresolved);
            }
            cursor = next;
        }
        if cursor.state != DecisionState::InForce {
            return Err(Reason::ConflictingOrUnresolved);
        }
        chains.push(chain);
    }
    let terminal = &chains[0]
        .last()
        .expect("each chain has a source")
        .decision_id;
    if chains
        .iter()
        .any(|chain| &chain[chain.len() - 1].decision_id != terminal)
    {
        return Err(Reason::ConflictingOrUnresolved);
    }
    match time_intent {
        TimeIntent::Current => chains.into_iter().min_by_key(Vec::len),
        TimeIntent::Original => chains.into_iter().max_by_key(Vec::len),
        TimeIntent::Previous => chains
            .into_iter()
            .filter(|chain| chain.len() > 1)
            .min_by_key(Vec::len),
    }
    .ok_or(Reason::ConflictingOrUnresolved)
}
