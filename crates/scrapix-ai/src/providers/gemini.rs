//! Google Gemini provider using native HTTP API

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};

use super::{ChatResponse, ImageInput, LlmProvider, Message, MessageRole};
use crate::client::AiClientError;

const GEMINI_API_URL: &str = "https://generativelanguage.googleapis.com/v1beta/models";

/// Google Gemini provider
pub struct GeminiProvider {
    client: Client,
    base_url: String,
    api_key: String,
}

impl GeminiProvider {
    pub fn new(api_key: &str) -> Self {
        Self {
            client: Client::new(),
            base_url: GEMINI_API_URL.to_string(),
            api_key: api_key.to_string(),
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    system_instruction: Option<GeminiSystemInstruction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GeminiGenerationConfig>,
}

#[derive(Serialize)]
struct GeminiContent {
    role: String,
    parts: Vec<GeminiPart>,
}

#[derive(Serialize)]
struct GeminiSystemInstruction {
    parts: Vec<GeminiPart>,
}

#[derive(Serialize, Deserialize)]
struct GeminiPart {
    text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiGenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct GeminiVisionRequest<'a> {
    contents: Vec<GeminiVisionContent<'a>>,
    system_instruction: GeminiSystemInstruction,
    #[serde(skip_serializing_if = "Option::is_none")]
    generation_config: Option<GeminiGenerationConfig>,
}

#[derive(Serialize)]
struct GeminiVisionContent<'a> {
    role: &'static str,
    parts: Vec<GeminiVisionPart<'a>>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum GeminiVisionPart<'a> {
    InlineData { inline_data: GeminiInlineData<'a> },
    Text { text: &'a str },
}

#[derive(Serialize)]
struct GeminiInlineData<'a> {
    mime_type: &'a str,
    data: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiResponse {
    candidates: Vec<GeminiCandidate>,
    #[serde(default)]
    usage_metadata: Option<GeminiUsageMetadata>,
    model_version: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiCandidate {
    content: GeminiContentResponse,
    finish_reason: Option<String>,
}

#[derive(Deserialize)]
struct GeminiContentResponse {
    parts: Vec<GeminiPart>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GeminiUsageMetadata {
    #[serde(default)]
    prompt_token_count: u32,
    #[serde(default)]
    candidates_token_count: u32,
    #[serde(default)]
    total_token_count: u32,
}

#[derive(Deserialize)]
struct GeminiError {
    error: GeminiErrorDetail,
}

#[derive(Deserialize)]
struct GeminiErrorDetail {
    message: String,
}

#[async_trait]
impl LlmProvider for GeminiProvider {
    async fn chat(
        &self,
        messages: Vec<Message>,
        model: &str,
        max_tokens: Option<u32>,
        temperature: Option<f32>,
    ) -> Result<ChatResponse, AiClientError> {
        let mut system_instruction = None;
        let mut contents = Vec::new();

        for msg in &messages {
            match msg.role {
                MessageRole::System => {
                    system_instruction = Some(GeminiSystemInstruction {
                        parts: vec![GeminiPart {
                            text: msg.content.clone(),
                        }],
                    });
                }
                MessageRole::User => {
                    contents.push(GeminiContent {
                        role: "user".to_string(),
                        parts: vec![GeminiPart {
                            text: msg.content.clone(),
                        }],
                    });
                }
                MessageRole::Assistant => {
                    contents.push(GeminiContent {
                        role: "model".to_string(),
                        parts: vec![GeminiPart {
                            text: msg.content.clone(),
                        }],
                    });
                }
            }
        }

        let generation_config = if max_tokens.is_some() || temperature.is_some() {
            Some(GeminiGenerationConfig {
                max_output_tokens: max_tokens,
                temperature,
            })
        } else {
            None
        };

        let request_body = GeminiRequest {
            contents,
            system_instruction,
            generation_config,
        };

        self.send(model, &request_body).await
    }

    async fn vision(
        &self,
        system: &str,
        prompt: &str,
        image: &ImageInput,
        model: &str,
        max_tokens: Option<u32>,
    ) -> Result<ChatResponse, AiClientError> {
        let request_body = GeminiVisionRequest {
            contents: vec![GeminiVisionContent {
                role: "user",
                parts: vec![
                    GeminiVisionPart::InlineData {
                        inline_data: GeminiInlineData {
                            mime_type: &image.media_type,
                            data: image.base64(),
                        },
                    },
                    GeminiVisionPart::Text { text: prompt },
                ],
            }],
            system_instruction: GeminiSystemInstruction {
                parts: vec![GeminiPart {
                    text: system.to_string(),
                }],
            },
            generation_config: max_tokens.map(|max| GeminiGenerationConfig {
                max_output_tokens: Some(max),
                temperature: None,
            }),
        };
        self.send(model, &request_body).await
    }
}

impl GeminiProvider {
    async fn send<T: Serialize + ?Sized>(
        &self,
        model: &str,
        request_body: &T,
    ) -> Result<ChatResponse, AiClientError> {
        let url = format!("{}/{}:generateContent", self.base_url, model);

        let response = self
            .client
            .post(&url)
            // Never in the URL: reqwest errors print it.
            .header("x-goog-api-key", &self.api_key)
            .header("content-type", "application/json")
            .json(request_body)
            .send()
            .await
            .map_err(|e| AiClientError::Config(format!("Gemini request failed: {}", e)))?;

        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            let error_msg = serde_json::from_str::<GeminiError>(&body)
                .map(|e| e.error.message)
                .unwrap_or(body);
            return Err(AiClientError::Config(format!(
                "Gemini API error ({}): {}",
                status, error_msg
            )));
        }

        let resp: GeminiResponse = response.json().await.map_err(|e| {
            AiClientError::Config(format!("Failed to parse Gemini response: {}", e))
        })?;

        let candidate = resp
            .candidates
            .first()
            .ok_or(AiClientError::EmptyResponse)?;

        let content = candidate
            .content
            .parts
            .first()
            .map(|p| p.text.clone())
            .ok_or(AiClientError::EmptyResponse)?;

        let usage = resp.usage_metadata.unwrap_or(GeminiUsageMetadata {
            prompt_token_count: 0,
            candidates_token_count: 0,
            total_token_count: 0,
        });

        Ok(ChatResponse {
            content,
            model: resp.model_version.unwrap_or_else(|| model.to_string()),
            prompt_tokens: usage.prompt_token_count,
            completion_tokens: usage.candidates_token_count,
            total_tokens: usage.total_token_count,
            finish_reason: candidate.finish_reason.clone(),
            cost_micro_usd: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn chat(base_url: String) -> Result<ChatResponse, AiClientError> {
        let provider = GeminiProvider {
            base_url,
            ..GeminiProvider::new("SECRET-KEY")
        };
        let messages = vec![Message {
            role: MessageRole::User,
            content: "hi".to_string(),
        }];
        provider.chat(messages, "gemini-3", None, None).await
    }

    #[tokio::test]
    async fn the_key_is_sent_as_a_header() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/models/gemini-3:generateContent"))
            .and(header("x-goog-api-key", "SECRET-KEY"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "candidates": [{"content": {"parts": [{"text": "hello"}]}}]
            })))
            .mount(&server)
            .await;

        let response = chat(format!("{}/models", server.uri())).await.unwrap();

        assert_eq!(response.content, "hello");
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests[0].url.query(), None);
    }

    #[tokio::test]
    async fn a_failed_request_does_not_show_the_key() {
        // Nothing listens on port 1.
        let error = chat("http://127.0.0.1:1/models".to_string())
            .await
            .err()
            .expect("nothing answers");
        for text in [error.to_string(), format!("{error:?}")] {
            assert!(text.contains("Gemini request failed"), "{text}");
            assert!(!text.contains("SECRET-KEY"), "{text}");
        }
    }
}
