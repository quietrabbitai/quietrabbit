#!/usr/bin/env python3
"""Check the Privacy Filter ggml libraries in built Linux packages
(.deb, .rpm, .AppImage).

items.id=998. No shipped ggml library may search a build-machine directory or
the current one, each must find libggml-base inside the package, and the app
must not carry the build machine's backend directory. build.rs makes the first
check on what it stages; this one reads what is actually in the package, which
a packaging tool may have rewritten.

For each package this unpacks it into a new directory and checks that:

  * <resource_dir>/ggml-backends holds exactly the expected files;
  * every ELF file named libggml*.so* anywhere in the package, so the flat
    copies in an AppImage's usr/lib too, has no DT_RPATH, no empty search path
    entry, and no entry other than $ORIGIN or $ORIGIN/...;
  * `ldd` on each library in ggml-backends, with an empty environment and the
    local build folders hidden (for an AppImage also with AppRun's library
    path), finds everything, and libggml-base.so.0 inside the package;
  * the app binary's search path passes the same rule, and its bytes do not
    contain <--pf-lib-dir>/bin.

Ollama's own tree is exempt from the search path rule: its libraries are
upstream's, unmodified and pinned by hash (items.id=985).

It only reads: nothing in a package is rewritten, and nothing from a package
is launched. The unpacking and the isolated `ldd` are the CEF check's
(scripts/cef/check_package.py); run both on the same packages.

Needs Linux, bwrap, bsdtar, readelf and ldd (and gcc for the self-test). The
unpacked trees are left in the work directory.

Run (after a release build), with the PRIVACY_FILTER_LIB_DIR it was built with:
    python3 scripts/ggml/check_package.py --work-dir <new or empty dir> \\
        --pf-lib-dir <dir> <package>...
    python3 scripts/ggml/check_package.py --work-dir <dir> --self-test
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path


def _load_cef_check():
    """The CEF check, loaded by path: it has the same file name as this one."""
    path = Path(__file__).resolve().parents[1] / "cef/check_package.py"
    spec = importlib.util.spec_from_file_location("qr_cef_check_package", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


sys.dont_write_bytecode = True  # no __pycache__ in the repo
cef = _load_cef_check()

RESOURCES = f"usr/lib/{cef.PRODUCT}"
BACKENDS = f"{RESOURCES}/ggml-backends"
EXEMPT = f"{RESOURCES}/ollama"
GGML_BASE = "libggml-base.so.0"

# Written out here, not read from the build: this is the check on it. A
# privacy-filter.cpp bump that adds or drops a CPU variant changes this list.
CPU_VARIANTS = (
    "alderlake", "cannonlake", "cascadelake", "cooperlake", "haswell", "icelake",
    "ivybridge", "piledriver", "sandybridge", "sapphirerapids", "skylakex", "sse42",
    "x64", "zen4",
)  # fmt: skip
EXPECTED = frozenset(
    {GGML_BASE, "libggml.so.0", *(f"libggml-cpu-{v}.so" for v in CPU_VARIANTS)}
)


def readelf_dynamic(path: Path) -> str | None:
    """`readelf -d` in the C locale, or None when it fails."""
    result = subprocess.run(
        ["readelf", "-d", str(path)],
        capture_output=True,
        text=True,
        env={**os.environ, "LC_ALL": "C"},
    )
    if result.returncode != 0 or "Dynamic section at offset" not in result.stdout:
        return None
    return result.stdout


def search_path_problems(dynamic: str) -> list[str]:
    problems = []
    for line in dynamic.splitlines():
        if "(RPATH)" in line:
            problems.append(f"has DT_RPATH: {line.strip()}")
        if "(RUNPATH)" not in line:
            continue
        match = re.search(r"\[(.*)\]", line)
        if match is None:
            problems.append(f"unreadable RUNPATH line: {line.strip()}")
            continue
        value = match.group(1)
        # An empty entry is the current directory to the loader.
        for entry in value.split(":"):
            if not entry:
                problems.append(f"empty search path entry in [{value}]")
            elif entry != "$ORIGIN" and not entry.startswith("$ORIGIN/"):
                problems.append(f"search path entry not under $ORIGIN: {entry}")
    return problems


def needed(dynamic: str) -> list[str]:
    return re.findall(r"\(NEEDED\).*\[(.*)\]", dynamic)


def check_file(tree: Path, path: Path) -> list[str]:
    """The search path rule on one ELF file."""
    name = path.relative_to(tree)
    if not path.exists() or not cef.inside(path, tree):
        return [f"{name}: a link that is broken or leaves the package"]
    dynamic = readelf_dynamic(path)
    if dynamic is None:
        return [f"{name}: readelf could not read its dynamic section"]
    return [f"{name}: {p}" for p in search_path_problems(dynamic)]


def ggml_files(tree: Path) -> list[Path]:
    """Every file or link named like a ggml library, outside Ollama's tree."""
    exempt = tree / EXEMPT
    return sorted(
        p
        for p in tree.rglob("libggml*.so*")
        if (p.is_symlink() or not p.is_dir()) and not p.is_relative_to(exempt)
    )


def check_resolution(tree: Path, kind: str, hidden: list[Path]) -> list[str]:
    """Each backend library on its own finds ggml-base inside the package."""
    problems: list[str] = []
    library_paths: list[tuple[str, str | None]] = [("empty environment", None)]
    if kind == "appimage":
        apprun = ":".join(f"{tree}/{d}" for d in cef.APPRUN_LIBRARY_DIRS)
        library_paths.append(("AppRun library path", apprun))
    for name in sorted(EXPECTED - {GGML_BASE}):
        library = tree / BACKENDS / name
        dynamic = readelf_dynamic(library) if library.is_file() else None
        if dynamic is None:
            continue  # reported as missing or unreadable
        if GGML_BASE not in needed(dynamic):
            problems.append(f"{name}: does not need {GGML_BASE}, so resolution proves nothing")
            continue
        for label, library_path in library_paths:
            resolved, missing = cef.parse_ldd(cef.isolated_ldd(library, hidden, library_path))
            if missing:
                problems.append(f"{name}: ldd, {label}: not found: {', '.join(missing)}")
            target = resolved.get(GGML_BASE)
            if target is not None and not cef.inside(Path(target), tree):
                problems.append(f"{name}: ldd, {label}: {GGML_BASE} outside the package: {target}")
            elif target is None and GGML_BASE not in missing:
                problems.append(f"{name}: ldd, {label}: did not list {GGML_BASE}")
    return problems


def hidden_for(extra: list[str]) -> list[Path]:
    """The CEF check's folders to hide, plus `extra`, less any inside another.
    Hiding the inner one would recreate it in the emptied outer one, and the
    check that every hidden folder is empty would then fail. A --pf-lib-dir
    inside the filter's checkout does exactly that. Hiding the outer one hides
    both."""
    found = list(dict.fromkeys(cef.hidden_dirs(extra)))
    return [d for d in found if not any(d != o and d.is_relative_to(o) for o in found)]


def check_tree(
    tree: Path, kind: str, pf_lib_dir: str, hidden: list[Path]
) -> tuple[list[str], list[str]]:
    problems: list[str] = []
    notes: list[str] = []
    for directory in hidden:
        if cef.inside(tree, directory):
            raise SystemExit(f"the work directory is inside a hidden folder: {directory}")

    backends = tree / BACKENDS
    present = {p.name for p in backends.iterdir()} if backends.is_dir() else set()
    problems += [f"missing: {BACKENDS}/{n}" for n in sorted(EXPECTED - present)]
    problems += [f"not expected: {BACKENDS}/{n}" for n in sorted(present - EXPECTED)]

    files = ggml_files(tree)
    for path in files:
        problems += check_file(tree, path)
    notes.append(f"ggml files held to the search path rule: {len(files)}")
    notes.append(f"ggml files under the exempt {EXEMPT}/: "
                 f"{len(list((tree / EXEMPT).rglob('libggml*.so*')))}")  # fmt: skip

    problems += check_resolution(tree, kind, hidden)

    binary = tree / cef.BINARY
    if not binary.is_file():
        problems.append(f"no {cef.BINARY}")
    else:
        problems += check_file(tree, binary)
        wanted = f"{pf_lib_dir.rstrip('/')}/bin"
        if os.fsencode(wanted) in binary.read_bytes():
            problems.append(f"{cef.BINARY} contains the build-time backend directory {wanted}")
    # Every problem: a cut list hid the last checks' results.
    return problems, notes


# -- self-test ---------------------------------------------------------------


def self_test(work: Path) -> int:
    """Builds package trees from real ELF files, one good and many broken, and
    requires the check to tell them apart."""
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    source = root / "src"
    source.mkdir()
    (source / "base.c").write_text("int base_marker(void) { return 1; }\n")
    (source / "lib.c").write_text(
        "int base_marker(void); int lib_marker(void) { return base_marker(); }\n"
    )
    (source / "main.c").write_text("int main(void) { return 0; }\n")
    pf_lib_dir = str(source)
    new, old = "-Wl,--enable-new-dtags", "-Wl,--disable-new-dtags"

    def gcc(*args: str) -> None:
        subprocess.run(["gcc", *args], check=True)

    def shared(out: Path, code: str, rpath: str | None, dtags: str = new, *link: str) -> None:
        args = ["-shared", "-fPIC", f"-Wl,-soname,{out.name}", dtags]
        if rpath is not None:
            args.append(f"-Wl,-rpath,{rpath}")
        gcc(*args, "-o", str(out), str(source / code), *link)

    base = source / GGML_BASE
    shared(base, "base.c", "$ORIGIN")

    def library(out: Path, rpath: str | None, dtags: str = new) -> None:
        shared(out, "lib.c", rpath, dtags, str(base))

    good = root / "good-libs"
    good.mkdir()
    shutil.copyfile(base, good / GGML_BASE)
    for name in sorted(EXPECTED - {GGML_BASE}):
        library(good / name, "$ORIGIN")

    def binary(out: Path, rpath: str, text: str = "") -> None:
        extra = []
        if text:
            (source / "text.c").write_text(f'const char qr_text[] = "{text}";\n')
            extra = [str(source / "text.c")]
        gcc(new, f"-Wl,-rpath,{rpath}", "-o", str(out), str(source / "main.c"), *extra)

    installed = f"$ORIGIN/../lib/{cef.PRODUCT}/ggml-backends:$ORIGIN/../lib/{cef.PRODUCT}/cef"

    def tree(name: str) -> Path:
        made = root / name
        shutil.copytree(good, made / BACKENDS)
        (made / "usr/bin").mkdir(parents=True)
        binary(made / cef.BINARY, installed)
        return made

    failures = 0
    cases = 0

    # A real --pf-lib-dir sits inside a folder that is hidden too
    # (<checkout>/build/<preset>), so every case runs with one nested so.
    nested = source / "build/preset"
    nested.mkdir(parents=True)

    def expect(label: str, made: Path, kind: str, wanted: str | None) -> None:
        nonlocal failures, cases
        # Outer before inner, the order of a real run and the one that failed.
        hidden = hidden_for([str(source), str(nested), str(source)])
        problems, _ = check_tree(made, kind, pf_lib_dir, hidden)
        ok = not problems if wanted is None else any(wanted in p for p in problems)
        failures += not ok
        cases += 1
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {problems}"))

    expect("a good deb tree passes", tree("good-deb"), "deb", None)

    # Whatever the order and repeats: each folder asked for stays hidden, and
    # no hidden folder is inside another.
    for order in ([source, nested, source], [nested, source]):
        got = hidden_for([str(p) for p in order])
        covered = all(any(p.resolve().is_relative_to(h) for h in got) for p in order)
        flat = len(got) == len(set(got)) and not any(
            a != b and a.is_relative_to(b) for a in got for b in got
        )
        failures += not (covered and flat)
        cases += 1
        label = f"hidden folders, {order[0].name} first, are covered and not nested"
        print(f"{'ok  ' if covered and flat else 'FAIL'} {label}")

    victim = "libggml-cpu-zen4.so"
    for name, label, rpath, dtags, wanted in (
        ("absolute", "an absolute entry", "/home/dev/pf/ggml/src", new, "not under $ORIGIN"),
        ("today", "an absolute entry and a trailing colon", "/home/dev/pf/ggml/src:", new,
         "empty search path entry"),
        ("trailing", "a trailing empty entry", "$ORIGIN:", new, "empty search path entry"),
        ("middle", "an empty entry in the middle", "$ORIGIN::$ORIGIN/x", new,
         "empty search path entry"),
        ("relative", "a relative entry", "$ORIGIN:lib", new, "not under $ORIGIN: lib"),
        ("lookalike", "a name that only starts like $ORIGIN", "$ORIGIN:$ORIGINAL", new,
         "not under $ORIGIN: $ORIGINAL"),
        ("rpath", "DT_RPATH", "$ORIGIN", old, "has DT_RPATH"),
    ):  # fmt: skip
        made = tree(name)
        library(made / BACKENDS / victim, rpath, dtags)
        expect(f"{label} fails", made, "deb", wanted)

    # No search path passes the rule and cannot find ggml-base on its own.
    made = tree("removed")
    library(made / BACKENDS / "libggml.so.0", None)
    expect("a removed search path fails to resolve", made, "deb", f"not found: {GGML_BASE}")

    made = tree("unneeding")
    shared(made / BACKENDS / victim, "base.c", "$ORIGIN")
    expect("a library that does not need ggml-base fails", made, "deb", "proves nothing")

    made = tree("missing")
    (made / BACKENDS / victim).rename(made / "moved.bin")
    expect("a missing library fails", made, "deb", f"missing: {BACKENDS}/{victim}")

    made = tree("extra")
    (made / BACKENDS / "notes.txt").write_text("x")
    expect("an extra file fails", made, "deb", "not expected:")

    made = tree("garbage")
    (made / BACKENDS / victim).write_text("not an ELF file")
    expect("an unreadable library fails", made, "deb", "could not read")

    made = tree("outside")
    (made / "usr/lib/libggml.so").symlink_to(good / "libggml.so.0")
    expect("a link out of the package fails", made, "deb", "leaves the package")

    # What an AppImage adds: flat copies in usr/lib, loaded through AppRun.
    made = tree("flat-good")
    shutil.copyfile(base, made / "usr/lib" / GGML_BASE)
    library(made / "usr/lib/libggml.so.0", "$ORIGIN")
    expect("a good AppImage tree passes", made, "appimage", None)

    made = tree("flat-bad")
    library(made / "usr/lib/libggml.so.0", "/home/dev/pf/ggml/src:$ORIGIN")
    expect("a bad flat copy in usr/lib fails", made, "appimage",
           "usr/lib/libggml.so.0: search path entry not under $ORIGIN")  # fmt: skip

    made = tree("ollama")
    (made / EXEMPT / "lib/ollama").mkdir(parents=True)
    library(made / EXEMPT / "lib/ollama/libggml-cpu-x64.so", "$ORIGIN:/build/x/bin:")
    expect("Ollama's tree is exempt", made, "deb", None)

    made = tree("beside-ollama")
    (made / f"{RESOURCES}/ollama-extra").mkdir()
    library(made / f"{RESOURCES}/ollama-extra/libggml.so.0", "/build/x/bin")
    expect("a folder that only starts like Ollama's is not exempt", made, "deb",
           "ollama-extra/libggml.so.0")  # fmt: skip

    made = tree("embedded")
    binary(made / cef.BINARY, installed, f"x{pf_lib_dir}/bin")
    expect("a binary holding the build-time backend dir fails", made, "deb",
           "contains the build-time backend directory")  # fmt: skip

    made = tree("binary-path")
    binary(made / cef.BINARY, f"{installed}:/home/dev/pf/ggml/src")
    expect("a binary with an absolute search path fails", made, "deb",
           f"{cef.BINARY}: search path entry not under $ORIGIN")  # fmt: skip

    # Every library bad, as in a package built before items.id=998: the binary's
    # result, which is found last, must still be reported.
    made = tree("all-bad")
    for name in sorted(EXPECTED - {GGML_BASE}):
        library(made / BACKENDS / name, "/home/dev/pf/ggml/src:")
    binary(made / cef.BINARY, installed, f"x{pf_lib_dir}/bin")
    expect("a long list of problems still ends with the binary's", made, "deb",
           "contains the build-time backend directory")  # fmt: skip

    made = tree("no-binary")
    (made / cef.BINARY).rename(made / "moved.bin")
    expect("a missing binary fails", made, "deb", f"no {cef.BINARY}")

    print(f"self-test: {cases} cases, {failures} failure(s); trees left in {root}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("packages", nargs="*", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path, help="where packages are unpacked")
    parser.add_argument("--pf-lib-dir", help="PRIVACY_FILTER_LIB_DIR of the build")
    parser.add_argument("--hide", action="append", default=[], help="another folder to hide")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    if not args.packages:
        parser.error("no packages given")
    # A mistyped directory would make the binary check pass on anything.
    if not args.pf_lib_dir or not Path(args.pf_lib_dir).is_absolute():
        parser.error("--pf-lib-dir must be the build's absolute PRIVACY_FILTER_LIB_DIR")
    if not (Path(args.pf_lib_dir) / "bin").is_dir():
        parser.error(f"--pf-lib-dir has no bin/ folder: {args.pf_lib_dir}")
    hidden = hidden_for([*args.hide, args.pf_lib_dir])
    print(f"hidden during ldd: {[str(d) for d in hidden]}")

    failed = False
    for package in args.packages:
        package = package.resolve()
        kind = cef.kind_of(package)
        into = Path(tempfile.mkdtemp(prefix=f"{kind}-", dir=work))
        cef.unpack(package, into)
        tree = into / "tree"
        problems, notes = check_tree(tree, kind, args.pf_lib_dir, hidden)
        print(f"\n== {package.name}  (in {tree})")
        for note in notes:
            print(f"   note: {note}")
        for problem in problems:
            print(f"   PROBLEM: {problem}")
        print(f"   {'FAIL' if problems else 'PASS'}")
        failed = failed or bool(problems)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
