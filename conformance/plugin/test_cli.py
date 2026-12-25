"""sonara (#202): the plugin's settings, doctor, start, stop and
uninstall commands, against temporary homes and the fake engine."""
from __future__ import annotations

import json
import os
import re
import signal
import subprocess
import sys
import time
import urllib.request

import pytest

import plugin_harness as ph


@pytest.fixture
def cli(box, exes):
    def run(*args, timeout=60.0):
        return box.cli(exes / ph.CLI, *args, timeout=timeout)
    return run


def test_settings_starts_the_runtime_and_prints_the_page_with_its_token(box, cli):
    p = cli("settings")
    assert p.returncode == 0, p.stdout + p.stderr
    m = re.search(r"(http://127\.0\.0\.1:\d+/settings\?token=[0-9a-f]+)", p.stdout)
    assert m, p.stdout
    info = box.runtime_info()
    assert info and f":{info['http_port']}/" in m.group(1)
    assert info["token"] in m.group(1)
    with urllib.request.urlopen(m.group(1), timeout=10) as r:
        assert r.status == 200
        assert "Sonara" in r.read().decode("utf-8")


def test_doctor_reports_rows_and_never_fails_on_information(box, cli):
    p = cli("doctor")
    assert p.returncode == 0, p.stdout + p.stderr
    rows = p.stdout.splitlines()
    assert all(re.match(r"\[( OK |INFO|WARN|FAIL)\] ", r) for r in rows), rows
    text = p.stdout
    assert f"[INFO] version: sonara {ph.VERSION}" in text
    assert f"[INFO] home: {box.home}" in text
    assert re.search(r"\[ OK \] runtime: started now, version " + re.escape(ph.VERSION), text)
    assert "[ OK ] engine: fake, ready" in text
    assert "250 words per minute" in text, "the product default rate"
    # The product default audio mode (pause), and the default hotkeys: on
    # macOS the scriptable players and the Now Playing app, and Ctrl+Option.
    if ph.WINDOWS:
        assert "[INFO] audio: media apps are paused" in text
        assert re.search(r"\[ OK \] hotkeys: Ctrl\+Alt\+Up restart", text)
    else:
        assert "[INFO] audio: Music, Spotify and the Now Playing app" in text
        assert "now playing:" in text
        assert re.search(r"\[ OK \] hotkeys: Ctrl\+Option\+Up restart", text)
        assert "VoiceOver" in text
    assert "[ OK ] hooks:" in text, "run from the plugin (CLAUDE_PLUGIN_ROOT)"
    assert f"[WARN] {ph.ORT}" in text or f"[ OK ] {ph.ORT}" in text
    assert "[FAIL]" not in text


@pytest.mark.skipif(not ph.WINDOWS, reason="the Python Sonara was Windows only")
def test_doctor_warns_about_the_python_sonara_left_behind(box, cli):
    (box.profile / ".sonara" / "app").mkdir(parents=True)
    p = cli("doctor")
    assert p.returncode == 0
    assert "[WARN] python sonara:" in p.stdout


def test_stop_keeps_sonara_off_and_start_brings_it_back(box, cli):
    assert cli("start").returncode == 0
    pid = box.runtime_info()["pid"]
    p = cli("stop")
    assert p.returncode == 0, p.stdout + p.stderr
    assert f"Sonara stopped (pid {pid})" in p.stdout
    assert (box.home / "stopped").is_file()
    assert box.runtime_info() is None, "the runtime exited and removed runtime.json"
    p = cli("doctor")
    assert p.returncode == 0
    assert "[WARN] runtime: stopped; run /sonara:start" in p.stdout
    p = cli("start")
    assert p.returncode == 0
    assert "started" in p.stdout
    assert not (box.home / "stopped").exists()
    p = cli("start")
    assert "already running" in p.stdout


def test_stop_reports_a_runtime_that_runs_but_does_not_answer(box, cli):
    # "Sonara was not running" was wrong, and uninstall then removed the
    # files under a runtime that stayed up.
    assert cli("start").returncode == 0
    info = box.runtime_info()
    path = box.home / "runtime.json"
    unreachable = int(ph.closed_port_url().rsplit(":", 1)[1])
    path.write_text(json.dumps({**info, "port": unreachable}), encoding="utf-8")
    p = cli("stop")
    assert p.returncode == 1, p.stdout + p.stderr
    assert f"pid {info['pid']}" in p.stderr
    p = cli("uninstall", "--keep", "none")
    assert p.returncode == 1
    assert "nothing was removed" in p.stderr
    path.write_text(json.dumps(info), encoding="utf-8")
    p = cli("stop")
    assert p.returncode == 0, p.stdout + p.stderr
    assert box.runtime_info() is None


def test_start_tries_again_when_an_old_runtime_still_held_the_home(box, exes, cli):
    # A runtime that is ending holds the instance lock a moment after it
    # stopped answering: the new one exits with code 3 and must be started
    # again. Here the old one holds the home and cannot be found.
    assert cli("start").returncode == 0
    old = box.runtime_info()["pid"]
    (box.home / "runtime.json").unlink()
    p = subprocess.Popen([str(exes / ph.CLI), "start"], stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, text=True, env=box.env, **ph.NO_WINDOW)
    time.sleep(2)
    assert p.poll() is None, "it waits for the home"
    os.kill(old, signal.SIGTERM if ph.WINDOWS else signal.SIGKILL)
    out, err = p.communicate(timeout=60)
    assert p.returncode == 0, out + err
    assert "started" in out
    assert box.runtime_info()["pid"] != old


def test_engines_commands_leave_a_stopped_sonara_off(box, cli):
    box.home.mkdir(parents=True)
    (box.home / "stopped").write_bytes(b"")
    p = cli("engines", "list")
    assert p.returncode == 1, p.stdout + p.stderr
    assert "Sonara is stopped; run /sonara:start" in p.stderr
    # Said before a key is asked for: here there is none to read.
    p = cli("engines", "key", "some-engine")
    assert p.returncode == 1, p.stdout + p.stderr
    assert "Sonara is stopped; run /sonara:start" in p.stderr
    argv = json.dumps([sys.executable, "-c", "pass"])
    p = cli("engines", "add", "say", "--kind", "command", "--option", f"argv={argv}")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "reads it when it starts" in p.stdout
    stored = json.loads((box.home / "engines.json").read_text(encoding="utf-8"))
    assert [e["id"] for e in stored["engines"]] == ["say"]
    assert (box.home / "stopped").is_file()
    assert box.runtime_info() is None, "nothing was started"


def test_uninstall_removes_all_but_the_keep_list_and_stays_off(box, cli, exes):
    box.install(exes, ph.VERSION)
    assert cli("start").returncode == 0
    for f in ("config.json", "keymap.json"):
        (box.home / f).write_text("{}", encoding="utf-8")
    (box.home / "models" / "kokoro").mkdir(parents=True)
    (box.home / "logs").mkdir(exist_ok=True)
    p = cli("uninstall", "--keep", "settings")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "Stopped Sonara" in p.stdout
    assert f"Removed {box.root}" in p.stdout
    assert f"Kept {box.home / 'config.json'}" in p.stdout
    assert not box.root.exists()
    assert not (box.home / "models").exists() and not (box.home / "logs").exists()
    assert (box.home / "config.json").is_file() and (box.home / "keymap.json").is_file()
    assert (box.home / "stopped").is_file(), "the hooks stay quiet until /sonara:start"
    assert "/plugin uninstall sonara@sonara" in p.stdout


def test_uninstall_refuses_an_unknown_keep_item(cli):
    p = cli("uninstall", "--keep", "everything")
    assert p.returncode == 2
    assert "unknown --keep item" in p.stderr


def test_engines_add_command_writes_engines_json_and_the_runtime_reloads(box, cli):
    """A program is never sent over the protocol (sonarad refuses it): the
    CLI writes engines.json as the user, then asks for engine_reload."""
    argv = [sys.executable, "-c", "pass", "a & b | c > d %PATH%"]
    p = cli("engines", "add", "say", "--kind", "command", "--option", f"argv={json.dumps(argv)}")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "Added say: it runs on this PC" in p.stdout
    stored = json.loads((box.home / "engines.json").read_text(encoding="utf-8"))
    assert stored["engines"][0]["options"]["argv"] == argv, "stored literally"
    p = cli("engines", "list")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "say (" in p.stdout and "runs on this PC" in p.stdout
    p = cli("engines", "add", "say", "--kind", "command", "--option", f"argv={json.dumps(argv)}")
    assert p.returncode == 1 and "exists; add --replace" in p.stderr
    # An entry the runtime cannot use is taken out of the file again.
    bad = [sys.executable, "{in}"]
    p = cli("engines", "add", "bad", "--kind", "command", "--option", f"argv={json.dumps(bad)}")
    assert p.returncode == 1, p.stdout
    assert "needs option input 'file'" in p.stderr
    stored = json.loads((box.home / "engines.json").read_text(encoding="utf-8"))
    assert [e["id"] for e in stored["engines"]] == ["say"]
    p = cli("engines", "remove", "say")
    assert p.returncode == 0, p.stdout + p.stderr
