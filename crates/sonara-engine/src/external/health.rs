//! Health of one external engine (spec 8.1, 8.2): the circuit breaker for
//! transient failures, the blocked state for failures the user must fix,
//! and the once-per-episode cue. The clock is injected, so tests move time.
use super::error::ExtError;
use super::hold;
use crate::Reason;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// The breaker opens for this long first, doubling up to `BREAKER_MAX`.
pub const BREAKER_FIRST: Duration = Duration::from_secs(30);
pub const BREAKER_MAX: Duration = Duration::from_secs(300);
/// A `quota` failure blocks this long, then one chunk probes.
pub const QUOTA_BLOCK: Duration = Duration::from_secs(600);
/// A `quota` failure's own `Retry-After` (Gemini's `retryDelay`) is kept
/// up to this long (#235).
pub const QUOTA_MAX: Duration = Duration::from_secs(24 * 3600);

/// A failure the user must fix (or that waits for its time).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Blocked {
    pub reason: Reason,
    pub message: String,
    /// `quota`: blocked until then.
    pub until: Option<Instant>,
    /// The voice that failed: only it is blocked (`bad_voice`, and
    /// `bad_config`, which may be about the voice: a provider without a
    /// fetched voice list cannot tell, so another voice may try).
    pub voice: Option<String>,
}

impl Blocked {
    /// A `bad_voice` block of another voice than `voice`.
    fn is_about_other(&self, voice: &str) -> bool {
        self.reason == Reason::BadVoice && self.voice.as_deref().is_some_and(|v| v != voice)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Transient {
    reason: Reason,
    message: String,
}

struct State {
    consecutive: u32,
    open_until: Option<Instant>,
    next_open: Duration,
    last_transient: Option<Transient>,
    blocked: Option<Blocked>,
    cue_said: bool,
    /// Something failed since the last success (a recovery is told).
    troubled: bool,
    /// The voice in use: the one picked or last read with (empty: none
    /// yet). A `bad_voice` block of another one is not what `view` reports.
    last_voice: String,
}

impl State {
    /// A chunk for `voice`. A preview only tries a voice, so it does not
    /// change which one is in use (nor does `External::test`).
    fn reads_with(&mut self, voice: &str) {
        if hold::scope() != hold::Scope::Explicit {
            self.last_voice = voice.to_string();
        }
    }
}

/// What `status` reports (spec 8.4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    Healthy,
    /// Breaker open or a quota block: it will try again by itself.
    Waiting {
        reason: Reason,
        message: String,
    },
    /// The user must change something.
    Blocked {
        reason: Reason,
        message: String,
    },
}

pub struct Health {
    clock: Clock,
    state: Mutex<State>,
}

impl Health {
    pub fn new(clock: Clock) -> Health {
        Health {
            clock,
            state: Mutex::new(State {
                consecutive: 0,
                open_until: None,
                next_open: BREAKER_FIRST,
                last_transient: None,
                blocked: None,
                cue_said: false,
                troubled: false,
                last_voice: String::new(),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn now(&self) -> Instant {
        (self.clock)()
    }

    /// The voice that reads from now on.
    pub fn voice_in_use(&self, voice: &str) {
        self.lock().last_voice = voice.to_string();
    }

    /// Why a chunk for `voice` must not go to the network now, if so.
    pub fn skip(&self, voice: &str) -> Option<(Reason, String)> {
        let now = self.now();
        let mut s = self.lock();
        s.reads_with(voice);
        if let Some(b) = &s.blocked {
            let expired = b.until.is_some_and(|t| now >= t);
            let other_voice = b.voice.as_deref().is_some_and(|v| v != voice);
            if expired {
                // The probe: let this chunk through.
                s.blocked = None;
            } else if !other_voice {
                return Some((b.reason, b.message.clone()));
            }
        }
        match (s.open_until, &s.last_transient) {
            (Some(t), Some(tr)) if now < t => Some((tr.reason, tr.message.clone())),
            _ => None,
        }
    }

    /// Count a failure of a request for `voice`.
    pub fn record_failure(&self, e: &ExtError, voice: &str) {
        let now = self.now();
        let mut s = self.lock();
        s.troubled = true;
        if e.reason.is_transient() {
            s.consecutive += 1;
            s.last_transient = Some(Transient {
                reason: e.reason,
                message: e.message.clone(),
            });
            if s.consecutive >= 2 {
                let open = s.next_open;
                s.open_until = Some(now + open);
                s.next_open = (open * 2).min(BREAKER_MAX);
            }
            // A wait the provider asked for (`Retry-After`, Gemini's
            // `retryDelay`) longer than the one retry: nothing is sent
            // before it ends, from the first failure on (#235).
            if let Some(d) = e.retry_after.filter(|d| *d > super::RETRY_AFTER_MAX) {
                let until = now + d.min(BREAKER_MAX);
                s.open_until = Some(s.open_until.map_or(until, |t| t.max(until)));
            }
            return;
        }
        let about_voice = matches!(e.reason, Reason::BadVoice | Reason::BadConfig);
        // A refused preview does not hide that the voice in use is blocked.
        if about_voice
            && voice != s.last_voice
            && s.blocked
                .as_ref()
                .is_some_and(|b| b.voice.as_ref() == Some(&s.last_voice))
        {
            return;
        }
        // A quota block lasts its own Retry-After when that is longer.
        let quota_wait = e
            .retry_after
            .map_or(QUOTA_BLOCK, |d| d.min(QUOTA_MAX).max(QUOTA_BLOCK));
        s.blocked = Some(Blocked {
            reason: e.reason,
            message: e.message.clone(),
            until: (e.reason == Reason::Quota).then(|| now + quota_wait),
            voice: about_voice.then(|| voice.to_string()),
        });
    }

    /// Block without a request (a missing key found before sending).
    pub fn block(&self, reason: Reason, message: String) {
        let mut s = self.lock();
        s.troubled = true;
        s.blocked = Some(Blocked {
            reason,
            message,
            until: None,
            voice: None,
        });
    }

    /// A request for `voice` succeeded: close the breaker, clear any block,
    /// and allow a cue for the next episode. A `bad_voice` block of another
    /// voice stays, with its episode (review 2026-10-16 #36). True when the
    /// engine was not healthy and now is (a recovery worth a log line).
    pub fn record_success(&self, voice: &str) -> bool {
        self.succeed(Some(voice))
    }

    /// The user changed something (a key, the profile) or a test passed:
    /// forget every failure.
    pub fn clear(&self) {
        self.succeed(None);
    }

    fn succeed(&self, voice: Option<&str>) -> bool {
        let mut s = self.lock();
        let kept = voice.is_some_and(|v| s.blocked.as_ref().is_some_and(|b| b.is_about_other(v)));
        let was = std::mem::replace(&mut s.troubled, kept);
        s.consecutive = 0;
        s.open_until = None;
        s.next_open = BREAKER_FIRST;
        s.last_transient = None;
        if !kept {
            s.blocked = None;
            s.cue_said = false;
        }
        was && !kept
    }

    /// Clear a `no_key` or `auth` block (a new key).
    pub fn clear_key_block(&self) {
        let mut s = self.lock();
        if s.blocked
            .as_ref()
            .is_some_and(|b| matches!(b.reason, Reason::NoKey | Reason::Auth))
        {
            s.blocked = None;
            s.cue_said = false;
        }
    }

    /// The blocked state now, if any.
    pub fn blocked(&self) -> Option<Blocked> {
        self.lock().blocked.clone()
    }

    /// True once per episode: the first fallback after a success (or a
    /// clear) speaks the cue, later ones do not.
    pub fn take_cue(&self) -> bool {
        let mut s = self.lock();
        !std::mem::replace(&mut s.cue_said, true)
    }

    /// Whether this episode's cue is still to come (its first fallback).
    pub fn cue_pending(&self) -> bool {
        !self.lock().cue_said
    }

    /// The state to report. A `bad_voice` block of a voice that is no
    /// longer the one asked for is left out: the voice in use works.
    pub fn view(&self) -> View {
        let now = self.now();
        let s = self.lock();
        if let Some(b) = s
            .blocked
            .as_ref()
            .filter(|b| s.last_voice.is_empty() || !b.is_about_other(&s.last_voice))
        {
            if b.until.is_none_or(|t| now < t) {
                return if b.reason == Reason::Quota {
                    View::Waiting {
                        reason: b.reason,
                        message: b.message.clone(),
                    }
                } else {
                    View::Blocked {
                        reason: b.reason,
                        message: b.message.clone(),
                    }
                };
            }
        }
        match (s.open_until, &s.last_transient) {
            (Some(t), Some(tr)) if now < t => View::Waiting {
                reason: tr.reason,
                message: tr.message.clone(),
            },
            _ => View::Healthy,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestClock(Mutex<Instant>);

    fn rig() -> (Health, Arc<TestClock>) {
        let c = Arc::new(TestClock(Mutex::new(Instant::now())));
        let c2 = c.clone();
        (Health::new(Arc::new(move || *c2.0.lock().unwrap())), c)
    }

    impl TestClock {
        fn advance(&self, d: Duration) {
            *self.0.lock().unwrap() += d;
        }
    }

    fn fail(r: Reason) -> ExtError {
        ExtError::new(r, format!("{r} happened"))
    }

    #[test]
    fn two_transient_failures_open_the_breaker() {
        let (h, _) = rig();
        h.record_failure(&fail(Reason::Network), "v");
        assert_eq!(h.skip("v"), None, "one failure alone does not open it");
        assert_eq!(h.view(), View::Healthy);
        h.record_failure(&fail(Reason::Timeout), "v");
        assert_eq!(
            h.skip("v").map(|s| s.0),
            Some(Reason::Timeout),
            "two in a row open it"
        );
        assert!(matches!(
            h.view(),
            View::Waiting {
                reason: Reason::Timeout,
                ..
            }
        ));
    }

    #[test]
    fn backoff_doubles_to_300s() {
        let (h, clock) = rig();
        h.record_failure(&fail(Reason::Server), "v");
        let mut opened = Vec::new();
        for _ in 0..6 {
            h.record_failure(&fail(Reason::Server), "v");
            // Find how long it stays open.
            let mut secs = 0;
            while h.skip("v").is_some() {
                clock.advance(Duration::from_secs(1));
                secs += 1;
            }
            opened.push(secs);
            // The probe fails again.
        }
        assert_eq!(opened, vec![30, 60, 120, 240, 300, 300]);
    }

    #[test]
    fn probe_after_expiry_closes_on_success() {
        let (h, clock) = rig();
        h.record_failure(&fail(Reason::Network), "v");
        h.record_failure(&fail(Reason::Network), "v");
        assert!(h.skip("v").is_some());
        clock.advance(BREAKER_FIRST);
        assert_eq!(h.skip("v"), None, "expired: the next chunk probes");
        assert!(h.record_success("v"), "a recovery");
        h.record_failure(&fail(Reason::Network), "v");
        assert_eq!(h.skip("v"), None, "the backoff and the count were reset");
        h.record_failure(&fail(Reason::Network), "v");
        clock.advance(Duration::from_secs(29));
        assert!(h.skip("v").is_some(), "back to 30 s");
    }

    #[test]
    fn quota_blocks_ten_minutes() {
        let (h, clock) = rig();
        h.record_failure(&fail(Reason::Quota), "v");
        assert_eq!(h.skip("v").map(|s| s.0), Some(Reason::Quota));
        assert!(matches!(
            h.view(),
            View::Waiting {
                reason: Reason::Quota,
                ..
            }
        ));
        clock.advance(QUOTA_BLOCK - Duration::from_secs(1));
        assert!(h.skip("v").is_some());
        clock.advance(Duration::from_secs(1));
        assert_eq!(h.skip("v"), None, "one probe chunk after ten minutes");
    }

    #[test]
    fn a_long_retry_after_opens_the_breaker_at_once_for_that_long() {
        let (h, clock) = rig();
        let mut e = fail(Reason::RateLimited);
        e.retry_after = Some(Duration::from_secs(39));
        h.record_failure(&e, "v");
        assert_eq!(
            h.skip("v").map(|s| s.0),
            Some(Reason::RateLimited),
            "one failure with a long wait is enough"
        );
        clock.advance(Duration::from_secs(38));
        assert!(h.skip("v").is_some());
        clock.advance(Duration::from_secs(1));
        assert_eq!(h.skip("v"), None, "a probe once the wait is over");
        // A short one was already waited for once: no breaker.
        let (h, _) = rig();
        let mut e = fail(Reason::RateLimited);
        e.retry_after = Some(Duration::from_millis(500));
        h.record_failure(&e, "v");
        assert_eq!(h.skip("v"), None);
        // Capped at BREAKER_MAX.
        let (h, clock) = rig();
        let mut e = fail(Reason::Server);
        e.retry_after = Some(Duration::from_secs(3600));
        h.record_failure(&e, "v");
        clock.advance(BREAKER_MAX);
        assert_eq!(h.skip("v"), None);
    }

    #[test]
    fn quota_with_a_retry_after_blocks_at_least_that_long() {
        let (h, clock) = rig();
        let mut e = fail(Reason::Quota);
        e.retry_after = Some(Duration::from_secs(3600));
        h.record_failure(&e, "v");
        clock.advance(QUOTA_BLOCK);
        assert!(
            h.skip("v").is_some(),
            "the provider's hour, not ten minutes"
        );
        clock.advance(Duration::from_secs(3600) - QUOTA_BLOCK);
        assert_eq!(h.skip("v"), None);
        // A short one still blocks the usual ten minutes.
        let (h, clock) = rig();
        let mut e = fail(Reason::Quota);
        e.retry_after = Some(Duration::from_secs(39));
        h.record_failure(&e, "v");
        clock.advance(Duration::from_secs(40));
        assert!(h.skip("v").is_some());
        clock.advance(QUOTA_BLOCK);
        assert_eq!(h.skip("v"), None);
    }

    #[test]
    fn auth_blocks_until_cleared() {
        let (h, clock) = rig();
        h.record_failure(&fail(Reason::Auth), "v");
        clock.advance(Duration::from_secs(3600));
        assert_eq!(h.skip("v").map(|s| s.0), Some(Reason::Auth));
        assert!(matches!(
            h.view(),
            View::Blocked {
                reason: Reason::Auth,
                ..
            }
        ));
        h.clear_key_block();
        assert_eq!(h.skip("v"), None);
        // A bad voice blocks that voice only.
        h.record_failure(&fail(Reason::BadVoice), "nova");
        assert!(h.skip("nova").is_some());
        assert_eq!(h.skip("v2"), None);
        h.clear_key_block();
        assert!(h.skip("nova").is_some(), "a key does not fix a voice");
        h.clear();
        assert_eq!(h.skip("nova"), None);
    }

    #[test]
    fn a_success_with_another_voice_keeps_a_bad_voice_block() {
        // Review 2026-10-16 #36: a preview with voice v2 succeeds while
        // nova is blocked; nova is not tried again and its cue not said
        // again.
        let (h, _) = rig();
        h.record_failure(&fail(Reason::BadVoice), "nova");
        assert!(h.take_cue());
        assert!(
            !h.record_success("v2"),
            "not recovered while nova is blocked"
        );
        assert_eq!(h.skip("nova").map(|s| s.0), Some(Reason::BadVoice));
        assert!(!h.take_cue(), "the same episode for nova");
        // A success with the blocked voice itself ends it.
        assert!(h.record_success("nova"));
        assert_eq!(h.skip("nova"), None);
        assert!(h.take_cue());
    }

    #[test]
    fn cue_once_per_episode() {
        let (h, _) = rig();
        h.record_failure(&fail(Reason::Network), "v");
        assert!(h.take_cue());
        h.record_failure(&fail(Reason::Network), "v");
        assert!(!h.take_cue(), "same episode");
        assert!(!h.take_cue());
        h.record_success("v");
        h.record_failure(&fail(Reason::Server), "v");
        assert!(h.take_cue(), "a new episode after a success");
        h.clear();
        assert!(h.take_cue(), "and after a profile change");
    }

    #[test]
    fn a_working_voice_is_not_reported_with_another_voices_block() {
        let (h, clock) = rig();
        h.record_failure(&fail(Reason::BadVoice), "nova");
        assert!(matches!(h.view(), View::Blocked { .. }));
        assert_eq!(h.skip("v2"), None);
        h.record_success("v2");
        assert_eq!(h.view(), View::Healthy);
        // The bad voice is still not sent, and asking for it shows why.
        assert_eq!(h.skip("nova").map(|s| s.0), Some(Reason::BadVoice));
        assert!(matches!(h.view(), View::Blocked { .. }));
        // The breaker still shows for the other voice.
        assert_eq!(h.skip("v2"), None);
        h.record_failure(&fail(Reason::Network), "v2");
        h.record_failure(&fail(Reason::Network), "v2");
        assert!(matches!(h.view(), View::Waiting { .. }));
        clock.advance(BREAKER_FIRST);
        assert_eq!(h.view(), View::Healthy);
    }

    #[test]
    fn a_failure_of_another_voice_keeps_the_block_of_the_voice_in_use() {
        for (first, second) in [
            (Reason::BadVoice, Reason::BadVoice),
            (Reason::BadConfig, Reason::BadVoice),
            (Reason::BadVoice, Reason::BadConfig),
        ] {
            let (h, _) = rig();
            assert_eq!(h.skip("nova"), None);
            h.record_failure(&fail(first), "nova");
            h.record_failure(&fail(second), "v2");
            assert_eq!(h.blocked().map(|b| b.reason), Some(first));
            assert!(matches!(h.view(), View::Blocked { .. }));
        }
        // A refused key is about every voice.
        let (h, _) = rig();
        assert_eq!(h.skip("nova"), None);
        h.record_failure(&fail(Reason::BadVoice), "nova");
        h.record_failure(&fail(Reason::Auth), "v2");
        assert_eq!(h.blocked().map(|b| b.reason), Some(Reason::Auth));
    }

    #[test]
    fn a_late_failure_of_the_old_voice_does_not_make_it_the_voice_in_use() {
        let (h, _) = rig();
        assert_eq!(h.skip("nova"), None);
        // Picked while nova's request runs.
        h.voice_in_use("v2");
        h.record_failure(&fail(Reason::BadVoice), "nova");
        assert_eq!(h.view(), View::Healthy);
    }

    #[test]
    fn a_settings_failure_with_one_voice_lets_another_voice_try() {
        let (h, _) = rig();
        h.record_failure(&fail(Reason::BadConfig), "nova");
        assert_eq!(h.skip("nova").map(|s| s.0), Some(Reason::BadConfig));
        assert_eq!(h.skip("v2"), None, "another voice is a probe");
        assert!(
            matches!(h.view(), View::Blocked { .. }),
            "still a problem until something works"
        );
        // It works: the settings are fine, for every voice.
        assert!(h.record_success("v2"), "a recovery");
        assert_eq!(h.view(), View::Healthy);
        assert_eq!(h.skip("nova"), None);
    }
}
