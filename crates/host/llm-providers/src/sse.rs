use hameo_llm::LlmError;
use hameo_llm::StreamChunk;

/// Default maximum SSE event frame size (4 MiB) before failing closed.
pub const DEFAULT_MAX_SSE_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Single decoded Server-Sent Event frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental UTF-8- and CRLF-safe Server-Sent Events (SSE) byte stream decoder.
#[derive(Debug)]
pub struct SseDecoder {
    max_frame_bytes: usize,
    raw_buffer: Vec<u8>,
    frame_bytes: usize,
    current_event: Option<String>,
    data_lines: Vec<String>,
}

impl Default for SseDecoder {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_SSE_FRAME_BYTES)
    }
}

impl SseDecoder {
    /// Creates an SSE decoder enforcing `max_frame_bytes` per buffered frame.
    #[must_use]
    pub const fn new(max_frame_bytes: usize) -> Self {
        Self {
            max_frame_bytes,
            raw_buffer: Vec::new(),
            frame_bytes: 0,
            current_event: None,
            data_lines: Vec::new(),
        }
    }

    /// Feeds arbitrary bytes into the decoder and yields any complete SSE events.
    ///
    /// # Errors
    /// Returns [`LlmError::MalformedStream`] on invalid UTF-8 or frames exceeding `max_frame_bytes`.
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<SseEvent>, LlmError> {
        self.raw_buffer.extend_from_slice(bytes);
        let mut events = Vec::new();
        let mut consumed = 0usize;

        while let Some(rel_nl) = self.raw_buffer[consumed..].iter().position(|&b| b == b'\n') {
            let line_end = consumed + rel_nl;
            let mut line_bytes = &self.raw_buffer[consumed..line_end];
            if let Some(stripped) = line_bytes.strip_suffix(b"\r") {
                line_bytes = stripped;
            }
            let line_budget = line_bytes.len().saturating_add(1);
            let line = std::str::from_utf8(line_bytes)
                .map_err(|err| {
                    LlmError::MalformedStream(format!("invalid UTF-8 in SSE line: {err}"))
                })?
                .to_owned();
            self.check_frame_budget(line_budget)?;
            self.process_line(&line, &mut events);
            consumed = line_end + 1;
        }

        if consumed > 0 {
            self.raw_buffer.drain(..consumed);
        }

        if self.frame_bytes.saturating_add(self.raw_buffer.len()) > self.max_frame_bytes {
            return Err(LlmError::MalformedStream(format!(
                "SSE frame exceeded {} bytes",
                self.max_frame_bytes
            )));
        }

        Ok(events)
    }

    /// Flushes any remaining line and trailing frame when the underlying byte stream reaches EOF.
    ///
    /// # Errors
    /// Returns [`LlmError::MalformedStream`] if buffered trailing bytes are invalid UTF-8 or oversized.
    pub fn finish(&mut self) -> Result<Option<SseEvent>, LlmError> {
        let mut events = Vec::new();
        if !self.raw_buffer.is_empty() {
            let trailing = std::mem::take(&mut self.raw_buffer);
            let line_bytes = trailing.strip_suffix(b"\r").unwrap_or(trailing.as_slice());
            self.check_frame_budget(line_bytes.len().saturating_add(1))?;
            let line = std::str::from_utf8(line_bytes).map_err(|err| {
                LlmError::MalformedStream(format!("invalid UTF-8 in trailing SSE line: {err}"))
            })?;
            self.process_line(line, &mut events);
        }
        self.flush_current_event(&mut events);
        Ok(events.into_iter().next())
    }

    fn check_frame_budget(&mut self, line_len: usize) -> Result<(), LlmError> {
        self.frame_bytes = self.frame_bytes.saturating_add(line_len);
        if self.frame_bytes > self.max_frame_bytes {
            return Err(LlmError::MalformedStream(format!(
                "SSE frame exceeded {} bytes",
                self.max_frame_bytes
            )));
        }
        Ok(())
    }

    fn process_line(&mut self, line: &str, out: &mut Vec<SseEvent>) {
        if line.is_empty() {
            self.flush_current_event(out);
            return;
        }
        if line.starts_with(':') {
            return;
        }

        let (field, value) = match line.split_once(':') {
            Some((f, rest)) => (f, rest.strip_prefix(' ').unwrap_or(rest)),
            None => (line, ""),
        };

        match field {
            "event" => self.current_event = Some(value.to_owned()),
            "data" => self.data_lines.push(value.to_owned()),
            _ => {}
        }
    }

    fn flush_current_event(&mut self, out: &mut Vec<SseEvent>) {
        if self.current_event.is_none() && self.data_lines.is_empty() {
            self.frame_bytes = 0;
            return;
        }
        let event = self.current_event.take();
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        self.frame_bytes = 0;
        out.push(SseEvent { event, data });
    }
}

/// Protocol-specific parser translating [`SseEvent`]s into normalized [`StreamChunk`]s.
pub(crate) trait SseEventParser: Send {
    fn parse_event(&mut self, event: SseEvent) -> Result<Vec<StreamChunk>, LlmError>;

    fn finish(&mut self) -> Result<Vec<StreamChunk>, LlmError> {
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use super::SseDecoder;
    use super::SseEvent;

    #[test]
    fn decodes_chunked_utf8_crlf_multiline_data_and_comments() {
        let mut decoder = SseDecoder::default();
        let payload = concat!(
            ": keep-alive\r\n",
            "event: message_start\r\n",
            "data: {\"hello\":\"你好\r\n",
            "data: 世界\"}\r\n",
            "\r\n",
            "data: trailing"
        );

        let mut events = Vec::new();
        // Feed 1 byte at a time to stress-test multi-byte UTF-8 and CRLF splitting.
        for byte in payload.as_bytes() {
            events.extend(decoder.feed(std::slice::from_ref(byte)).expect("feed byte"));
        }
        if let Some(last) = decoder.finish().expect("finish") {
            events.push(last);
        }

        assert_eq!(
            events,
            vec![
                SseEvent {
                    event: Some("message_start".to_owned()),
                    data: "{\"hello\":\"你好\n世界\"}".to_owned(),
                },
                SseEvent {
                    event: None,
                    data: "trailing".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn rejects_oversized_frame() {
        let mut decoder = SseDecoder::new(32);
        let err = decoder
            .feed(b"data: this line is definitely longer than 32 bytes\n\n")
            .expect_err("reject oversized frame");
        assert!(matches!(err, hameo_llm::LlmError::MalformedStream(_)));
    }
}
