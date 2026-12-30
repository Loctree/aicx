//! Lifetime of one immutable publication. Locks are released by the OS on exit.
use super::{HYBRID_GENERATIONS_DIR_NAME, resolve_hybrid_generation_dir};
use anyhow::{Context, Result, ensure};
use std::fs::{self, File};
use std::path::{Path, PathBuf};

fn check_path(path: &Path) -> Result<()> {
    // Store locations (including indexed) may be operator-provided aliases.
    // Generation entries themselves must always be real directories.
    ensure!(
        !path.is_symlink(),
        "symlink in generation path {}",
        path.display()
    );
    Ok(())
}

fn lock_file(dir: &Path) -> Result<File> {
    check_path(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let file = crate::sanitize::open_file_validated(dir)?;
        let opened = file.metadata()?;
        let named = fs::symlink_metadata(dir)?;
        ensure!(
            named.is_dir() && named.dev() == opened.dev() && named.ino() == opened.ino(),
            "generation changed while opening"
        );
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        let path = dir.join(".lease");
        ensure!(!path.is_symlink(), "invalid lease");
        crate::sanitize::open_file_validated(&path)
    }
}

pub(crate) fn pin(dir: &Path) -> Result<File> {
    // Older Windows generations have no lease file. Cleanup cannot obtain
    // an exclusive lock on them, so they remain readable without migration.
    #[cfg(not(unix))]
    if !dir.join(".lease").try_exists()? {
        check_path(dir)?;
        return crate::sanitize::open_file_validated(&dir.join("manifest.json"));
    }
    let file = lock_file(dir)?;
    file.try_lock_shared()
        .context("generation is being retired")?;
    ensure!(dir.is_dir(), "generation retired before open");
    Ok(file)
}

const STAGING_MARKER: &str = ".aicx-candidate";

pub(crate) struct Candidate {
    dir: PathBuf,
    lease: Option<File>,
    remove_on_drop: bool,
}

impl Candidate {
    pub(super) fn create(dir: &Path, projection: &str) -> Result<Self> {
        check_path(dir)?;
        let parent = dir.parent().context("missing generations directory")?;
        check_path(parent)?;
        fs::create_dir_all(parent)?;
        fs::create_dir(dir)?;
        #[cfg(not(unix))]
        {
            let path = crate::sanitize::validate_write_path(&dir.join(".lease"))?;
            crate::legacy_archive::atomic_write::atomic_write_private(&path, b"")?;
        }
        let candidate = Self {
            dir: dir.into(),
            lease: Some(pin(dir)?),
            remove_on_drop: true,
        };
        let marker = crate::sanitize::validate_write_path(&dir.join(STAGING_MARKER))?;
        crate::legacy_archive::atomic_write::atomic_write_private(&marker, projection.as_bytes())?;
        Ok(candidate)
    }
}

impl std::ops::Deref for Candidate {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.dir
    }
}

pub(super) fn projection_digest(chunks: &[aicx_retrieve::ChunkRef]) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    serde_json::to_writer(&mut hash, chunks)?;
    Ok(hash.finalize().to_hex().to_string())
}

pub(super) fn mark_published(dir: &Path) -> Result<()> {
    check_path(dir)?;
    let marker = dir.join(STAGING_MARKER);
    match marker.symlink_metadata() {
        Ok(meta) if meta.is_file() => {
            fs::remove_file(marker)?;
            #[cfg(unix)]
            crate::sanitize::open_file_validated(dir)?.sync_all()?;
        }
        Ok(_) => anyhow::bail!("invalid generation staging marker"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn is_staging(dir: &Path) -> bool {
    dir.join(STAGING_MARKER)
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file())
}

pub(crate) fn has_staged_generations(root: &Path) -> bool {
    let dir = root.join(HYBRID_GENERATIONS_DIR_NAME);
    !dir.is_symlink()
        && fs::read_dir(dir).is_ok_and(|mut entries| {
            entries.any(|entry| {
                entry.is_ok_and(|entry| {
                    entry.file_type().is_ok_and(|ty| ty.is_dir()) && is_staging(&entry.path())
                })
            })
        })
}

/// Discover a complete staging generation without repairing or removing anything.
pub(super) fn find_candidate(
    root: &Path,
    projection: &str,
    matches: impl Fn(&aicx_retrieve::Manifest) -> bool,
) -> Result<bool> {
    for dir in staging_dirs(root)? {
        let Ok(lock) = lock_file(&dir) else {
            continue;
        };
        if lock.try_lock().is_err() {
            continue;
        }
        drop(lock);
        let _lease = match pin(&dir) {
            Ok(lease) => lease,
            Err(_) => continue,
        };
        if verified_candidate(&dir, projection, &matches).is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn staging_dirs(root: &Path) -> Result<Vec<PathBuf>> {
    let parent = root.join(HYBRID_GENERATIONS_DIR_NAME);
    check_path(&parent)?;
    if !parent.try_exists()? {
        return Ok(Vec::new());
    }
    let current = super::current_target(root)?;
    let mut dirs = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let dir = entry.path();
        if current.as_ref() != Some(&dir)
            && entry.file_type()?.is_dir()
            && entry.file_name().to_str().is_some_and(generated)
            && is_staging(&dir)
        {
            dirs.push(dir);
        }
    }
    dirs.sort_unstable();
    Ok(dirs)
}

fn verified_candidate(
    dir: &Path,
    projection: &str,
    matches: &impl Fn(&aicx_retrieve::Manifest) -> bool,
) -> Option<aicx_retrieve::Manifest> {
    let marker = dir.join(STAGING_MARKER);
    if !fs::symlink_metadata(&marker).is_ok_and(|meta| meta.len() == 64)
        || !crate::sanitize::read_to_string_validated(&marker)
            .is_ok_and(|value| value == projection)
    {
        return None;
    }
    inspect(dir, false).ok()?;
    let path = dir.join("manifest.json");
    // A paused candidate cannot complete an embedding request, even if it
    // happened to contain a vector for every passage in that snapshot.
    if crate::source_index::read_embedding_pause(&path)
        .ok()?
        .is_some()
    {
        return None;
    }
    let manifest = aicx_retrieve::Manifest::read_from_path(&path).ok()?;
    matches(&manifest).then_some(())?;
    usable_generation(dir).ok()
}

/// Scan only writer-owned staging directories. A former CURRENT loses its
/// staging marker before it can become eligible for removal here.
pub(super) fn resume_candidate(
    root: &Path,
    projection: Option<&str>,
    matches: impl Fn(&aicx_retrieve::Manifest) -> bool,
) -> Result<Option<(Candidate, aicx_retrieve::Manifest)>> {
    let mut recovered = None;
    for dir in staging_dirs(root)? {
        let lock = lock_file(&dir)?;
        if let Err(error) = lock.try_lock() {
            eprintln!(
                "aicx: abandoned generation kept {}: {error:#}",
                dir.display()
            );
            continue;
        }
        // The publication lock excludes other recovery attempts; Tantivy
        // needs a shared generation lease while verifying the artifacts.
        drop(lock);
        let manifest = projection
            .filter(|_| recovered.is_none())
            .and_then(|expected| verified_candidate(&dir, expected, &matches));
        if let Some(manifest) = manifest {
            recovered = Some((
                Candidate {
                    lease: Some(pin(&dir)?),
                    // A verified candidate can be retried if publication refuses it.
                    remove_on_drop: false,
                    dir,
                },
                manifest,
            ));
        } else if let Err(error) = remove(root, &dir, false) {
            if error.is::<UnrecognizedGenerationEntry>() || error.is::<GenerationRemoval>() {
                eprintln!(
                    "aicx: abandoned generation kept {}: {error:#}",
                    dir.display()
                );
            } else {
                return Err(error);
            }
        }
    }
    Ok(recovered)
}

#[derive(Debug)]
struct GenerationRemoval(String);

impl std::fmt::Display for GenerationRemoval {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(out, "could not remove generation: {}", self.0)
    }
}

impl std::error::Error for GenerationRemoval {}

impl Drop for Candidate {
    fn drop(&mut self) {
        self.lease.take();
        // A pointer rename may succeed even if the following directory sync failed.
        if self.remove_on_drop
            && let Some(root) = self.dir.parent().and_then(Path::parent)
            && let Err(error) = remove(root, &self.dir, true)
        {
            eprintln!("aicx: generation kept {}: {error:#}", self.dir.display());
        }
    }
}

fn generated(name: &str) -> bool {
    let Some((date, salt)) = name.strip_prefix("g-").and_then(|s| s.rsplit_once('-')) else {
        return false;
    };
    salt.len() == 8
        && salt.bytes().all(|b| b.is_ascii_hexdigit())
        && date.len() == 20
        && chrono::NaiveDateTime::parse_from_str(date, "%Y-%m-%dT%H-%M-%SZ").is_ok()
}

// atomic_write_private creates .<target>.tmp.<pid>.<nanos>.<counter>.
// Restrict the target as well as the suffix to files owned by this layout.
fn atomic_temporary(name: &str) -> bool {
    let Some((target, suffix)) = name.split_once(".tmp.") else {
        return false;
    };
    if !matches!(
        target,
        "..lease"
            | "..aicx-candidate"
            | ".manifest.json"
            | ".source-coverage.v1.json"
            | ".dense.exact_mmap_v1.bin"
    ) {
        return false;
    }
    let mut fields = suffix.split('.');
    (0..3).all(|_| {
        fields
            .next()
            .is_some_and(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
    }) && fields.next().is_none()
}

#[derive(Debug)]
struct UnrecognizedGenerationEntry(String);

impl std::fmt::Display for UnrecognizedGenerationEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unrecognized generation entry {}", self.0)
    }
}

impl std::error::Error for UnrecognizedGenerationEntry {}

fn inspect(dir: &Path, lexical: bool) -> Result<u64> {
    let mut bytes = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|name| UnrecognizedGenerationEntry(format!("{name:?}")))?;
        if kind.is_file() && (name == ".DS_Store" || name.starts_with("._")) {
            continue;
        }
        if !lexical
            && kind.is_dir()
            && matches!(
                name.as_str(),
                "tantivy_lex" | "tantivy_lex.building" | "tantivy_lex.old"
            )
        {
            bytes = bytes.saturating_add(inspect(&entry.path(), true)?);
            continue;
        }
        let known = if lexical {
            matches!(
                name.as_str(),
                "meta.json" | ".managed.json" | ".tantivy-meta.lock" | ".tantivy-writer.lock"
            ) || name.strip_prefix(".tmp").is_some_and(|suffix| {
                // Tantivy uses tempfile::Builder defaults for atomic writes.
                suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            }) || name.split_once('.').is_some_and(|(id, ext)| {
                id.len() == 32
                    && id.bytes().all(|b| b.is_ascii_hexdigit())
                    && matches!(
                        ext,
                        "idx" | "pos" | "term" | "store" | "fast" | "fieldnorm" | "del"
                    )
            })
        } else {
            matches!(
                name.as_str(),
                "manifest.json"
                    | "manifest.json.tmp"
                    | "source-coverage.v1.json"
                    | "source-coverage.v1.md.tmp"
                    | ".lease"
                    | STAGING_MARKER
                    | aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME
            ) || name.strip_suffix(".tmp") == Some(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME)
                || atomic_temporary(&name)
        };
        if !kind.is_file() || !known {
            return Err(UnrecognizedGenerationEntry(name.escape_debug().to_string()).into());
        }
        bytes = bytes.saturating_add(entry.metadata()?.len());
    }
    Ok(bytes)
}

fn remove(root: &Path, dir: &Path, own_candidate: bool) -> Result<u64> {
    check_path(dir)?;
    ensure!(
        dir.parent() == Some(root.join(HYBRID_GENERATIONS_DIR_NAME).as_path())
            && dir
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(generated),
        "unexpected generation name"
    );
    let pointer = root.join("CURRENT");
    let current = || -> Result<bool> {
        if own_candidate {
            // A failed writer owns this directory. A missing or unreadable
            // target elsewhere must not strand the failed staging files.
            return match pointer.symlink_metadata() {
                Ok(metadata) if metadata.is_file() && metadata.len() <= 129 => {
                    let name = crate::sanitize::read_to_string_validated(&pointer)?;
                    Ok(dir.file_name().and_then(|n| n.to_str()) == Some(name.trim()))
                }
                Ok(_) => Ok(false),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
                Err(error) => Err(error.into()),
            };
        }
        ensure!(!pointer.is_symlink(), "unsafe CURRENT");
        if !pointer.try_exists()? {
            return Ok(false);
        }
        let active = resolve_hybrid_generation_dir(root);
        ensure!(
            active != root && !active.is_symlink() && active.join("manifest.json").is_file(),
            "damaged CURRENT"
        );
        Ok(active == dir)
    };
    if current()? {
        return Ok(0);
    }
    let file = lock_file(dir)?;
    file.try_lock()
        .map_err(|error| GenerationRemoval(error.to_string()))?;
    check_path(dir)?;
    let validated = crate::sanitize::validate_dir_path(dir)?;
    let parent = root.join(HYBRID_GENERATIONS_DIR_NAME);
    check_path(&parent)?;
    ensure!(
        validated.parent() == Some(parent.canonicalize()?.as_path()),
        "generation escaped store"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let now = fs::symlink_metadata(&validated)?;
        let locked = file.metadata()?;
        ensure!(
            now.dev() == locked.dev() && now.ino() == locked.ino(),
            "generation changed during lock acquisition"
        );
    }
    let size = inspect(&validated, false)?;
    if current()? {
        return Ok(0);
    }
    // A closing Tantivy worker can finish its lock cleanup during traversal.
    for attempt in 0..4 {
        match fs::remove_dir_all(&validated) {
            Ok(()) => return Ok(size),
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty && attempt < 3 => {
                std::thread::sleep(std::time::Duration::from_millis(25 << attempt));
                inspect(dir, false)?;
                ensure!(!current()?, "generation became CURRENT");
            }
            Err(e) => return Err(GenerationRemoval(e.to_string()).into()),
        }
    }
    unreachable!()
}

/// Tantivy may panic while decoding corrupt postings. The default hook runs
/// before catch_unwind, so delegate to the host hook except inside this
/// thread's guarded read. Never swap hooks around concurrent queries.
pub(crate) fn decode_lexical<T>(read: impl FnOnce() -> T) -> std::thread::Result<T> {
    thread_local! {
        static DECODING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if !DECODING.try_with(std::cell::Cell::get).unwrap_or(false) {
                previous(info);
            }
        }));
    });
    let was_decoding = DECODING.replace(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read));
    DECODING.set(was_decoding);
    result
}

// A manifest can outlive a damaged segment. Check the same reader and
// committed count for CURRENT and every potential recovery copy.
pub(crate) fn usable_generation(dir: &Path) -> Result<aicx_retrieve::Manifest> {
    use aicx_retrieve::{LexicalIndex, Manifest, TantivyAdapter};
    let start = std::time::Instant::now();
    // Tantivy can panic on malformed postings or compressed blocks.
    decode_lexical(|| -> Result<_> {
        let manifest = Manifest::read_from_path(&dir.join("manifest.json"))?;
        manifest.validate_against(&manifest)?;
        let reader = TantivyAdapter::open_existing(dir.to_owned())?;
        ensure!(
            reader.doc_count() == manifest.lexical_doc_count,
            "generation document count mismatch"
        );
        ensure!(
            reader.commit_id().0 == manifest.lexical_commit_id,
            "generation commit mismatch"
        );
        reader.verify_searchable()?;
        if manifest.dense_count > 0 {
            manifest.open_dense_payload(dir)?;
        }
        tracing::debug!(
            docs = reader.doc_count(),
            elapsed_us = start.elapsed().as_micros(),
            "validated recovery generation"
        );
        Ok(manifest)
    })
    .map_err(|_| anyhow::anyhow!("could not decode lexical generation"))?
}

#[derive(Default)]
pub(crate) struct CleanupReport {
    pub freed_bytes: u64,
    pub damaged_current: bool,
    pub retained_vectors: bool,
}

impl CleanupReport {
    pub fn require_searchable(&self) -> Result<()> {
        ensure!(
            !self.damaged_current,
            "damaged CURRENT, other generations retained for recovery. Run `aicx index --full-rescan` to repair text or `aicx index --semantic --full-rescan` to rebuild vectors"
        );
        Ok(())
    }
}

pub(crate) fn prune(root: &Path) -> Result<CleanupReport> {
    let dirs = root.join(HYBRID_GENERATIONS_DIR_NAME);
    check_path(&dirs)?;
    if !dirs.try_exists()? {
        return Ok(CleanupReport::default());
    }
    let current = super::pin_current(root)?;
    if &*current != root {
        mark_published(&current)?;
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(&dirs)? {
        match entry {
            Ok(entry) if entry.file_name().to_string_lossy().starts_with('.') => {}
            Ok(entry) if entry.path() != *current => {
                if entry.file_name().to_str().is_some_and(generated) {
                    // The source writer will resume or reclaim staging after
                    // it identifies the desired source and embedder contract.
                    if !is_staging(&entry.path()) {
                        entries.push(entry.path());
                    }
                } else {
                    eprintln!(
                        "aicx: unrecognized generation kept {}",
                        entry.path().display()
                    );
                }
            }
            Ok(_) => {}
            Err(error) => eprintln!("aicx: cannot inspect generation entry: {error}"),
        }
    }
    if entries.is_empty() {
        return Ok(CleanupReport::default());
    }
    // Layout errors are advisory. A foreign file must never authorize
    // deletion, nor does it mean the search index itself is damaged.
    let live = if &*current == root {
        None
    } else {
        inspect(&current, false)?;
        usable_generation(&current)
            .map_err(|error| {
                eprintln!("aicx: CURRENT failed recovery validation: {error:#}");
            })
            .ok()
    };
    let mut reserve = None;
    let mut dense_reserve = None;
    let mut protected = std::collections::BTreeSet::new();
    if live
        .as_ref()
        .is_none_or(|manifest| manifest.dense_count == 0)
    {
        for dir in &entries {
            // Never elect a live writer. Under the publication lock we can
            // release this probe before the reader takes its own shared lease.
            let probe = || -> Result<bool> {
                let lock = lock_file(dir)?;
                lock.try_lock().context("generation busy")?;
                // An interrupted write may have only a manifest or only
                // segments. Neither is a possible recovery copy. Do not follow
                // links while distinguishing absence from an inspection error.
                for name in ["manifest.json", aicx_retrieve::TANTIVY_INDEX_DIR] {
                    match dir.join(name).symlink_metadata() {
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                        Err(e) => return Err(e.into()),
                    }
                }
                // A proven lexical CURRENT only needs a dense reserve.
                // Avoid checksumming another entire lexical-only generation.
                if live.is_some() {
                    match dir
                        .join(aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME)
                        .symlink_metadata()
                    {
                        Ok(_) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                        Err(e) => return Err(e.into()),
                    }
                }
                Ok(true)
            };
            match probe() {
                Ok(false) => continue,
                Err(error) => {
                    eprintln!("aicx: generation kept {}: {error:#}", dir.display());
                    protected.insert(dir.clone());
                    continue;
                }
                Ok(true) => {}
            }
            let published = match inspect(dir, false).and_then(|_| usable_generation(dir)) {
                Ok(manifest) => manifest,
                Err(error) => {
                    // A broken manifest or index cannot serve as a reserve.
                    // Retire it only with healthy CURRENT and a fresh layout
                    // and lease check in remove. Otherwise retry after publish.
                    eprintln!("aicx: unusable generation {}: {error:#}", dir.display());
                    if live.is_none() {
                        protected.insert(dir.clone());
                    }
                    continue;
                }
            };
            let candidate = (published.build_completed_at, dir.clone());
            if published.dense_count > 0 {
                dense_reserve = dense_reserve.max(Some(candidate.clone()));
            }
            if live.is_none() {
                reserve = reserve.max(Some(candidate));
            }
        }
    }
    let mut freed = 0u64;
    for dir in entries {
        if protected.contains(&dir) {
            continue;
        }
        if reserve.as_ref().is_some_and(|(_, saved)| saved == &dir)
            || dense_reserve
                .as_ref()
                .is_some_and(|(_, saved)| saved == &dir)
        {
            eprintln!("aicx: keeping recovery generation {}", dir.display());
            continue;
        }
        match remove(root, &dir, false) {
            Ok(bytes) => freed = freed.saturating_add(bytes),
            Err(error) => eprintln!("aicx: generation kept {}: {error:#}", dir.display()),
        }
    }
    Ok(CleanupReport {
        freed_bytes: freed,
        retained_vectors: dense_reserve.is_some(),
        damaged_current: &*current != root
            && live.is_none()
            && (reserve.is_some() || !protected.is_empty()),
    })
}

pub(crate) fn report_cleanup(result: Result<CleanupReport>) -> CleanupReport {
    result.unwrap_or_else(|error| {
        eprintln!("aicx: generation cleanup skipped: {error:#}");
        CleanupReport::default()
    })
}

/// Keep headroom for filesystem metadata, delayed allocation, and other writers.
const INDEX_RESERVE: u64 = 1024 * 1024 * 1024;
const WRITE_HEADROOM: u64 = 2 * 1024 * 1024;

pub(crate) fn disk_stats(path: &Path) -> std::io::Result<(PathBuf, fs4::FsStats)> {
    let mut volume = None;
    for ancestor in path.ancestors() {
        match fs::metadata(ancestor) {
            Ok(metadata) if metadata.is_dir() => {
                volume = Some(ancestor);
                break;
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(std::io::Error::other(format!(
                    "cannot locate index volume for {}: {error}",
                    path.display()
                )));
            }
        }
    }
    let volume = volume.ok_or_else(|| {
        std::io::Error::other(format!("cannot locate index volume for {}", path.display()))
    })?;
    let stats = fs4::statvfs(volume).map_err(|error| {
        std::io::Error::other(format!(
            "cannot measure available disk space on the volume containing {}: {error}",
            volume.display()
        ))
    })?;
    Ok((volume.to_path_buf(), stats))
}

/// Keep an exceptionally large new or grown source from triggering a
/// runaway read. Ordinary runs use the projected output to plan writes.
pub(crate) fn require_source_capacity(path: &Path, source_growth: u64) -> std::io::Result<()> {
    if source_growth == 0 {
        return Ok(());
    }
    let (volume, stats) = disk_stats(path)?;
    if source_growth > stats.total_space() {
        return Err(std::io::Error::other(format!(
            "insufficient disk space to start reading sources: one source grew by {source_growth} bytes, above the {}-byte capacity of the volume containing {}. The build needs at least the {INDEX_RESERVE}-byte reserve plus space for extracts, the generation and any new checkpoints. Check the source size before retrying.",
            stats.total_space(),
            volume.display()
        )));
    }
    Ok(())
}

pub(crate) fn require_space(path: &Path, growth: u64) -> std::io::Result<()> {
    require_space_with_plan(path, growth, None)
}

/// Leave room for filesystem allocation beyond the immediate write and
/// for bounded buffered writes already in flight if available space drops.
pub(crate) fn require_write_space(path: &Path, growth: u64) -> std::io::Result<()> {
    require_space(path, growth.saturating_add(WRITE_HEADROOM))
}

pub(crate) fn require_index_plan(
    path: &Path,
    generation: u64,
    checkpoint: u64,
    rows: usize,
    source_output: u64,
) -> std::io::Result<()> {
    // A resumed candidate has no segment writes left, but its final
    // receipt and pointer writes still need room above the reserve.
    let write_headroom = WRITE_HEADROOM.saturating_sub(generation);
    require_space_with_plan(
        path,
        index_plan_growth(generation, checkpoint, source_output),
        Some(&format!(
            "generation {generation} bytes, checkpoint {checkpoint} bytes for {rows} missing or retained vectors, extracts and source metadata {source_output} bytes, extra write headroom {write_headroom} bytes, "
        )),
    )
}

fn index_plan_growth(generation: u64, checkpoint: u64, source_output: u64) -> u64 {
    generation
        .max(WRITE_HEADROOM)
        .saturating_add(checkpoint)
        .saturating_add(source_output)
}

pub(crate) fn index_plan_space(
    path: &Path,
    generation: u64,
    checkpoint: u64,
    source_output: u64,
) -> std::io::Result<(u64, u64)> {
    let (_, stats) = disk_stats(path)?;
    Ok((
        required_bytes(index_plan_growth(generation, checkpoint, source_output)),
        stats.available_space(),
    ))
}

fn required_bytes(growth: u64) -> u64 {
    growth.saturating_add(INDEX_RESERVE)
}

fn require_space_with_plan(path: &Path, growth: u64, plan: Option<&str>) -> std::io::Result<()> {
    let (volume, stats) = disk_stats(path)?;
    let available = stats.available_space();
    let needed = required_bytes(growth);
    if available < needed {
        let detail = plan.unwrap_or_default();
        let shortfall = needed - available;
        return Err(std::io::Error::other(format!(
            "insufficient disk space for index: need {needed} bytes ({detail}{INDEX_RESERVE}-byte reserve), available {available} bytes on the volume containing {}; free at least {shortfall} bytes and retry",
            volume.display()
        )));
    }
    Ok(())
}

/// Keep the reserve available before scheduled catalog writes. The growth
/// of the refreshed catalog and index cannot be known at this point.
pub(crate) fn require_scheduled_reserve(root: &Path) -> std::io::Result<()> {
    let (volume, stats) = disk_stats(root)?;
    let available = stats.available_space();
    if available < INDEX_RESERVE {
        let shortfall = INDEX_RESERVE - available;
        return Err(std::io::Error::other(format!(
            "insufficient disk space for scheduled maintenance: need {INDEX_RESERVE} bytes for the reserve alone plus space for any new catalog, extracts, generation and checkpoint files, available {available} bytes on the volume containing {}; free at least {shortfall} bytes before maintenance can calculate the full plan",
            volume.display()
        )));
    }
    Ok(())
}

pub(crate) fn lexical_build_bytes(
    root: &Path,
    chunks: &[aicx_retrieve::ChunkRef],
    reused: Option<&std::collections::BTreeSet<String>>,
) -> Result<u64> {
    use aicx_retrieve::{TANTIVY_INDEX_DIR, TantivyAdapter};

    let baseline = reused
        .filter(|ids| !ids.is_empty())
        .and_then(|_| super::pin_current(root).ok())
        .and_then(|current| {
            let dir = current.join(TANTIVY_INDEX_DIR);
            check_path(&dir).ok()?;
            inspect(&dir, true).ok()?;
            let (_, stats) = disk_stats(&dir).ok()?;
            let block = stats.allocation_granularity().max(1);
            let mut bytes = 0u64;
            for entry in fs::read_dir(dir).ok()? {
                let metadata = entry.ok()?.metadata().ok()?;
                let rounded = metadata.len().div_ceil(block).saturating_mul(block);
                #[cfg(unix)]
                let rounded = {
                    use std::os::unix::fs::MetadataExt;
                    rounded.max(metadata.blocks().saturating_mul(512))
                };
                bytes = bytes.saturating_add(rounded.saturating_add(block));
            }
            Some(bytes)
        });
    let new =
        TantivyAdapter::estimate_new_text(chunks.iter().filter(|chunk| {
            baseline.is_none() || !reused.is_some_and(|ids| ids.contains(&chunk.id))
        }))?;
    // CURRENT prices unchanged documents at their committed size. While
    // rebuilding, unmerged segments can repeat dictionaries and store blocks
    // that CURRENT already compacted. Budget one committed-size copy for the
    // merge output and two for the unmerged segments and their temporary files.
    // Fresh documents already include the analyzer fields and novel terms.
    Ok((4 * 1024 * 1024u64)
        .saturating_add(baseline.unwrap_or(0).saturating_mul(3))
        .saturating_add(new)
        .saturating_add(new / 4))
}
