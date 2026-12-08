use std::collections::BTreeMap;
use std::collections::VecDeque;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::ToolCallId;

use crate::provider::LlmError;
use crate::types::ContentPart;
use crate::types::FinishReason;
use crate::types::Message;
use crate::types::ModelResponse;
use crate::types::OpaqueReasoning;
use crate::types::ReasoningMeta;
use crate::types::Role;
use crate::types::StreamChunk;
use crate::types::TokenUsage;

/// Dyn-safe stream of normalized model chunks emitted by a [`super::ModelProvider`].
pub trait ModelStream: Send {
    /// Polls the next normalized chunk, returning `None` after the stream terminates.
    fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>>;
}

/// Deterministic in-memory [`ModelStream`] backed by a pre-populated chunk queue.
#[derive(Debug, Default)]
pub struct VecModelStream {
    chunks: VecDeque<Result<StreamChunk, LlmError>>,
}

impl VecModelStream {
    /// Constructs a stream yielding `chunks` in FIFO order.
    #[must_use]
    pub fn from_chunks(chunks: impl IntoIterator<Item = Result<StreamChunk, LlmError>>) -> Self {
        Self {
            chunks: chunks.into_iter().collect(),
        }
    }
}

impl ModelStream for VecModelStream {
    fn next_chunk(&mut self) -> BoxFuture<'_, Option<Result<StreamChunk, LlmError>>> {
        Box::pin(std::future::ready(self.chunks.pop_front()))
    }
}

#[derive(Debug)]
struct PendingToolCall {
    call_id: ToolCallId,
    name: Option<String>,
    arguments_json: String,
}

/// Stateful accumulator folding [`StreamChunk`] deltas into a [`ModelResponse`].
#[derive(Debug, Default)]
pub struct StreamAccumulator {
    text: String,
    refusal: String,
    reasoning: String,
    reasoning_wire_field: Option<String>,
    reasoning_opaque: Vec<OpaqueReasoning>,
    provider_response_id: Option<String>,
    tool_calls: Vec<PendingToolCall>,
    tool_index_by_id: BTreeMap<ToolCallId, usize>,
    usage: Option<TokenUsage>,
    finish_reason: Option<FinishReason>,
}

impl StreamAccumulator {
    /// Creates an empty stream accumulator.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Incorporates one normalized [`StreamChunk`].
    ///
    /// # Errors
    /// Returns [`LlmError::MalformedStream`] if chunks arrive after `Done` or if a
    /// tool call identifier announces conflicting tool names.
    pub fn push(&mut self, chunk: StreamChunk) -> Result<(), LlmError> {
        if self.finish_reason.is_some() {
            return Err(LlmError::MalformedStream(
                "received stream chunk after terminal Done event".to_owned(),
            ));
        }

        match chunk {
            StreamChunk::TextDelta { delta } => self.text.push_str(&delta),
            StreamChunk::RefusalDelta { delta } => self.refusal.push_str(&delta),
            StreamChunk::ReasoningDelta { delta } => self.reasoning.push_str(&delta),
            StreamChunk::ReasoningMetadata { wire_field, opaque } => {
                if let Some(field) = wire_field.filter(|f| !f.trim().is_empty())
                    && self.reasoning_wire_field.is_none()
                {
                    self.reasoning_wire_field = Some(field);
                }
                if let Some(item) = opaque {
                    self.reasoning_opaque.push(item);
                }
            }
            StreamChunk::ResponseMetadata { response_id } => {
                if let Some(id) = response_id.filter(|s| !s.trim().is_empty())
                    && self.provider_response_id.is_none()
                {
                    self.provider_response_id = Some(id);
                }
            }
            StreamChunk::ToolCallDelta {
                call_id,
                name,
                arguments_delta,
            } => {
                let index = if let Some(&idx) = self.tool_index_by_id.get(&call_id) {
                    idx
                } else {
                    let idx = self.tool_calls.len();
                    self.tool_index_by_id.insert(call_id.clone(), idx);
                    self.tool_calls.push(PendingToolCall {
                        call_id,
                        name: None,
                        arguments_json: String::new(),
                    });
                    idx
                };
                let entry = &mut self.tool_calls[index];
                if let Some(incoming_name) = name.filter(|n| !n.trim().is_empty()) {
                    match &entry.name {
                        Some(existing) if existing != &incoming_name => {
                            return Err(LlmError::MalformedStream(format!(
                                "conflicting tool names for call `{}`: `{existing}` vs `{incoming_name}`",
                                entry.call_id
                            )));
                        }
                        None => entry.name = Some(incoming_name),
                        Some(_) => {}
                    }
                }
                entry.arguments_json.push_str(&arguments_delta);
            }
            StreamChunk::Usage(usage) => self.usage = Some(usage),
            StreamChunk::Done { finish_reason } => self.finish_reason = Some(finish_reason),
        }

        Ok(())
    }

    /// Finalizes the accumulated chunks into a validated [`ModelResponse`].
    ///
    /// # Errors
    /// Returns [`LlmError::IncompleteStream`] when `Done` was never received, or
    /// [`LlmError::MalformedStream`] when any tool call is missing its tool name.
    pub fn finish(self) -> Result<ModelResponse, LlmError> {
        let Some(finish_reason) = self.finish_reason else {
            return Err(LlmError::IncompleteStream(
                "stream ended without Done chunk".to_owned(),
            ));
        };

        let mut parts = Vec::new();
        if !self.text.is_empty() {
            parts.push(ContentPart::Text { text: self.text });
        }
        for pending in self.tool_calls {
            let Some(name) = pending.name else {
                return Err(LlmError::MalformedStream(format!(
                    "tool call `{}` missing tool name",
                    pending.call_id
                )));
            };
            parts.push(ContentPart::ToolCall {
                call_id: pending.call_id,
                name,
                arguments_json: pending.arguments_json,
            });
        }

        let reasoning = if self.reasoning.is_empty() {
            None
        } else {
            Some(self.reasoning)
        };
        let reasoning_meta =
            if self.reasoning_wire_field.is_none() && self.reasoning_opaque.is_empty() {
                None
            } else {
                Some(ReasoningMeta {
                    wire_field: self.reasoning_wire_field,
                    opaque: self.reasoning_opaque,
                })
            };

        let refusal = if self.refusal.is_empty() {
            None
        } else {
            Some(self.refusal)
        };

        Ok(ModelResponse {
            message: Message {
                role: Role::Assistant,
                parts,
            },
            reasoning,
            reasoning_meta,
            refusal,
            provider_response_id: self.provider_response_id,
            usage: self.usage,
            finish_reason,
        })
    }
}

/// Drains a [`ModelStream`] into a [`ModelResponse`], forwarding each chunk to
/// `on_chunk` and aborting immediately when `cancel` is triggered.
///
/// # Errors
/// Returns [`LlmError::Cancelled`] on cancellation, or any stream/accumulation error.
pub async fn collect_model_stream<F>(
    mut stream: Box<dyn ModelStream>,
    cancel: &CancellationToken,
    mut on_chunk: F,
) -> Result<ModelResponse, LlmError>
where
    F: FnMut(&StreamChunk),
{
    let mut accumulator = StreamAccumulator::new();

    loop {
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let Some(next) = stream.next_chunk().await else {
            break;
        };
        if cancel.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let chunk = next?;
        on_chunk(&chunk);
        accumulator.push(chunk)?;
    }

    accumulator.finish()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::Context;
    use std::task::Poll;
    use std::task::Wake;
    use std::task::Waker;
    use std::thread;

    use hameo_protocol::CancellationToken;
    use hameo_protocol::ToolCallId;

    use super::ModelStream;
    use super::StreamAccumulator;
    use super::VecModelStream;
    use super::collect_model_stream;
    use crate::provider::LlmError;
    use crate::types::ContentPart;
    use crate::types::FinishReason;
    use crate::types::OpaqueReasoning;
    use crate::types::ReasoningMeta;
    use crate::types::StreamChunk;
    use crate::types::TokenUsage;

    struct ThreadWaker(thread::Thread);
    impl Wake for ThreadWaker {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        let mut pinned = std::pin::pin!(future);
        let waker = Waker::from(Arc::new(ThreadWaker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(output) => return output,
                Poll::Pending => thread::park(),
            }
        }
    }

    #[test]
    fn assembles_text_and_interleaved_tool_calls_preserving_order() {
        let id_a = ToolCallId::new("call-a").expect("id a");
        let id_b = ToolCallId::new("call-b").expect("id b");

        let stream: Box<dyn ModelStream> = Box::new(VecModelStream::from_chunks([
            Ok(StreamChunk::ReasoningDelta {
                delta: "think ".to_owned(),
            }),
            Ok(StreamChunk::TextDelta {
                delta: "Calling ".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: id_a.clone(),
                name: Some("read_file".to_owned()),
                arguments_delta: "{\"path\":".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: id_b.clone(),
                name: Some("search".to_owned()),
                arguments_delta: "{\"q\":".to_owned(),
            }),
            Ok(StreamChunk::TextDelta {
                delta: "tools".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: id_a.clone(),
                name: None,
                arguments_delta: "\"a.rs\"}".to_owned(),
            }),
            Ok(StreamChunk::ToolCallDelta {
                call_id: id_b.clone(),
                name: None,
                arguments_delta: "\"x\"}".to_owned(),
            }),
            Ok(StreamChunk::Usage(TokenUsage {
                input_tokens: 10,
                output_tokens: 5,
                cached_input_tokens: None,
            })),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            }),
        ]));

        let mut seen_chunks = 0usize;
        let response = block_on(collect_model_stream(
            stream,
            &CancellationToken::new(),
            |_| {
                seen_chunks += 1;
            },
        ))
        .expect("collect stream");

        assert_eq!(seen_chunks, 9);
        assert_eq!(response.reasoning.as_deref(), Some("think "));
        assert_eq!(response.finish_reason, FinishReason::ToolCalls);
        assert_eq!(
            response.message.parts,
            vec![
                ContentPart::Text {
                    text: "Calling tools".to_owned()
                },
                ContentPart::ToolCall {
                    call_id: id_a,
                    name: "read_file".to_owned(),
                    arguments_json: "{\"path\":\"a.rs\"}".to_owned(),
                },
                ContentPart::ToolCall {
                    call_id: id_b,
                    name: "search".to_owned(),
                    arguments_json: "{\"q\":\"x\"}".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn rejects_incomplete_and_malformed_streams() {
        let mut acc = StreamAccumulator::new();
        acc.push(StreamChunk::TextDelta {
            delta: "partial".to_owned(),
        })
        .expect("push text");
        assert!(matches!(acc.finish(), Err(LlmError::IncompleteStream(_))));

        let call_id = ToolCallId::new("call-1").expect("id");
        let mut missing_name = StreamAccumulator::new();
        missing_name
            .push(StreamChunk::ToolCallDelta {
                call_id: call_id.clone(),
                name: None,
                arguments_delta: "{}".to_owned(),
            })
            .expect("push delta");
        missing_name
            .push(StreamChunk::Done {
                finish_reason: FinishReason::ToolCalls,
            })
            .expect("push done");
        assert!(matches!(
            missing_name.finish(),
            Err(LlmError::MalformedStream(_))
        ));

        let mut conflict = StreamAccumulator::new();
        conflict
            .push(StreamChunk::ToolCallDelta {
                call_id: call_id.clone(),
                name: Some("tool_a".to_owned()),
                arguments_delta: String::new(),
            })
            .expect("first delta");
        let err = conflict.push(StreamChunk::ToolCallDelta {
            call_id,
            name: Some("tool_b".to_owned()),
            arguments_delta: String::new(),
        });
        assert!(matches!(err, Err(LlmError::MalformedStream(_))));
    }

    #[test]
    fn cancels_mid_stream() {
        let token = CancellationToken::new();
        let stream: Box<dyn ModelStream> = Box::new(VecModelStream::from_chunks([
            Ok(StreamChunk::TextDelta {
                delta: "one".to_owned(),
            }),
            Ok(StreamChunk::TextDelta {
                delta: "two".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]));

        let cancel_clone = token.clone();
        let res = block_on(collect_model_stream(stream, &token, |_| {
            cancel_clone.cancel();
        }));
        assert_eq!(res, Err(LlmError::Cancelled));
    }

    #[test]
    fn folds_reasoning_metadata_locking_first_wire_field_and_preserving_opaque_order() {
        let opaque_a = OpaqueReasoning {
            format: "fmt_a".to_owned(),
            payload_json: "{\"v\":1}".to_owned(),
        };
        let opaque_b = OpaqueReasoning {
            format: "fmt_b".to_owned(),
            payload_json: "{\"v\":2}".to_owned(),
        };
        let stream: Box<dyn ModelStream> = Box::new(VecModelStream::from_chunks([
            Ok(StreamChunk::ReasoningMetadata {
                wire_field: Some("reasoning".to_owned()),
                opaque: None,
            }),
            Ok(StreamChunk::ReasoningDelta {
                delta: "trace".to_owned(),
            }),
            Ok(StreamChunk::ReasoningMetadata {
                wire_field: Some("reasoning_content".to_owned()),
                opaque: Some(opaque_a.clone()),
            }),
            Ok(StreamChunk::ReasoningMetadata {
                wire_field: None,
                opaque: Some(opaque_b.clone()),
            }),
            Ok(StreamChunk::TextDelta {
                delta: "done".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]));

        let response = block_on(collect_model_stream(
            stream,
            &CancellationToken::new(),
            |_| {},
        ))
        .expect("collect stream");
        assert_eq!(response.reasoning.as_deref(), Some("trace"));
        assert_eq!(
            response.reasoning_meta,
            Some(ReasoningMeta {
                wire_field: Some("reasoning".to_owned()),
                opaque: vec![opaque_a, opaque_b],
            })
        );
    }

    #[test]
    fn folds_opaque_only_reasoning_without_text() {
        let opaque = OpaqueReasoning {
            format: "redacted".to_owned(),
            payload_json: "{\"data\":\"abc\"}".to_owned(),
        };
        let stream: Box<dyn ModelStream> = Box::new(VecModelStream::from_chunks([
            Ok(StreamChunk::ReasoningMetadata {
                wire_field: None,
                opaque: Some(opaque.clone()),
            }),
            Ok(StreamChunk::TextDelta {
                delta: "answer".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::Stop,
            }),
        ]));

        let response = block_on(collect_model_stream(
            stream,
            &CancellationToken::new(),
            |_| {},
        ))
        .expect("collect stream");
        assert_eq!(response.reasoning, None);
        assert_eq!(
            response.reasoning_meta,
            Some(ReasoningMeta {
                wire_field: None,
                opaque: vec![opaque],
            })
        );
    }

    #[test]
    fn folds_refusal_deltas_and_locks_first_response_id() {
        let stream: Box<dyn ModelStream> = Box::new(VecModelStream::from_chunks([
            Ok(StreamChunk::ResponseMetadata {
                response_id: Some("resp_first".to_owned()),
            }),
            Ok(StreamChunk::ResponseMetadata {
                response_id: Some("resp_second".to_owned()),
            }),
            Ok(StreamChunk::RefusalDelta {
                delta: "Cannot comply ".to_owned(),
            }),
            Ok(StreamChunk::RefusalDelta {
                delta: "with policy.".to_owned(),
            }),
            Ok(StreamChunk::Done {
                finish_reason: FinishReason::ContentFilter,
            }),
        ]));

        let response = block_on(collect_model_stream(
            stream,
            &CancellationToken::new(),
            |_| {},
        ))
        .expect("collect stream");
        assert_eq!(response.provider_response_id.as_deref(), Some("resp_first"));
        assert_eq!(
            response.refusal.as_deref(),
            Some("Cannot comply with policy.")
        );
        assert_eq!(response.finish_reason, FinishReason::ContentFilter);
    }
}
