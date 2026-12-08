use std::fmt::Write as _;

use hameo_llm::EvidenceRef;
use hameo_llm::ToolResultPart;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;

/// Normalized execution result emitted by a tool handler or post-execution hook.
///
/// Separates model-visible content (`parts`) from audit-only telemetry (`audit_summary`,
/// `metadata`) and redaction tracking (`redacted`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolExecutionOutput {
    pub parts: Vec<ToolResultPart>,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audit_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(default)]
    pub redacted: bool,
}

impl ToolExecutionOutput {
    /// Creates a successful plain-text tool output.
    #[must_use]
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            parts: vec![ToolResultPart::text(content)],
            is_error: false,
            audit_summary: None,
            metadata: None,
            redacted: false,
        }
    }

    /// Creates a failed plain-text tool output (`is_error: true`).
    #[must_use]
    pub fn error(content: impl Into<String>) -> Self {
        Self {
            parts: vec![ToolResultPart::text(content)],
            is_error: true,
            audit_summary: None,
            metadata: None,
            redacted: false,
        }
    }

    /// Creates a multimodal tool output from explicit [`ToolResultPart`] entries.
    #[must_use]
    pub const fn from_parts(parts: Vec<ToolResultPart>, is_error: bool) -> Self {
        Self {
            parts,
            is_error,
            audit_summary: None,
            metadata: None,
            redacted: false,
        }
    }

    /// Attaches an audit-only summary note recorded on `EffectTransitioned`, never projected to models.
    #[must_use]
    pub fn with_audit_summary(mut self, summary: impl Into<String>) -> Self {
        self.audit_summary = Some(summary.into());
        self
    }

    /// Attaches structured execution metadata for audit/post-hook inspection.
    #[must_use]
    pub fn with_metadata(mut self, metadata: Value) -> Self {
        self.metadata = Some(metadata);
        self
    }

    /// Appends one model-visible [`ToolResultPart`].
    #[must_use]
    pub fn with_part(mut self, part: ToolResultPart) -> Self {
        self.parts.push(part);
        self
    }

    /// Appends an [`EvidenceRef`] pointer part to the model-visible output.
    #[must_use]
    pub fn with_evidence(mut self, evidence: EvidenceRef) -> Self {
        self.parts.push(ToolResultPart::evidence(evidence));
        self
    }

    /// Renders all model-visible parts into a plain-text fallback string.
    #[must_use]
    pub fn text_content(&self) -> String {
        hameo_llm::render_tool_result_plain_text("", &self.parts)
    }

    /// Iterates over every [`EvidenceRef`] attached to this output.
    pub fn evidence_refs(&self) -> impl Iterator<Item = &EvidenceRef> {
        self.parts.iter().filter_map(|part| match part {
            ToolResultPart::Evidence(ev) => Some(ev),
            ToolResultPart::Text { .. }
            | ToolResultPart::ImageBase64 { .. }
            | ToolResultPart::ImageUrl { .. } => None,
        })
    }

    /// Returns `true` when secret redaction touched this output or any attached [`EvidenceRef`].
    #[must_use]
    pub fn has_redacted_evidence(&self) -> bool {
        self.redacted || self.evidence_refs().any(|ev| ev.redacted)
    }

    /// Combines `audit_summary` and concise evidence summaries for `AuditOnly` WAL transitions.
    #[must_use]
    pub fn effective_audit_note(&self) -> Option<String> {
        let mut segments = Vec::new();
        if let Some(summary) = self.audit_summary.as_deref()
            && !summary.trim().is_empty()
        {
            segments.push(summary.to_owned());
        }
        for ev in self.evidence_refs() {
            let desc = match ev.byte_len {
                Some(bytes) => format!(
                    "evidence={} ({}, bytes={}, redacted={})",
                    ev.digest, ev.media_type, bytes, ev.redacted
                ),
                None => format!(
                    "evidence={} ({}, redacted={})",
                    ev.digest, ev.media_type, ev.redacted
                ),
            };
            segments.push(desc);
        }
        if segments.is_empty() {
            None
        } else {
            Some(segments.join("; "))
        }
    }
}

/// Result of splitting oversized UTF-8 text into a head+tail preview around an omitted middle window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadTailPreview {
    pub preview: String,
    pub truncated: bool,
    pub omitted_bytes: usize,
    pub omitted_lines: usize,
}

/// Truncates `text` to preserve UTF-8 valid head and tail windows within approximately `max_bytes`,
/// inserting an omission banner built by `format_omission(omitted_bytes, omitted_lines)`.
#[must_use]
pub fn truncate_head_tail_utf8<F>(
    text: &str,
    max_bytes: usize,
    format_omission: F,
) -> HeadTailPreview
where
    F: FnOnce(usize, usize) -> String,
{
    if text.len() <= max_bytes {
        return HeadTailPreview {
            preview: text.to_owned(),
            truncated: false,
            omitted_bytes: 0,
            omitted_lines: 0,
        };
    }

    if max_bytes == 0 {
        let omitted_bytes = text.len();
        let omitted_lines = count_nonempty_lines(text);
        return HeadTailPreview {
            preview: format_omission(omitted_bytes, omitted_lines),
            truncated: true,
            omitted_bytes,
            omitted_lines,
        };
    }

    let head_budget = max_bytes / 2;
    let tail_budget = max_bytes - head_budget;

    let mut head_end = head_budget.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }

    let mut tail_start = text.len().saturating_sub(tail_budget).max(head_end);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }

    let head = &text[..head_end];
    let middle = &text[head_end..tail_start];
    let tail = &text[tail_start..];

    let omitted_bytes = middle.len();
    let omitted_lines = count_nonempty_lines(middle);
    let marker = format_omission(omitted_bytes, omitted_lines);

    let mut preview = String::with_capacity(head.len() + marker.len() + tail.len() + 2);
    if !head.is_empty() {
        preview.push_str(head);
        if !head.ends_with('\n') {
            preview.push('\n');
        }
    }
    preview.push_str(&marker);
    if !tail.is_empty() {
        if !marker.ends_with('\n') && !tail.starts_with('\n') {
            preview.push('\n');
        }
        preview.push_str(tail);
    }

    HeadTailPreview {
        preview,
        truncated: true,
        omitted_bytes,
        omitted_lines,
    }
}

fn count_nonempty_lines(slice: &str) -> usize {
    if slice.is_empty() {
        0
    } else {
        slice.lines().count().max(1)
    }
}

/// Computes a formatted FIPS 180-4 SHA-256 digest (`"sha256:<64-hex>"`) in pure safe Rust.
#[must_use]
pub fn sha256_digest(data: &[u8]) -> String {
    const INIT: [u32; 8] = [
        0x6a09_e667,
        0xbb67_ae85,
        0x3c6e_f372,
        0xa54f_f53a,
        0x510e_527f,
        0x9b05_688c,
        0x1f83_d9ab,
        0x5be0_cd19,
    ];

    let mut state = INIT;
    let (chunks, remainder) = data.as_chunks::<64>();
    for block in chunks {
        sha256_compress(&mut state, block);
    }

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut tail = [0u8; 128];
    let rem_len = remainder.len();
    tail[..rem_len].copy_from_slice(remainder);
    tail[rem_len] = 0x80;

    let total_tail_len = if rem_len < 56 { 64 } else { 128 };
    let len_bytes = bit_len.to_be_bytes();
    tail[total_tail_len - 8..total_tail_len].copy_from_slice(&len_bytes);

    let mut first_tail = [0u8; 64];
    first_tail.copy_from_slice(&tail[..64]);
    sha256_compress(&mut state, &first_tail);

    if total_tail_len == 128 {
        let mut second_tail = [0u8; 64];
        second_tail.copy_from_slice(&tail[64..128]);
        sha256_compress(&mut state, &second_tail);
    }

    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for word in state {
        let _ = write!(out, "{word:08x}");
    }
    out
}

fn sha256_compress(state: &mut [u32; 8], block: &[u8; 64]) {
    const K: [u32; 64] = [
        0x428a_2f98,
        0x7137_4491,
        0xb5c0_fbcf,
        0xe9b5_dba5,
        0x3956_c25b,
        0x59f1_11f1,
        0x923f_82a4,
        0xab1c_5ed5,
        0xd807_aa98,
        0x1283_5b01,
        0x2431_85be,
        0x550c_7dc3,
        0x72be_5d74,
        0x80de_b1fe,
        0x9bdc_06a7,
        0xc19b_f174,
        0xe49b_69c1,
        0xefbe_4786,
        0x0fc1_9dc6,
        0x240c_a1cc,
        0x2de9_2c6f,
        0x4a74_84aa,
        0x5cb0_a9dc,
        0x76f9_88da,
        0x983e_5152,
        0xa831_c66d,
        0xb003_27c8,
        0xbf59_7fc7,
        0xc6e0_0bf3,
        0xd5a7_9147,
        0x06ca_6351,
        0x1429_2967,
        0x27b7_0a85,
        0x2e1b_2138,
        0x4d2c_6dfc,
        0x5338_0d13,
        0x650a_7354,
        0x766a_0abb,
        0x81c2_c92e,
        0x9272_2c85,
        0xa2bf_e8a1,
        0xa81a_664b,
        0xc24b_8b70,
        0xc76c_51a3,
        0xd192_e819,
        0xd699_0624,
        0xf40e_3585,
        0x106a_a070,
        0x19a4_c116,
        0x1e37_6c08,
        0x2748_774c,
        0x34b0_bcb5,
        0x391c_0cb3,
        0x4ed8_aa4a,
        0x5b9c_ca4f,
        0x682e_6ff3,
        0x748f_82ee,
        0x78a5_636f,
        0x84c8_7814,
        0x8cc7_0208,
        0x90be_fffa,
        0xa450_6ceb,
        0xbef9_a3f7,
        0xc671_78f2,
    ];

    let mut w = [0u32; 64];
    for (idx, word_slot) in w[..16].iter_mut().enumerate() {
        let base = idx * 4;
        *word_slot = u32::from_be_bytes([
            block[base],
            block[base + 1],
            block[base + 2],
            block[base + 3],
        ]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16]
            .wrapping_add(s0)
            .wrapping_add(w[i - 7])
            .wrapping_add(s1);
    }

    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;

    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let temp1 = h
            .wrapping_add(s1)
            .wrapping_add(ch)
            .wrapping_add(K[i])
            .wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let temp2 = s0.wrapping_add(maj);

        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(temp1);
        d = c;
        c = b;
        b = a;
        a = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(a);
    state[1] = state[1].wrapping_add(b);
    state[2] = state[2].wrapping_add(c);
    state[3] = state[3].wrapping_add(d);
    state[4] = state[4].wrapping_add(e);
    state[5] = state[5].wrapping_add(f);
    state[6] = state[6].wrapping_add(g);
    state[7] = state[7].wrapping_add(h);
}

#[cfg(test)]
mod tests {
    use hameo_llm::EvidenceRef;
    use hameo_llm::ToolResultPart;
    use serde_json::json;

    use super::ToolExecutionOutput;
    use super::sha256_digest;
    use super::truncate_head_tail_utf8;

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_digest(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_digest(b"abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_digest(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "sha256:248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // 200-byte repeating block exercises multiple compression rounds + two-block padding edge.
        let payload = vec![b'a'; 200];
        let digest = sha256_digest(&payload);
        assert!(digest.starts_with("sha256:"));
        assert_eq!(digest.len(), 71);
        assert_ne!(digest, sha256_digest(&[b'a'; 199]));
    }

    #[test]
    fn head_tail_truncation_respects_utf8_boundaries_and_tiny_budgets() {
        let within = truncate_head_tail_utf8("short", 10, |b, l| format!("omitted {b}/{l}"));
        assert!(!within.truncated);
        assert_eq!(within.preview, "short");

        let cjk = "HEAD:你好世界🚀\nmiddle-line-1\nmiddle-line-2\nTAIL:完成";
        let cut = truncate_head_tail_utf8(cjk, 22, |bytes, lines| {
            format!("...[omitted {bytes} bytes ({lines} lines)]...")
        });
        assert!(cut.truncated);
        assert!(cut.omitted_bytes > 0);
        assert!(cut.omitted_lines >= 1);
        assert!(cut.preview.starts_with("HEAD:"));
        assert!(cut.preview.contains("...[omitted "));
        assert!(cut.preview.ends_with("完成"));

        let zero = truncate_head_tail_utf8("abcdef", 0, |b, l| format!("[omitted {b}/{l}]"));
        assert!(zero.truncated);
        assert_eq!(zero.omitted_bytes, 6);
        assert_eq!(zero.preview, "[omitted 6/1]");

        let tiny = truncate_head_tail_utf8("🚀a🚀", 1, |b, l| format!("[cut {b}/{l}]"));
        assert!(tiny.truncated);
        assert!(tiny.preview.contains("[cut "));
    }

    #[test]
    fn output_builders_separate_audit_summary_and_track_redacted_evidence() {
        let ev = EvidenceRef {
            digest: "sha256:1234".to_owned(),
            locator: "/tmp/spilled.txt".to_owned(),
            media_type: "text/plain".to_owned(),
            redacted: true,
            byte_len: Some(500),
        };
        let out = ToolExecutionOutput::text("preview")
            .with_part(ToolResultPart::image_base64("image/png", "AQID"))
            .with_evidence(ev)
            .with_audit_summary("read_file path=a.txt bytes=500")
            .with_metadata(json!({ "path": "a.txt" }));

        assert!(out.has_redacted_evidence());
        let note = out.effective_audit_note().expect("audit note");
        assert!(note.contains("read_file path=a.txt bytes=500"));
        assert!(note.contains("evidence=sha256:1234 (text/plain, bytes=500, redacted=true)"));
        assert!(out.text_content().contains("preview"));
        assert!(out.text_content().contains("[image:image/png]"));
        assert!(out.text_content().contains("/tmp/spilled.txt"));
    }
}
