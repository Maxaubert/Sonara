//! The seams to the operating system. Everything OS-facing (audio
//! sessions, media sessions, hotkey registration, the keyboard layout) is
//! reached only through these traits, so the rules are tested with fakes
//! (`crate::fake`) and never touch the user's real audio, media players or
//! hotkeys. `crate::win::platform()` and `crate::mac::platform()` are the
//! real ones.
use std::sync::Arc;

/// Platform calls fail with a message (logged, never raised to speech).
pub type PResult<T> = std::result::Result<T, String>;

/// What a platform call that ran out of time fails with (a media app that
/// never answers, #16): the call may still take effect later.
pub const TIMED_OUT: &str = "timed out";

/// Whether a platform error is a timeout (`TIMED_OUT`).
pub fn timed_out(e: &str) -> bool {
    e.starts_with(TIMED_OUT)
}

/// One app's audio session on one render device.
pub trait AudioSession {
    fn pid(&self) -> u32;
    /// The session's instance identity (unique per session and device),
    /// empty when unknown: a duck record finds its own session by it (#14).
    fn id(&self) -> String;
    /// The process image name (`vlc.exe`), empty when unknown.
    fn name(&self) -> String;
    /// Master volume, 0.0 to 1.0.
    fn volume(&self) -> PResult<f32>;
    fn set_volume(&self, level: f32) -> PResult<()>;
}

/// The live audio sessions across every active render device.
pub trait AudioSessions {
    fn sessions(&self) -> PResult<Vec<Box<dyn AudioSession>>>;
}

/// One app's media transport controls (GSMTC).
pub trait MediaSession {
    fn app_id(&self) -> PResult<String>;
    fn is_playing(&self) -> PResult<bool>;
    /// Whether the app itself says it does not play. A platform whose
    /// `is_playing` takes a failed query for "not playing" (macOS) tells
    /// the two apart here.
    fn reads_paused(&self) -> bool {
        matches!(self.is_playing(), Ok(false))
    }
    fn pause(&self) -> PResult<()>;
    fn play(&self) -> PResult<()>;
}

pub trait MediaSessions {
    fn sessions(&self) -> PResult<Vec<Box<dyn MediaSession>>>;
}

/// Global hotkeys of one thread: `register` and `wait` run on the thread
/// that created the registrar (RegisterHotKey and the message loop must
/// share it).
pub trait Registrar {
    /// Register one chord; the error is the OS error code (1409: another
    /// program owns it).
    fn register(&mut self, id: i32, modifiers: u32, vk: u32) -> Result<(), u32>;
    fn unregister(&mut self, id: i32);
    /// Block for the next hotkey press; `None` once stopped.
    fn wait(&mut self) -> Option<i32>;
    /// A handle that ends `wait` from another thread.
    fn stopper(&self) -> Box<dyn Fn() + Send>;
}

/// The keyboard layout, for the AltGr check (E16, #160).
pub trait KeyboardLayout: Send + Sync {
    /// The character AltGr (+ Shift) + `vk` types, if any. AltGr arrives as
    /// LCtrl+RAlt, so a Ctrl+Alt hotkey on that key eats this character.
    fn altgr_char(&self, vk: u32, shift: bool) -> Option<String>;
}

/// Whether a key is down now, from any thread (#299: a hotkey held past
/// `hotkeys::HOLD` is a hold, not a tap).
pub trait KeyState: Send + Sync {
    fn is_down(&self, vk: u32) -> bool;
}

type Factory<T> = Arc<dyn Fn() -> Box<T> + Send + Sync>;

/// Called when the user's session ends (logoff, shutdown; on macOS also
/// SIGTERM); it must finish its work before returning, the process ends
/// right after (#18).
pub type OnSessionEnd = Box<dyn Fn() + Send + Sync>;

/// A platform: factories, because audio and media objects live on the
/// thread that created them (COM), and a registrar on its pump thread.
#[derive(Clone)]
pub struct Platform {
    /// `windows`, `macos` or `fake`.
    pub name: &'static str,
    /// Whether other apps' audio can be ducked. Where it cannot (macOS,
    /// which has no per-app volume), `duck` mode pauses media instead.
    pub duck: bool,
    pub audio: Factory<dyn AudioSessions>,
    pub media: Factory<dyn MediaSessions>,
    pub registrar: Factory<dyn Registrar>,
    pub layout: Arc<dyn KeyboardLayout>,
    pub keys: Arc<dyn KeyState>,
    /// Run a callback when the user's session ends (#18).
    pub session_end: Arc<dyn Fn(OnSessionEnd) + Send + Sync>,
}
