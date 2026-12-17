use std::collections::BTreeMap;
use std::collections::BTreeSet;

use hameo_protocol::ApprovalMode;
use hameo_protocol::SessionId;
use hameo_protocol::TurnId;
use hameo_session::InstructionSourceKind;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::VisibilityScope;
use serde::Deserialize;
use serde::Serialize;

use crate::curator::ContextError;

/// Canonical SHA-256 digest of empty content, used when an existing instruction source is cleared.
pub const EMPTY_SHA256_DIGEST: &str =
    "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

/// Turn-scoped runtime metadata supplied to [`InstructionProvider::load_instructions`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InstructionLoadContext<'a> {
    pub session_id: &'a SessionId,
    pub turn_id: &'a TurnId,
    pub approval_mode: ApprovalMode,
    pub now_ms: u64,
}

/// Single resolved instruction item ready for deterministic diffing and session logging.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedInstruction {
    pub source_kind: InstructionSourceKind,
    pub source_locator: String,
    pub digest: String,
    pub content: String,
    pub order_index: u32,
    #[serde(default)]
    pub redacted: bool,
}

/// Environment-agnostic seam supplying ordered system, project, and environment instructions.
pub trait InstructionProvider: Send + Sync {
    /// Loads the active instruction items for the given turn context.
    ///
    /// # Errors
    /// Returns [`ContextError`] if reading or resolving instruction sources fails.
    fn load_instructions(
        &self,
        ctx: &InstructionLoadContext<'_>,
    ) -> Result<Vec<LoadedInstruction>, ContextError>;
}

/// Deterministic in-memory [`InstructionProvider`] for embedded callers and offline tests.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StaticInstructionProvider {
    items: Vec<LoadedInstruction>,
}

impl StaticInstructionProvider {
    /// Constructs a static instruction provider returning `items`.
    #[must_use]
    pub const fn new(items: Vec<LoadedInstruction>) -> Self {
        Self { items }
    }
}

impl InstructionProvider for StaticInstructionProvider {
    fn load_instructions(
        &self,
        _ctx: &InstructionLoadContext<'_>,
    ) -> Result<Vec<LoadedInstruction>, ContextError> {
        Ok(self.items.clone())
    }
}

/// Computes the minimal set of [`LoadedInstruction`] changes relative to prior session events.
///
/// Only non-`AuditOnly` [`SessionEventPayload::InstructionLoaded`] records contribute to the
/// previously active state. Unchanged entries are omitted; removed non-empty sources emit a
/// clearing instruction with empty `content` and [`EMPTY_SHA256_DIGEST`].
#[must_use]
pub fn diff_instructions_against_events(
    events: &[SessionEventEnvelope],
    mut loaded: Vec<LoadedInstruction>,
) -> Vec<LoadedInstruction> {
    let mut active: BTreeMap<(InstructionSourceKind, String), (String, String, u32)> =
        BTreeMap::new();
    for event in events {
        if event.visibility == VisibilityScope::AuditOnly {
            continue;
        }
        if let SessionEventPayload::InstructionLoaded {
            source_kind,
            source_locator,
            digest,
            content,
            order_index,
        } = &event.payload
        {
            active.insert(
                (*source_kind, source_locator.clone()),
                (digest.clone(), content.clone(), *order_index),
            );
        }
    }

    loaded.sort_by(|a, b| {
        a.source_kind
            .cmp(&b.source_kind)
            .then_with(|| a.order_index.cmp(&b.order_index))
            .then_with(|| a.source_locator.cmp(&b.source_locator))
    });

    let mut last_idx_by_key: BTreeMap<(InstructionSourceKind, String), usize> = BTreeMap::new();
    for (idx, item) in loaded.iter().enumerate() {
        last_idx_by_key.insert((item.source_kind, item.source_locator.clone()), idx);
    }

    let mut deduped = Vec::with_capacity(last_idx_by_key.len());
    for (idx, item) in loaded.into_iter().enumerate() {
        if last_idx_by_key.get(&(item.source_kind, item.source_locator.clone())) == Some(&idx) {
            deduped.push(item);
        }
    }

    let mut present_keys: BTreeSet<(InstructionSourceKind, String)> = BTreeSet::new();
    let mut changes = Vec::new();
    for item in deduped {
        let key = (item.source_kind, item.source_locator.clone());
        present_keys.insert(key.clone());
        let changed = match active.get(&key) {
            None => true,
            Some((prev_digest, prev_content, prev_order)) => {
                prev_digest != &item.digest
                    || *prev_order != item.order_index
                    || prev_content != &item.content
            }
        };
        if changed {
            changes.push(item);
        }
    }

    for ((source_kind, source_locator), (_prev_digest, prev_content, prev_order)) in active {
        if !prev_content.is_empty()
            && !present_keys.contains(&(source_kind, source_locator.clone()))
        {
            changes.push(LoadedInstruction {
                source_kind,
                source_locator,
                digest: EMPTY_SHA256_DIGEST.to_owned(),
                content: String::new(),
                order_index: prev_order,
                redacted: false,
            });
        }
    }

    changes
}

#[cfg(test)]
mod tests {
    use hameo_protocol::ApprovalMode;
    use hameo_protocol::EventSeq;
    use hameo_protocol::SessionId;
    use hameo_protocol::TurnId;
    use hameo_session::InstructionSourceKind;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;

    use super::EMPTY_SHA256_DIGEST;
    use super::InstructionLoadContext;
    use super::InstructionProvider;
    use super::LoadedInstruction;
    use super::StaticInstructionProvider;
    use super::diff_instructions_against_events;

    fn instr_event(seq: u64, item: &LoadedInstruction) -> SessionEventEnvelope {
        SessionEventEnvelope {
            seq: EventSeq::new(seq),
            timestamp_ms: seq + 1,
            schema_version: SchemaVersion::CURRENT,
            visibility: if item.redacted {
                VisibilityScope::RedactedEvidence
            } else {
                VisibilityScope::ModelEligible
            },
            ignorable: false,
            payload: SessionEventPayload::InstructionLoaded {
                source_kind: item.source_kind,
                source_locator: item.source_locator.clone(),
                digest: item.digest.clone(),
                content: item.content.clone(),
                order_index: item.order_index,
            },
        }
    }

    #[test]
    fn static_provider_and_diff_detect_initial_unchanged_modified_reordered_and_cleared() {
        let sys = LoadedInstruction {
            source_kind: InstructionSourceKind::SystemPrompt,
            source_locator: "config:system_prompt".to_owned(),
            digest: "sha256:sys1".to_owned(),
            content: "Be precise.".to_owned(),
            order_index: 0,
            redacted: false,
        };
        let proj = LoadedInstruction {
            source_kind: InstructionSourceKind::ProjectFile,
            source_locator: "/repo/AGENTS.md".to_owned(),
            digest: "sha256:proj1".to_owned(),
            content: "Run cargo test.".to_owned(),
            order_index: 1,
            redacted: false,
        };
        let env = LoadedInstruction {
            source_kind: InstructionSourceKind::Environment,
            source_locator: "runtime:environment".to_owned(),
            digest: "sha256:env1".to_owned(),
            content: "cwd=/repo".to_owned(),
            order_index: 2,
            redacted: false,
        };

        // Out-of-order provider output must be sorted deterministically by diff.
        let provider = StaticInstructionProvider::new(vec![env.clone(), proj.clone(), sys.clone()]);
        let sid = SessionId::generate();
        let tid = TurnId::generate();
        let ctx = InstructionLoadContext {
            session_id: &sid,
            turn_id: &tid,
            approval_mode: ApprovalMode::Ask,
            now_ms: 1000,
        };
        let initial_loaded = provider.load_instructions(&ctx).expect("load static");
        let initial_diff = diff_instructions_against_events(&[], initial_loaded);
        assert_eq!(initial_diff, vec![sys.clone(), proj.clone(), env.clone()]);

        let events = vec![
            instr_event(0, &sys),
            instr_event(1, &proj),
            instr_event(2, &env),
        ];

        // Identical instructions produce no changes.
        assert!(
            diff_instructions_against_events(&events, vec![sys.clone(), proj.clone(), env.clone()])
                .is_empty()
        );

        // Modifying one project file and changing order_index of env emits only those two.
        let mut proj_v2 = proj;
        proj_v2.digest = "sha256:proj2".to_owned();
        proj_v2.content = "Run just verify.".to_owned();
        let mut env_reordered = env;
        env_reordered.order_index = 5;

        let changed = diff_instructions_against_events(
            &events,
            vec![sys.clone(), proj_v2.clone(), env_reordered.clone()],
        );
        assert_eq!(changed, vec![proj_v2.clone(), env_reordered.clone()]);

        // Removing the project file emits a clearing entry for it.
        let mut events_v2 = events;
        events_v2.push(instr_event(3, &proj_v2));
        events_v2.push(instr_event(4, &env_reordered));

        let cleared = diff_instructions_against_events(&events_v2, vec![sys, env_reordered]);
        assert_eq!(
            cleared,
            vec![LoadedInstruction {
                source_kind: InstructionSourceKind::ProjectFile,
                source_locator: "/repo/AGENTS.md".to_owned(),
                digest: EMPTY_SHA256_DIGEST.to_owned(),
                content: String::new(),
                order_index: 1,
                redacted: false,
            }]
        );
    }
}
