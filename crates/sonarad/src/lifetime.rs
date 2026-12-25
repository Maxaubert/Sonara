//! When the process ends (spec section 3, Lifetime).
//!
//! A client is a TCP connection that completed `hello`, or an open SSE event
//! stream; a plain HTTP request only counts as activity. The process exits
//! once it has had no client and nothing being read (a paused item does not
//! count) and no Kokoro model download or load running (`sonarad` passes
//! both as `busy`) for the idle timeout (30 s by default), unless it runs standalone
//! or a client said `keep_alive: true` (sticky until the process ends). An
//! idle takeover or Ctrl+C end it at once. Requests already received when the
//! exit is decided are answered (`E_BUSY`) before the process ends (#247).
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;

pub const DEFAULT_IDLE_EXIT: Duration = Duration::from_secs(30);

/// Why the process is ending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitReason {
    Idle,
    Takeover,
    Signal,
    /// Sonara was stopped while this runtime started.
    Stopped,
}

pub struct Lifetime {
    clients: AtomicUsize,
    keep_alive: AtomicBool,
    standalone: bool,
    idle_exit: Duration,
    last_active: Mutex<Instant>,
    exit: watch::Sender<Option<ExitReason>>,
    /// HTTP requests received and not answered yet (`RequestGuard`).
    requests: AtomicUsize,
}

/// Counts one client while it lives.
pub struct ClientGuard(Arc<Lifetime>);

impl Drop for ClientGuard {
    fn drop(&mut self) {
        self.0.clients.fetch_sub(1, Ordering::SeqCst);
        self.0.touch();
    }
}

/// Counts one HTTP request until its reply is ready.
pub struct RequestGuard(Arc<Lifetime>);

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.0.requests.fetch_sub(1, Ordering::SeqCst);
    }
}

impl Lifetime {
    pub fn new(idle_exit: Duration, standalone: bool) -> Arc<Self> {
        let (exit, _) = watch::channel(None);
        Arc::new(Lifetime {
            clients: AtomicUsize::new(0),
            keep_alive: AtomicBool::new(false),
            standalone,
            idle_exit,
            last_active: Mutex::new(Instant::now()),
            exit,
            requests: AtomicUsize::new(0),
        })
    }

    pub fn client(self: &Arc<Self>) -> ClientGuard {
        self.clients.fetch_add(1, Ordering::SeqCst);
        self.touch();
        ClientGuard(self.clone())
    }

    /// Count a request (or a new connection, until its first reply) as
    /// pending, so the exit waits for its answer (`requests_done`).
    pub fn request(self: &Arc<Self>) -> RequestGuard {
        self.requests.fetch_add(1, Ordering::SeqCst);
        RequestGuard(self.clone())
    }

    /// Resolves once no request is pending, or after `limit`.
    pub async fn requests_done(&self, limit: Duration) {
        let end = tokio::time::Instant::now() + limit;
        while self.requests.load(Ordering::SeqCst) > 0 && tokio::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    pub fn clients(&self) -> usize {
        self.clients.load(Ordering::SeqCst)
    }

    pub fn set_keep_alive(&self) {
        self.keep_alive.store(true, Ordering::SeqCst);
    }

    /// Restart the idle countdown.
    pub fn touch(&self) {
        *self.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    /// True when the idle exit is off for good: neither is ever undone.
    fn never_idle_exits(&self) -> bool {
        self.standalone || self.keep_alive.load(Ordering::SeqCst)
    }

    /// True when the idle countdown may run at all.
    pub fn may_idle_exit(&self) -> bool {
        !self.never_idle_exits() && self.clients() == 0
    }

    /// True when the countdown ran out (call only when `may_idle_exit`).
    pub fn idle_expired(&self) -> bool {
        self.last_active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
            >= self.idle_exit
    }

    /// Ask the process to end; the first reason wins.
    pub fn request_exit(&self, why: ExitReason) {
        self.exit.send_if_modified(|r| {
            if r.is_none() {
                *r = Some(why);
                true
            } else {
                false
            }
        });
    }

    pub fn exit_requested(&self) -> Option<ExitReason> {
        *self.exit.borrow()
    }

    /// Resolves once an exit was requested.
    pub async fn wait_exit(&self) -> ExitReason {
        let mut rx = self.exit.subscribe();
        loop {
            if let Some(r) = *rx.borrow_and_update() {
                return r;
            }
            if rx.changed().await.is_err() {
                return ExitReason::Signal;
            }
        }
    }
}

/// Check the idle rule every `tick`. `busy` says whether the reader is
/// reading or the engine fetching its model right now (that restarts the
/// countdown). Once the countdown ran out, `retire` makes the final decision
/// atomically with the requests that start speech (`Server::retire_if_idle`):
/// the exit is requested only when it says yes. Returns also when the idle
/// exit is off for good (standalone, `keep_alive`).
pub async fn monitor<F, G>(life: Arc<Lifetime>, tick: Duration, busy: F, retire: G)
where
    F: Fn() -> bool + Send + Sync + Clone + 'static,
    G: Fn() -> bool + Send + Sync + Clone + 'static,
{
    let mut interval = tokio::time::interval(tick);
    loop {
        interval.tick().await;
        if life.exit_requested().is_some() {
            return;
        }
        if life.never_idle_exits() {
            return;
        }
        if !life.may_idle_exit() {
            life.touch();
            continue;
        }
        let b = busy.clone();
        if tokio::task::spawn_blocking(b).await.unwrap_or(false) {
            life.touch();
            continue;
        }
        if life.idle_expired() {
            let r = retire.clone();
            if tokio::task::spawn_blocking(r).await.unwrap_or(false) {
                life.request_exit(ExitReason::Idle);
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_monitor_exits_only_when_retire_agrees() {
        let life = Lifetime::new(Duration::ZERO, false);
        let agree = Arc::new(AtomicBool::new(false));
        let a = agree.clone();
        let task = tokio::spawn(monitor(
            life.clone(),
            Duration::from_millis(10),
            || false,
            move || a.load(Ordering::SeqCst),
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(life.exit_requested(), None, "retire said no");
        agree.store(true, Ordering::SeqCst);
        let why = tokio::time::timeout(Duration::from_secs(5), life.wait_exit())
            .await
            .unwrap();
        assert_eq!(why, ExitReason::Idle);
        task.await.unwrap();
    }

    #[test]
    fn a_client_or_keep_alive_blocks_the_idle_exit() {
        let life = Lifetime::new(Duration::ZERO, false);
        assert!(life.may_idle_exit());
        let guard = life.client();
        assert!(!life.may_idle_exit());
        drop(guard);
        assert!(life.may_idle_exit());
        life.set_keep_alive();
        assert!(!life.may_idle_exit());
    }

    #[test]
    fn standalone_never_idles_out() {
        let life = Lifetime::new(Duration::ZERO, true);
        assert!(!life.may_idle_exit());
    }

    #[tokio::test]
    async fn the_monitor_ends_once_an_idle_exit_can_never_happen() {
        let kept = Lifetime::new(Duration::ZERO, false);
        kept.set_keep_alive();
        for life in [Lifetime::new(Duration::ZERO, true), kept] {
            let done = monitor(life.clone(), Duration::from_millis(10), || false, || true);
            tokio::time::timeout(Duration::from_secs(5), done)
                .await
                .expect("the monitor kept ticking");
            assert_eq!(life.exit_requested(), None);
        }
    }

    #[test]
    fn the_first_exit_reason_wins() {
        let life = Lifetime::new(DEFAULT_IDLE_EXIT, false);
        life.request_exit(ExitReason::Takeover);
        life.request_exit(ExitReason::Idle);
        assert_eq!(life.exit_requested(), Some(ExitReason::Takeover));
    }

    #[tokio::test]
    async fn the_exit_waits_for_pending_requests() {
        let life = Lifetime::new(DEFAULT_IDLE_EXIT, false);
        life.requests_done(Duration::from_secs(5)).await;
        let guard = life.request();
        let started = tokio::time::Instant::now();
        life.requests_done(Duration::from_millis(100)).await;
        assert!(started.elapsed() >= Duration::from_millis(100), "it waited");
        let l = life.clone();
        let waiter = tokio::spawn(async move { l.requests_done(Duration::from_secs(5)).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(guard);
        tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("done once the request was answered")
            .unwrap();
    }

    #[tokio::test]
    async fn the_monitor_exits_once_idle_and_waits_while_busy() {
        let life = Lifetime::new(Duration::from_millis(50), false);
        let busy = Arc::new(AtomicBool::new(true));
        let b = busy.clone();
        let task = tokio::spawn(monitor(
            life.clone(),
            Duration::from_millis(10),
            move || b.load(Ordering::SeqCst),
            || true,
        ));
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(life.exit_requested(), None, "busy keeps it alive");
        busy.store(false, Ordering::SeqCst);
        let why = tokio::time::timeout(Duration::from_secs(5), life.wait_exit())
            .await
            .unwrap();
        assert_eq!(why, ExitReason::Idle);
        task.await.unwrap();
    }
}
