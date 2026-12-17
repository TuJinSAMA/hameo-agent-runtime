//! Projection of engine observer callbacks into protocol v1 `session/event` notifications.

use hameo_core::TurnObserver;
use hameo_llm::StreamChunk;
use hameo_protocol::SessionId;
use hameo_protocol::StepId;
use hameo_protocol::TurnId;
use hameo_protocol::wire::v1::KnownSessionEventNotification;
use hameo_protocol::wire::v1::KnownStreamDelta;
use hameo_protocol::wire::v1::WireSessionEvent;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_protocol::wire::v1::WireSessionEventPayload;
use hameo_protocol::wire::v1::WireVisibilityScope;
use hameo_protocol::wire::v1::methods;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::VisibilityScope;
use serde::Deserialize;
use serde_json::Map;
use serde_json::Value;

use crate::transport::ClientPeer;

/// [`TurnObserver`] forwarding persisted events and transient stream deltas of one session
/// to the connected client.
///
/// Persisted events are forwarded in the order the engine appends them, so notifications
/// carry strictly increasing, gap-free `seq` values for the session.
pub(crate) struct SessionEventForwarder {
    session_id: SessionId,
    peer: ClientPeer,
}

impl SessionEventForwarder {
    pub(crate) const fn new(session_id: SessionId, peer: ClientPeer) -> Self {
        Self { session_id, peer }
    }

    /// Sends one persisted event as a `persisted` notification.
    pub(crate) fn forward_persisted(&self, envelope: &SessionEventEnvelope) {
        self.send(KnownSessionEventNotification::Persisted {
            session_id: self.session_id.clone(),
            event: wire_event(envelope),
        });
    }

    fn send(&self, notification: KnownSessionEventNotification) {
        let notification = WireSessionEventNotification::from(notification);
        let _ = self
            .peer
            .send_notification(methods::SESSION_EVENT, &notification);
    }
}

impl TurnObserver for SessionEventForwarder {
    fn on_stream_chunk(&self, turn_id: &TurnId, step_id: &StepId, chunk: &StreamChunk) {
        if !self.peer.accepts_stream_deltas() {
            return;
        }
        let Some(delta) = stream_delta(chunk) else {
            return;
        };
        self.send(KnownSessionEventNotification::StreamDelta {
            session_id: self.session_id.clone(),
            turn_id: turn_id.clone(),
            step_id: step_id.clone(),
            delta: delta.into(),
        });
    }

    fn on_stream_invalidated(
        &self,
        turn_id: &TurnId,
        step_id: &StepId,
        attempt: u32,
        reason: &str,
    ) {
        if !self.peer.accepts_stream_deltas() {
            return;
        }
        self.send(KnownSessionEventNotification::StreamInvalidated {
            session_id: self.session_id.clone(),
            turn_id: turn_id.clone(),
            step_id: step_id.clone(),
            attempt,
            reason: reason.to_owned(),
        });
    }

    fn on_event_persisted(&self, event: &SessionEventEnvelope) {
        self.forward_persisted(event);
    }
}

/// Converts a persisted domain envelope into its protocol v1 wire form.
///
/// Domain-only fields without a v1 representation (provider call specs, reasoning
/// metadata, model identity, effort-change content parts) are dropped; the remaining payload
/// matches the persisted event field for field. A payload that still fails to decode is sent
/// as an `Unknown` event so clients can skip it instead of losing the `seq`.
pub(crate) fn wire_event(envelope: &SessionEventEnvelope) -> WireSessionEvent {
    WireSessionEvent {
        seq: envelope.seq,
        timestamp_ms: envelope.timestamp_ms,
        schema_version: envelope.schema_version.0,
        visibility: wire_visibility(envelope.visibility),
        ignorable: envelope.ignorable,
        payload: wire_payload(&envelope.payload),
    }
}

const fn wire_visibility(visibility: VisibilityScope) -> WireVisibilityScope {
    match visibility {
        VisibilityScope::ModelEligible => WireVisibilityScope::ModelEligible,
        VisibilityScope::AuditOnly => WireVisibilityScope::AuditOnly,
        VisibilityScope::RedactedEvidence => WireVisibilityScope::RedactedEvidence,
    }
}

fn wire_payload(payload: &SessionEventPayload) -> WireSessionEventPayload {
    let mut value = match serde_json::to_value(payload) {
        Ok(value) => value,
        Err(err) => {
            tracing::error!(error = %err, "failed to encode persisted session event payload");
            return WireSessionEventPayload::Unknown {
                event_type: "unencodable".to_owned(),
                payload: Map::new(),
            };
        }
    };
    normalize_payload(&mut value);
    match WireSessionEventPayload::deserialize(&value) {
        Ok(payload) => payload,
        Err(err) => {
            let mut map = match value {
                Value::Object(map) => map,
                _ => Map::new(),
            };
            let event_type = map
                .remove("type")
                .and_then(|tag| tag.as_str().map(str::to_owned))
                .unwrap_or_else(|| "unknown".to_owned());
            tracing::warn!(event_type, error = %err, "session event has no protocol v1 form");
            WireSessionEventPayload::Unknown {
                event_type,
                payload: map,
            }
        }
    }
}

fn normalize_payload(value: &mut Value) {
    if let Some(map) = value.as_object_mut() {
        match map.get("type").and_then(Value::as_str) {
            Some("model_request_dispatched") => {
                if let Some(Value::Object(call_spec)) = map.remove("call_spec") {
                    for key in ["provider_id", "model"] {
                        if let Some(field) = call_spec.get(key) {
                            map.insert(key.to_owned(), field.clone());
                        }
                    }
                }
                map.remove("cross_model_reasoning");
                map.remove("reasoning_message_count");
            }
            Some("assistant_output") => {
                map.remove("reasoning_meta");
                map.remove("origin");
            }
            Some("reasoning_effort_changed") => {
                map.remove("origin");
            }
            Some("session_created") => {
                map.remove("approval_mode");
            }
            _ => {}
        }
    }
    strip_domain_only_parts(value);
}

fn strip_domain_only_parts(value: &mut Value) {
    match value {
        Value::Object(map) => {
            if map.get("kind").and_then(Value::as_str) == Some("reasoning") {
                map.remove("meta");
            }
            if let Some(Value::Array(parts)) = map.get_mut("parts") {
                parts.retain(|part| {
                    part.get("kind").and_then(Value::as_str) != Some("effort_change")
                });
            }
            for child in map.values_mut() {
                strip_domain_only_parts(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                strip_domain_only_parts(item);
            }
        }
        _ => {}
    }
}

fn stream_delta(chunk: &StreamChunk) -> Option<KnownStreamDelta> {
    match chunk {
        StreamChunk::TextDelta { delta } => Some(KnownStreamDelta::Text {
            delta: delta.clone(),
        }),
        StreamChunk::ReasoningDelta { delta } => Some(KnownStreamDelta::Reasoning {
            delta: delta.clone(),
        }),
        StreamChunk::RefusalDelta { delta } => Some(KnownStreamDelta::Refusal {
            delta: delta.clone(),
        }),
        StreamChunk::ToolCallDelta {
            call_id,
            name,
            arguments_delta,
        } => Some(KnownStreamDelta::ToolCall {
            call_id: call_id.clone(),
            name: name.clone(),
            arguments_delta: arguments_delta.clone(),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use hameo_llm::ContentPart;
    use hameo_llm::FinishReason;
    use hameo_llm::Message;
    use hameo_llm::ModelCallSpec;
    use hameo_llm::ReasoningEffort;
    use hameo_llm::Role;
    use hameo_protocol::EventSeq;
    use hameo_protocol::StepId;
    use hameo_protocol::TurnId;
    use hameo_protocol::wire::v1::KnownSessionEventPayload;
    use hameo_protocol::wire::v1::WireContentPart;
    use hameo_protocol::wire::v1::WireSessionEventPayload;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;

    use super::wire_event;

    fn envelope(seq: u64, payload: SessionEventPayload) -> SessionEventEnvelope {
        SessionEventEnvelope {
            seq: EventSeq::new(seq),
            timestamp_ms: 7,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::ModelEligible,
            ignorable: false,
            payload,
        }
    }

    #[test]
    fn maps_domain_only_fields_into_known_wire_payloads() {
        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let dispatched = wire_event(&envelope(
            3,
            SessionEventPayload::ModelRequestDispatched {
                turn_id: turn_id.clone(),
                step_id: step_id.clone(),
                call_spec: Box::new(ModelCallSpec {
                    provider_id: "mock".to_owned(),
                    protocol_family: None,
                    model: "mock-model".to_owned(),
                    max_output_tokens: 64,
                    options: hameo_llm::ModelCallOptions::default(),
                }),
                message_count: 2,
                tool_names: vec!["read_file".to_owned()],
                cross_model_reasoning: None,
                reasoning_message_count: Some(1),
            },
        ));
        assert_eq!(dispatched.seq, EventSeq::new(3));
        match dispatched.payload {
            WireSessionEventPayload::Known(known) => match *known {
                KnownSessionEventPayload::ModelRequestDispatched {
                    provider_id, model, ..
                } => {
                    assert_eq!(provider_id, "mock");
                    assert_eq!(model, "mock-model");
                }
                other => panic!("unexpected payload: {other:?}"),
            },
            other => panic!("expected known payload: {other:?}"),
        }

        let output = wire_event(&envelope(
            4,
            SessionEventPayload::AssistantOutput {
                turn_id,
                step_id,
                message: Message {
                    role: Role::Assistant,
                    parts: vec![
                        ContentPart::Reasoning {
                            text: "think".to_owned(),
                            meta: None,
                        },
                        ContentPart::EffortChange {
                            previous: None,
                            effort: Some(ReasoningEffort::High),
                        },
                        ContentPart::Text {
                            text: "done".to_owned(),
                        },
                    ],
                },
                reasoning: Some("think".to_owned()),
                reasoning_meta: None,
                origin: None,
                refusal: None,
                provider_response_id: None,
                usage: None,
                finish_reason: FinishReason::Stop,
            },
        ));
        match output.payload {
            WireSessionEventPayload::Known(known) => match *known {
                KnownSessionEventPayload::AssistantOutput { message, .. } => {
                    assert_eq!(
                        message.parts,
                        vec![
                            WireContentPart::Reasoning {
                                text: "think".to_owned()
                            },
                            WireContentPart::Text {
                                text: "done".to_owned()
                            },
                        ]
                    );
                }
                other => panic!("unexpected payload: {other:?}"),
            },
            other => panic!("expected known payload: {other:?}"),
        }
    }
}
