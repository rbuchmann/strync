#!/usr/bin/env python3
"""Write THIRD_PARTY.md: every crate built into strync, with its full licence texts.

Run after changing dependencies: python3 tools/third_party.py
"""
import collections, json, pathlib, re, subprocess, sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
TARGETS = ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"]
NAMES = re.compile(r"(licen[sc]e|copying|copyright|notice|unlicense|ofl|ufl)", re.I)

packages, edges = {}, collections.defaultdict(set)
for target in TARGETS:
    meta = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target], cwd=ROOT))
    packages |= {p["id"]: p for p in meta["packages"]}
    for n in meta["resolve"]["nodes"]:
        edges[n["id"]] |= {d["pkg"] for d in n["deps"] if any(k["kind"] is None for k in d["dep_kinds"])}

used, todo = set(), [i for i, p in packages.items() if p["name"] == "strync"]
while todo:
    i = todo.pop()
    if i not in used:
        used.add(i)
        todo += edges[i]
crates = sorted((packages[i] for i in used if packages[i]["source"]), key=lambda p: (p["name"], p["version"]))

texts, missing = collections.defaultdict(list), []
for p in crates:
    folder = pathlib.Path(p["manifest_path"]).parent
    files = [f for f in folder.rglob("*") if f.is_file() and NAMES.search(f.name)
             and f.suffix.lower() in ("", ".txt", ".md", ".mit", ".apache", ".apache-2.0")
             and len(f.relative_to(folder).parts) <= 3]
    found = {re.sub(r"[ \t]+\n", "\n", f.read_text("utf-8", "replace").replace("\r\n", "\n")).strip() for f in files}
    for t in found - {""}:
        texts[t].append(f"{p['name']} {p['version']}")
    if not found - {""}:
        missing.append(p)

# Crates without a licence file get the standard text of a licence they offer.
STANDARD = {
    "Apache-2.0": "TERMS AND CONDITIONS FOR USE, REPRODUCTION, AND DISTRIBUTION",
    "BSL-1.0": "Boost Software License - Version 1.0",
    "CC0-1.0": "CC0 1.0 Universal",
}
bare = []
for p in missing:
    marker = next((m for k, m in STANDARD.items() if k in (p["license"] or "")), None)
    matches = [t for t in texts if marker and marker in t]
    if matches:
        texts[max(matches, key=lambda t: len(texts[t]))].append(f"{p['name']} {p['version']}")
    else:
        bare.append(p)

out = ["# Third-party software in strync", "",
       "strync contains the beat tracking model of \"Beat This!\" (Institute of Computational Perception, JKU Linz,",
       "MIT licence, https://github.com/CPJKU/beat_this) as converted by beat-this-rs; its licence is listed below",
       "under beat-this. It also contains the Rust standard library (MIT or Apache-2.0, https://www.rust-lang.org)",
       "and the crates below. The unmodified source of each, including those under the MPL-2.0, is available at",
       "https://crates.io/crates/NAME/VERSION.", "", "## Crates", ""]
out += [f"- {p['name']} {p['version']} ({p['license'] or 'see text'})"
        + (f", by {', '.join(re.sub(r' *<[^>]*>', '', a) for a in p['authors'])}" if p in missing and p["authors"] else "")
        for p in crates]
out += ["", "## Licence texts", ""]
for t, names in sorted(texts.items(), key=lambda x: (-len(x[1]), x[1])):
    out += ["-" * 80, "Applies to: " + ", ".join(sorted(set(names))), "", t, ""]
(ROOT / "THIRD_PARTY.md").write_text("\n".join(out) + "\n", "utf-8")
print(f"{len(crates)} crates, {len(texts)} different texts")
if bare:
    sys.exit("no licence text for: " + ", ".join(f"{p['name']} ({p['license']})" for p in bare))
