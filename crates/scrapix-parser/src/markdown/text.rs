//! Markdown to plain text, in one pass whatever the text holds.

use std::collections::HashMap;

use super::fence_at;

/// Extract plain text from markdown (strip all formatting).
///
/// Code keeps its text, and so do addresses. `*` and `_` are only removed
/// in pairs around text, as emphasis: the ones of `max_tokens`, `2*3` or
/// `*.rs` stay.
pub fn markdown_to_text(markdown: &str) -> String {
    let mut result = String::new();
    // Lines that emphasis, links and code spans can run over, joined.
    let mut paragraph = String::new();
    let mut fence = None;

    for line in markdown.lines() {
        if let Some(open) = &fence {
            if fence_at(line).is_some_and(|close| close.closes(open)) {
                fence = None;
            } else {
                result.push_str(line);
                result.push('\n');
            }
            continue;
        }
        fence = fence_at(line);
        if fence.is_some() {
            push_paragraph(&mut result, &mut paragraph);
            continue;
        }

        let block = block_text(line);
        // A list item, a heading, a table row or a quote stands on its own.
        if block.text.is_empty() || block.starts {
            push_paragraph(&mut result, &mut paragraph);
        }
        if !paragraph.is_empty() {
            paragraph.push(' ');
        }
        paragraph.push_str(block.text);
        if block.ends {
            push_paragraph(&mut result, &mut paragraph);
        }
    }
    push_paragraph(&mut result, &mut paragraph);
    result
}

struct Block<'a> {
    /// The line without its heading or list marker.
    text: &'a str,
    /// Whether it cannot continue the line before.
    starts: bool,
    /// Whether the next line cannot continue it.
    ends: bool,
}

fn block_text(line: &str) -> Block<'_> {
    let block = |text, starts, ends| Block { text, starts, ends };
    if line.starts_with('#') {
        return block(line.trim_start_matches('#').trim(), true, true);
    }
    let line = line.trim();
    if line.starts_with('|') || line.starts_with('>') {
        return block(line, true, true);
    }
    // `***` and `___` are rules.
    let mark = line.chars().next().filter(|c| matches!(c, '*' | '_'));
    if mark.is_some_and(|mark| line.chars().all(|c| c == mark || c == ' ')) {
        return block("", true, true);
    }
    if let Some(item) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
        return block(item.trim_start(), true, false);
    }
    let after_digits = line.trim_start_matches(|c: char| c.is_ascii_digit());
    match after_digits.strip_prefix(". ") {
        Some(item) if after_digits.len() < line.len() => block(item.trim_start(), true, false),
        _ => block(line, false, false),
    }
}

/// Move `paragraph` to `result`, its inline formatting removed.
fn push_paragraph(result: &mut String, paragraph: &mut String) {
    let start = result.len();
    if start > 0 {
        result.push(' ');
    }
    let text_start = result.len();
    push_inline_text(result, paragraph);
    paragraph.clear();
    if result[text_start..].trim().is_empty() {
        result.truncate(start);
    }
}

/// A run of `*` or of `_`.
struct Emphasis {
    at: usize,
    len: usize,
    /// How many of its marks are emphasis, to remove.
    removed: usize,
    /// Inside a word: `2*3`.
    in_word: bool,
}

fn push_inline_text(out: &mut String, text: &str) {
    if !text.contains(['*', '_', '[', '`', '\\']) {
        out.push_str(text);
        return;
    }
    let bytes = text.as_bytes();
    let code_ends = code_span_ends(bytes);
    // What to leave out.
    let mut removed: Vec<(usize, usize)> = Vec::new();
    let mut emphases: Vec<Emphasis> = Vec::new();
    // The runs still to be closed (in `emphases`), of `*` and of `_`.
    let mut open: [Vec<usize>; 2] = [Vec::new(), Vec::new()];
    let mut brackets: Vec<usize> = Vec::new();
    let mut has_closing = true;

    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'`' => {
                let run = run_length(bytes, at);
                at = code_ends.get(&at).copied().unwrap_or(at + run);
            }
            b'\\' if bytes.get(at + 1).is_some_and(|b| is_escapable(*b)) => {
                removed.push((at, at + 1));
                at += 2;
            }
            b'h' if starts_address(text, at) => at = address_end(bytes, at),
            b'[' => {
                brackets.push(at);
                at += 1;
            }
            b']' => {
                let bracket = brackets.pop();
                let end = match bracket {
                    Some(_) if has_closing && bytes.get(at + 1) == Some(&b'(') => {
                        let end = text[at..].find(')');
                        has_closing = end.is_some();
                        end.map(|end| at + end + 1)
                    }
                    _ => None,
                };
                if let (Some(start), Some(end)) = (bracket, end) {
                    let is_image = start > 0 && bytes[start - 1] == b'!';
                    removed.push((start - usize::from(is_image), start + 1));
                    removed.push((at, end));
                    at = end;
                } else {
                    at += 1;
                }
            }
            mark @ (b'*' | b'_') => {
                let len = run_length(bytes, at);
                let before = text[..at].chars().next_back();
                let after = text[at + len..].chars().next();
                emphases.push(Emphasis {
                    at,
                    len,
                    removed: 0,
                    in_word: before.is_some_and(is_word) && after.is_some_and(is_word),
                });
                let open = &mut open[usize::from(mark == b'_')];
                pair_emphasis(&mut emphases, open, mark, before, after);
                at += len;
            }
            _ => at += 1,
        }
    }

    removed.extend(
        emphases
            .iter()
            .filter(|run| run.removed > 0)
            .map(|run| (run.at, run.at + run.removed)),
    );
    removed.sort_unstable();
    let mut kept_from = 0;
    for (start, end) in removed {
        out.push_str(&text[kept_from..start]);
        kept_from = end;
    }
    out.push_str(&text[kept_from..]);
}

/// Close with the last of `emphases` the runs it can close, then leave it
/// open if it can open.
fn pair_emphasis(
    emphases: &mut [Emphasis],
    open: &mut Vec<usize>,
    mark: u8,
    before: Option<char>,
    after: Option<char>,
) {
    let Some((run, earlier)) = emphases.split_last_mut() else {
        return;
    };
    // `**/*.rs` is a path. A `_` in a word is part of it.
    let is_text = |c: Option<char>| c.is_some_and(|c| !c.is_whitespace() && c != '/');
    if before == Some('/') || after == Some('/') || (mark == b'_' && run.in_word) {
        return;
    }
    if is_text(before) && (mark == b'*' || !after.is_some_and(is_word)) {
        while run.removed < run.len {
            let Some(opening) = open.last().and_then(|&i| earlier.get_mut(i)) else {
                break;
            };
            let pairs = (run.len - run.removed).min(opening.len - opening.removed);
            // `2*3 and 4*5`
            if pairs == 1 && run.in_word && opening.in_word {
                break;
            }
            run.removed += pairs;
            opening.removed += pairs;
            if opening.removed == opening.len {
                open.pop();
            }
        }
    }
    if run.removed < run.len && is_text(after) && (mark == b'*' || !before.is_some_and(is_word)) {
        open.push(earlier.len());
    }
}

/// Whether `c` makes words with the characters around it. Chinese, Japanese
/// and Korean are written without spaces: emphasis starts anywhere.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() && c < '\u{2E80}'
}

/// What a `\` before it escapes: what the HTML conversion escapes, and what
/// is formatting here.
fn is_escapable(byte: u8) -> bool {
    matches!(
        byte,
        b'\\' | b'*' | b'_' | b'~' | b'<' | b'>' | b'[' | b']' | b'`' | b'#' | b'+' | b'-' | b'='
    )
}

fn run_length(bytes: &[u8], at: usize) -> usize {
    bytes[at..].iter().take_while(|&&b| b == bytes[at]).count()
}

/// Where the code span that each run of backticks opens ends: after the next
/// run as long.
fn code_span_ends(bytes: &[u8]) -> HashMap<usize, usize> {
    let mut ends = HashMap::new();
    let mut last_of_length: HashMap<usize, usize> = HashMap::new();
    let mut at = 0;
    while let Some(offset) = bytes[at..].iter().position(|&b| b == b'`') {
        at += offset;
        let len = run_length(bytes, at);
        if let Some(start) = last_of_length.insert(len, at) {
            ends.insert(start, at + len);
        }
        at += len;
    }
    ends
}

fn starts_address(text: &str, at: usize) -> bool {
    let rest = &text.as_bytes()[at..];
    (rest.starts_with(b"https://") || rest.starts_with(b"http://"))
        && !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric())
}

/// The end of the address at `at`, without the `_` that may close an
/// emphasis around it.
fn address_end(bytes: &[u8], at: usize) -> usize {
    let len = bytes[at..]
        .iter()
        .take_while(|&&b| {
            !b.is_ascii_whitespace()
                && !matches!(b, b'*' | b'<' | b'>' | b'"' | b'`' | b')' | b']' | b'\\')
        })
        .count();
    let address = &bytes[at..at + len];
    at + len - address.iter().rev().take_while(|&&b| b == b'_').count()
}
