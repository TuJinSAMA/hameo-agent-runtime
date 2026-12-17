use std::fmt;
use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_tools::ApprovalDecision;
use hameo_tools::ApprovalProvider;
use hameo_tools::ApprovalRequest;
use hameo_tools::CapabilityError;
use hameo_tools::EffectClass;
use hameo_tools::GuardDecision;
use hameo_tools::MonotonicGuard;
use hameo_tools::PostExecuteHook;
use hameo_tools::PreExecuteDecision;
use hameo_tools::PreExecuteHook;
use hameo_tools::SandboxMode;
use hameo_tools::SandboxPolicy;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolResultPart;
use hameo_tools::ToolSpec;
use hameo_tools::truncate_head_tail_utf8;
use serde_json::Value;

use crate::config::RedactedSecrets;
use crate::fs::path_is_protected_relative;
use crate::os_sandbox::NetworkAccess;
use crate::os_sandbox::effective_network_access;
use crate::sandbox::LocalSandboxPolicy;
use crate::spill::LocalArtifactSpiller;

/// Fail-closed approval provider used in headless or non-interactive runs.
#[derive(Clone, Debug, Default)]
pub struct DenyByDefaultApproval;

impl ApprovalProvider for DenyByDefaultApproval {
    fn request_approval<'a>(
        &'a self,
        req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
        Box::pin(std::future::ready(Ok(ApprovalDecision::deny(format!(
            "no interactive approver attached for tool `{}`",
            req.tool_name
        )))))
    }
}

/// Non-bypassable guard enforcing [`LocalSandboxPolicy`] mode, `path`/`cwd`/patch target
/// boundaries, protected repository subpaths, and network access clamping.
#[derive(Clone, Debug)]
pub struct SandboxMonotonicGuard {
    policy: Arc<LocalSandboxPolicy>,
    network_access: NetworkAccess,
}

impl SandboxMonotonicGuard {
    /// Creates a monotonic guard backed by `policy` with network access denied by default.
    #[must_use]
    pub const fn new(policy: Arc<LocalSandboxPolicy>) -> Self {
        Self {
            policy,
            network_access: NetworkAccess::Denied,
        }
    }

    /// Configures the host-requested network availability checked against `SandboxMode`.
    #[must_use]
    pub const fn with_network_access(mut self, network_access: NetworkAccess) -> Self {
        self.network_access = network_access;
        self
    }

    fn validate_arg_path(&self, raw_path: &str, field: &str, write: bool) -> Result<(), String> {
        if raw_path.starts_with('~') {
            return Err(format!(
                "home-relative {field} `{raw_path}` denied by sandbox guard"
            ));
        }
        if let Err(err) = self.policy.permits_path(raw_path, write) {
            return Err(err.to_string());
        }
        if write && path_is_protected_relative(raw_path) {
            return Err(format!(
                "protected repository {field} `{raw_path}` denied by sandbox guard"
            ));
        }
        Ok(())
    }
}

impl MonotonicGuard for SandboxMonotonicGuard {
    fn check(
        &self,
        _ctx: &ToolCallContext,
        request: &ToolExecutionRequest,
        spec: &ToolSpec,
    ) -> Result<GuardDecision, ToolError> {
        let is_mutating = spec.effect.effect_class != EffectClass::ReadOnly;
        if is_mutating && self.policy.mode() == SandboxMode::ReadOnly {
            return Ok(GuardDecision::Deny {
                reason: format!(
                    "sandbox is read-only; blocking mutating tool `{}`",
                    request.tool_name
                ),
            });
        }

        if spec.effect.resource_scope.starts_with("network:")
            && effective_network_access(self.policy.mode(), self.network_access)
                == NetworkAccess::Denied
        {
            return Ok(GuardDecision::Deny {
                reason: format!(
                    "network access is denied under sandbox mode {:?}; blocking `{}`",
                    self.policy.mode(),
                    request.tool_name
                ),
            });
        }

        if let Some(raw_path) = request.arguments.get("path").and_then(Value::as_str)
            && let Err(reason) = self.validate_arg_path(raw_path, "path", is_mutating)
        {
            return Ok(GuardDecision::Deny { reason });
        }

        if let Some(raw_cwd) = request.arguments.get("cwd").and_then(Value::as_str)
            && let Err(reason) = self.validate_arg_path(raw_cwd, "cwd", is_mutating)
        {
            return Ok(GuardDecision::Deny { reason });
        }

        if let Some(operations) = request
            .arguments
            .get("operations")
            .and_then(Value::as_array)
        {
            for op in operations {
                if let Some(raw_path) = op.get("path").and_then(Value::as_str)
                    && let Err(reason) = self.validate_arg_path(raw_path, "path", is_mutating)
                {
                    return Ok(GuardDecision::Deny { reason });
                }
                if let Some(raw_new_path) = op.get("new_path").and_then(Value::as_str)
                    && let Err(reason) =
                        self.validate_arg_path(raw_new_path, "new_path", is_mutating)
                {
                    return Ok(GuardDecision::Deny { reason });
                }
            }
        }

        Ok(GuardDecision::Abstain)
    }
}

/// Pre-execution hook requiring explicit approval for mutating writes and external commands.
#[derive(Clone, Debug, Default)]
pub struct MutatingToolApprovalHook;

impl PreExecuteHook for MutatingToolApprovalHook {
    fn before_execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        spec: &'a ToolSpec,
    ) -> BoxFuture<'a, Result<PreExecuteDecision, ToolError>> {
        let decision = if spec.effect.effect_class == EffectClass::ReadOnly {
            PreExecuteDecision::Allow
        } else if let Some(ops) = request
            .arguments
            .get("operations")
            .and_then(Value::as_array)
        {
            let preview: Vec<String> = ops
                .iter()
                .take(5)
                .map(|op| {
                    let action = op.get("action").and_then(Value::as_str).unwrap_or("op");
                    let path = op
                        .get("path")
                        .and_then(Value::as_str)
                        .unwrap_or("<unspecified>");
                    match op.get("new_path").and_then(Value::as_str) {
                        Some(new_path) => format!("{action} {path} -> {new_path}"),
                        None => format!("{action} {path}"),
                    }
                })
                .collect();
            let suffix = if ops.len() > 5 { ", ..." } else { "" };
            PreExecuteDecision::Ask {
                prompt: format!(
                    "approve {:?} tool `{}` on {} operation(s): {}{suffix}",
                    spec.effect.effect_class,
                    request.tool_name,
                    ops.len(),
                    preview.join(", ")
                ),
            }
        } else {
            let target = request
                .arguments
                .get("path")
                .or_else(|| request.arguments.get("program"))
                .or_else(|| request.arguments.get("process_id"))
                .or_else(|| request.arguments.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("<unspecified>");
            PreExecuteDecision::Ask {
                prompt: format!(
                    "approve {:?} tool `{}` on `{target}`",
                    spec.effect.effect_class, request.tool_name
                ),
            }
        };
        Box::pin(std::future::ready(Ok(decision)))
    }
}

/// Post-execution hook bounding oversized text outputs with UTF-8 head+tail previews
/// and atomic, pre-redacted spill-to-disk artifacts when a [`LocalArtifactSpiller`] is installed.
#[derive(Clone)]
pub struct OutputSpillPostHook {
    max_bytes: usize,
    spiller: Option<LocalArtifactSpiller>,
    secrets: RedactedSecrets,
}

impl fmt::Debug for OutputSpillPostHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutputSpillPostHook")
            .field("max_bytes", &self.max_bytes)
            .field("spiller", &self.spiller)
            .field("secrets", &self.secrets)
            .finish()
    }
}

impl OutputSpillPostHook {
    /// Creates an in-memory head+tail truncation hook allowing at most `max_bytes` per text part.
    #[must_use]
    pub const fn new(max_bytes: usize) -> Self {
        Self {
            max_bytes,
            spiller: None,
            secrets: RedactedSecrets::empty(),
        }
    }

    /// Creates an output spill hook persisting oversized text parts through `spiller`.
    #[must_use]
    pub const fn with_spiller(max_bytes: usize, spiller: LocalArtifactSpiller) -> Self {
        Self {
            max_bytes,
            spiller: Some(spiller),
            secrets: RedactedSecrets::empty(),
        }
    }

    /// Installs secret values scrubbed in-memory prior to any spill-to-disk write.
    #[must_use]
    pub fn with_redacted_secrets(mut self, secrets: RedactedSecrets) -> Self {
        self.secrets = secrets;
        self
    }
}

impl PostExecuteHook for OutputSpillPostHook {
    fn after_execute<'a>(
        &'a self,
        ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        mut output: ToolExecutionOutput,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            // Defense in depth: ensure no configured secret ever hits spilled disk artifacts.
            redact_output(&mut output, &self.secrets);

            let parts = std::mem::take(&mut output.parts);
            let mut next_parts = Vec::with_capacity(parts.len());
            for (idx, part) in parts.into_iter().enumerate() {
                match part {
                    ToolResultPart::Text { text } if text.len() > self.max_bytes => {
                        spill_or_truncate_text(
                            ctx,
                            idx,
                            &text,
                            self.max_bytes,
                            self.spiller.as_ref(),
                            output.redacted,
                            &mut output.audit_summary,
                            &mut next_parts,
                        );
                    }
                    other => next_parts.push(other),
                }
            }
            output.parts = next_parts;
            Ok(output)
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn spill_or_truncate_text(
    ctx: &ToolCallContext,
    part_idx: usize,
    text: &str,
    max_bytes: usize,
    spiller: Option<&LocalArtifactSpiller>,
    redacted: bool,
    audit_summary: &mut Option<String>,
    out_parts: &mut Vec<ToolResultPart>,
) {
    if let Some(spiller) = spiller {
        match spiller.spill_text(ctx, part_idx, text, redacted) {
            Ok(ev) => {
                let preview = truncate_head_tail_utf8(
                    text,
                    max_bytes,
                    |omitted_bytes, omitted_lines| {
                        format!(
                            "...[omitted {omitted_bytes} bytes ({omitted_lines} lines); full output ({} bytes) spilled to {} (digest {})]...",
                            text.len(),
                            ev.locator,
                            ev.digest
                        )
                    },
                );
                out_parts.push(ToolResultPart::text(preview.preview));
                out_parts.push(ToolResultPart::evidence(ev));
                return;
            }
            Err(err) => {
                let warn = format!("spill_failed: {err}");
                match audit_summary {
                    Some(existing) if !existing.trim().is_empty() => {
                        existing.push_str("; ");
                        existing.push_str(&warn);
                    }
                    slot => *slot = Some(warn),
                }
            }
        }
    }

    let preview = truncate_head_tail_utf8(text, max_bytes, |omitted_bytes, omitted_lines| {
        format!("...[output truncated: omitted {omitted_bytes} bytes ({omitted_lines} lines)]...")
    });
    out_parts.push(ToolResultPart::text(preview.preview));
}

/// Post-execution hook redacting known secrets from tool outputs before disk spilling or logging.
#[derive(Clone)]
pub struct SecretRedactionPostHook {
    secrets: RedactedSecrets,
}

impl fmt::Debug for SecretRedactionPostHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRedactionPostHook")
            .field("secrets", &self.secrets)
            .finish()
    }
}

impl SecretRedactionPostHook {
    /// Creates a post-hook scrubbing all configured secret substrings.
    #[must_use]
    pub const fn new(secrets: RedactedSecrets) -> Self {
        Self { secrets }
    }
}

impl PostExecuteHook for SecretRedactionPostHook {
    fn after_execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        _request: &'a ToolExecutionRequest,
        mut output: ToolExecutionOutput,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            redact_output(&mut output, &self.secrets);
            Ok(output)
        })
    }
}

fn redact_output(output: &mut ToolExecutionOutput, secrets: &RedactedSecrets) -> bool {
    if secrets.as_slices().is_empty() {
        return false;
    }
    let mut changed = false;
    for part in &mut output.parts {
        if let ToolResultPart::Text { text } = part {
            changed |= scrub_text(text, secrets);
        }
    }
    if let Some(summary) = &mut output.audit_summary {
        changed |= scrub_text(summary, secrets);
    }
    if let Some(metadata) = &mut output.metadata {
        changed |= scrub_json_value(metadata, secrets);
    }
    output.redacted |= changed;
    changed
}

fn scrub_text(text: &mut String, secrets: &RedactedSecrets) -> bool {
    let mut changed = false;
    for secret in secrets.as_slices() {
        if !secret.is_empty() && text.contains(secret.as_str()) {
            *text = text.replace(secret.as_str(), "[REDACTED]");
            changed = true;
        }
    }
    changed
}

fn scrub_json_value(value: &mut Value, secrets: &RedactedSecrets) -> bool {
    let mut changed = false;
    match value {
        Value::String(s) => changed |= scrub_text(s, secrets),
        Value::Array(items) => {
            for item in items {
                changed |= scrub_json_value(item, secrets);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                changed |= scrub_json_value(val, secrets);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
    changed
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_tools::EffectClass;
    use hameo_tools::EffectDeclaration;
    use hameo_tools::GuardDecision;
    use hameo_tools::MonotonicGuard;
    use hameo_tools::PostExecuteHook;
    use hameo_tools::SandboxMode;
    use hameo_tools::ToolCallContext;
    use hameo_tools::ToolExecutionOutput;
    use hameo_tools::ToolExecutionRequest;
    use hameo_tools::ToolResultPart;
    use hameo_tools::ToolSpec;
    use serde_json::json;

    use super::MutatingToolApprovalHook;
    use super::OutputSpillPostHook;
    use super::SandboxMonotonicGuard;
    use super::SecretRedactionPostHook;
    use crate::config::RedactedSecrets;
    use crate::os_sandbox::NetworkAccess;
    use crate::sandbox::LocalSandboxPolicy;
    use crate::spill::LocalArtifactSpiller;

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
    fn sandbox_guard_blocks_mutations_in_read_only_and_escapes() {
        let policy = Arc::new(LocalSandboxPolicy::new(
            SandboxMode::ReadOnly,
            PathBuf::from("/tmp/ws"),
        ));
        let guard = SandboxMonotonicGuard::new(policy);

        let write_spec = ToolSpec {
            name: "write_file".to_owned(),
            description: "write".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace:write".to_owned(),
                requires_idempotency_key: true,
            },
            strict: None,
        };
        let call_id = ToolCallId::generate();
        let ctx = sample_ctx(&call_id);
        let req = ToolExecutionRequest {
            call_id,
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "a.txt"}),
        };
        assert!(matches!(
            guard.check(&ctx, &req, &write_spec).expect("check"),
            GuardDecision::Deny { .. }
        ));
    }

    #[test]
    fn post_hooks_redact_secrets_and_spill_with_head_tail_and_evidence_ref() {
        let call_id = ToolCallId::generate();
        let ctx = sample_ctx(&call_id);
        let req = ToolExecutionRequest {
            call_id,
            tool_name: "read_file".to_owned(),
            arguments: json!({"path": "a.txt"}),
        };
        let secrets = RedactedSecrets::from_raw(["sk-live-secret".to_owned()]);
        let redactor = SecretRedactionPostHook::new(secrets.clone());

        let raw = ToolExecutionOutput::text(
            "HEAD:你好 token=sk-live-secret\nmiddle-payload-line-1\nmiddle-payload-line-2\nTAIL:完成",
        )
        .with_audit_summary("read sk-live-secret from a.txt")
        .with_metadata(json!({ "nested": ["ok", "val=sk-live-secret"] }));

        let redacted = block_on(redactor.after_execute(&ctx, &req, raw)).expect("redact");
        assert!(redacted.redacted);
        assert!(redacted.has_redacted_evidence());
        assert!(!redacted.text_content().contains("sk-live-secret"));
        assert!(redacted.text_content().contains("[REDACTED]"));
        assert!(
            !redacted
                .audit_summary
                .as_deref()
                .expect("summary")
                .contains("sk-live-secret")
        );
        assert!(
            !redacted
                .metadata
                .as_ref()
                .expect("metadata")
                .to_string()
                .contains("sk-live-secret")
        );

        let in_mem = OutputSpillPostHook::new(28);
        let truncated =
            block_on(in_mem.after_execute(&ctx, &req, redacted)).expect("in-memory head+tail");
        assert_eq!(truncated.parts.len(), 1);
        let truncated_text = truncated.text_content();
        assert!(truncated_text.starts_with("HEAD:"));
        assert!(truncated_text.contains("...[output truncated: omitted "));
        assert!(truncated_text.ends_with("TAIL:完成"));

        // Spilling hook scrubs secrets before disk write even if called standalone.
        let spill_root =
            std::env::temp_dir().join(format!("hameo-hook-spill-{}", SessionId::generate()));
        let spiller = LocalArtifactSpiller::new(&spill_root).expect("spiller");
        let spill_hook =
            OutputSpillPostHook::with_spiller(32, spiller).with_redacted_secrets(secrets);
        let unredacted_big = ToolExecutionOutput::text(
            "HEAD_START token=sk-live-secret\nmiddle line A\nmiddle line B\nmiddle line C\nTAIL_END",
        );
        let spilled =
            block_on(spill_hook.after_execute(&ctx, &req, unredacted_big)).expect("spill hook");
        assert!(spilled.redacted);
        assert_eq!(spilled.parts.len(), 2);
        let preview = match &spilled.parts[0] {
            ToolResultPart::Text { text } => text,
            other => panic!("expected text preview, got {other:?}"),
        };
        assert!(preview.starts_with("HEAD_START"));
        assert!(preview.contains("spilled to "));
        assert!(preview.ends_with("TAIL_END"));
        let ev = match &spilled.parts[1] {
            ToolResultPart::Evidence(ev) => ev,
            other => panic!("expected EvidenceRef part, got {other:?}"),
        };
        assert!(ev.redacted);
        assert!(ev.byte_len.is_some());

        let disk_contents = fs::read_to_string(&ev.locator).expect("read spilled file");
        assert!(!disk_contents.contains("sk-live-secret"));
        assert!(disk_contents.contains("[REDACTED]"));
        assert!(disk_contents.contains("middle line B"));

        let _ = fs::remove_dir_all(&spill_root);
    }

    #[test]
    fn guard_blocks_patch_escapes_protected_git_subpaths_and_denied_network() {
        use hameo_tools::PreExecuteDecision;
        use hameo_tools::PreExecuteHook;

        let policy = Arc::new(LocalSandboxPolicy::new(
            SandboxMode::WorkspaceWrite,
            PathBuf::from("/tmp/ws"),
        ));
        let guard = SandboxMonotonicGuard::new(Arc::clone(&policy));
        let patch_spec = ToolSpec {
            name: "apply_patch".to_owned(),
            description: "patch".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace:fs:write".to_owned(),
                requires_idempotency_key: true,
            },
            strict: None,
        };
        let call_id = ToolCallId::generate();
        let ctx = sample_ctx(&call_id);

        let escape_req = ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_name: "apply_patch".to_owned(),
            arguments: json!({
                "operations": [
                    { "action": "create", "path": "ok.txt", "content": "hi" },
                    { "action": "move", "path": "ok.txt", "new_path": "../escape.txt" }
                ]
            }),
        };
        assert!(matches!(
            guard.check(&ctx, &escape_req, &patch_spec).expect("check"),
            GuardDecision::Deny { .. }
        ));

        let git_hook_req = ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_name: "apply_patch".to_owned(),
            arguments: json!({
                "operations": [
                    { "action": "create", "path": ".git/hooks/pre-commit", "content": "#!/bin/sh" }
                ]
            }),
        };
        assert!(matches!(
            guard
                .check(&ctx, &git_hook_req, &patch_spec)
                .expect("check"),
            GuardDecision::Deny { .. }
        ));

        let hook = MutatingToolApprovalHook;
        let approval_req = ToolExecutionRequest {
            call_id: call_id.clone(),
            tool_name: "apply_patch".to_owned(),
            arguments: json!({
                "operations": [
                    { "action": "create", "path": "a.rs", "content": "" },
                    { "action": "move", "path": "b.rs", "new_path": "c.rs" }
                ]
            }),
        };
        let pre = block_on(hook.before_execute(&ctx, &approval_req, &patch_spec)).expect("pre");
        match pre {
            PreExecuteDecision::Ask { prompt } => {
                assert!(prompt.contains("2 operation(s)"));
                assert!(prompt.contains("create a.rs"));
                assert!(prompt.contains("move b.rs -> c.rs"));
            }
            other => panic!("expected Ask, got {other:?}"),
        }

        // Network tool blocked unless network access is Allowed AND SandboxMode permits it.
        let web_spec = ToolSpec {
            name: "web_fetch".to_owned(),
            description: "fetch".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::ReadOnly,
                resource_scope: "network:http:read".to_owned(),
                requires_idempotency_key: false,
            },
            strict: None,
        };
        let web_req = ToolExecutionRequest {
            call_id,
            tool_name: "web_fetch".to_owned(),
            arguments: json!({ "url": "https://example.com" }),
        };
        assert!(matches!(
            guard.check(&ctx, &web_req, &web_spec).expect("net denied"),
            GuardDecision::Deny { .. }
        ));

        let allowed_guard = SandboxMonotonicGuard::new(Arc::clone(&policy))
            .with_network_access(NetworkAccess::Allowed);
        assert_eq!(
            allowed_guard
                .check(&ctx, &web_req, &web_spec)
                .expect("net allowed"),
            GuardDecision::Abstain
        );

        let restricted_policy = Arc::new(LocalSandboxPolicy::new(
            SandboxMode::RestrictedNetwork,
            PathBuf::from("/tmp/ws"),
        ));
        let restricted_guard = SandboxMonotonicGuard::new(restricted_policy)
            .with_network_access(NetworkAccess::Allowed);
        assert!(matches!(
            restricted_guard
                .check(&ctx, &web_req, &web_spec)
                .expect("restricted clamps network"),
            GuardDecision::Deny { .. }
        ));
    }

    #[test]
    fn local_pipeline_respects_approval_modes_and_enforces_sandbox_guard_even_in_full_auto() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use hameo_protocol::BoxFuture;
        use hameo_tools::ApprovalDecision;
        use hameo_tools::ApprovalDecisionSource;
        use hameo_tools::ApprovalGrantStore;
        use hameo_tools::ApprovalMode;
        use hameo_tools::ApprovalProvider;
        use hameo_tools::ApprovalRequest;
        use hameo_tools::CapabilityError;
        use hameo_tools::PipelineDisposition;

        use crate::config::LocalEnvRequest;
        use crate::tools::build_local_pipeline_with_approval;

        struct CountingApprover {
            calls: AtomicUsize,
            decision: ApprovalDecision,
        }
        impl ApprovalProvider for CountingApprover {
            fn request_approval<'a>(
                &'a self,
                _req: &'a ApprovalRequest,
            ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(std::future::ready(Ok(self.decision.clone())))
            }
        }

        let ws = std::env::temp_dir().join(format!("hameo-local-appr-{}", SessionId::generate()));
        fs::create_dir_all(&ws).expect("create ws");
        let spec_env = LocalEnvRequest::for_workspace(&ws)
            .resolve()
            .expect("resolve local env");

        let write_spec = ToolSpec {
            name: "write_file".to_owned(),
            description: "write".to_owned(),
            parameters_schema: json!({"type": "object"}),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace:fs:write".to_owned(),
                requires_idempotency_key: true,
            },
            strict: None,
        };
        let call_id = ToolCallId::generate();
        let ctx = sample_ctx(&call_id);
        let inside_req = ToolExecutionRequest {
            call_id,
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "ok.txt"}),
        };
        let escape_req = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": "../escape.txt"}),
        };
        let git_hook_req = ToolExecutionRequest {
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            arguments: json!({"path": ".git/hooks/pre-commit"}),
        };

        // AutoEdit allows workspace-scoped write without calling approver,
        // and still blocks escapes & .git/hooks via SandboxMonotonicGuard!
        let approver = Arc::new(CountingApprover {
            calls: AtomicUsize::new(0),
            decision: ApprovalDecision::AllowOnce,
        });
        let auto_edit = build_local_pipeline_with_approval(
            &spec_env,
            ApprovalMode::AutoEdit,
            Some(approver.clone()),
            Arc::new(ApprovalGrantStore::new()),
        );
        let ok = block_on(auto_edit.evaluate_admission_with_audit(&ctx, &inside_req, &write_spec))
            .expect("auto_edit inside");
        assert_eq!(ok.disposition, PipelineDisposition::Proceed);
        assert_eq!(approver.calls.load(Ordering::SeqCst), 0);

        let blocked_hook =
            block_on(auto_edit.evaluate_admission_with_audit(&ctx, &git_hook_req, &write_spec))
                .expect("auto_edit git hook");
        assert!(matches!(
            blocked_hook.disposition,
            PipelineDisposition::Denied { .. }
        ));

        // FullAuto still cannot bypass SandboxMonotonicGuard on path escapes or ReadOnly sandbox!
        let full_auto = build_local_pipeline_with_approval(
            &spec_env,
            ApprovalMode::FullAuto,
            Some(approver.clone()),
            Arc::new(ApprovalGrantStore::new()),
        );
        let full_escape =
            block_on(full_auto.evaluate_admission_with_audit(&ctx, &escape_req, &write_spec))
                .expect("full_auto escape");
        assert!(matches!(
            full_escape.disposition,
            PipelineDisposition::Denied { .. }
        ));
        assert_eq!(
            full_escape.approval_audit.as_ref().map(|a| a.source),
            Some(ApprovalDecisionSource::PolicyAuto)
        );

        let mut ro_req = LocalEnvRequest::for_workspace(&ws);
        ro_req.sandbox_mode = SandboxMode::ReadOnly;
        let ro_env = ro_req.resolve().expect("resolve ro env");
        let full_auto_ro_sandbox = build_local_pipeline_with_approval(
            &ro_env,
            ApprovalMode::FullAuto,
            Some(approver),
            Arc::new(ApprovalGrantStore::new()),
        );
        let ro_blocked = block_on(full_auto_ro_sandbox.evaluate_admission_with_audit(
            &ctx,
            &inside_req,
            &write_spec,
        ))
        .expect("full_auto in ro sandbox");
        assert!(matches!(
            ro_blocked.disposition,
            PipelineDisposition::Denied { .. }
        ));

        let _ = fs::remove_dir_all(&ws);
    }
}
