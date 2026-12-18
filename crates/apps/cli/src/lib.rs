//! Reference stdio JSON-RPC v1 command-line client for Hameo Agent Runtime.
//!
//! By ADR-0015 and Gate C1, `hameo-cli` communicates exclusively with `hameo-server`
//! over stdio JSON-RPC v1 and depends only on `hameo-protocol` among workspace crates.

#![forbid(unsafe_code)]

pub mod approval_prompt;
pub mod cli;
pub mod commands;
pub mod discovery;
pub mod error;
pub mod exec;
pub mod process;
pub mod render;
pub mod repl;
pub mod rpc;

pub use approval_prompt::ApprovalPromptPolicy;
pub use approval_prompt::InterruptSignal;
pub use approval_prompt::PendingApprovalPrompt;
pub use approval_prompt::PendingInputPrompt;
pub use approval_prompt::PromptInputOutcome;
pub use approval_prompt::StdinEvent;
pub use cli::CliAction;
pub use cli::ExecPromptSource;
pub use cli::ExecRequest;
pub use cli::ExecSpec;
pub use cli::ReplRequest;
pub use cli::ReplSpec;
pub use cli::ServerLaunchRequest;
pub use cli::ServerLaunchSpec;
pub use cli::ServerLogLevel;
pub use cli::ServerOsSandbox;
pub use cli::ServerProviderKind;
pub use cli::ServerSandboxMode;
pub use commands::CommandOutcome;
pub use commands::ReplCommand;
pub use commands::ReplSessionState;
pub use discovery::DiscoverySource;
pub use discovery::ResolvedServerBinary;
pub use discovery::resolve_server_binary;
pub use error::CliError;
pub use error::CliExitCode;
pub use exec::ExecIo;
pub use exec::run_exec;
pub use process::ServerProcess;
pub use process::SpawnedServer;
pub use render::ExecRenderer;
pub use render::ExecTurnOutcome;
pub use render::ReplTurnRenderer;
pub use repl::ReplInputMode;
pub use repl::ReplIo;
pub use repl::run_repl;
pub use rpc::ClientInboundEvent;
pub use rpc::ConnectedServer;
pub use rpc::RpcChannels;
pub use rpc::RpcClient;
pub use rpc::ServerInboundRequest;

/// Client identifier advertised during `runtime/initialize`.
pub const CLI_NAME: &str = "hameo-cli";

/// Package version advertised by `hameo --version` and `runtime/initialize`.
pub const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");
