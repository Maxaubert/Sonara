//! Spoken control cues of the `system` extension (#197): the short
//! confirmations the Python plugin spoke after a hotkey or a setting
//! change ("Paused.", "Muted.", "Rate 250.", "Audio ducking.", ...).
//!
//! A cue is synthesized on the extension's own engines (those of the voice
//! previews), in the voice and at the rate in force, and played as a clip
//! mixed over whatever is being read (`ReaderHandle::play_clip`, like an
//! earcon). So a cue is fast and never touches the queue: it is heard
//! while the reader is paused ("Paused.") and whatever the agent's mute
//! level ("Muted.", "Super muted."), as the Python cues were exempt from
//! pause and mute; a muted reader (core `mute`) plays it silently.
//!
//! Muted (#227): a cue never reaches an external engine while Sonara is
//! muted. The mute transition cues ("Muted.", "Super muted.", "Unmuted.",
//! `speak_local`) and any cue queued while muted are synthesized inside
//! `hold::local`, so an external engine speaks them with its local
//! fallback (Kokoro, else OneCore).
//!
//! Cues run on one worker thread, in order. A cue with a key (`rate`,
//! `duck_level`) is dropped when a newer cue with the same key is waiting,
//! so a burst of presses or a dragged slider speaks only the last value.
//! Every cue spoken is reported to `subscribe`rs (the `cue` event).
//!
//! Rendered once (2026-11-12): a clip is kept for the engine, voice and
//! rate in force, so a cue said again only plays it. The mute cues are
//! rendered ahead of time, when the worker starts and while it is idle
//! after a new voice or rate, so a mute press is heard at once: Kokoro took
//! 1.2 s for the first "Unmuted." after a pause. Two exceptions with an
//! external engine: its mute cues wait for the first press until Kokoro,
//! its fallback, is loaded (rendering them would load, or download, a model
//! the user did not choose), and what the engine itself speaks is not kept
//! here, since it can be the fallback after one failed request (the engine
//! keeps the provider's audio of short texts itself).
use crate::quiet::Quiet;
use sonara_engine::external::hold;
use sonara_engine::{kokoro, Error, LicenseClass, Readiness, Registry, SAMPLE_RATES};
use sonara_reader::{Key, ReaderHandle, Value};
use std::borrow::Cow;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::Duration;

/// One cue to speak.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Cue {
    text: String,
    key: Option<&'static str>,
    /// Spoken with the local voice, never an external engine.
    local: bool,
}

/// Cues as they are spoken (`Cues::subscribe`). Dropping it unsubscribes.
pub struct CueStream {
    rx: Receiver<String>,
    _alive: Arc<()>,
}

impl std::ops::Deref for CueStream {
    type Target = Receiver<String>;

    fn deref(&self) -> &Receiver<String> {
        &self.rx
    }
}

struct Subscriber {
    tx: Sender<String>,
    alive: Weak<()>,
}

struct Queue {
    cues: VecDeque<Cue>,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    subscribers: Mutex<Vec<Subscriber>>,
    quiet: Quiet,
}

/// The cue path (module docs).
pub struct Cues {
    shared: Arc<Shared>,
}

/// The mute transition cues, rendered ahead of time.
pub const MUTE_CUES: [&str; 3] = ["Muted.", "Unmuted.", "Super muted."];

/// How often an idle worker checks for a new voice or rate.
const IDLE_CHECK: Duration = Duration::from_secs(2);

/// The most clips kept (rate and duck level cues vary).
const MAX_CLIPS: usize = 32;

/// The cue for a mute level (the agent's three-level cycle).
pub fn mute_level_cue(level: u64) -> &'static str {
    match level {
        0 => "Unmuted.",
        1 => "Muted.",
        _ => "Super muted.",
    }
}

/// The cue for an audio mode (Python `audio.py`).
pub fn audio_mode_cue(mode: &str) -> Option<&'static str> {
    match mode {
        "off" => Some("Audio off."),
        "duck" => Some("Audio ducking."),
        "pause" => Some("Media pause."),
        _ => None,
    }
}

pub fn rate_cue(rate: u64) -> String {
    format!("Rate {rate}.")
}

pub fn duck_level_cue(level: u64) -> String {
    format!("Duck level {level} percent.")
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl Cues {
    /// Start the worker. `engines` synthesizes (the preview engines; `None`:
    /// cues are only reported, never heard), `serial` is held while
    /// synthesizing (shared with the previews), `reader` plays the clips
    /// and gives the engine, voice and rate in force; while `quiet` holds,
    /// cues are local.
    pub fn new(
        reader: ReaderHandle,
        engines: Option<Arc<Registry>>,
        serial: Arc<Mutex<()>>,
        quiet: Quiet,
    ) -> Cues {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                cues: VecDeque::new(),
                closed: false,
            }),
            wake: Condvar::new(),
            subscribers: Mutex::new(Vec::new()),
            quiet,
        });
        let worker = shared.clone();
        let _ = std::thread::Builder::new()
            .name("sonarad-cues".into())
            .spawn(move || run(&worker, &reader, engines.as_deref(), &serial));
        Cues { shared }
    }

    /// Speak `text` once the cues before it are spoken. `key`: drop it if a
    /// newer cue with the same key is waiting by then.
    /// While Sonara is muted it is spoken locally (#227).
    pub fn speak(&self, text: &str, key: Option<&'static str>) {
        let local = self.shared.quiet.is_held();
        self.push(text, key, local);
    }

    /// Speak a mute transition's cue ("Muted.", "Unmuted.") with the local
    /// voice, never an external engine (#227).
    pub fn speak_local(&self, text: &str) {
        self.push(text, None, true);
    }

    fn push(&self, text: &str, key: Option<&'static str>, local: bool) {
        let mut q = lock(&self.shared.queue);
        if q.closed {
            return;
        }
        q.cues.push_back(Cue {
            text: text.to_string(),
            key,
            local,
        });
        self.shared.wake.notify_one();
    }

    /// Every cue spoken from now on.
    pub fn subscribe(&self) -> CueStream {
        let (tx, rx) = channel();
        let alive = Arc::new(());
        let mut subs = lock(&self.shared.subscribers);
        subs.retain(|s| s.alive.strong_count() > 0);
        subs.push(Subscriber {
            tx,
            alive: Arc::downgrade(&alive),
        });
        CueStream { rx, _alive: alive }
    }

    /// Stop the worker (the cues still waiting are dropped).
    pub fn shutdown(&self) {
        let mut q = lock(&self.shared.queue);
        q.closed = true;
        q.cues.clear();
        self.shared.wake.notify_all();
    }
}

impl Drop for Cues {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What the worker does next.
enum Next {
    Speak(Cue),
    /// Nothing to speak for `IDLE_CHECK`.
    Idle,
    Closed,
}

/// The next cue to speak: a keyed cue with a newer one of the same key
/// waiting is skipped.
fn next(shared: &Shared) -> Next {
    let mut q = lock(&shared.queue);
    loop {
        if q.closed {
            return Next::Closed;
        }
        if let Some(c) = q.cues.pop_front() {
            let superseded = c.key.is_some() && q.cues.iter().any(|later| later.key == c.key);
            if superseded {
                continue;
            }
            return Next::Speak(c);
        }
        let (guard, waited) = shared
            .wake
            .wait_timeout(q, IDLE_CHECK)
            .unwrap_or_else(|p| p.into_inner());
        q = guard;
        if waited.timed_out() && q.cues.is_empty() && !q.closed {
            return Next::Idle;
        }
    }
}

fn run(shared: &Shared, reader: &ReaderHandle, engines: Option<&Registry>, serial: &Mutex<()>) {
    let mut clips = Clips::default();
    if let Some(engines) = engines {
        clips.prerender(reader, engines, serial);
    }
    loop {
        let cue = match next(shared) {
            Next::Speak(cue) => cue,
            Next::Idle => {
                if let Some(engines) = engines {
                    clips.prerender(reader, engines, serial);
                }
                continue;
            }
            Next::Closed => return,
        };
        if let Some(engines) = engines {
            let spoken = clips
                .get(reader, engines, serial, &cue.text, cue.local)
                .and_then(|(samples, rate)| {
                    reader
                        .play_clip(samples.to_vec(), rate)
                        .map_err(|e| e.to_string())
                });
            if let Err(e) = spoken {
                eprintln!("sonarad: cue '{}': {e}", cue.text);
            }
        }
        lock(&shared.subscribers)
            .retain(|s| s.alive.strong_count() > 0 && s.tx.send(cue.text.clone()).is_ok());
    }
}

/// The engine, voice and rate in force, as the reader has them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Wanted {
    engine: String,
    voice: Option<String>,
    rate: u32,
    /// Whether the engine is ready (Kokoro still loading speaks with its
    /// fallback, whose clips are rendered again once it is ready).
    ready: bool,
    /// For an external engine: whether what speaks its local cues is loaded
    /// (Kokoro; without it the OS engine speaks, which loads nothing).
    local_ready: bool,
}

/// A rendered cue: its samples and their rate.
type Clip = (Arc<[i16]>, u32);

/// The clips rendered in the setting in force (module docs).
#[derive(Default)]
struct Clips {
    /// What the clips were rendered in.
    setting: Option<Wanted>,
    /// By text and whether it was spoken locally (#227).
    clips: HashMap<(String, bool), Clip>,
    /// The mute cues were rendered ahead of time (or could not be) in
    /// `setting`, and no clip was dropped since.
    prerendered: bool,
}

impl Clips {
    /// The clip of `text`, rendered now unless it was in this setting.
    fn get(
        &mut self,
        reader: &ReaderHandle,
        engines: &Registry,
        serial: &Mutex<()>,
        text: &str,
        local: bool,
    ) -> Result<Clip, String> {
        self.follow(wanted(reader, engines)?);
        self.clip(engines, serial, text, local)
            .map_err(|e| e.to_string())
    }

    /// Drop the clips of another setting than `wanted`.
    fn follow(&mut self, wanted: Wanted) {
        if self.setting.as_ref() != Some(&wanted) {
            self.setting = Some(wanted);
            self.clear();
        }
    }

    fn clear(&mut self) {
        self.clips.clear();
        self.prerendered = false;
    }

    /// The clip of `text` in `self.setting`.
    fn clip(
        &mut self,
        engines: &Registry,
        serial: &Mutex<()>,
        text: &str,
        local: bool,
    ) -> sonara_engine::Result<Clip> {
        let key = (text.to_string(), local);
        if let Some(clip) = self.clips.get(&key) {
            return Ok(clip.clone());
        }
        let wanted = self
            .setting
            .as_ref()
            .ok_or_else(|| Error::Engine("no engine".into()))?;
        let render = || render(engines, serial, wanted, text);
        let (samples, rate) = if local {
            hold::local(render)?
        } else {
            render()?
        };
        let clip = (Arc::<[i16]>::from(samples), rate);
        if !local && is_external(engines, &wanted.engine) {
            return Ok(clip);
        }
        if self.clips.len() >= MAX_CLIPS {
            self.clear();
        }
        self.clips.insert(key, clip.clone());
        Ok(clip)
    }

    /// Render the mute cues in the setting in force, once per setting (a
    /// cue that failed is rendered when it is spoken; a pass cut by a skip
    /// on the reader, which shares Kokoro, is done again at the next check).
    fn prerender(&mut self, reader: &ReaderHandle, engines: &Registry, serial: &Mutex<()>) {
        let Ok(wanted) = wanted(reader, engines) else {
            return;
        };
        self.follow(wanted);
        if self.prerendered || !self.setting.as_ref().is_some_and(|w| w.local_ready) {
            return;
        }
        // Kokoro, unloaded while idle, is not loaded again just for this.
        let external = |w: &Wanted| is_external(engines, &w.engine);
        if self.setting.as_ref().is_some_and(external)
            && engines
                .get(kokoro::ID.as_str())
                .is_ok_and(|k| !k.is_loaded())
        {
            return;
        }
        for text in MUTE_CUES {
            if let Err(e) = self.clip(engines, serial, text, true) {
                if matches!(e, Error::Cancelled) {
                    return;
                }
                eprintln!("sonarad: cue '{text}' ahead of time: {e}");
                break;
            }
        }
        self.prerendered = true;
    }
}

fn is_external(engines: &Registry, id: &str) -> bool {
    engines
        .get(id)
        .is_ok_and(|e| e.license_class() == LicenseClass::External)
}

/// The engine, voice and rate in force.
fn wanted(reader: &ReaderHandle, engines: &Registry) -> Result<Wanted, String> {
    let id = match reader.get(Key::Engine).map_err(|e| e.to_string())? {
        Value::Text(t) => t,
        _ => return Err("no engine".into()),
    };
    let engine = engines.get(&id).map_err(|e| e.to_string())?;
    let voice = match reader.get(Key::Voice).map_err(|e| e.to_string())? {
        Value::Text(t) => Some(t),
        _ => None,
    };
    let rate = match reader.get(Key::Rate).map_err(|e| e.to_string())? {
        Value::Number(n) => n as u32,
        _ => 200,
    };
    let ready = |e: &dyn sonara_engine::Engine| e.status().readiness == Readiness::Ready;
    let local_ready = engine.license_class() != LicenseClass::External
        || engines
            .get(kokoro::ID.as_str())
            .map_or(true, |k| ready(k.as_ref()));
    Ok(Wanted {
        ready: ready(engine.as_ref()),
        engine: id,
        voice,
        rate,
        local_ready,
    })
}

/// Synthesize `text` in `wanted` as one mono clip. A voice the engine does
/// not list is kept when it takes such voices, else its default speaks.
fn render(
    engines: &Registry,
    serial: &Mutex<()>,
    wanted: &Wanted,
    text: &str,
) -> sonara_engine::Result<(Vec<i16>, u32)> {
    let engine = engines.get(&wanted.engine)?;
    let voice = wanted.voice.as_ref().map_or_else(String::new, |w| {
        engine
            .voices()
            .into_iter()
            .find(|v| v.id == *w || v.name == *w)
            .map(|v| v.id)
            .or_else(|| engine.accepts_unlisted_voices().then(|| w.clone()))
            .unwrap_or_default()
    });
    let chunks = {
        let _one = lock(serial);
        engine
            .synthesize(text, &voice, wanted.rate)?
            .collect::<Result<Vec<_>, _>>()?
    };
    Ok(mono(&chunks))
}

/// The chunks as one mono clip (`play_clip` takes one channel and one
/// rate): the first chunk's rate, a chunk at another one (the fallback's
/// audio after a cut stream) resampled to it. A chunk at a rate no speech
/// has (`SAMPLE_RATES`) is left out: resampling it could take any memory.
pub fn mono(chunks: &[sonara_engine::PcmChunk]) -> (Vec<i16>, u32) {
    let known = |c: &&sonara_engine::PcmChunk| SAMPLE_RATES.contains(&c.sample_rate);
    let sample_rate = chunks.iter().find(known).map_or(16_000, |c| c.sample_rate);
    let mut samples: Vec<i16> = Vec::new();
    for c in chunks.iter().filter(known) {
        let one: Cow<[i16]> = if c.channels <= 1 {
            Cow::Borrowed(&c.samples)
        } else {
            let n = usize::from(c.channels);
            c.samples
                .chunks(n)
                .map(|f| (f.iter().map(|&x| i32::from(x)).sum::<i32>() / f.len() as i32) as i16)
                .collect()
        };
        if c.sample_rate == sample_rate {
            samples.extend_from_slice(&one);
        } else {
            resample(&one, c.sample_rate, sample_rate, &mut samples);
        }
    }
    (samples, sample_rate)
}

/// Append `samples` at rate `from` to `out` at rate `to` (linear). Both are
/// in `SAMPLE_RATES` (`mono`), so it adds at most 24 times the samples.
fn resample(samples: &[i16], from: u32, to: u32, out: &mut Vec<i16>) {
    let (Some(&last), true) = (samples.last(), from > 0) else {
        return;
    };
    let (from, to) = (u64::from(from), u64::from(to.max(1)));
    let len = samples.len() as u64 * to / from;
    out.extend((0..len).map(|i| {
        let (at, part) = ((i * from / to) as usize, (i * from % to) as i64);
        let a = i64::from(samples[at]);
        let b = i64::from(samples.get(at + 1).copied().unwrap_or(last));
        (a + (b - a) * part / to as i64) as i16
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use sonara_audio::{OutputCall, TestOutput};
    use sonara_engine::fake::FakeEngine;
    use sonara_engine::{Engine, EngineId, EngineStatus, PcmChunk, PcmStream, Voice};
    use sonara_reader::Config;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn reader() -> (ReaderHandle, TestOutput, Arc<Registry>) {
        let registry = Registry::default();
        registry.register(Arc::new(FakeEngine::new())).unwrap();
        let (out, rx) = TestOutput::new();
        let reader =
            ReaderHandle::new(Config::new(registry).with_output(Box::new(out.clone()), rx))
                .unwrap();
        let engines = Registry::default();
        engines.register(Arc::new(FakeEngine::new())).unwrap();
        (reader, out, Arc::new(engines))
    }

    fn quiet(reader: &ReaderHandle) -> Quiet {
        Quiet::new(reader.clone(), Arc::new(std::sync::OnceLock::new()))
    }

    fn clips(out: &TestOutput) -> usize {
        out.calls()
            .iter()
            .filter(|c| matches!(c, OutputCall::PlayClip { .. }))
            .count()
    }

    #[test]
    fn a_cue_is_played_as_a_clip_and_reported() {
        let (reader, out, engines) = reader();
        let cues = Cues::new(
            reader.clone(),
            Some(engines),
            Arc::new(Mutex::new(())),
            quiet(&reader),
        );
        let heard = cues.subscribe();
        cues.speak("Paused.", None);
        assert_eq!(
            heard.recv_timeout(Duration::from_secs(10)).unwrap(),
            "Paused."
        );
        assert_eq!(clips(&out), 1);
        assert!(
            reader.state().unwrap().now_playing.is_none(),
            "queue untouched"
        );
    }

    #[test]
    fn a_keyed_cue_waiting_behind_a_newer_one_is_dropped() {
        let reader = reader().0;
        let cues = Cues::new(
            reader.clone(),
            None,
            Arc::new(Mutex::new(())),
            quiet(&reader),
        );
        let heard = cues.subscribe();
        // Hold the worker: enqueue while it is blocked on the queue lock.
        {
            let mut q = lock(&cues.shared.queue);
            for t in ["Rate 225.", "Muted.", "Rate 250.", "Rate 275."] {
                let key = t.starts_with("Rate").then_some("rate");
                q.cues.push_back(Cue {
                    text: t.into(),
                    key,
                    local: false,
                });
            }
            cues.shared.wake.notify_one();
        }
        let mut got = Vec::new();
        let end = Instant::now() + Duration::from_secs(10);
        while got.len() < 2 && Instant::now() < end {
            if let Ok(t) = heard.recv_timeout(Duration::from_millis(100)) {
                got.push(t);
            }
        }
        assert_eq!(got, ["Muted.", "Rate 275."]);
    }

    /// Cues on a fake engine the test can count.
    fn counted() -> (ReaderHandle, TestOutput, Arc<FakeEngine>, Cues) {
        let registry = Registry::default();
        registry.register(Arc::new(FakeEngine::new())).unwrap();
        let (out, rx) = TestOutput::new();
        let reader =
            ReaderHandle::new(Config::new(registry).with_output(Box::new(out.clone()), rx))
                .unwrap();
        let fake = Arc::new(FakeEngine::new());
        let engines = Registry::default();
        engines.register(fake.clone()).unwrap();
        let cues = Cues::new(
            reader.clone(),
            Some(Arc::new(engines)),
            Arc::new(Mutex::new(())),
            quiet(&reader),
        );
        (reader, out, fake, cues)
    }

    /// Wait until `fake` synthesized every mute cue ahead of time.
    fn prerendered(fake: &FakeEngine) {
        let end = Instant::now() + Duration::from_secs(10);
        while !MUTE_CUES
            .iter()
            .all(|c| fake.texts().iter().any(|t| t == c))
        {
            assert!(
                Instant::now() < end,
                "mute cues not rendered: {:?}",
                fake.texts()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A mute press was slow (2026-11-12, 1.2 s on Kokoro after a pause):
    /// its cue was synthesized on every press. The mute cues are rendered
    /// ahead of time, so a press only plays the clip.
    #[test]
    fn a_mute_cue_is_ready_before_the_first_press() {
        let (_reader, out, fake, cues) = counted();
        let heard = cues.subscribe();
        prerendered(&fake);
        let before = fake.syntheses();
        cues.speak_local("Unmuted.");
        assert_eq!(
            heard.recv_timeout(Duration::from_secs(10)).unwrap(),
            "Unmuted."
        );
        assert_eq!(fake.syntheses(), before, "synthesized again on the press");
        assert_eq!(clips(&out), 1);
    }

    #[test]
    fn a_cue_said_again_is_not_synthesized_again() {
        let (_reader, out, fake, cues) = counted();
        let heard = cues.subscribe();
        prerendered(&fake);
        let before = fake.syntheses();
        for _ in 0..3 {
            cues.speak("Paused.", None);
            assert_eq!(
                heard.recv_timeout(Duration::from_secs(10)).unwrap(),
                "Paused."
            );
        }
        assert_eq!(fake.syntheses(), before + 1);
        assert_eq!(clips(&out), 3);
    }

    #[test]
    fn a_new_rate_renders_the_cue_again_in_it() {
        let (reader, out, fake, cues) = counted();
        let heard = cues.subscribe();
        prerendered(&fake);
        cues.speak_local("Muted.");
        heard.recv_timeout(Duration::from_secs(10)).unwrap();
        let before = fake.syntheses();
        reader.set(Key::Rate, Value::Number(300)).unwrap();
        cues.speak_local("Muted.");
        heard.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(fake.syntheses() > before, "the old rate's clip was played");
        let sizes: Vec<usize> = out
            .calls()
            .iter()
            .filter_map(|c| match c {
                OutputCall::PlayClip { samples, .. } => Some(*samples),
                _ => None,
            })
            .collect();
        assert_eq!(sizes.len(), 2);
        assert_ne!(sizes[0], sizes[1], "a faster rate is a shorter clip");
    }

    /// An engine the test controls: it lists no voice, takes any, and can
    /// fail or not be ready. A synthesis is one chunk of `SAMPLES`.
    struct Stub {
        id: EngineId,
        class: LicenseClass,
        ready: AtomicBool,
        unloaded: AtomicBool,
        fails: AtomicBool,
        /// One synthesis is cut (a skip on the reader, which shares Kokoro).
        cut: AtomicBool,
        /// Speak one synthesis with another voice (an external engine whose
        /// provider failed once: one more sample).
        falls_back: AtomicBool,
        lists: AtomicUsize,
        spoken: Mutex<Vec<(String, String)>>,
    }

    const SAMPLES: usize = 8;

    fn stub(id: &'static str, class: LicenseClass) -> Arc<Stub> {
        Arc::new(Stub {
            id: EngineId(id),
            class,
            ready: AtomicBool::new(true),
            unloaded: AtomicBool::new(false),
            fails: AtomicBool::new(false),
            cut: AtomicBool::new(false),
            falls_back: AtomicBool::new(false),
            lists: AtomicUsize::new(0),
            spoken: Mutex::new(Vec::new()),
        })
    }

    impl Stub {
        fn spoken(&self) -> usize {
            lock(&self.spoken).len()
        }
    }

    impl Engine for Stub {
        fn id(&self) -> EngineId {
            self.id
        }
        fn license_class(&self) -> LicenseClass {
            self.class
        }
        fn voices(&self) -> Vec<Voice> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }
        fn accepts_unlisted_voices(&self) -> bool {
            true
        }
        fn warm(&self) -> sonara_engine::Result<()> {
            Ok(())
        }
        fn synthesize(&self, text: &str, voice: &str, _: u32) -> sonara_engine::Result<PcmStream> {
            lock(&self.spoken).push((text.into(), voice.into()));
            if self.fails.load(Ordering::SeqCst) {
                return Err(sonara_engine::Error::Engine("no".into()));
            }
            if self.cut.swap(false, Ordering::SeqCst) {
                return Ok(Box::new(std::iter::once(Err(
                    sonara_engine::Error::Cancelled,
                ))));
            }
            let other = usize::from(self.falls_back.swap(false, Ordering::SeqCst));
            Ok(Box::new(std::iter::once(Ok(PcmChunk {
                samples: vec![1; SAMPLES + other],
                sample_rate: 24_000,
                channels: 1,
            }))))
        }
        fn cancel(&self) {}
        fn is_loaded(&self) -> bool {
            !self.unloaded.load(Ordering::SeqCst)
        }
        fn status(&self) -> EngineStatus {
            let mut s = EngineStatus::ready();
            if !self.ready.load(Ordering::SeqCst) {
                s.readiness = Readiness::Loading;
            }
            s
        }
    }

    /// A reader on `engine`, and the cue engines: `engine` and `others`.
    fn on(engine: &Arc<Stub>, others: &[&Arc<Stub>]) -> (ReaderHandle, Registry) {
        let all = [
            LicenseClass::Permissive,
            LicenseClass::Os,
            LicenseClass::External,
        ];
        let registry = Registry::new(&all);
        registry.register(engine.clone()).unwrap();
        let (out, rx) = TestOutput::new();
        let reader =
            ReaderHandle::new(Config::new(registry).with_output(Box::new(out), rx)).unwrap();
        let engines = Registry::new(&all);
        engines.register(engine.clone()).unwrap();
        for o in others {
            engines.register((*o).clone()).unwrap();
        }
        (reader, engines)
    }

    #[test]
    fn the_mute_cues_of_an_external_engine_load_no_unloaded_kokoro() {
        let engine = stub("cloud", LicenseClass::External);
        let local = stub("kokoro", LicenseClass::Permissive);
        let (reader, engines) = on(&engine, &[&local]);
        let mut clips = Clips::default();
        local.unloaded.store(true, Ordering::SeqCst);
        clips.prerender(&reader, &engines, &Mutex::new(()));
        assert_eq!((engine.spoken(), local.spoken()), (0, 0));
        local.unloaded.store(false, Ordering::SeqCst);
        clips.prerender(&reader, &engines, &Mutex::new(()));
        assert_eq!(engine.spoken() + local.spoken(), MUTE_CUES.len());
        // Clips made before stay when it is unloaded.
        local.unloaded.store(true, Ordering::SeqCst);
        clips
            .get(&reader, &engines, &Mutex::new(()), MUTE_CUES[0], true)
            .unwrap();
        assert_eq!(engine.spoken() + local.spoken(), MUTE_CUES.len());
    }

    #[test]
    fn a_cue_keeps_a_voice_the_engine_takes_but_does_not_list() {
        let engine = stub("cloud", LicenseClass::External);
        let (reader, engines) = on(&engine, &[]);
        reader
            .set(Key::Voice, Value::Text("my-voice".into()))
            .unwrap();
        let mut clips = Clips::default();
        clips
            .get(&reader, &engines, &Mutex::new(()), "Rate 250.", false)
            .unwrap();
        assert_eq!(
            *lock(&engine.spoken),
            [("Rate 250.".to_string(), "my-voice".to_string())]
        );
    }

    #[test]
    fn a_cue_spoken_by_the_fallback_once_is_the_providers_again_the_next_time() {
        let engine = stub("cloud", LicenseClass::External);
        let (reader, engines) = on(&engine, &[]);
        let serial = Mutex::new(());
        let mut clips = Clips::default();
        engine.falls_back.store(true, Ordering::SeqCst);
        let mut say = || {
            clips
                .get(&reader, &engines, &serial, "Paused.", false)
                .unwrap()
                .0
                .len()
        };
        assert_eq!(say(), SAMPLES + 1, "the fallback");
        assert_eq!(say(), SAMPLES, "the provider");
    }

    #[test]
    fn mute_cues_ahead_of_time_never_load_kokoro_for_an_external_engine() {
        let engine = stub("cloud", LicenseClass::External);
        let kokoro = stub("kokoro", LicenseClass::Permissive);
        kokoro.ready.store(false, Ordering::SeqCst);
        let (reader, engines) = on(&engine, &[&kokoro]);
        let serial = Mutex::new(());
        let mut clips = Clips::default();
        clips.prerender(&reader, &engines, &serial);
        assert_eq!(engine.spoken(), 0, "nothing until Kokoro is loaded");
        // On the first press it is rendered, whatever Kokoro does.
        clips
            .get(&reader, &engines, &serial, "Muted.", true)
            .unwrap();
        assert_eq!(engine.spoken(), 1);
        // Loaded by now: all of them, in its voice.
        kokoro.ready.store(true, Ordering::SeqCst);
        clips.prerender(&reader, &engines, &serial);
        assert_eq!(engine.spoken(), 1 + MUTE_CUES.len());
    }

    #[test]
    fn an_idle_check_with_nothing_new_neither_lists_voices_nor_renders() {
        for fails in [false, true] {
            let engine = stub("own", LicenseClass::Permissive);
            engine.fails.store(fails, Ordering::SeqCst);
            let (reader, engines) = on(&engine, &[]);
            reader.set(Key::Voice, Value::Text("v".into())).unwrap();
            let serial = Mutex::new(());
            let mut clips = Clips::default();
            clips.prerender(&reader, &engines, &serial);
            let before = (engine.lists.load(Ordering::SeqCst), engine.spoken());
            assert!(before.1 > 0);
            clips.prerender(&reader, &engines, &serial);
            assert_eq!(
                (engine.lists.load(Ordering::SeqCst), engine.spoken()),
                before,
                "fails: {fails}"
            );
            // A new rate renders them again.
            engine.fails.store(false, Ordering::SeqCst);
            reader.set(Key::Rate, Value::Number(300)).unwrap();
            clips.prerender(&reader, &engines, &serial);
            assert_eq!(engine.spoken(), before.1 + MUTE_CUES.len());
        }
    }

    #[test]
    fn mute_cues_cut_by_a_skip_are_rendered_ahead_at_the_next_check() {
        let engine = stub("own", LicenseClass::Permissive);
        let (reader, engines) = on(&engine, &[]);
        let serial = Mutex::new(());
        let mut clips = Clips::default();
        engine.cut.store(true, Ordering::SeqCst);
        clips.prerender(&reader, &engines, &serial);
        clips.prerender(&reader, &engines, &serial);
        let before = engine.spoken();
        for text in MUTE_CUES {
            clips.get(&reader, &engines, &serial, text, true).unwrap();
        }
        assert_eq!(engine.spoken(), before, "synthesized on the press");
    }

    #[test]
    fn mute_cues_dropped_for_many_other_cues_are_rendered_ahead_again() {
        let engine = stub("own", LicenseClass::Permissive);
        let (reader, engines) = on(&engine, &[]);
        let serial = Mutex::new(());
        let mut clips = Clips::default();
        clips.prerender(&reader, &engines, &serial);
        for i in 0..MAX_CLIPS {
            clips
                .get(&reader, &engines, &serial, &rate_cue(i as u64), false)
                .unwrap();
        }
        clips.prerender(&reader, &engines, &serial);
        let before = engine.spoken();
        for text in MUTE_CUES {
            clips.get(&reader, &engines, &serial, text, true).unwrap();
        }
        assert_eq!(engine.spoken(), before);
    }

    #[test]
    fn a_clip_of_two_sample_rates_plays_at_one_speed() {
        let chunk = |sample_rate: u32, channels: u16, samples: Vec<i16>| PcmChunk {
            samples,
            sample_rate,
            channels,
        };
        let (samples, rate) = mono(&[
            chunk(44_100, 1, vec![100; 4_410]),
            chunk(24_000, 1, vec![200; 2_400]),
            chunk(24_000, 2, vec![300; 4_800]),
        ]);
        assert_eq!(rate, 44_100);
        assert_eq!(samples.len(), 3 * 4_410, "0.1 s each");
        assert_eq!(samples[4_409..4_411], [100, 200]);
        assert_eq!(samples[3 * 4_410 - 1], 300);
        let (ramp, _) = mono(&[chunk(16_000, 1, vec![0]), chunk(8_000, 1, vec![0, 10, 20])]);
        assert_eq!(ramp, [0, 0, 5, 10, 15, 20, 20]);
    }

    #[test]
    fn a_chunk_at_a_rate_no_speech_has_is_left_out_of_a_clip() {
        let chunk = |sample_rate: u32| PcmChunk {
            samples: vec![7; 100],
            sample_rate,
            channels: 1,
        };
        for bad in [0, 1, u32::MAX] {
            assert_eq!(mono(&[chunk(24_000), chunk(bad)]), (vec![7; 100], 24_000));
            assert_eq!(mono(&[chunk(bad), chunk(24_000)]), (vec![7; 100], 24_000));
            assert_eq!(mono(&[chunk(bad)]).0, Vec::<i16>::new());
        }
    }

    #[test]
    fn cue_texts() {
        assert_eq!(mute_level_cue(0), "Unmuted.");
        assert_eq!(mute_level_cue(1), "Muted.");
        assert_eq!(mute_level_cue(2), "Super muted.");
        assert_eq!(audio_mode_cue("duck"), Some("Audio ducking."));
        assert_eq!(audio_mode_cue("pause"), Some("Media pause."));
        assert_eq!(audio_mode_cue("off"), Some("Audio off."));
        assert_eq!(rate_cue(250), "Rate 250.");
        assert_eq!(duck_level_cue(30), "Duck level 30 percent.");
    }

    #[test]
    fn subscribers_that_went_away_are_pruned_and_shutdown_stops() {
        let reader = reader().0;
        let cues = Cues::new(
            reader.clone(),
            None,
            Arc::new(Mutex::new(())),
            quiet(&reader),
        );
        drop(cues.subscribe());
        let _kept = cues.subscribe();
        assert_eq!(lock(&cues.shared.subscribers).len(), 1);
        cues.shutdown();
        cues.speak("Late.", None);
        assert!(lock(&cues.shared.queue).cues.is_empty());
    }
}
