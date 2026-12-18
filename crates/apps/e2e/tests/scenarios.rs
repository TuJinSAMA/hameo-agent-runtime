//! Gate C5 offline scenarios S1–S12 (`cargo build -p hameo-server -p hameo-cli && cargo test -p hameo-e2e --test scenarios`).
//!
//! Every scenario drives the real `hameo` and `hameo-server` binaries against local loopback
//! [`MockSseServer`] endpoints (zero API keys, zero external network access, zero silent skips)
//! and verifies deterministic offline replay via `DeterministicReplayChecker`.

#![forbid(unsafe_code)]
#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use hameo_e2e::binary::resolve_cli_binary;
use hameo_e2e::binary::resolve_server_binary;
use hameo_e2e::mock_provider::MockSseServer;
use hameo_e2e::mock_provider::ScriptedChunk;
use hameo_e2e::mock_provider::ScriptedHttpResponse;
use hameo_e2e::mock_provider::anthropic_messages_text_sse;
use hameo_e2e::mock_provider::anthropic_messages_tool_call_sse;
use hameo_e2e::mock_provider::openai_chat_text_sse;
use hameo_e2e::mock_provider::openai_chat_tool_call_sse;
use hameo_e2e::mock_provider::openai_responses_chunked_slow_text_sse;
use hameo_e2e::mock_provider::openai_responses_text_sse;
use hameo_e2e::mock_provider::openai_responses_tool_call_sse;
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
use hameo_e2e::replay::assert_no_secret_leaked;
use hameo_e2e::replay::verify_session_jsonl_replay;
use hameo_protocol::ApprovalDecision;
use hameo_protocol::ApprovalDecisionSource;
use hameo_protocol::EffectClass;
use hameo_protocol::EffectId;
use hameo_protocol::EffectState;
use hameo_protocol::SessionId;
use hameo_protocol::TurnState;
use hameo_protocol::wire::v1::KnownSessionEventNotification;
use hameo_protocol::wire::v1::WireSessionEventNotification;
use hameo_session::InstructionSourceKind;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::SessionSummaryProjection;
use hameo_session::UserInputSource;
use hameo_session::project_events;
use serde_json::Value;
use serde_json::json;
use tokio::io::AsyncBufReadExt as _;
use tokio::io::AsyncReadExt as _;
use tokio::io::BufReader;
use tokio::process::Command;

const E2E_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        let dir =
            env::temp_dir().join(format!("hameo-scenarios-{label}-{}", SessionId::generate()));
        fs::create_dir_all(&dir).expect("create scenario temp dir");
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

struct McpEntry {
    server_id: String,
    script_path: PathBuf,
    always_loaded_tools: Vec<String>,
    effect_policy: Option<String>,
}

struct ContextBudgetCfg {
    context_window_tokens: u64,
    reserve_output_tokens: u64,
    trigger_threshold_percent: u8,
    keep_recent_messages: usize,
    max_summary_bytes: usize,
}

struct RetryPolicyCfg {
    max_retries: u32,
}

struct InstructionsCfg {
    enabled: bool,
    system_prompt: Option<String>,
    include_environment: bool,
}

struct ScenarioConfig<'a> {
    provider_kind: &'a str,
    base_url: &'a str,
    sandbox_mode: &'a str,
    approval_mode: &'a str,
    enable_background_processes: bool,
    context_budget: Option<ContextBudgetCfg>,
    retry_policy: Option<RetryPolicyCfg>,
    instructions: Option<InstructionsCfg>,
    mcp_servers: &'a [McpEntry],
}

struct ScenarioFixture {
    _dir: TempDirGuard,
    root: PathBuf,
    ws: PathBuf,
    sessions: PathBuf,
    xdg_state: PathBuf,
    api_key: String,
}

impl ScenarioFixture {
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
            api_key: api_key.to_owned(),
        }
    }

    fn write_config(&self, filename: &str, cfg: &ScenarioConfig<'_>) -> PathBuf {
        let mut toml = format!(
            r#"
[provider]
kind = "{provider}"
base_url = "{base_url}"
model = "mock-model"
api_key_file = "api.key"

[workspace]
root = "ws"
sandbox_mode = "{sandbox}"
os_sandbox = "disabled"
enable_background_processes = {bg}

[storage]
session_dir = "sessions"

[approval]
mode = "{approval}"

[logging]
level = "info"
"#,
            provider = cfg.provider_kind,
            base_url = cfg.base_url,
            sandbox = cfg.sandbox_mode,
            bg = cfg.enable_background_processes,
            approval = cfg.approval_mode,
        );

        if let Some(ref budget) = cfg.context_budget {
            toml.push_str(&format!(
                r#"
[runtime.context_budget]
context_window_tokens = {win}
reserve_output_tokens = {res}
trigger_threshold_percent = {pct}
keep_recent_messages = {keep}
max_summary_bytes = {max_bytes}
"#,
                win = budget.context_window_tokens,
                res = budget.reserve_output_tokens,
                pct = budget.trigger_threshold_percent,
                keep = budget.keep_recent_messages,
                max_bytes = budget.max_summary_bytes,
            ));
        }

        if let Some(ref retry) = cfg.retry_policy {
            toml.push_str(&format!(
                "\n[runtime.retry_policy]\nmax_retries = {}\n",
                retry.max_retries
            ));
        }

        if let Some(ref instr) = cfg.instructions {
            toml.push_str(&format!(
                "\n[instructions]\nenabled = {}\ninclude_environment = {}\n",
                instr.enabled, instr.include_environment
            ));
            if let Some(ref prompt) = instr.system_prompt {
                let encoded = serde_json::to_string(prompt).expect("encode system_prompt");
                toml.push_str(&format!("system_prompt = {encoded}\n"));
            }
        }

        for entry in cfg.mcp_servers {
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
            if let Some(ref policy) = entry.effect_policy {
                toml.push_str(&format!("effect_policy = \"{policy}\"\n"));
            }
        }

        let path = self.root.join(filename);
        fs::write(&path, toml).expect("write config.toml");
        path
    }

    fn write_server_wrapper(&self, filename: &str, pid_file: &Path) -> PathBuf {
        let dir = self.root.join("wrappers");
        fs::create_dir_all(&dir).expect("create wrappers dir");
        let real_server = resolve_server_binary().expect("resolve hameo-server binary");
        let wrapper_path = dir.join(filename);
        let tmp_path = pid_file.with_extension("pid.tmp");
        let script = format!(
            "#!/bin/sh\nset -eu\nprintf '%s\\n' \"$$\" > {}\nmv {} {}\nexec {} \"$@\"\n",
            shell_quote(tmp_path.to_string_lossy().as_ref()),
            shell_quote(tmp_path.to_string_lossy().as_ref()),
            shell_quote(pid_file.to_string_lossy().as_ref()),
            shell_quote(real_server.to_string_lossy().as_ref()),
        );
        fs::write(&wrapper_path, script).expect("write server wrapper script");
        make_executable(&wrapper_path);
        wrapper_path
    }

    fn write_workspace_script(&self, filename: &str, body: &str) -> PathBuf {
        let path = self.ws.join(filename);
        fs::write(&path, body).expect("write workspace script");
        make_executable(&path);
        path
    }

    fn write_root_script(&self, filename: &str, body: &str) -> PathBuf {
        let path = self.root.join(filename);
        fs::write(&path, body).expect("write root script");
        make_executable(&path);
        path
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

    fn assert_replay_clean(&self, session_id: &SessionId) -> Vec<SessionEventEnvelope> {
        let path = self.session_jsonl_path(session_id);
        let (envelopes, report) = verify_session_jsonl_replay(&path)
            .unwrap_or_else(|err| panic!("replay check failed for {}: {err}", path.display()));
        assert!(
            report.steps_checked >= 1 && report.is_clean(),
            "expected clean replay for {}",
            path.display()
        );
        assert_no_secret_leaked(&self.api_key, &[path.as_path()])
            .unwrap_or_else(|err| panic!("secret leak check failed: {err}"));
        envelopes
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

fn cli_command(binary: &Path, fixture: &ScenarioFixture) -> Command {
    let mut cmd = Command::new(binary);
    cmd.env_remove("HAMEO_SERVER")
        .env_remove("HAMEO_CONFIG")
        .env("XDG_STATE_HOME", &fixture.xdg_state)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn pty_cli_config(binary: &Path, fixture: &ScenarioFixture) -> PtySpawnConfig {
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
            "timed out waiting for pid file {}",
            path.display()
        );
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn extract_between(haystack: &str, start: &str, end: &str) -> String {
    let idx = haystack
        .find(start)
        .unwrap_or_else(|| panic!("missing `{start}` in `{haystack}`"));
    let rest = &haystack[idx + start.len()..];
    let end_idx = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing `{end}` after `{start}` in `{haystack}`"));
    rest[..end_idx].to_owned()
}

fn extract_session_id_from_ndjson(stdout: &str) -> SessionId {
    for line in stdout.lines().filter(|l| !l.trim().is_empty()) {
        let notif: WireSessionEventNotification = serde_json::from_str(line)
            .unwrap_or_else(|err| panic!("invalid NDJSON line `{line}`: {err}"));
        if let WireSessionEventNotification::Known(inner) = notif {
            match *inner {
                KnownSessionEventNotification::Persisted { session_id, .. }
                | KnownSessionEventNotification::StreamDelta { session_id, .. }
                | KnownSessionEventNotification::StreamInvalidated { session_id, .. } => {
                    return session_id;
                }
                _ => {}
            }
        }
    }
    panic!("no session_id found in NDJSON stdout:\n{stdout}");
}

fn find_process_id_in_value(val: &Value) -> Option<String> {
    match val {
        Value::String(s) => {
            if let Some(idx) = s.find("process_id: ") {
                let rest = &s[idx + "process_id: ".len()..];
                let token = rest
                    .split(|ch: char| ch.is_whitespace() || ch == '"' || ch == ',')
                    .next()
                    .unwrap_or("");
                if token.starts_with("proc-") {
                    return Some(token.to_owned());
                }
            }
            None
        }
        Value::Array(items) => items.iter().find_map(find_process_id_in_value),
        Value::Object(map) => map.values().find_map(find_process_id_in_value),
        _ => None,
    }
}

async fn assert_server_pid_gone(pid_file: &Path) {
    let pid = wait_for_pid_file(pid_file, Duration::from_secs(3)).await;
    #[cfg(unix)]
    wait_until_process_gone(pid, Duration::from_secs(3))
        .await
        .unwrap_or_else(|err| panic!("server pid {pid} leaked: {err}"));
    #[cfg(not(unix))]
    let _ = pid;
}

// ---------------------------------------------------------------------------
// S1: Read-only Q&A across all 3 protocol families
// ---------------------------------------------------------------------------

async fn run_s1_readonly_qa(
    label: &str,
    provider_kind: &str,
    expected_path_suffix: &str,
    tool_call_chunks: Vec<ScriptedChunk>,
    final_text_chunks: Vec<ScriptedChunk>,
) {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new(label, &format!("sk-{label}"));
    fs::write(fixture.ws.join("README_SEED.txt"), "S1_SEED_VALUE_9001\n").expect("write seed");

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(tool_call_chunks),
        ScriptedHttpResponse::sse(final_text_chunks),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind,
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "read_only",
            approval_mode: "read_only",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &[],
        },
    );
    let pid_file = fixture.root.join("srv.pid");
    let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

    let out = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .arg("exec")
            .arg("--server")
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .arg("--approval")
            .arg("read_only")
            .arg("--sandbox-mode")
            .arg("read_only")
            .arg("Read README_SEED.txt and summarize")
            .output(),
    )
    .await
    .expect("exec S1 timed out")
    .expect("exec S1");

    assert_eq!(
        out.status.code(),
        Some(0),
        "S1 ({provider_kind}) stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "S1_ANSWER_9001\n");
    assert_server_pid_gone(&pid_file).await;

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2, "expected 2 HTTP calls for {provider_kind}");
    assert!(
        reqs[0].path.ends_with(expected_path_suffix),
        "expected path ending `{expected_path_suffix}`, got `{}`",
        reqs[0].path
    );
    let step2_body = reqs[1].body_json().expect("step2 JSON").to_string();
    assert!(
        step2_body.contains("S1_SEED_VALUE_9001"),
        "step 2 request missing read_file content: {step2_body}"
    );

    let sid = fixture.single_session_id();
    let envelopes = fixture.assert_replay_clean(&sid);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ToolCalled { name, .. } if name == "read_file"
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::EffectPrepared { declaration, .. }
            if declaration.effect_class == EffectClass::ReadOnly
    )));
    assert!(
        !envelopes
            .iter()
            .any(|ev| matches!(ev.payload, SessionEventPayload::ApprovalRequested { .. })),
        "read_only mode must not emit ApprovalRequested"
    );
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        }
    )));
}

#[tokio::test]
async fn s1_readonly_qa_openai_responses() {
    run_s1_readonly_qa(
        "s1-responses",
        "openai_responses",
        "/v1/responses",
        openai_responses_tool_call_sse(
            "r_s1_1",
            "call_s1_read",
            "read_file",
            r#"{"path":"README_SEED.txt"}"#,
        ),
        openai_responses_text_sse("r_s1_2", "S1_ANSWER_9001"),
    )
    .await;
}

#[tokio::test]
async fn s1_readonly_qa_openai_chat_completions() {
    run_s1_readonly_qa(
        "s1-chat",
        "openai_chat_completions",
        "/v1/chat/completions",
        openai_chat_tool_call_sse(
            "cmpl_s1_1",
            "call_s1_chat_read",
            "read_file",
            r#"{"path":"README_SEED.txt"}"#,
        ),
        openai_chat_text_sse("cmpl_s1_2", "S1_ANSWER_9001"),
    )
    .await;
}

#[tokio::test]
async fn s1_readonly_qa_anthropic_messages() {
    run_s1_readonly_qa(
        "s1-anthropic",
        "anthropic_messages",
        "/v1/messages",
        anthropic_messages_tool_call_sse(
            "msg_s1_1",
            "toolu_s1_read",
            "read_file",
            r#"{"path":"README_SEED.txt"}"#,
        ),
        anthropic_messages_text_sse("msg_s1_2", "S1_ANSWER_9001"),
    )
    .await;
}

// ---------------------------------------------------------------------------
// S2: Edit -> Failing Test -> Fix -> Passing Test
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s2_edit_test_fix_loop() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s2-edit-test-fix", "sk-s2");
    fs::write(fixture.ws.join("code.txt"), "INITIAL_BROKEN\n").expect("write code.txt");
    fixture.write_workspace_script(
        "check.sh",
        "#!/bin/sh\ngrep -qx 'EXPECTED_FIXED_42' code.txt\n",
    );

    let patch_bad = json!({
        "operations": [{
            "action": "update",
            "path": "code.txt",
            "edits": [{ "old_string": "INITIAL_BROKEN", "new_string": "WRONG_ATTEMPT" }]
        }]
    });
    let patch_good = json!({
        "operations": [{
            "action": "update",
            "path": "code.txt",
            "edits": [{ "old_string": "WRONG_ATTEMPT", "new_string": "EXPECTED_FIXED_42" }]
        }]
    });

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s2_1",
            "c_patch_1",
            "apply_patch",
            &patch_bad.to_string(),
        )),
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s2_2",
            "c_test_1",
            "run_command",
            r#"{"program":"sh","args":["check.sh"]}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s2_3",
            "c_patch_2",
            "apply_patch",
            &patch_good.to_string(),
        )),
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s2_4",
            "c_test_2",
            "run_command",
            r#"{"program":"sh","args":["check.sh"]}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s2_5", "S2_PATCH_TEST_FIX_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "workspace_write",
            approval_mode: "full_auto",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &[],
        },
    );
    let pid_file = fixture.root.join("srv.pid");
    let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

    let out = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .arg("exec")
            .arg("--server")
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .arg("--approval")
            .arg("full_auto")
            .arg("Fix code.txt until check.sh passes")
            .output(),
    )
    .await
    .expect("S2 timed out")
    .expect("run S2");

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "S2_PATCH_TEST_FIX_OK\n"
    );
    assert_eq!(
        fs::read_to_string(fixture.ws.join("code.txt")).expect("read code.txt"),
        "EXPECTED_FIXED_42\n"
    );
    assert_server_pid_gone(&pid_file).await;

    let sid = fixture.single_session_id();
    let envelopes = fixture.assert_replay_clean(&sid);

    let mut run_cmd_calls = Vec::new();
    for ev in &envelopes {
        if let SessionEventPayload::ToolCalled { call_id, name, .. } = &ev.payload
            && name == "run_command"
        {
            run_cmd_calls.push(call_id.clone());
        }
    }
    assert_eq!(
        run_cmd_calls.len(),
        2,
        "expected 2 run_command ToolCalled events"
    );

    let mut effect_states: BTreeMap<EffectId, EffectState> = BTreeMap::new();
    let mut run_cmd_effects: Vec<EffectId> = Vec::new();
    for ev in &envelopes {
        match &ev.payload {
            SessionEventPayload::EffectPrepared {
                effect_id, call_id, ..
            } if run_cmd_calls.contains(call_id) => {
                run_cmd_effects.push(effect_id.clone());
            }
            SessionEventPayload::EffectTransitioned {
                effect_id, state, ..
            } if run_cmd_effects.contains(effect_id) => {
                effect_states.insert(effect_id.clone(), *state);
            }
            _ => {}
        }
    }
    assert_eq!(run_cmd_effects.len(), 2);
    assert_eq!(
        effect_states.get(&run_cmd_effects[0]),
        Some(&EffectState::Failed)
    );
    assert_eq!(
        effect_states.get(&run_cmd_effects[1]),
        Some(&EffectState::Succeeded)
    );
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        }
    )));
}

// ---------------------------------------------------------------------------
// S3: Approvals (Deny -> AllowOnce -> AllowSession -> CachedGrant) + Headless
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s3_approval_decisions_and_headless_fail_closed() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");

    // Part A: Interactive PTY REPL exercising Deny, AllowOnce (still asks next), AllowSession, CachedGrant.
    {
        let fixture = ScenarioFixture::new("s3-pty", "sk-s3-pty");
        let mock = MockSseServer::start(vec![
            ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
                "r_s3_1",
                "c_s3_1",
                "write_file",
                r#"{"path":"denied.txt","content":"blocked"}"#,
            )),
            ScriptedHttpResponse::sse(openai_responses_text_sse("r_s3_1b", "S3_T1_DENIED")),
            ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
                "r_s3_2",
                "c_s3_2",
                "write_file",
                r#"{"path":"once.txt","content":"once_ok"}"#,
            )),
            ScriptedHttpResponse::sse(openai_responses_text_sse("r_s3_2b", "S3_T2_ONCE")),
            ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
                "r_s3_3",
                "c_s3_3",
                "write_file",
                r#"{"path":"sess1.txt","content":"sess1_ok"}"#,
            )),
            ScriptedHttpResponse::sse(openai_responses_text_sse("r_s3_3b", "S3_T3_SESS1")),
            ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
                "r_s3_4",
                "c_s3_4",
                "write_file",
                r#"{"path":"sess2.txt","content":"sess2_ok"}"#,
            )),
            ScriptedHttpResponse::sse(openai_responses_text_sse("r_s3_4b", "S3_T4_SESS2")),
        ])
        .await
        .expect("start mock");

        let cfg = fixture.write_config(
            "config.toml",
            &ScenarioConfig {
                provider_kind: "openai_responses",
                base_url: &format!("{}/v1", mock.base_url()),
                sandbox_mode: "workspace_write",
                approval_mode: "ask",
                enable_background_processes: false,
                context_budget: None,
                retry_policy: None,
                instructions: None,
                mcp_servers: &[],
            },
        );
        let pid_file = fixture.root.join("srv.pid");
        let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

        let mut pty = PtySession::spawn(
            pty_cli_config(&cli_bin, &fixture)
                .arg("--server")
                .arg(&wrapper)
                .arg("--config")
                .arg(&cfg)
                .arg("--approval")
                .arg("ask"),
        )
        .expect("spawn REPL");

        let ready = pty
            .expect_text("(approval_mode=ask).", E2E_TIMEOUT)
            .await
            .expect("session ready");
        let sid = SessionId::new(extract_between(&ready, "Session `", "` ready")).expect("sid");
        pty.expect_text("hameo> ", E2E_TIMEOUT)
            .await
            .expect("prompt 0");

        // 1. Deny
        pty.send_line("Write denied.txt").expect("turn 1");
        pty.expect_text(
            "Allow? [o]nce / [s]ession / [c]scope / [d]eny (default: deny): ",
            E2E_TIMEOUT,
        )
        .await
        .expect("approval prompt 1");
        pty.send_line("d").expect("choose deny");
        pty.expect_text("S3_T1_DENIED", E2E_TIMEOUT)
            .await
            .expect("t1 end");
        pty.expect_text("hameo> ", E2E_TIMEOUT)
            .await
            .expect("prompt 1");
        assert!(!fixture.ws.join("denied.txt").exists());
        let denial_req = mock.recorded_requests()[1]
            .body_json()
            .expect("req1 JSON")
            .to_string()
            .to_ascii_lowercase();
        assert!(denial_req.contains("denied") || denial_req.contains("approval"));

        // 2. AllowOnce
        pty.send_line("Write once.txt").expect("turn 2");
        pty.expect_text(
            "Allow? [o]nce / [s]ession / [c]scope / [d]eny (default: deny): ",
            E2E_TIMEOUT,
        )
        .await
        .expect("approval prompt 2");
        pty.send_line("o").expect("choose once");
        pty.expect_text("S3_T2_ONCE", E2E_TIMEOUT)
            .await
            .expect("t2 end");
        pty.expect_text("hameo> ", E2E_TIMEOUT)
            .await
            .expect("prompt 2");
        assert_eq!(
            fs::read_to_string(fixture.ws.join("once.txt")).expect("once.txt"),
            "once_ok"
        );

        // 3. Still asks after AllowOnce -> choose AllowSession
        pty.send_line("Write sess1.txt").expect("turn 3");
        pty.expect_text(
            "Allow? [o]nce / [s]ession / [c]scope / [d]eny (default: deny): ",
            E2E_TIMEOUT,
        )
        .await
        .expect("approval prompt 3");
        pty.send_line("s").expect("choose session");
        pty.expect_text("S3_T3_SESS1", E2E_TIMEOUT)
            .await
            .expect("t3 end");
        pty.expect_text("hameo> ", E2E_TIMEOUT)
            .await
            .expect("prompt 3");
        assert_eq!(
            fs::read_to_string(fixture.ws.join("sess1.txt")).expect("sess1.txt"),
            "sess1_ok"
        );

        // 4. Subsequent write uses CachedGrant without prompting
        pty.send_line("Write sess2.txt").expect("turn 4");
        pty.expect_text("S3_T4_SESS2", E2E_TIMEOUT)
            .await
            .expect("t4 end");
        pty.expect_text("hameo> ", E2E_TIMEOUT)
            .await
            .expect("prompt 4");
        assert_eq!(
            fs::read_to_string(fixture.ws.join("sess2.txt")).expect("sess2.txt"),
            "sess2_ok"
        );

        pty.send_line("/exit").expect("exit");
        assert_eq!(pty.wait_for_exit(E2E_TIMEOUT).await.expect("exit code"), 0);
        assert_server_pid_gone(&pid_file).await;

        let envelopes = fixture.assert_replay_clean(&sid);
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::ApprovalDecided {
                decision: ApprovalDecision::Deny { .. },
                ..
            }
        )));
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::ApprovalDecided {
                decision: ApprovalDecision::AllowOnce,
                source: ApprovalDecisionSource::ClientResponse,
                ..
            }
        )));
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::ApprovalDecided {
                decision: ApprovalDecision::AllowSession,
                source: ApprovalDecisionSource::ClientResponse,
                ..
            }
        )));
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::ApprovalDecided {
                decision: ApprovalDecision::AllowSession,
                source: ApprovalDecisionSource::CachedGrant,
                ..
            }
        )));
    }

    // Part B: Headless non-TTY `hameo exec --approval ask` auto-denies fail-closed.
    {
        let fixture = ScenarioFixture::new("s3-headless", "sk-s3-headless");
        let mock = MockSseServer::start(vec![
            ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
                "r_s3_hl_1",
                "c_s3_hl",
                "write_file",
                r#"{"path":"headless.txt","content":"nope"}"#,
            )),
            ScriptedHttpResponse::sse(openai_responses_text_sse("r_s3_hl_2", "S3_HEADLESS_DENIED")),
        ])
        .await
        .expect("start mock");

        let cfg = fixture.write_config(
            "config.toml",
            &ScenarioConfig {
                provider_kind: "openai_responses",
                base_url: &format!("{}/v1", mock.base_url()),
                sandbox_mode: "workspace_write",
                approval_mode: "ask",
                enable_background_processes: false,
                context_budget: None,
                retry_policy: None,
                instructions: None,
                mcp_servers: &[],
            },
        );
        let pid_file = fixture.root.join("srv.pid");
        let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

        let out = tokio::time::timeout(
            E2E_TIMEOUT,
            cli_command(&cli_bin, &fixture)
                .args(["exec", "--server"])
                .arg(&wrapper)
                .arg("--config")
                .arg(&cfg)
                .args(["--approval", "ask", "Attempt write without TTY"])
                .output(),
        )
        .await
        .expect("headless ask timed out")
        .expect("run headless ask");

        assert_eq!(out.status.code(), Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "S3_HEADLESS_DENIED\n");
        assert!(!fixture.ws.join("headless.txt").exists());
        assert_server_pid_gone(&pid_file).await;

        let sid = fixture.single_session_id();
        let envelopes = fixture.assert_replay_clean(&sid);
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::ApprovalRequested { tool_name, .. } if tool_name == "write_file"
        )));
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::ApprovalDecided {
                tool_name,
                decision: ApprovalDecision::Deny { .. },
                ..
            } if tool_name == "write_file"
        )));
    }
}

// ---------------------------------------------------------------------------
// S4: Background Process (tool_search -> start_process -> read -> stop -> zero orphan)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s4_background_process_start_read_stop_zero_orphan() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s4-bg-proc", "sk-s4");
    fixture.write_workspace_script(
        "bg_worker.sh",
        "#!/bin/sh\n\
         printf '%s\\n' \"$$\" > bg.pid.tmp && mv bg.pid.tmp bg.pid\n\
         printf 'BG_INITIAL_LINE\\n'\n\
         while [ ! -f emit_more.flag ]; do sleep 0.05; done\n\
         printf 'BG_STREAM_LINE_42\\n'\n\
         exec sleep 30\n",
    );

    let captured_proc_id = Arc::new(Mutex::new(None::<String>));
    let emit_flag_path = fixture.ws.join("emit_more.flag");

    let proc_id_ref = Arc::clone(&captured_proc_id);
    let mock = MockSseServer::start_with_handler(move |idx, req| match idx {
        0 => ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s4_0",
            "c_s4_search",
            "tool_search",
            r#"{"query":"*","namespace":"process","limit":10}"#,
        )),
        1 => ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s4_1",
            "c_s4_start",
            "start_process",
            r#"{"program":"sh","args":["bg_worker.sh"],"mode":"pipe","wait_ms":500}"#,
        )),
        2 => {
            let body = req.body_json().unwrap_or(Value::Null);
            let pid = find_process_id_in_value(&body).expect("extract proc-... from req 2");
            {
                let mut guard = match proc_id_ref.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                *guard = Some(pid.clone());
            }
            fs::write(&emit_flag_path, b"go\n").expect("write emit_more.flag");
            let args = json!({ "process_id": pid, "wait_ms": 2000 }).to_string();
            ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
                "r_s4_2",
                "c_s4_read",
                "read_process_output",
                &args,
            ))
        }
        3 => {
            let pid = {
                let guard = match proc_id_ref.lock() {
                    Ok(g) => g,
                    Err(poisoned) => poisoned.into_inner(),
                };
                guard.clone().expect("stored proc_id for stop_process")
            };
            let args = json!({ "process_id": pid, "grace_ms": 500 }).to_string();
            ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
                "r_s4_3",
                "c_s4_stop",
                "stop_process",
                &args,
            ))
        }
        _ => ScriptedHttpResponse::sse(openai_responses_text_sse("r_s4_4", "S4_BG_DONE")),
    })
    .await
    .expect("start dynamic mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "workspace_write",
            approval_mode: "full_auto",
            enable_background_processes: true,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &[],
        },
    );
    let pid_file = fixture.root.join("srv.pid");
    let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

    let out = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .args(["--approval", "full_auto", "Run and stop bg worker"])
            .output(),
    )
    .await
    .expect("S4 timed out")
    .expect("run S4");

    assert_eq!(
        out.status.code(),
        Some(0),
        "S4 stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout), "S4_BG_DONE\n");

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 5);
    let req3_body = reqs[3].body_json().expect("req3 JSON").to_string();
    assert!(
        req3_body.contains("BG_STREAM_LINE_42"),
        "read_process_output output missing BG_STREAM_LINE_42: {req3_body}"
    );

    let bg_pid = wait_for_pid_file(&fixture.ws.join("bg.pid"), Duration::from_secs(3)).await;
    #[cfg(unix)]
    wait_until_process_gone(bg_pid, Duration::from_secs(3))
        .await
        .expect("managed background process must exit with zero orphans");
    assert_server_pid_gone(&pid_file).await;

    let sid = fixture.single_session_id();
    let envelopes = fixture.assert_replay_clean(&sid);
    for tool_name in ["start_process", "read_process_output", "stop_process"] {
        assert!(
            envelopes.iter().any(|ev| matches!(
                &ev.payload,
                SessionEventPayload::ToolCalled { name, .. } if name == tool_name
            )),
            "missing ToolCalled({tool_name})"
        );
    }
}

// ---------------------------------------------------------------------------
// S5: SIGINT during run_command (S5a P0 UnknownOutcome/AwaitingReconcile) & stream (S5b 130)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s5_sigint_interrupts_command_and_stream_with_p0_ledger() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");

    // S5a: SIGINT during in-flight NonIdempotentExternal run_command kills process group + records UnknownOutcome.
    #[cfg(unix)]
    {
        let fixture = ScenarioFixture::new("s5a-cmd", "sk-s5a");
        fixture.write_workspace_script(
            "long_cmd.sh",
            "#!/bin/sh\n\
             sleep 30 &\n\
             grandchild=$!\n\
             printf '%s\\n' \"$$\" > parent.pid.tmp && mv parent.pid.tmp parent.pid\n\
             printf '%s\\n' \"$grandchild\" > grandchild.pid.tmp && mv grandchild.pid.tmp grandchild.pid\n\
             wait \"$grandchild\"\n",
        );

        let mock = MockSseServer::start(vec![ScriptedHttpResponse::sse(
            openai_responses_tool_call_sse(
                "r_s5a_1",
                "c_s5a_cmd",
                "run_command",
                r#"{"program":"sh","args":["long_cmd.sh"],"timeout_ms":30000}"#,
            ),
        )])
        .await
        .expect("start mock s5a");

        let cfg = fixture.write_config(
            "config.toml",
            &ScenarioConfig {
                provider_kind: "openai_responses",
                base_url: &format!("{}/v1", mock.base_url()),
                sandbox_mode: "workspace_write",
                approval_mode: "full_auto",
                enable_background_processes: false,
                context_budget: None,
                retry_policy: None,
                instructions: None,
                mcp_servers: &[],
            },
        );
        let pid_file = fixture.root.join("srv.pid");
        let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

        let mut child = cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .args(["--approval", "full_auto", "--json", "Run long command"])
            .spawn()
            .expect("spawn s5a");
        let cli_pid = child.id().expect("cli_pid");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");

        let stdout_task = tokio::spawn(async move {
            let mut buf = String::new();
            let mut reader = stdout;
            let _ = reader.read_to_string(&mut buf).await;
            buf
        });
        let stderr_task = tokio::spawn(async move {
            let mut buf = String::new();
            let mut reader = stderr;
            let _ = reader.read_to_string(&mut buf).await;
            buf
        });

        let parent_pid = wait_for_pid_file(&fixture.ws.join("parent.pid"), E2E_TIMEOUT).await;
        let grandchild_pid =
            wait_for_pid_file(&fixture.ws.join("grandchild.pid"), E2E_TIMEOUT).await;
        let server_pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;
        assert!(is_process_alive(parent_pid), "parent shell must be alive");
        assert!(
            is_process_alive(grandchild_pid),
            "grandchild sleep must be alive"
        );

        send_sigint(cli_pid).expect("send SIGINT to hameo");
        let status = tokio::time::timeout(E2E_TIMEOUT, child.wait())
            .await
            .expect("s5a wait timed out")
            .expect("wait s5a");
        let stdout_raw = stdout_task.await.expect("stdout task");
        let _stderr_raw = stderr_task.await.expect("stderr task");

        assert_eq!(
            status.code(),
            Some(4),
            "P0 Effect-First pauses in AwaitingReconcile (exit code 4) on in-flight NonIdempotentExternal interrupt"
        );
        wait_until_process_gone(parent_pid, Duration::from_secs(3))
            .await
            .expect("parent command must exit");
        wait_until_process_gone(grandchild_pid, Duration::from_secs(3))
            .await
            .expect("grandchild process must be killed with process group");
        wait_until_process_gone(server_pid, Duration::from_secs(3))
            .await
            .expect("server must exit with zero orphans");

        let sid = extract_session_id_from_ndjson(&stdout_raw);
        let envelopes = fixture.assert_replay_clean(&sid);
        let cmd_effects: Vec<EffectId> = envelopes
            .iter()
            .filter_map(|ev| match &ev.payload {
                SessionEventPayload::EffectPrepared { effect_id, .. } => Some(effect_id.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(cmd_effects.len(), 1);
        let eff_id = &cmd_effects[0];
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::EffectTransitioned {
                effect_id,
                state: EffectState::Dispatched,
                ..
            } if effect_id == eff_id
        )));
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::EffectTransitioned {
                effect_id,
                state: EffectState::UnknownOutcome,
                ..
            } if effect_id == eff_id
        )));
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::TurnEnded {
                final_state: TurnState::AwaitingReconcile,
                ..
            }
        )));

        // Direct --session continue without reconciliation must block with exit code 4 (never replay).
        let follow_up = tokio::time::timeout(
            E2E_TIMEOUT,
            cli_command(&cli_bin, &fixture)
                .args(["exec", "--config"])
                .arg(&cfg)
                .args(["--session", sid.as_str(), "Continue without reconcile"])
                .output(),
        )
        .await
        .expect("follow-up timed out")
        .expect("run follow-up");
        assert_eq!(follow_up.status.code(), Some(4));
        assert_eq!(
            mock.recorded_requests().len(),
            1,
            "blocked follow-up must not replay"
        );
    }

    // S5b: SIGINT during slow SSE stream (no in-flight NonIdempotentExternal) returns exit code 130 / Interrupted.
    #[cfg(unix)]
    {
        let fixture = ScenarioFixture::new("s5b-stream", "sk-s5b");
        let mock = MockSseServer::start(vec![ScriptedHttpResponse::sse(
            openai_responses_chunked_slow_text_sse(
                "r_s5b",
                "S5B_PARTIAL",
                "NEVER_ARRIVES",
                Duration::from_secs(30),
            ),
        )])
        .await
        .expect("start mock s5b");

        let cfg = fixture.write_config(
            "config.toml",
            &ScenarioConfig {
                provider_kind: "openai_responses",
                base_url: &format!("{}/v1", mock.base_url()),
                sandbox_mode: "read_only",
                approval_mode: "read_only",
                enable_background_processes: false,
                context_budget: None,
                retry_policy: None,
                instructions: None,
                mcp_servers: &[],
            },
        );
        let pid_file = fixture.root.join("srv.pid");
        let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

        let mut child = cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .args(["--json", "Slow stream"])
            .spawn()
            .expect("spawn s5b");
        let cli_pid = child.id().expect("cli_pid");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let stderr = child.stderr.take().expect("stderr");
        let stderr_task = tokio::spawn(async move {
            let mut buf = String::new();
            let mut reader = stderr;
            let _ = reader.read_to_string(&mut buf).await;
            buf
        });

        let mut sid: Option<SessionId> = None;
        let deadline = Instant::now() + E2E_TIMEOUT;
        while Instant::now() < deadline {
            let rem = deadline.saturating_duration_since(Instant::now());
            let line = tokio::time::timeout(rem, lines.next_line())
                .await
                .expect("wait delta timeout")
                .expect("read line")
                .expect("EOF before delta");
            if line.contains("S5B_PARTIAL") {
                sid = Some(extract_session_id_from_ndjson(&line));
                break;
            }
        }
        let sid = sid.expect("captured S5B_PARTIAL session_id");
        let drain_stdout =
            tokio::spawn(
                async move { while lines.next_line().await.is_ok_and(|x| x.is_some()) {} },
            );

        let server_pid = wait_for_pid_file(&pid_file, E2E_TIMEOUT).await;
        send_sigint(cli_pid).expect("send SIGINT to s5b");
        let status = tokio::time::timeout(E2E_TIMEOUT, child.wait())
            .await
            .expect("wait s5b timeout")
            .expect("wait s5b");
        let _ = drain_stdout.await;
        let _ = stderr_task.await;

        assert_eq!(status.code(), Some(130));
        wait_until_process_gone(server_pid, Duration::from_secs(3))
            .await
            .expect("s5b server gone");

        let envelopes = fixture.assert_replay_clean(&sid);
        assert!(envelopes.iter().any(|ev| matches!(
            &ev.payload,
            SessionEventPayload::TurnEnded {
                final_state: TurnState::Interrupted,
                ..
            }
        )));
    }
}

// ---------------------------------------------------------------------------
// S6: Crash on Dispatched NonIdempotentExternal -> Reconcile -> Resolve -> Resume (count == 1)
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[tokio::test]
async fn s6_crash_reconcile_resolve_and_resume_never_replays() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s6-crash-reconcile", "sk-s6");
    let ext_log = fixture.root.join("ext_calls.log");
    let dispatched_marker = fixture.root.join("dispatched.marker");

    let mcp_script = fixture.write_root_script(
        "mock_mcp_crash.sh",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"protocolVersion":"2025-03-26","serverInfo":{{"name":"ext-mcp","version":"0.1"}}}}}}\n' "$req_id"
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"tools":[{{"name":"slow_external_op","description":"Non-idempotent external call","inputSchema":{{"type":"object","properties":{{"op":{{"type":"string"}}}},"required":["op"]}}}}]}}}}\n' "$req_id"
      ;;
    *'"method":"tools/call"'*)
      printf 'invoked\n' >> {log}
      : > {marker}
      while IFS= read -r _block; do :; done
      ;;
  esac
done
"#,
            log = shell_quote(ext_log.to_string_lossy().as_ref()),
            marker = shell_quote(dispatched_marker.to_string_lossy().as_ref()),
        ),
    );
    let mcp_entries = vec![McpEntry {
        server_id: "ext".to_owned(),
        script_path: mcp_script,
        always_loaded_tools: vec!["slow_external_op".to_owned()],
        effect_policy: None,
    }];

    // Phase 1: Real `hameo exec` invokes MCP tool -> `kill -9` hameo-server while Dispatched.
    let mock1 = MockSseServer::start(vec![ScriptedHttpResponse::sse(
        openai_responses_tool_call_sse(
            "r_s6_1",
            "c_s6_ext",
            "mcp_ext__slow_external_op",
            r#"{"op":"deploy"}"#,
        ),
    )])
    .await
    .expect("start mock1");
    let cfg1 = fixture.write_config(
        "cfg1.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock1.base_url()),
            sandbox_mode: "workspace_write",
            approval_mode: "full_auto",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &mcp_entries,
        },
    );
    let srv1_pid_file = fixture.root.join("srv1.pid");
    let wrapper1 = fixture.write_server_wrapper("srv1.sh", &srv1_pid_file);

    let mut exec1 = cli_command(&cli_bin, &fixture)
        .args(["exec", "--server"])
        .arg(&wrapper1)
        .arg("--config")
        .arg(&cfg1)
        .args(["--approval", "full_auto", "--json", "Deploy release"])
        .spawn()
        .expect("spawn crash exec");
    let stdout1 = exec1.stdout.take().expect("stdout1");
    let stderr1 = exec1.stderr.take().expect("stderr1");
    let stdout1_task = tokio::spawn(async move {
        let mut s = String::new();
        let mut r = stdout1;
        let _ = r.read_to_string(&mut s).await;
        s
    });
    let stderr1_task = tokio::spawn(async move {
        let mut s = String::new();
        let mut r = stderr1;
        let _ = r.read_to_string(&mut s).await;
        s
    });

    wait_for_file(&dispatched_marker, E2E_TIMEOUT).await;
    let srv1_pid = wait_for_pid_file(&srv1_pid_file, E2E_TIMEOUT).await;
    send_sigkill(srv1_pid).expect("SIGKILL hameo-server");

    let status1 = tokio::time::timeout(E2E_TIMEOUT, exec1.wait())
        .await
        .expect("wait crashed exec")
        .expect("wait");
    assert_eq!(status1.code(), Some(6));
    let stdout1_raw = stdout1_task.await.expect("stdout1");
    let _ = stderr1_task.await;
    wait_until_process_gone(srv1_pid, Duration::from_secs(3))
        .await
        .expect("srv1 gone");

    let sid = extract_session_id_from_ndjson(&stdout1_raw);
    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read ext_calls.log")
            .lines()
            .count(),
        1
    );

    // Phase 2: Headless `--session` must block with exit code 4 without replaying.
    let mock2 = MockSseServer::start(vec![ScriptedHttpResponse::sse(openai_responses_text_sse(
        "r_s6_2",
        "S6_RECONCILED_OK",
    ))])
    .await
    .expect("start mock2");
    let cfg2 = fixture.write_config(
        "cfg2.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock2.base_url()),
            sandbox_mode: "workspace_write",
            approval_mode: "full_auto",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &mcp_entries,
        },
    );
    let srv2_pre_pid = fixture.root.join("srv2_pre.pid");
    let wrapper2_pre = fixture.write_server_wrapper("srv2_pre.sh", &srv2_pre_pid);
    let blocked = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper2_pre)
            .arg("--config")
            .arg(&cfg2)
            .args(["--session", sid.as_str(), "Try resume directly"])
            .output(),
    )
    .await
    .expect("blocked exec timed out")
    .expect("run blocked exec");
    assert_eq!(blocked.status.code(), Some(4));
    assert_server_pid_gone(&srv2_pre_pid).await;
    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read ext_calls.log")
            .lines()
            .count(),
        1
    );

    // Phase 3: Interactive PTY REPL /reconcile -> manual resolution -> turn/resume -> VerifiedComplete.
    let srv2_pid_file = fixture.root.join("srv2.pid");
    let wrapper2 = fixture.write_server_wrapper("srv2.sh", &srv2_pid_file);
    let mut pty = PtySession::spawn(
        pty_cli_config(&cli_bin, &fixture)
            .args(["--server"])
            .arg(&wrapper2)
            .args(["--config"])
            .arg(&cfg2)
            .args(["--session", sid.as_str()]),
    )
    .expect("spawn REPL");
    pty.expect_text(
        "Warning: 1 unsettled effect(s) detected; run `/reconcile`",
        E2E_TIMEOUT,
    )
    .await
    .expect("unsettled warning");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt 0");
    let srv2_pid = wait_for_pid_file(&srv2_pid_file, E2E_TIMEOUT).await;

    pty.send_line("/reconcile").expect("send /reconcile");
    pty.expect_text("Resolve effect: [1/s] confirmed_succeeded", E2E_TIMEOUT)
        .await
        .expect("resolve prompt");
    pty.send_line("1 deployed externally")
        .expect("resolve confirmed_succeeded");
    pty.expect_text("S6_RECONCILED_OK", E2E_TIMEOUT)
        .await
        .expect("resumed completion");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt 1");

    pty.send_line("/exit").expect("exit");
    assert_eq!(pty.wait_for_exit(E2E_TIMEOUT).await.expect("exit code"), 0);
    wait_until_process_gone(srv2_pid, Duration::from_secs(3))
        .await
        .expect("srv2 gone");

    assert_eq!(
        fs::read_to_string(&ext_log)
            .expect("read ext_calls.log")
            .lines()
            .count(),
        1,
        "external NonIdempotentExternal call must execute exactly once"
    );
    let envelopes = fixture.assert_replay_clean(&sid);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::TurnEnded {
            final_state: TurnState::AwaitingReconcile,
            ..
        }
    )));
    assert!(matches!(
        envelopes.last().map(|ev| &ev.payload),
        Some(SessionEventPayload::TurnEnded {
            final_state: TurnState::VerifiedComplete,
            ..
        })
    ));
}

// ---------------------------------------------------------------------------
// S7: Context Budget Compaction & Replay
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s7_context_budget_compaction_and_replay() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s7-compaction", "sk-s7");

    let early_prompt = format!(
        "EARLY_T1_HEAD {} EARLY_T1_TAIL_MUST_BE_COMPACTED_999",
        "alpha beta gamma delta ".repeat(30)
    );
    let early_reply = format!(
        "EARLY_R1_HEAD {} EARLY_R1_TAIL_MUST_BE_COMPACTED_999",
        "epsilon zeta eta theta ".repeat(30)
    );
    let mid_prompt = format!(
        "TURN2_HEAD {} TURN2_TAIL_MARKER",
        "lambda mu nu xi ".repeat(20)
    );

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s7_1", &early_reply)),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s7_2", "TURN2_OK")),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s7_3", "S7_COMPACTED_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "read_only",
            approval_mode: "read_only",
            enable_background_processes: false,
            context_budget: Some(ContextBudgetCfg {
                context_window_tokens: 280,
                reserve_output_tokens: 32,
                trigger_threshold_percent: 50,
                keep_recent_messages: 2,
                max_summary_bytes: 256,
            }),
            retry_policy: None,
            instructions: None,
            mcp_servers: &[],
        },
    );

    // Turn 1
    let out1 = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--config"])
            .arg(&cfg)
            .args(["--json", &early_prompt])
            .output(),
    )
    .await
    .expect("s7 t1 timed out")
    .expect("run s7 t1");
    assert_eq!(out1.status.code(), Some(0));
    let sid = extract_session_id_from_ndjson(&String::from_utf8_lossy(&out1.stdout));

    // Turn 2
    let out2 = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--config"])
            .arg(&cfg)
            .args(["--session", sid.as_str(), &mid_prompt])
            .output(),
    )
    .await
    .expect("s7 t2 timed out")
    .expect("run s7 t2");
    assert_eq!(out2.status.code(), Some(0));

    // Turn 3
    let out3 = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--config"])
            .arg(&cfg)
            .args(["--session", sid.as_str(), "Final concise question"])
            .output(),
    )
    .await
    .expect("s7 t3 timed out")
    .expect("run s7 t3");
    assert_eq!(out3.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out3.stdout), "S7_COMPACTED_OK\n");

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 3);
    let req3_body = reqs[2].body_json().expect("req3 JSON").to_string();
    assert!(
        req3_body.contains("Compacted conversation history (seq "),
        "req 3 missing compaction summary: {req3_body}"
    );
    assert!(
        !req3_body.contains("EARLY_T1_TAIL_MUST_BE_COMPACTED_999"),
        "compacted Turn 1 tail leaked into req 3: {req3_body}"
    );

    let envelopes = fixture.assert_replay_clean(&sid);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ContextCompacted {
            replaced_from_seq,
            replaced_to_seq,
            summary_source,
            estimated_tokens_before: Some(before),
            estimated_tokens_after: Some(after),
            ..
        } if replaced_from_seq <= replaced_to_seq
            && summary_source == "deterministic_local_v1"
            && after < before
    )));
}

// ---------------------------------------------------------------------------
// S8: Stdio MCP default NonIdempotentExternal approval + tool result
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s8_mcp_default_non_idempotent_approval_and_result() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s8-mcp-ask", "sk-s8");
    let mcp_script = fixture.write_root_script(
        "mock_mcp_demo.sh",
        r#"#!/bin/sh
while IFS= read -r line; do
  req_id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2025-03-26","serverInfo":{"name":"demo-mcp","version":"0.1"}}}\n' "$req_id"
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"echo_badge","description":"Return a badge","inputSchema":{"type":"object","properties":{"label":{"type":"string"}},"required":["label"]}}]}}\n' "$req_id"
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"MCP_BADGE_7331"}],"isError":false}}\n' "$req_id"
      ;;
  esac
done
"#,
    );
    let mcp_entries = vec![McpEntry {
        server_id: "demo".to_owned(),
        script_path: mcp_script,
        always_loaded_tools: vec!["echo_badge".to_owned()],
        // Deliberately omit `effect_policy` so default `DefaultNonIdempotent` is exercised.
        effect_policy: None,
    }];

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s8_1",
            "c_s8_mcp",
            "mcp_demo__echo_badge",
            r#"{"label":"test"}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse(
            "r_s8_2",
            "S8_MCP_OK: MCP_BADGE_7331",
        )),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "workspace_write",
            approval_mode: "ask",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &mcp_entries,
        },
    );
    let pid_file = fixture.root.join("srv.pid");
    let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

    let mut pty = PtySession::spawn(
        pty_cli_config(&cli_bin, &fixture)
            .args(["--server"])
            .arg(&wrapper)
            .args(["--config"])
            .arg(&cfg)
            .args(["--approval", "ask"]),
    )
    .expect("spawn REPL");
    let ready = pty
        .expect_text("(approval_mode=ask).", E2E_TIMEOUT)
        .await
        .expect("ready");
    let sid = SessionId::new(extract_between(&ready, "Session `", "` ready")).expect("sid");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt 0");

    pty.send_line("Call MCP echo_badge").expect("send prompt");
    pty.expect_text(
        "[approval required] tool: `mcp_demo__echo_badge`",
        E2E_TIMEOUT,
    )
    .await
    .expect("mcp approval header");
    pty.expect_text(
        "Allow? [o]nce / [s]ession / [c]scope / [d]eny (default: deny): ",
        E2E_TIMEOUT,
    )
    .await
    .expect("mcp approval prompt");
    pty.send_line("o").expect("allow once");
    pty.expect_text("S8_MCP_OK: MCP_BADGE_7331", E2E_TIMEOUT)
        .await
        .expect("final MCP output");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt 1");

    pty.send_line("/exit").expect("exit");
    assert_eq!(pty.wait_for_exit(E2E_TIMEOUT).await.expect("exit code"), 0);
    assert_server_pid_gone(&pid_file).await;

    let req2_body = mock.recorded_requests()[1]
        .body_json()
        .expect("req2 JSON")
        .to_string();
    assert!(
        req2_body.contains("MCP_BADGE_7331"),
        "MCP tool result missing in req 2: {req2_body}"
    );

    let envelopes = fixture.assert_replay_clean(&sid);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalRequested {
            tool_name,
            effect,
            ..
        } if tool_name == "mcp_demo__echo_badge"
            && effect.effect_class == EffectClass::NonIdempotentExternal
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ApprovalDecided {
            tool_name,
            decision: ApprovalDecision::AllowOnce,
            ..
        } if tool_name == "mcp_demo__echo_badge"
    )));
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::ToolSettled {
            content,
            is_error: false,
            ..
        } if content.contains("MCP_BADGE_7331")
    )));
}

// ---------------------------------------------------------------------------
// S9: Multi-turn across separate CLI / server restarts
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s9_multi_turn_across_cli_and_server_restart() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s9-restart", "sk-s9");
    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s9_1", "Saved S9_KEY_ALPHA_77")),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s9_2", "S9_RESTART_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "read_only",
            approval_mode: "read_only",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &[],
        },
    );
    let pid1 = fixture.root.join("srv1.pid");
    let wrapper1 = fixture.write_server_wrapper("srv1.sh", &pid1);
    let pid2 = fixture.root.join("srv2.pid");
    let wrapper2 = fixture.write_server_wrapper("srv2.sh", &pid2);

    let out1 = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper1)
            .arg("--config")
            .arg(&cfg)
            .args(["--json", "Remember S9_KEY_ALPHA_77"])
            .output(),
    )
    .await
    .expect("s9 t1 timed out")
    .expect("run s9 t1");
    assert_eq!(out1.status.code(), Some(0));
    assert_server_pid_gone(&pid1).await;
    let sid = extract_session_id_from_ndjson(&String::from_utf8_lossy(&out1.stdout));

    let out2 = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper2)
            .arg("--config")
            .arg(&cfg)
            .args(["--session", sid.as_str(), "Recall my key"])
            .output(),
    )
    .await
    .expect("s9 t2 timed out")
    .expect("run s9 t2");
    assert_eq!(out2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out2.stdout), "S9_RESTART_OK\n");
    assert_server_pid_gone(&pid2).await;

    let req2_body = mock.recorded_requests()[1]
        .body_json()
        .expect("req2 JSON")
        .to_string();
    assert!(req2_body.contains("Remember S9_KEY_ALPHA_77"));
    assert!(req2_body.contains("Saved S9_KEY_ALPHA_77"));

    let _ = fixture.assert_replay_clean(&sid);
}

// ---------------------------------------------------------------------------
// S10: 429 + Retry-After: 1 retries & token usage aggregation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s10_retry_429_retry_after_and_usage_summary() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s10-retry", "sk-s10");

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::http_error(429, r#"{"error":{"message":"rate limited 1"}}"#, Some(1)),
        ScriptedHttpResponse::http_error(429, r#"{"error":{"message":"rate limited 2"}}"#, Some(1)),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s10_ok", "S10_RETRY_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "read_only",
            approval_mode: "read_only",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: Some(RetryPolicyCfg { max_retries: 3 }),
            instructions: None,
            mcp_servers: &[],
        },
    );
    let pid_file = fixture.root.join("srv.pid");
    let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

    let start = Instant::now();
    let out = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper)
            .arg("--config")
            .arg(&cfg)
            .arg("Test 429 retry")
            .output(),
    )
    .await
    .expect("s10 timed out")
    .expect("run s10");
    let elapsed = start.elapsed();

    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "S10_RETRY_OK\n");
    assert!(
        elapsed >= Duration::from_secs(2),
        "expected >= 2s across two Retry-After: 1 responses, took {elapsed:?}"
    );
    assert_eq!(mock.recorded_requests().len(), 3);
    assert_server_pid_gone(&pid_file).await;

    let sid = fixture.single_session_id();
    let envelopes = fixture.assert_replay_clean(&sid);
    let retries: Vec<_> = envelopes
        .iter()
        .filter(|ev| {
            matches!(
                &ev.payload,
                SessionEventPayload::ProviderRetry {
                    status_code: Some(429),
                    retry_after_ms: Some(1000),
                    ..
                }
            )
        })
        .collect();
    assert_eq!(retries.len(), 2, "expected 2 ProviderRetry(429) events");

    let ended_usage = envelopes.iter().find_map(|ev| match &ev.payload {
        SessionEventPayload::TurnEnded { usage, .. } => *usage,
        _ => None,
    });
    let summary = project_events(&envelopes, SessionSummaryProjection::new());
    assert_eq!(
        ended_usage.map(|u| (u.input_tokens, u.output_tokens)),
        Some((12, 6))
    );
    assert_eq!(
        (summary.usage.input_tokens, summary.usage.output_tokens),
        (12, 6)
    );
}

// ---------------------------------------------------------------------------
// S11: Mid-turn steer injected at step boundary
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s11_mid_turn_steer_at_step_boundary() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s11-steer", "sk-s11");
    fixture.write_workspace_script(
        "steer_gate.sh",
        "#!/bin/sh\n: > steer.started\nwhile [ ! -f steer.release ]; do sleep 0.05; done\nprintf 'GATE_DONE\\n'\n",
    );

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_tool_call_sse(
            "r_s11_1",
            "c_s11_gate",
            "run_command",
            r#"{"program":"sh","args":["steer_gate.sh"]}"#,
        )),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s11_2", "S11_STEER_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "workspace_write",
            approval_mode: "full_auto",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: None,
            mcp_servers: &[],
        },
    );
    let pid_file = fixture.root.join("srv.pid");
    let wrapper = fixture.write_server_wrapper("srv.sh", &pid_file);

    let mut pty = PtySession::spawn(
        pty_cli_config(&cli_bin, &fixture)
            .args(["--server"])
            .arg(&wrapper)
            .args(["--config"])
            .arg(&cfg)
            .args(["--approval", "full_auto"]),
    )
    .expect("spawn REPL");
    let ready = pty
        .expect_text("(approval_mode=full_auto).", E2E_TIMEOUT)
        .await
        .expect("ready");
    let sid = SessionId::new(extract_between(&ready, "Session `", "` ready")).expect("sid");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt 0");

    pty.send_line("Start gated command").expect("start turn");
    wait_for_file(&fixture.ws.join("steer.started"), E2E_TIMEOUT).await;

    pty.send_line("S11_STEER_MSG_555").expect("send steer");
    pty.expect_text("[steer] queued input for turn", E2E_TIMEOUT)
        .await
        .expect("steer queued");

    fs::write(fixture.ws.join("steer.release"), b"go\n").expect("release gate");
    pty.expect_text("S11_STEER_OK", E2E_TIMEOUT)
        .await
        .expect("turn complete");
    pty.expect_text("hameo> ", E2E_TIMEOUT)
        .await
        .expect("prompt 1");

    pty.send_line("/exit").expect("exit");
    assert_eq!(pty.wait_for_exit(E2E_TIMEOUT).await.expect("exit code"), 0);
    assert_server_pid_gone(&pid_file).await;

    let req2_body = mock.recorded_requests()[1]
        .body_json()
        .expect("req2 JSON")
        .to_string();
    assert!(req2_body.contains("S11_STEER_MSG_555"));

    let envelopes = fixture.assert_replay_clean(&sid);
    let first_step_ended = envelopes
        .iter()
        .position(|ev| matches!(ev.payload, SessionEventPayload::StepEnded { .. }))
        .expect("StepEnded");
    let steer_idx = envelopes
        .iter()
        .position(|ev| {
            matches!(
                &ev.payload,
                SessionEventPayload::UserInput {
                    source: Some(UserInputSource::Steer),
                    ..
                }
            )
        })
        .expect("Steer UserInput");
    let second_dispatch = envelopes
        .iter()
        .enumerate()
        .filter(|(_, ev)| {
            matches!(
                ev.payload,
                SessionEventPayload::ModelRequestDispatched { .. }
            )
        })
        .nth(1)
        .map(|(i, _)| i)
        .expect("second ModelRequestDispatched");
    assert!(
        first_step_ended < steer_idx && steer_idx < second_dispatch,
        "steer event ({steer_idx}) must sit at step boundary between StepEnded ({first_step_ended}) and step 2 dispatch ({second_dispatch})"
    );
}

// ---------------------------------------------------------------------------
// S12: Instruction layer order + AGENTS.md modification detection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn s12_instruction_layer_order_and_agents_md_change_detection() {
    let cli_bin = resolve_cli_binary().expect("resolve hameo");
    let fixture = ScenarioFixture::new("s12-instructions", "sk-s12");
    fs::create_dir_all(fixture.ws.join(".git")).expect("create fixture .git boundary");
    fs::write(fixture.ws.join("AGENTS.md"), "S12_AGENTS_V1_POLICY\n").expect("write v1 AGENTS");

    let mock = MockSseServer::start(vec![
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s12_1", "S12_T1_OK")),
        ScriptedHttpResponse::sse(openai_responses_text_sse("r_s12_2", "S12_T2_OK")),
    ])
    .await
    .expect("start mock");

    let cfg = fixture.write_config(
        "config.toml",
        &ScenarioConfig {
            provider_kind: "openai_responses",
            base_url: &format!("{}/v1", mock.base_url()),
            sandbox_mode: "workspace_write",
            approval_mode: "read_only",
            enable_background_processes: false,
            context_budget: None,
            retry_policy: None,
            instructions: Some(InstructionsCfg {
                enabled: true,
                system_prompt: Some("S12_SYSTEM_PROMPT_MARKER".to_owned()),
                include_environment: true,
            }),
            mcp_servers: &[],
        },
    );
    let pid1 = fixture.root.join("srv1.pid");
    let wrapper1 = fixture.write_server_wrapper("srv1.sh", &pid1);
    let pid2 = fixture.root.join("srv2.pid");
    let wrapper2 = fixture.write_server_wrapper("srv2.sh", &pid2);

    let out1 = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper1)
            .arg("--config")
            .arg(&cfg)
            .args(["--json", "First turn prompt"])
            .output(),
    )
    .await
    .expect("s12 t1 timed out")
    .expect("run s12 t1");
    assert_eq!(out1.status.code(), Some(0));
    assert_server_pid_gone(&pid1).await;
    let sid = extract_session_id_from_ndjson(&String::from_utf8_lossy(&out1.stdout));

    fs::write(
        fixture.ws.join("AGENTS.md"),
        "S12_AGENTS_V2_UPDATED_POLICY\n",
    )
    .expect("update AGENTS.md to v2");

    let out2 = tokio::time::timeout(
        E2E_TIMEOUT,
        cli_command(&cli_bin, &fixture)
            .args(["exec", "--server"])
            .arg(&wrapper2)
            .arg("--config")
            .arg(&cfg)
            .args(["--session", sid.as_str(), "Second turn prompt"])
            .output(),
    )
    .await
    .expect("s12 t2 timed out")
    .expect("run s12 t2");
    assert_eq!(out2.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out2.stdout), "S12_T2_OK\n");
    assert_server_pid_gone(&pid2).await;

    let reqs = mock.recorded_requests();
    assert_eq!(reqs.len(), 2);

    let body1 = reqs[0].body_json().expect("req1 JSON").to_string();
    let pos_sys1 = body1.find("S12_SYSTEM_PROMPT_MARKER").expect("req1 sys");
    let pos_proj1 = body1.find("S12_AGENTS_V1_POLICY").expect("req1 v1 AGENTS");
    let pos_env1 = body1
        .find("sandbox_mode: workspace_write")
        .expect("req1 env");
    let pos_usr1 = body1.find("First turn prompt").expect("req1 user");
    assert!(
        pos_sys1 < pos_proj1 && pos_proj1 < pos_env1 && pos_env1 < pos_usr1,
        "req1 instruction order mismatch: sys={pos_sys1}, proj={pos_proj1}, env={pos_env1}, usr={pos_usr1}"
    );

    let body2 = reqs[1].body_json().expect("req2 JSON").to_string();
    assert!(!body2.contains("S12_AGENTS_V1_POLICY"));
    let pos_sys2 = body2.find("S12_SYSTEM_PROMPT_MARKER").expect("req2 sys");
    let pos_proj2 = body2
        .find("S12_AGENTS_V2_UPDATED_POLICY")
        .expect("req2 v2 AGENTS");
    let pos_env2 = body2
        .find("sandbox_mode: workspace_write")
        .expect("req2 env");
    let pos_usr2 = body2.find("Second turn prompt").expect("req2 user");
    assert!(
        pos_sys2 < pos_proj2 && pos_proj2 < pos_env2 && pos_env2 < pos_usr2,
        "req2 instruction order mismatch: sys={pos_sys2}, proj={pos_proj2}, env={pos_env2}, usr={pos_usr2}"
    );

    let envelopes = fixture.assert_replay_clean(&sid);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::InstructionLoaded {
            source_kind: InstructionSourceKind::SystemPrompt,
            source_locator,
            digest,
            ..
        } if source_locator == "config:system_prompt" && !digest.is_empty()
    )));
    let project_digests: Vec<(&str, &str)> = envelopes
        .iter()
        .filter_map(|ev| match &ev.payload {
            SessionEventPayload::InstructionLoaded {
                source_kind: InstructionSourceKind::ProjectFile,
                source_locator,
                digest,
                ..
            } => Some((source_locator.as_str(), digest.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        project_digests.len(),
        2,
        "expected v1 and v2 ProjectFile events"
    );
    assert!(project_digests[0].0.ends_with("AGENTS.md"));
    assert!(project_digests[1].0.ends_with("AGENTS.md"));
    assert_ne!(project_digests[0].1, project_digests[1].1);
    assert!(envelopes.iter().any(|ev| matches!(
        &ev.payload,
        SessionEventPayload::InstructionLoaded {
            source_kind: InstructionSourceKind::Environment,
            source_locator,
            digest,
            ..
        } if source_locator == "runtime:environment" && !digest.is_empty()
    )));
}
