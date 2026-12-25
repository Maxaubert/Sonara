//! The troubleshooting lines of #219 from the built `sonarad.exe`
//! (`--engine fake --system fake`): what came in, what the agent decided
//! (spoken, held, not spoken and why), the exact text read with its kind
//! and message, text dropped unread with the reason, and with the setting
//! `debug_log` off none of the text.
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(20);

/// A temp home and the runtime on it; killed and removed when dropped.
struct Runtime {
    home: PathBuf,
    child: Child,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

fn start(tag: &str) -> Runtime {
    let home = std::env::temp_dir().join(format!("sonarad-trace-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join("fake-system.json"), "{}").unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_sonarad"))
        .arg("--home")
        .arg(&home)
        .args(["--engine", "fake", "--system", "fake", "--idle-exit", "60"])
        .env_remove("SONARA_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start sonarad");
    Runtime { home, child }
}

fn wait_for<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let end = Instant::now() + TIMEOUT;
    loop {
        if let Some(v) = f() {
            return Some(v);
        }
        if Instant::now() > end {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

struct Client {
    w: TcpStream,
    r: BufReader<TcpStream>,
}

impl Client {
    fn connect(rt: &Runtime) -> Client {
        let pid = rt.child.id();
        let info: Value = wait_for(|| {
            let text = std::fs::read_to_string(rt.home.join("runtime.json")).ok()?;
            let v: Value = serde_json::from_str(&text).ok()?;
            (v["pid"] == pid).then_some(v)
        })
        .expect("sonarad wrote no runtime.json");
        let port = info["port"].as_u64().unwrap() as u16;
        let s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut c = Client {
            r: BufReader::new(s.try_clone().unwrap()),
            w: s,
        };
        c.request(json!({
            "type": "hello",
            "token": info["token"],
            "client": {"name": "trace-log-test", "version": "1"},
            "extensions": ["agent", "system"],
        }));
        c
    }

    fn send(&mut self, msg: &Value) -> Value {
        self.w
            .write_all(format!("{msg}\n").as_bytes())
            .expect("send");
        let mut line = String::new();
        self.r.read_line(&mut line).expect("reply");
        serde_json::from_str(&line).expect("json reply")
    }

    fn request(&mut self, msg: Value) -> Value {
        let v = self.send(&msg);
        assert_eq!(v["ok"], true, "{msg} -> {v}");
        v
    }
}

fn log_text(home: &Path) -> String {
    std::fs::read_to_string(home.join("logs").join("sonarad.log")).unwrap_or_default()
}

fn wait_log(rt: &Runtime, what: &str, ok: impl Fn(&str) -> bool) -> String {
    wait_for(|| {
        let t = log_text(&rt.home);
        ok(&t).then_some(t)
    })
    .unwrap_or_else(|| panic!("no {what} in the log:\n{}", log_text(&rt.home)))
}

fn has_line(log: &str, ok: impl Fn(&str) -> bool) -> bool {
    log.lines()
        .any(|l| ok(l.split_once(' ').map_or("", |(_, rest)| rest)))
}

#[test]
fn what_came_in_what_was_decided_read_and_dropped_is_in_the_log() {
    let rt = start("on");
    let mut c = Client::connect(&rt);
    // Prose held by the queue size (five chunks), not the whole turn.
    c.request(json!({"type": "set", "key": "read_mode", "value": "queue"}));
    for m in [
        json!({"type": "channel_open", "channel": "c1", "label": "proj"}),
        json!({"type": "focus", "channel": "c1"}),
        json!({"type": "turn_start", "channel": "c1", "t": 100.0}),
        json!({"type": "stream", "channel": "c1", "delta": "Alpha one. Alpha two.", "index": 0, "final": true, "t": 101.0}),
        json!({"type": "turn_end", "channel": "c1", "t": 101.0}),
        json!({"type": "ask", "channel": "c1", "kind": "question", "text": "Which colour?", "options": [{"label": "Red"}, {"label": "Blue"}], "t": 101.0}),
        json!({"type": "ask", "channel": "c1", "kind": "permission", "text": "Claude needs your permission", "t": 101.0}),
    ] {
        c.request(m);
    }
    let log = wait_log(&rt, "the question read", |t| {
        has_line(t, |l| {
            l.starts_with("read text") && l.contains("kind=question")
        })
    });
    // What came in, compact, with the option labels.
    assert!(
        has_line(&log, |l| l.starts_with("in {")
            && l.contains(r#""type":"stream""#)
            && l.contains("Alpha one.")),
        "{log}"
    );
    assert!(
        has_line(&log, |l| l.starts_with("in {")
            && l.contains(r#""options":["Red","Blue"]"#)),
        "{log}"
    );
    assert!(!log.contains(r#""token""#), "never the token: {log}");
    // What the agent decided.
    assert!(
        has_line(&log, |l| l
            .starts_with("agent stream channel=c1 prose: held: 2 chunk(s)")),
        "{log}"
    );
    assert!(
        has_line(&log, |l| l
            .starts_with("agent turn_end channel=c1 speak kind=prose entry=")
            && l.ends_with("text=\"Alpha one.\"")),
        "{log}"
    );
    assert!(
        has_line(&log, |l| l == "agent turn_end earcon turn_done"),
        "{log}"
    );
    assert!(
        has_line(&log, |l| l.starts_with(
            "agent \"ask permission\" channel=c1 permission: not spoken"
        ) && l.contains("(#11)")),
        "{log}"
    );
    // What was read: the text, its kind and the message behind it.
    assert!(
        has_line(&log, |l| l.starts_with("read text item=")
            && l.contains(
                "session=proj kind=prose from=turn_end chunks=1/1 text=\"Alpha one.\""
            )),
        "{log}"
    );
    assert!(
        has_line(&log, |l| l.starts_with("read text item=")
            && l.contains("kind=question from=\"ask question\"")
            && l.contains("Which colour?")
            && l.contains("Blue")),
        "{log}"
    );
    // Late text of the turn before, and text dropped by a new turn.
    c.request(json!({"type": "turn_start", "channel": "c1", "t": 200.0}));
    c.request(json!({"type": "stream", "channel": "c1", "delta": "Too late.", "index": 0, "final": true, "t": 150.0}));
    c.request(json!({"type": "stream", "channel": "c1", "delta": "Beta one. Beta two. Beta three. Beta four. Beta five. Beta six.", "index": 0, "final": true, "t": 201.0}));
    c.request(json!({"type": "turn_start", "channel": "c1", "t": 300.0}));
    c.request(json!({"type": "set", "key": "mute_level", "value": 1}));
    let log = wait_log(&rt, "the mute wipe", |t| {
        has_line(t, |l| l == "agent mute_level wipe reason=mute")
    });
    assert!(
        has_line(&log, |l| l
            .starts_with("agent stream channel=c1 dropped: late text")),
        "{log}"
    );
    assert!(
        has_line(&log, |l| l
            == "agent turn_start channel=c1 wipe reason=turn_start"),
        "{log}"
    );
    assert!(
        has_line(&log, |l| l.starts_with("drop channel=c1 entry=")
            && l.contains(
                "kind=prose from=stream reason=turn_start text=\"Beta"
            )),
        "{log}"
    );
    assert!(
        !has_line(&log, |l| !l.starts_with("in {") && l.contains("Too late.")),
        "late text only came in, it never reached a channel: {log}"
    );
}

#[test]
fn the_command_of_a_tool_is_never_in_the_log_even_when_it_is_read_aloud() {
    let rt = start("tool");
    let mut c = Client::connect(&rt);
    c.request(json!({"type": "set", "key": "verbosity", "value": "everything"}));
    let tool = json!({"type": "tool", "channel": "c1", "name": "Bash", "summary": "deploy --to private-host"});
    for m in [
        json!({"type": "channel_open", "channel": "c1", "label": "proj"}),
        json!({"type": "focus", "channel": "c1"}),
        json!({"type": "turn_start", "channel": "c1"}),
        tool.clone(),
    ] {
        c.request(m);
    }
    wait_log(&rt, "the tool read", |t| {
        has_line(t, |l| l.starts_with("read text") && l.contains("kind=tool"))
    });
    // Dropped while waiting, stored while muted, and of a flushed reply.
    c.request(json!({"type": "control", "action": "pause"}));
    c.request(tool.clone());
    c.request(tool.clone());
    c.request(json!({"type": "turn_start", "channel": "c1"}));
    c.request(json!({"type": "set", "key": "mute_level", "value": 1}));
    c.request(tool.clone());
    wait_log(&rt, "the dropped and the stored tool", |t| {
        has_line(t, |l| l.starts_with("drop ") && l.contains("kind=tool"))
            && has_line(t, |l| {
                l.starts_with("agent tool") && l.contains("store kind=tool")
            })
    });
    // The stored one read by Up, and one of a muted session that closes.
    let reads = |t: &str| t.matches("read text item=").count();
    let before = reads(&log_text(&rt.home));
    c.request(json!({"type": "set", "key": "mute_level", "value": 0}));
    c.request(json!({"type": "control", "action": "restart", "channel": "c1"}));
    wait_log(&rt, "the stored tool read", |t| reads(t) > before);
    c.request(
        json!({"type": "set", "key": "channel_prefs", "value": {"channel": "c1", "muted": true}}),
    );
    c.request(tool);
    c.request(json!({"type": "channel_close", "channel": "c1"}));
    let log = wait_log(&rt, "the tool of the closed session", |t| {
        has_line(t, |l| {
            l.starts_with("drop ") && l.contains("kind=tool") && l.contains("reason=closed")
        })
    });
    assert!(has_line(&log, |l| l.starts_with("in {")
        && l.contains(r#""type":"tool""#)));
    assert!(!log.contains("private-host"), "{log}");
}

#[test]
fn text_dropped_after_a_thousand_others_is_still_known_as_a_tool_or_not() {
    let rt = start("many");
    let mut c = Client::connect(&rt);
    c.request(json!({"type": "set", "key": "verbosity", "value": "everything"}));
    let tool = |channel: &str, summary: &str| json!({"type": "tool", "channel": channel, "name": "Bash", "summary": summary});
    for m in [
        json!({"type": "channel_open", "channel": "c1", "label": "proj"}),
        json!({"type": "channel_open", "channel": "c2", "label": "other"}),
        json!({"type": "turn_start", "channel": "c1"}),
        json!({"type": "turn_start", "channel": "c2"}),
        // Nothing is read: every text waits in its session.
        json!({"type": "set", "key": "channel_prefs", "value": {"channel": "c1", "muted": true}}),
        json!({"type": "set", "key": "channel_prefs", "value": {"channel": "c2", "muted": true}}),
        json!({"type": "ask", "channel": "c1", "kind": "question", "text": "Which colour?"}),
        tool("c1", "deploy --to private-host"),
        json!({"type": "speak", "channel": "c1", "text": "A host's words.", "mode": "append"}),
    ] {
        c.request(m);
    }
    for i in 0..1100 {
        c.request(tool("c2", &format!("step {i}")));
    }
    c.request(json!({"type": "channel_close", "channel": "c1"}));
    let closed = |l: &str| l.starts_with("drop channel=c1") && l.contains("reason=closed");
    let log = wait_log(&rt, "the host's text dropped", |t| {
        has_line(t, |l| closed(l) && l.contains("A host's words."))
    });
    let added = log.matches("agent tool channel=c2 speak kind=tool").count();
    assert_eq!(added, 1100, "each an entry of its own");
    assert!(!log.contains("private-host"), "{log}");
    assert!(has_line(&log, |l| closed(l) && l.contains("kind=tool from=tool")));
    assert!(
        has_line(&log, |l| closed(l)
            && l.contains("kind=question from=")
            && l.contains("Which colour?")),
        "{log}"
    );
}

#[test]
fn with_debug_log_off_no_text_is_written_and_the_choice_is_saved() {
    let rt = start("off");
    let mut c = Client::connect(&rt);
    let v = c.request(json!({"type": "set", "key": "debug_log", "value": false}));
    assert_eq!(v["value"], false);
    let saved: Value =
        serde_json::from_str(&std::fs::read_to_string(rt.home.join("config.json")).unwrap())
            .unwrap();
    assert_eq!(saved["debug_log"], false);
    for m in [
        json!({"type": "channel_open", "channel": "c1", "label": "proj"}),
        json!({"type": "stream", "channel": "c1", "delta": "Secret prose.", "index": 0, "final": true}),
        json!({"type": "turn_end", "channel": "c1"}),
    ] {
        c.request(m);
    }
    let log = wait_log(&rt, "the read text line", |t| {
        has_line(t, |l| {
            l.starts_with("read text") && l.contains("kind=prose")
        })
    });
    assert!(!log.contains("ecret"), "{log}");
    assert!(
        has_line(&log, |l| l.starts_with("in {")
            && l.contains(r#""type":"stream""#)),
        "the message is still logged, without its text: {log}"
    );
    assert_eq!(
        c.request(json!({"type": "get", "key": "debug_log"}))["value"],
        false
    );
    let v = c.request(json!({"type": "set", "key": "debug_log", "value": true}));
    assert_eq!(v["value"], true);
}

#[test]
fn what_a_connection_sends_before_hello_never_reaches_the_log() {
    let rt = start("unauthed");
    // An authed client first, so the runtime is up and `runtime.json` read.
    let mut c = Client::connect(&rt);
    let info: Value =
        serde_json::from_str(&std::fs::read_to_string(rt.home.join("runtime.json")).unwrap())
            .unwrap();
    let port = info["port"].as_u64().unwrap() as u16;
    for _ in 0..5 {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.set_read_timeout(Some(TIMEOUT)).unwrap();
        let msg =
            json!({"type": "ask", "channel": "x", "kind": "question", "text": "Intruder text"});
        s.write_all(format!("{msg}\n").as_bytes()).unwrap();
        let mut line = String::new();
        let _ = BufReader::new(s).read_line(&mut line);
        assert!(line.contains("E_AUTH"), "{line}");
    }
    c.request(json!({"type": "channel_open", "channel": "c1", "label": "marker"}));
    let log = wait_log(&rt, "the marker", |t| t.contains("\"marker\""));
    assert!(!log.contains("Intruder"), "{log}");
    let refusals = log.lines().filter(|l| l.contains("E_AUTH")).count();
    assert!(
        refusals <= 1,
        "refusals before hello are rate limited:\n{log}"
    );
}

#[test]
fn a_refusal_never_writes_request_values_with_debug_log_off() {
    let rt = start("refused");
    let mut c = Client::connect(&rt);
    c.request(json!({"type": "set", "key": "debug_log", "value": false}));
    for (engine, code) in [
        (json!({"id": "x", "kind": "SecretValue1"}), "E_UNSUPPORTED"),
        (
            json!({"id": "x", "kind": "openai-compatible", "url": "http://127.0.0.1:9/v1",
                   "key_ref": "SecretValue2"}),
            "E_BAD_REQUEST",
        ),
    ] {
        let r = c.send(&json!({"type": "engine_add", "engine": engine}));
        assert_eq!(r["error"]["code"], code, "{r}");
    }
    let log = wait_log(&rt, "both refusals", |t| {
        t.matches("in failed type=engine_add E_").count() == 2
    });
    assert!(!log.contains("SecretValue"), "{log}");
}
