//! Cloud embedding provider — OpenAI-compatible `/v1/embeddings` HTTP backend.
//!
//! Schema: POST `{url}` with header `Authorization: Bearer ${env_var}` and
//! JSON body `{"model": "...", "input": ["text1", "text2"]}`. Response is
//! `{"data": [{"index": 0, "embedding": [floats]}, ...]}`. A response that
//! omits every index is interpreted in input order. Many providers honor this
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

#[cfg(feature = "cloud")]
mod retry_after;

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
    /// Display only the endpoint, without URL user info, query or fragment.
    #[cfg(feature = "cloud")]
    pub fn destination(&self) -> Result<String> {
        let mut url =
            reqwest::Url::parse(&self.url).map_err(|_| anyhow!("invalid cloud embedder URL"))?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
            "cloud embedder URL must be an HTTP(S) destination"
        );
        let _ = url.set_password(None);
        let _ = url.set_username("");
        url.set_query(None);
        url.set_fragment(None);
        Ok(url.into())
    }

    #[cfg(feature = "cloud")]
    pub(crate) fn model_info(&self) -> crate::EmbeddingModelInfo {
        crate::EmbeddingModelInfo {
            model_id: self.model.clone(),
            dimension: self.effective_dimension(),
            backend: "cloud".to_string(),
            profile: crate::EmbeddingProfile::Base,
            source: crate::NativeEmbeddingSource::CloudEndpoint(self.url.clone()),
        }
    }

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
    use std::fmt;
    use std::io::Read;
    use std::time::{Duration, Instant};

    use anyhow::Context;
    use reqwest::blocking::{Client, Response};
    use reqwest::{StatusCode, Url};

    use crate::{EmbeddingModelInfo, LocalEmbeddingProvider};

    use super::retry_after::retry_after;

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
            let info = config.model_info();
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
        #[serde(default, deserialize_with = "present_index")]
        index: Option<usize>,
        embedding: Vec<f32>,
    }

    fn present_index<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Option<usize>, D::Error> {
        // An omitted field is optional. A supplied index must be an integer.
        usize::deserialize(deserializer).map(Some)
    }

    struct HttpRejection {
        status: StatusCode,
        response: Option<Response>,
        retry_after: Option<Duration>,
        api_key: Option<String>,
        reason: String,
    }

    impl fmt::Display for HttpRejection {
        fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(output, "cloud embedder returned HTTP {}", self.status)?;
            if !self.reason.is_empty() {
                write!(output, ": {}", self.reason)?;
            }
            Ok(())
        }
    }

    impl fmt::Debug for HttpRejection {
        fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
            fmt::Display::fmt(self, output)
        }
    }

    impl std::error::Error for HttpRejection {}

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
            if let Some(key) = &api_key {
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
                // Decide retries from the status headers. A slow error body
                // should only be read if we are about to show it to the user.
                let retry_after = if matches!(
                    status,
                    StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                ) {
                    resp.headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .and_then(retry_after)
                } else {
                    None
                };
                return Err(HttpRejection {
                    status,
                    response: Some(resp),
                    retry_after,
                    api_key,
                    reason: String::new(),
                }
                .into());
            }
            // Read the body separately so an interrupted connection here is
            // distinguishable from a complete but malformed JSON response.
            let body = resp
                .bytes()
                .map_err(reqwest::Error::without_url)
                .context("failed to read embeddings response")?;
            let parsed: EmbeddingsResponse = serde_json::from_slice(&body).map_err(|error| {
                anyhow!(
                    "failed to parse OpenAI-compat embeddings response at line {}, column {}",
                    error.line(),
                    error.column()
                )
            })?;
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
            if parsed.data.iter().all(|entry| entry.index.is_none()) {
                return Ok(parsed.data.into_iter().map(|e| e.embedding).collect());
            }
            let mut ordered = vec![None; texts.len()];
            for entry in parsed.data {
                let index = entry
                    .index
                    .context("cloud embedder returned a missing embedding index")?;
                let slot = ordered.get_mut(index).with_context(|| {
                    format!("cloud embedder returned out-of-range embedding index {index}")
                })?;
                anyhow::ensure!(
                    slot.is_none(),
                    "cloud embedder returned duplicate embedding index {index}"
                );
                *slot = Some(entry.embedding);
            }
            ordered
                .into_iter()
                .map(|vector| vector.context("cloud embedder did not return every embedding index"))
                .collect()
        }

        fn explain_rejection(&self, mut error: anyhow::Error) -> anyhow::Error {
            if let Some(rejection) = error.downcast_mut::<HttpRejection>()
                && let Some(response) = rejection.response.take()
            {
                let reason = response_reason(response, rejection.api_key.as_deref(), &self.config);
                // Even a short fragment may be private. Map recognized
                // replies to local messages; never print free-form body text.
                let model_unloaded = format!("model {} is not loaded", self.config.model);
                rejection.reason = match reason.as_str() {
                    reason if reason == model_unloaded => model_unloaded,
                    "bad input" => "bad input".to_owned(),
                    "invalid input" => "invalid input".to_owned(),
                    "model not found" => "model not found".to_owned(),
                    "Model rejected" => "Model rejected".to_owned(),
                    _ => String::new(),
                };
                rejection.api_key = None;
            }
            error
        }
    }

    fn response_reason(
        response: impl Read,
        api_key: Option<&str>,
        config: &CloudEmbeddingConfig,
    ) -> String {
        const READ_LIMIT: u64 = 8192;
        const DISPLAY_LIMIT: usize = 240;

        let mut bytes = Vec::new();
        let read = response.take(READ_LIMIT).read_to_end(&mut bytes);
        let truncated = read.is_err() || bytes.len() as u64 == READ_LIMIT;
        let parsed = serde_json::from_slice::<serde_json::Value>(&bytes).ok();
        let message = parsed.as_ref().and_then(|value| {
            ["/error/message", "/message", "/detail", "/reason", "/error"]
                .iter()
                .find_map(|path| value.pointer(path).and_then(serde_json::Value::as_str))
                .or_else(|| value.as_str())
        });
        let raw = String::from_utf8_lossy(&bytes);
        let mut reason = if parsed.is_some() {
            message.unwrap_or_default().to_owned()
        } else {
            raw.into_owned()
        };

        let url = Url::parse(&config.url).ok();
        let header_values = config.headers.iter().flat_map(|(name, value)| {
            let auth = name.eq_ignore_ascii_case("authorization")
                || name.eq_ignore_ascii_case("proxy-authorization");
            let credential = value
                .split_once(char::is_whitespace)
                .map(|(_, credential)| credential.trim());
            [Some(value.as_str()), credential.filter(|_| auth)]
                .into_iter()
                .flatten()
        });
        let userinfo = url
            .iter()
            .flat_map(|url| [Some(url.username()), url.password()])
            .flatten();
        let userinfo = userinfo.flat_map(|value| {
            [
                std::borrow::Cow::Borrowed(value),
                std::borrow::Cow::Owned(decode_userinfo(value)),
            ]
        });
        let query_values = url
            .iter()
            .flat_map(Url::query_pairs)
            .map(|(_, value)| value);
        for secret in api_key
            .into_iter()
            .chain(header_values)
            .chain(std::iter::once(config.url.as_str()))
            .map(std::borrow::Cow::Borrowed)
            .chain(query_values)
            .chain(userinfo)
            .filter(|secret| !secret.is_empty())
        {
            // Handle both a normal error message and escaped JSON in a raw
            // response, including a credential cut off by the read limit.
            let escaped = serde_json::Value::String(secret.to_string()).to_string();
            let escaped = &escaped[1..escaped.len() - 1];
            for value in [secret.as_ref(), escaped] {
                if truncated
                    && let Some((offset, _)) = reason
                        .char_indices()
                        .find(|(offset, _)| value.starts_with(&reason[*offset..]))
                {
                    reason.truncate(offset);
                }
                reason = reason.replace(value, "[REDACTED]");
            }
        }
        // Providers can report authorization information we did not send as
        // well. Preserve the reason before a recognizable credential label.
        let lowercase = reason.to_ascii_lowercase();
        if let Some(offset) = [
            "authorization:",
            "bearer ",
            "x-api-key:",
            "api_key=",
            "token=",
            "password=",
        ]
        .iter()
        .filter_map(|label| lowercase.find(label))
        .min()
        {
            reason.truncate(offset);
        }
        let one_line = reason
            .split(|c: char| c.is_whitespace() || c.is_control())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let mut chars = one_line.chars();
        let mut excerpt: String = chars.by_ref().take(DISPLAY_LIMIT).collect();
        if chars.next().is_some() || truncated {
            excerpt.push('…');
        }
        excerpt
    }

    fn decode_userinfo(value: &str) -> String {
        let mut bytes = value.bytes().peekable();
        let mut decoded = Vec::new();
        while let Some(byte) = bytes.next() {
            if byte == b'%' {
                let mut probe = bytes.clone();
                if let Some((hi, lo)) = probe
                    .next()
                    .zip(probe.next())
                    .and_then(|(hi, lo)| (hi as char).to_digit(16).zip((lo as char).to_digit(16)))
                {
                    decoded.push((16 * hi + lo) as u8);
                    bytes = probe;
                    continue;
                }
            }
            decoded.push(byte);
        }
        String::from_utf8_lossy(&decoded).into_owned()
    }

    impl LocalEmbeddingProvider for CloudEmbeddingProvider {
        fn info(&self) -> &EmbeddingModelInfo {
            &self.info
        }

        fn embed_batch(&mut self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
            self.request_batch(&self.client, texts, None)
                .map_err(|error| self.explain_rejection(error))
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
            result.map_err(|error| self.explain_rejection(error))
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
            let http = error.downcast_ref::<reqwest::Error>();
            let connect_failure = http.is_some_and(reqwest::Error::is_connect);
            if !connect_failure && http.is_some_and(reqwest::Error::is_timeout) {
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
            let Some(reason) = retry_reason(&error) else {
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
            let requested = error
                .downcast_ref::<HttpRejection>()
                .and_then(|e| e.retry_after);
            let delay = requested.map_or(pause, |delay| delay.max(pause));
            if remaining <= delay {
                if let Some(requested) = requested.filter(|requested| *requested >= remaining) {
                    return Err(error.context(format!(
                        "server requested Retry-After of {} seconds, beyond the retry window",
                        requested.as_secs()
                    )));
                }
                return Err(
                    error.context("embedding server did not recover within the retry window")
                );
            }
            eprintln!(
                "aicx index: waiting for embedding server ({reason}); retrying batch in {}s ({}s left)",
                delay.as_secs(),
                remaining.as_secs()
            );
            wait(delay);
            if started.elapsed() >= retry_window {
                return Err(
                    error.context("embedding server did not recover within the retry window")
                );
            }
            pause = (pause * 2).min(Duration::from_secs(30));
        }
    }

    fn retry_reason(error: &anyhow::Error) -> Option<String> {
        if let Some(rejection) = error.downcast_ref::<HttpRejection>() {
            let status = rejection.status;
            return matches!(
                status,
                StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
                    | StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::GATEWAY_TIMEOUT
            )
            .then(|| format!("HTTP {status}"));
        }
        let http = error.downcast_ref::<reqwest::Error>()?;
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
            delays: &[Duration],
        ) -> (CloudEmbeddingConfig, std::thread::JoinHandle<()>) {
            let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
            listener.set_nonblocking(true).unwrap();
            let url = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
            let delays = delays.to_vec();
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
        fn rejection_details_are_short_and_do_not_echo_request_credentials() {
            let config = CloudEmbeddingConfig {
                url: "https://example.test/embeddings?token=url-secret".into(),
                headers: HashMap::from([("Authorization".into(), "Basic header-secret".into())]),
                ..Default::default()
            };
            let response = serde_json::json!({
                "error": {
                    "message": format!(
                        "Bad model\nkey request-secret; header header-secret; query url-secret. {}",
                        "detail ".repeat(100)
                    )
                }
            })
            .to_string();
            let reason = response_reason(response.as_bytes(), Some("request-secret"), &config);
            assert!(
                reason
                    .starts_with("Bad model key [REDACTED]; header [REDACTED]; query [REDACTED].")
            );
            assert!(reason.ends_with('…'));
            assert!(reason.chars().count() <= 241);
            assert!(!reason.chars().any(char::is_control));

            let reason = response_reason(
                &b"Model rejected\nAuthorization: Bearer server-secret"[..],
                None,
                &config,
            );
            assert_eq!(reason, "Model rejected");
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
        .map_err(|error| error.without_url().to_string())?;
    let status = resp.status();
    if status.is_client_error() || status.is_server_error() {
        return Err(format!("HTTP {}", status));
    }

    // We can't easily parse EmbeddingsResponse without duplicating it or making it pub in cloud_impl.
    // Let's just parse it as serde_json::Value
    let parsed: serde_json::Value = resp
        .json()
        .map_err(|error| error.without_url().to_string())?;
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
