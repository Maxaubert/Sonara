//! An output for tests (feature `test-util`): it plays nothing, records every
//! call, and sends `AudioEvent`s only when the test says so, so a test
//! decides exactly when a chunk starts, finishes or fails.
use crate::{AudioEvent, ItemId, Output, PcmChunk};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// One call the output received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputCall {
    Play {
        item: ItemId,
        chunk: usize,
        gen: u64,
        /// Total samples over all PCM chunks.
        samples: usize,
    },
    /// A chunk still being made (#235): more comes with `Append`.
    PlayOpen {
        item: ItemId,
        chunk: usize,
        gen: u64,
        samples: usize,
    },
    Append {
        gen: u64,
        samples: usize,
    },
    Finish {
        gen: u64,
    },
    Pause,
    Resume,
    Stop,
    SetVolume(u8),
    PlayClip {
        samples: usize,
        sample_rate: u32,
    },
}

#[derive(Debug, Default)]
struct Inner {
    calls: Vec<OutputCall>,
    /// Every call with when it came (`timed_calls`; never taken).
    timed: Vec<(Instant, OutputCall)>,
    /// gen of the loaded chunk.
    loaded: Option<u64>,
    /// The loaded chunk is still being made (`play_open` without `finish`).
    open: bool,
    paused: bool,
    volume: u8,
    /// When set, every play fails at once with this reason (a dead device).
    fail_plays: Option<String>,
    /// How long each clip takes to start (`late_clips`): a slow machine.
    clip_delay: Duration,
}

/// Clones share one recording: give one to the host, keep one in the test.
#[derive(Debug, Clone)]
pub struct TestOutput {
    inner: Arc<Mutex<Inner>>,
    events: Sender<AudioEvent>,
}

impl Inner {
    fn record(&mut self, call: OutputCall) {
        self.timed.push((Instant::now(), call.clone()));
        self.calls.push(call);
    }
}

impl TestOutput {
    pub fn new() -> (Self, Receiver<AudioEvent>) {
        let (events, rx) = channel();
        let inner = Inner {
            volume: 100,
            ..Inner::default()
        };
        (
            TestOutput {
                inner: Arc::new(Mutex::new(inner)),
                events,
            },
            rx,
        )
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        // A test that panicked while holding the lock already failed.
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Every call so far with when it came (`take_calls` does not clear
    /// it): for tests about timing, such as clips that must not overlap.
    pub fn timed_calls(&self) -> Vec<(Instant, OutputCall)> {
        self.lock().timed.clone()
    }

    /// Make every clip start `delay` after it was asked for, as on a busy
    /// machine whose threads wake late.
    pub fn late_clips(&self, delay: Duration) {
        self.lock().clip_delay = delay;
    }

    /// Every call so far.
    pub fn calls(&self) -> Vec<OutputCall> {
        self.lock().calls.clone()
    }

    /// The calls since the last `take_calls`.
    pub fn take_calls(&self) -> Vec<OutputCall> {
        std::mem::take(&mut self.lock().calls)
    }

    /// gen of the loaded chunk, if any.
    pub fn loaded(&self) -> Option<u64> {
        self.lock().loaded
    }

    pub fn paused(&self) -> bool {
        self.lock().paused
    }

    pub fn volume(&self) -> u8 {
        self.lock().volume
    }

    /// Make every later play fail at once, as a device that is gone.
    pub fn fail_plays(&self, reason: Option<&str>) {
        self.lock().fail_plays = reason.map(str::to_string);
    }

    /// Send any event, also a stale one.
    pub fn send(&self, e: AudioEvent) {
        let _ = self.events.send(e);
    }

    /// The loaded chunk's audio began. Panics if nothing is loaded.
    pub fn start(&self) {
        let gen = self.lock().loaded.expect("start: nothing loaded");
        self.send(AudioEvent::ChunkStarted { gen });
    }

    /// The loaded chunk played to its end and is unloaded.
    pub fn finish(&self) {
        let gen = self.lock().loaded.take().expect("finish: nothing loaded");
        self.send(AudioEvent::ChunkFinished { gen });
    }

    /// The loaded chunk, if any, plays to its end at once: `ChunkStarted`,
    /// then `ChunkFinished`, and it is unloaded, as a real output does. One
    /// step under the lock, so a thread that keeps playing whatever is
    /// loaded never races the host's `play` or `stop` (#269). Like a real
    /// output it plays nothing while paused, nor a chunk still being made
    /// (`play_open` without `finish`): then it returns `None`. Returns the
    /// gen it played.
    pub fn play_through(&self) -> Option<u64> {
        let mut inner = self.lock();
        if inner.paused || inner.open {
            return None;
        }
        let gen = inner.loaded.take()?;
        let _ = self.events.send(AudioEvent::ChunkStarted { gen });
        let _ = self.events.send(AudioEvent::ChunkFinished { gen });
        Some(gen)
    }

    /// The loaded chunk failed and is unloaded.
    pub fn fail(&self, reason: &str) {
        let gen = self.lock().loaded.take().expect("fail: nothing loaded");
        self.send(AudioEvent::Failed {
            gen,
            reason: reason.to_string(),
        });
    }

    /// The device went away with the loaded chunk on it.
    pub fn lose_device(&self) {
        let gen = self
            .lock()
            .loaded
            .take()
            .expect("lose_device: nothing loaded");
        self.send(AudioEvent::DeviceLost {
            gen,
            reason: "audio device lost: test".into(),
        });
    }
}

impl Output for TestOutput {
    fn play(&mut self, pcm: Vec<PcmChunk>, item: ItemId, chunk_index: usize, gen: u64) {
        let samples = pcm.iter().map(|c| c.samples.len()).sum();
        let mut inner = self.lock();
        inner.record(OutputCall::Play {
            item,
            chunk: chunk_index,
            gen,
            samples,
        });
        inner.paused = false;
        inner.open = false;
        if let Some(reason) = inner.fail_plays.clone() {
            inner.loaded = None;
            drop(inner);
            self.send(AudioEvent::Failed { gen, reason });
        } else {
            inner.loaded = Some(gen);
        }
    }

    fn play_open(&mut self, pcm: Vec<PcmChunk>, item: ItemId, chunk_index: usize, gen: u64) {
        let samples = pcm.iter().map(|c| c.samples.len()).sum();
        let mut inner = self.lock();
        inner.record(OutputCall::PlayOpen {
            item,
            chunk: chunk_index,
            gen,
            samples,
        });
        inner.paused = false;
        inner.loaded = Some(gen);
        inner.open = true;
    }

    fn append(&mut self, gen: u64, pcm: Vec<PcmChunk>) {
        let samples = pcm.iter().map(|c| c.samples.len()).sum();
        self.lock().record(OutputCall::Append { gen, samples });
    }

    fn finish(&mut self, gen: u64) {
        let mut inner = self.lock();
        inner.record(OutputCall::Finish { gen });
        if inner.loaded == Some(gen) {
            inner.open = false;
        }
    }

    fn pause(&mut self) {
        let mut inner = self.lock();
        inner.record(OutputCall::Pause);
        inner.paused = true;
    }

    fn resume(&mut self) {
        let mut inner = self.lock();
        inner.record(OutputCall::Resume);
        inner.paused = false;
    }

    fn stop(&mut self) {
        let mut inner = self.lock();
        inner.record(OutputCall::Stop);
        inner.loaded = None;
        inner.open = false;
        inner.paused = false;
    }

    fn set_volume(&mut self, percent: u8) {
        let mut inner = self.lock();
        inner.record(OutputCall::SetVolume(percent));
        inner.volume = percent;
    }

    fn play_clip(&mut self, samples: &[i16], sample_rate: u32) {
        let delay = self.lock().clip_delay;
        std::thread::sleep(delay);
        self.lock().record(OutputCall::PlayClip {
            samples: samples.len(),
            sample_rate,
        });
    }
}
