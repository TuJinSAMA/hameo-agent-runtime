use std::collections::BTreeMap;
use std::sync::Arc;

use crate::pipeline::ToolError;
use crate::pipeline::ToolHandler;
use crate::pipeline::ToolSpec;

/// Deterministic registry storing [`ToolHandler`] implementations keyed by tool name.
#[derive(Default)]
pub struct ToolRegistry {
    handlers: BTreeMap<String, Arc<dyn ToolHandler>>,
}

impl ToolRegistry {
    /// Creates an empty tool registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a [`ToolHandler`].
    ///
    /// # Errors
    /// Returns [`ToolError::InvalidArguments`] if the tool name is blank or
    /// [`ToolError::DuplicateTool`] if a handler with the same name already exists.
    pub fn register(&mut self, handler: Arc<dyn ToolHandler>) -> Result<(), ToolError> {
        let name = handler.spec().name.trim();
        if name.is_empty() {
            return Err(ToolError::InvalidArguments(
                "tool name must not be blank".to_owned(),
            ));
        }
        if name != handler.spec().name {
            return Err(ToolError::InvalidArguments(format!(
                "tool name `{}` must not contain leading or trailing whitespace",
                handler.spec().name
            )));
        }
        if self.handlers.contains_key(name) {
            return Err(ToolError::DuplicateTool(name.to_owned()));
        }
        self.handlers.insert(name.to_owned(), handler);
        Ok(())
    }

    /// Looks up a registered tool handler by exact name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolHandler>> {
        self.handlers.get(name).cloned()
    }

    /// Returns static specifications for all registered tools in deterministic name order.
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.handlers
            .values()
            .map(|handler| handler.spec().clone())
            .collect()
    }

    /// Consumes the registry, returning registered handlers keyed by deterministic tool name.
    #[must_use]
    pub fn into_handlers(self) -> BTreeMap<String, Arc<dyn ToolHandler>> {
        self.handlers
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use hameo_protocol::BoxFuture;
    use hameo_protocol::CancellationToken;
    use hameo_protocol::EffectClass;
    use hameo_protocol::EffectDeclaration;
    use serde_json::json;

    use super::ToolRegistry;
    use crate::output::ToolExecutionOutput;
    use crate::pipeline::ToolCallContext;
    use crate::pipeline::ToolError;
    use crate::pipeline::ToolExecutionRequest;
    use crate::pipeline::ToolHandler;
    use crate::pipeline::ToolSpec;

    struct DummyTool {
        spec: ToolSpec,
    }

    impl ToolHandler for DummyTool {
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

    #[test]
    fn rejects_blank_and_duplicate_tool_names() {
        let mut registry = ToolRegistry::new();
        let make = |name: &str| {
            Arc::new(DummyTool {
                spec: ToolSpec {
                    name: name.to_owned(),
                    description: "dummy".to_owned(),
                    parameters_schema: json!({"type": "object"}),
                    effect: EffectDeclaration {
                        effect_class: EffectClass::ReadOnly,
                        resource_scope: "test".to_owned(),
                        requires_idempotency_key: false,
                    },
                    strict: None,
                },
            })
        };

        assert!(matches!(
            registry.register(make("  ")),
            Err(ToolError::InvalidArguments(_))
        ));
        registry.register(make("alpha")).expect("register alpha");
        assert_eq!(
            registry.register(make("alpha")),
            Err(ToolError::DuplicateTool("alpha".to_owned()))
        );
        assert_eq!(registry.specs().len(), 1);
    }
}
