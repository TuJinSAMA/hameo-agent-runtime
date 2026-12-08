use std::io::BufRead;
use std::io::Write;

use hameo_protocol::RpcId;
use hameo_protocol::RpcRequest;
use hameo_protocol::RpcResponse;
use serde_json::Value;

use crate::router::RpcRouter;
use crate::router::ServerError;

/// Newline-delimited JSON-RPC 2.0 transport over stdio streams.
#[derive(Debug, Default)]
pub struct StdioTransport;

impl StdioTransport {
    /// Reads line-delimited JSON-RPC requests from `reader` and writes responses to `writer`.
    ///
    /// # Errors
    /// Returns [`ServerError`] on stream read/write or response serialization failures.
    pub fn serve<R: BufRead, W: Write>(
        router: &RpcRouter,
        reader: R,
        mut writer: W,
    ) -> Result<(), ServerError> {
        for line_result in reader.lines() {
            let line = line_result?;
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let response = match serde_json::from_str::<RpcRequest>(trimmed) {
                Ok(request) => router.handle_request(request),
                Err(parse_err) => Self::error_for_malformed_line(trimmed, &parse_err.to_string()),
            };

            let encoded = serde_json::to_string(&response)?;
            writeln!(writer, "{encoded}")?;
            writer.flush()?;
        }
        Ok(())
    }

    fn error_for_malformed_line(raw: &str, detail: &str) -> RpcResponse {
        if let Ok(value) = serde_json::from_str::<Value>(raw) {
            let id = value
                .get("id")
                .and_then(|v| serde_json::from_value::<RpcId>(v.clone()).ok())
                .unwrap_or(RpcId::Number(0));
            return RpcResponse::err(id, -32600, format!("invalid request: {detail}"), None);
        }
        RpcResponse::err(
            RpcId::Number(0),
            -32700,
            format!("parse error: {detail}"),
            None,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use hameo_core::RuntimeConfigRequest;
    use hameo_core::RuntimeFacade;
    use serde_json::Value;

    use super::StdioTransport;
    use crate::router::RpcRouter;

    #[test]
    fn handles_ping_capabilities_unknown_and_parse_errors() {
        let spec = RuntimeConfigRequest::default()
            .resolve()
            .expect("resolve config");
        let router = RpcRouter::new(RuntimeFacade::new(spec));

        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"runtime/ping\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":\"two\",\"method\":\"runtime/capabilities\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"unknown/op\"}\n",
            "{not valid json\n",
        );
        let mut output = Vec::new();
        StdioTransport::serve(&router, Cursor::new(input.as_bytes()), &mut output)
            .expect("serve stdio cursor");

        let rendered = String::from_utf8(output).expect("utf8 output");
        let lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(lines.len(), 4);

        let r0: Value = serde_json::from_str(lines[0]).expect("parse r0");
        assert_eq!(r0["result"]["status"], "ok");

        let r1: Value = serde_json::from_str(lines[1]).expect("parse r1");
        assert_eq!(r1["id"], "two");
        assert_eq!(r1["result"]["verification_first"], true);
        assert_eq!(r1["result"]["tool_catalog"], true);
        assert_eq!(r1["result"]["multimodal_tool_results"], true);
        assert_eq!(r1["result"]["web_fetch"], true);

        let r2: Value = serde_json::from_str(lines[2]).expect("parse r2");
        assert_eq!(r2["error"]["code"], -32601);

        let r3: Value = serde_json::from_str(lines[3]).expect("parse r3");
        assert_eq!(r3["error"]["code"], -32700);
    }
}
