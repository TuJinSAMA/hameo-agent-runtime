//! Approval and input prompts forwarded to the connected protocol client.

use std::time::Duration;

use hameo_protocol::ApprovalScope;
use hameo_protocol::BoxFuture;
use hameo_protocol::wire::v1::ApprovalRequestParams;
use hameo_protocol::wire::v1::InputRequestParams;
use hameo_protocol::wire::v1::InputRequestResult;
use hameo_protocol::wire::v1::WireApprovalDecision;
use hameo_protocol::wire::v1::WireApprovalScope;
use hameo_protocol::wire::v1::methods;
use hameo_tools::ApprovalDecision;
use hameo_tools::ApprovalProvider;
use hameo_tools::ApprovalRequest;
use hameo_tools::CapabilityError;

use crate::transport::ClientPeer;
use crate::transport::PeerRequestError;

/// Approval wait used when `approval.request_timeout_ms` is not configured.
pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// [`ApprovalProvider`] forwarding every approval prompt to the connected client as a
/// server-initiated `approval/request`.
///
/// Fails closed: a timeout, transport disconnect, JSON-RPC error, malformed result, or a
/// client that declared `supports_approval_requests: false` surfaces as a
/// [`CapabilityError`], which the tool pipeline records as a denial. The provider keeps no
/// grants; `allow_session` / `allow_scope` decisions are cached by the pipeline's in-memory
/// grant store and never survive a server restart.
#[derive(Clone, Debug)]
pub struct RpcApprovalProvider {
    peer: ClientPeer,
    timeout: Duration,
}

impl RpcApprovalProvider {
    /// Creates a provider sending prompts through `peer` and waiting at most `timeout`.
    #[must_use]
    pub const fn new(peer: ClientPeer, timeout: Duration) -> Self {
        Self { peer, timeout }
    }

    /// Returns the maximum time one prompt waits for the client.
    #[must_use]
    pub const fn timeout(&self) -> Duration {
        self.timeout
    }

    /// Sends an `input/request` and returns the client's answer.
    ///
    /// Never fails: timeouts (from `params.timeout_ms`, else [`Self::timeout`]), disconnects,
    /// JSON-RPC errors, malformed results, and clients without input support all resolve to
    /// [`InputRequestResult::Cancelled`].
    pub async fn request_input(&self, mut params: InputRequestParams) -> InputRequestResult {
        if !self.peer.accepts_input_requests() {
            return cancelled("client did not declare input/request support");
        }
        let timeout = params
            .timeout_ms
            .map_or(self.timeout, Duration::from_millis);
        params.timeout_ms = Some(duration_ms(timeout));
        let value = match serde_json::to_value(&params) {
            Ok(value) => value,
            Err(err) => return cancelled(format!("failed to encode input/request: {err}")),
        };
        match self
            .peer
            .request(methods::INPUT_REQUEST, value, timeout)
            .await
        {
            Ok(result) => serde_json::from_value(result)
                .unwrap_or_else(|err| cancelled(format!("malformed input/request result: {err}"))),
            Err(err) => cancelled(err.to_string()),
        }
    }

    async fn ask_client(&self, req: &ApprovalRequest) -> Result<ApprovalDecision, CapabilityError> {
        if !self.peer.accepts_approval_requests() {
            return Err(CapabilityError::PermissionDenied(
                "client did not declare approval/request support".to_owned(),
            ));
        }
        let params = ApprovalRequestParams {
            session_id: req.session_id.clone(),
            turn_id: req.turn_id.clone(),
            step_id: req.step_id.clone(),
            call_id: req.call_id.clone(),
            tool_name: req.tool_name.clone(),
            summary: req.summary.clone(),
            effect: req.effect.clone(),
            suggested_scope: req.suggested_scope.as_ref().map(|scope| WireApprovalScope {
                tool_name: scope.tool_name.clone(),
                path_prefix: scope.path_prefix.clone(),
                command_prefix: scope.command_prefix.clone(),
            }),
            timeout_ms: Some(duration_ms(self.timeout)),
        };
        let value = serde_json::to_value(&params).map_err(|err| {
            CapabilityError::ExecutionFailed(format!("failed to encode approval/request: {err}"))
        })?;
        let result = self
            .peer
            .request(methods::APPROVAL_REQUEST, value, self.timeout)
            .await
            .map_err(|err| match err {
                PeerRequestError::Timeout(_) => CapabilityError::Timeout,
                PeerRequestError::Disconnected => {
                    CapabilityError::Disconnected("client transport closed".to_owned())
                }
                other => CapabilityError::ExecutionFailed(other.to_string()),
            })?;
        let decision: WireApprovalDecision = serde_json::from_value(result).map_err(|err| {
            CapabilityError::ExecutionFailed(format!("malformed approval/request result: {err}"))
        })?;
        Ok(domain_decision(decision))
    }
}

impl ApprovalProvider for RpcApprovalProvider {
    fn request_approval<'a>(
        &'a self,
        req: &'a ApprovalRequest,
    ) -> BoxFuture<'a, Result<ApprovalDecision, CapabilityError>> {
        Box::pin(self.ask_client(req))
    }
}

fn domain_decision(decision: WireApprovalDecision) -> ApprovalDecision {
    match decision {
        WireApprovalDecision::AllowOnce => ApprovalDecision::AllowOnce,
        WireApprovalDecision::AllowSession => ApprovalDecision::AllowSession,
        WireApprovalDecision::AllowScope { scope } => ApprovalDecision::AllowScope {
            scope: ApprovalScope {
                tool_name: scope.tool_name,
                path_prefix: scope.path_prefix,
                command_prefix: scope.command_prefix,
            },
        },
        WireApprovalDecision::Deny { reason } => ApprovalDecision::Deny { reason },
    }
}

fn cancelled(reason: impl Into<String>) -> InputRequestResult {
    InputRequestResult::Cancelled {
        reason: Some(reason.into()),
    }
}

fn duration_ms(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::RpcId;
    use hameo_protocol::RpcResponse;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_protocol::wire::v1::ClientCapabilities;
    use hameo_protocol::wire::v1::InputRequestParams;
    use hameo_protocol::wire::v1::InputRequestResult;
    use hameo_tools::ApprovalDecision;
    use hameo_tools::ApprovalProvider;
    use hameo_tools::ApprovalRequest;
    use hameo_tools::CapabilityError;
    use serde_json::Value;
    use serde_json::json;

    use super::RpcApprovalProvider;
    use crate::transport::OutboundFrames;
    use crate::transport::client_channel;

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            session_id: SessionId::generate(),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id: ToolCallId::generate(),
            tool_name: "write_file".to_owned(),
            summary: "write notes.txt".to_owned(),
            effect: EffectDeclaration {
                effect_class: EffectClass::IdempotentWrite,
                resource_scope: "workspace".to_owned(),
                requires_idempotency_key: false,
            },
            suggested_scope: None,
        }
    }

    async fn next_request_id(frames: &mut OutboundFrames) -> (RpcId, Value) {
        let line = frames.next_line().await.expect("approval frame");
        let frame: Value = serde_json::from_str(&line).expect("json frame");
        let id = serde_json::from_value(frame["id"].clone()).expect("request id");
        (id, frame)
    }

    #[tokio::test]
    async fn forwards_decisions_and_fails_closed() {
        let (peer, mut frames) = client_channel();
        let provider = RpcApprovalProvider::new(peer.clone(), Duration::from_secs(5));

        let req = request();
        let asking = provider.clone();
        let pending = tokio::spawn(async move { asking.request_approval(&req).await });
        let (id, frame) = next_request_id(&mut frames).await;
        assert_eq!(frame["method"], "approval/request");
        assert_eq!(frame["params"]["tool_name"], "write_file");
        assert_eq!(frame["params"]["timeout_ms"], 5000);
        assert!(peer.deliver_response(RpcResponse::ok(id, json!({"decision": "allow_session"}))));
        assert_eq!(
            pending.await.expect("join"),
            Ok(ApprovalDecision::AllowSession)
        );

        let req = request();
        let asking = provider.clone();
        let pending = tokio::spawn(async move { asking.request_approval(&req).await });
        let (id, _) = next_request_id(&mut frames).await;
        assert!(peer.deliver_response(RpcResponse::ok(id, json!({"decision": "maybe"}))));
        assert!(matches!(
            pending.await.expect("join"),
            Err(CapabilityError::ExecutionFailed(_))
        ));

        let req = request();
        let asking = provider.clone();
        let pending = tokio::spawn(async move { asking.request_approval(&req).await });
        let (id, _) = next_request_id(&mut frames).await;
        assert!(peer.deliver_response(RpcResponse::err(Some(id), -32000, "boom", None)));
        assert!(matches!(
            pending.await.expect("join"),
            Err(CapabilityError::ExecutionFailed(_))
        ));

        let short = RpcApprovalProvider::new(peer.clone(), Duration::from_millis(20));
        assert_eq!(
            short.request_approval(&request()).await,
            Err(CapabilityError::Timeout)
        );
        let _ = next_request_id(&mut frames).await;

        let input = short
            .request_input(InputRequestParams {
                session_id: SessionId::generate(),
                turn_id: TurnId::generate(),
                step_id: None,
                request_id: "q-1".to_owned(),
                prompt: "name?".to_owned(),
                choices: Vec::new(),
                sensitive: false,
                timeout_ms: None,
            })
            .await;
        assert!(matches!(input, InputRequestResult::Cancelled { .. }));
        let _ = next_request_id(&mut frames).await;

        let req = request();
        let asking = provider.clone();
        let pending = tokio::spawn(async move { asking.request_approval(&req).await });
        let _ = next_request_id(&mut frames).await;
        peer.disconnect();
        assert!(matches!(
            pending.await.expect("join"),
            Err(CapabilityError::Disconnected(_))
        ));
    }

    #[tokio::test]
    async fn never_prompts_clients_without_approval_support() {
        let (peer, _frames) = client_channel();
        peer.set_client_capabilities(Some(ClientCapabilities {
            supports_approval_requests: false,
            supports_input_requests: false,
            supports_stream_deltas: true,
        }));
        let provider = RpcApprovalProvider::new(peer, Duration::from_secs(5));
        assert!(matches!(
            provider.request_approval(&request()).await,
            Err(CapabilityError::PermissionDenied(_))
        ));
    }
}
