"""bin/sonara-hook-launch and the bootstrap (#202; bin/sonara-bootstrap.ps1
on Windows, bin/sonara-bootstrap.sh on macOS): the plugin's hooks run the
runtime's sonara-hook, and install the runtime from the GitHub release
first when it is missing, without ever blocking or failing a Claude
session."""
from __future__ import annotations

import contextlib
import json
import os
import subprocess
import threading
import time

import plugin_harness as ph
import pytest

QUICK = ph.QUICK
NO_START = {"SONARA_BOOTSTRAP_START": "0"}
# A release newer than the plugin's (bin/runtime-version), as a newer plugin
# installs it while sessions of this one keep running.
NEWER = "99.0.0"


def serve_good_release(box, releases, exes):
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)})
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    return r


def test_a_missing_runtime_is_installed_in_the_background(box, releases, exes):
    # The downloads wait until the hook has returned: the order proves the
    # hook never waits for the bootstrap, whatever the runner's speed (#249).
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)}, hold=True)
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    code, took = box.launch("SessionStart", {"session_id": "s1"}, NO_START)
    assert code == 0
    assert not box.dest.exists(), "the hook returned before the install"
    assert took < QUICK, f"the hook took {took:.2f} s"
    r.open_gate()
    box.wait_for(lambda: (box.dest / ph.HOOK).is_file(), what="the install")
    box.wait_bootstrap()
    for e in ph.EXES:
        assert (box.dest / e).is_file(), e
    assert r.hits == {"SHA256SUMS": 1, ph.ZIP_NAME: 1}
    leftovers = [p.name for p in box.root.iterdir() if p.name.startswith(".")]
    assert leftovers == [], "no lock, staging folder or failure marker is left"


def test_a_checksum_mismatch_installs_nothing(box, releases, exes):
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(b"something else")})
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    code, took = box.launch("SessionStart", {}, NO_START)
    assert (code, took < QUICK) == (0, True)
    box.wait_for(lambda: r.hits.get(ph.ZIP_NAME), what="the download")
    box.wait_bootstrap()
    assert not box.dest.exists()
    assert (box.root / ".bootstrap.failed").is_file()
    assert "checksum mismatch" in box.log()
    assert not [p for p in box.root.iterdir() if p.name.startswith(".staging")]


def test_offline_the_hook_exits_at_once_and_waits_before_trying_again(box):
    box.env["SONARA_RELEASE_BASE_URL"] = ph.closed_port_url()
    code, took = box.launch("SessionStart", {}, NO_START)
    assert (code, took < QUICK) == (0, True)
    box.wait_for(lambda: (box.root / ".bootstrap.failed").is_file(), what="the failure marker")
    box.wait_bootstrap()
    assert not box.dest.exists()
    # The next hooks do not start another bootstrap for a while.
    code, took = box.launch("UserPromptSubmit", {}, NO_START)
    assert (code, took < QUICK) == (0, True)
    assert not (box.root / ".bootstrap.lock").exists(), "no new bootstrap"


def test_parallel_hooks_start_a_single_bootstrap(box, releases, exes):
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)}, delay=0.5)
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    env = dict(box.env, **NO_START)
    procs = [
        subprocess.Popen([str(ph.find_bash()), ph.posix(ph.BIN / "sonara-hook-launch"), ev],
                         stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                         env=env, **ph.NO_WINDOW)
        for ev in ["SessionStart", "UserPromptSubmit", "MessageDisplay", "PreToolUse"] * 2
    ]
    for p in procs:
        p.communicate(b"{}", timeout=30)
        assert p.returncode == 0
    box.wait_for(lambda: (box.dest / ph.HOOK).is_file(), what="the install")
    box.wait_bootstrap()
    assert r.hits.get(ph.ZIP_NAME) == 1, r.hits


def test_an_installed_runtime_gets_the_event_and_payload(box, releases, exes, tmp_path):
    r = serve_good_release(box, releases, exes)
    box.install(exes)
    capture = tmp_path / "capture"
    payload = json.loads((ph.REPO / "tests" / "fixtures" / "MessageDisplay.json")
                         .read_text(encoding="utf-8"))
    code, took = box.launch("MessageDisplay", payload,
                            {"SONARA_CAPTURE": str(capture), "SONARA_NO_START": "1"})
    assert code == 0
    assert took < QUICK
    (got,) = list(capture.glob("MessageDisplay-*.json"))
    assert json.loads(got.read_text(encoding="utf-8")) == payload, "stdin passed through"
    assert r.hits == {}, "nothing downloaded"
    assert not (box.root / ".bootstrap.lock").exists()


def test_an_upgrade_removes_the_old_runtime(box, releases, exes):
    serve_good_release(box, releases, exes)
    old = box.install(exes, "0.0.1")
    code, _ = box.launch("SessionStart", {}, NO_START)
    assert code == 0
    box.wait_for(lambda: (box.dest / ph.HOOK).is_file(), what="the install")
    box.wait_bootstrap()
    assert not old.exists(), "only the current release is kept"
    assert "Removed the old runtime 0.0.1" in box.log()


def test_a_stopped_sonara_installs_nothing(box, releases, exes):
    r = serve_good_release(box, releases, exes)
    box.home.mkdir(parents=True)
    (box.home / "stopped").write_bytes(b"")
    code, took = box.launch("SessionStart", {}, NO_START)
    assert (code, took < QUICK) == (0, True)
    time.sleep(1.0)
    assert r.hits == {}
    assert not box.dest.exists()


def test_the_wrapper_installs_the_runtime_before_a_command(box, releases, exes):
    serve_good_release(box, releases, exes)
    p = box.wrapper("version")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "Installing the Sonara runtime" in p.stdout
    assert f"sonara {ph.VERSION}" in p.stdout
    assert (box.dest / ph.CLI).is_file()
    assert not (box.root / ".bootstrap.lock").exists()


def test_the_wrapper_names_the_plugin_for_the_doctor(box, exes):
    # A slash command's Bash tool may lack CLAUDE_PLUGIN_ROOT: bin/sonara
    # sets it from its own folder, so the doctor can check the hooks.
    box.install(exes)
    del box.env["CLAUDE_PLUGIN_ROOT"]
    p = box.wrapper("doctor")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "[ OK ] hooks:" in p.stdout, p.stdout


NO_START_ARG = "-NoStart" if ph.WINDOWS else "--no-start"


def bootstrap_argv(*args):
    """This platform's bootstrap for the plugin's version, as bin/sonara runs it."""
    if ph.WINDOWS:
        return ["powershell.exe", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
                "-File", str(ph.BIN / "sonara-bootstrap.ps1"), "-Version", ph.VERSION, *args]
    return [str(ph.find_bash()), str(ph.BIN / "sonara-bootstrap.sh"), "--version", ph.VERSION, *args]


def run_bootstrap(box, *args):
    """The bootstrap in the foreground, as bin/sonara runs it."""
    env = {k: v for k, v in box.env.items() if k.upper() != "PSMODULEPATH"}
    return subprocess.run(bootstrap_argv(*args), capture_output=True, text=True, env=env, timeout=180,
                          **ph.NO_WINDOW)


def test_an_older_plugin_uses_a_newer_installed_runtime(box, releases, exes, tmp_path):
    # Sessions started before a plugin update keep the old plugin folder:
    # their hooks must use the newer runtime, not download their own
    # release again (which would replace the newer one, and so on).
    r = serve_good_release(box, releases, exes)
    newer = box.install(exes, NEWER)
    capture = tmp_path / "capture"
    code, took = box.launch("MessageDisplay", {"session_id": "s1"},
                            {"SONARA_CAPTURE": str(capture), "SONARA_NO_START": "1"})
    assert code == 0
    assert took < QUICK
    assert list(capture.glob("MessageDisplay-*.json")), "the newer runtime got the event"
    assert r.hits == {}, "nothing downloaded"
    assert not box.dest.exists()
    assert not (box.root / ".bootstrap.lock").exists()
    assert newer.is_dir()


def test_an_older_runtime_does_not_serve_the_plugin(box, releases, exes):
    serve_good_release(box, releases, exes)
    box.install(exes, "0.0.1")
    code, _ = box.launch("SessionStart", {}, NO_START)
    assert code == 0
    box.wait_for(lambda: (box.dest / ph.HOOK).is_file(), what="the install")
    box.wait_bootstrap()


def test_the_wrapper_of_an_older_plugin_uses_a_newer_runtime(box, releases, exes):
    r = serve_good_release(box, releases, exes)
    newer = box.install(exes, NEWER)
    p = box.wrapper("version")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "Installing" not in p.stdout
    assert r.hits == {}
    assert not box.dest.exists()
    assert newer.is_dir()


def test_the_bootstrap_removes_older_runtimes_only(box, releases, exes):
    serve_good_release(box, releases, exes)
    old = box.install(exes, "0.0.1")
    newer = box.install(exes, NEWER)
    box.env.update(NO_START)
    p = run_bootstrap(box)
    assert p.returncode == 0, p.stdout + p.stderr
    assert (box.dest / ph.HOOK).is_file()
    assert not old.exists()
    assert newer.is_dir(), "a newer plugin's runtime stays"


def test_a_bootstrap_with_nostart_keeps_the_older_runtime_that_still_runs(box, releases, exes):
    # bin/sonara installs with -NoStart: nothing replaced the runtime that
    # runs from the older folder, so the folder stays until `sonara start`.
    serve_good_release(box, releases, exes)
    old = box.install(exes, "0.0.1")
    p = run_bootstrap(box, NO_START_ARG)
    assert p.returncode == 0, p.stdout + p.stderr
    assert (box.dest / ph.HOOK).is_file()
    assert (old / ph.HOOK).is_file(), "the older runtime is left whole"


def test_a_bootstrap_keeps_an_install_that_appeared_during_its_download(box, releases, exes):
    # Two bootstraps (a lock taken over twice): the first one installs and
    # starts the runtime while the second still downloads. The second must
    # not delete that runtime.
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)}, hold=True)
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    env = {k: v for k, v in box.env.items() if k.upper() != "PSMODULEPATH"}
    env.update(NO_START)
    p = subprocess.Popen(bootstrap_argv(), stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
                         **ph.NO_WINDOW)
    box.wait_for(lambda: r.hits.get("SHA256SUMS"), what="the first download")
    box.install(exes)
    marker = box.dest / "in-use.txt"
    marker.write_bytes(b"")
    r.open_gate()
    out, err = p.communicate(timeout=180)
    assert p.returncode == 0, (out + err).decode(errors="replace")
    assert marker.is_file(), "the install that appeared was not deleted"
    assert (box.dest / ph.HOOK).is_file()
    assert not [d for d in box.root.iterdir() if d.name.startswith(".")], "no leftovers"


def test_a_stale_lock_is_not_taken_over_while_another_hook_takes_it(box, releases, exes):
    # Taking over a stale lock goes through a second lock folder, so two
    # hooks that both saw it stale never both start a bootstrap.
    r = serve_good_release(box, releases, exes)
    lock = box.root / ".bootstrap.lock"
    lock.mkdir(parents=True)
    old = time.time() - 20 * 60
    os.utime(lock, (old, old))
    (box.root / ".bootstrap.lock.takeover").mkdir()
    code, took = box.launch("SessionStart", {}, NO_START)
    assert (code, took < QUICK) == (0, True)
    time.sleep(1.0)
    assert r.hits == {}, "no second bootstrap"
    (box.root / ".bootstrap.lock.takeover").rmdir()
    code, _ = box.launch("SessionStart", {}, NO_START)
    assert code == 0
    box.wait_for(lambda: (box.dest / ph.HOOK).is_file(), what="the install")
    box.wait_bootstrap()
    assert not [d for d in box.root.iterdir() if d.name.startswith(".")], "no leftovers"


def test_a_home_with_forward_slashes_is_still_stopped(box, releases, exes):
    r = serve_good_release(box, releases, exes)
    box.home.mkdir(parents=True)
    (box.home / "stopped").write_bytes(b"")
    box.env["SONARA_HOME"] = str(box.home).replace("\\", "/")
    code, took = box.launch("SessionStart", {}, NO_START)
    assert (code, took < QUICK) == (0, True)
    time.sleep(1.0)
    assert r.hits == {}
    assert not box.dest.exists()


@pytest.mark.skipif(not ph.WINDOWS, reason="LOCALAPPDATA is the Windows base")
def test_a_localappdata_with_forward_slashes_finds_the_runtime(box, releases, exes, tmp_path):
    r = serve_good_release(box, releases, exes)
    box.install(exes)
    box.env["LOCALAPPDATA"] = str(box.lad).replace("\\", "/")
    capture = tmp_path / "capture"
    code, _ = box.launch("MessageDisplay", {"session_id": "s1"},
                         {"SONARA_CAPTURE": str(capture), "SONARA_NO_START": "1"})
    assert code == 0
    assert list(capture.glob("MessageDisplay-*.json")), "the installed runtime got the event"
    assert r.hits == {}, "nothing downloaded"
    p = box.wrapper("version")
    assert p.returncode == 0, p.stdout + p.stderr
    assert "Installing" not in p.stdout


def test_the_wrapper_takes_over_a_stale_lock_only(box, releases, exes):
    # The same rule as the hook launcher: a lock older than 15 minutes
    # belongs to a bootstrap that was killed.
    serve_good_release(box, releases, exes)
    lock = box.root / ".bootstrap.lock"
    lock.mkdir(parents=True)
    old = time.time() - 20 * 60
    os.utime(lock, (old, old))
    p = box.wrapper("version", timeout=60)
    assert p.returncode == 0, p.stdout + p.stderr
    assert (box.dest / ph.CLI).is_file()
    assert not lock.exists()


@pytest.mark.parametrize("command", ["stop", "uninstall"])
def test_the_wrapper_stops_and_uninstalls_through_an_older_runtime(box, releases, exes, command):
    # A plugin update that is not installed yet: the older runtime still
    # runs, so `stop` and `uninstall` must reach it.
    r = serve_good_release(box, releases, exes)
    old = box.install(exes, "0.0.1")
    assert box.cli(old / ph.CLI, "start").returncode == 0
    assert box.runtime_info()
    p = box.wrapper(command)
    assert p.returncode == 0, p.stdout + p.stderr
    assert "topped" in p.stdout and "nothing to" not in p.stdout
    assert box.runtime_info() is None, "the older runtime exited"
    assert (box.home / "stopped").is_file()
    assert r.hits == {}, "nothing downloaded"


@pytest.mark.parametrize("command", ["stop", "uninstall"])
def test_the_wrapper_stops_a_runtime_that_lost_its_command(box, releases, exes, command):
    # An antivirus removed sonara while sonarad runs on: "nothing to stop"
    # was wrong. The runtime is repaired, then stopped.
    serve_good_release(box, releases, exes)
    old = box.install(exes)
    assert box.cli(old / ph.CLI, "start").returncode == 0
    (old / ph.CLI).unlink()
    p = box.wrapper(command)
    assert p.returncode == 0, p.stdout + p.stderr
    assert "topped" in p.stdout and "nothing to" not in p.stdout
    assert box.runtime_info() is None, "the runtime exited"
    assert (box.home / "stopped").is_file()


def test_a_stop_that_cannot_repair_the_runtime_says_so_and_keeps_sonara_off(box, exes):
    box.env["SONARA_RELEASE_BASE_URL"] = ph.closed_port_url()
    (box.install(exes) / ph.CLI).unlink()
    p = box.wrapper("stop")
    assert p.returncode == 1, p.stdout + p.stderr
    assert "could not be installed" in p.stderr
    assert (box.home / "stopped").is_file()


@pytest.mark.parametrize("command", ["stop", "uninstall"])
def test_the_wrapper_keeps_sonara_off_when_nothing_is_installed(box, releases, exes, command):
    r = serve_good_release(box, releases, exes)
    p = box.wrapper(command)
    assert p.returncode == 0, p.stdout + p.stderr
    assert f"nothing to {command}" in p.stdout
    assert (box.home / "stopped").is_file(), "the next hook installs nothing"
    assert r.hits == {}


@pytest.mark.parametrize("args", [(), (NO_START_ARG,)])
def test_a_stop_during_the_download_is_kept_by_the_background_bootstrap(box, releases, exes, args):
    # Without -NoStart (the hooks' background install) a stop made meanwhile
    # wins. With it (a command the user runs) the install goes on.
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)}, hold=True)
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    lock = box.root / ".bootstrap.lock"
    lock.mkdir(parents=True)
    env = {k: v for k, v in box.env.items() if k.upper() != "PSMODULEPATH"}
    lock_arg = "-Lock" if ph.WINDOWS else "--lock"
    p = subprocess.Popen(bootstrap_argv(lock_arg, str(lock), *args), stdout=subprocess.PIPE,
                         stderr=subprocess.PIPE, env=env, **ph.NO_WINDOW)
    box.wait_for(lambda: r.hits.get("SHA256SUMS"), what="the first download")
    box.home.mkdir(parents=True, exist_ok=True)
    (box.home / "stopped").write_bytes(b"")
    r.open_gate()
    out, err = p.communicate(timeout=180)
    assert p.returncode == 0, (out + err).decode(errors="replace")
    assert (box.home / "stopped").is_file(), "the stop stays"
    assert box.runtime_info() is None, "nothing was started"
    assert box.dest.exists() is bool(args)
    assert not [d for d in box.root.iterdir() if d.name.startswith(".")], "no leftovers"


def test_a_runtime_folder_that_lost_a_program_is_installed_again(box, releases, exes):
    r = serve_good_release(box, releases, exes)
    box.env.update(NO_START)
    box.install(exes)
    for lost in (ph.CLI, ph.SONARAD):
        (box.dest / lost).unlink()
        p = run_bootstrap(box)
        assert p.returncode == 0, p.stdout + p.stderr
        assert (box.dest / lost).is_file(), lost
    assert r.hits[ph.ZIP_NAME] == 2
    p = run_bootstrap(box)
    assert p.returncode == 0
    assert r.hits[ph.ZIP_NAME] == 2, "a whole install is kept"
    assert "is already installed" in box.log()


def test_the_wrapper_repairs_a_runtime_that_lost_sonarad(box, releases, exes):
    serve_good_release(box, releases, exes)
    box.install(exes)
    (box.dest / ph.SONARAD).unlink()
    p = box.wrapper("version")
    assert p.returncode == 0, p.stdout + p.stderr
    assert (box.dest / ph.SONARAD).is_file()


def test_a_hook_repairs_a_runtime_that_lost_sonarad(box, releases, exes):
    r = serve_good_release(box, releases, exes)
    box.install(exes)
    (box.dest / ph.SONARAD).unlink()
    code, _ = box.launch("SessionStart", {}, NO_START)
    assert code == 0
    box.wait_for(lambda: (box.dest / ph.SONARAD).is_file(), what="the repair")
    box.wait_bootstrap()
    assert r.hits.get(ph.ZIP_NAME) == 1, r.hits


def test_a_runtime_that_loses_sonarad_again_is_not_downloaded_at_every_hook(box, releases, exes):
    # Antivirus takes sonarad away as soon as it is installed or started
    # (renamed here: Windows does not delete a program that runs).
    r = serve_good_release(box, releases, exes)
    done = threading.Event()

    def antivirus():
        while not done.is_set():
            with contextlib.suppress(OSError):
                (box.dest / ph.SONARAD).rename(box.dest / "quarantined")
            time.sleep(0.005)

    thread = threading.Thread(target=antivirus)
    thread.start()
    try:
        for event in ("SessionStart", "PreToolUse", "PostToolUse"):
            code, _ = box.launch(event)
            assert code == 0
            box.wait_bootstrap()
    finally:
        done.set()
        thread.join()
    assert (box.dest / "quarantined").is_file()
    assert r.hits.get(ph.ZIP_NAME) == 1, box.log()
    assert (box.root / ".bootstrap.failed").is_file()


def test_a_hook_uses_the_whole_runtime_when_a_newer_one_lost_sonarad(box, releases, exes, tmp_path):
    r = serve_good_release(box, releases, exes)
    box.install(exes)
    newer = box.install(exes, "99.0.0")
    (newer / ph.SONARAD).unlink()
    # Only the whole one can answer.
    (newer / ph.HOOK).write_bytes(b"not a program")
    capture = tmp_path / "capture"
    code, _ = box.launch("SessionStart", {}, {"SONARA_CAPTURE": str(capture), "SONARA_NO_START": "1"})
    assert code == 0
    assert list(capture.glob("*.json")), "the whole runtime got the event"
    assert r.hits == {}, "nothing downloaded"


def test_leftovers_of_a_killed_install_are_removed_by_the_next_one(box, releases, exes):
    serve_good_release(box, releases, exes)
    box.env.update(NO_START)
    old = [box.root / ".staging-killed", box.root / ".broken-killed"]
    for d in old:
        d.mkdir(parents=True)
        (d / "part.zip").write_bytes(b"x")
        ph.age(d, 90)
    running = box.root / ".staging-running"
    running.mkdir()
    p = run_bootstrap(box)
    assert p.returncode == 0, p.stdout + p.stderr
    assert [d.name for d in old if d.exists()] == []
    assert running.is_dir(), "an install that still runs is left alone"


@contextlib.contextmanager
def no_new_folders_in(folder):
    """``folder`` exists, but nothing can create a folder in it."""
    folder.mkdir(parents=True, exist_ok=True)

    def icacls(*args):
        subprocess.run(["icacls", str(folder), *args], check=True, capture_output=True, **ph.NO_WINDOW)

    if ph.WINDOWS:
        icacls("/deny", "*S-1-1-0:(AD)")
    else:
        folder.chmod(0o555)
    try:
        yield
    finally:
        if ph.WINDOWS:
            icacls("/remove:d", "*S-1-1-0")
        else:
            folder.chmod(0o755)


def test_the_wrapper_gives_up_when_it_cannot_take_the_lock(box, releases, exes):
    r = serve_good_release(box, releases, exes)
    with no_new_folders_in(box.root):
        p = box.wrapper("version", timeout=60)
    assert p.returncode == 1, p.stdout + p.stderr
    assert "could not be installed" in p.stderr
    assert box.root.name in p.stderr, "the message names the folder"
    assert r.hits == {}


def test_the_macos_bootstrap_refuses_a_mac_without_apple_silicon(box, tmp_path):
    # Runs under any bash: a `sysctl` that answers as an Intel Mac's.
    shims = tmp_path / "shims"
    shims.mkdir()
    (shims / "sysctl").write_bytes(b"#!/bin/sh\nexit 1\n")
    (shims / "sysctl").chmod(0o755)
    env = {**box.env, "HOME": str(box.lad), "SONARA_RELEASE_BASE_URL": ph.closed_port_url()}
    env["PATH"] = os.pathsep.join([str(shims), env["PATH"]])
    p = subprocess.run([str(ph.find_bash()), ph.posix(ph.BIN / "sonara-bootstrap.sh"), "--version",
                        ph.VERSION], capture_output=True, text=True, env=env, timeout=60, **ph.NO_WINDOW)
    assert p.returncode == 1, p.stdout + p.stderr
    assert "Apple silicon" in box.log()
    root = box.lad / "Library" / "Application Support" / "Sonara" / "runtime"
    assert "Apple silicon" in (root / ".bootstrap.failed").read_text(encoding="utf-8")
    assert "Downloading" not in p.stdout


macos = pytest.mark.skipif(ph.WINDOWS, reason="the macOS bootstrap (bin/sonara-bootstrap.sh)")


def _tampered(exe: bytes) -> bytes:
    """``exe`` with one byte of its code changed: its signature no longer
    matches (a page hash differs)."""
    data = bytearray(exe)
    i = len(data) // 3
    data[i] ^= 0xFF
    return bytes(data)


@macos
def test_an_archive_whose_signature_does_not_verify_installs_nothing(box, releases, exes):
    data = ph.fake_zip(exes, {ph.HOOK: _tampered((exes / ph.HOOK).read_bytes())})
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)})
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    box.env.update(NO_START)
    p = run_bootstrap(box)
    assert p.returncode == 1, p.stdout + p.stderr
    assert not box.dest.exists()
    assert "code signature of sonara-hook" in box.log()
    assert (box.root / ".bootstrap.failed").is_file()
    assert not [d for d in box.root.iterdir() if d.name.startswith(".staging")]


@macos
def test_an_archive_without_a_developer_id_signature_installs_nothing(box, releases, exes):
    # Intact ad-hoc signatures (the linker's) are not enough by default.
    data = ph.fake_zip(exes)
    r = releases({ph.ZIP_NAME: data, "SHA256SUMS": ph.sums_for(data)})
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    box.env.pop("SONARA_CODESIGN_REQUIREMENT", None)
    box.env.update(NO_START)
    p = run_bootstrap(box)
    assert p.returncode == 1, p.stdout + p.stderr
    assert not box.dest.exists()
    assert "is not signed with a Developer ID" in box.log()


@macos
def test_redirects_are_https_only_too(box):
    text = (ph.BIN / "sonara-bootstrap.sh").read_text(encoding="utf-8")
    assert '--proto "$protos" --proto-redir "$protos"' in text


@macos
def test_a_release_without_a_macos_archive_says_so(box, releases, exes):
    # A release of a version that has only the Windows zip (404 for ours).
    data = ph.fake_zip(exes)
    r = releases({"SHA256SUMS": ph.sums_for(data)})
    box.env["SONARA_RELEASE_BASE_URL"] = r.url
    box.env.update(NO_START)
    p = run_bootstrap(box)
    assert p.returncode == 1
    assert f"no macOS build for {ph.VERSION}" in box.log()
    assert not box.dest.exists()


@macos
def test_the_bootstrap_installs_from_a_file_url(box, exes, tmp_path):
    # The download is curl's: a local mirror (file://) works as a test base.
    data = ph.fake_zip(exes)
    rel = tmp_path / "mirror" / f"v{ph.VERSION}"
    rel.mkdir(parents=True)
    (rel / ph.ZIP_NAME).write_bytes(data)
    (rel / "SHA256SUMS").write_bytes(ph.sums_for(data))
    box.env["SONARA_RELEASE_BASE_URL"] = (tmp_path / "mirror").as_uri()
    box.env.update(NO_START)
    p = run_bootstrap(box)
    assert p.returncode == 0, p.stdout + p.stderr + box.log()
    for e in ph.EXES:
        assert os.access(box.dest / e, os.X_OK), e


@macos
def test_the_default_download_is_https_only(box):
    # Without the test override the bootstrap only speaks https to GitHub.
    text = (ph.BIN / "sonara-bootstrap.sh").read_text(encoding="utf-8")
    assert 'protos="=https"' in text
    assert "https://github.com/Maxaubert/Sonara/releases/download" in text
