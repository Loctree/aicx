// Vibecrafted with AI Agents by Vetcoders (c)2024-2026 LibraxisAI
use thiserror::Error;

/// Errors that protect retrieval manifests and query-time compatibility.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum RetrieveError {
    #[error("dimension mismatch: expected {expected}, got {actual}")]
    DimMismatch { expected: usize, actual: usize },

    #[error("generation mismatch: lexical={lexical_gen}, dense={dense_gen}")]
    GenerationMismatch {
        lexical_gen: String,
        dense_gen: String,
    },

    #[error("dense count mismatch: expected {expected}, got {actual}")]
    DenseCountMismatch { expected: usize, actual: usize },

    #[error(
        "dense payload checksum mismatch: manifest={expected}, observed={actual}; generation was modified"
    )]
    DensePayloadModified { expected: String, actual: String },

    #[error("source chunk count mismatch: expected {expected}, got {actual}")]
    SourceChunkCountMismatch { expected: usize, actual: usize },

    #[error("lexical document count mismatch: expected {expected}, got {actual}")]
    LexicalDocCountMismatch { expected: usize, actual: usize },

    #[error("lexical commit mismatch: expected {expected}, got {actual}")]
    LexicalCommitMismatch { expected: String, actual: String },

    #[error("embedder model drift: manifest={manifest_model}, query={query_model}")]
    EmbedderModelDrift {
        manifest_model: String,
        query_model: String,
    },

    #[error("schema version unsupported: {0}")]
    SchemaVersionUnsupported(String),

    #[error(
        "lexical schema downgrade rejected: published={current}, incoming={incoming}, \
         incoming writer={writer}; a foreign or outdated writer tried to replace a newer \
         generation — machine-local index state is not shareable between hosts"
    )]
    LexicalSchemaDowngrade {
        current: String,
        incoming: String,
        writer: String,
    },

    #[error(
        "semantic downgrade rejected: published={current}, incoming={incoming}, \
         incoming writer={writer}; CURRENT retained with its existing corpus; \
         additions, edits, deletions and privacy changes are NOT published; \
         run `aicx index --semantic` to publish the new corpus with vectors"
    )]
    SemanticGenerationDowngrade {
        current: String,
        incoming: String,
        writer: String,
    },

    #[error(
        "lexical schema {index_schema} is newer than this binary's {binary_schema} \
         (index writer={writer}); upgrade aicx instead of rebuilding"
    )]
    LexicalSchemaTooNew {
        index_schema: String,
        binary_schema: String,
        writer: String,
    },

    #[error("source hash drift: manifest={manifest_hash}, observed={observed_hash}")]
    SourceHashDrift {
        manifest_hash: String,
        observed_hash: String,
    },

    /// The query text yielded no searchable terms, even after falling back
    /// from strict query syntax to literal analyzer tokens. A request
    /// problem, never index corruption. `detail` is the parser diagnostic,
    /// not the raw query text.
    #[error("invalid query: {detail}")]
    InvalidQuery { detail: String },
}

/// Manifest validation uses the same typed error family as retrieval.
pub type ManifestError = RetrieveError;
