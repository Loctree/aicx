//! Cloud embedding provider — OpenAI-compatible `/v1/embeddings` HTTP backend.
//!
//! Schema: POST `{url}` with header `Authorization: Bearer ${env_var}` and
//! JSON body `{"model": "...", "input": ["text1", "text2"]}`. Response is
//! `{"data": [{"embedding": [floats]}, ...]}`. Many providers honor this
//! contract — OpenAI, Voyage AI, Together, LM Studio cloud, vLLM, plus
//! various OpenAI-proxy gateways (OpenRouter, LiteLLM).
//!
//! API key resolution is **env-var based**: secrets never sit in the
//! config file. The config holds only the var name (e.g.
//! `api_key_env = "OPENAI_API_KEY"`), and the provider reads
//! `std::env::var(...)` per request. That keeps `~/.aicx/config.toml`
//! safe to commit, sync, or share without leaking credentials.
//!
//! Vibecrafted with AI Agents by Vetcoders (c)2026 Vetcoders

use std::collections::HashMap;

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

/// Default request timeout when not pinned in config.
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;

/// Default OpenAI text-embedding-3-small dimension. Used as a fallback
/// when the operator does not pin a dimension in the config; many
/// providers do not echo dimension in the response, so the trust source
/// is the operator declaration.
pub const DEFAULT_CLOUD_DIMENSION: usize = 1536;

/// Default number of chunk texts embedded per HTTP request during an
/// `aicx index` build. OpenAI-compatible `/v1/embeddings` accepts an
/// `input` array, so one round-trip amortizes across the whole batch.
/// 16 is a conservative default: large enough to collapse ~10× of the
/// per-request latency (measured warm on a local Ollama endpoint) yet
/// small enough to keep the POST body and provider-side memory bounded.
/// Override per-config with `[embedder.cloud] batch_size` or per-run with
/// `AICX_EMBED_BATCH`.
pub const DEFAULT_CLOUD_EMBED_BATCH: usize = 16;

/// Cloud embedding endpoint configuration.
///
/// All fields are deserialized from `[embedder.cloud]` in
/// `~/.aicx/config.toml` (or `[cloud]` inside `[embedder]`).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct CloudEmbeddingConfig {
    /// Endpoint URL (e.g. `https://api.openai.com/v1/embeddings`).
    #[serde(default)]
    pub url: String,
    /// Model identifier (e.g. `"text-embedding-3-small"`).
    #[serde(default)]
    pub model: String,
    /// Env var name holding the API key (e.g. `"OPENAI_API_KEY"`).
    /// Resolved at call time so secrets never sit in config files.
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Additional headers to send with each request. Useful for
    /// providers that require non-standard auth or routing headers.
    #[serde(default)]
    pub headers: HashMap<String, String>,
    /// Operator-declared output dimension. Defaults to 1536 (OpenAI
    /// text-embedding-3-small). Override when using providers with a
    /// different vector size.
    #[serde(default)]
    pub dimension: Option<usize>,
    /// Request timeout in seconds. Default 30.
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Number of chunk texts to embed per HTTP request during an index
    /// build. `None` falls back to [`DEFAULT_CLOUD_EMBED_BATCH`]. The
    /// `AICX_EMBED_BATCH` env var overrides this at runtime. Values below
    /// 1 are clamped to 1 (serial embedding).
    #[serde(default)]
    pub batch_size: Option<usize>,
}

impl CloudEmbeddingConfig {
    /// Returns the effective dimension after applying defaults.
    pub fn effective_dimension(&self) -> usize {
        self.dimension.unwrap_or(DEFAULT_CLOUD_DIMENSION)
    }

    /// Returns the effective timeout after applying defaults.
    pub fn effective_timeout_secs(&self) -> u64 {
        self.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS).max(1)
    }

    /// Validate the operator-facing fields and return a clear error if
    /// the configuration is incomplete. The check is intentionally
    /// strict so misconfiguration surfaces before the first HTTP call.
    pub fn validate(&self) -> Result<()> {
        if self.url.trim().is_empty() {
            return Err(anyhow!(
                "cloud embedder url is empty; set [embedder.cloud].url in ~/.aicx/config.toml"
            ));
        }
        if self.model.trim().is_empty() {
            return Err(anyhow!(
                "cloud embedder model is empty; set [embedder.cloud].model in ~/.aicx/config.toml"
            ));
        }
        Ok(())
    }
}

#[cfg(feature = "cloud")]
mod cloud_impl {
    use super::*;
    use std::time::{Duration, Instant};

    use anyhow::Context;
    use reqwest::StatusCode;
    use reqwest::blocking::Client;

    use crate::{
        EmbeddingModelInfo, EmbeddingProfile, LocalEmbeddingProvider, NativeEmbeddingSource,
    };

    const INITIAL_CONNECT_WINDOW: Duration = Duration::from_secs(8);
    const INDEX_CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
    const INDEX_RETRY_WINDOW: Duration = Duration::from_secs(180);

    /// Stateful cloud embedder. Holds the HTTP client (with keep-alive
    /// to amortize TLS handshake) plus the resolved config and info.
    pub struct CloudEmbeddingProvider {
        info: EmbeddingModelInfo,
        config: CloudEmbeddingConfig,
        client: Client,
        index_client: Option<Client>,
        index_server_reached: bool,
    }

    impl CloudEmbeddingProvider {
        pub fn new(config: CloudEmbeddingConfig) -> Result<Self> {
            config.validate()?;
            let client = Client::builder()
                .timeout(Duration::from_secs(config.effective_timeout_secs()))
                .build()
                .context("failed to build cloud embedder HTTP client")?;
            let info = EmbeddingModelInfo {
                model_id: config.model.clone(),
                dimension: config.effective_dimension(),
                backend: "cloud".to_string(),
                profile: EmbeddingProfile::Base,
                source: NativeEmbeddingSource::CloudEndpoint(config.url.clone()),
            };
            Ok(Self {
                info,
                config,
                client,
                index_client: None,
                index_server_reached: false,
            })
        }

        fn resolve_api_key(&self) -> Result<Option<String>> {
            match &self.config.api_key_env {
                Some(env_name) => match std::env::var(env_name) {
                    Ok(value) if !value.trim().is_empty() => Ok(Some(value)),
                    Ok(_) => Err(anyhow!("env var {} is set but empty", env_name)),
                    Err(_) => Err(anyhow!(
                        "env var {} is not set; export it before running aicx, or remove api_key_env from config to send requests unauthenticated",
                        env_name
                    )),
                },
                None => Ok(None),
            }
        }
    }

    #[derive(Deserialize)]
    struct EmbeddingsResponse {
        data: Vec<EmbeddingsEntry>,
    }

    #[derive(Deserialize)]
    struct EmbeddingsEntry {
        embedding: Vec<f32>,
    }

    impl CloudEmbeddingProvider {
        fn request_batch(
            &self,
            client: &Client,
            texts: &[String],
            index_timeout: Option<Duration>,
        ) -> Result<Vec<Vec<f32>>> {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            // Cap each input before serializing the HTTP body so a
            // pathological caller cannot pin a remote endpoint with a 200 MB
            // POST. Whitespace-only inputs also fail-fast here.
            for (idx, text) in texts.iter().enumerate() {
                crate::enforce_embed_input_budget(text)
                    .with_context(|| format!("cloud embed input #{idx} rejected"))?;
            }
            let api_key = self.resolve_api_key()?;
            let body = serde_json::json!({
                "model": self.config.model,
                "input": texts,
            });
            let mut req = client
                .post(&self.config.url)
                .header("Content-Type", "application/json")
                .json(&body);
            if let Some(key) = api_key {
                req = req.header("Authorization", format!("Bearer {key}"));
            }
            for (k, v) in &self.config.headers {
                req = req.header(k, v);
            }
            if let Some(timeout) = index_timeout {
                req = req.timeout(timeout);
            }
            let resp = req
                .send()
                .map_err(reqwest::Error::without_url)
                .context("cloud embedder POST failed")?;
            let status = resp.status();
            if !status.is_success() {
                if index_timeout.is_some() {
                    // HTTP status is sufficient for retry classification; in
                    // particular, a stalled error body must not delay 401.
                    resp.error_for_status_ref()
                        .map_err(reqwest::Error::without_url)
                        .context("cloud embedder rejected index request")?;
                    return Err(anyhow!("cloud embedder returned HTTP {status}"));
                }
                let body = resp.text().unwrap_or_default();
                let snippet: String = body.chars().take(500).collect();
                return Err(anyhow!(
                    "cloud embedder returned HTTP {}: {}",
                    status,
                    snippet
                ));
            }
            // Read the body separately so an interrupted connection here is
            // distinguishable from a complete but malformed JSON response.
            let body = resp
                .bytes()
                .map_err(reqwest::Error::without_url)
                .context("failed to read embeddings response")?;
            let parsed: EmbeddingsResponse = serde_json::from_slice(&body)
                .context("failed to parse OpenAI-compat embeddings response")?;
            if parsed.data.is_empty() {
                return Err(anyhow!("cloud embedder returned empty `data` array"));
            }
            if parsed.data.len() != texts.len() {
                return Err(anyhow!(
                    "cloud embedder returned {} embeddings for {} inputs",
                    parsed.data.len(),
                    texts.len()
                ));
            }
            Ok(parsed.data.into_iter().map(|e| e.embedding).collect())
        }
    }

    impl LocalEmbeddingProvider for CloudEmbeddingProvider {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn embed_batch(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            self.request_batch(&self.client, texts, None)
        }

        fn embed_batch_for_index(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            if texts.is_empty() {
                return Ok(Vec::new());
            }
            let timeout = Duration::from_secs(self.config.effective_timeout_secs());
            if self.index_client.is_none() {
                // Expire the connection first so a blackholed endpoint is
                // distinguishable from a server still processing a request.
                let connect_timeout =
                    INDEX_CONNECT_TIMEOUT.min(timeout - Duration::from_millis(100));
                self.index_client = Some(
                    Client::builder()
                        .connect_timeout(connect_timeout)
                        .build()
                        .context("failed to build cloud index HTTP client")?,
                );
            }
            let client = self.index_client.as_ref().expect("index HTTP client");
            let result = retry_index_request(
                |timeout| self.request_batch(client, texts, Some(timeout)),
                self.index_server_reached,
                timeout,
                INDEX_RETRY_WINDOW,
                std::thread::sleep,
            );
            self.index_server_reached |= result.is_ok();
            result
        }
    }

    fn retry_index_request<T>(
        mut request: impl FnMut(Duration) -> Result<T>,
        mut reached_server: bool,
        timeout: Duration,
        limit: Duration,
        mut wait: impl FnMut(Duration),
    ) -> Result<T> {
        let started = Instant::now();
        let mut pause = Duration::from_secs(1);
        let mut request_timeout = timeout;
        loop {
            let error = match request(request_timeout) {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            let Some(http) = error.downcast_ref::<reqwest::Error>() else {
                return Err(error);
            };
            let connect_failure = http.is_connect();
            if !connect_failure && http.is_timeout() {
                if request_timeout > timeout {
                    return Err(error.context(format!(
                        "embedding request timed out again; increase [embedder.cloud].timeout_secs (currently {}s)",
                        timeout.as_secs(),
                    )));
                }
                reached_server = true;
                request_timeout = timeout.saturating_mul(2).max(Duration::from_secs(5));
                eprintln!(
                    "aicx index: waiting for embedding server (request timed out); retrying batch once with a {}s timeout",
                    request_timeout.as_secs()
                );
                continue;
            }
            let Some(reason) = retry_reason(http) else {
                return Err(error);
            };
            reached_server |= !connect_failure;
            let retry_window = if reached_server {
                limit
            } else {
                limit.min(INITIAL_CONNECT_WINDOW)
            };
            // The window decides whether to start another request. A request
            // already in flight is allowed its full configured timeout.
            let remaining = retry_window.saturating_sub(started.elapsed());
            if remaining <= pause {
                return Err(
                    error.context("embedding server did not recover within the retry window")
                );
            }
            eprintln!(
                "aicx index: waiting for embedding server ({reason}); retrying batch in {}s ({}s left)",
                pause.as_secs(),
                remaining.as_secs()
            );
            wait(pause);
            if started.elapsed() >= retry_window {
                return Err(
                    error.context("embedding server did not recover within the retry window")
                );
            }
            pause = (pause * 2).min(Duration::from_secs(30));
        }
    }

    fn retry_reason(http: &reqwest::Error) -> Option<String> {
        if let Some(status) = http.status() {
            return matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            )
            .then(|| format!("HTTP {status}"));
        }
        // reqwest reports socket errors before the headers as request
        // errors, and a truncated response body as a body/decoder error.
        // JSON errors here come from serde_json directly.
        (http.is_connect() || http.is_request() || http.is_body() || http.is_decode())
            .then(|| "connection interrupted".into())
    }

    #[cfg(test)]
    mod retry_tests {
        use super::*;
        use crate::{BackendPreference, EmbeddingConfig, EmbeddingEngine};
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        fn serve(
            responses: impl IntoIterator<Item = &'static str> + Send + 'static,
        ) -> (CloudEmbeddingConfig, std::thread::JoinHandle<()>) {
            serve_after(responses, &[])
        }

        fn serve_after(
            responses: impl IntoIterator<Item = &'static str> + Send + 'static,
            delays: &'static [Duration],
        ) -> (CloudEmbeddingConfig, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                for (index, response) in responses.into_iter().enumerate() {
                    let start = Instant::now();
                    let mut stream = loop {
                        match listener.accept() {
                            Ok((stream, _)) => break stream,
                            Err(error)
                                if error.kind() == std::io::ErrorKind::WouldBlock
                                    && start.elapsed() < Duration::from_secs(5) =>
                            {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                            Err(error) => panic!("test embedding request did not arrive: {error}"),
                        }
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(5)))
                        .unwrap();
                    let mut reader = BufReader::new(&mut stream);
                    let mut len = 0;
                    loop {
                        let mut line = String::new();
                        assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                        if let Some(value) =
                            line.to_ascii_lowercase().strip_prefix("content-length:")
                        {
                            len = value.trim().parse().unwrap();
                        }
                        if line == "\r\n" {
                            break;
                        }
                    }
                    let mut request = vec![0; len];
                    reader.read_exact(&mut request).unwrap();
                    let request: serde_json::Value = serde_json::from_slice(&request).unwrap();
                    assert_eq!(request["input"], serde_json::json!(["test passage"]));
                    if let Some(delay) = delays.get(index) {
                        std::thread::sleep(*delay);
                        // The caller may have already closed a timed-out request.
                        let _ = stream.write_all(response.as_bytes());
                    } else {
                        stream.write_all(response.as_bytes()).unwrap();
                    }
                }
            });
            let config = CloudEmbeddingConfig {
                url,
                model: "test".into(),
                dimension: Some(2),
                timeout_secs: Some(2),
                ..Default::default()
            };
            (config, server)
        }

        #[test]
        fn index_retries_dropped_connections_and_transient_http_statuses() {
            let (config, server) = serve([
                "",
                "HTTP/1.1 200 OK\r\nContent-Length: 42\r\nConnection: close\r\n\r\n{",
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 504 Gateway Timeout\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 30\r\nConnection: close\r\n\r\n{\"data\":[{\"embedding\":[1,2]}]}",
            ]);
            let provider = CloudEmbeddingProvider::new(config).unwrap();
            let mut pauses = Vec::new();
            let vectors = retry_index_request(
                |timeout| {
                    provider.request_batch(
                        &provider.client,
                        &["test passage".into()],
                        Some(timeout),
                    )
                },
                false,
                Duration::from_secs(2),
                Duration::from_secs(180),
                |pause| pauses.push(pause.as_secs()),
            )
            .unwrap();
            server.join().unwrap();
            assert_eq!(vectors, [vec![1.0, 2.0]]);
            assert_eq!(pauses, [1, 2, 4, 8, 16, 30]);
        }

        #[test]
        fn index_does_not_retry_bad_requests_or_auth_failures() {
            for (response, reason) in [
                (
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "400",
                ),
                (
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "401",
                ),
                (
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    "403",
                ),
            ] {
                let (cloud, server) = serve([response]);
                let provider = CloudEmbeddingProvider::new(cloud).unwrap();
                let error = retry_index_request(
                    |timeout| {
                        provider.request_batch(
                            &provider.client,
                            &["test passage".into()],
                            Some(timeout),
                        )
                    },
                    false,
                    Duration::from_secs(2),
                    Duration::from_secs(180),
                    |_| panic!("a permanent error must not be retried"),
                )
                .unwrap_err();
                server.join().unwrap();
                assert!(format!("{error:#}").contains(reason), "{error:#}");
            }
        }

        #[test]
        fn index_retries_a_timed_out_batch_with_a_longer_timeout() {
            let response = "HTTP/1.1 200 OK\r\nContent-Length: 30\r\nConnection: close\r\n\r\n{\"data\":[{\"embedding\":[1,2]}]}";
            let (mut config, server) = serve_after(
                [response; 2],
                &[Duration::from_millis(1200), Duration::from_millis(1200)],
            );
            config.timeout_secs = Some(1);
            let mut provider = CloudEmbeddingProvider::new(config).unwrap();
            let vectors = provider
                .embed_batch_for_index(&["test passage".into()])
                .unwrap();
            server.join().unwrap();
            assert_eq!(vectors, [vec![1.0, 2.0]]);
        }

        #[test]
        fn index_gives_up_after_a_second_request_timeout() {
            let (mut config, server) = serve_after(
                [""; 2],
                &[Duration::from_millis(1200), Duration::from_secs(6)],
            );
            config.timeout_secs = Some(1);
            let mut provider = CloudEmbeddingProvider::new(config).unwrap();
            let error = provider
                .embed_batch_for_index(&["test passage".into()])
                .unwrap_err();
            server.join().unwrap();
            assert!(
                format!("{error:#}").contains("increase [embedder.cloud].timeout_secs"),
                "{error:#}"
            );
        }

        #[test]
        fn index_rejects_wrong_embedding_dimensions() {
            let (cloud, server) = serve([
                "HTTP/1.1 200 OK\r\nContent-Length: 28\r\nConnection: close\r\n\r\n{\"data\":[{\"embedding\":[1]}]}",
            ]);
            let mut engine = EmbeddingEngine::with_config(EmbeddingConfig {
                backend: BackendPreference::Cloud,
                cloud: Some(cloud),
                ..Default::default()
            })
            .unwrap();
            let error = engine.embed_batch_for_index(&["test passage"]).unwrap_err();
            server.join().unwrap();
            assert!(
                format!("{error:#}").contains("expected dimension 2"),
                "{error:#}"
            );
        }

        #[test]
        fn retry_stops_when_the_next_pause_would_exceed_its_deadline() {
            let (config, server) = serve([
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ]);
            let provider = CloudEmbeddingProvider::new(config).unwrap();
            let error = retry_index_request(
                |timeout| {
                    provider.request_batch(
                        &provider.client,
                        &["test passage".into()],
                        Some(timeout),
                    )
                },
                false,
                Duration::from_secs(2),
                Duration::from_secs(1),
                |_| panic!("there is no time for another retry"),
            )
            .unwrap_err();
            server.join().unwrap();
            assert!(format!("{error:#}").contains("retry window"), "{error:#}");
        }
    }
}

#[cfg(feature = "cloud")]
pub use cloud_impl::CloudEmbeddingProvider;

#[cfg(feature = "cloud")]
pub fn probe(url: &str, model: &str) -> std::result::Result<String, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("failed to build client: {e}"))?;

    let body = serde_json::json!({
        "model": model,
        "input": ["aicx doctor probe"],
    });

    let resp = client
        .post(url)
        .json(&body)
        .send()
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    if status.is_client_error() || status.is_server_error() {
        return Err(format!("HTTP {}", status));
    }

    // We can't easily parse EmbeddingsResponse without duplicating it or making it pub in cloud_impl.
    // Let's just parse it as serde_json::Value
    let parsed: serde_json::Value = resp.json().map_err(|e| e.to_string())?;
    let data = parsed
        .get("data")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing data array".to_string())?;
    if data.is_empty() {
        return Err("empty data array".to_string());
    }
    let embedding = data[0]
        .get("embedding")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "missing embedding array".to_string())?;
    if embedding.is_empty() {
        return Err("zero dimension".to_string());
    }
    Ok(format!("HTTP {} (dim: {})", status, embedding.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_rejects_empty_url() {
        let cfg = CloudEmbeddingConfig {
            url: String::new(),
            model: "text-embedding-3-small".into(),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("url"));
        assert!(err.contains("config.toml"));
    }

    #[test]
    fn validate_rejects_empty_model() {
        let cfg = CloudEmbeddingConfig {
            url: "https://api.example.com/v1/embeddings".into(),
            model: String::new(),
            ..Default::default()
        };
        let err = cfg.validate().unwrap_err().to_string();
        assert!(err.contains("model"));
    }

    #[test]
    fn validate_accepts_minimal_complete_config() {
        let cfg = CloudEmbeddingConfig {
            url: "https://api.openai.com/v1/embeddings".into(),
            model: "text-embedding-3-small".into(),
            ..Default::default()
        };
        assert!(cfg.validate().is_ok());
    }

    #[test]
    fn dimension_falls_back_to_openai_default() {
        let cfg = CloudEmbeddingConfig::default();
        assert_eq!(cfg.effective_dimension(), DEFAULT_CLOUD_DIMENSION);
    }

    #[test]
    fn dimension_uses_operator_value_when_set() {
        let cfg = CloudEmbeddingConfig {
            dimension: Some(4096),
            ..Default::default()
        };
        assert_eq!(cfg.effective_dimension(), 4096);
    }

    #[test]
    fn timeout_clamps_zero_to_one() {
        let cfg = CloudEmbeddingConfig {
            timeout_secs: Some(0),
            ..Default::default()
        };
        assert_eq!(cfg.effective_timeout_secs(), 1);
    }

    #[test]
    fn timeout_default_is_thirty_secs() {
        let cfg = CloudEmbeddingConfig::default();
        assert_eq!(cfg.effective_timeout_secs(), DEFAULT_TIMEOUT_SECS);
    }

    #[test]
    fn cloud_config_round_trips_toml() {
        let raw = r#"
url = "https://api.openai.com/v1/embeddings"
model = "text-embedding-3-small"
api_key_env = "OPENAI_API_KEY"
dimension = 1536
timeout_secs = 60

[headers]
"X-Trace" = "vetcoders"
"#;
        let cfg: CloudEmbeddingConfig = toml::from_str(raw).expect("parse cloud config");
        assert_eq!(cfg.url, "https://api.openai.com/v1/embeddings");
        assert_eq!(cfg.model, "text-embedding-3-small");
        assert_eq!(cfg.api_key_env.as_deref(), Some("OPENAI_API_KEY"));
        assert_eq!(cfg.dimension, Some(1536));
        assert_eq!(cfg.timeout_secs, Some(60));
        assert_eq!(
            cfg.headers.get("X-Trace").map(String::as_str),
            Some("vetcoders")
        );
    }
}
