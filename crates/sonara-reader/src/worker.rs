//! The worker thread: owns the reader state machine and carries out its
//! effects (the effect loop). Requests from handles, audio events from the
//! output and finished syntheses all arrive on one inbox, so the reader is
//! touched by this thread only and never waits for an engine.
use crate::settings::{self, CodeReading, Key, Value};
use crate::synth::{Done, Job, Synth};
use crate::{Error, Event, Result};
use sonara_audio::{AudioEvent, Output, PcmChunk};
use sonara_core::code_speech::{self, CodeKind};
use sonara_core::reader::{
    split_chunks, Chunking, Control, Effect, Event as CoreEvent, ItemId, ItemPhase, QueueMode,
    Reader, State,
};
use sonara_engine::{Engine, EngineStatus, InputLimit, Readiness, Registry, SendMode};
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

/// How often the audio forwarder looks for shutdown while the output is
/// quiet. Nobody waits for it (`spawn`), so it may be slow.
const FORWARD_POLL: Duration = Duration::from_millis(500);
/// How often the worker reads the engine's status (a model download moves
/// on its own).
const STATUS_POLL: Duration = Duration::from_millis(250);

pub(crate) enum Msg {
    Speak {
        text: String,
        mode: QueueMode,
        interrupt: bool,
        label: Option<String>,
        voice: Option<crate::ItemVoice>,
        reply: Sender<ItemId>,
    },
    Prepare(Option<String>),
    Control(Control, Sender<()>),
    Set {
        key: Key,
        value: Value,
        reply: Sender<Result<()>>,
    },
    Get {
        key: Key,
        reply: Sender<Value>,
    },
    State(Sender<State>),
    EngineStatus(Sender<(EngineStatus, u64)>),
    Subscribe(Sender<Receiver<Event>>),
    Clip {
        samples: Vec<i16>,
        sample_rate: u32,
        reply: Sender<()>,
    },
    HoldStart(Instant, Sender<()>),
    Code(CodeReading, Sender<()>),
    GetCode(Sender<CodeReading>),
    Audio(AudioEvent),
    Synthesized(Done),
    Shutdown,
}

/// Everything the worker starts with (checked by `ReaderHandle::new`).
pub(crate) struct Start {
    pub registry: Arc<Registry>,
    pub engine: Arc<dyn Engine>,
    pub voice: Option<String>,
    pub rate: u32,
    pub volume: u8,
    pub output: Box<dyn Output>,
    pub events: Receiver<AudioEvent>,
    /// The current engine sends whole messages (`ReaderHandle::send_mode`).
    pub whole: Arc<AtomicBool>,
}

/// How the reader cuts items for `engine` (#235).
fn chunking(engine: &dyn Engine) -> Chunking {
    match engine.send_mode() {
        SendMode::Sentence => Chunking::Sentences,
        SendMode::Message => match engine.input_limit() {
            InputLimit::Chars(max) => Chunking::Message { max, bytes: false },
            InputLimit::Bytes(max) => Chunking::Message { max, bytes: true },
        },
    }
}

pub(crate) fn spawn(start: Start, tx: Sender<Msg>, rx: Receiver<Msg>) -> Result<JoinHandle<()>> {
    let to_inbox = tx.clone();
    let synth = Synth::start(move |done| {
        let _ = to_inbox.send(Msg::Synthesized(done));
    })
    .map_err(|e| Error::Start(e.to_string()))?;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let (stop, events) = (stop.clone(), start.events);
        thread::Builder::new()
            .name("sonara-audio-events".into())
            .spawn(move || forward(events, tx, &stop))
            .map_err(|e| Error::Start(e.to_string()))?;
    }
    let mut l = Loop {
        reader: Reader::new(),
        registry: start.registry,
        engine: start.engine,
        output: start.output,
        synth,
        audio: HashMap::new(),
        waiting: None,
        open: None,
        pending: VecDeque::new(),
        volume: 100,
        muted: false,
        subscribers: Vec::new(),
        not_ready: None,
        warm_error: None,
        status: EngineStatus::ready(),
        status_changes: 0,
        whole: start.whole,
        hold: None,
        code: CodeReading::default(),
        pause_after: HashSet::new(),
        item_voices: HashMap::new(),
        next_text: None,
        prepared: None,
        next_prepared: u64::MAX,
        adopted: HashMap::new(),
    };
    thread::Builder::new()
        .name("sonara-reader".into())
        .spawn(move || {
            l.init(start.voice, start.rate, start.volume);
            loop {
                match rx.recv_timeout(l.poll()) {
                    Ok(msg) => {
                        if !l.handle(msg) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
                l.release_hold();
                l.check_status();
            }
            l.close();
            // The forwarder ends by itself within `FORWARD_POLL`: waiting
            // for it here would hold up every shutdown.
            stop.store(true, Ordering::SeqCst);
        })
        .map_err(|e| Error::Start(e.to_string()))
}

/// Pass the output's events to the inbox until shutdown.
fn forward(events: Receiver<AudioEvent>, tx: Sender<Msg>, stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        match events.recv_timeout(FORWARD_POLL) {
            Ok(e) => {
                if tx.send(Msg::Audio(e)).is_err() {
                    return;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// The audio of one chunk: on its way, arriving (a streaming engine,
/// #235), or the engine's answer.
enum Slot {
    Pending,
    Streaming(Vec<PcmChunk>),
    Ready(std::result::Result<Vec<PcmChunk>, String>),
}

/// A `PlayChunk` whose audio is not in the output yet.
struct Waiting {
    item: ItemId,
    chunk: usize,
    gen: u64,
    /// A `PauseOutput` arrived meanwhile: load it on `ResumeOutput`.
    paused: bool,
}

/// A chunk synthesized ahead of its item (`ReaderHandle::prepare`), kept in
/// `Loop::audio` under an id of its own.
struct Prepared {
    id: ItemId,
    sound: Sound,
}

/// Everything that decides how a chunk sounds.
#[derive(Clone)]
struct Sound {
    words: String,
    voice: String,
    rate: u32,
    engine: Arc<dyn Engine>,
    /// The silence after a code line, in milliseconds.
    pause_ms: Option<u32>,
}

impl PartialEq for Sound {
    fn eq(&self, o: &Sound) -> bool {
        self.words == o.words
            && self.voice == o.voice
            && self.rate == o.rate
            && self.pause_ms == o.pause_ms
            && Arc::ptr_eq(&self.engine, &o.engine)
    }
}

struct Loop {
    reader: Reader,
    registry: Arc<Registry>,
    engine: Arc<dyn Engine>,
    output: Box<dyn Output>,
    synth: Synth,
    /// Synthesized audio (or the failure) per chunk, until its item ends.
    audio: HashMap<(ItemId, usize), Slot>,
    waiting: Option<Waiting>,
    /// The chunk playing while its audio still arrives (`Output::play_open`):
    /// its item, chunk and gen, so later pieces are appended and its end
    /// finishes it.
    open: Option<(ItemId, usize, u64)>,
    /// Failures found while carrying out effects, fed to the reader after
    /// the current batch (a failed synthesis surfaces at its play).
    pending: VecDeque<AudioEvent>,
    volume: u8,
    muted: bool,
    subscribers: Vec<Sender<Event>>,
    /// Why the current engine failed its warm-up, told again to each new
    /// subscriber (they can only subscribe once `new` returned).
    not_ready: Option<String>,
    /// The current engine's failed warm-up, while it has not spoken since
    /// (#274): an engine that calls itself ready (OneCore with no usable
    /// voices) is reported `unavailable` with this message meanwhile.
    warm_error: Option<String>,
    /// The current engine's status as last told to subscribers.
    status: EngineStatus,
    /// How many status changes were told (`Event::EngineStatus::changes`).
    status_changes: u64,
    /// Shared with the handle: the current engine sends whole messages.
    whole: Arc<AtomicBool>,
    /// No item's first chunk reaches the output before this
    /// (`ReaderHandle::hold_start`, #238): it waits as `waiting`.
    hold: Option<Instant>,
    /// How code is read (#295).
    code: CodeReading,
    /// Code line chunks that get `code.pause_ms` of silence after them.
    pause_after: HashSet<(ItemId, usize)>,
    /// The items read in a voice of their own (`speak_as`), until they end.
    item_voices: HashMap<ItemId, (Arc<dyn Engine>, String)>,
    /// The text to prepare, until it is spoken (`prepare_next`).
    next_text: Option<String>,
    prepared: Option<Prepared>,
    /// The next prepared chunk's id, counting down (items count up).
    next_prepared: u64,
    /// Prepared chunks taken over while they were made: where their audio
    /// goes.
    adopted: HashMap<ItemId, (ItemId, usize)>,
}

impl Loop {
    fn init(&mut self, voice: Option<String>, rate: u32, volume: u8) {
        let fx = self.reader.set_voice(voice);
        self.tell_voice();
        self.run(fx);
        let fx = self.reader.set_rate(rate);
        self.run(fx);
        self.volume = self.reader.state().volume;
        let fx = self.reader.set_volume(volume);
        self.run(fx);
        self.status = self.current_status();
        let fx = self.reader.set_lookahead(self.engine.lookahead());
        self.run(fx);
        let fx = self.set_chunking();
        self.run(fx);
        self.synth.warm(self.engine.clone());
    }

    /// Tell the engine which voice is in use: its status is about that one.
    fn tell_voice(&self) {
        let voice = self.reader.state().voice.unwrap_or_default();
        self.engine.voice_in_use(&voice);
    }

    /// Cut items as the current engine asks (#235), and tell the handle.
    fn set_chunking(&mut self) -> Vec<Effect> {
        let c = chunking(self.engine.as_ref());
        self.whole.store(c != Chunking::Sentences, Ordering::SeqCst);
        self.reader.set_chunking(c)
    }

    /// The current engine's status, except that one which calls itself
    /// ready while its warm-up failed (and it has not spoken since) is
    /// `unavailable`, with the warm-up's error (#274).
    fn current_status(&self) -> EngineStatus {
        let status = self.engine.status();
        match &self.warm_error {
            Some(error) if status.readiness == Readiness::Ready => EngineStatus {
                readiness: Readiness::Unavailable,
                message: Some(error.clone()),
                ..status
            },
            _ => status,
        }
    }

    /// Tell subscribers when the current engine's status changed (a model
    /// loaded, a download moved on or failed), with a log line when its
    /// readiness changed (not for every bit of download progress).
    fn check_status(&mut self) {
        let status = self.current_status();
        if status != self.status {
            let moved = status.readiness != self.status.readiness;
            // A failed warm-up was logged already ("is not ready: ...").
            let warm_failure =
                self.warm_error.is_some() && status.readiness == Readiness::Unavailable;
            self.status = status.clone();
            self.status_changes += 1;
            if moved && !warm_failure {
                self.broadcast(Event::Log {
                    message: format!("engine '{}' is {status}", self.engine.id()),
                });
            }
            self.broadcast(Event::EngineStatus {
                engine: self.engine.id(),
                status,
                changes: self.status_changes,
            });
        }
    }

    /// Handle one message; false ends the loop.
    fn handle(&mut self, msg: Msg) -> bool {
        let go_on = self.dispatch(msg);
        if go_on {
            self.prepare_next();
        }
        go_on
    }

    fn dispatch(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Speak {
                text,
                mode,
                interrupt,
                label,
                voice,
                reply,
            } => {
                let (id, fx) = self.reader.speak(&text, mode, interrupt, label);
                // Before its chunks are synthesized (`fx`).
                if let Some(pick) = voice.and_then(|v| self.item_voice(&v)) {
                    self.item_voices.insert(id, pick);
                }
                self.run(fx);
                if self.next_text.as_ref() == Some(&text) {
                    // Its audio was taken over, or did not fit.
                    self.next_text = None;
                    self.drop_prepared();
                }
                let _ = reply.send(id);
            }
            Msg::Prepare(text) => {
                if text != self.next_text {
                    self.drop_prepared();
                    self.next_text = text;
                }
            }
            Msg::Control(c, reply) => {
                let fx = self.reader.control(c);
                self.run(fx);
                // A stop or skip that leaves nothing to read: the text to
                // prepare may be dropped with it, so it is not started now
                // (what is made already stays).
                if self.prepared.is_none() && self.reader.state().now_playing.is_none() {
                    self.next_text = None;
                }
                let _ = reply.send(());
            }
            Msg::Set { key, value, reply } => {
                let r = self.set(key, value);
                let _ = reply.send(r);
            }
            Msg::Get { key, reply } => {
                let _ = reply.send(self.get(key));
            }
            Msg::State(reply) => {
                let _ = reply.send(self.reader.state());
            }
            Msg::EngineStatus(reply) => {
                // Tell a change first, so the answer and the count agree.
                self.check_status();
                let _ = reply.send((self.status.clone(), self.status_changes));
            }
            Msg::Subscribe(reply) => {
                let (tx, rx) = channel();
                if let Some(message) = &self.not_ready {
                    let _ = tx.send(Event::Log {
                        message: message.clone(),
                    });
                }
                self.subscribers.push(tx);
                let _ = reply.send(rx);
            }
            Msg::Clip {
                samples,
                sample_rate,
                reply,
            } => {
                self.output.play_clip(&samples, sample_rate);
                let _ = reply.send(());
            }
            Msg::HoldStart(until, reply) => {
                self.hold = Some(until);
                let _ = reply.send(());
            }
            Msg::Code(code, reply) => {
                let fx = self.reader.set_code_step(code.step);
                self.code = code;
                self.run(fx);
                let _ = reply.send(());
            }
            Msg::GetCode(reply) => {
                let _ = reply.send(self.code.clone());
            }
            Msg::Audio(e) => self.audio_event(e),
            Msg::Synthesized(done) => self.synthesized(done),
            Msg::Shutdown => return false,
        }
        true
    }

    /// Stop speech (subscribers see the items end), cancel synthesis and
    /// release the output and the subscribers.
    fn close(&mut self) {
        let fx = self.reader.control(Control::Stop);
        self.run(fx);
        self.synth.shutdown();
        self.subscribers.clear();
    }

    /// How a chunk of `item` sounds now. Code (#295): slower, a pause after
    /// each line, the step hint after a block's announcement.
    fn sound(&self, item: Option<ItemId>, text: &str) -> Sound {
        let state = self.reader.state();
        let kind = code_speech::kind(text);
        let mut words = code_speech::unmarked(text).to_string();
        let mut rate = state.rate;
        if kind != CodeKind::Prose {
            rate = (state.rate * u32::from(self.code.speed) / 100).max(1);
        }
        let pause_ms = self.code.pause_ms;
        if kind == CodeKind::Start && self.code.step {
            words.push_str(&format!(" Use {} for the next line.", self.code.next_key));
        }
        let (engine, voice) = match item.and_then(|i| self.item_voices.get(&i)) {
            Some((e, v)) => (e.clone(), v.clone()),
            None => (self.engine.clone(), state.voice.unwrap_or_default()),
        };
        Sound {
            words,
            voice,
            rate,
            engine,
            pause_ms: (kind == CodeKind::Line && pause_ms > 0).then_some(pause_ms),
        }
    }

    fn synthesize(&mut self, item: ItemId, chunk: usize, s: Sound) {
        self.audio.insert((item, chunk), Slot::Pending);
        if s.pause_ms.is_some() {
            self.pause_after.insert((item, chunk));
        }
        self.synth.push_job(Job {
            item,
            chunk,
            text: s.words,
            voice: s.voice,
            rate: s.rate,
            engine: s.engine,
        });
    }

    /// Synthesize the start of `next_text` (`ReaderHandle::prepare`) once it
    /// is within the lookahead, as if it was queued: it must not take the
    /// engine before the chunks of the item being read.
    fn prepare_next(&mut self) {
        let Some(text) = self.next_text.as_ref().filter(|_| self.prepared.is_none()) else {
            return;
        };
        let s = self.reader.state();
        let before = s.now_playing.map_or(0, |n| n.chunks - 1 - n.chunk);
        if s.queued > 0 || before >= self.reader.lookahead() {
            return;
        }
        let first = match self.reader.chunking() {
            Chunking::Sentences => split_chunks(text).into_iter().next(),
            Chunking::Message { .. } => None,
        };
        let Some(first) = first else {
            return;
        };
        let sound = self.sound(None, &first);
        let id = ItemId(self.next_prepared);
        self.next_prepared -= 1;
        self.synthesize(id, 0, sound.clone());
        self.prepared = Some(Prepared { id, sound });
    }

    fn drop_prepared(&mut self) {
        if let Some(p) = self.prepared.take() {
            self.audio.remove(&(p.id, 0));
            self.pause_after.remove(&(p.id, 0));
            self.synth.drop_item(p.id);
        }
    }

    /// Give the prepared audio to a chunk that sounds the same. False when
    /// there is none.
    fn adopt(&mut self, item: ItemId, chunk: usize, sound: &Sound) -> bool {
        let Some(p) = self.prepared.take_if(|p| p.sound == *sound) else {
            return false;
        };
        let Some(slot) = self.audio.remove(&(p.id, 0)) else {
            return false;
        };
        if self.pause_after.remove(&(p.id, 0)) {
            self.pause_after.insert((item, chunk));
        }
        if !matches!(slot, Slot::Ready(_)) {
            self.synth.readdress(p.id, item, chunk);
            self.adopted.insert(p.id, (item, chunk));
        }
        self.audio.insert((item, chunk), slot);
        true
    }

    /// The engine and voice id of `v`, when the registry offers them.
    fn item_voice(&self, v: &crate::ItemVoice) -> Option<(Arc<dyn Engine>, String)> {
        let engine = self.registry.get(&v.engine).ok()?;
        let voice = settings::resolve_voice(engine.as_ref(), Some(&v.voice)).ok()??;
        Some((engine, voice))
    }

    fn set(&mut self, key: Key, value: Value) -> Result<()> {
        let fx = match key {
            Key::Volume => {
                let v = settings::check_volume(settings::number(key, &value)?)?;
                self.reader.set_volume(v)
            }
            Key::Rate => {
                let v = settings::check_rate(settings::number(key, &value)?)?;
                self.reader.set_rate(v)
            }
            Key::Voice => {
                let voice = match &value {
                    Value::Null => None,
                    Value::Text(t) => settings::resolve_voice(self.engine.as_ref(), Some(t))?,
                    other => {
                        return Err(Error::BadValue {
                            key,
                            reason: format!("expected a voice name or null, got {other:?}"),
                        })
                    }
                };
                self.reader.set_voice(voice)
            }
            Key::Engine => {
                let Value::Text(id) = &value else {
                    return Err(Error::BadValue {
                        key,
                        reason: format!("expected an engine id, got {value:?}"),
                    });
                };
                let engine = self.registry.get(id)?;
                if Arc::ptr_eq(&engine, &self.engine) {
                    return Ok(());
                }
                // The same id in a new instance: the host replaced it (an
                // edited profile). It applies from the next chunk, with the
                // voice kept.
                let same_id = engine.id() == self.engine.id();
                self.engine = engine;
                self.drop_prepared();
                self.not_ready = None;
                self.warm_error = None;
                let mut fx = self.reader.set_lookahead(self.engine.lookahead());
                fx.extend(self.set_chunking());
                self.synth.warm(self.engine.clone());
                // A voice of the old engine means nothing to the new one.
                match self.reader.state().voice {
                    Some(v) if !same_id && !settings::offers(self.engine.as_ref(), &v) => {
                        fx.extend(self.reader.set_voice(None))
                    }
                    _ => {}
                }
                fx
            }
        };
        if matches!(key, Key::Voice | Key::Engine) {
            self.tell_voice();
        }
        self.run(fx);
        Ok(())
    }

    fn get(&self, key: Key) -> Value {
        let s = self.reader.state();
        match key {
            Key::Volume => Value::Number(s.volume as u64),
            Key::Rate => Value::Number(s.rate as u64),
            Key::Voice => s.voice.map_or(Value::Null, Value::Text),
            Key::Engine => Value::Text(self.engine.id().as_str().to_string()),
        }
    }

    fn broadcast(&mut self, e: Event) {
        self.subscribers.retain(|s| s.send(e.clone()).is_ok());
    }

    fn audio_event(&mut self, e: AudioEvent) {
        let fx = self.reader.on_audio(e);
        self.run(fx);
    }

    /// A piece of a chunk still being made (#235): kept, and played at once
    /// when the reader waits for that chunk (appended when it plays).
    fn part(&mut self, item: ItemId, chunk: usize, pcm: PcmChunk) {
        let (item, chunk) = self.adopted.get(&item).copied().unwrap_or((item, chunk));
        match self.audio.get_mut(&(item, chunk)) {
            Some(Slot::Pending) => {
                self.audio
                    .insert((item, chunk), Slot::Streaming(vec![pcm.clone()]));
            }
            Some(Slot::Streaming(v)) => v.push(pcm.clone()),
            // The item ended meanwhile.
            _ => return,
        }
        if let Some((i, c, gen)) = self.open {
            if (i, c) == (item, chunk) {
                self.output.append(gen, vec![pcm]);
                return;
            }
        }
        let wanted =
            matches!(&self.waiting, Some(w) if w.item == item && w.chunk == chunk && !w.paused);
        if wanted {
            let w = self.waiting.take().expect("waiting");
            self.load(w.item, w.chunk, w.gen);
            self.drain();
        }
    }

    fn synthesized(&mut self, done: Done) {
        let (item, chunk, result) = match done {
            Done::Part { item, chunk, pcm } => return self.part(item, chunk, pcm),
            Done::Cut { item, chunk, error } => {
                if self.prepared.as_ref().is_some_and(|p| p.id == item) {
                    // Made ahead only: its item makes it again, in full.
                    self.next_text = None;
                    self.drop_prepared();
                    return;
                }
                let (item, chunk) = self.adopted.get(&item).copied().unwrap_or((item, chunk));
                // Nothing to tell once the item ended.
                if self.audio.contains_key(&(item, chunk)) {
                    self.broadcast(Event::Log {
                        message: format!(
                            "synthesis broke off for item {} chunk {chunk}: {error}",
                            item.0
                        ),
                    });
                }
                return;
            }
            Done::Chunk {
                item,
                chunk,
                engine,
                result,
            } => {
                // It speaks after all (voices installed since): ready.
                if result.is_ok() && engine == self.engine.id() {
                    self.not_ready = None;
                    self.warm_error = None;
                }
                if result.is_err() && self.prepared.as_ref().is_some_and(|p| p.id == item) {
                    // Made ahead only: its item tries again and tells.
                    self.next_text = None;
                    self.drop_prepared();
                    return;
                }
                let (item, chunk) = self.adopted.remove(&item).unwrap_or((item, chunk));
                (item, chunk, result)
            }
            Done::WarmFailed {
                engine,
                message,
                error,
            } => {
                if engine == self.engine.id() {
                    self.not_ready = Some(message.clone());
                    self.warm_error = Some(error);
                }
                self.broadcast(Event::Log { message });
                return;
            }
        };
        // Not pending: the item ended meanwhile (a cancelled job lands here).
        if !matches!(
            self.audio.get(&(item, chunk)),
            Some(Slot::Pending) | Some(Slot::Streaming(_))
        ) {
            return;
        }
        let mut result = result.map_err(|e| e.to_string());
        // The pause after a code line (#295), in the chunk's own format.
        let pause = self
            .pause_after
            .remove(&(item, chunk))
            .then(|| self.silence(&result, item, chunk))
            .flatten();
        if let (Ok(pcm), Some(s)) = (&mut result, &pause) {
            pcm.push(s.clone());
        }
        if let Err(reason) = &result {
            self.broadcast(Event::Log {
                message: format!(
                    "synthesis failed for item {} chunk {chunk}: {reason}",
                    item.0
                ),
            });
        }
        self.audio.insert((item, chunk), Slot::Ready(result));
        // Playing while it arrived: it ends after its last audio.
        if let Some((i, c, gen)) = self.open {
            if (i, c) == (item, chunk) {
                self.open = None;
                if let Some(s) = pause {
                    self.output.append(gen, vec![s]);
                }
                self.output.finish(gen);
                return;
            }
        }
        let ready = matches!(&self.waiting, Some(w) if w.item == item && w.chunk == chunk);
        if ready {
            let w = self.waiting.take().expect("waiting");
            if w.paused {
                // Loaded on ResumeOutput; a failure is reported at once.
                if let Some(Slot::Ready(Ok(_))) = self.audio.get(&(item, chunk)) {
                    self.waiting = Some(w);
                    return;
                }
            }
            self.load(w.item, w.chunk, w.gen);
            self.drain();
        }
    }

    /// `code.pause_ms` of silence in the format of the chunk's audio (the
    /// result, else the pieces that streamed in).
    fn silence(
        &self,
        result: &std::result::Result<Vec<PcmChunk>, String>,
        item: ItemId,
        chunk: usize,
    ) -> Option<PcmChunk> {
        let like = match (result, self.audio.get(&(item, chunk))) {
            (Ok(pcm), _) if !pcm.is_empty() => pcm.last().cloned(),
            (_, Some(Slot::Streaming(parts))) => parts.last().cloned(),
            _ => None,
        }?;
        let per_ms = u64::from(like.sample_rate) * u64::from(like.channels) / 1000;
        let n = (per_ms * u64::from(self.code.pause_ms)) as usize;
        (n > 0).then(|| PcmChunk {
            samples: vec![0; n],
            sample_rate: like.sample_rate,
            channels: like.channels,
        })
    }

    fn run(&mut self, fx: Vec<Effect>) {
        for f in fx {
            self.apply(f);
        }
        self.drain();
    }

    fn drain(&mut self) {
        while let Some(e) = self.pending.pop_front() {
            let fx = self.reader.on_audio(e);
            for f in fx {
                self.apply(f);
            }
        }
    }

    /// How long the loop may wait for a message: until the next status
    /// poll, or the end of a hold.
    fn poll(&self) -> Duration {
        match self.hold {
            Some(until) => until
                .saturating_duration_since(Instant::now())
                .min(STATUS_POLL),
            None => STATUS_POLL,
        }
    }

    /// Whether the hold still keeps items from starting (dropped once over).
    fn held(&mut self) -> bool {
        match self.hold {
            Some(until) if Instant::now() < until => true,
            _ => {
                self.hold = None;
                false
            }
        }
    }

    /// The hold is over: load the chunk it kept, if its audio is there (else
    /// it loads when synthesized, as any waiting chunk).
    fn release_hold(&mut self) {
        if self.hold.is_none() || self.held() {
            return;
        }
        let ready = matches!(&self.waiting, Some(w) if !w.paused && matches!(
            self.audio.get(&(w.item, w.chunk)),
            Some(Slot::Ready(_)) | Some(Slot::Streaming(_))
        ));
        if ready {
            let w = self.waiting.take().expect("waiting");
            self.load(w.item, w.chunk, w.gen);
            self.drain();
        }
    }

    /// Hand a chunk's audio to the output, or report why there is none.
    /// An item's first chunk waits while a hold is on (`release_hold`).
    fn load(&mut self, item: ItemId, chunk: usize, gen: u64) {
        self.open = None;
        if chunk == 0 && self.held() {
            self.waiting = Some(Waiting {
                item,
                chunk,
                gen,
                paused: false,
            });
            if matches!(self.audio.get(&(item, chunk)), Some(Slot::Pending)) {
                self.synth.promote(item, chunk);
            }
            return;
        }
        match self.audio.get(&(item, chunk)) {
            Some(Slot::Ready(Ok(pcm))) => self.output.play(pcm.clone(), item, chunk, gen),
            // Still arriving: play what came, the rest is appended.
            Some(Slot::Streaming(pcm)) => {
                self.output.play_open(pcm.clone(), item, chunk, gen);
                self.open = Some((item, chunk, gen));
            }
            Some(Slot::Ready(Err(reason))) => self.pending.push_back(AudioEvent::Failed {
                gen,
                reason: reason.clone(),
            }),
            Some(Slot::Pending) => {
                self.waiting = Some(Waiting {
                    item,
                    chunk,
                    gen,
                    paused: false,
                });
                self.synth.promote(item, chunk);
            }
            None => self.pending.push_back(AudioEvent::Failed {
                gen,
                reason: "chunk was never synthesized".into(),
            }),
        }
    }

    fn apply(&mut self, f: Effect) {
        match f {
            Effect::Synthesize { item, chunk, text } => {
                let sound = self.sound(Some(item), &text);
                if !self.adopt(item, chunk, &sound) {
                    self.synthesize(item, chunk, sound);
                }
            }
            Effect::PlayChunk { item, chunk, gen } => {
                self.waiting = None;
                self.load(item, chunk, gen);
            }
            Effect::PauseOutput => match &mut self.waiting {
                Some(w) => w.paused = true,
                None => self.output.pause(),
            },
            Effect::ResumeOutput => match self.waiting.take() {
                Some(w)
                    if matches!(
                        self.audio.get(&(w.item, w.chunk)),
                        Some(Slot::Ready(_)) | Some(Slot::Streaming(_))
                    ) =>
                {
                    self.load(w.item, w.chunk, w.gen)
                }
                Some(mut w) => {
                    w.paused = false;
                    self.waiting = Some(w);
                }
                None => self.output.resume(),
            },
            Effect::StopOutput => {
                self.open = None;
                if self.waiting.take().is_none() {
                    self.output.stop();
                }
            }
            Effect::Mute => {
                self.muted = true;
                self.output.set_volume(0);
            }
            Effect::Unmute => {
                self.muted = false;
                self.output.set_volume(self.volume);
            }
            Effect::SetVolume(v) => {
                self.volume = v;
                if !self.muted {
                    self.output.set_volume(v);
                }
            }
            Effect::Emit(e) => {
                if let CoreEvent::Item { item_id, phase } = &e {
                    if *phase != ItemPhase::Started {
                        if self.open.is_some_and(|(i, _, _)| i == *item_id) {
                            self.open = None;
                        }
                        self.audio.retain(|(item, _), _| item != item_id);
                        self.pause_after.retain(|(item, _)| item != item_id);
                        self.item_voices.remove(item_id);
                        self.adopted.retain(|_, (item, _)| item != item_id);
                        self.synth.drop_item(*item_id);
                    }
                }
                self.broadcast(e.into());
            }
        }
    }
}
