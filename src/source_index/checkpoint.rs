//! Durable vectors awaiting publication, keyed by input identity and content.

#![cfg_attr(
    not(any(feature = "native-embedder", feature = "cloud-embedder")),
    allow(dead_code)
)]

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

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
    let identity = serde_json::to_vec(&header).expect("serialize cache identity");
    hybrid_root
        .join(SOURCE_DENSE_CHECKPOINT_DIR)
        .join(format!("{}.ndjson", blake3::hash(&identity).to_hex()))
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

pub(super) struct Checkpoint {
    binary: PathBuf,
    legacy: PathBuf,
    dimension: usize,
    legacy_offsets: Option<HashMap<CheckpointKey, u64>>,
    legacy_reader: Option<BufReader<File>>,
    legacy_line: Vec<u8>,
}

impl Checkpoint {
    pub(super) fn open(legacy: PathBuf, header: &SourceDenseCheckpointHeader) -> Result<Self> {
        let binary = legacy.with_extension("bin-v1");
        anyhow::ensure!(
            !legacy.parent().is_some_and(Path::is_symlink)
                && !binary.is_symlink()
                && !legacy.is_symlink(),
            "invalid checkpoint path"
        );
        let mut checkpoint = Self {
            binary,
            legacy,
            dimension: header.dimension,
            legacy_offsets: None,
            legacy_reader: None,
            legacy_line: Vec::new(),
        };
        if let Some(file) = open_if_present(&checkpoint.legacy)? {
            let mut reader = BufReader::with_capacity(128 * 1024, file);
            let mut line = Vec::new();
            reader.read_until(b'\n', &mut line)?;
            let observed: SourceDenseCheckpointHeader = serde_json::from_slice(&line)
                .context("invalid legacy semantic checkpoint header; file retained")?;
            anyhow::ensure!(
                line.ends_with(b"\n") && &observed == header,
                "legacy semantic checkpoint identity mismatch; file retained"
            );
            checkpoint.legacy_reader = Some(reader);
        }
        Ok(checkpoint)
    }

    pub(super) fn exists(legacy: &Path) -> bool {
        legacy.exists() || legacy.with_extension("bin-v1").exists()
    }

    fn row_bytes(&self) -> usize {
        OVERHEAD + self.dimension * size_of::<f32>()
    }

    pub(super) fn allocated_row_bytes(&self) -> Result<u64> {
        let (_, stats) = crate::vector_index::generations::disk_stats(&self.binary)?;
        let block = stats.allocation_granularity().max(1);
        // Round each independent row up and budget an extra block for its
        // directory entry and filesystem metadata.
        Ok((self.row_bytes() as u64)
            .div_ceil(block)
            .saturating_add(1)
            .saturating_mul(block))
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
                    if let Some(row) = decode_legacy_row(&self.legacy_line, self.dimension) {
                        offsets.insert(row.key(), offset);
                    }
                    offset += size;
                }
            }
            self.legacy_offsets = Some(offsets);
        }
        Ok(self.legacy_offsets.as_ref().expect("legacy scan finished"))
    }

    pub(super) fn read_legacy(&mut self, key: CheckpointKey) -> Result<Option<Vec<f32>>> {
        let Some(&offset) = self.legacy_offsets()?.get(&key) else {
            return Ok(None);
        };
        let reader = self.legacy_reader.as_mut().expect("indexed legacy file");
        reader.seek(SeekFrom::Start(offset))?;
        self.legacy_line.clear();
        reader.read_until(b'\n', &mut self.legacy_line)?;
        Ok(decode_legacy_row(&self.legacy_line, self.dimension)
            .filter(|row| row.key() == key)
            .map(|row| row.embedding))
    }

    pub(super) fn read_binary(&self, key: CheckpointKey) -> Result<Option<Vec<f32>>> {
        let path = self.row_path(key)?;
        let Some(file) = open_if_present(&path)? else {
            return Ok(None);
        };
        let len = file.metadata()?.len();
        if len < self.row_bytes() as u64 {
            // An interrupted append can only truncate this one row.
            drop(file);
            fs::remove_file(path)?;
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
        Ok(valid_vector(&vector, self.dimension).then_some(vector))
    }

    /// Each row is an independent append unit. Batch durability is reported
    /// only after syncing the files and their directory entries. Independent
    /// units let a partial publication unlink exactly the rows it supersedes.
    pub(super) fn append_batch(
        &self,
        rows: impl IntoIterator<Item = (CheckpointKey, Vec<f32>)>,
    ) -> Result<()> {
        let mut buckets = HashSet::new();
        let mut body = Vec::with_capacity(self.row_bytes());
        for (key, vector) in rows {
            anyhow::ensure!(
                valid_vector(&vector, self.dimension),
                "invalid embedding for checkpoint"
            );
            let path = self.row_path(key)?;
            let bucket = path.parent().context("missing checkpoint bucket")?;
            if buckets.insert(bucket.to_path_buf()) {
                fs::create_dir_all(crate::sanitize::validate_write_path(bucket)?)?;
            }
            // A present file here was already classified as a miss. Unlink it
            // before create_new to avoid overwriting links or valid old rows.
            remove_if_present(&path)?;
            body.clear();
            body.extend_from_slice(MAGIC);
            for component in vector {
                body.extend_from_slice(&component.to_le_bytes());
            }
            let checksum = row_checksum(&self.binary, key, &body)?;
            body.extend_from_slice(checksum.as_bytes());
            let mut options = OpenOptions::new();
            options.create_new(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&path)?;
            file.write_all(&body)?;
            file.sync_all()?;
        }
        if !buckets.is_empty() {
            for bucket in buckets {
                sync_dir(&bucket)?;
            }
            sync_dir(&self.binary)?;
            let parent = self.binary.parent().context("missing checkpoint parent")?;
            sync_dir(parent)?;
            sync_dir(parent.parent().context("missing index root")?)?;
        }
        Ok(())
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
                if self.read_binary(key)?.is_none() {
                    let vector = self
                        .read_legacy(key)?
                        .context("legacy row changed during migration")?;
                    rows.push((key, vector));
                }
            }
            if !rows.is_empty() {
                let bytes = self
                    .allocated_row_bytes()?
                    .saturating_mul(rows.len() as u64);
                crate::vector_index::generations::require_write_space(&self.binary, bytes)?;
                self.append_batch(rows)?;
            }
        }
        Ok(())
    }

    /// The caller proved admission before providing these keys. A complete
    /// corpus can also retire inputs that are no longer in scope.
    pub(super) fn retire(
        &mut self,
        published: &HashSet<CheckpointKey>,
        complete: bool,
        migrate_unmatched: bool,
    ) -> Result<()> {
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
                    if complete || published.contains(&key) {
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
        if self.legacy_reader.is_some() && migrate_unmatched && !complete {
            // The new generation already serves every readable passage.
            // Copy any still useful rows before removing the legacy container.
            // If interrupted, the old file remains and the next run skips
            // rows whose binary copies were already verified.
            self.migrate_unpublished_legacy(published)?;
        }
        if self.legacy_reader.is_some()
            && (complete
                || migrate_unmatched
                || self
                    .legacy_offsets()?
                    .keys()
                    .all(|key| published.contains(key)))
        {
            self.legacy_reader = None;
            remove_if_present(&self.legacy)?;
        }
        sync_dir(self.binary.parent().context("missing checkpoint parent")?)?;
        Ok(())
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
