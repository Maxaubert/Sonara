//! `sonara.exe`, the command line of the Claude Code plugin's runtime
//! (#202). It ships in the runtime zip next to `sonarad.exe` and
//! `sonara-hook.exe` and, like the hook, speaks protocol v1 only (no
//! runtime crate). The plugin's slash commands call it through
//! `bin/sonara`, which installs the runtime first when it is missing.
//!
//! - `start`: clear the stop sentinel (`<home>\stopped`) and make sure
//!   this release's `sonarad` (or a newer one) runs, standalone and armed
//!   (`hello` with `agent`, `system` and `keep_alive`, like the hook). A
//!   runtime of an older release (an upgrade) is shut down and replaced, a
//!   newer one is kept (upgrades go one way), and folders of older releases
//!   in `<default home>/runtime/` are removed.
//! - `stop`: write the stop sentinel (the hooks then never start the
//!   runtime) and ask the runtime to exit (`shutdown`, extension `system`),
//!   which restores other apps first.
//! - `settings`: `start`, then open the settings page (its URL carries the
//!   token) in the default browser.
//! - `doctor`: one row per check; informational rows never fail.
//! - `uninstall [--keep LIST]`: stop, remove the runtime folder and the
//!   home except what the user keeps (and, unless settings are kept, the
//!   external engine keys in Credential Manager or the Keychain), and leave the stop
//!   sentinel so the plugin's hooks stay quiet until `/sonara:start`.
//! - `engines ...`: the external engine profiles (`engines`); a `command`
//!   engine (a program on this PC) is written into `engines.json` here,
//!   never sent over the protocol (`engines_file`).
//!
//! Paths: the home is `SONARA_HOME`, else the default home (as `sonarad`:
//! `%LOCALAPPDATA%\Sonara` on Windows, `~/Library/Application Support/Sonara`
//! on macOS); the runtime folders are `<default home>/runtime/<version>/`.
pub mod client;
pub mod doctor;
pub mod engines;
pub mod engines_file;
pub mod lifecycle;
pub mod paths;
pub mod relay;
pub mod uninstall;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
