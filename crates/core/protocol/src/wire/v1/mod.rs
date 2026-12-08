//! Wire protocol v1 contracts for stdio JSON-RPC 2.0 communication.

mod approval;
mod error;
mod events;
mod handshake;
mod session;
mod turn;

pub use approval::ApprovalRequestParams;
pub use approval::ApprovalRequestResult;
pub use approval::InputRequestParams;
pub use approval::InputRequestResult;
pub use approval::WireApprovalDecision;
pub use approval::WireApprovalDecisionSource;
pub use approval::WireApprovalMode;
pub use approval::WireApprovalScope;
pub use error::ALL_ERROR_CODES;
pub use error::APPLICATION_ERROR_MAX;
pub use error::APPLICATION_ERROR_MIN;
pub use error::WireErrorData;
pub use error::error_data_from_protocol;
pub use error::json_rpc_code;
pub use error::rpc_error_from_protocol;
pub use error::rpc_error_with_data;
pub use events::KnownSessionEventNotification;
pub use events::KnownSessionEventPayload;
pub use events::KnownStreamDelta;
pub use events::WireContentPart;
pub use events::WireEvidenceRef;
pub use events::WireFinishReason;
pub use events::WireInstructionSourceKind;
pub use events::WireMessage;
pub use events::WireRole;
pub use events::WireSessionEvent;
pub use events::WireSessionEventNotification;
pub use events::WireSessionEventPayload;
pub use events::WireStreamDelta;
pub use events::WireTokenUsage;
pub use events::WireToolResultPart;
pub use events::WireTurnTerminal;
pub use events::WireUserInputSource;
pub use events::WireVerificationFinding;
pub use events::WireVisibilityScope;
pub use handshake::ClientCapabilities;
pub use handshake::ClientInfo;
pub use handshake::InitializeParams;
pub use handshake::InitializeResult;
pub use handshake::PROTOCOL_MAJOR_V1;
pub use handshake::PROTOCOL_MINOR_V1;
pub use handshake::PROTOCOL_VERSION_V1;
pub use handshake::ParsedProtocolVersion;
pub use handshake::PingParams;
pub use handshake::PingResult;
pub use handshake::ServerCapabilities;
pub use handshake::ServerInfo;
pub use handshake::negotiate_v1;
pub use session::SessionCreateParams;
pub use session::SessionCreateResult;
pub use session::SessionListParams;
pub use session::SessionListResult;
pub use session::SessionLoadParams;
pub use session::SessionLoadResult;
pub use session::WireSessionSummary;
pub use session::WireUnsettledEffectSummary;
pub use turn::EffectResolveParams;
pub use turn::EffectResolveResult;
pub use turn::TurnInterruptParams;
pub use turn::TurnInterruptResult;
pub use turn::TurnReconcileParams;
pub use turn::TurnReconcileResult;
pub use turn::TurnResumeParams;
pub use turn::TurnResumeResult;
pub use turn::TurnStartParams;
pub use turn::TurnStartResult;
pub use turn::TurnSteerParams;
pub use turn::TurnSteerResult;
pub use turn::WireModelOverride;
pub use turn::WireReconcileItem;

/// Canonical JSON-RPC 2.0 method names defined by protocol v1.
pub mod methods {
    /// Client -> Server handshake and capability negotiation (must be the first request).
    pub const RUNTIME_INITIALIZE: &str = "runtime/initialize";
    /// Client -> Server liveness ping.
    pub const RUNTIME_PING: &str = "runtime/ping";
    /// Client -> Server create a new durable session.
    pub const SESSION_CREATE: &str = "session/create";
    /// Client -> Server list known persisted sessions.
    pub const SESSION_LIST: &str = "session/list";
    /// Client -> Server load a persisted session and optionally replay events from `from_seq`.
    pub const SESSION_LOAD: &str = "session/load";
    /// Client -> Server start a new turn on a session.
    pub const TURN_START: &str = "turn/start";
    /// Client -> Server cancel an in-flight turn.
    pub const TURN_INTERRUPT: &str = "turn/interrupt";
    /// Client -> Server inject user steering input at the next step boundary of a running turn.
    pub const TURN_STEER: &str = "turn/steer";
    /// Client -> Server run automated reconciliation for unsettled effects on a paused turn.
    pub const TURN_RECONCILE: &str = "turn/reconcile";
    /// Client -> Server submit a manual decision for an unsettled effect.
    pub const EFFECT_RESOLVE: &str = "effect/resolve";
    /// Client -> Server resume a paused turn once all effects have settled.
    pub const TURN_RESUME: &str = "turn/resume";

    /// Server -> Client notification carrying persisted events, stream deltas, or invalidations.
    pub const SESSION_EVENT: &str = "session/event";

    /// Server -> Client request asking for human/host tool approval.
    pub const APPROVAL_REQUEST: &str = "approval/request";
    /// Server -> Client request asking for user/host input.
    pub const INPUT_REQUEST: &str = "input/request";
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::Value;
    use serde_json::json;

    use super::*;
    use crate::EffectClass;
    use crate::EffectDeclaration;
    use crate::EffectId;
    use crate::EffectState;
    use crate::ErrorCode;
    use crate::EventSeq;
    use crate::IdempotencyKey;
    use crate::ProtocolError;
    use crate::ReconcileOutcome;
    use crate::SessionId;
    use crate::StepId;
    use crate::ToolCallId;
    use crate::TurnId;
    use crate::TurnState;
    use crate::VerificationVerdict;

    fn sample_message(role: WireRole, text: &str) -> WireMessage {
        WireMessage {
            role,
            parts: vec![WireContentPart::Text {
                text: text.to_owned(),
            }],
        }
    }

    fn sample_effect_decl() -> EffectDeclaration {
        EffectDeclaration {
            effect_class: EffectClass::NonIdempotentExternal,
            resource_scope: "external://webhook".to_owned(),
            requires_idempotency_key: true,
        }
    }

    #[test]
    fn negotiates_v1_protocol_versions() {
        assert_eq!(negotiate_v1("1.0"), Ok("1.0".to_owned()));
        assert_eq!(negotiate_v1("1.4"), Ok("1.0".to_owned()));

        let major_mismatch = negotiate_v1("2.0").expect_err("major 2 rejected");
        assert_eq!(major_mismatch.code(), ErrorCode::UnsupportedProtocolVersion);

        let zero_mismatch = negotiate_v1("0.9").expect_err("major 0 rejected");
        assert_eq!(zero_mismatch.code(), ErrorCode::UnsupportedProtocolVersion);

        for invalid in ["", "1", "v1.0", "1.0.0", "1.-1", "+1.0"] {
            let err = negotiate_v1(invalid).expect_err("malformed version rejected");
            assert_eq!(err.code(), ErrorCode::InvalidInput);
        }
        let _ = ProtocolError::SequenceOverflow;
    }

    #[test]
    fn round_trips_all_14_method_and_request_payloads_and_ignores_unknown_fields() {
        let sid = SessionId::new("sess-1").expect("sid");
        let tid = TurnId::new("turn-1").expect("tid");
        let stid = StepId::new("step-1").expect("stid");
        let cid = ToolCallId::new("call-1").expect("cid");
        let eid = EffectId::new("eff-1").expect("eid");

        let init_json = r#"{
            "client": { "name": "hameo-cli", "version": "0.1.0", "future_client_tag": true },
            "protocol_version": "1.0",
            "capabilities": {
                "supports_approval_requests": true,
                "supports_input_requests": true,
                "supports_stream_deltas": true,
                "future_cap": "ignored"
            },
            "extra_top_level": 123
        }"#;
        let init: InitializeParams =
            serde_json::from_str(init_json).expect("decode InitializeParams with unknown fields");
        assert_eq!(init.client.name, "hameo-cli");

        let init_res = InitializeResult {
            server: ServerInfo {
                name: "hameo-server".to_owned(),
                version: "0.1.0".to_owned(),
            },
            protocol_version: PROTOCOL_VERSION_V1.to_owned(),
            capabilities: ServerCapabilities {
                protocol_families: vec![
                    "openai_responses".to_owned(),
                    "openai_chat_completions".to_owned(),
                    "anthropic_messages".to_owned(),
                ],
                transports: vec!["stdio".to_owned()],
                supports_approval_modes: vec![
                    WireApprovalMode::ReadOnly,
                    WireApprovalMode::Ask,
                    WireApprovalMode::AutoEdit,
                    WireApprovalMode::FullAuto,
                ],
                supports_steer: true,
                supports_reconcile: true,
                supports_resume: true,
                supports_session_replay: true,
                verification_first: true,
                effect_first: true,
            },
        };
        let encoded = serde_json::to_string(&init_res).expect("encode InitializeResult");
        assert_eq!(
            serde_json::from_str::<InitializeResult>(&encoded).expect("decode InitializeResult"),
            init_res
        );

        let ping_p: PingParams = serde_json::from_str(r#"{"unknown":1}"#).expect("ping params");
        assert_eq!(ping_p, PingParams {});
        let ping_r = PingResult {
            status: "ok".to_owned(),
            protocol_version: "1.0".to_owned(),
            server_version: "0.1.0".to_owned(),
        };
        assert_eq!(
            serde_json::from_value::<PingResult>(
                serde_json::to_value(&ping_r).expect("val ping_r")
            )
            .expect("dec ping_r"),
            ping_r
        );

        let sc_p = SessionCreateParams {
            session_id: Some(sid.clone()),
            title: Some("fix bug".to_owned()),
            approval_mode: Some(WireApprovalMode::AutoEdit),
        };
        assert_eq!(
            serde_json::from_value::<SessionCreateParams>(
                serde_json::to_value(&sc_p).expect("val sc_p")
            )
            .expect("dec sc_p"),
            sc_p
        );
        let sc_r = SessionCreateResult {
            session_id: sid.clone(),
            created_at_ms: 1_700_000_000_000,
            approval_mode: WireApprovalMode::AutoEdit,
        };
        assert_eq!(
            serde_json::from_value::<SessionCreateResult>(
                serde_json::to_value(&sc_r).expect("val sc_r")
            )
            .expect("dec sc_r"),
            sc_r
        );

        let sl_p = SessionListParams { limit: Some(20) };
        let summary = WireSessionSummary {
            session_id: sid.clone(),
            title: Some("fix bug".to_owned()),
            created_at_ms: 100,
            updated_at_ms: 200,
            event_count: 5,
            turn_count: 1,
            last_turn_state: Some(TurnState::VerifiedComplete),
            usage: WireTokenUsage {
                input_tokens: 10,
                output_tokens: 20,
                cached_input_tokens: Some(4),
            },
        };
        let sl_r = SessionListResult {
            sessions: vec![summary.clone()],
        };
        assert_eq!(
            serde_json::from_value::<SessionListParams>(serde_json::to_value(sl_p).expect("slp"))
                .expect("dec slp"),
            sl_p
        );
        assert_eq!(
            serde_json::from_value::<SessionListResult>(serde_json::to_value(&sl_r).expect("slr"))
                .expect("dec slr"),
            sl_r
        );

        let load_p = SessionLoadParams {
            session_id: sid.clone(),
            from_seq: Some(EventSeq::new(2)),
        };
        let load_r = SessionLoadResult {
            session: summary,
            head_seq: Some(EventSeq::new(4)),
            replayed_count: 3,
            active_turn_id: Some(tid.clone()),
            unsettled_effects: vec![WireUnsettledEffectSummary {
                turn_id: tid.clone(),
                effect_id: eid.clone(),
                call_id: cid.clone(),
                tool_name: "deploy".to_owned(),
                state: EffectState::UnknownOutcome,
                declaration: sample_effect_decl(),
            }],
        };
        assert_eq!(
            serde_json::from_value::<SessionLoadParams>(
                serde_json::to_value(&load_p).expect("load_p")
            )
            .expect("dec load_p"),
            load_p
        );
        assert_eq!(
            serde_json::from_value::<SessionLoadResult>(
                serde_json::to_value(&load_r).expect("load_r")
            )
            .expect("dec load_r"),
            load_r
        );

        let ts_p = TurnStartParams {
            session_id: sid.clone(),
            turn_id: Some(tid.clone()),
            input: vec![WireContentPart::Text {
                text: "hello".to_owned(),
            }],
            approval_mode: Some(WireApprovalMode::Ask),
            model_override: Some(WireModelOverride {
                provider_id: Some("openai".to_owned()),
                model: Some("gpt-5".to_owned()),
                reasoning_effort: Some("high".to_owned()),
            }),
        };
        let ts_r = TurnStartResult {
            session_id: sid.clone(),
            turn_id: tid.clone(),
        };
        assert_eq!(
            serde_json::from_value::<TurnStartParams>(serde_json::to_value(&ts_p).expect("tsp"))
                .expect("dec tsp"),
            ts_p
        );
        assert_eq!(
            serde_json::from_value::<TurnStartResult>(serde_json::to_value(&ts_r).expect("tsr"))
                .expect("dec tsr"),
            ts_r
        );

        let ti_p = TurnInterruptParams {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            reason: Some("user cancelled".to_owned()),
        };
        let ti_r = TurnInterruptResult {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            accepted: true,
        };
        assert_eq!(
            serde_json::from_value::<TurnInterruptParams>(
                serde_json::to_value(&ti_p).expect("tip")
            )
            .expect("dec tip"),
            ti_p
        );
        assert_eq!(
            serde_json::from_value::<TurnInterruptResult>(
                serde_json::to_value(&ti_r).expect("tir")
            )
            .expect("dec tir"),
            ti_r
        );

        let st_p = TurnSteerParams {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            input: vec![WireContentPart::Text {
                text: "focus on tests".to_owned(),
            }],
        };
        let st_r = TurnSteerResult {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            accepted: true,
        };
        assert_eq!(
            serde_json::from_value::<TurnSteerParams>(serde_json::to_value(&st_p).expect("stp"))
                .expect("dec stp"),
            st_p
        );
        assert_eq!(
            serde_json::from_value::<TurnSteerResult>(serde_json::to_value(&st_r).expect("str"))
                .expect("dec str"),
            st_r
        );

        let rec_p = TurnReconcileParams {
            session_id: sid.clone(),
            turn_id: tid.clone(),
        };
        let rec_r = TurnReconcileResult {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            items: vec![WireReconcileItem {
                effect_id: eid.clone(),
                call_id: cid.clone(),
                outcome: ReconcileOutcome::RequiresManualReview {
                    evidence: "timeout".to_owned(),
                },
                resulting_state: EffectState::UnknownOutcome,
            }],
            all_settled: false,
        };
        assert_eq!(
            serde_json::from_value::<TurnReconcileParams>(
                serde_json::to_value(&rec_p).expect("recp")
            )
            .expect("dec recp"),
            rec_p
        );
        assert_eq!(
            serde_json::from_value::<TurnReconcileResult>(
                serde_json::to_value(&rec_r).expect("recr")
            )
            .expect("dec recr"),
            rec_r
        );

        let res_p = EffectResolveParams {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            effect_id: eid,
            outcome: ReconcileOutcome::ConfirmedSucceeded {
                summary: "confirmed".to_owned(),
            },
        };
        let res_r = EffectResolveResult {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            effect_id: EffectId::new("eff-1").expect("eid"),
            resulting_state: EffectState::Succeeded,
            all_settled: true,
        };
        assert_eq!(
            serde_json::from_value::<EffectResolveParams>(
                serde_json::to_value(&res_p).expect("resp")
            )
            .expect("dec resp"),
            res_p
        );
        assert_eq!(
            serde_json::from_value::<EffectResolveResult>(
                serde_json::to_value(&res_r).expect("resr")
            )
            .expect("dec resr"),
            res_r
        );

        let rsm_p = TurnResumeParams {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            approval_mode: None,
            model_override: None,
        };
        let rsm_r = TurnResumeResult {
            session_id: sid.clone(),
            turn_id: tid.clone(),
        };
        assert_eq!(
            serde_json::from_value::<TurnResumeParams>(serde_json::to_value(&rsm_p).expect("rsmp"))
                .expect("dec rsmp"),
            rsm_p
        );
        assert_eq!(
            serde_json::from_value::<TurnResumeResult>(serde_json::to_value(&rsm_r).expect("rsmr"))
                .expect("dec rsmr"),
            rsm_r
        );

        let appr_p = ApprovalRequestParams {
            session_id: sid.clone(),
            turn_id: tid.clone(),
            step_id: stid.clone(),
            call_id: cid,
            tool_name: "write_file".to_owned(),
            summary: "write src/lib.rs".to_owned(),
            effect: sample_effect_decl(),
            suggested_scope: Some(WireApprovalScope {
                tool_name: "write_file".to_owned(),
                path_prefix: Some("src/".to_owned()),
                command_prefix: None,
            }),
            timeout_ms: Some(30_000),
        };
        assert_eq!(
            serde_json::from_value::<ApprovalRequestParams>(
                serde_json::to_value(&appr_p).expect("apprp")
            )
            .expect("dec apprp"),
            appr_p
        );
        for decision in [
            WireApprovalDecision::AllowOnce,
            WireApprovalDecision::AllowSession,
            WireApprovalDecision::AllowScope {
                scope: WireApprovalScope {
                    tool_name: "run_command".to_owned(),
                    path_prefix: None,
                    command_prefix: Some("cargo test".to_owned()),
                },
            },
            WireApprovalDecision::Deny {
                reason: Some("unsafe".to_owned()),
            },
        ] {
            let v = serde_json::to_value(&decision).expect("val dec");
            assert!(v.is_object(), "approval decision must serialize as object");
            assert_eq!(
                serde_json::from_value::<ApprovalRequestResult>(v).expect("dec approval"),
                decision
            );
        }

        let inp_p = InputRequestParams {
            session_id: sid,
            turn_id: tid,
            step_id: Some(stid),
            request_id: "req-input-1".to_owned(),
            prompt: "Confirm deployment target?".to_owned(),
            choices: vec!["staging".to_owned(), "prod".to_owned()],
            sensitive: false,
            timeout_ms: Some(60_000),
        };
        assert_eq!(
            serde_json::from_value::<InputRequestParams>(
                serde_json::to_value(&inp_p).expect("inpp")
            )
            .expect("dec inpp"),
            inp_p
        );
        for res in [
            InputRequestResult::Submitted {
                value: "staging".to_owned(),
            },
            InputRequestResult::Cancelled {
                reason: Some("eof".to_owned()),
            },
        ] {
            let v = serde_json::to_value(&res).expect("val inpr");
            assert_eq!(
                serde_json::from_value::<InputRequestResult>(v).expect("dec inpr"),
                res
            );
        }
    }

    #[test]
    fn round_trips_all_23_known_events_and_6_terminals() {
        let sid = SessionId::new("sess-ev").expect("sid");
        let tid = TurnId::new("turn-ev").expect("tid");
        let stid = StepId::new("step-ev").expect("stid");
        let cid = ToolCallId::new("call-ev").expect("cid");
        let eid = EffectId::new("eff-ev").expect("eid");
        let ikey = IdempotencyKey::new("idem-1").expect("ikey");

        let terminals = [
            WireTurnTerminal::VerifiedComplete {
                message: Some(sample_message(WireRole::Assistant, "done")),
            },
            WireTurnTerminal::AwaitingReconcile {
                unsettled_effect_ids: vec![eid.clone()],
            },
            WireTurnTerminal::VerificationFailed {
                summary: "failed".to_owned(),
                findings: vec![WireVerificationFinding {
                    verifier_id: "tests".to_owned(),
                    verdict: VerificationVerdict::Failed,
                    message: "1 failed".to_owned(),
                    evidence: Some("exit 1".to_owned()),
                }],
            },
            WireTurnTerminal::Interrupted {
                reason: "sigint".to_owned(),
            },
            WireTurnTerminal::Failed {
                reason: "provider error".to_owned(),
                error: Some(WireErrorData {
                    code: ErrorCode::ProviderFailure,
                    kind: crate::FailureKind::Retryable,
                    details: None,
                }),
            },
            WireTurnTerminal::MaxStepsReached { steps_executed: 32 },
        ];
        for terminal in &terminals {
            let encoded = serde_json::to_string(terminal).expect("encode terminal");
            let decoded: WireTurnTerminal =
                serde_json::from_str(&encoded).expect("decode terminal");
            assert_eq!(&decoded, terminal);
        }

        let payloads = vec![
            KnownSessionEventPayload::SessionCreated {
                session_id: sid.clone(),
            },
            KnownSessionEventPayload::TurnStarted {
                turn_id: tid.clone(),
            },
            KnownSessionEventPayload::TurnStateChanged {
                turn_id: tid.clone(),
                from: TurnState::Idle,
                to: TurnState::Running,
                reason: "started".to_owned(),
            },
            KnownSessionEventPayload::TurnEnded {
                turn_id: tid.clone(),
                final_state: TurnState::VerifiedComplete,
                reason: "verified".to_owned(),
                terminal: Some(terminals[0].clone()),
                steps_executed: Some(2),
                verification_attempts: Some(1),
                usage: Some(WireTokenUsage {
                    input_tokens: 100,
                    output_tokens: 50,
                    cached_input_tokens: Some(10),
                }),
            },
            KnownSessionEventPayload::StepStarted {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                step_index: 1,
            },
            KnownSessionEventPayload::StepEnded {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                step_index: 1,
            },
            KnownSessionEventPayload::UserInput {
                message: sample_message(WireRole::User, "hi"),
                turn_id: Some(tid.clone()),
                source: Some(WireUserInputSource::Initial),
            },
            KnownSessionEventPayload::ModelRequestDispatched {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                provider_id: "openai".to_owned(),
                model: "gpt-5".to_owned(),
                message_count: 3,
                tool_names: vec!["read_file".to_owned()],
            },
            KnownSessionEventPayload::AssistantOutput {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                message: sample_message(WireRole::Assistant, "ok"),
                reasoning: Some("thought".to_owned()),
                refusal: None,
                provider_response_id: Some("resp_1".to_owned()),
                usage: Some(WireTokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cached_input_tokens: None,
                }),
                finish_reason: WireFinishReason::Stop,
            },
            KnownSessionEventPayload::ReasoningEffortChanged {
                turn_id: Some(tid.clone()),
                previous: Some("medium".to_owned()),
                effort: Some("high".to_owned()),
            },
            KnownSessionEventPayload::ToolCalled {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                call_id: cid.clone(),
                name: "read_file".to_owned(),
                arguments_json: "{\"path\":\"README.md\"}".to_owned(),
            },
            KnownSessionEventPayload::ToolSettled {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                call_id: cid.clone(),
                content: String::new(),
                parts: vec![
                    WireToolResultPart::Text {
                        text: "ok".to_owned(),
                    },
                    WireToolResultPart::Evidence(WireEvidenceRef {
                        digest: "sha256:abc".to_owned(),
                        locator: "/tmp/spill.txt".to_owned(),
                        media_type: "text/plain".to_owned(),
                        redacted: true,
                        byte_len: Some(256),
                    }),
                ],
                is_error: false,
            },
            KnownSessionEventPayload::EffectPrepared {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                effect_id: eid.clone(),
                call_id: cid.clone(),
                declaration: sample_effect_decl(),
                idempotency_key: Some(ikey),
            },
            KnownSessionEventPayload::EffectTransitioned {
                turn_id: tid.clone(),
                effect_id: eid,
                call_id: cid.clone(),
                state: EffectState::Succeeded,
                evidence_note: Some("done".to_owned()),
            },
            KnownSessionEventPayload::VerificationRecorded {
                turn_id: tid.clone(),
                verdict: VerificationVerdict::Passed,
                summary: "all checks green".to_owned(),
            },
            KnownSessionEventPayload::VerificationFeedback {
                turn_id: tid.clone(),
                message: sample_message(WireRole::Developer, "fix lint"),
            },
            KnownSessionEventPayload::ToolsActivated {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                tool_names: vec!["web_fetch".to_owned()],
                query: Some("fetch".to_owned()),
            },
            KnownSessionEventPayload::AuditNote {
                category: "policy".to_owned(),
                detail: "redacted secret".to_owned(),
            },
            KnownSessionEventPayload::InstructionLoaded {
                source_kind: WireInstructionSourceKind::ProjectFile,
                source_locator: "AGENTS.md".to_owned(),
                digest: "sha256:1234".to_owned(),
                content: "rules".to_owned(),
                order_index: 1,
            },
            KnownSessionEventPayload::ApprovalRequested {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                call_id: cid.clone(),
                tool_name: "write_file".to_owned(),
                summary: "write a.txt".to_owned(),
                effect: sample_effect_decl(),
                approval_mode: WireApprovalMode::Ask,
            },
            KnownSessionEventPayload::ApprovalDecided {
                turn_id: tid.clone(),
                step_id: stid.clone(),
                call_id: cid,
                tool_name: "write_file".to_owned(),
                decision: WireApprovalDecision::AllowOnce,
                source: WireApprovalDecisionSource::ClientResponse,
            },
            KnownSessionEventPayload::ContextCompacted {
                turn_id: Some(tid.clone()),
                replaced_from_seq: EventSeq::ZERO,
                replaced_to_seq: EventSeq::new(10),
                summary_source: "curator_v1".to_owned(),
                summary_text: "summary".to_owned(),
                estimated_tokens_before: Some(12_000),
                estimated_tokens_after: Some(1_500),
            },
            KnownSessionEventPayload::ProviderRetry {
                turn_id: tid,
                step_id: stid,
                attempt: 1,
                max_attempts: 3,
                delay_ms: 1000,
                retry_after_ms: Some(1000),
                status_code: Some(429),
                reason: "rate limited".to_owned(),
                invalidated_stream: true,
            },
        ];

        let mut seen_types = BTreeSet::new();
        for (idx, payload) in payloads.into_iter().enumerate() {
            let wrapped = WireSessionEventPayload::from(payload);
            let serialized = serde_json::to_value(&wrapped).expect("serialize payload");
            let tag = serialized["type"]
                .as_str()
                .expect("payload has type tag")
                .to_owned();
            assert!(
                KnownSessionEventPayload::KNOWN_EVENT_TYPES.contains(&tag.as_str()),
                "missing tag `{tag}` in KNOWN_EVENT_TYPES"
            );
            seen_types.insert(tag);

            let notif =
                WireSessionEventNotification::from(KnownSessionEventNotification::Persisted {
                    session_id: sid.clone(),
                    event: WireSessionEvent {
                        seq: EventSeq::new(idx as u64),
                        timestamp_ms: 1000 + idx as u64,
                        schema_version: 1,
                        visibility: WireVisibilityScope::AuditOnly,
                        ignorable: false,
                        payload: wrapped,
                    },
                });
            let encoded = serde_json::to_string(&notif).expect("serialize notification");
            let decoded: WireSessionEventNotification =
                serde_json::from_str(&encoded).expect("deserialize notification");
            assert_eq!(decoded, notif);
        }

        assert_eq!(
            seen_types.len(),
            KnownSessionEventPayload::KNOWN_EVENT_TYPES.len()
        );
    }

    #[test]
    fn forward_compatibility_accepts_unknown_events_and_rejects_malformed_known_events() {
        let unknown_event_json = json!({
            "kind": "persisted",
            "session_id": "sess-1",
            "future_notification_field": "ignored",
            "event": {
                "seq": 9,
                "timestamp_ms": 9999,
                "schema_version": 1,
                "visibility": "audit_only",
                "ignorable": true,
                "future_envelope_field": 42,
                "payload": {
                    "type": "future_metric_recorded",
                    "metric": "latency_ms",
                    "value": 12
                }
            }
        });
        let decoded: WireSessionEventNotification =
            serde_json::from_value(unknown_event_json).expect("unknown event must decode");
        match &decoded {
            WireSessionEventNotification::Known(inner) => match inner.as_ref() {
                KnownSessionEventNotification::Persisted { event, .. } => match &event.payload {
                    WireSessionEventPayload::Unknown {
                        event_type,
                        payload,
                    } => {
                        assert_eq!(event_type, "future_metric_recorded");
                        assert_eq!(payload.get("metric"), Some(&json!("latency_ms")));
                        assert_eq!(payload.get("value"), Some(&json!(12)));
                    }
                    other => panic!("expected Unknown payload, got {other:?}"),
                },
                other => panic!("expected Persisted notification, got {other:?}"),
            },
            other => panic!("expected Known notification, got {other:?}"),
        }

        let reencoded = serde_json::to_value(&decoded).expect("re-encode unknown event");
        assert_eq!(
            reencoded["event"]["payload"]["type"],
            "future_metric_recorded"
        );
        assert_eq!(reencoded["event"]["payload"]["metric"], "latency_ms");

        let malformed_known = json!({
            "type": "turn_started"
        });
        assert!(
            serde_json::from_value::<WireSessionEventPayload>(malformed_known).is_err(),
            "malformed known event must still fail"
        );

        let unknown_notif = json!({
            "kind": "future_server_notice",
            "detail": "hello"
        });
        let parsed_notif: WireSessionEventNotification =
            serde_json::from_value(unknown_notif).expect("unknown notification kind must decode");
        assert!(matches!(
            parsed_notif,
            WireSessionEventNotification::Unknown { ref kind, .. } if kind == "future_server_notice"
        ));

        let unknown_delta = json!({
            "delta_kind": "future_audio_chunk",
            "bytes_b64": "AQID"
        });
        let parsed_delta: WireStreamDelta =
            serde_json::from_value(unknown_delta).expect("unknown stream delta must decode");
        assert!(
            matches!(parsed_delta, WireStreamDelta::Unknown { ref delta_kind, .. } if delta_kind == "future_audio_chunk")
        );

        for notif in [
            KnownSessionEventNotification::StreamDelta {
                session_id: SessionId::new("s1").expect("s1"),
                turn_id: TurnId::new("t1").expect("t1"),
                step_id: StepId::new("st1").expect("st1"),
                delta: WireStreamDelta::from(KnownStreamDelta::ToolCall {
                    call_id: ToolCallId::new("c1").expect("c1"),
                    name: Some("read_file".to_owned()),
                    arguments_delta: "{\"path\":".to_owned(),
                }),
            },
            KnownSessionEventNotification::StreamInvalidated {
                session_id: SessionId::new("s1").expect("s1"),
                turn_id: TurnId::new("t1").expect("t1"),
                step_id: StepId::new("st1").expect("st1"),
                attempt: 1,
                reason: "retrying after 429".to_owned(),
            },
        ] {
            let wrapped = WireSessionEventNotification::from(notif);
            let encoded = serde_json::to_string(&wrapped).expect("encode stream notif");
            let decoded: WireSessionEventNotification =
                serde_json::from_str(&encoded).expect("decode stream notif");
            assert_eq!(decoded, wrapped);
        }
    }

    #[test]
    fn methods_constants_match_v1_catalog() {
        let all = [
            methods::RUNTIME_INITIALIZE,
            methods::RUNTIME_PING,
            methods::SESSION_CREATE,
            methods::SESSION_LIST,
            methods::SESSION_LOAD,
            methods::TURN_START,
            methods::TURN_INTERRUPT,
            methods::TURN_STEER,
            methods::TURN_RECONCILE,
            methods::EFFECT_RESOLVE,
            methods::TURN_RESUME,
            methods::SESSION_EVENT,
            methods::APPROVAL_REQUEST,
            methods::INPUT_REQUEST,
        ];
        let unique: BTreeSet<&str> = all.into_iter().collect();
        assert_eq!(unique.len(), 14);
        let _ = Value::Null;
    }
}
