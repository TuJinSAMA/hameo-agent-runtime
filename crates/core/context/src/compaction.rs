use std::collections::BTreeSet;
use std::fmt::Write as _;

use hameo_llm::ContentPart;
use hameo_llm::Message;
use hameo_llm::ToolResultPart;
use hameo_llm::render_tool_result_plain_text;
use hameo_protocol::EventSeq;
use hameo_protocol::ToolCallId;
use hameo_session::SessionEventEnvelope;
use hameo_session::SessionEventPayload;
use hameo_session::UserInputSource;
use hameo_session::VisibilityScope;
use serde::Deserialize;
use serde::Serialize;

use crate::assembler::ContextAssembler;
use crate::assembler::ContextAssemblyOptions;
use crate::curator::ContextCurator;
use crate::curator::ContextError;

/// Default percentage of available input budget at which deterministic compaction triggers.
pub const DEFAULT_COMPACTION_TRIGGER_PERCENT: u8 = 80;
/// Default number of most recent conversation events preserved verbatim across compaction.
pub const DEFAULT_KEEP_RECENT_MESSAGES: usize = 4;
/// Default maximum UTF-8 byte length permitted for generated compaction summaries.
pub const DEFAULT_MAX_SUMMARY_BYTES: usize = 4096;
/// Minimum allowed context window token budget.
pub const MIN_CONTEXT_WINDOW_TOKENS: u64 = 32;

/// Unvalidated context-window token budget and compaction thresholds.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBudgetRequest {
    pub context_window_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserve_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_threshold_percent: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keep_recent_messages: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_summary_bytes: Option<usize>,
}

impl ContextBudgetRequest {
    /// Creates a budget request for `context_window_tokens` using default thresholds.
    #[must_use]
    pub const fn new(context_window_tokens: u64) -> Self {
        Self {
            context_window_tokens,
            reserve_output_tokens: None,
            trigger_threshold_percent: None,
            keep_recent_messages: None,
            max_summary_bytes: None,
        }
    }

    /// Validates bounds and materializes defaults into a [`ContextBudgetSpec`].
    ///
    /// # Errors
    /// Returns [`ContextError::InvalidBudget`] when window, reserve, threshold, retention,
    /// or summary-byte limits are out of bounds.
    pub fn resolve(self) -> Result<ContextBudgetSpec, ContextError> {
        if self.context_window_tokens < MIN_CONTEXT_WINDOW_TOKENS {
            return Err(ContextError::InvalidBudget(format!(
                "context_window_tokens must be at least {MIN_CONTEXT_WINDOW_TOKENS}, got {}",
                self.context_window_tokens
            )));
        }

        let reserve_output_tokens = self
            .reserve_output_tokens
            .unwrap_or_else(|| (self.context_window_tokens / 4).min(4096));
        if reserve_output_tokens >= self.context_window_tokens {
            return Err(ContextError::InvalidBudget(format!(
                "reserve_output_tokens ({reserve_output_tokens}) must be less than context_window_tokens ({})",
                self.context_window_tokens
            )));
        }
        let available_input_tokens = self.context_window_tokens - reserve_output_tokens;

        let trigger_threshold_percent = self
            .trigger_threshold_percent
            .unwrap_or(DEFAULT_COMPACTION_TRIGGER_PERCENT);
        if !(1..=99).contains(&trigger_threshold_percent) {
            return Err(ContextError::InvalidBudget(format!(
                "trigger_threshold_percent must be within 1..=99, got {trigger_threshold_percent}"
            )));
        }

        let trigger_tokens =
            ((available_input_tokens.saturating_mul(u64::from(trigger_threshold_percent))) / 100)
                .max(1);

        let keep_recent_messages = self
            .keep_recent_messages
            .unwrap_or(DEFAULT_KEEP_RECENT_MESSAGES);
        if keep_recent_messages == 0 {
            return Err(ContextError::InvalidBudget(
                "keep_recent_messages must be at least 1".to_owned(),
            ));
        }

        let max_summary_bytes = self.max_summary_bytes.unwrap_or(DEFAULT_MAX_SUMMARY_BYTES);
        if max_summary_bytes < 64 {
            return Err(ContextError::InvalidBudget(format!(
                "max_summary_bytes must be at least 64, got {max_summary_bytes}"
            )));
        }

        Ok(ContextBudgetSpec {
            context_window_tokens: self.context_window_tokens,
            reserve_output_tokens,
            available_input_tokens,
            trigger_threshold_percent,
            trigger_tokens,
            keep_recent_messages,
            max_summary_bytes,
        })
    }
}

/// Validated, explicitly materialized context-window budget driving automatic compaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBudgetSpec {
    pub context_window_tokens: u64,
    pub reserve_output_tokens: u64,
    pub available_input_tokens: u64,
    pub trigger_threshold_percent: u8,
    pub trigger_tokens: u64,
    pub keep_recent_messages: usize,
    pub max_summary_bytes: usize,
}

/// Deterministically estimates tokens in a UTF-8 string (~4 bytes per token, rounded up).
#[must_use]
pub fn estimate_text_tokens(text: &str) -> u64 {
    u64::try_from(text.len()).unwrap_or(u64::MAX).div_ceil(4)
}

/// Deterministically estimates tokens consumed by one [`Message`].
#[must_use]
pub fn estimate_message_tokens(message: &Message) -> u64 {
    let mut tokens = 4u64;
    for part in &message.parts {
        tokens = tokens.saturating_add(estimate_content_part_tokens(part));
    }
    tokens
}

/// Deterministically estimates total tokens across an ordered message slice.
#[must_use]
pub fn estimate_messages_tokens(messages: &[Message]) -> u64 {
    messages.iter().fold(0u64, |acc, msg| {
        acc.saturating_add(estimate_message_tokens(msg))
    })
}

fn estimate_content_part_tokens(part: &ContentPart) -> u64 {
    match part {
        ContentPart::Text { text } => estimate_text_tokens(text),
        ContentPart::Reasoning { text, meta } => {
            let mut total = estimate_text_tokens(text);
            if let Some(m) = meta {
                if let Some(wf) = &m.wire_field {
                    total = total.saturating_add(estimate_text_tokens(wf));
                }
                for item in &m.opaque {
                    total = total
                        .saturating_add(estimate_text_tokens(&item.format))
                        .saturating_add(estimate_text_tokens(&item.payload_json));
                }
            }
            total
        }
        ContentPart::ToolCall {
            call_id,
            name,
            arguments_json,
        } => 4u64
            .saturating_add(estimate_text_tokens(call_id.as_str()))
            .saturating_add(estimate_text_tokens(name))
            .saturating_add(estimate_text_tokens(arguments_json)),
        ContentPart::ToolResult {
            call_id,
            content,
            parts,
            ..
        } => {
            let mut total = 4u64
                .saturating_add(estimate_text_tokens(call_id.as_str()))
                .saturating_add(estimate_text_tokens(content));
            for sub in parts {
                total = total.saturating_add(estimate_tool_result_part_tokens(sub));
            }
            total
        }
        ContentPart::Evidence(ev) => estimate_text_tokens(&ev.to_placeholder_text()),
        ContentPart::EffortChange { .. } => 4,
    }
}

fn estimate_tool_result_part_tokens(part: &ToolResultPart) -> u64 {
    match part {
        ToolResultPart::Text { text } => estimate_text_tokens(text),
        ToolResultPart::ImageBase64 { media_type, data } => 85u64
            .saturating_add(estimate_text_tokens(media_type))
            .saturating_add(estimate_text_tokens(data).min(1024)),
        ToolResultPart::ImageUrl { url } => 85u64.saturating_add(estimate_text_tokens(url)),
        ToolResultPart::Evidence(ev) => estimate_text_tokens(&ev.to_placeholder_text()),
    }
}

/// Candidate historical slice passed to a [`ContextCompactor`].
#[derive(Clone, Copy, Debug)]
pub struct CompactionCandidate<'a> {
    pub events: &'a [SessionEventEnvelope],
    pub replaced_from_seq: EventSeq,
    pub replaced_to_seq: EventSeq,
    pub max_summary_bytes: usize,
}

/// Summary artifact produced by a [`ContextCompactor`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionOutput {
    pub summary_source: String,
    pub summary_text: String,
}

/// Seam for summarizing compacted conversation history into a bounded replacement block.
pub trait ContextCompactor: Send + Sync {
    /// Stable identifier recorded as `summary_source` in `ContextCompacted` events.
    fn compactor_id(&self) -> &str;

    /// Summarizes `candidate.events` within `candidate.max_summary_bytes`.
    ///
    /// # Errors
    /// Returns [`ContextError`] if summarization fails.
    fn compact(
        &self,
        candidate: &CompactionCandidate<'_>,
    ) -> Result<CompactionOutput, ContextError>;
}

/// Zero-network deterministic rule-based compactor preserving key conversation turns and tool outcomes.
#[derive(Clone, Copy, Debug, Default)]
pub struct DeterministicLocalCompactor;

impl ContextCompactor for DeterministicLocalCompactor {
    fn compactor_id(&self) -> &str {
        "deterministic_local_v1"
    }

    fn compact(
        &self,
        candidate: &CompactionCandidate<'_>,
    ) -> Result<CompactionOutput, ContextError> {
        let mut out = format!(
            "Compacted conversation history (seq {}..={}):",
            candidate.replaced_from_seq, candidate.replaced_to_seq
        );

        for event in candidate.events {
            match &event.payload {
                SessionEventPayload::ContextCompacted { summary_text, .. } => {
                    let body = strip_compaction_header(summary_text);
                    if !body.is_empty() {
                        let preview = single_line_preview(body, 200);
                        let _ = write!(out, "\n- [prior_summary] {preview}");
                    }
                }
                SessionEventPayload::UserInput {
                    message, source, ..
                } => {
                    let label = match source {
                        Some(UserInputSource::Steer) => "user_steer",
                        Some(UserInputSource::Initial) | None => "user",
                    };
                    let preview = single_line_preview(&message_text_preview(message), 160);
                    let _ = write!(out, "\n- [{label}] {preview}");
                }
                SessionEventPayload::AssistantOutput { message, .. } => {
                    let mut text = message_text_preview(message);
                    let calls = message.tool_calls();
                    if !calls.is_empty() {
                        let names: Vec<&str> = calls.iter().map(|c| c.name).collect();
                        let suffix = format!("(tools: {})", names.join(", "));
                        if text.is_empty() {
                            text = suffix;
                        } else {
                            text.push(' ');
                            text.push_str(&suffix);
                        }
                    }
                    let preview = single_line_preview(&text, 160);
                    let _ = write!(out, "\n- [assistant] {preview}");
                }
                SessionEventPayload::ToolSettled {
                    call_id,
                    content,
                    parts,
                    is_error,
                    ..
                } => {
                    let status = if *is_error { "err" } else { "ok" };
                    let rendered = render_tool_result_plain_text(content, parts);
                    let preview = single_line_preview(&rendered, 140);
                    let _ = write!(out, "\n- [tool:{call_id} {status}] {preview}");
                }
                SessionEventPayload::VerificationFeedback { message, .. } => {
                    let preview = single_line_preview(&message_text_preview(message), 160);
                    let _ = write!(out, "\n- [verification_feedback] {preview}");
                }
                SessionEventPayload::ReasoningEffortChanged {
                    previous, effort, ..
                } => {
                    let _ = write!(out, "\n- [reasoning_effort] {previous:?} -> {effort:?}");
                }
                _ => {}
            }
        }

        let summary_text = truncate_utf8_with_suffix(&out, candidate.max_summary_bytes);
        Ok(CompactionOutput {
            summary_source: self.compactor_id().to_owned(),
            summary_text,
        })
    }
}

/// Complete compaction plan ready to persist as [`SessionEventPayload::ContextCompacted`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionPlan {
    pub replaced_from_seq: EventSeq,
    pub replaced_to_seq: EventSeq,
    pub summary_source: String,
    pub summary_text: String,
    pub estimated_tokens_before: u64,
    pub estimated_tokens_after: u64,
}

/// Evaluates whether assembled context exceeds `budget.trigger_tokens` and, if so, builds a
/// deterministic [`CompactionPlan`] preserving active instructions and recent atomic units.
///
/// # Errors
/// Returns [`ContextError`] if assembly, curation, or compaction fails.
pub fn plan_compaction(
    events: &[SessionEventEnvelope],
    next_seq: EventSeq,
    assembler: &dyn ContextAssembler,
    curator: &dyn ContextCurator,
    options: &ContextAssemblyOptions,
    budget: &ContextBudgetSpec,
    compactor: &dyn ContextCompactor,
) -> Result<Option<CompactionPlan>, ContextError> {
    let before = assembler.assemble_with_options(events, curator, options)?;
    let estimated_tokens_before = estimate_messages_tokens(&before.messages);
    if estimated_tokens_before < budget.trigger_tokens {
        return Ok(None);
    }

    let directive = curator.curate(events)?;
    let allow_set: Option<BTreeSet<EventSeq>> = directive
        .include_seqs
        .as_ref()
        .map(|seqs| seqs.iter().copied().collect());
    let drop_set: BTreeSet<EventSeq> = directive.dropped_seqs.iter().copied().collect();

    let compactions = collect_admitted_compactions(events, allow_set.as_ref(), &drop_set);
    let mut active_conv: Vec<(EventSeq, &SessionEventEnvelope)> = Vec::new();
    let mut seen_tool_results: BTreeSet<ToolCallId> = BTreeSet::new();

    for event in events {
        if event.visibility == VisibilityScope::AuditOnly {
            continue;
        }
        let permitted = allow_set
            .as_ref()
            .is_none_or(|allowed| allowed.contains(&event.seq))
            && !drop_set.contains(&event.seq);
        if !permitted {
            continue;
        }
        if matches!(event.payload, SessionEventPayload::InstructionLoaded { .. }) {
            continue;
        }
        if is_covered_by_compaction(event, &compactions).is_some() {
            continue;
        }

        match &event.payload {
            SessionEventPayload::ContextCompacted {
                replaced_from_seq, ..
            } => {
                active_conv.push((*replaced_from_seq, event));
            }
            SessionEventPayload::UserInput { .. }
            | SessionEventPayload::AssistantOutput { .. }
            | SessionEventPayload::VerificationFeedback { .. } => {
                active_conv.push((event.seq, event));
            }
            SessionEventPayload::ToolSettled { call_id, .. } => {
                if seen_tool_results.insert(call_id.clone()) {
                    active_conv.push((event.seq, event));
                }
            }
            SessionEventPayload::ReasoningEffortChanged { origin, .. } => {
                let include = match (&options.target_model, origin) {
                    (None, _) => true,
                    (Some(target), Some(orig)) => target == orig,
                    (Some(_), None) => false,
                };
                if include {
                    active_conv.push((event.seq, event));
                }
            }
            _ => {}
        }
    }

    active_conv.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.seq.cmp(&b.1.seq)));

    // Partition into atomic units so an AssistantOutput with tool calls is never split from its ToolSettled results.
    let mut units: Vec<Vec<SessionEventEnvelope>> = Vec::new();
    let mut i = 0usize;
    while i < active_conv.len() {
        let ev = active_conv[i].1;
        let mut unit = vec![ev.clone()];
        if let SessionEventPayload::AssistantOutput { message, .. } = &ev.payload
            && message.has_tool_calls()
        {
            while i + 1 < active_conv.len()
                && matches!(
                    active_conv[i + 1].1.payload,
                    SessionEventPayload::ToolSettled { .. }
                )
            {
                i += 1;
                unit.push(active_conv[i].1.clone());
            }
        }
        units.push(unit);
        i += 1;
    }

    if units.len() < 2 {
        return Ok(None);
    }

    let mut tail_events = 0usize;
    let mut split_idx: Option<usize> = None;
    for idx in (1..units.len()).rev() {
        tail_events += units[idx].len();
        if tail_events >= budget.keep_recent_messages {
            split_idx = Some(idx);
            break;
        }
    }
    let Some(mut split) = split_idx else {
        return Ok(None);
    };
    // Never summarize the request the active turn is answering: the newest non-steer
    // `UserInput` and everything after it stay verbatim.
    if let Some(anchor) = units.iter().rposition(|unit| {
        matches!(
            unit[0].payload,
            SessionEventPayload::UserInput { ref source, .. }
                if *source != Some(UserInputSource::Steer)
        )
    }) {
        split = split.min(anchor);
    }
    if split == 0 {
        return Ok(None);
    }

    let compacted_events: Vec<SessionEventEnvelope> = units[..split]
        .iter()
        .flat_map(|u| u.iter().cloned())
        .collect();
    if compacted_events.is_empty() {
        return Ok(None);
    }
    // Infinite-loop guard: do not re-compact when the only prefix entry is already a summary.
    if compacted_events.len() == 1
        && matches!(
            compacted_events[0].payload,
            SessionEventPayload::ContextCompacted { .. }
        )
    {
        return Ok(None);
    }

    let mut from_seq: Option<EventSeq> = None;
    let mut to_seq: Option<EventSeq> = None;
    for ev in &compacted_events {
        let (ev_from, ev_to) = match &ev.payload {
            SessionEventPayload::ContextCompacted {
                replaced_from_seq,
                replaced_to_seq,
                ..
            } => (*replaced_from_seq, *replaced_to_seq),
            _ => (ev.seq, ev.seq),
        };
        from_seq = Some(from_seq.map_or(ev_from, |cur| cur.min(ev_from)));
        to_seq = Some(to_seq.map_or(ev_to, |cur| cur.max(ev_to)));
    }
    let (Some(replaced_from_seq), Some(replaced_to_seq)) = (from_seq, to_seq) else {
        return Ok(None);
    };

    let output = compactor.compact(&CompactionCandidate {
        events: &compacted_events,
        replaced_from_seq,
        replaced_to_seq,
        max_summary_bytes: budget.max_summary_bytes,
    })?;

    let mut simulated = Vec::with_capacity(events.len() + 1);
    simulated.extend(events.iter().cloned());
    simulated.push(SessionEventEnvelope {
        seq: next_seq,
        timestamp_ms: 0,
        schema_version: hameo_session::SchemaVersion::CURRENT,
        visibility: VisibilityScope::ModelEligible,
        ignorable: false,
        payload: SessionEventPayload::ContextCompacted {
            turn_id: None,
            replaced_from_seq,
            replaced_to_seq,
            summary_source: output.summary_source.clone(),
            summary_text: output.summary_text.clone(),
            estimated_tokens_before: Some(estimated_tokens_before),
            estimated_tokens_after: None,
        },
    });
    let after = assembler.assemble_with_options(&simulated, curator, options)?;
    let estimated_tokens_after = estimate_messages_tokens(&after.messages);
    // A summary larger than what it replaces would grow the request and repeat every step.
    if estimated_tokens_after >= estimated_tokens_before {
        return Ok(None);
    }

    Ok(Some(CompactionPlan {
        replaced_from_seq,
        replaced_to_seq,
        summary_source: output.summary_source,
        summary_text: output.summary_text,
        estimated_tokens_before,
        estimated_tokens_after,
    }))
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AdmittedCompaction {
    pub(crate) seq: EventSeq,
    pub(crate) from: EventSeq,
    pub(crate) to: EventSeq,
}

pub(crate) fn collect_admitted_compactions(
    events: &[SessionEventEnvelope],
    allow_set: Option<&BTreeSet<EventSeq>>,
    drop_set: &BTreeSet<EventSeq>,
) -> Vec<AdmittedCompaction> {
    let mut compactions = Vec::new();
    for event in events {
        if event.visibility == VisibilityScope::AuditOnly {
            continue;
        }
        let permitted = allow_set.is_none_or(|allowed| allowed.contains(&event.seq))
            && !drop_set.contains(&event.seq);
        if !permitted {
            continue;
        }
        if let SessionEventPayload::ContextCompacted {
            replaced_from_seq,
            replaced_to_seq,
            ..
        } = &event.payload
        {
            compactions.push(AdmittedCompaction {
                seq: event.seq,
                from: *replaced_from_seq,
                to: *replaced_to_seq,
            });
        }
    }
    compactions
}

pub(crate) fn is_covered_by_compaction(
    event: &SessionEventEnvelope,
    compactions: &[AdmittedCompaction],
) -> Option<EventSeq> {
    match &event.payload {
        SessionEventPayload::InstructionLoaded { .. } => None,
        SessionEventPayload::ContextCompacted {
            replaced_from_seq,
            replaced_to_seq,
            ..
        } => compactions
            .iter()
            .rev()
            .find(|c| {
                c.seq > event.seq
                    && ((c.from <= *replaced_from_seq && *replaced_to_seq <= c.to)
                        || (event.seq >= c.from && event.seq <= c.to))
            })
            .map(|c| c.seq),
        _ => compactions
            .iter()
            .rev()
            .find(|c| event.seq < c.seq && event.seq >= c.from && event.seq <= c.to)
            .map(|c| c.seq),
    }
}

fn strip_compaction_header(summary_text: &str) -> &str {
    match summary_text.strip_prefix("Compacted conversation history") {
        Some(rest) => match rest.split_once('\n') {
            Some((_, body)) => body.trim(),
            None => "",
        },
        None => summary_text.trim(),
    }
}

fn message_text_preview(message: &Message) -> String {
    let mut fragments = Vec::new();
    for part in &message.parts {
        match part {
            ContentPart::Text { text } if !text.trim().is_empty() => {
                fragments.push(text.trim().to_owned());
            }
            ContentPart::Evidence(ev) => fragments.push(ev.to_placeholder_text()),
            _ => {}
        }
    }
    fragments.join(" ")
}

fn single_line_preview(raw: &str, max_bytes: usize) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<&str>>().join(" ");
    if collapsed.is_empty() {
        return "<empty>".to_owned();
    }
    if collapsed.len() <= max_bytes {
        return collapsed;
    }
    let suffix = "...";
    if max_bytes <= suffix.len() {
        let end = floor_utf8_boundary(&collapsed, max_bytes);
        return collapsed[..end].to_owned();
    }
    let end = floor_utf8_boundary(&collapsed, max_bytes - suffix.len());
    format!("{}{suffix}", &collapsed[..end])
}

fn truncate_utf8_with_suffix(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let suffix = "\n...[truncated]";
    if max_bytes > suffix.len() + 16 {
        let end = floor_utf8_boundary(text, max_bytes - suffix.len());
        format!("{}{suffix}", &text[..end])
    } else {
        let end = floor_utf8_boundary(text, max_bytes);
        text[..end].to_owned()
    }
}

fn floor_utf8_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

#[cfg(test)]
mod tests {
    use hameo_llm::ContentPart;
    use hameo_llm::FinishReason;
    use hameo_llm::Message;
    use hameo_llm::Role;
    use hameo_protocol::EventSeq;
    use hameo_protocol::StepId;
    use hameo_protocol::ToolCallId;
    use hameo_protocol::TurnId;
    use hameo_session::InstructionSourceKind;
    use hameo_session::SchemaVersion;
    use hameo_session::SessionEventEnvelope;
    use hameo_session::SessionEventPayload;
    use hameo_session::VisibilityScope;

    use super::CompactionCandidate;
    use super::ContextBudgetRequest;
    use super::ContextCompactor;
    use super::DeterministicLocalCompactor;
    use super::estimate_messages_tokens;
    use super::plan_compaction;
    use crate::AcceptEligibleCurator;
    use crate::ContextAssembler;
    use crate::ContextAssemblyOptions;
    use crate::ContextError;
    use crate::LinearContextAssembler;

    fn env(seq: u64, payload: SessionEventPayload) -> SessionEventEnvelope {
        SessionEventEnvelope {
            seq: EventSeq::new(seq),
            timestamp_ms: seq + 1,
            schema_version: SchemaVersion::CURRENT,
            visibility: VisibilityScope::ModelEligible,
            ignorable: false,
            payload,
        }
    }

    #[test]
    fn budget_request_resolves_defaults_and_rejects_invalid_bounds() {
        let spec = ContextBudgetRequest::new(1000)
            .resolve()
            .expect("valid budget");
        assert_eq!(spec.reserve_output_tokens, 250);
        assert_eq!(spec.available_input_tokens, 750);
        assert_eq!(spec.trigger_threshold_percent, 80);
        assert_eq!(spec.trigger_tokens, 600);
        assert_eq!(spec.keep_recent_messages, 4);
        assert_eq!(spec.max_summary_bytes, 4096);

        assert!(matches!(
            ContextBudgetRequest::new(16).resolve(),
            Err(ContextError::InvalidBudget(_))
        ));

        let mut bad_reserve = ContextBudgetRequest::new(100);
        bad_reserve.reserve_output_tokens = Some(100);
        assert!(matches!(
            bad_reserve.resolve(),
            Err(ContextError::InvalidBudget(_))
        ));

        let mut bad_pct = ContextBudgetRequest::new(100);
        bad_pct.trigger_threshold_percent = Some(100);
        assert!(matches!(
            bad_pct.resolve(),
            Err(ContextError::InvalidBudget(_))
        ));

        let mut bad_keep = ContextBudgetRequest::new(100);
        bad_keep.keep_recent_messages = Some(0);
        assert!(matches!(
            bad_keep.resolve(),
            Err(ContextError::InvalidBudget(_))
        ));

        let mut bad_summary = ContextBudgetRequest::new(100);
        bad_summary.max_summary_bytes = Some(32);
        assert!(matches!(
            bad_summary.resolve(),
            Err(ContextError::InvalidBudget(_))
        ));
    }

    fn tool_step(
        turn_id: &TurnId,
        first_seq: u64,
        call: &str,
        output: String,
    ) -> [SessionEventEnvelope; 2] {
        let step_id = StepId::generate();
        let call_id = ToolCallId::new(call).expect("call id");
        [
            env(
                first_seq,
                SessionEventPayload::AssistantOutput {
                    turn_id: turn_id.clone(),
                    step_id: step_id.clone(),
                    message: Message {
                        role: Role::Assistant,
                        parts: vec![ContentPart::ToolCall {
                            call_id: call_id.clone(),
                            name: "read_file".to_owned(),
                            arguments_json: "{}".to_owned(),
                        }],
                    },
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::ToolCalls,
                },
            ),
            env(
                first_seq + 1,
                SessionEventPayload::ToolSettled {
                    turn_id: turn_id.clone(),
                    step_id,
                    call_id,
                    content: output,
                    parts: Vec::new(),
                    is_error: false,
                },
            ),
        ]
    }

    fn small_budget() -> super::ContextBudgetSpec {
        ContextBudgetRequest {
            context_window_tokens: 240,
            reserve_output_tokens: Some(40),
            trigger_threshold_percent: Some(50),
            keep_recent_messages: Some(4),
            max_summary_bytes: Some(512),
        }
        .resolve()
        .expect("resolve budget")
    }

    fn plan(events: &[SessionEventEnvelope]) -> Option<super::CompactionPlan> {
        let next = EventSeq::new(u64::try_from(events.len()).expect("len"));
        plan_compaction(
            events,
            next,
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &ContextAssemblyOptions::default(),
            &small_budget(),
            &DeterministicLocalCompactor,
        )
        .expect("plan compaction")
    }

    #[test]
    fn plan_compaction_never_summarizes_the_active_turn_request() {
        let turn_id = TurnId::generate();
        let mut events = vec![env(
            0,
            SessionEventPayload::UserInput {
                message: Message::text(Role::User, "Refactor the parser and keep the API stable."),
                turn_id: Some(turn_id.clone()),
                source: Some(hameo_session::UserInputSource::Initial),
            },
        )];
        events.extend(tool_step(&turn_id, 1, "call-a", "large output ".repeat(60)));
        events.extend(tool_step(&turn_id, 3, "call-b", "large output ".repeat(60)));

        if let Some(plan) = plan(&events) {
            assert!(
                plan.replaced_from_seq > EventSeq::ZERO,
                "the active turn's request (seq 0) must stay verbatim, got {plan:?}"
            );
        }
    }

    #[test]
    fn plan_compaction_rejects_summaries_that_grow_the_request() {
        let earlier = TurnId::generate();
        let current = TurnId::generate();
        let mut events = vec![
            env(
                0,
                SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "hi"),
                    turn_id: Some(earlier.clone()),
                    source: Some(hameo_session::UserInputSource::Initial),
                },
            ),
            env(
                1,
                SessionEventPayload::AssistantOutput {
                    turn_id: earlier,
                    step_id: StepId::generate(),
                    message: Message::text(Role::Assistant, "ok"),
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::Stop,
                },
            ),
            env(
                2,
                SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "read the big file"),
                    turn_id: Some(current.clone()),
                    source: Some(hameo_session::UserInputSource::Initial),
                },
            ),
        ];
        events.extend(tool_step(
            &current,
            3,
            "call-big",
            "huge output ".repeat(200),
        ));

        assert_eq!(
            plan(&events),
            None,
            "compacting only `hi` would add tokens instead of saving them"
        );
    }

    #[test]
    fn deterministic_local_compactor_caps_multibyte_utf8_cleanly() {
        let long_cjk = "中文摘要内容🚀".repeat(40);
        let events = vec![env(
            0,
            SessionEventPayload::UserInput {
                message: Message::text(Role::User, long_cjk),
                turn_id: None,
                source: None,
            },
        )];
        let out = DeterministicLocalCompactor
            .compact(&CompactionCandidate {
                events: &events,
                replaced_from_seq: EventSeq::ZERO,
                replaced_to_seq: EventSeq::ZERO,
                max_summary_bytes: 90,
            })
            .expect("compact utf8");
        assert!(out.summary_text.len() <= 90);
        assert!(out.summary_text.is_char_boundary(out.summary_text.len()));
    }

    #[test]
    fn plan_compaction_triggers_preserves_instructions_and_keeps_tool_pairs_atomic() {
        let turn_id = TurnId::generate();
        let step1 = StepId::generate();
        let step2 = StepId::generate();
        let call_id = ToolCallId::new("call-1").expect("call id");

        let events = vec![
            env(
                0,
                SessionEventPayload::InstructionLoaded {
                    source_kind: InstructionSourceKind::SystemPrompt,
                    source_locator: "config:system_prompt".to_owned(),
                    digest: "sha256:sys".to_owned(),
                    content: "Follow instructions strictly.".to_owned(),
                    order_index: 0,
                },
            ),
            env(
                1,
                SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "First long prompt ".repeat(15)),
                    turn_id: Some(turn_id.clone()),
                    source: None,
                },
            ),
            env(
                2,
                SessionEventPayload::AssistantOutput {
                    turn_id: turn_id.clone(),
                    step_id: step1.clone(),
                    message: Message {
                        role: Role::Assistant,
                        parts: vec![ContentPart::ToolCall {
                            call_id: call_id.clone(),
                            name: "read_file".to_owned(),
                            arguments_json: "{\"path\":\"a.txt\"}".to_owned(),
                        }],
                    },
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::ToolCalls,
                },
            ),
            env(
                3,
                SessionEventPayload::ToolSettled {
                    turn_id: turn_id.clone(),
                    step_id: step1,
                    call_id,
                    content: "file content payload ".repeat(15),
                    parts: Vec::new(),
                    is_error: false,
                },
            ),
            env(
                4,
                SessionEventPayload::AssistantOutput {
                    turn_id: turn_id.clone(),
                    step_id: step2,
                    message: Message::text(Role::Assistant, "Recent answer one"),
                    reasoning: None,
                    reasoning_meta: None,
                    origin: None,
                    refusal: None,
                    provider_response_id: None,
                    usage: None,
                    finish_reason: FinishReason::Stop,
                },
            ),
            env(
                5,
                SessionEventPayload::UserInput {
                    message: Message::text(Role::User, "Recent question two"),
                    turn_id: Some(turn_id),
                    source: None,
                },
            ),
        ];

        let budget = ContextBudgetRequest {
            context_window_tokens: 240,
            reserve_output_tokens: Some(40),
            trigger_threshold_percent: Some(50), // trigger at 100 tokens
            keep_recent_messages: Some(2),       // keep seq 4 & seq 5 (units: [1], [2,3], [4], [5])
            max_summary_bytes: Some(512),
        }
        .resolve()
        .expect("resolve budget");

        let plan = plan_compaction(
            &events,
            EventSeq::new(6),
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &ContextAssemblyOptions::default(),
            &budget,
            &DeterministicLocalCompactor,
        )
        .expect("plan compaction")
        .expect("expected compaction plan");

        // seq 1 + atomic unit (2, 3) were compacted; seq 4 & 5 remain kept!
        assert_eq!(plan.replaced_from_seq, EventSeq::new(1));
        assert_eq!(plan.replaced_to_seq, EventSeq::new(3));
        assert_eq!(plan.summary_source, "deterministic_local_v1");
        assert!(plan.estimated_tokens_after < plan.estimated_tokens_before);

        let mut with_compaction = events;
        with_compaction.push(env(
            6,
            SessionEventPayload::ContextCompacted {
                turn_id: None,
                replaced_from_seq: plan.replaced_from_seq,
                replaced_to_seq: plan.replaced_to_seq,
                summary_source: plan.summary_source,
                summary_text: plan.summary_text,
                estimated_tokens_before: Some(plan.estimated_tokens_before),
                estimated_tokens_after: Some(plan.estimated_tokens_after),
            },
        ));

        let assembled = LinearContextAssembler
            .assemble(&with_compaction, &AcceptEligibleCurator)
            .expect("assemble after compaction");
        assert_eq!(
            estimate_messages_tokens(&assembled.messages),
            plan.estimated_tokens_after
        );
        assert_eq!(assembled.messages.len(), 4);
        assert_eq!(
            assembled.messages[0],
            Message::text(Role::System, "Follow instructions strictly.")
        );
        assert_eq!(assembled.messages[1].role, Role::User);
        assert_eq!(
            assembled.messages[2],
            Message::text(Role::Assistant, "Recent answer one")
        );
        assert_eq!(
            assembled.messages[3],
            Message::text(Role::User, "Recent question two")
        );

        // Chained second compaction after adding more events subsumes the first summary cleanly,
        // and once only [ContextCompacted, kept_tail] remain, the infinite-loop guard returns None.
        let tiny_budget = ContextBudgetRequest {
            context_window_tokens: 64,
            reserve_output_tokens: Some(14),
            trigger_threshold_percent: Some(10),
            keep_recent_messages: Some(2),
            max_summary_bytes: Some(512),
        }
        .resolve()
        .expect("tiny budget");

        // Here active_conv is [ContextCompacted(6, 1..=3), seq 4, seq 5] -> prefix is ONLY ContextCompacted -> None!
        let noop_plan = plan_compaction(
            &with_compaction,
            EventSeq::new(7),
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &ContextAssemblyOptions::default(),
            &tiny_budget,
            &DeterministicLocalCompactor,
        )
        .expect("noop plan");
        assert!(noop_plan.is_none());

        // Adding 2 more events allows a second chained compaction that subsumes seq 6 and keeps seq 7 & 8!
        with_compaction.push(env(
            7,
            SessionEventPayload::UserInput {
                message: Message::text(Role::User, "Follow-up question ".repeat(10)),
                turn_id: None,
                source: None,
            },
        ));
        with_compaction.push(env(
            8,
            SessionEventPayload::UserInput {
                message: Message::text(Role::User, "Latest message"),
                turn_id: None,
                source: None,
            },
        ));
        let second_plan = plan_compaction(
            &with_compaction,
            EventSeq::new(9),
            &LinearContextAssembler,
            &AcceptEligibleCurator,
            &ContextAssemblyOptions::default(),
            &tiny_budget,
            &DeterministicLocalCompactor,
        )
        .expect("second plan")
        .expect("expected second chained compaction");
        assert_eq!(second_plan.replaced_from_seq, EventSeq::new(1));
        assert_eq!(second_plan.replaced_to_seq, EventSeq::new(5));

        with_compaction.push(env(
            9,
            SessionEventPayload::ContextCompacted {
                turn_id: None,
                replaced_from_seq: second_plan.replaced_from_seq,
                replaced_to_seq: second_plan.replaced_to_seq,
                summary_source: second_plan.summary_source,
                summary_text: second_plan.summary_text,
                estimated_tokens_before: Some(second_plan.estimated_tokens_before),
                estimated_tokens_after: Some(second_plan.estimated_tokens_after),
            },
        ));
        let final_assembled = LinearContextAssembler
            .assemble(&with_compaction, &AcceptEligibleCurator)
            .expect("assemble after chained compaction");
        assert_eq!(final_assembled.messages.len(), 4);
        assert_eq!(
            final_assembled.messages[0],
            Message::text(Role::System, "Follow instructions strictly.")
        );
        assert_eq!(final_assembled.messages[1].role, Role::User);
        assert!(
            matches!(
                &final_assembled.messages[1].parts[0],
                ContentPart::Text { text } if text.contains("prior_summary")
            ),
            "expected prior_summary carried forward: {:?}",
            final_assembled.messages[1]
        );
        assert_eq!(
            final_assembled.messages[3],
            Message::text(Role::User, "Latest message")
        );
    }
}
