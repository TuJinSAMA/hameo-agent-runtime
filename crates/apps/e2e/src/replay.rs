//! Shared session log parsing, deterministic replay verification, and secret redaction
//! assertions used by Gate C5 offline scenarios and Gate C6 live acceptance checks.

use std::fs;
use std::path::Path;
use std::path::PathBuf;

use hameo_context::AcceptEligibleCurator;
use hameo_context::LinearContextAssembler;
use hameo_eval::DeterministicReplayChecker;
use hameo_eval::EvalError;
use hameo_eval::ReplayCheckResult;
use hameo_eval::ReplayDiscrepancy;
use hameo_session::SessionEventEnvelope;
use serde_json::Value;
use thiserror::Error;

/// Error returned when loading, replaying, or auditing a `session.v1.jsonl` trace.
#[derive(Debug, Error)]
pub enum ReplayHarnessError {
    #[error("failed reading `{path}`: {source}")]
    Io {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("session log `{0}` is empty (missing JSONL header line)")]
    MissingHeader(PathBuf),

    #[error("invalid session header in `{path}`: {detail}")]
    InvalidHeader { path: PathBuf, detail: String },

    #[error("invalid event line {line} in `{path}`: {source}")]
    InvalidEventLine {
        path: PathBuf,
        line: usize,
        source: serde_json::Error,
    },

    #[error(transparent)]
    Eval(#[from] EvalError),

    #[error("replay check verified zero model requests (`ModelRequestDispatched` missing)")]
    NoModelRequestsChecked,

    #[error("deterministic replay diverged across {} step(s): {discrepancies:?}", discrepancies.len())]
    ReplayDiverged {
        discrepancies: Vec<ReplayDiscrepancy>,
    },

    #[error("secret material leaked in `{path}`")]
    SecretLeaked { path: PathBuf },
}

/// Reads and validates a `session.v1.jsonl` file, returning its persisted event envelopes.
///
/// # Errors
/// Returns [`ReplayHarnessError`] if the file cannot be read, lacks a valid `hameo-session-jsonl`
/// v1 header, or contains malformed event lines.
pub fn read_session_jsonl_envelopes(
    path: &Path,
) -> Result<Vec<SessionEventEnvelope>, ReplayHarnessError> {
    let raw = fs::read_to_string(path).map_err(|source| ReplayHarnessError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let mut lines = raw.lines().filter(|line| !line.trim().is_empty());
    let Some(header_line) = lines.next() else {
        return Err(ReplayHarnessError::MissingHeader(path.to_path_buf()));
    };
    let header: Value =
        serde_json::from_str(header_line).map_err(|err| ReplayHarnessError::InvalidHeader {
            path: path.to_path_buf(),
            detail: err.to_string(),
        })?;
    if header.get("format").and_then(Value::as_str) != Some("hameo-session-jsonl")
        || header.get("version").and_then(Value::as_u64) != Some(1)
    {
        return Err(ReplayHarnessError::InvalidHeader {
            path: path.to_path_buf(),
            detail: format!("unexpected format/version header: {header}"),
        });
    }

    let mut envelopes = Vec::new();
    for (idx, line) in lines.enumerate() {
        let envelope = serde_json::from_str::<SessionEventEnvelope>(line).map_err(|source| {
            ReplayHarnessError::InvalidEventLine {
                path: path.to_path_buf(),
                line: idx + 2,
                source,
            }
        })?;
        envelopes.push(envelope);
    }
    Ok(envelopes)
}

/// Verifies deterministic request reconstruction across every `ModelRequestDispatched` event
/// in `events`.
///
/// # Errors
/// Returns [`ReplayHarnessError`] if no model requests were dispatched, context assembly fails,
/// or any reconstructed request diverges from its logged dispatch header.
pub fn verify_session_replay(
    events: &[SessionEventEnvelope],
) -> Result<ReplayCheckResult, ReplayHarnessError> {
    let report = DeterministicReplayChecker.verify_requests(
        events,
        &LinearContextAssembler,
        &AcceptEligibleCurator,
    )?;
    if report.steps_checked == 0 {
        return Err(ReplayHarnessError::NoModelRequestsChecked);
    }
    if !report.is_clean() {
        return Err(ReplayHarnessError::ReplayDiverged {
            discrepancies: report.discrepancies,
        });
    }
    Ok(report)
}

/// Convenience helper loading `path` and verifying deterministic replay in one call.
///
/// # Errors
/// Returns [`ReplayHarnessError`] if parsing or replay verification fails.
pub fn verify_session_jsonl_replay(
    path: &Path,
) -> Result<(Vec<SessionEventEnvelope>, ReplayCheckResult), ReplayHarnessError> {
    let events = read_session_jsonl_envelopes(path)?;
    let report = verify_session_replay(&events)?;
    Ok((events, report))
}

/// Scans all existing files in `paths` to ensure `secret` does not appear anywhere on disk.
///
/// # Errors
/// Returns [`ReplayHarnessError::SecretLeaked`] if any file contains `secret`, or
/// [`ReplayHarnessError::Io`] if an existing file cannot be read.
pub fn assert_no_secret_leaked(secret: &str, paths: &[&Path]) -> Result<(), ReplayHarnessError> {
    if secret.is_empty() {
        return Ok(());
    }
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let text = fs::read_to_string(path).map_err(|source| ReplayHarnessError::Io {
            path: (*path).to_path_buf(),
            source,
        })?;
        if text.contains(secret) {
            return Err(ReplayHarnessError::SecretLeaked {
                path: (*path).to_path_buf(),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used)]

    use std::env;
    use std::fs;
    use std::path::PathBuf;

    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::TurnId;
    use serde_json::json;

    use super::ReplayHarnessError;
    use super::assert_no_secret_leaked;
    use super::verify_session_jsonl_replay;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let dir =
                env::temp_dir().join(format!("hameo-replay-{label}-{}", SessionId::generate()));
            fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_sample_jsonl(path: &std::path::Path, sid: &SessionId, message_count: usize) {
        let turn_id = TurnId::generate();
        let step_id = StepId::generate();
        let lines = [
            json!({
                "format": "hameo-session-jsonl",
                "version": 1,
                "session_id": sid.as_str(),
            })
            .to_string(),
            json!({
                "seq": 0,
                "timestamp_ms": 1,
                "schema_version": 1,
                "visibility": "model_eligible",
                "ignorable": false,
                "payload": {
                    "type": "user_input",
                    "message": {
                        "role": "user",
                        "parts": [{ "kind": "text", "text": "hello" }]
                    }
                }
            })
            .to_string(),
            json!({
                "seq": 1,
                "timestamp_ms": 2,
                "schema_version": 1,
                "visibility": "audit_only",
                "ignorable": false,
                "payload": {
                    "type": "model_request_dispatched",
                    "turn_id": turn_id.as_str(),
                    "step_id": step_id.as_str(),
                    "call_spec": {
                        "provider_id": "mock",
                        "protocol_family": "open_ai_responses",
                        "model": "mock-model",
                        "max_output_tokens": 1024
                    },
                    "message_count": message_count,
                    "tool_names": [],
                    "cross_model_reasoning": "drop",
                    "reasoning_message_count": 0
                }
            })
            .to_string(),
        ];
        fs::write(path, format!("{}\n", lines.join("\n"))).expect("write jsonl");
    }

    #[test]
    fn verifies_clean_jsonl_rejects_drift_and_detects_secret_leaks() {
        let dir = TempDir::new("unit");
        let sid = SessionId::generate();
        let clean_path = dir.0.join("clean.v1.jsonl");
        write_sample_jsonl(&clean_path, &sid, 1);

        let (events, report) = verify_session_jsonl_replay(&clean_path).expect("clean replay");
        assert_eq!(events.len(), 2);
        assert_eq!(report.steps_checked, 1);

        let drifted_path = dir.0.join("drifted.v1.jsonl");
        write_sample_jsonl(&drifted_path, &sid, 2);
        let err = verify_session_jsonl_replay(&drifted_path).expect_err("drift must fail");
        assert!(matches!(err, ReplayHarnessError::ReplayDiverged { .. }));

        let bad_header = dir.0.join("empty.v1.jsonl");
        fs::write(&bad_header, "").expect("write empty");
        assert!(matches!(
            verify_session_jsonl_replay(&bad_header),
            Err(ReplayHarnessError::MissingHeader(_))
        ));

        assert_no_secret_leaked("sk-never-appears", &[clean_path.as_path()]).expect("no leak");
        let leak_file = dir.0.join("leak.log");
        fs::write(
            &leak_file,
            "header Authorization: Bearer sk-secret-canary\n",
        )
        .expect("leak");
        assert!(matches!(
            assert_no_secret_leaked("sk-secret-canary", &[leak_file.as_path()]),
            Err(ReplayHarnessError::SecretLeaked { .. })
        ));
    }
}
