//! Remote sessions (protocol 1.19): agents that run on another computer and
//! are used from this one, over ssh (a terminal with remote tabs).
//!
//! Their hooks reach the Sonara of the computer they run on, so it, and not
//! this one, made the sound. For each computer in the setting `remote_hosts`
//! this runtime keeps one `ssh <host> <relay>` running. The relay (`sonara
//! relay`, started through `relay.cmd` or `relay.sh`, which the other
//! runtime writes into its home) attaches there as the viewer
//! (`crate::relay`) and prints the session messages, one JSON object per
//! line. They are carried out here like those of a local hook: this
//! computer's voice, settings and hotkeys apply.
//!
//! - ssh does the login: no port is opened, and neither runtime's token
//!   leaves its computer.
//! - Only session messages are taken (`relay::RELAYED`), so the other
//!   computer cannot change a setting here.
//! - A link that ends is started again after a pause. Meanwhile the other
//!   computer reads its sessions itself.
use crate::protocol::{Server, Session};
use crate::relay::RELAYED;
use crate::tcp::MAX_LINE;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

/// The setting: the other computers' ssh names.
pub const HOSTS_KEY: &str = "remote_hosts";
/// The read-only setting: how each link does.
pub const STATUS_KEY: &str = "remote_status";
/// The most computers.
pub const HOSTS_MAX: usize = 8;

/// The ssh program, when it is not the system's (a test's stand-in).
const SSH_VAR: &str = "SONARA_SSH";

/// The acknowledgement goes out at least this often: `sonara relay` ends
/// when it hears nothing for a while, so a dead link is noticed there too.
const HEARTBEAT: Duration = Duration::from_secs(10);
/// The pause before a link is started again: it doubles up to the last.
const RETRY_FIRST: Duration = Duration::from_secs(2);
const RETRY_LAST: Duration = Duration::from_secs(60);
/// A link that lasted this long starts over with the short pause.
const RETRY_RESET: Duration = Duration::from_secs(60);

/// The relay's file in the home of the other runtime.
pub const RELAY_FILE: &str = if cfg!(windows) {
    "relay.cmd"
} else {
    "relay.sh"
};

/// How the relay is started on Windows, then on macOS. `cmd /c` works under
/// both login shells of Windows' sshd (cmd and PowerShell); cmd expands the
/// variable.
const COMMANDS: [&str; 2] = [
    r#"cmd /c "%LOCALAPPDATA%\Sonara\relay.cmd""#,
    r#"/bin/sh "$HOME/Library/Application Support/Sonara/relay.sh""#,
];

/// Whether `host` is a plain ssh name (`name`, `user@name`): never an ssh
/// option, and nothing a shell reads.
pub fn valid_host(host: &str) -> bool {
    let plain = |c: char| c.is_ascii_alphanumeric() || "._-@".contains(c);
    (1..=253).contains(&host.len())
        && host.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && host.chars().all(|c| plain(c) || c == '_')
}

/// Write the file that starts `sonara relay` of this release into `home`.
pub fn write_relay_file(home: &Path, exe_dir: &Path) -> std::io::Result<()> {
    let cli = exe_dir.join(format!("sonara{}", std::env::consts::EXE_SUFFIX));
    if !cli.is_file() {
        return Ok(());
    }
    let text = relay_file_text(home, &cli);
    let path = home.join(RELAY_FILE);
    if std::fs::read_to_string(&path).is_ok_and(|t| t == text) {
        return Ok(());
    }
    std::fs::write(path, text)
}

/// Relative to the file where it can be: the user's name in the path need
/// not be plain ASCII then.
fn relay_file_text(home: &Path, cli: &Path) -> String {
    let inside = cli.strip_prefix(home).ok();
    if cfg!(windows) {
        let exe = match inside {
            Some(p) => format!("%~dp0{}", p.display()),
            None => cli.display().to_string().replace('%', "%%"),
        };
        format!("@\"{exe}\" relay\r\n")
    } else {
        let exe = match inside {
            Some(p) => format!("\"${{0%/*}}\"/{}", sh_quoted(p)),
            None => sh_quoted(cli),
        };
        format!("exec {exe} relay\n")
    }
}

fn sh_quoted(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

/// The ssh program: the system's own, so nothing earlier on PATH runs.
fn ssh_program() -> PathBuf {
    if let Some(p) = std::env::var_os(SSH_VAR).filter(|p| !p.is_empty()) {
        return p.into();
    }
    let system = if cfg!(windows) {
        std::env::var_os("SystemRoot").map(|r| PathBuf::from(r).join(r"System32\OpenSSH\ssh.exe"))
    } else {
        Some("/usr/bin/ssh".into())
    };
    system
        .filter(|p| p.is_file())
        .unwrap_or_else(|| "ssh".into())
}

fn ssh(host: &str, command: &str) -> Command {
    let mut c = Command::new(ssh_program());
    // Never a question (a password, an unknown host key), no forwarding of
    // the user's ssh config, and an end when the other side is silent.
    for o in [
        "BatchMode=yes",
        "ConnectTimeout=10",
        "ServerAliveInterval=10",
        "ServerAliveCountMax=3",
        "ClearAllForwardings=yes",
        "ForwardAgent=no",
        "ForwardX11=no",
        "PermitLocalCommand=no",
    ] {
        c.args(["-o", o]);
    }
    c.args(["-T", "--", host, command])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        c.creation_flags(CREATE_NO_WINDOW);
    }
    c
}

/// How a link does.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Status {
    Connecting,
    /// Connected; Sonara does not run there now.
    Waiting,
    Connected,
    Failed(String),
}

impl Status {
    fn json(&self, host: &str) -> Value {
        let (status, message) = match self {
            Status::Connecting => ("connecting", None),
            Status::Waiting => ("waiting", Some("Sonara is not running there")),
            Status::Connected => ("connected", None),
            Status::Failed(m) => ("failed", Some(m.as_str())),
        };
        json!({"host": host, "status": status, "message": message})
    }
}

/// What a link shares with the thread that runs it.
struct Shared {
    host: String,
    stop: AtomicBool,
    child: Mutex<Option<Child>>,
    status: Mutex<Status>,
}

impl Shared {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    fn set(&self, s: Status) {
        *self.status.lock().unwrap_or_else(|p| p.into_inner()) = s;
    }

    fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn end(&self) {
        self.stop.store(true, Ordering::SeqCst);
        self.kill();
    }

    fn kill(&self) -> Option<i32> {
        let mut c = self
            .child
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()?;
        // One that ended by itself keeps its exit code.
        if let Ok(Some(s)) = c.try_wait() {
            return s.code();
        }
        let _ = c.kill();
        let _ = c.wait();
        None
    }
}

/// The links to the computers in `remote_hosts`.
pub struct Remotes {
    server: Weak<Server>,
    links: Mutex<Vec<Arc<Shared>>>,
}

impl Remotes {
    pub fn new(server: Weak<Server>) -> Remotes {
        Remotes {
            server,
            links: Mutex::default(),
        }
    }

    fn links(&self) -> std::sync::MutexGuard<'_, Vec<Arc<Shared>>> {
        self.links.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Keep a link to each of `hosts` and to no other computer.
    pub fn set_hosts(&self, hosts: &[String]) {
        let mut links = self.links();
        links.retain(|l| {
            let keep = hosts.contains(&l.host);
            if !keep {
                l.end();
            }
            keep
        });
        for host in hosts {
            if links.iter().any(|l| &l.host == host) {
                continue;
            }
            let shared = Arc::new(Shared {
                host: host.clone(),
                stop: AtomicBool::new(false),
                child: Mutex::new(None),
                status: Mutex::new(Status::Connecting),
            });
            let (s, server) = (shared.clone(), self.server.clone());
            let run = std::thread::Builder::new()
                .name("sonarad-remote".into())
                .spawn(move || run(&s, &server));
            if run.is_ok() {
                links.push(shared);
            }
        }
    }

    /// `get remote_status`.
    pub fn status(&self) -> Value {
        self.links()
            .iter()
            .map(|l| l.status().json(&l.host))
            .collect()
    }

    /// End every link (the process exits).
    pub fn stop(&self) {
        self.set_hosts(&[]);
    }
}

/// The hosts in a validated `remote_hosts` value.
pub fn hosts_of(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(|h| h.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// Keep one link up until it is stopped or the runtime is gone.
fn run(l: &Arc<Shared>, server: &Weak<Server>) {
    let mut seen = Seen::default();
    let mut retry = RETRY_FIRST;
    // The command that worked last goes first.
    let mut first = 0;
    while !l.stopped() {
        let started = Instant::now();
        let mut why = String::new();
        for i in [first, 1 - first] {
            let end = connect(l, server, COMMANDS[i], &mut seen);
            if l.stopped() || server.strong_count() == 0 {
                return;
            }
            why = end.why;
            if end.spoke {
                first = i;
            }
            // ssh itself failed, or the relay ran: the other command is no
            // better.
            if end.spoke || end.ssh_failed {
                break;
            }
        }
        if l.status() != Status::Failed(why.clone()) {
            note(server, &format!("remote {}: {why}", l.host));
        }
        l.set(Status::Failed(why));
        if started.elapsed() >= RETRY_RESET {
            retry = RETRY_FIRST;
        }
        let until = Instant::now() + retry;
        retry = (retry * 2).min(RETRY_LAST);
        while Instant::now() < until {
            if l.stopped() || server.strong_count() == 0 {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

fn note(server: &Weak<Server>, line: &str) {
    if let Some(s) = server.upgrade() {
        s.log_line(line);
    }
}

struct End {
    /// The relay said something: the command is the right one.
    spoke: bool,
    /// ssh could not connect or log in (its exit code 255).
    ssh_failed: bool,
    why: String,
}

/// Run one ssh until it ends.
fn connect(l: &Arc<Shared>, server: &Weak<Server>, command: &str, seen: &mut Seen) -> End {
    let mut end = End {
        spoke: false,
        ssh_failed: false,
        why: String::new(),
    };
    let mut child = match ssh(&l.host, command).spawn() {
        Ok(c) => c,
        Err(e) => {
            end.ssh_failed = true;
            end.why = format!("cannot start ssh: {e}");
            return end;
        }
    };
    let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
    *l.child.lock().unwrap_or_else(|p| p.into_inner()) = Some(child);
    // Stopped while ssh started: nobody else ends this one.
    if l.stopped() {
        l.kill();
        return end;
    }
    let (say, said) = mpsc::channel();
    std::thread::spawn(move || say.send(stderr.map(last_line).unwrap_or_default()));
    let acks = stdin.map(|i| heartbeat(i, l.clone()));
    if let Some(out) = stdout {
        let mut out = BufReader::new(out);
        // Keeps this runtime up, and its hotkeys on, while the link is.
        let mut hold = None;
        while let Some(line) = read_line(&mut out) {
            // A login script may print something of its own first.
            let Ok(Value::Object(m)) = serde_json::from_slice::<Value>(&line) else {
                continue;
            };
            let Some(s) = server.upgrade() else { break };
            match m.get("event").and_then(Value::as_str) {
                Some("relay_waiting") => l.set(Status::Waiting),
                Some("relay_attached") => {
                    if hold.is_none() {
                        hold = s.hold_remote();
                    }
                    if hold.is_none() {
                        break;
                    }
                    seen.attached(&s, &m);
                    l.set(Status::Connected);
                    s.log_line(&format!("remote {}: its sessions are read here", l.host));
                }
                Some("relay_refused") => {
                    end.why = text(&m, "message");
                }
                Some("relay") => {
                    let Some(seq) = seen.message(&s, &m) else {
                        break;
                    };
                    if let Some(a) = &acks {
                        let _ = a.send(seq);
                    }
                }
                _ => continue,
            }
            end.spoke = true;
        }
    }
    drop(acks);
    // The exit code arrives a moment after the end of its output.
    let until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < until && !exited(l) {
        std::thread::sleep(Duration::from_millis(20));
    }
    let code = l.kill();
    end.ssh_failed = code == Some(255) && !end.spoke;
    // Not `join`: a program ssh started (a proxy) may hold its error output.
    let said = said
        .recv_timeout(Duration::from_secs(1))
        .unwrap_or_default();
    if end.why.is_empty() {
        end.why = if end.spoke {
            "the connection ended".into()
        } else if end.ssh_failed && !said.is_empty() {
            said
        } else {
            "Sonara there is not installed, or older than 0.41.0".into()
        };
    }
    end
}

fn exited(l: &Shared) -> bool {
    let mut c = l.child.lock().unwrap_or_else(|p| p.into_inner());
    c.as_mut().is_none_or(|c| !matches!(c.try_wait(), Ok(None)))
}

fn text(m: &Map<String, Value>, key: &str) -> String {
    let t = m.get(key).and_then(Value::as_str).unwrap_or("");
    t.chars().filter(|c| !c.is_control()).take(200).collect()
}

/// The next line without its end; `None` at the end of the output or for a
/// line longer than the protocol allows.
fn read_line(r: &mut impl BufRead) -> Option<Vec<u8>> {
    let mut line = Vec::new();
    // An event wraps a message of up to `MAX_LINE`.
    let limit = MAX_LINE as u64 + 1024;
    match r.take(limit).read_until(b'\n', &mut line) {
        Ok(n) if n > 0 && line.last() == Some(&b'\n') => Some(line),
        _ => None,
    }
}

/// The last line ssh wrote to its error output, at most 200 characters.
fn last_line(mut r: impl Read) -> String {
    let mut tail = Vec::new();
    let mut buf = [0u8; 1024];
    while let Ok(n) = r.read(&mut buf) {
        if n == 0 {
            break;
        }
        tail.extend_from_slice(&buf[..n]);
        let extra = tail.len().saturating_sub(4096);
        tail.drain(..extra);
    }
    String::from_utf8_lossy(&tail)
        .lines()
        .map(|l| l.trim().trim_start_matches("** ").trim())
        .rfind(|l| !l.is_empty())
        .map(|l| l.chars().filter(|c| !c.is_control()).take(200).collect())
        .unwrap_or_default()
}

/// Writes the acknowledgements: the newest at once, and again as the
/// heartbeat. It ends, closing the relay's input, when the sender goes or
/// the link is stopped.
fn heartbeat(mut to: ChildStdin, l: Arc<Shared>) -> mpsc::Sender<u64> {
    let (tx, rx) = mpsc::channel::<u64>();
    std::thread::spawn(move || {
        let mut seq = 0;
        let mut wrote = Instant::now();
        loop {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(s) => seq = rx.try_iter().last().unwrap_or(s),
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) if l.stopped() => return,
                Err(RecvTimeoutError::Timeout) if wrote.elapsed() < HEARTBEAT => continue,
                Err(RecvTimeoutError::Timeout) => {}
            }
            wrote = Instant::now();
            let line = format!("{}\n", json!({"ack": seq}));
            if to.write_all(line.as_bytes()).is_err() || to.flush().is_err() {
                return;
            }
        }
    });
    tx
}

/// What this runtime has of one computer's sessions, kept over a link that
/// ends and starts again.
#[derive(Default)]
struct Seen {
    /// The other runtime's process; `seq` starts again with it.
    run: String,
    seq: u64,
    /// Sessions with a turn that has not ended.
    turns: BTreeSet<String>,
}

impl Seen {
    /// Attached (again). A turn that ended while the link was down was read
    /// there: what is held of it here goes.
    fn attached(&mut self, s: &Server, m: &Map<String, Value>) {
        let run = m.get("run").and_then(Value::as_str).unwrap_or("");
        let open: BTreeSet<&str> = m
            .get("open")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let same = run == self.run;
        self.turns.retain(|c| {
            let keep = same && open.contains(c.as_str());
            if !keep {
                s.forget_remote(c);
            }
            keep
        });
        if !same {
            self.run = run.to_string();
            self.seq = 0;
        }
    }

    /// Carry out one relayed message; the `seq` to acknowledge, or `None`
    /// when this runtime is exiting.
    fn message(&mut self, s: &Server, m: &Map<String, Value>) -> Option<u64> {
        let seq = m.get("seq").and_then(Value::as_u64).unwrap_or(0);
        let Some(Value::Object(msg)) = m.get("message") else {
            return Some(self.seq);
        };
        let kind = msg.get("type").and_then(Value::as_str).unwrap_or("");
        // Handled before the link was started again.
        let known = seq != 0 && seq <= self.seq;
        if !known && RELAYED.contains(&kind) {
            if !s.remote_message(msg) {
                return None;
            }
            if let Some(c) = msg.get("channel").and_then(Value::as_str) {
                match kind {
                    "turn_start" => drop(self.turns.insert(c.to_string())),
                    "turn_end" | "channel_close" => drop(self.turns.remove(c)),
                    _ => {}
                }
            }
        }
        self.seq = self.seq.max(seq);
        Some(self.seq)
    }
}

/// What keeps this runtime up and its hotkeys on while a link is.
pub struct Hold {
    _client: crate::lifetime::ClientGuard,
    _system: Option<crate::system_ext::SystemHold>,
}

impl Server {
    /// The links to other computers, for this running server.
    pub fn start_remotes(self: &Arc<Self>) {
        let r = Remotes::new(Arc::downgrade(self));
        r.set_hosts(&hosts_of(&self.store().value(HOSTS_KEY)));
        self.attach_remotes(r);
    }

    /// Take part as a client that reads sessions, as a hook does.
    fn hold_remote(&self) -> Option<Hold> {
        self.enable_for_remote().ok()?;
        Some(Hold {
            _client: self.lifetime().client(),
            _system: self.hold_system(),
        })
    }

    /// Carry out one session message of another computer. False when this
    /// runtime is exiting; a message it refuses is dropped.
    fn remote_message(&self, msg: &Map<String, Value>) -> bool {
        self.lifetime().touch();
        let out = self.handle(&mut Session::remote(), &Value::Object(msg.clone()));
        out.code != Some(crate::wire::Code::Busy)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_ssh_name_is_never_an_option_or_shell_text() {
        for ok in ["mac", "study-pc", "me@10.0.0.2", "a.b_c", "_x"] {
            assert!(valid_host(ok), "{ok}");
        }
        for bad in [
            "",
            "-oProxyCommand=x",
            "a b",
            "a;b",
            "a$b",
            "a\"b",
            "@a",
            ".a",
            "a\n",
            "[::1]",
        ] {
            assert!(!valid_host(bad), "{bad}");
        }
        assert!(!valid_host(&"a".repeat(254)));
    }

    #[test]
    fn the_host_and_the_command_are_the_last_arguments_after_the_options() {
        let c = ssh("mac", "run it");
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy()).collect();
        assert_eq!(args[args.len() - 4..], ["-T", "--", "mac", "run it"]);
        assert!(args.iter().any(|a| a == "BatchMode=yes"));
    }

    #[test]
    fn the_relay_file_names_the_command_next_to_the_runtime() {
        let home = Path::new("home");
        let cli = home.join("runtime").join("1.2.3").join("sonara");
        let inside = relay_file_text(home, &cli);
        let outside = relay_file_text(Path::new("other"), &cli);
        if cfg!(windows) {
            assert_eq!(inside, "@\"%~dp0runtime\\1.2.3\\sonara\" relay\r\n");
            assert_eq!(outside, "@\"home\\runtime\\1.2.3\\sonara\" relay\r\n");
        } else {
            assert_eq!(inside, "exec \"${0%/*}\"/'runtime/1.2.3/sonara' relay\n");
            assert_eq!(outside, "exec 'home/runtime/1.2.3/sonara' relay\n");
        }
    }

    #[test]
    fn a_line_over_the_limit_or_without_an_end_ends_the_link() {
        let mut ok: &[u8] = b"{}\nx";
        assert_eq!(read_line(&mut ok).unwrap(), b"{}\n");
        assert!(read_line(&mut ok).is_none());
        let long = vec![b'x'; MAX_LINE + 5000];
        assert!(read_line(&mut long.as_slice()).is_none());
    }

    #[test]
    fn the_reason_is_the_last_thing_ssh_said() {
        let said = b"** WARNING: old\r\nme@mac: Permission denied (publickey).\r\n\r\n";
        assert_eq!(
            last_line(&said[..]),
            "me@mac: Permission denied (publickey)."
        );
    }
}
