#!/usr/bin/env python3
"""Check the glibc and libstdc++ versions that built Linux packages
(.deb, .rpm, .AppImage) need.

items.id=1000, decisions.id=980. Release packages are built in a debian:12
container, so no shipped file may need anything newer than that release has.
The AppImage alone is built in an ubuntu:24.04 container (items.id=1010):
--base ubuntu2404 holds it to that release's versions.

Every ELF file in each package is examined, found by its first four bytes, with
no exemption (the bundled Ollama included), and for an AppImage the package file
itself, which is the AppImage runtime. Only what a file NEEDS is read
(`readelf -V`, the version needs section); what it defines is ignored. It fails
on:

  * a GLIBC, GLIBCXX or CXXABI version above the limit below;
  * a named (not numbered) version of those three that is not on the list below;
  * a file readelf cannot read, or one with no section headers, whose version
    needs cannot be seen that way;
  * a package that lacks one of the files that must be there, so that an empty
    or half-built package cannot pass.

This proves symbol versions only. It does not show that anything loads or runs
on another system.

Needs Linux, bsdtar and readelf (and gcc and g++ for the self-test). The
unpacking is the CEF check's (scripts/cef/check_package.py), which has an
AppImage unpack itself with its own runtime; the application is not started.
The unpacked trees are left in the work directory.

Run:
    python3 scripts/release/check_glibc.py --work-dir <new or empty dir> <package>...
    python3 scripts/release/check_glibc.py --work-dir <dir> --self-test
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path


def _load(name: str, relative: str):
    """A sibling check, loaded by path: they share a file name."""
    path = Path(__file__).resolve().parents[1] / relative
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


sys.dont_write_bytecode = True  # no __pycache__ in the repo
ggml = _load("qr_ggml_check_package", "ggml/check_package.py")
cef = ggml.cef

# The newest that Debian 12 provides: glibc 2.36, and the libstdc++ of gcc 12.
LIMITS = {"GLIBC": (2, 36), "GLIBCXX": (3, 4, 30), "CXXABI": (1, 3, 13)}
BASES = {
    "debian12": LIMITS,
    # glibc 2.39, and the libstdc++ of gcc 14 that noble ships.
    "ubuntu2404": {"GLIBC": (2, 39), "GLIBCXX": (3, 4, 33), "CXXABI": (1, 3, 15)},
}
# Versions with a name in place of a number that a Debian 12 system has.
# GLIBC_ABI_DT_RELR arrived in 2.36. Any other name fails: later glibc releases
# add more of them, and GLIBC_PRIVATE ties a file to one exact glibc.
NAMED_ALLOWED = frozenset({"GLIBC_ABI_DT_RELR", "CXXABI_TM_1", "CXXABI_FLOAT128"})

BACKENDS = ggml.BACKENDS
OLLAMA = ggml.EXEMPT
# Each must be in every package, as an ELF file.
REQUIRED = (
    cef.BINARY,
    cef.HELPER,
    f"{cef.RESOURCE_CEF}/libcef.so",
    f"{OLLAMA}/bin/qr-ollama",
    f"{OLLAMA}/lib/ollama/llama-server",
    *(f"{BACKENDS}/{name}" for name in sorted(ggml.EXPECTED)),
)


class Unreadable(Exception):
    pass


def parse_needs(output: str) -> list[str]:
    """The version names in the version needs section of `readelf -V --wide`."""
    names: list[str] = []
    declared = 0
    files_seen = 0
    in_needs = False
    recognised = False
    for line in output.splitlines():
        if line and not line[0].isspace():
            # A heading starts a section; every line inside one is indented.
            header = re.match(r"Version needs section '[^']*' contains (\d+) entr", line)
            in_needs = header is not None
            if header:
                declared += int(header.group(1))
            if header or line.startswith(
                ("Version symbols section", "Version definition section",
                 "No version information found")  # fmt: skip
            ):
                recognised = True
            continue
        if not in_needs:
            continue
        if re.search(r"\bVersion: \d+\s+File: \S+\s+Cnt: \d+", line):
            files_seen += 1
            continue
        match = re.search(r"\bName: (\S+)\s+Flags:", line)
        if match:
            names.append(match.group(1))
    if not recognised:
        raise Unreadable("readelf printed no version section and did not say there is none")
    if files_seen != declared or (declared and not names):
        raise Unreadable(
            f"the version needs section declares {declared} entries; "
            f"read {files_seen} with {len(names)} version names"
        )
    return names


def run_readelf(option: list[str], path: Path) -> str:
    result = subprocess.run(
        ["readelf", *option, str(path)],
        capture_output=True,
        text=True,
        errors="replace",
        env={**os.environ, "LC_ALL": "C"},
    )
    if result.returncode != 0 or "readelf: Error" in result.stderr:
        raise Unreadable(f"readelf {' '.join(option)} failed: {result.stderr.strip()[:200]}")
    return result.stdout


def needed_versions(path: Path) -> list[str]:
    header = run_readelf(["-hW"], path)
    count = re.search(r"Number of section headers:\s+(\d+)", header)
    if count is None or int(count.group(1)) == 0:
        raise Unreadable("no section headers, so its version needs cannot be read")
    return parse_needs(run_readelf(["-V", "--wide"], path))


def split_version(name: str) -> tuple[str, tuple[int, ...] | None] | None:
    """(family, numbers), numbers None for a named version; None for a name of
    a family that is not limited here."""
    family = name.split("_", 1)[0]
    if family not in LIMITS or "_" not in name:
        return None
    rest = name[len(family) + 1 :]
    if re.fullmatch(r"\d+(\.\d+)*", rest):
        return family, tuple(int(p) for p in rest.split("."))
    return family, None


def dotted(numbers: tuple[int, ...]) -> str:
    return ".".join(str(n) for n in numbers)


def judge(names: list[str], limits: dict) -> list[str]:
    problems = []
    for name in sorted(set(names)):
        parsed = split_version(name)
        if parsed is None:
            continue
        family, numbers = parsed
        if numbers is None:
            if name not in NAMED_ALLOWED:
                problems.append(f"needs {name}, which is not on the allowed list")
        elif numbers > limits[family]:
            problems.append(f"needs {name}, above {family}_{dotted(limits[family])}")
    return problems


def is_elf(path: Path) -> bool:
    with path.open("rb") as handle:
        return handle.read(4) == b"\x7fELF"


def elf_files(tree: Path) -> list[Path]:
    """Every regular ELF file below `tree`. A link is not followed: what it
    points to inside the package is found on its own."""
    found = []
    for directory, _, names in os.walk(tree):
        for name in names:
            path = Path(directory) / name
            if not path.is_symlink() and path.is_file() and is_elf(path):
                found.append(path)
    return sorted(found)


def check_files(files: list[tuple[str, Path]], limits: dict = LIMITS) -> tuple[list[str], list[str]]:
    """`files` as (label, path). Returns the problems, and the highest version
    of each family with a file that needs it."""
    problems: list[str] = []
    highest: dict[str, tuple[tuple[int, ...], str]] = {}
    for label, path in files:
        try:
            names = needed_versions(path)
        except Unreadable as error:
            problems.append(f"{label}: unreadable: {error}")
            continue
        problems += [f"{label}: {p}" for p in judge(names, limits)]
        for name in names:
            parsed = split_version(name)
            if parsed and parsed[1] is not None:
                family, numbers = parsed
                if family not in highest or numbers > highest[family][0]:
                    highest[family] = (numbers, label)
    notes = []
    for family in LIMITS:
        if family in highest:
            numbers, label = highest[family]
            notes.append(f"highest {family}: {dotted(numbers)}  ({label})")
        else:
            notes.append(f"highest {family}: none needed")
    return problems, notes


def check_tree(tree: Path, package: Path | None, limits: dict = LIMITS) -> tuple[list[str], list[str]]:
    """One unpacked package; `package` is the AppImage file, or None."""
    found = elf_files(tree)
    relative = {str(p.relative_to(tree)) for p in found}
    problems = [f"missing, or not an ELF file: {r}" for r in REQUIRED if r not in relative]
    files = [(str(p.relative_to(tree)), p) for p in found]
    if package is not None:
        if is_elf(package):
            files.append(("the AppImage file (its runtime)", package))
        else:
            problems.append("the AppImage file is not an ELF file")
    if not found:
        problems.append("no ELF file in the package")
    bad, notes = check_files(files, limits)
    return problems + bad, [f"ELF files examined: {len(files)}", *notes]


# -- self-test ---------------------------------------------------------------

# `readelf -V --wide` as binutils prints it, shortened.
NEEDS = """
Version symbols section '.gnu.version' contains 3 entries:
 Addr: 0x0000000000000600  Offset: 0x00000600  Link: 6 (.dynsym)
  000:   0 (*local*)       2 (GLIBC_2.2.5)

Version needs section '.gnu.version_r' contains 2 entries:
 Addr: 0x0000000000000610  Offset: 0x00000610  Link: 7 (.dynstr)
  000000: Version: 1  File: libc.so.6  Cnt: 2
  0x0010:   Name: GLIBC_2.2.5  Flags: none  Version: 3
  0x0020:   Name: {libc}  Flags: none  Version: 2
  0x0030: Version: 1  File: libstdc++.so.6  Cnt: 1
  0x0040:   Name: {cxx}  Flags: none  Version: 4
"""
DEFINITIONS = """
Version definition section '.gnu.version_d' contains 2 entries:
 Addr: 0x0000000000000700  Offset: 0x00000700  Link: 7 (.dynstr)
  000000: Rev: 1  Flags: BASE  Index: 1  Cnt: 1  Name: libstdc++.so.6
  0x001c: Rev: 1  Flags: none  Index: 2  Cnt: 1  Name: GLIBCXX_3.4.99
"""


def self_test(work: Path) -> int:
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    results: list[bool] = []

    def report(label: str, ok: bool, detail: object = "") -> None:
        results.append(ok)
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {detail}"))

    # -- the parser and the rule, on fixed text
    def text(label: str, output: str, wanted: str | None) -> None:
        try:
            problems = judge(parse_needs(output), LIMITS)
        except Unreadable as error:
            problems = [f"unreadable: {error}"]
        ok = not problems if wanted is None else any(wanted in p for p in problems)
        report(label, ok, problems)

    def needs(libc: str = "GLIBC_2.36", cxx: str = "GLIBCXX_3.4.30") -> str:
        return NEEDS.format(libc=libc, cxx=cxx)

    text("versions at the limits pass", needs(), None)
    text("a CXXABI at the limit passes", needs(cxx="CXXABI_1.3.13"), None)
    text("a newer glibc fails", needs(libc="GLIBC_2.37"), "needs GLIBC_2.37")
    text("2.4 is older than 2.36", needs(libc="GLIBC_2.4"), None)
    text("a three part glibc above fails", needs(libc="GLIBC_2.36.1"), "needs GLIBC_2.36.1")
    text("a newer libstdc++ fails", needs(cxx="GLIBCXX_3.4.31"), "needs GLIBCXX_3.4.31")
    text("a newer CXXABI fails", needs(cxx="CXXABI_1.3.14"), "needs CXXABI_1.3.14")
    text("the 2.36 relocation name passes", needs(libc="GLIBC_ABI_DT_RELR"), None)
    text("another named glibc version fails", needs(libc="GLIBC_ABI_GNU2_TLS"), "allowed list")
    text("GLIBC_PRIVATE fails", needs(libc="GLIBC_PRIVATE"), "allowed list")
    text("a definition is not a need", needs() + DEFINITIONS, None)
    text("a definitions-only file passes", DEFINITIONS, None)
    text("a file with no versions passes", "\nNo version information found in this file.\n", None)
    text("empty output is unreadable", "", "unreadable")
    text("other output is unreadable", "readelf: not something\n", "unreadable")
    text("a cut needs section is unreadable", needs().split("  0x0030:")[0], "unreadable")

    # -- real files
    def compile_to(out: Path, compiler: str, source: str, code: str, *args: str) -> None:
        (root / source).write_text(code)
        subprocess.run([compiler, "-o", str(out), str(root / source), *args], check=True)

    plain = root / "plain"
    compile_to(plain, "gcc", "plain.c", "#include <stdio.h>\nint main(void) { puts(\"x\"); return 0; }\n")
    cxx = root / "cxx"
    compile_to(cxx, "g++", "cxx.cpp",
               "#include <iostream>\n#include <string>\n"
               "int main() { std::string s(\"x\"); std::cout << s << std::endl; return 0; }\n")  # fmt: skip

    def real(label: str, path: Path, limits: dict, wanted: str | None) -> None:
        problems, _ = check_files([(path.name, path)], limits)
        ok = not problems if wanted is None else any(wanted in p for p in problems)
        report(label, ok, problems)

    open_limits = {family: (999,) for family in LIMITS}
    real("a compiled C program is read", plain, open_limits, None)
    real("and fails a lowered glibc limit", plain, {**open_limits, "GLIBC": (2, 0)}, "needs GLIBC_")
    real("a compiled C++ program fails a lowered libstdc++ limit", cxx,
         {**open_limits, "GLIBCXX": (3, 0)}, "needs GLIBCXX_")  # fmt: skip
    broken = root / "broken"
    broken.write_bytes(plain.read_bytes()[:100])
    real("a cut ELF file is unreadable", broken, LIMITS, "unreadable")

    # -- package trees
    static = root / "static.so"
    compile_to(static, "gcc", "bare.c", "int bare(void) { return 1; }\n",
               "-shared", "-fPIC", "-nostdlib")  # fmt: skip

    def tree(name: str, without: str | None = None) -> Path:
        made = root / name
        for relative in REQUIRED:
            if relative != without:
                (made / relative).parent.mkdir(parents=True, exist_ok=True)
                (made / relative).write_bytes(static.read_bytes())
        return made

    def package(label: str, made: Path, wanted: str | None, file: Path | None = None,
                limits: dict = LIMITS) -> None:  # fmt: skip
        problems, _ = check_tree(made, file, limits)
        ok = not problems if wanted is None else any(wanted in p for p in problems)
        report(label, ok, problems)

    package("a complete tree passes", tree("complete"), None)
    package("a complete tree with an AppImage file passes", tree("with-file"), None, static)
    for index, relative in enumerate(
        (cef.BINARY, f"{BACKENDS}/libggml.so.0", f"{cef.RESOURCE_CEF}/libcef.so",
         f"{OLLAMA}/bin/qr-ollama", f"{OLLAMA}/lib/ollama/llama-server")  # fmt: skip
    ):
        package(f"a tree without {relative} fails", tree(f"without-{index}", relative),
                f"missing, or not an ELF file: {relative}")  # fmt: skip
    script = tree("script", cef.BINARY)
    (script / cef.BINARY).parent.mkdir(parents=True, exist_ok=True)
    (script / cef.BINARY).write_text("#!/bin/sh\n")
    package("a script in the binary's place fails", script, "missing, or not an ELF file")
    (root / "empty").mkdir()
    package("an empty tree fails", root / "empty", "no ELF file in the package")
    extra = tree("extra")
    (extra / OLLAMA / "lib/ollama/more.so").write_bytes(plain.read_bytes())
    package("an extra file under Ollama is held to the limit", extra,
            "more.so: needs GLIBC_", limits={**open_limits, "GLIBC": (2, 0)})  # fmt: skip
    package("the AppImage file is held to the limit", tree("file-too-new"),
            "its runtime): needs GLIBC_", plain, {**open_limits, "GLIBC": (2, 0)})  # fmt: skip
    linked = tree("linked")
    (linked / "usr/lib/outside.so").symlink_to(plain)
    package("a link out of the package is not followed", linked, None,
            limits={**open_limits, "GLIBC": (2, 0)})  # fmt: skip

    noble = BASES["ubuntu2404"]
    report("noble takes glibc 2.39, which bookworm refuses",
           not judge(["GLIBC_2.39"], noble) and bool(judge(["GLIBC_2.39"], LIMITS)))  # fmt: skip
    report("noble refuses glibc 2.40", bool(judge(["GLIBC_2.40"], noble)))

    failures = results.count(False)
    print(f"self-test: {len(results)} cases, {failures} failure(s); files left in {root}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("packages", nargs="*", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path, help="where packages are unpacked")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--base", choices=sorted(BASES), default="debian12")
    parser.add_argument("--file", type=Path, help="check one ELF file, not a package")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    limits = BASES[args.base]
    if args.file:
        problems, notes = check_files([(args.file.name, args.file.resolve())], limits)
        for line in [*notes, *(f"PROBLEM: {p}" for p in problems), "FAIL" if problems else "PASS"]:
            print(line)
        return 1 if problems else 0
    if not args.packages:
        parser.error("no packages given")

    print(f"limits ({args.base}): " + ", ".join(f"{f} {dotted(v)}" for f, v in limits.items()))
    failed = False
    for package in args.packages:
        package = package.resolve()
        kind = cef.kind_of(package)
        into = Path(tempfile.mkdtemp(prefix=f"{kind}-", dir=work))
        cef.unpack(package, into)
        problems, notes = check_tree(
            into / "tree", package if kind == "appimage" else None, limits
        )
        print(f"\n== {package.name}  (in {into / 'tree'})")
        for note in notes:
            print(f"   note: {note}")
        for problem in problems:
            print(f"   PROBLEM: {problem}")
        print(f"   {'FAIL' if problems else 'PASS'}")
        failed = failed or bool(problems)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
