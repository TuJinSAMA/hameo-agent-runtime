//! Gate P conformance test suite scaffold (`cargo build -p hameo-server && cargo test -p hameo-e2e --test conformance`).
//!
//! Full live-binary assertions for P1–P4, P6 (unknown server event tolerance against
//! `hameo-server`), P7, P8 (trace-level stdout purity), and P9 (disconnect fail-closed
//! cleanup and exit within 5s) are implemented in M2 once `hameo-server` implements the
//! async bidirectional protocol v1 router and transport.

#![allow(clippy::expect_used)]

use hameo_protocol::wire::v1::KnownSessionEventNotification;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_protocol::wire::v1::WireSessionEventPayload;
use serde_json::json;

#[test]
fn conformance_contract_smoke_ignores_unknown_event_types() {
    let raw = json!({
        "kind": "persisted",
        "session_id": "sess-conformance",
        "event": {
            "seq": 0,
            "timestamp_ms": 1,
            "schema_version": 1,
            "visibility": "audit_only",
            "ignorable": true,
            "payload": {
                "type": "future_v1_minor_addition",
                "note": "additive-only extension"
            }
        }
    });
    let decoded: WireSessionEventNotification =
        serde_json::from_value(raw).expect("unknown event type must decode cleanly");
    match decoded {
        WireSessionEventNotification::Known(inner) => match *inner {
            KnownSessionEventNotification::Persisted { event, .. } => assert!(matches!(
                event.payload,
                WireSessionEventPayload::Unknown { ref event_type, .. }
                if event_type == "future_v1_minor_addition"
            )),
            other => panic!("unexpected notification: {other:?}"),
        },
        other => panic!("expected Known notification wrapper: {other:?}"),
    }
}
