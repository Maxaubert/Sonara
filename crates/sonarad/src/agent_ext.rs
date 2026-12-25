//! The `agent` extension (spec 4.3) on top of `sonara_agent`: `stream`,
//! `turn_start`, `turn_end`, `ask`, `earcon`, `tool`, `answered`, the
//! settings `mute_level`, `verbosity`, `read_mode`, `minqueue`,
//! `background_policy`, `flush_scope`, `question_step` (#320) and
//! `summaries`, the read-only keys `read_mode_before_final` (the mode
//! `final` replaced) and `earcons` (the custom earcons folder and the
//! kinds it overrides), and the `earcons` event stream. It needs
//! `channels`, which enabling it enables too. `protocol` calls in here once a client enabled it; before that its
//! messages are `E_UNSUPPORTED`.
use crate::config::Store;
use crate::protocol::{bad, channel, opt_bool, opt_str, reader_failure, After, Handled};
use crate::wire::{Code, Failure};
use serde_json::{json, Map, Value};
use sonara_agent::settings::{
    BackgroundPolicy, FlushScope, ReadMode, Settings, SummaryCommand, Verbosity,
};
use sonara_agent::summarizer::instruction;
use sonara_agent::{
    Agent, Ask, AskKind, Choice, Earcon, Error, Shown, ShownMove, Step, Style, SummarySettings,
};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

/// The extension's state: empty until a client enables it.
pub type Slot = Arc<OnceLock<Agent>>;

pub const NAME: &str = "agent";

/// Message types of the extension.
pub const TYPES: &[&str] = &[
    "stream",
    "turn_start",
    "turn_end",
    "ask",
    "earcon",
    "tool",
    "answered",
    "question_shown",
];

/// `set`/`get` keys of the extension.
pub const KEYS: &[&str] = &[
    "mute_level",
    "verbosity",
    "read_mode",
    "read_mode_before_final",
    "minqueue",
    "background_policy",
    "flush_scope",
    "summaries",
    "earcons",
    "code_speed",
    "code_pause",
    "code_step",
    "question_step",
];

pub(crate) fn failure(e: Error) -> Failure {
    match e {
        Error::Channels(sonara_channels::Error::UnknownChannel(_)) => {
            Failure::new(Code::NotFound, e.to_string())
        }
        Error::Channels(sonara_channels::Error::EmptyChannel) => {
            Failure::new(Code::BadRequest, e.to_string())
        }
        Error::Channels(sonara_channels::Error::Reader(r)) => reader_failure(r),
        Error::BadValue(_) => Failure::new(Code::BadRequest, e.to_string()),
        Error::NoSummarizer => Failure::new(Code::Unsupported, e.to_string()),
    }
}

fn ok(fields: Map<String, Value>) -> Handled {
    Ok((fields, After::Nothing))
}

/// `t`: the sender's start time in seconds (any number), optional.
fn opt_t(m: &Map<String, Value>) -> Result<Option<f64>, Failure> {
    match m.get("t") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_f64()
            .filter(|f| f.is_finite())
            .map(Some)
            .ok_or_else(|| bad("'t' must be a number")),
        Some(_) => Err(bad("'t' must be a number")),
    }
}

fn stale(applied: bool) -> Handled {
    let mut f = Map::new();
    f.insert("stale".into(), json!(!applied));
    ok(f)
}

pub fn stream(a: &Agent, m: &Map<String, Value>) -> Handled {
    let ch = channel(m)?;
    let delta = match m.get("delta") {
        Some(Value::String(d)) => d.as_str(),
        _ => return Err(bad("'delta' must be a string")),
    };
    let index = match m.get("index") {
        None | Some(Value::Null) => 0,
        Some(v) => v
            .as_u64()
            .and_then(|i| u32::try_from(i).ok())
            .ok_or_else(|| bad("'index' must be a non-negative integer"))?,
    };
    let is_final = opt_bool(m, "final", false)?;
    let turn = opt_str(m, "turn")?;
    // A question's lead-in (protocol 1.13, #323): one final delta.
    let applied = if opt_bool(m, "lead_in", false)? {
        // One that comes after its question (protocol 1.16, #360).
        match opt_str(m, "lead_in_id")? {
            Some(id) => a.late_lead_in(ch, turn, delta, id, opt_t(m)?),
            None => a.lead_in(ch, turn, delta, opt_t(m)?),
        }
    } else {
        a.stream(ch, turn, delta, index, is_final, opt_t(m)?)
    }
    .map_err(failure)?;
    stale(applied)
}

pub fn turn_start(a: &Agent, m: &Map<String, Value>) -> Handled {
    let ch = channel(m)?;
    let (turn, t) = (opt_str(m, "turn")?, opt_t(m)?);
    // Not the user's prompt (protocol 1.18).
    let applied = if opt_bool(m, "woken", false)? {
        a.woken(ch, turn, t)
    } else {
        a.turn_start(ch, turn, t)
    }
    .map_err(failure)?;
    stale(applied)
}

pub fn turn_end(a: &Agent, m: &Map<String, Value>) -> Handled {
    let ch = channel(m)?;
    if let Some(reply) = opt_str(m, "reply")? {
        let before = opt_str(m, "before_reply")?;
        a.reply(ch, opt_str(m, "turn")?, reply, before, opt_t(m)?)
            .map_err(failure)?;
    }
    let applied = a
        .turn_end(ch, opt_str(m, "turn")?, opt_t(m)?)
        .map_err(failure)?;
    stale(applied)
}

/// `options`: strings or `{label, description?}`.
fn options(m: &Map<String, Value>) -> Result<Vec<Choice>, Failure> {
    let err = || bad("'options' must be a list of strings or {label, description} objects");
    match m.get("options") {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(list)) => list
            .iter()
            .map(|o| match o {
                Value::String(s) => Ok(Choice {
                    label: s.clone(),
                    description: None,
                }),
                Value::Object(o) => Ok(Choice {
                    label: opt_str(o, "label")
                        .map_err(|_| err())?
                        .unwrap_or("")
                        .to_string(),
                    description: opt_str(o, "description")
                        .map_err(|_| err())?
                        .map(str::to_string),
                }),
                _ => Err(err()),
            })
            .collect(),
        Some(_) => Err(err()),
    }
}

pub fn ask(a: &Agent, m: &Map<String, Value>) -> Handled {
    let ch = channel(m)?;
    let kind = opt_str(m, "kind")?.ok_or_else(|| bad("missing 'kind'"))?;
    let kind = AskKind::parse(kind).ok_or_else(|| {
        bad(format!(
            "unknown ask kind '{kind}' (question, permission, plan or message)"
        ))
    })?;
    let owned = |f: &str| opt_str(m, f).map(|o| o.map(str::to_string));
    let mut ask = Ask::new(kind, opt_str(m, "text")?.unwrap_or(""));
    ask.options = options(m)?;
    ask.multi = opt_bool(m, "multi_select", false)?;
    ask.notes = owned("notes")?;
    ask.hint = owned("hint")?;
    ask.hint_once = owned("hint_once")?;
    ask.set = set(m)?;
    // Its lead-in comes later (protocol 1.16, #360).
    ask.lead_in_pending = opt_bool(m, "lead_in_pending", false)?;
    ask.lead_in_id = owned("lead_in_id")?;
    // The same question of the same tool use again is dropped (additive,
    // no protocol minor).
    ask.tool_use_id = owned("tool_use_id")?;
    // Not the prompt of a waiting question (protocol 1.17).
    ask.standalone = opt_bool(m, "standalone", false)?;
    ask.t = opt_t(m)?;
    a.ask(ch, &ask).map_err(failure)?;
    ok(Map::new())
}

/// The most questions one set may have (`set_size`).
const SET_MAX: usize = 100;

/// `set_index` and `set_size` (#283): both or neither, the index below the
/// size, the size at most `SET_MAX`.
fn set(m: &Map<String, Value>) -> Result<Option<(usize, usize)>, Failure> {
    let num = |f: &str| match m.get(f) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| bad(format!("'{f}' must be a non-negative integer"))),
    };
    match (num("set_index")?, num("set_size")?) {
        (None, None) => Ok(None),
        // Every question of a set gets a slot at once.
        (_, Some(n)) if n > SET_MAX => Err(bad(format!("'set_size' must be at most {SET_MAX}"))),
        (Some(i), Some(n)) if i < n => Ok(Some((i, n))),
        (Some(_), Some(_)) => Err(bad("'set_index' must be below 'set_size'")),
        _ => Err(bad("'set_index' and 'set_size' go together")),
    }
}

/// The `control` actions of the question navigation (#283).
pub fn question_step(action: &str) -> Option<Step> {
    match action {
        "next_question" => Some(Step::Next),
        "previous_question" => Some(Step::Previous),
        _ => None,
    }
}

/// `control next_question` / `previous_question` (#283): the session whose
/// question set moved, the question it landed on (1-based) and the set's
/// size, `edge` when it was the last one already; `channel` null when no
/// session has a question set to navigate.
pub fn question(a: &Agent, step: Step) -> Handled {
    let mut f = Map::new();
    match a.question(step).map_err(failure)? {
        Some((ch, nav)) => {
            f.insert("channel".into(), json!(ch));
            f.insert("question".into(), json!(nav.index + 1));
            f.insert("of".into(), json!(nav.size));
            f.insert("edge".into(), json!(nav.edge));
        }
        None => {
            f.insert("channel".into(), Value::Null);
        }
    }
    ok(f)
}

/// The support log line of an accepted `ask`: its kind and session (the
/// channel's label, else its id). Never the question's text.
pub fn ask_line(a: &Agent, m: &Map<String, Value>) -> String {
    let id = m.get("channel").and_then(Value::as_str).unwrap_or("");
    let label = a.channels().channel(id).and_then(|c| c.label);
    let kind = m.get("kind").and_then(Value::as_str).unwrap_or("");
    let session = label
        .filter(|l| !l.is_empty())
        .unwrap_or_else(|| id.to_string());
    crate::support_log::ask_line(kind, &session)
}

pub fn earcon(a: &Agent, m: &Map<String, Value>) -> Handled {
    let kind = opt_str(m, "kind")?.ok_or_else(|| bad("missing 'kind'"))?;
    let e = Earcon::parse(kind).ok_or_else(|| bad(format!("unknown earcon '{kind}'")))?;
    a.earcon(e).map_err(failure)?;
    ok(Map::new())
}

pub fn tool(a: &Agent, m: &Map<String, Value>) -> Handled {
    let ch = channel(m)?;
    let name = opt_str(m, "name")?.unwrap_or("");
    let summary = opt_str(m, "summary")?.unwrap_or("");
    let subagent = opt_bool(m, "subagent", false)?;
    let applied = a
        .tool_from(ch, name, summary, subagent, opt_t(m)?)
        .map_err(failure)?;
    stale(applied)
}

/// The sessions without a `host_tab` that ask `shown`: their hook cannot tell
/// the tab (Codex runs the hooks of all its tabs in one server, with that
/// server's environment).
fn untabbed(a: &Agent, shown: Shown) -> Vec<String> {
    let ch = a.channels();
    ch.channel_ids()
        .into_iter()
        .filter(|id| ch.channel(id).is_some_and(|c| c.host_tab.is_none()) && a.asks(id, shown))
        .collect()
}

/// The only one of `sessions`. `None` with two of them: which one is on
/// screen is not known.
fn only(mut sessions: Vec<String>) -> Option<String> {
    sessions.pop().filter(|_| sessions.is_empty())
}

/// `question_shown` (#323, protocol 1.12): the terminal shows `text` (a
/// question of the session's set, as on screen; protocol 1.17: with
/// `set_index` and `set_size` the number tells the question) or, `review:
/// true`, the review of the answers. Reply: `moved` (false: nothing to move to), and
/// when it moved to a question its `question` (1-based) and `of`.
pub fn question_shown(a: &Agent, m: &Map<String, Value>) -> Handled {
    let shown = match (opt_str(m, "text")?, opt_bool(m, "review", false)?, set(m)?) {
        (Some(text), false, Some((index, size))) => Shown::Numbered { index, size, text },
        (Some(t), false, None) => Shown::Text(t),
        (None, true, _) => Shown::Review,
        _ => {
            return Err(bad(
                "question_shown needs 'text' or 'review': true, not both",
            ))
        }
    };
    // The session by its id, or by the terminal tab it runs in (`host_tab`,
    // the tab id its hook reported; Flare knows only its tab): the
    // newest session of that tab with a question set, and only that one (an
    // older session of the tab may still have a set it never closed).
    let chan: Option<String> = match (opt_str(m, "channel")?, opt_str(m, "host_tab")?) {
        (Some(_), _) => Some(channel(m)?.to_string()),
        (None, Some(tab)) if !tab.is_empty() => {
            let ch = a.channels();
            let tabbed: Vec<String> = ch
                .channel_ids()
                .into_iter()
                .rev()
                .filter(|id| ch.channel(id).and_then(|c| c.host_tab).as_deref() == Some(tab))
                .collect();
            let newest = tabbed.iter().find(|id| a.has_question_set(id));
            // An ended session may have left its set open (Antigravity tells
            // no end): a session that asks the text goes first.
            let by = match shown {
                Shown::Numbered { text, .. } if !text.is_empty() => Shown::Text(text),
                _ => shown,
            };
            let own = newest.filter(|id| a.asks(id, by)).cloned();
            let mut others = untabbed(a, by);
            if let Shown::Numbered { .. } = by {
                // Only a number: the one session it fits.
                others.extend(own);
                only(others)
            } else {
                own.or_else(|| only(others))
                    .or_else(|| newest.or(tabbed.first()).cloned())
            }
        }
        _ => return Err(bad("question_shown needs 'channel' or 'host_tab'")),
    };
    let mut f = Map::new();
    let mut moved = None;
    if let Some(ch) = &chan {
        moved = a.question_shown(ch, shown).map_err(failure)?;
        if moved.is_some() {
            f.insert("channel".into(), json!(ch));
        }
    }
    f.insert("moved".into(), json!(moved.is_some()));
    match moved {
        Some(ShownMove::Land(nav)) => {
            f.insert("question".into(), json!(nav.index + 1));
            f.insert("of".into(), json!(nav.size));
        }
        Some(ShownMove::Entry { index, size, .. }) => {
            f.insert("question".into(), json!(index + 1));
            f.insert("of".into(), json!(size));
        }
        Some(ShownMove::Review) => {
            f.insert("review".into(), json!(true));
        }
        None => {}
    }
    ok(f)
}

pub fn answered(a: &Agent, m: &Map<String, Value>) -> Handled {
    a.answered(channel(m)?).map_err(failure)?;
    ok(Map::new())
}

/// `channel_close` once the extension is on: the agent forgets the turn.
pub fn close(a: &Agent, m: &Map<String, Value>) -> Handled {
    a.close(channel(m)?).map_err(failure)?;
    ok(Map::new())
}

const STYLES: [Style; 3] = [Style::Tidy, Style::Natural, Style::Brief];

fn summaries_json(s: &SummarySettings, prompts: &BTreeMap<String, String>) -> Value {
    let defaults: Map<String, Value> = STYLES
        .iter()
        .map(|st| (st.as_str().to_string(), json!(instruction(*st))))
        .collect();
    json!({
        "enabled": s.enabled,
        "command": s.command.as_str(),
        "model": s.model,
        "timeout": s.timeout_s,
        "settle_ms": s.settle_ms,
        "style": s.style.as_str(),
        "prompt": s.prompt,
        "prompts": prompts,
        "default_prompts": defaults,
    })
}

/// Merge the fields given in `v` into `s` (not the prompts: see
/// `merge_prompts`).
fn merge_summaries(mut s: SummarySettings, v: &Value) -> Result<SummarySettings, Failure> {
    let Value::Object(o) = v else {
        return Err(bad("'summaries' is an object"));
    };
    if let Some(e) = o.get("enabled") {
        s.enabled = e
            .as_bool()
            .ok_or_else(|| bad("'summaries.enabled' must be true or false"))?;
    }
    if let Some(c) = opt_str(o, "command")? {
        s.command = SummaryCommand::parse(c)
            .ok_or_else(|| bad("'summaries.command' is \"claude\" or \"codex\""))?;
    }
    if let Some(model) = opt_str(o, "model")? {
        s.model = model.to_string();
    }
    if let Some(t) = o.get("timeout").filter(|t| !t.is_null()) {
        s.timeout_s = t
            .as_u64()
            .ok_or_else(|| bad("'summaries.timeout' must be whole seconds"))?;
    }
    if let Some(t) = o.get("settle_ms").filter(|t| !t.is_null()) {
        s.settle_ms = t
            .as_u64()
            .ok_or_else(|| bad("'summaries.settle_ms' must be whole milliseconds"))?;
    }
    if let Some(st) = opt_str(o, "style")? {
        s.style = Style::parse(st)
            .ok_or_else(|| bad("'summaries.style' is \"tidy\", \"natural\" or \"brief\""))?;
    }
    Ok(s)
}

/// The custom prompts after `v`: `prompts` sets (a string) or resets
/// (`null` or blank) each style given; `prompt` does the same for the
/// style in force after this request.
fn merge_prompts(
    mut prompts: BTreeMap<String, String>,
    v: &Value,
    style: Style,
) -> Result<BTreeMap<String, String>, Failure> {
    let mut apply = |style: &str, text: &Value| -> Result<(), Failure> {
        match text {
            Value::Null => {
                prompts.remove(style);
            }
            Value::String(t) if t.trim().is_empty() => {
                prompts.remove(style);
            }
            Value::String(t) => {
                prompts.insert(style.to_string(), t.clone());
            }
            _ => return Err(bad("a summary prompt is a string or null")),
        }
        Ok(())
    };
    if let Some(p) = v.get("prompts").filter(|p| !p.is_null()) {
        let o = p
            .as_object()
            .ok_or_else(|| bad("'summaries.prompts' is an object of style: prompt"))?;
        for (st, text) in o {
            if Style::parse(st).is_none() {
                return Err(bad(format!(
                    "'summaries.prompts' has an unknown style '{st}'"
                )));
            }
            apply(st, text)?;
        }
    }
    if let Some(text) = v.get("prompt") {
        apply(style.as_str(), text)?;
    }
    Ok(prompts)
}

/// The agent's settings from the persisted ones (applied when a client
/// enables the extension). Stored values were validated when loaded.
pub fn settings_from(store: &Store) -> Settings {
    let mut s = Settings::default();
    if let Some(n) = store.value("mute_level").as_u64() {
        s.mute_level = n as u8;
    }
    if let Some(v) = store.value("verbosity").as_str().and_then(Verbosity::parse) {
        s.verbosity = v;
    }
    if let Some(m) = store.value("read_mode").as_str().and_then(ReadMode::parse) {
        s.read_mode = m;
    }
    if let Some(n) = store.value("minqueue").as_u64() {
        s.minqueue = n as usize;
    }
    if let Some(p) = store
        .value("background_policy")
        .as_str()
        .and_then(BackgroundPolicy::parse)
    {
        s.background = p;
    }
    if let Some(f) = store
        .value("flush_scope")
        .as_str()
        .and_then(FlushScope::parse)
    {
        s.flush_scope = f;
    }
    s.question_step = store.value("question_step").as_str() == Some("on");
    if let Ok(merged) = merge_summaries(s.summaries.clone(), &Value::Object(store.summaries())) {
        s.summaries = merged;
    }
    s.summaries.prompt = store.prompts().get(s.summaries.style.as_str()).cloned();
    s
}

/// Before `read_mode` becomes `final`: keep the mode the user had. None set
/// is none kept (the default applies), and `final` again changes nothing.
fn keep_replaced_read_mode(store: &Store) {
    match store.user("read_mode") {
        Some(old) if old.as_str() == Some(ReadMode::Final.as_str()) => {}
        Some(old) => store.record("read_mode_before_final", &old),
        None => store.forget("read_mode_before_final"),
    }
}

/// `set`/`get` of an extension key (`value` is `None` for `get`). A `set`
/// that succeeds is persisted (`summaries`: only the fields given, and the
/// custom prompts).
pub fn setting(a: &Agent, store: &Store, key: &str, value: Option<&Value>) -> Handled {
    if let Some(v) = value {
        match key {
            "earcons" | "read_mode_before_final" => {
                return Err(bad(format!("'{key}' is read-only")))
            }
            "mute_level" => {
                let n = v
                    .as_u64()
                    .filter(|n| *n <= 2)
                    .ok_or_else(|| bad("'mute_level' is 0, 1 or 2"))?;
                a.set_mute_level(n as u8).map_err(failure)?;
            }
            "verbosity" => {
                let name = v.as_str().unwrap_or("");
                let vb = Verbosity::parse(name).ok_or_else(|| {
                    bad("'verbosity' is \"everything\", \"read_code\" or \"skip_code\"")
                })?;
                a.set_verbosity(vb);
            }
            "read_mode" => {
                let m = v
                    .as_str()
                    .and_then(ReadMode::parse)
                    .ok_or_else(|| bad("'read_mode' is \"immediate\", \"queue\" or \"done\""))?;
                if m == ReadMode::Final {
                    keep_replaced_read_mode(store);
                }
                a.set_read_mode(m);
            }
            "minqueue" => {
                let n = v
                    .as_u64()
                    .ok_or_else(|| bad("'minqueue' must be a non-negative integer"))?;
                a.set_minqueue(n as usize).map_err(failure)?;
            }
            "background_policy" => {
                let p = v
                    .as_str()
                    .and_then(BackgroundPolicy::parse)
                    .ok_or_else(|| bad("'background_policy' is \"all\" or \"earcon_only\""))?;
                a.set_background_policy(p).map_err(failure)?;
            }
            "flush_scope" => {
                let f = v
                    .as_str()
                    .and_then(FlushScope::parse)
                    .ok_or_else(|| bad("'flush_scope' is \"session\" or \"all\""))?;
                a.set_flush_scope(f);
            }
            "question_step" => {
                let v = crate::config::validate(key, v).map_err(bad)?;
                a.set_question_step(v.as_str() == Some("on"));
            }
            "code_speed" | "code_pause" | "code_step" => {
                // #295: kept by the reader, which reads the code.
                let v = crate::config::validate(key, v).map_err(bad)?;
                let reader = a.channels().reader();
                let mut c = reader.code_reading().map_err(reader_failure)?;
                match key {
                    "code_speed" => c.speed = v.as_u64().unwrap_or(80) as u8,
                    "code_pause" => c.pause_ms = v.as_u64().unwrap_or(500) as u32,
                    _ => c.step = v.as_str() == Some("on"),
                }
                reader.set_code_reading(c).map_err(reader_failure)?;
            }
            _ => {
                let mut merged = merge_summaries(a.settings().summaries, v)?;
                let prompts = merge_prompts(store.prompts(), v, merged.style)?;
                merged.prompt = prompts.get(merged.style.as_str()).cloned();
                a.set_summaries(merged).map_err(failure)?;
                // Persist the fields given (valid now) and the prompts.
                let mut fields: Map<String, Value> = v
                    .as_object()
                    .map(|o| {
                        o.iter()
                            .filter(|(k, val)| !val.is_null() && *k != "prompt" && *k != "prompts")
                            .map(|(k, val)| (k.clone(), val.clone()))
                            .collect()
                    })
                    .unwrap_or_default();
                if v.get("prompt").is_some() || v.get("prompts").is_some() {
                    fields.insert("prompts".into(), json!(prompts));
                }
                store.record_summaries(&fields);
            }
        }
    }
    let s = a.settings();
    let code = || a.channels().reader().code_reading().map_err(reader_failure);
    let value = match key {
        "code_speed" => json!(code()?.speed),
        "code_pause" => json!(code()?.pause_ms),
        "code_step" => json!(if code()?.step { "on" } else { "off" }),
        "mute_level" => json!(s.mute_level),
        "verbosity" => json!(s.verbosity.as_str()),
        "read_mode" => json!(s.read_mode.as_str()),
        "read_mode_before_final" => store.value(key),
        "minqueue" => json!(s.minqueue),
        "background_policy" => json!(s.background.as_str()),
        "flush_scope" => json!(s.flush_scope.as_str()),
        "question_step" => json!(if s.question_step { "on" } else { "off" }),
        "earcons" => earcons_json(a.earcons()),
        _ => summaries_json(&s.summaries, &store.prompts()),
    };
    let mut f = Map::new();
    f.insert("key".into(), json!(key));
    f.insert("value".into(), value);
    ok(f)
}

/// `get earcons`: the folder whose `<kind>.wav` files replace the bundled
/// clips (`null`: none), every kind, and the kinds a usable file replaces
/// now.
pub fn earcons_json(lib: &sonara_agent::Library) -> Value {
    json!({
        "folder": lib.dir().map(|d| d.display().to_string()),
        "kinds": Earcon::ALL.iter().map(Earcon::as_str).collect::<Vec<_>>(),
        "custom": lib.custom().iter().map(Earcon::as_str).collect::<Vec<_>>(),
    })
}

/// The `earcon` event.
pub fn earcon_event(e: Earcon) -> Value {
    json!({"event": "earcon", "kind": e.as_str()})
}

#[cfg(test)]
mod tests {
    use crate::lifetime::Lifetime;
    use crate::protocol::{Server, Session};
    use serde_json::{json, Value};
    use sonara_audio::TestOutput;
    use sonara_engine::fake::FakeEngine;
    use sonara_reader::{Config, ReaderHandle, Registry};
    use std::sync::Arc;
    use std::time::Duration;

    fn server() -> Server {
        let registry = Registry::default();
        registry.register(Arc::new(FakeEngine::new())).unwrap();
        let (out, rx) = TestOutput::new();
        let reader =
            ReaderHandle::new(Config::new(registry).with_output(Box::new(out), rx)).unwrap();
        Server::new(
            reader,
            "secret".into(),
            Lifetime::new(Duration::from_secs(30), false),
        )
    }

    fn call(s: &Server, session: &mut Session, req: Value) -> Value {
        s.handle(session, &req).reply
    }

    fn code(r: &Value) -> &str {
        r["error"]["code"].as_str().unwrap_or("")
    }

    fn enabled() -> (Server, Session) {
        let s = server();
        let mut a = Session::tcp();
        let r = call(
            &s,
            &mut a,
            json!({"type": "hello", "token": "secret", "extensions": ["agent"]}),
        );
        assert_eq!(r["extensions"], json!(["channels", "agent"]), "{r}");
        (s, a)
    }

    #[test]
    fn the_extension_is_unsupported_until_enabled_and_brings_channels() {
        let s = server();
        let mut a = Session::tcp();
        call(&s, &mut a, json!({"type": "hello", "token": "secret"}));
        for req in [
            json!({"type": "stream", "channel": "a", "delta": "x"}),
            json!({"type": "tool", "channel": "a", "name": "Bash"}),
            json!({"type": "get", "key": "mute_level"}),
            json!({"type": "subscribe", "events": ["earcons"]}),
        ] {
            assert_eq!(
                code(&call(&s, &mut a, req.clone())),
                "E_UNSUPPORTED",
                "{req}"
            );
        }
        let mut b = Session::tcp();
        call(
            &s,
            &mut b,
            json!({"type": "hello", "token": "secret", "require": ["agent"]}),
        );
        assert!(s.channels().is_some() && s.agent().is_some());
        let r = call(
            &s,
            &mut a,
            json!({"type": "stream", "channel": "a", "delta": "Hi.", "final": true}),
        );
        assert_eq!(r["stale"], false, "{r}");
    }

    #[test]
    fn agent_messages_check_their_fields() {
        let (s, mut a) = enabled();
        let cases = [
            json!({"type": "stream", "channel": "a"}),
            json!({"type": "stream", "channel": "", "delta": "x"}),
            json!({"type": "question_shown", "channel": "", "text": "x"}),
            json!({"type": "question_shown", "channel": "", "host_tab": "t1", "text": "x"}),
            json!({"type": "stream", "channel": "a", "delta": "x", "index": -1}),
            json!({"type": "stream", "channel": "a", "delta": "x", "t": "soon"}),
            json!({"type": "stream", "channel": "a", "delta": "x", "final": 1}),
            json!({"type": "stream", "channel": "a", "delta": "x", "label": 5}),
            json!({"type": "tool", "channel": "a", "name": "Bash", "label": true}),
            json!({"type": "tool", "channel": "a", "name": "Bash", "subagent": 1}),
            json!({"type": "tool", "channel": "a", "name": "Bash", "t": "soon"}),
            json!({"type": "turn_start"}),
            json!({"type": "ask", "channel": "a"}),
            json!({"type": "ask", "channel": "a", "kind": "quiz"}),
            json!({"type": "ask", "channel": "a", "kind": "question", "options": [1]}),
            json!({"type": "earcon", "kind": "ready"}),
            json!({"type": "earcon"}),
            json!({"type": "answered"}),
            json!({"type": "set", "key": "mute_level", "value": 3}),
            json!({"type": "set", "key": "verbosity", "value": "loud"}),
            json!({"type": "set", "key": "minqueue", "value": 11}),
            json!({"type": "set", "key": "read_mode", "value": "later"}),
            json!({"type": "set", "key": "read_mode", "value": 2}),
            json!({"type": "set", "key": "flush_scope", "value": "everything"}),
            json!({"type": "set", "key": "flush_scope", "value": true}),
            json!({"type": "set", "key": "background_policy", "value": "silent"}),
            json!({"type": "set", "key": "summaries", "value": {"timeout": 5}}),
            json!({"type": "set", "key": "summaries", "value": {"style": "long"}}),
            json!({"type": "set", "key": "summaries", "value": 1}),
        ];
        for req in cases {
            assert_eq!(
                code(&call(&s, &mut a, req.clone())),
                "E_BAD_REQUEST",
                "{req}"
            );
        }
    }

    #[test]
    fn a_huge_question_set_is_refused_and_the_runtime_still_answers() {
        let (s, mut a) = enabled();
        let ask = |size: u64| {
            json!({"type": "ask", "channel": "a", "kind": "question", "text": "Which?",
                   "set_index": 0, "set_size": size})
        };
        for size in [101, 1 << 40, u64::MAX] {
            let r = call(&s, &mut a, ask(size));
            assert_eq!(code(&r), "E_BAD_REQUEST", "{size}: {r}");
        }
        let r = call(&s, &mut a, ask(100));
        assert_eq!(r["ok"], true, "{r}");
    }

    #[test]
    fn late_text_is_reported_stale() {
        let (s, mut a) = enabled();
        let r = call(
            &s,
            &mut a,
            json!({"type": "turn_start", "channel": "a", "t": 10.5}),
        );
        assert_eq!(r["stale"], false);
        let r = call(
            &s,
            &mut a,
            json!({"type": "stream", "channel": "a", "delta": "Old.", "t": 9}),
        );
        assert_eq!(r["stale"], true);
        let r = call(
            &s,
            &mut a,
            json!({"type": "turn_end", "channel": "a", "t": 9.9}),
        );
        assert_eq!(r["stale"], true);
        for (t, stale) in [(json!(9.9), true), (json!(11), false), (Value::Null, false)] {
            let r = call(
                &s,
                &mut a,
                json!({"type": "tool", "channel": "a", "name": "Bash", "t": t}),
            );
            assert_eq!(r["stale"], stale, "{t}");
        }
    }

    #[test]
    fn the_code_reading_settings_round_trip_and_are_checked() {
        // #295: code speed (percent), the pause after a line (ms), step mode.
        let (s, mut a) = enabled();
        for (key, default) in [
            ("code_speed", json!(80)),
            ("code_pause", json!(500)),
            ("code_step", json!("off")),
        ] {
            let r = call(&s, &mut a, json!({"type": "get", "key": key}));
            assert_eq!(r["value"], default, "{key}: {r}");
        }
        for (key, value) in [
            ("code_speed", json!(60)),
            ("code_pause", json!(1200)),
            ("code_step", json!("on")),
        ] {
            let r = call(
                &s,
                &mut a,
                json!({"type": "set", "key": key, "value": value}),
            );
            assert_eq!(r["value"], value, "{key}: {r}");
        }
        let reader = s.reader();
        let c = reader.code_reading().unwrap();
        assert_eq!((c.speed, c.pause_ms, c.step), (60, 1200, true));
        for (key, value) in [
            ("code_speed", json!(49)),
            ("code_speed", json!(101)),
            ("code_pause", json!(2001)),
            ("code_step", json!("maybe")),
        ] {
            let r = call(
                &s,
                &mut a,
                json!({"type": "set", "key": key, "value": value}),
            );
            assert_eq!(code(&r), "E_BAD_REQUEST", "{key} {value}: {r}");
        }
    }

    #[test]
    fn settings_round_trip() {
        let (s, mut a) = enabled();
        let r = call(&s, &mut a, json!({"type": "get", "key": "summaries"}));
        let mut v = r["value"].clone();
        let defaults = v
            .as_object_mut()
            .unwrap()
            .remove("default_prompts")
            .unwrap();
        assert_eq!(
            v,
            json!({"enabled": false, "command": "claude", "model": "haiku", "timeout": 60,
                   "settle_ms": 600, "style": "natural", "prompt": null, "prompts": {}})
        );
        for st in ["tidy", "natural", "brief"] {
            assert!(!defaults[st].as_str().unwrap().is_empty(), "{st}");
        }
        let r = call(
            &s,
            &mut a,
            json!({"type": "set", "key": "summaries",
                   "value": {"style": "brief", "timeout": 30, "prompt": "Short."}}),
        );
        assert_eq!(r["value"]["style"], "brief");
        assert_eq!(r["value"]["timeout"], 30);
        assert_eq!(r["value"]["model"], "haiku", "merged, not replaced");
        assert_eq!(r["value"]["prompt"], "Short.");
        assert_eq!(r["value"]["prompts"], json!({"brief": "Short."}));
        // Each style keeps its own prompt; the one in force follows the style.
        let r = call(
            &s,
            &mut a,
            json!({"type": "set", "key": "summaries",
                   "value": {"style": "tidy", "prompts": {"tidy": "All of it."}}}),
        );
        assert_eq!(r["value"]["prompt"], "All of it.");
        assert_eq!(
            r["value"]["prompts"],
            json!({"brief": "Short.", "tidy": "All of it."})
        );
        let r = call(
            &s,
            &mut a,
            json!({"type": "set", "key": "summaries", "value": {"style": "natural"}}),
        );
        assert_eq!(
            r["value"]["prompt"],
            Value::Null,
            "natural has no custom prompt"
        );
        let r = call(
            &s,
            &mut a,
            json!({"type": "set", "key": "summaries",
                   "value": {"prompts": {"brief": null, "tidy": "  "}}}),
        );
        assert_eq!(r["value"]["prompts"], json!({}), "null or blank resets");
        let r = call(
            &s,
            &mut a,
            json!({"type": "set", "key": "summaries", "value": {"prompts": {"poem": "x"}}}),
        );
        assert_eq!(code(&r), "E_BAD_REQUEST");
        for (key, value) in [
            ("mute_level", json!(2)),
            ("verbosity", json!("skip_code")),
            ("verbosity", json!("everything")),
            ("minqueue", json!(3)),
            ("read_mode", json!("immediate")),
            ("read_mode", json!("queue")),
            ("read_mode", json!("done")),
            ("flush_scope", json!("all")),
            ("flush_scope", json!("session")),
            ("background_policy", json!("all")),
            ("background_policy", json!("earcon_only")),
        ] {
            let r = call(
                &s,
                &mut a,
                json!({"type": "set", "key": key, "value": value}),
            );
            assert_eq!(r["value"], value, "{key}");
            let r = call(&s, &mut a, json!({"type": "get", "key": key}));
            assert_eq!(r["value"], value, "{key}");
        }
    }

    #[test]
    fn old_verbosity_names_are_aliases_that_answer_the_new_name() {
        // #214: older clients still send the three-level names.
        let (s, mut a) = enabled();
        for (old, now) in [
            ("medium", "skip_code"),
            ("quiet", "skip_code"),
            ("all", "everything"),
        ] {
            let r = call(
                &s,
                &mut a,
                json!({"type": "set", "key": "verbosity", "value": old}),
            );
            assert_eq!(r["value"], now, "{old}");
        }
    }

    #[test]
    fn ask_tool_answered_earcon_and_close() {
        let (s, mut a) = enabled();
        for req in [
            json!({"type": "ask", "channel": "a", "kind": "question", "text": "Pick?",
                   "options": ["A", {"label": "B", "description": "second"}],
                   "multi_select": true, "notes": "n", "hint": "h", "hint_once": "o"}),
            json!({"type": "ask", "channel": "a", "kind": "permission", "text": "Run ls"}),
            json!({"type": "tool", "channel": "a", "name": "Bash", "summary": "ls"}),
            json!({"type": "answered", "channel": "a"}),
            json!({"type": "earcon", "kind": "nav_edge"}),
            json!({"type": "channel_close", "channel": "a"}),
        ] {
            let r = call(&s, &mut a, req.clone());
            assert_eq!(r["ok"], true, "{req} -> {r}");
        }
        let r = call(&s, &mut a, json!({"type": "channel_close", "channel": "a"}));
        assert_eq!(code(&r), "E_NOT_FOUND");
    }

    #[test]
    fn an_ask_takes_an_optional_string_tool_use_id() {
        let (s, mut a) = enabled();
        let ask = |id: Value| {
            json!({"type": "ask", "channel": "a", "kind": "question", "text": "Go?",
                   "tool_use_id": id})
        };
        let r = call(&s, &mut a, ask(json!("toolu_1")));
        assert_eq!(r["ok"], true, "{r}");
        // The same question again is accepted (and dropped by the rules).
        let r = call(&s, &mut a, ask(json!("toolu_1")));
        assert_eq!(r["ok"], true, "{r}");
        let r = call(&s, &mut a, ask(json!(7)));
        assert_eq!(code(&r), "E_BAD_REQUEST", "{r}");
    }

    #[test]
    fn a_message_label_names_a_channel_that_has_none() {
        // #241: after a restart a session's first message is often not its
        // prompt, so every agent message carries the session's label.
        let (s, mut a) = enabled();
        let label = |s: &Server, id: &str| s.channels().unwrap().channel(id).and_then(|c| c.label);
        let r = call(
            &s,
            &mut a,
            json!({"type": "stream", "channel": "s1", "delta": "Hi.", "label": "repo-one"}),
        );
        assert_eq!(r["ok"], true, "{r}");
        assert_eq!(
            label(&s, "s1").as_deref(),
            Some("repo-one"),
            "opened with it"
        );
        assert_eq!(s.store().client_label("s1").as_deref(), Some("repo-one"));
        // A label it already has is never replaced by a message's.
        call(
            &s,
            &mut a,
            json!({"type": "tool", "channel": "s1", "name": "Bash", "label": "other"}),
        );
        assert_eq!(label(&s, "s1").as_deref(), Some("repo-one"));
        // A channel opened without one gets it from the next message.
        call(
            &s,
            &mut a,
            json!({"type": "channel_open", "channel": "s2", "host_tab": "t2"}),
        );
        assert_eq!(label(&s, "s2"), None);
        for req in [
            json!({"type": "turn_end", "channel": "s2", "label": "repo-two"}),
            json!({"type": "ask", "channel": "s3", "kind": "question", "text": "Pick?",
                   "label": "repo-three"}),
            json!({"type": "turn_start", "channel": "s4", "label": "repo-four"}),
            json!({"type": "answered", "channel": "s5", "label": "repo-five"}),
        ] {
            let r = call(&s, &mut a, req.clone());
            assert_eq!(r["ok"], true, "{req} -> {r}");
        }
        assert_eq!(label(&s, "s2").as_deref(), Some("repo-two"));
        let c = s.channels().unwrap().channel("s2").unwrap();
        assert_eq!(c.host_tab.as_deref(), Some("t2"), "the host tab stays");
        assert_eq!(label(&s, "s3").as_deref(), Some("repo-three"));
        assert_eq!(label(&s, "s4").as_deref(), Some("repo-four"));
        assert_eq!(label(&s, "s5").as_deref(), Some("repo-five"));
        // The user's label for the channel (channel_prefs) wins.
        s.store().set_prefs(
            "s6",
            crate::config::PrefsUpdate {
                label: Some(Some("Mine".into())),
                ..Default::default()
            },
        );
        call(
            &s,
            &mut a,
            json!({"type": "stream", "channel": "s6", "delta": "Hi.", "label": "repo-six"}),
        );
        assert_eq!(label(&s, "s6").as_deref(), Some("Mine"));
    }

    #[test]
    fn host_tab_stops_at_the_newest_session_of_the_tab_with_a_question_set() {
        // #323: an older session of the same tab (one that died without
        // SessionEnd) still has a set; the newest one with a set answers.
        let (s, mut a) = enabled();
        for (ch, q) in [("old", "Old"), ("new", "New")] {
            call(
                &s,
                &mut a,
                json!({"type": "channel_open", "channel": ch, "host_tab": "p-1"}),
            );
            for i in 0..2 {
                let r = call(
                    &s,
                    &mut a,
                    json!({"type": "ask", "channel": ch, "kind": "question",
                           "text": format!("{q} question {}?", i + 1),
                           "set_index": i, "set_size": 2}),
                );
                assert_eq!(r["ok"], true, "{r}");
            }
        }
        // The newest session of the tab, without a set, is passed over.
        call(
            &s,
            &mut a,
            json!({"type": "channel_open", "channel": "newest", "host_tab": "p-1"}),
        );
        let shown = |a: &mut Session, extra: Value| {
            let mut m = json!({"type": "question_shown", "host_tab": "p-1"});
            m.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            call(&s, a, m)
        };
        let r = shown(&mut a, json!({"review": true}));
        assert_eq!(
            (r["moved"].clone(), r["channel"].clone()),
            (json!(true), json!("new")),
            "{r}"
        );
        let r = shown(&mut a, json!({"review": true}));
        assert_eq!(r["moved"], false, "reviewed already, not the old set: {r}");
        let r = shown(&mut a, json!({"text": "Old question 2?"}));
        assert_eq!(r["moved"], false, "only the old set has it: {r}");
        let r = shown(&mut a, json!({"text": "New question 2?"}));
        assert_eq!(
            (r["moved"].clone(), r["question"].clone()),
            (json!(true), json!(2)),
            "{r}"
        );
    }
}
