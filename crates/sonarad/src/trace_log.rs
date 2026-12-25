//! The troubleshooting lines of `logs\sonarad.log` (#219), next to the
//! activity lines of `support_log`, so "why was X (not) read" can be
//! answered from the log alone:
//!
//! - `in {json}`: every protocol message received, before it is handled
//!   (but the read-only `get`, `voices` and `engine_list`, and the
//!   settings page's `hello` polls), compact: the token is never written, `options` become
//!   their labels, a string over `FIELD_MAX` is clipped and the line at `IN_MAX`; `in failed
//!   type=<t> E_...: <message>` when it was refused (the message masked, and
//!   only with `debug_log` on: it may repeat a value of the request).
//! - `agent <source> channel=<id> ...`: what the agent did with it
//!   (`sonara_agent::Trace`): `speak kind=<k> entry=<n>` with the text
//!   added to the channel (and `waits=` when a muted session or the
//!   background policy holds it), `store kind=<k> entry=<n> muted=<level>`
//!   for text kept as the session's latest message while muted (#243: read
//!   by a switch to it or Up, never on its own), a note when the rules spoke nothing and
//!   why, `dropped: late text ...`, `earcon <name>` (`agent announce
//!   channel=<id> earcon session_change` for a switch's chime, #238),
//!   `earcon <name> dropped: <why>` (a burst, #238), `wipe reason=<r>`.
//! - `drop channel=<id> entry=<n> kind=<k> reason=<r>`: text dropped
//!   before it was heard (`sonara_channels::Dropped`), `item=<id>` when it
//!   was cut while being read.
//! - `cue text=...`: a spoken control cue ("Paused.").
//! - `read text item=<id> ...` (in `support_log`): what went to the voice.
//!
//! **Privacy.** With the setting `debug_log` off (`set_debug(false)`) no
//! text, payload or option label is written: the lines keep their fixed
//! fields only. It is on by default for now (the user's choice, #219).
//! The text of a tool announcement is never written (`entry_text`).
use serde_json::{json, Map, Value};
use sonara_agent::{Trace, Traced};
use sonara_channels::Dropped;
use sonara_engine::external::profile::KeyRef;
/// The log's masking and clipping, shared with the other writer.
pub use sonara_log::{mask, scrub, FIELD_MAX};
use sonara_system::log::value;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

/// Entries whose origin is remembered (`Origins`).
const ORIGINS: usize = 1024;

/// The setting (`config.json`, protocol `set`/`get`).
pub const DEBUG_KEY: &str = "debug_log";

static DEBUG: AtomicBool = AtomicBool::new(true);

/// Write text and payloads (the `debug_log` setting).
pub fn set_debug(on: bool) {
    DEBUG.store(on, Ordering::SeqCst);
}

pub fn debug() -> bool {
    DEBUG.load(Ordering::SeqCst)
}

/// ` text="..."` (JSON-escaped), or nothing when `debug` is off.
pub fn text_field(text: &str, debug: bool) -> String {
    if !debug {
        return String::new();
    }
    // The reader's private markers (code lines, spoken form) never reach
    // the log, nor do credential-looking words.
    let text: String = text
        .chars()
        .filter(|c| !('\u{E000}'..='\u{E002}').contains(c))
        .collect();
    format!(" text={}", Value::String(mask(&text).into_owned()))
}

/// `text_field` of a channel entry's text. A `tool` announcement may be a
/// shell command, which is never kept, also when it is read aloud
/// (PRIVACY.md).
pub fn entry_text(kind: &str, text: &str, debug: bool) -> String {
    text_field(text, debug && kind != "tool")
}

/// What produced a channel entry: its kind (`prose`, `question`, ...)
/// and the message (`stream`, `ask permission`, ...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    pub kind: String,
    pub source: String,
}

/// The origin of recent channel entries, by entry id: the agent records
/// what it adds, the reading log looks it up when the entry is read.
#[derive(Debug, Clone, Default)]
pub struct Origins(Arc<Mutex<VecDeque<(u64, Origin)>>>);

impl Origins {
    pub fn record(&self, entry: u64, kind: &str, source: &str) {
        let mut q = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if q.len() >= ORIGINS {
            q.pop_front();
        }
        q.push_back((
            entry,
            Origin {
                kind: kind.to_string(),
                source: source.to_string(),
            },
        ));
    }

    pub fn get(&self, entry: u64) -> Option<Origin> {
        let q = self.0.lock().unwrap_or_else(|p| p.into_inner());
        q.iter()
            .rev()
            .find(|(e, _)| *e == entry)
            .map(|(_, o)| o.clone())
    }
}

fn channel_field(channel: Option<&str>) -> String {
    match channel {
        Some(c) => format!(" channel={}", value(c)),
        None => String::new(),
    }
}

/// The line of one agent trace.
pub fn agent_line(t: &Trace, debug: bool) -> String {
    let head = format!(
        "agent {}{}",
        value(&t.source),
        channel_field(t.channel.as_deref())
    );
    match &t.what {
        Traced::Spoken {
            kind,
            entry,
            text,
            decision,
            waits,
        } => format!(
            "{head} speak kind={kind} entry={entry}{}{}{}",
            if *decision { " decision" } else { "" },
            waits
                .map(|w| format!(" waits={}", value(w)))
                .unwrap_or_default(),
            entry_text(kind, text, debug)
        ),
        Traced::Stored {
            kind,
            entry,
            text,
            decision,
            level,
        } => format!(
            "{head} store kind={kind} entry={entry}{} muted={level}{}",
            if *decision { " decision" } else { "" },
            entry_text(kind, text, debug)
        ),
        Traced::Note(n) => format!(
            "{head} {}: {}{}",
            n.kind,
            n.what,
            n.text
                .as_deref()
                .map(|t| entry_text(n.kind, t, debug))
                .unwrap_or_default()
        ),
        Traced::Late => format!(
            "{head} dropped: late text of an earlier turn (stamped before the session's \
             last turn_start, #174)"
        ),
        Traced::Earcon(e) => format!("{head} earcon {}", e.as_str()),
        Traced::EarconDropped { earcon, why } => {
            format!("{head} earcon {} dropped: {why}", earcon.as_str())
        }
        Traced::Wiped { reason } => format!("{head} wipe reason={reason}"),
    }
}

/// The line of text dropped before it was heard.
pub fn drop_line(d: &Dropped, origin: Option<&Origin>, debug: bool) -> String {
    format!(
        "drop channel={} entry={}{}{} reason={}{}",
        value(&d.channel),
        d.entry,
        d.item
            .map(|i| format!(" item={} (cut while read)", i.0))
            .unwrap_or_default(),
        origin
            .map(|o| format!(" kind={} from={}", o.kind, value(&o.source)))
            .unwrap_or_default(),
        value(&d.reason),
        entry_text(origin.map_or("", |o| &o.kind), &d.text, debug)
    )
}

/// The line of a spoken control cue.
pub fn cue_line(text: &str) -> String {
    // A cue is the runtime's own words ("Paused."), never the user's text.
    format!("cue text={}", Value::String(text.to_string()))
}

/// Fields kept in an `in` line when `debug_log` is off: no text.
const PRIVATE_FIELDS: &[&str] = &[
    "type",
    "id",
    "channel",
    "kind",
    "t",
    "index",
    "final",
    "turn",
    "key",
    "action",
    "name",
    "mode",
    "interrupt",
    "multi_select",
    "policy",
    "client",
    "extensions",
    "require",
    "keep_alive",
    "takeover",
    "events",
];

/// Whether the `value` of a `set` is safe to log with `debug_log` off.
fn plain(m: &Map<String, Value>, v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
        Value::String(_) => m
            .get("key")
            .and_then(Value::as_str)
            .is_some_and(|k| k != "summaries" && crate::config::setting(k).is_some()),
        _ => false,
    }
}

/// A message as logged (module docs), or `None` for one not logged.
pub fn input_json(m: &Map<String, Value>, debug: bool) -> Value {
    let mut out = Map::new();
    let tool = m.get("type").and_then(Value::as_str) == Some("tool");
    for (k, v) in m {
        // A tool's summary may be a shell command (`entry_text`).
        if tool && k == "summary" {
            continue;
        }
        // The token, and the key of `engine_add`/`engine_key`: dropped,
        // not masked (spec 6.3).
        if k == "token" || k == "secret" {
            continue;
        }
        if k == "options" {
            let labels: Vec<Value> = v
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|o| o.get("label").cloned().unwrap_or_else(|| o.clone()))
                        .collect()
                })
                .unwrap_or_default();
            if debug {
                out.insert("options".into(), Value::Array(labels));
            } else {
                out.insert("options".into(), json!(labels.len()));
            }
            continue;
        }
        // A `set` value is kept when it is a number, a switch or a choice
        // of the runtime's own settings (a rate, a voice). Free text is
        // not: `channel_prefs` and `summaries` carry the user's own labels
        // and prompts, an extension setting may be a folder path.
        let keep = debug || PRIVATE_FIELDS.contains(&k.as_str()) || (k == "value" && plain(m, v));
        if keep {
            out.insert(k.clone(), v.clone());
        }
    }
    let mut v = Value::Object(out);
    scrub(&mut v);
    // A `key_ref` of no known form may be a key pasted there by mistake.
    if let Some(r) = v.pointer_mut("/engine/key_ref") {
        if KeyRef::parse(Some(r)).is_err() {
            *r = json!(sonara_log::MASK);
        }
    }
    v
}

/// Message types never logged as `in`: read-only queries the settings page
/// polls (`engine_list` every 3 s, #227; `engine_models` with the form,
/// #235).
const QUIET: &[&str] = &["get", "voices", "engine_list", "engine_models"];

/// Whether a message of type `kind` gets `in` lines: not `QUIET`, nor a
/// `hello` over HTTP (the settings page's poll).
pub fn logged(kind: &str, over_http: bool) -> bool {
    !(QUIET.contains(&kind) || (over_http && kind == "hello"))
}

/// Longest `in` line (bytes, before the clip marker): each string is
/// clipped at `FIELD_MAX`, and a message of many strings is cut here.
pub const IN_MAX: usize = 4 * FIELD_MAX;

/// The `in` line of a message, or `None` when it is not logged.
pub fn input_line(m: &Map<String, Value>, over_http: bool, debug: bool) -> Option<String> {
    let kind = m.get("type").and_then(Value::as_str).unwrap_or("");
    logged(kind, over_http).then(|| {
        let json = input_json(m, debug).to_string();
        format!("in {}", sonara_log::clip(&json, IN_MAX))
    })
}

/// Seconds between two logged refusals of a connection that has not
/// said `hello` with the token: anyone on the machine can reach the port,
/// so what they send is never logged and their refusals are rate limited.
const UNAUTHED_EVERY: u64 = 10;
static UNAUTHED: Gate = Gate::new(UNAUTHED_EVERY);

/// Lets one event through per `every` seconds.
pub struct Gate {
    every: u64,
    last: AtomicU64,
}

impl Gate {
    pub const fn new(every: u64) -> Gate {
        Gate {
            every,
            last: AtomicU64::new(0),
        }
    }

    /// Whether an event at `now` (seconds) passes.
    pub fn allow(&self, now: u64) -> bool {
        let last = self.last.load(Ordering::SeqCst);
        (last == 0 || now >= last + self.every)
            && self
                .last
                .compare_exchange(last, now.max(1), Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
    }
}

/// Whether a refusal before `hello` may be logged now (`now` in seconds).
pub fn unauthed_allowed(now: u64) -> bool {
    UNAUTHED.allow(now)
}

/// The line of a refused message. The error may repeat a value of the
/// request, so it is masked and clipped, and left out when `debug` is off.
pub fn failed_line(kind: &str, code: &str, message: &str, debug: bool) -> String {
    let head = format!(
        "in failed type={} {code}",
        value(&sonara_log::clip(kind, 64))
    );
    if !debug {
        return head;
    }
    format!("{head}: {}", sonara_log::clip(&mask(message), FIELD_MAX))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonara_agent::{Earcon, Note};

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn input_lines_show_the_message_without_the_token() {
        let ask = map(json!({
            "type": "ask", "channel": "c1", "kind": "question", "t": 12.5,
            "text": "Which one?",
            "options": [{"label": "Red", "description": "warm"}, {"label": "Blue"}],
            "hint": "Press a number.",
        }));
        let line = input_line(&ask, false, true).unwrap();
        assert!(line.starts_with("in {") && line.ends_with('}'), "{line}");
        assert!(line.contains(r#""options":["Red","Blue"]"#), "{line}");
        assert!(line.contains(r#""text":"Which one?""#), "{line}");
        let hello = map(json!({"type": "hello", "token": "s3cret", "client": {"name": "x"}}));
        let line = input_line(&hello, false, true).unwrap();
        assert!(!line.contains("s3cret"), "{line}");
        assert!(input_line(&hello, true, true).is_none(), "page polls");
        assert!(input_line(&map(json!({"type": "get", "key": "rate"})), false, true).is_none());
        assert_eq!(
            failed_line("ask", "E_UNSUPPORTED", "not enabled", true),
            "in failed type=ask E_UNSUPPORTED: not enabled"
        );
        assert_eq!(
            failed_line("ask", "E_BAD_REQUEST", "API_KEY=abc123", true),
            "in failed type=ask E_BAD_REQUEST: API_KEY=[redacted]"
        );
        assert_eq!(
            failed_line("ask", "E_BAD_REQUEST", "Secret", false),
            "in failed type=ask E_BAD_REQUEST"
        );
    }

    #[test]
    fn an_in_line_is_capped_however_many_strings_it_carries() {
        // Review finding 44: each string is clipped at FIELD_MAX, so a
        // message of many strings is capped as a whole too.
        let many = vec![Value::String("x".repeat(FIELD_MAX)); 64];
        let m = map(json!({"type": "speak", "client": {"name": many}}));
        let line = input_line(&m, false, true).unwrap();
        assert!(line.len() <= IN_MAX + 64, "{} bytes", line.len());
        assert!(line.contains("bytes]"), "the cut is marked");
    }

    #[test]
    fn the_settings_pages_engine_list_poll_is_quiet() {
        // The page polls engine_list every 3 s (#227): no line per poll,
        // over HTTP or TCP, while a change is still logged.
        for http in [true, false] {
            assert!(input_line(&map(json!({"type": "engine_list"})), http, true).is_none());
        }
        let add = map(json!({"type": "engine_add", "engine": {"id": "x"}}));
        assert!(input_line(&add, true, true).is_some());
    }

    #[test]
    fn a_set_keeps_a_plain_value_but_never_free_text_with_debug_log_off() {
        let voice = map(json!({"type": "set", "key": "voice", "value": "af_sarah"}));
        assert!(input_line(&voice, false, false)
            .unwrap()
            .contains("af_sarah"));
        let folder = map(json!({"type": "set", "key": "earcons_dir", "value": "C:/Users/Secret"}));
        assert!(!input_line(&folder, false, false)
            .unwrap()
            .contains("Secret"));
        let on = map(json!({"type": "set", "key": "earcons_on", "value": true}));
        assert!(input_line(&on, false, false)
            .unwrap()
            .contains(r#""value":true"#));
    }

    #[test]
    fn secrets_are_masked_even_with_debug_log_on() {
        let m = map(
            json!({"type": "ask", "channel": "c", "text": "run with API_KEY=abc123", "token": "t0k"}),
        );
        let line = input_line(&m, false, true).unwrap();
        assert!(!line.contains("abc123") && !line.contains("t0k"), "{line}");
    }

    #[test]
    fn secrets_are_masked_in_spoken_stored_noted_dropped_and_read_text() {
        let text = "Run it with API_KEY=abc123 now.";
        let trace = |what| Trace {
            source: "stream".into(),
            channel: Some("c1".into()),
            what,
        };
        let lines = [
            agent_line(
                &trace(Traced::Spoken {
                    kind: "prose",
                    entry: 1,
                    text: text.into(),
                    decision: false,
                    waits: None,
                }),
                true,
            ),
            agent_line(
                &trace(Traced::Stored {
                    kind: "prose",
                    entry: 1,
                    text: text.into(),
                    decision: false,
                    level: 2,
                }),
                true,
            ),
            agent_line(
                &trace(Traced::Note(Note {
                    channel: Some("c1".into()),
                    kind: "prose",
                    what: "held".into(),
                    text: Some(text.into()),
                })),
                true,
            ),
            drop_line(
                &Dropped {
                    channel: "c1".into(),
                    entry: 1,
                    text: text.into(),
                    reason: "stop".into(),
                    item: None,
                },
                None,
                true,
            ),
            crate::support_log::read_text_line(1, "s", "prose", "stream", &[text], 1, true),
        ];
        for line in lines {
            assert!(!line.contains("abc123"), "{line}");
            assert!(line.contains("API_KEY=[redacted] now."), "{line}");
        }
    }

    #[test]
    fn a_tool_that_is_not_announced_is_noted_without_its_command() {
        let line = agent_line(
            &Trace {
                source: "tool".into(),
                channel: Some("c1".into()),
                what: Traced::Note(Note {
                    channel: Some("c1".into()),
                    kind: "tool",
                    what: "not announced: flushed reply".into(),
                    text: Some("deploy --to private-host".into()),
                }),
            },
            true,
        );
        assert_eq!(
            line,
            "agent tool channel=c1 tool: not announced: flushed reply"
        );
    }

    #[test]
    fn a_key_pasted_as_key_ref_is_masked_in_the_in_line() {
        let line = |key_ref: &str| {
            let m = map(json!({"type": "engine_add", "engine": {"id": "x", "key_ref": key_ref}}));
            input_line(&m, false, true).unwrap()
        };
        for key in ["0123456789abcdef", "env:0123456789abcdef"] {
            assert!(!line(key).contains("0123456789abcdef"), "{key}");
        }
        for fine in ["none", "credman", "keychain", "env:OPENAI_API_KEY"] {
            assert!(line(fine).contains(fine), "{fine}");
        }
    }

    #[test]
    fn refusals_before_hello_are_logged_at_most_once_per_window() {
        let gate = Gate::new(10);
        assert!(gate.allow(1_000));
        assert!(!gate.allow(1_001));
        assert!(!gate.allow(1_009));
        assert!(gate.allow(1_010));
    }

    #[test]
    fn with_debug_log_off_no_text_reaches_the_log() {
        let ask = map(json!({
            "type": "ask", "channel": "c1", "kind": "permission", "t": 1.0,
            "text": "Secret command", "options": [{"label": "Secret label"}],
            "hint": "Secret hint", "notes": "Secret notes",
        }));
        let line = input_line(&ask, false, false).unwrap();
        assert!(!line.contains("Secret"), "{line}");
        assert!(line.contains(r#""kind":"permission""#) && line.contains(r#""options":1"#));
        let stream = map(
            json!({"type": "stream", "channel": "c1", "delta": "Secret prose", "index": 0, "final": true}),
        );
        assert!(!input_line(&stream, false, false)
            .unwrap()
            .contains("Secret"));
        let prefs = map(
            json!({"type": "set", "key": "channel_prefs", "value": {"c1": {"label": "Secret"}}}),
        );
        assert!(!input_line(&prefs, false, false).unwrap().contains("Secret"));
        let summaries = map(json!({
            "type": "set", "key": "summaries",
            "value": {"mode": "on", "prompts": {"turn": "Secret prompt"}},
        }));
        let line = input_line(&summaries, false, false).unwrap();
        assert!(!line.contains("Secret"), "{line}");
        assert!(line.contains(r#""key":"summaries""#), "{line}");
        let rate = map(json!({"type": "set", "key": "rate", "value": 275}));
        assert!(input_line(&rate, false, false)
            .unwrap()
            .contains(r#""value":275"#));
        let spoken = Trace {
            source: "stream".into(),
            channel: Some("c1".into()),
            what: Traced::Spoken {
                kind: "prose",
                entry: 3,
                text: "Secret prose".into(),
                decision: false,
                waits: None,
            },
        };
        assert_eq!(
            agent_line(&spoken, false),
            "agent stream channel=c1 speak kind=prose entry=3"
        );
        assert_eq!(
            agent_line(&spoken, true),
            "agent stream channel=c1 speak kind=prose entry=3 text=\"Secret prose\""
        );
        let stored = Trace {
            source: "turn_end".into(),
            channel: Some("c1".into()),
            what: Traced::Stored {
                kind: "prose",
                entry: 4,
                text: "Secret prose".into(),
                decision: false,
                level: 2,
            },
        };
        assert_eq!(
            agent_line(&stored, false),
            "agent turn_end channel=c1 store kind=prose entry=4 muted=2"
        );
        let d = Dropped {
            channel: "c1".into(),
            entry: 3,
            text: "Secret prose".into(),
            reason: "turn_start".into(),
            item: Some(sonara_reader::ItemId(9)),
        };
        let o = Origin {
            kind: "prose".into(),
            source: "stream".into(),
        };
        assert_eq!(
            drop_line(&d, Some(&o), false),
            "drop channel=c1 entry=3 item=9 (cut while read) kind=prose from=stream reason=turn_start"
        );
        assert!(drop_line(&d, None, true).ends_with("text=\"Secret prose\""));
    }

    #[test]
    fn agent_lines_say_why_nothing_was_spoken() {
        let note = Trace {
            source: "ask permission".into(),
            channel: Some("c1".into()),
            what: Traced::Note(Note {
                channel: Some("c1".into()),
                kind: "permission",
                what: "not spoken: the permission prompt of the question awaiting its answer (#11)"
                    .into(),
                text: Some("Claude needs your permission".into()),
            }),
        };
        assert_eq!(
            agent_line(&note, true),
            "agent \"ask permission\" channel=c1 permission: not spoken: the permission prompt \
             of the question awaiting its answer (#11) text=\"Claude needs your permission\""
        );
        let late = Trace {
            source: "stream".into(),
            channel: Some("c1".into()),
            what: Traced::Late,
        };
        assert!(agent_line(&late, true).contains("dropped: late text"));
        let e = Trace {
            source: "turn_end".into(),
            channel: Some("c1".into()),
            what: Traced::Earcon(Earcon::TurnDone),
        };
        assert_eq!(
            agent_line(&e, true),
            "agent turn_end channel=c1 earcon turn_done"
        );
        let switch = Trace {
            source: "announce".into(),
            channel: Some("c2".into()),
            what: Traced::Earcon(Earcon::SessionChange),
        };
        assert_eq!(
            agent_line(&switch, true),
            "agent announce channel=c2 earcon session_change"
        );
        let burst = Trace {
            source: "earcon".into(),
            channel: None,
            what: Traced::EarconDropped {
                earcon: Earcon::Nav,
                why: "too many earcons queued",
            },
        };
        assert_eq!(
            agent_line(&burst, true),
            "agent earcon earcon nav dropped: too many earcons queued"
        );
    }

    #[test]
    fn huge_fields_are_clipped_and_origins_are_bounded() {
        let big = map(json!({"type": "speak", "text": "x".repeat(10_000)}));
        let line = input_line(&big, false, true).unwrap();
        assert!(
            line.len() < 5_000 && line.contains("...[+"),
            "{}",
            line.len()
        );
        let o = Origins::default();
        for i in 0..(ORIGINS as u64 + 10) {
            o.record(i, "prose", "stream");
        }
        assert!(o.get(0).is_none(), "the oldest went");
        assert_eq!(o.get(ORIGINS as u64 + 9).unwrap().kind, "prose");
    }
}
