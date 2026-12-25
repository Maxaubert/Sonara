//! Codex CLI hook payload mapping.
//!
//! Codex's hooks look like Claude Code's (`session_id`, `tool_name`,
//! `last_assistant_message`), so nothing in a payload tells them apart:
//! `codex/hooks.json` names the host. What differs:
//! - no text while it streams: a turn's text is sent at a question and at
//!   `Stop`;
//! - `request_user_input` waits for the answer;
//!   `request_user_input_async` returns at once, the agent works on and the
//!   answer is the user's next prompt, so its `PostToolUse` is no answer;
//! - `PermissionRequest` also runs when the automatic reviewer decides;
//! - sessions share a background server and their hooks get **its**
//!   environment, so the tab id there may be another tab's: `host_tab` is
//!   never sent (`question_shown` finds the session by the question's text or
//!   its number);
//! - `codex exec`, the desktop app and subagents run the same hooks. Only
//!   the session in the terminal speaks (and a subagent's approval, which
//!   the user must give).
//!
//! The hook writes nothing to stdout: Codex would give it to the model, and
//! an approval is never answered for the user.
use crate::codex_transcript::{Driver, TurnText};
use crate::{
    basename, label, lead_in_stream, msg, open, questions, text, with_label, Hints,
    DEFAULT_CHANNEL, TOOL_NOTICE,
};
use serde_json::{json, Map, Value};

/// What only the session's file tells (`codex_transcript`); each is looked
/// up when an event needs it.
pub struct Session<'a> {
    pub driver: &'a dyn Fn() -> Driver,
    pub reviewed_automatically: &'a dyn Fn() -> bool,
    /// The text before the question asked now.
    pub lead_in: &'a dyn Fn() -> Option<String>,
    pub turn_text: &'a dyn Fn() -> TurnText,
}

/// The tools whose hook Codex waits for (`codex/hooks.json`); the notice of
/// every tool leaves them out.
pub const READ_TOOLS: &[&str] = &[
    "request_user_input",
    "request_user_input_async",
    "send_message_to_user_async",
];

/// The keys of the form `request_user_input` shows.
const FORM: Hints = Hints {
    select: "Press the option's number to choose, or Escape to interrupt.",
    once: Some(crate::SELECT_ONCE),
    multi: "",
    many: crate::MANY_NOTE,
};
/// `request_user_input_async` shows no form.
const TYPED: Hints = Hints {
    select: "Type your answer and press Enter.",
    once: None,
    multi: "",
    many: "",
};
const APPROVE_HINT: &str = "Press Y to approve, or Escape to say no.";
/// An MCP tool's approval is a form with numbered choices.
const APPROVE_MCP_HINT: &str = "Press 1 to allow, or Escape to cancel.";
const PLAN_HINT: &str = "Use the arrow keys and Enter to choose, or Escape to go back.";

/// The files an `apply_patch` changes, by name.
fn patched_files(patch: &str) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    for line in patch.lines() {
        let path = ["Update", "Add", "Delete"]
            .iter()
            .find_map(|k| line.strip_prefix(&format!("*** {k} File: ")));
        let name = path.map_or("", |p| basename(p.trim()));
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// A short, speakable description of a Codex tool call.
pub fn tool_summary(tool: &str, input: &Value) -> String {
    let command = text(input, "command").trim();
    match tool {
        "Bash" if !command.is_empty() => command.chars().take(120).collect(),
        "apply_patch" => match patched_files(command).as_slice() {
            [] => tool.to_string(),
            files => files.join(", ").chars().take(120).collect(),
        },
        _ => tool.to_string(),
    }
}

/// The approval in words: Codex's reason, else what it wants to run.
fn approval(tool: &str, input: &Value) -> String {
    // `mcp__<server>__<tool>`: its input is the call's own arguments, so a
    // `description` there is no reason.
    if let Some(mcp) = tool.strip_prefix("mcp__") {
        return match mcp.split_once("__") {
            Some((server, name)) => format!("Codex wants to use {name} of {server}."),
            None => format!("Codex wants to use {mcp}."),
        };
    }
    let reason = text(input, "description").trim();
    if !reason.is_empty() {
        return reason.to_string();
    }
    let what = tool_summary(tool, input);
    match tool {
        "apply_patch" if what != tool => format!("Codex wants to edit {what}."),
        _ => format!("Codex wants to run {what}"),
    }
}

/// The questions of either tool in the shape `crate::questions` reads:
/// `request_user_input_async` calls the question `title`.
fn normalize(input: &Value) -> Value {
    let qs: Vec<Value> = input
        .get("questions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|q| {
            let mut q = q.clone();
            if let Some(o) = q.as_object_mut() {
                if !o.contains_key("question") {
                    if let Some(t) = o.remove("title") {
                        o.insert("question".into(), t);
                    }
                }
            }
            q
        })
        .collect();
    json!({ "questions": qs })
}

fn block(channel: &str, delta: &str) -> Value {
    let mut m = msg("stream", channel);
    m.insert("delta".into(), json!(delta));
    m.insert("index".into(), json!(0));
    m.insert("final".into(), json!(true));
    Value::Object(m)
}

fn decision(channel: &str, kind: &str, body: &str, hint: &str) -> Value {
    let mut m = msg("ask", channel);
    m.insert("kind".into(), json!(kind));
    m.insert("text".into(), json!(body));
    m.insert("hint".into(), json!(hint));
    Value::Object(m)
}

/// Map one Codex hook event to protocol messages (no `t` yet). Pure: the
/// environment is read through `env`, the session's file through `session`.
pub fn map_event(
    event: &str,
    payload: &Value,
    env: &dyn Fn(&str) -> Option<String>,
    session: &Session,
) -> Vec<Value> {
    let label = std::cell::LazyCell::new(|| label(payload, env));
    let opened = |channel: &str| open(channel, label.as_deref(), &|_| None);
    let msgs = map_unlabelled(event, payload, &opened, session);
    if msgs.is_empty() {
        return msgs;
    }
    with_label(msgs, label.as_deref())
}

fn map_unlabelled(
    event: &str,
    payload: &Value,
    open: &dyn Fn(&str) -> Value,
    session: &Session,
) -> Vec<Value> {
    let channel = match text(payload, "session_id") {
        "" => DEFAULT_CHANNEL,
        s => s,
    };
    let empty = Value::Object(Map::new());
    let tool = text(payload, "tool_name");
    let input = payload.get("tool_input").unwrap_or(&empty);
    // Events that never say anything: the session's file is not read.
    match event {
        TOOL_NOTICE if READ_TOOLS.contains(&tool) => return Vec::new(),
        "PostToolUse" if tool != "request_user_input" => return Vec::new(),
        "PreToolUse" if !READ_TOOLS.contains(&tool) => return Vec::new(),
        _ => {}
    }
    let approval_asked = event == "PermissionRequest";
    let subagent = !text(payload, "agent_id").is_empty();
    match (session.driver)() {
        Driver::Terminal if !subagent || approval_asked => {}
        // It works in the user's session and only the user can approve.
        Driver::Terminal | Driver::Subagent if approval_asked => {}
        _ => return Vec::new(),
    }
    match event {
        "SessionStart" => {
            let mut out = vec![open(channel)];
            // A compaction starts no session (see the Claude mapping).
            if text(payload, "source") != "compact" {
                out.push(Value::Object(msg("focus", channel)));
            }
            out
        }
        "UserPromptSubmit" => vec![
            open(channel),
            Value::Object(msg("focus", channel)),
            Value::Object(msg("turn_start", channel)),
        ],
        "PreToolUse" if tool == "send_message_to_user_async" => {
            match text(input, "message").trim() {
                "" => Vec::new(),
                // Sent while the agent works on, as it cannot wait.
                t => {
                    let mut m = msg("ask", channel);
                    m.insert("kind".into(), json!("message"));
                    m.insert("text".into(), json!(t));
                    vec![Value::Object(m)]
                }
            }
        }
        "PreToolUse" => {
            let mut out = Vec::new();
            if let Some(t) = (session.lead_in)() {
                out.push(Value::Object(lead_in_stream(channel, &t)));
            }
            let hints = if tool == "request_user_input" {
                &FORM
            } else {
                &TYPED
            };
            let id = text(payload, "tool_use_id");
            for mut ask in questions(channel, &normalize(input), hints) {
                if let (false, Some(m)) = (id.is_empty(), ask.as_object_mut()) {
                    m.insert("tool_use_id".into(), json!(id));
                }
                out.push(ask);
            }
            out
        }
        TOOL_NOTICE => {
            let mut m = msg("tool", channel);
            m.insert("name".into(), json!(tool));
            m.insert("summary".into(), json!(tool_summary(tool, input)));
            // Announced only, as a subagent's: the agent works on while an
            // async question waits, so a tool does not mean it was
            // answered (`answered` and the next prompt say so).
            m.insert("subagent".into(), json!(true));
            vec![Value::Object(m)]
        }
        "PostToolUse" => vec![Value::Object(msg("answered", channel))],
        "PermissionRequest" if !(session.reviewed_automatically)() => {
            let hint = if tool.starts_with("mcp__") {
                APPROVE_MCP_HINT
            } else {
                APPROVE_HINT
            };
            let mut ask = decision(channel, "permission", &approval(tool, input), hint);
            // Codex asks no approval for a question, so this one is never
            // the prompt of an async question that still waits.
            ask["standalone"] = json!(true);
            vec![ask]
        }
        "Stop" => {
            let mut out = Vec::new();
            let mut end = msg("turn_end", channel);
            let turn = (session.turn_text)();
            let reply = text(payload, "last_assistant_message").trim();
            if !reply.is_empty() {
                // As for Antigravity: blocks for the read modes that read
                // the turn's text, `reply` for `final`.
                out.extend(turn.before_reply.iter().map(|t| block(channel, t)));
                out.push(block(channel, reply));
                end.insert("reply".into(), json!(reply));
                if let Some(b) = &turn.before_reply {
                    end.insert("before_reply".into(), json!(b));
                }
            }
            out.extend(
                turn.plan
                    .iter()
                    .map(|p| decision(channel, "plan", p, PLAN_HINT)),
            );
            out.push(Value::Object(end));
            out
        }
        // The user stopped the turn: `Stop` does not come, and a question
        // or approval on screen is gone.
        "Interrupt" => vec![
            Value::Object(msg("answered", channel)),
            Value::Object(msg("turn_end", channel)),
        ],
        "SessionEnd" => vec![Value::Object(msg("channel_close", channel))],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(driver: Driver, auto: bool, lead: Option<&str>, turn: TurnText) -> TestSession {
        TestSession {
            driver,
            auto,
            lead: lead.map(str::to_string),
            turn,
        }
    }
    struct TestSession {
        driver: Driver,
        auto: bool,
        lead: Option<String>,
        turn: TurnText,
    }
    impl TestSession {
        fn map(&self, event: &str, payload: &Value) -> Vec<Value> {
            // The tab of whoever started Codex's background server.
            let env = |k: &str| (k == "FLARE_TAB_ID").then(|| "another-tab".to_string());
            map_event(
                event,
                payload,
                &env,
                &Session {
                    driver: &|| self.driver,
                    reviewed_automatically: &|| self.auto,
                    lead_in: &|| self.lead.clone(),
                    turn_text: &|| self.turn.clone(),
                },
            )
        }
    }
    fn terminal() -> TestSession {
        session(Driver::Terminal, false, None, TurnText::default())
    }
    fn types(msgs: &[Value]) -> Vec<&str> {
        msgs.iter().filter_map(|m| m["type"].as_str()).collect()
    }
    fn with(mut p: Value, more: Value) -> Value {
        for (k, v) in more.as_object().unwrap() {
            p[k] = v.clone();
        }
        p
    }
    fn payload(more: Value) -> Value {
        with(json!({"session_id": "s1", "turn_id": "t1"}), more)
    }

    #[test]
    fn a_prompt_opens_the_session_without_a_tab() {
        let got = terminal().map("UserPromptSubmit", &payload(json!({"prompt": "hi"})));
        assert_eq!(types(&got), ["channel_open", "focus", "turn_start"]);
        assert!(got.iter().all(|m| m["channel"] == "s1"));
        assert!(got[0].get("host_tab").is_none(), "{got:?}");
        let got = terminal().map("SessionStart", &payload(json!({"source": "compact"})));
        assert_eq!(types(&got), ["channel_open"]);
    }

    #[test]
    fn a_question_set_is_read_with_the_text_before_it() {
        let s = session(
            Driver::Terminal,
            false,
            Some("Soup is warm."),
            TurnText::default(),
        );
        let p = payload(
            json!({"tool_name": "request_user_input", "tool_use_id": "c1",
            "tool_input": {"questions": [
                {"id": "a", "header": "Colour", "question": "Pick a colour?",
                 "options": [{"label": "Red", "description": "A warm shade."}]},
                {"id": "b", "header": "Size", "question": "Pick a size?",
                 "options": [{"label": "Small", "description": "Light."}]}]}}),
        );
        let got = s.map("PreToolUse", &p);
        assert_eq!(types(&got), ["stream", "ask", "ask"]);
        assert_eq!(got[0]["delta"], "Soup is warm.");
        assert_eq!(got[0]["lead_in"], true);
        assert_eq!(got[1]["text"], "Pick a colour?");
        assert_eq!(got[1]["options"][0]["description"], "A warm shade.");
        assert_eq!(got[1]["hint"], FORM.select);
        assert_eq!(got[1]["tool_use_id"], "c1");
        assert_eq!(
            (&got[2]["set_index"], &got[2]["set_size"]),
            (&json!(1), &json!(2))
        );
        assert_eq!(types(&s.map("PostToolUse", &p)), ["answered"]);
        assert!(s.map(TOOL_NOTICE, &p).is_empty());
    }

    #[test]
    fn an_async_question_is_read_and_its_return_is_no_answer() {
        let p = payload(json!({"tool_name": "request_user_input_async",
            "tool_input": {"questions": [{"title": "Pick a colour?", "options": ["Red", "Blue"]}]}}));
        let got = terminal().map("PreToolUse", &p);
        assert_eq!(types(&got), ["ask"]);
        assert_eq!(got[0]["text"], "Pick a colour?");
        assert_eq!(
            got[0]["options"],
            json!([{"label": "Red"}, {"label": "Blue"}])
        );
        assert_eq!(got[0]["hint"], TYPED.select);
        assert!(got[0].get("hint_once").is_none());
        assert!(terminal().map("PostToolUse", &p).is_empty());
        // The agent works on: the question still waits.
        let tool = payload(json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}));
        assert_eq!(terminal().map(TOOL_NOTICE, &tool)[0]["subagent"], true);
    }

    #[test]
    fn a_message_sent_while_working_is_read_at_once() {
        let p = payload(json!({"tool_name": "send_message_to_user_async",
            "tool_input": {"message": "Half way."}}));
        let got = terminal().map("PreToolUse", &p);
        assert_eq!(types(&got), ["ask"]);
        assert_eq!(
            (&got[0]["kind"], &got[0]["text"]),
            (&json!("message"), &json!("Half way."))
        );
    }

    #[test]
    fn an_approval_is_read_only_when_the_user_is_asked() {
        let p = payload(
            json!({"tool_name": "Bash", "tool_input": {"command": "echo hi",
            "description": "Do you want to write a file?"}}),
        );
        let got = terminal().map("PermissionRequest", &p);
        assert_eq!(types(&got), ["ask"]);
        assert_eq!(got[0]["kind"], "permission");
        assert_eq!(got[0]["text"], "Do you want to write a file?");
        assert_eq!(got[0]["standalone"], true);
        let auto = session(Driver::Terminal, true, None, TurnText::default());
        assert!(auto.map("PermissionRequest", &p).is_empty());
        let p = payload(json!({"tool_name": "Bash", "tool_input": {"command": "echo hi"}}));
        let got = terminal().map("PermissionRequest", &p);
        assert_eq!(got[0]["text"], "Codex wants to run echo hi");
        let patch =
            "*** Begin Patch\n*** Update File: src/a.rs\n@@\n+x\n*** Add File: b.md\n+y\n*** End Patch";
        let p = payload(json!({"tool_name": "apply_patch", "tool_input": {"command": patch}}));
        let got = terminal().map("PermissionRequest", &p);
        assert_eq!(got[0]["text"], "Codex wants to edit a.rs, b.md.");
        let p = payload(json!({"tool_name": "mcp__tracker__create_issue",
            "tool_input": {"title": "Bug", "description": "A long issue body."}}));
        let got = terminal().map("PermissionRequest", &p);
        assert_eq!(
            got[0]["text"],
            "Codex wants to use create_issue of tracker."
        );
    }

    #[test]
    fn the_approval_hint_names_the_keys_of_the_form_codex_shows() {
        let hint = |tool: &str| {
            let p = payload(json!({"tool_name": tool, "tool_input": {}}));
            terminal().map("PermissionRequest", &p)[0]["hint"].clone()
        };
        assert_eq!(hint("Bash"), "Press Y to approve, or Escape to say no.");
        assert_eq!(
            hint("apply_patch"),
            "Press Y to approve, or Escape to say no."
        );
        // An MCP tool's form has numbered choices and ignores Y.
        assert_eq!(
            hint("mcp__tracker__create_issue"),
            "Press 1 to allow, or Escape to cancel."
        );
    }

    #[test]
    fn the_reply_is_sent_as_text_and_as_the_reply() {
        let s = session(
            Driver::Terminal,
            false,
            None,
            TurnText {
                before_reply: Some("The report.".into()),
                plan: None,
            },
        );
        let got = s.map(
            "Stop",
            &payload(json!({"last_assistant_message": " Done. "})),
        );
        assert_eq!(types(&got), ["stream", "stream", "turn_end"]);
        assert_eq!(got[0]["delta"], "The report.");
        assert_eq!(got[1]["delta"], "Done.");
        assert_eq!(got[2]["reply"], "Done.");
        assert_eq!(got[2]["before_reply"], "The report.");
    }

    #[test]
    fn a_turn_that_is_only_a_plan_reads_the_plan() {
        let s = session(
            Driver::Terminal,
            false,
            None,
            TurnText {
                before_reply: None,
                plan: Some("1. Boil water.".into()),
            },
        );
        let got = s.map("Stop", &payload(json!({"last_assistant_message": null})));
        assert_eq!(types(&got), ["ask", "turn_end"]);
        assert_eq!(
            (&got[0]["kind"], &got[0]["text"]),
            (&json!("plan"), &json!("1. Boil water."))
        );
        assert!(got[1].get("reply").is_none());
    }

    #[test]
    fn an_interrupt_ends_the_turn_and_its_question() {
        let got = terminal().map("Interrupt", &payload(json!({})));
        assert_eq!(types(&got), ["answered", "turn_end"]);
    }

    #[test]
    fn programs_and_subagents_stay_quiet_but_a_subagents_approval_is_heard() {
        let stop = payload(json!({"last_assistant_message": "Done."}));
        let ask = payload(json!({"tool_name": "Bash", "tool_input": {"command": "ls"}}));
        for (driver, heard) in [(Driver::Program, false), (Driver::Subagent, true)] {
            let s = session(driver, false, None, TurnText::default());
            for event in ["SessionStart", "UserPromptSubmit", "Stop", "Interrupt"] {
                assert!(s.map(event, &stop).is_empty(), "{driver:?} {event}");
            }
            assert_eq!(
                !s.map("PermissionRequest", &ask).is_empty(),
                heard,
                "{driver:?}"
            );
        }
        let agent = json!({"agent_id": "a1"});
        assert!(terminal()
            .map("Stop", &with(stop, agent.clone()))
            .is_empty());
        assert_eq!(
            terminal().map("PermissionRequest", &with(ask, agent)).len(),
            1
        );
    }
}
