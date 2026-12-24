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

/// The messages of turn `turn` since its last tool result, and `TurnText`.
fn read_turn(tail: &str, turn: &str) -> (Vec<String>, TurnText) {
    let mut said: Vec<String> = Vec::new();
    let mut out = TurnText::default();
    let mut asked = false;
    for row in rows(tail) {
        let Some(p) = row.get("payload") else {
            continue;
        };
        if let Some(p) = event(&row, "item_completed") {
            if text(p, "turn_id") != turn {
                continue;
            }
            let Some(item) = p.get("item") else {
                continue;
            };
            match text(item, "type") {
                "UserMessage" => {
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
        } else if text(&row, "type") == "response_item" {
            match text(p, "type") {
                // `exec`'s input is a script that calls the tools.
                "function_call" => asked = text(p, "name").starts_with("request_user_input"),
                "custom_tool_call" => asked = text(p, "input").contains("request_user_input"),
                "function_call_output" | "custom_tool_call_output" => {
                    if !said.is_empty() || asked {
                        let before = std::mem::take(&mut said).join("\n\n");
                        out.before_reply = (!asked && !before.is_empty()).then_some(before);
                    }
                    asked = false;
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
