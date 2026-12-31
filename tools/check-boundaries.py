"""Check Blood's resolved workspace edges. blood check enforces actual imports."""

import json
from pathlib import Path
import re
import subprocess

ALLOWED = {
    "acp": {"jsonrpc"},
    "discord": {"ratelimit"},
    "viz.contract": set(),
    "viz.server": {"decimal", "viz.contract"},
    "viz.client": {"decimal", "viz.contract"},
    "viz.transport": {"viz.contract"},
    "viz.runtime": {"acp", "cache", "config", "image", "schedule", "time", "toml", "viz.server", "viz.contract", "viz.transport"},
    "viz.connection": {"viz.client", "viz.contract", "viz.transport"},
    "viz.cli": {"viz.client", "viz.connection"},
    "viz": {"viz.runtime", "viz.cli"},
}
ALLOWED["lab"] = (set(ALLOWED) - {"viz"}) | {"sql", "sql.sqlite"}
ALLOWED["verify"] = set()
PINNED = {"cache": set(), "config": {"toml"}, "decimal": set(), "image": set(), "jsonrpc": set(), "ratelimit": set(), "schedule": set(), "time": set(), "toml": set(), "sql": set(), "sql.sqlite": {"sql", "bsqlite"}, "bsqlite": set()}
ALLOWED["viz.runtime"].update({"sql", "sql.sqlite"})
PURE = {"acp", "discord", "viz.contract", "viz.client", "viz.server"}

paths = {name: Path("src", name.removeprefix("viz.")) for name in ALLOWED}
paths.update(acp=Path("pkg/acp"), discord=Path("pkg/discord"), viz=Path("."), lab=Path("tools/lab"), verify=Path("vendor/verify"))

# Require explicit membership so a new package cannot silently skip review.
workspace = re.sub(r"//[^\n]*", "", Path("workspace.blood").read_text())
members = set(re.findall(r'"([^"]+)"', re.search(r"members\s*:\s*\[([^]]*)", workspace)[1]))
if members != set(map(str, paths.values())):
    raise SystemExit("workspace.blood members disagree with the package policy")

for root in map(Path, ("app", "pkg", "src", "tools")):
    for manifest in root.rglob("package.blood"):
        if manifest.parent not in paths.values():
            raise SystemExit(f"{manifest}: unexpected package")

# Checking every allowed node closes the graph transitively, including test edges.
# verify's own upstream tests are outside our test targets.
for name, path in paths.items():
    info = json.loads(subprocess.check_output(["blood", "--json", "pkg", "info", name]))
    if info["source"] != {"kind": "workspace", "path": str(path)}:
        raise SystemExit(f"{name}: expected workspace member at {path}")
    forbidden = set(info["deps"]) - ALLOWED[name]
    forbidden |= set(info.get("test_deps", [])) - ALLOWED[name] - {"verify"}
    if forbidden:
        raise SystemExit(f"{name}: forbidden dependencies: {sorted(forbidden)}")
    if name not in PURE | {"verify"}:
        continue
    # Blood 0.0.27 reports [] even for omitted caps, which allow local host
    # access. Check the package field separately from nested Dep fields.
    manifest = re.sub(r"//[^\n]*", "", (path / "package.blood").read_text())
    package_fields = re.sub(r"Dep\s*\{[^{}]*\}", "", manifest)
    if name in {"acp", "discord"} and re.search(r"\bsrc\s*:", package_fields):
        raise SystemExit(f"{name} sources must be local to {path}")
    explicit = re.search(r"\bcaps\s*:\s*\[\s*\]", package_fields)
    if not explicit or info.get("caps") != [] or info["allow_ffi"]:
        raise SystemExit(f"{name}: expected caps: [] and no FFI")
    if name == "verify":
        continue

    # pkg info omits test_caps. Also, caps do not cover caller-supplied
    # services or dbg. Apply this conservative guard to tests and sources.
    for file in path.rglob("*.blood"):
        source = re.sub(r"//[^\n]*", "", file.read_text())
        blocked = re.search(
            r"\b(?:ffi|allow_ffi|allow_callbacks)\s*:|\btest_caps\s*:\s*\[(?!\s*\])"
            r"|\bstd\s*\.\s*(?:sys|os|tasks|perf|Unsafe)\b|\bextern\b|@export\b|\bdbg\s*\(",
            source,
        )
        if blocked:
            raise SystemExit(f"{file}: host access or FFI forbidden: {blocked[0]}")

# Check external packages as well as workspace edges.
for name, deps in PINNED.items():
    info = json.loads(subprocess.check_output(["blood", "--json", "pkg", "info", name]))
    source = info["source"]
    if name in {"cache", "decimal", "image", "jsonrpc", "ratelimit", "toml"} and info["caps"]:
        raise SystemExit(f"{name}: expected pure dependency")
    if (source.get("url") != "https://github.com/anomalyco/blood.git"
            or source.get("commit") != "635fdfc3b31d20361847ba01d5da6d3fd8193937"
            or set(info["deps"]) != deps or info["allow_ffi"]):
        raise SystemExit(f"{name}: unexpected pinned dependency")
