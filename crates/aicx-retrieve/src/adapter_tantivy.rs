// Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use aicx_parser::normalize_query;
use anyhow::{Context, Result, anyhow};
use tantivy::TantivyError;
use tantivy::collector::{FilterCollector, TopDocs};
use tantivy::directory::error::{
    DeleteError, LockError, OpenDirectoryError, OpenReadError, OpenWriteError,
};
use tantivy::directory::{
    AntiCallToken, Directory, DirectoryLock, FileHandle, FileSlice, Lock, META_LOCK, MmapDirectory,
    TerminatingWrite, WatchCallback, WatchHandle, WritePtr,
};
use tantivy::query::{
    AllQuery, BooleanQuery, ConstScoreQuery, PhraseQuery, Query, QueryParser, TermQuery,
};
use tantivy::schema::{
    FAST, Field, INDEXED, IndexRecordOption, STORED, STRING, Schema, TantivyDocument,
    TextFieldIndexing, TextOptions, Value,
};
use tantivy::tokenizer::{
    LowerCaser, RemoveLongFilter, SimpleTokenizer, TextAnalyzer, Token, TokenFilter, TokenStream,
    Tokenizer,
};
use tantivy::{DocAddress, Index, IndexWriter, Score, Searcher, Term, doc};
use tantivy_stemmers::algorithms;

use crate::{ChunkRef, FilterSet, Hit, LexicalCommitId, LexicalIndex, LexicalQuery, RetrieveError};

pub const TANTIVY_KIND: &str = "tantivy_lexical";
pub const TANTIVY_SCHEMA_VERSION: &str = "tantivy_lexical_v3_folded_dictation";
pub const TANTIVY_INDEX_DIR: &str = "tantivy_lex";
/// Query-time project tier stamped on a hit. 2 = project and a real body
/// line, 1 = project only, 0 = text or echo. Not an indexed field.
pub const LEXICAL_PROJECT_TIER_META: &str = "lexical_project_tier";
/// The only query occurrences in this body are search-command echoes.
pub const LEXICAL_ECHO_ONLY_META: &str = "lexical_echo_only";
/// Echoes repeat the query and fill the first BM25 window. Scan one extra
/// window so a genuine hit is still in hand before the cutoff.
const ECHO_SCAN_WINDOWS: usize = 2;

const BODY_TOKENIZER: &str = "aicx_body_pl_en";
const FOLDED_TOKENIZER: &str = "aicx_folded_pl_en";
const COMPACT_TOKENIZER: &str = "aicx_compact";
const MAX_DICTATION_QUERY_TERMS: usize = 16;
const MIN_DICTATION_JOIN_CHARS: usize = 4;
const MAX_DICTATION_JOIN_CHARS: usize = 48;
const WRITER_HEAP_BYTES: usize = 50_000_000;

/// Parser diagnostic without the query text: only the error class before the
/// first `:` survives, so pasted secrets or huge payloads never reach logs.
fn query_error_detail(error: &tantivy::query::QueryParserError) -> String {
    let rendered = error.to_string();
    let class = rendered.split(':').next().unwrap_or("").trim();
    let class = if class.is_empty() || class.len() > 80 {
        "query syntax error"
    } else {
        class
    };
    format!("{class} (query text withheld); no searchable terms remain")
}

/// Query-time evidence class used to keep durable decisions above narration.
///
/// Explicit invariants about concrete subjects outrank ordinary decisions,
/// which outrank substantive prose. Progress reports, questions, boilerplate,
/// and benchmark echoes are noise even when they repeat every query token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LexicalEvidenceClass {
    Noise,
    Substantive,
    SubjectDecision,
    ExplicitInvariant,
}

/// Classify one excerpt by its evidence for a decision.
///
/// A durable signal needs both strong decision/constraint language and a
/// concrete subject (identifier, path, code symbol, or named ALL-CAPS
/// surface). Explicit `decision:` / `contract:` / `invariant:` markers may
/// override the narration blocklist, but only when that concrete subject is
/// present.
pub fn classify_lexical_evidence(excerpt: &str) -> LexicalEvidenceClass {
    let candidate = clean_excerpt_candidate(excerpt);
    if candidate.is_empty() || is_lexical_boilerplate(candidate) {
        return LexicalEvidenceClass::Noise;
    }

    let normalized = candidate.to_lowercase();
    let concrete_subject = has_concrete_subject(candidate);
    if concrete_subject && has_explicit_marker(candidate, &normalized) {
        return LexicalEvidenceClass::ExplicitInvariant;
    }
    if is_blocked_narration(candidate, &normalized) {
        return LexicalEvidenceClass::Noise;
    }
    if concrete_subject && has_strong_decision_language(&normalized) {
        return LexicalEvidenceClass::SubjectDecision;
    }
    LexicalEvidenceClass::Substantive
}

/// Whether an excerpt is structural/frontmatter noise rather than content.
pub fn is_lexical_boilerplate(excerpt: &str) -> bool {
    is_boilerplate_excerpt(clean_excerpt_candidate(excerpt))
}

/// Strict read-only wrapper around [`MmapDirectory`] for committed generations.
///
/// Published AICX generations are immutable once switched via `CURRENT`.
/// Tantivy's stock [`MmapDirectory::acquire_lock`] opens `.tantivy-meta.lock`
/// with `O_WRONLY | O_CREAT` when constructing a reader, which fails with
/// `EPERM` inside read-only sandboxes (for example Codex workspace-write
/// sessions where `~/.aicx` is readable but not writable) and would otherwise
/// touch disk during read-only probes such as `aicx doctor`.
///
/// This directory delegates all read operations to [`MmapDirectory`], satisfies
/// Tantivy's read-path `META_LOCK` without touching disk, and fails closed with
/// `PermissionDenied` on any write, delete, sync, or writer-lock request.
#[derive(Debug, Clone)]
struct ReadOnlyMmapDirectory(MmapDirectory);

impl ReadOnlyMmapDirectory {
    fn open(path: &Path) -> std::result::Result<Self, OpenDirectoryError> {
        MmapDirectory::open(path).map(Self)
    }

    fn read_only_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "read-only tantivy directory refuses write operations",
        )
    }
}

impl Directory for ReadOnlyMmapDirectory {
    fn get_file_handle(
        &self,
        path: &Path,
    ) -> std::result::Result<Arc<dyn FileHandle>, OpenReadError> {
        self.0.get_file_handle(path)
    }

    fn open_read(&self, path: &Path) -> std::result::Result<FileSlice, OpenReadError> {
        self.0.open_read(path)
    }

    fn delete(&self, path: &Path) -> std::result::Result<(), DeleteError> {
        Err(DeleteError::IoError {
            io_error: Arc::new(Self::read_only_error()),
            filepath: path.to_path_buf(),
        })
    }

    fn exists(&self, path: &Path) -> std::result::Result<bool, OpenReadError> {
        self.0.exists(path)
    }

    fn open_write(&self, path: &Path) -> std::result::Result<WritePtr, OpenWriteError> {
        Err(OpenWriteError::wrap_io_error(
            Self::read_only_error(),
            path.to_path_buf(),
        ))
    }

    fn atomic_read(&self, path: &Path) -> std::result::Result<Vec<u8>, OpenReadError> {
        self.0.atomic_read(path)
    }

    fn atomic_write(&self, _path: &Path, _data: &[u8]) -> io::Result<()> {
        Err(Self::read_only_error())
    }

    fn sync_directory(&self) -> io::Result<()> {
        Err(Self::read_only_error())
    }

    fn acquire_lock(&self, lock: &Lock) -> std::result::Result<DirectoryLock, LockError> {
        if lock.filepath == META_LOCK.filepath {
            // Committed AICX generations are write-once; reader open must never
            // create or write-open `.tantivy-meta.lock`.
            return Ok(DirectoryLock::from(Box::new(())));
        }
        Err(LockError::wrap_io_error(Self::read_only_error()))
    }

    fn watch(&self, _watch_callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        Ok(WatchHandle::empty())
    }
}

type WriteCheck = Arc<dyn Fn(u64) -> io::Result<()> + Send + Sync>;

#[derive(Clone)]
struct CheckedDirectory {
    inner: MmapDirectory,
    check: WriteCheck,
    allocation: Arc<std::sync::Mutex<()>>,
}

impl std::fmt::Debug for CheckedDirectory {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("CheckedDirectory")
            .field(&self.inner)
            .finish()
    }
}

impl Directory for CheckedDirectory {
    fn get_file_handle(&self, path: &Path) -> Result<Arc<dyn FileHandle>, OpenReadError> {
        self.inner.get_file_handle(path)
    }

    fn exists(&self, path: &Path) -> Result<bool, OpenReadError> {
        self.inner.exists(path)
    }

    fn delete(&self, path: &Path) -> Result<(), DeleteError> {
        self.inner.delete(path)
    }

    fn open_write(&self, path: &Path) -> Result<WritePtr, OpenWriteError> {
        let _allocation = self
            .allocation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (self.check)(4096).map_err(|error| OpenWriteError::wrap_io_error(error, path.into()))?;
        let (writer, _) = self.inner.open_write(path)?.into_parts();
        Ok(io::BufWriter::with_capacity(
            64 * 1024,
            Box::new(CheckedWriter {
                writer,
                check: self.check.clone(),
                allocation: self.allocation.clone(),
            }),
        ))
    }

    fn atomic_read(&self, path: &Path) -> Result<Vec<u8>, OpenReadError> {
        self.inner.atomic_read(path)
    }

    fn atomic_write(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        let _allocation = self
            .allocation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        (self.check)(data.len() as u64 + 4096)?;
        self.inner.atomic_write(path, data)
    }

    fn sync_directory(&self) -> io::Result<()> {
        self.inner.sync_directory()
    }

    fn acquire_lock(&self, lock: &Lock) -> Result<DirectoryLock, LockError> {
        self.inner.acquire_lock(lock)
    }

    fn watch(&self, callback: WatchCallback) -> tantivy::Result<WatchHandle> {
        self.inner.watch(callback)
    }
}

struct CheckedWriter {
    writer: Box<dyn TerminatingWrite + Send + Sync>,
    check: WriteCheck,
    allocation: Arc<std::sync::Mutex<()>>,
}

impl Write for CheckedWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let _allocation = self
            .allocation
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        // BufWriter can bypass its buffer on large writes.
        let data = &data[..data.len().min(64 * 1024)];
        (self.check)(data.len() as u64 + 4096)?;
        self.writer.write(data)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl TerminatingWrite for CheckedWriter {
    fn terminate_ref(&mut self, token: AntiCallToken) -> io::Result<()> {
        self.writer.terminate_ref(token)
    }
}

fn is_access_denied_io(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
    )
}

fn is_open_dir_access_denied(err: &OpenDirectoryError) -> bool {
    match err {
        OpenDirectoryError::IoError { io_error, .. }
        | OpenDirectoryError::FailedToCreateTempDir(io_error) => is_access_denied_io(io_error),
        OpenDirectoryError::DoesNotExist(_) | OpenDirectoryError::NotADirectory(_) => false,
    }
}

fn is_open_read_access_denied(err: &OpenReadError) -> bool {
    match err {
        OpenReadError::IoError { io_error, .. } => is_access_denied_io(io_error),
        OpenReadError::FileDoesNotExist(_) | OpenReadError::IncompatibleIndex(_) => false,
    }
}

fn is_open_write_access_denied(err: &OpenWriteError) -> bool {
    match err {
        OpenWriteError::IoError { io_error, .. } => is_access_denied_io(io_error),
        OpenWriteError::FileAlreadyExists(_) => false,
    }
}

fn is_lock_access_denied(err: &LockError) -> bool {
    match err {
        LockError::IoError(io_error) => is_access_denied_io(io_error),
        LockError::LockBusy => false,
    }
}

fn is_tantivy_access_denied(err: &TantivyError) -> bool {
    match err {
        TantivyError::IoError(io_error) => is_access_denied_io(io_error),
        TantivyError::OpenDirectoryError(dir_err) => is_open_dir_access_denied(dir_err),
        TantivyError::OpenReadError(read_err) => is_open_read_access_denied(read_err),
        TantivyError::OpenWriteError(write_err) => is_open_write_access_denied(write_err),
        TantivyError::LockFailure(lock_err, _) => is_lock_access_denied(lock_err),
        _ => false,
    }
}

/// Returns `true` when an error chain originates from filesystem permissions or
/// a read-only mount/sandbox (`EPERM`, `EACCES`, `EROFS`), so callers do not
/// misreport an unreadable healthy index as corrupt.
pub fn is_access_denied_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(io_err) = cause.downcast_ref::<io::Error>() {
            return is_access_denied_io(io_err);
        }
        if let Some(tantivy_err) = cause.downcast_ref::<TantivyError>() {
            return is_tantivy_access_denied(tantivy_err);
        }
        if let Some(dir_err) = cause.downcast_ref::<OpenDirectoryError>() {
            return is_open_dir_access_denied(dir_err);
        }
        if let Some(read_err) = cause.downcast_ref::<OpenReadError>() {
            return is_open_read_access_denied(read_err);
        }
        if let Some(write_err) = cause.downcast_ref::<OpenWriteError>() {
            return is_open_write_access_denied(write_err);
        }
        if let Some(lock_err) = cause.downcast_ref::<LockError>() {
            return is_lock_access_denied(lock_err);
        }
        false
    })
}

/// Tantivy-backed BM25 implementation of [`LexicalIndex`].
pub struct TantivyAdapter {
    pub index: Index,
    pub schema: Schema,
    pub writer: Option<IndexWriter>,
    pub commit_id: LexicalCommitId,
    pub doc_count: usize,
    pub dir: PathBuf,
    fields: TantivyFields,
    _lease: Option<fs::File>,
    check_write: Option<WriteCheck>,
}

#[derive(Clone)]
struct TantivyFields {
    id: Field,
    source_path: Field,
    body: Field,
    search_folded: Field,
    search_compact: Field,
    agent: Field,
    date: Field,
    project: Field,
    metadata_json: Field,
    agent_filter: Field,
    date_filter: Field,
    project_filter: Field,
}

impl TantivyAdapter {
    pub fn new(base_dir: PathBuf) -> Result<Self> {
        let dir = base_dir.join(TANTIVY_INDEX_DIR);
        fs::create_dir_all(&dir)
            .with_context(|| format!("create tantivy dir {}", dir.display()))?;

        let (schema, _) = build_schema();
        let index = if dir.join("meta.json").exists() {
            Index::open_in_dir(&dir)
                .with_context(|| format!("open tantivy index {}", dir.display()))?
        } else {
            Index::create_in_dir(&dir, schema.clone())
                .with_context(|| format!("create tantivy index {}", dir.display()))?
        };
        Self::from_index(dir, index)
    }

    pub fn set_write_check(
        &mut self,
        check: impl Fn(u64) -> io::Result<()> + Send + Sync + 'static,
    ) {
        self.check_write = Some(Arc::new(check));
    }

    /// Open a committed lexical index without initializing a missing artifact
    /// or requiring write access to `.tantivy-meta.lock`.
    /// Search, steer, intents, and doctor readers must use this rather than
    /// the writer's create-or-open path.
    pub fn open_existing(base_dir: PathBuf) -> Result<Self> {
        let dir = base_dir.join(TANTIVY_INDEX_DIR);
        let lease = if base_dir
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|n| n == "generations")
        {
            #[cfg(unix)]
            let file = aicx_parser::sanitize::open_file_validated(&base_dir)?;
            #[cfg(not(unix))]
            let file = {
                let path = base_dir.join(".lease");
                if path.try_exists()? {
                    aicx_parser::sanitize::open_file_validated(&path)?
                } else {
                    // Cleanup keeps pre-lease Windows generations.
                    return Self::open_read_only(dir, None);
                }
            };
            file.try_lock_shared()?;
            Some(file)
        } else {
            None
        };
        Self::open_read_only(dir, lease)
    }

    fn open_read_only(dir: PathBuf, lease: Option<fs::File>) -> Result<Self> {
        let ro_dir = ReadOnlyMmapDirectory::open(&dir)
            .with_context(|| format!("open existing tantivy directory {}", dir.display()))?;
        let index = Index::open(ro_dir)
            .with_context(|| format!("open existing tantivy index {}", dir.display()))?;
        let mut adapter = Self::from_index(dir, index)?;
        adapter._lease = lease;
        Ok(adapter)
    }

    fn from_index(dir: PathBuf, index: Index) -> Result<Self> {
        register_tokenizers(&index);

        let schema = index.schema();
        let fields = TantivyFields::from_schema(&schema)?;
        let commit_id = read_commit_id(&index)?;
        let doc_count = read_doc_count(&index)?;

        Ok(Self {
            index,
            schema,
            writer: None,
            _lease: None,
            check_write: None,
            commit_id,
            doc_count,
            dir,
            fields,
        })
    }

    pub fn index_dir(&self) -> &Path {
        &self.dir
    }

    /// Scan committed document metadata without requiring a lexical query.
    ///
    /// This is the canonical metadata-only retrieval surface for callers such
    /// as `aicx steer`. It examines every live document before applying the
    /// predicate, so rare exact metadata matches cannot disappear behind an
    /// arbitrary lexical top-N boundary. The caller-provided limit bounds only
    /// returned values; the committed corpus remains the search authority.
    pub fn scan_metadata(
        &self,
        limit: usize,
        mut predicate: impl FnMut(&serde_json::Value) -> bool,
    ) -> Result<Vec<serde_json::Value>> {
        if limit == 0 || self.doc_count == 0 {
            return Ok(Vec::new());
        }

        let reader = self.index.reader().context("open tantivy reader")?;
        let searcher = reader.searcher();
        let collector = TopDocs::with_limit(self.doc_count).order_by_score();
        let docs = searcher
            .search(&AllQuery, &collector)
            .context("scan committed tantivy metadata")?;
        let mut matches = Vec::with_capacity(limit.min(docs.len()));
        for (rank, (score, address)) in docs.into_iter().enumerate() {
            let hit = self.hit_from_doc(&searcher, score, rank, address)?;
            if predicate(&hit.metadata) {
                matches.push(hit.metadata);
                if matches.len() >= limit {
                    break;
                }
            }
        }
        Ok(matches)
    }

    /// Scan committed chunks — metadata *and* stored body — without a query.
    ///
    /// `scan_metadata` answers "which sessions match"; this answers "and what
    /// did they say", which is what a classifier needs. The body field is
    /// `.set_stored()`, so the text is already in the index: callers that
    /// would otherwise re-parse the original transcripts (megabytes of raw
    /// JSONL per call) can read the same canonical extract straight from the
    /// committed segments instead.
    ///
    /// The predicate sees metadata only, so non-matching documents never pay
    /// for body decompression — the cost stays proportional to what the
    /// caller actually keeps.
    pub fn scan_chunks(
        &self,
        limit: usize,
        mut predicate: impl FnMut(&serde_json::Value) -> bool,
    ) -> Result<Vec<ChunkRef>> {
        if limit == 0 || self.doc_count == 0 {
            return Ok(Vec::new());
        }

        let reader = self.index.reader().context("open tantivy reader")?;
        let searcher = reader.searcher();
        let collector = TopDocs::with_limit(self.doc_count).order_by_score();
        let docs = searcher
            .search(&AllQuery, &collector)
            .context("scan committed tantivy chunks")?;
        let mut matches = Vec::new();
        for (score, address) in docs {
            let hit = self.hit_from_doc(&searcher, score, 0, address)?;
            if !predicate(&hit.metadata) {
                continue;
            }
            let document: TantivyDocument = searcher
                .doc(address)
                .context("load tantivy chunk document")?;
            let text = text_or_empty(&document, self.fields.body);
            let source_path = text_or_empty(&document, self.fields.source_path);
            matches.push(ChunkRef {
                id: hit.chunk_id,
                source_path,
                text,
                metadata: hit.metadata,
            });
            if matches.len() >= limit {
                break;
            }
        }
        Ok(matches)
    }

    /// Read all committed chunks directly from the index segments without scoring or sorting.
    pub fn read_all_chunks(&self) -> Result<Vec<ChunkRef>> {
        if self.doc_count == 0 {
            return Ok(Vec::new());
        }
        let reader = self.index.reader().context("open tantivy reader")?;
        let searcher = reader.searcher();
        let mut chunks = Vec::with_capacity(self.doc_count);
        for (seg_ord, segment) in searcher.segment_readers().iter().enumerate() {
            for doc_id in 0..segment.max_doc() {
                if segment.is_deleted(doc_id) {
                    continue;
                }
                let address = DocAddress::new(seg_ord as u32, doc_id);
                let hit = self.hit_from_doc(&searcher, 0.0, 0, address)?;
                let document: TantivyDocument = searcher
                    .doc(address)
                    .context("load tantivy chunk document")?;
                let text = text_or_empty(&document, self.fields.body);
                let source_path = text_or_empty(&document, self.fields.source_path);
                chunks.push(ChunkRef {
                    id: hit.chunk_id,
                    source_path,
                    text,
                    metadata: hit.metadata,
                });
            }
        }
        Ok(chunks)
    }

    /// Recovery proof for immutable generations only. Check active segment
    /// files directly, since Index::validate_checksum intersects their names
    /// with .managed.json, which can itself be missing or incomplete.
    pub fn verify_searchable(&self) -> Result<()> {
        for segment in self.index.searchable_segment_metas()? {
            for path in segment.list_files() {
                if path.extension().is_some_and(|ext| ext == "del")
                    && segment.delete_opstamp().is_none()
                {
                    continue;
                }
                anyhow::ensure!(
                    self.index.directory().validate_checksum(&path)?,
                    "invalid segment checksum for {}",
                    path.display()
                );
            }
        }
        // Query a real indexed term. metadata_for_chunk_ids uses TermQuery
        // and decodes the stored document through the normal hit reader.
        let reader = self.index.reader()?;
        let searcher = reader.searcher();
        for segment in searcher.segment_readers() {
            let ids = segment.inverted_index(self.fields.id)?;
            let mut terms = ids.terms().stream()?;
            if terms.advance() {
                let id = std::str::from_utf8(terms.key())?.to_owned();
                anyhow::ensure!(
                    self.metadata_for_chunk_ids(&[id])?.len() == 1,
                    "no stored document for indexed chunk"
                );
                return Ok(());
            }
        }
        Err(anyhow!("no searchable chunks"))
    }

    /// Enumerate the exact committed chunk ids without decoding stored bodies.
    ///
    /// `id` is a unique STRING term, so the term dictionary is the cheapest
    /// authoritative identity census for coverage reporting. A metadata scan
    /// would decompress every whole-session body and add seconds to each
    /// lexical query merely to print `scanned N of M`.
    pub fn scan_chunk_ids(&self) -> Result<Vec<String>> {
        let reader = self.index.reader().context("open tantivy reader")?;
        let searcher = reader.searcher();
        let mut ids = Vec::with_capacity(self.doc_count);
        for segment in searcher.segment_readers() {
            let inverted = segment
                .inverted_index(self.fields.id)
                .context("open chunk id term dictionary")?;
            let mut terms = inverted.terms().stream().context("stream chunk id terms")?;
            while terms.advance() {
                let id = std::str::from_utf8(terms.key())
                    .context("decode chunk id term as UTF-8")?
                    .to_string();
                ids.push(id);
            }
        }
        ids.sort();
        ids.dedup();
        Ok(ids)
    }

    /// Join the ID and date dictionaries for generations predating session
    /// spans. Never decompress whole session bodies to reconstruct dates.
    pub fn scan_chunk_dates(&self) -> Result<HashMap<String, String>> {
        use tantivy::{DocSet, TERMINATED};
        let reader = self.index.reader()?;
        let searcher = reader.searcher();
        let mut dates = HashMap::with_capacity(self.doc_count);
        for segment in searcher.segment_readers() {
            let Some(column) = segment.fast_fields().str("date")? else {
                continue;
            };
            let ids = segment.inverted_index(self.fields.id)?;
            let mut terms = ids.terms().stream()?;
            while terms.advance() {
                let postings =
                    ids.read_postings_from_terminfo(terms.value(), IndexRecordOption::Basic)?;
                let doc = postings.doc();
                if doc != TERMINATED
                    && !segment.is_deleted(doc)
                    && let Some(ord) = column.term_ords(doc).next()
                {
                    let mut day = String::new();
                    if column.ord_to_str(ord, &mut day)? && !day.is_empty() {
                        dates.insert(std::str::from_utf8(terms.key())?.to_owned(), day);
                    }
                }
            }
        }
        Ok(dates)
    }

    /// Stored metadata for specific chunk ids. Each hit still decompresses
    /// that document's store block, so callers must pass a small set (index
    /// rows missing from the catalog), never the whole term dictionary.
    pub fn metadata_for_chunk_ids(&self, ids: &[String]) -> Result<Vec<serde_json::Value>> {
        if ids.is_empty() || self.doc_count == 0 {
            return Ok(Vec::new());
        }
        let reader = self.index.reader().context("open tantivy reader")?;
        let searcher = reader.searcher();
        let mut metadata = Vec::with_capacity(ids.len());
        for (rank, id) in ids.iter().enumerate() {
            let term = Term::from_field_text(self.fields.id, id);
            let query = TermQuery::new(term, IndexRecordOption::Basic);
            let collector = TopDocs::with_limit(1).order_by_score();
            let docs = searcher
                .search(&query, &collector)
                .with_context(|| format!("lookup chunk id rank={rank}"))?;
            for (score, address) in docs {
                let hit = self.hit_from_doc(&searcher, score, rank, address)?;
                metadata.push(hit.metadata);
            }
        }
        Ok(metadata)
    }

    /// Project names whose folded tokens contain every query identity term.
    /// Project names are stored as exact terms. A search for `żaglówka`
    /// should also find `zaglowka`, so fold the dictionary at query time.
    fn matching_project_values(
        &self,
        searcher: &Searcher,
        terms: &[String],
    ) -> Result<Vec<String>> {
        let mut values = Vec::new();
        for segment in searcher.segment_readers() {
            let inverted = segment
                .inverted_index(self.fields.project)
                .context("open project field dictionary")?;
            let mut stream = inverted
                .terms()
                .stream()
                .context("stream project field terms")?;
            while stream.advance() {
                let value =
                    std::str::from_utf8(stream.key()).context("decode project term as UTF-8")?;
                if value.is_empty() || !identity_contains_all_terms(value, terms) {
                    continue;
                }
                values.push(value.to_string());
            }
        }
        values.sort();
        values.dedup();
        Ok(values)
    }

    fn refresh_stats(&mut self) -> Result<LexicalCommitId> {
        self.commit_id = read_commit_id(&self.index)?;
        self.doc_count = read_doc_count(&self.index)?;
        Ok(self.commit_id.clone())
    }

    fn writer_mut(&mut self) -> Result<&mut IndexWriter> {
        if self.writer.is_none() {
            self.writer = Some(
                self.index
                    .writer_with_num_threads(1, WRITER_HEAP_BYTES)
                    .context("create tantivy index writer")?,
            );
        }
        self.writer
            .as_mut()
            .ok_or_else(|| anyhow!("tantivy writer was not initialized"))
    }

    /// Budget a fresh Tantivy build from its actual stored fields and analyzer
    /// output. Keep the vocabulary scan bounded even for high-cardinality IDs.
    pub fn estimate_new_text<'a>(chunks: impl IntoIterator<Item = &'a ChunkRef>) -> Result<u64> {
        const VOCABULARY_LIMIT: usize = 32_768;

        let mut analyzers = [body_analyzer(), body_analyzer(), compact_analyzer()];
        let mut vocabulary: [_; 3] = std::array::from_fn(|_| std::collections::HashSet::new());
        let mut bytes = 0u64;
        for chunk in chunks {
            let metadata = serde_json::to_vec(&chunk.metadata)?;
            // Charge stored data at its uncompressed size plus document,
            // filter, and field overhead.
            let stored = chunk.text.len() as u64
                + metadata.len() as u64
                + chunk.id.len() as u64
                + chunk.source_path.len() as u64
                + 512;
            bytes = bytes.saturating_add(stored);

            let folded = normalize_query(&chunk.text);
            let compact = dictation_shadow(&folded);
            let fields = [chunk.text.as_str(), folded.as_str(), compact.as_str()];
            for ((analyzer, seen), field) in analyzers.iter_mut().zip(&mut vocabulary).zip(fields) {
                let mut stream = analyzer.token_stream(field);
                while stream.advance() {
                    let term = &stream.token().text;
                    // Every occurrence needs postings (and possibly positions).
                    // Distinct terms also need dictionary and posting metadata.
                    bytes = bytes.saturating_add(3);
                    if !seen.contains(term) {
                        bytes = bytes.saturating_add(20 + term.len() as u64);
                        if seen.len() < VOCABULARY_LIMIT {
                            seen.insert(term.clone());
                        }
                    }
                }
            }

            // Terms can recur in separately flushed segments. Keep the
            // dictionary credit local to a document group once a large
            // vocabulary exhausts the bounded census.
            for seen in &mut vocabulary {
                if seen.len() >= VOCABULARY_LIMIT {
                    seen.clear();
                }
            }
        }
        Ok(bytes)
    }

    fn add_chunk_to_writer(
        fields: &TantivyFields,
        writer: &mut IndexWriter,
        chunk: &ChunkRef,
    ) -> Result<()> {
        let metadata_json =
            serde_json::to_string(&chunk.metadata).context("serialize chunk metadata")?;
        let agent = metadata_string(&chunk.metadata, "agent");
        let date = metadata_string(&chunk.metadata, "date");
        let project = metadata_string(&chunk.metadata, "project");
        let folded = normalize_query(&chunk.text);
        let compact = dictation_shadow(&folded);

        writer.add_document(doc!(
            fields.id => chunk.id.as_str(),
            fields.source_path => chunk.source_path.as_str(),
            fields.body => chunk.text.as_str(),
            fields.search_folded => folded.as_str(),
            fields.search_compact => compact.as_str(),
            fields.agent => agent.as_str(),
            fields.date => date.as_str(),
            fields.project => project.as_str(),
            fields.metadata_json => metadata_json.as_str(),
            fields.agent_filter => stable_filter_key(&agent),
            fields.date_filter => stable_filter_key(&date),
            fields.project_filter => stable_filter_key(&project),
        ))?;
        Ok(())
    }

    fn parse_query(&self, text: &str) -> Result<Box<dyn Query>> {
        if text.trim().is_empty() {
            return Ok(Box::new(AllQuery));
        }
        let parser = QueryParser::for_index(&self.index, vec![self.fields.body, self.fields.id]);
        // Pasted multiline text, JSON, code or stray punctuation is not query
        // syntax. A strict parse failure is a request shape, never index
        // corruption: fall back to the lenient parse and let the literal
        // analyzer-token lanes below carry recall.
        let (parsed, strict_error) = match parser.parse_query(text) {
            Ok(parsed) => (parsed, None),
            Err(error) => {
                let (lenient, _) = parser.parse_query_lenient(text);
                (lenient, Some(error))
            }
        };

        // Score bands are intentionally non-overlapping. A hit satisfying the
        // original field lane also satisfies the shadows, so additive union
        // keeps original > folded > bounded dictation without depending on
        // BM25 length normalization.
        let mut lanes = vec![parsed];
        let body_terms = self.field_terms(self.fields.body, text)?;
        let has_body_terms = !body_terms.is_empty();
        if has_body_terms {
            let coverage = BooleanQuery::union(
                body_terms
                    .iter()
                    .cloned()
                    .map(|term| {
                        Box::new(ConstScoreQuery::new(
                            Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                            5.0,
                        )) as Box<dyn Query>
                    })
                    .collect(),
            );
            lanes.push(Box::new(coverage));
            lanes.push(required_terms_query(body_terms.clone(), 30_000.0));
            if body_terms.len() >= 2 {
                lanes.push(Box::new(ConstScoreQuery::new(
                    Box::new(PhraseQuery::new(body_terms)),
                    50_000.0,
                )));
            }
        }

        let folded = normalize_query(text);
        let folded_terms = self.field_terms(self.fields.search_folded, &folded)?;
        let has_folded_terms = !folded_terms.is_empty();
        if has_folded_terms {
            // Allow partial matches on the folded form. The query "żaglówka
            // regaty" should still find a folder named ZAGLOWKA even if the
            // document lacks the second term. Prefer original spelling.
            lanes.push(Box::new(BooleanQuery::union(
                folded_terms
                    .iter()
                    .cloned()
                    .map(|term| {
                        Box::new(ConstScoreQuery::new(
                            Box::new(TermQuery::new(term, IndexRecordOption::Basic)),
                            1.0,
                        )) as Box<dyn Query>
                    })
                    .collect(),
            )));
            lanes.push(required_terms_query(folded_terms.clone(), 5_000.0));
            if folded_terms.len() >= 2 {
                lanes.push(Box::new(ConstScoreQuery::new(
                    Box::new(PhraseQuery::new(folded_terms)),
                    7_000.0,
                )));
            }
        }
        let dictation = dictation_query_lanes(self.fields.search_compact, &folded);
        let has_literal_terms = has_body_terms || has_folded_terms || !dictation.is_empty();
        lanes.extend(dictation);

        if let Some(error) = strict_error
            && !has_literal_terms
        {
            return Err(anyhow::Error::new(RetrieveError::InvalidQuery {
                detail: query_error_detail(&error),
            }));
        }

        Ok(Box::new(BooleanQuery::union(lanes)))
    }

    fn field_terms(&self, field: Field, text: &str) -> Result<Vec<Term>> {
        let mut analyzer = self
            .index
            .tokenizer_for_field(field)
            .context("open lexical query tokenizer")?;
        let mut terms = Vec::new();
        analyzer.token_stream(text).process(&mut |token| {
            let term = Term::from_field_text(field, &token.text);
            if !terms.contains(&term) {
                terms.push(term);
            }
        });
        Ok(terms)
    }

    fn search_top_docs(
        &self,
        searcher: &Searcher,
        query: &dyn Query,
        limit: usize,
        filters: &FilterSet,
    ) -> Result<Vec<(Score, DocAddress)>> {
        let collector = TopDocs::with_limit(limit).order_by_score();

        let docs = match primary_filter(filters) {
            Some((filter_field, filter_value)) => {
                let field = match filter_field {
                    "agent" => "agent_filter",
                    "date" => "date_filter",
                    "project" => "project_filter",
                    _ => {
                        return searcher
                            .search(query, &collector)
                            .context("run tantivy query");
                    }
                };
                let expected = stable_filter_key(&filter_value);
                let filtered: FilterCollector<_, _, u64> = FilterCollector::new(
                    field.to_string(),
                    move |value| value == expected,
                    collector,
                );
                searcher
                    .search(query, &filtered)
                    .with_context(|| format!("run tantivy query with {filter_field} pre-filter"))?
            }
            None => searcher
                .search(query, &collector)
                .context("run tantivy query")?,
        };

        Ok(docs)
    }

    fn hit_from_doc(
        &self,
        searcher: &Searcher,
        score: Score,
        rank: usize,
        address: DocAddress,
    ) -> Result<Hit> {
        let document: TantivyDocument =
            searcher.doc(address).context("load tantivy hit document")?;
        self.hit_from_document(&document, score, rank)
    }

    fn hit_with_body(
        &self,
        searcher: &Searcher,
        score: Score,
        rank: usize,
        address: DocAddress,
    ) -> Result<(Hit, String)> {
        let document: TantivyDocument =
            searcher.doc(address).context("load tantivy hit document")?;
        let body = text_or_empty(&document, self.fields.body);
        let hit = self.hit_from_document(&document, score, rank)?;
        Ok((hit, body))
    }

    fn hit_from_document(
        &self,
        document: &TantivyDocument,
        score: Score,
        rank: usize,
    ) -> Result<Hit> {
        let chunk_id = required_text(document, self.fields.id, "id")?;
        let source_path = required_text(document, self.fields.source_path, "source_path")?;
        let agent = text_or_empty(document, self.fields.agent);
        let date = text_or_empty(document, self.fields.date);
        let project = text_or_empty(document, self.fields.project);
        let metadata_json = text_or_empty(document, self.fields.metadata_json);
        let mut metadata = serde_json::from_str(&metadata_json)
            .unwrap_or_else(|_| serde_json::Value::Object(Default::default()));
        ensure_metadata_field(&mut metadata, "source_path", source_path);
        ensure_metadata_field(&mut metadata, "agent", agent);
        ensure_metadata_field(&mut metadata, "date", date);
        ensure_metadata_field(&mut metadata, "project", project);
        Ok(Hit {
            chunk_id,
            score,
            rank,
            source: TANTIVY_KIND.to_string(),
            metadata,
        })
    }

    /// Extract query-time body context only for already-ranked candidates.
    ///
    /// Whole-session bodies can be large. Calling Tantivy's snippet generator
    /// for the full 500-hit recency window cost seconds; exact-id enrichment
    /// lets the caller pay only for the small set it may display.
    pub fn query_snippets(
        &self,
        query_text: &str,
        chunk_ids: &[String],
    ) -> Result<HashMap<String, Vec<String>>> {
        if query_text.trim().is_empty() || chunk_ids.is_empty() {
            return Ok(HashMap::new());
        }

        let reader = self.index.reader().context("open tantivy reader")?;
        let searcher = reader.searcher();
        let mut snippets = HashMap::with_capacity(chunk_ids.len());
        let id_query = BooleanQuery::union(
            chunk_ids
                .iter()
                .map(|chunk_id| {
                    Box::new(TermQuery::new(
                        Term::from_field_text(self.fields.id, chunk_id),
                        IndexRecordOption::Basic,
                    )) as Box<dyn Query>
                })
                .collect(),
        );
        let candidates = searcher
            .search(
                &id_query,
                &TopDocs::with_limit(chunk_ids.len()).order_by_score(),
            )
            .context("find tantivy chunks for snippet enrichment")?;

        for (_, address) in candidates {
            let document: TantivyDocument = searcher
                .doc(address)
                .context("load tantivy chunk for snippet enrichment")?;
            let chunk_id = required_text(&document, self.fields.id, "id")?;
            let body = text_or_empty(&document, self.fields.body);
            let project = text_or_empty(&document, self.fields.project);
            let metadata_json = text_or_empty(&document, self.fields.metadata_json);
            let cwd = serde_json::from_str::<serde_json::Value>(&metadata_json)
                .ok()
                .and_then(|metadata| {
                    metadata
                        .get("cwd")
                        .and_then(serde_json::Value::as_str)
                        .map(ToOwned::to_owned)
                });
            let lines = query_context_lines(&body, query_text);
            if !lines.is_empty() {
                snippets.insert(chunk_id, lines);
            } else if benchmark_echo_blocked_the_excerpt(&body, query_text) {
                // The body mentions the query only where snippet extraction
                // already rejected a search command. Leaving the indexed
                // preview in place lets rank demote that echo. A project
                // label here would hide the command and promote the hit.
            } else if let Some(label) = project_match_label(&project, cwd.as_deref(), query_text) {
                snippets.insert(chunk_id, vec![label]);
            }
        }

        Ok(snippets)
    }
}

fn line_is_search_benchmark_marker(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.contains("aicx search")
        || lower.contains("runtime-acceptance query=")
        || lower.trim_start().starts_with("query=")
}

fn body_records_search_benchmark(body: &str) -> bool {
    body.lines().any(line_is_search_benchmark_marker)
}

fn query_lexical_terms(query: &str) -> (Vec<String>, Vec<Option<String>>) {
    let terms = lexical_words(query)
        .into_iter()
        .filter(|term| term.chars().count() >= 3)
        .collect::<Vec<_>>();
    let prefixes = terms
        .iter()
        .map(|term| (term.chars().count() >= 5).then(|| term.chars().take(5).collect::<String>()))
        .collect::<Vec<_>>();
    (terms, prefixes)
}

fn normalized_line_matches_terms(
    normalized_line: &str,
    terms: &[String],
    prefixes: &[Option<String>],
) -> bool {
    terms.iter().zip(prefixes).any(|(term, prefix)| {
        normalized_line.contains(term.as_str())
            || prefix
                .as_deref()
                .is_some_and(|prefix| normalized_line.contains(prefix))
    })
}

/// Snippet extraction rejected every query line because this body is a
/// search-command echo. The project-label fallback must not run: it would
/// erase the command before echo demotion.
fn benchmark_echo_blocked_the_excerpt(body: &str, query: &str) -> bool {
    if !body_records_search_benchmark(body) {
        return false;
    }
    let (terms, prefixes) = query_lexical_terms(query);
    if terms.is_empty() {
        return false;
    }
    body.lines()
        .any(|line| normalized_line_matches_terms(&normalize_query(line), &terms, &prefixes))
}

/// Same echo sentence snippet extraction skips. A decision and a search
/// command can share one line; only the command sentence is an echo.
fn fragment_is_search_echo(candidate: &str, normalized: &str, normalized_query: &str) -> bool {
    let lower = candidate.to_ascii_lowercase();
    normalized == normalized_query
        || lower.contains("runtime-acceptance query=")
        || lower.contains("aicx search")
        || lower.trim_start().starts_with("query=")
}

/// Every query hit in this body is a search command or the bare query inside
/// a benchmark transcript. Judged on the same cleaned sentence fragments as
/// snippet extraction, so a real decision sharing the command's line stays
/// evidence.
fn excerpt_is_echo_only(body: &str, query: &str) -> bool {
    if !body_records_search_benchmark(body) {
        return false;
    }
    let (terms, prefixes) = query_lexical_terms(query);
    if terms.is_empty() {
        return false;
    }
    let normalized_query = normalize_query(query);
    let mut saw_match = false;
    for line in body.lines() {
        let normalized_line = normalize_query(line);
        if !normalized_line_matches_terms(&normalized_line, &terms, &prefixes) {
            continue;
        }
        for sentence in sentence_fragments(line) {
            let candidate = clean_excerpt_candidate(sentence);
            if candidate.is_empty() {
                continue;
            }
            let normalized = normalize_query(candidate);
            if !normalized_line_matches_terms(&normalized, &terms, &prefixes) {
                continue;
            }
            saw_match = true;
            if !fragment_is_search_echo(candidate, &normalized, &normalized_query) {
                return false;
            }
        }
    }
    saw_match
}

fn stamp_retrieval_marks(hit: &mut Hit, tier: u8, echo: bool) {
    let Some(object) = hit.metadata.as_object_mut() else {
        return;
    };
    object.insert(
        LEXICAL_PROJECT_TIER_META.to_string(),
        serde_json::Value::from(tier),
    );
    if echo {
        object.insert(
            LEXICAL_ECHO_ONLY_META.to_string(),
            serde_json::Value::Bool(true),
        );
    }
}

fn query_context_lines(body: &str, query: &str) -> Vec<String> {
    const MAX_CONTEXT_CHARS: usize = 800;
    let (terms, prefixes) = query_lexical_terms(query);
    if terms.is_empty() {
        return Vec::new();
    }
    let normalized_query = normalize_query(query);
    // A live session that records a search command or acceptance matrix can
    // contain the bare query beside the historical passage being tested.
    // Treat only those harness-shaped bare lines as echoes; an ordinary
    // historical message that happens to equal the query remains searchable.
    let benchmark_context = body_records_search_benchmark(body);
    let signal_term_floor = terms.len().min(2) as i32;
    let mut best = None::<(LexicalEvidenceClass, i32, i32, i32, usize, String)>;
    let mut discovery_order = 0usize;

    for line in body.lines() {
        // Whole-session extracts can contain multi-megabyte messages. Reject
        // lines with no query term before sentence splitting/classification;
        // only the tiny matched subset pays the tri-gate cost.
        let normalized_line = normalize_query(line);
        let line_matches = normalized_line_matches_terms(&normalized_line, &terms, &prefixes);
        if !line_matches {
            discovery_order += 1;
            continue;
        }
        for sentence in sentence_fragments(line) {
            let candidate = clean_excerpt_candidate(sentence);
            if candidate.is_empty() {
                discovery_order += 1;
                continue;
            }
            let normalized = normalize_query(candidate);
            if benchmark_context
                && fragment_is_search_echo(candidate, &normalized, &normalized_query)
            {
                discovery_order += 1;
                continue;
            }
            let term_score = terms
                .iter()
                .zip(prefixes.iter())
                .filter(|(term, prefix)| {
                    normalized.contains(String::as_str(term))
                        || prefix
                            .as_deref()
                            .is_some_and(|prefix| normalized.contains(prefix))
                })
                .count() as i32;
            if term_score == 0 {
                discovery_order += 1;
                continue;
            }
            let phrase_score = i32::from(normalized.contains(&normalized_query));
            let exact_terms = terms
                .iter()
                .filter(|term| normalized.contains(String::as_str(term)))
                .count();
            let quote_score = i32::from(
                benchmark_context
                    && candidate
                        .trim_start()
                        .starts_with(['>', '"', '\'', '„', '“']),
            );
            let class = classify_lexical_evidence(candidate);
            if class == LexicalEvidenceClass::Noise {
                discovery_order += 1;
                continue;
            }
            // A decision about one incidental word is not evidence for a
            // multi-term query. Require two matched terms before a sentence
            // receives a decision/invariant class; otherwise retain it only
            // as ordinary substantive context.
            // Prefix recall may find an earlier decision about a different
            // identifier. It must not outrank the actual appended query text.
            let class = if term_score >= signal_term_floor && exact_terms > 0 {
                class
            } else {
                class.min(LexicalEvidenceClass::Substantive)
            };
            let replace = best.as_ref().is_none_or(
                |(best_class, best_terms, best_phrase, best_quote, best_order, _)| {
                    (
                        class,
                        term_score,
                        phrase_score,
                        quote_score,
                        std::cmp::Reverse(discovery_order),
                    ) > (
                        *best_class,
                        *best_terms,
                        *best_phrase,
                        *best_quote,
                        std::cmp::Reverse(*best_order),
                    )
                },
            );
            if replace {
                // A matching sentence often states the problem while its
                // neighbour states the decision. Keep bounded paragraph
                // context around the actual match instead of returning an
                // isolated question or a file prefix.
                // Do not reintroduce a rejected command from a neighbouring
                // sentence when this session contains benchmark echoes.
                let context_source = if benchmark_context { candidate } else { line };
                let candidate_offset =
                    candidate.as_ptr() as usize - context_source.as_ptr() as usize;
                // A single sentence can itself be many kilobytes. Anchor on
                // an actual matched word, preferring exact and longer terms.
                let match_offset = candidate
                    .split_inclusive(char::is_whitespace)
                    .filter_map(|word| {
                        let folded = normalize_query(word);
                        terms
                            .iter()
                            .zip(&prefixes)
                            .filter_map(|(term, prefix)| {
                                let exact = folded.contains(term.as_str());
                                (exact || prefix.as_deref().is_some_and(|p| folded.contains(p)))
                                    .then_some((
                                        (exact, term.len()),
                                        word.as_ptr() as usize - candidate.as_ptr() as usize,
                                    ))
                            })
                            .max_by_key(|(score, offset)| (*score, std::cmp::Reverse(*offset)))
                    })
                    .max_by_key(|(score, offset)| (*score, std::cmp::Reverse(*offset)))
                    .map_or(0, |(_, offset)| offset);
                let anchor = candidate_offset + match_offset;
                let start = if context_source.chars().count() <= MAX_CONTEXT_CHARS {
                    0
                } else {
                    context_source[..anchor]
                        .char_indices()
                        .rev()
                        .take(160)
                        .last()
                        .map_or(0, |(n, _)| n)
                };
                let context: String = context_source[start..]
                    .chars()
                    .take(MAX_CONTEXT_CHARS)
                    .collect();
                best = Some((
                    class,
                    term_score,
                    phrase_score,
                    quote_score,
                    discovery_order,
                    context,
                ));
            }
            discovery_order += 1;
        }
    }
    let Some((_, _, _, _, _, excerpt)) = best else {
        return Vec::new();
    };
    vec![excerpt.chars().take(MAX_CONTEXT_CHARS).collect()]
}

fn required_terms_query(terms: Vec<Term>, score: Score) -> Box<dyn Query> {
    Box::new(ConstScoreQuery::new(
        Box::new(BooleanQuery::intersection(
            terms
                .into_iter()
                .map(|term| {
                    Box::new(TermQuery::new(term, IndexRecordOption::Basic)) as Box<dyn Query>
                })
                .collect(),
        )),
        score,
    ))
}

fn lexical_words(text: &str) -> Vec<String> {
    folded_words(&normalize_query(text))
}

fn folded_words(folded: &str) -> Vec<String> {
    folded
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

const MIN_PROJECT_IDENTITY_TERM_LEN: usize = 3;

/// Query tokens that can identify a project. Short tokens (`rc`, `v2`) stay
/// out so a normal phrase does not inherit a project named after one of them.
fn query_identity_terms(query: &str) -> Vec<String> {
    lexical_words(query)
        .into_iter()
        .filter(|term| term.len() >= MIN_PROJECT_IDENTITY_TERM_LEN)
        .collect()
}

fn path_tail(path: &str) -> &str {
    path.trim()
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(path)
}

/// Every term equals one token of `identity`. Equality, not substring, and
/// the terms must all sit in this one string.
fn identity_contains_all_terms(identity: &str, terms: &[String]) -> bool {
    if terms.is_empty() || identity.trim().is_empty() {
        return false;
    }
    let tokens = lexical_words(identity);
    terms
        .iter()
        .all(|term| tokens.iter().any(|token| token == term))
}

fn metadata_matches_identity(metadata: &serde_json::Value, terms: &[String]) -> bool {
    if terms.is_empty() {
        return false;
    }
    let project = metadata
        .get("project")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    if identity_contains_all_terms(project, terms) {
        return true;
    }
    metadata
        .get("cwd")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|cwd| identity_contains_all_terms(path_tail(cwd), terms))
}

/// True when every folded query term equals a token of the project name, or
/// of the last path component of `cwd`. One identity has to hold every term.
pub fn project_identity_matches(project: &str, cwd: Option<&str>, query: &str) -> bool {
    let terms = query_identity_terms(query);
    identity_contains_all_terms(project, &terms)
        || cwd.is_some_and(|cwd| identity_contains_all_terms(path_tail(cwd), &terms))
}

/// Why a hit matched when the body has no query line. Prefers the folded
/// project name, then the folded cwd tail.
pub fn project_match_label(project: &str, cwd: Option<&str>, query: &str) -> Option<String> {
    let terms = query_identity_terms(query);
    let shown = if identity_contains_all_terms(project, &terms) {
        let tail = path_tail(project);
        if identity_contains_all_terms(tail, &terms) {
            tail
        } else {
            project.trim()
        }
    } else {
        let cwd = cwd?;
        let tail = path_tail(cwd);
        if !identity_contains_all_terms(tail, &terms) {
            return None;
        }
        tail
    };
    let folded = normalize_query(shown);
    let folded = folded.trim();
    if folded.is_empty() {
        None
    } else {
        Some(format!("project match: {folded}"))
    }
}

fn joinable_dictation_pair(left: &str, right: &str) -> bool {
    let left_len = left.chars().count();
    let right_len = right.chars().count();
    left_len >= MIN_DICTATION_JOIN_CHARS
        && right_len >= MIN_DICTATION_JOIN_CHARS
        && left_len + right_len <= MAX_DICTATION_JOIN_CHARS
}

/// Build a bounded shadow with normal words plus deterministic adjacent joins.
///
/// This makes `maszt aluminiowy` and `masztaluminiowy` share a term
/// without an edit-distance scan or an unbounded character n-gram expansion.
fn dictation_shadow(folded: &str) -> String {
    let words = folded_words(folded);
    let mut shadow = Vec::with_capacity(words.len().saturating_mul(2));
    shadow.extend(words.iter().cloned());
    shadow.extend(
        words
            .windows(2)
            .filter(|pair| joinable_dictation_pair(&pair[0], &pair[1]))
            .map(|pair| format!("{}{}", pair[0], pair[1])),
    );
    shadow.join(" ")
}

fn dictation_query_lanes(field: Field, folded: &str) -> Vec<Box<dyn Query>> {
    let words = folded_words(folded)
        .into_iter()
        .take(MAX_DICTATION_QUERY_TERMS)
        .collect::<Vec<_>>();
    if words.is_empty() {
        return Vec::new();
    }

    let mut variants = vec![words.clone()];
    for index in 0..words.len().saturating_sub(1) {
        if !joinable_dictation_pair(&words[index], &words[index + 1]) {
            continue;
        }
        let mut joined = Vec::with_capacity(words.len() - 1);
        joined.extend(words[..index].iter().cloned());
        joined.push(format!("{}{}", words[index], words[index + 1]));
        joined.extend(words[index + 2..].iter().cloned());
        variants.push(joined);
    }

    variants
        .into_iter()
        .map(|variant| {
            required_terms_query(
                variant
                    .into_iter()
                    .map(|word| Term::from_field_text(field, &word))
                    .collect(),
                500.0,
            )
        })
        .collect()
}

fn sentence_fragments(line: &str) -> impl Iterator<Item = &str> {
    line.split_inclusive(['.', '!', '?'])
}

fn clean_excerpt_candidate(excerpt: &str) -> &str {
    excerpt
        .trim()
        .trim_start_matches('#')
        .trim_start_matches(['-', '*'])
        .trim()
}

fn is_boilerplate_excerpt(candidate: &str) -> bool {
    if candidate.chars().count() < 16 || candidate.contains('\u{1b}') {
        return true;
    }
    let lower = candidate.to_lowercase();
    candidate == "---"
        || (candidate.starts_with('<') && candidate.ends_with('>'))
        || [
            "<user_info",
            "</user_info",
            "<environment_context",
            "<recommended_plugins",
            "os version:",
            "shell:",
            "workspace path:",
            "primary input file:",
            "working directory:",
            "repo:",
            "repository:",
            "current_date:",
            "timezone:",
            "run_id:",
            "session_id:",
            "launcher_template:",
            "session:",
            "agent:",
            "project:",
            "source:",
            "cwd:",
            "frame_kind:",
            "search result:",
            "source file(s):",
        ]
        .iter()
        .any(|prefix| lower.starts_with(prefix))
}

fn has_explicit_marker(candidate: &str, normalized: &str) -> bool {
    [
        "decision:",
        "decyzja:",
        "contract:",
        "kontrakt:",
        "invariant:",
        "inwariant:",
        "rule:",
        "zasada:",
    ]
    .iter()
    .any(|marker| normalized.contains(marker))
        || caps_header_is_invariant(candidate)
}

/// A capitalized heading must end in a colon and identify a specific subject.
/// Generic requests and reminders must not score as invariants.
fn caps_header_is_invariant(candidate: &str) -> bool {
    const GENERIC_CAPS: &[&str] = &[
        "REQUEST",
        "TODO",
        "FIXME",
        "NOTE",
        "NOTES",
        "WARNING",
        "STATUS",
        "UPDATE",
        "WIP",
        "ASAP",
        "FINAL",
        "ACTIVE",
        "IMPORTANT",
        "URGENT",
    ];
    let head: Vec<&str> = candidate.split_whitespace().take(3).collect();
    let caps: Vec<&str> = head
        .iter()
        .copied()
        .take_while(|token| {
            let trimmed = trim_subject_token(token);
            trimmed.len() >= 3
                && trimmed.chars().any(|ch| ch.is_ascii_alphabetic())
                && trimmed
                    .chars()
                    .filter(|ch| ch.is_ascii_alphabetic())
                    .all(|ch| ch.is_ascii_uppercase())
        })
        .collect();
    if caps.len() < 2 {
        return false;
    }
    let header_shaped = caps
        .last()
        .is_some_and(|token| token.trim_end_matches(['*', '_', '`']).ends_with(':'));
    header_shaped
        && !caps.iter().any(|token| {
            // `trim_subject_token` keeps `:` (and thus any emphasis glued to
            // it): `**IMPORTANT**:` arrives here as `IMPORTANT**:`. Strip the
            // colon first, then leftover Markdown emphasis, so shouted headers
            // stay generic even when they are bold/italic/code-fenced.
            let word = trim_subject_token(token)
                .trim_end_matches(':')
                .trim_matches(['*', '_', '`'])
                .to_ascii_uppercase();
            GENERIC_CAPS.contains(&word.as_str())
        })
}

fn has_strong_decision_language(normalized: &str) -> bool {
    [
        " must ",
        "must not",
        " never ",
        " do not ",
        " don't ",
        " cannot ",
        " only owner",
        " owns ",
        "source of truth",
        "single source of truth",
        "hard delete",
        "is required",
        "is retired",
        "replaced by",
        " musi ",
        "nie wolno",
        " nigdy ",
        "wycięte",
        "na twardo",
        "jedyny właściciel",
        "źródło prawdy",
        "zastępuje",
    ]
    .iter()
    .any(|marker| {
        normalized.contains(marker)
            || normalized.starts_with(marker.trim_start())
            || normalized.ends_with(marker.trim_end())
    })
}

fn is_blocked_narration(candidate: &str, normalized: &str) -> bool {
    if candidate.ends_with('?')
        || [
            "what ",
            "why ",
            "how ",
            "where ",
            "when ",
            "czy ",
            "jak ",
            "dlaczego ",
            "gdzie ",
            "kiedy ",
        ]
        .iter()
        .any(|prefix| normalized.starts_with(prefix))
    {
        return true;
    }

    [
        "i am ",
        "i'm ",
        "i’ll ",
        "i will ",
        "now ",
        "first ",
        "next ",
        "checking ",
        "reading ",
        "running ",
        "using ",
        "the operator asked",
        "operator asked",
        "operator prompt",
        "mission:",
        "addendum ",
        "current state",
        "fleet status",
        "status:",
        "stan floty",
        "teraz ",
        "najpierw ",
        "następnie ",
        "sprawdzam ",
        "czytam ",
        "uruchamiam ",
        "szukam ",
        "robię ",
        "używam ",
        "plan ",
        "kontrakt mówi",
    ]
    .iter()
    .any(|prefix| normalized.starts_with(prefix))
        || [
            "aicx search",
            "search -p ",
            "search --project ",
            "search '",
            "search \"",
            "search `",
            "golden query",
            "golden queries",
            "golden search",
            "search time",
            "search times",
            "acceptance:",
            "wall time",
            "| warm ",
            "warm `-p ",
            "build is green",
            "build green",
            "smoke is green",
            "smoke green",
            "commit done",
            "push done",
            "top =",
        ]
        .iter()
        .any(|marker| normalized.contains(marker))
}

fn has_concrete_subject(candidate: &str) -> bool {
    if candidate
        .split('`')
        .enumerate()
        .any(|(index, token)| index % 2 == 1 && token.trim().len() >= 2)
    {
        return true;
    }

    let mut consecutive_all_caps = 0usize;
    for raw in candidate.split_whitespace() {
        let token = trim_subject_token(raw);
        if token.is_empty() {
            consecutive_all_caps = 0;
            continue;
        }
        if looks_like_path(token)
            || looks_like_snake_symbol(token)
            || looks_like_camel_case(token)
            || looks_like_structured_identifier(token)
        {
            return true;
        }
        if is_all_caps_word(token) {
            consecutive_all_caps += 1;
            if consecutive_all_caps >= 2 {
                return true;
            }
        } else {
            consecutive_all_caps = 0;
        }
    }
    false
}

fn trim_subject_token(token: &str) -> &str {
    token.trim_matches(|ch: char| {
        !ch.is_alphanumeric() && !matches!(ch, '/' | '\\' | '_' | '-' | '.' | ':')
    })
}

fn looks_like_path(token: &str) -> bool {
    token.len() >= 3
        && (token.contains('/') || token.contains('\\'))
        && token
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .count()
            >= 2
}

fn looks_like_snake_symbol(token: &str) -> bool {
    token.contains('_')
        && token.chars().any(|ch| ch.is_ascii_alphabetic())
        && token
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn looks_like_camel_case(token: &str) -> bool {
    let mut saw_lower = false;
    for ch in token.chars() {
        if ch.is_ascii_lowercase() {
            saw_lower = true;
        } else if saw_lower && ch.is_ascii_uppercase() {
            return true;
        }
    }
    false
}

fn looks_like_structured_identifier(token: &str) -> bool {
    token.chars().any(|ch| ch.is_ascii_digit())
        && token.chars().any(|ch| matches!(ch, '-' | ':' | '.'))
        && token.chars().any(|ch| ch.is_ascii_alphabetic())
}

fn is_all_caps_word(token: &str) -> bool {
    token.chars().filter(|ch| ch.is_ascii_alphabetic()).count() >= 2
        && token
            .chars()
            .filter(|ch| ch.is_ascii_alphabetic())
            .all(|ch| ch.is_ascii_uppercase())
}

impl LexicalIndex for TantivyAdapter {
    fn schema_version(&self) -> &str {
        TANTIVY_SCHEMA_VERSION
    }

    fn build(&mut self, chunks: &[ChunkRef]) -> Result<LexicalCommitId> {
        // Bug B: build into a sibling staging dir and atomically swap it in,
        // instead of `remove_dir_all`-ing the live index up front. The old
        // index stays queryable until the swap, so search never hits an empty
        // directory mid-rebuild.

        // Drop the writer first so its lock on `self.dir` is released before we
        // rename directories underneath it.
        self.writer = None;

        let staging = {
            let name = self
                .dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| TANTIVY_INDEX_DIR.to_string());
            let mut p = self.dir.clone();
            p.set_file_name(format!("{name}.building"));
            p
        };
        if staging.exists() {
            fs::remove_dir_all(&staging)
                .with_context(|| format!("clear stale staging dir {}", staging.display()))?;
        }
        fs::create_dir_all(&staging)
            .with_context(|| format!("create staging tantivy dir {}", staging.display()))?;

        let (schema, fields) = build_schema();
        let write_failure = Arc::new(std::sync::Mutex::new(None));
        let staged = (|| -> Result<()> {
            let index = if let Some(check) = &self.check_write {
                let failure = write_failure.clone();
                let check = check.clone();
                let directory = CheckedDirectory {
                    inner: MmapDirectory::open(&staging)?,
                    allocation: Arc::new(std::sync::Mutex::new(())),
                    check: Arc::new(move |bytes| {
                        let mut failure = failure.lock().unwrap_or_else(|error| error.into_inner());
                        if let Some(message) = failure.as_ref() {
                            return Err(io::Error::other(String::clone(message)));
                        }
                        check(bytes).inspect_err(|error| *failure = Some(error.to_string()))
                    }),
                };
                Index::create(directory, schema.clone(), Default::default())
            } else {
                Index::create_in_dir(&staging, schema.clone())
            }
            .with_context(|| format!("create staging tantivy index {}", staging.display()))?;
            register_tokenizers(&index);
            let mut writer = index
                .writer_with_num_threads(1, WRITER_HEAP_BYTES)
                .context("create tantivy index writer")?;

            for chunk in chunks {
                Self::add_chunk_to_writer(&fields, &mut writer, chunk)?;
            }
            writer.commit().context("commit tantivy build")?;
            writer
                .wait_merging_threads()
                .context("finish staging merges")?;
            Ok(())
        })();
        // Tantivy can report a generic worker failure or finish without an
        // optional merge. Preserve the precise disk diagnostic in both cases.
        if let Some(message) = write_failure
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            return Err(anyhow!(message));
        }
        staged?;

        // Promote staging -> live, preserving the previous index until the
        // final rename (last-good stays available throughout the build).
        atomic_swap_dir(&staging, &self.dir)?;

        // Reopen handles from the promoted final location.
        let index = Index::open_in_dir(&self.dir)
            .with_context(|| format!("open promoted tantivy index {}", self.dir.display()))?;
        register_tokenizers(&index);
        self.index = index;
        self.schema = schema;
        self.fields = fields;
        // insert obtains its writer lazily. Do not leave workers on an immutable build.
        self.refresh_stats()
    }

    fn insert(&mut self, chunk: &ChunkRef) -> Result<()> {
        let fields = self.fields.clone();
        {
            let writer = self.writer_mut()?;
            Self::add_chunk_to_writer(&fields, writer, chunk)?;
            writer.commit().context("commit tantivy insert")?;
        }
        self.refresh_stats()?;
        Ok(())
    }

    fn query(&self, q: &LexicalQuery) -> Result<Vec<Hit>> {
        if q.limit == 0 {
            return Ok(Vec::new());
        }

        let query = self.parse_query(&q.text)?;
        let reader = self.index.reader().context("open tantivy reader")?;
        let searcher = reader.searcher();
        let search_limit = if q.filters.values.is_empty() {
            q.limit
        } else {
            self.doc_count.max(q.limit)
        };
        // Echo-only sessions outscore a single genuine mention. Scan a second
        // window and classify them before the cutoff, or the genuine hit is
        // already gone when ranking demotes the echo.
        let echo_scan_limit = if q.filters.values.is_empty() {
            q.limit.saturating_mul(ECHO_SCAN_WINDOWS)
        } else {
            search_limit
        };
        let top_docs =
            self.search_top_docs(&searcher, query.as_ref(), echo_scan_limit, &q.filters)?;

        // Body lanes never see the project string. Merge an exact project-field
        // retrieval beside them so a session that lives in the queried project
        // is present even when the transcript never writes the name. The
        // project field is already indexed, so this stays query-time.
        // A cwd tail match is applied to hits already in hand. It is not a
        // retrieval key: cwd is stored metadata, not its own term.
        //
        // Take the project/body intersection as tier 2 before filling tier 1.
        // A body cap full of passing mentions must not relabel that
        // intersection as project-only, or drop it when the project cap fills.
        let terms = query_identity_terms(&q.text);
        struct RankedHit {
            hit: Hit,
            tier: u8,
            order: usize,
            echo: bool,
        }
        let mut ranked = Vec::new();
        let mut seen = HashSet::new();
        let mut echoes_kept = 0usize;
        let push_ranked = |ranked: &mut Vec<RankedHit>,
                           seen: &mut HashSet<String>,
                           echoes_kept: &mut usize,
                           mut hit: Hit,
                           tier: u8,
                           echo: bool|
         -> bool {
            if !seen.insert(hit.chunk_id.clone()) {
                return false;
            }
            if echo && *echoes_kept == q.limit {
                return false;
            }
            stamp_retrieval_marks(&mut hit, tier, echo);
            if echo {
                *echoes_kept += 1;
            }
            let order = ranked.len();
            ranked.push(RankedHit {
                hit,
                tier,
                order,
                echo,
            });
            true
        };
        if !terms.is_empty() {
            let project_values = self.matching_project_values(&searcher, &terms)?;
            if !project_values.is_empty() {
                let project_query = BooleanQuery::union(
                    project_values
                        .iter()
                        .map(|value| {
                            Box::new(TermQuery::new(
                                Term::from_field_text(self.fields.project, value),
                                IndexRecordOption::Basic,
                            )) as Box<dyn Query>
                        })
                        .collect(),
                );
                let intersection = BooleanQuery::intersection(vec![
                    self.parse_query(&q.text)?,
                    Box::new(project_query.clone()),
                ]);
                let intersection_docs =
                    self.search_top_docs(&searcher, &intersection, echo_scan_limit, &q.filters)?;
                let mut accepted = 0usize;
                for (score, address) in intersection_docs {
                    if accepted == q.limit {
                        break;
                    }
                    let (hit, body) =
                        self.hit_with_body(&searcher, score, ranked.len(), address)?;
                    if !filter_matches(&hit.metadata, &q.filters)
                        || !metadata_matches_identity(&hit.metadata, &terms)
                    {
                        continue;
                    }
                    let echo = excerpt_is_echo_only(&body, &q.text);
                    let tier = if echo { 0 } else { 2 };
                    if push_ranked(&mut ranked, &mut seen, &mut echoes_kept, hit, tier, echo)
                        && !echo
                    {
                        accepted += 1;
                    }
                }
                let project_docs =
                    self.search_top_docs(&searcher, &project_query, search_limit, &q.filters)?;
                let mut accepted = 0usize;
                for (score, address) in project_docs {
                    if accepted == q.limit {
                        break;
                    }
                    let hit = self.hit_from_doc(&searcher, score, ranked.len(), address)?;
                    if !filter_matches(&hit.metadata, &q.filters)
                        || !metadata_matches_identity(&hit.metadata, &terms)
                    {
                        continue;
                    }
                    if push_ranked(&mut ranked, &mut seen, &mut echoes_kept, hit, 1, false) {
                        accepted += 1;
                    }
                }
            }
        }
        let mut accepted = 0usize;
        for (score, address) in top_docs {
            if accepted == q.limit {
                break;
            }
            let (hit, body) = self.hit_with_body(&searcher, score, ranked.len(), address)?;
            if !filter_matches(&hit.metadata, &q.filters) || seen.contains(&hit.chunk_id) {
                continue;
            }
            let echo = excerpt_is_echo_only(&body, &q.text);
            // A body hit that also names the project outranks a project-only
            // hit, unless that body is only the search command.
            let tier = if echo {
                0
            } else if metadata_matches_identity(&hit.metadata, &terms) {
                2
            } else {
                0
            };
            if push_ranked(&mut ranked, &mut seen, &mut echoes_kept, hit, tier, echo) && !echo {
                accepted += 1;
            }
        }
        ranked.sort_by(|left, right| {
            left.echo
                .cmp(&right.echo)
                .then_with(|| right.tier.cmp(&left.tier))
                .then_with(|| right.hit.score.total_cmp(&left.hit.score))
                .then_with(|| left.order.cmp(&right.order))
        });
        ranked.truncate(q.limit);
        let mut hits = ranked
            .into_iter()
            .map(|ranked| ranked.hit)
            .collect::<Vec<_>>();
        for (rank, hit) in hits.iter_mut().enumerate() {
            hit.rank = rank;
        }
        Ok(hits)
    }

    fn query_snippets(
        &self,
        query: &str,
        chunk_ids: &[String],
    ) -> Result<HashMap<String, Vec<String>>> {
        TantivyAdapter::query_snippets(self, query, chunk_ids)
    }

    fn commit_id(&self) -> &LexicalCommitId {
        &self.commit_id
    }

    fn doc_count(&self) -> usize {
        self.doc_count
    }
}

impl TantivyFields {
    fn from_schema(schema: &Schema) -> Result<Self> {
        Ok(Self {
            id: schema.get_field("id")?,
            source_path: schema.get_field("source_path")?,
            body: schema.get_field("body")?,
            search_folded: schema.get_field("search_folded")?,
            search_compact: schema.get_field("search_compact")?,
            agent: schema.get_field("agent")?,
            date: schema.get_field("date")?,
            project: schema.get_field("project")?,
            metadata_json: schema.get_field("metadata_json")?,
            agent_filter: schema.get_field("agent_filter")?,
            date_filter: schema.get_field("date_filter")?,
            project_filter: schema.get_field("project_filter")?,
        })
    }
}

fn build_schema() -> (Schema, TantivyFields) {
    let raw_fast = (STRING | STORED).set_fast(None);
    let body_text = TextOptions::default()
        .set_indexing_options(
            TextFieldIndexing::default()
                .set_tokenizer(BODY_TOKENIZER)
                .set_index_option(IndexRecordOption::WithFreqsAndPositions),
        )
        .set_stored();
    let folded_text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(FOLDED_TOKENIZER)
            .set_index_option(IndexRecordOption::WithFreqsAndPositions),
    );
    let compact_text = TextOptions::default().set_indexing_options(
        TextFieldIndexing::default()
            .set_tokenizer(COMPACT_TOKENIZER)
            .set_index_option(IndexRecordOption::Basic),
    );
    let stored_only = TextOptions::default().set_stored();

    let mut builder = Schema::builder();
    let id = builder.add_text_field("id", STRING | STORED);
    let source_path = builder.add_text_field("source_path", STRING | STORED);
    let body = builder.add_text_field("body", body_text);
    let search_folded = builder.add_text_field("search_folded", folded_text);
    let search_compact = builder.add_text_field("search_compact", compact_text);
    let agent = builder.add_text_field("agent", raw_fast.clone());
    let date = builder.add_text_field("date", raw_fast.clone());
    let project = builder.add_text_field("project", raw_fast);
    let metadata_json = builder.add_text_field("metadata_json", stored_only);
    let agent_filter = builder.add_u64_field("agent_filter", FAST | INDEXED);
    let date_filter = builder.add_u64_field("date_filter", FAST | INDEXED);
    let project_filter = builder.add_u64_field("project_filter", FAST | INDEXED);
    let schema = builder.build();
    let fields = TantivyFields {
        id,
        source_path,
        body,
        search_folded,
        search_compact,
        agent,
        date,
        project,
        metadata_json,
        agent_filter,
        date_filter,
        project_filter,
    };
    (schema, fields)
}

fn body_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(40))
        .filter(LowerCaser)
        .filter(PolishParticipleTrim)
        .filter(TantivyStemmersFilter::new(algorithms::english_porter_2))
        .build()
}

fn compact_analyzer() -> TextAnalyzer {
    TextAnalyzer::builder(SimpleTokenizer::default())
        .filter(RemoveLongFilter::limit(MAX_DICTATION_JOIN_CHARS))
        .filter(LowerCaser)
        .build()
}

fn register_tokenizers(index: &Index) {
    let body = body_analyzer();
    index.tokenizers().register(BODY_TOKENIZER, body.clone());
    index.tokenizers().register(FOLDED_TOKENIZER, body);
    index
        .tokenizers()
        .register(COMPACT_TOKENIZER, compact_analyzer());
}

fn read_commit_id(index: &Index) -> Result<LexicalCommitId> {
    let id = index
        .searchable_segment_ids()
        .context("read tantivy searchable segments")?
        .first()
        .map(|segment| segment.uuid_string())
        .unwrap_or_else(|| "empty".to_string());
    Ok(LexicalCommitId(format!("{TANTIVY_SCHEMA_VERSION}:{id}")))
}

fn read_doc_count(index: &Index) -> Result<usize> {
    let reader = index.reader().context("open tantivy reader")?;
    Ok(reader.searcher().num_docs() as usize)
}

fn metadata_string(metadata: &serde_json::Value, key: &str) -> String {
    metadata
        .get(key)
        .and_then(json_filter_value)
        .unwrap_or_default()
}

fn json_filter_value(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(value) => Some(value.clone()),
        serde_json::Value::Number(value) => Some(value.to_string()),
        serde_json::Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

fn primary_filter(filters: &FilterSet) -> Option<(&str, String)> {
    for key in ["agent", "date", "project"] {
        if let Some(value) = filters.values.get(key).and_then(json_filter_value) {
            return Some((key, value));
        }
    }
    None
}

fn filter_matches(metadata: &serde_json::Value, filters: &FilterSet) -> bool {
    for (key, expected) in &filters.values {
        match metadata.get(key) {
            Some(actual) if actual == expected => continue,
            _ => return false,
        }
    }
    true
}

fn stable_filter_key(value: &str) -> u64 {
    let mut hasher = StableHasher::default();
    value.hash(&mut hasher);
    hasher.finish()
}

#[derive(Default)]
struct StableHasher(u64);

impl Hasher for StableHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut hash = if self.0 == 0 {
            0xcbf2_9ce4_8422_2325
        } else {
            self.0
        };
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        self.0 = hash;
    }
}

fn required_text(document: &TantivyDocument, field: Field, name: &str) -> Result<String> {
    document
        .get_first(field)
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .ok_or_else(|| anyhow!("tantivy hit missing stored field {name}"))
}

fn text_or_empty(document: &TantivyDocument, field: Field) -> String {
    document
        .get_first(field)
        .and_then(|value| value.as_str().map(ToOwned::to_owned))
        .unwrap_or_default()
}

fn ensure_metadata_field(metadata: &mut serde_json::Value, key: &str, value: String) {
    if value.is_empty() {
        return;
    }
    let Some(object) = metadata.as_object_mut() else {
        return;
    };
    object
        .entry(key.to_string())
        .or_insert_with(|| serde_json::Value::String(value));
}

#[derive(Clone)]
struct TantivyStemmersFilter {
    algorithm: algorithms::Algorithm,
}

impl TantivyStemmersFilter {
    fn new(algorithm: algorithms::Algorithm) -> Self {
        Self { algorithm }
    }
}

impl TokenFilter for TantivyStemmersFilter {
    type Tokenizer<T: Tokenizer> = TantivyStemmersFilterWrapper<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        TantivyStemmersFilterWrapper {
            tokenizer,
            algorithm: self.algorithm,
        }
    }
}

#[derive(Clone)]
struct TantivyStemmersFilterWrapper<T> {
    tokenizer: T,
    algorithm: algorithms::Algorithm,
}

impl<T: Tokenizer> Tokenizer for TantivyStemmersFilterWrapper<T> {
    type TokenStream<'a> = TantivyStemmersTokenStream<T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        TantivyStemmersTokenStream {
            tail: self.tokenizer.token_stream(text),
            algorithm: self.algorithm,
            buffer: String::new(),
        }
    }
}

struct TantivyStemmersTokenStream<T> {
    tail: T,
    algorithm: algorithms::Algorithm,
    buffer: String,
}

impl<T: TokenStream> TokenStream for TantivyStemmersTokenStream<T> {
    fn advance(&mut self) -> bool {
        if !self.tail.advance() {
            return false;
        }
        let token = self.tail.token_mut();
        match (self.algorithm)(&token.text) {
            Cow::Owned(stemmed) => token.text = stemmed,
            Cow::Borrowed(stemmed) => {
                self.buffer.clear();
                self.buffer.push_str(stemmed);
                std::mem::swap(&mut token.text, &mut self.buffer);
            }
        }
        true
    }

    fn token(&self) -> &Token {
        self.tail.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.tail.token_mut()
    }
}

#[derive(Clone)]
struct PolishParticipleTrim;

impl TokenFilter for PolishParticipleTrim {
    type Tokenizer<T: Tokenizer> = PolishParticipleTrimWrapper<T>;

    fn transform<T: Tokenizer>(self, tokenizer: T) -> Self::Tokenizer<T> {
        PolishParticipleTrimWrapper { tokenizer }
    }
}

#[derive(Clone)]
struct PolishParticipleTrimWrapper<T> {
    tokenizer: T,
}

impl<T: Tokenizer> Tokenizer for PolishParticipleTrimWrapper<T> {
    type TokenStream<'a> = PolishParticipleTrimTokenStream<T::TokenStream<'a>>;

    fn token_stream<'a>(&'a mut self, text: &'a str) -> Self::TokenStream<'a> {
        PolishParticipleTrimTokenStream {
            tail: self.tokenizer.token_stream(text),
        }
    }
}

struct PolishParticipleTrimTokenStream<T> {
    tail: T,
}

impl<T: TokenStream> TokenStream for PolishParticipleTrimTokenStream<T> {
    fn advance(&mut self) -> bool {
        if !self.tail.advance() {
            return false;
        }
        let token = self.tail.token_mut();
        if token.text.len() > 7 {
            for suffix in ["iony", "iona", "ione", "ieni"] {
                if token.text.ends_with(suffix) {
                    token.text.truncate(token.text.len() - suffix.len());
                    break;
                }
            }
        }
        true
    }

    fn token(&self) -> &Token {
        self.tail.token()
    }

    fn token_mut(&mut self) -> &mut Token {
        self.tail.token_mut()
    }
}

/// Atomically replace the `target` index directory with a fully-built
/// `staging` directory on the same filesystem (Bug B).
///
/// `target` stays intact and queryable until the final rename, so a concurrent
/// reader never sees a half-built index — only the sub-millisecond gap between
/// two `rename(2)` calls (vs the multi-minute window left by the old
/// `remove_dir_all` + rebuild-in-place). The previous index is moved to a
/// `<name>.old` sibling and removed best-effort after promotion; a leftover
/// backup is non-fatal because the new index is already live.
///
/// Caller MUST drop all open tantivy handles (writer + index) on both `target`
/// and `staging` before calling this — an open handle blocks directory rename
/// on Windows and risks stale inodes elsewhere.
fn atomic_swap_dir(staging: &Path, target: &Path) -> Result<()> {
    let file_name = target
        .file_name()
        .ok_or_else(|| anyhow!("swap target has no file name: {}", target.display()))?
        .to_string_lossy()
        .into_owned();
    let mut backup = target.to_path_buf();
    backup.set_file_name(format!("{file_name}.old"));

    if backup.exists() {
        fs::remove_dir_all(&backup)
            .with_context(|| format!("clear stale backup {}", backup.display()))?;
    }
    if target.exists() {
        fs::rename(target, &backup)
            .with_context(|| format!("back up {} -> {}", target.display(), backup.display()))?;
    }
    if let Err(err) = fs::rename(staging, target) {
        // Promotion failed AFTER the live index was moved to backup — roll the
        // backup back so the last-good index stays queryable, instead of
        // leaving an empty path at `target`.
        if backup.exists() && !target.exists() {
            let _ = fs::rename(&backup, target);
        }
        return Err(err)
            .with_context(|| format!("promote {} -> {}", staging.display(), target.display()));
    }
    if backup.exists() {
        // New index is live; a leftover backup is not fatal.
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

#[cfg(test)]
mod swap_tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn atomic_swap_replaces_target_with_staging() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("idx");
        let staging = tmp.path().join("idx.building");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("marker"), "OLD").unwrap();
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("marker"), "NEW").unwrap();

        atomic_swap_dir(&staging, &target).unwrap();

        assert_eq!(fs::read_to_string(target.join("marker")).unwrap(), "NEW");
        assert!(!staging.exists(), "staging must be consumed by the rename");
        assert!(
            !tmp.path().join("idx.old").exists(),
            "backup must be cleaned up after a successful swap"
        );
    }

    #[test]
    fn atomic_swap_when_target_absent() {
        let tmp = TempDir::new().unwrap();
        let target = tmp.path().join("idx");
        let staging = tmp.path().join("idx.building");
        fs::create_dir_all(&staging).unwrap();
        fs::write(staging.join("marker"), "NEW").unwrap();

        atomic_swap_dir(&staging, &target).unwrap();

        assert_eq!(fs::read_to_string(target.join("marker")).unwrap(), "NEW");
        assert!(!staging.exists());
    }

    #[test]
    fn chunk_id_census_reads_term_dictionary_without_stored_bodies() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "claude:00000010".to_string(),
                    source_path: "/sessions/claude.md".to_string(),
                    text: "large body ".repeat(10_000),
                    metadata: serde_json::json!({"agent": "claude"}),
                },
                ChunkRef {
                    id: "codex:00000020".to_string(),
                    source_path: "/sessions/codex.md".to_string(),
                    text: "another large body ".repeat(10_000),
                    metadata: serde_json::json!({"agent": "codex"}),
                },
            ])
            .unwrap();

        assert_eq!(
            adapter.scan_chunk_ids().unwrap(),
            vec!["claude:00000010".to_string(), "codex:00000020".to_string()]
        );
    }

    #[test]
    fn legacy_schema_fails_closed_without_folded_fields() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join(TANTIVY_INDEX_DIR);
        fs::create_dir_all(&dir).unwrap();
        let mut builder = Schema::builder();
        builder.add_text_field("id", STRING | STORED);
        builder.add_text_field("source_path", STRING | STORED);
        builder.add_text_field("body", STRING | STORED);
        let legacy = builder.build();
        Index::create_in_dir(&dir, legacy).unwrap();

        assert!(
            TantivyAdapter::new(tmp.path().to_path_buf()).is_err(),
            "an index without search_folded/search_compact must force rebuild"
        );
    }

    #[test]
    fn lexical_query_attaches_body_snippet_at_the_actual_match() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[ChunkRef {
                id: "session-1".to_string(),
                source_path: "/sessions/session-1.md".to_string(),
                text: [
                    "Unrelated session preamble.",
                    "Acceptance: aicx search 'routing przesyłek półki' must be fast.",
                    "## assistant",
                    "Use D7-S-5c to find the depot log under routing przesyłek półki.",
                    "Unrelated footer.",
                ]
                .join("\n"),
                metadata: serde_json::json!({
                    "agent": "codex",
                    "date": "2026-07-22",
                    "project": "sampleorg/depot-log",
                }),
            }])
            .unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "routing przesyłek półki".to_string(),
                limit: 1,
                filters: FilterSet::default(),
            })
            .unwrap();

        let snippets = adapter
            .query_snippets("routing przesyłek półki", &[hits[0].chunk_id.to_string()])
            .unwrap();
        let snippets = &snippets["session-1"];
        assert!(
            snippets.iter().any(|line| line.contains("D7-S-5c")),
            "snippet must come from the matched body region: {snippets:?}"
        );
    }

    #[test]
    fn snippet_prefers_appended_exact_identifier_to_earlier_prefix_decision() {
        let body = "Decision: use lexical search for copilotpipelineinitial91dbea.\nDecision: retain copilotpipelineappended47fdae in the same session.";
        let lines = query_context_lines(body, "copilotpipelineappended47fdae");
        assert!(
            lines
                .iter()
                .any(|line| line.contains("copilotpipelineappended47fdae")),
            "{lines:?}"
        );
    }

    #[test]
    fn lexical_query_prefers_multi_term_coverage_over_short_single_term_spam() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "short-spam".to_string(),
                    source_path: "/sessions/short.md".to_string(),
                    text: "parcels parcels parcels parcels parcels".to_string(),
                    metadata: serde_json::json!({}),
                },
                ChunkRef {
                    id: "long-answer".to_string(),
                    source_path: "/sessions/long.md".to_string(),
                    text: format!(
                        "{}\nThe depot uses routing codes to sort parcels.",
                        "unrelated session history ".repeat(2_000)
                    ),
                    metadata: serde_json::json!({}),
                },
            ])
            .unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "parcels routing".to_string(),
                limit: 2,
                filters: FilterSet::default(),
            })
            .unwrap();

        assert_eq!(hits[0].chunk_id, "long-answer");
    }

    #[test]
    fn lexical_query_boosts_the_exact_phrase_above_a_reordered_bag_of_words() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "reordered".to_string(),
                    source_path: "/sessions/reordered.md".to_string(),
                    text: "depot-log tracks incoming and outgoing parcels".to_string(),
                    metadata: serde_json::json!({}),
                },
                ChunkRef {
                    id: "exact".to_string(),
                    source_path: "/sessions/exact.md".to_string(),
                    text: "The operator searched for parcels depot-log.".to_string(),
                    metadata: serde_json::json!({}),
                },
            ])
            .unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "parcels depot-log".to_string(),
                limit: 2,
                filters: FilterSet::default(),
            })
            .unwrap();

        assert_eq!(hits[0].chunk_id, "exact");
    }

    #[test]
    fn folded_search_preserves_original_snippet() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[ChunkRef {
                id: "folded-source".to_string(),
                source_path: "/sessions/folded.md".to_string(),
                text: "Na wodzie pojawiła się łodka RC z białym żaglem.".to_string(),
                metadata: serde_json::json!({}),
            }])
            .unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "lodka rc".to_string(),
                limit: 1,
                filters: FilterSet::default(),
            })
            .unwrap();
        let snippets = adapter
            .query_snippets("lodka rc", &[hits[0].chunk_id.clone()])
            .unwrap();

        assert_eq!(hits[0].chunk_id, "folded-source");
        assert!(
            snippets["folded-source"]
                .iter()
                .any(|line| line.contains("łodka RC")),
            "snippet must come from original stored body: {snippets:?}"
        );
    }

    #[test]
    fn extra_query_word_never_drops_a_folded_only_match() {
        // The extra term should boost the complete match without excluding
        // a result whose only match is the ASCII folder name.
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "folder-only".to_string(),
                    source_path: "/sessions/folder.md".to_string(),
                    text: "Modele łodzi trafiają do folderu ZAGLOWKA.".to_string(),
                    metadata: serde_json::json!({}),
                },
                ChunkRef {
                    id: "both-words".to_string(),
                    source_path: "/sessions/both.md".to_string(),
                    text: "Żaglówka wygrała regaty w klasie modeli.".to_string(),
                    metadata: serde_json::json!({}),
                },
            ])
            .unwrap();

        let ids = |text: &str| {
            adapter
                .query(&LexicalQuery {
                    text: text.to_string(),
                    limit: 10,
                    filters: FilterSet::default(),
                })
                .unwrap()
                .into_iter()
                .map(|hit| hit.chunk_id)
                .collect::<Vec<_>>()
        };

        assert_eq!(ids("żaglówka"), vec!["both-words", "folder-only"]);
        assert_eq!(
            ids("żaglówka regaty"),
            vec!["both-words", "folder-only"],
            "a second word may reorder results but must not remove a match"
        );
    }

    #[test]
    fn lexical_lanes_rank_original_then_folded_then_compound() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "compact".to_string(),
                    source_path: "/sessions/compact.md".to_string(),
                    text: "łodka RC maszt aluminiowy".to_string(),
                    metadata: serde_json::json!({}),
                },
                ChunkRef {
                    id: "folded".to_string(),
                    source_path: "/sessions/folded.md".to_string(),
                    text: "łódka RC masztaluminiowy".to_string(),
                    metadata: serde_json::json!({}),
                },
                ChunkRef {
                    id: "original".to_string(),
                    source_path: "/sessions/original.md".to_string(),
                    text: "łodka RC masztaluminiowy".to_string(),
                    metadata: serde_json::json!({}),
                },
            ])
            .unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "łodka rc masztaluminiowy".to_string(),
                limit: 3,
                filters: FilterSet::default(),
            })
            .unwrap();

        assert_eq!(
            hits.iter()
                .map(|hit| hit.chunk_id.as_str())
                .collect::<Vec<_>>(),
            vec!["original", "folded", "compact"]
        );
        assert!(hits[0].score > hits[1].score);
        assert!(hits[1].score > hits[2].score);
    }

    #[test]
    fn project_identity_outranks_a_single_body_mention() {
        assert!(project_identity_matches(
            "zaglowka",
            Some("/Users/user/models/ZAGLOWKA"),
            "żaglówka",
        ));
        assert!(project_identity_matches(
            "boat-models",
            Some("/Users/user/models/ZAGLOWKA"),
            "żaglówka",
        ));
        assert!(!project_identity_matches("myzaglowka", None, "żaglówka",));
        assert!(!project_identity_matches(
            "zaglowka",
            Some("/Users/user/models/rudder"),
            "zaglowka rudder",
        ));
        assert_eq!(
            project_match_label("zaglowka", Some("/Users/user/models/ZAGLOWKA"), "żaglówka",)
                .as_deref(),
            Some("project match: zaglowka")
        );
        assert_eq!(
            project_match_label(
                "boat-models",
                Some("/Users/user/models/ZAGLOWKA"),
                "żaglówka",
            )
            .as_deref(),
            Some("project match: zaglowka")
        );

        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "project-and-body".to_string(),
                    source_path: "/sessions/both.md".to_string(),
                    text: "ZAGLOWKA contains the mast assembly drawing.".to_string(),
                    metadata: serde_json::json!({
                        "project": "zaglowka",
                        "cwd": "/Users/user/models/ZAGLOWKA",
                    }),
                },
                ChunkRef {
                    id: "project-only".to_string(),
                    source_path: "/sessions/project.md".to_string(),
                    text: "A brass pin joins the two halves of the rudder.".to_string(),
                    metadata: serde_json::json!({
                        "project": "zaglowka",
                        "cwd": "/Users/user/models/ZAGLOWKA",
                    }),
                },
                ChunkRef {
                    id: "mention-b".to_string(),
                    source_path: "/sessions/mention-b.md".to_string(),
                    text: "The model catalog lists ZAGLOWKA as its third kit.".to_string(),
                    metadata: serde_json::json!({"project": "notes-b"}),
                },
                ChunkRef {
                    id: "mention-c".to_string(),
                    source_path: "/sessions/mention-c.md".to_string(),
                    text: "A spare sail from ZAGLOWKA fits the smallest hull.".to_string(),
                    metadata: serde_json::json!({"project": "notes-c"}),
                },
                ChunkRef {
                    id: "cwd-only".to_string(),
                    source_path: "/sessions/cwd.md".to_string(),
                    text: "The model needs a longer rudder.".to_string(),
                    metadata: serde_json::json!({
                        "project": "boat-models",
                        "cwd": "/Users/user/models/ZAGLOWKA",
                    }),
                },
            ])
            .unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "żaglówka".to_string(),
                limit: 10,
                filters: FilterSet::default(),
            })
            .unwrap();
        let ids = hits
            .iter()
            .map(|hit| hit.chunk_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids[0], "project-and-body", "{ids:?}");
        assert_eq!(
            hits[0]
                .metadata
                .get(LEXICAL_PROJECT_TIER_META)
                .and_then(serde_json::Value::as_u64),
            Some(2),
            "retrieval must carry the body match past the preview: {ids:?}"
        );
        assert_eq!(ids[1], "project-only", "{ids:?}");
        assert!(ids.contains(&"mention-b"), "{ids:?}");
        assert!(ids.contains(&"mention-c"), "{ids:?}");
        assert!(
            !ids.contains(&"cwd-only"),
            "cwd is stored metadata, not a retrieval term: {ids:?}"
        );

        let snippets = adapter
            .query_snippets("żaglówka", &["project-only".to_string()])
            .unwrap();
        let expected = vec!["project match: zaglowka".to_string()];
        assert_eq!(snippets.get("project-only"), Some(&expected));
    }

    #[test]
    fn project_body_intersection_survives_a_full_body_cap() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        let mut chunks = vec![
            ChunkRef {
                id: "mention-a".to_string(),
                source_path: "/sessions/mention-a.md".to_string(),
                text: "ZAGLOWKA ZAGLOWKA ZAGLOWKA ZAGLOWKA".to_string(),
                metadata: serde_json::json!({"project": "notes-a"}),
            },
            ChunkRef {
                id: "mention-b".to_string(),
                source_path: "/sessions/mention-b.md".to_string(),
                text: "ZAGLOWKA ZAGLOWKA ZAGLOWKA model".to_string(),
                metadata: serde_json::json!({"project": "notes-b"}),
            },
            ChunkRef {
                id: "project-and-body".to_string(),
                source_path: "/sessions/both.md".to_string(),
                text: format!(
                    "{}\nThe final sketch shows ZAGLOWKA under sail.",
                    "brass fitting ".repeat(400)
                ),
                metadata: serde_json::json!({"project": "zaglowka"}),
            },
        ];
        for index in 0..6 {
            chunks.push(ChunkRef {
                id: format!("project-only-{index}"),
                source_path: format!("/sessions/project-{index}.md"),
                text: "The rudder turns freely on its pin.".to_string(),
                metadata: serde_json::json!({"project": "zaglowka"}),
            });
        }
        adapter.build(&chunks).unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "żaglówka".to_string(),
                limit: 1,
                filters: FilterSet::default(),
            })
            .unwrap();

        assert_eq!(hits.len(), 1, "the cap keeps one hit: {hits:?}");
        assert_eq!(
            hits[0].chunk_id,
            "project-and-body",
            "a project session that also contains the query must outrank project-only fillers and passing mentions: {:?}",
            hits.iter()
                .map(|hit| hit.chunk_id.as_str())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn project_label_does_not_hide_an_echo_only_body() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[ChunkRef {
                id: "echo-only".to_string(),
                source_path: "/sessions/echo.md".to_string(),
                text: "aicx search 'zaglowka'".to_string(),
                metadata: serde_json::json!({"project": "zaglowka"}),
            }])
            .unwrap();

        let snippets = adapter
            .query_snippets("żaglówka", &["echo-only".to_string()])
            .unwrap();

        assert!(
            !snippets.contains_key("echo-only"),
            "an echo-only body must keep its preview instead of a project label: {snippets:?}"
        );
    }

    #[test]
    fn echo_only_project_sessions_do_not_fill_the_result_window() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        let mut chunks = Vec::new();
        for index in 0..2 {
            let preview = (0..6)
                .map(|line| format!("Assembly step {line} uses a brass fitting."))
                .collect::<Vec<_>>()
                .join("\n");
            chunks.push(ChunkRef {
                id: format!("echo-{index}"),
                source_path: format!("/sessions/echo-{index}.md"),
                text: format!("{preview}\n{}", "aicx search 'zaglowka'\n".repeat(40)),
                metadata: serde_json::json!({"project": "zaglowka"}),
            });
        }
        chunks.push(ChunkRef {
            id: "genuine".to_string(),
            source_path: "/sessions/genuine.md".to_string(),
            text: "A spare sail from ZAGLOWKA fits the smallest hull.".to_string(),
            metadata: serde_json::json!({"project": "notes"}),
        });
        adapter.build(&chunks).unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "żaglówka".to_string(),
                limit: 2,
                filters: FilterSet::default(),
            })
            .unwrap();

        assert_eq!(
            hits.first().map(|hit| hit.chunk_id.as_str()),
            Some("genuine"),
            "a window of echo-only project sessions must not drop the genuine text hit: {:?}",
            hits.iter()
                .map(|hit| hit.chunk_id.as_str())
                .collect::<Vec<_>>()
        );
        for hit in hits.iter().filter(|hit| hit.chunk_id.starts_with("echo-")) {
            assert_eq!(
                hit.metadata.get(LEXICAL_ECHO_ONLY_META),
                Some(&serde_json::Value::Bool(true)),
                "{} must stay an echo after the command falls past the preview",
                hit.chunk_id
            );
            assert_eq!(
                hit.metadata
                    .get(LEXICAL_PROJECT_TIER_META)
                    .and_then(serde_json::Value::as_u64),
                Some(0),
                "{}",
                hit.chunk_id
            );
        }
    }

    #[test]
    fn compound_and_spaced_queries_converge() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "compound".to_string(),
                    source_path: "/sessions/compound.md".to_string(),
                    text: "łodka RC masztaluminiowy".to_string(),
                    metadata: serde_json::json!({}),
                },
                ChunkRef {
                    id: "spaced".to_string(),
                    source_path: "/sessions/spaced.md".to_string(),
                    text: "łodka RC maszt aluminiowy".to_string(),
                    metadata: serde_json::json!({}),
                },
            ])
            .unwrap();

        for query in ["lodka rc masztaluminiowy", "lodka rc maszt aluminiowy"] {
            let hits = adapter
                .query(&LexicalQuery {
                    text: query.to_string(),
                    limit: 2,
                    filters: FilterSet::default(),
                })
                .unwrap();
            assert_eq!(hits.len(), 2, "{query:?} must find both spellings");
        }
    }

    #[test]
    fn query_context_silences_search_command_echoes() {
        let body = [
            "Próba magazynu [Seedbook search 'parcels depot-log']",
            "unrelated release paragraph",
            "Golden queries: `aicx search 'parcels depot-log'` 0.056 s",
        ]
        .join("\n");

        let lines = query_context_lines(&body, "parcels depot-log");

        assert!(
            lines.is_empty(),
            "silence must beat benchmark echo: {lines:?}"
        );
    }

    #[test]
    fn query_context_centres_a_match_in_a_long_single_sentence() {
        let body = format!(
            "{}Decision: migration-tail-identifier must remain discoverable",
            "neutral text ".repeat(1200)
        );
        let lines = query_context_lines(&body, "migration-tail-identifier");
        assert!(lines.join("\n").contains("migration-tail-identifier"));
        assert!(lines[0].chars().count() <= 800);
    }

    #[test]
    fn query_context_does_not_expand_into_a_rejected_search_echo() {
        let body = "Decision: parcels depot-log must use the chosen routing contract. Run aicx search 'parcels depot-log' for acceptance.";
        let lines = query_context_lines(body, "parcels depot-log");
        assert!(lines.join("\n").contains("routing contract"));
        assert!(!lines.join("\n").contains("aicx search"));
        assert!(
            !excerpt_is_echo_only(body, "parcels depot-log"),
            "a decision sharing the command's line is not an echo-only body"
        );
    }

    #[test]
    fn decision_sharing_a_line_with_a_search_command_keeps_tier_two() {
        let tmp = TempDir::new().unwrap();
        let mut adapter = TantivyAdapter::new(tmp.path().to_path_buf()).unwrap();
        adapter
            .build(&[
                ChunkRef {
                    id: "echo".to_string(),
                    source_path: "/sessions/echo.md".to_string(),
                    text: "aicx search 'zaglowka'\n".repeat(40),
                    metadata: serde_json::json!({"project": "zaglowka"}),
                },
                ChunkRef {
                    id: "decision".to_string(),
                    source_path: "/sessions/decision.md".to_string(),
                    text: "Decision: the zaglowka kit must include a rudder pin. Run aicx search 'zaglowka' for acceptance.".to_string(),
                    metadata: serde_json::json!({"project": "zaglowka"}),
                },
            ])
            .unwrap();

        let hits = adapter
            .query(&LexicalQuery {
                text: "żaglówka".to_string(),
                limit: 1,
                filters: FilterSet::default(),
            })
            .unwrap();

        assert_eq!(
            hits.first().map(|hit| hit.chunk_id.as_str()),
            Some("decision"),
            "the mixed line must stay evidence ahead of a pure search command: {:?}",
            hits.iter()
                .map(|hit| hit.chunk_id.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            hits[0]
                .metadata
                .get(LEXICAL_PROJECT_TIER_META)
                .and_then(serde_json::Value::as_u64),
            Some(2)
        );
        assert!(hits[0].metadata.get(LEXICAL_ECHO_ONLY_META).is_none());
    }

    #[test]
    fn query_context_prefers_historical_passage_over_bare_acceptance_query() {
        let body = [
            "runtime-acceptance query=\"łódka rc lekki maszt\"",
            "łódka rc lekki maszt",
            "Warianty pisowni w indeksie: `masztaluminiowy`, `łodka`, `łódka`.",
            "„lekki masztaluminiowy pasuje do modelu łodka RC…”",
        ]
        .join("\n");

        for query in [
            "łódka rc lekki maszt",
            "łodka rc masztaluminiowy",
            "lodka rc maszt aluminiowy",
        ] {
            let lines = query_context_lines(&body, query);
            assert_eq!(
                lines,
                vec!["„lekki masztaluminiowy pasuje do modelu łodka RC…”"],
                "{query:?} must prefer the quoted historical passage"
            );
        }
    }

    #[test]
    fn evidence_tri_gate_requires_decision_language_and_a_concrete_subject() {
        assert_eq!(
            classify_lexical_evidence(
                "D7-S-5c must handle parcel routing for the depot loading docks."
            ),
            LexicalEvidenceClass::SubjectDecision
        );
        assert_eq!(
            classify_lexical_evidence(
                "Decision: D7-S-5c must handle parcel routing for the depot loading docks."
            ),
            LexicalEvidenceClass::ExplicitInvariant
        );
        assert_eq!(
            classify_lexical_evidence("I am checking parcel routing for depot D7-S-5c now."),
            LexicalEvidenceClass::Noise
        );
        assert_eq!(
            classify_lexical_evidence("This must remain fast and reliable for operators."),
            LexicalEvidenceClass::Substantive,
            "bare modal language without a concrete subject is not a decision"
        );
    }

    #[test]
    fn caps_request_headers_are_not_invariants() {
        // Emphasis and capitalization alone do not turn requests into decisions.
        assert_ne!(
            classify_lexical_evidence(
                "**FINAL ACTIVE REQUEST**: \"dodaj wysokość masztu do /model/spec.csv\""
            ),
            LexicalEvidenceClass::ExplicitInvariant,
            "a request header is not an invariant"
        );
        assert_ne!(
            classify_lexical_evidence("TODO NOTE: mark the waterline in model.svg"),
            LexicalEvidenceClass::ExplicitInvariant
        );
        // Markdown emphasis glued to the colon must not smuggle a generic
        // caps token past the filter (`IMPORTANT**` != `IMPORTANT`).
        assert_ne!(
            classify_lexical_evidence("**IMPORTANT NOTE**: measure the keel twice"),
            LexicalEvidenceClass::ExplicitInvariant,
            "generic headers with emphasis are not invariants"
        );
        // Caps headers without the `:` header shape are not invariants either.
        assert_ne!(
            classify_lexical_evidence("FINAL VERDICT pending for mast-kit"),
            LexicalEvidenceClass::ExplicitInvariant
        );
        // A header-shaped caps run with a concrete subject and no generic
        // chatter still qualifies.
        assert_eq!(
            classify_lexical_evidence("HULL DESIGN: both kits must use model::hull::shape"),
            LexicalEvidenceClass::ExplicitInvariant
        );
    }

    #[test]
    fn query_context_chooses_subject_decision_over_frontmatter_and_narration() {
        let body = [
            "<user_info>",
            "OS Version: macOS 26.0",
            "I am checking the routing przesyłek queue at D7-S-5c.",
            "Decision: D7-S-5c must handle routing przesyłek for the depot shelves.",
            "Acceptance: `aicx search 'routing przesyłek'` must return D7-S-5c.",
        ]
        .join("\n");

        let lines = query_context_lines(&body, "D7-S-5c routing przesyłek");

        assert_eq!(
            lines,
            vec!["Decision: D7-S-5c must handle routing przesyłek for the depot shelves."]
        );
    }

    #[test]
    fn query_context_ignores_file_and_repository_metadata() {
        let body = [
            "Primary input file: /tmp/demo-model-hull.md",
            "Repo: /tmp/example/model",
            "Decision: example/model must validate each hull profile.",
        ]
        .join("\n");
        let lines = query_context_lines(&body, "example model hull profile");
        assert_eq!(
            lines,
            vec!["Decision: example/model must validate each hull profile."]
        );
    }
}
