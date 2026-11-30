#!/usr/bin/env python3
"""Checks that the app binary in a package carries SQLCipher and OpenSSL inside it.

items.id=1001, decisions.id=983 point 4. For usr/bin/quietrabbit in each
package it prints the NEEDED list and FAILS on:

1. any NEEDED libsqlite3*, libsqlcipher*, libssl* or libcrypto*: a release links
   SQLCipher and OpenSSL statically, and a plain SQLite writes plaintext;
2. any DEFINED dynamic symbol sqlite3_*, sqlcipher_*, SSL_*, EVP_* or
   OPENSSL_*: WebKitGTK and libsoup load the system's SQLite into the same
   process, and an exported symbol rebinds their calls to the app's copy
   (build.rs hides them with -Wl,--exclude-libs,ALL);
3. any UNDEFINED (imported) dynamic symbol with one of those names, weak ones
   too: the binary would take it from an outside library. With no forbidden
   NEEDED, that is one another library pulls in, as WebKitGTK pulls in the
   system's plain SQLite;
4. a readelf that fails, a file without a dynamic section or dynamic symbol
   table, and output that cannot be read in full.

SCOPE: the app binary only. WebKit's libsqlite3.so.0, and whatever system
libraries an AppImage carries for WebKit and others, are legitimate.

WHAT IT DOES NOT SHOW: that the shipped app starts, opens an encrypted database
or completes an HTTPS request. Nothing here runs the binary (items.id=985).

Needs Linux, readelf and bsdtar (and gcc and ar for the self-test).

Run:
    python3 scripts/release/check_crypto_linkage.py --work-dir <new dir> <package>...
    python3 scripts/release/check_crypto_linkage.py --work-dir <dir> --self-test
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


def _load_cef_check():
    """The CEF check, loaded by path: its unpacking is the packages' one reader."""
    path = Path(__file__).resolve().parents[1] / "cef/check_package.py"
    spec = importlib.util.spec_from_file_location("qr_cef_check_package", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


sys.dont_write_bytecode = True  # no __pycache__ in the repo
cef = _load_cef_check()

FORBIDDEN_NEEDED = ("libsqlite3", "libsqlcipher", "libssl", "libcrypto")
FORBIDDEN_SYMBOLS = ("sqlite3_", "sqlcipher_", "SSL_", "EVP_", "OPENSSL_")

SYMBOL_ROW = re.compile(
    r"^\s*(\d+):\s+[0-9a-fA-F]+\s+\S+\s+\S+\s+\S+\s+\S+(?:\s+\[[^\]]*\])?\s+(\S+)(?:\s+(\S+))?"
)


class Unreadable(Exception):
    pass


def readelf(options: list[str], path: Path, program: str = "readelf") -> str:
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
        raise Unreadable(
            f"{program} {' '.join(options)} failed ({result.returncode}): "
            f"{result.stderr.strip()[:300]}"
        )
    return result.stdout


def parse_needed(output: str) -> list[str]:
    """The DT_NEEDED names in the output of `readelf -d --wide`."""
    if "Dynamic section at offset" not in output:
        raise Unreadable("readelf showed no dynamic section")
    lines = [line for line in output.splitlines() if "(NEEDED)" in line]
    names = []
    for line in lines:
        match = re.search(r"\(NEEDED\)\s+Shared library: \[(.*)\]\s*$", line)
        if not match:
            raise Unreadable(f"unreadable NEEDED line: {line.strip()}")
        names.append(match.group(1))
    return names


def parse_symbols(output: str) -> list[tuple[str, str]]:
    """(section index, name without its version) for every row of
    `readelf --dyn-syms --wide`. Every declared row must be read."""
    header = re.search(r"Symbol table '\.dynsym' contains (\d+) entr", output)
    if header is None:
        raise Unreadable("readelf showed no dynamic symbol table")
    rows = []
    for line in output.splitlines():
        match = SYMBOL_ROW.match(line)
        if match:
            rows.append((match.group(2), (match.group(3) or "").split("@", 1)[0]))
    if len(rows) != int(header.group(1)):
        raise Unreadable(
            f"the dynamic symbol table declares {header.group(1)} entries; read {len(rows)}"
        )
    return rows


def summary(names: list[str]) -> str:
    return ", ".join(names[:8]) + (" ..." if len(names) > 8 else "")


def judge(needed: list[str], symbols: list[tuple[str, str]]) -> list[str]:
    problems = [
        f"NEEDED {name}: must be linked into the binary"
        for name in needed
        if name.startswith(FORBIDDEN_NEEDED)
    ]
    exported = sorted(
        {name for section, name in symbols if section != "UND" and name.startswith(FORBIDDEN_SYMBOLS)}
    )
    if exported:
        problems.append(
            f"defines {len(exported)} dynamic symbol(s) that must stay hidden: {summary(exported)}"
        )
    imported = sorted(
        {name for section, name in symbols if section == "UND" and name.startswith(FORBIDDEN_SYMBOLS)}
    )
    if imported:
        problems.append(
            f"imports {len(imported)} symbol(s) that must come from inside the binary: "
            f"{summary(imported)}"
        )
    return problems


def check_binary(binary: Path, program: str = "readelf") -> tuple[list[str], list[str]]:
    """(NEEDED, problems) for one file."""
    try:
        needed = parse_needed(readelf(["-d", "--wide"], binary, program))
        symbols = parse_symbols(readelf(["--dyn-syms", "--wide"], binary, program))
    except Unreadable as error:
        return [], [str(error)]
    return needed, judge(needed, symbols)


def report(label: str, needed: list[str], problems: list[str]) -> None:
    print(f"\n== {label}")
    print(f"   NEEDED ({len(needed)}): {' '.join(needed)}")
    for problem in problems:
        print(f"   PROBLEM: {problem}")
    print(f"   {'FAIL' if problems else 'PASS'}  ({len(problems)} problem(s))")


# -- self-test ---------------------------------------------------------------


def self_test(work: Path) -> int:
    work = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))

    def cc(*args: str) -> None:
        subprocess.run(["gcc", *args], check=True, cwd=work)

    def source(name: str, text: str) -> str:
        (work / name).write_text(text)
        return name

    main_c = source("main.c", "int main(void) { return 0; }\n")

    def stub(soname: str | None, filename: str) -> str:
        """A shared library the binary under test then NEEDs."""
        code = source("stub.c", "int qr_stub(void) { return 0; }\n")
        extra = [f"-Wl,-soname,{soname}"] if soname else []
        cc("-shared", "-fPIC", code, "-o", filename, *extra)
        return filename

    def needing(label: str, soname: str | None, filename: str) -> Path:
        library = stub(soname, filename)
        # With no soname the linker records the name it was given.
        link = [library] if soname else ["-L.", f"-l:{library}"]
        cc(main_c, "-o", label, "-Wl,--no-as-needed", *link)
        return work / label

    def exporting(label: str, symbol: str) -> Path:
        code = source(f"{label}.c", f"int {symbol}(void) {{ return 0; }}\n")
        cc(main_c, code, "-o", label, "-rdynamic")
        return work / label

    # Names from a static archive, in an executable told to export everything:
    # exported without --exclude-libs,ALL, hidden with it. In the app it is a
    # shared library on the link line (WebKitGTK) that makes rustc's linker,
    # lld, export them; GNU ld refuses that link outright, so it is not used
    # here to force the export.
    source("archived.c", "int sqlite3_open(void) { return 0; }\nint SSL_new(void) { return 0; }\n")
    cc("-c", "-fPIC", "archived.c", "-o", "archived.o")
    subprocess.run(["ar", "rcs", "libarchived.a", "archived.o"], check=True, cwd=work)
    uses = source(
        "uses.c",
        "int sqlite3_open(void);\nint SSL_new(void);\n"
        "int main(void) { return sqlite3_open() + SSL_new(); }\n",
    )
    link = [uses, "-L.", "-larchived", "-rdynamic"]
    cc("-o", "shown", *link)
    cc("-o", "hidden", *link, "-Wl,--exclude-libs,ALL")

    cc(main_c, "-o", "plain", "-rdynamic")
    cc("-c", main_c, "-o", "object.o")
    (work / "text").write_text("not an ELF file\n")
    # A version suffix must not hide a name.
    (work / "versions.map").write_text("QR_1 { global: *; };\n")
    code = source("versioned.c", "int EVP_sha256(void) { return 0; }\n")
    cc(main_c, code, "-o", "versioned", "-rdynamic", "-Wl,--version-script=versions.map")
    # A name that only resembles a forbidden one.
    near = source(
        "near.c", "int mysqlite3_open(void) { return 0; }\nint SSLeay(void) { return 0; }\n"
    )
    cc(main_c, near, "-o", "near", "-rdynamic")

    def importing(label: str, names: list[str], weak: bool = False, versioned: bool = False) -> Path:
        """A binary that takes `names` from a library whose own name is
        allowed, as it would from one that another library pulls in."""
        library = f"libqrprovider_{label}.so"
        code = source(f"{label}_p.c", "".join(f"int {n}(void) {{ return 0; }}\n" for n in names))
        script = ["-Wl,--version-script=versions.map"] if versioned else []
        cc("-shared", "-fPIC", code, "-o", library, f"-Wl,-soname,{library}", *script)
        attribute = " __attribute__((weak))" if weak else ""
        declared = "".join(f"int {n}(void){attribute};\n" for n in names)
        called = " + ".join(f"{n}()" for n in names)
        user = source(f"{label}.c", f"{declared}int main(void) {{ return {called}; }}\n")
        cc(user, "-o", label, "-L.", "-Wl,--no-as-needed", f"-l:{library}")
        return work / label

    def only_imports(*names: str) -> str:
        wanted = ", ".join(sorted(names))
        return f"imports {len(names)} symbol(s) that must come from inside the binary: {wanted}"

    # label, file, text wanted in the problems ("" for a pass)
    cases: list[tuple[str, Path, str]] = [
        ("an ordinary binary passes", work / "plain", ""),
        ("an archive hidden with --exclude-libs passes", work / "hidden", ""),
        ("the same without the flag fails", work / "shown", "SSL_new, sqlite3_open"),
        ("look-alike names pass", work / "near", ""),
        (
            "NEEDED libsqlite3",
            needing("n_sqlite", "libsqlite3.so.0", "q1.so"),
            "NEEDED libsqlite3.so.0",
        ),
        (
            "NEEDED libsqlite3 with no soname",
            needing("n_nosoname", None, "libsqlite3.so"),
            "NEEDED libsqlite3.so",
        ),
        (
            "NEEDED libsqlcipher",
            needing("n_cipher", "libsqlcipher.so.1", "q2.so"),
            "NEEDED libsqlcipher.so.1",
        ),
        ("NEEDED libssl", needing("n_ssl", "libssl.so.3", "q3.so"), "NEEDED libssl.so.3"),
        (
            "NEEDED libcrypto",
            needing("n_crypto", "libcrypto.so.3", "q4.so"),
            "NEEDED libcrypto.so.3",
        ),
        ("a defined sqlite3_ symbol", exporting("e_sqlite", "sqlite3_libversion"), "hidden: sqlite3_"),
        ("a defined sqlcipher_ symbol", exporting("e_cipher", "sqlcipher_extra_init"), "sqlcipher_"),
        ("a defined SSL_ symbol", exporting("e_ssl", "SSL_connect"), "hidden: SSL_connect"),
        ("a defined EVP_ symbol", exporting("e_evp", "EVP_sha1"), "hidden: EVP_sha1"),
        ("a defined OPENSSL_ symbol", exporting("e_openssl", "OPENSSL_init_ssl"), "OPENSSL_init_ssl"),
        ("a versioned defined symbol", work / "versioned", "hidden: EVP_sha256"),
        (
            "importing look-alike names passes",
            importing("i_near", ["mysqlite3_open", "SSLeay"]),
            "",
        ),
        (
            "an imported sqlite3_ symbol",
            importing("i_sqlite", ["sqlite3_open"]),
            only_imports("sqlite3_open"),
        ),
        (
            "an imported name of each other family",
            importing("i_others", ["sqlcipher_version", "SSL_new", "EVP_sha1", "OPENSSL_init"]),
            only_imports("OPENSSL_init", "EVP_sha1", "SSL_new", "sqlcipher_version"),
        ),
        (
            "a weak import",
            importing("i_weak", ["sqlite3_close"], weak=True),
            only_imports("sqlite3_close"),
        ),
        (
            "a versioned import",
            importing("i_versioned", ["EVP_sha256"], versioned=True),
            only_imports("EVP_sha256"),
        ),
        ("a file that is not ELF", work / "text", "failed"),
        ("a file that is not there", work / "absent", "failed"),
        ("a file with no dynamic section", work / "object.o", "no dynamic section"),
    ]
    failures = 0
    for label, path, wanted in cases:
        _, problems = check_binary(path)
        said = " | ".join(problems)
        # A pass says nothing; a failing file has exactly the one problem the
        # case is about, so that a check reporting more than that fails here.
        if wanted == "":
            passed = not problems
        else:
            passed = len(problems) == 1 and wanted in said
        failures += not passed
        print(f"{'ok  ' if passed else 'FAIL'} {label}" + ("" if passed else f": {said!r}"))

    # Failures of readelf itself, and output that cannot be read in full.
    dynamic = "Dynamic section at offset 0x1 contains 1 entry:\n"
    table = "Symbol table '.dynsym' contains 2 entries:\n   0: 0000 0 NOTYPE LOCAL DEFAULT UND\n"
    extra = [
        ("a readelf that cannot be run", lambda: readelf(["-d"], work / "plain", "qr-no-readelf")),
        ("a readelf that fails", lambda: readelf(["-d"], work / "plain", "false")),
        ("a NEEDED line it cannot read", lambda: parse_needed(dynamic + " 0x1 (NEEDED) ??\n")),
        ("a symbol table read only in part", lambda: parse_symbols(table)),
        ("output with no symbol table", lambda: parse_symbols(dynamic)),
    ]
    for label, call in extra:
        try:
            call()
            failures += 1
            print(f"FAIL {label}: accepted")
        except Unreadable:
            print(f"ok   {label}")

    print(f"self-test: {len(cases) + len(extra)} cases, {failures} failure(s)")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("packages", nargs="*", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path, help="where packages are unpacked")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    if not args.packages:
        parser.error("no packages given")

    failed = False
    for package in args.packages:
        package = package.resolve()
        into = Path(tempfile.mkdtemp(prefix=f"{cef.kind_of(package)}-", dir=work))
        cef.unpack(package, into)
        binary = into / "tree" / cef.BINARY
        if binary.is_file() and not binary.is_symlink():
            needed, problems = check_binary(binary)
        else:
            needed, problems = [], [f"no {cef.BINARY} file"]
        report(f"{package.name}  ({cef.BINARY})", needed, problems)
        failed = failed or bool(problems)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
