use std::fs;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::Path;
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

use hameo_tools::CapabilityError;
use hameo_tools::EvidenceRef;
use hameo_tools::ToolCallContext;
use hameo_tools::sha256_digest;

static NEXT_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Persists pre-redacted oversized tool outputs atomically on local disk and emits
/// addressable [`EvidenceRef`] pointers.
#[derive(Clone, Debug)]
pub struct LocalArtifactSpiller {
    spill_dir: PathBuf,
}

impl LocalArtifactSpiller {
    /// Validates or creates `spill_dir` and anchors spilled artifacts to its canonical path.
    ///
    /// # Errors
    /// Returns [`CapabilityError::InvalidPath`] if `spill_dir` cannot be created, canonicalized,
    /// or is not a directory.
    pub fn new(spill_dir: impl Into<PathBuf>) -> Result<Self, CapabilityError> {
        let raw = spill_dir.into();
        fs::create_dir_all(&raw).map_err(|err| {
            CapabilityError::InvalidPath(format!(
                "cannot create spill directory `{}`: {err}",
                raw.display()
            ))
        })?;
        let canonical = fs::canonicalize(&raw).map_err(|err| {
            CapabilityError::InvalidPath(format!(
                "cannot canonicalize spill directory `{}`: {err}",
                raw.display()
            ))
        })?;
        if !canonical.is_dir() {
            return Err(CapabilityError::InvalidPath(format!(
                "spill path `{}` is not a directory",
                canonical.display()
            )));
        }
        Ok(Self {
            spill_dir: canonical,
        })
    }

    #[must_use]
    pub(crate) const fn from_canonical_dir(spill_dir: PathBuf) -> Self {
        Self { spill_dir }
    }

    /// Returns the canonical root directory where spilled artifacts reside.
    #[must_use]
    pub fn spill_dir(&self) -> &Path {
        &self.spill_dir
    }

    /// Writes UTF-8 `content` atomically into `<spill_dir>/<session>/<call>-part<idx>-<hash>.txt`
    /// with owner-only (`0600`) Unix permissions and returns an [`EvidenceRef`].
    ///
    /// Callers must scrub secrets before calling this method when secret redaction is required;
    /// `redacted` propagates directly to [`EvidenceRef::redacted`].
    ///
    /// # Errors
    /// Returns [`CapabilityError`] if directory creation, temp write, permission assignment,
    /// or atomic rename fails.
    pub fn spill_text(
        &self,
        ctx: &ToolCallContext,
        part_index: usize,
        content: &str,
        redacted: bool,
    ) -> Result<EvidenceRef, CapabilityError> {
        let safe_session = sanitize_filename_segment(ctx.session_id.as_str());
        let safe_call = sanitize_filename_segment(ctx.call_id.as_str());
        let session_dir = self.spill_dir.join(&safe_session);
        fs::create_dir_all(&session_dir).map_err(|err| {
            CapabilityError::ExecutionFailed(format!(
                "failed creating spill session directory `{}`: {err}",
                session_dir.display()
            ))
        })?;

        let digest = sha256_digest(content.as_bytes());
        let short_hash = digest
            .strip_prefix("sha256:")
            .and_then(|hex| hex.get(..12))
            .unwrap_or("digest");

        let final_name = format!("{safe_call}-part{part_index}-{short_hash}.txt");
        let final_path = session_dir.join(&final_name);
        let temp_seq = NEXT_TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp_path = session_dir.join(format!(".tmp-{final_name}.{temp_seq}"));

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
        }

        let mut file = opts.open(&temp_path).map_err(|err| {
            CapabilityError::ExecutionFailed(format!(
                "failed creating temp spill file `{}`: {err}",
                temp_path.display()
            ))
        })?;
        file.write_all(content.as_bytes()).map_err(|err| {
            CapabilityError::ExecutionFailed(format!(
                "failed writing temp spill file `{}`: {err}",
                temp_path.display()
            ))
        })?;
        file.sync_all().map_err(|err| {
            CapabilityError::ExecutionFailed(format!(
                "failed syncing temp spill file `{}`: {err}",
                temp_path.display()
            ))
        })?;
        drop(file);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600)).map_err(|err| {
                CapabilityError::ExecutionFailed(format!(
                    "failed setting permissions on spill file `{}`: {err}",
                    temp_path.display()
                ))
            })?;
        }

        fs::rename(&temp_path, &final_path).map_err(|err| {
            CapabilityError::ExecutionFailed(format!(
                "failed finalizing spill file `{}`: {err}",
                final_path.display()
            ))
        })?;

        let byte_len = u64::try_from(content.len()).unwrap_or(u64::MAX);
        Ok(EvidenceRef {
            digest,
            locator: final_path.to_string_lossy().into_owned(),
            media_type: "text/plain".to_owned(),
            redacted,
            byte_len: Some(byte_len),
        })
    }
}

fn sanitize_filename_segment(raw: &str) -> String {
    let mut sanitized = String::with_capacity(raw.len().min(48));
    let mut altered = raw.is_empty();
    for ch in raw.chars() {
        if sanitized.len() >= 48 {
            altered = true;
            break;
        }
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            sanitized.push(ch);
        } else {
            altered = true;
            sanitized.push('_');
        }
    }
    if altered {
        let digest = sha256_digest(raw.as_bytes());
        let suffix = digest
            .strip_prefix("sha256:")
            .and_then(|hex| hex.get(..8))
            .unwrap_or("00000000");
        if sanitized.is_empty() {
            format!("item-{suffix}")
        } else {
            format!("{sanitized}-{suffix}")
        }
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use hameo_protocol::SessionId;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_tools::ToolCallContext;
    use hameo_tools::sha256_digest;

    use super::LocalArtifactSpiller;

    #[test]
    fn spills_text_atomically_with_digest_permissions_and_path_confinement() {
        let spill_root =
            std::env::temp_dir().join(format!("hameo-spill-{}", SessionId::generate()));
        let spiller = LocalArtifactSpiller::new(&spill_root).expect("create spiller");

        let adversarial_ctx = ToolCallContext {
            session_id: SessionId::new("sess/../escape").expect("session"),
            turn_id: TurnId::generate(),
            step_id: StepId::generate(),
            call_id: ToolCallId::new("../../etc/passwd").expect("call_id"),
            idempotency_key: None,
        };
        let payload = "spilled payload line 1\nspilled payload line 2\n";
        let ev = spiller
            .spill_text(&adversarial_ctx, 0, payload, true)
            .expect("spill text");

        assert_eq!(ev.media_type, "text/plain");
        assert!(ev.redacted);
        assert_eq!(
            ev.byte_len,
            Some(u64::try_from(payload.len()).expect("len"))
        );
        assert_eq!(ev.digest, sha256_digest(payload.as_bytes()));

        let locator_path = Path::new(&ev.locator);
        assert!(locator_path.starts_with(spiller.spill_dir()));
        assert!(!ev.locator.contains(".."));
        assert_eq!(
            fs::read_to_string(locator_path).expect("read spilled file"),
            payload
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(locator_path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        let _ = fs::remove_dir_all(&spill_root);
    }
}
