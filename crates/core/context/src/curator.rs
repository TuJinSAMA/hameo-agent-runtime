use hameo_llm::EvidenceRef;
use hameo_protocol::ErrorCode;
use hameo_protocol::EventSeq;
use hameo_protocol::FailureKind;
use hameo_protocol::ProtocolError;
use hameo_session::SessionEventEnvelope;
use hameo_session::VisibilityScope;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

/// Traceable origin of an item considered during model context assembly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContextItemSource {
    SessionEvent(EventSeq),
    PolicyInstruction(String),
    Evidence(EvidenceRef),
}

/// Audit record explaining why a candidate source was included or omitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSelectionRecord {
    pub source: ContextItemSource,
    pub included: bool,
    pub reason: String,
}

/// Output produced by a rule-based or model-driven [`ContextCurator`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurationDirective {
    pub curator_id: String,
    /// Explicit sequence allow-list when selective filtering is applied; `None` keeps all eligible events.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_seqs: Option<Vec<EventSeq>>,
    pub dropped_seqs: Vec<EventSeq>,
    pub rationale: String,
}

/// Module-local error type for context curation and assembly.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ContextError {
    #[error("context assembly failed due to empty input source")]
    EmptySelectionSource,

    #[error("curator referenced unknown session event sequence {0}")]
    UnknownSequence(EventSeq),

    #[error("invalid context budget configuration: {0}")]
    InvalidBudget(String),

    #[error("context curation failed: {0}")]
    CurationFailed(String),
}

impl From<ContextError> for ProtocolError {
    fn from(err: ContextError) -> Self {
        match err {
            ContextError::EmptySelectionSource
            | ContextError::UnknownSequence(_)
            | ContextError::InvalidBudget(_) => Self::Boundary {
                code: ErrorCode::InvalidInput,
                kind: FailureKind::InvalidInput,
                message: err.to_string(),
            },
            ContextError::CurationFailed(_) => Self::Boundary {
                code: ErrorCode::Internal,
                kind: FailureKind::NonRetryable,
                message: err.to_string(),
            },
        }
    }
}

/// Seam for deciding which session records enter a model request.
///
/// Implementations may range from deterministic policies to secondary curator
/// models or graph traversals.
pub trait ContextCurator: Send + Sync {
    /// Stable name identifying this curation strategy in audit logs.
    fn curator_id(&self) -> &str;

    /// Computes a curation directive over committed session events.
    ///
    /// # Errors
    /// Returns [`ContextError`] if curation cannot produce a valid directive.
    fn curate(&self, events: &[SessionEventEnvelope]) -> Result<CurationDirective, ContextError>;
}

/// Baseline deterministic curator admitting all non-`AuditOnly` events.
#[derive(Debug, Default)]
pub struct AcceptEligibleCurator;

impl ContextCurator for AcceptEligibleCurator {
    fn curator_id(&self) -> &str {
        "accept_eligible_v1"
    }

    fn curate(&self, events: &[SessionEventEnvelope]) -> Result<CurationDirective, ContextError> {
        let mut include_seqs = Vec::new();
        let mut dropped_seqs = Vec::new();

        for event in events {
            match event.visibility {
                VisibilityScope::AuditOnly => dropped_seqs.push(event.seq),
                VisibilityScope::ModelEligible | VisibilityScope::RedactedEvidence => {
                    include_seqs.push(event.seq);
                }
            }
        }

        Ok(CurationDirective {
            curator_id: self.curator_id().to_owned(),
            include_seqs: Some(include_seqs),
            dropped_seqs,
            rationale: "admit all model-eligible and redacted-evidence events".to_owned(),
        })
    }
}
