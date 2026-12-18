//! End-to-end conformance and scenario harness driving real Hameo binaries
//! over stdio JSON-RPC v1 and local loopback mock SSE providers.

#![forbid(unsafe_code)]

pub mod binary;
pub mod mock_provider;
pub mod pty;
pub mod replay;
pub mod rpc_client;
