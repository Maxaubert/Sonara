//! `sonara uninstall`: remove the runtime folders and the home, except
//! what the user keeps, and leave the stop sentinel.
use crate::paths::is_within;
use sonara_client::STOPPED;
use std::path::{Path, PathBuf};

/// What the user may keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// `config.json`, `keymap.json`, `session_prefs.json`, `engines.json`,
    /// the custom earcons (`earcons\`) and the external engine keys in
    /// Credential Manager (on macOS the Keychain).
    Settings,
    /// `models\` (the Kokoro voice model, about 350 MB).
    Models,
    /// `logs\`.
    Logs,
}

pub const DEFAULT_KEEP: &[Keep] = &[Keep::Settings];

impl Keep {
    fn names(self) -> &'static [&'static str] {
        match self {
            Keep::Settings => &[
                "config.json",
                "keymap.json",
                "session_prefs.json",
                "engines.json",
                "earcons",
            ],
            Keep::Models => &["models"],
            Keep::Logs => &["logs"],
        }
    }
}

/// `--keep settings,models,logs` (any of them), or `none`.
pub fn parse_keep(list: &str) -> Result<Vec<Keep>, String> {
    let mut out = Vec::new();
    for item in list.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let k = match item.to_ascii_lowercase().as_str() {
            "none" => continue,
            "settings" => Keep::Settings,
            "models" | "model" | "voices" => Keep::Models,
            "logs" => Keep::Logs,
            other => {
                return Err(format!(
                    "unknown --keep item '{other}' (use settings, models, logs or none)"
                ))
            }
        };
        if !out.contains(&k) {
            out.push(k);
        }
    }
    Ok(out)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Report {
    pub removed: Vec<PathBuf>,
    pub kept: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    /// Entries of the home Sonara did not make: left in place.
    pub unknown: Vec<PathBuf>,
    /// A folder removed once this process has exited (it holds the
    /// running `sonara.exe`).
    pub deferred: Option<PathBuf>,
}

/// What Sonara makes in its home (PRIVACY.md lists each). Uninstall
/// removes only these: `SONARA_HOME` may name a folder that holds other
/// files too.
const OWN: &[&str] = &[
    "runtime",
    "runtime.json",
    "sonarad.lock",
    "state",
    "models",
    "logs",
    "config.json",
    "keymap.json",
    "session_prefs.json",
    "engines.json",
    "earcons",
    "fake-keys.json",
    "relay.cmd",
    "relay.sh",
];

/// Whether `name` is one of `OWN`, or a file Sonara writes next to one: a
/// copy that could not be read (`<name>.bad`) or a temp file of an atomic
/// write (`<name>.tmp`, `<name>.<pid>.tmp`).
fn is_own(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    OWN.iter().any(|own| {
        let Some(rest) = name.strip_prefix(own) else {
            return false;
        };
        let pid_tmp = rest
            .strip_prefix('.')
            .and_then(|r| r.strip_suffix(".tmp"))
            .is_some_and(|pid| !pid.is_empty() && pid.bytes().all(|b| b.is_ascii_digit()));
        rest.is_empty() || (own.ends_with(".json") && (rest == ".bad" || rest == ".tmp" || pid_tmp))
    })
}

fn remove(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Remove `folder` after this process has exited: a hidden `cmd` waits a
/// moment, then deletes it.
#[cfg(windows)]
fn remove_later(folder: &Path) -> std::io::Result<()> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    let line = format!(
        "/d /c ping -n 4 127.0.0.1 >nul & rd /s /q \"{}\"",
        folder.display()
    );
    std::process::Command::new("cmd.exe")
        .raw_arg(line)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .spawn()
        .map(|_| ())
}

#[cfg(not(windows))]
fn remove_later(_folder: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("not supported"))
}

/// Whether the runtime folder is removed after this process exits: only
/// Windows cannot delete a running exe; unix can.
fn deferred(exe_in_root: bool, windows: bool) -> bool {
    exe_in_root && windows
}

/// Remove the runtime folders (`runtime_root`) and what Sonara made in
/// `home` except what `keep` names (anything else is listed in
/// `Report::unknown` and left); then write the stop sentinel, so the plugin's
/// hooks do not install the runtime again until `/sonara:start`.
pub fn remove_all(home: &Path, runtime_root: Option<&Path>, exe: &Path, keep: &[Keep]) -> Report {
    let mut report = Report::default();
    let kept: Vec<&str> = keep.iter().flat_map(|k| k.names()).copied().collect();
    if let Some(root) = runtime_root.filter(|r| r.exists()) {
        if deferred(is_within(exe, root), cfg!(windows)) {
            match remove_later(root) {
                Ok(()) => report.deferred = Some(root.to_path_buf()),
                Err(e) => report.failed.push((root.to_path_buf(), e.to_string())),
            }
        } else {
            match remove(root) {
                Ok(()) => report.removed.push(root.to_path_buf()),
                Err(e) => report.failed.push((root.to_path_buf(), e.to_string())),
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(home) {
        let mut paths: Vec<PathBuf> = entries.filter_map(Result::ok).map(|e| e.path()).collect();
        paths.sort();
        for p in paths {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_default();
            if name == STOPPED {
                continue;
            }
            if runtime_root.is_some_and(|r| is_within(&p, r) || is_within(r, &p)) {
                continue;
            }
            // The copy of an unreadable settings file (`<name>.json.bad`) is
            // kept with that file: it can be the only one with the settings.
            let of = name.strip_suffix(".bad").filter(|n| n.ends_with(".json"));
            let of = of.unwrap_or(&name);
            if kept.iter().any(|k| k.eq_ignore_ascii_case(of)) {
                report.kept.push(p);
                continue;
            }
            if !is_own(&name) {
                report.unknown.push(p);
                continue;
            }
            match remove(&p) {
                Ok(()) => report.removed.push(p),
                Err(e) => report.failed.push((p, e.to_string())),
            }
        }
    }
    let _ = std::fs::create_dir_all(home).and_then(|_| std::fs::write(home.join(STOPPED), b""));
    report
}

/// The target prefix of Sonara's credentials. The CLI links no engine
/// crate, so a test pins it to `sonara_engine::external::keys::TARGET_PREFIX`.
pub const CREDENTIAL_PREFIX: &str = "sonara:";
/// The Keychain service of Sonara's keys (macOS), pinned by a test to
/// `sonara_engine::external::keys::KEYCHAIN_SERVICE`.
pub const KEYCHAIN_SERVICE: &str = "sonara";

/// Where external engine keys are kept: Windows Credential Manager,
/// generic credentials `sonara:<profile id>` (spec 6.2), or the macOS
/// Keychain, generic passwords of the service `sonara`, account
/// `<profile id>`.
pub trait Credentials {
    /// Profile ids that have a key.
    fn list(&self) -> Result<Vec<String>, String>;
    fn delete(&self, id: &str) -> Result<(), String>;
}

/// Delete every `sonara:*` credential unless settings are kept. Returns
/// the ids removed and those that failed.
pub fn remove_credentials(
    creds: &dyn Credentials,
    keep: &[Keep],
) -> (Vec<String>, Vec<(String, String)>) {
    if keep.contains(&Keep::Settings) {
        return (Vec::new(), Vec::new());
    }
    let ids = match creds.list() {
        Ok(ids) => ids,
        Err(e) => return (Vec::new(), vec![(format!("{CREDENTIAL_PREFIX}*"), e)]),
    };
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    for id in ids {
        match creds.delete(&id) {
            Ok(()) => removed.push(id),
            Err(e) => failed.push((id, e)),
        }
    }
    (removed, failed)
}

/// Windows Credential Manager.
pub struct WindowsCredentials;

#[cfg(windows)]
impl Credentials for WindowsCredentials {
    fn list(&self) -> Result<Vec<String>, String> {
        use windows::core::HSTRING;
        use windows::Win32::Security::Credentials::{
            CredEnumerateW, CredFree, CREDENTIALW, CRED_TYPE_GENERIC,
        };
        let filter = HSTRING::from(format!("{CREDENTIAL_PREFIX}*"));
        let mut count = 0u32;
        let mut creds: *mut *mut CREDENTIALW = std::ptr::null_mut();
        // SAFETY: valid out pointers; freed below.
        if let Err(e) = unsafe { CredEnumerateW(&filter, None, &mut count, &mut creds) } {
            // ERROR_NOT_FOUND: none.
            if e.code().0 as u32 == 0x8007_0490 {
                return Ok(Vec::new());
            }
            return Err(e.message().to_string());
        }
        let mut out = Vec::new();
        // SAFETY: `creds` holds `count` credential pointers.
        unsafe {
            for i in 0..count as usize {
                let c = &**creds.add(i);
                if c.Type != CRED_TYPE_GENERIC {
                    continue;
                }
                if let Some(id) = c
                    .TargetName
                    .to_string()
                    .ok()
                    .and_then(|n| n.strip_prefix(CREDENTIAL_PREFIX).map(str::to_string))
                {
                    out.push(id);
                }
            }
            CredFree(creds as *const _);
        }
        Ok(out)
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        use windows::core::HSTRING;
        use windows::Win32::Security::Credentials::{CredDeleteW, CRED_TYPE_GENERIC};
        let target = HSTRING::from(format!("{CREDENTIAL_PREFIX}{id}"));
        // SAFETY: a valid target string.
        match unsafe { CredDeleteW(&target, CRED_TYPE_GENERIC, None) } {
            Ok(()) => Ok(()),
            Err(e) if e.code().0 as u32 == 0x8007_0490 => Ok(()),
            Err(e) => Err(e.message().to_string()),
        }
    }
}

#[cfg(not(windows))]
impl Credentials for WindowsCredentials {
    fn list(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    fn delete(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// The macOS Keychain (the user's default keychain).
pub struct KeychainCredentials;

#[cfg(target_os = "macos")]
impl Credentials for KeychainCredentials {
    fn list(&self) -> Result<Vec<String>, String> {
        use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
        let found = ItemSearchOptions::new()
            .class(ItemClass::generic_password())
            .service(KEYCHAIN_SERVICE)
            .load_attributes(true)
            .limit(Limit::All)
            .search();
        let items = match found {
            Ok(items) => items,
            // errSecItemNotFound: none.
            Err(e) if e.code() == -25300 => return Ok(Vec::new()),
            Err(e) => return Err(e.to_string()),
        };
        let mut out: Vec<String> = items
            .iter()
            .filter_map(|i| i.simplify_dict())
            .filter(|d| d.get("svce").map(String::as_str) == Some(KEYCHAIN_SERVICE))
            .filter_map(|mut d| d.remove("acct"))
            .collect();
        out.sort();
        out.dedup();
        Ok(out)
    }

    fn delete(&self, id: &str) -> Result<(), String> {
        match security_framework::passwords::delete_generic_password(KEYCHAIN_SERVICE, id) {
            Ok(()) => Ok(()),
            Err(e) if e.code() == -25300 => Ok(()),
            Err(e) => Err(e.to_string()),
        }
    }
}

#[cfg(not(target_os = "macos"))]
impl Credentials for KeychainCredentials {
    fn list(&self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    fn delete(&self, _id: &str) -> Result<(), String> {
        Ok(())
    }
}

/// This platform's key store and its name in messages: Credential Manager
/// on Windows, the Keychain on macOS.
pub fn os_credentials() -> (&'static dyn Credentials, &'static str) {
    if cfg!(target_os = "macos") {
        (&KeychainCredentials, "the Keychain")
    } else {
        (&WindowsCredentials, "Credential Manager")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn tmp() -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "sonara-uninstall-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn the_credential_prefix_is_the_engines_target_prefix() {
        let keys = include_str!("../../sonara-engine/src/external/keys.rs");
        let decl = "pub const TARGET_PREFIX: &str = \"";
        let at = keys.find(decl).expect("keys.rs declares TARGET_PREFIX") + decl.len();
        let engine = &keys[at..at + keys[at..].find('"').unwrap()];
        assert_eq!(CREDENTIAL_PREFIX, engine);
    }

    #[test]
    fn the_keychain_service_is_the_engines_keychain_service() {
        let keys = include_str!("../../sonara-engine/src/external/keys.rs");
        let decl = "pub const KEYCHAIN_SERVICE: &str = \"";
        let at = keys.find(decl).expect("keys.rs declares KEYCHAIN_SERVICE") + decl.len();
        let engine = &keys[at..at + keys[at..].find('"').unwrap()];
        assert_eq!(KEYCHAIN_SERVICE, engine);
    }

    #[test]
    fn the_keep_list_parses() {
        assert_eq!(
            parse_keep("settings, models").unwrap(),
            vec![Keep::Settings, Keep::Models]
        );
        assert_eq!(parse_keep("none").unwrap(), vec![]);
        assert_eq!(parse_keep("logs,logs").unwrap(), vec![Keep::Logs]);
        assert!(parse_keep("everything").is_err());
    }

    #[test]
    fn everything_but_the_kept_files_goes_and_the_sentinel_stays() {
        let lad = tmp();
        let home = lad.join("Sonara");
        let root = home.join("runtime");
        std::fs::create_dir_all(root.join("0.11.0")).unwrap();
        std::fs::create_dir_all(home.join("models").join("kokoro")).unwrap();
        std::fs::create_dir_all(home.join("logs")).unwrap();
        std::fs::create_dir_all(home.join("state")).unwrap();
        std::fs::create_dir_all(home.join("earcons")).unwrap();
        for f in [
            "config.json",
            "keymap.json",
            "runtime.json",
            "session_prefs.json",
            "sonarad.lock",
        ] {
            std::fs::write(home.join(f), b"{}").unwrap();
        }
        let exe = lad.join("elsewhere").join("sonara.exe");
        let r = remove_all(&home, Some(&root), &exe, &[Keep::Settings, Keep::Logs]);
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        assert!(!root.exists() && !home.join("models").exists() && !home.join("state").exists());
        assert!(!home.join("runtime.json").exists());
        assert!(!home.join("sonarad.lock").exists(), "the macOS lock file");
        for kept in [
            "config.json",
            "keymap.json",
            "session_prefs.json",
            "earcons",
            "logs",
        ] {
            assert!(home.join(kept).exists(), "{kept}");
        }
        assert!(home.join(STOPPED).is_file());
        assert!(r.removed.contains(&root));
        assert_eq!(r.kept.len(), 5);
    }

    #[test]
    fn unreadable_settings_put_aside_are_kept_with_the_settings() {
        // The only copy of what the user had before the file broke.
        let home = tmp();
        let exe = home.join("elsewhere").join("sonara.exe");
        let bad = ["config.json.bad", "engines.json.bad", "keymap.json.bad"];
        for f in bad.iter().chain(&["runtime.json.bad"]) {
            std::fs::write(home.join(f), b"{").unwrap();
        }
        let r = remove_all(&home, None, &exe, &[Keep::Settings]);
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        for f in bad {
            assert!(home.join(f).exists(), "{f}");
        }
        assert!(!home.join("runtime.json.bad").exists(), "not a setting");
        remove_all(&home, None, &exe, &[]);
        for f in bad {
            assert!(!home.join(f).exists(), "{f}");
        }
    }

    /// Credentials in memory.
    struct FakeCreds(std::cell::RefCell<Vec<String>>);

    impl Credentials for FakeCreds {
        fn list(&self) -> Result<Vec<String>, String> {
            Ok(self.0.borrow().clone())
        }
        fn delete(&self, id: &str) -> Result<(), String> {
            self.0.borrow_mut().retain(|x| x != id);
            Ok(())
        }
    }

    #[test]
    fn engine_keys_go_unless_settings_are_kept() {
        let creds = FakeCreds(std::cell::RefCell::new(vec![
            "openai".into(),
            "kgpu".into(),
        ]));
        let (removed, failed) = remove_credentials(&creds, &[Keep::Settings, Keep::Logs]);
        assert!(removed.is_empty() && failed.is_empty());
        assert_eq!(creds.0.borrow().len(), 2);
        let (removed, failed) = remove_credentials(&creds, &[Keep::Logs]);
        assert_eq!(removed, vec!["openai", "kgpu"]);
        assert!(failed.is_empty());
        assert!(creds.0.borrow().is_empty());
    }

    #[test]
    fn entries_sonara_did_not_make_are_listed_and_left() {
        // SONARA_HOME may name a folder that holds other files too.
        let home = tmp();
        std::fs::create_dir_all(home.join("Photos")).unwrap();
        std::fs::write(home.join("Photos").join("a.jpg"), b"x").unwrap();
        std::fs::write(home.join("notes.txt"), b"x").unwrap();
        std::fs::write(home.join("config.json.tmp.old"), b"x").unwrap();
        std::fs::create_dir_all(home.join("logs")).unwrap();
        std::fs::create_dir_all(home.join("state")).unwrap();
        for f in [
            "runtime.json",
            "runtime.json.4242.tmp",
            "config.json",
            "config.json.bad",
            "engines.json.bad",
            "engines.json.17.tmp",
        ] {
            std::fs::write(home.join(f), b"{}").unwrap();
        }
        let exe = home.join("elsewhere").join("sonara.exe");
        let r = remove_all(&home, None, &exe, &[]);
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        for gone in [
            "logs",
            "state",
            "runtime.json",
            "runtime.json.4242.tmp",
            "config.json",
            "config.json.bad",
            "engines.json.bad",
            "engines.json.17.tmp",
        ] {
            assert!(!home.join(gone).exists(), "{gone}");
        }
        let left = ["Photos", "config.json.tmp.old", "notes.txt"].map(|n| home.join(n));
        for p in &left {
            assert!(p.exists(), "{}", p.display());
        }
        assert!(home.join("Photos").join("a.jpg").exists());
        assert_eq!(r.unknown, left.to_vec());
    }

    #[test]
    fn only_windows_defers_the_removal() {
        assert!(deferred(true, true));
        assert!(!deferred(true, false));
        assert!(!deferred(false, true));
        assert!(!deferred(false, false));
    }

    #[cfg(unix)]
    #[test]
    fn a_running_exe_inside_the_runtime_is_removed_at_once_on_unix() {
        let lad = tmp();
        let home = lad.join("Sonara");
        let root = home.join("runtime");
        std::fs::create_dir_all(root.join("0.11.0")).unwrap();
        let exe = root.join("0.11.0").join("sonara");
        std::fs::write(&exe, b"x").unwrap();
        let r = remove_all(&home, Some(&root), &exe, &[]);
        assert!(r.failed.is_empty(), "{:?}", r.failed);
        assert!(r.deferred.is_none());
        assert!(!root.exists());
        assert!(r.removed.contains(&root));
    }

    #[test]
    fn engines_json_is_a_setting() {
        let lad = tmp();
        let home = lad.join("Sonara");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("engines.json"), b"{}").unwrap();
        std::fs::write(home.join("fake-keys.json"), b"{}").unwrap();
        let exe = lad.join("sonara.exe");
        remove_all(&home, None, &exe, &[Keep::Settings]);
        assert!(home.join("engines.json").exists());
        assert!(
            !home.join("fake-keys.json").exists(),
            "a testing aid, never kept"
        );
        remove_all(&home, None, &exe, &[]);
        assert!(!home.join("engines.json").exists());
    }
}
