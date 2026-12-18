#![forbid(unsafe_code)]

use std::io::IsTerminal as _;
use std::process::ExitCode;
use std::time::Duration;

use hameo_cli::CLI_VERSION;
use hameo_cli::CliAction;
use hameo_cli::CliError;
use hameo_cli::CliExitCode;
use hameo_cli::run_exec;
use hameo_cli::run_repl;

const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(250);

fn main() -> ExitCode {
    run().into()
}

fn run() -> CliExitCode {
    let action = match CliAction::parse_from(std::env::args_os()) {
        Ok(action) => action,
        Err(err) => {
            eprintln!("hameo: {err}");
            return err.exit_code();
        }
    };

    match action {
        CliAction::PrintVersion => {
            println!("hameo {CLI_VERSION}");
            CliExitCode::Success
        }
        CliAction::PrintHelp => {
            print!("{}", CliAction::help_text());
            CliExitCode::Success
        }
        CliAction::Exec(req) => {
            let cwd = match std::env::current_dir() {
                Ok(cwd) => cwd,
                Err(err) => {
                    eprintln!("hameo: {err}");
                    return CliExitCode::Failed;
                }
            };
            let spec = match req.resolve(&cwd, std::io::stdin().is_terminal()) {
                Ok(spec) => spec,
                Err(err) => {
                    eprintln!("hameo: {err}");
                    return err.exit_code();
                }
            };
            let runtime = match build_runtime() {
                Ok(rt) => rt,
                Err(err) => {
                    eprintln!("hameo: {err}");
                    return err.exit_code();
                }
            };
            let code = runtime.block_on(run_exec(spec));
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
            code
        }
        CliAction::Repl(req) => {
            let cwd = match std::env::current_dir() {
                Ok(cwd) => cwd,
                Err(err) => {
                    eprintln!("hameo: {err}");
                    return CliExitCode::Failed;
                }
            };
            let spec = match req.resolve(&cwd) {
                Ok(spec) => spec,
                Err(err) => {
                    eprintln!("hameo: {err}");
                    return err.exit_code();
                }
            };
            let runtime = match build_runtime() {
                Ok(rt) => rt,
                Err(err) => {
                    eprintln!("hameo: {err}");
                    return err.exit_code();
                }
            };
            let code = runtime.block_on(run_repl(spec));
            runtime.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
            code
        }
    }
}

fn build_runtime() -> Result<tokio::runtime::Runtime, CliError> {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(CliError::from)
}
