"""packaging/release_gate.py: release.yml releases a push once CI's required
jobs passed, whatever an advisory job did, and ci.yml warns about a code
change without a version bump."""
from __future__ import annotations

import importlib.util
import subprocess
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]
WORKFLOWS = REPO / ".github" / "workflows"


def _module():
    spec = importlib.util.spec_from_file_location("release_gate", REPO / "packaging" / "release_gate.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


gate = _module()
REQUIRED = gate.gate.REQUIRED_CHECKS
ADVISORY = gate.gate.ADVISORY_CHECKS


def _jobs(**changed):
    return {**{name: "success" for name in REQUIRED + ADVISORY}, **changed}


def _workflow(name):
    yaml = pytest.importorskip("yaml")
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def _run(tmp_path, capsys, command, text):
    path = tmp_path / "in.txt"
    path.write_text(text, encoding="utf-8")
    assert gate.main([command, str(path)]) == 0
    return capsys.readouterr()


@pytest.mark.parametrize("conclusion", ["failure", "cancelled", "timed_out"])
def test_a_red_advisory_job_does_not_block_the_release(tmp_path, capsys, conclusion):
    lines = "".join(f"{n}\t{c}\n" for n, c in _jobs(macos=conclusion).items())
    got = _run(tmp_path, capsys, "jobs", lines)
    assert got.out == "pass=true\n"
    assert "::warning::" in got.err and "macos" in got.err and conclusion in got.err


@pytest.mark.parametrize("name", REQUIRED)
def test_a_required_job_that_did_not_succeed_blocks_the_release(tmp_path, capsys, name):
    for jobs in (_jobs(**{name: "failure"}), _jobs(**{name: "cancelled"}), _jobs(**{name: "skipped"}),
                 {n: c for n, c in _jobs().items() if n != name}):
        lines = "".join(f"{n}\t{c}\n" for n, c in jobs.items())
        got = _run(tmp_path, capsys, "jobs", lines)
        assert got.out == "pass=false\n"
        assert name in got.err


def test_an_empty_job_list_blocks_the_release(tmp_path, capsys):
    assert _run(tmp_path, capsys, "jobs", "").out == "pass=false\n"


def test_the_release_waits_for_the_required_jobs_not_for_the_whole_ci_run():
    prepare = _workflow("release.yml")["jobs"]["prepare"]
    assert "workflow_run.conclusion" not in prepare["if"]
    for kept in ("workflow_run.event == 'push'", "head_repository.full_name == github.repository"):
        assert kept in prepare["if"]
    assert prepare["permissions"]["actions"] == "read"
    steps = prepare["steps"]
    ci = next(i for i, s in enumerate(steps) if s.get("id") == "ci")
    changes = next(i for i, s in enumerate(steps) if s.get("id") == "changes")
    assert ci < changes
    assert "packaging/release_gate.py jobs" in steps[ci]["run"]
    assert "github.event.workflow_run.id" in str(steps[ci]["env"])
    assert steps[changes]["if"] == "steps.ci.outputs.pass != 'false'"
    # Every later step hangs on what "Changes" decided.
    assert all("steps.changes.outputs.release" in s["if"] for s in steps[changes + 1:])


def test_a_code_change_without_a_bump_is_a_warning(tmp_path, capsys, monkeypatch):
    monkeypatch.setattr(gate, "tag_exists", lambda tag: True)
    got = _run(tmp_path, capsys, "bump", "docs/README.md\ncrates/sonarad/src/main.rs\n")
    assert "::warning::" in got.out and "packaging/bump_version.py" in got.out


def test_no_bump_warning_for_docs_or_for_a_new_version(tmp_path, capsys, monkeypatch):
    monkeypatch.setattr(gate, "tag_exists", lambda tag: True)
    assert _run(tmp_path, capsys, "bump", "docs/a.png\nREADME.md\n.github/workflows/ci.yml\n").out == ""
    monkeypatch.setattr(gate, "tag_exists", lambda tag: False)
    assert _run(tmp_path, capsys, "bump", "crates/sonarad/src/main.rs\n").out == ""


def test_the_tag_lookup_asks_git(tmp_path, monkeypatch):
    def git(*args):
        subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false",
                        "-c", "tag.gpgsign=false", *args], cwd=tmp_path, check=True, capture_output=True)
    git("init")
    git("commit", "--allow-empty", "-m", "x")
    git("tag", "v1.2.3")
    monkeypatch.setattr(gate, "REPO_ROOT", tmp_path)
    assert gate.tag_exists("v1.2.3")
    assert not gate.tag_exists("v1.2.4")


def test_ci_and_release_sort_changed_files_the_same_way():
    release = (WORKFLOWS / "release.yml").read_text(encoding="utf-8")
    assert "grep -v -E '" + gate.NOT_RELEASED + "'" in release
    check = _workflow("ci.yml")["jobs"]["check"]["steps"]
    step = next(s for s in check if "packaging/release_gate.py bump" in s.get("run", ""))
    assert step["if"] == "github.event_name == 'pull_request'"
    # The merge commit's parents and the release tags.
    assert check[0]["with"]["fetch-depth"] == 0


def test_the_e2e_job_cannot_pass_by_skipping():
    steps = _workflow("ci.yml")["jobs"]["e2e"]["steps"]
    runs = [s.get("run", "") for s in steps]
    suite = next(i for i, r in enumerate(runs) if "pytest tests/e2e" in r)
    before = "\n".join(runs[:suite])
    for want in ("import playwright", "cargo build -p sonarad", "playwright install chromium", "--group e2e"):
        assert want in before, want
