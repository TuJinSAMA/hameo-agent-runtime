//! JSON Schema generation entry points for protocol v1 wire contracts.
//!
//! Enabled solely via the opt-in `schema` crate feature so runtime and client
//! builds do not pull `schemars` unnecessarily.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use schemars::schema_for;
use serde::Serialize;
use serde_json::Value;

use crate::RpcMessage;
use crate::wire::v1::ApprovalRequestParams;
use crate::wire::v1::ApprovalRequestResult;
use crate::wire::v1::EffectResolveParams;
use crate::wire::v1::EffectResolveResult;
use crate::wire::v1::InitializeParams;
use crate::wire::v1::InitializeResult;
use crate::wire::v1::InputRequestParams;
use crate::wire::v1::InputRequestResult;
use crate::wire::v1::PingParams;
use crate::wire::v1::PingResult;
use crate::wire::v1::SessionCreateParams;
use crate::wire::v1::SessionCreateResult;
use crate::wire::v1::SessionListParams;
use crate::wire::v1::SessionListResult;
use crate::wire::v1::SessionLoadParams;
use crate::wire::v1::SessionLoadResult;
use crate::wire::v1::TurnInterruptParams;
use crate::wire::v1::TurnInterruptResult;
use crate::wire::v1::TurnReconcileParams;
use crate::wire::v1::TurnReconcileResult;
use crate::wire::v1::TurnResumeParams;
use crate::wire::v1::TurnResumeResult;
use crate::wire::v1::TurnStartParams;
use crate::wire::v1::TurnStartResult;
use crate::wire::v1::TurnSteerParams;
use crate::wire::v1::TurnSteerResult;
use crate::wire::v1::WireErrorData;
use crate::wire::v1::WireSessionEventNotification;

/// Params/Result pair schema container for one JSON-RPC method.
#[derive(Debug, Serialize, JsonSchema)]
struct MethodPair<P, R> {
    params: P,
    result: R,
}

/// Complete catalog of protocol v1 RPC methods, notifications, and server requests.
#[derive(Debug, Serialize, JsonSchema)]
struct WireV1MethodsCatalog {
    #[serde(rename = "runtime/initialize")]
    runtime_initialize: MethodPair<InitializeParams, InitializeResult>,
    #[serde(rename = "runtime/ping")]
    runtime_ping: MethodPair<PingParams, PingResult>,
    #[serde(rename = "session/create")]
    session_create: MethodPair<SessionCreateParams, SessionCreateResult>,
    #[serde(rename = "session/list")]
    session_list: MethodPair<SessionListParams, SessionListResult>,
    #[serde(rename = "session/load")]
    session_load: MethodPair<SessionLoadParams, SessionLoadResult>,
    #[serde(rename = "turn/start")]
    turn_start: MethodPair<TurnStartParams, TurnStartResult>,
    #[serde(rename = "turn/interrupt")]
    turn_interrupt: MethodPair<TurnInterruptParams, TurnInterruptResult>,
    #[serde(rename = "turn/steer")]
    turn_steer: MethodPair<TurnSteerParams, TurnSteerResult>,
    #[serde(rename = "turn/reconcile")]
    turn_reconcile: MethodPair<TurnReconcileParams, TurnReconcileResult>,
    #[serde(rename = "effect/resolve")]
    effect_resolve: MethodPair<EffectResolveParams, EffectResolveResult>,
    #[serde(rename = "turn/resume")]
    turn_resume: MethodPair<TurnResumeParams, TurnResumeResult>,
    #[serde(rename = "session/event")]
    session_event_notification: WireSessionEventNotification,
    #[serde(rename = "approval/request")]
    approval_request: MethodPair<ApprovalRequestParams, ApprovalRequestResult>,
    #[serde(rename = "input/request")]
    input_request: MethodPair<InputRequestParams, InputRequestResult>,
}

/// Exports the canonical JSON Schema documents for protocol v1 keyed by file name.
#[must_use]
pub fn export_v1_schemas() -> BTreeMap<&'static str, Value> {
    let mut schemas = BTreeMap::new();
    schemas.insert("rpc-frame.schema.json", schema_for!(RpcMessage).to_value());
    schemas.insert(
        "error-data.schema.json",
        schema_for!(WireErrorData).to_value(),
    );
    schemas.insert(
        "session-event.schema.json",
        schema_for!(WireSessionEventNotification).to_value(),
    );
    schemas.insert(
        "methods.schema.json",
        schema_for!(WireV1MethodsCatalog).to_value(),
    );
    schemas
}

#[cfg(test)]
mod tests {
    use super::export_v1_schemas;

    #[test]
    fn exports_all_four_v1_schemas() {
        let schemas = export_v1_schemas();
        assert_eq!(schemas.len(), 4);
        assert!(schemas.contains_key("rpc-frame.schema.json"));
        assert!(schemas.contains_key("error-data.schema.json"));
        assert!(schemas.contains_key("session-event.schema.json"));
        assert!(schemas.contains_key("methods.schema.json"));
    }
}
