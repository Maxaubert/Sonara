"""The cmd.exe launchers for hosts without Git Bash (Antigravity CLI on
Windows): bin/sonara-hook-launch.cmd and bin/sonara.cmd choose, install and
start the runtime by the same rules as the bash ones (test_launcher.py)."""
from __future__ import annotations

import json
import subprocess
import time

import plugin_harness as ph
import pytest

pytestmark = pytest.mark.skipif(not ph.WINDOWS, reason="cmd.exe launchers")

NO_START = {"SONARA_BOOTSTRAP_START": "0"}
NEWER = "99.0.0"


@pytest.fixture
def release(box, releases, exes):
    """A good release on the local server, its downloads held back."""
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)}, hold=True)
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    return r


def hook(box, event="SessionStart", **extra):
    p = box.cmd("sonara-hook-launch", "--host", "agy", event, extra={**NO_START, **extra})
    assert p.returncode == 0, p.stdout + p.stderr
    return p


def installs(box, r):
    r.open_gate()
    box.wait_for(lambda: (box.dest / ph.HOOK).is_file(), what="the install")
    box.wait_bootstrap()
    assert r.hits == {"SHA256SUMS": 1, ph.ZIP_NAME: 1}
    assert not [d for d in box.root.iterdir() if d.name.startswith(".")], "no leftovers"


def installs_nothing(box, r):
    r.open_gate()
    time.sleep(1.5)
    assert r.hits == {}
    assert not box.dest.exists()


def test_the_hook_ends_while_the_download_still_runs(box, release):
    # The output is read to its end, and the download is held back until
    # after that: the bootstrap cannot be holding the hook's output.
    p = hook(box)
    assert p.stdout.strip() == "{}"
    assert not box.dest.exists()
    installs(box, release)


def test_the_hook_answers_a_tool_question_while_nothing_is_installed(box, release):
    p = hook(box, "PreToolUse")
    assert json.loads(p.stdout) == {"decision": "allow"}
    installs(box, release)


def test_the_hook_gives_the_event_to_the_newest_runtime(box, release, exes, tmp_path):
    for v in ("0.0.1", ph.VERSION, NEWER):
        box.install(exes, v)
    # Only the newest one can answer.
    for v in ("0.0.1", ph.VERSION):
        (box.root / v / ph.HOOK).write_bytes(b"not a program")
    capture = tmp_path / "capture"
    p = hook(box, SONARA_CAPTURE=str(capture), SONARA_NO_START="1")
    assert json.loads(p.stdout) == {}
    assert list(capture.glob("*.json")), "the newest runtime got the event"
    assert release.hits == {}, "nothing downloaded"


def test_the_hook_repairs_a_runtime_that_lost_sonarad(box, release, exes):
    box.install(exes)
    (box.dest / ph.SONARAD).unlink()
    assert hook(box).stdout.strip() == "{}"
    release.open_gate()
    box.wait_for(lambda: (box.dest / ph.SONARAD).is_file(), what="the repair")
    installs(box, release)


def test_the_hook_uses_the_whole_runtime_when_a_newer_one_lost_sonarad(box, release, exes, tmp_path):
    box.install(exes)
    newer = box.install(exes, NEWER)
    (newer / ph.SONARAD).unlink()
    # Only the whole one can answer.
    (newer / ph.HOOK).write_bytes(b"not a program")
    capture = tmp_path / "capture"
    hook(box, SONARA_CAPTURE=str(capture), SONARA_NO_START="1")
    assert list(capture.glob("*.json")), "the whole runtime got the event"
    assert release.hits == {}, "nothing downloaded"


def test_an_older_runtime_does_not_serve_the_hook(box, release, exes):
    box.install(exes, "0.0.1")
    hook(box)
    installs(box, release)


def test_a_stopped_sonara_installs_nothing(box, release):
    box.home.mkdir(parents=True)
    (box.home / "stopped").write_bytes(b"")
    hook(box)
    installs_nothing(box, release)


def test_a_running_bootstrap_is_not_started_twice(box, release):
    (box.root / ".bootstrap.lock").mkdir(parents=True)
    hook(box)
    installs_nothing(box, release)
    assert (box.root / ".bootstrap.lock").is_dir(), "the other install keeps its lock"


def test_a_stale_lock_is_taken_over(box, release):
    box.stale_lock()
    hook(box)
    installs(box, release)


def test_a_stale_lock_is_not_taken_over_while_another_hook_takes_it(box, release):
    box.stale_lock()
    (box.root / ".bootstrap.lock.takeover").mkdir()
    hook(box)
    installs_nothing(box, release)


def test_parallel_hooks_start_a_single_bootstrap(box, release):
    box.stale_lock()
    env = {**box.env, **NO_START}
    procs = [subprocess.Popen([str(ph.BIN / "sonara-hook-launch.cmd"), "--host", "agy", "PostToolUse"],
                              stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                              stderr=subprocess.DEVNULL, env=env, **ph.NO_WINDOW) for _ in range(6)]
    for p in procs:
        assert p.wait(timeout=60) == 0
    installs(box, release)


def test_a_failed_install_is_tried_again_only_after_five_minutes(box, release):
    failed = box.root / ".bootstrap.failed"
    box.root.mkdir(parents=True)
    failed.write_text("offline", encoding="utf-8")
    hook(box)
    time.sleep(1.5)
    assert release.hits == {}
    assert not (box.root / ".bootstrap.lock").exists()
    ph.age(failed, 6)
    hook(box)
    installs(box, release)


def test_a_command_installs_the_runtime_under_the_lock(box, release):
    p = subprocess.Popen([str(ph.BIN / "sonara.cmd"), "version"], stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=box.env,
                         **ph.NO_WINDOW)
    box.wait_for(lambda: release.hits.get("SHA256SUMS"), what="the first download")
    assert (box.root / ".bootstrap.lock").is_dir(), "hooks see that an install runs"
    release.open_gate()
    out, err = p.communicate(timeout=180)
    assert p.returncode == 0, out + err
    assert f"sonara {ph.VERSION}" in out
    assert not [d for d in box.root.iterdir() if d.name.startswith(".")], "no leftovers"


def test_a_command_waits_for_an_install_that_runs(box, release, exes):
    lock = box.root / ".bootstrap.lock"
    lock.mkdir(parents=True)
    p = subprocess.Popen([str(ph.BIN / "sonara.cmd"), "version"], stdin=subprocess.DEVNULL,
                         stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=box.env,
                         **ph.NO_WINDOW)
    time.sleep(3)
    assert p.poll() is None, "it waits"
    assert release.hits == {}, "no second download"
    assert lock.is_dir(), "the other install keeps its lock"
    box.install(exes)
    lock.rmdir()
    out, err = p.communicate(timeout=60)
    assert p.returncode == 0, out + err
    assert f"sonara {ph.VERSION}" in out


def test_a_command_takes_over_a_stale_lock(box, release):
    box.stale_lock()
    release.open_gate()
    p = box.cmd("sonara", "version", timeout=90)
    assert p.returncode == 0, p.stdout + p.stderr
    assert not (box.root / ".bootstrap.lock").exists()


def test_a_command_reports_a_failed_install(box):
    box.env["SONARA_RELEASE_BASE_URL"] = ph.closed_port_url()
    p = box.cmd("sonara", "version", timeout=90)
    assert p.returncode == 1, p.stdout + p.stderr
    assert "could not be installed" in p.stderr


def test_a_command_repairs_a_runtime_that_lost_sonarad(box, release, exes):
    release.open_gate()
    box.install(exes)
    (box.dest / ph.SONARAD).unlink()
    p = box.cmd("sonara", "version")
    assert p.returncode == 0, p.stdout + p.stderr
    assert (box.dest / ph.SONARAD).is_file()


def test_a_command_passes_its_exit_code_on(box, release, exes):
    box.install(exes)
    assert box.cmd("sonara", "nonsense").returncode == 2


@pytest.mark.parametrize("command", ["stop", "uninstall"])
def test_a_stop_or_uninstall_goes_through_an_older_runtime(box, release, exes, command):
    old = box.install(exes, "0.0.1")
    assert box.cli(old / ph.CLI, "start").returncode == 0
    p = box.cmd("sonara", command)
    assert p.returncode == 0, p.stdout + p.stderr
    assert "topped" in p.stdout and "nothing to" not in p.stdout
    assert box.runtime_info() is None, "the older runtime exited"
    assert (box.home / "stopped").is_file()
    assert release.hits == {}, "nothing downloaded"


@pytest.mark.parametrize("command", ["stop", "uninstall"])
def test_a_stop_reaches_a_runtime_that_lost_its_command(box, release, exes, command):
    release.open_gate()
    old = box.install(exes)
    assert box.cli(old / ph.CLI, "start").returncode == 0
    (old / ph.CLI).unlink()
    p = box.cmd("sonara", command)
    assert p.returncode == 0, p.stdout + p.stderr
    assert "topped" in p.stdout and "nothing to" not in p.stdout
    assert box.runtime_info() is None, "the runtime exited"
    assert (box.home / "stopped").is_file()


def test_a_stop_that_cannot_repair_the_runtime_says_so_and_keeps_sonara_off(box, exes):
    box.env["SONARA_RELEASE_BASE_URL"] = ph.closed_port_url()
    (box.install(exes) / ph.CLI).unlink()
    p = box.cmd("sonara", "stop", timeout=90)
    assert p.returncode == 1, p.stdout + p.stderr
    assert "could not be installed" in p.stderr
    assert (box.home / "stopped").is_file()


@pytest.mark.parametrize("command", ["stop", "uninstall"])
def test_a_stop_without_any_runtime_keeps_sonara_off(box, release, command):
    p = box.cmd("sonara", command)
    assert p.returncode == 0, p.stdout + p.stderr
    assert f"nothing to {command}" in p.stdout
    assert (box.home / "stopped").is_file(), "the next hook installs nothing"
