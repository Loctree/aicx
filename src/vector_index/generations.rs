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
            ) || name.split_once('.').is_some_and(|(id, ext)| {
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
                    | "source-coverage.v1.json"
                    | ".lease"
                    | aicx_retrieve::MMAP_DENSE_PAYLOAD_FILE_NAME
            )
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

pub(crate) fn prune(root: &Path) -> Result<u64> {
    let dirs = root.join(HYBRID_GENERATIONS_DIR_NAME);
    check_path(&dirs)?;
    if !dirs.try_exists()? {
        return Ok(0);
    }
    let entries = fs::read_dir(&dirs)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<Vec<_>>>()?;
    let current = super::pin_current(root)?;
    let missing = &*current == root;
    // A readable manifest alone cannot retire the last usable vector copy.
    // Always validate the payload binding before trusting its replacement.
    let need_dense = missing
        || (entries.iter().any(|dir| dir != &*current) && !super::generation_has_dense(&current));
    let mut reserve = None;
    let mut dense_reserve = None;
    let mut protected = std::collections::BTreeSet::new();
    if need_dense {
        for dir in &entries {
            if dir == &*current
                || dir.is_symlink()
                || !dir.is_dir()
                || !dir
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(generated)
            {
                continue;
            }
            let manifest = dir.join("manifest.json");
            if !manifest.try_exists()? || manifest.is_symlink() {
                continue;
            }
            // Never elect a build in progress as the sole recovery copy.
            let lock = lock_file(dir)?;
            if lock.try_lock().is_err() {
                eprintln!("aicx: keeping busy generation {}", dir.display());
                protected.insert(dir.clone());
                continue;
            }
            if let Err(error) = inspect(dir, false) {
                eprintln!("aicx: generation kept {}: {error:#}", dir.display());
                protected.insert(dir.clone());
                continue;
            }
            let published = aicx_retrieve::Manifest::read_from_path(&manifest)?;
            published.validate_against(&published)?;
            let candidate = (published.build_completed_at, dir.clone());
            if published.dense_count > 0 {
                if published.open_dense_payload(dir).is_err() {
                    continue;
                }
                dense_reserve = dense_reserve.max(Some(candidate.clone()));
            }
            if missing && dir.join("tantivy_lex/meta.json").try_exists()? {
                // Pruning runs under the publication lock. Release our probe
                // lock before the adapter takes its own read lease.
                drop(lock);
                use aicx_retrieve::LexicalIndex;
                let reader = aicx_retrieve::TantivyAdapter::open_existing(dir.clone())?;
                anyhow::ensure!(
                    reader.doc_count() == published.lexical_doc_count,
                    "recovery generation document count mismatch"
                );
                reserve = reserve.max(Some(candidate));
            }
        }
    }
    let mut freed = 0u64;
    for dir in entries {
        if protected.contains(&dir) {
            continue;
        }
        if reserve.as_ref().is_some_and(|(_, saved)| saved == &dir) {
            eprintln!(
                "aicx: CURRENT missing, keeping recovery generation {}",
                dir.display()
            );
            continue;
        }
        if dense_reserve
            .as_ref()
            .is_some_and(|(_, saved)| saved == &dir)
        {
            eprintln!(
                "aicx: keeping last usable dense generation {}",
                dir.display()
            );
            continue;
        }
        match remove(root, &dir) {
            Ok(bytes) => freed = freed.saturating_add(bytes),
            Err(error) => eprintln!("aicx: generation kept {}: {error:#}", dir.display()),
        }
    }
    Ok(freed)
}

pub(crate) fn report_cleanup(result: Result<u64>) -> u64 {
    result.unwrap_or_else(|error| {
        eprintln!("aicx: generation cleanup skipped: {error:#}");
        0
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
