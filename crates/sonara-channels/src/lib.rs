//! Sonara L2: channels. Several named sources (terminal tabs, chats) share
//! one L1 reader; each channel keeps its own batch and policy, and one
//! channel reads at a time.
//!
//! `Channels` wraps a `sonara_reader::ReaderHandle` and uses only its public
//! API. The pure rules live in `router` (see its module docs); this driver
//! carries them out:
//!
//! - Channel entries are held here and fed to the reader **one item at a
//!   time**, and only when the reader is idle: text spoken to the reader
//!   directly (protocol core `speak`) is read first. When the fed item ends
//!   (finished, skipped or failed), the next one is fed. So the item a
//!   channel fed is always the reader's current item. The channel's next
//!   entry is only synthesized ahead (`ReaderHandle::prepare`), so there is
//!   no gap between two entries.
//! - A switch between channels is announced by a short item (`"<label>."`,
//!   or `"<label>, reading again."` for a replay) fed before the new
//!   channel's first entry. `Config::announce` turns it off;
//!   `set_announce_texts` changes the texts (L3 keeps these, the chime
//!   comes first). A channel without a label is announced by the unnamed
//!   texts (`set_unnamed_announce_texts`; L3 says "Session changed.",
//!   #241) and, when none are set (the default), not at all.
//!   `set_announce_voice` reads them in a voice of their own.
//!   `on_announce` runs a hook right before an announcement is handed to
//!   the reader (L3 plays its session-change earcon there, so the chime
//!   comes first); it runs under the driver's lock and must not call back
//!   into `Channels`.
//! - `next_channel` and `speak` with `interrupt` cut the current item (the
//!   reader's `interrupt`); another channel's message cut that way is read
//!   again later. The cut only replaces the current item: text already
//!   queued in the reader (core `speak`) still plays before the new
//!   channel's message, right after the announcement. An item ended from
//!   outside (a core `speak` with `interrupt`, `skip`) counts as read: L2
//!   cannot tell it from a user skip. `Stop` without a channel flushes every channel,
//!   with a channel only that one; `stop_reading` (the flush hotkey, #228)
//!   flushes only the channel being read, `flush_with` also the other
//!   channels its caller names (L3's flush scope `all`). `Restart` while idle replays the engaged
//!   channel's batch (the Python plugin's Up key); before any channel was
//!   read, the focused one's, else the one written last (#243). An agent
//!   channel whose batch is empty (its only item was an answered decision)
//!   reads nothing: never the core's older last item. `read_from` (#283)
//!   is that replay from a given entry (or the top) whatever is being
//!   read: L3's question navigation and Up on a message with a question
//!   set use it, after `revise` put the question to read in the entry.
//! - `prioritize` puts a channel ahead of the others once the batch
//!   reading now is read, until it has nothing unread: L3 uses it so a
//!   decision goes before other waiting messages. It never cuts a message
//!   (#305; a replay the user started holds the floor too, router docs,
//!   #271).
//! - `set_muted` mutes one channel (its entries wait; muting the channel
//!   being read cuts its item) and `set_focus_only` reads only the focused
//!   channel automatically: L3 uses them for per-channel mute and the
//!   background speech policy (router docs). Text a host speaks into a
//!   channel (`speak`) is always read (it authorizes the channel); L3's
//!   own text goes through `add`, which the gates apply to.
//! - `add` and `store` write L3's text into an agent batch (router docs,
//!   #243): the batch grows over the whole message; `store` (Sonara is
//!   muted) keeps the text as read, so it is never fed automatically (no
//!   synthesis, no request) and a manual return reads it. `drop_decisions`
//!   takes the answered decisions out of a batch.
//! - A thread drains the reader's events; it holds the driver weakly and
//!   ends with the reader.
//! - `on_drop` (#219) reports every entry dropped unread (and an item cut
//!   while it was read) with the reason: `replaced` (policy `latest` or
//!   mode `replace`), the reason given to `control_because` (L3 passes
//!   `turn_start`, `answered`, `mute`, `stop`), `closed`, `muted`. The
//!   drops are collected under the driver's lock and reported right after
//!   it is released (#255), in order, on the thread that dropped them: the
//!   hook may call back into `Channels` and may do slow work (sonarad
//!   writes a log line).
//!
//! **Locks** (#255; the whole order is in docs/architecture.md): the
//! driver's lock (`state`) is taken after L3's (`rules`, `seen`) and before the
//! reader's worker: under it the driver calls the reader (`speak`,
//! `state`, `control`), which blocks on the reader's worker thread. The
//! reader never calls back into L2 on that thread (its events reach the
//! drain thread through a channel), so the order is
//! `rules > channels.state > reader`. `on_announce` runs under `state`
//! (it must come before the announcement is fed); L3's hook there takes
//! only locks below `state` (its earcon schedule and player, the reader).
pub mod router;

pub use router::{Channel, Entry, Feed, Origin, Policy, Resolved, Router};
pub use sonara_reader::{Control, ItemId, ItemVoice, QueueMode, ReaderHandle};

use sonara_reader::{Event, ItemPhase};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

/// Item tags remembered for `tag` (state events are rendered after the
/// fact, so a few recent items are kept).
const TAGS: usize = 256;

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Reader(#[from] sonara_reader::Error),
    #[error("no channel '{0}' is open")]
    UnknownChannel(String),
    #[error("a channel id must be a non-empty string")]
    EmptyChannel,
}

/// How switches are announced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Speak a short announcement on a channel switch.
    pub announce: bool,
    /// The announcement; `{label}` is the channel's label.
    pub announce_text: String,
    /// The announcement when the batch is read again from the top.
    pub replay_text: String,
    /// The announcement for a channel without a label; `None` skips it.
    pub unnamed_text: Option<String>,
    /// The replay announcement for a channel without a label.
    pub unnamed_replay_text: Option<String>,
    /// The voice announcements are read in; `None` is the voice in force.
    pub announce_voice: Option<ItemVoice>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            announce: true,
            announce_text: "{label}.".into(),
            replay_text: "{label}, reading again.".into(),
            unnamed_text: None,
            unnamed_replay_text: None,
            announce_voice: None,
        }
    }
}

/// A switch announcement about to be read (`Channels::on_announce`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Announced {
    pub channel: String,
    /// `None` for a channel without a label.
    pub label: Option<String>,
    /// The batch is read again from the top.
    pub replay: bool,
    /// A manual switch (`next_channel`, `restart` with a channel).
    pub manual: bool,
}

/// The hook of `Channels::on_announce`.
pub type AnnounceHook = Arc<dyn Fn(&Announced) + Send + Sync>;

/// Text dropped before it was heard (`Channels::on_drop`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dropped {
    pub channel: String,
    /// The channel entry.
    pub entry: u64,
    pub text: String,
    /// Why (module docs).
    pub reason: String,
    /// The reader item cut while it was being read, if the entry was.
    pub item: Option<ItemId>,
    /// What it is; `None` for a host's own text.
    pub origin: Option<Origin>,
}

/// The hook of `Channels::on_drop`.
pub type DropHook = Arc<dyn Fn(&Dropped) + Send + Sync>;

/// Which channel an item came from (`state.now_playing.channel`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub channel: String,
    pub host_tab: Option<String>,
    /// The item is a switch announcement.
    pub announcement: bool,
    /// The channel entry it reads (`None` for an announcement).
    pub entry: Option<u64>,
    /// What that entry is; `None` for a host's own text.
    pub origin: Option<Origin>,
}

/// The item this driver fed and is waiting for.
#[derive(Debug, Clone)]
struct InFlight {
    id: ItemId,
    channel: String,
    /// The entry it reads; `None` for an announcement.
    entry: Option<u64>,
    /// Its text (for `on_drop`: a replace can drop the entry from the
    /// batch while it is read).
    text: String,
    /// What it is (`Entry::origin`).
    origin: Option<Origin>,
}

struct State {
    router: Router,
    config: Config,
    on_announce: Option<AnnounceHook>,
    on_drop: Option<DropHook>,
    /// Drops waiting for the lock's release (`report`, `Locked`).
    dropped: RefCell<Vec<Dropped>>,
    in_flight: Option<InFlight>,
    /// The entry the reader was told to synthesize ahead (`prepare_next`).
    prepared: Option<Entry>,
    tags: VecDeque<(ItemId, Tag)>,
}

/// The driver's lock. Dropping it releases the lock first, then reports
/// the drops collected meanwhile to `on_drop` (module docs, #255).
struct Locked<'a> {
    guard: Option<MutexGuard<'a, State>>,
    reader: &'a ReaderHandle,
}

impl State {
    /// The entry fed next when the item in flight ends: the next unread one
    /// of its channel, which keeps the floor (#305).
    fn next_entry(&self) -> Option<&Entry> {
        let f = self.in_flight.as_ref()?;
        let c = self.router.channel(&f.channel)?;
        c.unread().next().filter(|_| !self.router.is_muted(&c.id))
    }

    /// Have the reader synthesize that entry ahead: only one item at a time
    /// is fed, so its own prefetch sees nothing after it.
    fn prepare_next(&mut self, reader: &ReaderHandle) {
        let next = self.next_entry();
        if next == self.prepared.as_ref() {
            return;
        }
        self.prepared = next.cloned();
        // A closed reader says so at the next call.
        let _ = reader.prepare(self.prepared.as_ref().map(|e| e.text.clone()));
    }
}

impl Deref for Locked<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.guard.as_ref().expect("held until dropped")
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.guard.as_mut().expect("held until dropped")
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        let Some(st) = self.guard.as_mut() else {
            return;
        };
        if !std::thread::panicking() {
            st.prepare_next(self.reader);
        }
        let dropped = st.dropped.take();
        let hook = st.on_drop.clone();
        drop(self.guard.take());
        // While a panic unwinds through the lock, a hook that panicked too
        // would abort the process: skip the reports and leave the lock
        // poisoned (`Inner::lock` recovers from that).
        if std::thread::panicking() {
            return;
        }
        if let Some(hook) = hook {
            for d in &dropped {
                hook(d);
            }
        }
    }
}

struct Inner {
    reader: ReaderHandle,
    state: Mutex<State>,
}

/// L2 over one reader. Clones share it.
#[derive(Clone)]
pub struct Channels {
    inner: Arc<Inner>,
}

/// What `stop_reading` stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flushed {
    /// The channel being read, flushed.
    Channel(String),
    /// A switch announcement was playing: it was skipped with the unread
    /// entries of the channel it announces (named), as that channel's
    /// flush; the next channel is read as usual.
    Announcement(String),
    /// An item spoken to the reader directly, skipped.
    Direct,
    /// Nothing was being read.
    Nothing,
}

/// What `back` did (#299).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Back {
    /// The previous chunk of the item being read, in the named channel.
    Chunk(String),
    /// The previous entry of the named channel's batch.
    Entry(String),
    /// The named channel's first section again: nothing comes before it.
    First(String),
    /// No channel entry was being read: `control(Restart, None)` (the
    /// engaged channel's message again while idle).
    Replay,
}

/// What `forward` did (#307).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Forward {
    /// The next chunk of the item being read, in the named channel.
    Chunk(String),
    /// The next entry of the named channel's batch.
    Entry(String),
    /// The named channel's last section is being read: nothing changed.
    End(String),
    /// No channel entry was being read: nothing changed.
    Nothing,
}

/// What `flush_with` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlushReport {
    /// What was being read, and what happened to it.
    pub flushed: Flushed,
    /// The other channels whose unread entries were dropped too, in
    /// opening order.
    pub others: Vec<String>,
}

/// What `speak` did with the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Spoken {
    /// The reader item reading it, when it was fed at once; `None` while
    /// it waits in its channel (behind other entries or an announcement).
    pub item_id: Option<ItemId>,
    /// Unread entries of the channel that were dropped for it.
    pub dropped: usize,
    /// The channel entry holding the text.
    pub entry: u64,
}

/// How L3's text is pushed (`add_with`, `store`).
#[derive(Debug, Clone)]
struct Agent {
    origin: Origin,
    decision: bool,
    heard: bool,
}

fn check(channel: &str) -> Result<()> {
    if channel.is_empty() {
        Err(Error::EmptyChannel)
    } else {
        Ok(())
    }
}

impl Channels {
    /// Start L2 on `reader`.
    pub fn new(reader: ReaderHandle, config: Config) -> Result<Channels> {
        let events = reader.subscribe()?;
        let inner = Arc::new(Inner {
            reader,
            state: Mutex::new(State {
                router: Router::new(),
                config,
                on_announce: None,
                on_drop: None,
                dropped: RefCell::new(Vec::new()),
                in_flight: None,
                prepared: None,
                tags: VecDeque::new(),
            }),
        });
        let weak: Weak<Inner> = Arc::downgrade(&inner);
        std::thread::Builder::new()
            .name("sonara-channels".into())
            .spawn(move || {
                while let Ok(e) = events.recv() {
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    if let Event::Item { item_id, phase } = e {
                        if phase != ItemPhase::Started {
                            inner.item_ended(item_id);
                        }
                    }
                }
            })
            .map_err(|e| sonara_reader::Error::Start(e.to_string()))?;
        Ok(Channels { inner })
    }

    /// The reader underneath (for core requests).
    pub fn reader(&self) -> &ReaderHandle {
        &self.inner.reader
    }

    fn lock(&self) -> Locked<'_> {
        self.inner.lock()
    }

    /// Open a channel, or update an open one (its entries stay). `policy`
    /// `None` keeps the current one (`latest` for a new channel). Returns
    /// true when it was created.
    pub fn open(
        &self,
        channel: &str,
        label: Option<String>,
        host_tab: Option<String>,
        policy: Option<Policy>,
    ) -> Result<bool> {
        check(channel)?;
        Ok(self.lock().router.open(channel, label, host_tab, policy))
    }

    /// Close a channel. If it is being read, its item is cut and the next
    /// channel's text follows (paused, if the user had paused).
    pub fn close(&self, channel: &str) -> Result<()> {
        let mut st = self.lock();
        let unread = unread(&st, channel);
        let cut = cut_entry(&st, channel);
        if !st.router.close(channel) {
            return Err(Error::UnknownChannel(channel.to_string()));
        }
        report(&st, channel, unread, "closed", None);
        if let Some((item, e)) =
            cut.filter(|_| st.in_flight.as_ref().is_some_and(|f| f.channel == channel))
        {
            report(&st, channel, vec![e], "closed", Some(item));
        }
        self.inner.cut_and_go_on(&mut st, channel, None)?;
        self.inner.pump(&mut st)
    }

    /// Give a channel the label `label` if it has none yet (a channel its
    /// first text opened, #241). Returns true when it was set.
    pub fn label_if_missing(&self, channel: &str, label: &str) -> Result<bool> {
        check(channel)?;
        let mut st = self.lock();
        if st.router.channel(channel).is_none() {
            return Err(Error::UnknownChannel(channel.to_string()));
        }
        Ok(st.router.label_if_missing(channel, label))
    }

    /// Put a channel in front: it is read next once the channel reading now
    /// has drained its batch.
    pub fn focus(&self, channel: &str) -> Result<()> {
        let mut st = self.lock();
        if !st.router.focus(channel) {
            return Err(Error::UnknownChannel(channel.to_string()));
        }
        self.inner.pump(&mut st)
    }

    /// Read `channel` before the other channels once the batch reading now
    /// is read (it never cuts a message, #305), until its unread entries
    /// are read. L3 uses it so a decision goes before other messages.
    pub fn prioritize(&self, channel: &str) -> Result<()> {
        let mut st = self.lock();
        if !st.router.prioritize(channel) {
            return Err(Error::UnknownChannel(channel.to_string()));
        }
        self.inner.pump(&mut st)
    }

    /// Add `text` to `channel` (opened with the defaults if needed).
    /// `mode` overrides the channel's policy for this text (`Replace` drops
    /// its unread entries). `interrupt` reads it now: it cuts the current
    /// item and takes the floor for this channel. A host's text is read
    /// whatever the focus-only gate (the channel is authorized); a muted
    /// channel still holds it.
    pub fn speak(
        &self,
        channel: &str,
        text: &str,
        mode: Option<QueueMode>,
        interrupt: bool,
        label: Option<String>,
    ) -> Result<Spoken> {
        self.push(channel, text, mode, interrupt, label, None)
    }

    /// Append `text` to `channel` (opened with the defaults if needed)
    /// under the gates, as L3's prose. A channel the focus-only
    /// gate holds back keeps it until it is focused or authorized. The
    /// text joins the channel's agent batch (router docs, #243).
    pub fn add(&self, channel: &str, text: &str) -> Result<Spoken> {
        let origin = Origin {
            kind: "prose",
            source: "add".into(),
        };
        self.add_with(channel, text, origin, false)
    }

    /// `add` for text of any `origin`, with `decision` marking the entry as
    /// a decision (it leaves the batch with `drop_decisions`).
    pub fn add_with(
        &self,
        channel: &str,
        text: &str,
        origin: Origin,
        decision: bool,
    ) -> Result<Spoken> {
        let agent = Agent {
            origin,
            decision,
            heard: false,
        };
        self.push(
            channel,
            text,
            Some(QueueMode::Append),
            false,
            None,
            Some(agent),
        )
    }

    /// Store L3's `text` in `channel`'s agent batch without reading it
    /// (Sonara is muted, #243): the entry counts as read, so nothing is fed
    /// and nothing is synthesized, now or on unmute; `next_channel` or a
    /// restart reads the batch with it. When the channel has unread
    /// entries (a replay in progress) it is appended unread instead.
    pub fn store(
        &self,
        channel: &str,
        text: &str,
        origin: Origin,
        decision: bool,
    ) -> Result<Spoken> {
        let agent = Agent {
            origin,
            decision,
            heard: true,
        };
        self.push(
            channel,
            text,
            Some(QueueMode::Append),
            false,
            None,
            Some(agent),
        )
    }

    /// End `channel`'s agent batch (`Router::end_batch`): L3's next text
    /// starts a new one. An unknown channel is a no-op.
    pub fn end_batch(&self, channel: &str) {
        self.lock().router.end_batch(channel);
    }

    /// Take the decision entries `which` names out of `channel`'s batch:
    /// they were answered, so a replay does not read them (#243). Unread
    /// ones (only `Resolved::All` takes them) are reported to `on_drop`
    /// with reason `answered`. Returns how many were removed; an unknown
    /// channel removes none.
    pub fn drop_decisions(&self, channel: &str, which: Resolved) -> usize {
        let mut st = self.lock();
        let before = st.router.channel(channel).map_or(0, |c| c.entries().len());
        let unread = st.router.drop_decisions(channel, which);
        let after = st.router.channel(channel).map_or(0, |c| c.entries().len());
        report(&st, channel, unread, "answered", None);
        before - after
    }

    fn push(
        &self,
        channel: &str,
        text: &str,
        mode: Option<QueueMode>,
        interrupt: bool,
        label: Option<String>,
        agent: Option<Agent>,
    ) -> Result<Spoken> {
        // A host's text is read whatever the focus-only gate.
        let authorize = agent.is_none();
        check(channel)?;
        let mut st = self.lock();
        if st.router.channel(channel).is_none() {
            st.router.open(channel, None, None, None);
        }
        let replace = match mode {
            Some(QueueMode::Replace) => true,
            Some(QueueMode::Append) => false,
            None => st.router.channel(channel).map(|c| c.policy) == Some(Policy::Latest),
        };
        let before = st.router.channel(channel).map_or(0, Channel::pending);
        if replace {
            let why = if mode == Some(QueueMode::Replace) {
                "replaced by newer text (mode replace)"
            } else {
                "replaced by newer text (policy latest)"
            };
            report(&st, channel, unread(&st, channel), why, None);
        }
        let entry = match &agent {
            Some(a) => st.router.append(channel, text, a.decision, a.heard),
            None => st
                .router
                .push_with(channel, text, label, replace, interrupt),
        }
        .ok_or_else(|| Error::UnknownChannel(channel.to_string()))?;
        if let Some(a) = agent {
            st.router.set_origin(channel, entry, a.origin);
        }
        if authorize {
            st.router.authorize(channel);
        }
        let dropped = if replace { before } else { 0 };
        // A muted channel is never read: its interrupt cuts nothing, the
        // entry waits like any other.
        let fed = if interrupt && !st.router.is_muted(channel) {
            // Another channel's message cut here was not heard: it is read
            // again once this channel's batch drains (as for next_channel).
            let cut = st.in_flight.take();
            if let Some(cut) = &cut {
                if let (Some(e), true) = (cut.entry, cut.channel != channel) {
                    st.router.rewind(&cut.channel, e);
                }
            }
            st.router.take_floor(channel);
            let fed = self.inner.feed(&mut st, true)?;
            if fed.is_none() && cut.is_some() {
                self.inner.reader.control(Control::Skip)?;
            }
            fed
        } else {
            self.inner.pump_fed(&mut st)?
        };
        let item_id = fed.filter(|f| f.entry == Some(entry)).map(|f| f.id);
        Ok(Spoken {
            item_id,
            dropped,
            entry,
        })
    }

    /// Mute or unmute a channel (open or not: a channel opened later starts
    /// muted). Its entries wait while it is muted; muting the channel being
    /// read cuts its item.
    pub fn set_muted(&self, channel: &str, muted: bool) -> Result<()> {
        check(channel)?;
        let mut st = self.lock();
        st.router.set_muted(channel, muted);
        if muted {
            self.inner.cut_and_go_on(&mut st, channel, Some("muted"))?;
        }
        self.inner.pump(&mut st)
    }

    pub fn is_muted(&self, channel: &str) -> bool {
        self.lock().router.is_muted(channel)
    }

    /// Read only the focused channel automatically (router docs).
    pub fn set_focus_only(&self, on: bool) -> Result<()> {
        let mut st = self.lock();
        st.router.set_focus_only(on);
        self.inner.pump(&mut st)
    }

    pub fn focus_only(&self) -> bool {
        self.lock().router.focus_only()
    }

    /// Let `channel` past the focus-only gate until it has nothing unread
    /// (a summary delivery). False if it is not open.
    pub fn authorize(&self, channel: &str) -> Result<bool> {
        let mut st = self.lock();
        let ok = st.router.authorize(channel);
        self.inner.pump(&mut st)?;
        Ok(ok)
    }

    /// A playback control. Without a channel it acts on the reader, except
    /// `Stop` (also flushes every channel) and `Restart` (replays the batch
    /// being read from the top, #299, or while idle the engaged channel's). With a channel: `Stop` flushes that
    /// channel (cutting its item if it is being read), `Restart` replays it
    /// (switching to it), and other actions apply only while it is being
    /// read.
    pub fn control(&self, c: Control, channel: Option<&str>) -> Result<()> {
        self.control_because(c, channel, "stop")
    }

    /// `control`, with the reason a `Stop` drops text reported to
    /// `on_drop` (module docs).
    pub fn control_because(&self, c: Control, channel: Option<&str>, reason: &str) -> Result<()> {
        let mut st = self.lock();
        let reader = &self.inner.reader;
        let Some(ch) = channel else {
            return match c {
                Control::Stop => {
                    let ids: Vec<String> =
                        st.router.channels().iter().map(|c| c.id.clone()).collect();
                    for id in ids {
                        report(&st, &id, unread(&st, &id), reason, None);
                    }
                    if let Some(f) = st.in_flight.clone() {
                        if let Some((item, e)) = cut_entry(&st, &f.channel) {
                            report(&st, &f.channel, vec![e], reason, Some(item));
                        }
                    }
                    st.router.flush(None);
                    st.router.done();
                    st.in_flight = None;
                    Ok(reader.control(Control::Stop)?)
                }
                // Up while a channel is read: its whole message again, not
                // only the item playing (#299: with a sentence-mode engine
                // that is one sentence).
                Control::Restart if st.in_flight.is_some() => {
                    let f = st.in_flight.clone().expect("checked");
                    self.inner.read_from(&mut st, &f.channel, None).map(|_| ())
                }
                Control::Restart if reader.state()?.now_playing.is_none() => {
                    // No channel read yet (everything came while muted,
                    // #243): the focused one, else the one written last.
                    let engaged = st
                        .router
                        .engaged()
                        .or(st.router.focused())
                        .map(str::to_string)
                        .or_else(|| st.router.written_last());
                    match engaged {
                        Some(e) if st.router.replay(&e) => self.inner.pump(&mut st),
                        // An agent session whose latest message is empty
                        // (its only item was an answered decision): Up
                        // reads nothing, never the core's older item.
                        Some(e) if st.router.is_agent(&e) => Ok(()),
                        // Muted: nothing is read, not the older item either.
                        Some(e) if st.router.is_muted(&e) => Ok(()),
                        _ => Ok(reader.control(Control::Restart)?),
                    }
                }
                other => self.inner.reader_control(&mut st, other),
            };
        };
        if st.router.channel(ch).is_none() {
            return Err(Error::UnknownChannel(ch.to_string()));
        }
        let reading = st.in_flight.as_ref().is_some_and(|f| f.channel == ch);
        match c {
            Control::Stop => {
                report(&st, ch, unread(&st, ch), reason, None);
                st.router.flush(Some(ch));
                self.inner.cut_if(&mut st, ch, Some(reason))?;
                self.inner.pump(&mut st)
            }
            Control::Restart if reading => Ok(reader.control(Control::Restart)?),
            Control::Restart => {
                if !st.router.replay(ch) {
                    return Ok(());
                }
                let cut = st.in_flight.take();
                if let Some(cut) = cut {
                    if let Some(entry) = cut.entry {
                        st.router.rewind(&cut.channel, entry);
                    }
                }
                let fed = self.inner.feed(&mut st, true)?;
                if fed.is_none() && reader.state()?.now_playing.is_some() {
                    reader.control(Control::Skip)?;
                }
                Ok(())
            }
            other if reading => self.inner.reader_control(&mut st, other),
            _ => Ok(()),
        }
    }

    /// Replace the text of `channel`'s entry `entry` in place
    /// (`Router::revise`, #283). False if there is no such channel or
    /// entry. The item reading it, if any, keeps its old text: `read_from`
    /// reads the new one.
    pub fn revise(&self, channel: &str, entry: u64, text: &str) -> bool {
        self.lock().router.revise(channel, entry, text)
    }

    /// Set `channel`'s batch entry `entry` aside, or back
    /// (`Router::set_aside`, #323). False if there is no such channel or
    /// entry.
    pub fn set_aside(&self, channel: &str, entry: u64, aside: bool) -> bool {
        self.lock().router.set_aside(channel, entry, aside)
    }

    /// Read `channel` now from its batch entry `entry` (`None`: from the
    /// top), whatever is being read (#283, L3's question navigation and Up
    /// on a message with a question set): the replay holds the floor
    /// (`Router::replay_from`, #271), the item in flight is cut, and
    /// another channel's cut entry is read again later (as for
    /// `next_channel`). A cut item is a user jump, not a drop: nothing goes
    /// to `on_drop`. False (nothing done) if there is no such channel,
    /// entry or batch, or the channel is muted.
    pub fn read_from(&self, channel: &str, entry: Option<u64>) -> Result<bool> {
        let mut st = self.lock();
        self.inner.read_from(&mut st, channel, entry)
    }

    /// Back one section (#299, a tap on Up): while a channel's entry is
    /// read, its item's previous chunk (a code line, a part of a long
    /// item), else the batch's previous entry not set aside (a sentence in
    /// send mode `sentence`), else that first section again (an entry no
    /// longer in the batch: the batch from the top); the rest of the batch
    /// follows as usual. A step is not a replay (`Router::step_to`). While no
    /// channel entry is read (idle, an
    /// announcement, text spoken to the reader directly) it is
    /// `control(Restart, None)`.
    pub fn back(&self) -> Result<Back> {
        let mut st = self.lock();
        let reader = &self.inner.reader;
        let Some((f, entry)) = st.in_flight.clone().and_then(|f| f.entry.map(|e| (f, e))) else {
            drop(st);
            self.control(Control::Restart, None)?;
            return Ok(Back::Replay);
        };
        // An item fed a moment ago (two quick taps) may not have started
        // yet: only its own chunk counts.
        let chunk = reader
            .state()?
            .now_playing
            .filter(|n| n.item_id == f.id)
            .map_or(0, |n| n.chunk);
        if chunk > 0 {
            reader.control(Control::Previous)?;
            return Ok(Back::Chunk(f.channel));
        }
        // `Some(previous)` while the entry is in the batch. Entries set
        // aside (#323) are passed over.
        let found = st.router.channel(&f.channel).and_then(|c| {
            let at = c.entries().iter().position(|e| e.id == entry)?;
            let before = c.entries()[..at].iter().rev();
            Some(before.map(|e| e.id).find(|e| !c.is_aside(*e)))
        });
        let previous = match found {
            Some(previous) => previous,
            None => {
                // The entry left the batch while it was read (a policy
                // latest push replaced it, an answered decision went): the
                // batch from the top, else that item again.
                if !self.inner.read_from(&mut st, &f.channel, None)? {
                    reader.control(Control::Restart)?;
                }
                return Ok(Back::First(f.channel));
            }
        };
        // The entry itself was set aside while it was read: the router
        // would pass over it, so the reader starts its item again.
        let aside = st
            .router
            .channel(&f.channel)
            .is_some_and(|c| c.is_aside(entry));
        if (previous.is_none() && aside)
            || !self
                .inner
                .step_to(&mut st, &f.channel, previous.unwrap_or(entry))?
        {
            reader.control(Control::Restart)?;
            return Ok(Back::First(f.channel));
        }
        Ok(match previous {
            Some(_) => Back::Entry(f.channel),
            None => Back::First(f.channel),
        })
    }

    /// On one section (#307, a tap on Right): while a channel's entry is
    /// read, its item's next chunk, else the batch's next entry not set
    /// aside; on the last section nothing changes (`Forward::End`), and
    /// while no channel entry is read neither (`Forward::Nothing`).
    pub fn forward(&self) -> Result<Forward> {
        let mut st = self.lock();
        let reader = &self.inner.reader;
        let Some((f, entry)) = st.in_flight.clone().and_then(|f| f.entry.map(|e| (f, e))) else {
            return Ok(Forward::Nothing);
        };
        // As for `back`: only the in-flight item's own chunk counts.
        if let Some(n) = reader.state()?.now_playing.filter(|n| n.item_id == f.id) {
            if n.chunk + 1 < n.chunks {
                reader.control(Control::Next)?;
                return Ok(Forward::Chunk(f.channel));
            }
        }
        let next = st.router.channel(&f.channel).and_then(|c| {
            // An entry that left the batch while it was read: the next
            // unread one.
            let at = match c.entries().iter().position(|e| e.id == entry) {
                Some(at) => at + 1,
                None => c.cursor(),
            };
            // Entries set aside (#323) are passed over.
            let after = c.entries().iter().skip(at);
            after.map(|e| e.id).find(|e| !c.is_aside(*e))
        });
        let Some(next) = next else {
            return Ok(Forward::End(f.channel));
        };
        if !self.inner.step_to(&mut st, &f.channel, next)? {
            return Ok(Forward::End(f.channel));
        }
        Ok(Forward::Entry(f.channel))
    }

    /// The in-flight entry: its channel and entry id (not an announcement,
    /// not text spoken to the reader directly).
    pub fn reading(&self) -> Option<(String, u64)> {
        let st = self.lock();
        let f = st.in_flight.as_ref()?;
        Some((f.channel.clone(), f.entry?))
    }

    /// The channel whose batch got the newest entry (`Restart` before any
    /// channel was read, #243).
    pub fn written_last(&self) -> Option<String> {
        self.lock().router.written_last()
    }

    /// The flush hotkey (#228): stop only what is being read now. When a
    /// channel's item is in flight (playing or paused) that channel is
    /// flushed as `control(Stop, channel)` (its unread entries skipped,
    /// reported to `on_drop` with `reason`, its item cut) and the next
    /// channel is read as usual; other channels keep everything. A switch
    /// announcement in flight is skipped with the channel it names
    /// (`Flushed::Announcement`, owner 2026-10-25). Text spoken to the
    /// reader directly is skipped one item at a time. Idle, nothing
    /// changes. A paused reader is un-paused, as `Stop` does.
    pub fn stop_reading(&self, reason: &str) -> Result<Flushed> {
        self.stop_reading_with(reason, |_| {})
    }

    /// `stop_reading`, running `before` with the channel to flush right
    /// before its drops are reported (so a log names the flush first). Like
    /// `on_drop` it runs once the lock is released (#255).
    pub fn stop_reading_with(&self, reason: &str, before: impl FnMut(&str)) -> Result<Flushed> {
        Ok(self.flush_with(reason, before, |_| false)?.flushed)
    }

    /// `stop_reading`, then every other channel `also` names (flush scope
    /// `all`, #228) is flushed too: its unread entries are dropped and
    /// reported with `reason`. That happens whatever was being read, also
    /// while idle (entries a muted channel or the focus-only gate holds),
    /// and also for the channel a skipped announcement named. `before`
    /// runs with each channel flushed, before its drops are reported (for
    /// another channel only when it had unread entries). `also` runs under
    /// the channels' lock and must not call back into them; `before` and
    /// the drops run in order once the lock is released (#255).
    pub fn flush_with(
        &self,
        reason: &str,
        mut before: impl FnMut(&str),
        also: impl Fn(&str) -> bool,
    ) -> Result<FlushReport> {
        // Each `before` is noted with the number of drops reported ahead of
        // it, and replayed among them after the release.
        let mut marks: Vec<(usize, String)> = Vec::new();
        let mut st = self.lock();
        let result = self.flush_locked(&mut st, reason, &mut marks, also);
        let dropped = st.dropped.take();
        let hook = st.on_drop.clone();
        drop(st);
        let mut marks = marks.into_iter().peekable();
        for (i, d) in dropped.iter().enumerate() {
            while let Some((_, ch)) = marks.next_if(|(at, _)| *at <= i) {
                before(&ch);
            }
            if let Some(hook) = &hook {
                hook(d);
            }
        }
        for (_, ch) in marks {
            before(&ch);
        }
        result
    }

    fn flush_locked(
        &self,
        st: &mut State,
        reason: &str,
        marks: &mut Vec<(usize, String)>,
        also: impl Fn(&str) -> bool,
    ) -> Result<FlushReport> {
        let mut before =
            |st: &State, ch: &str| marks.push((st.dropped.borrow().len(), ch.to_string()));
        let reader = &self.inner.reader;
        let target = st
            .in_flight
            .as_ref()
            .map(|f| (f.channel.clone(), f.entry.is_none()));
        let flushed = if let Some((ch, true)) = target {
            // The announced session goes with its announcement (owner
            // 2026-10-25): its unread entries are skipped too.
            before(st, &ch);
            report(st, &ch, unread(st, &ch), reason, None);
            st.router.flush(Some(&ch));
            st.in_flight = None;
            st.router.done();
            reader.control(Control::Skip)?;
            Flushed::Announcement(ch)
        } else if let Some((ch, false)) = target {
            before(st, &ch);
            report(st, &ch, unread(st, &ch), reason, None);
            st.router.flush(Some(&ch));
            self.inner.cut_if(st, &ch, Some(reason))?;
            Flushed::Channel(ch)
        } else if reader.state()?.now_playing.is_some() {
            reader.control(Control::Skip)?;
            Flushed::Direct
        } else {
            Flushed::Nothing
        };
        let mut others = Vec::new();
        let ids: Vec<String> = st.router.channels().iter().map(|c| c.id.clone()).collect();
        for id in ids {
            if flushed == Flushed::Channel(id.clone())
                || flushed == Flushed::Announcement(id.clone())
                || !also(&id)
            {
                continue;
            }
            let entries = unread(st, &id);
            if entries.is_empty() {
                continue;
            }
            before(st, &id);
            report(st, &id, entries, reason, None);
            st.router.flush(Some(&id));
            others.push(id);
        }
        if flushed == Flushed::Nothing {
            return Ok(FlushReport { flushed, others });
        }
        if reader.state()?.paused {
            reader.control(Control::Play)?;
        }
        self.inner.pump(st)?;
        Ok(FlushReport { flushed, others })
    }

    /// Switch to the next channel now (the Python plugin's next-session
    /// key): cut the current item, announce the target and read it.
    /// Returns the target, or `None` when no channel is open.
    pub fn next_channel(&self) -> Result<Option<String>> {
        let mut st = self.lock();
        let Some((target, _replay)) = st.router.next_channel() else {
            return Ok(None);
        };
        let cut = st.in_flight.take();
        if let Some(cut) = &cut {
            if let (Some(entry), true) = (cut.entry, cut.channel != target) {
                st.router.rewind(&cut.channel, entry);
            }
        }
        let fed = self.inner.feed(&mut st, true)?;
        if fed.is_none() && cut.is_some() {
            self.inner.reader.control(Control::Skip)?;
        }
        Ok(Some(target))
    }

    /// Turn switch announcements on or off.
    pub fn set_announce(&self, on: bool) {
        self.lock().config.announce = on;
    }

    pub fn announce(&self) -> bool {
        self.lock().config.announce
    }

    /// The voice switch announcements are read in (`None`: the voice in
    /// force; one the registry does not offer reads in it too).
    pub fn set_announce_voice(&self, voice: Option<ItemVoice>) {
        self.lock().config.announce_voice = voice;
    }

    pub fn announce_voice(&self) -> Option<ItemVoice> {
        self.lock().config.announce_voice.clone()
    }

    /// Replace the announcement texts (`{label}` is the channel's label):
    /// `text` for a switch, `replay` for a batch read again from the top.
    pub fn set_announce_texts(&self, text: &str, replay: &str) {
        let mut st = self.lock();
        st.config.announce_text = text.to_string();
        st.config.replay_text = replay.to_string();
    }

    /// Whether a switch to `channel` is announced (announcements on, and a
    /// label or an unnamed text, #241).
    pub fn announces(&self, channel: &str) -> bool {
        let st = self.lock();
        let named = st
            .router
            .channel(channel)
            .is_some_and(|c| c.label.as_deref().is_some_and(|l| !l.is_empty()));
        st.config.announce && (named || st.config.unnamed_text.is_some())
    }

    /// The announcement texts for a channel without a label; `None` (the
    /// default) does not announce such a channel.
    pub fn set_unnamed_announce_texts(&self, text: Option<&str>, replay: Option<&str>) {
        let mut st = self.lock();
        st.config.unnamed_text = text.map(str::to_string);
        st.config.unnamed_replay_text = replay.map(str::to_string);
    }

    /// Run `hook` right before each spoken switch announcement is handed
    /// to the reader (`None` removes it). It runs under the driver's lock:
    /// it must not call back into `Channels`.
    pub fn on_announce(&self, hook: Option<AnnounceHook>) {
        self.lock().on_announce = hook;
    }

    /// Report every entry dropped unread from now on to `hook` (`None`
    /// removes it): module docs. It runs under the driver's lock.
    pub fn on_drop(&self, hook: Option<DropHook>) {
        self.lock().on_drop = hook;
    }

    /// The channel an item came from, if a channel fed it (recent items).
    pub fn tag(&self, item: ItemId) -> Option<Tag> {
        let st = self.lock();
        st.tags
            .iter()
            .rev()
            .find(|(id, _)| *id == item)
            .map(|(_, t)| t.clone())
    }

    /// Unread entries over all channels.
    pub fn pending(&self) -> usize {
        self.lock().router.pending()
    }

    /// Nothing fed and waiting, and nothing a channel would feed now.
    pub fn is_idle(&self) -> bool {
        let mut st = self.lock();
        st.in_flight.is_none() && !st.router.has_work()
    }

    /// A channel's entry is being read (not an announcement, not text
    /// spoken to the reader directly): `back` steps inside its batch.
    pub fn reading_entry(&self) -> bool {
        self.lock()
            .in_flight
            .as_ref()
            .is_some_and(|f| f.entry.is_some())
    }

    /// The channel reading now, else the one that read last.
    pub fn engaged(&self) -> Option<String> {
        self.lock().router.engaged().map(str::to_string)
    }

    /// The focused channel.
    pub fn focused(&self) -> Option<String> {
        self.lock().router.focused().map(str::to_string)
    }

    /// A copy of a channel (label, policy, batch and cursor).
    pub fn channel(&self, channel: &str) -> Option<Channel> {
        self.lock().router.channel(channel).cloned()
    }

    /// Open channel ids, in opening order.
    pub fn channel_ids(&self) -> Vec<String> {
        self.lock()
            .router
            .channels()
            .iter()
            .map(|c| c.id.clone())
            .collect()
    }
}

/// The unread entries of `channel`.
fn unread(st: &State, channel: &str) -> Vec<Entry> {
    st.router
        .channel(channel)
        .map(|c| c.unread().cloned().collect())
        .unwrap_or_default()
}

/// The item in flight for `channel` and the entry it reads.
fn cut_entry(st: &State, channel: &str) -> Option<(ItemId, Entry)> {
    let f = st.in_flight.as_ref().filter(|f| f.channel == channel)?;
    let e = Entry {
        id: f.entry?,
        text: f.text.clone(),
        label: None,
        origin: f.origin.clone(),
    };
    Some((f.id, e))
}

/// Tell `on_drop` about `entries` of `channel` once the lock is released
/// (`Locked`).
fn report(st: &State, channel: &str, entries: Vec<Entry>, reason: &str, item: Option<ItemId>) {
    if st.on_drop.is_none() {
        return;
    }
    let mut dropped = st.dropped.borrow_mut();
    for e in entries {
        dropped.push(Dropped {
            channel: channel.to_string(),
            entry: e.id,
            text: e.text,
            reason: reason.to_string(),
            item,
            origin: e.origin,
        });
    }
}

impl Inner {
    /// `Channels::read_from` under the lock.
    fn read_from(&self, st: &mut State, channel: &str, entry: Option<u64>) -> Result<bool> {
        if !st.router.replay_from(channel, entry) {
            return Ok(false);
        }
        self.cut_and_feed(st, channel)
    }

    /// `read_from` for `back` and `forward`: a step, not a replay
    /// (`Router::step_to`).
    fn step_to(&self, st: &mut State, channel: &str, entry: u64) -> Result<bool> {
        if !st.router.step_to(channel, entry) {
            return Ok(false);
        }
        self.cut_and_feed(st, channel)
    }

    /// Cut the item in flight for `channel`, whose cursor was just set, and
    /// feed it.
    fn cut_and_feed(&self, st: &mut State, channel: &str) -> Result<bool> {
        if let Some(cut) = st.in_flight.take() {
            // The channel's own cut entry is not stepped back over: its
            // cursor was just set.
            if let (Some(e), true) = (cut.entry, cut.channel != channel) {
                st.router.rewind(&cut.channel, e);
            }
        }
        let fed = self.feed(st, true)?;
        if fed.is_none() && self.reader.state()?.now_playing.is_some() {
            self.reader.control(Control::Skip)?;
        }
        Ok(true)
    }

    fn lock(&self) -> Locked<'_> {
        // A panic under the lock already failed a test; keep serving.
        Locked {
            guard: Some(self.state.lock().unwrap_or_else(|e| e.into_inner())),
            reader: &self.reader,
        }
    }

    /// The reader ended an item: if it was ours, feed the next one.
    fn item_ended(&self, id: ItemId) {
        let mut st = self.lock();
        if st.in_flight.as_ref().is_some_and(|f| f.id == id) {
            st.in_flight = None;
            st.router.done();
        }
        let _ = self.pump(&mut st);
    }

    fn pump(&self, st: &mut State) -> Result<()> {
        self.pump_fed(st).map(|_| ())
    }

    /// Feed the next item if nothing is in flight and the reader is idle.
    fn pump_fed(&self, st: &mut State) -> Result<Option<InFlight>> {
        if st.in_flight.is_some() {
            return Ok(None);
        }
        let s = self.reader.state()?;
        if s.now_playing.is_some() || s.queued > 0 {
            return Ok(None);
        }
        self.feed(st, false)
    }

    /// Feed the router's next item; with `interrupt` it cuts the reader's
    /// current item.
    fn feed(&self, st: &mut State, interrupt: bool) -> Result<Option<InFlight>> {
        loop {
            let Some(feed) = st.router.next_feed() else {
                return Ok(None);
            };
            let (channel, entry, origin, text, label, voice) = match feed {
                Feed::Announce {
                    channel,
                    label,
                    replay,
                    manual,
                } => {
                    if !st.config.announce {
                        continue;
                    }
                    let text = match (&label, replay) {
                        (Some(l), false) => st.config.announce_text.replace("{label}", l),
                        (Some(l), true) => st.config.replay_text.replace("{label}", l),
                        (None, false) => match &st.config.unnamed_text {
                            Some(t) => t.clone(),
                            None => continue,
                        },
                        (None, true) => match &st.config.unnamed_replay_text {
                            Some(t) => t.clone(),
                            None => continue,
                        },
                    };
                    if let Some(hook) = &st.on_announce {
                        hook(&Announced {
                            channel: channel.clone(),
                            label: label.clone(),
                            replay,
                            manual,
                        });
                    }
                    let voice = st.config.announce_voice.clone();
                    (channel, None, None, text, label, voice)
                }
                Feed::Entry { channel, entry } => {
                    let label = entry
                        .label
                        .clone()
                        .or_else(|| st.router.channel(&channel).and_then(|c| c.label.clone()));
                    (
                        channel,
                        Some(entry.id),
                        entry.origin,
                        entry.text,
                        label,
                        None,
                    )
                }
            };
            let host_tab = st.router.channel(&channel).and_then(|c| c.host_tab.clone());
            let id = self
                .reader
                .speak_as(&text, QueueMode::Append, interrupt, label, voice)?;
            if interrupt {
                // Text with nothing speakable is skipped at once and cuts
                // nothing: the item it was to cut is cut here (its entry
                // was rewound to be read again).
                let current = self.reader.state()?.now_playing;
                if current.is_some_and(|n| n.item_id != id) {
                    self.reader.control(Control::Skip)?;
                }
            }
            if st.tags.len() >= TAGS {
                st.tags.pop_front();
            }
            st.tags.push_back((
                id,
                Tag {
                    channel: channel.clone(),
                    host_tab,
                    announcement: entry.is_none(),
                    entry,
                    origin: origin.clone(),
                },
            ));
            let f = InFlight {
                id,
                channel,
                entry,
                text,
                origin,
            };
            st.in_flight = Some(f.clone());
            return Ok(Some(f));
        }
    }

    /// A control passed on to the reader. A skip (`Next` on the last chunk
    /// is one) of a paused channel item keeps the pause for what follows.
    fn reader_control(&self, st: &mut State, c: Control) -> Result<()> {
        let skips = match c {
            Control::Skip => true,
            Control::Next => self
                .reader
                .state()?
                .now_playing
                .is_some_and(|n| n.chunk + 1 >= n.chunks),
            _ => false,
        };
        if skips && self.next_while_paused(st)? {
            return Ok(());
        }
        Ok(self.reader.control(c)?)
    }

    /// While the item in flight is paused by the user: replace it with the
    /// router's next item, which waits for `Play` like it. The reader holds
    /// at most the item in flight, so a plain `Skip` finds its queue empty,
    /// goes idle and drops the pause, and the next channel would be read
    /// aloud. False (nothing done, or nothing left to read) when a plain
    /// `Skip` is right: with core text queued it keeps the pause itself.
    fn next_while_paused(&self, st: &mut State) -> Result<bool> {
        let s = self.reader.state()?;
        let ours = match (&s.now_playing, &st.in_flight) {
            (Some(n), Some(f)) => n.item_id == f.id,
            _ => false,
        };
        if !ours || !s.paused || s.stepping || s.queued > 0 {
            return Ok(false);
        }
        st.in_flight = None;
        st.router.done();
        Ok(self.feed(st, true)?.is_some())
    }

    /// `cut_if` for a channel that goes away (closed or muted): a pause the
    /// user made holds for what is read next.
    fn cut_and_go_on(&self, st: &mut State, channel: &str, reason: Option<&str>) -> Result<()> {
        if st.in_flight.as_ref().is_none_or(|f| f.channel != channel) {
            return Ok(());
        }
        if let (Some(reason), Some((item, e))) = (reason, cut_entry(st, channel)) {
            report(st, channel, vec![e], reason, Some(item));
        }
        if !self.next_while_paused(st)? {
            st.in_flight = None;
            st.router.done();
            self.reader.control(Control::Skip)?;
        }
        Ok(())
    }

    /// Cut the item in flight if it belongs to `channel`, reporting its
    /// entry dropped for `reason` when one is given.
    fn cut_if(&self, st: &mut State, channel: &str, reason: Option<&str>) -> Result<()> {
        if let (Some(reason), Some((item, e))) = (reason, cut_entry(st, channel)) {
            report(st, channel, vec![e], reason, Some(item));
        }
        if st.in_flight.as_ref().is_some_and(|f| f.channel == channel) {
            st.in_flight = None;
            st.router.done();
            self.reader.control(Control::Skip)?;
        }
        Ok(())
    }
}
