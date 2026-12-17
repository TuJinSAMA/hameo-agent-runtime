use std::env;
use std::error::Error;
use std::sync::Arc;

use hameo_core::NoopTurnObserver;
use hameo_protocol::BoxFuture;
use hameo_protocol::CancellationToken;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectDeclaration;
use hameo_server::ProviderKind;
use hameo_server::ProviderSectionRequest;
use hameo_server::RuntimeAssembler;
use hameo_server::ServerConfigRequest;
use hameo_tools::ToolCallContext;
use hameo_tools::ToolError;
use hameo_tools::ToolExecutionOutput;
use hameo_tools::ToolExecutionRequest;
use hameo_tools::ToolHandler;
use hameo_tools::ToolSpec;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WordCountArgs {
    text: String,
}

struct WordCountTool {
    spec: ToolSpec,
}

impl WordCountTool {
    fn new() -> Self {
        Self {
            spec: ToolSpec {
                name: "word_count".to_owned(),
                description: "Counts whitespace-delimited words in the supplied text.".to_owned(),
                parameters_schema: json!({
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "Text to count words in" }
                    },
                    "required": ["text"],
                    "additionalProperties": false
                }),
                effect: EffectDeclaration {
                    effect_class: EffectClass::ReadOnly,
                    resource_scope: "custom:word_count".to_owned(),
                    requires_idempotency_key: false,
                },
                strict: Some(true),
            },
        }
    }
}

impl ToolHandler for WordCountTool {
    fn spec(&self) -> &ToolSpec {
        &self.spec
    }

    fn validate_arguments(&self, arguments: &Value) -> Result<(), ToolError> {
        let args: WordCountArgs = serde_json::from_value(arguments.clone()).map_err(|err| {
            ToolError::InvalidArguments(format!("invalid word_count args: {err}"))
        })?;
        if args.text.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "`text` must not be empty".to_owned(),
            ));
        }
        Ok(())
    }

    fn execute<'a>(
        &'a self,
        _ctx: &'a ToolCallContext,
        request: &'a ToolExecutionRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFuture<'a, Result<ToolExecutionOutput, ToolError>> {
        let count = request
            .arguments
            .get("text")
            .and_then(Value::as_str)
            .map_or(0, |s| s.split_whitespace().count());
        Box::pin(std::future::ready(Ok(ToolExecutionOutput::text(
            json!({ "words": count }).to_string(),
        ))))
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let base_url =
        env::var("HAMEO_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".to_owned());
    let model = env::var("HAMEO_MODEL").unwrap_or_else(|_| "gpt-5".to_owned());
    let prompt = env::args()
        .nth(1)
        .unwrap_or_else(|| "Count words in: hello custom tool world".to_owned());

    let provider = ProviderSectionRequest::new(ProviderKind::OpenAiResponses, base_url, model)
        .with_api_key_env("HAMEO_API_KEY");
    let spec = ServerConfigRequest::for_workspace(provider, ".").resolve()?;

    let cancel = CancellationToken::new();
    let runtime = RuntimeAssembler::from_spec(spec)
        .with_custom_tool(Arc::new(WordCountTool::new()))
        .assemble(&cancel)
        .await?;

    let session_id = runtime.create_session().await?;
    let result = runtime
        .run_prompt(session_id, prompt, &cancel, &NoopTurnObserver)
        .await?;

    println!(
        "final_state={:?}, steps={}",
        result.final_state, result.steps_executed
    );
    runtime.shutdown().await;
    Ok(())
}
