//! Sonara L3: the agent layer. Streamed text, turns, decisions spoken with
//! priority, earcons, three mute levels and optional summaries, on top of
//! L2 channels (one channel per agent session).
//!
//! `Agent` wraps a `sonara_channels::Channels` and uses only its public API
//! and the L1 facade's (`ReaderHandle::play_clip` for earcons). The rules
//! are pure (`rules::Rules`, see its module docs); this driver carries out
//! their actions under one lock, so messages apply in the order they
//! arrive:
//!
//! - **Whole messages** (#235): before every call into the rules the
//!   driver tells them whether the reader's engine takes whole messages
//!   (`ReaderHandle::send_mode`, `Rules::set_whole_messages`), so a release
//!   of prose is one entry, one reader item and one request.
//! - `Speak` goes to the channel as an appended entry (`Channels::add`,
//!   whatever the channel's policy: a turn is many chunks); a decision also
//!   `prioritize`s the channel, so it is read before the other channels
//!   once the message being read ends (#305; a replay the user started,
//!   #271, holds the floor too);
//!   a summary delivery `authorize`s it past the background policy.
//! - **Background policy** (`set_background_policy`): `earcon_only` turns
//!   on L2's focus-only gate, so only the focused channel (the session the
//!   user last prompted) is read; `all` turns it off.
//! - **Per-channel mute** (`set_channel_muted`): L2 holds the channel's
//!   text unread and never switches to it (earcons still play).
//! - **Dead sessions**: a channel with no message for `Config::forget_after`
//!   has its turn state freed (as `close`) and, when it is neither focused
//!   nor being read and has nothing unread, its L2 channel closed: a
//!   session that died without `SessionEnd` does not keep memory for the
//!   life of the runtime (the Python `forget_session`). `forget` does it
//!   at once.
//! - `Wipe` (a new turn, an answer) is `control(Stop, channel)`: the
//!   channel's unread entries are skipped and its item cut. For a new turn
//!   the reader is un-paused when the channel is the engaged one
//!   (`Channels::engaged`); a paused reader stays paused when another
//!   channel gets a new turn.
//! - `Silence` (muting) is `control(Stop)` over every channel.
//! - `Store` (muted, #243) is `Channels::store`: the text joins the
//!   channel's batch as its latest message, read only by a switch to the
//!   session or Up. Nothing reaches the reader, so no engine request goes
//!   out, and unmuting reads nothing.
//! - **Answered decisions** (#243): the driver takes a session's answered
//!   (a question) or decided (a permission, a plan) decisions out of its
//!   channel's batch (`Channels::drop_decisions`) before carrying out the
//!   message, so a replay never reads them: `answered` and `turn_start`
//!   take every one; a `tool` only those read aloud (a parallel tool or a
//!   subagent's tool shares the session id, so an unread decision or one
//!   stored while muted may still be waiting: it stays); `turn_end` every
//!   one read or stored (the turn could not end with one pending), never
//!   an unread one. Until then a decided permission that was stored while
//!   muted is still in the batch.
//! - **New turn without `turn_start`** (#243): a `turn_start` with `woken`
//!   (`Agent::woken`), else the first `tool` or `ask`, after a `turn_end`
//!   (a background task or subagent woke the agent) ends the batch (`Channels::end_batch`), so that turn's text is a new
//!   latest message. Prose streamed before that first tool or decision
//!   still joins the previous batch (L3 cannot tell it from late prose of
//!   the ended turn).
//! - **Question sets** (#283): of a set of questions only the one shown
//!   is an L2 entry (the rules keep the set, `rules` module docs). The
//!   driver binds the entry of the set's first question when it carries
//!   out its `Speak` or `Store`. `question` (Ctrl+Alt+Left/Right) moves
//!   the engaged session's set (else the focused one's, else the one
//!   written last; the first of them with a set): it revises that entry's
//!   text in place (`Channels::revise`) and reads from it
//!   (`Channels::read_from`, a replay the user started, which holds the
//!   floor). `restart` (Up) on a session whose message has a set puts
//!   question 1 back in the entry and reads the message from the top;
//!   without a set it is L2's `control(Restart)`, as before.
//! - `flush` (the flush hotkey, #228) stops the session being read and
//!   skips the rest of its reply: L2 `flush_with`, then `Rules::flush` on
//!   that channel. With `flush_scope` `all` every other session whose
//!   turn ended is flushed too (L2 and `Rules::flush_ready`); a session
//!   still writing its reply is untouched in both scopes.
//! - Earcons are played with `ReaderHandle::play_clip` and reported to
//!   `subscribe`rs as they play. The clips come from `Config::earcons` (the
//!   bundled ones, or a folder of custom WAVs in front: `earcon::Library`).
//! - **One earcon at a time** (#238, `sequencer`): an earcon fired while
//!   another plays waits until it ended (and a 60 ms gap), so earcons play
//!   one after the other in the order they were triggered, never mixed. A
//!   burst is capped: an earcon equal to the one queued right before it is
//!   dropped, and at most `EARCON_QUEUE` wait or play. A waiting earcon is
//!   played by the agent's earcon thread; mute level 2 drops the waiting
//!   ones (traced as dropped) and frees their slots. Stop and flush do not
//!   cancel waiting earcons.
//! - **Session switches** (the Python daemon's "Session changed"): the
//!   agent sets L2's announcement texts to `SESSION_CHANGED` /
//!   `SESSION_CHANGED_AGAIN` (a session without a label yet:
//!   `SESSION_CHANGED_UNNAMED` / `SESSION_CHANGED_UNNAMED_AGAIN`, #241: a
//!   switch is never silent) and plays the `session_change` earcon right
//!   before each announcement is handed to the reader (L2's
//!   `on_announce`), so every switch the user hears, automatic or manual,
//!   chimes first and then says "<label>.". The chime
//!   queues behind any earcon playing, and the announcement is held
//!   (`ReaderHandle::hold_start`) until the chime ended, so the name is
//!   heard after it, not under it (#238). The hold lasts until every
//!   queued earcon ended, also when the chime itself was dropped (a
//!   duplicate or a full queue): never speak under an earcon. The chime is traced as source
//!   `announce` with the channel switched to. Not at mute level 2.
//! - Timers and summarizer jobs run on their own threads, which hold the
//!   agent weakly and end with it.
//! - **Trace** (#219, `on_trace`): every message's outcome for the
//!   troubleshooting log: text added to a channel (with its L2 entry, its
//!   kind and why it may wait), what the rules did not speak and why
//!   (`rules::Note`), late text dropped, earcons and wipes (L2 reports the
//!   entries a wipe drops, with the reason given here: `turn_start`,
//!   `answered`, `mute`, `stop`, `flush`). The hook runs under the agent's lock and
//!   must not call back into the agent. It stays there on purpose: the
//!   host writes these lines and L2's drop lines into one log, and a wipe
//!   line must come before the drops it explains (L2 reports its drops
//!   when its own lock is released, which is still under this one).
//!
//! **Locks** (#255; the whole order is in docs/architecture.md). Taken in
//! this order only, never the other way round:
//! `rules > seen > channels.state (L2) > schedule > player > reader`.
//! Every message runs under `rules` and calls into L2 there; `seen` is
//! taken only under `rules`; L2's `on_announce` runs under L2's lock and
//! takes `schedule`, then `player` (and the reader); the reader's calls
//! block on its worker thread, which takes none of these. `trace` and
//! `subscribers` are leaves: held only to clone or send, never while
//! another of these locks is taken.
pub mod decision;
pub mod earcon;
pub mod rules;
pub mod sequencer;
pub mod settings;
pub mod summarizer;

pub use decision::{AskKind, Choice};
pub use earcon::{Earcon, Library};
pub use rules::{
    Action, Ask, Job, Nav, Note, Rules, Shown, ShownMove, Stale, Step, Timer, DELTA_GAP,
    LEAD_IN_WAIT,
};
pub use settings::{
    BackgroundPolicy, FlushScope, ReadMode, Settings, Style, SummaryCommand, SummarySettings,
    Verbosity,
};
pub use sonara_channels::{Back, Channels, Control, FlushReport, Flushed, Forward, QueueMode};
use sonara_channels::{Origin, Resolved};

/// Where a tap on Left or Right went (#307).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Section {
    /// L2's `back`.
    Back(Back),
    /// L2's `forward` (`Forward::Nothing`: nothing read and no question
    /// set to go to).
    Forward(Forward),
    /// Within a question set: the session and where it landed.
    Question(String, Nav),
}

/// What a hold on Right did (#307).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    /// The text was skipped to the session's question 1.
    Questions(String, Nav),
    /// The session being read was flushed.
    Flushed(FlushReport),
    /// Nothing was being read.
    Nothing,
}
pub use summarizer::Summarizer;

use sonara_engine::PcmChunk;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// How long a channel may stay silent before its turn state is freed
/// (`Config::forget_after`): far longer than any turn, so only a session
/// that died without `SessionEnd` is affected.
pub const FORGET_AFTER: Duration = Duration::from_secs(6 * 60 * 60);

/// The switch announcement (`{label}`: the session's label): its name
/// alone after the session-change chime (the Python plugin said "Session
/// changed: {label}.", shortened by the owner 2026-10-25).
pub const SESSION_CHANGED: &str = "{label}.";
/// The switch announcement when the session is read again from the top.
pub const SESSION_CHANGED_AGAIN: &str = "{label}, reading again.";
/// The switch announcement for a session without a label (#241).
pub const SESSION_CHANGED_UNNAMED: &str = "Session changed.";
/// The replay announcement for a session without a label.
pub const SESSION_CHANGED_UNNAMED_AGAIN: &str = "Session changed, reading again.";

/// The most earcons waiting or playing at one time (#238).
pub const EARCON_QUEUE: usize = sequencer::MAX;

/// Which of a session's decisions so far a message answers (module docs,
/// #243): `answered` and `turn_start` all of them; a `tool` only those
/// read aloud (a parallel tool shares the session, so a decision still
/// unread or stored while muted may be waiting; a `subagent tool` none); the
/// `turn_end` every one read or stored (the turn could not end with one
/// pending).
fn resolves(source: &str) -> Option<Resolved> {
    match source {
        "answered" | "turn_start" => Some(Resolved::All),
        "tool" => Some(Resolved::Heard),
        "turn_end" => Some(Resolved::Settled),
        _ => None,
    }
}

/// How often the dead-session sweep runs at most.
const SWEEP_EVERY: Duration = Duration::from_secs(60);

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Channels(#[from] sonara_channels::Error),
    #[error("{0}")]
    BadValue(String),
    #[error("this build has no summarizer")]
    NoSummarizer,
}

impl From<sonara_reader::Error> for Error {
    fn from(e: sonara_reader::Error) -> Self {
        Error::Channels(e.into())
    }
}

/// The summarizer this build offers: the real `claude -p` / `codex exec`
/// process with feature `summaries`, else none (summaries cannot be
/// turned on).
pub fn default_summarizer() -> Option<Arc<dyn Summarizer>> {
    #[cfg(feature = "summaries")]
    {
        Some(Arc::new(summarizer::ProcessSummarizer::default()))
    }
    #[cfg(not(feature = "summaries"))]
    {
        None
    }
}

/// What the agent did, for the troubleshooting log (`Agent::on_trace`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Trace {
    /// What caused it: the message (`stream`, `turn_start`, `turn_end`,
    /// `ask question`, `ask permission`, `ask plan`, `tool`,
    /// `subagent tool`, `answered`,
    /// `earcon`, `mute_level`, `stop`, `flush`, `question`, `restart`), a
    /// `timer` or a `summary` landing.
    pub source: String,
    pub channel: Option<String>,
    pub what: Traced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Traced {
    /// `text` was added to the channel as L2 entry `entry`; `waits` says
    /// why it may not be read soon (a muted channel, the background
    /// policy).
    Spoken {
        kind: &'static str,
        entry: u64,
        text: String,
        decision: bool,
        waits: Option<&'static str>,
    },
    /// `text` was stored in the channel as L2 entry `entry`, not read
    /// (muted at `level`, #243).
    Stored {
        kind: &'static str,
        entry: u64,
        text: String,
        decision: bool,
        level: u8,
    },
    /// Something the rules did not speak now, and why.
    Note(Note),
    /// The message was late text of an earlier turn and was dropped
    /// (stamped before the channel's last `turn_start`, #174).
    Late,
    /// The earcon was played, or queued behind the one playing (#238).
    Earcon(Earcon),
    /// The earcon was not played: `why` (a burst, #238).
    EarconDropped { earcon: Earcon, why: &'static str },
    /// The channel's unread text (every channel's when `channel` is
    /// `None`) was dropped and its item cut, for `reason`.
    Wiped { reason: &'static str },
}

/// The hook of `Agent::on_trace`.
pub type TraceHook = Arc<dyn Fn(&Trace) + Send + Sync>;

/// How to build an `Agent`.
pub struct Config {
    pub settings: Settings,
    pub summarizer: Option<Arc<dyn Summarizer>>,
    /// A channel silent this long has its turn state freed (module docs).
    pub forget_after: Duration,
    /// The earcon clips (default: the bundled ones).
    pub earcons: Arc<Library>,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            settings: Settings::default(),
            summarizer: default_summarizer(),
            forget_after: FORGET_AFTER,
            earcons: Arc::new(Library::bundled()),
        }
    }
}

/// Earcons as they play (`Agent::subscribe`). Dropping it unsubscribes:
/// the agent forgets its sender at the next earcon or subscription.
pub struct EarconStream {
    rx: Receiver<Earcon>,
    _alive: Arc<()>,
}

impl std::ops::Deref for EarconStream {
    type Target = Receiver<Earcon>;

    fn deref(&self) -> &Receiver<Earcon> {
        &self.rx
    }
}

struct Subscriber {
    tx: Sender<Earcon>,
    alive: Weak<()>,
}

/// When each channel last had a message, for the dead-session sweep.
struct Seen {
    at: HashMap<String, Instant>,
    swept: Instant,
}

struct Inner {
    channels: Channels,
    rules: Mutex<Rules>,
    summarizer: Option<Arc<dyn Summarizer>>,
    subscribers: Mutex<Vec<Subscriber>>,
    forget_after: Duration,
    /// Locked only while `rules` is held.
    seen: Mutex<Seen>,
    earcons: Arc<Library>,
    /// The mute level, readable without the rules' lock (the
    /// session-change earcon is played under L2's lock).
    mute_level: AtomicU8,
    /// `Agent::on_trace`.
    trace: Mutex<Option<TraceHook>>,
    /// The earcons waiting or playing (#238). Held while one is played at
    /// once or handed to the earcon thread, so they keep their order.
    schedule: Mutex<sequencer::Schedule>,
    /// Earcons handed to the earcon thread and not played yet.
    deferred: AtomicUsize,
    /// The earcon thread's inbox, started at the first earcon that waits.
    player: Mutex<Option<Sender<Deferred>>>,
    /// Bumped at mute level 2: waiting earcons of an older epoch are
    /// dropped, as their slots are (`Schedule::drop_waiting`).
    epoch: AtomicUsize,
}

/// An earcon that waits for the one before it (#238).
struct Deferred {
    earcon: Earcon,
    clip: Arc<PcmChunk>,
    start: Instant,
    epoch: usize,
}

/// L3 over L2. Clones share it.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<Inner>,
}

fn check(channel: &str) -> Result<()> {
    if channel.is_empty() {
        Err(sonara_channels::Error::EmptyChannel.into())
    } else {
        Ok(())
    }
}

impl Agent {
    pub fn new(channels: Channels, config: Config) -> Result<Agent> {
        if config.settings.summaries.enabled && config.summarizer.is_none() {
            return Err(Error::NoSummarizer);
        }
        channels.set_focus_only(config.settings.background == BackgroundPolicy::EarconOnly)?;
        channels.set_announce_texts(SESSION_CHANGED, SESSION_CHANGED_AGAIN);
        channels.set_unnamed_announce_texts(
            Some(SESSION_CHANGED_UNNAMED),
            Some(SESSION_CHANGED_UNNAMED_AGAIN),
        );
        let mute_level = AtomicU8::new(config.settings.mute_level);
        let inner = Arc::new(Inner {
            channels: channels.clone(),
            rules: Mutex::new(Rules::new(config.settings)),
            summarizer: config.summarizer,
            subscribers: Mutex::new(Vec::new()),
            forget_after: config.forget_after,
            seen: Mutex::new(Seen {
                at: HashMap::new(),
                swept: Instant::now(),
            }),
            earcons: config.earcons,
            mute_level,
            trace: Mutex::new(None),
            schedule: Mutex::new(sequencer::Schedule::default()),
            deferred: AtomicUsize::new(0),
            player: Mutex::new(None),
            epoch: AtomicUsize::new(0),
        });
        // Called under L2's lock: it only queues a clip, reports it and
        // holds the announcement until the chime ended (#238).
        let weak = Arc::downgrade(&inner);
        channels.on_announce(Some(Arc::new(move |a| {
            if let Some(inner) = weak.upgrade() {
                if inner.mute_level.load(Ordering::SeqCst) < 2 {
                    match inner.queue(Earcon::SessionChange) {
                        Ok(traced) => inner.trace("announce", Some(&a.channel), traced),
                        Err(err) => eprintln!("[agent] session_change earcon: {err}"),
                    }
                    let now = Instant::now();
                    let quiet = {
                        let mut schedule = inner.lock_schedule();
                        let quiet = schedule.quiet_at(now);
                        schedule.hold(quiet);
                        quiet
                    };
                    if quiet > now {
                        if let Err(err) = inner.channels.reader().hold_start(quiet) {
                            eprintln!("[agent] hold the announcement: {err}");
                        }
                    }
                }
            }
        })));
        Ok(Agent { inner })
    }

    /// Report what the agent does to `hook` (`None` removes it): module
    /// docs. It runs under the agent's lock.
    pub fn on_trace(&self, hook: Option<TraceHook>) {
        *self.inner.trace.lock().unwrap_or_else(|p| p.into_inner()) = hook;
    }

    /// The earcon clips in force (bundled, or custom files in front).
    pub fn earcons(&self) -> &Arc<Library> {
        &self.inner.earcons
    }

    /// The channels underneath.
    pub fn channels(&self) -> &Channels {
        &self.inner.channels
    }

    fn lock(&self) -> MutexGuard<'_, Rules> {
        self.inner.lock()
    }

    /// Run `f` on the rules and carry out its actions; `source` names the
    /// message for the trace. `Err(Stale)` from the rules is `Ok(false)`.
    fn apply(
        &self,
        source: &str,
        channel: Option<&str>,
        f: impl FnOnce(&mut Rules) -> std::result::Result<Vec<Action>, Stale>,
    ) -> Result<bool> {
        self.apply_as(source, channel, |_| false, f)
    }

    /// `apply`; `drops`: the rules drop the decision or tool `f` applies
    /// (the same question again, a late tool), so it starts no new turn.
    fn apply_as(
        &self,
        source: &str,
        channel: Option<&str>,
        drops: impl FnOnce(&Rules) -> bool,
        f: impl FnOnce(&mut Rules) -> std::result::Result<Vec<Action>, Stale>,
    ) -> Result<bool> {
        if let Some(c) = channel {
            check(c)?;
        }
        let mut rules = self.lock();
        self.inner.seen(&mut rules, channel);
        self.inner.sync_whole(&mut rules);
        if let Some(c) = channel {
            if (source == "tool" || source.starts_with("ask "))
                && !drops(&rules)
                && rules.take_new_turn(c)
            {
                // A new turn without a turn_start: a new latest message.
                self.inner.channels.end_batch(c);
            }
        }
        match f(&mut rules) {
            Ok(actions) => {
                if let (Some(c), Some(which)) = (channel, resolves(source)) {
                    // Its decisions were answered: a replay skips them.
                    self.inner.channels.drop_decisions(c, which);
                }
                let done = self.inner.execute(&mut rules, source, channel, actions);
                self.inner.land_dead(&mut rules);
                done.map(|()| true)
            }
            Err(Stale) => {
                self.inner.trace(source, channel, Traced::Late);
                Ok(false)
            }
        }
    }

    /// Streamed prose. Returns false when it was dropped as late text of an
    /// earlier turn.
    pub fn stream(
        &self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        index: u32,
        is_final: bool,
        t: Option<f64>,
    ) -> Result<bool> {
        self.apply("stream", Some(channel), |r| {
            r.stream(channel, turn, delta, index, is_final, t)
        })
    }

    /// A question's lead-in from the hook (#323, `stream` with `lead_in`):
    /// read as prose; the same text from `MessageDisplay` later in the turn
    /// is dropped. Returns false when stale (dropped).
    pub fn lead_in(
        &self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        t: Option<f64>,
    ) -> Result<bool> {
        self.apply("stream", Some(channel), |r| {
            r.lead_in(channel, turn, delta, t)
        })
    }

    /// A question's lead-in that comes after it (#360, `stream` with
    /// `lead_in` and `lead_in_id`): read before the question waiting with
    /// that id, else dropped. Returns false when stale (dropped).
    pub fn late_lead_in(
        &self,
        channel: &str,
        turn: Option<&str>,
        delta: &str,
        id: &str,
        t: Option<f64>,
    ) -> Result<bool> {
        self.apply("stream", Some(channel), |r| {
            r.late_lead_in(channel, turn, delta, id, t)
        })
    }

    /// A new turn. Returns false when it is older than the channel's last
    /// one (dropped).
    pub fn turn_start(&self, channel: &str, turn: Option<&str>, t: Option<f64>) -> Result<bool> {
        self.apply("turn_start", Some(channel), |r| {
            r.turn_start(channel, turn, t)
        })
    }

    /// A new turn the user did not start (`turn_start` with `woken`): after
    /// a `turn_end` the next text is read after what is left of the last
    /// reply, or is a new latest message when that was read to its end;
    /// nothing is dropped and a pause stays on.
    /// While a turn runs it changes nothing. Returns false when stale.
    pub fn woken(&self, channel: &str, turn: Option<&str>, t: Option<f64>) -> Result<bool> {
        check(channel)?;
        let mut rules = self.lock();
        self.inner.seen(&mut rules, Some(channel));
        if rules.stale(channel, turn, t) {
            self.inner.trace("turn_start", Some(channel), Traced::Late);
            return Ok(false);
        }
        if rules.take_new_turn(channel) {
            self.inner.channels.end_batch(channel);
        }
        Ok(true)
    }

    /// The final reply of the turn, sent with its `turn_end` (`read_mode`
    /// `final` reads only it). Returns false when stale (dropped).
    pub fn reply(
        &self,
        channel: &str,
        turn: Option<&str>,
        text: &str,
        before: Option<&str>,
        t: Option<f64>,
    ) -> Result<bool> {
        self.apply("turn_end", Some(channel), |r| {
            r.reply(channel, turn, text, before, t).map(|()| Vec::new())
        })
    }

    /// The turn ended. Returns false when it was the end of an earlier turn
    /// (dropped, no earcon).
    pub fn turn_end(&self, channel: &str, turn: Option<&str>, t: Option<f64>) -> Result<bool> {
        self.apply("turn_end", Some(channel), |r| r.turn_end(channel, turn, t))
    }

    /// A decision.
    pub fn ask(&self, channel: &str, ask: &Ask) -> Result<()> {
        let source = format!("ask {}", ask.kind.as_str());
        self.apply_as(
            &source,
            Some(channel),
            |r| r.repeated_ask(channel, ask),
            |r| Ok(r.ask(channel, ask)),
        )
        .map(|_| ())
    }

    /// A tool runs.
    pub fn tool(&self, channel: &str, name: &str, summary: &str) -> Result<()> {
        self.tool_from(channel, name, summary, false, None)
            .map(|_| ())
    }

    /// A tool runs, of a `subagent` of the session (only announced,
    /// `Rules::subagent_tool`) or of its main agent, started at `t`.
    /// Returns false when it is late (dropped, `Rules::late_tool`).
    pub fn tool_from(
        &self,
        channel: &str,
        name: &str,
        summary: &str,
        subagent: bool,
        t: Option<f64>,
    ) -> Result<bool> {
        // A subagent's answers no decision (`resolves`) and starts no turn.
        let source = if subagent { "subagent tool" } else { "tool" };
        self.apply_as(
            source,
            Some(channel),
            |r| r.late_tool(channel, t),
            |r| {
                if r.late_tool(channel, t) {
                    Err(Stale)
                } else if subagent {
                    Ok(r.subagent_tool(channel, name, summary))
                } else {
                    Ok(r.tool(channel, name, summary))
                }
            },
        )
    }

    /// The user answered the question.
    pub fn answered(&self, channel: &str) -> Result<()> {
        self.apply("answered", Some(channel), |r| Ok(r.answered(channel)))
            .map(|_| ())
    }

    /// Play an earcon (unless mute level 2).
    pub fn earcon(&self, e: Earcon) -> Result<()> {
        self.apply("earcon", None, |r| Ok(r.play(e))).map(|_| ())
    }

    /// Close a channel and forget its turn.
    pub fn close(&self, channel: &str) -> Result<()> {
        check(channel)?;
        let mut rules = self.lock();
        rules.close(channel);
        self.inner.forget_seen(channel);
        let closed = self.inner.channels.close(channel);
        self.inner.land_dead(&mut rules);
        Ok(closed?)
    }

    /// Forget a channel at once (a session that died without
    /// `SessionEnd`): its turn state is freed and its L2 channel closed if
    /// it is open. Unlike `close`, an unknown channel is not an error.
    pub fn forget(&self, channel: &str) -> Result<()> {
        check(channel)?;
        let mut rules = self.lock();
        rules.close(channel);
        self.inner.forget_seen(channel);
        if self.inner.channels.channel(channel).is_some() {
            self.inner.channels.close(channel)?;
        }
        self.inner.land_dead(&mut rules);
        Ok(())
    }

    /// Work that will be read without another message (review finding
    /// 45): a summary out or waiting for an earlier one, decisions in the
    /// settle window or held behind a summary. The host's idle exit and
    /// takeover wait for it. Prose held for a `turn_end` is not counted:
    /// it needs the client.
    pub fn has_work(&self) -> bool {
        self.lock().has_work()
    }

    /// The channels with turn state (diagnostics, tests).
    pub fn tracked(&self) -> Vec<String> {
        self.lock().channels()
    }

    /// Mute or unmute one channel's speech (its earcons still play): its
    /// text waits unread and a channel switch never lands on it (L2
    /// `set_muted`).
    pub fn set_channel_muted(&self, channel: &str, muted: bool) -> Result<()> {
        check(channel)?;
        Ok(self.inner.channels.set_muted(channel, muted)?)
    }

    /// `all` reads every channel; `earcon_only` only the focused one.
    pub fn set_background_policy(&self, policy: BackgroundPolicy) -> Result<()> {
        let mut rules = self.lock();
        rules.settings.background = policy;
        Ok(self
            .inner
            .channels
            .set_focus_only(policy == BackgroundPolicy::EarconOnly)?)
    }

    /// `control stop`: drop every channel's summary work and held
    /// decisions, then stop L2 (`control(Stop)` without a channel).
    /// Every drop is noted for the troubleshooting log (#228).
    pub fn stop(&self) -> Result<()> {
        let mut rules = self.lock();
        self.inner.skipping_sets(&mut rules);
        rules.stop_all();
        self.inner
            .trace("stop", None, Traced::Wiped { reason: "stop" });
        self.inner.execute(&mut rules, "stop", None, Vec::new())?;
        let stopped = self
            .inner
            .channels
            .control_because(Control::Stop, None, "stop");
        self.inner.land_dead(&mut rules);
        Ok(stopped?)
    }

    /// The flush hotkey (#228). The session being read is stopped: its
    /// item, its unread text, its held prose, the prose kept for its
    /// summary and its summary work are dropped, and the rest of its reply
    /// is skipped until its next turn (`turn_start`, or a woken one,
    /// `Rules::take_new_turn`) (`Rules::flush`, L2
    /// `flush_with`); the decisions that waited for that summary, and the
    /// ones it asks later, are spoken, and a question keeps its awaiting
    /// mark. A switch announcement playing, or text spoken to the reader
    /// directly, is skipped alone; idle, nothing of that happens.
    ///
    /// `flush_scope` `session` (the default): every other session keeps
    /// its text and is read next. `all`: every other session whose turn
    /// ended also loses its ready messages (L2 unread text, summaries,
    /// held decisions are spoken), whatever was being read; a session
    /// still writing its reply (no `turn_end` yet) keeps everything in
    /// both scopes. `others` names the sessions that lost something.
    pub fn flush(&self) -> Result<FlushReport> {
        let all = self.lock().settings.flush_scope == FlushScope::All;
        self.flush_in(all)
    }

    /// `flush` with the scope given: `all` also drops the other sessions'
    /// unread text.
    fn flush_in(&self, all: bool) -> Result<FlushReport> {
        let mut rules = self.lock();
        // The flush sound plays after the flush (the hotkey's `nav`), but
        // the session switch the flush causes is scheduled during it: its
        // slot is taken first, so the switch waits for it (owner,
        // 2026-10-25: the two overlapped).
        self.inner.reserve_key(Earcon::Nav);
        // The wipe line goes before the drops it explains, as for stop.
        let writing: Vec<String> = rules
            .channels()
            .into_iter()
            .filter(|c| rules.writing(c))
            .collect();
        self.inner.sync_whole(&mut rules);
        // Only the sets the flush actually skips are unheard: another
        // session's set queued unread is still read (#283).
        let unread = self.inner.unread_sets(&rules);
        let mut report = self.inner.channels.flush_with(
            "flush",
            |ch| {
                self.inner
                    .trace("flush", Some(ch), Traced::Wiped { reason: "flush" });
            },
            |ch| all && !writing.iter().any(|w| w == ch),
        )?;
        self.inner.skipped_sets(&mut rules, &unread);
        let mut first = Ok(());
        if let Flushed::Channel(ch) | Flushed::Announcement(ch) = &report.flushed {
            let actions = rules.flush(ch);
            first = self.inner.execute(&mut rules, "flush", Some(ch), actions);
        }
        if all {
            for ch in rules.channels() {
                if report.flushed == Flushed::Channel(ch.clone())
                    || report.flushed == Flushed::Announcement(ch.clone())
                {
                    continue;
                }
                let queued = report.others.contains(&ch);
                if let Some(actions) = rules.flush_ready(&ch, queued) {
                    if !report.others.contains(&ch) {
                        report.others.push(ch.clone());
                    }
                    let done = self.inner.execute(&mut rules, "flush", Some(&ch), actions);
                    if first.is_ok() {
                        first = done;
                    }
                }
            }
        }
        self.inner.land_dead(&mut rules);
        first?;
        Ok(report)
    }

    /// The sessions the hotkeys aim at, in order: the engaged one (reading,
    /// else read last), the focused one, the one written last (L2's
    /// `Restart` target, #243).
    fn targets(&self) -> Vec<String> {
        let ch = &self.inner.channels;
        let mut v: Vec<String> = Vec::new();
        for c in [ch.engaged(), ch.focused(), ch.written_last()]
            .into_iter()
            .flatten()
        {
            if !v.contains(&c) {
                v.push(c);
            }
        }
        v
    }

    /// The question navigation (#283, Ctrl+Alt+Right / Left; module docs):
    /// move the question set of the first session in `targets` that has
    /// one. Returns the session and where it landed (`edge`: `Next` on the
    /// last question, nothing moved), or `None` when no session has a set
    /// that was spoken. A muted session is passed over: it is not read, so
    /// its set must not move on unheard.
    pub fn question(&self, step: Step) -> Result<Option<(String, Nav)>> {
        let mut rules = self.lock();
        let ch = &self.inner.channels;
        for target in self.targets() {
            if ch.is_muted(&target) {
                continue;
            }
            let Some(entry) = rules.question_entry(&target) else {
                continue;
            };
            let Some(c) = ch.channel(&target) else {
                continue;
            };
            // The entry left the batch (answered): nothing to navigate.
            let Some(at) = c.entries().iter().position(|e| e.id == entry) else {
                continue;
            };
            let started = c.cursor() > at;
            let Some(nav) = rules.navigate(&target, step, started) else {
                continue;
            };
            let what = if nav.edge {
                format!("question {} of {}: the last one", nav.index + 1, nav.size)
            } else {
                format!("question {} of {}", nav.index + 1, nav.size)
            };
            self.inner.trace(
                "question",
                Some(&target),
                Traced::Note(Note {
                    channel: Some(target.clone()),
                    kind: "question",
                    what,
                    text: None,
                }),
            );
            if !nav.edge {
                ch.revise(&target, nav.entry, &nav.text);
                ch.read_from(&target, Some(nav.entry))?;
            }
            return Ok(Some((target, nav)));
        }
        Ok(None)
    }

    /// The terminal shows `shown` of `channel`'s question set (#323, the
    /// screen follower, Flare): a question other than the current
    /// one is read now (a stepping set lands on it; a set read in order
    /// reads that question); the review screen says "Review your answers."
    /// once. A set read in order is followed from the first report on
    /// (owner, 2026-10-16): only the question on screen is read, the
    /// others are set aside in L2, and a question of the set not on screen
    /// that is being read stops for the one on screen. A screen change is
    /// not a Sonara key: while muted (level 1 or more) the set still
    /// follows the screen but nothing is read, and the review line is
    /// stored. A question already being read goes on, and so does the
    /// message text before the set: the question on screen is read after
    /// it (owner, 2026-10-25). Returns what moved,
    /// `None` when nothing did.
    pub fn question_shown(&self, channel: &str, shown: Shown) -> Result<Option<ShownMove>> {
        let mut rules = self.lock();
        let ch = &self.inner.channels;
        let moved = rules.question_shown(channel, shown);
        for (entry, aside) in rules.read_set_aside(channel) {
            ch.set_aside(channel, entry, aside);
        }
        // A question on the screen of another session than the one read is
        // never a reason to switch to it (owner, 2026-10-21: it cut a message
        // and read it again from the start once the question was answered).
        // The set still follows the screen; the question is read when that
        // session is read.
        let elsewhere = ch.engaged().is_some_and(|e| e != channel);
        let muted = rules.settings.mute_level >= 1 || elsewhere;
        let reading = |entry: u64| ch.reading() == Some((channel.to_string(), entry));
        // A question of the set the screen does not show is being read
        // (read in order before the screen's first report): it stops.
        let off_screen = ch
            .reading()
            .filter(|(c, _)| c == channel)
            .is_some_and(|(_, e)| ch.channel(channel).is_some_and(|c| c.is_aside(e)));
        let shown_entry = rules.shown_entry(channel);
        // The message text before the set is being read: it is read to its
        // end and the question on screen follows (owner, 2026-10-25: the
        // screen never skips the message, only the questions follow it).
        let in_text = ch
            .reading()
            .filter(|(c, _)| c == channel)
            .zip(rules.first_set_entry(channel))
            .is_some_and(|((_, e), first)| e < first);
        let mut what = match &moved {
            Some(ShownMove::Land(nav)) => {
                format!("on screen: question {} of {}", nav.index + 1, nav.size)
            }
            Some(ShownMove::Entry { index, size, .. }) => {
                format!("on screen: question {} of {size}", index + 1)
            }
            Some(ShownMove::Review) => "on screen: the review of the answers".into(),
            None => "on screen: nothing to move to".into(),
        };
        match &moved {
            Some(ShownMove::Land(_) | ShownMove::Entry { .. }) if muted => {
                what.push_str(if elsewhere {
                    ", not read: another session is read"
                } else {
                    ", not read: muted"
                });
            }
            Some(ShownMove::Entry { entry, .. }) if reading(*entry) => {
                what.push_str(", being read already");
            }
            Some(ShownMove::Land(_) | ShownMove::Entry { .. }) if in_text => {
                what.push_str(", read after the message");
            }
            None if off_screen && shown_entry.is_some() && !muted => {
                what.push_str(", the question read instead of one not on screen");
            }
            _ => {}
        }
        self.inner.trace(
            "question",
            Some(channel),
            Traced::Note(Note {
                channel: Some(channel.to_string()),
                kind: "question",
                what,
                text: None,
            }),
        );
        match &moved {
            Some(ShownMove::Land(nav)) => {
                // Revised also while muted: a later replay reads it.
                ch.revise(channel, nav.entry, &nav.text);
                if !muted && !in_text {
                    ch.read_from(channel, Some(nav.entry))?;
                }
            }
            Some(ShownMove::Entry { entry, .. }) => {
                if !muted && !in_text && !reading(*entry) {
                    ch.read_from(channel, Some(*entry))?;
                }
            }
            Some(ShownMove::Review) => {
                let actions = rules.review_line(channel);
                self.inner
                    .execute(&mut rules, "question", Some(channel), actions)?;
            }
            None => {
                if let (true, false, Some(e)) = (off_screen, muted, shown_entry) {
                    ch.read_from(channel, Some(e))?;
                }
            }
        }
        Ok(moved)
    }

    /// Whether `channel` has a question set the screen can show (#323).
    pub fn has_question_set(&self, channel: &str) -> bool {
        self.lock().has_question_set(channel)
    }

    /// Whether `shown`, a question as the terminal shows it, is one of the
    /// channel's question set.
    pub fn asks(&self, channel: &str, shown: Shown) -> bool {
        self.lock().asks(channel, shown)
    }

    /// Up (`control restart` without a channel, #283): when the session Up
    /// aims at (L2's target: the engaged one, else the focused one, else
    /// the one written last) has a question set, its message is read again
    /// from the top with question 1 (the set's entry shows question 1
    /// again) and the session is returned. Otherwise it is L2's
    /// `control(Restart)` (the message being read again from the top, #299,
    /// or while idle the engaged session's) and `None` is returned; for a
    /// muted session nothing is read and its set stays where it is.
    pub fn restart(&self) -> Result<Option<String>> {
        let mut rules = self.lock();
        let ch = &self.inner.channels;
        if let Some(target) = self.targets().into_iter().next() {
            let entry = rules.question_entry(&target);
            let present = !ch.is_muted(&target)
                && entry.is_some_and(|e| {
                    ch.channel(&target)
                        .is_some_and(|c| c.entries().iter().any(|x| x.id == e))
                });
            if present {
                if let Some(nav) = rules.rewind_questions(&target) {
                    self.inner.trace(
                        "restart",
                        Some(&target),
                        Traced::Note(Note {
                            channel: Some(target.clone()),
                            kind: "question",
                            what: format!(
                                "the message again from the top, then question 1 of {}",
                                nav.size
                            ),
                            text: None,
                        }),
                    );
                    ch.revise(&target, nav.entry, &nav.text);
                    if ch.read_from(&target, None)? {
                        return Ok(Some(target));
                    }
                }
            }
        }
        drop(rules);
        ch.control(Control::Restart, None)?;
        Ok(None)
    }

    /// Back one section (#299, a tap on Up): L2's `back` while a session's
    /// text is read, else Up (`restart`: the engaged session's message
    /// again, with question 1 when it has a question set).
    pub fn back(&self) -> Result<Back> {
        if self.inner.channels.reading_entry() {
            return Ok(self.inner.channels.back()?);
        }
        self.restart()?;
        Ok(Back::Replay)
    }

    /// The session being read, when the entry playing shows its question
    /// set (#307).
    fn on_question(&self, rules: &Rules) -> Option<String> {
        let (ch, entry) = self.inner.channels.reading()?;
        (rules.question_entry(&ch) == Some(entry)).then_some(ch)
    }

    /// A tap on Left (#307): back one section. On question 2 or later of
    /// a set (also after it was read), the question before; else `back`
    /// (on question 1 that is the message's last sentence; while nothing
    /// is read, the message again).
    pub fn previous_section(&self) -> Result<Section> {
        let rules = self.lock();
        // The session in focus: the one reading, else the engaged one. Past
        // question 1 of its set the tap goes to the question before, also
        // while nothing is read (#283's Left) and whatever is in flight as
        // an item ends (#321: a tap as question 2 ended replayed the whole
        // message).
        // While the text before the set is read (a `control back` from
        // question 2 leaves the set there), the tap goes back in the text.
        let (target, before_set) = match self.inner.channels.reading() {
            Some((ch, entry)) => {
                let before = rules.question_entry(&ch).is_some_and(|q| {
                    self.inner.channels.channel(&ch).is_some_and(|c| {
                        let at = |id| c.entries().iter().position(|e| e.id == id);
                        matches!((at(entry), at(q)), (Some(e), Some(q)) if e < q)
                    })
                });
                (Some(ch), before)
            }
            None => (self.targets().into_iter().next(), false),
        };
        let later = !before_set
            && target.is_some_and(|ch| rules.question_set(&ch).is_some_and(|(i, _)| i > 0));
        drop(rules);
        if later {
            if let Some((ch, nav)) = self.question(Step::Previous)? {
                return Ok(Section::Question(ch, nav));
            }
        }
        Ok(Section::Back(self.back()?))
    }

    /// A tap on Right (#307): on one section. On a question of a set, the
    /// next question (`edge` on the last); else L2's `forward` (from the
    /// message's last sentence that is its question set, the entry after
    /// it). While nothing is read, question 1 of a set (as `question`).
    pub fn next_section(&self) -> Result<Section> {
        let rules = self.lock();
        let on_question = self.on_question(&rules).is_some();
        let reading = self.inner.channels.reading().is_some();
        drop(rules);
        if on_question || !reading {
            return Ok(match self.question(Step::Next)? {
                Some((ch, nav)) => Section::Question(ch, nav),
                None => Section::Forward(Forward::Nothing),
            });
        }
        Ok(Section::Forward(self.inner.channels.forward()?))
    }

    /// `skip_message` from the text (`reading`) before a set read in order
    /// (`question_step` off), whose question is still unread.
    fn skip_to_read_set(&self, rules: &Rules, ch: &str, reading: u64) -> Result<Option<Nav>> {
        let Some((entry, index, size)) = rules.read_set_entry(ch) else {
            return Ok(None);
        };
        let in_text = rules.first_set_entry(ch).is_some_and(|e| reading < e);
        let text = self.inner.channels.channel(ch).and_then(|c| {
            let unread = &c.entries()[c.cursor()..];
            unread
                .iter()
                .find(|e| e.id == entry)
                .map(|e| e.text.clone())
        });
        let Some(text) = text.filter(|_| in_text) else {
            return Ok(None);
        };
        self.inner.trace(
            "question",
            Some(ch),
            Traced::Note(Note {
                channel: Some(ch.to_string()),
                kind: "question",
                what: format!("question {} of {size}", index + 1),
                text: None,
            }),
        );
        let moved = self.inner.channels.read_from(ch, Some(entry))?;
        Ok(moved.then_some(Nav {
            entry,
            text,
            index,
            size,
            edge: false,
        }))
    }

    /// A hold on Right (#307): the rest of the message is skipped. From
    /// its text, a question set that follows is read from question 1 (a
    /// set a host follows on screen: from the question shown there);
    /// else the session being read is flushed (only that one, whatever
    /// the flush scope) and reading goes on as after the flush hotkey.
    pub fn skip_message(&self) -> Result<Skip> {
        let rules = self.lock();
        let Some((ch, entry)) = self.inner.channels.reading() else {
            return Ok(Skip::Nothing);
        };
        if let Some(nav) = self.skip_to_read_set(&rules, &ch, entry)? {
            return Ok(Skip::Questions(ch, nav));
        }
        let questions = self.on_question(&rules).is_none()
            && rules.question_entry(&ch).is_some_and(|e| {
                self.inner
                    .channels
                    .channel(&ch)
                    .is_some_and(|c| c.entries()[c.cursor()..].iter().any(|x| x.id == e))
            });
        drop(rules);
        if questions {
            if let Some((ch, nav)) = self.question(Step::Next)? {
                return Ok(Skip::Questions(ch, nav));
            }
        }
        Ok(Skip::Flushed(self.flush_in(false)?))
    }

    /// `channel`'s question set: the current question (0-based) and its
    /// size (#283).
    pub fn question_set(&self, channel: &str) -> Option<(usize, usize)> {
        self.lock().question_set(channel)
    }

    /// What the flush hotkey skips (#228).
    pub fn set_flush_scope(&self, scope: FlushScope) {
        self.lock().settings.flush_scope = scope;
    }

    /// Step through questions (#320): on, a question set reads question 1
    /// and waits; off, every question is read in order. Applies to the
    /// next set.
    pub fn set_question_step(&self, on: bool) {
        self.lock().settings.question_step = on;
    }

    pub fn settings(&self) -> Settings {
        self.lock().settings.clone()
    }

    pub fn awaiting(&self, channel: &str) -> bool {
        self.lock().awaiting(channel)
    }

    /// 0, 1 or 2. Muting also silences what is queued and playing.
    pub fn set_mute_level(&self, level: u8) -> Result<()> {
        if level > settings::MUTE_LEVEL_MAX {
            return Err(Error::BadValue(format!(
                "mute_level is 0 to {}",
                settings::MUTE_LEVEL_MAX
            )));
        }
        let done = self.apply("mute_level", None, |r| Ok(r.set_mute_level(level)));
        self.inner.mute_level.store(level, Ordering::SeqCst);
        if level >= 2 {
            // Waiting earcons will not play: free their slots (#238).
            let mut schedule = self.inner.lock_schedule();
            self.inner.epoch.fetch_add(1, Ordering::SeqCst);
            schedule.drop_waiting(Instant::now());
        }
        done.map(|_| ())
    }

    pub fn set_verbosity(&self, v: Verbosity) {
        self.lock().settings.verbosity = v;
    }

    /// When a turn's prose is spoken (#222).
    pub fn set_read_mode(&self, m: ReadMode) {
        self.lock().settings.read_mode = m;
    }

    pub fn set_minqueue(&self, n: usize) -> Result<()> {
        if n > settings::MINQUEUE_MAX {
            return Err(Error::BadValue(format!(
                "minqueue is 0 to {}",
                settings::MINQUEUE_MAX
            )));
        }
        self.lock().settings.minqueue = n;
        Ok(())
    }

    /// Replace the summary settings. Turning summaries off does not cancel
    /// work already out; prose kept for a summary that has not gone out is
    /// read as it is.
    pub fn set_summaries(&self, s: SummarySettings) -> Result<()> {
        if s.enabled && self.inner.summarizer.is_none() {
            return Err(Error::NoSummarizer);
        }
        let (lo, hi) = settings::SUMMARY_TIMEOUT_S;
        if !(lo..=hi).contains(&s.timeout_s) {
            return Err(Error::BadValue(format!(
                "summaries.timeout is {lo} to {hi} seconds"
            )));
        }
        if s.settle_ms > settings::SUMMARY_SETTLE_MS_MAX {
            return Err(Error::BadValue(format!(
                "summaries.settle_ms is 0 to {}",
                settings::SUMMARY_SETTLE_MS_MAX
            )));
        }
        if s.model.trim().is_empty() {
            return Err(Error::BadValue("summaries.model is empty".into()));
        }
        self.lock().settings.summaries = s;
        Ok(())
    }

    /// Every earcon played from now on (dropping the stream unsubscribes;
    /// senders of streams that went away are pruned at the next earcon or
    /// subscription).
    pub fn subscribe(&self) -> EarconStream {
        let (tx, rx) = channel();
        let alive = Arc::new(());
        let mut subs = self
            .inner
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        subs.retain(|s| s.alive.strong_count() > 0);
        subs.push(Subscriber {
            tx,
            alive: Arc::downgrade(&alive),
        });
        EarconStream { rx, _alive: alive }
    }

    /// Earcon subscribers held now (tests).
    pub fn subscribers(&self) -> usize {
        self.inner
            .subscribers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// The pure rules' summary state of a channel (diagnostics, tests).
    pub fn summary_state(&self, channel: &str) -> Option<(bool, usize, usize, u32)> {
        self.lock().summary_state(channel)
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, Rules> {
        // A panic under the lock already failed a test; keep serving.
        self.rules.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the reader's engine takes whole messages (#235), for the
    /// rules' next call.
    fn sync_whole(&self, rules: &mut Rules) {
        let whole = self.channels.reader().send_mode() == sonara_reader::SendMode::Message;
        rules.set_whole_messages(whole);
    }

    /// Text is about to be skipped (a flush, a stop, a mute): a question set
    /// whose entry is still unread was not heard, so its navigation starts
    /// at question 1 (#283). Over-marking is harmless: a set whose entry
    /// survives unread is still not heard.
    fn skipping_sets(&self, rules: &mut Rules) {
        for id in self.unread_sets(rules) {
            rules.questions_unheard(&id);
        }
    }

    /// The sessions whose question set's entry is still unread.
    fn unread_sets(&self, rules: &Rules) -> Vec<String> {
        rules
            .channels()
            .into_iter()
            .filter(|id| {
                rules.question_entry(id).is_some_and(|entry| {
                    self.channels
                        .channel(id)
                        .is_some_and(|c| c.entries()[c.cursor()..].iter().any(|e| e.id == entry))
                })
            })
            .collect()
    }

    /// After a skip that may spare some sessions (a flush, #228): of the
    /// sets `before` found unread, those no longer unread were skipped, so
    /// their navigation starts at question 1 (#283). One still unread is
    /// read later as usual.
    fn skipped_sets(&self, rules: &mut Rules, before: &[String]) {
        let still = self.unread_sets(rules);
        for id in before.iter().filter(|id| !still.contains(id)) {
            rules.questions_unheard(id);
        }
    }

    /// Report to the trace hook, if any.
    fn trace(&self, source: &str, channel: Option<&str>, what: Traced) {
        let hook = self.trace.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(hook) = hook {
            hook(&Trace {
                source: source.to_string(),
                channel: channel.map(str::to_string),
                what,
            });
        }
    }

    fn lock_seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_schedule(&self) -> MutexGuard<'_, sequencer::Schedule> {
        self.schedule.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Take a key sound's slot in the earcon schedule before it plays, so
    /// what is scheduled meanwhile waits for it (`AFTER_KEY`).
    fn reserve_key(&self, e: Earcon) {
        let clip = self.earcons.clip(e);
        self.lock_schedule().key_sound(
            sequencer::length(clip.samples.len(), clip.sample_rate),
            Instant::now(),
        );
    }

    /// Play an earcon once the one playing ended (#238, module docs): at
    /// once when none is, else on the earcon thread. A key's sound always
    /// plays at once (#338). Returns what to trace: the earcon, or why a
    /// burst dropped it.
    fn queue(self: &Arc<Self>, e: Earcon) -> Result<Traced> {
        let clip = self.earcons.clip(e);
        if e.is_key() {
            // Not queued, but what follows it waits for it (`AFTER_KEY`).
            self.lock_schedule().key_sound(
                sequencer::length(clip.samples.len(), clip.sample_rate),
                Instant::now(),
            );
            self.sound(e, &clip)?;
            return Ok(Traced::Earcon(e));
        }
        let len = sequencer::length(clip.samples.len(), clip.sample_rate);
        let now = Instant::now();
        let mut schedule = self.lock_schedule();
        let start = match schedule.admit(e, len, now) {
            Ok(start) => start,
            Err(why) => return Ok(Traced::EarconDropped { earcon: e, why }),
        };
        if start <= now && self.deferred.load(Ordering::SeqCst) == 0 {
            // Played at once, so not late: only the earcon thread wakes late.
            self.sound(e, &clip)?;
            return Ok(Traced::Earcon(e));
        }
        let mut player = self.player.lock().unwrap_or_else(|p| p.into_inner());
        if player.is_none() {
            let (tx, rx) = channel();
            let weak = Arc::downgrade(self);
            let started = std::thread::Builder::new()
                .name("sonara-earcons".into())
                .spawn(move || earcon_thread(weak, rx));
            if started.is_err() {
                // No thread to wait on: heard over the other, not lost.
                self.sound(e, &clip)?;
                return Ok(Traced::Earcon(e));
            }
            *player = Some(tx);
        }
        self.deferred.fetch_add(1, Ordering::SeqCst);
        let job = Deferred {
            earcon: e,
            clip,
            start,
            epoch: self.epoch.load(Ordering::SeqCst),
        };
        // The thread lives as long as the agent, so the send cannot fail.
        if player.as_ref().is_some_and(|tx| tx.send(job).is_err()) {
            self.deferred.fetch_sub(1, Ordering::SeqCst);
        }
        Ok(Traced::Earcon(e))
    }

    /// Hold the announcement until `until`, when a late earcon moved it.
    fn hold_until(&self, until: Option<Instant>) {
        if let Some(until) = until {
            if let Err(err) = self.channels.reader().hold_start(until) {
                eprintln!("[agent] hold the announcement: {err}");
            }
        }
    }

    /// Play a clip now and report it to the subscribers.
    fn sound(&self, e: Earcon, clip: &PcmChunk) -> Result<()> {
        self.channels
            .reader()
            .play_clip(clip.samples.clone(), clip.sample_rate)?;
        self.subscribers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|s| s.alive.strong_count() > 0 && s.tx.send(e).is_ok());
        Ok(())
    }

    fn forget_seen(&self, channel: &str) {
        self.lock_seen().at.remove(channel);
    }

    /// A message for `channel` (or a setting): note it, and now and then
    /// free the turn state of channels silent for `forget_after` (module
    /// docs). Called with the rules locked.
    fn seen(&self, rules: &mut Rules, channel: Option<&str>) {
        let now = Instant::now();
        let mut seen = self.lock_seen();
        if let Some(c) = channel {
            seen.at.insert(c.to_string(), now);
        }
        let every = SWEEP_EVERY.min(self.forget_after);
        if now.duration_since(seen.swept) < every {
            return;
        }
        seen.swept = now;
        // A channel whose turn state went in an earlier sweep but which was
        // busy then is only known by its `seen` entry.
        let mut dead: Vec<String> = rules.channels();
        dead.extend(seen.at.keys().cloned());
        dead.sort();
        dead.dedup();
        dead.retain(|c| {
            seen.at
                .get(c)
                .is_none_or(|t| now.duration_since(*t) >= self.forget_after)
        });
        if dead.is_empty() {
            return;
        }
        let focused = self.channels.focused();
        let engaged = self.channels.engaged();
        for c in dead {
            rules.close(&c);
            let Some(ch) = self.channels.channel(&c) else {
                seen.at.remove(&c);
                continue;
            };
            let busy = focused.as_deref() == Some(c.as_str())
                || engaged.as_deref() == Some(c.as_str())
                || ch.pending() > 0;
            if busy {
                // A later sweep closes it.
                seen.at.entry(c).or_insert(now);
            } else {
                let _ = self.channels.close(&c);
                seen.at.remove(&c);
            }
        }
    }

    /// Read what waited only for summaries that were cancelled
    /// (`Rules::land_dead`).
    fn land_dead(self: &Arc<Self>, rules: &mut Rules) {
        let actions = rules.land_dead();
        if let Err(e) = self.execute(rules, "summary", None, actions) {
            eprintln!("[agent] the summaries behind a cancelled one: {e}");
        }
    }

    /// Trace the rules' notes, then carry out actions in order; the first
    /// error is returned after the rest were tried (a failed speak must not
    /// lose a later decision).
    fn execute(
        self: &Arc<Self>,
        rules: &mut Rules,
        source: &str,
        channel: Option<&str>,
        actions: Vec<Action>,
    ) -> Result<()> {
        for n in rules.take_notes() {
            let ch = n.channel.clone();
            self.trace(source, ch.as_deref().or(channel), Traced::Note(n));
        }
        let mut first = Ok(());
        for a in actions {
            if let Err(e) = self.carry_out(rules, source, a) {
                if first.is_ok() {
                    first = Err(e);
                }
            }
        }
        first
    }

    /// A question of a set the screen is followed for (#323) is set aside
    /// in L2 unless it is the one on screen.
    fn follow_screen(&self, rules: &Rules, channel: &str) {
        for (entry, aside) in rules.read_set_aside(channel) {
            self.channels.set_aside(channel, entry, aside);
        }
    }

    /// Why text added to `channel` may wait (for the trace).
    fn waits(&self, channel: &str, release: bool) -> Option<&'static str> {
        let ch = &self.channels;
        if ch.is_muted(channel) {
            return Some("the session is muted");
        }
        let gated = ch.focus_only() && ch.focused().is_some_and(|f| f != channel) && !release;
        gated.then_some("background policy earcon_only: read once the session is focused")
    }

    fn carry_out(self: &Arc<Self>, rules: &mut Rules, source: &str, a: Action) -> Result<()> {
        let ch = &self.channels;
        let origin = |kind| Origin {
            kind,
            source: source.to_string(),
        };
        match a {
            Action::Speak {
                channel,
                text,
                decision,
                release,
                kind,
            } => {
                let spoken = ch.add_with(&channel, &text, origin(kind), decision)?;
                if kind == "question" {
                    // The entry that shows a question set (#283).
                    rules.bind_question(&channel, spoken.entry, false);
                    self.follow_screen(rules, &channel);
                }
                if decision {
                    ch.prioritize(&channel)?;
                }
                if release {
                    ch.authorize(&channel)?;
                }
                let waits = self.waits(&channel, release);
                self.trace(
                    source,
                    Some(&channel),
                    Traced::Spoken {
                        kind,
                        entry: spoken.entry,
                        text,
                        decision,
                        waits,
                    },
                );
            }
            Action::Store {
                channel,
                text,
                decision,
                kind,
            } => {
                let stored = ch.store(&channel, &text, origin(kind), decision)?;
                if kind == "question" {
                    rules.bind_question(&channel, stored.entry, true);
                    self.follow_screen(rules, &channel);
                }
                self.trace(
                    source,
                    Some(&channel),
                    Traced::Stored {
                        kind,
                        entry: stored.entry,
                        text,
                        decision,
                        level: rules.settings.mute_level,
                    },
                );
            }
            Action::Earcon(e) => {
                let traced = self.queue(e)?;
                self.trace(source, None, traced);
            }
            Action::Wipe { channel, resume } => {
                if ch.channel(&channel).is_none() {
                    return Ok(());
                }
                let reason = if resume { "turn_start" } else { "answered" };
                self.trace(source, Some(&channel), Traced::Wiped { reason });
                let engaged = ch.engaged().as_deref() == Some(channel.as_str());
                ch.control_because(Control::Stop, Some(&channel), reason)?;
                if resume && engaged {
                    let st = ch.reader().state()?;
                    if st.paused && st.now_playing.is_some() {
                        ch.control(Control::Play, None)?;
                    }
                }
            }
            Action::EndBatch { channel } => ch.end_batch(&channel),
            Action::Silence => {
                self.skipping_sets(rules);
                self.trace(source, None, Traced::Wiped { reason: "mute" });
                ch.control_because(Control::Stop, None, "mute")?
            }
            Action::Summarize(job) => self.summarize(rules, job),
            Action::Timer { after, timer } => {
                let weak = Arc::downgrade(self);
                let _ = std::thread::Builder::new()
                    .name("sonara-agent-timer".into())
                    .spawn(move || {
                        std::thread::sleep(after);
                        if let Some(inner) = weak.upgrade() {
                            inner.fire(&timer);
                        }
                    });
            }
        }
        Ok(())
    }

    fn fire(self: &Arc<Self>, timer: &Timer) {
        let mut rules = self.lock();
        self.sync_whole(&mut rules);
        let focused = self.channels.focused();
        let actions = rules.fire(timer, focused.as_deref());
        if let Err(e) = self.execute(&mut rules, "timer", None, actions) {
            eprintln!("[agent] timer {timer:?}: {e}");
        }
    }

    fn summarize(self: &Arc<Self>, rules: &Rules, job: Job) {
        let settings = rules.settings.summaries.clone();
        let summarizer = self.summarizer.clone();
        let weak: Weak<Inner> = Arc::downgrade(self);
        let spawned = std::thread::Builder::new()
            .name("sonara-summary".into())
            .spawn({
                let job = job.clone();
                move || {
                    let result = match &summarizer {
                        Some(s) => s.summarize(&job.text, &settings),
                        None => Err("no summarizer".into()),
                    };
                    if let Err(reason) = &result {
                        eprintln!("[summary] {reason}");
                    }
                    if let Some(inner) = weak.upgrade() {
                        inner.digest_done(&job, result);
                    }
                }
            });
        if spawned.is_err() {
            // No worker will answer: land it now as a failed summary, so
            // the raw text is still spoken and later summaries are not
            // parked behind it.
            let weak = Arc::downgrade(self);
            std::thread::spawn(move || {
                if let Some(inner) = weak.upgrade() {
                    inner.digest_done(&job, Err("no summarizer thread".into()));
                }
            });
        }
    }

    fn digest_done(self: &Arc<Self>, job: &Job, result: std::result::Result<String, String>) {
        let mut rules = self.lock();
        self.sync_whole(&mut rules);
        let actions = match result {
            Ok(s) => rules.digest_done(job, Some(s)),
            Err(reason) if reason == summarizer::SKIPPED => rules.digest_done(job, None),
            Err(_) => rules.digest_failed(job),
        };
        if let Err(e) = self.execute(&mut rules, "summary", Some(&job.channel), actions) {
            eprintln!("[agent] summary for {}: {e}", job.channel);
        }
    }
}

/// The earcon thread (#238): plays each waiting earcon at its start time,
/// in order. One queued before mute level 2 came is not played and is
/// traced as dropped. It holds the agent weakly and ends with it.
fn earcon_thread(agent: Weak<Inner>, inbox: Receiver<Deferred>) {
    // Whether `job` is still to be played; when not, trace and count it.
    let keep = |inner: &Inner, job: &Deferred| {
        let muted = inner.mute_level.load(Ordering::SeqCst) >= 2
            || inner.epoch.load(Ordering::SeqCst) != job.epoch;
        if muted {
            inner.trace(
                "earcon",
                None,
                Traced::EarconDropped {
                    earcon: job.earcon,
                    why: sequencer::MUTED,
                },
            );
            inner.deferred.fetch_sub(1, Ordering::SeqCst);
        }
        !muted
    };
    while let Ok(job) = inbox.recv() {
        match agent.upgrade() {
            Some(inner) if !keep(&inner, &job) => continue,
            Some(_) => {}
            None => return,
        }
        // Wait for its start, which moves when an earcon before it started
        // late.
        let inner = loop {
            let Some(inner) = agent.upgrade() else {
                return;
            };
            let wait = inner
                .lock_schedule()
                .start_of(job.start)
                .saturating_duration_since(Instant::now());
            if wait.is_zero() {
                break inner;
            }
            drop(inner);
            std::thread::sleep(wait);
        };
        if keep(&inner, &job) {
            if let Err(e) = inner.sound(job.earcon, &job.clip) {
                eprintln!("[agent] {} earcon: {e}", job.earcon.as_str());
            }
            let held = inner.lock_schedule().started(job.start, Instant::now());
            inner.hold_until(held);
            inner.deferred.fetch_sub(1, Ordering::SeqCst);
        }
    }
}
