use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::sync::Mutex;

use serde_json::Map;
use serde_json::Value;
use serde_json::json;

/// Maximum number of per-`(scope_key, model)` continuation baselines retained in memory.
pub(crate) const MAX_CONTINUATION_ENTRIES: usize = 256;

const DEFAULT_SCOPE_KEY: &str = "__default__";

/// Composite key isolating continuation state by session/scope and target model.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct ContinuationKey {
    pub scope_key: String,
    pub model: String,
}

impl ContinuationKey {
    pub(crate) fn new(scope_key: Option<&str>, model: &str) -> Self {
        let normalized_scope = scope_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_SCOPE_KEY);
        Self {
            scope_key: normalized_scope.to_owned(),
            model: model.trim().to_owned(),
        }
    }
}

/// Decision produced by [`ResponsesContinuationStore::plan_request`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ContinuationPlan {
    Full,
    Incremental {
        previous_response_id: String,
        delta_input: Vec<Value>,
    },
}

#[derive(Clone, Debug)]
struct ContinuationEntry {
    response_id: String,
    invariant_fingerprint: String,
    baseline_items: Vec<Value>,
}

#[derive(Default)]
struct StoreInner {
    entries: BTreeMap<ContinuationKey, ContinuationEntry>,
    order: VecDeque<ContinuationKey>,
}

/// Transport-agnostic checkpoint store tracking last completed OpenAI Responses items per `(scope_key, model)`.
///
/// Guards its interior state with a synchronous [`Mutex`]; callers must never hold its lock
/// across `.await` points.
#[derive(Default)]
pub(crate) struct ResponsesContinuationStore {
    inner: Mutex<StoreInner>,
}

impl ResponsesContinuationStore {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn plan_request(
        &self,
        key: &ContinuationKey,
        invariant_fingerprint: &str,
        full_input: &[Value],
    ) -> ContinuationPlan {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(entry) = inner.entries.get(key) else {
            return ContinuationPlan::Full;
        };
        if entry.invariant_fingerprint != invariant_fingerprint {
            return ContinuationPlan::Full;
        }
        let prefix_len = entry.baseline_items.len();
        if full_input.len() <= prefix_len {
            return ContinuationPlan::Full;
        }
        for (idx, expected) in entry.baseline_items.iter().enumerate() {
            if comparable_responses_item(&full_input[idx]).as_ref() != Some(expected) {
                return ContinuationPlan::Full;
            }
        }
        ContinuationPlan::Incremental {
            previous_response_id: entry.response_id.clone(),
            delta_input: full_input[prefix_len..].to_vec(),
        }
    }

    pub(crate) fn record_completed(
        &self,
        key: ContinuationKey,
        response_id: String,
        invariant_fingerprint: String,
        sent_full_input: &[Value],
        server_output_items: &[Value],
    ) {
        if response_id.trim().is_empty() {
            return;
        }
        let mut baseline_items: Vec<Value> = sent_full_input
            .iter()
            .filter_map(comparable_responses_item)
            .collect();
        baseline_items.extend(
            server_output_items
                .iter()
                .filter_map(comparable_responses_item),
        );

        let entry = ContinuationEntry {
            response_id,
            invariant_fingerprint,
            baseline_items,
        };

        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if inner.entries.contains_key(&key) {
            inner.order.retain(|existing| existing != &key);
        } else {
            while inner.entries.len() >= MAX_CONTINUATION_ENTRIES {
                let Some(evict_key) = inner.order.pop_front() else {
                    break;
                };
                inner.entries.remove(&evict_key);
            }
        }
        inner.order.push_back(key.clone());
        inner.entries.insert(key, entry);
    }

    pub(crate) fn invalidate(&self, key: &ContinuationKey) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if inner.entries.remove(key).is_some() {
            inner.order.retain(|existing| existing != key);
        }
    }
}

pub(crate) fn canonical_json_string(value: &Value) -> String {
    canonicalize_value(value).to_string()
}

pub(crate) fn canonical_invariant_fingerprint(body: &Map<String, Value>) -> String {
    let mut filtered = Map::new();
    for (k, v) in body {
        if matches!(
            k.as_str(),
            "input" | "previous_response_id" | "conversation" | "stream"
        ) {
            continue;
        }
        filtered.insert(k.clone(), canonicalize_value(v));
    }
    Value::Object(filtered).to_string()
}

fn canonicalize_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> = map
                .iter()
                .map(|(k, v)| (k.clone(), canonicalize_value(v)))
                .collect();
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k, v);
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(canonicalize_value).collect()),
        other => other.clone(),
    }
}

/// Normalizes an input or server output item into a canonical representation for prefix matching.
///
/// Strips ephemeral server fields (`id`, `status`, `annotations`, `logprobs`, `parsed`), normalizes
/// JSON `arguments` whitespace/key order on `function_call`, and ignores server-only item types such
/// as `reasoning` so assembled histories compare cleanly against prior completed steps.
pub(crate) fn comparable_responses_item(item: &Value) -> Option<Value> {
    let obj = item.as_object()?;
    let item_type = obj.get("type").and_then(Value::as_str)?;
    match item_type {
        "message" => {
            let role = obj.get("role").and_then(Value::as_str)?;
            let raw_content = obj.get("content")?;
            let normalized_parts: Vec<Value> = match raw_content {
                Value::String(text) => {
                    let part_type = if role == "assistant" {
                        "output_text"
                    } else {
                        "input_text"
                    };
                    vec![json!({ "type": part_type, "text": text })]
                }
                Value::Array(parts) => parts
                    .iter()
                    .filter_map(|part| {
                        let p_obj = part.as_object()?;
                        let p_type = p_obj.get("type").and_then(Value::as_str)?;
                        if !matches!(p_type, "input_text" | "output_text") {
                            return None;
                        }
                        let text = p_obj.get("text").and_then(Value::as_str)?;
                        Some(json!({ "type": p_type, "text": text }))
                    })
                    .collect(),
                _ => return None,
            };
            if normalized_parts.is_empty() {
                return None;
            }
            Some(canonicalize_value(&json!({
                "type": "message",
                "role": role,
                "content": normalized_parts,
            })))
        }
        "function_call" => {
            let call_id = obj.get("call_id").and_then(Value::as_str)?;
            let name = obj.get("name").and_then(Value::as_str)?;
            let raw_args = obj
                .get("arguments")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let normalized_args = match serde_json::from_str::<Value>(raw_args) {
                Ok(parsed) => canonical_json_string(&parsed),
                Err(_) => raw_args.to_owned(),
            };
            Some(canonicalize_value(&json!({
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": normalized_args,
            })))
        }
        "function_call_output" => {
            let call_id = obj.get("call_id").and_then(Value::as_str)?;
            let output = obj.get("output")?;
            Some(canonicalize_value(&json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output,
            })))
        }
        "configuration_update" => Some(canonicalize_value(item)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::ContinuationKey;
    use super::ContinuationPlan;
    use super::MAX_CONTINUATION_ENTRIES;
    use super::ResponsesContinuationStore;
    use super::canonical_invariant_fingerprint;
    use super::comparable_responses_item;

    fn sample_body(temp: f64) -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        map.insert("model".to_owned(), json!("gpt-5"));
        map.insert("temperature".to_owned(), json!(temp));
        map.insert("stream".to_owned(), json!(true));
        map.insert("input".to_owned(), json!([]));
        map
    }

    #[test]
    fn plans_incremental_delta_and_resets_on_invariant_or_history_change() {
        let store = ResponsesContinuationStore::new();
        let key = ContinuationKey::new(Some("sess-1"), "gpt-5");
        let fp1 = canonical_invariant_fingerprint(&sample_body(0.2));

        let step1_input = vec![json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "hello" }]
        })];
        assert_eq!(
            store.plan_request(&key, &fp1, &step1_input),
            ContinuationPlan::Full
        );

        let server_output = vec![
            json!({
                "id": "rs_1",
                "type": "reasoning",
                "summary": []
            }),
            json!({
                "id": "fc_1",
                "type": "function_call",
                "status": "completed",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": "{ \"b\": 2, \"a\": 1 }"
            }),
        ];
        store.record_completed(
            key.clone(),
            "resp_1".to_owned(),
            fp1.clone(),
            &step1_input,
            &server_output,
        );

        let step2_input = vec![
            step1_input[0].clone(),
            json!({
                "type": "function_call",
                "call_id": "call_1",
                "name": "read_file",
                "arguments": "{\"a\":1,\"b\":2}"
            }),
            json!({
                "type": "function_call_output",
                "call_id": "call_1",
                "output": "file contents"
            }),
        ];
        assert_eq!(
            store.plan_request(&key, &fp1, &step2_input),
            ContinuationPlan::Incremental {
                previous_response_id: "resp_1".to_owned(),
                delta_input: vec![step2_input[2].clone()],
            }
        );

        // Invariant parameter change resets to Full.
        let fp2 = canonical_invariant_fingerprint(&sample_body(0.7));
        assert_eq!(
            store.plan_request(&key, &fp2, &step2_input),
            ContinuationPlan::Full
        );

        // Equal-length (no new items) resets to Full rather than emitting empty delta.
        assert_eq!(
            store.plan_request(&key, &fp1, &step2_input[..2]),
            ContinuationPlan::Full
        );

        // Rewritten earlier history resets to Full.
        let mut modified = step2_input.clone();
        modified[0] = json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "tampered" }]
        });
        assert_eq!(
            store.plan_request(&key, &fp1, &modified),
            ContinuationPlan::Full
        );

        // Scope/model isolation & invalidation.
        let other_scope = ContinuationKey::new(Some("sess-2"), "gpt-5");
        assert_eq!(
            store.plan_request(&other_scope, &fp1, &step2_input),
            ContinuationPlan::Full
        );
        store.invalidate(&key);
        assert_eq!(
            store.plan_request(&key, &fp1, &step2_input),
            ContinuationPlan::Full
        );

        // Non-replayed server items like `reasoning` and ephemeral fields are stripped.
        assert!(comparable_responses_item(&json!({ "type": "reasoning" })).is_none());
        assert_eq!(
            comparable_responses_item(&json!({
                "id": "msg_99",
                "type": "message",
                "status": "completed",
                "role": "assistant",
                "content": [{ "type": "output_text", "text": "done", "annotations": [] }]
            })),
            Some(json!({
                "content": [{ "text": "done", "type": "output_text" }],
                "role": "assistant",
                "type": "message"
            }))
        );
    }

    #[test]
    fn enforces_fifo_entry_limit() {
        let store = ResponsesContinuationStore::new();
        let fp = canonical_invariant_fingerprint(&sample_body(0.0));
        let input = vec![json!({
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": "hi" }]
        })];
        let next_input = vec![
            input[0].clone(),
            json!({
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": "follow up" }]
            }),
        ];

        for idx in 0..=MAX_CONTINUATION_ENTRIES {
            let key = ContinuationKey::new(Some(&format!("s-{idx}")), "gpt-5");
            store.record_completed(key, format!("resp-{idx}"), fp.clone(), &input, &[]);
        }

        let evicted_key = ContinuationKey::new(Some("s-0"), "gpt-5");
        assert_eq!(
            store.plan_request(&evicted_key, &fp, &next_input),
            ContinuationPlan::Full
        );
        let kept_key =
            ContinuationKey::new(Some(&format!("s-{MAX_CONTINUATION_ENTRIES}")), "gpt-5");
        assert!(matches!(
            store.plan_request(&kept_key, &fp, &next_input),
            ContinuationPlan::Incremental { previous_response_id, .. }
                if previous_response_id == format!("resp-{MAX_CONTINUATION_ENTRIES}")
        ));
    }
}
