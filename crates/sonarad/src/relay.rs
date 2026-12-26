//! What the host of a remote tab keeps for the relay (protocol 1.19): the
//! session messages of the turns still running, so that they can be handed
//! to a viewer (another PC's runtime, `remote`) when it attaches, and taken
//! back when it goes.
//!
//! While a viewer is attached every session message goes to it and is not
//! carried out here, so one PC makes the sound and never both. The viewer
//! acknowledges what it handled. When it goes (or stops reading), what it
//! did not acknowledge, and every turn that has not ended, is carried out
//! here instead: no reply is lost with the link.
//!
//! Pure bookkeeping, no I/O: `protocol::relay` calls it under the admission
//! lock, which every session message holds while it is carried out.
use crate::events::WireEvent;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, VecDeque};
use tokio::sync::mpsc;

/// The messages a viewer sends.
pub const TYPES: &[&str] = &["relay", "relay_ack"];

/// The capability of `TYPES` and the `relay` events.
pub const CAPABILITY: &str = "relay";

/// The session messages that are relayed, and the only ones a viewer
/// accepts: no setting, control or engine message ever crosses.
pub const RELAYED: &[&str] = &[
    "channel_open",
    "channel_close",
    "focus",
    "stream",
    "turn_start",
    "turn_end",
    "ask",
    "earcon",
    "tool",
    "answered",
    "question_shown",
];

/// Events queued for a viewer that does not read before it counts as gone.
const QUEUE: usize = 4096;
/// The most messages and bytes kept; the oldest go first.
const MAX_RECORDS: usize = 4000;
const MAX_BYTES: usize = 8 << 20;
/// The most sessions whose `channel_open` is kept.
const MAX_OPENS: usize = 200;

struct Record {
    seq: u64,
    channel: Option<String>,
    msg: Map<String, Value>,
    bytes: usize,
}

/// A session's latest turn, until it ended and its end was handled.
struct Turn {
    /// The `seq` of its `turn_start`.
    from: u64,
    /// The `seq` of its `turn_end`.
    end: Option<u64>,
}

struct Viewer {
    id: u64,
    tx: mpsc::Sender<WireEvent>,
}

/// What `Relay::take` did with a message.
#[derive(Debug, PartialEq, Eq)]
pub enum Took {
    /// No viewer: carry it out here.
    Local,
    /// The viewer has it.
    Sent,
    /// The viewer is gone: carry out `release`'s messages, this one among
    /// them.
    Lost,
}

/// A viewer that attached.
pub struct Attached {
    pub id: u64,
    pub rx: mpsc::Receiver<WireEvent>,
    /// The sessions with a turn that has not ended: handed over.
    pub open: Vec<String>,
}

#[derive(Default)]
pub struct Relay {
    seq: u64,
    /// Everything up to here was handled, by the viewer or here.
    acked: u64,
    records: VecDeque<Record>,
    bytes: usize,
    turns: BTreeMap<String, Turn>,
    opens: VecDeque<(String, Map<String, Value>)>,
    viewer: Option<Viewer>,
    viewers: u64,
}

fn event(seq: u64, msg: &Map<String, Value>) -> WireEvent {
    WireEvent {
        name: "relay",
        json: json!({"event": "relay", "seq": seq, "message": msg}).to_string(),
    }
}

impl Relay {
    pub fn attached(&self) -> bool {
        self.viewer.is_some()
    }

    fn unfinished(&self) -> Vec<String> {
        self.turns
            .iter()
            .filter(|(_, t)| t.end.is_none())
            .map(|(c, _)| c.clone())
            .collect()
    }

    /// Note a session message and pass it to the viewer, if there is one.
    pub fn take(&mut self, kind: &str, m: &Map<String, Value>) -> Took {
        let seq = self.note(kind, m);
        let Some(v) = &self.viewer else {
            self.acked = seq;
            self.prune();
            return Took::Local;
        };
        let msg = &self.records.back().expect("just noted").msg;
        match v.tx.try_send(event(seq, msg)) {
            Ok(()) => Took::Sent,
            Err(_) => Took::Lost,
        }
    }

    fn note(&mut self, kind: &str, m: &Map<String, Value>) -> u64 {
        self.seq += 1;
        let seq = self.seq;
        let mut msg = m.clone();
        // The sender's request id means nothing to the viewer.
        msg.remove("id");
        let channel = m
            .get("channel")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
        if let Some(c) = &channel {
            match kind {
                "channel_open" => self.note_open(c, &msg),
                "channel_close" => {
                    self.opens.retain(|(o, _)| o != c);
                    self.turns.remove(c);
                }
                "turn_start" => {
                    self.turns.insert(
                        c.clone(),
                        Turn {
                            from: seq,
                            end: None,
                        },
                    );
                }
                "turn_end" => {
                    if let Some(t) = self.turns.get_mut(c) {
                        t.end = Some(seq);
                    }
                }
                _ => {}
            }
        }
        let bytes = Value::Object(msg.clone()).to_string().len();
        self.bytes += bytes;
        self.records.push_back(Record {
            seq,
            channel,
            msg,
            bytes,
        });
        while self.records.len() > MAX_RECORDS || (self.bytes > MAX_BYTES && self.records.len() > 1)
        {
            if let Some(r) = self.records.pop_front() {
                self.bytes -= r.bytes;
            }
        }
        seq
    }

    /// Keep the session's `channel_open`, with the fields of an earlier one
    /// that this one leaves out (its label, its tab).
    fn note_open(&mut self, channel: &str, msg: &Map<String, Value>) {
        let mut open = match self.opens.iter().position(|(c, _)| c == channel) {
            Some(i) => self.opens.remove(i).expect("found").1,
            None => Map::new(),
        };
        open.extend(msg.clone());
        self.opens.push_back((channel.to_string(), open));
        while self.opens.len() > MAX_OPENS {
            self.opens.pop_front();
        }
    }

    /// Forget what was handled and belongs to no running turn.
    fn prune(&mut self) {
        let acked = self.acked;
        self.turns.retain(|_, t| t.end.is_none_or(|e| e > acked));
        let turns = &self.turns;
        let mut bytes = 0;
        self.records.retain(|r| {
            let keep = r.seq > acked
                || r.channel
                    .as_ref()
                    .and_then(|c| turns.get(c))
                    .is_some_and(|t| r.seq >= t.from);
            if keep {
                bytes += r.bytes;
            }
            keep
        });
        self.bytes = bytes;
    }

    /// The viewer handled everything up to `seq`.
    pub fn ack(&mut self, id: u64, seq: u64) {
        if self.viewer.as_ref().is_some_and(|v| v.id == id) {
            self.acked = self.acked.max(seq.min(self.seq));
            self.prune();
        }
    }

    /// Hand the running turns to a new viewer; `None` while another one is
    /// attached.
    pub fn attach(&mut self) -> Option<Attached> {
        if self.viewer.is_some() {
            return None;
        }
        self.prune();
        let open = self.unfinished();
        let first: Vec<WireEvent> = self
            .opens_of(&open)
            .iter()
            .map(|m| event(0, m))
            .chain(self.records.iter().map(|r| event(r.seq, &r.msg)))
            .collect();
        let (tx, rx) = mpsc::channel(QUEUE + first.len());
        for e in first {
            let _ = tx.try_send(e);
        }
        self.viewers += 1;
        let id = self.viewers;
        self.viewer = Some(Viewer { id, tx });
        Some(Attached { id, rx, open })
    }

    fn opens_of(&self, channels: &[String]) -> Vec<Map<String, Value>> {
        self.opens
            .iter()
            .filter(|(c, _)| channels.contains(c))
            .map(|(_, m)| m.clone())
            .collect()
    }

    /// Viewer `id` is gone (`None`: whichever is attached): the messages to
    /// carry out here, in order. Empty when it was gone already.
    pub fn release(&mut self, id: Option<u64>) -> Vec<Map<String, Value>> {
        match &self.viewer {
            Some(v) if id.is_none_or(|i| i == v.id) => self.viewer = None,
            _ => return Vec::new(),
        }
        let mut channels: Vec<String> = Vec::new();
        for r in &self.records {
            if let Some(c) = &r.channel {
                if !channels.contains(c) {
                    channels.push(c.clone());
                }
            }
        }
        let mut out = self.opens_of(&channels);
        out.extend(self.records.iter().map(|r| r.msg.clone()));
        self.acked = self.seq;
        self.prune();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn take(r: &mut Relay, v: Value) -> Took {
        let m = v.as_object().unwrap().clone();
        let kind = m["type"].as_str().unwrap().to_string();
        r.take(&kind, &m)
    }

    fn turn(r: &mut Relay, ch: &str, delta: &str) {
        take(
            r,
            json!({"type": "channel_open", "channel": ch, "label": ch}),
        );
        take(r, json!({"type": "turn_start", "channel": ch}));
        take(r, json!({"type": "stream", "channel": ch, "delta": delta}));
    }

    fn types(ms: &[Map<String, Value>]) -> Vec<String> {
        ms.iter()
            .map(|m| m["type"].as_str().unwrap().to_string())
            .collect()
    }

    fn drain(a: &mut Attached) -> Vec<(u64, String)> {
        let mut out = Vec::new();
        while let Ok(e) = a.rx.try_recv() {
            let v: Value = serde_json::from_str(&e.json).unwrap();
            out.push((
                v["seq"].as_u64().unwrap(),
                v["message"]["type"].as_str().unwrap().to_string(),
            ));
        }
        out
    }

    #[test]
    fn a_finished_turn_is_forgotten_when_it_was_handled_here() {
        let mut r = Relay::default();
        turn(&mut r, "a", "One.");
        assert_eq!(r.records.len(), 2, "the running turn is kept");
        take(&mut r, json!({"type": "turn_end", "channel": "a"}));
        assert!(r.records.is_empty() && r.turns.is_empty() && r.bytes == 0);
        assert!(drain(&mut r.attach().unwrap()).is_empty());
    }

    #[test]
    fn a_viewer_gets_the_running_turn_then_each_message() {
        let mut r = Relay::default();
        turn(&mut r, "a", "One.");
        let mut a = r.attach().unwrap();
        assert_eq!(a.open, ["a"]);
        assert_eq!(
            take(&mut r, json!({"type": "turn_end", "channel": "a", "id": 5})),
            Took::Sent
        );
        let got = drain(&mut a);
        let names: Vec<&str> = got.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(names, ["channel_open", "turn_start", "stream", "turn_end"]);
        assert_eq!(got[0].0, 0, "the kept channel_open is no new message");
    }

    #[test]
    fn only_one_viewer_at_a_time() {
        let mut r = Relay::default();
        let a = r.attach().unwrap();
        assert!(r.attach().is_none());
        r.release(Some(a.id));
        assert!(r.attach().is_some());
    }

    #[test]
    fn what_the_viewer_did_not_handle_comes_back_and_the_rest_does_not() {
        let mut r = Relay::default();
        let a = r.attach().unwrap();
        turn(&mut r, "a", "One.");
        take(&mut r, json!({"type": "turn_end", "channel": "a"}));
        r.ack(a.id, r.seq);
        assert!(r.release(Some(a.id)).is_empty(), "handled there");

        let a = r.attach().unwrap();
        turn(&mut r, "a", "Two.");
        let before_end = r.seq;
        take(&mut r, json!({"type": "turn_end", "channel": "a"}));
        r.ack(a.id, before_end);
        // The end was not handled: the whole turn is read here.
        assert_eq!(
            types(&r.release(Some(a.id))),
            ["channel_open", "turn_start", "stream", "turn_end"]
        );
        assert!(r.release(Some(a.id)).is_empty(), "given back once");
    }

    #[test]
    fn a_turn_that_ended_before_the_next_one_is_not_given_back_again() {
        let mut r = Relay::default();
        let a = r.attach().unwrap();
        turn(&mut r, "a", "One.");
        take(&mut r, json!({"type": "turn_end", "channel": "a"}));
        turn(&mut r, "a", "Two.");
        r.ack(a.id, r.seq);
        let back = r.release(None);
        assert_eq!(types(&back), ["channel_open", "turn_start", "stream"]);
        assert_eq!(back[2]["delta"], "Two.");
    }

    #[test]
    fn a_viewer_that_stopped_reading_is_lost() {
        let mut r = Relay::default();
        let a = r.attach().unwrap();
        drop(a.rx);
        assert_eq!(
            take(&mut r, json!({"type": "turn_start", "channel": "a"})),
            Took::Lost
        );
        assert_eq!(types(&r.release(None)), ["turn_start"]);
        assert!(!r.attached());
    }

    #[test]
    fn an_ack_of_an_earlier_viewer_changes_nothing() {
        let mut r = Relay::default();
        let old = r.attach().unwrap().id;
        r.release(None);
        let _new = r.attach().unwrap();
        take(&mut r, json!({"type": "earcon", "name": "x"}));
        r.ack(old, r.seq);
        assert_eq!(r.release(None).len(), 1);
    }

    #[test]
    fn a_closed_session_leaves_nothing_behind() {
        let mut r = Relay::default();
        turn(&mut r, "a", "One.");
        take(&mut r, json!({"type": "channel_close", "channel": "a"}));
        assert!(r.records.is_empty() && r.opens.is_empty() && r.turns.is_empty());
    }

    #[test]
    fn what_is_kept_is_bounded() {
        let mut r = Relay::default();
        turn(&mut r, "a", "One.");
        for _ in 0..MAX_RECORDS + 10 {
            take(
                &mut r,
                json!({"type": "stream", "channel": "a", "delta": "x"}),
            );
        }
        assert_eq!(r.records.len(), MAX_RECORDS);
        let big = "x".repeat(MAX_BYTES / 4);
        for _ in 0..6 {
            take(
                &mut r,
                json!({"type": "stream", "channel": "a", "delta": big}),
            );
        }
        assert!(r.bytes <= MAX_BYTES);
        for i in 0..MAX_OPENS + 5 {
            take(
                &mut r,
                json!({"type": "channel_open", "channel": i.to_string()}),
            );
        }
        assert_eq!(r.opens.len(), MAX_OPENS);
    }
}
