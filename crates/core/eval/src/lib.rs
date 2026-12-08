//! Offline deterministic replay verification and evaluation primitives.

#![forbid(unsafe_code)]

mod replay;

pub use replay::DeterministicReplayChecker;
pub use replay::EvalError;
pub use replay::ReplayCheckResult;
pub use replay::ReplayDiscrepancy;
