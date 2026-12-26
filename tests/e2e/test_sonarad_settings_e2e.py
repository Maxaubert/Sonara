"""E2E: the runtime's settings page (crates/sonarad/assets/settings/,
#201) driven by Playwright against a real sonarad (``--engine fake
--system fake``, temporary home), so every click goes through protocol v1
and lands in ``config.json``.

Skipped unless playwright + chromium are installed and sonarad is built
(``cargo build -p sonarad``)."""
from __future__ import annotations

import json
import re
import sys
from pathlib import Path

import pytest

pw = pytest.importorskip("playwright.sync_api")

REPO = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(REPO / "conformance"))
import harness  # noqa: E402

EXE = harness.find_sonarad()
pytestmark = pytest.mark.skipif(EXE is None, reason="sonarad.exe not built (cargo build -p sonarad)")

MAC = sys.platform == "darwin"


def combo(windows: str) -> str:
    """A chord as the runtime writes it on this OS: macOS says Option for
    Alt and Cmd for Win, in its menu order (Ctrl, Option, Shift, Cmd)."""
    if not MAC:
        return windows
    *mods, key = windows.split("+")
    names = {"Ctrl": "Ctrl", "Alt": "Option", "Shift": "Shift", "Win": "Cmd"}
    return "+".join([names[m] for m in ("Ctrl", "Alt", "Shift", "Win") if m in mods] + [key])


class Live:
    """One runtime plus a TCP client that enabled the extensions (as the
    Claude plugin would), and its settings_url."""

    def __init__(self, home: Path, extensions=("agent", "system"), world=None, env=None):
        self.home = home
        if world is not None:
            # The fake platform reads its world (no_duck) when it starts.
            home.mkdir(parents=True, exist_ok=True)
            (home / "fake-system.json").write_text(json.dumps(world), encoding="utf-8")
        self.rt = harness.Runtime(EXE, home, env=env)
        self.client = self.rt.tcp(extensions=list(extensions))
        r = self.client.request({"type": "get", "key": "settings_url"})
        assert r["ok"], r
        self.url = r["value"]

    def get(self, key):
        r = self.client.request({"type": "get", "key": key})
        assert r["ok"], r
        return r["value"]

    def saved(self) -> dict:
        # sonarad replaces config.json atomically; a read that lands mid
        # replace sees no file, a locked file or half a document. Report
        # "nothing saved yet" so eventually() keeps polling.
        p = self.home / "config.json"
        try:
            return json.loads(p.read_text(encoding="utf-8"))
        except (FileNotFoundError, PermissionError, json.JSONDecodeError):
            return {}

    def close(self):
        self.client.close()
        self.rt.close()


@pytest.fixture()
def live(tmp_path):
    started = []

    def _start(**kw):
        lv = Live(tmp_path / "home", **kw)
        started.append(lv)
        return lv

    yield _start
    for lv in started:
        lv.close()


@pytest.fixture(scope="module")
def browser():
    with pw.sync_playwright() as p:
        b = p.chromium.launch()
        yield b
        b.close()


def open_page(browser, url):
    page = browser.new_page()
    page.goto(url)
    # The page runs under its own CSP (no eval), so waits use locators.
    pw.expect(page.locator("#rt-version")).not_to_have_text("–")
    return page


def eventually(fn, timeout=8.0):
    return harness.wait_until(fn, timeout)


def test_every_section_of_the_old_page_is_there(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    names = page.locator(".side-nav button").all_text_contents()
    # Engines (#227) sits under Speech when the runtime allows external engines;
    # the summary timeout and settle time moved into Summary (#237).
    assert [n.strip() for n in names] == ["Speech", "Engines", "Summary", "Audio", "Sessions", "Hotkeys",
                                          "System"]
    page.click("[data-page=system]")
    assert page.locator("#app-version").text_content().startswith("Version ")
    assert "config.json" in page.locator("#rt-config").text_content()
    page.close()


def test_the_token_leaves_the_address_bar_and_a_reload_still_opens_the_page(live, browser):
    # Review #57: history and browser sync never keep the token.
    lv = live()
    page = open_page(browser, lv.url)
    assert "token" not in page.url, page.url
    page.reload()
    pw.expect(page.locator("#rt-version")).not_to_have_text("–")
    assert "token" not in page.url, page.url
    # A new tab without the token gets only the reopen hint.
    other = browser.new_page()
    other.goto(lv.url.split("?")[0])
    pw.expect(other.locator("body")).to_contain_text("/sonara:settings")
    other.close()
    page.close()


def test_outdated_controls_are_gone(live, browser):
    # #214: no engine picker, no per-session voice, no process noise.
    lv = live()
    lv.client.request({"type": "channel_open", "channel": "sess-1234abcd", "label": "repo"})
    page = open_page(browser, lv.url)
    for gone in ("#engine-kokoro", "#rt-pid", "#rt-port", "#rt-extensions", "#engine-rows"):
        assert page.locator(gone).count() == 0, gone
    page.click("[data-page=sessions]")
    page.locator("#session-rows .sess-row").first.wait_for()
    assert page.locator("#session-rows .sess-row select").count() == 0
    page.close()


def test_the_engine_picker_shows_the_engine_and_how_it_is_doing(live, browser):
    # #227: the engine is a dropdown again (the user asked for it), with
    # the status line under it.
    lv = live()
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#engine-status")).to_have_text("fake, ready")
    pw.expect(page.locator("#engine-select")).to_have_value("fake")
    # The fake runtime has no Kokoro to switch to.
    assert page.locator("#engine-select option[value=kokoro]").count() == 0
    page.close()


def test_the_file_paths_setting_is_saved(live, browser):
    # 2026-10-14: how much of a path is read, short by default.
    lv = live()
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#paths-seg [data-value=short]")).to_have_attribute("aria-checked", "true")
    page.click("#paths-seg [data-value=full]")
    assert eventually(lambda: lv.saved().get("paths") == "full")
    assert lv.get("paths") == "full"
    page.reload()
    pw.expect(page.locator("#paths-seg [data-value=full]")).to_have_attribute("aria-checked", "true")
    page.close()


def test_pronunciations_are_added_saved_and_removed(live, browser):
    # #294: the user's own words, said their way.
    lv = live()
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#pron-list")).to_contain_text("None yet")
    page.locator("#pron-word").fill("Ove")
    page.locator("#pron-say").fill("Oo veh")
    page.click("#pron-add")
    assert eventually(lambda: lv.saved().get("pronunciations") == [{"word": "Ove", "say": "Oo veh"}])
    assert lv.get("pronunciations") == [{"word": "Ove", "say": "Oo veh"}]
    pw.expect(page.locator("#pron-list li")).to_have_count(1)
    pw.expect(page.locator("#pron-word")).to_have_value("")
    page.reload()
    pw.expect(page.locator("#pron-list")).to_contain_text("Oo veh")
    # The row sits after the code rows (#294 review).
    order = page.locator("#verbosity-seg ~ *, .row").evaluate_all("ns => ns.map(n => n.id)")
    assert order.index("codestep-row") < order.index("pron-card"), order
    # Removing keeps the keyboard on the list, then on the word field.
    page.locator("#pron-word").fill("nginx")
    page.locator("#pron-say").fill("engine X")
    page.click("#pron-add")
    pw.expect(page.locator("#pron-list li")).to_have_count(2)
    page.locator("#pron-list button").first.focus()
    page.keyboard.press("Enter")
    pw.expect(page.locator("#pron-list li")).to_have_count(1)
    pw.expect(page.locator("#pron-list button")).to_be_focused()
    page.keyboard.press("Enter")
    assert eventually(lambda: lv.saved().get("pronunciations") == [])
    pw.expect(page.locator("#pron-list")).to_contain_text("None yet")
    pw.expect(page.locator("#pron-word")).to_be_focused()
    page.close()


def test_other_computers_are_added_with_their_state_and_removed(live, browser):
    # Protocol 1.19. No ssh program is there, so the link says why.
    lv = live(env={"SONARA_SSH": "no-such-ssh-program"})
    page = open_page(browser, lv.url)
    page.click("nav [data-page=sessions]")
    pw.expect(page.locator("#remote-list")).to_contain_text("None yet")
    page.locator("#remote-host").fill("-oBad=x")
    page.click("#remote-add")
    pw.expect(page.locator("#toast-text")).to_contain_text("ssh names")
    page.locator("#remote-host").fill("study-pc")
    page.keyboard.press("Enter")
    assert eventually(lambda: lv.saved().get("remote_hosts") == ["study-pc"])
    pw.expect(page.locator("#remote-host")).to_have_value("")
    pw.expect(page.locator("#remote-list li")).to_contain_text("study-pc")
    pw.expect(page.locator("#remote-list li")).to_contain_text("Not connected: cannot start ssh")
    page.click("#remote-list button")
    assert eventually(lambda: lv.saved().get("remote_hosts") == [])
    pw.expect(page.locator("#remote-list")).to_contain_text("None yet")
    page.close()


def test_code_reading_rows_show_where_code_is_read_and_save(live, browser):
    # #295: code reading speed, line pause and step through code, under
    # Detail; hidden at Default (skip_code), where no code is read.
    lv = live()
    page = open_page(browser, lv.url)
    rows = ("#codespeed-row", "#codepause-row", "#codestep-row")
    for r in rows:
        pw.expect(page.locator(r)).to_be_hidden()
    page.click("#verbosity-seg [data-value=read_code]")
    for r in rows:
        pw.expect(page.locator(r)).to_be_visible()
    pw.expect(page.locator("#codespeed-out")).to_have_text("80 %")
    pw.expect(page.locator("#codepause-out")).to_have_text("0.5 s")
    page.locator("#codespeed").fill("65")
    page.locator("#codespeed").dispatch_event("change")
    page.locator("#codepause").fill("1200")
    page.locator("#codepause").dispatch_event("change")
    page.click("#codestep-seg [data-value=on]")
    assert eventually(lambda: lv.saved().get("code_step") == "on")
    assert lv.saved().get("code_speed") == 65
    assert lv.saved().get("code_pause") == 1200
    assert (lv.get("code_speed"), lv.get("code_pause"), lv.get("code_step")) == (65, 1200, "on")
    page.reload()
    pw.expect(page.locator("#codepause-out")).to_have_text("1.2 s")
    pw.expect(page.locator("#codestep-seg [data-value=on]")).to_have_attribute("aria-checked", "true")
    page.close()


def test_step_through_questions_is_off_by_default_and_saves(live, browser):
    # #320: off reads every question of a set; on stops after question 1.
    lv = live()
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#questionstep-seg [data-value=off]")).to_have_attribute("aria-checked", "true")
    assert lv.get("question_step") == "off"
    page.click("#questionstep-seg [data-value=on]")
    assert eventually(lambda: lv.saved().get("question_step") == "on")
    assert lv.get("question_step") == "on"
    page.reload()
    pw.expect(page.locator("#questionstep-seg [data-value=on]")).to_have_attribute("aria-checked", "true")
    page.close()


def test_the_announce_voice_is_the_reading_voice_by_default_and_saves_a_pick(live, browser):
    # Owner 2026-10-25: session switches can be said in a voice of their own.
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=sessions]")
    sel = page.locator("#announce-voice-select")
    pw.expect(sel).to_have_value("")
    assert lv.get("announce_voice") is None
    values = sel.locator("option").evaluate_all("os => os.map(o => o.value)")
    pick = next(v for v in values if v)
    sel.select_option(pick)
    engine, voice = pick.split("	")
    assert eventually(lambda: lv.saved().get("announce_voice") == {"engine": engine, "voice": voice})
    page.reload()
    page.click("[data-page=sessions]")
    pw.expect(page.locator("#announce-voice-select")).to_have_value(pick)
    page.locator("#announce-voice-select").select_option("")
    assert eventually(lambda: "announce_voice" not in lv.saved() or lv.saved()["announce_voice"] is None)
    page.close()


def test_verbosity_has_three_levels_and_persists_across_a_reload(live, browser):
    # #214, #292: Default (skip_code, the default), Read code, Everything.
    lv = live()
    page = open_page(browser, lv.url)
    buttons = page.locator("#verbosity-seg [role=radio]")
    assert [b.strip() for b in buttons.all_text_contents()] == ["Default", "Read code", "Everything"]
    seg = "#verbosity-seg [data-value=%s]"
    pw.expect(page.locator(seg % "skip_code")).to_have_attribute("aria-checked", "true")
    # #237: no helper text under a setting.
    assert page.locator("#verbosity-hint").count() == 0
    for value in ("read_code", "everything"):
        page.click(seg % value)
        assert eventually(lambda v=value: lv.saved().get("verbosity") == v)
        assert lv.get("verbosity") == value
        page.reload()
        pw.expect(page.locator(seg % value)).to_have_attribute("aria-checked", "true")
    page.close()


def test_an_old_saved_verbosity_shows_as_its_new_level(live, browser, tmp_path):
    # "all" maps to everything; skip_code is the default, so seeding an old
    # value that maps to it would pass even with the alias broken.
    home = tmp_path / "home"
    home.mkdir()
    (home / "config.json").write_text(json.dumps({"verbosity": "all"}), encoding="utf-8")
    lv = live()
    assert lv.get("verbosity") == "everything"
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#verbosity-seg [data-value=everything]")).to_have_attribute("aria-checked", "true")
    page.close()


def test_every_remaining_control_saves_and_survives_a_reload(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    # Speech
    page.click("#mute-seg [data-value='1']")
    assert eventually(lambda: lv.saved().get("mute_level") == 1)
    page.click("#mute-seg [data-value='0']")
    assert eventually(lambda: lv.saved().get("mute_level") == 0)
    # Summary: the queue size (live reading in mode Queue, summaries Off)
    page.click("[data-page=summary]")
    page.click("#readmode-seg [data-value=queue]")
    assert eventually(lambda: lv.saved().get("read_mode") == "queue")
    before = lv.get("minqueue")
    page.click("#mq-plus")
    assert eventually(lambda: lv.saved().get("minqueue") == before + 1)
    page.click("#mq-minus")
    assert eventually(lambda: lv.saved().get("minqueue") == before)
    # Summary > Advanced: timeout and settle time apply with a summary mode on
    page.click("[data-page=summary]")
    page.click("#summary-seg [data-value=natural]")
    assert eventually(lambda: lv.get("summaries")["enabled"] is True)
    pw.expect(page.locator("#timeout")).to_be_enabled()
    page.locator("#timeout").fill("120")
    page.locator("#timeout").dispatch_event("change")
    assert eventually(lambda: lv.get("summaries")["timeout"] == 120)
    page.locator("#settle").fill("700")
    page.locator("#settle").dispatch_event("change")
    assert eventually(lambda: lv.get("summaries")["settle_ms"] == 700)
    # Audio
    page.click("[data-page=audio]")
    page.locator("#volume").fill("60")
    page.locator("#volume").dispatch_event("change")
    assert eventually(lambda: lv.saved().get("volume") == 60)
    page.click("#audio-seg [data-value=duck]")
    assert eventually(lambda: lv.saved().get("audio_mode") == "duck")
    page.locator("#duck").fill("45")
    page.locator("#duck").dispatch_event("change")
    assert eventually(lambda: lv.saved().get("duck_level") == 45)
    # Sessions: switch announcements
    page.click("[data-page=sessions]")
    page.click("#announce-switch")
    assert eventually(lambda: lv.get("channel_announce") == "off")
    # System: the troubleshooting log (#219) is on by default and saved off.
    page.click("[data-page=system]")
    pw.expect(page.locator("#debuglog-switch")).to_have_attribute("aria-checked", "true")
    page.click("#debuglog-switch")
    assert eventually(lambda: lv.saved().get("debug_log") is False)
    # Everything is still there after a reload.
    page.reload()
    pw.expect(page.locator("#rt-version")).not_to_have_text("–")
    pw.expect(page.locator("#volume-out")).to_have_text("60 %")
    pw.expect(page.locator("#duck-out")).to_have_text("45 %")
    pw.expect(page.locator("#audio-seg [data-value=duck]")).to_have_attribute("aria-checked", "true")
    pw.expect(page.locator("#summary-seg [data-value=natural]")).to_have_attribute("aria-checked", "true")
    pw.expect(page.locator("#timeout")).to_have_value("120")
    pw.expect(page.locator("#settle")).to_have_value("700")
    pw.expect(page.locator("#announce-switch")).to_have_attribute("aria-checked", "false")
    pw.expect(page.locator("#debuglog-switch")).to_have_attribute("aria-checked", "false")
    page.close()


def test_reading_mode_switches_and_shows_the_queue_size_only_for_queue(live, browser):
    # #222: Immediately | Queue | When done replaces the minimum queue row.
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=summary]")
    seg = "#readmode-seg [data-value=%s]"
    pw.expect(page.locator("#readmode-seg")).to_have_attribute("role", "radiogroup")
    pw.expect(page.locator(seg % "done")).to_have_attribute("aria-checked", "true")  # default
    pw.expect(page.locator("#minqueue-row")).to_be_hidden()
    page.click(seg % "queue")
    assert eventually(lambda: lv.saved().get("read_mode") == "queue")
    pw.expect(page.locator(seg % "queue")).to_have_attribute("aria-checked", "true")
    pw.expect(page.locator("#minqueue-row")).to_be_visible()
    pw.expect(page.locator("#minqueue-out")).to_have_text("5")
    page.click(seg % "immediate")
    assert eventually(lambda: lv.saved().get("read_mode") == "immediate")
    assert lv.get("read_mode") == "immediate"
    pw.expect(page.locator("#minqueue-row")).to_be_hidden()
    # Keyboard: the arrows move through the options and pick them.
    page.locator(seg % "immediate").focus()
    page.keyboard.press("ArrowRight")
    assert eventually(lambda: lv.saved().get("read_mode") == "queue")
    pw.expect(page.locator(seg % "queue")).to_be_focused()
    page.keyboard.press("ArrowRight")
    assert eventually(lambda: lv.saved().get("read_mode") == "done")
    # Result only toggle sets read_mode=final, gates Reading, and stays usable with AI Summary on.
    pw.expect(page.locator("#resultonly-switch")).to_have_attribute("aria-checked", "false")
    page.click("#resultonly-switch")
    assert eventually(lambda: lv.saved().get("read_mode") == "final")
    pw.expect(page.locator("#resultonly-switch")).to_have_attribute("aria-checked", "true")
    pw.expect(page.locator("#read-row")).to_have_class(re.compile(r"(^|\s)dim(\s|$)"))
    pw.expect(page.locator(seg % "queue")).to_be_disabled()
    page.click("#resultonly-switch")
    assert eventually(lambda: lv.saved().get("read_mode") == "done")
    pw.expect(page.locator("#resultonly-switch")).to_have_attribute("aria-checked", "false")
    pw.expect(page.locator(seg % "queue")).to_be_enabled()
    # A summary mode owns the turn: Reading is gated, while Result only stays enabled so both can combine.
    page.click("#summary-seg [data-value=brief]")
    assert eventually(lambda: lv.get("summaries")["enabled"] is True)
    pw.expect(page.locator("#read-row")).to_have_class(re.compile(r"(^|\s)dim(\s|$)"))
    pw.expect(page.locator(seg % "queue")).to_be_disabled()
    pw.expect(page.locator("#resultonly-switch")).to_be_enabled()
    page.click("#resultonly-switch")
    assert eventually(lambda: lv.saved().get("read_mode") == "final")
    pw.expect(page.locator("#resultonly-switch")).to_have_attribute("aria-checked", "true")
    page.click("#resultonly-switch")
    assert eventually(lambda: lv.saved().get("read_mode") == "done")
    page.click("#summary-seg [data-value=off]")
    assert eventually(lambda: lv.get("summaries")["enabled"] is False)
    pw.expect(page.locator(seg % "queue")).to_be_enabled()
    page.close()


@pytest.mark.parametrize("reload", [True, False])
def test_result_only_off_brings_the_reading_mode_back(live, browser, reload):
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=summary]")
    queue = page.locator("#readmode-seg [data-value=queue]")
    queue.click()
    assert eventually(lambda: lv.saved().get("read_mode") == "queue")
    pw.expect(queue).to_have_attribute("aria-checked", "true")
    page.click("#resultonly-switch")
    assert eventually(lambda: lv.saved().get("read_mode") == "final")
    pw.expect(page.locator("#resultonly-switch")).to_have_attribute("aria-checked", "true")
    if reload:
        page.reload()
        pw.expect(page.locator("#rt-version")).not_to_have_text("\u2013")
        page.click("[data-page=summary]")
        pw.expect(page.locator("#resultonly-switch")).to_have_attribute("aria-checked", "true")
    pw.expect(queue).to_have_attribute("aria-checked", "true")
    page.click("#resultonly-switch")
    assert eventually(lambda: lv.saved().get("read_mode") != "final")
    assert lv.saved().get("read_mode") == "queue"
    page.close()


def test_flush_scope_switches_shows_its_hint_and_survives_a_reload(live, browser):
    # #228: "Flush skips: This session | Everything queued" on the Hotkeys page.
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=hotkeys]")
    seg = "#flushscope-seg [data-value=%s]"
    pw.expect(page.locator("#flushscope-seg")).to_have_attribute("role", "radiogroup")
    pw.expect(page.locator(seg % "session")).to_have_text("This session")
    pw.expect(page.locator(seg % "all")).to_have_text("Everything queued")
    pw.expect(page.locator(seg % "session")).to_have_attribute("aria-checked", "true")  # default
    assert page.locator("#flushscope-hint").count() == 0   # #237: no helper text
    page.click(seg % "all")
    assert eventually(lambda: lv.saved().get("flush_scope") == "all")
    assert lv.get("flush_scope") == "all"
    pw.expect(page.locator(seg % "all")).to_have_attribute("aria-checked", "true")
    page.reload()
    page.click("[data-page=hotkeys]")
    pw.expect(page.locator(seg % "all")).to_have_attribute("aria-checked", "true")
    # Keyboard: the arrows move through the options and pick them.
    page.locator(seg % "all").focus()
    page.keyboard.press("ArrowLeft")
    assert eventually(lambda: lv.saved().get("flush_scope") == "session")
    pw.expect(page.locator(seg % "session")).to_be_focused()
    page.close()


def test_rate_change_is_saved_and_survives_a_restart(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.locator("#rate").fill("275")
    page.locator("#rate").dispatch_event("change")
    assert eventually(lambda: lv.saved().get("rate") == 275)
    assert lv.get("rate") == 275
    page.close()
    lv.close()
    lv = live()
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#rate-out")).to_have_text("275 wpm")
    assert page.locator("#rate").input_value() == "275"
    page.close()


def test_background_sessions_choice_is_saved(live, browser):
    # #195: the background speech policy (Python background_policy).
    lv = live()
    page = open_page(browser, lv.url)
    seg = "#background-seg [data-value=%s]"
    pw.expect(page.locator(seg % "all")).to_have_attribute("aria-checked", "true")  # #202 default
    page.click(seg % "earcon_only")
    pw.expect(page.locator(seg % "earcon_only")).to_have_attribute("aria-checked", "true")
    assert eventually(lambda: lv.saved().get("background_policy") == "earcon_only")
    assert lv.get("background_policy") == "earcon_only"
    page.close()


def test_summary_mode_style_and_prompt(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=summary]")
    page.click("#summary-seg [data-value=brief]")
    assert eventually(lambda: lv.get("summaries")["enabled"] is True)
    assert lv.get("summaries")["style"] == "brief"
    pw.expect(page.locator("#summary-seg [data-value=brief]")).to_have_attribute("aria-checked", "true")
    # The editor shows the built-in brief instruction until it is changed.
    builtin = lv.get("summaries")["default_prompts"]["brief"]
    pw.expect(page.locator("#prompt-text")).to_have_value(builtin)
    page.locator("#prompt-text").fill("Say it in one line.")
    page.locator("#prompt-text").blur()
    assert eventually(lambda: lv.get("summaries")["prompt"] == "Say it in one line.")
    assert eventually(lambda: lv.saved().get("summaries", {}).get("prompts") == {"brief": "Say it in one line."})
    page.click("#prompt-reset")
    assert eventually(lambda: lv.get("summaries")["prompts"] == {})
    # Model picks its command too.
    page.select_option("#model-select", "codex|gpt-5.4-mini")
    assert eventually(lambda: lv.get("summaries")["command"] == "codex")
    assert lv.get("summaries")["model"] == "gpt-5.4-mini"
    page.click("#summary-seg [data-value=off]")
    assert eventually(lambda: lv.get("summaries")["enabled"] is False)
    page.close()


def test_segments_are_a_keyboard_radio_group_with_a_live_status(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=audio]")
    off = page.locator("#audio-seg [data-value=off]")
    off.focus()
    page.keyboard.press("ArrowRight")
    assert eventually(lambda: lv.get("audio_mode") == "duck")
    pw.expect(page.locator("#audio-seg [data-value=duck]")).to_be_focused()
    pw.expect(page.locator("#live")).to_contain_text("saved")
    assert lv.saved()["audio_mode"] == "duck"
    # Duck level is enabled only in duck mode.
    assert page.locator("#duck").is_enabled()
    page.keyboard.press("ArrowRight")
    assert eventually(lambda: lv.get("audio_mode") == "pause")
    pw.expect(page.locator("#duck")).to_be_disabled()
    page.close()


def test_sessions_name_and_audio(live, browser):
    lv = live()
    lv.client.request({"type": "channel_open", "channel": "sess-1234abcd", "label": "repo"})
    page = open_page(browser, lv.url)
    page.click("[data-page=sessions]")
    row = page.locator("#session-rows .sess-row").first
    row.wait_for()
    name = row.locator("input")
    assert name.get_attribute("placeholder") == "repo"
    name.fill("Build")
    name.press("Enter")
    assert eventually(lambda: any(r["label"] == "Build" for r in lv.get("channel_prefs")))
    row = page.locator("#session-rows .sess-row").first
    row.locator("[role=switch]").click()
    assert eventually(lambda: lv.get("channel_prefs")[0]["muted"] is True)
    prefs = json.loads((lv.home / "session_prefs.json").read_text(encoding="utf-8"))
    assert prefs["sess-1234abcd"]["label"] == "Build"
    page.close()


def test_voice_preview_goes_through_the_runtime(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.wait_for_selector("#voice-select option[value=tone]", state="attached")
    page.select_option("#voice-select", "tone")
    assert eventually(lambda: lv.get("voice") == "tone")
    with page.expect_response(lambda r: r.url.endswith("/v1/preview")) as resp:
        page.click("#voice-preview")
    assert resp.value.status == 200
    assert resp.value.json()["voice"] == "tone"
    page.close()


def test_hotkey_capture_with_the_keyboard(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=hotkeys]")
    kbd = page.locator("[data-action=pause] .kbd")
    kbd.focus()
    page.keyboard.press("Enter")
    page.wait_for_selector("[data-action=pause].listen")
    page.keyboard.press("Control+Alt+KeyS")

    def bound():
        b = {x["action"]: x for x in lv.get("hotkeys")["bindings"]}
        return b["pause"]["combo"] == combo("Ctrl+Alt+S")
    assert eventually(bound)
    page.close()


def hotkey_posts(page):
    posts = []
    page.on("request", lambda r: posts.append(r) if r.method == "POST" and r.url.endswith("/v1/hotkeys") else None)
    return posts


def test_leaving_the_hotkeys_page_ends_a_pending_capture(live, browser):
    # #4: an armed chip must not swallow the next Ctrl+V on another page and
    # bind it as a global hotkey.
    lv = live()
    page = open_page(browser, lv.url)
    posts = hotkey_posts(page)
    before = lv.get("hotkeys")["bindings"]
    page.click("[data-page=hotkeys]")
    page.locator("[data-action=pause] .kbd").click()
    page.wait_for_selector("[data-action=pause].listen")
    page.click("[data-page=engines]")
    assert page.locator("[data-action=pause].listen").count() == 0
    page.keyboard.press("Control+KeyV")
    page.wait_for_timeout(500)
    assert posts == []
    assert lv.get("hotkeys")["bindings"] == before
    page.close()


def test_clicking_another_chip_or_the_same_chip_again_still_works_while_capturing(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=hotkeys]")
    page.locator("[data-action=pause] .kbd").click()
    page.wait_for_selector("[data-action=pause].listen")
    page.locator("[data-action=mute] .kbd").click()
    page.wait_for_selector("[data-action=mute].listen")
    assert page.locator("[data-action=pause].listen").count() == 0
    page.locator("[data-action=mute] .kbd").click()
    assert page.locator(".listen").count() == 0
    page.locator("[data-action=mute] .kbd").click()
    page.wait_for_selector("[data-action=mute].listen")
    page.keyboard.press("Control+Alt+KeyS")

    def bound():
        b = {x["action"]: x for x in lv.get("hotkeys")["bindings"]}
        return b["mute"]["combo"] == combo("Ctrl+Alt+S")
    assert eventually(bound)
    page.close()


def test_escape_ends_a_capture_and_changes_nothing(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    posts = hotkey_posts(page)
    before = lv.get("hotkeys")["bindings"]
    page.click("[data-page=hotkeys]")
    page.locator("[data-action=pause] .kbd").click()
    page.wait_for_selector("[data-action=pause].listen")
    page.keyboard.press("Escape")
    assert page.locator("[data-action=pause].listen").count() == 0
    pw.expect(page.locator("#live")).to_have_text("Unchanged.")
    assert posts == []
    assert lv.get("hotkeys")["bindings"] == before
    page.close()


def pause_binding(lv):
    b = next(x for x in lv.get("hotkeys")["bindings"] if x["action"] == "pause")
    return b["key"], sorted(b.get("mods") or [])


def arm_pause(page):
    page.click("[data-page=hotkeys]")
    page.locator("[data-action=pause] .kbd").click()
    page.wait_for_selector("[data-action=pause].listen")


def send_key(page, **init):
    page.locator("[data-action=pause] .kbd").dispatch_event(
        "keydown", {"bubbles": True, "cancelable": True, "ctrlKey": True, "altKey": True, **init})


@pytest.mark.parametrize("init, want", [
    # QWERTZ: the key labelled Z sits where US has Y.
    ({"key": "z", "code": "KeyY", "keyCode": 90}, "z"),
    # AltGr or Option changes the character, never the letter's key code.
    ({"key": "\u00e5", "code": "KeyA", "keyCode": 65}, "a"),
    # No key code (an input method): the position is all there is.
    ({"key": "Process", "code": "KeyS", "keyCode": 229}, "s"),
    # A digit is its key, whatever AltGr types there.
    ({"key": "{", "code": "Digit7", "keyCode": 55}, "7"),
])
def test_a_captured_hotkey_is_the_key_the_layout_names(live, browser, init, want):
    lv = live()
    page = open_page(browser, lv.url)
    arm_pause(page)
    send_key(page, **init)
    assert eventually(lambda: pause_binding(lv) == (want, ["alt", "ctrl"])), pause_binding(lv)
    page.close()


@pytest.mark.parametrize("press, want", [
    ("Period", "period"), ("BracketLeft", "leftbracket"), ("BracketRight", "rightbracket")])
def test_shift_chords_on_the_period_and_the_brackets_can_be_captured(live, browser, press, want):
    lv = live()
    page = open_page(browser, lv.url)
    arm_pause(page)
    page.keyboard.press("Control+Alt+Shift+" + press)
    assert eventually(lambda: pause_binding(lv) == (want, ["alt", "ctrl", "shift"])), pause_binding(lv)
    page.close()


FIREFOX = "Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:140.0) Gecko/20100101 Firefox/140.0"


def refused_key(page, name):
    pw.expect(page.locator("#toast")).to_contain_text(f'Key "{name}" is not supported')
    assert page.locator(".listen").count() == 0


@pytest.mark.parametrize("init", [
    # Norwegian: these keys are VK 0xDD and 0xBA. Firefox reports the US code
    # of the position for a key that types no ASCII character.
    {"key": "\u00e5", "code": "BracketLeft", "keyCode": 219},
    {"key": "Dead", "code": "BracketRight", "keyCode": 221},
])
@pytest.mark.skipif(MAC, reason="on macOS the brackets go by position")
def test_a_key_code_firefox_guessed_is_refused_not_bound_to_another_key(live, browser, init):
    lv = live()
    page = browser.new_page(user_agent=FIREFOX)
    page.goto(lv.url)
    pw.expect(page.locator("#rt-version")).not_to_have_text("\u2013")
    before = pause_binding(lv)
    arm_pause(page)
    send_key(page, **init)
    refused_key(page, init["key"])
    assert pause_binding(lv) == before
    # What Firefox does report by character still works.
    arm_pause(page)
    send_key(page, key="{", code="BracketLeft", keyCode=219, shiftKey=True)
    assert eventually(lambda: pause_binding(lv) == ("leftbracket", ["alt", "ctrl", "shift"])), pause_binding(lv)
    page.close()


@pytest.mark.parametrize("init", [
    {"key": ".", "code": "NumpadDecimal", "keyCode": 110},
    {"key": "7", "code": "Numpad7", "keyCode": 103},
])
def test_a_number_pad_character_is_refused_not_bound_to_the_main_key(live, browser, init):
    lv = live()
    page = open_page(browser, lv.url)
    before = pause_binding(lv)
    arm_pause(page)
    send_key(page, **init)
    refused_key(page, init["key"])
    assert pause_binding(lv) == before
    page.close()


@pytest.mark.parametrize("init, want", [
    ({"key": "\u00e5", "code": "KeyA", "keyCode": 65}, "a"),
    ({"key": "\u00fc", "code": "BracketLeft", "keyCode": 186}, "leftbracket"),
    # Dvorak: the period sits where US has E, and the runtime registers the
    # US period position, so this key cannot be bound.
    ({"key": ".", "code": "KeyE", "keyCode": 190}, None),
])
def test_the_macos_page_takes_letters_by_layout_and_punctuation_by_position(live, browser, init, want):
    lv = live()
    page = browser.new_page()

    def as_macos(route):
        r = route.fetch()
        body, n = re.subn(r'"os":\s*"\w+"', '"os":"macos"', r.text())
        assert n == 1
        route.fulfill(response=r, body=body)
    page.route(lambda u: "token=" in u, as_macos)
    page.goto(lv.url)
    pw.expect(page.locator("#rt-version")).not_to_have_text("\u2013")
    page.unroute_all()   # else every request waits for this thread, which sleeps below
    before = pause_binding(lv)
    arm_pause(page)
    send_key(page, **init)
    if want is None:
        refused_key(page, init["key"])
        assert pause_binding(lv) == before
    else:
        assert eventually(lambda: pause_binding(lv) == (want, ["alt", "ctrl"])), pause_binding(lv)
    page.close()


@pytest.mark.parametrize("press", ["Tab", "Shift+Tab"])
def test_tab_leaves_a_pending_capture_and_moves_on(live, browser, press):
    lv = live()
    page = open_page(browser, lv.url)
    posts = hotkey_posts(page)
    arm_pause(page)
    kbd = page.locator("[data-action=pause] .kbd")
    pw.expect(kbd).to_be_focused()
    page.keyboard.press(press)
    assert page.locator(".listen").count() == 0
    pw.expect(kbd).not_to_be_focused()
    assert page.evaluate("document.activeElement !== document.body")
    page.wait_for_timeout(200)
    pw.expect(page.locator("#toast")).not_to_have_class(re.compile("error"))
    assert posts == []
    page.close()


def test_a_slider_label_holds_while_the_slider_is_dragged(live, browser):
    # #86: the 3 s poll must not rewrite the label of a slider that has focus.
    lv = live()
    page = open_page(browser, lv.url)
    page.locator("#rate").focus()
    # An input event only, no change: the thumb is still held and nothing is saved.
    page.locator("#rate").evaluate("e => { e.value = '300'; e.dispatchEvent(new Event('input', {bubbles: true})); }")
    pw.expect(page.locator("#rate-out")).to_have_text("300 wpm")
    page.evaluate("refresh()")
    page.wait_for_timeout(300)
    assert page.locator("#rate-out").text_content() == "300 wpm"
    page.close()


def test_the_page_you_left_on_is_remembered_including_engines(live, browser):
    # #87: Engines is off until the first render, so the stored page used to be
    # replaced by "speech" at startup.
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=engines]")
    pw.expect(page.locator("#h-engines")).to_be_visible()
    page.reload()
    pw.expect(page.locator("#rt-version")).not_to_have_text("–")
    pw.expect(page.locator("#h-engines")).to_be_visible()
    assert page.locator("[data-page=engines]").get_attribute("aria-current") == "page"
    assert page.evaluate("localStorage.getItem('sonara-page')") == "engines"
    page.close()


def test_a_page_picked_before_engines_appear_is_not_taken_back(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=engines]")
    page.reload()
    page.click("[data-page=audio]")
    page.wait_for_timeout(500)
    assert page.locator("[data-page=audio]").get_attribute("aria-current") == "page"
    assert page.evaluate("localStorage.getItem('sonara-page')") == "audio"
    page.close()


def test_a_chord_another_action_uses_moves_to_the_new_one(live, browser):
    # #43: one chord, one action. The runtime refuses a second binding of a
    # chord, so the page unbinds the other action once the user agrees.
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=hotkeys]")
    page.once("dialog", lambda d: d.accept())
    page.locator("[data-action=pause] .kbd").focus()
    page.keyboard.press("Enter")
    page.wait_for_selector("[data-action=pause].listen")
    page.keyboard.press("Control+Alt+KeyM")

    def moved():
        b = {x["action"]: x for x in lv.get("hotkeys")["bindings"]}
        return b["pause"]["combo"] == combo("Ctrl+Alt+M") and b["mute"]["combo"] is None
    assert eventually(moved)
    page.close()


def test_agent_sections_explain_themselves_without_an_agent(live, browser):
    lv = live(extensions=("system",))
    page = open_page(browser, lv.url)
    page.click("[data-page=summary]")
    assert page.locator("#summary .notice.agent-off").is_visible()
    assert page.locator("#summary-seg [data-value=brief]").is_disabled()
    page.click("[data-page=sessions]")
    assert page.locator("#sessions-off").is_visible()
    page.close()


def test_offline_banner_when_the_runtime_exits(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    lv.rt.close()
    page.wait_for_selector("#offline-banner", state="visible", timeout=8000)
    # A restarted runtime has another port and token: this tab cannot come
    # back, so the banner says how to open the page again.
    pw.expect(page.locator("#offline-banner")).to_contain_text("/sonara:settings")
    pw.expect(page.locator("#offline-banner")).not_to_contain_text("reconnects")
    page.close()


def test_a_saved_voice_the_engine_lacks_is_shown(live, browser, tmp_path):
    """A migrated voice that cannot apply yet (a Kokoro voice under another
    engine) is named on the page, so the user sees it was kept."""
    home = tmp_path / "home"
    home.mkdir()
    (home / "config.json").write_text(json.dumps({"voice": "af_sarah"}), encoding="utf-8")
    lv = live()
    page = open_page(browser, lv.url)
    note = page.locator("#voice-saved")
    pw.expect(note).to_be_visible()
    pw.expect(note).to_contain_text("af_sarah")
    page.close()


def test_no_saved_voice_note_when_the_voice_applies(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#voice-saved")).to_be_hidden()
    page.close()


def test_the_audio_page_shows_the_custom_chimes_folder(live, browser):
    # #209: <home>/earcons/<kind>.wav replaces a built-in chime.
    lv = live()
    folder = lv.home / "earcons"
    page = open_page(browser, lv.url)
    page.click("[data-page=audio]")
    pw.expect(page.locator("#earcons-folder")).to_have_text(str(folder))
    pw.expect(page.locator("#earcons-custom")).to_contain_text("None yet")
    page.close()
    pcm = b"".join((8000 if i % 16 < 8 else -8000).to_bytes(2, "little", signed=True) for i in range(800))
    fmt = (1).to_bytes(2, "little") + (1).to_bytes(2, "little") + (8000).to_bytes(4, "little") \
        + (16000).to_bytes(4, "little") + (2).to_bytes(2, "little") + (16).to_bytes(2, "little")
    body = b"WAVEfmt " + len(fmt).to_bytes(4, "little") + fmt + b"data" + len(pcm).to_bytes(4, "little") + pcm
    (folder / "turn_done.wav").write_bytes(b"RIFF" + len(body).to_bytes(4, "little") + body)
    page = open_page(browser, lv.url)
    page.click("[data-page=audio]")
    pw.expect(page.locator("#earcons-custom")).to_contain_text("Your own: turn_done")
    page.close()


# ---- the redesign (#237) ---------------------------------------------------


def test_a_closed_session_is_listed_under_earlier_and_can_be_forgotten(live, browser):
    lv = live()
    lv.client.request({"type": "channel_open", "channel": "sess-open0001", "label": "here"})
    lv.client.request({"type": "channel_open", "channel": "sess-gone0002", "label": "gone"})
    r = lv.client.request({"type": "set", "key": "channel_prefs", "value": {"channel": "sess-gone0002", "label": "Old"}})
    assert r["ok"], r
    lv.client.request({"type": "channel_close", "channel": "sess-gone0002"})
    assert eventually(lambda: any(not x["open"] and x["channel"] == "sess-gone0002" for x in lv.get("channel_prefs")))
    page = open_page(browser, lv.url)
    page.click("[data-page=sessions]")
    pw.expect(page.locator("#session-rows .sess-row")).to_have_count(1)
    pw.expect(page.locator("#session-rows .sess-row .tag")).to_have_text(re.compile("Open|Reading"))
    older = page.locator("#sessions-older")
    pw.expect(older).to_be_visible()
    pw.expect(page.locator("#sessions-older-sum")).to_have_text("Earlier (1)")
    page.click("#sessions-older-sum")
    row = page.locator("#session-rows-older .sess-row")
    pw.expect(row).to_have_count(1)
    pw.expect(row.locator("input")).to_have_value("Old")
    pw.expect(row.locator(".tag")).to_have_text("Closed")
    # Open sessions have no Forget; a closed one does.
    assert page.locator("#session-rows .session-forget").count() == 0
    row.locator("button.session-forget").click()
    assert eventually(lambda: not any(x["channel"] == "sess-gone0002" for x in lv.get("channel_prefs")))
    pw.expect(older).to_be_hidden()
    pw.expect(page.locator("#live")).to_contain_text("Old forgotten")
    page.close()


def test_saves_show_a_toast_and_the_sidebar_says_what_reads(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    pw.expect(page.locator("#now-text")).to_have_text("Reading with fake")
    pw.expect(page.locator("#toast")).not_to_have_class(re.compile(r"\bon\b"))
    page.click("#background-seg [data-value=earcon_only]")
    pw.expect(page.locator("#toast")).to_have_class(re.compile(r"\bon\b"))
    pw.expect(page.locator("#toast-text")).to_contain_text("saved")
    # The toast is visual: the live region announces it once.
    pw.expect(page.locator("#toast")).to_have_attribute("aria-hidden", "true")
    page.close()


def test_no_helper_text_and_no_theme_switch(live, browser):
    # #237: labels, live statuses, errors and required markers only.
    lv = live()
    page = open_page(browser, lv.url)
    for gone in (".hint", ".pref-copy .hint", "#theme-toggle", "#readmode-hint", "#summary-mode-hint",
                 "#audio-mode-hint", "#voice-hint", "#rate-hint", "#timeout-hint", "#settle-hint",
                 "#debuglog-hint", ".brand", "[data-page=advanced]"):
        assert page.locator(gone).count() == 0, gone
    page.close()


def test_the_page_uses_its_own_fonts(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    # A family with no face would load nothing; the inline faces load.
    assert page.evaluate("document.fonts.load('14px Geist').then(f => f.length)") >= 1
    assert page.evaluate("document.fonts.load('12px \"Geist Mono\"').then(f => f.length)") >= 1
    family = page.evaluate("getComputedStyle(document.body).fontFamily")
    assert family.startswith('Geist') or family.startswith('"Geist"'), family
    page.close()


def test_ranges_and_defaults_come_from_the_schema_before_get_answers(live, browser):
    # #257: the markup carries no min, max or value; the page fills them in
    # from config::SCHEMA, so the rate slider starts at 250 (not 200) even
    # while `get` has not answered yet.
    lv = live()
    page = browser.new_page()
    page.route("**/v1/**", lambda route: None)  # stall every call: no `get` arrives
    page.goto(lv.url)
    rate = page.locator("#rate")
    pw.expect(rate).to_have_value("250")
    pw.expect(rate).to_have_attribute("min", "100")
    pw.expect(rate).to_have_attribute("max", "400")
    pw.expect(page.locator("#rate-out")).to_have_text("250 wpm")
    pw.expect(page.locator("#volume")).to_have_value("100")
    pw.expect(page.locator("#duck")).to_have_value("30")
    pw.expect(page.locator("#duck-out")).to_have_text("30 %")
    pw.expect(page.locator("#minqueue-out")).to_have_text("5")
    page.unroute("**/v1/**")
    page.close()


def test_the_section_hotkeys_are_listed_and_can_be_rebound(live, browser):
    # #283, #307, #309: Ctrl+Alt+Up/Down move one section (questions included).
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=hotkeys]")
    for action, name, key in [("restart", "Back / hold: from the start", "Up"),
                              ("flush", "Next / hold: flush", "Down")]:
        row = page.locator(f"[data-action={action}]")
        pw.expect(row.locator(".n")).to_have_text(name)
        pw.expect(row.locator(".kbd")).to_have_attribute(
            "aria-label", f"{name}: {combo('Ctrl+Alt+' + key)}. Press to change.")
    for action, chord, chord_label in [("previous_question", "Control+Alt+KeyJ", combo("Ctrl+Alt+J")),
                                       ("next_question", "Control+Alt+KeyK", combo("Ctrl+Alt+K"))]:
        page.locator(f"[data-action={action}] .kbd").focus()
        page.keyboard.press("Enter")
        page.wait_for_selector(f"[data-action={action}].listen")
        page.keyboard.press(chord)

        def bound(action=action, label=chord_label):
            b = {x["action"]: x for x in lv.get("hotkeys")["bindings"]}
            return b[action]["combo"] == label
        assert eventually(bound)
    page.close()


def test_modifier_names_follow_the_runtime_platform(live, browser):
    # macOS: Alt is Option and Win is Cmd on the keycaps, and Ctrl+Option
    # (VoiceOver's modifier) gets a note; Windows keeps Ctrl+Alt.
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=hotkeys]")
    caps = page.locator("[data-action=restart] .kbd i").all_text_contents()
    assert caps == ["Ctrl", "Option" if MAC else "Alt", "Up"], caps
    if MAC:
        pw.expect(page.locator("#voiceover-note")).to_be_visible()
    else:
        pw.expect(page.locator("#voiceover-note")).to_be_hidden()
    page.close()


def test_duck_is_locked_with_a_note_where_the_platform_cannot_duck(live, browser):
    # macOS has no per-app volume: Duck is greyed out and a note says it
    # pauses media instead; Off and Pause still work.
    lv = live(world={"no_duck": True})
    page = open_page(browser, lv.url)
    page.click("[data-page=audio]")
    pw.expect(page.locator("#audio-seg [data-value=duck]")).to_be_disabled()
    pw.expect(page.locator("#duck-unavailable")).to_be_visible()
    page.click("#audio-seg [data-value=off]")
    assert eventually(lambda: lv.saved().get("audio_mode") == "off")
    page.click("#audio-seg [data-value=pause]")
    assert eventually(lambda: lv.saved().get("audio_mode") == "pause")
    page.close()


def test_duck_is_open_where_the_platform_can_duck(live, browser):
    lv = live()
    page = open_page(browser, lv.url)
    page.click("[data-page=audio]")
    pw.expect(page.locator("#audio-seg [data-value=duck]")).to_be_enabled()
    pw.expect(page.locator("#duck-unavailable")).to_be_hidden()
    page.close()
