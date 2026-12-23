//! Multi-provider LLM client with rate limiting and retry logic
//!
//! This module provides a provider-agnostic AI client with:
//! - Support for OpenAI, Anthropic, Gemini, and Mistral
//! - Automatic rate limiting
//! - Exponential backoff retry logic
//! - Token counting and truncation

use crate::providers::{
    anthropic::AnthropicProvider, gemini::GeminiProvider, mistral::MistralProvider,
    openai::OpenAiProvider, ChatResponse as ProviderChatResponse, ImageInput, LlmProvider, Message,
    MessageRole,
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::{Duration, Instant};
use thiserror::Error;
use tiktoken_rs::{bpe_for_model, CoreBPE};
use tokio::sync::Semaphore;
use tokio::time::sleep;
use tracing::{debug, info, instrument, warn};

/// Errors that can occur during AI operations
#[derive(Debug, Error)]
pub enum AiClientError {
    #[error("OpenAI API error: {0}")]
    OpenAI(#[from] async_openai::error::OpenAIError),

    #[error("Rate limit exceeded, retry after {retry_after_secs} seconds")]
    RateLimited { retry_after_secs: u64 },

    #[error("Token limit exceeded: {used} tokens used, {limit} allowed")]
    TokenLimitExceeded { used: usize, limit: usize },

    #[error("The AI provider did not answer within {0} ms")]
    Timeout(u64),

    #[error("Max retries ({0}) exceeded")]
    MaxRetriesExceeded(u32),

    #[error("Invalid model: {0}")]
    InvalidModel(String),

    #[error("Tokenizer error: {0}")]
    TokenizerError(String),

    #[error("Empty response from API")]
    EmptyResponse,

    #[error("Configuration error: {0}")]
    Config(String),
}

impl AiClientError {
    /// The API error body of a provider call, when the provider answered
    /// with one.
    fn api_error(&self) -> Option<&async_openai::error::ApiError> {
        match self {
            AiClientError::OpenAI(async_openai::error::OpenAIError::ApiError(e)) => {
                Some(&e.api_error)
            }
            _ => None,
        }
    }

    /// The Lumen gateway code (one of [`crate::gateway_codes`]) of an error
    /// the gateway answered with, if this is one. An `LM-` code Scrapix does
    /// not know is not one: that error stays an ordinary API error.
    pub fn gateway_code(&self) -> Option<&str> {
        self.api_error()?
            .code
            .as_deref()
            .filter(|code| crate::gateway_codes::is_known(code))
    }

    /// The gateway's own message for a [`gateway_code`](Self::gateway_code) error.
    pub fn gateway_message(&self) -> Option<&str> {
        self.gateway_code()?;
        self.api_error().map(|e| e.message.as_str())
    }
}

/// Configuration for the AI client
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AiClientConfig {
    /// API key for the selected provider
    pub api_key: String,

    /// Provider name: "openai", "anthropic", "gemini", "mistral"
    #[serde(default = "default_provider")]
    pub provider: String,

    /// Base URL for API (for OpenAI-compatible APIs)
    #[serde(default)]
    pub base_url: Option<String>,

    /// Organization ID (optional, OpenAI only)
    #[serde(default)]
    pub org_id: Option<String>,

    /// Maximum concurrent requests
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_requests: usize,

    /// Maximum retries for failed requests
    #[serde(default = "default_max_retries")]
    pub max_retries: u32,

    /// Base delay for exponential backoff (ms)
    #[serde(default = "default_retry_delay_ms")]
    pub retry_delay_ms: u64,

    /// How long one attempt may take (ms). A call, retries included, may take
    /// twice that, not counting its wait for one of the concurrent requests.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,

    /// Send the `x-lumen-metadata` header (OpenAI provider only): set when
    /// `base_url` is a Lumen gateway.
    #[serde(default)]
    pub lumen_metadata: bool,
}

fn default_provider() -> String {
    "anthropic".to_string()
}
fn default_max_concurrent() -> usize {
    10
}
fn default_max_retries() -> u32 {
    3
}
fn default_retry_delay_ms() -> u64 {
    1000
}
/// More than the 10 minutes a Lumen gateway gives a request, so that its own
/// answer comes first. A dense page read by a vision model takes minutes.
fn default_timeout_ms() -> u64 {
    660_000
}

impl Default for AiClientConfig {
    fn default() -> Self {
        Self {
            api_key: String::new(),
            provider: default_provider(),
            base_url: None,
            org_id: None,
            max_concurrent_requests: default_max_concurrent(),
            max_retries: default_max_retries(),
            retry_delay_ms: default_retry_delay_ms(),
            timeout_ms: default_timeout_ms(),
            lumen_metadata: false,
        }
    }
}

/// Response from a chat completion request
#[derive(Debug, Clone)]
pub struct ChatResponse {
    /// The generated text
    pub content: String,

    /// Model used for generation
    pub model: String,

    /// Number of prompt tokens used
    pub prompt_tokens: u32,

    /// Number of completion tokens used
    pub completion_tokens: u32,

    /// Total tokens used
    pub total_tokens: u32,

    /// Finish reason
    pub finish_reason: Option<String>,

    /// What the call cost in micro-USD, when the gateway reported it.
    pub cost_micro_usd: Option<u64>,
}

impl ChatResponse {
    /// Whether the answer was cut at the output token limit, in the words of
    /// any provider.
    pub fn is_truncated(&self) -> bool {
        self.finish_reason.as_deref().is_some_and(|reason| {
            matches!(
                reason.to_ascii_lowercase().as_str(),
                "length" | "max_tokens" | "model_length" | "model_context_window_exceeded"
            )
        })
    }
}

impl From<ProviderChatResponse> for ChatResponse {
    fn from(r: ProviderChatResponse) -> Self {
        Self {
            content: r.content,
            model: r.model,
            prompt_tokens: r.prompt_tokens,
            completion_tokens: r.completion_tokens,
            total_tokens: r.total_tokens,
            finish_reason: r.finish_reason,
            cost_micro_usd: r.cost_micro_usd,
        }
    }
}

/// Emitted on every successful LLM call for usage tracking.
#[derive(Debug, Clone)]
pub struct AiUsageEvent {
    pub provider: String,
    pub model: String,
    pub prompt_tokens: u32,
    pub completion_tokens: u32,
    pub total_tokens: u32,
    pub duration_ms: u64,
    /// What the call cost in micro-USD, as the Lumen gateway settled it
    /// (`x-lumen-cost-micro-usd`). `None` when the server did not say.
    pub cost_micro_usd: Option<u64>,
    pub timestamp: chrono::DateTime<chrono::Utc>,
    /// Attribution of the call (job, account, feature, page), when the
    /// caller ran it inside [`AI_USAGE_CONTEXT`].
    pub context: Option<AiUsageContext>,
}

/// Who an LLM call is made for. Set by a caller around its AI calls with
/// `AI_USAGE_CONTEXT.scope(ctx, fut)`; the client copies it onto every
/// [`AiUsageEvent`] emitted while the scoped future runs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AiUsageContext {
    pub job_id: String,
    pub account_id: Option<String>,
    /// Feature that made the call (e.g. `ai_summary`, `ai_extraction`)
    pub feature: String,
    pub url: String,
}

tokio::task_local! {
    /// Attribution for AI usage events emitted by calls made inside this scope.
    pub static AI_USAGE_CONTEXT: AiUsageContext;
}

tokio::task_local! {
    /// Running totals of the LLM calls made inside this scope: a caller
    /// that wants to know what some work used (a crawled page, a `/scrape`)
    /// runs it in `AI_USAGE_TALLY.scope(tally.clone(), fut)` and reads
    /// [`AiUsageTally::totals`] after.
    pub static AI_USAGE_TALLY: Arc<AiUsageTally>;
}

/// Thread-safe running totals of LLM calls (see [`AI_USAGE_TALLY`]).
#[derive(Debug, Default)]
pub struct AiUsageTally {
    totals: parking_lot::Mutex<scrapix_core::AiUsage>,
}

impl AiUsageTally {
    /// A new, empty tally to scope work in.
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Count one successful call.
    fn record(&self, response: &ProviderChatResponse) {
        self.totals.lock().add(&scrapix_core::AiUsage {
            calls: 1,
            prompt_tokens: u64::from(response.prompt_tokens),
            completion_tokens: u64::from(response.completion_tokens),
            cost_micro_usd: response.cost_micro_usd.unwrap_or(0),
        });
    }

    /// The calls counted so far.
    pub fn totals(&self) -> scrapix_core::AiUsage {
        *self.totals.lock()
    }
}

/// Receiver end of the AI usage tracking channel.
pub type AiUsageReceiver = tokio::sync::mpsc::UnboundedReceiver<AiUsageEvent>;

/// Sending end of the AI usage tracking channel.
pub type AiUsageSender = tokio::sync::mpsc::UnboundedSender<AiUsageEvent>;

/// AI client wrapper with rate limiting and retries
pub struct AiClient {
    provider: Box<dyn LlmProvider>,
    config: AiClientConfig,
    semaphore: Arc<Semaphore>,
    usage_tx: Option<AiUsageSender>,
}

impl AiClient {
    /// Create a new AI client with the given configuration
    pub fn new(config: AiClientConfig) -> Result<Self, AiClientError> {
        if config.api_key.is_empty() {
            return Err(AiClientError::Config("API key is required".to_string()));
        }

        let provider: Box<dyn LlmProvider> = match config.provider.as_str() {
            "openai" => Box::new(
                OpenAiProvider::new(&config.api_key, config.base_url.as_deref())
                    .with_lumen_metadata(config.lumen_metadata),
            ),
            "anthropic" => Box::new(AnthropicProvider::new(&config.api_key)),
            "gemini" => Box::new(GeminiProvider::new(&config.api_key)),
            "mistral" => Box::new(MistralProvider::new(&config.api_key)),
            other => {
                return Err(AiClientError::Config(format!(
                    "Unknown provider '{}'. Supported: openai, anthropic, gemini, mistral",
                    other
                )));
            }
        };

        let semaphore = Arc::new(Semaphore::new(config.max_concurrent_requests));

        Ok(Self {
            provider,
            config,
            semaphore,
            usage_tx: None,
        })
    }

    /// Create a new AI client with usage tracking enabled.
    /// Returns the client and a receiver that emits an `AiUsageEvent` for every successful LLM call.
    pub fn with_usage_tracking(
        config: AiClientConfig,
    ) -> Result<(Self, AiUsageReceiver), AiClientError> {
        let mut client = Self::new(config)?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.usage_tx = Some(tx);
        Ok((client, rx))
    }

    /// Emit an `AiUsageEvent` on `tx` for every successful LLM call (for
    /// several clients feeding one receiver).
    pub fn with_usage_sender(mut self, tx: AiUsageSender) -> Self {
        self.usage_tx = Some(tx);
        self
    }

    /// Create a client from environment variables.
    ///
    /// Reads `AI_PROVIDER` (default: "anthropic") and the corresponding API key:
    /// - anthropic: `ANTHROPIC_API_KEY`
    /// - openai: `OPENAI_API_KEY`
    /// - gemini: `GOOGLE_GEMINI_API_KEY`
    /// - mistral: `MISTRAL_API_KEY`
    pub fn from_env() -> Result<Self, AiClientError> {
        let provider = std::env::var("AI_PROVIDER").unwrap_or_else(|_| "anthropic".to_string());

        let api_key = match provider.as_str() {
            "openai" => std::env::var("OPENAI_API_KEY")
                .map_err(|_| AiClientError::Config("OPENAI_API_KEY not set".to_string()))?,
            "anthropic" => std::env::var("ANTHROPIC_API_KEY")
                .map_err(|_| AiClientError::Config("ANTHROPIC_API_KEY not set".to_string()))?,
            "gemini" => std::env::var("GOOGLE_GEMINI_API_KEY")
                .map_err(|_| AiClientError::Config("GOOGLE_GEMINI_API_KEY not set".to_string()))?,
            "mistral" => std::env::var("MISTRAL_API_KEY")
                .map_err(|_| AiClientError::Config("MISTRAL_API_KEY not set".to_string()))?,
            other => {
                return Err(AiClientError::Config(format!(
                    "Unknown AI_PROVIDER '{}'. Supported: openai, anthropic, gemini, mistral",
                    other
                )));
            }
        };

        let config = AiClientConfig {
            api_key,
            provider,
            base_url: std::env::var("OPENAI_API_BASE").ok(),
            org_id: std::env::var("OPENAI_ORG_ID").ok(),
            ..Default::default()
        };

        Self::new(config)
    }

    /// Create a client from environment variables with usage tracking enabled.
    /// Returns the client and a receiver for `AiUsageEvent`s.
    pub fn from_env_with_tracking() -> Result<(Self, AiUsageReceiver), AiClientError> {
        let mut client = Self::from_env()?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        client.usage_tx = Some(tx);
        Ok((client, rx))
    }

    /// A vision-capable default model for a provider, used by OCR when no
    /// model is configured (`OCR_MODEL`).
    pub fn default_vision_model(provider: &str) -> &'static str {
        match provider {
            "openai" => "gpt-5-mini",
            "gemini" => "gemini-2.5-flash",
            "mistral" => "mistral-small-latest",
            _ => "claude-haiku-4-5-20251001",
        }
    }

    /// Get a tokenizer for a specific model.
    /// Uses gpt-4 tokenizer as a reasonable approximation for all models.
    /// tiktoken-rs builds each tokenizer once and shares it.
    pub fn get_tokenizer(model: &str) -> Result<&'static CoreBPE, AiClientError> {
        let tiktoken_model = match model {
            m if m.starts_with("gpt-4") || m.starts_with("gpt-5") => "gpt-4",
            m if m.starts_with("gpt-3.5") => "gpt-3.5-turbo",
            _ => "gpt-4", // Default to gpt-4 tokenizer for non-OpenAI models
        };

        bpe_for_model(tiktoken_model).map_err(|e| AiClientError::TokenizerError(e.to_string()))
    }

    /// Count tokens in a text for a specific model
    pub fn count_tokens(text: &str, model: &str) -> Result<usize, AiClientError> {
        let bpe = Self::get_tokenizer(model)?;
        Ok(bpe.encode_with_special_tokens(text).len())
    }

    /// Truncate text to fit within a token limit, on a character boundary: a
    /// rare character is several tokens, and the limit may fall inside one.
    pub fn truncate_to_tokens(
        text: &str,
        max_tokens: usize,
        model: &str,
    ) -> Result<String, AiClientError> {
        let bpe = Self::get_tokenizer(model)?;
        let tokens = bpe.encode_with_special_tokens(text);

        if tokens.len() <= max_tokens {
            return Ok(text.to_string());
        }

        let truncated_tokens: Vec<u32> = tokens.into_iter().take(max_tokens).collect();
        let bytes = bpe
            .decode_bytes(&truncated_tokens)
            .map_err(|e| AiClientError::TokenizerError(e.to_string()))?;
        String::from_utf8(bytes).or_else(|e| {
            let valid = e.utf8_error().valid_up_to();
            let mut bytes = e.into_bytes();
            bytes.truncate(valid);
            String::from_utf8(bytes).map_err(|e| AiClientError::TokenizerError(e.to_string()))
        })
    }

    /// Send a chat completion request with retry logic
    #[instrument(skip(self, messages), fields(model = %model))]
    pub async fn chat(
        &self,
        messages: Vec<Message>,
        model: &str,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<ChatResponse, AiClientError> {
        self.call_with_retries(|| {
            self.provider
                .chat(messages.clone(), model, max_tokens, temperature)
        })
        .await
    }

    /// Send a single-turn vision request (one image plus a text prompt)
    /// with the same rate limiting, retries and usage tracking as
    /// [`Self::chat`]. `model` must accept image input.
    #[instrument(skip(self, system, prompt, image), fields(model = %model, image_bytes = image.data.len()))]
    pub async fn vision_chat(
        &self,
        system: &str,
        prompt: &str,
        image: &ImageInput,
        model: &str,
        max_tokens: Option<u32>,
    ) -> Result<ChatResponse, AiClientError> {
        self.call_with_retries(|| {
            self.provider
                .vision(system, prompt, image, model, max_tokens)
        })
        .await
    }

    /// The configured provider name (`anthropic`, `openai`, ...).
    pub fn provider_name(&self) -> &str {
        &self.config.provider
    }

    /// Rate limiting, exponential-backoff retries and usage tracking around
    /// one provider call.
    async fn call_with_retries<F, Fut>(&self, mut call: F) -> Result<ChatResponse, AiClientError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<ProviderChatResponse, AiClientError>>,
    {
        let mut call_start = None;
        let attempt_timeout = Duration::from_millis(self.config.timeout_ms);
        // What the call may still take. Waiting for a permit is not counted.
        let mut left = attempt_timeout * 2;

        let mut attempt = 0;
        let mut last_error: Option<AiClientError> = None;
        // `max_retries` counts total attempts; 0 still makes one call.
        let max_attempts = self.config.max_retries.max(1);

        while attempt < max_attempts {
            attempt += 1;

            let permit = self.semaphore.acquire().await.map_err(|_| {
                AiClientError::Config("Semaphore closed, client is shutting down".to_string())
            })?;
            let attempt_start = Instant::now();
            let call_start = *call_start.get_or_insert(attempt_start);
            let timeout = attempt_timeout.min(left);
            let result = tokio::time::timeout(timeout, call())
                .await
                .unwrap_or_else(|_| Err(AiClientError::Timeout(timeout.as_millis() as u64)));
            // Others may call while this one waits to try again.
            drop(permit);
            left = left.saturating_sub(attempt_start.elapsed());

            match result {
                Ok(response) => {
                    let duration_ms = call_start.elapsed().as_millis() as u64;
                    info!(
                        model = %response.model,
                        prompt_tokens = response.prompt_tokens,
                        completion_tokens = response.completion_tokens,
                        total_tokens = response.total_tokens,
                        duration_ms,
                        "LLM call completed"
                    );

                    let _ = AI_USAGE_TALLY.try_with(|tally| tally.record(&response));

                    // Emit usage event if tracking is enabled
                    if let Some(ref tx) = self.usage_tx {
                        if let Err(e) = tx.send(AiUsageEvent {
                            provider: self.config.provider.clone(),
                            model: response.model.clone(),
                            prompt_tokens: response.prompt_tokens,
                            completion_tokens: response.completion_tokens,
                            total_tokens: response.total_tokens,
                            duration_ms,
                            cost_micro_usd: response.cost_micro_usd,
                            timestamp: chrono::Utc::now(),
                            context: AI_USAGE_CONTEXT.try_with(|c| c.clone()).ok(),
                        }) {
                            debug!("Usage tracking channel closed: {}", e);
                        }
                    }

                    return Ok(response.into());
                }
                Err(e) => {
                    warn!(attempt, error = %e, "Chat request failed");

                    if !Self::is_retryable(&e) {
                        return Err(e);
                    }

                    last_error = Some(e);
                    if attempt == max_attempts {
                        break;
                    }

                    let delay = self.config.retry_delay_ms * 2u64.pow(attempt - 1);
                    left = left.saturating_sub(Duration::from_millis(delay));
                    if left.is_zero() {
                        break;
                    }
                    debug!(delay_ms = delay, "Retrying after delay");
                    sleep(Duration::from_millis(delay)).await;
                }
            }
        }

        Err(last_error.unwrap_or(AiClientError::MaxRetriesExceeded(self.config.max_retries)))
    }

    /// Simple chat with system and user message
    pub async fn simple_chat(
        &self,
        system_prompt: &str,
        user_message: &str,
        model: &str,
        max_tokens: Option<u32>,
    ) -> Result<ChatResponse, AiClientError> {
        let messages = vec![
            Message {
                role: MessageRole::System,
                content: system_prompt.to_string(),
            },
            Message {
                role: MessageRole::User,
                content: user_message.to_string(),
            },
        ];

        self.chat(messages, model, max_tokens, None).await
    }

    /// Check if an error is retryable
    fn is_retryable(error: &AiClientError) -> bool {
        // A known gateway refusal (budget, key, model, request) is final:
        // asking again gets the same answer.
        if error.gateway_code().is_some() {
            return false;
        }
        matches!(
            error,
            AiClientError::RateLimited { .. }
                | AiClientError::Timeout(_)
                | AiClientError::OpenAI(async_openai::error::OpenAIError::ApiError(_))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_count_tokens() {
        let text = "Hello, world! This is a test.";
        let count = AiClient::count_tokens(text, "gpt-4").unwrap();
        assert!(count > 0);
        assert!(count < 20);
    }

    #[test]
    fn test_truncate_to_tokens() {
        let text = "Hello, world! This is a test of the token truncation functionality.";
        let truncated = AiClient::truncate_to_tokens(text, 5, "gpt-4").unwrap();

        let original_tokens = AiClient::count_tokens(text, "gpt-4").unwrap();
        let truncated_tokens = AiClient::count_tokens(&truncated, "gpt-4").unwrap();

        assert!(truncated_tokens <= 5);
        assert!(truncated_tokens < original_tokens);
    }

    #[test]
    fn truncation_never_fails_inside_a_character() {
        let text = "\u{1F9D1}\u{200D}\u{1F680}\u{9F98}語".repeat(40);
        for limit in 0..200 {
            let truncated = AiClient::truncate_to_tokens(&text, limit, "gpt-4").unwrap();
            assert!(text.starts_with(&truncated), "{limit}");
            assert!(limit < 4 || !truncated.is_empty(), "{limit}");
        }
    }

    #[test]
    fn test_config_defaults() {
        let config = AiClientConfig::default();
        assert_eq!(config.provider, "anthropic");
        assert_eq!(config.max_concurrent_requests, 10);
        assert_eq!(config.max_retries, 3);
        assert_eq!(config.retry_delay_ms, 1000);
        assert_eq!(config.timeout_ms, 660_000);
    }

    #[test]
    fn test_client_creation_requires_api_key() {
        let config = AiClientConfig::default();
        let result = AiClient::new(config);
        assert!(matches!(result, Err(AiClientError::Config(_))));
    }

    #[test]
    fn test_client_creation_with_api_key() {
        let config = AiClientConfig {
            api_key: "test-key".to_string(),
            ..Default::default()
        };
        let result = AiClient::new(config);
        assert!(result.is_ok());
    }

    #[test]
    fn test_unknown_provider() {
        let config = AiClientConfig {
            api_key: "test-key".to_string(),
            provider: "unknown".to_string(),
            ..Default::default()
        };
        let result = AiClient::new(config);
        assert!(matches!(result, Err(AiClientError::Config(_))));
    }

    #[test]
    fn test_all_providers_create() {
        for provider in &["openai", "anthropic", "gemini", "mistral"] {
            let config = AiClientConfig {
                api_key: "test-key".to_string(),
                provider: provider.to_string(),
                ..Default::default()
            };
            let result = AiClient::new(config);
            assert!(result.is_ok(), "Failed to create provider: {}", provider);
        }
    }

    #[tokio::test]
    async fn test_zero_retries_still_calls_provider() {
        // Nothing listens on port 1, so the one attempt fails with a transport
        // error; before the fix no attempt was made at all.
        let client = AiClient::new(AiClientConfig {
            api_key: "test-key".to_string(),
            provider: "openai".to_string(),
            base_url: Some("http://127.0.0.1:1".to_string()),
            max_retries: 0,
            timeout_ms: 2000,
            ..Default::default()
        })
        .unwrap();
        let result = client
            .chat(
                vec![Message {
                    role: crate::providers::MessageRole::User,
                    content: "hi".to_string(),
                }],
                "gpt-4",
                None,
                None,
            )
            .await;
        assert!(result.is_err());
        assert!(!matches!(result, Err(AiClientError::MaxRetriesExceeded(_))));
    }

    #[test]
    fn test_tokenizer_for_non_openai_models() {
        // All non-OpenAI models should fall back to gpt-4 tokenizer
        let count = AiClient::count_tokens("Hello world", "claude-sonnet-4-6").unwrap();
        assert!(count > 0);
        let count = AiClient::count_tokens("Hello world", "gemini-3").unwrap();
        assert!(count > 0);
        let count = AiClient::count_tokens("Hello world", "mistral-3").unwrap();
        assert!(count > 0);
    }
}

#[cfg(test)]
mod gateway_tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AiClient {
        AiClient::new(AiClientConfig {
            api_key: "test-key".to_string(),
            provider: "openai".to_string(),
            base_url: Some(format!("{}/v1", server.uri())),
            max_retries: 3,
            retry_delay_ms: 1,
            ..Default::default()
        })
        .unwrap()
    }

    fn user_message() -> Vec<Message> {
        vec![Message {
            role: MessageRole::User,
            content: "hi".to_string(),
        }]
    }

    #[tokio::test]
    async fn a_usage_sender_gets_one_event_per_call() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "hello"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
            })))
            .mount(&server)
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = client(&server).with_usage_sender(tx);

        client
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap();

        let event = rx.try_recv().unwrap();
        assert_eq!(event.provider, "openai");
        assert_eq!(event.total_tokens, 5);
        assert!(rx.try_recv().is_err());
    }

    /// Calls made inside an `AI_USAGE_TALLY` scope add up; the Lumen cost
    /// header lands in the totals and on the usage event; calls outside the
    /// scope are not counted.
    #[tokio::test]
    async fn a_tally_sums_the_calls_made_in_its_scope() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({
                        "id": "chatcmpl-1",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "gpt-4o-mini",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "hello"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
                    }))
                    .insert_header("x-lumen-cost-micro-usd", "150"),
            )
            .mount(&server)
            .await;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let client = AiClient::new(AiClientConfig {
            api_key: "test-key".to_string(),
            provider: "openai".to_string(),
            base_url: Some(format!("{}/v1", server.uri())),
            lumen_metadata: true,
            ..Default::default()
        })
        .unwrap()
        .with_usage_sender(tx);

        let tally = AiUsageTally::new();
        AI_USAGE_TALLY
            .scope(tally.clone(), async {
                let (a, b) = tokio::join!(
                    client.chat(user_message(), "gpt-4o-mini", None, None),
                    client.chat(user_message(), "gpt-4o-mini", None, None)
                );
                a.unwrap();
                b.unwrap();
            })
            .await;
        client
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap();

        assert_eq!(
            tally.totals(),
            scrapix_core::AiUsage {
                calls: 2,
                prompt_tokens: 6,
                completion_tokens: 4,
                cost_micro_usd: 300,
            }
        );
        assert_eq!(rx.try_recv().unwrap().cost_micro_usd, Some(150));
    }

    fn lumen_error(code: &str) -> serde_json::Value {
        json!({"error": {"code": code, "message": "refused by lumen", "type": "lumen_error"}})
    }

    #[tokio::test]
    async fn gateway_errors_are_not_retried() {
        for (status, code) in [
            (402, crate::gateway_codes::BUDGET_EXCEEDED),
            (401, crate::gateway_codes::KEY_REFUSED),
            (404, crate::gateway_codes::UNKNOWN_MODEL),
            (400, crate::gateway_codes::INVALID_REQUEST),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/v1/chat/completions"))
                .respond_with(ResponseTemplate::new(status).set_body_json(lumen_error(code)))
                .mount(&server)
                .await;

            let err = client(&server)
                .chat(user_message(), "gpt-4o-mini", None, None)
                .await
                .unwrap_err();

            assert_eq!(err.gateway_code(), Some(code), "status {status}");
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                1,
                "{code} must not be retried"
            );
        }
    }

    /// Only the four known codes are final: an unknown `LM-` code is an
    /// ordinary API error, retried as any other.
    #[tokio::test]
    async fn unknown_gateway_codes_are_retried_like_other_api_errors() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(409).set_body_json(lumen_error("LM-9999")))
            .mount(&server)
            .await;

        let err = client(&server)
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap_err();

        assert_eq!(err.gateway_code(), None);
        assert_eq!(err.gateway_message(), None);
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    fn answer() -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            "created": 1,
            "model": "gpt-4o-mini",
            "choices": [{
                "index": 0,
                "message": {"role": "assistant", "content": "ok"},
                "finish_reason": "stop"
            }]
        }))
    }

    /// A client with short limits, for a provider that stalls.
    fn hurried_client(server: &MockServer, config: AiClientConfig) -> AiClient {
        AiClient::new(AiClientConfig {
            api_key: "test-key".to_string(),
            provider: "openai".to_string(),
            base_url: Some(format!("{}/v1", server.uri())),
            ..config
        })
        .unwrap()
    }

    /// Every attempt is cut, and so is the call as a whole, however many
    /// retries it has.
    #[tokio::test]
    async fn a_provider_that_never_answers_does_not_hold_a_call() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(answer().set_delay(Duration::from_secs(20)))
            .mount(&server)
            .await;
        let client = hurried_client(
            &server,
            AiClientConfig {
                timeout_ms: 300,
                max_retries: 50,
                retry_delay_ms: 1,
                ..Default::default()
            },
        );

        let started = Instant::now();
        let err = client
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap_err();

        assert!(matches!(err, AiClientError::Timeout(_)), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let attempts = server.received_requests().await.unwrap().len();
        assert!((2..=3).contains(&attempts), "{attempts} attempts");
    }

    #[tokio::test]
    async fn an_attempt_that_timed_out_is_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(answer().set_delay(Duration::from_secs(20)))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(answer())
            .mount(&server)
            .await;
        let client = hurried_client(
            &server,
            AiClientConfig {
                timeout_ms: 1000,
                retry_delay_ms: 1,
                ..Default::default()
            },
        );

        let response = client
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap();

        assert_eq!(response.content, "ok");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    /// A call waiting to try again leaves its place to the others.
    #[tokio::test]
    async fn a_call_in_backoff_does_not_block_the_others() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(409).set_body_json(lumen_error("LM-9999")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(answer())
            .mount(&server)
            .await;
        let client = hurried_client(
            &server,
            AiClientConfig {
                max_concurrent_requests: 1,
                retry_delay_ms: 3000,
                ..Default::default()
            },
        );

        let failing = client.chat(user_message(), "gpt-4o-mini", None, None);
        let other = async {
            while server.received_requests().await.unwrap().is_empty() {
                sleep(Duration::from_millis(10)).await;
            }
            let started = Instant::now();
            client
                .chat(user_message(), "gpt-4o-mini", None, None)
                .await
                .unwrap();
            started.elapsed()
        };
        let (failing, waited) = tokio::join!(failing, other);

        assert!(waited < Duration::from_secs(2), "{waited:?}");
        assert_eq!(failing.unwrap().content, "ok");
    }

    #[tokio::test]
    async fn an_unknown_gateway_code_on_a_503_is_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(503).set_body_json(lumen_error("LM-5003")))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }]
            })))
            .mount(&server)
            .await;

        let response = client(&server)
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap();

        assert_eq!(response.content, "ok");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn non_gateway_api_errors_have_no_gateway_code() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(400).set_body_json(
                json!({"error": {"code": "invalid_api_key", "message": "no", "type": "x"}}),
            ))
            .mount(&server)
            .await;

        let err = client(&server)
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap_err();

        assert_eq!(err.gateway_code(), None);
    }

    #[tokio::test]
    async fn server_errors_are_still_retried() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "ok"},
                    "finish_reason": "stop"
                }]
            })))
            .mount(&server)
            .await;

        let response = client(&server)
            .chat(user_message(), "gpt-4o-mini", None, None)
            .await
            .unwrap();

        assert_eq!(response.content, "ok");
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}
