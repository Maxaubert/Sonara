//! Pause other apps' media while speech plays, then resume exactly those
//! (ported from the Python `platform/windows/pausing.py`, #92). Only real
//! media (apps with GSMTC transport controls) is affected; game sounds,
//! calls and notifications are not media sessions.
//!
//! Like ducking: a crash-restore file lists the apps paused, a resume that
//! fails keeps those apps in the file for the startup sweep (L-pause-state,
//! #131), and nothing here returns an error to speech.
//!
//! Resume plays the session objects the pause paused, never every session
//! of an app (#17): browser tabs share one app id, and a tab the user had
//! paused stays paused. A resume that failed is retried only while its
//! session is still paused and for `PENDING_MAX_AGE`; the startup sweep
//! (which only has app ids) ignores a record older than that.
//!
//! An app reports its new state with a delay. A session that still reads
//! as playing right after its pause is not taken as started by the user,
//! unless it has read as paused in between (`pause_late` looks): it stays
//! pending until `SETTLE` has passed, looked at often (`resume_late`).
//! After that nothing is owed: one that reads as paused then was paused by
//! the user. A session just resumed that still reads as paused when the
//! next pause comes is looked at again for `RESUME_LAG` (`pause_late`).
use crate::log::{self as activity, LogFn};
use crate::platform::{self, MediaSession, MediaSessions};
use crate::state_file;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a resume that failed is retried, and how old a crash record
/// the startup sweep still resumes (#17): later, starting an app's media
/// would be unasked (a crash, then a reboot days later).
pub const PENDING_MAX_AGE: Duration = Duration::from_secs(10 * 60);

/// How long after a pause a session that reads as playing may only be
/// late: its app has not carried out or reported the pause yet. A pause
/// first seen later is the user's own.
pub const SETTLE: Duration = Duration::from_secs(3);

/// How long after a resume a session that reads as paused may only be
/// late: a pause in this time looks at it again.
pub const RESUME_LAG: Duration = Duration::from_secs(2);

#[derive(Debug, Default, Serialize, Deserialize)]
struct StateFile {
    #[serde(default)]
    apps: Vec<String>,
    /// When the oldest entry was recorded (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    at: Option<u64>,
}

fn log(message: &str) {
    eprintln!("sonara-system: [pause] {message}");
}

fn write_state(path: &Path, apps: &[String], at: u64) {
    let file = StateFile {
        apps: apps.to_vec(),
        at: Some(at),
    };
    if let Err(e) = state_file::write(path, &file) {
        log(&format!("cannot write {}: {e}", path.display()));
    }
}

fn now_secs() -> u64 {
    crate::ducking::now_secs()
}

fn expired(at: u64, now: u64) -> bool {
    now.saturating_sub(at) > PENDING_MAX_AGE.as_secs()
}

/// A media session with its app id, and when Sonara last told it to pause
/// or play.
struct Held {
    session: Box<dyn MediaSession>,
    app: String,
    told: Instant,
    /// It has read as paused since it was told to pause.
    seen: bool,
}

impl Held {
    /// Its pause may still be reported.
    fn unseen(&self) -> bool {
        !self.seen && self.told.elapsed() < SETTLE
    }
}

/// A resume still owed: the session itself when known (a failed play), or
/// only the app id (left by a previous runtime).
struct Pending {
    session: Option<Box<dyn MediaSession>>,
    app: String,
    at: u64,
    /// When it was told to pause, until it has read as paused once.
    unseen: Option<Instant>,
}

fn unique(apps: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in apps {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

pub struct MediaPauser {
    media: Box<dyn MediaSessions>,
    state: PathBuf,
    /// The sessions the current pause paused, with their app ids.
    saved: Vec<Held>,
    /// Resumes that failed (or the startup sweep could not do): kept in
    /// the file and retried by the next resume.
    pending: Vec<Pending>,
    /// Resumed a moment ago and not seen playing since (`RESUME_LAG`).
    recent: Vec<Held>,
    paused: bool,
    /// Unix seconds now (tests set their own).
    clock: Arc<dyn Fn() -> u64>,
    /// Where failures and the startup sweep are reported (#217).
    log: Option<LogFn>,
}

impl MediaPauser {
    /// `state` is the crash-restore file (`<home>\state\pause_state.json`).
    pub fn new(media: Box<dyn MediaSessions>, state: PathBuf) -> Self {
        MediaPauser {
            media,
            state,
            saved: Vec::new(),
            pending: Vec::new(),
            recent: Vec::new(),
            paused: false,
            clock: Arc::new(now_secs),
            log: None,
        }
    }

    /// Report failures and the startup sweep to `log` (else stderr).
    pub fn with_log(mut self, log: Option<LogFn>) -> Self {
        self.log = log;
        self
    }

    /// A clock for tests (Unix seconds).
    pub fn with_clock(mut self, clock: impl Fn() -> u64 + 'static) -> Self {
        self.clock = Arc::new(clock);
        self
    }

    fn note(&self, line: &str) {
        activity::emit(self.log.as_ref(), line);
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    /// The apps the current pause paused, each once.
    pub fn paused_apps(&self) -> Vec<String> {
        unique(self.saved.iter().map(|h| h.app.clone()))
    }

    /// The startup sweep (`resume_from_state_file`); what still fails is
    /// kept as pending.
    pub fn recover(&mut self) {
        let Some(file) = state_file::read::<StateFile>(&self.state) else {
            return;
        };
        let now = (self.clock)();
        let at = file.at.unwrap_or(now);
        match sweep(self.media.as_ref(), &self.state, now) {
            Some((played, failed)) => {
                let resumed = self.started(played);
                if !resumed.is_empty() {
                    self.note(&format!(
                        "startup sweep: media resume apps={}",
                        activity::apps(&resumed)
                    ));
                }
                if !failed.is_empty() {
                    let apps = unique(failed.iter().map(|(_, a)| a.clone()));
                    self.note(&format!(
                        "startup sweep: media resume failed apps={}",
                        activity::apps(&apps)
                    ));
                }
                for (s, app) in failed {
                    self.pending.push(Pending {
                        session: Some(s),
                        app,
                        at,
                        unseen: None,
                    });
                }
            }
            // The sessions cannot be listed: keep the apps for the next
            // resume (within the age limit).
            None if !expired(at, now) => {
                for app in file.apps {
                    self.pending.push(Pending {
                        session: None,
                        app,
                        at,
                        unseen: None,
                    });
                }
            }
            None => {}
        }
    }

    /// Sessions just told to play: the next pause looks at them again
    /// (`pause_late`). Returns their apps.
    fn started(&mut self, played: Named) -> Vec<String> {
        let apps = unique(played.iter().map(|(_, app)| app.clone()));
        self.recent
            .extend(played.into_iter().map(|(session, app)| Held {
                session,
                app,
                told: Instant::now(),
                seen: false,
            }));
        apps
    }

    /// The oldest time of what is recorded, or now.
    fn oldest(&self, now: u64) -> u64 {
        self.pending.iter().map(|p| p.at).min().unwrap_or(now)
    }

    /// Write the crash record: what is pending and what is paused now.
    fn record(&self, extra: Option<&str>) {
        let now = (self.clock)();
        let all = unique(
            self.pending
                .iter()
                .map(|p| p.app.clone())
                .chain(self.saved.iter().map(|h| h.app.clone()))
                .chain(extra.map(str::to_string)),
        );
        if all.is_empty() {
            state_file::clear(&self.state);
        } else {
            write_state(&self.state, &all, self.oldest(now));
        }
    }

    /// Forget what is pending for too long: a resume that keeps failing,
    /// and a pause not reported within `SETTLE`.
    fn drop_expired(&mut self) {
        let now = (self.clock)();
        self.pending
            .retain(|p| !expired(p.at, now) && p.unseen.is_none_or(|t| t.elapsed() < SETTLE));
    }

    /// Pause every media session that is playing. A no-op while paused; when
    /// the sessions cannot be listed it stays un-paused so the next call
    /// retries.
    pub fn pause(&mut self) {
        if self.paused {
            return;
        }
        // An expired entry would make the new record as old as itself.
        self.drop_expired();
        // What plays by now is in the list below; the rest may only be late.
        self.recent.retain(|h| {
            h.told.elapsed() < RESUME_LAG && matches!(h.session.is_playing(), Ok(false))
        });
        let list = match self.media.sessions() {
            Ok(l) => l,
            Err(e) => {
                self.note(&format!(
                    "media pause failed: cannot list media sessions: {e}"
                ));
                return;
            }
        };
        // A session whose earlier pause was still to be reported is part
        // of this pause: it must not expire while this one lasts.
        let (late, rest) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p| p.unseen.is_some());
        self.pending = rest;
        for p in late {
            if let (Some(session), Some(told)) = (p.session, p.unseen) {
                self.saved.push(Held {
                    session,
                    app: p.app,
                    told,
                    seen: false,
                });
            }
        }
        for s in list {
            // An app we cannot name could not be resumed: leave it alone.
            let Ok(app) = s.app_id() else { continue };
            if matches!(s.is_playing(), Ok(true)) {
                self.pause_one(s, app);
            }
        }
        self.paused = true;
        self.record(None);
    }

    fn pause_one(&mut self, s: Box<dyn MediaSession>, app: String) {
        // On disk before the app pauses: a runtime killed right after
        // never strands it paused.
        self.record(Some(&app));
        if let Err(e) = s.pause() {
            self.note(&format!(
                "media pause failed app={}: {e}",
                activity::value(&app)
            ));
            // An app that answers late may pause after all (#16): resume
            // it like one that paused.
            if !platform::timed_out(&e) {
                return;
            }
        }
        self.saved.push(Held {
            session: s,
            app,
            told: Instant::now(),
            seen: false,
        });
    }

    /// Whether an app may still report what it was told: while paused, a
    /// session resumed just before may still start, or one told to pause
    /// has not read as paused (`pause_late` looks again); else a session
    /// to resume has not read as paused yet (`resume_late`).
    pub fn awaits_late(&self) -> bool {
        if self.paused {
            !self.recent.is_empty() || self.saved.iter().any(Held::unseen)
        } else {
            self.pending.iter().any(|p| p.unseen.is_some())
        }
    }

    /// Pause the sessions resumed just before this pause that read as
    /// paused then and play now; returns their apps. Notes which of the
    /// paused ones read as paused by now.
    pub fn pause_late(&mut self) -> Vec<String> {
        if !self.paused {
            return Vec::new();
        }
        for h in self.saved.iter_mut().filter(|h| h.unseen()) {
            h.seen = matches!(h.session.is_playing(), Ok(false));
        }
        let mut apps = Vec::new();
        for h in std::mem::take(&mut self.recent) {
            match h.session.is_playing() {
                Ok(true) => {
                    let before = self.saved.len();
                    let app = h.app.clone();
                    self.pause_one(h.session, h.app);
                    if self.saved.len() > before {
                        apps.push(app);
                    }
                }
                Ok(false) if h.told.elapsed() < RESUME_LAG => self.recent.push(h),
                _ => {}
            }
        }
        if !apps.is_empty() {
            self.record(None);
        }
        unique(apps)
    }

    /// Renew the time of the crash record while paused, so its age counts
    /// from the end of a long reading, not from its start.
    pub fn refresh(&mut self) {
        if self.paused {
            self.drop_expired();
            self.record(None);
        }
    }

    /// Resume the sessions the pause paused (and what is pending) and
    /// return the apps that were told to play. A session playing again
    /// already is left alone; one that vanished is skipped. Apps whose
    /// resume failed, or all pending ones when the sessions cannot be
    /// listed, stay in the file for `retry` and the startup sweep.
    pub fn resume(&mut self) -> Vec<String> {
        let now = (self.clock)();
        self.paused = false;
        self.drop_expired();
        let mut todo: Vec<Pending> = std::mem::take(&mut self.saved)
            .into_iter()
            .map(|h| Pending {
                session: Some(h.session),
                app: h.app,
                at: now,
                unseen: (!h.seen).then_some(h.told),
            })
            .collect();
        todo.append(&mut self.pending);
        let (resumed, failed) = self.play(todo, true);
        if !failed.is_empty() {
            self.note(&format!(
                "media resume failed apps={}",
                activity::apps(&failed)
            ));
        }
        resumed
    }

    /// Whether a resume is still owed.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Try what is pending once more (while nothing is paused); returns the
    /// apps that were told to play. Failures are not reported again.
    pub fn retry(&mut self) -> Vec<String> {
        if self.paused || self.pending.is_empty() {
            return Vec::new();
        }
        self.drop_expired();
        let todo = std::mem::take(&mut self.pending);
        self.play(todo, false).0
    }

    /// `retry` for the sessions that had not reported their pause yet only.
    pub fn resume_late(&mut self) -> Vec<String> {
        if self.paused {
            return Vec::new();
        }
        self.drop_expired();
        let (late, rest) = std::mem::take(&mut self.pending)
            .into_iter()
            .partition(|p| p.unseen.is_some());
        self.pending = rest;
        self.play(late, false).0
    }

    /// Before the runtime exits: wait up to `limit` for sessions that have
    /// not reported their pause yet, and resume them once they do.
    pub fn settle(&mut self, limit: Duration) -> Vec<String> {
        let end = Instant::now() + limit;
        let mut resumed = Vec::new();
        while !self.paused && self.awaits_late() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
            resumed.extend(self.resume_late());
        }
        unique(resumed)
    }

    /// Play the paused sessions of `todo`, keep what is still owed as
    /// pending (added to what is there) and write the record. Returns the
    /// apps told to play and the apps whose play failed. `report`: log that
    /// the sessions cannot be listed.
    fn play(&mut self, todo: Vec<Pending>, report: bool) -> (Vec<String>, Vec<String>) {
        let now = (self.clock)();
        let mut started = Vec::new();
        let mut failed: Vec<Pending> = Vec::new();
        let mut late: Vec<Pending> = Vec::new();
        let mut by_app: Vec<Pending> = Vec::new();
        for mut p in todo.into_iter().filter(|p| !expired(p.at, now)) {
            let Some(s) = p.session.take() else {
                by_app.push(p);
                continue;
            };
            match s.is_playing() {
                Ok(true) => {
                    // Not seen paused yet: the pause may only be late.
                    // Else the user started it: leave it alone.
                    if p.unseen.is_some_and(|t| t.elapsed() < SETTLE) {
                        p.session = Some(s);
                        late.push(p);
                    }
                    continue;
                }
                // The session is gone (the app closed): nothing to resume.
                Err(_) => continue,
                Ok(false) => p.unseen = None,
            }
            if s.play().is_ok() {
                started.push((s, p.app));
            } else {
                p.session = Some(s);
                failed.push(p);
            }
        }
        if !by_app.is_empty() {
            let apps = unique(by_app.iter().map(|p| p.app.clone()));
            match resume_apps(self.media.as_ref(), &apps) {
                Ok((played, left)) => {
                    started.extend(played);
                    let at = by_app.iter().map(|p| p.at).min().unwrap_or(now);
                    failed.extend(left.into_iter().map(|(s, app)| Pending {
                        session: Some(s),
                        app,
                        at,
                        unseen: None,
                    }));
                }
                Err(e) => {
                    if report {
                        self.note(&format!(
                            "media resume failed: cannot list media sessions: {e}"
                        ));
                    }
                    failed.extend(by_app);
                }
            }
        }
        let gone = unique(failed.iter().map(|p| p.app.clone()));
        self.pending.extend(failed);
        self.pending.extend(late);
        self.record(None);
        (self.started(started), gone)
    }
}

type Named = Vec<(Box<dyn MediaSession>, String)>;

/// What a resume by app id did: the sessions told to play, and those whose
/// play failed.
type Played = (Named, Named);

/// Play the paused live sessions of the `wanted` apps. An app with no live
/// session is dropped (it is gone).
fn resume_apps(media: &dyn MediaSessions, wanted: &[String]) -> Result<Played, String> {
    let mut played = Vec::new();
    let mut failed = Vec::new();
    for s in media.sessions()? {
        let Ok(app) = s.app_id() else { continue };
        if !wanted.contains(&app) || matches!(s.is_playing(), Ok(true)) {
            continue;
        }
        match s.play() {
            Ok(()) => played.push((s, app)),
            Err(_) => failed.push((s, app)),
        }
    }
    Ok((played, failed))
}

/// The sweep behind `resume_from_state_file`: the sessions resumed and the
/// sessions that failed, `None` when nothing could be listed (the file is
/// kept as it was).
fn sweep(media: &dyn MediaSessions, path: &Path, now: u64) -> Option<Played> {
    let file = state_file::read::<StateFile>(path)?;
    let at = file.at.unwrap_or(now);
    if file.apps.is_empty() || expired(at, now) {
        if !file.apps.is_empty() {
            log(&format!(
                "startup resume skipped: the record is older than {} s",
                PENDING_MAX_AGE.as_secs()
            ));
        }
        state_file::clear(path);
        return Some((Vec::new(), Vec::new()));
    }
    match resume_apps(media, &file.apps) {
        Ok((resumed, failed)) => {
            let left = unique(failed.iter().map(|(_, a)| a.clone()));
            if left.is_empty() {
                state_file::clear(path);
            } else {
                write_state(path, &left, at);
            }
            Some((resumed, failed))
        }
        Err(e) => {
            log(&format!("startup resume could not list sessions: {e}"));
            None
        }
    }
}

/// The startup crash sweep: resume the apps a previous runtime paused and
/// could not resume, unless the record is older than `PENDING_MAX_AGE`.
/// Apps whose resume fails stay in the file; if the sessions cannot be
/// listed the file is kept untouched.
pub fn resume_from_state_file(media: &dyn MediaSessions, path: &Path) {
    let _ = sweep(media, path, now_secs());
}
