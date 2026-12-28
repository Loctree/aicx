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

pub(super) struct Candidate {
    dir: PathBuf,
    lease: Option<File>,
}

impl Candidate {
    pub(super) fn create(dir: &Path) -> Result<Self> {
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
        Ok(Self {
            dir: dir.into(),
            lease: Some(pin(dir)?),
        })
    }
}

impl Drop for Candidate {
    fn drop(&mut self) {
        self.lease.take();
        // A pointer rename may succeed even if the following directory sync failed.
        if let Some(root) = self.dir.parent().and_then(Path::parent)
            && let Err(error) = remove(root, &self.dir)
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
        "..lease" | ".manifest.json" | ".source-coverage.v1.json" | ".dense.exact_mmap_v1.bin"
    ) && !target.strip_prefix('.').is_some_and(|name| {
        use crate::utterance_register::{FILE, RETIRED_FILE};
        matches!(name, FILE | RETIRED_FILE)
    }) {
        return false;
    }
    let mut fields = suffix.split('.');
    (0..3).all(|_| {
        fields
            .next()
            .is_some_and(|field| !field.is_empty() && field.bytes().all(|b| b.is_ascii_digit()))
    }) && fields.next().is_none()
}

fn inspect(dir: &Path, lexical: bool) -> Result<u64> {
    let mut bytes = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("unknown filename"))?;
        if !lexical
            && kind.is_dir()
            && matches!(name.as_str(), "tantivy_lex" | "tantivy_lex.building")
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
                    | crate::utterance_register::FILE
                    | crate::utterance_register::RETIRED_FILE
                    | crate::utterance_register::VECTORS_FILE
                    | ".lease"
                    | aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME
            ) || matches!(
                name.strip_suffix(".tmp"),
                Some(
                    aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME
                        | crate::utterance_register::VECTORS_FILE
                )
            ) || atomic_temporary(&name)
        };
        ensure!(
            kind.is_file() && (known || name == ".DS_Store"),
            "unrecognized generation entry {name}"
        );
        bytes = bytes.saturating_add(entry.metadata()?.len());
    }
    Ok(bytes)
}

fn remove(root: &Path, dir: &Path) -> Result<u64> {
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
    file.try_lock().context("generation busy")?;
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
            Err(e) => return Err(e.into()),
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
    let mut entries = Vec::new();
    for entry in fs::read_dir(&dirs)? {
        match entry {
            Ok(entry) if entry.path() != *current => {
                if entry.file_name().to_str().is_some_and(generated) {
                    entries.push(entry.path());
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
        match remove(root, &dir) {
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

// 40,000 synthetic Codex sessions: 16,120,717 lexical generation bytes
// from 129,388,890 source bytes (12.46%). This is a planning estimate,
// not a bound on compression or the cost of a new embedding model.
const SOURCE_RATIO_DENOMINATOR: u64 = 8;

fn estimate_space(root: &Path, source_bytes: u64, growth: u64) -> Result<(u64, u64)> {
    let current = super::pin_current(root)?;
    let expected = if &*current != root {
        inspect(&current, false)?.saturating_add(growth / SOURCE_RATIO_DENOMINATOR)
    } else {
        source_bytes / SOURCE_RATIO_DENOMINATOR
    };
    let volume = root
        .ancestors()
        .find(|p| p.is_dir())
        .context("cannot locate index volume")?;
    let available = fs4::available_space(volume)?;
    Ok((expected, available))
}

pub(crate) fn check_space(root: &Path, source_bytes: u64, growth: u64) -> Result<()> {
    let (expected, available) = match estimate_space(root, source_bytes, growth) {
        Ok(values) => values,
        Err(error) => {
            eprintln!("aicx: index size estimate unavailable: {error:#}");
            return Ok(());
        }
    };
    // Give uncertain projections a factor of two before refusing.
    if available < expected {
        eprintln!(
            "aicx: low space, estimated {expected} bytes (source growth ratio 1/8), available {available}"
        );
    }
    ensure!(
        available > 0 && available >= expected / 2,
        "insufficient disk space for index: estimated {expected} bytes, available {available} bytes on {}",
        root.display()
    );
    Ok(())
}
