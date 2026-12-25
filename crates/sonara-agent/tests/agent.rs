//! `Agent` over real `Channels` and a real `ReaderHandle` (fake engine,
//! `TestOutput`): the test decides when each chunk ends. Ported product
//! rules from the Python daemon tests: one message always the last, late
//! text after a new turn dropped, the pause stays on when another channel
//! gets a new turn, decisions read with priority, earcons and mute levels.
use sonara_agent::earcon::Library;
use sonara_agent::{
    Agent, Ask, AskKind, Back, BackgroundPolicy, Channels, Config, Earcon, FlushScope, Forward,
    Section, Settings, Shown, ShownMove, Skip, Step, Summarizer, SummarySettings, Verbosity,
};
use sonara_audio::{OutputCall, TestOutput};
use sonara_channels::{Config as ChannelsConfig, Control, Flushed, Policy};
use sonara_engine::fake::FakeEngine;
use sonara_engine::{wav, PcmChunk};
use sonara_reader::{Config as ReaderConfig, ReaderHandle, Registry};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(10);

struct Rig {
    agent: Agent,
    out: TestOutput,
}

impl Rig {
    fn with(settings: Settings, summarizer: Option<Arc<dyn Summarizer>>) -> Rig {
        Self::forgetting(settings, summarizer, sonara_agent::FORGET_AFTER)
    }

    fn forgetting(
        settings: Settings,
        summarizer: Option<Arc<dyn Summarizer>>,
        forget_after: Duration,
    ) -> Rig {
        Self::build(settings, summarizer, forget_after, false, None)
    }

    /// Switch announcements on (the Python plugin's), with `earcons` as
    /// the earcon library (default: the bundled clips).
    fn announcing(earcons: Option<Arc<Library>>) -> Rig {
        Self::build(
            Settings::default(),
            None,
            sonara_agent::FORGET_AFTER,
            true,
            earcons,
        )
    }

    fn build(
        settings: Settings,
        summarizer: Option<Arc<dyn Summarizer>>,
        forget_after: Duration,
        announce: bool,
        earcons: Option<Arc<Library>>,
    ) -> Rig {
        Self::on(
            Arc::new(FakeEngine::new()),
            settings,
            summarizer,
            forget_after,
            announce,
            earcons,
        )
    }

    fn on(
        engine: Arc<FakeEngine>,
        settings: Settings,
        summarizer: Option<Arc<dyn Summarizer>>,
        forget_after: Duration,
        announce: bool,
        earcons: Option<Arc<Library>>,
    ) -> Rig {
        let registry = Registry::default();
        registry.register(engine).unwrap();
        let (out, rx) = TestOutput::new();
        let reader =
            ReaderHandle::new(ReaderConfig::new(registry).with_output(Box::new(out.clone()), rx))
                .unwrap();
        let channels = Channels::new(
            reader,
            ChannelsConfig {
                announce,
                ..ChannelsConfig::default()
            },
        )
        .unwrap();
        for (id, label) in [("a", "Alpha"), ("b", "Beta")] {
            channels
                .open(id, Some(label.into()), None, Some(Policy::Latest))
                .unwrap();
        }
        let agent = Agent::new(
            channels,
            Config {
                settings,
                summarizer,
                forget_after,
                earcons: earcons.unwrap_or_else(|| Arc::new(Library::bundled())),
            },
        )
        .unwrap();
        Rig { agent, out }
    }

    fn new() -> Rig {
        Self::with(Settings::default(), None)
    }

    fn reader(&self) -> &ReaderHandle {
        self.agent.channels().reader()
    }

    fn playing(&self) -> Option<String> {
        self.reader().state().unwrap().now_playing.map(|n| n.text)
    }

    fn paused(&self) -> bool {
        self.reader().state().unwrap().paused
    }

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

    fn read(&self, text: &str) {
        self.wait_for(text);
        self.out.start();
        self.out.finish();
    }

    fn stays_idle(&self) {
        let end = Instant::now() + TIMEOUT;
        while self.playing().is_some() || !self.agent.channels().is_idle() {
            assert!(Instant::now() < end, "still playing {:?}", self.playing());
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(self.playing(), None);
    }

    fn stream(&self, ch: &str, delta: &str, index: u32, t: Option<f64>) -> bool {
        self.agent.stream(ch, None, delta, index, true, t).unwrap()
    }

    fn clips(&self) -> usize {
        self.out
            .calls()
            .iter()
            .filter(|c| matches!(c, OutputCall::PlayClip { .. }))
            .count()
    }
}

/// The evidence of 2026-10-04 (#235): a reply of 18 sentences in read mode
/// `done` was 18 requests. With an engine that takes whole messages it is
/// one entry, one item, one synthesis; in sentence mode still 18. Up
/// (Restart) replays the whole message.
#[test]
fn a_done_reply_is_one_synthesis_with_an_engine_that_takes_whole_messages() {
    let words = [
        "one",
        "two",
        "three",
        "four",
        "five",
        "six",
        "seven",
        "eight",
        "nine",
        "ten",
        "eleven",
        "twelve",
        "thirteen",
        "fourteen",
        "fifteen",
        "sixteen",
        "seventeen",
        "eighteen",
    ];
    let sentences: Vec<String> = words.iter().map(|w| format!("This is line {w}.")).collect();
    let reply = format!(
        "{}\n\n{}",
        sentences[..9].join(" "),
        sentences[9..].join(" ")
    );
    for (mode, want) in [
        (sonara_engine::SendMode::Message, 1),
        (sonara_engine::SendMode::Sentence, 18),
    ] {
        let engine = Arc::new(FakeEngine::with_send_mode(mode));
        let settings = Settings {
            read_mode: sonara_agent::ReadMode::Done,
            ..Default::default()
        };
        let r = Rig::on(
            engine.clone(),
            settings,
            None,
            sonara_agent::FORGET_AFTER,
            false,
            None,
        );
        r.agent.turn_start("a", None, Some(1.0)).unwrap();
        for s in reply.split_inclusive('.') {
            r.agent.stream("a", None, s, 0, false, Some(1.0)).unwrap();
        }
        r.agent.stream("a", None, "", 0, true, Some(1.0)).unwrap();
        assert_eq!(engine.syntheses(), 0, "{mode:?}: held until the turn end");
        r.agent.turn_end("a", None, Some(1.0)).unwrap();
        if want == 1 {
            r.read(&reply);
            r.stays_idle();
            assert_eq!(engine.texts(), vec![reply.clone()]);
            // Up replays the whole message (a new item, the same text).
            r.agent.channels().control(Control::Restart, None).unwrap();
            r.read(&reply);
        } else {
            for s in &sentences {
                r.read(s);
            }
        }
        r.stays_idle();
        assert_eq!(
            engine.texts().len(),
            if want == 1 { 2 } else { 18 },
            "{mode:?}: {:?}",
            engine.texts()
        );
        if want == 1 {
            assert_eq!(engine.texts()[1], reply, "the replay is the whole message");
        }
    }
}

#[test]
fn a_turn_is_read_sentence_by_sentence_in_its_channel() {
    let r = Rig::new();
    assert!(r.agent.turn_start("a", None, Some(1.0)).unwrap());
    r.stream("a", "One is here. Two is here.", 0, Some(1.0));
    r.read("One is here.");
    r.read("Two is here.");
    r.stays_idle();
}

#[test]
fn a_new_turn_replaces_what_is_left_of_the_last_one() {
    // One message, always the last: the old turn's item is cut and its
    // unread text dropped; the new turn is read.
    let r = Rig::new();
    r.agent.turn_start("a", None, Some(1.0)).unwrap();
    r.stream("a", "Old one. Old two.", 0, Some(1.0));
    r.wait_for("Old one.");
    r.agent.turn_start("a", None, Some(5.0)).unwrap();
    r.stream("a", "New answer.", 0, Some(5.0));
    r.read("New answer.");
    r.stays_idle();
}

#[test]
fn late_text_from_the_previous_turn_is_never_read() {
    // #174
    let r = Rig::new();
    r.agent.turn_start("a", None, Some(105.0)).unwrap();
    assert!(!r.stream("a", "Old tail.", 1, Some(104.0)));
    assert!(!r.agent.turn_end("a", None, Some(104.5)).unwrap());
    assert_eq!(r.clips(), 0, "the old turn's end plays no chime");
    r.stays_idle();
    assert!(r.stream("a", "New text.", 0, Some(106.0)));
    r.read("New text.");
}

#[test]
fn the_pause_stays_on_when_another_channel_gets_a_new_turn() {
    // upstream #69 (test_background_prompt_keeps_the_foreground_voice_paused
    // and test_own_prompt_still_auto_resumes_the_paused_voice)
    let r = Rig::new();
    r.stream("a", "Alpha speaks.", 0, None);
    r.wait_for("Alpha speaks.");
    r.out.start();
    r.agent.channels().control(Control::Pause, None).unwrap();
    assert!(r.paused());
    r.agent.turn_start("b", None, Some(2.0)).unwrap();
    r.stream("b", "Beta speaks.", 0, Some(2.0));
    assert!(r.paused(), "another channel's turn keeps the pause");
    assert_eq!(r.playing().as_deref(), Some("Alpha speaks."));
    // The engaged channel's own new turn cuts its item and un-pauses; the
    // waiting channel is read, then the new turn (no channel is preferred
    // over another without a decision or focus).
    r.agent.turn_start("a", None, Some(3.0)).unwrap();
    r.stream("a", "Alpha again.", 0, Some(3.0));
    r.wait_for("Beta speaks.");
    assert!(!r.paused());
    r.read("Beta speaks.");
    r.read("Alpha again.");
    r.stays_idle();
}

#[test]
fn a_decision_in_another_session_waits_for_the_message_being_read() {
    // #305: one entry per sentence (Kokoro) made the old preemption
    // (test_background_decision_preempts_current_reader) cut a message.
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    r.wait_for("One is here.");
    let mut ask = Ask::new(AskKind::Question, "Deploy now?");
    ask.options = vec![sonara_agent::Choice {
        label: "Yes".into(),
        description: None,
    }];
    r.agent.ask("b", &ask).unwrap();
    assert_eq!(r.playing().as_deref(), Some("One is here."), "not cut");
    r.read("One is here.");
    r.read("Two is here.");
    r.read("Deploy now?");
    r.read("Option 1: Yes.");
    r.stays_idle();
}

#[test]
fn earcons_are_mixed_over_speech_and_reported() {
    let r = Rig::new();
    let heard = r.agent.subscribe();
    r.stream("a", "Speaking now.", 0, None);
    r.wait_for("Speaking now.");
    r.out.start();
    r.agent.turn_end("a", None, None).unwrap();
    let clip = Earcon::TurnDone.clip();
    assert!(r.out.calls().contains(&OutputCall::PlayClip {
        samples: clip.samples.len(),
        sample_rate: clip.sample_rate,
    }));
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    assert_eq!(r.playing().as_deref(), Some("Speaking now."), "not cut");
    r.agent.earcon(Earcon::Nav).unwrap();
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::Nav);
}

/// The index of the first clip and of the last `Play` in the output calls.
fn first_clip_and_last_play(out: &TestOutput) -> (usize, usize) {
    let calls = out.calls();
    let clip = calls
        .iter()
        .position(|c| matches!(c, OutputCall::PlayClip { .. }))
        .expect("a clip played");
    let play = calls
        .iter()
        .rposition(|c| matches!(c, OutputCall::Play { .. }))
        .expect("an item played");
    (clip, play)
}

#[test]
fn an_automatic_session_switch_chimes_then_says_session_changed() {
    // Python daemon/__init__.py "{0}." and the router's
    // session_change item: the chime first, then the announcement.
    let r = Rig::announcing(None);
    let heard = r.agent.subscribe();
    r.stream("a", "From alpha.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.read("From alpha.");
    assert!(heard.try_recv().is_err(), "no chime before the switch");
    r.wait_for("Beta.");
    let (clip, play) = first_clip_and_last_play(&r.out);
    assert!(clip < play, "the earcon goes before the announcement");
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    let c = Earcon::SessionChange.clip();
    assert!(r.out.calls().contains(&OutputCall::PlayClip {
        samples: c.samples.len(),
        sample_rate: c.sample_rate,
    }));
    r.out.start();
    r.out.finish();
    r.read("From beta.");
    r.stays_idle();
    assert!(heard.try_recv().is_err(), "one chime per switch");
}

#[test]
fn a_question_in_another_session_after_the_last_reader_closed_is_announced() {
    // #241, the log of 2026-10-04 23:29:55: a session read, ended
    // (channel_close), and a question in another session was read without
    // "Session changed".
    let r = Rig::announcing(None);
    let heard = r.agent.subscribe();
    r.stream("a", "ok", 0, None);
    r.read("ok");
    r.stays_idle();
    r.agent.close("a").unwrap();
    r.agent
        .ask("b", &Ask::new(AskKind::Question, "Red or blue?"))
        .unwrap();
    r.wait_for("Beta.");
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::Choice);
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    r.out.start();
    r.out.finish();
    r.read("Red or blue?");
    r.stays_idle();
    assert!(heard.try_recv().is_err(), "one chime per switch");
}

#[test]
fn a_session_without_a_name_is_announced_as_session_changed() {
    // #241: a channel with no label yet is still announced, without a name.
    let r = Rig::announcing(None);
    let heard = r.agent.subscribe();
    r.stream("a", "From alpha.", 0, None);
    r.read("From alpha.");
    r.stream("c", "From a new session.", 0, None);
    r.wait_for("Session changed.");
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    r.out.start();
    r.out.finish();
    r.read("From a new session.");
    r.stays_idle();
    assert_eq!(
        r.agent.channels().next_channel().unwrap().as_deref(),
        Some("a")
    );
    r.read("Alpha, reading again.");
    r.read("From alpha.");
    assert_eq!(
        r.agent.channels().next_channel().unwrap().as_deref(),
        Some("c")
    );
    r.read("Session changed, reading again.");
}

#[test]
fn a_manual_session_switch_chimes_then_says_session_changed_reading_again() {
    let r = Rig::announcing(None);
    let heard = r.agent.subscribe();
    r.stream("a", "From alpha.", 0, None);
    r.read("From alpha.");
    r.stays_idle();
    r.stream("b", "From beta.", 0, None);
    r.read("Beta.");
    r.read("From beta.");
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    r.stays_idle();
    let before = r.clips();
    assert_eq!(
        r.agent.channels().next_channel().unwrap().as_deref(),
        Some("a")
    );
    r.wait_for("Alpha, reading again.");
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    assert_eq!(r.clips(), before + 1);
    r.out.start();
    r.out.finish();
    r.read("From alpha.");
}

#[test]
fn custom_earcons_replace_the_bundled_clips() {
    let dir = std::env::temp_dir().join(format!("sonara-agent-earcons-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    for (name, rate) in [("session_change", 8_000), ("turn_done", 12_000)] {
        let pcm = PcmChunk {
            samples: (0..rate / 10)
                .map(|i| if i % 16 < 8 { 9000 } else { -9000 })
                .collect(),
            sample_rate: rate,
            channels: 1,
        };
        std::fs::write(dir.join(format!("{name}.wav")), wav::encode(&pcm)).unwrap();
    }
    struct Cleanup(std::path::PathBuf);
    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _cleanup = Cleanup(dir.clone());
    let lib = Arc::new(Library::new(dir.clone(), None));
    let r = Rig::announcing(Some(lib));
    r.stream("a", "From alpha.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.read("From alpha.");
    r.wait_for("Beta.");
    assert!(r.out.calls().contains(&OutputCall::PlayClip {
        samples: 800,
        sample_rate: 8_000,
    }));
    // turn_done waits for the session_change clip to end (#238).
    let heard = r.agent.subscribe();
    r.agent.turn_end("b", None, None).unwrap();
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    assert!(r.out.calls().contains(&OutputCall::PlayClip {
        samples: 1200,
        sample_rate: 12_000,
    }));
    assert_eq!(
        r.agent.earcons().custom(),
        [Earcon::TurnDone, Earcon::SessionChange]
    );
}

#[test]
fn the_question_s_permission_prompt_is_suppressed() {
    let r = Rig::new();
    let heard = r.agent.subscribe();
    r.agent
        .ask("a", &Ask::new(AskKind::Question, "Pick?"))
        .unwrap();
    assert!(r.agent.awaiting("a"));
    r.agent
        .ask(
            "a",
            &Ask::new(AskKind::Permission, "Claude needs your permission"),
        )
        .unwrap();
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Earcon::Choice]);
    r.read("Pick?");
    r.stays_idle();
}

/// Tools are not announced (the runtime's default verbosity).
fn quiet_tools() -> Rig {
    let settings = Settings {
        verbosity: Verbosity::SkipCode,
        ..Settings::default()
    };
    Rig::with(settings, None)
}

#[test]
fn a_subagents_tool_leaves_the_main_agents_question_waiting() {
    let r = quiet_tools();
    let heard = r.agent.subscribe();
    r.agent
        .ask("a", &Ask::new(AskKind::Question, "Pick?"))
        .unwrap();
    r.read("Pick?");
    r.agent
        .tool_from("a", "Bash", "ls", true, Some(5.0))
        .unwrap();
    assert!(r.agent.awaiting("a"));
    // Its own permission prompt stays silent, and Up reads the question.
    r.agent
        .ask(
            "a",
            &Ask::new(AskKind::Permission, "Claude needs your permission"),
        )
        .unwrap();
    assert_eq!(heard.try_iter().collect::<Vec<_>>(), [Earcon::Choice]);
    r.stays_idle();
    r.agent
        .channels()
        .control(Control::Restart, Some("a"))
        .unwrap();
    r.read("Pick?");
}

#[test]
fn a_subagents_tool_after_the_turn_end_starts_no_new_turn() {
    let r = Rig::with(
        Settings {
            verbosity: Verbosity::SkipCode,
            ..done()
        },
        None,
    );
    r.stream("a", "The reply.", 0, None);
    r.agent.turn_end("a", None, None).unwrap();
    r.read("The reply.");
    r.agent.tool_from("a", "Bash", "ls", true, None).unwrap();
    // Late prose of the turn that ended is read, not held for another end.
    r.stream("a", "Late text.", 1, None);
    r.read("Late text.");
}

#[test]
fn a_tool_that_started_before_a_question_and_arrives_after_it_changes_nothing() {
    let r = quiet_tools();
    let mut ask = Ask::new(AskKind::Question, "Pick?");
    ask.t = Some(10.0);
    r.agent.ask("a", &ask).unwrap();
    r.read("Pick?");
    assert!(!r
        .agent
        .tool_from("a", "Bash", "ls", false, Some(9.0))
        .unwrap());
    assert!(r.agent.awaiting("a"));
    r.stays_idle();
    r.agent
        .channels()
        .control(Control::Restart, Some("a"))
        .unwrap();
    r.read("Pick?");
    // One that started after it means the question was answered.
    assert!(r
        .agent
        .tool_from("a", "Bash", "ls", false, Some(11.0))
        .unwrap());
    assert!(!r.agent.awaiting("a"));
}

#[test]
fn mute_levels_silence_speech_then_earcons() {
    let r = Rig::new();
    let heard = r.agent.subscribe();
    r.stream("a", "One is here. Two is here.", 0, None);
    r.wait_for("One is here.");
    r.agent.set_mute_level(1).unwrap();
    r.stays_idle();
    r.stream("a", "Muted text.", 1, None);
    r.agent.turn_end("a", None, None).unwrap();
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    r.stays_idle();
    r.agent.set_mute_level(2).unwrap();
    r.agent.turn_end("a", None, None).unwrap();
    r.agent.earcon(Earcon::Nav).unwrap();
    assert!(heard.try_recv().is_err(), "super muted: no beeps");
    assert!(r.agent.set_mute_level(3).is_err());
    r.agent.set_mute_level(0).unwrap();
    r.agent.turn_start("a", None, None).unwrap();
    r.stream("a", "Back again.", 0, None);
    r.read("Back again.");
}

#[test]
fn an_answer_skips_the_backlog_and_cuts_the_channels_item() {
    let r = Rig::new();
    r.stream("a", "Stale one. Stale two.", 0, None);
    r.wait_for("Stale one.");
    r.agent.answered("a").unwrap();
    r.stays_idle();
    r.stream("a", "After the answer.", 1, None);
    r.read("After the answer.");
}

#[test]
fn closing_forgets_the_channel() {
    let r = Rig::new();
    r.stream("a", "Some text.", 0, None);
    r.wait_for("Some text.");
    r.agent.close("a").unwrap();
    r.stays_idle();
    assert!(r.agent.channels().channel("a").is_none());
    assert!(r.agent.close("").is_err());
}

struct Fake {
    answer: Option<String>,
    seen: Mutex<Vec<String>>,
}

impl Summarizer for Fake {
    fn summarize(&self, text: &str, s: &SummarySettings) -> Result<String, String> {
        self.seen
            .lock()
            .unwrap()
            .push(format!("{}:{text}", s.model));
        self.answer.clone().ok_or_else(|| "no summary".into())
    }
}

fn summary_rig(answer: Option<&str>) -> (Rig, Arc<Fake>) {
    let fake = Arc::new(Fake {
        answer: answer.map(str::to_string),
        seen: Mutex::new(Vec::new()),
    });
    let settings = Settings {
        summaries: SummarySettings {
            enabled: true,
            settle_ms: 0,
            model: "test-model".into(),
            ..SummarySettings::default()
        },
        ..Settings::default()
    };
    let r = Rig::with(settings, Some(fake.clone() as Arc<dyn Summarizer>));
    (r, fake)
}

const LONG: &str = "This filler sentence carries the turn well past the threshold. \
This filler sentence carries the turn well past the threshold. \
This filler sentence carries the turn well past the threshold. \
This filler sentence carries the turn well past the threshold. \
This filler sentence carries the turn well past the threshold.";

#[test]
fn a_summary_is_read_at_the_end_of_a_long_turn() {
    let (r, fake) = summary_rig(Some("I did the **work**."));
    r.agent.turn_start("a", None, None).unwrap();
    r.stream("a", LONG, 0, None);
    r.stays_idle();
    r.agent.turn_end("a", None, None).unwrap();
    r.read("I did the work.");
    r.stays_idle();
    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].starts_with("test-model:This filler"));
}

/// A summarizer that answers only when the test lets it.
struct Gated {
    go: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Summarizer for Gated {
    fn summarize(&self, _text: &str, _s: &SummarySettings) -> Result<String, String> {
        let _ = self.go.lock().unwrap().recv();
        Ok("The recap.".into())
    }
}

#[test]
fn a_summary_in_flight_is_work_the_idle_checks_wait_for() {
    // Review finding 45: nothing plays and the channels are idle while
    // the summarizer runs, yet the turn is not read yet: the idle exit
    // and a takeover must not drop it.
    let (go, rx) = std::sync::mpsc::channel();
    let settings = Settings {
        summaries: SummarySettings {
            enabled: true,
            settle_ms: 0,
            model: "test-model".into(),
            ..SummarySettings::default()
        },
        ..Settings::default()
    };
    let gated = Arc::new(Gated { go: Mutex::new(rx) });
    let r = Rig::with(settings, Some(gated as Arc<dyn Summarizer>));
    assert!(!r.agent.has_work());
    r.agent.turn_start("a", None, None).unwrap();
    r.stream("a", LONG, 0, None);
    r.agent.turn_end("a", None, None).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(r.playing(), None);
    assert!(r.agent.channels().is_idle());
    assert!(r.agent.has_work(), "the summary is still out");
    go.send(()).unwrap();
    r.read("The recap.");
    r.stays_idle();
    assert!(!r.agent.has_work());
}

#[test]
fn a_failed_lead_in_summary_reads_the_lead_in_and_a_skipped_one_does_not() {
    for (skip, lead_in) in [(false, true), (true, false)] {
        struct Failing(bool);
        impl Summarizer for Failing {
            fn summarize(&self, _: &str, _: &SummarySettings) -> Result<String, String> {
                Err(if self.0 {
                    sonara_agent::summarizer::SKIPPED.into()
                } else {
                    "exit 1".into()
                })
            }
        }
        let settings = Settings {
            summaries: SummarySettings {
                enabled: true,
                settle_ms: 0,
                ..SummarySettings::default()
            },
            ..Settings::default()
        };
        let r = Rig::with(settings, Some(Arc::new(Failing(skip))));
        r.stream("a", "Two ways to go.", 0, None);
        r.agent
            .ask("a", &Ask::new(AskKind::Question, "Which one?"))
            .unwrap();
        if lead_in {
            r.read("Two ways to go.");
        }
        r.read("Which one?");
        r.stays_idle();
    }
}

#[test]
fn a_failed_summary_reads_the_raw_turn() {
    let (r, _) = summary_rig(None);
    let chimes = r.agent.subscribe();
    r.stream("a", LONG, 0, None);
    r.agent.turn_end("a", None, None).unwrap();
    assert_eq!(chimes.recv_timeout(TIMEOUT), Ok(Earcon::TurnDone));
    assert_eq!(chimes.recv_timeout(TIMEOUT), Ok(Earcon::SummaryFailed));
    for _ in 0..5 {
        r.read("This filler sentence carries the turn well past the threshold.");
    }
    r.stays_idle();
}

#[test]
fn summaries_cannot_be_turned_on_without_a_summarizer() {
    let r = Rig::new();
    let on = SummarySettings {
        enabled: true,
        ..SummarySettings::default()
    };
    assert_eq!(
        r.agent.set_summaries(on),
        Err(sonara_agent::Error::NoSummarizer)
    );
    let (r, _) = summary_rig(Some("x"));
    let bad = SummarySettings {
        timeout_s: 5,
        ..SummarySettings::default()
    };
    assert!(r.agent.set_summaries(bad).is_err());
}

// -- background policy (#195), per-channel mute (#196), dead sessions and
// -- earcon subscribers (#197) ------------------------------------------

fn policy(p: BackgroundPolicy) -> Settings {
    Settings {
        background: p,
        ..Settings::default()
    }
}

#[test]
fn earcon_only_reads_the_focused_session_and_chimes_for_the_others() {
    // sessions.py earcon_only (the Python default): a background session's
    // prose and decisions are not read; its earcons play.
    let r = Rig::with(policy(BackgroundPolicy::EarconOnly), None);
    assert!(r.agent.channels().focus_only());
    let earcons = r.agent.subscribe();
    r.agent.channels().focus("a").unwrap();
    r.stream("b", "Background prose.", 0, None);
    r.agent
        .ask("b", &Ask::new(AskKind::Question, "Background question?"))
        .unwrap();
    assert_eq!(earcons.recv_timeout(TIMEOUT).unwrap(), Earcon::Choice);
    r.agent.turn_end("b", None, None).unwrap();
    assert_eq!(earcons.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    r.stays_idle();
    r.stream("a", "Foreground prose.", 0, None);
    r.read("Foreground prose.");
    r.stays_idle();
    // The user prompts the other session: its waiting text is read.
    r.agent.channels().focus("b").unwrap();
    r.read("Background prose.");
    r.read("Background question?");
    r.stays_idle();
}

#[test]
fn policy_all_reads_every_session() {
    let r = Rig::with(policy(BackgroundPolicy::All), None);
    assert!(!r.agent.channels().focus_only());
    r.agent.channels().focus("a").unwrap();
    r.stream("b", "Background prose.", 0, None);
    r.read("Background prose.");
    r.stays_idle();
}

#[test]
fn switching_the_policy_to_all_releases_waiting_text() {
    let r = Rig::new();
    assert_eq!(r.agent.settings().background, BackgroundPolicy::EarconOnly);
    r.agent.channels().focus("a").unwrap();
    r.stream("b", "Was waiting.", 0, None);
    r.stays_idle();
    r.agent
        .set_background_policy(BackgroundPolicy::All)
        .unwrap();
    assert_eq!(r.agent.settings().background, BackgroundPolicy::All);
    r.read("Was waiting.");
    r.stays_idle();
}

#[test]
fn a_background_sessions_summary_is_read_under_earcon_only() {
    // pipeline.py: a digest delivery is authorized past the policy.
    let fake = Arc::new(Fake {
        answer: Some("Background recap.".into()),
        seen: Mutex::new(Vec::new()),
    });
    let settings = Settings {
        background: BackgroundPolicy::EarconOnly,
        summaries: SummarySettings {
            enabled: true,
            settle_ms: 0,
            ..SummarySettings::default()
        },
        ..Settings::default()
    };
    let r = Rig::with(settings, Some(fake as Arc<dyn Summarizer>));
    r.agent.channels().focus("a").unwrap();
    r.stream("b", LONG, 0, None);
    r.agent.turn_end("b", None, None).unwrap();
    r.read("Background recap.");
    r.stays_idle();
}

#[test]
fn a_muted_session_is_not_read_but_still_chimes() {
    // session_prefs muted (router.py): its items wait unread; earcons play.
    let r = Rig::new();
    let earcons = r.agent.subscribe();
    r.agent.set_channel_muted("a", true).unwrap();
    r.stream("a", "Muted text.", 0, None);
    r.agent.turn_end("a", None, None).unwrap();
    assert_eq!(earcons.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    r.stays_idle();
    r.stream("b", "Other session.", 0, None);
    r.read("Other session.");
    r.stays_idle();
    r.agent.set_channel_muted("a", false).unwrap();
    r.read("Muted text.");
    r.stays_idle();
    assert!(r.agent.set_channel_muted("", true).is_err());
}

#[test]
fn muting_the_session_being_read_cuts_it() {
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    r.wait_for("One is here.");
    r.agent.set_channel_muted("a", true).unwrap();
    r.stays_idle();
}

#[test]
fn forget_frees_a_dead_sessions_turn_at_once() {
    let r = Rig::new();
    r.agent.turn_start("a", None, Some(10.0)).unwrap();
    assert_eq!(r.agent.tracked(), ["a"]);
    r.agent.forget("a").unwrap();
    assert!(r.agent.tracked().is_empty());
    assert!(r.agent.channels().channel("a").is_none());
    r.agent.forget("never-seen").unwrap();
    // A new session with that id starts clean (no old turn start time).
    assert!(r.stream("a", "Fresh.", 0, Some(1.0)));
    r.read("Fresh.");
}

#[test]
fn a_silent_session_is_forgotten_after_the_timeout() {
    // A session that died without SessionEnd: its turn state is freed and
    // its idle channel closed by a later message (Python forget_session).
    let r = Rig::forgetting(Settings::default(), None, Duration::from_millis(100));
    r.agent.turn_start("a", None, Some(10.0)).unwrap();
    r.agent.turn_start("b", None, Some(10.0)).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    r.agent.turn_start("b", None, Some(11.0)).unwrap();
    assert_eq!(r.agent.tracked(), ["b"], "a was forgotten");
    assert!(r.agent.channels().channel("a").is_none());
    assert!(r.agent.channels().channel("b").is_some());
}

#[test]
fn the_focused_sessions_channel_is_kept_when_its_turn_is_freed() {
    let r = Rig::forgetting(Settings::default(), None, Duration::from_millis(100));
    r.agent.channels().focus("a").unwrap();
    r.agent.turn_start("a", None, None).unwrap();
    std::thread::sleep(Duration::from_millis(150));
    r.agent.turn_start("b", None, None).unwrap();
    assert_eq!(r.agent.tracked(), ["b"]);
    assert!(r.agent.channels().channel("a").is_some(), "focused: kept");
}

#[test]
fn earcon_subscribers_that_went_away_are_pruned() {
    let r = Rig::new();
    let kept = r.agent.subscribe();
    for _ in 0..5 {
        drop(r.agent.subscribe());
    }
    let _last = r.agent.subscribe();
    assert_eq!(r.agent.subscribers(), 2, "pruned at subscription");
    drop(_last);
    r.agent.earcon(Earcon::Nav).unwrap();
    assert_eq!(r.agent.subscribers(), 1, "pruned at the earcon");
    assert_eq!(kept.recv_timeout(TIMEOUT).unwrap(), Earcon::Nav);
}

// -- flush: only the session being read (#228) -----------------------------

fn done() -> Settings {
    Settings {
        read_mode: sonara_agent::ReadMode::Done,
        ..Settings::default()
    }
}

#[test]
fn flush_stops_only_the_session_being_read() {
    let r = Rig::new();
    r.stream("a", "Alpha one. Alpha two.", 0, None);
    r.wait_for("Alpha one.");
    r.out.start();
    r.stream("b", "Beta one.", 0, None);
    assert_eq!(
        r.agent.flush().unwrap().flushed,
        Flushed::Channel("a".into())
    );
    r.read("Beta one.");
    r.stays_idle();
    // The rest of the flushed reply is skipped; its next turn is read.
    r.stream("a", "Alpha later.", 1, None);
    r.stays_idle();
    r.agent.turn_start("a", None, None).unwrap();
    r.stream("a", "Alpha next turn.", 0, None);
    r.read("Alpha next turn.");
}

#[test]
fn flush_while_another_session_streams_keeps_its_message() {
    // #228: read mode `done` holds b's turn while it streams; flushing a
    // must not drop it.
    let r = Rig::with(done(), None);
    r.agent
        .stream("b", None, "Beta still arriving.", 0, false, None)
        .unwrap();
    r.agent
        .ask("a", &Ask::new(AskKind::Plan, "Alpha plan."))
        .unwrap();
    r.wait_for("Plan ready.");
    assert_eq!(
        r.agent.flush().unwrap().flushed,
        Flushed::Channel("a".into())
    );
    r.stays_idle();
    r.agent
        .stream("b", None, " Done now.", 0, true, None)
        .unwrap();
    r.agent.turn_end("b", None, None).unwrap();
    r.read("Beta still arriving.");
    r.read("Done now.");
}

#[test]
fn flush_with_nothing_being_read_drops_nothing() {
    let r = Rig::with(done(), None);
    r.stream("a", "Held for the end.", 0, None);
    assert_eq!(r.agent.flush().unwrap().flushed, Flushed::Nothing);
    r.agent.turn_end("a", None, None).unwrap();
    r.read("Held for the end.");
}

// -- flush_scope all: every ready message (#228) ---------------------------

fn scoped(read_mode: sonara_agent::ReadMode, scope: FlushScope) -> Settings {
    Settings {
        read_mode,
        flush_scope: scope,
        background: BackgroundPolicy::All,
        ..Settings::default()
    }
}

#[test]
fn the_flush_scope_is_session_by_default() {
    assert_eq!(Settings::default().flush_scope, FlushScope::Session);
    let r = Rig::new();
    r.agent.set_flush_scope(FlushScope::All);
    assert_eq!(r.agent.settings().flush_scope, FlushScope::All);
}

#[test]
fn flush_scope_session_reads_the_next_session() {
    let r = Rig::with(
        scoped(sonara_agent::ReadMode::Immediate, FlushScope::Session),
        None,
    );
    r.stream("a", "Alpha one. Alpha two.", 0, None);
    r.wait_for("Alpha one.");
    r.out.start();
    r.agent.turn_end("b", None, None).unwrap();
    r.stream("b", "Beta one.", 0, None);
    let f = r.agent.flush().unwrap();
    assert_eq!(f.flushed, Flushed::Channel("a".into()));
    assert!(f.others.is_empty(), "{:?}", f.others);
    r.read("Beta one.");
    r.stays_idle();
}

#[test]
fn flush_scope_all_drops_every_ready_message() {
    let r = Rig::with(scoped(sonara_agent::ReadMode::Done, FlushScope::All), None);
    r.stream("a", "Alpha one. Alpha two.", 0, None);
    r.agent.turn_end("a", None, None).unwrap();
    r.wait_for("Alpha one.");
    r.out.start();
    // b finished its turn: its whole reply waits behind a.
    r.stream("b", "Beta one. Beta two.", 0, None);
    r.agent.turn_end("b", None, None).unwrap();
    let f = r.agent.flush().unwrap();
    assert_eq!(f.flushed, Flushed::Channel("a".into()));
    assert_eq!(f.others, ["b"]);
    r.stays_idle();
    // b is not skipped for later: its next reply is read.
    r.agent.turn_start("b", None, None).unwrap();
    r.stream("b", "Beta again.", 0, None);
    r.agent.turn_end("b", None, None).unwrap();
    r.read("Beta again.");
}

#[test]
fn flush_while_another_session_streams_keeps_its_message_in_both_scopes() {
    // #228, the incident: another session still writing its reply when the
    // flush lands keeps it, in both scopes and whatever the read mode.
    for scope in [FlushScope::Session, FlushScope::All] {
        for mode in [
            sonara_agent::ReadMode::Immediate,
            sonara_agent::ReadMode::Done,
        ] {
            let r = Rig::with(scoped(mode, scope), None);
            r.agent.turn_start("b", None, None).unwrap();
            r.agent.turn_start("a", None, None).unwrap();
            r.agent
                .ask("a", &Ask::new(AskKind::Plan, "Alpha plan."))
                .unwrap();
            r.wait_for("Plan ready.");
            r.agent
                .stream("b", None, "Beta still arriving.", 0, true, None)
                .unwrap();
            let f = r.agent.flush().unwrap();
            assert_eq!(
                f.flushed,
                Flushed::Channel("a".into()),
                "{scope:?} {mode:?}"
            );
            assert!(f.others.is_empty(), "{scope:?} {mode:?}: {:?}", f.others);
            r.agent
                .stream("b", None, "Done now.", 1, true, None)
                .unwrap();
            r.agent.turn_end("b", None, None).unwrap();
            r.read("Beta still arriving.");
            r.read("Done now.");
            r.stays_idle();
        }
    }
}

#[test]
fn flush_while_another_session_streams_keeps_its_summary_in_both_scopes() {
    // #228, the incident as it happened (summaries on): b still writing
    // when a is flushed gets its summary, made from all of its prose.
    for scope in [FlushScope::Session, FlushScope::All] {
        let fake = Arc::new(Fake {
            answer: Some("Beta summary.".into()),
            seen: Mutex::new(Vec::new()),
        });
        let mut settings = scoped(sonara_agent::ReadMode::Immediate, scope);
        settings.summaries = SummarySettings {
            enabled: true,
            settle_ms: 0,
            model: "test-model".into(),
            ..SummarySettings::default()
        };
        let r = Rig::with(settings, Some(fake.clone() as Arc<dyn Summarizer>));
        r.agent.turn_start("b", None, None).unwrap();
        r.agent.turn_start("a", None, None).unwrap();
        r.agent
            .ask("a", &Ask::new(AskKind::Plan, "Alpha plan."))
            .unwrap();
        r.wait_for("Plan ready.");
        r.agent.stream("b", None, LONG, 0, true, None).unwrap();
        let f = r.agent.flush().unwrap();
        assert_eq!(f.flushed, Flushed::Channel("a".into()), "{scope:?}");
        assert!(f.others.is_empty(), "{scope:?}: {:?}", f.others);
        r.agent
            .stream("b", None, "Beta last words.", 1, true, None)
            .unwrap();
        r.agent.turn_end("b", None, None).unwrap();
        r.read("Beta summary.");
        r.stays_idle();
        let seen = fake.seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "{scope:?}: {seen:?}");
        assert!(seen[0].contains("This filler"), "{scope:?}: {}", seen[0]);
        assert!(
            seen[0].contains("Beta last words."),
            "{scope:?}: {}",
            seen[0]
        );
    }
}

#[test]
fn flush_scope_all_while_idle_drops_the_ready_messages_it_holds() {
    // Text of a finished turn waiting behind the background policy is
    // ready: an idle flush with scope all drops it too.
    let mut s = scoped(sonara_agent::ReadMode::Immediate, FlushScope::All);
    s.background = BackgroundPolicy::EarconOnly;
    let r = Rig::with(s, None);
    r.agent.channels().focus("a").unwrap();
    r.stream("b", "Background prose.", 0, None);
    r.agent.turn_end("b", None, None).unwrap();
    r.stays_idle();
    let f = r.agent.flush().unwrap();
    assert_eq!(f.flushed, Flushed::Nothing);
    assert_eq!(f.others, ["b"]);
    r.agent.channels().focus("b").unwrap();
    r.stays_idle();
}

#[test]
fn flush_scope_all_skips_the_late_prose_of_a_flushed_finished_reply() {
    // Review of #228: late prose (#14) of another session's reply that a
    // flush-all dropped is not read after the flush.
    let mut s = scoped(sonara_agent::ReadMode::Immediate, FlushScope::All);
    s.background = BackgroundPolicy::EarconOnly;
    let r = Rig::with(s, None);
    r.agent.channels().focus("a").unwrap();
    r.agent.turn_start("b", None, None).unwrap();
    r.stream("b", "Background prose.", 0, None);
    r.agent.turn_end("b", None, None).unwrap();
    let f = r.agent.flush().unwrap();
    assert_eq!(f.others, ["b"]);
    r.stream("b", "Late paragraph.", 1, None);
    r.agent.channels().focus("b").unwrap();
    r.stays_idle();
    // Its next reply is read.
    r.agent.turn_start("b", None, None).unwrap();
    r.stream("b", "Next reply.", 0, None);
    r.read("Next reply.");
}

#[test]
fn a_question_later_in_the_flushed_reply_is_read() {
    let r = Rig::with(
        scoped(sonara_agent::ReadMode::Immediate, FlushScope::Session),
        None,
    );
    r.stream("a", "Alpha one.", 0, None);
    r.wait_for("Alpha one.");
    r.agent.flush().unwrap();
    r.stays_idle();
    r.stream("a", "Skipped lead-in.", 1, None);
    r.agent
        .ask("a", &Ask::new(AskKind::Question, "Deploy now?"))
        .unwrap();
    r.read("Deploy now?");
    r.stays_idle();
}

// -- earcons one after the other (#238) -----------------------------------

/// How long a clip of `samples` at `rate` lasts.
fn clip_len(samples: usize, rate: u32) -> Duration {
    Duration::from_secs_f64(samples as f64 / rate as f64)
}

/// The clips played so far: when, and how many samples at what rate.
fn timed_clips(out: &TestOutput) -> Vec<(Instant, usize, u32)> {
    out.timed_calls()
        .into_iter()
        .filter_map(|(at, c)| match c {
            OutputCall::PlayClip {
                samples,
                sample_rate,
            } => Some((at, samples, sample_rate)),
            _ => None,
        })
        .collect()
}

/// Each clip starts after the one before it ended.
fn assert_no_overlap(clips: &[(Instant, usize, u32)]) {
    for w in clips.windows(2) {
        let (at, samples, rate) = w[0];
        assert!(
            w[1].0 >= at + clip_len(samples, rate),
            "a clip started {:?} after the one before it, which lasts {:?}",
            w[1].0 - at,
            clip_len(samples, rate)
        );
    }
}

/// The evidence of 2026-10-04 (#238): `turn_end` played turn_done and, 1 ms
/// later, the switch to another session played session_change on top of
/// it. Now session_change waits for turn_done to end, and the spoken
/// "Session changed" waits for session_change.
#[test]
fn turn_done_and_session_change_play_one_after_the_other() {
    let r = Rig::announcing(None);
    let heard = r.agent.subscribe();
    r.stream("a", "From alpha.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.wait_for("From alpha.");
    r.out.start();
    r.agent.turn_end("a", None, None).unwrap();
    r.out.finish();
    r.wait_for("Beta.");
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    let clips = timed_clips(&r.out);
    let (done, change) = (Earcon::TurnDone.clip(), Earcon::SessionChange.clip());
    assert_eq!(
        clips.iter().map(|c| (c.1, c.2)).collect::<Vec<_>>(),
        [
            (done.samples.len(), done.sample_rate),
            (change.samples.len(), change.sample_rate)
        ],
        "turn_done, then session_change"
    );
    assert_no_overlap(&clips);
    // The announcement is heard after the chime, not under it.
    let spoken = r
        .out
        .timed_calls()
        .into_iter()
        .filter(|(_, c)| matches!(c, OutputCall::Play { .. }))
        .map(|(at, _)| at)
        .next_back()
        .unwrap();
    let (at, samples, rate) = clips[1];
    assert!(
        spoken >= at + clip_len(samples, rate),
        "the announcement started under the session_change chime"
    );
    r.out.start();
    r.out.finish();
    r.read("From beta.");
}

/// The macOS CI runner of 2026-11-12 (#321): a chime that starts late, as
/// on a busy machine whose threads wake late, still ends before the next
/// chime and before the announcement. The hold used to end when the chime
/// was due to end, so the voice started under a late chime.
#[test]
fn a_chime_that_starts_late_still_ends_before_the_announcement() {
    let r = Rig::announcing(None);
    r.out.late_clips(Duration::from_millis(150));
    let heard = r.agent.subscribe();
    r.stream("a", "From alpha.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.wait_for("From alpha.");
    r.out.start();
    r.agent.turn_end("a", None, None).unwrap();
    r.out.finish();
    r.wait_for("Beta.");
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    let clips = timed_clips(&r.out);
    assert_eq!(clips.len(), 2, "turn_done, then session_change");
    assert_no_overlap(&clips);
    let spoken = r
        .out
        .timed_calls()
        .into_iter()
        .filter(|(_, c)| matches!(c, OutputCall::Play { .. }))
        .map(|(at, _)| at)
        .next_back()
        .unwrap();
    let (at, samples, rate) = clips[1];
    assert!(
        spoken >= at + clip_len(samples, rate),
        "the announcement started {:?} into the late session_change chime, which lasts {:?}",
        spoken.saturating_duration_since(at),
        clip_len(samples, rate)
    );
    r.out.start();
    r.out.finish();
    r.read("From beta.");
}

/// A key's sound answers the key at once (#338): pressed while the turn_done
/// and session_change chimes play (about two seconds), it used to wait
/// for both. It plays over them; the chimes keep their order.
#[test]
fn a_key_sound_plays_at_once_over_queued_chimes() {
    for key in [Earcon::Nav, Earcon::NavEdge, Earcon::Step] {
        let r = Rig::new();
        let heard = r.agent.subscribe();
        r.agent.earcon(Earcon::TurnDone).unwrap();
        r.agent.earcon(Earcon::SessionChange).unwrap();
        let pressed = Instant::now();
        r.agent.earcon(key).unwrap();
        assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
        assert_eq!(
            heard.recv_timeout(Duration::from_millis(200)).unwrap(),
            key,
            "{key:?} waited for the chimes"
        );
        let clip = key.clip();
        let at = timed_clips(&r.out)
            .into_iter()
            .find(|c| (c.1, c.2) == (clip.samples.len(), clip.sample_rate))
            .unwrap()
            .0;
        assert!(at < pressed + Duration::from_millis(100), "{key:?} late");
        assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::SessionChange);
    }
}

/// The flush sound (a key's sound) plays at once, so the session switch it
/// is followed by used to chime and speak on top of its end. The chimes wait
/// for the flush sound and a third of a second.
#[test]
fn the_session_change_after_a_flush_waits_for_the_flush_sound() {
    // The flush hotkey flushes first and plays its sound after (sonarad),
    // so the switch the flush causes was scheduled before the sound
    // existed and the two overlapped (owner, 2026-10-25).
    let r = Rig::announcing(None);
    r.stream("a", "From alpha.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.wait_for("From alpha.");
    r.out.start();
    r.agent.flush().unwrap();
    r.agent.earcon(Earcon::Nav).unwrap();
    r.wait_for("Beta.");
    let nav = Earcon::Nav.clip();
    let clips = timed_clips(&r.out);
    let (at, _, _) = *clips
        .iter()
        .find(|c| (c.1, c.2) == (nav.samples.len(), nav.sample_rate))
        .unwrap();
    let free =
        at + clip_len(nav.samples.len(), nav.sample_rate) + sonara_agent::sequencer::AFTER_KEY;
    let slack = Duration::from_millis(30);
    for (start, samples, rate) in &clips {
        if (*samples, *rate) != (nav.samples.len(), nav.sample_rate) {
            assert!(
                *start + slack >= free,
                "a chime started {:?} before the flush sound and 0.3 s were over",
                free - *start
            );
        }
    }
}

#[test]
fn a_session_switch_waits_for_the_flush_sound_and_a_third_of_a_second() {
    let r = Rig::announcing(None);
    r.stream("a", "From alpha.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.wait_for("From alpha.");
    r.out.start();
    r.agent.earcon(Earcon::Nav).unwrap();
    r.agent.turn_end("a", None, None).unwrap();
    r.out.finish();
    r.wait_for("Beta.");
    let nav = Earcon::Nav.clip();
    let clips = timed_clips(&r.out);
    let (at, _, _) = *clips
        .iter()
        .find(|c| (c.1, c.2) == (nav.samples.len(), nav.sample_rate))
        .unwrap();
    let free =
        at + clip_len(nav.samples.len(), nav.sample_rate) + sonara_agent::sequencer::AFTER_KEY;
    let slack = Duration::from_millis(30);
    for (start, samples, rate) in &clips {
        if (*samples, *rate) != (nav.samples.len(), nav.sample_rate) {
            assert!(
                *start + slack >= free,
                "a chime started {:?} before the flush sound and 0.3 s were over",
                free - *start
            );
        }
    }
    let spoken = r
        .out
        .timed_calls()
        .into_iter()
        .filter(|(_, c)| matches!(c, OutputCall::Play { .. }))
        .map(|(at, _)| at)
        .next_back()
        .unwrap();
    assert!(
        spoken + slack >= free,
        "the announcement started under the flush sound"
    );
}

#[test]
fn session_change_is_logged() {
    let r = Rig::announcing(None);
    let traced: Arc<Mutex<Vec<sonara_agent::Trace>>> = Arc::default();
    let t = traced.clone();
    r.agent
        .on_trace(Some(Arc::new(move |x: &sonara_agent::Trace| {
            t.lock().unwrap().push(x.clone())
        })));
    r.stream("a", "From alpha.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.read("From alpha.");
    r.wait_for("Beta.");
    let traced = traced.lock().unwrap();
    assert!(
        traced.iter().any(|t| t.source == "announce"
            && t.channel.as_deref() == Some("b")
            && t.what == sonara_agent::Traced::Earcon(Earcon::SessionChange)),
        "{traced:?}"
    );
}

/// A burst never plays a long chain: an earcon equal to the one queued
/// right before it is dropped, and at most `EARCON_QUEUE` wait or play.
#[test]
fn a_burst_of_earcons_is_capped_and_never_overlaps() {
    let r = Rig::new();
    let heard = r.agent.subscribe();
    let traced: Arc<Mutex<Vec<sonara_agent::Trace>>> = Arc::default();
    let t = traced.clone();
    r.agent
        .on_trace(Some(Arc::new(move |x: &sonara_agent::Trace| {
            t.lock().unwrap().push(x.clone())
        })));
    for e in [
        Earcon::TurnDone,
        Earcon::TurnDone,
        Earcon::Choice,
        Earcon::Permission,
        Earcon::Error,
        Earcon::SummaryFailed,
    ] {
        r.agent.earcon(e).unwrap();
    }
    assert_eq!(sonara_agent::EARCON_QUEUE, 3);
    for e in [Earcon::TurnDone, Earcon::Choice, Earcon::Permission] {
        assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), e);
    }
    // Long enough for a fourth to have played after the third.
    assert!(heard.recv_timeout(Duration::from_millis(1500)).is_err());
    assert_eq!(timed_clips(&r.out).len(), 3);
    assert_no_overlap(&timed_clips(&r.out));
    let dropped = traced
        .lock()
        .unwrap()
        .iter()
        .filter(|t| matches!(t.what, sonara_agent::Traced::EarconDropped { .. }))
        .count();
    assert_eq!(dropped, 3, "the duplicate, error and nav are logged");
}

#[test]
fn super_mute_drops_queued_earcons() {
    let r = Rig::new();
    let heard = r.agent.subscribe();
    r.agent.earcon(Earcon::TurnDone).unwrap();
    r.agent.earcon(Earcon::Choice).unwrap();
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    r.agent.set_mute_level(2).unwrap();
    assert!(heard.recv_timeout(Duration::from_millis(1200)).is_err());
    assert_eq!(timed_clips(&r.out).len(), 1);
}

/// An earcon skipped at mute level 2 says so in the log, rather than the
/// log claiming an earcon that was never heard.
#[test]
fn an_earcon_skipped_at_super_mute_is_logged_as_dropped() {
    let r = Rig::new();
    let traced: Arc<Mutex<Vec<sonara_agent::Trace>>> = Arc::default();
    let t = traced.clone();
    r.agent
        .on_trace(Some(Arc::new(move |x: &sonara_agent::Trace| {
            t.lock().unwrap().push(x.clone())
        })));
    r.agent.earcon(Earcon::TurnDone).unwrap();
    r.agent.earcon(Earcon::Choice).unwrap();
    r.agent.set_mute_level(2).unwrap();
    let deadline = Instant::now() + TIMEOUT;
    loop {
        let found = traced.lock().unwrap().iter().any(|t| {
            t.what
                == sonara_agent::Traced::EarconDropped {
                    earcon: Earcon::Choice,
                    why: sonara_agent::sequencer::MUTED,
                }
        });
        if found {
            break;
        }
        assert!(Instant::now() < deadline, "{:?}", traced.lock().unwrap());
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Earcons skipped at mute level 2 do not keep their slots: after an
/// unmute the next earcon waits only for the one still playing.
#[test]
fn after_super_mute_the_next_earcon_does_not_wait_for_skipped_ones() {
    let r = Rig::new();
    let heard = r.agent.subscribe();
    r.agent.earcon(Earcon::TurnDone).unwrap();
    r.agent.earcon(Earcon::Choice).unwrap();
    r.agent.earcon(Earcon::Permission).unwrap();
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::TurnDone);
    r.agent.set_mute_level(2).unwrap();
    r.agent.set_mute_level(0).unwrap();
    r.agent.earcon(Earcon::Error).unwrap();
    assert_eq!(heard.recv_timeout(TIMEOUT).unwrap(), Earcon::Error);
    let clips = timed_clips(&r.out);
    assert_eq!(clips.len(), 2, "the skipped ones are never played");
    assert_no_overlap(&clips);
    let (at, samples, rate) = clips[0];
    let latest = at + clip_len(samples, rate) + sonara_agent::sequencer::GAP;
    assert!(
        clips[1].0 < latest + Duration::from_millis(150),
        "error waited {:?} after turn_done, behind earcons that never played",
        clips[1].0 - at
    );
}

// -- a replay holds the floor (#271) ---------------------------------------

/// Alpha's reply was heard, then Up (restart while idle) replays it.
fn replaying_alpha() -> Rig {
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    r.read("One is here.");
    r.read("Two is here.");
    r.stays_idle();
    r.agent.channels().control(Control::Restart, None).unwrap();
    r.wait_for("One is here.");
    r
}

fn deploy() -> Ask {
    let mut ask = Ask::new(AskKind::Question, "Deploy now?");
    ask.options = vec![sonara_agent::Choice {
        label: "Yes".into(),
        description: None,
    }];
    ask
}

#[test]
fn a_replay_is_not_taken_over_by_another_sessions_question() {
    let r = replaying_alpha();
    r.agent.ask("b", &deploy()).unwrap();
    r.read("One is here.");
    r.read("Two is here.");
    r.read("Deploy now?");
    r.read("Option 1: Yes.");
    r.stays_idle();
}

#[test]
fn a_replay_is_not_taken_over_by_another_sessions_message() {
    let r = replaying_alpha();
    r.agent.turn_start("b", None, None).unwrap();
    r.stream("b", "Beta speaks.", 0, None);
    r.read("One is here.");
    r.read("Two is here.");
    r.read("Beta speaks.");
    r.stays_idle();
}

#[test]
fn what_arrived_during_a_replay_is_read_after_it_decisions_first() {
    let r = replaying_alpha();
    r.stream("c", "Gamma speaks.", 0, None);
    r.agent.ask("b", &deploy()).unwrap();
    r.read("One is here.");
    r.read("Two is here.");
    r.read("Deploy now?");
    r.read("Option 1: Yes.");
    r.read("Gamma speaks.");
    r.stays_idle();
}

#[test]
fn flush_during_a_replay_moves_on() {
    let r = replaying_alpha();
    r.agent.ask("b", &deploy()).unwrap();
    assert_eq!(
        r.agent.flush().unwrap().flushed,
        Flushed::Channel("a".into())
    );
    r.read("Deploy now?");
    r.read("Option 1: Yes.");
    r.stays_idle();
}

#[test]
fn a_new_prompt_in_the_replayed_session_ends_the_replay() {
    let r = replaying_alpha();
    r.agent.ask("b", &deploy()).unwrap();
    r.agent.turn_start("a", None, None).unwrap();
    r.read("Deploy now?");
    r.read("Option 1: Yes.");
    r.stays_idle();
}

// -- question sets and their navigation (#283) -----------------------------

/// The evidence of 2026-10-07 (#283): a message whose text is followed by
/// a set of `n` questions, as the hook sends it (one `ask` per question
/// with its place in the set).
///
/// With `question_step` on (#283; off by default since #320).
fn ask_set(r: &Rig, ch: &str, n: usize) {
    r.agent.set_question_step(true);
    for i in 0..n {
        let mut a = Ask::new(AskKind::Question, &format!("Question text {}?", i + 1));
        a.set = Some((i, n));
        r.agent.ask(ch, &a).unwrap();
    }
}

/// Alpha's text, then a set of four questions.
fn text_and_four_questions() -> Rig {
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    ask_set(&r, "a", 4);
    r
}

#[test]
fn without_question_step_a_question_set_is_read_through() {
    // #320 (the default): every question in order, no stop.
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    for i in 0..3 {
        let mut a = Ask::new(AskKind::Question, &format!("Question text {}?", i + 1));
        a.set = Some((i, 3));
        r.agent.ask("a", &a).unwrap();
    }
    r.read("Here is my answer.");
    for k in 1..=3 {
        r.read(&format!("Question {k} of 3."));
        r.read(&format!("Question text {k}?"));
    }
    r.stays_idle();
}

#[test]
fn a_question_set_is_read_as_the_text_then_question_one_only() {
    let r = text_and_four_questions();
    r.read("Here is my answer.");
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn restart_with_a_question_set_reads_the_text_then_question_one() {
    // sonarad.log 2026-10-07 18:03:14: Up while question 1 was on screen
    // restarted question 2, which was playing. Question 2 never plays by
    // itself now, and Up reads the whole message again.
    let r = text_and_four_questions();
    r.read("Here is my answer.");
    r.wait_for("Question 1 of 4.");
    r.out.start();
    assert_eq!(r.agent.restart().unwrap().as_deref(), Some("a"));
    r.read("Here is my answer.");
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
    // After the user moved to question 3, Up still starts from the top.
    r.agent.question(Step::Next).unwrap();
    r.read("Question 2 of 4.");
    r.read("Question text 2?");
    r.stays_idle();
    r.agent.restart().unwrap();
    r.read("Here is my answer.");
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn restart_without_questions_reads_the_whole_message_while_reading_too() {
    // sonarad.log 2026-10-14 06:36:39 (#299): with Kokoro every sentence
    // is an item, and Up while reading replayed only the sentence playing.
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    r.read("One is here.");
    r.wait_for("Two is here.");
    r.out.start();
    // Reading: the whole message again.
    assert_eq!(r.agent.restart().unwrap(), None);
    r.read("One is here.");
    r.read("Two is here.");
    r.stays_idle();
    // Idle: the whole message again.
    assert_eq!(r.agent.restart().unwrap(), None);
    r.read("One is here.");
    r.read("Two is here.");
    r.stays_idle();
}

#[test]
fn navigate_from_the_text_jumps_to_question_one_then_moves_on() {
    for step in [Step::Next, Step::Previous] {
        let r = text_and_four_questions();
        r.wait_for("Here is my answer.");
        r.out.start();
        let (ch, nav) = r.agent.question(step).unwrap().expect("a set");
        assert_eq!((ch.as_str(), nav.index, nav.size), ("a", 0, 4));
        r.read("Question 1 of 4.");
        r.read("Question text 1?");
        r.stays_idle();
    }
    let r = text_and_four_questions();
    r.read("Here is my answer.");
    r.wait_for("Question 1 of 4.");
    r.out.start();
    let (_, nav) = r.agent.question(Step::Next).unwrap().unwrap();
    assert_eq!((nav.index, nav.edge), (1, false));
    r.read("Question 2 of 4.");
    r.wait_for("Question text 2?");
    r.out.start();
    r.agent.question(Step::Previous).unwrap();
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
    for k in 2..=4 {
        r.agent.question(Step::Next).unwrap();
        r.read(&format!("Question {k} of 4."));
        r.read(&format!("Question text {k}?"));
    }
    let (_, edge) = r.agent.question(Step::Next).unwrap().unwrap();
    assert!(edge.edge, "the last question");
    r.stays_idle();
    // An answer forgets the set: nothing to navigate.
    r.agent.answered("a").unwrap();
    assert_eq!(r.agent.question(Step::Next).unwrap(), None);
}

#[test]
fn flush_during_the_text_skips_its_questions() {
    let r = text_and_four_questions();
    r.wait_for("Here is my answer.");
    r.out.start();
    r.agent.flush().unwrap();
    r.stays_idle();
    // The set is kept: the user can still go to its questions.
    r.agent.question(Step::Next).unwrap().expect("kept");
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn a_muted_question_set_is_stored_and_navigation_reads_it() {
    let r = Rig::new();
    r.agent.set_mute_level(1).unwrap();
    r.stream("a", "Here is my answer.", 0, None);
    ask_set(&r, "a", 3);
    r.stays_idle();
    r.agent.set_mute_level(0).unwrap();
    r.stays_idle();
    // Never heard: Right reads question 1 first.
    let (_, nav) = r.agent.question(Step::Next).unwrap().unwrap();
    assert_eq!(nav.index, 0);
    r.read("Question 1 of 3.");
    r.read("Question text 1?");
    r.stays_idle();
    r.agent.question(Step::Next).unwrap();
    r.read("Question 2 of 3.");
    r.read("Question text 2?");
    r.stays_idle();
}

/// A muted session is never read, so its question set must not move on
/// unheard: unmuted, Right still goes to the question after the last heard.
#[test]
fn the_question_keys_leave_the_set_of_a_muted_session_alone() {
    let r = text_and_four_questions();
    r.read("Here is my answer.");
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
    r.agent.question(Step::Next).unwrap();
    r.read("Question 2 of 4.");
    r.read("Question text 2?");
    r.stays_idle();
    r.agent.set_channel_muted("a", true).unwrap();
    assert_eq!(r.agent.question(Step::Next).unwrap(), None);
    assert_eq!(r.agent.question(Step::Previous).unwrap(), None);
    assert_eq!(r.agent.restart().unwrap(), None);
    assert_eq!(r.agent.question_set("a"), Some((1, 4)));
    r.stays_idle();
    r.agent.set_channel_muted("a", false).unwrap();
    let (_, nav) = r.agent.question(Step::Next).unwrap().unwrap();
    assert_eq!(nav.index, 2);
    r.read("Question 3 of 4.");
    r.read("Question text 3?");
    r.stays_idle();
}

/// The session the user paused ends: the next one waits for Play.
#[test]
fn ending_the_paused_session_keeps_the_pause_for_the_next_one() {
    let r = Rig::new();
    r.stream("a", "Alpha one.", 0, None);
    r.wait_for("Alpha one.");
    r.out.start();
    r.stream("b", "Beta one.", 0, None);
    let ch = r.agent.channels();
    ch.control(Control::Pause, None).unwrap();
    r.agent.close("a").unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let s = ch.reader().state().unwrap();
    assert!(s.paused && s.now_playing.is_some(), "{s:?}");
    assert_eq!(r.out.loaded(), None, "nothing is heard");
    ch.control(Control::Play, None).unwrap();
    r.read("Beta one.");
    r.stays_idle();
}

#[test]
fn a_question_set_read_after_another_session_was_flushed_moves_on_to_question_two() {
    // Flushing the session being read must not mark another session's
    // queued question set as skipped: it is still read, so Right after
    // its question 1 goes to question 2 (#283).
    let r = Rig::with(
        scoped(sonara_agent::ReadMode::Immediate, FlushScope::Session),
        None,
    );
    r.stream("a", "Alpha one. Alpha two.", 0, None);
    r.wait_for("Alpha one.");
    r.out.start();
    r.stream("b", "Beta answer.", 0, None);
    ask_set(&r, "b", 2);
    let f = r.agent.flush().unwrap();
    assert_eq!(f.flushed, Flushed::Channel("a".into()));
    r.read("Beta answer.");
    r.read("Question 1 of 2.");
    r.wait_for("Question text 1?");
    r.out.start();
    let (ch, nav) = r.agent.question(Step::Next).unwrap().expect("b's set");
    assert_eq!((ch.as_str(), nav.index), ("b", 1));
    r.read("Question 2 of 2.");
    r.read("Question text 2?");
    r.stays_idle();
}

#[test]
fn a_single_question_is_reached_from_the_text_and_restarted_by_left() {
    // #283: a lone question is a set of one. Right or Left from the text
    // go to it (unnumbered), Left on it reads it again, Right is the edge.
    let r = Rig::new();
    r.stream("a", "Alpha one. Alpha two.", 0, None);
    r.agent
        .ask("a", &Ask::new(AskKind::Question, "Only question?"))
        .unwrap();
    r.wait_for("Alpha one.");
    r.out.start();
    let (ch, nav) = r.agent.question(Step::Next).unwrap().expect("a set of one");
    assert_eq!(
        (ch.as_str(), nav.index, nav.size, nav.edge),
        ("a", 0, 1, false)
    );
    r.wait_for("Only question?");
    r.out.start();
    let (_, nav) = r.agent.question(Step::Next).unwrap().unwrap();
    assert!(nav.edge, "the last question");
    r.agent.question(Step::Previous).unwrap().unwrap();
    r.read("Only question?");
    r.stays_idle();
}

// -- Left and Right: one section, questions included (#307) -----------------

#[test]
fn right_moves_through_the_text_then_the_questions_and_left_comes_back() {
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    ask_set(&r, "a", 2);
    r.wait_for("One is here.");
    r.out.start();
    assert_eq!(
        r.agent.next_section().unwrap(),
        Section::Forward(Forward::Entry("a".into()))
    );
    r.wait_for("Two is here.");
    r.out.start();
    r.agent.next_section().unwrap();
    r.wait_for("Question 1 of 2.");
    r.out.start();
    let Section::Question(_, nav) = r.agent.next_section().unwrap() else {
        panic!("a question");
    };
    assert_eq!((nav.index, nav.edge), (1, false));
    r.wait_for("Question 2 of 2.");
    r.out.start();
    // Left on question 2: question 1.
    let Section::Question(_, nav) = r.agent.previous_section().unwrap() else {
        panic!("a question");
    };
    assert_eq!(nav.index, 0);
    r.wait_for("Question 1 of 2.");
    r.out.start();
    // Left on question 1: the message's last sentence, then question 1.
    assert_eq!(
        r.agent.previous_section().unwrap(),
        Section::Back(Back::Entry("a".into()))
    );
    r.read("Two is here.");
    r.read("Question 1 of 2.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn left_on_the_text_before_a_set_past_question_one_goes_back_a_sentence() {
    // `control back` on question 2 puts the reader on the sentence before
    // the set while the set stays on question 2: Left there goes back one
    // more sentence, not forward to question 1.
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    ask_set(&r, "a", 2);
    r.read("One is here.");
    r.read("Two is here.");
    r.wait_for("Question 1 of 2.");
    r.out.start();
    r.agent.next_section().unwrap();
    r.wait_for("Question 2 of 2.");
    r.out.start();
    assert_eq!(r.agent.back().unwrap(), Back::Entry("a".into()));
    r.wait_for("Two is here.");
    r.out.start();
    assert_eq!(
        r.agent.previous_section().unwrap(),
        Section::Back(Back::Entry("a".into()))
    );
    r.read("One is here.");
}

#[test]
fn left_right_after_a_question_ends_goes_to_the_question_before() {
    // #321: a tap on Up just as question 2 ended went to the whole
    // message ("back to=replay") instead of question 1.
    for round in 0..40 {
        let r = Rig::new();
        r.stream("a", "Here is my answer.", 0, None);
        ask_set(&r, "a", 3);
        r.read("Here is my answer.");
        r.read("Question 1 of 3.");
        r.read("Question text 1?");
        r.stays_idle();
        r.agent.next_section().unwrap();
        r.read("Question 2 of 3.");
        r.read("Question text 2?");
        // No wait: the tap races the end of the item.
        let moved = r.agent.previous_section().unwrap();
        assert!(
            matches!(&moved, Section::Question(_, nav) if nav.index == 0),
            "round {round}: {moved:?}"
        );
    }
}

#[test]
fn right_on_the_last_question_is_the_edge() {
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    ask_set(&r, "a", 2);
    r.read("Here is my answer.");
    r.wait_for("Question 1 of 2.");
    r.out.start();
    r.agent.next_section().unwrap();
    r.wait_for("Question 2 of 2.");
    r.out.start();
    let Section::Question(_, nav) = r.agent.next_section().unwrap() else {
        panic!("a question");
    };
    assert!(nav.edge);
    r.read("Question 2 of 2.");
    r.read("Question text 2?");
    r.stays_idle();
}

#[test]
fn right_on_the_last_sentence_keeps_reading_it() {
    let r = Rig::new();
    r.stream("a", "Only one.", 0, None);
    r.wait_for("Only one.");
    r.out.start();
    assert_eq!(
        r.agent.next_section().unwrap(),
        Section::Forward(Forward::End("a".into()))
    );
    r.read("Only one.");
    r.stays_idle();
    assert_eq!(
        r.agent.next_section().unwrap(),
        Section::Forward(Forward::Nothing)
    );
}

#[test]
fn holding_right_skips_the_text_to_question_one() {
    let r = text_and_four_questions();
    r.wait_for("Here is my answer.");
    r.out.start();
    let Skip::Questions(ch, nav) = r.agent.skip_message().unwrap() else {
        panic!("to the questions");
    };
    assert_eq!((ch.as_str(), nav.index), ("a", 0));
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn holding_right_skips_the_rest_of_the_message_to_the_next_session() {
    let r = Rig::new();
    r.agent.set_flush_scope(FlushScope::All);
    r.stream("a", "One is here. Two is here.", 0, None);
    r.stream("b", "From beta.", 0, None);
    r.wait_for("One is here.");
    r.out.start();
    let Skip::Flushed(report) = r.agent.skip_message().unwrap() else {
        panic!("flushed");
    };
    assert_eq!(report.flushed, Flushed::Channel("a".into()));
    assert!(report.others.is_empty(), "only the session read");
    r.read("From beta.");
    r.stays_idle();
    assert_eq!(r.agent.skip_message().unwrap(), Skip::Nothing);
}

// -- following the question on screen (#323) ---------------------------------

#[test]
fn a_question_shown_on_screen_is_read_when_stepping() {
    let r = text_and_four_questions();
    r.read("Here is my answer.");
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
    // The user answered question 1: the screen shows question 2.
    let moved = r
        .agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    assert!(matches!(moved, Some(ShownMove::Land(n)) if n.index == 1));
    r.read("Question 2 of 4.");
    r.read("Question text 2?");
    r.stays_idle();
    // Back with Shift+Tab: question 1 again.
    r.agent
        .question_shown("a", Shown::Text("Question text 1?"))
        .unwrap();
    r.read("Question 1 of 4.");
    r.read("Question text 1?");
    r.stays_idle();
    // The review screen, once.
    r.agent.question_shown("a", Shown::Review).unwrap();
    r.read("Review your answers.");
    r.stays_idle();
    assert_eq!(r.agent.question_shown("a", Shown::Review).unwrap(), None);
}

#[test]
fn a_question_shown_on_screen_jumps_a_set_read_in_order() {
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    for i in 0..3 {
        let mut a = Ask::new(AskKind::Question, &format!("Question text {}?", i + 1));
        a.set = Some((i, 3));
        r.agent.ask("a", &a).unwrap();
    }
    r.read("Here is my answer.");
    r.wait_for("Question 1 of 3.");
    r.out.start();
    // The user skipped to question 3 on screen.
    r.agent
        .question_shown("a", Shown::Text("Question text 3?"))
        .unwrap();
    r.read("Question 3 of 3.");
    r.read("Question text 3?");
    r.stays_idle();
}

#[test]
fn a_questions_lead_in_is_read_once_when_message_display_repeats_it() {
    // The hook sends the message text with the question (#323); a late
    // MessageDisplay with the same text is not read again.
    let r = Rig::new();
    r.agent
        .lead_in("a", None, "Here is my answer.", None)
        .unwrap();
    ask_set(&r, "a", 2);
    r.read("Here is my answer.");
    r.read("Question 1 of 2.");
    r.read("Question text 1?");
    r.stream("a", "Here is my answer.", 0, None);
    r.stays_idle();
    // Other text later in the turn is read.
    r.stream("a", "Something new.", 0, None);
    r.read("Something new.");
    r.stays_idle();
}

#[test]
fn a_questions_lead_in_is_read_once_when_message_display_brings_it_first() {
    // The macOS report (2026-11-23): MessageDisplay came before PreToolUse,
    // whose lead-in has the same text.
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    r.agent
        .lead_in("a", None, "Here is my answer.", None)
        .unwrap();
    ask_set(&r, "a", 2);
    r.read("Here is my answer.");
    r.read("Question 1 of 2.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn a_late_lead_in_is_read_once_when_message_display_brought_it_first() {
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    let mut a = Ask::new(AskKind::Question, "Go on?");
    a.lead_in_pending = true;
    a.lead_in_id = Some("q1".into());
    r.agent.ask("a", &a).unwrap();
    r.agent
        .late_lead_in("a", None, "Here is my answer.", "q1", None)
        .unwrap();
    r.read("Here is my answer.");
    r.read("Go on?");
    r.stays_idle();
}

#[test]
fn the_same_question_twice_is_read_once() {
    // A batch sent twice: one tool use, one question.
    let r = Rig::new();
    let mut a = Ask::new(AskKind::Question, "Go on?");
    a.tool_use_id = Some("toolu_1".into());
    r.agent.ask("a", &a).unwrap();
    r.agent.ask("a", &a).unwrap();
    r.read("Go on?");
    r.stays_idle();
}

#[test]
fn a_question_shown_while_the_message_is_read_waits_for_its_end_when_stepping() {
    // The user answers question 1 while the text before the questions is
    // read: the text is read to its end, then the question on screen.
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    ask_set(&r, "a", 3);
    r.wait_for("One is here.");
    r.out.start();
    let moved = r
        .agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    assert!(matches!(moved, Some(ShownMove::Land(n)) if n.index == 1));
    r.read("One is here.");
    r.read("Two is here.");
    r.read("Question 2 of 3.");
    r.read("Question text 2?");
    r.stays_idle();
}

#[test]
fn a_question_shown_while_the_message_is_read_waits_for_its_end_in_a_set_read_in_order() {
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    for i in 0..3 {
        let mut a = Ask::new(AskKind::Question, &format!("Question text {}?", i + 1));
        a.set = Some((i, 3));
        r.agent.ask("a", &a).unwrap();
    }
    r.wait_for("One is here.");
    r.out.start();
    let moved = r
        .agent
        .question_shown("a", Shown::Text("Question text 3?"))
        .unwrap();
    assert!(matches!(moved, Some(ShownMove::Entry { index: 2, .. })));
    r.read("One is here.");
    r.read("Two is here.");
    r.read("Question 3 of 3.");
    r.read("Question text 3?");
    r.stays_idle();
}

#[test]
fn a_question_shown_in_another_session_does_not_cut_the_one_being_read() {
    let r = Rig::new();
    r.stream("a", "One is here. Two is here.", 0, None);
    ask_set(&r, "b", 3);
    r.wait_for("One is here.");
    r.out.start();
    // The screen of session b moves to its question 2 while a is read.
    let moved = r
        .agent
        .question_shown("b", Shown::Text("Question text 2?"))
        .unwrap();
    assert!(matches!(moved, Some(ShownMove::Land(n)) if n.index == 1));
    r.read("One is here.");
    r.read("Two is here.");
}

#[test]
fn a_question_shown_on_screen_is_not_read_while_muted() {
    // A screen change is not a Sonara key: mute level 1 keeps it silent.
    let r = Rig::new();
    r.agent.set_mute_level(1).unwrap();
    r.stream("a", "Here is my answer.", 0, None);
    ask_set(&r, "a", 3);
    r.stays_idle();
    let moved = r
        .agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    assert!(matches!(moved, Some(ShownMove::Land(n)) if n.index == 1));
    r.stays_idle();
    assert_eq!(
        r.agent.question_shown("a", Shown::Review).unwrap(),
        Some(ShownMove::Review)
    );
    r.stays_idle();
    // A set read in order stays silent too.
    let r = Rig::new();
    r.agent.set_mute_level(1).unwrap();
    for i in 0..3 {
        let mut a = Ask::new(AskKind::Question, &format!("Question text {}?", i + 1));
        a.set = Some((i, 3));
        r.agent.ask("a", &a).unwrap();
    }
    r.stays_idle();
    let moved = r
        .agent
        .question_shown("a", Shown::Text("Question text 3?"))
        .unwrap();
    assert!(matches!(moved, Some(ShownMove::Entry { index: 2, .. })));
    r.stays_idle();
}

#[test]
fn a_question_shown_on_screen_does_not_restart_the_question_being_read() {
    // A set read in order: Sonara reads question 2 when the user answers
    // question 1, so the screen shows the question already being read.
    let r = Rig::new();
    for i in 0..3 {
        let mut a = Ask::new(AskKind::Question, &format!("Question text {}?", i + 1));
        a.set = Some((i, 3));
        r.agent.ask("a", &a).unwrap();
    }
    r.read("Question 1 of 3.");
    r.read("Question text 1?");
    r.wait_for("Question 2 of 3.");
    r.out.start();
    let item = || r.reader().state().unwrap().now_playing.map(|n| n.item_id);
    let (before, calls) = (item(), r.out.calls().len());
    r.agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(item(), before, "the item reading it goes on");
    assert_eq!(r.out.calls().len(), calls, "nothing cut or loaded");
    r.out.finish();
    r.read("Question text 2?");
    // Question 3 is not on screen: it waits for the screen (owner,
    // 2026-10-16).
    r.stays_idle();
}

/// A set of `n` questions read in order (`question_step` off, #320).
fn read_in_order(r: &Rig, ch: &str, n: usize) {
    for i in 0..n {
        let mut a = Ask::new(AskKind::Question, &format!("Question text {}?", i + 1));
        a.set = Some((i, n));
        r.agent.ask(ch, &a).unwrap();
    }
}

#[test]
fn a_shown_question_is_read_alone_not_the_rest_of_the_set() {
    // Owner, 2026-10-16: it follows the question, never reading one that
    // is not on screen.
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    read_in_order(&r, "a", 3);
    r.read("Here is my answer.");
    r.wait_for("Question 1 of 3.");
    r.out.start();
    r.agent
        .question_shown("a", Shown::Text("Question text 1?"))
        .unwrap();
    r.out.finish();
    r.read("Question text 1?");
    r.stays_idle();
    // The user answered question 1: the screen shows question 2, only it.
    r.agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    r.read("Question 2 of 3.");
    r.read("Question text 2?");
    r.stays_idle();
    // The review line only when the screen shows the review.
    r.agent
        .question_shown("a", Shown::Text("Question text 3?"))
        .unwrap();
    r.read("Question 3 of 3.");
    r.read("Question text 3?");
    r.stays_idle();
    r.agent.question_shown("a", Shown::Review).unwrap();
    r.read("Review your answers.");
    r.stays_idle();
}

#[test]
fn a_shown_question_is_not_followed_by_questions_not_on_screen_yet() {
    // The screen reports question 1 before Sonara reaches it.
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    read_in_order(&r, "a", 3);
    r.wait_for("Here is my answer.");
    r.agent
        .question_shown("a", Shown::Text("Question text 1?"))
        .unwrap();
    r.out.start();
    r.out.finish();
    r.read("Question 1 of 3.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn moving_to_another_question_stops_the_one_reading() {
    let r = Rig::new();
    read_in_order(&r, "a", 3);
    r.wait_for("Question 1 of 3.");
    r.out.start();
    r.agent
        .question_shown("a", Shown::Text("Question text 1?"))
        .unwrap();
    // The user moves on before question 1 was read to its end.
    let moved = r
        .agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    assert!(matches!(moved, Some(ShownMove::Entry { index: 1, .. })));
    r.read("Question 2 of 3.");
    r.read("Question text 2?");
    r.stays_idle();
    // Back to question 1, heard before: it is on screen now.
    r.agent
        .question_shown("a", Shown::Text("Question text 1?"))
        .unwrap();
    r.read("Question 1 of 3.");
    r.read("Question text 1?");
    r.stays_idle();
    // A redraw of the same question does nothing.
    assert_eq!(
        r.agent
            .question_shown("a", Shown::Text("Question text 1?"))
            .unwrap(),
        None
    );
    r.stays_idle();
}

#[test]
fn a_shown_question_cuts_a_question_read_in_order_that_is_not_on_screen() {
    // Sonara read on into question 2 before the screen's first report.
    let r = Rig::new();
    read_in_order(&r, "a", 3);
    r.read("Question 1 of 3.");
    r.read("Question text 1?");
    r.wait_for("Question 2 of 3.");
    r.out.start();
    r.agent
        .question_shown("a", Shown::Text("Question text 1?"))
        .unwrap();
    r.read("Question 1 of 3.");
    r.read("Question text 1?");
    r.stays_idle();
}

#[test]
fn up_on_a_followed_set_reads_the_question_on_screen_only() {
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    read_in_order(&r, "a", 3);
    r.read("Here is my answer.");
    r.wait_for("Question 1 of 3.");
    r.agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    r.read("Question 2 of 3.");
    r.read("Question text 2?");
    r.stays_idle();
    r.agent.restart().unwrap();
    r.read("Here is my answer.");
    r.read("Question 2 of 3.");
    r.read("Question text 2?");
    r.stays_idle();
}

/// A summarizer that never answers for text with "Hung" while the test
/// runs, and at once for any other.
struct Hanging {
    go: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Summarizer for Hanging {
    fn summarize(&self, text: &str, _s: &SummarySettings) -> Result<String, String> {
        if text.contains("Hung") {
            let _ = self.go.lock().unwrap().recv();
        }
        Ok("The recap.".into())
    }
}

/// `a`'s summary hangs and `b`'s waits behind it.
fn hanging_rig() -> (Rig, std::sync::mpsc::Sender<()>) {
    let (go, rx) = std::sync::mpsc::channel();
    let settings = Settings {
        summaries: SummarySettings {
            enabled: true,
            settle_ms: 0,
            ..SummarySettings::default()
        },
        background: BackgroundPolicy::All,
        flush_scope: FlushScope::All,
        ..Settings::default()
    };
    let r = Rig::with(
        settings,
        Some(Arc::new(Hanging { go: Mutex::new(rx) }) as Arc<dyn Summarizer>),
    );
    let settled = |ch: &str| {
        let end = Instant::now() + TIMEOUT;
        while r.agent.summary_state(ch).is_none_or(|s| s.0) {
            assert!(Instant::now() < end, "{ch} never settled");
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    r.stream("a", &format!("Hung. {LONG}"), 0, None);
    r.agent.turn_end("a", None, None).unwrap();
    settled("a");
    r.stream("b", LONG, 0, None);
    r.agent.turn_end("b", None, None).unwrap();
    settled("b");
    r.stays_idle();
    (r, go)
}

#[test]
fn a_new_prompt_or_a_close_frees_the_summaries_behind_the_one_it_cancels() {
    for close in [false, true] {
        let (r, go) = hanging_rig();
        if close {
            r.agent.close("a").unwrap();
        } else {
            r.agent.turn_start("a", None, None).unwrap();
        }
        r.read("The recap.");
        r.stays_idle();
        drop(go);
    }
}

#[test]
fn a_stop_or_a_flush_of_everything_reads_no_summary_it_cancels() {
    for stop in [false, true] {
        let (r, go) = hanging_rig();
        if stop {
            r.agent.stop().unwrap();
        } else {
            r.agent.flush().unwrap();
        }
        r.stays_idle();
        drop(go);
    }
}

#[test]
fn a_dead_session_s_channel_is_closed_once_its_text_was_read() {
    let r = Rig::forgetting(Settings::default(), None, Duration::from_millis(100));
    // Beta reads, Alpha's text waits unread behind it.
    r.stream("b", "Beta reads.", 0, None);
    r.wait_for("Beta reads.");
    r.stream("a", "Alpha waits.", 0, None);
    std::thread::sleep(Duration::from_millis(150));
    r.agent.turn_end("b", None, None).unwrap();
    assert_eq!(r.agent.tracked(), ["b"]);
    assert!(r.agent.channels().channel("a").is_some(), "unread: kept");
    r.read("Beta reads.");
    r.read("Alpha waits.");
    r.stream("b", "Beta again.", 0, None);
    r.read("Beta again.");
    r.stays_idle();
    std::thread::sleep(Duration::from_millis(150));
    r.agent.turn_end("b", None, None).unwrap();
    assert!(r.agent.channels().channel("a").is_none(), "closed");
}

#[test]
fn holding_right_skips_the_text_to_question_one_of_a_set_read_in_order() {
    let r = Rig::new();
    r.stream("a", "Here is my answer. And some more.", 0, None);
    read_in_order(&r, "a", 2);
    r.wait_for("Here is my answer.");
    r.out.start();
    let Skip::Questions(ch, nav) = r.agent.skip_message().unwrap() else {
        panic!("to the questions");
    };
    assert_eq!((ch.as_str(), nav.index, nav.size), ("a", 0, 2));
    r.read("Question 1 of 2.");
    r.read("Question text 1?");
    r.wait_for("Question 2 of 2.");
    // On a question of the set there is nothing to go to: a flush.
    assert!(matches!(r.agent.skip_message().unwrap(), Skip::Flushed(_)));
    r.stays_idle();
}

#[test]
fn holding_right_skips_the_text_to_the_question_on_screen_of_a_followed_set() {
    let r = Rig::new();
    r.stream("a", "Here is my answer.", 0, None);
    read_in_order(&r, "a", 3);
    r.wait_for("Here is my answer.");
    r.agent
        .question_shown("a", Shown::Text("Question text 2?"))
        .unwrap();
    let Skip::Questions(_, nav) = r.agent.skip_message().unwrap() else {
        panic!("to the question on screen");
    };
    assert_eq!(nav.index, 1);
    r.read("Question 2 of 3.");
    r.read("Question text 2?");
    r.stays_idle();
}

#[test]
fn the_next_sentence_of_a_reply_is_synthesized_while_the_one_before_is_read() {
    let engine = Arc::new(FakeEngine::new());
    let r = Rig::on(
        engine.clone(),
        Settings::default(),
        None,
        sonara_agent::FORGET_AFTER,
        false,
        None,
    );
    let ahead = |n: usize| {
        let end = Instant::now() + TIMEOUT;
        while engine.syntheses() < n {
            assert!(Instant::now() < end, "{:?}", engine.texts());
            std::thread::sleep(Duration::from_millis(2));
        }
    };
    r.stream("a", "One is here. Two is here. Three is here.", 0, None);
    r.wait_for("One is here.");
    ahead(2);
    assert_eq!(engine.texts(), ["One is here.", "Two is here."]);
    r.read("One is here.");
    r.wait_for("Two is here.");
    ahead(3);
    r.read("Two is here.");
    r.read("Three is here.");
    r.stays_idle();
    assert_eq!(engine.syntheses(), 3, "each once: {:?}", engine.texts());
    // A sentence prepared at another rate is made again.
    r.stream("a", "Four is here. Five is here.", 0, None);
    r.wait_for("Four is here.");
    ahead(5);
    r.reader()
        .set(sonara_reader::Key::Rate, sonara_reader::Value::Number(300))
        .unwrap();
    r.read("Four is here.");
    r.read("Five is here.");
    r.stays_idle();
    assert_eq!(
        engine.texts()[3..],
        ["Four is here.", "Five is here.", "Five is here."]
    );
}
