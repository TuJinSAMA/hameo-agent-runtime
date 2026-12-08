use serde::Deserialize;

/// Output extraction format requested for fetched web pages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebExtractFormat {
    #[default]
    Markdown,
    Text,
    Raw,
}

/// Extracted web page title and normalized body text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedPage {
    pub title: Option<String>,
    pub content: String,
}

/// Extracts readable markdown, plain text, or raw body from an HTML payload in pure safe Rust.
#[must_use]
pub fn extract_html_content(html: &str, format: WebExtractFormat) -> ExtractedPage {
    if format == WebExtractFormat::Raw {
        return ExtractedPage {
            title: extract_title(html),
            content: html.to_owned(),
        };
    }

    let title = extract_title(html);
    let cleaned = strip_ignored_blocks(html);
    let mut out = String::with_capacity(cleaned.len().min(32 * 1024));
    let markdown = format == WebExtractFormat::Markdown;

    let bytes = cleaned.as_bytes();
    let mut idx = 0usize;
    let mut in_pre = false;

    while idx < bytes.len() {
        if bytes[idx] == b'<'
            && let Some(rel_end) = cleaned[idx..].find('>')
        {
            let raw_tag = &cleaned[idx + 1..idx + rel_end];
            let tag = parse_tag_name(raw_tag);
            let is_closing = raw_tag.trim_start().starts_with('/');

            match tag.as_str() {
                "pre" => {
                    if markdown {
                        ensure_newline(&mut out);
                        out.push_str("```\n");
                    } else {
                        ensure_newline(&mut out);
                    }
                    in_pre = !is_closing;
                }
                "br" => out.push('\n'),
                "p" | "div" | "section" | "article" | "header" | "footer" | "main" | "nav"
                | "tr" | "blockquote" => {
                    if is_closing {
                        ensure_double_newline(&mut out);
                    } else {
                        ensure_newline(&mut out);
                    }
                }
                "li" => {
                    if !is_closing {
                        ensure_newline(&mut out);
                        out.push_str("- ");
                    } else {
                        ensure_newline(&mut out);
                    }
                }
                "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                    if !is_closing {
                        ensure_double_newline(&mut out);
                        if markdown {
                            let level = usize::from(tag.as_bytes()[1].saturating_sub(b'0'));
                            for _ in 0..level {
                                out.push('#');
                            }
                            out.push(' ');
                        }
                    } else {
                        ensure_double_newline(&mut out);
                    }
                }
                "td" | "th"
                    if !is_closing && !out.ends_with(['\n', ' ', '\t']) && !out.is_empty() =>
                {
                    out.push('\t');
                }
                _ => {}
            }

            idx += rel_end + 1;
            continue;
        }

        let next_lt = cleaned[idx..]
            .find('<')
            .map_or(cleaned.len(), |off| idx + off);
        let text_chunk = &cleaned[idx..next_lt];
        let decoded = decode_html_entities(text_chunk);
        if in_pre {
            out.push_str(&decoded);
        } else {
            append_normalized_inline(&mut out, &decoded);
        }
        idx = next_lt;
    }

    let normalized = collapse_excess_blank_lines(&out);
    ExtractedPage {
        title,
        content: normalized,
    }
}

fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start_tag = lower.find("<title")?;
    let after_open = html[start_tag..].find('>')? + start_tag + 1;
    let end_tag = lower[after_open..].find("</title>")? + after_open;
    let raw = decode_html_entities(&html[after_open..end_tag]);
    let trimmed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn strip_ignored_blocks(html: &str) -> String {
    let mut current = strip_delimited_case_insensitive(html, "<!--", "-->");
    for tag in ["script", "style", "noscript", "svg", "title"] {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        current = strip_tag_pair(&current, &open, &close);
    }
    current
}

fn strip_delimited_case_insensitive(input: &str, open: &str, close: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(open) {
        out.push_str(&rest[..pos]);
        let after_open = &rest[pos + open.len()..];
        if let Some(end) = after_open.find(close) {
            rest = &after_open[end + close.len()..];
        } else {
            return out;
        }
    }
    out.push_str(rest);
    out
}

fn strip_tag_pair(input: &str, open_prefix: &str, close_tag: &str) -> String {
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;

    while let Some(rel_start) = lower[cursor..].find(open_prefix) {
        let start = cursor + rel_start;
        let after_prefix = start + open_prefix.len();
        let valid_boundary = input[after_prefix..]
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_whitespace() || ch == '>' || ch == '/');
        if !valid_boundary {
            out.push_str(&input[cursor..after_prefix]);
            cursor = after_prefix;
            continue;
        }

        out.push_str(&input[cursor..start]);
        let Some(open_end_rel) = lower[after_prefix..].find('>') else {
            return out;
        };
        let content_start = after_prefix + open_end_rel + 1;
        if let Some(close_rel) = lower[content_start..].find(close_tag) {
            cursor = content_start + close_rel + close_tag.len();
        } else {
            return out;
        }
    }

    out.push_str(&input[cursor..]);
    out
}

fn parse_tag_name(raw_tag: &str) -> String {
    let trimmed = raw_tag.trim().trim_start_matches('/').trim_start();
    trimmed
        .split(|c: char| c.is_ascii_whitespace() || c == '/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn ensure_newline(out: &mut String) {
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
}

fn ensure_double_newline(out: &mut String) {
    if out.is_empty() {
        return;
    }
    if out.ends_with("\n\n") {
        return;
    }
    if out.ends_with('\n') {
        out.push('\n');
    } else {
        out.push_str("\n\n");
    }
}

fn append_normalized_inline(out: &mut String, text: &str) {
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty() && !out.ends_with(['\n', ' ']);
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    if pending_space {
        out.push(' ');
    }
}

fn collapse_excess_blank_lines(text: &str) -> String {
    let mut lines = Vec::new();
    let mut blank_run = 0usize;
    for line in text.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push(String::new());
            }
        } else {
            blank_run = 0;
            lines.push(trimmed_end.to_owned());
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        let _ = lines.pop();
    }
    lines.join("\n")
}

fn decode_html_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp_idx) = rest.find('&') {
        out.push_str(&rest[..amp_idx]);
        let after_amp = &rest[amp_idx + 1..];
        if let Some(semi_idx) = after_amp.find(';')
            && semi_idx > 0
            && semi_idx <= 12
        {
            let entity = &after_amp[..semi_idx];
            if let Some(decoded) = decode_single_entity(entity) {
                out.push(decoded);
                rest = &after_amp[semi_idx + 1..];
                continue;
            }
        }
        out.push('&');
        rest = after_amp;
    }
    out.push_str(rest);
    out
}

fn decode_single_entity(entity: &str) -> Option<char> {
    match entity {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" | "#39" | "#x27" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            if let Some(hex) = entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
            {
                u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
            } else if let Some(dec) = entity.strip_prefix('#') {
                dec.parse::<u32>().ok().and_then(char::from_u32)
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::WebExtractFormat;
    use super::extract_html_content;

    #[test]
    fn title_text_is_not_duplicated_into_body() {
        let page = extract_html_content(
            "<html><head><title>Smoke</title></head><body><p>OK</p></body></html>",
            WebExtractFormat::Markdown,
        );
        assert_eq!(page.title.as_deref(), Some("Smoke"));
        assert_eq!(page.content, "OK");
    }

    #[test]
    fn omitted_head_end_tag_keeps_body() {
        let page = extract_html_content(
            "<html><head><title>T</title><body><p>Body</p></body></html>",
            WebExtractFormat::Text,
        );
        assert_eq!(page.title.as_deref(), Some("T"));
        assert_eq!(page.content, "Body");
    }
}
