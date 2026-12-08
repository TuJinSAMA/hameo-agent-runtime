use std::env;
use std::path::PathBuf;

use thiserror::Error;

/// Error returned when locating a workspace binary (`hameo-server` or `hameo`) fails.
///
/// The harness never silently skips scenarios when binaries are missing.
#[derive(Debug, Error)]
pub enum BinaryLocatorError {
    #[error("environment override `{env_var}` points to missing binary: {}", path.display())]
    EnvOverrideMissing {
        env_var: &'static str,
        path: PathBuf,
    },

    #[error("failed to determine current test executable path: {0}")]
    CurrentExe(#[from] std::io::Error),

    #[error("unable to derive cargo target directory from test binary: {}", exe_path.display())]
    TargetDirNotFound { exe_path: PathBuf },

    #[error(
        "required binary `{binary}` not found at {}; build it first or set `{env_var}`",
        expected.display()
    )]
    BinaryNotFound {
        env_var: &'static str,
        binary: String,
        expected: PathBuf,
    },
}

/// Resolves a workspace binary from `env_var`, falling back to the cargo target
/// profile directory containing the running test binary.
///
/// # Errors
/// Returns [`BinaryLocatorError`] if the override points to a nonexistent path or
/// the compiled executable cannot be found.
pub fn resolve_workspace_binary(
    env_var: &'static str,
    binary_name: &str,
) -> Result<PathBuf, BinaryLocatorError> {
    if let Some(raw) = env::var_os(env_var)
        && !raw.is_empty()
    {
        let path = PathBuf::from(raw);
        if path.is_file() {
            return Ok(path);
        }
        return Err(BinaryLocatorError::EnvOverrideMissing { env_var, path });
    }

    let current_exe = env::current_exe()?;
    let Some(exe_dir) = current_exe.parent() else {
        return Err(BinaryLocatorError::TargetDirNotFound {
            exe_path: current_exe,
        });
    };

    let profile_dir = if exe_dir.file_name().and_then(|s| s.to_str()) == Some("deps") {
        let Some(parent) = exe_dir.parent() else {
            return Err(BinaryLocatorError::TargetDirNotFound {
                exe_path: current_exe,
            });
        };
        parent
    } else {
        exe_dir
    };

    let filename = format!("{binary_name}{}", env::consts::EXE_SUFFIX);
    let candidate = profile_dir.join(&filename);
    if candidate.is_file() {
        return Ok(candidate);
    }

    Err(BinaryLocatorError::BinaryNotFound {
        env_var,
        binary: filename,
        expected: candidate,
    })
}

/// Resolves the `hameo-server` executable using `HAMEO_SERVER_BIN` or cargo's target directory.
///
/// # Errors
/// Returns [`BinaryLocatorError`] when the binary is absent.
pub fn resolve_server_binary() -> Result<PathBuf, BinaryLocatorError> {
    resolve_workspace_binary("HAMEO_SERVER_BIN", "hameo-server")
}

/// Resolves the `hameo` reference CLI executable using `HAMEO_CLI_BIN` or cargo's target directory.
///
/// # Errors
/// Returns [`BinaryLocatorError`] when the binary is absent.
pub fn resolve_cli_binary() -> Result<PathBuf, BinaryLocatorError> {
    resolve_workspace_binary("HAMEO_CLI_BIN", "hameo")
}
