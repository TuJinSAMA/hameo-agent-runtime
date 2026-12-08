use std::collections::BTreeMap;

use hameo_protocol::EffectId;
use hameo_protocol::TurnId;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionProjection;

use crate::effect::EffectRecord;
use crate::effect::EffectTransitionError;

/// Pure event-sourced projection reconstructing [`EffectRecord`] ledgers from a session log.
#[derive(Debug, Default)]
pub struct EffectLedgerProjection {
    filter_turn: Option<TurnId>,
    records: Vec<EffectRecord>,
    index_by_id: BTreeMap<EffectId, usize>,
    error: Option<EffectTransitionError>,
}

impl EffectLedgerProjection {
    /// Projects all effects across every turn in the session log.
    #[must_use]
    pub fn all() -> Self {
        Self::default()
    }

    /// Projects only effects belonging to `turn_id`.
    #[must_use]
    pub fn for_turn(turn_id: TurnId) -> Self {
        Self {
            filter_turn: Some(turn_id),
            ..Self::default()
        }
    }

    fn matches_turn(&self, turn_id: &TurnId) -> bool {
        self.filter_turn
            .as_ref()
            .is_none_or(|expected| expected == turn_id)
    }
}

impl SessionProjection for EffectLedgerProjection {
    type Output = Result<Vec<EffectRecord>, EffectTransitionError>;

    fn apply(&mut self, event: &SessionEventEnvelope) {
        if self.error.is_some() {
            return;
        }

        match &event.payload {
            SessionEventPayload::EffectPrepared {
                turn_id,
                effect_id,
                call_id,
                declaration,
                idempotency_key,
                ..
            } => {
                if !self.matches_turn(turn_id) {
                    return;
                }
                if self.index_by_id.contains_key(effect_id) {
                    self.error = Some(EffectTransitionError::DuplicateEffectId(effect_id.clone()));
                    return;
                }
                match EffectRecord::prepare(
                    effect_id.clone(),
                    call_id.clone(),
                    declaration.clone(),
                    idempotency_key.clone(),
                ) {
                    Ok(record) => {
                        let idx = self.records.len();
                        self.index_by_id.insert(effect_id.clone(), idx);
                        self.records.push(record);
                    }
                    Err(err) => self.error = Some(err),
                }
            }
            SessionEventPayload::EffectTransitioned {
                turn_id,
                effect_id,
                state,
                evidence_note,
                ..
            } => {
                if !self.matches_turn(turn_id) {
                    return;
                }
                let Some(&idx) = self.index_by_id.get(effect_id) else {
                    self.error = Some(EffectTransitionError::UnknownEffectId(effect_id.clone()));
                    return;
                };
                if let Err(err) = self.records[idx].transition_to(*state, evidence_note.clone()) {
                    self.error = Some(err);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> Self::Output {
        match self.error {
            Some(err) => Err(err),
            None => Ok(self.records),
        }
    }
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EffectId;
    use hameo_protocol::EffectState;
    use hameo_protocol::EventSeq;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;
    use hameo_session::project_events;

    use super::EffectLedgerProjection;
    use crate::effect::EffectTransitionError;

    fn envelope(seq: u64, payload: SessionEventPayload) -> SessionEventEnvelope {
        SessionEventEnvelope {
            seq: EventSeq::new(seq),
            timestamp_ms: seq + 1,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::AuditOnly,
            ignorable: false,
            payload,
        }
    }

    #[test]
    fn reconstructs_per_turn_effect_ledger() {
        let turn_a = TurnId::generate();
        let turn_b = TurnId::generate();
        let step_a = StepId::generate();
        let step_b = StepId::generate();
        let eff_a = EffectId::generate();
        let eff_b = EffectId::generate();
        let call_a = ToolCallId::generate();
        let call_b = ToolCallId::generate();

        let decl = EffectDeclaration {
            effect_class: EffectClass::ReadOnly,
            resource_scope: "fs:read".to_owned(),
            requires_idempotency_key: false,
        };

        let events = vec![
            envelope(
                0,
                SessionEventPayload::EffectPrepared {
                    turn_id: turn_a.clone(),
                    step_id: step_a,
                    effect_id: eff_a.clone(),
                    call_id: call_a.clone(),
                    declaration: decl.clone(),
                    idempotency_key: None,
                },
            ),
            envelope(
                1,
                SessionEventPayload::EffectTransitioned {
                    turn_id: turn_a.clone(),
                    effect_id: eff_a.clone(),
                    call_id: call_a,
                    state: EffectState::Dispatched,
                    evidence_note: None,
                },
            ),
            envelope(
                2,
                SessionEventPayload::EffectPrepared {
                    turn_id: turn_b,
                    step_id: step_b,
                    effect_id: eff_b,
                    call_id: call_b,
                    declaration: decl,
                    idempotency_key: None,
                },
            ),
        ];

        let turn_a_effects = project_events(&events, EffectLedgerProjection::for_turn(turn_a))
            .expect("project turn a");
        assert_eq!(turn_a_effects.len(), 1);
        assert_eq!(turn_a_effects[0].effect_id(), &eff_a);
        assert_eq!(turn_a_effects[0].state(), EffectState::Dispatched);

        let all_effects =
            project_events(&events, EffectLedgerProjection::all()).expect("project all");
        assert_eq!(all_effects.len(), 2);
    }

    #[test]
    fn rejects_invalid_transition_during_replay() {
        let turn = TurnId::generate();
        let eff = EffectId::generate();
        let call = ToolCallId::generate();

        let events = vec![
            envelope(
                0,
                SessionEventPayload::EffectPrepared {
                    turn_id: turn.clone(),
                    step_id: StepId::generate(),
                    effect_id: eff.clone(),
                    call_id: call.clone(),
                    declaration: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "fs:read".to_owned(),
                        requires_idempotency_key: false,
                    },
                    idempotency_key: None,
                },
            ),
            envelope(
                1,
                SessionEventPayload::EffectTransitioned {
                    turn_id: turn.clone(),
                    effect_id: eff,
                    call_id: call,
                    state: EffectState::Succeeded,
                    evidence_note: None,
                },
            ),
        ];

        let res = project_events(&events, EffectLedgerProjection::for_turn(turn));
        assert_eq!(
            res,
            Err(EffectTransitionError::InvalidTransition {
                from: EffectState::Prepared,
                to: EffectState::Succeeded,
            })
        );
    }
}
