use std::fmt;
use std::fs;
use std::path::PathBuf;

use hameo_tools::CapabilityError;
use hameo_tools::SandboxMode;

use crate::os_sandbox::NetworkAccess;
use crate::os_sandbox::OsSandboxBackend;
use crate::os_sandbox::OsSandboxEnforcement;
use crate::os_sandbox::OsSandboxSpec;
use crate::os_sandbox::effective_network_access;

/// Default maximum bytes read in one `read_file` or `search_files` file scan.
pub const DEFAULT_MAX_READ_BYTES: usize = 256 * 1024;
/// Default maximum image bytes loaded by `view_image` (~3.57 MiB raw -> <5 MiB base64).
pub const DEFAULT_MAX_IMAGE_BYTES: usize = 3_750_000;
/// Default maximum UTF-8 bytes returned by a local tool before truncation.
pub const DEFAULT_MAX_TOOL_OUTPUT_BYTES: usize = 32 * 1024;
/// Default subprocess timeout when `timeout_ms` is omitted.
pub const DEFAULT_COMMAND_TIMEOUT_MS: u64 = 30_000;
/// Default hard ceiling on caller-requested subprocess timeout.
pub const DEFAULT_MAX_COMMAND_TIMEOUT_MS: u64 = 120_000;
/// Default maximum concurrent managed background/PTY processes retained per manager.
pub const DEFAULT_MAX_MANAGED_PROCESSES: usize = 8;
/// Default bounded ring-buffer size per stream for managed background/PTY processes.
pub const DEFAULT_PROCESS_OUTPUT_BUFFER_BYTES: usize = 256 * 1024;
/// Default maximum lifetime for a managed background/PTY process (30 minutes).
pub const DEFAULT_MAX_PROCESS_LIFETIME_MS: u64 = 30 * 60 * 1000;

/// Redacted storage for secret strings used in output scrubbing and child env filtering.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RedactedSecrets(Vec<String>);

impl RedactedSecrets {
    /// Creates an empty redacted secrets collection.
    #[must_use]
    pub const fn empty() -> Self {
        Self(Vec::new())
    }

    /// Wraps non-empty secret strings for scrubbing while hiding values in `Debug`.
    #[must_use]
    pub fn from_raw(raw: impl IntoIterator<Item = String>) -> Self {
        let filtered = raw.into_iter().filter(|s| !s.is_empty()).collect();
        Self(filtered)
    }

    /// Returns the non-empty secret slices.
    #[must_use]
    pub fn as_slices(&self) -> &[String] {
        &self.0
    }
}

impl fmt::Debug for RedactedSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactedSecrets")
            .field("count", &self.0.len())
            .finish()
    }
}

/// Unvalidated local host environment configuration proposal.
#[derive(Clone)]
pub struct LocalEnvRequest {
    pub workspace_root: PathBuf,
    pub sandbox_mode: SandboxMode,
    pub max_read_bytes: Option<usize>,
    pub max_image_bytes: Option<usize>,
    pub max_tool_output_bytes: Option<usize>,
    pub default_command_timeout_ms: Option<u64>,
    pub max_command_timeout_ms: Option<u64>,
    pub enable_run_command: bool,
    pub enable_view_image: bool,
    pub enable_background_processes: bool,
    pub max_managed_processes: Option<usize>,
    pub process_output_buffer_bytes: Option<usize>,
    pub max_process_lifetime_ms: Option<u64>,
    pub redacted_secrets: Vec<String>,
    pub spill_dir: Option<PathBuf>,
    pub os_sandbox: OsSandboxEnforcement,
    pub network_access: NetworkAccess,
    pub extra_writable_roots: Vec<PathBuf>,
    pub os_sandbox_backend_override: Option<OsSandboxBackend>,
}

impl fmt::Debug for LocalEnvRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalEnvRequest")
            .field("workspace_root", &self.workspace_root)
            .field("sandbox_mode", &self.sandbox_mode)
            .field("max_read_bytes", &self.max_read_bytes)
            .field("max_image_bytes", &self.max_image_bytes)
            .field("max_tool_output_bytes", &self.max_tool_output_bytes)
            .field(
                "default_command_timeout_ms",
                &self.default_command_timeout_ms,
            )
            .field("max_command_timeout_ms", &self.max_command_timeout_ms)
            .field("enable_run_command", &self.enable_run_command)
            .field("enable_view_image", &self.enable_view_image)
            .field(
                "enable_background_processes",
                &self.enable_background_processes,
            )
            .field("max_managed_processes", &self.max_managed_processes)
            .field(
                "process_output_buffer_bytes",
                &self.process_output_buffer_bytes,
            )
            .field("max_process_lifetime_ms", &self.max_process_lifetime_ms)
            .field("redacted_secrets_count", &self.redacted_secrets.len())
            .field("spill_dir", &self.spill_dir)
            .field("os_sandbox", &self.os_sandbox)
            .field("network_access", &self.network_access)
            .field("extra_writable_roots", &self.extra_writable_roots)
            .field(
                "os_sandbox_backend_override",
                &self.os_sandbox_backend_override,
            )
            .finish()
    }
}

/// Explicitly validated and materialized local host environment specification.
#[derive(Clone, Debug)]
pub struct LocalEnvSpec {
    pub workspace_root: PathBuf,
    pub sandbox_mode: SandboxMode,
    pub max_read_bytes: usize,
    pub max_image_bytes: usize,
    pub max_tool_output_bytes: usize,
    pub default_command_timeout_ms: u64,
    pub max_command_timeout_ms: u64,
    pub enable_run_command: bool,
    pub enable_view_image: bool,
    pub enable_background_processes: bool,
    pub max_managed_processes: usize,
    pub process_output_buffer_bytes: usize,
    pub max_process_lifetime_ms: u64,
    pub redacted_secrets: RedactedSecrets,
    pub spill_dir: Option<PathBuf>,
    pub os_sandbox: OsSandboxEnforcement,
    pub network_access: NetworkAccess,
    pub extra_writable_roots: Vec<PathBuf>,
    pub resolved_os_sandbox: Option<OsSandboxSpec>,
}

impl LocalEnvRequest {
    /// Creates a default workspace-write request anchored at `workspace_root`.
    #[must_use]
    pub fn for_workspace(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            sandbox_mode: SandboxMode::WorkspaceWrite,
            max_read_bytes: None,
            max_image_bytes: None,
            max_tool_output_bytes: None,
            default_command_timeout_ms: None,
            max_command_timeout_ms: None,
            enable_run_command: true,
            enable_view_image: true,
            enable_background_processes: false,
            max_managed_processes: None,
            process_output_buffer_bytes: None,
            max_process_lifetime_ms: None,
            redacted_secrets: Vec::new(),
            spill_dir: None,
            os_sandbox: OsSandboxEnforcement::Disabled,
            network_access: NetworkAccess::Denied,
            extra_writable_roots: Vec::new(),
            os_sandbox_backend_override: None,
        }
    }

    /// Configures an explicit directory where oversized redacted tool outputs are spilled.
    #[must_use]
    pub fn with_spill_dir(mut self, spill_dir: impl Into<PathBuf>) -> Self {
        self.spill_dir = Some(spill_dir.into());
        self
    }

    /// Enables or disables kernel OS-level sandboxing for subprocess execution.
    #[must_use]
    pub const fn with_os_sandbox(mut self, os_sandbox: OsSandboxEnforcement) -> Self {
        self.os_sandbox = os_sandbox;
        self
    }

    /// Requests network socket availability inside OS-sandboxed subprocesses.
    #[must_use]
    pub const fn with_network_access(mut self, network_access: NetworkAccess) -> Self {
        self.network_access = network_access;
        self
    }

    /// Adds an extra writable directory root permitted when OS sandboxing is active.
    #[must_use]
    pub fn with_extra_writable_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.extra_writable_roots.push(root.into());
        self
    }

    /// Installs an explicit OS sandbox backend (primarily for controlled testing or custom launchers).
    #[must_use]
    pub fn with_os_sandbox_backend(mut self, backend: OsSandboxBackend) -> Self {
        self.os_sandbox_backend_override = Some(backend);
        self
    }

    /// Enables or disables managed background and interactive PTY process session tools.
    #[must_use]
    pub const fn with_background_processes(mut self, enabled: bool) -> Self {
        self.enable_background_processes = enabled;
        self
    }

    /// Validates paths and bounds, producing a canonical [`LocalEnvSpec`].
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if `workspace_root` does not exist / is not a directory
    /// or numeric limits are zero / inconsistent.
    pub fn resolve(self) -> Result<LocalEnvSpec, CapabilityError> {
        let workspace_root = fs::canonicalize(&self.workspace_root).map_err(|err| {
            CapabilityError::InvalidPath(format!(
                "cannot canonicalize workspace root `{}`: {err}",
                self.workspace_root.display()
            ))
        })?;
        if !workspace_root.is_dir() {
            return Err(CapabilityError::InvalidPath(format!(
                "workspace root `{}` is not a directory",
                workspace_root.display()
            )));
        }

        let max_read_bytes = self.max_read_bytes.unwrap_or(DEFAULT_MAX_READ_BYTES);
        if max_read_bytes == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "max_read_bytes must be greater than zero".to_owned(),
            ));
        }

        let max_image_bytes = self.max_image_bytes.unwrap_or(DEFAULT_MAX_IMAGE_BYTES);
        if max_image_bytes == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "max_image_bytes must be greater than zero".to_owned(),
            ));
        }

        let max_tool_output_bytes = self
            .max_tool_output_bytes
            .unwrap_or(DEFAULT_MAX_TOOL_OUTPUT_BYTES);
        if max_tool_output_bytes == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "max_tool_output_bytes must be greater than zero".to_owned(),
            ));
        }

        let default_command_timeout_ms = self
            .default_command_timeout_ms
            .unwrap_or(DEFAULT_COMMAND_TIMEOUT_MS);
        if default_command_timeout_ms == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "default_command_timeout_ms must be greater than zero".to_owned(),
            ));
        }

        let max_command_timeout_ms = self
            .max_command_timeout_ms
            .unwrap_or(DEFAULT_MAX_COMMAND_TIMEOUT_MS.max(default_command_timeout_ms));
        if max_command_timeout_ms < default_command_timeout_ms {
            return Err(CapabilityError::ExecutionFailed(format!(
                "max_command_timeout_ms ({max_command_timeout_ms}) must be >= default_command_timeout_ms ({default_command_timeout_ms})"
            )));
        }

        let max_managed_processes = self
            .max_managed_processes
            .unwrap_or(DEFAULT_MAX_MANAGED_PROCESSES);
        if max_managed_processes == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "max_managed_processes must be greater than zero".to_owned(),
            ));
        }

        let process_output_buffer_bytes = self
            .process_output_buffer_bytes
            .unwrap_or(DEFAULT_PROCESS_OUTPUT_BUFFER_BYTES);
        if process_output_buffer_bytes == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "process_output_buffer_bytes must be greater than zero".to_owned(),
            ));
        }

        let max_process_lifetime_ms = self
            .max_process_lifetime_ms
            .unwrap_or(DEFAULT_MAX_PROCESS_LIFETIME_MS);
        if max_process_lifetime_ms == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "max_process_lifetime_ms must be greater than zero".to_owned(),
            ));
        }

        let spill_dir = match self.spill_dir {
            Some(raw) => {
                let spiller = crate::spill::LocalArtifactSpiller::new(raw)?;
                Some(spiller.spill_dir().to_path_buf())
            }
            None => None,
        };

        let mut extra_writable_roots = Vec::with_capacity(self.extra_writable_roots.len());
        for raw_extra in self.extra_writable_roots {
            let canonical_extra = fs::canonicalize(&raw_extra).map_err(|err| {
                CapabilityError::InvalidPath(format!(
                    "cannot canonicalize extra writable root `{}`: {err}",
                    raw_extra.display()
                ))
            })?;
            if !canonical_extra.is_dir() {
                return Err(CapabilityError::InvalidPath(format!(
                    "extra writable root `{}` is not a directory",
                    canonical_extra.display()
                )));
            }
            extra_writable_roots.push(canonical_extra);
        }

        let network_access = effective_network_access(self.sandbox_mode, self.network_access);
        let resolved_os_sandbox = if self.os_sandbox == OsSandboxEnforcement::Enforced
            && self.sandbox_mode != SandboxMode::Unrestricted
        {
            let backend = match self.os_sandbox_backend_override {
                Some(explicit) => explicit,
                None => OsSandboxBackend::detect_host()?,
            };
            let writable_roots = if self.sandbox_mode == SandboxMode::ReadOnly {
                Vec::new()
            } else {
                std::iter::once(workspace_root.clone())
                    .chain(extra_writable_roots.iter().cloned())
                    .collect()
            };
            let protected_subpaths = vec![
                workspace_root.join(".git/hooks"),
                workspace_root.join(".git/config"),
            ];
            Some(OsSandboxSpec::new(
                backend,
                self.sandbox_mode,
                network_access,
                workspace_root.clone(),
                writable_roots,
                protected_subpaths,
            )?)
        } else {
            None
        };

        Ok(LocalEnvSpec {
            workspace_root,
            sandbox_mode: self.sandbox_mode,
            max_read_bytes,
            max_image_bytes,
            max_tool_output_bytes,
            default_command_timeout_ms,
            max_command_timeout_ms,
            enable_run_command: self.enable_run_command,
            enable_view_image: self.enable_view_image,
            enable_background_processes: self.enable_background_processes,
            max_managed_processes,
            process_output_buffer_bytes,
            max_process_lifetime_ms,
            redacted_secrets: RedactedSecrets::from_raw(self.redacted_secrets),
            spill_dir,
            os_sandbox: self.os_sandbox,
            network_access,
            extra_writable_roots,
            resolved_os_sandbox,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::LocalEnvRequest;

    #[test]
    fn resolves_workspace_and_redacts_secrets_in_debug() {
        let root = std::env::temp_dir().join(format!(
            "hameo-env-cfg-{}",
            hameo_protocol::SessionId::generate()
        ));
        std::fs::create_dir_all(&root).expect("create root");

        let mut req = LocalEnvRequest::for_workspace(&root);
        req.redacted_secrets = vec!["sk-super-secret-token".to_owned(), String::new()];
        let req_dbg = format!("{req:?}");
        assert!(!req_dbg.contains("sk-super-secret-token"));

        let spec = req.resolve().expect("resolve local env");
        let spec_dbg = format!("{spec:?}");
        assert!(!spec_dbg.contains("sk-super-secret-token"));
        assert_eq!(spec.redacted_secrets.as_slices(), ["sk-super-secret-token"]);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn os_sandbox_resolution_validates_backends_clamps_network_and_canonicalizes_roots() {
        use hameo_tools::CapabilityError;
        use hameo_tools::SandboxMode;

        use crate::os_sandbox::NetworkAccess;
        use crate::os_sandbox::OsSandboxBackend;
        use crate::os_sandbox::OsSandboxEnforcement;

        let base = std::env::temp_dir().join(format!(
            "hameo-env-ossb-{}",
            hameo_protocol::SessionId::generate()
        ));
        let ws = base.join("ws");
        let extra = base.join("extra");
        let shim = base.join("fake-launcher");
        std::fs::create_dir_all(&ws).expect("create ws");
        std::fs::create_dir_all(&extra).expect("create extra");
        std::fs::write(&shim, "#!/bin/sh\nexit 0\n").expect("write shim");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o755))
                .expect("chmod shim");
        }

        // Enforced with nonexistent launcher fails closed at resolve().
        let missing_err = LocalEnvRequest::for_workspace(&ws)
            .with_os_sandbox(OsSandboxEnforcement::Enforced)
            .with_os_sandbox_backend(OsSandboxBackend::LinuxBubblewrap {
                executable: Some(base.join("does-not-exist")),
            })
            .resolve()
            .expect_err("missing backend fails closed");
        assert!(matches!(missing_err, CapabilityError::PermissionDenied(_)));

        // RestrictedNetwork monotonically clamps Allowed -> Denied; extra_writable_roots canonicalized.
        let mut req = LocalEnvRequest::for_workspace(&ws)
            .with_os_sandbox(OsSandboxEnforcement::Enforced)
            .with_network_access(NetworkAccess::Allowed)
            .with_extra_writable_root(&extra)
            .with_os_sandbox_backend(OsSandboxBackend::LinuxBubblewrap {
                executable: Some(shim.clone()),
            });
        req.sandbox_mode = SandboxMode::RestrictedNetwork;
        let spec = req.resolve().expect("resolve restricted network");
        assert_eq!(spec.network_access, NetworkAccess::Denied);
        let os_spec = spec.resolved_os_sandbox.expect("resolved os sandbox");
        assert_eq!(os_spec.network_access, NetworkAccess::Denied);
        assert_eq!(os_spec.writable_roots.len(), 2);
        assert_eq!(
            os_spec.protected_read_only_subpaths,
            vec![
                spec.workspace_root.join(".git/hooks"),
                spec.workspace_root.join(".git/config"),
            ]
        );

        // ReadOnly empties writable_roots even with extra_writable_root provided.
        let mut ro_req = LocalEnvRequest::for_workspace(&ws)
            .with_os_sandbox(OsSandboxEnforcement::Enforced)
            .with_network_access(NetworkAccess::Allowed)
            .with_extra_writable_root(&extra)
            .with_os_sandbox_backend(OsSandboxBackend::MacOsSeatbelt {
                executable: Some(shim),
            });
        ro_req.sandbox_mode = SandboxMode::ReadOnly;
        let ro_spec = ro_req.resolve().expect("resolve ro");
        let ro_os = ro_spec.resolved_os_sandbox.expect("resolved ro os");
        assert_eq!(ro_os.network_access, NetworkAccess::Denied);
        assert!(ro_os.writable_roots.is_empty());

        let _ = std::fs::remove_dir_all(&base);
    }
}
