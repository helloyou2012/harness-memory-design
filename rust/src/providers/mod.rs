//! Provider abstractions for LLM/embedding integrations.
//!
//! `ChatModel` is intentionally synchronous: call it from a worker thread or
//! `tokio::task::spawn_blocking`, never inside a SQLite write transaction.

pub mod chat;
pub mod embedding;
pub mod extractor;
#[cfg(feature = "http-llm")]
pub mod http;

pub use chat::{ChatMessage, ChatModel, ChatRequest, ChatResponse, MockChatModel, TokenUsage};
pub use embedding::{Embedder, MockEmbedder};
pub use extractor::LlmExtractor;
#[cfg(feature = "http-llm")]
pub use http::{
    AnthropicMessagesModel, OpenAiChatModel, OpenAiCompatibleChatModel, OpenAiCompatibleEmbedder,
    OpenAiResponsesModel,
};
