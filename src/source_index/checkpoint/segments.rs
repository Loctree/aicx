//! Binary checkpoint records share append-only files. The semantic cache lock
//! serializes changes to this directory.

use std::cell::{OnceCell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};

use super::{
    CheckpointKey, SourceDenseCheckpointHeader, is_hex, open_if_present, remove_empty_dir,
    sync_dir, valid_vector,
};
use crate::vector_index::generations::{disk_stats, require_write_space};

const HASH_BYTES: usize = 32;
const ROWS_PER_SEGMENT: usize = 1024;
pub(in crate::source_index) const ROWS_PER_FLUSH: usize = 128;
const FLUSH_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
struct Location {
    segment: u64,
    offset: u64,
}

pub(super) struct Segments {
    dir: PathBuf,
    dimension: usize,
    row_bytes: usize,
    checksum_base: blake3::Hasher,
    // Observed physical lengths, including any interrupted last record.
    lengths: BTreeMap<u64, u64>,
    offsets: HashMap<CheckpointKey, Location>,
    reader: RefCell<Option<(u64, File)>>,
    block: OnceCell<u64>,
}

impl Segments {
    pub(super) fn open(dir: PathBuf, dimension: usize, cleanup: bool) -> Result<Self> {
        let row_bytes = dimension
            .checked_mul(size_of::<f32>())
            .and_then(|bytes| bytes.checked_add(2 * HASH_BYTES))
            .context("invalid checkpoint vector dimension")?;
        let identity = dir
            .file_stem()
            .and_then(|name| name.to_str())
            .filter(|name| is_hex(name, 64))
            .context("invalid checkpoint segment namespace")?;
        let mut checksum_base = blake3::Hasher::new();
        checksum_base.update(b"aicx.semantic-checkpoint.segment.v2\0");
        checksum_base.update(identity.as_bytes());
        let mut segments = Self {
            dir,
            dimension,
            row_bytes,
            checksum_base,
            lengths: BTreeMap::new(),
            offsets: HashMap::new(),
            reader: RefCell::new(None),
            block: OnceCell::new(),
        };
        segments.check_directory()?;
        if segments.dir.try_exists()? {
            let dir = crate::sanitize::validate_dir_path(&segments.dir)?;
            let mut numbers = Vec::new();
            let mut cleaned = false;
            for entry in fs::read_dir(&dir)? {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else {
                    continue;
                };
                if let Some(number) = segment_number(name) {
                    ensure!(
                        entry.file_type()?.is_file(),
                        "invalid checkpoint segment {}",
                        entry.path().display()
                    );
                    numbers.push(number);
                } else if cleanup && compaction_temporary(name) && entry.file_type()?.is_file() {
                    // A crash before a compaction rename leaves its original
                    // segment intact. Reclaim only this writer's temp files.
                    fs::remove_file(entry.path())?;
                    cleaned = true;
                }
            }
            if cleaned {
                sync_dir(&dir)?;
            }
            numbers.sort_unstable();
            for number in numbers {
                segments.scan(number)?;
            }
        }
        Ok(segments)
    }

    fn check_directory(&self) -> Result<()> {
        ensure!(
            !self.dir.is_symlink() && !self.dir.parent().is_some_and(Path::is_symlink),
            "invalid checkpoint segment directory"
        );
        Ok(())
    }

    fn path(&self, number: u64) -> PathBuf {
        self.dir.join(format!("{number:016x}.seg"))
    }

    fn checksum(&self, location: Location, data: &[u8]) -> blake3::Hash {
        let mut hash = self.checksum_base.clone();
        hash.update(&location.segment.to_le_bytes());
        hash.update(&location.offset.to_le_bytes());
        hash.update(data);
        hash.finalize()
    }

    fn scan(&mut self, segment: u64) -> Result<()> {
        let path = self.path(segment);
        let file = open_if_present(&path)?.context("checkpoint segment disappeared")?;
        let len = file.metadata()?.len();
        self.lengths.insert(segment, len);
        let count = (len / self.row_bytes as u64).min(ROWS_PER_SEGMENT as u64);
        if count == 0 {
            return Ok(());
        }
        let mut reader = BufReader::with_capacity(256 * 1024, file);
        let mut row = vec![0; self.row_bytes];
        for index in 0..count {
            let location = Location {
                segment,
                offset: index * self.row_bytes as u64,
            };
            reader.read_exact(&mut row)?;
            if let Some((key, vector)) = self.checked_row(location, &row) {
                let mut nonzero = false;
                let finite = vector.as_chunks::<4>().0.iter().all(|bytes| {
                    let component = f32::from_le_bytes(*bytes);
                    nonzero |= component != 0.0;
                    component.is_finite()
                });
                if finite && nonzero {
                    self.offsets.insert(key, location);
                }
            }
        }
        Ok(())
    }

    fn checked_row<'a>(
        &self,
        location: Location,
        row: &'a [u8],
    ) -> Option<(CheckpointKey, &'a [u8])> {
        let (data, checksum) = row.split_at(row.len() - HASH_BYTES);
        if self.checksum(location, data).as_bytes() != checksum {
            return None;
        }
        let key = CheckpointKey(blake3::Hash::from_bytes(
            data[..HASH_BYTES].try_into().ok()?,
        ));
        Some((key, &data[HASH_BYTES..]))
    }

    fn block(&self) -> Result<u64> {
        if let Some(block) = self.block.get() {
            return Ok(*block);
        }
        let (_, stats) = disk_stats(&self.dir)?;
        let block = stats.allocation_granularity().max(1);
        let _ = self.block.set(block);
        Ok(block)
    }

    pub(super) fn planned_append_bytes(&self, rows: usize) -> Result<u64> {
        if rows == 0 {
            return Ok(0);
        }
        let tail_rows = self
            .lengths
            .last_key_value()
            .map_or(ROWS_PER_SEGMENT, |(_, len)| {
                (len / self.row_bytes as u64).min(ROWS_PER_SEGMENT as u64) as usize
            });
        let new_files = rows
            .saturating_sub(ROWS_PER_SEGMENT - tail_rows)
            .div_ceil(ROWS_PER_SEGMENT) as u64;
        // A small fixed allowance covers the tail block and namespace
        // changes. Each new file gets room for block rounding and metadata.
        Ok((rows as u64)
            .saturating_mul(self.row_bytes as u64)
            .saturating_add(self.block()?.saturating_mul(4 + 4 * new_files)))
    }

    pub(super) fn contains(&self, key: CheckpointKey) -> bool {
        self.offsets.contains_key(&key)
    }

    pub(super) fn read(&self, key: CheckpointKey) -> Result<Option<Vec<f32>>> {
        let Some(&location) = self.offsets.get(&key) else {
            return Ok(None);
        };
        let mut reader = self.reader.borrow_mut();
        if reader
            .as_ref()
            .is_none_or(|(number, _)| *number != location.segment)
        {
            let Some(file) = open_if_present(&self.path(location.segment))? else {
                return Ok(None);
            };
            *reader = Some((location.segment, file));
        }
        let (_, file) = reader.as_mut().expect("opened checkpoint segment");
        file.seek(SeekFrom::Start(location.offset))?;
        let mut row = vec![0; self.row_bytes];
        if let Err(error) = file.read_exact(&mut row) {
            if error.kind() == std::io::ErrorKind::UnexpectedEof {
                return Ok(None);
            }
            return Err(error.into());
        }
        let Some((observed, vector)) = self.checked_row(location, &row) else {
            return Ok(None);
        };
        let vector: Vec<_> = vector
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes)
            .collect();
        Ok((observed == key && valid_vector(&vector, self.dimension)).then_some(vector))
    }

    fn encode(&self, location: Location, key: CheckpointKey, vector: &[f32], body: &mut Vec<u8>) {
        let start = body.len();
        body.extend_from_slice(key.0.as_bytes());
        body.extend(vector.iter().flat_map(|component| component.to_le_bytes()));
        let checksum = self.checksum(location, &body[start..]);
        body.extend_from_slice(checksum.as_bytes());
    }

    pub(super) fn append(
        &mut self,
        rows: impl IntoIterator<Item = (CheckpointKey, Vec<f32>)>,
        header: &SourceDenseCheckpointHeader,
    ) -> Result<()> {
        let mut rows = rows.into_iter().peekable();
        let mut body = Vec::new();
        let mut keys = Vec::with_capacity(ROWS_PER_FLUSH);
        while rows.peek().is_some() {
            let (mut segment, mut old_len) = self
                .lengths
                .last_key_value()
                .map_or((0, 0), |(&number, &len)| (number, len));
            let mut used = old_len / self.row_bytes as u64;
            if used >= ROWS_PER_SEGMENT as u64 {
                segment = segment
                    .checked_add(1)
                    .context("checkpoint segment number exhausted")?;
                used = 0;
                old_len = 0;
            }
            let create = !self.lengths.contains_key(&segment);
            let start = used * self.row_bytes as u64;
            let limit = ROWS_PER_FLUSH.min(ROWS_PER_SEGMENT - used as usize);
            body.clear();
            keys.clear();
            let at = Instant::now();
            for (key, vector) in rows.by_ref().take(limit) {
                ensure!(
                    valid_vector(&vector, self.dimension),
                    "invalid embedding for checkpoint"
                );
                let location = Location {
                    segment,
                    offset: start + body.len() as u64,
                };
                self.encode(location, key, &vector, &mut body);
                keys.push((key, location));
                if at.elapsed() >= FLUSH_INTERVAL {
                    break;
                }
            }

            require_write_space(&self.dir, self.planned_append_bytes(keys.len())?)?;
            self.check_directory()?;
            if !self.dir.try_exists()? {
                fs::create_dir_all(crate::sanitize::validate_write_path(&self.dir)?)?;
            }
            let identity = self.dir.join("identity.json");
            if open_if_present(&identity)?.is_none() {
                let identity = crate::sanitize::validate_write_path(&identity)?;
                crate::legacy_archive::atomic_write::atomic_write_private(
                    &identity,
                    &serde_json::to_vec(header)?,
                )?;
            }
            let path = self.path(segment);
            ensure!(!path.is_symlink(), "invalid checkpoint segment path");
            crate::sanitize::validate_write_path(&path)?;
            let mut options = OpenOptions::new();
            options.write(true).create_new(create);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            let mut file = options.open(&path)?;
            ensure!(
                file.metadata()?.len() == old_len,
                "checkpoint segment changed before append"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                ensure!(
                    file.metadata()?.nlink() == 1,
                    "invalid checkpoint segment link count"
                );
            }
            if start != old_len {
                // A failed append can leave bytes beyond its last complete
                // record. Remove the suffix before any new record is written.
                file.set_len(start)?;
            }
            file.seek(SeekFrom::Start(start))?;
            file.write_all(&body)?;
            file.sync_all()?;
            if create {
                sync_dir(&self.dir)?;
                if self.lengths.is_empty() {
                    let parent = self.dir.parent().context("missing checkpoint parent")?;
                    sync_dir(parent)?;
                    sync_dir(parent.parent().context("missing hybrid root")?)?;
                }
            }
            self.lengths.insert(segment, start + body.len() as u64);
            self.offsets.extend(keys.iter().copied());
        }
        Ok(())
    }

    pub(super) fn retire(
        &mut self,
        published: &HashSet<CheckpointKey>,
        complete: bool,
    ) -> Result<()> {
        self.check_directory()?;
        self.reader.get_mut().take();
        let mut live: HashMap<u64, Vec<(CheckpointKey, Location)>> = HashMap::new();
        if !complete {
            for (&key, &location) in &self.offsets {
                if !published.contains(&key) {
                    live.entry(location.segment)
                        .or_default()
                        .push((key, location));
                }
            }
        }
        // Reclaim whole files first so mixed segments have room to compact.
        let empty: Vec<_> = self
            .lengths
            .keys()
            .copied()
            .filter(|number| !live.contains_key(number))
            .collect();
        for number in empty {
            fs::remove_file(self.path(number))?;
            self.lengths.remove(&number);
        }
        self.offsets.retain(|key, location| {
            self.lengths.contains_key(&location.segment) && !published.contains(key)
        });

        for (number, mut rows) in live {
            let size = (rows.len() * self.row_bytes) as u64;
            if self.lengths[&number] == size {
                continue;
            }
            if let Err(error) =
                require_write_space(&self.dir, size.saturating_add(self.block()? * 4))
            {
                eprintln!("aicx: keeping mixed checkpoint segment {number:016x}: {error}");
                continue;
            }
            rows.sort_unstable_by_key(|(_, location)| location.offset);
            let mut body = Vec::with_capacity(size as usize);
            let mut locations = Vec::with_capacity(rows.len());
            for (key, _) in rows {
                let vector = self
                    .read(key)?
                    .context("unpublished checkpoint row changed")?;
                let location = Location {
                    segment: number,
                    offset: body.len() as u64,
                };
                self.encode(location, key, &vector, &mut body);
                locations.push((key, location));
            }
            self.reader.get_mut().take();
            let path = self.path(number);
            ensure!(!path.is_symlink(), "invalid checkpoint segment path");
            let path = crate::sanitize::validate_write_path(&path)?;
            crate::legacy_archive::atomic_write::atomic_write_private(&path, &body)?;
            self.lengths.insert(number, body.len() as u64);
            self.offsets.extend(locations);
        }
        if self.dir.is_dir() {
            sync_dir(&self.dir)?;
            if self.lengths.is_empty() {
                if open_if_present(&self.dir.join("identity.json"))?.is_some() {
                    fs::remove_file(self.dir.join("identity.json"))?;
                }
                remove_empty_dir(&self.dir)?;
                sync_dir(self.dir.parent().context("missing checkpoint parent")?)?;
            }
        }
        Ok(())
    }
}

fn segment_number(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".seg")?;
    if !is_hex(stem, 16) || stem.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return None;
    }
    u64::from_str_radix(stem, 16).ok()
}

fn compaction_temporary(name: &str) -> bool {
    let Some((target, suffix)) = name
        .strip_prefix('.')
        .and_then(|name| name.split_once(".tmp."))
    else {
        return false;
    };
    if segment_number(target).is_none() {
        return false;
    }
    let mut fields = suffix.split('.');
    (0..3).all(|_| {
        fields.next().is_some_and(|field| {
            !field.is_empty() && field.bytes().all(|byte| byte.is_ascii_digit())
        })
    }) && fields.next().is_none()
}
