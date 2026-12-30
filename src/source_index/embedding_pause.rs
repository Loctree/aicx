use super::*;

/// A missing passage is reported by its session identity and count only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DenseMissingSession {
    pub agent: String,
    pub session_id: String,
    pub passages: usize,
}

/// Source-writer metadata in the generation manifest. Retrieval readers
/// ignore this optional field; the source writer reads it before embedding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EmbeddingPause {
    pub input_byte_budget: usize,
    pub missing_sessions: Vec<DenseMissingSession>,
}

impl EmbeddingPause {
    /// Allow for outer manifest fields and indentation when this receipt is
    /// nested in the retrieval manifest.
    pub(crate) fn estimated_manifest_bytes(&self) -> Result<u64> {
        let compact = serde_json::to_vec(self)?.len() as u64;
        Ok(compact.saturating_mul(2).saturating_add(4096))
    }
}

pub(crate) fn read_embedding_pause(path: &Path) -> Result<Option<EmbeddingPause>> {
    let bytes = crate::sanitize::read_to_string_validated(path)?;
    parse_embedding_pause(bytes.as_bytes())
        .with_context(|| format!("read embedding pause from {}", path.display()))
}

pub(super) fn parse_embedding_pause(bytes: &[u8]) -> Result<Option<EmbeddingPause>> {
    #[derive(Deserialize)]
    struct Extension {
        embedding_pause: Option<EmbeddingPause>,
    }

    Ok(serde_json::from_slice::<Extension>(bytes)?.embedding_pause)
}

pub(crate) fn current_embedding_pause(home: &Path) -> Result<Option<EmbeddingPause>> {
    let root = crate::vector_index::hybrid_root_dir_at(home, None)?;
    let pin = crate::vector_index::pin_current(&root)?;
    let path = pin.join("manifest.json");
    if path.try_exists()? {
        read_embedding_pause(&path)
    } else {
        Ok(None)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SemanticPreview {
    pub passages: usize,
    pub ready: usize,
    pub missing_new: usize,
    pub missing_changed: usize,
    pub missing_other_embedder: usize,
    pub missing_text_bytes: u64,
    pub bytes_required: u64,
    pub bytes_available: u64,
    pub model: String,
    pub dimension: usize,
    pub destination: String,
}
