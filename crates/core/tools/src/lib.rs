//! Effect-first tool semantics, environment-agnostic capability traits, schema
//! governance, and monotonic guarded tool execution pipeline.

#![forbid(unsafe_code)]

mod capabilities;
mod catalog;
mod effect;
mod output;
mod pipeline;
mod projection;
mod registry;
mod schema;

pub use capabilities::ApprovalDecision;
pub use capabilities::ApprovalProvider;
pub use capabilities::ApprovalRequest;
pub use capabilities::CapabilityError;
pub use capabilities::ProcessSpec;
pub use capabilities::SandboxMode;
pub use capabilities::SandboxPolicy;
pub use catalog::ActivatedToolsProjection;
pub use catalog::DEFAULT_TOOL_SEARCH_LIMIT;
pub use catalog::MAX_TOOL_SEARCH_LIMIT;
pub use catalog::StepToolPlan;
pub use catalog::TOOL_SEARCH_NAME;
pub use catalog::ToolCatalog;
pub use catalog::ToolCatalogEntryInfo;
pub use catalog::ToolExposure;
pub use catalog::ToolRegistrationOptions;
pub use catalog::ToolSearchActivation;
pub use catalog::ToolSearchMatch;
pub use catalog::extract_tool_search_activation;
pub use effect::EffectClass;
pub use effect::EffectDeclaration;
pub use effect::EffectRecord;
pub use effect::EffectState;
pub use effect::EffectTransitionError;
pub use effect::ReconcileOutcome;
pub use hameo_llm::EvidenceRef;
pub use hameo_llm::ToolResultPart;
pub use output::HeadTailPreview;
pub use output::ToolExecutionOutput;
pub use output::sha256_digest;
pub use output::truncate_head_tail_utf8;
pub use pipeline::ConcurrencyMode;
pub use pipeline::GuardDecision;
pub use pipeline::MonotonicGuard;
pub use pipeline::PipelineDisposition;
pub use pipeline::PostExecuteHook;
pub use pipeline::PreExecuteDecision;
pub use pipeline::PreExecuteHook;
pub use pipeline::ToolCallContext;
pub use pipeline::ToolError;
pub use pipeline::ToolExecutionRequest;
pub use pipeline::ToolHandler;
pub use pipeline::ToolPipeline;
pub use pipeline::ToolSpec;
pub use pipeline::effective_concurrency_mode;
pub use projection::EffectLedgerProjection;
pub use registry::ToolRegistry;
pub use schema::DEFAULT_MAX_TOOL_SCHEMA_BYTES;
pub use schema::ToolSchemaPolicy;
pub use schema::prepare_tool_schema;
