#!/usr/bin/env python3
"""Checks that a macOS binary carries SQLCipher and OpenSSL inside it.

items.id=700, decisions.id=995 and 983 point 4, for Mach-O files. The Linux
package check is check_crypto_linkage.py; this is its macOS counterpart for the
CI job, which builds a debug app and a debug cdylib. For each file it prints
the dylib list and FAILS on:

1. any linked dylib named libsqlite3*, libsqlcipher*, libssl* or libcrypto*:
   the app links SQLCipher and OpenSSL statically, and a plain SQLite writes
   plaintext;
2. any DEFINED external symbol sqlite3_*, sqlcipher_*, SSL_*, EVP_* or
   OPENSSL_* (nm -gU): WebKit loads the system's SQLite into the same process,
   and an exported symbol can rebind its calls to the app's copy;
3. any UNDEFINED symbol with one of those names (nm -gu): the binary would take
   it from an outside library;
4. a tool that fails or is missing, and output that is empty or cannot be read
   in full. An empty symbol table is a failure, never a pass.

WHAT THIS IS FOR: nothing here chooses a linker option. Build.rs emits no symbol
hiding option for macOS, because Apple's linker has no --exclude-libs and the
replacement was a guess. Run this on the built files; --report prints every
forbidden symbol found instead of stopping at the count, so that a build with
and a build without a candidate option can be compared and the result recorded.

SCOPE: Mach-O executables and dynamic libraries. A static library (.a) holds
every object it was made from and is not meaningful here.

WHAT IT DOES NOT SHOW: that the app starts, opens an encrypted database or
completes an HTTPS request. Nothing here runs the binary.

Needs macOS (otool, nm). The parsers and the self-test run anywhere:
    python3 scripts/release/check_macos_linkage.py <binary>...
    python3 scripts/release/check_macos_linkage.py --report <binary>...
    python3 scripts/release/check_macos_linkage.py --self-test
"""

from __future__ import annotations

import argparse
import os
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True  # no __pycache__ in the repo

FORBIDDEN_DYLIBS = ("libsqlite3", "libsqlcipher", "libssl", "libcrypto")
FORBIDDEN_SYMBOLS = ("sqlite3_", "sqlcipher_", "SSL_", "EVP_", "OPENSSL_")


class Unreadable(Exception):
    pass


def run(program: str, options: list[str], path: Path) -> str:
    try:
        result = subprocess.run(
            [program, *options, str(path)],
            capture_output=True,
            text=True,
            errors="replace",
            env={**os.environ, "LC_ALL": "C"},
        )
    except OSError as error:
        raise Unreadable(f"{program} could not be run: {error}") from error
    if result.returncode != 0:
        raise Unreadable(f"{program} {' '.join(options)} failed: {result.stderr.strip()}")
    return result.stdout


def parse_dylibs(output: str) -> list[str]:
    """`otool -L`: the first line names the file, each later one a dylib path
    followed by "(compatibility version ..., current version ...)"."""
    lines = [line for line in output.splitlines() if line.strip()]
    if not lines or not lines[0].rstrip().endswith(":"):
        raise Unreadable("otool -L output has no file header line")
    paths = []
    for line in lines[1:]:
        if not line[0].isspace() or " (compatibility version" not in line:
            raise Unreadable(f"unreadable otool -L line: {line!r}")
        paths.append(line.strip().split(" (compatibility version")[0])
    return paths


def parse_symbols(output: str) -> list[str]:
    """`nm -gU` or `nm -gu`: "<address> <type> <name>" for a defined symbol and
    "<type> <name>" style for an undefined one; the name is the last field. A
    C name carries a leading underscore, which is removed."""
    names = []
    for line in output.splitlines():
        if not line.strip():
            continue
        parts = line.split()
        if len(parts) < 2:
            raise Unreadable(f"unreadable nm line: {line!r}")
        name = parts[-1]
        names.append(name[1:] if name.startswith("_") else name)
    return names


def judge(dylibs: list[str], defined: list[str], undefined: list[str]) -> list[str]:
    problems = []
    for path in dylibs:
        if os.path.basename(path).startswith(FORBIDDEN_DYLIBS):
            problems.append(f"links the dylib {path}")
    for label, names in (("exports", defined), ("imports", undefined)):
        bad = sorted({n for n in names if n.startswith(FORBIDDEN_SYMBOLS)})
        if bad:
            problems.append(f"{label} {len(bad)} forbidden symbol(s): {', '.join(bad[:5])}")
    return problems


def forbidden(names: list[str]) -> list[str]:
    return sorted({n for n in names if n.startswith(FORBIDDEN_SYMBOLS)})


def inspect(binary: Path) -> tuple[list[str], list[str], list[str]]:
    dylibs = parse_dylibs(run("otool", ["-L"], binary))
    defined = parse_symbols(run("nm", ["-gU"], binary))
    undefined = parse_symbols(run("nm", ["-gu"], binary))
    if not defined and not undefined:
        raise Unreadable("nm lists no symbol at all: refusing to pass an empty table")
    return dylibs, defined, undefined


# -- the self-test: the parsers and the judgement, on text, anywhere ----------

OTOOL_OK = """/tmp/quietrabbit:
\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1351.0.0)
\t/System/Library/Frameworks/WebKit.framework/Versions/A/WebKit (compatibility version 614.0.0, current version 614.1.2)
"""
OTOOL_SQLITE = OTOOL_OK + "\t/usr/lib/libsqlite3.dylib (compatibility version 9.0.0, current version 357.0.0)\n"
OTOOL_CRYPTO = OTOOL_OK + "\t@rpath/libcrypto.3.dylib (compatibility version 3.0.0, current version 3.0.0)\n"
NM_DEFINED_OK = "0000000100001000 T _main\n0000000100002000 T _qr_entry\n"
NM_DEFINED_BAD = NM_DEFINED_OK + "0000000100003000 T _sqlite3_open\n0000000100004000 T _EVP_EncryptInit\n"
NM_UNDEF_OK = "                 U _malloc\n                 U _dlopen\n"
NM_UNDEF_BAD = NM_UNDEF_OK + "                 U _OPENSSL_init_ssl\n"


def self_test() -> int:
    failures = []

    def expect(label: str, got, wanted) -> None:
        if got != wanted:
            failures.append(f"{label}: got {got!r}, wanted {wanted!r}")

    ok_libs = parse_dylibs(OTOOL_OK)
    expect("dylib parse", ok_libs[0], "/usr/lib/libSystem.B.dylib")
    expect("clean", judge(ok_libs, parse_symbols(NM_DEFINED_OK), parse_symbols(NM_UNDEF_OK)), [])
    expect("leading underscore removed", parse_symbols(NM_DEFINED_BAD)[2], "sqlite3_open")
    # One case per rule, each reporting exactly one problem.
    one = lambda p: len(p) == 1
    cases = {
        "sqlite dylib": judge(parse_dylibs(OTOOL_SQLITE), [], []),
        "crypto dylib": judge(parse_dylibs(OTOOL_CRYPTO), [], []),
        "exported": judge(ok_libs, parse_symbols(NM_DEFINED_BAD), []),
        "imported": judge(ok_libs, [], parse_symbols(NM_UNDEF_BAD)),
    }
    for label, problems in cases.items():
        expect(f"{label} count", one(problems), True)
    expect("exported names both", forbidden(parse_symbols(NM_DEFINED_BAD)), ["EVP_EncryptInit", "sqlite3_open"])
    # A name that only contains a forbidden word is not forbidden.
    expect("substring", judge(ok_libs, ["my_sqlite3_wrapper", "libsqlite3x"], []), [])
    # Unreadable input fails, never passes.
    for label, text, parser in (
        ("no header", "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1.0.0)\n", parse_dylibs),
        ("empty otool", "", parse_dylibs),
        ("bad dylib line", "/tmp/x:\n\tgarbage\n", parse_dylibs),
        ("bad nm line", "oops\n", parse_symbols),
    ):
        try:
            parser(text)
            failures.append(f"{label}: accepted")
        except Unreadable:
            pass
    if failures:
        print("\n".join(f"SELF-TEST FAILED: {f}" for f in failures), file=sys.stderr)
        return 1
    print("self-test: all cases passed")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("binaries", nargs="*", type=Path)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--report", action="store_true", help="print every forbidden symbol")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.binaries:
        parser.error("name at least one binary, or --self-test")
    status = 0
    for binary in args.binaries:
        try:
            dylibs, defined, undefined = inspect(binary)
        except Unreadable as error:
            print(f"FAIL {binary}: {error}", file=sys.stderr)
            status = 1
            continue
        print(f"{binary}: {len(dylibs)} dylib(s): {', '.join(dylibs)}")
        print(f"  defined external symbols: {len(defined)}; undefined: {len(undefined)}")
        if args.report:
            print(f"  forbidden defined: {forbidden(defined)}")
            print(f"  forbidden undefined: {forbidden(undefined)}")
        problems = judge(dylibs, defined, undefined)
        for problem in problems:
            print(f"FAIL {binary}: {problem}", file=sys.stderr)
        status |= bool(problems)
    return status


if __name__ == "__main__":
    sys.exit(main())
