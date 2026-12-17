use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use hameo_protocol::CancellationToken;
use hameo_server::DEFAULT_APPROVAL_TIMEOUT;
use hameo_server::RpcApprovalProvider;
use hameo_server::RpcRouter;
use hameo_server::RuntimeAssembler;
use hameo_server::SERVER_VERSION;
use hameo_server::ServerCliAction;
use hameo_server::ServerConfigSpec;
use hameo_server::ServerError;
use hameo_server::init_redacted_stderr_tracing_with_directive;
use hameo_server::transport::client_channel;
use hameo_server::transport::stdio::StdioTransport;

/// Budget for closing MCP clients after the transport stopped.
const MCP_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);
/// Budget for blocking stdio workers when the async runtime is torn down.
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);

enum RunOutcome {
    Exit(ExitCode),
    ConfigError(ServerError),
    RuntimeError(ServerError),
}

fn main() -> ExitCode {
    match run() {
        RunOutcome::Exit(code) => code,
        RunOutcome::ConfigError(err) => {
            eprintln!("hameo-server configuration error: {err}");
            ExitCode::from(2)
        }
        RunOutcome::RuntimeError(err) => {
            eprintln!("hameo-server failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> RunOutcome {
    let action = match ServerCliAction::parse_from(std::env::args_os()) {
        Ok(action) => action,
        Err(err) => return RunOutcome::ConfigError(err),
    };

    let overrides = match action {
        ServerCliAction::PrintVersion => {
            println!("hameo-server {SERVER_VERSION}");
            return RunOutcome::Exit(ExitCode::SUCCESS);
        }
        ServerCliAction::PrintHelp => {
            print!("{}", ServerCliAction::help_text());
            return RunOutcome::Exit(ExitCode::SUCCESS);
        }
        ServerCliAction::Run(overrides) => overrides,
    };

    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(err) => return RunOutcome::ConfigError(ServerError::Io(err)),
    };

    let request = match overrides.load_request(&cwd, &|key| std::env::var(key).ok()) {
        Ok(req) => req,
        Err(err) => return RunOutcome::ConfigError(err),
    };

    let spec = match request.resolve() {
        Ok(spec) => spec,
        Err(err) => return RunOutcome::ConfigError(err),
    };

    // stdout carries protocol frames only; every diagnostic goes to stderr.
    let _ = init_redacted_stderr_tracing_with_directive(
        spec.logging.level,
        spec.logging.env_filter.as_deref(),
        spec.redacted_secrets.clone(),
    );

    tracing::info!(
        version = SERVER_VERSION,
        provider_kind = %spec.provider.kind,
        model = %spec.provider.endpoint.default_model,
        workspace = %spec.local_env.workspace_root.display(),
        "hameo-server initialized configuration"
    );
    tracing::trace!(
        approval_mode = ?spec.approval.mode,
        sandbox_mode = ?spec.local_env.sandbox_mode,
        mcp_servers = spec.mcp_servers.len(),
        "hameo-server trace logging active on stderr"
    );

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => return RunOutcome::RuntimeError(ServerError::Io(err)),
    };
    let served = runtime.block_on(serve_stdio(spec));
    // Stdin is read on a blocking worker; bound teardown so exit never waits on it.
    runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    match served {
        Ok(()) => {
            tracing::info!("hameo-server stopped");
            RunOutcome::Exit(ExitCode::SUCCESS)
        }
        Err(err) => RunOutcome::RuntimeError(err),
    }
}

async fn serve_stdio(spec: ServerConfigSpec) -> Result<(), ServerError> {
    let (peer, outbound) = client_channel();
    let approval_timeout = spec
        .approval
        .request_timeout_ms
        .map_or(DEFAULT_APPROVAL_TIMEOUT, Duration::from_millis);
    let assembled = RuntimeAssembler::from_spec(spec)
        .with_approval_provider(Arc::new(RpcApprovalProvider::new(
            peer.clone(),
            approval_timeout,
        )))
        .assemble(&CancellationToken::new())
        .await?;
    let assembled = Arc::new(assembled);
    let router = RpcRouter::new(Arc::clone(&assembled), peer);

    let served = StdioTransport::new()
        .serve(router, outbound, tokio::io::stdin(), tokio::io::stdout())
        .await;
    if tokio::time::timeout(MCP_SHUTDOWN_TIMEOUT, assembled.shutdown())
        .await
        .is_err()
    {
        tracing::warn!("MCP clients did not close within the shutdown budget");
    }
    served
}
