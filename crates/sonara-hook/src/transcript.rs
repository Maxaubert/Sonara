//! The lead-in of a question: the text or thinking of its message (#283,
//! Bug 2; #323).
//!
//! Claude Code shows a message's thinking, so a message made of thinking
//! blocks and an `AskUserQuestion` looks like a normal reply; but only text
//! blocks reach the hook (`MessageDisplay`), so Sonara read the question
//! alone. And the text before a question often never reaches the hook at
//! all: `MessageDisplay` fires after `PreToolUse`, and for AskUserQuestion
//! mostly not (hook.log, 2026-10-25). For `PreToolUse AskUserQuestion` the
//! hook reads the end of the session's own transcript (`transcript_path`),
//! finds the assistant message that holds the tool use (`tool_use_id`) and
//! takes its text blocks, joined; when none has text, its last thinking
//! block with text. The runtime reads the lead-in once whatever the order:
//! it drops the parts of it (split at the blank lines that join the
//! blocks) that `MessageDisplay` brought already, and `MessageDisplay`
//! blocks that repeat it after it (`sonara-agent` rules, "Lead-in once").
//! Claude Code writes each content block as its own row;
//! the rows of one message share `message.id`.
//!
//! Claude Code mostly writes a question's rows only after `PreToolUse`
//! returns (about a second after it starts), so waiting in the hook does
//! not help (#358 polled for 1 s, found nothing and delayed every question;
//! reverted, 2026-10-26). The hook looks once (`look`); when the tool use
//! is not on disk yet it marks the question `lead_in_pending` and a
//! detached follow-up (`sonara-hook.exe --follow-lead-in`) polls for it
//! (`lead_in`, every `POLL` until its deadline) and sends the lead-in, or
//! an empty one, while the runtime holds the question (#360).
//!
//! Only the last `TAIL` bytes are read, and a row is parsed only when it
//! holds the id it is looked for by. Whatever goes wrong (no file, an IO
//! or parse error, the tool use not in the tail, a subagent's call whose
//! tool use is in another transcript, the time budget spent) gives `None`:
//! the question is read as before. Nothing is stored.
use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::{Duration, Instant};

/// How much of the transcript's end is read (bytes).
pub const TAIL: u64 = 2 * 1024 * 1024;
/// The longest lead-in, in characters (clipped at a sentence end).
pub const THINKING_MAX: usize = 4000;
/// The wait between two looks while the tool use is not on disk yet.
pub const POLL: Duration = Duration::from_millis(50);

/// One look for the lead-in of the question `tool_use_id` (no wait).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lead {
    /// The text or thinking to read first.
    Text(String),
    /// Its message has nothing to read, or the transcript cannot be read.
    None,
    /// The tool use is not on disk yet: the lead-in comes later.
    Later,
}

/// One look at the transcript at `path` for the lead-in of the question
/// `tool_use_id` (module docs).
pub fn look(path: &Path, tool_use_id: &str) -> Lead {
    if tool_use_id.is_empty() {
        return Lead::None;
    }
    match read_tail(path).map(|t| find(&t, tool_use_id)) {
        Some(Found::Message(Some(t))) => Lead::Text(t),
        Some(Found::NoToolUse) => Lead::Later,
        _ => Lead::None,
    }
}

/// The lead-in of the question `tool_use_id`, from the transcript at
/// `path`: looked for every `POLL` while the tool use is not on disk,
/// until `deadline` (the follow-up, #360).
pub fn lead_in(path: &Path, tool_use_id: &str, deadline: Instant) -> Option<String> {
    if tool_use_id.is_empty() {
        return None;
    }
    // The file's length at the last look that read it: nothing new is on
    // disk while it stays the same, so the tail is not read again.
    let mut seen = None;
    loop {
        let len = std::fs::metadata(path).ok().map(|m| m.len());
        // A failed read (Claude Code may be writing the file) is tried
        // again like a tool use not on disk yet.
        let tail = (len.is_none() || len != seen).then(|| read_tail(path));
        let found = tail.flatten().map(|t| {
            seen = len;
            find(&t, tool_use_id)
        });
        match found {
            Some(Found::Message(lead)) => return lead,
            _ if Instant::now() + POLL < deadline => std::thread::sleep(POLL),
            _ => return None,
        }
    }
}

/// The end of the file, from its first whole line.
pub(crate) fn read_tail(path: &Path) -> Option<String> {
    let mut f = std::fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    let start = len.saturating_sub(TAIL);
    f.seek(SeekFrom::Start(start)).ok()?;
    let mut raw = Vec::new();
    f.read_to_end(&mut raw).ok()?;
    let mut text = String::from_utf8_lossy(&raw).into_owned();
    if start > 0 {
        // The first line is cut: drop it.
        let cut = text.find('\n').map_or(text.len(), |i| i + 1);
        text.drain(..cut);
    }
    Some(text)
}

enum Found {
    /// The tool use is not in the tail.
    NoToolUse,
    /// Its message: the lead-in, if it has no text.
    Message(Option<String>),
}

/// `lead_in` on the transcript's tail `tail` (pure).
pub fn lead_in_from(tail: &str, tool_use_id: &str) -> Option<String> {
    match find(tail, tool_use_id) {
        Found::Message(lead) => lead,
        Found::NoToolUse => None,
    }
}

/// The content blocks of an assistant row with `message.id`.
fn assistant(row: &Value) -> Option<(&str, &Vec<Value>)> {
    if row.get("type").and_then(Value::as_str) != Some("assistant") {
        return None;
    }
    let message = row.get("message")?;
    let id = message.get("id").and_then(Value::as_str)?;
    let content = message.get("content").and_then(Value::as_array)?;
    Some((id, content))
}

fn kind(block: &Value) -> &str {
    block.get("type").and_then(Value::as_str).unwrap_or("")
}

fn find(tail: &str, tool_use_id: &str) -> Found {
    let lines: Vec<&str> = tail.lines().collect();
    let message = lines
        .iter()
        .rev()
        .filter(|l| l.contains(tool_use_id))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find_map(|row| {
            let (id, content) = assistant(&row)?;
            content
                .iter()
                .any(|b| {
                    kind(b) == "tool_use"
                        && b.get("id").and_then(Value::as_str) == Some(tool_use_id)
                })
                .then(|| id.to_string())
        });
    let Some(message) = message else {
        return Found::NoToolUse;
    };
    let mut thinking: Option<String> = None;
    let mut texts: Vec<String> = Vec::new();
    for row in lines
        .iter()
        .filter(|l| l.contains(message.as_str()))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let Some((id, content)) = assistant(&row) else {
            continue;
        };
        if id != message {
            continue;
        }
        for b in content {
            let text = |key: &str| b.get(key).and_then(Value::as_str).unwrap_or("");
            match kind(b) {
                "text" if !text("text").trim().is_empty() => {
                    texts.push(text("text").trim().to_string());
                }
                "thinking" if !text("thinking").trim().is_empty() => {
                    thinking = Some(text("thinking").trim().to_string());
                }
                _ => {}
            }
        }
    }
    if !texts.is_empty() {
        // The message's text, whole: MessageDisplay may never bring it.
        return Found::Message(Some(texts.join(
            "

",
        )));
    }
    Found::Message(thinking.and_then(|t| clip(&t)))
}

/// The text before the final reply (`read_mode` `final`, #355): the text
/// blocks of the turn's last assistant message with a tool use, from the
/// transcript at `path`. `None` past the turn (a prompt, or a Stop of an
/// earlier reply), when that message has no text, or when one of its tools
/// is a question or a plan (the runtime read that text as its lead-in).
pub fn before_reply(path: &Path) -> Option<String> {
    before_reply_from(&read_tail(path)?)
}

/// `before_reply` on the transcript's tail `tail` (pure).
pub fn before_reply_from(tail: &str) -> Option<String> {
    let mut last: Option<(String, Vec<String>, bool)> = None;
    let mut message = String::new();
    let mut texts: Vec<String> = Vec::new();
    for row in tail
        .lines()
        .filter(|l| may_matter(l))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
    {
        let kind_of = row.get("type").and_then(Value::as_str).unwrap_or("");
        let subtype = row.get("subtype").and_then(Value::as_str).unwrap_or("");
        if (kind_of == "user" && is_prompt(&row))
            || (kind_of == "system" && matches!(subtype, "stop_hook_summary" | "turn_duration"))
        {
            last = None;
            message.clear();
            texts.clear();
            continue;
        }
        let Some((id, content)) = assistant(&row) else {
            continue;
        };
        if id != message {
            message = id.to_string();
            texts.clear();
        }
        for b in content {
            match kind(b) {
                "text" => {
                    let t = b.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if !t.is_empty() {
                        texts.push(t.to_string());
                    }
                }
                "tool_use" => {
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                    // A question or plan, or one earlier in the message.
                    let decision = matches!(name, "AskUserQuestion" | "ExitPlanMode")
                        || last.as_ref().is_some_and(|(m, _, d)| *d && *m == message);
                    last = Some((message.clone(), texts.clone(), decision));
                }
                _ => {}
            }
        }
        // Text rows after the tool use of the same message belong to it.
        if let Some((m, t, _)) = last.as_mut() {
            if *m == message {
                *t = texts.clone();
            }
        }
    }
    let (_, texts, decision) = last?;
    (!decision && !texts.is_empty()).then(|| {
        texts.join(
            "

",
        )
    })
}

/// Whether `before_reply_from` has to parse the row `line`: an assistant,
/// user or system row, but not a tool result (the bulk of a transcript).
/// Inside a JSON string every quote is escaped, so these quoted names are
/// never text of a message.
fn may_matter(line: &str) -> bool {
    line.contains(r#""assistant""#)
        || ((line.contains(r#""user""#) || line.contains(r#""system""#))
            && !line.contains(r#""type":"tool_result""#))
}

/// A user row that is a prompt: not a tool result, not injected (`isMeta`).
fn is_prompt(row: &Value) -> bool {
    if row.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    match row.get("message").and_then(|m| m.get("content")) {
        Some(Value::String(_)) => true,
        Some(Value::Array(blocks)) => !blocks.iter().any(|b| kind(b) == "tool_result"),
        _ => false,
    }
}

/// At most `THINKING_MAX` characters, cut after the last sentence end
/// within them (a hard cut when there is none). `None` when empty.
fn clip(text: &str) -> Option<String> {
    let text = text.trim();
    if text.chars().count() <= THINKING_MAX {
        return (!text.is_empty()).then(|| text.to_string());
    }
    let head: String = text.chars().take(THINKING_MAX).collect();
    let cut = head
        .rfind(['.', '!', '?'])
        .map_or(head.as_str(), |i| &head[..=i]);
    let cut = cut.trim();
    (!cut.is_empty()).then(|| cut.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const TOOL: &str = "toolu_01EXJLaWWqDBnjEJ38tJ3meY";

    fn fixture() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../tests/fixtures/transcripts/thinking_only_question.jsonl")
    }

    fn row(message: &str, block: Value) -> String {
        json!({"type": "assistant", "message": {"id": message, "role": "assistant",
               "content": [block]}})
        .to_string()
    }

    fn tool_use(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "AskUserQuestion", "input": {}})
    }

    fn thinking(t: &str) -> Value {
        json!({"type": "thinking", "thinking": t, "signature": "c2ln"})
    }

    fn lines(rows: &[String]) -> String {
        rows.join("\n") + "\n"
    }

    #[test]
    fn a_question_without_text_reads_the_last_thinking_block() {
        // The row shape of transcript rows 4834 to 4836 (2026-10-07):
        // [thinking "", thinking "answer", tool_use], one row each.
        let far = Instant::now() + Duration::from_secs(5);
        let lead = lead_in(&fixture(), TOOL, far).expect("the thinking");
        assert!(lead.starts_with("The card is next."), "{lead}");
        assert!(lead.ends_with("I will ask both now."), "{lead}");
        // Two thinking blocks with text: the last one.
        let tail = lines(&[
            row("m1", thinking("First thought.")),
            row("m1", thinking("Second thought.")),
            row("m1", tool_use("t1")),
        ]);
        assert_eq!(
            lead_in_from(&tail, "t1").as_deref(),
            Some("Second thought.")
        );
    }

    fn text(t: &str) -> Value {
        json!({"type": "text", "text": t})
    }

    fn bash(id: &str) -> Value {
        json!({"type": "tool_use", "id": id, "name": "Bash", "input": {}})
    }

    fn prompt(t: &str) -> String {
        json!({"type": "user", "message": {"role": "user", "content": t}}).to_string()
    }

    fn result(id: &str) -> String {
        json!({"type": "user", "message": {"role": "user",
               "content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}})
        .to_string()
    }

    #[test]
    fn before_reply_is_the_text_of_the_last_message_with_a_tool() {
        let tail = lines(&[
            prompt("Fix it."),
            row("m1", text("Looking.")),
            row("m1", bash("t1")),
            result("t1"),
            row("m2", text("Found it: the cache was stale.")),
            row("m2", text("Fixing now.")),
            row("m2", bash("t2")),
            result("t2"),
            row("m3", text("Done.")),
        ]);
        assert_eq!(
            before_reply_from(&tail).as_deref(),
            Some(
                "Found it: the cache was stale.

Fixing now."
            )
        );
    }

    #[test]
    fn before_reply_stays_in_the_turn_and_skips_a_question() {
        // A tool of the previous turn is not this turn's.
        let tail = lines(&[
            row("m1", text("Old.")),
            row("m1", bash("t1")),
            result("t1"),
            prompt("Next."),
            row("m2", text("Done.")),
        ]);
        assert_eq!(before_reply_from(&tail), None);
        // A Stop of the turn ends it too: a wake-up starts a new one.
        let stop = json!({"type": "system", "subtype": "stop_hook_summary"}).to_string();
        let tail = lines(&[
            row("m1", text("Old.")),
            row("m1", bash("t1")),
            result("t1"),
            stop,
        ]);
        assert_eq!(before_reply_from(&tail), None);
        // The text before a question was read as its lead-in.
        let tail = lines(&[
            prompt("Go."),
            row("m1", text("Which one?")),
            row("m1", tool_use("t1")),
            result("t1"),
            row("m2", text("Done.")),
        ]);
        assert_eq!(before_reply_from(&tail), None);
        // A tool message without text: nothing.
        let tail = lines(&[prompt("Go."), row("m1", bash("t1")), result("t1")]);
        assert_eq!(before_reply_from(&tail), None);
    }

    #[test]
    fn the_text_before_a_question_with_another_tool_after_it_is_not_read_again() {
        let ask = [
            prompt("Go."),
            row("m1", text("Which one?")),
            row("m1", tool_use("t1")),
            row("m1", bash("t2")),
        ];
        let tail = lines(&[&ask[..], &[result("t2"), row("m2", text("Done."))]].concat());
        assert_eq!(before_reply_from(&tail), None);
        // A later message with a tool counts again.
        let tail = lines(
            &[
                &ask[..],
                &[row("m2", text("Report.")), row("m2", bash("t3"))],
            ]
            .concat(),
        );
        assert_eq!(before_reply_from(&tail).as_deref(), Some("Report."));
    }

    #[test]
    fn a_prompt_that_quotes_a_tool_result_still_starts_a_turn() {
        // Rows that cannot matter are skipped unparsed, by their raw text.
        let tail = lines(&[
            row("m1", text("Old.")),
            row("m1", bash("t1")),
            prompt(r#"What is {"type":"tool_result"} in an "assistant" row?"#),
            row("m2", text("Done.")),
        ]);
        assert_eq!(before_reply_from(&tail), None);
        let tail = lines(&[
            row("m1", text(r#"The {"type":"tool_result"} block."#)),
            row("m1", bash("t1")),
        ]);
        assert!(before_reply_from(&tail).is_some());
    }

    #[test]
    fn a_question_with_text_reads_the_text_not_the_thinking() {
        // MessageDisplay often never fires for the text before a question
        // (hook.log, 2026-10-25): the text comes from the transcript.
        let tail = lines(&[
            row("m1", thinking("Thinking.")),
            row("m1", json!({"type": "text", "text": "Here is my answer."})),
            row("m1", json!({"type": "text", "text": "  "})),
            row("m1", json!({"type": "text", "text": "And a second part."})),
            row("m1", tool_use("t1")),
        ]);
        assert_eq!(
            lead_in_from(&tail, "t1").as_deref(),
            Some(
                "Here is my answer.

And a second part."
            )
        );
    }

    #[test]
    fn an_empty_or_signature_only_thinking_reads_nothing() {
        let tail = lines(&[
            row("m1", thinking("")),
            row("m1", thinking("   ")),
            row("m1", json!({"type": "redacted_thinking", "data": "xyz"})),
            row("m1", tool_use("t1")),
        ]);
        assert_eq!(lead_in_from(&tail, "t1"), None);
        // No thinking at all.
        assert_eq!(
            lead_in_from(&lines(&[row("m1", tool_use("t1"))]), "t1"),
            None
        );
    }

    #[test]
    fn a_tool_use_outside_the_tail_or_missing_file_falls_back_silently() {
        let soon = Instant::now();
        assert_eq!(
            lead_in(Path::new("Z:/no/such/transcript.jsonl"), TOOL, soon),
            None
        );
        // A subagent's call: its tool use is not in the main transcript.
        assert_eq!(lead_in(&fixture(), "toolu_of_a_subagent", soon), None);
        assert_eq!(lead_in(&fixture(), "", soon), None);
        // A broken row is skipped.
        let tail = "{not json toolu_x\n".to_string() + &lines(&[row("m1", tool_use("t2"))]);
        assert_eq!(lead_in_from(&tail, "toolu_x"), None);
    }

    #[test]
    fn long_thinking_is_clipped_at_a_sentence_end() {
        let sentence = "This sentence is exactly fifty characters long ok. ";
        let long = sentence.repeat(100);
        let tail = lines(&[row("m1", thinking(&long)), row("m1", tool_use("t1"))]);
        let lead = lead_in_from(&tail, "t1").unwrap();
        assert!(lead.chars().count() <= THINKING_MAX, "{}", lead.len());
        assert!(lead.ends_with("long ok."), "{lead}");
        // No sentence end at all: a hard cut.
        let words = "word ".repeat(1000);
        let tail = lines(&[row("m1", thinking(&words)), row("m1", tool_use("t1"))]);
        assert!(lead_in_from(&tail, "t1").unwrap().chars().count() <= THINKING_MAX);
    }

    #[test]
    fn rows_of_other_messages_are_ignored() {
        // Another message with text must not suppress the thinking, and
        // another message's thinking is not read.
        let tail = lines(&[
            row("m0", thinking("Old thought.")),
            row("m0", json!({"type": "text", "text": "An earlier reply."})),
            row("m1", thinking("This message's thought.")),
            row("m1", tool_use("t1")),
            row("m2", json!({"type": "text", "text": "A later reply."})),
        ]);
        assert_eq!(
            lead_in_from(&tail, "t1").as_deref(),
            Some("This message's thought.")
        );
    }

    #[test]
    fn only_the_tail_is_read_from_its_first_whole_line() {
        let dir = std::env::temp_dir().join(format!("sonara-transcript-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("t.jsonl");
        let filler = row("m0", json!({"type": "text", "text": "x".repeat(1000)})) + "\n";
        let mut body = filler.repeat((TAIL as usize / filler.len()) + 10);
        body.push_str(&lines(&[
            row("m1", thinking("At the end.")),
            row("m1", tool_use("t1")),
        ]));
        std::fs::write(&path, body).unwrap();
        let soon = Instant::now();
        assert_eq!(lead_in(&path, "t1", soon).as_deref(), Some("At the end."));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_look_says_whether_the_lead_in_is_there_none_or_later() {
        let dir = std::env::temp_dir().join(format!("sonara-look-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("t.jsonl");
        std::fs::write(
            &path,
            lines(&[
                row("m1", thinking("Ten files.")),
                row("m1", tool_use("t1")),
                row("m2", tool_use("t2")),
            ]),
        )
        .unwrap();
        assert_eq!(look(&path, "t1"), Lead::Text("Ten files.".into()));
        assert_eq!(look(&path, "t2"), Lead::None);
        assert_eq!(look(&path, "t3"), Lead::Later, "not on disk yet");
        assert_eq!(look(&path, ""), Lead::None);
        assert_eq!(look(Path::new("Z:/no/such.jsonl"), "t1"), Lead::None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_follow_up_finds_a_question_written_to_disk_late() {
        // Claude Code writes the question's rows about a second after the
        // hook starts (2026-10-26): the follow-up polls for them.
        let dir = std::env::temp_dir().join(format!("sonara-late-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("t.jsonl");
        std::fs::write(&path, lines(&[row("m0", text("Earlier."))])).unwrap();
        let late = lines(&[
            row("m1", thinking("Ten files, not eleven.")),
            row("m1", tool_use("t1")),
        ]);
        let writer = {
            let path = path.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(500));
                let mut f = std::fs::OpenOptions::new().append(true).open(path).unwrap();
                std::io::Write::write_all(&mut f, late.as_bytes()).unwrap();
            })
        };
        let deadline = Instant::now() + Duration::from_secs(3);
        let lead = lead_in(&path, "t1", deadline);
        writer.join().unwrap();
        assert_eq!(lead.as_deref(), Some("Ten files, not eleven."));
        // Never written: it looks until the deadline, then gives up. The
        // bound past the deadline is wide: a busy CI runner (macOS,
        // 2026-11-12, #321) wakes a sleeping thread late, and only a hang
        // matters here.
        let start = Instant::now();
        assert_eq!(
            lead_in(&path, "t9", start + Duration::from_millis(300)),
            None
        );
        let took = start.elapsed();
        assert!(
            took >= Duration::from_millis(300) - POLL,
            "gave up early: {took:?}"
        );
        assert!(took < Duration::from_secs(2), "did not give up: {took:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
