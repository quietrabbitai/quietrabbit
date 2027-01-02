#!/usr/bin/env python3
"""Writes the third-party notices file that every package carries (items.id=600).

One plain-text file, THIRD_PARTY_NOTICES.txt, made on every release build from:

- Cargo.lock, through `cargo metadata --locked --offline`: every crate linked
  into the app for one target (normal dependencies of the quietrabbit package;
  build scripts, dev-dependencies and procedural macros do not ship), with the
  licence, notice and copyright files from the crate's own pinned source;
- frontend/package-lock.json: the packages that are not development
  dependencies, with the licence files from frontend/node_modules (so npm ci
  must have run);
- licenses/notices.json: the components no lockfile lists (SQLCipher, OpenSSL,
  CEF, ggml, the Privacy Filter, Ollama, the fonts, ...), each with its licence
  texts in the repository.

Identical texts are printed once, with every component that carries them. A
crate that ships no licence file gets the standard text of each licence its
manifest declares, from licenses/spdx/, with the authors its manifest names.

It FAILS, and writes nothing, when:

1. a shipped crate or npm package has no licence file and a declared licence
   with no text in licenses/spdx/;
2. a licence expression offers a GPL, LGPL or AGPL licence and notices.json
   does not record which licence QR takes (its "choices");
3. a hand entry's text file is missing, or its version cannot be read from the
   pin file it names (so a version bump cannot leave a stale version here);
4. an npm package from the lockfile is not in frontend/node_modules, or is
   another version;
5. the release configuration does not ship the file, or the everyday one
   does, or the release job does not pass the release configuration to both
   of its Tauri commands (--check-config).

HOW THE FILE GETS INTO THE PACKAGES. src-tauri/tauri.notices.conf.json adds
it to bundle.resources, and only the release job passes that file to
`cargo tauri build` and `cargo tauri bundle` (`--config`, merged as RFC 7396).
tauri.conf.json does not name it, so a build without the file (a checkout, a
test run) is not stopped: tauri-build refuses a named resource that does not
exist, and build.rs is not changed for this item (handoff 25 brief; the
release refusal moved to the items.id=700 session, ruled 2026-12-19).
check_dependencies.py then fails a release whose packages lack the file.

The output is the same for the same inputs, byte for byte: nothing in it
depends on the time, the machine or the order of a directory listing.

WHAT IT DOES NOT SHOW: what the linker kept (a crate behind a feature the
build does not switch on is listed, which errs toward listing too much); the
libraries an AppImage picks up from the build machine (see the item 600 plan);
that a licence text in licenses/ is still the upstream one.

Run:
    python3 scripts/release/generate_notices.py --target <triple> --out <file>
    python3 scripts/release/generate_notices.py --check-config
    python3 scripts/release/generate_notices.py --self-test
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

sys.dont_write_bytecode = True  # no __pycache__ in the repo

REPO = Path(__file__).resolve().parents[2]
MANIFEST = REPO / "licenses" / "notices.json"
SPDX_DIR = REPO / "licenses" / "spdx"
NPM_LOCK = REPO / "frontend" / "package-lock.json"
NPM_MODULES = REPO / "frontend" / "node_modules"
TAURI_CONFIG = REPO / "src-tauri" / "tauri.conf.json"
NOTICES_CONFIG = REPO / "src-tauri" / "tauri.notices.conf.json"
RELEASE_WORKFLOW = REPO / ".github" / "workflows" / "linux-release.yml"
CURATED_MODELS = REPO / "src-tauri" / "src" / "providers" / "curated_models.rs"
CARGO_TOML = REPO / "src-tauri" / "Cargo.toml"
# As the release job's Tauri commands, which run in src-tauri/, must pass it.
NOTICES_CONFIG_FLAG = "--config tauri.notices.conf.json"
RELEASE_COMMANDS = ("cargo tauri build", "cargo tauri bundle")
ROOT_PACKAGE = "quietrabbit"
OUTPUT_NAME = "THIRD_PARTY_NOTICES.txt"
# Where the release job writes the file, and where the package carries it.
RESOURCE_SOURCE = "resources/THIRD_PARTY_NOTICES.txt"
RESOURCE_TARGET = "THIRD_PARTY_NOTICES.txt"
TARGETS = (
    "x86_64-unknown-linux-gnu",
    "x86_64-pc-windows-msvc",
    "aarch64-apple-darwin",
)
PLATFORM_OF = {
    "x86_64-unknown-linux-gnu": "linux",
    "x86_64-pc-windows-msvc": "windows",
    "aarch64-apple-darwin": "macos",
}
# A file at the top of a package, or anywhere under a LICENSES/ directory, is a
# licence file when its name starts with one of these words.
LICENCE_NAME = re.compile(
    r"^(licen[cs]e|copying|notice|copyright|unlicense|authors)([-._ ].*)?$",
    re.IGNORECASE,
)
LICENCE_DIRS = ("LICENSES", "licenses", "LICENCES")
# task 199: of those files, the ones that hold a licence itself. A NOTICE,
# AUTHORS or COPYRIGHT file alone is printed but does not stand for the
# licence text, so the standard text is printed beside it.
LICENCE_PROPER = re.compile(r"^(licen[cs]e|copying|unlicense)([-._ ].*)?$", re.IGNORECASE)
# Licences whose choice must be recorded when an expression offers one.
COPYLEFT = re.compile(r"^(A?GPL|LGPL)-")
RULE = "=" * 78
THIN = "-" * 78
# items.id=600: no shipped notice may carry this marker (task 187).
DRAFT_MARKER = "DRAFT"


class NoticeError(Exception):
    pass


# --- licence expressions ---------------------------------------------------


def licence_ids(expression: str) -> list[str]:
    """The licence identifiers in an SPDX expression, in order, without
    exceptions (the part after WITH) and without repeats."""
    tokens = re.findall(r"[A-Za-z0-9.+-]+", expression.replace("/", " OR "))
    ids: list[str] = []
    skip_next = False
    for token in tokens:
        if skip_next:
            skip_next = False
            continue
        if token in ("AND", "OR"):
            continue
        if token == "WITH":
            skip_next = True
            continue
        if token not in ids:
            ids.append(token)
    return ids


def needs_choice(expression: str) -> bool:
    return " OR " in f" {expression.replace('/', ' OR ')} " and any(
        COPYLEFT.match(i) for i in licence_ids(expression)
    )


# --- licence files ----------------------------------------------------------


def licence_files(package_dir: Path, named: str | None = None) -> list[Path]:
    """The licence files of one package, sorted by their path in it."""
    found: set[Path] = set()
    if named:
        path = (package_dir / named).resolve()
        if path.is_file():
            found.add(path)
    for entry in package_dir.iterdir():
        if entry.is_file() and LICENCE_NAME.match(entry.name):
            found.add(entry.resolve())
        elif entry.is_dir() and entry.name in LICENCE_DIRS:
            for sub in entry.rglob("*"):
                if sub.is_file():
                    found.add(sub.resolve())
    return sorted(found, key=lambda p: p.relative_to(package_dir.resolve()).as_posix()
                  if p.is_relative_to(package_dir.resolve()) else p.name)


def holds_a_licence(package_dir: Path, files: list[Path], named: str | None = None) -> bool:
    """Whether any of a package's licence files is a licence itself (task 199),
    not only a NOTICE, AUTHORS or COPYRIGHT file."""
    root = package_dir.resolve()
    named_path = (package_dir / named).resolve() if named else None
    for path in files:
        if path == named_path or LICENCE_PROPER.match(path.name):
            return True
        if path.is_relative_to(root) and any(
            part in LICENCE_DIRS for part in path.relative_to(root).parts[:-1]
        ):
            return True
    return False


def read_text(path: Path) -> str:
    text = path.read_bytes().decode("utf-8", errors="replace")
    text = text.replace("\r\n", "\n").replace("\r", "\n")
    return text.strip("\n") + "\n"


def spdx_text(licence: str) -> str:
    path = SPDX_DIR / f"{licence}.txt"
    if not path.is_file():
        raise NoticeError(f"no standard text for {licence}: add {path.relative_to(REPO)}")
    return read_text(path)


# --- the three sources ------------------------------------------------------


def cargo_metadata(target: str) -> dict:
    out = subprocess.run(
        ["cargo", "metadata", "--locked", "--offline", "--format-version", "1",
         "--filter-platform", target],
        cwd=REPO / "src-tauri", check=True, capture_output=True, text=True,
    )
    return json.loads(out.stdout)


def shipped_crates(meta: dict) -> list[dict]:
    """The packages linked into the app: the quietrabbit package's normal
    dependencies, transitively, not through a procedural macro."""
    packages = {p["id"]: p for p in meta["packages"]}
    nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
    roots = [i for i, p in packages.items() if p["name"] == ROOT_PACKAGE]
    if len(roots) != 1:
        raise NoticeError(f"expected one {ROOT_PACKAGE} package, found {len(roots)}")
    seen: set[str] = set()
    stack = list(roots)
    while stack:
        current = stack.pop()
        for dep in nodes[current]["deps"]:
            normal = any(k["kind"] is None for k in dep["dep_kinds"])
            if not normal or dep["pkg"] in seen:
                continue
            package = packages[dep["pkg"]]
            if any("proc-macro" in t["kind"] for t in package["targets"]):
                continue
            seen.add(dep["pkg"])
            stack.append(dep["pkg"])
    return sorted((packages[i] for i in seen), key=lambda p: (p["name"], p["version"]))


def npm_packages(lock_path: Path = NPM_LOCK, modules: Path = NPM_MODULES) -> list[dict]:
    lock = json.loads(lock_path.read_text())
    result = []
    for key, entry in sorted(lock["packages"].items()):
        if not key or entry.get("dev"):
            continue
        name = key.rsplit("node_modules/", 1)[1]
        installed = modules / Path(key).relative_to("node_modules")
        manifest = installed / "package.json"
        if not manifest.is_file():
            raise NoticeError(f"{name} is not in {modules}: run npm ci first")
        version = json.loads(manifest.read_text()).get("version")
        if version != entry.get("version"):
            raise NoticeError(
                f"{name} in node_modules is {version}, the lockfile pins {entry.get('version')}"
            )
        result.append({"name": name, "version": version,
                       "license": entry.get("license") or "", "dir": installed})
    return result


def hand_version(entry: dict) -> str:
    version = entry["version"]
    if isinstance(version, str):
        return version
    pin = REPO / version["file"]
    if not pin.is_file():
        raise NoticeError(f"{entry['name']}: pin file {version['file']} is missing")
    match = re.search(version["pattern"], pin.read_text(), re.MULTILINE)
    if not match:
        raise NoticeError(f"{entry['name']}: {version['pattern']!r} not found in {version['file']}")
    return version.get("format", "{0}").format(*match.groups())


# --- assembly ---------------------------------------------------------------


class Texts:
    """Licence texts, each printed once with everything that carries it."""

    def __init__(self) -> None:
        self.users: dict[str, list[str]] = {}

    def add(self, text: str, user: str) -> None:
        users = self.users.setdefault(text, [])
        if user not in users:
            users.append(user)

    def render(self) -> list[str]:
        lines = []
        for text, users in sorted(self.users.items(), key=lambda kv: (kv[1][0], kv[0])):
            lines += [RULE, "Used by: " + "; ".join(users), THIN, text.rstrip("\n"), ""]
        return lines


def crate_texts(crate: dict, texts: Texts, choices: dict) -> str:
    """Adds the crate's texts; returns its licence line."""
    expression = crate.get("license") or ""
    label = f"{crate['name']} {crate['version']}"
    if not expression and not crate.get("license_file"):
        raise NoticeError(f"{label} declares no licence")
    if needs_choice(expression):
        chosen = choices.get(crate["name"])
        if not chosen:
            raise NoticeError(f"{label} is {expression}: record the licence QR takes in notices.json choices")
        expression_line = f"{expression} (Quiet Rabbit uses it under {chosen})"
    else:
        expression_line = expression or "see its licence file"
    package_dir = Path(crate["manifest_path"]).parent
    files = licence_files(package_dir, crate.get("license_file"))
    for path in files:
        name = path.relative_to(package_dir.resolve()).as_posix() if path.is_relative_to(package_dir.resolve()) else path.name
        texts.add(read_text(path), f"{label} ({name})")
    if not holds_a_licence(package_dir, files, crate.get("license_file")):
        if not expression:
            raise NoticeError(f"{label} names a licence file that is not there and no licence")
        wanted = [choices[crate["name"]]] if crate["name"] in choices else licence_ids(expression)
        authors = ", ".join(crate.get("authors") or []) or "the authors of " + crate["name"]
        for licence in wanted:
            texts.add(spdx_text(licence), f"{label} (standard {licence} text; copyright {authors})")
    return expression_line


def generate(target: str, meta: dict | None = None, npm: list[dict] | None = None,
             manifest: dict | None = None, version: str | None = None) -> str:
    manifest = manifest if manifest is not None else json.loads(MANIFEST.read_text())
    meta = meta if meta is not None else cargo_metadata(target)
    npm = npm if npm is not None else npm_packages()
    platform = PLATFORM_OF.get(target, target)
    choices = manifest.get("choices", {})
    if version is None:
        root = [p for p in meta["packages"] if p["name"] == ROOT_PACKAGE]
        version = root[0]["version"] if root else "?"
    texts = Texts()

    lines = [
        f"Quiet Rabbit {version}: third-party notices",
        f"Package target: {target}",
        "",
        "Quiet Rabbit itself is licensed under the Business Source License 1.1; see the",
        "LICENSE file in this package. This file lists the third-party software that",
        "this package contains or downloads, with the licence each one is used under.",
        "The full licence texts follow the lists. Each text is printed once, with",
        "every component that carries it.",
        "",
    ]
    for statement in manifest.get("statements", []):
        lines += [statement, ""]

    lines += [RULE, "1. Components outside the package lockfiles", RULE, ""]
    for entry in sorted(manifest["components"], key=lambda e: e["name"].lower()):
        if platform not in entry.get("platforms", [platform]):
            continue
        ver = hand_version(entry)
        label = f"{entry['name']} {ver}".strip()
        lines.append(f"{label}: {entry['licence']}")
        lines.append(f"    {entry['where']}")
        if entry.get("note"):
            lines.append(f"    {entry['note']}")
        lines.append("")
        for text in entry.get("texts", []):
            path = REPO / text
            if not path.is_file():
                raise NoticeError(f"{entry['name']}: {text} is missing")
            texts.add(read_text(path), f"{label} ({Path(text).name})")

    crates = shipped_crates(meta)
    lines += [RULE, f"2. Rust crates linked into the app ({len(crates)})", RULE, ""]
    for crate in crates:
        lines.append(f"{crate['name']} {crate['version']}: {crate_texts(crate, texts, choices)}")
    lines.append("")

    lines += [RULE, f"3. Packages in the app's interface ({len(npm)})", RULE, ""]
    for package in npm:
        label = f"{package['name']} {package['version']}"
        files = licence_files(package["dir"])
        for path in files:
            texts.add(read_text(path), f"{label} ({path.name})")
        if not holds_a_licence(package["dir"], files):
            if not package["license"]:
                raise NoticeError(f"{label} has no licence file and declares no licence")
            for licence in licence_ids(package["license"]):
                texts.add(spdx_text(licence), f"{label} (standard {licence} text)")
        lines.append(f"{label}: {package['license'] or 'see its licence file'}")
    lines.append("")

    offer = list(manifest.get("source_offer", []))
    platform_offer = manifest.get("source_offer_platforms", {}).get(platform, [])
    if offer or platform_offer:
        lines += [RULE] + offer
        if offer and platform_offer:
            lines.append("")
        lines += platform_offer + [""]
    lines += [RULE, "4. Licence texts", RULE, ""]
    lines += texts.render()
    out = "\n".join(lines).rstrip("\n") + "\n"
    # Case-sensitive on purpose: the marker is the upper-case word, and a
    # licence's own lower-case "draft" is not it.
    for number, line in enumerate(out.splitlines(), 1):
        if DRAFT_MARKER in line:
            raise NoticeError(
                f"line {number} of the notices contains {DRAFT_MARKER}: {line.strip()[:80]}"
            )
    return out


MODEL_TAG_CONST = re.compile(r"pub const \w*MODEL_TAGS?\s*:[^=]*=\s*(.*?);", re.S)


def model_tags(curated: Path = CURATED_MODELS) -> list[str]:
    """Every model tag the app can pull: the string values of each
    `pub const ..._MODEL_TAG` and `..._MODEL_TAGS` in curated_models.rs."""
    tags = []
    for value in MODEL_TAG_CONST.findall(curated.read_text()):
        tags += re.findall(r'"([^"]+)"', value)
    return tags


def draft_fields(manifest: dict) -> list[str]:
    """Shipped fields of notices.json that hold the DRAFT marker. Keys that
    start with '_' are notes for the repository and are never printed."""
    found = []

    def walk(value, where):
        if isinstance(value, dict):
            for key, inner in value.items():
                if not key.startswith("_"):
                    walk(inner, f"{where}.{key}" if where else key)
        elif isinstance(value, list):
            for i, inner in enumerate(value):
                walk(inner, f"{where}[{i}]")
        elif isinstance(value, str) and DRAFT_MARKER in value:
            found.append(where)

    walk(manifest, "")
    return found


LOCK_CRATE = re.compile(r'name = "([^"]+)"')


def platform_problems(notices: dict, cargo_toml: Path) -> list[str]:
    """task 199: every platform name is one we build, and an entry whose version
    is read from Cargo.lock for a crate that Cargo.toml's [dependencies] (not a
    [target.*] table) names is linked on every platform, so it is listed on
    every platform."""
    import tomllib

    known = sorted(set(PLATFORM_OF.values()))
    everywhere = set(tomllib.loads(cargo_toml.read_text(encoding="utf-8")).get("dependencies", {}))
    problems = []
    for entry in notices.get("components", []):
        platforms = entry.get("platforms")
        if platforms is None:
            continue
        for name in platforms:
            if name not in known:
                problems.append(f"{entry['name']}: unknown platform {name!r} (one of {', '.join(known)})")
        version = entry.get("version")
        if isinstance(version, dict) and version.get("file", "").endswith("Cargo.lock"):
            crate = LOCK_CRATE.search(version.get("pattern", ""))
            if crate and crate.group(1) in everywhere and set(platforms) != set(known):
                problems.append(
                    f"{entry['name']}: {crate.group(1)} is linked on every platform "
                    f"({cargo_toml.name} [dependencies]) but is listed only for {', '.join(platforms)}"
                )
    return problems


def check_config(
    overlay: Path = NOTICES_CONFIG, base: Path = TAURI_CONFIG, workflow: Path = RELEASE_WORKFLOW,
    hand: Path = MANIFEST, curated: Path = CURATED_MODELS, cargo_toml: Path = CARGO_TOML,
) -> list[str]:
    problems = []
    notices = json.loads(hand.read_text())
    problems += [f"{hand.name}: {p}" for p in platform_problems(notices, cargo_toml)]
    for field in draft_fields(notices):
        problems.append(f"{hand.name}: {field} contains {DRAFT_MARKER}; it would ship")
    listed = [t for c in notices.get("components", []) for t in c.get("model_tags", [])]
    pulled = model_tags(curated)
    for tag in pulled:
        if tag not in listed:
            problems.append(f"{hand.name}: no entry lists the model {tag} ({curated.name})")
    for tag in listed:
        if tag not in pulled:
            problems.append(f"{hand.name}: {tag} has an entry but {curated.name} does not pull it")
    shipped = json.loads(overlay.read_text()).get("bundle", {}).get("resources", {})
    if shipped.get(RESOURCE_SOURCE) != RESOURCE_TARGET:
        problems.append(f"{overlay.name} does not ship {RESOURCE_SOURCE} as {RESOURCE_TARGET}")
    if RESOURCE_SOURCE in json.loads(base.read_text())["bundle"].get("resources", {}):
        problems.append(
            f"{base.name} names {RESOURCE_SOURCE}: every build without the file would stop; "
            f"only {overlay.name} may ship it"
        )
    lines = [l for l in workflow.read_text().splitlines() if not l.lstrip().startswith("#")]
    for command in RELEASE_COMMANDS:
        uses = [l for l in lines if command in l]
        if not uses or any(NOTICES_CONFIG_FLAG not in l for l in uses):
            problems.append(f"{workflow.name}: `{command}` does not pass {NOTICES_CONFIG_FLAG}")
    return problems


# --- self-test --------------------------------------------------------------


def self_test() -> int:
    failures = 0

    def expect(name: str, ok: bool, detail: str = "") -> None:
        nonlocal failures
        print(f"{'ok  ' if ok else 'FAIL'} {name}{': ' + detail if detail and not ok else ''}")
        failures += 0 if ok else 1

    expect("ids", licence_ids("(MIT OR Apache-2.0) AND Unicode-3.0") == ["MIT", "Apache-2.0", "Unicode-3.0"])
    expect("ids skip exceptions", licence_ids("Apache-2.0 WITH LLVM-exception") == ["Apache-2.0"])
    expect("ids old slash form", licence_ids("MIT/Apache-2.0") == ["MIT", "Apache-2.0"])
    expect("choice needed", needs_choice("Apache-2.0 OR GPL-2.0-only"))
    expect("choice needed lgpl", needs_choice("LGPL-2.1-or-later OR MIT"))
    expect("no choice for permissive", not needs_choice("MIT OR Apache-2.0"))
    expect("no choice for AND", not needs_choice("MIT AND GPL-2.0-only"))

    with tempfile.TemporaryDirectory() as tmp:
        tmp = Path(tmp)

        def crate(name, version, licence, files=(), authors=("A. Author",), deps=(), proc=False):
            d = tmp / "registry" / f"{name}-{version}"
            d.mkdir(parents=True)
            (d / "Cargo.toml").write_text("")
            for fname, body in files:
                (d / fname).parent.mkdir(parents=True, exist_ok=True)
                (d / fname).write_text(body)
            return {
                "id": f"{name} {version}", "name": name, "version": version, "license": licence,
                "license_file": None, "authors": list(authors),
                "manifest_path": str(d / "Cargo.toml"),
                "targets": [{"kind": ["proc-macro"] if proc else ["lib"]}],
                "_deps": deps,
            }

        def meta_of(pkgs):
            nodes = [{"id": p["id"], "deps": [
                {"pkg": d, "dep_kinds": [{"kind": k}]} for d, k in p["_deps"]]} for p in pkgs]
            return {"packages": pkgs, "resolve": {"nodes": nodes}}

        root = crate(ROOT_PACKAGE, "9.9.9", "BUSL-1.1", deps=[
            ("a 1.0.0", None), ("b 2.0.0", None), ("dev 1.0.0", "dev"),
            ("build 1.0.0", "build"), ("macro 1.0.0", None), ("choose 1.0.0", None)])
        a = crate("a", "1.0.0", "MIT", files=[("LICENSE-MIT", "MIT text a\r\n"),
                                            ("LICENSES/extra.txt", "extra")], deps=[("c 1.0.0", None)])
        b = crate("b", "2.0.0", "MIT OR Apache-2.0")
        c = crate("c", "1.0.0", "MIT", files=[("LICENSE", "MIT text a\n")])
        dev = crate("dev", "1.0.0", "GPL-3.0-only")
        build = crate("build", "1.0.0", "GPL-3.0-only")
        macro = crate("macro", "1.0.0", "MIT", proc=True, deps=[("hidden 1.0.0", None)])
        hidden = crate("hidden", "1.0.0", "GPL-3.0-only")
        choose = crate("choose", "1.0.0", "Apache-2.0 OR GPL-2.0-only", files=[("LICENSE-APACHE", "apache")])
        meta = meta_of([root, a, b, c, dev, build, macro, hidden, choose])

        names = [p["name"] for p in shipped_crates(meta)]
        expect("walk keeps normal deps only", names == ["a", "b", "c", "choose"], str(names))

        spdx = tmp / "spdx"
        spdx.mkdir()
        (spdx / "MIT.txt").write_text("standard MIT\n")
        (spdx / "Apache-2.0.txt").write_text("standard Apache\n")
        (tmp / "pin.txt").write_text("VERSION=4.5.6\n")
        (tmp / "hand.txt").write_text("hand text\n")
        global SPDX_DIR, REPO
        saved = SPDX_DIR, REPO
        SPDX_DIR, REPO = spdx, tmp
        try:
            manifest = {
                "statements": ["A statement."],
                "choices": {"choose": "Apache-2.0"},
                "components": [
                    {"name": "Hand", "version": {"file": "pin.txt", "pattern": r"^VERSION=(\S+)$"},
                     "licence": "MIT", "where": "linked", "texts": ["hand.txt"]},
                    {"name": "WinOnly", "version": "1", "licence": "MIT", "where": "w",
                     "platforms": ["windows"], "texts": ["hand.txt"]},
                ],
            }
            npm = [{"name": "react", "version": "19.0.0", "license": "MIT", "dir": tmp / "nm"}]
            (tmp / "nm").mkdir()
            (tmp / "nm" / "LICENSE").write_text("react licence\n")
            out = generate("x86_64-unknown-linux-gnu", meta, npm, manifest, "9.9.9")
            again = generate("x86_64-unknown-linux-gnu", meta, npm, manifest, "9.9.9")
            expect("same inputs, same bytes", out == again)
            expect("header", out.startswith("Quiet Rabbit 9.9.9: third-party notices\n"))
            expect("statement", "\nA statement.\n" in out)
            expect("hand version from pin", "Hand 4.5.6: MIT" in out, out)
            expect("platform filter", "WinOnly" not in out)
            expect("shared text printed once",
                   out.count("MIT text a") == 1 and "Used by: a 1.0.0 (LICENSE-MIT); c 1.0.0 (LICENSE)" in out, out)
            expect("LICENSES dir read", "extra" in out)
            expect("fallback with authors", "b 2.0.0 (standard MIT text; copyright A. Author)" in out
                   and "standard Apache" in out, out)
            expect("choice recorded", "choose 1.0.0: Apache-2.0 OR GPL-2.0-only (Quiet Rabbit uses it under Apache-2.0)" in out)
            expect("dev, build and macro deps left out",
                   all(f"\n{n} 1.0.0:" not in out for n in ("dev", "build", "macro", "hidden")))
            expect("npm text", "react 19.0.0 (LICENSE)" in out)

            # items.id=600, task 187: the source pointer, per platform, and no
            # DRAFT anywhere in a shipped notice.
            offered = dict(manifest, source_offer=["Source code", "Everywhere."],
                           source_offer_platforms={"linux": ["Linux only."],
                                                   "windows": ["Windows only."]})
            out = generate("x86_64-unknown-linux-gnu", meta, npm, offered, "9.9.9")
            expect("source offer printed", "\nSource code\nEverywhere.\n" in out, out)
            expect("platform source lines printed for their platform",
                   "Linux only." in out and "Windows only." not in out, out)
            expect("platform source lines follow the common ones",
                   -1 < out.find("Everywhere.") < out.find("Linux only."), out)

            def refuses(name, fn, needle):
                try:
                    fn()
                except NoticeError as e:
                    expect(name, needle in str(e), str(e))
                else:
                    expect(name, False, "no error")

            # task 199: a NOTICE or AUTHORS file alone does not stand for the
            # licence, and a package with no text at all stops the build.
            only_notice = crate("onlynotice", "1.0.0", "MIT", files=[("NOTICE", "notice of onlynotice\n")])
            no_text = crate("notext", "1.0.0", "")
            no_text["license_file"] = "LICENSE.gone"
            root2 = dict(root, _deps=root["_deps"] + [("onlynotice 1.0.0", None)])
            meta2 = meta_of([root2, a, b, c, dev, build, macro, hidden, choose, only_notice])
            out2 = generate("x86_64-unknown-linux-gnu", meta2, npm, manifest, "9.9.9")
            expect("a NOTICE alone keeps the standard text beside it",
                   "notice of onlynotice" in out2
                   and "onlynotice 1.0.0 (standard MIT text; copyright A. Author)" in out2, out2)
            root3 = dict(root, _deps=root["_deps"] + [("notext 1.0.0", None)])
            meta3 = meta_of([root3, a, b, c, dev, build, macro, hidden, choose, no_text])
            refuses("a crate with a missing licence file and no licence stops the build",
                    lambda: generate("x86_64-unknown-linux-gnu", meta3, npm, manifest, "1"),
                    "notext 1.0.0 names a licence file")
            (tmp / "nm_authors").mkdir()
            (tmp / "nm_authors" / "AUTHORS").write_text("the authors\n")
            npm_authors = npm + [{"name": "auth", "version": "1.0.0", "license": "MIT",
                                  "dir": tmp / "nm_authors"}]
            out4 = generate("x86_64-unknown-linux-gnu", meta, npm_authors, manifest, "9.9.9")
            expect("an npm AUTHORS file alone keeps the standard text beside it",
                   "auth 1.0.0 (standard MIT text)" in out4, out4)
            (tmp / "nm_none").mkdir()
            npm_none = npm + [{"name": "none", "version": "1.0.0", "license": "", "dir": tmp / "nm_none"}]
            refuses("an npm package with no text and no licence stops the build",
                    lambda: generate("x86_64-unknown-linux-gnu", meta, npm_none, manifest, "1"),
                    "none 1.0.0 has no licence file")

            refuses("unrecorded choice",
                    lambda: generate("x86_64-unknown-linux-gnu", meta, npm, dict(manifest, choices={}), "1"),
                    "record the licence")
            (spdx / "Apache-2.0.txt").unlink()
            refuses("missing standard text",
                    lambda: generate("x86_64-unknown-linux-gnu", meta, npm, manifest, "1"),
                    "no standard text for Apache-2.0")
            (spdx / "Apache-2.0.txt").write_text("standard Apache\n")
            for where, change in [
                ("a statement", lambda m: m.update(statements=["[DRAFT: wording]"])),
                ("a note", lambda m: m["components"][0].update(note="DRAFT note")),
                ("a source line", lambda m: m.update(source_offer=["Source", "[DRAFT: x]"])),
                ("a platform source line",
                 lambda m: m.update(source_offer_platforms={"linux": ["DRAFT"]})),
            ]:
                bad = json.loads(json.dumps(manifest))
                change(bad)
                refuses(f"DRAFT in {where} stops the build",
                        lambda: generate("x86_64-unknown-linux-gnu", meta, npm, bad, "1"),
                        "contains DRAFT")
            (tmp / "hand.txt").write_text("A DRAFT licence text\n")
            refuses("DRAFT in a printed licence text stops the build",
                    lambda: generate("x86_64-unknown-linux-gnu", meta, npm, manifest, "1"),
                    "contains DRAFT")
            (tmp / "hand.txt").write_text("hand text\n")
            expect("a lower-case 'draft' is not the marker",
                   "draft" in generate("x86_64-unknown-linux-gnu", meta, npm,
                                       dict(manifest, statements=["A draft horse."]), "1"))
            bad = json.loads(json.dumps(manifest))
            bad["components"][0]["version"]["pattern"] = r"^NOPE=(\S+)$"
            refuses("version pin not found",
                    lambda: generate("x86_64-unknown-linux-gnu", meta, npm, bad, "1"), "not found in pin.txt")
            bad = json.loads(json.dumps(manifest))
            bad["components"][0]["texts"] = ["gone.txt"]
            refuses("hand text missing",
                    lambda: generate("x86_64-unknown-linux-gnu", meta, npm, bad, "1"), "gone.txt is missing")

            lock = tmp / "package-lock.json"
            lock.write_text(json.dumps({"packages": {
                "": {}, "node_modules/react": {"version": "19.0.0", "license": "MIT"},
                "node_modules/vite": {"version": "1", "dev": True}}}))
            modules = tmp / "node_modules"
            (modules / "react").mkdir(parents=True)
            refuses("npm package not installed", lambda: npm_packages(lock, modules), "run npm ci")
            (modules / "react" / "package.json").write_text('{"version": "18.0.0"}')
            refuses("npm version differs", lambda: npm_packages(lock, modules), "lockfile pins 19.0.0")
            (modules / "react" / "package.json").write_text('{"version": "19.0.0"}')
            found = npm_packages(lock, modules)
            expect("npm dev packages left out", [p["name"] for p in found] == ["react"])

            overlay, base, flow = tmp / "o.json", tmp / "b.json", tmp / "w.yml"
            cargo = tmp / "Cargo.toml"
            cargo.write_text('[dependencies]\ncef-dll-sys = "1"\n'
                             '[target.\'cfg(target_os = "linux")\'.dependencies]\nlinuxonly = "1"\n')
            hand = tmp / "notices.json"
            hand.write_text(json.dumps(manifest))
            no_models = tmp / "no_models.rs"
            no_models.write_text("")
            ships = {"bundle": {"resources": {RESOURCE_SOURCE: RESOURCE_TARGET}}}
            overlay.write_text(json.dumps(ships))
            base.write_text(json.dumps({"bundle": {"resources": {"x": "y"}}}))
            good_flow = (
                f"  # cargo tauri build without it\n"
                f"  cargo tauri build --no-bundle {NOTICES_CONFIG_FLAG} -- --locked\n"
                f"  unshare --net cargo tauri bundle {NOTICES_CONFIG_FLAG} --verbose\n"
            )
            flow.write_text(good_flow)
            expect("the release overlay and job pass", check_config(overlay, base, flow, hand, no_models, cargo) == [])
            overlay.write_text(json.dumps({"bundle": {"resources": {}}}))
            expect("an overlay without the file fails", check_config(overlay, base, flow, hand, no_models, cargo) != [])
            overlay.write_text(json.dumps(ships))
            base.write_text(json.dumps(ships))
            expect("the everyday config naming it fails", check_config(overlay, base, flow, hand, no_models, cargo) != [])
            base.write_text(json.dumps({"bundle": {"resources": {}}}))
            flow.write_text(good_flow.replace(f"bundle {NOTICES_CONFIG_FLAG}", "bundle"))
            expect("a bundle step without the overlay fails", check_config(overlay, base, flow, hand, no_models, cargo) != [])
            flow.write_text(good_flow + "  cargo tauri build --no-bundle\n")
            expect("a second build line without it fails", check_config(overlay, base, flow, hand, no_models, cargo) != [])
            flow.write_text(good_flow)
            hand.write_text(json.dumps(dict(manifest, _comment="DRAFT: a note to Jason")))
            expect("DRAFT in a _comment is not shipped and passes",
                   check_config(overlay, base, flow, hand, no_models, cargo) == [])
            hand.write_text(json.dumps(dict(manifest, source_offer=["[DRAFT: x]"])))
            expect("DRAFT in a shipped field of notices.json fails the config check",
                   any("DRAFT" in p for p in check_config(overlay, base, flow, hand, no_models, cargo)))

            # Every model the app can download has its entry (task 187).
            curated = tmp / "curated_models.rs"
            curated.write_text(
                'pub const CURATED_LOCAL_MODEL_TAGS: &[&str] = &["m1:3b", "m2:8b"];\n'
                '/// doc\npub const OCR_MODEL_TAG: &str = "pub/ocr:latest";\n'
                'pub const PINNED_MODEL_DIGESTS: &[(&str, &str)] = &[("m1:3b", "ab")];\n')
            expect("model tags read from the source",
                   model_tags(curated) == ["m1:3b", "m2:8b", "pub/ocr:latest"], str(model_tags(curated)))
            listed = dict(manifest, components=manifest["components"] + [
                {"name": "M", "version": "", "licence": "MIT", "where": "w",
                 "model_tags": ["m1:3b", "m2:8b", "pub/ocr:latest"]}])
            hand.write_text(json.dumps(listed))
            expect("every model listed passes",
                   check_config(overlay, base, flow, hand, curated, cargo) == [])
            missing = json.loads(json.dumps(listed))
            missing["components"][-1]["model_tags"] = ["m1:3b", "m2:8b"]
            hand.write_text(json.dumps(missing))
            expect("a model with no entry fails",
                   any("pub/ocr:latest" in p for p in check_config(overlay, base, flow, hand, curated, cargo)))
            stale = json.loads(json.dumps(listed))
            stale["components"][-1]["model_tags"].append("gone:1b")
            hand.write_text(json.dumps(stale))
            expect("an entry for a model the app no longer downloads fails",
                   any("gone:1b" in p for p in check_config(overlay, base, flow, hand, curated, cargo)))

            # task 199: platforms are checked against what is linked where.
            (tmp / "Cargo.lock").write_text('name = "cef-dll-sys"\nversion = "1.0.0+2.0.0"\n')

            def with_entry(platforms, crate_name="cef-dll-sys"):
                entry = {"name": "CEF", "licence": "BSD-3-Clause", "where": "w",
                         "version": {"file": "Cargo.lock",
                                     "pattern": f'name = "{crate_name}"\\nversion = "[^+"]*\\+([^"]+)"'}}
                if platforms is not None:
                    entry["platforms"] = platforms
                hand.write_text(json.dumps(dict(listed, components=listed["components"] + [entry])))
                return check_config(overlay, base, flow, hand, curated, cargo)

            expect("a crate linked everywhere listed everywhere passes", with_entry(None) == [])
            expect("a crate linked everywhere listed on every platform passes",
                   with_entry(["linux", "windows", "macos"]) == [])
            expect("a crate linked everywhere listed for Linux only fails",
                   any("linked on every platform" in p for p in with_entry(["linux"])))
            expect("a Linux-only crate may be listed for Linux only",
                   with_entry(["linux"], "linuxonly") == [])
            expect("an unknown platform name fails",
                   any("unknown platform 'Linux'" in p for p in with_entry(["Linux"], "linuxonly")))
        finally:
            SPDX_DIR, REPO = saved

    print(f"{failures} failure(s)")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--target", choices=TARGETS)
    parser.add_argument("--out", type=Path)
    parser.add_argument("--check-config", action="store_true")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if args.check_config:
        problems = check_config()
        for p in problems:
            print(p, file=sys.stderr)
        return 1 if problems else 0
    if not args.target or not args.out:
        parser.error("--target and --out are required")
    try:
        text = generate(args.target)
    except (NoticeError, subprocess.CalledProcessError) as e:
        print(f"generate_notices: {e}", file=sys.stderr)
        return 1
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(text)
    print(f"wrote {args.out} ({len(text.encode())} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
