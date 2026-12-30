//! Reusable local embedding providers for AICX and rust-memex.
//!
//! The first production backend is GGUF through llama.cpp. Models are resolved
//! from an explicit path or from the local HuggingFace cache; this crate never
//! performs network downloads on its own.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use std::fmt;
use std::path::PathBuf;

use anyhow::{Result, anyhow};
use serde::Deserialize;

pub mod cloud;
mod config;
pub mod hf_cache;

#[cfg(feature = "gguf")]
mod gguf;

#[cfg(feature = "cloud")]
pub use cloud::CloudEmbeddingProvider;
pub use cloud::{
    CloudEmbeddingConfig, DEFAULT_CLOUD_DIMENSION, DEFAULT_CLOUD_EMBED_BATCH, DEFAULT_TIMEOUT_SECS,
};

/// Maximum input byte length any embedder backend will accept. Inputs
/// over this size short-circuit with a structured error before the embedder
/// touches the tokenizer, HTTP body, or local context. 32 KiB is large
/// enough for any sane prefix slice yet small enough to keep cloud POSTs
/// snappy and prevent runaway local tokenization.
pub const MAX_EMBED_INPUT_BYTES: usize = 32 * 1024;
const MAX_INDEX_PASSAGE_BYTES: usize = 4_096;

/// Caller input rejected before backend execution; this is not a backend outage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddingInputError {
    Empty,
    ByteLimit { actual: usize, limit: usize },
    TokenLimit { actual: usize, limit: usize },
    Nul,
    NoTokens,
}

impl fmt::Display for EmbeddingInputError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => {
                f.write_str("embedder input is empty or whitespace-only; supply a non-empty query")
            }
            Self::ByteLimit { actual, limit } => write!(
                f,
                "embedder input {actual} bytes exceeds {limit} byte budget; shorten the input"
            ),
            Self::TokenLimit { actual, limit } => write!(
                f,
                "GGUF input has {actual} tokens, limit {limit}; split the document into smaller passages or shorten the query"
            ),
            Self::Nul => f.write_str("text contains a NUL byte"),
            Self::NoTokens => f.write_str("tokenizer returned an empty sequence"),
        }
    }
}
impl std::error::Error for EmbeddingInputError {}

/// Reject empty / whitespace-only or oversized input without truncation.
/// Cloud and GGUF backends preserve this typed error through their context.
pub fn enforce_embed_input_budget(text: &str) -> Result<&str> {
    if text.trim().is_empty() {
        return Err(EmbeddingInputError::Empty.into());
    }
    if text.len() > MAX_EMBED_INPUT_BYTES {
        return Err(EmbeddingInputError::ByteLimit {
            actual: text.len(),
            limit: MAX_EMBED_INPUT_BYTES,
        }
        .into());
    }
    Ok(text)
}
pub use config::{
    ConfigSource, DEFAULT_BASE_FILENAME, DEFAULT_BASE_REPO, DEFAULT_DEV_FILENAME, DEFAULT_DEV_REPO,
    DEFAULT_LARGE_FILENAME, DEFAULT_LARGE_REPO, DEFAULT_MAX_FILENAME, DEFAULT_MAX_REPO,
    DEFAULT_PREMIUM_FILENAME, DEFAULT_PREMIUM_REPO, config_search_paths,
    config_search_paths_with_source, effective_config_source, find_cached_model_file, profile_spec,
};

/// Backend preference from config/env.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BackendPreference {
    /// Let the crate choose the strongest compiled local backend.
    Auto,
    /// Cloud HTTP embedder (OpenAI-compatible `/v1/embeddings`). The
    /// Vetcoders default for zero-install operator workflows; the actual
    /// `[embedder.cloud]` section in config supplies URL + model + key.
    Cloud,
    /// GGUF through llama.cpp. The first-choice local backend for
    /// offline / dev workstations.
    #[default]
    Gguf,
    /// Legacy Candle/BERT selector retained only for clear diagnostics.
    Candle,
}

impl BackendPreference {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "auto" => Some(Self::Auto),
            "cloud" | "http" | "openai" | "openai-compat" => Some(Self::Cloud),
            "gguf" | "llama" | "llama.cpp" | "llamacpp" => Some(Self::Gguf),
            "candle" | "bert" | "safetensors" => Some(Self::Candle),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cloud => "cloud",
            Self::Gguf => "gguf",
            Self::Candle => "candle",
        }
    }
}

impl fmt::Display for BackendPreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Operator-facing profile for the local embedder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EmbeddingProfile {
    /// Portable F2LLM 0.6B Q4_K_M, roughly 397 MB.
    #[default]
    #[serde(alias = "0.6b", alias = "0.6B", alias = "f2llm-0.6b")]
    Base,
    /// Workstation F2LLM 1.7B Q4_K_M, roughly 1.1 GB.
    #[serde(alias = "1.7b", alias = "1.7B", alias = "f2llm-1.7b")]
    Dev,
    /// Stronger 1.7B Q6_K, roughly 1.4 GB. Heavy retrieval should still live
    /// in rust-memex/Roost when operators need the full retrieval plane.
    #[serde(alias = "1.7b-q6", alias = "1.7B-Q6")]
    Premium,
    /// F2LLM 4B Q4_K_M, 2560 dimensions, roughly 2.5 GB.
    #[serde(alias = "4b", alias = "4B", alias = "pro", alias = "f2llm-4b")]
    Large,
    /// F2LLM 8B Q4_K_M, 4096 dimensions, roughly 4.9 GB.
    #[serde(alias = "8b", alias = "8B", alias = "ultra", alias = "f2llm-8b")]
    Max,
}

impl EmbeddingProfile {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" => None,
            "base" | "default" | "portable" | "0.6b" | "f2llm-0.6b" => Some(Self::Base),
            "dev" | "workstation" | "1.7b" | "f2llm-1.7b" => Some(Self::Dev),
            "premium" | "strong" | "heavy" | "1.7b-q6" => Some(Self::Premium),
            "large" | "pro" | "4b" | "f2llm-4b" => Some(Self::Large),
            "max" | "ultra" | "8b" | "f2llm-8b" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Base => "base",
            Self::Dev => "dev",
            Self::Premium => "premium",
            Self::Large => "large",
            Self::Max => "max",
        }
    }
}

impl fmt::Display for EmbeddingProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for EmbeddingProfile {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        Self::parse(raw).ok_or_else(|| anyhow!("unknown embedding profile: {raw}"))
    }
}

/// Resolved model preset metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmbeddingProfileSpec {
    pub profile: EmbeddingProfile,
    pub repo: &'static str,
    pub filename: &'static str,
    /// Preset name. Runtime model identity also includes the actual source path.
    pub model_id: &'static str,
    pub dimension_hint: usize,
    pub approx_size: &'static str,
    pub description: &'static str,
}

/// Runtime configuration for local embeddings.
#[derive(Debug, Clone)]
pub struct EmbeddingConfig {
    /// Backend selection. Defaults to GGUF as the first-choice local path.
    pub backend: BackendPreference,
    /// Profile used when repo/filename are not explicitly pinned.
    pub profile: EmbeddingProfile,
    /// HuggingFace repo override. For GGUF this should point at a GGUF repo.
    pub repo: Option<String>,
    /// Exact model file inside the repo/snapshot, e.g. `*.Q4_K_M.gguf`.
    pub filename: Option<String>,
    /// Explicit model file or directory. A file wins over repo lookup.
    pub model_path: Option<PathBuf>,
    /// Max tokens submitted per text.
    pub max_length: Option<usize>,
    /// llama.cpp context thread count.
    pub threads: Option<i32>,
    /// Number of layers to offload when the build/backend supports it.
    pub gpu_layers: Option<u32>,
    /// Compatibility knob for older configs; GGUF builds do not embed by default.
    pub prefer_embedded: bool,
    /// Cloud HTTP embedder configuration. Populated from
    /// `[embedder.cloud]` in `~/.aicx/config.toml`. Only consulted when
    /// `backend == Cloud` (or `Auto` without a hydrated GGUF model).
    pub cloud: Option<CloudEmbeddingConfig>,
}

impl Default for EmbeddingConfig {
    fn default() -> Self {
        Self {
            backend: BackendPreference::Gguf,
            profile: EmbeddingProfile::Base,
            repo: None,
            filename: None,
            model_path: None,
            max_length: Some(512),
            threads: None,
            gpu_layers: None,
            prefer_embedded: false,
            cloud: None,
        }
    }
}

impl EmbeddingConfig {
    /// Load config from `~/.aicx/embedder.toml` / env with env taking priority.
    pub fn from_env() -> Self {
        config::load_from_env()
    }

    pub fn with_profile(mut self, profile: EmbeddingProfile) -> Self {
        self.profile = profile;
        self
    }

    pub fn with_model_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.model_path = Some(path.into());
        self
    }

    pub fn with_max_length(mut self, max_length: usize) -> Self {
        self.max_length = Some(max_length);
        self
    }

    pub fn resolved_model(&self) -> ResolvedEmbeddingModel {
        config::resolve_model(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedEmbeddingModel {
    pub profile: EmbeddingProfile,
    pub repo: String,
    pub filename: String,
    pub dimension_hint: usize,
    pub approx_size: String,
    pub from_legacy_repo: bool,
}

/// Where the live embedder weights came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeEmbeddingSource {
    /// Weights were loaded from a local HF cache snapshot.
    HfCache {
        repo: String,
        filename: String,
        path: PathBuf,
    },
    /// Explicit operator-specified model file.
    ExplicitPath(PathBuf),
    /// Remote or local HTTP endpoint for cloud-compatible embeddings.
    CloudEndpoint(String),
}

impl NativeEmbeddingSource {
    pub fn repo(&self) -> &str {
        match self {
            Self::HfCache { repo, .. } => repo,
            Self::ExplicitPath(_) => "<explicit-path>",
            Self::CloudEndpoint(_) => "<cloud-endpoint>",
        }
    }

    pub fn path(&self) -> &std::path::Path {
        match self {
            Self::HfCache { path, .. } => path,
            Self::ExplicitPath(path) => path,
            Self::CloudEndpoint(_) => std::path::Path::new(""),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingModelInfo {
    pub model_id: String,
    pub dimension: usize,
    pub backend: String,
    pub profile: EmbeddingProfile,
    pub source: NativeEmbeddingSource,
}

/// Minimal provider surface rust-memex can adapt without inheriting AICX.
pub trait LocalEmbeddingProvider: Send {
    fn info(&self) -> &EmbeddingModelInfo;

    fn input_byte_budget(&self) -> usize {
        MAX_EMBED_INPUT_BYTES
    }

    fn embed_batch(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>>;

    /// Index builders can wait for an unavailable remote embedder. Local
    /// providers do not have a transport to retry.
    fn embed_batch_for_index(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.embed_batch(texts)
    }

    fn embed(&mut self, text: &str) -> Result<Vec<f32>> {
        self.embed_batch(&[text.to_string()])?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("no embedding generated"))
    }
}

/// Resolve the per-request embedding batch size from config + env.
///
/// Precedence (highest wins): `AICX_EMBED_BATCH` env override →
/// `[embedder.cloud] batch_size` (cloud backend only) →
/// [`DEFAULT_CLOUD_EMBED_BATCH`] for cloud / `1` for every other backend.
/// The result is clamped to `>= 1` so a bogus `0` degrades to serial
/// embedding instead of an empty-batch loop.
///
/// GGUF defaults to `1` on purpose: its `embed_batch` sizes a llama.cpp
/// context to the batch's total token count, so a large default batch
/// would inflate local memory on workstation builds. Operators who want
/// GGUF batching opt in explicitly via `AICX_EMBED_BATCH`.
fn resolve_embed_batch_size(config: &EmbeddingConfig, resolved_backend: &str) -> usize {
    let default = if resolved_backend == "cloud" {
        config
            .cloud
            .as_ref()
            .and_then(|cloud| cloud.batch_size)
            .unwrap_or(DEFAULT_CLOUD_EMBED_BATCH)
    } else {
        1
    };
    std::env::var("AICX_EMBED_BATCH")
        .ok()
        .and_then(|raw| raw.trim().parse::<usize>().ok())
        .unwrap_or(default)
        .max(1)
}

/// Stateful local embedding engine. This hides the concrete backend.
pub struct EmbeddingEngine {
    inner: Box<dyn LocalEmbeddingProvider>,
    /// Chunk texts embedded per `embed_batch` call the index builder
    /// should target. Resolved once at construction from config + env
    /// (see [`resolve_embed_batch_size`]); `1` means serial embedding.
    batch_size: usize,
}

impl EmbeddingEngine {
    pub fn new() -> Result<Self> {
        Self::with_config(EmbeddingConfig::from_env())
    }

    pub fn with_config(config: EmbeddingConfig) -> Result<Self> {
        let mut engine = Self::build_backend(config.clone())?;
        let backend = engine.info().backend.clone();
        engine.batch_size = resolve_embed_batch_size(&config, &backend);
        Ok(engine)
    }

    /// Recommended number of chunk texts to hand a single `embed_batch`
    /// call during an index build. `1` for serial (GGUF default, or a
    /// cloud config that pins it); higher collapses per-request latency.
    pub fn embed_batch_size(&self) -> usize {
        self.batch_size
    }

    /// Conservative UTF-8 byte budget for complete document passages. Native
    /// providers reserve room for special tokens; no backend may silently
    /// discard the end of a passage supplied by the indexer.
    pub fn input_byte_budget(&self) -> usize {
        self.inner.input_byte_budget().min(MAX_INDEX_PASSAGE_BYTES)
    }

    /// Describe a cloud backend without looking up a key, opening an HTTP
    /// client or loading a GGUF model. Auto may still choose a local model.
    pub fn offline_cloud_identity(
        config: &EmbeddingConfig,
    ) -> Result<Option<(EmbeddingModelInfo, usize, String)>> {
        #[cfg(feature = "cloud")]
        {
            if !matches!(
                config.backend,
                BackendPreference::Cloud | BackendPreference::Auto
            ) {
                return Ok(None);
            }
            #[cfg(feature = "gguf")]
            if config.backend == BackendPreference::Auto
                && gguf::resolve_model_path(config, &config.resolved_model()).is_ok()
            {
                return Ok(None);
            }
            if let Some(cloud) = &config.cloud {
                cloud.validate()?;
                return Ok(Some((
                    cloud.model_info(),
                    MAX_INDEX_PASSAGE_BYTES.min(MAX_EMBED_INPUT_BYTES),
                    cloud.destination()?,
                )));
            }
        }
        #[cfg(not(feature = "cloud"))]
        let _ = config;
        Ok(None)
    }

    fn build_backend(config: EmbeddingConfig) -> Result<Self> {
        match config.backend {
            BackendPreference::Cloud => Self::with_cloud(config),
            BackendPreference::Gguf => Self::with_gguf(config),
            // `backend = "auto"` prefers the local GGUF backend; on
            // failure (model not hydrated, feature missing, …) falls back
            // to the cloud backend if a `[embedder.cloud]` section is
            // configured. Operators get usable retrieval on a fresh machine
            // before they finish downloading the local weights.
            BackendPreference::Auto => {
                let cloud_available = config.cloud.is_some();
                let cloud_fallback = config.clone();
                match Self::with_gguf(config) {
                    Ok(engine) => Ok(engine),
                    Err(gguf_err) if cloud_available => match Self::with_cloud(cloud_fallback) {
                        Ok(engine) => Ok(engine),
                        Err(cloud_err) => Err(anyhow!(
                            "embedder=auto: failed GGUF ({gguf_err}); cloud fallback also failed: {cloud_err}"
                        )),
                    },
                    Err(gguf_err) => Err(anyhow!(
                        "embedder=auto: failed GGUF ({gguf_err}); no [embedder.cloud] section configured for cloud fallback"
                    )),
                }
            }
            BackendPreference::Candle => Err(anyhow!(
                "Candle/BERT native embedding is no longer the first-choice AICX backend. \
                 Set backend=\"gguf\" or backend=\"cloud\", or use an older build that \
                 explicitly enabled the legacy Candle path."
            )),
        }
    }

    #[cfg(feature = "cloud")]
    fn with_cloud(config: EmbeddingConfig) -> Result<Self> {
        let cloud_cfg = config.cloud.clone().ok_or_else(|| {
            anyhow!(
                "backend=\"cloud\" but no [embedder.cloud] section in config; \
                 add url + model + api_key_env to ~/.aicx/config.toml"
            )
        })?;
        Ok(Self {
            inner: Box::new(cloud::CloudEmbeddingProvider::new(cloud_cfg)?),
            // Overwritten by `with_config` once the backend is known.
            batch_size: 1,
        })
    }

    #[cfg(not(feature = "cloud"))]
    fn with_cloud(_config: EmbeddingConfig) -> Result<Self> {
        Err(anyhow!(
            "AICX cloud embedder is not compiled in. Rebuild with feature `cloud` \
             (or AICX feature `cloud-embedder`)."
        ))
    }

    #[cfg(feature = "gguf")]
    fn with_gguf(config: EmbeddingConfig) -> Result<Self> {
        Ok(Self {
            inner: Box::new(gguf::GgufEmbeddingProvider::with_config(config)?),
            // Overwritten by `with_config` once the backend is known.
            batch_size: 1,
        })
    }

    #[cfg(not(feature = "gguf"))]
    fn with_gguf(_config: EmbeddingConfig) -> Result<Self> {
        Err(anyhow!(
            "AICX local GGUF embedder is not compiled in. Rebuild with feature `gguf` \
             (or AICX feature `native-embedder`)."
        ))
    }

    pub fn info(&self) -> &EmbeddingModelInfo {
        self.inner.info()
    }

    pub fn dimension(&self) -> usize {
        self.info().dimension
    }

    pub fn source(&self) -> &NativeEmbeddingSource {
        &self.info().source
    }

    pub fn embed(&mut self, text: &str) -> Result<Vec<f32>> {
        self.embed_batch(&[text])?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow!("no embedding generated"))
    }

    pub fn embed_batch<T: AsRef<str>>(&mut self, texts: &[T]) -> Result<Vec<Vec<f32>>> {
        self.embed_batch_checked(texts, false)
    }

    /// Embed the current index batch, waiting for transient cloud outages.
    pub fn embed_batch_for_index<T: AsRef<str>>(&mut self, texts: &[T]) -> Result<Vec<Vec<f32>>> {
        self.embed_batch_checked(texts, true)
    }

    fn embed_batch_checked<T: AsRef<str>>(
        &mut self,
        texts: &[T],
        for_index: bool,
    ) -> Result<Vec<Vec<f32>>> {
        let owned: Vec<String> = texts.iter().map(|text| text.as_ref().to_string()).collect();
        let vectors = if for_index {
            self.inner.embed_batch_for_index(&owned)?
        } else {
            self.inner.embed_batch(&owned)?
        };
        validate_embedding_batch(&vectors, owned.len(), self.dimension())?;
        Ok(vectors)
    }

    pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
        similarity(a, b)
    }
}

/// Validate provider output before it can become an index generation or query.
/// Counting rows alone accepts malformed, non-finite and zero-norm vectors.
pub fn validate_embedding_batch(
    vectors: &[Vec<f32>],
    expected_rows: usize,
    dimension: usize,
) -> Result<()> {
    if dimension == 0 || vectors.len() != expected_rows {
        return Err(anyhow!(
            "invalid embedding batch: expected {expected_rows} rows of nonzero dimension {dimension}, got {} rows",
            vectors.len()
        ));
    }
    for (row, vector) in vectors.iter().enumerate() {
        if vector.len() != dimension {
            return Err(anyhow!(
                "embedding row {row}: expected dimension {dimension}, got {}",
                vector.len()
            ));
        }
        if vector.iter().any(|value| !value.is_finite())
            || !vector.iter().any(|value| *value != 0.0)
        {
            return Err(anyhow!(
                "embedding row {row} must be finite and have nonzero norm"
            ));
        }
    }
    Ok(())
}

pub fn similarity(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }

    let dot: f32 = a.iter().zip(b.iter()).map(|(x, y)| x * y).sum();
    let norm_a: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let norm_b: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();

    if norm_a == 0.0 || norm_b == 0.0 {
        return 0.0;
    }

    dot / (norm_a * norm_b)
}

pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in v {
            *value /= norm;
        }
    }
}

#[derive(Debug, Default, Deserialize, Clone)]
struct NativeEmbedderConfigFile {
    #[serde(default)]
    native_embedder: Option<NativeEmbedderConfigSection>,
    #[serde(default)]
    embedder: Option<NativeEmbedderConfigSection>,
    #[serde(flatten)]
    top_level: NativeEmbedderConfigSection,
}

#[derive(Debug, Default, Deserialize, Clone)]
struct NativeEmbedderConfigSection {
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    profile: Option<String>,
    #[serde(default)]
    repo: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    file: Option<String>,
    #[serde(default)]
    path: Option<PathBuf>,
    #[serde(default)]
    prefer_embedded: Option<bool>,
    #[serde(default)]
    max_length: Option<usize>,
    #[serde(default)]
    threads: Option<i32>,
    #[serde(default)]
    gpu_layers: Option<u32>,
    /// Nested `[embedder.cloud]` (or `[native_embedder.cloud]`) section.
    /// Populated when the operator selects the cloud backend.
    #[serde(default)]
    cloud: Option<CloudEmbeddingConfig>,
}

impl NativeEmbedderConfigSection {
    fn merge_from(&mut self, other: Self) {
        if other.backend.is_some() {
            self.backend = other.backend;
        }
        if other.profile.is_some() {
            self.profile = other.profile;
        }
        if other.repo.is_some() {
            self.repo = other.repo;
        }
        if other.filename.is_some() {
            self.filename = other.filename;
        }
        if other.file.is_some() {
            self.file = other.file;
        }
        if other.path.is_some() {
            self.path = other.path;
        }
        if other.prefer_embedded.is_some() {
            self.prefer_embedded = other.prefer_embedded;
        }
        if other.max_length.is_some() {
            self.max_length = other.max_length;
        }
        if other.threads.is_some() {
            self.threads = other.threads;
        }
        if other.gpu_layers.is_some() {
            self.gpu_layers = other.gpu_layers;
        }
        if other.cloud.is_some() {
            self.cloud = other.cloud;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_and_max_profile_aliases_resolve_to_4b_and_8b_presets() {
        for alias in ["large", "pro", "4b", "4B", "f2llm-4b", " LARGE "] {
            assert_eq!(
                EmbeddingProfile::parse(alias),
                Some(EmbeddingProfile::Large)
            );
            assert_eq!(
                alias.parse::<EmbeddingProfile>().unwrap(),
                EmbeddingProfile::Large
            );
        }
        assert_eq!(EmbeddingProfile::Large.to_string(), "large");
        let cfg_4b = EmbeddingConfig::default().with_profile(EmbeddingProfile::Large);
        let resolved_4b = cfg_4b.resolved_model();
        assert_eq!(resolved_4b.profile, EmbeddingProfile::Large);
        assert_eq!(resolved_4b.repo, "Codefuse-AI/F2LLM-v2-4B-GGUF");
        assert_eq!(resolved_4b.filename, "F2LLM-v2-4B.Q4_K_M.gguf");
        assert_eq!(resolved_4b.dimension_hint, 2560);
        assert_eq!(resolved_4b.approx_size, "~2.5 GB");
        assert_eq!(
            profile_spec(EmbeddingProfile::Large).model_id,
            "F2LLM-v2-4B-Q4_K_M"
        );

        for alias in ["max", "ultra", "8b", "8B", "f2llm-8b", " MAX "] {
            assert_eq!(EmbeddingProfile::parse(alias), Some(EmbeddingProfile::Max));
            assert_eq!(
                alias.parse::<EmbeddingProfile>().unwrap(),
                EmbeddingProfile::Max
            );
        }
        assert!("unknown".parse::<EmbeddingProfile>().is_err());
        assert_eq!(EmbeddingProfile::Max.to_string(), "max");
        let cfg = EmbeddingConfig::default().with_profile(EmbeddingProfile::Max);
        let resolved = cfg.resolved_model();
        assert_eq!(resolved.profile, EmbeddingProfile::Max);
        assert_eq!(resolved.repo, "Codefuse-AI/F2LLM-v2-8B-GGUF");
        assert_eq!(resolved.filename, "F2LLM-v2-8B.Q4_K_M.gguf");
        assert_eq!(resolved.dimension_hint, 4096);
        assert_eq!(resolved.approx_size, "~4.9 GB");
        assert_eq!(
            profile_spec(EmbeddingProfile::Max).model_id,
            "F2LLM-v2-8B-Q4_K_M"
        );
    }

    #[test]
    fn large_and_max_profiles_deserialize_from_serde_and_native_config() {
        #[derive(Deserialize)]
        struct ProfileConfig {
            profile: EmbeddingProfile,
        }
        for alias in ["large", "pro", "4b", "4B", "f2llm-4b"] {
            let text = format!("profile = {alias:?}");
            let typed: ProfileConfig = toml::from_str(&text).unwrap();
            assert_eq!(typed.profile, EmbeddingProfile::Large);
            let file: NativeEmbedderConfigFile = toml::from_str(&text).unwrap();
            assert_eq!(
                file.top_level
                    .profile
                    .as_deref()
                    .and_then(EmbeddingProfile::parse),
                Some(EmbeddingProfile::Large)
            );
        }
        for alias in ["max", "ultra", "8b", "8B", "f2llm-8b"] {
            let text = format!("profile = {alias:?}");
            let typed: ProfileConfig = toml::from_str(&text).unwrap();
            assert_eq!(typed.profile, EmbeddingProfile::Max);
            let file: NativeEmbedderConfigFile = toml::from_str(&text).unwrap();
            assert_eq!(
                file.top_level
                    .profile
                    .as_deref()
                    .and_then(EmbeddingProfile::parse),
                Some(EmbeddingProfile::Max)
            );
        }
    }

    #[test]
    fn malformed_provider_output_never_reaches_generation_or_query() {
        assert!(validate_embedding_batch(&[vec![1.0, 0.0]], 1, 2).is_ok());
        for (vectors, rows, dim) in [
            (vec![], 1, 2),
            (vec![vec![1.0]], 1, 2),
            (vec![vec![]], 1, 0),
            (vec![vec![f32::NAN, 1.0]], 1, 2),
            (vec![vec![f32::INFINITY, 1.0]], 1, 2),
            (vec![vec![0.0, 0.0]], 1, 2),
        ] {
            assert!(validate_embedding_batch(&vectors, rows, dim).is_err());
        }
    }

    #[test]
    fn similarity_identical_vectors() {
        let v = vec![1.0f32, 0.0, 0.0];
        assert!((similarity(&v, &v) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn enforce_embed_input_budget_rejects_empty_and_whitespace() {
        assert!(enforce_embed_input_budget("").is_err());
        assert!(enforce_embed_input_budget("   \n\t  ").is_err());
    }

    #[test]
    fn enforce_embed_input_budget_rejects_inputs_over_32kib() {
        let big = "x".repeat(MAX_EMBED_INPUT_BYTES + 1);
        let err = enforce_embed_input_budget(&big)
            .expect_err("input above the 32 KiB cap must be rejected");
        assert!(matches!(err.downcast_ref::<EmbeddingInputError>(),
            Some(EmbeddingInputError::ByteLimit { actual, limit })
            if *actual == MAX_EMBED_INPUT_BYTES + 1 && *limit == MAX_EMBED_INPUT_BYTES));
        let msg = err.to_string();
        assert!(
            msg.contains("exceeds"),
            "error must reference budget breach: {msg}"
        );
    }

    #[test]
    fn enforce_embed_input_budget_accepts_normal_query_and_exact_limit() {
        assert_eq!(
            enforce_embed_input_budget("how does the noise filter work").unwrap(),
            "how does the noise filter work"
        );
        let exact = "x".repeat(MAX_EMBED_INPUT_BYTES);
        assert!(
            enforce_embed_input_budget(&exact).is_ok(),
            "input exactly at the cap must be accepted"
        );
    }

    #[test]
    fn similarity_length_mismatch_is_zero() {
        assert_eq!(similarity(&[1.0, 0.0], &[1.0, 0.0, 0.0]), 0.0);
    }

    // `AICX_EMBED_BATCH` is process-global; serialize the resolver tests
    // that mutate it so they stay correct under `cargo test` parallelism
    // (mirrors the AICX_HOME_ENV_LOCK pattern used elsewhere in the tree).
    static EMBED_BATCH_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// RAII guard: set (or clear) `AICX_EMBED_BATCH` for the test body and
    /// restore the prior value on drop so tests never leak env state into
    /// each other.
    struct BatchEnvGuard {
        prior: Option<String>,
    }

    impl BatchEnvGuard {
        fn set(value: Option<&str>) -> Self {
            let prior = std::env::var("AICX_EMBED_BATCH").ok();
            match value {
                Some(v) => unsafe { std::env::set_var("AICX_EMBED_BATCH", v) },
                None => unsafe { std::env::remove_var("AICX_EMBED_BATCH") },
            }
            Self { prior }
        }
    }

    impl Drop for BatchEnvGuard {
        fn drop(&mut self) {
            match &self.prior {
                Some(v) => unsafe { std::env::set_var("AICX_EMBED_BATCH", v) },
                None => unsafe { std::env::remove_var("AICX_EMBED_BATCH") },
            }
        }
    }

    fn cloud_config_with_batch(batch: Option<usize>) -> EmbeddingConfig {
        EmbeddingConfig {
            backend: BackendPreference::Cloud,
            cloud: Some(CloudEmbeddingConfig {
                url: "http://127.0.0.1:11434/v1/embeddings".to_string(),
                model: "qwen3-embedding".to_string(),
                batch_size: batch,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn embed_batch_size_cloud_defaults_to_sixteen() {
        let _lock = EMBED_BATCH_ENV_LOCK.lock().expect("env lock");
        let _env = BatchEnvGuard::set(None);
        let cfg = cloud_config_with_batch(None);
        assert_eq!(
            resolve_embed_batch_size(&cfg, "cloud"),
            DEFAULT_CLOUD_EMBED_BATCH
        );
    }

    #[test]
    fn embed_batch_size_cloud_config_value_wins_over_default() {
        let _lock = EMBED_BATCH_ENV_LOCK.lock().expect("env lock");
        let _env = BatchEnvGuard::set(None);
        let cfg = cloud_config_with_batch(Some(8));
        assert_eq!(resolve_embed_batch_size(&cfg, "cloud"), 8);
    }

    #[test]
    fn embed_batch_size_env_overrides_config() {
        let _lock = EMBED_BATCH_ENV_LOCK.lock().expect("env lock");
        let _env = BatchEnvGuard::set(Some("32"));
        let cfg = cloud_config_with_batch(Some(8));
        assert_eq!(resolve_embed_batch_size(&cfg, "cloud"), 32);
    }

    #[test]
    fn embed_batch_size_gguf_defaults_to_serial_but_honors_env() {
        let _lock = EMBED_BATCH_ENV_LOCK.lock().expect("env lock");
        let cfg = EmbeddingConfig::default();

        let _off = BatchEnvGuard::set(None);
        assert_eq!(
            resolve_embed_batch_size(&cfg, "gguf"),
            1,
            "gguf must default to serial embedding"
        );
        drop(_off);

        let _on = BatchEnvGuard::set(Some("4"));
        assert_eq!(
            resolve_embed_batch_size(&cfg, "gguf"),
            4,
            "explicit env opt-in must batch gguf too"
        );
    }

    #[test]
    fn embed_batch_size_clamps_zero_and_ignores_garbage_env() {
        let _lock = EMBED_BATCH_ENV_LOCK.lock().expect("env lock");
        let cfg = cloud_config_with_batch(Some(0));

        let _zero_env = BatchEnvGuard::set(Some("0"));
        assert_eq!(
            resolve_embed_batch_size(&cfg, "cloud"),
            1,
            "a zero batch size must clamp to serial, never an empty batch"
        );
        drop(_zero_env);

        let _garbage = BatchEnvGuard::set(Some("not-a-number"));
        // Garbage env is ignored; falls back to the (clamped) config value.
        assert_eq!(resolve_embed_batch_size(&cfg, "cloud"), 1);
    }

    #[test]
    fn default_profile_resolves_to_base_gguf() {
        let cfg = EmbeddingConfig::default();
        let resolved = cfg.resolved_model();
        assert_eq!(resolved.profile, EmbeddingProfile::Base);
        assert_eq!(resolved.repo, DEFAULT_BASE_REPO);
        assert_eq!(resolved.filename, DEFAULT_BASE_FILENAME);
        assert_eq!(resolved.dimension_hint, 1024);
    }

    #[test]
    fn legacy_non_gguf_repo_uses_profile_spec() {
        let cfg = EmbeddingConfig {
            profile: EmbeddingProfile::Dev,
            repo: Some("microsoft/harrier-oss-v1-0.6b".to_string()),
            ..Default::default()
        };
        let resolved = cfg.resolved_model();
        assert!(resolved.from_legacy_repo);
        assert_eq!(resolved.repo, DEFAULT_DEV_REPO);
        assert_eq!(resolved.filename, DEFAULT_DEV_FILENAME);
    }

    #[cfg(not(any(feature = "gguf", feature = "cloud")))]
    #[test]
    fn auto_with_cloud_config_attempts_cloud_fallback_after_gguf() {
        let cfg = EmbeddingConfig {
            backend: BackendPreference::Auto,
            cloud: Some(CloudEmbeddingConfig {
                url: "http://127.0.0.1:65535/v1/embeddings".to_string(),
                model: "test-model".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };

        let err = match EmbeddingEngine::with_config(cfg) {
            Ok(_) => panic!("auto without compiled backends should not construct an engine"),
            Err(err) => err.to_string(),
        };
        assert!(err.contains("failed GGUF"));
        assert!(err.contains("cloud fallback"));
    }
}
