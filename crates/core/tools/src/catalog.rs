use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectDeclaration;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionProjection;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use serde_json::json;

use crate::output::ToolExecutionOutput;
use crate::pipeline::ToolCallContext;
use crate::pipeline::ToolError;
use crate::pipeline::ToolExecutionRequest;
use crate::pipeline::ToolHandler;
use crate::pipeline::ToolSpec;
use crate::registry::ToolRegistry;

/// Reserved tool name synthesized automatically by [`ToolCatalog`] whenever deferred tools exist.
pub const TOOL_SEARCH_NAME: &str = "tool_search";

/// Default maximum number of matches returned by built-in `tool_search`.
pub const DEFAULT_TOOL_SEARCH_LIMIT: usize = 5;

/// Hard upper bound enforced by built-in `tool_search`.
pub const MAX_TOOL_SEARCH_LIMIT: usize = 20;

/// Visibility tier determining when a tool's schema is advertised to model requests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    /// Included in every step's model request from the beginning of the session.
    #[default]
    AlwaysLoaded,
    /// Omitted from initial model requests until explicitly activated via discovery events.
    Deferred,
}

/// Catalog registration metadata attached to a [`ToolHandler`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolRegistrationOptions {
    pub namespace: Option<String>,
    pub exposure: ToolExposure,
    pub tags: Vec<String>,
}

impl ToolRegistrationOptions {
    /// Registers an [`ToolExposure::AlwaysLoaded`] tool without namespace or tags.
    #[must_use]
    pub fn always_loaded() -> Self {
        Self::default()
    }

    /// Registers a [`ToolExposure::Deferred`] tool discovered on demand via `tool_search`.
    #[must_use]
    pub fn deferred() -> Self {
        Self {
            exposure: ToolExposure::Deferred,
            ..Self::default()
        }
    }

    /// Sets logical namespace metadata used for grouping and search filtering.
    #[must_use]
    pub fn with_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    /// Attaches discovery tags matched by [`ToolCatalog::search`].
    #[must_use]
    pub fn with_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }
}

/// Read-only metadata snapshot describing one tool registered in a [`ToolCatalog`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCatalogEntryInfo {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub exposure: ToolExposure,
    pub description: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

/// Ranked candidate returned by [`ToolCatalog::search`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSearchMatch {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub exposure: ToolExposure,
    pub description: String,
    pub score: u32,
}

/// Activation payload extracted from a post-hooked `tool_search` [`ToolExecutionOutput`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSearchActivation {
    pub tool_names: Vec<String>,
    pub query: Option<String>,
}

/// Extracts tool activation details produced by built-in `tool_search`.
#[must_use]
pub fn extract_tool_search_activation(
    output: &ToolExecutionOutput,
) -> Option<ToolSearchActivation> {
    let meta = output.metadata.as_ref()?.as_object()?;
    let raw_names = meta.get("activated_tool_names")?.as_array()?;
    let mut tool_names = Vec::with_capacity(raw_names.len());
    for entry in raw_names {
        if let Some(name) = entry.as_str() {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                tool_names.push(trimmed.to_owned());
            }
        }
    }
    if tool_names.is_empty() {
        return None;
    }
    let query = meta
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(ToolSearchActivation { tool_names, query })
}

/// Prompt-cache-stable active tool plan frozen at the start of one agent step.
///
/// Order guarantee:
/// 1. All `AlwaysLoaded` tools sorted by tool name.
/// 2. Built-in `tool_search` when the catalog has at least one `Deferred` tool.
/// 3. Activated `Deferred` tools in exact first-activation append-only order.
#[derive(Clone, Debug, Default)]
pub struct StepToolPlan {
    specs: Vec<ToolSpec>,
    active_names: BTreeSet<String>,
}

impl StepToolPlan {
    /// Returns the ordered tool specifications exposed to the model for this step.
    #[must_use]
    pub fn specs(&self) -> &[ToolSpec] {
        &self.specs
    }

    /// Consumes the plan and returns its ordered [`ToolSpec`] list.
    #[must_use]
    pub fn into_specs(self) -> Vec<ToolSpec> {
        self.specs
    }

    /// Returns the ordered tool names exposed to the model for this step.
    #[must_use]
    pub fn tool_names(&self) -> Vec<String> {
        self.specs.iter().map(|spec| spec.name.clone()).collect()
    }

    /// Returns `true` when `name` is active in this step's plan.
    #[must_use]
    pub fn is_active(&self, name: &str) -> bool {
        self.active_names.contains(name)
    }

    /// Number of exposed tools in this step's plan.
    #[must_use]
    pub fn len(&self) -> usize {
        self.specs.len()
    }

    /// Returns `true` when zero tools are exposed in this step's plan.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }
}

/// Event-sourced projection folding [`SessionEventPayload::ToolsActivated`] events while
/// deduplicating tool names and strictly preserving first-activation append-only order.
#[derive(Debug, Default)]
pub struct ActivatedToolsProjection {
    ordered: Vec<String>,
    seen: BTreeSet<String>,
}

impl ActivatedToolsProjection {
    /// Creates an empty projection.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SessionProjection for ActivatedToolsProjection {
    type Output = Vec<String>;

    fn apply(&mut self, event: &SessionEventEnvelope) {
        if let SessionEventPayload::ToolsActivated { tool_names, .. } = &event.payload {
            for name in tool_names {
                if self.seen.insert(name.clone()) {
                    self.ordered.push(name.clone());
                }
            }
        }
    }

    fn finish(self) -> Self::Output {
        self.ordered
    }
}

#[derive(Clone)]
struct CatalogRecord {
    handler: Arc<dyn ToolHandler>,
    namespace: Option<String>,
    exposure: ToolExposure,
    tags: Vec<String>,
}

/// Namespace-aware tool catalog managing always-loaded and deferred tool exposure tiers.
#[derive(Clone, Default)]
pub struct ToolCatalog {
    entries: BTreeMap<String, CatalogRecord>,
    deferred_count: usize,
}

impl ToolCatalog {
    /// Creates an empty tool catalog.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an [`ToolExposure::AlwaysLoaded`] handler without namespace metadata.
    ///
    /// # Errors
    /// Returns [`ToolError::InvalidArguments`] if the tool name is blank, has surrounding
    /// whitespace, or collides with reserved `tool_search`, or [`ToolError::DuplicateTool`]
    /// if a tool with the same name is already registered.
    pub fn register(&mut self, handler: Arc<dyn ToolHandler>) -> Result<(), ToolError> {
        self.register_with_options(handler, ToolRegistrationOptions::always_loaded())
    }

    /// Registers a tool handler with explicit namespace, exposure tier, and discovery tags.
    ///
    /// # Errors
    /// Returns [`ToolError::InvalidArguments`] for invalid tool names or blank/whitespace-padded
    /// namespaces, or [`ToolError::DuplicateTool`] when a handler with the same name exists.
    pub fn register_with_options(
        &mut self,
        handler: Arc<dyn ToolHandler>,
        options: ToolRegistrationOptions,
    ) -> Result<(), ToolError> {
        let raw_name = handler.spec().name.as_str();
        let name = validate_tool_name(raw_name)?;
        let namespace = validate_optional_namespace(options.namespace)?;
        if self.entries.contains_key(name)
            || (options.exposure == ToolExposure::Deferred
                && self.entries.contains_key(TOOL_SEARCH_NAME))
        {
            return Err(ToolError::DuplicateTool(name.to_owned()));
        }

        let tags = normalize_tags(options.tags);
        if options.exposure == ToolExposure::Deferred {
            self.deferred_count += 1;
        }
        self.entries.insert(
            name.to_owned(),
            CatalogRecord {
                handler,
                namespace,
                exposure: options.exposure,
                tags,
            },
        );
        Ok(())
    }

    /// Atomically imports every handler from `registry` applying shared `options`.
    ///
    /// Validates `options.namespace`, every handler name, and duplicate collisions across both
    /// existing catalog entries and within `registry` before mutating `self`.
    ///
    /// # Errors
    /// Returns [`ToolError`] without mutating the catalog if any entry fails validation.
    pub fn register_registry(
        &mut self,
        registry: ToolRegistry,
        options: &ToolRegistrationOptions,
    ) -> Result<(), ToolError> {
        let namespace = validate_optional_namespace(options.namespace.clone())?;
        let tags = normalize_tags(options.tags.iter().cloned());
        let handlers = registry.into_handlers();

        let mut validated = Vec::with_capacity(handlers.len());
        let mut batch_names = BTreeSet::new();
        for (_, handler) in handlers {
            let name = validate_tool_name(&handler.spec().name)?;
            if !batch_names.insert(name.to_owned())
                || self.entries.contains_key(name)
                || (options.exposure == ToolExposure::Deferred
                    && self.entries.contains_key(TOOL_SEARCH_NAME))
            {
                return Err(ToolError::DuplicateTool(name.to_owned()));
            }
            validated.push((name.to_owned(), handler));
        }

        for (name, handler) in validated {
            if options.exposure == ToolExposure::Deferred {
                self.deferred_count += 1;
            }
            self.entries.insert(
                name,
                CatalogRecord {
                    handler,
                    namespace: namespace.clone(),
                    exposure: options.exposure,
                    tags: tags.clone(),
                },
            );
        }
        Ok(())
    }

    /// Returns `true` when at least one [`ToolExposure::Deferred`] tool is registered.
    #[must_use]
    pub const fn has_deferred_tools(&self) -> bool {
        self.deferred_count > 0
    }

    /// Returns `true` when `name` is registered with [`ToolExposure::Deferred`].
    #[must_use]
    pub fn is_deferred(&self, name: &str) -> bool {
        self.entries
            .get(name)
            .is_some_and(|record| record.exposure == ToolExposure::Deferred)
    }

    /// Number of explicitly registered handlers (excluding synthesized `tool_search`).
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no handlers are registered.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns all unique non-empty namespaces in deterministic sorted order.
    #[must_use]
    pub fn namespaces(&self) -> Vec<String> {
        let set: BTreeSet<String> = self
            .entries
            .values()
            .filter_map(|record| record.namespace.clone())
            .collect();
        set.into_iter().collect()
    }

    /// Returns unique namespaces containing at least one [`ToolExposure::Deferred`] tool.
    #[must_use]
    pub fn deferred_namespaces(&self) -> Vec<String> {
        let set: BTreeSet<String> = self
            .entries
            .values()
            .filter(|record| record.exposure == ToolExposure::Deferred)
            .filter_map(|record| record.namespace.clone())
            .collect();
        set.into_iter().collect()
    }

    /// Looks up catalog metadata for a registered tool by exact name.
    #[must_use]
    pub fn entry_info(&self, name: &str) -> Option<ToolCatalogEntryInfo> {
        self.entries
            .get(name)
            .map(|record| to_entry_info(name, record))
    }

    /// Lists tools belonging to `namespace` (ASCII case-insensitive) in deterministic order.
    #[must_use]
    pub fn entries_in_namespace(&self, namespace: &str) -> Vec<ToolCatalogEntryInfo> {
        let target = namespace.trim();
        if target.is_empty() {
            return Vec::new();
        }
        self.entries
            .iter()
            .filter(|(_, record)| {
                record
                    .namespace
                    .as_deref()
                    .is_some_and(|ns| ns.eq_ignore_ascii_case(target))
            })
            .map(|(name, record)| to_entry_info(name, record))
            .collect()
    }

    /// Looks up an executable [`ToolHandler`] by exact name, synthesizing built-in
    /// `tool_search` when deferred tools are present.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolHandler>> {
        if name == TOOL_SEARCH_NAME && self.has_deferred_tools() {
            return Some(Arc::new(ToolSearchHandler {
                catalog: self.clone(),
                spec: build_tool_search_spec(&self.deferred_namespaces()),
            }));
        }
        self.entries
            .get(name)
            .map(|record| Arc::clone(&record.handler))
    }

    /// Computes a prompt-cache-stable [`StepToolPlan`] from `activated_in_order`.
    #[must_use]
    pub fn plan_for_step(&self, activated_in_order: &[String]) -> StepToolPlan {
        let mut specs = Vec::new();
        let mut active_names = BTreeSet::new();

        for (name, record) in &self.entries {
            if record.exposure == ToolExposure::AlwaysLoaded {
                active_names.insert(name.clone());
                specs.push(record.handler.spec().clone());
            }
        }

        if self.has_deferred_tools() {
            let search_spec = build_tool_search_spec(&self.deferred_namespaces());
            active_names.insert(search_spec.name.clone());
            specs.push(search_spec);
        }

        for name in activated_in_order {
            if active_names.contains(name) {
                continue;
            }
            if let Some(record) = self.entries.get(name)
                && record.exposure == ToolExposure::Deferred
            {
                active_names.insert(name.clone());
                specs.push(record.handler.spec().clone());
            }
        }

        StepToolPlan {
            specs,
            active_names,
        }
    }

    /// Searches catalog tools deterministically by token/substring scoring and optional namespace.
    #[must_use]
    pub fn search(
        &self,
        query: &str,
        namespace: Option<&str>,
        limit: usize,
        deferred_only: bool,
    ) -> Vec<ToolSearchMatch> {
        if limit == 0 {
            return Vec::new();
        }

        let ns_filter = namespace.map(str::trim).filter(|s| !s.is_empty());
        let q_lower = query.trim().to_ascii_lowercase();
        let tokens = tokenize_query(query);

        let mut matches = Vec::new();
        for (name, record) in &self.entries {
            if deferred_only && record.exposure != ToolExposure::Deferred {
                continue;
            }
            if let Some(expected_ns) = ns_filter {
                let matches_ns = record
                    .namespace
                    .as_deref()
                    .is_some_and(|ns| ns.eq_ignore_ascii_case(expected_ns));
                if !matches_ns {
                    continue;
                }
            }

            let spec = record.handler.spec();
            let score = if tokens.is_empty() {
                1
            } else {
                score_entry(
                    name,
                    record.namespace.as_deref(),
                    &record.tags,
                    &spec.description,
                    &q_lower,
                    &tokens,
                )
            };

            if score == 0 {
                continue;
            }

            matches.push(ToolSearchMatch {
                name: name.clone(),
                namespace: record.namespace.clone(),
                exposure: record.exposure,
                description: spec.description.clone(),
                score,
            });
        }

        matches.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.name.cmp(&b.name)));
        matches.truncate(limit);
        matches
    }
}

impl From<ToolRegistry> for ToolCatalog {
    fn from(registry: ToolRegistry) -> Self {
        let mut catalog = Self::new();
        for (name, handler) in registry.into_handlers() {
            catalog.entries.insert(
                name,
                CatalogRecord {
                    handler,
                    namespace: None,
                    exposure: ToolExposure::AlwaysLoaded,
                    tags: Vec::new(),
                },
            );
        }
        catalog
    }
}

fn validate_tool_name(raw_name: &str) -> Result<&str, ToolError> {
    let trimmed = raw_name.trim();
    if trimmed.is_empty() {
        return Err(ToolError::InvalidArguments(
            "tool name must not be blank".to_owned(),
        ));
    }
    if trimmed != raw_name {
        return Err(ToolError::InvalidArguments(format!(
            "tool name `{raw_name}` must not contain leading or trailing whitespace"
        )));
    }
    if trimmed == TOOL_SEARCH_NAME {
        return Err(ToolError::InvalidArguments(format!(
            "tool name `{TOOL_SEARCH_NAME}` is reserved for built-in catalog discovery"
        )));
    }
    Ok(trimmed)
}

fn validate_optional_namespace(namespace: Option<String>) -> Result<Option<String>, ToolError> {
    match namespace {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ToolError::InvalidArguments(
                    "tool namespace must not be blank".to_owned(),
                ));
            }
            if trimmed != raw {
                return Err(ToolError::InvalidArguments(format!(
                    "tool namespace `{raw}` must not contain leading or trailing whitespace"
                )));
            }
            Ok(Some(raw))
        }
    }
}

fn normalize_tags<I>(tags: I) -> Vec<String>
where
    I: IntoIterator<Item = String>,
{
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    for raw in tags {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let owned = trimmed.to_owned();
        if seen.insert(owned.clone()) {
            normalized.push(owned);
        }
    }
    normalized
}

fn to_entry_info(name: &str, record: &CatalogRecord) -> ToolCatalogEntryInfo {
    ToolCatalogEntryInfo {
        name: name.to_owned(),
        namespace: record.namespace.clone(),
        exposure: record.exposure,
        description: record.handler.spec().description.clone(),
        tags: record.tags.clone(),
    }
}

fn tokenize_query(query: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut tokens = Vec::new();
    for raw in query.split(|c: char| !c.is_alphanumeric()) {
        if raw.is_empty() {
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        if seen.insert(lower.clone()) {
            tokens.push(lower);
        }
    }
    tokens
}

fn score_entry(
    name: &str,
    namespace: Option<&str>,
    tags: &[String],
    description: &str,
    q_lower: &str,
    tokens: &[String],
) -> u32 {
    let name_lower = name.to_ascii_lowercase();
    let ns_lower = namespace.map(str::to_ascii_lowercase);
    let desc_lower = description.to_ascii_lowercase();
    let tags_lower: Vec<String> = tags.iter().map(|t| t.to_ascii_lowercase()).collect();
    let name_segments: Vec<&str> = name_lower
        .split(['_', '-'])
        .filter(|s| !s.is_empty())
        .collect();

    let mut score = 0u32;
    if !q_lower.is_empty() && name_lower == q_lower {
        score += 100;
    }
    if !q_lower.is_empty() && name_lower.contains(q_lower) {
        score += 40;
    }
    if let Some(ns) = ns_lower.as_deref()
        && !q_lower.is_empty()
        && ns == q_lower
    {
        score += 30;
    }

    for token in tokens {
        if name_lower.contains(token.as_str()) {
            score += 20;
            if name_segments.contains(&token.as_str()) {
                score += 10;
            }
        }
        if let Some(ns) = ns_lower.as_deref()
            && ns.contains(token.as_str())
        {
            score += 15;
        }
        if tags_lower.contains(token) {
            score += 18;
        } else if tags_lower.iter().any(|tag| tag.contains(token.as_str())) {
            score += 10;
        }
        if desc_lower.contains(token.as_str()) {
            score += 6;
        }
    }

    score
}

fn build_tool_search_spec(deferred_namespaces: &[String]) -> ToolSpec {
    let mut description = String::from(
        "Search and activate deferred tools by capability keywords, tool name, or namespace before calling them.",
    );
    if !deferred_namespaces.is_empty() {
        let _ = write!(
            description,
            " Available deferred namespaces: {}.",
            deferred_namespaces.join(", ")
        );
    }

    ToolSpec {
        name: TOOL_SEARCH_NAME.to_owned(),
        description,
        parameters_schema: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search keywords, tool name fragment, or '*' when filtering by namespace."
                },
                "namespace": {
                    "type": "string",
                    "description": "Optional namespace filter restricting discovery to a single provider group."
                },
                "limit": {
                    "type": "integer",
                    "description": "Maximum number of deferred tools to activate (1..=20, default 5)."
                }
            },
            "required": ["query"],
            "additionalProperties": false
        }),
        effect: EffectDeclaration {
            effect_class: EffectClass::ReadOnly,
            resource_scope: "catalog:search".to_owned(),
            requires_idempotency_key: false,
        },
        strict: None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolSearchArgs {
    query: String,
    #[serde(default)]
    namespace: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

struct ToolSearchHandler {
    catalog: ToolCatalog,
    spec: ToolSpec,
}

impl ToolSearchHandler {
    fn parse_and_validate(arguments: &Value) -> Result<ToolSearchArgs, ToolError> {
        let args: ToolSearchArgs = serde_json::from_value(arguments.clone()).map_err(|err| {
            ToolError::InvalidArguments(format!("invalid `{TOOL_SEARCH_NAME}` arguments: {err}"))
        })?;
        if let Some(ns) = &args.namespace
            && ns.trim().is_empty()
        {
            return Err(ToolError::InvalidArguments(
                "namespace filter must not be blank".to_owned(),
            ));
        }
        if args.query.trim().is_empty() && args.namespace.is_none() {
            return Err(ToolError::InvalidArguments(
                "query must not be blank unless a namespace filter is provided".to_owned(),
            ));
        }
        if let Some(limit) = args.limit
            && (limit == 0 || limit > MAX_TOOL_SEARCH_LIMIT)
        {
            return Err(ToolError::InvalidArguments(format!(
                "limit must be between 1 and {MAX_TOOL_SEARCH_LIMIT}, got {limit}"
            )));
        }
        Ok(args)
    }
}

impl ToolHandler for ToolSearchHandler {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        Self::parse_and_validate(arguments).map(|_| ())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(ToolError::Cancelled);
            }

            let args = Self::parse_and_validate(&request.arguments)?;
            let trimmed_ns = args
                .namespace
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let limit = args.limit.unwrap_or(DEFAULT_TOOL_SEARCH_LIMIT);
            let matches = self.catalog.search(&args.query, trimmed_ns, limit, true);

            let trimmed_query = args.query.trim();
            let effective_query = if trimmed_query.is_empty() {
                trimmed_ns.map(|ns| format!("namespace:{ns}"))
            } else {
                Some(trimmed_query.to_owned())
            };

            let matched_names: Vec<String> = matches.iter().map(|m| m.name.clone()).collect();
            let text = if matches.is_empty() {
                let namespaces = self.catalog.deferred_namespaces();
                if namespaces.is_empty() {
                    "No matching deferred tools found.".to_owned()
                } else {
                    format!(
                        "No matching deferred tools found. Available deferred namespaces: {}.",
                        namespaces.join(", ")
                    )
                }
            } else {
                let mut out = String::new();
                let _ = writeln!(out, "Activated {} deferred tool(s):", matches.len());
                for m in &matches {
                    match m.namespace.as_deref() {
                        Some(ns) => {
                            let _ = writeln!(out, "- {} [{}]: {}", m.name, ns, m.description);
                        }
                        None => {
                            let _ = writeln!(out, "- {}: {}", m.name, m.description);
                        }
                    }
                }
                out
            };

            let summary_query = effective_query.as_deref().unwrap_or("");
            Ok(ToolExecutionOutput::text(text)
                .with_audit_summary(format!(
                    "tool_search query={summary_query:?} matched={}",
                    matched_names.len()
                ))
                .with_metadata(json!({
                    "query": effective_query,
                    "namespace": trimmed_ns,
                    "activated_tool_names": matched_names,
                })))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use hameo_protocol::EventSeq;
    use hameo_protocol::IdempotencyKey;
    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;
    use hameo_session::project_events;
    use serde_json::json;

    use super::ActivatedToolsProjection;
    use super::MAX_TOOL_SEARCH_LIMIT;
    use super::TOOL_SEARCH_NAME;
    use super::ToolCatalog;
    use super::ToolExposure;
    use super::ToolRegistrationOptions;
    use super::extract_tool_search_activation;
    use crate::output::ToolExecutionOutput;
    use crate::pipeline::ToolCallContext;
    use crate::pipeline::ToolError;
    use crate::pipeline::ToolExecutionRequest;
    use crate::pipeline::ToolHandler;
    use crate::pipeline::ToolSpec;
    use crate::registry::ToolRegistry;
    use crate::schema::ToolSchemaPolicy;
    use crate::schema::prepare_tool_schema;

    struct StubTool {
        spec: ToolSpec,
    }

    impl StubTool {
        fn read_only(name: &str, description: &str) -> Arc<Self> {
            Arc::new(Self {
                spec: ToolSpec {
                    name: name.to_owned(),
                    description: description.to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "test".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: None,
                },
            })
        }
    }

    impl ToolHandler for StubTool {
        fn spec(&self) -> &ToolSpec {
            &self.spec
        }

        fn execute<'a>(
            &'a self,
            _ctx: &'a ToolCallContext,
            _request: &'a ToolExecutionRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
            Box::pin(std::future::ready(Ok(ToolExecutionOutput::text("ok"))))
        }
    }

    fn test_ctx() -> ToolCallContext {
        ToolCallContext {
            session_id: SessionId::new("sess_cat").expect("sess"),
            turn_id: TurnId::new("turn_cat").expect("turn"),
            step_id: StepId::new("step_cat").expect("step"),
            call_id: ToolCallId::new("call_cat").expect("call"),
            idempotency_key: Some(IdempotencyKey::new("idem_cat").expect("idem")),
        }
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        use std::sync::Arc;
        use std::task::Context;
        use std::task::Poll;
        use std::task::Wake;
        use std::task::Waker;
        use std::thread;

        struct Parker(thread::Thread);
        impl Wake for Parker {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        let mut pinned = std::pin::pin!(fut);
        let waker = Waker::from(Arc::new(Parker(thread::current())));
        let mut cx = Context::from_waker(&waker);
        loop {
            match pinned.as_mut().poll(&mut cx) {
                Poll::Ready(val) => return val,
                Poll::Pending => thread::park(),
            }
        }
    }

    #[test]
    fn registration_validates_names_reserved_ids_namespaces_and_registry_atomicity() {
        let mut catalog = ToolCatalog::new();
        assert!(matches!(
            catalog.register(StubTool::read_only("  ", "blank")),
            Err(ToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            catalog.register(StubTool::read_only(" alpha", "padded")),
            Err(ToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            catalog.register(StubTool::read_only(TOOL_SEARCH_NAME, "reserved")),
            Err(ToolError::InvalidArguments(_))
        ));
        assert!(matches!(
            catalog.register_with_options(
                StubTool::read_only("ok_name", "bad ns"),
                ToolRegistrationOptions::deferred().with_namespace(" ops "),
            ),
            Err(ToolError::InvalidArguments(_))
        ));

        catalog
            .register_with_options(
                StubTool::read_only("alpha", "alpha tool"),
                ToolRegistrationOptions::always_loaded().with_namespace("workspace"),
            )
            .expect("register alpha");
        assert_eq!(
            catalog.register(StubTool::read_only("alpha", "dup")),
            Err(ToolError::DuplicateTool("alpha".to_owned()))
        );

        let mut conflict_reg = ToolRegistry::new();
        conflict_reg
            .register(StubTool::read_only("beta", "beta tool"))
            .expect("reg beta");
        conflict_reg
            .register(StubTool::read_only("alpha", "conflicting alpha"))
            .expect("reg alpha");
        assert_eq!(
            catalog.register_registry(
                conflict_reg,
                &ToolRegistrationOptions::deferred().with_namespace("ext"),
            ),
            Err(ToolError::DuplicateTool("alpha".to_owned()))
        );
        // Atomic rollback: beta must NOT have been inserted.
        assert_eq!(catalog.len(), 1);
        assert!(catalog.entry_info("beta").is_none());
        assert!(!catalog.has_deferred_tools());

        // From<ToolRegistry> preserves AlwaysLoaded defaults.
        let mut plain_reg = ToolRegistry::new();
        plain_reg
            .register(StubTool::read_only("read_file", "read"))
            .expect("read_file");
        let from_reg = ToolCatalog::from(plain_reg);
        assert_eq!(from_reg.len(), 1);
        assert!(!from_reg.has_deferred_tools());
        assert_eq!(from_reg.plan_for_step(&[]).tool_names(), vec!["read_file"]);
        assert!(from_reg.get(TOOL_SEARCH_NAME).is_none());
    }

    #[test]
    fn search_ranks_and_filters_by_namespace_and_tags_deterministically() {
        let mut catalog = ToolCatalog::new();
        catalog
            .register_with_options(
                StubTool::read_only("read_note", "read workspace notes"),
                ToolRegistrationOptions::always_loaded().with_namespace("workspace"),
            )
            .expect("read_note");
        catalog
            .register_with_options(
                StubTool::read_only("zeta_query", "run analytics query over warehouse tables"),
                ToolRegistrationOptions::deferred()
                    .with_namespace("analytics")
                    .with_tags(["sql", "metrics", "sql"]),
            )
            .expect("zeta_query");
        catalog
            .register_with_options(
                StubTool::read_only("alpha_issue", "inspect repository issue details"),
                ToolRegistrationOptions::deferred()
                    .with_namespace("tracker")
                    .with_tags(["issues", "triage"]),
            )
            .expect("alpha_issue");
        catalog
            .register_with_options(
                StubTool::read_only("zeta_export", "export warehouse metrics report"),
                ToolRegistrationOptions::deferred()
                    .with_namespace("analytics")
                    .with_tags(["csv"]),
            )
            .expect("zeta_export");

        assert_eq!(
            catalog.namespaces(),
            vec!["analytics", "tracker", "workspace"]
        );
        assert_eq!(catalog.deferred_namespaces(), vec!["analytics", "tracker"]);
        assert_eq!(catalog.entries_in_namespace("ANALYTICS").len(), 2);

        // Exact tag match on zeta_query puts it ahead of description-only zeta_export.
        let metrics = catalog.search("metrics", None, 10, true);
        assert_eq!(
            metrics.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(),
            vec!["zeta_query", "zeta_export"]
        );

        // Wildcard with namespace filter lists all deferred tools in that namespace sorted by name.
        let all_analytics = catalog.search("*", Some("analytics"), 10, true);
        assert_eq!(
            all_analytics
                .iter()
                .map(|m| m.name.as_str())
                .collect::<Vec<_>>(),
            vec!["zeta_export", "zeta_query"]
        );

        // AlwaysLoaded entry is excluded when deferred_only=true, included when deferred_only=false.
        assert!(catalog.search("read_note", None, 5, true).is_empty());
        assert_eq!(
            catalog.search("read_note", None, 5, false)[0].exposure,
            ToolExposure::AlwaysLoaded
        );
    }

    #[test]
    fn step_tool_plan_and_projection_preserve_prompt_cache_prefix_order() {
        let mut catalog = ToolCatalog::new();
        catalog
            .register(StubTool::read_only("beta_core", "always loaded b"))
            .expect("beta_core");
        catalog
            .register(StubTool::read_only("alpha_core", "always loaded a"))
            .expect("alpha_core");
        catalog
            .register_with_options(
                StubTool::read_only("zeta_def", "deferred z"),
                ToolRegistrationOptions::deferred().with_namespace("ops"),
            )
            .expect("zeta_def");
        catalog
            .register_with_options(
                StubTool::read_only("alpha_def", "deferred a"),
                ToolRegistrationOptions::deferred().with_namespace("ops"),
            )
            .expect("alpha_def");

        let events = vec![
            SessionEventEnvelope {
                seq: EventSeq::ZERO,
                timestamp_ms: 1,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ToolsActivated {
                    turn_id: TurnId::new("t1").expect("t1"),
                    step_id: StepId::new("s1").expect("s1"),
                    tool_names: vec!["zeta_def".to_owned(), "unknown_def".to_owned()],
                    query: Some("z".to_owned()),
                },
            },
            SessionEventEnvelope {
                seq: EventSeq::new(1),
                timestamp_ms: 2,
                schema_version: SchemaVersion::CURRENT,
                visibility: VisibilityScope::AuditOnly,
                ignorable: false,
                payload: SessionEventPayload::ToolsActivated {
                    turn_id: TurnId::new("t1").expect("t1"),
                    step_id: StepId::new("s2").expect("s2"),
                    // Redundant zeta_def + already-active alpha_core + new alpha_def.
                    tool_names: vec![
                        "zeta_def".to_owned(),
                        "alpha_core".to_owned(),
                        "alpha_def".to_owned(),
                    ],
                    query: None,
                },
            },
        ];

        let projected = project_events(&events, ActivatedToolsProjection::new());
        assert_eq!(
            projected,
            vec!["zeta_def", "unknown_def", "alpha_core", "alpha_def"]
        );

        let initial_plan = catalog.plan_for_step(&[]);
        assert_eq!(
            initial_plan.tool_names(),
            vec!["alpha_core", "beta_core", TOOL_SEARCH_NAME]
        );
        assert!(initial_plan.is_active(TOOL_SEARCH_NAME));
        assert!(!initial_plan.is_active("zeta_def"));

        // Even though alpha_def sorts before zeta_def alphabetically, append-only activation
        // preserves prefix [alpha_core, beta_core, tool_search, zeta_def] and appends alpha_def.
        let next_plan = catalog.plan_for_step(&projected);
        assert_eq!(
            next_plan.tool_names(),
            vec![
                "alpha_core",
                "beta_core",
                TOOL_SEARCH_NAME,
                "zeta_def",
                "alpha_def",
            ]
        );
    }

    #[test]
    fn builtin_tool_search_supports_strict_schema_validation_and_execution() {
        let mut catalog = ToolCatalog::new();
        catalog
            .register_with_options(
                StubTool::read_only("deploy_status", "inspect deployment rollout health"),
                ToolRegistrationOptions::deferred()
                    .with_namespace("ops")
                    .with_tags(["release", "health"]),
            )
            .expect("deploy_status");

        let handler = catalog
            .get(TOOL_SEARCH_NAME)
            .expect("synthesized tool_search");
        let prepared = prepare_tool_schema(
            handler.spec(),
            &ToolSchemaPolicy::default().with_prefer_strict(true),
        )
        .expect("strict schema normalization succeeds");
        assert_eq!(prepared.strict, Some(true));

        // Explicit nulls for optional strict-normalized parameters must deserialize cleanly.
        handler
            .validate_arguments(&json!({
                "query": "deploy",
                "namespace": null,
                "limit": null
            }))
            .expect("valid null optional fields");

        assert!(
            handler
                .validate_arguments(&json!({"query": "   "}))
                .is_err()
        );
        assert!(
            handler
                .validate_arguments(&json!({"query": "", "namespace": "ops"}))
                .is_ok()
        );
        assert!(
            handler
                .validate_arguments(&json!({"query": "x", "limit": 0}))
                .is_err()
        );
        assert!(
            handler
                .validate_arguments(&json!({"query": "x", "limit": MAX_TOOL_SEARCH_LIMIT + 1}))
                .is_err()
        );

        let req = ToolExecutionRequest {
            call_id: ToolCallId::new("call_ts").expect("call"),
            tool_name: TOOL_SEARCH_NAME.to_owned(),
            arguments: json!({
                "query": "release",
                "namespace": "ops",
                "limit": null
            }),
        };
        let out = block_on(handler.execute(&test_ctx(), &req, &CancellationToken::new()))
            .expect("execute tool_search");
        assert!(!out.is_error);
        assert!(out.text_content().contains("deploy_status"));
        let activation = extract_tool_search_activation(&out).expect("activation metadata");
        assert_eq!(activation.tool_names, vec!["deploy_status"]);
        assert_eq!(activation.query.as_deref(), Some("release"));
    }
}
