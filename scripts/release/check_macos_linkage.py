#!/usr/bin/env python3
"""Checks that a macOS binary carries SQLCipher and OpenSSL inside it.

items.id=700, decisions.id=995 and 983 point 4, for Mach-O files. The Linux
package check is check_crypto_linkage.py; this is its macOS counterpart for the
CI job, which builds debug binaries and a debug cdylib. For each file it prints
the dylib list and FAILS on:

1. any linked dylib whose name starts with libsqlite3, libsqlcipher, libssl or
   libcrypto, or whose path holds "sqlcipher", in any letter case: the app links
   SQLCipher and OpenSSL statically, and a plain SQLite writes plaintext;
2. any DEFINED external symbol (nm -gU) that one of the --archive files defines,
   or named sqlite3_*, sqlcipher_*, SSL_*, EVP_* or OPENSSL_*: WebKit loads the
   system's SQLite into the same process, and an exported symbol can rebind its
   calls to the app's copy;
3. any UNDEFINED symbol judged the same way (nm -gu): the binary would take it
   from an outside library;
4. a tool that fails or is missing, and output that is empty or cannot be read
   in full. An empty symbol table is a failure, never a pass.

WHAT THIS IS FOR: nothing here chooses a linker option. Apple's linker has no
--exclude-libs; what build.rs passes instead is build_gate::symbol_hiding_link_arg,
and this shows whether it works. Run it on the built files; --report prints every
forbidden symbol found instead of stopping at the count, so that a build with
and a build without an option can be compared and the result recorded.

JUDGE BY ORIGIN: pass --archive for libsqlcipher.a and libcrypto.a of the prefix
the build used. libcrypto defines far more than the five name prefixes (CRYPTO_,
ERR_, BIO_, RAND_, X509_ and others). Without --archive only the names are
judged and the output says so: that is not a gate.

SCOPE: Mach-O executables and dynamic libraries. A static library (.a) holds
every object it was made from and is not a file to check.

WHAT IT DOES NOT SHOW: that the app starts, opens an encrypted database or
completes an HTTPS request. Nothing here runs the binary.

Needs macOS (otool, nm). The parsers and the self-test run anywhere:
    python3 scripts/release/check_macos_linkage.py \
        --archive <prefix>/lib/libsqlcipher.a --archive <prefix>/lib/libcrypto.a <binary>...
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
    """`nm -gU` or `nm -gu` as Apple's nm prints them (read on macos-26, run
    50531676651): a defined symbol is "<address> <type> <name>", an undefined one
    is the BARE name, one field and nothing else. A C name carries a leading
    underscore, which is removed. A line ending in ":" names a file or archive
    member, which a single Mach-O never has: that is not a symbol table this
    parser has read, so it fails."""
    names = []
    for line in output.splitlines():
        if not line.strip():
            continue
        parts = line.split()
        if line.rstrip().endswith(":"):
            raise Unreadable(f"unreadable nm line: {line!r}")
        if len(parts) == 1:
            name = parts[0]
        elif len(parts) >= 3 and len(parts[1]) == 1:
            name = parts[2]  # "<address> <type> <name>", also "... (indirect for ...)"
        else:
            name = parts[-1]  # "<type> <name>", as GNU nm prints an undefined one
        names.append(name[1:] if name.startswith("_") else name)
    return names


def parse_archive(output: str) -> set[str]:
    """`nm -gU` on a static archive: the same symbol lines, with a line ending in
    ":" before each member."""
    body = "\n".join(line for line in output.splitlines() if not line.rstrip().endswith(":"))
    return set(parse_symbols(body))


def archive_symbols(archive: Path) -> set[str]:
    names = parse_archive(run("nm", ["-gU"], archive))
    if not names:
        raise Unreadable(f"nm lists no symbol in {archive}: refusing to judge against nothing")
    return names


def judge(
    dylibs: list[str],
    defined: list[str],
    undefined: list[str],
    origin: frozenset[str] | set[str] = frozenset(),
) -> list[str]:
    problems = []
    for path in dylibs:
        lower = path.lower()
        if os.path.basename(lower).startswith(FORBIDDEN_DYLIBS) or "sqlcipher" in lower:
            problems.append(f"links the dylib {path}")
    for label, names in (("exports", defined), ("imports", undefined)):
        bad = forbidden(names, origin)
        if bad:
            problems.append(f"{label} {len(bad)} forbidden symbol(s): {', '.join(bad[:5])}")
    return problems


def forbidden(names: list[str], origin: frozenset[str] | set[str] = frozenset()) -> list[str]:
    return sorted({n for n in names if n in origin or n.startswith(FORBIDDEN_SYMBOLS)})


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
# The shapes Apple's nm prints: defined with address and type, undefined bare.
NM_DEFINED_OK = "0000000100001000 T _main\n0000000100002000 T _qr_entry\n0000000100000000 T __mh_execute_header\n"
NM_DEFINED_BAD = NM_DEFINED_OK + "0000000100003000 T _sqlite3_open\n0000000100004000 T _EVP_EncryptInit\n"
NM_UNDEF_OK = "_CCRandomGenerateBytes\n_malloc\n_dlopen\ndyld_stub_binder\n"
NM_UNDEF_BAD = NM_UNDEF_OK + "_OPENSSL_init_ssl\n"


NM_ARCHIVE = """
libcrypto.a(mem.o):
0000000000000000 T _CRYPTO_malloc
0000000000000010 S _ossl_table

libcrypto.a(err.o):
0000000000000000 T _ERR_get_error
"""


def end_to_end(expect) -> None:
    """The whole program, with stand-ins for otool and nm that print the real
    shapes. --report must run to the end: on macOS it once stopped at the first
    undefined symbol, whose line has one field."""
    import stat
    import tempfile

    with tempfile.TemporaryDirectory() as tmp:
        stubs = Path(tmp) / "bin"
        stubs.mkdir()

        def stub(name: str, body: str) -> None:
            path = stubs / name
            path.write_text("#!/bin/sh\n" + body)
            path.chmod(path.stat().st_mode | stat.S_IXUSR)

        def install(otool: str, defined: str, undefined: str, archive: str = NM_ARCHIVE) -> None:
            stub("otool", f"cat <<'END'\n{otool}END\n")
            stub(
                "nm",
                f'case "$2" in *.a) cat <<\'END\'\n{archive}END\nexit 0;; esac\n'
                f'case "$1" in -gU) cat <<\'END\'\n{defined}END\n;; -gu) cat <<\'END\'\n{undefined}END\n;; *) exit 2;; esac\n',
            )

        binary = Path(tmp) / "binary"
        binary.write_text("not a real Mach-O: the stand-ins never read it")
        env = {**os.environ, "PATH": f"{stubs}{os.pathsep}{os.environ.get('PATH', '')}"}

        def run(*options: str) -> subprocess.CompletedProcess:
            return subprocess.run(
                [sys.executable, "-I", str(Path(__file__).resolve()), *options, str(binary)],
                capture_output=True,
                text=True,
                env=env,
            )

        install(OTOOL_OK, NM_DEFINED_OK, NM_UNDEF_OK)
        clean = run("--report")
        expect("end to end, clean: status", clean.returncode, 0)
        expect("end to end, clean: report reached", "forbidden undefined: []" in clean.stdout, True)
        expect("end to end, clean: counts", "defined external symbols: 3; undefined: 4" in clean.stdout, True)
        install(OTOOL_OK, NM_DEFINED_BAD, NM_UNDEF_BAD)
        bad = run("--report")
        expect("end to end, bad: status", bad.returncode, 1)
        expect("end to end, bad: both lists printed", "OPENSSL_init_ssl" in bad.stdout and "sqlite3_open" in bad.stdout, True)
        # An exported name no prefix covers fails only when judged by origin.
        with_crypto = NM_DEFINED_OK + "0000000100003000 T _CRYPTO_malloc\n"
        install(OTOOL_OK, with_crypto, NM_UNDEF_OK)
        expect("end to end, names only misses it", run().returncode, 0)
        expect("end to end, origin finds it", run("--archive", "libcrypto.a").returncode, 1)
        install(OTOOL_OK, NM_DEFINED_OK, NM_UNDEF_OK, archive="")
        expect("end to end, empty archive: status", run("--archive", "libcrypto.a").returncode, 1)
        install(OTOOL_OK, "", "")
        empty = run()
        expect("end to end, empty table: status", empty.returncode, 1)


def self_test() -> int:
    failures = []

    def expect(label: str, got, wanted) -> None:
        if got != wanted:
            failures.append(f"{label}: got {got!r}, wanted {wanted!r}")

    ok_libs = parse_dylibs(OTOOL_OK)
    expect("dylib parse", ok_libs[0], "/usr/lib/libSystem.B.dylib")
    expect("clean", judge(ok_libs, parse_symbols(NM_DEFINED_OK), parse_symbols(NM_UNDEF_OK)), [])
    expect("leading underscore removed", parse_symbols(NM_DEFINED_BAD)[3], "sqlite3_open")
    expect("defined line: address and type", parse_symbols(NM_DEFINED_OK)[0], "main")
    expect("undefined line: bare name", parse_symbols(NM_UNDEF_OK)[0], "CCRandomGenerateBytes")
    expect("all undefined names read", len(parse_symbols(NM_UNDEF_OK)), 4)
    expect("a name without underscore is kept", parse_symbols(NM_UNDEF_OK)[3], "dyld_stub_binder")
    expect("indirect line", parse_symbols("0000000100005000 I _foo (indirect for _bar)\n"), ["foo"])
    expect("GNU style undefined line", parse_symbols("                 U _malloc\n"), ["malloc"])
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
    origin = parse_archive(NM_ARCHIVE)
    expect("archive members read", sorted(origin), ["CRYPTO_malloc", "ERR_get_error", "ossl_table"])
    expect("origin export", one(judge(ok_libs, ["ossl_table"], [], origin)), True)
    expect("origin import", one(judge(ok_libs, [], ["ERR_get_error"], origin)), True)
    expect("origin, clean", judge(ok_libs, ["main"], ["malloc"], origin), [])
    for path in ("/usr/local/lib/libSQLite3.dylib", "@rpath/SQLCipher.framework/Versions/A/SQLCipher"):
        expect(f"dylib in another case: {path}", one(judge([path], [], [])), True)
    # Unreadable input fails, never passes.
    for label, text, parser in (
        ("no header", "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0, current version 1.0.0)\n", parse_dylibs),
        ("empty otool", "", parse_dylibs),
        ("bad dylib line", "/tmp/x:\n\tgarbage\n", parse_dylibs),
        ("nm file header", "libx.a(x.o):\n0000000000000000 T _x\n", parse_symbols),
    ):
        try:
            parser(text)
            failures.append(f"{label}: accepted")
        except Unreadable:
            pass
    end_to_end(expect)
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
    parser.add_argument(
        "--archive",
        action="append",
        default=[],
        type=Path,
        help="a static library whose symbols the binary may neither export nor import",
    )
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    if not args.binaries:
        parser.error("name at least one binary, or --self-test")
    origin: set[str] = set()
    try:
        for archive in args.archive:
            origin |= archive_symbols(archive)
    except Unreadable as error:
        print(f"FAIL: {error}", file=sys.stderr)
        return 1
    if origin:
        print(f"judging by origin: {len(origin)} symbol(s) of {len(args.archive)} archive(s), and by name")
    else:
        print("JUDGED BY NAME ONLY (no --archive): not a gate")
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
            print(f"  forbidden defined: {forbidden(defined, origin)}")
            print(f"  forbidden undefined: {forbidden(undefined, origin)}")
        problems = judge(dylibs, defined, undefined, origin)
        for problem in problems:
            print(f"FAIL {binary}: {problem}", file=sys.stderr)
        status |= bool(problems)
    return status


if __name__ == "__main__":
    sys.exit(main())
