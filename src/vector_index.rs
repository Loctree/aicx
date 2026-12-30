//! Vector index builder for `aicx` semantic search.
//!
//! Goal: take readable legacy archive chunks and materialize a vector
//! representation per chunk so compatibility search paths can rank
//! by cosine similarity rather than line-overlap fuzzy. The index is
//! configuration-driven so the same command works for the in-process
//! native GGUF embedder ([`aicx_embeddings`]) and the cloud HTTP embed
//! endpoint.
//!
//! Two surfaces:
//! - [`dry_run_index`]: probe the embedder, sample N chunks, embed them,
//!   return stats. Used for ETA estimation before a full rebuild.
//! - [`write_index`] / [`query_index`] (Iter 3): persistent NDJSON-backed
//!   index per project at `~/.aicx/indexed/<bucket>/embeddings.ndjson`,
//!   queryable via in-process cosine similarity.
//!
//! NDJSON over Lance for the MVP: each chunk is one JSON line
//! (`{id, project, agent, date, path, embedding}`). One file per project
//! bucket so per-project rebuilds and crashes do not corrupt others. Lance
//! migration is a separate iteration once we validate the operator-side
//! query patterns; the public API ([`query_index`]) stays the same so the
//! storage swap is transparent to callers.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aicx_progress_contracts::{IndexEvent, RollingRate};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Default cap on how much of a chunk's content the embedder sees.
///
/// Embedders have a max-token window (typically 512). This is a
/// conservative byte-level cap that keeps each embed call fast and within
/// any reasonable model context.
pub const DEFAULT_EMBED_PREFIX_BYTES: usize = 2048;

fn strip_line_ending(mut line: String) -> String {
    if line.ends_with('\n') {
        line.pop();
        if line.ends_with('\r') {
            line.pop();
        }
    }
    line
}

fn oversized_line_error(path: &Path, line_no: usize, context: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "{context} line {line_no} exceeds {} bytes in {}",
            crate::sanitize::MAX_VALIDATED_BYTES,
            path.display()
        ),
    )
}

fn read_index_line_capped<R: BufRead>(
    reader: &mut R,
    path: &Path,
    line_no: usize,
    context: &str,
) -> io::Result<Option<String>> {
    let Some(line) =
        crate::sanitize::read_line_capped(reader, crate::sanitize::MAX_VALIDATED_BYTES)?
    else {
        return Ok(None);
    };
    if line.exceeded {
        return Err(oversized_line_error(path, line_no, context));
    }
    Ok(Some(strip_line_ending(line.line)))
}

struct CappedIndexLines<R> {
    reader: R,
    path: PathBuf,
    line_no: usize,
    context: &'static str,
}

fn capped_index_lines<R: BufRead>(
    reader: R,
    path: &Path,
    first_line_no: usize,
    context: &'static str,
) -> CappedIndexLines<R> {
    CappedIndexLines {
        reader,
        path: path.to_path_buf(),
        line_no: first_line_no,
        context,
    }
}

impl<R: BufRead> Iterator for CappedIndexLines<R> {
    type Item = io::Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        let line_no = self.line_no;
        self.line_no += 1;
        read_index_line_capped(&mut self.reader, &self.path, line_no, self.context).transpose()
    }
}

/// Aggregate report emitted by [`dry_run_index`].
///
/// All fields are JSON-serializable so the same struct backs both the
/// human stderr output and the `--json` machine output.
#[derive(Debug, Clone, Serialize)]
pub struct IndexStats {
    /// Total chunk files discovered in the legacy card archive after the
    /// `project` filter has been applied.
    pub chunks_total: usize,
    /// Number of chunks actually fed to the embedder. Capped by `sample`
    /// from the caller; equals `chunks_total` when `sample == 0`.
    pub chunks_sampled: usize,
    /// Successful embedding computations. Lower than `chunks_sampled`
    /// when individual reads or embeds fail; failures are tracked
    /// separately in `embed_errors`.
    pub embeddings_computed: usize,
    /// Per-chunk read or embed failures encountered during the pass.
    pub embed_errors: usize,
    /// Output dimension of the resolved embedding model (informational
    /// for the operator; the persistent Lance schema will lock to this).
    pub dimension: Option<usize>,
    /// Resolved model identifier (e.g. `"F2LLM-v2-0.6B.Q4_K_M.gguf"`).
    pub model_id: Option<String>,
    /// Resolved embedding profile (`base` / `dev` / `premium`).
    pub model_profile: Option<String>,
    /// Optional fallback reason set when the embedder cannot load.
    pub fallback_reason: Option<String>,
    /// Wall-clock time of the dry-run pass (excluding store scan).
    pub elapsed_ms: u128,
    /// `true` for [`dry_run_index`] (probe-only). `false` for
    /// [`write_index`] (persistent build).
    pub dry_run: bool,
    /// Filesystem path of the materialized index, when [`write_index`]
    /// produced one. `None` for `dry_run_index`. Public so callers can
    /// echo it back to the operator after a build.
    pub index_path: Option<PathBuf>,
    /// Number of already-materialized embeddings reused from a surviving
    /// `<index>.tmp` checkpoint during a resumed full build.
    pub resumed_embeddings: usize,
    /// Checkpoint path used for resume, when a full build continued from
    /// an existing temporary index instead of truncating it.
    pub resume_tmp_path: Option<PathBuf>,
}

/// Report for deriving one project-scoped semantic bucket from the
/// cross-project `_all` bucket without re-embedding.
#[derive(Debug, Clone, Serialize)]
pub struct DerivedProjectIndexStats {
    pub project: String,
    pub source_index_path: PathBuf,
    pub index_path: PathBuf,
    pub entries_written: usize,
    pub elapsed_ms: u128,
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
struct DerivedProjectIndexWriter {
    project: String,
    source_index_path: PathBuf,
    index_path: PathBuf,
    tmp_path: PathBuf,
    final_tmp_path: PathBuf,
    writer: std::io::BufWriter<std::fs::File>,
    source_header: IndexHeader,
    entries_written: usize,
    started: Instant,
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
impl DerivedProjectIndexWriter {
    fn create(
        project: &str,
        source_index_path: &Path,
        source_header: &IndexHeader,
    ) -> Result<Self> {
        use std::fs;
        use std::io::Write;

        let index_path = index_path(Some(project))?;
        if source_index_path == index_path {
            anyhow::bail!(
                "source and target index paths are identical: {}",
                index_path.display()
            );
        }
        let Some(parent) = index_path.parent() else {
            anyhow::bail!("index path has no parent: {}", index_path.display());
        };
        fs::create_dir_all(parent)
            .with_context(|| format!("create derived project index dir: {}", parent.display()))?;

        let tmp_path = index_path.with_extension("ndjson.tmp");
        let final_tmp_path = index_path.with_extension("ndjson.commit.tmp");
        let _ = fs::remove_file(&tmp_path);
        let _ = fs::remove_file(&final_tmp_path);

        let tmp = crate::sanitize::create_file_validated(&tmp_path)
            .with_context(|| format!("create derived project tmp index: {}", tmp_path.display()))?;
        let mut writer = std::io::BufWriter::new(tmp);
        writeln!(
            writer,
            "{}",
            serde_json::to_string(&IndexHeader {
                schema_version: source_header.schema_version.clone(),
                model_id: source_header.model_id.clone(),
                model_profile: source_header.model_profile.clone(),
                dimension: source_header.dimension,
                generated_at: chrono::Utc::now().to_rfc3339(),
                entry_count: 0,
            })?
        )
        .with_context(|| format!("write placeholder derived header: {}", tmp_path.display()))?;

        Ok(Self {
            project: project.to_string(),
            source_index_path: source_index_path.to_path_buf(),
            index_path,
            tmp_path,
            final_tmp_path,
            writer,
            source_header: source_header.clone(),
            entries_written: 0,
            started: Instant::now(),
        })
    }

    fn write_row(&mut self, line: &str) -> Result<()> {
        use std::io::Write;

        writeln!(self.writer, "{line}")
            .with_context(|| format!("write derived project row: {}", self.tmp_path.display()))?;
        self.entries_written += 1;
        Ok(())
    }

    fn cleanup_tmp(&self) {
        let _ = std::fs::remove_file(&self.tmp_path);
        let _ = std::fs::remove_file(&self.final_tmp_path);
    }

    fn finalize(self) -> Result<DerivedProjectIndexStats> {
        use std::fs;
        use std::io::Write;

        let Self {
            project,
            source_index_path,
            index_path,
            tmp_path,
            final_tmp_path,
            mut writer,
            source_header,
            entries_written,
            started,
        } = self;

        writer
            .flush()
            .with_context(|| format!("flush derived project tmp index: {}", tmp_path.display()))?;
        drop(writer);

        if entries_written == 0 {
            let _ = fs::remove_file(&tmp_path);
            anyhow::bail!(
                "no entries for project `{project}` found in {}",
                source_index_path.display()
            );
        }

        let truthful_header = IndexHeader {
            schema_version: source_header.schema_version,
            model_id: source_header.model_id,
            model_profile: source_header.model_profile,
            dimension: source_header.dimension,
            generated_at: chrono::Utc::now().to_rfc3339(),
            entry_count: entries_written,
        };
        rewrite_index_with_truthful_header(&tmp_path, &final_tmp_path, &truthful_header)
            .with_context(|| format!("rewrite derived project header: {}", tmp_path.display()))?;
        let _ = fs::remove_file(&tmp_path);
        fs::rename(&final_tmp_path, &index_path).with_context(|| {
            format!(
                "commit derived project index: {} -> {}",
                final_tmp_path.display(),
                index_path.display()
            )
        })?;

        Ok(DerivedProjectIndexStats {
            project,
            source_index_path,
            index_path,
            entries_written,
            elapsed_ms: started.elapsed().as_millis(),
        })
    }
}

/// One row of the persistent NDJSON-backed index.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexEntry {
    /// Stable id for this chunk (filesystem-safe slug derived from the
    /// chunk path).
    pub id: String,
    /// Project bucket the chunk belongs to (canonical lowercase).
    pub project: String,
    /// Agent label (`claude` / `codex` / `gemini` / ...).
    pub agent: String,
    /// Compact date (`YYYYMMDD`) the chunk was emitted for.
    pub date: String,
    /// Absolute path to the chunk markdown file.
    pub path: PathBuf,
    /// Canonical corpus kind (`conversations`, `plans`, `reports`, `other`).
    #[serde(default)]
    pub kind: String,
    /// Source session id when known.
    #[serde(default)]
    pub session_id: String,
    /// Timeline frame kind (`user_msg`, `agent_reply`, `internal_thought`, `tool_call`).
    #[serde(default)]
    pub frame_kind: Option<String>,
    /// Working directory when captured by the extractor.
    #[serde(default)]
    pub cwd: Option<String>,
    /// Embedding vector. Dimension is implied by the resolved model
    /// (recorded in the per-file header — see [`IndexHeader`]).
    pub embedding: Vec<f32>,
}

/// First-line header of the NDJSON index file. Captures schema and model
/// metadata so a query can reject mismatched-dimension queries before
/// touching any vectors.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexHeader {
    pub schema_version: String,
    pub model_id: String,
    pub model_profile: String,
    pub dimension: usize,
    pub generated_at: String,
    pub entry_count: usize,
}

/// Single semantic-search hit with its cosine score.
#[derive(Debug, Clone, Serialize)]
pub struct QueryHit {
    pub id: String,
    pub project: String,
    pub agent: String,
    pub date: String,
    pub path: PathBuf,
    pub kind: String,
    pub session_id: String,
    pub frame_kind: Option<String>,
    pub cwd: Option<String>,
    /// Cosine similarity in `[-1.0, 1.0]`. Higher = more similar.
    pub score: f32,
}

impl IndexStats {
    /// Project the embedder load time and per-chunk embedding cost into
    /// an ETA for indexing the full corpus, in seconds. Returns `None`
    /// when there is not enough signal to estimate (zero embeddings or
    /// zero elapsed time).
    pub fn full_index_eta_secs(&self) -> Option<u64> {
        if self.embeddings_computed == 0 || self.elapsed_ms == 0 {
            return None;
        }
        let per_ms = self.elapsed_ms as f64 / self.embeddings_computed.max(1) as f64;
        let total_ms = per_ms * self.chunks_total.max(1) as f64;
        Some((total_ms / 1000.0).ceil() as u64)
    }
}

/// Sample the legacy card archive, embed up to `sample` chunks, return stats.
///
/// `sample == 0` means "embed every discovered chunk" (the operator
/// signals they want a full ETA, not a quick smoke test).
pub fn dry_run_index(project: Option<&str>, sample: usize) -> Result<IndexStats> {
    let started = Instant::now();
    let mut stats = IndexStats {
        chunks_total: 0,
        chunks_sampled: 0,
        embeddings_computed: 0,
        embed_errors: 0,
        dimension: None,
        model_id: None,
        model_profile: None,
        fallback_reason: None,
        elapsed_ms: 0,
        dry_run: true,
        index_path: None,
        resumed_embeddings: 0,
        resume_tmp_path: None,
    };

    let root = crate::aicx_home::ensure()?;
    let files = live_index_files(&root, project)?;
    stats.chunks_total = files.len();

    // `sample` is consumed inside the embedder-enabled cfg branch below;
    // bind it to `_` here so the no-embedder build does not warn about an
    // unused argument while keeping the public signature stable.
    let _ = sample;

    if files.is_empty() {
        stats.elapsed_ms = started.elapsed().as_millis();
        Ok(stats)
    } else {
        #[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
        {
            stats.fallback_reason =
                Some("native-embedder feature not compiled in this binary".to_string());
            stats.elapsed_ms = started.elapsed().as_millis();
            Ok(stats)
        }

        #[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
        {
            run_native_pass(&files, sample, &mut stats);
            stats.elapsed_ms = started.elapsed().as_millis();
            Ok(stats)
        }
    }
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn run_native_pass(
    files: &[crate::legacy_archive::StoredContextFile],
    sample: usize,
    stats: &mut IndexStats,
) {
    let mut engine = match crate::embedder::EmbeddingEngine::new() {
        Ok(engine) => engine,
        Err(err) => {
            stats.fallback_reason =
                Some(format!("semantic embedder unavailable (optional): {err}"));
            return;
        }
    };

    let info = engine.info().clone();
    stats.dimension = Some(info.dimension);
    stats.model_id = Some(info.model_id.clone());
    stats.model_profile = Some(info.profile.to_string());

    let cap = if sample == 0 {
        files.len()
    } else {
        sample.min(files.len())
    };

    let batch_size = engine.embed_batch_size();
    for (start, end) in embed_batch_spans(cap, batch_size) {
        let mut prefixes = Vec::with_capacity(end - start);
        for stored in &files[start..end] {
            stats.chunks_sampled += 1;
            match crate::sanitize::read_to_string_validated(&stored.path) {
                Ok(content) => {
                    prefixes.push(take_prefix_bytes(&content, DEFAULT_EMBED_PREFIX_BYTES));
                }
                Err(_) => stats.embed_errors += 1,
            }
        }

        for result in embed_batch_with_fallback(&mut engine, &prefixes) {
            match result {
                Ok(_) => stats.embeddings_computed += 1,
                Err(_) => stats.embed_errors += 1,
            }
        }
    }
}

// ============================================================================
// Iter 3 — persistent NDJSON-backed index
// ============================================================================

const INDEX_SCHEMA_VERSION: &str = "1.0";
const INDEX_FILE_NAME: &str = "embeddings.ndjson";
const CONTEXT_CORPUS_INDEX_FILE_NAME: &str = "context-corpus.embeddings.ndjson";
const INDEX_DIR_NAME: &str = "indexed";
const ALL_BUCKET_NAME: &str = "_all";

// Index integrity thresholds for `query_index` scan.
//
// A live tail can race with a query and produce a single truncated line at
// the tip; tolerating one corrupt row in a healthy index keeps queries
// answering. But when the corrupt ratio crosses `CORRUPT_RATE_FAIL_FAST` on
// an index large enough for the ratio to be meaningful
// (`CORRUPT_MIN_SAMPLE`), we surface a fail-fast error with a recovery hint
// instead of silently degrading recall.
const CORRUPT_RATE_FAIL_FAST: f64 = 0.05;
const CORRUPT_MIN_SAMPLE: usize = 20;
const CORRUPT_WARN_HEAD: usize = 5;

/// Resolve the on-disk path of the persistent vector index for a given
/// project bucket. When `project == None`, returns the cross-project
/// `_all` bucket path so an operator can index every chunk in one file.
pub fn index_path(project: Option<&str>) -> Result<PathBuf> {
    let base = crate::aicx_home::ensure()?;
    Ok(index_path_for(&base, project))
}

pub(crate) fn index_path_for(base: &Path, project: Option<&str>) -> PathBuf {
    // Keep the vector index inside the operator-owned AICX home so build,
    // status, and search all agree.
    let index_root = base.join(INDEX_DIR_NAME);
    index_root
        .join(index_bucket_name(project))
        .join(INDEX_FILE_NAME)
}

pub fn context_corpus_index_path(project: Option<&str>) -> Result<PathBuf> {
    Ok(index_path(project)?.with_file_name(CONTEXT_CORPUS_INDEX_FILE_NAME))
}

pub fn index_bucket_name(project: Option<&str>) -> String {
    let bucket = project.unwrap_or(ALL_BUCKET_NAME);
    // Sanitize project bucket for filesystem (canonical lowercase per
    // canonical_project_slug invariant + replace path separators).
    bucket
        .chars()
        .map(|c| match c {
            '/' | '\\' => '_',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// Subdirectory of the hybrid root holding one directory per build generation.
pub(crate) const HYBRID_GENERATIONS_DIR_NAME: &str = "generations";
/// Pointer file at the hybrid root naming the published generation directory.
/// Written last (tmp + atomic rename), so an interrupted build never becomes
/// current — see [`resolve_hybrid_generation_dir`].
const HYBRID_CURRENT_POINTER_FILE_NAME: &str = "CURRENT";
pub(crate) mod generations;

/// Root of the hybrid retrieval area for a project bucket
/// (`indexed/<bucket>/hybrid`). Generations live below it; legacy pre-
/// stores keep their artifacts directly at this root.
pub fn hybrid_root_dir(project: Option<&str>) -> Result<PathBuf> {
    let path = index_path(project)?;
    path.parent()
        .map(|parent| parent.join("hybrid"))
        .ok_or_else(|| anyhow::anyhow!("index path has no parent: {}", path.display()))
}

/// Hybrid root under an explicitly supplied AICX home.
///
/// Callers that already hold a home (tests against a fixture root, or any
/// code path threading `aicx_home` through) must not fall back to the
/// ambient one — that silently reads the operator's real index instead of
/// the home they were handed.
pub(crate) fn hybrid_root_dir_at(base: &Path, project: Option<&str>) -> Result<PathBuf> {
    let path = index_path_for(base, project);
    path.parent()
        .map(|parent| parent.join("hybrid"))
        .ok_or_else(|| anyhow::anyhow!("index path has no parent: {}", path.display()))
}

/// Directory holding the published hybrid generation's artifacts
/// (`manifest.json`, mmap dense payload, Tantivy lexical index).
///
/// Resolves the `CURRENT` pointer to `generations/<name>`; when the pointer is
/// absent or invalid this falls back to the hybrid root itself, which is the
/// legacy dual-file layout kept readable as migration input only.
pub fn hybrid_index_dir(project: Option<&str>) -> Result<PathBuf> {
    Ok(resolve_hybrid_generation_dir(&hybrid_root_dir(project)?))
}

/// Pure current-generation resolution over a hybrid root directory.
///
/// Fail-closed contract: only a pointer naming an existing, path-safe
/// directory under `generations/` redirects readers. Every corrupt state —
/// missing pointer, empty or traversal-shaped name, missing target — resolves
/// to the legacy root, so a failed or interrupted build can never alter
/// current-generation resolution.
pub fn resolve_hybrid_generation_dir(hybrid_root: &Path) -> PathBuf {
    current_target(hybrid_root)
        .ok()
        .flatten()
        .filter(|dir| dir.is_dir() && !dir.is_symlink())
        .unwrap_or_else(|| hybrid_root.to_path_buf())
}

// Read the pointer independently of target existence. A retired target is
// distinguishable from a missing pointer (the legacy unversioned layout).
fn current_name(root: &Path) -> Result<Option<String>> {
    let path = root.join(HYBRID_CURRENT_POINTER_FILE_NAME);
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    anyhow::ensure!(
        meta.is_file() && meta.len() <= 129,
        "damaged CURRENT pointer"
    );
    let raw = crate::sanitize::read_to_string_validated(&path)?;
    let parent = root.join(HYBRID_GENERATIONS_DIR_NAME);
    anyhow::ensure!(
        (raw.trim().is_empty() || is_valid_generation_dir_name(raw.trim())) && !parent.is_symlink(),
        "damaged CURRENT pointer"
    );
    Ok(Some(raw.trim().to_owned()))
}

fn current_target(root: &Path) -> Result<Option<PathBuf>> {
    let Some(name) = current_name(root)? else {
        return Ok(None);
    };
    anyhow::ensure!(!name.is_empty(), "damaged CURRENT pointer");
    Ok(Some(root.join(HYBRID_GENERATIONS_DIR_NAME).join(name)))
}

/// Compare even broken publications under the admission lock. A link
/// destination is an opaque witness only, never a generation to open.
#[derive(PartialEq)]
pub(crate) enum BuildPointer {
    Name(String),
    Link(PathBuf),
    Zeroed(u64),
    Truncated(Option<String>, blake3::Hash),
}

pub(crate) fn build_base(
    root: &Path,
    full_rescan: bool,
) -> Result<(Option<BuildPointer>, Option<PinnedGeneration>)> {
    let path = root.join(HYBRID_CURRENT_POINTER_FILE_NAME);
    let name = match current_name(root) {
        Ok(name) => name,
        Err(error) => {
            let meta = path.symlink_metadata()?;
            if !root.join(HYBRID_GENERATIONS_DIR_NAME).is_symlink() {
                let broken = if meta.is_symlink() {
                    Some(BuildPointer::Link(path.read_link()?))
                } else if meta.is_file()
                    && crate::sanitize::read_to_string_validated(&path)
                        .is_ok_and(|text| !text.is_empty() && text.bytes().all(|b| b == 0))
                {
                    Some(BuildPointer::Zeroed(meta.len()))
                } else {
                    None
                };
                if broken.is_some() {
                    anyhow::ensure!(
                        full_rescan,
                        "damaged CURRENT pointer. Repair with `aicx index --full-rescan`"
                    );
                    return Ok((broken, None));
                }
            }
            return Err(error.context("cannot safely repair CURRENT automatically. Preserve the hybrid index directory, move it aside and rebuild with `aicx index`"));
        }
    };
    if let Some(target) = &name {
        if target.is_empty() {
            return Ok((name.map(BuildPointer::Name), None));
        }
        let dir = root.join(HYBRID_GENERATIONS_DIR_NAME).join(target);
        anyhow::ensure!(!dir.is_symlink(), "damaged CURRENT generation");
        let manifest = dir.join("manifest.json");
        anyhow::ensure!(!manifest.is_symlink(), "damaged CURRENT manifest");
        if !manifest.try_exists()? {
            return Ok((name.map(BuildPointer::Name), None));
        }
    }
    Ok((name.map(BuildPointer::Name), Some(pin_current(root)?)))
}

/// Holds the reader lease until all requested artifacts have been opened.
/// A legacy root is never a cleanup candidate and needs no lock.
#[derive(Debug)]
pub struct PinnedGeneration {
    directory: PathBuf,
    _lease: Option<std::fs::File>,
}

impl std::ops::Deref for PinnedGeneration {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.directory
    }
}

/// Retry only if CURRENT changed while opening. A stable bad pointer is
/// corruption and must never select an unrelated legacy store.
pub fn pin_current(root: &Path) -> Result<PinnedGeneration> {
    for _ in 0..8 {
        let Some(directory) = current_target(root)? else {
            return Ok(PinnedGeneration {
                directory: root.to_owned(),
                _lease: None,
            });
        };
        match generations::pin(&directory) {
            Ok(lease) => {
                anyhow::ensure!(
                    !directory.join("manifest.json").is_symlink(),
                    "damaged CURRENT manifest"
                );
                return Ok(PinnedGeneration {
                    directory,
                    _lease: Some(lease),
                });
            }
            Err(error) if current_target(root)?.as_ref() == Some(&directory) => {
                return Err(error.context("damaged CURRENT generation"));
            }
            Err(_) => continue,
        }
    }
    anyhow::bail!("CURRENT changed repeatedly while acquiring a reader lease")
}

pub(crate) fn pin_project(project: Option<&str>) -> Result<PinnedGeneration> {
    pin_current(&hybrid_root_dir(project)?)
}

fn is_valid_generation_dir_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// Filesystem-safe directory name for a generation id (`:` is invalid on
/// Windows; anything outside the safe set collapses to `-`).
fn generation_dir_name(generation_id: &str) -> String {
    let mut slug: String = generation_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    slug.truncate(96);
    slug
}

/// Atomically flip the `CURRENT` pointer to `generation_dir`. This is the
/// publish step: everything inside the generation directory — payloads first,
/// manifest last — is already durable before the pointer rename lands.
///
/// Downgrade gate: flipping CURRENT to a generation whose lexical schema is
/// provably older than the currently published one (or older than what this
/// binary writes) is refused with a typed conflict naming the incoming
/// writer. A mis-synced machine-local index dir thus surfaces as an explicit
/// error instead of silently corrupting search.
/// A usable semantic generation may likewise never be replaced by an incoming
/// generation without a valid dense payload. Reject the entire publication;
/// retaining an old generation must not claim the new corpus was admitted.
fn publish_hybrid_generation(hybrid_root: &Path, generation_dir: &Path) -> Result<u64> {
    let incoming_manifest_path = generation_dir.join("manifest.json");
    let incoming =
        aicx_retrieve::Manifest::read_from_path(&incoming_manifest_path).with_context(|| {
            format!(
                "refusing to publish a generation without a readable manifest: {}",
                incoming_manifest_path.display()
            )
        })?;
    incoming
        .validate_against(&incoming)
        .context("refusing an unsupported or incomplete incoming generation contract")?;
    incoming
        .ensure_lexical_schema_supported(aicx_retrieve::TANTIVY_SCHEMA_VERSION)
        .map_err(|err| anyhow::anyhow!(err))
        .context("refusing to publish a generation with drifted lexical schema")?;

    let published_dir = resolve_hybrid_generation_dir(hybrid_root);
    if published_dir != *generation_dir {
        if let Ok(published) =
            aicx_retrieve::Manifest::read_from_path(&published_dir.join("manifest.json"))
        {
            published.validate_against(&published)
                .context("CURRENT uses an unsupported generation contract; upgrade the writer instead of replacing it")?;
            if published.semantic_input_contract.is_some()
                && incoming.semantic_input_contract.is_none()
            {
                return Err(aicx_retrieve::RetrieveError::SemanticGenerationDowngrade {
                    current: published.generation_id,
                    incoming: incoming.generation_id.clone(),
                    writer: incoming.writer_label(),
                }
                .into());
            }
        }
        if generation_has_dense(&published_dir)
            && !generation_has_dense(generation_dir)
            && crate::source_index::read_embedding_pause(&incoming_manifest_path)?.is_none()
        {
            let published =
                aicx_retrieve::Manifest::read_from_path(&published_dir.join("manifest.json"))?;
            return Err(aicx_retrieve::RetrieveError::SemanticGenerationDowngrade {
                current: published.generation_id,
                incoming: incoming.generation_id.clone(),
                writer: incoming.writer_label(),
            }
            .into());
        }
        let published_manifest_path = published_dir.join("manifest.json");
        if let Ok(published) = aicx_retrieve::Manifest::read_from_path(&published_manifest_path)
            && let (Some(incoming_generation), Some(published_generation)) = (
                aicx_retrieve::lexical_schema_generation(&incoming.lexical_commit_id),
                aicx_retrieve::lexical_schema_generation(&published.lexical_commit_id),
            )
            && incoming_generation < published_generation
        {
            return Err(anyhow::anyhow!(
                aicx_retrieve::RetrieveError::LexicalSchemaDowngrade {
                    current: published.lexical_commit_id.clone(),
                    incoming: incoming.lexical_commit_id.clone(),
                    writer: incoming.writer_label(),
                }
            ))
            .context("refusing to downgrade the published CURRENT generation");
        }
    }

    let name = generation_dir
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "generation dir has no valid name: {}",
                generation_dir.display()
            )
        })?;
    // A prior crash may have switched CURRENT before removing its staging
    // marker. Promote that directory before it becomes a recovery copy.
    if published_dir != hybrid_root && published_dir != generation_dir {
        generations::mark_published(&published_dir)?;
    }
    let pointer = hybrid_root.join(HYBRID_CURRENT_POINTER_FILE_NAME);
    generations::require_write_space(hybrid_root, 4096)?;
    let pointer = crate::sanitize::validate_write_path(&pointer)?;
    crate::legacy_archive::atomic_write::atomic_write_private(
        &pointer,
        format!("{name}\n").as_bytes(),
    )
    .with_context(|| format!("publish generation pointer: {}", pointer.display()))?;
    #[cfg(unix)]
    {
        let root = crate::sanitize::validate_dir_path(hybrid_root)?;
        std::fs::OpenOptions::new()
            .read(true)
            .open(root)?
            .sync_all()?;
    }
    generations::mark_published(generation_dir)?;
    // Pointer is durable. Prune is best-effort: a leftover dir is disk waste,
    // not a search-correctness failure.
    let cleanup = generations::report_cleanup(generations::prune(hybrid_root));
    cleanup.require_searchable()?;
    Ok(cleanup.freed_bytes)
}

pub(crate) fn resume_source_candidate(
    root: &Path,
    chunks: &[aicx_retrieve::ChunkRef],
    source_fingerprint: &str,
    policy_fingerprint: Option<&str>,
    semantic: Option<(&aicx_retrieve::EmbedderFingerprint, &str, usize)>,
) -> Result<Option<(generations::Candidate, aicx_retrieve::Manifest)>> {
    let _publication = crate::locks::acquire_exclusive(crate::locks::lance_lock_path()?)?;
    let projection = generations::projection_digest(chunks)?;
    generations::resume_candidate(
        root,
        Some(&projection),
        source_candidate_matches(
            chunks.len(),
            source_fingerprint,
            policy_fingerprint,
            semantic,
        ),
    )
}

pub(crate) fn has_matching_source_candidate(
    root: &Path,
    chunks: &[aicx_retrieve::ChunkRef],
    source_fingerprint: &str,
    policy_fingerprint: &str,
    semantic: (&aicx_retrieve::EmbedderFingerprint, &str, usize),
) -> Result<bool> {
    let projection = generations::projection_digest(chunks)?;
    generations::find_candidate(
        root,
        &projection,
        source_candidate_matches(
            chunks.len(),
            source_fingerprint,
            Some(policy_fingerprint),
            Some(semantic),
        ),
    )
}

fn source_candidate_matches<'a>(
    lexical_count: usize,
    source_fingerprint: &str,
    policy_fingerprint: Option<&'a str>,
    semantic: Option<(&'a aicx_retrieve::EmbedderFingerprint, &'a str, usize)>,
) -> impl Fn(&aicx_retrieve::Manifest) -> bool + 'a {
    let source_hash = aicx_retrieve::source_hash_blake3(source_fingerprint);
    move |manifest| {
        manifest.build_id == crate::BUILD_VERSION
            && manifest.source_hash_blake3 == source_hash
            && manifest.source_policy_fingerprint.as_deref() == policy_fingerprint
            && manifest.source_chunk_count == lexical_count
            && manifest.lexical_doc_count == lexical_count
            && match semantic {
                Some((fp, contract, dense_count)) => {
                    manifest.semantic_input_contract.as_deref() == Some(contract)
                        && manifest.dense_count == dense_count
                        && manifest.embedder_model == fp.model
                        && manifest.embedder_url_hash == fp.url_hash
                        && manifest.embedder_dim == fp.dim
                        && manifest.embedder_distance == fp.distance
                }
                None => manifest.semantic_input_contract.is_none() && manifest.dense_count == 0,
            }
    }
}

pub(crate) fn discard_staged_generations(root: &Path) -> Result<()> {
    let _publication = crate::locks::acquire_exclusive(crate::locks::lance_lock_path()?)?;
    generations::resume_candidate(root, None, |_| false)?;
    Ok(())
}

pub(crate) fn publish_resumed_generation(
    root: &Path,
    (candidate, manifest): (generations::Candidate, aicx_retrieve::Manifest),
    validate: impl FnOnce((&aicx_retrieve::Manifest, &Path)) -> Result<()>,
) -> Result<(aicx_retrieve::Manifest, u64)> {
    validate((&manifest, &candidate))?;
    let freed = publish_hybrid_generation(root, &candidate)?;
    eprintln!("aicx: resumed verified generation {}", candidate.display());
    Ok((manifest, freed))
}

fn generation_has_dense(dir: &Path) -> bool {
    let Ok(manifest) = aicx_retrieve::Manifest::read_from_path(&dir.join("manifest.json")) else {
        return false;
    };
    manifest.open_dense_payload(dir).is_ok()
}

/// Carry a validated dense mmap into a lexical generation of the same corpus.
/// A changed corpus must be rebuilt semantically before it can replace a
/// usable semantic generation. Never relabel old vectors as the new corpus.
fn carry_forward_dense_artifacts(
    previous_dir: &Path,
    dest_dir: &Path,
    manifest: &mut aicx_retrieve::Manifest,
) -> Result<()> {
    if previous_dir == dest_dir || !generation_has_dense(previous_dir) {
        return Ok(());
    }
    let Ok(previous) = aicx_retrieve::Manifest::read_from_path(&previous_dir.join("manifest.json"))
    else {
        return Ok(());
    };
    // Retention protects the old dense generation independently. Only carry
    // it into CURRENT when its corpus binding matches the new lexical build.
    if previous.source_hash_blake3 != manifest.source_hash_blake3
        || previous.source_chunk_count != manifest.source_chunk_count
        || previous.lexical_doc_count != manifest.lexical_doc_count
        || previous.open_dense_payload(previous_dir).is_err()
    {
        return Ok(());
    }
    let src = previous_dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME);
    let dst = dest_dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME);
    use std::io::{Read, Write};
    let mut source = crate::sanitize::open_file_validated(&src)?;
    let mut dest = crate::sanitize::create_file_validated(&dst)?;
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        let count = source.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        generations::require_write_space(dest_dir, count as u64)?;
        dest.write_all(&buffer[..count])?;
    }
    dest.sync_all()?;
    manifest.dense_count = previous.dense_count;
    manifest.schema_version.clone_from(&previous.schema_version);
    manifest.dense_payload_blake3 = previous.dense_payload_blake3.clone();
    manifest.semantic_input_contract = previous.semantic_input_contract.clone();
    manifest.source_policy_fingerprint = previous.source_policy_fingerprint.clone();
    manifest.dense_kind = previous.dense_kind;
    manifest.embedder_model = previous.embedder_model;
    manifest.embedder_url_hash = previous.embedder_url_hash;
    manifest.embedder_dim = previous.embedder_dim;
    manifest.embedder_distance = previous.embedder_distance;
    Ok(())
}

/// Whether CURRENT already represents the same catalog/source fingerprint.
///
/// A matching source hash plus a readable current lexical schema is enough.
/// Carried dense from a previous generation does not force a republish.
pub fn source_lexical_generation_matches(source_fingerprint: &str) -> Result<bool> {
    source_lexical_generation_matches_at(&hybrid_root_dir(None)?, source_fingerprint)
}

pub(crate) fn source_lexical_generation_matches_at(
    root: &Path,
    source_fingerprint: &str,
) -> Result<bool> {
    use aicx_retrieve::LexicalIndex;

    let generation = pin_current(root)?;
    let path = generation.join("manifest.json");
    if !path.is_file() {
        return Ok(false);
    }
    let manifest = match aicx_retrieve::Manifest::read_from_path(&path) {
        Ok(manifest) => manifest,
        Err(_) => return Ok(false),
    };
    if manifest.source_hash_blake3 != aicx_retrieve::source_hash_blake3(source_fingerprint) {
        return Ok(false);
    }

    // A matching source hash is insufficient after a lexical schema change:
    // otherwise CURRENT can short-circuit forever while lacking the folded
    // shadow fields. Open the committed artifact through the current adapter;
    // missing fields fail closed and force the supported generation rebuild.
    let Some(generation_dir) = path.parent() else {
        return Ok(false);
    };
    if !generation_dir
        .join(aicx_retrieve::TANTIVY_INDEX_DIR)
        .join("meta.json")
        .is_file()
    {
        return Ok(false);
    }
    let lexical = match aicx_retrieve::TantivyAdapter::open_existing(generation_dir.to_path_buf()) {
        Ok(lexical) => lexical,
        Err(_) => return Ok(false),
    };
    Ok(
        lexical.schema_version() == aicx_retrieve::TANTIVY_SCHEMA_VERSION
            && lexical.doc_count() == manifest.lexical_doc_count
            && manifest
                .lexical_commit_id
                .starts_with(aicx_retrieve::TANTIVY_SCHEMA_VERSION),
    )
}

pub fn current_lexical_doc_count() -> Result<Option<usize>> {
    let generation = pin_project(None)?;
    let path = generation.join("manifest.json");
    if !path.is_file() {
        return Ok(None);
    }
    Ok(Some(
        aicx_retrieve::Manifest::read_from_path(&path)?.lexical_doc_count,
    ))
}

/// Read all committed lexical chunks directly from the CURRENT generation.
pub fn current_lexical_chunks() -> Result<Vec<aicx_retrieve::ChunkRef>> {
    current_lexical_chunks_at(&hybrid_root_dir(None)?)
}

pub(crate) fn current_lexical_chunks_at(root: &Path) -> Result<Vec<aicx_retrieve::ChunkRef>> {
    let generation = pin_current(root)?;
    let path = generation.join("manifest.json");
    let Some(generation_dir) = path.parent() else {
        anyhow::bail!("no generation dir for manifest at {}", path.display());
    };
    let lexical = aicx_retrieve::TantivyAdapter::open_existing(generation_dir.to_path_buf())?;
    lexical.read_all_chunks()
}

/// Publish one lexical-only CURRENT generation directly from source extracts.
///
/// Matching validated dense vectors are carried forward. When a usable dense
/// generation already exists, source drift refuses the whole refresh until
/// `aicx index --semantic` can publish both lanes for the new corpus.
/// No embeddings NDJSON or brute-force twin is emitted.
pub fn publish_source_lexical_generation(
    chunks: &[aicx_retrieve::ChunkRef],
    source_fingerprint: &str,
) -> Result<aicx_retrieve::Manifest> {
    publish_source_lexical_generation_with_policy(chunks, source_fingerprint, None)
}

/// Source builders supply the policy used to project their input; legacy
/// callers may omit it, but cannot claim source-snapshot admission evidence.
pub fn publish_source_lexical_generation_with_policy(
    chunks: &[aicx_retrieve::ChunkRef],
    source_fingerprint: &str,
    policy_fingerprint: Option<&str>,
) -> Result<aicx_retrieve::Manifest> {
    publish_source_lexical_generation_checked(
        chunks,
        source_fingerprint,
        policy_fingerprint,
        false,
        None,
        None,
        |(manifest, _)| {
            if policy_fingerprint.is_some() {
                anyhow::ensure!(
                    crate::source_index::generation_freshness(manifest) == "current",
                    "source corpus or privacy policy changed before lexical generation admission; CURRENT retained; retry index"
                );
            }
            Ok(())
        },
    ).map(|(manifest, _)| manifest)
}

pub(crate) fn publish_source_lexical_generation_checked(
    chunks: &[aicx_retrieve::ChunkRef],
    source_fingerprint: &str,
    policy_fingerprint: Option<&str>,
    full_rescan: bool,
    reused: Option<&std::collections::BTreeSet<String>>,
    source_output: Option<&mut crate::source_index::SourceOutput<'_>>,
    validate: impl FnOnce((&aicx_retrieve::Manifest, &Path)) -> Result<()>,
) -> Result<(aicx_retrieve::Manifest, u64)> {
    use aicx_retrieve::{LexicalIndex, Manifest, TantivyAdapter};

    if chunks.is_empty() {
        anyhow::bail!("cannot publish an empty source lexical generation");
    }
    let hybrid_root = hybrid_root_dir(None)?;
    let (pointer, previous_dir) = build_base(&hybrid_root, full_rescan)?;
    if let Some(dir) = &previous_dir
        && let Ok(previous) = Manifest::read_from_path(&dir.join("manifest.json"))
        && previous.open_dense_payload(dir).is_ok()
        && (previous.source_hash_blake3 != aicx_retrieve::source_hash_blake3(source_fingerprint)
            || previous.source_chunk_count != chunks.len()
            || previous.lexical_doc_count != chunks.len())
    {
        // Refuse before building a quarantined lexical index. The final pointer
        // gate independently protects every writer and failed dense copies.
        return Err(aicx_retrieve::RetrieveError::SemanticGenerationDowngrade {
            current: previous.generation_id,
            incoming: "lexical-only source refresh".to_string(),
            writer: crate::BUILD_VERSION.to_string(),
        }
        .into());
    }
    if policy_fingerprint.is_some()
        && (pointer.is_none() || previous_dir.is_some())
        && let Some(candidate) = resume_source_candidate(
            &hybrid_root,
            chunks,
            source_fingerprint,
            policy_fingerprint,
            None,
        )?
    {
        if let Some(output) = source_output {
            output.admit(&hybrid_root, 0, 0, 0)?;
        }
        return publish_resumed_generation(&hybrid_root, candidate, validate);
    }
    let lexical_bytes = generations::lexical_build_bytes(&hybrid_root, chunks, reused)?;
    let copied_dense = previous_dir
        .as_ref()
        .and_then(|dir| {
            std::fs::metadata(dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME)).ok()
        })
        .map_or(0, |metadata| metadata.len());
    let generation_bytes = lexical_bytes.saturating_add(copied_dense);
    if let Some(output) = source_output {
        output.admit(&hybrid_root, generation_bytes, 0, 0)?;
    } else {
        generations::require_space(&hybrid_root, generation_bytes)?;
    }
    let generation_dir = hybrid_root
        .join(HYBRID_GENERATIONS_DIR_NAME)
        .join(generation_dir_name(&Manifest::fresh_generation_id()));
    let projection = generations::projection_digest(chunks)?;
    let _candidate = generations::Candidate::create(&generation_dir, &projection)?;

    let started = Manifest::now_utc();
    let mut lexical = TantivyAdapter::new(generation_dir.clone())?;
    let target = generation_dir.clone();
    lexical.set_write_check(move |bytes| generations::require_write_space(&target, bytes));
    let commit = lexical.build(chunks)?;
    let lexical_docs = lexical.doc_count();
    drop(lexical);
    let completed = Manifest::now_utc();
    let mut manifest = Manifest {
        schema_version: "2.0".to_string(),
        generation_id: Manifest::fresh_generation_id(),
        writer_version: env!("CARGO_PKG_VERSION").to_string(),
        build_id: crate::BUILD_VERSION.to_string(),
        source_chunk_count: chunks.len(),
        semantic_input_contract: None,
        source_policy_fingerprint: policy_fingerprint.map(str::to_string),
        dense_payload_blake3: None,
        dense_payload_identity: None,
        source_hash_blake3: aicx_retrieve::source_hash_blake3(source_fingerprint),
        embedder_model: "optional".to_string(),
        embedder_url_hash: "not_built".to_string(),
        embedder_dim: 0,
        embedder_distance: "cosine".to_string(),
        dense_count: 0,
        dense_kind: "optional_not_built".to_string(),
        lexical_commit_id: commit.0,
        lexical_doc_count: lexical_docs,
        build_started_at: started,
        build_completed_at: completed,
        build_wall_seconds: completed
            .signed_duration_since(started)
            .num_seconds()
            .max(0) as u64,
        fusion_algorithm: "rrf".to_string(),
        fusion_k: aicx_retrieve::RRF_K_DEFAULT,
    };
    if let Some(dir) = previous_dir {
        generations::require_space(&generation_dir, copied_dense)?;
        carry_forward_dense_artifacts(&dir, &generation_dir, &mut manifest)?;
    }
    manifest.write_to_path(&generation_dir.join("manifest.json"))?;
    validate((&manifest, &generation_dir))?;
    let freed = publish_hybrid_generation(&hybrid_root, &generation_dir)?;
    Ok((manifest, freed))
}

/// Publish CURRENT with lexical Tantivy **and** one dense mmap payload.
///
/// Opt-in path for `aicx index --semantic`. Atomic generation: write
/// generation dir → lexical + dense → manifest last → CURRENT flip.
pub fn publish_source_hybrid_generation(
    chunks: &[aicx_retrieve::ChunkRef],
    dense_chunks: &[aicx_retrieve::DenseChunkRef],
    source_fingerprint: &str,
    fingerprint: &aicx_retrieve::EmbedderFingerprint,
) -> Result<aicx_retrieve::Manifest> {
    publish_source_hybrid_generation_with_contract(
        chunks,
        dense_chunks,
        source_fingerprint,
        fingerprint,
        None,
        None,
    )
}

pub fn publish_source_hybrid_generation_with_contract(
    chunks: &[aicx_retrieve::ChunkRef],
    dense_chunks: &[aicx_retrieve::DenseChunkRef],
    source_fingerprint: &str,
    fingerprint: &aicx_retrieve::EmbedderFingerprint,
    input_contract: Option<&str>,
    policy_fingerprint: Option<&str>,
) -> Result<aicx_retrieve::Manifest> {
    publish_source_hybrid_generation_checked(
        chunks,
        dense_chunks.iter().map(Ok),
        source_fingerprint,
        fingerprint,
        input_contract,
        policy_fingerprint,
        |(manifest, _)| {
            if input_contract.is_some() {
                anyhow::ensure!(
                    crate::source_index::generation_freshness(manifest) == "current",
                    "source corpus or privacy policy changed before generation admission; CURRENT retained; retry aicx index --semantic"
                );
            }
            Ok(())
        },
    ).map(|(manifest, _)| manifest)
}

pub(crate) fn publish_source_hybrid_generation_checked<
    T: std::borrow::Borrow<aicx_retrieve::DenseChunkRef>,
>(
    chunks: &[aicx_retrieve::ChunkRef],
    dense_rows: impl ExactSizeIterator<Item = Result<T>>,
    source_fingerprint: &str,
    fingerprint: &aicx_retrieve::EmbedderFingerprint,
    input_contract: Option<&str>,
    policy_fingerprint: Option<&str>,
    validate: impl FnOnce((&aicx_retrieve::Manifest, &Path)) -> Result<()>,
) -> Result<(aicx_retrieve::Manifest, u64)> {
    publish_source_hybrid_generation_with_pause(
        chunks,
        dense_rows,
        source_fingerprint,
        fingerprint,
        input_contract,
        policy_fingerprint,
        None,
        validate,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn publish_source_hybrid_generation_with_pause<
    T: std::borrow::Borrow<aicx_retrieve::DenseChunkRef>,
>(
    chunks: &[aicx_retrieve::ChunkRef],
    dense_rows: impl ExactSizeIterator<Item = Result<T>>,
    source_fingerprint: &str,
    fingerprint: &aicx_retrieve::EmbedderFingerprint,
    input_contract: Option<&str>,
    policy_fingerprint: Option<&str>,
    pause: Option<&crate::source_index::EmbeddingPause>,
    validate: impl FnOnce((&aicx_retrieve::Manifest, &Path)) -> Result<()>,
) -> Result<(aicx_retrieve::Manifest, u64)> {
    use aicx_retrieve::{
        HybridIndex, Manifest, MmapDenseAdapter, ReciprocalRankFusion, TantivyAdapter,
    };

    if chunks.is_empty() {
        anyhow::bail!("cannot publish an empty source hybrid generation");
    }
    if fingerprint.dim == 0 {
        anyhow::bail!("embedder dimension must be non-zero for --semantic publish");
    }
    let started = Manifest::now_utc();
    let timer = std::time::Instant::now();
    let lexical_ids: std::collections::HashSet<_> = chunks.iter().map(|c| c.id.as_str()).collect();
    let count = dense_rows.len();

    let hybrid_root = hybrid_root_dir(None)?;
    let generation_dir = hybrid_root
        .join(HYBRID_GENERATIONS_DIR_NAME)
        .join(generation_dir_name(&Manifest::fresh_generation_id()));
    generations::require_write_space(&generation_dir, 1024 * 1024)?;
    let projection = generations::projection_digest(chunks)?;
    let _candidate = generations::Candidate::create(&generation_dir, &projection)?;
    let manifest = (|| -> Result<_> {
        let mut covered = std::collections::HashSet::new();
        let mut dense_ids = std::collections::HashSet::new();
        let dense_rows = dense_rows.enumerate().map(|(idx, row)| {
            let row = row?;
            let dense = row.borrow();
            let parent = dense
                .chunk
                .metadata
                .get("parent_chunk_id")
                .and_then(|v| v.as_str())
                .unwrap_or(&dense.chunk.id);
            let parent = lexical_ids
                .get(parent)
                .context("dense passage refers to an absent lexical session")?;
            anyhow::ensure!(
                dense_ids.insert(dense.chunk.id.clone()),
                "duplicate dense passage identity"
            );
            covered.insert(*parent);
            anyhow::ensure!(
                dense.embedding.iter().any(|v| *v != 0.0),
                "invalid dense vector at passage {idx}"
            );
            Ok(row)
        });

        let distance = distance_from_label(&fingerprint.distance)?;
        let mut lexical = TantivyAdapter::new(generation_dir.clone())?;
        let target = generation_dir.clone();
        lexical.set_write_check(move |bytes| generations::require_write_space(&target, bytes));
        let mut dense = MmapDenseAdapter::create(
            generation_dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME),
            fingerprint.dim,
            distance,
            aicx_retrieve::source_hash_bytes(source_fingerprint),
        );
        dense.build_from_rows_checked(count, dense_rows, |bytes| {
            Ok(generations::require_write_space(&generation_dir, bytes)?)
        })?;
        anyhow::ensure!(
            pause.is_some() || covered == lexical_ids,
            "hybrid publish requires dense coverage of every lexical session"
        );
        let fusion = Box::new(ReciprocalRankFusion::default());
        let mut hybrid = HybridIndex::new(
            Box::new(lexical),
            Box::new(dense),
            fusion,
            generation_dir.clone(),
            fingerprint.clone(),
        );
        hybrid.set_writer_identity(env!("CARGO_PKG_VERSION"), crate::BUILD_VERSION);
        hybrid.build_with_prebuilt_dense(chunks, source_fingerprint)?;
        generations::require_write_space(&generation_dir, 1024 * 1024)?;
        let mut manifest = hybrid.seal()?.clone();
        manifest.build_started_at = started;
        manifest.build_wall_seconds = timer.elapsed().as_secs();
        manifest.semantic_input_contract = input_contract.map(str::to_string);
        manifest.source_policy_fingerprint = policy_fingerprint.map(str::to_string);
        if input_contract.is_some() {
            manifest.schema_version = "3.0".into();
        }
        let path = generation_dir.join("manifest.json");
        if let Some(pause) = pause {
            generations::require_write_space(&generation_dir, pause.estimated_manifest_bytes()?)?;
            let extensions = serde_json::Map::from_iter([(
                "embedding_pause".to_owned(),
                serde_json::to_value(pause)?,
            )]);
            manifest.write_extended_to_path(&path, &extensions)?;
        } else {
            manifest.write_to_path(&path)?;
        }
        validate((&manifest, &generation_dir))?;
        Ok(manifest)
    })();
    let manifest = manifest?;
    let freed = publish_hybrid_generation(&hybrid_root, &generation_dir)?;
    Ok((manifest, freed))
}

/// True when CURRENT has no dense payload valid for its manifest.
pub fn current_dense_not_built() -> Result<bool> {
    Ok(manifest_dense_missing(
        &pin_project(None)?.join("manifest.json"),
    ))
}

/// True when the published CURRENT generation under `base` has a readable dense payload.
///
/// `base` is an explicit AICX home. A missing or unreadable manifest, `optional_not_built`,
/// a zero dense count, or a payload that will not open all count as not built.
pub(crate) fn dense_payload_built_at(base: &Path) -> bool {
    let Ok(hybrid_root) = hybrid_root_dir_at(base, None) else {
        return false;
    };
    let Ok(generation_dir) = pin_current(&hybrid_root) else {
        return false;
    };
    !manifest_dense_missing(&generation_dir.join("manifest.json"))
}

/// Inventory label (`built` / `not_built` / `unknown`) for doctor checks.
///
/// Fast mode (`full_validation == false`) uses only `O(1)` manifest, 128-byte
/// header, and file-identity checks, reporting `unknown` whenever full
/// metadata/checksum validation would be required. Deep/smoke checks perform
/// full payload validation.
pub(crate) fn dense_payload_inventory_at(base: &Path, full_validation: bool) -> &'static str {
    if full_validation {
        return if dense_payload_built_at(base) {
            "built"
        } else {
            "not_built"
        };
    }
    let Ok(hybrid_root) = hybrid_root_dir_at(base, None) else {
        return "not_built";
    };
    let Ok(generation_dir) = pin_current(&hybrid_root) else {
        return "unknown";
    };
    let manifest_path = generation_dir.join("manifest.json");
    if !manifest_path.is_file() {
        return "not_built";
    }
    let Ok(manifest) = aicx_retrieve::Manifest::read_from_path(&manifest_path) else {
        return "unknown";
    };
    match manifest.probe_dense_payload_fast(&generation_dir) {
        aicx_retrieve::DensePayloadProbe::Built => "built",
        aicx_retrieve::DensePayloadProbe::NotBuilt => "not_built",
        aicx_retrieve::DensePayloadProbe::Unknown => "unknown",
    }
}

fn manifest_dense_missing(path: &Path) -> bool {
    if !path.is_file() {
        return true;
    }
    let manifest = match aicx_retrieve::Manifest::read_from_path(path) {
        Ok(manifest) => manifest,
        Err(_) => return true,
    };
    if manifest.dense_kind == "optional_not_built" || manifest.dense_count == 0 {
        return true;
    }
    let Some(generation_dir) = path.parent() else {
        return true;
    };
    manifest.open_dense_payload(generation_dir).is_err()
}

pub fn hybrid_manifest_path(project: Option<&str>) -> Result<PathBuf> {
    Ok(hybrid_index_dir(project)?.join("manifest.json"))
}

/// Select fusion for ordinary searches when the published manifest advertises vectors.
pub fn current_has_semantic_index() -> bool {
    pin_project(None)
        .ok()
        .and_then(|dir| aicx_retrieve::Manifest::read_from_path(&dir.join("manifest.json")).ok())
        .is_some_and(|manifest| {
            manifest.dense_kind == aicx_retrieve::MMAP_DENSE_KIND && manifest.dense_count > 0
        })
}

/// Legacy NDJSON dense twin location inside the resolved generation dir.
/// Migration read input only — new builds never write it; the single dense
/// payload is [`hybrid_dense_mmap_path`].
pub fn hybrid_dense_path(project: Option<&str>) -> Result<PathBuf> {
    Ok(aicx_retrieve::default_ndjson_path(&hybrid_index_dir(
        project,
    )?))
}

/// The one dense vector payload of the resolved generation (versioned mmap
/// artifact, `aicx.dense.exact_mmap.v1`).
pub fn hybrid_dense_mmap_path(project: Option<&str>) -> Result<PathBuf> {
    Ok(hybrid_index_dir(project)?.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME))
}

pub fn observed_source_hash_for_index_path(path: &Path) -> Result<String> {
    let mut file = crate::sanitize::open_file_validated(path)
        .with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    std::io::copy(&mut file, &mut hasher).with_context(|| format!("read {}", path.display()))?;
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn hybrid_embedder_fingerprint(
    info: &crate::embedder::EmbeddingModelInfo,
) -> aicx_retrieve::EmbedderFingerprint {
    let source = match &info.source {
        crate::embedder::NativeEmbeddingSource::HfCache {
            repo,
            filename,
            path,
        } => format!("hf-cache:{repo}:{filename}:{}", path.display()),
        crate::embedder::NativeEmbeddingSource::ExplicitPath(path) => {
            format!("explicit-path:{}", path.display())
        }
        crate::embedder::NativeEmbeddingSource::CloudEndpoint(url) => {
            format!("cloud-endpoint:{url}")
        }
    };
    aicx_retrieve::EmbedderFingerprint::new(
        info.model_id.clone(),
        &source,
        info.dimension,
        "cosine",
    )
}

fn live_index_files(
    root: &std::path::Path,
    project: Option<&str>,
) -> Result<Vec<crate::legacy_archive::StoredContextFile>> {
    let mut files = crate::legacy_archive::scan_context_files_project_at(root, project)?;
    files.retain(|file| {
        !crate::legacy_archive::load_sidecar(&file.path).is_some_and(|sidecar| {
            sidecar.artifact_family.as_deref()
                == Some(crate::legacy_archive::LOCT_CONTEXT_PACK_FAMILY)
                || sidecar
                    .truth_status
                    .as_ref()
                    .is_some_and(|status| status.role == crate::chunker::TruthRole::Example)
        })
    });
    Ok(files)
}

/// Build (or rebuild) the persistent NDJSON-backed index for `project`.
///
/// Iter 3 compatibility surface: scans the legacy card archive, embeds every chunk via the
/// configured embedder ([`crate::embedder::EmbeddingEngine`]), and writes
/// a single NDJSON file per project bucket. First line is an
/// [`IndexHeader`] for schema/model metadata; subsequent lines are
/// [`IndexEntry`] rows.
///
/// `sample == 0` indexes every discovered chunk (the operator wants a
/// full build). Non-zero `sample` caps the embed loop — useful for fast
/// integration tests against a small subset.
///
/// The lance-resource lock ([`crate::locks::lance_lock_path`]) is
/// acquired for the duration of the write so concurrent CLI / MCP
/// processes serialize their rebuilds.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
#[allow(clippy::too_many_arguments)]
fn maybe_emit_stats_tick(
    on_event: &dyn Fn(&IndexEvent),
    rolling: &RollingRate,
    last_tick: &mut Instant,
    interval: Duration,
    processed: usize,
    indexed: usize,
    skipped: usize,
    failed: usize,
    total: usize,
) {
    if last_tick.elapsed() < interval {
        return;
    }
    let rate = rolling.rate_per_sec();
    let remaining = total.saturating_sub(processed);
    let eta = rolling.eta_secs(remaining);
    on_event(&IndexEvent::StatsTick {
        processed,
        indexed,
        skipped,
        failed,
        total,
        items_per_sec: rate,
        eta_secs: eta,
        total_chunks: indexed,
        in_flight: 1,
    });
    *last_tick = Instant::now();
}

/// Minimal embedding surface the batch loop needs. Split out from the
/// concrete [`crate::embedder::EmbeddingEngine`] so the batch + fallback
/// logic is unit-testable against a mock — no live endpoint or model.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(crate) trait BatchEmbedder {
    fn embed_batch(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>>;
    fn embed_one(&mut self, text: &str) -> Result<Vec<f32>>;
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
impl BatchEmbedder for crate::embedder::EmbeddingEngine {
    fn embed_batch(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        crate::embedder::EmbeddingEngine::embed_batch(self, texts)
    }

    fn embed_one(&mut self, text: &str) -> Result<Vec<f32>> {
        self.embed(text)
    }
}

/// Embed a batch of chunk prefixes with graceful degradation.
///
/// Attempt order:
/// 1. One `embed_batch` for the whole slice — the fast path (a single HTTP
///    round-trip for the cloud backend instead of one per chunk).
/// 2. On a transport error, retry the whole batch exactly once — covers a
///    transient endpoint hiccup / rate-limit blip.
/// 3. On persistent failure (or a provider that returns the wrong count),
///    fall back to per-item `embed_one` so a single poison chunk is
///    isolated as one `Err` rather than sinking the whole batch.
///
/// Returns one `Result` per input, index-aligned with `prefixes`. A
/// single-element input goes straight to `embed_one` (a batch of one has
/// no latency win and keeps the retry semantics trivial).
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn embed_batch_with_fallback<E: BatchEmbedder>(
    embedder: &mut E,
    prefixes: &[String],
) -> Vec<Result<Vec<f32>>> {
    if prefixes.is_empty() {
        return Vec::new();
    }
    if prefixes.len() == 1 {
        return vec![embedder.embed_one(&prefixes[0])];
    }
    match embedder.embed_batch(prefixes) {
        Ok(vecs) if vecs.len() == prefixes.len() => {
            return vecs.into_iter().map(Ok).collect();
        }
        Ok(_) => {
            // Provider contract break (wrong embedding count). Do not retry
            // the same malformed call; isolate per item below.
        }
        Err(_) => {
            // Retry the whole batch exactly once for transient failures.
            if let Ok(vecs) = embedder.embed_batch(prefixes)
                && vecs.len() == prefixes.len()
            {
                return vecs.into_iter().map(Ok).collect();
            }
        }
    }
    prefixes.iter().map(|p| embedder.embed_one(p)).collect()
}

/// Group `count` capped items into embed batches of at most `batch_size`.
/// Returns `(start, end)` spans (start inclusive, end exclusive) that cover
/// exactly `0..count` with no gaps or overlap. A `batch_size` of 0 degrades
/// to serial (size 1) rather than looping forever. Centralized so the
/// `--sample` cap ↔ batch-size interaction stays unit-testable.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn embed_batch_spans(count: usize, batch_size: usize) -> Vec<(usize, usize)> {
    let step = batch_size.max(1);
    (0..count)
        .step_by(step)
        .map(|start| (start, (start + step).min(count)))
        .collect()
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn write_index(project: Option<&str>, sample: usize) -> Result<IndexStats> {
    write_index_with_progress(project, sample, &|_| {})
}

/// Build-mode options for [`write_index_with_options`].
///
/// Default is incremental: only sidecars whose mtime is newer than the
/// committed index `header.generated_at` are re-embedded, and their rows
/// are appended to the existing `embeddings.ndjson`. `full_rescan: true`
/// restores the full rebuild.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexBuildOptions {
    /// `true` to embed every chunk from scratch. `false` (default) to walk
    /// only chunks newer than the committed index header.
    pub full_rescan: bool,
}

/// Same as [`write_index`] but emits [`IndexEvent`]s into the supplied sink
/// for every embedded chunk plus a rate-limited [`IndexEvent::StatsTick`].
///
/// `aicx index` builds a `FanOut<IndexEvent>` over an `IndicatifSink` (live
/// TTY bar) plus a tracing adapter and passes the resulting closure here so
/// the operator can see the embedding pipeline breathe instead of staring
/// at a 75-minute blank stdout. Internal rebuild paths (`aicx all`, library
/// callers) still call the thin [`write_index`] wrapper above and pay zero
/// observability cost.
///
/// Defaults to **incremental** (only sidecars newer than the
/// committed `header.generated_at` are re-embedded). Callers that need a
/// from-zero rebuild use [`write_index_with_options`] with
/// `full_rescan: true`.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn write_index_with_progress(
    project: Option<&str>,
    sample: usize,
    on_event: &dyn Fn(&IndexEvent),
) -> Result<IndexStats> {
    write_index_with_options(project, sample, IndexBuildOptions::default(), on_event)
}

/// Build (or incrementally update) the persistent NDJSON-backed index.
///
/// `options.full_rescan` controls the walk strategy — see
/// [`IndexBuildOptions`].
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn write_index_with_options(
    project: Option<&str>,
    sample: usize,
    options: IndexBuildOptions,
    on_event: &dyn Fn(&IndexEvent),
) -> Result<IndexStats> {
    use std::collections::HashSet;
    use std::fs::{self, OpenOptions};
    use std::io::{BufWriter, Write};

    let started = Instant::now();
    let mut stats = IndexStats {
        chunks_total: 0,
        chunks_sampled: 0,
        embeddings_computed: 0,
        embed_errors: 0,
        dimension: None,
        model_id: None,
        model_profile: None,
        fallback_reason: None,
        elapsed_ms: 0,
        dry_run: false,
        index_path: None,
        resumed_embeddings: 0,
        resume_tmp_path: None,
    };

    let target_path = index_path(project)?;
    let tmp_path = target_path.with_extension("ndjson.tmp");
    if sample != 0 && tmp_path.exists() {
        return Err(anyhow::anyhow!(
            "refusing to overwrite existing semantic index checkpoint: {}. Run `aicx index --sample 0` to resume the full build, or move the checkpoint aside deliberately.",
            tmp_path.display()
        ));
    }

    let _lock = crate::locks::acquire_exclusive(crate::locks::lance_lock_path()?)?;

    let root = crate::aicx_home::ensure()?;
    let all_files = live_index_files(&root, project)?;
    stats.chunks_total = all_files.len();

    if all_files.is_empty() {
        stats.fallback_reason = Some("no chunks found in legacy card archive".to_string());
        stats.elapsed_ms = started.elapsed().as_millis();
        return Ok(stats);
    }

    let mut engine = match crate::embedder::EmbeddingEngine::new() {
        Ok(engine) => engine,
        Err(err) => {
            stats.fallback_reason =
                Some(format!("semantic embedder unavailable (optional): {err}"));
            stats.elapsed_ms = started.elapsed().as_millis();
            return Ok(stats);
        }
    };

    let info = engine.info().clone();
    stats.dimension = Some(info.dimension);
    stats.model_id = Some(info.model_id.clone());
    stats.model_profile = Some(info.profile.to_string());

    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create index dir: {}", parent.display()))?;
    }

    // Detect a resumable full-build checkpoint BEFORE choosing the walk
    // strategy. A surviving `.tmp` from an interrupted full (`sample == 0`)
    // build is authoritative and must be *appended* to, never clobbered.
    // Only `sample == 0` builds ever write `.tmp`; a `sample != 0` run with
    // a checkpoint present is already rejected by the guard above, so this
    // never truncates a diagnostic checkpoint.
    //
    // Crucially the checkpoint takes precedence over the incremental walk
    // even when a committed index ALSO exists. Without this, resuming via
    // the operator-advised `aicx index --sample 0` would take the
    // incremental branch, truncate the checkpoint, and re-seed it from the
    // (typically smaller) committed body — silently discarding every
    // embedded row accumulated by the interrupted full build.
    let resume = if sample == 0 {
        load_resume_tmp_index(&tmp_path, &info)?
    } else {
        None
    };

    // Decide build mode. `--full-rescan` always rebuilds from zero.
    // `sample != 0` is a deterministic-subset diagnostic mode, also full.
    // A live resume checkpoint forces a full-build continuation, so the
    // incremental walk is suppressed. Otherwise look for a compatible
    // committed index — if absent or incompatible (dim/model/profile
    // drift), fall back to full so the operator does not silently mix
    // model outputs.
    let incremental_baseline = if options.full_rescan || sample != 0 || resume.is_some() {
        None
    } else {
        load_incremental_baseline(&target_path, &info)?
    };

    // Files to walk through the embed loop. Incremental keeps only those
    // newer than the baseline `generated_at` AND not already embedded
    // (id-set diff covers crash-recovery cases where mtime ≤ generated_at
    // but the row never made it into the committed index).
    let files: Vec<crate::legacy_archive::StoredContextFile> = match incremental_baseline.as_ref() {
        Some(baseline) => partition_incremental_files(&all_files, baseline),
        None => all_files.clone(),
    };
    let cap = if sample == 0 {
        files.len()
    } else {
        sample.min(files.len())
    };
    let resumed_ids: HashSet<String> = resume
        .as_ref()
        .map(|state| state.ids.clone())
        .unwrap_or_default();

    // Atomic-ish: write to `.tmp` then rename so a partial build cannot
    // poison subsequent queries. Three flows feed the same tmp file shape:
    //   1. Resumed full build → append onto the surviving `.tmp` checkpoint.
    //   2. Incremental walk → seed tmp with the committed body so the
    //      embed loop only writes the genuinely new rows.
    //   3. Fresh full build → empty tmp + placeholder header, embed loop
    //      writes every chunk.
    let mut writer = if let Some(state) = &resume {
        stats.resumed_embeddings = state.rows;
        stats.resume_tmp_path = Some(tmp_path.clone());
        let mut file = OpenOptions::new()
            .append(true)
            .open(&tmp_path)
            .with_context(|| format!("open tmp index for resume: {}", tmp_path.display()))?;
        if state.needs_newline {
            file.write_all(b"\n")
                .with_context(|| format!("repair tmp trailing newline: {}", tmp_path.display()))?;
        }
        BufWriter::new(file)
    } else {
        let mut writer = BufWriter::new(
            crate::sanitize::create_file_validated(&tmp_path)
                .with_context(|| format!("open tmp index: {}", tmp_path.display()))?,
        );
        // Placeholder count is rewritten with the truthful `indexed` total
        // once the embed loop ends but before the atomic rename to the final
        // committed path (`entry_count` is truthful for new builds).
        // Streaming consumers that scan until EOF still work; readers that
        // want a constant-time count now have one.
        let header = IndexHeader {
            schema_version: INDEX_SCHEMA_VERSION.to_string(),
            model_id: info.model_id.clone(),
            model_profile: info.profile.to_string(),
            dimension: info.dimension,
            generated_at: chrono::Utc::now().to_rfc3339(),
            entry_count: 0,
        };
        writeln!(writer, "{}", serde_json::to_string(&header)?)?;
        // Incremental seed — copy every data line from the committed
        // index into tmp before the embed loop appends new rows. The
        // truthful-header rewrite at commit time then sees existing-plus-new
        // and renames atomically onto the target. `stats.resumed_embeddings`
        // doubles as the "already in the file" count so the entry_count
        // math below stays accurate.
        if incremental_baseline.is_some() {
            stats.resumed_embeddings = copy_committed_body_into(&mut writer, &target_path)
                .with_context(|| {
                    format!(
                        "seed incremental tmp from committed index: {}",
                        target_path.display()
                    )
                })?;
        }
        writer
    };

    let run_started = Instant::now();
    let total_items = cap;
    on_event(&IndexEvent::RunStarted {
        total_items,
        namespace: "semantic_index".to_string(),
        source_label: target_path.to_string_lossy().to_string(),
        parallelism: 1,
        started_at: chrono::Utc::now(),
    });

    let mut rolling = RollingRate::new(Duration::from_secs(10));
    let mut last_tick = Instant::now();
    let mut processed = 0usize;
    let mut indexed = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    let tick_interval = Duration::from_secs(1);
    let mut hybrid_delta_chunks = Vec::new();

    // Batched embedding (perf): the cloud backend spends one HTTP round-trip
    // per chunk when embedded serially, which dominates a full build. Group
    // chunks into `batch_size` slices and hand each to `embed_batch` — one
    // POST per batch instead of one per chunk. Progress ticks stay per-chunk.
    let batch_size = engine.embed_batch_size();

    // Phase 1: classify the capped window into resumed-skip vs to-embed.
    // Skips are cheap and emitted inline; only genuinely new chunks flow into
    // the batch loop, so a resumed build never re-embeds a committed chunk.
    let mut to_embed: Vec<(usize, &crate::legacy_archive::StoredContextFile)> =
        Vec::with_capacity(cap.saturating_sub(resumed_ids.len()));
    for (item_index, stored) in files.iter().take(cap).enumerate() {
        let entry_id = chunk_id_from_path(&stored.path);
        if resumed_ids.contains(&entry_id) {
            skipped += 1;
            processed += 1;
            on_event(&IndexEvent::ItemSkipped {
                item_index,
                label: entry_id,
                reason: "resumed from checkpoint".to_string(),
                content_hash: None,
            });
            maybe_emit_stats_tick(
                on_event,
                &rolling,
                &mut last_tick,
                tick_interval,
                processed,
                indexed,
                skipped,
                failed,
                total_items,
            );
            continue;
        }
        to_embed.push((item_index, stored));
    }

    // Phase 2: embed the new chunks in bounded batches. Each batch is one
    // `embed_batch` call (one cloud POST) yet still emits one progress event
    // per chunk, so `[aicx][phase=...]` counts stay per-chunk not per-batch.
    for (start, end) in embed_batch_spans(to_embed.len(), batch_size) {
        let batch = &to_embed[start..end];

        // Read + prefix each chunk in the batch. Read failures are recorded
        // per item and excluded from the embed call (they carry no text).
        let mut batch_meta: Vec<(usize, &crate::legacy_archive::StoredContextFile, String)> =
            Vec::with_capacity(batch.len());
        let mut prefixes: Vec<String> = Vec::with_capacity(batch.len());
        for &(item_index, stored) in batch {
            let entry_id = chunk_id_from_path(&stored.path);
            stats.chunks_sampled += 1;
            let content = match crate::sanitize::read_to_string_validated(&stored.path) {
                Ok(text) => text,
                Err(err) => {
                    stats.embed_errors += 1;
                    failed += 1;
                    processed += 1;
                    on_event(&IndexEvent::ItemFailed {
                        item_index,
                        label: entry_id,
                        error: format!("read failed: {err}"),
                    });
                    maybe_emit_stats_tick(
                        on_event,
                        &rolling,
                        &mut last_tick,
                        tick_interval,
                        processed,
                        indexed,
                        skipped,
                        failed,
                        total_items,
                    );
                    continue;
                }
            };
            let prefix = take_prefix_bytes(&content, DEFAULT_EMBED_PREFIX_BYTES);
            prefixes.push(prefix);
            batch_meta.push((item_index, stored, content));
        }

        if prefixes.is_empty() {
            continue;
        }

        let batch_started = Instant::now();
        let results = embed_batch_with_fallback(&mut engine, &prefixes);
        let batch_ms = batch_started.elapsed().as_millis() as u64;
        // Attribute the batch's wall time evenly across its chunks so the
        // per-chunk `embedder_ms` stays honest under batching.
        let per_item_ms = batch_ms / (prefixes.len() as u64).max(1);

        for ((item_index, stored, content), result) in batch_meta.into_iter().zip(results) {
            let entry_id = chunk_id_from_path(&stored.path);
            let embedding = match result {
                Ok(vec) => vec,
                Err(err) => {
                    stats.embed_errors += 1;
                    failed += 1;
                    processed += 1;
                    on_event(&IndexEvent::ItemFailed {
                        item_index,
                        label: entry_id,
                        error: format!("embed failed: {err}"),
                    });
                    maybe_emit_stats_tick(
                        on_event,
                        &rolling,
                        &mut last_tick,
                        tick_interval,
                        processed,
                        indexed,
                        skipped,
                        failed,
                        total_items,
                    );
                    continue;
                }
            };
            let entry = IndexEntry {
                id: entry_id.clone(),
                project: stored.project.clone(),
                agent: stored.agent.clone(),
                date: stored.date_iso.clone(),
                path: stored.path.clone(),
                kind: stored.kind.dir_name().to_string(),
                session_id: stored.session_id.clone(),
                frame_kind: chunk_frame_kind(&stored.path),
                cwd: chunk_cwd(&stored.path),
                embedding,
            };
            if incremental_baseline.is_some() {
                let metadata = serde_json::json!({
                    "source_path": stored.path.to_string_lossy(),
                    "project": stored.project,
                    "agent": stored.agent,
                    "date": stored.date_iso,
                    "kind": stored.kind.dir_name(),
                    "session_id": stored.session_id,
                    "frame_kind": chunk_frame_kind(&stored.path),
                    "cwd": chunk_cwd(&stored.path),
                });
                hybrid_delta_chunks.push(aicx_retrieve::DenseChunkRef {
                    chunk: aicx_retrieve::ChunkRef {
                        id: entry_id.clone(),
                        source_path: stored.path.to_string_lossy().to_string(),
                        text: content,
                        metadata,
                    },
                    embedding: entry.embedding.clone(),
                });
            }
            writeln!(writer, "{}", serde_json::to_string(&entry)?)?;
            stats.embeddings_computed += 1;
            indexed += 1;
            processed += 1;
            rolling.record(1);
            on_event(&IndexEvent::ItemIndexed {
                item_index,
                label: entry_id,
                chunks_indexed: 1,
                duration_ms: per_item_ms,
                embedder_ms: Some(per_item_ms),
                tokens_estimated: None,
                content_hash: None,
            });
            maybe_emit_stats_tick(
                on_event,
                &rolling,
                &mut last_tick,
                tick_interval,
                processed,
                indexed,
                skipped,
                failed,
                total_items,
            );
        }
        // Checkpoint durability: the `.tmp` resume file is only worth what
        // reached disk. Without this, rows sit in the BufWriter until the
        // final flush and a killed multi-hour build resumes from whatever
        // happened to spill out of the buffer. One flush per embed batch
        // makes "resume from the last completed batch" a contract.
        writer
            .flush()
            .with_context(|| format!("checkpoint tmp index: {}", tmp_path.display()))?;
    }

    // Emit completion only after the final atomic commit lands on disk so the
    // event truthfully reflects "semantic index ready to query". The embed
    // loop is done at this point; the rest is filesystem commit.

    // Primary commits FIRST. If the process crashes between primary
    // and context-corpus, readers querying the primary index still get
    // correct semantics; an absent context-corpus is a graceful degrade,
    // never a stale-ahead-of-primary inconsistency.

    if let Err(err) = writer
        .flush()
        .with_context(|| format!("flush tmp index: {}", tmp_path.display()))
    {
        on_event(&IndexEvent::RunFailed {
            error: format!("{err:#}"),
            processed_before_failure: processed,
        });
        return Err(err);
    }
    drop(writer);

    // Rewrite the placeholder header so `entry_count` reflects the
    // truthful row total before the atomic rename. Done by streaming the
    // tmp file into a fresh `commit-tmp` file (header swapped, entries
    // copied verbatim) so resumed checkpoints with the older placeholder
    // format are upgraded transparently.
    let final_tmp_path = target_path.with_extension("ndjson.commit-tmp");
    let total_indexed = stats
        .resumed_embeddings
        .saturating_add(indexed)
        .saturating_add(skipped);
    let truthful_header = IndexHeader {
        schema_version: INDEX_SCHEMA_VERSION.to_string(),
        model_id: info.model_id.clone(),
        model_profile: info.profile.to_string(),
        dimension: info.dimension,
        generated_at: chrono::Utc::now().to_rfc3339(),
        entry_count: total_indexed,
    };
    if let Err(err) =
        rewrite_index_with_truthful_header(&tmp_path, &final_tmp_path, &truthful_header)
    {
        on_event(&IndexEvent::RunFailed {
            error: format!("{err:#}"),
            processed_before_failure: processed,
        });
        return Err(err);
    }
    let _ = fs::remove_file(&tmp_path);

    if let Err(err) = fs::rename(&final_tmp_path, &target_path).with_context(|| {
        format!(
            "commit index: {} → {}",
            final_tmp_path.display(),
            target_path.display()
        )
    }) {
        on_event(&IndexEvent::RunFailed {
            error: format!("{err:#}"),
            processed_before_failure: processed,
        });
        return Err(err);
    }

    // Context-corpus commits AFTER primary. Tiny corpus; collect entries
    // in-memory so the header carries the truthful `entry_count` from the
    // first byte written (no rewrite needed).
    let context_files = crate::legacy_archive::scan_context_corpus_files_at(&root)?;
    if !context_files.is_empty() {
        let context_target = context_corpus_index_path(project)?;
        if let Some(parent) = context_target.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("create context-corpus index dir: {}", parent.display())
            })?;
        }
        let mut context_entries: Vec<IndexEntry> = Vec::with_capacity(context_files.len());
        for stored in &context_files {
            let content = match crate::sanitize::read_to_string_validated(&stored.raw_path) {
                Ok(text) => text,
                Err(_) => continue,
            };
            let prefix = take_prefix_bytes(&content, DEFAULT_EMBED_PREFIX_BYTES);
            let Ok(embedding) = engine.embed(&prefix) else {
                continue;
            };
            context_entries.push(IndexEntry {
                id: stored.sidecar.id.clone(),
                project: stored.sidecar.project.clone(),
                agent: stored.sidecar.agent.clone(),
                date: stored.sidecar.date.clone(),
                path: stored.raw_path.clone(),
                kind: "context-corpus".to_string(),
                session_id: stored.sidecar.id.clone(),
                frame_kind: None,
                cwd: None,
                embedding,
            });
        }

        let context_tmp = context_target.with_extension("ndjson.tmp");
        let context_header = IndexHeader {
            schema_version: INDEX_SCHEMA_VERSION.to_string(),
            model_id: info.model_id.clone(),
            model_profile: info.profile.to_string(),
            dimension: info.dimension,
            generated_at: chrono::Utc::now().to_rfc3339(),
            entry_count: context_entries.len(),
        };
        {
            let mut context_writer = BufWriter::new(
                crate::sanitize::create_file_validated(&context_tmp).with_context(|| {
                    format!("open context-corpus tmp index: {}", context_tmp.display())
                })?,
            );
            writeln!(
                context_writer,
                "{}",
                serde_json::to_string(&context_header)?
            )?;
            for entry in &context_entries {
                writeln!(context_writer, "{}", serde_json::to_string(entry)?)?;
            }
            if let Err(err) = context_writer.flush().with_context(|| {
                format!("flush context-corpus tmp index: {}", context_tmp.display())
            }) {
                on_event(&IndexEvent::RunFailed {
                    error: format!("{err:#}"),
                    processed_before_failure: processed,
                });
                return Err(err);
            }
        }
        if let Err(err) = fs::rename(&context_tmp, &context_target).with_context(|| {
            format!(
                "commit context-corpus index: {} → {}",
                context_tmp.display(),
                context_target.display()
            )
        }) {
            on_event(&IndexEvent::RunFailed {
                error: format!("{err:#}"),
                processed_before_failure: processed,
            });
            return Err(err);
        }
    }

    // `materialize_hybrid_index` does a full, destructive tantivy
    // rebuild on every call. Skip it when this incremental run added nothing
    // and the committed manifest still matches the embedder — keeps the
    // last-good hybrid index queryable and avoids the 98%-CPU / 12-min
    // rebuild pathology. A dimension/model migration flips the manifest match
    // to false and rebuilds regardless.
    let manifest_matches_pre_commit_source =
        incremental_baseline.as_ref().is_some_and(|baseline| {
            hybrid_manifest_matches_committed_source(
                project,
                baseline.source_chunk_count,
                &baseline.source_hash_blake3,
            )
        });
    let hybrid_mode = decide_hybrid_materialization(
        incremental_baseline.is_some(),
        indexed,
        failed,
        hybrid_manifest_matches_embedder(project, &info),
        manifest_matches_pre_commit_source,
        has_existing_hybrid_artifacts(project),
    );
    let hybrid_result = match hybrid_mode {
        HybridMaterializationMode::Skip => {
            eprintln!(
                "[aicx][phase=index event=hybrid_skip reason=no_op_incremental_manifest_match indexed=0 failed=0]"
            );
            Ok(None)
        }
        HybridMaterializationMode::IncrementalInsert => {
            let committed_source_hash = observed_source_hash_for_index_path(&target_path)?;
            match incremental_materialize_hybrid(
                project,
                &info,
                &hybrid_delta_chunks,
                total_indexed,
                &committed_source_hash,
                &target_path,
            ) {
                Ok(manifest) => {
                    eprintln!(
                        "[aicx][phase=index event=hybrid_incremental indexed={indexed} failed={failed} dense_count={}]",
                        manifest.dense_count
                    );
                    Ok(Some(manifest))
                }
                Err(err) => {
                    eprintln!(
                        "[aicx][phase=index event=hybrid_incremental_fallback reason=incremental_failed error={err:#}]"
                    );
                    materialize_hybrid_index(&target_path, project, &info).map(Some)
                }
            }
        }
        HybridMaterializationMode::FullRebuild => {
            materialize_hybrid_index(&target_path, project, &info).map(Some)
        }
    };
    if let Err(err) = hybrid_result {
        on_event(&IndexEvent::RunFailed {
            error: format!("{err:#}"),
            processed_before_failure: processed,
        });
        return Err(err.context("materialize hybrid retrieval index"));
    }

    // Final atomic commit succeeded. Only now is the semantic index queryable
    // at its canonical final path — emit RunCompleted so downstream consumers
    // (Loctree bridge, MCP `aicx_index_status`) can trust the readiness claim.
    on_event(&IndexEvent::RunCompleted {
        processed,
        indexed,
        skipped,
        failed,
        total_chunks: indexed,
        elapsed: run_started.elapsed(),
        stopped_early: false,
    });

    stats.index_path = Some(target_path);
    stats.elapsed_ms = started.elapsed().as_millis();
    Ok(stats)
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn materialize_hybrid_index(
    index_path: &Path,
    project: Option<&str>,
    info: &crate::embedder::EmbeddingModelInfo,
) -> Result<aicx_retrieve::Manifest> {
    let fingerprint = hybrid_embedder_fingerprint(info);
    let hybrid_root = hybrid_root_dir(project)?;
    materialize_hybrid_generation(index_path, &hybrid_root, &fingerprint)
}

/// Map the fingerprint's distance label onto the typed adapter distance.
/// Unknown labels fail closed rather than defaulting — implicit distance
/// drift is exactly what the manifest contract forbids.
fn distance_from_label(distance: &str) -> Result<aicx_retrieve::Distance> {
    match distance {
        "cosine" => Ok(aicx_retrieve::Distance::Cosine),
        "dot" => Ok(aicx_retrieve::Distance::Dot),
        "euclidean" => Ok(aicx_retrieve::Distance::Euclidean),
        other => anyhow::bail!("unsupported dense distance label: {other}"),
    }
}

/// Build one complete hybrid generation from the committed semantic index and
/// publish it atomically.
///
/// contract — one dense payload per generation:
/// - vectors are materialized exactly once, into the versioned mmap artifact
///   ([`aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME`]); the legacy
///   `dense_brute_force.ndjson` twin is never written,
/// - all artifacts land in a fresh `generations/<id>` directory: lexical and
///   dense payloads first, `manifest.json` last,
/// - the `CURRENT` pointer flip is the only publish step, so a build killed at
///   any earlier fsync/rename boundary leaves an unreferenced, quarantinable
///   directory and readers stay on the previous complete generation.
///
/// Embedder-free by design (the caller supplies the fingerprint), so the
/// generation contract is testable without a live model.
pub fn materialize_hybrid_generation(
    committed_index_path: &Path,
    hybrid_root: &Path,
    fingerprint: &aicx_retrieve::EmbedderFingerprint,
) -> Result<aicx_retrieve::Manifest> {
    use aicx_retrieve::{
        ChunkRef, DenseChunkRef, HybridIndex, Manifest, MmapDenseAdapter, ReciprocalRankFusion,
        TantivyAdapter,
    };

    let (header, entries) = read_committed_index_entries(committed_index_path)?;
    if header.dimension != fingerprint.dim {
        anyhow::bail!(
            "hybrid build dim mismatch: committed index has {}, embedder has {}",
            header.dimension,
            fingerprint.dim
        );
    }
    let distance = distance_from_label(&fingerprint.distance)?;

    let source_hash = observed_source_hash_for_index_path(committed_index_path)?;
    let mut lexical_chunks = Vec::with_capacity(entries.len());
    let mut dense_chunks = Vec::with_capacity(entries.len());
    let mut skipped_missing_source_count = 0usize;
    let mut skipped_missing_source_examples: Vec<PathBuf> = Vec::new();

    for entry in entries {
        let text = match crate::sanitize::read_to_string_validated(&entry.path) {
            Ok(text) => text,
            Err(_err) if !entry.path.exists() => {
                skipped_missing_source_count += 1;
                if skipped_missing_source_examples.len() < 5 {
                    skipped_missing_source_examples.push(entry.path.clone());
                }
                continue;
            }
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("read chunk for hybrid index: {}", entry.path.display())
                });
            }
        };
        let metadata = index_entry_metadata_json(&entry);
        let chunk = ChunkRef {
            id: entry.id.clone(),
            source_path: entry.path.to_string_lossy().to_string(),
            text,
            metadata,
        };
        lexical_chunks.push(chunk.clone());
        dense_chunks.push(DenseChunkRef {
            chunk,
            embedding: entry.embedding,
        });
    }
    if skipped_missing_source_count > 0 {
        let examples = skipped_missing_source_examples
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(" | ");
        eprintln!(
            "[aicx][phase=index event=hybrid_skip_missing_sources skipped={} examples={}]",
            skipped_missing_source_count, examples
        );
    }
    if dense_chunks.is_empty() && skipped_missing_source_count > 0 {
        anyhow::bail!(
            "hybrid build has no live source chunks after skipping {} stale semantic row(s)",
            skipped_missing_source_count
        );
    }

    // Fresh, unreferenced generation directory. Everything below writes into
    // it; nothing is visible to readers until the pointer flip at the end.
    let generation_dir = hybrid_root
        .join(HYBRID_GENERATIONS_DIR_NAME)
        .join(generation_dir_name(&Manifest::fresh_generation_id()));
    let _candidate = generations::Candidate::create(&generation_dir, "")?;

    let lexical = Box::new(TantivyAdapter::new(generation_dir.clone())?);
    let dense = Box::new(MmapDenseAdapter::create(
        generation_dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME),
        header.dimension,
        distance,
        aicx_retrieve::source_hash_bytes(&source_hash),
    ));
    let fusion = Box::new(ReciprocalRankFusion::default());
    let mut hybrid = HybridIndex::new(
        lexical,
        dense,
        fusion,
        generation_dir.clone(),
        fingerprint.clone(),
    );
    // build_hybrid materializes the lexical index and the single dense
    // payload; commit writes `manifest.json` last within the generation dir.
    hybrid.build_hybrid(&lexical_chunks, &dense_chunks, &source_hash)?;
    let manifest = hybrid.commit()?.clone();
    drop(hybrid);

    publish_hybrid_generation(hybrid_root, &generation_dir)?;

    Ok(manifest)
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn incremental_materialize_hybrid(
    project: Option<&str>,
    info: &crate::embedder::EmbeddingModelInfo,
    delta_chunks: &[aicx_retrieve::DenseChunkRef],
    source_chunk_count: usize,
    source_hash: &str,
    committed_index_path: &Path,
) -> Result<aicx_retrieve::Manifest> {
    use aicx_retrieve::{
        ChunkRef, DenseChunkRef, DenseIndex, FusionStrategy, LexicalIndex, Manifest,
        MmapDenseAdapter, ReciprocalRankFusion, TantivyAdapter, validate_live_bindings_for_refresh,
    };

    if delta_chunks.is_empty() {
        anyhow::bail!("incremental hybrid materialize requires at least one delta chunk");
    }

    let pinned = pin_project(project)?;
    let generation_dir = pinned.to_path_buf();
    let manifest_path = generation_dir.join("manifest.json");
    let dense_path = generation_dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME);
    let manifest = Manifest::read_from_path(&manifest_path)?;
    manifest.validate_against(&manifest)?;
    anyhow::ensure!(
        manifest.semantic_input_contract.is_none(),
        "source passage generations cannot be refreshed from legacy NDJSON; run aicx index --semantic"
    );
    manifest.verify_dense_payload_checksum(manifest_path.parent().expect("manifest parent"))?;
    if manifest.dense_kind != aicx_retrieve::MMAP_DENSE_KIND {
        // Legacy dual-file generations are migration read input only; the
        // caller's fallback path performs a full rebuild that materializes
        // the single-payload mmap generation.
        anyhow::bail!(
            "current generation carries legacy dense kind `{}`; full rebuild materializes the single dense payload",
            manifest.dense_kind
        );
    }
    let mut lexical = TantivyAdapter::new(generation_dir)?;
    let distance = distance_from_label(&manifest.embedder_distance)?;
    let expected_hash = aicx_retrieve::decode_source_hash_blake3(&manifest.source_hash_blake3)?;
    let dense = MmapDenseAdapter::open(&dense_path, info.dimension, distance, Some(expected_hash))?;
    let fusion = ReciprocalRankFusion::default();
    let fingerprint = hybrid_embedder_fingerprint(info);

    validate_live_bindings_for_refresh(&manifest, &lexical, &dense, &fusion, &fingerprint)
        .map_err(|err| anyhow::anyhow!("incremental hybrid validate existing artifacts: {err}"))?;
    // The refreshed payload embeds the NEW committed source hash, so the old
    // mapping is rebuilt below instead of appended to; drop it before the
    // atomic replacement (Windows cannot rename over a mapped file).
    drop(dense);

    let build_started_at = Manifest::now_utc();
    for delta in delta_chunks {
        lexical.insert(&delta.chunk)?;
    }

    // Rebuild the single dense payload once from the freshly committed
    // semantic index. Vector text is not stored in the payload, so rows carry
    // only id/source_path/metadata plus the embedding.
    let (header, entries) = read_committed_index_entries(committed_index_path)?;
    if header.dimension != info.dimension {
        anyhow::bail!(
            "incremental hybrid dim mismatch: committed index has {}, embedder has {}",
            header.dimension,
            info.dimension
        );
    }
    let dense_chunks: Vec<DenseChunkRef> = entries
        .into_iter()
        .map(|entry| {
            let metadata = index_entry_metadata_json(&entry);
            DenseChunkRef {
                chunk: ChunkRef {
                    id: entry.id.clone(),
                    source_path: entry.path.to_string_lossy().to_string(),
                    text: String::new(),
                    metadata,
                },
                embedding: entry.embedding,
            }
        })
        .collect();
    let mut dense = MmapDenseAdapter::create(
        &dense_path,
        info.dimension,
        distance,
        aicx_retrieve::source_hash_bytes(source_hash),
    );
    DenseIndex::build(&mut dense, &dense_chunks)?;
    let build_completed_at = Manifest::now_utc();
    let refreshed = Manifest {
        schema_version: manifest.schema_version,
        generation_id: Manifest::fresh_generation_id(),
        writer_version: env!("CARGO_PKG_VERSION").to_string(),
        build_id: crate::BUILD_VERSION.to_string(),
        source_chunk_count,
        semantic_input_contract: manifest.semantic_input_contract,
        source_policy_fingerprint: manifest.source_policy_fingerprint,
        dense_payload_blake3: Some(Manifest::dense_payload_checksum(
            manifest_path.parent().expect("manifest parent"),
        )?),
        dense_payload_identity: None,
        source_hash_blake3: aicx_retrieve::source_hash_blake3(source_hash),
        embedder_model: fingerprint.model,
        embedder_url_hash: fingerprint.url_hash,
        embedder_dim: fingerprint.dim,
        embedder_distance: fingerprint.distance,
        dense_count: dense.count(),
        dense_kind: dense.kind().to_string(),
        lexical_commit_id: lexical.commit_id().0.clone(),
        lexical_doc_count: lexical.doc_count(),
        build_started_at,
        build_completed_at,
        build_wall_seconds: build_completed_at
            .signed_duration_since(build_started_at)
            .num_seconds()
            .max(0) as u64,
        fusion_algorithm: fusion.name().to_string(),
        fusion_k: aicx_retrieve::RRF_K_DEFAULT,
    };
    refreshed.write_to_path(&manifest_path)?;
    Ok(refreshed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HybridMaterializationMode {
    Skip,
    IncrementalInsert,
    FullRebuild,
}

pub(crate) fn decide_hybrid_materialization(
    is_incremental: bool,
    indexed: usize,
    failed: usize,
    manifest_matches_embedder: bool,
    manifest_matches_committed_source: bool,
    has_existing_hybrid: bool,
) -> HybridMaterializationMode {
    let hybrid_is_current =
        manifest_matches_embedder && manifest_matches_committed_source && has_existing_hybrid;
    if is_incremental && indexed == 0 && failed == 0 && hybrid_is_current {
        HybridMaterializationMode::Skip
    } else if is_incremental && indexed > 0 && failed == 0 && hybrid_is_current {
        HybridMaterializationMode::IncrementalInsert
    } else {
        HybridMaterializationMode::FullRebuild
    }
}

/// Pure decision: should `materialize_hybrid_index` be SKIPPED on this run?
///
/// `materialize_hybrid_index` triggers a full tantivy lexical rebuild
/// (`remove_dir_all` + reindex of every doc) and is otherwise called
/// unconditionally after each dense commit — so a no-op incremental run
/// (zero new chunks) needlessly burns CPU and tears down the last-good
/// lexical index. Skip it when nothing changed.
///
/// Skip ONLY when ALL hold:
/// - `is_incremental` — not a `--full-rescan` (which must always rebuild),
/// - `indexed == 0` — no new/changed rows materialized,
/// - `failed == 0` — no embed failures to reconcile,
/// - `manifest_matches_embedder` — the committed hybrid manifest still matches
///   the current embedder. A dimension/model change (operator's F2LLM 2048 ->
///   qwen3 4096 migration) flips this to false and FORCES a rebuild even on a
///   no-op incremental, so search never keeps serving a stale-model hybrid.
/// - `manifest_matches_committed_source` — the existing hybrid still points at
///   the same committed semantic corpus the incremental delta is based on.
/// - `has_existing_hybrid` — manifest + persisted dense + Tantivy lexical
///   artifacts exist.
#[allow(dead_code)]
pub(crate) fn should_skip_hybrid_rebuild(
    is_incremental: bool,
    indexed: usize,
    failed: usize,
    manifest_matches_embedder: bool,
    manifest_matches_committed_source: bool,
    has_existing_hybrid: bool,
) -> bool {
    decide_hybrid_materialization(
        is_incremental,
        indexed,
        failed,
        manifest_matches_embedder,
        manifest_matches_committed_source,
        has_existing_hybrid,
    ) == HybridMaterializationMode::Skip
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn has_existing_hybrid_artifacts(project: Option<&str>) -> bool {
    let Ok(hybrid_dir) = pin_project(project) else {
        return false;
    };
    let manifest_path = hybrid_dir.join("manifest.json");
    // Only the single-payload mmap generation counts as current-format
    // artifacts. A legacy dual-file layout (NDJSON dense twin) reports false
    // here so the build decision routes to a full rebuild, which migrates the
    // store onto the generation layout.
    let dense_mmap_path = hybrid_dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME);
    let lexical_meta = hybrid_dir
        .join(aicx_retrieve::TANTIVY_INDEX_DIR)
        .join("meta.json");
    manifest_path.exists() && dense_mmap_path.exists() && lexical_meta.exists()
}

/// Does the committed hybrid manifest still match the CURRENT embedder?
///
/// Reads the on-disk manifest and compares its recorded dimension + model id
/// against the live embedder. A missing/unreadable manifest, or a
/// dimension/model change (F2LLM 2048 -> qwen3 4096 migration), returns
/// `false` — which forces [`should_skip_hybrid_rebuild`] to rebuild rather
/// than skip, so search never serves a stale-model hybrid.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(crate) fn hybrid_manifest_matches_embedder(
    project: Option<&str>,
    info: &crate::embedder::EmbeddingModelInfo,
) -> bool {
    let Ok(generation) = pin_project(project) else {
        return false;
    };
    let manifest_path = generation.join("manifest.json");
    if !manifest_path.exists() {
        return false;
    }
    match aicx_retrieve::Manifest::read_from_path(&manifest_path) {
        Ok(manifest) => {
            let expected = hybrid_embedder_fingerprint(info);
            manifest.embedder_dim == expected.dim
                && manifest.embedder_model == expected.model
                && manifest.embedder_url_hash == expected.url_hash
                && manifest.embedder_distance == expected.distance
        }
        Err(_) => false,
    }
}

/// Rebuild the hybrid lexical + dense + manifest artifacts from the EXISTING
/// committed semantic index, WITHOUT re-embedding (the `aicx repair` recovery
/// path). The committed index already holds every chunk's embedding, so
/// `materialize_hybrid_index` reconstructs the full retrieval surface from it
/// — turning an unqueryable build (dense present, hybrid missing/stale) into a
/// queryable one in seconds instead of a multi-hour re-embed.
///
/// The embedder is loaded only for its model/dimension fingerprint (recorded
/// in the manifest and checked against the committed index); it never
/// re-embeds chunk content.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn repair_hybrid_from_committed(project: Option<&str>) -> Result<aicx_retrieve::Manifest> {
    let index_path = index_path(project)?;
    if !index_path.exists() {
        anyhow::bail!(
            "no committed semantic index at {} — run `aicx index` first (repair only rebuilds \
             hybrid artifacts from existing embeddings; it does not embed)",
            index_path.display()
        );
    }
    let engine = crate::embedder::EmbeddingEngine::new().context(
        "repair needs the embedder for the model/dimension fingerprint (it does NOT re-embed chunks)",
    )?;
    let info = engine.info().clone();
    materialize_hybrid_index(&index_path, project, &info)
}

/// Build-disabled stub for binaries compiled without any embedder feature.
#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub fn repair_hybrid_from_committed(_project: Option<&str>) -> Result<aicx_retrieve::Manifest> {
    anyhow::bail!(
        "repair requires an embedder feature — rebuild with `--features native-embedder` or `--features cloud-embedder`"
    )
}

/// Materialize `indexed/<project>/embeddings.ndjson` from the existing
/// cross-project `_all` semantic index without invoking the embedder.
///
/// The `_all` index already stores full [`IndexEntry`] rows including each
/// vector. For project-scoped fast paths we can stream-filter those rows into
/// a project bucket, rewrite the header with the truthful row count, and then
/// let [`repair_hybrid_from_committed`] build lexical+dense hybrid artifacts
/// from that committed project index. This is a repair/derivation path, not a
/// semantic refresh: any chunks missing from `_all` are necessarily missing
/// from the derived bucket too.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn derive_project_index_from_all(project: &str) -> Result<DerivedProjectIndexStats> {
    if project.trim().is_empty() {
        anyhow::bail!("project is required; refusing to derive the cross-project _all bucket");
    }
    let mut stats = derive_project_indexes_from_all(&[project.to_string()])?;
    stats
        .pop()
        .ok_or_else(|| anyhow::anyhow!("no derived report for project `{project}`"))
}

/// Materialize project-scoped semantic buckets from the existing `_all`
/// semantic index in one streaming pass.
///
/// `projects` is a set of canonical `<owner>/<repo>` slugs. When empty, every
/// project present in `_all` is materialized. This is the public-repo contract
/// repair path for `aicx index`: a user who builds the global semantic index
/// must also get project-scoped `aicx search -p ...` without learning about
/// storage buckets or running one manual derive per project.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn derive_project_indexes_from_all(
    projects: &[String],
) -> Result<Vec<DerivedProjectIndexStats>> {
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::BufReader;

    let source_index_path = index_path(None)?;
    if !source_index_path.exists() {
        anyhow::bail!(
            "no cross-project semantic index at {} — build `_all` first with `aicx index`",
            source_index_path.display()
        );
    }

    let _lock = crate::locks::acquire_exclusive(crate::locks::lance_lock_path()?)?;
    let source = crate::sanitize::open_file_validated(&source_index_path)
        .with_context(|| format!("open _all semantic index: {}", source_index_path.display()))?;
    let mut reader = BufReader::new(source);
    let header_line = read_index_line_capped(
        &mut reader,
        &source_index_path,
        1,
        "cross-project semantic header",
    )
    .with_context(|| format!("read _all header: {}", source_index_path.display()))?
    .ok_or_else(|| {
        anyhow::anyhow!(
            "empty cross-project semantic index: {}",
            source_index_path.display()
        )
    })?;
    let source_header = serde_json::from_str::<IndexHeader>(&header_line)
        .with_context(|| format!("parse _all header: {}", source_index_path.display()))?;

    let requested: BTreeSet<String> = projects
        .iter()
        .map(|project| project.trim())
        .filter(|project| !project.is_empty())
        .map(ToString::to_string)
        .collect();
    let derive_all_projects = requested.is_empty();
    let mut writers: BTreeMap<String, DerivedProjectIndexWriter> = BTreeMap::new();

    for (idx, line) in
        capped_index_lines(reader, &source_index_path, 2, "cross-project semantic data").enumerate()
    {
        let line = line.with_context(|| {
            format!(
                "read _all semantic index line {}: {}",
                idx + 2,
                source_index_path.display()
            )
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let project = extract_project_from_index_line(&line).with_context(|| {
            format!(
                "read project field from _all semantic index line {}: {}",
                idx + 2,
                source_index_path.display()
            )
        })?;
        let Some(project) = project else {
            anyhow::bail!(
                "missing project field in _all semantic index line {}: {}",
                idx + 2,
                source_index_path.display()
            );
        };
        if !derive_all_projects && !requested.contains(&project) {
            continue;
        }
        if !writers.contains_key(&project) {
            let writer =
                DerivedProjectIndexWriter::create(&project, &source_index_path, &source_header)
                    .with_context(|| {
                        format!("create derived project writer for `{project}` from `_all`")
                    })?;
            writers.insert(project.clone(), writer);
        }
        writers
            .get_mut(&project)
            .expect("writer inserted for project")
            .write_row(&line)?;
    }

    if !derive_all_projects {
        let found: BTreeSet<String> = writers.keys().cloned().collect();
        let missing: Vec<String> = requested.difference(&found).cloned().collect();
        if !missing.is_empty() {
            for writer in writers.values() {
                writer.cleanup_tmp();
            }
            anyhow::bail!(
                "no entries for project(s) {} found in {}",
                missing.join(", "),
                source_index_path.display()
            );
        }
    }

    writers
        .into_values()
        .map(DerivedProjectIndexWriter::finalize)
        .collect()
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub fn derive_project_index_from_all(_project: &str) -> Result<DerivedProjectIndexStats> {
    anyhow::bail!(
        "derive requires an embedder feature — rebuild with `--features native-embedder` or `--features cloud-embedder`"
    )
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub fn derive_project_indexes_from_all(
    _projects: &[String],
) -> Result<Vec<DerivedProjectIndexStats>> {
    anyhow::bail!(
        "derive requires an embedder feature — rebuild with `--features native-embedder` or `--features cloud-embedder`"
    )
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn extract_project_from_index_line(line: &str) -> Result<Option<String>> {
    let Some(offset) = line.find("\"project\":") else {
        return Ok(None);
    };
    let tail = &line[offset + "\"project\":".len()..];
    let mut deserializer = serde_json::Deserializer::from_str(tail);
    String::deserialize(&mut deserializer)
        .map(Some)
        .context("parse compact project string")
}

/// Rewrite the placeholder header in `tmp_path` with the truthful one and
/// stream the remaining entries into `final_tmp_path`. Caller renames
/// `final_tmp_path` onto the committed target after this succeeds.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn rewrite_index_with_truthful_header(
    tmp_path: &Path,
    final_tmp_path: &Path,
    header: &IndexHeader,
) -> Result<()> {
    use std::io::{BufReader, BufWriter, Write};

    let src = crate::sanitize::open_file_validated(tmp_path)
        .with_context(|| format!("open tmp index for header rewrite: {}", tmp_path.display()))?;
    let mut src_reader = BufReader::new(src);
    let placeholder = read_index_line_capped(&mut src_reader, tmp_path, 1, "tmp index header")
        .with_context(|| format!("read placeholder header: {}", tmp_path.display()))?;
    if placeholder.is_none() {
        anyhow::bail!("tmp index unexpectedly empty: {}", tmp_path.display());
    }

    let dst = crate::sanitize::create_file_validated(final_tmp_path)
        .with_context(|| format!("create commit-tmp index: {}", final_tmp_path.display()))?;
    let mut dst_writer = BufWriter::new(dst);
    writeln!(dst_writer, "{}", serde_json::to_string(header)?).with_context(|| {
        format!(
            "write truthful header to commit-tmp: {}",
            final_tmp_path.display()
        )
    })?;
    std::io::copy(&mut src_reader, &mut dst_writer).with_context(|| {
        format!(
            "copy entries from {} → {}",
            tmp_path.display(),
            final_tmp_path.display()
        )
    })?;
    dst_writer
        .flush()
        .with_context(|| format!("flush commit-tmp index: {}", final_tmp_path.display()))?;
    Ok(())
}

pub(crate) fn read_committed_index_entries(path: &Path) -> Result<(IndexHeader, Vec<IndexEntry>)> {
    read_committed_index_entries_matching_project(path, None)
}

pub(crate) fn read_committed_index_entries_matching_project(
    path: &Path,
    project_filter: Option<&str>,
) -> Result<(IndexHeader, Vec<IndexEntry>)> {
    use std::io::BufReader;

    let file = crate::sanitize::open_file_validated(path)
        .with_context(|| format!("open committed semantic index: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let header_line = read_index_line_capped(&mut reader, path, 1, "committed semantic header")
        .with_context(|| format!("read header in {}", path.display()))?
        .ok_or_else(|| anyhow::anyhow!("empty committed semantic index: {}", path.display()))?;
    let header = serde_json::from_str::<IndexHeader>(&header_line)
        .with_context(|| format!("parse header in {}", path.display()))?;
    let mut entries = Vec::new();
    let project_needle = project_filter
        .map(|project| {
            serde_json::to_string(project).map(|project_json| format!("\"project\":{project_json}"))
        })
        .transpose()?;
    for (idx, line) in capped_index_lines(reader, path, 2, "committed semantic data").enumerate() {
        let line = line.with_context(|| format!("read line {} in {}", idx + 2, path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(needle) = project_needle.as_deref() {
            // The persistent IndexEntry JSON is compact and includes a
            // top-level `"project":"owner/repo"` field. For `_all` fallback
            // queries this cheap textual guard avoids deserializing large
            // 4096-float embeddings from unrelated projects before the dense
            // leg can apply its exact FilterSet.
            if !line.contains(needle) {
                continue;
            }
        }
        let entry = serde_json::from_str::<IndexEntry>(&line)
            .with_context(|| format!("parse line {} in {}", idx + 2, path.display()))?;
        entries.push(entry);
    }
    Ok((header, entries))
}

pub(crate) fn index_entry_metadata_json(entry: &IndexEntry) -> serde_json::Value {
    serde_json::json!({
        "source_path": entry.path.to_string_lossy(),
        "project": entry.project,
        "agent": entry.agent,
        "date": entry.date,
        "kind": entry.kind,
        "session_id": entry.session_id,
        "frame_kind": entry.frame_kind,
        "cwd": entry.cwd,
    })
}

/// Build-disabled stub for binaries compiled without any embedder feature.
#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub fn write_index(project: Option<&str>, _sample: usize) -> Result<IndexStats> {
    let _ = project;
    let mut stats = IndexStats {
        chunks_total: 0,
        chunks_sampled: 0,
        embeddings_computed: 0,
        embed_errors: 0,
        dimension: None,
        model_id: None,
        model_profile: None,
        fallback_reason: Some(
            "no embedder feature compiled in (rebuild with --features native-embedder or cloud-embedder)".to_string(),
        ),
        elapsed_ms: 0,
        dry_run: false,
        index_path: None,
        resumed_embeddings: 0,
        resume_tmp_path: None,
    };
    Ok(stats)
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
#[derive(Debug, Clone)]
struct ResumeTmpIndex {
    ids: std::collections::HashSet<String>,
    rows: usize,
    needs_newline: bool,
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn load_resume_tmp_index(
    path: &std::path::Path,
    info: &crate::embedder::EmbeddingModelInfo,
) -> Result<Option<ResumeTmpIndex>> {
    use std::collections::HashSet;
    use std::io::{BufReader, Read, Seek, SeekFrom};

    if !path.exists() {
        return Ok(None);
    }

    let file = crate::sanitize::open_file_validated(path)
        .with_context(|| format!("open tmp index checkpoint: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let header_line =
        match read_index_line_capped(&mut reader, path, 1, "tmp index checkpoint header")
            .with_context(|| format!("read tmp header: {}", path.display()))?
        {
            Some(line) => line,
            None => return Ok(None),
        };
    let header: IndexHeader = serde_json::from_str(&header_line)
        .with_context(|| format!("parse tmp header: {}", path.display()))?;
    let profile = info.profile.to_string();
    if header.schema_version != INDEX_SCHEMA_VERSION
        || header.model_id != info.model_id
        || header.model_profile != profile
        || header.dimension != info.dimension
    {
        return Err(anyhow::anyhow!(
            "tmp index checkpoint at {path} is incompatible with the active embedder.\n  \
             checkpoint: schema={cks} model={ckm} profile={ckp} dim={ckd}\n  \
             current   : schema={cur_s} model={cur_m} profile={cur_p} dim={cur_d}\n  \
             they cannot resume each other. fix one of:\n    \
             - rebuild the partial index with the original embedder, or\n    \
             - remove the stale checkpoint and start fresh:\n        \
                 rm {path}",
            path = path.display(),
            cks = header.schema_version,
            ckm = header.model_id,
            ckp = header.model_profile,
            ckd = header.dimension,
            cur_s = INDEX_SCHEMA_VERSION,
            cur_m = info.model_id,
            cur_p = profile,
            cur_d = info.dimension,
        ));
    }

    #[derive(Deserialize)]
    struct ResumeEntry {
        id: String,
    }

    let mut ids = HashSet::new();
    let mut rows = 0usize;
    for (idx, line) in capped_index_lines(reader, path, 2, "tmp index checkpoint data").enumerate()
    {
        let line = line.with_context(|| {
            format!(
                "read tmp index checkpoint line {}: {}",
                idx + 2,
                path.display()
            )
        })?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: ResumeEntry = serde_json::from_str(&line).with_context(|| {
            format!(
                "parse tmp index checkpoint line {}: {}",
                idx + 2,
                path.display()
            )
        })?;
        ids.insert(entry.id);
        rows += 1;
    }

    let mut tail = crate::sanitize::open_file_validated(path)
        .with_context(|| format!("open tmp index tail: {}", path.display()))?;
    let len = tail
        .metadata()
        .with_context(|| format!("stat tmp index: {}", path.display()))?
        .len();
    let needs_newline = if len == 0 {
        false
    } else {
        tail.seek(SeekFrom::End(-1))
            .with_context(|| format!("seek tmp index tail: {}", path.display()))?;
        let mut byte = [0u8; 1];
        tail.read_exact(&mut byte)
            .with_context(|| format!("read tmp index tail: {}", path.display()))?;
        byte[0] != b'\n'
    };

    Ok(Some(ResumeTmpIndex {
        ids,
        rows,
        needs_newline,
    }))
}

/// Incremental baseline parsed from the existing committed index.
///
/// `embedded_ids` captures the row IDs that already live in the
/// committed file. A chunk whose id is already in the committed body
/// never re-embeds under the incremental walk (`--full-rescan` is the
/// explicit refresh path).
///
/// `cutoff` is the `header.generated_at` lifted into a comparable
/// [`std::time::SystemTime`]. It is retained as parsed-and-validated
/// metadata so the loader can still reject a committed file with a
/// malformed timestamp; the partition logic itself no longer consults
/// mtime now that the missing-id rule is authoritative.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
#[derive(Debug, Clone)]
pub(crate) struct IncrementalBaseline {
    #[allow(dead_code)] // validated at parse time; kept for diagnostics & future reconcile mode
    pub(crate) cutoff: std::time::SystemTime,
    pub(crate) embedded_ids: std::collections::HashSet<String>,
    pub(crate) source_chunk_count: usize,
    pub(crate) source_hash_blake3: String,
}

/// Read the committed index at `path`, validate that its header matches
/// the active embedder, and emit an [`IncrementalBaseline`] the caller
/// can hand to [`partition_incremental_files`].
///
/// Returns `Ok(None)` when the committed index does not exist or has no
/// data rows — both cases degrade to a full rebuild, since incremental
/// math against "zero entries with stale generated_at" would silently
/// skip every sidecar older than the cutoff and produce an empty result.
///
/// Header dim / model / profile mismatch returns an `Err` with a
/// recovery hint pointing at `--full-rescan`. Embedder swaps must be
/// explicit, never silent.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn load_incremental_baseline(
    path: &Path,
    info: &crate::embedder::EmbeddingModelInfo,
) -> Result<Option<IncrementalBaseline>> {
    use std::io::BufReader;

    if !path.exists() {
        return Ok(None);
    }

    let file = crate::sanitize::open_file_validated(path)
        .with_context(|| format!("open committed index for incremental: {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let header_line =
        match read_index_line_capped(&mut reader, path, 1, "committed incremental header")
            .with_context(|| format!("read committed header: {}", path.display()))?
        {
            Some(line) => line,
            None => return Ok(None),
        };
    let header: IndexHeader = serde_json::from_str(&header_line)
        .with_context(|| format!("parse committed header: {}", path.display()))?;
    let profile = info.profile.to_string();
    if header.schema_version != INDEX_SCHEMA_VERSION
        || header.model_id != info.model_id
        || header.model_profile != profile
        || header.dimension != info.dimension
    {
        return Err(anyhow::anyhow!(
            "committed semantic index at {path} is incompatible with the active embedder.\n  \
             committed: schema={cks} model={ckm} profile={ckp} dim={ckd}\n  \
             current  : schema={cur_s} model={cur_m} profile={cur_p} dim={cur_d}\n  \
             incremental walk requires a matching embedder. Rebuild from scratch:\n    \
                 aicx index --full-rescan",
            path = path.display(),
            cks = header.schema_version,
            ckm = header.model_id,
            ckp = header.model_profile,
            ckd = header.dimension,
            cur_s = INDEX_SCHEMA_VERSION,
            cur_m = info.model_id,
            cur_p = profile,
            cur_d = info.dimension,
        ));
    }

    let cutoff = chrono::DateTime::parse_from_rfc3339(&header.generated_at)
        .with_context(|| {
            format!(
                "parse header.generated_at ({}) in {}",
                header.generated_at,
                path.display()
            )
        })?
        .with_timezone(&chrono::Utc);
    let cutoff_st: std::time::SystemTime = cutoff.into();

    #[derive(Deserialize)]
    struct IdOnly {
        id: String,
    }

    let mut embedded_ids = std::collections::HashSet::new();
    let mut data_rows = 0usize;
    for (idx, line) in capped_index_lines(reader, path, 2, "committed incremental data").enumerate()
    {
        let line =
            line.with_context(|| format!("read committed line {}: {}", idx + 2, path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        data_rows += 1;
        match serde_json::from_str::<IdOnly>(&line) {
            Ok(row) => {
                embedded_ids.insert(row.id);
            }
            Err(_) => {
                // A corrupt row is rare here (writer commits whole rows or
                // not at all). Tolerate it; query_index will surface the
                // ratio at read time.
            }
        }
    }

    if data_rows == 0 {
        // Header alone, no body — treat as never-built so the operator
        // does not get a silent empty index after the first --full-rescan.
        return Ok(None);
    }

    let source_hash = observed_source_hash_for_index_path(path)
        .with_context(|| format!("hash committed incremental index: {}", path.display()))?;

    Ok(Some(IncrementalBaseline {
        cutoff: cutoff_st,
        embedded_ids,
        source_chunk_count: data_rows,
        source_hash_blake3: aicx_retrieve::source_hash_blake3(&source_hash),
    }))
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn hybrid_manifest_matches_committed_source(
    project: Option<&str>,
    source_chunk_count: usize,
    source_hash_blake3: &str,
) -> bool {
    let Ok(generation) = pin_project(project) else {
        return false;
    };
    let path = generation.join("manifest.json");
    let Ok(manifest) = aicx_retrieve::Manifest::read_from_path(&path) else {
        return false;
    };
    let lexical_schema_prefix = format!("{}:", aicx_retrieve::TANTIVY_SCHEMA_VERSION);
    if !manifest
        .lexical_commit_id
        .starts_with(&lexical_schema_prefix)
    {
        return false;
    }
    manifest.source_chunk_count == source_chunk_count
        && manifest.source_hash_blake3 == source_hash_blake3
}

/// Return the subset of `files` that need to be embedded under the
/// incremental walk.
///
/// **Rule: missing-id always wins.** A chunk whose id is not in the
/// committed body is re-embedded regardless of mtime — this is the
/// shape produced by backup / rsync / quarantine restore, where a real
/// chunk may surface with an mtime older than `generated_at`. Without
/// this rule incremental indexing would silently drop those chunks and
/// only `--full-rescan` could recover them.
///
/// **Crash-recovery guard.** Any id already present in the committed
/// body is skipped here. Refreshing an already-embedded chunk is the
/// explicit job of `--full-rescan`; doing it silently under the
/// incremental walk would risk crash-loop double writes after a
/// partial rebuild.
///
/// Pure function so it can be exercised against a synthetic corpus in
/// tests.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn partition_incremental_files(
    files: &[crate::legacy_archive::StoredContextFile],
    baseline: &IncrementalBaseline,
) -> Vec<crate::legacy_archive::StoredContextFile> {
    files
        .iter()
        .filter(|stored| {
            let entry_id = chunk_id_from_path(&stored.path);
            // Missing-id always wins. A chunk restored from backup /
            // rsync / quarantine may carry an mtime older than the
            // committed `header.generated_at`, but if its id is absent
            // from the committed body we MUST re-embed it — otherwise
            // Layer 2 semantic search silently drifts incomplete and
            // operators are forced into `--full-rescan` to recover.
            // Note: mtime is intentionally not consulted for this case;
            // restored chunks may have any clock value.
            if !baseline.embedded_ids.contains(&entry_id) {
                return true;
            }
            // Crash-recovery guard: id is already in the committed body
            // -> never re-embed under the incremental walk. Genuine
            // refresh / reconcile of an already-embedded chunk is the
            // job of `--full-rescan`, not silent drift here.
            false
        })
        .cloned()
        .collect()
}

/// Incremental seed: copy every data row from the committed index at
/// `target_path` into the open tmp writer. Skips the header line because
/// the caller has already written its own placeholder header into tmp.
/// Returns the number of rows copied so the caller can fold it into
/// `stats.resumed_embeddings` (the entry_count math relies on it).
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn copy_committed_body_into(
    writer: &mut std::io::BufWriter<std::fs::File>,
    target_path: &Path,
) -> Result<usize> {
    use std::io::{BufReader, Write};

    let src = crate::sanitize::open_file_validated(target_path)
        .with_context(|| format!("open committed index for seed: {}", target_path.display()))?;
    let mut reader = BufReader::new(src);
    // Discard the header — caller has already emitted a new placeholder
    // for the tmp file. Done by consuming one capped line.
    let _ = read_index_line_capped(&mut reader, target_path, 1, "committed seed header")
        .with_context(|| format!("read committed seed header: {}", target_path.display()))?;
    let mut rows = 0usize;
    for line in capped_index_lines(reader, target_path, 2, "committed seed data") {
        let line =
            line.with_context(|| format!("read committed body row: {}", target_path.display()))?;
        if line.trim().is_empty() {
            continue;
        }
        writeln!(writer, "{}", line).with_context(|| {
            format!(
                "seed incremental tmp with committed row: {}",
                target_path.display()
            )
        })?;
        rows += 1;
    }
    Ok(rows)
}

fn chunk_id_from_path(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.trim_end_matches(".md").to_string())
        .unwrap_or_else(|| {
            let s = path.to_string_lossy();
            s.replace('/', "_").trim_end_matches(".md").to_string()
        })
}

struct IndexEntryMetadata {
    kind: String,
    session_id: String,
    frame_kind: Option<String>,
    cwd: Option<String>,
}

fn indexed_metadata(entry: &IndexEntry) -> IndexEntryMetadata {
    IndexEntryMetadata {
        kind: if entry.kind.is_empty() {
            infer_kind_from_path(&entry.path)
        } else {
            entry.kind.clone()
        },
        session_id: if entry.session_id.is_empty() {
            infer_session_id_from_path(&entry.path)
        } else {
            entry.session_id.clone()
        },
        frame_kind: entry
            .frame_kind
            .clone()
            .or_else(|| chunk_frame_kind(&entry.path)),
        cwd: entry.cwd.clone().or_else(|| chunk_cwd(&entry.path)),
    }
}

fn infer_kind_from_path(path: &std::path::Path) -> String {
    path.components()
        .filter_map(|component| component.as_os_str().to_str())
        .find_map(|part| crate::timeline::Kind::parse(part).map(|kind| kind.dir_name().to_string()))
        .unwrap_or_else(|| "other".to_string())
}

fn infer_session_id_from_path(path: &std::path::Path) -> String {
    let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
        return "-".to_string();
    };
    let parts = stem.split('_').collect::<Vec<_>>();
    if parts.len() >= 5 {
        parts[3..parts.len() - 1].join("_")
    } else {
        "-".to_string()
    }
}

fn chunk_frame_kind(path: &std::path::Path) -> Option<String> {
    first_metadata_field(path, "frame_kind")
}

fn chunk_cwd(path: &std::path::Path) -> Option<String> {
    first_metadata_field(path, "cwd")
}

fn first_metadata_field(path: &std::path::Path, key: &str) -> Option<String> {
    let content = crate::sanitize::read_to_string_validated(path).ok()?;
    let first = content.lines().next()?.trim();
    if !(first.starts_with('[') && first.ends_with(']')) {
        return None;
    }
    first
        .trim_matches(|ch| ch == '[' || ch == ']')
        .split('|')
        .filter_map(|part| part.trim().split_once(':'))
        .find_map(|(field, value)| {
            (field.trim() == key)
                .then(|| value.trim().to_string())
                .filter(|value| !value.is_empty() && value != "-")
        })
}

/// Query the persistent index for the top `limit` chunks most similar to
/// `query`. Returns an empty `Vec` if the index does not exist yet or
/// the embedder cannot load.
///
/// Pure cosine similarity in-process (no SIMD) — adequate for the tens-of-
/// thousands corpus scale aicx targets in v0.7. When the corpus grows past
/// ~100k chunks per bucket, the storage migrates to Lance + ANN search
/// behind the same `query_index` signature.
#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub fn query_index(
    project: Option<&str>,
    query: &str,
    limit: usize,
    kind_filter: Option<&str>,
    frame_kind_filter: Option<&str>,
) -> Result<Vec<QueryHit>> {
    let path = index_path(project)?;
    if !path.exists() {
        return Ok(Vec::new());
    }

    // Embedder init + query embed runs OUTSIDE the lance lock. A
    // cloud-backend embed can take hundreds of ms on a slow link; a GGUF
    // init can take seconds on cold caches. Holding the shared lance lock
    // across that window blocks concurrent rebuilds (exclusive) and other
    // readers for no good reason — query embeddings do not touch any
    // lance-resource. The lock is re-acquired only for the index file read.
    let mut engine = crate::embedder::EmbeddingEngine::new()
        .with_context(|| "semantic embedder unavailable (optional) for query")?;
    // Egress boundary: the query text may go to a cloud embedding endpoint, so
    // secrets pasted into a query are redacted before they leave the process.
    let redacted_query = crate::redact::redact_secrets(query);
    let query_embedding = engine
        .embed(&redacted_query)
        .with_context(|| "embed query")?;
    drop(engine);

    query_index_with_embedding(
        &path,
        &query_embedding,
        limit,
        kind_filter,
        frame_kind_filter,
    )
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
fn query_index_with_embedding(
    path: &Path,
    query_embedding: &[f32],
    limit: usize,
    kind_filter: Option<&str>,
    frame_kind_filter: Option<&str>,
) -> Result<Vec<QueryHit>> {
    use std::io::BufReader;

    let _lock = crate::locks::acquire_shared(crate::locks::lance_lock_path()?)?;

    // `open_file_validated` validates the path against canonical roots
    // BEFORE opening — blocks any path-traversal attempt that an
    // operator-controlled `project` could inject into the lookup. Index
    // files must always live under the canonical `~/.aicx/indexed` tree.
    let file = crate::sanitize::open_file_validated(path)
        .with_context(|| format!("open index: {}", path.display()))?;
    let mut reader = BufReader::new(file);

    // First line is header
    let header_line = match read_index_line_capped(&mut reader, path, 1, "query index header") {
        Ok(Some(line)) => line,
        Ok(None) => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let header: IndexHeader = serde_json::from_str(&header_line)
        .with_context(|| format!("parse header in {}", path.display()))?;
    if header.dimension != query_embedding.len() {
        return Err(anyhow::anyhow!(
            "dimension mismatch: index has {}, query embedder produced {}",
            header.dimension,
            query_embedding.len()
        ));
    }

    let scan = scan_index_entries(
        capped_index_lines(reader, path, 2, "query index data"),
        query_embedding,
        kind_filter,
        frame_kind_filter,
    )
    .with_context(|| format!("scan index entries in {}", path.display()))?;

    enforce_index_integrity(path, &scan)?;

    Ok(finalize_query_hits(scan.hits, limit))
}

fn enforce_index_integrity(path: &Path, scan: &ScanResult) -> Result<()> {
    if scan.corrupt_count == 0 {
        return Ok(());
    }

    let rate = scan.corrupt_count as f64 / scan.total_data_lines.max(1) as f64;
    if scan.total_data_lines >= CORRUPT_MIN_SAMPLE && rate > CORRUPT_RATE_FAIL_FAST {
        return Err(anyhow::anyhow!(
            "index integrity failure in {}: {} of {} data lines ({:.1}%) failed to parse — exceeds {:.0}% threshold. Recovery: `aicx index --full-rescan --project <name>` to rebuild from catalog-backed extracts.",
            path.display(),
            scan.corrupt_count,
            scan.total_data_lines,
            rate * 100.0,
            CORRUPT_RATE_FAIL_FAST * 100.0,
        ));
    }

    tracing::warn!(
        target: "aicx::vector_index",
        corrupt = scan.corrupt_count,
        total = scan.total_data_lines,
        rate_pct = rate * 100.0,
        threshold_pct = CORRUPT_RATE_FAIL_FAST * 100.0,
        index = %path.display(),
        "index integrity: corrupt NDJSON lines tolerated below fail-fast threshold"
    );

    Ok(())
}

/// Sort `hits` by cosine score descending and cap at `limit`.
///
/// Pure post-scan tail of [`query_index`]. Extracted so the limit contract
/// (bug #32: caller-supplied `limit` is honored — never returns > `limit`
/// rows) can be unit-tested without standing up an embedder.
///
/// Safe to truncate here because the scan filters (`kind` / `frame_kind`)
/// are already pushed down into [`scan_index_entries`]: the pool fed in
/// is filter-saturated, so the truncate cannot re-introduce bug #31's
/// silent-empty pathology on the legacy path.
pub fn finalize_query_hits(mut hits: Vec<QueryHit>, limit: usize) -> Vec<QueryHit> {
    hits.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(limit);
    hits
}

/// Result of scanning the data-line region of a persistent NDJSON index.
///
/// Returned by [`scan_index_entries`] so the caller (`query_index`) can
/// apply integrity policy (warn vs fail-fast on corrupt rows) once, at the
/// orchestration layer, instead of scattering threshold decisions through
/// the row loop.
#[derive(Debug, Default)]
pub struct ScanResult {
    /// Hits accumulated from successfully parsed entries, filter-applied
    /// (kind / frame_kind). Not yet sorted or truncated.
    pub hits: Vec<QueryHit>,
    /// Total non-empty lines observed after the header. Includes lines
    /// that failed to parse (counted in `corrupt_count`).
    pub total_data_lines: usize,
    /// Count of lines that failed `serde_json::from_str` into
    /// [`IndexEntry`]. A non-zero value here is the operator signal that
    /// the index has live-tail race damage or a writer crashed mid-flush.
    pub corrupt_count: usize,
}

/// Scan the data-line region of an opened NDJSON index, score each entry
/// against `query_embedding`, and surface a count of unparseable rows.
///
/// This is the pure core of the query path — no filesystem, no embedder,
/// no lock acquisition — so it can be exercised in unit tests with
/// synthetic inputs. The caller is responsible for header validation
/// (schema_version, dimension) before invoking; this function trusts that
/// gate.
///
/// On `Err`, the IO read itself failed (corrupt OS-level state, not
/// per-row parse failure). Per-row JSON parse errors are folded into
/// `ScanResult.corrupt_count` so the caller can apply policy
/// (`CORRUPT_RATE_FAIL_FAST`) once, at the orchestration layer.
pub fn scan_index_entries(
    lines: impl Iterator<Item = std::io::Result<String>>,
    query_embedding: &[f32],
    kind_filter: Option<&str>,
    frame_kind_filter: Option<&str>,
) -> Result<ScanResult> {
    let mut result = ScanResult::default();
    for line in lines {
        let line = line?;
        if line.is_empty() {
            continue;
        }
        result.total_data_lines += 1;
        let entry: IndexEntry = match serde_json::from_str(&line) {
            Ok(e) => e,
            Err(err) => {
                result.corrupt_count += 1;
                if result.corrupt_count <= CORRUPT_WARN_HEAD {
                    tracing::warn!(
                        target: "aicx::vector_index",
                        occurrence = result.corrupt_count,
                        error = %err,
                        "corrupt NDJSON line in index"
                    );
                }
                continue;
            }
        };
        let metadata = indexed_metadata(&entry);
        if let Some(kind) = kind_filter
            && metadata.kind != kind
        {
            continue;
        }
        if let Some(frame_kind) = frame_kind_filter
            && metadata.frame_kind.as_deref() != Some(frame_kind)
        {
            continue;
        }
        let score = cosine_similarity(query_embedding, &entry.embedding);
        result.hits.push(QueryHit {
            id: entry.id,
            project: entry.project,
            agent: entry.agent,
            date: entry.date,
            path: entry.path,
            kind: metadata.kind,
            session_id: metadata.session_id,
            frame_kind: metadata.frame_kind,
            cwd: metadata.cwd,
            score,
        });
    }
    Ok(result)
}

/// Query stub for builds without an embedder feature.
#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub fn query_index(
    _project: Option<&str>,
    _query: &str,
    _limit: usize,
    _kind_filter: Option<&str>,
    _frame_kind_filter: Option<&str>,
) -> Result<Vec<QueryHit>> {
    Ok(Vec::new())
}

#[cfg(test)]
mod iter3_tests;

/// Cosine similarity between two equal-length vectors. Returns `0.0`
/// when either vector is the zero vector (avoids NaN).
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    let mut dot: f32 = 0.0;
    let mut norm_a: f32 = 0.0;
    let mut norm_b: f32 = 0.0;
    for (x, y) in a.iter().zip(b.iter()) {
        dot += x * y;
        norm_a += x * x;
        norm_b += y * y;
    }
    if norm_a == 0.0 || norm_b == 0.0 {
        0.0
    } else {
        dot / (norm_a.sqrt() * norm_b.sqrt())
    }
}

/// Take the first `max_bytes` bytes of `s`, but never split a UTF-8
/// codepoint. Returns owned `String` with no truncation marker.
///
/// Distinct from [`aicx_parser::chunker`]'s display-oriented truncate
/// (which appends `"...[truncated]"`) — this one returns raw bytes only,
/// which is what embedders want: the marker would just become more
/// tokens consuming context-window budget for zero retrieval value.
///
/// Public so downstream lib consumers (loctree, loct-io binary bundle)
/// reuse the same codepoint-safe truncation logic when feeding the
/// embedder, instead of each crate rolling its own slice + boundary
/// loop.
pub fn take_prefix_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].to_string()
}

/// Render a human-friendly summary of [`IndexStats`] for stderr.
pub fn render_stats_text(stats: &IndexStats) -> String {
    let mut out = String::new();
    if stats.dry_run {
        out.push_str("aicx index — dry-run report\n");
    } else {
        out.push_str("aicx index — materialization report\n");
    }
    out.push_str(&format!("  chunks_total:        {}\n", stats.chunks_total));
    out.push_str(&format!(
        "  chunks_sampled:      {}\n",
        stats.chunks_sampled
    ));
    out.push_str(&format!(
        "  embeddings_computed: {}\n",
        stats.embeddings_computed
    ));
    if stats.resumed_embeddings > 0 {
        out.push_str(&format!(
            "  resumed_embeddings:  {}\n",
            stats.resumed_embeddings
        ));
    }
    out.push_str(&format!("  embed_errors:        {}\n", stats.embed_errors));
    if let Some(dim) = stats.dimension {
        out.push_str(&format!("  dimension:           {}\n", dim));
    }
    if let Some(model) = stats.model_id.as_deref() {
        out.push_str(&format!("  model:               {}\n", model));
    }
    if let Some(profile) = stats.model_profile.as_deref() {
        out.push_str(&format!("  profile:             {}\n", profile));
    }
    out.push_str(&format!("  elapsed_ms:          {}\n", stats.elapsed_ms));
    if let Some(eta) = stats.full_index_eta_secs() {
        out.push_str(&format!("  full_index_eta_secs: {} (estimated)\n", eta));
    }
    if let Some(reason) = stats.fallback_reason.as_deref() {
        out.push_str(&format!("  fallback_reason:     {}\n", reason));
    }
    if let Some(path) = stats.resume_tmp_path.as_deref() {
        out.push_str(&format!("  resume_tmp_path:     {}\n", path.display()));
    }
    if stats.dry_run {
        out.push_str("  note: dry-run only; omit `--dry-run` to materialize the semantic index.\n");
    }
    out
}

/// Render the same stats as a single JSON object for machine consumers.
pub fn render_stats_json(stats: &IndexStats) -> Result<String> {
    Ok(serde_json::to_string(stats)?)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod source_hybrid_publish_tests {
    use super::*;
    use aicx_retrieve::{ChunkRef, DenseChunkRef, EmbedderFingerprint, MMAP_DENSE_KIND};

    #[test]
    fn publish_source_hybrid_writes_dense_mmap_and_manifest() {
        let root = crate::test_home::isolated_home!();
        std::fs::create_dir_all(root.join("indexed/_all/hybrid")).unwrap();

        let chunk = ChunkRef {
            id: "claude:sess-1".into(),
            source_path: "/tmp/sess-1.jsonl".into(),
            text: "hello hybrid semantic publish".into(),
            metadata: serde_json::json!({"agent": "claude", "project": "Loctree/aicx"}),
        };
        let dense = DenseChunkRef {
            chunk: chunk.clone(),
            embedding: vec![0.1, 0.2, 0.3, 0.4],
        };
        let fp = EmbedderFingerprint::new("test-model", "http://test/embed", 4, "cosine");
        let manifest =
            publish_source_hybrid_generation(&[chunk], &[dense], "fp-test-source", &fp).unwrap();
        assert_eq!(manifest.dense_kind, MMAP_DENSE_KIND);
        assert_eq!(manifest.dense_count, 1);
        assert_eq!(manifest.lexical_doc_count, 1);
        assert_eq!(manifest.embedder_dim, 4);
        let generation_dir = hybrid_index_dir(None).unwrap();
        assert!(
            generation_dir
                .join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME)
                .is_file()
        );
        assert!(!current_dense_not_built().unwrap());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn sample_chunk(id: &str, text: &str) -> ChunkRef {
        ChunkRef {
            id: id.into(),
            source_path: format!("/tmp/{id}.jsonl"),
            text: text.into(),
            metadata: serde_json::json!({"agent": "claude", "project": "Loctree/aicx"}),
        }
    }

    fn remaining_dense_generations(hybrid_root: &std::path::Path) -> Vec<String> {
        let gens = hybrid_root.join("generations");
        let mut names = Vec::new();
        let Ok(read_dir) = std::fs::read_dir(&gens) else {
            return names;
        };
        for entry in read_dir.flatten() {
            if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let path = entry.path();
            if super::generation_has_dense(&path) {
                names.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        names
    }

    #[test]
    fn lexical_publish_carries_matching_dense_but_refuses_downgrade() {
        let root = crate::test_home::isolated_home!();
        std::fs::create_dir_all(root.join("indexed/_all/hybrid")).unwrap();

        let chunk = sample_chunk("claude:sess-keep-dense", "hello hybrid then lexical");
        let dense = DenseChunkRef {
            chunk: chunk.clone(),
            embedding: vec![0.1, 0.2, 0.3, 0.4],
        };
        let fp = EmbedderFingerprint::new("test-model", "http://test/embed", 4, "cosine");
        publish_source_hybrid_generation(
            std::slice::from_ref(&chunk),
            &[dense],
            "fp-keep-dense-0",
            &fp,
        )
        .unwrap();

        let lexical =
            publish_source_lexical_generation(std::slice::from_ref(&chunk), "fp-keep-dense-0")
                .expect("lexical publish after dense");
        assert!(
            lexical.dense_count > 0,
            "lexical publish must not drop dense_count to 0 when the previous CURRENT had dense; got dense_count={} dense_kind={}",
            lexical.dense_count,
            lexical.dense_kind
        );
        assert_ne!(lexical.dense_kind, "optional_not_built");
        let current = hybrid_index_dir(None).unwrap();
        lexical
            .open_dense_payload(&current)
            .expect("same-corpus carry must remain queryable");
        assert!(
            current
                .join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME)
                .is_file(),
            "carried dense mmap must live in the published generation"
        );

        for i in 2..=5 {
            let error = publish_source_lexical_generation(
                std::slice::from_ref(&chunk),
                &format!("fp-keep-dense-{i}"),
            )
            .unwrap_err();
            assert!(
                matches!(
                    error.downcast_ref::<aicx_retrieve::RetrieveError>(),
                    Some(aicx_retrieve::RetrieveError::SemanticGenerationDowngrade { .. })
                ),
                "changed corpus {i} must fail with an explicit admission error: {error:#}"
            );
            assert_eq!(hybrid_index_dir(None).unwrap(), current);
            assert!(!current_dense_not_built().unwrap());
        }

        let hybrid_root = hybrid_root_dir(None).unwrap();
        let rejected = hybrid_root.join("generations/g-rejected-lexical");
        write_stub_generation(&hybrid_root, "g-rejected-lexical", false);
        let error = publish_hybrid_generation(&hybrid_root, &rejected).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<aicx_retrieve::RetrieveError>(),
            Some(aicx_retrieve::RetrieveError::SemanticGenerationDowngrade { .. })
        ));
        assert_eq!(hybrid_index_dir(None).unwrap(), current);
        let dense_left = remaining_dense_generations(&hybrid_root);
        assert!(
            !dense_left.is_empty(),
            "retention must not delete the last generation that still has dense"
        );
        let current_manifest = aicx_retrieve::Manifest::read_from_path(
            &hybrid_index_dir(None).unwrap().join("manifest.json"),
        )
        .unwrap();
        assert!(
            current_manifest.dense_count > 0,
            "a refused source refresh must leave the semantic generation active"
        );
        assert_eq!(
            current_manifest.source_hash_blake3,
            lexical.source_hash_blake3
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_dense_payload_is_not_current_or_carried_forward() {
        let root = crate::test_home::isolated_home!();
        std::fs::create_dir_all(root.join("indexed/_all/hybrid")).unwrap();
        let chunk = sample_chunk("claude:corrupt", "valid lexical source");
        let dense = DenseChunkRef {
            chunk: chunk.clone(),
            embedding: vec![1.0, 0.0],
        };
        let fp = EmbedderFingerprint::new("test", "http://test/embed", 2, "cosine");
        publish_source_hybrid_generation(std::slice::from_ref(&chunk), &[dense], "corpus", &fp)
            .unwrap();
        let current = hybrid_index_dir(None).unwrap();
        let mut manifest =
            aicx_retrieve::Manifest::read_from_path(&current.join("manifest.json")).unwrap();
        manifest.source_hash_blake3 = "ab".repeat(32);
        manifest
            .write_to_path(&current.join("manifest.json"))
            .unwrap();
        assert!(
            current_dense_not_built().unwrap(),
            "file presence cannot mask a header/hash mismatch"
        );
        let next =
            publish_source_lexical_generation(std::slice::from_ref(&chunk), "corpus").unwrap();
        assert_eq!(next.dense_count, 0);
        assert!(current_dense_not_built().unwrap());
        let _ = std::fs::remove_dir_all(root);
    }

    fn write_stub_generation(hybrid_root: &std::path::Path, name: &str, dense: bool) {
        use aicx_retrieve::Manifest;
        let dir = hybrid_root.join("generations").join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = Manifest {
            schema_version: "2.0".to_string(),
            generation_id: name.to_string(),
            writer_version: env!("CARGO_PKG_VERSION").to_string(),
            build_id: "test".to_string(),
            source_chunk_count: 1,
            semantic_input_contract: None,
            source_policy_fingerprint: None,
            dense_payload_blake3: None,
            dense_payload_identity: None,
            source_hash_blake3: "ab".repeat(32),
            embedder_model: if dense {
                "test-model".to_string()
            } else {
                "optional".to_string()
            },
            embedder_url_hash: if dense {
                "hash".to_string()
            } else {
                "not_built".to_string()
            },
            embedder_dim: if dense { 4 } else { 0 },
            embedder_distance: "cosine".to_string(),
            dense_count: usize::from(dense),
            dense_kind: if dense {
                MMAP_DENSE_KIND.to_string()
            } else {
                "optional_not_built".to_string()
            },
            lexical_commit_id: aicx_retrieve::TANTIVY_SCHEMA_VERSION.to_string(),
            lexical_doc_count: 1,
            build_started_at: Manifest::now_utc(),
            build_completed_at: Manifest::now_utc(),
            build_wall_seconds: 1,
            fusion_algorithm: "rrf".to_string(),
            fusion_k: aicx_retrieve::RRF_K_DEFAULT,
        };
        manifest.write_to_path(&dir.join("manifest.json")).unwrap();
        if dense {
            use aicx_retrieve::{DenseChunkRef, DenseIndex, Distance, MmapDenseAdapter};
            let mut index = MmapDenseAdapter::create(
                dir.join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME),
                4,
                Distance::Cosine,
                [0xab; 32],
            );
            index
                .build(&[DenseChunkRef {
                    chunk: sample_chunk(name, "retention fixture"),
                    embedding: vec![1.0, 0.0, 0.0, 0.0],
                }])
                .unwrap();
        }
    }

    #[test]
    fn retention_keeps_noncanonical_generation_names() {
        let root = std::env::temp_dir().join(format!(
            "aicx-retain-last-dense-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        let hybrid_root = root.join("hybrid");
        std::fs::create_dir_all(hybrid_root.join("generations")).unwrap();

        write_stub_generation(&hybrid_root, "g-2026-01-01T00-00-00Z-dense1", true);
        write_stub_generation(&hybrid_root, "g-2026-01-02T00-00-00Z-lex1", false);
        write_stub_generation(&hybrid_root, "g-2026-01-03T00-00-00Z-lex2", false);
        write_stub_generation(&hybrid_root, "g-2026-01-04T00-00-00Z-lex3", false);

        generations::prune(&hybrid_root).unwrap();

        let gens = hybrid_root.join("generations");
        assert!(
            gens.join("g-2026-01-01T00-00-00Z-dense1").is_dir(),
            "the last dense generation must survive retention even when CURRENT is lexical-only"
        );
        assert!(
            gens.join("g-2026-01-02T00-00-00Z-lex1").exists(),
            "unknown names must be preserved"
        );
        assert!(gens.join("g-2026-01-03T00-00-00Z-lex2").is_dir());
        assert!(gens.join("g-2026-01-04T00-00-00Z-lex3").is_dir());

        let corrupt = "g-2026-01-05T00-00-00Z-corrupt";
        write_stub_generation(&hybrid_root, corrupt, true);
        std::fs::write(
            gens.join(corrupt)
                .join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME),
            b"truncated",
        )
        .unwrap();
        generations::prune(&hybrid_root).unwrap();
        assert!(
            gens.join("g-2026-01-01T00-00-00Z-dense1").is_dir(),
            "a corrupt current payload must not displace the last usable dense generation"
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
