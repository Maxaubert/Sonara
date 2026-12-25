//! The pure L3 rules, ported from the Python daemon's behaviour tests
//! (`test_daemon_prose.py`, `test_daemon_flush_late_prose.py`,
//! `test_daemon_minqueue.py`, `test_daemon_decisions.py`,
//! `test_daemon_decision_dedup.py`, `test_daemon_pause_mute.py`,
//! `test_daemon_question_flow.py`, `test_daemon_summary_mode.py`,
//! `test_summary_pipeline.py`, `test_digest_reorder.py`). Issue numbers name
//! the Python regressions.
use sonara_agent::settings::Settings;
use sonara_agent::{
    Action, Ask, AskKind, Choice, Earcon, Job, ReadMode, Rules, Shown, ShownMove, Stale, Step,
    Timer, Verbosity, DELTA_GAP,
};
use sonara_core::code_speech::{CODE_LINE, CODE_START, SPOKEN};
use std::time::Duration;

fn rules() -> Rules {
    Rules::new(Settings::default())
}

fn summary_rules() -> Rules {
    let mut s = Settings::default();
    s.summaries.enabled = true;
    Rules::new(s)
}

/// The texts spoken, `!` marking a decision.
fn spoken(actions: &[Action]) -> Vec<String> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Speak { text, decision, .. } => {
                // Prose comes marked as already spoken (#294).
                let text = text.strip_prefix(SPOKEN).unwrap_or(text);
                Some(format!("{}{text}", if *decision { "!" } else { "" }))
            }
            _ => None,
        })
        .collect()
}

fn earcons(actions: &[Action]) -> Vec<Earcon> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Earcon(e) => Some(*e),
            _ => None,
        })
        .collect()
}

fn jobs(actions: &[Action]) -> Vec<Job> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Summarize(j) => Some(j.clone()),
            _ => None,
        })
        .collect()
}

fn timers(actions: &[Action]) -> Vec<(Duration, Timer)> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Timer { after, timer } => Some((*after, timer.clone())),
            _ => None,
        })
        .collect()
}

fn settle_of(actions: &[Action]) -> Timer {
    timers(actions)
        .into_iter()
        .map(|(_, t)| t)
        .find(|t| matches!(t, Timer::Settle { .. }))
        .expect("a settle timer")
}

fn prose(r: &mut Rules, ch: &str, delta: &str, index: u32, fin: bool) -> Vec<Action> {
    r.stream(ch, None, delta, index, fin, None).unwrap()
}

fn prose_t(r: &mut Rules, ch: &str, delta: &str, index: u32, fin: bool, t: f64) -> Vec<Action> {
    r.stream(ch, None, delta, index, fin, Some(t))
        .unwrap_or_default()
}

fn question(text: &str, options: &[&str]) -> Ask {
    let mut a = Ask::new(AskKind::Question, text);
    a.options = options
        .iter()
        .map(|l| Choice {
            label: l.to_string(),
            description: None,
        })
        .collect();
    a
}

const PAD: &str = "This filler sentence carries the turn well past the threshold. ";

// -- prose and turns ------------------------------------------------------

#[test]
fn prose_is_spoken_one_chunk_per_sentence() {
    let mut r = rules();
    let a = prose(&mut r, "fg", "Hello there. How are you? ", 0, false);
    assert_eq!(spoken(&a), ["Hello there.", "How are you?"]);
    assert!(matches!(&a[0], Action::Speak { channel, .. } if channel == "fg"));
}

#[test]
fn a_partial_sentence_waits_for_the_final_flag() {
    let mut r = rules();
    assert!(spoken(&prose(&mut r, "fg", "Half a sen", 0, false)).is_empty());
    assert_eq!(
        spoken(&prose(&mut r, "fg", "tence", 1, true)),
        ["Half a sentence"]
    );
}

#[test]
fn each_channel_has_its_own_assembler() {
    let mut r = rules();
    prose(&mut r, "a", "Alpha ", 0, false);
    prose(&mut r, "b", "Beta ", 0, false);
    assert_eq!(spoken(&prose(&mut r, "a", "one.", 1, true)), ["Alpha one."]);
    assert_eq!(spoken(&prose(&mut r, "b", "two.", 1, true)), ["Beta two."]);
}

#[test]
fn prose_is_spoken_at_every_verbosity() {
    for v in [Verbosity::Everything, Verbosity::SkipCode] {
        let mut r = rules();
        r.settings.verbosity = v;
        let a = prose(&mut r, "fg", "Hello. ", 0, true);
        assert_eq!(spoken(&a), ["Hello."], "{v:?}");
    }
}

#[test]
fn everything_announces_a_code_block_then_reads_it_and_skip_code_drops_it_silently() {
    // #290, #295: one text for the block: the marked announcement, each
    // marked line (numbered as in the source, the blank one counted), the
    // end.
    let text = "Here it is.\n```python\nprint(1)\n\nx = 2\n```\nDone.\n";
    let mut r = rules();
    r.settings.verbosity = Verbosity::Everything;
    let a = prose(&mut r, "fg", text, 0, true);
    assert_eq!(
        spoken(&a),
        [
            "Here it is.".to_string(),
            format!(
                "{CODE_START}Python code block, 3 lines.\n\
                 {CODE_LINE}Line one: print, open paren, 1, close paren.\n\
                 {CODE_LINE}Line three: x, equals, 2.\n\
                 End of Python code."
            ),
            "Done.".to_string(),
        ]
    );
    let mut r = rules();
    r.settings.verbosity = Verbosity::SkipCode;
    let a = prose(&mut r, "fg", text, 0, true);
    assert_eq!(spoken(&a), ["Here it is.", "Done."]);
}

#[test]
fn verbosity_names_and_their_old_aliases() {
    assert_eq!(Verbosity::parse("everything"), Some(Verbosity::Everything));
    assert_eq!(Verbosity::parse("all"), Some(Verbosity::Everything));
    for old in ["skip_code", "medium", "quiet"] {
        assert_eq!(Verbosity::parse(old), Some(Verbosity::SkipCode), "{old}");
    }
    assert_eq!(Verbosity::parse("read_code"), Some(Verbosity::ReadCode));
    assert_eq!(Verbosity::parse("loud"), None);
    assert_eq!(Verbosity::Everything.as_str(), "everything");
    assert_eq!(Verbosity::ReadCode.as_str(), "read_code");
    assert_eq!(Verbosity::SkipCode.as_str(), "skip_code");
}

#[test]
fn read_code_reads_code_blocks_without_announcing_tools() {
    // #292: the step between skip_code and everything.
    let mut r = rules();
    r.settings.verbosity = Verbosity::ReadCode;
    let a = prose(&mut r, "fg", "Look.\n```js\nx = 1\n```\nDone.\n", 0, true);
    assert_eq!(
        spoken(&a),
        [
            "Look.".to_string(),
            format!(
                "{CODE_START}JavaScript code block, 1 line.\n\
                 {CODE_LINE}Line one: x, equals, 1.\n\
                 End of JavaScript code."
            ),
            "Done.".to_string(),
        ]
    );
    assert!(spoken(&r.tool("fg", "Bash", "ls")).is_empty());
}

#[test]
fn a_new_turn_wipes_the_channel_and_resets_the_assembler() {
    let mut r = rules();
    prose(&mut r, "fg", "Unfinished old sen", 0, false);
    let a = r.turn_start("fg", None, None).unwrap();
    assert_eq!(
        a,
        [Action::Wipe {
            channel: "fg".into(),
            resume: true
        }]
    );
    assert_eq!(
        spoken(&prose(&mut r, "fg", "New text.", 0, true)),
        ["New text."]
    );
}

#[test]
fn late_old_prose_after_a_new_turn_is_not_read() {
    // #174 test_late_old_prose_after_flush_is_not_read
    let mut r = rules();
    prose_t(&mut r, "fg", "Old one. Old two. ", 0, false, 100.0);
    r.turn_start("fg", None, Some(105.0)).unwrap();
    assert_eq!(
        r.stream("fg", None, "Old three. Old four.", 1, true, Some(104.0)),
        Err(Stale)
    );
    assert_eq!(r.turn_end("fg", None, Some(104.5)), Err(Stale));
}

#[test]
fn a_late_old_block_at_index_zero_does_not_lead_the_new_turn() {
    let mut r = rules();
    prose_t(&mut r, "fg", "Old one. ", 0, false, 100.0);
    r.turn_end("fg", None, Some(101.0)).unwrap();
    r.turn_start("fg", None, Some(105.0)).unwrap();
    assert!(r
        .stream("fg", None, "Late tail. Late two.", 0, true, Some(103.0))
        .is_err());
    let a = prose_t(&mut r, "fg", "New A. New B. ", 0, false, 106.0);
    assert_eq!(spoken(&a), ["New A.", "New B."]);
}

#[test]
fn a_stale_index_does_not_swallow_the_new_turns_text() {
    let mut r = rules();
    r.turn_start("fg", None, Some(105.0)).unwrap();
    assert!(r
        .stream("fg", None, "Stale tail. ", 2, false, Some(104.0))
        .is_err());
    let mut heard = Vec::new();
    for (i, text) in ["New A. ", "New B. ", "New C. ", "New D. "]
        .iter()
        .enumerate()
    {
        let a = prose_t(&mut r, "fg", text, i as u32, i == 3, 106.0 + i as f64);
        heard.extend(spoken(&a));
    }
    assert_eq!(heard, ["New A.", "New B.", "New C.", "New D."]);
}

#[test]
fn a_late_old_turn_end_plays_no_chime_and_does_not_release_the_new_turn() {
    let mut r = rules();
    r.settings.minqueue = 5;
    r.turn_start("fg", None, Some(105.0)).unwrap();
    assert!(spoken(&prose_t(&mut r, "fg", "New A. ", 0, false, 106.0)).is_empty());
    assert_eq!(r.turn_end("fg", None, Some(104.0)), Err(Stale));
    // The held prose is still held: only the real turn end releases it.
    let a = r.turn_end("fg", None, Some(107.0)).unwrap();
    assert_eq!(spoken(&a), ["New A."]);
    assert_eq!(earcons(&a), [Earcon::TurnDone]);
}

#[test]
fn unstamped_messages_are_never_stale() {
    let mut r = rules();
    r.turn_start("fg", None, Some(105.0)).unwrap();
    assert_eq!(
        spoken(&prose(&mut r, "fg", "Hello there.", 0, true)),
        ["Hello there."]
    );
}

#[test]
fn a_new_turn_only_guards_its_own_channel() {
    let mut r = rules();
    r.turn_start("fg", None, Some(105.0)).unwrap();
    let a = prose_t(&mut r, "other", "Other reply.", 0, true, 104.0);
    assert_eq!(spoken(&a), ["Other reply."]);
}

#[test]
fn text_naming_an_earlier_turn_is_dropped() {
    let mut r = rules();
    r.turn_start("fg", Some("t1"), None).unwrap();
    assert!(r.stream("fg", Some("t1"), "One. ", 0, false, None).is_ok());
    r.turn_start("fg", Some("t2"), None).unwrap();
    assert_eq!(
        r.stream("fg", Some("t1"), "Late. ", 0, true, None),
        Err(Stale)
    );
    assert_eq!(r.turn_end("fg", Some("t1"), None), Err(Stale));
    assert_eq!(r.turn_start("fg", Some("t1"), None), Err(Stale));
    let a = r
        .stream("fg", Some("t2"), "Fresh. ", 0, true, None)
        .unwrap();
    assert_eq!(spoken(&a), ["Fresh."]);
}

#[test]
fn an_older_turn_start_is_dropped() {
    let mut r = rules();
    r.turn_start("fg", None, Some(110.0)).unwrap();
    assert_eq!(r.turn_start("fg", None, Some(105.0)), Err(Stale));
    assert!(r.turn_start("fg", None, Some(110.0)).is_ok());
}

// -- minqueue --------------------------------------------------------------

#[test]
fn prose_is_held_below_minqueue_then_flushed_at_once() {
    let mut r = rules();
    r.settings.minqueue = 3;
    assert!(spoken(&prose(&mut r, "fg", "One. Two. ", 0, false)).is_empty());
    assert_eq!(
        spoken(&prose(&mut r, "fg", "Three. ", 1, false)),
        ["One.", "Two.", "Three."]
    );
}

#[test]
fn a_blocks_final_is_not_the_turn_boundary() {
    let mut r = rules();
    r.settings.minqueue = 5;
    assert!(spoken(&prose(&mut r, "fg", "Alpha one. Alpha two. ", 0, true)).is_empty());
    assert!(spoken(&prose(&mut r, "fg", "Beta one. Beta two. ", 0, true)).is_empty());
    let a = r.turn_end("fg", None, None).unwrap();
    assert_eq!(
        spoken(&a),
        ["Alpha one.", "Alpha two.", "Beta one.", "Beta two."]
    );
    // After the turn end the rest of the turn flows at once.
    assert_eq!(spoken(&prose(&mut r, "fg", "Late. ", 0, false)), ["Late."]);
}

#[test]
fn minqueue_zero_and_one_read_at_once() {
    for n in [0, 1] {
        let mut r = rules();
        r.settings.minqueue = n;
        assert_eq!(
            spoken(&prose(&mut r, "fg", "Hi there. ", 0, false)),
            ["Hi there."]
        );
    }
}

#[test]
fn a_subagents_tool_is_announced_and_releases_nothing() {
    let mut r = rules();
    r.settings.minqueue = 5;
    prose(&mut r, "fg", "Looking now. ", 0, false);
    assert_eq!(spoken(&r.subagent_tool("fg", "Bash", "ls")), ["ls"]);
    r.settings.verbosity = Verbosity::SkipCode;
    assert!(spoken(&r.subagent_tool("fg", "Bash", "ls")).is_empty());
}

#[test]
fn a_tool_is_late_when_it_started_before_the_last_prompt_decision_or_turn_end() {
    let mut r = rules();
    assert!(!r.late_tool("fg", Some(1.0)), "no turn yet");
    r.turn_start("fg", None, Some(10.0)).unwrap();
    assert!(r.late_tool("fg", Some(9.0)) && !r.late_tool("fg", Some(11.0)));
    let mut a = Ask::new(AskKind::Permission, "Run it?");
    a.t = Some(20.0);
    r.ask("fg", &a);
    assert!(r.late_tool("fg", Some(19.0)) && !r.late_tool("fg", Some(21.0)));
    r.turn_end("fg", None, Some(30.0)).unwrap();
    assert!(r.late_tool("fg", Some(29.0)) && !r.late_tool("fg", Some(31.0)));
    // The processes of a tool and of the question right after it start in
    // any order: a moment later is no sign that it was answered.
    assert!(r.late_tool("fg", Some(30.2)));
    // A decision whose hook arrives out of order does not move it back.
    a.t = Some(25.0);
    r.ask("fg", &a);
    assert!(r.late_tool("fg", Some(29.0)));
    // A prompt right after the turn end (queued): its own tools count.
    r.turn_start("fg", None, Some(30.2)).unwrap();
    assert!(r.late_tool("fg", Some(30.1)) && !r.late_tool("fg", Some(30.5)));
    // A client that sends no time sees no change.
    assert!(!r.late_tool("fg", None));
}

#[test]
fn a_report_sent_as_its_own_block_before_a_short_reply_is_read_once_in_done_and_final() {
    // Antigravity: Stop is the only source of the turn's text, so the hook
    // sends the text before the reply and the reply as two whole blocks.
    let report = "word ".repeat(70).trim().to_string() + ".";
    for mode in [ReadMode::Done, ReadMode::Final] {
        let mut r = mode_rules(mode);
        r.turn_start("fg", None, Some(1.0)).unwrap();
        assert!(spoken(&prose_t(&mut r, "fg", &report, 0, true, 2.0)).is_empty());
        assert!(spoken(&prose_t(&mut r, "fg", "Done.", 0, true, 2.0)).is_empty());
        r.reply("fg", None, "Done.", Some(&report), Some(2.0))
            .unwrap();
        let a = r.turn_end("fg", None, Some(2.0)).unwrap();
        assert_eq!(spoken(&a), [report.as_str(), "Done."], "{mode:?}");
    }
}

#[test]
fn a_tool_announcement_follows_the_held_prose() {
    let mut r = rules();
    r.settings.minqueue = 5;
    prose(&mut r, "fg", "Looking now. ", 0, false);
    let a = r.tool("fg", "Bash", "ls");
    assert_eq!(spoken(&a), ["Looking now.", "ls"]);
    assert_eq!(spoken(&r.tool("fg", "Bash", " ")), ["Running Bash."]);
}

#[test]
fn tools_are_announced_at_everything_and_suppressed_at_skip_code() {
    for (v, n) in [
        (Verbosity::Everything, 1),
        (Verbosity::ReadCode, 0),
        (Verbosity::SkipCode, 0),
    ] {
        let mut r = rules();
        r.settings.verbosity = v;
        assert_eq!(spoken(&r.tool("fg", "Bash", "ls")).len(), n, "{v:?}");
    }
}

#[test]
fn a_new_turn_discards_held_prose() {
    let mut r = rules();
    r.settings.minqueue = 3;
    prose(&mut r, "fg", "One. Two. ", 0, false);
    r.turn_start("fg", None, None).unwrap();
    let a = r.turn_end("fg", None, None).unwrap();
    assert!(spoken(&a).is_empty());
}

// -- read_mode (#222) -------------------------------------------------------

fn mode_rules(mode: ReadMode) -> Rules {
    let mut r = rules();
    r.settings.read_mode = mode;
    r.settings.minqueue = 5;
    r
}

#[test]
fn read_mode_immediate_speaks_each_chunk_whatever_the_queue_size() {
    let mut r = mode_rules(ReadMode::Immediate);
    assert_eq!(spoken(&prose(&mut r, "fg", "One. ", 0, false)), ["One."]);
    assert_eq!(spoken(&prose(&mut r, "fg", "Two. ", 0, false)), ["Two."]);
}

#[test]
fn read_mode_queue_holds_until_the_queue_size_waits() {
    let mut r = mode_rules(ReadMode::Queue);
    r.settings.minqueue = 3;
    assert!(spoken(&prose(&mut r, "fg", "One. Two. ", 0, false)).is_empty());
    assert_eq!(
        spoken(&prose(&mut r, "fg", "Three. ", 1, false)),
        ["One.", "Two.", "Three."]
    );
}

#[test]
fn read_mode_queue_is_released_by_a_tool_run() {
    let mut r = mode_rules(ReadMode::Queue);
    prose(&mut r, "fg", "Looking now. ", 0, false);
    assert_eq!(spoken(&r.tool("fg", "Bash", "ls")), ["Looking now.", "ls"]);
    assert_eq!(
        spoken(&prose(&mut r, "fg", "Found it. ", 1, false)),
        ["Found it."]
    );
}

#[test]
fn read_mode_done_holds_all_prose_until_the_turn_end() {
    let mut r = mode_rules(ReadMode::Done);
    for i in 0..12 {
        let a = prose(&mut r, "fg", &format!("Sentence {i}. "), i, true);
        assert!(spoken(&a).is_empty(), "chunk {i} held");
    }
    let a = r.turn_end("fg", None, None).unwrap();
    assert_eq!(spoken(&a).len(), 12);
    assert_eq!(spoken(&a)[0], "Sentence 0.");
    assert_eq!(earcons(&a), [Earcon::TurnDone]);
    // After the turn end late prose flows at once.
    assert_eq!(spoken(&prose(&mut r, "fg", "Late. ", 0, false)), ["Late."]);
}

#[test]
fn read_mode_done_keeps_holding_through_a_tool_run() {
    let mut r = mode_rules(ReadMode::Done);
    prose(&mut r, "fg", "Looking now. ", 0, false);
    // The tool is announced, the prose stays held.
    assert_eq!(spoken(&r.tool("fg", "Bash", "ls")), ["ls"]);
    assert!(spoken(&prose(&mut r, "fg", "Found it. ", 1, false)).is_empty());
    let a = r.turn_end("fg", None, None).unwrap();
    assert_eq!(spoken(&a), ["Looking now.", "Found it."]);
}

#[test]
fn read_mode_done_flushes_held_prose_before_a_question() {
    let mut r = mode_rules(ReadMode::Done);
    prose(&mut r, "fg", "Two ways to go. ", 0, false);
    let a = r.ask("fg", &question("Which one?", &["A", "B"]));
    assert_eq!(
        spoken(&a),
        ["Two ways to go.", "!Which one? Option 1: A. Option 2: B."]
    );
    assert_eq!(earcons(&a), [Earcon::Choice]);
}

#[test]
fn read_mode_done_flushes_held_prose_before_a_permission_and_a_plan() {
    for (kind, said) in [
        (AskKind::Permission, "!Run ls"),
        (AskKind::Plan, "!Plan ready. Run ls"),
    ] {
        let mut r = mode_rules(ReadMode::Done);
        prose(&mut r, "fg", "Context first. ", 0, false);
        let a = r.ask("fg", &Ask::new(kind, "Run ls"));
        assert_eq!(spoken(&a), ["Context first.", said], "{kind:?}");
        // The turn goes on holding after the decision.
        assert!(spoken(&prose(&mut r, "fg", "More. ", 1, false)).is_empty());
    }
}

#[test]
fn read_mode_done_held_prose_is_noted() {
    let mut r = mode_rules(ReadMode::Done);
    assert!(prose(&mut r, "fg", "One.", 0, true).is_empty());
    let n = notes(&r);
    assert_eq!(n.len(), 1, "{n:?}");
    assert!(
        n[0].1
            .contains("held: waits for the turn end (read_mode done)"),
        "{n:?}"
    );
}

#[test]
fn read_mode_done_held_prose_dropped_by_an_answer_or_a_new_turn_is_noted() {
    // Review of #222: done holds a whole turn, so a drop must show in the log.
    let mut r = mode_rules(ReadMode::Done);
    prose(&mut r, "fg", "One. Two. ", 0, false);
    let _ = notes(&r);
    r.answered("fg");
    let n = notes(&r);
    assert!(
        n.iter()
            .any(|(_, w, _)| w == "dropped: 2 held chunk(s) (answered, read_mode done)"),
        "{n:?}"
    );
    prose(&mut r, "fg", "Three. ", 1, false);
    let _ = notes(&r);
    r.turn_start("fg", None, None).unwrap();
    let n = notes(&r);
    assert!(
        n.iter()
            .any(|(_, w, _)| w == "dropped: 1 held chunk(s) (turn_start, read_mode done)"),
        "{n:?}"
    );
    // Nothing held: no note.
    r.turn_start("fg", None, None).unwrap();
    assert!(notes(&r).is_empty());
}

#[test]
fn read_mode_does_not_change_summaries() {
    for mode in [ReadMode::Immediate, ReadMode::Queue, ReadMode::Done] {
        let mut r = summary_rules();
        r.settings.read_mode = mode;
        assert!(spoken(&prose(&mut r, "fg", "Recorded only. ", 0, true)).is_empty());
        let a = r.turn_end("fg", None, None).unwrap();
        assert!(spoken(&a).is_empty(), "{mode:?}: summaries own the turn");
    }
}

#[test]
fn read_mode_names_round_trip() {
    for m in [ReadMode::Immediate, ReadMode::Queue, ReadMode::Done] {
        assert_eq!(ReadMode::parse(m.as_str()), Some(m));
    }
    assert_eq!(ReadMode::parse("later"), None);
    assert_eq!(ReadMode::parse("immediate"), Some(ReadMode::Immediate));
    assert_eq!(ReadMode::parse("queue"), Some(ReadMode::Queue));
    assert_eq!(ReadMode::parse("done"), Some(ReadMode::Done));
    assert_eq!(ReadMode::parse("final"), Some(ReadMode::Final));
    assert_eq!(ReadMode::Final.as_str(), "final");
}

// -- read_mode final: the final reply only ------------------------------------

fn joined(actions: &[Action]) -> String {
    spoken(actions).join(" ")
}

#[test]
fn read_mode_final_reads_only_the_reply_at_the_turn_end() {
    let mut r = mode_rules(ReadMode::Final);
    assert!(spoken(&prose(&mut r, "fg", "Let me take a look. ", 0, true)).is_empty());
    r.tool("fg", "Bash", "ls");
    assert!(spoken(&prose(&mut r, "fg", "Found it, fixing. ", 0, true)).is_empty());
    r.tool("fg", "Edit", "main.rs");
    assert!(spoken(&prose(&mut r, "fg", "Fixed. Two files changed. ", 0, true)).is_empty());
    r.reply("fg", None, "Fixed. Two files changed.", None, None)
        .unwrap();
    let a = r.turn_end("fg", None, None).unwrap();
    assert_eq!(joined(&a), "Fixed. Two files changed.");
    assert_eq!(earcons(&a), [Earcon::TurnDone]);
    let n = notes(&r);
    assert!(
        n.iter()
            .any(|(_, w, _)| w == "dropped: 4 held chunk(s) (text between tools, read_mode final)"),
        "{n:?}"
    );
    // The reply itself is read, not held.
    assert!(
        n.last().is_some_and(|(_, w, _)| w.starts_with("dropped:")),
        "{n:?}"
    );
}

#[test]
fn read_mode_final_skips_the_reply_shown_again_after_the_turn_end() {
    let mut r = mode_rules(ReadMode::Final);
    r.reply(
        "fg",
        None,
        "All done.

Two files changed.",
        None,
        None,
    )
    .unwrap();
    assert_eq!(
        joined(&r.turn_end("fg", None, None).unwrap()),
        "All done. Two files changed."
    );
    // The last blocks of the reply race the Stop hook.
    assert!(spoken(&prose(&mut r, "fg", "Two files ", 0, false)).is_empty());
    assert!(spoken(&prose(&mut r, "fg", "changed.", 1, true)).is_empty());
    // Other late text is still read.
    assert_eq!(
        spoken(&prose(&mut r, "fg", "Something else. ", 0, true)),
        ["Something else."]
    );
}

#[test]
fn read_mode_final_without_a_reply_reads_what_it_held() {
    // An older Claude Code sends no last_assistant_message: nothing is lost.
    let mut r = mode_rules(ReadMode::Final);
    prose(&mut r, "fg", "Looking now. ", 0, true);
    r.tool("fg", "Bash", "ls");
    prose(&mut r, "fg", "Found it. ", 0, true);
    let a = r.turn_end("fg", None, None).unwrap();
    assert_eq!(spoken(&a), ["Looking now.", "Found it."]);
}

#[test]
fn read_mode_final_a_question_reads_its_lead_in_not_the_text_before() {
    let mut r = mode_rules(ReadMode::Final);
    prose(&mut r, "fg", "Checking the code. ", 0, true);
    r.tool("fg", "Read", "lib.rs");
    r.lead_in("fg", None, "Two ways to go.", None).unwrap();
    let a = r.ask("fg", &question("Which one?", &["A", "B"]));
    assert_eq!(
        spoken(&a),
        ["Two ways to go.", "!Which one? Option 1: A. Option 2: B."]
    );
}

#[test]
fn read_mode_final_a_question_without_a_lead_in_drops_the_text_before() {
    let mut r = mode_rules(ReadMode::Final);
    prose(&mut r, "fg", "Checking the code. ", 0, true);
    let a = r.ask("fg", &question("Which one?", &["A", "B"]));
    assert_eq!(spoken(&a), ["!Which one? Option 1: A. Option 2: B."]);
}

#[test]
fn read_mode_final_a_permission_reads_only_the_prompt() {
    let mut r = mode_rules(ReadMode::Final);
    prose(&mut r, "fg", "Let me run it. ", 0, true);
    let a = r.ask("fg", &Ask::new(AskKind::Permission, "Run ls"));
    assert_eq!(spoken(&a), ["!Run ls"]);
    // The turn goes on; the reply is read at its end.
    r.reply("fg", None, "It ran.", None, None).unwrap();
    assert_eq!(joined(&r.turn_end("fg", None, None).unwrap()), "It ran.");
}

#[test]
fn read_mode_final_a_plan_drops_the_text_before() {
    let mut r = mode_rules(ReadMode::Final);
    prose(&mut r, "fg", "Exploring first. ", 0, true);
    let a = r.ask("fg", &Ask::new(AskKind::Plan, "Run ls"));
    assert_eq!(spoken(&a), ["!Plan ready. Run ls"]);
}

#[test]
fn read_mode_final_a_flushed_reply_stays_skipped() {
    let mut r = mode_rules(ReadMode::Final);
    prose(&mut r, "fg", "Working. ", 0, true);
    r.flush("fg");
    r.reply("fg", None, "All done.", None, None).unwrap();
    assert!(spoken(&r.turn_end("fg", None, None).unwrap()).is_empty());
}

#[test]
fn read_mode_final_reads_a_long_report_before_a_short_reply() {
    let report = "Found it. ".repeat(30);
    let mut r = mode_rules(ReadMode::Final);
    r.reply("fg", None, "Tests are still running.", Some(&report), None)
        .unwrap();
    let a = joined(&r.turn_end("fg", None, None).unwrap());
    assert!(
        a.starts_with("Found it.") && a.ends_with("Tests are still running."),
        "{a}"
    );
    // A long reply, or a short text before it: the reply alone.
    let long = "All good. ".repeat(30);
    for (reply, before) in [(long.as_str(), report.as_str()), ("Done.", "Fixing now.")] {
        let mut r = mode_rules(ReadMode::Final);
        r.reply("fg", None, reply, Some(before), None).unwrap();
        let a = joined(&r.turn_end("fg", None, None).unwrap());
        assert_eq!(a, reply.trim(), "{before}");
    }
}

#[test]
fn the_reply_is_ignored_outside_read_mode_final() {
    let mut r = mode_rules(ReadMode::Done);
    prose(&mut r, "fg", "Looking now. ", 0, true);
    r.reply("fg", None, "Something else.", None, None).unwrap();
    assert_eq!(
        spoken(&r.turn_end("fg", None, None).unwrap()),
        ["Looking now."]
    );
}

#[test]
fn a_new_turn_forgets_the_last_reply() {
    let mut r = mode_rules(ReadMode::Final);
    r.reply("fg", None, "Old reply.", None, None).unwrap();
    r.turn_start("fg", None, None).unwrap();
    prose(&mut r, "fg", "New text. ", 0, true);
    assert_eq!(
        spoken(&r.turn_end("fg", None, None).unwrap()),
        ["New text."]
    );
}

#[test]
fn read_mode_final_with_summaries_summarizes_only_the_final_reply() {
    let mut r = summary_rules();
    r.settings.read_mode = ReadMode::Final;
    prose(&mut r, "fg", "Checking the files now. ", 0, true);
    r.tool("fg", "Bash", "cargo test");
    prose(&mut r, "fg", "Fixing one failure. ", 0, true);
    let final_reply = format!("Fixed the bug and verified everything. {}", PAD.repeat(4));
    r.reply("fg", None, &final_reply, None, None).unwrap();
    let actions = end_and_settle(&mut r, "fg", Some("fg"));
    let jobs: Vec<&str> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Summarize(j) => Some(j.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(jobs.len(), 1, "expected one summary job: {actions:?}");
    assert!(jobs[0].contains("Fixed the bug"), "got: {}", jobs[0]);
    assert!(!jobs[0].contains("Checking the files"), "got: {}", jobs[0]);
    assert!(!jobs[0].contains("Fixing one failure"), "got: {}", jobs[0]);
}

// -- decisions ---------------------------------------------------------------

#[test]
fn a_question_chimes_and_is_spoken_as_a_decision() {
    let mut r = rules();
    let a = r.ask("fg", &question("Which color?", &["Red", "Blue"]));
    assert_eq!(earcons(&a), [Earcon::Choice]);
    assert_eq!(spoken(&a), ["!Which color? Option 1: Red. Option 2: Blue."]);
    assert!(r.awaiting("fg"));
    // A second question of the same set does not chime again.
    let a = r.ask("fg", &question("And size?", &["S"]));
    assert!(earcons(&a).is_empty());
    assert_eq!(spoken(&a), ["!And size? Option 1: S."]);
}

#[test]
fn decisions_are_spoken_at_every_verbosity() {
    for v in [Verbosity::Everything, Verbosity::SkipCode] {
        let mut r = rules();
        r.settings.verbosity = v;
        assert_eq!(
            spoken(&r.ask("fg", &Ask::new(AskKind::Plan, "Do it."))),
            ["!Plan ready. Do it."],
            "{v:?}"
        );
    }
}

#[test]
fn a_plan_has_no_earcon_and_a_permission_has_its_own() {
    let mut r = rules();
    let a = r.ask("fg", &Ask::new(AskKind::Plan, ""));
    assert!(earcons(&a).is_empty());
    assert_eq!(spoken(&a), ["!A plan is ready for your review."]);
    let a = r.ask("fg", &Ask::new(AskKind::Permission, "Run git status"));
    assert_eq!(earcons(&a), [Earcon::Permission]);
    assert_eq!(spoken(&a), ["!Run git status"]);
}

#[test]
fn the_permission_an_unanswered_question_fires_is_dropped_once() {
    // test_daemon_decision_dedup.py (#11 follow-up)
    let mut r = rules();
    r.ask("fg", &question("Pick?", &["a", "b"]));
    // Its lead-in prose streams after the question: it does not clear the
    // mark.
    prose(&mut r, "fg", "Continuing. ", 0, true);
    let a = r.ask(
        "fg",
        &Ask::new(AskKind::Permission, "Claude needs your permission"),
    );
    assert!(a.is_empty(), "no earcon, no text: {a:?}");
    assert!(!r.awaiting("fg"), "the mark is consumed");
    let a = r.ask("fg", &Ask::new(AskKind::Permission, "Run ls"));
    assert_eq!(earcons(&a), [Earcon::Permission]);
    assert_eq!(spoken(&a), ["!Run ls"]);
}

#[test]
fn a_tool_an_answer_or_a_new_turn_clears_the_question_mark() {
    for clear in ["tool", "answered", "turn_start"] {
        let mut r = rules();
        r.ask("fg", &question("Pick?", &["a"]));
        match clear {
            "tool" => {
                r.tool("fg", "Bash", "ls");
            }
            "answered" => {
                r.answered("fg");
            }
            _ => {
                r.turn_start("fg", None, None).unwrap();
            }
        }
        let a = r.ask("fg", &Ask::new(AskKind::Permission, "Run ls"));
        assert_eq!(spoken(&a), ["!Run ls"], "{clear}");
    }
}

#[test]
fn the_mark_is_per_channel() {
    let mut r = rules();
    r.ask("a", &question("Pick?", &["x"]));
    let a = r.ask("b", &Ask::new(AskKind::Permission, "Run ls"));
    assert_eq!(spoken(&a), ["!Run ls"]);
}

#[test]
fn notes_always_hints_at_everything_and_the_once_hint_once_per_channel() {
    let mut ask = question("Pick?", &["A"]);
    ask.notes = Some("Use arrows.".into());
    ask.hint = Some("Press a number.".into());
    ask.hint_once = Some("Selecting is immediate.".into());
    let mut r = rules();
    assert_eq!(
        spoken(&r.ask("fg", &ask)),
        ["!Pick? Option 1: A. Use arrows. Press a number. Selecting is immediate."]
    );
    r.answered("fg");
    assert_eq!(
        spoken(&r.ask("fg", &ask)),
        ["!Pick? Option 1: A. Use arrows. Press a number."]
    );
    assert_eq!(
        spoken(&r.ask("other", &ask)),
        ["!Pick? Option 1: A. Use arrows. Press a number. Selecting is immediate."]
    );
    let mut r = rules();
    r.settings.verbosity = Verbosity::SkipCode;
    assert_eq!(
        spoken(&r.ask("fg", &ask)),
        ["!Pick? Option 1: A. Use arrows."]
    );
}

#[test]
fn a_decision_follows_the_prose_held_before_it() {
    let mut r = rules();
    r.settings.minqueue = 5;
    prose(&mut r, "fg", "Here is the question. ", 0, false);
    let a = r.ask("fg", &question("Pick?", &["A"]));
    assert_eq!(spoken(&a), ["Here is the question.", "!Pick? Option 1: A."]);
}

#[test]
fn an_answer_wipes_the_channel_without_resuming() {
    let mut r = rules();
    assert_eq!(
        r.answered("fg"),
        [Action::Wipe {
            channel: "fg".into(),
            resume: false
        }]
    );
}

// -- earcons and mute ---------------------------------------------------------

#[test]
fn turn_end_plays_turn_done() {
    let mut r = rules();
    assert_eq!(
        earcons(&r.turn_end("fg", None, None).unwrap()),
        [Earcon::TurnDone]
    );
    assert_eq!(r.play(Earcon::Nav), [Action::Earcon(Earcon::Nav)]);
}

#[test]
fn muted_keeps_beeps_and_super_muted_silences_them() {
    // test_muted_keeps_beeps_super_mute_silences_them
    let mut r = rules();
    assert_eq!(r.set_mute_level(1), [Action::Silence]);
    assert!(spoken(&prose(&mut r, "fg", "Hello. ", 0, true)).is_empty());
    let a = r.ask("fg", &question("Pick?", &["A"]));
    assert_eq!(earcons(&a), [Earcon::Choice]);
    assert!(spoken(&a).is_empty(), "decisions are muted too");
    assert_eq!(r.set_mute_level(2), [Action::Silence]);
    assert!(earcons(&r.turn_end("fg", None, None).unwrap()).is_empty());
    assert!(r.play(Earcon::Nav).is_empty());
    assert!(r.set_mute_level(0).is_empty());
    assert_eq!(spoken(&prose(&mut r, "fg", "Back. ", 0, true)), ["Back."]);
    assert_eq!(r.play(Earcon::Nav), [Action::Earcon(Earcon::Nav)]);
}

// -- summaries ------------------------------------------------------------

/// Turn end in summary mode, then the settle window fires.
fn end_and_settle(r: &mut Rules, ch: &str, focused: Option<&str>) -> Vec<Action> {
    let a = r.turn_end(ch, None, None).unwrap();
    let settle = settle_of(&a);
    let mut out = a;
    out.extend(r.fire(&settle, focused));
    out
}

#[test]
fn summary_mode_records_prose_instead_of_speaking_it() {
    let mut r = summary_rules();
    assert!(prose(&mut r, "fg", "A long explanation. ", 0, true).is_empty());
    let a = r.turn_end("fg", None, None).unwrap();
    assert_eq!(earcons(&a), [Earcon::TurnDone]);
    let (after, timer) = timers(&a).remove(0);
    assert_eq!(after, Duration::from_millis(600));
    assert!(matches!(timer, Timer::Settle { .. }));
    assert!(
        jobs(&a).is_empty(),
        "nothing is summarized before the settle"
    );
}

#[test]
fn a_short_focused_turn_is_spoken_raw_without_a_model_call() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "All done here. Nice. ", 0, true);
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    assert!(jobs(&a).is_empty());
    assert_eq!(spoken(&a), ["All done here.", "Nice."]);
}

#[test]
fn a_short_background_turn_joins_the_summary_order() {
    let mut r = summary_rules();
    prose(&mut r, "bg", "All done here. ", 0, true);
    let a = end_and_settle(&mut r, "bg", Some("fg"));
    assert_eq!(spoken(&a), ["All done here."]);
}

#[test]
fn a_long_turn_is_summarized_and_the_summary_spoken() {
    let mut r = summary_rules();
    prose(
        &mut r,
        "fg",
        &format!("First part. {}", PAD.repeat(3)),
        0,
        true,
    );
    prose(
        &mut r,
        "fg",
        &format!("Second part. {}", PAD.repeat(3)),
        1,
        true,
    );
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    let job = jobs(&a).remove(0);
    assert!(!job.leadin);
    assert!(job.text.contains("First part.") && job.text.contains("Second part."));
    assert!(timers(&a)
        .iter()
        .any(|(d, t)| matches!(t, Timer::Watchdog { .. }) && *d == Duration::from_secs(120)));
    let done = r.digest_done(&job, Some("The **digest** body.".into()));
    assert_eq!(spoken(&done), ["The digest body."], "normalized for speech");
}

#[test]
fn a_failed_turn_end_summary_falls_back_to_the_raw_text() {
    let mut r = summary_rules();
    let long = "This is substantive content the user must hear. ".repeat(8);
    prose(&mut r, "fg", &long, 0, true);
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    let job = jobs(&a).remove(0);
    let done = r.digest_done(&job, None);
    assert_eq!(spoken(&done).len(), 1);
    assert!(spoken(&done)[0].contains("substantive content"));
}

#[test]
fn late_prose_restarts_the_settle_window() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "Part one. ", 0, true);
    let first = settle_of(&r.turn_end("fg", None, None).unwrap());
    let a = prose(&mut r, "fg", "Late part. ", 0, true);
    let second = settle_of(&a);
    assert_ne!(first, second);
    assert!(r.fire(&first, Some("fg")).is_empty(), "stale fire");
    assert_eq!(
        spoken(&r.fire(&second, Some("fg"))),
        ["Part one.", "Late part."]
    );
    assert!(r.fire(&second, Some("fg")).is_empty(), "fires once");
}

#[test]
fn a_turn_end_with_no_prose_dispatches_nothing() {
    let mut r = summary_rules();
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    assert!(jobs(&a).is_empty());
    assert!(spoken(&a).is_empty());
}

#[test]
fn a_decision_in_summary_mode_waits_for_its_lead_in_summary() {
    // #16/#83: even a short lead-in is summarized; the question is held
    // until the summary lands, then spoken after it.
    let mut r = summary_rules();
    prose(&mut r, "fg", "Let me check out this repo. ", 0, true);
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    assert_eq!(earcons(&a), [Earcon::Choice], "the chime is instant");
    assert!(spoken(&a).is_empty(), "the question waits for the settle");
    let fired = r.fire(&settle_of(&a), Some("fg"));
    let job = jobs(&fired).remove(0);
    assert!(job.leadin);
    assert_eq!(job.seq, None, "lead-ins bypass the order");
    assert!(
        spoken(&fired).is_empty(),
        "nothing raw, the question is held"
    );
    assert_eq!(r.summary_state("fg"), Some((false, 0, 1, 1)));
    let (cap, _) = timers(&fired)
        .into_iter()
        .find(|(_, t)| matches!(t, Timer::HoldCap { .. }))
        .unwrap();
    assert_eq!(cap, Duration::from_secs(65));
    let done = r.digest_done(&job, Some("I checked the repo.".into()));
    assert_eq!(
        spoken(&done),
        ["I checked the repo.", "!Deploy now? Option 1: Yes."]
    );
}

#[test]
fn an_empty_lead_in_summary_is_dropped_and_the_question_still_speaks() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "Let me verify this. ", 0, true);
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    let fired = r.fire(&settle_of(&a), Some("fg"));
    let job = jobs(&fired).remove(0);
    assert_eq!(
        spoken(&r.digest_done(&job, None)),
        ["!Deploy now? Option 1: Yes."]
    );
}

#[test]
fn a_question_with_no_lead_in_is_not_held() {
    let mut r = summary_rules();
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    let fired = r.fire(&settle_of(&a), Some("fg"));
    assert!(jobs(&fired).is_empty());
    assert_eq!(spoken(&fired), ["!Deploy now? Option 1: Yes."]);
}

#[test]
fn the_hold_cap_speaks_the_question_when_the_summary_is_slow() {
    let mut r = summary_rules();
    prose(
        &mut r,
        "fg",
        "Let me check something first before asking. ",
        0,
        true,
    );
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    let fired = r.fire(&settle_of(&a), Some("fg"));
    let job = jobs(&fired).remove(0);
    let cap = timers(&fired)
        .into_iter()
        .map(|(_, t)| t)
        .find(|t| matches!(t, Timer::HoldCap { .. }))
        .unwrap();
    assert_eq!(
        spoken(&r.fire(&cap, Some("fg"))),
        ["!Deploy now? Option 1: Yes."]
    );
    assert!(r.fire(&cap, Some("fg")).is_empty(), "released once");
    // The summary landing later is spoken, the question not again.
    assert_eq!(
        spoken(&r.digest_done(&job, Some("The digest.".into()))),
        ["The digest."]
    );
}

#[test]
fn the_hold_cap_is_a_no_op_after_the_summary_landed() {
    let mut r = summary_rules();
    prose(
        &mut r,
        "fg",
        "Some context before the question arrives. ",
        0,
        true,
    );
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    let fired = r.fire(&settle_of(&a), Some("fg"));
    let job = jobs(&fired).remove(0);
    r.digest_done(&job, Some("The digest.".into()));
    let cap = timers(&fired)
        .into_iter()
        .map(|(_, t)| t)
        .find(|t| matches!(t, Timer::HoldCap { .. }))
        .unwrap();
    assert!(r.fire(&cap, Some("fg")).is_empty());
}

#[test]
fn an_answer_kills_the_lead_in_summary_and_later_summaries_cover_only_what_follows() {
    let mut r = summary_rules();
    prose(
        &mut r,
        "fg",
        &"A long enough lead-in before the question. ".repeat(10),
        0,
        true,
    );
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    let fired = r.fire(&settle_of(&a), Some("fg"));
    let job = jobs(&fired).remove(0);
    r.answered("fg");
    assert_eq!(r.summary_state("fg"), Some((false, 0, 0, 0)));
    assert!(spoken(&r.digest_done(&job, Some("Too late digest.".into()))).is_empty());
    // The assistant goes on after the answer.
    prose(
        &mut r,
        "fg",
        &"Here is what I did after your answer. ".repeat(10),
        0,
        true,
    );
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    let job = jobs(&a).remove(0);
    assert!(job.text.contains("after your answer"));
    assert!(!job.text.contains("lead-in"));
}

#[test]
fn an_answer_drops_a_decision_waiting_for_the_settle() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "Some lead-in. ", 0, true);
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    assert_eq!(r.summary_state("fg"), Some((true, 1, 0, 0)));
    r.answered("fg");
    assert_eq!(r.summary_state("fg"), Some((false, 0, 0, 0)));
    assert!(r.fire(&settle_of(&a), Some("fg")).is_empty());
}

#[test]
fn a_new_turn_drops_the_summary_in_flight_and_held_questions() {
    let mut r = summary_rules();
    prose(&mut r, "fg", &PAD.repeat(6), 0, true);
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    let job = jobs(&a).remove(0);
    r.turn_start("fg", None, None).unwrap();
    assert!(spoken(&r.digest_done(&job, Some("Old digest.".into()))).is_empty());
}

#[test]
fn lead_in_prose_is_not_voiced_again_at_turn_end() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "Short lead-in. ", 0, true);
    let a = r.ask("fg", &question("Deploy now?", &["Yes"]));
    let fired = r.fire(&settle_of(&a), Some("fg"));
    let job = jobs(&fired).remove(0);
    r.digest_done(&job, Some("Lead-in digest.".into()));
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    assert!(jobs(&a).is_empty());
    assert!(spoken(&a).is_empty(), "already voiced: {a:?}");
}

#[test]
fn a_second_turn_end_keeps_the_first_summary() {
    // #13: only the user cancels; a turn merely ending never drops a
    // finished summary.
    let mut r = summary_rules();
    prose(&mut r, "fg", &PAD.repeat(6), 0, true);
    let first = jobs(&end_and_settle(&mut r, "fg", Some("fg"))).remove(0);
    prose(&mut r, "fg", &PAD.repeat(6), 1, true);
    let second = jobs(&end_and_settle(&mut r, "fg", Some("fg"))).remove(0);
    assert_eq!(
        spoken(&r.digest_done(&second, Some("Two.".into()))),
        Vec::<String>::new(),
        "parked behind the first"
    );
    assert_eq!(
        spoken(&r.digest_done(&first, Some("One.".into()))),
        ["One.", "Two."]
    );
}

#[test]
fn summaries_are_heard_in_turn_finish_order_across_channels() {
    // #88: a fast summary for a later turn waits for a slow earlier one.
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    prose(&mut r, "b", &PAD.repeat(6), 0, true);
    let ja = jobs(&end_and_settle(&mut r, "a", None)).remove(0);
    let jb = jobs(&end_and_settle(&mut r, "b", None)).remove(0);
    assert!(spoken(&r.digest_done(&jb, Some("B.".into()))).is_empty());
    let a = r.digest_done(&ja, Some("A.".into()));
    let order: Vec<(String, String)> = a
        .iter()
        .filter_map(|x| match x {
            Action::Speak { channel, text, .. } => Some((
                channel.clone(),
                text.strip_prefix(SPOKEN).unwrap_or(text).to_string(),
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        order,
        [("a".into(), "A.".into()), ("b".into(), "B.".into())]
    );
}

#[test]
fn the_watchdog_speaks_a_hung_summary_raw_and_releases_the_ones_behind() {
    let mut r = summary_rules();
    prose(
        &mut r,
        "a",
        &format!("Hung turn. {}", PAD.repeat(6)),
        0,
        true,
    );
    prose(&mut r, "b", &PAD.repeat(6), 0, true);
    let ea = end_and_settle(&mut r, "a", None);
    let ja = jobs(&ea).remove(0);
    let jb = jobs(&end_and_settle(&mut r, "b", None)).remove(0);
    assert!(spoken(&r.digest_done(&jb, Some("B.".into()))).is_empty());
    let dog = timers(&ea)
        .into_iter()
        .map(|(_, t)| t)
        .find(|t| matches!(t, Timer::Watchdog { .. }))
        .unwrap();
    let a = r.fire(&dog, None);
    let heard = spoken(&a);
    assert_eq!(heard.len(), 2);
    assert!(heard[0].starts_with("Hung turn."));
    assert_eq!(heard[1], "B.");
    // The hung worker answering at last is ignored.
    assert!(spoken(&r.digest_done(&ja, Some("Late.".into()))).is_empty());
    assert!(r.fire(&dog, None).is_empty());
}

#[test]
fn a_closed_channel_whose_summary_hangs_still_lets_later_summaries_through() {
    // Its watchdog still serves the slot: the summaries behind it are
    // heard, the closed channel's text is not.
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    prose(&mut r, "b", &PAD.repeat(6), 0, true);
    let ea = end_and_settle(&mut r, "a", None);
    let ja = jobs(&ea).remove(0);
    let jb = jobs(&end_and_settle(&mut r, "b", None)).remove(0);
    r.close("a");
    assert!(spoken(&r.digest_done(&jb, Some("B.".into()))).is_empty());
    let dog = timers(&ea)
        .into_iter()
        .map(|(_, t)| t)
        .find(|t| matches!(t, Timer::Watchdog { .. }))
        .unwrap();
    assert_eq!(spoken(&r.fire(&dog, None)), ["B."]);
    assert!(spoken(&r.digest_done(&ja, Some("Late.".into()))).is_empty());
}

#[test]
fn a_closed_channel_never_comes_back_through_a_late_summary() {
    let mut r = summary_rules();
    prose(&mut r, "fg", &PAD.repeat(6), 0, true);
    let job = jobs(&end_and_settle(&mut r, "fg", Some("fg"))).remove(0);
    r.close("fg");
    assert!(r.channels().is_empty());
    assert!(r.digest_done(&job, Some("Ghost.".into())).is_empty());
    // Reopened under the same id: still not resurrected.
    prose(&mut r, "fg", "Hello. ", 0, true);
    assert!(spoken(&r.digest_done(&job, Some("Ghost.".into()))).is_empty());
}

#[test]
fn stop_drops_summaries_in_flight_settling_and_held() {
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    let job = jobs(&end_and_settle(&mut r, "a", None)).remove(0);
    prose(&mut r, "b", "Lead-in. ", 0, true);
    let settle = settle_of(&r.ask("b", &question("Q?", &[])));
    r.stop_all();
    assert!(r.digest_done(&job, Some("A.".into())).is_empty());
    assert!(r.fire(&settle, None).is_empty());
    assert_eq!(r.summary_state("b"), Some((false, 0, 0, 0)));
}

#[test]
fn a_summary_landing_while_muted_is_not_spoken() {
    let mut r = summary_rules();
    prose(&mut r, "fg", &PAD.repeat(6), 0, true);
    let job = jobs(&end_and_settle(&mut r, "fg", Some("fg"))).remove(0);
    r.set_mute_level(1);
    assert!(spoken(&r.digest_done(&job, Some("Digest.".into()))).is_empty());
}

/// Whether each spoken text is a summary release (read past the
/// background policy).
fn releases(actions: &[Action]) -> Vec<bool> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Speak { release, .. } => Some(*release),
            _ => None,
        })
        .collect()
}

#[test]
fn a_summary_and_its_raw_fallback_are_releases_live_prose_is_not() {
    // #195: pipeline.py authorizes a digest delivery past earcon_only.
    let mut r = rules();
    let a = r.stream("bg", None, "Live prose.", 0, true, None).unwrap();
    assert_eq!(releases(&a), [false]);
    let a = r.ask("bg", &Ask::new(AskKind::Plan, "x"));
    assert_eq!(releases(&a), [false]);
    let mut r = summary_rules();
    let long = "This is substantive content the user must hear. ".repeat(8);
    prose(&mut r, "bg", &long, 0, true);
    let a = end_and_settle(&mut r, "bg", Some("fg"));
    let job = jobs(&a).remove(0);
    assert_eq!(
        releases(&r.digest_done(&job, Some("Recap.".into()))),
        [true]
    );
    prose(&mut r, "bg", &long, 0, true);
    let a = end_and_settle(&mut r, "bg", Some("fg"));
    let job = jobs(&a).remove(0);
    assert_eq!(releases(&r.digest_done(&job, None)), [true]);
}

#[test]
fn closing_a_channel_frees_its_turn_state() {
    let mut r = rules();
    r.turn_start("a", None, Some(5.0)).unwrap();
    assert!(r.tracks("a"));
    r.close("a");
    assert!(!r.tracks("a"));
    assert!(r.stream("a", None, "Again.", 0, true, Some(1.0)).is_ok());
}

// -- notes and kinds for the troubleshooting log (#219) ---------------------

fn kinds(actions: &[Action]) -> Vec<&'static str> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Speak { kind, .. } => Some(*kind),
            _ => None,
        })
        .collect()
}

fn notes(r: &Rules) -> Vec<(&'static str, String, Option<String>)> {
    r.take_notes()
        .into_iter()
        .map(|n| (n.kind, n.what, n.text))
        .collect()
}

#[test]
fn every_spoken_text_names_its_kind() {
    let mut r = rules();
    r.settings.verbosity = Verbosity::Everything;
    assert_eq!(
        kinds(&r.stream("fg", None, "Hi.", 0, true, None).unwrap()),
        ["prose"]
    );
    assert_eq!(
        kinds(&r.ask("fg", &question("Pick?", &["A"]))),
        ["question"]
    );
    r.answered("fg");
    assert_eq!(
        kinds(&r.ask("fg", &Ask::new(AskKind::Permission, "Run ls"))),
        ["permission"]
    );
    assert_eq!(
        kinds(&r.ask("fg", &Ask::new(AskKind::Plan, "Do it."))),
        ["plan"]
    );
    assert_eq!(kinds(&r.tool("fg", "Bash", "git status")), ["tool"]);
    assert!(notes(&r).is_empty(), "nothing was held back");
}

#[test]
fn what_is_not_spoken_leaves_a_note_with_the_reason() {
    let mut r = rules();
    r.settings.verbosity = Verbosity::SkipCode;
    // A code block at skip_code.
    let a = prose(&mut r, "fg", "Look:\n```py\nx = 1\n```\n", 0, true);
    assert!(
        spoken(&a).iter().all(|t| !t.contains("code block")),
        "{a:?}"
    );
    let n = notes(&r);
    assert!(
        n.iter()
            .any(|(k, w, t)| *k == "code" && w.contains("skip_code") && t.is_some()),
        "{n:?}"
    );
    // A tool at skip_code.
    assert!(r.tool("fg", "Bash", "ls").is_empty());
    let n = notes(&r);
    assert_eq!(n[0].0, "tool");
    assert!(n[0].1.contains("verbosity skip_code"), "{n:?}");
    assert_eq!(n[0].2.as_deref(), Some("ls"));
    // The permission prompt of an unanswered question (#11).
    r.ask("fg", &question("Pick?", &["A", "B"]));
    let _ = notes(&r);
    assert!(spoken(&r.ask(
        "fg",
        &Ask::new(AskKind::Permission, "Claude needs your permission")
    ))
    .is_empty());
    let n = notes(&r);
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].0, "permission");
    assert!(n[0].1.contains("awaiting its answer"), "{n:?}");
    // Muted: stored, not spoken (#243; the driver logs the store).
    r.set_mute_level(1);
    assert_eq!(
        prose(&mut r, "fg", "Quiet please.", 0, true),
        [Action::Store {
            channel: "fg".into(),
            // In its spoken form, read as it is later (#294).
            text: format!("{SPOKEN}Quiet please."),
            decision: false,
            kind: "prose",
        }]
    );
    r.set_mute_level(2);
    assert!(r.turn_end("fg", None, None).unwrap().is_empty());
    let n = notes(&r);
    assert!(
        n.iter()
            .any(|(k, w, _)| *k == "earcon" && w.contains("turn_done")),
        "{n:?}"
    );
}

#[test]
fn prose_held_below_minqueue_is_noted() {
    let mut r = rules();
    r.settings.minqueue = 3;
    assert!(prose(&mut r, "fg", "One.", 0, true).is_empty());
    let n = notes(&r);
    assert_eq!(n.len(), 1);
    assert!(
        n[0].1.contains("held: 1 chunk(s) wait for minqueue 3"),
        "{n:?}"
    );
}

// -- flush: only the session being read (#228) -----------------------------

fn done_rules() -> Rules {
    Rules::new(Settings {
        read_mode: ReadMode::Done,
        ..Settings::default()
    })
}

/// The notes of `channel` as `kind: what` lines.
fn notes_of(r: &Rules, channel: &str) -> Vec<String> {
    r.take_notes()
        .into_iter()
        .filter(|n| n.channel.as_deref() == Some(channel))
        .map(|n| format!("{}: {}", n.kind, n.what))
        .collect()
}

#[test]
fn flush_while_another_session_streams_keeps_its_message() {
    // #228: flushing the session being read wiped the prose another
    // session was still streaming (summary mode); only its last sentences,
    // arriving after the flush, were heard.
    let mut r = summary_rules();
    prose(&mut r, "wind", &PAD.repeat(6), 0, false);
    prose(&mut r, "dl", "The downloads recap. ", 0, true);
    r.flush("dl");
    prose(&mut r, "wind", "Last words. ", 1, true);
    let job = jobs(&end_and_settle(&mut r, "wind", None)).remove(0);
    assert_eq!(job.text.matches("filler").count(), 6, "{}", job.text);
    assert!(job.text.ends_with("Last words."), "{}", job.text);
}

#[test]
fn flush_stops_only_the_session_being_read() {
    let mut r = done_rules();
    prose(&mut r, "a", "Alpha one. ", 0, true);
    prose(&mut r, "b", "Beta one. ", 0, true);
    r.flush("a");
    assert_eq!(spoken(&r.turn_end("b", None, None).unwrap()), ["Beta one."]);
    assert!(spoken(&r.turn_end("a", None, None).unwrap()).is_empty());
}

#[test]
fn flush_keeps_other_sessions_summaries_and_decisions() {
    let mut r = summary_rules();
    prose(&mut r, "b", &PAD.repeat(6), 0, true);
    let job = jobs(&end_and_settle(&mut r, "b", None)).remove(0);
    prose(&mut r, "c", "Lead-in. ", 0, true);
    r.ask("c", &question("Deploy?", &[]));
    prose(&mut r, "a", "Alpha. ", 0, true);
    r.flush("a");
    assert_eq!(r.summary_state("b"), Some((false, 0, 0, 1)));
    assert_eq!(r.summary_state("c"), Some((true, 1, 0, 0)));
    assert_eq!(spoken(&r.digest_done(&job, Some("B.".into()))), ["B."]);
}

#[test]
fn the_rest_of_a_flushed_reply_is_skipped() {
    // #228 (flush_scope, 2026-10-04): the flushed session is skipped for
    // the whole reply, also the prose that arrives after the flush.
    for mode in [ReadMode::Immediate, ReadMode::Queue, ReadMode::Done] {
        let mut r = Rules::new(Settings {
            read_mode: mode,
            ..Settings::default()
        });
        prose(&mut r, "a", "Heard. ", 0, true);
        r.flush("a");
        r.take_notes();
        assert!(spoken(&prose(&mut r, "a", "After. ", 1, true)).is_empty());
        assert_eq!(
            notes_of(&r, "a"),
            ["prose: dropped: flushed reply"],
            "{mode:?}"
        );
        let end = r.turn_end("a", None, None).unwrap();
        assert!(spoken(&end).is_empty(), "{mode:?}");
        assert_eq!(earcons(&end), [Earcon::TurnDone], "the reply still ends");
    }
}

#[test]
fn the_flushed_reply_is_skipped_until_the_sessions_next_turn_start() {
    let mut r = done_rules();
    prose(&mut r, "a", "Heard. ", 0, true);
    r.flush("a");
    // An answer does not end the reply.
    r.answered("a");
    assert!(spoken(&prose(&mut r, "a", "Still skipped. ", 1, true)).is_empty());
    r.tool("a", "Bash", "");
    r.turn_end("a", None, None).unwrap();
    // Late prose of the flushed reply, after its turn_end (#14).
    assert!(spoken(&prose(&mut r, "a", "Late. ", 2, true)).is_empty());
    r.turn_start("a", None, None).unwrap();
    prose(&mut r, "a", "Next reply. ", 0, true);
    assert_eq!(
        spoken(&r.turn_end("a", None, None).unwrap()),
        ["Next reply."]
    );
}

#[test]
fn a_tool_in_the_flushed_reply_is_not_announced() {
    let mut r = rules();
    r.settings.verbosity = Verbosity::Everything;
    prose(&mut r, "a", "Heard. ", 0, true);
    r.flush("a");
    r.take_notes();
    assert!(spoken(&r.tool("a", "Bash", "Running the tests.")).is_empty());
    assert_eq!(notes_of(&r, "a"), ["tool: not announced: flushed reply"]);
}

#[test]
fn a_question_later_in_the_flushed_reply_is_still_spoken() {
    // #228: a decision needs an answer, so it is read even though the rest
    // of its reply is skipped.
    let mut r = done_rules();
    prose(&mut r, "a", "Heard. ", 0, true);
    r.flush("a");
    prose(&mut r, "a", "Lead-in skipped. ", 1, true);
    let out = r.ask("a", &question("Deploy?", &["Yes", "No"]));
    let said = spoken(&out);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with('!') && said[0].contains("Deploy?"),
        "{said:?}"
    );
    assert_eq!(earcons(&out), [Earcon::Choice]);
    let perm = r.ask("a", &Ask::new(AskKind::Plan, "The plan."));
    assert_eq!(spoken(&perm).len(), 1, "a plan too");
}

#[test]
fn a_question_later_in_a_flushed_summary_reply_is_still_spoken() {
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    r.flush("a");
    prose(&mut r, "a", &PAD.repeat(6), 1, true);
    let asked = r.ask("a", &question("Ship?", &[]));
    let out = r.fire(&settle_of(&asked), None);
    assert!(
        jobs(&out).is_empty(),
        "nothing of the flushed reply to recap"
    );
    let said = spoken(&out);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Ship?"), "{said:?}");
}

#[test]
fn a_flushed_summary_reply_makes_no_summary_and_the_next_turn_does() {
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    r.flush("a");
    prose(&mut r, "a", "After the flush. ", 1, true);
    let a = end_and_settle(&mut r, "a", Some("a"));
    assert!(jobs(&a).is_empty());
    assert!(spoken(&a).is_empty(), "{:?}", spoken(&a));
    r.turn_start("a", None, None).unwrap();
    prose(&mut r, "a", "A new reply. ", 0, true);
    assert_eq!(
        spoken(&end_and_settle(&mut r, "a", Some("a"))),
        ["A new reply."]
    );
}

#[test]
fn a_reply_woken_after_a_flush_is_read() {
    // Review 2026-10-16 #2: a background task woke the agent after the user
    // flushed its last reply (no turn_start). The woken reply is the
    // session's latest message: it is read, not skipped as flushed.
    let mut r = rules();
    r.settings.verbosity = Verbosity::Everything;
    prose(&mut r, "a", "Heard. ", 0, true);
    r.flush("a");
    r.turn_end("a", None, None).unwrap();
    assert!(r.take_new_turn("a"));
    assert_eq!(
        spoken(&r.tool("a", "Bash", "Running the tests.")),
        ["Running the tests."]
    );
    assert_eq!(
        spoken(&prose(&mut r, "a", "The woken reply. ", 0, true)),
        ["The woken reply."]
    );
}

#[test]
fn a_reply_woken_after_flush_all_is_read() {
    // flush scope all flushed b's finished reply; b's woken reply is read.
    let mut r = rules();
    prose(&mut r, "b", "Read. ", 0, true);
    r.turn_end("b", None, None).unwrap();
    assert!(r.flush_ready("b", true).is_some());
    assert!(r.take_new_turn("b"));
    assert_eq!(
        spoken(&prose(&mut r, "b", "The woken reply. ", 0, true)),
        ["The woken reply."]
    );
}

#[test]
fn a_woken_reply_is_held_for_its_own_turn_end_in_read_mode_done() {
    let mut r = done_rules();
    prose(&mut r, "a", "Old reply. ", 0, true);
    assert_eq!(
        spoken(&r.turn_end("a", None, None).unwrap()),
        ["Old reply."]
    );
    assert!(r.take_new_turn("a"));
    assert!(r.writing("a"), "the woken reply is still being written");
    assert!(spoken(&prose(&mut r, "a", "Woken. ", 0, true)).is_empty());
    assert_eq!(spoken(&r.turn_end("a", None, None).unwrap()), ["Woken."]);
    assert!(!r.writing("a"));
}

#[test]
fn turning_summaries_off_before_turn_end_speaks_the_kept_prose() {
    // Review 2026-10-16 #13: the prose kept for the summary was lost.
    let mut r = summary_rules();
    prose(&mut r, "a", "Kept for the summary. ", 0, true);
    r.settings.summaries.enabled = false;
    let end = r.turn_end("a", None, None).unwrap();
    assert_eq!(spoken(&end), ["Kept for the summary."]);
}

#[test]
fn turning_summaries_off_in_the_settle_window_speaks_the_kept_prose() {
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    let end = r.turn_end("a", None, None).unwrap();
    assert!(spoken(&end).is_empty());
    r.settings.summaries.enabled = false;
    let out = r.fire(&settle_of(&end), Some("a"));
    assert!(jobs(&out).is_empty());
    let said = spoken(&out);
    assert_eq!(said.len(), 6, "{said:?}");
}

#[test]
fn turning_summaries_off_mid_turn_speaks_the_kept_prose_before_what_follows() {
    let mut r = summary_rules();
    prose(&mut r, "a", "Kept one. ", 0, true);
    r.settings.summaries.enabled = false;
    assert_eq!(
        spoken(&prose(&mut r, "a", "Then two. ", 0, true)),
        ["Kept one.", "Then two."]
    );
    assert!(spoken(&r.turn_end("a", None, None).unwrap()).is_empty());
}

#[test]
fn turning_summaries_on_mid_turn_does_not_recap_what_was_already_read() {
    let mut r = rules();
    assert_eq!(
        spoken(&prose(&mut r, "a", "Read aloud. ", 0, true)),
        ["Read aloud."]
    );
    r.settings.summaries.enabled = true;
    prose(&mut r, "a", "Kept. ", 0, true);
    let out = end_and_settle(&mut r, "a", Some("a"));
    assert_eq!(spoken(&out), ["Kept."]);
}

// -- flush_scope all: every ready message (#228) ---------------------------

#[test]
fn flush_ready_drops_a_finished_turns_work_and_keeps_a_turn_still_arriving() {
    let mut r = summary_rules();
    // b finished its turn: its summary is in flight.
    prose(&mut r, "b", &PAD.repeat(6), 0, true);
    let job = jobs(&end_and_settle(&mut r, "b", None)).remove(0);
    // c is still writing.
    prose(&mut r, "c", &PAD.repeat(6), 0, false);
    assert!(!r.writing("b"));
    assert!(r.writing("c"));
    r.take_notes();
    assert!(r.flush_ready("b", false).is_some());
    assert!(
        r.flush_ready("c", true).is_none(),
        "a turn still arriving stays"
    );
    assert_eq!(
        notes_of(&r, "b"),
        ["summary: cancelled (flush): 1 summary in flight"]
    );
    assert!(spoken(&r.digest_done(&job, Some("B.".into()))).is_empty());
    // b is not skipped for later: only the session being read is.
    prose(&mut r, "c", "Last words. ", 1, true);
    let c = jobs(&end_and_settle(&mut r, "c", None)).remove(0);
    assert_eq!(c.text.matches("filler").count(), 6, "{}", c.text);
}

#[test]
fn flush_ready_with_nothing_to_drop_says_so() {
    let mut r = done_rules();
    prose(&mut r, "b", "Done. ", 0, true);
    r.turn_end("b", None, None).unwrap();
    assert!(r.flush_ready("b", false).is_none());
    assert!(r.flush_ready("ghost", true).is_none());
    // Nothing was flushed: its late prose is still read.
    assert_eq!(spoken(&prose(&mut r, "b", "Late. ", 0, true)), ["Late."]);
}

#[test]
fn flush_all_skips_the_late_prose_of_another_sessions_flushed_reply() {
    // Review of #228: b's reply ended and its text was queued in L2 (the
    // driver says so); late prose of that reply (#14) is skipped too.
    let mut r = rules();
    prose(&mut r, "b", "Read. ", 0, true);
    r.turn_end("b", None, None).unwrap();
    r.take_notes();
    assert!(r.flush_ready("b", true).is_some());
    assert!(spoken(&prose(&mut r, "b", "Late. ", 1, true)).is_empty());
    assert_eq!(notes_of(&r, "b"), ["prose: dropped: flushed reply"]);
    // Its next reply is read as usual.
    r.turn_start("b", None, None).unwrap();
    assert_eq!(
        spoken(&prose(&mut r, "b", "Next reply. ", 0, true)),
        ["Next reply."]
    );
}

#[test]
fn flush_all_skips_late_prose_after_cancelling_a_summary() {
    // Summaries on: the settle window was cancelled, so late prose would be
    // kept and never summarized; it is dropped instead.
    let mut r = summary_rules();
    prose(&mut r, "b", &PAD.repeat(6), 0, true);
    let a = r.turn_end("b", None, None).unwrap();
    let settle = settle_of(&a);
    assert!(r.flush_ready("b", false).is_some());
    r.take_notes();
    assert!(spoken(&prose(&mut r, "b", "Late. ", 1, true)).is_empty());
    assert_eq!(notes_of(&r, "b"), ["prose: dropped: flushed reply"]);
    assert!(jobs(&r.fire(&settle, None)).is_empty());
}

#[test]
fn a_session_without_a_turn_end_is_still_writing() {
    let mut r = done_rules();
    assert!(!r.writing("ghost"));
    r.turn_start("a", None, None).unwrap();
    assert!(r.writing("a"));
    r.turn_end("a", None, None).unwrap();
    assert!(!r.writing("a"));
    r.turn_start("a", None, None).unwrap();
    assert!(r.writing("a"));
}

#[test]
fn flush_drop_is_logged() {
    // #228: what a flush drops leaves a note with the session, the count
    // and the reason (it was silent).
    let mut r = done_rules();
    prose(&mut r, "a", "One. Two. ", 0, true);
    r.take_notes();
    r.flush("a");
    assert_eq!(
        notes_of(&r, "a"),
        ["prose: dropped: 2 held chunk(s) (flush, read_mode done)"]
    );

    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    end_and_settle(&mut r, "a", None);
    r.ask("a", &question("Deploy?", &[]));
    prose(&mut r, "a", "More text. ", 0, true);
    r.take_notes();
    r.flush("a");
    let notes = notes_of(&r, "a");
    assert_eq!(
        notes,
        [
            "prose: dropped: 1 chunk(s) kept for the summary (flush)",
            "summary: cancelled (flush): 1 summary in flight, the settle window",
            "question: spoken now: the summary it waited for was flushed",
        ],
        "{notes:?}"
    );
}

#[test]
fn stop_drop_is_logged_for_every_session() {
    let mut r = done_rules();
    prose(&mut r, "a", "One. ", 0, true);
    prose(&mut r, "b", "Two. Three. ", 0, true);
    r.take_notes();
    r.stop_all();
    let notes: Vec<String> = r
        .take_notes()
        .into_iter()
        .map(|n| format!("{} {}", n.channel.unwrap_or_default(), n.what))
        .collect();
    assert_eq!(
        notes,
        [
            "a dropped: 1 held chunk(s) (stop, read_mode done)",
            "b dropped: 2 held chunk(s) (stop, read_mode done)",
        ]
    );
}

#[test]
fn flush_of_a_session_without_turn_state_does_nothing() {
    let mut r = rules();
    r.flush("ghost");
    assert!(r.channels().is_empty());
    assert!(r.take_notes().is_empty());
}

#[test]
fn flush_of_a_question_keeps_its_permission_prompt_silent() {
    // #228 review: flushing the question being read does not answer it, so
    // the permission prompt the same question fires stays suppressed (#11).
    let mut r = rules();
    r.ask("a", &question("Deploy?", &[]));
    r.flush("a");
    assert!(r.awaiting("a"));
    let out = r.ask(
        "a",
        &Ask::new(AskKind::Permission, "Claude needs your permission"),
    );
    assert!(spoken(&out).is_empty(), "{:?}", spoken(&out));
    assert!(earcons(&out).is_empty());
}

#[test]
fn flush_speaks_the_decisions_that_waited_for_the_summary() {
    // #228 review: skipping a session's recap must not lose its question.
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    end_and_settle(&mut r, "a", None);
    r.ask("a", &question("Deploy?", &[]));
    r.take_notes();
    let out = r.flush("a");
    let said = spoken(&out);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].starts_with('!') && said[0].contains("Deploy?"),
        "{said:?}"
    );
    assert!(notes_of(&r, "a")
        .contains(&"question: spoken now: the summary it waited for was flushed".to_string()));

    // Held behind the summary in flight (after the settle window).
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    end_and_settle(&mut r, "a", None);
    let asked = r.ask("a", &question("Ship?", &[]));
    r.fire(&settle_of(&asked), None);
    assert_eq!(r.summary_state("a").map(|s| s.2), Some(1), "held");
    let said = spoken(&r.flush("a"));
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("Ship?"), "{said:?}");
}

#[test]
fn stop_still_drops_the_decisions_that_waited_for_the_summary() {
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    end_and_settle(&mut r, "a", None);
    r.ask("a", &question("Deploy?", &[]));
    r.take_notes();
    r.stop_all();
    assert!(
        notes_of(&r, "a").contains(&"question: dropped: waited for the summary (stop)".to_string())
    );
    assert!(!r.awaiting("a"));
}

// -- question sets (#283) ---------------------------------------------------

/// Rules with `question_step` on: one question at a time (#283; off by
/// default since #320).
fn stepping() -> Rules {
    let mut r = rules();
    r.settings.question_step = true;
    r
}

#[test]
fn with_question_step_off_every_question_of_a_set_is_read_in_order() {
    // #320: the default reads the whole set without stopping.
    let mut r = rules();
    let a = ask_set(&mut r, "fg", 3);
    assert_eq!(
        spoken(&a),
        [
            "!Question 1 of 3. Q1? Option 1: Yes. Use arrows. Press a number. Selecting is immediate.",
            "!Question 2 of 3. Q2? Option 1: Yes.",
            "!Question 3 of 3. Q3? Option 1: Yes.",
        ]
    );
    assert_eq!(earcons(&a), [Earcon::Choice], "one chime for the set");
    assert!(r.awaiting("fg"));
    assert_eq!(r.question_set("fg"), None, "no stepping set");
}

#[test]
fn a_question_of_another_tool_use_plays_its_chime_while_one_waits() {
    // An agent that works on while its question waits (Codex) asks again.
    let mut r = rules();
    let mut ask = |id: &str| {
        let set = question_set(2).into_iter().map(|mut q| {
            q.tool_use_id = Some(id.into());
            q
        });
        let a: Vec<Action> = set.flat_map(|q| r.ask("fg", &q)).collect();
        earcons(&a)
    };
    assert_eq!(ask("q1"), [Earcon::Choice], "one chime for the set");
    assert_eq!(ask("q2"), [Earcon::Choice], "a new set waits too");
    assert_eq!(ask("q2"), [], "the same set again");
}

/// A set of `n` questions as the hook sends it: `set` on each, the hints
/// and notes on the first.
fn question_set(n: usize) -> Vec<Ask> {
    (0..n)
        .map(|i| {
            let mut a = question(&format!("Q{}?", i + 1), &["Yes"]);
            a.set = Some((i, n));
            if i == 0 {
                a.notes = Some("Use arrows.".into());
                a.hint = Some("Press a number.".into());
                a.hint_once = Some("Selecting is immediate.".into());
            }
            a
        })
        .collect()
}

/// Ask every question of a set; the actions of all of them.
fn ask_set(r: &mut Rules, ch: &str, n: usize) -> Vec<Action> {
    question_set(n).iter().flat_map(|a| r.ask(ch, a)).collect()
}

#[test]
fn a_question_set_reads_only_its_first_question_with_question_1_of_n() {
    // Bug 1 of #283: the 4 questions were read back to back.
    let mut r = stepping();
    let a = ask_set(&mut r, "fg", 4);
    assert_eq!(
        spoken(&a),
        ["!Question 1 of 4. Q1? Option 1: Yes. Use arrows. Press a number. Selecting is immediate."]
    );
    assert_eq!(earcons(&a), [Earcon::Choice], "one chime for the set");
    assert!(r.awaiting("fg"));
}

#[test]
fn the_other_questions_of_a_set_are_kept_not_spoken() {
    let mut r = stepping();
    let set = question_set(3);
    r.ask("fg", &set[0]);
    r.take_notes();
    assert!(spoken(&r.ask("fg", &set[1])).is_empty());
    let notes = r.take_notes();
    assert!(
        notes
            .iter()
            .any(|n| n.what == "kept for navigation: question 2 of 3 (#283)"),
        "{notes:?}"
    );
    assert_eq!(r.question_set("fg"), Some((0, 3)));
}

#[test]
fn a_single_question_has_no_question_1_of_1_prefix() {
    let mut r = stepping();
    let mut one = question("Pick?", &["A"]);
    one.set = Some((0, 1));
    assert_eq!(
        spoken(&r.ask("fg", &one)),
        ["!Pick? Option 1: A."],
        "a set of one is a plain question"
    );
    // It is still a set of one, so the navigation reaches it.
    assert_eq!(r.question_set("fg"), Some((0, 1)));
    // Without the set fields, every question is read as before.
    let mut r = stepping();
    let a: Vec<Action> = ["One?", "Two?"]
        .iter()
        .flat_map(|q| r.ask("fg", &question(q, &[])))
        .collect();
    assert_eq!(spoken(&a), ["!One?", "!Two?"]);
}

#[test]
fn navigate_from_the_text_goes_to_question_one() {
    for step in [Step::Next, Step::Previous] {
        let mut r = stepping();
        ask_set(&mut r, "fg", 3);
        r.bind_question("fg", 7, false);
        let nav = r.navigate("fg", step, false).expect("a set");
        assert_eq!((nav.entry, nav.index, nav.size, nav.edge), (7, 0, 3, false));
        assert_eq!(
            nav.text,
            "Question 1 of 3. Q1? Option 1: Yes. Use arrows. Press a number."
        );
    }
}

#[test]
fn next_question_moves_on_and_edges_on_the_last() {
    let mut r = stepping();
    ask_set(&mut r, "fg", 3);
    // No entry yet (nothing spoken): nothing to navigate.
    assert_eq!(r.navigate("fg", Step::Next, true), None);
    r.bind_question("fg", 7, false);
    let nav = r.navigate("fg", Step::Next, true).unwrap();
    assert_eq!((nav.index, nav.edge), (1, false));
    assert_eq!(
        nav.text,
        "Question 2 of 3. Q2? Option 1: Yes. Use arrows. Press a number."
    );
    assert_eq!(r.navigate("fg", Step::Next, true).unwrap().index, 2);
    let edge = r.navigate("fg", Step::Next, true).unwrap();
    assert_eq!((edge.index, edge.edge), (2, true), "the last one stays");
    assert_eq!(r.question_set("fg"), Some((2, 3)));
    assert_eq!(r.navigate("other", Step::Next, true), None);
}

#[test]
fn previous_question_on_question_one_restarts_it() {
    let mut r = stepping();
    ask_set(&mut r, "fg", 2);
    r.bind_question("fg", 7, false);
    r.navigate("fg", Step::Next, true);
    assert_eq!(r.navigate("fg", Step::Previous, true).unwrap().index, 0);
    let again = r.navigate("fg", Step::Previous, true).unwrap();
    assert_eq!((again.index, again.edge), (0, false), "question 1 again");
    // Up: question 1, whichever question was current.
    r.navigate("fg", Step::Next, true);
    assert_eq!(r.rewind_questions("fg").unwrap().index, 0);
    assert_eq!(r.question_set("fg"), Some((0, 2)));
}

#[test]
fn answered_and_turn_start_forget_the_question_set() {
    let mut r = stepping();
    ask_set(&mut r, "fg", 2);
    r.answered("fg");
    assert_eq!(r.question_set("fg"), None);
    ask_set(&mut r, "fg", 2);
    r.turn_start("fg", None, None).unwrap();
    assert_eq!(r.question_set("fg"), None);
    ask_set(&mut r, "fg", 2);
    r.tool("fg", "Bash", "ls");
    assert_eq!(r.question_set("fg"), None);
    // A flush keeps it: the user can still navigate after Down.
    ask_set(&mut r, "fg", 2);
    r.flush("fg");
    assert_eq!(r.question_set("fg"), Some((0, 2)));
    // A plain question replaces it with a set of one.
    r.ask("fg", &question("Other?", &[]));
    assert_eq!(r.question_set("fg"), Some((0, 1)));
}

#[test]
fn the_set_hint_and_notes_are_read_with_each_question_and_hint_once_once() {
    let mut r = stepping();
    let a = ask_set(&mut r, "fg", 2);
    assert!(spoken(&a)[0].ends_with("Use arrows. Press a number. Selecting is immediate."));
    r.bind_question("fg", 7, false);
    let q2 = r.navigate("fg", Step::Next, true).unwrap().text;
    assert!(
        q2.ends_with("Q2? Option 1: Yes. Use arrows. Press a number."),
        "{q2}"
    );
    // At verbosity skip_code: the notes alone.
    let mut r = stepping();
    r.settings.verbosity = Verbosity::SkipCode;
    let a = ask_set(&mut r, "fg", 2);
    assert_eq!(
        spoken(&a),
        ["!Question 1 of 2. Q1? Option 1: Yes. Use arrows."]
    );
}

// -- delta order (#286) ----------------------------------------------------

/// Each delta of a block comes from its own hook process, so they race:
/// the log of #286 had 0, 2 (final), 1.
fn out_of_order(r: &mut Rules, ch: &str) -> Vec<String> {
    let mut heard = Vec::new();
    heard.extend(spoken(&prose(r, ch, "Both work. ", 0, false)));
    heard.extend(spoken(&prose(r, ch, "Public part. ", 2, true)));
    heard.extend(spoken(&prose(r, ch, "Local only. ", 1, false)));
    heard
}

#[test]
fn deltas_that_arrive_out_of_order_are_read_in_index_order() {
    for mode in [ReadMode::Immediate, ReadMode::Queue, ReadMode::Done] {
        for whole in [false, true] {
            let mut r = mode_rules(mode);
            r.settings.minqueue = 1;
            r.set_whole_messages(whole);
            let mut heard = out_of_order(&mut r, "fg");
            heard.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
            let heard = heard.join(" ").replace("\n\n", " ");
            assert_eq!(
                heard, "Both work. Local only. Public part.",
                "{mode:?} whole {whole}"
            );
        }
    }
}

#[test]
fn a_missing_delta_is_released_at_the_turn_end() {
    for mode in [ReadMode::Immediate, ReadMode::Queue, ReadMode::Done] {
        let mut r = mode_rules(mode);
        r.settings.minqueue = 1;
        let mut heard = spoken(&prose(&mut r, "fg", "First. ", 0, false));
        heard.extend(spoken(&prose(&mut r, "fg", "Third. ", 2, true)));
        // Delta 1 never comes: the turn end reads the rest.
        heard.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
        assert_eq!(heard, ["First.", "Third."], "{mode:?}");
        // When it comes after all, it is read too: never dropped.
        assert_eq!(
            spoken(&prose(&mut r, "fg", "Second. ", 1, true)),
            ["Second."],
            "{mode:?}"
        );
    }
}

fn gap_of(actions: &[Action]) -> Timer {
    let gaps: Vec<_> = timers(actions)
        .into_iter()
        .filter(|(_, t)| matches!(t, Timer::Gap { .. }))
        .collect();
    assert_eq!(gaps.len(), 1, "one gap timer: {actions:?}");
    assert_eq!(gaps[0].0, DELTA_GAP);
    gaps[0].1.clone()
}

#[test]
fn a_delta_ahead_of_a_missing_one_waits_briefly_for_it() {
    let mut r = mode_rules(ReadMode::Immediate);
    assert_eq!(spoken(&prose(&mut r, "fg", "One. ", 0, false)), ["One."]);
    // Delta 2 waits for delta 1, and one gap timer is armed.
    let a = prose(&mut r, "fg", "Three. ", 2, false);
    assert!(spoken(&a).is_empty());
    let gap = gap_of(&a);
    assert!(timers(&prose(&mut r, "fg", "Four. ", 3, true)).is_empty());
    assert_eq!(
        spoken(&prose(&mut r, "fg", "Two. ", 1, false)),
        ["Two.", "Three.", "Four."]
    );
    // Its timer fires later and does nothing.
    assert!(r.fire(&gap, Some("fg")).is_empty());
    // The next block starts at 0 again, in order.
    assert_eq!(spoken(&prose(&mut r, "fg", "Next. ", 0, true)), ["Next."]);
}

#[test]
fn a_missing_delta_never_holds_back_the_rest() {
    // The gap timer reads what is held, in order, without the missing one.
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "fg", "One. ", 0, false);
    let gap = gap_of(&prose(&mut r, "fg", "Four. ", 3, true));
    prose(&mut r, "fg", "Three. ", 2, false);
    assert_eq!(spoken(&r.fire(&gap, Some("fg"))), ["Three.", "Four."]);
    // The missing delta, late after all, is read rather than dropped.
    assert_eq!(spoken(&prose(&mut r, "fg", "Two. ", 1, false)), ["Two."]);

    // The next block starting releases the held ones first.
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "fg", "One. ", 0, false);
    prose(&mut r, "fg", "Three. ", 2, true);
    r.take_notes();
    assert_eq!(
        spoken(&prose(&mut r, "fg", "New block. ", 0, true)),
        ["Three.", "New block."]
    );
    assert_eq!(
        notes_of(&r, "fg"),
        ["prose: released: 1 delta(s) held for their order without delta(s) [1] (next block, #286)"]
    );

    // A decision reads its lead-in first, held deltas included.
    let mut r = mode_rules(ReadMode::Done);
    prose(&mut r, "fg", "One. ", 0, false);
    prose(&mut r, "fg", "Three. ", 2, true);
    assert_eq!(
        spoken(&r.ask("fg", &question("Pick?", &[]))),
        ["One.", "Three.", "!Pick?"]
    );

    // So does a tool run outside read mode done.
    let mut r = mode_rules(ReadMode::Queue);
    r.settings.verbosity = Verbosity::Everything;
    prose(&mut r, "fg", "One. ", 0, false);
    prose(&mut r, "fg", "Three. ", 2, true);
    assert_eq!(
        spoken(&r.tool("fg", "Bash", "ls")),
        ["One.", "Three.", "ls"]
    );
}

#[test]
fn a_new_turn_or_a_flush_drops_the_held_deltas_with_a_note() {
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "fg", "Old. ", 0, false);
    let gap = gap_of(&prose(&mut r, "fg", "Old three. ", 2, true));
    r.take_notes();
    r.turn_start("fg", None, None).unwrap();
    assert_eq!(
        notes_of(&r, "fg"),
        ["prose: dropped: 1 delta(s) held for their order (turn_start, #286)"]
    );
    // The old gap timer does nothing; the new turn starts at 0.
    assert!(r.fire(&gap, Some("fg")).is_empty());
    assert_eq!(spoken(&prose(&mut r, "fg", "New. ", 0, false)), ["New."]);

    prose(&mut r, "fg", "Ahead. ", 2, true);
    r.take_notes();
    r.flush("fg");
    assert_eq!(
        notes_of(&r, "fg"),
        ["prose: dropped: 1 delta(s) held for their order (flush, #286)"]
    );
}

#[test]
fn ordered_deltas_keep_their_paragraphs_in_whole_messages() {
    // Send mode message, immediate: each paragraph is one request.
    let mut r = mode_rules(ReadMode::Immediate);
    r.set_whole_messages(true);
    let mut heard = spoken(&prose(&mut r, "fg", "Para one.\n\nPara ", 0, false));
    heard.extend(spoken(&prose(&mut r, "fg", "End.", 2, true)));
    heard.extend(spoken(&prose(&mut r, "fg", "two. ", 1, false)));
    assert_eq!(heard, ["Para one.", "Para two. End."]);
}

#[test]
fn a_summary_gets_the_deltas_in_index_order() {
    let mut r = summary_rules();
    out_of_order(&mut r, "fg");
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    assert_eq!(spoken(&a).join(" "), "Both work. Local only. Public part.");
}

#[test]
fn deltas_that_arrive_after_the_turn_end_are_read_in_index_order() {
    // The Stop hook races the last block's deltas too (the live log has
    // deltas after turn_end, #14): a block that arrives whole after the
    // turn end, 1 before 0, is still read 0, 1.
    for mode in [ReadMode::Immediate, ReadMode::Queue, ReadMode::Done] {
        let mut r = mode_rules(mode);
        r.settings.minqueue = 1;
        let mut heard = spoken(&prose(&mut r, "fg", "Before the tool. ", 0, true));
        heard.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
        heard.extend(spoken(&prose(&mut r, "fg", "Second. ", 1, true)));
        heard.extend(spoken(&prose(&mut r, "fg", "First. ", 0, false)));
        assert_eq!(heard, ["Before the tool.", "First.", "Second."], "{mode:?}");
    }
    // A late delta whose block start never comes still waits only briefly.
    let mut r = rules();
    prose(&mut r, "fg", "Done. ", 0, true);
    r.turn_end("fg", None, None).unwrap();
    let gap = gap_of(&prose(&mut r, "fg", "Orphan. ", 1, true));
    assert_eq!(spoken(&r.fire(&gap, Some("fg"))), ["Orphan."]);
}

#[test]
fn a_given_up_index_does_not_jump_ahead_in_the_next_block() {
    // Block A gives up its delta 2 at the gap timer. Once block B has
    // started, an index 2 is B's: B's 2 before B's 1 still waits for it.
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "fg", "A zero. ", 0, false);
    prose(&mut r, "fg", "A one. ", 1, false);
    let gap = gap_of(&prose(&mut r, "fg", "A three. ", 3, true));
    assert_eq!(spoken(&r.fire(&gap, Some("fg"))), ["A three."]);
    let mut heard = spoken(&prose(&mut r, "fg", "B zero. ", 0, false));
    heard.extend(spoken(&prose(&mut r, "fg", "B two. ", 2, true)));
    heard.extend(spoken(&prose(&mut r, "fg", "B one. ", 1, false)));
    assert_eq!(heard, ["B zero.", "B one.", "B two."]);
}

#[test]
fn a_gap_timer_of_a_closed_channel_does_not_cut_a_new_wait_short() {
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "fg", "Old. ", 0, false);
    let old = gap_of(&prose(&mut r, "fg", "Old two. ", 2, true));
    r.close("fg");
    prose(&mut r, "fg", "New. ", 0, false);
    let new = gap_of(&prose(&mut r, "fg", "New two. ", 2, true));
    assert!(spoken(&r.fire(&old, Some("fg"))).is_empty(), "stale timer");
    assert_eq!(spoken(&r.fire(&new, Some("fg"))), ["New two."]);
}

// -- following the question on screen (#323) ---------------------------------

#[test]
fn a_question_shown_on_screen_moves_a_stepping_set_to_it() {
    let mut r = stepping();
    ask_set(&mut r, "fg", 3);
    r.bind_question("fg", 7, false);
    // The question already current is ignored (the widget appearing).
    assert_eq!(r.question_shown("fg", Shown::Text("Q1?")), None);
    let Some(ShownMove::Land(nav)) = r.question_shown("fg", Shown::Text("  q2? ")) else {
        panic!("landed");
    };
    assert_eq!((nav.entry, nav.index, nav.size), (7, 1, 3));
    assert_eq!(
        r.question_shown("fg", Shown::Text("Q2?")),
        None,
        "already there"
    );
    let Some(ShownMove::Land(back)) = r.question_shown("fg", Shown::Text("Q1?")) else {
        panic!("back");
    };
    assert_eq!(back.index, 0);
    assert_eq!(r.question_shown("fg", Shown::Text("Something else?")), None);
    assert_eq!(r.question_shown("other", Shown::Text("Q1?")), None);
}

#[test]
fn a_question_shown_on_screen_jumps_in_a_set_read_in_order() {
    let mut r = rules();
    ask_set(&mut r, "fg", 3);
    for e in [10, 11, 12] {
        r.bind_question("fg", e, false);
    }
    assert_eq!(r.question_shown("fg", Shown::Text("Q1?")), None);
    assert_eq!(
        r.question_shown("fg", Shown::Text("Q3?")),
        Some(ShownMove::Entry {
            entry: 12,
            index: 2,
            size: 3
        })
    );
    assert_eq!(r.question_shown("fg", Shown::Text("Q3?")), None);
}

#[test]
fn a_followed_set_read_in_order_sets_aside_the_questions_not_on_screen() {
    // Owner, 2026-10-16: only the question on screen is read.
    let mut r = rules();
    ask_set(&mut r, "fg", 3);
    for e in [10, 11, 12] {
        r.bind_question("fg", e, false);
    }
    assert!(r.read_set_aside("fg").is_empty(), "nobody follows it yet");
    assert_eq!(r.shown_entry("fg"), None);
    assert_eq!(r.question_shown("fg", Shown::Text("Q1?")), None);
    assert_eq!(
        r.read_set_aside("fg"),
        [(10, false), (11, true), (12, true)]
    );
    assert_eq!(r.shown_entry("fg"), Some(10));
    r.question_shown("fg", Shown::Text("Q2?"));
    assert_eq!(
        r.read_set_aside("fg"),
        [(10, true), (11, false), (12, true)]
    );
    // The review: no question on screen; back to question 2 reads it.
    assert_eq!(
        r.question_shown("fg", Shown::Review),
        Some(ShownMove::Review)
    );
    assert_eq!(r.read_set_aside("fg"), [(10, true), (11, true), (12, true)]);
    assert_eq!(r.shown_entry("fg"), None);
    assert!(matches!(
        r.question_shown("fg", Shown::Text("Q2?")),
        Some(ShownMove::Entry { index: 1, .. })
    ));
}

#[test]
fn a_wrapped_question_on_screen_matches_its_text() {
    let mut r = stepping();
    let mut first = question(
        "When the installer finds the search service running, should it restart it?",
        &["Yes"],
    );
    first.set = Some((0, 2));
    let mut second = question("Which platforms should the build cover?", &["Windows"]);
    second.set = Some((1, 2));
    r.ask("fg", &first);
    r.ask("fg", &second);
    r.bind_question("fg", 3, false);
    // The screen joins the wrapped lines with single spaces; a cut-off
    // screen still matches by its start.
    assert!(matches!(
        r.question_shown("fg", Shown::Text("Which platforms should the build cover?")),
        Some(ShownMove::Land(_))
    ));
    assert!(matches!(
        r.question_shown("fg", Shown::Text("When the installer finds the search service running,")),
        Some(ShownMove::Land(n)) if n.index == 0
    ));
}

#[test]
fn the_review_screen_is_announced_once_per_set() {
    let mut r = stepping();
    ask_set(&mut r, "fg", 2);
    r.bind_question("fg", 4, false);
    assert_eq!(
        r.question_shown("fg", Shown::Review),
        Some(ShownMove::Review)
    );
    assert_eq!(r.question_shown("fg", Shown::Review), None);
    assert_eq!(r.question_shown("nobody", Shown::Review), None);
}

#[test]
fn a_long_token_wrapped_mid_word_on_screen_matches_its_question() {
    // The terminal cuts a word wider than a line in two, and the screen's
    // lines are joined with a space (#323).
    let mut r = stepping();
    let mut first = question("Which one?", &["Yes"]);
    first.set = Some((0, 2));
    let mut second = question(
        "Should I delete C:\\Users\\Admin\\AppData\\Local\\Temp\\claude\\C--Users-Admin-Documents-Claude\\cache?",
        &["Yes"],
    );
    second.set = Some((1, 2));
    r.ask("fg", &first);
    r.ask("fg", &second);
    r.bind_question("fg", 3, false);
    assert!(matches!(
        r.question_shown(
            "fg",
            Shown::Text("Should I delete C:\\Users\\Admin\\AppData\\Local\\Temp\\claude\\C--Users-Admin-Docu ments-Claude\\cache?")
        ),
        Some(ShownMove::Land(n)) if n.index == 1
    ));
    // Cut off on screen: the start still matches, from 20 characters on.
    assert!(matches!(
        r.question_shown("fg", Shown::Text("Which one?")),
        Some(ShownMove::Land(n)) if n.index == 0
    ));
    assert_eq!(
        r.question_shown("fg", Shown::Text("Should I del")),
        None,
        "too short"
    );
    assert!(matches!(
        r.question_shown("fg", Shown::Text("Should I delete C:\\Users\\Admin\\App Data")),
        Some(ShownMove::Land(n)) if n.index == 1
    ));
}

// -- a question's lead-in that comes after it (#360) -----------------------

fn pending_question(text: &str, id: &str) -> Ask {
    let mut a = question(text, &["Yes", "No"]);
    a.lead_in_pending = true;
    a.lead_in_id = Some(id.to_string());
    a
}

fn lead_in_wait_of(actions: &[Action]) -> (Duration, Timer) {
    timers(actions)
        .into_iter()
        .find(|(_, t)| matches!(t, Timer::LeadIn { .. }))
        .expect("a lead-in timer")
}

fn late(r: &mut Rules, delta: &str, id: &str) -> Vec<String> {
    spoken(&r.late_lead_in("fg", None, delta, id, None).unwrap())
}

#[test]
fn a_question_whose_lead_in_comes_later_waits_for_it_and_reads_it_first() {
    // The Wallet session (2026-10-26): Claude Code writes the question's
    // thinking to the transcript only after PreToolUse, so the hook's
    // follow-up sends it a second after the question.
    let mut r = rules();
    let a = r.ask("fg", &pending_question("Upload these 10 files?", "q1"));
    assert_eq!(earcons(&a), [Earcon::Choice], "the chime is instant");
    assert!(spoken(&a).is_empty(), "the question waits for its lead-in");
    let (after, _) = lead_in_wait_of(&a);
    assert_eq!(after, Duration::from_secs(2));
    assert_eq!(
        late(&mut r, "It's ten files, not eleven.", "q1"),
        [
            "It's ten files, not eleven.",
            "!Upload these 10 files? Option 1: Yes. Option 2: No."
        ]
    );
}

#[test]
fn an_empty_late_lead_in_releases_the_question_at_once() {
    let mut r = rules();
    assert!(spoken(&r.ask("fg", &pending_question("Go?", "q1"))).is_empty());
    assert_eq!(
        late(&mut r, "  ", "q1"),
        ["!Go? Option 1: Yes. Option 2: No."]
    );
}

#[test]
fn a_late_lead_in_that_never_comes_lets_the_question_speak_after_the_wait() {
    let mut r = rules();
    let a = r.ask("fg", &pending_question("Go?", "q1"));
    let (_, timer) = lead_in_wait_of(&a);
    let fired = r.fire(&timer, Some("fg"));
    assert_eq!(spoken(&fired), ["!Go? Option 1: Yes. Option 2: No."]);
    // Too late: the question was read, its context after it would confuse.
    assert!(late(&mut r, "Context.", "q1").is_empty());
    // A stale timer does nothing.
    assert!(spoken(&r.fire(&timer, Some("fg"))).is_empty());
}

#[test]
fn the_questions_of_a_set_wait_with_the_first() {
    let mut r = rules();
    let mut first = pending_question("Color?", "q1");
    first.set = Some((0, 2));
    let mut second = question("Size?", &["S", "L"]);
    second.set = Some((1, 2));
    assert!(spoken(&r.ask("fg", &first)).is_empty());
    assert!(spoken(&r.ask("fg", &second)).is_empty());
    let said = late(&mut r, "Two things.", "q1");
    assert_eq!(said[0], "Two things.");
    assert_eq!(said.len(), 3, "{said:?}");
}

#[test]
fn a_late_lead_in_after_its_question_was_answered_is_dropped() {
    let mut r = rules();
    r.ask("fg", &pending_question("Go?", "q1"));
    r.answered("fg");
    assert!(late(&mut r, "Context.", "q1").is_empty());
    // Also after the wait ran out and the answer came.
    let a = r.ask("fg", &pending_question("Again?", "q2"));
    r.fire(&lead_in_wait_of(&a).1, Some("fg"));
    r.answered("fg");
    r.tool("fg", "Bash", "ls");
    assert!(late(&mut r, "Context two.", "q2").is_empty());
}

#[test]
fn a_late_lead_in_of_another_question_does_not_release_the_waiting_one() {
    let mut r = rules();
    let a = r.ask("fg", &pending_question("First?", "q1"));
    r.fire(&lead_in_wait_of(&a).1, Some("fg"));
    r.answered("fg");
    assert!(spoken(&r.ask("fg", &pending_question("Second?", "q2"))).is_empty());
    // The first one's follow-up gives up: an empty lead-in for q1.
    assert!(late(&mut r, "", "q1").is_empty(), "the second still waits");
    assert_eq!(
        late(&mut r, "Second context.", "q2"),
        ["Second context.", "!Second? Option 1: Yes. Option 2: No."]
    );
}

#[test]
fn after_a_question_read_without_its_lead_in_the_next_question_s_lead_in_is_read() {
    let mut r = rules();
    let a = r.ask("fg", &pending_question("First?", "q1"));
    r.fire(&lead_in_wait_of(&a).1, Some("fg"));
    r.answered("fg");
    // The next question's lead-in comes with it, before its ask.
    let b = r.lead_in("fg", None, "Second context.", None).unwrap();
    let c = r.ask("fg", &question("Second?", &["A"]));
    let mut said = spoken(&b);
    said.extend(spoken(&c));
    assert_eq!(said, ["Second context.", "!Second? Option 1: A."]);
}

#[test]
fn text_that_came_while_the_question_waited_is_not_read_twice() {
    let mut r = mode_rules(ReadMode::Immediate);
    r.ask("fg", &pending_question("Go?", "q1"));
    assert_eq!(
        spoken(&prose(&mut r, "fg", "Ten files.", 0, true)),
        ["Ten files."]
    );
    assert_eq!(
        late(&mut r, "Ten files.", "q1"),
        ["!Go? Option 1: Yes. Option 2: No."]
    );
}

#[test]
fn with_summaries_on_the_settle_waits_for_the_late_lead_in() {
    let mut r = summary_rules();
    let a = r.ask("fg", &pending_question("Deploy now?", "q1"));
    assert!(spoken(&a).is_empty());
    // The settle window ends before the lead-in: nothing goes yet.
    let fired = r.fire(&settle_of(&a), Some("fg"));
    assert!(spoken(&fired).is_empty() && jobs(&fired).is_empty());
    // The lead-in comes: the settle runs again and summarizes it first.
    let b = r
        .late_lead_in(
            "fg",
            None,
            "I checked the repo and it is clean.",
            "q1",
            None,
        )
        .unwrap();
    let fired = r.fire(&settle_of(&b), Some("fg"));
    let job = jobs(&fired).remove(0);
    assert!(job.leadin);
    assert_eq!(
        spoken(&r.digest_done(&job, Some("The repo is clean.".into()))),
        [
            "The repo is clean.",
            "!Deploy now? Option 1: Yes. Option 2: No."
        ]
    );
}

#[test]
fn a_question_s_lead_in_is_read_even_in_a_flushed_reply() {
    // The Spectra session (2026-10-26 15:39): the user skipped a question
    // set (hold Down), answered, and Claude asked again with context first.
    // The context belongs to the new question: it is read, the rest of the
    // flushed reply is not.
    let mut r = rules();
    prose(&mut r, "fg", "Old text. ", 0, true);
    r.flush("fg");
    r.answered("fg");
    assert!(spoken(&prose(&mut r, "fg", "Skipped text. ", 0, true)).is_empty());
    // A late lead-in (#360).
    r.ask("fg", &pending_question("Debrid?", "q1"));
    assert_eq!(
        late(&mut r, "Debrid services hand back links.", "q1"),
        [
            "Debrid services hand back links.",
            "!Debrid? Option 1: Yes. Option 2: No."
        ]
    );
    r.answered("fg");
    // One sent with its question.
    let b = r.lead_in("fg", None, "More context.", None).unwrap();
    let c = r.ask("fg", &question("Next?", &["A"]));
    let mut said = spoken(&b);
    said.extend(spoken(&c));
    assert_eq!(said, ["More context.", "!Next? Option 1: A."]);
    // Prose after it is still skipped.
    assert!(spoken(&prose(&mut r, "fg", "Still skipped. ", 0, true)).is_empty());
}

// -- a question's lead-in is read once, whatever the order ----------------

const LEAD: &str = "Two ways to go here, pick the one you like.";

fn all_spoken(batches: &[Vec<Action>]) -> Vec<String> {
    batches.iter().flat_map(|a| spoken(a)).collect()
}

fn with_id(mut a: Ask, id: &str) -> Ask {
    a.tool_use_id = Some(id.to_string());
    a
}

#[test]
fn text_streamed_before_its_lead_in_is_read_once() {
    // The macOS report (2026-11-23): MessageDisplay brought the text before
    // the question first, then PreToolUse sent it again as the lead-in.
    for (mode, minqueue) in [
        (ReadMode::Queue, 1),
        (ReadMode::Queue, 5),
        (ReadMode::Immediate, 1),
        (ReadMode::Done, 1),
    ] {
        let mut r = rules();
        r.settings.read_mode = mode;
        r.settings.minqueue = minqueue;
        let a = prose(&mut r, "fg", LEAD, 0, true);
        let b = r.lead_in("fg", None, LEAD, None).unwrap();
        let c = r.ask("fg", &question("Which one?", &["A", "B"]));
        assert_eq!(
            all_spoken(&[a, b, c]),
            [LEAD, "!Which one? Option 1: A. Option 2: B."],
            "{mode:?} minqueue {minqueue}"
        );
        assert!(notes_of(&r, "fg")
            .contains(&"prose: dropped: the question's lead-in was read already".to_string()));
    }
}

#[test]
fn read_mode_final_text_streamed_before_its_lead_in_is_read_once() {
    // The held text was never spoken: the lead-in is read in its place.
    let mut r = mode_rules(ReadMode::Final);
    let a = prose(&mut r, "fg", LEAD, 0, true);
    let b = r.lead_in("fg", None, LEAD, None).unwrap();
    let c = r.ask("fg", &question("Which one?", &["A", "B"]));
    assert_eq!(
        all_spoken(&[a, b, c]),
        [LEAD, "!Which one? Option 1: A. Option 2: B."]
    );
}

#[test]
fn read_mode_final_text_held_past_a_permission_is_read_with_its_lead_in() {
    // A permission prompt is read on its own and keeps the held text: that
    // text was not spoken, so the lead-in repeating it is read.
    let mut r = mode_rules(ReadMode::Final);
    let a = prose(&mut r, "fg", LEAD, 0, true);
    let b = r.ask("fg", &Ask::new(AskKind::Permission, "Run ls"));
    let c = r.lead_in("fg", None, LEAD, None).unwrap();
    let d = r.ask("fg", &question("Which one?", &["A", "B"]));
    assert_eq!(
        all_spoken(&[a, b, c, d]),
        ["!Run ls", LEAD, "!Which one? Option 1: A. Option 2: B."]
    );
}

#[test]
fn text_streamed_before_a_late_lead_in_is_not_read_again() {
    let mut r = rules();
    let a = prose(&mut r, "fg", LEAD, 0, true);
    assert_eq!(spoken(&a), [LEAD]);
    assert!(spoken(&r.ask("fg", &pending_question("Go?", "q1"))).is_empty());
    // The question goes at once, its lead-in not read again.
    assert_eq!(
        late(&mut r, LEAD, "q1"),
        ["!Go? Option 1: Yes. Option 2: No."]
    );
}

#[test]
fn a_lead_in_repeated_as_several_deltas_is_not_read_again() {
    for last_final in [true, false] {
        let mut r = rules();
        let a = r.lead_in("fg", None, LEAD, None).unwrap();
        let b = r.ask("fg", &question("Which one?", &["A", "B"]));
        assert_eq!(
            all_spoken(&[a, b]),
            [LEAD, "!Which one? Option 1: A. Option 2: B."]
        );
        // MessageDisplay brings it as deltas (the captured macOS fixture
        // ends a block with final false).
        let c = prose(&mut r, "fg", "Two ways to go ", 0, false);
        let d = prose(&mut r, "fg", "here, pick the one ", 1, false);
        let e = prose(&mut r, "fg", "you like.", 2, last_final);
        assert!(all_spoken(&[c, d, e]).is_empty(), "final {last_final}");
        // Other text later in the turn is read.
        assert_eq!(
            spoken(&prose(&mut r, "fg", "Something new. ", 0, true)),
            ["Something new."],
            "final {last_final}"
        );
    }
}

#[test]
fn a_lead_in_repeated_out_of_order_is_not_read_again() {
    // #286: each delta is its own hook process.
    let mut r = rules();
    r.lead_in("fg", None, LEAD, None).unwrap();
    r.ask("fg", &question("Which one?", &["A", "B"]));
    let a = prose(&mut r, "fg", "Two ways to go ", 0, false);
    let b = prose(&mut r, "fg", "you like.", 2, true);
    let c = prose(&mut r, "fg", "here, pick the one ", 1, false);
    assert!(all_spoken(&[a, b, c]).is_empty());
}

#[test]
fn a_block_that_only_starts_like_the_lead_in_is_read_whole() {
    let mut r = rules();
    r.lead_in(
        "fg",
        None,
        "Let me check the configuration file for errors.",
        None,
    )
    .unwrap();
    r.ask("fg", &question("Go?", &["A"]));
    let a = prose(
        &mut r,
        "fg",
        "Let me check the configuration file ",
        0,
        false,
    );
    let b = prose(&mut r, "fg", "again later.", 1, true);
    assert_eq!(
        all_spoken(&[a, b]),
        ["Let me check the configuration file again later."]
    );
}

#[test]
fn a_block_held_as_a_possible_repeat_is_read_at_the_next_decision() {
    // Nothing is stranded: the block never ended, the decision judges it.
    let mut r = rules();
    r.lead_in("fg", None, "Done here. Two ways to go now.", None)
        .unwrap();
    r.ask("fg", &question("Which one?", &["A", "B"]));
    r.answered("fg");
    assert!(spoken(&prose(&mut r, "fg", "Done here. ", 0, false)).is_empty());
    let a = r.ask("fg", &question("Next?", &["A"]));
    assert_eq!(spoken(&a), ["Done here.", "!Next? Option 1: A."]);
}

#[test]
fn a_lead_in_of_two_streamed_blocks_is_not_read_again() {
    let mut r = rules();
    let a = prose(&mut r, "fg", "First block, with enough words.", 0, true);
    let b = prose(&mut r, "fg", "Second block, also long enough.", 0, true);
    let c = r
        .lead_in(
            "fg",
            None,
            "First block, with enough words.\n\nSecond block, also long enough.",
            None,
        )
        .unwrap();
    assert_eq!(
        all_spoken(&[a, b, c]),
        [
            "First block, with enough words.",
            "Second block, also long enough."
        ]
    );
}

#[test]
fn only_the_unread_block_of_a_lead_in_is_read() {
    let mut r = rules();
    let a = prose(&mut r, "fg", "First block, with enough words.", 0, true);
    let b = r
        .lead_in(
            "fg",
            None,
            "First block, with enough words.\n\nSecond block, also long enough.",
            None,
        )
        .unwrap();
    assert_eq!(
        all_spoken(&[a, b]),
        [
            "First block, with enough words.",
            "Second block, also long enough."
        ]
    );
}

#[test]
fn a_short_lead_in_inside_longer_text_is_still_read() {
    let mut r = rules();
    let a = prose(&mut r, "fg", "OK, a longer other sentence here.", 0, true);
    let b = r.lead_in("fg", None, "OK.", None).unwrap();
    assert_eq!(
        all_spoken(&[a, b]),
        ["okay, a longer other sentence here.", "okay."]
    );
}

#[test]
fn the_same_lead_in_in_the_next_turn_is_read_again() {
    let mut r = rules();
    let a = prose(&mut r, "fg", LEAD, 0, true);
    r.turn_start("fg", None, None).unwrap();
    let b = r.lead_in("fg", None, LEAD, None).unwrap();
    assert_eq!(all_spoken(&[a, b]), [LEAD, LEAD]);
}

#[test]
fn a_flushed_text_s_lead_in_is_still_read() {
    // Skipped text never counts as read (#228): the lead-in belongs to its
    // question.
    let mut r = rules();
    prose(&mut r, "fg", "Old text. ", 0, true);
    r.flush("fg");
    assert!(spoken(&prose(&mut r, "fg", LEAD, 0, true)).is_empty());
    assert_eq!(spoken(&r.lead_in("fg", None, LEAD, None).unwrap()), [LEAD]);
}

/// The real `MessageDisplay` shape (`tests/fixtures/MessageDisplay.json`):
/// the block's last sentence has no whitespace after it, so the assembler
/// holds it until the block ends.
const OPEN: &str = "Here is the first sentence. And a second.";

/// The prose spoken (decisions left out), joined with a space.
fn prose_said(batches: &[Vec<Action>]) -> String {
    all_spoken(batches)
        .into_iter()
        .filter(|s| !s.starts_with('!'))
        .collect::<Vec<_>>()
        .join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn an_open_block_is_read_whole_before_the_question_when_its_lead_in_is_dropped() {
    // Review of #393: the dropped lead-in still ends the open block, so its
    // held last sentence is read once, before the question.
    for (mode, minqueue) in [
        (ReadMode::Queue, 1),
        (ReadMode::Queue, 5),
        (ReadMode::Immediate, 1),
        (ReadMode::Done, 1),
        (ReadMode::Final, 1),
    ] {
        for split in [false, true] {
            let mut r = rules();
            r.settings.read_mode = mode;
            r.settings.minqueue = minqueue;
            let mut said = if split {
                vec![
                    prose(&mut r, "fg", "Here is the first ", 0, false),
                    prose(&mut r, "fg", "sentence. And a second.", 1, false),
                ]
            } else {
                vec![prose(&mut r, "fg", OPEN, 0, false)]
            };
            said.push(r.lead_in("fg", None, OPEN, None).unwrap());
            said.push(r.ask("fg", &question("Which one?", &["A", "B"])));
            let all = all_spoken(&said);
            assert_eq!(
                all.last().map(String::as_str),
                Some("!Which one? Option 1: A. Option 2: B."),
                "{mode:?} minqueue {minqueue} split {split}: {all:?}"
            );
            assert_eq!(
                prose_said(&said),
                OPEN,
                "{mode:?} minqueue {minqueue} split {split}: {all:?}"
            );
            // Nothing of it comes later.
            assert!(
                spoken(&r.turn_end("fg", None, None).unwrap()).is_empty(),
                "{mode:?} minqueue {minqueue} split {split}"
            );
        }
    }
}

#[test]
fn a_lead_in_after_the_first_deltas_of_its_block_reads_only_the_rest() {
    // #286: the last delta of the block can come after PreToolUse.
    for mode in [ReadMode::Queue, ReadMode::Immediate, ReadMode::Done] {
        let mut r = rules();
        r.settings.read_mode = mode;
        let a = prose(&mut r, "fg", "Here is the first sentence. ", 0, false);
        let b = r.lead_in("fg", None, OPEN, None).unwrap();
        let c = r.ask("fg", &question("Which one?", &["A", "B"]));
        let d = prose(&mut r, "fg", "And a second.", 1, true);
        let e = r.turn_end("fg", None, None).unwrap();
        let all = all_spoken(&[a.clone(), b.clone(), c.clone()]);
        assert_eq!(
            all.last().map(String::as_str),
            Some("!Which one? Option 1: A. Option 2: B."),
            "{mode:?}: {all:?}"
        );
        assert_eq!(prose_said(&[a, b, c, d, e]), OPEN, "{mode:?}");
        assert!(notes_of(&r, "fg").contains(
            &"prose: read in part: the rest of the question's lead-in was read already".to_string()
        ));
    }
}

#[test]
fn a_lead_in_after_a_block_cut_mid_sentence_is_read_once() {
    let mut r = rules();
    let a = prose(&mut r, "fg", "Here is the first sentence. And a", 0, false);
    let b = r.lead_in("fg", None, OPEN, None).unwrap();
    let c = r.ask("fg", &question("Which one?", &["A", "B"]));
    let d = prose(&mut r, "fg", " second.", 1, true);
    let e = r.turn_end("fg", None, None).unwrap();
    assert_eq!(prose_said(&[a, b, c, d, e]), OPEN);
}

#[test]
fn read_mode_final_a_lead_in_after_the_first_deltas_is_read_once() {
    // The held text is dropped for the lead-in, the open block's tail too,
    // also when no sentence of the block was finished yet.
    for (first, rest) in [
        ("Here is the first sentence. And a", " second."),
        ("Here is the first ", "sentence. And a second."),
        (OPEN, ""),
    ] {
        let mut r = mode_rules(ReadMode::Final);
        let a = prose(&mut r, "fg", first, 0, false);
        let b = r.lead_in("fg", None, OPEN, None).unwrap();
        let c = r.ask("fg", &question("Which one?", &["A", "B"]));
        let all = all_spoken(&[a.clone(), b.clone(), c.clone()]);
        assert_eq!(
            all.last().map(String::as_str),
            Some("!Which one? Option 1: A. Option 2: B."),
            "{first:?}: {all:?}"
        );
        let d = prose(&mut r, "fg", rest, 1, true);
        let e = r.turn_end("fg", None, None).unwrap();
        assert_eq!(prose_said(&[a, b, c, d, e]), OPEN, "{first:?}");
    }
}

#[test]
fn a_lead_in_after_a_short_ended_block_it_starts_with_is_read_whole() {
    // Only a block still open counts as the start of a lead-in when it is
    // short: an ended "Let me check." is no part of a longer lead-in.
    let mut r = rules();
    let a = prose(&mut r, "fg", "Let me check.", 0, true);
    let b = r
        .lead_in("fg", None, "Let me check the options first.", None)
        .unwrap();
    assert_eq!(
        all_spoken(&[a, b]),
        ["Let me check.", "Let me check the options first."]
    );
}

#[test]
fn a_woken_turn_s_lead_in_is_read_once() {
    // #243: a turn that wakes without a turn_start starts at its tool or
    // question (the driver calls take_new_turn there), after its text and
    // lead-in came: they are not read again.
    for streamed_first in [true, false] {
        let mut r = rules();
        prose(&mut r, "fg", "The last reply. ", 0, true);
        r.turn_end("fg", None, None).unwrap();
        let mut said = Vec::new();
        if streamed_first {
            said.push(prose(&mut r, "fg", LEAD, 0, true));
        }
        said.push(r.lead_in("fg", None, LEAD, None).unwrap());
        assert!(r.take_new_turn("fg"));
        said.push(r.ask("fg", &question("Which one?", &["A", "B"])));
        if !streamed_first {
            // MessageDisplay after the question.
            said.push(prose(&mut r, "fg", LEAD, 0, true));
        }
        assert_eq!(
            all_spoken(&said),
            [LEAD, "!Which one? Option 1: A. Option 2: B."],
            "streamed first {streamed_first}"
        );
    }
}

#[test]
fn the_same_question_twice_is_read_once() {
    // A batch the hook sent twice (a slow reply, audit 2026-11-23).
    let mut r = rules();
    let q = with_id(question("Which one?", &["A", "B"]), "toolu_1");
    let a = r.ask("fg", &q);
    assert!(r.repeated_ask("fg", &q));
    let b = r.ask("fg", &q);
    assert_eq!(earcons(&a), [Earcon::Choice]);
    assert!(b.is_empty(), "no earcon, no text: {b:?}");
    assert_eq!(spoken(&a), ["!Which one? Option 1: A. Option 2: B."]);
    assert!(notes_of(&r, "fg").contains(&"question: dropped: the same question again".to_string()));
    // A new turn's question with that id again is read.
    r.turn_start("fg", None, None).unwrap();
    assert!(!r.repeated_ask("fg", &q));
    assert_eq!(spoken(&r.ask("fg", &q)).len(), 1);
}

#[test]
fn the_questions_of_a_set_with_one_tool_use_all_count() {
    let mut r = rules();
    let mut said = Vec::new();
    for i in 0..2 {
        let mut q = with_id(question(&format!("Question {i}?"), &["A"]), "toolu_1");
        q.set = Some((i, 2));
        said.extend(spoken(&r.ask("fg", &q)));
    }
    assert_eq!(said.len(), 2, "{said:?}");
    // The set again adds nothing.
    let mut q = with_id(question("Question 0?", &["A"]), "toolu_1");
    q.set = Some((0, 2));
    assert!(r.ask("fg", &q).is_empty());
}

#[test]
fn a_question_without_a_tool_use_id_is_never_a_repeat() {
    let mut r = rules();
    let q = question("Go?", &["A"]);
    assert_eq!(spoken(&r.ask("fg", &q)).len(), 1);
    r.answered("fg");
    assert_eq!(spoken(&r.ask("fg", &q)).len(), 1);
}

// -- read_mode final: later questions and summaries (F10, F84) ---------------

fn final_rules(summaries: bool) -> Rules {
    let mut r = if summaries { summary_rules() } else { rules() };
    r.settings.read_mode = ReadMode::Final;
    r
}

#[test]
fn read_mode_final_drops_the_text_before_a_second_question_without_a_lead_in() {
    let mut r = final_rules(false);
    r.lead_in("fg", None, "Two ways to go.", None).unwrap();
    r.ask("fg", &question("Which one?", &["A"]));
    r.answered("fg");
    prose(&mut r, "fg", "Checking the code. ", 0, true);
    r.tool("fg", "Read", "lib.rs");
    let a = r.ask("fg", &question("And now?", &["B"]));
    assert_eq!(spoken(&a), ["!And now? Option 1: B."]);
}

/// Ask, settle, and return the summary jobs and what was spoken.
fn ask_and_settle(r: &mut Rules, ask: &Ask) -> (Vec<Job>, Vec<String>) {
    let a = r.ask("fg", ask);
    let mut out = a.clone();
    out.extend(r.fire(&settle_of(&a), Some("fg")));
    (jobs(&out), spoken(&out))
}

#[test]
fn read_mode_final_with_summaries_a_question_or_plan_alone_recaps_no_chatter() {
    for ask in [question("Which?", &[]), Ask::new(AskKind::Plan, "Do it.")] {
        let mut r = final_rules(true);
        prose(&mut r, "fg", "Checking the code. ", 0, true);
        let (jobs, said) = ask_and_settle(&mut r, &ask);
        assert!(jobs.is_empty(), "{jobs:?}");
        assert_eq!(said.len(), 1, "{said:?}");
        // The turn end has nothing left of it to read.
        let a = end_and_settle(&mut r, "fg", Some("fg"));
        assert!(spoken(&a).is_empty(), "{a:?}");
    }
}

#[test]
fn read_mode_final_with_summaries_a_question_recaps_only_its_lead_in() {
    let mut r = final_rules(true);
    prose(&mut r, "fg", "Checking the code. ", 0, true);
    r.lead_in("fg", None, "Two ways to go.", None).unwrap();
    // Every question of the set is its own ask: the later ones keep the
    // lead-in the first one waits for.
    let set = question_set(2);
    let mut out = r.ask("fg", &set[0]);
    out.extend(r.ask("fg", &set[1]));
    let settle = timers(&out).pop().unwrap().1;
    let jobs = jobs(&r.fire(&settle, Some("fg")));
    assert_eq!(jobs.len(), 1);
    assert_eq!(jobs[0].text, "Two ways to go.");
}

#[test]
fn read_mode_final_with_summaries_a_permission_leaves_the_text_for_the_turn_end() {
    let mut r = final_rules(true);
    prose(&mut r, "fg", "Let me run it. ", 0, true);
    let (sent, said) = ask_and_settle(&mut r, &Ask::new(AskKind::Permission, "Run ls"));
    assert!(sent.is_empty(), "{sent:?}");
    assert_eq!(said, ["!Run ls"]);
    // Without a final reply (an older Claude Code) it is still read.
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    assert_eq!(spoken(&a), ["Let me run it."]);
}

#[test]
fn read_mode_final_with_summaries_a_woken_decision_keeps_the_finished_reply() {
    // The reply of the turn that ended waits for its settle window when a
    // woken turn asks: only the text after it is dropped.
    for ask in [
        question("Which?", &[]),
        Ask::new(AskKind::Permission, "Run ls"),
    ] {
        let mut r = final_rules(true);
        r.reply("fg", None, "All done.", None, None).unwrap();
        r.turn_end("fg", None, None).unwrap();
        prose(&mut r, "fg", "Looking again. ", 0, true);
        r.take_new_turn("fg");
        let (sent, said) = ask_and_settle(&mut r, &ask);
        let mut heard: Vec<String> = sent.iter().map(|j| j.text.clone()).collect();
        heard.extend(said);
        let heard = heard.join(" ");
        assert!(heard.contains("All done."), "{heard}");
        assert!(!heard.contains("Looking again."), "{heard}");
    }
}

// -- woken replies of prose only (F15, F16, #343) ------------------------------

#[test]
fn read_mode_final_reads_a_woken_reply_of_prose_only_once() {
    let mut r = final_rules(false);
    r.reply("fg", None, "The build is started.", None, None)
        .unwrap();
    r.turn_end("fg", None, None).unwrap();
    let mut said = Vec::new();
    // "The " alone also occurs in the last reply.
    for (i, d) in ["The ", "tests ", "passed. All ", "of them. And the rest"]
        .iter()
        .enumerate()
    {
        said.extend(spoken(&prose(&mut r, "fg", d, i as u32, false)));
    }
    // The Stop hook can come before the last delta.
    r.reply(
        "fg",
        None,
        "The tests passed. All of them. And the rest too.",
        None,
        None,
    )
    .unwrap();
    said.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
    said.extend(spoken(&prose(&mut r, "fg", " too.", 4, true)));
    assert_eq!(
        said.join(" "),
        "The tests passed. All of them. And the rest too."
    );
}

#[test]
fn read_mode_final_with_summaries_reads_a_woken_reply_of_prose_only_once() {
    let mut r = final_rules(true);
    r.reply("fg", None, "Started.", None, None).unwrap();
    r.turn_end("fg", None, None).unwrap();
    // It comes in the settle window, which passes before the Stop hook.
    let a = prose(&mut r, "fg", "The tests passed. ", 0, true);
    let settle = settle_of(&a);
    let mut said = spoken(&r.fire(&settle, Some("fg")));
    r.reply("fg", None, "The tests passed.", None, None)
        .unwrap();
    said.extend(spoken(&end_and_settle(&mut r, "fg", Some("fg"))));
    assert_eq!(said, ["Started.", "The tests passed."]);
}

fn end_with(r: &mut Rules, reply: &str) -> Vec<Action> {
    r.reply("a", None, reply, None, None).unwrap();
    r.turn_end("a", None, None).unwrap()
}

#[test]
fn a_reply_of_prose_only_woken_after_a_flush_is_read_at_its_turn_end() {
    // #343: no tool or question says that a new turn began.
    for mode in [
        ReadMode::Immediate,
        ReadMode::Queue,
        ReadMode::Done,
        ReadMode::Final,
    ] {
        for ended in [false, true] {
            let mut r = mode_rules(mode);
            prose(&mut r, "a", "Old reply. ", 0, true);
            if ended {
                end_with(&mut r, "Old reply.");
            }
            r.flush("a");
            if !ended {
                end_with(&mut r, "Old reply.");
            }
            // The same turn end again is still the flushed reply.
            assert!(spoken(&end_with(&mut r, "Old reply.")).is_empty());
            assert!(spoken(&prose(&mut r, "a", "The task ", 0, false)).is_empty());
            let a = end_with(&mut r, "The task is done. All good.");
            assert_eq!(joined(&a), "The task is done. All good.", "{mode:?}");
            assert!(
                a.iter().any(|x| format!("{x:?}").starts_with("EndBatch")),
                "a new latest message: {a:?}"
            );
            // Its late blocks are not read again.
            assert!(spoken(&prose(&mut r, "a", "is done. All good.", 1, true)).is_empty());
        }
    }
}

#[test]
fn a_woken_reply_flushed_while_it_is_read_stays_skipped() {
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "a", "Old reply. ", 0, true);
    end_with(&mut r, "Old reply.");
    assert_eq!(
        spoken(&prose(&mut r, "a", "The task is done. ", 0, false)),
        ["The task is done."]
    );
    r.flush("a");
    assert!(spoken(&end_with(&mut r, "The task is done. All good.")).is_empty());
    // The next one is read.
    assert_eq!(joined(&end_with(&mut r, "Another one.")), "Another one.");
}

// -- summaries: failures, code and the spoken form (F34, F85, F86, F87, F133) --

/// Every spoken or stored text, with its markers.
fn raw_texts(actions: &[Action]) -> Vec<&str> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Speak { text, .. } | Action::Store { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn a_failed_lead_in_summary_reads_the_lead_in_as_it_is_before_the_question() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "Two ways to go. ", 0, true);
    let (jobs, _) = ask_and_settle(&mut r, &question("Which?", &[]));
    let a = r.digest_failed(&jobs[0]);
    assert_eq!(spoken(&a), ["Two ways to go.", "!Which?"]);
    assert_eq!(earcons(&a), [Earcon::SummaryFailed]);
}

#[test]
fn a_failed_or_empty_turn_summary_chimes_and_reads_the_text() {
    for empty in [false, true] {
        let mut r = summary_rules();
        prose(&mut r, "fg", &PAD.repeat(6), 0, true);
        let job = jobs(&end_and_settle(&mut r, "fg", Some("fg"))).remove(0);
        let a = if empty {
            r.digest_done(&job, Some(" ".into()))
        } else {
            r.digest_failed(&job)
        };
        assert_eq!(earcons(&a), [Earcon::SummaryFailed]);
        assert_eq!(spoken(&a).len(), 1);
    }
    // Nothing failed for a short turn, or when the model had nothing to say.
    let mut r = summary_rules();
    prose(&mut r, "bg", "Done. ", 0, true);
    let a = end_and_settle(&mut r, "bg", Some("fg"));
    assert_eq!(earcons(&a), [Earcon::TurnDone]);
}

#[test]
fn summary_mode_reads_no_code_announcement_at_skip_code() {
    let text = "Here it is.\n```python\nx = 2\n```\n";
    let mut r = summary_rules();
    r.settings.verbosity = Verbosity::SkipCode;
    // A short turn, focused or not, and one stored while muted.
    for (focus, mute) in [(Some("fg"), 0), (None, 0), (Some("fg"), 1)] {
        r.settings.mute_level = mute;
        prose(&mut r, "fg", text, 0, true);
        let a = end_and_settle(&mut r, "fg", focus);
        assert_eq!(raw_texts(&a), [format!("{SPOKEN}Here it is.")]);
    }
    r.settings.mute_level = 0;
    // The raw text of a failed summary; the model still gets the code.
    prose(&mut r, "fg", &format!("{}{text}", PAD.repeat(6)), 0, true);
    let job = jobs(&end_and_settle(&mut r, "fg", Some("fg"))).remove(0);
    assert!(job.text.contains("Python code block"), "{}", job.text);
    let a = r.digest_failed(&job);
    assert!(!spoken(&a)[0].contains("code block"), "{a:?}");
    // Summaries turned off meanwhile.
    prose(&mut r, "fg", text, 0, true);
    r.settings.summaries.enabled = false;
    assert_eq!(
        spoken(&r.turn_end("fg", None, None).unwrap()),
        ["Here it is."]
    );
    // At read_code it is announced.
    let mut r = summary_rules();
    r.settings.verbosity = Verbosity::ReadCode;
    prose(&mut r, "fg", text, 0, true);
    let a = end_and_settle(&mut r, "fg", Some("fg"));
    assert_eq!(spoken(&a), ["Here it is.", "Python code block, 1 line."]);
}

#[test]
fn everything_read_in_summary_mode_is_marked_as_spoken_form() {
    // #372: the text rules must not run a second time in the reader.
    for whole in [false, true] {
        let mut r = summary_rules();
        r.set_whole_messages(whole);
        let mut all = Vec::new();
        prose(&mut r, "fg", "Version 1.2.3 is out. ", 0, true);
        all.extend(end_and_settle(&mut r, "fg", Some("fg")));
        prose(&mut r, "fg", "Version 1.2.3 is out. ", 0, true);
        all.extend(end_and_settle(&mut r, "fg", None));
        for summary in [Some("Fixed `foo_bar`.".to_string()), None] {
            prose(&mut r, "fg", &PAD.repeat(6), 0, true);
            let job = jobs(&end_and_settle(&mut r, "fg", Some("fg"))).remove(0);
            all.extend(r.digest_done(&job, summary));
        }
        r.settings.mute_level = 1;
        prose(&mut r, "fg", "Version 1.2.3 is out. ", 0, true);
        all.extend(end_and_settle(&mut r, "fg", Some("fg")));
        let texts = raw_texts(&all);
        assert_eq!(texts.len(), 5);
        assert!(texts.iter().all(|t| t.starts_with(SPOKEN)), "{texts:?}");
    }
}

#[test]
fn a_decision_goes_when_the_last_summary_lands_whatever_order_they_finish_in() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "First lead-in. ", 0, true);
    let (one, _) = ask_and_settle(&mut r, &Ask::new(AskKind::Plan, "One."));
    prose(&mut r, "fg", "Second lead-in. ", 0, true);
    let (two, _) = ask_and_settle(&mut r, &Ask::new(AskKind::Plan, "Two."));
    r.digest_done(&two[0], Some("Second.".into()));
    // It settles while the older summary is still out.
    let (_, said) = ask_and_settle(&mut r, &Ask::new(AskKind::Plan, "Three."));
    assert!(said.is_empty(), "{said:?}");
    let a = r.digest_done(&one[0], Some("First.".into()));
    assert_eq!(spoken(&a), ["First.", "!Plan ready. Three."]);
}

// -- sparse indices, tool releases, flushed decisions (F31, F35, F132, F154) --

#[test]
fn a_sparse_stream_index_costs_no_more_than_the_deltas_held() {
    let mut r = rules();
    prose(&mut r, "a", "One. ", 0, false);
    r.take_notes();
    prose(&mut r, "a", "Far ahead. ", 4_000_000_000, false);
    let n = notes_of(&r, "a").concat();
    assert!(n.contains("3999999999") && n.len() < 1000, "{}", n.len());
    assert_eq!(
        spoken(&r.turn_end("a", None, None).unwrap()),
        ["Far ahead."]
    );
    assert!(notes_of(&r, "a").concat().len() < 1000);
    // A missing one that still comes, and the highest index there is.
    assert_eq!(spoken(&prose(&mut r, "a", "Late. ", 5, false)), ["Late."]);
    prose(&mut r, "a", "Last. ", u32::MAX, false);
    r.turn_end("a", None, None).unwrap();
}

#[test]
fn read_mode_queue_is_released_by_a_tool_run_at_every_verbosity() {
    for v in [Verbosity::SkipCode, Verbosity::ReadCode] {
        let mut r = mode_rules(ReadMode::Queue);
        r.settings.verbosity = v;
        prose(&mut r, "fg", "Looking now. ", 0, false);
        assert_eq!(spoken(&r.tool("fg", "Bash", "ls")), ["Looking now."]);
        assert_eq!(
            spoken(&prose(&mut r, "fg", "Found it. ", 1, false)),
            ["Found it."]
        );
        // Whole messages: what is held before the paragraph ends.
        let mut r = mode_rules(ReadMode::Immediate);
        r.settings.verbosity = v;
        r.set_whole_messages(true);
        prose(&mut r, "fg", "Looking now. ", 0, false);
        assert_eq!(spoken(&r.tool("fg", "Bash", "ls")), ["Looking now."]);
    }
}

#[test]
fn a_tool_run_releases_nothing_while_summaries_are_on() {
    let mut r = summary_rules();
    r.settings.verbosity = Verbosity::SkipCode;
    prose(&mut r, "fg", "Looking now. ", 0, false);
    assert!(spoken(&r.tool("fg", "Bash", "ls")).is_empty());
}

#[test]
fn a_flush_speaks_the_waiting_decisions_oldest_first() {
    let mut r = summary_rules();
    prose(&mut r, "fg", "Lead-in. ", 0, true);
    ask_and_settle(&mut r, &Ask::new(AskKind::Plan, "One."));
    r.ask("fg", &Ask::new(AskKind::Plan, "Two."));
    assert_eq!(
        spoken(&r.flush("fg")),
        ["!Plan ready. One.", "!Plan ready. Two."]
    );
}

#[test]
fn a_lead_in_in_a_flushed_reply_brings_no_piece_of_the_skipped_block() {
    for mode in [ReadMode::Immediate, ReadMode::Done] {
        let mut r = mode_rules(mode);
        prose(&mut r, "fg", "Heard. A long sen", 0, false);
        r.flush("fg");
        prose(&mut r, "fg", "tence that goes on", 1, false);
        let mut said = spoken(&r.lead_in("fg", None, "Two ways to go.", None).unwrap());
        said.extend(spoken(&r.ask("fg", &question("Which?", &[]))));
        assert_eq!(said, ["Two ways to go.", "!Which?"], "{mode:?}");
    }
}

// -- cancelled summaries (F115) ----------------------------------------------

#[test]
fn a_cancelled_summary_gives_its_place_to_the_ones_behind_it() {
    let mut r = summary_rules();
    prose(&mut r, "a", &PAD.repeat(6), 0, true);
    prose(&mut r, "b", &PAD.repeat(6), 0, true);
    prose(&mut r, "c", &PAD.repeat(6), 0, true);
    let ja = jobs(&end_and_settle(&mut r, "a", None)).remove(0);
    let jb = jobs(&end_and_settle(&mut r, "b", None)).remove(0);
    let jc = jobs(&end_and_settle(&mut r, "c", None)).remove(0);
    assert!(spoken(&r.digest_done(&jb, Some("B.".into()))).is_empty());
    assert!(r.land_dead().is_empty(), "nothing was cancelled");
    r.turn_start("a", None, None).unwrap();
    assert_eq!(spoken(&r.land_dead()), ["B."]);
    // The late answer changes nothing.
    assert!(spoken(&r.digest_done(&ja, Some("A.".into()))).is_empty());
    assert_eq!(spoken(&r.digest_done(&jc, Some("C.".into()))), ["C."]);
}

#[test]
fn read_mode_final_a_short_woken_reply_does_not_repeat_the_report_before_it() {
    let report = "Found it. ".repeat(40);
    let mut r = final_rules(false);
    r.reply("fg", None, "Tests are still running.", Some(&report), None)
        .unwrap();
    r.turn_end("fg", None, None).unwrap();
    let mut said = spoken(&prose(&mut r, "fg", "The tests passed.", 0, true));
    // The hook still finds the old report before it.
    r.reply("fg", None, "The tests passed.", Some(&report), None)
        .unwrap();
    said.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
    assert_eq!(said, ["The tests passed."]);
}

#[test]
fn read_mode_final_with_summaries_reads_the_part_of_a_woken_reply_after_the_settle() {
    for same_block in [true, false] {
        let mut r = final_rules(true);
        r.reply("fg", None, "Started.", None, None).unwrap();
        r.turn_end("fg", None, None).unwrap();
        let a = prose(&mut r, "fg", "First sentence. ", 0, !same_block);
        let mut said = spoken(&r.fire(&settle_of(&a), Some("fg")));
        prose(&mut r, "fg", "Second sentence. ", same_block as u32, true);
        r.reply("fg", None, "First sentence. Second sentence.", None, None)
            .unwrap();
        said.extend(spoken(&end_and_settle(&mut r, "fg", Some("fg"))));
        assert_eq!(said, ["Started.", "First sentence.", "Second sentence."]);
    }
}

#[test]
fn read_mode_final_reads_a_woken_reply_once_when_its_pieces_race() {
    // #286: "All" and "the" also occur in the last reply.
    for parts in [
        ["Now ", "all the ", "tests passed. Good. "],
        ["All ", "the ", "tests passed. Good. "],
    ] {
        for order in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let mut r = final_rules(false);
            r.reply("fg", None, "All the tests are started.", None, None)
                .unwrap();
            r.turn_end("fg", None, None).unwrap();
            let mut said = Vec::new();
            for i in order {
                let a = prose(&mut r, "fg", parts[i], i as u32, i == 2);
                said.extend(spoken(&a));
            }
            let reply = parts.concat();
            r.reply("fg", None, &reply, None, None).unwrap();
            said.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
            assert_eq!(said.join(" "), reply.trim(), "order {order:?}");
            assert_eq!(said.len(), 2, "{said:?}");
        }
    }
}

#[test]
fn read_mode_final_reads_the_text_after_code_in_a_woken_reply_cut_at_the_code() {
    let code = "Run this.\n```sh\nls\n```\n";
    for v in [Verbosity::SkipCode, Verbosity::ReadCode] {
        let mut r = final_rules(false);
        r.settings.verbosity = v;
        r.reply("fg", None, "Started.", None, None).unwrap();
        r.turn_end("fg", None, None).unwrap();
        let mut said = spoken(&prose(&mut r, "fg", code, 0, false));
        r.reply("fg", None, &format!("{code}\nNow check it."), None, None)
            .unwrap();
        said.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
        said.extend(spoken(&prose(&mut r, "fg", "\nNow check it.", 1, true)));
        assert_eq!(said[0], "Run this.");
        assert_eq!(said.last().unwrap(), "Now check it.", "{said:?}");
        let code_read = usize::from(v == Verbosity::ReadCode);
        assert_eq!(said.len(), 2 + code_read, "{said:?}");
    }
}

#[test]
fn read_mode_final_reads_a_woken_sentence_cut_by_the_turn_end_as_one() {
    for (cut, rest) in [
        ("Passed. And the re", "st too."),
        ("Passed. And the", " rest too."),
        ("Passed. And the ", "rest too."),
    ] {
        let mut r = final_rules(false);
        r.reply("fg", None, "Started.", None, None).unwrap();
        r.turn_end("fg", None, None).unwrap();
        let mut said = spoken(&prose(&mut r, "fg", cut, 0, false));
        r.reply("fg", None, "Passed. And the rest too.", None, None)
            .unwrap();
        said.extend(spoken(&r.turn_end("fg", None, None).unwrap()));
        said.extend(spoken(&prose(&mut r, "fg", rest, 1, true)));
        assert_eq!(said, ["Passed.", "And the rest too."], "{cut:?}");
    }
}

#[test]
fn a_second_woken_reply_found_inside_the_last_one_is_read_in_every_read_mode() {
    for mode in [ReadMode::Immediate, ReadMode::Done, ReadMode::Final] {
        let mut r = mode_rules(mode);
        prose(&mut r, "a", "Old reply. ", 0, true);
        end_with(&mut r, "Old reply.");
        r.flush("a");
        end_with(&mut r, "The task is done. All good.");
        let mut said = spoken(&prose(&mut r, "a", "All good.", 0, true));
        said.extend(spoken(&end_with(&mut r, "All good.")));
        assert_eq!(said, ["All good."], "{mode:?}");
        if mode != ReadMode::Final {
            assert!(spoken(&end_with(&mut r, "All good.")).is_empty());
        }
        // One that was read as it came is not read again.
        let mut said = spoken(&prose(&mut r, "a", "A third one.", 0, true));
        said.extend(spoken(&end_with(&mut r, "A third one.")));
        assert_eq!(said, ["A third one."], "{mode:?}");
    }
}

#[test]
fn late_text_of_the_old_reply_before_a_flush_hides_no_woken_reply() {
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "a", "The build is ", 0, true);
    end_with(&mut r, "The build is done.");
    prose(&mut r, "a", "done.", 0, true);
    r.flush("a");
    let new = "All tests are done and pass.";
    assert_eq!(joined(&end_with(&mut r, new)), new);
}

#[test]
fn a_short_flushed_woken_reply_hides_no_later_one() {
    let mut r = mode_rules(ReadMode::Immediate);
    prose(&mut r, "a", "Old reply. ", 0, true);
    end_with(&mut r, "Old reply.");
    prose(&mut r, "a", "OK.", 0, true);
    r.flush("a");
    assert!(spoken(&end_with(&mut r, "OK.")).is_empty());
    let new = "The book is ready.";
    assert_eq!(joined(&end_with(&mut r, new)), new);
}

#[test]
fn read_mode_final_a_flushed_reply_lets_no_piece_of_the_next_one_out() {
    let mut r = final_rules(false);
    end_with(&mut r, "Started. More later.");
    prose(&mut r, "a", "The tests run. ", 0, true);
    r.flush("a");
    // "Started." is in the last reply, the rest is not.
    let mut said = spoken(&prose(&mut r, "a", "Started. ", 0, false));
    said.extend(spoken(&prose(&mut r, "a", "And over. ", 1, true)));
    assert!(said.is_empty(), "{said:?}");
}

#[test]
fn a_question_shown_with_its_number_is_found_by_it() {
    let part = |index, size, text| Shown::Numbered { index, size, text };
    let mut r = stepping();
    ask_set(&mut r, "fg", 3);
    r.bind_question("fg", 7, false);
    let Some(ShownMove::Land(nav)) = r.question_shown("fg", part(2, 3, "")) else {
        panic!("landed");
    };
    assert_eq!((nav.index, nav.size), (2, 3));
    assert_eq!(r.question_shown("fg", part(2, 3, "Q1?")), None, "there");
    // Another size: the text decides.
    assert_eq!(r.question_shown("fg", part(0, 2, "")), None);
    let Some(ShownMove::Land(nav)) = r.question_shown("fg", part(0, 2, "Q2?")) else {
        panic!("landed");
    };
    assert_eq!(nav.index, 1);

    // A set read in order: another size does not start following the screen.
    let mut r = rules();
    ask_set(&mut r, "fg", 3);
    for e in 1..=3 {
        r.bind_question("fg", e, false);
    }
    assert_eq!(r.question_shown("fg", part(1, 2, "")), None);
    assert!(r.read_set_aside("fg").is_empty());
    assert_eq!(
        r.question_shown("fg", part(1, 3, "")),
        Some(ShownMove::Entry {
            entry: 2,
            index: 1,
            size: 3
        })
    );
}
