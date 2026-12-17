//! Transport adapters connecting [`crate::RpcRouter`] to external frontends.

mod peer;
pub mod stdio;

pub use peer::ClientPeer;
pub use peer::OutboundFrames;
pub use peer::PeerRequestError;
pub use peer::client_channel;
