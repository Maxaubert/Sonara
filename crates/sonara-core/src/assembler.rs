//! Assemble streamed text deltas into complete, speakable chunks.
//!
//! PURE: no I/O. Splits prose into sentences and turns each triple-backtick
//! fenced code block into its spoken announcement, its lines as read aloud
//! and its end (`code_speech`, #290, #295). Port of the retired
//! Python plugin's `assembler.py` (removed in #248), method for method; the
//! golden fixtures (`tests/fixtures/text_rules`) are the contract.
//!
//! Offsets (`emitted`, slice points into `buf` and `pending`) are BYTE offsets
//! into UTF-8 strings where Python uses code-point offsets. Every slice point
//! comes from `find`, a regex match end, or `len() - remainder.len()`, so each
//! one is a char boundary; `stabilize_ordinals` only swaps ASCII '.' for ':',
//! so it keeps byte lengths and boundaries exactly as Python keeps char counts.
use crate::code_speech;
use crate::table;
use crate::text::{normalize_for_speech, stabilize_ordinals};
use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

const FENCE: &str = "```";

/// A letter or digit in any script: a chunk without one is not speakable.
/// Not the emoji Unicode counts as letters (the information sign, circled M
/// and the squared A, B, O and P).
pub(crate) fn is_spoken_char(c: char) -> bool {
    c.is_alphanumeric() && !matches!(c, 'ℹ' | 'Ⓜ' | '\u{1F130}'..='\u{1F189}')
}

// A complete sentence ends at . ! or ? (plus any closing quotes/brackets/
// markdown markers) followed by WHITESPACE. Requiring the whitespace keeps
// intra-token dots intact ("3.14", "daemon.py:123", "v2.1.3") and stops a
// delta boundary that happens to land right after a period from emitting a
// premature half-sentence; the trailing fragment is delivered by the final
// flush instead (#56). `[\s\x1C-\x1F]` is Python's `\s` (see text.rs).
// The full-width marks of Chinese and Japanese end a sentence without a
// space; then only a closing mark that cannot open one goes with them.
static SENTENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?s)(.+?(?:[.!?]["'’”)\]*_`]*[\s\x1C-\x1F]+|[。！？]+(?:["'’”)\]*_`」』）】]*(?:[\s\x1C-\x1F]+|\z)|[’”)\]」』）】]*)))"#,
    )
    .unwrap()
});
/// A full-width sentence end (U+3002, U+FF01, U+FF1F).
const WIDE_END: [char; 3] = ['。', '！', '？'];
/// Marks that close a sentence after its full-width end, with no space.
const WIDE_CLOSE: [char; 8] = ['’', '”', ')', ']', '」', '』', '）', '】'];

/// What may still belong to a sentence after its full-width end.
fn is_wide_tail(c: char) -> bool {
    WIDE_END.contains(&c) || WIDE_CLOSE.contains(&c) || matches!(c, '"' | '\'' | '*' | '_' | '`')
}

/// `cur` ends a sentence at a full-width mark, with `rest` after it: the
/// same cut as `SENTENCE`, for text in its spoken form.
pub(crate) fn is_wide_end(cur: &str, rest: &[char]) -> bool {
    if !cur[cur.trim_end_matches(is_wide_tail).len()..].contains(WIDE_END) {
        return false;
    }
    match rest.first() {
        Some(c) if WIDE_END.contains(c) || WIDE_CLOSE.contains(c) => false,
        // A quote closes the sentence before a space, else it opens the next.
        Some(c) if is_wide_tail(*c) => rest
            .iter()
            .find(|c| !is_wide_tail(**c))
            .is_some_and(|c| !c.is_whitespace()),
        _ => true,
    }
}
// A list item's first line, after `stabilize_ordinals` ("3. " is "3: "):
// a bullet or an ordinal, then a space (#324).
static LIST_ITEM: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*(?:[-*+\u{2022}]|\d{1,3}:)[ \t]+\S").unwrap());
// A paragraph boundary = a blank line. We split the RAW buffer on this (before
// cleaning collapses whitespace) so the boundary survives even when the
// blank line straddles two streamed deltas. feed() yields ParagraphBreak between
// paragraphs so the daemon can group history by paragraph (the nav 'item' unit).
static PARA: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\n[ \t]*\n").unwrap());
// What may stand before a fence on its line: indent, and one list marker.
static FENCE_LEAD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[ \t]*((?:[-*+]|\d{1,3}[.)])[ \t]+)?$").unwrap());

/// One unit of `ProseAssembler::feed` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Chunk {
    /// A cleaned, speakable chunk (a sentence or a line).
    Text(String),
    /// A fenced code block, apart from the prose so a reader can skip it
    /// (#214): its announcement ("Python code block, 3 lines."), its
    /// spoken lines ("Line 1. ...", blank ones left out but counted) and
    /// its end ("End of Python code."), #295.
    Code {
        summary: String,
        lines: Vec<String>,
        end: String,
    },
    /// Emitted between paragraphs (Python's PARAGRAPH_BREAK sentinel).
    ParagraphBreak,
}

/// A fence without a language (or marked as text) whose lines are mostly
/// words is prose, not code (#315: a draft prompt was read "Line one. You
/// are Claude, comma, ..."). A prose line has three or more words and no
/// code characters; at least eight words in all, two in three of the lines
/// that have text are prose lines, and some line reads as a sentence (a
/// full stop or a comma: a list of shell commands has neither).
fn prose_fence(lang: &str, lines: &[String]) -> bool {
    const TEXT: &[&str] = &[
        "",
        "text",
        "txt",
        "plain",
        "plaintext",
        "markdown",
        "md",
        "prompt",
    ];
    if !TEXT.contains(&lang.to_ascii_lowercase().as_str()) {
        return false;
    }
    let code = |l: &str| {
        l.contains(['{', '}', ';', '=', '<', '>', '$', '\\', '`', '|'])
            || ["()", "::", "->", "=>", "&&"].iter().any(|s| l.contains(s))
    };
    let words = |l: &str| {
        l.split_whitespace()
            .filter(|w| w.chars().any(char::is_alphabetic))
            .count()
    };
    let filled: Vec<&String> = lines.iter().filter(|l| !l.trim().is_empty()).collect();
    let prose = filled.iter().filter(|l| words(l) >= 3 && !code(l)).count();
    let total: usize = filled.iter().map(|l| words(l)).sum();
    let sentence = filled.iter().any(|l| {
        let t = l.trim_end();
        t.contains(". ") || t.contains(", ") || t.ends_with(['.', '?', '!'])
    });
    total >= 8 && sentence && prose * 3 >= filled.len() * 2
}

/// The lines of a prose fence as text: a line without end punctuation
/// ends there when the next line starts something new (a capital, a
/// bullet, a number: "How you talk" over a list), and runs on when the
/// next line continues in lower case (a hard-wrapped sentence).
fn prose_lines(lines: &[String]) -> String {
    let starts_new = |l: &str| {
        let t = l.trim_start();
        t.starts_with(['-', '*', '+', '#'])
            || t.starts_with(|c: char| c.is_uppercase() || c.is_ascii_digit())
    };
    let mut out = String::new();
    for (i, line) in lines.iter().enumerate() {
        out.push_str(line.trim_end());
        let next = lines.get(i + 1).map(String::as_str).unwrap_or("");
        let open =
            !line.trim().is_empty() && !line.trim_end().ends_with(['.', '!', '?', ':', ';', ',']);
        if open && (next.trim().is_empty() || starts_new(next)) {
            out.push('.');
        }
        out.push('\n');
    }
    out
}

/// Python `str.isspace()`: Unicode White_Space plus U+001C..U+001F.
fn is_py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// Python `str.strip()` with no arguments.
fn py_strip(s: &str) -> &str {
    s.trim_matches(is_py_space)
}

/// Python `str.splitlines()`: splits on \n, \r\n, \r, \x0b, \x0c, \x1c, \x1d,
/// \x1e, \x85, U+2028 and U+2029; a trailing terminator adds no empty item.
fn split_lines(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = s.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        let end = match c {
            '\r' => {
                if let Some(&(_, '\n')) = chars.peek() {
                    chars.next();
                    i + 2
                } else {
                    i + 1
                }
            }
            '\n' | '\u{0b}' | '\u{0c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => i + c.len_utf8(),
            _ => continue,
        };
        out.push(&s[start..i]);
        start = end;
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

#[derive(Default)]
pub struct ProseAssembler {
    seen: HashSet<u32>,
    /// pending prose text (RAW, outside fences)
    buf: String,
    /// bytes of the CURRENT paragraph's RAW text already emitted
    emitted: usize,
    /// raw tail not yet split into a line/fence token
    pending: String,
    in_fence: bool,
    /// backticks in the opening run: only a run at least this long closes
    fence_ticks: usize,
    /// the list marker before the opening run, taken out of the prose
    fence_marker: String,
    fence_lang: String,
    fence_lines: Vec<String>,
    /// have we consumed the opening info-string line?
    fence_opened_line: bool,
    /// the last block's final index and the indices it had, kept after its
    /// final so a delta that missed it is read at once (#9)
    done: Option<(u32, HashSet<u32>)>,
    /// the last chunk out was a ParagraphBreak (no two in a row)
    last_break: bool,
}

impl ProseAssembler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, delta: &str, index: u32, is_final: bool) -> Vec<Chunk> {
        let out = self.feed_block(delta, index, is_final);
        // A fence close and the blank line after it both end a paragraph.
        let mut kept = Vec::with_capacity(out.len());
        for c in out {
            let brk = c == Chunk::ParagraphBreak;
            if !(brk && self.last_break) {
                kept.push(c);
            }
            self.last_break = brk;
        }
        kept
    }

    fn feed_block(&mut self, delta: &str, index: u32, is_final: bool) -> Vec<Chunk> {
        let mut out = Vec::new();
        // A delta that missed its block's final (given up on and released
        // late) is read at once, never held to run into the next block (#9).
        // Index 0 always starts a block: a late index 0 cannot be told
        // from the next block's first delta.
        if let Some((final_index, had)) = &mut self.done {
            if index > 0 && index < *final_index && had.insert(index) {
                self.pending.push_str(delta);
                out.extend(self.consume(true));
                out.extend(self.flush_prose());
                return out;
            }
            self.done = None;
        }
        if index == 0 && !self.seen.is_empty() {
            // A NEW message block restarts at index 0. A lost final from the
            // previous block would otherwise leave seen poisoned and every
            // colliding delta of the new block silently DROPPED (deep audit
            // #25), or its held tail glued to the new text (#9). Flush the
            // stale block and start fresh; a true duplicate first delta
            // re-speaks at worst, never drops.
            out.extend(self.consume(true));
            out.extend(self.flush_prose());
            self.reset();
        }
        if self.seen.contains(&index) {
            // still honor a final flush even on a duplicate index, with
            // what waits in pending (an open fence, held backticks, #29)
            if is_final {
                out.extend(self.finish(index));
            }
            return out;
        }
        self.seen.insert(index);

        self.pending.push_str(delta);
        out.extend(self.consume(false));

        if is_final {
            out.extend(self.finish(index));
        }
        out
    }

    /// The block's final: read everything left and remember the block, so
    /// a delta that arrives after it is read late, not held (#9).
    fn finish(&mut self, index: u32) -> Vec<Chunk> {
        let mut out = self.consume(true);
        out.extend(self.flush_prose());
        let had = std::mem::take(&mut self.seen);
        self.reset();
        self.done = Some((index, had));
        out
    }

    /// Scan `pending` for fence boundaries, routing text to prose or fence.
    ///
    /// Only acts on text we can resolve: a fence marker, or (inside a fence)
    /// a complete line. Leftover ambiguous tail stays in `pending` unless force.
    fn consume(&mut self, force: bool) -> Vec<Chunk> {
        let mut out = Vec::new();
        'scan: loop {
            if self.in_fence {
                // Lines are slices of `pending`; what is left of it is copied
                // once, when the scan of the fence stops.
                let pending = std::mem::take(&mut self.pending);
                let mut at = 0;
                while let Some(nl) = pending[at..].find('\n') {
                    let line = &pending[at..at + nl];
                    at += nl + 1;
                    let stripped = py_strip(line);
                    // A closing fence STARTS its line with >= 3 backticks and is
                    // followed by nothing (or whitespace + trailing prose, which
                    // resumes as prose). Matching ``` ANYWHERE closed early on
                    // code that CONTAINS a ``` literal, leaking code lines as
                    // spoken prose (deep audit #25). Backticks followed directly
                    // by a word ("```python") are content, not a close.
                    if let Some(close_rest) = self.closing_fence_rest(stripped) {
                        out.extend(self.close_fence());
                        self.pending = if close_rest.is_empty() {
                            pending[at..].to_string()
                        } else {
                            format!("{close_rest}\n{}", &pending[at..])
                        };
                        continue 'scan;
                    }
                    if !self.fence_opened_line && line.contains('`') {
                        // "```js``` here" is inline code, not a fence: an
                        // info string has no backtick (CommonMark)
                        self.reopen_as_prose();
                        self.buf.push_str(line);
                        self.buf.push('\n');
                        out.extend(self.split_sentences());
                        self.pending = pending[at..].to_string();
                        continue 'scan;
                    }
                    if !self.fence_opened_line {
                        // first line after opening ``` is the info string
                        self.fence_lang = stripped.to_string();
                        self.fence_opened_line = true;
                    } else {
                        self.fence_lines.push(line.to_string());
                    }
                }
                self.pending = pending[at..].to_string();
                // no complete line yet
                if force {
                    // unterminated fence at EOF: the tail is either a
                    // (newline-less) closing fence or a final content line
                    let tail = std::mem::take(&mut self.pending);
                    let stripped = py_strip(&tail);
                    if !self.fence_opened_line && tail.contains('`') {
                        // inline code on the last line, not a fence
                        self.reopen_as_prose();
                        self.buf.push_str(&tail);
                        out.extend(self.split_sentences());
                        break;
                    }
                    if let Some(close_rest) = self.closing_fence_rest(stripped) {
                        out.extend(self.close_fence());
                        if !close_rest.is_empty() {
                            self.pending = close_rest;
                            continue; // resume prose scan (still forced)
                        }
                    } else {
                        if !stripped.is_empty() {
                            if self.fence_opened_line {
                                self.fence_lines.push(tail.clone());
                            } else {
                                self.fence_lang = stripped.to_string();
                            }
                        }
                        out.extend(self.close_fence());
                    }
                }
                break;
            }
            if let Some((open_at, ticks)) = self.fence_opening() {
                let prose = self.pending[..open_at].to_string();
                self.buf.push_str(&prose);
                if open_at + ticks == self.pending.len() && !force {
                    // the run may still grow ("```" then "`md"): wait
                    self.pending = self.pending[open_at..].to_string();
                    out.extend(self.split_sentences());
                    break;
                }
                self.pending = self.pending[open_at + ticks..].to_string();
                self.fence_ticks = ticks;
                // A list marker before the fence is not read on its own.
                let line_at = self.buf.rfind('\n').map_or(0, |nl| nl + 1);
                let marker_at = self.buf.len() - self.buf[line_at..].trim_start().len();
                self.fence_marker = self.buf.split_off(marker_at);
                out.extend(self.split_sentences());
                // An unterminated lead-in ("Here is the code:") must be
                // spoken BEFORE the fence summary -- it used to sit as the
                // buffered remainder until the final flush and play AFTER
                // the block it introduced (deep audit #25). The fence is a
                // hard boundary, so the lead-in is complete: flush it now.
                out.extend(self.flush_prose());
                self.in_fence = true;
                self.fence_opened_line = false;
                self.fence_lang.clear();
                self.fence_lines.clear();
                continue;
            }
            // no fence opening visible
            if force {
                let pending = std::mem::take(&mut self.pending);
                self.buf.push_str(&pending);
                out.extend(self.split_sentences());
            } else {
                // hold back only enough tail to detect a future "```";
                // commit everything except a possible partial fence marker
                let keep = self.partial_fence_tail_len();
                let commit = if keep > 0 {
                    // backticks are ASCII, so len - keep is a char boundary
                    let cut = self.pending.len() - keep;
                    let commit = self.pending[..cut].to_string();
                    self.pending = self.pending[cut..].to_string();
                    commit
                } else {
                    std::mem::take(&mut self.pending)
                };
                if !commit.is_empty() {
                    self.buf.push_str(&commit);
                    out.extend(self.split_sentences());
                }
            }
            break;
        }
        out
    }

    /// The run taken for a fence was inline code: its marker and backticks
    /// are prose after all.
    fn reopen_as_prose(&mut self) {
        self.in_fence = false;
        self.buf.push_str(&std::mem::take(&mut self.fence_marker));
        self.buf.push_str(&"`".repeat(self.fence_ticks));
    }

    /// If `stripped` (a fence-interior line) is a closing fence, return the
    /// trailing prose after it ("" if none); else None. A close = the line
    /// STARTS with as many backticks as opened the fence (at least 3),
    /// followed by end-of-line or whitespace; a
    /// word glued to the backticks ("```python") is content (deep audit #25).
    /// Only valid once the info-string line was consumed.
    fn closing_fence_rest(&self, stripped: &str) -> Option<String> {
        if !self.fence_opened_line || !stripped.starts_with(FENCE) {
            return None;
        }
        let ticks = stripped.len() - stripped.trim_start_matches('`').len();
        // a "````" fence holds a "```" one: only as long a run closes (#8)
        if ticks < self.fence_ticks.max(FENCE.len()) {
            return None;
        }
        let rest = &stripped[ticks..];
        if let Some(first) = rest.chars().next() {
            if first != ' ' && first != '\t' {
                return None;
            }
        }
        Some(py_strip(rest).to_string())
    }

    /// The first run of 3 or more backticks in `pending` that opens a fence,
    /// as (byte offset, run length). A fence opens only at the start of a
    /// line, after nothing but indent and one list marker ("- ```bash", #7):
    /// "wrap it in ``` fences" mid-line is prose, not a block that swallows
    /// the rest of the reply. Any indent counts, since a fence under a list
    /// item is often indented 4 spaces.
    fn fence_opening(&self) -> Option<(usize, usize)> {
        let mut from = 0;
        while let Some(rel) = self.pending[from..].find(FENCE) {
            let at = from + rel;
            let ticks = self.pending[at..].len() - self.pending[at..].trim_start_matches('`').len();
            let before = &self.pending[..at];
            let line_start = match before.rfind('\n') {
                Some(nl) => FENCE_LEAD.is_match(&before[nl + 1..]),
                None => {
                    let tail = &self.buf[self.buf.rfind('\n').map_or(0, |nl| nl + 1)..];
                    FENCE_LEAD.is_match(&format!("{tail}{before}"))
                }
            };
            if line_start {
                return Some((at, ticks));
            }
            from = at + ticks;
        }
        None
    }

    /// How many trailing bytes of `pending` could be the start of a fence.
    fn partial_fence_tail_len(&self) -> usize {
        for n in [2, 1] {
            if self.pending.ends_with(&"`".repeat(n)) {
                return n;
            }
        }
        0
    }

    /// A closed fence, then a ParagraphBreak: a fence is a block, so the
    /// text after it starts a new paragraph (#30).
    fn close_fence(&mut self) -> Vec<Chunk> {
        let mut out = self.fence_chunks();
        out.push(Chunk::ParagraphBreak);
        out
    }

    fn fence_chunks(&mut self) -> Vec<Chunk> {
        self.fence_ticks = 0;
        self.fence_marker.clear();
        if self.fence_lines.iter().all(|l| l.trim().is_empty()) {
            // Nothing in it to announce ("Code block, 0 lines.").
            self.fence_lines.clear();
            self.fence_lang.clear();
            self.in_fence = false;
            self.fence_opened_line = false;
            return Vec::new();
        }
        let n = self.fence_lines.len();
        let lang = std::mem::take(&mut self.fence_lang);
        if prose_fence(&lang, &self.fence_lines) {
            // Prose in a fence (a draft, a quote, #315): read as text.
            let text = prose_lines(&std::mem::take(&mut self.fence_lines));
            self.in_fence = false;
            self.fence_opened_line = false;
            let mut out = Vec::new();
            for (i, para) in PARA.split(&text).enumerate() {
                if i > 0 {
                    out.push(Chunk::ParagraphBreak);
                }
                out.extend(Self::sentences_of(&stabilize_ordinals(para), false).0);
            }
            return out;
        }
        let lines = std::mem::take(&mut self.fence_lines)
            .iter()
            .enumerate()
            .filter_map(|(i, l)| code_speech::line(l, &lang, i + 1))
            .collect();
        self.in_fence = false;
        self.fence_opened_line = false;
        vec![Chunk::Code {
            summary: code_speech::announcement(&lang, n),
            lines,
            end: code_speech::end_of_code(&lang),
        }]
    }

    /// Clean one RAW chunk and append it if speakable. Cleaning happens
    /// per-chunk AFTER splitting, so a markdown pair whose closing marker
    /// arrives in a later delta can never invalidate already-emitted text
    /// (the old cleaned-offset bookkeeping chopped characters, #56); an
    /// unpaired marker is simply stripped by normalize_for_speech.
    fn emit_chunk(raw: &str, out: &mut Vec<Chunk>) {
        let cleaned = normalize_for_speech(raw);
        if cleaned.chars().any(is_spoken_char) {
            out.push(Chunk::Text(cleaned));
        }
    }

    /// Emit `text`, each table as one chunk per row (#303) and the prose
    /// around it through `prose`.
    fn with_tables(text: &str, out: &mut Vec<Chunk>, prose: impl Fn(&str, &mut Vec<Chunk>)) {
        let mut rest = text;
        while let Some(t) = table::find(rest) {
            prose(&rest[..t.start], out);
            for row in &t.rows {
                Self::emit_chunk(row, out);
            }
            rest = &rest[t.end..];
        }
        prose(rest, out);
    }

    /// Split RAW `text` into cleaned sentences. Return (sentences, raw
    /// remainder). When keep_remainder is false the trailing fragment belongs
    /// to a complete paragraph: emit it too, one chunk per line, so a closing
    /// bullet list never leaves as one giant unpunctuated blob (#56). Tables
    /// are read row by row once their paragraph is complete; until then
    /// they wait in the remainder (#303).
    fn sentences_of(text: &str, keep_remainder: bool) -> (Vec<Chunk>, &str) {
        if keep_remainder {
            let hold = table::hold_from(text);
            let (out, remainder) = Self::list_sentences(&text[..hold], true);
            return (out, &text[hold - remainder.len()..]);
        }
        let mut out = Vec::new();
        Self::with_tables(text, &mut out, |prose, out| {
            out.extend(Self::list_sentences(prose, false).0)
        });
        (out, "")
    }

    /// `prose_sentences`, with each list item (a numbered or bulleted line
    /// and the indented lines under it) one chunk (#324: "3. OmniVoice: ...
    /// Norwegian coverage is unverified." was two sections). Streaming, the
    /// last item waits in the remainder: it may still grow.
    fn list_sentences(text: &str, keep_remainder: bool) -> (Vec<Chunk>, &str) {
        let mut out = Vec::new();
        // Segments: (start, end, is an item).
        let mut segs: Vec<(usize, usize, bool)> = Vec::new();
        let mut at = 0;
        for line in text.split_inclusive('\n') {
            let end = at + line.len();
            // An indent with no newline yet is the start of a continuation
            // line (a delta that ends "\n  ", #31), not a new paragraph.
            let continues =
                line.starts_with([' ', '\t']) && (!line.trim().is_empty() || !line.ends_with('\n'));
            match segs.last_mut() {
                _ if LIST_ITEM.is_match(line) => segs.push((at, end, true)),
                Some(last) if last.2 && continues => last.1 = end,
                Some(last) if !last.2 => last.1 = end,
                _ => segs.push((at, end, false)),
            }
            at = end;
        }
        let n = segs.len();
        for (i, (s, e, item)) in segs.into_iter().enumerate() {
            let last = i + 1 == n;
            if keep_remainder && last {
                if item {
                    return (out, &text[s..]);
                }
                let (sents, rest) = Self::prose_sentences(&text[s..e], true);
                out.extend(sents);
                return (out, rest);
            }
            if item {
                Self::emit_chunk(text[s..e].trim_end(), &mut out);
            } else {
                out.extend(Self::prose_sentences(&text[s..e], false).0);
            }
        }
        (
            out,
            if keep_remainder {
                &text[text.len()..]
            } else {
                ""
            },
        )
    }

    fn prose_sentences(text: &str, keep_remainder: bool) -> (Vec<Chunk>, &str) {
        let mut out = Vec::new();
        let mut last_end = 0;
        for caps in SENTENCE.captures_iter(text) {
            let end = caps.get(0).map_or(last_end, |m| m.end());
            // A closing mark after a full-width end may still arrive.
            if keep_remainder
                && caps[1].ends_with(|c| !is_py_space(c))
                && text[end..].trim_start_matches(is_wide_tail).is_empty()
            {
                break;
            }
            Self::emit_chunk(caps[1].trim_end_matches(is_py_space), &mut out);
            last_end = end;
        }
        let mut remainder = &text[last_end..];
        if !keep_remainder {
            for line in split_lines(remainder) {
                Self::emit_chunk(line, &mut out);
            }
            remainder = "";
        }
        (out, remainder)
    }

    /// Emit complete sentences from `buf`, with ParagraphBreak markers between
    /// paragraphs (blank-line boundaries). Keeps the trailing partial sentence.
    ///
    /// `buf` is kept RAW (uncleaned) and `emitted` counts RAW bytes of the
    /// current paragraph already emitted. Raw text is append-only under
    /// streaming, so the offset can never be invalidated by later deltas,
    /// unlike the previous cleaned-text offset, which desynced when a markdown
    /// pair straddled an already-emitted sentence (#56). The only pre-split
    /// rewrite is stabilize_ordinals, which is length-preserving so offsets
    /// stay valid.
    fn split_sentences(&mut self) -> Vec<Chunk> {
        let mut out = Vec::new();
        let buf = std::mem::take(&mut self.buf);
        let raw_paragraphs: Vec<&str> = PARA.split(&buf).collect();
        // regex split always yields at least one item, even for ""
        let (last_raw, complete) = raw_paragraphs
            .split_last()
            .expect("split yields at least one item");
        // All but the last are COMPLETE paragraphs (each was followed by a blank line).
        for raw_para in complete {
            let start = self.emitted.min(raw_para.len());
            let view = stabilize_ordinals(raw_para);
            let (sents, _) = Self::sentences_of(&view[start..], false);
            out.extend(sents);
            out.push(Chunk::ParagraphBreak);
            self.emitted = 0; // paragraph done; the next one starts fresh
        }
        // The last raw paragraph is the current, possibly-incomplete one.
        let start = self.emitted.min(last_raw.len());
        let view = stabilize_ordinals(last_raw);
        let (sents, remainder) = Self::sentences_of(&view[start..], true);
        out.extend(sents);
        self.emitted = last_raw.len() - remainder.len();
        self.buf = last_raw.to_string(); // keep RAW so a straddling blank line survives
        out
    }

    /// Emit the not-yet-emitted RAW tail, one chunk per line. The tail used
    /// to leave as ONE blob; a closing dash-bullet list (no terminal
    /// punctuation anywhere) then reached the engine as one 300+ char chunk
    /// that was split mid-clause, the end-of-turn garble from the #56 audit.
    fn flush_prose(&mut self) -> Vec<Chunk> {
        if self.buf.is_empty() {
            self.emitted = 0;
            return Vec::new();
        }
        let start = self.emitted.min(self.buf.len());
        let buf = std::mem::take(&mut self.buf);
        self.emitted = 0;
        // The tail is the remainder (no sentence left in it, so this is one
        // chunk per line) or text held for a table, which still splits (#303).
        Self::sentences_of(&stabilize_ordinals(&buf)[start..], false).0
    }

    /// Clear the block; whether the last chunk out was a break carries on.
    fn reset(&mut self) {
        *self = Self {
            last_break: self.last_break,
            ..Self::default()
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(v: Vec<Chunk>) -> Vec<Option<String>> {
        v.into_iter()
            .map(|c| match c {
                Chunk::Text(s) | Chunk::Code { summary: s, .. } => Some(s),
                Chunk::ParagraphBreak => None,
            })
            .collect()
    }

    #[test]
    fn sentence_waits_for_whitespace() {
        let mut a = ProseAssembler::new();
        assert!(texts(a.feed("Version 3.", 0, false)).is_empty());
        assert_eq!(
            texts(a.feed("14 is out. Next", 1, true)),
            // Said as a version since #294.
            vec![
                Some("Version three point fourteen is out.".into()),
                Some("Next".into())
            ]
        );
    }

    #[test]
    fn duplicate_index_zero_starts_a_new_block() {
        let mut a = ProseAssembler::new();
        a.feed("Old text", 0, false);
        let out = texts(a.feed("New.", 0, true));
        assert_eq!(out, vec![Some("Old text".into()), Some("New.".into())]);
    }

    #[test]
    fn a_prose_fence_joins_wrapped_lines_and_ends_headings() {
        let lines: Vec<String> = [
            "Sound like a friendly colleague",
            "giving a quick update.",
            "",
            "Ending",
            "- Thank him briefly",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(prose_fence("", &lines));
        assert_eq!(
            prose_lines(&lines),
            "Sound like a friendly colleague\ngiving a quick update.\n\nEnding.\n- Thank him briefly.\n"
        );
        let code: Vec<String> = [
            "let x = foo();",
            "if x > 1 { bar(x); }",
            "println!(\"{x}\");",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert!(!prose_fence("", &code));
        assert!(!prose_fence("python", &lines), "a language is code");
        let shell: Vec<String> = ["npm install", "npm run build", "git push origin main"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert!(!prose_fence("", &shell), "commands are no sentences");
    }

    #[test]
    fn split_lines_matches_python() {
        assert_eq!(
            split_lines("a\r\nb\rc\u{2028}d\n"),
            vec!["a", "b", "c", "d"]
        );
    }

    #[test]
    fn unicode_text_never_panics() {
        let mut a = ProseAssembler::new();
        for (i, d) in ["🚀 “Hi”. ", "日本語。 ", "```é\nx\n``", "`\nend → ok"]
            .iter()
            .enumerate()
        {
            let _ = a.feed(d, i as u32, i == 3);
        }
    }

    fn read(text: &str) -> Vec<Option<String>> {
        texts(ProseAssembler::new().feed(text, 0, true))
    }

    /// `text` fed one character at a time.
    fn read_streamed(text: &str) -> Vec<Option<String>> {
        let mut a = ProseAssembler::new();
        let mut out = Vec::new();
        for (i, c) in text.chars().enumerate() {
            out.extend(a.feed(&c.to_string(), i as u32, false));
        }
        out.extend(a.feed("", text.chars().count() as u32, true));
        texts(out)
    }

    fn some(v: &[&str]) -> Vec<Option<String>> {
        v.iter()
            .map(|s| (!s.is_empty()).then(|| s.to_string()))
            .collect()
    }

    #[test]
    fn text_without_a_latin_letter_is_read() {
        for (text, want) in [
            (
                "Привет, мир. Всё готово.",
                &["Привет, мир.", "Всё готово."][..],
            ),
            ("Γεια σου.", &["Γεια σου."][..]),
            ("你好", &["你好"][..]),
            ("🚀 🎉", &[][..]),
            // Emoji and signs that Unicode counts as letters.
            ("ℹ️", &[][..]),
            ("🅰️ Ⓜ️ 🅿️", &[][..]),
            ("...", &[][..]),
        ] {
            assert_eq!(read(text), some(want), "{text}");
            assert_eq!(read_streamed(text), some(want), "streamed: {text}");
        }
    }

    #[test]
    fn full_width_marks_end_a_sentence_without_a_space() {
        for (text, want) in [
            (
                "準備ができました。次に進みますか？はい！終わり",
                &["準備ができました。", "次に進みますか？", "はい！", "終わり"][..],
            ),
            (
                "「はい。」彼は笑った。",
                &["「はい。」", "彼は笑った。"][..],
            ),
            ("本当？！そうです。", &["本当？！", "そうです。"][..]),
            ("完了。\n次へ。", &["完了。", "次へ。"][..]),
            (
                "彼は\"はい。\" と言った。",
                &["彼は\"はい。\"", "と言った。"][..],
            ),
            // The closing quote at the end of the text stays too.
            ("彼は\"はい。\"", &["彼は\"はい。\""][..]),
            ("\"はい。\"\n\n次へ。", &["\"はい。\"", "", "次へ。"][..]),
            // No second full stop after a full-width one.
            ("1. 完了。\n   続き。", &["1: 完了。 続き。"][..]),
            (
                "| 名前 | 状態 |\n|---|---|\n| 甲 | 完了。 |",
                &["名前: 甲. 状態: 完了。"][..],
            ),
        ] {
            assert_eq!(read(text), some(want), "{text}");
            assert_eq!(read_streamed(text), some(want), "streamed: {text}");
        }
    }

    #[test]
    fn a_fence_on_a_list_marker_line_is_a_code_block() {
        let text = "- ```bash\n  npm i\n  ```\n- Restart app\n- Check logs";
        let want = some(&["Bash code block, 1 line.", "", "Restart app", "Check logs"]);
        assert_eq!(read(text), want);
        assert_eq!(read_streamed(text), want);

        for marker in ["*", "+", "1.", "12)"] {
            let text = format!("Steps:\n  {marker}  ```sh\nls\n```\nDone.");
            let want = some(&["Steps:", "shell code block, 1 line.", "", "Done."]);
            assert_eq!(read(&text), want, "{marker}");
            assert_eq!(read_streamed(&text), want, "streamed: {marker}");
        }
    }

    #[test]
    fn inline_code_after_a_list_marker_keeps_its_ordinal() {
        let text = "1. ```js``` is the info string";
        assert_eq!(read(text), read_streamed(text));
        assert!(read(text)[0].as_deref().unwrap().starts_with("1: "));
        // More than a marker before the run is still prose (#7).
        let text = "- wrap it in ``` fences\n- Next";
        assert_eq!(read(text), some(&["wrap it in fences", "Next"]));
    }

    #[test]
    fn a_fence_without_content_is_not_announced() {
        for text in ["Done.\n```", "Done.\n```python", "Done.\n```\n\n```"] {
            assert_eq!(read(text), some(&["Done.", ""]), "{text}");
            assert_eq!(read_streamed(text), some(&["Done.", ""]), "{text}");
        }
        assert_eq!(read("One.\n```\n```\nTwo."), some(&["One.", "", "Two."]));
    }

    #[test]
    fn a_table_with_only_empty_rows_reads_its_header() {
        assert_eq!(
            read("| Name | Date |\n|---|---|\n| | |"),
            read("| Name | Date |")
        );
        assert_eq!(read("| Name | Date |").len(), 1);
    }

    #[test]
    fn long_input_never_panics() {
        for s in crate::text::tests::long_inputs() {
            let mut a = ProseAssembler::new();
            let _ = a.feed(&s, 0, false);
            let _ = a.feed("", 1, true);
        }
    }
}
