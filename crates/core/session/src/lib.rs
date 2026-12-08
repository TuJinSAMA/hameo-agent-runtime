//! Append-only event-sourced session log, visibility scopes, and projections.

#![forbid(unsafe_code)]

mod event;
mod projection;
mod store;

pub use event::SchemaVersion;
pub use event::SessionEventEnvelope;
pub use event::SessionEventPayload;
pub use event::VisibilityScope;
pub use projection::SessionProjection;
pub use projection::project_events;
pub use store::InMemorySessionStore;
pub use store::SessionError;
pub use store::SessionStore;
