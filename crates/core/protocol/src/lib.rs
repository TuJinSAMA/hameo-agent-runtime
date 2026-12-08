//! Core protocol types shared across Hameo Core and Host crates.
//!
//! This crate intentionally defines only domain identifiers, error codes,
//! failure classifications, shared lifecycle value types, async/clock primitives,
//! and transport-agnostic JSON-RPC envelopes.

#![forbid(unsafe_code)]

mod effect;
mod error;
mod ids;
mod primitives;
mod rpc;
mod turn;

pub use effect::EffectClass;
pub use effect::EffectDeclaration;
pub use effect::EffectState;
pub use effect::ReconcileOutcome;
pub use error::ErrorCode;
pub use error::FailureKind;
pub use error::ProtocolError;
pub use ids::EffectId;
pub use ids::EventSeq;
pub use ids::IdempotencyKey;
pub use ids::RunId;
pub use ids::SessionId;
pub use ids::StepId;
pub use ids::ToolCallId;
pub use ids::TurnId;
pub use primitives::BoxFuture;
pub use primitives::CancellationFuture;
pub use primitives::CancellationToken;
pub use primitives::Clock;
pub use primitives::MonotonicClock;
pub use primitives::SystemClock;
pub use rpc::JsonRpcVersion;
pub use rpc::RpcErrorObject;
pub use rpc::RpcId;
pub use rpc::RpcNotification;
pub use rpc::RpcRequest;
pub use rpc::RpcResponse;
pub use turn::TurnState;
pub use turn::TurnTransitionError;
pub use turn::VerificationVerdict;
