//! Versioned wire data transfer objects (DTOs) exposed across JSON-RPC boundaries.
//!
//! Wire types are intentionally decoupled from internal runtime and session
//! representations so internal refactors never break external protocol compatibility.

pub mod v1;
