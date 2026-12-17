use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::io::Read;
use std::path::Path;
use std::path::PathBuf;

use hameo_context::ContextError;
use hameo_context::InstructionLoadContext;
use hameo_context::InstructionProvider;
use hameo_context::InstructionSourceKind;
use hameo_context::LoadedInstruction;
use hameo_protocol::ApprovalMode;
use hameo_tools::CapabilityError;
use hameo_tools::SandboxMode;
use hameo_tools::sha256_digest;

use crate::config::DEFAULT_MAX_READ_BYTES;
use crate::config::LocalEnvSpec;
use crate::config::RedactedSecrets;

/// Unvalidated local instruction discovery and environment-block configuration.
#[derive(Clone)]
pub struct LocalInstructionRequest {
    pub workspace_root: PathBuf,
    pub system_prompt: Option<String>,
    pub instruction_search_root: Option<PathBuf>,
    pub include_environment: bool,
    pub sandbox_mode: SandboxMode,
    pub os_sandbox_enforced: bool,
    pub redacted_secrets: RedactedSecrets,
    pub max_file_bytes: Option<usize>,
}

impl fmt::Debug for LocalInstructionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let masked_prompt = self
            .system_prompt
            .as_deref()
            .map(|raw| mask_secrets_copy(raw, &self.redacted_secrets));
        f.debug_struct("LocalInstructionRequest")
            .field("workspace_root", &self.workspace_root)
            .field("system_prompt", &masked_prompt)
            .field("instruction_search_root", &self.instruction_search_root)
            .field("include_environment", &self.include_environment)
            .field("sandbox_mode", &self.sandbox_mode)
            .field("os_sandbox_enforced", &self.os_sandbox_enforced)
            .field("redacted_secrets", &self.redacted_secrets)
            .field("max_file_bytes", &self.max_file_bytes)
            .finish()
    }
}

impl LocalInstructionRequest {
    /// Creates a default local instruction request rooted at `workspace_root`.
    #[must_use]
    pub fn for_workspace(workspace_root: impl Into<PathBuf>) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            system_prompt: None,
            instruction_search_root: None,
            include_environment: true,
            sandbox_mode: SandboxMode::WorkspaceWrite,
            os_sandbox_enforced: false,
            redacted_secrets: RedactedSecrets::empty(),
            max_file_bytes: None,
        }
    }

    /// Derives an instruction configuration request from an already resolved [`LocalEnvSpec`].
    #[must_use]
    pub fn from_local_env(spec: &LocalEnvSpec) -> Self {
        Self {
            workspace_root: spec.workspace_root.clone(),
            system_prompt: None,
            instruction_search_root: None,
            include_environment: true,
            sandbox_mode: spec.sandbox_mode,
            os_sandbox_enforced: spec.resolved_os_sandbox.is_some(),
            redacted_secrets: spec.redacted_secrets.clone(),
            max_file_bytes: Some(spec.max_read_bytes),
        }
    }

    /// Configures an explicit system prompt string.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.system_prompt = Some(prompt.into());
        self
    }

    /// Overrides the ancestor directory stop boundary when searching for `AGENTS.md`.
    #[must_use]
    pub fn with_instruction_search_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.instruction_search_root = Some(root.into());
        self
    }

    /// Controls whether the deterministic environment context block is emitted.
    #[must_use]
    pub const fn with_include_environment(mut self, include: bool) -> Self {
        self.include_environment = include;
        self
    }

    /// Installs secret values scrubbed from loaded instruction blocks.
    #[must_use]
    pub fn with_redacted_secrets(mut self, secrets: RedactedSecrets) -> Self {
        self.redacted_secrets = secrets;
        self
    }

    /// Overrides the maximum UTF-8 byte length permitted per discovered `AGENTS.md` file.
    #[must_use]
    pub const fn with_max_file_bytes(mut self, max_bytes: usize) -> Self {
        self.max_file_bytes = Some(max_bytes);
        self
    }

    /// Canonicalizes roots and validates numeric bounds into a [`LocalInstructionSpec`].
    ///
    /// # Errors
    /// Returns [`CapabilityError`] when `workspace_root` or `instruction_search_root` is
    /// invalid, `instruction_search_root` is not an ancestor of `workspace_root`, or
    /// `max_file_bytes` is zero.
    pub fn resolve(self) -> Result<LocalInstructionSpec, CapabilityError> {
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

        let instruction_search_root = match self.instruction_search_root {
            Some(raw_root) => {
                let canonical = fs::canonicalize(&raw_root).map_err(|err| {
                    CapabilityError::InvalidPath(format!(
                        "cannot canonicalize instruction_search_root `{}`: {err}",
                        raw_root.display()
                    ))
                })?;
                if !canonical.is_dir() {
                    return Err(CapabilityError::InvalidPath(format!(
                        "instruction_search_root `{}` is not a directory",
                        canonical.display()
                    )));
                }
                if !workspace_root.starts_with(&canonical) {
                    return Err(CapabilityError::InvalidPath(format!(
                        "instruction_search_root `{}` must be an ancestor of workspace `{}`",
                        canonical.display(),
                        workspace_root.display()
                    )));
                }
                Some(canonical)
            }
            None => None,
        };

        let max_file_bytes = self.max_file_bytes.unwrap_or(DEFAULT_MAX_READ_BYTES);
        if max_file_bytes == 0 {
            return Err(CapabilityError::ExecutionFailed(
                "max_file_bytes must be greater than zero".to_owned(),
            ));
        }

        Ok(LocalInstructionSpec {
            workspace_root,
            system_prompt: self.system_prompt,
            instruction_search_root,
            include_environment: self.include_environment,
            sandbox_mode: self.sandbox_mode,
            os_sandbox_enforced: self.os_sandbox_enforced,
            redacted_secrets: self.redacted_secrets,
            max_file_bytes,
        })
    }
}

/// Validated specification driving [`LocalInstructionProvider`].
#[derive(Clone)]
pub struct LocalInstructionSpec {
    pub workspace_root: PathBuf,
    pub system_prompt: Option<String>,
    pub instruction_search_root: Option<PathBuf>,
    pub include_environment: bool,
    pub sandbox_mode: SandboxMode,
    pub os_sandbox_enforced: bool,
    pub redacted_secrets: RedactedSecrets,
    pub max_file_bytes: usize,
}

impl fmt::Debug for LocalInstructionSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let masked_prompt = self
            .system_prompt
            .as_deref()
            .map(|raw| mask_secrets_copy(raw, &self.redacted_secrets));
        f.debug_struct("LocalInstructionSpec")
            .field("workspace_root", &self.workspace_root)
            .field("system_prompt", &masked_prompt)
            .field("instruction_search_root", &self.instruction_search_root)
            .field("include_environment", &self.include_environment)
            .field("sandbox_mode", &self.sandbox_mode)
            .field("os_sandbox_enforced", &self.os_sandbox_enforced)
            .field("redacted_secrets", &self.redacted_secrets)
            .field("max_file_bytes", &self.max_file_bytes)
            .finish()
    }
}

/// Host [`InstructionProvider`] discovering `AGENTS.md` files up to `.git` root and
/// emitting deterministic, secret-redacted system, project, and environment blocks.
#[derive(Clone, Debug)]
pub struct LocalInstructionProvider {
    spec: LocalInstructionSpec,
}

impl LocalInstructionProvider {
    /// Constructs a local instruction provider from a validated [`LocalInstructionSpec`].
    #[must_use]
    pub const fn new(spec: LocalInstructionSpec) -> Self {
        Self { spec }
    }

    /// Returns the resolved specification.
    #[must_use]
    pub const fn spec(&self) -> &LocalInstructionSpec {
        &self.spec
    }

    fn resolve_search_stop_root(&self) -> PathBuf {
        match &self.spec.instruction_search_root {
            Some(explicit) => explicit.clone(),
            None => self
                .spec
                .workspace_root
                .ancestors()
                .find(|dir| dir.join(".git").exists())
                .map_or_else(|| self.spec.workspace_root.clone(), Path::to_path_buf),
        }
    }

    fn collect_search_dirs_far_to_near(&self) -> Vec<PathBuf> {
        let stop_root = self.resolve_search_stop_root();
        let mut dirs = Vec::new();
        for dir in self.spec.workspace_root.ancestors() {
            dirs.push(dir.to_path_buf());
            if dir == stop_root.as_path() {
                break;
            }
        }
        dirs.reverse();
        dirs
    }
}

impl InstructionProvider for LocalInstructionProvider {
    fn load_instructions(
        &self,
        ctx: &InstructionLoadContext<'_>,
    ) -> Result<Vec<LoadedInstruction>, ContextError> {
        let mut out = Vec::new();
        let mut next_order: u32 = 0;

        if let Some(raw_prompt) = &self.spec.system_prompt {
            let mut text = raw_prompt.clone();
            let redacted = scrub_secrets(&mut text, &self.spec.redacted_secrets);
            if !text.trim().is_empty() {
                let digest = sha256_digest(text.as_bytes());
                out.push(LoadedInstruction {
                    source_kind: InstructionSourceKind::SystemPrompt,
                    source_locator: "config:system_prompt".to_owned(),
                    digest,
                    content: text,
                    order_index: next_order,
                    redacted,
                });
                next_order = next_order.saturating_add(1);
            }
        }

        let max_bytes_u64 = u64::try_from(self.spec.max_file_bytes).unwrap_or(u64::MAX);
        let stop_root = self.resolve_search_stop_root();
        let stop_root = fs::canonicalize(&stop_root).unwrap_or(stop_root);
        for dir in self.collect_search_dirs_far_to_near() {
            let candidate = dir.join("AGENTS.md");
            let resolved = match fs::canonicalize(&candidate) {
                Ok(path) => path,
                Err(err) if err.kind() == ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(ContextError::CurationFailed(format!(
                        "failed to resolve instruction file `{}`: {err}",
                        candidate.display()
                    )));
                }
            };
            // Instruction files are read without approval or the file-tool sandbox, so a
            // symlink must not pull a file from outside the search root into model context.
            if !resolved.starts_with(&stop_root) {
                continue;
            }
            let meta = fs::metadata(&resolved).map_err(|err| {
                ContextError::CurationFailed(format!(
                    "failed to stat instruction file `{}`: {err}",
                    candidate.display()
                ))
            })?;
            if !meta.is_file() {
                continue;
            }

            let mut bytes = Vec::new();
            fs::File::open(&resolved)
                .and_then(|file| file.take(max_bytes_u64).read_to_end(&mut bytes))
                .map_err(|err| {
                    ContextError::CurationFailed(format!(
                        "failed to read instruction file `{}`: {err}",
                        candidate.display()
                    ))
                })?;
            // An oversized or non-UTF-8 file degrades to a marked, lossy prefix instead of
            // failing every turn in the workspace.
            let mut content = String::from_utf8_lossy(&bytes).into_owned();
            if meta.len() > max_bytes_u64 {
                content.push_str(&format!(
                    "\n[truncated: instruction file exceeds {} bytes]",
                    self.spec.max_file_bytes
                ));
            }
            let redacted = scrub_secrets(&mut content, &self.spec.redacted_secrets);
            if !content.trim().is_empty() {
                let digest = sha256_digest(content.as_bytes());
                out.push(LoadedInstruction {
                    source_kind: InstructionSourceKind::ProjectFile,
                    source_locator: candidate.to_string_lossy().into_owned(),
                    digest,
                    content,
                    order_index: next_order,
                    redacted,
                });
                next_order = next_order.saturating_add(1);
            }
        }

        if self.spec.include_environment {
            let mut env_block = format!(
                "Runtime environment:\n\
                 - working_directory: {}\n\
                 - os: {} ({})\n\
                 - date_utc: {}\n\
                 - sandbox_mode: {}\n\
                 - os_sandbox: {}\n\
                 - approval_mode: {}",
                self.spec.workspace_root.display(),
                std::env::consts::OS,
                std::env::consts::ARCH,
                format_utc_date(ctx.now_ms),
                sandbox_mode_label(self.spec.sandbox_mode),
                if self.spec.os_sandbox_enforced {
                    "enforced"
                } else {
                    "disabled"
                },
                approval_mode_label(ctx.approval_mode),
            );
            let redacted = scrub_secrets(&mut env_block, &self.spec.redacted_secrets);
            let digest = sha256_digest(env_block.as_bytes());
            out.push(LoadedInstruction {
                source_kind: InstructionSourceKind::Environment,
                source_locator: "runtime:environment".to_owned(),
                digest,
                content: env_block,
                order_index: next_order,
                redacted,
            });
        }

        Ok(out)
    }
}

fn mask_secrets_copy(raw: &str, secrets: &RedactedSecrets) -> String {
    let mut copy = raw.to_owned();
    let _ = scrub_secrets(&mut copy, secrets);
    copy
}

fn scrub_secrets(text: &mut String, secrets: &RedactedSecrets) -> bool {
    let mut changed = false;
    for secret in secrets.as_slices() {
        if !secret.is_empty() && text.contains(secret.as_str()) {
            *text = text.replace(secret.as_str(), "[REDACTED]");
            changed = true;
        }
    }
    changed
}

const fn sandbox_mode_label(mode: SandboxMode) -> &'static str {
    match mode {
        SandboxMode::ReadOnly => "read_only",
        SandboxMode::WorkspaceWrite => "workspace_write",
        SandboxMode::RestrictedNetwork => "restricted_network",
        SandboxMode::Unrestricted => "unrestricted",
    }
}

const fn approval_mode_label(mode: ApprovalMode) -> &'static str {
    match mode {
        ApprovalMode::ReadOnly => "read_only",
        ApprovalMode::Ask => "ask",
        ApprovalMode::AutoEdit => "auto_edit",
        ApprovalMode::FullAuto => "full_auto",
    }
}

fn format_utc_date(now_ms: u64) -> String {
    let secs = i64::try_from(now_ms / 1_000).unwrap_or(i64::MAX);
    let days = secs.div_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}")
}

fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (
        year,
        u32::try_from(m).unwrap_or(1),
        u32::try_from(d).unwrap_or(1),
    )
}

#[cfg(test)]
mod tests {
    use std::fs;

    use hameo_context::InstructionLoadContext;
    use hameo_context::InstructionProvider;
    use hameo_context::InstructionSourceKind;
    use hameo_protocol::ApprovalMode;
    use hameo_protocol::SessionId;
    use hameo_protocol::TurnId;
    use hameo_tools::CapabilityError;
    use hameo_tools::SandboxMode;
    use hameo_tools::sha256_digest;

    use super::LocalInstructionProvider;
    use super::LocalInstructionRequest;
    use super::format_utc_date;
    use crate::config::RedactedSecrets;

    fn test_temp_dir(label: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("hameo-instr-{label}-{}", SessionId::generate()));
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn formats_utc_dates_deterministically() {
        assert_eq!(format_utc_date(0), "1970-01-01");
        // 2024-02-29T12:00:00Z -> day 19_782
        assert_eq!(
            format_utc_date(19_782 * 86_400 * 1_000 + 43_200_000),
            "2024-02-29"
        );
        // 2026-12-10T00:00:00Z -> day 20_797
        assert_eq!(format_utc_date(20_797 * 86_400 * 1_000), "2026-12-10");
    }

    #[cfg(unix)]
    #[test]
    fn skips_symlinks_leaving_search_root_and_degrades_oversized_or_non_utf8_files() {
        let base = test_temp_dir("symlink-oversize");
        let secret_file = base.join("credentials");
        fs::write(&secret_file, "aws_secret_access_key=LEAK").expect("write secret");
        let repo_root = base.join("repo");
        let sub_dir = repo_root.join("pkg");
        fs::create_dir_all(repo_root.join(".git")).expect("create .git");
        fs::create_dir_all(&sub_dir).expect("create sub dir");
        std::os::unix::fs::symlink(&secret_file, repo_root.join("AGENTS.md"))
            .expect("symlink AGENTS.md outside the repo");
        let mut oversized = "Rule line.\n".repeat(20).into_bytes();
        oversized.extend_from_slice(&[0xff, 0xfe]);
        fs::write(sub_dir.join("AGENTS.md"), &oversized).expect("write oversized AGENTS");

        let mut req = LocalInstructionRequest::for_workspace(&sub_dir).with_max_file_bytes(64);
        req.include_environment = false;
        let provider = LocalInstructionProvider::new(req.resolve().expect("resolve spec"));
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let loaded = provider
            .load_instructions(&InstructionLoadContext {
                session_id: &sid,
                turn_id: &tid,
                approval_mode: ApprovalMode::Ask,
                now_ms: 0,
            })
            .expect("oversized or non-UTF-8 instruction files must not fail the turn");

        assert!(
            loaded.iter().all(|item| !item.content.contains("LEAK")),
            "a symlink leaving the search root must not be read"
        );
        assert_eq!(loaded.len(), 1);
        assert!(loaded[0].source_locator.ends_with("pkg/AGENTS.md"));
        assert!(loaded[0].content.starts_with("Rule line."));
        assert!(
            loaded[0]
                .content
                .contains("[truncated: instruction file exceeds 64 bytes]")
        );

        fs::write(sub_dir.join("AGENTS.md"), [b'o', b'k', 0xff]).expect("write non-UTF-8");
        let loaded = provider
            .load_instructions(&InstructionLoadContext {
                session_id: &sid,
                turn_id: &tid,
                approval_mode: ApprovalMode::Ask,
                now_ms: 0,
            })
            .expect("non-UTF-8 file loads lossily");
        assert!(loaded[0].content.starts_with("ok"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn discovers_agents_md_far_to_near_stopping_at_git_root_and_redacts_secrets() {
        let base = test_temp_dir("git-boundary");
        let outside_agents = base.join("AGENTS.md");
        fs::write(&outside_agents, "OUTSIDE_MUST_NOT_LOAD").expect("write outside");

        let repo_root = base.join("repo");
        let sub_dir = repo_root.join("crates").join("pkg");
        fs::create_dir_all(repo_root.join(".git")).expect("create .git dir");
        fs::create_dir_all(&sub_dir).expect("create sub dir");

        fs::write(
            repo_root.join("AGENTS.md"),
            "Repo root rule with secret sk-secret-123",
        )
        .expect("write root AGENTS");
        fs::write(sub_dir.join("AGENTS.md"), "Package rule").expect("write pkg AGENTS");

        let secrets = RedactedSecrets::from_raw(vec!["sk-secret-123".to_owned()]);
        let req = LocalInstructionRequest::for_workspace(&sub_dir)
            .with_system_prompt("System prompt token=sk-secret-123")
            .with_redacted_secrets(secrets);
        assert!(!format!("{req:?}").contains("sk-secret-123"));

        let spec = req.resolve().expect("resolve spec");
        assert!(!format!("{spec:?}").contains("sk-secret-123"));

        let provider = LocalInstructionProvider::new(spec);
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let ctx = InstructionLoadContext {
            session_id: &sid,
            turn_id: &tid,
            approval_mode: ApprovalMode::AutoEdit,
            now_ms: 20_797 * 86_400 * 1_000,
        };
        let loaded = provider.load_instructions(&ctx).expect("load instructions");

        assert_eq!(loaded.len(), 4);
        assert_eq!(loaded[0].source_kind, InstructionSourceKind::SystemPrompt);
        assert_eq!(loaded[0].order_index, 0);
        assert!(loaded[0].redacted);
        assert!(!loaded[0].content.contains("sk-secret-123"));
        assert!(loaded[0].content.contains("[REDACTED]"));
        assert_eq!(
            loaded[0].digest,
            sha256_digest(loaded[0].content.as_bytes())
        );

        assert_eq!(loaded[1].source_kind, InstructionSourceKind::ProjectFile);
        assert_eq!(loaded[1].order_index, 1);
        assert!(loaded[1].source_locator.ends_with("repo/AGENTS.md"));
        assert!(loaded[1].redacted);
        assert!(!loaded[1].content.contains("sk-secret-123"));
        assert!(loaded[1].content.contains("[REDACTED]"));

        assert_eq!(loaded[2].source_kind, InstructionSourceKind::ProjectFile);
        assert_eq!(loaded[2].order_index, 2);
        assert!(loaded[2].source_locator.ends_with("crates/pkg/AGENTS.md"));
        assert!(!loaded[2].redacted);
        assert_eq!(loaded[2].content, "Package rule");

        assert_eq!(loaded[3].source_kind, InstructionSourceKind::Environment);
        assert_eq!(loaded[3].order_index, 3);
        assert!(loaded[3].content.contains("date_utc: 2026-12-10"));
        assert!(loaded[3].content.contains("approval_mode: auto_edit"));
        assert!(loaded[3].content.contains("sandbox_mode: workspace_write"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn stops_at_workspace_when_no_git_exists_and_honors_explicit_search_root_override() {
        let base = test_temp_dir("no-git");
        let parent_agents = base.join("AGENTS.md");
        fs::write(&parent_agents, "Parent rule").expect("write parent");

        let ws = base.join("workspace");
        fs::create_dir_all(&ws).expect("create ws");
        fs::write(ws.join("AGENTS.md"), "Workspace rule").expect("write ws");

        // Without .git anywhere above, only workspace AGENTS.md is loaded.
        let mut req = LocalInstructionRequest::for_workspace(&ws);
        req.include_environment = false;
        req.sandbox_mode = SandboxMode::ReadOnly;
        let provider = LocalInstructionProvider::new(req.resolve().expect("resolve"));
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let ctx = InstructionLoadContext {
            session_id: &sid,
            turn_id: &tid,
            approval_mode: ApprovalMode::ReadOnly,
            now_ms: 0,
        };
        let without_override = provider.load_instructions(&ctx).expect("load");
        assert_eq!(without_override.len(), 1);
        assert_eq!(without_override[0].content, "Workspace rule");

        // With explicit instruction_search_root = base, parent AGENTS.md is also included.
        let override_req = LocalInstructionRequest::for_workspace(&ws)
            .with_instruction_search_root(&base)
            .with_include_environment(false);
        let override_provider =
            LocalInstructionProvider::new(override_req.resolve().expect("resolve override"));
        let with_override = override_provider
            .load_instructions(&ctx)
            .expect("load override");
        assert_eq!(with_override.len(), 2);
        assert_eq!(with_override[0].content, "Parent rule");
        assert_eq!(with_override[1].content, "Workspace rule");

        // Non-ancestor instruction_search_root is rejected at resolve().
        let unrelated = test_temp_dir("unrelated");
        let err = LocalInstructionRequest::for_workspace(&ws)
            .with_instruction_search_root(&unrelated)
            .resolve()
            .expect_err("non-ancestor rejected");
        assert!(matches!(err, CapabilityError::InvalidPath(_)));

        // .git worktree file is also recognized as repository root stop boundary.
        let wt_repo = base.join("wt-repo");
        let wt_ws = wt_repo.join("nested");
        fs::create_dir_all(&wt_ws).expect("create wt ws");
        fs::write(wt_repo.join(".git"), "gitdir: /tmp/somewhere\n").expect("write .git file");
        fs::write(wt_repo.join("AGENTS.md"), "Worktree root rule").expect("write wt root");
        let wt_provider = LocalInstructionProvider::new(
            LocalInstructionRequest::for_workspace(&wt_ws)
                .with_include_environment(false)
                .resolve()
                .expect("resolve wt"),
        );
        let wt_loaded = wt_provider.load_instructions(&ctx).expect("load wt");
        assert_eq!(wt_loaded.len(), 1);
        assert_eq!(wt_loaded[0].content, "Worktree root rule");

        let _ = fs::remove_dir_all(&base);
        let _ = fs::remove_dir_all(&unrelated);
    }
}
