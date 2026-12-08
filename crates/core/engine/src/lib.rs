//! Core facade (`hameo-core`) uniting session, context, guarded tools, and
//! verification-first turn orchestration with zero direct host IO.

#![forbid(unsafe_code)]

mod loop_driver;
mod runtime;
mod step;
mod tool_batch;
mod turn;

pub use hameo_context::ContextAssembler;
pub use hameo_context::ContextAssemblyOptions;
pub use hameo_context::ContextCurator;
pub use hameo_llm::CrossModelReasoningPolicy;
pub use hameo_llm::ModelProvider;
pub use hameo_protocol::ProtocolError;
pub use hameo_session::SessionStore;
pub use hameo_tools::ActivatedToolsProjection;
pub use hameo_tools::EffectRecord;
pub use hameo_tools::EffectState;
pub use hameo_tools::StepToolPlan;
pub use hameo_tools::TOOL_SEARCH_NAME;
pub use hameo_tools::ToolCatalog;
pub use hameo_tools::ToolExposure;
pub use hameo_tools::ToolRegistrationOptions;
pub use hameo_tools::ToolSchemaPolicy;
pub use hameo_verify::EffectSettledVerifier;
pub use hameo_verify::ResponseNotTruncatedVerifier;
pub use hameo_verify::StructuredOutputVerifier;
pub use hameo_verify::VerificationGate;
pub use hameo_verify::VerificationVerdict;
pub use loop_driver::AgentRuntime;
pub use loop_driver::AgentRuntimeBuilder;
pub use loop_driver::NoopTurnObserver;
pub use loop_driver::ReconcileItem;
pub use loop_driver::ReconcileReport;
pub use loop_driver::StepCallPolicy;
pub use loop_driver::StepPolicyContext;
pub use loop_driver::TurnObserver;
pub use loop_driver::TurnRunRequest;
pub use loop_driver::TurnRunResult;
pub use runtime::DEFAULT_MAX_CONCURRENT_READ_ONLY_TOOLS;
pub use runtime::EngineError;
pub use runtime::RuntimeConfigRequest;
pub use runtime::RuntimeConfigSpec;
pub use runtime::RuntimeFacade;
pub use step::StepSnapshot;
pub use turn::ModelResponseAcceptance;
pub use turn::ProjectedTurnState;
pub use turn::StepBudgetExhausted;
pub use turn::ToolCompletionAcceptance;
pub use turn::TurnContinueReason;
pub use turn::TurnMachine;
pub use turn::TurnProjection;
pub use turn::TurnState;
pub use turn::TurnStateTransition;
pub use turn::TurnTerminal;
pub use turn::TurnTransitionError;
pub use turn::VerificationTransitionOutcome;
