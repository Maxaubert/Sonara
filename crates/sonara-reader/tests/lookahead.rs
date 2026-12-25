//! The worker asks the engine for its prefetch depth (spec D10) and lets an
//! engine that accepts unlisted voices take any voice id; a replaced engine
//! applies on the next `set engine`.
mod common;

use common::engines::{BreaksOffEngine, GateEngine, OpenEngine};
use common::{Rig, THREE, TIMEOUT};
use sonara_engine::fake::FakeEngine;
use sonara_reader::{Config, Control, Error, Key, QueueMode, Registry, SendMode, Value};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    let end = Instant::now() + TIMEOUT;
    while !ok() {
        assert!(Instant::now() < end, "waited for {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn the_worker_prefetches_as_deep_as_the_engine_asks() {
    let engine = Arc::new(OpenEngine::new("open", 2));
    let r = Rig::with(engine.clone());
    r.h.speak(THREE, QueueMode::Append, false, None).unwrap();
    // The playing chunk and two ahead, before any audio finished.
    wait_for("three syntheses", || engine.inner.syntheses() == 3);
}

#[test]
fn switching_engines_sets_the_new_engines_depth() {
    let gate = Arc::new(GateEngine::default());
    let open = Arc::new(OpenEngine::new("open", 3));
    let registry = Registry::default();
    registry.register(gate.clone()).unwrap();
    registry.register(open.clone()).unwrap();
    let r = Rig::config(Config::new(registry));
    r.h.set(Key::Engine, Value::Text("open".into())).unwrap();
    r.h.speak(
        "One. Two. Three. Four. Five.",
        QueueMode::Append,
        false,
        None,
    )
    .unwrap();
    wait_for("four syntheses", || open.inner.syntheses() == 4);
    assert_eq!(gate.started(), 0);
}

#[test]
fn unlisted_voice_accepted_by_open_engine() {
    let engine = Arc::new(OpenEngine::new("open", 1));
    let r = Rig::with(engine.clone());
    r.h.set(Key::Voice, Value::Text("my-cloned-voice".into()))
        .unwrap();
    assert_eq!(
        r.h.get(Key::Voice).unwrap(),
        Value::Text("my-cloned-voice".into())
    );
    r.h.speak("Hi.", QueueMode::Append, false, None).unwrap();
    wait_for("a synthesis", || engine.inner.syntheses() == 1);
    assert_eq!(
        engine.voices_seen.lock().unwrap().clone(),
        vec!["my-cloned-voice"]
    );
}

#[test]
fn unlisted_voice_refused_by_a_listed_only_engine() {
    // Kokoro and OneCore list their voices; the fake engine stands in.
    let (r, _) = Rig::new();
    assert_eq!(
        r.h.set(Key::Voice, Value::Text("my-cloned-voice".into())),
        Err(Error::Engine(sonara_engine::Error::UnknownVoice(
            "my-cloned-voice".into()
        )))
    );
}

#[test]
fn a_replaced_engine_applies_on_the_next_set_engine() {
    let registry = Arc::new(Registry::default());
    registry.register(Arc::new(FakeEngine::new())).unwrap();
    let first = Arc::new(OpenEngine::new("open", 1));
    registry.register(first.clone()).unwrap();
    let r = Rig::config(Config::new(registry.clone()));
    assert!(Arc::ptr_eq(&r.h.registry(), &registry));
    r.h.set(Key::Engine, Value::Text("open".into())).unwrap();
    r.h.set(Key::Voice, Value::Text("v1".into())).unwrap();
    let second = Arc::new(OpenEngine::new("open", 1));
    registry.replace(second.clone()).unwrap();
    // The same id again swaps to the new instance and keeps the voice.
    r.h.set(Key::Engine, Value::Text("open".into())).unwrap();
    assert_eq!(r.h.get(Key::Voice).unwrap(), Value::Text("v1".into()));
    r.h.speak("Hi.", QueueMode::Append, false, None).unwrap();
    wait_for("the new instance", || second.inner.syntheses() == 1);
    assert_eq!(first.inner.syntheses(), 0);
}

/// #235: an engine in send mode `message` reads an item as one text (one
/// synthesis), split only past its input limit; switching to an engine in
/// `sentence` mode reads one sentence per synthesis again. The handle's
/// `send_mode` follows the engine (L3 joins what it releases by it).
#[test]
fn an_engine_in_message_mode_gets_the_whole_item() {
    let whole = Arc::new(OpenEngine {
        send_mode: SendMode::Message,
        ..OpenEngine::new("whole", 1)
    });
    let plain = Arc::new(OpenEngine::new("plain", 1));
    let registry = Registry::default();
    registry.register(plain.clone()).unwrap();
    registry.register(whole.clone()).unwrap();
    let r = Rig::config(Config::new(registry));
    assert_eq!(r.h.send_mode(), SendMode::Sentence);
    r.h.set(Key::Engine, Value::Text("whole".into())).unwrap();
    assert_eq!(r.h.send_mode(), SendMode::Message);
    r.h.speak("One. Two.\n\nThree.", QueueMode::Append, false, None)
        .unwrap();
    wait_for("one synthesis", || whole.inner.syntheses() == 1);
    assert_eq!(whole.inner.texts(), vec!["One. Two.\n\nThree."]);
    r.h.set(Key::Engine, Value::Text("plain".into())).unwrap();
    assert_eq!(r.h.send_mode(), SendMode::Sentence);
    r.h.speak("Four. Five.", QueueMode::Replace, true, None)
        .unwrap();
    wait_for("one sentence each", || plain.inner.syntheses() == 2);
    assert_eq!(plain.inner.texts(), vec!["Four.", "Five."]);
}

#[test]
fn a_message_past_the_engines_limit_is_split_at_paragraphs() {
    let whole = Arc::new(OpenEngine {
        send_mode: SendMode::Message,
        limit: 30,
        ..OpenEngine::new("whole", 2)
    });
    let r = Rig::with(whole.clone());
    r.h.speak(
        "The first one here.\n\nThe second one here.",
        QueueMode::Append,
        false,
        None,
    )
    .unwrap();
    wait_for("two syntheses", || whole.inner.syntheses() == 2);
    assert_eq!(
        whole.inner.texts(),
        vec!["The first one here.", "The second one here."]
    );
}

#[test]
fn a_prepared_text_is_taken_over_by_its_item_also_while_it_is_made() {
    let engine = Arc::new(GateEngine::default());
    let r = Rig::with(engine.clone());
    r.h.prepare(Some("Hi.".into())).unwrap();
    engine.wait_started(1);
    r.h.speak("Hi.", QueueMode::Append, false, None).unwrap();
    assert_eq!(r.h.state().unwrap().now_playing.unwrap().text, "Hi.");
    engine.open();
    wait_for("its audio", || r.out.loaded().is_some());
    assert_eq!((engine.started(), engine.cancels()), (1, 0));
}

#[test]
fn a_prepared_text_no_longer_wanted_is_cancelled() {
    let engine = Arc::new(GateEngine::default());
    let r = Rig::with(engine.clone());
    r.h.prepare(Some("Hi.".into())).unwrap();
    engine.wait_started(1);
    r.h.prepare(None).unwrap();
    wait_for("the cancel", || engine.cancels() == 1);
    engine.open();
    r.h.speak("Hi.", QueueMode::Append, false, None).unwrap();
    wait_for("its audio", || r.out.loaded().is_some());
    assert_eq!(engine.started(), 2);
}

#[test]
fn a_prepared_text_waits_for_the_chunks_of_the_item_being_read() {
    let engine = Arc::new(FakeEngine::new());
    let r = Rig::with(engine.clone());
    r.h.speak(THREE, QueueMode::Append, false, None).unwrap();
    r.h.prepare(Some("Next one.".into())).unwrap();
    wait_for("its audio", || r.out.loaded().is_some());
    wait_for("the chunk after it", || engine.syntheses() == 2);
    r.h.state().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(engine.syntheses(), 2, "{:?}", engine.texts());
    for n in 3..=4 {
        r.out.finish();
        wait_for("the next one", || engine.syntheses() == n);
    }
    let texts = engine.texts();
    assert_eq!(texts[3], "Next one.", "{texts:?}");
}

#[test]
fn a_text_that_cannot_be_prepared_is_not_tried_again_until_it_is_spoken() {
    let engine = Arc::new(FakeEngine::new());
    let r = Rig::with(engine.clone());
    r.h.prepare(Some("Hi [fail] there.".into())).unwrap();
    wait_for("the try", || engine.syntheses() == 1);
    std::thread::sleep(Duration::from_millis(50));
    r.h.state().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    assert_eq!(engine.syntheses(), 1);
}

#[test]
fn a_prepared_text_that_breaks_off_is_made_again_when_it_is_spoken() {
    let engine = BreaksOffEngine::new(true);
    let r = Rig::with(Arc::new(engine.clone()));
    let started = || engine.started.load(std::sync::atomic::Ordering::SeqCst);
    r.h.prepare(Some("Hi.".into())).unwrap();
    wait_for("the try", || started() == 1);
    std::thread::sleep(Duration::from_millis(50));
    r.h.speak("Hi.", QueueMode::Append, false, None).unwrap();
    // Told for the item, and never for the preparation.
    r.events_until("log synthesis broke off for item 1 chunk 0: the fallback failed too");
    assert_eq!(started(), 2);
}

#[test]
fn a_text_taken_over_while_it_is_made_says_when_it_breaks_off() {
    let engine = BreaksOffEngine::new(false);
    let r = Rig::with(Arc::new(engine.clone()));
    let started = || engine.started.load(std::sync::atomic::Ordering::SeqCst);
    r.h.prepare(Some("Hi.".into())).unwrap();
    wait_for("the start", || started() == 1);
    r.h.speak("Hi.", QueueMode::Append, false, None).unwrap();
    engine.go.store(true, std::sync::atomic::Ordering::SeqCst);
    r.events_until("log synthesis broke off for item 1 chunk 0: the fallback failed too");
    assert_eq!(started(), 1);
}

#[test]
fn a_stop_starts_no_preparation_of_the_next_text() {
    let engine = Arc::new(FakeEngine::new());
    let r = Rig::with(engine.clone());
    r.h.speak(THREE, QueueMode::Append, false, None).unwrap();
    r.h.prepare(Some("Next one.".into())).unwrap();
    wait_for("its audio", || r.out.loaded().is_some());
    r.h.control(Control::Stop).unwrap();
    r.h.state().unwrap();
    std::thread::sleep(Duration::from_millis(50));
    let texts = engine.texts();
    assert!(!texts.contains(&"Next one.".to_string()), "{texts:?}");
}
