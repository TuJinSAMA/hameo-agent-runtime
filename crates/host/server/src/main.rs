use std::io;
use std::process::ExitCode;

use hameo_core::RuntimeConfigRequest;
use hameo_core::RuntimeFacade;
use hameo_server::RpcRouter;
use hameo_server::transport::stdio::StdioTransport;

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("hameo-server failed: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let config = RuntimeConfigRequest::default().resolve()?;
    let router = RpcRouter::new(RuntimeFacade::new(config));
    let stdin = io::stdin();
    let stdout = io::stdout();
    StdioTransport::serve(&router, stdin.lock(), stdout.lock())?;
    Ok(())
}
