use hameo_context::ContextBudgetRequest;
use hameo_context::ContextBudgetSpec;
use hameo_context::ContextError;
use hameo_llm::CrossModelReasoningPolicy;
use hameo_llm::LlmError;
use hameo_protocol::EffectId;
use hameo_protocol::ErrorCode;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;
use hameo_protocol::TurnTransitionError;
use hameo_session::SessionError;
use hameo_tools::EffectTransitionError;
use hameo_tools::ToolError;
use hameo_verify::VerifyError;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::retry::RetryPolicyRequest;
use crate::retry::RetryPolicySpec;

/// Top-level error surfaced by the core engine crate.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum EngineError {
    #[error("invalid runtime configuration: {0}")]
    InvalidConfig(String),

    #[error(transparent)]
    TurnTransition(#[from] TurnTransitionError),

    #[error(transparent)]
    Session(#[from] SessionError),

    #[error(transparent)]
    Context(#[from] ContextError),

    #[error(transparent)]
    Llm(#[from] LlmError),

    #[error(transparent)]
    Tool(#[from] ToolError),

    #[error(transparent)]
    EffectTransition(#[from] EffectTransitionError),

    #[error(transparent)]
    Verify(#[from] VerifyError),

    #[error("cannot resume turn while {count} effect(s) remain unsettled")]
    UnsettledEffectsBlockResume { count: usize },

    #[error("turn `{0}` not found in session log")]
    TurnNotFound(TurnId),

    #[error("effect `{0}` not found in turn ledger")]
    EffectNotFound(EffectId),

    #[error("invalid turn state: expected {expected}, found {actual:?}")]
    InvalidTurnState {
        expected: &'static str,
        actual: TurnState,
    },
}

impl From<EngineError> for ProtocolError {
    fn from(err: EngineError) -> Self {
        match err {
            EngineError::InvalidConfig(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            EngineError::TurnTransition(_) | EngineError::InvalidTurnState { .. } => {
                Self::Boundary {
                    code: ErrorCode::InvalidStateTransition,
                    kind: FailureKind::StateTransitionViolation,
                    message: err.to_string(),
                }
            }
            EngineError::UnsettledEffectsBlockResume { .. } => Self::Boundary {
                code: ErrorCode::UnknownEffectOutcome,
                kind: FailureKind::UnknownOutcome,
                message: err.to_string(),
            },
            EngineError::TurnNotFound(_) | EngineError::EffectNotFound(_) => Self::Boundary {
                code: ErrorCode::NotFound,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            EngineError::EffectTransition(_) => Self::Boundary {
                code: ErrorCode::InvalidStateTransition,
                kind: FailureKind::StateTransitionViolation,
                message: err.to_string(),
            },
            EngineError::Session(e) => e.into(),
            EngineError::Context(e) => e.into(),
            EngineError::Llm(e) => e.into(),
            EngineError::Tool(e) => e.into(),
            EngineError::Verify(e) => e.into(),
        }
    }
}

/// Default maximum number of consecutive `Concurrent` (`ReadOnly`) tool invocations
/// overlapped within a single wave.
pub const DEFAULT_MAX_CONCURRENT_READ_ONLY_TOOLS: usize = 8;

const fn default_max_concurrent_read_only_tools() -> usize {
    DEFAULT_MAX_CONCURRENT_READ_ONLY_TOOLS
}

/// Unvalidated runtime configuration proposal supplied by a host or caller.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfigRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps_per_turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_verification_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_model_reasoning: Option<CrossModelReasoningPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_read_only_tools: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<ContextBudgetRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_policy: Option<RetryPolicyRequest>,
}

/// Validated, explicitly materialized runtime configuration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfigSpec {
    pub max_steps_per_turn: u32,
    pub max_verification_attempts: u32,
    #[serde(default)]
    pub cross_model_reasoning: CrossModelReasoningPolicy,
    #[serde(default = "default_max_concurrent_read_only_tools")]
    pub max_concurrent_read_only_tools: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<ContextBudgetSpec>,
    #[serde(default = "RetryPolicySpec::disabled")]
    pub retry_policy: RetryPolicySpec,
}

impl RuntimeConfigRequest {
    /// Materializes defaults explicitly and validates configuration bounds.
    ///
    /// # Errors
    /// Returns [`EngineError::InvalidConfig`] when bounds are invalid (e.g., `0` steps,
    /// attempts, or read-only tool concurrency, or invalid budget/retry bounds).
    pub fn resolve(self) -> Result<RuntimeConfigSpec, EngineError> {
        let max_steps_per_turn = self.max_steps_per_turn.unwrap_or(32);
        if max_steps_per_turn == 0 {
            return Err(EngineError::InvalidConfig(
                "max_steps_per_turn must be at least 1".to_owned(),
            ));
        }
        let max_verification_attempts = self.max_verification_attempts.unwrap_or(2);
        if max_verification_attempts == 0 {
            return Err(EngineError::InvalidConfig(
                "max_verification_attempts must be at least 1".to_owned(),
            ));
        }
        let max_concurrent_read_only_tools = self
            .max_concurrent_read_only_tools
            .unwrap_or(DEFAULT_MAX_CONCURRENT_READ_ONLY_TOOLS);
        if max_concurrent_read_only_tools == 0 {
            return Err(EngineError::InvalidConfig(
                "max_concurrent_read_only_tools must be at least 1".to_owned(),
            ));
        }
        let cross_model_reasoning = self.cross_model_reasoning.unwrap_or_default();
        let context_budget = match self.context_budget {
            Some(req) => Some(
                req.resolve()
                    .map_err(|err| EngineError::InvalidConfig(err.to_string()))?,
            ),
            None => None,
        };
        let retry_policy = match self.retry_policy {
            Some(req) => req.resolve()?,
            None => RetryPolicySpec::disabled(),
        };
        Ok(RuntimeConfigSpec {
            max_steps_per_turn,
            max_verification_attempts,
            cross_model_reasoning,
            max_concurrent_read_only_tools,
            context_budget,
            retry_policy,
        })
    }
}

/// Environment-agnostic entry facade exposed to host servers and embedded callers.
#[derive(Clone, Debug)]
pub struct RuntimeFacade {
    config: RuntimeConfigSpec,
}

impl RuntimeFacade {
    /// Initializes a runtime facade from a resolved [`RuntimeConfigSpec`].
    #[must_use]
    pub const fn new(config: RuntimeConfigSpec) -> Self {
        Self { config }
    }

    /// Returns the validated runtime configuration.
    #[must_use]
    pub const fn config(&self) -> &RuntimeConfigSpec {
        &self.config
    }

    /// Returns the semantic runtime contract identifier advertised by host servers.
    #[must_use]
    pub const fn runtime_contract_version(&self) -> &'static str {
        "hameo.runtime/v0.1"
    }
}

#[cfg(test)]
mod tests {
    use hameo_llm::CrossModelReasoningPolicy;

    use super::EngineError;
    use super::RuntimeConfigRequest;

    #[test]
    fn resolves_default_and_rejects_zero_bounds() {
        let spec = RuntimeConfigRequest::default()
            .resolve()
            .expect("default config resolves");
        assert_eq!(spec.max_steps_per_turn, 32);
        assert_eq!(spec.max_verification_attempts, 2);
        assert_eq!(spec.cross_model_reasoning, CrossModelReasoningPolicy::Drop);
        assert_eq!(
            spec.max_concurrent_read_only_tools,
            super::DEFAULT_MAX_CONCURRENT_READ_ONLY_TOOLS
        );

        let err = RuntimeConfigRequest {
            max_steps_per_turn: Some(0),
            ..RuntimeConfigRequest::default()
        }
        .resolve()
        .expect_err("zero steps rejected");
        assert!(matches!(err, EngineError::InvalidConfig(_)));

        let err = RuntimeConfigRequest {
            max_verification_attempts: Some(0),
            ..RuntimeConfigRequest::default()
        }
        .resolve()
        .expect_err("zero verification attempts rejected");
        assert!(matches!(err, EngineError::InvalidConfig(_)));

        let err = RuntimeConfigRequest {
            max_concurrent_read_only_tools: Some(0),
            ..RuntimeConfigRequest::default()
        }
        .resolve()
        .expect_err("zero concurrency bound rejected");
        assert!(matches!(err, EngineError::InvalidConfig(_)));
    }
}
