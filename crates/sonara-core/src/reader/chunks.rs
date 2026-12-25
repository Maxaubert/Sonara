//! Split one text into the chunks of one item.
use crate::assembler::{is_spoken_char, is_wide_end, Chunk, ProseAssembler};
use crate::code_speech::{unmarked, CODE_LINE, CODE_START, SPOKEN};
use regex::Regex;
use std::sync::LazyLock;

/// A paragraph boundary in spoken text: a blank line.
static BLANK_LINE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]*\n").expect("valid"));

/// `text` without the spoken-form marker, and whether it had it.
fn spoken_form(text: &str) -> (bool, &str) {
    match text.strip_prefix(SPOKEN) {
        Some(t) => (true, t),
        None => (false, text),
    }
}

/// The paragraphs of text already in its spoken form, each a list of its
/// sentences: cut after `.`, `!` or `?` (and any closing quote or bracket)
/// before whitespace, or after a full-width end mark, nothing rewritten.
fn spoken_paragraphs(text: &str) -> Vec<Vec<String>> {
    BLANK_LINE
        .split(text)
        .map(|para| {
            let mut out = Vec::new();
            let mut cur = String::new();
            let chars: Vec<char> = para.chars().collect();
            for (i, c) in chars.iter().enumerate() {
                cur.push(*c);
                let end = matches!(c, '.' | '!' | '?')
                    || (matches!(c, '"' | '\'' | ')' | ']' | '\u{201D}' | '\u{2019}')
                        && i > 0
                        && matches!(chars[i - 1], '.' | '!' | '?'));
                if (end && chars.get(i + 1).is_none_or(|n| n.is_whitespace()))
                    || is_wide_end(&cur, &chars[i + 1..])
                {
                    out.push(std::mem::take(&mut cur));
                }
            }
            out.push(cur);
            out.into_iter()
                .map(|s| s.split_whitespace().collect::<Vec<_>>().join(" "))
                .filter(|s| s.chars().any(is_spoken_char))
                .collect::<Vec<_>>()
        })
        .filter(|p| !p.is_empty())
        .collect()
}

/// A run of prose, or one marked code chunk (#295).
enum Seg<'a> {
    Prose(&'a str),
    Code(&'a str),
}

/// `text` cut into prose and marked code chunks: a code chunk runs from
/// its marker (`code_speech::CODE_LINE` or `CODE_START`) to the end of its
/// line or the next marker.
fn segments(text: &str) -> Vec<Seg<'_>> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find([CODE_LINE, CODE_START]) {
        out.push(Seg::Prose(&rest[..at]));
        let marker = rest[at..].chars().next().map_or(1, char::len_utf8);
        let body = &rest[at + marker..];
        let end = body
            .find(['\n', CODE_LINE, CODE_START])
            .unwrap_or(body.len());
        out.push(Seg::Code(rest[at..at + marker + end].trim_end()));
        rest = &body[end..];
    }
    out.push(Seg::Prose(rest));
    out
}

/// The spoken chunks of `text`: the M1 assembler and text rules run over the
/// whole text as one final delta, so one item = one text and its chunks are
/// its spoken sentences. Paragraph breaks do not create chunks. A marked
/// code chunk (#295) is a chunk of its own, kept as written (with its
/// marker, which tells the reader to read it as code). Empty when nothing
/// in the text is speakable.
pub fn split_chunks(text: &str) -> Vec<String> {
    let (spoken, text) = spoken_form(text);
    let mut out = Vec::new();
    for seg in segments(text) {
        match seg {
            Seg::Prose(t) if spoken => out.extend(spoken_paragraphs(t).into_iter().flatten()),
            Seg::Prose(t) => out.extend(prose_chunks(t)),
            Seg::Code(c) if !unmarked(c).trim().is_empty() => out.push(c.to_string()),
            Seg::Code(_) => {}
        }
    }
    out
}

fn prose_chunks(text: &str) -> Vec<String> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    ProseAssembler::new()
        .feed(text, 0, true)
        .into_iter()
        .filter_map(|c| match c {
            Chunk::Text(s) | Chunk::Code { summary: s, .. } if !s.trim().is_empty() => Some(s),
            _ => None,
        })
        .collect()
}

/// The spoken paragraphs of `text`, each a list of its sentences (the
/// assembler and text rules as `split_chunks`).
fn paragraphs(text: &str, spoken: bool) -> Vec<Vec<String>> {
    if spoken {
        return spoken_paragraphs(text);
    }
    let mut out: Vec<Vec<String>> = Vec::new();
    let mut cur: Vec<String> = Vec::new();
    for c in ProseAssembler::new().feed(text, 0, true) {
        match c {
            Chunk::Text(s) | Chunk::Code { summary: s, .. } if !s.trim().is_empty() => cur.push(s),
            Chunk::ParagraphBreak if !cur.is_empty() => out.push(std::mem::take(&mut cur)),
            _ => {}
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// The chunks of `text` in send mode `message` (#235): one chunk, its
/// paragraphs joined with a blank line and its sentences with a space,
/// unless it is longer than `max` (characters, or UTF-8 bytes with
/// `bytes`). Then it is cut at paragraph boundaries, and inside a
/// paragraph that does not fit at sentence boundaries, into as few chunks
/// as possible: when cutting only between paragraphs would need more
/// chunks than cutting anywhere between sentences, the fewest chunks win.
/// A sentence longer than `max` stays whole (the engine splits it at
/// words). A marked code chunk (#295) is always a chunk of its own, so it
/// gets the code speed and its pause. Empty when nothing in the text is
/// speakable.
pub fn pack_message(text: &str, max: usize, bytes: bool) -> Vec<String> {
    let (spoken, text) = spoken_form(text);
    let mut out = Vec::new();
    for seg in segments(text) {
        match seg {
            Seg::Prose(t) if !t.trim().is_empty() => out.extend(pack_prose(t, max, bytes, spoken)),
            Seg::Code(c) if !unmarked(c).trim().is_empty() => out.push(c.to_string()),
            _ => {}
        }
    }
    out
}

fn pack_prose(text: &str, max: usize, bytes: bool, spoken: bool) -> Vec<String> {
    let size = |s: &str| if bytes { s.len() } else { s.chars().count() };
    let max = max.max(1);
    let paras = paragraphs(text, spoken);
    // Every sentence, with whether it starts a paragraph.
    let units: Vec<(bool, &str)> = paras
        .iter()
        .flat_map(|p| p.iter().enumerate().map(|(i, s)| (i == 0, s.as_str())))
        .collect();
    let join = |cur: &str, start: bool, s: &str| {
        if cur.is_empty() {
            s.to_string()
        } else if start {
            format!("{cur}\n\n{s}")
        } else {
            format!("{cur} {s}")
        }
    };
    // Fewest chunks: fill each up to the limit, sentence by sentence.
    let pack = |units: &[(bool, &str)]| -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        for &(start, s) in units {
            let next = join(&cur, start, s);
            if !cur.is_empty() && size(&next) > max {
                out.push(std::mem::replace(&mut cur, s.to_string()));
            } else {
                cur = next;
            }
        }
        if !cur.is_empty() {
            out.push(cur);
        }
        out
    };
    let fewest = pack(&units);
    if fewest.len() <= 1 {
        return fewest;
    }
    // Paragraphs first: a chunk ends only between paragraphs, except
    // inside a paragraph that does not fit in a chunk of its own.
    let mut by_para: Vec<String> = Vec::new();
    let mut cur = String::new();
    for p in &paras {
        let whole = p.join(" ");
        let next = join(&cur, true, &whole);
        if size(&next) <= max {
            cur = next;
            continue;
        }
        if !cur.is_empty() {
            by_para.push(std::mem::take(&mut cur));
        }
        if size(&whole) <= max {
            cur = whole;
        } else {
            let us: Vec<(bool, &str)> = p.iter().map(|s| (false, s.as_str())).collect();
            let mut parts = pack(&us);
            cur = parts.pop().unwrap_or_default();
            by_para.extend(parts);
        }
    }
    if !cur.is_empty() {
        by_para.push(cur);
    }
    if by_para.len() <= fewest.len() {
        by_para
    } else {
        fewest
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spoken_text_is_cut_at_full_width_marks() {
        let said = |t: &str| split_chunks(&format!("{SPOKEN}{t}"));
        assert_eq!(
            said("準備ができました。次に進みますか？！はい"),
            vec!["準備ができました。", "次に進みますか？！", "はい"]
        );
        assert_eq!(
            said("「はい。」彼は笑った。"),
            vec!["「はい。」", "彼は笑った。"]
        );
        assert_eq!(
            said("彼は\"はい。\" と言った。"),
            vec!["彼は\"はい。\"", "と言った。"]
        );
        assert_eq!(said("It is 3.5. Next"), vec!["It is 3.5.", "Next"]);
    }
}
