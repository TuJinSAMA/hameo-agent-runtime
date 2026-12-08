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

/// Default path to macOS Seatbelt launcher.
#[must_use]
pub(crate) fn default_seatbelt_executable() -> PathBuf {
    PathBuf::from("/usr/bin/sandbox-exec")
}

/// Builds a macOS `sandbox-exec` command invocation parameterized via `-D KEY=VALUE` bindings
/// so raw host filesystem paths are never interpolated into SBPL policy source text.
pub(crate) fn build_seatbelt_command(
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

    let mut profile = String::from(
        "(version 1)\n\
         (deny default)\n\
         (allow process-exec)\n\
         (allow process-fork)\n\
         (allow signal (target self))\n\
         (allow process-info* (target self))\n\
         (allow sysctl-read)\n\
         (allow mach-lookup\n\
           (global-name \"com.apple.system.logger\")\n\
           (global-name \"com.apple.system.notification_center\")\n\
           (global-name \"com.apple.CoreServices.coreservicesd\")\n\
           (global-name \"com.apple.SecurityServer\")\n\
           (global-name \"com.apple.bsd.dirhelper\"))\n\
         (allow file-read*)\n\
         (allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\"))\n",
    );

    if allow_pty {
        profile.push_str(
            "(allow file-ioctl (regex #\"^/dev/tty.*\"))\n\
             (allow file-read* file-write* (literal \"/dev/tty\") (regex #\"^/dev/ttys[0-9]+$\"))\n",
        );
    }

    let mut writable_keys = Vec::new();
    let mut protected_keys = Vec::new();

    if spec.mode != SandboxMode::ReadOnly {
        for (idx, root) in spec.writable_roots.iter().enumerate() {
            check_no_nul_os(root.as_os_str(), "writable root")?;
            let key = format!("WRITABLE_ROOT_{idx}");
            profile.push_str(&format!(
                "(allow file-write* (subpath (param \"{key}\")))\n"
            ));
            writable_keys.push((key, root.as_path()));
        }

        // Deny rules appear strictly AFTER allow rules because Seatbelt applies last-matching precedence.
        for (idx, protected) in spec.protected_read_only_subpaths.iter().enumerate() {
            check_no_nul_os(protected.as_os_str(), "protected subpath")?;
            let key = format!("PROTECTED_SUBPATH_{idx}");
            profile.push_str(&format!("(deny file-write* (subpath (param \"{key}\")))\n"));
            protected_keys.push((key, protected.as_path()));
        }
    }

    if effective_network_access(spec.mode, spec.network_access) == NetworkAccess::Allowed {
        profile.push_str(
            "(allow network-outbound)\n\
             (allow network-inbound)\n\
             (allow network-bind)\n\
             (allow system-socket)\n",
        );
    }

    let mut cmd_args =
        Vec::with_capacity(4 + writable_keys.len() * 2 + protected_keys.len() * 2 + args.len());
    cmd_args.push(OsString::from("-p"));
    cmd_args.push(OsString::from(profile));

    for (key, path) in writable_keys.into_iter().chain(protected_keys) {
        cmd_args.push(OsString::from("-D"));
        let mut binding = OsString::from(key);
        binding.push("=");
        binding.push(path.as_os_str());
        cmd_args.push(binding);
    }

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

    use super::build_seatbelt_command;
    use crate::os_sandbox::NetworkAccess;
    use crate::os_sandbox::OsSandboxBackend;
    use crate::os_sandbox::OsSandboxSpec;

    fn sample_spec(mode: SandboxMode, network_access: NetworkAccess, ws: PathBuf) -> OsSandboxSpec {
        let protected = vec![ws.join(".git/hooks"), ws.join(".git/config")];
        let writable_roots = if mode == SandboxMode::ReadOnly {
            Vec::new()
        } else {
            vec![ws.clone()]
        };
        OsSandboxSpec {
            backend: OsSandboxBackend::MacOsSeatbelt {
                executable: Some(PathBuf::from("/usr/bin/sandbox-exec")),
            },
            mode,
            network_access,
            workspace_root: ws,
            writable_roots,
            protected_read_only_subpaths: protected,
        }
    }

    #[test]
    fn read_only_profile_has_no_writable_roots_or_network_rules() {
        let ws = PathBuf::from("/tmp/ws_ro");
        let spec = sample_spec(SandboxMode::ReadOnly, NetworkAccess::Allowed, ws.clone());
        let cmd = build_seatbelt_command(
            &spec,
            Path::new("/usr/bin/sandbox-exec"),
            "echo",
            &["ok".to_owned()],
            &ws,
            false,
        )
        .expect("build seatbelt command");

        let rendered: Vec<String> = cmd
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(rendered[0], "-p");
        let profile = &rendered[1];
        assert!(profile.contains("(deny default)"));
        assert!(profile.contains("(allow file-read*)"));
        assert!(!profile.contains("WRITABLE_ROOT_"));
        assert!(!profile.contains("allow network-outbound"));
        assert!(!rendered.iter().any(|a| a.contains("WRITABLE_ROOT_")));
        assert_eq!(rendered[2..], ["--", "echo", "ok"]);
    }

    #[test]
    fn workspace_write_binds_roots_with_params_and_protects_git_after_allows() {
        let ws = PathBuf::from("/tmp/ws with \"quotes\"");
        let spec = sample_spec(
            SandboxMode::WorkspaceWrite,
            NetworkAccess::Denied,
            ws.clone(),
        );
        let cmd = build_seatbelt_command(
            &spec,
            Path::new("/usr/bin/sandbox-exec"),
            "sh",
            &["-c".to_owned(), "ls".to_owned()],
            &ws,
            false,
        )
        .expect("build workspace write seatbelt");

        let rendered: Vec<String> = cmd
            .args
            .iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        let profile = &rendered[1];
        // Raw path with quotes must NEVER appear in SBPL policy text; only in -D params.
        assert!(!profile.contains("quotes"));
        let allow_pos = profile
            .find("(allow file-write* (subpath (param \"WRITABLE_ROOT_0\")))")
            .expect("allow writable root rule");
        let deny_hooks_pos = profile
            .find("(deny file-write* (subpath (param \"PROTECTED_SUBPATH_0\")))")
            .expect("deny hooks rule");
        let deny_config_pos = profile
            .find("(deny file-write* (subpath (param \"PROTECTED_SUBPATH_1\")))")
            .expect("deny config rule");
        assert!(deny_hooks_pos > allow_pos);
        assert!(deny_config_pos > allow_pos);
        assert!(!profile.contains("allow network-outbound"));

        assert!(rendered.contains(&format!("WRITABLE_ROOT_0={}", ws.display())));
        assert!(rendered.contains(&format!(
            "PROTECTED_SUBPATH_0={}",
            ws.join(".git/hooks").display()
        )));
        assert!(rendered.contains(&format!(
            "PROTECTED_SUBPATH_1={}",
            ws.join(".git/config").display()
        )));
        let dash_pos = rendered.iter().position(|a| a == "--").expect("--");
        assert_eq!(rendered[dash_pos..], ["--", "sh", "-c", "ls"]);
    }

    #[test]
    fn network_clamping_respects_restricted_network_and_workspace_write_allows_when_opted_in() {
        let ws = PathBuf::from("/tmp/ws_net");
        let allowed = sample_spec(
            SandboxMode::WorkspaceWrite,
            NetworkAccess::Allowed,
            ws.clone(),
        );
        let allowed_cmd = build_seatbelt_command(
            &allowed,
            Path::new("/usr/bin/sandbox-exec"),
            "curl",
            &[],
            &ws,
            false,
        )
        .expect("allowed network");
        assert!(
            allowed_cmd.args[1]
                .to_string_lossy()
                .contains("(allow network-outbound)")
        );

        let clamped = sample_spec(
            SandboxMode::RestrictedNetwork,
            NetworkAccess::Allowed,
            ws.clone(),
        );
        let clamped_cmd = build_seatbelt_command(
            &clamped,
            Path::new("/usr/bin/sandbox-exec"),
            "curl",
            &[],
            &ws,
            false,
        )
        .expect("clamped network");
        assert!(
            !clamped_cmd.args[1]
                .to_string_lossy()
                .contains("network-outbound")
        );

        let pty_cmd = build_seatbelt_command(
            &clamped,
            Path::new("/usr/bin/sandbox-exec"),
            "sh",
            &[],
            &ws,
            true,
        )
        .expect("pty seatbelt");
        let pty_profile = pty_cmd.args[1].to_string_lossy();
        assert!(pty_profile.contains("file-ioctl"));
        assert!(pty_profile.contains("/dev/tty"));
    }
}
