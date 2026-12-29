//! Complete semantic passages and retained, corpus-independent embedding work.

#![cfg_attr(
    not(any(feature = "native-embedder", feature = "cloud-embedder")),
    allow(dead_code, unused_imports)
)]

use super::checkpoint::{
    CHECKPOINT_BATCH_ROWS, Checkpoint, CheckpointKey, cache_header, source_dense_checkpoint_path,
};
use super::*;

pub(super) const PASSAGE_INPUT_VERSION: &str = "signal-passages-v1";

use crate::vector_index::generations::{lexical_build_bytes, require_space, require_write_space};
use aicx_retrieve::{
    ChunkRef, DenseChunkRef, DenseIndex, EmbedderFingerprint, Manifest, MmapDenseAdapter,
};

struct PublishedRows {
    dense: MmapDenseAdapter,
    _pin: crate::vector_index::PinnedGeneration,
}

impl PublishedRows {
    fn open(
        root: &Path,
        fingerprint: &EmbedderFingerprint,
        contract: &str,
    ) -> Result<Option<Self>> {
        let pin = crate::vector_index::pin_current(root)?;
        if *pin == *root {
            return Ok(None);
        }
        let manifest = Manifest::read_from_path(&pin.join("manifest.json"))?;
        if manifest.semantic_input_contract.as_deref() != Some(contract)
            || manifest.embedder_model != fingerprint.model
            || manifest.embedder_url_hash != fingerprint.url_hash
            || manifest.embedder_dim != fingerprint.dim
            || manifest.embedder_distance != fingerprint.distance
        {
            return Ok(None);
        }
        let dense = manifest.open_dense_payload(&pin)?;
        Ok(Some(Self { dense, _pin: pin }))
    }
}

#[derive(Clone, Copy)]
enum VectorLocation {
    Published(usize),
    Legacy,
    Binary,
}

pub(super) struct SemanticPayload<'a> {
    pub fingerprint: EmbedderFingerprint,
    pub contract: String,
    pub reused: usize,
    pub embedded: usize,
    pub generation_bytes: u64,
    pub candidate: Option<(crate::vector_index::generations::Candidate, Manifest)>,
    checkpoint: Checkpoint,
    published: Option<PublishedRows>,
    passages: Vec<SemanticPassage<'a>>,
    locations: Vec<VectorLocation>,
    _lock: crate::locks::LockHandle,
}

impl SemanticPayload<'_> {
    pub(super) fn dense_rows(
        &mut self,
    ) -> impl ExactSizeIterator<Item = Result<DenseChunkRef>> + '_ {
        let published = self.published.take();
        let checkpoint = &mut self.checkpoint;
        self.passages
            .iter()
            .zip(&self.locations)
            .map(move |(passage, location)| {
                let key = passage.key();
                let embedding = match *location {
                    VectorLocation::Published(row) => published
                        .as_ref()
                        .expect("pinned vector source")
                        .dense
                        .read_embedding(row)?,
                    VectorLocation::Legacy => checkpoint
                        .read_legacy(key)?
                        .context("legacy checkpoint row changed before publication")?,
                    VectorLocation::Binary => checkpoint
                        .read_binary(key)?
                        .context("binary checkpoint row changed before publication")?,
                };
                Ok(DenseChunkRef {
                    chunk: passage.to_chunk(),
                    embedding,
                })
            })
    }

    pub(super) fn retire(&mut self, complete: bool) -> Result<()> {
        let keys = self.passages.iter().map(SemanticPassage::key).collect();
        self.checkpoint.retire(&keys, complete)
    }
}

/// Recover retirement interrupted after the durable pointer switch. A no-op
/// can prove coverage from CURRENT without initializing the embedding model.
pub(super) fn retire_published_checkpoint(root: &Path, manifest: &Manifest) -> Result<()> {
    let Some(contract) = &manifest.semantic_input_contract else {
        return Ok(());
    };
    let fingerprint = EmbedderFingerprint {
        model: manifest.embedder_model.clone(),
        url_hash: manifest.embedder_url_hash.clone(),
        dim: manifest.embedder_dim,
        distance: manifest.embedder_distance.clone(),
    };
    let path = source_dense_checkpoint_path(root, contract, &fingerprint);
    if !Checkpoint::exists(&path) {
        return Ok(());
    }
    let _lock = crate::locks::acquire_exclusive(root.join("semantic-cache.lock"))?;
    let _publication = crate::locks::acquire_exclusive(crate::locks::lance_lock_path()?)?;
    let Some(published) = PublishedRows::open(root, &fingerprint, contract)? else {
        return Ok(());
    };
    let pinned_manifest = Manifest::read_from_path(&published._pin.join("manifest.json"))?;
    if pinned_manifest.generation_id != manifest.generation_id {
        return Ok(());
    }
    let mut keys = HashSet::new();
    for row in 0..published.dense.count() {
        if let Some((id, _, hash)) = published.dense.semantic_row_identity(row)? {
            keys.insert(CheckpointKey::new(&id, hash.to_hex().as_str()));
        }
    }
    Checkpoint::open(path, &cache_header(contract, &fingerprint))?.retire(&keys, false)
}

/// Partition every admitted byte, on message and whitespace boundaries. Byte
/// offsets remain exact UTF-8 boundaries, including for a long unbroken line.
struct SemanticPassage<'a> {
    parent: &'a aicx_retrieve::ChunkRef,
    id: String,
    content_hash: String,
    text: &'a str,
    start_line: usize,
    end_line: usize,
}

impl SemanticPassage<'_> {
    fn key(&self) -> CheckpointKey {
        CheckpointKey::new(&self.id, &self.content_hash)
    }

    fn to_chunk(&self) -> aicx_retrieve::ChunkRef {
        let mut metadata = serde_json::Map::new();
        if let Some(parent) = self.parent.metadata.as_object() {
            for (key, value) in parent {
                let value = if key == "preview_lines" {
                    let lines: Vec<String> = value
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(serde_json::Value::as_str)
                        .take(6)
                        .map(|line| line.chars().take(240).collect())
                        .collect();
                    serde_json::json!(lines)
                } else {
                    value.clone()
                };
                metadata.insert(key.clone(), value);
            }
        }
        metadata.insert("parent_chunk_id".into(), self.parent.id.clone().into());
        metadata.insert(
            "semantic_passage_lines".into(),
            serde_json::json!([self.text]),
        );
        metadata.insert("passage_start_line".into(), self.start_line.into());
        metadata.insert("passage_end_line".into(), self.end_line.into());
        aicx_retrieve::ChunkRef {
            id: self.id.clone(),
            source_path: self.parent.source_path.clone(),
            text: self.text.to_string(),
            metadata: metadata.into(),
        }
    }
}

fn semantic_passages(
    chunks: &[aicx_retrieve::ChunkRef],
    budget: usize,
) -> Vec<SemanticPassage<'_>> {
    let budget = budget.max(4);
    let mut out = Vec::new();
    for parent in chunks {
        let text = parent.text.as_str();
        // The extract preamble is provenance, not conversational evidence.
        let start = if text.starts_with("# AICX session extract\n") {
            text.find("\n## ").map_or(0, |n| n + 1)
        } else {
            0
        };
        let body = &text[start..];
        let mut boundaries = vec![start];
        if body.len() > budget {
            boundaries.extend(body.match_indices("\n## ").map(|(n, _)| start + n + 1));
        }
        boundaries.push(text.len());
        let mut seen = HashMap::<String, usize>::new();
        let mut next_line = text[..start].bytes().filter(|b| *b == b'\n').count() + 1;
        for pair in boundaries.windows(2) {
            let mut lo = pair[0];
            while lo < pair[1] {
                let mut hi = (lo + budget).min(pair[1]);
                while !text.is_char_boundary(hi) {
                    hi -= 1;
                }
                if hi < pair[1] {
                    let window = &text[lo..hi];
                    if let Some((n, c)) = window
                        .char_indices()
                        .rev()
                        .find(|(n, c)| *n > window.len() / 2 && c.is_whitespace())
                    {
                        hi = lo + n + c.len_utf8();
                    }
                }
                let passage = &text[lo..hi];
                let start_line = next_line;
                next_line += passage.bytes().filter(|b| *b == b'\n').count();
                if !passage.trim().is_empty() {
                    let hash = blake3::hash(passage.as_bytes()).to_hex().to_string();
                    let ordinal = seen.entry(hash.clone()).or_default();
                    out.push(SemanticPassage {
                        parent,
                        id: format!("{}:passage:{hash}:{}", parent.id, *ordinal),
                        content_hash: hash,
                        text: passage,
                        start_line,
                        end_line: next_line,
                    });
                    *ordinal += 1;
                }
                lo = hi;
            }
        }
    }
    out
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
pub(super) fn input_contract(engine: &crate::embedder::EmbeddingEngine) -> Result<String> {
    let mut h = blake3::Hasher::new();
    h.update(PASSAGE_INPUT_VERSION.as_bytes());
    h.update(&engine.input_byte_budget().to_le_bytes());
    // Native identity includes actual weights, not merely a mutable file name.
    let path = match engine.source() {
        crate::embedder::NativeEmbeddingSource::HfCache { path, .. }
        | crate::embedder::NativeEmbeddingSource::ExplicitPath(path) => Some(path),
        crate::embedder::NativeEmbeddingSource::CloudEndpoint(_) => None,
    };
    if let Some(path) = path {
        h.update(b"native-weights-blake3");
        h.update(&aicx_retrieve::verified_file_digest(path)?);
    }
    Ok(format!("{PASSAGE_INPUT_VERSION}:{}", h.finalize().to_hex()))
}

#[cfg(any(feature = "native-embedder", feature = "cloud-embedder"))]
#[allow(clippy::too_many_arguments)]
pub(super) fn embed_chunks_for_semantic<'a>(
    root: &Path,
    parents: &'a [ChunkRef],
    unpublished: &BTreeSet<String>,
    lexical_reused: &BTreeSet<String>,
    source_output: &mut super::SourceOutput<'_>,
    resume: Option<(&str, &str)>,
    reporter: Arc<dyn Reporter>,
    prepared_engine: Option<crate::embedder::EmbeddingEngine>,
) -> Result<SemanticPayload<'a>> {
    use aicx_progress_contracts::{EventSink, IndexEvent};
    let prepare = Phase::start(reporter.clone(), "index_embed_prepare", None);
    let prepare_hb = Heartbeat::spawn_with_backoff(
        prepare.clone(),
        Duration::from_secs(2),
        Duration::from_secs(15),
    );
    let prepared: Result<_> = (|| {
        let engine = prepared_engine
            .map_or_else(crate::embedder::EmbeddingEngine::new, Ok)
            .context("initialize embedder for aicx index --semantic")?;
        let contract = input_contract(&engine)?;
        let fingerprint = crate::vector_index::hybrid_embedder_fingerprint(engine.info());
        let chunks = semantic_passages(parents, engine.input_byte_budget());
        anyhow::ensure!(
            !chunks.is_empty(),
            "semantic projection produced no passages"
        );
        Ok((engine, contract, fingerprint, chunks))
    })();
    prepare_hb.stop();
    let (mut engine, contract, fingerprint, chunks) = match prepared {
        Ok(value) => {
            prepare.finish_ok("model identity and complete passage projection prepared");
            value
        }
        Err(error) => {
            prepare.finish_err(&error, Some("check embedder configuration and retry"));
            return Err(error);
        }
    };
    let phase = Phase::start(reporter, "index_embed", Some(chunks.len() as u64));
    let heartbeat = Heartbeat::spawn_with_backoff(
        phase.clone(),
        Duration::from_secs(2),
        Duration::from_secs(15),
    );
    let progress = aicx_monitor::IndexProgressMonitor::default();
    progress.on_event(&IndexEvent::RunStarted {
        total_items: chunks.len(),
        namespace: "index_embed".into(),
        source_label: "complete source passages".into(),
        parallelism: 1,
        started_at: chrono::Utc::now(),
    });
    let indexed = |index, chunk: &SemanticPassage<'_>, duration_ms| {
        progress.on_event(&IndexEvent::ItemStarted {
            item_index: index,
            label: chunk.id.clone(),
            size_bytes: Some(chunk.text.len() as u64),
        });
        progress.on_event(&IndexEvent::ItemIndexed {
            item_index: index,
            label: chunk.id.clone(),
            chunks_indexed: 1,
            duration_ms,
            embedder_ms: None,
            tokens_estimated: None,
            content_hash: Some(chunk.content_hash.clone()),
        });
    };
    let result: Result<_> = (|| {
        let lock = crate::locks::acquire_exclusive(root.join("semantic-cache.lock"))?;
        let path = source_dense_checkpoint_path(root, &contract, &fingerprint);
        let mut checkpoint = Checkpoint::open(path, &cache_header(&contract, &fingerprint))?;
        if let Some((source_fingerprint, policy)) = resume
            && let Some(candidate) = crate::vector_index::resume_source_candidate(
                root,
                parents,
                source_fingerprint,
                Some(policy),
                Some((&fingerprint, &contract, chunks.len())),
            )?
        {
            source_output.admit(root, 0, 0, 0)?;
            phase.tick(chunks.len() as u64);
            return Ok(SemanticPayload {
                fingerprint,
                contract,
                reused: chunks.len(),
                embedded: 0,
                generation_bytes: 0,
                candidate: Some(candidate),
                checkpoint,
                published: None,
                passages: chunks,
                locations: Vec::new(),
                _lock: lock,
            });
        }
        let lexical_bytes = lexical_build_bytes(root, parents, Some(lexical_reused))?;
        // The mmap staging file is renamed into place. It is the only new
        // copy of the vectors, metadata and its row-reference table.
        let dense_bytes = chunks.iter().try_fold(
            aicx_retrieve::MMAP_DENSE_HEADER_LEN as u64,
            |bytes, passage| -> Result<u64> {
                Ok(bytes.saturating_add(MmapDenseAdapter::encoded_row_bytes(
                    &passage.to_chunk(),
                    fingerprint.dim,
                )?))
            },
        )?;
        let generation_bytes = dense_bytes.saturating_add(lexical_bytes);
        let published = match PublishedRows::open(root, &fingerprint, &contract) {
            Ok(published) => published,
            Err(error) => {
                eprintln!("aicx: cannot reuse CURRENT vectors: {error:#}");
                None
            }
        };
        let needed: HashSet<_> = chunks.iter().map(SemanticPassage::key).collect();
        let mut reusable = HashMap::new();
        let mut preserve = Vec::new();
        if let Some(published) = &published {
            for row in 0..published.dense.count() {
                let Some((id, parent, hash)) = published.dense.semantic_row_identity(row)? else {
                    continue;
                };
                let key = CheckpointKey::new(&id, hash.to_hex().as_str());
                if needed.contains(&key) {
                    reusable.insert(key, row);
                } else if unpublished.contains(&parent)
                    && !checkpoint.has_legacy(key)?
                    && !checkpoint.has_binary(key)?
                {
                    preserve.push((key, row));
                }
            }
        }
        let mut reused = 0;
        let mut missing = Vec::new();
        let mut locations = Vec::with_capacity(chunks.len());
        for (index, chunk) in chunks.iter().enumerate() {
            let key = chunk.key();
            let location = if let Some(&row) = reusable.get(&key) {
                Some(VectorLocation::Published(row))
            } else if checkpoint.has_binary(key)? {
                Some(VectorLocation::Binary)
            } else if checkpoint.has_legacy(key)? {
                Some(VectorLocation::Legacy)
            } else {
                None
            };
            if let Some(location) = location {
                locations.push(location);
                reused += 1;
                indexed(index, chunk, 0);
            } else {
                locations.push(VectorLocation::Binary);
                missing.push((index, chunk));
            }
        }
        drop(reusable);
        drop(needed);
        // Existing files already reduce available space. Count only the new
        // checkpoint rows, and give the whole plan before asking for vectors.
        let mut remaining = missing.len() + preserve.len();
        source_output.admit(
            root,
            generation_bytes,
            checkpoint.planned_append_bytes(remaining)?,
            remaining,
        )?;
        let generation_bytes = generation_bytes.saturating_add(source_output.metadata_bytes());
        if let Some(published) = &published {
            // Deferred or unreadable inputs can disappear from CURRENT. Preserve
            // those newly unpublished vectors before the old CURRENT can retire.
            for batch in preserve.chunks(64) {
                require_space(
                    root,
                    generation_bytes.saturating_add(checkpoint.planned_append_bytes(remaining)?),
                )?;
                let rows = batch
                    .iter()
                    .map(|&(key, row)| Ok((key, published.dense.read_embedding(row)?)))
                    .collect::<Result<Vec<_>>>()?;
                checkpoint.append_batch(rows)?;
                remaining -= batch.len();
            }
        }
        if reused > 0 {
            phase.tick(reused as u64);
        }
        let mut embedded = 0;
        let embedding_start = Instant::now();
        for batch in missing.chunks(engine.embed_batch_size().min(CHECKPOINT_BATCH_ROWS)) {
            require_space(
                root,
                generation_bytes.saturating_add(checkpoint.planned_append_bytes(remaining)?),
            )?;
            let at = Instant::now();
            let texts: Vec<_> = batch.iter().map(|(_, c)| c.text).collect();
            let vectors = engine.embed_batch_for_index(&texts)?;
            anyhow::ensure!(
                vectors.len() == batch.len(),
                "embedder returned the wrong number of vectors"
            );
            // Available space can change while the provider computes the batch.
            require_write_space(root, checkpoint.planned_append_bytes(batch.len())?)?;
            checkpoint.append_batch(
                batch
                    .iter()
                    .zip(vectors)
                    .map(|((_, passage), vector)| (passage.key(), vector)),
            )?;
            for (index, chunk) in batch {
                indexed(*index, chunk, at.elapsed().as_millis() as u64);
            }
            remaining -= batch.len();
            embedded += batch.len();
            phase.tick((reused + embedded) as u64);
            let rate = embedded as f64 / embedding_start.elapsed().as_secs_f64();
            let eta = chunks.len().saturating_sub(reused + embedded) as f64 / rate;
            eprintln!(
                "aicx index --semantic · passages {}/{} · reused={reused} embedded={embedded} · {rate:.2} passages/s · ETA {eta:.0}s",
                reused + embedded,
                chunks.len(),
            );
        }
        Ok(SemanticPayload {
            fingerprint,
            contract,
            reused,
            embedded,
            generation_bytes,
            candidate: None,
            checkpoint,
            published,
            passages: chunks,
            locations,
            _lock: lock,
        })
    })();
    heartbeat.stop();
    match &result {
        Ok(payload) => {
            let snapshot = progress.snapshot();
            progress.on_event(&IndexEvent::RunCompleted {
                processed: snapshot.processed,
                indexed: snapshot.indexed,
                skipped: snapshot.skipped,
                failed: snapshot.failed,
                total_chunks: snapshot.total_chunks,
                elapsed: phase.started_at.elapsed(),
                stopped_early: false,
            });
            phase.finish_ok(format!(
                "reused={} embedded={}",
                payload.reused, payload.embedded
            ));
        }
        Err(error) => {
            progress.on_event(&IndexEvent::RunFailed {
                error: format!("{error:#}"),
                processed_before_failure: progress.snapshot().processed,
            });
            phase.finish_err(
                error,
                Some("retry aicx index --semantic; completed passages remain checkpointed"),
            );
        }
    }
    result
}

#[cfg(not(any(feature = "native-embedder", feature = "cloud-embedder")))]
pub(super) fn embed_chunks_for_semantic<'a>(
    _root: &Path,
    _parents: &'a [ChunkRef],
    _unpublished: &BTreeSet<String>,
    _lexical_reused: &BTreeSet<String>,
    _source_output: &mut super::SourceOutput<'_>,
    _resume: Option<(&str, &str)>,
    _reporter: Arc<dyn Reporter>,
) -> Result<SemanticPayload<'a>> {
    anyhow::bail!("aicx index --semantic requires cloud-embedder and/or native-embedder features")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn semantic_passages_bound_legacy_preview_lines() {
        // Warm parse caches predating bounded previews can retain an entire
        // single-line message here. Repeating it in every passage is quadratic.
        let text = "ż".repeat(32 * 1024);
        let parent = aicx_retrieve::ChunkRef {
            id: "codex:legacy-preview".into(),
            source_path: "extract.md".into(),
            text: text.clone(),
            metadata: serde_json::json!({"preview_lines": [text]}),
        };
        let passages = semantic_passages(std::slice::from_ref(&parent), 504);
        assert!(passages.len() > 100);
        assert_eq!(
            passages.iter().map(|c| c.text).collect::<String>(),
            parent.text
        );
        for passage in passages.iter().map(SemanticPassage::to_chunk) {
            let preview = passage.metadata["preview_lines"].as_array().unwrap();
            assert!(preview.len() <= 6);
            assert!(
                preview
                    .iter()
                    .all(|line| line.as_str().unwrap().chars().count() <= 240),
                "passage inherited an unbounded legacy preview"
            );
            assert!(serde_json::to_vec(&passage.metadata).unwrap().len() < 2_000);
        }
        assert!(parent.metadata["preview_lines"][0].as_str().unwrap().len() > 60_000);
    }

    #[test]
    fn passage_partition_keeps_every_utf8_byte_and_final_message() {
        let text = format!(
            "## first · user\n\n{}\n## last · assistant\n\nKONIEC",
            "Zażółć 🦀 gęślą. ".repeat(250)
        );
        let parent = aicx_retrieve::ChunkRef {
            id: "codex:s".into(),
            source_path: "extract.md".into(),
            text: text.clone(),
            metadata: serde_json::json!({}),
        };
        let chunks = semantic_passages(std::slice::from_ref(&parent), 127);
        assert!(chunks.iter().all(|c| c.text.len() <= 127));
        assert_eq!(chunks.iter().map(|c| c.text).collect::<String>(), text);
        assert!(chunks.last().unwrap().text.contains("KONIEC"));
    }
}
