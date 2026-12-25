"""The local gate script (packaging/gate.py, #256): which gates a set of
changed paths needs, which crates a quick run tests, and that CI keeps the
job names the branch protection requires."""
from __future__ import annotations

import importlib.util
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]


def _module():
    spec = importlib.util.spec_from_file_location("gate", REPO / "packaging" / "gate.py")
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


gate = _module()


def test_a_docs_only_change_runs_only_the_python_checks():
    assert gate.select(["docs/README.md", "CLAUDE.md"]) == ["python"]


def test_nothing_changed_runs_nothing():
    assert gate.select([]) == []


def test_a_crate_source_change_runs_rust_and_conformance():
    assert gate.select(["crates/sonara-core/src/assembler.rs"]) == ["rust", "conformance", "python"]


def test_a_dependency_change_also_runs_deny_and_notices():
    got = gate.select(["crates/sonara-engine/Cargo.toml"])
    assert got == ["rust", "deps", "conformance", "python", "embed"]


def test_the_settings_page_runs_the_e2e_tests():
    for path in ("crates/sonarad/assets/settings/script.js", "crates/sonarad/src/settings_page.rs",
                 "crates/sonarad/src/config.rs", "tests/e2e/test_sonarad_settings_e2e.py"):
        assert "e2e" in gate.select([path]), path


def test_a_version_bump_runs_every_gate_but_the_e2e_and_earcons():
    got = gate.select(gate.bump_version.all_paths())
    assert got == ["rust", "deps", "conformance", "python", "sdk", "embed"]


def test_client_and_packaging_changes_run_the_sdk_gates():
    for path in ("clients/ts/src/client.ts", "clients/python/src/sonara_client/client.py",
                 "packaging/npm-runtime/index.js", "packaging/smoke/run-node.mjs",
                 "packaging/requirements-publish.txt"):
        assert "sdk" in gate.select([path]), path


def test_the_plugin_scripts_run_conformance():
    for path in ("bin/sonara-hook-launch", "bin/sonara-bootstrap.ps1", "bin/sonara-bootstrap.sh", "hooks/hooks.json",
                 "conformance/core/test_instance.py", "packaging/release_zip.py"):
        assert "conformance" in gate.select([path]), path


def test_earcon_sources_run_the_earcon_check():
    assert "earcons" in gate.select(["packaging/sounds/build_earcons.py"])
    assert "earcons" in gate.select(["crates/sonara-agent/sounds/done.wav"])


def test_golden_fixtures_run_the_rust_tests():
    assert "rust" in gate.select(["tests/fixtures/text_rules/cases.json"])


# A small workspace: core <- reader <- sonarad, and log on its own, at a
# root in this platform's path form (C:\\repo on Windows, /repo elsewhere).
ROOT = Path(Path.cwd().anchor) / "repo"


def _pkg(short, name, deps):
    return {"id": f"{short} 0.1.0 (path+{(ROOT / 'crates' / name).as_uri()})", "name": name,
            "manifest_path": str(ROOT / "crates" / name / "Cargo.toml"),
            "dependencies": [{"name": d} for d in deps]}


_PACKAGES = [_pkg("core", "sonara-core", []),
             _pkg("reader", "sonara-reader", ["sonara-core", "serde"]),
             _pkg("d", "sonarad", ["sonara-reader"]),
             _pkg("log", "sonara-log", [])]
META = {
    "workspace_root": str(ROOT),
    "workspace_members": [p["id"] for p in _PACKAGES],
    "packages": _PACKAGES,
}


def test_quick_tests_the_changed_crate_and_every_crate_that_depends_on_it():
    got = gate.affected_crates(["crates/sonara-core/src/lib.rs"], META)
    assert got == ["sonara-core", "sonara-reader", "sonarad"]


def test_quick_tests_only_a_leaf_crate_when_only_it_changed():
    assert gate.affected_crates(["crates/sonarad/src/main.rs"], META) == ["sonarad"]


@pytest.mark.parametrize("path", ["Cargo.toml", "Cargo.lock", ".cargo/config.toml",
                                  "tests/fixtures/text_rules/cases.json"])
def test_quick_tests_the_whole_workspace_when_a_shared_file_changed(path):
    assert gate.affected_crates([path], META) is None


def test_ci_keeps_the_required_check_names():
    yaml = pytest.importorskip("yaml")
    ci = yaml.safe_load((REPO / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8"))
    assert sorted(ci["jobs"]) == sorted(gate.REQUIRED_CHECKS + gate.ADVISORY_CHECKS)
    assert not set(gate.REQUIRED_CHECKS) & set(gate.ADVISORY_CHECKS)


def test_the_executables_carry_this_platforms_suffix():
    want = ".exe" if sys.platform == "win32" else ""
    assert gate.EXE == want
    env = gate._debug_env()
    assert Path(env["SONARAD"]).name == "sonarad" + want
    assert Path(env["SONARA_HOOK"]).name == "sonara-hook" + want


def _labels(gate_name):
    return [step[0] for step in gate.steps_for(gate_name, None, False)]


def test_the_sdk_gate_runs_every_step_of_the_ci_clients_job(monkeypatch):
    monkeypatch.setattr(gate, "_on_windows", lambda: True)
    labels = _labels("sdk")
    for want in ("stage runtime DLLs", "examples/player-demo: npm ci", "examples/player-demo: build",
                 "Python smoke host", "packages: build, check, publish dry run"):
        assert want in labels, want
    assert labels.index("stage runtime DLLs") < labels.index("npm-runtime: build")
    host = next(s for s in gate.steps_for("sdk", None, False) if s[0] == "Python smoke host")
    assert Path(host[3]["SONARA_RUNTIME"]).name == "sonarad" + gate.EXE


def test_the_sdk_gate_skips_the_windows_only_steps_on_macos(monkeypatch):
    monkeypatch.setattr(gate, "_on_windows", lambda: False)
    labels = _labels("sdk")
    assert not [x for x in labels if "npm-runtime" in x or x.startswith("packages:")]
    assert "Node smoke host" not in labels
    for want in ("clients/ts: test", "clients/player: test", "examples/player-demo: build",
                 "clients/python tests", "Python smoke host"):
        assert want in labels, want


def test_the_sdk_gate_keeps_every_step_on_windows(monkeypatch):
    monkeypatch.setattr(gate, "_on_windows", lambda: True)
    labels = _labels("sdk")
    for want in ("npm-runtime: build", "npm-runtime: test", "Node smoke host",
                 "packages: build, check, publish dry run"):
        assert want in labels, want
    assert labels.index("npm-runtime: build") < labels.index("Node smoke host") < labels.index("Python smoke host")


def test_the_sdk_triggers_cover_the_player_demo_and_the_python_host():
    for path in ("examples/player-demo/src/App.tsx", "packaging/smoke/python_host.py"):
        assert "sdk" in gate.select([path]), path


def test_the_e2e_gate_fails_when_playwright_is_missing_instead_of_skipping():
    steps = gate.steps_for("e2e", None, False)
    labels = [s[0] for s in steps]
    assert labels.index("playwright installed") < labels.index("tests/e2e")
    check = steps[labels.index("playwright installed")][1]
    assert "playwright" in " ".join(check)


def test_runtime_sdk_and_doc_changes_run_the_embedder_suite():
    for path in ("crates/sonarad/src/main.rs", "crates/sonara-reader/src/worker.rs", "clients/ts/src/client.ts",
                 "clients/python/src/sonara_client/discovery.py", "docs/protocol-v1.md", "docs/bundling.md",
                 "tests/embed/support.py", "packaging/release_zip.py"):
        assert "embed" in gate.select([path]), path
    assert "embed" not in gate.select(["crates/sonara-agent/src/lib.rs"])


def test_the_embed_gate_builds_the_release_zip_inputs_and_points_at_the_release_runtime():
    steps = gate.steps_for("embed", None, False)
    build = steps[0][1]
    for exe in ("sonarad", "sonara-hook", "sonara-cli"):
        assert exe in build, exe
    assert "--release" in build
    suite = next(s for s in steps if s[0] == "tests/embed")
    assert Path(suite[3]["SONARAD"]).parts[-2:] == ("release", "sonarad" + gate.EXE)


def _load(rel):
    spec = importlib.util.spec_from_file_location(Path(rel).stem + "_under_test", REPO / rel)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod  # dataclasses look their module up
    spec.loader.exec_module(mod)
    return mod


def _built(folder):
    """Stand-ins for the three built programs in ``folder``."""
    folder.mkdir(parents=True)
    for name in ("sonarad", "sonara-hook", "sonara"):
        (folder / (name + gate.EXE)).write_bytes(b"x")
    return folder


def test_every_step_uses_the_programs_cargo_built_into_its_target_folder(monkeypatch, tmp_path):
    monkeypatch.setattr(gate, "_on_windows", lambda: True)
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path))
    for name, build in (("conformance", "debug"), ("e2e", "debug"), ("sdk", "release"), ("embed", "release")):
        used = 0
        for label, argv, _cwd, env in gate.steps_for(name, None, False):
            for value in [v for k, v in env.items() if k != "PYTHONPATH"] + argv:
                assert not value.startswith("target/"), (name, label, value)
                assert not Path(value).is_relative_to(REPO / "target"), (name, label, value)
                used += Path(value).is_relative_to(tmp_path / build)
        assert used, name


def test_a_relative_target_folder_is_in_the_repository_as_for_cargo(monkeypatch):
    monkeypatch.setenv("CARGO_TARGET_DIR", "out")
    assert Path(gate._debug_env()["SONARAD"]).parent == REPO / "out" / "debug"
    monkeypatch.delenv("CARGO_TARGET_DIR")
    assert Path(gate._debug_env()["SONARAD"]).parent == REPO / "target" / "debug"


def test_the_test_suites_find_the_programs_in_cargos_target_folder(monkeypatch, tmp_path):
    for name in ("SONARAD", "SONARA_HOOK"):
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path))
    harness = _load("conformance/harness.py")
    client = _load("clients/python/tests/conftest.py")
    embed = _load("tests/embed/support.py")
    # Nothing built there yet: a build left in <repo>/target is not used.
    assert (harness.find_sonarad(), harness.find_hook()) == (None, None)
    assert (client.find_sonarad(), embed.find_runtime()) == (None, None)
    exes = _built(tmp_path / "release")
    sonarad = exes / ("sonarad" + gate.EXE)
    assert harness.find_sonarad() == sonarad
    assert harness.find_hook() == exes / ("sonara-hook" + gate.EXE)
    assert client.find_sonarad() == sonarad
    assert embed.find_runtime() == sonarad


def test_the_node_tests_find_the_runtime_in_cargos_target_folder(tmp_path):
    node = shutil.which("node")
    if node is None:
        pytest.skip("node is not installed")
    sonarad = _built(tmp_path / "debug") / ("sonarad" + gate.EXE)
    env = {k: v for k, v in os.environ.items() if k != "SONARAD"}
    helpers = (REPO / "clients" / "ts" / "test" / "helpers.mjs").as_uri()
    code = "import({0!r}).then((m) => console.log(m.findSonarad()))".format(helpers)
    out = subprocess.run([node, "-e", code], env={**env, "CARGO_TARGET_DIR": str(tmp_path)},
                         capture_output=True, text=True, check=True).stdout
    assert Path(out.strip()) == sonarad


def test_the_packaging_scripts_default_to_the_runtime_in_cargos_target_folder(monkeypatch, tmp_path):
    monkeypatch.setenv("CARGO_TARGET_DIR", str(tmp_path))
    where = re.escape(str(tmp_path / "release"))
    with pytest.raises(SystemExit, match=where):
        _load("packaging/build_packages.py").main(["--out", str(tmp_path / "out")])
    release_zip = _load("packaging/release_zip.py")
    used = []
    monkeypatch.setattr(release_zip, "build_archive", lambda exe, *a: used.append(exe) or exe)
    monkeypatch.setattr(release_zip, "write_sums", lambda *a: None)
    release_zip.main(["--platform", "win-x64", "--out", str(tmp_path / "dist")])
    assert used == [tmp_path / "release" / "sonarad.exe"]


def test_the_npm_runtime_build_reads_cargos_target_folder(tmp_path):
    node = shutil.which("node")
    if node is None:
        pytest.skip("node is not installed")
    script = REPO / "packaging" / "npm-runtime" / "scripts" / "build.mjs"
    # Nothing is built there, so it stops before it writes anything.
    p = subprocess.run([node, str(script)], env={**os.environ, "CARGO_TARGET_DIR": str(tmp_path)},
                       capture_output=True, text=True)
    assert p.returncode == 1
    assert str(tmp_path / "release" / "sonarad.exe") in p.stderr, p.stderr
