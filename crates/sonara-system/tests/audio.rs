//! The engage and restore rules of `AudioControl` (other apps' audio while
//! L1 reads), on the fake platform: engage while an item is read, restore
//! at once on pause, mute, a mode change and disarm (a client that needed
//! the extension left), after a grace when idle, and on shutdown; the
//! startup sweep restores what a killed runtime left.
mod common;

use common::{eventually, tmp};
use serde_json::json;
use sonara_audio::TestOutput;
use sonara_engine::fake::FakeEngine;
use sonara_reader::{Config, Control, QueueMode, ReaderHandle, Registry};
use sonara_system::audio::{Activity, AudioConfig, AudioControl, AudioMode, DUCK_STATE};
use sonara_system::fake::Fake;
use sonara_system::pausing::SETTLE;
use std::sync::Arc;
use std::time::Duration;

const OWN_PID: u32 = 4242;

fn control(fake: &Fake, grace: Duration) -> (AudioControl, std::path::PathBuf) {
    let dir = tmp("audio");
    let c = AudioControl::new(
        &fake.platform(),
        AudioConfig {
            state_dir: dir.clone(),
            exclude_pids: vec![OWN_PID],
            idle_grace: grace,
            ..AudioConfig::new(dir.clone())
        },
    );
    (c, dir)
}

fn vol(fake: &Fake, pid: u32) -> f32 {
    fake.volume(pid).unwrap()
}

fn ducked_rig(grace: Duration) -> (Fake, AudioControl, std::path::PathBuf) {
    let fake = Fake::new();
    fake.add_audio(100, "vlc.exe", 0.8);
    fake.add_audio(OWN_PID, "sonarad.exe", 1.0);
    let (c, dir) = control(&fake, grace);
    c.set_mode(AudioMode::Duck);
    c.set_duck_level(25);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    c.sync();
    (fake, c, dir)
}

#[test]
fn speech_ducks_other_apps_and_a_pause_restores_at_once() {
    let (fake, c, _) = ducked_rig(Duration::from_secs(60));
    assert!((vol(&fake, 100) - 0.25).abs() < 1e-4);
    assert_eq!(
        vol(&fake, OWN_PID),
        1.0,
        "the runtime's own audio is never ducked"
    );
    assert!(c.status().ducked);
    c.set_activity(Activity::Held);
    c.sync();
    assert!((vol(&fake, 100) - 0.8).abs() < 1e-4);
    assert!(!c.status().ducked);
}

#[test]
fn idle_restores_after_the_grace_and_a_new_message_within_it_keeps_the_duck() {
    let (fake, c, _) = ducked_rig(Duration::from_millis(300));
    c.set_activity(Activity::Idle);
    c.sync();
    assert!(c.status().ducked, "the gap between messages keeps the duck");
    c.set_activity(Activity::Speaking);
    c.sync();
    let calls = fake.world().audio[0].set_calls;
    std::thread::sleep(Duration::from_millis(400));
    assert_eq!(
        fake.world().audio[0].set_calls,
        calls,
        "never restored and re-ducked"
    );
    c.set_activity(Activity::Idle);
    assert!(eventually(|| !c.status().ducked));
    assert!((vol(&fake, 100) - 0.8).abs() < 1e-4);
}

#[test]
fn a_step_wait_keeps_other_apps_as_they_are_between_code_lines() {
    // #295: waiting at a code line in step mode is still reading, so other
    // apps are not brought back and engaged again on every line; a wait
    // longer than STEP_GRACE restores them.
    let (fake, c, _) = ducked_rig(Duration::from_millis(50));
    c.set_activity(Activity::Stepping);
    c.sync();
    std::thread::sleep(Duration::from_millis(200));
    assert!(c.status().ducked, "the step wait keeps the duck");
    c.set_activity(Activity::Speaking);
    c.sync();
    assert!((vol(&fake, 100) - 0.25).abs() < 1e-4);
    let mut s = sonara_reader::State {
        seq: 1,
        now_playing: None,
        queued: 0,
        paused: true,
        stepping: true,
        muted: false,
        volume: 100,
        rate: 200,
        voice: None,
    };
    assert_eq!(Activity::of(&s), Activity::Idle);
    s.now_playing = Some(sonara_reader::NowPlaying {
        item_id: sonara_reader::ItemId(1),
        label: None,
        text: "Line 2. b.".into(),
        chunk: 3,
        chunks: 5,
        code: true,
        line_before: true,
    });
    assert_eq!(Activity::of(&s), Activity::Stepping);
    s.muted = true;
    assert_eq!(
        Activity::of(&s),
        Activity::Held,
        "a mute still restores at once"
    );
}

#[test]
fn mode_off_or_disarmed_never_engages() {
    let fake = Fake::new();
    fake.add_audio(100, "vlc.exe", 0.8);
    let (c, _) = control(&fake, Duration::ZERO);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    c.sync();
    assert_eq!(vol(&fake, 100), 0.8, "mode off");
    c.arm(false);
    c.set_mode(AudioMode::Duck);
    c.sync();
    assert_eq!(vol(&fake, 100), 0.8, "not armed");
    c.arm(true);
    c.sync();
    assert!((vol(&fake, 100) - 0.3).abs() < 1e-4, "default level 30");
}

#[test]
fn restore_on_client_drop() {
    // Disarming (the last client that enabled the extension left) restores
    // at once, even while the reader keeps reading.
    let (fake, c, dir) = ducked_rig(Duration::from_secs(60));
    assert!(dir.join(DUCK_STATE).exists());
    c.arm(false);
    c.sync();
    assert!((vol(&fake, 100) - 0.8).abs() < 1e-4);
    assert!(!dir.join(DUCK_STATE).exists());
}

#[test]
fn pause_mode_pauses_media_and_resumes_it_when_speech_ends() {
    let fake = Fake::new();
    fake.add_media("spotify", true);
    fake.add_media("game", false);
    let (c, _) = control(&fake, Duration::ZERO);
    c.set_mode(AudioMode::Pause);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    c.sync();
    assert!(!fake.media("spotify").unwrap().playing);
    assert!(c.status().paused);
    c.set_activity(Activity::Idle);
    c.sync();
    assert!(fake.media("spotify").unwrap().playing);
    assert_eq!(fake.media("game").unwrap().plays, 0);
}

#[test]
fn a_mode_switch_while_speaking_never_leaves_the_other_backend_engaged() {
    let (fake, c, _) = ducked_rig(Duration::from_secs(60));
    fake.add_media("spotify", true);
    c.set_mode(AudioMode::Pause);
    c.sync();
    assert!((vol(&fake, 100) - 0.8).abs() < 1e-4, "duck restored");
    assert!(
        !fake.media("spotify").unwrap().playing,
        "now paused instead"
    );
    c.set_mode(AudioMode::Off);
    c.sync();
    assert!(fake.media("spotify").unwrap().playing);
    assert!(!c.status().ducked && !c.status().paused);
}

#[test]
fn a_new_duck_level_is_applied_while_ducked() {
    let (fake, c, _) = ducked_rig(Duration::from_secs(60));
    c.set_duck_level(10);
    c.sync();
    assert!((vol(&fake, 100) - 0.1).abs() < 1e-4);
    c.set_activity(Activity::Held);
    c.sync();
    assert!(
        (vol(&fake, 100) - 0.8).abs() < 1e-4,
        "the true original survives"
    );
}

#[test]
fn shutdown_restores() {
    let (fake, c, dir) = ducked_rig(Duration::from_secs(60));
    c.shutdown();
    assert!((vol(&fake, 100) - 0.8).abs() < 1e-4);
    assert!(!dir.join(DUCK_STATE).exists());
    c.set_activity(Activity::Speaking); // after shutdown: nothing happens
}

#[test]
fn restore_after_runtime_kill() {
    // A killed runtime leaves the crash record; the next runtime's startup
    // sweep restores both ducked sessions and paused media.
    let fake = Fake::new();
    fake.add_audio(100, "vlc.exe", 0.2);
    fake.add_media("spotify", false);
    let (c, dir) = control(&fake, Duration::ZERO);
    std::fs::write(
        dir.join(DUCK_STATE),
        json!({"sessions": [{"pid": 100, "name": "vlc.exe", "original": 0.9}]}).to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.join("pause_state.json"),
        json!({"apps": ["spotify"]}).to_string(),
    )
    .unwrap();
    c.recover();
    assert!((vol(&fake, 100) - 0.9).abs() < 1e-4);
    assert!(fake.media("spotify").unwrap().playing);
    assert!(!dir.join(DUCK_STATE).exists());
    assert!(!dir.join("pause_state.json").exists());
}

#[test]
fn activity_follows_the_reader_state() {
    let registry = Registry::default();
    registry.register(Arc::new(FakeEngine::new())).unwrap();
    let (out, rx) = TestOutput::new();
    let reader =
        ReaderHandle::new(Config::new(registry).with_output(Box::new(out.clone()), rx)).unwrap();
    let fake = Fake::new();
    fake.add_audio(100, "vlc.exe", 0.8);
    let (c, _) = control(&fake, Duration::ZERO);
    let c = Arc::new(c);
    c.set_mode(AudioMode::Duck);
    c.arm(true);
    c.follow(reader.subscribe().unwrap(), None);
    reader
        .speak("One. Two.", QueueMode::Append, false, None)
        .unwrap();
    assert!(eventually(|| c.status().ducked), "{:?}", c.status());
    reader.control(Control::Pause).unwrap();
    assert!(eventually(|| !c.status().ducked));
    reader.control(Control::Play).unwrap();
    assert!(eventually(|| c.status().ducked));
    reader.control(Control::Mute).unwrap();
    assert!(eventually(|| !c.status().ducked), "muted speech is silent");
    reader.control(Control::Unmute).unwrap();
    assert!(eventually(|| c.status().ducked));
    reader.control(Control::Stop).unwrap();
    assert!(eventually(|| !c.status().ducked));
    assert!((vol(&fake, 100) - 0.8).abs() < 1e-4);
    reader.shutdown();
}

#[test]
fn following_mid_item_engages_at_once() {
    // The system extension may be enabled while an item is already being
    // read: the current state counts, not only the next change.
    let registry = Registry::default();
    registry.register(Arc::new(FakeEngine::new())).unwrap();
    let (out, rx) = TestOutput::new();
    let reader =
        ReaderHandle::new(Config::new(registry).with_output(Box::new(out.clone()), rx)).unwrap();
    reader
        .speak("One. Two.", QueueMode::Append, false, None)
        .unwrap();
    assert!(eventually(|| reader
        .state()
        .is_ok_and(|s| s.now_playing.is_some())));
    let fake = Fake::new();
    fake.add_audio(100, "vlc.exe", 0.8);
    let (c, _) = control(&fake, Duration::ZERO);
    let c = Arc::new(c);
    c.set_mode(AudioMode::Duck);
    c.arm(true);
    c.follow(reader.subscribe().unwrap(), reader.state().ok().as_ref());
    assert!(eventually(|| c.status().ducked), "{:?}", c.status());
    reader.control(Control::Stop).unwrap();
    assert!(eventually(|| !c.status().ducked));
    reader.shutdown();
}

#[test]
fn shutdown_returns_when_a_media_app_hangs() {
    // #16: a pause the app never answers blocks the worker; the runtime
    // exit waits for it only up to `shutdown_wait`.
    let fake = Fake::new();
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].hang_ms = 3000);
    let dir = tmp("hang");
    let c = AudioControl::new(
        &fake.platform(),
        AudioConfig {
            exclude_pids: vec![OWN_PID],
            idle_grace: Duration::ZERO,
            shutdown_wait: Duration::from_millis(200),
            ..AudioConfig::new(dir)
        },
    );
    c.set_mode(AudioMode::Pause);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    let started = std::time::Instant::now();
    c.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
}

#[test]
fn duck_mode_pauses_media_where_ducking_is_unavailable() {
    // macOS has no per-app volume (`Platform::duck` false): `duck` pauses
    // media instead, never touches a volume, and still restores at once.
    let fake = Fake::new();
    fake.add_audio(100, "vlc", 0.8);
    fake.add_media("spotify", true);
    let mut platform = fake.platform();
    platform.duck = false;
    let c = AudioControl::new(&platform, AudioConfig::new(tmp("noduck")));
    c.set_mode(AudioMode::Duck);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    c.sync();
    assert!(!fake.media("spotify").unwrap().playing, "paused instead");
    assert_eq!(fake.world().audio[0].set_calls, 0, "no volume is touched");
    assert_eq!(c.status().mode, AudioMode::Duck, "the setting is kept");
    assert!(c.status().paused && !c.status().ducked);
    c.set_activity(Activity::Held);
    c.sync();
    assert!(fake.media("spotify").unwrap().playing, "resumed at once");
}

fn paused_rig(lag_ms: u64) -> (Fake, AudioControl) {
    let fake = Fake::new();
    fake.add_media("spotify", true);
    fake.edit(|w| w.media[0].status_lag_ms = lag_ms);
    let (c, _) = control(&fake, Duration::ZERO);
    c.set_mode(AudioMode::Pause);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    c.sync();
    (fake, c)
}

#[test]
fn a_mute_just_as_reading_starts_never_leaves_media_paused() {
    // F25: the app had not reported the pause yet when the mute restored.
    let (fake, c) = paused_rig(300);
    c.set_activity(Activity::Held);
    c.sync();
    assert!(eventually(|| fake.media("spotify").unwrap().playing));
}

#[test]
fn media_that_reports_its_pause_seconds_late_is_resumed() {
    let (fake, c) = paused_rig(2000);
    c.set_activity(Activity::Held);
    c.sync();
    assert!(eventually(|| fake.media("spotify").unwrap().playing));
}

#[test]
fn media_that_reports_late_is_resumed_while_another_app_answers_slowly() {
    // The slow app holds the worker until the late one's time is over, so
    // nothing looked at it meanwhile.
    let fake = Fake::new();
    fake.add_media("spotify", true);
    fake.add_media("slow", true);
    fake.edit(|w| {
        w.media[0].status_lag_ms = 2500;
        w.media[1].hang_ms = 1900;
    });
    let (c, _) = control(&fake, Duration::ZERO);
    c.set_mode(AudioMode::Pause);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    c.set_activity(Activity::Held);
    c.sync();
    assert!(eventually(|| fake.media("spotify").unwrap().playing));
    assert!(fake.media("slow").unwrap().playing);
}

#[test]
fn media_the_user_started_before_its_pause_was_seen_is_left_alone_after_a_while() {
    let (fake, c) = paused_rig(0);
    fake.edit(|w| w.media[0].playing = true);
    c.set_activity(Activity::Idle);
    c.sync();
    // Past `SETTLE` and the look that follows it.
    std::thread::sleep(SETTLE + Duration::from_millis(500));
    fake.edit(|w| w.media[0].playing = false);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fake.media("spotify").unwrap().plays, 0);
}

#[test]
fn media_the_user_started_and_paused_again_after_a_message_stays_paused() {
    // The pause was reported while Sonara read, so what plays at the end
    // was started by the user.
    let (fake, c) = paused_rig(0);
    std::thread::sleep(Duration::from_millis(600));
    fake.edit(|w| w.media[0].playing = true);
    c.set_activity(Activity::Idle);
    c.sync();
    fake.edit(|w| w.media[0].playing = false);
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fake.media("spotify").unwrap().plays, 0);
}

#[test]
fn a_shutdown_just_as_reading_starts_never_leaves_media_paused() {
    // F25
    let (fake, c) = paused_rig(300);
    c.shutdown();
    assert!(fake.media("spotify").unwrap().playing);
}

#[test]
fn a_message_right_after_a_resume_pauses_media_again() {
    // F71: the app had not reported the resume yet when the pause came.
    let (fake, c) = paused_rig(300);
    std::thread::sleep(Duration::from_millis(350));
    c.set_activity(Activity::Idle);
    c.set_activity(Activity::Speaking);
    c.sync();
    assert!(eventually(|| !fake.media("spotify").unwrap().playing));
    c.shutdown();
    assert!(fake.media("spotify").unwrap().playing);
}

#[test]
fn setting_the_mode_in_force_again_touches_nothing() {
    // F71: a `set audio_mode` with the same value resumed and paused again.
    let (fake, c) = paused_rig(0);
    c.set_mode(AudioMode::Pause);
    c.sync();
    let m = fake.media("spotify").unwrap();
    assert_eq!((m.pauses, m.plays), (1, 0));
}

#[test]
fn a_failed_media_resume_is_retried_without_new_speech() {
    // F68: the worker waited for the next command, however long.
    let (fake, c) = paused_rig(0);
    fake.edit(|w| w.media[0].fail_play = true);
    c.set_activity(Activity::Idle);
    c.sync();
    assert!(!fake.media("spotify").unwrap().playing);
    fake.edit(|w| w.media[0].fail_play = false);
    assert!(eventually(|| fake.media("spotify").unwrap().playing));
}

#[test]
fn a_failed_volume_restore_is_retried_without_new_speech() {
    // F68, also in mode off.
    let (fake, c, dir) = ducked_rig(Duration::ZERO);
    fake.edit(|w| w.audio[0].broken = true);
    c.set_mode(AudioMode::Off);
    c.sync();
    fake.edit(|w| w.audio[0].broken = false);
    assert!((vol(&fake, 100) - 0.25).abs() < 1e-4);
    assert!(eventually(|| (vol(&fake, 100) - 0.8).abs() < 1e-4));
    assert!(eventually(|| !dir.join(DUCK_STATE).exists()));
}

#[test]
fn a_failed_media_resume_is_not_retried_while_speaking() {
    // F68: music would start over the message.
    let (fake, c) = paused_rig(0);
    fake.edit(|w| w.media[0].fail_play = true);
    c.set_activity(Activity::Idle);
    c.sync();
    c.set_activity(Activity::Speaking);
    c.sync();
    let plays = fake.media("spotify").unwrap().plays;
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(fake.media("spotify").unwrap().plays, plays);
}

#[test]
fn the_crash_record_is_renewed_during_a_long_reading() {
    // F51
    let fake = Fake::new();
    fake.add_media("spotify", true);
    let dir = tmp("renew");
    let c = AudioControl::new(
        &fake.platform(),
        AudioConfig {
            pause_refresh: Duration::from_millis(50),
            ..AudioConfig::new(dir.clone())
        },
    );
    c.set_mode(AudioMode::Pause);
    c.arm(true);
    c.set_activity(Activity::Speaking);
    c.sync();
    let state = dir.join("pause_state.json");
    std::fs::write(&state, json!({"apps": ["spotify"], "at": 1}).to_string()).unwrap();
    assert!(eventually(|| std::fs::read_to_string(&state)
        .ok()
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v["at"].as_u64() > Some(1))));
}

#[test]
fn a_stop_while_ducked_still_resumes_media_owed_from_before() {
    // F68 review: the last try at the exit was skipped while the other
    // backend was engaged.
    let (fake, c) = paused_rig(0);
    fake.edit(|w| w.media[0].fail_play = true);
    c.set_mode(AudioMode::Duck);
    c.sync();
    assert!(c.status().ducked);
    fake.edit(|w| w.media[0].fail_play = false);
    c.shutdown();
    assert!(fake.media("spotify").unwrap().playing);
}
