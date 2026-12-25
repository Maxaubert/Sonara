//! What happens to other apps' audio while speech plays: the audio mode
//! (`off`, `duck`, `pause`), the duck level, and the rules for engaging and
//! restoring, driven by L1 state events.
//!
//! - Engage (duck or pause) when an item is being read: playing, not paused
//!   and not muted.
//! - Restore at once on pause, mute, a mode change and when disarmed (no
//!   client needs the extension any more); restore after a short grace when
//!   the reader goes idle, so the gap between two messages does not bring
//!   the other apps up and down again.
//! - `shutdown` (the runtime exits) restores and waits for it; a crash is
//!   covered by the crash-restore files and the startup sweep (`recover`).
//!
//! Product rule: never leave other apps ducked or paused. All platform
//! work runs on one worker thread, where the platform objects are created
//! (COM).
//!
//! Every engage and restore that touched an app is reported as one line
//! (`AudioConfig::log`, #217): `media pause apps=<names> (reason: reading
//! item=<id> session=<label>)`, `media resume apps=<names> (reason: idle)`,
//! `duck apps=<names> level=<n> (reason: ...)`, `restore apps=<names>
//! (reason: ...)`, failures, and the startup sweep.
use crate::ducking::{app_names, Ducker};
use crate::log::{self as activity, LogFn};
use crate::pausing::MediaPauser;
use crate::platform::Platform;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// Other apps' audio while Sonara speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioMode {
    Off,
    Duck,
    Pause,
}

impl AudioMode {
    pub fn parse(s: &str) -> Option<AudioMode> {
        Some(match s {
            "off" => AudioMode::Off,
            "duck" => AudioMode::Duck,
            "pause" => AudioMode::Pause,
            _ => return None,
        })
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            AudioMode::Off => "off",
            AudioMode::Duck => "duck",
            AudioMode::Pause => "pause",
        }
    }
}

/// The level other apps keep while ducked, in percent (the Python default).
pub const DEFAULT_DUCK_LEVEL: u8 = 30;
/// How long the reader may be idle before other apps come back.
pub const IDLE_GRACE: Duration = Duration::from_millis(400);
/// How long a step-mode wait at a code line (#295) keeps other apps as
/// they are before they come back: stepping through a block does not
/// bring them up and down on every line, and a user who walks away does
/// not leave them ducked or paused.
pub const STEP_GRACE: Duration = Duration::from_secs(30);

/// How long the runtime exit waits for the restore (#16). A media app that
/// never answers holds the worker for at most `win::CALL_TIMEOUT` per call,
/// and Windows gives a session end about 5 s.
pub const SHUTDOWN_WAIT: Duration = Duration::from_secs(4);

/// How often the crash record of paused media gets a new time, so its age
/// (`pausing::PENDING_MAX_AGE`) counts from the end of a long reading.
pub const PAUSE_REFRESH: Duration = Duration::from_secs(60);

/// When a restore or resume that failed is tried again while nothing is
/// read: these waits one after the other, then not until the next command.
pub const RETRY_AFTER: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(60),
];

/// How often a session that may report its pause or resume late is looked
/// at again (`MediaPauser::awaits_late`).
const LATE_POLL: Duration = Duration::from_millis(200);

/// How long the exit waits for media whose pause was not reported yet.
const SETTLE_AT_EXIT: Duration = Duration::from_secs(1);

/// File names in the state folder.
pub const DUCK_STATE: &str = "duck_state.json";
pub const PAUSE_STATE: &str = "pause_state.json";

/// What the reader is doing, as far as other apps' audio is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Nothing to read.
    Idle,
    /// An item is current but silent (paused or muted).
    Held,
    /// Waiting at a code line in step mode (#295): restored after
    /// `STEP_GRACE`.
    Stepping,
    /// An item is being read aloud.
    Speaking,
}

impl Activity {
    pub fn of(state: &sonara_reader::State) -> Activity {
        match &state.now_playing {
            None => Activity::Idle,
            Some(_) if state.stepping && !state.muted => Activity::Stepping,
            Some(_) if state.paused || state.muted => Activity::Held,
            Some(_) => Activity::Speaking,
        }
    }
}

pub struct AudioConfig {
    /// Where the crash-restore files live (`<home>\state`).
    pub state_dir: PathBuf,
    /// Processes never ducked (this runtime's own pid).
    pub exclude_pids: Vec<u32>,
    pub idle_grace: Duration,
    /// How long `shutdown` waits for the worker (`SHUTDOWN_WAIT`).
    pub shutdown_wait: Duration,
    /// How often the time of the pause record is renewed (`PAUSE_REFRESH`).
    pub pause_refresh: Duration,
    /// Where the activity lines go (else stderr).
    pub log: Option<LogFn>,
}

impl AudioConfig {
    pub fn new(state_dir: PathBuf) -> Self {
        AudioConfig {
            state_dir,
            exclude_pids: vec![std::process::id()],
            idle_grace: IDLE_GRACE,
            shutdown_wait: SHUTDOWN_WAIT,
            pause_refresh: PAUSE_REFRESH,
            log: None,
        }
    }

    /// Report the activity lines to `log`.
    pub fn with_log(mut self, log: Option<LogFn>) -> Self {
        self.log = log;
        self
    }
}

/// A snapshot for `get` and tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Status {
    pub mode: AudioMode,
    pub duck_level: u8,
    pub armed: bool,
    pub activity: Activity,
    pub ducked: bool,
    pub paused: bool,
}

enum Cmd {
    /// The activity, with why when speaking (the item read, for the log).
    Activity(Activity, Option<String>),
    /// The mode in the status changed.
    Mode,
    Level(u8),
    /// The armed flag in the status changed.
    Arm,
    /// The startup crash sweep; acknowledged when done.
    Recover(Sender<()>),
    /// Acknowledged once every earlier command was carried out.
    Sync(Sender<()>),
    Shutdown(Sender<()>),
}

pub struct AudioControl {
    tx: Mutex<Option<Sender<Cmd>>>,
    status: Arc<Mutex<Status>>,
    worker: Mutex<Option<JoinHandle<()>>>,
    shutdown_wait: Duration,
    log: Option<LogFn>,
}

impl AudioControl {
    /// Start the worker, disarmed, mode `off`.
    pub fn new(platform: &Platform, config: AudioConfig) -> AudioControl {
        let status = Arc::new(Mutex::new(Status {
            mode: AudioMode::Off,
            duck_level: DEFAULT_DUCK_LEVEL,
            armed: false,
            activity: Activity::Idle,
            ducked: false,
            paused: false,
        }));
        let (tx, rx) = mpsc::channel();
        let audio = platform.audio.clone();
        let media = platform.media.clone();
        let can_duck = platform.duck;
        let st = status.clone();
        let shutdown_wait = config.shutdown_wait;
        let log = config.log.clone();
        let worker = std::thread::Builder::new()
            .name("sonara-system-audio".into())
            .spawn(move || {
                let w = Worker {
                    ducker: Ducker::new(audio(), config.state_dir.join(DUCK_STATE))
                        .with_log(config.log.clone()),
                    pauser: MediaPauser::new(media(), config.state_dir.join(PAUSE_STATE))
                        .with_log(config.log.clone()),
                    exclude: config.exclude_pids,
                    can_duck,
                    grace: config.idle_grace,
                    status: st,
                    idle_since: None,
                    log: config.log,
                    reason: None,
                    pause_refresh: config.pause_refresh,
                    refreshed: Instant::now(),
                    retry_at: None,
                    retries: 0,
                };
                w.run(rx);
            })
            .expect("spawn the audio worker");
        AudioControl {
            tx: Mutex::new(Some(tx)),
            status,
            worker: Mutex::new(Some(worker)),
            shutdown_wait,
            log,
        }
    }

    fn send(&self, c: Cmd) -> bool {
        let tx = self.tx.lock().unwrap_or_else(|p| p.into_inner());
        tx.as_ref().map(|t| t.send(c).is_ok()).unwrap_or(false)
    }

    fn call(&self, make: impl FnOnce(Sender<()>) -> Cmd) {
        let (ack, done) = mpsc::channel();
        if self.send(make(ack)) {
            let _ = done.recv();
        }
    }

    pub fn status(&self) -> Status {
        *self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn update(&self, f: impl FnOnce(&mut Status)) {
        f(&mut self.status.lock().unwrap_or_else(|p| p.into_inner()));
    }

    /// Restore what a previous runtime left ducked or paused (the startup
    /// sweep). Waits until done.
    pub fn recover(&self) {
        self.call(Cmd::Recover);
    }

    pub fn set_activity(&self, a: Activity) {
        self.send(Cmd::Activity(a, None));
    }

    /// As `set_activity`, with why other apps would be engaged (the log
    /// line of an engage carries it).
    pub fn set_activity_because(&self, a: Activity, reason: Option<String>) {
        self.send(Cmd::Activity(a, reason));
    }

    /// The mode in force again changes nothing: other apps are not brought
    /// back and engaged once more.
    pub fn set_mode(&self, mode: AudioMode) {
        let mut changed = false;
        self.update(|s| changed = std::mem::replace(&mut s.mode, mode) != mode);
        if changed {
            self.send(Cmd::Mode);
        }
    }

    pub fn set_duck_level(&self, level: u8) {
        let level = level.min(100);
        self.update(|s| s.duck_level = level);
        self.send(Cmd::Level(level));
    }

    /// Armed: engage while speaking. Disarming restores at once.
    pub fn arm(&self, on: bool) {
        self.update(|s| s.armed = on);
        self.send(Cmd::Arm);
    }

    /// Wait until every earlier call was carried out.
    pub fn sync(&self) {
        self.call(Cmd::Sync);
    }

    /// Follow a reader's events: each `State` sets the activity. `initial`
    /// is the reader's state read after subscribing (a subscription sends
    /// none), so following mid-item engages at once. The thread ends with
    /// the event stream or this control.
    pub fn follow(
        self: &Arc<Self>,
        events: Receiver<sonara_reader::Event>,
        initial: Option<&sonara_reader::State>,
    ) {
        let me = Arc::downgrade(self);
        let first = initial.map(|s| (Activity::of(s), activity::reading_reason(s)));
        let _ = std::thread::Builder::new()
            .name("sonara-system-events".into())
            .spawn(move || {
                // Sent from this thread before any event, so a newer event
                // queued meanwhile still has the last word.
                let mut last = None;
                if let Some((a, why)) = first {
                    match me.upgrade() {
                        Some(c) => c.set_activity_because(a, why.clone()),
                        None => return,
                    }
                    last = Some((a, why));
                }
                while let Ok(e) = events.recv() {
                    let sonara_reader::Event::State(s) = e else {
                        continue;
                    };
                    // A new item read without a gap keeps the activity but
                    // changes the reason the next engage is logged with.
                    let now = (Activity::of(&s), activity::reading_reason(&s));
                    if last.as_ref() == Some(&now) {
                        continue;
                    }
                    let (a, why) = now.clone();
                    last = Some(now);
                    match me.upgrade() {
                        Some(c) => c.set_activity_because(a, why),
                        None => return,
                    }
                }
            });
    }

    /// Restore everything and stop the worker; later calls do nothing.
    /// Waits at most `shutdown_wait` (#16): a worker held by a media app
    /// that never answers is left to finish on its own.
    pub fn shutdown(&self) {
        let (ack, done) = mpsc::channel();
        let finished =
            self.send(Cmd::Shutdown(ack)) && done.recv_timeout(self.shutdown_wait).is_ok();
        self.tx.lock().unwrap_or_else(|p| p.into_inner()).take();
        let worker = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(w) = worker {
            if finished {
                let _ = w.join();
            } else {
                activity::emit(
                    self.log.as_ref(),
                    "restore did not finish in time: the audio worker is busy",
                );
            }
        }
    }
}

impl Drop for AudioControl {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct Worker {
    ducker: Ducker,
    pauser: MediaPauser,
    exclude: Vec<u32>,
    /// `Platform::duck`: where ducking is unavailable (macOS), `duck` mode
    /// pauses media instead.
    can_duck: bool,
    grace: Duration,
    status: Arc<Mutex<Status>>,
    /// When the reader went idle while engaged (the grace runs from here).
    idle_since: Option<Instant>,
    log: Option<LogFn>,
    /// Why the reader speaks (the item read), for the engage lines.
    reason: Option<String>,
    pause_refresh: Duration,
    /// When the pause record got its time.
    refreshed: Instant,
    /// When what is still owed is tried again (`RETRY_AFTER`), and how
    /// often that was done since the last command.
    retry_at: Option<Instant>,
    retries: usize,
}

impl Worker {
    fn snapshot(&self) -> Status {
        *self.status.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn publish(&self) {
        let mut s = self.status.lock().unwrap_or_else(|p| p.into_inner());
        s.ducked = self.ducker.is_ducked();
        s.paused = self.pauser.is_paused();
    }

    fn engaged(&self) -> bool {
        self.ducker.is_ducked() || self.pauser.is_paused()
    }

    fn note(&self, line: &str) {
        activity::emit(self.log.as_ref(), line);
    }

    fn engage_reason(&self) -> String {
        self.reason.clone().unwrap_or_else(|| "reading".into())
    }

    fn duck(&mut self, level: u8, why: &str) {
        self.ducker.duck(&self.exclude, level);
        let apps = app_names(&self.ducker.saved());
        if !apps.is_empty() {
            self.note(&duck_line(&apps, level, why));
        }
    }

    fn restore(&mut self, why: &str) {
        let apps = app_names(&self.ducker.restore());
        self.note_restored(&apps, why);
    }

    fn note_restored(&self, apps: &[String], why: &str) {
        if !apps.is_empty() {
            self.note(&format!(
                "restore apps={} (reason: {why})",
                activity::apps(apps)
            ));
        }
    }

    fn pause(&mut self, why: &str) {
        self.pauser.pause();
        self.refreshed = Instant::now();
        self.note_paused(&self.pauser.paused_apps(), why);
    }

    fn note_paused(&self, apps: &[String], why: &str) {
        if !apps.is_empty() {
            self.note(&format!(
                "media pause apps={} (reason: {why})",
                activity::apps(apps)
            ));
        }
    }

    fn resume(&mut self, why: &str) {
        let apps = self.pauser.resume();
        self.note_resumed(&apps, why);
    }

    fn note_resumed(&self, apps: &[String], why: &str) {
        if !apps.is_empty() {
            self.note(&format!(
                "media resume apps={} (reason: {why})",
                activity::apps(apps)
            ));
        }
    }

    fn restore_all(&mut self, why: &str) {
        if self.ducker.is_ducked() {
            self.restore(why);
        }
        if self.pauser.is_paused() {
            self.resume(why);
        }
        self.idle_since = None;
    }

    /// Try once more what an earlier restore could not do.
    fn retry_volume(&mut self) {
        let apps = app_names(&self.ducker.retry());
        self.note_restored(&apps, "retry");
    }

    /// The same for an earlier resume.
    fn retry_media(&mut self) {
        let apps = self.pauser.retry();
        self.note_resumed(&apps, "retry");
    }

    /// The runtime exits: restore, with a last try for what an earlier
    /// restore left and for media that reports its pause late. The volumes
    /// go first: a media app that hangs holds up the rest.
    fn finish(&mut self) {
        let paused = self.pauser.is_paused();
        self.retry_volume();
        self.restore_all("shutdown");
        if !paused {
            self.retry_media();
        }
        let apps = self.pauser.settle(SETTLE_AT_EXIT);
        self.note_resumed(&apps, "shutdown");
        self.publish();
    }

    /// Other apps are to be ducked or paused now.
    fn wanted(&self, s: &Status) -> bool {
        s.armed && s.activity == Activity::Speaking && s.mode != AudioMode::Off
    }

    /// Plan the next retry: only while nothing is read or engaged (media
    /// must not start over a message) and while something is owed.
    fn plan_retry(&mut self) {
        let owed = !self.ducker.pending().is_empty() || self.pauser.has_pending();
        if !owed || self.engaged() || self.wanted(&self.snapshot()) {
            self.retry_at = None;
        } else if self.retry_at.is_none() {
            self.retry_at = RETRY_AFTER
                .get(self.retries)
                .map(|after| Instant::now() + *after);
        }
    }

    /// How long to wait for a command before `tick` has work; `None`: until
    /// one comes.
    fn next_tick(&self) -> Option<Duration> {
        let grace = self.idle_since.map(|since| {
            self.grace_for(self.snapshot().activity)
                .unwrap_or(self.grace)
                .saturating_sub(since.elapsed())
        });
        let retry = self
            .retry_at
            .map(|at| at.saturating_duration_since(Instant::now()));
        let refresh = self
            .pauser
            .is_paused()
            .then(|| self.pause_refresh.saturating_sub(self.refreshed.elapsed()));
        let late = self.pauser.awaits_late().then_some(LATE_POLL);
        [grace, retry, refresh, late].into_iter().flatten().min()
    }

    /// The work of the timers (the idle grace is `reconcile`'s).
    fn tick(&mut self) {
        if self.retry_at.is_some_and(|at| at <= Instant::now()) {
            self.retry_at = None;
            self.retries += 1;
            self.retry_volume();
            self.retry_media();
        }
        if self.pauser.awaits_late() {
            if self.pauser.is_paused() {
                let apps = self.pauser.pause_late();
                self.note_paused(&apps, &self.engage_reason());
            } else {
                let apps = self.pauser.resume_late();
                self.note_resumed(&apps, "retry");
            }
        }
        if self.pauser.is_paused() && self.refreshed.elapsed() >= self.pause_refresh {
            self.pauser.refresh();
            self.refreshed = Instant::now();
        }
    }

    /// Bring the platform in line with the status.
    fn reconcile(&mut self) {
        let s = self.snapshot();
        if self.wanted(&s) {
            self.idle_since = None;
            let mode = match s.mode {
                AudioMode::Duck if !self.can_duck => AudioMode::Pause,
                m => m,
            };
            match mode {
                AudioMode::Duck => {
                    if self.pauser.is_paused() {
                        self.resume("mode duck");
                    }
                    if !self.ducker.is_ducked() {
                        let why = self.engage_reason();
                        self.duck(s.duck_level, &why);
                    }
                }
                AudioMode::Pause => {
                    if self.ducker.is_ducked() {
                        self.restore("mode pause");
                    }
                    if !self.pauser.is_paused() {
                        let why = self.engage_reason();
                        self.pause(&why);
                    }
                }
                AudioMode::Off => {}
            }
        } else if self.engaged() {
            let wait = self.grace_for(s.activity);
            let grace = s.armed && s.mode != AudioMode::Off && wait.is_some_and(|g| !g.is_zero());
            if !grace {
                self.restore_all(restore_reason(&s));
            } else {
                let since = *self.idle_since.get_or_insert_with(Instant::now);
                if since.elapsed() >= wait.unwrap_or_default() {
                    let why = if s.activity == Activity::Stepping {
                        "step wait"
                    } else {
                        "idle"
                    };
                    self.restore_all(why);
                }
            }
        } else {
            self.idle_since = None;
        }
        self.publish();
    }

    /// How long other apps stay engaged in this activity: the idle grace,
    /// the step grace, or `None` (restored at once).
    fn grace_for(&self, a: Activity) -> Option<Duration> {
        match a {
            Activity::Idle => Some(self.grace),
            Activity::Stepping => Some(STEP_GRACE),
            _ => None,
        }
    }

    /// The startup sweep, with the worker's own platform objects (COM
    /// lives on this thread).
    fn recover(&mut self) {
        self.ducker.recover();
        self.pauser.recover();
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        loop {
            self.plan_retry();
            let cmd = match self.next_tick() {
                Some(left) => match rx.recv_timeout(left) {
                    Ok(c) => Some(c),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return self.finish(),
                },
                None => match rx.recv() {
                    Ok(c) => Some(c),
                    Err(_) => return self.finish(),
                },
            };
            if cmd.is_some() {
                self.retries = 0;
                self.retry_at = None;
            }
            match cmd {
                None => self.tick(),
                Some(Cmd::Activity(a, why)) => {
                    if why.is_some() {
                        self.reason = why;
                    }
                    self.status
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .activity = a;
                }
                Some(Cmd::Mode) => {
                    // A switch never leaves the other backend engaged.
                    let mode = self.snapshot().mode;
                    self.restore_all(&format!("mode {}", mode.as_str()));
                }
                Some(Cmd::Level(level)) => {
                    if self.ducker.is_ducked() {
                        // Re-apply at the new level.
                        self.ducker.restore();
                        self.duck(level, "level change");
                    }
                }
                Some(Cmd::Arm) => {}
                Some(Cmd::Recover(ack)) => {
                    self.recover();
                    let _ = ack.send(());
                }
                Some(Cmd::Sync(ack)) => {
                    self.reconcile();
                    let _ = ack.send(());
                    continue;
                }
                Some(Cmd::Shutdown(ack)) => {
                    self.finish();
                    let _ = ack.send(());
                    return;
                }
            }
            self.reconcile();
        }
    }
}

/// Why other apps come back at once (not after the idle grace).
fn restore_reason(s: &Status) -> &'static str {
    if !s.armed {
        "disarmed"
    } else if s.mode == AudioMode::Off {
        "mode off"
    } else if s.activity == Activity::Held {
        "paused or muted"
    } else {
        "idle"
    }
}

/// `duck apps=<names> level=<n> (reason: <why>)`.
pub fn duck_line(apps: &[String], level: u8, why: &str) -> String {
    format!(
        "duck apps={} level={level} (reason: {why})",
        activity::apps(apps)
    )
}
