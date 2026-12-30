use super::*;

use crate::embedder::{EmbeddingConfig, EmbeddingEngine, EmbeddingModelInfo};
use crate::source_index::checkpoint::{
    SourceDenseCheckpointHeader, StoredIdentity, other_identities,
};

pub(in crate::source_index) struct PreparedSemantic {
    pub fingerprint: EmbedderFingerprint,
    pub contract: String,
    pub budget: usize,
    pub destination: String,
    setup: Option<EngineSetup>,
}

/// Text partition and model identity a stored vector depends on.
pub(in crate::source_index) fn input_contract(
    info: &EmbeddingModelInfo,
    budget: usize,
) -> Result<String> {
    let mut hash = blake3::Hasher::new();
    hash.update(PASSAGE_INPUT_VERSION.as_bytes());
    hash.update(&budget.to_le_bytes());
    if !matches!(
        &info.source,
        crate::embedder::NativeEmbeddingSource::CloudEndpoint(_)
    ) {
        // The weights count, not merely a mutable file name.
        hash.update(b"native-weights-blake3");
        hash.update(&aicx_retrieve::verified_file_digest(info.source.path())?);
    }
    Ok(format!(
        "{PASSAGE_INPUT_VERSION}:{}",
        hash.finalize().to_hex()
    ))
}

enum EngineSetup {
    Config(Box<EmbeddingConfig>),
    Loaded(EmbeddingEngine),
}

impl PreparedSemantic {
    pub fn configured(offline: bool) -> Result<Self> {
        let config = EmbeddingConfig::from_env();
        if let Some((info, budget, destination)) = EmbeddingEngine::offline_cloud_identity(&config)?
        {
            return Self::from_info(
                &info,
                budget,
                destination,
                (!offline).then(|| EngineSetup::Config(Box::new(config))),
            );
        }
        anyhow::ensure!(
            !offline,
            "cannot establish the configured embedder identity without loading local model weights; no weights were loaded"
        );
        let engine = EmbeddingEngine::with_config(config)
            .context("initialize embedder for aicx index --semantic")?;
        let info = engine.info().clone();
        Self::from_info(
            &info,
            engine.input_byte_budget(),
            "local model".into(),
            Some(EngineSetup::Loaded(engine)),
        )
    }

    fn from_info(
        info: &EmbeddingModelInfo,
        budget: usize,
        destination: String,
        setup: Option<EngineSetup>,
    ) -> Result<Self> {
        Ok(Self {
            fingerprint: crate::vector_index::hybrid_embedder_fingerprint(info),
            contract: input_contract(info, budget)?,
            budget,
            destination,
            setup,
        })
    }

    pub fn paused(manifest: &Manifest, pause: &EmbeddingPause) -> Result<Self> {
        anyhow::ensure!(
            (4..=4096).contains(&pause.input_byte_budget),
            "invalid paused passage budget"
        );
        Ok(Self {
            fingerprint: EmbedderFingerprint {
                model: manifest.embedder_model.clone(),
                url_hash: manifest.embedder_url_hash.clone(),
                dim: manifest.embedder_dim,
                distance: manifest.embedder_distance.clone(),
            },
            contract: manifest
                .semantic_input_contract
                .clone()
                .context("paused generation lacks an input contract")?,
            budget: pause.input_byte_budget,
            destination: String::new(),
            setup: None,
        })
    }

    pub fn engine(&mut self) -> Result<EmbeddingEngine> {
        match self.setup.take().context("embedding is paused")? {
            EngineSetup::Loaded(engine) => Ok(engine),
            EngineSetup::Config(config) => {
                let engine = EmbeddingEngine::with_config(*config)?;
                let checked = Self::from_info(
                    engine.info(),
                    engine.input_byte_budget(),
                    String::new(),
                    None,
                )?;
                anyhow::ensure!(
                    checked.fingerprint == self.fingerprint && checked.contract == self.contract,
                    "configured embedder changed during preparation; retry index"
                );
                Ok(engine)
            }
        }
    }

    pub fn differences(
        &self,
        root: &Path,
        manifest: Option<&Manifest>,
    ) -> Result<Vec<&'static str>> {
        let expected = cache_header(&self.contract, &self.fingerprint);
        let mut fields = BTreeSet::new();
        if let Some(current) =
            manifest.filter(|m| m.dense_count > 0 || m.semantic_input_contract.is_some())
        {
            let actual = SourceDenseCheckpointHeader {
                schema: expected.schema.clone(),
                input_contract: current.semantic_input_contract.clone().unwrap_or_default(),
                embedder_model: current.embedder_model.clone(),
                embedder_url_hash: current.embedder_url_hash.clone(),
                dimension: current.embedder_dim,
                distance: current.embedder_distance.clone(),
            };
            compare_identity(&mut fields, &actual, &expected);
        } else {
            for identity in other_identities(root, &expected)? {
                match identity {
                    StoredIdentity::Known(actual) => {
                        compare_identity(&mut fields, &actual, &expected)
                    }
                    StoredIdentity::Opaque => {
                        fields.insert("checkpoint identity (model, address, dimension, distance or input contract)");
                    }
                }
            }
        }
        Ok(fields.into_iter().collect())
    }
}

fn compare_identity(
    fields: &mut BTreeSet<&'static str>,
    actual: &SourceDenseCheckpointHeader,
    expected: &SourceDenseCheckpointHeader,
) {
    for (name, differs) in [
        ("model", actual.embedder_model != expected.embedder_model),
        (
            "address",
            actual.embedder_url_hash != expected.embedder_url_hash,
        ),
        ("dimension", actual.dimension != expected.dimension),
        ("distance", actual.distance != expected.distance),
        (
            "input contract",
            actual.input_contract != expected.input_contract,
        ),
    ] {
        if differs {
            fields.insert(name);
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum PassageStatus {
    Ready(VectorLocation),
    Missing(MissingReason),
}

#[derive(Clone, Copy)]
pub(super) enum MissingReason {
    New,
    Changed,
    OtherEmbedder,
}

pub(super) struct VectorPlan {
    pub published: Option<PublishedRows>,
    pub passages: Vec<PassageStatus>,
    pub preserve: Vec<(CheckpointKey, usize)>,
}

impl VectorPlan {
    pub fn inspect(
        root: &Path,
        desired: &PreparedSemantic,
        chunks: &[SemanticPassage<'_>],
        unpublished: &BTreeSet<String>,
        checkpoint: &mut Checkpoint,
        other_embedder: bool,
        reuse_current: bool,
    ) -> Result<Self> {
        let published = if reuse_current {
            match PublishedRows::open(root, &desired.fingerprint, &desired.contract) {
                Ok(published) => published,
                Err(error) => {
                    eprintln!("aicx: cannot reuse CURRENT vectors: {error:#}");
                    None
                }
            }
        } else {
            None
        };
        let mut by_key = HashMap::new();
        let mut known_parents = HashSet::new();
        let mut preserve = Vec::new();
        let needed: HashSet<_> = chunks.iter().map(SemanticPassage::key).collect();
        if let Some(published) = &published {
            for row in 0..published.dense.count() {
                let Some((id, parent, hash)) = published.dense.semantic_row_identity(row)? else {
                    continue;
                };
                let key = CheckpointKey::new(&id, hash.to_hex().as_str());
                if needed.contains(&key) {
                    by_key.insert(key, row);
                } else if unpublished.contains(&parent)
                    && checkpoint_location(checkpoint, key)?.is_none()
                {
                    preserve.push((key, row));
                }
                known_parents.insert(parent);
            }
        }
        let locations = chunks
            .iter()
            .map(|passage| {
                let key = passage.key();
                let location = if let Some(&row) = by_key.get(&key) {
                    Some(VectorLocation::Published(row))
                } else {
                    checkpoint_location(checkpoint, key)?
                };
                if location.is_some() {
                    known_parents.insert(passage.parent.id.clone());
                }
                Ok(location)
            })
            .collect::<Result<Vec<_>>>()?;
        let passages = chunks
            .iter()
            .zip(locations)
            .map(|(passage, location)| {
                Ok(if let Some(location) = location {
                    PassageStatus::Ready(location)
                } else if other_embedder {
                    PassageStatus::Missing(MissingReason::OtherEmbedder)
                } else if known_parents.contains(&passage.parent.id)
                    || checkpoint.has_legacy_parent(&passage.parent.id)?
                {
                    PassageStatus::Missing(MissingReason::Changed)
                } else {
                    PassageStatus::Missing(MissingReason::New)
                })
            })
            .collect::<Result<_>>()?;
        Ok(Self {
            published,
            passages,
            preserve,
        })
    }

    pub fn missing_sessions(&self, chunks: &[SemanticPassage<'_>]) -> Vec<DenseMissingSession> {
        let mut counts = BTreeMap::new();
        for (passage, status) in chunks.iter().zip(&self.passages) {
            if let PassageStatus::Missing(_) = status {
                let (agent, id) = passage
                    .parent
                    .id
                    .split_once(':')
                    .unwrap_or(("", &passage.parent.id));
                *counts.entry((agent, id)).or_insert(0) += 1;
            }
        }
        counts
            .into_iter()
            .map(|((agent, id), passages)| DenseMissingSession {
                agent: agent.into(),
                session_id: id.into(),
                passages,
            })
            .collect()
    }
}

fn checkpoint_location(
    checkpoint: &mut Checkpoint,
    key: CheckpointKey,
) -> Result<Option<VectorLocation>> {
    Ok(if checkpoint.has_binary(key)? {
        Some(VectorLocation::Binary)
    } else if checkpoint.has_legacy(key)? {
        Some(VectorLocation::Legacy)
    } else {
        None
    })
}
