//! Start and stop the runtime, and remove the folders of older releases.
use crate::client::{attach, Conn, PRODUCT};
use crate::paths::{canonical, Paths};
use crate::VERSION;
use serde_json::json;
use sonara_client::{read_runtime, start_runtime, stopped, Runtime, PROBE, RUNTIME_EXE, STOPPED};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a start may take to answer (a first start also migrates the
/// Python plugin's settings and restores apps a dead runtime left).
pub const START_WAIT: Duration = Duration::from_secs(20);
/// How long a stopped runtime may take to exit.
pub const STOP_WAIT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(50);
/// How long to wait before `sonarad` is started again when another instance
/// still held the home (exit code `HOME_HELD`).
const RESTART_PAUSE: Duration = Duration::from_millis(500);
/// `sonarad`'s exit code when another instance holds the home.
const HOME_HELD: i32 = 3;

/// A runtime of this release or a newer one, connected and armed
/// (`keep_alive`).
pub struct Running {
    pub rt: Runtime,
    pub conn: Conn,
    pub version: String,
    /// Started by this command (it was not running).
    pub started: bool,
    /// The version of an older release's runtime that was replaced.
    pub replaced: Option<String>,
}

fn version_of(hello: &serde_json::Value) -> String {
    hello["version"].as_str().unwrap_or("").to_string()
}

/// `major.minor.patch` of a release version (a `-` or `+` suffix is
/// ignored); `None` for anything else.
pub fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let out = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some(out)
}

/// `v` is a release older than `than` (both must parse).
pub fn is_older(v: &str, than: &str) -> bool {
    matches!((parse_version(v), parse_version(than)), (Some(a), Some(b)) if a < b)
}

/// A running runtime of version `running` is replaced by release `ours`
/// only when it is older (or names no version). Upgrades go one way:
/// sessions of an older plugin keep running after a plugin update, and
/// their `start` attaches to the newer runtime instead of replacing it.
pub fn replaces(running: &str, ours: &str) -> bool {
    running != ours && (parse_version(running).is_none() || is_older(running, ours))
}

/// A runtime of release `ours` serves a plugin that needs `wanted`: the
/// same release or a newer one (the plugin's launcher uses the newest
/// runtime installed).
pub fn serves(wanted: &str, ours: &str) -> bool {
    wanted == ours || is_older(wanted, ours)
}

/// The runtime refused a request because it is exiting already.
fn exiting(reply: &serde_json::Value) -> bool {
    reply["error"]["code"] == "E_BUSY"
}

/// Ask the runtime on `conn` to exit (`shutdown`, extension `system`). One
/// that is exiting already did not refuse: it is on its way.
pub fn shutdown(conn: &mut Conn) -> Result<(), String> {
    let r = conn
        .request(json!({"type": "shutdown"}))
        .map_err(|e| e.to_string())?;
    if r["ok"] == true || exiting(&r) {
        Ok(())
    } else {
        Err(r["error"]["message"]
            .as_str()
            .unwrap_or("refused")
            .to_string())
    }
}

/// Wait until the runtime `rt` no longer answers (and its `runtime.json`
/// is gone or names another process).
pub fn wait_gone(home: &Path, rt: &Runtime, timeout: Duration) -> Result<(), String> {
    let end = Instant::now() + timeout;
    loop {
        let same_file = read_runtime(home).is_some_and(|now| now.pid == rt.pid);
        if !same_file || Conn::open(rt, PROBE).is_err() {
            return Ok(());
        }
        if Instant::now() >= end {
            return Err(format!(
                "the runtime (pid {}) did not exit within {} s",
                rt.pid.unwrap_or(0),
                timeout.as_secs()
            ));
        }
        std::thread::sleep(POLL);
    }
}

/// Why a start failed, when the `sonarad` it started has exited with `code`
/// (none: a signal). `None` while a runtime can still come up.
fn start_failure(home: &Path, code: Option<i32>) -> Option<String> {
    match code {
        Some(HOME_HELD) => None,
        // It saw a stop made since the start cleared the sentinel.
        Some(0) if stopped(home) => Some("Sonara was stopped while it started".into()),
        Some(0) => None,
        _ => {
            let code = code.map_or("no exit code".to_string(), |c| format!("code {c}"));
            let log = home.join("logs").join("sonarad.log");
            Some(format!(
                "{RUNTIME_EXE} exited ({code}); see {}",
                log.display()
            ))
        }
    }
}

/// Make sure a runtime of this release or a newer one runs and is armed:
/// clear the stop sentinel, replace a runtime of an older release, start
/// `sonarad.exe` from `exe_dir` (`--standalone` plus `extra`) when none
/// answers. Without that file a running older release is left as it is.
pub fn ensure_running(home: &Path, exe_dir: &Path, extra: &[String]) -> Result<Running, String> {
    let _ = std::fs::remove_file(home.join(STOPPED));
    let mut replaced = None;
    let exe = exe_dir.join(RUNTIME_EXE);
    let have_exe = || match exe.is_file() {
        true => Ok(()),
        false => Err(format!("{} is missing", exe.display())),
    };
    if let Some((rt, mut conn, h)) = attach(home, PRODUCT, true) {
        let version = version_of(&h);
        let ends = !replaces(&version, VERSION)
            && conn
                .request(json!({"type": "get", "key": "rate"}))
                .is_ok_and(|r| exiting(&r));
        if ends {
            // Stopped a moment ago: it still greets, and a new one is
            // started once it is gone.
            drop(conn);
            wait_gone(home, &rt, STOP_WAIT)?;
        } else if !replaces(&version, VERSION) {
            return Ok(Running {
                rt,
                conn,
                version,
                started: false,
                replaced: None,
            });
        } else {
            // An upgrade: the runtime of an older release is still up.
            have_exe()?;
            shutdown(&mut conn)
                .map_err(|e| format!("Sonara {version} is running and did not stop: {e}"))?;
            drop(conn);
            wait_gone(home, &rt, STOP_WAIT)?;
            replaced = Some(version);
        }
    }
    have_exe()?;
    std::fs::create_dir_all(home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    let mut args = vec!["--standalone".to_string()];
    args.extend(extra.iter().cloned());
    let spawn =
        || start_runtime(&exe, &args).map_err(|e| format!("cannot start {}: {e}", exe.display()));
    let mut child = spawn()?;
    let end = Instant::now() + START_WAIT;
    while Instant::now() < end {
        std::thread::sleep(POLL);
        if let Some((rt, conn, h)) = attach(home, PRODUCT, true) {
            return Ok(Running {
                rt,
                conn,
                version: version_of(&h),
                started: true,
                replaced,
            });
        }
        if let Ok(Some(status)) = child.try_wait() {
            if let Some(e) = start_failure(home, status.code()) {
                return Err(e);
            }
            // Another instance holds the home. It may be starting (its
            // runtime.json comes) or ending (the replaced runtime), so wait
            // and start again.
            if status.code() == Some(HOME_HELD) {
                std::thread::sleep(RESTART_PAUSE);
                child = spawn()?;
            }
        }
    }
    Err(format!(
        "the runtime did not answer within {} s",
        START_WAIT.as_secs()
    ))
}

/// What `stop` found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stopped {
    /// The runtime with this pid exited.
    Exited(Option<u64>),
    /// No runtime was running.
    NotRunning,
}

/// Whether process `pid` runs and is a `sonarad`: after a crash
/// `runtime.json` stays, and its pid can belong to another program.
#[cfg(windows)]
fn is_runtime_process(pid: u64) -> bool {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    let mut buf = [0u16; 1024];
    let mut len = buf.len() as u32;
    let mut code = 0u32;
    // SAFETY: the handle is closed below; `buf` holds `len` characters, and
    // the call writes no more.
    let found = unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return false;
        };
        let runs = GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE;
        let named =
            QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
        let _ = CloseHandle(h);
        runs && named.is_ok()
    };
    found && is_runtime_name(&String::from_utf16_lossy(&buf[..len as usize]))
}

/// Whether process `pid` runs and is a `sonarad` (libproc).
#[cfg(target_os = "macos")]
fn is_runtime_process(pid: u64) -> bool {
    let Ok(pid) = libc::c_int::try_from(pid) else {
        return false;
    };
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: `buf` holds the given size; the call writes no more.
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    usize::try_from(n).is_ok_and(|n| n > 0 && is_runtime_name(&String::from_utf8_lossy(&buf[..n])))
}

#[cfg(not(any(windows, target_os = "macos")))]
fn is_runtime_process(_pid: u64) -> bool {
    false
}

#[cfg(any(windows, target_os = "macos"))]
fn is_runtime_name(path: &str) -> bool {
    Path::new(path)
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(RUNTIME_EXE))
}

/// Write the stop sentinel, then end the running runtime, if any. One that
/// is still starting (no `runtime.json` yet) sees the sentinel and ends by
/// itself; one that runs and never answers is an error.
pub fn stop(home: &Path) -> Result<Stopped, String> {
    std::fs::create_dir_all(home)
        .and_then(|_| std::fs::write(home.join(STOPPED), b""))
        .map_err(|e| format!("cannot write {}: {e}", home.join(STOPPED).display()))?;
    let end = Instant::now() + STOP_WAIT;
    let (rt, mut conn, _) = loop {
        if let Some(found) = attach(home, &["system"], false) {
            break found;
        }
        let pid = read_runtime(home).and_then(|r| r.pid);
        let Some(pid) = pid.filter(|p| is_runtime_process(*p)) else {
            return Ok(Stopped::NotRunning);
        };
        if Instant::now() >= end {
            return Err(format!("the runtime (pid {pid}) runs but does not answer"));
        }
        std::thread::sleep(POLL);
    };
    if let Err(e) = shutdown(&mut conn) {
        // It ended meanwhile (it saw the sentinel as it started).
        drop(conn);
        return match wait_gone(home, &rt, PROBE) {
            Ok(()) => Ok(Stopped::Exited(rt.pid)),
            Err(_) => Err(e),
        };
    }
    drop(conn);
    wait_gone(home, &rt, STOP_WAIT)?;
    Ok(Stopped::Exited(rt.pid))
}

/// The version folders in `root` of releases older than `keep`'s (or
/// this release, when `keep` is not named after a version). Newer folders
/// stay: an older plugin's session may still run beside a newer one, and
/// other names (the bootstrap's dot folders) are not ours to remove.
pub fn old_versions(root: &Path, keep: &Path) -> Vec<PathBuf> {
    let ours = keep
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| parse_version(n).is_some())
        .unwrap_or_else(|| VERSION.to_string());
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_dir())
        .filter(|e| is_older(&e.file_name().to_string_lossy(), &ours))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}

/// Remove the folders of older releases, when this `sonara.exe` runs from
/// a version folder of the runtime root. Returns what was removed and
/// what could not be (a file still in use; the next start tries again).
pub fn remove_old_versions(paths: &Paths) -> (Vec<PathBuf>, Vec<(PathBuf, String)>) {
    let mut removed = Vec::new();
    let mut failed = Vec::new();
    let Some(root) = &paths.runtime_root else {
        return (removed, failed);
    };
    let ours = paths.exe_dir.parent().map(canonical);
    if ours.as_deref() != Some(canonical(root).as_path()) {
        return (removed, failed);
    }
    for dir in old_versions(root, &paths.exe_dir) {
        let mut result = std::fs::remove_dir_all(&dir);
        for _ in 0..10 {
            if result.is_ok() || !dir.exists() {
                break;
            }
            // A runtime that just exited can hold its files a moment.
            std::thread::sleep(Duration::from_millis(200));
            result = std::fs::remove_dir_all(&dir);
        }
        match result {
            Ok(()) => removed.push(dir),
            Err(_) if !dir.exists() => removed.push(dir),
            Err(e) => failed.push((dir, e.to_string())),
        }
    }
    (removed, failed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn tmp() -> PathBuf {
        static N: AtomicU32 = AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!(
            "sonara-cli-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn older_version_folders_are_removed_and_ours_and_temp_folders_stay() {
        let lad = tmp();
        let root = lad.join("Sonara").join("runtime");
        for v in ["0.10.0", "0.11.0", ".staging-1"] {
            std::fs::create_dir_all(root.join(v)).unwrap();
            std::fs::write(root.join(v).join("sonara.exe"), b"x").unwrap();
        }
        let paths = Paths {
            home: lad.join("Sonara"),
            runtime_root: Some(root.clone()),
            exe_dir: root.join("0.11.0"),
        };
        let (removed, failed) = remove_old_versions(&paths);
        assert_eq!(removed, vec![root.join("0.10.0")]);
        assert!(failed.is_empty());
        assert!(root.join("0.11.0").is_dir());
        assert!(root.join(".staging-1").is_dir());
    }

    #[test]
    fn newer_version_folders_and_other_names_are_kept() {
        // An older plugin's `sonara start` must not remove the runtime a
        // newer plugin installed (sessions of both run side by side).
        let lad = tmp();
        let root = lad.join("Sonara").join("runtime");
        for v in ["0.9.9", "0.11.0", "0.12.0", "1.0.0", "notes"] {
            std::fs::create_dir_all(root.join(v)).unwrap();
        }
        let paths = Paths {
            home: lad.join("Sonara"),
            runtime_root: Some(root.clone()),
            exe_dir: root.join("0.11.0"),
        };
        let (removed, failed) = remove_old_versions(&paths);
        assert_eq!(removed, vec![root.join("0.9.9")]);
        assert!(failed.is_empty());
        for v in ["0.11.0", "0.12.0", "1.0.0", "notes"] {
            assert!(root.join(v).is_dir(), "{v} kept");
        }
    }

    #[test]
    fn versions_compare_numerically() {
        assert!(is_older("0.9.0", "0.11.0"));
        assert!(is_older("0.11.0", "0.11.1"));
        assert!(is_older("0.11.9", "1.0.0"));
        assert!(!is_older("0.11.0", "0.11.0"));
        assert!(!is_older("0.12.0", "0.11.0"));
        assert!(!is_older("0.11.0-dev", "0.11.0"), "a suffix is ignored");
        assert_eq!(parse_version("0.11"), None);
        assert_eq!(parse_version("x.1.2"), None);
    }

    #[test]
    fn only_an_older_or_unknown_runtime_is_replaced() {
        // Upgrades go one way: a newer runtime is attached to, never shut
        // down by an older plugin's start.
        assert!(replaces("0.10.0", "0.11.0"));
        assert!(replaces("", "0.11.0"));
        assert!(!replaces("0.11.0", "0.11.0"));
        assert!(!replaces("0.12.0", "0.11.0"));
    }

    #[test]
    fn a_newer_runtime_serves_an_older_plugin() {
        assert!(serves("0.11.0", "0.11.0"));
        assert!(
            !serves("0.11.0", "0.10.0"),
            "this runtime is older than the plugin's"
        );
        assert!(serves("0.11.0", "0.12.0"));
        assert!(!serves("garbage", "0.12.0"));
    }

    #[test]
    fn nothing_is_removed_when_not_running_from_the_runtime_root() {
        let lad = tmp();
        let root = lad.join("Sonara").join("runtime");
        std::fs::create_dir_all(root.join("0.10.0")).unwrap();
        let paths = Paths {
            home: lad.join("Sonara"),
            runtime_root: Some(root.clone()),
            exe_dir: lad.join("target"),
        };
        assert_eq!(remove_old_versions(&paths), (vec![], vec![]));
        assert!(root.join("0.10.0").is_dir());
    }

    /// A runtime of `version` on `home` that is exiting: it answers `hello`,
    /// refuses the rest with `E_BUSY` and is gone after `lasts`.
    fn exiting_runtime(home: &Path, version: &'static str, lasts: Duration) {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let file = home.join(sonara_client::RUNTIME_FILE);
        std::fs::write(&file, json!({"port": port, "token": "t"}).to_string()).unwrap();
        std::thread::spawn(move || {
            std::thread::sleep(lasts);
            let _ = std::fs::remove_file(file);
        });
        std::thread::spawn(move || {
            for s in l.incoming().map_while(Result::ok) {
                std::thread::spawn(move || {
                    let mut out = s.try_clone().unwrap();
                    for line in BufReader::new(s).lines().map_while(Result::ok) {
                        let m: serde_json::Value = serde_json::from_str(&line).unwrap();
                        let r = if m["type"] == "hello" {
                            json!({"id": m["id"], "ok": true, "version": version})
                        } else {
                            json!({"id": m["id"], "ok": false, "error": {"code": "E_BUSY", "message": "this runtime is exiting"}})
                        };
                        let _ = writeln!(out, "{r}");
                    }
                });
            }
        });
    }

    #[test]
    fn a_stop_waits_for_a_runtime_that_is_exiting_already() {
        let home = tmp();
        exiting_runtime(&home, VERSION, Duration::from_millis(900));
        assert_eq!(stop(&home), Ok(Stopped::Exited(None)));
        assert!(!home.join(sonara_client::RUNTIME_FILE).exists());
    }

    #[test]
    fn a_start_does_not_settle_for_a_runtime_that_is_exiting() {
        for version in [VERSION, "0.0.1"] {
            let home = tmp();
            let exes = home.join("bin");
            std::fs::create_dir_all(&exes).unwrap();
            // No program: it is found, and starting it fails.
            std::fs::write(exes.join(RUNTIME_EXE), b"").unwrap();
            exiting_runtime(&home, version, Duration::from_millis(600));
            let e = ensure_running(&home, &exes, &[]).err().unwrap();
            assert!(e.starts_with("cannot start"), "{version}: {e}");
        }
    }

    /// A runtime of release 0.0.1 on `home`: answers `hello` and gives the
    /// types of the requests it got.
    fn old_runtime(home: &Path) -> std::sync::mpsc::Receiver<String> {
        use std::io::{BufRead, BufReader, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        std::fs::write(
            home.join(sonara_client::RUNTIME_FILE),
            json!({"port": port, "token": "t"}).to_string(),
        )
        .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for s in l.incoming().map_while(Result::ok) {
                let mut out = s.try_clone().unwrap();
                for line in BufReader::new(s).lines().map_while(Result::ok) {
                    let m: serde_json::Value = serde_json::from_str(&line).unwrap();
                    let _ = tx.send(m["type"].as_str().unwrap().to_string());
                    let r = json!({"id": m["id"], "ok": true, "version": "0.0.1"});
                    let _ = writeln!(out, "{r}");
                }
            }
        });
        rx
    }

    #[test]
    fn an_upgrade_without_its_sonarad_leaves_the_old_runtime_running() {
        let home = tmp();
        let asked = old_runtime(&home);
        let empty = home.join("runtime").join(VERSION);
        std::fs::create_dir_all(&empty).unwrap();
        let e = ensure_running(&home, &empty, &[]).err().unwrap();
        assert!(e.contains("is missing"), "{e}");
        let asked: Vec<String> = asked.try_iter().collect();
        assert_eq!(asked, vec!["hello"], "no shutdown");
    }

    #[test]
    fn a_start_ended_by_a_stop_is_a_failure_at_once() {
        let home = tmp();
        assert_eq!(start_failure(&home, Some(HOME_HELD)), None);
        assert_eq!(start_failure(&home, Some(0)), None, "another one runs");
        assert!(start_failure(&home, Some(1)).unwrap().contains("code 1"));
        std::fs::write(home.join(STOPPED), b"").unwrap();
        let e = start_failure(&home, Some(0)).unwrap();
        assert!(e.contains("stopped while it started"), "{e}");
    }

    #[test]
    fn stop_without_a_runtime_writes_the_sentinel() {
        let home = tmp();
        assert_eq!(stop(&home).unwrap(), Stopped::NotRunning);
        assert!(home.join(STOPPED).is_file());
    }
}
