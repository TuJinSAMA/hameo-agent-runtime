//! Outbound frame queue and server-initiated request correlation shared by transports.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;
use std::sync::PoisonError;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use hameo_protocol::RpcId;
use hameo_protocol::RpcResponse;
use hameo_protocol::wire::v1::ClientCapabilities;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;
use thiserror::Error;
use tokio::sync::mpsc;
use tokio::sync::oneshot;

/// Failure of a server-initiated request sent through [`ClientPeer::request`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum PeerRequestError {
    /// The client transport closed before a response arrived.
    #[error("client transport disconnected")]
    Disconnected,
    /// No response arrived before the deadline.
    #[error("client did not respond within {0:?}")]
    Timeout(Duration),
    /// The client answered with a JSON-RPC error object.
    #[error("client returned JSON-RPC error {code}: {message}")]
    Remote { code: i64, message: String },
    /// The outbound frame could not be serialized.
    #[error("failed to encode outbound frame: {0}")]
    Encode(String),
}

enum Frame {
    Line(String),
    Close,
}

/// Receiving half of the outbound frame queue, drained by exactly one transport writer.
pub struct OutboundFrames {
    rx: mpsc::UnboundedReceiver<Frame>,
}

impl fmt::Debug for OutboundFrames {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutboundFrames").finish_non_exhaustive()
    }
}

impl OutboundFrames {
    /// Waits for the next serialized JSON-RPC frame (one JSON object, no trailing newline).
    ///
    /// Returns `None` once [`ClientPeer::close`] was called and every frame enqueued before
    /// it has been yielded, or when all [`ClientPeer`] handles were dropped.
    pub async fn next_line(&mut self) -> Option<String> {
        match self.rx.recv().await {
            Some(Frame::Line(line)) => Some(line),
            Some(Frame::Close) | None => None,
        }
    }
}

/// Cloneable handle to the connected protocol client.
///
/// Every outbound frame (responses, notifications, server-initiated requests) goes through
/// one unbounded FIFO queue so frames are written atomically and in enqueue order; enqueueing
/// never blocks, which lets synchronous engine observers emit notifications. Responses to
/// server-initiated requests are correlated by id and handed to the waiting caller.
///
/// After [`Self::disconnect`], pending and future requests fail with
/// [`PeerRequestError::Disconnected`] so callers can fail closed.
#[derive(Clone)]
pub struct ClientPeer {
    inner: Arc<PeerInner>,
}

struct PeerInner {
    tx: mpsc::UnboundedSender<Frame>,
    pending: Mutex<HashMap<String, oneshot::Sender<RpcResponse>>>,
    next_request_id: AtomicU64,
    disconnected: AtomicBool,
    closed: AtomicBool,
    capabilities: Mutex<Option<ClientCapabilities>>,
}

impl fmt::Debug for ClientPeer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClientPeer")
            .field("disconnected", &self.is_disconnected())
            .field("closed", &self.inner.closed.load(Ordering::SeqCst))
            .field("pending_requests", &self.lock_pending().len())
            .finish()
    }
}

/// Creates a connected [`ClientPeer`] and the [`OutboundFrames`] queue its frames land in.
#[must_use]
pub fn client_channel() -> (ClientPeer, OutboundFrames) {
    let (tx, rx) = mpsc::unbounded_channel();
    let peer = ClientPeer {
        inner: Arc::new(PeerInner {
            tx,
            pending: Mutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(0),
            disconnected: AtomicBool::new(false),
            closed: AtomicBool::new(false),
            capabilities: Mutex::new(None),
        }),
    };
    (peer, OutboundFrames { rx })
}

impl ClientPeer {
    /// Records the capabilities the client declared in `runtime/initialize`.
    pub fn set_client_capabilities(&self, capabilities: Option<ClientCapabilities>) {
        *self
            .inner
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = capabilities;
    }

    /// Returns the declared client capabilities, or `None` when the client omitted them.
    #[must_use]
    pub fn client_capabilities(&self) -> Option<ClientCapabilities> {
        *self
            .inner
            .capabilities
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns whether `approval/request` may be sent; omitted capabilities count as support.
    #[must_use]
    pub fn accepts_approval_requests(&self) -> bool {
        self.client_capabilities()
            .is_none_or(|caps| caps.supports_approval_requests)
    }

    /// Returns whether `input/request` may be sent; omitted capabilities count as support.
    #[must_use]
    pub fn accepts_input_requests(&self) -> bool {
        self.client_capabilities()
            .is_none_or(|caps| caps.supports_input_requests)
    }

    /// Returns whether transient stream deltas may be sent; omitted capabilities count as
    /// support.
    #[must_use]
    pub fn accepts_stream_deltas(&self) -> bool {
        self.client_capabilities()
            .is_none_or(|caps| caps.supports_stream_deltas)
    }

    /// Enqueues a JSON-RPC notification. Returns `false` if the frame was dropped because the
    /// peer is closed or could not be encoded.
    pub fn send_notification<P: Serialize>(&self, method: &str, params: &P) -> bool {
        let frame = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        match serde_json::to_string(&frame) {
            Ok(line) => self.enqueue(line),
            Err(err) => {
                tracing::error!(method, error = %err, "failed to encode notification frame");
                false
            }
        }
    }

    /// Enqueues a JSON-RPC response. Returns `false` if the frame was dropped.
    pub fn send_response(&self, response: &RpcResponse) -> bool {
        match serde_json::to_string(response) {
            Ok(line) => self.enqueue(line),
            Err(err) => {
                tracing::error!(error = %err, "failed to encode response frame");
                false
            }
        }
    }

    /// Sends a server-initiated request and waits up to `timeout` for the client's result.
    ///
    /// # Errors
    /// Returns [`PeerRequestError::Disconnected`] if the client is (or becomes) disconnected,
    /// [`PeerRequestError::Timeout`] if no response arrives in time,
    /// [`PeerRequestError::Remote`] if the client answers with an error object, and
    /// [`PeerRequestError::Encode`] if the request cannot be serialized.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PeerRequestError> {
        if self.is_disconnected() {
            return Err(PeerRequestError::Disconnected);
        }
        let sequence = self.inner.next_request_id.fetch_add(1, Ordering::Relaxed) + 1;
        let key = format!("hameo-{sequence}");
        let frame = json!({
            "jsonrpc": "2.0",
            "id": RpcId::String(key.clone()),
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&frame)
            .map_err(|err| PeerRequestError::Encode(err.to_string()))?;

        let (tx, rx) = oneshot::channel();
        self.lock_pending().insert(key.clone(), tx);
        // Re-check after registering: `disconnect` drains the table, so either it observed this
        // entry or this check observes its flag.
        if self.is_disconnected() || !self.enqueue(line) {
            self.lock_pending().remove(&key);
            return Err(PeerRequestError::Disconnected);
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(response)) => match response.error {
                Some(error) => Err(PeerRequestError::Remote {
                    code: error.code,
                    message: error.message,
                }),
                None => Ok(response.result.unwrap_or(Value::Null)),
            },
            Ok(Err(_)) => Err(PeerRequestError::Disconnected),
            Err(_) => {
                self.lock_pending().remove(&key);
                Err(PeerRequestError::Timeout(timeout))
            }
        }
    }

    /// Routes an inbound response to the matching pending server-initiated request.
    ///
    /// Returns `false` when no pending request carries the response id.
    pub fn deliver_response(&self, response: RpcResponse) -> bool {
        let Some(RpcId::String(key)) = response.id.as_ref() else {
            return false;
        };
        let waiter = self.lock_pending().remove(key);
        waiter.is_some_and(|tx| tx.send(response).is_ok())
    }

    /// Marks the inbound side as gone and fails every pending server-initiated request.
    ///
    /// Outbound frames are still accepted until [`Self::close`] so final events can drain.
    pub fn disconnect(&self) {
        self.inner.disconnected.store(true, Ordering::SeqCst);
        let drained: Vec<_> = self.lock_pending().drain().collect();
        drop(drained);
    }

    /// Returns whether [`Self::disconnect`] has been called.
    #[must_use]
    pub fn is_disconnected(&self) -> bool {
        self.inner.disconnected.load(Ordering::SeqCst)
    }

    /// Stops accepting outbound frames; the writer drains frames enqueued before this call.
    pub fn close(&self) {
        if !self.inner.closed.swap(true, Ordering::SeqCst) {
            let _ = self.inner.tx.send(Frame::Close);
        }
    }

    fn enqueue(&self, line: String) -> bool {
        if self.inner.closed.load(Ordering::SeqCst) {
            return false;
        }
        self.inner.tx.send(Frame::Line(line)).is_ok()
    }

    fn lock_pending(&self) -> MutexGuard<'_, HashMap<String, oneshot::Sender<RpcResponse>>> {
        self.inner
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use hameo_protocol::RpcId;
    use hameo_protocol::RpcResponse;
    use serde_json::Value;
    use serde_json::json;

    use super::PeerRequestError;
    use super::client_channel;

    #[tokio::test]
    async fn correlates_responses_times_out_and_fails_closed_on_disconnect() {
        let (peer, mut frames) = client_channel();

        let requester = peer.clone();
        let call = tokio::spawn(async move {
            requester
                .request("approval/request", json!({"k": 1}), Duration::from_secs(5))
                .await
        });
        let line = frames.next_line().await.expect("request frame");
        let frame: Value = serde_json::from_str(&line).expect("json frame");
        assert_eq!(frame["method"], "approval/request");
        let id: RpcId = serde_json::from_value(frame["id"].clone()).expect("string id");
        assert!(!peer.deliver_response(RpcResponse::ok(
            RpcId::String("unknown".to_owned()),
            json!({})
        )));
        assert!(peer.deliver_response(RpcResponse::ok(id, json!({"decision": "allow_once"}))));
        let result = call.await.expect("join").expect("result");
        assert_eq!(result["decision"], "allow_once");

        let timeout = peer
            .request("input/request", json!({}), Duration::from_millis(20))
            .await;
        assert_eq!(
            timeout,
            Err(PeerRequestError::Timeout(Duration::from_millis(20)))
        );
        let _ = frames.next_line().await.expect("timed out request frame");

        let requester = peer.clone();
        let pending = tokio::spawn(async move {
            requester
                .request("approval/request", json!({}), Duration::from_secs(30))
                .await
        });
        let _ = frames.next_line().await.expect("pending request frame");
        peer.disconnect();
        assert_eq!(
            pending.await.expect("join"),
            Err(PeerRequestError::Disconnected)
        );
        assert_eq!(
            peer.request("approval/request", json!({}), Duration::from_secs(1))
                .await,
            Err(PeerRequestError::Disconnected)
        );

        assert!(peer.send_notification("session/event", &json!({"kind": "x"})));
        peer.close();
        assert!(!peer.send_notification("session/event", &json!({"kind": "y"})));
        assert!(frames.next_line().await.is_some());
        assert!(frames.next_line().await.is_none());
    }
}
