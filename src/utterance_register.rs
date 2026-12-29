//! What the human operator said, one row per utterance, derived from the same
//! extracts as the published index.
//!
//! Admission follows origin and structure, never wording. References (quotes,
//! pastes, code), messages a program is recorded to have sent, briefs of
//! scripted sessions and machine envelopes stay out and are counted. Text that
//! may or may not be a person's keeps a row of lower standing. An unknown
//! project is stored as unknown. Whether an utterance decided anything is
//! judged when somebody asks.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};

use aicx_retrieve::{ChunkRef, DenseChunkRef, Distance, Manifest, MmapDenseAdapter};
use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::parser::engine::sha256_hex;
use crate::sanitize::fold_diacritics;
use crate::source_index::{IndexedUtteranceView, SourceUtteranceProjection};
use crate::timeline::{AuthorBasis, UtteranceAuthor, UtteranceProvenance, UtteranceTransport};
use crate::utterance_classifier::{ClassificationBasis, UtteranceClass, is_commit_record};
use crate::visibility::VisibilityPolicy;

mod admission;

use admission::{Layout, count, refused_message};

pub(crate) const VERSION: &str = "utterance-register.v2";
pub(crate) const FILE: &str = "utterance-register.v1.json";
pub(crate) const VECTORS_FILE: &str = "utterance-vectors.v1.bin";
/// Written by earlier builds. Only generation cleanup still knows the name.
pub(crate) const RETIRED_FILE: &str = "decision-register.v1.json";

const MAX_ENTRIES: usize = 200_000;
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// A quote stays short enough to be one thought, and long enough for a
/// spoken sentence with its filler words.
const MAX_PASSAGE_BYTES: usize = 360;
const MAX_CONTEXT_BYTES: usize = 480;
/// How many turns back the text being answered may stand.
const MAX_CONTEXT_DISTANCE: usize = 8;
/// The operator's own earlier message explains the next one only while it is
/// fresh. A pending question of the assistant can wait for days.
const OWN_CONTEXT_MINUTES: i64 = 30;
/// Below this length an utterance usually leans on what came before it.
const SHORT_UTTERANCE_BYTES: usize = 80;
const STANDALONE_ITEM_BYTES: usize = 40;
/// People answer a copied line on the same line behind this arrow.
const REPLY_ARROW: &str = " <- ";
const VECTOR_CONTEXT_BYTES: usize = 240;
/// A voice note and its delivery into a session are recorded apart in time.
const COPY_WINDOW_SECONDS: i64 = 600;
const COPY_MIN_CHARS: usize = 40;
const MAX_PROJECTS: usize = 8;
/// Other places of one text that a row lists. `copies` counts them all.
const MAX_PLACES: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct UtteranceSource {
    pub(crate) agent: String,
    pub(crate) session_id: String,
    pub(crate) source_path: PathBuf,
    pub(crate) chunk_id: String,
    source_fingerprint: String,
    source_alias: PathBuf,
    extract_path: PathBuf,
    cwd: Option<String>,
    scope_paths: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceState {
    Unchanged,
    /// The file moved on after it was read. The quote is still what was read.
    Changed,
    Missing,
}

impl UtteranceSource {
    pub(crate) fn is_hidden(&self, visibility: &VisibilityPolicy) -> bool {
        visibility.is_session_hidden(self.cwd.as_deref(), self.source_alias.to_str())
            || visibility.is_source_path_hidden(&self.source_path)
            || visibility.is_store_path_hidden(&self.extract_path)
            || self
                .scope_paths
                .iter()
                .any(|path| visibility.is_cwd_hidden(Some(path)))
    }

    pub(crate) fn state(&self, home: &Path) -> SourceState {
        let user_home = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
        let allow = crate::source_path::SourceAllowlist::for_operator(&user_home, home);
        if allow.resolve_file(&self.source_alias).ok().as_ref() != Some(&self.source_path)
            || allow.open_file(&self.source_path).is_err()
        {
            return SourceState::Missing;
        }
        match crate::catalog::live_source_bundle_fingerprint(&self.source_path) {
            Some(live) if fingerprint(&live) == self.source_fingerprint => SourceState::Unchanged,
            _ => SourceState::Changed,
        }
    }
}

fn fingerprint(receipt: &crate::session_catalog::SourceFingerprint) -> String {
    let address = serde_json::to_vec(&(
        receipt.len,
        receipt.modified_unix_nanos,
        &receipt.physical_identity,
        &receipt.bundle_fingerprint,
    ))
    .expect("source fingerprint is serializable");
    sha256_hex(&address)
}

/// One session offered to the register, with everything a locator needs.
pub(crate) struct UtteranceDocument<'a> {
    pub(crate) chunk: &'a ChunkRef,
    pub(crate) catalog: &'a crate::catalog::CatalogEntry,
    pub(crate) resolved_source: PathBuf,
    pub(crate) fingerprint: &'a crate::session_catalog::SourceFingerprint,
    pub(crate) scope_paths: &'a [String],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ContextSpeaker {
    Assistant,
    Operator,
    /// Text the operator quoted or pasted directly above the answer.
    Quoted,
}

/// What stood immediately before the utterance. It helps to read the
/// utterance and is never part of the quote.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Context {
    pub(crate) speaker: ContextSpeaker,
    pub(crate) text: String,
    /// Bytes of the same extract the excerpt was taken from.
    pub(crate) extract_range: Range<usize>,
}

/// How well it is shown that a person put these words there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Standing {
    /// Part of a long structured text, a machine-like line or a message
    /// nobody is shown to have typed. It ranks lower and gives way first.
    Doubtful,
    Own,
}

/// Another occurrence of the same text.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Place {
    pub(crate) source: u32,
    pub(crate) said_at: Option<DateTime<Utc>>,
    pub(crate) source_span: (u64, u64),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Utterance {
    pub(crate) id: String,
    pub(crate) text: String,
    pub(crate) said_at: Option<DateTime<Utc>>,
    /// Every project a copy of this event proves. Empty means unknown.
    pub(crate) projects: Vec<String>,
    pub(crate) spoken: bool,
    pub(crate) author_basis: AuthorBasis,
    pub(crate) verified_person: Option<String>,
    pub(crate) transport: UtteranceTransport,
    pub(crate) source_span: (u64, u64),
    pub(crate) extract_range: Range<usize>,
    pub(crate) source: u32,
    pub(crate) context: Option<Context>,
    /// An explicit phrase was heard. It nudges ranking and decides nothing.
    pub(crate) phrase_hint: bool,
    pub(crate) copies: u32,
    pub(crate) standing: Standing,
    /// Pieces of one message share this number.
    pub(crate) message: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) places: Vec<Place>,
    /// Row of this utterance in the vector file. Equal inputs share one.
    pub(crate) vector_row: u32,
}

/// Why a passage on the user lane did not enter the register.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum LeftOut {
    SubagentSession,
    ProgramMessage,
    ScriptedBrief,
    /// The inside of a long structured text.
    Document,
    Envelope,
    StatusLine,
    Heading,
    TranscriptFrame,
}

/// Unread or withheld material that an honest answer has to mention.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct RegisterCoverage {
    /// Sessions that were not read, or read in part, per project.
    pub(crate) unread_sessions: BTreeMap<String, usize>,
    pub(crate) unread_sessions_unscoped: usize,
    /// False when the count above is only a lower bound.
    pub(crate) unread_count_known: bool,
    /// Sessions withheld whole or in part by `.aicxignore`, per project.
    /// Answers print the count only.
    pub(crate) hidden_sessions: BTreeMap<String, usize>,
    /// Operator messages whose quote boundaries were lost while reading.
    pub(crate) unreadable_messages: usize,
    /// Utterances left out to keep the register bounded, doubtful and old
    /// ones first.
    pub(crate) omitted_utterances: usize,
    /// Passages on the user lane that are not a person's words, by reason.
    #[serde(default)]
    pub(crate) left_out: BTreeMap<LeftOut, usize>,
    pub(crate) sessions: usize,
}

impl RegisterCoverage {
    pub(crate) fn unread(&mut self, project: Option<&str>) {
        match project.filter(|project| !project.is_empty() && *project != "_unknown") {
            Some(project) => {
                *self
                    .unread_sessions
                    .entry(project.to_ascii_lowercase())
                    .or_default() += 1;
            }
            None => self.unread_sessions_unscoped += 1,
        }
    }
}

/// Identity of the vector file that belongs to these rows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct VectorReceipt {
    model: String,
    url_hash: String,
    dim: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct UtteranceRegister {
    version: String,
    generation_id: String,
    lexical_commit: String,
    corpus: String,
    policy: (String, String),
    pub(crate) indexed_at: DateTime<Utc>,
    pub(crate) coverage: RegisterCoverage,
    /// Digest of the ordered vector inputs, known without any embedder.
    vector_key: String,
    vector_rows: usize,
    vectors: Option<VectorReceipt>,
    pub(crate) sources: Vec<UtteranceSource>,
    /// Oldest first. Rows without a proven time come before all others.
    pub(crate) utterances: Vec<Utterance>,
}

impl UtteranceRegister {
    pub(crate) fn load(generation: &Path) -> Result<Option<Self>> {
        let Some(register) = Self::read(generation)? else {
            return Ok(None);
        };
        let manifest = Manifest::read_from_path(&generation.join("manifest.json"))?;
        ensure!(
            register.generation_id == manifest.generation_id
                && register.lexical_commit == manifest.lexical_commit_id
                && register.corpus == manifest.source_hash_blake3,
            "utterance register belongs to another generation"
        );
        Ok(Some(register))
    }

    fn read(generation: &Path) -> Result<Option<Self>> {
        let path = generation.join(FILE);
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(metadata) => ensure!(metadata.is_file(), "invalid utterance register path"),
        }
        let mut bytes = Vec::new();
        crate::source_path::open_under_aicx_home(generation, &path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE_BYTES,
            "utterance register exceeds its read bound"
        );
        let (checksum, payload) = bytes
            .split_at_checked(65)
            .context("truncated utterance register")?;
        ensure!(
            checksum[64] == b'\n' && checksum[..64] == *blake3::hash(payload).to_hex().as_bytes(),
            "utterance register checksum mismatch"
        );
        let register: Self =
            serde_json::from_slice(payload).context("decode utterance register")?;
        ensure!(
            register.version == VERSION
                && register.utterances.iter().all(|utterance| {
                    (utterance.source as usize) < register.sources.len()
                        && utterance
                            .places
                            .iter()
                            .all(|place| (place.source as usize) < register.sources.len())
                        && (utterance.vector_row as usize) < register.vector_rows
                }),
            "unsupported or inconsistent utterance register"
        );
        Ok(Some(register))
    }

    /// The vector file, when this generation has one for exactly these rows.
    pub(crate) fn open_vectors(&self, generation: &Path) -> Result<Option<MmapDenseAdapter>> {
        let Some(receipt) = &self.vectors else {
            return Ok(None);
        };
        open_vectors(generation, receipt.dim, &self.vector_key).map(Some)
    }

    /// Utterances and the vectors a full semantic build needs for them.
    pub(crate) fn counts(&self) -> (usize, usize) {
        (self.utterances.len(), self.vector_rows)
    }

    pub(crate) fn matches_policy(&self, visibility: &VisibilityPolicy) -> bool {
        self.policy == policy(visibility)
    }

    pub(crate) fn place_source(&self, place: &Place) -> &UtteranceSource {
        &self.sources[place.source as usize]
    }

    pub(crate) fn source(&self, utterance: &Utterance) -> &UtteranceSource {
        &self.sources[utterance.source as usize]
    }
}

fn policy(visibility: &VisibilityPolicy) -> (String, String) {
    (
        visibility.repo_matcher().fingerprint(),
        visibility.store_matcher().fingerprint(),
    )
}

fn vector_binding(key: &str) -> [u8; 32] {
    *blake3::hash(key.as_bytes()).as_bytes()
}

fn open_vectors(generation: &Path, dim: usize, key: &str) -> Result<MmapDenseAdapter> {
    MmapDenseAdapter::open(
        generation.join(VECTORS_FILE),
        dim,
        Distance::Cosine,
        Some(vector_binding(key)),
    )
}

/// Vectors computed for this run, in row order.
pub(crate) struct RegisterVectors<'a> {
    pub(crate) fingerprint: &'a aicx_retrieve::EmbedderFingerprint,
    pub(crate) rows: Box<dyn ExactSizeIterator<Item = Result<Vec<f32>>> + 'a>,
}

/// The utterances of one build, before the generation that will carry them.
#[derive(Default)]
pub(crate) struct RegisterDraft {
    sources: Vec<UtteranceSource>,
    utterances: Vec<Utterance>,
    /// One text per vector, in row order.
    pub(crate) vector_inputs: Vec<String>,
    unreadable_messages: usize,
    omitted: usize,
    left_out: BTreeMap<LeftOut, usize>,
    messages: u32,
    sessions: usize,
}

impl RegisterDraft {
    pub(crate) fn collect<'a>(documents: impl IntoIterator<Item = UtteranceDocument<'a>>) -> Self {
        let mut draft = Self::default();
        let mut seen = Copies::default();
        for document in documents {
            draft.collect_session(document, &mut seen);
        }
        draft.settle();
        draft
    }

    pub(crate) fn len(&self) -> usize {
        self.utterances.len()
    }

    fn collect_session(&mut self, document: UtteranceDocument<'_>, seen: &mut Copies) {
        let UtteranceDocument {
            chunk,
            catalog,
            resolved_source,
            fingerprint: observed,
            scope_paths,
        } = document;
        // The "user" of a subagent session is the agent that started it.
        let subagent = chunk
            .metadata
            .get("session_kind")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind == "subagent" || kind.starts_with("subagent:"));
        let Some(projection) =
            SourceUtteranceProjection::from_extract(&chunk.metadata, &chunk.text)
        else {
            self.unreadable_messages += 1;
            return;
        };
        if !subagent {
            self.sessions += 1;
            self.unreadable_messages += projection.unlocated_frames;
        }
        let mut source = None;
        for (index, view) in projection.views.iter().enumerate() {
            if view.provenance.author != UtteranceAuthor::HumanOperator {
                continue;
            }
            if !subagent
                && view
                    .classifications
                    .iter()
                    .any(|span| span.basis == ClassificationBasis::ProjectionLoss)
            {
                self.unreadable_messages += 1;
            }
            let passages = own_passages(&chunk.text, view, &mut self.left_out);
            let refused = if subagent {
                Some(LeftOut::SubagentSession)
            } else {
                refused_message(&chunk.text, view, &passages)
            };
            if let Some(reason) = refused {
                count(&mut self.left_out, reason, passages.len());
                continue;
            }
            let message = self.messages;
            self.messages += 1;
            let mut previous: Option<Range<usize>> = None;
            for passage in passages {
                let context = passage_context(
                    &chunk.text,
                    projection.views.split_at(index),
                    &passage,
                    previous.clone(),
                );
                if !passage.item {
                    previous = Some(passage.range.clone());
                }
                let source = *source.get_or_insert_with(|| {
                    self.sources.push(UtteranceSource {
                        agent: catalog.agent.clone(),
                        session_id: catalog.session_id.clone(),
                        source_path: resolved_source.clone(),
                        chunk_id: chunk.id.clone(),
                        source_fingerprint: fingerprint(observed),
                        source_alias: PathBuf::from(&catalog.source_path),
                        extract_path: PathBuf::from(&chunk.source_path),
                        cwd: catalog.cwd.clone(),
                        scope_paths: scope_paths.to_vec(),
                    });
                    u32::try_from(self.sources.len() - 1).expect("source count fits u32")
                });
                let mut utterance = utterance(&chunk.text, view, passage, context, source);
                utterance.message = message;
                seen.admit(&mut self.utterances, utterance, &view.provenance);
            }
        }
    }

    /// Fix the order, apply the bound and give equal vector inputs one row.
    fn settle(&mut self) {
        self.utterances
            .sort_by(|a, b| (a.said_at, &a.id).cmp(&(b.said_at, &b.id)));
        self.fold_equal_texts();
        let excess = self.utterances.len().saturating_sub(MAX_ENTRIES);
        self.omitted = shed(&mut self.utterances, excess);
        self.assign_rows();
    }

    /// One row per text. The words were first said at the earliest place, and
    /// a later equal text is nearly always a paste or a replayed history. A
    /// short reply is equal only when it answers the same words.
    fn fold_equal_texts(&mut self) {
        let mut rows: HashMap<String, usize> = HashMap::new();
        let mut kept: Vec<Utterance> = Vec::with_capacity(self.utterances.len());
        for utterance in self.utterances.drain(..) {
            match rows.entry(normalized(&vector_input(&utterance))) {
                Entry::Vacant(row) => {
                    row.insert(kept.len());
                    kept.push(utterance);
                }
                Entry::Occupied(row) => fold(&mut kept[*row.get()], utterance),
            }
        }
        kept.sort_by(|a, b| (a.said_at, &a.id).cmp(&(b.said_at, &b.id)));
        self.utterances = kept;
    }

    fn assign_rows(&mut self) {
        self.vector_inputs.clear();
        let mut rows = HashMap::new();
        for utterance in &mut self.utterances {
            let input = vector_input(utterance);
            utterance.vector_row = *rows.entry(input).or_insert_with_key(|input| {
                self.vector_inputs.push(input.clone());
                u32::try_from(self.vector_inputs.len() - 1).expect("row count fits u32")
            });
        }
    }

    fn vector_key(&self) -> String {
        let mut hasher = blake3::Hasher::new();
        for input in &self.vector_inputs {
            hasher.update(&(input.len() as u64).to_le_bytes());
            hasher.update(input.as_bytes());
        }
        hasher.finalize().to_hex().to_string()
    }

    /// Write the register, and its vectors when there are any, next to the
    /// index they describe. `previous` may lend vectors of the same rows.
    pub(crate) fn publish(
        &self,
        manifest: &Manifest,
        generation: &Path,
        previous: Option<&Path>,
        visibility: &VisibilityPolicy,
        mut coverage: RegisterCoverage,
        vectors: Option<RegisterVectors<'_>>,
    ) -> Result<()> {
        coverage.unreadable_messages += self.unreadable_messages;
        coverage.omitted_utterances += self.omitted;
        coverage.left_out = self.left_out.clone();
        coverage.sessions = self.sessions;
        let vector_key = self.vector_key();
        let vectors = match vectors.filter(|_| !self.vector_inputs.is_empty()) {
            Some(vectors) => Some(write_vectors(generation, &vector_key, vectors)?),
            None if manifest.dense_count > 0 => {
                borrow_vectors(previous, generation, manifest, &vector_key)
            }
            None => None,
        };
        let mut register = UtteranceRegister {
            version: VERSION.to_owned(),
            generation_id: manifest.generation_id.clone(),
            lexical_commit: manifest.lexical_commit_id.clone(),
            corpus: manifest.source_hash_blake3.clone(),
            policy: policy(visibility),
            indexed_at: manifest.build_started_at,
            coverage,
            vector_key,
            vector_rows: self.vector_inputs.len(),
            vectors,
            sources: self.sources.clone(),
            utterances: self.utterances.clone(),
        };
        let mut payload = serde_json::to_vec(&register)?;
        while payload.len() as u64 + 65 > MAX_FILE_BYTES {
            // Rows keep their vector numbers, so the vector file stays valid.
            let excess = register.utterances.len().div_ceil(8);
            ensure!(excess > 0, "utterance register sources exceed the bound");
            register.coverage.omitted_utterances += shed(&mut register.utterances, excess);
            payload = serde_json::to_vec(&register)?;
        }
        let mut bytes = blake3::hash(&payload).to_hex().to_string().into_bytes();
        bytes.push(b'\n');
        bytes.extend(payload);
        let path = crate::sanitize::validate_write_path(&generation.join(FILE))?;
        crate::legacy_archive::atomic_write::atomic_write_private(&path, &bytes)?;
        let staged = UtteranceRegister::load(generation)?.context("staged register is missing")?;
        staged.open_vectors(generation)?;
        Ok(())
    }
}

/// Drop `excess` rows, doubtful ones before a person's own and old ones
/// before new ones. The rows stay in order.
fn shed(utterances: &mut Vec<Utterance>, excess: usize) -> usize {
    let doubtful = utterances
        .iter()
        .filter(|utterance| utterance.standing == Standing::Doubtful)
        .count();
    let mut quota = [
        (Standing::Doubtful, excess.min(doubtful)),
        (Standing::Own, excess.saturating_sub(doubtful)),
    ];
    utterances.retain(|utterance| {
        quota
            .iter_mut()
            .find(|(standing, left)| *standing == utterance.standing && *left > 0)
            .map(|(_, left)| *left -= 1)
            .is_none()
    });
    excess
}

fn write_vectors(
    generation: &Path,
    key: &str,
    vectors: RegisterVectors<'_>,
) -> Result<VectorReceipt> {
    let mut adapter = MmapDenseAdapter::create(
        generation.join(VECTORS_FILE),
        vectors.fingerprint.dim,
        Distance::Cosine,
        vector_binding(key),
    );
    let count = vectors.rows.len();
    adapter.build_from_rows(
        count,
        vectors.rows.enumerate().map(|(row, embedding)| {
            Ok(DenseChunkRef {
                chunk: ChunkRef {
                    id: row.to_string(),
                    source_path: String::new(),
                    text: String::new(),
                    metadata: serde_json::Value::Null,
                },
                embedding: embedding?,
            })
        }),
    )?;
    Ok(VectorReceipt {
        model: vectors.fingerprint.model.clone(),
        url_hash: vectors.fingerprint.url_hash.clone(),
        dim: vectors.fingerprint.dim,
    })
}

/// A keyword-only build of an unchanged corpus keeps the dense payload it had.
/// The utterance vectors follow it when they describe the same rows.
fn borrow_vectors(
    previous: Option<&Path>,
    generation: &Path,
    manifest: &Manifest,
    key: &str,
) -> Option<VectorReceipt> {
    let previous = previous?;
    let register = UtteranceRegister::read(previous).ok()??;
    let receipt = register.vectors?;
    if register.vector_key != key
        || receipt.model != manifest.embedder_model
        || receipt.url_hash != manifest.embedder_url_hash
        || receipt.dim != manifest.embedder_dim
        || open_vectors(previous, receipt.dim, key).is_err()
    {
        return None;
    }
    std::fs::copy(previous.join(VECTORS_FILE), generation.join(VECTORS_FILE)).ok()?;
    Some(receipt)
}

fn utterance(
    extract: &str,
    view: &IndexedUtteranceView,
    passage: Passage,
    context: Option<Context>,
    source: u32,
) -> Utterance {
    let provenance = &view.provenance;
    let address = serde_json::to_vec(&(
        &provenance.event_key,
        passage.range.start - view.extract_body.start,
    ))
    .expect("utterance address is serializable");
    let id = format!("utterance:{}", &sha256_hex(&address)[..24]);
    Utterance {
        id,
        text: extract[passage.range.clone()].to_owned(),
        said_at: provenance.event_time,
        projects: view
            .scope_project
            .as_deref()
            .filter(|project| !project.is_empty() && *project != "_unknown")
            .map(str::to_ascii_lowercase)
            .into_iter()
            .collect(),
        spoken: passage.spoken
            || matches!(
                provenance.transport,
                UtteranceTransport::BusVoice | UtteranceTransport::TranscriptVoice
            ),
        author_basis: provenance.author_basis,
        verified_person: provenance.verified_person.clone(),
        transport: provenance.transport,
        source_span: provenance.source_span,
        extract_range: passage.range,
        source,
        context,
        phrase_hint: passage.phrase_hint,
        copies: 1,
        standing: passage.standing,
        message: 0,
        places: Vec::new(),
        vector_row: 0,
    }
}

/// One event can reach the archive several times: a bus message and its
/// delivery into a session, a resumed session that repeats its history, a
/// queue row and the turn it became.
#[derive(Default)]
struct Copies {
    by_id: HashMap<String, usize>,
    by_moment: HashMap<(DateTime<Utc>, String), usize>,
    by_text: HashMap<String, Vec<usize>>,
}

impl Copies {
    fn admit(
        &mut self,
        kept: &mut Vec<Utterance>,
        new: Utterance,
        provenance: &UtteranceProvenance,
    ) {
        let text = normalized(&new.text);
        let long = text.chars().count() >= COPY_MIN_CHARS;
        let moments: BTreeSet<_> = [new.said_at, provenance.delivery_time]
            .into_iter()
            .flatten()
            .collect();
        let existing = self
            .by_id
            .get(&new.id)
            .copied()
            .or_else(|| {
                moments
                    .iter()
                    .find_map(|at| self.by_moment.get(&(*at, text.clone())).copied())
            })
            .or_else(|| {
                let said_at = new.said_at.filter(|_| long)?;
                self.by_text.get(&text)?.iter().copied().find(|&index| {
                    kept[index]
                        .said_at
                        .is_some_and(|at| (at - said_at).num_seconds().abs() <= COPY_WINDOW_SECONDS)
                })
            });
        let index = existing.unwrap_or(kept.len());
        self.by_id.insert(new.id.clone(), index);
        for at in moments {
            self.by_moment.insert((at, text.clone()), index);
        }
        if existing.is_none() {
            if long {
                self.by_text.entry(text).or_default().push(index);
            }
            kept.push(new);
            return;
        }
        merge(&mut kept[index], new);
    }
}

/// Keep the copy that says most about where and when it was said.
fn merge(kept: &mut Utterance, mut new: Utterance) {
    let better = (
        new.standing,
        !new.projects.is_empty(),
        new.said_at.is_some(),
        std::cmp::Reverse(new.said_at),
    ) > (
        kept.standing,
        !kept.projects.is_empty(),
        kept.said_at.is_some(),
        std::cmp::Reverse(kept.said_at),
    );
    if better {
        std::mem::swap(kept, &mut new);
    }
    kept.copies += new.copies;
    kept.spoken |= new.spoken;
    kept.phrase_hint |= new.phrase_hint;
    if kept.context.is_none() && kept.source == new.source {
        kept.context = new.context;
    }
    if let Some(at) = new.said_at {
        kept.said_at = Some(kept.said_at.map_or(at, |kept| kept.min(at)));
    }
    add_projects(kept, new.projects);
}

fn add_projects(kept: &mut Utterance, projects: Vec<String>) {
    for project in projects {
        if !kept.projects.contains(&project) && kept.projects.len() < MAX_PROJECTS {
            kept.projects.push(project);
        }
    }
}

/// Add another occurrence of an equal text. Rows arrive oldest first, so the
/// kept one is the original unless only the new one has a proven time or
/// stands as a person's own.
fn fold(kept: &mut Utterance, mut new: Utterance) {
    if (new.standing, new.said_at.is_some()) > (kept.standing, kept.said_at.is_some()) {
        std::mem::swap(kept, &mut new);
    }
    kept.copies += new.copies;
    kept.spoken |= new.spoken;
    kept.phrase_hint |= new.phrase_hint;
    add_projects(kept, new.projects);
    let place = Place {
        source: new.source,
        said_at: new.said_at,
        source_span: new.source_span,
    };
    for place in std::iter::once(place).chain(new.places) {
        if kept.places.len() < MAX_PLACES {
            kept.places.push(place);
        }
    }
}

fn normalized(text: &str) -> String {
    fold_diacritics(text)
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Passage {
    range: Range<usize>,
    spoken: bool,
    phrase_hint: bool,
    standing: Standing,
    /// One point of a list. Points answer separately, so each is a passage.
    item: bool,
    /// Reference text directly above this passage in the same message.
    quoted: Option<Range<usize>>,
}

/// The speaker's own words in one message, cut into short exact slices.
fn own_passages(
    extract: &str,
    view: &IndexedUtteranceView,
    left_out: &mut BTreeMap<LeftOut, usize>,
) -> Vec<Passage> {
    let layout = Layout::read(extract, view);
    let mut foreign_block = None;
    let mut passages = Vec::new();
    let mut run: Option<Range<usize>> = None;
    let mut quoted: Option<Range<usize>> = None;
    let mut hints = Vec::new();
    let mut close = |run: &mut Option<Range<usize>>,
                     quoted: &mut Option<Range<usize>>,
                     hints: &mut Vec<Range<usize>>| {
        let Some(range) = run.take() else { return };
        let mut above = quoted.take();
        for (piece, spoken) in split_voice(extract, range) {
            for range in split_passages(extract, piece) {
                passages.push(Passage {
                    phrase_hint: hints
                        .iter()
                        .any(|hint| hint.start < range.end && range.start < hint.end),
                    spoken,
                    standing: Standing::Own,
                    item: false,
                    quoted: above.take(),
                    range,
                });
            }
        }
        hints.clear();
    };
    for span in &view.classifications {
        let line = &extract[span.range.clone()];
        let own = match span.class {
            UtteranceClass::Unknown => false,
            // Two orders in a row look like a pasted log. Only a hash or a
            // commit prefix proves that they are one.
            UtteranceClass::Reference => {
                span.basis == ClassificationBasis::CommitList && !is_commit_record(line)
            }
            UtteranceClass::Instruction
            | UtteranceClass::DecisionCandidate
            | UtteranceClass::Other => true,
        };
        let foreign = own
            .then(|| layout.foreign(span.range.start))
            .flatten()
            .filter(|_| !line.trim().is_empty());
        if let Some((block, reason)) = foreign
            && foreign_block.replace(block) != Some(block)
        {
            count(left_out, reason, 1);
        }
        if own && foreign.is_none() {
            match &mut run {
                Some(run) => run.end = span.range.end,
                None if line.trim().is_empty() => {}
                None => run = Some(span.range.clone()),
            }
            if matches!(
                span.class,
                UtteranceClass::Instruction | UtteranceClass::DecisionCandidate
            ) {
                hints.push(span.range.clone());
            }
        } else {
            close(&mut run, &mut quoted, &mut hints);
            if matches!(
                span.basis,
                ClassificationBasis::QuoteMarker | ClassificationBasis::PasteMarker
            ) {
                match &mut quoted {
                    Some(quoted) => quoted.end = span.range.end,
                    None => quoted = Some(span.range.clone()),
                }
            }
        }
    }
    close(&mut run, &mut quoted, &mut hints);
    layout.grade(extract, view, &mut passages, left_out);
    passages
        .into_iter()
        .flat_map(|passage| split_items(extract, passage))
        .flat_map(|passage| split_replies(extract, passage))
        .collect()
}

/// In `a copied line <- the reply` the reply is the person's and the copied line
/// is its context. Some people answer their own line this way, so that line and
/// those above it stay, with a lower standing.
fn split_replies(extract: &str, passage: Passage) -> Vec<Passage> {
    if passage.standing != Standing::Own || passage.spoken {
        return vec![passage];
    }
    let mut out = Vec::new();
    let mut quoted = passage.quoted.clone();
    let mut start = passage.range.start;
    let mut cursor = start;
    for line in extract[passage.range.clone()].split_inclusive('\n') {
        let end = cursor + line.len();
        if let Some(arrow) = reply_arrow(line) {
            let reply = trimmed(extract, cursor + arrow + REPLY_ARROW.len()..end);
            let copied = trimmed(extract, cursor..cursor + arrow);
            for range in [trimmed(extract, start..cursor), copied.clone()] {
                if !range.is_empty() {
                    out.push(Passage {
                        range,
                        standing: Standing::Doubtful,
                        quoted: quoted.take(),
                        ..passage
                    });
                }
            }
            out.push(Passage {
                range: reply,
                quoted: Some(copied),
                ..passage
            });
            quoted = None;
            start = end;
        }
        cursor = end;
    }
    let rest = trimmed(extract, start..passage.range.end);
    if !rest.is_empty() {
        out.push(Passage {
            range: rest,
            quoted,
            ..passage
        });
    }
    out
}

/// Where a reply to a copied line starts. `D2 <- yes` stays whole, because a
/// short label says what the reply is about.
fn reply_arrow(line: &str) -> Option<usize> {
    let arrow = line.find(REPLY_ARROW)?;
    let reply = &line[arrow + REPLY_ARROW.len()..];
    (line[..arrow].trim().len() >= STANDALONE_ITEM_BYTES
        && reply.chars().any(char::is_alphanumeric))
    .then_some(arrow)
}

/// "D1: keep it" and "D2: drop it" are two decisions. The lines above the
/// first point stay together and introduce every point.
fn split_items(extract: &str, passage: Passage) -> Vec<Passage> {
    if passage.standing != Standing::Own || passage.spoken {
        return vec![passage];
    }
    let text = &extract[passage.range.clone()];
    let mut starts = Vec::new();
    let mut cursor = passage.range.start;
    for line in text.split_inclusive('\n') {
        if opens_item(line) {
            starts.push(cursor);
        }
        cursor += line.len();
    }
    if starts.len() < 2 {
        return vec![passage];
    }
    let first = starts[0];
    if first > passage.range.start {
        starts.insert(0, passage.range.start);
    }
    let ends = starts.iter().skip(1).copied().chain([passage.range.end]);
    let mut quoted = passage.quoted;
    starts
        .iter()
        .zip(ends)
        .map(|(&start, end)| Passage {
            range: trimmed(extract, start..end),
            item: start >= first,
            quoted: quoted.take(),
            ..passage
        })
        .collect()
}

/// A labelled answer such as "D2 -> yes", or a list point long enough to stand
/// alone. Short bullets stay with their list.
fn opens_item(line: &str) -> bool {
    let line = line.trim();
    let bare = line.trim_start_matches(['-', '*', '•', ' ']);
    let word = bare.find(|ch: char| !ch.is_alphanumeric());
    let labelled = word.is_some_and(|end| {
        !option_labels(&bare[..end]).is_empty()
            && bare[end..]
                .trim_start_matches(['*', ' '])
                .starts_with([':', '.', ')', '-', '–', '—', '=', '→'])
    });
    labelled || bare.len() < line.len() && line.len() >= STANDALONE_ITEM_BYTES
}

/// Separate dictated text from typed text and leave the envelope out.
fn split_voice(extract: &str, range: Range<usize>) -> Vec<(Range<usize>, bool)> {
    let mut pieces = Vec::new();
    let mut start = range.start;
    let mut cursor = range.start;
    let mut spoken = false;
    while let Some(open) = extract[cursor..range.end].find('<') {
        let tag = cursor + open;
        let rest = &extract[tag..range.end];
        let (opens, length) = if rest.starts_with("</codescribe>") {
            (false, "</codescribe>".len())
        } else if let Some(end) = rest
            .strip_prefix("<codescribe")
            .filter(|tail| tail.starts_with(['>', ' ']))
            .and_then(|_| rest.find('>'))
        {
            (true, end + 1)
        } else {
            cursor = tag + 1;
            continue;
        };
        pieces.push((start..tag, spoken || !opens));
        spoken = opens;
        start = tag + length;
        cursor = start;
    }
    pieces.push((start..range.end, spoken));
    pieces
}

fn trimmed(text: &str, range: Range<usize>) -> Range<usize> {
    let slice = &text[range.clone()];
    let start = range.start + (slice.len() - slice.trim_start().len());
    start..start + slice.trim().len()
}

/// Cut at blank lines first, then at the last line, sentence, clause or word
/// end that fits. Every passage stays an exact slice of the extract.
fn split_passages(extract: &str, range: Range<usize>) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    let mut paragraph = range.start;
    let mut cursor = range.start;
    let mut blocks = Vec::new();
    for line in extract[range.clone()].split_inclusive('\n') {
        if line.trim().is_empty() {
            blocks.push(paragraph..cursor);
            paragraph = cursor + line.len();
        }
        cursor += line.len();
    }
    blocks.push(paragraph..range.end);
    for block in blocks {
        let mut rest = trimmed(extract, block);
        while rest.len() > MAX_PASSAGE_BYTES {
            let mut limit = rest.start + MAX_PASSAGE_BYTES;
            while !extract.is_char_boundary(limit) {
                limit -= 1;
            }
            let window = &extract[rest.start..limit];
            let cut = window
                .rfind('\n')
                .or_else(|| {
                    [". ", "! ", "? ", "… "]
                        .iter()
                        .filter_map(|end| window.rfind(end).map(|at| at + end.len()))
                        .max()
                })
                .or_else(|| window.rfind([',', ';']).map(|at| at + 1))
                .filter(|cut| *cut > window.len() / 4)
                .or_else(|| window.rfind(char::is_whitespace))
                .filter(|cut| *cut > 0)
                .unwrap_or(window.len());
            out.push(trimmed(extract, rest.start..rest.start + cut));
            rest = trimmed(extract, rest.start + cut..rest.end);
        }
        out.push(rest);
    }
    out.retain(|range| extract[range.clone()].chars().any(char::is_alphanumeric));
    out
}

/// Labels of an option list that a reply refers to: `D2`, `B`, `3`.
fn option_labels(text: &str) -> Vec<String> {
    let mut labels = Vec::new();
    for word in text
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .take(40)
    {
        let digits = word.trim_start_matches(|ch: char| ch.is_ascii_uppercase());
        let letters = word.len() - digits.len();
        let labelled = digits.bytes().all(|byte| byte.is_ascii_digit())
            && match (letters, digits.len()) {
                (0, 1..=2) | (1..=2, 1..=2) => true,
                (1, 0) => ('A'..='H').contains(&word.chars().next().unwrap_or('_')),
                _ => false,
            };
        if labelled && !labels.iter().any(|label| label == word) {
            labels.push(word.to_owned());
        }
    }
    labels
}

fn begins_with_label(line: &str, labels: &[String]) -> bool {
    line.split(|ch: char| !ch.is_alphanumeric())
        .filter(|word| !word.is_empty())
        // "Option D2", "2.", "**B** -"
        .take(2)
        .any(|word| labels.iter().any(|label| label.eq_ignore_ascii_case(word)))
}

fn clip(text: &str, bytes: usize) -> &str {
    let mut end = bytes.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn clip_tail(text: &str, bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

/// The end of the preceding text, where a question usually stands, plus the
/// option lines the reply names.
fn excerpt(extract: &str, range: Range<usize>, reply: &str) -> Option<(String, bool)> {
    let text = extract[range].trim();
    if text.is_empty() {
        return None;
    }
    if text.len() <= MAX_CONTEXT_BYTES {
        let labels = option_labels(reply);
        let named = text.lines().any(|line| begins_with_label(line, &labels));
        return Some((text.to_owned(), named));
    }
    let labels = option_labels(reply);
    let mut picked = String::new();
    for line in text.lines().filter(|line| begins_with_label(line, &labels)) {
        let line = clip(line.trim(), 200);
        if picked.len() + line.len() + 1 > MAX_CONTEXT_BYTES * 2 / 3 {
            break;
        }
        picked.push_str(line);
        picked.push('\n');
    }
    let named = !picked.is_empty();
    let tail = clip_tail(text, MAX_CONTEXT_BYTES - picked.len() - 4).trim_start();
    if named {
        picked.push_str("…\n");
    }
    picked.push_str(tail);
    Some((picked, named))
}

fn passage_context(
    extract: &str,
    (earlier, current): (&[IndexedUtteranceView], &[IndexedUtteranceView]),
    passage: &Passage,
    previous: Option<Range<usize>>,
) -> Option<Context> {
    let reply = &extract[passage.range.clone()];
    let build = |speaker, range: Range<usize>| {
        excerpt(extract, range.clone(), reply).map(|(text, named)| {
            (
                Context {
                    speaker,
                    text,
                    extract_range: range,
                },
                named,
            )
        })
    };
    if let Some(range) = &passage.quoted {
        return build(ContextSpeaker::Quoted, range.clone()).map(|(context, _)| context);
    }
    let before = |author| {
        earlier
            .iter()
            .rev()
            .take(MAX_CONTEXT_DISTANCE)
            .find(|view| view.provenance.author == author)
    };
    let assistant = before(UtteranceAuthor::Assistant)
        .and_then(|view| build(ContextSpeaker::Assistant, view.extract_body.clone()));
    if let Some(previous) = previous
        && !assistant.as_ref().is_some_and(|(_, named)| *named)
    {
        return build(ContextSpeaker::Operator, previous).map(|(context, _)| context);
    }
    assistant
        .or_else(|| {
            let said_at = |view: &IndexedUtteranceView| view.provenance.event_time;
            before(UtteranceAuthor::HumanOperator)
                .filter(|view| {
                    said_at(view)
                        .zip(current.first().and_then(said_at))
                        .is_some_and(|(then, now)| {
                            (now - then).num_minutes().abs() <= OWN_CONTEXT_MINUTES
                        })
                })
                .and_then(|view| build(ContextSpeaker::Operator, view.extract_body.clone()))
        })
        .map(|(context, _)| context)
}

/// "D2 -> yes" carries no subject of its own, so its vector includes the text
/// it answers. A full sentence stands alone.
fn vector_input(utterance: &Utterance) -> String {
    let own = utterance.text.trim();
    match &utterance.context {
        Some(context) if own.len() < SHORT_UTTERANCE_BYTES => {
            // Named options come first in the excerpt, the question last.
            let text = if context.text.contains("\n…\n") {
                clip(&context.text, VECTOR_CONTEXT_BYTES)
            } else {
                clip_tail(&context.text, VECTOR_CONTEXT_BYTES)
            };
            format!("{}\n{own}", text.trim())
        }
        _ => own.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slices(text: &str) -> Vec<&str> {
        split_passages(text, 0..text.len())
            .into_iter()
            .map(|range| &text[range])
            .collect()
    }

    #[test]
    fn passages_are_exact_and_bounded() {
        let long = "No więc słuchaj, zostawiamy ten rejestr tak jak jest. ".repeat(20);
        for text in [long.as_str(), &"ż".repeat(2000), "raz\n\ndwa\ntrzy\n\n\n…"] {
            let parts = slices(text);
            assert!(parts.iter().all(|part| part.len() <= MAX_PASSAGE_BYTES));
            let joined: String = parts.concat().split_whitespace().collect();
            let expected: String = text.split_whitespace().collect();
            assert_eq!(joined, expected.trim_end_matches('…'));
        }
        assert_eq!(slices("raz\n\ndwa\ntrzy"), ["raz", "dwa\ntrzy"]);
    }

    #[test]
    fn dictation_is_separated_from_typing_without_its_envelope() {
        let text = "see below <codescribe lang=\"pl\">no dobra, bierzemy</codescribe> a < b";
        let pieces: Vec<_> = split_voice(text, 0..text.len())
            .into_iter()
            .map(|(range, spoken)| (text[range].trim(), spoken))
            .collect();
        assert_eq!(
            pieces,
            [
                ("see below", false),
                ("no dobra, bierzemy", true),
                ("a < b", false)
            ]
        );
    }

    #[test]
    fn a_reply_to_an_option_keeps_the_line_it_names() {
        let options = format!(
            "D1: keep the nightly export\nD2: drop the CSV importer\n{}\nWhich ones?",
            "Background paragraph about both. ".repeat(40)
        );
        let (text, named) = excerpt(&options, 0..options.len(), "D2 -> yes").unwrap();
        assert!(named && text.len() <= MAX_CONTEXT_BYTES + 4);
        assert!(text.starts_with("D2: drop the CSV importer") && text.ends_with("Which ones?"));
        assert!(!text.contains("D1:"));
    }

    #[test]
    fn ordinary_words_are_not_option_labels() {
        assert_eq!(option_labels("D2 -> yes, B too, and 3"), ["D2", "B", "3"]);
        assert!(option_labels("I think we ship HTTP2 in 2026").is_empty());
    }

    fn said(id: usize, text: &str, day: u32, standing: Standing) -> Utterance {
        Utterance {
            id: format!("utterance:{id}"),
            text: text.into(),
            said_at: chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 3, day, 9, 0, 0).single(),
            projects: vec![format!("example/{id}")],
            spoken: false,
            author_basis: AuthorBasis::ProviderFrame,
            verified_person: None,
            transport: UtteranceTransport::NativeMessage,
            source_span: (id as u64, id as u64),
            extract_range: 0..text.len(),
            source: id as u32,
            context: None,
            phrase_hint: false,
            copies: 1,
            standing,
            message: id as u32,
            places: Vec::new(),
            vector_row: 0,
        }
    }

    #[test]
    fn equal_texts_take_one_row_with_their_places() {
        let answering = |id, day, question: &str| Utterance {
            context: Some(Context {
                speaker: ContextSpeaker::Assistant,
                text: question.into(),
                extract_range: 0..1,
            }),
            ..said(id, "yes, do it", day, Standing::Own)
        };
        let mut draft = RegisterDraft {
            utterances: vec![
                said(3, "Keep the nightly export!", 9, Standing::Own),
                said(1, "keep the nightly export", 2, Standing::Doubtful),
                said(2, "keep the nightly export", 5, Standing::Own),
                answering(4, 6, "Drop the importer?"),
                answering(5, 7, "Rename the worker?"),
            ],
            ..RegisterDraft::default()
        };
        draft.settle();
        assert_eq!(draft.utterances.len(), 3);
        // The first person who said it, not the document that had it before.
        let row = &draft.utterances[0];
        assert_eq!(
            (row.source, row.copies, row.standing),
            (2, 3, Standing::Own)
        );
        assert_eq!(row.projects.len(), 3);
        let places: Vec<_> = row.places.iter().map(|place| place.source).collect();
        assert_eq!(places, [1, 3]);
    }

    #[test]
    fn the_limit_takes_doubtful_and_old_rows_first() {
        let mut rows = vec![
            said(1, "old and own", 1, Standing::Own),
            said(2, "old and doubtful", 2, Standing::Doubtful),
            said(3, "own", 3, Standing::Own),
            said(4, "doubtful", 4, Standing::Doubtful),
        ];
        let left = |rows: &[Utterance]| rows.iter().map(|row| row.source).collect::<Vec<_>>();
        assert_eq!(shed(&mut rows, 1), 1);
        assert_eq!(left(&rows), [1, 3, 4]);
        assert_eq!(shed(&mut rows, 2), 2);
        assert_eq!(left(&rows), [3]);
    }
}
