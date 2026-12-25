//! Codex CLI session file ("rollout") reader.
//!
//! Codex's hooks carry the reply, the tools and the questions. A few things
//! are only in the session's file (`transcript_path`), one JSON row per line,
//! `{type, payload}`:
//! - who drives the session: `session_meta` `source` on the first line (`cli`,
//!   `exec`, `vscode` for the desktop app, or an object for a subagent) and,
//!   for each turn, `task_started` `turn_trigger` (`user` in the terminal,
//!   `exec`, `composer` in the desktop app): a session resumed in another
//!   host keeps its `source`;
//! - who approves (`approvals_reviewer`): `PermissionRequest` also runs when
//!   the automatic reviewer decides and the user is never asked;
//! - the text before a question or a tool, and a proposed plan
//!   (`item_completed` with an `AgentMessage` or a `Plan`).
//!
//! Codex does not call the format stable, so nothing here may fail an event:
//! what is not found is `None` and the event is handled without it.
use crate::text;
use crate::transcript::read_tail;
use serde_json::Value;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// The longest first line read (it holds the session's instructions).
const FIRST_LINE_MAX: u64 = 4 * 1024 * 1024;

/// Who drives a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driver {
    /// The user, in the terminal.
    Terminal,
    /// An agent another agent started.
    Subagent,
    /// `codex exec`, the desktop app or another program.
    Program,
}

/// The text of the turn's messages at `Stop`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct TurnText {
    /// The message before the turn's last tool, unless that was a question
    /// (its text was read as the lead-in).
    pub before_reply: Option<String>,
    /// The plan the turn proposed.
    pub plan: Option<String>,
}

fn rows(tail: &str) -> impl Iterator<Item = Value> + '_ {
    tail.lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
}

/// The payload of an `event_msg` row of `kind`.
fn event<'a>(row: &'a Value, kind: &str) -> Option<&'a Value> {
    let p = row.get("payload")?;
    (text(row, "type") == "event_msg" && text(p, "type") == kind).then_some(p)
}

/// The `turn_trigger` of a `task_started` line.
fn trigger_of(line: &str) -> Option<String> {
    if !line.contains("\"task_started\"") {
        return None;
    }
    let row: Value = serde_json::from_str(line).ok()?;
    let p = event(&row, "task_started")?;
    let trigger = text(p.get("turn_attribution")?, "turn_trigger");
    Some(trigger.to_string()).filter(|s| !s.is_empty())
}

/// Who drives the session: its first line and the `turn_trigger` of its
/// newest turn. The turn decides, as a session goes on in another host with
/// the `source` it was started with. A first line without a `source`
/// (another format) counts as the terminal: Sonara rather speaks than falls
/// silent.
pub fn driver_from(first_line: &str, trigger: Option<&str>) -> Driver {
    let row: Value = serde_json::from_str(first_line).unwrap_or(Value::Null);
    let meta = row.get("payload").unwrap_or(&Value::Null);
    match meta.get("source") {
        // `thread_spawn` and the like: who started it is in `originator`.
        Some(Value::Object(_)) => match text(meta, "originator") {
            "Codex Desktop" | "codex_exec" => Driver::Program,
            _ => Driver::Subagent,
        },
        Some(Value::String(source)) => match trigger {
            Some("user") => Driver::Terminal,
            Some("exec" | "composer") => Driver::Program,
            _ if source == "cli" => Driver::Terminal,
            _ => Driver::Program,
        },
        _ => Driver::Terminal,
    }
}

/// `driver_from` of the session file at `path`. `None`: it cannot be read.
pub fn driver(path: &Path) -> Option<Driver> {
    let file = std::fs::File::open(path).ok()?;
    let mut first = Vec::new();
    BufReader::new(file.take(FIRST_LINE_MAX))
        .read_until(b'\n', &mut first)
        .ok()?;
    let first = String::from_utf8_lossy(&first);
    Some(driver_from(&first, newest(path, trigger_of).as_deref()))
}

/// What `of` finds in the last line that has it: at the file's end, else
/// (a turn of over 2 MB) in all of it.
fn newest(path: &Path, of: impl Fn(&str) -> Option<String>) -> Option<String> {
    let near = read_tail(path).and_then(|t| t.lines().rev().find_map(&of));
    near.or_else(|| {
        let mut reader = BufReader::new(std::fs::File::open(path).ok()?);
        let (mut last, mut line) = (None, Vec::new());
        while reader.read_until(b'\n', &mut line).ok()? > 0 {
            last = of(&String::from_utf8_lossy(&line)).or(last);
            line.clear();
        }
        last
    })
}

fn reviewer_of(line: &str) -> Option<String> {
    if !line.contains("\"approvals_reviewer\"") {
        return None;
    }
    let row: Value = serde_json::from_str(line).ok()?;
    let p = row.get("payload")?;
    let settings = match text(&row, "type") {
        "turn_context" => p,
        "event_msg" => p.get("thread_settings")?,
        _ => return None,
    };
    Some(text(settings, "approvals_reviewer").to_string()).filter(|s| !s.is_empty())
}

/// Whether the automatic reviewer answers the session's approvals, by the
/// newest setting in the file. Not found: the user is asked.
pub fn reviewed_automatically(path: &Path) -> bool {
    newest(path, reviewer_of).is_some_and(|r| r != "user")
}

fn agent_text(item: &Value) -> Option<String> {
    // A question or message sent while the agent works on is an
    // `AgentMessage` too (`delivery` `async`): its hook brings it.
    if text(item, "delivery") == "async" {
        return None;
    }
    let parts: Vec<&str> = item
        .get("content")?
        .as_array()?
        .iter()
        .map(|c| text(c, "text").trim())
        .filter(|t| !t.is_empty())
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Whether `script`, the JavaScript the `exec` tool runs, calls a question
/// tool: outside its quotes and comments, where the name may be what the
/// agent searches for (a template literal may hold a call). `Some(false)`:
/// it may not have got there, or have caught the error.
fn asks(script: &str) -> Option<bool> {
    let (mut code, mut literals) = (String::new(), String::new());
    let mut chars = script.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, chars.peek()) {
            ('"' | '\'' | '`', _) => {
                while let Some(d) = chars.next().filter(|d| *d != c) {
                    if d == '\\' {
                        chars.next();
                    } else if c == '`' && !d.is_whitespace() {
                        // `${...}` in it is code, so a call in it counts.
                        literals.push(d);
                    }
                }
                code.push(c);
            }
            ('/', Some('/')) => {
                chars.by_ref().find(|d| *d == '\n');
            }
            ('/', Some('*')) => {
                chars.next();
                while let Some(d) = chars.next() {
                    if d == '*' && chars.next_if_eq(&'/').is_some() {
                        break;
                    }
                }
            }
            _ if c.is_whitespace() => {}
            _ => code.push(c),
        }
    }
    let calls = ["", "_async"]
        .iter()
        .map(|end| format!("tools.request_user_input{end}("))
        .any(|call| code.contains(&call) || literals.contains(&call));
    calls.then(|| !code.contains("catch") && !code.contains("typeof"))
}

/// Whether the output `p` is that of a question the user got. A script that
/// still runs counts: it may wait for the answer. `aborted before dispatch`:
/// the call was dropped before it ran.
fn was_asked(p: &Value) -> bool {
    // A list of parts, or one string (a script that printed nothing).
    let out = match p.get("output") {
        Some(Value::Array(parts)) => parts.first().map_or("", |c| text(c, "text")),
        Some(Value::String(s)) => s,
        _ => return true,
    };
    if text(p, "type") == "custom_tool_call_output" {
        return !out.starts_with("Script failed") && !out.starts_with("aborted before");
    }
    // The answers, or `aborted by user`; anything else is an error.
    out.starts_with('{') || out.starts_with("aborted by")
}

/// The messages of turn `turn` since its last tool result, and `TurnText`.
fn read_turn(tail: &str, turn: &str) -> (Vec<String>, TurnText) {
    let mut said: Vec<String> = Vec::new();
    let mut out = TurnText::default();
    // The calls that ask a question and have no output yet, and whether
    // they surely do.
    let mut asking: Vec<(&str, bool)> = Vec::new();
    let rows: Vec<Value> = rows(tail).collect();
    for row in &rows {
        let Some(p) = row.get("payload") else {
            continue;
        };
        if let Some(p) = event(row, "item_completed") {
            if text(p, "turn_id") != turn {
                continue;
            }
            let Some(item) = p.get("item") else {
                continue;
            };
            match text(item, "type") {
                // `HookPrompt`: another `Stop` hook sent the agent on, and
                // the `Stop` before it read all of this.
                "UserMessage" | "HookPrompt" => {
                    said.clear();
                    out = TurnText::default();
                }
                "AgentMessage" => said.extend(agent_text(item)),
                "Plan" => {
                    let plan = text(item, "text").trim();
                    if !plan.is_empty() {
                        out.plan = Some(plan.to_string());
                    }
                }
                _ => {}
            }
        } else if text(row, "type") == "response_item" {
            let id = text(p, "call_id");
            match text(p, "type") {
                "function_call" if text(p, "name").starts_with("request_user_input") => {
                    asking.push((id, true));
                }
                "custom_tool_call" => {
                    asking.extend(asks(text(p, "input")).map(|sure| (id, sure)));
                }
                "function_call_output" | "custom_tool_call_output" => {
                    let question = asking.iter().position(|(a, _)| *a == id);
                    let question = question.map(|i| asking.remove(i).1 && was_asked(p));
                    let text = (!said.is_empty()).then(|| said.join("\n\n"));
                    match question {
                        // Perhaps never asked and its text not read: the
                        // agent may ask again, with that text before it.
                        Some(false) => out.before_reply = text.or(out.before_reply),
                        Some(true) => {
                            said.clear();
                            out.before_reply = None;
                        }
                        None => {
                            said.clear();
                            out.before_reply = text.or(out.before_reply);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    (said, out)
}

/// The text before the question that turn `turn` asks now (pure).
pub fn lead_in_from(tail: &str, turn: &str) -> Option<String> {
    let (said, _) = read_turn(tail, turn);
    (!said.is_empty()).then(|| said.join("\n\n"))
}

/// `lead_in_from` of the session file at `path`.
pub fn lead_in(path: &Path, turn: &str) -> Option<String> {
    lead_in_from(&read_tail(path)?, turn)
}

/// The text before the reply and the plan of turn `turn` (pure).
pub fn turn_text_from(tail: &str, turn: &str) -> TurnText {
    read_turn(tail, turn).1
}

/// `turn_text_from` of the session file at `path`.
pub fn turn_text(path: &Path, turn: &str) -> TurnText {
    read_tail(path)
        .map(|t| turn_text_from(&t, turn))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn meta(source: Value) -> String {
        json!({"type": "session_meta", "payload": {"source": source}}).to_string()
    }
    fn started(trigger: &str) -> String {
        json!({"type": "event_msg", "payload": {"type": "task_started",
            "turn_attribution": {"turn_trigger": trigger}}})
        .to_string()
    }
    fn item(turn: &str, item: Value) -> String {
        json!({"type": "event_msg", "payload": {"type": "item_completed", "turn_id": turn,
            "item": item}})
        .to_string()
    }
    fn said(turn: &str, t: &str) -> String {
        item(
            turn,
            json!({"type": "AgentMessage", "content": [{"type": "Text", "text": t}]}),
        )
    }
    fn call(name: &str) -> String {
        json!({"type": "response_item", "payload": {"type": "function_call", "name": name}})
            .to_string()
    }
    fn output() -> String {
        json!({"type": "response_item", "payload": {"type": "function_call_output"}}).to_string()
    }

    #[test]
    fn the_newest_turn_tells_who_drives_the_session() {
        let of = |source: &str, trigger| driver_from(&meta(json!(source)), trigger);
        // The host it was started in, before its first turn.
        assert_eq!(of("cli", None), Driver::Terminal);
        assert_eq!(of("exec", None), Driver::Program);
        assert_eq!(of("vscode", None), Driver::Program);
        // Each may go on in another one with the same `source`.
        for source in ["cli", "exec", "vscode"] {
            assert_eq!(of(source, Some("user")), Driver::Terminal, "{source}");
            assert_eq!(of(source, Some("exec")), Driver::Program, "{source}");
            assert_eq!(of(source, Some("composer")), Driver::Program, "{source}");
        }
        // Another format.
        assert_eq!(driver_from("", None), Driver::Terminal);
    }

    #[test]
    fn a_subagent_belongs_to_the_host_of_its_session() {
        let of = |originator: &str| {
            let source = json!({"subagent": {"thread_spawn": {}}});
            let row = json!({"type": "session_meta",
                "payload": {"source": source, "originator": originator}});
            driver_from(&row.to_string(), Some("user"))
        };
        assert_eq!(of("codex-tui"), Driver::Subagent);
        assert_eq!(of("Codex Desktop"), Driver::Program);
        assert_eq!(of("codex_exec"), Driver::Program);
    }

    #[test]
    fn a_turn_longer_than_the_tail_keeps_its_driver() {
        let path =
            std::env::temp_dir().join(format!("sonara-codex-long-{}.jsonl", std::process::id()));
        let long = said("t1", &"x".repeat(crate::transcript::TAIL as usize + 10));
        let rows = [meta(json!("exec")), started("exec"), started("user"), long];
        std::fs::write(&path, rows.join("\n")).unwrap();
        assert_eq!(driver(&path), Some(Driver::Terminal));
        let _ = std::fs::remove_file(&path);
        assert_eq!(driver(&path), None);
    }

    #[test]
    fn the_lead_in_is_the_turns_text_since_its_last_tool() {
        let tail = [
            said("t0", "Old turn."),
            said("t1", "First I look."),
            call("exec_command"),
            output(),
            said("t1", "Two questions."),
            call("request_user_input"),
        ]
        .join("\n");
        assert_eq!(lead_in_from(&tail, "t1").as_deref(), Some("Two questions."));
        assert_eq!(lead_in_from(&tail, "t2"), None);
        // A second question right after the first has no text of its own.
        let tail = [tail, output(), call("request_user_input")].join("\n");
        assert_eq!(lead_in_from(&tail, "t1"), None);
    }

    #[test]
    fn the_text_before_the_reply_is_that_of_the_last_tool_unless_a_question() {
        let report = [
            said("t1", "The report."),
            call("exec_command"),
            output(),
            said("t1", "Done."),
        ]
        .join("\n");
        let got = turn_text_from(&report, "t1");
        assert_eq!(got.before_reply.as_deref(), Some("The report."));
        let asked = [
            said("t1", "Two questions."),
            call("request_user_input"),
            output(),
            said("t1", "Done."),
        ]
        .join("\n");
        assert_eq!(turn_text_from(&asked, "t1").before_reply, None);
    }

    #[test]
    fn a_turn_a_stop_hook_continued_keeps_nothing_from_before_the_continuation() {
        // Another plugin's Stop hook sent the agent on in the same turn: the
        // first Stop read all of this.
        let first = [
            said("t1", "The report."),
            call("exec_command"),
            output(),
            item("t1", json!({"type": "Plan", "text": "1. Boil."})),
            said("t1", "Done."),
            item(
                "t1",
                json!({"type": "HookPrompt", "fragments": [{"text": "Run the tests."}]}),
            ),
        ]
        .join("\n");
        let next = [first.clone(), said("t1", "Fixed.")].join("\n");
        assert_eq!(turn_text_from(&next, "t1"), TurnText::default());
        // A tool first: the first reply is not the text before the new one.
        let next = [first.clone(), call("exec_command"), output()].join("\n");
        let next = [next, said("t1", "Fixed.")].join("\n");
        assert_eq!(turn_text_from(&next, "t1"), TurnText::default());
        // Nor the lead-in of a question.
        let next = [first.clone(), call("request_user_input")].join("\n");
        assert_eq!(lead_in_from(&next, "t1"), None);
        // What the agent writes after it counts.
        let next = [
            first,
            said("t1", "Two tests failed."),
            call("exec_command"),
            output(),
            said("t1", "Fixed."),
        ]
        .join("\n");
        let got = turn_text_from(&next, "t1").before_reply;
        assert_eq!(got.as_deref(), Some("Two tests failed."));
    }

    fn row(p: Value) -> String {
        json!({"type": "response_item", "payload": p}).to_string()
    }
    /// The text before the reply of a turn that says "Soup is warm.", then
    /// runs `script` with the `exec` tool, which gives `out`.
    fn before_reply_of_script(script: &str, out: Value) -> Option<String> {
        let tail = [
            said("t1", "Soup is warm."),
            row(
                json!({"type": "custom_tool_call", "name": "exec", "call_id": "c1",
                "input": script}),
            ),
            row(json!({"type": "custom_tool_call_output", "call_id": "c1", "output": out})),
            said("t1", "Done."),
        ]
        .join("\n");
        turn_text_from(&tail, "t1").before_reply
    }
    fn script_output(state: &str) -> Value {
        json!([{"type": "input_text", "text": format!("{state}\nWall time 0.1 seconds\nOutput:\n")},
            {"type": "input_text", "text": "x"}])
    }

    #[test]
    fn a_script_that_only_mentions_the_question_tool_keeps_the_text_before_it() {
        for script in [
            r#"text(await tools.exec_command({cmd: "rg request_user_input"}))"#,
            r#"text(await tools.exec_command({cmd: "rg 'tools.request_user_input(' \"src\""}))"#,
            "// tools.request_user_input({}) isn't here\ntext(1)",
            "/* 2 * 2, tools.request_user_input({}) **/ text(1)",
            "text(typeof tools.request_user_input)",
        ] {
            let got = before_reply_of_script(script, script_output("Script completed"));
            assert_eq!(got.as_deref(), Some("Soup is warm."), "{script}");
        }
    }

    #[test]
    fn a_question_that_failed_keeps_the_text_before_it() {
        let ask = "text(await tools.request_user_input({questions: []}))";
        for out in [
            script_output("Script failed"),
            json!("Script failed\nWall time 0.0 seconds\nOutput:\n"),
            // Dropped before it ran, as for a message of another agent.
            json!("aborted before dispatch"),
        ] {
            let got = before_reply_of_script(ask, out.clone());
            assert_eq!(got.as_deref(), Some("Soup is warm."), "{out}");
        }
        // The model called a tool that this session does not have, alone or
        // beside another one.
        let question = row(
            json!({"type": "function_call", "name": "request_user_input",
            "call_id": "q"}),
        );
        let refused = row(json!({"type": "function_call_output", "call_id": "q",
            "output": "unsupported call: request_user_input"}));
        let tool = row(json!({"type": "function_call", "name": "exec_command", "call_id": "x"}));
        let ran = row(json!({"type": "function_call_output", "call_id": "x", "output": "ok"}));
        for calls in [
            vec![&question, &refused],
            vec![&tool, &question, &ran, &refused],
            vec![&question, &tool, &refused, &ran],
        ] {
            let mut tail = said("t1", "Soup is warm.");
            for c in calls {
                tail = [tail.as_str(), c].join("\n");
            }
            let got = turn_text_from(&tail, "t1").before_reply;
            assert_eq!(got.as_deref(), Some("Soup is warm."), "{tail}");
        }
    }

    #[test]
    fn a_question_that_may_have_failed_keeps_the_text_before_it() {
        for script in [
            "try { await tools.request_user_input({}) } catch (e) { text(e.message) }",
            "if (typeof tools.request_user_input === 'function') await tools.request_user_input({})",
        ] {
            let got = before_reply_of_script(script, script_output("Script completed"));
            assert_eq!(got.as_deref(), Some("Soup is warm."), "{script}");
        }
        let of = |out: &str| {
            let tail = [
                said("t1", "Soup is warm."),
                call("request_user_input"),
                row(json!({"type": "function_call_output", "output": out})),
            ]
            .join("\n");
            turn_text_from(&tail, "t1").before_reply
        };
        for error in ["some new error", "aborted before dispatch"] {
            assert_eq!(of(error).as_deref(), Some("Soup is warm."), "{error}");
        }
        for shown in [
            r#"{"answers":{}}"#,
            r#"{"accepted":true}"#,
            "aborted by user after 3.6s",
        ] {
            assert_eq!(of(shown), None, "{shown}");
        }
    }

    #[test]
    fn a_question_asked_again_after_it_failed_has_the_text_before_the_first() {
        let ask = |id: &str| {
            row(json!({"type": "custom_tool_call", "call_id": id,
                "input": "await tools.request_user_input({})"}))
        };
        let out = |id: &str, state: &str| {
            row(json!({"type": "custom_tool_call_output", "call_id": id,
                "output": script_output(state)}))
        };
        let tail = [
            said("t1", "Soup is warm."),
            ask("a"),
            out("a", "Script failed"),
            ask("b"),
        ]
        .join("\n");
        assert_eq!(lead_in_from(&tail, "t1").as_deref(), Some("Soup is warm."));
        let tail = [tail, out("b", "Script completed"), said("t1", "Done.")].join("\n");
        assert_eq!(turn_text_from(&tail, "t1").before_reply, None);
    }

    #[test]
    fn a_question_a_script_asked_does_not_repeat_the_text_before_it() {
        for script in [
            "text(await tools.request_user_input({questions: []}))",
            "const t = \"it's\";\nawait tools\n  .request_user_input_async({questions: []})",
            "text(`It's: ${JSON.stringify(await tools.request_user_input({questions: []}))}`)",
            // `catch` in the question's own words, not in the code.
            "text(await tools.request_user_input({questions: [{question: `Show the topic at checkout?`}]}))",
        ] {
            // `running`: the script still waits for the user.
            for state in ["Script completed", "Script running with cell ID 1"] {
                // One that printed nothing yet has a plain string.
                let bare = json!(format!("{state}\nWall time 0.0 seconds\nOutput:\n"));
                for out in [script_output(state), bare] {
                    let got = before_reply_of_script(script, out);
                    assert_eq!(got, None, "{script} {state}");
                }
            }
        }
    }

    #[test]
    fn an_async_question_is_not_the_agents_text() {
        let q = item(
            "t1",
            json!({"type": "AgentMessage", "delivery": "async",
                "content": [{"type": "Text", "text": "Pick a colour?\n- Red"}]}),
        );
        assert_eq!(lead_in_from(&q, "t1"), None);
    }

    #[test]
    fn a_plan_is_found_in_its_own_turn_only() {
        let tail = item(
            "t1",
            json!({"type": "Plan", "text": "# Plan\n\n1. Boil.\n"}),
        );
        assert_eq!(
            turn_text_from(&tail, "t1").plan.as_deref(),
            Some("# Plan\n\n1. Boil.")
        );
        assert_eq!(turn_text_from(&tail, "t2").plan, None);
    }

    #[test]
    fn the_newest_approval_reviewer_counts_even_far_from_the_end() {
        let ctx = |r: &str| {
            json!({"type": "turn_context", "payload": {"approvals_reviewer": r}}).to_string()
        };
        let path = std::env::temp_dir().join(format!("sonara-codex-{}.jsonl", std::process::id()));
        let write = |lines: &[String]| std::fs::write(&path, lines.join("\n")).unwrap();
        write(&[ctx("user"), ctx("auto_review")]);
        assert!(reviewed_automatically(&path));
        write(&[ctx("auto_review"), ctx("user")]);
        assert!(!reviewed_automatically(&path));
        let long = said("t1", &"x".repeat(crate::transcript::TAIL as usize + 10));
        write(&[ctx("user"), ctx("auto_review"), long]);
        assert!(reviewed_automatically(&path));
        write(&[said("t1", "No setting here.")]);
        assert!(!reviewed_automatically(&path));
        let _ = std::fs::remove_file(&path);
        assert!(!reviewed_automatically(&path));
    }
}
