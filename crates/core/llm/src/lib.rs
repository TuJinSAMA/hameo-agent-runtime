//! Vendor-neutral model messaging, streaming, and provider seam abstractions.

#![forbid(unsafe_code)]

mod provider;
mod stream;
mod types;

pub use provider::LlmError;
pub use provider::ModelProtocolFamily;
pub use provider::ModelProvider;
pub use stream::ModelStream;
pub use stream::StreamAccumulator;
pub use stream::VecModelStream;
pub use stream::collect_model_stream;
pub use types::CacheRetention;
pub use types::ContentPart;
pub use types::ContinuationConfig;
pub use types::ContinuationMode;
pub use types::CrossModelReasoningPolicy;
pub use types::EvidenceRef;
pub use types::FORBIDDEN_CALL_EXTENSION_HEADERS;
pub use types::FinishReason;
pub use types::JsonSchemaOutputSpec;
pub use types::Message;
pub use types::ModelCallOptions;
pub use types::ModelCallRequest;
pub use types::ModelCallSpec;
pub use types::ModelIdentity;
pub use types::ModelRequest;
pub use types::ModelResponse;
pub use types::OpaqueReasoning;
pub use types::OutputFormat;
pub use types::PROTECTED_WIRE_BODY_FIELDS;
pub use types::ProviderExtensions;
pub use types::ReasoningConfig;
pub use types::ReasoningEffort;
pub use types::ReasoningMeta;
pub use types::ReasoningSummaryMode;
pub use types::RequestHints;
pub use types::Role;
pub use types::SamplingOptions;
pub use types::ServiceTier;
pub use types::StreamChunk;
pub use types::TokenUsage;
pub use types::ToolCallOptions;
pub use types::ToolCallPart;
pub use types::ToolChoice;
pub use types::ToolResultPart;
pub use types::ToolSchema;
pub use types::deep_merge_json_object;
pub use types::normalize_strict_json_schema;
pub use types::render_tool_result_plain_text;
pub use types::resolve_tool_result_parts;
pub use types::split_tool_result_parts;
