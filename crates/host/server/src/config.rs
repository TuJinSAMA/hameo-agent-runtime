use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fmt;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;

use hameo_context::ContextBudgetRequest;
use hameo_core::RetryPolicyRequest;
use hameo_core::RuntimeConfigRequest;
use hameo_core::RuntimeConfigSpec;
use hameo_host_local::LocalEnvRequest;
use hameo_host_local::LocalEnvSpec;
use hameo_host_local::LocalInstructionRequest;
use hameo_host_local::LocalInstructionSpec;
use hameo_host_local::NetworkAccess;
use hameo_host_local::OsSandboxEnforcement;
use hameo_host_local::RedactedSecrets;
use hameo_host_web::WebFetchConfigRequest;
use hameo_host_web::WebFetchConfigSpec;
use hameo_llm::CrossModelReasoningPolicy;
use hameo_llm::ModelCallOptions;
use hameo_llm_providers::AnthropicCompatRequest;
use hameo_llm_providers::OpenAiChatCompatRequest;
use hameo_llm_providers::OpenAiResponsesCompatRequest;
use hameo_llm_providers::ProviderEndpointRequest;
use hameo_llm_providers::ProviderEndpointSpec;
use hameo_llm_providers::ProviderProfile;
use hameo_llm_providers::SecretToken;
use hameo_llm_providers::UnsupportedOptionPolicy;
use hameo_mcp::McpEffectPolicy;
use hameo_mcp::McpServerRequest;
use hameo_mcp::McpServerSpec;
use hameo_mcp::McpTransportConfig;
use hameo_protocol::ApprovalMode;
use hameo_storage::JsonlStoreConfig;
use hameo_storage::JsonlStoreRequest;
use hameo_tools::EffectClass;
use hameo_tools::SandboxMode;
use hameo_tools::ToolExposure;
use hameo_tools::ToolSchemaPolicy;
use serde::Deserialize;
use serde::Serialize;

use crate::error::ServerError;
use crate::logging::LogLevel;

/// Package version advertised by `hameo-server --version`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

const DEFAULT_SESSION_SUBDIR: &str = ".hameo/sessions";
const ENV_CONFIG_PATH: &str = "HAMEO_CONFIG";

struct RedactedStringMap<'a>(&'a BTreeMap<String, String>);

impl fmt::Debug for RedactedStringMap<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = f.debug_map();
        for key in self.0.keys() {
            map.entry(key, &"[REDACTED]");
        }
        map.finish()
    }
}

/// Sentinel deserialization field rejecting inline plaintext secrets without retaining
/// raw credential material in memory.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct ForbiddenInlineSecret;

impl fmt::Debug for ForbiddenInlineSecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED_INLINE_SECRET]")
    }
}

impl<'de> Deserialize<'de> for ForbiddenInlineSecret {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let _ = serde::de::IgnoredAny::deserialize(deserializer)?;
        Ok(Self)
    }
}

/// Indirect reference loading a credential from either an environment variable or a file path.
///
/// A bare string in a secret-reference position deserializes as a forbidden inline literal
/// (rejected by [`SecretRef::resolve_with`]) so the parser never echoes it in a type error.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SecretRef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<PathBuf>,
    #[serde(default, skip_serializing)]
    pub value: Option<ForbiddenInlineSecret>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretRefTable {
    #[serde(default)]
    env: Option<String>,
    #[serde(default)]
    file: Option<PathBuf>,
    #[serde(default)]
    value: Option<ForbiddenInlineSecret>,
}

impl<'de> Deserialize<'de> for SecretRef {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct SecretRefVisitor;

        impl<'de> serde::de::Visitor<'de> for SecretRefVisitor {
            type Value = SecretRef;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a secret reference table with `env` or `file`")
            }

            fn visit_str<E>(self, _inline: &str) -> Result<SecretRef, E>
            where
                E: serde::de::Error,
            {
                Ok(SecretRef {
                    env: None,
                    file: None,
                    value: Some(ForbiddenInlineSecret),
                })
            }

            fn visit_map<A>(self, map: A) -> Result<SecretRef, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                let table =
                    SecretRefTable::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
                Ok(SecretRef {
                    env: table.env,
                    file: table.file,
                    value: table.value,
                })
            }
        }

        deserializer.deserialize_any(SecretRefVisitor)
    }
}

impl SecretRef {
    /// Creates a secret reference backed by environment variable `var_name`.
    #[must_use]
    pub fn from_env(var_name: impl Into<String>) -> Self {
        Self {
            env: Some(var_name.into()),
            file: None,
            value: None,
        }
    }

    /// Creates a secret reference backed by a secret file at `path`.
    #[must_use]
    pub fn from_file(path: impl Into<PathBuf>) -> Self {
        Self {
            env: None,
            file: Some(path.into()),
            value: None,
        }
    }

    /// Resolves this indirect reference into a redacted [`SecretToken`] without accepting
    /// inline literals.
    ///
    /// # Errors
    /// Returns [`ServerError::InlineSecretForbidden`], [`ServerError::MissingSecretSource`],
    /// [`ServerError::AmbiguousSecretSource`], [`ServerError::InvalidSecretEnvName`],
    /// [`ServerError::MissingSecretEnvVar`], or [`ServerError::SecretFileError`].
    pub fn resolve_with<F>(
        &self,
        field: &str,
        base_dir: Option<&Path>,
        env_lookup: &F,
    ) -> Result<SecretToken, ServerError>
    where
        F: Fn(&str) -> Option<String>,
    {
        if self.value.is_some() {
            return Err(ServerError::InlineSecretForbidden {
                field: format!("{field}.value"),
            });
        }

        match (&self.env, &self.file) {
            (Some(_), Some(_)) => Err(ServerError::AmbiguousSecretSource {
                field: field.to_owned(),
            }),
            (None, None) => Err(ServerError::MissingSecretSource {
                field: field.to_owned(),
            }),
            (Some(raw_name), None) => {
                validate_env_var_name(field, raw_name)?;
                let value =
                    env_lookup(raw_name).ok_or_else(|| ServerError::MissingSecretEnvVar {
                        field: field.to_owned(),
                        var_name: raw_name.clone(),
                    })?;
                if value.trim().is_empty() {
                    return Err(ServerError::MissingSecretEnvVar {
                        field: field.to_owned(),
                        var_name: raw_name.clone(),
                    });
                }
                SecretToken::new(value).map_err(|_| ServerError::MissingSecretEnvVar {
                    field: field.to_owned(),
                    var_name: raw_name.clone(),
                })
            }
            (None, Some(raw_path)) => {
                if raw_path.as_os_str().is_empty() {
                    return Err(ServerError::SecretFileError {
                        field: field.to_owned(),
                        path: raw_path.clone(),
                        reason: "secret file path must not be empty".to_owned(),
                    });
                }
                let resolved_path = resolve_path_with_base(raw_path.clone(), base_dir);
                let content = fs::read_to_string(&resolved_path).map_err(|err| {
                    ServerError::SecretFileError {
                        field: field.to_owned(),
                        path: resolved_path.clone(),
                        reason: err.to_string(),
                    }
                })?;
                let trimmed = content.trim_end_matches(['\r', '\n']);
                if trimmed.trim().is_empty() {
                    return Err(ServerError::SecretFileError {
                        field: field.to_owned(),
                        path: resolved_path,
                        reason: "secret file must not be blank".to_owned(),
                    });
                }
                SecretToken::new(trimmed.to_owned()).map_err(|_| ServerError::SecretFileError {
                    field: field.to_owned(),
                    path: resolved_path,
                    reason: "secret file must not be blank".to_owned(),
                })
            }
        }
    }
}

/// Returns `true` when an HTTP header or environment key name implies credential material
/// and must not be embedded as plaintext in configuration files.
#[must_use]
pub fn is_sensitive_key_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "api-key"
            | "apikey"
            | "api_key"
            | "cookie"
            | "set-cookie"
            | "token"
            | "secret"
            | "password"
            | "passwd"
            | "credential"
            | "credentials"
            | "key"
    ) {
        return true;
    }

    if lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("credential")
        || lower.contains("private_key")
        || lower.contains("private-key")
        || lower.contains("api_key")
        || lower.contains("api-key")
        || lower.contains("apikey")
    {
        return true;
    }

    lower.ends_with("_token")
        || lower.ends_with("-token")
        || lower.starts_with("token_")
        || lower.starts_with("token-")
        || lower.ends_with("_key")
        || lower.ends_with("-key")
}

fn validate_env_var_name(field: &str, name: &str) -> Result<(), ServerError> {
    if name.is_empty()
        || name.trim() != name
        || name.contains('=')
        || name.contains('\0')
        || name.chars().any(char::is_whitespace)
    {
        return Err(ServerError::InvalidSecretEnvName {
            field: field.to_owned(),
            name: name.to_owned(),
        });
    }
    Ok(())
}

/// Host model adapter protocol family selector.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderKind {
    #[serde(rename = "openai_responses", alias = "responses")]
    OpenAiResponses,
    #[serde(rename = "openai_chat_completions", alias = "openai_chat")]
    OpenAiChatCompletions,
    #[serde(rename = "anthropic_messages", alias = "anthropic")]
    AnthropicMessages,
}

impl ProviderKind {
    /// Returns the canonical `snake_case` name of this provider family.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiResponses => "openai_responses",
            Self::OpenAiChatCompletions => "openai_chat_completions",
            Self::AnthropicMessages => "anthropic_messages",
        }
    }

    /// Returns the default logical provider identifier assigned when `provider_id` is omitted.
    #[must_use]
    pub const fn default_provider_id(self) -> &'static str {
        match self {
            Self::OpenAiResponses => "openai-responses",
            Self::OpenAiChatCompletions => "openai-chat",
            Self::AnthropicMessages => "anthropic",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = ServerError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai_responses" | "openai-responses" | "responses" => Ok(Self::OpenAiResponses),
            "openai_chat_completions"
            | "openai-chat-completions"
            | "openai_chat"
            | "openai-chat" => Ok(Self::OpenAiChatCompletions),
            "anthropic_messages" | "anthropic-messages" | "anthropic" => {
                Ok(Self::AnthropicMessages)
            }
            other => Err(ServerError::InvalidConfig {
                field: "provider.kind".to_owned(),
                reason: format!(
                    "unknown provider kind `{other}` (expected openai_responses, openai_chat_completions, or anthropic_messages)"
                ),
            }),
        }
    }
}

/// Serializable selector mapping to [`OsSandboxEnforcement`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsSandboxConfig {
    #[default]
    Disabled,
    Enforced,
}

impl From<OsSandboxConfig> for OsSandboxEnforcement {
    fn from(value: OsSandboxConfig) -> Self {
        match value {
            OsSandboxConfig::Disabled => Self::Disabled,
            OsSandboxConfig::Enforced => Self::Enforced,
        }
    }
}

impl FromStr for OsSandboxConfig {
    type Err = ServerError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disabled" | "off" | "false" => Ok(Self::Disabled),
            "enforced" | "on" | "true" => Ok(Self::Enforced),
            other => Err(ServerError::InvalidConfig {
                field: "workspace.os_sandbox".to_owned(),
                reason: format!("unknown os_sandbox `{other}` (expected disabled or enforced)"),
            }),
        }
    }
}

/// Serializable selector mapping to [`NetworkAccess`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkAccessConfig {
    #[default]
    Denied,
    Allowed,
}

impl From<NetworkAccessConfig> for NetworkAccess {
    fn from(value: NetworkAccessConfig) -> Self {
        match value {
            NetworkAccessConfig::Denied => Self::Denied,
            NetworkAccessConfig::Allowed => Self::Allowed,
        }
    }
}

/// Serializable selector mapping to [`McpEffectPolicy`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpEffectPolicyConfig {
    #[default]
    DefaultNonIdempotent,
    TrustReadOnlyHint,
    TrustReadOnlyAndIdempotentHints,
}

impl From<McpEffectPolicyConfig> for McpEffectPolicy {
    fn from(value: McpEffectPolicyConfig) -> Self {
        match value {
            McpEffectPolicyConfig::DefaultNonIdempotent => Self::DefaultNonIdempotent,
            McpEffectPolicyConfig::TrustReadOnlyHint => Self::TrustReadOnlyHint,
            McpEffectPolicyConfig::TrustReadOnlyAndIdempotentHints => {
                Self::TrustReadOnlyAndIdempotentHints
            }
        }
    }
}

/// Serializable selector mapping to [`ProviderProfile`] without serde `open_ai` splitting.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderProfileConfig {
    #[default]
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "openai")]
    OpenAi,
    #[serde(rename = "deepseek")]
    DeepSeek,
    #[serde(rename = "openai_compatible", alias = "openai-compatible")]
    OpenAiCompatible,
}

impl From<ProviderProfileConfig> for ProviderProfile {
    fn from(value: ProviderProfileConfig) -> Self {
        match value {
            ProviderProfileConfig::Auto => Self::Auto,
            ProviderProfileConfig::OpenAi => Self::OpenAi,
            ProviderProfileConfig::DeepSeek => Self::DeepSeek,
            ProviderProfileConfig::OpenAiCompatible => Self::OpenAiCompatible,
        }
    }
}

/// Unvalidated `[provider]` section of [`ServerConfigRequest`].
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderSectionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ProviderKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_file: Option<PathBuf>,
    #[serde(default, skip_serializing)]
    pub api_key: Option<ForbiddenInlineSecret>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream_idle_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProviderProfileConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_option_policy: Option<UnsupportedOptionPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_compat: Option<OpenAiChatCompatRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_compat: Option<AnthropicCompatRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub responses_compat: Option<OpenAiResponsesCompatRequest>,
    #[serde(default)]
    pub default_options: ModelCallOptions,
    #[serde(default)]
    pub default_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub secret_headers: BTreeMap<String, SecretRef>,
}

impl fmt::Debug for ProviderSectionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderSectionRequest")
            .field("kind", &self.kind)
            .field("provider_id", &self.provider_id)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key_env", &self.api_key_env)
            .field("api_key_file", &self.api_key_file)
            .field("api_key", &self.api_key)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("connect_timeout_ms", &self.connect_timeout_ms)
            .field("stream_idle_timeout_ms", &self.stream_idle_timeout_ms)
            .field("profile", &self.profile)
            .field("unsupported_option_policy", &self.unsupported_option_policy)
            .field("default_headers", &RedactedStringMap(&self.default_headers))
            .field("secret_headers", &self.secret_headers)
            .finish_non_exhaustive()
    }
}

impl ProviderSectionRequest {
    /// Creates a provider section targeting `kind`, `base_url`, and default `model`.
    #[must_use]
    pub fn new(kind: ProviderKind, base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            kind: Some(kind),
            base_url: Some(base_url.into()),
            model: Some(model.into()),
            ..Self::default()
        }
    }

    /// Sets an explicit logical provider identifier overriding the default for `kind`.
    #[must_use]
    pub fn with_provider_id(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = Some(provider_id.into());
        self
    }

    /// Configures the API key via an environment variable name.
    #[must_use]
    pub fn with_api_key_env(mut self, env_var: impl Into<String>) -> Self {
        self.api_key_env = Some(env_var.into());
        self
    }

    /// Configures the API key via a secret file path.
    #[must_use]
    pub fn with_api_key_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.api_key_file = Some(path.into());
        self
    }
}

/// Validated, materialized provider specification ready for [`crate::build_model_provider`].
#[derive(Clone, Debug)]
pub struct ProviderSpec {
    pub kind: ProviderKind,
    pub provider_id: String,
    pub endpoint: ProviderEndpointSpec,
}

/// Unvalidated `[workspace]` section governing local tool confinement and OS sandboxing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceSectionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_mode: Option<SandboxMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_sandbox: Option<OsSandboxConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network_access: Option<NetworkAccessConfig>,
    #[serde(default)]
    pub extra_writable_roots: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spill_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_read_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_image_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_output_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_command_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_command_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_run_command: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_view_image: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_background_processes: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_managed_processes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_output_buffer_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_process_lifetime_ms: Option<u64>,
}

impl WorkspaceSectionRequest {
    /// Creates a workspace section rooted at `root`.
    #[must_use]
    pub fn for_root(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
            ..Self::default()
        }
    }
}

/// Unvalidated `[storage]` section configuring durable `session.v1.jsonl` persistence.
///
/// When `session_dir` is omitted, sessions are stored under `$HOME/.hameo/sessions`, outside
/// the workspace the agent's tools may write to; resolution fails if `HOME` is unavailable.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageSectionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repair_truncated_tail: Option<bool>,
}

/// Unvalidated `[runtime]` section configuring step limits, compaction, retry, and tool schemas.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeSectionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps_per_turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_verification_attempts: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cross_model_reasoning: Option<CrossModelReasoningPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_read_only_tools: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_budget: Option<ContextBudgetRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_policy: Option<RetryPolicyRequest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefer_strict_tool_schemas: Option<bool>,
}

/// Unvalidated `[approval]` section configuring [`ApprovalMode`] and request timeout bounds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalSectionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<ApprovalMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_ms: Option<u64>,
}

/// Validated approval policy settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApprovalSpec {
    pub mode: ApprovalMode,
    pub request_timeout_ms: Option<u64>,
}

/// Unvalidated `[instructions]` section configuring system prompts and `AGENTS.md` discovery.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstructionsSectionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt_file: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_root: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_environment: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_bytes: Option<usize>,
}

impl fmt::Debug for InstructionsSectionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InstructionsSectionRequest")
            .field("enabled", &self.enabled)
            .field(
                "system_prompt_chars",
                &self.system_prompt.as_ref().map(String::len),
            )
            .field("system_prompt_file", &self.system_prompt_file)
            .field("search_root", &self.search_root)
            .field("include_environment", &self.include_environment)
            .field("max_file_bytes", &self.max_file_bytes)
            .finish()
    }
}

/// Unvalidated `[web_fetch]` section enabling and constraining SSRF-hardened `web_fetch`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebFetchSectionRequest {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_schemes: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub block_private_networks: Option<bool>,
    #[serde(default)]
    pub allowed_domains: Vec<String>,
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    #[serde(default)]
    pub require_approval: bool,
    #[serde(default)]
    pub auto_approved_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_redirects: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    #[serde(default)]
    pub default_headers: BTreeMap<String, String>,
    #[serde(default)]
    pub secret_headers: BTreeMap<String, SecretRef>,
}

impl fmt::Debug for WebFetchSectionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebFetchSectionRequest")
            .field("enabled", &self.enabled)
            .field("allowed_schemes", &self.allowed_schemes)
            .field("block_private_networks", &self.block_private_networks)
            .field("allowed_domains", &self.allowed_domains)
            .field("blocked_domains", &self.blocked_domains)
            .field("require_approval", &self.require_approval)
            .field("auto_approved_domains", &self.auto_approved_domains)
            .field("max_response_bytes", &self.max_response_bytes)
            .field("timeout_ms", &self.timeout_ms)
            .field("max_redirects", &self.max_redirects)
            .field("user_agent", &self.user_agent)
            .field("default_headers", &RedactedStringMap(&self.default_headers))
            .field("secret_headers", &self.secret_headers)
            .finish()
    }
}

/// Validated `web_fetch` assembly specification.
#[derive(Clone, Debug)]
pub struct WebFetchAssemblySpec {
    pub client: WebFetchConfigSpec,
    pub require_approval: bool,
    pub auto_approved_domains: Vec<String>,
}

/// Unvalidated `[[mcp_servers]]` entry describing one stdio or Streamable HTTP MCP server.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServerSectionRequest {
    pub server_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub secret_env: BTreeMap<String, SecretRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_scrubbed_env: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub use_os_sandbox: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint_url: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub secret_headers: BTreeMap<String, SecretRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<ToolExposure>,
    #[serde(default)]
    pub always_loaded_tools: BTreeSet<String>,
    #[serde(default)]
    pub allow_tools: BTreeSet<String>,
    #[serde(default)]
    pub deny_tools: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effect_policy: Option<McpEffectPolicyConfig>,
    #[serde(default)]
    pub tool_effect_overrides: BTreeMap<String, EffectClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initialize_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tools_per_server: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_response_bytes: Option<usize>,
}

impl fmt::Debug for McpServerSectionRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("McpServerSectionRequest")
            .field("server_id", &self.server_id)
            .field("namespace", &self.namespace)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("env", &RedactedStringMap(&self.env))
            .field("secret_env", &self.secret_env)
            .field("inherit_scrubbed_env", &self.inherit_scrubbed_env)
            .field("use_os_sandbox", &self.use_os_sandbox)
            .field("endpoint_url", &self.endpoint_url)
            .field("headers", &RedactedStringMap(&self.headers))
            .field("secret_headers", &self.secret_headers)
            .field("exposure", &self.exposure)
            .field("always_loaded_tools", &self.always_loaded_tools)
            .field("allow_tools", &self.allow_tools)
            .field("deny_tools", &self.deny_tools)
            .field("effect_policy", &self.effect_policy)
            .field("tool_effect_overrides", &self.tool_effect_overrides)
            .field("initialize_timeout_ms", &self.initialize_timeout_ms)
            .field("request_timeout_ms", &self.request_timeout_ms)
            .field("max_tools_per_server", &self.max_tools_per_server)
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

impl McpServerSectionRequest {
    /// Creates an unvalidated stdio MCP server entry with default `DefaultNonIdempotent` policy.
    #[must_use]
    pub fn stdio(
        server_id: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
    ) -> Self {
        Self {
            server_id: server_id.into(),
            command: Some(command.into()),
            args,
            ..Self::default()
        }
    }

    /// Creates an unvalidated Streamable HTTP MCP server entry with default `DefaultNonIdempotent` policy.
    #[must_use]
    pub fn streamable_http(server_id: impl Into<String>, endpoint_url: impl Into<String>) -> Self {
        Self {
            server_id: server_id.into(),
            endpoint_url: Some(endpoint_url.into()),
            ..Self::default()
        }
    }
}

/// Unvalidated `[logging]` section configuring stderr tracing level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoggingSectionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<LogLevel>,
}

/// Validated stderr logging specification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoggingSpec {
    pub level: LogLevel,
    pub env_filter: Option<String>,
}

/// Unvalidated `[secrets]` section declaring additional secret references to scrub everywhere.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SecretsSectionRequest {
    #[serde(default)]
    pub redacted: Vec<SecretRef>,
    #[serde(default, skip_serializing)]
    pub values: Option<ForbiddenInlineSecret>,
}

/// Complete unvalidated configuration proposal for `hameo-server` and embedded runtimes.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfigRequest {
    #[serde(default)]
    pub provider: ProviderSectionRequest,
    #[serde(default)]
    pub workspace: WorkspaceSectionRequest,
    #[serde(default)]
    pub storage: StorageSectionRequest,
    #[serde(default)]
    pub runtime: RuntimeSectionRequest,
    #[serde(default)]
    pub approval: ApprovalSectionRequest,
    #[serde(default)]
    pub instructions: InstructionsSectionRequest,
    #[serde(default)]
    pub web_fetch: WebFetchSectionRequest,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerSectionRequest>,
    #[serde(default)]
    pub logging: LoggingSectionRequest,
    #[serde(default)]
    pub secrets: SecretsSectionRequest,
    #[serde(skip)]
    config_base_dir: Option<PathBuf>,
}

/// Fully validated, explicitly materialized host runtime specification.
#[derive(Clone, Debug)]
pub struct ServerConfigSpec {
    pub provider: ProviderSpec,
    pub local_env: LocalEnvSpec,
    pub storage: JsonlStoreConfig,
    pub runtime: RuntimeConfigSpec,
    pub tool_schema_policy: ToolSchemaPolicy,
    pub approval: ApprovalSpec,
    pub instructions: Option<LocalInstructionSpec>,
    pub web_fetch: Option<WebFetchAssemblySpec>,
    pub mcp_servers: Vec<McpServerSpec>,
    pub logging: LoggingSpec,
    pub redacted_secrets: RedactedSecrets,
}

impl ServerConfigRequest {
    /// Creates an explicit configuration proposal anchored at `workspace_root`.
    #[must_use]
    pub fn for_workspace(
        provider: ProviderSectionRequest,
        workspace_root: impl Into<PathBuf>,
    ) -> Self {
        Self {
            provider,
            workspace: WorkspaceSectionRequest::for_root(workspace_root),
            ..Self::default()
        }
    }

    /// Overrides the JSONL session storage root directory.
    #[must_use]
    pub fn with_session_dir(mut self, session_dir: impl Into<PathBuf>) -> Self {
        self.storage.session_dir = Some(session_dir.into());
        self
    }

    /// Configures the default tool [`ApprovalMode`].
    #[must_use]
    pub const fn with_approval_mode(mut self, mode: ApprovalMode) -> Self {
        self.approval.mode = Some(mode);
        self
    }

    /// Configures the local workspace [`SandboxMode`].
    #[must_use]
    pub const fn with_sandbox_mode(mut self, mode: SandboxMode) -> Self {
        self.workspace.sandbox_mode = Some(mode);
        self
    }

    /// Configures the top-level system prompt instruction block.
    #[must_use]
    pub fn with_system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.instructions.system_prompt = Some(prompt.into());
        self
    }

    /// Configures the stderr [`LogLevel`].
    #[must_use]
    pub const fn with_log_level(mut self, level: LogLevel) -> Self {
        self.logging.level = Some(level);
        self
    }

    /// Parses a [`ServerConfigRequest`] from TOML text.
    ///
    /// # Errors
    /// Returns [`ServerError::TomlParse`] on syntax, type, or unknown-field errors.
    pub fn from_toml_str(raw: &str) -> Result<Self, ServerError> {
        let request: Self = toml::from_str(raw).map_err(|err| {
            let location = err
                .span()
                .and_then(|span| raw.get(..span.start))
                .map(|before| {
                    let line = before.matches('\n').count() + 1;
                    let column = before
                        .rfind('\n')
                        .map_or(before.len(), |nl| before.len() - nl - 1)
                        + 1;
                    (line, column)
                });
            ServerError::TomlParse(sanitized_parse_detail(err.message(), location))
        })?;
        let tree: serde_json::Value = toml::from_str(raw)
            .map_err(|err| ServerError::TomlParse(sanitized_parse_detail(err.message(), None)))?;
        request
            .reject_unknown_nested_keys(&tree)
            .map_err(ServerError::TomlParse)?;
        Ok(request)
    }

    /// Parses a [`ServerConfigRequest`] from JSON text.
    ///
    /// # Errors
    /// Returns [`ServerError::JsonParse`] on syntax, type, or unknown-field errors.
    pub fn from_json_str(raw: &str) -> Result<Self, ServerError> {
        let request: Self = serde_json::from_str(raw).map_err(|err| {
            let rendered = err.to_string();
            let suffix = format!(" at line {} column {}", err.line(), err.column());
            let message = rendered.strip_suffix(&suffix).unwrap_or(&rendered);
            let location = (err.line() > 0).then(|| (err.line(), err.column()));
            ServerError::JsonParse(sanitized_parse_detail(message, location))
        })?;
        let tree: serde_json::Value = serde_json::from_str(raw).map_err(|err| {
            ServerError::JsonParse(sanitized_parse_detail(&err.to_string(), None))
        })?;
        request
            .reject_unknown_nested_keys(&tree)
            .map_err(ServerError::JsonParse)?;
        Ok(request)
    }

    /// Rejects unknown keys inside nested sections whose types are defined in other crates
    /// and therefore do not deny unknown fields themselves.
    ///
    /// The parsed values are serialized back and every key in the source must reappear;
    /// a key that vanished was ignored by the parser (for example a misspelled
    /// `runtime.retry_policy.max_retry`). Keys holding a default-like value (`false`, empty
    /// table or list) are skipped because their types omit those values when serializing.
    fn reject_unknown_nested_keys(&self, tree: &serde_json::Value) -> Result<(), String> {
        let sections = [
            (
                "provider",
                "chat_compat",
                serde_json::to_value(&self.provider.chat_compat),
            ),
            (
                "provider",
                "anthropic_compat",
                serde_json::to_value(&self.provider.anthropic_compat),
            ),
            (
                "provider",
                "responses_compat",
                serde_json::to_value(&self.provider.responses_compat),
            ),
            (
                "provider",
                "default_options",
                serde_json::to_value(&self.provider.default_options),
            ),
            (
                "runtime",
                "context_budget",
                serde_json::to_value(&self.runtime.context_budget),
            ),
            (
                "runtime",
                "retry_policy",
                serde_json::to_value(&self.runtime.retry_policy),
            ),
        ];
        for (section, key, parsed) in sections {
            let Some(given) = tree.get(section).and_then(|value| value.get(key)) else {
                continue;
            };
            let parsed = parsed.map_err(|_| format!("cannot validate `{section}.{key}`"))?;
            if let Some(path) = first_ignored_key(given, &parsed, &format!("{section}.{key}")) {
                return Err(format!("unknown field `{path}`"));
            }
        }
        Ok(())
    }

    /// Loads a TOML (`.toml`) or JSON (`.json`) configuration file and anchors relative paths
    /// to its parent directory.
    ///
    /// # Errors
    /// Returns [`ServerError::ConfigFileIo`], [`ServerError::UnsupportedConfigFormat`],
    /// [`ServerError::TomlParse`], or [`ServerError::JsonParse`].
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, ServerError> {
        let path_ref = path.as_ref();
        let ext = path_ref
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();

        match ext.as_str() {
            "toml" | "json" => {}
            _ => {
                return Err(ServerError::UnsupportedConfigFormat {
                    path: path_ref.to_path_buf(),
                    extension: ext,
                });
            }
        }

        let content = fs::read_to_string(path_ref).map_err(|err| ServerError::ConfigFileIo {
            path: path_ref.to_path_buf(),
            reason: err.to_string(),
        })?;

        let mut req = if ext == "toml" {
            Self::from_toml_str(&content)?
        } else {
            Self::from_json_str(&content)?
        };
        let parent = fs::canonicalize(path_ref)
            .ok()
            .and_then(|canonical| canonical.parent().map(Path::to_path_buf))
            .or_else(|| {
                path_ref
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .map(Path::to_path_buf)
            });
        req.config_base_dir = parent;
        Ok(req)
    }

    /// Applies explicit CLI overrides, resolving relative CLI path flags against `cwd`.
    pub fn apply_cli_overrides(&mut self, overrides: &ServerCliOverrides, cwd: &Path) {
        if let Some(kind) = overrides.provider {
            self.provider.kind = Some(kind);
        }
        if let Some(ref base_url) = overrides.base_url {
            self.provider.base_url = Some(base_url.clone());
        }
        if let Some(ref model) = overrides.model {
            self.provider.model = Some(model.clone());
        }
        if let Some(ref env_name) = overrides.api_key_env {
            self.provider.api_key_env = Some(env_name.clone());
            self.provider.api_key_file = None;
        }
        if let Some(ref key_file) = overrides.api_key_file {
            self.provider.api_key_file = Some(resolve_path_with_base(key_file.clone(), Some(cwd)));
            self.provider.api_key_env = None;
        }
        if let Some(ref workspace) = overrides.workspace {
            self.workspace.root = Some(resolve_path_with_base(workspace.clone(), Some(cwd)));
        }
        if let Some(ref session_dir) = overrides.session_dir {
            self.storage.session_dir = Some(resolve_path_with_base(session_dir.clone(), Some(cwd)));
        }
        if let Some(mode) = overrides.approval_mode {
            self.approval.mode = Some(mode);
        }
        if let Some(sandbox_mode) = overrides.sandbox_mode {
            self.workspace.sandbox_mode = Some(sandbox_mode);
        }
        if let Some(os_sandbox) = overrides.os_sandbox {
            self.workspace.os_sandbox = Some(os_sandbox);
        }
        if let Some(level) = overrides.log_level {
            self.logging.level = Some(level);
        }
    }

    /// Validates all fields, resolves indirect secrets from process environment / files,
    /// materializes explicit defaults, and returns a redacted [`ServerConfigSpec`].
    ///
    /// # Errors
    /// Returns a structured [`ServerError`] on any validation, format, or secret-loading failure.
    pub fn resolve(self) -> Result<ServerConfigSpec, ServerError> {
        self.resolve_with_env(&|key| std::env::var(key).ok())
    }

    /// Validates and materializes this configuration using an injectable environment lookup
    /// closure (enabling deterministic offline tests without mutating process globals).
    ///
    /// # Errors
    /// Returns a structured [`ServerError`] on any validation, format, or secret-loading failure.
    pub fn resolve_with_env<F>(self, env_lookup: &F) -> Result<ServerConfigSpec, ServerError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let base_dir = self.config_base_dir.as_deref();
        let mut raw_secrets: Vec<String> = Vec::new();

        // 1. Additional explicit secrets section
        if self.secrets.values.is_some() {
            return Err(ServerError::InlineSecretForbidden {
                field: "secrets.values".to_owned(),
            });
        }
        for (idx, secret_ref) in self.secrets.redacted.iter().enumerate() {
            let token = secret_ref.resolve_with(
                &format!("secrets.redacted[{idx}]"),
                base_dir,
                env_lookup,
            )?;
            raw_secrets.push(token.expose().to_owned());
        }

        // 2. Provider section
        let provider_spec =
            resolve_provider(self.provider, base_dir, env_lookup, &mut raw_secrets)?;

        // 3. Web fetch section (collect secret_headers early so RedactedSecrets includes them)
        let web_fetch_spec =
            resolve_web_fetch(self.web_fetch, base_dir, env_lookup, &mut raw_secrets)?;

        // 4. Pre-validate & collect secrets from MCP entries (before building RedactedSecrets)
        let mut mcp_resolved_secrets: Vec<ResolvedMcpEntrySecrets> =
            Vec::with_capacity(self.mcp_servers.len());
        let mut seen_server_ids = BTreeSet::new();
        for (idx, entry) in self.mcp_servers.iter().enumerate() {
            if !seen_server_ids.insert(entry.server_id.clone()) {
                return Err(ServerError::InvalidConfig {
                    field: format!("mcp_servers[{idx}].server_id"),
                    reason: format!("duplicate MCP server_id `{}`", entry.server_id),
                });
            }
            let pair =
                resolve_mcp_entry_secrets(idx, entry, base_dir, env_lookup, &mut raw_secrets)?;
            mcp_resolved_secrets.push(pair);
        }

        let redacted_secrets = RedactedSecrets::from_raw(raw_secrets.clone());

        // 5. Local workspace & sandbox
        let workspace_raw = self
            .workspace
            .root
            .ok_or_else(|| ServerError::InvalidConfig {
                field: "workspace.root".to_owned(),
                reason: "workspace.root must be configured explicitly".to_owned(),
            })?;
        let workspace_root = resolve_path_with_base(workspace_raw, base_dir);
        let mut local_req = LocalEnvRequest::for_workspace(workspace_root);
        local_req.sandbox_mode = self
            .workspace
            .sandbox_mode
            .unwrap_or(SandboxMode::WorkspaceWrite);
        local_req.os_sandbox = self.workspace.os_sandbox.unwrap_or_default().into();
        local_req.network_access = self.workspace.network_access.unwrap_or_default().into();
        local_req.extra_writable_roots = self
            .workspace
            .extra_writable_roots
            .into_iter()
            .map(|p| resolve_path_with_base(p, base_dir))
            .collect();
        local_req.spill_dir = self
            .workspace
            .spill_dir
            .map(|p| resolve_path_with_base(p, base_dir));
        local_req.max_read_bytes = self.workspace.max_read_bytes;
        local_req.max_image_bytes = self.workspace.max_image_bytes;
        local_req.max_tool_output_bytes = self.workspace.max_tool_output_bytes;
        local_req.default_command_timeout_ms = self.workspace.default_command_timeout_ms;
        local_req.max_command_timeout_ms = self.workspace.max_command_timeout_ms;
        if let Some(enabled) = self.workspace.enable_run_command {
            local_req.enable_run_command = enabled;
        }
        if let Some(enabled) = self.workspace.enable_view_image {
            local_req.enable_view_image = enabled;
        }
        if let Some(enabled) = self.workspace.enable_background_processes {
            local_req.enable_background_processes = enabled;
        }
        local_req.max_managed_processes = self.workspace.max_managed_processes;
        local_req.process_output_buffer_bytes = self.workspace.process_output_buffer_bytes;
        local_req.max_process_lifetime_ms = self.workspace.max_process_lifetime_ms;
        local_req.redacted_secrets = raw_secrets;

        let local_env = local_req.resolve()?;

        // 6. Storage section
        let session_dir = match self.storage.session_dir {
            Some(p) => resolve_path_with_base(p, base_dir),
            None => default_session_dir(env_lookup)?,
        };
        let storage = JsonlStoreRequest {
            root_dir: session_dir,
            repair_truncated_tail: Some(self.storage.repair_truncated_tail.unwrap_or(true)),
        }
        .resolve()?;

        // 7. Runtime & tool schema policy
        let runtime = RuntimeConfigRequest {
            max_steps_per_turn: self.runtime.max_steps_per_turn,
            max_verification_attempts: self.runtime.max_verification_attempts,
            cross_model_reasoning: self.runtime.cross_model_reasoning,
            max_concurrent_read_only_tools: self.runtime.max_concurrent_read_only_tools,
            context_budget: self.runtime.context_budget,
            retry_policy: self.runtime.retry_policy,
        }
        .resolve()?;

        let tool_schema_policy = ToolSchemaPolicy::default()
            .with_prefer_strict(self.runtime.prefer_strict_tool_schemas.unwrap_or(false));

        // 8. Approval policy
        if self.approval.request_timeout_ms == Some(0) {
            return Err(ServerError::InvalidConfig {
                field: "approval.request_timeout_ms".to_owned(),
                reason: "approval.request_timeout_ms must be greater than zero".to_owned(),
            });
        }
        let approval = ApprovalSpec {
            mode: self.approval.mode.unwrap_or_default(),
            request_timeout_ms: self.approval.request_timeout_ms,
        };

        // 9. Instructions layer
        let instructions = resolve_instructions(self.instructions, &local_env, base_dir)?;

        // 10. MCP server specs
        let mut mcp_servers = Vec::with_capacity(self.mcp_servers.len());
        for (idx, (entry, resolved_mcp)) in self
            .mcp_servers
            .into_iter()
            .zip(mcp_resolved_secrets)
            .enumerate()
        {
            mcp_servers.push(resolve_mcp_server(
                idx,
                entry,
                resolved_mcp.env,
                resolved_mcp.headers,
                &local_env,
                &redacted_secrets,
                base_dir,
            )?);
        }

        // 11. Logging spec
        let logging = resolve_logging(self.logging, env_lookup)?;

        Ok(ServerConfigSpec {
            provider: provider_spec,
            local_env,
            storage,
            runtime,
            tool_schema_policy,
            approval,
            instructions,
            web_fetch: web_fetch_spec,
            mcp_servers,
            logging,
            redacted_secrets,
        })
    }
}

/// Resolves the default session store under `$HOME`.
///
/// The audit log must not live inside the workspace: workspace-write tools could rewrite it
/// or read `AuditOnly` events back into model context.
fn default_session_dir<F>(env_lookup: &F) -> Result<PathBuf, ServerError>
where
    F: Fn(&str) -> Option<String>,
{
    let home = env_lookup("HOME")
        .filter(|raw| !raw.trim().is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .ok_or_else(|| ServerError::InvalidConfig {
            field: "storage.session_dir".to_owned(),
            reason: "not set and HOME is unavailable; set storage.session_dir or --session-dir"
                .to_owned(),
        })?;
    Ok(home.join(DEFAULT_SESSION_SUBDIR))
}

/// Returns the path of the first key in `given` that is missing from `parsed`.
fn first_ignored_key(
    given: &serde_json::Value,
    parsed: &serde_json::Value,
    path: &str,
) -> Option<String> {
    use serde_json::Value;

    let is_default_like = |value: &Value| match value {
        Value::Null | Value::Bool(false) => true,
        Value::Object(map) => map.is_empty(),
        Value::Array(items) => items.is_empty(),
        _ => false,
    };
    match (given, parsed) {
        (Value::Object(given_map), _) => given_map.iter().find_map(|(key, value)| {
            let key_path = format!("{path}.{key}");
            if is_default_like(value) {
                return None;
            }
            match parsed.get(key) {
                // A table whose type dropped it entirely holds only ignored keys; report the
                // innermost one so the message names the actual typo.
                None if value.is_object() => {
                    first_ignored_key(value, &Value::Null, &key_path).or(Some(key_path))
                }
                None => Some(key_path),
                Some(parsed_value) => first_ignored_key(value, parsed_value, &key_path),
            }
        }),
        (Value::Array(given_items), Value::Array(parsed_items)) => {
            given_items.iter().zip(parsed_items).enumerate().find_map(
                |(index, (item, parsed_item))| {
                    first_ignored_key(item, parsed_item, &format!("{path}[{index}]"))
                },
            )
        }
        _ => None,
    }
}

/// Parser messages that name only schema keys, never configured values.
const KEY_ONLY_PARSE_MESSAGES: &[&str] = &[
    "unknown field",
    "missing field",
    "duplicate field",
    "duplicate key",
    "unknown variant",
];

/// Renders a config parse failure without quoting config text.
///
/// TOML and serde messages embed the offending source line and rejected values; a value in
/// the wrong position may be a plaintext secret, so only key-naming messages pass through.
fn sanitized_parse_detail(message: &str, location: Option<(usize, usize)>) -> String {
    let first_line = message.lines().next().unwrap_or_default().trim();
    let detail = if KEY_ONLY_PARSE_MESSAGES
        .iter()
        .any(|prefix| first_line.starts_with(prefix))
    {
        first_line
    } else {
        "invalid syntax or value type (value not shown)"
    };
    match location {
        Some((line, column)) => format!("line {line}, column {column}: {detail}"),
        None => detail.to_owned(),
    }
}

fn resolve_path_with_base(path: PathBuf, base_dir: Option<&Path>) -> PathBuf {
    if path.is_relative()
        && let Some(base) = base_dir
    {
        return base.join(path);
    }
    path
}

fn resolve_provider<F>(
    req: ProviderSectionRequest,
    base_dir: Option<&Path>,
    env_lookup: &F,
    raw_secrets: &mut Vec<String>,
) -> Result<ProviderSpec, ServerError>
where
    F: Fn(&str) -> Option<String>,
{
    if req.api_key.is_some() {
        return Err(ServerError::InlineSecretForbidden {
            field: "provider.api_key".to_owned(),
        });
    }

    let kind = req.kind.ok_or_else(|| ServerError::InvalidConfig {
        field: "provider.kind".to_owned(),
        reason: "provider.kind must be configured explicitly".to_owned(),
    })?;
    let base_url = req.base_url.ok_or_else(|| ServerError::InvalidConfig {
        field: "provider.base_url".to_owned(),
        reason: "provider.base_url must be configured explicitly".to_owned(),
    })?;
    let model = req.model.ok_or_else(|| ServerError::InvalidConfig {
        field: "provider.model".to_owned(),
        reason: "provider.model must be configured explicitly".to_owned(),
    })?;

    let provider_id = match req.provider_id {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ServerError::InvalidConfig {
                    field: "provider.provider_id".to_owned(),
                    reason: "provider.provider_id must not be blank".to_owned(),
                });
            }
            trimmed.to_owned()
        }
        None => kind.default_provider_id().to_owned(),
    };

    let api_key_ref = SecretRef {
        env: req.api_key_env,
        file: req.api_key_file,
        value: None,
    };
    let api_key = api_key_ref.resolve_with("provider.api_key", base_dir, env_lookup)?;
    raw_secrets.push(api_key.expose().to_owned());

    let default_headers = merge_safe_headers(
        "provider",
        req.default_headers,
        &req.secret_headers,
        base_dir,
        env_lookup,
        raw_secrets,
    )?;

    let mut endpoint_req = ProviderEndpointRequest::new(base_url, model, api_key.expose());
    endpoint_req.default_max_output_tokens = req.max_output_tokens;
    endpoint_req.connect_timeout_ms = req.connect_timeout_ms;
    endpoint_req.stream_idle_timeout_ms = req.stream_idle_timeout_ms;
    endpoint_req.profile = req.profile.unwrap_or_default().into();
    endpoint_req.unsupported_option_policy = req.unsupported_option_policy.unwrap_or_default();
    if let Some(chat_compat) = req.chat_compat {
        endpoint_req.chat_compat = chat_compat;
    }
    if let Some(anthropic_compat) = req.anthropic_compat {
        endpoint_req.anthropic_compat = anthropic_compat;
    }
    if let Some(responses_compat) = req.responses_compat {
        endpoint_req.responses_compat = responses_compat;
    }
    endpoint_req.default_options = req.default_options;
    endpoint_req.default_headers = default_headers;

    let endpoint = endpoint_req.resolve()?;
    Ok(ProviderSpec {
        kind,
        provider_id,
        endpoint,
    })
}

fn resolve_web_fetch<F>(
    req: WebFetchSectionRequest,
    base_dir: Option<&Path>,
    env_lookup: &F,
    raw_secrets: &mut Vec<String>,
) -> Result<Option<WebFetchAssemblySpec>, ServerError>
where
    F: Fn(&str) -> Option<String>,
{
    if !req.enabled {
        return Ok(None);
    }

    let default_headers = merge_safe_headers(
        "web_fetch",
        req.default_headers,
        &req.secret_headers,
        base_dir,
        env_lookup,
        raw_secrets,
    )?;

    let mut web_req = WebFetchConfigRequest::default();
    if let Some(schemes) = req.allowed_schemes {
        web_req.allowed_schemes = schemes;
    }
    if let Some(block_private) = req.block_private_networks {
        web_req.block_private_networks = block_private;
    }
    web_req.allowed_domains = req.allowed_domains;
    web_req.blocked_domains = req.blocked_domains;
    web_req.max_response_bytes = req.max_response_bytes;
    web_req.timeout_ms = req.timeout_ms;
    web_req.max_redirects = req.max_redirects;
    web_req.user_agent = req.user_agent;
    web_req.default_headers = default_headers;

    let client = web_req.resolve()?;
    Ok(Some(WebFetchAssemblySpec {
        client,
        require_approval: req.require_approval,
        auto_approved_domains: req.auto_approved_domains,
    }))
}

fn resolve_instructions(
    req: InstructionsSectionRequest,
    local_env: &LocalEnvSpec,
    base_dir: Option<&Path>,
) -> Result<Option<LocalInstructionSpec>, ServerError> {
    if req.system_prompt.is_some() && req.system_prompt_file.is_some() {
        return Err(ServerError::InvalidConfig {
            field: "instructions".to_owned(),
            reason: "cannot specify both `system_prompt` and `system_prompt_file`".to_owned(),
        });
    }

    if req.enabled == Some(false) {
        // `enabled = false` turns the whole instruction layer off, including the system
        // prompt; accepting a prompt here would silently drop it.
        if req.system_prompt.is_some() || req.system_prompt_file.is_some() {
            return Err(ServerError::InvalidConfig {
                field: "instructions.enabled".to_owned(),
                reason: "`enabled = false` disables the system prompt too; remove `system_prompt`/`system_prompt_file` or enable instructions".to_owned(),
            });
        }
        return Ok(None);
    }

    let system_prompt = match (req.system_prompt, req.system_prompt_file) {
        (Some(prompt), None) => Some(prompt),
        (None, Some(raw_path)) => {
            let resolved_path = resolve_path_with_base(raw_path, base_dir);
            let content =
                fs::read_to_string(&resolved_path).map_err(|err| ServerError::ConfigFileIo {
                    path: resolved_path,
                    reason: err.to_string(),
                })?;
            Some(content)
        }
        (None, None) => None,
        (Some(_), Some(_)) => unreachable!(),
    };

    let mut instr_req = LocalInstructionRequest::from_local_env(local_env);
    instr_req.system_prompt = system_prompt;
    instr_req.instruction_search_root =
        req.search_root.map(|p| resolve_path_with_base(p, base_dir));
    instr_req.include_environment = req.include_environment.unwrap_or(true);
    if let Some(max_bytes) = req.max_file_bytes {
        instr_req.max_file_bytes = Some(max_bytes);
    }

    Ok(Some(instr_req.resolve()?))
}

struct ResolvedMcpEntrySecrets {
    env: BTreeMap<String, String>,
    headers: BTreeMap<String, String>,
}

fn resolve_mcp_entry_secrets<F>(
    idx: usize,
    entry: &McpServerSectionRequest,
    base_dir: Option<&Path>,
    env_lookup: &F,
    raw_secrets: &mut Vec<String>,
) -> Result<ResolvedMcpEntrySecrets, ServerError>
where
    F: Fn(&str) -> Option<String>,
{
    match (&entry.command, &entry.endpoint_url) {
        (Some(_), Some(_)) => {
            return Err(ServerError::InvalidConfig {
                field: format!("mcp_servers[{idx}]"),
                reason: format!(
                    "MCP server `{}` must set only one of `command` or `endpoint_url`",
                    entry.server_id
                ),
            });
        }
        (None, None) => {
            return Err(ServerError::InvalidConfig {
                field: format!("mcp_servers[{idx}]"),
                reason: format!(
                    "MCP server `{}` must set either `command` or `endpoint_url`",
                    entry.server_id
                ),
            });
        }
        (Some(_), None) => {
            if !entry.headers.is_empty() || !entry.secret_headers.is_empty() {
                return Err(ServerError::InvalidConfig {
                    field: format!("mcp_servers[{idx}].headers"),
                    reason: "stdio MCP server cannot configure HTTP headers".to_owned(),
                });
            }
        }
        (None, Some(_)) => {
            if !entry.args.is_empty()
                || entry.cwd.is_some()
                || !entry.env.is_empty()
                || !entry.secret_env.is_empty()
            {
                return Err(ServerError::InvalidConfig {
                    field: format!("mcp_servers[{idx}]"),
                    reason:
                        "streamable_http MCP server cannot configure stdio command/args/cwd/env"
                            .to_owned(),
                });
            }
        }
    }

    let mut env_map = BTreeMap::new();
    for (k, v) in &entry.env {
        if is_sensitive_key_name(k) {
            return Err(ServerError::InlineSecretForbidden {
                field: format!("mcp_servers[{idx}].env.{k}"),
            });
        }
        env_map.insert(k.clone(), v.clone());
    }
    for (k, secret_ref) in &entry.secret_env {
        if env_map.contains_key(k) {
            return Err(ServerError::InvalidConfig {
                field: format!("mcp_servers[{idx}].secret_env.{k}"),
                reason: format!("environment key `{k}` specified in both `env` and `secret_env`"),
            });
        }
        let token = secret_ref.resolve_with(
            &format!("mcp_servers[{idx}].secret_env.{k}"),
            base_dir,
            env_lookup,
        )?;
        raw_secrets.push(token.expose().to_owned());
        env_map.insert(k.clone(), token.expose().to_owned());
    }

    let headers_map = merge_safe_headers(
        &format!("mcp_servers[{idx}]"),
        entry.headers.clone(),
        &entry.secret_headers,
        base_dir,
        env_lookup,
        raw_secrets,
    )?;

    Ok(ResolvedMcpEntrySecrets {
        env: env_map,
        headers: headers_map,
    })
}

fn resolve_mcp_server(
    idx: usize,
    entry: McpServerSectionRequest,
    resolved_env: BTreeMap<String, String>,
    resolved_headers: BTreeMap<String, String>,
    local_env: &LocalEnvSpec,
    redacted_secrets: &RedactedSecrets,
    base_dir: Option<&Path>,
) -> Result<McpServerSpec, ServerError> {
    let mut mcp_req = match (entry.command, entry.endpoint_url) {
        (Some(cmd), None) => {
            let mut req = McpServerRequest::stdio(entry.server_id, cmd, entry.args);
            let os_sandbox = match entry.use_os_sandbox {
                Some(true) => match &local_env.resolved_os_sandbox {
                    Some(spec) => Some(spec.clone()),
                    None => {
                        return Err(ServerError::InvalidConfig {
                            field: format!("mcp_servers[{idx}].use_os_sandbox"),
                            reason: "use_os_sandbox=true requires workspace.os_sandbox=enforced"
                                .to_owned(),
                        });
                    }
                },
                Some(false) => None,
                None => local_env.resolved_os_sandbox.clone(),
            };
            if let McpTransportConfig::Stdio {
                cwd,
                env,
                inherit_scrubbed_env,
                scrubbed_secrets,
                os_sandbox: target_sandbox,
                ..
            } = &mut req.transport
            {
                *cwd = entry.cwd.map(|p| resolve_path_with_base(p, base_dir));
                *env = resolved_env;
                *inherit_scrubbed_env = entry.inherit_scrubbed_env.unwrap_or(true);
                *scrubbed_secrets = redacted_secrets.clone();
                *target_sandbox = os_sandbox;
            }
            req
        }
        (None, Some(url)) => {
            let mut req = McpServerRequest::streamable_http(entry.server_id, url);
            if let McpTransportConfig::StreamableHttp { headers, .. } = &mut req.transport {
                *headers = resolved_headers;
            }
            req
        }
        _ => unreachable!(),
    };

    mcp_req.namespace = entry.namespace;
    if let Some(exposure) = entry.exposure {
        mcp_req.exposure = exposure;
    }
    mcp_req.always_loaded_tools = entry.always_loaded_tools;
    mcp_req.allow_tools = entry.allow_tools;
    mcp_req.deny_tools = entry.deny_tools;
    mcp_req.effect_policy = entry.effect_policy.unwrap_or_default().into();
    mcp_req.tool_effect_overrides = entry.tool_effect_overrides;
    mcp_req.initialize_timeout_ms = entry.initialize_timeout_ms;
    mcp_req.request_timeout_ms = entry.request_timeout_ms;
    mcp_req.max_tools_per_server = entry.max_tools_per_server;
    mcp_req.max_response_bytes = entry.max_response_bytes;

    Ok(mcp_req.resolve()?)
}

fn merge_safe_headers<F>(
    section: &str,
    default_headers: BTreeMap<String, String>,
    secret_headers: &BTreeMap<String, SecretRef>,
    base_dir: Option<&Path>,
    env_lookup: &F,
    raw_secrets: &mut Vec<String>,
) -> Result<BTreeMap<String, String>, ServerError>
where
    F: Fn(&str) -> Option<String>,
{
    let mut merged = BTreeMap::new();
    let mut seen_lower = BTreeSet::new();

    for (name, value) in default_headers {
        if is_sensitive_key_name(&name) {
            return Err(ServerError::InlineSecretForbidden {
                field: format!("{section}.default_headers.{name}"),
            });
        }
        let lower = name.trim().to_ascii_lowercase();
        if !seen_lower.insert(lower) {
            return Err(ServerError::InvalidConfig {
                field: format!("{section}.default_headers.{name}"),
                reason: format!("duplicate HTTP header `{name}`"),
            });
        }
        merged.insert(name, value);
    }

    for (name, secret_ref) in secret_headers {
        let lower = name.trim().to_ascii_lowercase();
        if !seen_lower.insert(lower) {
            return Err(ServerError::InvalidConfig {
                field: format!("{section}.secret_headers.{name}"),
                reason: format!("HTTP header `{name}` conflicts with an existing header"),
            });
        }
        let token = secret_ref.resolve_with(
            &format!("{section}.secret_headers.{name}"),
            base_dir,
            env_lookup,
        )?;
        raw_secrets.push(token.expose().to_owned());
        merged.insert(name.clone(), token.expose().to_owned());
    }

    Ok(merged)
}

fn resolve_logging<F>(
    req: LoggingSectionRequest,
    env_lookup: &F,
) -> Result<LoggingSpec, ServerError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(level) = req.level {
        return Ok(LoggingSpec {
            level,
            env_filter: None,
        });
    }

    if let Some(raw_env) = env_lookup("RUST_LOG") {
        let trimmed = raw_env.trim();
        if !trimmed.is_empty() {
            return Ok(LoggingSpec {
                level: LogLevel::Info,
                env_filter: Some(trimmed.to_owned()),
            });
        }
    }

    Ok(LoggingSpec {
        level: LogLevel::Info,
        env_filter: None,
    })
}

/// Top-level CLI outcome parsed for the `hameo-server` binary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerCliAction {
    PrintVersion,
    PrintHelp,
    Run(ServerCliOverrides),
}

/// Explicit CLI configuration overrides accepted by `hameo-server`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerCliOverrides {
    pub config_path: Option<PathBuf>,
    pub provider: Option<ProviderKind>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub session_dir: Option<PathBuf>,
    pub approval_mode: Option<ApprovalMode>,
    pub sandbox_mode: Option<SandboxMode>,
    pub os_sandbox: Option<OsSandboxConfig>,
    pub log_level: Option<LogLevel>,
}

impl ServerCliAction {
    /// Returns formatted CLI usage text for `--help`.
    #[must_use]
    pub const fn help_text() -> &'static str {
        "\
hameo-server — Hameo Stdio JSON-RPC v1 host daemon

USAGE:
    hameo-server [OPTIONS]

OPTIONS:
    -c, --config <PATH>            Path to a .toml or .json server configuration file
        --provider <KIND>          openai_responses | openai_chat_completions | anthropic_messages
        --base-url <URL>           Provider endpoint base URL
        --model <MODEL>            Default model identifier
        --api-key-env <VAR>        Environment variable holding the provider API key
        --api-key-file <PATH>      File path holding the provider API key
        --workspace <DIR>          Workspace root directory
        --session-dir <DIR>        Session JSONL root directory
        --approval-mode <MODE>     read_only | ask | auto_edit | full_auto
        --sandbox-mode <MODE>      read_only | workspace_write | restricted_network | unrestricted
        --os-sandbox <STATE>       disabled | enforced
        --log-level <LEVEL>        error | warn | info | debug | trace (stderr only)
    -V, --version                  Print version information
    -h, --help                     Print help information
"
    }

    /// Parses CLI arguments into an explicit [`ServerCliAction`].
    ///
    /// Rejects unknown flags, positional arguments, inline `--api-key` plaintext secrets,
    /// and conflicting `--api-key-env` + `--api-key-file` flags.
    ///
    /// # Errors
    /// Returns [`ServerError::InvalidCliArgs`], [`ServerError::InlineSecretForbidden`],
    /// [`ServerError::AmbiguousSecretSource`], or [`ServerError::InvalidConfig`].
    pub fn parse_from<I, S>(args: I) -> Result<Self, ServerError>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut iter = args.into_iter().map(Into::into).skip(1);
        let mut overrides = ServerCliOverrides::default();

        while let Some(raw_os) = iter.next() {
            let raw = raw_os.into_string().map_err(|_| {
                ServerError::InvalidCliArgs("non-UTF-8 CLI argument (value not shown)".to_owned())
            })?;

            match raw.as_str() {
                "-V" | "--version" => return Ok(Self::PrintVersion),
                "-h" | "--help" => return Ok(Self::PrintHelp),
                _ => {}
            }

            let (flag, inline_val) = match raw.split_once('=') {
                Some((k, v)) if k.starts_with("--") => (k, Some(v.to_owned())),
                _ => (raw.as_str(), None),
            };

            if flag == "--api-key" {
                return Err(ServerError::InlineSecretForbidden {
                    field: "cli.--api-key".to_owned(),
                });
            }

            let mut take_value = |flag_name: &str| -> Result<String, ServerError> {
                if let Some(val) = inline_val.clone() {
                    return Ok(val);
                }
                let missing =
                    || ServerError::InvalidCliArgs(format!("flag `{flag_name}` requires a value"));
                let next = iter.next().ok_or_else(missing)?;
                let value = next.into_string().map_err(|_| {
                    ServerError::InvalidCliArgs(format!(
                        "non-UTF-8 value for `{flag_name}` (value not shown)"
                    ))
                })?;
                // A following flag is never a value: consuming it would hide the flag and let
                // the token after it (possibly a secret) surface as a positional argument.
                if value.len() > 1 && value.starts_with('-') {
                    return Err(missing());
                }
                Ok(value)
            };

            match flag {
                "-c" | "--config" => {
                    overrides.config_path = Some(PathBuf::from(take_value(flag)?));
                }
                "--provider" => {
                    overrides.provider = Some(ProviderKind::from_str(&take_value(flag)?)?);
                }
                "--base-url" => {
                    overrides.base_url = Some(take_value(flag)?);
                }
                "--model" => {
                    overrides.model = Some(take_value(flag)?);
                }
                "--api-key-env" => {
                    overrides.api_key_env = Some(take_value(flag)?);
                }
                "--api-key-file" => {
                    overrides.api_key_file = Some(PathBuf::from(take_value(flag)?));
                }
                "--workspace" => {
                    overrides.workspace = Some(PathBuf::from(take_value(flag)?));
                }
                "--session-dir" => {
                    overrides.session_dir = Some(PathBuf::from(take_value(flag)?));
                }
                "--approval-mode" => {
                    overrides.approval_mode = Some(parse_approval_mode(&take_value(flag)?)?);
                }
                "--sandbox-mode" => {
                    overrides.sandbox_mode = Some(parse_sandbox_mode(&take_value(flag)?)?);
                }
                "--os-sandbox" => {
                    overrides.os_sandbox = Some(OsSandboxConfig::from_str(&take_value(flag)?)?);
                }
                "--log-level" => {
                    overrides.log_level = Some(LogLevel::from_str(&take_value(flag)?)?);
                }
                other if other.starts_with('-') => {
                    let name = other.split('=').next().unwrap_or(other);
                    return Err(ServerError::InvalidCliArgs(format!(
                        "unknown CLI flag `{name}`"
                    )));
                }
                _ => {
                    return Err(ServerError::InvalidCliArgs(
                        "unexpected positional argument (value not shown)".to_owned(),
                    ));
                }
            }
        }

        if overrides.api_key_env.is_some() && overrides.api_key_file.is_some() {
            return Err(ServerError::AmbiguousSecretSource {
                field: "cli.api_key".to_owned(),
            });
        }

        Ok(Self::Run(overrides))
    }
}

impl ServerCliOverrides {
    /// Builds an unvalidated [`ServerConfigRequest`] from `--config`, `HAMEO_CONFIG`,
    /// or pure CLI flags and applies explicit CLI overrides relative to `cwd`.
    ///
    /// # Errors
    /// Returns [`ServerError`] when no configuration source was provided or loading the file fails.
    pub fn load_request<F>(
        &self,
        cwd: &Path,
        env_lookup: &F,
    ) -> Result<ServerConfigRequest, ServerError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let explicit_cfg = self
            .config_path
            .as_ref()
            .map(|p| resolve_path_with_base(p.clone(), Some(cwd)));
        let env_cfg = env_lookup(ENV_CONFIG_PATH)
            .map(|raw| raw.trim().to_owned())
            .filter(|raw| !raw.is_empty())
            .map(|raw| resolve_path_with_base(PathBuf::from(raw), Some(cwd)));

        let mut request = if let Some(path) = explicit_cfg.or(env_cfg) {
            ServerConfigRequest::from_file(path)?
        } else if self.provider.is_some()
            || self.base_url.is_some()
            || self.model.is_some()
            || self.api_key_env.is_some()
            || self.api_key_file.is_some()
            || self.workspace.is_some()
        {
            ServerConfigRequest::default()
        } else {
            return Err(ServerError::InvalidConfig {
                field: "config".to_owned(),
                reason: format!(
                    "missing configuration: pass `--config <PATH>`, set `{ENV_CONFIG_PATH}`, or provide provider & workspace flags"
                ),
            });
        };

        request.apply_cli_overrides(self, cwd);
        Ok(request)
    }
}

fn parse_approval_mode(raw: &str) -> Result<ApprovalMode, ServerError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read_only" | "read-only" => Ok(ApprovalMode::ReadOnly),
        "ask" => Ok(ApprovalMode::Ask),
        "auto_edit" | "auto-edit" => Ok(ApprovalMode::AutoEdit),
        "full_auto" | "full-auto" => Ok(ApprovalMode::FullAuto),
        other => Err(ServerError::InvalidConfig {
            field: "approval.mode".to_owned(),
            reason: format!(
                "unknown approval_mode `{other}` (expected read_only, ask, auto_edit, or full_auto)"
            ),
        }),
    }
}

fn parse_sandbox_mode(raw: &str) -> Result<SandboxMode, ServerError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read_only" | "read-only" => Ok(SandboxMode::ReadOnly),
        "workspace_write" | "workspace-write" => Ok(SandboxMode::WorkspaceWrite),
        "restricted_network" | "restricted-network" => Ok(SandboxMode::RestrictedNetwork),
        "unrestricted" => Ok(SandboxMode::Unrestricted),
        other => Err(ServerError::InvalidConfig {
            field: "workspace.sandbox_mode".to_owned(),
            reason: format!(
                "unknown sandbox_mode `{other}` (expected read_only, workspace_write, restricted_network, or unrestricted)"
            ),
        }),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::PathBuf;

    use hameo_mcp::McpEffectPolicy;
    use hameo_mcp::McpTransportConfig;
    use hameo_protocol::ApprovalMode;
    use hameo_protocol::ErrorCode;
    use hameo_protocol::SessionId;
    use hameo_tools::EffectClass;
    use hameo_tools::SandboxMode;
    use hameo_tools::ToolExposure;

    use super::LogLevel;
    use super::ProviderKind;
    use super::SERVER_VERSION;
    use super::SecretRef;
    use super::ServerCliAction;
    use super::ServerCliOverrides;
    use super::ServerConfigRequest;
    use crate::error::ServerError;

    struct TempDirGuard(PathBuf);
    impl TempDirGuard {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir()
                .join(format!("hameo-srv-cfg-{label}-{}", SessionId::generate()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn env_from(vars: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> + 'static {
        let map: BTreeMap<String, String> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |name: &str| map.get(name).cloned()
    }

    #[test]
    fn resolves_full_toml_and_json_configs_with_redacted_debug_and_relative_paths() {
        let dir = TempDirGuard::new("full-toml-json");
        let ws = dir.path().join("workspace");
        let cfg_dir = dir.path().join("etc");
        let key_file = cfg_dir.join("secrets").join("api.key");
        let prompt_file = cfg_dir.join("system.txt");
        let mcp_cwd = dir.path().join("mcp-cwd");
        fs::create_dir_all(&ws).expect("create ws");
        fs::create_dir_all(key_file.parent().expect("parent")).expect("create key dir");
        fs::create_dir_all(&mcp_cwd).expect("create mcp cwd");

        let canary_key = "sk-test-api-key-999888";
        let canary_hdr = "bearer-header-secret-777";
        let canary_mcp_env = "mcp-env-secret-666";
        let canary_extra = "extra-redacted-secret-555";
        fs::write(&key_file, format!("{canary_key}\n")).expect("write key file");
        fs::write(&prompt_file, "System instructions from file.").expect("write prompt");

        let toml_text = r#"
[provider]
kind = "openai_responses"
base_url = "https://api.example.test/v1"
model = "gpt-5"
api_key_file = "secrets/api.key"
max_output_tokens = 2048

[provider.secret_headers]
X-Gateway-Auth = { env = "TEST_GW_HDR" }

[workspace]
root = "../workspace"
sandbox_mode = "workspace_write"
max_read_bytes = 65536

[storage]
repair_truncated_tail = false

[runtime]
max_steps_per_turn = 12
prefer_strict_tool_schemas = true

[runtime.context_budget]
context_window_tokens = 8192
trigger_threshold_percent = 75

[runtime.retry_policy]
max_retries = 2
initial_backoff_ms = 100
max_backoff_ms = 1000

[approval]
mode = "auto_edit"
request_timeout_ms = 4000

[instructions]
system_prompt_file = "system.txt"

[web_fetch]
enabled = true
require_approval = true
auto_approved_domains = ["example.com"]

[[mcp_servers]]
server_id = "local_tools"
command = "sh"
args = ["-c", "echo ok"]
cwd = "../mcp-cwd"
always_loaded_tools = ["ping"]

[mcp_servers.secret_env]
REMOTE_SECRET = { env = "TEST_MCP_SECRET" }

[mcp_servers.tool_effect_overrides]
ping = "read_only"

[logging]
level = "trace"

[secrets]
redacted = [{ env = "TEST_EXTRA_SECRET" }]
"#;
        let toml_path = cfg_dir.join("server.toml");
        fs::write(&toml_path, toml_text).expect("write server.toml");

        let req = ServerConfigRequest::from_file(&toml_path).expect("load toml file");
        let req_dbg = format!("{req:?}");
        for secret in [canary_key, canary_hdr, canary_mcp_env, canary_extra] {
            assert!(!req_dbg.contains(secret));
        }

        let home = dir.path().join("home");
        let home_str = home.to_string_lossy().into_owned();
        let env_lookup = env_from(&[
            ("HOME", home_str.as_str()),
            ("TEST_GW_HDR", canary_hdr),
            ("TEST_MCP_SECRET", canary_mcp_env),
            ("TEST_EXTRA_SECRET", canary_extra),
        ]);
        let spec = req.resolve_with_env(&env_lookup).expect("resolve toml");
        let spec_dbg = format!("{spec:?}");
        for secret in [canary_key, canary_hdr, canary_mcp_env, canary_extra] {
            assert!(!spec_dbg.contains(secret), "Debug leaked secret `{secret}`");
        }

        assert_eq!(spec.provider.kind, ProviderKind::OpenAiResponses);
        assert_eq!(spec.provider.provider_id, "openai-responses");
        assert_eq!(spec.provider.endpoint.api_key.expose(), canary_key);
        assert_eq!(
            spec.provider
                .endpoint
                .default_headers
                .get("X-Gateway-Auth")
                .map(String::as_str),
            Some(canary_hdr)
        );
        assert_eq!(spec.local_env.sandbox_mode, SandboxMode::WorkspaceWrite);
        assert_eq!(spec.local_env.max_read_bytes, 65536);
        assert_eq!(spec.storage.root_dir, home.join(".hameo/sessions"));
        assert!(
            !spec
                .storage
                .root_dir
                .starts_with(&spec.local_env.workspace_root),
            "default session store must live outside the agent-writable workspace"
        );
        assert!(!spec.storage.repair_truncated_tail);
        assert_eq!(spec.runtime.max_steps_per_turn, 12);
        assert!(spec.runtime.context_budget.is_some());
        assert_eq!(spec.runtime.retry_policy.max_retries, 2);
        assert!(spec.tool_schema_policy.prefer_strict);
        assert_eq!(spec.approval.mode, ApprovalMode::AutoEdit);
        assert_eq!(spec.approval.request_timeout_ms, Some(4000));
        assert_eq!(
            spec.instructions
                .as_ref()
                .and_then(|i| i.system_prompt.as_deref()),
            Some("System instructions from file.")
        );
        assert!(spec.web_fetch.as_ref().is_some_and(|w| w.require_approval));
        assert_eq!(spec.mcp_servers.len(), 1);
        assert_eq!(
            spec.mcp_servers[0].effect_policy,
            McpEffectPolicy::DefaultNonIdempotent
        );
        assert_eq!(spec.mcp_servers[0].exposure, ToolExposure::Deferred);
        assert_eq!(
            spec.mcp_servers[0].tool_effect_overrides.get("ping"),
            Some(&EffectClass::ReadOnly)
        );
        match &spec.mcp_servers[0].transport {
            McpTransportConfig::Stdio {
                env,
                scrubbed_secrets,
                ..
            } => {
                assert_eq!(
                    env.get("REMOTE_SECRET").map(String::as_str),
                    Some(canary_mcp_env)
                );
                assert!(
                    scrubbed_secrets
                        .as_slices()
                        .contains(&canary_key.to_owned())
                );
                assert!(
                    scrubbed_secrets
                        .as_slices()
                        .contains(&canary_extra.to_owned())
                );
            }
            McpTransportConfig::StreamableHttp { .. } => panic!("expected stdio"),
        }
        assert_eq!(spec.logging.level, LogLevel::Trace);

        // Equivalent JSON config loads cleanly too.
        let json_path = cfg_dir.join("server.json");
        fs::write(
            &json_path,
            serde_json::json!({
                "provider": {
                    "kind": "anthropic_messages",
                    "base_url": "https://api.anthropic.example/v1",
                    "model": "claude-sonnet-4-5",
                    "api_key_env": "ANTHROPIC_KEY"
                },
                "workspace": {
                    "root": "../workspace",
                    "sandbox_mode": "read_only"
                }
            })
            .to_string(),
        )
        .expect("write server.json");

        let json_req = ServerConfigRequest::from_file(&json_path).expect("load json file");
        let json_spec = json_req
            .resolve_with_env(&env_from(&[
                ("ANTHROPIC_KEY", "sk-ant-test-123"),
                ("HOME", home_str.as_str()),
            ]))
            .expect("resolve json");
        assert_eq!(json_spec.provider.kind, ProviderKind::AnthropicMessages);
        assert_eq!(json_spec.local_env.sandbox_mode, SandboxMode::ReadOnly);
        assert_eq!(json_spec.approval.mode, ApprovalMode::Ask);
        assert_eq!(json_spec.logging.level, LogLevel::Info);
    }

    #[test]
    fn rejects_plaintext_secrets_across_every_field_and_never_leaks_secret_in_errors() {
        let dir = TempDirGuard::new("inline-secrets");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let canary = "sk-plaintext-leak-guard-001122";

        // 1. provider.api_key inline literal in TOML
        let raw_toml = format!(
            r#"
[provider]
kind = "openai_responses"
base_url = "https://api.example.test/v1"
model = "gpt-5"
api_key = "{canary}"

[workspace]
root = "{}"
"#,
            ws.display()
        );
        let req = ServerConfigRequest::from_toml_str(&raw_toml).expect("parse wrapper");
        assert!(!format!("{req:?}").contains(canary));
        let err = req
            .resolve_with_env(&env_from(&[]))
            .expect_err("inline provider.api_key must fail");
        assert!(matches!(
            err,
            ServerError::InlineSecretForbidden { ref field } if field == "provider.api_key"
        ));
        assert!(!err.to_string().contains(canary));
        assert_eq!(err.code(), ErrorCode::InvalidInput);

        // 2. secrets.values inline literal
        let raw_values_toml = format!(
            r#"
[provider]
kind = "openai_responses"
base_url = "https://api.example.test/v1"
model = "gpt-5"
api_key_env = "OK_KEY"

[workspace]
root = "{}"

[secrets]
values = ["{canary}"]
"#,
            ws.display()
        );
        let req = ServerConfigRequest::from_toml_str(&raw_values_toml).expect("parse values");
        let err = req
            .resolve_with_env(&env_from(&[("OK_KEY", "sk-ok")]))
            .expect_err("inline secrets.values must fail");
        assert!(matches!(
            err,
            ServerError::InlineSecretForbidden { ref field } if field == "secrets.values"
        ));
        assert!(!err.to_string().contains(canary));

        // 3. secret_ref.value inline literal
        let raw_ref_val = format!(
            r#"
[provider]
kind = "openai_responses"
base_url = "https://api.example.test/v1"
model = "gpt-5"
api_key_env = "OK_KEY"

[workspace]
root = "{}"

[secrets]
redacted = [{{ value = "{canary}" }}]
"#,
            ws.display()
        );
        let req = ServerConfigRequest::from_toml_str(&raw_ref_val).expect("parse secret_ref.value");
        let err = req
            .resolve_with_env(&env_from(&[("OK_KEY", "sk-ok")]))
            .expect_err("inline secret_ref.value must fail");
        assert!(matches!(err, ServerError::InlineSecretForbidden { .. }));
        assert!(!err.to_string().contains(canary));

        // 4. sensitive header in provider.default_headers / web_fetch.default_headers / mcp.headers / mcp.env
        let mut req = ServerConfigRequest::for_workspace(
            super::ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "https://api.example.test/v1",
                "gpt-5",
            )
            .with_api_key_env("OK_KEY"),
            &ws,
        );
        req.provider
            .default_headers
            .insert("Authorization".to_owned(), format!("Bearer {canary}"));
        let err = req
            .resolve_with_env(&env_from(&[("OK_KEY", "sk-ok")]))
            .expect_err("sensitive header must fail");
        assert!(matches!(err, ServerError::InlineSecretForbidden { .. }));
        assert!(!err.to_string().contains(canary));

        let mut mcp_env_req = ServerConfigRequest::for_workspace(
            super::ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "https://api.example.test/v1",
                "gpt-5",
            )
            .with_api_key_env("OK_KEY"),
            &ws,
        );
        let mut mcp = super::McpServerSectionRequest::stdio("srv", "echo", vec![]);
        mcp.env.insert("GITHUB_TOKEN".to_owned(), canary.to_owned());
        mcp_env_req.mcp_servers.push(mcp);
        let err = mcp_env_req
            .resolve_with_env(&env_from(&[("OK_KEY", "sk-ok")]))
            .expect_err("sensitive mcp env must fail");
        assert!(matches!(err, ServerError::InlineSecretForbidden { .. }));
        assert!(!err.to_string().contains(canary));
    }

    #[test]
    fn returns_structured_errors_for_every_config_and_secret_failure_mode() {
        let dir = TempDirGuard::new("error-matrix");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");

        // ConfigFileIo
        let missing_cfg = dir.path().join("missing.toml");
        assert!(matches!(
            ServerConfigRequest::from_file(&missing_cfg),
            Err(ServerError::ConfigFileIo { .. })
        ));

        // UnsupportedConfigFormat
        let yaml_cfg = dir.path().join("server.yaml");
        fs::write(&yaml_cfg, "provider: {}\n").expect("write yaml");
        assert!(matches!(
            ServerConfigRequest::from_file(&yaml_cfg),
            Err(ServerError::UnsupportedConfigFormat { ref extension, .. }) if extension == "yaml"
        ));

        // TomlParse (including deny_unknown_fields)
        assert!(matches!(
            ServerConfigRequest::from_toml_str("unknown_top_key = 1"),
            Err(ServerError::TomlParse(_))
        ));

        // JsonParse
        assert!(matches!(
            ServerConfigRequest::from_json_str("{not json"),
            Err(ServerError::JsonParse(_))
        ));

        // MissingSecretSource & AmbiguousSecretSource & InvalidSecretEnvName & MissingSecretEnvVar & SecretFileError
        assert!(matches!(
            SecretRef::default().resolve_with("k", None, &env_from(&[])),
            Err(ServerError::MissingSecretSource { .. })
        ));
        assert!(matches!(
            SecretRef {
                env: Some("A".to_owned()),
                file: Some(PathBuf::from("b")),
                value: None,
            }
            .resolve_with("k", None, &env_from(&[])),
            Err(ServerError::AmbiguousSecretSource { .. })
        ));
        assert!(matches!(
            SecretRef::from_env("BAD=NAME").resolve_with("k", None, &env_from(&[])),
            Err(ServerError::InvalidSecretEnvName { .. })
        ));
        assert!(matches!(
            SecretRef::from_env("UNSET_VAR").resolve_with("k", None, &env_from(&[])),
            Err(ServerError::MissingSecretEnvVar { .. })
        ));
        assert!(matches!(
            SecretRef::from_env("EMPTY_VAR").resolve_with(
                "k",
                None,
                &env_from(&[("EMPTY_VAR", "   ")])
            ),
            Err(ServerError::MissingSecretEnvVar { .. })
        ));
        let empty_secret_file = dir.path().join("empty.key");
        fs::write(&empty_secret_file, "  \n").expect("write blank secret file");
        assert!(matches!(
            SecretRef::from_file(&empty_secret_file).resolve_with("k", None, &env_from(&[])),
            Err(ServerError::SecretFileError { .. })
        ));
        assert!(matches!(
            SecretRef::from_file(dir.path().join("no-such.key")).resolve_with(
                "k",
                None,
                &env_from(&[])
            ),
            Err(ServerError::SecretFileError { .. })
        ));

        let valid_provider = super::ProviderSectionRequest::new(
            ProviderKind::OpenAiResponses,
            "https://api.example.test/v1",
            "gpt-5",
        )
        .with_api_key_env("OK_KEY");
        let home = dir.path().join("home");
        let ok_env = env_from(&[("OK_KEY", "sk-ok"), ("HOME", &home.to_string_lossy())]);

        // Missing workspace.root
        let no_ws = ServerConfigRequest {
            provider: valid_provider.clone(),
            ..ServerConfigRequest::default()
        };
        assert!(matches!(
            no_ws.resolve_with_env(&ok_env),
            Err(ServerError::InvalidConfig { ref field, .. }) if field == "workspace.root"
        ));

        // Missing provider fields
        let no_prov = ServerConfigRequest {
            workspace: super::WorkspaceSectionRequest::for_root(&ws),
            ..ServerConfigRequest::default()
        };
        assert!(matches!(
            no_prov.resolve_with_env(&ok_env),
            Err(ServerError::InvalidConfig { ref field, .. }) if field == "provider.kind"
        ));

        // Duplicate MCP server_id
        let mut dup_mcp = ServerConfigRequest::for_workspace(valid_provider.clone(), &ws);
        dup_mcp
            .mcp_servers
            .push(super::McpServerSectionRequest::stdio("dup", "echo", vec![]));
        dup_mcp
            .mcp_servers
            .push(super::McpServerSectionRequest::stdio("dup", "echo", vec![]));
        assert!(matches!(
            dup_mcp.resolve_with_env(&ok_env),
            Err(ServerError::InvalidConfig { .. })
        ));

        // MCP both command & endpoint_url
        let mut both_mcp = ServerConfigRequest::for_workspace(valid_provider.clone(), &ws);
        let mut bad_mcp = super::McpServerSectionRequest::stdio("s1", "echo", vec![]);
        bad_mcp.endpoint_url = Some("https://mcp.example/sse".to_owned());
        both_mcp.mcp_servers.push(bad_mcp);
        assert!(matches!(
            both_mcp.resolve_with_env(&ok_env),
            Err(ServerError::InvalidConfig { .. })
        ));

        // Both system_prompt and system_prompt_file
        let mut both_instr = ServerConfigRequest::for_workspace(valid_provider.clone(), &ws);
        both_instr.instructions.system_prompt = Some("inline".to_owned());
        both_instr.instructions.system_prompt_file = Some(PathBuf::from("file.txt"));
        assert!(matches!(
            both_instr.resolve_with_env(&ok_env),
            Err(ServerError::InvalidConfig { ref field, .. }) if field == "instructions"
        ));

        // Zero approval timeout
        let mut zero_appr = ServerConfigRequest::for_workspace(valid_provider.clone(), &ws);
        zero_appr.approval.request_timeout_ms = Some(0);
        assert!(matches!(
            zero_appr.resolve_with_env(&ok_env),
            Err(ServerError::InvalidConfig { ref field, .. }) if field == "approval.request_timeout_ms"
        ));

        // Underlying ProviderConfig / LocalEnv / Engine / Web / Mcp validation errors
        let mut bad_url = ServerConfigRequest::for_workspace(
            super::ProviderSectionRequest::new(ProviderKind::OpenAiResponses, "ftp://bad", "gpt-5")
                .with_api_key_env("OK_KEY"),
            &ws,
        );
        bad_url.runtime.max_steps_per_turn = Some(1);
        assert!(matches!(
            bad_url.resolve_with_env(&ok_env),
            Err(ServerError::ProviderConfig(_))
        ));

        let bad_ws = ServerConfigRequest::for_workspace(
            valid_provider.clone(),
            dir.path().join("missing-workspace"),
        );
        assert!(matches!(
            bad_ws.resolve_with_env(&ok_env),
            Err(ServerError::LocalEnv(_))
        ));

        let mut bad_engine = ServerConfigRequest::for_workspace(valid_provider.clone(), &ws);
        bad_engine.runtime.max_steps_per_turn = Some(0);
        assert!(matches!(
            bad_engine.resolve_with_env(&ok_env),
            Err(ServerError::Engine(_))
        ));

        let mut bad_web = ServerConfigRequest::for_workspace(valid_provider.clone(), &ws);
        bad_web.web_fetch.enabled = true;
        bad_web.web_fetch.allowed_schemes = Some(vec!["ftp".to_owned()]);
        assert!(matches!(
            bad_web.resolve_with_env(&ok_env),
            Err(ServerError::Web(_))
        ));

        let mut bad_mcp_id = ServerConfigRequest::for_workspace(valid_provider, &ws);
        bad_mcp_id
            .mcp_servers
            .push(super::McpServerSectionRequest::stdio(
                "bad id!",
                "echo",
                vec![],
            ));
        assert!(matches!(
            bad_mcp_id.resolve_with_env(&ok_env),
            Err(ServerError::Mcp(_))
        ));

        // Duplicate headers in default_headers & secret_headers
        let merged_err = super::merge_safe_headers(
            "provider",
            BTreeMap::from([("X-Custom".to_owned(), "a".to_owned())]),
            &BTreeMap::from([("x-custom".to_owned(), SecretRef::from_env("OK_KEY"))]),
            None,
            &ok_env,
            &mut Vec::new(),
        );
        assert!(matches!(merged_err, Err(ServerError::InvalidConfig { .. })));
    }

    #[test]
    fn cli_parser_supports_flags_version_help_and_rejects_inline_secrets_and_unknown_args() {
        assert_eq!(
            ServerCliAction::parse_from(["hameo-server", "--version"]).expect("version"),
            ServerCliAction::PrintVersion
        );
        assert_eq!(
            ServerCliAction::parse_from(["hameo-server", "-h"]).expect("help"),
            ServerCliAction::PrintHelp
        );
        assert!(!SERVER_VERSION.is_empty());

        let parsed = ServerCliAction::parse_from([
            "hameo-server",
            "--config=srv.toml",
            "--provider",
            "openai_chat",
            "--base-url",
            "https://example.test/v1",
            "--model",
            "gpt-test",
            "--api-key-env",
            "API_KEY_ENV",
            "--workspace",
            "ws",
            "--approval-mode",
            "full_auto",
            "--sandbox-mode",
            "read_only",
            "--os-sandbox",
            "disabled",
            "--log-level",
            "trace",
        ])
        .expect("parse valid cli");
        let ServerCliAction::Run(overrides) = parsed else {
            panic!("expected Run");
        };
        assert_eq!(overrides.config_path, Some(PathBuf::from("srv.toml")));
        assert_eq!(
            overrides.provider,
            Some(ProviderKind::OpenAiChatCompletions)
        );
        assert_eq!(overrides.approval_mode, Some(ApprovalMode::FullAuto));
        assert_eq!(overrides.sandbox_mode, Some(SandboxMode::ReadOnly));
        assert_eq!(overrides.log_level, Some(LogLevel::Trace));

        assert!(matches!(
            ServerCliAction::parse_from(["hameo-server", "--api-key", "sk-secret"]),
            Err(ServerError::InlineSecretForbidden { .. })
        ));
        assert!(matches!(
            ServerCliAction::parse_from(["hameo-server", "--api-key=sk-secret"]),
            Err(ServerError::InlineSecretForbidden { .. })
        ));
        assert!(matches!(
            ServerCliAction::parse_from([
                "hameo-server",
                "--api-key-env",
                "A",
                "--api-key-file",
                "b"
            ]),
            Err(ServerError::AmbiguousSecretSource { .. })
        ));
        assert!(matches!(
            ServerCliAction::parse_from(["hameo-server", "--bogus"]),
            Err(ServerError::InvalidCliArgs(_))
        ));
        assert!(matches!(
            ServerCliAction::parse_from(["hameo-server", "--config"]),
            Err(ServerError::InvalidCliArgs(_))
        ));
        assert!(matches!(
            ServerCliAction::parse_from(["hameo-server", "positional"]),
            Err(ServerError::InvalidCliArgs(_))
        ));

        let dir = TempDirGuard::new("cli-load");
        let err = ServerCliOverrides::default()
            .load_request(dir.path(), &env_from(&[]))
            .expect_err("empty cli + no env config must fail");
        assert!(matches!(err, ServerError::InvalidConfig { .. }));
    }

    #[test]
    fn default_session_dir_is_outside_workspace_and_requires_home() {
        let dir = TempDirGuard::new("default-session-dir");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let home = dir.path().join("home");
        let home_str = home.to_string_lossy().into_owned();
        let req = || {
            ServerConfigRequest::for_workspace(
                super::ProviderSectionRequest::new(
                    ProviderKind::OpenAiResponses,
                    "https://api.example.test/v1",
                    "gpt-5",
                )
                .with_api_key_env("OK_KEY"),
                &ws,
            )
        };

        let spec = req()
            .resolve_with_env(&env_from(&[
                ("OK_KEY", "sk-ok"),
                ("HOME", home_str.as_str()),
            ]))
            .expect("resolve with HOME");
        assert_eq!(spec.storage.root_dir, home.join(".hameo/sessions"));
        assert!(
            !spec
                .storage
                .root_dir
                .starts_with(&spec.local_env.workspace_root)
        );

        let err = req()
            .resolve_with_env(&env_from(&[("OK_KEY", "sk-ok")]))
            .expect_err("no session_dir and no HOME must fail");
        assert!(matches!(
            err,
            ServerError::InvalidConfig { ref field, .. } if field == "storage.session_dir"
        ));

        let explicit = dir.path().join("explicit-sessions");
        let spec = req()
            .with_session_dir(&explicit)
            .resolve_with_env(&env_from(&[("OK_KEY", "sk-ok")]))
            .expect("explicit session_dir needs no HOME");
        assert_eq!(spec.storage.root_dir, explicit);
    }

    #[test]
    fn rejects_unknown_nested_keys_and_prompt_with_disabled_instructions() {
        let toml_typo = "[runtime.retry_policy]\nmax_retry = 3\n";
        let err = ServerConfigRequest::from_toml_str(toml_typo)
            .expect_err("misspelled nested key must be rejected");
        assert!(matches!(err, ServerError::TomlParse(_)), "{err:?}");
        assert!(
            err.to_string().contains("runtime.retry_policy.max_retry"),
            "{err}"
        );

        let json_typo = r#"{"provider": {"default_options": {"sampling": {"temprature": 0.2}}}}"#;
        let err = ServerConfigRequest::from_json_str(json_typo)
            .expect_err("misspelled nested option must be rejected");
        assert!(matches!(err, ServerError::JsonParse(_)), "{err:?}");
        assert!(
            err.to_string()
                .contains("provider.default_options.sampling.temprature"),
            "{err}"
        );

        let valid = "[runtime.retry_policy]\nmax_retries = 3\n\n[runtime.context_budget]\ncontext_window_tokens = 8192\n";
        ServerConfigRequest::from_toml_str(valid).expect("known nested keys still parse");

        let dir = TempDirGuard::new("instructions-disabled");
        let ws = dir.path().join("ws");
        fs::create_dir_all(&ws).expect("create ws");
        let mut req = ServerConfigRequest::for_workspace(
            super::ProviderSectionRequest::new(
                ProviderKind::OpenAiResponses,
                "https://api.example.test/v1",
                "gpt-5",
            )
            .with_api_key_env("OK_KEY"),
            &ws,
        )
        .with_session_dir(dir.path().join("sessions"));
        req.instructions.enabled = Some(false);
        req.instructions.system_prompt = Some("Always answer in French.".to_owned());
        let err = req
            .resolve_with_env(&env_from(&[("OK_KEY", "sk-ok")]))
            .expect_err("a prompt with disabled instructions must not be dropped silently");
        assert!(matches!(
            err,
            ServerError::InvalidConfig { ref field, .. } if field == "instructions.enabled"
        ));
    }

    #[test]
    fn parse_and_cli_errors_never_echo_config_values() {
        let canary = "sk-parse-leak-guard-778899";

        let err =
            ServerConfigRequest::from_toml_str(&format!("[provider]\napikey = \"{canary}\"\n"))
                .expect_err("unknown TOML field must fail");
        let msg = err.to_string();
        assert!(matches!(err, ServerError::TomlParse(_)));
        assert!(
            !msg.contains(canary),
            "TOML unknown-field error leaked: {msg}"
        );
        assert!(
            msg.contains("unknown field"),
            "key name should be kept: {msg}"
        );

        let err = ServerConfigRequest::from_toml_str(&format!(
            "[runtime]\nmax_steps_per_turn = \"{canary}\"\n"
        ))
        .expect_err("TOML type error must fail");
        let msg = err.to_string();
        assert!(!msg.contains(canary), "TOML type error leaked: {msg}");
        assert!(msg.contains("line 2"), "location should be kept: {msg}");

        let err = ServerConfigRequest::from_json_str(&format!(
            r#"{{"runtime":{{"max_steps_per_turn":"{canary}"}}}}"#
        ))
        .expect_err("JSON type error must fail");
        let msg = err.to_string();
        assert!(matches!(err, ServerError::JsonParse(_)));
        assert!(!msg.contains(canary), "JSON type error leaked: {msg}");

        let req =
            ServerConfigRequest::from_toml_str(&format!("[secrets]\nredacted = [\"{canary}\"]\n"))
                .expect("bare string in a SecretRef position parses as a forbidden literal");
        assert!(!format!("{req:?}").contains(canary));
        let err = req.secrets.redacted[0]
            .resolve_with("secrets.redacted[0]", None, &env_from(&[]))
            .expect_err("inline SecretRef literal must fail");
        assert!(matches!(err, ServerError::InlineSecretForbidden { .. }));
        assert!(!err.to_string().contains(canary));

        let short_flag_with_value = format!("-x={canary}");
        let cli_cases: [Vec<&str>; 3] = [
            vec!["hameo-server", "--api-key-file", "--api-key", canary],
            vec!["hameo-server", canary],
            vec!["hameo-server", short_flag_with_value.as_str()],
        ];
        for args in cli_cases {
            let err = ServerCliAction::parse_from(args).expect_err("invalid CLI must fail");
            assert!(matches!(err, ServerError::InvalidCliArgs(_)), "{err:?}");
            assert!(!err.to_string().contains(canary), "CLI error leaked: {err}");
        }
    }
}
