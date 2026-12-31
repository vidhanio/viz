"""Select a single Blood invocation, including consumers of shared fixtures."""

import os
from pathlib import Path
import subprocess
import sys

ALL = ["app", "pkg", "src", "tools/lab"]
PURE = {"src/client", "src/server", "src/contract"}


def git(*args):
    return subprocess.check_output(["git", *args], stderr=subprocess.DEVNULL).decode()


def changed():
    tracked = git("diff", "--name-only", "--no-renames", "-z", "HEAD")
    new = git("ls-files", "--others", "--exclude-standard", "-z")
    packages = set()
    for name in (tracked + new).split("\0"):
        if not name:
            continue
        file = Path(name)
        package = str(file.parent)
        if file.suffix != ".blood" or file.name == "package.blood":
            return ALL
        if package in PURE:
            packages.add("tools/lab")
            if package in {"src/server", "src/contract"}:
                packages.add("src/runtime")
            if package == "src/contract":
                packages.add("src/transport")
        elif package not in {"tools/lab", "src/cli"}:
            return ALL
        packages.add(package)
    return sorted(packages) or ALL


target = sys.argv[1]
paths = ALL
revision = "export"
try:
    if Path(".git").exists():
        revision = git("describe", "--always", "--dirty").strip()
        if target == "changed":
            paths = changed()
except (OSError, subprocess.CalledProcessError, UnicodeError):
    paths = ALL

if target not in {"all", "changed"}:
    if not Path(target).exists() or target.startswith("-"):
        sys.exit(f"expected a package or file path, got {target!r}")
    paths = [target]

os.environ["LAB_REVISION"] = revision
args = ["blood", "test"]
if target == "changed" or (target != "all" and not target.endswith("_tests.blood")):
    args.append("--all-reaching")
print(*args, *paths, flush=True)
os.execvp("blood", [*args, *paths])
