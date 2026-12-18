//! Explicit CLI argument parsing and configuration resolution for `hameo-cli`.

use std::ffi::OsString;
use std::fmt;
use std::path::Path;
use std::path::PathBuf;
use std::str::FromStr;

use hameo_protocol::SessionId;
use hameo_protocol::wire::v1::WireApprovalMode;

use crate::error::CliError;

/// Model provider protocol family forwarded to `hameo-server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerProviderKind {
    OpenAiResponses,
    OpenAiChatCompletions,
    AnthropicMessages,
}

impl ServerProviderKind {
    /// Returns the canonical `snake_case` value expected by `hameo-server --provider`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiResponses => "openai_responses",
            Self::OpenAiChatCompletions => "openai_chat_completions",
            Self::AnthropicMessages => "anthropic_messages",
        }
    }
}

impl fmt::Display for ServerProviderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ServerProviderKind {
    type Err = CliError;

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
            _ => Err(CliError::InvalidConfig {
                field: "provider".to_owned(),
                reason: "expected openai_responses, openai_chat_completions, or anthropic_messages"
                    .to_owned(),
            }),
        }
    }
}

/// Workspace sandbox tier forwarded to `hameo-server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerSandboxMode {
    ReadOnly,
    WorkspaceWrite,
    RestrictedNetwork,
    Unrestricted,
}

impl ServerSandboxMode {
    /// Returns the canonical `snake_case` value expected by `hameo-server --sandbox-mode`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::RestrictedNetwork => "restricted_network",
            Self::Unrestricted => "unrestricted",
        }
    }
}

impl fmt::Display for ServerSandboxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ServerSandboxMode {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_only" | "read-only" => Ok(Self::ReadOnly),
            "workspace_write" | "workspace-write" => Ok(Self::WorkspaceWrite),
            "restricted_network" | "restricted-network" => Ok(Self::RestrictedNetwork),
            "unrestricted" => Ok(Self::Unrestricted),
            _ => Err(CliError::InvalidConfig {
                field: "sandbox_mode".to_owned(),
                reason: "expected read_only, workspace_write, restricted_network, or unrestricted"
                    .to_owned(),
            }),
        }
    }
}

/// OS sandbox enforcement mode forwarded to `hameo-server`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerOsSandbox {
    Disabled,
    Enforced,
}

impl ServerOsSandbox {
    /// Returns the canonical `snake_case` value expected by `hameo-server --os-sandbox`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Enforced => "enforced",
        }
    }
}

impl fmt::Display for ServerOsSandbox {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ServerOsSandbox {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disabled" | "off" | "false" => Ok(Self::Disabled),
            "enforced" | "on" | "true" => Ok(Self::Enforced),
            _ => Err(CliError::InvalidConfig {
                field: "os_sandbox".to_owned(),
                reason: "expected disabled or enforced".to_owned(),
            }),
        }
    }
}

/// Server tracing verbosity forwarded to `hameo-server --log-level`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ServerLogLevel {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl ServerLogLevel {
    /// Returns the canonical lowercase directive accepted by `hameo-server --log-level`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

impl fmt::Display for ServerLogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ServerLogLevel {
    type Err = CliError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" | "warning" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            _ => Err(CliError::InvalidConfig {
                field: "log_level".to_owned(),
                reason: "expected error, warn, info, debug, or trace".to_owned(),
            }),
        }
    }
}

/// Parses an approval mode string without echoing raw user input on error.
///
/// # Errors
/// Returns [`CliError::InvalidConfig`] when `raw` is not one of
/// `read_only`, `ask`, `auto_edit`, or `full_auto`.
pub fn parse_approval_mode(raw: &str) -> Result<WireApprovalMode, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "read_only" | "read-only" => Ok(WireApprovalMode::ReadOnly),
        "ask" => Ok(WireApprovalMode::Ask),
        "auto_edit" | "auto-edit" => Ok(WireApprovalMode::AutoEdit),
        "full_auto" | "full-auto" => Ok(WireApprovalMode::FullAuto),
        _ => Err(CliError::InvalidConfig {
            field: "approval".to_owned(),
            reason: "expected read_only, ask, auto_edit, or full_auto".to_owned(),
        }),
    }
}

/// Returns the canonical `snake_case` representation of [`WireApprovalMode`].
#[must_use]
pub const fn approval_mode_as_str(mode: WireApprovalMode) -> &'static str {
    match mode {
        WireApprovalMode::ReadOnly => "read_only",
        WireApprovalMode::Ask => "ask",
        WireApprovalMode::AutoEdit => "auto_edit",
        WireApprovalMode::FullAuto => "full_auto",
    }
}

/// Unvalidated server launch and CLI transport options parsed from argv.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerLaunchRequest {
    pub server_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub provider: Option<ServerProviderKind>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub session_dir: Option<PathBuf>,
    pub approval_mode: Option<WireApprovalMode>,
    pub sandbox_mode: Option<ServerSandboxMode>,
    pub os_sandbox: Option<ServerOsSandbox>,
    pub log_level: Option<ServerLogLevel>,
    pub log_file: Option<PathBuf>,
    pub verbose: bool,
}

/// Validated, path-materialized server launch specification.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ServerLaunchSpec {
    pub server_path: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
    pub provider: Option<ServerProviderKind>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub api_key_env: Option<String>,
    pub api_key_file: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub session_dir: Option<PathBuf>,
    pub approval_mode: Option<WireApprovalMode>,
    pub sandbox_mode: Option<ServerSandboxMode>,
    pub os_sandbox: Option<ServerOsSandbox>,
    pub log_level: Option<ServerLogLevel>,
    pub log_file: Option<PathBuf>,
    pub verbose: bool,
}

impl ServerLaunchRequest {
    /// Validates options and resolves relative paths against `cwd`.
    ///
    /// # Errors
    /// Returns [`CliError::AmbiguousSecretSource`] or [`CliError::InvalidConfig`] when
    /// any flag value violates boundary validation.
    pub fn resolve(&self, cwd: &Path) -> Result<ServerLaunchSpec, CliError> {
        if self.api_key_env.is_some() && self.api_key_file.is_some() {
            return Err(CliError::AmbiguousSecretSource {
                field: "cli.api_key".to_owned(),
            });
        }

        let api_key_env = match &self.api_key_env {
            Some(raw) => {
                validate_env_var_name("api_key_env", raw)?;
                Some(raw.clone())
            }
            None => None,
        };

        let base_url = validate_non_empty_string("base_url", self.base_url.as_deref())?;
        let model = validate_non_empty_string("model", self.model.as_deref())?;

        Ok(ServerLaunchSpec {
            server_path: resolve_optional_path(self.server_path.as_deref(), "server", cwd)?,
            config_path: resolve_optional_path(self.config_path.as_deref(), "config", cwd)?,
            provider: self.provider,
            base_url,
            model,
            api_key_env,
            api_key_file: resolve_optional_path(self.api_key_file.as_deref(), "api_key_file", cwd)?,
            workspace: resolve_optional_path(self.workspace.as_deref(), "workspace", cwd)?,
            session_dir: resolve_optional_path(self.session_dir.as_deref(), "session_dir", cwd)?,
            approval_mode: self.approval_mode,
            sandbox_mode: self.sandbox_mode,
            os_sandbox: self.os_sandbox,
            log_level: self.log_level,
            log_file: resolve_optional_path(self.log_file.as_deref(), "log_file", cwd)?,
            verbose: self.verbose,
        })
    }
}

impl ServerLaunchSpec {
    /// Materializes CLI arguments forwarded when spawning `hameo-server`.
    ///
    /// Approval mode is only emitted when explicitly set by the user so server config files
    /// and persisted session modes remain authoritative otherwise.
    #[must_use]
    pub fn to_server_args(&self) -> Vec<OsString> {
        let mut args = Vec::new();
        if let Some(path) = &self.config_path {
            push_os_flag(&mut args, "--config", path);
        }
        if let Some(provider) = self.provider {
            push_str_flag(&mut args, "--provider", provider.as_str());
        }
        if let Some(base_url) = &self.base_url {
            push_str_flag(&mut args, "--base-url", base_url);
        }
        if let Some(model) = &self.model {
            push_str_flag(&mut args, "--model", model);
        }
        if let Some(env_var) = &self.api_key_env {
            push_str_flag(&mut args, "--api-key-env", env_var);
        }
        if let Some(path) = &self.api_key_file {
            push_os_flag(&mut args, "--api-key-file", path);
        }
        if let Some(path) = &self.workspace {
            push_os_flag(&mut args, "--workspace", path);
        }
        if let Some(path) = &self.session_dir {
            push_os_flag(&mut args, "--session-dir", path);
        }
        if let Some(mode) = self.approval_mode {
            push_str_flag(&mut args, "--approval-mode", approval_mode_as_str(mode));
        }
        if let Some(mode) = self.sandbox_mode {
            push_str_flag(&mut args, "--sandbox-mode", mode.as_str());
        }
        if let Some(os_sandbox) = self.os_sandbox {
            push_str_flag(&mut args, "--os-sandbox", os_sandbox.as_str());
        }
        if let Some(level) = self.log_level {
            push_str_flag(&mut args, "--log-level", level.as_str());
        }
        args
    }
}

/// Source of the user prompt for `hameo exec`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExecPromptSource {
    Inline(String),
    Stdin,
}

/// Unvalidated options parsed for `hameo exec`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExecRequest {
    pub server: ServerLaunchRequest,
    pub prompt: Option<String>,
    pub session_id: Option<String>,
    pub json: bool,
}

/// Validated specification for executing one headless `hameo exec` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecSpec {
    pub server: ServerLaunchSpec,
    pub prompt: ExecPromptSource,
    pub session_id: Option<SessionId>,
    pub json: bool,
}

impl ExecRequest {
    /// Validates prompt, optional session identifier, and server options.
    ///
    /// # Errors
    /// Returns [`CliError::InvalidCliArgs`] or [`CliError::InvalidConfig`] on invalid input.
    pub fn resolve(&self, cwd: &Path, stdin_is_tty: bool) -> Result<ExecSpec, CliError> {
        let server = self.server.resolve(cwd)?;
        let prompt = match self.prompt.as_deref() {
            Some("-") => ExecPromptSource::Stdin,
            Some(text) => {
                if text.trim().is_empty() {
                    return Err(CliError::InvalidCliArgs(
                        "exec prompt must not be empty".to_owned(),
                    ));
                }
                ExecPromptSource::Inline(text.to_owned())
            }
            None => {
                if stdin_is_tty {
                    return Err(CliError::InvalidCliArgs(
                        "exec requires a prompt argument or piped stdin".to_owned(),
                    ));
                }
                ExecPromptSource::Stdin
            }
        };
        let session_id = parse_optional_session_id(self.session_id.as_deref())?;
        Ok(ExecSpec {
            server,
            prompt,
            session_id,
            json: self.json,
        })
    }
}

/// Unvalidated options parsed for interactive `hameo` REPL mode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReplRequest {
    pub server: ServerLaunchRequest,
    pub session_id: Option<String>,
}

/// Validated specification for launching interactive `hameo` REPL mode.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplSpec {
    pub server: ServerLaunchSpec,
    pub session_id: Option<SessionId>,
}

impl ReplRequest {
    /// Validates session identifier and server launch options against `cwd`.
    ///
    /// # Errors
    /// Returns [`CliError`] when any option fails validation.
    pub fn resolve(&self, cwd: &Path) -> Result<ReplSpec, CliError> {
        let server = self.server.resolve(cwd)?;
        let session_id = parse_optional_session_id(self.session_id.as_deref())?;
        Ok(ReplSpec { server, session_id })
    }
}

/// Top-level parsed CLI command for `hameo`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliAction {
    PrintVersion,
    PrintHelp,
    Exec(ExecRequest),
    Repl(ReplRequest),
}

impl CliAction {
    /// Returns formatted CLI usage text for `--help`.
    #[must_use]
    pub const fn help_text() -> &'static str {
        "\
hameo — Hameo Reference CLI (stdio JSON-RPC v1 client)

USAGE:
    hameo [OPTIONS]
    hameo exec [OPTIONS] <PROMPT>

SUBCOMMANDS:
    exec                   Run a single headless turn (use `-` to read prompt from stdin)

OPTIONS:
        --server <PATH>            Path to `hameo-server` executable
    -c, --config <PATH>            Path to a .toml or .json server configuration file
        --provider <KIND>          openai_responses | openai_chat_completions | anthropic_messages
        --base-url <URL>           Provider endpoint base URL
        --model <MODEL>            Default model identifier
        --api-key-env <VAR>        Environment variable holding the provider API key
        --api-key-file <PATH>      File path holding the provider API key
        --workspace <DIR>          Workspace root directory
        --session-dir <DIR>        Session JSONL root directory
        --approval <MODE>          read_only | ask | auto_edit | full_auto
        --sandbox-mode <MODE>      read_only | workspace_write | restricted_network | unrestricted
        --os-sandbox <STATE>       disabled | enforced
        --log-level <LEVEL>        error | warn | info | debug | trace
        --log-file <PATH>          Write server stderr logs to <PATH>
    -v, --verbose                  Forward server stderr logs to CLI stderr
        --session <ID>             Resume an existing session ID
        --json                     Emit NDJSON session/event stream to stdout (`exec` only)
    -V, --version                  Print version information
    -h, --help                     Print help information
"
    }

    /// Parses process arguments into an explicit [`CliAction`] without echoing supplied values
    /// in errors and rejecting inline plaintext `--api-key`.
    ///
    /// # Errors
    /// Returns [`CliError::InvalidCliArgs`], [`CliError::InlineSecretForbidden`],
    /// [`CliError::AmbiguousSecretSource`], or [`CliError::InvalidConfig`].
    pub fn parse_from<I, S>(args: I) -> Result<Self, CliError>
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut iter = args.into_iter().map(Into::into).skip(1);
        let mut server = ServerLaunchRequest::default();
        let mut is_exec = false;
        let mut prompt: Option<String> = None;
        let mut session_id: Option<String> = None;
        let mut json = false;
        let mut after_double_dash = false;

        while let Some(raw_os) = iter.next() {
            let raw = raw_os.into_string().map_err(|_| {
                CliError::InvalidCliArgs("non-UTF-8 CLI argument (value not shown)".to_owned())
            })?;

            if after_double_dash {
                assign_positional(is_exec, &mut prompt, raw)?;
                continue;
            }

            if raw == "--" {
                after_double_dash = true;
                continue;
            }

            match raw.as_str() {
                "-V" | "--version" => return Ok(Self::PrintVersion),
                "-h" | "--help" => return Ok(Self::PrintHelp),
                "-v" | "--verbose" => {
                    server.verbose = true;
                    continue;
                }
                "--json" => {
                    json = true;
                    continue;
                }
                _ => {}
            }

            let (flag, inline_val) = match raw.split_once('=') {
                Some((k, v)) if k.starts_with("--") => (k, Some(v.to_owned())),
                _ => (raw.as_str(), None),
            };

            if flag == "--api-key" {
                return Err(CliError::InlineSecretForbidden {
                    field: "cli.--api-key".to_owned(),
                });
            }

            let mut take_value = |flag_name: &str| -> Result<String, CliError> {
                if let Some(val) = inline_val.clone() {
                    return Ok(val);
                }
                let missing =
                    || CliError::InvalidCliArgs(format!("flag `{flag_name}` requires a value"));
                let next = iter.next().ok_or_else(missing)?;
                let value = next.into_string().map_err(|_| {
                    CliError::InvalidCliArgs(format!(
                        "non-UTF-8 value for `{flag_name}` (value not shown)"
                    ))
                })?;
                if value.len() > 1 && value.starts_with('-') {
                    return Err(missing());
                }
                Ok(value)
            };

            match flag {
                "--server" => {
                    server.server_path = Some(PathBuf::from(take_value(flag)?));
                }
                "-c" | "--config" => {
                    server.config_path = Some(PathBuf::from(take_value(flag)?));
                }
                "--provider" => {
                    server.provider = Some(ServerProviderKind::from_str(&take_value(flag)?)?);
                }
                "--base-url" => {
                    server.base_url = Some(take_value(flag)?);
                }
                "--model" => {
                    server.model = Some(take_value(flag)?);
                }
                "--api-key-env" => {
                    server.api_key_env = Some(take_value(flag)?);
                }
                "--api-key-file" => {
                    server.api_key_file = Some(PathBuf::from(take_value(flag)?));
                }
                "--workspace" => {
                    server.workspace = Some(PathBuf::from(take_value(flag)?));
                }
                "--session-dir" => {
                    server.session_dir = Some(PathBuf::from(take_value(flag)?));
                }
                "--approval" | "--approval-mode" => {
                    server.approval_mode = Some(parse_approval_mode(&take_value(flag)?)?);
                }
                "--sandbox-mode" => {
                    server.sandbox_mode = Some(ServerSandboxMode::from_str(&take_value(flag)?)?);
                }
                "--os-sandbox" => {
                    server.os_sandbox = Some(ServerOsSandbox::from_str(&take_value(flag)?)?);
                }
                "--log-level" => {
                    server.log_level = Some(ServerLogLevel::from_str(&take_value(flag)?)?);
                }
                "--log-file" => {
                    server.log_file = Some(PathBuf::from(take_value(flag)?));
                }
                "--session" => {
                    session_id = Some(take_value(flag)?);
                }
                other if other.starts_with('-') && other != "-" => {
                    let name = other.split('=').next().unwrap_or(other);
                    return Err(CliError::InvalidCliArgs(format!(
                        "unknown CLI flag `{name}`"
                    )));
                }
                _ => {
                    if !is_exec && raw == "exec" {
                        is_exec = true;
                    } else {
                        assign_positional(is_exec, &mut prompt, raw)?;
                    }
                }
            }
        }

        if server.api_key_env.is_some() && server.api_key_file.is_some() {
            return Err(CliError::AmbiguousSecretSource {
                field: "cli.api_key".to_owned(),
            });
        }

        if !is_exec && json {
            return Err(CliError::InvalidCliArgs(
                "flag `--json` is only supported with `exec`".to_owned(),
            ));
        }

        if is_exec {
            Ok(Self::Exec(ExecRequest {
                server,
                prompt,
                session_id,
                json,
            }))
        } else {
            Ok(Self::Repl(ReplRequest { server, session_id }))
        }
    }
}

fn assign_positional(
    is_exec: bool,
    prompt: &mut Option<String>,
    value: String,
) -> Result<(), CliError> {
    if is_exec && prompt.is_none() {
        *prompt = Some(value);
        Ok(())
    } else {
        Err(CliError::InvalidCliArgs(
            "unexpected positional argument (value not shown)".to_owned(),
        ))
    }
}

fn validate_env_var_name(field: &str, raw: &str) -> Result<(), CliError> {
    let mut bytes = raw.bytes();
    let Some(first) = bytes.next() else {
        return Err(CliError::InvalidConfig {
            field: field.to_owned(),
            reason: "environment variable name must match [A-Za-z_][A-Za-z0-9_]* (value not shown)"
                .to_owned(),
        });
    };
    let valid_first = first.is_ascii_alphabetic() || first == b'_';
    let valid_rest = bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if !valid_first || !valid_rest {
        return Err(CliError::InvalidConfig {
            field: field.to_owned(),
            reason: "environment variable name must match [A-Za-z_][A-Za-z0-9_]* (value not shown)"
                .to_owned(),
        });
    }
    Ok(())
}

fn validate_non_empty_string(field: &str, raw: Option<&str>) -> Result<Option<String>, CliError> {
    match raw {
        Some(value) => {
            if value.trim().is_empty() {
                Err(CliError::InvalidConfig {
                    field: field.to_owned(),
                    reason: "value must not be empty".to_owned(),
                })
            } else {
                Ok(Some(value.to_owned()))
            }
        }
        None => Ok(None),
    }
}

fn resolve_optional_path(
    raw: Option<&Path>,
    field: &str,
    cwd: &Path,
) -> Result<Option<PathBuf>, CliError> {
    match raw {
        Some(path) => {
            if path.as_os_str().is_empty()
                || path.to_str().is_some_and(|text| text.trim().is_empty())
            {
                return Err(CliError::InvalidConfig {
                    field: field.to_owned(),
                    reason: "path must not be empty".to_owned(),
                });
            }
            if path.is_relative() {
                Ok(Some(cwd.join(path)))
            } else {
                Ok(Some(path.to_path_buf()))
            }
        }
        None => Ok(None),
    }
}

fn parse_optional_session_id(raw: Option<&str>) -> Result<Option<SessionId>, CliError> {
    match raw {
        Some(id) => SessionId::new(id)
            .map(Some)
            .map_err(|_| CliError::InvalidConfig {
                field: "session".to_owned(),
                reason: "session ID must not be empty (value not shown)".to_owned(),
            }),
        None => Ok(None),
    }
}

fn push_str_flag(args: &mut Vec<OsString>, flag: &str, value: &str) {
    args.push(OsString::from(flag));
    args.push(OsString::from(value));
}

fn push_os_flag(args: &mut Vec<OsString>, flag: &str, value: &Path) {
    args.push(OsString::from(flag));
    args.push(value.as_os_str().to_os_string());
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::Path;
    use std::path::PathBuf;

    use hameo_protocol::wire::v1::WireApprovalMode;

    use super::CliAction;
    use super::ExecPromptSource;
    use super::ServerLogLevel;
    use super::ServerOsSandbox;
    use super::ServerProviderKind;
    use super::ServerSandboxMode;
    use crate::error::CliError;
    use crate::error::CliExitCode;

    #[test]
    fn parses_version_help_and_repl_defaults() {
        assert_eq!(
            CliAction::parse_from(["hameo", "--version"]).expect("parse --version"),
            CliAction::PrintVersion
        );
        assert_eq!(
            CliAction::parse_from(["hameo", "-V"]).expect("parse -V"),
            CliAction::PrintVersion
        );
        assert_eq!(
            CliAction::parse_from(["hameo", "exec", "--help"]).expect("parse exec --help"),
            CliAction::PrintHelp
        );

        let action = CliAction::parse_from(["hameo"]).expect("parse bare repl");
        let CliAction::Repl(repl) = action else {
            panic!("expected Repl action");
        };
        assert_eq!(repl.session_id, None);
        let spec = repl.resolve(Path::new("/work")).expect("resolve repl");
        assert!(spec.server.to_server_args().is_empty());
        assert_eq!(spec.server.approval_mode, None);
    }

    #[test]
    fn parses_and_resolves_exec_with_forwarded_server_flags_and_double_dash() {
        let action = CliAction::parse_from([
            "hameo",
            "exec",
            "--server",
            "bin/hameo-server",
            "--config",
            "cfg/hameo.toml",
            "--provider",
            "anthropic",
            "--base-url",
            "http://127.0.0.1:9000",
            "--model",
            "claude-test",
            "--api-key-env",
            "HAMEO_TEST_KEY",
            "--workspace",
            "repo",
            "--session-dir",
            "sessions",
            "--approval",
            "auto_edit",
            "--sandbox-mode",
            "workspace-write",
            "--os-sandbox",
            "enforced",
            "--log-level",
            "trace",
            "--log-file",
            "logs/server.log",
            "--verbose",
            "--session",
            "sess-42",
            "--json",
            "--",
            "-leading-dash-prompt",
        ])
        .expect("parse exec");

        let CliAction::Exec(exec_req) = action else {
            panic!("expected Exec action");
        };
        let spec = exec_req
            .resolve(Path::new("/tmp/cwd"), true)
            .expect("resolve exec");

        assert!(spec.json);
        assert_eq!(
            spec.prompt,
            ExecPromptSource::Inline("-leading-dash-prompt".to_owned())
        );
        assert_eq!(
            spec.session_id.as_ref().map(|id| id.as_str()),
            Some("sess-42")
        );
        assert_eq!(
            spec.server.server_path,
            Some(PathBuf::from("/tmp/cwd/bin/hameo-server"))
        );
        assert_eq!(
            spec.server.config_path,
            Some(PathBuf::from("/tmp/cwd/cfg/hameo.toml"))
        );
        assert_eq!(
            spec.server.provider,
            Some(ServerProviderKind::AnthropicMessages)
        );
        assert_eq!(spec.server.approval_mode, Some(WireApprovalMode::AutoEdit));
        assert_eq!(
            spec.server.sandbox_mode,
            Some(ServerSandboxMode::WorkspaceWrite)
        );
        assert_eq!(spec.server.os_sandbox, Some(ServerOsSandbox::Enforced));
        assert_eq!(spec.server.log_level, Some(ServerLogLevel::Trace));
        assert_eq!(
            spec.server.log_file,
            Some(PathBuf::from("/tmp/cwd/logs/server.log"))
        );
        assert!(spec.server.verbose);

        let args: Vec<String> = spec
            .server
            .to_server_args()
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            vec![
                "--config",
                "/tmp/cwd/cfg/hameo.toml",
                "--provider",
                "anthropic_messages",
                "--base-url",
                "http://127.0.0.1:9000",
                "--model",
                "claude-test",
                "--api-key-env",
                "HAMEO_TEST_KEY",
                "--workspace",
                "/tmp/cwd/repo",
                "--session-dir",
                "/tmp/cwd/sessions",
                "--approval-mode",
                "auto_edit",
                "--sandbox-mode",
                "workspace_write",
                "--os-sandbox",
                "enforced",
                "--log-level",
                "trace",
            ]
        );
    }

    #[test]
    fn accepts_stdin_prompt_via_dash_or_piped_stdin_only_when_not_tty() {
        let CliAction::Exec(dash_req) =
            CliAction::parse_from(["hameo", "exec", "-"]).expect("parse exec -")
        else {
            panic!("expected Exec");
        };
        let dash_spec = dash_req.resolve(Path::new("/w"), true).expect("resolve -");
        assert_eq!(dash_spec.prompt, ExecPromptSource::Stdin);

        let CliAction::Exec(no_arg_req) =
            CliAction::parse_from(["hameo", "exec"]).expect("parse exec without prompt")
        else {
            panic!("expected Exec");
        };
        assert_eq!(
            no_arg_req
                .resolve(Path::new("/w"), false)
                .expect("non-tty defaults to stdin")
                .prompt,
            ExecPromptSource::Stdin
        );
        let tty_err = no_arg_req
            .resolve(Path::new("/w"), true)
            .expect_err("tty without prompt must fail");
        assert_eq!(tty_err.exit_code(), CliExitCode::UsageOrConfig);
    }

    #[test]
    fn rejects_plaintext_secrets_conflicting_sources_and_never_echoes_values() {
        let canary = "SECRET_CANARY_VALUE_987654";

        let api_key_err = CliAction::parse_from(["hameo", "--api-key", canary])
            .expect_err("--api-key must be rejected");
        assert!(matches!(
            api_key_err,
            CliError::InlineSecretForbidden { .. }
        ));
        assert_eq!(api_key_err.exit_code(), CliExitCode::UsageOrConfig);
        assert!(!api_key_err.to_string().contains(canary));

        let eq_api_key_err = CliAction::parse_from(["hameo", &format!("--api-key={canary}")])
            .expect_err("--api-key= must be rejected");
        assert!(matches!(
            eq_api_key_err,
            CliError::InlineSecretForbidden { .. }
        ));
        assert!(!eq_api_key_err.to_string().contains(canary));

        let unknown_eq_err = CliAction::parse_from(["hameo", &format!("--unknown-flag={canary}")])
            .expect_err("unknown flag rejected");
        assert_eq!(unknown_eq_err.exit_code(), CliExitCode::UsageOrConfig);
        assert!(!unknown_eq_err.to_string().contains(canary));

        let pos_err =
            CliAction::parse_from(["hameo", canary]).expect_err("unexpected positional rejected");
        assert_eq!(pos_err.exit_code(), CliExitCode::UsageOrConfig);
        assert!(!pos_err.to_string().contains(canary));

        let bad_approval = CliAction::parse_from(["hameo", "--approval", canary])
            .expect_err("bad approval rejected");
        assert_eq!(bad_approval.exit_code(), CliExitCode::UsageOrConfig);
        assert!(!bad_approval.to_string().contains(canary));

        let bad_provider = CliAction::parse_from(["hameo", "--provider", canary])
            .expect_err("bad provider rejected");
        assert_eq!(bad_provider.exit_code(), CliExitCode::UsageOrConfig);
        assert!(!bad_provider.to_string().contains(canary));

        let conflict_err = CliAction::parse_from([
            "hameo",
            "--api-key-env",
            "MY_VAR",
            "--api-key-file",
            "/tmp/key",
        ])
        .expect_err("ambiguous secret source rejected");
        assert!(matches!(
            conflict_err,
            CliError::AmbiguousSecretSource { .. }
        ));
        assert_eq!(conflict_err.exit_code(), CliExitCode::UsageOrConfig);

        let CliAction::Repl(bad_env_req) =
            CliAction::parse_from(["hameo", "--api-key-env", "1BAD=VAR"])
                .expect("defer env syntax check to resolve")
        else {
            panic!("expected Repl");
        };
        let env_err = bad_env_req
            .resolve(Path::new("/w"))
            .expect_err("invalid env var name rejected");
        assert_eq!(env_err.exit_code(), CliExitCode::UsageOrConfig);
        assert!(!env_err.to_string().contains("1BAD=VAR"));

        let json_outside_exec =
            CliAction::parse_from(["hameo", "--json"]).expect_err("--json requires exec");
        assert_eq!(json_outside_exec.exit_code(), CliExitCode::UsageOrConfig);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_non_utf8_argument_without_echoing_bytes() {
        use std::os::unix::ffi::OsStringExt as _;
        let bad = OsString::from_vec(vec![0xff, 0xfe]);
        let err =
            CliAction::parse_from([OsString::from("hameo"), bad]).expect_err("non-utf8 must fail");
        assert_eq!(err.exit_code(), CliExitCode::UsageOrConfig);
    }
}
