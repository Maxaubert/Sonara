//! `Channels` over a real `ReaderHandle` (fake engine, `TestOutput`): the
//! test decides when each chunk ends, and the helpers wait for the reader
//! and the channels thread with a timeout.
use sonara_audio::OutputCall;
use sonara_audio::TestOutput;
use sonara_channels::{
    Announced, Back, Channels, Config, Control, Flushed, Forward, Origin, Policy, QueueMode,
};
use sonara_engine::fake::FakeEngine;
use sonara_reader::{Config as ReaderConfig, ReaderHandle, Registry};
use std::sync::Arc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

struct Rig {
    ch: Channels,
    out: TestOutput,
}

impl Rig {
    fn new() -> Rig {
        Self::with(Config::default())
    }

    fn with(config: Config) -> Rig {
        let registry = Registry::default();
        registry.register(Arc::new(FakeEngine::new())).unwrap();
        let (out, rx) = TestOutput::new();
        let reader =
            ReaderHandle::new(ReaderConfig::new(registry).with_output(Box::new(out.clone()), rx))
                .unwrap();
        let ch = Channels::new(reader, config).unwrap();
        Rig { ch, out }
    }

    /// Open labelled queue channels `a` ("Alpha") and `b` ("Beta").
    fn two() -> Rig {
        let r = Self::new();
        r.ch.open(
            "a",
            Some("Alpha".into()),
            Some("tab-a".into()),
            Some(Policy::Queue),
        )
        .unwrap();
        r.ch.open("b", Some("Beta".into()), None, Some(Policy::Queue))
            .unwrap();
        r
    }

    fn three() -> Rig {
        let r = Self::two();
        r.ch.open("c", Some("Gamma".into()), None, Some(Policy::Queue))
            .unwrap();
        r
    }

    fn reader(&self) -> &ReaderHandle {
        self.ch.reader()
    }

    fn playing(&self) -> Option<String> {
        self.reader().state().unwrap().now_playing.map(|n| n.text)
    }

    /// Wait until `text` is loaded in the output.
    fn wait_for(&self, text: &str) {
        let end = Instant::now() + TIMEOUT;
        loop {
            if self.playing().as_deref() == Some(text) && self.out.loaded().is_some() {
                return;
            }
            assert!(
                Instant::now() < end,
                "waited for '{text}', playing {:?}",
                self.playing()
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Wait for `text`, then play it to its end.
    fn read(&self, text: &str) {
        self.wait_for(text);
        self.out.start();
        self.out.finish();
    }

    /// Wait until nothing is playing and the channels have nothing to feed.
    fn wait_idle(&self) {
        let end = Instant::now() + TIMEOUT;
        while self.playing().is_some() || !self.ch.is_idle() {
            assert!(Instant::now() < end, "still playing {:?}", self.playing());
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Nothing else starts for a moment.
    fn stays_idle(&self) {
        self.wait_idle();
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(self.playing(), None);
    }

    fn speak(&self, channel: &str, text: &str) -> Option<u64> {
        self.ch
            .speak(channel, text, None, false, None)
            .unwrap()
            .item_id
            .map(|i| i.0)
    }
}

#[test]
fn entries_are_fed_one_item_at_a_time() {
    let r = Rig::two();
    let first = r.speak("a", "One is here.");
    assert!(first.is_some(), "an idle reader takes the entry at once");
    assert_eq!(r.speak("a", "Two is here."), None, "waits in its channel");
    assert_eq!(r.reader().state().unwrap().queued, 0);
    assert_eq!(r.ch.pending(), 1);
    r.read("One is here.");
    r.read("Two is here.");
    r.stays_idle();
}

#[test]
fn latest_policy_reads_only_the_newest_after_the_current_item() {
    let r = Rig::new();
    r.ch.open("a", None, None, Some(Policy::Latest)).unwrap();
    r.speak("a", "Old one.");
    r.wait_for("Old one.");
    r.speak("a", "Middle one.");
    let s = r.ch.speak("a", "Newest one.", None, false, None).unwrap();
    assert_eq!(s.dropped, 1);
    r.read("Old one.");
    r.read("Newest one.");
    r.stays_idle();
}

#[test]
fn a_mode_overrides_the_policy() {
    let r = Rig::two();
    r.speak("a", "First one.");
    r.speak("a", "Second one.");
    let s =
        r.ch.speak("a", "Third one.", Some(QueueMode::Replace), false, None)
            .unwrap();
    assert_eq!(s.dropped, 1);
    r.read("First one.");
    r.read("Third one.");
    r.stays_idle();
}

#[test]
fn a_switch_is_announced_and_tagged() {
    let r = Rig::two();
    let a = r.speak("a", "From alpha.").unwrap();
    let tag = r.ch.tag(sonara_channels::ItemId(a)).unwrap();
    assert_eq!(tag.channel, "a");
    assert_eq!(tag.host_tab.as_deref(), Some("tab-a"));
    assert!(!tag.announcement);
    r.speak("b", "From beta.");
    r.read("From alpha.");
    r.wait_for("Beta.");
    let id = r.reader().state().unwrap().now_playing.unwrap().item_id;
    let tag = r.ch.tag(id).unwrap();
    assert_eq!(tag.channel, "b");
    assert!(tag.announcement);
    r.read("Beta.");
    r.read("From beta.");
    r.stays_idle();
}

#[test]
fn announcements_can_be_turned_off() {
    let r = Rig::two();
    r.ch.set_announce(false);
    assert!(!r.ch.announce());
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    r.read("From alpha.");
    r.read("From beta.");
    r.stays_idle();
}

#[test]
fn announcement_text_is_configurable() {
    let r = Rig::with(Config {
        announce_text: "Now {label}.".into(),
        ..Config::default()
    });
    r.ch.open("a", Some("Alpha".into()), None, None).unwrap();
    r.ch.open("b", Some("Beta".into()), None, None).unwrap();
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    r.read("From alpha.");
    r.read("Now Beta.");
    r.read("From beta.");
}

#[test]
fn announcement_texts_can_be_changed_on_a_running_driver() {
    let r = Rig::two();
    r.ch.set_announce_texts("{label}.", "{label}, reading again.");
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    r.read("From alpha.");
    r.read("Beta.");
    r.read("From beta.");
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("a"));
    r.read("Alpha, reading again.");
    r.read("From alpha.");
}

/// The hook records each announcement and the output calls made so far,
/// so a test can tell whether the hook ran before the announcement was
/// handed to the output.
fn hooked(r: &Rig) -> Arc<Mutex<Vec<(Announced, usize)>>> {
    let seen: Arc<Mutex<Vec<(Announced, usize)>>> = Arc::default();
    let s = seen.clone();
    let out = r.out.clone();
    r.ch.on_announce(Some(Arc::new(move |a: &Announced| {
        let plays = out
            .calls()
            .iter()
            .filter(|c| matches!(c, OutputCall::Play { .. }))
            .count();
        s.lock().unwrap().push((a.clone(), plays));
    })));
    seen
}

fn plays(r: &Rig) -> usize {
    r.out
        .calls()
        .iter()
        .filter(|c| matches!(c, OutputCall::Play { .. }))
        .count()
}

#[test]
fn the_announce_hook_runs_for_automatic_and_manual_switches_before_the_announcement() {
    let r = Rig::two();
    let seen = hooked(&r);
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    r.read("From alpha.");
    let before = plays(&r);
    r.read("Beta.");
    {
        let s = seen.lock().unwrap();
        assert_eq!(s.len(), 1, "the automatic hand-off");
        assert_eq!(s[0].0.channel, "b");
        assert_eq!(s[0].0.label.as_deref(), Some("Beta"));
        assert!(!s[0].0.replay && !s[0].0.manual);
        assert_eq!(
            s[0].1, before,
            "the hook runs before the announcement plays"
        );
    }
    r.read("From beta.");
    let before = plays(&r);
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("a"));
    r.read("Alpha, reading again.");
    let s = seen.lock().unwrap();
    assert_eq!(s.len(), 2, "the manual switch");
    assert_eq!(s[1].0.channel, "a");
    assert!(s[1].0.replay && s[1].0.manual);
    assert_eq!(s[1].1, before);
}

#[test]
fn a_channel_without_a_label_is_announced_with_the_unnamed_text() {
    // #241: an unnamed switch is said without a name, not skipped.
    let r = Rig::new();
    let seen = hooked(&r);
    r.ch.set_unnamed_announce_texts(Some("Switched."), Some("Switched, again."));
    r.ch.open("a", Some("Alpha".into()), None, Some(Policy::Queue))
        .unwrap();
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    assert!(r.ch.announces("a") && r.ch.announces("b"));
    r.read("From alpha.");
    r.read("Switched.");
    r.read("From beta.");
    {
        let s = seen.lock().unwrap();
        assert_eq!(s.len(), 1, "the hook runs for an unnamed switch too");
        assert_eq!(s[0].0.channel, "b");
        assert_eq!(s[0].0.label, None);
    }
    r.stays_idle();
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("a"));
    r.read("Alpha, reading again.");
    r.read("From alpha.");
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("b"));
    r.read("Switched, again.");
    r.read("From beta.");
}

#[test]
fn without_an_unnamed_text_a_channel_without_a_label_is_not_announced() {
    let r = Rig::new();
    let seen = hooked(&r);
    r.ch.open("a", Some("Alpha".into()), None, Some(Policy::Queue))
        .unwrap();
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    assert!(r.ch.announces("a") && !r.ch.announces("b"));
    r.read("From alpha.");
    r.read("From beta.");
    r.stays_idle();
    assert!(seen.lock().unwrap().is_empty());
    r.ch.set_announce(false);
    assert!(!r.ch.announces("a"));
}

#[test]
fn a_label_given_after_the_channel_opened_names_its_announcement() {
    // #241: a channel a stream opened gets its label from a later message.
    let r = Rig::new();
    r.ch.open("a", Some("Alpha".into()), None, Some(Policy::Queue))
        .unwrap();
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    assert!(r.ch.label_if_missing("b", "Beta").unwrap());
    assert!(!r.ch.label_if_missing("b", "Other").unwrap());
    assert!(r.ch.label_if_missing("zz", "Z").is_err());
    r.read("From alpha.");
    r.read("Beta.");
    r.read("From beta.");
}

#[test]
fn the_announce_hook_is_quiet_when_announcements_are_off() {
    let r = Rig::two();
    let seen = hooked(&r);
    r.ch.set_announce(false);
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    r.read("From alpha.");
    r.read("From beta.");
    r.ch.next_channel().unwrap();
    r.read("From alpha.");
    assert!(seen.lock().unwrap().is_empty());
}

#[test]
fn next_channel_cuts_announces_and_resumes_the_cut_entry_later() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    r.wait_for("From alpha.");
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("b"));
    r.read("Beta.");
    r.read("From beta.");
    // Alpha was left on purpose: it is not resumed on its own.
    r.stays_idle();
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("a"));
    // The cut entry was never heard to its end, so it resumes.
    r.read("Alpha.");
    r.read("From alpha.");
    r.stays_idle();
}

#[test]
fn next_channel_replays_a_heard_channel() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.read("From alpha.");
    r.speak("b", "From beta.");
    r.read("Beta.");
    r.read("From beta.");
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("a"));
    r.read("Alpha, reading again.");
    r.read("From alpha.");
    r.stays_idle();
}

#[test]
fn next_channel_without_channels_does_nothing() {
    let r = Rig::new();
    assert_eq!(r.ch.next_channel().unwrap(), None);
}

#[test]
fn closing_the_reading_channel_cuts_it_and_hands_off() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.speak("a", "More alpha.");
    r.speak("b", "From beta.");
    r.wait_for("From alpha.");
    r.ch.close("a").unwrap();
    // The channel that read last is gone, but the user heard it last: the
    // switch is announced (#241).
    r.read("Beta.");
    r.read("From beta.");
    r.stays_idle();
    assert!(r.ch.close("a").is_err());
    assert_eq!(r.ch.channel_ids(), ["b"]);
}

#[test]
fn stop_flushes_every_channel_and_restart_replays_the_engaged_one() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.speak("a", "More alpha.");
    r.speak("b", "From beta.");
    r.wait_for("From alpha.");
    r.ch.control(Control::Stop, None).unwrap();
    r.stays_idle();
    assert_eq!(r.ch.pending(), 0);
    assert_eq!(r.ch.engaged().as_deref(), Some("a"));
    r.ch.control(Control::Restart, None).unwrap();
    r.read("From alpha.");
    r.read("More alpha.");
    r.stays_idle();
}

#[test]
fn stop_with_a_channel_flushes_only_that_channel() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.speak("a", "More alpha.");
    r.speak("b", "From beta.");
    r.wait_for("From alpha.");
    r.ch.control(Control::Stop, Some("b")).unwrap();
    r.read("From alpha.");
    r.read("More alpha.");
    r.stays_idle();
    r.speak("a", "Again alpha.");
    r.wait_for("Again alpha.");
    r.ch.control(Control::Stop, Some("a")).unwrap();
    r.stays_idle();
}

#[test]
fn controls_with_a_channel_apply_only_while_it_reads() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.wait_for("From alpha.");
    r.ch.control(Control::Pause, Some("b")).unwrap();
    assert!(!r.reader().state().unwrap().paused);
    r.ch.control(Control::Pause, Some("a")).unwrap();
    assert!(r.reader().state().unwrap().paused);
    r.ch.control(Control::Play, None).unwrap();
    assert!(!r.reader().state().unwrap().paused);
    assert!(r.ch.control(Control::Pause, Some("zzz")).is_err());
}

#[test]
fn restart_with_a_channel_switches_to_it_and_replays() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.read("From alpha.");
    r.speak("b", "From beta.");
    r.read("Beta.");
    r.wait_for("From beta.");
    r.ch.control(Control::Restart, Some("a")).unwrap();
    r.read("Alpha, reading again.");
    r.read("From alpha.");
    // Beta was cut before its end and is read after.
    r.read("Beta.");
    r.read("From beta.");
    r.stays_idle();
}

#[test]
fn text_spoken_to_the_reader_directly_is_read_first() {
    let r = Rig::two();
    r.reader()
        .speak("Core text.", QueueMode::Append, false, None)
        .unwrap();
    assert_eq!(r.speak("a", "From alpha."), None);
    r.read("Core text.");
    r.read("From alpha.");
    r.stays_idle();
}

#[test]
fn interrupt_reads_the_new_text_now() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.wait_for("From alpha.");
    let s = r.ch.speak("b", "Urgent beta.", None, true, None).unwrap();
    assert_eq!(s.item_id, None, "the announcement goes first");
    r.read("Beta.");
    r.read("Urgent beta.");
    // The cut alpha message was not heard: it follows.
    r.read("Alpha.");
    r.read("From alpha.");
    r.stays_idle();
    // Within the reading channel, an interrupt replaces the current item.
    let s = r.ch.speak("a", "Second alpha.", None, false, None).unwrap();
    assert!(s.item_id.is_some());
    let s = r.ch.speak("a", "Third alpha.", None, true, None).unwrap();
    assert!(s.item_id.is_some());
    r.read("Third alpha.");
    r.stays_idle();
}

#[test]
fn an_interrupt_from_another_channel_reads_the_cut_message_again_after() {
    let r = Rig::new();
    r.ch.open("a", Some("Alpha".into()), None, None).unwrap();
    r.ch.open("b", Some("Beta".into()), None, None).unwrap();
    r.speak("a", "From alpha.");
    r.wait_for("From alpha.");
    r.ch.speak("b", "Urgent beta.", None, true, None).unwrap();
    r.read("Beta.");
    r.read("Urgent beta.");
    // Alpha's only (latest) message was cut, not heard: it is read again.
    r.read("Alpha.");
    r.read("From alpha.");
    r.stays_idle();
}

#[test]
fn next_channel_reads_queued_core_text_between_the_announcement_and_the_message() {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.speak("b", "From beta.");
    r.wait_for("From alpha.");
    r.reader()
        .speak("Core text.", QueueMode::Append, false, None)
        .unwrap();
    r.ch.next_channel().unwrap();
    // Documented order: the switch only cuts the current item; text spoken
    // to the reader directly still goes before the channel's next message.
    r.read("Beta.");
    r.read("Core text.");
    r.read("From beta.");
    r.stays_idle();
}

#[test]
fn focus_picks_the_next_channel_once_the_reader_drains() {
    let r = Rig::two();
    r.ch.open("c", Some("Gamma".into()), None, Some(Policy::Queue))
        .unwrap();
    r.speak("a", "From alpha.");
    r.wait_for("From alpha.");
    r.speak("b", "From beta.");
    r.speak("c", "From gamma.");
    r.ch.focus("c").unwrap();
    assert_eq!(r.ch.focused().as_deref(), Some("c"));
    r.read("From alpha.");
    r.read("Gamma.");
    r.read("From gamma.");
    r.read("Beta.");
    r.read("From beta.");
    r.stays_idle();
    assert!(r.ch.focus("zzz").is_err());
}

#[test]
fn speaking_into_an_unknown_channel_opens_it() {
    let r = Rig::new();
    r.speak("new", "Hello there.");
    let c = r.ch.channel("new").unwrap();
    assert_eq!(c.policy, Policy::Latest);
    assert_eq!(c.label, None);
    r.read("Hello there.");
    assert!(r.ch.speak("", "x", None, false, None).is_err());
}

#[test]
fn the_reader_shutting_down_ends_the_channels() {
    let r = Rig::two();
    r.reader().shutdown();
    assert!(r.ch.speak("a", "Late.", None, false, None).is_err());
}

#[test]
fn prioritize_reads_a_channel_after_the_batch_being_read() {
    let r = Rig::two();
    r.ch.set_announce(false);
    r.speak("a", "One is here.");
    r.speak("a", "Two is here.");
    r.wait_for("One is here.");
    r.speak("b", "A question.");
    r.ch.prioritize("b").unwrap();
    assert_eq!(r.playing().as_deref(), Some("One is here."), "not cut");
    // The message is read to its end first (#305).
    r.read("One is here.");
    r.read("Two is here.");
    r.read("A question.");
    r.stays_idle();
    assert!(matches!(
        r.ch.prioritize("zz"),
        Err(sonara_channels::Error::UnknownChannel(_))
    ));
}

#[test]
fn muting_the_channel_being_read_cuts_it_and_unmuting_reads_the_rest() {
    let r = Rig::two();
    r.ch.set_announce(false);
    r.speak("a", "One is here.");
    r.speak("a", "Two is here.");
    r.wait_for("One is here.");
    r.ch.set_muted("a", true).unwrap();
    assert!(r.ch.is_muted("a"));
    r.wait_idle();
    r.speak("b", "From beta.");
    r.read("From beta.");
    r.stays_idle();
    r.ch.set_muted("a", false).unwrap();
    r.read("Two is here.");
    r.stays_idle();
}

#[test]
fn focus_only_holds_added_text_but_not_a_hosts_speak() {
    let r = Rig::two();
    r.ch.set_announce(false);
    r.ch.focus("a").unwrap();
    r.ch.set_focus_only(true).unwrap();
    assert!(r.ch.focus_only());
    r.ch.add("b", "Agent prose.").unwrap();
    r.stays_idle();
    r.speak("b", "Host text.");
    r.read("Agent prose.");
    r.read("Host text.");
    r.stays_idle();
    r.ch.add("b", "Held again.").unwrap();
    r.stays_idle();
    assert!(r.ch.authorize("b").unwrap());
    r.read("Held again.");
    // Once its batch is read, the channel is held back again.
    r.wait_idle();
    r.ch.add("b", "And again.").unwrap();
    r.stays_idle();
    r.ch.set_focus_only(false).unwrap();
    r.read("And again.");
    r.stays_idle();
}

fn origin(kind: &'static str) -> Origin {
    Origin {
        kind,
        source: "test".into(),
    }
}

#[test]
fn an_entry_carries_its_origin_until_it_is_read_or_dropped() {
    let r = Rig::two();
    r.ch.set_announce(false);
    let got = Arc::new(Mutex::new(Vec::new()));
    let sink = got.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        sink.lock().unwrap().push(d.clone());
    })));
    let read = r.ch.add_with("a", "One.", origin("tool"), false).unwrap();
    let tag = r.ch.tag(read.item_id.expect("fed at once")).unwrap();
    assert_eq!(tag.origin, Some(origin("tool")));
    // Appended to what is being read, so it waits unread.
    r.ch.store("a", "Two.", origin("prose"), false).unwrap();
    r.ch.speak("a", "Three.", None, false, None).unwrap();
    r.ch.close("a").unwrap();
    let mut seen: Vec<_> = got
        .lock()
        .unwrap()
        .iter()
        .map(|d| (d.text.clone(), d.origin.clone(), d.item.is_some()))
        .collect();
    seen.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        seen,
        vec![
            ("One.".into(), Some(origin("tool")), true),
            ("Three.".into(), None, false),
            ("Two.".into(), Some(origin("prose")), false),
        ]
    );
}

/// One drop reported (#219): (channel, text, reason, cut while read).
type Reported = (String, String, String, bool);

/// Every drop reported.
fn drops(r: &Rig) -> Arc<Mutex<Vec<Reported>>> {
    let got = Arc::new(Mutex::new(Vec::new()));
    let sink = got.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        sink.lock().unwrap().push((
            d.channel.clone(),
            d.text.clone(),
            d.reason.clone(),
            d.item.is_some(),
        ));
    })));
    got
}

#[test]
fn text_dropped_unread_is_reported_with_its_reason() {
    let r = Rig::two();
    r.ch.set_announce(false);
    let got = drops(&r);
    let first = r.ch.speak("a", "First one.", None, false, None).unwrap();
    assert!(first.item_id.is_some());
    r.wait_for("First one.");
    r.ch.speak("a", "Second one.", None, false, None).unwrap();
    r.ch.speak("a", "Third one.", Some(QueueMode::Replace), false, None)
        .unwrap();
    assert_eq!(
        got.lock().unwrap().clone(),
        vec![(
            "a".to_string(),
            "Second one.".to_string(),
            "replaced by newer text (mode replace)".to_string(),
            false
        )]
    );
    got.lock().unwrap().clear();
    r.ch.add("b", "Bee text.").unwrap();
    // A new turn on `a`: its unread entry and the item being read go.
    r.ch.control_because(Control::Stop, Some("a"), "turn_start")
        .unwrap();
    let mut seen = got.lock().unwrap().clone();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            ("a".into(), "First one.".into(), "turn_start".into(), true),
            ("a".into(), "Third one.".into(), "turn_start".into(), false),
        ]
    );
    got.lock().unwrap().clear();
    r.wait_for("Bee text.");
    r.ch.control_because(Control::Stop, None, "mute").unwrap();
    assert_eq!(
        got.lock().unwrap().clone(),
        vec![("b".into(), "Bee text.".into(), "mute".into(), true)]
    );
}

#[test]
fn spoken_text_tells_its_entry_and_the_tag_carries_it() {
    let r = Rig::two();
    let s = r.ch.speak("a", "Tagged.", None, false, None).unwrap();
    let id = s.item_id.expect("fed at once");
    let tag = r.ch.tag(id).unwrap();
    assert_eq!(tag.entry, Some(s.entry));
    assert!(!tag.announcement);
}

// -- stop_reading: the flush hotkey (#228) ---------------------------------

#[test]
fn stop_reading_flushes_only_the_channel_being_read() {
    let r = Rig::two();
    r.speak("a", "Alpha one.");
    r.speak("a", "Alpha two.");
    r.speak("b", "Beta one.");
    r.wait_for("Alpha one.");
    r.out.start();
    let drops = Arc::new(Mutex::new(Vec::new()));
    let seen = drops.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        seen.lock()
            .unwrap()
            .push(format!("{} {} {}", d.channel, d.text, d.reason));
    })));
    assert_eq!(
        r.ch.stop_reading("flush").unwrap(),
        Flushed::Channel("a".into())
    );
    r.read("Beta.");
    r.read("Beta one.");
    r.stays_idle();
    assert_eq!(
        *drops.lock().unwrap(),
        ["a Alpha two. flush", "a Alpha one. flush"]
    );
}

#[test]
fn stop_reading_a_paused_channel_reads_the_next_one() {
    let r = Rig::two();
    r.speak("a", "Alpha one.");
    r.speak("b", "Beta one.");
    r.wait_for("Alpha one.");
    r.out.start();
    r.ch.control(Control::Pause, None).unwrap();
    assert_eq!(
        r.ch.stop_reading("flush").unwrap(),
        Flushed::Channel("a".into())
    );
    r.read("Beta.");
    r.read("Beta one.");
    assert!(!r.reader().state().unwrap().paused);
}

#[test]
fn stop_reading_text_spoken_to_the_reader_skips_only_that_item() {
    let r = Rig::two();
    r.reader()
        .speak("Direct words.", QueueMode::Append, false, None)
        .unwrap();
    r.wait_for("Direct words.");
    r.speak("a", "Alpha one.");
    assert_eq!(r.ch.stop_reading("flush").unwrap(), Flushed::Direct);
    r.read("Alpha one.");
    r.stays_idle();
}

#[test]
fn stop_reading_while_idle_does_nothing() {
    let r = Rig::two();
    assert_eq!(r.ch.stop_reading("flush").unwrap(), Flushed::Nothing);
    r.speak("a", "Alpha one.");
    r.read("Alpha one.");
}

#[test]
fn stop_reading_during_a_switch_announcement_skips_the_announced_message_too() {
    // Owner 2026-10-25 (it was the announcement alone in the #228 review):
    // a hold on Down while the session's name is said skips that session's
    // message as well; the next session is read as usual.
    let r = Rig::three();
    r.speak("a", "Alpha one.");
    r.speak("b", "Beta one.");
    r.speak("b", "Beta two.");
    r.speak("c", "Gamma one.");
    r.read("Alpha one.");
    r.wait_for("Beta.");
    let drops = Arc::new(Mutex::new(Vec::new()));
    let seen = drops.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        seen.lock().unwrap().push(d.text.clone());
    })));
    assert_eq!(
        r.ch.stop_reading("flush").unwrap(),
        Flushed::Announcement("b".into())
    );
    r.read("Gamma.");
    r.read("Gamma one.");
    r.stays_idle();
    assert_eq!(*drops.lock().unwrap(), ["Beta one.", "Beta two."]);
}

#[test]
fn stop_reading_names_the_channel_before_its_drops_are_reported() {
    // #228 review: the agent logs `wipe reason=flush` before the drops.
    let r = Rig::two();
    r.speak("a", "Alpha one.");
    r.speak("a", "Alpha two.");
    r.wait_for("Alpha one.");
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        seen.lock().unwrap().push(format!("drop {}", d.text));
    })));
    let before = log.clone();
    let f =
        r.ch.stop_reading_with("flush", |ch| {
            before.lock().unwrap().push(format!("flush {ch}"))
        })
        .unwrap();
    assert_eq!(f, Flushed::Channel("a".into()));
    assert_eq!(
        *log.lock().unwrap(),
        ["flush a", "drop Alpha two.", "drop Alpha one."]
    );
}

// -- flush_with: the flush hotkey with flush_scope all (#228) ----------------

fn drops_of(r: &Rig) -> Arc<Mutex<Vec<String>>> {
    let drops = Arc::new(Mutex::new(Vec::new()));
    let seen = drops.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        seen.lock()
            .unwrap()
            .push(format!("{} {} {}", d.channel, d.text, d.reason));
    })));
    drops
}

#[test]
fn flush_with_also_flushes_the_other_channels_it_names() {
    let r = Rig::two();
    r.ch.open("c", Some("Gamma".into()), None, Some(Policy::Queue))
        .unwrap();
    r.speak("a", "Alpha one.");
    r.speak("b", "Beta one.");
    r.speak("c", "Gamma one.");
    r.wait_for("Alpha one.");
    r.out.start();
    let drops = drops_of(&r);
    let mut named = Vec::new();
    let report =
        r.ch.flush_with("flush", |ch| named.push(ch.to_string()), |ch| ch == "b")
            .unwrap();
    assert_eq!(report.flushed, Flushed::Channel("a".into()));
    assert_eq!(report.others, ["b"]);
    assert_eq!(named, ["a", "b"]);
    r.read("Gamma.");
    r.read("Gamma one.");
    r.stays_idle();
    assert_eq!(
        *drops.lock().unwrap(),
        ["a Alpha one. flush", "b Beta one. flush"]
    );
}

#[test]
fn flush_with_names_each_channel_right_before_its_own_drops() {
    // #255: the drops are reported after the lock is released, and each
    // `before` still comes right before the drops it explains.
    let r = Rig::two();
    r.speak("a", "Alpha one.");
    r.speak("b", "Beta one.");
    r.wait_for("Alpha one.");
    let log = Arc::new(Mutex::new(Vec::new()));
    let seen = log.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        seen.lock().unwrap().push(format!("drop {}", d.text));
    })));
    let before = log.clone();
    r.ch.flush_with(
        "flush",
        |ch| before.lock().unwrap().push(format!("flush {ch}")),
        |_| true,
    )
    .unwrap();
    assert_eq!(
        *log.lock().unwrap(),
        ["flush a", "drop Alpha one.", "flush b", "drop Beta one."]
    );
}

#[test]
fn flush_with_during_an_announcement_flushes_the_announced_channel_it_names() {
    let r = Rig::two();
    r.speak("a", "Alpha one.");
    r.speak("b", "Beta one.");
    r.read("Alpha one.");
    r.wait_for("Beta.");
    let report = r.ch.flush_with("flush", |_| {}, |_| true).unwrap();
    assert_eq!(report.flushed, Flushed::Announcement("b".into()));
    // Flushed as the announced channel, not as one of the others.
    assert!(report.others.is_empty(), "{:?}", report.others);
    r.stays_idle();
}

#[test]
fn flush_with_while_idle_flushes_the_waiting_channels_it_names() {
    let r = Rig::two();
    r.ch.set_muted("b", true).unwrap();
    r.speak("b", "Beta one.");
    r.stays_idle();
    let report = r.ch.flush_with("flush", |_| {}, |_| true).unwrap();
    assert_eq!(report.flushed, Flushed::Nothing);
    assert_eq!(report.others, ["b"]);
    r.ch.set_muted("b", false).unwrap();
    r.stays_idle();
}

#[test]
fn the_drop_hook_runs_off_the_lock_so_it_and_other_threads_can_use_channels() {
    // #255: `on_drop` used to run under the driver's lock, so a hook that
    // called back into `Channels` (or waited on a thread that did) hung.
    let r = Rig::two();
    r.ch.set_announce(false);
    let (tx, rx) = std::sync::mpsc::channel();
    let me = r.ch.clone();
    r.ch.on_drop(Some(Arc::new(move |d: &sonara_channels::Dropped| {
        // The same thread calls back in ...
        let ids = me.channel_ids();
        // ... and another thread gets the lock while the hook runs.
        let other = me.clone();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done_tx.send(other.pending());
        });
        let other_ran = done_rx.recv_timeout(TIMEOUT).is_ok();
        let _ = tx.send((d.text.clone(), ids, other_ran));
    })));
    let worker = {
        let ch = r.ch.clone();
        std::thread::spawn(move || {
            ch.add("a", "Unread.").unwrap();
            ch.control_because(Control::Stop, Some("a"), "stop")
                .unwrap();
        })
    };
    let (text, ids, other_ran) = rx.recv_timeout(TIMEOUT).expect("the hook ran and returned");
    assert_eq!(text, "Unread.");
    assert_eq!(ids, vec!["a".to_string(), "b".to_string()]);
    assert!(other_ran, "another thread took the lock while the hook ran");
    worker.join().unwrap();
    // The hook holds a clone: let it go, so the rig can end.
    r.ch.on_drop(None);
}

#[test]
fn a_panic_under_the_lock_skips_the_drop_hook_and_the_channels_keep_serving() {
    // #255 review: the drops are reported when the lock is released. While
    // a panic unwinds through it, a hook that panics too would abort the
    // process, so the hook is skipped and the lock just stays poisoned.
    let r = Rig::two();
    r.ch.set_muted("a", true).unwrap();
    r.ch.set_muted("b", true).unwrap();
    r.speak("a", "Alpha one.");
    r.speak("b", "Beta one.");
    r.stays_idle();
    let calls = Arc::new(Mutex::new(0));
    let seen = calls.clone();
    r.ch.on_drop(Some(Arc::new(move |_: &sonara_channels::Dropped| {
        *seen.lock().unwrap() += 1;
        panic!("a hook that panics");
    })));
    let ch = r.ch.clone();
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        // `a` is flushed and its drop collected before `also` panics on `b`.
        let _ = ch.flush_with("flush", |_| {}, |id| id != "b" || panic!("under the lock"));
    }));
    assert!(unwound.is_err());
    assert_eq!(*calls.lock().unwrap(), 0, "the hook was skipped");
    r.ch.on_drop(None);
    assert_eq!(r.ch.channel_ids(), vec!["a".to_string(), "b".to_string()]);
}

// -- a replay holds the floor (#271) ---------------------------------------

/// Alpha read "One." and "Two.", then Up while idle replays it; "One." is
/// playing again.
fn replaying_alpha() -> Rig {
    let r = Rig::two();
    r.speak("a", "One.");
    r.speak("a", "Two.");
    r.read("One.");
    r.read("Two.");
    r.wait_idle();
    r.ch.control(Control::Restart, None).unwrap();
    r.wait_for("One.");
    r
}

#[test]
fn a_replay_is_not_taken_over_by_another_sessions_question() {
    let r = replaying_alpha();
    r.ch.add_with("b", "A question.", origin("question"), true)
        .unwrap();
    r.ch.prioritize("b").unwrap();
    r.read("One.");
    r.read("Two.");
    r.read("Beta.");
    r.read("A question.");
    r.stays_idle();
}

#[test]
fn a_replay_is_not_taken_over_by_another_sessions_message() {
    let r = replaying_alpha();
    r.ch.focus("b").unwrap();
    r.speak("b", "From beta.");
    r.read("One.");
    r.read("Two.");
    r.read("Beta.");
    r.read("From beta.");
    r.stays_idle();
}

#[test]
fn flush_during_a_replay_moves_on() {
    let r = replaying_alpha();
    r.ch.add_with("b", "A question.", origin("question"), true)
        .unwrap();
    r.ch.prioritize("b").unwrap();
    assert_eq!(
        r.ch.stop_reading("flush").unwrap(),
        Flushed::Channel("a".into())
    );
    r.read("Beta.");
    r.read("A question.");
    r.stays_idle();
}

#[test]
fn a_batch_read_by_next_channel_finishes_before_a_focused_question() {
    // Background policy earcon_only, Beta focused: Alpha reads because the
    // user switched to it. Alpha finishes, then Beta's question (#305).
    let r = Rig::two();
    r.ch.focus("b").unwrap();
    r.ch.set_focus_only(true).unwrap();
    r.ch.add("a", "One.").unwrap();
    r.ch.add("a", "Two.").unwrap();
    r.stays_idle();
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("a"));
    r.read("Alpha.");
    r.wait_for("One.");
    r.ch.add_with("b", "A question.", origin("question"), true)
        .unwrap();
    r.ch.prioritize("b").unwrap();
    r.read("One.");
    r.read("Two.");
    r.read("Beta.");
    r.read("A question.");
    r.stays_idle();
}

#[test]
fn a_question_in_another_session_waits_for_the_message_being_read() {
    let r = Rig::two();
    r.speak("a", "One.");
    r.speak("a", "Two.");
    r.wait_for("One.");
    r.ch.add_with("b", "A question.", origin("question"), true)
        .unwrap();
    r.ch.prioritize("b").unwrap();
    r.read("One.");
    r.read("Two.");
    r.read("Beta.");
    r.read("A question.");
    r.stays_idle();
}

// -- question navigation primitives (#283) ----------------------------------

#[test]
fn read_from_while_reading_cuts_the_item_and_rewinds_another_channel() {
    let r = Rig::two();
    r.ch.add("a", "Alpha text.").unwrap();
    let q =
        r.ch.add_with("a", "Alpha question.", origin("question"), true)
            .unwrap()
            .entry;
    r.speak("b", "Beta one.");
    // Alpha reads its text; the jump to its question cuts it.
    r.wait_for("Alpha text.");
    r.out.start();
    assert!(r.ch.read_from("a", Some(q)).unwrap());
    r.read("Alpha question.");
    r.read("Beta.");
    r.read("Beta one.");
    r.wait_idle();
    // While Beta reads, a jump into Alpha cuts Beta, which is read again
    // after (it was not heard).
    r.speak("b", "Beta two.");
    r.read("Beta two.");
    r.wait_idle();
    r.speak("b", "Beta three.");
    r.wait_for("Beta three.");
    r.out.start();
    assert!(r.ch.revise("a", q, "Alpha question again."));
    assert!(r.ch.read_from("a", Some(q)).unwrap());
    r.read("Alpha, reading again.");
    r.read("Alpha question again.");
    r.read("Beta.");
    r.read("Beta three.");
    r.stays_idle();
    assert!(!r.ch.read_from("nope", None).unwrap());
}

// -- Up: tap goes back a section, hold restarts the message (#299) ---------

/// Alpha's message "One.", "Two.", "Three.": the first two read, "Three."
/// is playing.
fn on_the_third_section() -> Rig {
    let r = Rig::two();
    r.speak("a", "One.");
    r.speak("a", "Two.");
    r.speak("a", "Three.");
    r.read("One.");
    r.read("Two.");
    r.wait_for("Three.");
    r.out.start();
    r
}

#[test]
fn restart_while_reading_replays_the_whole_message() {
    let r = on_the_third_section();
    r.ch.control(Control::Restart, None).unwrap();
    r.read("One.");
    r.read("Two.");
    r.read("Three.");
    r.stays_idle();
}

#[test]
fn back_goes_to_the_previous_section() {
    let r = on_the_third_section();
    assert_eq!(r.ch.back().unwrap(), Back::Entry("a".into()));
    r.read("Two.");
    r.read("Three.");
    r.stays_idle();
}

#[test]
fn back_twice_goes_back_two_sections() {
    let r = on_the_third_section();
    r.ch.back().unwrap();
    // Straight after the first: the item being cut is not counted again.
    assert_eq!(r.ch.back().unwrap(), Back::Entry("a".into()));
    r.read("One.");
    r.read("Two.");
    r.read("Three.");
    r.stays_idle();
}

#[test]
fn back_on_the_first_section_restarts_it() {
    let r = Rig::two();
    r.speak("a", "One.");
    r.speak("a", "Two.");
    r.wait_for("One.");
    r.out.start();
    assert_eq!(r.ch.back().unwrap(), Back::First("a".into()));
    r.read("One.");
    r.read("Two.");
    r.stays_idle();
}

#[test]
fn back_inside_an_item_goes_to_its_previous_chunk() {
    let r = Rig::two();
    r.speak("a", "First part. Second part.");
    r.speak("a", "After.");
    r.read("First part.");
    r.wait_for("Second part.");
    r.out.start();
    assert_eq!(r.ch.back().unwrap(), Back::Chunk("a".into()));
    r.read("First part.");
    r.read("Second part.");
    r.read("After.");
    r.stays_idle();
}

#[test]
fn back_while_idle_replays_the_message() {
    let r = Rig::two();
    r.speak("a", "One.");
    r.speak("a", "Two.");
    r.read("One.");
    r.read("Two.");
    r.wait_idle();
    assert_eq!(r.ch.back().unwrap(), Back::Replay);
    r.read("One.");
    r.read("Two.");
    r.stays_idle();
}

// -- Right: tap goes on a section (Ctrl+Alt+Right, #307) --------------------

/// Alpha's message "One.", "Two.", "Three.", "One." playing.
fn on_the_first_section() -> Rig {
    let r = Rig::two();
    r.speak("a", "One.");
    r.speak("a", "Two.");
    r.speak("a", "Three.");
    r.wait_for("One.");
    r.out.start();
    r
}

#[test]
fn forward_goes_to_the_next_section() {
    let r = on_the_first_section();
    assert_eq!(r.ch.forward().unwrap(), Forward::Entry("a".into()));
    r.read("Two.");
    r.read("Three.");
    r.stays_idle();
}

#[test]
fn forward_twice_goes_on_two_sections() {
    let r = on_the_first_section();
    r.ch.forward().unwrap();
    assert_eq!(r.ch.forward().unwrap(), Forward::Entry("a".into()));
    r.read("Three.");
    r.stays_idle();
}

#[test]
fn forward_inside_an_item_goes_to_its_next_chunk() {
    let r = Rig::two();
    r.speak("a", "First part. Second part.");
    r.speak("a", "After.");
    r.wait_for("First part.");
    r.out.start();
    assert_eq!(r.ch.forward().unwrap(), Forward::Chunk("a".into()));
    r.read("Second part.");
    r.read("After.");
    r.stays_idle();
}

#[test]
fn forward_on_the_last_section_keeps_reading_it() {
    let r = Rig::two();
    r.speak("a", "One.");
    r.speak("b", "Beta one.");
    r.wait_for("One.");
    r.out.start();
    assert_eq!(r.ch.forward().unwrap(), Forward::End("a".into()));
    assert_eq!(r.playing().as_deref(), Some("One."), "not cut");
    r.read("One.");
    r.read("Beta.");
    r.read("Beta one.");
    r.stays_idle();
}

#[test]
fn forward_while_idle_does_nothing() {
    let r = Rig::two();
    assert_eq!(r.ch.forward().unwrap(), Forward::Nothing);
    r.stays_idle();
}

#[test]
fn forward_then_next_channel_and_back_resumes_where_it_stopped() {
    // A step forward is not a replay: coming back with next_channel
    // resumes the cut section, not the message from the top.
    let r = on_the_first_section();
    r.speak("b", "Beta one.");
    assert_eq!(r.ch.forward().unwrap(), Forward::Entry("a".into()));
    r.wait_for("Two.");
    r.out.start();
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("b"));
    r.read("Beta.");
    r.read("Beta one.");
    r.stays_idle();
    assert_eq!(r.ch.next_channel().unwrap().as_deref(), Some("a"));
    r.read("Alpha.");
    r.read("Two.");
    r.read("Three.");
    r.stays_idle();
}

/// A latest-policy channel: "Old one." playing, "New one." replaced it in
/// the batch.
fn on_a_replaced_entry() -> Rig {
    let r = Rig::new();
    r.ch.open("a", None, None, Some(Policy::Latest)).unwrap();
    r.speak("a", "Old one.");
    r.wait_for("Old one.");
    r.out.start();
    r.speak("a", "New one.");
    r
}

#[test]
fn back_on_an_entry_that_left_the_batch_reads_the_batch_from_the_top() {
    let r = on_a_replaced_entry();
    assert_eq!(r.ch.back().unwrap(), Back::First("a".into()));
    r.read("New one.");
    r.stays_idle();
}

#[test]
fn forward_on_an_entry_that_left_the_batch_goes_to_the_unread_one() {
    let r = on_a_replaced_entry();
    assert_eq!(r.ch.forward().unwrap(), Forward::Entry("a".into()));
    r.read("New one.");
    r.stays_idle();
}

#[test]
fn an_interrupt_into_a_muted_channel_cuts_nothing() {
    let r = Rig::two();
    r.ch.set_muted("b", true).unwrap();
    r.speak("a", "From alpha.");
    r.wait_for("From alpha.");
    r.out.start();
    let s = r.ch.speak("b", "Urgent beta.", None, true, None).unwrap();
    assert_eq!(s.item_id, None, "a muted channel is not read");
    assert_eq!(r.playing().as_deref(), Some("From alpha."), "not cut");
    r.out.finish();
    r.stays_idle();
    r.ch.set_muted("b", false).unwrap();
    r.read("Beta.");
    r.read("Urgent beta.");
    r.stays_idle();
}

#[test]
fn an_interrupt_with_nothing_speakable_still_cuts_and_reads_the_cut_entry_once() {
    let r = Rig::two();
    r.ch.set_announce(false);
    r.speak("a", "From alpha.");
    r.wait_for("From alpha.");
    r.out.start();
    r.ch.speak("b", "***", None, true, None).unwrap();
    // The cut alpha message was not heard: it is read again, once.
    r.read("From alpha.");
    r.stays_idle();
}

/// A queue channel `a` with four entries; the second one is being read and
/// the entries at `aside` (0-based) are set aside.
fn with_entries_aside(aside: &[usize]) -> Rig {
    let r = Rig::new();
    r.ch.open("a", None, None, Some(Policy::Queue)).unwrap();
    let ids: Vec<u64> = [
        "One is here.",
        "Two is here.",
        "Three is here.",
        "Four is here.",
    ]
    .iter()
    .map(|t| r.ch.speak("a", t, None, false, None).unwrap().entry)
    .collect();
    r.read("One is here.");
    r.wait_for("Two is here.");
    for &i in aside {
        assert!(r.ch.set_aside("a", ids[i], true));
    }
    r
}

#[test]
fn forward_passes_over_an_entry_set_aside() {
    let r = with_entries_aside(&[2]);
    assert_eq!(r.ch.forward().unwrap(), Forward::Entry("a".into()));
    r.wait_for("Four is here.");
}

#[test]
fn forward_with_only_set_aside_entries_left_keeps_reading() {
    let r = with_entries_aside(&[0, 2, 3]);
    let loaded = r.out.loaded();
    assert_eq!(r.ch.forward().unwrap(), Forward::End("a".into()));
    assert_eq!(r.out.loaded(), loaded, "the entry read is not cut");
    assert_eq!(r.playing().as_deref(), Some("Two is here."));
}

#[test]
fn back_passes_over_an_entry_set_aside() {
    let r = with_entries_aside(&[1]);
    // The entry being read was set aside meanwhile: on to the third.
    r.read("Two is here.");
    r.wait_for("Three is here.");
    assert_eq!(r.ch.back().unwrap(), Back::Entry("a".into()));
    r.wait_for("One is here.");
}

#[test]
fn back_with_only_set_aside_entries_before_starts_the_entry_again() {
    let r = with_entries_aside(&[0, 2, 3]);
    let loaded = r.out.loaded();
    assert_eq!(r.ch.back().unwrap(), Back::First("a".into()));
    r.wait_for("Two is here.");
    assert_ne!(r.out.loaded(), loaded, "read again from its start");
}

#[test]
fn back_on_a_first_entry_set_aside_meanwhile_starts_it_again() {
    let r = with_entries_aside(&[0, 1]);
    assert_eq!(r.ch.back().unwrap(), Back::First("a".into()));
    r.wait_for("Two is here.");
}

// -- A pause holds when the paused item is cut -------------------------------

/// Alpha's message is paused; Beta has unread text.
fn alpha_paused_beta_waiting() -> Rig {
    let r = Rig::two();
    r.speak("a", "From alpha.");
    r.wait_for("From alpha.");
    r.out.start();
    r.speak("b", "From beta.");
    r.ch.control(Control::Pause, None).unwrap();
    r
}

/// Beta is next, waits for Play, and is then read whole.
fn beta_waits_for_play(r: &Rig) {
    let end = Instant::now() + TIMEOUT;
    while r.playing().as_deref() != Some("Beta.") {
        assert!(Instant::now() < end, "playing {:?}", r.playing());
        std::thread::sleep(Duration::from_millis(2));
    }
    std::thread::sleep(Duration::from_millis(50));
    assert!(r.reader().state().unwrap().paused, "still paused");
    assert_eq!(r.out.loaded(), None, "nothing is heard");
    r.ch.control(Control::Play, None).unwrap();
    r.read("Beta.");
    r.read("From beta.");
    r.stays_idle();
}

#[test]
fn closing_the_paused_channel_keeps_the_pause_for_the_next_one() {
    let r = alpha_paused_beta_waiting();
    r.ch.close("a").unwrap();
    beta_waits_for_play(&r);
}

#[test]
fn muting_the_paused_channel_keeps_the_pause_for_the_next_one() {
    let r = alpha_paused_beta_waiting();
    r.ch.set_muted("a", true).unwrap();
    beta_waits_for_play(&r);
}

#[test]
fn skipping_a_paused_item_keeps_the_pause_for_the_next_channel() {
    for (action, channel) in [
        (Control::Skip, None),
        (Control::Skip, Some("a")),
        // On the last chunk `next` is `skip`.
        (Control::Next, None),
    ] {
        let r = alpha_paused_beta_waiting();
        r.ch.control(action, channel).unwrap();
        beta_waits_for_play(&r);
        // The skipped message counts as read.
        assert_eq!(r.ch.pending(), 0);
    }
}

#[test]
fn cutting_a_paused_item_with_nothing_left_is_idle_and_unpaused() {
    let cuts: [fn(&Rig); 3] = [
        |r| r.ch.close("a").unwrap(),
        |r| r.ch.set_muted("a", true).unwrap(),
        |r| r.ch.control(Control::Skip, None).unwrap(),
    ];
    for cut in cuts {
        let r = Rig::two();
        r.speak("a", "From alpha.");
        r.wait_for("From alpha.");
        r.ch.control(Control::Pause, None).unwrap();
        cut(&r);
        r.wait_idle();
        assert!(!r.reader().state().unwrap().paused);
        r.speak("b", "From beta.");
        r.read("Beta.");
        r.read("From beta.");
        r.stays_idle();
    }
}

#[test]
fn cutting_a_paused_item_keeps_queued_core_text_first() {
    let r = alpha_paused_beta_waiting();
    r.reader()
        .speak("Core text.", QueueMode::Append, false, None)
        .unwrap();
    r.ch.close("a").unwrap();
    let s = r.reader().state().unwrap();
    assert_eq!(s.now_playing.map(|n| n.text).as_deref(), Some("Core text."));
    assert!(s.paused);
    r.ch.control(Control::Play, None).unwrap();
    r.read("Core text.");
    r.read("Beta.");
    r.read("From beta.");
    r.stays_idle();
}

// -- A muted channel is not replayed -----------------------------------------

#[test]
fn a_restart_of_a_muted_channel_leaves_the_channel_being_read_alone() {
    let r = Rig::two();
    r.speak("b", "From beta.");
    r.read("From beta.");
    r.wait_idle();
    r.ch.set_muted("b", true).unwrap();
    r.speak("a", "From alpha.");
    r.read("Alpha.");
    r.wait_for("From alpha.");
    let loaded = r.out.loaded();
    r.ch.control(Control::Restart, Some("b")).unwrap();
    assert!(!r.ch.read_from("b", None).unwrap());
    assert_eq!(r.out.loaded(), loaded, "not cut, not restarted");
    assert_eq!(r.playing().as_deref(), Some("From alpha."));
    r.read("From alpha.");
    r.stays_idle();
}

#[test]
fn restart_with_the_engaged_channel_muted_reads_nothing() {
    let r = Rig::two();
    r.reader()
        .speak("Core text.", QueueMode::Append, false, None)
        .unwrap();
    r.read("Core text.");
    r.speak("a", "From alpha.");
    r.read("From alpha.");
    r.wait_idle();
    r.ch.set_muted("a", true).unwrap();
    r.ch.control(Control::Restart, None).unwrap();
    r.stays_idle();
    // Unmuted it is not left half replayed.
    r.ch.set_muted("a", false).unwrap();
    r.stays_idle();
}
