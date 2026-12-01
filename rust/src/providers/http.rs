//! HTTP chat/embedding providers (blocking).
//!
//! Supported chat protocols:
//! * OpenAI Chat Completions (`/chat/completions`)
//! * OpenAI Responses (`/responses`)
//! * Anthropic Messages (`/v1/messages`)
//!
//! Enable with `--features http-llm`. Keep calls outside SQLite write
//! transactions; callers should use a worker thread or `spawn_blocking`.

use std::time::Duration;

use serde_json::{json, Value};

use crate::error::{MemoryError, Result};

use super::chat::{ChatMessage, ChatModel, ChatRequest, ChatResponse, TokenUsage};
use super::embedding::Embedder;

const ANTHROPIC_VERSION: &str = "2023-06-01";

enum Auth {
    Bearer(String),
    Anthropic(String),
}

pub struct OpenAiCompatibleChatModel {
    base_url: String,
    api_key: String,
    client: reqwest::blocking::Client,
}

/// Backwards-compatible alias for OpenAI Chat Completions.
pub type OpenAiChatModel = OpenAiCompatibleChatModel;

impl OpenAiCompatibleChatModel {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self> {
        Ok(Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: http_client(timeout)?,
        })
    }
}

impl ChatModel for OpenAiCompatibleChatModel {
    fn complete(&self, request: &ChatRequest) -> Result<ChatResponse> {
        let url = format!("{}/chat/completions", self.base_url.trim_end_matches('/'));
        let messages: Vec<Value> = request
            .messages
            .iter()
            .map(|message| json!({"role": message.role, "content": message.content}))
            .collect();
        let body = json!({
            "model": request.model,
            "messages": messages,
            "temperature": request.temperature_milli as f64 / 1000.0,
            "max_tokens": request.max_tokens
        });
        let value = send_json(
            &self.client,
            &url,
            Auth::Bearer(self.api_key.clone()),
            &body,
        )?;
        let content = value
            .pointer("/choices/0/message/content")
            .and_then(Value::as_str)
            .ok_or_else(|| MemoryError::Other("llm response missing content".to_string()))?
            .to_string();
        Ok(ChatResponse {
            content,
            usage: openai_usage(&value),
        })
    }
}

pub struct OpenAiResponsesModel {
    base_url: String,
    api_key: String,
    client: reqwest::blocking::Client,
}

impl OpenAiResponsesModel {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self> {
        Ok(Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: http_client(timeout)?,
        })
    }
}

impl ChatModel for OpenAiResponsesModel {
    fn complete(&self, request: &ChatRequest) -> Result<ChatResponse> {
        let url = format!("{}/responses", self.base_url.trim_end_matches('/'));
        let (instructions, messages) = split_system(&request.messages);
        let input: Vec<Value> = messages
            .iter()
            .map(|message| json!({"role": message.role, "content": message.content}))
            .collect();
        let mut body = json!({
            "model": request.model,
            "input": input,
            "max_output_tokens": request.max_tokens
        });
        if !instructions.is_empty() {
            body["instructions"] = json!(instructions);
        }
        if request.temperature_milli != 0 {
            body["temperature"] = json!(request.temperature_milli as f64 / 1000.0);
        }
        let value = send_json(
            &self.client,
            &url,
            Auth::Bearer(self.api_key.clone()),
            &body,
        )?;
        let content = responses_text(&value)
            .ok_or_else(|| MemoryError::Other("responses API missing output text".to_string()))?;
        Ok(ChatResponse {
            content,
            usage: openai_usage(&value),
        })
    }
}

pub struct AnthropicMessagesModel {
    base_url: String,
    api_key: String,
    client: reqwest::blocking::Client,
}

impl AnthropicMessagesModel {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        timeout: Duration,
    ) -> Result<Self> {
        Ok(Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: http_client(timeout)?,
        })
    }
}

impl ChatModel for AnthropicMessagesModel {
    fn complete(&self, request: &ChatRequest) -> Result<ChatResponse> {
        let url = anthropic_url(&self.base_url);
        let (system, messages) = split_system(&request.messages);
        let messages: Vec<Value> = messages
            .iter()
            .filter(|message| message.role == "user" || message.role == "assistant")
            .map(|message| json!({"role": message.role, "content": message.content}))
            .collect();
        if messages.is_empty() {
            return Err(MemoryError::Other(
                "anthropic request needs a user/assistant message".to_string(),
            ));
        }
        let mut body = json!({
            "model": request.model,
            "max_tokens": request.max_tokens,
            "messages": messages
        });
        if !system.is_empty() {
            body["system"] = json!(system);
        }
        if request.temperature_milli != 0 {
            body["temperature"] = json!(request.temperature_milli as f64 / 1000.0);
        }
        let value = send_json(
            &self.client,
            &url,
            Auth::Anthropic(self.api_key.clone()),
            &body,
        )?;
        let content = anthropic_text(&value)
            .ok_or_else(|| MemoryError::Other("anthropic response missing text".to_string()))?;
        Ok(ChatResponse {
            content,
            usage: anthropic_usage(&value),
        })
    }
}

pub struct OpenAiCompatibleEmbedder {
    base_url: String,
    api_key: String,
    client: reqwest::blocking::Client,
    model: String,
    dim: usize,
}

impl OpenAiCompatibleEmbedder {
    pub fn new(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
        dim: usize,
        timeout: Duration,
    ) -> Result<Self> {
        Ok(Self {
            base_url: base_url.into(),
            api_key: api_key.into(),
            client: http_client(timeout)?,
            model: model.into(),
            dim,
        })
    }
}

impl Embedder for OpenAiCompatibleEmbedder {
    fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        let url = format!("{}/embeddings", self.base_url.trim_end_matches('/'));
        let body = json!({"model": self.model, "input": texts});
        let value = send_json(
            &self.client,
            &url,
            Auth::Bearer(self.api_key.clone()),
            &body,
        )?;
        let data = value
            .get("data")
            .and_then(Value::as_array)
            .ok_or_else(|| MemoryError::Other("embedding response missing data".to_string()))?;
        if data.len() != texts.len() {
            return Err(MemoryError::Other(format!(
                "embedding count {} != input {}",
                data.len(),
                texts.len()
            )));
        }
        let mut out = Vec::with_capacity(data.len());
        for item in data {
            let vector: Vec<f32> = item
                .get("embedding")
                .and_then(Value::as_array)
                .ok_or_else(|| MemoryError::Other("embedding item missing vector".to_string()))?
                .iter()
                .filter_map(Value::as_f64)
                .map(|value| value as f32)
                .collect();
            if vector.len() != self.dim {
                return Err(MemoryError::Other(format!(
                    "embedding dim {} != configured {}",
                    vector.len(),
                    self.dim
                )));
            }
            out.push(vector);
        }
        Ok(out)
    }

    fn model_id(&self) -> &str {
        &self.model
    }

    fn dim(&self) -> usize {
        self.dim
    }
}

fn http_client(timeout: Duration) -> Result<reqwest::blocking::Client> {
    reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|err| MemoryError::Other(format!("http client: {err}")))
}

fn send_json(
    client: &reqwest::blocking::Client,
    url: &str,
    auth: Auth,
    body: &Value,
) -> Result<Value> {
    let request = client.post(url).json(body);
    let request = match auth {
        Auth::Bearer(key) => request.bearer_auth(key),
        Auth::Anthropic(key) => request
            .header("x-api-key", key)
            .header("anthropic-version", ANTHROPIC_VERSION),
    };
    let response = request
        .send()
        .map_err(|err| MemoryError::Other(format!("llm request: {err}")))?;
    let status = response.status();
    let text = response
        .text()
        .map_err(|err| MemoryError::Other(format!("llm response: {err}")))?;
    if !status.is_success() {
        return Err(MemoryError::Other(format!(
            "llm status {status}: {}",
            truncate(&text, 500)
        )));
    }
    Ok(serde_json::from_str(&text)?)
}

fn split_system(messages: &[ChatMessage]) -> (String, Vec<&ChatMessage>) {
    let mut system = Vec::new();
    let mut rest = Vec::new();
    for message in messages {
        if message.role == "system" {
            system.push(message.content.as_str());
        } else {
            rest.push(message);
        }
    }
    (system.join("\n\n"), rest)
}

fn anthropic_url(base_url: &str) -> String {
    let base = base_url.trim_end_matches('/');
    if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    }
}

fn anthropic_text(value: &Value) -> Option<String> {
    let blocks = value.get("content")?.as_array()?;
    let mut out = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn responses_text(value: &Value) -> Option<String> {
    if let Some(text) = value.get("output_text").and_then(Value::as_str) {
        return Some(text.to_string());
    }
    let output = value.get("output")?.as_array()?;
    let mut out = String::new();
    for item in output {
        if let Some(content) = item.get("content").and_then(Value::as_array) {
            for block in content {
                if block
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|kind| kind == "output_text" || kind == "text")
                    .unwrap_or(false)
                {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        out.push_str(text);
                    }
                }
            }
        }
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn openai_usage(value: &Value) -> Option<TokenUsage> {
    let usage = value.get("usage")?;
    Some(TokenUsage {
        prompt_tokens: usage
            .get("prompt_tokens")
            .or_else(|| usage.get("input_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
        completion_tokens: usage
            .get("completion_tokens")
            .or_else(|| usage.get("output_tokens"))
            .and_then(Value::as_i64)
            .unwrap_or(0),
    })
}

fn anthropic_usage(value: &Value) -> Option<TokenUsage> {
    let usage = value.get("usage")?;
    Some(TokenUsage {
        prompt_tokens: usage
            .get("input_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
        completion_tokens: usage
            .get("output_tokens")
            .and_then(Value::as_i64)
            .unwrap_or(0),
    })
}

fn truncate(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
