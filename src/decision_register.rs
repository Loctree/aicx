//! Source-backed decisions and replacement edges from one immutable generation.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};

use aicx_retrieve::{ChunkRef, Manifest};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::parser::engine::sha256_hex;
use crate::source_index::{SourceUtteranceProjection, decision_scope_is_current};
use crate::timeline::{
    AuthorBasis, EventTimeBasis, UtteranceAuthor, UtteranceProvenance, UtteranceScopeBasis,
    UtteranceTransport,
};
use crate::utterance_classifier::{ClassificationBasis, UtteranceClass, adoption_body};
use crate::visibility::VisibilityPolicy;

pub(crate) const VERSION: &str = "decision-register.v1";
pub(crate) const FILE: &str = "decision-register.v1.json";
const MAX_ENTRIES: usize = 20_000;
const MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_QUOTE_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DecisionState {
    InForce,
    Replaced,
    Unresolved,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DecisionSource {
    pub(crate) agent: String,
    pub(crate) session_id: String,
    pub(crate) source_path: PathBuf,
    pub(crate) source_fingerprint: String,
    pub(crate) chunk_id: String,
    pub(crate) extract_range: Range<usize>,
    source_alias: PathBuf,
    extract_path: PathBuf,
    cwd: Option<String>,
    scope_paths: Vec<String>,
    scope_environment: String,
}

impl DecisionSource {
    pub(crate) fn is_current(&self, home: &Path, visibility: &VisibilityPolicy) -> bool {
        let user_home = crate::os_user_home().unwrap_or_else(|| home.to_path_buf());
        let allow = crate::source_path::SourceAllowlist::for_operator(&user_home, home);
        if visibility.is_session_hidden(self.cwd.as_deref(), self.source_alias.to_str())
            || visibility.is_source_path_hidden(&self.source_path)
            || visibility.is_store_path_hidden(&self.extract_path)
            || self
                .scope_paths
                .iter()
                .any(|path| visibility.is_cwd_hidden(Some(path)))
        {
            return false;
        }
        allow.resolve_file(&self.source_alias).ok().as_ref() == Some(&self.source_path)
            && allow.open_file(&self.source_path).is_ok()
            && crate::catalog::live_source_bundle_fingerprint(&self.source_path)
                .is_some_and(|live| fingerprint(&live) == self.source_fingerprint)
            && decision_scope_is_current(
                self.cwd.as_deref(),
                &self.scope_paths,
                &self.scope_environment,
            )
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

pub(crate) struct DecisionDocument<'a> {
    pub(crate) chunk: &'a ChunkRef,
    pub(crate) catalog: &'a crate::catalog::CatalogEntry,
    pub(crate) resolved_source: PathBuf,
    pub(crate) fingerprint: &'a crate::session_catalog::SourceFingerprint,
    pub(crate) scope_paths: &'a [String],
    pub(crate) scope_environment: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct DecisionEntry {
    pub(crate) decision_id: String,
    pub(crate) subject: String,
    pub(crate) quote: String,
    pub(crate) decided_at: DateTime<Utc>,
    pub(crate) project: String,
    pub(crate) provenance: UtteranceProvenance,
    pub(crate) basis: ClassificationBasis,
    pub(crate) state: DecisionState,
    pub(crate) replaced_by: Option<String>,
    pub(crate) unresolved_reason: Option<String>,
    pub(crate) source: DecisionSource,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct DecisionRegister {
    version: String,
    generation_id: String,
    lexical_commit: String,
    pub(crate) source_fingerprint: String,
    visibility_fingerprint: String,
    store_ignore_fingerprint: String,
    global_gap: bool,
    incomplete_projects: BTreeSet<String>,
    pub(crate) entries: Vec<DecisionEntry>,
}

impl DecisionRegister {
    pub(crate) fn load(generation: &Path) -> Result<Option<Self>> {
        let path = generation.join(FILE);
        match path.symlink_metadata() {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
            Ok(metadata) => ensure!(metadata.is_file(), "invalid decision register path"),
        }
        let mut bytes = Vec::new();
        crate::source_path::open_under_aicx_home(generation, &path)?
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE_BYTES,
            "decision register exceeds its read bound"
        );
        let (checksum, payload) = bytes
            .split_at_checked(65)
            .context("truncated decision register")?;
        ensure!(
            checksum[64] == b'\n' && checksum[..64] == *sha256_hex(payload).as_bytes(),
            "decision register checksum mismatch"
        );
        let register: Self = serde_json::from_slice(payload).context("decode decision register")?;
        let manifest = Manifest::read_from_path(&generation.join("manifest.json"))?;
        ensure!(
            register.matches(&manifest),
            "decision register generation mismatch"
        );
        Ok(Some(register))
    }

    fn empty(manifest: &Manifest, visibility: &VisibilityPolicy) -> Self {
        Self {
            version: VERSION.to_owned(),
            generation_id: manifest.generation_id.clone(),
            lexical_commit: manifest.lexical_commit_id.clone(),
            source_fingerprint: manifest.source_hash_blake3.clone(),
            visibility_fingerprint: manifest
                .source_policy_fingerprint
                .clone()
                .unwrap_or_default(),
            store_ignore_fingerprint: visibility.store_matcher().fingerprint(),
            global_gap: false,
            incomplete_projects: BTreeSet::new(),
            entries: Vec::new(),
        }
    }

    fn matches(&self, manifest: &Manifest) -> bool {
        self.version == VERSION
            && self.generation_id == manifest.generation_id
            && self.lexical_commit == manifest.lexical_commit_id
            && self.source_fingerprint == manifest.source_hash_blake3
            && manifest.source_policy_fingerprint.as_deref() == Some(&self.visibility_fingerprint)
    }

    pub(crate) fn is_complete_for(&self, project: &str) -> bool {
        !self.global_gap
            && !self
                .incomplete_projects
                .contains(&project.to_ascii_lowercase())
    }

    pub(crate) fn visibility_matches(&self, visibility: &VisibilityPolicy) -> bool {
        self.visibility_fingerprint == visibility.repo_matcher().fingerprint()
            && self.store_ignore_fingerprint == visibility.store_matcher().fingerprint()
    }

    pub(crate) fn entry(&self, id: &str) -> Option<&DecisionEntry> {
        self.entries.iter().find(|entry| entry.decision_id == id)
    }

    /// Each project is contiguous; the unscoped walk is bounded at publication.
    pub(crate) fn project_entries(&self, project: &str) -> &[DecisionEntry] {
        let project = project.to_ascii_lowercase();
        let start = self
            .entries
            .partition_point(|entry| entry.project < project);
        let end = self
            .entries
            .partition_point(|entry| entry.project <= project);
        &self.entries[start..end]
    }

    fn gap(&mut self, project: Option<&str>) {
        if let Some(project) =
            project.filter(|project| !project.is_empty() && *project != "_unknown")
        {
            self.incomplete_projects
                .insert(project.to_ascii_lowercase());
        } else {
            self.global_gap = true;
        }
    }

    pub(crate) fn stage<'a>(
        manifest: &Manifest,
        generation: &Path,
        visibility: &VisibilityPolicy,
        gaps: impl IntoIterator<Item = Option<&'a str>>,
        documents: impl IntoIterator<Item = DecisionDocument<'a>>,
    ) -> Result<()> {
        let mut register = Self::empty(manifest, visibility);
        for project in gaps {
            register.gap(project);
        }
        let mut candidates = BTreeMap::new();
        for document in documents {
            register.collect(document, &mut candidates);
        }
        register.entries = resolve_lifecycle(candidates);
        let mut payload = serde_json::to_vec(&register)?;
        if payload.len() as u64 + 65 > MAX_FILE_BYTES {
            // Browsing remains available when the registry cannot retain the
            // complete candidate set under its bounded read contract.
            register.entries.clear();
            register.incomplete_projects.clear();
            register.global_gap = true;
            payload = serde_json::to_vec(&register)?;
        }
        let mut bytes = sha256_hex(&payload).into_bytes();
        bytes.push(b'\n');
        bytes.extend(payload);
        let path = crate::sanitize::validate_write_path(&generation.join(FILE))?;
        crate::legacy_archive::atomic_write::atomic_write_private(&path, &bytes)?;
        ensure!(
            Self::load(generation)?.is_some(),
            "staged decision register is missing"
        );
        Ok(())
    }

    fn collect(
        &mut self,
        document: DecisionDocument<'_>,
        candidates: &mut BTreeMap<String, Candidate>,
    ) {
        let DecisionDocument {
            chunk,
            catalog,
            resolved_source,
            fingerprint: observed,
            scope_paths,
            scope_environment,
        } = document;
        let project = catalog.project.as_deref();
        if chunk
            .metadata
            .get("session_kind")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|kind| kind.starts_with("subagent:"))
        {
            return;
        }
        let Some(projection) =
            SourceUtteranceProjection::from_extract(&chunk.metadata, &chunk.text)
        else {
            self.gap(project);
            return;
        };
        if projection.unlocated_frames > 0 || projection.omitted_spans > 0 {
            self.gap(project);
        }
        for view in projection.views {
            let provenance = view.provenance;
            if provenance.author != UtteranceAuthor::HumanOperator {
                continue;
            }
            for span in view.classifications {
                if span.class != UtteranceClass::DecisionCandidate {
                    if span.basis == ClassificationBasis::ProjectionLoss {
                        self.gap(project);
                    }
                    continue;
                }
                let original = &chunk.text[span.range.clone()];
                let Some((subject, replacement)) = adoption(original) else {
                    continue;
                };
                let Some(decided_at) = provenance.event_time else {
                    self.gap(project);
                    continue;
                };
                let Some(project) = view.scope_project.as_deref().filter(|scope| {
                    !scope.is_empty()
                        && *scope != "_unknown"
                        && Some(*scope) == project
                        && provenance.scope_basis == UtteranceScopeBasis::ProviderWorkdir
                }) else {
                    // A route gives a project to warn about, never authority
                    // to promote the utterance under that project.
                    self.gap(project);
                    continue;
                };
                if !eligible_source(&provenance)
                    || !provenance.classification_safe
                    || provenance.event_key.is_empty()
                    || original.len() > MAX_QUOTE_BYTES
                {
                    self.gap(Some(project));
                    continue;
                }
                let address = serde_json::to_vec(&(
                    &provenance.event_key,
                    span.range.start - view.extract_body.start,
                    span.range.end - view.extract_body.start,
                ))
                .expect("decision address is serializable");
                let decision_id = format!("decision:{}", sha256_hex(&address));
                if let Some(retained) = candidates.get_mut(&decision_id) {
                    // Copies may have different local receipts. They must
                    // agree on the words, event time and effective scope.
                    if retained.entry.quote != original
                        || retained.entry.project != project.to_ascii_lowercase()
                        || retained.entry.decided_at != decided_at
                    {
                        self.gap(Some(&retained.entry.project));
                        self.gap(Some(project));
                        retained.unresolved("conflicting_event_views");
                    }
                    continue;
                }
                if candidates.len() == MAX_ENTRIES {
                    self.gap(Some(project));
                    continue;
                }
                candidates.insert(
                    decision_id.clone(),
                    Candidate {
                        entry: DecisionEntry {
                            decision_id,
                            subject,
                            quote: original.to_owned(),
                            decided_at,
                            project: project.to_ascii_lowercase(),
                            provenance: provenance.clone(),
                            basis: span.basis,
                            state: DecisionState::InForce,
                            replaced_by: None,
                            unresolved_reason: None,
                            source: DecisionSource {
                                agent: catalog.agent.clone(),
                                session_id: catalog.session_id.clone(),
                                source_path: resolved_source.clone(),
                                source_fingerprint: fingerprint(observed),
                                chunk_id: chunk.id.clone(),
                                extract_range: span.range,
                                source_alias: PathBuf::from(&catalog.source_path),
                                extract_path: PathBuf::from(&chunk.source_path),
                                cwd: catalog.cwd.clone(),
                                scope_paths: scope_paths.to_vec(),
                                scope_environment: scope_environment.to_owned(),
                            },
                        },
                        replacement,
                    },
                );
            }
        }
    }
}

fn eligible_source(provenance: &UtteranceProvenance) -> bool {
    matches!(
        (
            provenance.author_basis,
            provenance.transport,
            provenance.time_basis
        ),
        (
            AuthorBasis::ProviderFrame,
            UtteranceTransport::NativeMessage | UtteranceTransport::NativeQueue,
            EventTimeBasis::ProviderRecord
        ) | (
            AuthorBasis::LedgerDelivery,
            UtteranceTransport::BusText | UtteranceTransport::BusVoice,
            EventTimeBasis::LedgerRecorded | EventTimeBasis::LedgerFirstObserved
        )
    )
}

#[derive(Debug)]
enum Replacement {
    Previous,
    Decision(String),
    Subject(String),
    Unresolved,
}

fn adoption(line: &str) -> Option<(String, Option<Replacement>)> {
    let body = adoption_body(line)?;
    let (declaration, replacement) =
        body.rsplit_once(';')
            .map_or((body, None), |(declaration, suffix)| {
                let folded = crate::sanitize::fold_diacritics(suffix.trim());
                let replacement = ["replaces ", "supersedes ", "zastepuje "]
                    .iter()
                    .find_map(|prefix| folded.strip_prefix(prefix))
                    .map(|target| match target.trim().trim_end_matches('.') {
                        "previous decision" | "the previous decision" | "poprzednia decyzje" => {
                            Replacement::Previous
                        }
                        id if id.strip_prefix("decision:").is_some_and(|digest| {
                            digest.len() == 64
                                && digest.bytes().all(|byte| byte.is_ascii_hexdigit())
                        }) =>
                        {
                            Replacement::Decision(id.to_owned())
                        }
                        subject
                            if subject.starts_with('"')
                                && subject.ends_with('"')
                                && subject.len() > 2 =>
                        {
                            Replacement::Subject(normalize_subject(subject))
                        }
                        _ => Replacement::Unresolved,
                    });
                if replacement.is_some() {
                    (declaration.trim(), replacement)
                } else {
                    (body, None)
                }
            });
    // An explicit subject survives a change in resolution. For ordinary
    // adoption prose keep the clause as the subject rather than guessing a
    // stable replacement target from a few matching words.
    let subject_and_resolution = declaration
        .split_once(" = ")
        .or_else(|| declaration.split_once(": "));
    let subject = if let Some((subject, resolution)) = subject_and_resolution {
        if resolution.is_empty() || resolution.starts_with(['"', '“', '„', '>', '`']) {
            return None;
        }
        subject
    } else {
        declaration
    };
    let subject = subject.trim().trim_end_matches(['.', ':', '!']);
    let anchors = subject
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .count();
    (anchors
        >= if subject_and_resolution.is_some() {
            1
        } else {
            2
        })
    .then(|| (subject.to_owned(), replacement))
}

struct Candidate {
    entry: DecisionEntry,
    replacement: Option<Replacement>,
}

impl Candidate {
    fn unresolved(&mut self, reason: &str) {
        self.entry.state = DecisionState::Unresolved;
        self.entry.replaced_by = None;
        self.entry.unresolved_reason = Some(reason.to_owned());
    }
}

fn resolve_lifecycle(candidates: BTreeMap<String, Candidate>) -> Vec<DecisionEntry> {
    let mut candidates: Vec<_> = candidates.into_values().collect();
    candidates.sort_unstable_by(|a, b| {
        (a.entry.decided_at, &a.entry.decision_id).cmp(&(b.entry.decided_at, &b.entry.decision_id))
    });
    let ids: BTreeMap<_, _> = candidates
        .iter()
        .enumerate()
        .map(|(index, candidate)| (candidate.entry.decision_id.clone(), index))
        .collect();
    let mut active: BTreeMap<(String, String), BTreeSet<usize>> = BTreeMap::new();
    let mut ambiguous_chains = BTreeSet::new();
    for index in 0..candidates.len() {
        let entry = &candidates[index].entry;
        let key = subject_key(entry);
        if let Some(replacement) = &candidates[index].replacement {
            let target = match replacement {
                Replacement::Decision(id) => ids.get(id).copied(),
                Replacement::Previous => active
                    .get(&key)
                    .filter(|active| active.len() == 1)
                    .and_then(|active| active.first().copied()),
                Replacement::Subject(subject) => active
                    .get(&(entry.project.clone(), subject.clone()))
                    .filter(|active| active.len() == 1)
                    .and_then(|active| active.first().copied()),
                Replacement::Unresolved => None,
            };
            let scoped_target = target.filter(|&target| {
                let old = &candidates[target].entry;
                old.project == entry.project && target != index
            });
            if let Some(target) = scoped_target.filter(|&target| {
                let old = &candidates[target].entry;
                old.state == DecisionState::InForce
                    && entry.state == DecisionState::InForce
                    && old.decided_at < entry.decided_at
                    && same_authority(old, entry)
            }) {
                let old_key = subject_key(&candidates[target].entry);
                let successor = entry.decision_id.clone();
                candidates[target].entry.state = DecisionState::Replaced;
                candidates[target].entry.replaced_by = Some(successor);
                active.entry(old_key).or_default().remove(&target);
            } else {
                candidates[index].unresolved("replacement_unverified");
                if let Some(target) = scoped_target {
                    // A second claim on an already replaced source forks
                    // the chain even when it uses a different subject label.
                    if candidates[target].entry.state == DecisionState::Replaced {
                        ambiguous_chains.insert(target);
                    } else {
                        candidates[target].unresolved("replacement_unverified");
                    }
                }
            }
        }
        active.entry(key).or_default().insert(index);
    }
    for competing in active.values().filter(|active| active.len() > 1) {
        for &index in competing {
            if candidates[index].entry.state == DecisionState::InForce {
                candidates[index].unresolved("competing_declarations");
            }
        }
    }
    while let Some(index) = ambiguous_chains.pop_first() {
        if let Some(successor) = candidates[index].entry.replaced_by.as_deref() {
            ambiguous_chains.insert(ids[successor]);
        }
        candidates[index].unresolved("conflicting_replacement_links");
    }
    // Walk backward through strict chronological edges. A chain ending at an
    // unresolved decision cannot present a verified successor.
    for index in (0..candidates.len()).rev() {
        if let Some(successor) = candidates[index].entry.replaced_by.as_deref()
            && candidates[ids[successor]].entry.state == DecisionState::Unresolved
        {
            candidates[index].unresolved("successor_unresolved");
        }
    }
    let mut entries: Vec<_> = candidates
        .into_iter()
        .map(|candidate| candidate.entry)
        .collect();
    entries.sort_unstable_by(|a, b| {
        (&a.project, a.decided_at, &a.decision_id).cmp(&(&b.project, b.decided_at, &b.decision_id))
    });
    entries
}

fn subject_key(entry: &DecisionEntry) -> (String, String) {
    (entry.project.clone(), normalize_subject(&entry.subject))
}

fn normalize_subject(subject: &str) -> String {
    crate::sanitize::fold_diacritics(subject)
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

fn same_authority(old: &DecisionEntry, new: &DecisionEntry) -> bool {
    match (
        &old.provenance.verified_person,
        &new.provenance.verified_person,
    ) {
        (Some(old), Some(new)) => old == new,
        (None, None) => {
            old.provenance.author_basis == AuthorBasis::ProviderFrame
                && new.provenance.author_basis == AuthorBasis::ProviderFrame
                && old.source.agent == new.source.agent
                && old.source.session_id == new.source.session_id
                && old.source.source_path == new.source.source_path
        }
        _ => false,
    }
}
