use std::collections::BTreeMap;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_tools::CapabilityError;
use hameo_tools::EffectClass;
use hameo_tools::EffectDeclaration;
use hameo_tools::SandboxPolicy;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use super::fs_tools::check_non_empty;
use super::fs_tools::parse_args_value;
use crate::fs::LocalFileSystem;
use crate::fs::path_is_protected_relative;
use crate::sandbox::LocalSandboxPolicy;

const MAX_PATCH_OPERATIONS: usize = 64;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyPatchArgs {
    operations: Vec<PatchOperationInput>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PatchAction {
    Create,
    Update,
    Delete,
    Move,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchOperationInput {
    action: PatchAction,
    path: String,
    #[serde(default)]
    new_path: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    edits: Option<Vec<PatchEditInput>>,
    #[serde(default)]
    overwrite: Option<bool>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchEditInput {
    old_string: String,
    new_string: String,
    #[serde(default)]
    replace_all: Option<bool>,
}

/// Transactional multi-file patch tool supporting atomic create, update, delete, and move
/// operations within the confined workspace.
#[derive(Debug)]
pub struct ApplyPatchTool {
    spec: ToolSpec,
    fs: Arc<LocalFileSystem>,
    policy: Arc<LocalSandboxPolicy>,
    max_read_bytes: usize,
}

impl ApplyPatchTool {
    /// Creates a new `apply_patch` tool instance.
    #[must_use]
    pub fn new(
        fs: Arc<LocalFileSystem>,
        policy: Arc<LocalSandboxPolicy>,
        max_read_bytes: usize,
    ) -> Self {
        Self {
            spec: ToolSpec {
                name: "apply_patch".to_owned(),
                description: "Applies an atomic batch of create, update, delete, or move file operations inside the workspace after full preflight validation.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "operations": {
                            "type": "array",
                            "description": "Ordered list of file operations (1..=64)",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "action": {
                                        "type": "string",
                                        "enum": ["create", "update", "delete", "move"]
                                    },
                                    "path": { "type": "string", "description": "Workspace-relative target or source path" },
                                    "new_path": { "type": "string", "description": "Destination workspace-relative path (required for move)" },
                                    "content": { "type": "string", "description": "Full UTF-8 file content (required for create)" },
                                    "edits": {
                                        "type": "array",
                                        "description": "Exact search-and-replace edits (required for update, optional for move)",
                                        "items": {
                                            "type": "object",
                                            "properties": {
                                                "old_string": { "type": "string" },
                                                "new_string": { "type": "string" },
                                                "replace_all": { "type": "boolean" }
                                            },
                                            "required": ["old_string", "new_string"],
                                            "additionalProperties": false
                                        }
                                    },
                                    "overwrite": { "type": "boolean", "description": "Allow replacing an existing file on create/move (default false)" }
                                },
                                "required": ["action", "path"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["operations"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::IdempotentWrite,
                    resource_scope: "workspace:fs:write".to_owned(),
                    requires_idempotency_key: true,
                },
                strict: None,
            },
            fs,
            policy,
            max_read_bytes,
        }
    }

    fn parse_and_validate(arguments: &Value) -> Result<ApplyPatchArgs, ToolError> {
        let args: ApplyPatchArgs = parse_args_value("apply_patch", arguments)?;
        if args.operations.is_empty() || args.operations.len() > MAX_PATCH_OPERATIONS {
            return Err(ToolError::InvalidArguments(format!(
                "operations count ({}) must be within 1..={MAX_PATCH_OPERATIONS}",
                args.operations.len()
            )));
        }

        for (idx, op) in args.operations.iter().enumerate() {
            validate_patch_rel_path(&op.path, "path", idx)?;
            match op.action {
                PatchAction::Create => {
                    if op.content.is_none() {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`create`) requires `content`"
                        )));
                    }
                    if op.new_path.is_some() || op.edits.is_some() {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`create`) must not specify `new_path` or `edits`"
                        )));
                    }
                }
                PatchAction::Update => {
                    if op.content.is_some() || op.new_path.is_some() || op.overwrite.is_some() {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`update`) only accepts `path` and `edits`"
                        )));
                    }
                    let Some(edits) = op.edits.as_ref() else {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`update`) requires non-empty `edits`"
                        )));
                    };
                    validate_edits_list(edits, "update", idx)?;
                }
                PatchAction::Delete => {
                    if op.content.is_some()
                        || op.new_path.is_some()
                        || op.edits.is_some()
                        || op.overwrite.is_some()
                    {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`delete`) only accepts `path`"
                        )));
                    }
                }
                PatchAction::Move => {
                    if op.content.is_some() {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`move`) must not specify `content`"
                        )));
                    }
                    let Some(new_path) = op.new_path.as_deref() else {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`move`) requires `new_path`"
                        )));
                    };
                    validate_patch_rel_path(new_path, "new_path", idx)?;
                    if new_path == op.path {
                        return Err(ToolError::InvalidArguments(format!(
                            "operation[{idx}] (`move`) requires `new_path` to differ from `path`"
                        )));
                    }
                    if let Some(edits) = op.edits.as_ref() {
                        validate_edits_list(edits, "move", idx)?;
                    }
                }
            }
        }

        Ok(args)
    }

    fn simulate_batch(&self, args: &ApplyPatchArgs) -> Result<SimulatedPatchPlan, ToolError> {
        let mut initial_states: BTreeMap<PathBuf, Option<Vec<u8>>> = BTreeMap::new();
        let mut overlay: BTreeMap<PathBuf, Option<Vec<u8>>> = BTreeMap::new();
        let mut stats = PatchSummaryStats::default();

        for op in &args.operations {
            self.policy.permits_path(&op.path, true)?;
            let src_resolved = self.fs.resolve_confined_for_patch(&op.path)?;
            self.ensure_loaded(&src_resolved, &op.path, &mut initial_states, &mut overlay)?;

            match op.action {
                PatchAction::Create => {
                    let overwrite = op.overwrite.unwrap_or(false);
                    if overlay.get(&src_resolved).is_some_and(Option::is_some) && !overwrite {
                        return Err(ToolError::InvalidArguments(format!(
                            "cannot create `{}`: file already exists (set overwrite=true to replace)",
                            op.path
                        )));
                    }
                    let content = op.content.as_deref().unwrap_or_default();
                    overlay.insert(src_resolved, Some(content.as_bytes().to_vec()));
                    stats.created += 1;
                }
                PatchAction::Update => {
                    let existing = overlay
                        .get(&src_resolved)
                        .and_then(|opt| opt.as_ref())
                        .ok_or_else(|| {
                            ToolError::Capability(CapabilityError::NotFound(op.path.clone()))
                        })?;
                    let edits = op.edits.as_deref().unwrap_or(&[]);
                    let (updated_bytes, replacements) =
                        apply_edits_utf8(&op.path, existing, edits)?;
                    overlay.insert(src_resolved, Some(updated_bytes));
                    stats.updated += 1;
                    stats.replacements += replacements;
                }
                PatchAction::Delete => {
                    if !overlay.get(&src_resolved).is_some_and(Option::is_some) {
                        return Err(ToolError::Capability(CapabilityError::NotFound(
                            op.path.clone(),
                        )));
                    }
                    overlay.insert(src_resolved, None);
                    stats.deleted += 1;
                }
                PatchAction::Move => {
                    let new_path = op.new_path.as_deref().unwrap_or_default();
                    self.policy.permits_path(new_path, true)?;
                    let dst_resolved = self.fs.resolve_confined_for_patch(new_path)?;
                    if src_resolved == dst_resolved {
                        return Err(ToolError::InvalidArguments(format!(
                            "`move` source `{}` and destination `{new_path}` resolve to the same path",
                            op.path
                        )));
                    }
                    self.ensure_loaded(&dst_resolved, new_path, &mut initial_states, &mut overlay)?;

                    let src_bytes = overlay
                        .get(&src_resolved)
                        .and_then(|opt| opt.as_ref())
                        .cloned()
                        .ok_or_else(|| {
                            ToolError::Capability(CapabilityError::NotFound(op.path.clone()))
                        })?;

                    let overwrite = op.overwrite.unwrap_or(false);
                    if overlay.get(&dst_resolved).is_some_and(Option::is_some) && !overwrite {
                        return Err(ToolError::InvalidArguments(format!(
                            "cannot move `{}` to `{new_path}`: destination already exists (set overwrite=true to replace)",
                            op.path
                        )));
                    }

                    let final_bytes = match op.edits.as_deref() {
                        Some(edits) => {
                            let (updated, replacements) =
                                apply_edits_utf8(&op.path, &src_bytes, edits)?;
                            stats.replacements += replacements;
                            updated
                        }
                        None => src_bytes,
                    };

                    overlay.insert(src_resolved, None);
                    overlay.insert(dst_resolved, Some(final_bytes));
                    stats.moved += 1;
                }
            }
        }

        let changes = overlay
            .into_iter()
            .filter(|(path, final_state)| initial_states.get(path) != Some(final_state))
            .collect();

        Ok(SimulatedPatchPlan {
            initial_states,
            changes,
            stats,
        })
    }

    fn ensure_loaded(
        &self,
        resolved: &Path,
        raw_label: &str,
        initial_states: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
        overlay: &mut BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) -> Result<(), ToolError> {
        let key = resolved.to_path_buf();
        if overlay.contains_key(&key) {
            return Ok(());
        }

        match self.fs.read_bytes_bounded(raw_label, self.max_read_bytes) {
            Ok(bytes) => {
                initial_states.insert(key.clone(), Some(bytes.clone()));
                overlay.insert(key, Some(bytes));
                Ok(())
            }
            Err(CapabilityError::NotFound(_)) => {
                initial_states.insert(key.clone(), None);
                overlay.insert(key, None);
                Ok(())
            }
            Err(other) => Err(ToolError::Capability(other)),
        }
    }
}

#[derive(Default)]
struct PatchSummaryStats {
    created: usize,
    updated: usize,
    deleted: usize,
    moved: usize,
    replacements: usize,
}

struct SimulatedPatchPlan {
    initial_states: BTreeMap<PathBuf, Option<Vec<u8>>>,
    changes: Vec<(PathBuf, Option<Vec<u8>>)>,
    stats: PatchSummaryStats,
}

fn commit_plan_with_applier<F>(plan: &SimulatedPatchPlan, mut apply_fn: F) -> Result<(), ToolError>
where
    F: FnMut(&Path, Option<&[u8]>) -> Result<(), CapabilityError>,
{
    let mut committed: Vec<&PathBuf> = Vec::with_capacity(plan.changes.len());

    for (path, desired_state) in &plan.changes {
        if let Err(err) = apply_fn(path, desired_state.as_deref()) {
            if committed.is_empty() {
                return Err(ToolError::Capability(err));
            }
            let mut rollback_errors = Vec::new();
            for prev_path in committed.iter().rev() {
                let original = plan
                    .initial_states
                    .get(*prev_path)
                    .and_then(|opt| opt.as_deref());
                if let Err(rb_err) = apply_fn(prev_path, original) {
                    rollback_errors.push(format!("{}: {rb_err}", prev_path.display()));
                }
            }
            if rollback_errors.is_empty() {
                return Err(ToolError::Capability(CapabilityError::ExecutionFailed(
                    format!(
                        "apply_patch failed mid-commit ({err}); rolled back {} file(s) cleanly",
                        committed.len()
                    ),
                )));
            }
            return Err(ToolError::UnknownOutcome(format!(
                "apply_patch failed mid-commit ({err}) and rollback failed: {}",
                rollback_errors.join("; ")
            )));
        }
        committed.push(path);
    }

    Ok(())
}

impl ToolHandler for ApplyPatchTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let args = Self::parse_and_validate(&request.arguments)?;
            let plan = self.simulate_batch(&args)?;

            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }

            commit_plan_with_applier(&plan, |path, desired| match desired {
                Some(bytes) => self.fs.write_bytes_atomic_resolved(path, bytes),
                None => {
                    let label = path
                        .strip_prefix(self.fs.root())
                        .unwrap_or(path)
                        .to_string_lossy();
                    self.fs.remove_resolved_file(path, &label)
                }
            })?;

            let files_changed: Vec<String> = plan
                .changes
                .iter()
                .map(|(p, _)| {
                    p.strip_prefix(self.fs.root())
                        .unwrap_or(p)
                        .to_string_lossy()
                        .replace('\\', "/")
                })
                .collect();

            let summary = format!(
                "applied {} operation(s) across {} file(s) (created={}, updated={}, moved={}, deleted={}, replacements={})",
                args.operations.len(),
                files_changed.len(),
                plan.stats.created,
                plan.stats.updated,
                plan.stats.moved,
                plan.stats.deleted,
                plan.stats.replacements
            );

            Ok(ToolExecutionOutput::text(summary)
                .with_audit_summary(format!(
                    "apply_patch ops={} files={} created={} updated={} moved={} deleted={}",
                    args.operations.len(),
                    files_changed.len(),
                    plan.stats.created,
                    plan.stats.updated,
                    plan.stats.moved,
                    plan.stats.deleted
                ))
                .with_metadata(json!({
                    "operations_count": args.operations.len(),
                    "files_changed": files_changed,
                    "created": plan.stats.created,
                    "updated": plan.stats.updated,
                    "moved": plan.stats.moved,
                    "deleted": plan.stats.deleted,
                    "replacements": plan.stats.replacements,
                })))
        })
    }
}

fn validate_patch_rel_path(raw: &str, field: &str, op_idx: usize) -> Result<(), ToolError> {
    check_non_empty(raw, field)?;
    if raw.contains('\0') {
        return Err(ToolError::InvalidArguments(format!(
            "operation[{op_idx}].{field} must not contain NUL bytes"
        )));
    }
    if raw.starts_with('~') {
        return Err(ToolError::InvalidArguments(format!(
            "operation[{op_idx}].{field} `{raw}` must not be home-relative"
        )));
    }
    for component in Path::new(raw).components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            return Err(ToolError::InvalidArguments(format!(
                "operation[{op_idx}].{field} `{raw}` escapes workspace root"
            )));
        }
    }
    if path_is_protected_relative(raw) {
        return Err(ToolError::InvalidArguments(format!(
            "operation[{op_idx}].{field} `{raw}` targets a protected repository subpath"
        )));
    }
    Ok(())
}

fn validate_edits_list(
    edits: &[PatchEditInput],
    action_name: &str,
    op_idx: usize,
) -> Result<(), ToolError> {
    if edits.is_empty() {
        return Err(ToolError::InvalidArguments(format!(
            "operation[{op_idx}] (`{action_name}`) requires at least one edit"
        )));
    }
    for (edit_idx, edit) in edits.iter().enumerate() {
        if edit.old_string.is_empty() {
            return Err(ToolError::InvalidArguments(format!(
                "operation[{op_idx}].edits[{edit_idx}].old_string must not be empty"
            )));
        }
    }
    Ok(())
}

fn apply_edits_utf8(
    path_label: &str,
    bytes: &[u8],
    edits: &[PatchEditInput],
) -> Result<(Vec<u8>, usize), ToolError> {
    let mut text = String::from_utf8(bytes.to_vec()).map_err(|err| {
        ToolError::Capability(CapabilityError::ExecutionFailed(format!(
            "file `{path_label}` is not valid UTF-8: {err}"
        )))
    })?;
    let mut total_replacements = 0usize;

    for edit in edits {
        let match_count = text.matches(&edit.old_string).count();
        if match_count == 0 {
            return Err(ToolError::Capability(CapabilityError::ExecutionFailed(
                format!("`old_string` was not found in `{path_label}`"),
            )));
        }
        let replace_all = edit.replace_all.unwrap_or(false);
        if match_count > 1 && !replace_all {
            return Err(ToolError::InvalidArguments(format!(
                "`old_string` matched {match_count} times in `{path_label}`; provide a more specific snippet or set replace_all=true"
            )));
        }
        if replace_all {
            text = text.replace(&edit.old_string, &edit.new_string);
            total_replacements += match_count;
        } else {
            text = text.replacen(&edit.old_string, &edit.new_string, 1);
            total_replacements += 1;
        }
    }

    Ok((text.into_bytes(), total_replacements))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::CancellationToken;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_tools::CapabilityError;
    use hameo_tools::SandboxMode;
    use hameo_tools::ToolCallContext;
    use hameo_tools::ToolError;
    use hameo_tools::ToolExecutionRequest;
    use hameo_tools::ToolHandler;
    use serde_json::json;

    use super::ApplyPatchTool;
    use super::PatchSummaryStats;
    use super::SimulatedPatchPlan;
    use super::commit_plan_with_applier;
    use crate::fs::LocalFileSystem;
    use crate::sandbox::LocalSandboxPolicy;

    struct ThreadWaker(thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut pinned = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(output) => return output,
                Poll::Pending => thread::park(),
            }
        }
    }

    fn sample_ctx(call_id: &ToolCallId) -> ToolCallContext {
        ToolCallContext {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id: call_id.clone(),
            idempotency_key: None,
        }
    }

    #[test]
    fn validates_strict_nulls_and_applies_create_update_move_delete_atomically() {
        let root = std::env::temp_dir().join(format!("hameo-patch-tool-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create root");
        let local_fs = Arc::new(LocalFileSystem::new(&root).expect("init fs"));
        local_fs
            .write_utf8_atomic("existing.rs", "fn old() {}\nfn keep() {}\n")
            .expect("write existing");
        local_fs
            .write_utf8_atomic("obsolete.txt", "bye")
            .expect("write obsolete");
        local_fs
            .write_utf8_atomic("rename_me.txt", "hello world")
            .expect("write rename_me");

        let policy = Arc::new(LocalSandboxPolicy::new(SandboxMode::WorkspaceWrite, &root));
        let tool = ApplyPatchTool::new(Arc::clone(&local_fs), policy, 256 * 1024);

        let call_id = ToolCallId::generate();
        let req = ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_name: "apply_patch".to_owned(),
            arguments: json!({
                "operations": [
                    {
                        "action": "create",
                        "path": "src/new_mod.rs",
                        "content": "pub fn v1() {}\n",
                        "new_path": null,
                        "edits": null,
                        "overwrite": null
                    },
                    {
                        "action": "update",
                        "path": "src/new_mod.rs",
                        "edits": [
                            { "old_string": "v1", "new_string": "v2", "replace_all": null }
                        ]
                    },
                    {
                        "action": "update",
                        "path": "existing.rs",
                        "edits": [
                            { "old_string": "fn old() {}", "new_string": "fn renamed() {}" }
                        ]
                    },
                    {
                        "action": "move",
                        "path": "rename_me.txt",
                        "new_path": "moved/renamed.txt",
                        "edits": [
                            { "old_string": "world", "new_string": "hameo" }
                        ],
                        "overwrite": false
                    },
                    {
                        "action": "delete",
                        "path": "obsolete.txt"
                    }
                ]
            }),
        };

        tool.validate_arguments(&req.arguments)
            .expect("validate patch");
        let out = block_on(tool.execute(&sample_ctx(&call_id), &req, &CancellationToken::new()))
            .expect("execute patch");
        assert!(!out.is_error);

        assert_eq!(
            local_fs
                .read_utf8_bounded("src/new_mod.rs", 4096)
                .expect("read new"),
            "pub fn v2() {}\n"
        );
        assert_eq!(
            local_fs
                .read_utf8_bounded("existing.rs", 4096)
                .expect("read existing"),
            "fn renamed() {}\nfn keep() {}\n"
        );
        assert!(!local_fs.exists("rename_me.txt").expect("moved away"));
        assert_eq!(
            local_fs
                .read_utf8_bounded("moved/renamed.txt", 4096)
                .expect("read moved"),
            "hello hameo"
        );
        assert!(!local_fs.exists("obsolete.txt").expect("deleted"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failing_second_operation_leaves_disk_untouched() {
        let root =
            std::env::temp_dir().join(format!("hameo-patch-abort-{}", SessionId::generate()));
        fs::create_dir_all(&root).expect("create root");
        let local_fs = Arc::new(LocalFileSystem::new(&root).expect("init fs"));
        local_fs
            .write_utf8_atomic("a.txt", "alpha")
            .expect("write a");
        local_fs
            .write_utf8_atomic("b.txt", "beta")
            .expect("write b");

        let policy = Arc::new(LocalSandboxPolicy::new(SandboxMode::WorkspaceWrite, &root));
        let tool = ApplyPatchTool::new(Arc::clone(&local_fs), policy, 256 * 1024);
        let call_id = ToolCallId::generate();
        let req = ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_name: "apply_patch".to_owned(),
            arguments: json!({
                "operations": [
                    { "action": "create", "path": "created_should_not_exist.txt", "content": "nope" },
                    { "action": "delete", "path": "a.txt" },
                    {
                        "action": "update",
                        "path": "b.txt",
                        "edits": [{ "old_string": "MISSING_SNIPPET", "new_string": "x" }]
                    }
                ]
            }),
        };

        let err = block_on(tool.execute(&sample_ctx(&call_id), &req, &CancellationToken::new()))
            .expect_err("second op fails preflight");
        assert!(matches!(
            err,
            ToolError::Capability(CapabilityError::ExecutionFailed(_))
        ));

        // Zero disk mutations occurred.
        assert!(!local_fs.exists("created_should_not_exist.txt").expect("ex"));
        assert_eq!(
            local_fs.read_utf8_bounded("a.txt", 4096).expect("read a"),
            "alpha"
        );
        assert_eq!(
            local_fs.read_utf8_bounded("b.txt", 4096).expect("read b"),
            "beta"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn commit_plan_rolls_back_on_mid_commit_failure_and_escalates_unknown_if_rollback_fails() {
        let path_a = PathBuf::from("/ws/a.txt");
        let path_b = PathBuf::from("/ws/b.txt");
        let mut initial = BTreeMap::new();
        initial.insert(path_a.clone(), Some(b"orig_a".to_vec()));
        initial.insert(path_b.clone(), Some(b"orig_b".to_vec()));
        let plan = SimulatedPatchPlan {
            initial_states: initial,
            changes: vec![
                (path_a.clone(), Some(b"new_a".to_vec())),
                (path_b.clone(), Some(b"new_b".to_vec())),
            ],
            stats: PatchSummaryStats::default(),
        };

        // Clean rollback case: write to b fails, a is restored to orig_a.
        let mut disk: BTreeMap<PathBuf, Vec<u8>> = BTreeMap::new();
        disk.insert(path_a.clone(), b"orig_a".to_vec());
        disk.insert(path_b.clone(), b"orig_b".to_vec());

        let rb_err = commit_plan_with_applier(&plan, |p, desired| {
            if p == path_b {
                return Err(CapabilityError::ExecutionFailed("disk full".to_owned()));
            }
            if let Some(bytes) = desired {
                disk.insert(p.to_path_buf(), bytes.to_vec());
            }
            Ok(())
        })
        .expect_err("mid-commit write fails");
        assert!(matches!(
            rb_err,
            ToolError::Capability(CapabilityError::ExecutionFailed(msg)) if msg.contains("rolled back")
        ));
        assert_eq!(disk.get(&path_a).expect("a restored"), b"orig_a");

        // Broken rollback case: must escalate to UnknownOutcome.
        let mut write_calls = 0usize;
        let unknown_err = commit_plan_with_applier(&plan, |p, _| {
            write_calls += 1;
            if p == path_b {
                return Err(CapabilityError::ExecutionFailed("disk full".to_owned()));
            }
            if write_calls > 1 {
                return Err(CapabilityError::ExecutionFailed("io lost".to_owned()));
            }
            Ok(())
        })
        .expect_err("broken rollback escalates");
        assert!(matches!(unknown_err, ToolError::UnknownOutcome(_)));
    }
}
