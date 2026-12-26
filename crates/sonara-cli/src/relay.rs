//! `sonara relay`: the end of a remote link on the computer the sessions
//! run on. The other computer's runtime starts it over ssh (`sonarad`'s
//! `remote`) and reads the session messages from its output, one JSON object
//! per line; the acknowledgements come on its input.
//!
//! It never starts the runtime: an ssh login on Windows is not the user's
//! desktop session. While none runs it says `relay_waiting` and looks again.
//! It ends when its input ends, or when nothing came on it for `SILENCE`
//! (the other computer went to sleep, or the network is gone).
use crate::client::{Conn, PRODUCT};
use crate::VERSION;
use serde_json::{json, Value};
use sonara_client::Hello;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The other computer writes at least every 10 s.
const SILENCE: Duration = Duration::from_secs(40);
/// How often it looks for the runtime.
const LOOK: Duration = Duration::from_secs(1);
/// How often the runtime is told what was acknowledged, and the input is
/// checked, while no message comes.
const TICK: Duration = Duration::from_millis(200);

struct Input {
    /// The newest acknowledged `seq`.
    acked: AtomicU64,
    /// When something came last; `None` once the input ended.
    heard: Mutex<Option<Instant>>,
}

impl Input {
    fn alive(&self) -> bool {
        self.heard
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some_and(|t| t.elapsed() < SILENCE)
    }
}

fn read_input() -> Arc<Input> {
    let input = Arc::new(Input {
        acked: AtomicU64::new(0),
        heard: Mutex::new(Some(Instant::now())),
    });
    let i = input.clone();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if let Some(seq) = ack_of(&line) {
                i.acked.store(seq, Ordering::SeqCst);
            }
            *i.heard.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
        }
        *i.heard.lock().unwrap_or_else(|p| p.into_inner()) = None;
    });
    input
}

/// The `seq` in `{"ack": seq}`.
fn ack_of(line: &str) -> Option<u64> {
    serde_json::from_str::<Value>(line).ok()?["ack"].as_u64()
}

fn say(v: &Value) -> std::io::Result<()> {
    let mut out = std::io::stdout().lock();
    writeln!(out, "{v}")?;
    out.flush()
}

pub fn run(home: &Path) -> Result<(), String> {
    let input = read_input();
    let hello = Hello {
        name: "sonara-relay",
        version: VERSION,
        extensions: &PRODUCT[..1],
        keep_alive: false,
    };
    let mut waiting = false;
    while input.alive() {
        let Some((_, conn, _)) = sonara_client::attach(home, &hello) else {
            if !waiting {
                waiting = true;
                say(&json!({"event": "relay_waiting"})).map_err(|e| e.to_string())?;
            }
            std::thread::sleep(LOOK);
            continue;
        };
        waiting = false;
        if !relay(conn, &input)? {
            return Ok(());
        }
        std::thread::sleep(LOOK);
    }
    Ok(())
}

/// Relay from one runtime until it ends (true: look for the next one) or
/// the other computer is gone (false).
fn relay(mut conn: Conn, input: &Input) -> Result<bool, String> {
    let r = match conn.request(json!({"type": "relay"})) {
        Ok(r) => r,
        Err(_) => return Ok(true),
    };
    if r["ok"] != true {
        let code = r["error"]["code"].as_str().unwrap_or("");
        let message = match code {
            "E_UNKNOWN_TYPE" => "Sonara there is older than 0.41.0".to_string(),
            "E_BUSY" => "another computer reads its sessions".to_string(),
            _ => r["error"]["message"].as_str().unwrap_or("refused").into(),
        };
        let _ = say(&json!({"event": "relay_refused", "message": message}));
        return Err(message);
    }
    // An acknowledgement of an earlier runtime says nothing about this one.
    input.acked.store(0, Ordering::SeqCst);
    let first = json!({
        "event": "relay_attached", "version": VERSION, "run": r["run"], "open": r["open"],
    });
    if say(&first).is_err() {
        return Ok(false);
    }
    let mut told = 0;
    loop {
        match conn.event(TICK) {
            Ok(e) if e["event"] == "relay" => {
                if say(&e).is_err() {
                    return Ok(false);
                }
            }
            Ok(_) => {}
            Err(e) if is_timeout(&e) => {}
            Err(_) => return Ok(true),
        }
        if !input.alive() {
            return Ok(false);
        }
        let acked = input.acked.load(Ordering::SeqCst);
        if acked != told {
            told = acked;
            if conn
                .request(json!({"type": "relay_ack", "seq": acked}))
                .is_err()
            {
                return Ok(true);
            }
        }
    }
}

fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ack_line_is_read_and_anything_else_only_says_the_link_is_up() {
        assert_eq!(ack_of(r#"{"ack": 7}"#), Some(7));
        for other in ["", "x", "{}", r#"{"ack": -1}"#, r#"{"ack": "7"}"#] {
            assert_eq!(ack_of(other), None, "{other}");
        }
    }
}
