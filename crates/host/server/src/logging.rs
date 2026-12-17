use std::fmt;
use std::io;
use std::io::Write;
use std::str::FromStr;

use hameo_host_local::RedactedSecrets;
use serde::Deserialize;
use serde::Serialize;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;
use tracing_subscriber::util::SubscriberInitExt;

use crate::error::ServerError;

/// Diagnostic verbosity levels emitted exclusively to `stderr` by `hameo-server`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LogLevel {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl LogLevel {
    /// Returns the lowercase tracing directive string for this level.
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

    /// Converts this configured verbosity into the corresponding [`tracing::Level`].
    #[must_use]
    pub const fn to_tracing_level(self) -> tracing::Level {
        match self {
            Self::Error => tracing::Level::ERROR,
            Self::Warn => tracing::Level::WARN,
            Self::Info => tracing::Level::INFO,
            Self::Debug => tracing::Level::DEBUG,
            Self::Trace => tracing::Level::TRACE,
        }
    }
}

impl fmt::Display for LogLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for LogLevel {
    type Err = ServerError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "error" => Ok(Self::Error),
            "warn" | "warning" => Ok(Self::Warn),
            "info" => Ok(Self::Info),
            "debug" => Ok(Self::Debug),
            "trace" => Ok(Self::Trace),
            other => Err(ServerError::InvalidConfig {
                field: "logging.level".to_owned(),
                reason: format!(
                    "unknown log level `{other}` (expected error, warn, info, debug, or trace)"
                ),
            }),
        }
    }
}

/// [`MakeWriter`] decorator buffering per-event writes and scrubbing configured secrets
/// before forwarding bytes to the underlying sink.
#[derive(Clone)]
pub struct RedactingMakeWriter<W> {
    inner: W,
    sorted_secrets: Vec<String>,
}

impl<W> RedactingMakeWriter<W> {
    /// Wraps `inner` and prepares secret scrubbing ordered longest-first to avoid partial leaks.
    #[must_use]
    pub fn new(inner: W, secrets: RedactedSecrets) -> Self {
        let mut sorted: Vec<String> = secrets
            .as_slices()
            .iter()
            .filter(|s| !s.is_empty())
            .cloned()
            .collect();
        sorted.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        sorted.dedup();
        Self {
            inner,
            sorted_secrets: sorted,
        }
    }
}

impl<W: fmt::Debug> fmt::Debug for RedactingMakeWriter<W> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RedactingMakeWriter")
            .field("inner", &self.inner)
            .field("secrets_count", &self.sorted_secrets.len())
            .finish()
    }
}

/// Per-event writer produced by [`RedactingMakeWriter`], scrubbing on flush and drop.
pub struct RedactingWriter<'a, W: Write> {
    inner: W,
    sorted_secrets: &'a [String],
    buffer: Vec<u8>,
}

impl<W: Write> RedactingWriter<'_, W> {
    fn flush_buffer(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        let redacted = redact_bytes(&self.buffer, self.sorted_secrets);
        self.buffer.clear();
        self.inner.write_all(&redacted)?;
        self.inner.flush()
    }
}

impl<W: Write> Write for RedactingWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.sorted_secrets.is_empty() {
            return self.inner.write(buf);
        }
        self.buffer.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.sorted_secrets.is_empty() {
            return self.inner.flush();
        }
        self.flush_buffer()
    }
}

impl<W: Write> Drop for RedactingWriter<'_, W> {
    fn drop(&mut self) {
        if !self.sorted_secrets.is_empty() {
            let _ = self.flush_buffer();
        }
    }
}

impl<'a, W> MakeWriter<'a> for RedactingMakeWriter<W>
where
    W: MakeWriter<'a>,
{
    type Writer = RedactingWriter<'a, W::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer(),
            sorted_secrets: &self.sorted_secrets,
            buffer: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Self::Writer {
        RedactingWriter {
            inner: self.inner.make_writer_for(meta),
            sorted_secrets: &self.sorted_secrets,
            buffer: Vec::new(),
        }
    }
}

/// Builds a non-ANSI [`tracing::Subscriber`] writing redacted logs at `level` into `writer`.
#[must_use]
pub fn build_redacted_subscriber<W>(
    level: LogLevel,
    secrets: RedactedSecrets,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    let filter = EnvFilter::new(level.as_str());
    build_redacted_subscriber_with_filter(filter, secrets, writer)
}

pub(crate) fn build_redacted_subscriber_with_filter<W>(
    filter: EnvFilter,
    secrets: RedactedSecrets,
    writer: W,
) -> impl tracing::Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(RedactingMakeWriter::new(writer, secrets))
        .with_ansi(false)
        .finish()
}

/// Initializes the global tracing subscriber writing redacted diagnostics exclusively to `stderr`.
///
/// Returns `true` if this call installed the global subscriber, or `false` if one was already active.
#[must_use]
pub fn init_redacted_stderr_tracing(level: LogLevel, secrets: RedactedSecrets) -> bool {
    let subscriber = build_redacted_subscriber(level, secrets, io::stderr);
    subscriber.try_init().is_ok()
}

/// Initializes global `stderr` tracing from resolved `filter` directive or `level` fallback.
#[must_use]
pub fn init_redacted_stderr_tracing_with_directive(
    level: LogLevel,
    env_filter: Option<&str>,
    secrets: RedactedSecrets,
) -> bool {
    let filter = match env_filter {
        Some(raw) => EnvFilter::try_new(raw).unwrap_or_else(|_| EnvFilter::new(level.as_str())),
        None => EnvFilter::new(level.as_str()),
    };
    let subscriber = build_redacted_subscriber_with_filter(filter, secrets, io::stderr);
    subscriber.try_init().is_ok()
}

fn redact_bytes(input: &[u8], sorted_secrets: &[String]) -> Vec<u8> {
    let mut current = input.to_vec();
    for secret in sorted_secrets {
        let needle = secret.as_bytes();
        if needle.is_empty() || current.len() < needle.len() {
            continue;
        }
        let mut next = Vec::with_capacity(current.len());
        let mut idx = 0;
        while idx < current.len() {
            if current[idx..].starts_with(needle) {
                next.extend_from_slice(b"[REDACTED]");
                idx += needle.len();
            } else {
                next.push(current[idx]);
                idx += 1;
            }
        }
        current = next;
    }
    current
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::Mutex;

    use hameo_host_local::RedactedSecrets;
    use tracing_subscriber::fmt::MakeWriter;

    use super::LogLevel;
    use super::RedactingMakeWriter;
    use super::build_redacted_subscriber;

    #[derive(Clone, Default)]
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);

    struct SharedBufferWriter(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBufferWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut guard = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedBuffer {
        type Writer = SharedBufferWriter;

        fn make_writer(&'a self) -> Self::Writer {
            SharedBufferWriter(Arc::clone(&self.0))
        }
    }

    impl SharedBuffer {
        fn contents(&self) -> String {
            let guard = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            String::from_utf8_lossy(&guard).into_owned()
        }
    }

    #[test]
    fn redacts_secrets_across_chunk_boundaries_and_longest_first() {
        let sink = SharedBuffer::default();
        let secrets = RedactedSecrets::from_raw([
            "sk-short".to_owned(),
            "sk-short-extended-secret".to_owned(),
        ]);
        let make = RedactingMakeWriter::new(sink.clone(), secrets);

        {
            let mut writer = make.make_writer();
            writer.write_all(b"prefix sk-short").expect("write part 1");
            writer
                .write_all(b"-extended-secret suffix\n")
                .expect("write part 2");
        }

        let out = sink.contents();
        assert_eq!(out, "prefix [REDACTED] suffix\n");
    }

    #[test]
    fn redacted_trace_subscriber_masks_emitted_trace_events() {
        let sink = SharedBuffer::default();
        let canary = "sk-log-canary-987654";
        let subscriber = build_redacted_subscriber(
            LogLevel::Trace,
            RedactedSecrets::from_raw([canary.to_owned()]),
            sink.clone(),
        );

        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(secret_payload = canary, "emitting trace diagnostic");
        });

        let captured = sink.contents();
        assert!(captured.contains("emitting trace diagnostic"));
        assert!(!captured.contains(canary));
        assert!(captured.contains("[REDACTED]"));
    }
}
