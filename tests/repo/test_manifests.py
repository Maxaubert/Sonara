"""Validate the shipped plugin manifests as real JSON and assert every
hooks.json command points at the bin/sonara-hook-launch launcher under the
repo root (#202: the Rust runtime, no Python)."""
import importlib.util
import json
import re
import shutil
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[2]
PLUGIN_JSON = REPO_ROOT / ".claude-plugin" / "plugin.json"
MARKETPLACE_JSON = REPO_ROOT / ".claude-plugin" / "marketplace.json"
HOOKS_JSON = REPO_ROOT / "hooks" / "hooks.json"
LAUNCHER = REPO_ROOT / "bin" / "sonara-hook-launch"
RUNTIME_VERSION = REPO_ROOT / "bin" / "runtime-version"
BUMP_SCRIPT = REPO_ROOT / "packaging" / "bump_version.py"


def _load(path: Path) -> dict:
    assert path.is_file(), f"missing manifest: {path}"
    return json.loads(path.read_text(encoding="utf-8"))


def test_plugin_json_is_valid_and_named():
    data = _load(PLUGIN_JSON)
    assert isinstance(data, dict)
    assert data.get("name"), "plugin.json must declare a non-empty name"


def test_the_hook_launcher_exists():
    assert LAUNCHER.is_file(), f"missing hook launcher: {LAUNCHER}"


def _iter_hook_commands(data: dict):
    """Yield every 'command' string found anywhere in the hooks.json tree.

    hooks.json shape (Claude Code): {"hooks": {<EventName>: [ {"hooks":
    [ {"type":"command","command":"..."} ] } ] }}. We walk it generically so
    the test does not over-constrain the exact nesting.
    """
    def walk(node):
        if isinstance(node, dict):
            cmd = node.get("command")
            if isinstance(cmd, str):
                yield cmd
            for v in node.values():
                yield from walk(v)
        elif isinstance(node, list):
            for v in node:
                yield from walk(v)

    yield from walk(data)


def test_hooks_json_commands_point_at_the_hook_launcher():
    data = _load(HOOKS_JSON)
    commands = list(_iter_hook_commands(data))
    assert commands, "hooks.json declares no commands"

    for cmd in commands:
        # Commands use ${CLAUDE_PLUGIN_ROOT}/bin/sonara-hook-launch <Event>.
        assert "${CLAUDE_PLUGIN_ROOT}" in cmd, (
            f"command must use ${{CLAUDE_PLUGIN_ROOT}}: {cmd!r}"
        )
        # Resolve the plugin-root-relative path to this repo and assert it
        # points at the bash launcher, which execs the runtime's
        # sonara-hook.exe (or installs the runtime first).
        rel = cmd.split("${CLAUDE_PLUGIN_ROOT}", 1)[1].lstrip("/")
        # rel looks like 'bin/sonara-hook-launch" MessageDisplay' -> the path token.
        path_token = rel.split()[0].rstrip('"')
        resolved = REPO_ROOT / path_token
        assert resolved == LAUNCHER, f"command path {path_token!r} != bin/sonara-hook-launch"
        assert resolved.is_file(), f"hook command target does not exist: {resolved}"
        event = rel.split()[1]
        assert cmd == '"${CLAUDE_PLUGIN_ROOT}/bin/sonara-hook-launch" ' + event


def test_no_plugin_file_runs_python():
    # #202: hooks.json, bin/* and commands/*.md must not need Python.
    files = [HOOKS_JSON, *sorted((REPO_ROOT / "bin").iterdir()),
             *sorted((REPO_ROOT / "commands").glob("*.md"))]
    for f in files:
        text = f.read_text(encoding="utf-8").lower()
        assert not re.search(r"\bpython[w3]?(\.exe)?\b|\bpy -3\b|#!.*python", text), f.name


def test_bash_scripts_keep_lf_line_endings():
    # Git Bash runs these: a CR would end up in every command.
    for name in ("sonara-hook-launch", "sonara", "sonara-runtime.sh", "sonara-bootstrap.sh", "runtime-version"):
        assert b"\r" not in (REPO_ROOT / "bin" / name).read_bytes(), name


def test_the_launchers_are_executable_in_git():
    # macOS runs them by their shebang: git must keep mode 100755.
    import subprocess
    out = subprocess.run(["git", "ls-files", "-s", "bin/"], cwd=REPO_ROOT, capture_output=True, text=True)
    if out.returncode != 0:
        pytest.skip("not a git checkout")
    modes = {line.split("\t")[1]: line.split()[0] for line in out.stdout.splitlines()}
    for name in ("bin/sonara-hook-launch", "bin/sonara", "bin/sonara-bootstrap.sh"):
        assert modes.get(name) == "100755", (name, modes.get(name))


def test_the_plugin_says_it_runs_on_windows_and_macos():
    assert "Windows and macOS" in _load(PLUGIN_JSON)["description"]
    data = _load(MARKETPLACE_JSON)
    assert "Windows and macOS" in data["description"]
    assert "Windows and macOS" in data["plugins"][0]["description"]


def test_the_runtime_version_is_the_release_version():
    # The launcher downloads the release named here: it must be the one
    # release.yml publishes for this commit.
    assert RUNTIME_VERSION.read_bytes() == (_release_version() + "\n").encode()


def test_the_marketplace_serves_the_plugin_from_the_repo():
    # `/plugin marketplace add Maxaubert/Sonara`, then `/plugin install sonara@sonara`.
    data = _load(MARKETPLACE_JSON)
    assert data["name"] == "sonara"
    assert data["owner"]["name"]
    (plugin,) = data["plugins"]
    assert plugin["name"] == "sonara" == _load(PLUGIN_JSON)["name"]
    assert plugin["source"] == "./"
    assert plugin["repository"] == "https://github.com/Maxaubert/Sonara"


def test_every_phase1_event_is_hooked():
    """Phase 1 wires exactly these output events; assert each appears as a
    hooks.json key so none is silently unregistered."""
    data = _load(HOOKS_JSON)
    hooks = data.get("hooks", data)
    keys = set(hooks.keys()) if isinstance(hooks, dict) else set()
    required = {
        "MessageDisplay",
        "PreToolUse",
        "Notification",
        "Stop",
        "StopFailure",
        "UserPromptSubmit",
        "SessionStart",
        "SessionEnd",
    }
    missing = required - keys
    assert not missing, f"hooks.json is missing event hooks: {sorted(missing)}"


def _bump_module():
    spec = importlib.util.spec_from_file_location("bump_version", BUMP_SCRIPT)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _release_version() -> str:
    # The release version: Cargo.toml [workspace.package] (#248), read the way
    # release.yml reads it; test_release_zip imports this helper.
    return _bump_module().release_version(REPO_ROOT)


def test_every_version_file_carries_the_release_version():
    # release.yml publishes v<version> and refuses a mismatch; plugin updates
    # are keyed on the manifest version and the SDKs, the npm runtime package
    # and the Rust workspace ship from the same tag. bump_version.py owns the
    # one list of version files, so a new one is added there and checked here.
    versions = _bump_module().read_versions(REPO_ROOT)
    assert len(versions) >= 10, versions
    assert len(set(versions.values())) == 1, versions


def test_marketplace_declares_the_plugin_version_in_its_first_entry():
    plugins = _load(MARKETPLACE_JSON).get("plugins") or []
    assert plugins, "marketplace.json declares no plugins"
    assert plugins[0].get("version") == _release_version()


def _copy_version_files(mod, dest: Path) -> None:
    for rel in mod.all_paths():
        target = dest / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(REPO_ROOT / rel, target)


def test_bump_version_moves_every_version_file_and_lockfile(tmp_path):
    mod = _bump_module()
    _copy_version_files(mod, tmp_path)
    old = _release_version()
    before = {rel: (tmp_path / rel).read_bytes() for rel in mod.all_paths()}

    mod.bump(tmp_path, "9.8.7")

    assert set(mod.read_versions(tmp_path).values()) == {"9.8.7"}
    for rel in mod.all_paths():
        after = (tmp_path / rel).read_bytes()
        assert after != before[rel], f"{rel} was not bumped"
        # Only version strings change (line endings too stay as they were):
        # put the old one back and the file is byte for byte what it was.
        assert after.replace(b"9.8.7", old.encode()) == before[rel], rel
    # The workspace crates in Cargo.lock move, registry crates do not.
    lock = (tmp_path / "Cargo.lock").read_text(encoding="utf-8")
    assert 'name = "sonarad"\nversion = "9.8.7"' in lock
    assert (tmp_path / "bin" / "runtime-version").read_bytes() == b"9.8.7\n"


def test_the_player_demo_lockfile_follows_the_release_version():
    lock = _load(REPO_ROOT / "examples" / "player-demo" / "package-lock.json")
    for linked in ("../../clients/player", "../../clients/ts"):
        assert lock["packages"][linked]["version"] == _release_version(), linked


def test_the_release_version_is_the_cargo_workspace_version():
    # release.yml tags v<version> from `bump_version.py --check` (#248).
    mod = _bump_module()
    assert mod.RELEASE_SOURCE == "Cargo.toml"
    assert "Cargo.toml" in [rel for rel, _ in mod.VERSION_FILES]
    assert _release_version() == mod.read_versions(REPO_ROOT)["Cargo.toml"]


def test_no_python_package_carries_a_version_any_more():
    # src/sonara is gone (#248): the root pyproject.toml is dev config only.
    mod = _bump_module()
    # Ignored leftovers (__pycache__) can outlive the package in an old checkout,
    # so check what makes a package, not whether the folder exists.
    assert not (REPO_ROOT / "src" / "sonara" / "__init__.py").exists()
    assert "[project]" not in (REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8")
    assert not [rel for rel in mod.all_paths() if rel == "pyproject.toml" or rel.startswith("src/")]


def test_the_release_check_names_a_version_file_that_disagrees(tmp_path, capsys, monkeypatch):
    mod = _bump_module()
    _copy_version_files(mod, tmp_path)
    old = _release_version()
    plugin = tmp_path / ".claude-plugin" / "plugin.json"
    plugin.write_text(plugin.read_text(encoding="utf-8").replace(old, "9.9.9"), encoding="utf-8")
    with pytest.raises(ValueError, match="plugin.json"):
        mod.release_version(tmp_path)
    monkeypatch.setattr(mod, "REPO_ROOT", tmp_path)
    assert mod.main(["--check"]) == 1
    assert "plugin.json" in capsys.readouterr().err


def test_the_release_check_prints_the_version(capsys):
    mod = _bump_module()
    assert mod.main(["--check"]) == 0
    assert capsys.readouterr().out.strip() == _release_version()


def test_release_yml_reads_the_version_with_the_check():
    wf = (REPO_ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
    assert "python packaging/bump_version.py --check" in wf
    assert "pyproject" not in wf
    ci = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    assert "python packaging/bump_version.py --check" in ci


def test_bump_version_refuses_a_malformed_version(tmp_path):
    mod = _bump_module()
    _copy_version_files(mod, tmp_path)
    old = _release_version()
    for bad in ("1.2", "v1.2.3", "1.2.3.4", "01.2.3", "1.2.x"):
        with pytest.raises(ValueError):
            mod.bump(tmp_path, bad)
    assert set(mod.read_versions(tmp_path).values()) == {old}


def test_sdk_packages_ship_the_mit_licence():
    # The published clients carry Sonara's MIT text: npm takes LICENSE from
    # `files`, setuptools picks up a LICENSE next to pyproject.toml.
    root = (REPO_ROOT / "LICENSE").read_text(encoding="utf-8").splitlines()
    for rel in ("clients/ts", "clients/player", "clients/python"):
        copy = REPO_ROOT / rel / "LICENSE"
        assert copy.is_file(), f"{rel}/LICENSE missing"
        assert copy.read_text(encoding="utf-8").splitlines() == root, f"{rel}/LICENSE differs from LICENSE"
    for rel in ("clients/ts", "clients/player"):
        files = _load(REPO_ROOT / rel / "package.json")["files"]
        assert "LICENSE" in files, rel


def test_player_has_no_runtime_dependencies():
    # Spec R6: the JS packages ship without runtime dependencies; the player
    # only asks for React as a peer (the headless controller needs nothing).
    pkg = _load(REPO_ROOT / "clients" / "player" / "package.json")
    assert not pkg.get("dependencies")
    assert set(pkg.get("peerDependencies", {})) == {"react"}
    assert pkg["peerDependenciesMeta"]["react"]["optional"] is True


def test_manifests_have_no_em_dash():
    # User-facing text never uses em-dashes (#45); the manifests are shown in
    # the plugin marketplace UI.
    for name in ("plugin.json", "marketplace.json"):
        raw = (REPO_ROOT / ".claude-plugin" / name).read_text(encoding="utf-8")
        text = json.dumps(json.loads(raw), ensure_ascii=False)
        assert "\u2014" not in text, name


def test_hooks_json_has_no_redundant_registrations():
    # DC9: idle_prompt produced no message, so it is not registered (each
    # extra entry only spawned a hook process).
    hooks = _load(HOOKS_JSON)["hooks"]
    assert [e["matcher"] for e in hooks["Notification"]] == ["permission_prompt"]


def test_claude_code_waits_only_for_the_hook_of_a_decision():
    # Every tool call waited for bash and the hook, for a notice that is
    # silent by default. Matchers stay free of lookarounds: Antigravity
    # imports this file.
    decision, notice = _load(HOOKS_JSON)["hooks"]["PreToolUse"]
    assert decision["matcher"] == "AskUserQuestion|ExitPlanMode"
    assert notice["matcher"] == ""
    (d,), (n,) = decision["hooks"], notice["hooks"]
    assert d["command"].endswith(" PreToolUse") and "async" not in d
    assert n["command"].endswith(" ToolNotice") and n["async"] is True


def test_codex_plugin_manifest_and_hooks_are_valid():
    data = _load(REPO_ROOT / ".codex-plugin" / "plugin.json")
    assert data["name"] == "sonara"
    assert data["version"] == _release_version()
    # Without this entry Codex runs hooks/hooks.json, whose events name no host.
    assert data["hooks"] == "./codex/hooks.json"
    hooks = _load(REPO_ROOT / "codex" / "hooks.json")["hooks"]
    for event, groups in hooks.items():
        for group in groups:
            (h,) = group["hooks"]
            sent = h["command"].rsplit(" ", 1)[1]
            assert sent == ("ToolNotice" if h.get("async") else event)
            assert h["command"] == f'"${{PLUGIN_ROOT}}/bin/sonara-hook-launch" --host codex {sent}'
            # Codex runs hooks with PowerShell on Windows: no other form worked.
            assert h["commandWindows"] == (
                f'& "$env:PLUGIN_ROOT/bin/sonara-hook-launch.cmd" --host codex {sent}')
    assert set(hooks) == {"SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse",
                          "PermissionRequest", "Stop", "Interrupt", "SessionEnd"}
    # Codex waits for a hook that is not async: only the tools that are read.
    read, notice = hooks["PreToolUse"]
    for tool in ("request_user_input", "request_user_input_async", "send_message_to_user_async"):
        assert re.search(read["matcher"], tool), tool
    assert not re.search(read["matcher"], "Bash")
    assert notice["matcher"] == "" and notice["hooks"][0]["async"] is True
    # An async question returns at once: its end is no answer.
    (answer,) = hooks["PostToolUse"]
    assert not re.search(answer["matcher"], "request_user_input_async")
    # Codex allows these two 3 seconds at most.
    assert all(hooks[e][0]["hooks"][0]["timeout"] <= 3 for e in ("Interrupt", "SessionEnd"))


def test_antigravity_plugin_manifest_and_root_hooks_are_valid():
    agy_manifest = REPO_ROOT / ".antigravity-plugin" / "plugin.json"
    data = _load(agy_manifest)
    assert data.get("name") == "sonara"
    assert data.get("version") == _release_version()
    assert "\u2014" not in json.dumps(data, ensure_ascii=False)

    root_hooks = _load(REPO_ROOT / "hooks.json")
    assert "sonara" in root_hooks and isinstance(root_hooks["sonara"], dict)
    sonara = root_hooks["sonara"]
    required = {"SessionStart", "PreInvocation", "PreToolUse", "PostToolUse", "Stop"}
    assert required <= set(sonara.keys())
    for event in required:
        cmds = list(_iter_hook_commands(sonara[event]))
        assert cmds == [f'"bin/sonara-hook-launch" --host agy {event}'], (event, cmds)
    # PreToolUse only matches ask_question so an observer hook never touches
    # permission prompts for command or file tools.
    assert [e["matcher"] for e in sonara["PreToolUse"]] == ["ask_question"]
    assert [e["matcher"] for e in sonara["PostToolUse"]] == ["*"]

    assert (REPO_ROOT / "bin" / "sonara-hook-launch.cmd").is_file()
    assert (REPO_ROOT / "bin" / "sonara.cmd").is_file()
    # Claude Code loads a plugin's root skills/ folder: the Antigravity
    # command skills there showed up next to the same slash commands.
    assert not (REPO_ROOT / "skills").exists()
    assert data["skills"] == ["./antigravity/skills"]
    for verb in ("start", "doctor", "settings", "uninstall"):
        skill = REPO_ROOT / "antigravity" / "skills" / f"sonara-cmd-{verb}" / "SKILL.md"
        assert skill.is_file(), skill
        text = skill.read_text(encoding="utf-8")
        assert f"name: sonara-cmd-{verb}" in text
        assert "description:" in text
        assert "\u2014" not in text
        # The doctor checks the hooks.json of the host named here.
        assert f'PLUGIN_ROOT="<plugin_root>" "<plugin_root>/bin/sonara" {verb}' in text
