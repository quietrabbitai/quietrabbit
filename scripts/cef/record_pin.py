#!/usr/bin/env python3
"""Record the CEF archive pin after a bump of `cef` and `cef-dll-sys`.

items.id=1037. For the cef-dll-sys version in src-tauri/Cargo.lock it takes the
platform's "minimal" archive from the CEF builds index, downloads it twice,
checks both downloads against the index's SHA-1 and each other's SHA-256, and
rewrites the value lines of a pin file, keeping its comments.

Two equal downloads show the CDN serves one file steadily, not that the file is
authentic: CEF publishes no signature.

The platform is the one the pin file's `target` line names; --pin picks the file
(cef-archive-pin*.txt, one per platform; the default is Linux). After a bump, run
it once for each.

Run:
    python3 scripts/cef/record_pin.py --work-dir <dir>            (prints)
    python3 scripts/cef/record_pin.py --work-dir <dir> --write    (rewrites)
    python3 scripts/cef/record_pin.py --self-test --work-dir <new or empty dir>
"""

from __future__ import annotations

import argparse
import hashlib
import io
import re
import sys
import tempfile
from pathlib import Path

from check_chromium_currency import PLATFORMS, CannotCheck, Web
from fetch_cef import (
    CARGO_LOCK,
    DEFAULT_CDN,
    PIN_FILE,
    Problem,
    cef_version,
    digests,
    download,
    locked_version,
    parse_pin,
)

FILE_NAME = re.compile(
    r"cef_binary_[\w.+-]*\+chromium-(\d+\.\d+\.\d+\.\d+)_[a-z0-9]+_minimal\.tar\.bz2"
)


def find_archive(index, platform: str, version: str) -> dict:
    """The "minimal" file of the stable build `version` in the CEF index."""
    try:
        files = [
            f
            for v in index[platform]["versions"]
            if v["channel"] == "stable" and v["cef_version"].split("+")[0] == version
            for f in v["files"]
            if f["type"] == "minimal"
        ]
        if len(files) != 1:
            raise Problem(f"the CEF index has {len(files)} stable {platform} archives of {version}")
        found = {key: str(files[0][key]) for key in ("name", "sha1", "last_modified")}
    except (KeyError, TypeError, AttributeError) as error:
        raise Problem(f"the CEF index changed shape ({error!r})") from error
    if not FILE_NAME.fullmatch(found["name"]) or not re.fullmatch(r"[0-9a-f]{40}", found["sha1"]):
        raise Problem(f"the CEF index entry is not a minimal archive with a SHA-1: {found}")
    return found


def record(pin_text: str, locked: str, index, work: Path, fetch, cdn: str) -> str:
    """`pin_text` with the values of the archive cef-dll-sys `locked` uses."""
    pin = parse_pin(pin_text)
    platform = PLATFORMS.get(pin["target"])
    if platform is None:
        raise Problem(f"no CEF platform is known for target {pin['target']}")
    archive = find_archive(index, platform.name, cef_version(locked))
    sums = []
    for attempt in (1, 2):
        with tempfile.TemporaryDirectory(dir=work) as folder:
            path = Path(folder) / archive["name"]
            print(f"download {attempt} of 2: {archive['name']}", file=sys.stderr)
            fetch(f"{cdn.rstrip('/')}/{archive['name']}", path)
            sha256, sha1 = digests(path)
            if sha1 != archive["sha1"]:
                raise Problem(f"download {attempt}: SHA-1 is {sha1}, the index says {archive['sha1']}")
            sums.append(sha256)
    if sums[0] != sums[1]:
        raise Problem(f"the two downloads differ: {sums[0]} and {sums[1]}")
    values = {
        "cef_dll_sys": locked,
        "file": archive["name"],
        "sha1": archive["sha1"],
        "sha256": sums[0],
        "chromium": FILE_NAME.fullmatch(archive["name"]).group(1),
        "built": archive["last_modified"][:10],
    }
    for key, value in values.items():
        pin_text, count = re.subn(
            rf"^{key}[ \t]*=.*$", lambda _: f"{key} = {value}", pin_text, flags=re.MULTILINE
        )
        if count != 1:
            raise Problem(f"the pin file has {count} `{key} =` lines; one is needed")
    return pin_text


def self_test(work: Path) -> int:
    failures = 0

    def expect(ok: bool, what: str) -> None:
        nonlocal failures
        print(("ok   " if ok else "FAIL ") + what)
        failures += 0 if ok else 1

    name = "cef_binary_9.9.9+gabc+chromium-99.0.1.2_linux64_minimal.tar.bz2"
    body = b"archive"
    sha1 = hashlib.sha1(body).hexdigest()
    pin_text = (
        "# a comment that stays: sha256 = not a value\n"
        "cef_dll_sys = 1.0.0+1.0.0\ntarget = x86_64-unknown-linux-gnu\n"
        "cef_dir = cef_linux_x86_64\nfile = old.tar.bz2\n"
        f"sha1 = {'a' * 40}\nsha256 = {'b' * 64}\nchromium = 1.0.0.0\nbuilt = 2000-01-01\n"
    )

    def index(**change):
        entry = dict(type="minimal", name=name, sha1=sha1, last_modified="2026-12-03T01:00:00Z")
        entry.update(change)
        other = dict(entry, type="standard", name="other.tar.bz2")
        return {"linux64": {"versions": [
            {"channel": "stable", "cef_version": "9.9.9+gabc+chromium-99.0.1.2",
             "files": [other, entry]}]}}

    def serving(*bodies):
        answers = iter(bodies)
        return lambda url, to: to.write_bytes(next(answers))

    real = sys.stderr

    def attempt(idx, fetch, text=pin_text, locked="99.1.0+9.9.9"):
        sys.stderr = io.StringIO()
        try:
            return record(text, locked, idx, work, fetch, "https://cdn.invalid"), None
        except Problem as error:
            return None, str(error)
        finally:
            sys.stderr = real

    written, problem = attempt(index(), serving(body, body))
    expect(problem is None, f"a matching archive is recorded ({problem})")
    if written:
        pin = parse_pin(written)
        expect(
            (pin["cef_dll_sys"], pin["file"], pin["sha1"], pin["sha256"], pin["chromium"])
            == ("99.1.0+9.9.9", name, sha1, hashlib.sha256(body).hexdigest(), "99.0.1.2")
            and "built = 2026-12-03" in written,
            "every value line is rewritten",
        )
        expect("# a comment that stays: sha256 = not a value\n" in written, "comments stay")
    for what, result in (
        ("two equal downloads with another SHA-1", attempt(index(), serving(b"other", b"other"))),
        ("a second download that differs", attempt(index(), serving(body, b"other"))),
        ("a version the index lacks", attempt(index(), serving(body, body), locked="1.0.0+8.8.8")),
        ("a beta archive name", attempt(index(name=name.replace("minimal", "beta")), serving(body, body))),
        ("an index of another shape", attempt({"linux64": {}}, serving(body, body))),
        ("a pin without a built line",
         attempt(index(), serving(body, body), text=pin_text.replace("built = 2000-01-01\n", ""))),
    ):
        expect(result[1] is not None, f"{what} is refused")
    # Two files with one SHA-1 and two SHA-256s cannot be made on demand, so the
    # digests are replaced for the comparison of the downloads themselves.
    global digests
    real_digests, sha256s = digests, iter(("c" * 64, "d" * 64))
    digests = lambda path: (next(sha256s), sha1)
    try:
        differing = attempt(index(), serving(body, body))[1]
    finally:
        digests = real_digests
    expect(differing is not None and "differ" in differing, "two downloads with two SHA-256s are refused")
    for path in sorted(PIN_FILE.parent.glob("cef-archive-pin*.txt")):
        repo = path.read_text()
        expect(all(len(re.findall(rf"^{k}[ \t]*=", repo, re.MULTILINE)) == 1
                   for k in ("cef_dll_sys", "file", "sha1", "sha256", "chromium", "built")),
               f"{path.name} has one line for each value")
    print(f"self-test: {failures} failure(s)")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--pin", default=str(PIN_FILE))
    parser.add_argument("--lock", default=str(CARGO_LOCK))
    parser.add_argument("--cdn", default=DEFAULT_CDN)
    parser.add_argument("--work-dir", required=True, help="where the archives are downloaded")
    parser.add_argument("--write", action="store_true", help="rewrite the pin file")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    work = Path(args.work_dir)
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    try:
        locked = locked_version(Path(args.lock).read_text(), "cef-dll-sys")
        if locked is None:
            raise Problem(f"{args.lock} has no cef-dll-sys")
        text = record(Path(args.pin).read_text(), locked, Web().cef_index(), work, download, args.cdn)
    except (Problem, CannotCheck, OSError) as error:
        print(f"record_pin: {error}", file=sys.stderr)
        return 1
    if args.write:
        Path(args.pin).write_text(text)
        print(f"wrote {args.pin}")
    else:
        print(text, end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
