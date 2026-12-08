use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

use hameo_tools::CapabilityError;
use hameo_tools::SandboxMode;

use super::NetworkAccess;
use super::OsSandboxSpec;
use super::SandboxedCommand;
use super::check_no_nul_os;
use super::check_no_nul_str;
use super::effective_network_access;
use super::is_executable_file;

/// Searches standard Linux locations and `PATH` for the Bubblewrap (`bwrap`) binary.
pub(crate) fn detect_bwrap_executable() -> Result<PathBuf, CapabilityError> {
    for fixed in ["/usr/bin/bwrap", "/bin/bwrap"] {
        let candidate = PathBuf::from(fixed);
        if is_executable_file(&candidate) {
            return Ok(candidate);
        }
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let candidate = dir.join("bwrap");
            if is_executable_file(&candidate) {
                return Ok(candidate);
            }
        }
    }
    Err(CapabilityError::PermissionDenied(
        "Linux OS sandbox backend `bwrap` was not found in `/usr/bin`, `/bin`, or PATH".to_owned(),
    ))
}

/// Builds a Linux `bwrap` (Bubblewrap) namespace/mount-confined command invocation.
pub(crate) fn build_bwrap_command(
    spec: &OsSandboxSpec,
    executable: &Path,
    program: &str,
    args: &[String],
    cwd: &Path,
    allow_pty: bool,
) -> Result<SandboxedCommand, CapabilityError> {
    if program.trim().is_empty() {
        return Err(CapabilityError::ExecutionFailed(
            "process program must not be empty".to_owned(),
        ));
    }
    check_no_nul_os(executable.as_os_str(), "sandbox executable")?;
    check_no_nul_str(program, "program")?;
    for arg in args {
        check_no_nul_str(arg, "program argument")?;
    }
    check_no_nul_os(cwd.as_os_str(), "cwd")?;

    let mut cmd_args = vec![
        OsString::from("--unshare-user"),
        OsString::from("--unshare-pid"),
        OsString::from("--unshare-ipc"),
        OsString::from("--unshare-uts"),
        OsString::from("--die-with-parent"),
    ];
    if !allow_pty {
        cmd_args.push(OsString::from("--new-session"));
    }

    if effective_network_access(spec.mode, spec.network_access) == NetworkAccess::Denied {
        cmd_args.push(OsString::from("--unshare-net"));
    }

    cmd_args.extend([
        OsString::from("--ro-bind"),
        OsString::from("/"),
        OsString::from("/"),
        OsString::from("--dev"),
        OsString::from("/dev"),
        OsString::from("--proc"),
        OsString::from("/proc"),
    ]);

    if spec.mode != SandboxMode::ReadOnly {
        for root in &spec.writable_roots {
            check_no_nul_os(root.as_os_str(), "writable root")?;
            cmd_args.push(OsString::from("--bind"));
            cmd_args.push(root.as_os_str().to_os_string());
            cmd_args.push(root.as_os_str().to_os_string());
        }
        for protected in &spec.protected_read_only_subpaths {
            check_no_nul_os(protected.as_os_str(), "protected subpath")?;
            cmd_args.push(OsString::from("--ro-bind-try"));
            cmd_args.push(protected.as_os_str().to_os_string());
            cmd_args.push(protected.as_os_str().to_os_string());
        }
    }

    cmd_args.push(OsString::from("--chdir"));
    cmd_args.push(cwd.as_os_str().to_os_string());
    cmd_args.push(OsString::from("--"));
    cmd_args.push(OsString::from(program));
    for arg in args {
        cmd_args.push(OsString::from(arg));
    }

    Ok(SandboxedCommand {
        program: executable.as_os_str().to_os_string(),
        args: cmd_args,
        cwd: Some(cwd.to_path_buf()),
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::path::PathBuf;

    use hameo_tools::SandboxMode;

    use super::build_bwrap_command;
    use crate::os_sandbox::NetworkAccess;
    use crate::os_sandbox::OsSandboxBackend;
    use crate::os_sandbox::OsSandboxSpec;

    fn sample_spec(
        mode: SandboxMode,
        network_access: NetworkAccess,
        ws: PathBuf,
        extra: Vec<PathBuf>,
    ) -> OsSandboxSpec {
        let protected = vec![ws.join(".git/hooks"), ws.join(".git/config")];
        let mut writable_roots = Vec::new();
        if mode != SandboxMode::ReadOnly {
            writable_roots.push(ws.clone());
            writable_roots.extend(extra);
        }
        OsSandboxSpec {
            backend: OsSandboxBackend::LinuxBubblewrap {
                executable: Some(PathBuf::from("/usr/bin/bwrap")),
            },
            mode,
            network_access,
            workspace_root: ws,
            writable_roots,
            protected_read_only_subpaths: protected,
        }
    }

    #[test]
    fn read_only_emits_namespace_isolation_and_no_writable_binds() {
        let ws = PathBuf::from("/workspace");
        let spec = sample_spec(
            SandboxMode::ReadOnly,
            NetworkAccess::Allowed,
            ws.clone(),
            Vec::new(),
        );
        let cmd = build_bwrap_command(
            &spec,
            Path::new("/usr/bin/bwrap"),
            "ls",
            &["-la".to_owned()],
            &ws,
            false,
        )
        .expect("build bwrap ro");

        let rendered: Vec<String> = cmd
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(rendered.contains(&"--unshare-user".to_owned()));
        assert!(rendered.contains(&"--unshare-pid".to_owned()));
        assert!(rendered.contains(&"--unshare-ipc".to_owned()));
        assert!(rendered.contains(&"--unshare-uts".to_owned()));
        assert!(rendered.contains(&"--die-with-parent".to_owned()));
        assert!(rendered.contains(&"--new-session".to_owned()));
        assert!(rendered.contains(&"--unshare-net".to_owned()));
        assert!(rendered.windows(3).any(|w| w == ["--ro-bind", "/", "/"]));
        assert!(!rendered.contains(&"--bind".to_owned()));
        assert!(!rendered.contains(&"--ro-bind-try".to_owned()));
        let dash = rendered.iter().position(|a| a == "--").expect("--");
        assert_eq!(rendered[dash..], ["--", "ls", "-la"]);
    }

    #[test]
    fn workspace_write_binds_roots_protects_git_and_controls_unshare_net() {
        let ws = PathBuf::from("/workspace");
        let extra = PathBuf::from("/tmp/cache");
        let denied_net = sample_spec(
            SandboxMode::WorkspaceWrite,
            NetworkAccess::Denied,
            ws.clone(),
            vec![extra],
        );
        let cmd_denied = build_bwrap_command(
            &denied_net,
            Path::new("/usr/bin/bwrap"),
            "sh",
            &["-c".to_owned(), "echo ok".to_owned()],
            &ws,
            false,
        )
        .expect("build workspace write bwrap");
        let rendered_denied: Vec<String> = cmd_denied
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(rendered_denied.contains(&"--unshare-net".to_owned()));
        assert!(
            rendered_denied
                .windows(3)
                .any(|w| w == ["--bind", "/workspace", "/workspace"])
        );
        assert!(
            rendered_denied
                .windows(3)
                .any(|w| w == ["--bind", "/tmp/cache", "/tmp/cache"])
        );
        assert!(rendered_denied.windows(3).any(|w| w
            == [
                "--ro-bind-try",
                "/workspace/.git/hooks",
                "/workspace/.git/hooks"
            ]));
        assert!(rendered_denied.windows(3).any(|w| {
            w == [
                "--ro-bind-try",
                "/workspace/.git/config",
                "/workspace/.git/config",
            ]
        }));
        assert!(
            rendered_denied
                .windows(2)
                .any(|w| w == ["--chdir", "/workspace"])
        );

        let allowed_net = sample_spec(
            SandboxMode::WorkspaceWrite,
            NetworkAccess::Allowed,
            ws.clone(),
            Vec::new(),
        );
        let cmd_allowed = build_bwrap_command(
            &allowed_net,
            Path::new("/usr/bin/bwrap"),
            "curl",
            &[],
            &ws,
            false,
        )
        .expect("build allowed network bwrap");
        let rendered_allowed: Vec<String> = cmd_allowed
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(!rendered_allowed.contains(&"--unshare-net".to_owned()));

        let restricted = sample_spec(
            SandboxMode::RestrictedNetwork,
            NetworkAccess::Allowed,
            ws.clone(),
            Vec::new(),
        );
        let cmd_restricted = build_bwrap_command(
            &restricted,
            Path::new("/usr/bin/bwrap"),
            "curl",
            &[],
            &ws,
            false,
        )
        .expect("build restricted network bwrap");
        let rendered_restricted: Vec<String> = cmd_restricted
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(rendered_restricted.contains(&"--unshare-net".to_owned()));

        let cmd_pty = build_bwrap_command(
            &restricted,
            Path::new("/usr/bin/bwrap"),
            "sh",
            &[],
            &ws,
            true,
        )
        .expect("build pty bwrap");
        let rendered_pty: Vec<String> = cmd_pty
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert!(!rendered_pty.contains(&"--new-session".to_owned()));
        assert!(rendered_pty.contains(&"--unshare-net".to_owned()));
    }
}
