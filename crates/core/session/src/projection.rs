use std::collections::BTreeMap;

use hameo_llm::TokenUsage;
use hameo_protocol::EffectDeclaration;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::EventSeq;
use hameo_protocol::ToolCallId;
use hameo_protocol::TurnId;
use hameo_protocol::TurnState;

use crate::event::SessionEventEnvelope;
use crate::event::SessionEventPayload;

/// Deterministic fold over an ordered slice of session events.
pub trait SessionProjection {
    /// Resulting projected state.
    type Output;

    /// Incorporates a single committed session event in sequence order.
    fn apply(&mut self, event: &SessionEventEnvelope);

    /// Finalizes the projection and yields the computed output.
    fn finish(self) -> Self::Output;
}

/// Folds `events` sequentially through `projection` and returns the result.
pub fn project_events<P: SessionProjection>(
    events: &[SessionEventEnvelope],
    mut projection: P,
) -> P::Output {
    for event in events {
        projection.apply(event);
    }
    projection.finish()
}

/// Summary of an unsettled effect reconstructed from a persisted session log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsettledEffectSummary {
    pub turn_id: TurnId,
    pub effect_id: EffectId,
    pub call_id: ToolCallId,
    pub tool_name: String,
    pub state: EffectState,
    pub declaration: EffectDeclaration,
}

/// Aggregate metadata, token usage, and unsettled effects projected for one session.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SessionSummary {
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub event_count: u64,
    pub head_seq: Option<EventSeq>,
    pub turn_count: u32,
    pub last_turn_id: Option<TurnId>,
    pub last_turn_state: Option<TurnState>,
    pub usage: TokenUsage,
    pub unsettled_effects: Vec<UnsettledEffectSummary>,
}

/// Event-sourced projection summarizing metadata, token usage, and unsettled effects.
#[derive(Debug, Default)]
pub struct SessionSummaryProjection {
    created_at_ms: Option<u64>,
    updated_at_ms: u64,
    event_count: u64,
    head_seq: Option<EventSeq>,
    turn_count: u32,
    last_turn_id: Option<TurnId>,
    last_turn_state: Option<TurnState>,
    usage: TokenUsage,
    tool_names_by_call: BTreeMap<ToolCallId, String>,
    effect_order: Vec<EffectId>,
    effects: BTreeMap<EffectId, UnsettledEffectSummary>,
}

impl SessionSummaryProjection {
    /// Creates an empty [`SessionSummaryProjection`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SessionProjection for SessionSummaryProjection {
    type Output = SessionSummary;

    fn apply(&mut self, event: &SessionEventEnvelope) {
        if self.created_at_ms.is_none() {
            self.created_at_ms = Some(event.timestamp_ms);
        }
        self.updated_at_ms = event.timestamp_ms;
        self.event_count = self.event_count.saturating_add(1);
        self.head_seq = Some(event.seq);

        match &event.payload {
            SessionEventPayload::TurnStarted { turn_id } => {
                self.turn_count = self.turn_count.saturating_add(1);
                self.last_turn_id = Some(turn_id.clone());
                self.last_turn_state = Some(TurnState::Idle);
            }
            SessionEventPayload::TurnStateChanged { turn_id, to, .. } => {
                self.last_turn_id = Some(turn_id.clone());
                self.last_turn_state = Some(*to);
            }
            SessionEventPayload::TurnEnded {
                turn_id,
                final_state,
                ..
            } => {
                self.last_turn_id = Some(turn_id.clone());
                self.last_turn_state = Some(*final_state);
            }
            SessionEventPayload::AssistantOutput { usage: Some(u), .. } => {
                self.usage.accumulate(u);
            }
            SessionEventPayload::ToolCalled { call_id, name, .. } => {
                self.tool_names_by_call
                    .insert(call_id.clone(), name.clone());
            }
            SessionEventPayload::EffectPrepared {
                turn_id,
                effect_id,
                call_id,
                declaration,
                ..
            } => {
                let tool_name = self
                    .tool_names_by_call
                    .get(call_id)
                    .cloned()
                    .unwrap_or_default();
                if !self.effects.contains_key(effect_id) {
                    self.effect_order.push(effect_id.clone());
                }
                self.effects.insert(
                    effect_id.clone(),
                    UnsettledEffectSummary {
                        turn_id: turn_id.clone(),
                        effect_id: effect_id.clone(),
                        call_id: call_id.clone(),
                        tool_name,
                        state: EffectState::Prepared,
                        declaration: declaration.clone(),
                    },
                );
            }
            SessionEventPayload::EffectTransitioned {
                effect_id, state, ..
            } => {
                if let Some(entry) = self.effects.get_mut(effect_id) {
                    entry.state = *state;
                }
            }
            _ => {}
        }
    }

    fn finish(mut self) -> Self::Output {
        let mut unsettled_effects = Vec::new();
        for effect_id in self.effect_order {
            if let Some(entry) = self.effects.remove(&effect_id)
                && !entry.state.is_settled()
            {
                unsettled_effects.push(entry);
            }
        }
        SessionSummary {
            created_at_ms: self.created_at_ms.unwrap_or(0),
            updated_at_ms: self.updated_at_ms,
            event_count: self.event_count,
            head_seq: self.head_seq,
            turn_count: self.turn_count,
            last_turn_id: self.last_turn_id,
            last_turn_state: self.last_turn_state,
            usage: self.usage,
            unsettled_effects,
        }
    }
}

#[cfg(test)]
mod tests {
    use hameo_llm::FinishReason;
    use hameo_llm::Message;
    use hameo_llm::Role;
    use hameo_llm::TokenUsage;
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EffectId;
    use hameo_protocol::EffectState;
    use hameo_protocol::EventSeq;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::TurnState;

    use super::SessionSummary;
    use super::SessionSummaryProjection;
    use super::project_events;
    use crate::event::SchemaVersion;
    use crate::event::SessionEventEnvelope;
    use crate::event::SessionEventPayload;
    use crate::event::VisibilityScope;

    fn env(seq: u64, ts: u64, payload: SessionEventPayload) -> SessionEventEnvelope {
        SessionEventEnvelope {
            seq: EventSeq::new(seq),
            timestamp_ms: ts,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload,
        }
    }

    #[test]
    fn summarizes_empty_session() {
        let summary = project_events(&[], SessionSummaryProjection::new());
        assert_eq!(summary, SessionSummary::default());
    }

    #[test]
    fn summarizes_multi_turn_usage_state_and_unsettled_effects() {
        let sid = SessionId::generate();
        let t1 = TurnId::generate();
        let t2 = TurnId::generate();
        let s1 = StepId::generate();
        let s2 = StepId::generate();
        let c1 = ToolCallId::new("call-1").expect("call-1");
        let c2 = ToolCallId::new("call-2").expect("call-2");
        let e1 = EffectId::generate();
        let e2 = EffectId::generate();

        let events = vec![
            env(
                0,
                100,
                SessionEventPayload::SessionCreated {
                    session_id: sid,
                    approval_mode: None,
                },
            ),
            env(
                1,
                110,
                SessionEventPayload::TurnStarted {
                    turn_id: t1.clone(),
                },
            ),
            env(
                2,
                120,
                SessionEventPayload::TurnStateChanged {
                    turn_id: t1.clone(),
                    from: TurnState::Idle,
                    to: TurnState::Running,
                    reason: "start".to_owned(),
                },
            ),
            env(
                3,
                130,
                SessionEventPayload::AssistantOutput {
                    turn_id: t1.clone(),
                    step_id: s1.clone(),
                    message: Message::text(Role::Assistant, "calling tool"),
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: Some(TokenUsage {
                        input_tokens: 50,
                        output_tokens: 20,
                        cached_input_tokens: Some(10),
                    }),
                    finish_reason: FinishReason::ToolCalls,
                },
            ),
            env(
                4,
                140,
                SessionEventPayload::ToolCalled {
                    turn_id: t1.clone(),
                    step_id: s1.clone(),
                    call_id: c1.clone(),
                    name: "read_file".to_owned(),
                    arguments_json: "{}".to_owned(),
                },
            ),
            env(
                5,
                150,
                SessionEventPayload::EffectPrepared {
                    turn_id: t1.clone(),
                    step_id: s1,
                    effect_id: e1.clone(),
                    call_id: c1.clone(),
                    declaration: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "workspace:read".to_owned(),
                        requires_idempotency_key: false,
                    },
                    idempotency_key: None,
                },
            ),
            env(
                6,
                160,
                SessionEventPayload::EffectTransitioned {
                    turn_id: t1.clone(),
                    effect_id: e1,
                    call_id: c1,
                    state: EffectState::Succeeded,
                    evidence_note: None,
                },
            ),
            env(
                7,
                170,
                SessionEventPayload::TurnEnded {
                    turn_id: t1,
                    final_state: TurnState::VerifiedComplete,
                    reason: "ok".to_owned(),
                    terminal: None,
                    steps_executed: Some(1),
                    verification_attempts: Some(0),
                    usage: None,
                },
            ),
            env(
                8,
                200,
                SessionEventPayload::TurnStarted {
                    turn_id: t2.clone(),
                },
            ),
            env(
                9,
                210,
                SessionEventPayload::AssistantOutput {
                    turn_id: t2.clone(),
                    step_id: s2.clone(),
                    message: Message::text(Role::Assistant, "external call"),
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: Some(TokenUsage {
                        input_tokens: 80,
                        output_tokens: 30,
                        cached_input_tokens: Some(5),
                    }),
                    finish_reason: FinishReason::ToolCalls,
                },
            ),
            env(
                10,
                220,
                SessionEventPayload::ToolCalled {
                    turn_id: t2.clone(),
                    step_id: s2.clone(),
                    call_id: c2.clone(),
                    name: "deploy_webhook".to_owned(),
                    arguments_json: "{}".to_owned(),
                },
            ),
            env(
                11,
                230,
                SessionEventPayload::EffectPrepared {
                    turn_id: t2.clone(),
                    step_id: s2,
                    effect_id: e2.clone(),
                    call_id: c2.clone(),
                    declaration: EffectDeclaration {
                        effect_class: EffectClass::NonIdempotentExternal,
                        resource_scope: "external:webhook".to_owned(),
                        requires_idempotency_key: true,
                    },
                    idempotency_key: None,
                },
            ),
            env(
                12,
                240,
                SessionEventPayload::EffectTransitioned {
                    turn_id: t2.clone(),
                    effect_id: e2.clone(),
                    call_id: c2,
                    state: EffectState::Dispatched,
                    evidence_note: None,
                },
            ),
            env(
                13,
                250,
                SessionEventPayload::TurnStateChanged {
                    turn_id: t2.clone(),
                    from: TurnState::Running,
                    to: TurnState::AwaitingReconcile,
                    reason: "crashed".to_owned(),
                },
            ),
        ];

        let summary = project_events(&events, SessionSummaryProjection::new());
        assert_eq!(summary.created_at_ms, 100);
        assert_eq!(summary.updated_at_ms, 250);
        assert_eq!(summary.event_count, 14);
        assert_eq!(summary.head_seq, Some(EventSeq::new(13)));
        assert_eq!(summary.turn_count, 2);
        assert_eq!(summary.last_turn_id, Some(t2.clone()));
        assert_eq!(summary.last_turn_state, Some(TurnState::AwaitingReconcile));
        assert_eq!(
            summary.usage,
            TokenUsage {
                input_tokens: 130,
                output_tokens: 50,
                cached_input_tokens: Some(15),
            }
        );
        assert_eq!(summary.unsettled_effects.len(), 1);
        assert_eq!(summary.unsettled_effects[0].effect_id, e2);
        assert_eq!(summary.unsettled_effects[0].turn_id, t2);
        assert_eq!(summary.unsettled_effects[0].tool_name, "deploy_webhook");
        assert_eq!(summary.unsettled_effects[0].state, EffectState::Dispatched);
    }
}
