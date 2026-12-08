//! Host daemon exposing the Hameo runtime over transport-agnostic JSON-RPC routing.

mod router;
pub mod transport;

pub use router::RpcRouter;
pub use router::ServerError;
