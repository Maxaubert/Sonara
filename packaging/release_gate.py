"""Decisions the workflows make about a release.

Usage: python packaging/release_gate.py jobs FILE
       python packaging/release_gate.py bump FILE

jobs (release.yml): FILE lists the jobs of the ci.yml run, one
`<name><tab><conclusion>` per line. Prints `pass=true` when every job in
gate.py's REQUIRED_CHECKS succeeded, else `pass=false` (for GITHUB_OUTPUT).
An advisory job that did not succeed is only a warning: the run's own
conclusion would let it block every release.

bump (ci.yml, on a PR): FILE lists the changed paths. Warns when they
include code but the release v<version> exists already, which release.yml
would refuse after the merge. A warning, so stacked PRs can share one bump.
"""
from __future__ import annotations

import importlib.util
import re
import subprocess
import sys
from pathlib import Path
from typing import Dict, List

REPO_ROOT = Path(__file__).resolve().parent.parent

# Changed paths that need no release (docs and repo tooling): the "Changes"
# step of release.yml uses the same pattern.
NOT_RELEASED = r"\.md$|^docs/|^\.github/"


def _load(name: str):
    spec = importlib.util.spec_from_file_location(name, REPO_ROOT / "packaging" / (name + ".py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


gate = _load("gate")


def jobs(lines: List[str]) -> bool:
    """Whether the required jobs all succeeded; says on stderr what did not."""
    conclusions: Dict[str, str] = {}
    for line in lines:
        name, _, conclusion = line.partition("\t")
        conclusions[name] = conclusion or "unfinished"
    red = ["{0} ({1})".format(n, conclusions.get(n, "missing")) for n in gate.REQUIRED_CHECKS
           if conclusions.get(n) != "success"]
    if red:
        print("::notice::No release: CI's required jobs did not all succeed: {0}".format(", ".join(red)),
              file=sys.stderr)
        return False
    for name in gate.ADVISORY_CHECKS:
        if conclusions.get(name) != "success":
            print("::warning::Releasing although the advisory CI job {0} did not succeed ({1})".format(
                name, conclusions.get(name, "missing")), file=sys.stderr)
    return True


def tag_exists(tag: str) -> bool:
    return subprocess.run(["git", "rev-parse", "-q", "--verify", "refs/tags/" + tag], cwd=str(REPO_ROOT),
                          capture_output=True).returncode == 0


def bump(paths: List[str]) -> None:
    if all(re.search(NOT_RELEASED, p) for p in paths):
        return
    version = gate.bump_version.release_version()
    if tag_exists("v" + version):
        print("::warning::This PR changes code, but v{0} is released already, so it would not ship after the merge. "
              "Run: python packaging/bump_version.py <version> (patch for a fix, minor for a feature)".format(version))


def main(argv: List[str]) -> int:
    if len(argv) != 2 or argv[0] not in ("jobs", "bump"):
        print("\n".join(__doc__.strip().splitlines()[2:4]), file=sys.stderr)
        return 2
    lines = [x for x in Path(argv[1]).read_text(encoding="utf-8").splitlines() if x.strip()]
    if argv[0] == "jobs":
        print("pass=true" if jobs(lines) else "pass=false")
    else:
        bump(lines)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
