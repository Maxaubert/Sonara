//! The relay (protocol 1.19): `relay` and `relay_ack` of a viewer, and the
//! session messages that go to it instead of being carried out here. See
//! `crate::relay` for the bookkeeping and `crate::remote` for the viewer.
use super::*;
use crate::relay::{Took, TYPES};

/// Whether `kind` is a session message (`relay::RELAYED`).
pub(super) fn is_session(kind: &str) -> bool {
    crate::relay::RELAYED.contains(&kind)
}

impl Server {
    fn relay_state(&self) -> std::sync::MutexGuard<'_, crate::relay::Relay> {
        self.relay.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `relay` and `relay_ack`.
    pub(super) fn relay_message(
        &self,
        session: &mut Session,
        kind: &str,
        m: &Map<String, Value>,
    ) -> Handled {
        debug_assert!(TYPES.contains(&kind));
        if session.transport == Transport::Http {
            return Err(bad("the relay needs a TCP connection"));
        }
        if kind == "relay_ack" {
            let seq = m
                .get("seq")
                .and_then(Value::as_u64)
                .ok_or_else(|| bad("'seq' must be a non-negative integer"))?;
            if let Some(id) = session.relay {
                self.relay_state().ack(id, seq);
            }
            return Ok((Map::new(), After::Nothing));
        }
        self.enable(agent_ext::NAME)?;
        let _admitted = self.admit()?;
        let Some(a) = self.relay_state().attach() else {
            return Err(Failure::new(Code::Busy, "another viewer is attached"));
        };
        // The viewer reads the running turns from their start: what this
        // runtime holds of them goes. A finished reply is still read here.
        if let Some(agent) = self.agent.get() {
            for ch in &a.open {
                let _ = agent.forget(ch);
            }
        }
        session.relay = Some(a.id);
        self.note("relay: a viewer reads the sessions of this computer");
        let mut f = Map::new();
        f.insert("run".into(), json!(self.run));
        f.insert("open".into(), json!(a.open));
        Ok((f, After::Subscribe(a.rx)))
    }

    /// Pass a session message to the viewer (under the admission lock):
    /// the reply when it was, `None` when it is to be carried out here.
    pub(super) fn relayed(&self, kind: &str, m: &Map<String, Value>) -> Option<Handled> {
        let took = self.relay_state().take(kind, m);
        match took {
            Took::Local => return None,
            Took::Sent => {}
            Took::Lost => self.take_back(None),
        }
        let mut f = Map::new();
        f.insert("relayed".into(), json!(took == Took::Sent));
        match kind {
            "question_shown" => drop(f.insert("moved".into(), json!(false))),
            "stream" | "turn_start" | "turn_end" | "tool" => {
                drop(f.insert("stale".into(), json!(false)))
            }
            _ => {}
        }
        Some(Ok((f, After::Nothing)))
    }

    /// Carry out what the viewer did not (under the admission lock).
    fn take_back(&self, id: Option<u64>) {
        let back = {
            let mut r = self.relay_state();
            if !r.attached() {
                return;
            }
            r.release(id)
        };
        self.note(&format!(
            "relay: the viewer is gone; {} message(s) taken back",
            back.len()
        ));
        for m in back {
            let kind = m.get("type").and_then(Value::as_str).unwrap_or("");
            let _ = self.session_message(kind, &m);
        }
    }

    /// The connection of viewer `id` ended.
    pub fn relay_end(&self, id: u64) {
        // A runtime that exits reads nothing more.
        if let Ok(_admitted) = self.admit() {
            if self.exiting_now() {
                return;
            }
            self.take_back(Some(id));
        }
    }

    fn exiting_now(&self) -> bool {
        self.lifetime.exit_requested().is_some()
    }

    /// Keep the links to other computers (once per process).
    pub(crate) fn attach_remotes(&self, r: crate::remote::Remotes) {
        let _ = self.remotes.set(r);
    }

    pub fn remotes(&self) -> Option<&crate::remote::Remotes> {
        self.remotes.get()
    }

    /// The layers a hook's `hello` turns on.
    pub(crate) fn enable_for_remote(&self) -> Result<(), Failure> {
        self.enable(agent_ext::NAME)?;
        self.enable(system_ext::NAME)
    }

    /// An activity line for the support log.
    pub(crate) fn log_line(&self, line: &str) {
        self.note(line);
    }

    /// `set`/`get` of `remote_hosts`, a host setting, and `get` of
    /// `remote_status`.
    pub(super) fn remote_setting(&self, m: &Map<String, Value>, set: bool) -> Option<Handled> {
        use crate::remote::{hosts_of, HOSTS_KEY, STATUS_KEY};
        let key = opt_str(m, "key").ok().flatten()?;
        let value = match key {
            STATUS_KEY if set => return Some(Err(bad("'remote_status' is read-only"))),
            STATUS_KEY => self.remotes.get().map_or(json!([]), |r| r.status()),
            HOSTS_KEY if set => {
                let raw = m.get("value").unwrap_or(&Value::Null);
                match config::validate(HOSTS_KEY, raw) {
                    Ok(v) => {
                        if let Some(r) = self.remotes.get() {
                            r.set_hosts(&hosts_of(&v));
                        }
                        v
                    }
                    Err(e) => return Some(Err(bad(e))),
                }
            }
            HOSTS_KEY => self.store.value(HOSTS_KEY),
            _ => return None,
        };
        let mut f = Map::new();
        f.insert("key".into(), json!(key));
        f.insert("value".into(), value);
        Some(Ok((f, After::Nothing)))
    }

    /// Forget a session another computer sent: its turn goes on there.
    pub fn forget_remote(&self, channel: &str) {
        if let (Ok(_admitted), Some(a)) = (self.admit(), self.agent.get()) {
            let _ = a.forget(channel);
        }
    }
}
