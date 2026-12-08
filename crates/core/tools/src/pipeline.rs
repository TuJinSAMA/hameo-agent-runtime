use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::IdempotencyKey;
use hameo_protocol::ProtocolError;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;

use crate::capabilities::ApprovalDecision;
use crate::capabilities::ApprovalProvider;
use crate::capabilities::ApprovalRequest;
use crate::capabilities::CapabilityError;
use crate::effect::EffectDeclaration;
use crate::effect::EffectTransitionError;
use crate::effect::ReconcileOutcome;
use crate::output::ToolExecutionOutput;

/// Static tool metadata advertised to models and policy layers.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
    pub effect: EffectDeclaration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub strict: Option<bool>,
}

/// Immutable per-invocation context propagated through admission hooks, guards, and handlers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolCallContext {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub step_id: StepId,
    pub call_id: ToolCallId,
    pub idempotency_key: Option<IdempotencyKey>,
}

/// Concurrency eligibility for one tool invocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ConcurrencyMode {
    /// Eligible to overlap with other `Concurrent` (`ReadOnly`) invocations.
    Concurrent,
    /// Must execute exclusively without overlapping other tool invocations.
    Exclusive,
}

/// Concrete invocation request entering the guarded tool pipeline.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolExecutionRequest {
    pub call_id: ToolCallId,
    pub tool_name: String,
    pub arguments: Value,
}

/// Module-local error type for the tool registration and execution pipeline.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ToolError {
    #[error("invalid tool arguments: {0}")]
    InvalidArguments(String),

    #[error("tool `{0}` is not registered")]
    ToolNotFound(String),

    #[error("duplicate tool registration `{0}`")]
    DuplicateTool(String),

    #[error("tool execution denied by policy: {0}")]
    Denied(String),

    #[error("approval required but no approval provider is available")]
    ApprovalUnavailable,

    #[error("tool execution error: {0}")]
    Execution(String),

    #[error("tool outcome unknown: {0}")]
    UnknownOutcome(String),

    #[error("tool execution cancelled")]
    Cancelled,

    #[error(transparent)]
    Effect(#[from] EffectTransitionError),

    #[error(transparent)]
    Capability(#[from] CapabilityError),
}

impl ToolError {
    /// Returns `true` when this error represents an indeterminate side-effect outcome
    /// requiring reconciliation rather than blind retry.
    #[must_use]
    pub const fn is_unknown_outcome(&self) -> bool {
        matches!(
            self,
            Self::UnknownOutcome(_) | Self::Capability(CapabilityError::Timeout)
        )
    }
}

impl From<ToolError> for ProtocolError {
    fn from(err: ToolError) -> Self {
        match err {
            ToolError::InvalidArguments(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            ToolError::ToolNotFound(_) => Self::Boundary {
                code: ErrorCode::NotFound,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            ToolError::DuplicateTool(_) => Self::Boundary {
                code: ErrorCode::Conflict,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            ToolError::Denied(_) => Self::Boundary {
                code: ErrorCode::PolicyDenied,
                kind: FailureKind::PolicyDenied,
                message: err.to_string(),
            },
            ToolError::ApprovalUnavailable => Self::Boundary {
                code: ErrorCode::ApprovalRequired,
                kind: FailureKind::PolicyDenied,
                message: err.to_string(),
            },
            ToolError::UnknownOutcome(_) => Self::Boundary {
                code: ErrorCode::UnknownEffectOutcome,
                kind: FailureKind::UnknownOutcome,
                message: err.to_string(),
            },
            ToolError::Cancelled => Self::Boundary {
                code: ErrorCode::Cancelled,
                kind: FailureKind::Cancelled,
                message: err.to_string(),
            },
            ToolError::Capability(cap) => cap.into(),
            ToolError::Execution(_) | ToolError::Effect(_) => Self::Boundary {
                code: ErrorCode::Internal,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

/// Pre-execution policy decision returned before monotonic guards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreExecuteDecision {
    Allow,
    Ask { prompt: String },
    Deny { reason: String },
}

/// Decision produced by a [`MonotonicGuard`].
///
/// Guards are strictly monotonic: they may abstain or deny, never promote a
/// previously denied or unapproved call to allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardDecision {
    Abstain,
    Deny { reason: String },
}

/// Asynchronous hook evaluated prior to approval and monotonic guards.
pub trait PreExecuteHook: Send + Sync {
    /// Inspects `ctx`, `request`, and `spec` before dispatch.
    ///
    /// # Errors
    /// Returns [`ToolError`] if policy inspection fails.
    fn before_execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        spec: &'a ToolSpec,
    ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>>;
}

/// Non-bypassable guard enforced after pre-execution and approval checkpoints.
pub trait MonotonicGuard: Send + Sync {
    /// Evaluates whether the invocation must be blocked.
    ///
    /// # Errors
    /// Returns [`ToolError`] if guard evaluation itself errors; callers treat errors as denial.
    fn check(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
    ) -> Result<GuardDecision, ToolError>;
}

/// Asynchronous hook evaluated after tool execution to inspect, redact, or spill output.
pub trait PostExecuteHook: Send + Sync {
    /// Inspects or transforms `output` before persistence and model projection.
    ///
    /// # Errors
    /// Returns [`ToolError`] if post-processing rejects the result.
    fn after_execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        output: ToolExecutionOutput,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>>;
}

/// Core executable tool abstraction with pre-WAL validation and Effect-First reconciliation support.
pub trait ToolHandler: Send + Sync {
    /// Returns the static tool specification and side-effect declaration.
    fn spec(&self) -> &ToolSpec;

    /// Validates parsed tool arguments prior to WAL `EffectPrepared`, admission, and dispatch.
    ///
    /// Implementations must remain side-effect-free. Returning [`ToolError::InvalidArguments`]
    /// settles the call with an error without creating or dispatching an effect record.
    ///
    /// # Errors
    /// Returns [`ToolError`] if `arguments` fail structural or semantic validation.
    fn validate_arguments(&self, _arguments: &Value) -> Result<(), ToolError> {
        Ok(())
    }

    /// Declares concurrency eligibility for `request`, defaulting to `Concurrent` only for
    /// [`crate::EffectClass::ReadOnly`] tools.
    fn concurrency_mode(&self, _request: &ToolExecutionRequest) -> ConcurrencyMode {
        if self.spec().effect.is_concurrency_safe() {
            ConcurrencyMode::Concurrent
        } else {
            ConcurrencyMode::Exclusive
        }
    }

    /// Executes the tool body for a validated request.
    ///
    /// Implementations should observe `cancel` and return [`ToolError::Cancelled`]
    /// if aborted prior to irreversible side-effect dispatch, or
    /// [`ToolError::UnknownOutcome`] if an external effect may already be in flight.
    fn execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>>;

    /// Attempts to reconcile an interrupted or timed-out invocation.
    fn reconcile<'a>(
        &'a self,
        _call_id: &'a ToolCallId,
    ) -> BoxFuture<'a, Result<ReconcileOutcome, ToolError>> {
        Box::pin(std::future::ready(Ok(
            ReconcileOutcome::RequiresManualReview {
                evidence: "tool does not implement automated reconciliation".to_owned(),
            },
        )))
    }
}

/// Computes the strictly clamped [`ConcurrencyMode`] for `handler` and `request`.
///
/// Mutating tools (`!handler.spec().effect.is_concurrency_safe()`) are always forced
/// to [`ConcurrencyMode::Exclusive`], regardless of what `handler.concurrency_mode()` returns.
#[must_use]
pub fn effective_concurrency_mode(
    handler: &dyn ToolHandler,
    request: &ToolExecutionRequest,
) -> ConcurrencyMode {
    if !handler.spec().effect.is_concurrency_safe() {
        return ConcurrencyMode::Exclusive;
    }
    handler.concurrency_mode(request)
}

/// Result of running the pre-execution, approval, and monotonic guard stages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PipelineDisposition {
    Proceed,
    Denied { reason: String },
}

/// Owned, runtime-injectable tool admission and post-execution pipeline enforcing
/// `pre-execute -> approval (fail-closed if absent) -> monotonic guards`.
#[derive(Clone, Default)]
pub struct ToolPipeline {
    pre_hooks: Vec<Arc<dyn PreExecuteHook>>,
    approval_provider: Option<Arc<dyn ApprovalProvider>>,
    guards: Vec<Arc<dyn MonotonicGuard>>,
    post_hooks: Vec<Arc<dyn PostExecuteHook>>,
}

impl ToolPipeline {
    /// Creates an empty pipeline with no hooks, approver, or guards.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a pre-execution policy hook.
    #[must_use]
    pub fn with_pre_hook(mut self, hook: Arc<dyn PreExecuteHook>) -> Self {
        self.pre_hooks.push(hook);
        self
    }

    /// Installs the approval provider used when a pre-hook requests interactive confirmation.
    #[must_use]
    pub fn with_approval_provider(mut self, provider: Arc<dyn ApprovalProvider>) -> Self {
        self.approval_provider = Some(provider);
        self
    }

    /// Registers a non-bypassable [`MonotonicGuard`].
    #[must_use]
    pub fn with_guard(mut self, guard: Arc<dyn MonotonicGuard>) -> Self {
        self.guards.push(guard);
        self
    }

    /// Registers a post-execution output normalization hook.
    #[must_use]
    pub fn with_post_hook(mut self, hook: Arc<dyn PostExecuteHook>) -> Self {
        self.post_hooks.push(hook);
        self
    }

    /// Evaluates the fixed admission sequence (`pre-execute -> approval -> monotonic guards`).
    ///
    /// Approval errors and guard errors fail closed into [`PipelineDisposition::Denied`].
    ///
    /// # Errors
    /// Returns [`ToolError`] if a pre-execute hook raises an internal error.
    pub async fn evaluate_admission(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
    ) -> Result<PipelineDisposition, ToolError> {
        let mut ask_prompts = Vec::new();

        for hook in &self.pre_hooks {
            match hook.before_execute(ctx, request, spec).await? {
                PreExecuteDecision::Allow => {}
                PreExecuteDecision::Ask { prompt } => ask_prompts.push(prompt),
                PreExecuteDecision::Deny { reason } => {
                    return Ok(PipelineDisposition::Denied { reason });
                }
            }
        }

        if !ask_prompts.is_empty() {
            let Some(approver) = self.approval_provider.as_deref() else {
                return Ok(PipelineDisposition::Denied {
                    reason: ToolError::ApprovalUnavailable.to_string(),
                });
            };
            let approval_req = ApprovalRequest {
                call_id: request.call_id.clone(),
                tool_name: request.tool_name.clone(),
                summary: ask_prompts.join("; "),
                effect: spec.effect.clone(),
            };
            match approver.request_approval(&approval_req).await {
                Ok(ApprovalDecision::AllowedOnce) => {}
                Ok(ApprovalDecision::Denied { reason }) => {
                    return Ok(PipelineDisposition::Denied { reason });
                }
                Err(err) => {
                    return Ok(PipelineDisposition::Denied {
                        reason: format!("approval failed closed: {err}"),
                    });
                }
            }
        }

        for guard in &self.guards {
            match guard.check(ctx, request, spec) {
                Ok(GuardDecision::Abstain) => {}
                Ok(GuardDecision::Deny { reason }) => {
                    return Ok(PipelineDisposition::Denied { reason });
                }
                Err(err) => {
                    return Ok(PipelineDisposition::Denied {
                        reason: format!("monotonic guard failed closed: {err}"),
                    });
                }
            }
        }

        Ok(PipelineDisposition::Proceed)
    }

    /// Runs registered [`PostExecuteHook`]s sequentially over `output`.
    ///
    /// # Errors
    /// Returns [`ToolError`] if any post-hook rejects the output.
    pub async fn run_post_hooks(
        &self,
        ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        mut output: ToolExecutionOutput,
    ) -> Result<ToolExecutionOutput, ToolError> {
        for hook in &self.post_hooks {
            output = hook.after_execute(ctx, request, output).await?;
        }
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use serde_json::json;

    use super::ConcurrencyMode;
    use super::GuardDecision;
    use super::MonotonicGuard;
    use super::PipelineDisposition;
    use super::PreExecuteDecision;
    use super::PreExecuteHook;
    use super::ToolCallContext;
    use super::ToolError;
    use super::ToolExecutionOutput;
    use super::ToolExecutionRequest;
    use super::ToolHandler;
    use super::ToolPipeline;
    use super::ToolSpec;
    use super::effective_concurrency_mode;
    use crate::capabilities::ApprovalDecision;
    use crate::capabilities::ApprovalProvider;
    use crate::capabilities::ApprovalRequest;
    use crate::capabilities::CapabilityError;
    use crate::effect::EffectClass;
    use crate::effect::EffectDeclaration;

    struct ThreadWaker(thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut pinned = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(output) => return output,
                Poll::Pending => thread::park(),
            }
        }
    }

    struct AskHook;
    impl PreExecuteHook for AskHook {
        fn before_execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _spec: &'a ToolSpec,
        ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>> {
            Box::pin(std::future::ready(Ok(PreExecuteDecision::Ask {
                prompt: "confirm write".to_owned(),
            })))
        }
    }

    struct AlwaysAllowApprover;
    impl ApprovalProvider for AlwaysAllowApprover {
        fn request_approval<'a>(
            &'a self,
            _req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            Box::pin(std::future::ready(Ok(ApprovalDecision::AllowedOnce)))
        }
    }

    struct FailingApprover;
    impl ApprovalProvider for FailingApprover {
        fn request_approval<'a>(
            &'a self,
            _req: &'a ApprovalRequest,
        ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
            Box::pin(std::future::ready(Err(CapabilityError::ExecutionFailed(
                "approver disconnected".to_owned(),
            ))))
        }
    }

    struct DenyGuard;
    impl MonotonicGuard for DenyGuard {
        fn check(
            &self,
            _ctx: &ToolCallContext,
            _request: &ToolExecutionRequest,
            _spec: &ToolSpec,
        ) -> Result<GuardDecision, ToolError> {
            Ok(GuardDecision::Deny {
                reason: "blocked by monotonic guard".to_owned(),
            })
        }
    }

    struct ErrorGuard;
    impl MonotonicGuard for ErrorGuard {
        fn check(
            &self,
            _ctx: &ToolCallContext,
            _request: &ToolExecutionRequest,
            _spec: &ToolSpec,
        ) -> Result<GuardDecision, ToolError> {
            Err(ToolError::Execution("guard crashed".to_owned()))
        }
    }

    fn sample_spec_req_ctx() -> (ToolSpec, ToolExecutionRequest, ToolCallContext) {
        let call_id = ToolCallId::generate();
        let spec = ToolSpec {
            name: "write_file".to_owned(),
            description: "writes a file".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace".to_owned(),
                requires_idempotency_key: false,
            },
            strict: None,
        };
        let req = ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "a.txt"}),
        };
        let ctx = ToolCallContext {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id,
            idempotency_key: None,
        };
        (spec, req, ctx)
    }

    #[test]
    fn absent_or_errored_approval_provider_denies_fail_closed() {
        let (spec, req, ctx) = sample_spec_req_ctx();
        let pipeline = ToolPipeline::new().with_pre_hook(Arc::new(AskHook));
        let disposition = block_on(pipeline.evaluate_admission(&ctx, &req, &spec))
            .expect("evaluate absent approver");
        assert!(matches!(disposition, PipelineDisposition::Denied { .. }));

        let failing = ToolPipeline::new()
            .with_pre_hook(Arc::new(AskHook))
            .with_approval_provider(Arc::new(FailingApprover));
        let disposition = block_on(failing.evaluate_admission(&ctx, &req, &spec))
            .expect("evaluate errored approver");
        assert!(matches!(disposition, PipelineDisposition::Denied { .. }));
    }

    #[test]
    fn monotonic_guard_cannot_be_overridden_and_errors_fail_closed() {
        let (spec, req, ctx) = sample_spec_req_ctx();
        let pipeline = ToolPipeline::new()
            .with_pre_hook(Arc::new(AskHook))
            .with_approval_provider(Arc::new(AlwaysAllowApprover))
            .with_guard(Arc::new(DenyGuard));
        let disposition =
            block_on(pipeline.evaluate_admission(&ctx, &req, &spec)).expect("evaluate deny guard");
        assert_eq!(
            disposition,
            PipelineDisposition::Denied {
                reason: "blocked by monotonic guard".to_owned(),
            }
        );

        let errored = ToolPipeline::new().with_guard(Arc::new(ErrorGuard));
        let disposition =
            block_on(errored.evaluate_admission(&ctx, &req, &spec)).expect("evaluate error guard");
        assert!(matches!(disposition, PipelineDisposition::Denied { .. }));
    }

    struct ClaimConcurrentMutatingTool {
        spec: ToolSpec,
    }

    impl ToolHandler for ClaimConcurrentMutatingTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn concurrency_mode(&self, _request: &ToolExecutionRequest) -> ConcurrencyMode {
            ConcurrencyMode::Concurrent
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text("ok"))))
        }
    }

    #[test]
    fn mutating_tool_is_clamped_to_exclusive_concurrency_mode() {
        let (spec, req, _ctx) = sample_spec_req_ctx();
        let mutating = ClaimConcurrentMutatingTool { spec };
        assert_eq!(
            effective_concurrency_mode(&mutating, &req),
            ConcurrencyMode::Exclusive
        );

        let readonly = ClaimConcurrentMutatingTool {
            spec: ToolSpec {
                name: "read_only".to_owned(),
                description: "reads".to_owned(),
                parameters_schema: json!({"type": "object"}),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "workspace:read".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: None,
            },
        };
        assert_eq!(
            effective_concurrency_mode(&readonly, &req),
            ConcurrencyMode::Concurrent
        );
    }
}
