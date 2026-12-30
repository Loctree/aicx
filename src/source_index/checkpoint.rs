//! Durable vectors awaiting publication, keyed by input identity and content.

#![cfg_attr(
    not(any(feature = "native-embedder", feature = "cloud-embedder")),
    allow(dead_code)
)]

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

mod segments;
pub(super) use segments::ROWS_PER_FLUSH as CHECKPOINT_BATCH_ROWS;
use segments::Segments;

pub const SOURCE_DENSE_CHECKPOINT_SCHEMA: &str = "aicx.source_dense_checkpoint.v2";
pub const SOURCE_DENSE_CHECKPOINT_DIR: &str = "dense-checkpoints";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceDenseCheckpointHeader {
    pub schema: String,
    pub input_contract: String,
    pub embedder_model: String,
    pub embedder_url_hash: String,
    pub dimension: usize,
    pub distance: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SourceDenseCheckpointRow {
    pub chunk_id: String,
    pub content_hash_blake3: String,
    pub embedding: Vec<f32>,
    pub checksum_blake3: String,
}

pub fn source_chunk_content_hash(chunk: &aicx_retrieve::ChunkRef) -> String {
    blake3::hash(chunk.text.as_bytes()).to_hex().to_string()
}

/// Corpus membership is deliberately absent. The model and the complete input
/// contract identify which legacy rows this writer can safely reuse.
pub fn source_dense_checkpoint_path(
    hybrid_root: &Path,
    input_contract: &str,
    fingerprint: &aicx_retrieve::EmbedderFingerprint,
) -> PathBuf {
    let header = cache_header(input_contract, fingerprint);
    hybrid_root
        .join(SOURCE_DENSE_CHECKPOINT_DIR)
        .join(format!("{}.ndjson", namespace(&header)))
}

fn namespace(header: &SourceDenseCheckpointHeader) -> blake3::Hash {
    let identity = serde_json::to_vec(header).expect("serialize cache identity");
    blake3::hash(&identity)
}

pub(super) fn cache_header(
    contract: &str,
    fp: &aicx_retrieve::EmbedderFingerprint,
) -> SourceDenseCheckpointHeader {
    SourceDenseCheckpointHeader {
        schema: SOURCE_DENSE_CHECKPOINT_SCHEMA.into(),
        input_contract: contract.into(),
        embedder_model: fp.model.clone(),
        embedder_url_hash: fp.url_hash.clone(),
        dimension: fp.dim,
        distance: fp.distance.clone(),
    }
}

impl SourceDenseCheckpointRow {
    fn valid(&self, dimension: usize) -> bool {
        if !valid_vector(&self.embedding, dimension) {
            return false;
        }
        let mut hash = blake3::Hasher::new();
        hash.update(self.chunk_id.as_bytes());
        hash.update(&[0]);
        hash.update(self.content_hash_blake3.as_bytes());
        hash.update(&[0]);
        for component in &self.embedding {
            hash.update(&component.to_le_bytes());
        }
        hash.finalize().to_hex().as_str() == self.checksum_blake3
    }

    fn key(&self) -> CheckpointKey {
        CheckpointKey::new(&self.chunk_id, &self.content_hash_blake3)
    }
}

pub(super) fn valid_vector(vector: &[f32], dimension: usize) -> bool {
    vector.len() == dimension
        && vector.iter().all(|value| value.is_finite())
        && vector.iter().any(|value| *value != 0.0)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct CheckpointKey(blake3::Hash);

impl CheckpointKey {
    pub(super) fn new(id: &str, content_hash: &str) -> Self {
        let mut hash = blake3::Hasher::new();
        hash.update(&(id.len() as u64).to_le_bytes());
        hash.update(id.as_bytes());
        hash.update(content_hash.as_bytes());
        Self(hash.finalize())
    }
}

const MAGIC: &[u8; 8] = b"AICXVEC1";
const CHECKSUM_BYTES: usize = 32;
const OVERHEAD: usize = MAGIC.len() + CHECKSUM_BYTES;

/// A pre-existing binary namespace has no reversible identity. New writers
/// leave a header in the namespace so a future mismatch can name its fields.
pub(super) enum StoredIdentity {
    Known(SourceDenseCheckpointHeader),
    Opaque,
}

/// Identities that would be left behind. Vectors of the expected identity
/// make older checkpoints beside them irrelevant.
pub(super) fn other_identities(
    root: &Path,
    expected: &SourceDenseCheckpointHeader,
) -> Result<Vec<StoredIdentity>> {
    let parent = root.join(SOURCE_DENSE_CHECKPOINT_DIR);
    anyhow::ensure!(!parent.is_symlink(), "invalid checkpoint directory");
    if !parent.try_exists()? {
        return Ok(Vec::new());
    }
    let expected = namespace(expected).to_hex();
    let mut identities = Vec::new();
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if !is_hex(stem, 64) {
            continue;
        }
        let ours = stem == expected.as_str();
        let kind = entry.file_type()?;
        let header = match path.extension().and_then(|s| s.to_str()) {
            Some("ndjson") => {
                anyhow::ensure!(
                    kind.is_file(),
                    "invalid checkpoint file: {}",
                    path.display()
                );
                if ours {
                    return Ok(Vec::new());
                }
                let (header, _) = read_legacy_header(&path)?.context("checkpoint disappeared")?;
                Some(header)
            }
            Some("bin-v1" | "bin-v2") => {
                anyhow::ensure!(
                    kind.is_dir(),
                    "invalid checkpoint directory: {}",
                    path.display()
                );
                // An identity alone can be left by an interrupted first append.
                if !fs::read_dir(&path)?.any(|entry| {
                    entry.is_ok_and(|entry| {
                        let path = entry.path();
                        matches!(path.extension().and_then(|s| s.to_str()), Some("seg"))
                            || (path.extension().is_none() && path.is_dir())
                    })
                }) {
                    continue;
                }
                if ours {
                    return Ok(Vec::new());
                }
                let identity = path.join("identity.json");
                open_if_present(&identity)?
                    .map(|file| {
                        serde_json::from_reader(file).with_context(|| {
                            format!("invalid checkpoint identity at {}", identity.display())
                        })
                    })
                    .transpose()?
            }
            _ => continue,
        };
        match header {
            Some(header) if namespace(&header).to_hex().as_str() == stem => {
                identities.push(StoredIdentity::Known(header));
            }
            // A relocated header cannot authenticate its namespace.
            Some(_) => {}
            None => identities.push(StoredIdentity::Opaque),
        }
    }
    Ok(identities)
}

fn read_legacy_header(
    path: &Path,
) -> Result<Option<(SourceDenseCheckpointHeader, BufReader<File>)>> {
    let Some(file) = open_if_present(path)? else {
        return Ok(None);
    };
    let mut reader = BufReader::with_capacity(128 * 1024, file);
    let mut line = Vec::new();
    reader.read_until(b'\n', &mut line)?;
    let header = serde_json::from_slice(&line).with_context(|| {
        format!(
            "invalid legacy semantic checkpoint header at {}; file retained",
            path.display()
        )
    })?;
    anyhow::ensure!(
        line.ends_with(b"\n"),
        "incomplete legacy semantic checkpoint header at {}; file retained",
        path.display()
    );
    Ok(Some((header, reader)))
}

pub(super) struct Checkpoint {
    binary: PathBuf,
    segments: Segments,
    legacy: PathBuf,
    header: SourceDenseCheckpointHeader,
    legacy_offsets: Option<HashMap<CheckpointKey, u64>>,
    legacy_reader: Option<BufReader<File>>,
    legacy_line: Vec<u8>,
    legacy_parents: HashSet<String>,
}

impl Checkpoint {
    pub(super) fn open(legacy: PathBuf, header: &SourceDenseCheckpointHeader) -> Result<Self> {
        Self::open_with_cleanup(legacy, header, true)
    }

    pub(super) fn read_only(legacy: PathBuf, header: &SourceDenseCheckpointHeader) -> Result<Self> {
        Self::open_with_cleanup(legacy, header, false)
    }

    fn open_with_cleanup(
        legacy: PathBuf,
        header: &SourceDenseCheckpointHeader,
        cleanup: bool,
    ) -> Result<Self> {
        let binary = legacy.with_extension("bin-v1");
        anyhow::ensure!(
            !legacy.parent().is_some_and(Path::is_symlink)
                && !binary.is_symlink()
                && !legacy.is_symlink(),
            "invalid checkpoint path"
        );
        let segments = Segments::open(legacy.with_extension("bin-v2"), header.dimension, cleanup)?;
        let mut checkpoint = Self {
            binary,
            segments,
            legacy,
            header: header.clone(),
            legacy_offsets: None,
            legacy_reader: None,
            legacy_line: Vec::new(),
            legacy_parents: HashSet::new(),
        };
        if let Some((observed, reader)) = read_legacy_header(&checkpoint.legacy)? {
            anyhow::ensure!(
                &observed == header,
                "legacy semantic checkpoint identity mismatch at {}; file retained",
                checkpoint.legacy.display()
            );
            checkpoint.legacy_reader = Some(reader);
        }
        Ok(checkpoint)
    }

    pub(super) fn exists(legacy: &Path) -> bool {
        legacy.exists()
            || legacy.with_extension("bin-v1").exists()
            || legacy.with_extension("bin-v2").exists()
    }

    fn row_bytes(&self) -> usize {
        OVERHEAD + self.header.dimension * size_of::<f32>()
    }

    pub(super) fn planned_append_bytes(&self, rows: usize) -> Result<u64> {
        self.segments.planned_append_bytes(rows)
    }

    pub(super) fn has_binary(&self, key: CheckpointKey) -> Result<bool> {
        Ok(self.segments.contains(key) || self.read_binary_v1(key)?.is_some())
    }

    fn row_path(&self, key: CheckpointKey) -> Result<PathBuf> {
        let hex = key.0.to_hex();
        let bucket = self.binary.join(&hex.as_str()[..2]);
        anyhow::ensure!(!bucket.is_symlink(), "invalid checkpoint bucket");
        Ok(bucket.join(format!("{hex}.bin")))
    }

    pub(super) fn has_legacy(&mut self, key: CheckpointKey) -> Result<bool> {
        Ok(self.legacy_offsets()?.contains_key(&key))
    }

    fn legacy_offsets(&mut self) -> Result<&HashMap<CheckpointKey, u64>> {
        if self.legacy_offsets.is_none() {
            let mut offsets = HashMap::new();
            if let Some(reader) = self.legacy_reader.as_mut() {
                let mut offset = reader.stream_position()?;
                loop {
                    self.legacy_line.clear();
                    let size = reader.read_until(b'\n', &mut self.legacy_line)? as u64;
                    if size == 0 || !self.legacy_line.ends_with(b"\n") {
                        // The old file is read-only. Ignore an unfinished suffix.
                        break;
                    }
                    if let Some(row) = decode_legacy_row(&self.legacy_line, self.header.dimension) {
                        if let Some((parent, _)) = row.chunk_id.rsplit_once(":passage:") {
                            self.legacy_parents.insert(parent.to_owned());
                        }
                        offsets.insert(row.key(), offset);
                    }
                    offset += size;
                }
            }
            self.legacy_offsets = Some(offsets);
        }
        Ok(self.legacy_offsets.as_ref().expect("legacy scan finished"))
    }

    pub(super) fn has_legacy_parent(&mut self, parent: &str) -> Result<bool> {
        self.legacy_offsets()?;
        Ok(self.legacy_parents.contains(parent))
    }

    pub(super) fn read_legacy(&mut self, key: CheckpointKey) -> Result<Option<Vec<f32>>> {
        let Some(&offset) = self.legacy_offsets()?.get(&key) else {
            return Ok(None);
        };
        let reader = self.legacy_reader.as_mut().expect("indexed legacy file");
        reader.seek(SeekFrom::Start(offset))?;
        self.legacy_line.clear();
        reader.read_until(b'\n', &mut self.legacy_line)?;
        Ok(decode_legacy_row(&self.legacy_line, self.header.dimension)
            .filter(|row| row.key() == key)
            .map(|row| row.embedding))
    }

    pub(super) fn read_binary(&self, key: CheckpointKey) -> Result<Option<Vec<f32>>> {
        if let Some(vector) = self.segments.read(key)? {
            return Ok(Some(vector));
        }
        self.read_binary_v1(key)
    }

    fn read_binary_v1(&self, key: CheckpointKey) -> Result<Option<Vec<f32>>> {
        let path = self.row_path(key)?;
        let Some(file) = open_if_present(&path)? else {
            return Ok(None);
        };
        let len = file.metadata()?.len();
        if len < self.row_bytes() as u64 {
            // Ignore the short row here. Publication-time retirement handles
            // old files, so inventory can use the same read without writes.
            return Ok(None);
        }
        if len != self.row_bytes() as u64 {
            return Ok(None);
        }
        let mut body = Vec::with_capacity(self.row_bytes());
        file.take(len).read_to_end(&mut body)?;
        if body.len() != self.row_bytes() || !body.starts_with(MAGIC) {
            return Ok(None);
        }
        let (data, checksum) = body.split_at(body.len() - CHECKSUM_BYTES);
        if row_checksum(&self.binary, key, data)?.as_bytes() != checksum {
            return Ok(None);
        }
        let vector: Vec<_> = data[MAGIC.len()..]
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes)
            .collect();
        Ok(valid_vector(&vector, self.header.dimension).then_some(vector))
    }

    pub(super) fn append_batch(
        &mut self,
        rows: impl IntoIterator<Item = (CheckpointKey, Vec<f32>)>,
    ) -> Result<()> {
        self.segments.append(rows, &self.header)
    }

    fn migrate_unpublished_legacy(&mut self, published: &HashSet<CheckpointKey>) -> Result<()> {
        let mut pending = self
            .legacy_offsets()?
            .iter()
            .filter(|(key, _)| !published.contains(key))
            .map(|(&key, &offset)| (offset, key))
            .collect::<Vec<_>>();
        pending.sort_unstable_by_key(|&(offset, _)| offset);
        for group in pending.chunks(64) {
            let mut rows = Vec::new();
            for &(_, key) in group {
                if !self.has_binary(key)? {
                    let vector = self
                        .read_legacy(key)?
                        .context("legacy row changed during migration")?;
                    rows.push((key, vector));
                }
            }
            self.append_batch(rows)?;
        }
        Ok(())
    }

    /// The caller proved admission before providing these keys. A complete
    /// corpus can also retire inputs that are no longer in scope.
    pub(super) fn retire(
        &mut self,
        published: &HashSet<CheckpointKey>,
        complete: bool,
    ) -> Result<()> {
        let legacy_present = self.legacy_reader.is_some();
        // While migration is unfinished, preserve binary copies of rows
        // that are absent from this publication, including earlier batches
        // of a migration that ran out of space.
        let discard_unmatched = complete && !legacy_present;
        self.segments.retire(published, discard_unmatched)?;
        if self.binary.try_exists()? {
            for bucket in fs::read_dir(&self.binary)? {
                let bucket = bucket?;
                let name = bucket.file_name();
                let Some(prefix) = name.to_str().filter(|s| is_hex(s, 2)) else {
                    continue;
                };
                if !bucket.file_type()?.is_dir() {
                    continue;
                }
                let mut removed = false;
                for entry in fs::read_dir(bucket.path())? {
                    let entry = entry?;
                    let name = entry.file_name();
                    let Some(hex) = name.to_str().and_then(|s| s.strip_suffix(".bin")) else {
                        continue;
                    };
                    if !hex.starts_with(prefix) || !is_hex(hex, 64) || !entry.file_type()?.is_file()
                    {
                        continue;
                    }
                    let key = CheckpointKey(blake3::Hash::from_hex(hex)?);
                    if discard_unmatched || published.contains(&key) {
                        fs::remove_file(entry.path())?;
                        removed = true;
                    }
                }
                if removed {
                    sync_dir(&bucket.path())?;
                }
                remove_empty_dir(&bucket.path())?;
            }
            sync_dir(&self.binary)?;
            remove_empty_dir(&self.binary)?;
        }
        if legacy_present {
            // Copy only rows that aren't already in CURRENT or a checkpoint.
            // If interrupted, the old file remains and the next run skips
            // rows whose binary copies were already verified.
            self.migrate_unpublished_legacy(published).context(
                "could not move unpublished vectors; the old checkpoint is kept for the next run",
            )?;
            let parent = self.legacy.parent().context("missing checkpoint parent")?;
            sync_dir(parent)?;
            #[cfg(windows)]
            if !self.legacy_retirement_confirmed()? {
                return Ok(());
            }
            self.legacy_reader = None;
            remove_if_present(&self.legacy)?;
            #[cfg(windows)]
            remove_if_present(&self.legacy.with_extension("retired"))?;
        }
        sync_dir(self.binary.parent().context("missing checkpoint parent")?)?;
        Ok(())
    }
    #[cfg(windows)]
    fn legacy_retirement_confirmed(&self) -> Result<bool> {
        // Windows cannot reliably fsync a directory. Only a later successful
        // run may unlink the old file, after revalidating its binary copies.
        let marker = self.legacy.with_extension("retired");
        let digest = aicx_retrieve::verified_file_digest(&self.legacy)?;
        if let Some(mut file) = open_if_present(&marker)? {
            let mut observed = [0; 32];
            if file.metadata()?.len() == observed.len() as u64
                && file.read_exact(&mut observed).is_ok()
                && observed == digest
            {
                return Ok(true);
            }
        }
        let marker = crate::sanitize::validate_write_path(&marker)?;
        crate::legacy_archive::atomic_write::atomic_write_private(&marker, &digest)?;
        Ok(false)
    }
}

fn row_checksum(namespace: &Path, key: CheckpointKey, body: &[u8]) -> Result<blake3::Hash> {
    let mut hash = blake3::Hasher::new();
    let identity = namespace
        .file_stem()
        .and_then(|s| s.to_str())
        .context("missing checkpoint identity")?;
    hash.update(identity.as_bytes());
    hash.update(key.0.as_bytes());
    hash.update(body);
    Ok(hash.finalize())
}

fn decode_legacy_row(line: &[u8], dimension: usize) -> Option<SourceDenseCheckpointRow> {
    if !line.ends_with(b"\n") {
        return None;
    }
    let row: SourceDenseCheckpointRow = serde_json::from_slice(line).ok()?;
    row.valid(dimension).then_some(row)
}

fn open_if_present(path: &Path) -> Result<Option<File>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => {
            anyhow::ensure!(
                meta.is_file(),
                "invalid checkpoint file: {}",
                path.display()
            );
            Ok(Some(crate::sanitize::open_file_validated(path)?))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn remove_empty_dir(path: &Path) -> std::io::Result<()> {
    match fs::remove_dir(path) {
        Err(error) if error.kind() == std::io::ErrorKind::DirectoryNotEmpty => Ok(()),
        result => result,
    }
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn sync_dir(_path: &Path) -> Result<()> {
    #[cfg(unix)]
    if _path.is_dir() {
        crate::sanitize::open_file_validated(_path)?.sync_all()?;
    }
    Ok(())
}
