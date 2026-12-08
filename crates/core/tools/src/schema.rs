use std::collections::BTreeSet;
use std::collections::VecDeque;

use hameo_llm::ToolSchema;
use hameo_llm::normalize_strict_json_schema;
use serde_json::Map;
use serde_json::Value;
use serde_json::json;

use crate::pipeline::ToolError;
use crate::pipeline::ToolSpec;

/// Default UTF-8 byte budget for compacted tool parameter schemas.
pub const DEFAULT_MAX_TOOL_SCHEMA_BYTES: usize = 5_000;

const MAX_COMPACT_SCHEMA_DEPTH: usize = 3;
const DEFINITION_TABLES: [&str; 2] = ["$defs", "definitions"];
const COMPOSITION_KEYS: [&str; 3] = ["anyOf", "oneOf", "allOf"];

/// Policy governing how [`ToolSpec`] parameter schemas are sanitized, bounded,
/// and optionally lowered to strict constrained-decoding compatibility.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolSchemaPolicy {
    pub sanitize: bool,
    pub max_schema_bytes: Option<usize>,
    pub prefer_strict: bool,
}

impl Default for ToolSchemaPolicy {
    fn default() -> Self {
        Self {
            sanitize: true,
            max_schema_bytes: Some(DEFAULT_MAX_TOOL_SCHEMA_BYTES),
            prefer_strict: false,
        }
    }
}

impl ToolSchemaPolicy {
    /// Creates a no-op passthrough policy performing no sanitization, compaction, or strict lowering.
    #[must_use]
    pub const fn passthrough() -> Self {
        Self {
            sanitize: false,
            max_schema_bytes: None,
            prefer_strict: false,
        }
    }

    /// Configures best-effort strict schema normalization when a tool leaves `strict` unset.
    #[must_use]
    pub const fn with_prefer_strict(mut self, prefer: bool) -> Self {
        self.prefer_strict = prefer;
        self
    }

    /// Configures the serialized UTF-8 byte threshold triggering progressive schema compaction.
    #[must_use]
    pub const fn with_max_schema_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.max_schema_bytes = max_bytes;
        self
    }
}

/// Converts a [`ToolSpec`] into a model-ready [`ToolSchema`] according to `policy`.
///
/// # Errors
/// Returns [`ToolError::InvalidArguments`] when `spec.strict == Some(true)` and the
/// parameter schema violates strict constrained-decoding rules.
pub fn prepare_tool_schema(
    spec: &ToolSpec,
    policy: &ToolSchemaPolicy,
) -> Result<ToolSchema, ToolError> {
    let mut schema = spec.parameters_schema.clone();

    if policy.sanitize {
        sanitize_schema(&mut schema);
        prune_unreachable_definitions(&mut schema);
    }

    if let Some(max_bytes) = policy.max_schema_bytes {
        compact_schema_to_budget(&mut schema, max_bytes);
    }

    let strict = match spec.strict {
        Some(true) => {
            schema = normalize_strict_json_schema(&schema).map_err(|err| {
                ToolError::InvalidArguments(format!(
                    "tool `{}` schema is incompatible with strict mode: {err}",
                    spec.name
                ))
            })?;
            Some(true)
        }
        Some(false) => Some(false),
        None if policy.prefer_strict => match normalize_strict_json_schema(&schema) {
            Ok(normalized) => {
                schema = normalized;
                Some(true)
            }
            Err(_) => None,
        },
        None => None,
    };

    Ok(ToolSchema {
        name: spec.name.clone(),
        description: spec.description.clone(),
        parameters_schema: schema,
        strict,
    })
}

fn sanitize_schema(value: &mut Value) {
    match value {
        Value::Bool(_) => {
            *value = json!({ "type": "string" });
        }
        Value::Array(items) => {
            for item in items {
                sanitize_schema(item);
            }
        }
        Value::Object(map) => {
            sanitize_object_node(map);
        }
        _ => {}
    }
}

fn sanitize_object_node(map: &mut Map<String, Value>) {
    for_each_child_schema_mut(map, true, &mut sanitize_schema);

    if let Some(const_val) = map.remove("const") {
        map.entry("enum".to_owned())
            .or_insert_with(|| Value::Array(vec![const_val]));
    }

    let has_type = map.contains_key("type");
    let has_ref = map.contains_key("$ref");
    let has_composition = has_composition_keyword(map);

    if has_type || has_ref || has_composition {
        return;
    }

    if let Some(inferred) = infer_missing_schema_type(map) {
        map.insert("type".to_owned(), Value::String(inferred.to_owned()));
    } else {
        map.clear();
    }
}

fn infer_missing_schema_type(map: &Map<String, Value>) -> Option<&'static str> {
    if map.contains_key("properties")
        || map.contains_key("required")
        || map.contains_key("additionalProperties")
    {
        return Some("object");
    }
    if map.contains_key("items") || map.contains_key("prefixItems") {
        return Some("array");
    }
    if map.contains_key("format") {
        return Some("string");
    }
    if let Some(Value::Array(values)) = map.get("enum") {
        if !values.is_empty() && values.iter().all(Value::is_boolean) {
            return Some("boolean");
        }
        if !values.is_empty()
            && values
                .iter()
                .all(|v| v.as_i64().is_some() || v.as_u64().is_some())
        {
            return Some("integer");
        }
        if !values.is_empty() && values.iter().all(Value::is_number) {
            return Some("number");
        }
        return Some("string");
    }
    if map.contains_key("minimum")
        || map.contains_key("maximum")
        || map.contains_key("exclusiveMinimum")
        || map.contains_key("exclusiveMaximum")
        || map.contains_key("multipleOf")
    {
        return Some("number");
    }
    None
}

fn has_composition_keyword(map: &Map<String, Value>) -> bool {
    COMPOSITION_KEYS.iter().any(|key| map.contains_key(*key))
}

fn for_each_child_schema_mut<F>(map: &mut Map<String, Value>, include_defs: bool, visitor: &mut F)
where
    F: FnMut(&mut Value),
{
    if let Some(Value::Object(props)) = map.get_mut("properties") {
        for prop_schema in props.values_mut() {
            visitor(prop_schema);
        }
    }
    if let Some(ap) = map.get_mut("additionalProperties")
        && !ap.is_boolean()
    {
        visitor(ap);
    }
    for key in ["items", "prefixItems", "anyOf", "oneOf", "allOf"] {
        if let Some(child) = map.get_mut(key) {
            visitor(child);
        }
    }
    if include_defs {
        for table in DEFINITION_TABLES {
            if let Some(Value::Object(defs)) = map.get_mut(table) {
                for def_schema in defs.values_mut() {
                    visitor(def_schema);
                }
            }
        }
    }
}

fn prune_unreachable_definitions(root: &mut Value) {
    let Some(root_obj) = root.as_object_mut() else {
        return;
    };

    let has_any_defs = DEFINITION_TABLES
        .iter()
        .any(|table| root_obj.contains_key(*table));
    if !has_any_defs {
        return;
    }

    let mut queue = VecDeque::new();
    let mut visited: BTreeSet<(String, String)> = BTreeSet::new();

    collect_local_refs_excluding_tables(root_obj, &mut queue);

    while let Some((table, name)) = queue.pop_front() {
        let key = (table.clone(), name.clone());
        if !visited.insert(key) {
            continue;
        }
        if let Some(def_val) = root_obj
            .get(&table)
            .and_then(Value::as_object)
            .and_then(|tbl| tbl.get(&name))
        {
            collect_local_refs_in_value(def_val, &mut queue);
        }
    }

    for table in DEFINITION_TABLES {
        let remove_table = if let Some(Value::Object(tbl)) = root_obj.get_mut(table) {
            tbl.retain(|name, _| visited.contains(&(table.to_owned(), name.clone())));
            tbl.is_empty()
        } else {
            false
        };
        if remove_table {
            root_obj.remove(table);
        }
    }
}

fn collect_local_refs_excluding_tables(
    map: &Map<String, Value>,
    queue: &mut VecDeque<(String, String)>,
) {
    if let Some(parsed) = map
        .get("$ref")
        .and_then(Value::as_str)
        .and_then(parse_local_definition_ref)
    {
        queue.push_back(parsed);
    }

    for (key, val) in map {
        if DEFINITION_TABLES.contains(&key.as_str()) {
            continue;
        }
        collect_local_refs_in_value(val, queue);
    }
}

fn collect_local_refs_in_value(value: &Value, queue: &mut VecDeque<(String, String)>) {
    match value {
        Value::Array(items) => {
            for item in items {
                collect_local_refs_in_value(item, queue);
            }
        }
        Value::Object(map) => {
            if let Some(parsed) = map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(parse_local_definition_ref)
            {
                queue.push_back(parsed);
            }
            for child in map.values() {
                collect_local_refs_in_value(child, queue);
            }
        }
        _ => {}
    }
}

fn parse_local_definition_ref(raw_ref: &str) -> Option<(String, String)> {
    for table in DEFINITION_TABLES {
        let prefix = format!("#/{table}/");
        if let Some(encoded_name) = raw_ref.strip_prefix(&prefix)
            && !encoded_name.is_empty()
            && !encoded_name.contains('/')
        {
            let decoded = encoded_name.replace("~1", "/").replace("~0", "~");
            return Some((table.to_owned(), decoded));
        }
    }
    None
}

type CompactionPass = fn(&mut Value);

const COMPACTION_PASSES: &[CompactionPass] = &[
    strip_descriptions,
    drop_local_definitions,
    collapse_deep_objects_from_root,
    prune_compositions,
];

fn compact_schema_to_budget(schema: &mut Value, max_bytes: usize) {
    for pass in COMPACTION_PASSES {
        let current_bytes = serde_json::to_vec(schema).map_or(usize::MAX, |bytes| bytes.len());
        if current_bytes <= max_bytes {
            return;
        }
        pass(schema);
    }
}

fn strip_descriptions(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                strip_descriptions(item);
            }
        }
        Value::Object(map) => {
            map.remove("description");
            for_each_child_schema_mut(map, true, &mut strip_descriptions);
        }
        _ => {}
    }
}

fn drop_local_definitions(value: &mut Value) {
    rewrite_local_refs_to_empty(value);
    if let Value::Object(map) = value {
        for table in DEFINITION_TABLES {
            map.remove(table);
        }
    }
}

fn rewrite_local_refs_to_empty(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                rewrite_local_refs_to_empty(item);
            }
        }
        Value::Object(map) => {
            if map
                .get("$ref")
                .and_then(Value::as_str)
                .and_then(parse_local_definition_ref)
                .is_some()
            {
                *value = json!({});
                return;
            }
            for_each_child_schema_mut(map, false, &mut rewrite_local_refs_to_empty);
        }
        _ => {}
    }
}

fn collapse_deep_objects_from_root(value: &mut Value) {
    collapse_deep_objects(value, 0);
}

fn collapse_deep_objects(value: &mut Value, depth: usize) {
    match value {
        Value::Array(items) => {
            for item in items {
                collapse_deep_objects(item, depth);
            }
        }
        Value::Object(map) => {
            if depth >= MAX_COMPACT_SCHEMA_DEPTH && is_complex_schema_object(map) {
                *value = json!({});
                return;
            }
            for_each_child_schema_mut(map, false, &mut |child| {
                collapse_deep_objects(child, depth + 1);
            });
        }
        _ => {}
    }
}

fn is_complex_schema_object(map: &Map<String, Value>) -> bool {
    COMPOSITION_KEYS.iter().any(|k| map.contains_key(*k))
        || map.contains_key("properties")
        || map.contains_key("additionalProperties")
        || map.contains_key("items")
        || map.contains_key("prefixItems")
        || map.contains_key("$ref")
}

fn prune_compositions(value: &mut Value) {
    match value {
        Value::Array(items) => {
            for item in items {
                prune_compositions(item);
            }
        }
        Value::Object(map) => {
            if has_composition_keyword(map) {
                *value = json!({});
                return;
            }
            for_each_child_schema_mut(map, false, &mut prune_compositions);
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use serde_json::json;

    use super::DEFAULT_MAX_TOOL_SCHEMA_BYTES;
    use super::ToolSchemaPolicy;
    use super::prepare_tool_schema;
    use crate::pipeline::ToolError;
    use crate::pipeline::ToolSpec;

    fn sample_spec(schema: serde_json::Value, strict: Option<bool>) -> ToolSpec {
        ToolSpec {
            name: "sample_tool".to_owned(),
            description: "sample description".to_owned(),
            parameters_schema: schema,
            effect: EffectDeclaration {
                effect_class: EffectClass::ReadOnly,
                resource_scope: "test".to_owned(),
                requires_idempotency_key: false,
            },
            strict,
        }
    }

    #[test]
    fn sanitizes_booleans_const_missing_types_and_prunes_unreachable_defs() {
        let raw = json!({
            "properties": {
                "mode": { "const": "fast" },
                "flag": true,
                "count": { "minimum": 1 },
                "node": { "$ref": "#/$defs/Used" },
                "description": { "type": "string", "description": "parameter named description" }
            },
            "$defs": {
                "Used": {
                    "properties": {
                        "nested": { "$ref": "#/$defs/Transitive" }
                    }
                },
                "Transitive": {
                    "format": "uuid"
                },
                "Unused": {
                    "type": "string"
                }
            }
        });

        let prepared = prepare_tool_schema(&sample_spec(raw, None), &ToolSchemaPolicy::default())
            .expect("prepare schema");
        let s = &prepared.parameters_schema;

        assert_eq!(s["type"], "object");
        assert_eq!(s["properties"]["mode"]["enum"], json!(["fast"]));
        assert_eq!(s["properties"]["mode"]["type"], "string");
        assert!(s["properties"]["mode"].get("const").is_none());
        assert_eq!(s["properties"]["flag"], json!({ "type": "string" }));
        assert_eq!(s["properties"]["count"]["type"], "number");
        assert_eq!(s["properties"]["description"]["type"], "string");
        assert!(s["$defs"].get("Used").is_some());
        assert!(s["$defs"].get("Transitive").is_some());
        assert!(s["$defs"].get("Unused").is_none());
        assert_eq!(s["$defs"]["Used"]["type"], "object");
        assert_eq!(s["$defs"]["Transitive"]["type"], "string");
        assert_eq!(prepared.strict, None);
    }

    #[test]
    fn compacts_oversized_schemas_while_preserving_property_named_description() {
        let long_desc = "x".repeat(400);
        let raw = json!({
            "type": "object",
            "description": long_desc,
            "properties": {
                "description": {
                    "type": "string",
                    "description": long_desc
                },
                "deep": {
                    "type": "object",
                    "description": long_desc,
                    "properties": {
                        "level2": {
                            "type": "object",
                            "description": long_desc,
                            "properties": {
                                "level3": {
                                    "type": "object",
                                    "properties": {
                                        "leaf": { "type": "string" }
                                    }
                                }
                            }
                        }
                    }
                },
                "choice": {
                    "anyOf": [
                        { "type": "string", "description": long_desc },
                        { "type": "integer", "description": long_desc }
                    ]
                },
                "ref_field": { "$ref": "#/$defs/LargeDef" }
            },
            "$defs": {
                "LargeDef": {
                    "type": "object",
                    "description": long_desc,
                    "properties": {
                        "a": { "type": "string", "description": long_desc }
                    }
                }
            }
        });

        let policy = ToolSchemaPolicy::default().with_max_schema_bytes(Some(250));
        let prepared = prepare_tool_schema(&sample_spec(raw, None), &policy).expect("compact");
        let bytes = serde_json::to_vec(&prepared.parameters_schema)
            .expect("serialize")
            .len();

        assert!(bytes <= 250, "expected <= 250 bytes, got {bytes}");
        // Parameter literally named "description" must survive strip_descriptions!
        assert!(
            prepared.parameters_schema["properties"]
                .get("description")
                .is_some()
        );
        assert!(prepared.parameters_schema.get("$defs").is_none());
        assert_eq!(
            prepared.parameters_schema["properties"]["ref_field"],
            json!({})
        );
    }

    #[test]
    fn strict_mode_normalizes_compatible_and_rejects_explicit_incompatible_schemas() {
        let compat = json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "limit": { "type": "integer" }
            },
            "required": ["path"]
        });

        // Default policy leaves strict unset.
        let default_res = prepare_tool_schema(
            &sample_spec(compat.clone(), None),
            &ToolSchemaPolicy::default(),
        )
        .expect("default");
        assert_eq!(default_res.strict, None);

        // prefer_strict enables strict and normalizes optional property into nullable anyOf.
        let preferred = prepare_tool_schema(
            &sample_spec(compat.clone(), None),
            &ToolSchemaPolicy::default().with_prefer_strict(true),
        )
        .expect("prefer strict");
        assert_eq!(preferred.strict, Some(true));
        assert_eq!(
            preferred.parameters_schema["additionalProperties"],
            json!(false)
        );
        assert_eq!(
            preferred.parameters_schema["required"],
            json!(["limit", "path"])
        );
        assert_eq!(
            preferred.parameters_schema["properties"]["limit"],
            json!({ "anyOf": [{ "type": "integer" }, { "type": "null" }] })
        );

        // Explicit spec.strict == Some(false) overrides prefer_strict.
        let opted_out = prepare_tool_schema(
            &sample_spec(compat, Some(false)),
            &ToolSchemaPolicy::default().with_prefer_strict(true),
        )
        .expect("explicit false");
        assert_eq!(opted_out.strict, Some(false));

        // Incompatible schema using oneOf:
        let incompat = json!({
            "type": "object",
            "properties": {
                "value": { "oneOf": [{ "type": "string" }, { "type": "integer" }] }
            },
            "required": ["value"]
        });

        // Under prefer_strict, degrades cleanly to strict: None.
        let degraded = prepare_tool_schema(
            &sample_spec(incompat.clone(), None),
            &ToolSchemaPolicy::default().with_prefer_strict(true),
        )
        .expect("degrade gracefully");
        assert_eq!(degraded.strict, None);

        // Under explicit spec.strict == Some(true), fails fast with ToolError::InvalidArguments.
        let err = prepare_tool_schema(
            &sample_spec(incompat, Some(true)),
            &ToolSchemaPolicy::default(),
        )
        .expect_err("explicit strict must fail on oneOf");
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        assert_eq!(
            ToolSchemaPolicy::default().max_schema_bytes,
            Some(DEFAULT_MAX_TOOL_SCHEMA_BYTES)
        );
    }
}
