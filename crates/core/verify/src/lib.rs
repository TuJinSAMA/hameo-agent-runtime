//! Verification-first completion gates ensuring model outputs are backed by
//! explicit evidence and settled effect ledgers.

#![forbid(unsafe_code)]

mod gate;

pub use gate::EffectSettledVerifier;
pub use gate::ResponseNotTruncatedVerifier;
pub use gate::StructuredOutputVerifier;
pub use gate::VerificationContext;
pub use gate::VerificationFinding;
pub use gate::VerificationGate;
pub use gate::VerificationReport;
pub use gate::VerificationVerdict;
pub use gate::Verifier;
pub use gate::VerifyError;
