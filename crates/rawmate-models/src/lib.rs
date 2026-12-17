//! Provider-independent model interface (spec Part 7).
//!
//! Adapters: `openai-compatible` (OpenAI, Groq, OpenCode, Ollama, LM Studio,
//! any `/chat/completions` endpoint), `anthropic`, `google`, `mock` (offline
//! canned responses for demos/CI — no API key required).
//!
//! Capability honesty: providers report what they support; the runtime must
//! refuse a task whose required capabilities the selected model lacks rather
//! than silently degrading (e.g. tool-calling → plain text).

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::time::Duration;

// ---------- Messages ----------

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "role", rename_all = "lowercase")]
pub enum ChatRole {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    /// JSON-encoded arguments (string, matching OpenAI wire format).
    pub arguments: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: ChatRole,
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ChatMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            tool_call_id: None,
            tool_calls: None,
            name: None,
        }
    }
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            tool_call_id: None,
            tool_calls: None,
            name: None,
        }
    }
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_call_id: None,
            tool_calls: None,
            name: None,
        }
    }
    pub fn tool_result(tool_call_id: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: None,
            name: None,
        }
    }
}

// ---------- Tools (as exposed to the model) ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object for arguments.
    pub parameters: serde_json::Value,
}

// ---------- Results ----------

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl Usage {
    /// Total billed-ish tokens (prompt + completion). Providers that report
    /// auxiliary token counts (cache reads, reasoning/thoughts tokens) may
    /// bill slightly more than this sum; treat as a lower bound.
    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }
}

#[derive(Debug, Clone)]
pub struct ChatResult {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub model: String,
    pub provider: String,
}

/// What a provider/model can do. Runtime checks `required` against this.
#[derive(Debug, Clone, Default)]
pub struct Capabilities {
    pub tool_calling: bool,
    pub streaming: bool,
    pub structured_output: bool,
    pub vision: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("provider {provider} request failed: {message}")]
    Provider { provider: String, message: String },
    #[error("provider {provider} rate limited")]
    RateLimited { provider: String },
    #[error("provider {provider} auth failed (check API key)")]
    Auth { provider: String },
    /// The request exceeded the model's context window. Retrying the same
    /// payload will never succeed — the runtime must shrink the prompt or
    /// fail honestly.
    #[error("provider {provider} rejected request: context length exceeded ({message})")]
    ContextLength { provider: String, message: String },
    /// Permanent client error (malformed request, unknown model, etc.).
    /// Not retryable.
    #[error("provider {provider} rejected request: {message}")]
    BadRequest { provider: String, message: String },
    #[error("model does not support required capability: {capability}")]
    UnsupportedCapability { capability: &'static str },
    #[error("model call timed out")]
    Timeout,
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

impl ModelError {
    /// Whether retrying the same request could plausibly succeed.
    /// Auth, context-length, capability, and bad-request errors are
    /// permanent; rate limits, transient provider errors, and timeouts
    /// are retryable.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            ModelError::RateLimited { .. } | ModelError::Provider { .. } | ModelError::Timeout
        )
    }
}

pub type ModelResult<T> = Result<T, ModelError>;

// ---------- Trait ----------

#[async_trait]
pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &str;
    fn model(&self) -> &str;
    fn capabilities(&self) -> Capabilities;

    /// One chat completion. `tools` is empty for a plain completion.
    async fn chat(&self, messages: &[ChatMessage], tools: &[ToolSpec]) -> ModelResult<ChatResult>;
}

// ---------- Factory ----------

pub struct ProviderConfig {
    pub name: String,
    pub kind: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: String,
    pub timeout: Duration,
    pub max_retries: u32,
}

impl ProviderConfig {
    pub fn from_rawmate(name: &str, cfg: &rawmate_config::Config) -> Option<Self> {
        let p = cfg.providers.get(name)?;
        let model = cfg
            .model
            .default_model
            .clone()
            .or_else(|| p.default_model.clone())
            .unwrap_or_else(|| default_model_for(&p.kind).to_string());
        Some(Self {
            name: name.to_string(),
            kind: p.kind.clone(),
            base_url: p.base_url.clone(),
            api_key: rawmate_config::resolve_api_key(p),
            model,
            timeout: Duration::from_secs(if p.timeout_secs > 0 {
                p.timeout_secs
            } else {
                60
            }),
            max_retries: p.retries,
        })
    }
}

fn default_model_for(kind: &str) -> &'static str {
    match kind {
        "anthropic" => "claude-sonnet-4-5",
        "google" => "gemini-2.0-flash",
        "ollama" => "llama3.1",
        "mock" => "mock-1",
        _ => "gpt-4o-mini",
    }
}

/// Build a provider from config. `kind` dispatch:
/// openai-compatible | anthropic | google | ollama (alias for openai-compatible
/// with local defaults) | mock (offline canned responses, no network/key).
pub fn build_provider(cfg: ProviderConfig) -> ModelResult<Box<dyn ModelProvider>> {
    match cfg.kind.as_str() {
        "openai-compatible" | "ollama" => {
            let base = cfg
                .base_url
                .clone()
                .unwrap_or_else(|| match cfg.kind.as_str() {
                    "ollama" => "http://localhost:11434/v1".into(),
                    _ => "https://api.openai.com/v1".into(),
                });
            Ok(Box::new(openai_compatible::OpenAiCompatible::new(
                cfg.name,
                base,
                cfg.api_key,
                cfg.model,
                cfg.timeout,
                cfg.max_retries,
            )))
        }
        "anthropic" => Ok(Box::new(anthropic::Anthropic::new(
            cfg.name,
            cfg.base_url
                .unwrap_or_else(|| "https://api.anthropic.com".into()),
            cfg.api_key.ok_or_else(|| ModelError::Auth {
                provider: "anthropic".into(),
            })?,
            cfg.model,
            cfg.timeout,
            cfg.max_retries,
        ))),
        "google" => Ok(Box::new(google::Google::new(
            cfg.name,
            cfg.base_url
                .unwrap_or_else(|| "https://generativelanguage.googleapis.com/v1beta".into()),
            cfg.api_key.ok_or_else(|| ModelError::Auth {
                provider: "google".into(),
            })?,
            cfg.model,
            cfg.timeout,
            cfg.max_retries,
        ))),
        "mock" => Ok(Box::new(mock::Mock::new(cfg.name, cfg.model))),
        other => Err(ModelError::Other(anyhow::anyhow!(
            "unknown provider kind '{other}' (expected openai-compatible|anthropic|google|ollama|mock)"
        ))),
    }
}

// ---------- Shared HTTP retry + error-classification helpers ----------

/// Retry policy for transient model-call failures. Backoff is exponential
/// (`base_delay * 2^attempt`, capped at `max_delay`) with optional jitter.
#[derive(Debug, Clone)]
pub struct RetryPolicy {
    /// Number of *retries* after the first attempt (0 = single attempt).
    pub max_retries: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
    /// Add up to 25% jitter to each backoff to avoid synchronized retries.
    pub jitter: bool,
}

impl RetryPolicy {
    pub fn new(max_retries: u32) -> Self {
        Self {
            max_retries,
            base_delay: Duration::from_millis(500),
            max_delay: Duration::from_secs(8),
            jitter: true,
        }
    }

    /// Backoff for the given (0-based) retry attempt. `seed` feeds the
    /// jitter so tests can pass a fixed value for determinism.
    pub fn delay_for(&self, attempt: u32, seed: u64) -> Duration {
        // Cap the exponent so saturating_mul never sees a huge shift.
        let shift = attempt.min(10);
        let mut delay = self.base_delay.saturating_mul(2u32.saturating_pow(shift));
        if delay > self.max_delay {
            delay = self.max_delay;
        }
        if self.jitter {
            let nanos = delay.as_nanos() as u64;
            // Jitter in [0, 25%) of the delay.
            let r = splitmix64(seed ^ (attempt as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
            delay += Duration::from_nanos(nanos.saturating_mul(r % 25) / 100);
        }
        delay
    }
}

/// Tiny deterministic PRNG (splitmix64) — avoids pulling in `rand` for
/// jitter. Not cryptographic; only spreads retry times.
fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn jitter_seed() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() ^ u64::from(d.subsec_nanos()))
        .unwrap_or(0)
}

/// Does this HTTP error body look like a context-window overflow?
fn is_context_length_error(status: u16, body: &str) -> bool {
    if !matches!(status, 400 | 404 | 413 | 422) {
        return false;
    }
    let b = body.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "context_length_exceeded",
        "context length",
        "context window",
        "context_length",
        "maximum context",
        "prompt is too long",
        "input is too long",
        "too many tokens",
        "token limit",
        "exceeds the maximum",
        "reduce the length",
        "request too large",
    ];
    MARKERS.iter().any(|m| b.contains(m))
}

/// Map an HTTP status + response body to a typed [`ModelError`]. Shared by
/// all HTTP adapters so auth / rate-limit / context-length / transient
/// classification stays consistent.
fn classify_http_error(provider: &str, status: u16, body: &str) -> ModelError {
    let snippet = body.get(..300).unwrap_or(body);
    let message = format!("HTTP {status}: {snippet}");
    match status {
        401 | 403 => ModelError::Auth {
            provider: provider.into(),
        },
        429 => ModelError::RateLimited {
            provider: provider.into(),
        },
        s if is_context_length_error(s, body) => ModelError::ContextLength {
            provider: provider.into(),
            message,
        },
        // Transient statuses worth retrying: request timeout, too early,
        // and all 5xx.
        408 | 425 | 500..=599 => ModelError::Provider {
            provider: provider.into(),
            message,
        },
        // Other 4xx are permanent client errors — do not retry.
        400..=499 => ModelError::BadRequest {
            provider: provider.into(),
            message,
        },
        _ => ModelError::Provider {
            provider: provider.into(),
            message,
        },
    }
}

/// Retry `f` while it returns a retryable [`ModelError`] or the per-attempt
/// `timeout` elapses. Backoff is exponential with jitter; the sleep is
/// injectable so tests can use a fake sleeper.
async fn with_retries_inner<F, Fut, T, S, SFut>(
    provider: &str,
    policy: &RetryPolicy,
    timeout: Duration,
    sleep: &S,
    f: F,
) -> ModelResult<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = ModelResult<T>>,
    S: Fn(Duration) -> SFut,
    SFut: std::future::Future<Output = ()>,
{
    let mut attempt = 0u32;
    loop {
        match tokio::time::timeout(timeout, f()).await {
            Ok(Ok(v)) => return Ok(v),
            Ok(Err(e)) => {
                if !e.is_retryable() || attempt >= policy.max_retries {
                    return Err(e);
                }
                let delay = policy.delay_for(attempt, jitter_seed());
                tracing::warn!(provider, attempt, error = %e, ?delay, "model call failed, retrying");
                sleep(delay).await;
                attempt += 1;
            }
            Err(_) => {
                if attempt >= policy.max_retries {
                    return Err(ModelError::Timeout);
                }
                let delay = policy.delay_for(attempt, jitter_seed());
                tracing::warn!(provider, attempt, ?delay, "model call timed out, retrying");
                sleep(delay).await;
                attempt += 1;
            }
        }
    }
}

/// Convenience wrapper used by the adapters: default [`RetryPolicy`] +
/// real `tokio::time::sleep`.
async fn with_retries<F, Fut, T>(
    provider: &str,
    max_retries: u32,
    timeout: Duration,
    f: F,
) -> ModelResult<T>
where
    F: Fn() -> Fut,
    Fut: std::future::Future<Output = ModelResult<T>>,
{
    let policy = RetryPolicy::new(max_retries);
    with_retries_inner(provider, &policy, timeout, &|d| tokio::time::sleep(d), f).await
}

// ---------- OpenAI-compatible adapter ----------

pub mod openai_compatible {
    use super::*;
    use serde_json::json;

    pub struct OpenAiCompatible {
        name: String,
        base_url: String,
        api_key: Option<String>,
        model: String,
        timeout: Duration,
        max_retries: u32,
        client: reqwest::Client,
    }

    impl OpenAiCompatible {
        pub fn new(
            name: impl Into<String>,
            base_url: impl Into<String>,
            api_key: Option<String>,
            model: impl Into<String>,
            timeout: Duration,
            max_retries: u32,
        ) -> Self {
            Self {
                name: name.into(),
                base_url: base_url.into().trim_end_matches('/').to_string(),
                api_key,
                model: model.into(),
                timeout,
                max_retries,
                client: reqwest::Client::builder()
                    .timeout(timeout)
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new()),
            }
        }
    }

    #[derive(Deserialize)]
    struct OaiResponse {
        choices: Vec<OaiChoice>,
        usage: Option<OaiUsage>,
    }
    #[derive(Deserialize)]
    struct OaiChoice {
        message: OaiMessage,
    }
    #[derive(Deserialize)]
    struct OaiMessage {
        content: Option<String>,
        tool_calls: Option<Vec<OaiToolCall>>,
    }
    #[derive(Deserialize)]
    struct OaiToolCall {
        id: String,
        function: OaiFunction,
    }
    #[derive(Deserialize)]
    struct OaiFunction {
        name: String,
        arguments: String,
    }
    #[derive(Deserialize)]
    struct OaiUsage {
        prompt_tokens: Option<u64>,
        completion_tokens: Option<u64>,
    }

    #[async_trait]
    impl ModelProvider for OpenAiCompatible {
        fn name(&self) -> &str {
            &self.name
        }
        fn model(&self) -> &str {
            &self.model
        }
        fn capabilities(&self) -> Capabilities {
            // OpenAI-compatible endpoints vary; assume tools+json, no streaming here.
            Capabilities {
                tool_calling: true,
                streaming: false,
                structured_output: true,
                vision: false,
            }
        }

        async fn chat(
            &self,
            messages: &[ChatMessage],
            tools: &[ToolSpec],
        ) -> ModelResult<ChatResult> {
            let provider = self.name.clone();
            let url = format!("{}/chat/completions", self.base_url);
            let api_key = self.api_key.clone();
            let model = self.model.clone();
            let max_retries = self.max_retries;
            let timeout = self.timeout;
            let client = self.client.clone();

            let msgs: Vec<serde_json::Value> = messages
                .iter()
                .map(|m| {
                    let mut v = json!({ "role": role_str(&m.role), "content": m.content });
                    if let Some(tc) = &m.tool_calls {
                        if !tc.is_empty() {
                            v["tool_calls"] = json!(tc
                                .iter()
                                .map(|t| json!({
                                    "id": t.id, "type": "function",
                                    "function": { "name": t.name, "arguments": t.arguments }
                                }))
                                .collect::<Vec<_>>());
                        }
                    }
                    if let Some(id) = &m.tool_call_id {
                        v["tool_call_id"] = json!(id);
                    }
                    v
                })
                .collect();

            let tool_json: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();

            let body = json!({
                "model": model,
                "messages": msgs,
                "temperature": 0.3,
                "max_tokens": 4096,
                "tools": if tool_json.is_empty() { serde_json::Value::Null } else { json!(tool_json) },
                "tool_choice": if tool_json.is_empty() { serde_json::Value::Null } else { json!("auto") },
            });

            with_retries(&provider, max_retries, timeout, || {
                let client = client.clone();
                let url = url.clone();
                let api_key = api_key.clone();
                let body = body.clone();
                let provider = provider.clone();
                let model = model.clone();
                async move {
                    let mut req = client.post(&url).json(&body);
                    if let Some(k) = &api_key {
                        req = req.bearer_auth(k);
                    }
                    let res = req.send().await.map_err(|e| {
                        if e.is_timeout() {
                            ModelError::Timeout
                        } else {
                            ModelError::Provider {
                                provider: provider.clone(),
                                message: e.to_string(),
                            }
                        }
                    })?;
                    let status = res.status();
                    if !status.is_success() {
                        let text = res.text().await.unwrap_or_default();
                        return Err(classify_http_error(&provider, status.as_u16(), &text));
                    }
                    let body = res.text().await.map_err(|e| ModelError::Provider {
                        provider: provider.clone(),
                        message: format!("bad response body: {e}"),
                    })?;
                    parse_response(&provider, &model, &body)
                }
            })
            .await
        }
    }

    /// Parse a raw `/chat/completions` JSON body into a [`ChatResult`].
    /// Separated from the HTTP layer so it can be unit-tested with fixtures.
    pub(crate) fn parse_response(
        provider: &str,
        model: &str,
        body: &str,
    ) -> ModelResult<ChatResult> {
        let parsed: OaiResponse = serde_json::from_str(body).map_err(|e| ModelError::Provider {
            provider: provider.into(),
            message: format!("bad response json: {e}"),
        })?;
        let choice = parsed
            .choices
            .into_iter()
            .next()
            .ok_or_else(|| ModelError::Provider {
                provider: provider.into(),
                message: "no choices".into(),
            })?;
        let tool_calls = choice
            .message
            .tool_calls
            .unwrap_or_default()
            .into_iter()
            .map(|t| ToolCall {
                id: t.id,
                name: t.function.name,
                arguments: t.function.arguments,
            })
            .collect();
        Ok(ChatResult {
            content: choice.message.content.unwrap_or_default(),
            tool_calls,
            usage: Usage {
                prompt_tokens: parsed
                    .usage
                    .as_ref()
                    .and_then(|u| u.prompt_tokens)
                    .unwrap_or(0),
                completion_tokens: parsed
                    .usage
                    .as_ref()
                    .and_then(|u| u.completion_tokens)
                    .unwrap_or(0),
            },
            model: model.into(),
            provider: provider.into(),
        })
    }

    fn role_str(r: &ChatRole) -> &'static str {
        match r {
            ChatRole::System => "system",
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "tool",
        }
    }
}

// ---------- Anthropic adapter ----------

pub mod anthropic {
    use super::*;
    use serde_json::json;

    pub struct Anthropic {
        name: String,
        base_url: String,
        api_key: String,
        model: String,
        timeout: Duration,
        max_retries: u32,
        client: reqwest::Client,
    }

    impl Anthropic {
        pub fn new(
            name: impl Into<String>,
            base_url: impl Into<String>,
            api_key: impl Into<String>,
            model: impl Into<String>,
            timeout: Duration,
            max_retries: u32,
        ) -> Self {
            Self {
                name: name.into(),
                base_url: base_url.into().trim_end_matches('/').to_string(),
                api_key: api_key.into(),
                model: model.into(),
                timeout,
                max_retries,
                client: reqwest::Client::builder()
                    .timeout(timeout)
                    .build()
                    .unwrap_or_else(|_| reqwest::Client::new()),
            }
        }
    }

    #[derive(Deserialize)]
    struct AnthResponse {
        content: Vec<AnthContent>,
        usage: Option<AnthUsage>,
    }
    #[derive(Deserialize)]
    struct AnthContent {
        #[serde(rename = "type")]
        kind: String,
        text: Option<String>,
        id: Option<String>,
        name: Option<String>,
        input: Option<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct AnthUsage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
    }

    #[async_trait]
    impl ModelProvider for Anthropic {
        fn name(&self) -> &str {
            &self.name
        }
        fn model(&self) -> &str {
            &self.model
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                tool_calling: true,
                streaming: false,
                structured_output: true,
                vision: true,
            }
        }

        async fn chat(
            &self,
            messages: &[ChatMessage],
            tools: &[ToolSpec],
        ) -> ModelResult<ChatResult> {
            let provider = self.name.clone();
            let url = format!("{}/v1/messages", self.base_url);
            let api_key = self.api_key.clone();
            let model = self.model.clone();
            let max_retries = self.max_retries;
            let timeout = self.timeout;
            let client = self.client.clone();

            // Anthropic: system prompt separate; tool results are user messages
            // with tool_result content blocks.
            let system = messages
                .iter()
                .find(|m| m.role == ChatRole::System)
                .map(|m| m.content.clone());
            let convo: Vec<&ChatMessage> = messages
                .iter()
                .filter(|m| m.role != ChatRole::System)
                .collect();

            let msgs: Vec<serde_json::Value> = convo.iter().map(|m| {
                match m.role {
                    ChatRole::Tool => json!({
                        "role": "user",
                        "content": [{ "type": "tool_result", "tool_use_id": m.tool_call_id, "content": m.content }]
                    }),
                    ChatRole::Assistant if m.tool_calls.as_ref().map(|t| !t.is_empty()).unwrap_or(false) => {
                        let mut blocks: Vec<serde_json::Value> = Vec::new();
                        if !m.content.is_empty() {
                            blocks.push(json!({ "type": "text", "text": m.content }));
                        }
                        for t in m.tool_calls.iter().flatten() {
                            let input: serde_json::Value =
                                serde_json::from_str(&t.arguments).unwrap_or(json!({}));
                            blocks.push(json!({
                                "type": "tool_use", "id": t.id, "name": t.name, "input": input
                            }));
                        }
                        json!({ "role": "assistant", "content": blocks })
                    }
                    _ => json!({ "role": role_str(&m.role), "content": m.content }),
                }
            }).collect();

            let tool_json: Vec<serde_json::Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters,
                    })
                })
                .collect();

            let mut body = json!({
                "model": model,
                "max_tokens": 4096,
                "messages": msgs,
            });
            if let Some(s) = system {
                body["system"] = json!(s);
            }
            if !tool_json.is_empty() {
                body["tools"] = json!(tool_json);
            }

            with_retries(&provider, max_retries, timeout, || {
                let client = client.clone();
                let url = url.clone();
                let api_key = api_key.clone();
                let body = body.clone();
                let provider = provider.clone();
                let model = model.clone();
                async move {
                    let res = client
                        .post(&url)
                        .header("x-api-key", &api_key)
                        .header("anthropic-version", "2023-06-01")
                        .json(&body)
                        .send()
                        .await
                        .map_err(|e| {
                            if e.is_timeout() {
                                ModelError::Timeout
                            } else {
                                ModelError::Provider {
                                    provider: provider.clone(),
                                    message: e.to_string(),
                                }
                            }
                        })?;
                    let status = res.status();
                    if status.as_u16() == 401 || status.as_u16() == 403 {
                        return Err(ModelError::Auth {
                            provider: provider.clone(),
                        });
                    }
                    if status.as_u16() == 429 {
                        return Err(ModelError::RateLimited {
                            provider: provider.clone(),
                        });
                    }
                    if !status.is_success() {
                        let text = res.text().await.unwrap_or_default();
                        return Err(ModelError::Provider {
                            provider: provider.clone(),
                            message: format!("HTTP {status}: {}", &text[..text.len().min(300)]),
                        });
                    }
                    let parsed: AnthResponse =
                        res.json().await.map_err(|e| ModelError::Provider {
                            provider: provider.clone(),
                            message: format!("bad response json: {e}"),
                        })?;
                    let mut content = String::new();
                    let mut tool_calls = Vec::new();
                    for block in parsed.content {
                        match block.kind.as_str() {
                            "text" => content.push_str(block.text.as_deref().unwrap_or("")),
                            "tool_use" => tool_calls.push(ToolCall {
                                id: block.id.unwrap_or_default(),
                                name: block.name.unwrap_or_default(),
                                arguments: block
                                    .input
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "{}".into()),
                            }),
                            _ => {}
                        }
                    }
                    Ok(ChatResult {
                        content,
                        tool_calls,
                        usage: Usage {
                            prompt_tokens: parsed
                                .usage
                                .as_ref()
                                .and_then(|u| u.input_tokens)
                                .unwrap_or(0),
                            completion_tokens: parsed
                                .usage
                                .as_ref()
                                .and_then(|u| u.output_tokens)
                                .unwrap_or(0),
                        },
                        model,
                        provider,
                    })
                }
            })
            .await
        }
    }

    fn role_str(r: &ChatRole) -> &'static str {
        match r {
            ChatRole::System => "user", // unused — system extracted above
            ChatRole::User => "user",
            ChatRole::Assistant => "assistant",
            ChatRole::Tool => "user",
        }
    }
}

// ---------- Google (Gemini) adapter ----------

pub mod google {
    use super::*;
    use serde_json::json;

    pub struct Google {
        name: String,
        base_url: String,
        api_key: String,
        model: String,
        timeout: Duration,
        max_retries: u32,
        client: reqwest::Client,
    }

    impl Google {
        pub fn new(
            name: impl Into<String>,
            base_url: impl Into<String>,
            api_key: impl Into<String>,
            model: impl Into<String>,
            timeout: Duration,
            max_retries: u32,
        ) -> Self {
            Self {
                name: name.into(),
                base_url: base_url.into().trim_end_matches('/').to_string(),
                api_key: api_key.into(),
                model: model.into(),
                timeout,
                max_retries,
                client: reqwest::Client::new(),
            }
        }
    }

    #[derive(Deserialize)]
    struct GResponse {
        candidates: Vec<GCandidate>,
        #[serde(rename = "usageMetadata")]
        usage_metadata: Option<GUsage>,
    }
    #[derive(Deserialize)]
    struct GCandidate {
        content: GContent,
    }
    #[derive(Deserialize)]
    struct GContent {
        parts: Vec<GPart>,
    }
    #[derive(Deserialize)]
    struct GPart {
        text: Option<String>,
        #[serde(rename = "functionCall")]
        function_call: Option<GFunctionCall>,
    }
    #[derive(Deserialize)]
    struct GFunctionCall {
        name: String,
        args: Option<serde_json::Value>,
    }
    #[derive(Deserialize)]
    struct GUsage {
        #[serde(rename = "promptTokenCount")]
        prompt_token_count: Option<u64>,
        #[serde(rename = "candidatesTokenCount")]
        candidates_token_count: Option<u64>,
    }

    #[async_trait]
    impl ModelProvider for Google {
        fn name(&self) -> &str {
            &self.name
        }
        fn model(&self) -> &str {
            &self.model
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                tool_calling: true,
                streaming: false,
                structured_output: true,
                vision: true,
            }
        }

        async fn chat(
            &self,
            messages: &[ChatMessage],
            tools: &[ToolSpec],
        ) -> ModelResult<ChatResult> {
            let provider = self.name.clone();
            let url = format!("{}/models/{}:generateContent", self.base_url, self.model);
            let api_key = self.api_key.clone();
            let model = self.model.clone();
            let max_retries = self.max_retries;
            let timeout = self.timeout;
            let client = self.client.clone();

            let contents: Vec<serde_json::Value> = messages
                .iter()
                .filter_map(|m| {
                    match m.role {
                        ChatRole::System => None, // systemInstruction below
                        ChatRole::Tool => Some(json!({
                            "role": "user",
                            "parts": [{ "functionResponse": {
                                "name": m.name.clone().unwrap_or_else(|| "tool".into()),
                                "response": { "result": m.content }
                            }}]
                        })),
                        ChatRole::Assistant => {
                            let mut parts = Vec::new();
                            if !m.content.is_empty() {
                                parts.push(json!({ "text": m.content }));
                            }
                            for t in m.tool_calls.iter().flatten() {
                                let args: serde_json::Value =
                                    serde_json::from_str(&t.arguments).unwrap_or(json!({}));
                                parts.push(
                                    json!({ "functionCall": { "name": t.name, "args": args } }),
                                );
                            }
                            Some(json!({ "role": "model", "parts": parts }))
                        }
                        ChatRole::User => Some(json!({
                            "role": "user",
                            "parts": [{ "text": m.content }]
                        })),
                    }
                })
                .collect();

            let system = messages
                .iter()
                .find(|m| m.role == ChatRole::System)
                .map(|m| json!({ "parts": [{ "text": m.content }] }));

            let tools_json = if tools.is_empty() {
                serde_json::Value::Null
            } else {
                json!([{ "functionDeclarations": tools.iter().map(|t| json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                })).collect::<Vec<_>>() }])
            };

            let mut body = json!({
                "contents": contents,
                "generationConfig": { "temperature": 0.3, "maxOutputTokens": 4096 },
            });
            if let Some(s) = system {
                body["systemInstruction"] = s;
            }
            if !tools.is_empty() {
                body["tools"] = tools_json;
            }

            with_retries(&provider, max_retries, timeout, || {
                let client = client.clone();
                let url = url.clone();
                let body = body.clone();
                let api_key = api_key.clone();
                let provider = provider.clone();
                let model = model.clone();
                async move {
                    let mut req = client.post(&url).json(&body);
                    if !api_key.is_empty() {
                        req = req.header("x-goog-api-key", &api_key);
                    }
                    let res = req.send().await.map_err(|e| {
                        if e.is_timeout() {
                            ModelError::Timeout
                        } else {
                            ModelError::Provider {
                                provider: provider.clone(),
                                message: e.to_string(),
                            }
                        }
                    })?;
                    let status = res.status();
                    if status.as_u16() == 401 || status.as_u16() == 403 {
                        return Err(ModelError::Auth {
                            provider: provider.clone(),
                        });
                    }
                    if status.as_u16() == 429 {
                        return Err(ModelError::RateLimited {
                            provider: provider.clone(),
                        });
                    }
                    if !status.is_success() {
                        let text = res.text().await.unwrap_or_default();
                        return Err(ModelError::Provider {
                            provider: provider.clone(),
                            message: format!("HTTP {status}: {}", &text[..text.len().min(300)]),
                        });
                    }
                    let parsed: GResponse = res.json().await.map_err(|e| ModelError::Provider {
                        provider: provider.clone(),
                        message: format!("bad response json: {e}"),
                    })?;
                    let candidate = parsed.candidates.into_iter().next().ok_or_else(|| {
                        ModelError::Provider {
                            provider: provider.clone(),
                            message: "no candidates".into(),
                        }
                    })?;
                    let mut content = String::new();
                    let mut tool_calls = Vec::new();
                    for part in candidate.content.parts {
                        if let Some(t) = part.text {
                            content.push_str(&t);
                        }
                        if let Some(fc) = part.function_call {
                            tool_calls.push(ToolCall {
                                id: format!("fc-{}", uuid::Uuid::new_v4()),
                                name: fc.name,
                                arguments: fc
                                    .args
                                    .map(|v| v.to_string())
                                    .unwrap_or_else(|| "{}".into()),
                            });
                        }
                    }
                    Ok(ChatResult {
                        content,
                        tool_calls,
                        usage: Usage {
                            prompt_tokens: parsed
                                .usage_metadata
                                .as_ref()
                                .and_then(|u| u.prompt_token_count)
                                .unwrap_or(0),
                            completion_tokens: parsed
                                .usage_metadata
                                .as_ref()
                                .and_then(|u| u.candidates_token_count)
                                .unwrap_or(0),
                        },
                        model,
                        provider,
                    })
                }
            })
            .await
        }
    }
}

// ---------- Mock adapter (offline, deterministic) ----------

/// Deterministic offline provider for demos, CI, and `rawmate run` without
/// API keys. Behavior is intentionally trivial and documented:
///
/// - Always replies with `mock response: <last user message>` and no tool
///   calls — UNLESS the last user message contains the literal string
///   `[tool]`, in which case it returns exactly one `ToolCall` named `echo`
///   with arguments `{}` (plus the same canned text as content).
pub mod mock {
    use super::*;

    pub struct Mock {
        name: String,
        model: String,
    }

    impl Mock {
        pub fn new(name: impl Into<String>, model: impl Into<String>) -> Self {
            Self {
                name: name.into(),
                model: model.into(),
            }
        }
    }

    #[async_trait]
    impl ModelProvider for Mock {
        fn name(&self) -> &str {
            &self.name
        }
        fn model(&self) -> &str {
            &self.model
        }
        fn capabilities(&self) -> Capabilities {
            Capabilities {
                tool_calling: true,
                streaming: false,
                structured_output: false,
                vision: false,
            }
        }

        async fn chat(
            &self,
            messages: &[ChatMessage],
            _tools: &[ToolSpec],
        ) -> ModelResult<ChatResult> {
            let last_user = messages
                .iter()
                .rev()
                .find(|m| m.role == ChatRole::User)
                .map(|m| m.content.as_str())
                .unwrap_or("");
            let content = format!("mock response: {last_user}");
            // Emit the tool call once — if a tool result is already in the
            // transcript, answer plainly so the loop terminates.
            let tool_calls = if last_user.contains("[tool]")
                && !messages.iter().any(|m| m.role == ChatRole::Tool)
            {
                vec![ToolCall {
                    id: "mock-tool-1".into(),
                    name: "echo".into(),
                    arguments: r#"{"text":"mock tool call"}"#.into(),
                }]
            } else {
                Vec::new()
            };
            Ok(ChatResult {
                content: content.clone(),
                tool_calls,
                usage: Usage {
                    prompt_tokens: messages.iter().map(|m| m.content.len() as u64).sum(),
                    completion_tokens: content.len() as u64,
                },
                model: self.model.clone(),
                provider: self.name.clone(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_plain_message_returns_text_no_tool_calls() {
        let provider = mock::Mock::new("mock", "mock-1");
        let result = provider
            .chat(&[ChatMessage::user("hello there")], &[])
            .await
            .unwrap();
        assert_eq!(result.content, "mock response: hello there");
        assert!(result.tool_calls.is_empty());
        assert_eq!(result.model, "mock-1");
        assert_eq!(result.provider, "mock");
        assert!(provider.capabilities().tool_calling);
    }

    #[tokio::test]
    async fn mock_tool_marker_returns_echo_tool_call() {
        let provider = mock::Mock::new("mock", "mock-1");
        let result = provider
            .chat(&[ChatMessage::user("please run [tool] now")], &[])
            .await
            .unwrap();
        assert_eq!(result.tool_calls.len(), 1);
        let call = &result.tool_calls[0];
        assert_eq!(call.name, "echo");
        assert_eq!(call.arguments, r#"{"text":"mock tool call"}"#);
        assert!(!call.id.is_empty());
    }

    #[tokio::test]
    async fn mock_tool_call_fires_only_once() {
        let provider = mock::Mock::new("mock", "mock-1");
        let messages = vec![
            ChatMessage::user("run [tool]"),
            ChatMessage::tool_result("mock-tool-1", "{\"echo\":\"x\"}"),
        ];
        let result = provider.chat(&messages, &[]).await.unwrap();
        assert!(result.tool_calls.is_empty());
    }

    #[test]
    fn tool_spec_serializes() {
        let t = ToolSpec {
            name: "echo".into(),
            description: "echo".into(),
            parameters: serde_json::json!({"type":"object","properties":{}}),
        };
        let v = serde_json::to_value(&t).unwrap();
        assert_eq!(v["name"], "echo");
    }

    #[test]
    fn mock_factory_builds_without_key() {
        let provider = build_provider(ProviderConfig {
            name: "mock".into(),
            kind: "mock".into(),
            base_url: None,
            api_key: None,
            model: "mock-1".into(),
            timeout: Duration::from_secs(60),
            max_retries: 0,
        })
        .unwrap();
        assert_eq!(provider.name(), "mock");
        assert_eq!(provider.model(), "mock-1");
        assert!(provider.capabilities().tool_calling);
    }

    #[test]
    fn capabilities_default_off() {
        let c = Capabilities::default();
        assert!(!c.tool_calling);
    }

    #[tokio::test]
    async fn google_uses_header_not_query_key() {
        use std::io::{Read, Write};
        use std::sync::{Arc, Mutex};

        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(String::new()));
        let cap = captured.clone();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut tmp).unwrap();
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            *cap.lock().unwrap() = String::from_utf8_lossy(&buf).to_string();
            let body = r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]}}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            stream.write_all(resp.as_bytes()).unwrap();
        });

        let provider = build_provider(ProviderConfig {
            name: "google".into(),
            kind: "google".into(),
            base_url: Some(format!("http://{addr}")),
            api_key: Some("test-key-123".into()),
            model: "gemini-2.0-flash".into(),
            timeout: Duration::from_secs(5),
            max_retries: 0,
        })
        .unwrap();

        let res = provider
            .chat(&[ChatMessage::user("hi")], &[])
            .await
            .unwrap();
        assert_eq!(res.content, "ok");

        let head = captured.lock().unwrap().clone();
        let request_line = head.lines().next().unwrap_or("");
        assert!(
            !request_line.contains("test-key-123") && !request_line.contains("?key="),
            "API key leaked into request URL: {request_line}"
        );
        assert!(
            head.to_lowercase().contains("x-goog-api-key: test-key-123"),
            "expected x-goog-api-key header, got: {head}"
        );
        handle.join().unwrap();
    }
}
