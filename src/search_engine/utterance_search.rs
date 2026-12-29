//! Retrieval over single operator utterances, beside the session pool.
//!
//! Words and vectors rank the same rows and are fused by reciprocal rank. An
//! unknown project lowers the rank of a project-scoped question and is never a
//! reason to hide what was said.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use aicx_retrieve::{DenseIndex, FilterSet, MmapDenseAdapter, RRF_K_DEFAULT};
use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};

use super::{PublishedSearch, candidate_scope_matches, search_project_matches};
use crate::sanitize::fold_diacritics;
use crate::source_index::SearchCoverageGeneration;
use crate::utterance_register::{
    Place, Standing, Utterance, UtteranceRegister, UtteranceSource as Session,
};
use crate::visibility::VisibilityPolicy;

/// Rows each lane contributes to the fusion.
const LANE_DEPTH: usize = 400;
/// Vector rows read before scope filters remove some of them.
const DENSE_SCAN_DEPTH: usize = 4000;
/// Several transcripts of one take, or a text and its edited copy, share this
/// many of their words. Shorter texts share words by chance.
const NEAR_COPY_SHARE: f64 = 0.8;
const NEAR_COPY_WORDS: usize = 6;
const UNKNOWN_SCOPE_FACTOR: f64 = 0.7;
const DOUBTFUL_FACTOR: f64 = 0.5;
const PHRASE_HINT_FACTOR: f64 = 1.05;
const CONTEXT_WEIGHT: f64 = 0.4;
const INFLECTED_WEIGHT: f64 = 0.8;

/// The served generation, kept alive until the answer has quoted from it.
#[derive(Default)]
pub struct UtteranceSource {
    pub(super) generation: Option<SearchCoverageGeneration>,
    pub(super) current: bool,
    pub(super) query_embedding: Option<Vec<f32>>,
    pub(super) dense_failure: Option<&'static str>,
}

impl UtteranceSource {
    pub(crate) fn is_current(&self) -> bool {
        self.current
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Found {
    /// Position in the register.
    pub(crate) index: usize,
    pub(crate) lexical_rank: Option<usize>,
    pub(crate) dense_rank: Option<usize>,
}

#[derive(Default)]
pub(crate) struct Shortlist {
    pub(crate) found: Vec<Found>,
    /// Matches removed because `.aicxignore` hides their source today.
    pub(crate) hidden: usize,
}

pub(crate) struct UtteranceSearch {
    pub(crate) register: UtteranceRegister,
    request: PublishedSearch,
    visibility: VisibilityPolicy,
    vectors: Option<MmapDenseAdapter>,
    query_embedding: Option<Vec<f32>>,
    /// Why meaning could not be compared, when it could not.
    pub(crate) dense_gap: Option<&'static str>,
    words: WordIndex,
    /// Utterances inside the requested filters, unknown scope included.
    pub(crate) eligible: usize,
    /// Those that are proven to belong to the requested projects.
    pub(crate) in_scope: usize,
    pub(crate) said_until: Option<DateTime<Utc>>,
    _lease: SearchCoverageGeneration,
}

impl UtteranceSearch {
    /// `Ok(None)` means that this generation carries no register.
    pub(crate) fn open(request: PublishedSearch, source: UtteranceSource) -> Result<Option<Self>> {
        let Some(generation) = source.generation else {
            return Ok(None);
        };
        let directory: PathBuf = generation.directory().to_path_buf();
        let Some(register) = UtteranceRegister::load(&directory)? else {
            return Ok(None);
        };
        let visibility = VisibilityPolicy::load_for_home(&request.home)?;
        let vectors = register.open_vectors(&directory);
        let dense_gap = match (&vectors, &source.query_embedding) {
            (Err(_), _) => Some("utterance vectors could not be read"),
            (Ok(None), _) => Some("no utterance vectors, run `aicx index --semantic`"),
            (Ok(Some(_)), None) => Some(
                source
                    .dense_failure
                    .unwrap_or("semantic search was not used"),
            ),
            (Ok(Some(_)), Some(_)) => None,
        };
        let words = WordIndex::build(&register.utterances);
        let mut search = Self {
            words,
            vectors: vectors.ok().flatten(),
            query_embedding: source.query_embedding,
            dense_gap,
            visibility,
            eligible: 0,
            in_scope: 0,
            said_until: None,
            register,
            request,
            _lease: generation,
        };
        for utterance in &search.register.utterances {
            if let Some(factor) = search.scope_factor(utterance, false) {
                search.eligible += 1;
                search.in_scope += usize::from(factor == 1.0);
                search.said_until = search.said_until.max(utterance.said_at);
            }
        }
        Ok(Some(search))
    }

    pub(crate) fn utterance(&self, index: usize) -> &Utterance {
        &self.register.utterances[index]
    }

    /// Other places of the same words, without those hidden today.
    pub(crate) fn places<'a>(
        &'a self,
        utterance: &'a Utterance,
    ) -> impl Iterator<Item = (&'a Place, &'a Session)> {
        utterance
            .places
            .iter()
            .map(|place| (place, self.register.place_source(place)))
            .filter(|(_, source)| !source.is_hidden(&self.visibility))
    }

    /// `None` leaves the utterance out. A search for later changes keeps the
    /// project and drops the date and agent filters: a decision can be
    /// reversed next month, in another tool.
    fn scope_factor(&self, utterance: &Utterance, later_changes: bool) -> Option<f64> {
        if !later_changes {
            let fits = |source: &Session, said_at: Option<DateTime<Utc>>| {
                let date = said_at.map(|at| at.date_naive().to_string());
                candidate_scope_matches(
                    Some(&source.agent),
                    date.as_deref(),
                    None,
                    &self.request.filters,
                )
            };
            if !fits(self.register.source(utterance), utterance.said_at)
                && !self
                    .places(utterance)
                    .any(|(place, source)| fits(source, place.said_at))
            {
                return None;
            }
        }
        let scopes = &self.request.projects;
        if scopes.is_empty() || scopes.iter().any(Option::is_none) {
            return Some(1.0);
        }
        if utterance.projects.is_empty() {
            return Some(UNKNOWN_SCOPE_FACTOR);
        }
        utterance
            .projects
            .iter()
            .any(|project| {
                scopes
                    .iter()
                    .flatten()
                    .any(|scope| search_project_matches(project, scope))
            })
            .then_some(1.0)
    }

    /// The policy withholds sessions of the requested projects, and nothing
    /// proven to come from those projects is left to read.
    pub(crate) fn scope_is_hidden(&self) -> bool {
        self.in_scope == 0
            && self
                .register
                .coverage
                .hidden_sessions
                .keys()
                .any(|project| self.request.covers_project(project))
    }

    pub(crate) fn scope_is_unknown(&self, utterance: &Utterance) -> bool {
        self.scope_factor(utterance, true)
            .is_some_and(|factor| factor < 1.0)
    }

    pub(crate) fn matching(&self, question: &str, limit: usize) -> Result<Shortlist> {
        let terms = topic_terms(question);
        let factors: Vec<_> = self
            .register
            .utterances
            .iter()
            .map(|utterance| self.scope_factor(utterance, false))
            .collect();
        let lexical = if terms.is_empty() {
            // "What did we decide lately?" names no subject. The latest
            // words are then the best guess.
            (0..factors.len())
                .rev()
                .filter(|&index| factors[index].is_some())
                .take(LANE_DEPTH)
                .collect()
        } else {
            self.words.rank(&terms, &factors)
        };
        let dense = self.nearest(self.query_embedding.as_deref(), &factors)?;
        Ok(self.fuse(&lexical, &dense, &factors, limit))
    }

    /// Utterances on the subject of `seeds` that were said after the first of
    /// them. The question itself no longer matters here: a reversal repeats
    /// the words of the decision, not the words of the question.
    pub(crate) fn later_than(&self, seeds: &[usize], limit: usize) -> Result<Shortlist> {
        let Some(first) = seeds
            .iter()
            .filter_map(|&index| self.utterance(index).said_at)
            .min()
        else {
            return Ok(Shortlist::default());
        };
        let seeded: HashSet<_> = seeds.iter().copied().collect();
        let factors: Vec<_> = self
            .register
            .utterances
            .iter()
            .enumerate()
            .map(|(index, utterance)| {
                (utterance.said_at.is_some_and(|at| at > first) && !seeded.contains(&index))
                    .then(|| self.scope_factor(utterance, true))
                    .flatten()
            })
            .collect();
        let mut best: HashMap<usize, Found> = HashMap::new();
        let mut hidden = 0;
        for &seed in seeds {
            let utterance = self.utterance(seed);
            let mut terms = topic_terms(&utterance.text);
            if terms.len() < 3
                && let Some(context) = &utterance.context
            {
                terms.extend(topic_terms(&context.text));
            }
            let lexical = self.words.rank(&terms, &factors);
            let vector = self
                .vectors
                .as_ref()
                .map(|vectors| vectors.vector(utterance.vector_row as usize))
                .transpose()?;
            let dense = self.nearest(vector.as_deref(), &factors)?;
            let list = self.fuse(&lexical, &dense, &factors, limit);
            hidden = hidden.max(list.hidden);
            for found in list.found {
                best.entry(found.index).or_insert(found);
            }
        }
        let mut found: Vec<_> = best.into_values().collect();
        found.sort_by(|a, b| {
            let rank = |found: &Found| {
                found
                    .lexical_rank
                    .unwrap_or(usize::MAX)
                    .min(found.dense_rank.unwrap_or(usize::MAX))
            };
            rank(a).cmp(&rank(b)).then(b.index.cmp(&a.index))
        });
        found.truncate(limit);
        Ok(Shortlist { found, hidden })
    }

    fn nearest(&self, vector: Option<&[f32]>, factors: &[Option<f64>]) -> Result<Vec<usize>> {
        let (Some(vectors), Some(vector)) = (&self.vectors, vector) else {
            return Ok(Vec::new());
        };
        let mut by_row: HashMap<u32, Vec<usize>> = HashMap::new();
        for (index, utterance) in self.register.utterances.iter().enumerate() {
            if factors[index].is_some() {
                by_row.entry(utterance.vector_row).or_default().push(index);
            }
        }
        let mut ranked = Vec::new();
        for hit in vectors.query(vector, DENSE_SCAN_DEPTH, &FilterSet::default())? {
            let row: u32 = hit
                .chunk_id
                .parse()
                .context("invalid utterance vector row")?;
            // Equal inputs are equally near. The latest one speaks first.
            if let Some(indices) = by_row.get(&row) {
                ranked.extend(indices.iter().rev());
            }
            if ranked.len() >= LANE_DEPTH {
                break;
            }
        }
        ranked.truncate(LANE_DEPTH);
        Ok(ranked)
    }

    fn fuse(
        &self,
        lexical: &[usize],
        dense: &[usize],
        factors: &[Option<f64>],
        limit: usize,
    ) -> Shortlist {
        let mut merged: HashMap<usize, (f64, Found)> = HashMap::new();
        for (lane, ranked) in [lexical, dense].into_iter().enumerate() {
            let ranked = spread(
                &self.register.utterances,
                &self.words,
                ranked.to_vec(),
                |index| index,
            );
            for (rank, &index) in ranked.iter().enumerate() {
                let (score, found) = merged.entry(index).or_insert((
                    0.0,
                    Found {
                        index,
                        lexical_rank: None,
                        dense_rank: None,
                    },
                ));
                *score += 1.0 / (f64::from(RRF_K_DEFAULT) + rank as f64 + 1.0);
                if lane == 0 {
                    found.lexical_rank = Some(rank + 1);
                } else {
                    found.dense_rank = Some(rank + 1);
                }
            }
        }
        let mut ranked: Vec<_> = merged
            .into_values()
            .map(|(score, found)| {
                let hint = if self.utterance(found.index).phrase_hint {
                    PHRASE_HINT_FACTOR
                } else {
                    1.0
                };
                let standing = if self.utterance(found.index).standing == Standing::Doubtful {
                    DOUBTFUL_FACTOR
                } else {
                    1.0
                };
                (
                    score * factors[found.index].unwrap_or(0.0) * hint * standing,
                    found,
                )
            })
            .collect();
        ranked.sort_by(|(a, left), (b, right)| {
            b.total_cmp(a).then_with(|| right.index.cmp(&left.index))
        });
        let ranked = spread(
            &self.register.utterances,
            &self.words,
            ranked.into_iter().map(|(_, found)| found).collect(),
            |found| found.index,
        );
        let mut list = Shortlist::default();
        for found in ranked {
            if list.found.len() == limit {
                break;
            }
            let source = self.register.source(self.utterance(found.index));
            if source.is_hidden(&self.visibility) {
                list.hidden += 1;
            } else {
                list.found.push(found);
            }
        }
        list
    }
}

/// Give every message and every wording one place before any of them gets a
/// second one. Nothing is dropped: two takes of one sentence can differ in the
/// word that matters.
fn spread<T: Copy>(
    utterances: &[Utterance],
    words: &WordIndex,
    ranked: Vec<T>,
    row: impl Fn(T) -> usize,
) -> Vec<T> {
    let mut messages = HashSet::new();
    let mut wordings: Vec<Vec<u32>> = Vec::new();
    let (mut first, second): (Vec<_>, Vec<_>) = ranked.into_iter().partition(|&found| {
        let index = row(found);
        let message = utterances[index].message;
        let wording = words.wording(index);
        if messages.contains(&message) || wordings.iter().any(|other| repeats(other, &wording)) {
            return false;
        }
        messages.insert(message);
        wordings.push(wording);
        true
    });
    first.extend(second);
    first
}

/// Whether the longer text repeats nearly all words of the shorter one. Both
/// lists are sorted and hold every word once.
fn repeats(left: &[u32], right: &[u32]) -> bool {
    let (short, long) = if left.len() < right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let needed = (NEAR_COPY_SHARE * short.len() as f64).ceil() as usize;
    short.len() >= NEAR_COPY_WORDS
        && short
            .iter()
            .filter(|word| long.binary_search(word).is_ok())
            .count()
            >= needed
}

/// Word counts of every utterance and its context, built once per question.
struct WordIndex {
    vocabulary: HashMap<String, u32>,
    /// Own words first, then the words of the context.
    documents: Vec<(Vec<u32>, usize)>,
    mean_length: f64,
}

impl WordIndex {
    fn build(utterances: &[Utterance]) -> Self {
        let mut vocabulary = HashMap::new();
        let mut total = 0;
        let mut intern = |text: &str, out: &mut Vec<u32>| {
            let folded = fold_diacritics(text);
            for word in split_words(&folded) {
                let next = vocabulary.len() as u32;
                let id = match vocabulary.get(word) {
                    Some(&id) => id,
                    None => {
                        vocabulary.insert(word.to_owned(), next);
                        next
                    }
                };
                out.push(id);
            }
        };
        let documents: Vec<_> = utterances
            .iter()
            .map(|utterance| {
                let mut words = Vec::new();
                intern(&utterance.text, &mut words);
                let own = words.len();
                if let Some(context) = &utterance.context {
                    intern(&context.text, &mut words);
                }
                total += own;
                (words, own)
            })
            .collect();
        Self {
            mean_length: (total as f64 / documents.len().max(1) as f64).max(1.0),
            vocabulary,
            documents,
        }
    }

    /// The different words of an utterance without its context, sorted.
    fn wording(&self, index: usize) -> Vec<u32> {
        let (words, own) = &self.documents[index];
        let mut words = words[..*own].to_vec();
        words.sort_unstable();
        words.dedup();
        words
    }

    /// BM25 with short inflected endings folded into the queried word.
    fn rank(&self, terms: &[String], factors: &[Option<f64>]) -> Vec<usize> {
        let mut variants: HashMap<u32, Vec<(usize, f64)>> = HashMap::new();
        for (word, &id) in &self.vocabulary {
            for (term, queried) in terms.iter().enumerate() {
                let weight = if word == queried {
                    1.0
                } else if same_stem(word, queried) {
                    INFLECTED_WEIGHT
                } else {
                    continue;
                };
                variants.entry(id).or_default().push((term, weight));
            }
        }
        if variants.is_empty() {
            return Vec::new();
        }
        let mut containing = vec![0usize; terms.len()];
        let mut matches = Vec::new();
        for (index, (words, own)) in self.documents.iter().enumerate() {
            let mut counts = HashMap::new();
            for (position, id) in words.iter().enumerate() {
                for &(term, weight) in variants.get(id).into_iter().flatten() {
                    let field = if position < *own { 1.0 } else { CONTEXT_WEIGHT };
                    *counts.entry(term).or_insert(0.0) += weight * field;
                }
            }
            for &term in counts.keys() {
                containing[term] += 1;
            }
            if factors[index].is_some() && !counts.is_empty() {
                matches.push((index, counts, *own as f64));
            }
        }
        let documents = self.documents.len() as f64;
        let mut scored: Vec<_> = matches
            .into_iter()
            .map(|(index, counts, length)| {
                let norm = 1.2 * (0.5 + 0.5 * length / self.mean_length);
                let score: f64 = counts
                    .into_iter()
                    .map(|(term, count): (usize, f64)| {
                        let df = containing[term] as f64;
                        let idf = (1.0 + (documents - df + 0.5) / (df + 0.5)).ln();
                        idf * count * 2.2 / (count + norm)
                    })
                    .sum();
                (score, index)
            })
            .collect();
        scored.sort_by(|(a, left), (b, right)| b.total_cmp(a).then_with(|| right.cmp(left)));
        scored
            .into_iter()
            .take(LANE_DEPTH)
            .map(|(_, index)| index)
            .collect()
    }
}

fn split_words(folded: &str) -> impl Iterator<Item = &str> {
    folded
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// Compare whole words that differ only in a short ending, as Polish cases
/// and English plurals do.
fn same_stem(left: &str, right: &str) -> bool {
    let prefix = left
        .chars()
        .zip(right.chars())
        .take_while(|(a, b)| a == b)
        .count();
    let tails = left.chars().count().max(right.chars().count()) - prefix;
    (prefix >= 4 && tails <= 3) || (prefix == 3 && tails <= 1)
}

/// Words that shape a question in Polish or English and name no subject.
/// They are only left out of matching. They admit nothing.
const QUESTION_WORDS: &str = "a about after all an and any anything are as at be been before being but by can \
    could current currently decide decided decision decisions did do does either ever finally for from \
    had has have how i in into is it its last latest let me my now of on or our ours out rule rules \
    said say settle settled shall should so still tell than that the their them then there they this \
    to up us use was we were what when where whether which who whom whose why will with would you your \
    aby ale albo bo by byl byla bylo byly bylismy chodzi co czego czemu czy czym dla do dlaczego \
    decyzja decyzje decyzji gdzie i ich ile ja jak jaka jaki jakie jakiej jakies jest jestesmy juz kiedy kto \
    ktora ktore ktory ktorej ktorego ktorym lub ma mam mamy maja mial miala mialo mi mial mielismy moze my \
    na nad nam nami nas nasz nasza nasze nie niz o obecnie od ostatecznie ostatnio oraz po pod powiedz przed przez \
    przy sa sie sprawie stanelo ta tak takie tam te tego tej temat temacie ten teraz to tu tym u ustalone ustalenia \
    ustalilismy ustalono w we wam was wiec wlasnie z za ze zdecydowac zdecydowalismy zdecydowano zeby";

fn topic_terms(text: &str) -> Vec<String> {
    let folded = fold_diacritics(text);
    let mut seen = HashSet::new();
    split_words(&folded)
        .filter(|word| {
            (word.len() > 1 || word.bytes().all(|byte| byte.is_ascii_digit()))
                && !QUESTION_WORDS
                    .split_ascii_whitespace()
                    .any(|stop| stop == *word)
                && seen.insert(*word)
        })
        .map(str::to_owned)
        .take(48)
        .collect()
}

/// Models of the Qwen3 family are trained to embed a query behind a short task
/// description, and stored texts without one. In this form a question meets an
/// answer that repeats none of its words, also in another language.
pub(crate) fn question_input(model: &str, query: &str, redacted: &str) -> Option<String> {
    (model.to_ascii_lowercase().contains("qwen3-embedding") && asks_a_question(query)).then(|| {
        format!(
            "Instruct: Given a question about what was decided, retrieve what a person said that answers it\nQuery:{redacted}"
        )
    })
}

/// Whether the words ask for an answer at all. A bare keyword query keeps
/// browsing sessions. The wording of the question never selects an answer.
pub(crate) fn asks_a_question(query: &str) -> bool {
    let folded = fold_diacritics(query);
    let words: Vec<_> = split_words(&folded).collect();
    let about_decisions = |word: &&str| {
        [
            "decid", "decision", "decyzj", "zdecyd", "ustalil", "ustalen", "postanow", "agreed",
        ]
        .iter()
        .any(|stem| word.starts_with(stem))
            || matches!(
                *word,
                "ustalono" | "policy" | "rule" | "rules" | "settle" | "settled"
            )
    };
    let opens = |word: &str| {
        matches!(
            word,
            "what"
                | "which"
                | "who"
                | "when"
                | "why"
                | "how"
                | "where"
                | "whether"
                | "did"
                | "do"
                | "does"
                | "is"
                | "are"
                | "was"
                | "were"
                | "should"
                | "have"
                | "has"
                | "co"
                | "czy"
                | "czym"
                | "czego"
                | "kto"
                | "kiedy"
                | "dlaczego"
                | "czemu"
                | "gdzie"
                | "ile"
                | "jak"
        ) || word.starts_with("ktor")
            || (word.starts_with("jaki") || word.starts_with("jaka"))
    };
    query.trim_end().ends_with('?')
        || words.iter().any(about_decisions)
        || (words.len() > 2
            && (opens(words[0])
                || (matches!(words[0], "na" | "w" | "do" | "o" | "z") && opens(words[1]))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inflected_words_meet_and_lookalikes_do_not() {
        for (a, b) in [
            ("faktura", "faktury"),
            ("baza", "bazy"),
            ("export", "exports"),
        ] {
            assert!(same_stem(a, b), "{a} {b}");
        }
        for (a, b) in [
            ("import", "importance"),
            ("test", "tekst"),
            ("port", "postgres"),
        ] {
            assert!(!same_stem(a, b), "{a} {b}");
        }
    }

    #[test]
    fn questions_are_recognized_in_both_languages() {
        for query in [
            "what did we decide about exports",
            "na czym stanęło z eksportem",
            "Postgres czy SQLite?",
            "which database are we using",
            "zdecydowaliśmy coś o fakturach",
        ] {
            assert!(asks_a_question(query), "{query}");
        }
        for query in [
            "Quartz",
            "checkpoint resume",
            "do zrobienia",
            "nightly export format",
        ] {
            assert!(!asks_a_question(query), "{query}");
        }
    }

    #[test]
    fn only_the_subject_of_a_question_is_matched() {
        assert_eq!(
            topic_terms("Co ustaliliśmy w sprawie nocnego eksportu?"),
            ["nocnego", "eksportu"]
        );
        assert!(topic_terms("what did we decide?").is_empty());
    }

    fn utterance(text: &str, message: u32, standing: Standing) -> Utterance {
        Utterance {
            id: format!("utterance:{message}"),
            text: text.into(),
            said_at: None,
            projects: Vec::new(),
            spoken: false,
            author_basis: crate::timeline::AuthorBasis::ProviderFrame,
            verified_person: None,
            transport: crate::timeline::UtteranceTransport::NativeMessage,
            source_span: (1, 1),
            extract_range: 0..text.len(),
            source: 0,
            context: None,
            phrase_hint: false,
            copies: 1,
            standing,
            message,
            places: Vec::new(),
            vector_row: 0,
        }
    }

    #[test]
    fn copies_and_second_pieces_wait_until_every_message_had_a_place() {
        let rows = [
            utterance(
                "move the import job behind a separate queue today",
                1,
                Standing::Own,
            ),
            utterance("and the second half of the same message", 1, Standing::Own),
            utterance(
                "ok move the import job behind a separate queue",
                2,
                Standing::Own,
            ),
            utterance("yes", 3, Standing::Own),
            utterance("yes", 4, Standing::Own),
        ];
        let words = WordIndex::build(&rows);
        assert_eq!(
            spread(&rows, &words, (0..5).collect(), |row| row),
            [0, 3, 4, 1, 2]
        );
    }

    #[test]
    fn only_a_question_for_a_model_that_knows_tasks_is_reworded() {
        let question = "what did we decide about exports";
        let input = question_input("Qwen/Qwen3-Embedding-8B", question, "what [REDACTED]").unwrap();
        assert!(input.starts_with("Instruct: ") && input.ends_with("Query:what [REDACTED]"));
        assert_eq!(question_input("bge-m3", question, question), None);
        assert_eq!(
            question_input("qwen3-embedding-8b", "Quartz", "Quartz"),
            None
        );
    }
}
