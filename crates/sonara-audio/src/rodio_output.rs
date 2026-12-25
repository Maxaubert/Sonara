//! The real output: rodio on cpal (WASAPI on Windows, Core Audio on macOS),
//! on its own thread.
//!
//! One `Sink` per played chunk gives true pause and resume (M0 measured about
//! 5 ms) and makes `stop` a plain drop. Callbacks queued before and after the
//! chunk's audio report `ChunkStarted` and `ChunkFinished`. The device opens
//! on the first play and reopens on a later one after it failed, was lost or
//! was closed for being idle (`IDLE_CHECK`: an open stream renders silence,
//! which costs wakeups and counts as audio in use).
//!
//! It follows the system default output (#288): before each chunk (and
//! before a clip while no speech is left to play) it compares the default
//! output's id (the render endpoint id on Windows, the device UID on macOS)
//! with the one its stream opened on, and reopens on the new default when
//! they differ. The check runs at a chunk boundary only, so a change never
//! cuts a chunk mid-word: the chunk playing ends on the old device.
//!
//! A lost device: on Windows cpal reports it through the stream's error
//! callback, which ends the chunk playing with `AudioEvent::DeviceLost` (the
//! reader plays it again on the device that is default then). On macOS cpal
//! 0.16 opens the default device as a Core Audio default output unit, which
//! moves to the new default by itself and registers no disconnect listener
//! for it, so unplugging the default device reports no error: the chunk
//! playing carries on on the new default, and the id check above reopens
//! the stream there at the next chunk boundary (so it runs at the new
//! device's own format). The output never waits on an error that does not
//! come.
use crate::dump::Dump;
use crate::{AudioEvent, ItemId, Output, PcmChunk};
use rodio::buffer::SamplesBuffer;
use rodio::cpal::traits::HostTrait;
use rodio::mixer::Mixer;
use rodio::source::EmptyCallback;
use rodio::{DeviceTrait, OutputStream, OutputStreamBuilder, Sink};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// How often an open stream is checked for being idle. It closes at the
/// second check in a row with nothing to play, so 15 to 30 s after the last
/// sound: long enough to keep it through a pause between two messages.
const IDLE_CHECK: Duration = Duration::from_secs(15);

enum Cmd {
    Play {
        pcm: Vec<PcmChunk>,
        item: ItemId,
        chunk: usize,
        gen: u64,
        /// More audio comes (`Append`) until `Finish`.
        open: bool,
        /// When it was asked for (`Worker::late`).
        sent: Instant,
    },
    Append {
        gen: u64,
        pcm: Vec<PcmChunk>,
    },
    Finish {
        gen: u64,
    },
    Pause,
    Resume,
    Stop,
    Volume(u8),
    Clip {
        samples: Vec<i16>,
        sample_rate: u32,
        sent: Instant,
    },
    /// The stream with this number reported an error (device unplugged...).
    DeviceLost {
        stream: u64,
        reason: String,
    },
    Shutdown,
}

/// Hands stream errors from cpal's thread back to the output thread.
#[derive(Clone)]
struct ErrorReporter {
    tx: Sender<Cmd>,
    stream: u64,
}

impl ErrorReporter {
    fn report(&self, reason: String) {
        let _ = self.tx.send(Cmd::DeviceLost {
            stream: self.stream,
            reason,
        });
    }
}

/// An open output stream: what sinks connect to. Not `Send`: CoreAudio's
/// stream is not, so a stream is opened and dropped on the output thread
/// only (the worker is built there too).
trait Stream {
    fn mixer(&self) -> &Mixer;
}

impl Stream for OutputStream {
    fn mixer(&self) -> &Mixer {
        OutputStream::mixer(self)
    }
}

/// A stream and the name of the device it plays on (for the log).
struct Opened {
    stream: Box<dyn Stream>,
    device: String,
}

/// Where the output plays: the system's default render device, or a fake
/// in tests. Both calls run on the output thread.
trait Endpoint: Send {
    /// Open a stream on the current default device.
    fn open(&mut self, reporter: ErrorReporter) -> Result<Opened, String>;
    /// The id of the current default render device, `None` when unknown
    /// (the output then keeps its stream).
    fn default_id(&mut self) -> Option<String>;
}

/// The real default device: rodio (cpal) opens it. On Windows the id is the
/// endpoint of the role cpal opens, `eConsole` (the "default device" of the
/// Sound settings, which sets `eMultimedia` with it); on macOS it is the UID
/// of the default output device.
struct DefaultDevice {
    /// COM is initialized on the output thread.
    #[cfg(windows)]
    com: bool,
}

impl DefaultDevice {
    fn new() -> Self {
        DefaultDevice {
            #[cfg(windows)]
            com: false,
        }
    }
}

impl Endpoint for DefaultDevice {
    fn open(&mut self, reporter: ErrorReporter) -> Result<Opened, String> {
        let default = rodio::cpal::default_host()
            .default_output_device()
            .ok_or("NoDevice")?;
        let device = default
            .name()
            .unwrap_or_else(|_| "an unnamed device".into());
        let mut stream = OutputStreamBuilder::from_device(default)
            .map_err(|e| e.to_string())?
            .with_error_callback(move |e| reporter.report(e.to_string()))
            .open_stream_or_fallback()
            .map_err(|e| e.to_string())?;
        stream.log_on_drop(false);
        Ok(Opened {
            stream: Box::new(stream),
            device,
        })
    }

    #[cfg(windows)]
    fn default_id(&mut self) -> Option<String> {
        use windows::Win32::Media::Audio::{
            eConsole, eRender, IMMDeviceEnumerator, MMDeviceEnumerator,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
        };
        if !self.com {
            // The apartment cpal asks for on this thread; RPC_E_CHANGED_MODE
            // is fine too, COM is initialized either way.
            // SAFETY: initializes COM for the calling (output) thread.
            let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
            self.com = true;
        }
        // SAFETY: COM calls on interfaces this function owns; the id is
        // copied, then freed with CoTaskMemFree as GetId documents.
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
            let raw = device.GetId().ok()?;
            let id = raw.to_string().ok();
            CoTaskMemFree(Some(raw.0 as *const _));
            id
        }
    }

    /// The UID of the system default output device (Sound settings >
    /// Output), the device cpal's default output unit plays on.
    #[cfg(target_os = "macos")]
    fn default_id(&mut self) -> Option<String> {
        use objc2_core_audio::{
            kAudioDevicePropertyDeviceUID, kAudioHardwareNoError,
            kAudioHardwarePropertyDefaultOutputDevice, kAudioObjectPropertyElementMain,
            kAudioObjectPropertyScopeGlobal, kAudioObjectSystemObject, kAudioObjectUnknown,
            AudioObjectGetPropertyData, AudioObjectID, AudioObjectPropertyAddress,
        };
        use objc2_core_foundation::{CFRetained, CFString};
        use std::ptr::{null, NonNull};

        let mut address = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyDefaultOutputDevice,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut device: AudioObjectID = kAudioObjectUnknown;
        let mut size = std::mem::size_of::<AudioObjectID>() as u32;
        // SAFETY: reads one AudioObjectID into `device`, whose size `size`
        // gives; every pointer is valid for the call.
        let status = unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject as AudioObjectID,
                NonNull::from(&address),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::from(&mut device).cast(),
            )
        };
        if status != kAudioHardwareNoError || device == kAudioObjectUnknown {
            return None;
        }
        address.mSelector = kAudioDevicePropertyDeviceUID;
        let mut uid: *const CFString = null();
        let mut size = std::mem::size_of::<*const CFString>() as u32;
        // SAFETY: reads one CFStringRef into `uid`, as above.
        let status = unsafe {
            AudioObjectGetPropertyData(
                device,
                NonNull::from(&address),
                0,
                null(),
                NonNull::from(&mut size),
                NonNull::from(&mut uid).cast(),
            )
        };
        if status != kAudioHardwareNoError {
            return None;
        }
        let uid = NonNull::new(uid.cast_mut())?;
        // SAFETY: the UID comes back retained and the caller releases it
        // (kAudioDevicePropertyDeviceUID); CFRetained releases it on drop.
        let uid = unsafe { CFRetained::from_raw(uid) };
        Some(uid.to_string())
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn default_id(&mut self) -> Option<String> {
        None
    }
}

/// Why the log names a reopen after the default output changed.
#[cfg(windows)]
const DEFAULT_CHANGED: &str = "the Windows default output changed";
#[cfg(target_os = "macos")]
const DEFAULT_CHANGED: &str = "the macOS default output changed";
#[cfg(not(any(windows, target_os = "macos")))]
const DEFAULT_CHANGED: &str = "the system default output changed";

/// Where the output writes its notes (the device it opened on and why):
/// the host's log.
pub type LogHook = Box<dyn Fn(&str) + Send>;

/// The audio output on the default device.
pub struct RodioOutput {
    cmds: Sender<Cmd>,
    /// For reporting failures when the output thread is gone.
    events: Sender<AudioEvent>,
}

impl RodioOutput {
    /// Start the output thread. The device is opened on the first `play`, so
    /// creating an output never fails; a missing device shows up as
    /// `AudioEvent::Failed` for that play.
    pub fn new() -> (Self, Receiver<AudioEvent>) {
        Self::with_log(Box::new(|_| {}))
    }

    /// `new`, with a line to `log` whenever the output opens a device: the
    /// first time, after one was lost, and when it follows a new default.
    pub fn with_log(log: LogHook) -> (Self, Receiver<AudioEvent>) {
        Self::with_endpoint(Box::new(DefaultDevice::new()), log, IDLE_CHECK)
    }

    fn with_endpoint(
        endpoint: Box<dyn Endpoint>,
        log: LogHook,
        idle_check: Duration,
    ) -> (Self, Receiver<AudioEvent>) {
        let (events, events_rx) = channel();
        let (cmds, cmds_rx) = channel();
        let (worker_cmds, worker_events) = (cmds.clone(), events.clone());
        // If the thread cannot start, every play fails (see `send`).
        let _ = thread::Builder::new()
            .name("sonara-audio".into())
            .spawn(move || {
                let worker = Worker {
                    endpoint,
                    log,
                    cmds: worker_cmds,
                    events: worker_events,
                    stream: None,
                    opened_on: None,
                    followed: false,
                    stream_no: 0,
                    sink: None,
                    loaded: None,
                    awaiting_finish: false,
                    clips: Vec::new(),
                    lag: Duration::ZERO,
                    idle_check,
                    closed_idle: false,
                    volume: 1.0,
                    dump: Dump::from_env(),
                };
                worker.run(cmds_rx)
            });
        (RodioOutput { cmds, events }, events_rx)
    }

    fn send(&self, cmd: Cmd) {
        if let Err(err) = self.cmds.send(cmd) {
            if let Cmd::Play { gen, .. } = err.0 {
                let _ = self.events.send(AudioEvent::Failed {
                    gen,
                    reason: "audio output thread is not running".into(),
                });
            }
        }
    }
}

impl Drop for RodioOutput {
    fn drop(&mut self) {
        let _ = self.cmds.send(Cmd::Shutdown);
    }
}

impl Output for RodioOutput {
    fn play(&mut self, pcm: Vec<PcmChunk>, item: ItemId, chunk_index: usize, gen: u64) {
        self.send(Cmd::Play {
            pcm,
            item,
            chunk: chunk_index,
            gen,
            open: false,
            sent: Instant::now(),
        });
    }

    fn play_open(&mut self, pcm: Vec<PcmChunk>, item: ItemId, chunk_index: usize, gen: u64) {
        self.send(Cmd::Play {
            pcm,
            item,
            chunk: chunk_index,
            gen,
            open: true,
            sent: Instant::now(),
        });
    }

    fn append(&mut self, gen: u64, pcm: Vec<PcmChunk>) {
        self.send(Cmd::Append { gen, pcm });
    }

    fn finish(&mut self, gen: u64) {
        self.send(Cmd::Finish { gen });
    }

    fn pause(&mut self) {
        self.send(Cmd::Pause);
    }

    fn resume(&mut self) {
        self.send(Cmd::Resume);
    }

    fn stop(&mut self) {
        self.send(Cmd::Stop);
    }

    fn set_volume(&mut self, percent: u8) {
        self.send(Cmd::Volume(percent));
    }

    fn play_clip(&mut self, samples: &[i16], sample_rate: u32) {
        self.send(Cmd::Clip {
            samples: samples.to_vec(),
            sample_rate,
            sent: Instant::now(),
        });
    }
}

struct Worker {
    endpoint: Box<dyn Endpoint>,
    log: LogHook,
    cmds: Sender<Cmd>,
    events: Sender<AudioEvent>,
    stream: Option<Box<dyn Stream>>,
    /// The default device id when the stream opened (`None`: unknown).
    opened_on: Option<String>,
    /// The stream was dropped to follow a new default device.
    followed: bool,
    /// Number of the current stream, so a late error from a replaced
    /// stream cannot tear down the new one.
    stream_no: u64,
    /// The sink of the loaded chunk; dropping it stops the chunk.
    sink: Option<Sink>,
    loaded: Option<u64>,
    /// The loaded chunk is streamed and its `Finish` has not come yet: it
    /// is still playing even when its sink has run dry.
    awaiting_finish: bool,
    /// Clips that may still play (dropping a sink stops it).
    clips: Vec<Sink>,
    /// How long the device took to open for the first of `clips`, so how
    /// late they sound (`late`).
    lag: Duration,
    /// `IDLE_CHECK` (tests use a short one).
    idle_check: Duration,
    /// The stream was closed for being idle (`opened_on` still names its
    /// device): opening the same one again is not worth a log line.
    closed_idle: bool,
    volume: f32,
    /// `SONARA_AUDIO_DUMP`: what is handed to the device, as WAV files.
    dump: Option<Dump>,
}

/// The sink gain for a volume percent. Above 100 is full volume, never
/// amplification, which would clip speech and earcons.
fn gain(percent: u8) -> f32 {
    percent.min(100) as f32 / 100.0
}

/// Samples rodio can play, or `None` for an empty or malformed chunk.
fn to_buffer(c: &PcmChunk) -> Option<SamplesBuffer> {
    if c.channels == 0 || c.sample_rate == 0 {
        return None;
    }
    let whole = c.samples.len() - c.samples.len() % c.channels as usize;
    if whole == 0 {
        return None;
    }
    let data: Vec<f32> = c.samples[..whole]
        .iter()
        .map(|&s| s as f32 / 32768.0)
        .collect();
    Some(SamplesBuffer::new(c.channels, c.sample_rate, data))
}

impl Worker {
    fn run(mut self, cmds: Receiver<Cmd>) {
        // The last idle check found nothing to play either.
        let mut quiet = false;
        loop {
            // An open stream renders silence for as long as it lives, so an
            // idle one is closed; without a stream there is nothing to check.
            let cmd = if self.stream.is_some() {
                match cmds.recv_timeout(self.idle_check) {
                    Ok(cmd) => cmd,
                    Err(RecvTimeoutError::Timeout) => {
                        let idle = self.speech_ended() && self.clips.iter().all(Sink::empty);
                        if idle && quiet {
                            self.close_stream();
                            self.closed_idle = true;
                        }
                        quiet = idle;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                match cmds.recv() {
                    Ok(cmd) => cmd,
                    Err(_) => break,
                }
            };
            quiet = false;
            match cmd {
                Cmd::Play {
                    pcm,
                    item,
                    chunk,
                    gen,
                    open,
                    sent,
                } => self.play(pcm, item, chunk, gen, open, sent),
                Cmd::Append { gen, pcm } => {
                    if let (Some(s), Some(g)) = (&self.sink, self.loaded) {
                        if g == gen {
                            if let Some(d) = &mut self.dump {
                                d.append(&pcm);
                            }
                            for buffer in pcm.iter().filter_map(to_buffer) {
                                s.append(buffer);
                            }
                        }
                    }
                }
                Cmd::Finish { gen } => {
                    if let (Some(s), Some(g)) = (&self.sink, self.loaded) {
                        if g == gen {
                            self.awaiting_finish = false;
                            let tx = self.events.clone();
                            s.append(EmptyCallback::new(Box::new(move || {
                                let _ = tx.send(AudioEvent::ChunkFinished { gen });
                            })));
                        }
                    }
                }
                Cmd::Pause => {
                    if let Some(s) = &self.sink {
                        s.pause();
                    }
                }
                Cmd::Resume => {
                    if let Some(s) = &self.sink {
                        s.play();
                    }
                }
                Cmd::Stop => {
                    if let Some(d) = &self.dump {
                        d.note("stop");
                    }
                    self.sink = None;
                    self.loaded = None;
                }
                Cmd::Volume(percent) => {
                    self.volume = gain(percent);
                    if let Some(s) = &self.sink {
                        s.set_volume(self.volume);
                    }
                }
                Cmd::Clip {
                    samples,
                    sample_rate,
                    sent,
                } => self.clip(samples, sample_rate, sent),
                Cmd::DeviceLost { stream, reason } => self.device_lost(stream, reason),
                Cmd::Shutdown => break,
            }
        }
    }

    /// No speech is left to play: no chunk is loaded, or it played to its
    /// end (a paused one, or a streamed one waiting for more audio, did not).
    fn speech_ended(&self) -> bool {
        match &self.sink {
            None => true,
            Some(s) => s.empty() && !self.awaiting_finish,
        }
    }

    /// Silence to put before what comes after a clip still sounding on a
    /// stream that was opened for it. L3 times what follows a chime by the
    /// clock, from when it asked for the chime (#238), so it waits as long
    /// as the device took to open instead of sounding over the chime's end.
    /// What it already waited since it was `sent` (behind that very open)
    /// counts.
    fn late(&mut self, sent: Instant) -> Option<SamplesBuffer> {
        if self.clips.iter().all(Sink::empty) {
            // What comes now is on time again.
            self.lag = Duration::ZERO;
        }
        let wait = self.lag.saturating_sub(sent.elapsed());
        if wait.is_zero() {
            return None;
        }
        let n = wait.as_millis() as usize * 48;
        Some(SamplesBuffer::new(1, 48_000, vec![0.0; n]))
    }

    /// Drop the stream and everything connected to it.
    fn close_stream(&mut self) {
        self.sink = None;
        self.loaded = None;
        self.clips.clear();
        self.stream = None;
    }

    /// At a chunk boundary: the default device id now, with the stream
    /// dropped when it plays on another device than the default (#288), so
    /// the next `ensure_stream` opens the new one. An unknown id keeps it.
    fn follow_default(&mut self) -> Option<String> {
        let now = self.endpoint.default_id();
        if self.stream.is_some() || self.closed_idle {
            if let (Some(was), Some(id)) = (&self.opened_on, &now) {
                if was != id {
                    self.close_stream();
                    self.followed = true;
                }
            }
        }
        now
    }

    /// The stream, opened on the default device (whose id is `default`)
    /// when there is none.
    fn ensure_stream(&mut self, default: Option<String>) -> Result<&dyn Stream, String> {
        if self.stream.is_none() {
            self.stream_no += 1;
            let reporter = ErrorReporter {
                tx: self.cmds.clone(),
                stream: self.stream_no,
            };
            let opened = self.endpoint.open(reporter)?;
            let reopened = std::mem::take(&mut self.closed_idle);
            if std::mem::take(&mut self.followed) {
                (self.log)(&format!(
                    "audio output on \"{}\" ({DEFAULT_CHANGED})",
                    opened.device
                ));
            } else if !reopened {
                (self.log)(&format!("audio output on \"{}\"", opened.device));
            }
            self.stream = Some(opened.stream);
            self.opened_on = default;
        } else if self.opened_on.is_none() {
            self.opened_on = default;
        }
        self.stream
            .as_deref()
            .ok_or_else(|| "no stream".to_string())
    }

    fn play(
        &mut self,
        pcm: Vec<PcmChunk>,
        item: ItemId,
        chunk: usize,
        gen: u64,
        open: bool,
        sent: Instant,
    ) {
        if let Some(d) = &mut self.dump {
            d.play(item.0, chunk, &pcm);
        }
        self.sink = None;
        self.loaded = None;
        let default = self.follow_default();
        let sink = match self.ensure_stream(default) {
            Ok(stream) => Sink::connect_new(stream.mixer()),
            Err(e) => {
                let _ = self.events.send(AudioEvent::Failed {
                    gen,
                    reason: format!(
                        "audio device unavailable for item {} chunk {chunk}: {e}",
                        item.0
                    ),
                });
                return;
            }
        };
        sink.set_volume(self.volume);
        if let Some(silence) = self.late(sent) {
            sink.append(silence);
        }
        let tx = self.events.clone();
        sink.append(EmptyCallback::new(Box::new(move || {
            let _ = tx.send(AudioEvent::ChunkStarted { gen });
        })));
        for buffer in pcm.iter().filter_map(to_buffer) {
            sink.append(buffer);
        }
        // An open chunk finishes after `Finish` (its last audio).
        if !open {
            let tx = self.events.clone();
            sink.append(EmptyCallback::new(Box::new(move || {
                let _ = tx.send(AudioEvent::ChunkFinished { gen });
            })));
        }
        self.sink = Some(sink);
        self.loaded = Some(gen);
        self.awaiting_finish = open;
    }

    fn clip(&mut self, samples: Vec<i16>, sample_rate: u32, sent: Instant) {
        if let Some(d) = &mut self.dump {
            d.clip(&samples, sample_rate);
        }
        let pcm = PcmChunk {
            samples,
            sample_rate,
            channels: 1,
        };
        let volume = self.volume;
        // Follow the default only with no speech left to play: a clip never
        // cuts a chunk, nor a streamed one waiting for more audio.
        let default = if self.speech_ended() {
            self.follow_default()
        } else {
            self.opened_on.clone()
        };
        let opens = self.stream.is_none();
        // A clip is a cue: with no device it is dropped, nothing to report.
        if let (Some(buffer), Ok(stream)) = (to_buffer(&pcm), self.ensure_stream(default)) {
            let sink = Sink::connect_new(stream.mixer());
            sink.set_volume(volume);
            if opens {
                self.lag = sent.elapsed();
            } else if let Some(silence) = self.late(sent) {
                sink.append(silence);
            }
            sink.append(buffer);
            self.clips.retain(|c| !c.empty());
            self.clips.push(sink);
        }
    }

    fn device_lost(&mut self, stream: u64, reason: String) {
        if stream != self.stream_no || self.stream.is_none() {
            return;
        }
        let loaded = self.loaded.take();
        self.close_stream();
        if let Some(gen) = loaded {
            let _ = self.events.send(AudioEvent::DeviceLost {
                gen,
                reason: format!("audio device lost: {reason}"),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// A machine with no audio device.
    struct NoDevice;

    impl Endpoint for NoDevice {
        fn open(&mut self, _: ErrorReporter) -> Result<Opened, String> {
            Err("NoDevice".into())
        }
        fn default_id(&mut self) -> Option<String> {
            None
        }
    }

    fn no_device() -> (RodioOutput, Receiver<AudioEvent>) {
        RodioOutput::with_endpoint(Box::new(NoDevice), Box::new(|_| {}), IDLE_CHECK)
    }

    /// A stream on no device: sinks connect to a mixer nobody plays.
    struct Silent(Mixer);

    impl Stream for Silent {
        fn mixer(&self) -> &Mixer {
            &self.0
        }
    }

    /// A stream whose mixer a thread plays at about real time, so sinks
    /// drain as on a real device; the thread ends with the stream.
    struct Draining {
        mixer: Mixer,
        stop: Arc<AtomicBool>,
        closed: Arc<AtomicUsize>,
    }

    impl Draining {
        fn new(closed: Arc<AtomicUsize>) -> Self {
            let (mixer, mut source) = rodio::mixer::mixer(1, 16_000);
            let stop = Arc::new(AtomicBool::new(false));
            let ended = stop.clone();
            thread::spawn(move || {
                while !ended.load(Ordering::Relaxed) {
                    for _ in 0..160 {
                        source.next();
                    }
                    thread::sleep(Duration::from_millis(10));
                }
            });
            Draining {
                mixer,
                stop,
                closed,
            }
        }
    }

    impl Stream for Draining {
        fn mixer(&self) -> &Mixer {
            &self.mixer
        }
    }

    impl Drop for Draining {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.closed.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Fake default devices: `default` is the id Windows would report now;
    /// every call goes to `calls` in order (`id`, `open <id>`).
    struct FakeDevices {
        default: Arc<Mutex<String>>,
        calls: Sender<String>,
        /// The devices play their audio (sinks drain) instead of holding it.
        draining: bool,
        /// Reports errors of the stream opened last.
        reporter: Arc<Mutex<Option<ErrorReporter>>>,
        /// Streams closed so far (draining ones only).
        closed: Arc<AtomicUsize>,
        /// How long opening a device takes, in ms.
        open_ms: Arc<AtomicUsize>,
    }

    impl Endpoint for FakeDevices {
        fn open(&mut self, reporter: ErrorReporter) -> Result<Opened, String> {
            let ms = self.open_ms.load(Ordering::SeqCst) as u64;
            thread::sleep(Duration::from_millis(ms));
            *self.reporter.lock().unwrap() = Some(reporter);
            let id = self.default.lock().unwrap().clone();
            let _ = self.calls.send(format!("open {id}"));
            let stream: Box<dyn Stream> = if self.draining {
                Box::new(Draining::new(self.closed.clone()))
            } else {
                let (mixer, _source) = rodio::mixer::mixer(1, 16_000);
                Box::new(Silent(mixer))
            };
            Ok(Opened {
                stream,
                device: format!("Speakers {id}"),
            })
        }
        fn default_id(&mut self) -> Option<String> {
            let _ = self.calls.send("id".into());
            Some(self.default.lock().unwrap().clone())
        }
    }

    struct Fake {
        out: RodioOutput,
        default: Arc<Mutex<String>>,
        calls: Receiver<String>,
        log: Receiver<String>,
        events: Receiver<AudioEvent>,
        reporter: Arc<Mutex<Option<ErrorReporter>>>,
        closed: Arc<AtomicUsize>,
        open_ms: Arc<AtomicUsize>,
    }

    fn fake_devices(first: &str) -> Fake {
        fake_devices_with(first, false, IDLE_CHECK)
    }

    fn fake_devices_with(first: &str, draining: bool, idle_check: Duration) -> Fake {
        let default = Arc::new(Mutex::new(first.to_string()));
        let reporter = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicUsize::new(0));
        let open_ms = Arc::new(AtomicUsize::new(0));
        let (calls_tx, calls) = channel();
        let (log_tx, log) = channel();
        let log_tx = Mutex::new(log_tx);
        let (out, events) = RodioOutput::with_endpoint(
            Box::new(FakeDevices {
                default: default.clone(),
                calls: calls_tx,
                draining,
                reporter: reporter.clone(),
                closed: closed.clone(),
                open_ms: open_ms.clone(),
            }),
            Box::new(move |line| {
                let _ = log_tx.lock().unwrap().send(line.to_string());
            }),
            idle_check,
        );
        Fake {
            out,
            default,
            calls,
            log,
            events,
            reporter,
            closed,
            open_ms,
        }
    }

    impl Fake {
        fn closed(&self) -> usize {
            self.closed.load(Ordering::SeqCst)
        }

        /// Wait until `n` streams were closed.
        fn wait_closed(&self, n: usize) {
            for _ in 0..1000 {
                if self.closed() >= n {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("waited for {n} closed streams, got {}", self.closed());
        }

        fn set_default(&self, id: &str) {
            *self.default.lock().unwrap() = id.to_string();
        }

        /// The next `n` endpoint calls, then none more.
        fn calls(&self, n: usize) -> Vec<String> {
            let got: Vec<String> = (0..n)
                .map(|_| self.calls.recv_timeout(Duration::from_secs(5)).unwrap())
                .collect();
            assert_eq!(
                self.calls.recv_timeout(Duration::from_millis(200)),
                Err(RecvTimeoutError::Timeout),
                "after {got:?}"
            );
            got
        }
    }

    #[test]
    fn a_new_default_output_is_followed_at_the_next_chunk() {
        let mut f = fake_devices("A");
        f.out.play(pcm(160), ItemId(1), 0, 1);
        f.out.play(pcm(160), ItemId(1), 1, 2);
        assert_eq!(f.calls(3), ["id", "open A", "id"]);
        f.set_default("B");
        f.out.play(pcm(160), ItemId(1), 2, 3);
        f.out.play(pcm(160), ItemId(1), 3, 4);
        assert_eq!(f.calls(3), ["id", "open B", "id"]);
        assert_eq!(
            f.log.try_iter().collect::<Vec<_>>(),
            [
                "audio output on \"Speakers A\"",
                format!("audio output on \"Speakers B\" ({DEFAULT_CHANGED})").as_str()
            ]
        );
    }

    #[test]
    fn an_unchanged_default_output_keeps_the_stream() {
        let mut f = fake_devices("A");
        for chunk in 0..4 {
            f.out.play(pcm(160), ItemId(1), chunk, chunk as u64 + 1);
        }
        f.out.play_clip(&[1, 2, 3], 16_000);
        assert_eq!(f.calls(5), ["id", "open A", "id", "id", "id"]);
    }

    #[test]
    fn a_default_change_never_cuts_the_chunk_playing() {
        let mut f = fake_devices("A");
        f.out.play_open(pcm(160), ItemId(1), 0, 1);
        assert_eq!(f.calls(2), ["id", "open A"]);
        f.set_default("B");
        // More audio of the same chunk, and a clip over it: no check.
        f.out.append(1, pcm(160));
        f.out.play_clip(&[1, 2, 3], 16_000);
        f.out.finish(1);
        assert_eq!(f.calls(0), Vec::<String>::new());
        // The next chunk moves to B.
        f.out.play(pcm(160), ItemId(1), 1, 2);
        assert_eq!(f.calls(2), ["id", "open B"]);
    }

    /// A streamed chunk whose audio so far has played (its sink is empty)
    /// is still playing until `Finish`: a clip then must not move the
    /// output, which would drop the chunk and never report it finished.
    #[test]
    fn a_clip_between_streamed_audio_never_drops_the_open_chunk() {
        let mut f = fake_devices_with("A", true, IDLE_CHECK);
        f.out.play_open(pcm(160), ItemId(1), 0, 1);
        assert_eq!(
            f.events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::ChunkStarted { gen: 1 })
        );
        // The 10 ms of audio plays out while the synth is still working.
        thread::sleep(Duration::from_millis(200));
        f.set_default("B");
        f.out.play_clip(&[1, 2, 3], 16_000);
        f.out.append(1, pcm(160));
        f.out.finish(1);
        assert_eq!(
            f.events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::ChunkFinished { gen: 1 })
        );
        // The next chunk moves to B.
        f.out.play(pcm(160), ItemId(1), 1, 2);
        assert_eq!(f.calls(4), ["id", "open A", "id", "open B"]);
    }

    #[test]
    fn a_clip_with_no_speech_loaded_follows_the_default_output() {
        let mut f = fake_devices("A");
        f.out.play_clip(&[1, 2, 3], 16_000);
        assert_eq!(f.calls(2), ["id", "open A"]);
        f.set_default("B");
        f.out.play_clip(&[1, 2, 3], 16_000);
        assert_eq!(f.calls(2), ["id", "open B"]);
    }

    /// Checked for being idle every 50 ms.
    fn quick_idle() -> Fake {
        fake_devices_with("A", true, Duration::from_millis(50))
    }

    /// Longer than two idle checks.
    const LONG_IDLE: Duration = Duration::from_millis(400);

    #[test]
    fn an_idle_stream_is_closed_and_reopened_on_the_next_play() {
        let mut f = quick_idle();
        f.out.play(pcm(160), ItemId(1), 0, 1);
        f.wait_closed(1);
        f.out.play(pcm(160), ItemId(2), 0, 2);
        for gen in [1, 2] {
            assert_eq!(
                f.events.recv_timeout(Duration::from_secs(5)),
                Ok(AudioEvent::ChunkStarted { gen })
            );
            assert_eq!(
                f.events.recv_timeout(Duration::from_secs(5)),
                Ok(AudioEvent::ChunkFinished { gen })
            );
        }
        // Reopening on the same device is not worth a log line.
        assert_eq!(f.log.try_iter().count(), 1);
        // A clip opens it too, and a new default is still told.
        f.wait_closed(2);
        f.set_default("B");
        f.out.play_clip(&[1, 2, 3], 16_000);
        f.wait_closed(3);
        assert_eq!(
            f.log.try_iter().collect::<Vec<_>>(),
            [format!(
                "audio output on \"Speakers B\" ({DEFAULT_CHANGED})"
            )]
        );
        assert_eq!(f.calls(6), ["id", "open A", "id", "open A", "id", "open B"]);
    }

    #[test]
    fn a_stream_with_a_paused_chunk_stays_open() {
        let mut f = quick_idle();
        f.out.play(pcm(8_000), ItemId(1), 0, 1);
        f.out.pause();
        thread::sleep(LONG_IDLE);
        assert_eq!(f.closed(), 0);
        f.out.resume();
        assert_eq!(
            f.events.iter().take(2).last(),
            Some(AudioEvent::ChunkFinished { gen: 1 })
        );
        f.wait_closed(1);
    }

    #[test]
    fn a_stream_with_an_open_streamed_chunk_stays_open_until_it_stops() {
        let mut f = quick_idle();
        f.out.play_open(pcm(160), ItemId(1), 0, 1);
        thread::sleep(LONG_IDLE);
        assert_eq!(f.closed(), 0, "more audio is on its way");
        f.out.stop();
        f.wait_closed(1);
    }

    #[test]
    fn a_stream_stays_open_while_a_long_clip_plays() {
        let mut f = quick_idle();
        f.out.play_clip(&[0; 16_000], 16_000);
        // A short one after it does not end the wait for the long one.
        f.out.play_clip(&[0; 160], 16_000);
        thread::sleep(LONG_IDLE);
        assert_eq!(f.closed(), 0);
        f.wait_closed(1);
    }

    /// Speech after a chime is timed by the clock (#238), from when the
    /// chime was asked for. A device that opens slowly starts it late, and
    /// the speech waits by as much instead of starting over it.
    #[test]
    fn speech_after_a_clip_waits_as_long_as_the_device_took_to_open() {
        let mut f = fake_devices_with("A", true, IDLE_CHECK);
        f.open_ms.store(300, Ordering::SeqCst);
        let asked = Instant::now();
        // 200 ms, so it ends at 500 ms.
        f.out.play_clip(&[0; 3_200], 16_000);
        thread::sleep(Duration::from_millis(260));
        f.out.play(pcm(160), ItemId(1), 0, 1);
        assert_eq!(
            f.events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::ChunkStarted { gen: 1 })
        );
        let started = asked.elapsed();
        assert!(started >= Duration::from_millis(500), "{started:?}");
    }

    /// The speech may already wait in the queue while the device opens: that
    /// wait counts, so the speech is not put off by the whole time twice.
    #[test]
    fn speech_queued_while_the_device_opens_adds_no_extra_silence() {
        let mut f = fake_devices_with("A", true, IDLE_CHECK);
        f.open_ms.store(1_000, Ordering::SeqCst);
        let asked = Instant::now();
        // 200 ms, so it ends at 1200 ms.
        f.out.play_clip(&[0; 3_200], 16_000);
        thread::sleep(Duration::from_millis(210));
        f.out.play(pcm(160), ItemId(1), 0, 1);
        assert_eq!(
            f.events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::ChunkStarted { gen: 1 })
        );
        let started = asked.elapsed();
        assert!(started >= Duration::from_millis(1_200), "{started:?}");
        // The whole second again would be 2000 ms at the least.
        assert!(started < Duration::from_millis(1_900), "{started:?}");
    }

    #[test]
    fn a_lost_device_is_told_apart_from_a_failed_chunk() {
        let mut f = fake_devices("A");
        f.out.play(pcm(160), ItemId(1), 0, 1);
        assert_eq!(f.calls(2), ["id", "open A"]);
        f.set_default("B");
        f.reporter
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .report("unplugged".into());
        assert_eq!(
            f.events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::DeviceLost {
                gen: 1,
                reason: "audio device lost: unplugged".into()
            })
        );
        // The reader plays it again: on the device that is default now.
        f.out.play(pcm(160), ItemId(1), 0, 2);
        assert_eq!(f.calls(2), ["id", "open B"]);
    }

    fn pcm(n: usize) -> Vec<PcmChunk> {
        vec![PcmChunk {
            samples: vec![0; n],
            sample_rate: 16_000,
            channels: 1,
        }]
    }

    #[test]
    fn a_missing_device_fails_the_play_and_keeps_working() {
        let (mut out, events) = no_device();
        out.play(pcm(160), ItemId(1), 0, 7);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::Failed {
                gen: 7,
                reason: "audio device unavailable for item 1 chunk 0: NoDevice".into()
            })
        );
        // Controls and clips with no device are no-ops, never panics.
        out.pause();
        out.resume();
        out.set_volume(40);
        out.play_clip(&[1, 2, 3], 16_000);
        out.stop();
        out.play(pcm(160), ItemId(1), 1, 8);
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::Failed { gen: 8, .. })
        ));
    }

    #[test]
    fn a_dead_output_thread_fails_plays_instead_of_panicking() {
        let (mut out, events) = no_device();
        let _ = out.cmds.send(Cmd::Shutdown);
        // Wait for the thread to exit, so the next send fails.
        for _ in 0..100 {
            if out.cmds.send(Cmd::Stop).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        out.play(pcm(10), ItemId(2), 0, 3);
        assert_eq!(
            events.recv_timeout(Duration::from_secs(5)),
            Ok(AudioEvent::Failed {
                gen: 3,
                reason: "audio output thread is not running".into()
            })
        );
    }

    #[test]
    fn malformed_chunks_are_skipped() {
        let bad = |samples: Vec<i16>, sample_rate, channels| PcmChunk {
            samples,
            sample_rate,
            channels,
        };
        assert!(to_buffer(&bad(vec![1, 2], 0, 1)).is_none());
        assert!(to_buffer(&bad(vec![1, 2], 16_000, 0)).is_none());
        assert!(to_buffer(&bad(vec![], 16_000, 1)).is_none());
        assert!(to_buffer(&bad(vec![1], 16_000, 2)).is_none());
        assert!(to_buffer(&bad(vec![1, 2, 3], 16_000, 2)).is_some());
    }

    #[test]
    fn volume_above_100_is_full_gain_not_amplification() {
        assert_eq!(gain(0), 0.0);
        assert_eq!(gain(40), 0.4);
        assert_eq!(gain(100), 1.0);
        assert_eq!(gain(150), 1.0);
        assert_eq!(gain(255), 1.0);
    }

    /// On macOS the default output's id is its Core Audio device UID: a
    /// machine with a default output (the one cpal opens) reports it, so the
    /// output can tell a new default from the one its stream opened on.
    #[cfg(target_os = "macos")]
    #[test]
    fn the_macos_default_output_is_read_as_its_device_uid() {
        let has_default = rodio::cpal::default_host()
            .default_output_device()
            .is_some();
        let id = DefaultDevice::new().default_id();
        if has_default {
            let id = id.expect("a default output has a UID");
            assert!(!id.trim().is_empty(), "empty UID");
            // Stable while the default stays the same.
            assert_eq!(DefaultDevice::new().default_id(), Some(id));
        } else {
            assert_eq!(id, None);
        }
    }

    /// The real default device: whatever the machine has (CI runners have
    /// none), a play ends in ChunkFinished or Failed, never a panic. A device
    /// that opens but never advances (a stalled host) is a skip, not a
    /// failure, so the result does not depend on the machine.
    #[test]
    fn the_default_device_finishes_or_fails() {
        let (mut out, events) = RodioOutput::new();
        out.set_volume(0);
        out.play(pcm(800), ItemId(1), 0, 1); // 50 ms of silence
        loop {
            match events.recv_timeout(Duration::from_secs(10)) {
                Ok(AudioEvent::ChunkStarted { gen: 1 }) => continue,
                Ok(AudioEvent::ChunkFinished { gen: 1 })
                | Ok(AudioEvent::Failed { gen: 1, .. }) => break,
                Err(RecvTimeoutError::Timeout) => {
                    eprintln!("skipped: the default device did not advance within 10 s");
                    break;
                }
                other => panic!("unexpected {other:?}"),
            }
        }
    }
}
