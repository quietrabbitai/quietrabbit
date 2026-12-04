#!/usr/bin/env python3
"""Print the RUSTFLAGS that keep this machine's paths out of a release build.

items.id=999. THE ONLY HOME of the mappings. Prints one line,
`RUSTFLAGS=--remap-path-prefix=<from>=<to> ...`: the release job appends it to
$GITHUB_ENV; a local release build takes it with

    export "$(python3 scripts/release/path_remap.py)"

(`unset RUSTFLAGS` afterwards: switching it on or off rebuilds everything).

Stable cargo has no `trim-paths`, and a committed .cargo/config.toml cannot
name paths that differ between machines, hence an environment variable. That
variable REPLACES every other source of rustflags, so the script refuses to run
when RUSTFLAGS or CARGO_ENCODED_RUSTFLAGS is already set.

Rewritten: what rustc itself records, such as the source locations in panic
messages. NOT rewritten: env!() values, included file contents, symlinks, and
anything a C or C++ compiler records. scripts/release/check_build_paths.py is
what reads the result.

Run with --self-test to check the script.
"""

from __future__ import annotations

import os
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
ALREADY = ("RUSTFLAGS", "CARGO_ENCODED_RUSTFLAGS")
# Not "/build/home": check_build_paths.py refuses any "/home/" in what QR builds.
TO_HOME = "/build/user-home"
TO_REPO = "/build/src"
TO_TARGET = "/build/target"
TO_RUSTUP = "/build/rustup"
TO_CARGO = "/build/cargo"


class Refused(Exception):
    pass


def prefixes(environ: dict[str, str], repo: Path = REPO) -> list[tuple[str, str, str]]:
    """(name, folder, replacement) for every build-machine folder, each in the
    form given and, where a link makes it differ, the resolved form."""
    home = environ.get("HOME", "")
    if not home:
        raise Refused("HOME is not set")
    wanted = [
        ("HOME", home, TO_HOME),
        ("repository", str(repo), TO_REPO),
        ("RUSTUP_HOME", environ.get("RUSTUP_HOME") or os.path.join(home, ".rustup"), TO_RUSTUP),
        ("CARGO_HOME", environ.get("CARGO_HOME") or os.path.join(home, ".cargo"), TO_CARGO),
    ]
    target = environ.get("CARGO_TARGET_DIR")
    if target and os.path.isabs(target):
        if not Path(target).resolve().is_relative_to(repo.resolve()):
            wanted.append(("CARGO_TARGET_DIR", target, TO_TARGET))
    elif target:
        raise Refused("CARGO_TARGET_DIR must be an absolute path")

    found: dict[str, tuple[str, str, str]] = {}
    for name, given, to in wanted:
        if not os.path.isabs(given):
            raise Refused(f"{name} must be an absolute path: {given!r}")
        for folder in (os.path.normpath(given), os.path.realpath(given)):
            if folder == os.path.sep:
                raise Refused(f"{name} must not be {folder}")
            # RUSTFLAGS is split on spaces, and a mapping at its "=".
            if "=" in folder or any(c.isspace() for c in folder):
                raise Refused(f"{name} must not hold a space or '=': {folder!r}")
            found.setdefault(folder, (name, folder, to))
    return list(found.values())


def rustflags(environ: dict[str, str], repo: Path = REPO) -> str:
    for name in ALREADY:
        if name in environ:
            raise Refused(f"{name} is already set; this would replace it or be ignored")
    # rustc applies the LAST mapping that matches: shortest first, so that the
    # most specific one wins.
    ordered = sorted(prefixes(environ, repo), key=lambda p: (len(p[1]), p[1]))
    return " ".join(f"--remap-path-prefix={folder}={to}" for _, folder, to in ordered)


def self_test() -> int:
    failures = 0

    def check(label: str, ok: bool) -> None:
        nonlocal failures
        failures += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {label}")

    def refused(environ: dict[str, str], wanted: str, repo: Path = Path("/w/repo")) -> bool:
        try:
            rustflags(environ, repo)
        except Refused as why:
            return wanted in str(why)
        return False

    base = {"HOME": "/h/user"}
    flags = rustflags(base, Path("/h/user/code/repo")).split()
    check(
        "home, rustup, cargo and the repository, shortest first",
        flags
        == [
            f"--remap-path-prefix=/h/user={TO_HOME}",
            f"--remap-path-prefix=/h/user/.cargo={TO_CARGO}",
            f"--remap-path-prefix=/h/user/.rustup={TO_RUSTUP}",
            f"--remap-path-prefix=/h/user/code/repo={TO_REPO}",
        ],
    )
    outside = rustflags({**base, "CARGO_TARGET_DIR": "/d/target"}, Path("/w/repo"))
    check("a target folder outside the repository is mapped", f"/d/target={TO_TARGET}" in outside)
    within = rustflags({**base, "CARGO_TARGET_DIR": "/w/repo/target"}, Path("/w/repo"))
    check("a target folder inside it is not", TO_TARGET not in within)
    moved = rustflags({**base, "CARGO_HOME": "/c", "RUSTUP_HOME": "/r"}, Path("/w/repo"))
    check("CARGO_HOME and RUSTUP_HOME are followed",
          f"=/c={TO_CARGO}" in moved and f"=/r={TO_RUSTUP}" in moved)  # fmt: skip
    check("no replacement holds /home/", all(
        "/home/" not in f"{to}/" for to in (TO_HOME, TO_REPO, TO_TARGET, TO_RUSTUP, TO_CARGO)))  # fmt: skip

    with tempfile.TemporaryDirectory() as made:
        real = Path(made).resolve() / "real"
        real.mkdir()
        link = real.parent / "link"
        link.symlink_to(real)
        both = rustflags({"HOME": str(link)}, Path("/w/repo"))
        check("a linked folder is mapped in both forms",
              f"={link}={TO_HOME}" in both and f"={real}={TO_HOME}" in both)  # fmt: skip

    check("RUSTFLAGS already set is refused", refused({**base, "RUSTFLAGS": ""}, "RUSTFLAGS"))
    check("CARGO_ENCODED_RUSTFLAGS already set is refused",
          refused({**base, "CARGO_ENCODED_RUSTFLAGS": "-g"}, "CARGO_ENCODED"))  # fmt: skip
    check("no HOME is refused", refused({}, "HOME is not set"))
    check("HOME=/ is refused", refused({"HOME": "/"}, "must not be"))
    check("a space is refused", refused({"HOME": "/h/a b"}, "space"))
    check("a relative CARGO_HOME is refused", refused({**base, "CARGO_HOME": "c"}, "absolute"))
    check("a relative CARGO_TARGET_DIR is refused",
          refused({**base, "CARGO_TARGET_DIR": "t"}, "absolute"))  # fmt: skip
    print(f"self-test: {failures} failure(s)")
    return 1 if failures else 0


def main() -> int:
    if sys.argv[1:] == ["--self-test"]:
        return self_test()
    if sys.argv[1:]:
        print("usage: path_remap.py [--self-test]", file=sys.stderr)
        return 2
    try:
        print(f"RUSTFLAGS={rustflags(dict(os.environ))}")
    except Refused as why:
        print(f"error: {why}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
