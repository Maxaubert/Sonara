//! The Kokoro engine with a fake acoustic model (no ONNX Runtime, no real
//! model): fallback while not ready, sentence batches, rate, voices,
//! cancel, and an install without ONNX Runtime.
#![cfg(feature = "kokoro")]
mod common;

use common::{sha256, voices_npz, Fault, FileServer, TempDir};
use sonara_engine::fake::{self, FakeEngine};
use sonara_engine::kokoro::download::{Backoff, ModelFile, MODEL_FILE, VOICES_FILE};
use sonara_engine::kokoro::model::Acoustic;
use sonara_engine::kokoro::voices::{ENGLISH_VOICES, STYLE_DIM, STYLE_ROWS};
use sonara_engine::kokoro::{self, Config, Kokoro, Loader};
use sonara_engine::{Engine, Error, Readiness, Result};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// What the fake model was asked: token count, style value, speed.
type Calls = Arc<Mutex<Vec<(usize, f32, f32)>>>;

struct FakeModel {
    calls: Calls,
}

impl Acoustic for FakeModel {
    fn infer(&mut self, tokens: &[i64], style: &[f32], speed: f32) -> Result<Vec<f32>> {
        assert_eq!(style.len(), STYLE_DIM);
        self.calls
            .lock()
            .unwrap()
            .push((tokens.len(), style[0], speed));
        // 10 ms of tone per token: loud enough to survive the trim.
        Ok((0..tokens.len() * 240)
            .map(|i| if i % 20 < 10 { 0.3 } else { -0.3 })
            .collect())
    }
}

fn loader(calls: &Calls) -> Loader {
    let calls = calls.clone();
    Arc::new(move |path| {
        assert!(path.ends_with(MODEL_FILE));
        Ok(Box::new(FakeModel {
            calls: calls.clone(),
        }) as Box<dyn Acoustic>)
    })
}

struct Fixture {
    dir: TempDir,
    model: Vec<u8>,
    voices: Vec<u8>,
    calls: Calls,
}

impl Fixture {
    fn new() -> Fixture {
        Fixture {
            dir: TempDir::new("kokoro"),
            model: b"not really an onnx model".to_vec(),
            voices: voices_npz(ENGLISH_VOICES, STYLE_ROWS, STYLE_DIM),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn model_dir(&self) -> PathBuf {
        self.dir.path().join("models/kokoro/v1.0")
    }

    fn files(&self, base: &str) -> Vec<ModelFile> {
        [(MODEL_FILE, &self.model), (VOICES_FILE, &self.voices)]
            .into_iter()
            .map(|(name, data)| ModelFile {
                name: name.into(),
                url: format!("{base}/{name}"),
                sha256: sha256(data),
                size: data.len() as u64,
            })
            .collect()
    }

    fn seed(&self) {
        std::fs::create_dir_all(self.model_dir()).unwrap();
        std::fs::write(self.model_dir().join(MODEL_FILE), &self.model).unwrap();
        std::fs::write(self.model_dir().join(VOICES_FILE), &self.voices).unwrap();
    }

    fn server(&self) -> FileServer {
        FileServer::start(&[
            (MODEL_FILE, self.model.clone()),
            (VOICES_FILE, self.voices.clone()),
        ])
    }

    fn config(&self, base: &str) -> Config {
        let mut c = Config::new(self.model_dir(), self.dir.path().join("no-onnxruntime.dll"));
        c.files = self.files(base);
        c.backoff = Backoff {
            first: Duration::from_millis(300),
            max: Duration::from_secs(5),
        };
        c.fallback = Some(Arc::new(FakeEngine::new()));
        c.loader = Some(loader(&self.calls));
        c
    }
}

fn chunks(e: &Kokoro, text: &str, voice: &str, rate: u32) -> Vec<sonara_engine::PcmChunk> {
    e.synthesize(text, voice, rate)
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap()
}

#[test]
fn a_present_model_speaks_one_batch_per_sentence() {
    let fx = Fixture::new();
    fx.seed();
    let e = Kokoro::new(fx.config("http://127.0.0.1:9/unused"));
    assert_eq!(e.id(), kokoro::ID);
    e.warm().unwrap();
    assert!(e.is_ready());
    assert_eq!(e.status().readiness, Readiness::Ready);
    let out = chunks(&e, "Hello there. How are you? Fine!", "", 200);
    assert_eq!(out.len(), 3);
    for c in &out {
        assert_eq!((c.sample_rate, c.channels), (kokoro::SAMPLE_RATE, 1));
        assert!(!c.samples.is_empty());
    }
    let calls = fx.calls.lock().unwrap().clone();
    // "How are you?" is a short question: the model is first called with a
    // lead-in sentence before it. The fake audio has no pause to crop at, so
    // the question is then spoken on its own.
    assert_eq!(calls.len(), 4);
    assert!(calls[1].0 > calls[2].0, "{calls:?}");
    // The default voice is the documented one (config.rs SCHEMA); speed 1.0.
    let sarah = ENGLISH_VOICES
        .iter()
        .position(|v| *v == "af_sarah")
        .unwrap() as f32;
    assert!(calls
        .iter()
        .all(|(n, style, speed)| *n > 0 && *style == sarah && *speed == 1.0));
}

#[test]
fn rate_and_voice_reach_the_model() {
    let fx = Fixture::new();
    fx.seed();
    let e = Kokoro::new(fx.config("http://127.0.0.1:9/unused"));
    e.warm().unwrap();
    chunks(&e, "Quick.", "af_sarah", 250);
    chunks(&e, "Slow.", "bm_george", 100);
    let calls = fx.calls.lock().unwrap().clone();
    let sarah = ENGLISH_VOICES
        .iter()
        .position(|v| *v == "af_sarah")
        .unwrap() as f32;
    let george = ENGLISH_VOICES
        .iter()
        .position(|v| *v == "bm_george")
        .unwrap() as f32;
    assert_eq!((calls[0].1, calls[0].2), (sarah, 1.25));
    assert_eq!((calls[1].1, calls[1].2), (george, 0.5));
    assert!(matches!(
        e.synthesize("x", "zf_xiaobei", 200),
        Err(Error::UnknownVoice(_))
    ));
}

#[test]
fn model_download_falls_back_to_the_fallback_engine_until_ready() {
    let fx = Fixture::new();
    let server = fx.server();
    let e = Kokoro::new(fx.config(&server.base));
    assert!(e.voices().iter().all(|v| !v.installed));
    // Not on disk: warm starts the download and returns at once.
    e.warm().unwrap();
    let out = chunks(&e, "Hello.", "af_heart", 200);
    assert!(out
        .iter()
        .all(|c| c.sample_rate == fake::SAMPLE_RATE || c.sample_rate == kokoro::SAMPLE_RATE));
    assert!(e.wait_ready(Duration::from_secs(20)), "{:?}", e.status());
    assert!(e.voices().iter().all(|v| v.installed));
    let out = chunks(&e, "Hello.", "af_heart", 200);
    assert!(out.iter().all(|c| c.sample_rate == kokoro::SAMPLE_RATE));
    assert_eq!(server.requests(), 2);
}

#[test]
fn model_download_offline_speaks_with_the_fallback_and_retries_later() {
    let fx = Fixture::new();
    let server = fx.server();
    server.fault(MODEL_FILE, Fault::Status(503));
    let e = Kokoro::new(fx.config(&server.base));
    e.warm().unwrap();
    // Wait for the failed attempt to settle.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while e.status().readiness != Readiness::Waiting {
        assert!(std::time::Instant::now() < deadline, "{:?}", e.status());
        std::thread::sleep(Duration::from_millis(10));
    }
    let s = e.status();
    assert_eq!(s.fallback, Some(fake::ID));
    assert!(s.message.unwrap().contains("503"));
    // Every sentence meanwhile is the fallback's, and none starts a fetch.
    for _ in 0..20 {
        let out = chunks(&e, "Still here.", "", 200);
        assert!(out.iter().all(|c| c.sample_rate == fake::SAMPLE_RATE));
    }
    assert_eq!(server.requests(), 1);
    // After the backoff the next sentence starts a new attempt, which works.
    std::thread::sleep(Duration::from_millis(350));
    chunks(&e, "Again.", "", 200);
    assert!(e.wait_ready(Duration::from_secs(20)), "{:?}", e.status());
}

#[test]
fn without_onnx_runtime_kokoro_is_unavailable_and_the_fallback_speaks() {
    let fx = Fixture::new();
    fx.seed();
    let mut config = fx.config("http://127.0.0.1:9/unused");
    config.loader = None; // the real loader, with no onnxruntime.dll
    let e = Kokoro::new(config);
    e.warm().unwrap();
    assert!(!e.wait_ready(Duration::from_secs(5)));
    let s = e.status();
    assert_eq!(s.readiness, Readiness::Unavailable);
    assert!(
        s.message.unwrap().contains("ONNX Runtime"),
        "{:?}",
        e.status()
    );
    let out = chunks(&e, "Hello.", "", 200);
    assert!(out.iter().all(|c| c.sample_rate == fake::SAMPLE_RATE));
}

#[test]
fn without_a_fallback_a_not_ready_engine_errors() {
    let fx = Fixture::new();
    let mut config = fx.config("http://127.0.0.1:9/unused");
    config.fallback = None;
    config.download = false;
    let e = Kokoro::new(config);
    assert!(e.warm().is_err());
    assert_eq!(e.status().readiness, Readiness::Unavailable);
    let err = e.synthesize("Hello.", "", 200).err().unwrap();
    assert!(err.to_string().contains("downloads are off"), "{err}");
}

#[test]
fn cancel_ends_a_stream_in_flight() {
    let fx = Fixture::new();
    fx.seed();
    let e = Kokoro::new(fx.config("http://127.0.0.1:9/unused"));
    e.warm().unwrap();
    let mut s = e.synthesize("One. Two. Three.", "", 200).unwrap();
    assert!(s.next().unwrap().is_ok());
    e.cancel();
    assert_eq!(s.next().unwrap(), Err(Error::Cancelled));
    assert!(s.next().is_none());
    // A new synthesis after the cancel works.
    assert_eq!(chunks(&e, "Four.", "", 200).len(), 1);
}

#[test]
fn voices_list_the_english_catalogue() {
    let fx = Fixture::new();
    let e = Kokoro::new(fx.config("http://127.0.0.1:9/unused"));
    let v = e.voices();
    assert_eq!(v.len(), 28);
    assert_eq!(v[0].id, "af_heart");
    assert_eq!(v[0].name, "Heart (Kokoro)");
    assert!(v
        .iter()
        .any(|v| v.id == "bm_george" && v.language == "en-GB"));
    assert!(v
        .iter()
        .all(|v| v.engine == kokoro::ID
            && v.license_class == sonara_engine::LicenseClass::Permissive));
}

/// A fallback that cannot speak here: OneCore on a PC that lists no voices
/// for new programs (D7). Its warm fails and every synthesis fails.
#[derive(Default)]
struct MuteEngine {
    syntheses: std::sync::atomic::AtomicUsize,
}

impl Engine for MuteEngine {
    fn id(&self) -> sonara_engine::EngineId {
        sonara_engine::EngineId("mute")
    }
    fn license_class(&self) -> sonara_engine::LicenseClass {
        sonara_engine::LicenseClass::Permissive
    }
    fn voices(&self) -> Vec<sonara_engine::Voice> {
        Vec::new()
    }
    fn warm(&self) -> Result<()> {
        Err(Error::Engine("no voices installed".into()))
    }
    fn synthesize(&self, _: &str, _: &str, _: u32) -> Result<sonara_engine::PcmStream> {
        self.syntheses
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Err(Error::Engine("no voices installed".into()))
    }
    fn cancel(&self) {}
}

fn with_mute_fallback(fx: &Fixture, base: &str) -> (Kokoro, Arc<MuteEngine>) {
    let mute = Arc::new(MuteEngine::default());
    let mut config = fx.config(base);
    config.fallback = Some(mute.clone());
    (Kokoro::new(config), mute)
}

#[test]
fn a_fallback_that_cannot_speak_waits_for_kokoro_instead_of_dropping_speech() {
    let fx = Fixture::new();
    let server = fx.server();
    server.fault(MODEL_FILE, Fault::Delay(Duration::from_millis(600)));
    let (e, mute) = with_mute_fallback(&fx, &server.base);
    e.warm().unwrap();
    assert!(e.is_preparing(), "{:?}", e.status());
    // Nothing speaks meanwhile, so the status names no fallback.
    assert_eq!(e.status().fallback, None, "{:?}", e.status());
    // The first item, asked for mid-download, is Kokoro's once it is ready.
    let out = chunks(&e, "Hello there.", "", 200);
    assert!(!out.is_empty());
    assert!(out.iter().all(|c| c.sample_rate == kokoro::SAMPLE_RATE));
    assert_eq!(
        mute.syntheses.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the mute fallback was asked to speak"
    );
    assert!(e.is_ready() && !e.is_preparing());
}

#[test]
fn cancel_ends_a_wait_for_kokoro() {
    let fx = Fixture::new();
    let server = fx.server();
    server.fault(MODEL_FILE, Fault::Delay(Duration::from_secs(10)));
    let (e, _mute) = with_mute_fallback(&fx, &server.base);
    e.warm().unwrap();
    let canceller = e.clone();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        canceller.cancel();
    });
    let started = std::time::Instant::now();
    let r = e.synthesize("Hello.", "", 200);
    assert!(matches!(r, Err(Error::Cancelled)), "{:?}", r.err());
    assert!(started.elapsed() < Duration::from_secs(5));
    t.join().unwrap();
}

#[test]
fn a_fallback_that_cannot_speak_and_no_onnx_runtime_fail_at_once() {
    let fx = Fixture::new();
    fx.seed();
    let (e, _mute) = {
        let mute = Arc::new(MuteEngine::default());
        let mut config = fx.config("http://127.0.0.1:9/unused");
        config.fallback = Some(mute.clone());
        config.loader = None; // no onnxruntime.dll
        (Kokoro::new(config), mute)
    };
    assert!(e.warm().is_err());
    let started = std::time::Instant::now();
    let err = e.synthesize("Hello.", "", 200).err().unwrap();
    assert!(err.to_string().contains("ONNX Runtime"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn without_onnx_runtime_the_model_is_not_downloaded() {
    let fx = Fixture::new();
    let server = fx.server();
    let mut config = fx.config(&server.base);
    config.loader = None; // no onnxruntime.dll
    let e = Kokoro::new(config);
    e.warm().unwrap();
    let out = chunks(&e, "Hello.", "", 200);
    assert!(out.iter().all(|c| c.sample_rate == fake::SAMPLE_RATE));
    assert!(!e.wait_ready(Duration::from_secs(5)));
    let s = e.status();
    assert_eq!(s.readiness, Readiness::Unavailable);
    assert!(s.message.unwrap().contains("ONNX Runtime"));
    assert_eq!(server.requests(), 0);
}

/// A fallback whose first warm-ups fail with `error`, then works. It lists
/// no voices until then, as `say` when its listing times out.
struct ShakyEngine {
    works: AtomicBool,
    failures: AtomicUsize,
    error: Error,
    speaks: FakeEngine,
}

impl Engine for ShakyEngine {
    fn id(&self) -> sonara_engine::EngineId {
        self.speaks.id()
    }
    fn license_class(&self) -> sonara_engine::LicenseClass {
        self.speaks.license_class()
    }
    fn voices(&self) -> Vec<sonara_engine::Voice> {
        if self.works.load(SeqCst) {
            self.speaks.voices()
        } else {
            Vec::new()
        }
    }
    fn warm(&self) -> Result<()> {
        let left = self.failures.load(SeqCst);
        if left == 0 {
            self.works.store(true, SeqCst);
            return Ok(());
        }
        self.failures.store(left - 1, SeqCst);
        Err(self.error.clone())
    }
    fn synthesize(&self, t: &str, v: &str, r: u32) -> Result<sonara_engine::PcmStream> {
        self.speaks.synthesize(t, v, r)
    }
    fn cancel(&self) {}
}

#[test]
fn a_fallback_whose_first_probe_failed_is_probed_again() {
    for error in [
        Error::Cancelled,
        Error::Engine("the voice timed out".into()),
    ] {
        let fx = Fixture::new();
        let server = fx.server();
        server.fault(MODEL_FILE, Fault::Delay(Duration::from_secs(10)));
        let mut config = fx.config(&server.base);
        config.fallback = Some(Arc::new(ShakyEngine {
            works: AtomicBool::new(false),
            failures: AtomicUsize::new(1),
            error,
            speaks: FakeEngine::new(),
        }));
        let e = Kokoro::new(config);
        e.warm().unwrap();
        // Kokoro still downloads: the next sentence is the fallback's.
        let started = Instant::now();
        let out = chunks(&e, "Hello.", "", 200);
        assert!(out.iter().all(|c| c.sample_rate == fake::SAMPLE_RATE));
        assert!(started.elapsed() < Duration::from_secs(5));
        assert_eq!(e.status().fallback, Some(fake::ID));
    }
}

#[test]
fn text_kokoro_cannot_read_fails_instead_of_passing_in_silence() {
    let fx = Fixture::new();
    fx.seed();
    let e = Kokoro::new(fx.config("http://127.0.0.1:9/unused"));
    e.warm().unwrap();
    for text in ["Привет, мир.", "Καλημέρα!", "你好。", "こんにちは"] {
        let err = e.synthesize(text, "", 200).err();
        assert!(
            err.as_ref()
                .is_some_and(|e| e.to_string().contains("English")),
            "{text}: {err:?}"
        );
    }
    // One word it can read is enough, and marks alone are no failure.
    assert!(!chunks(&e, "Привет world.", "", 200).is_empty());
    for text in ["...", "\u{1f600}", ""] {
        assert!(e.synthesize(text, "", 200).is_ok(), "{text}");
    }
}

/// A model whose inference runs until it is stopped (or 10 s passed).
struct SlowModel {
    running: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    runs: Arc<AtomicUsize>,
}

impl Acoustic for SlowModel {
    fn arm(&mut self) -> Option<sonara_engine::kokoro::model::Stop> {
        self.stop = Arc::new(AtomicBool::new(false));
        let stop = self.stop.clone();
        Some(Arc::new(move || stop.store(true, SeqCst)))
    }
    fn infer(&mut self, _: &[i64], _: &[f32], _: f32) -> Result<Vec<f32>> {
        self.runs.fetch_add(1, SeqCst);
        self.running.store(true, SeqCst);
        let end = Instant::now() + Duration::from_secs(10);
        while !self.stop.load(SeqCst) && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.running.store(false, SeqCst);
        Err(Error::Engine("terminated".into()))
    }
}

#[test]
fn cancel_ends_an_inference_that_is_running() {
    let fx = Fixture::new();
    fx.seed();
    let running = Arc::new(AtomicBool::new(false));
    let runs = Arc::new(AtomicUsize::new(0));
    let mut config = fx.config("http://127.0.0.1:9/unused");
    config.loader = Some({
        let (running, runs) = (running.clone(), runs.clone());
        Arc::new(move |_| {
            Ok(Box::new(SlowModel {
                running: running.clone(),
                stop: Arc::new(AtomicBool::new(false)),
                runs: runs.clone(),
            }) as Box<dyn Acoustic>)
        })
    });
    let e = Kokoro::new(config);
    e.warm().unwrap();
    let canceller = {
        let (e, running) = (e.clone(), running.clone());
        std::thread::spawn(move || {
            while !running.load(SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            e.cancel();
        })
    };
    let started = Instant::now();
    // A short question runs the model twice (lead-in, then alone): the
    // cancel ends the first run and keeps the second from starting.
    let mut s = e.synthesize("Should I?", "", 200).unwrap();
    assert_eq!(s.next().unwrap(), Err(Error::Cancelled));
    assert!(s.next().is_none());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(runs.load(SeqCst), 1);
    canceller.join().unwrap();
}

#[test]
fn an_idle_model_is_unloaded_and_loads_again_for_the_next_sentence() {
    let fx = Fixture::new();
    fx.seed();
    let loads = Arc::new(AtomicUsize::new(0));
    let mut config = fx.config("http://127.0.0.1:9/unused");
    config.idle_unload = Some(Duration::from_millis(300));
    config.loader = Some({
        let (loads, inner) = (loads.clone(), loader(&fx.calls));
        Arc::new(move |path| {
            loads.fetch_add(1, SeqCst);
            inner(path)
        })
    });
    let e = Kokoro::new(config);
    e.warm().unwrap();
    assert!(e.is_ready());
    // A stream that is still being read keeps its model.
    let mut held = e.synthesize("One. Two.", "", 200).unwrap();
    assert!(held.next().unwrap().is_ok());
    std::thread::sleep(Duration::from_millis(900));
    assert!(e.is_ready(), "unloaded under a running stream");
    assert!(held.next().unwrap().is_ok());
    drop(held);
    let end = Instant::now() + Duration::from_secs(10);
    while e.is_ready() {
        assert!(Instant::now() < end, "never unloaded");
        std::thread::sleep(Duration::from_millis(10));
    }
    // Nothing to report: the next sentence is Kokoro's own.
    assert_eq!(e.status(), sonara_engine::EngineStatus::ready());
    let out = chunks(&e, "Hello again.", "", 200);
    assert!(out.iter().all(|c| c.sample_rate == kokoro::SAMPLE_RATE));
    assert_eq!(loads.load(SeqCst), 2);
}

#[test]
fn prepare_keeps_a_loaded_model_from_idling_out() {
    // A turn starts long before its reply: the model must still be there.
    let fx = Fixture::new();
    fx.seed();
    let mut config = fx.config("http://127.0.0.1:9/unused");
    config.idle_unload = Some(Duration::from_secs(1));
    let e = Kokoro::new(config);
    e.warm().unwrap();
    let end = Instant::now() + Duration::from_millis(2500);
    while Instant::now() < end {
        assert!(e.is_ready(), "unloaded although it was asked for");
        e.prepare();
        std::thread::sleep(Duration::from_millis(50));
    }
}
