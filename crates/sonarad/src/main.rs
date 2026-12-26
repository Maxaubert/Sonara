//! `sonarad.exe`: see the crate docs (`lib.rs`) and `docs/protocol-v1.md`.
//!
//! Exit codes: 0 clean exit (idle, takeover, Ctrl+C), 1 startup failure,
//! 2 bad command line, 3 another instance already runs for this user and
//! home.
use sonara_audio::RodioOutput;
use sonara_engine::external::keys::{os_store, FileStore, KeyStore};
use sonara_engine::kokoro::{self, Kokoro};
use sonara_engine::{Engine, LicenseClass};
use sonara_reader::{Config, ReaderHandle, Registry};
use sonarad::args::{self, Command, KeysKind, OutputKind, SystemKind};
use sonarad::config::{self, Store};
use sonarad::engines::{self, Engines};
use sonarad::home::{self, Home};
use sonarad::instance::{self, AcquireError};
use sonarad::lifetime::{self, ExitReason, Lifetime};
use sonarad::migrate;
use sonarad::protocol::{self, Server};
use sonarad::remote;
use sonarad::runtime_file::{self, RuntimeInfo};
use sonarad::system_ext::SystemHost;
use sonarad::{
    http, null_output::NullOutput, support_log, tcp, trace_log, wav_output::WavOutput, VERSION,
};
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime};
use tokio::net::TcpListener;

const EXIT_STARTUP: u8 = 1;
const EXIT_USAGE: u8 = 2;
const EXIT_ALREADY_RUNNING: u8 = 3;

fn main() -> ExitCode {
    let args = match args::parse(std::env::args().skip(1)) {
        Ok(Command::Run(a)) => a,
        Ok(Command::Help) => {
            println!("{}", args::USAGE);
            return ExitCode::SUCCESS;
        }
        Ok(Command::Version) => {
            println!(
                "sonarad {VERSION} (protocol {}.{})",
                protocol::PROTOCOL_MAJOR,
                protocol::PROTOCOL_MINOR
            );
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            eprintln!("sonarad: {e}\n{}", args::USAGE);
            return ExitCode::from(EXIT_USAGE);
        }
    };
    match on_worker(move || start(args)) {
        Ok(()) => ExitCode::SUCCESS,
        Err((code, message)) => {
            eprintln!("sonarad: {message}");
            ExitCode::from(code)
        }
    }
}

/// Run the runtime. On macOS the main thread runs the Carbon event pump
/// (hotkeys and the power-off notification arrive only there) and the
/// runtime runs on a worker thread; elsewhere it runs here.
fn on_worker<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    #[cfg(target_os = "macos")]
    return sonara_system::mac::run_main(f);
    #[cfg(not(target_os = "macos"))]
    f()
}

/// ONNX Runtime's file name next to `sonarad` (`packaging/runtime_dlls.py`
/// stages it).
#[cfg(target_os = "macos")]
const ONNXRUNTIME: &str = "libonnxruntime.dylib";
#[cfg(not(target_os = "macos"))]
const ONNXRUNTIME: &str = "onnxruntime.dll";

/// `onnxruntime.dll` next to `sonarad.exe` (`libonnxruntime.dylib` on
/// macOS); `SONARA_ORT_DYLIB` overrides it (a development aid: `cargo run`
/// builds have no library next to them).
fn onnxruntime_dll() -> PathBuf {
    if let Some(p) = std::env::var_os("SONARA_ORT_DYLIB").filter(|p| !p.is_empty()) {
        return absolute(PathBuf::from(p));
    }
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|d| d.join(ONNXRUNTIME)))
        .unwrap_or_else(|| PathBuf::from(ONNXRUNTIME))
}

/// `p` from the folder `sonarad` was started from (`start` leaves it).
fn absolute(p: PathBuf) -> PathBuf {
    std::path::absolute(&p).unwrap_or(p)
}

/// The engines, the one to start with, and what external engine profiles
/// speak with when they cannot.
struct Built {
    registry: Arc<Registry>,
    /// The saved or named engine, else the default choice.
    chosen: String,
    /// Kokoro when ONNX Runtime is installed (or there is no OS engine),
    /// else the OS engine (OneCore, or `macos` on macOS); `fake` in test
    /// runs.
    default_engine: String,
    kokoro: Option<Kokoro>,
    /// What a profile speaks with when it cannot (Kokoro, or the fake
    /// engine), and its voice.
    fallback: Option<Arc<dyn Engine>>,
    fallback_voice: String,
}

/// The licence classes this runtime allows: external engines unless
/// `--no-external-engines`.
fn classes(external: bool) -> Vec<LicenseClass> {
    let mut c = vec![LicenseClass::Permissive, LicenseClass::Os];
    if external {
        c.push(LicenseClass::External);
    }
    c
}

/// The engines and the one to start with. `fake` runs alone (tests,
/// conformance: no Kokoro, so nothing is ever downloaded). Otherwise the OS
/// engine (OneCore; `macos` on macOS) and Kokoro, with the OS engine
/// speaking while Kokoro is not ready; without a named engine, Kokoro when
/// ONNX Runtime is installed, else the OS engine.
fn build_registry(engine: Option<&str>, home: &Home, external: bool) -> Result<Built, String> {
    let allowed = classes(external);
    if engine == Some("fake") {
        let r = Registry::new(&allowed);
        let fake: Arc<dyn Engine> = Arc::new(sonara_engine::fake::FakeEngine::new());
        r.register(fake.clone()).map_err(|e| e.to_string())?;
        return Ok(Built {
            registry: Arc::new(r),
            chosen: "fake".into(),
            default_engine: "fake".into(),
            kokoro: None,
            fallback: Some(fake),
            fallback_voice: String::new(),
        });
    }
    let registry = sonara_reader::registry_with(&allowed);
    let runtime = onnxruntime_dll();
    let mut config = kokoro::Config::new(
        home.models().join(kokoro::download::MODEL_SUBDIR),
        runtime.clone(),
    );
    config.fallback = registry.get(sonara_engine::OS_ENGINE.as_str()).ok();
    let has_os_engine = config.fallback.is_some();
    let k = Kokoro::new(config);
    let shared: Arc<dyn Engine> = Arc::new(k.clone());
    registry
        .register(shared.clone())
        .map_err(|e| e.to_string())?;
    let default_engine = if runtime.is_file() || !has_os_engine {
        kokoro::ID.to_string()
    } else {
        sonara_engine::OS_ENGINE.to_string()
    };
    let fallback_voice = if shared.voices().iter().any(|v| v.id == "af_sarah") {
        "af_sarah".to_string()
    } else {
        String::new()
    };
    Ok(Built {
        registry: Arc::new(registry),
        chosen: engine.map(str::to_string).unwrap_or(default_engine.clone()),
        default_engine,
        kokoro: Some(k),
        fallback: Some(shared),
        fallback_voice,
    })
}

/// Engines for voice previews: their own OneCore (a preview never waits
/// for or cancels the reader's OneCore synthesis), and the reader's Kokoro
/// itself rather than a second copy: one model in memory and one download
/// manager per model folder. A preview on Kokoro waits at most for the
/// sentence the reader is synthesizing, and a skip on the reader cancels it.
/// External engine profiles are added by `Engines::attach`.
fn preview_registry(
    engine: &str,
    kokoro: Option<&Kokoro>,
    external: bool,
) -> Option<Arc<Registry>> {
    let allowed = classes(external);
    if engine == "fake" {
        let r = Registry::new(&allowed);
        r.register(Arc::new(sonara_engine::fake::FakeEngine::new()))
            .ok()?;
        return Some(Arc::new(r));
    }
    let r = sonara_reader::registry_with(&allowed);
    if let Some(k) = kokoro {
        r.register(Arc::new(k.clone())).ok()?;
    }
    Some(Arc::new(r))
}

/// The reader on `built`, starting with `engine`. The device output logs
/// the device it plays on to `home` (#288).
fn build_reader(
    built: &Built,
    engine: &str,
    output: &OutputKind,
    home: &Home,
) -> Result<ReaderHandle, String> {
    let mut config = Config::new(built.registry.clone());
    config.engine = Some(engine.to_string());
    match output {
        OutputKind::Device => {
            let home = home.clone();
            let (out, events) = RodioOutput::with_log(Box::new(move |line| home.log(line)));
            config = config.with_output(Box::new(out), events);
        }
        OutputKind::Null => {
            let (out, events) = NullOutput::new();
            config = config.with_output(Box::new(out), events);
        }
        OutputKind::Wav(dir) => {
            let (out, events) = WavOutput::new(dir)?;
            config = config.with_output(Box::new(out), events);
        }
    }
    ReaderHandle::new(config).map_err(|e| format!("cannot start the reader: {e}"))
}

/// Where profile keys are kept.
fn key_store(kind: KeysKind, home: &Home) -> Arc<dyn KeyStore> {
    match kind {
        KeysKind::Os => os_store(),
        KeysKind::Fake => Arc::new(FileStore::new(home.dir.join("fake-keys.json"))),
    }
}

/// The platform of the `system` extension.
fn system_platform(kind: SystemKind, home: &Home) -> Option<sonara_system::Platform> {
    match kind {
        SystemKind::Fake => {
            Some(sonara_system::fake::Fake::file(home.dir.join("fake-system.json")).platform())
        }
        #[cfg(windows)]
        SystemKind::Os => Some(sonara_system::win::platform()),
        #[cfg(target_os = "macos")]
        SystemKind::Os => Some(sonara_system::mac::platform()),
        #[cfg(not(any(windows, target_os = "macos")))]
        SystemKind::Os => None,
    }
}

fn start(mut args: args::Args) -> Result<(), (u8, String)> {
    let fail = |m: String| (EXIT_STARTUP, m);
    let mut home = home::resolve(args.home.as_deref()).map_err(fail)?;
    home.dir = absolute(home.dir);
    if let OutputKind::Wav(dir) = args.output {
        args.output = OutputKind::Wav(absolute(dir));
    }
    let sid = instance::user_sid().map_err(fail)?;
    let key = if home.is_default {
        None
    } else {
        Some(home::key(&home))
    };
    let name = instance::mutex_name(&sid, key.as_deref());
    let instance = match instance::acquire(&name, &home.dir) {
        Ok(i) => i,
        Err(AcquireError::AlreadyRunning) => {
            let pid = runtime_file::read_pid(&home.runtime_json())
                .map(|p| format!(" (pid {p})"))
                .unwrap_or_default();
            return Err((
                EXIT_ALREADY_RUNNING,
                format!(
                    "another instance is already running for this user and home{pid}; \
                     connect to it through {}",
                    home.runtime_json().display()
                ),
            ));
        }
        Err(AcquireError::Os(e)) => return Err(fail(e)),
    };
    let token = instance::new_token().map_err(fail)?;
    // The Python plugin's settings, once, for the default home (or the
    // folder given with --migrate-from).
    let legacy = args
        .migrate_from
        .clone()
        .or_else(|| home.is_default.then(migrate::default_legacy_dir).flatten());
    if let Some(dir) = legacy {
        for note in migrate::run(&home.dir, &dir).unwrap_or_default() {
            home.log(&format!("migration: {note}"));
        }
    }
    let (store, problems) = Store::load(&home.dir);
    for p in problems {
        home.log(&p);
    }
    // Text and payloads in the troubleshooting log (#219).
    trace_log::set_debug(store.value(trace_log::DEBUG_KEY).as_bool().unwrap_or(true));
    // --engine, else the saved engine, else the default choice (Kokoro
    // when ONNX Runtime is installed, else OneCore).
    let saved = store
        .user("engine")
        .and_then(|v| v.as_str().map(str::to_string));
    let wanted = args.engine.clone().or(saved.clone());
    let built = build_registry(wanted.as_deref(), &home, args.external_engines).map_err(fail)?;
    // A hook starts sonarad in the session's project folder. A process
    // holds its working folder (Windows cannot delete or rename it), so
    // stay in the home from here on: every relative path given (the home,
    // the migration folder, ONNX Runtime, the WAV folder) is resolved by
    // now. Not the runtime's own folder, which an upgrade removes.
    if let Err(e) = std::env::set_current_dir(&home.dir) {
        home.log(&format!("cannot leave the start folder: {e}"));
    }
    // External engine profiles, registered before the reader starts so a
    // saved `engine` naming one works on the first sentence.
    let engines = args.external_engines.then(|| {
        let log_home = home.clone();
        let (e, problems) = Engines::load(engines::Setup {
            home: home.dir.clone(),
            store: key_store(args.keys, &home),
            fallback: built.fallback.clone(),
            fallback_voice: built.fallback_voice.clone(),
            default_engine: built.default_engine.clone(),
            log: Some(Arc::new(move |line: &str| log_home.log(line))),
        });
        for p in problems {
            home.log(&p);
        }
        e.attach(built.registry.clone());
        e
    });
    // A test run (`--engine fake`) keeps a saved external engine; the fake
    // engine is its fallback.
    let chosen = match (args.engine.as_deref(), &saved, &engines) {
        (Some("fake"), Some(s), Some(x)) if x.get(s).is_some() => s.clone(),
        _ => built.chosen.clone(),
    };
    let (reader, engine) = match build_reader(&built, &chosen, &args.output, &home) {
        Ok(r) => (r, chosen.clone()),
        Err(e) if args.engine.is_none() && wanted.is_some() => {
            home.log(&format!(
                "config.json: engine '{}' not available ({e}); using the default",
                wanted.as_deref().unwrap_or_default()
            ));
            let r =
                build_reader(&built, &built.default_engine, &args.output, &home).map_err(fail)?;
            (r, built.default_engine.clone())
        }
        Err(e) => return Err(fail(e)),
    };
    // Prefetch: verify, download (in the background) and load the model now,
    // so the first sentence is soon Kokoro's.
    if let (Some(k), true) = (&built.kokoro, engine == kokoro::ID.as_str()) {
        k.prepare();
    }
    let kokoro = built.kokoro.clone();
    // Before the first client: nothing speaks with the defaults first.
    for p in config::apply_reader(&store, &reader, false) {
        home.log(&p);
    }
    if let Some(p) = config::apply_code(&store, &reader, &home.dir.join("keymap.json")) {
        home.log(&p);
    }
    sonara_core::pronounce::set_user_words(config::pronunciations(&store));
    sonara_core::pronounce::set_path_detail(config::path_detail(&store));
    // One line per start for support, then the model's readiness changes.
    support_log::log_startup(&home, VERSION, &reader, &engine);
    support_log::watch_engine(&home, &reader);
    // Previews use the engines of the reader actually started.
    let previews = preview_registry(&engine, kokoro.as_ref(), args.external_engines);
    if let (Some(e), Some(p)) = (&engines, &previews) {
        e.attach(p.clone());
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| fail(format!("cannot start the runtime: {e}")))?;
    let result = rt.block_on(run(
        &args,
        &home,
        &sid,
        token,
        reader.clone(),
        store,
        previews,
        kokoro,
        engines,
    ));
    reader.shutdown();
    rt.shutdown_timeout(Duration::from_millis(500));
    // Release the instance lock before runtime.json goes: a client that
    // relaunches as soon as the file is gone (instead of waiting for the
    // pid) then starts rather than exiting with code 3. A new instance that
    // wins the lock meanwhile writes its own file, which this one leaves.
    drop(instance);
    runtime_file::remove_if_ours(&home.runtime_json(), std::process::id());
    result.map_err(fail)
}

/// A signal to exit on: Ctrl+C, and on unix also SIGTERM (`kill`, a
/// logout or shutdown) and SIGHUP, so speech stops, other apps are put back
/// and `runtime.json` is removed as on any clean exit.
async fn exit_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
                _ = hup.recv() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[allow(clippy::too_many_arguments)]
async fn run(
    args: &args::Args,
    home: &Home,
    sid: &str,
    token: String,
    reader: ReaderHandle,
    store: Arc<Store>,
    previews: Option<Arc<Registry>>,
    kokoro: Option<Kokoro>,
    engines: Option<Arc<Engines>>,
) -> Result<(), String> {
    // Loopback only, never another address (spec section 4).
    let tcp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| format!("cannot listen on 127.0.0.1: {e}"))?;
    let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|e| format!("cannot listen on 127.0.0.1: {e}"))?;
    let port = tcp_listener.local_addr().map_err(|e| e.to_string())?.port();
    let http_port = http_listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();

    let life = Lifetime::new(args.idle_exit, args.standalone);
    // Custom earcons: the folder is created so the user can drop WAVs in.
    let _ = std::fs::create_dir_all(home.earcons());
    let log_home = home.clone();
    let earcons = sonara_agent::Library::new(
        home.earcons(),
        Some(Arc::new(move |line: &str| log_home.log(line))),
    );
    let activity_home = home.clone();
    let mut server = Server::new(reader.clone(), token.clone(), life.clone())
        .with_config(store)
        .with_log(Arc::new(move |line: &str| activity_home.log(line)))
        .with_earcons(Arc::new(earcons));
    if let Some(e) = engines {
        server = server.with_engines(e);
    }
    if let Some(k) = kokoro.clone() {
        // The model left memory while idle: back before the reply.
        server = server.with_turn_start(Arc::new(move |engine: &str| {
            if engine == kokoro::ID.as_str() {
                k.prepare();
            }
        }));
    }
    if let Some(platform) = system_platform(args.system, home) {
        server = server.with_system(SystemHost {
            platform,
            home: home.dir.clone(),
            http_port,
            token: token.clone(),
            previews,
        });
    }
    let server = Arc::new(server);
    // Reading start, text and end in the support log, with the session
    // and origin of each item (#217, #219), and the spoken cues.
    let tags = Arc::downgrade(&server);
    support_log::watch_reading(
        home,
        &reader,
        Box::new(move |id| {
            tags.upgrade()
                .and_then(|s| s.channels().and_then(|c| c.tag(id)))
        }),
    );
    if let Some(s) = server.system() {
        support_log::watch_cues(home, s.cues());
    }
    // The startup sweep: restore what a previous runtime that died left
    // ducked or paused (never strand other apps, #131).
    if let Some(s) = server.system().cloned() {
        let _ = tokio::task::spawn_blocking(move || s.recover()).await;
    }
    tokio::spawn(tcp::serve(tcp_listener, server.clone()));
    let http_task = tokio::spawn(http::serve(http_listener, server.clone()));

    let info = RuntimeInfo {
        pid: std::process::id(),
        port,
        http_port,
        token,
        version: VERSION.to_string(),
        protocol: (protocol::PROTOCOL_MAJOR, protocol::PROTOCOL_MINOR),
        capabilities: server
            .capabilities()
            .iter()
            .map(|s| s.to_string())
            .collect(),
        extensions: server.offered().iter().map(|s| s.to_string()).collect(),
        started_at: runtime_file::rfc3339(SystemTime::now()),
    };
    // `sonara stop` finds no runtime before runtime.json is there: a stop
    // made while the plugin's runtime (`--standalone`) starts ends it here.
    // Looked at again after the write, so no stop falls in between.
    let stopped = || args.standalone && sonara_client::stopped(&home.dir);
    if !stopped() {
        runtime_file::write(&home.runtime_json(), &info, |p| {
            instance::restrict_to_user(p, sid)
        })?;
    }
    if stopped() {
        life.request_exit(ExitReason::Stopped);
    }
    // Sessions on other computers, both ways: how another computer starts
    // the relay here, and the links from here. Off the start's way.
    let (remote_server, remote_home) = (server.clone(), home.clone());
    let standalone = args.standalone;
    tokio::task::spawn_blocking(move || {
        let exe = std::env::current_exe().ok();
        if let (true, Some(dir)) = (standalone, exe.as_deref().and_then(|e| e.parent())) {
            if let Err(e) = remote::write_relay_file(&remote_home.dir, dir) {
                remote_home.log(&format!("cannot write {}: {e}", remote::RELAY_FILE));
            }
        }
        remote_server.start_remotes();
    });
    // The idle countdown starts once clients can find the runtime: a slow
    // start (the startup sweep, the migration) must not use up the idle
    // time before the first client could connect (#194).
    life.touch();
    // Reading, a summary still out (review finding 45), or fetching the
    // Kokoro model: an idle exit mid-download would leave the first
    // install without Kokoro for longer.
    let busy_server = server.clone();
    let retire_server = server.clone();
    tokio::spawn(lifetime::monitor(
        life.clone(),
        Duration::from_millis(100),
        move || busy_server.is_busy() || kokoro.as_ref().is_some_and(Kokoro::is_preparing),
        move || retire_server.retire_if_idle(),
    ));
    eprintln!(
        "sonarad {VERSION}: listening on 127.0.0.1:{port} (tcp) and 127.0.0.1:{http_port} (http), \
         home {}",
        home.dir.display()
    );

    let why = tokio::select! {
        why = life.wait_exit() => why,
        _ = exit_signal() => {
            life.request_exit(ExitReason::Signal);
            ExitReason::Signal
        }
    };
    // Answer the HTTP requests that arrived as the exit was decided
    // (`E_BUSY`) before the process ends, so none loses its connection
    // without a reply (#247). Both waits are bounded.
    let _ = tokio::time::timeout(Duration::from_secs(2), http_task).await;
    life.requests_done(Duration::from_secs(2)).await;
    // `start` removes runtime.json once speech stopped and the instance
    // lock is released.
    eprintln!("sonarad: exiting ({why:?})");
    if let Some(r) = server.remotes() {
        r.stop();
    }
    // Release the hotkeys and put other apps' audio back before exiting.
    if let Some(s) = server.system().cloned() {
        let _ = tokio::task::spawn_blocking(move || s.shutdown()).await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn with_no_runtime_next_to_the_binary_the_os_engine_speaks_and_is_the_default() {
        // The test binary has no onnxruntime library beside it.
        if std::env::var_os("SONARA_ORT_DYLIB").is_some() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("sonarad-build-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let home = Home {
            dir: dir.clone(),
            is_default: false,
        };
        let built = build_registry(None, &home, false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(built.default_engine, sonara_engine::OS_ENGINE.as_str());
        assert_eq!(built.chosen, sonara_engine::OS_ENGINE.as_str());
        assert!(built
            .registry
            .get(sonara_engine::OS_ENGINE.as_str())
            .is_ok());
        if cfg!(target_os = "macos") {
            assert_eq!(sonara_engine::OS_ENGINE.as_str(), "macos");
        }
    }
}
