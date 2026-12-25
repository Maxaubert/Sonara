//! Media pausing rules, ported from the Python `tests/test_pausing.py`
//! (including L-pause-state) onto the fake platform.
mod common;

use common::{read_json, tmp};
use serde_json::json;
use sonara_system::fake::Fake;
use sonara_system::pausing::{resume_from_state_file, MediaPauser, PENDING_MAX_AGE, SETTLE};
use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

fn setup(tag: &str) -> (Fake, MediaPauser, PathBuf) {
    let fake = Fake::new();
    let state = tmp(tag).join("pause_state.json");
    let p = MediaPauser::new((fake.platform().media)(), state.clone());
    (fake, p, state)
}

#[test]
fn pause_pauses_only_playing_sessions() {
    let (fake, mut p, _) = setup("only");
    fake.add_media("spotify", true);
    fake.add_media("game", false);
    p.pause();
    assert!(p.is_paused());
    assert_eq!(fake.media("spotify").unwrap().pauses, 1);
    assert_eq!(fake.media("game").unwrap().pauses, 0);
}

#[test]
fn resume_plays_only_what_the_pause_paused() {
    let (fake, mut p, _) = setup("resume");
    fake.add_media("spotify", true);
    fake.add_media("game", false);
    p.pause();
    p.resume();
    assert!(!p.is_paused());
    assert!(fake.media("spotify").unwrap().playing);
    assert_eq!(fake.media("game").unwrap().plays, 0);
}

#[test]
fn resume_skips_a_session_that_vanished() {
    let (fake, mut p, state) = setup("vanished");
    fake.add_media("a", true);
    fake.add_media("b", true);
    p.pause();
    fake.edit(|w| w.media.retain(|m| m.app != "a"));
    p.resume();
    assert!(fake.media("b").unwrap().playing);
    assert!(!state.exists());
}

#[test]
fn pause_writes_the_crash_record_and_resume_clears_it() {
    let (fake, mut p, state) = setup("file");
    fake.add_media("spotify", true);
    p.pause();
    assert_eq!(read_json(&state)["apps"], json!(["spotify"]));
    p.resume();
    assert!(!state.exists());
}

#[test]
fn pause_survives_media_that_cannot_be_listed() {
    let (fake, mut p, _) = setup("down");
    fake.add_media("spotify", true);
    fake.edit(|w| w.media_down = true);
    p.pause();
    assert!(!p.is_paused());
}

#[test]
fn a_failed_resume_keeps_the_app_in_the_crash_record() {
    // Never leave other apps paused: what could not be resumed is left for
    // the startup sweep.
    let (fake, mut p, state) = setup("keep");
    fake.add_media("spotify", true);
    fake.add_media("vlc", true);
    p.pause();
    fake.edit(|w| w.media[1].fail_play = true);
    p.resume();
    assert!(fake.media("spotify").unwrap().playing);
    assert_eq!(read_json(&state)["apps"], json!(["vlc"]));
}

#[test]
fn a_resume_that_cannot_list_sessions_keeps_every_app() {
    // What a previous runtime left is known by app id only: resuming it
    // needs the session list.
    let (fake, mut p, state) = setup("keepall");
    std::fs::write(&state, json!({"apps": ["spotify"]}).to_string()).unwrap();
    fake.add_media("spotify", false);
    fake.edit(|w| w.media_down = true);
    p.recover();
    p.resume();
    assert!(!p.is_paused());
    assert_eq!(read_json(&state)["apps"], json!(["spotify"]));
    fake.edit(|w| w.media_down = false);
    p.resume();
    assert!(fake.media("spotify").unwrap().playing);
    assert!(!state.exists());
}

#[test]
fn the_sweep_plays_recorded_apps_and_deletes_the_file() {
    let (fake, _, state) = setup("sweep");
    std::fs::write(&state, json!({"apps": ["spotify"]}).to_string()).unwrap();
    fake.add_media("spotify", false);
    resume_from_state_file((fake.platform().media)().as_ref(), &state);
    assert!(fake.media("spotify").unwrap().playing);
    assert!(!state.exists());
}

#[test]
fn the_sweep_keeps_the_file_when_media_cannot_be_listed() {
    let (fake, _, state) = setup("sweepdown");
    std::fs::write(&state, json!({"apps": ["spotify"]}).to_string()).unwrap();
    fake.edit(|w| w.media_down = true);
    resume_from_state_file((fake.platform().media)().as_ref(), &state);
    assert_eq!(read_json(&state), json!({"apps": ["spotify"]}));
}

#[test]
fn the_sweep_keeps_only_the_apps_that_failed() {
    let (fake, _, state) = setup("sweeppart");
    std::fs::write(&state, json!({"apps": ["spotify", "vlc"]}).to_string()).unwrap();
    fake.add_media("spotify", false);
    fake.add_media("vlc", false);
    fake.edit(|w| w.media[1].fail_play = true);
    resume_from_state_file((fake.platform().media)().as_ref(), &state);
    assert!(fake.media("spotify").unwrap().playing);
    assert_eq!(read_json(&state)["apps"], json!(["vlc"]));
}

#[test]
fn what_could_not_be_resumed_is_retried_and_survives_the_next_pause() {
    let (fake, mut p, state) = setup("leftover");
    std::fs::write(&state, json!({"apps": ["vlc"]}).to_string()).unwrap();
    fake.add_media("vlc", false);
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].fail_play = true);
    p.recover();
    assert_eq!(read_json(&state)["apps"], json!(["vlc"]));
    p.pause();
    assert_eq!(read_json(&state)["apps"], json!(["vlc", "spotify"]));
    fake.edit(|w| w.media[0].fail_play = false);
    p.resume();
    assert!(fake.media("vlc").unwrap().playing);
    assert!(fake.media("spotify").unwrap().playing);
    assert!(!state.exists());
}

#[test]
fn resume_plays_only_the_sessions_the_pause_paused() {
    // #17: two tabs of one browser share an app id; the one the user had
    // paused stays paused.
    let (fake, mut p, _) = setup("tabs");
    fake.add_media("chrome", true);
    fake.add_media("chrome", false);
    p.pause();
    p.resume();
    let w = fake.world();
    assert!(w.media[0].playing);
    assert_eq!(w.media[1].plays, 0, "the paused tab is not played");
    assert!(!w.media[1].playing);
}

#[test]
fn the_sweep_drops_a_record_older_than_the_age_limit() {
    // #17: an old record (a crash, then a reboot days later) never starts
    // an app's media unasked.
    let (fake, _, state) = setup("old");
    std::fs::write(&state, json!({"apps": ["spotify"], "at": 1}).to_string()).unwrap();
    fake.add_media("spotify", false);
    resume_from_state_file((fake.platform().media)().as_ref(), &state);
    assert_eq!(fake.media("spotify").unwrap().plays, 0);
    assert!(!state.exists());
}

#[test]
fn a_pending_resume_skips_a_session_that_plays_again() {
    // #17: a resume that failed is retried only while the session is still
    // paused; one the user started again is left alone.
    let (fake, mut p, state) = setup("replay");
    fake.add_media("vlc", true);
    fake.add_media("spotify", true);
    p.pause();
    fake.edit(|w| w.media[0].fail_play = true);
    p.resume();
    assert_eq!(read_json(&state)["apps"], json!(["vlc"]));
    fake.edit(|w| {
        w.media[0].fail_play = false;
        w.media[0].playing = true; // the user starts vlc by hand
    });
    let plays = fake.media("vlc").unwrap().plays;
    p.resume();
    assert_eq!(fake.media("vlc").unwrap().plays, plays);
    assert!(!state.exists());
}

#[test]
fn a_pause_that_times_out_is_still_resumed() {
    // #16: an app that answers late may pause after all, so a timed-out
    // pause is resumed like a paused one.
    let (fake, mut p, _) = setup("late");
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].pause_times_out = true);
    p.pause();
    assert!(!fake.media("spotify").unwrap().playing);
    p.resume();
    assert!(fake.media("spotify").unwrap().playing);
}

#[test]
fn a_restore_right_after_a_pause_resumes_an_app_that_reports_the_pause_late() {
    // F25: the app still reads as playing when the resume comes; taking
    // that as "the user started it" left its media paused for good.
    let (fake, mut p, state) = setup("stale");
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].status_lag_ms = 300);
    p.pause();
    p.resume();
    assert_eq!(
        read_json(&state)["apps"],
        json!(["spotify"]),
        "still owed, so a crash now is swept"
    );
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(p.retry(), vec!["spotify"]);
    assert!(fake.media("spotify").unwrap().playing);
    assert!(!state.exists());
}

#[test]
fn a_state_query_that_fails_while_paused_is_not_a_reported_pause() {
    // macOS: a failed query reads as "not playing".
    let (fake, mut p, _) = setup("query-fails");
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].status_lag_ms = 300);
    p.pause();
    fake.edit(|w| w.media[0].query_fails = true);
    p.pause_late();
    fake.edit(|w| w.media[0].query_fails = false);
    p.resume();
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(p.resume_late(), vec!["spotify"]);
    assert!(fake.media("spotify").unwrap().playing);
}

#[test]
fn the_exit_waits_briefly_for_a_pause_that_is_reported_late() {
    // F25: nothing retries after the exit.
    let (fake, mut p, state) = setup("stale-exit");
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].status_lag_ms = 200);
    p.pause();
    p.resume();
    assert_eq!(p.settle(Duration::from_secs(5)), vec!["spotify"]);
    assert!(fake.media("spotify").unwrap().playing);
    assert!(!state.exists());
}

#[test]
fn a_session_the_user_started_during_speech_is_left_alone_in_the_end() {
    // F25: the re-check ends once a late report is ruled out.
    let (fake, mut p, state) = setup("user-start");
    fake.add_media("spotify", true);
    p.pause();
    fake.edit(|w| w.media[0].playing = true);
    p.resume();
    std::thread::sleep(SETTLE);
    assert!(p.retry().is_empty());
    assert_eq!(fake.media("spotify").unwrap().plays, 0);
    assert!(!p.has_pending());
    assert!(!state.exists());
}

#[test]
fn media_the_user_paused_long_after_the_pause_is_not_started_again() {
    // The user pressed play while Sonara read and paused again later: a
    // retry took that for Sonara's own pause, reported late.
    let (fake, mut p, state) = setup("user-paused");
    fake.add_media("spotify", true);
    p.pause();
    fake.edit(|w| w.media[0].playing = true);
    p.resume();
    std::thread::sleep(SETTLE);
    // The worker looks all the time (`awaits_late`).
    assert!(p.resume_late().is_empty());
    fake.edit(|w| w.media[0].playing = false);
    assert!(p.retry().is_empty());
    assert_eq!(fake.media("spotify").unwrap().plays, 0);
    assert!(!p.has_pending());
    assert!(!state.exists());
}

#[test]
fn media_the_user_paused_is_not_started_after_the_next_message() {
    let (fake, mut p, _) = setup("user-paused-next");
    fake.add_media("spotify", true);
    p.pause();
    fake.edit(|w| w.media[0].playing = true);
    p.resume();
    std::thread::sleep(SETTLE);
    // The worker looks all the time (`awaits_late`).
    assert!(p.resume_late().is_empty());
    fake.edit(|w| w.media[0].playing = false);
    p.pause();
    assert!(p.resume().is_empty());
    assert_eq!(fake.media("spotify").unwrap().plays, 0);
}

fn clocked(tag: &str) -> (Fake, MediaPauser, PathBuf, Rc<Cell<u64>>) {
    let (fake, p, state) = setup(tag);
    let now = Rc::new(Cell::new(1_000_000));
    let c = now.clone();
    (fake, p.with_clock(move || c.get()), state, now)
}

const AGE: u64 = PENDING_MAX_AGE.as_secs();

#[test]
fn a_resume_that_fails_after_a_long_reading_is_retried() {
    // F51: the age ran from the start of the pause, so after 10 minutes of
    // reading one failed resume left the media paused for good.
    let (fake, mut p, state, now) = clocked("long-fail");
    fake.add_media("spotify", true);
    p.pause();
    now.set(now.get() + AGE + 60);
    fake.edit(|w| w.media[0].fail_play = true);
    p.resume();
    assert_eq!(read_json(&state)["at"], now.get());
    now.set(now.get() + 60);
    fake.edit(|w| w.media[0].fail_play = false);
    assert_eq!(p.retry(), vec!["spotify"]);
    assert!(fake.media("spotify").unwrap().playing);
}

#[test]
fn a_pending_resume_still_expires() {
    // F51: failing again does not renew an entry that was pending already.
    let (fake, mut p, state, now) = clocked("pend-expires");
    fake.add_media("spotify", true);
    p.pause();
    fake.edit(|w| w.media[0].fail_play = true);
    p.resume();
    now.set(now.get() + AGE - 10);
    p.retry();
    now.set(now.get() + 20);
    fake.edit(|w| w.media[0].fail_play = false);
    assert!(p.retry().is_empty());
    assert!(!fake.media("spotify").unwrap().playing);
    assert!(!state.exists());
}

#[test]
fn the_crash_record_is_renewed_while_media_is_paused() {
    // F51: a crash after more than 10 minutes of reading is still swept.
    let (fake, mut p, state, now) = clocked("renew");
    fake.add_media("spotify", true);
    p.pause();
    now.set(now.get() + AGE + 60);
    p.refresh();
    assert_eq!(
        read_json(&state),
        json!({"apps": ["spotify"], "at": now.get()})
    );
}

#[test]
fn an_expired_pending_resume_does_not_age_a_new_pause() {
    // F51: the record of a new pause was as old as an expired entry.
    let (fake, mut p, state, now) = clocked("new-pause");
    fake.add_media("vlc", true);
    p.pause();
    fake.edit(|w| w.media[0].fail_play = true);
    p.resume();
    now.set(now.get() + AGE + 60);
    fake.add_media("spotify", true);
    p.pause();
    assert_eq!(
        read_json(&state),
        json!({"apps": ["spotify"], "at": now.get()})
    );
}

#[test]
fn resume_names_only_the_apps_it_told_to_play() {
    // F177
    let (fake, mut p, _) = setup("names");
    for app in ["spotify", "vlc", "gone"] {
        fake.add_media(app, true);
    }
    p.pause();
    fake.edit(|w| {
        w.media[1].fail_play = true;
        w.media.remove(2);
    });
    assert_eq!(p.resume(), vec!["spotify"]);
}

#[test]
fn a_pause_right_after_a_resume_still_silences_an_app_that_reports_late() {
    // F71: the app still reads as paused, so the pause skipped it and its
    // music played over the whole message.
    let (fake, mut p, _) = setup("repause");
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].status_lag_ms = 200);
    p.pause();
    std::thread::sleep(Duration::from_millis(250));
    p.resume();
    p.pause();
    assert!(fake.media("spotify").unwrap().playing, "skipped at first");
    assert!(p.awaits_late());
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(p.pause_late(), vec!["spotify"]);
    assert!(!fake.media("spotify").unwrap().playing);
    std::thread::sleep(Duration::from_millis(250));
    p.resume();
    assert!(fake.media("spotify").unwrap().playing);
}

#[test]
fn a_session_the_user_paused_after_a_resume_is_not_taken_over() {
    // F71: only a session seen playing is paused, so it stays the user's.
    let (fake, mut p, _) = setup("user-pause");
    fake.add_media("spotify", true);
    p.pause();
    p.resume();
    fake.edit(|w| w.media[0].playing = false);
    p.pause();
    assert!(p.pause_late().is_empty());
    let plays = fake.media("spotify").unwrap().plays;
    p.resume();
    assert_eq!(fake.media("spotify").unwrap().plays, plays);
}

#[test]
fn a_pause_right_after_the_startup_sweep_silences_an_app_that_reports_late() {
    // F71 review: the sessions the sweep (or a resume by app id) played
    // were not looked at again.
    let (fake, mut p, state) = setup("sweep-repause");
    fake.add_media("spotify", false);
    fake.edit(|w| w.media[0].status_lag_ms = 200);
    std::fs::write(&state, json!({"apps": ["spotify"]}).to_string()).unwrap();
    p.recover();
    p.pause();
    assert!(p.awaits_late());
    std::thread::sleep(Duration::from_millis(250));
    assert_eq!(p.pause_late(), vec!["spotify"]);
    assert!(!fake.media("spotify").unwrap().playing);
}

#[test]
fn a_late_pause_seen_by_the_next_pause_is_resumed_after_a_long_reading() {
    // F25 and F51 review: muted and unmuted just as a long reading starts.
    // The first pause landed in between, so the second found nothing to
    // pause, and what was owed expired during the reading.
    let (fake, mut p, _, now) = clocked("late-long");
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].status_lag_ms = 100);
    p.pause();
    p.resume();
    std::thread::sleep(Duration::from_millis(150));
    p.pause();
    now.set(now.get() + AGE + 60);
    p.refresh();
    assert_eq!(p.resume(), vec!["spotify"]);
    assert!(fake.media("spotify").unwrap().playing);
}
