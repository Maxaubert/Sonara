"""Remote sessions (protocol 1.19): the sessions of one computer read on
another. Two runtimes with homes of their own stand in for the computers,
and a script for ssh: it runs the relay file the other runtime wrote."""
from __future__ import annotations

import json
import sys
import time
from pathlib import Path

import pytest

import harness
from harness import ok, wait_until

TEXT = "The answer is forty two."


@pytest.fixture
def fake_ssh(tmp_path):
    """``$SONARA_SSH``: an ssh that always reaches the home ``far``."""
    script, home = Path(__file__).with_name("fake_ssh.py"), tmp_path / "far"
    if harness.WINDOWS:
        p = tmp_path / "ssh.cmd"
        p.write_text(f'@"{sys.executable}" "{script}" "{home}"\r\n')
    else:
        p = tmp_path / "ssh.sh"
        p.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "{home}"\n')
        p.chmod(0o755)
    return p


@pytest.fixture
def pair(start, tmp_path, fake_ssh):
    """(the computer the sessions run on, a starter for the one that reads)"""
    far = start("--standalone", home=tmp_path / "far")
    relay = far.home / ("relay.cmd" if harness.WINDOWS else "relay.sh")
    if not wait_until(relay.is_file):
        pytest.skip("sonara is not built next to sonarad")

    def near(name="near"):
        home = tmp_path / name
        home.mkdir(exist_ok=True)
        (home / "config.json").write_text(json.dumps({"remote_hosts": ["far"]}))
        return start("--standalone", home=home, env={"SONARA_SSH": str(fake_ssh)})
    return far, near


def agent(rt):
    c = rt.tcp(extensions=["agent"])
    ok(c, {"type": "subscribe", "events": ["state", "earcons"]})
    return c


def connected(c):
    def look():
        links = ok(c, {"type": "get", "key": "remote_status"})["value"]
        return [link["status"] for link in links] == ["connected"]
    assert wait_until(look), ok(c, {"type": "get", "key": "remote_status"})


def begin(c, ch="s1", text=TEXT, t=None):
    stamp = {} if t is None else {"t": t}
    ok(c, {"type": "channel_open", "channel": ch, "label": "work", "host_tab": "tab-9", **stamp})
    ok(c, {"type": "focus", "channel": ch, **stamp})
    ok(c, {"type": "turn_start", "channel": ch, **stamp})
    return ok(c, {"type": "stream", "channel": ch, "delta": text, "index": 0, "final": True, **stamp})


def read(c, text=TEXT, timeout=harness.TIMEOUT):
    return c.state(lambda s: s["now_playing"] and s["now_playing"]["text"] == text, timeout)


def silent(c, seconds=1.0):
    """Nothing is read and no earcon plays."""
    end = time.monotonic() + seconds
    while (left := end - time.monotonic()) > 0:
        try:
            e = c.next_event(timeout=left)
        except AssertionError:
            return
        assert e["event"] == "state" and e["now_playing"] is None, e


def test_a_session_there_is_read_here_and_not_there(pair):
    far, near = pair
    hook, here = agent(far), agent(near())
    connected(here)
    # The other computer's clock may be hours off.
    r = begin(hook, t=time.time() - 7200)
    assert r["relayed"] is True
    ok(hook, {"type": "turn_end", "channel": "s1", "t": time.time() - 7199})
    np = read(here)["now_playing"]
    assert (np["channel"], np["label"], np["host_tab"]) == ("s1", "work", "tab-9")
    here.next_event(lambda e: e.get("event") == "earcon" and e["kind"] == "turn_done")
    silent(hook)


def test_a_turn_already_running_is_read_here_from_its_start(pair):
    far, near = pair
    hook = agent(far)
    begin(hook)
    here = agent(near())
    connected(here)
    ok(hook, {"type": "turn_end", "channel": "s1"})
    assert read(here)["now_playing"]["label"] == "work"
    silent(hook)


def test_a_reply_is_read_there_when_the_link_ends_before_it_does(pair):
    far, near = pair
    hook, near_rt = agent(far), near()
    here = agent(near_rt)
    connected(here)
    begin(hook)
    near_rt.close()
    log = far.home / "logs" / "sonarad.log"
    assert wait_until(lambda: "the viewer is gone" in log.read_text(encoding="utf-8"))
    r = ok(hook, {"type": "turn_end", "channel": "s1"})
    assert "relayed" not in r
    read(hook)


def test_a_reply_read_here_is_not_read_again_there(pair):
    far, near = pair
    hook, near_rt = agent(far), near()
    here = agent(near_rt)
    connected(here)
    begin(hook)
    ok(hook, {"type": "turn_end", "channel": "s1"})
    read(here)
    time.sleep(0.6)  # the acknowledgement
    near_rt.close()
    log = far.home / "logs" / "sonarad.log"
    assert wait_until(lambda: "viewer is gone; 0 message(s)" in log.read_text(encoding="utf-8")), \
        log.read_text(encoding="utf-8")
    silent(hook)


def cut(far, here):
    """Only the connection ends: both runtimes go on."""
    (far.home.parent / "down").touch()
    log = far.home / "logs" / "sonarad.log"
    assert wait_until(lambda: "the viewer is gone" in log.read_text(encoding="utf-8"))
    assert wait_until(lambda: ok(here, {"type": "get", "key": "remote_status"})["value"][0]["status"] != "connected")


def test_a_turn_that_ends_after_a_reconnect_is_read_once_here(pair):
    far, near = pair
    hook, here = agent(far), agent(near())
    connected(here)
    begin(hook)
    cut(far, here)
    (far.home.parent / "down").unlink()
    connected(here)
    assert ok(hook, {"type": "turn_end", "channel": "s1"})["relayed"] is True
    seen, end = [], time.monotonic() + 2.5
    while (left := end - time.monotonic()) > 0:
        try:
            seen.append(here.next_event(timeout=left))
        except AssertionError:
            break
    assert [e["kind"] for e in seen if e["event"] == "earcon"] == ["turn_done"]
    items = {e["now_playing"]["item_id"]: e["now_playing"]["text"]
             for e in seen if e["event"] == "state" and e["now_playing"]}
    assert list(items.values()) == [TEXT], seen
    silent(hook)


def test_a_turn_that_ends_while_the_link_is_down_is_read_only_there(pair):
    far, near = pair
    hook, here = agent(far), agent(near())
    connected(here)
    begin(hook)
    cut(far, here)
    assert "relayed" not in ok(hook, {"type": "turn_end", "channel": "s1"})
    read(hook)
    (far.home.parent / "down").unlink()
    connected(here)
    silent(here, 2)
    # The next turn is read here again.
    begin(hook, text="A second answer.")
    ok(hook, {"type": "turn_end", "channel": "s1"})
    read(here, "A second answer.")


def test_a_removed_computer_reads_its_sessions_itself(pair):
    far, near = pair
    hook, here = agent(far), agent(near())
    connected(here)
    ok(here, {"type": "set", "key": "remote_hosts", "value": []})
    assert ok(here, {"type": "get", "key": "remote_status"})["value"] == []
    log = far.home / "logs" / "sonarad.log"
    assert wait_until(lambda: "the viewer is gone" in log.read_text(encoding="utf-8"))
    begin(hook)
    ok(hook, {"type": "turn_end", "channel": "s1"})
    read(hook)
    silent(here)


def test_the_link_waits_for_a_runtime_there_and_finds_the_next_one(pair, start):
    far, near = pair
    here = agent(near())
    connected(here)
    far.close()

    def status():
        return ok(here, {"type": "get", "key": "remote_status"})["value"][0]["status"]
    assert wait_until(lambda: status() == "waiting"), status()
    hook = agent(start("--standalone", home=far.home))
    connected(here)
    begin(hook)
    ok(hook, {"type": "turn_end", "channel": "s1"})
    read(here)


def test_a_failed_link_says_why(start, tmp_path):
    home = tmp_path / "near"
    home.mkdir()
    (home / "config.json").write_text(json.dumps({"remote_hosts": ["far"]}))
    if harness.WINDOWS:
        ssh = tmp_path / "no.cmd"
        ssh.write_text("@echo far: Permission denied (publickey).>&2\r\n@exit /b 255\r\n")
    else:
        ssh = tmp_path / "no.sh"
        ssh.write_text("#!/bin/sh\necho 'far: Permission denied (publickey).' >&2\nexit 255\n")
        ssh.chmod(0o755)
    c = agent(start(home=home, env={"SONARA_SSH": str(ssh)}))

    def link():
        return ok(c, {"type": "get", "key": "remote_status"})["value"][0]
    assert wait_until(lambda: link()["status"] == "failed"), link()
    assert link() == {"host": "far", "status": "failed",
                      "message": "far: Permission denied (publickey)."}


def test_the_relay_takes_one_viewer_over_tcp(client, rt):
    assert "relay" in rt.info["capabilities"]
    r = ok(client, {"type": "relay"})
    assert r["open"] == [] and r["run"]
    other = rt.tcp()
    r = other.request({"type": "relay"})
    assert r["error"]["code"] == "E_BUSY"
    status, _ = rt.post("relay")
    assert status == 400
    hook = rt.tcp(extensions=["agent"])
    assert ok(hook, {"type": "turn_start", "channel": "a", "id": 3})["relayed"] is True
    e = client.next_event(lambda e: e["event"] == "relay")
    assert e == {"event": "relay", "seq": 1, "message": {"type": "turn_start", "channel": "a"}}
    ok(client, {"type": "relay_ack", "seq": 1})
    assert client.request({"type": "relay_ack"})["error"]["code"] == "E_BAD_REQUEST"
    client.close()
    assert wait_until(lambda: other.request({"type": "relay"})["ok"])


def test_a_setting_is_never_relayed(pair):
    far, near = pair
    hook, here = agent(far), agent(near())
    connected(here)
    ok(hook, {"type": "set", "key": "volume", "value": 7})
    begin(hook)
    ok(hook, {"type": "turn_end", "channel": "s1"})
    read(here)
    assert ok(here, {"type": "get", "key": "volume"})["value"] == 100


@pytest.mark.parametrize("bad", ["far", ["-oProxyCommand=calc"], ["a b"], [""], list("abcdefghi")])
def test_only_plain_ssh_names_are_taken(client, bad):
    r = client.request({"type": "set", "key": "remote_hosts", "value": bad})
    assert r["error"]["code"] == "E_BAD_REQUEST"
    assert ok(client, {"type": "get", "key": "remote_hosts"})["value"] == []


