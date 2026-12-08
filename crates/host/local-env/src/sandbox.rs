use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use hameo_tools::CapabilityError;
use hameo_tools::SandboxMode;
use hameo_tools::SandboxPolicy;

/// Local sandbox policy enforcing workspace-relative path restrictions.
#[derive(Clone, Debug)]
pub struct LocalSandboxPolicy {
    mode: SandboxMode,
    workspace_root: PathBuf,
}

impl LocalSandboxPolicy {
    /// Creates a new sandbox policy anchored at `workspace_root`.
    #[must_use]
    pub fn new(mode: SandboxMode, workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            mode,
            workspace_root: workspace_root.into(),
        }
    }

    /// Returns the configured workspace root.
    #[must_use]
    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }
}

impl SandboxPolicy for LocalSandboxPolicy {
    fn mode(&self) -> SandboxMode {
        self.mode
    }

    fn permits_path(&self, path: &str, write: bool) -> Result<(), CapabilityError> {
        if write && self.mode == SandboxMode::ReadOnly {
            return Err(CapabilityError::PermissionDenied(
                "sandbox is configured read-only".to_owned(),
            ));
        }
        if self.mode == SandboxMode::Unrestricted {
            return Ok(());
        }
        let rel = Path::new(path);
        for component in rel.components() {
            if matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) {
                return Err(CapabilityError::PermissionDenied(format!(
                    "sandbox prohibits non-workspace path `{path}`"
                )));
            }
        }
        Ok(())
    }
}
