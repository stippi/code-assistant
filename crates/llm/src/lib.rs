//! LLM integration module providing abstraction over different LLM providers
//!
//! This module implements:
//! - Common interface for LLM interactions via the LLMProvider trait
//! - Support for multiple providers (Anthropic, OpenAI, Ollama, Vertex, AI Core)
//! - Message streaming capabilities
//! - Provider-specific implementations and optimizations
//! - Shared types and utilities for LLM interactions
//! - Recording capabilities for debugging and testing

#[cfg(test)]
mod tests;

mod utils;

pub mod aicore;
pub mod anthropic;
pub mod auth;
pub mod capabilities;
pub mod cerebras;
pub mod codex_auth;
pub mod config_merge;
pub mod discovery;
pub mod display;
pub mod factory;
pub mod groq;
pub mod minimax;
pub mod mistralai;
pub mod model_selection;
pub mod moonshot;
pub mod ollama;
pub mod openai;
pub mod openai_responses;
pub mod openai_responses_ws;
pub mod openrouter;
pub mod prompt_caching;
pub mod provider_config;
pub mod realtime;
pub mod recording;
pub mod replay;
mod responses;
pub mod retry;
pub mod streaming;
pub mod tool_search;
pub mod types;
pub mod vertex;
pub mod zai;

pub use aicore::{
    AiCoreAnthropicClient, AiCoreApiType, AiCoreOpenAIClient, AiCoreVertexClient,
    create_aicore_client, create_aicore_client_with_recorder,
};
pub use anthropic::AnthropicClient;
pub use cerebras::CerebrasClient;
pub use groq::GroqClient;
pub use minimax::MinimaxClient;
pub use mistralai::MistralAiClient;
pub use moonshot::MoonshotClient;
pub use ollama::OllamaClient;
pub use openai::OpenAIClient;
pub use openai_responses::OpenAIResponsesClient;
pub use openai_responses_ws::OpenAIResponsesWsClient;
pub use openrouter::OpenRouterClient;
pub use retry::RetryPolicy;
pub use streaming::{StopStreaming, is_stop_streaming};
pub use types::*;
pub use vertex::{VertexClient, sanitize_google_schema};
pub use zai::ZaiClient;

use anyhow::Result;
use async_trait::async_trait;

/// Structure to represent different types of streaming content from LLMs
#[derive(Debug, Clone)]
pub enum StreamingChunk {
    /// Regular text content
    Text(String),
    /// Content identified as "thinking" (supported by some models)
    Thinking(String),
    /// JSON input for tool calls with optional metadata
    InputJson {
        content: String,
        tool_name: Option<String>,
        tool_id: Option<String>,
    },
    /// Rate limit notification with countdown in seconds
    RateLimit { seconds_remaining: u64 },
    /// Clear rate limit notification
    RateLimitClear,
    /// The request failed before anything was streamed (connection failure,
    /// no response in time, overloaded server) and is sent again
    Retrying {
        /// Why the previous attempt failed
        reason: String,
        /// The retry about to happen, starting at 1
        attempt: u32,
        max_attempts: u32,
    },
    /// Indicates that streaming from the LLM has completed
    StreamingComplete,
    /// The model started reasoning; summary text may follow much later or
    /// not at all
    ReasoningStarted,
    /// OpenAI reasoning summary started a new item
    ReasoningSummaryStart,
    /// OpenAI reasoning summary delta for the current item
    ReasoningSummaryDelta(String),
    /// Indicates reasoning block is complete
    ReasoningComplete,
}

pub type StreamingCallback = Box<dyn Fn(&StreamingChunk) -> Result<()> + Send + Sync>;

/// A borrowed streaming callback, so a wrapper closure (see
/// `utils::OutputTracker`) can stand in for the caller's boxed one.
pub(crate) type CallbackRef<'a> = &'a (dyn Fn(&StreamingChunk) -> Result<()> + Send + Sync);

/// Trait for different LLM provider implementations
#[async_trait]
pub trait LLMProvider: Send + Sync {
    /// Sends a request to the LLM service
    async fn send_message(
        &mut self,
        request: LLMRequest,
        streaming_callback: Option<&StreamingCallback>,
    ) -> Result<LLMResponse>;

    /// How often and how patiently failed requests are sent again. Clients
    /// that never retry (Ollama runs locally) ignore it, the agent loop still
    /// retries under it.
    fn set_retry_policy(&mut self, _policy: RetryPolicy) {}

    /// Whether the provider loads tools marked
    /// [`ToolDefinition::defer_loading`] on demand itself (tool search, see
    /// [`tool_search`]). When it does not, the agent keeps such tools out of
    /// the request and lets the model load them through tools of its own.
    fn supports_tool_search(&self) -> bool {
        false
    }

    /// The API family this client's answers come from, for
    /// [`Message::origin`]. Clients from the factory name it (see
    /// [`replay::ReplayGuard`]); others leave answers without origin.
    fn replay_origin(&self) -> Option<provider_config::LlmApiClientKind> {
        None
    }
}
