# Schemas

This directory stores generated JSON Schemas (Draft 2020-12) exported from `hameo-protocol` (`--features schema`) for consumption by the in-repo reference CLI (`hameo-cli`), third-party frontends, and future multi-language SDKs.

## `v1/`

- `rpc-frame.schema.json` — Bidirectional JSON-RPC 2.0 frame envelope (`RpcMessage`)
- `error-data.schema.json` — Application error metadata (`WireErrorData`, `ErrorCode`, `FailureKind`)
- `session-event.schema.json` — `session/event` notification (`persisted`, `stream_delta`, `stream_invalidated`)
- `methods.schema.json` — Complete catalog of all 14 protocol v1 method, notification, and server-request payloads

Regenerate or verify synchronization against `hameo-protocol` with:

```sh
cargo run -p xtask -- schemas --generate
cargo run -p xtask -- schemas --check
```
