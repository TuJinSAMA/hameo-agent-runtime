//! Four-tier `hameo-server` binary discovery implementing ADR-0015 Decision 3.

use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::path::PathBuf;

use crate::error::CliError;

/// Environment variable overriding the `hameo-server` executable path.
pub const ENV_HAMEO_SERVER: &str = "HAMEO_SERVER";

/// Default executable stem searched beside `hameo` and on `PATH`.
pub const SERVER_BINARY_NAME: &str = "hameo-server";

/// Tier from which the `hameo-server` executable was resolved.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DiscoverySource {
    CliFlag,
    EnvVar,
    SiblingDir,
    PathEnv,
}

/// Resolved path and discovery provenance for a `hameo-server` executable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedServerBinary {
    pub path: PathBuf,
    pub source: DiscoverySource,
}

/// Resolves `hameo-server` strictly in ADR-0015 order:
/// `--server` -> `HAMEO_SERVER` -> directory of running `hameo` -> `PATH`.
///
/// # Errors
/// Returns [`CliError::ServerNotFound`] if an explicit override (`--server` or non-empty
/// `HAMEO_SERVER`) does not point to an executable file (without falling back), or when
/// none of the tiers locate an executable `hameo-server`.
pub fn resolve_server_binary(
    explicit_flag: Option<&Path>,
) -> Result<ResolvedServerBinary, CliError> {
    let current_exe = std::env::current_exe().ok();
    resolve_server_binary_with(
        explicit_flag,
        &|key| std::env::var_os(key),
        current_exe.as_deref(),
    )
}

/// Testable pure resolver accepting injected environment lookup and `current_exe` path.
///
/// # Errors
/// Returns [`CliError::ServerNotFound`] when discovery fails according to ADR-0015 rules.
pub fn resolve_server_binary_with<F>(
    explicit_flag: Option<&Path>,
    env_lookup: &F,
    current_exe: Option<&Path>,
) -> Result<ResolvedServerBinary, CliError>
where
    F: Fn(&str) -> Option<OsString>,
{
    if let Some(flag_path) = explicit_flag {
        if is_executable_file(flag_path) {
            return Ok(ResolvedServerBinary {
                path: flag_path.to_path_buf(),
                source: DiscoverySource::CliFlag,
            });
        }
        return Err(CliError::ServerNotFound {
            searched: vec![format!("--server {}", flag_path.display())],
        });
    }

    if let Some(env_raw) = env_lookup(ENV_HAMEO_SERVER)
        && !env_raw.is_empty()
        && !env_raw.to_str().is_some_and(|text| text.trim().is_empty())
    {
        let env_path = PathBuf::from(env_raw);
        if is_executable_file(&env_path) {
            return Ok(ResolvedServerBinary {
                path: env_path,
                source: DiscoverySource::EnvVar,
            });
        }
        return Err(CliError::ServerNotFound {
            searched: vec![format!("{ENV_HAMEO_SERVER}={}", env_path.display())],
        });
    }

    let mut searched = Vec::new();
    let binary_filename = format!("{SERVER_BINARY_NAME}{}", std::env::consts::EXE_SUFFIX);

    if let Some(exe_dir) = current_exe.and_then(Path::parent) {
        let candidate = exe_dir.join(&binary_filename);
        searched.push(format!("sibling {}", candidate.display()));
        if is_executable_file(&candidate) {
            return Ok(ResolvedServerBinary {
                path: candidate,
                source: DiscoverySource::SiblingDir,
            });
        }
    }

    if let Some(path_env) = env_lookup("PATH") {
        for dir in std::env::split_paths(&path_env) {
            if dir.as_os_str().is_empty() {
                continue;
            }
            let candidate = dir.join(&binary_filename);
            searched.push(format!("PATH {}", candidate.display()));
            if is_executable_file(&candidate) {
                return Ok(ResolvedServerBinary {
                    path: candidate,
                    source: DiscoverySource::PathEnv,
                });
            }
        }
    }

    if searched.is_empty() {
        searched.push("PATH (unset)".to_owned());
    }

    Err(CliError::ServerNotFound { searched })
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs;
    use std::path::Path;
    use std::path::PathBuf;
    use std::time::SystemTime;
    use std::time::UNIX_EPOCH;

    use super::DiscoverySource;
    use super::ENV_HAMEO_SERVER;
    use super::SERVER_BINARY_NAME;
    use super::resolve_server_binary_with;
    use crate::error::CliExitCode;

    struct TempDirGuard(PathBuf);

    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let dir = std::env::temp_dir().join(format!(
                "hameo-cli-discovery-{label}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn create_fake_binary(dir: &Path, name: &str, executable: bool) -> PathBuf {
        let filename = format!("{name}{}", std::env::consts::EXE_SUFFIX);
        let path = dir.join(filename);
        fs::write(&path, b"#!/bin/sh\nexit 0\n").expect("write fake binary");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = if executable { 0o755 } else { 0o644 };
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).expect("chmod");
        }
        #[cfg(not(unix))]
        let _ = executable;
        path
    }

    #[test]
    fn enforces_four_tier_precedence_and_non_fallback_for_explicit_overrides() {
        let root = TempDirGuard::new("precedence");
        let flag_dir = root.0.join("flag");
        let env_dir = root.0.join("env");
        let sibling_dir = root.0.join("sibling");
        let path_dir = root.0.join("path");
        for dir in [&flag_dir, &env_dir, &sibling_dir, &path_dir] {
            fs::create_dir_all(dir).expect("mkdir");
        }

        let flag_bin = create_fake_binary(&flag_dir, "custom-server", true);
        let env_bin = create_fake_binary(&env_dir, "env-server", true);
        let sibling_bin = create_fake_binary(&sibling_dir, SERVER_BINARY_NAME, true);
        let path_bin = create_fake_binary(&path_dir, SERVER_BINARY_NAME, true);
        let current_exe = sibling_dir.join("hameo");

        let mut env_map: BTreeMap<&str, OsString> = BTreeMap::new();
        env_map.insert(ENV_HAMEO_SERVER, env_bin.as_os_str().to_os_string());
        env_map.insert("PATH", path_dir.as_os_str().to_os_string());

        // Tier 1: --server wins over HAMEO_SERVER, sibling, PATH.
        let r1 = resolve_server_binary_with(
            Some(&flag_bin),
            &|k| env_map.get(k).cloned(),
            Some(&current_exe),
        )
        .expect("tier 1");
        assert_eq!(r1.source, DiscoverySource::CliFlag);
        assert_eq!(r1.path, flag_bin);

        // Missing explicit --server must NOT fall back to lower tiers.
        let missing = root.0.join("does-not-exist");
        let err1 = resolve_server_binary_with(
            Some(&missing),
            &|k| env_map.get(k).cloned(),
            Some(&current_exe),
        )
        .expect_err("missing --server must fail");
        assert_eq!(err1.exit_code(), CliExitCode::ServerConnection);

        // Tier 2: HAMEO_SERVER wins over sibling and PATH.
        let r2 = resolve_server_binary_with(None, &|k| env_map.get(k).cloned(), Some(&current_exe))
            .expect("tier 2");
        assert_eq!(r2.source, DiscoverySource::EnvVar);
        assert_eq!(r2.path, env_bin);

        // Missing HAMEO_SERVER must NOT fall back to sibling/PATH.
        env_map.insert(ENV_HAMEO_SERVER, missing.as_os_str().to_os_string());
        let err2 =
            resolve_server_binary_with(None, &|k| env_map.get(k).cloned(), Some(&current_exe))
                .expect_err("missing HAMEO_SERVER must fail");
        assert_eq!(err2.exit_code(), CliExitCode::ServerConnection);

        // Empty HAMEO_SERVER falls through to Tier 3 (sibling dir).
        env_map.insert(ENV_HAMEO_SERVER, OsString::from("   "));
        let r3 = resolve_server_binary_with(None, &|k| env_map.get(k).cloned(), Some(&current_exe))
            .expect("tier 3");
        assert_eq!(r3.source, DiscoverySource::SiblingDir);
        assert_eq!(r3.path, sibling_bin);

        // Without sibling executable, Tier 4 (PATH) wins.
        fs::remove_file(&sibling_bin).expect("remove sibling");
        let r4 = resolve_server_binary_with(None, &|k| env_map.get(k).cloned(), Some(&current_exe))
            .expect("tier 4");
        assert_eq!(r4.source, DiscoverySource::PathEnv);
        assert_eq!(r4.path, path_bin);
    }

    #[cfg(unix)]
    #[test]
    fn skips_non_executable_files_on_unix() {
        let root = TempDirGuard::new("nonexec");
        let sibling_dir = root.0.join("sibling");
        let path_dir = root.0.join("path");
        fs::create_dir_all(&sibling_dir).expect("mkdir");
        fs::create_dir_all(&path_dir).expect("mkdir");

        let _non_exec_sibling = create_fake_binary(&sibling_dir, SERVER_BINARY_NAME, false);
        let exec_path = create_fake_binary(&path_dir, SERVER_BINARY_NAME, true);
        let current_exe = sibling_dir.join("hameo");

        let lookup = |k: &str| {
            if k == "PATH" {
                Some(path_dir.as_os_str().to_os_string())
            } else {
                None
            }
        };

        let resolved =
            resolve_server_binary_with(None, &lookup, Some(&current_exe)).expect("fallback PATH");
        assert_eq!(resolved.source, DiscoverySource::PathEnv);
        assert_eq!(resolved.path, exec_path);
    }
}
