//! Host provider adapters translating vendor-neutral [`hameo_llm::ModelRequest`]s
//! into OpenAI Responses, OpenAI Chat Completions, and Anthropic Messages payloads
//! over streaming HTTP/SSE transports.

mod anthropic;
mod compat;
mod config;
mod continuation;
mod openai_chat;
mod openai_responses;
mod sse;
mod transport;

pub use anthropic::AnthropicMessagesProvider;
pub use compat::ANTHROPIC_REDACTED_THINKING_FORMAT;
pub use compat::ANTHROPIC_THINKING_BLOCK_FORMAT;
pub use compat::AnthropicCompatRequest;
pub use compat::AnthropicCompatSpec;
pub use compat::AnthropicThinkingMode;
pub use compat::CHAT_REASONING_DETAILS_FORMAT;
pub use compat::CHAT_REASONING_OPAQUE_FORMAT;
pub use compat::ChatStructuredOutputMode;
pub use compat::DEFAULT_REASONING_FIELD;
pub use compat::DeveloperRoleMode;
pub use compat::EmptyAssistantContentMode;
pub use compat::MaxTokensField;
pub use compat::OpenAiChatCompatRequest;
pub use compat::OpenAiChatCompatSpec;
pub use compat::OpenAiResponsesCompatRequest;
pub use compat::OpenAiResponsesCompatSpec;
pub use compat::ProviderProfile;
pub use compat::ReasoningReplayPolicy;
pub use compat::ResolvedAnthropicThinkingMode;
pub use compat::ResolvedProviderProfile;
pub use compat::ThinkingRequestFormat;
pub use compat::UnsupportedOptionPolicy;
pub use config::DEFAULT_ANTHROPIC_VERSION;
pub use config::DEFAULT_CONNECT_TIMEOUT_MS;
pub use config::DEFAULT_STREAM_IDLE_TIMEOUT_MS;
pub use config::ProviderConfigError;
pub use config::ProviderEndpointRequest;
pub use config::ProviderEndpointSpec;
pub use config::SecretToken;
pub use openai_chat::OpenAiChatCompletionsProvider;
pub use openai_responses::OpenAiResponsesProvider;
pub use sse::DEFAULT_MAX_SSE_FRAME_BYTES;
pub use sse::SseDecoder;
pub use sse::SseEvent;
pub use transport::HttpByteStream;
pub use transport::HttpStreamRequest;
pub use transport::HttpStreamResponse;
pub use transport::HttpTransport;
pub use transport::ReqwestTransport;
