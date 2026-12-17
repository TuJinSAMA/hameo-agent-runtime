//! Append-only event-sourced session log, visibility scopes, and projections.

#![forbid(unsafe_code)]

mod event;
mod projection;
mod store;

pub use event::InstructionSourceKind;
pub use event::SchemaVersion;
pub use event::SessionErrorInfo;
pub use event::SessionEventEnvelope;
pub use event::SessionEventPayload;
pub use event::SessionTurnTerminal;
pub use event::SessionVerificationFinding;
pub use event::UserInputSource;
pub use event::VisibilityScope;
pub use projection::SessionProjection;
pub use projection::SessionSummary;
pub use projection::SessionSummaryProjection;
pub use projection::UnsettledEffectSummary;
pub use projection::project_events;
pub use store::InMemorySessionStore;
pub use store::SessionError;
pub use store::SessionStore;
