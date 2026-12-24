//! Antigravity CLI (`agy`) hook payload mapping.
//!
//! Maps AGY's camelCase lifecycle hook events (`SessionStart`, `PreInvocation`,
//! `PreToolUse`, `PostToolUse`, `Stop`) into Sonara's host-agnostic protocol
//! v1 `channels` and `agent` messages.
use crate::agy_transcript::StopText;
use crate::{
    basename, host_tab, label, lead_in_stream, msg, open, questions, text, with_label, Hints, Lead,
    DEFAULT_CHANNEL,
};
use serde_json::{json, Map, Value};
use std::path::Path;

/// The keys of the `ask_question` form.
const FORM: Hints = Hints {
    select: "Use the arrow keys and Enter to choose, or Escape to skip.",
    once: None,
    multi: "You can select more than one.",
    many: "",
};

/// Callback extracting visible reply / before_reply from an AGY transcript at `Stop`.
pub type AgyStop<'a> = &'a dyn Fn(&Path) -> StopText;
/// Callback extracting optional prose lead-in for an AGY `ask_question` call.
pub type AgyLeadIn<'a> = &'a dyn Fn(&Path) -> Lead;

/// A short, speakable description of an AGY tool call.
pub fn tool_summary(tool: &str, args: &Value) -> String {
    match tool {
        "run_command" => {
            let cmd = match text(args, "CommandLine").trim() {
                "" => text(args, "command").trim(),
                c => c,
            };
            if cmd.is_empty() {
                "run_command".into()
            } else {
                cmd.chars().take(120).collect()
            }
        }
        "write_file" | "edit_file" | "read_file" => {
            let path = match text(args, "Path") {
                "" => text(args, "file_path"),
                p => p,
            };
            match basename(path) {
                "" => tool.to_string(),
                b => b.to_string(),
            }
        }
        _ => tool.to_string(),
    }
}

/// Normalize AGY's `ask_question` args (`questions` may be an array or a
/// JSON-encoded array string, and multi-select is `is_multi_select`) into the
/// shape `crate::questions` expects.
fn normalize_ask_args(args: &Value) -> Value {
    let raw_qs: Vec<Value> = match args.get("questions") {
        Some(Value::Array(arr)) => arr.clone(),
        Some(Value::String(s)) => serde_json::from_str::<Vec<Value>>(s).unwrap_or_default(),
        _ => Vec::new(),
    };
    let normalized: Vec<Value> = raw_qs
        .into_iter()
        .map(|q| match q {
            Value::Object(mut o) => {
                if !o.contains_key("multiSelect") {
                    if let Some(ms) = o.get("is_multi_select").and_then(Value::as_bool) {
                        o.insert("multiSelect".into(), json!(ms));
                    }
                }
                Value::Object(o)
            }
            other => other,
        })
        .collect();
    json!({ "questions": normalized })
}

/// Map one AGY hook event to protocol messages (pure, no transcript reads).
pub fn map_event(event: &str, payload: &Value, env: &dyn Fn(&str) -> Option<String>) -> Vec<Value> {
    map_event_full(event, payload, env, &|_| Lead::None, &|_| {
        StopText::default()
    })
}

/// Map one AGY hook event with transcript lookups for `ask_question` lead-in
/// and `Stop` reply extraction.
pub fn map_event_full(
    event: &str,
    payload: &Value,
    env: &dyn Fn(&str) -> Option<String>,
    lead_in: AgyLeadIn,
    stop_text: AgyStop,
) -> Vec<Value> {
    let cell = std::cell::OnceCell::new();
    let lazy = || cell.get_or_init(|| label(payload, env)).clone();
    let msgs = map_unlabelled(event, payload, &lazy, env, lead_in, stop_text);
    if msgs.is_empty() {
        return msgs;
    }
    with_label(msgs, lazy().as_deref())
}

fn map_unlabelled(
    event: &str,
    payload: &Value,
    label: &dyn Fn() -> Option<String>,
    env: &dyn Fn(&str) -> Option<String>,
    lead_in: AgyLeadIn,
    stop_text: AgyStop,
) -> Vec<Value> {
    let channel = match text(payload, "conversationId") {
        "" => match text(payload, "session_id") {
            "" => DEFAULT_CHANNEL,
            s => s,
        },
        s => s,
    };
    let empty = Value::Object(Map::new());
    // A subagent's conversation names the top-level one (CLI 1.5.22 and
    // later). It is no session of the user's: only its question is passed
    // on, in the session the user is in.
    let channel = match text(payload, "rootConversationId") {
        root if !root.is_empty() && root != channel => {
            let tool = payload.get("toolCall").map_or("", |c| text(c, "name"));
            if !matches!(event, "PreToolUse" | "PostToolUse") || tool != "ask_question" {
                return Vec::new();
            }
            root
        }
        _ => channel,
    };
    match event {
        "SessionStart" => vec![
            open(channel, label().as_deref(), env),
            Value::Object(msg("focus", channel)),
        ],
        // PreInvocation fires before every model call in a turn (0, 1, 2...).
        // Only invocation 0 marks a new user turn.
        "PreInvocation" => {
            let invocation_num = payload
                .get("invocationNum")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if invocation_num != 0 {
                return Vec::new();
            }
            vec![
                open(channel, label().as_deref(), env),
                Value::Object(msg("focus", channel)),
                Value::Object(msg("turn_start", channel)),
            ]
        }
        "PreToolUse" => {
            let tool_call = payload.get("toolCall").unwrap_or(&empty);
            let tool = text(tool_call, "name");
            if tool.is_empty() {
                return Vec::new();
            }
            let args = tool_call.get("args").unwrap_or(&empty);
            if tool == "ask_question" {
                let reopen = host_tab(env).map(|_| open(channel, label().as_deref(), env));
                let mut out: Vec<Value> = reopen.into_iter().collect();
                let path = text(payload, "transcriptPath");
                if !path.is_empty() {
                    if let Lead::Text(t) = lead_in(Path::new(path)) {
                        out.push(Value::Object(lead_in_stream(channel, &t)));
                    }
                }
                let normalized = normalize_ask_args(args);
                let mut asks = questions(channel, &normalized, &FORM);
                let id = text(tool_call, "id");
                if !id.is_empty() {
                    for a in &mut asks {
                        if let Value::Object(m) = a {
                            m.insert("tool_use_id".into(), json!(id));
                        }
                    }
                }
                out.extend(asks);
                out
            } else {
                let mut m = msg("tool", channel);
                m.insert("name".into(), json!(tool));
                m.insert("summary".into(), json!(tool_summary(tool, args)));
                vec![Value::Object(m)]
            }
        }
        "PostToolUse" => {
            let tool_call = payload.get("toolCall").unwrap_or(&empty);
            let tool = text(tool_call, "name");
            if tool.is_empty() {
                return Vec::new();
            }
            if tool == "ask_question" {
                vec![Value::Object(msg("answered", channel))]
            } else {
                let args = tool_call.get("args").unwrap_or(&empty);
                let mut m = msg("tool", channel);
                m.insert("name".into(), json!(tool));
                m.insert("summary".into(), json!(tool_summary(tool, args)));
                vec![Value::Object(m)]
            }
        }
        "Stop" => {
            let mut out = Vec::new();
            let mut m = msg("turn_end", channel);
            let reason = text(payload, "terminationReason");
            if reason != "USER_CANCELED" {
                let path = text(payload, "transcriptPath");
                if !path.is_empty() {
                    let st = stop_text(Path::new(path));
                    if let Some(reply) = st.reply {
                        // AGY has no MessageDisplay streaming hook. Emit the
                        // text before the reply and the reply as stream
                        // blocks before turn_end so non-final read modes
                        // (including the default `done` mode) speak them,
                        // while `read_mode: final` drops held stream blocks
                        // and reads `turn_end.reply` once.
                        for text in st.before_reply.iter().chain([&reply]) {
                            let mut s = msg("stream", channel);
                            s.insert("delta".into(), json!(text));
                            s.insert("index".into(), json!(0));
                            s.insert("final".into(), json!(true));
                            out.push(Value::Object(s));
                        }
                        m.insert("reply".into(), json!(reply));
                        if let Some(before) = st.before_reply {
                            m.insert("before_reply".into(), json!(before));
                        }
                    }
                }
            }
            out.push(Value::Object(m));
            out
        }
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn pre_invocation_only_starts_turn_on_invocation_zero() {
        let p0 = json!({
            "conversationId": "conv-1",
            "cwd": "/tmp/demo",
            "invocationNum": 0
        });
        let msgs = map_event("PreInvocation", &p0, &no_env);
        let types: Vec<&str> = msgs.iter().filter_map(|m| m["type"].as_str()).collect();
        assert_eq!(types, vec!["channel_open", "focus", "turn_start"]);
        assert_eq!(msgs[0]["channel"], "conv-1");

        let p1 = json!({
            "conversationId": "conv-1",
            "cwd": "/tmp/demo",
            "invocationNum": 1
        });
        assert!(map_event("PreInvocation", &p1, &no_env).is_empty());
    }

    #[test]
    fn pre_tool_use_maps_ask_question_array_and_stringified_questions() {
        let payload = json!({
            "conversationId": "conv-2",
            "transcriptPath": "/tmp/t.jsonl",
            "toolCall": {
                "id": "call-9",
                "name": "ask_question",
                "args": {
                    "questions": "[{\"question\":\"Pick one?\",\"options\":[\"Alpha\",\"Beta\"],\"is_multi_select\":true}]"
                }
            }
        });
        let msgs = map_event_full(
            "PreToolUse",
            &payload,
            &no_env,
            &|_| Lead::Text("Context before question.".into()),
            &|_| StopText::default(),
        );
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0]["type"], "stream");
        assert_eq!(msgs[0]["lead_in"], true);
        assert_eq!(msgs[0]["delta"], "Context before question.");
        assert_eq!(msgs[1]["type"], "ask");
        assert_eq!(msgs[1]["kind"], "question");
        assert_eq!(msgs[1]["text"], "Pick one?");
        assert_eq!(msgs[1]["multi_select"], true);
        assert_eq!(msgs[1]["tool_use_id"], "call-9");
        assert_eq!(
            msgs[1]["options"],
            json!([{"label": "Alpha"}, {"label": "Beta"}])
        );
    }

    #[test]
    fn pre_tool_use_summarizes_agy_command_and_file_tools() {
        let run_cmd = json!({
            "conversationId": "conv-3",
            "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test -p sonara-hook"}}
        });
        let msgs = map_event("PreToolUse", &run_cmd, &no_env);
        assert_eq!(msgs[0]["type"], "tool");
        assert_eq!(msgs[0]["name"], "run_command");
        assert_eq!(msgs[0]["summary"], "cargo test -p sonara-hook");

        let edit = json!({
            "conversationId": "conv-3",
            "toolCall": {"name": "edit_file", "args": {"Path": "C:\\repo\\src\\main.rs"}}
        });
        let msgs = map_event("PreToolUse", &edit, &no_env);
        assert_eq!(msgs[0]["summary"], "main.rs");
    }

    #[test]
    fn post_tool_use_answers_ask_question_and_summarizes_other_tools() {
        let ask = json!({"conversationId": "c", "toolCall": {"name": "ask_question"}});
        let msgs = map_event("PostToolUse", &ask, &no_env);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["type"], "answered");

        let other = json!({
            "conversationId": "c",
            "toolCall": {"name": "run_command", "args": {"CommandLine": "cargo test"}}
        });
        let msgs = map_event("PostToolUse", &other, &no_env);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["type"], "tool");
        assert_eq!(msgs[0]["name"], "run_command");
        assert_eq!(msgs[0]["summary"], "cargo test");
    }

    #[test]
    fn stop_attaches_reply_and_skips_reply_on_user_cancel() {
        let normal = json!({
            "conversationId": "c",
            "transcriptPath": "/tmp/transcript.jsonl",
            "terminationReason": "NO_TOOL_CALL"
        });
        let msgs = map_event_full("Stop", &normal, &no_env, &|_| Lead::None, &|_| StopText {
            reply: Some("All done.".into()),
            before_reply: Some("Ran the suite.".into()),
        });
        // The text before the reply is a block of its own, read first.
        assert_eq!(msgs.len(), 3);
        for (m, text) in msgs.iter().zip(["Ran the suite.", "All done."]) {
            assert_eq!(m["type"], "stream");
            assert_eq!(m["delta"], text);
            assert_eq!(
                (m["index"].clone(), m["final"].clone()),
                (json!(0), json!(true))
            );
        }
        assert_eq!(msgs[2]["type"], "turn_end");
        assert_eq!(msgs[2]["reply"], "All done.");
        assert_eq!(msgs[2]["before_reply"], "Ran the suite.");

        let canceled = json!({
            "conversationId": "c",
            "transcriptPath": "/tmp/transcript.jsonl",
            "terminationReason": "USER_CANCELED"
        });
        let msgs = map_event_full("Stop", &canceled, &no_env, &|_| Lead::None, &|_| StopText {
            reply: Some("Should not speak".into()),
            before_reply: None,
        });
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["type"], "turn_end");
        assert!(msgs[0].get("reply").is_none());
    }

    #[test]
    fn a_subagent_opens_no_session_and_only_its_question_reaches_the_main_one() {
        let map = |event: &str, root: Option<&str>, tool: &str| {
            let mut p = json!({"conversationId": "sub", "transcriptPath": "t.jsonl",
                               "toolCall": {"name": tool, "args": {"questions": ["Which?"]}}});
            if let Some(root) = root {
                p["rootConversationId"] = json!(root);
            }
            map_event_full(event, &p, &no_env, &|_| Lead::None, &|_| StopText {
                reply: Some("Internal.".into()),
                before_reply: None,
            })
        };
        let quiet = [
            "SessionStart",
            "PreInvocation",
            "Stop",
            "PostToolUse",
            "PreToolUse",
        ];
        for event in quiet {
            assert!(
                map(event, Some("root"), "run_command").is_empty(),
                "{event}"
            );
            // The top-level conversation, or a CLI that does not say.
            for root in [Some("sub"), Some(""), None] {
                let msgs = map(event, root, "run_command");
                assert!(!msgs.is_empty(), "{event}");
                assert!(msgs.iter().all(|m| m["channel"] == "sub"), "{event}");
            }
        }
        let ask = map("PreToolUse", Some("root"), "ask_question");
        assert_eq!(
            (ask[0]["type"].clone(), ask[0]["channel"].clone()),
            (json!("ask"), json!("root"))
        );
        let done = map("PostToolUse", Some("root"), "ask_question");
        assert_eq!(
            (done[0]["type"].clone(), done[0]["channel"].clone()),
            (json!("answered"), json!("root"))
        );
    }
}
