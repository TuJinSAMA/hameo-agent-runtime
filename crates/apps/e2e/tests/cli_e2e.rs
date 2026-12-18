//! Gate C live-binary end-to-end suite (`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test cli_e2e`).
//!
//! Exercises real `hameo` and `hameo-server` binaries against local loopback [`MockSseServer`]
//! endpoints and real pseudo-terminals (`PtySession`), covering C2, C3, and C4.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]

use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use std::time::Instant;

use hameo_e2e::binary::resolve_cli_binary;
use hameo_e2e::binary::resolve_server_binary;
use hameo_e2e::mock_provider::MockSseServer;
use hameo_e2e::mock_provider::ScriptedHttpResponse;
use hameo_e2e::mock_provider::openai_responses_chunked_slow_text_sse;
use hameo_e2e::mock_provider::openai_responses_text_sse;
use hameo_e2e::mock_provider::openai_responses_tool_call_sse;
use hameo_e2e::mock_provider::openai_responses_truncated_text_sse;
use hameo_e2e::pty::PtySession;
use hameo_e2e::pty::PtySpawnConfig;
#[cfg(unix)]
use hameo_e2e::pty::is_process_alive;
#[cfg(unix)]
use hameo_e2e::pty::send_sigint;
#[cfg(unix)]
use hameo_e2e::pty::send_sigkill;
#[cfg(unix)]
use hameo_e2e::pty::wait_until_process_gone;
use hameo_e2e::rpc_client::SpawnedServerClient;
use hameo_protocol::ApprovalDecision;
use hameo_protocol::ApprovalDecisionSource;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectState;
use hameo_protocol::SessionId;
use hameo_protocol::TurnState;
use hameo_protocol::wire::v1::ClientInfo;
use hameo_protocol::wire::v1::InitializeParams;
use hameo_protocol::wire::v1::InitializeResult;
use hameo_protocol::wire::v1::KnownSessionEventNotification;
use hameo_protocol::wire::v1::KnownSessionEventPayload;
use hameo_protocol::wire::v1::SessionCreateParams;
use hameo_protocol::wire::v1::SessionCreateResult;
use hameo_protocol::wire::v1::TurnStartParams;
use hameo_protocol::wire::v1::TurnStartResult;
use hameo_protocol::wire::v1::WireContentPart;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_protocol::wire::v1::WireSessionEventPayload;
use hameo_protocol::wire::v1::methods;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::UserInputSource;
use serde_json::Value;
use tokio::io::AsyncBufReadExt as _;
use tokio::io::AsyncReadExt as _;
use tokio::io::AsyncWriteExt as _;
use tokio::io::BufReader;
use tokio::process::Command;

const E2E_TIMEOUT: Duration = Duration::from_secs(15);
const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir = env::temp_dir().join(format!("hameo-cli-e2e-{label}-{}", SessionId::generate()));
        fs::create_dir_all(&dir).expect("create cli_e2e temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct McpScriptEntry {
    server_id: String,
    script_path: PathBuf,
    always_loaded_tools: Vec<String>,
}

#[derive(Default)]
struct ConfigOptions {
    max_steps_per_turn: Option<u32>,
    max_verification_attempts: Option<u32>,
}

struct CliFixture {
    _dir: TempDirGuard,
    root: PathBuf,
    ws: PathBuf,
    sessions: PathBuf,
    xdg_state: PathBuf,
}

impl CliFixture {
    fn new(label: &str, api_key: &str) -> Self {
        let dir = TempDirGuard::new(label);
        let root = dir.path().to_path_buf();
        let ws = root.join("ws");
        let sessions = root.join("sessions");
        let xdg_state = root.join("xdg_state");
        fs::create_dir_all(&ws).expect("create workspace");
        fs::create_dir_all(&sessions).expect("create sessions dir");
        fs::create_dir_all(&xdg_state).expect("create xdg_state dir");
        fs::write(root.join("api.key"), format!("{api_key}\n")).expect("write api.key");
        Self {
            _dir: dir,
            root,
            ws,
            sessions,
            xdg_state,
        }
    }

    fn write_config(
        &self,
        name: &str,
        base_url: &str,
        approval_mode: &str,
        log_level: &str,
        runtime: &ConfigOptions,
        mcp_servers: &[McpScriptEntry],
    ) -> PathBuf {
        let mut toml = format!(
            r#"
[provider]
kind = "openai_responses"
base_url = "{base_url}"
model = "mock-model"
api_key_file = "api.key"

[workspace]
root = "ws"
sandbox_mode = "workspace_write"
os_sandbox = "disabled"

[storage]
session_dir = "sessions"

[approval]
mode = "{approval_mode}"

[logging]
level = "{log_level}"
"#
        );

        if runtime.max_steps_per_turn.is_some() || runtime.max_verification_attempts.is_some() {
            toml.push_str("\n[runtime]\n");
            if let Some(steps) = runtime.max_steps_per_turn {
                toml.push_str(&format!("max_steps_per_turn = {steps}\n"));
            }
            if let Some(attempts) = runtime.max_verification_attempts {
                toml.push_str(&format!("max_verification_attempts = {attempts}\n"));
            }
        }

        for entry in mcp_servers {
            let script_arg = serde_json::to_string(&entry.script_path.to_string_lossy().as_ref())
                .expect("encode MCP script path");
            let tools_toml = serde_json::to_string(&entry.always_loaded_tools)
                .expect("encode always_loaded_tools");
            toml.push_str(&format!(
                r#"
[[mcp_servers]]
server_id = "{server_id}"
command = "sh"
args = [{script_arg}]
always_loaded_tools = {tools_toml}
"#,
                server_id = entry.server_id
            ));
        }

        let cfg_path = self.root.join(name);
        fs::write(&cfg_path, toml).expect("write config.toml");
        cfg_path
    }

    fn write_server_wrapper(
        &self,
        dir: &Path,
        filename: &str,
        pid_file: Option<&Path>,
        marker_file: Option<&Path>,
        marker_tag: Option<&str>,
    ) -> PathBuf {
        fs::create_dir_all(dir).expect("create wrapper dir");
        let real_server = resolve_server_binary().expect("resolve hameo-server binary");
        let wrapper_path = dir.join(filename);
        let mut script = String::from("#!/bin/sh\nset -eu\n");
        if let Some(pid_path) = pid_file {
            let tmp_path = pid_path.with_extension("pid.tmp");
            script.push_str(&format!(
                "printf '%s\\n' \"$$\" > {}\nmv {} {}\n",
                shell_quote(tmp_path.to_string_lossy().as_ref()),
                shell_quote(tmp_path.to_string_lossy().as_ref()),
                shell_quote(pid_path.to_string_lossy().as_ref()),
            ));
        }
        if let (Some(marker_path), Some(tag)) = (marker_file, marker_tag) {
            script.push_str(&format!(
                "printf '%s\\n' {} >> {}\n",
                shell_quote(tag),
                shell_quote(marker_path.to_string_lossy().as_ref()),
            ));
        }
        script.push_str(&format!(
            "exec {} \"$@\"\n",
            shell_quote(real_server.to_string_lossy().as_ref())
        ));
        fs::write(&wrapper_path, script).expect("write server wrapper script");
        make_executable(&wrapper_path);
        wrapper_path
    }

    fn write_raw_script(&self, dir: &Path, filename: &str, body: &str) -> PathBuf {
        fs::create_dir_all(dir).expect("create raw script dir");
        let script_path = dir.join(filename);
        fs::write(&script_path, body).expect("write script");
        make_executable(&script_path);
        script_path
    }

    fn session_jsonl_path(&self, session_id: &SessionId) -> PathBuf {
        self.sessions
            .join(session_id.as_str())
            .join("session.v1.jsonl")
    }

    fn single_session_id(&self) -> SessionId {
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.sessions).expect("read sessions dir") {
            let entry = entry.expect("dir entry");
            if entry.file_type().expect("file type").is_dir() {
                let raw = entry.file_name().to_string_lossy().into_owned();
                ids.push(SessionId::new(raw).expect("valid SessionId dir"));
            }
        }
        assert_eq!(ids.len(), 1, "expected exactly 1 session dir, got {ids:?}");
        ids.remove(0)
    }

    fn read_jsonl_envelopes(&self, session_id: &SessionId) -> Vec<SessionEventEnvelope> {
        let path = self.session_jsonl_path(session_id);
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        let mut lines = raw.lines().filter(|l| !l.trim().is_empty());
        let header_line = lines.next().expect("session.v1.jsonl header line");
        let header: Value = serde_json::from_str(header_line).expect("parse header");
        assert_eq!(header["format"], "hameo-session-jsonl");
        assert_eq!(header["version"], 1);
        assert_eq!(header["session_id"], session_id.as_str());
        lines
            .map(|line| {
                serde_json::from_str::<SessionEventEnvelope>(line)
                    .expect("parse SessionEventEnvelope")
            })
            .collect()
    }
}

fn shell_quote(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn make_executable(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("chmod 0755");
    }
    #[cfg(not(unix))]
    let _ = path;
}

fn cli_command(binary: &Path, fixture: &CliFixture) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_remove("HAMEO_SERVER")
        .env_remove("HAMEO_CONFIG")
        .env("XDG_STATE_HOME", &fixture.xdg_state)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn pty_cli_config(binary: &Path, fixture: &CliFixture) -> PtySpawnConfig {
    PtySpawnConfig::new(binary)
        .env_remove("HAMEO_SERVER")
        .env_remove("HAMEO_CONFIG")
        .env("XDG_STATE_HOME", &fixture.xdg_state)
}

async fn wait_for_file(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if path.is_file() {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for file {}",
            path.display()
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_for_pid_file(path: &Path, timeout: Duration) -> u32 {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse::<u32>()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for valid pid file {}",
            path.display()
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn wait_for_requests(mock: &MockSseServer, expected: usize, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        if mock.recorded_requests().len() >= expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {expected} recorded mock HTTP request(s)"
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn extract_between(haystack: &str, prefix: &str, suffix: &str) -> String {
    let start = haystack
        .find(prefix)
        .unwrap_or_else(|| panic!("missing `{prefix}` in:\n{haystack}"))
        + prefix.len();
    let rest = &haystack[start..];
    let end = rest
        .find(suffix)
        .unwrap_or_else(|| panic!("missing `{suffix}` after `{prefix}` in:\n{haystack}"));
    rest[..end].to_owned()
}

fn setup_mcp_crash_script(fixture: &CliFixture) -> (PathBuf, PathBuf, Vec<McpScriptEntry>) {
    let ext_log = fixture.root.join("external_calls.log");
    let dispatched_marker = fixture.root.join("dispatched.marker");
    let mcp_script_path = fixture.root.join("mock_mcp.sh");
    let script = format!(
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":"2025-03-26","serverInfo":{{"name":"ext-mcp","version":"0.1"}}}}}}\n'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":2,"result":{{"tools":[{{"name":"slow_external_op","description":"Non-idempotent external call","inputSchema":{{"type":"object","properties":{{"op":{{"type":"string"}}}},"required":["op"]}}}}]}}}}\n'
      ;;
    *'"method":"tools/call"'*)
      printf 'invoked\n' >> {}
      : > {}
      while IFS= read -r _block; do :; done
      ;;
  esac
done
"#,
        shell_quote(ext_log.to_string_lossy().as_ref()),
        shell_quote(dispatched_marker.to_string_lossy().as_ref())
    );
    fs::write(&mcp_script_path, script).expect("write mock_mcp.sh");
    make_executable(&mcp_script_path);
    let entries = vec![McpScriptEntry {
        server_id: "ext".to_owned(),
        script_path: mcp_script_path,
        always_loaded_tools: vec!["slow_external_op".to_owned()],
    }];
    (ext_log, dispatched_marker, entries)
}

async fn create_stranded_mcp_session(
    fixture: &CliFixture,
    mcp_entries: &[McpScriptEntry],
    dispatched_marker: &Path,
) -> SessionId {
    let mock1 = MockSseServer::start(vec![ScriptedHttpResponse::sse(
        openai_responses_tool_call_sse(
            "resp_crash_1",
            "call_ext_1",
            "mcp_ext__slow_external_op",
            r#"{"op":"deploy"}"#,
        ),
    )])
    .await
    .expect("start mock1");
    let cfg1 = fixture.write_config(
        "config_crash_1.toml",
        &format!("{}/v1", mock1.base_url()),
        "full_auto",
        "info",
        &ConfigOptions::default(),
        mcp_entries,
    );

    let server_bin = resolve_server_binary().expect("resolve hameo-server");
    let cfg1_str = cfg1.to_str().expect("utf8 config path");
    let mut server1 = SpawnedServerClient::spawn(&server_bin, &["--config", cfg1_str], &[])
        .expect("spawn server1");
    let _init: InitializeResult = server1
        .client
        .call_typed(
            methods::RUNTIME_INITIALIZE,
            &InitializeParams {
                client: ClientInfo {
                    name: "cli-e2e-setup".to_owned(),
                    version: "0.1.0".to_owned(),
                },
                protocol_version: "1.0".to_owned(),
                capabilities: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("initialize server1");

    let created: SessionCreateResult = server1
        .client
        .call_typed(
            methods::SESSION_CREATE,
            &SessionCreateParams::default(),
            RPC_TIMEOUT,
        )
        .await
        .expect("session/create");
    let session_id = created.session_id;
    let _ = server1
        .client
        .next_session_event(RPC_TIMEOUT)
        .await
        .expect("session_created");

    let _: TurnStartResult = server1
        .client
        .call_typed(
            methods::TURN_START,
            &TurnStartParams {
                session_id: session_id.clone(),
                turn_id: None,
                input: vec![WireContentPart::Text {
                    text: "Run external op".to_owned(),
                }],
                approval_mode: None,
                model_override: None,
            },
            RPC_TIMEOUT,
        )
        .await
        .expect("turn/start");

    let mut saw_dispatched = false;
    while !saw_dispatched {
        let notif = server1
            .client
            .next_session_event(RPC_TIMEOUT)
            .await
            .expect("session/event before dispatched");
        if let WireSessionEventNotification::Known(inner) = notif
            && let KnownSessionEventNotification::Persisted { event, .. } = *inner
            && let WireSessionEventPayload::Known(payload) = event.payload
            && matches!(
                *payload,
                KnownSessionEventPayload::EffectTransitioned {
                    state: EffectState::Dispatched,
                    ..
                }
            )
        {
            saw_dispatched = true;
        }
    }

    wait_for_file(dispatched_marker, E2E_TIMEOUT).await;
    server1.kill().await.expect("SIGKILL server1");
    mock1.shutdown();
    session_id
}

#[tokio::test]
async fn c2_version_flags_and_four_tier_server_discovery() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let server_bin = resolve_server_binary().expect("resolve hameo-server");

    let cli_ver = Command::new(&cli_bin)
        .arg("--version")
        .output()
        .await
        .expect("run hameo --version");
    assert_eq!(cli_ver.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&cli_ver.stdout).trim(),
        format!("hameo {}", env!("CARGO_PKG_VERSION"))
    );

    let srv_ver = Command::new(&server_bin)
        .arg("--version")
        .output()
        .await
        .expect("run hameo-server --version");
    assert_eq!(srv_ver.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&srv_ver.stdout).trim(),
        format!("hameo-server {}", env!("CARGO_PKG_VERSION"))
    );

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_t1", "TIER1_OK")),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_t2", "TIER2_OK")),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_t3", "TIER3_OK")),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_t4", "TIER4_OK")),
    ])
    .await
    .expect("start mock");

    let fixture = CliFixture::new("c2-discovery", "sk-c2-discovery");
    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "read_only",
        "info",
        &ConfigOptions::default(),
        &[],
    );

    let flag_dir = fixture.root.join("tier1_flag");
    let env_dir = fixture.root.join("tier2_env");
    let isolated_dir = fixture.root.join("tier3_sibling");
    let path_dir = fixture.root.join("tier4_path");
    fs::create_dir_all(&isolated_dir).expect("create isolated dir");

    let isolated_hameo = isolated_dir.join(format!("hameo{}", env::consts::EXE_SUFFIX));
    fs::copy(&cli_bin, &isolated_hameo).expect("copy hameo binary");
    make_executable(&isolated_hameo);

    let tier_log = fixture.root.join("tiers.log");
    let pid_file = fixture.root.join("server.pid");

    let server_name = format!("hameo-server{}", env::consts::EXE_SUFFIX);
    let tier1_bin = fixture.write_server_wrapper(
        &flag_dir,
        "custom-server",
        Some(&pid_file),
        Some(&tier_log),
        Some("tier1"),
    );
    let tier2_bin = fixture.write_server_wrapper(
        &env_dir,
        "env-server",
        Some(&pid_file),
        Some(&tier_log),
        Some("tier2"),
    );
    let tier3_bin = fixture.write_server_wrapper(
        &isolated_dir,
        &server_name,
        Some(&pid_file),
        Some(&tier_log),
        Some("tier3"),
    );
    let tier4_bin = fixture.write_server_wrapper(
        &path_dir,
        &server_name,
        Some(&pid_file),
        Some(&tier_log),
        Some("tier4"),
    );

    let path_with_tier4 = format!("{}:/usr/bin:/bin", path_dir.display());
    let nonexistent = fixture.root.join("does-not-exist-server");

    // Tier 1: --server wins over HAMEO_SERVER, sibling, and PATH.
    let _ = fs::remove_file(&pid_file);
    let out1 = cli_command(&isolated_hameo, &fixture)
        .env("HAMEO_SERVER", &tier2_bin)
        .env("PATH", &path_with_tier4)
        .arg("exec")
        .arg("--server")
        .arg(&tier1_bin)
        .arg("--config")
        .arg(&cfg)
        .arg("tier1")
        .output()
        .await
        .expect("run tier1");
    assert_eq!(out1.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out1.stdout), "TIER1_OK\n");
    assert_eq!(fs::read_to_string(&tier_log).expect("tier log"), "tier1\n");
    #[cfg(unix)]
    {
        let pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;
        wait_until_process_gone(pid, Duration::from_secs(3))
            .await
            .expect("tier1 server exited cleanly");
    }

    // Invalid explicit --server fails immediately with exit 6 without falling back.
    let err_flag = cli_command(&isolated_hameo, &fixture)
        .env("HAMEO_SERVER", &tier2_bin)
        .env("PATH", &path_with_tier4)
        .arg("exec")
        .arg("--server")
        .arg(&nonexistent)
        .arg("--config")
        .arg(&cfg)
        .arg("should_not_fallback")
        .output()
        .await
        .expect("run missing --server");
    assert_eq!(err_flag.status.code(), Some(6));
    assert_eq!(fs::read_to_string(&tier_log).expect("tier log"), "tier1\n");

    // Tier 2: HAMEO_SERVER wins over sibling and PATH.
    let _ = fs::remove_file(&pid_file);
    let out2 = cli_command(&isolated_hameo, &fixture)
        .env("HAMEO_SERVER", &tier2_bin)
        .env("PATH", &path_with_tier4)
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("tier2")
        .output()
        .await
        .expect("run tier2");
    assert_eq!(out2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out2.stdout), "TIER2_OK\n");
    assert_eq!(
        fs::read_to_string(&tier_log).expect("tier log"),
        "tier1\ntier2\n"
    );
    #[cfg(unix)]
    {
        let pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;
        wait_until_process_gone(pid, Duration::from_secs(3))
            .await
            .expect("tier2 server exited cleanly");
    }

    // Invalid explicit HAMEO_SERVER fails immediately with exit 6 without falling back.
    let err_env = cli_command(&isolated_hameo, &fixture)
        .env("HAMEO_SERVER", &nonexistent)
        .env("PATH", &path_with_tier4)
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("should_not_fallback")
        .output()
        .await
        .expect("run missing HAMEO_SERVER");
    assert_eq!(err_env.status.code(), Some(6));
    assert_eq!(
        fs::read_to_string(&tier_log).expect("tier log"),
        "tier1\ntier2\n"
    );

    // Tier 3: Sibling directory wins over PATH when HAMEO_SERVER is unset.
    let _ = fs::remove_file(&pid_file);
    let out3 = cli_command(&isolated_hameo, &fixture)
        .env("PATH", &path_with_tier4)
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("tier3")
        .output()
        .await
        .expect("run tier3");
    assert_eq!(out3.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out3.stdout), "TIER3_OK\n");
    assert_eq!(
        fs::read_to_string(&tier_log).expect("tier log"),
        "tier1\ntier2\ntier3\n"
    );
    #[cfg(unix)]
    {
        let pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;
        wait_until_process_gone(pid, Duration::from_secs(3))
            .await
            .expect("tier3 server exited cleanly");
    }

    // Tier 4: Removing sibling server causes PATH lookup to win.
    fs::remove_file(&tier3_bin).expect("remove tier3 sibling binary");
    let _ = fs::remove_file(&pid_file);
    let out4 = cli_command(&isolated_hameo, &fixture)
        .env("PATH", &path_with_tier4)
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("tier4")
        .output()
        .await
        .expect("run tier4");
    assert_eq!(out4.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out4.stdout), "TIER4_OK\n");
    assert_eq!(
        fs::read_to_string(&tier_log).expect("tier log"),
        "tier1\ntier2\ntier3\ntier4\n"
    );
    #[cfg(unix)]
    {
        let pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;
        wait_until_process_gone(pid, Duration::from_secs(3))
            .await
            .expect("tier4 server exited cleanly");
    }

    // None found -> exit 6.
    fs::remove_file(&tier4_bin).expect("remove tier4 PATH binary");
    let err_none = cli_command(&isolated_hameo, &fixture)
        .env("PATH", "")
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("no_server")
        .output()
        .await
        .expect("run without any server");
    assert_eq!(err_none.status.code(), Some(6));
}

#[tokio::test]
async fn c2_server_stderr_log_routing_verbose_and_zero_orphan_on_normal_and_sigint() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = CliFixture::new("c2-logs-sigint", "sk-c2-canary");
    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_def", "C2_DEFAULT_LOG_OK")),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_verb", "C2_VERBOSE_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "read_only",
        "trace",
        &ConfigOptions::default(),
        &[],
    );
    let wrapper_dir = fixture.root.join("wrappers");

    // 1. Default log routing: server stderr goes to $XDG_STATE_HOME/hameo/logs/hameo-server-<pid>.log,
    // never to CLI stdout or non-verbose CLI stderr.
    let pid1_file = fixture.root.join("server1.pid");
    let wrapper1 =
        fixture.write_server_wrapper(&wrapper_dir, "srv1.sh", Some(&pid1_file), None, None);
    let out1 = cli_command(&cli_bin, &fixture)
        .arg("exec")
        .arg("--server")
        .arg(&wrapper1)
        .arg("--config")
        .arg(&cfg)
        .arg("--log-level")
        .arg("trace")
        .arg("default log test")
        .output()
        .await
        .expect("run default log test");
    assert_eq!(out1.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out1.stdout), "C2_DEFAULT_LOG_OK\n");
    let cli_err1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        !cli_err1.contains("hameo-server initialized configuration"),
        "non-verbose CLI stderr unexpectedly contained server logs: {cli_err1}"
    );
    let pid1 = wait_for_pid_file(&pid1_file, E2E_TIMEOUT).await;
    #[cfg(unix)]
    wait_until_process_gone(pid1, Duration::from_secs(3))
        .await
        .expect("normal exec server process exited cleanly");
    let default_log = fixture
        .xdg_state
        .join("hameo")
        .join("logs")
        .join(format!("hameo-server-{pid1}.log"));
    let log_text = fs::read_to_string(&default_log)
        .unwrap_or_else(|err| panic!("read default log {}: {err}", default_log.display()));
    assert!(
        log_text.contains("hameo-server initialized configuration")
            && log_text.contains("hameo-server trace logging active on stderr"),
        "expected trace diagnostics in default log file, got: {log_text}"
    );
    assert!(!log_text.contains("sk-c2-canary"));

    // 2. Explicit --log-file + --verbose tees server stderr to both CLI stderr and log file, never stdout.
    let pid2_file = fixture.root.join("server2.pid");
    let custom_log = fixture.root.join("custom").join("server.log");
    let wrapper2 =
        fixture.write_server_wrapper(&wrapper_dir, "srv2.sh", Some(&pid2_file), None, None);
    let out2 = cli_command(&cli_bin, &fixture)
        .arg("exec")
        .arg("--server")
        .arg(&wrapper2)
        .arg("--config")
        .arg(&cfg)
        .arg("--log-level")
        .arg("trace")
        .arg("--log-file")
        .arg(&custom_log)
        .arg("--verbose")
        .arg("verbose log test")
        .output()
        .await
        .expect("run verbose log test");
    assert_eq!(out2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out2.stdout), "C2_VERBOSE_OK\n");
    let cli_err2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        cli_err2.contains("hameo-server initialized configuration"),
        "verbose CLI stderr missing server logs: {cli_err2}"
    );
    let custom_text = fs::read_to_string(&custom_log).expect("read custom log file");
    assert!(custom_text.contains("hameo-server initialized configuration"));
    let pid2 = wait_for_pid_file(&pid2_file, E2E_TIMEOUT).await;
    #[cfg(unix)]
    wait_until_process_gone(pid2, Duration::from_secs(3))
        .await
        .expect("verbose exec server process exited cleanly");

    // 3. SIGINT mid-turn returns exit code 130, persists Interrupted, and leaves zero orphan server.
    #[cfg(unix)]
    {
        let mock_int = MockSseServer::start(vec![ScriptedHttpResponse::sse(
            openai_responses_chunked_slow_text_sse(
                "r_sigint",
                "C2_PARTIAL",
                "NEVER_ARRIVES",
                Duration::from_secs(30),
            ),
        )])
        .await
        .expect("start slow mock");
        let cfg_int = fixture.write_config(
            "config_int.toml",
            &format!("{}/v1", mock_int.base_url()),
            "read_only",
            "info",
            &ConfigOptions::default(),
            &[],
        );
        let pid3_file = fixture.root.join("server3.pid");
        let wrapper3 =
            fixture.write_server_wrapper(&wrapper_dir, "srv3.sh", Some(&pid3_file), None, None);

        let mut child = cli_command(&cli_bin, &fixture)
            .arg("exec")
            .arg("--server")
            .arg(&wrapper3)
            .arg("--config")
            .arg(&cfg_int)
            .arg("--json")
            .arg("interrupt me mid-turn")
            .spawn()
            .expect("spawn hameo exec for sigint");
        let cli_pid = child.id().expect("cli pid");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let stderr_drain = tokio::spawn(async move {
            let mut buf = String::new();
            let mut reader = stderr;
            let _ = reader.read_to_string(&mut buf).await;
            buf
        });

        let mut stdout_lines = BufReader::new(stdout).lines();
        let mut session_id: Option<SessionId> = None;
        let stream_deadline = Instant::now() + E2E_TIMEOUT;
        while Instant::now() < stream_deadline {
            let remaining = stream_deadline.saturating_duration_since(Instant::now());
            let line = tokio::time::timeout(remaining, stdout_lines.next_line())
                .await
                .expect("timed out waiting for StreamDelta before SIGINT")
                .expect("read stdout line")
                .expect("unexpected EOF before StreamDelta");
            let notif: WireSessionEventNotification =
                serde_json::from_str(&line).expect("parse NDJSON event");
            if let WireSessionEventNotification::Known(inner) = notif
                && let KnownSessionEventNotification::StreamDelta {
                    session_id: sid, ..
                } = *inner
            {
                session_id = Some(sid);
                break;
            }
        }
        let session_id = session_id.expect("observed StreamDelta");
        let stdout_drain = tokio::spawn(async move {
            let mut lines = Vec::new();
            while let Ok(Some(line)) = stdout_lines.next_line().await {
                lines.push(line);
            }
            lines
        });

        let server_pid = wait_for_pid_file(&pid3_file, E2E_TIMEOUT).await;
        send_sigint(cli_pid).expect("send SIGINT to hameo");

        let status = tokio::time::timeout(E2E_TIMEOUT, child.wait())
            .await
            .expect("hameo exec exited after SIGINT")
            .expect("wait child");
        let _ = stdout_drain.await;
        let _ = stderr_drain.await;

        assert_eq!(
            status.code(),
            Some(130),
            "expected SIGINT exit code 130, got {status:?}"
        );
        wait_until_process_gone(server_pid, Duration::from_secs(3))
            .await
            .expect("server process must exit with zero orphans after SIGINT");

        let envelopes = fixture.read_jsonl_envelopes(&session_id);
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::TurnEnded {
                final_state: TurnState::Interrupted,
                ..
            }
        )));
    }
}

#[tokio::test]
async fn c3_exec_text_json_stdin_prompt_session_resume_and_headless_approval_deny() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = CliFixture::new("c3-exec-modes", "sk-c3-modes");
    fs::write(fixture.ws.join("hello.txt"), "HELLO_C3_WORLD\n").expect("write hello.txt");

    let mock = MockSseServer::start(vec![
        // 1. Text mode multi-step: read_file -> final text
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_text_1",
            "c_read_1",
            "read_file",
            r#"{"path":"hello.txt"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_text_2", "C3_FINAL_TEXT_ONLY")),
        // 2. Stdin prompt mode
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_stdin", "C3_STDIN_OK")),
        // 3. --json NDJSON mode
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_json", "C3_JSON_TURN1_DONE")),
        // 4. --session cross-process resume
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_resume", "C3_RESUMED_OK")),
        // 5. --approval ask headless non-TTY fail-closed deny
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_ask_1",
            "c_write_1",
            "write_file",
            r#"{"path":"blocked.txt","content":"nope"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_ask_2", "DENIED_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "read_only",
        "info",
        &ConfigOptions::default(),
        &[],
    );

    // 1. Text mode: stdout strictly final answer, progress & usage go to stderr.
    let out_text = cli_command(&cli_bin, &fixture)
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("Read hello.txt")
        .output()
        .await
        .expect("run exec text");
    assert_eq!(out_text.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out_text.stdout),
        "C3_FINAL_TEXT_ONLY\n"
    );
    let err_text = String::from_utf8_lossy(&out_text.stderr);
    assert!(err_text.contains("[tool] read_file"), "stderr={err_text}");
    assert!(err_text.contains("[usage]"), "stderr={err_text}");

    // 2. Piped stdin prompt (`hameo exec -`).
    let mut stdin_child = cli_command(&cli_bin, &fixture)
        .stdin(Stdio::piped())
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("-")
        .spawn()
        .expect("spawn exec -");
    {
        let mut stdin = stdin_child.stdin.take().expect("piped stdin");
        stdin
            .write_all(b"PIPED_PROMPT_MARKER_99")
            .await
            .expect("write piped prompt");
        stdin.shutdown().await.expect("close stdin");
    }
    let out_stdin = stdin_child
        .wait_with_output()
        .await
        .expect("wait exec stdin");
    assert_eq!(out_stdin.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out_stdin.stdout), "C3_STDIN_OK\n");
    let reqs = mock.recorded_requests();
    assert!(
        reqs[2]
            .body_json()
            .expect("json body")
            .to_string()
            .contains("PIPED_PROMPT_MARKER_99")
    );

    // 3. --json NDJSON mode.
    let out_json = cli_command(&cli_bin, &fixture)
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("--json")
        .arg("JSON_TURN1_PROMPT")
        .output()
        .await
        .expect("run exec --json");
    assert_eq!(out_json.status.code(), Some(0));
    let stdout_json = String::from_utf8_lossy(&out_json.stdout);
    let mut saw_delta = false;
    let mut json_session_id: Option<SessionId> = None;
    let mut saw_ended = false;
    for line in stdout_json.lines().filter(|l| !l.trim().is_empty()) {
        let notif: WireSessionEventNotification = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("invalid NDJSON line `{line}`: {err}"));
        if let WireSessionEventNotification::Known(inner) = notif {
            match *inner {
                KnownSessionEventNotification::StreamDelta { .. } => saw_delta = true,
                KnownSessionEventNotification::Persisted { session_id, event } => {
                    json_session_id = Some(session_id);
                    if let WireSessionEventPayload::Known(payload) = event.payload
                        && matches!(
                            *payload,
                            KnownSessionEventPayload::TurnEnded {
                                final_state: TurnState::VerifiedComplete,
                                ..
                            }
                        )
                    {
                        saw_ended = true;
                    }
                }
                _ => {}
            }
        }
    }
    assert!(saw_delta && saw_ended, "NDJSON missing expected events");
    let session_id = json_session_id.expect("session_id in NDJSON");

    // 4. --session <id> cross-process resume carries Turn 1 history.
    let out_resume = cli_command(&cli_bin, &fixture)
        .arg("exec")
        .arg("--config")
        .arg(&cfg)
        .arg("--session")
        .arg(session_id.as_str())
        .arg("JSON_TURN2_PROMPT")
        .output()
        .await
        .expect("run exec --session");
    assert_eq!(out_resume.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out_resume.stdout),
        "C3_RESUMED_OK\n"
    );
    let resume_body = mock.recorded_requests()[4]
        .body_json()
        .expect("resume request JSON")
        .to_string();
    assert!(resume_body.contains("JSON_TURN1_PROMPT"));
    assert!(resume_body.contains("C3_JSON_TURN1_DONE"));
    assert!(resume_body.contains("JSON_TURN2_PROMPT"));

    // 5. --approval ask without TTY fail-closes write_file and logs ApprovalDecided(Deny).
    let ask_fixture = CliFixture::new("c3-headless-ask", "sk-c3-ask");
    let cfg_ask = ask_fixture.write_config(
        "config_ask.toml",
        &format!("{}/v1", mock.base_url()),
        "ask",
        "info",
        &ConfigOptions::default(),
        &[],
    );
    let out_ask = cli_command(&cli_bin, &ask_fixture)
        .arg("exec")
        .arg("--config")
        .arg(&cfg_ask)
        .arg("--approval")
        .arg("ask")
        .arg("Try writing blocked.txt")
        .output()
        .await
        .expect("run exec --approval ask");
    assert_eq!(out_ask.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out_ask.stdout), "DENIED_OK\n");
    assert!(!ask_fixture.ws.join("blocked.txt").exists());
    let ask_err = String::from_utf8_lossy(&out_ask.stderr);
    assert!(
        ask_err.contains("[approval] auto-denied") && ask_err.contains("write_file"),
        "expected auto-denied notice on stderr, got: {ask_err}"
    );
    let ask_sid = ask_fixture.single_session_id();
    let ask_envelopes = ask_fixture.read_jsonl_envelopes(&ask_sid);
    assert!(ask_envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalRequested { tool_name, .. } if tool_name == "write_file"
    )));
    assert!(ask_envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            tool_name,
            decision: ApprovalDecision::Deny { .. },
            ..
        } if tool_name == "write_file"
    )));
}

#[tokio::test]
async fn c3_exec_all_eight_exit_codes_end_to_end() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = CliFixture::new("c3-exit-codes", "sk-c3-exit-codes");
    fs::write(fixture.ws.join("hello.txt"), "hi\n").expect("write hello.txt");

    // Exit code 0: VerifiedComplete
    let mock0 = MockSseServer::start(vec![ScriptedHttpResponse::sse(openai_responses_text_sse(
        "r0", "EXIT0_OK",
    ))])
    .await
    .expect("start mock0");
    let cfg0 = fixture.write_config(
        "cfg0.toml",
        &format!("{}/v1", mock0.base_url()),
        "read_only",
        "info",
        &ConfigOptions::default(),
        &[],
    );
    let out0 = cli_command(&cli_bin, &fixture)
        .args(["exec", "--config"])
        .arg(&cfg0)
        .arg("ok")
        .output()
        .await
        .expect("run exit 0");
    assert_eq!(out0.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out0.stdout), "EXIT0_OK\n");

    // Exit code 1: Failed (HTTP 401 provider auth error)
    let mock1 = MockSseServer::start(vec![ScriptedHttpResponse::http_error(
        401,
        r#"{"error":{"message":"bad auth"}}"#,
        None,
    )])
    .await
    .expect("start mock1");
    let cfg1 = fixture.write_config(
        "cfg1.toml",
        &format!("{}/v1", mock1.base_url()),
        "read_only",
        "info",
        &ConfigOptions::default(),
        &[],
    );
    let out1 = cli_command(&cli_bin, &fixture)
        .args(["exec", "--config"])
        .arg(&cfg1)
        .arg("fail")
        .output()
        .await
        .expect("run exit 1");
    assert_eq!(out1.status.code(), Some(1));

    // Exit code 2a: CLI usage / forbidden --api-key (zero echo)
    let canary_secret = "sk-canary-secret-xyz";
    let out2a = cli_command(&cli_bin, &fixture)
        .args(["exec", "--api-key", canary_secret, "hi"])
        .output()
        .await
        .expect("run exit 2 cli");
    assert_eq!(out2a.status.code(), Some(2));
    assert!(!String::from_utf8_lossy(&out2a.stderr).contains(canary_secret));

    // Exit code 2b: invalid server config TOML (server exits 2 -> CLI exits 2, not 6)
    let bad_cfg = fixture.root.join("bad_config.toml");
    fs::write(&bad_cfg, "bogus_unknown_key = true\n").expect("write bad config");
    let out2b = cli_command(&cli_bin, &fixture)
        .args(["exec", "--config"])
        .arg(&bad_cfg)
        .arg("hi")
        .output()
        .await
        .expect("run exit 2 server config");
    assert_eq!(out2b.status.code(), Some(2));

    // Exit code 3: VerificationFailed (truncated response with max_verification_attempts = 1)
    let mock3 = MockSseServer::start(vec![ScriptedHttpResponse::sse(
        openai_responses_truncated_text_sse("r3", "truncated draft"),
    )])
    .await
    .expect("start mock3");
    let cfg3 = fixture.write_config(
        "cfg3.toml",
        &format!("{}/v1", mock3.base_url()),
        "read_only",
        "info",
        &ConfigOptions {
            max_steps_per_turn: None,
            max_verification_attempts: Some(1),
        },
        &[],
    );
    let out3 = cli_command(&cli_bin, &fixture)
        .args(["exec", "--config"])
        .arg(&cfg3)
        .arg("verify fail")
        .output()
        .await
        .expect("run exit 3");
    assert_eq!(out3.status.code(), Some(3));

    // Exit code 4: AwaitingReconcile (SIGKILL crash on Dispatched NonIdempotentExternal MCP effect)
    let mcp_fixture = CliFixture::new("c3-exit4-mcp", "sk-c3-exit4");
    let (ext_log, dispatched_marker, mcp_entries) = setup_mcp_crash_script(&mcp_fixture);
    let crashed_sid =
        create_stranded_mcp_session(&mcp_fixture, &mcp_entries, &dispatched_marker).await;
    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read external_calls.log")
            .lines()
            .count(),
        1
    );
    let mock4 = MockSseServer::start(vec![ScriptedHttpResponse::sse(openai_responses_text_sse(
        "r4",
        "SHOULD_NOT_RUN",
    ))])
    .await
    .expect("start mock4");
    let cfg4 = mcp_fixture.write_config(
        "cfg4.toml",
        &format!("{}/v1", mock4.base_url()),
        "full_auto",
        "info",
        &ConfigOptions::default(),
        &mcp_entries,
    );
    let out4 = cli_command(&cli_bin, &mcp_fixture)
        .args(["exec", "--config"])
        .arg(&cfg4)
        .arg("--session")
        .arg(crashed_sid.as_str())
        .arg("continue")
        .output()
        .await
        .expect("run exit 4");
    assert_eq!(out4.status.code(), Some(4));
    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read external_calls.log")
            .lines()
            .count(),
        1,
        "NonIdempotentExternal effect must never replay on exit 4"
    );

    // Exit code 5: MaxStepsReached (max_steps_per_turn = 1 + tool call on step 1)
    let mock5 = MockSseServer::start(vec![ScriptedHttpResponse::sse(
        openai_responses_tool_call_sse("r5", "c5", "read_file", r#"{"path":"hello.txt"}"#),
    )])
    .await
    .expect("start mock5");
    let cfg5 = fixture.write_config(
        "cfg5.toml",
        &format!("{}/v1", mock5.base_url()),
        "read_only",
        "info",
        &ConfigOptions {
            max_steps_per_turn: Some(1),
            max_verification_attempts: None,
        },
        &[],
    );
    let out5 = cli_command(&cli_bin, &fixture)
        .args(["exec", "--config"])
        .arg(&cfg5)
        .arg("exhaust steps")
        .output()
        .await
        .expect("run exit 5");
    assert_eq!(out5.status.code(), Some(5));

    // Exit code 6a: nonexistent --server
    let out6a = cli_command(&cli_bin, &fixture)
        .args(["exec", "--server", "/nonexistent/hameo-server", "--config"])
        .arg(&cfg0)
        .arg("missing server")
        .output()
        .await
        .expect("run exit 6a");
    assert_eq!(out6a.status.code(), Some(6));

    // Exit code 6b: P8 violation / corrupt stdout frame from server
    let corrupt_server = fixture.write_raw_script(
        &fixture.root.join("corrupt"),
        "corrupt-server.sh",
        "#!/bin/sh\nprintf 'not-json\\n'\nexit 1\n",
    );
    let out6b = cli_command(&cli_bin, &fixture)
        .args(["exec", "--server"])
        .arg(&corrupt_server)
        .arg("--config")
        .arg(&cfg0)
        .arg("corrupt stdout")
        .output()
        .await
        .expect("run exit 6b");
    assert_eq!(out6b.status.code(), Some(6));

    // Exit code 6c: server SIGKILL mid-turn & Exit code 130: SIGINT mid-turn
    #[cfg(unix)]
    {
        let mock6c = MockSseServer::start(vec![ScriptedHttpResponse::sse(
            openai_responses_chunked_slow_text_sse(
                "r6c",
                "HALF_6C",
                "NEVER",
                Duration::from_secs(30),
            ),
        )])
        .await
        .expect("start mock6c");
        let cfg6c = fixture.write_config(
            "cfg6c.toml",
            &format!("{}/v1", mock6c.base_url()),
            "read_only",
            "info",
            &ConfigOptions::default(),
            &[],
        );
        let pid6c_file = fixture.root.join("srv6c.pid");
        let wrapper6c = fixture.write_server_wrapper(
            &fixture.root.join("wrappers"),
            "srv6c.sh",
            Some(&pid6c_file),
            None,
            None,
        );
        let mut child6c = cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper6c)
            .arg("--config")
            .arg(&cfg6c)
            .args(["--json", "kill server mid turn"])
            .spawn()
            .expect("spawn exit 6c");
        let mut stdout6c = BufReader::new(child6c.stdout.take().expect("stdout6c")).lines();
        let stderr6c = child6c.stderr.take().expect("stderr6c");
        let stderr6c_task = tokio::spawn(async move {
            let mut s = String::new();
            let mut r = stderr6c;
            let _ = r.read_to_string(&mut s).await;
        });
        while let Ok(Some(line)) = tokio::time::timeout(E2E_TIMEOUT, stdout6c.next_line())
            .await
            .expect("timeout waiting for StreamDelta 6c")
        {
            if line.contains("HALF_6C") {
                break;
            }
        }
        let stdout6c_task =
            tokio::spawn(
                async move { while stdout6c.next_line().await.is_ok_and(|x| x.is_some()) {} },
            );
        let srv_pid = wait_for_pid_file(&pid6c_file, E2E_TIMEOUT).await;
        send_sigkill(srv_pid).expect("SIGKILL hameo-server");
        let status6c = tokio::time::timeout(E2E_TIMEOUT, child6c.wait())
            .await
            .expect("cli exit after server SIGKILL")
            .expect("wait 6c");
        let _ = stdout6c_task.await;
        let _ = stderr6c_task.await;
        assert_eq!(status6c.code(), Some(6));

        // Exit code 130: Interrupted via SIGINT
        let mock130 = MockSseServer::start(vec![ScriptedHttpResponse::sse(
            openai_responses_chunked_slow_text_sse(
                "r130",
                "HALF_130",
                "NEVER",
                Duration::from_secs(30),
            ),
        )])
        .await
        .expect("start mock130");
        let cfg130 = fixture.write_config(
            "cfg130.toml",
            &format!("{}/v1", mock130.base_url()),
            "read_only",
            "info",
            &ConfigOptions::default(),
            &[],
        );
        let pid130_file = fixture.root.join("srv130.pid");
        let wrapper130 = fixture.write_server_wrapper(
            &fixture.root.join("wrappers"),
            "srv130.sh",
            Some(&pid130_file),
            None,
            None,
        );
        let mut child130 = cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper130)
            .arg("--config")
            .arg(&cfg130)
            .args(["--json", "interrupt turn"])
            .spawn()
            .expect("spawn exit 130");
        let cli130_pid = child130.id().expect("cli130 pid");
        let mut stdout130 = BufReader::new(child130.stdout.take().expect("stdout130")).lines();
        let stderr130 = child130.stderr.take().expect("stderr130");
        let stderr130_task = tokio::spawn(async move {
            let mut s = String::new();
            let mut r = stderr130;
            let _ = r.read_to_string(&mut s).await;
        });
        while let Ok(Some(line)) = tokio::time::timeout(E2E_TIMEOUT, stdout130.next_line())
            .await
            .expect("timeout waiting for StreamDelta 130")
        {
            if line.contains("HALF_130") {
                break;
            }
        }
        let stdout130_task =
            tokio::spawn(
                async move { while stdout130.next_line().await.is_ok_and(|x| x.is_some()) {} },
            );
        let srv130_pid = wait_for_pid_file(&pid130_file, E2E_TIMEOUT).await;
        send_sigint(cli130_pid).expect("send SIGINT to hameo");
        let status130 = tokio::time::timeout(E2E_TIMEOUT, child130.wait())
            .await
            .expect("cli exit after SIGINT")
            .expect("wait 130");
        let _ = stdout130_task.await;
        let _ = stderr130_task.await;
        assert_eq!(status130.code(), Some(130));
        wait_until_process_gone(srv130_pid, Duration::from_secs(3))
            .await
            .expect("server exited on exit 130");
    }
}

#[tokio::test]
async fn c4_pty_two_turns_interactive_approval_ctrl_c_interrupt_and_zero_orphan() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = CliFixture::new("c4-pty-core", "sk-c4-pty-core");
    let pid_file = fixture.root.join("repl_server.pid");
    let wrapper = fixture.write_server_wrapper(
        &fixture.root.join("wrappers"),
        "srv_repl.sh",
        Some(&pid_file),
        None,
        None,
    );

    let mock = MockSseServer::start(vec![
        // Turn 1
        ScriptedHttpResponse::sse(openai_responses_text_sse("r1", "Turn one answer A1")),
        // Turn 2
        ScriptedHttpResponse::sse(openai_responses_text_sse("r2", "Turn two answer A2")),
        // Turn 3: 3 write_file tool calls (once -> session -> cached) + final reply
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r3_1",
            "c_once",
            "write_file",
            r#"{"path":"once_note.txt","content":"from_once"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r3_2",
            "c_sess",
            "write_file",
            r#"{"path":"session_note.txt","content":"from_session"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r3_3",
            "c_cached",
            "write_file",
            r#"{"path":"cached_note.txt","content":"from_cached"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r3_4", "PTY_APPROVAL_DONE")),
        // Turn 4: slow response interrupted by Ctrl-C
        ScriptedHttpResponse::sse(openai_responses_chunked_slow_text_sse(
            "r4_slow",
            "PTY_SLOW_STARTED",
            "NEVER_PRINTED",
            Duration::from_secs(30),
        )),
        // Turn 5: follow-up turn proving server survived Ctrl-C
        ScriptedHttpResponse::sse(openai_responses_text_sse("r5_ok", "PTY_SERVER_SURVIVED_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "ask",
        "info",
        &ConfigOptions::default(),
        &[],
    );

    let mut pty = PtySession::spawn(
        pty_cli_config(&cli_bin, &fixture)
            .arg("--server")
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .arg("--approval")
            .arg("ask"),
    )
    .expect("spawn REPL in PTY");

    pty.expect_text("Connected to hameo-server", E2E_TIMEOUT)
        .await
        .expect("handshake banner");
    let ready_seg = pty
        .expect_text("(approval_mode=ask).", E2E_TIMEOUT)
        .await
        .expect("session ready banner");
    let raw_sid = extract_between(&ready_seg, "Session `", "` ready");
    let session_id = SessionId::new(raw_sid).expect("valid SessionId");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("initial prompt");

    let server_pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;

    // Turn 1
    pty.send_line("Turn one question Q1").expect("send Q1");
    pty.expect_text("Turn one answer A1", E2E_TIMEOUT)
        .await
        .expect("turn 1 answer");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after turn 1");

    // Turn 2
    pty.send_line("Turn two question Q2").expect("send Q2");
    pty.expect_text("Turn two answer A2", E2E_TIMEOUT)
        .await
        .expect("turn 2 answer");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after turn 2");

    let turn2_body = mock.recorded_requests()[1]
        .body_json()
        .expect("turn 2 body")
        .to_string();
    assert!(turn2_body.contains("Turn one question Q1"));
    assert!(turn2_body.contains("Turn one answer A1"));

    // Turn 3: interactive approvals ([o]nce -> [s]ession -> CachedGrant)
    pty.send_line("Write three notes").expect("send Turn 3");
    pty.expect_text("[approval required] tool: `write_file`", E2E_TIMEOUT)
        .await
        .expect("first approval header");
    pty.expect_text(
        "Allow? [o]nce / [s]ession / [c]scope / [d]eny (default: deny): ",
        E2E_TIMEOUT,
    )
    .await
    .expect("first approval prompt");
    pty.send_line("o").expect("choose allow_once");
    pty.expect_text("allow_once", E2E_TIMEOUT)
        .await
        .expect("allow_once confirmation");

    pty.expect_text("[approval required] tool: `write_file`", E2E_TIMEOUT)
        .await
        .expect("second approval header");
    pty.expect_text(
        "Allow? [o]nce / [s]ession / [c]scope / [d]eny (default: deny): ",
        E2E_TIMEOUT,
    )
    .await
    .expect("second approval prompt");
    pty.send_line("s").expect("choose allow_session");
    pty.expect_text("allow_session", E2E_TIMEOUT)
        .await
        .expect("allow_session confirmation");

    // Third write_file reuses CachedGrant without prompting.
    pty.expect_text("PTY_APPROVAL_DONE", E2E_TIMEOUT)
        .await
        .expect("approval turn completion");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after approvals");

    assert_eq!(
        fs::read_to_string(fixture.ws.join("once_note.txt")).expect("once_note.txt"),
        "from_once"
    );
    assert_eq!(
        fs::read_to_string(fixture.ws.join("session_note.txt")).expect("session_note.txt"),
        "from_session"
    );
    assert_eq!(
        fs::read_to_string(fixture.ws.join("cached_note.txt")).expect("cached_note.txt"),
        "from_cached"
    );

    let envelopes = fixture.read_jsonl_envelopes(&session_id);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            tool_name,
            decision: ApprovalDecision::AllowOnce,
            source: ApprovalDecisionSource::ClientResponse,
            ..
        } if tool_name == "write_file"
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            tool_name,
            decision: ApprovalDecision::AllowSession,
            source: ApprovalDecisionSource::ClientResponse,
            ..
        } if tool_name == "write_file"
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            tool_name,
            decision: ApprovalDecision::AllowSession,
            source: ApprovalDecisionSource::CachedGrant,
            ..
        } if tool_name == "write_file"
    )));

    // Turn 4: slow turn -> Ctrl-C interrupts active turn while keeping server alive.
    pty.send_line("Run slow response").expect("send Turn 4");
    pty.expect_text("PTY_SLOW_STARTED", E2E_TIMEOUT)
        .await
        .expect("observe first slow stream chunk");
    pty.send_ctrl_c().expect("send Ctrl-C during active turn");
    pty.expect_text("[interrupt] interrupting active turn", E2E_TIMEOUT)
        .await
        .expect("interrupt confirmation");
    pty.expect_text(
        "[hint] press Ctrl-C again or type `/exit` to quit.",
        E2E_TIMEOUT,
    )
    .await
    .expect("idle exit hint after interrupt");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after interrupt");
    assert!(!pty.output().contains("NEVER_PRINTED"));

    #[cfg(unix)]
    assert!(
        is_process_alive(server_pid),
        "hameo-server pid {server_pid} must stay alive after turn Ctrl-C interrupt"
    );

    // Follow-up turn proves server stayed healthy and resets idle Ctrl-C state.
    pty.send_line("Follow up after interrupt")
        .expect("send follow up");
    pty.expect_text("PTY_SERVER_SURVIVED_OK", E2E_TIMEOUT)
        .await
        .expect("follow-up answer");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after follow-up");

    // Idle double Ctrl-C: 1st warns, 2nd shuts down cleanly with exit code 0.
    pty.send_ctrl_c().expect("first idle Ctrl-C");
    pty.expect_text("Press Ctrl-C again or type `/exit` to quit.", E2E_TIMEOUT)
        .await
        .expect("first idle Ctrl-C prompt");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after first idle Ctrl-C");
    pty.send_ctrl_c().expect("second idle Ctrl-C");
    pty.expect_text("[exit] shutting down...", E2E_TIMEOUT)
        .await
        .expect("second idle Ctrl-C exit message");

    let exit_code = pty.wait_for_exit(E2E_TIMEOUT).await.expect("REPL exit");
    assert_eq!(exit_code, 0);
    #[cfg(unix)]
    wait_until_process_gone(server_pid, Duration::from_secs(3))
        .await
        .expect("REPL server exited with zero orphans");
}

#[tokio::test]
async fn c4_pty_steer_sessions_and_resume() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = CliFixture::new("c4-pty-steer", "sk-c4-steer");
    let pid_file = fixture.root.join("steer_server.pid");
    let wrapper = fixture.write_server_wrapper(
        &fixture.root.join("wrappers"),
        "srv_steer.sh",
        Some(&pid_file),
        None,
        None,
    );

    let mock = MockSseServer::start(vec![
        // Turn 1 Step 1: gated shell command so steer lands deterministically mid-turn
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_steer_1",
            "c_cmd_1",
            "run_command",
            r#"{"program":"sh","args":["-c","touch steer.started; while [ ! -f steer.release ]; do sleep 0.05; done; echo step1_done"]}"#,
        )),
        // Turn 1 Step 2: observes STEER_TOKEN_777
        ScriptedHttpResponse::sse(openai_responses_text_sse(
            "r_steer_2",
            "PTY_STEER_APPLIED_OK",
        )),
        // Turn 2 after /new -> /sessions -> /resume <sid1>
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_resumed", "PTY_RESUMED_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &format!("{}/v1", mock.base_url()),
        "full_auto",
        "info",
        &ConfigOptions::default(),
        &[],
    );

    let mut pty = PtySession::spawn(
        pty_cli_config(&cli_bin, &fixture)
            .arg("--server")
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .arg("--approval")
            .arg("full_auto"),
    )
    .expect("spawn REPL in PTY");

    let ready_seg = pty
        .expect_text("(approval_mode=full_auto).", E2E_TIMEOUT)
        .await
        .expect("session ready");
    let sid1_raw = extract_between(&ready_seg, "Session `", "` ready");
    let sid1 = SessionId::new(sid1_raw).expect("valid sid1");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("initial prompt");
    let server_pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;

    // Synchronized mid-turn steer
    pty.send_line("Run gated step").expect("start gated turn");
    wait_for_file(&fixture.ws.join("steer.started"), E2E_TIMEOUT).await;

    pty.send_line("Include STEER_TOKEN_777")
        .expect("send steer input");
    pty.expect_text("[steer] queued input for turn", E2E_TIMEOUT)
        .await
        .expect("steer queued acknowledgement");

    fs::write(fixture.ws.join("steer.release"), b"go\n").expect("release gated command");
    pty.expect_text("PTY_STEER_APPLIED_OK", E2E_TIMEOUT)
        .await
        .expect("turn 1 completion after steer");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after turn 1");

    wait_for_requests(&mock, 2, E2E_TIMEOUT).await;
    let step2_body = mock.recorded_requests()[1]
        .body_json()
        .expect("step 2 request JSON")
        .to_string();
    assert!(
        step2_body.contains("STEER_TOKEN_777"),
        "step 2 model request missing steer input: {step2_body}"
    );
    let sid1_envelopes = fixture.read_jsonl_envelopes(&sid1);
    assert!(sid1_envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::UserInput {
            source: Some(UserInputSource::Steer),
            ..
        }
    )));

    // Built-in commands: /new, /sessions, /resume <sid1>, /exit
    pty.send_line("/new").expect("send /new");
    pty.expect_text("Created session `", E2E_TIMEOUT)
        .await
        .expect("created new session");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after /new");

    pty.send_line("/sessions").expect("send /sessions");
    pty.expect_text(sid1.as_str(), E2E_TIMEOUT)
        .await
        .expect("sid1 listed in /sessions");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after /sessions");

    pty.send_line(&format!("/resume {}", sid1.as_str()))
        .expect("send /resume");
    pty.expect_text(&format!("Loaded session `{}`", sid1.as_str()), E2E_TIMEOUT)
        .await
        .expect("loaded sid1");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after /resume");

    pty.send_line("Check resumed history")
        .expect("send follow-up in resumed session");
    pty.expect_text("PTY_RESUMED_OK", E2E_TIMEOUT)
        .await
        .expect("resumed answer");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after resumed turn");

    let resumed_body = mock.recorded_requests()[2]
        .body_json()
        .expect("resumed request JSON")
        .to_string();
    assert!(resumed_body.contains("PTY_STEER_APPLIED_OK"));

    pty.send_line("/exit").expect("send /exit");
    let code = pty.wait_for_exit(E2E_TIMEOUT).await.expect("wait exit");
    assert_eq!(code, 0);
    #[cfg(unix)]
    wait_until_process_gone(server_pid, Duration::from_secs(3))
        .await
        .expect("server exited cleanly after /exit");
}

#[tokio::test]
async fn c4_pty_reconcile_resolve_and_resume_closed_loop() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = CliFixture::new("c4-pty-reconcile", "sk-c4-reconcile");
    let (ext_log, dispatched_marker, mcp_entries) = setup_mcp_crash_script(&fixture);

    let session_id = create_stranded_mcp_session(&fixture, &mcp_entries, &dispatched_marker).await;
    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read external_calls.log")
            .lines()
            .count(),
        1
    );

    let mock2 = MockSseServer::start(vec![ScriptedHttpResponse::sse(openai_responses_text_sse(
        "r_rec_resume",
        "PTY_RECONCILED_RESUMED_OK",
    ))])
    .await
    .expect("start mock2");
    let cfg2 = fixture.write_config(
        "config_reconcile_2.toml",
        &format!("{}/v1", mock2.base_url()),
        "full_auto",
        "info",
        &ConfigOptions::default(),
        &mcp_entries,
    );

    let pid_file = fixture.root.join("reconcile_server.pid");
    let wrapper = fixture.write_server_wrapper(
        &fixture.root.join("wrappers"),
        "srv_reconcile.sh",
        Some(&pid_file),
        None,
        None,
    );

    let mut pty = PtySession::spawn(
        pty_cli_config(&cli_bin, &fixture)
            .arg("--server")
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg2)
            .arg("--session")
            .arg(session_id.as_str()),
    )
    .expect("spawn REPL with crashed session");

    pty.expect_text(
        &format!("Loaded session `{}`", session_id.as_str()),
        E2E_TIMEOUT,
    )
    .await
    .expect("loaded crashed session banner");
    pty.expect_text(
        "Warning: 1 unsettled effect(s) detected; run `/reconcile`",
        E2E_TIMEOUT,
    )
    .await
    .expect("unsettled effect warning");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("initial prompt");

    let server_pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;

    pty.send_line("/reconcile").expect("send /reconcile");
    pty.expect_text("[reconcile] turn ", E2E_TIMEOUT)
        .await
        .expect("reconcile header");
    pty.expect_text("all_settled=false", E2E_TIMEOUT)
        .await
        .expect("unsettled automated pass");
    pty.expect_text("Resolve effect: [1/s] confirmed_succeeded", E2E_TIMEOUT)
        .await
        .expect("manual resolve prompt");

    pty.send_line("1 deployed externally")
        .expect("confirm effect succeeded");
    pty.expect_text("-> succeeded (all_settled=true)", E2E_TIMEOUT)
        .await
        .expect("effect settled");
    pty.expect_text(
        "[reconcile] all effects settled; resuming turn",
        E2E_TIMEOUT,
    )
    .await
    .expect("turn resume banner");
    pty.expect_text("PTY_RECONCILED_RESUMED_OK", E2E_TIMEOUT)
        .await
        .expect("resumed turn output");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt after resumed turn");

    pty.send_line("/exit").expect("send /exit");
    let code = pty.wait_for_exit(E2E_TIMEOUT).await.expect("wait exit");
    assert_eq!(code, 0);
    #[cfg(unix)]
    wait_until_process_gone(server_pid, Duration::from_secs(3))
        .await
        .expect("server exited cleanly after /reconcile + /exit");

    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read external_calls.log")
            .lines()
            .count(),
        1,
        "NonIdempotentExternal MCP tool must never replay across reconcile + resume"
    );

    let envelopes = fixture.read_jsonl_envelopes(&session_id);
    assert!(matches!(
        envelopes.last().map(|ev| &ev.payload),
        Some(SessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));
    let _ = EffectClass::NonIdempotentExternal;
}
