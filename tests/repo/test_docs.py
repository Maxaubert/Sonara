"""Checks on the docs and on tracked text files that no other suite reads."""
from __future__ import annotations

import re
import subprocess
from pathlib import Path

import pytest

REPO = Path(__file__).resolve().parents[2]


def test_no_tracked_file_holds_merge_conflict_markers():
    out = subprocess.run(["git", "grep", "-n", "-I", "-E", "^(<{7}|>{7}|[|]{7}) "], cwd=REPO,
                         capture_output=True, text=True, encoding="utf-8")
    if out.returncode > 1:
        pytest.skip("not a git checkout")
    assert out.stdout == ""


def test_the_protocol_doc_names_the_minor_the_runtime_speaks():
    code = (REPO / "crates" / "sonarad" / "src" / "protocol" / "mod.rs").read_text(encoding="utf-8")
    minor = re.search(r"PROTOCOL_MINOR: \w+ = (\d+);", code).group(1)
    doc = (REPO / "docs" / "protocol-v1.md").read_text(encoding="utf-8")
    assert re.findall(r"The runtime speaks 1\.(\d+)", doc) == [minor]
    assert re.findall(r"^\| 1\.(\d+) \|", doc, re.M)[-1] == minor
