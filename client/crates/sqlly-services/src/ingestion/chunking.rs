//! Normalization, chunking and token estimates. Pure functions so the lab UI
//! can preview chunk boundaries for several strategies side by side before a
//! run. Offsets are byte offsets into the normalized text and always fall on
//! UTF-8 character boundaries.

use serde::{Deserialize, Serialize};

use super::config::{ChunkingConfig, TokenizerConfig};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub ordinal: usize,
    pub text: String,
    pub start: usize,
    pub end: usize,
    /// Heading path (`Setup > Network`) for heading-aware chunks.
    pub section: Option<String>,
    /// Estimated with the configured tokenizer rule; not the model's count.
    pub token_estimate: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncationWarning {
    pub ordinal: usize,
    pub token_estimate: usize,
    pub max_input_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChunkPreview {
    pub chunking: ChunkingConfig,
    pub tokenizer: TokenizerConfig,
    pub chunks: Vec<Chunk>,
    pub total_token_estimate: usize,
    pub truncation_warnings: Vec<TruncationWarning>,
    pub estimate_note: String,
}

pub const TOKEN_ESTIMATE_NOTE: &str = "Token counts are estimates from the configured tokenizer rule, not the embedding model's own tokenizer.";

/// CRLF to LF, strip control characters other than newline and tab, trim
/// trailing spaces per line, collapse three or more blank lines to two, and
/// trim the ends. Content hashes are taken over this form, so whitespace-only
/// edits in the source do not trigger re-embedding.
pub fn normalize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut blank_run = 0usize;
    let mut line_start = 0usize;
    let mut chars = text.chars().peekable();

    let flush_line = |out: &mut String, line_start: &mut usize, blank_run: &mut usize| {
        let trimmed_len = out[*line_start..].trim_end().len();
        out.truncate(*line_start + trimmed_len);
        if trimmed_len == 0 {
            *blank_run += 1;
            if *blank_run > 1 {
                return;
            }
        } else {
            *blank_run = 0;
        }
        out.push('\n');
        *line_start = out.len();
    };

    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                flush_line(&mut out, &mut line_start, &mut blank_run);
            }
            '\n' => {
                flush_line(&mut out, &mut line_start, &mut blank_run);
            }
            c if !c.is_control() || c == '\t' => {
                out.push(c);
            }
            _ => {}
        }
    }
    flush_line(&mut out, &mut line_start, &mut blank_run);

    let trimmed_end = out.trim_end().len();
    out.truncate(trimmed_end);
    let trimmed_start = out.len() - out.trim_start().len();
    if trimmed_start > 0 {
        out.drain(..trimmed_start);
    }
    out
}

pub fn estimate_tokens(text: &str, tokenizer: &TokenizerConfig) -> usize {
    match tokenizer {
        TokenizerConfig::Whitespace => text.split_whitespace().count(),
        TokenizerConfig::CharsPerToken { chars_per_token } => {
            if !chars_per_token.is_finite() || *chars_per_token <= 0.0 {
                return text.split_whitespace().count();
            }
            let chars = text.chars().count() as f32;
            (chars / chars_per_token).ceil() as usize
        }
    }
}

pub fn chunk_text(
    text: &str,
    chunking: &ChunkingConfig,
    tokenizer: &TokenizerConfig,
) -> Vec<Chunk> {
    let mut chunks = match *chunking {
        ChunkingConfig::FixedChars {
            max_chars,
            overlap_chars,
        } => fixed_chars(text, 0, max_chars, overlap_chars, None),
        ChunkingConfig::FixedTokens {
            max_tokens,
            overlap_tokens,
        } => fixed_tokens(text, 0, max_tokens, overlap_tokens, tokenizer, None),
        ChunkingConfig::HeadingAware {
            max_tokens,
            overlap_tokens,
        } => sections(text)
            .into_iter()
            .flat_map(|section| {
                fixed_tokens(
                    &text[section.start..section.end],
                    section.start,
                    max_tokens,
                    overlap_tokens,
                    tokenizer,
                    section.path.clone(),
                )
            })
            .collect(),
    };
    for (ordinal, chunk) in chunks.iter_mut().enumerate() {
        chunk.ordinal = ordinal;
        chunk.token_estimate = estimate_tokens(&chunk.text, tokenizer);
    }
    chunks
}

pub fn truncation_warnings(
    chunks: &[Chunk],
    max_input_tokens: Option<usize>,
) -> Vec<TruncationWarning> {
    let Some(limit) = max_input_tokens else {
        return Vec::new();
    };
    chunks
        .iter()
        .filter(|chunk| chunk.token_estimate > limit)
        .map(|chunk| TruncationWarning {
            ordinal: chunk.ordinal,
            token_estimate: chunk.token_estimate,
            max_input_tokens: limit,
        })
        .collect()
}

/// Preview one strategy over `text` (normalized first).
pub fn preview_chunks(
    text: &str,
    chunking: &ChunkingConfig,
    tokenizer: &TokenizerConfig,
    max_input_tokens: Option<usize>,
) -> ChunkPreview {
    let normalized = normalize_text(text);
    preview_normalized_chunks(&normalized, chunking, tokenizer, max_input_tokens)
}

fn preview_normalized_chunks(
    normalized: &str,
    chunking: &ChunkingConfig,
    tokenizer: &TokenizerConfig,
    max_input_tokens: Option<usize>,
) -> ChunkPreview {
    let chunks = chunk_text(normalized, chunking, tokenizer);
    ChunkPreview {
        chunking: chunking.clone(),
        tokenizer: tokenizer.clone(),
        total_token_estimate: chunks.iter().map(|chunk| chunk.token_estimate).sum(),
        truncation_warnings: truncation_warnings(&chunks, max_input_tokens),
        chunks,
        estimate_note: TOKEN_ESTIMATE_NOTE.to_owned(),
    }
}

/// Side-by-side previews for the chunking lab.
pub fn compare_strategies(
    text: &str,
    strategies: &[ChunkingConfig],
    tokenizer: &TokenizerConfig,
    max_input_tokens: Option<usize>,
) -> Vec<ChunkPreview> {
    let normalized = normalize_text(text);
    strategies
        .iter()
        .map(|strategy| {
            preview_normalized_chunks(&normalized, strategy, tokenizer, max_input_tokens)
        })
        .collect()
}

fn fixed_chars(
    text: &str,
    base: usize,
    max_chars: usize,
    overlap_chars: usize,
    section: Option<String>,
) -> Vec<Chunk> {
    if max_chars == 0 || text.is_empty() {
        return Vec::new();
    }
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .chain(std::iter::once(text.len()))
        .collect();
    let total_chars = boundaries.len() - 1;
    let mut chunks = Vec::new();
    let mut start_char = 0usize;
    while start_char < total_chars {
        let mut end_char = (start_char + max_chars).min(total_chars);
        // Prefer to break at whitespace in the last fifth of the window.
        if end_char < total_chars {
            let floor = start_char + max_chars * 4 / 5;
            if let Some(space) = (floor..end_char)
                .rev()
                .find(|&c| text[boundaries[c]..].starts_with(char::is_whitespace))
            {
                end_char = space.max(start_char + 1);
            }
        }
        push_chunk(
            &mut chunks,
            text,
            base,
            boundaries[start_char],
            boundaries[end_char],
            &section,
        );
        if end_char >= total_chars {
            break;
        }
        start_char = end_char.saturating_sub(overlap_chars).max(start_char + 1);
    }
    chunks
}

fn fixed_tokens(
    text: &str,
    base: usize,
    max_tokens: usize,
    overlap_tokens: usize,
    tokenizer: &TokenizerConfig,
    section: Option<String>,
) -> Vec<Chunk> {
    if max_tokens == 0 {
        return Vec::new();
    }
    let words = word_spans(text);
    if words.is_empty() {
        return Vec::new();
    }
    let costs: Vec<f32> = match tokenizer {
        TokenizerConfig::Whitespace => vec![1.0; words.len()],
        TokenizerConfig::CharsPerToken { chars_per_token }
            if chars_per_token.is_finite() && *chars_per_token > 0.0 =>
        {
            words
                .iter()
                .map(|&(start, end)| {
                    (text[start..end].chars().count() + 1) as f32 / chars_per_token
                })
                .collect()
        }
        TokenizerConfig::CharsPerToken { .. } => vec![1.0; words.len()],
    };
    let mut chunks = Vec::new();
    let mut first = 0usize;
    while first < words.len() {
        let mut total = 0.0f32;
        let mut last = first;
        while last < words.len() {
            let next = total + costs[last];
            if next > max_tokens as f32 && last > first {
                break;
            }
            total = next;
            last += 1;
        }
        push_chunk(
            &mut chunks,
            text,
            base,
            words[first].0,
            words[last - 1].1,
            &section,
        );
        if last >= words.len() {
            break;
        }
        // Step back `overlap_tokens` worth of words, always making progress.
        let mut back = 0.0f32;
        let mut next_first = last;
        while next_first > first + 1 && back + costs[next_first - 1] <= overlap_tokens as f32 {
            back += costs[next_first - 1];
            next_first -= 1;
        }
        first = next_first;
    }
    chunks
}

fn push_chunk(
    chunks: &mut Vec<Chunk>,
    text: &str,
    base: usize,
    start: usize,
    end: usize,
    section: &Option<String>,
) {
    let slice = &text[start..end];
    let trimmed_start = start + (slice.len() - slice.trim_start().len());
    let trimmed_end = end - (slice.len() - slice.trim_end().len());
    if trimmed_start >= trimmed_end {
        return;
    }
    chunks.push(Chunk {
        ordinal: 0,
        text: text[trimmed_start..trimmed_end].to_owned(),
        start: base + trimmed_start,
        end: base + trimmed_end,
        section: section.clone(),
        token_estimate: 0,
    });
}

fn word_spans(text: &str) -> Vec<(usize, usize)> {
    let mut spans = Vec::new();
    let mut start = None;
    for (index, ch) in text.char_indices() {
        match (ch.is_whitespace(), start) {
            (true, Some(begin)) => {
                spans.push((begin, index));
                start = None;
            }
            (false, None) => start = Some(index),
            _ => {}
        }
    }
    if let Some(begin) = start {
        spans.push((begin, text.len()));
    }
    spans
}

struct Section {
    start: usize,
    end: usize,
    path: Option<String>,
}

/// Markdown ATX headings (`#` .. `######`) open sections; the path keeps the
/// enclosing headings. Text before the first heading is its own section.
fn sections(text: &str) -> Vec<Section> {
    let mut sections = Vec::new();
    let mut stack: Vec<(usize, String)> = Vec::new();
    let mut current_start = 0usize;
    let mut current_path: Option<String> = None;
    let mut offset = 0usize;
    for line in text.split_inclusive('\n') {
        if let Some((level, title)) = heading(line) {
            if offset > current_start {
                sections.push(Section {
                    start: current_start,
                    end: offset,
                    path: current_path.clone(),
                });
            }
            while stack.last().is_some_and(|(depth, _)| *depth >= level) {
                stack.pop();
            }
            stack.push((level, title));
            current_path = Some(
                stack
                    .iter()
                    .map(|(_, title)| title.as_str())
                    .collect::<Vec<_>>()
                    .join(" > "),
            );
            current_start = offset;
        }
        offset += line.len();
    }
    if text.len() > current_start {
        sections.push(Section {
            start: current_start,
            end: text.len(),
            path: current_path,
        });
    }
    sections
}

fn heading(line: &str) -> Option<(usize, String)> {
    let trimmed = line.trim_end();
    let level = trimmed.chars().take_while(|c| *c == '#').count();
    if level == 0 || level > 6 {
        return None;
    }
    let rest = &trimmed[level..];
    if !rest.starts_with(' ') {
        return None;
    }
    let title = rest.trim().trim_end_matches('#').trim();
    (!title.is_empty()).then(|| (level, title.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const WS: TokenizerConfig = TokenizerConfig::Whitespace;

    #[test]
    fn normalization_is_whitespace_insensitive() {
        assert_eq!(
            normalize_text("a  \r\nb\r\n\r\n\r\n\r\nc\u{0}"),
            normalize_text("a\nb\n\nc")
        );
    }

    #[test]
    fn fixed_tokens_respects_size_and_overlap() {
        let text = (0..10)
            .map(|i| format!("w{i}"))
            .collect::<Vec<_>>()
            .join(" ");
        let chunks = chunk_text(
            &text,
            &ChunkingConfig::FixedTokens {
                max_tokens: 4,
                overlap_tokens: 1,
            },
            &WS,
        );
        let texts: Vec<_> = chunks.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, ["w0 w1 w2 w3", "w3 w4 w5 w6", "w6 w7 w8 w9"]);
        for chunk in &chunks {
            assert_eq!(&text[chunk.start..chunk.end], chunk.text);
            assert!(chunk.token_estimate <= 4);
        }
    }

    #[test]
    fn fixed_chars_stays_on_char_boundaries() {
        let text = "héllo wörld ünïcode text that keeps going";
        let chunks = chunk_text(
            text,
            &ChunkingConfig::FixedChars {
                max_chars: 10,
                overlap_chars: 2,
            },
            &WS,
        );
        assert!(chunks.len() > 2);
        for chunk in &chunks {
            assert_eq!(&text[chunk.start..chunk.end], chunk.text);
            assert!(chunk.text.chars().count() <= 10);
        }
        assert_eq!(chunks.last().unwrap().end, text.len());
    }

    #[test]
    fn heading_aware_never_spans_sections() {
        let text =
            "intro words\n# Setup\nstep one two three\n## Network\nport eight\n# Billing\nplans";
        let chunks = chunk_text(
            text,
            &ChunkingConfig::HeadingAware {
                max_tokens: 50,
                overlap_tokens: 0,
            },
            &WS,
        );
        let sections: Vec<_> = chunks.iter().map(|c| c.section.as_deref()).collect();
        assert_eq!(
            sections,
            [
                None,
                Some("Setup"),
                Some("Setup > Network"),
                Some("Billing")
            ]
        );
        assert!(chunks[2].text.starts_with("## Network"));
    }

    #[test]
    fn truncation_warnings_use_configured_limit() {
        let preview = preview_chunks(
            "a b c d e f",
            &ChunkingConfig::FixedChars {
                max_chars: 100,
                overlap_chars: 0,
            },
            &WS,
            Some(3),
        );
        assert_eq!(preview.truncation_warnings.len(), 1);
        assert_eq!(preview.truncation_warnings[0].token_estimate, 6);
        let per_char = estimate_tokens(
            "abcdefgh",
            &TokenizerConfig::CharsPerToken {
                chars_per_token: 4.0,
            },
        );
        assert_eq!(per_char, 2);
    }

    #[test]
    fn guards_zero_chunk_size_and_non_positive_chars_per_token() {
        assert!(
            chunk_text(
                "hello world",
                &ChunkingConfig::FixedChars {
                    max_chars: 0,
                    overlap_chars: 0,
                },
                &WS,
            )
            .is_empty()
        );
        assert_eq!(
            estimate_tokens(
                "one two",
                &TokenizerConfig::CharsPerToken {
                    chars_per_token: 0.0,
                },
            ),
            2
        );
        assert_eq!(
            estimate_tokens(
                "one two",
                &TokenizerConfig::CharsPerToken {
                    chars_per_token: f32::NAN,
                },
            ),
            2
        );
    }
}
