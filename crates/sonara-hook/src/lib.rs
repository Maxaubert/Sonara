//! Sonara L5: the Claude Code hook adapter. `sonara-hook.exe <Event>` gets
//! a Claude Code hook event (its name in argv, its JSON payload on stdin),
//! maps it to protocol v1 `channels` and `agent` messages (`map_event`,
//! pure, the port of the Python plugin's `hooks_entry.handle_event`) and
//! hands them to the protocol client (`sonara_client::deliver`, #255),
//! which finds the running `sonarad` through `runtime.json` and sends them
//! as one batch on one connection, so they apply in order. This crate
//! keeps only the mapping, the hook's `hello` and its log. It never fails
//! the Claude session: every error is swallowed and the exit code is 0.
//!
//! The Claude product's runtime: `hello` (`HELLO`) asks for `agent` and
//! `system` (hotkeys, ducking, the settings page, spoken cues) with
//! `keep_alive`, so the runtime stays up and armed like the Python daemon
//! did. When no runtime answers, the hook **starts** `sonarad.exe` from its
//! own folder (detached, no window; the home comes from the same
//! environment), waits briefly for its `runtime.json` and sends then. The
//! whole start is bounded (`START_BUDGET`): a hook never holds up Claude
//! Code for long, and an event that misses the budget is dropped (the
//! runtime keeps starting for the next one). `SONARA_NO_START` (non-empty)
//! turns the start off, and so does the stop sentinel `<home>/stopped`
//! (`sonara_client::STOPPED`); `SONARA_RUNTIME_ARGS` adds arguments to the
//! runtime's command line (the plugin's `bin/sonara-hook-launch` passes
//! `--standalone`; tests `--engine fake --system fake`).
//!
//! One Claude session is one channel (its `session_id`). Each message is
//! stamped with `t`, the hook process's start time, so text of a turn that
//! arrives after the next prompt is dropped by the runtime (#174). The
//! session's project (`project_label`, #245: the repository `cwd` is in,
//! a worktree's main repository, else `cwd`'s folder) is the channel's
//! label: on `channel_open` (with `keep_label`, so the runtime keeps the
//! first one a session got), and as `label` on every `agent` message that names the
//! session (`stream`, `tool`, `ask`, `answered`, `turn_end`; `LABELLED`),
//! so a session whose first message after a runtime restart is not its
//! prompt is still named when Sonara switches to it (#241).
//!
//! Mapping (Python message names in brackets):
//! - `MessageDisplay` -> `stream` (PROSE).
//! - `PreToolUse` `AskUserQuestion` -> one `ask` `question` per question
//!   (EARCON choice + CHOICE); the Claude TUI's key notes and selection
//!   hints ride on the first one. Of two or more, each carries `set_index`
//!   and `set_size` (#283): the runtime reads only the first and the
//!   question hotkeys move between them. The question's message text, or
//!   with no text its last thinking block (read from the end of the
//!   session's transcript, `transcript`), goes first as one final `stream`
//!   marked `lead_in`, so the answer before the question is read (#283;
//!   #323: `MessageDisplay` mostly never brings it). Claude Code mostly
//!   writes the question to the transcript only after the hook (#360):
//!   then the first `ask` carries `lead_in_pending` and a detached
//!   follow-up (`FOLLOW_ARG`) sends the lead-in when it is on disk.
//!   `ExitPlanMode` -> `ask` `plan` (PLAN).
//!   Any other tool -> `tool` with a short summary (TOOL), marked
//!   `subagent` when a subagent runs it. `hooks.json` runs two hooks for
//!   the event: Claude Code waits for the one of the two decisions, and not
//!   for the one of every tool (`TOOL_NOTICE`).
//! - `PostToolUse` `AskUserQuestion` -> `answered` (CHOICE_ANSWERED).
//! - `Notification` `permission_prompt` -> `ask` `permission` (EARCON
//!   permission + PERMISSION); other notifications send nothing.
//! - `Stop` -> `turn_end` (EARCON turn_done), with Claude Code's
//!   `last_assistant_message` as `reply` (read alone in `read_mode`
//!   `final`) and, from the transcript, the text of the turn's last
//!   message with a tool as `before_reply` (read too when the reply is
//!   short, `transcript::before_reply`). `StopFailure` (an API error ended
//!   the turn) -> `turn_end` alone.
//! - `UserPromptSubmit` -> `channel_open`, `focus`, `turn_start`
//!   (SET_FOREGROUND + FLUSH).
//! - `SessionStart` -> `channel_open`, `focus` (SET_FOREGROUND +
//!   SESSION_START). `SessionEnd` -> `channel_close` (SESSION_END).
//!
//! **Troubleshooting log** (#219): every invocation appends one line to
//! `<home>\logs\hook.log` (`sonara_log`: the folder's 10 MB budget, oldest
//! first out): the event, the outcome (`sent`, `started`, `dropped`,
//! `nothing to send`), the time it took, the messages sent and the raw
//! payload (a string field over `FIELD_MAX` clipped), never a tool's
//! command (`slim_tool_input`, `slim_background`). With `debug_log`
//! off in `config.json` the payload and the messages' text are left out.
//! The log never holds up or fails the hook: the lock is waited for
//! `LOG_WAIT` at most and every error is ignored.
use serde_json::{json, Map, Value};
use sonara_client::{Delivery, Hello, PRODUCT};
/// The log's masking and clipping, shared with the other writer.
pub use sonara_log::{scrub, FIELD_MAX};
use std::path::Path;
use std::time::Duration;

pub mod agy;
pub mod agy_transcript;
pub mod codex;
pub mod codex_transcript;
mod project;
pub mod transcript;
pub use project::{basename, project_label};
pub use transcript::Lead;

/// Which agent host invoked `sonara-hook`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Host {
    Claude,
    Agy,
    Codex,
}

impl Host {
    /// The host `--host` names; any other name is Claude Code.
    fn named(name: &str) -> Host {
        match name.to_ascii_lowercase().as_str() {
            "agy" => Host::Agy,
            "codex" => Host::Codex,
            _ => Host::Claude,
        }
    }
}

/// Parse CLI arguments after argv[0]: optional `--host <claude|agy|codex>` plus `<Event>`.
pub fn parse_args<I, S>(args: I) -> (Host, String)
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut host = Host::Claude;
    let mut event = String::new();
    let mut it = args.into_iter();
    while let Some(arg) = it.next() {
        let s = arg.as_ref();
        if s == "--host" {
            if let Some(val) = it.next() {
                host = Host::named(val.as_ref());
            }
        } else if let Some(val) = s.strip_prefix("--host=") {
            host = Host::named(val);
        } else if event.is_empty() {
            event = s.to_string();
        }
    }
    (host, event)
}

/// The host a hook runs in: `given` (`--host`), else Antigravity when the
/// payload is one of its own. A plugin imported from Claude Code into
/// Antigravity runs the Claude hooks, without `--host`.
pub fn host_of(given: Host, payload: &Value) -> Host {
    if text(payload, "session_id").is_empty() && !text(payload, "conversationId").is_empty() {
        Host::Agy
    } else {
        given
    }
}

/// What the hook writes to stdout: nothing for Claude Code and Codex. Antigravity
/// parses it as strict protojson: `PreToolUse` needs an explicit decision
/// (an empty object is treated as a denial), the other events an empty
/// object. Its own hooks run `PreToolUse` for `ask_question` only; the
/// imported Claude hooks (`host_of`) run it for every tool, and then any
/// other tool gets no answer: Sonara never approves one for the user.
pub fn agy_reply(given: Host, event: &str, payload: &Value) -> Option<&'static str> {
    if host_of(given, payload) != Host::Agy {
        return None;
    }
    if !matches!(event, "PreToolUse" | TOOL_NOTICE) {
        return Some("{}");
    }
    let asks = payload
        .get("toolCall")
        .is_some_and(|c| text(c, "name") == "ask_question");
    (given == Host::Agy || asks).then_some(r#"{"decision":"allow"}"#)
}

/// The event name `hooks.json` gives the `PreToolUse` hook that runs for
/// every tool without Claude Code waiting for it (`async`): as `PreToolUse`,
/// but the decisions are left to the one Claude Code waits for.
pub const TOOL_NOTICE: &str = "ToolNotice";

/// The runtime reads the text before a reply only when the reply has fewer
/// words than this (`sonara-agent` `SHORT_REPLY`; a test pins it).
pub const SHORT_REPLY: usize = 40;

/// How long a hook may spend starting the runtime and waiting for it.
pub const START_BUDGET: Duration = Duration::from_secs(1);

/// The `hello` of the Claude product: `agent` and `system`, kept alive.
pub const HELLO: Hello<'static> = Hello {
    name: "sonara-hook",
    version: env!("CARGO_PKG_VERSION"),
    extensions: PRODUCT,
    keep_alive: true,
};

/// Spoken after a decision at verbosity `everything`: how to answer in the
/// Claude Code TUI.
pub const SELECT_HINT: &str = "Press the option's number to choose, or Escape to cancel.";
/// Spoken once per session after the hint.
pub const SELECT_ONCE: &str = "Selecting is immediate.";
const MULTI_NOTE: &str =
    "Select multiple: press each number, or Space on the highlighted item, then Enter to confirm.";
pub(crate) const MANY_NOTE: &str = "More than nine options; use arrow keys for ten and up.";

/// How a host's question form is answered; an empty note is left out.
pub(crate) struct Hints {
    /// Spoken after the question at verbosity `everything`.
    pub select: &'static str,
    /// Spoken once per session after it.
    pub once: Option<&'static str>,
    /// Read when a question takes more than one answer.
    pub multi: &'static str,
    /// Read when a question has more than nine options.
    pub many: &'static str,
}

/// Claude Code's form.
pub(crate) const CLAUDE_HINTS: Hints = Hints {
    select: SELECT_HINT,
    once: Some(SELECT_ONCE),
    multi: MULTI_NOTE,
    many: MANY_NOTE,
};

/// The hook's stream in the log folder (`hook.log`).
pub const LOG_STREAM: &str = "hook";
/// How long a hook waits for another writer of the log before it skips
/// its line.
pub const LOG_WAIT: Duration = Duration::from_millis(50);

/// A session without an id (never seen from Claude Code) still gets a
/// channel.
pub const DEFAULT_CHANNEL: &str = "default";

pub(crate) fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn msg(kind: &str, channel: &str) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("type".into(), json!(kind));
    m.insert("channel".into(), json!(channel));
    m
}

/// A short, speakable description of a pending tool call.
pub fn tool_summary(tool: &str, input: &Value) -> String {
    match tool {
        "Bash" => {
            let cmd = text(input, "command").trim();
            if cmd.is_empty() {
                "Bash".into()
            } else {
                cmd.chars().take(120).collect()
            }
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let path = match text(input, "file_path") {
                "" => text(input, "notebook_path"),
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

/// The embedding host's tab (`SONARA_HOST_TAB`, or Flare's
/// `FLARE_TAB_ID`), if the hook runs inside one.
pub(crate) fn host_tab(env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    ["SONARA_HOST_TAB", "FLARE_TAB_ID"]
        .iter()
        .filter_map(|k| env(k))
        .find(|v| !v.is_empty())
}

/// The session's label: the project it works in (`project_label`, #245;
/// the walk to `.git` ends at the user's home: `USERPROFILE` on Windows,
/// `HOME` where that is unset or empty, as on macOS).
pub(crate) fn label(payload: &Value, env: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let home = env("USERPROFILE")
        .filter(|h| !h.is_empty())
        .or_else(|| env("HOME").filter(|h| !h.is_empty()));
    project_label(text(payload, "cwd"), home.as_deref())
}

/// The `agent` messages that carry the session's label (#241).
/// `turn_start` comes right after a `channel_open` with it.
pub const LABELLED: &[&str] = &["stream", "tool", "ask", "answered", "turn_end"];

/// Add the session's label to each message in `LABELLED`.
pub(crate) fn with_label(mut msgs: Vec<Value>, label: Option<&str>) -> Vec<Value> {
    if let Some(l) = label {
        for m in &mut msgs {
            if let Value::Object(o) = m {
                if o.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| LABELLED.contains(&t))
                {
                    o.insert("label".into(), json!(l));
                }
            }
        }
    }
    msgs
}

/// `channel_open` with the session's project as its label, kept when the
/// channel already has one (`keep_label`, #245: a session keeps its name).
pub(crate) fn open(
    channel: &str,
    label: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Value {
    let mut m = msg("channel_open", channel);
    if let Some(project) = label {
        m.insert("label".into(), json!(project));
        m.insert("keep_label".into(), json!(true));
    }
    if let Some(tab) = host_tab(env) {
        m.insert("host_tab".into(), json!(tab));
    }
    Value::Object(m)
}

fn with_hints(mut m: Map<String, Value>) -> Map<String, Value> {
    m.insert("hint".into(), json!(SELECT_HINT));
    m.insert("hint_once".into(), json!(SELECT_ONCE));
    m
}

pub(crate) fn questions(channel: &str, input: &Value, hints: &Hints) -> Vec<Value> {
    let qs: Vec<Value> = input
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let multi = |q: &Value| q.get("multiSelect").and_then(Value::as_bool) == Some(true);
    let options = |q: &Value| q.get("options").and_then(Value::as_array).cloned();
    let mut notes = Vec::new();
    if qs.iter().any(multi) {
        notes.push(hints.multi);
    }
    if qs.iter().any(|q| options(q).is_some_and(|o| o.len() > 9)) {
        notes.push(hints.many);
    }
    let mut out: Vec<Map<String, Value>> = qs
        .iter()
        .map(|q| {
            let mut m = msg("ask", channel);
            m.insert("kind".into(), json!("question"));
            let (text_value, opts) = match q {
                Value::Object(_) => (
                    text(q, "question").to_string(),
                    options(q).unwrap_or_default(),
                ),
                Value::String(s) => (s.clone(), Vec::new()),
                other => (other.to_string(), Vec::new()),
            };
            m.insert("text".into(), json!(text_value));
            let opts: Vec<Value> = opts
                .iter()
                .map(|o| match o {
                    Value::Object(_) => {
                        let mut c = Map::new();
                        c.insert("label".into(), json!(text(o, "label")));
                        let d = text(o, "description");
                        if !d.trim().is_empty() {
                            c.insert("description".into(), json!(d));
                        }
                        Value::Object(c)
                    }
                    Value::String(s) => json!({"label": s}),
                    other => json!({"label": other.to_string()}),
                })
                .collect();
            m.insert("options".into(), Value::Array(opts));
            if multi(q) {
                m.insert("multi_select".into(), json!(true));
            }
            m
        })
        .collect();
    if out.is_empty() {
        let mut m = msg("ask", channel);
        m.insert("kind".into(), json!("question"));
        m.insert("text".into(), json!(""));
        out.push(m);
    }
    // The hints ride on the first question, the one read (#283).
    let mut first = out.remove(0);
    first.insert("hint".into(), json!(hints.select));
    if let Some(once) = hints.once {
        first.insert("hint_once".into(), json!(once));
    }
    notes.retain(|n| !n.is_empty());
    if !notes.is_empty() {
        first.insert("notes".into(), json!(notes.join(" ")));
    }
    out.insert(0, first);
    let size = out.len();
    if size >= 2 {
        for (i, m) in out.iter_mut().enumerate() {
            m.insert("set_index".into(), json!(i));
            m.insert("set_size".into(), json!(size));
        }
    }
    out.into_iter().map(Value::Object).collect()
}

/// How the hook finds the lead-in of a question (#283): the transcript's
/// path and the tool use's id give the message's text, or its last
/// thinking block when it has no text, or `Later` when the question is
/// not on disk yet (`transcript::look`, #360).
pub type LeadIn<'a> = &'a dyn Fn(&Path, &str) -> Lead;

/// The argument that runs `sonara-hook.exe` as a question's lead-in
/// follow-up (#360), followed by the job (`follow_job`) as JSON.
pub const FOLLOW_ARG: &str = "--follow-lead-in";

/// How long the follow-up looks for the question in the transcript. The
/// runtime holds the question for less (`LEAD_IN_WAIT`, 2 s): a lead-in
/// later than that is dropped there.
pub const FOLLOW_FOR: Duration = Duration::from_secs(3);

/// How the hook finds the text before the final reply (#355,
/// `transcript::before_reply`).
pub type BeforeReply<'a> = &'a dyn Fn(&Path) -> Option<String>;

/// The lead-in before the questions of `payload`, as one final `stream`
/// marked `lead_in` (#323)
/// (the prose rules apply: held and released by the question; read even in a
/// flushed reply, as it belongs to the question). A subagent's question (`agent_id`) has its tool use in
/// another transcript: no lead-in.
fn question_lead_in(payload: &Value, lead_in: LeadIn) -> Lead {
    if !text(payload, "agent_id").is_empty() {
        return Lead::None;
    }
    let path = text(payload, "transcript_path");
    let id = text(payload, "tool_use_id");
    if path.is_empty() || id.is_empty() {
        return Lead::None;
    }
    lead_in(Path::new(path), id)
}

/// The `stream` that carries a question's lead-in (`lead_in`); an empty
/// `delta` says there is none (#360).
pub(crate) fn lead_in_stream(channel: &str, delta: &str) -> Map<String, Value> {
    let mut m = msg("stream", channel);
    m.insert("delta".into(), json!(delta));
    m.insert("index".into(), json!(0));
    m.insert("final".into(), json!(true));
    m.insert("lead_in".into(), json!(true));
    m
}

/// The follow-up job of a question whose lead-in comes later (#360): the
/// transcript, the tool use and the waiting `ask`'s channel, label and
/// `t`. `None` when no `ask` in `msgs` waits.
pub fn follow_job(payload: &Value, msgs: &[Value]) -> Option<Value> {
    let ask = msgs
        .iter()
        .find(|m| m["type"] == "ask" && m["lead_in_pending"] == true)?;
    Some(json!({
        "transcript_path": text(payload, "transcript_path"),
        "tool_use_id": text(payload, "tool_use_id"),
        "channel": ask["channel"],
        "label": ask.get("label").cloned().unwrap_or(Value::Null),
        "t": ask.get("t").cloned().unwrap_or(Value::Null),
    }))
}

/// The follow-up's message for `job`: the lead-in found, or an empty one
/// that lets the waiting question go at once (#360).
pub fn follow_message(job: &Value, lead: Option<&str>) -> Value {
    let channel = job["channel"].as_str().unwrap_or("");
    let mut m = lead_in_stream(channel, lead.unwrap_or(""));
    m.insert("lead_in_id".into(), job["tool_use_id"].clone());
    for key in ["label", "t"] {
        if let Some(v) = job.get(key).filter(|v| !v.is_null()) {
            m.insert(key.into(), v.clone());
        }
    }
    Value::Object(m)
}

/// Map one hook event to protocol messages (no `t` yet). Pure: the
/// environment is read through `env`. Unknown events map to nothing.
/// The label is looked up only for an event that sends something: the walk
/// to `.git` touches the file system, and most tool events send nothing.
pub fn map_event(event: &str, payload: &Value, env: &dyn Fn(&str) -> Option<String>) -> Vec<Value> {
    map_event_with(event, payload, env, &|_, _| Lead::None)
}

/// `map_event`, with `lead_in` finding the text or thinking to read
/// before a question (#283, #323; `main` passes
/// `transcript::lead_in`, the tests a pure stand-in).
pub fn map_event_with(
    event: &str,
    payload: &Value,
    env: &dyn Fn(&str) -> Option<String>,
    lead_in: LeadIn,
) -> Vec<Value> {
    map_event_full(event, payload, env, lead_in, &|_| None)
}

/// `map_event_with`, with `before_reply` finding the text before the final
/// reply for `Stop` (#355; `main` passes `transcript::before_reply`).
pub fn map_event_full(
    event: &str,
    payload: &Value,
    env: &dyn Fn(&str) -> Option<String>,
    lead_in: LeadIn,
    before_reply: BeforeReply,
) -> Vec<Value> {
    let cell = std::cell::OnceCell::new();
    let lazy = || cell.get_or_init(|| label(payload, env)).clone();
    let msgs = map_unlabelled(event, payload, &lazy, env, lead_in, before_reply);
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
    lead_in: LeadIn,
    before_reply: BeforeReply,
) -> Vec<Value> {
    let channel = match text(payload, "session_id") {
        "" => DEFAULT_CHANNEL,
        s => s,
    };
    // A subagent's event comes with its main agent's session.
    let subagent = !text(payload, "agent_id").is_empty();
    match event {
        TOOL_NOTICE
            if matches!(
                text(payload, "tool_name"),
                "AskUserQuestion" | "ExitPlanMode"
            ) =>
        {
            Vec::new()
        }
        "MessageDisplay" => {
            let mut m = msg("stream", channel);
            m.insert("delta".into(), json!(text(payload, "delta")));
            let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0);
            m.insert("index".into(), json!(index));
            let fin = payload
                .get("final")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            m.insert("final".into(), json!(fin));
            vec![Value::Object(m)]
        }
        "PreToolUse" | TOOL_NOTICE => {
            let tool = text(payload, "tool_name");
            let empty = Value::Object(Map::new());
            let input = payload.get("tool_input").unwrap_or(&empty);
            match tool {
                "AskUserQuestion" => {
                    // In a host tab the channel is opened again with it: a
                    // runtime started mid-turn knows the session only from
                    // this, and the tab's terminal finds the set by its tab
                    // (`question_shown`, #323).
                    let reopen = host_tab(env).map(|_| open(channel, label().as_deref(), env));
                    let mut out: Vec<Value> = reopen.into_iter().collect();
                    let lead = question_lead_in(payload, lead_in);
                    if let Lead::Text(t) = &lead {
                        out.push(Value::Object(lead_in_stream(channel, t)));
                    }
                    let mut asks = questions(channel, input, &CLAUDE_HINTS);
                    let id = text(payload, "tool_use_id");
                    if !id.is_empty() {
                        // The runtime drops the same question again (a
                        // batch delivered twice).
                        for a in &mut asks {
                            if let Value::Object(m) = a {
                                m.insert("tool_use_id".into(), json!(id));
                            }
                        }
                    }
                    if let (Lead::Later, Some(Value::Object(first))) = (&lead, asks.first_mut()) {
                        // Not on disk yet: the follow-up sends it (#360).
                        first.insert("lead_in_pending".into(), json!(true));
                        let id = text(payload, "tool_use_id");
                        first.insert("lead_in_id".into(), json!(id));
                    }
                    out.extend(asks);
                    out
                }
                "ExitPlanMode" => {
                    let mut m = msg("ask", channel);
                    m.insert("kind".into(), json!("plan"));
                    m.insert("text".into(), json!(text(input, "plan")));
                    vec![Value::Object(with_hints(m))]
                }
                _ => {
                    let mut m = msg("tool", channel);
                    m.insert("name".into(), json!(tool));
                    m.insert("summary".into(), json!(tool_summary(tool, input)));
                    if subagent {
                        // The main agent did not go on: its question waits.
                        m.insert("subagent".into(), json!(true));
                    }
                    vec![Value::Object(m)]
                }
            }
        }
        "PostToolUse" if text(payload, "tool_name") == "AskUserQuestion" => {
            vec![Value::Object(msg("answered", channel))]
        }
        "Notification" => {
            let kind = match text(payload, "notification_type") {
                "" => text(payload, "matcher"),
                k => k,
            };
            if kind != "permission_prompt" {
                return Vec::new();
            }
            let action = text(payload, "action").trim();
            let what = if action.is_empty() {
                text(payload, "message").trim()
            } else {
                action
            };
            let mut m = msg("ask", channel);
            m.insert("kind".into(), json!("permission"));
            m.insert("text".into(), json!(what));
            vec![Value::Object(with_hints(m))]
        }
        "Stop" => {
            let mut m = msg("turn_end", channel);
            // The final reply (`read_mode` `final` reads only it).
            let reply = text(payload, "last_assistant_message").trim();
            if !reply.is_empty() {
                m.insert("reply".into(), json!(reply));
                // The text before it, read too when the reply is short: a
                // longer one skips the read of the transcript.
                let path = text(payload, "transcript_path");
                let short = reply.split_whitespace().count() < SHORT_REPLY;
                let before = (short && !path.is_empty() && !subagent)
                    .then(|| before_reply(Path::new(path)))
                    .flatten();
                if let Some(b) = before {
                    m.insert("before_reply".into(), json!(b));
                }
            }
            vec![Value::Object(m)]
        }
        // Runs instead of Stop when an API error ends the turn: what Claude
        // wrote until then is read. No `reply`: `last_assistant_message`
        // holds the error's text here.
        "StopFailure" if !subagent => vec![Value::Object(msg("turn_end", channel))],
        // Claude Code woke the agent, not the user: what is being read
        // goes on, and the user stays in the session they are in.
        "UserPromptSubmit" if background_event(text(payload, "prompt")) => {
            let mut m = msg("turn_start", channel);
            m.insert("woken".into(), json!(true));
            vec![open(channel, label().as_deref(), env), Value::Object(m)]
        }
        "UserPromptSubmit" => vec![
            open(channel, label().as_deref(), env),
            Value::Object(msg("focus", channel)),
            Value::Object(msg("turn_start", channel)),
        ],
        // A compaction also fires SessionStart, on its own in a session
        // running in the background: it opens the channel but never
        // takes the focus from the session the user is in.
        "SessionStart" if text(payload, "source") == "compact" => {
            vec![open(channel, label().as_deref(), env)]
        }
        "SessionStart" => vec![
            open(channel, label().as_deref(), env),
            Value::Object(msg("focus", channel)),
        ],
        "SessionEnd" => vec![Value::Object(msg("channel_close", channel))],
        _ => Vec::new(),
    }
}

/// Whether a prompt is only Claude Code's report that background work
/// ended: `<task-notification>` blocks, with `<system-reminder>` blocks it
/// may add. Any other text is the user's.
fn background_event(prompt: &str) -> bool {
    let mut rest = prompt.trim();
    let mut found = false;
    while !rest.is_empty() {
        let after = |tag: &str| {
            let body = rest.strip_prefix(&format!("<{tag}>"))?;
            body.split_once(&format!("</{tag}>")).map(|(_, r)| r)
        };
        let next = match after("task-notification") {
            Some(r) => {
                found = true;
                r
            }
            None => match after("system-reminder") {
                Some(r) => r,
                None => return false,
            },
        };
        rest = next.trim_start();
    }
    found
}

/// Whether text and payloads go to the log: `debug_log` in the home's
/// `config.json`, true unless set to false.
pub fn debug_log(home: &Path) -> bool {
    std::fs::read(home.join("config.json"))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
        .and_then(|v| v.get("debug_log").and_then(Value::as_bool))
        .unwrap_or(true)
}

/// Tools whose input Sonara reads, so the log keeps it whole.
const READ_TOOLS: &[&str] = &["AskUserQuestion", "ask_question"];

/// Every tool fires `PreToolUse`, so its `tool_input` (or AGY `toolCall.args`)
/// may be a shell command or a whole file: for a tool Sonara does not read,
/// only the input's field names are kept, and nothing of its output.
pub fn slim_tool_input(payload: &mut Value) {
    let tool = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .or_else(|| {
            payload
                .get("toolCall")
                .and_then(|tc| tc.get("name"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    if READ_TOOLS.contains(&tool) || codex::READ_TOOLS.contains(&tool) {
        return;
    }
    if let Some(input) = payload.get_mut("tool_input") {
        if let Value::Object(o) = input {
            *input = json!({ "fields": o.keys().collect::<Vec<_>>() });
        } else if !input.is_null() {
            *input = json!("[omitted]");
        }
    }
    if let Some(args) = payload
        .get_mut("toolCall")
        .and_then(|tc| tc.get_mut("args"))
    {
        if let Value::Object(o) = args {
            *args = json!({ "fields": o.keys().collect::<Vec<_>>() });
        } else if !args.is_null() {
            *args = json!("[omitted]");
        }
    }
    if let Some(out) = payload.get_mut("tool_response") {
        *out = json!("[omitted]");
    }
    // An AGY tool's output and error (`Stop` has an `error` of its own).
    if payload.get("toolCall").is_some() {
        for key in ["result", "error"] {
            if let Some(out) = payload.get_mut(key).filter(|v| !v.is_null() && *v != "") {
                *out = json!("[omitted]");
            }
        }
    }
}

/// `Stop` lists what still runs in the background, with whole shell
/// commands and prompts: every text but these fields is omitted.
fn slim_background(payload: &mut Value) {
    const KEPT: &[&str] = &["id", "type", "status", "schedule"];
    for key in ["background_tasks", "session_crons"] {
        let Some(Value::Array(items)) = payload.get_mut(key) else {
            continue;
        };
        for item in items {
            let Value::Object(o) = item else {
                *item = json!("[omitted]");
                continue;
            };
            for (k, v) in o.iter_mut() {
                let plain = v.is_null() || v.is_boolean() || v.is_number();
                if !plain && !KEPT.contains(&k.as_str()) {
                    *v = json!("[omitted]");
                }
            }
        }
    }
}

/// The log line of one invocation (module docs). `raw` is stdin as read;
/// `outcome` what became of the messages.
pub fn log_line(
    event: &str,
    raw: &[u8],
    msgs: &[Value],
    outcome: &str,
    elapsed: Duration,
    debug: bool,
) -> String {
    let payload: Option<Value> = serde_json::from_slice(raw).ok();
    let mut line = format!(
        "hook {} pid={} {outcome} ms={}",
        if event.is_empty() { "?" } else { event },
        std::process::id(),
        elapsed.as_millis()
    );
    let field = |key: &str| {
        payload
            .as_ref()
            .and_then(|p| p.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    if let Some(sid) = field("session_id").or_else(|| field("conversationId")) {
        line.push_str(&format!(" session={sid}"));
    }
    let tool = field("tool_name").or_else(|| {
        payload
            .as_ref()
            .and_then(|p| p.get("toolCall"))
            .and_then(|tc| tc.get("name"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    });
    if let Some(v) = tool {
        line.push_str(&format!(" tool={}", Value::String(v)));
    }
    if let Some(v) = field("notification_type") {
        line.push_str(&format!(" notification={}", Value::String(v)));
    }
    if debug {
        let mut sent = Value::Array(msgs.to_vec());
        for m in sent.as_array_mut().into_iter().flatten() {
            if let (true, Some(o)) = (m["type"] == "tool", m.as_object_mut()) {
                o.remove("summary"); // it may be a shell command
            }
        }
        scrub(&mut sent);
        line.push_str(&format!(" sent={sent}"));
        match payload {
            Some(mut p) => {
                slim_tool_input(&mut p);
                slim_background(&mut p);
                scrub(&mut p);
                line.push_str(&format!(" payload={p}"));
            }
            None if raw.is_empty() => line.push_str(" payload=none"),
            // Not JSON: nothing tells a command in it from other text.
            None => line.push_str(&format!(" raw_bytes={}", raw.len())),
        }
    } else {
        let types: Vec<&str> = msgs
            .iter()
            .filter_map(|m| m.get("type").and_then(Value::as_str))
            .collect();
        line.push_str(&format!(" sent={}", json!(types)));
    }
    line
}

/// Append `line` to the home's `hook.log`, best effort: a busy log (another
/// writer past `LOG_WAIT`) or any error skips it.
pub fn log(home: &Path, line: &str) {
    let _ = sonara_log::LogDir::new(home.join("logs"))
        .with_wait(LOG_WAIT)
        .log(LOG_STREAM, line);
}

/// What became of the messages, for the log.
pub fn outcome(d: Option<Delivery>) -> &'static str {
    match d {
        None => "nothing to send",
        Some(Delivery::Sent) => "sent",
        Some(Delivery::Started) => "started the runtime, sent",
        Some(Delivery::Dropped) => "dropped (no runtime answered)",
    }
}

/// Stamp every message with the hook's start time.
pub fn stamp(msgs: &mut [Value], t: f64) {
    for m in msgs {
        if let Value::Object(o) = m {
            o.insert("t".into(), json!(t));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_that_sends_nothing_never_looks_for_the_project() {
        // The walk to `.git` reads USERPROFILE first: an ignored event
        // (most PostToolUse and Notification events) must not walk at all.
        let asked = std::cell::Cell::new(false);
        let env = |k: &str| {
            if k == "USERPROFILE" {
                asked.set(true);
            }
            None
        };
        let p = json!({"session_id": "s", "cwd": r"C:\x\proj", "tool_name": "Bash"});
        assert!(map_event("PostToolUse", &p, &env).is_empty());
        let n = json!({"session_id": "s", "cwd": r"C:\x\proj", "notification_type": "idle"});
        assert!(map_event("Notification", &n, &env).is_empty());
        assert!(!asked.get());
        // An event that sends something still gets the label.
        let out = map_event("Stop", &p, &env);
        assert_eq!(out[0]["label"], json!("proj"));
        assert!(asked.get());
    }

    #[test]
    fn the_walk_to_git_stops_at_home_when_only_home_is_set() {
        // macOS has no USERPROFILE: a dotfiles repository in the home must
        // not name a session outside any repository after the user.
        let dir = std::env::temp_dir().join(format!("sonara-hook-home-{}", std::process::id()));
        let home = dir.join("x");
        std::fs::create_dir_all(home.join(".git")).unwrap();
        std::fs::write(home.join(".git").join("HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(home.join("scratch")).unwrap();
        // Forward slashes, as on macOS.
        let slash = |p: &Path| p.to_string_lossy().replace('\\', "/");
        let p = json!({"session_id": "s", "cwd": slash(&home.join("scratch"))});
        let only_home = |k: &str| (k == "HOME").then(|| slash(&home));
        assert_eq!(label(&p, &only_home).as_deref(), Some("scratch"));
        let empty_profile = |k: &str| match k {
            "USERPROFILE" => Some(String::new()),
            "HOME" => Some(slash(&home)),
            _ => None,
        };
        assert_eq!(label(&p, &empty_profile).as_deref(), Some("scratch"));
        // USERPROFILE wins when both are set.
        let other = dir.join("elsewhere");
        let both = |k: &str| match k {
            "USERPROFILE" => Some(slash(&other)),
            "HOME" => Some(slash(&home)),
            _ => None,
        };
        assert_eq!(label(&p, &both).as_deref(), Some("x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn ask_payload(n: usize) -> Value {
        let qs: Vec<Value> = (1..=n)
            .map(|i| json!({"question": format!("Q{i}?"), "options": [{"label": "A"}]}))
            .collect();
        json!({"session_id": "s", "tool_name": "AskUserQuestion",
               "transcript_path": r"C:\t\s.jsonl", "tool_use_id": "toolu_1",
               "tool_input": {"questions": qs}})
    }

    #[test]
    fn the_lead_in_goes_as_one_final_stream_before_the_asks() {
        let asked = std::cell::RefCell::new(Vec::new());
        let lead = |p: &Path, id: &str| {
            asked
                .borrow_mut()
                .push((p.display().to_string(), id.to_string()));
            Lead::Text("The answer before the question.".to_string())
        };
        let out = map_event_with("PreToolUse", &ask_payload(2), &|_| None, &lead);
        assert_eq!(
            asked.borrow().as_slice(),
            [(r"C:\t\s.jsonl".to_string(), "toolu_1".to_string())]
        );
        assert_eq!(out.len(), 3, "{out:?}");
        assert_eq!(
            out[0],
            json!({"type": "stream", "channel": "s", "index": 0, "final": true,
                   "lead_in": true, "delta": "The answer before the question."})
        );
        assert_eq!(out[1]["type"], "ask");
        // No lead-in (nothing found): the asks alone.
        let out = map_event_with("PreToolUse", &ask_payload(2), &|_| None, &|_, _| Lead::None);
        assert!(out.iter().all(|m| m["type"] == "ask"));
        // Not on disk yet: the first ask waits for the follow-up.
        let out = map_event_with("PreToolUse", &ask_payload(2), &|_| None, &|_, _| {
            Lead::Later
        });
        assert!(out.iter().all(|m| m["type"] == "ask"));
        assert_eq!(out[0]["lead_in_pending"], true);
        assert_eq!(out[0]["lead_in_id"], "toolu_1");
        assert!(out[1].get("lead_in_pending").is_none());
        // A subagent's question is not looked up.
        let mut sub = ask_payload(1);
        sub["agent_id"] = json!("agent-1");
        let out = map_event_with("PreToolUse", &sub, &|_| None, &|_, _| panic!("looked up"));
        assert_eq!(out.len(), 1);
        // Other tools never read the transcript.
        let bash = json!({"session_id": "s", "tool_name": "Bash", "transcript_path": "x",
                          "tool_use_id": "t"});
        map_event_with("PreToolUse", &bash, &|_| None, &|_, _| panic!("looked up"));
    }

    #[test]
    fn stop_sends_the_reply_and_the_text_before_it() {
        let p = json!({"session_id": "s", "transcript_path": "t.jsonl",
                       "last_assistant_message": " Done. "});
        let before = |_: &Path| Some("The report.".to_string());
        let out = map_event_full("Stop", &p, &|_| None, &|_, _| Lead::None, &before);
        assert_eq!(out[0]["reply"], "Done.");
        assert_eq!(out[0]["before_reply"], "The report.");
        // No reply: no lookup; a subagent's Stop: no text before it.
        let none = json!({"session_id": "s", "transcript_path": "t.jsonl"});
        let out = map_event_full("Stop", &none, &|_| None, &|_, _| Lead::None, &|_| {
            panic!("looked up")
        });
        assert!(out[0].get("reply").is_none());
        let sub = json!({"session_id": "s", "transcript_path": "t.jsonl", "agent_id": "a",
                         "last_assistant_message": "Done."});
        let out = map_event_full("Stop", &sub, &|_| None, &|_, _| Lead::None, &|_| {
            panic!("looked up")
        });
        assert!(out[0].get("before_reply").is_none());
    }

    #[test]
    fn stop_reads_the_transcript_only_for_a_short_reply() {
        // The runtime reads the text before a reply only when the reply is
        // under its `SHORT_REPLY` words: this pins the hook's copy to it.
        let rules = include_str!("../../sonara-agent/src/rules.rs");
        assert!(rules.contains(&format!("pub const SHORT_REPLY: usize = {SHORT_REPLY};")));
        let stop = |n: usize| {
            let p = json!({"session_id": "s", "transcript_path": "t.jsonl",
                           "last_assistant_message": vec!["word"; n].join(" ")});
            let looked = std::cell::Cell::new(false);
            map_event_full("Stop", &p, &|_| None, &|_, _| Lead::None, &|_| {
                looked.set(true);
                None
            });
            looked.get()
        };
        assert!(stop(SHORT_REPLY - 1));
        assert!(!stop(SHORT_REPLY));
    }

    #[test]
    fn a_tool_notice_leaves_the_decisions_to_pre_tool_use() {
        let p = |tool: &str| {
            json!({"session_id": "s", "tool_name": tool,
                                 "tool_input": {"command": "ls"}})
        };
        let out = map_event("ToolNotice", &p("Bash"), &|_| None);
        assert_eq!(out, map_event("PreToolUse", &p("Bash"), &|_| None));
        assert_eq!(out[0]["type"], "tool");
        for tool in ["AskUserQuestion", "ExitPlanMode"] {
            assert!(map_event("ToolNotice", &p(tool), &|_| None).is_empty());
            assert_eq!(
                map_event("PreToolUse", &p(tool), &|_| None)[0]["type"],
                "ask"
            );
        }
    }

    #[test]
    fn an_antigravity_payload_without_host_is_recognised() {
        let agy = json!({"conversationId": "c", "transcriptPath": "t"});
        assert_eq!(host_of(Host::Claude, &agy), Host::Agy);
        for claude in [
            json!({"session_id": "s"}),
            json!({"session_id": "s", "conversationId": "c"}),
            json!({"conversationId": ""}),
            json!({}),
        ] {
            assert_eq!(host_of(Host::Claude, &claude), Host::Claude, "{claude}");
            assert_eq!(host_of(Host::Agy, &claude), Host::Agy, "{claude}");
        }
    }

    #[test]
    fn antigravity_gets_a_decision_only_for_the_tool_sonara_reads() {
        let p = |tool: &str| json!({"conversationId": "c", "toolCall": {"name": tool}});
        const ALLOW: Option<&str> = Some(r#"{"decision":"allow"}"#);
        let ask = p("ask_question");
        let cmd = p("run_command");
        assert_eq!(agy_reply(Host::Agy, "PreToolUse", &ask), ALLOW);
        assert_eq!(agy_reply(Host::Agy, "PreToolUse", &json!({})), ALLOW);
        assert_eq!(agy_reply(Host::Agy, "Stop", &json!({})), Some("{}"));
        // Imported Claude hooks run for every tool: never approve one for
        // the user.
        assert_eq!(agy_reply(Host::Claude, "PreToolUse", &ask), ALLOW);
        for event in ["PreToolUse", "ToolNotice"] {
            assert_eq!(agy_reply(Host::Claude, event, &cmd), None);
        }
        assert_eq!(
            agy_reply(Host::Claude, "Stop", &json!({"conversationId": "c"})),
            Some("{}")
        );
        // Claude Code reads nothing.
        assert_eq!(
            agy_reply(Host::Claude, "Stop", &json!({"session_id": "s"})),
            None
        );
    }

    #[test]
    fn the_log_keeps_no_output_of_an_antigravity_tool_sonara_does_not_read() {
        let line = |tool: &str| {
            let raw = json!({"conversationId": "c", "toolCall": {"name": tool, "args": {}},
                             "result": "private output", "error": "private error"})
            .to_string();
            log_line(
                "PostToolUse",
                raw.as_bytes(),
                &[],
                "sent",
                Duration::ZERO,
                true,
            )
        };
        let cmd = line("run_command");
        assert!(!cmd.contains("private"), "{cmd}");
        assert!(cmd.contains(r#""result":"[omitted]""#), "{cmd}");
        assert!(line("ask_question").contains("private output"));
        // The error a run stopped with is no tool output.
        let raw = json!({"conversationId": "c", "error": "model overloaded"}).to_string();
        let stop = log_line("Stop", raw.as_bytes(), &[], "sent", Duration::ZERO, true);
        assert!(stop.contains("model overloaded"), "{stop}");
    }

    #[test]
    fn a_question_set_carries_set_index_and_size_and_its_hints_on_the_first() {
        let out = map_event("PreToolUse", &ask_payload(3), &|_| None);
        assert_eq!(out.len(), 3);
        for (i, m) in out.iter().enumerate() {
            assert_eq!(
                (m["set_index"].clone(), m["set_size"].clone()),
                (json!(i), json!(3))
            );
            assert_eq!(m.get("hint").is_some(), i == 0, "{m}");
        }
        let one = map_event("PreToolUse", &ask_payload(1), &|_| None);
        assert!(one[0].get("set_index").is_none() && one[0].get("hint").is_some());
    }

    #[test]
    fn every_question_of_a_set_carries_its_tool_use_id() {
        // The runtime drops the same question again (a batch sent twice).
        let out = map_event("PreToolUse", &ask_payload(3), &|_| None);
        assert!(out.iter().all(|m| m["tool_use_id"] == "toolu_1"), "{out:?}");
        // None in the payload: none sent.
        let mut p = ask_payload(2);
        p["tool_use_id"] = json!("");
        let out = map_event("PreToolUse", &p, &|_| None);
        assert!(
            out.iter().all(|m| m.get("tool_use_id").is_none()),
            "{out:?}"
        );
    }

    #[test]
    fn tool_summaries() {
        let bash = json!({"command": "  git status  "});
        assert_eq!(tool_summary("Bash", &bash), "git status");
        assert_eq!(tool_summary("Bash", &json!({})), "Bash");
        let long = json!({"command": "é".repeat(200)});
        assert_eq!(tool_summary("Bash", &long).chars().count(), 120);
        let w = json!({"file_path": "/Users/me/proj/src/sonara/cli.py"});
        assert_eq!(tool_summary("Write", &w), "cli.py");
        let e = json!({"file_path": r"C:\proj\README.md"});
        assert_eq!(tool_summary("Edit", &e), "README.md");
        let nb = json!({"notebook_path": "/a/b/n.ipynb"});
        assert_eq!(tool_summary("NotebookEdit", &nb), "n.ipynb");
        assert_eq!(tool_summary("Write", &json!({})), "Write");
        assert_eq!(tool_summary("WebFetch", &json!({})), "WebFetch");
    }

    #[test]
    fn the_product_hello_asks_for_agent_and_system_kept_alive() {
        let h = HELLO.message("tok");
        assert_eq!(h["extensions"], json!(["agent", "system"]));
        assert_eq!(h["keep_alive"], true);
        assert_eq!(h["token"], "tok");
    }

    #[test]
    fn stamping_adds_t_to_every_message() {
        let mut msgs = vec![json!({"type": "stream"}), json!({"type": "focus"})];
        stamp(&mut msgs, 12.5);
        assert!(msgs.iter().all(|m| m["t"] == 12.5));
    }

    #[test]
    fn the_log_keeps_no_command_file_or_secret_of_a_tool_sonara_does_not_read() {
        let raw = json!({
            "hook_event_name": "PreToolUse",
            "session_id": "s1",
            "tool_name": "Bash",
            "tool_input": {"command": "curl -H 'Authorization: Bearer abcdefghijklmnop' x"},
            "api_key": "plain-secret",
        })
        .to_string();
        let line = log_line(
            "PreToolUse",
            raw.as_bytes(),
            &[],
            "sent",
            Duration::ZERO,
            true,
        );
        assert!(
            line.contains(r#""tool_input":{"fields":["command"]}"#),
            "{line}"
        );
        assert!(
            !line.contains("abcdefghijklmnop") && !line.contains("plain-secret"),
            "{line}"
        );
        assert!(line.contains(r#""api_key":"[redacted]""#), "{line}");
    }

    #[test]
    fn the_log_keeps_no_command_of_the_tool_message_it_sent() {
        let claude = json!({"session_id": "s1", "tool_name": "Bash",
            "tool_input": {"command": "deploy --to private-host"}});
        let agy = json!({"conversationId": "s1", "toolCall": {"name": "run_command",
            "args": {"CommandLine": "deploy --to private-host"}}});
        for (payload, msgs) in [
            (&claude, map_event("ToolNotice", &claude, &|_| None)),
            (&agy, agy::map_event("PreToolUse", &agy, &|_| None)),
        ] {
            let tool = msgs.iter().find(|m| m["type"] == "tool").expect("a tool");
            assert_eq!(
                tool["summary"], "deploy --to private-host",
                "sent as before"
            );
            let raw = payload.to_string();
            let line = log_line("E", raw.as_bytes(), &msgs, "sent", Duration::ZERO, true);
            assert!(!line.contains("private-host"), "{line}");
            assert!(line.contains(r#""type":"tool""#), "{line}");
        }
    }

    #[test]
    fn the_log_keeps_no_command_of_a_background_task() {
        let raw = json!({
            "session_id": "s1",
            "last_assistant_message": "It runs.",
            "background_tasks": [{"id": "b1", "type": "shell", "status": "running",
                "description": "Deploy to private-host", "command": "deploy --to private-host"}],
            "session_crons": [{"id": "c1", "schedule": "0 9 * * *", "prompt": "check private-host"}],
        })
        .to_string();
        let line = log_line("Stop", raw.as_bytes(), &[], "sent", Duration::ZERO, true);
        assert!(!line.contains("private-host"), "{line}");
        for kept in ["It runs.", "b1", "shell", "running", "0 9 * * *"] {
            assert!(line.contains(kept), "{kept}: {line}");
        }
    }

    #[test]
    fn the_log_keeps_no_command_of_a_payload_that_is_cut_short() {
        let raw = br#"{"tool_name": "Bash", "tool_input": {"command": "deploy --to priv"#;
        let line = log_line("ToolNotice", raw, &[], "sent", Duration::ZERO, true);
        assert!(!line.contains("deploy"), "{line}");
        assert!(line.contains(&format!("raw_bytes={}", raw.len())), "{line}");
    }

    #[test]
    fn the_log_keeps_the_question_sonara_reads_with_secrets_masked() {
        let raw = json!({
            "hook_event_name": "PreToolUse",
            "tool_name": "AskUserQuestion",
            "tool_input": {"questions": [{"question": "Use GITHUB_TOKEN=ghp_1234567890abcdef1234 ?",
                                          "options": [{"label": "Red"}]}]},
        })
        .to_string();
        let line = log_line(
            "PreToolUse",
            raw.as_bytes(),
            &[],
            "sent",
            Duration::ZERO,
            true,
        );
        assert!(
            line.contains("Use GITHUB_TOKEN=[redacted] ?") && line.contains("Red"),
            "{line}"
        );
        assert!(!line.contains("ghp_1234567890"), "{line}");
    }

    #[test]
    fn with_debug_log_off_the_log_has_no_payload_and_no_text() {
        let raw = json!({"tool_name": "AskUserQuestion", "tool_input": {"questions": [{"question": "Secret?"}]}})
            .to_string();
        let msgs = vec![json!({"type": "ask", "text": "Secret?"})];
        let line = log_line(
            "PreToolUse",
            raw.as_bytes(),
            &msgs,
            "sent",
            Duration::ZERO,
            false,
        );
        assert!(
            !line.contains("Secret") && !line.contains("payload"),
            "{line}"
        );
    }

    #[test]
    fn a_question_waiting_for_its_lead_in_gets_a_follow_up_job_and_message() {
        let mut msgs = map_event_with("PreToolUse", &ask_payload(1), &|_| None, &|_, _| {
            Lead::Later
        });
        stamp(&mut msgs, 12.5);
        let job = follow_job(&ask_payload(1), &msgs).expect("a job");
        assert_eq!(
            job,
            json!({"transcript_path": r"C:\t\s.jsonl", "tool_use_id": "toolu_1",
                   "channel": "s", "label": null, "t": 12.5})
        );
        assert_eq!(
            follow_message(&job, Some("Ten files.")),
            json!({"type": "stream", "channel": "s", "index": 0, "final": true,
                   "lead_in": true, "delta": "Ten files.", "t": 12.5,
                   "lead_in_id": "toolu_1"})
        );
        // Nothing found: an empty lead-in lets the question go.
        assert_eq!(follow_message(&job, None)["delta"], "");
        // No waiting ask: no job.
        let msgs = map_event_with("PreToolUse", &ask_payload(1), &|_| None, &|_, _| Lead::None);
        assert!(follow_job(&ask_payload(1), &msgs).is_none());
    }
}
