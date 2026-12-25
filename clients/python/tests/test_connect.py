"""Unit tests against the fake runtime: the connect algorithm, request
shapes, subscriptions and the extension namespaces."""
from __future__ import annotations

import json
import os
import socket
import subprocess
import sys
import threading
import time
from typing import Optional, get_type_hints

import pytest
from conftest import wait_until

import sonara_client
from sonara_client import SonaraError, connect
from sonara_client.discovery import OWNER_CHECK, pid_alive, port_holder, resolve_home, start_runtime


def _open(home, **kw):
    kw.setdefault("autostart", False)
    return connect("unit", home=str(home), **kw)


def _sent(fake, skip=1):
    return [{k: v for k, v in r.items() if k != "id"} for r in fake.requests()[skip:]]


def test_uses_a_running_compatible_instance_and_greets_it(home, fake):
    f = fake()
    with _open(home, require=["core"], extensions=["channels"], client_version="2.1", keep_alive=True) as c:
        assert c.runtime["pid"] == f.pid
        assert c.info["version"] == "9.9.9"
    hello = f.requests()[0]
    assert hello["type"] == "hello"
    assert hello["token"] == "t0k3n"
    assert hello["client"] == {"name": "unit", "version": "2.1"}
    assert hello["protocol"] == {"major": 1, "minor": 0}
    assert hello["require"] == ["core"]
    assert hello["extensions"] == ["channels"]
    assert hello["keep_alive"] is True
    assert "takeover" not in hello


def test_default_client_version_is_the_package_version(home, fake):
    f = fake()
    _open(home).close()
    assert f.requests()[0]["client"]["version"] == sonara_client.__version__


def test_not_running_without_runtime_json_or_a_runtime_to_start(home, monkeypatch):
    monkeypatch.delenv("SONARA_RUNTIME", raising=False)
    with pytest.raises(SonaraError) as e:
        connect("unit", home=str(home))
    assert e.value.code == "E_NOT_RUNNING"


def test_a_stale_runtime_json_is_ignored(home):
    (home / "runtime.json").write_text(json.dumps({"pid": 2 ** 30, "port": 1, "token": "x"}), encoding="utf-8")
    with pytest.raises(SonaraError) as e:
        connect("unit", home=str(home), runtime_path="x.exe", autostart=False)
    assert e.value.code == "E_NOT_RUNNING"


def test_needs_a_client_name(home):
    with pytest.raises(SonaraError) as e:
        connect("", home=str(home))
    assert e.value.code == "E_BAD_REQUEST"


def test_incompatible_without_takeover_when_nothing_could_replace_it(home, fake, monkeypatch):
    monkeypatch.delenv("SONARA_RUNTIME", raising=False)
    f = fake(hello_error="E_UNSUPPORTED")
    with pytest.raises(SonaraError) as e:
        connect("unit", home=str(home))
    assert e.value.code == "E_INCOMPATIBLE"
    assert not any(r.get("takeover") for r in f.requests())
    assert pid_alive(f.pid)


def test_another_protocol_major_in_the_reply_is_incompatible(home, fake):
    fake(protocol_major=2)
    with pytest.raises(SonaraError) as e:
        _open(home)
    assert e.value.code == "E_INCOMPATIBLE"


def test_a_required_capability_missing_from_the_reply_is_incompatible(home, fake):
    fake()
    with pytest.raises(SonaraError) as e:
        _open(home, require=["channels"])
    assert e.value.code == "E_INCOMPATIBLE"


def test_takes_over_an_idle_incompatible_instance_then_starts_the_bundled_one(home, fake):
    f = fake(hello_error="E_INCOMPATIBLE")
    # The bundled runtime cannot start here, which shows the order: the
    # takeover ran first (the fake exited), then the start was attempted.
    with pytest.raises(SonaraError) as e:
        connect("unit", home=str(home), runtime_path=str(home / "no-such-sonarad.exe"))
    assert e.value.code == "E_START_FAILED"
    takeovers = [r for r in f.requests() if r.get("takeover")]
    assert len(takeovers) == 1 and takeovers[0]["token"] == "t0k3n"
    assert wait_until(lambda: not pid_alive(f.pid), 5)


def test_retries_the_takeover_while_busy(home, fake):
    f = fake(hello_error="E_UNSUPPORTED", busy_takeovers=2)
    with pytest.raises(SonaraError) as e:
        connect("unit", home=str(home), runtime_path=str(home / "none.exe"), takeover_retry=0.02)
    assert e.value.code == "E_START_FAILED"
    assert len([r for r in f.requests() if r.get("takeover")]) == 3


def test_gives_up_when_the_instance_stays_busy(home, fake):
    f = fake(hello_error="E_UNSUPPORTED", busy_takeovers=-1)
    t0 = time.monotonic()
    with pytest.raises(SonaraError) as e:
        connect("unit", home=str(home), runtime_path=str(home / "none.exe"),
                takeover_timeout=0.4, takeover_retry=0.05)
    assert e.value.code == "E_INCOMPATIBLE"
    assert time.monotonic() - t0 >= 0.4
    assert pid_alive(f.pid), "a busy instance is never stopped"


# A stand-in for a sonarad that exits at once: on Windows cmd.exe, which
# ignores the leading "--home <home>" and runs what follows /c; elsewhere a
# shell script (it ignores its arguments) running ``sh``.
CMD = os.environ.get("ComSpec", "cmd.exe")


def stand_in(home, win_args, sh):
    """(runtime_path, runtime_args) of a runtime that runs ``sh`` and exits."""
    if os.name == "nt":
        return CMD, win_args
    script = home / "stand-in.sh"
    script.write_text(f"#!/bin/sh\n{sh}\n", encoding="utf-8")
    script.chmod(0o755)
    return str(script), []


def test_uses_the_other_clients_runtime_when_the_started_one_exits_3(home, fake):
    f = fake()
    exe, args = stand_in(home, ["/d", "/c", "exit 3"], "exit 3")
    info = start_runtime(exe, str(home), args, 5.0)
    assert info["pid"] == f.pid


def test_start_failed_when_the_started_runtime_exits_with_another_code(home):
    exe, args = stand_in(home, ["/d", "/c", "exit 1"], "exit 1")
    with pytest.raises(SonaraError) as e:
        connect("unit", home=str(home), runtime_path=exe, runtime_args=args)
    assert e.value.code == "E_START_FAILED"


def test_start_failed_when_no_runtime_json_appears_in_time(home):
    exe, args = stand_in(home, ["/d", "/c", "ping -n 3 127.0.0.1 >nul"], "sleep 3")
    with pytest.raises(SonaraError) as e:
        connect(
            "unit",
            home=str(home),
            runtime_path=exe,
            runtime_args=args,
            start_timeout=0.3,
        )
    assert e.value.code == "E_START_FAILED"


def test_a_wrong_token_is_e_auth(home, fake):
    fake()
    info = json.loads((home / "runtime.json").read_text(encoding="utf-8"))
    (home / "runtime.json").write_text(json.dumps({**info, "token": "wrong"}), encoding="utf-8")
    with pytest.raises(SonaraError) as e:
        _open(home)
    assert e.value.code == "E_AUTH"


def test_core_api_sends_protocol_messages(home, fake):
    f = fake()
    with _open(home) as c:
        assert c.speak("Hello.", mode="replace", interrupt=True, label="build") == 1
        assert c.speak("Again.") == 2
        c.control("pause")
        assert c.set("volume", 40) == 40
        assert c.get("volume") == 40
        assert c.voices("fake")[0]["id"] == "fake-1"
    assert _sent(f) == [
        {"type": "speak", "text": "Hello.", "mode": "replace", "interrupt": True, "label": "build"},
        {"type": "speak", "text": "Again."},
        {"type": "control", "action": "pause"},
        {"type": "set", "key": "volume", "value": 40},
        {"type": "get", "key": "volume"},
        {"type": "voices", "engine": "fake"},
    ]


def test_errors_carry_the_runtime_code(home, fake):
    fake()
    with _open(home) as c, pytest.raises(SonaraError) as e:
        c.request("fail_me", {"code": "E_NOT_FOUND"})
    assert e.value.code == "E_NOT_FOUND"


def test_a_dropped_connection_is_e_closed(home, fake):
    fake()
    c = _open(home)
    with pytest.raises(SonaraError) as e:
        c.request("close_me")
    assert e.value.code == "E_CLOSED"
    assert c.closed
    with pytest.raises(SonaraError) as e:
        c.speak("late")
    assert e.value.code == "E_CLOSED"


def test_a_slow_engine_test_or_refresh_outlasts_the_request_timeout(home, fake):
    # engine_test and a provider refresh may take up to the profile's
    # timeout_ms (60 s for Gemini): the client's 10 s bound must not close it.
    fake(delays={"engine_test": 0.6, "voices": 0.6, "engine_models": 0.6})
    with _open(home, timeout=0.3) as c:
        assert c.engines.test("slow")["echoed"] == "engine_test"
        assert c.voices("slow", refresh=True)[0]["id"] == "fake-1"
        assert c.engines.voices("slow", refresh=True)[0]["id"] == "fake-1"
        assert c.engines.models("slow", refresh=True)["echoed"] == "engine_models"
        assert c.engines.models(profile={"kind": "gemini"})["echoed"] == "engine_models"
        # Without refresh too: the runtime asks the provider itself when its
        # list is missing or older than 10 minutes.
        assert c.voices("slow")[0]["id"] == "fake-1"
        assert c.engines.models("slow")["echoed"] == "engine_models"
        assert not c.closed
        assert c.speak("still open") == 1


def test_a_per_call_timeout_bounds_one_request(home, fake):
    fake(delays={"engine_test": 0.6})
    c = _open(home)
    with pytest.raises(SonaraError) as e:
        c.request("engine_test", {"engine": "slow"}, timeout=0.2)
    assert e.value.code == "E_CLOSED"
    assert c.closed


def test_a_line_over_one_mib_is_refused_and_the_connection_stays_open(home, fake):
    f = fake()
    with _open(home) as c:
        # The runtime would answer "line too long" and close the connection.
        with pytest.raises(SonaraError) as e:
            c.speak("€" * 400_000)
        assert e.value.code == "E_BAD_REQUEST"
        assert not c.closed
        assert c.speak("short") == 1
    assert [r["type"] for r in f.requests()] == ["hello", "speak"]


def test_subscribe_opens_its_own_connection_and_iterates_events(home, fake):
    f = fake()
    with _open(home) as c:
        with c.subscribe(["state", "items"]) as sub:
            first = next(iter(sub))
            assert first["event"] == "state" and first["seq"] == 1
            assert sub.read(timeout=5) == {"event": "item", "item_id": 1, "phase": "started"}
            assert sub.read(timeout=0.1) is None
    reqs = f.requests()
    assert [r["type"] for r in reqs].count("hello") == 2
    assert next(r for r in reqs if r["type"] == "subscribe")["events"] == ["state", "items"]


def test_extension_namespaces_send_their_message_types(home, fake):
    f = fake()
    with _open(home) as c:
        c.channels.open("tab-1", label="Tab 1", host_tab="t1", policy="latest")
        c.channels.focus("tab-1")
        assert c.channels.speak("tab-1", "Hi.", mode="replace") == 1
        c.channels.control("tab-1", "pause")
        c.channels.next_channel()
        c.channels.flush()
        c.channels.back()
        c.channels.close("tab-1")
        c.agent.turn_start("tab-1", 3, t=12)
        c.agent.stream("tab-1", 3, "Hel", 0, False, t=12)
        c.agent.turn_end("tab-1", 3)
        c.agent.ask("tab-1", "permission", "Run it?", ["yes", "no"])
        c.agent.earcon("turn_done")
        c.agent.ask("tab-1", "question", "Red?", ["yes"], set_index=0, set_size=2)
        c.agent.next_question()
        c.agent.previous_question()
        c.agent.question_shown("tab-1", "Red?")
        c.agent.question_shown("tab-1", "", set_index=1, set_size=2)
        c.agent.question_shown("tab-1", review=True)
        c.agent.set_mute_level(2)
        c.agent.set_summaries({"enabled": True})
        c.system.set_audio_mode("duck")
        c.system.set_duck_level(30)
        c.system.set_hotkeys({"play": "Ctrl+Alt+P"})
    assert _sent(f) == [
        {"type": "channel_open", "channel": "tab-1", "label": "Tab 1", "host_tab": "t1", "policy": "latest"},
        {"type": "focus", "channel": "tab-1"},
        {"type": "speak", "channel": "tab-1", "text": "Hi.", "mode": "replace"},
        {"type": "control", "channel": "tab-1", "action": "pause"},
        {"type": "control", "action": "next_channel"},
        {"type": "control", "action": "flush"},
        {"type": "control", "action": "back"},
        {"type": "channel_close", "channel": "tab-1"},
        {"type": "turn_start", "channel": "tab-1", "turn": 3, "t": 12},
        {"type": "stream", "channel": "tab-1", "turn": 3, "delta": "Hel", "index": 0, "final": False, "t": 12},
        {"type": "turn_end", "channel": "tab-1", "turn": 3},
        {"type": "ask", "channel": "tab-1", "kind": "permission", "text": "Run it?", "options": ["yes", "no"]},
        {"type": "earcon", "kind": "turn_done"},
        {"type": "ask", "channel": "tab-1", "kind": "question", "text": "Red?", "options": ["yes"],
         "set_index": 0, "set_size": 2},
        {"type": "control", "action": "next_question"},
        {"type": "control", "action": "previous_question"},
        {"type": "question_shown", "channel": "tab-1", "text": "Red?"},
        {"type": "question_shown", "channel": "tab-1", "text": "", "set_index": 1, "set_size": 2},
        {"type": "question_shown", "channel": "tab-1", "review": True},
        {"type": "set", "key": "mute_level", "value": 2},
        {"type": "set", "key": "summaries", "value": {"enabled": True}},
        {"type": "set", "key": "audio_mode", "value": "duck"},
        {"type": "set", "key": "duck_level", "value": 30},
        {"type": "set", "key": "hotkeys", "value": {"play": "Ctrl+Alt+P"}},
    ]


def test_a_channel_message_that_waits_has_no_item_id(home, fake):
    fake(waiting=True)
    with _open(home) as c:
        assert c.channels.speak("tab-1", "Later.") is None
    assert get_type_hints(c.channels.speak)["return"] == Optional[int]


def test_next_channel_returns_the_channel_it_switched_to(home, fake):
    fake(next_channel="tab-2")
    with _open(home) as c:
        assert c.channels.next_channel() == "tab-2"


def test_next_channel_is_none_when_no_channel_is_open(home, fake):
    fake()
    with _open(home) as c:
        assert c.channels.next_channel() is None


@pytest.fixture
def foreign_port(home):
    """runtime.json names a live process, but another one (this one) listens
    on its port. The list holds what that listener was sent."""
    if not OWNER_CHECK:
        pytest.skip("no owner check on this platform")
    srv = socket.create_server(("127.0.0.1", 0))
    got: list = []

    def accept():
        while True:
            try:
                conn, _ = srv.accept()
            except OSError:
                return
            with conn:
                conn.settimeout(2)
                try:
                    got.append(conn.recv(65536))
                except OSError:
                    got.append(b"")

    threading.Thread(target=accept, daemon=True).start()
    other = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
    (home / "runtime.json").write_text(json.dumps(
        {"pid": other.pid, "port": srv.getsockname()[1], "token": "t0k3n"}), encoding="utf-8")
    yield got
    srv.close()
    other.kill()
    other.wait(10)


def test_a_port_held_by_another_process_is_not_the_runtime(home, foreign_port):
    # As the Rust client does (#56): nothing is sent, and it counts as no runtime.
    with pytest.raises(SonaraError) as e:
        _open(home, timeout=1.0)
    assert e.value.code == "E_NOT_RUNNING"
    assert wait_until(lambda: foreign_port, 5)
    assert foreign_port == [b""]


def test_no_takeover_is_sent_to_a_port_held_by_another_process(home, foreign_port):
    connect_mod = sys.modules["sonara_client.connect"]
    connect_mod._take_over(str(home), "unit", None, "too old", 0.2, 0.05)
    assert wait_until(lambda: foreign_port, 5)
    assert foreign_port == [b""]


def test_a_takeover_is_retried_while_the_ports_holder_is_unknown(home, fake, monkeypatch):
    # No row in the TCP table (the runtime is closing, or the table could not
    # be read) is not another process: the runtime still runs, so starting a
    # second one would fail.
    connection_mod = sys.modules["sonara_client.connection"]
    connect_mod = sys.modules["sonara_client.connect"]
    pid = fake().pid
    asked = []

    def port_holder(_pid, server_port, _client_port):
        asked.append(server_port)
        return None if len(asked) == 1 else pid

    monkeypatch.setattr(connection_mod, "OWNER_CHECK", True)
    monkeypatch.setattr(connection_mod, "port_holder", port_holder)
    connect_mod._take_over(str(home), "unit", None, "too old", 5.0, 0.05)
    assert len(asked) == 2


def test_the_holder_of_a_port_is_found():
    if not OWNER_CHECK:
        pytest.skip("no owner check on this platform")
    with socket.create_server(("127.0.0.1", 0)) as srv:
        port = srv.getsockname()[1]
        with socket.create_connection(("127.0.0.1", port)) as c:
            mine = c.getsockname()[1]
            assert port_holder(os.getpid(), port, mine) == os.getpid()
            other = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
            try:
                time.sleep(0.5)
                assert port_holder(other.pid, port, mine) != other.pid
            finally:
                other.kill()
                other.wait(10)


def test_resolve_home_order():
    env = {"SONARA_HOME": r"C:\s", "LOCALAPPDATA": r"C:\l"}
    assert resolve_home(r"C:\h", env) == r"C:\h"
    assert resolve_home(None, env) == r"C:\s"
    assert resolve_home(None, {"LOCALAPPDATA": r"C:\l"}, "win32").endswith("Sonara")
    with pytest.raises(SonaraError):
        resolve_home(None, {}, "win32")


def test_resolve_home_on_macos_is_under_application_support():
    # The runtime, the bash launchers and the Node SDK build the same path.
    got = resolve_home(None, {"HOME": "/Users/x", "LOCALAPPDATA": "/ignored"}, "darwin")
    assert got == "/Users/x/Library/Application Support/Sonara"
    assert resolve_home(None, {"SONARA_HOME": "/s", "HOME": "/Users/x"}, "darwin") == "/s"
    with pytest.raises(SonaraError):
        resolve_home(None, {}, "darwin")


def test_resolve_home_defaults_to_this_platform():
    want = (os.path.join("L", "Sonara") if sys.platform == "win32"
            else "H/Library/Application Support/Sonara")
    assert resolve_home(None, {"LOCALAPPDATA": "L", "HOME": "H"}) == want


def test_pid_alive_never_ends_the_process(fake):
    # os.kill(pid, 0) terminates a process on Windows; the check must not.
    f = fake()
    assert pid_alive(f.pid)
    time.sleep(0.2)
    assert f.proc.poll() is None
    assert not pid_alive(2 ** 30)


def test_the_package_has_no_runtime_dependencies():
    from pathlib import Path
    text = (Path(__file__).resolve().parent.parent / "pyproject.toml").read_text(encoding="utf-8")
    assert "dependencies = []" in text


def test_pid_alive_leaves_the_hosts_own_children_to_their_popen(tmp_path):
    # A child the host started itself and that has ended: pid_alive must not
    # reap it, or the host's Popen loses the exit code.
    if os.name == "nt":
        pytest.skip("zombies and waitpid are POSIX")
    proc = subprocess.Popen([sys.executable, "-c", "import sys; sys.exit(7)"])
    time.sleep(0.5)
    pid_alive(proc.pid)
    assert proc.wait(5) == 7


def test_requests_use_the_callers_timeout_not_the_connect_cap(home, fake, monkeypatch):
    """The hello phase is capped by CONNECT_TIMEOUT; later requests are not."""
    connect_mod = sys.modules["sonara_client.connect"]

    monkeypatch.setattr(connect_mod, "CONNECT_TIMEOUT", 0.2)
    fake(delays={"get": 0.5})
    with _open(home, timeout=3.0) as c:
        assert c._conn._timeout == 3.0
        assert c.request("get", {"key": "volume"})["value"] == 100
