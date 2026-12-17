use std::env;
use std::error::Error;

use hameo_core::NoopTurnObserver;
use hameo_protocol::CancellationToken;
use hameo_server::ProviderKind;
use hameo_server::ProviderSectionRequest;
use hameo_server::RuntimeAssembler;
use hameo_server::ServerConfigRequest;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let base_url =
        env::var("HAMEO_BASE_URL").unwrap_or_else(|_| "https://api.openai.com/v1".to_owned());
    let model = env::var("HAMEO_MODEL").unwrap_or_else(|_| "gpt-5".to_owned());
    let prompt = env::args()
        .nth(1)
        .unwrap_or_else(|| "List the files in this workspace.".to_owned());

    let provider = ProviderSectionRequest::new(ProviderKind::OpenAiResponses, base_url, model)
        .with_api_key_env("HAMEO_API_KEY");
    let spec = ServerConfigRequest::for_workspace(provider, ".").resolve()?;

    let cancel = CancellationToken::new();
    let runtime = RuntimeAssembler::from_spec(spec).assemble(&cancel).await?;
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
