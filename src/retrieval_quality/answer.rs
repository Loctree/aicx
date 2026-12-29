//! Answers to "what did we decide about X?" from what the operator said.
//!
//! Retrieval proposes utterances and the configured judge scores them by id.
//! This module turns those scores into a verdict, checks chronology and
//! author, and prints the stored quote. Without a judge it shows what was said
//! and claims neither a decision nor its absence.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::io::Read;
use std::path::Path;
use std::time::Instant;

use anyhow::{Result, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::{Endpoint, Setting};
use super::judge::{self, Answers, Questions};
use super::{QualityConfig, checked_query, http, rerank};
use crate::search_engine::{
    Found, PublishedSearch, UtteranceSearch, UtteranceSource, asks_a_question,
};
use crate::timeline::{AuthorBasis, FrameKind, UtteranceTransport};
use crate::utterance_register::{Context, ContextSpeaker, SourceState, Standing, Utterance};

const PROFILE_FILE: &str = "decision-gate.json";
const MAX_PROFILE_BYTES: u64 = 16 * 1024;
/// Utterances that the reranker reads, and those that the judge reads after it.
const MAX_POOL: usize = 200;
const MAX_CANDIDATES: usize = 100;
/// Requests of the first judge round. They run side by side.
const MAX_BATCHES: usize = 5;
/// Damping of reciprocal ranks, as in the search that made the first order.
const RANK_DAMPING: f64 = 60.0;
const MAX_FINALISTS: usize = 4;
/// A later choice may replace an earlier one below the threshold for a first
/// answer, because an outdated decision must not pass as current. It still has
/// to be about the question.
const MIN_SUCCESSOR_SETTLES: f64 = 0.5;
const MAX_LATER: usize = 10;
const MAX_PAIRS: usize = 48;
const MAX_SAID: usize = 5;
const MAX_REPEATED_QUESTION: usize = 300;

/// The one place that holds judge thresholds. `$AICX_HOME/decision-gate.json`
/// replaces it, and raw probabilities stay in the JSON output so that they can
/// be calibrated from outside.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GateProfile {
    calibration_id: String,
    min_settles: f64,
    min_decision: f64,
    min_instruction: f64,
    min_replaces: f64,
    /// Below this score an utterance is not even about the question.
    min_related: f64,
}

impl Default for GateProfile {
    fn default() -> Self {
        Self {
            calibration_id: "builtin-uncalibrated".into(),
            min_settles: 0.6,
            min_decision: 0.6,
            min_instruction: 0.5,
            min_replaces: 0.3,
            min_related: 0.2,
        }
    }
}

impl GateProfile {
    fn load(home: &Path) -> Result<Self> {
        let path = home.join(PROFILE_FILE);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) => ensure!(metadata.is_file(), "not a regular file"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        }
        let mut bytes = Vec::new();
        crate::sanitize::open_file_validated(&path)?
            .take(MAX_PROFILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX_PROFILE_BYTES, "file too large");
        let profile: Self = serde_json::from_slice(&bytes)?;
        ensure!(
            !profile.calibration_id.is_empty()
                && profile.calibration_id.len() <= 80
                && profile
                    .calibration_id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte)),
            "invalid calibration_id"
        );
        ensure!(
            [
                profile.min_settles,
                profile.min_decision,
                profile.min_instruction,
                profile.min_replaces,
                profile.min_related,
            ]
            .iter()
            .all(|threshold| *threshold > 0.0 && *threshold <= 1.0),
            "thresholds must be above 0 and at most 1"
        );
        Ok(profile)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Answered,
    Unknown,
    /// Something was said, and nobody could judge whether it decides anything.
    NotJudged,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Cause {
    NothingFound,
    FoundNotSettled,
    JudgeUnavailable,
    HiddenByPolicy,
    RegisterUnavailable,
    ThresholdsInvalid,
    OutsideFilters,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    /// Nothing in the searched sources replaces it.
    InForce,
    Replaced,
    /// Later utterances were not judged, so it may have been replaced.
    CurrentnessNotChecked,
}

#[derive(Debug, Serialize)]
struct Quote {
    id: String,
    quote: String,
    said_at: Option<DateTime<Utc>>,
    /// Never guessed. Null until a source proves who the operator is.
    person: Option<String>,
    author_basis: AuthorBasis,
    transport: UtteranceTransport,
    spoken: bool,
    projects: Vec<String>,
    copies: u32,
    /// Other places where the same words stand.
    places: Vec<SeenAt>,
    /// What the quote replies to. It is not part of what was decided.
    context: Option<Context>,
    agent: String,
    session_id: String,
    source_path: String,
    source_span: (u64, u64),
    chunk_id: String,
    extract_range: std::ops::Range<usize>,
}

#[derive(Debug, Serialize)]
struct SeenAt {
    agent: String,
    session_id: String,
    said_at: Option<DateTime<Utc>>,
    source_span: (u64, u64),
}

#[derive(Debug, Serialize)]
struct Settled {
    state: State,
    kind: &'static str,
    replaced_by: Option<String>,
    #[serde(flatten)]
    quote: Quote,
}

#[derive(Debug, Serialize)]
struct Caveat {
    code: &'static str,
    message: String,
}

#[derive(Debug, Default, Serialize)]
struct Searched {
    projects: Vec<String>,
    utterances: usize,
    /// Time of the latest utterance inside the requested scope.
    until: Option<DateTime<Utc>>,
    indexed_at: Option<DateTime<Utc>>,
    lanes: Vec<&'static str>,
    /// Candidates that the reranker read.
    reranked: usize,
    /// Later utterances on the same subject that the judge compared.
    later_compared: usize,
}

#[derive(Debug, Serialize)]
struct Scored {
    id: String,
    text: String,
    said_at: Option<DateTime<Utc>>,
    lexical_rank: Option<usize>,
    dense_rank: Option<usize>,
    settles: Option<f64>,
    decision: Option<f64>,
    instruction: Option<f64>,
}

#[derive(Debug, Serialize)]
struct Replacement {
    later: String,
    earlier: String,
    probability: Option<f64>,
    accepted: bool,
}

#[derive(Debug, Serialize)]
struct Judgement {
    model: String,
    thresholds: GateProfile,
    calls: usize,
    candidates: Vec<Scored>,
    replacements: Vec<Replacement>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
}

#[derive(Debug, Default, Serialize)]
struct Timings {
    open_register: u128,
    retrieval: u128,
    rerank: u128,
    judge: Vec<u128>,
    total: u128,
}

/// The same answer is attached to CLI and MCP responses.
#[derive(Debug, Serialize)]
pub struct Answerability {
    status: Status,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<Cause>,
    message: String,
    answers: Vec<Settled>,
    /// Shown for orientation. None of these is claimed to be a decision.
    said: Vec<Quote>,
    searched: Searched,
    caveats: Vec<Caveat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    judgement: Option<Judgement>,
    timings_ms: Timings,
}

impl Answerability {
    fn unknown(cause: Cause, reason: impl std::fmt::Display) -> Self {
        Self {
            status: Status::Unknown,
            cause: Some(cause),
            message: format!("I do not know. {reason}"),
            answers: Vec::new(),
            said: Vec::new(),
            searched: Searched::default(),
            caveats: Vec::new(),
            judgement: None,
            timings_ms: Timings::default(),
        }
    }

    pub fn attach(answer: Option<&Self>, payload: String) -> serde_json::Result<String> {
        let Some(answer) = answer else {
            return Ok(payload);
        };
        let mut value: Value = serde_json::from_str(&payload)?;
        value["answerability"] = serde_json::to_value(answer)?;
        serde_json::to_string(&value)
    }

    pub fn render_text(&self, has_context: bool) -> String {
        let mut out = String::new();
        for (index, answer) in self.answers.iter().enumerate() {
            if index > 0 {
                out.push('\n');
            }
            write_quote(&mut out, &answer.quote);
            let _ = match answer.state {
                State::InForce => writeln!(
                    out,
                    "  {}, in force as far as the searched sources show",
                    answer.kind
                ),
                State::Replaced => writeln!(
                    out,
                    "  {}, replaced later by {}",
                    answer.kind,
                    answer
                        .replaced_by
                        .as_deref()
                        .unwrap_or("an unknown utterance")
                ),
                State::CurrentnessNotChecked => writeln!(
                    out,
                    "  {}, not checked whether something later replaced it",
                    answer.kind
                ),
            };
        }
        if self.status != Status::Answered {
            let _ = writeln!(out, "{}", self.message);
        }
        if !self.said.is_empty() {
            let heading = if self.status == Status::NotJudged {
                "Said, not judged"
            } else {
                "Said, but it does not settle the question"
            };
            let _ = writeln!(out, "\n{heading}");
            for quote in &self.said {
                write_quote(&mut out, quote);
            }
        }
        if self.searched.utterances > 0 {
            let _ = write!(
                out,
                "\nSearched {} operator utterance(s)",
                self.searched.utterances
            );
            if let Some(until) = self.searched.until {
                let _ = write!(out, " up to {}", stamp(until));
            }
            if self.searched.later_compared > 0 {
                let _ = write!(
                    out,
                    ", compared {} later one(s) on the same subject",
                    self.searched.later_compared
                );
            }
            out.push('\n');
        }
        for caveat in &self.caveats {
            let _ = writeln!(out, "Note: {}", caveat.message);
        }
        let judge: u128 = self.timings_ms.judge.iter().sum();
        let _ = writeln!(
            out,
            "Answered in {} ms ({} judge call(s), {judge} ms)",
            self.timings_ms.total,
            self.timings_ms.judge.len()
        );
        if has_context {
            out.push_str("\nSearch context\n\n");
        }
        out
    }
}

fn stamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn printable(text: &str) -> String {
    text.replace(char::is_control, "\u{fffd}")
}

fn write_quote(out: &mut String, quote: &Quote) {
    for line in quote.quote.lines() {
        let _ = writeln!(out, "> {}", printable(line));
    }
    let (first, last) = quote.source_span;
    let _ = writeln!(
        out,
        "  {} · {} · {} · {} · {} session {} · {}:{first}-{last} · {}",
        quote
            .person
            .as_deref()
            .unwrap_or("Operator (name unverified)"),
        quote.said_at.map_or_else(|| "time unknown".into(), stamp),
        if quote.spoken { "spoken" } else { "typed" },
        if quote.projects.is_empty() {
            "project unknown".into()
        } else {
            quote.projects.join(", ")
        },
        quote.agent,
        printable(&quote.session_id),
        printable(&quote.source_path),
        quote.id,
    );
    if let Some(context) = &quote.context {
        let speaker = match context.speaker {
            ContextSpeaker::Assistant => "the assistant",
            ContextSpeaker::Operator => "the operator's previous words",
            ContextSpeaker::Quoted => "quoted text",
        };
        let excerpt: Vec<_> = context.text.split_whitespace().collect();
        let excerpt = excerpt.join(" ");
        let mut shown: String = excerpt.chars().take(200).collect();
        if shown.len() < excerpt.len() {
            shown.push('…');
        }
        let _ = writeln!(
            out,
            "  after {speaker}, not part of the quote: {}",
            printable(&shown)
        );
    }
}

/// Read the published register and answer one question, for CLI and MCP alike.
/// `None` means that the query browses sessions and asks nothing.
pub async fn answer_question(
    request: &PublishedSearch,
    config: &QualityConfig,
    query: &str,
    source: UtteranceSource,
) -> Option<Answerability> {
    if !is_question(request, query) {
        return None;
    }
    let started = Instant::now();
    let mut answer = build_answer(request, config, query, source).await;
    answer.timings_ms.total = started.elapsed().as_millis();
    Some(answer)
}

/// The same rule keeps the older sufficiency stage away from these questions.
pub(super) fn is_question(request: &PublishedSearch, query: &str) -> bool {
    request.kind == Some("distill:decision") || asks_a_question(query)
}

async fn build_answer(
    request: &PublishedSearch,
    config: &QualityConfig,
    query: &str,
    source: UtteranceSource,
) -> Answerability {
    if request
        .frame
        .is_some_and(|frame| frame != FrameKind::UserMsg)
        || request
            .kind
            .is_some_and(|kind| !matches!(kind, "distill:decision" | "conversations"))
    {
        return Answerability::unknown(
            Cause::OutsideFilters,
            "The requested filters exclude what the operator said.",
        );
    }
    let index_current = source.is_current();
    let mut timings = Timings::default();
    let opened = Instant::now();
    let search = {
        let request = request.clone();
        tokio::task::spawn_blocking(move || UtteranceSearch::open(request, source)).await
    };
    let search = match search {
        Ok(Ok(Some(search))) => search,
        Ok(Ok(None)) => {
            return Answerability::unknown(
                Cause::RegisterUnavailable,
                "This index does not hold operator utterances yet. Run `aicx index`.",
            );
        }
        Ok(Err(error)) => {
            return Answerability::unknown(
                Cause::RegisterUnavailable,
                format!("Operator utterances could not be read ({error}). Run `aicx index`."),
            );
        }
        Err(_) => {
            return Answerability::unknown(
                Cause::RegisterUnavailable,
                "The utterance search worker failed.",
            );
        }
    };
    timings.open_register = opened.elapsed().as_millis();

    let retrieving = Instant::now();
    let question = query.to_owned();
    let matched = tokio::task::spawn_blocking(move || {
        let list = search.matching(&question, MAX_POOL);
        (search, list)
    })
    .await;
    let Ok((search, Ok(list))) = matched else {
        return Answerability::unknown(
            Cause::RegisterUnavailable,
            "Operator utterances could not be searched. Run `aicx index`.",
        );
    };
    timings.retrieval = retrieving.elapsed().as_millis();

    let mut case = Case {
        caveats: coverage_caveats(&search, request, index_current),
        searched: searched(&search, request),
        search,
        home: request.home.clone(),
        timings,
    };
    if list.found.is_empty() {
        let hidden = list.hidden > 0 || case.search.scope_is_hidden();
        return case.finish(if hidden {
            hidden_by_policy()
        } else {
            Answerability::unknown(
                Cause::NothingFound,
                "Nothing the operator said in the searched sources matches this.",
            )
        });
    }
    if list.hidden > 0 {
        case.note(
            "hidden_by_policy",
            format!(
                "{} matching utterance(s) are hidden by .aicxignore",
                list.hidden
            ),
        );
    }
    let endpoint = match &config.decision {
        Setting::Configured(endpoint) => endpoint,
        Setting::Invalid(detail) => {
            return case.not_judged(
                &list.found,
                &format!("The judge is misconfigured: {detail}"),
            );
        }
        Setting::Disabled | Setting::LocalReranker => {
            return case.not_judged(
                &list.found,
                "No judge is configured under [retrieval.decision], or it was turned off",
            );
        }
    };
    let profile = match GateProfile::load(&request.home) {
        Ok(profile) => profile,
        Err(error) => {
            let mut answer =
                case.not_judged(&list.found, &format!("{PROFILE_FILE} is invalid ({error})"));
            answer.cause = Some(Cause::ThresholdsInvalid);
            return answer;
        }
    };
    let question = match checked_query(query) {
        Ok(question) => question,
        Err(error) => return case.not_judged(&list.found, &format!("Not sent: {error}")),
    };
    let found = case
        .best_first(&config.reranker, &question, list.found)
        .await;
    case.judge(endpoint, profile, &question, found).await
}

/// Join two orders of the same candidates. The reranker reads question and
/// text together and counts twice. The search order still helps where a model
/// overlooks a reply that is short or has no subject of its own.
fn joined_order(scores: &[f64], total: usize) -> Vec<usize> {
    let mut reranked: Vec<_> = (0..scores.len()).collect();
    reranked.sort_by(|&a, &b| scores[b].total_cmp(&scores[a]).then(a.cmp(&b)));
    let mut support: Vec<_> = (0..total)
        .map(|rank| 1.0 / (RANK_DAMPING + rank as f64 + 1.0))
        .collect();
    for (rank, index) in reranked.into_iter().enumerate() {
        support[index] += 2.0 / (RANK_DAMPING + rank as f64 + 1.0);
    }
    let mut order: Vec<_> = (0..total).collect();
    order.sort_by(|&a, &b| support[b].total_cmp(&support[a]).then(a.cmp(&b)));
    order
}

/// Everything known about one question while its answer is put together.
struct Case {
    search: UtteranceSearch,
    home: std::path::PathBuf,
    searched: Searched,
    caveats: Vec<Caveat>,
    timings: Timings,
}

impl Case {
    fn note(&mut self, code: &'static str, message: String) {
        self.caveats.push(Caveat { code, message });
    }

    fn finish(mut self, mut answer: Answerability) -> Answerability {
        self.caveats.append(&mut answer.caveats);
        answer.caveats = self.caveats;
        answer.searched = self.searched;
        answer.timings_ms = self.timings;
        answer
    }

    fn quote(&self, index: usize) -> Quote {
        let utterance = self.search.utterance(index);
        let source = self.search.register.source(utterance);
        Quote {
            id: utterance.id.clone(),
            quote: utterance.text.clone(),
            said_at: utterance.said_at,
            person: utterance.verified_person.clone(),
            author_basis: utterance.author_basis,
            transport: utterance.transport,
            spoken: utterance.spoken,
            projects: utterance.projects.clone(),
            copies: utterance.copies,
            places: self
                .search
                .places(utterance)
                .map(|(place, source)| SeenAt {
                    agent: source.agent.clone(),
                    session_id: source.session_id.clone(),
                    said_at: place.said_at,
                    source_span: place.source_span,
                })
                .collect(),
            context: utterance.context.clone(),
            agent: source.agent.clone(),
            session_id: source.session_id.clone(),
            source_path: source.source_path.display().to_string(),
            source_span: utterance.source_span,
            chunk_id: source.chunk_id.clone(),
            extract_range: utterance.extract_range.clone(),
        }
    }

    /// Put the most relevant utterances in front of the judge. Without a
    /// reranker the order of the search stands.
    async fn best_first(
        &mut self,
        reranker: &Setting,
        question: &str,
        found: Vec<Found>,
    ) -> Vec<Found> {
        let discovered;
        let endpoint = match reranker {
            Setting::Configured(endpoint) => endpoint,
            Setting::LocalReranker => match http::discover_local_reranker().await {
                Ok(endpoint) => {
                    discovered = endpoint;
                    &discovered
                }
                Err(_) => return found,
            },
            Setting::Invalid(_) | Setting::Disabled => return found,
        };
        let mut budget = endpoint
            .max_candidates
            .saturating_mul(endpoint.max_doc_bytes);
        // The text alone. With its context a remark ranks by what it answers.
        let documents: Vec<_> = found
            .iter()
            .map(|found| crate::redact::redact_secrets(&self.search.utterance(found.index).text))
            .take_while(|text| {
                let fits = text.len() <= budget;
                budget = budget.saturating_sub(text.len());
                fits
            })
            .collect();
        if documents.len() < 2 {
            return found;
        }
        let asked = Instant::now();
        let scores = rerank::scores(endpoint, question, &documents).await;
        self.timings.rerank = asked.elapsed().as_millis();
        match scores {
            Ok(scores) => {
                self.searched.reranked = scores.len();
                joined_order(&scores, found.len())
                    .into_iter()
                    .map(|index| found[index])
                    .collect()
            }
            Err(error) => {
                self.note(
                    "not_reranked",
                    format!("the reranker did not order the candidates ({error})"),
                );
                found
            }
        }
    }

    fn not_judged(self, found: &[Found], reason: &str) -> Answerability {
        let said = found
            .iter()
            .take(MAX_SAID)
            .map(|found| self.quote(found.index))
            .collect();
        let answer = Answerability {
            status: Status::NotJudged,
            said,
            ..Answerability::unknown(
                Cause::JudgeUnavailable,
                format!("{reason}, so the closest utterances are shown without a verdict."),
            )
        };
        self.finish(answer)
    }

    async fn judge(
        mut self,
        endpoint: &Endpoint,
        profile: GateProfile,
        question: &str,
        found: Vec<Found>,
    ) -> Answerability {
        let budget = endpoint
            .max_candidates
            .saturating_mul(endpoint.max_doc_bytes);
        let mut bench = Bench::new(budget);
        let mut batches = vec![Vec::new()];
        for candidate in found.iter().take(MAX_CANDIDATES) {
            let mut seat = bench.admit(&self.search, *candidate);
            if seat.is_none() && batches.len() < MAX_BATCHES {
                batches.push(Vec::new());
                bench.refill(budget);
                seat = bench.admit(&self.search, *candidate);
            }
            // The next one may be shorter and still fit.
            if let Some((seat, batch)) = seat.zip(batches.last_mut()) {
                batch.push(seat);
            }
        }
        batches.retain(|batch| !batch.is_empty());
        if bench.seats.is_empty() {
            return self.not_judged(&found, "No utterance fits the judge's input budget");
        }
        let wanted = found.len().min(MAX_CANDIDATES);
        if bench.seats.len() < wanted {
            self.note(
                "candidates_cut",
                format!(
                    "{} of {} matching utterances fit the judge's input budget",
                    bench.seats.len(),
                    wanted
                ),
            );
        }
        let mut judgement = Judgement {
            model: endpoint.model.clone(),
            thresholds: profile.clone(),
            calls: batches.len(),
            candidates: Vec::new(),
            replacements: Vec::new(),
            failure: None,
        };
        let asked = Instant::now();
        let rounds: Vec<_> = batches
            .iter()
            .map(|batch| {
                let mut questions = Questions::new();
                for &seat in batch {
                    let name = seat_name(seat);
                    questions.insert(settles_key(seat), settles_question(&name, question));
                    questions.insert(decision_key(seat), decision_question(&name));
                }
                (bench.state(&self.search, question, batch), questions)
            })
            .collect();
        let first = futures::future::join_all(rounds.iter().map(async |(state, questions)| {
            let answers = judge::ask(endpoint, state, questions).await;
            (answers, asked.elapsed().as_millis())
        }))
        .await;
        // A verdict on a part of the candidates could miss the one that
        // matters, so one failed request fails the round.
        let mut failure = None;
        for (answers, elapsed) in first {
            self.timings.judge.push(elapsed);
            match answers {
                Ok(answers) => bench.record(&answers),
                Err(error) => failure = Some(error),
            }
        }
        match failure {
            None => {}
            Some(error) => {
                judgement.failure = Some(error.to_string());
                let mut answer =
                    self.not_judged(&found, &format!("The judge is unavailable ({error})"));
                answer.judgement = Some(judgement);
                return answer;
            }
        }

        let finalists = bench.finalists(&self.search, &profile);
        if finalists.is_empty() {
            let judged = bench.seats.len();
            let mut close: Vec<_> = (0..judged)
                .filter(|&seat| {
                    bench.seats[seat].settles() >= profile.min_related
                        || bench.seats[seat].found.lexical_rank.is_some()
                })
                .collect();
            close.sort_by(|&a, &b| {
                bench.seats[b]
                    .settles()
                    .total_cmp(&bench.seats[a].settles())
            });
            let related = close.len();
            let said: Vec<_> = close
                .into_iter()
                .take(MAX_SAID)
                .map(|seat| self.quote(bench.seats[seat].found.index))
                .collect();
            judgement.candidates = bench.scores(&self.search);
            let answer = if related == 0 && self.search.scope_is_hidden() {
                hidden_by_policy()
            } else if related == 0 {
                Answerability::unknown(
                    Cause::NothingFound,
                    format!(
                        "The {judged} nearest utterance(s) were judged and none is about this."
                    ),
                )
            } else {
                Answerability::unknown(
                    Cause::FoundNotSettled,
                    format!(
                        "{related} related utterance(s) were found and none of them settles the question."
                    ),
                )
            };
            let answer = Answerability {
                said,
                judgement: Some(judgement),
                ..answer
            };
            return self.finish(answer);
        }

        let retrieving = Instant::now();
        let seeds: Vec<_> = finalists
            .iter()
            .map(|&seat| bench.seats[seat].found.index)
            .collect();
        let (search, later) = {
            let search = self.search;
            match tokio::task::spawn_blocking(move || {
                let later = search.later_than(&seeds, MAX_LATER);
                (search, later)
            })
            .await
            {
                Ok(done) => done,
                // The worker owned the register. Without it no quote is safe.
                Err(_) => {
                    return Answerability::unknown(
                        Cause::RegisterUnavailable,
                        "The utterance search worker failed.",
                    );
                }
            }
        };
        self.search = search;
        self.timings.retrieval += retrieving.elapsed().as_millis();
        let later_searched = later.is_ok();
        if !later_searched {
            self.note(
                "currentness_not_checked",
                "the search for later changes failed".into(),
            );
        }
        let later_list = later.unwrap_or_default();
        bench.refill(budget);
        for &seat in &finalists {
            bench.spend(&self.search, seat);
        }
        let mut later = Vec::new();
        let mut unseated = 0;
        for candidate in later_list.found {
            match bench.seat_of(candidate.index) {
                Some(seat) => {
                    bench.spend(&self.search, seat);
                    later.push(seat);
                }
                None => match bench.admit(&self.search, candidate) {
                    Some(seat) => later.push(seat),
                    None => unseated += 1,
                },
            }
        }
        if unseated > 0 {
            self.note(
                "later_cut",
                format!("{unseated} later utterance(s) did not fit the judge's input budget"),
            );
        }

        let pairs = bench.pairs(&self.search, &finalists, &later);
        if pairs.len() > MAX_PAIRS {
            self.note(
                "later_cut",
                format!(
                    "{} later comparison(s) were left out",
                    pairs.len() - MAX_PAIRS
                ),
            );
        }
        let pairs = &pairs[..pairs.len().min(MAX_PAIRS)];
        let mut questions = Questions::new();
        let mut shown = finalists.clone();
        shown.extend(later.iter().filter(|seat| !finalists.contains(seat)));
        for &seat in &shown {
            questions.insert(instruction_key(seat), format!("Is the text of {} an order for somebody to do something, rather than a statement of what was chosen?", seat_name(seat)));
        }
        for &seat in &later {
            let name = seat_name(seat);
            if bench.seats[seat].decision.is_none() {
                questions.insert(settles_key(seat), settles_question(&name, question));
                questions.insert(decision_key(seat), decision_question(&name));
            }
        }
        for &(new, old) in pairs {
            questions.insert(
                replaces_key(new, old),
                replaces_question(&seat_name(new), &seat_name(old), question),
            );
        }
        let asked = Instant::now();
        judgement.calls += 1;
        let second = judge::ask(
            endpoint,
            &bench.state(&self.search, question, &shown),
            &questions,
        )
        .await;
        self.timings.judge.push(asked.elapsed().as_millis());
        let checked = match second {
            Ok(answers) => {
                bench.record(&answers);
                for &(new, old) in pairs {
                    let probability = answers.get(&replaces_key(new, old));
                    judgement.replacements.push(Replacement {
                        later: bench.utterance(&self.search, new).id.clone(),
                        earlier: bench.utterance(&self.search, old).id.clone(),
                        probability,
                        accepted: probability.is_some_and(|p| p >= profile.min_replaces)
                            && bench.seats[new].decision() >= profile.min_decision
                            && bench.seats[new].settles() >= MIN_SUCCESSOR_SETTLES
                            && bench.utterance(&self.search, new).standing == Standing::Own
                            && same_speaker(
                                bench.utterance(&self.search, new),
                                bench.utterance(&self.search, old),
                            ),
                    });
                }
                self.searched.later_compared = pairs
                    .iter()
                    .map(|(new, _)| new)
                    .collect::<BTreeSet<_>>()
                    .len();
                later_searched
            }
            Err(error) => {
                self.note(
                    "currentness_not_checked",
                    format!("the judge could not compare later utterances ({error})"),
                );
                judgement.failure = Some(error.to_string());
                false
            }
        };
        let accepted: Vec<_> = pairs
            .iter()
            .zip(&judgement.replacements)
            .filter(|(_, replacement)| replacement.accepted)
            .map(|(&pair, _)| pair)
            .collect();
        let successors = successors(&finalists, &accepted, |seat| {
            bench.utterance(&self.search, seat).said_at
        });
        let mut settled: BTreeSet<_> = finalists.iter().copied().collect();
        settled.extend(successors.values().copied());
        settled.extend(successors.keys().copied());
        // The best supported one leads. A later one that changed it would have
        // replaced it above.
        let mut settled: Vec<_> = settled.into_iter().collect();
        settled.sort_by(|&a, &b| {
            let replaced = |seat| successors.contains_key(&seat);
            (replaced(a).cmp(&replaced(b)))
                .then_with(|| {
                    let support = |seat: usize| bench.seats[seat].support();
                    support(b).total_cmp(&support(a))
                })
                .then_with(|| {
                    let said_at = |seat| bench.utterance(&self.search, seat).said_at;
                    said_at(b).cmp(&said_at(a))
                })
        });
        let answers: Vec<_> = settled
            .into_iter()
            .map(|seat| {
                let replaced_by = successors
                    .get(&seat)
                    .map(|&next| bench.utterance(&self.search, next).id.clone());
                let quote = self.quote(bench.seats[seat].found.index);
                Settled {
                    state: if replaced_by.is_some() {
                        State::Replaced
                    } else if checked && quote.said_at.is_some() {
                        State::InForce
                    } else {
                        State::CurrentnessNotChecked
                    },
                    kind: if bench.seats[seat].instruction.unwrap_or(0.0) >= profile.min_instruction
                    {
                        "instruction"
                    } else {
                        "decision"
                    },
                    replaced_by,
                    quote,
                }
            })
            .collect();
        self.note_quoted_sources(&answers);
        judgement.candidates = bench.scores(&self.search);
        let message = match answers[0].state {
            State::InForce => "Settled, in force as far as the searched sources show.",
            _ => "Settled. Whether something later replaced it was not checked.",
        };
        self.finish(Answerability {
            status: Status::Answered,
            cause: None,
            message: message.into(),
            answers,
            said: Vec::new(),
            searched: Searched::default(),
            caveats: Vec::new(),
            judgement: Some(judgement),
            timings_ms: Timings::default(),
        })
    }

    fn note_quoted_sources(&mut self, answers: &[Settled]) {
        let mut changed = 0;
        let mut missing = 0;
        let mut timeless = 0;
        let mut unscoped = 0;
        for answer in answers {
            let Some(utterance) = self
                .search
                .register
                .utterances
                .iter()
                .find(|utterance| utterance.id == answer.quote.id)
            else {
                continue;
            };
            match self.search.register.source(utterance).state(&self.home) {
                SourceState::Unchanged => {}
                SourceState::Changed => changed += 1,
                SourceState::Missing => missing += 1,
            }
            timeless += usize::from(utterance.said_at.is_none());
            unscoped += usize::from(self.search.scope_is_unknown(utterance));
        }
        for (count, code, text) in [
            (
                changed,
                "source_changed",
                "quoted source(s) changed after they were read",
            ),
            (
                missing,
                "source_missing",
                "quoted source(s) cannot be opened now, the quote comes from the index",
            ),
            (
                timeless,
                "time_unknown",
                "quote(s) have no proven time, so their order is unknown",
            ),
            (
                unscoped,
                "scope_unknown",
                "quote(s) do not say which project they belong to",
            ),
        ] {
            if count > 0 {
                self.note(code, format!("{count} {text}"));
            }
        }
    }
}

fn hidden_by_policy() -> Answerability {
    Answerability::unknown(
        Cause::HiddenByPolicy,
        "The sources that could answer are hidden by .aicxignore.",
    )
}

fn searched(search: &UtteranceSearch, request: &PublishedSearch) -> Searched {
    let mut lanes = vec!["words"];
    if search.dense_gap.is_none() {
        lanes.push("vectors");
    }
    Searched {
        projects: request.projects.iter().flatten().cloned().collect(),
        utterances: search.eligible,
        until: search.said_until,
        indexed_at: Some(search.register.indexed_at),
        lanes,
        reranked: 0,
        later_compared: 0,
    }
}

fn coverage_caveats(
    search: &UtteranceSearch,
    request: &PublishedSearch,
    index_current: bool,
) -> Vec<Caveat> {
    let coverage = &search.register.coverage;
    let mut caveats = Vec::new();
    let mut note = |code, message| caveats.push(Caveat { code, message });
    if !index_current {
        note(
            "index_not_current",
            format!(
                "the index may lack the newest sessions, it was built {}",
                stamp(search.register.indexed_at)
            ),
        );
    }
    let unread = coverage.unread_sessions_unscoped
        + coverage
            .unread_sessions
            .iter()
            .filter(|(project, _)| request.covers_project(project))
            .map(|(_, count)| count)
            .sum::<usize>();
    if unread > 0 || !coverage.unread_count_known {
        note(
            "unread_sessions",
            format!(
                "{}{unread} session(s) were not read completely",
                if coverage.unread_count_known {
                    ""
                } else {
                    "at least "
                }
            ),
        );
    }
    for (count, code, text) in [
        (
            coverage.unreadable_messages,
            "unreadable_messages",
            "message(s) could not be separated from quoted text",
        ),
        (
            coverage.hidden_sessions.values().sum(),
            "hidden_sessions",
            "session(s) are hidden by .aicxignore, in whole or in part",
        ),
        (
            coverage.omitted_utterances,
            "omitted_utterances",
            "utterance(s) did not fit the register, doubtful and old ones first",
        ),
        (
            coverage.left_out.values().sum(),
            "not_a_persons_words",
            "part(s) of user messages were left out as written by programs or pasted",
        ),
    ] {
        if count > 0 {
            note(code, format!("{count} {text}"));
        }
    }
    if let Some(gap) = search.dense_gap {
        note(
            "words_only",
            format!(
                "only words were compared ({gap}), a paraphrase or another language can be missed"
            ),
        );
    }
    caveats
}

/// Two verified and different people do not overrule each other here. Until a
/// source verifies names, every operator utterance has the same author class.
fn same_speaker(new: &Utterance, old: &Utterance) -> bool {
    match (&new.verified_person, &old.verified_person) {
        (Some(new), Some(old)) => new == old,
        _ => true,
    }
}

/// Follow accepted replacements to the utterance that stands last. Several
/// later changes of one decision replace each other in the order they came.
fn successors(
    finalists: &[usize],
    accepted: &[(usize, usize)],
    said_at: impl Fn(usize) -> Option<DateTime<Utc>>,
) -> BTreeMap<usize, usize> {
    let mut next = BTreeMap::new();
    for &old in finalists {
        let mut later: Vec<_> = accepted
            .iter()
            .filter(|(_, earlier)| *earlier == old)
            .map(|(new, _)| *new)
            .collect();
        later.sort_by_key(|&seat| said_at(seat));
        if let Some(&last) = later.last() {
            next.insert(old, last);
            for seat in later {
                if seat != last && !finalists.contains(&seat) && said_at(seat) < said_at(last) {
                    next.insert(seat, last);
                }
            }
        }
    }
    next
}

fn seat_name(seat: usize) -> String {
    // Padded, so that sorted questions keep the order of the utterances. Chat
    // models mixed up neighboring ids otherwise.
    format!("u{:03}", seat + 1)
}

fn settles_key(seat: usize) -> String {
    format!("{}_settles", seat_name(seat))
}

fn decision_key(seat: usize) -> String {
    format!("{}_decision", seat_name(seat))
}

fn instruction_key(seat: usize) -> String {
    format!("{}_instruction", seat_name(seat))
}

fn replaces_key(new: usize, old: usize) -> String {
    format!("{}_replaces_{}", seat_name(new), seat_name(old))
}

/// The question as it stands next to an id, unless it is too long to repeat.
fn asked(question: &str) -> String {
    if question.len() <= MAX_REPEATED_QUESTION {
        format!("the question {question:?}")
    } else {
        "the question in state".into()
    }
}

/// Two firm sentences often concern different things. Whether the later one
/// replaces the earlier one depends on what was asked.
fn replaces_question(new: &str, old: &str, question: &str) -> String {
    let asked = asked(question);
    format!(
        "{new} was said after {old}. Would {new} give another answer to {asked} than {old}? Answer no when {new} repeats or completes {old}, or does not answer the question."
    )
}

/// The subject comes first and the question is repeated next to every id. A
/// judge otherwise accepts any firm statement, whatever it is about.
fn settles_question(name: &str, question: &str) -> String {
    let asked = asked(question);
    format!(
        "Is {name} about the same subject as {asked}, and does it say what was chosen there? Read its text together with its before field. Answer no when it is about any other subject, however firm it sounds. Answer no when it only mentions the subject, asks, weighs options, proposes or reports."
    )
}

fn decision_question(name: &str) -> String {
    format!(
        "The speaker directs this work. Does the text of {name} itself state a choice, a rule, a ban, an approval or an order, also when it is worded as a wish of the speaker? The before field was said by somebody else. Answer no for an open question, for options that are still being weighed and for a report of what somebody did."
    )
}

struct Seat {
    found: Found,
    settles: Option<f64>,
    decision: Option<f64>,
    instruction: Option<f64>,
}

impl Seat {
    // An absent answer is an improbable one, never a favorable one.
    fn settles(&self) -> f64 {
        self.settles.unwrap_or(0.0)
    }

    fn decision(&self) -> f64 {
        self.decision.unwrap_or(0.0)
    }

    fn support(&self) -> f64 {
        self.settles() * self.decision()
    }
}

/// The utterances in front of the judge, under ids that mean nothing outside
/// this question.
struct Bench {
    seats: Vec<Seat>,
    budget: usize,
}

impl Bench {
    fn new(budget: usize) -> Self {
        Self {
            seats: Vec::new(),
            budget,
        }
    }

    fn refill(&mut self, budget: usize) {
        self.budget = budget;
    }

    fn seat_of(&self, index: usize) -> Option<usize> {
        self.seats.iter().position(|seat| seat.found.index == index)
    }

    fn utterance<'a>(&self, search: &'a UtteranceSearch, seat: usize) -> &'a Utterance {
        search.utterance(self.seats[seat].found.index)
    }

    fn spend(&mut self, search: &UtteranceSearch, seat: usize) {
        let size = rendered(&seat_name(seat), self.utterance(search, seat))
            .to_string()
            .len();
        self.budget = self.budget.saturating_sub(size);
    }

    fn admit(&mut self, search: &UtteranceSearch, found: Found) -> Option<usize> {
        let seat = self.seats.len();
        let size = rendered(&seat_name(seat), search.utterance(found.index))
            .to_string()
            .len();
        if size > self.budget {
            return None;
        }
        self.budget -= size;
        self.seats.push(Seat {
            found,
            settles: None,
            decision: None,
            instruction: None,
        });
        Some(seat)
    }

    fn state(&self, search: &UtteranceSearch, question: &str, seats: &[usize]) -> Value {
        let utterances: Vec<_> = seats
            .iter()
            .map(|&seat| rendered(&seat_name(seat), self.utterance(search, seat)))
            .collect();
        json!({"question": question, "utterances": utterances})
    }

    fn record(&mut self, answers: &Answers) {
        for (index, seat) in self.seats.iter_mut().enumerate() {
            seat.settles = seat.settles.or(answers.get(&settles_key(index)));
            seat.decision = seat.decision.or(answers.get(&decision_key(index)));
            seat.instruction = seat.instruction.or(answers.get(&instruction_key(index)));
        }
    }

    /// The best supported utterances, and always the latest of them.
    fn finalists(&self, search: &UtteranceSearch, profile: &GateProfile) -> Vec<usize> {
        let mut settled: Vec<_> = (0..self.seats.len())
            .filter(|&seat| {
                self.seats[seat].settles() >= profile.min_settles
                    && self.seats[seat].decision() >= profile.min_decision
                    && self.utterance(search, seat).standing == Standing::Own
            })
            .collect();
        let latest = settled
            .iter()
            .copied()
            .max_by_key(|&seat| self.utterance(search, seat).said_at);
        settled.sort_by(|&a, &b| {
            let support = |seat: usize| self.seats[seat].support();
            support(b).total_cmp(&support(a)).then(a.cmp(&b))
        });
        settled.truncate(MAX_FINALISTS);
        if let Some(latest) = latest.filter(|latest| !settled.contains(latest)) {
            settled.pop();
            settled.push(latest);
        }
        settled
    }

    /// Only strictly later utterances may replace anything.
    fn pairs(
        &self,
        search: &UtteranceSearch,
        finalists: &[usize],
        later: &[usize],
    ) -> Vec<(usize, usize)> {
        let mut pairs = Vec::new();
        for &new in finalists.iter().chain(later) {
            for &old in finalists {
                let (new_at, old_at) = (
                    self.utterance(search, new).said_at,
                    self.utterance(search, old).said_at,
                );
                if old_at.is_some() && new_at > old_at && !pairs.contains(&(new, old)) {
                    pairs.push((new, old));
                }
            }
        }
        pairs
    }

    fn scores(&self, search: &UtteranceSearch) -> Vec<Scored> {
        self.seats
            .iter()
            .map(|seat| {
                let utterance = search.utterance(seat.found.index);
                Scored {
                    id: utterance.id.clone(),
                    text: utterance.text.clone(),
                    said_at: utterance.said_at,
                    lexical_rank: seat.found.lexical_rank,
                    dense_rank: seat.found.dense_rank,
                    settles: seat.settles,
                    decision: seat.decision,
                    instruction: seat.instruction,
                }
            })
            .collect()
    }
}

/// One utterance as the judge sees it. Redacted again on the way out, like
/// every other text that can leave the process.
fn rendered(name: &str, utterance: &Utterance) -> Value {
    let mut value = json!({
        "id": name,
        "time": utterance.said_at.map(stamp),
        "speaker": "human operator",
        "medium": if utterance.spoken { "spoken" } else { "typed" },
        "project": if utterance.projects.is_empty() {
            "unknown".to_owned()
        } else {
            utterance.projects.join(", ")
        },
        "text": crate::redact::redact_secrets(&utterance.text),
    });
    if let Some(context) = &utterance.context {
        // The judge never reads quoted or pasted text. It could take a rule in
        // there for the choice of the person who only reacted to it.
        value["before"] = json!({
            "speaker": context.speaker,
            "text": match context.speaker {
                ContextSpeaker::Quoted => "(quoted text left out)".into(),
                _ => crate::redact::redact_secrets(&context.text),
            },
        });
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utterance_register::Standing;

    fn reply_after(speaker: ContextSpeaker) -> Utterance {
        Utterance {
            id: "utterance:1".into(),
            text: "interesting, what do you think?".into(),
            said_at: None,
            projects: Vec::new(),
            spoken: false,
            author_basis: AuthorBasis::ProviderFrame,
            verified_person: None,
            transport: UtteranceTransport::NativeMessage,
            source_span: (1, 1),
            extract_range: 0..31,
            source: 0,
            context: Some(Context {
                speaker,
                text: "Every service must talk gRPC.".into(),
                extract_range: 0..29,
            }),
            phrase_hint: false,
            copies: 1,
            standing: Standing::Own,
            message: 0,
            places: Vec::new(),
            vector_row: 0,
        }
    }

    #[test]
    fn the_judge_reads_what_an_assistant_said_and_never_a_paste() {
        let after = |speaker| rendered("u001", &reply_after(speaker)).to_string();
        assert!(after(ContextSpeaker::Assistant).contains("gRPC"));
        let pasted = after(ContextSpeaker::Quoted);
        assert!(!pasted.contains("gRPC"), "{pasted}");
        assert!(pasted.contains("quoted text left out"), "{pasted}");
    }

    #[test]
    fn sorted_questions_keep_the_order_of_the_utterances() {
        let names: Vec<_> = (0..MAX_CANDIDATES + MAX_LATER).map(settles_key).collect();
        assert!(names.is_sorted());
    }

    #[test]
    fn the_reranker_outweighs_the_search_order_without_erasing_it() {
        // Best of the reranker, best of the search, then the rest.
        assert_eq!(joined_order(&[0.2, 0.1, 0.9], 3), [2, 0, 1]);
        // Candidates that did not fit the request keep their order.
        assert_eq!(joined_order(&[0.1, 0.9], 4), [1, 0, 2, 3]);
        assert_eq!(joined_order(&[], 3), [0, 1, 2]);
    }
}
