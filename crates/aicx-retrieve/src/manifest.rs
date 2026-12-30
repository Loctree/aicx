// Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI
use std::fs;
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Component, Path};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::ManifestError;

/// Machine-readable description of the exact mmap dense artifact referenced by
/// `Manifest::dense_kind == "exact_mmap_v1"`.
///
/// The binary layout is little-endian and contiguous:
/// `header[128] | metadata_refs[count * 16] | vectors[count * dim * f32] |
/// metadata_json`. Each reference is `(offset: u64, len: u32, reserved: u32)`
/// relative to the metadata region. The header carries magic, schema version,
/// endian marker, dimension, distance, count, source BLAKE3 bytes, every region
/// offset/length, and the exact file length.
/// Canonical file name of the single dense vector payload inside a hybrid
/// generation directory. One generation materializes vectors exactly once,
/// into this artifact; the legacy `dense_brute_force.ndjson` twin is a
/// migration read input only and is never written by new builds.
pub const MMAP_DENSE_PAYLOAD_FILE_NAME: &str = "dense.exact_mmap_v1.bin";

/// Blake3 digest bytes of an observed source hash string. The hex form of the
/// returned bytes equals [`crate::source_hash_blake3`] for the same input, so
/// the manifest's `source_hash_blake3` field and the 32-byte source hash
/// embedded in the mmap dense payload share one derivation.
pub fn source_hash_bytes(observed_source_hash: &str) -> [u8; 32] {
    *blake3::hash(observed_source_hash.as_bytes()).as_bytes()
}

/// Decode a manifest `source_hash_blake3` hex string back into the 32-byte
/// form the mmap dense payload embeds. Fails closed on malformed input.
pub fn decode_source_hash_blake3(hex_hash: &str) -> Result<[u8; 32]> {
    let decoded = hex::decode(hex_hash)
        .with_context(|| format!("decode manifest source hash hex: {hex_hash}"))?;
    <[u8; 32]>::try_from(decoded.as_slice())
        .map_err(|_| anyhow::anyhow!("manifest source hash must be 32 bytes: {hex_hash}"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MmapDenseFormatSchema {
    pub schema: String,
    pub magic_ascii: String,
    pub byte_order: String,
    pub header_bytes: usize,
    pub metadata_reference_bytes: usize,
    pub vector_element: String,
    pub layout: String,
}

impl Default for MmapDenseFormatSchema {
    fn default() -> Self {
        Self {
            schema: "aicx.dense.exact_mmap.v1".to_string(),
            magic_ascii: "AICXDMM1".to_string(),
            byte_order: "little_endian".to_string(),
            header_bytes: 128,
            metadata_reference_bytes: 16,
            vector_element: "ieee754_f32".to_string(),
            layout: "header|metadata_refs|fixed_width_vectors|metadata_json".to_string(),
        }
    }
}

/// Crate version of this writer, stamped into every manifest it publishes.
pub const WRITER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Build identity for manifests written by this compilation unit. Release
/// pipelines export `AICX_BUILD_VERSION` (the same override the app's
/// `build.rs` honors), so binaries carry `<version>+g<sha>[.dirty]`; plain
/// library builds fall back to the crate version.
pub fn default_build_id() -> String {
    option_env!("AICX_BUILD_VERSION")
        .unwrap_or(WRITER_VERSION)
        .to_string()
}

/// Ordering key of a lexical schema tag or `lexical_commit_id`
/// (`tantivy_lexical_v3_folded_dictation` → `3`). `None` means the value
/// carries no comparable schema generation (legacy or synthetic ids); callers
/// must not treat that as either older or newer.
pub fn lexical_schema_generation(lexical_id: &str) -> Option<u32> {
    let rest = lexical_id.strip_prefix("tantivy_lexical_v")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!digits.is_empty()).then(|| digits.parse().ok())?
}

/// Retrieval build manifest for split lexical + dense index artifacts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema_version: String,
    pub generation_id: String,
    /// Version of the writer that built this generation. Empty on manifests
    /// written before provenance hardening.
    #[serde(default)]
    pub writer_version: String,
    /// Exact build identity of the writer (`<version>+g<sha>[.dirty]` when
    /// available). Empty on pre-provenance manifests.
    #[serde(default)]
    pub build_id: String,
    pub source_chunk_count: usize,
    pub source_hash_blake3: String,
    /// Complete embedding-input contract, absent on older generations.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub semantic_input_contract: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_policy_fingerprint: Option<String>,
    /// Integrity of the actual immutable dense payload, not just its header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dense_payload_blake3: Option<String>,
    /// Strong file identity sampled around a full writer-side validation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dense_payload_identity: Option<String>,
    pub embedder_model: String,
    pub embedder_url_hash: String,
    pub embedder_dim: usize,
    pub embedder_distance: String,
    pub dense_count: usize,
    pub dense_kind: String,
    pub lexical_commit_id: String,
    pub lexical_doc_count: usize,
    pub build_started_at: DateTime<Utc>,
    pub build_completed_at: DateTime<Utc>,
    pub build_wall_seconds: u64,
    pub fusion_algorithm: String,
    pub fusion_k: u32,
}

/// Result of a bounded `O(1)` dense payload inventory probe (no metadata scan,
/// no whole-file BLAKE3 hashing).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DensePayloadProbe {
    Built,
    NotBuilt,
    Unknown,
}

impl Manifest {
    /// Bounded `O(1)` fast-path inventory check using only manifest fields,
    /// the 128-byte mmap header, and the `dense_payload_identity` stat receipt.
    pub fn probe_dense_payload_fast(&self, generation_dir: &Path) -> DensePayloadProbe {
        use crate::{Distance, MMAP_DENSE_KIND, MmapDenseAdapter};
        if self.dense_kind == "optional_not_built" || self.dense_count == 0 {
            return DensePayloadProbe::NotBuilt;
        }
        if self.dense_kind != MMAP_DENSE_KIND
            || self.embedder_dim == 0
            || self.validate_against(self).is_err()
        {
            return DensePayloadProbe::Unknown;
        }
        let distance = match self.embedder_distance.as_str() {
            "cosine" => Distance::Cosine,
            "dot" => Distance::Dot,
            "euclidean" => Distance::Euclidean,
            _ => return DensePayloadProbe::Unknown,
        };
        let Ok(source_hash) = decode_source_hash_blake3(&self.source_hash_blake3) else {
            return DensePayloadProbe::Unknown;
        };
        let payload = generation_dir.join(MMAP_DENSE_PAYLOAD_FILE_NAME);
        match fs::symlink_metadata(&payload) {
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return DensePayloadProbe::NotBuilt;
            }
            Err(_) => return DensePayloadProbe::Unknown,
        }
        if MmapDenseAdapter::probe_header_bounded(
            &payload,
            self.embedder_dim,
            distance,
            self.dense_count,
            Some(source_hash),
        )
        .is_err()
        {
            return DensePayloadProbe::Unknown;
        }
        match self.matches_dense_payload_identity(generation_dir) {
            Ok(true) => DensePayloadProbe::Built,
            Ok(false) | Err(_) => DensePayloadProbe::Unknown,
        }
    }

    /// Open the actual dense payload bound to this manifest, rather than
    /// interpreting a nonzero count or a file name as a valid generation.
    pub fn open_dense_payload(&self, generation_dir: &Path) -> Result<crate::MmapDenseAdapter> {
        use crate::{DenseIndex, Distance, MMAP_DENSE_KIND, MmapDenseAdapter};
        self.validate_against(self)?;
        if self.dense_kind != MMAP_DENSE_KIND || self.dense_count == 0 || self.embedder_dim == 0 {
            anyhow::bail!(
                "generation {} has no supported dense payload",
                self.generation_id
            );
        }
        let distance = match self.embedder_distance.as_str() {
            "cosine" => Distance::Cosine,
            "dot" => Distance::Dot,
            "euclidean" => Distance::Euclidean,
            other => anyhow::bail!("unsupported dense distance: {other}"),
        };
        let payload = generation_dir.join(MMAP_DENSE_PAYLOAD_FILE_NAME);
        let verified = self.matches_dense_payload_identity(generation_dir)?;
        let dense = MmapDenseAdapter::open_bound(
            &payload,
            self.embedder_dim,
            distance,
            Some(decode_source_hash_blake3(&self.source_hash_blake3)?),
            verified,
        )?;
        if dense.count() != self.dense_count {
            return Err(crate::RetrieveError::DenseCountMismatch {
                expected: self.dense_count,
                actual: dense.count(),
            }
            .into());
        }
        if verified {
            anyhow::ensure!(
                self.matches_dense_payload_identity(generation_dir)?,
                "dense payload changed while opening"
            );
        } else {
            self.verify_dense_payload_checksum(generation_dir)?;
        }
        Ok(dense)
    }

    fn matches_dense_payload_identity(&self, generation_dir: &Path) -> Result<bool> {
        let Some(expected) = &self.dense_payload_identity else {
            return Ok(false);
        };
        if self.dense_payload_blake3.is_none() {
            return Ok(false);
        }
        let payload = generation_dir.join(MMAP_DENSE_PAYLOAD_FILE_NAME);
        let payload = validate_manifest_path(&payload)?;
        Ok(crate::file_integrity::file_identity_receipt(payload)?.as_ref() == Some(expected))
    }

    pub fn seal_dense_payload(&mut self, generation_dir: &Path) -> Result<()> {
        self.dense_payload_identity = None;
        let payload = generation_dir.join(MMAP_DENSE_PAYLOAD_FILE_NAME);
        let payload = validate_manifest_path(&payload)?;
        let before = crate::file_integrity::file_identity_receipt(payload)?;
        self.dense_payload_blake3 = Some(Self::dense_payload_checksum(generation_dir)?);
        if self.dense_count > 0 {
            self.open_dense_payload(generation_dir)?;
        }
        anyhow::ensure!(
            before == crate::file_integrity::file_identity_receipt(payload)?,
            "dense payload changed during publication"
        );
        self.dense_payload_identity = before;
        Ok(())
    }

    pub fn dense_payload_checksum(generation_dir: &Path) -> Result<String> {
        let payload = generation_dir.join(MMAP_DENSE_PAYLOAD_FILE_NAME);
        let payload = validate_manifest_path(&payload)?;
        Ok(hex::encode(crate::verified_file_digest(payload)?))
    }

    pub fn verify_dense_payload_checksum(&self, generation_dir: &Path) -> Result<()> {
        if let Some(expected) = &self.dense_payload_blake3 {
            if self.matches_dense_payload_identity(generation_dir)? {
                return Ok(());
            }
            let actual = Self::dense_payload_checksum(generation_dir)?;
            if *expected != actual {
                return Err(crate::RetrieveError::DensePayloadModified {
                    expected: expected.clone(),
                    actual,
                }
                .into());
            }
        }
        Ok(())
    }

    pub fn write_to_path(&self, path: &Path) -> Result<()> {
        Self::write_manifest(path, self)
    }

    /// Write source-writer metadata alongside the stable retrieval contract.
    pub fn write_extended_to_path(
        &self,
        path: &Path,
        extensions: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<()> {
        #[derive(Serialize)]
        struct Extended<'a> {
            #[serde(flatten)]
            manifest: &'a Manifest,
            #[serde(flatten)]
            extensions: &'a serde_json::Map<String, serde_json::Value>,
        }

        Self::write_manifest(
            path,
            &Extended {
                manifest: self,
                extensions,
            },
        )
    }

    fn write_manifest(path: &Path, body: &impl Serialize) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create manifest parent {}", parent.display()))?;
        }
        let mut tmp_path = path.to_path_buf();
        let tmp_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .map(|name| format!("{name}.tmp"))
            .unwrap_or_else(|| "manifest.json.tmp".to_string());
        tmp_path.set_file_name(tmp_name);

        let mut file = create_validated(&tmp_path)
            .with_context(|| format!("create tmp manifest {}", tmp_path.display()))?;
        serde_json::to_writer_pretty(&mut file, body).context("serialize retrieval manifest")?;
        file.write_all(b"\n")
            .with_context(|| format!("finish tmp manifest {}", tmp_path.display()))?;
        file.sync_all()
            .with_context(|| format!("sync tmp manifest {}", tmp_path.display()))?;
        drop(file);

        fs::rename(&tmp_path, path).with_context(|| {
            format!(
                "commit retrieval manifest: {} -> {}",
                tmp_path.display(),
                path.display()
            )
        })?;
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            fs::File::open(parent)?.sync_all()?;
        }
        Ok(())
    }

    pub fn read_from_path(path: &Path) -> Result<Manifest> {
        let bytes =
            read_validated(path).with_context(|| format!("read manifest {}", path.display()))?;
        serde_json::from_slice(&bytes).with_context(|| format!("parse manifest {}", path.display()))
    }

    pub fn fresh_generation_id() -> String {
        let mut bytes = [0u8; 4];
        rand::thread_rng().fill_bytes(&mut bytes);
        format!(
            "g-{}-{}",
            Self::now_utc().format("%Y-%m-%dT%H:%M:%SZ"),
            hex::encode(bytes)
        )
    }

    pub fn now_utc() -> DateTime<Utc> {
        Utc::now()
    }

    /// Human-readable writer identity for conflict messages. Manifests from
    /// before provenance hardening carry no identity and say so explicitly.
    pub fn writer_label(&self) -> String {
        match (
            self.writer_version.trim().is_empty(),
            self.build_id.trim().is_empty(),
        ) {
            (true, true) => "unknown (pre-provenance writer)".to_string(),
            (false, true) => self.writer_version.clone(),
            (true, false) => self.build_id.clone(),
            (false, false) => format!("{} ({})", self.writer_version, self.build_id),
        }
    }

    /// Reject schema drift between this published manifest and the reader's
    /// supported lexical schema tag. A provable downgrade (index older than
    /// the binary) and a provable too-new index both become typed conflicts
    /// naming the foreign writer; ids without a comparable generation fall
    /// through to the adapter's own fail-closed field checks.
    pub fn ensure_lexical_schema_supported(
        &self,
        binary_schema: &str,
    ) -> Result<(), ManifestError> {
        let Some(index_generation) = lexical_schema_generation(&self.lexical_commit_id) else {
            return Ok(());
        };
        let Some(binary_generation) = lexical_schema_generation(binary_schema) else {
            return Ok(());
        };
        if index_generation < binary_generation {
            return Err(ManifestError::LexicalSchemaDowngrade {
                current: binary_schema.to_string(),
                incoming: self.lexical_commit_id.clone(),
                writer: self.writer_label(),
            });
        }
        if index_generation > binary_generation {
            return Err(ManifestError::LexicalSchemaTooNew {
                index_schema: self.lexical_commit_id.clone(),
                binary_schema: binary_schema.to_string(),
                writer: self.writer_label(),
            });
        }
        Ok(())
    }

    /// Validate that two retrieval artifacts belong to the same generation.
    pub fn validate_against(&self, other: &Manifest) -> Result<(), ManifestError> {
        const SUPPORTED_SCHEMA_VERSIONS: &[&str] = &["2.0", "3.0"];

        if !SUPPORTED_SCHEMA_VERSIONS.contains(&self.schema_version.as_str()) {
            return Err(ManifestError::SchemaVersionUnsupported(
                self.schema_version.clone(),
            ));
        }

        if !SUPPORTED_SCHEMA_VERSIONS.contains(&other.schema_version.as_str()) {
            return Err(ManifestError::SchemaVersionUnsupported(
                other.schema_version.clone(),
            ));
        }
        for manifest in [self, other] {
            if manifest.schema_version == "3.0"
                && (manifest.semantic_input_contract.is_none()
                    || manifest.source_policy_fingerprint.is_none()
                    || manifest.dense_payload_blake3.is_none())
            {
                return Err(ManifestError::SchemaVersionUnsupported(
                    "3.0 requires complete semantic input, policy and payload integrity receipts"
                        .into(),
                ));
            }
        }

        if self.generation_id != other.generation_id {
            return Err(ManifestError::GenerationMismatch {
                lexical_gen: self.generation_id.clone(),
                dense_gen: other.generation_id.clone(),
            });
        }

        if self.source_chunk_count != other.source_chunk_count {
            return Err(ManifestError::SourceChunkCountMismatch {
                expected: self.source_chunk_count,
                actual: other.source_chunk_count,
            });
        }

        if self.embedder_url_hash != other.embedder_url_hash {
            return Err(ManifestError::EmbedderModelDrift {
                manifest_model: self.embedder_url_hash.clone(),
                query_model: other.embedder_url_hash.clone(),
            });
        }

        if self.embedder_dim != other.embedder_dim {
            return Err(ManifestError::DimMismatch {
                expected: self.embedder_dim,
                actual: other.embedder_dim,
            });
        }

        if self.embedder_model != other.embedder_model {
            return Err(ManifestError::EmbedderModelDrift {
                manifest_model: self.embedder_model.clone(),
                query_model: other.embedder_model.clone(),
            });
        }

        if self.source_hash_blake3 != other.source_hash_blake3 {
            return Err(ManifestError::SourceHashDrift {
                manifest_hash: self.source_hash_blake3.clone(),
                observed_hash: other.source_hash_blake3.clone(),
            });
        }

        if self.embedder_distance != other.embedder_distance {
            return Err(ManifestError::EmbedderModelDrift {
                manifest_model: self.embedder_distance.clone(),
                query_model: other.embedder_distance.clone(),
            });
        }

        if self.lexical_commit_id != other.lexical_commit_id {
            return Err(ManifestError::LexicalCommitMismatch {
                expected: self.lexical_commit_id.clone(),
                actual: other.lexical_commit_id.clone(),
            });
        }

        // Partial-build drift: artifacts that claim the same generation must
        // agree on payload kind and row counts, or an interrupted build could
        // masquerade as complete.
        if self.dense_kind != other.dense_kind {
            return Err(ManifestError::GenerationMismatch {
                lexical_gen: self.dense_kind.clone(),
                dense_gen: other.dense_kind.clone(),
            });
        }

        if self.dense_count != other.dense_count {
            return Err(ManifestError::DenseCountMismatch {
                expected: self.dense_count,
                actual: other.dense_count,
            });
        }

        if self.lexical_doc_count != other.lexical_doc_count {
            return Err(ManifestError::LexicalDocCountMismatch {
                expected: self.lexical_doc_count,
                actual: other.lexical_doc_count,
            });
        }

        Ok(())
    }
}

fn validate_manifest_path(path: &Path) -> Result<&Path> {
    let path_str = path.to_string_lossy();
    if path_str.contains('\0') || path_str.contains('\n') || path_str.contains('\r') {
        anyhow::bail!("invalid retrieval manifest path: {}", path.display());
    }
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        anyhow::bail!(
            "retrieval manifest path must not contain traversal components: {}",
            path.display()
        );
    }
    Ok(path)
}

fn create_validated(path: &Path) -> Result<File> {
    let path = validate_manifest_path(path)?;
    fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(path)
        .with_context(|| format!("create {}", path.display()))
}

fn read_validated(path: &Path) -> Result<Vec<u8>> {
    let path = validate_manifest_path(path)?;
    let mut bytes = Vec::new();
    let mut file = fs::OpenOptions::new()
        .read(true)
        .open(path)
        .with_context(|| format!("open {}", path.display()))?;
    file.read_to_end(&mut bytes)
        .with_context(|| format!("read {}", path.display()))?;
    Ok(bytes)
}
