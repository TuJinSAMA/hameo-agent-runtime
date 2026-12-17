mod fs_tools;
mod image_tool;
mod patch_tool;
mod process_session_tools;
mod process_tool;

use std::sync::Arc;

pub use fs_tools::EditFileTool;
pub use fs_tools::GlobFilesTool;
pub use fs_tools::ListDirTool;
pub use fs_tools::ReadFileTool;
pub use fs_tools::SearchFilesTool;
pub use fs_tools::WriteFileTool;
use hameo_tools::ApprovalGrantStore;
use hameo_tools::ApprovalMode;
use hameo_tools::ApprovalProvider;
use hameo_tools::CapabilityError;
use hameo_tools::ToolCatalog;
use hameo_tools::ToolError;
use hameo_tools::ToolPipeline;
use hameo_tools::ToolRegistrationOptions;
use hameo_tools::ToolRegistry;
pub use image_tool::ViewImageTool;
pub use patch_tool::ApplyPatchTool;
pub use process_session_tools::ListProcessesTool;
pub use process_session_tools::ReadProcessOutputTool;
pub use process_session_tools::StartProcessTool;
pub use process_session_tools::StopProcessTool;
pub use process_session_tools::WriteProcessInputTool;
pub use process_tool::RunCommandTool;

use crate::config::LocalEnvSpec;
use crate::fs::LocalFileSystem;
use crate::os_sandbox::SandboxedProcessExecutor;
use crate::policy::OutputSpillPostHook;
use crate::policy::SandboxMonotonicGuard;
use crate::policy::SecretRedactionPostHook;
use crate::process::AsyncProcessExecutor;
use crate::process::LocalProcessRunner;
use crate::process_session::LocalProcessSessionManager;
use crate::sandbox::LocalSandboxPolicy;
use crate::spill::LocalArtifactSpiller;

/// Builds a [`ToolRegistry`] containing the built-in local workspace tools configured by `spec`.
///
/// # Errors
/// Returns [`CapabilityError`] if initializing [`LocalFileSystem`] fails, or [`ToolError`]
/// on duplicate registration.
pub fn build_local_tool_registry(spec: &LocalEnvSpec) -> Result<ToolRegistry, LocalToolBuildError> {
    let executor: Arc<dyn AsyncProcessExecutor> = match &spec.resolved_os_sandbox {
        Some(os_spec) => Arc::new(SandboxedProcessExecutor::new(
            os_spec.clone(),
            spec.redacted_secrets.clone(),
        )),
        None => Arc::new(LocalProcessRunner::with_workspace(
            spec.workspace_root.clone(),
            spec.redacted_secrets.clone(),
        )),
    };
    build_local_tool_registry_with_executor(spec, executor)
}

/// Builds a [`ToolRegistry`] using a custom [`AsyncProcessExecutor`] backend (such as an OS sandbox).
///
/// # Errors
/// Returns [`LocalToolBuildError`] if filesystem initialization or tool registration fails.
pub fn build_local_tool_registry_with_executor(
    spec: &LocalEnvSpec,
    executor: Arc<dyn AsyncProcessExecutor>,
) -> Result<ToolRegistry, LocalToolBuildError> {
    let mut registry = build_core_workspace_registry(spec, executor)?;
    if spec.enable_run_command && spec.enable_background_processes {
        let manager = Arc::new(build_process_session_manager(spec));
        register_managed_process_tools(&mut registry, spec, manager)?;
    }
    Ok(registry)
}

/// Builds a namespace-aware [`ToolCatalog`] containing the core local workspace tools as
/// [`hameo_tools::ToolExposure::AlwaysLoaded`] (`namespace = "workspace"`) and, when enabled,
/// the managed background/PTY process tools as [`hameo_tools::ToolExposure::Deferred`]
/// (`namespace = "process"`).
///
/// # Errors
/// Returns [`LocalToolBuildError`] if filesystem initialization or tool registration fails.
pub fn build_local_tool_catalog(spec: &LocalEnvSpec) -> Result<ToolCatalog, LocalToolBuildError> {
    let executor: Arc<dyn AsyncProcessExecutor> = match &spec.resolved_os_sandbox {
        Some(os_spec) => Arc::new(SandboxedProcessExecutor::new(
            os_spec.clone(),
            spec.redacted_secrets.clone(),
        )),
        None => Arc::new(LocalProcessRunner::with_workspace(
            spec.workspace_root.clone(),
            spec.redacted_secrets.clone(),
        )),
    };
    let core_registry = build_core_workspace_registry(spec, executor)?;

    let mut catalog = ToolCatalog::new();
    catalog.register_registry(
        core_registry,
        &ToolRegistrationOptions::always_loaded().with_namespace("workspace"),
    )?;

    if spec.enable_run_command && spec.enable_background_processes {
        let manager = Arc::new(build_process_session_manager(spec));
        let mut proc_registry = ToolRegistry::new();
        register_managed_process_tools(&mut proc_registry, spec, manager)?;
        catalog.register_registry(
            proc_registry,
            &ToolRegistrationOptions::deferred()
                .with_namespace("process")
                .with_tags(["background", "pty", "terminal", "process"]),
        )?;
    }

    Ok(catalog)
}

/// Registers the five managed background/PTY process tools onto `registry` backed by `manager`.
///
/// # Errors
/// Returns [`LocalToolBuildError`] if any tool name collides with an existing registration.
pub fn register_managed_process_tools(
    registry: &mut ToolRegistry,
    spec: &LocalEnvSpec,
    manager: Arc<LocalProcessSessionManager>,
) -> Result<(), LocalToolBuildError> {
    let policy = Arc::new(LocalSandboxPolicy::new(
        spec.sandbox_mode,
        &spec.workspace_root,
    ));
    let capture_budget = spec.max_read_bytes.max(spec.max_tool_output_bytes);
    registry.register(Arc::new(StartProcessTool::new(
        Arc::clone(&manager),
        Arc::clone(&policy),
        capture_budget,
    )))?;
    registry.register(Arc::new(ReadProcessOutputTool::new(Arc::clone(&manager))))?;
    registry.register(Arc::new(WriteProcessInputTool::new(
        Arc::clone(&manager),
        Arc::clone(&policy),
        capture_budget,
    )))?;
    registry.register(Arc::new(StopProcessTool::new(
        Arc::clone(&manager),
        policy,
        capture_budget,
    )))?;
    registry.register(Arc::new(ListProcessesTool::new(manager)))?;
    Ok(())
}

fn build_process_session_manager(spec: &LocalEnvSpec) -> LocalProcessSessionManager {
    LocalProcessSessionManager::new(
        spec.workspace_root.clone(),
        spec.redacted_secrets.clone(),
        spec.resolved_os_sandbox.clone(),
        spec.max_managed_processes,
        spec.process_output_buffer_bytes,
        spec.max_process_lifetime_ms,
    )
}

fn build_core_workspace_registry(
    spec: &LocalEnvSpec,
    executor: Arc<dyn AsyncProcessExecutor>,
) -> Result<ToolRegistry, LocalToolBuildError> {
    let fs = Arc::new(LocalFileSystem::new(&spec.workspace_root)?);
    let policy = Arc::new(LocalSandboxPolicy::new(
        spec.sandbox_mode,
        &spec.workspace_root,
    ));

    let mut registry = ToolRegistry::new();
    registry.register(Arc::new(ReadFileTool::new(
        Arc::clone(&fs),
        Arc::clone(&policy),
        spec.max_read_bytes,
    )))?;
    registry.register(Arc::new(ListDirTool::new(
        Arc::clone(&fs),
        Arc::clone(&policy),
    )))?;
    registry.register(Arc::new(GlobFilesTool::new(
        Arc::clone(&fs),
        Arc::clone(&policy),
    )))?;
    registry.register(Arc::new(SearchFilesTool::new(
        Arc::clone(&fs),
        Arc::clone(&policy),
        spec.max_read_bytes,
    )))?;
    registry.register(Arc::new(WriteFileTool::new(
        Arc::clone(&fs),
        Arc::clone(&policy),
    )))?;
    registry.register(Arc::new(EditFileTool::new(
        Arc::clone(&fs),
        Arc::clone(&policy),
        spec.max_read_bytes,
    )))?;
    registry.register(Arc::new(ApplyPatchTool::new(
        Arc::clone(&fs),
        Arc::clone(&policy),
        spec.max_read_bytes,
    )))?;

    if spec.enable_view_image {
        registry.register(Arc::new(ViewImageTool::new(
            fs,
            Arc::clone(&policy),
            spec.max_image_bytes,
        )))?;
    }

    if spec.enable_run_command {
        let capture_budget = spec.max_read_bytes.max(spec.max_tool_output_bytes);
        registry.register(Arc::new(RunCommandTool::new(
            executor,
            policy,
            spec.default_command_timeout_ms,
            spec.max_command_timeout_ms,
            capture_budget,
        )))?;
    }

    Ok(registry)
}

/// Builds a guarded [`ToolPipeline`] enforcing the explicit [`ApprovalMode`] matrix,
/// volatile session/scope [`ApprovalGrantStore`], monotonic sandbox checks, secret
/// redaction, and head+tail output bounding/spill-to-disk.
#[must_use]
pub fn build_local_pipeline_with_approval(
    spec: &LocalEnvSpec,
    approval_mode: ApprovalMode,
    approval: Option<Arc<dyn ApprovalProvider>>,
    grant_store: Arc<ApprovalGrantStore>,
) -> ToolPipeline {
    let policy = Arc::new(LocalSandboxPolicy::new(
        spec.sandbox_mode,
        &spec.workspace_root,
    ));
    let spill_hook = match &spec.spill_dir {
        Some(dir) => OutputSpillPostHook::with_spiller(
            spec.max_tool_output_bytes,
            LocalArtifactSpiller::from_canonical_dir(dir.clone()),
        ),
        None => OutputSpillPostHook::new(spec.max_tool_output_bytes),
    }
    .with_redacted_secrets(spec.redacted_secrets.clone());

    let mut pipeline = ToolPipeline::new()
        .with_approval_mode(approval_mode)
        .with_workspace_policy(Arc::clone(&policy) as Arc<dyn hameo_tools::SandboxPolicy>)
        .with_grant_store(grant_store)
        .with_guard(Arc::new(
            SandboxMonotonicGuard::new(policy).with_network_access(spec.network_access),
        ))
        .with_post_hook(Arc::new(SecretRedactionPostHook::new(
            spec.redacted_secrets.clone(),
        )))
        .with_post_hook(Arc::new(spill_hook));

    if let Some(approver) = approval {
        pipeline = pipeline.with_approval_provider(approver);
    }
    pipeline
}

/// Builds the default guarded [`ToolPipeline`] in [`ApprovalMode::Ask`], enforcing mutating
/// approvals, monotonic sandbox checks, secret redaction, and head+tail output bounding.
#[must_use]
pub fn build_default_local_pipeline(
    spec: &LocalEnvSpec,
    approval: Option<Arc<dyn ApprovalProvider>>,
) -> ToolPipeline {
    build_local_pipeline_with_approval(
        spec,
        ApprovalMode::Ask,
        approval,
        Arc::new(ApprovalGrantStore::new()),
    )
}

/// Combined build error returned when assembling the local tool registry.
#[derive(Debug, thiserror::Error)]
pub enum LocalToolBuildError {
    #[error(transparent)]
    Capability(#[from] CapabilityError),

    #[error(transparent)]
    Tool(#[from] ToolError),
}

#[cfg(test)]
mod tests {
    use std::fs;

    use hameo_protocol::SessionId;
    use hameo_tools::ToolError;
    use hameo_tools::ToolSchemaPolicy;
    use hameo_tools::prepare_tool_schema;
    use serde_json::json;

    use super::build_local_tool_registry;
    use crate::config::LocalEnvRequest;

    #[test]
    fn builtin_tools_support_prefer_strict_null_optionals_and_pre_wal_validation() {
        let root = std::env::temp_dir().join(format!("hameo-tools-mod-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create temp root");
        let spec = LocalEnvRequest::for_workspace(&root)
            .resolve()
            .expect("resolve local env");
        let registry = build_local_tool_registry(&spec).expect("build local registry");
        let strict_policy = ToolSchemaPolicy::default().with_prefer_strict(true);

        for tool_spec in registry.specs() {
            let prepared =
                prepare_tool_schema(&tool_spec, &strict_policy).expect("prepare strict schema");
            assert_eq!(
                prepared.strict,
                Some(true),
                "tool `{}` schema must normalize under prefer_strict",
                tool_spec.name
            );
            assert_eq!(
                prepared.parameters_schema["additionalProperties"],
                json!(false)
            );
        }

        // Verify null values on optional defaulted fields pass pre-WAL validation cleanly.
        let read_tool = registry.get("read_file").expect("read_file");
        read_tool
            .validate_arguments(&json!({
                "path": "a.txt",
                "offset_line": null,
                "limit_lines": null
            }))
            .expect("read_file accepts null optionals");

        let edit_tool = registry.get("edit_file").expect("edit_file");
        edit_tool
            .validate_arguments(&json!({
                "path": "a.txt",
                "old_string": "old",
                "new_string": "new",
                "replace_all": null
            }))
            .expect("edit_file accepts null replace_all");

        let run_tool = registry.get("run_command").expect("run_command");
        run_tool
            .validate_arguments(&json!({
                "program": "echo",
                "args": null,
                "cwd": null,
                "timeout_ms": null
            }))
            .expect("run_command accepts null args/cwd/timeout_ms");

        let glob_tool = registry.get("glob_files").expect("glob_files");
        glob_tool
            .validate_arguments(&json!({
                "pattern": "**/*.rs",
                "path": null,
                "include_hidden": null,
                "respect_gitignore": null,
                "max_results": null
            }))
            .expect("glob_files accepts null optionals");

        let search_tool = registry.get("search_files").expect("search_files");
        search_tool
            .validate_arguments(&json!({
                "query": "fn\\s+main",
                "path": null,
                "max_matches": null,
                "is_regex": true,
                "case_insensitive": null,
                "include_glob": "*.rs",
                "exclude_glob": null,
                "context_lines": 2,
                "respect_gitignore": null,
                "include_hidden": null,
                "files_only": null
            }))
            .expect("search_files accepts null optionals and regex");

        let bad_regex_err = search_tool
            .validate_arguments(&json!({
                "query": "[unclosed",
                "is_regex": true
            }))
            .expect_err("invalid regex rejected pre-WAL");
        assert!(matches!(bad_regex_err, ToolError::InvalidArguments(_)));

        let patch_tool = registry.get("apply_patch").expect("apply_patch");
        patch_tool
            .validate_arguments(&json!({
                "operations": [{
                    "action": "create",
                    "path": "hello.txt",
                    "content": "hi",
                    "new_path": null,
                    "edits": null,
                    "overwrite": null
                }]
            }))
            .expect("apply_patch accepts null optionals");

        let img_tool = registry.get("view_image").expect("view_image");
        img_tool
            .validate_arguments(&json!({ "path": "shot.png" }))
            .expect("view_image accepts path");
        let blank_img_err = img_tool
            .validate_arguments(&json!({ "path": "   " }))
            .expect_err("blank image path rejected pre-WAL");
        assert!(matches!(blank_img_err, ToolError::InvalidArguments(_)));

        // Zero or oversized timeout_ms fails in validate_arguments() before execution.
        let zero_err = run_tool
            .validate_arguments(&json!({
                "program": "echo",
                "args": [],
                "cwd": null,
                "timeout_ms": 0
            }))
            .expect_err("zero timeout rejected");
        assert!(matches!(zero_err, ToolError::InvalidArguments(_)));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn catalog_registers_core_always_loaded_and_deferred_process_tools_with_strict_schemas() {
        use hameo_tools::TOOL_SEARCH_NAME;

        use super::build_local_tool_catalog;

        let root =
            std::env::temp_dir().join(format!("hameo-tools-catalog-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create temp root");
        let spec = LocalEnvRequest::for_workspace(&root)
            .with_background_processes(true)
            .resolve()
            .expect("resolve local env");
        let catalog = build_local_tool_catalog(&spec).expect("build catalog");
        assert_eq!(catalog.len(), 14);
        assert!(catalog.has_deferred_tools());
        assert_eq!(catalog.deferred_namespaces(), vec!["process"]);

        let strict_policy = ToolSchemaPolicy::default().with_prefer_strict(true);
        let initial_plan = catalog.plan_for_step(&[]);
        assert_eq!(initial_plan.len(), 10);
        assert!(initial_plan.is_active(TOOL_SEARCH_NAME));
        assert!(!initial_plan.is_active("start_process"));

        for name in [
            "start_process",
            "read_process_output",
            "write_process_input",
            "stop_process",
            "list_processes",
        ] {
            assert!(catalog.is_deferred(name));
            let handler = catalog.get(name).expect("handler");
            let prepared = prepare_tool_schema(handler.spec(), &strict_policy)
                .expect("strict schema for deferred process tool");
            assert_eq!(prepared.strict, Some(true));
        }

        catalog
            .get("start_process")
            .expect("start_process")
            .validate_arguments(&json!({
                "program": "echo",
                "args": null,
                "cwd": null,
                "mode": null,
                "cols": null,
                "rows": null,
                "wait_ms": null
            }))
            .expect("start_process accepts null optionals");

        catalog
            .get("read_process_output")
            .expect("read_process_output")
            .validate_arguments(&json!({
                "process_id": "proc-1",
                "wait_ms": null,
                "max_bytes": null
            }))
            .expect("read_process_output accepts null optionals");

        catalog
            .get("write_process_input")
            .expect("write_process_input")
            .validate_arguments(&json!({
                "process_id": "proc-1",
                "input": "ls",
                "append_newline": null,
                "wait_ms": null
            }))
            .expect("write_process_input accepts null optionals");

        catalog
            .get("stop_process")
            .expect("stop_process")
            .validate_arguments(&json!({
                "process_id": "proc-1",
                "grace_ms": null
            }))
            .expect("stop_process accepts null optionals");

        catalog
            .get("list_processes")
            .expect("list_processes")
            .validate_arguments(&json!({}))
            .expect("list_processes accepts empty object");

        let _ = fs::remove_dir_all(&root);
    }
}
