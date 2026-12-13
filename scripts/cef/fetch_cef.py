#!/usr/bin/env python3
"""Fetch the pinned CEF archive, check its SHA-256, and lay it out for cef-dll-sys.

items.id=1037 (Duet audit M-11). cef-dll-sys's build script downloads CEF from
the CDN and checks it only against the SHA-1 in the CDN's own index, so a
changed CDN index and archive would be accepted. This script checks the
archive against the SHA-256 pinned in the repository instead
(scripts/cef/cef-archive-pin.txt) and unpacks it where cef-dll-sys looks when
CEF_PATH is set:

    $CEF_PATH/<CEF version>/cef_linux_x86_64/   (with archive.json)

so the build finds CEF and never downloads it. It also writes qr-cef-pin.txt
into that folder; build.rs refuses a CEF folder without a matching one when
QR_REQUIRE_PINNED_CEF=1 (set in CI and in release builds).

The pin must name the cef-dll-sys version in src-tauri/Cargo.lock; a bump of
the crate without a new pin fails here.

An archive already unpacked with a matching qr-cef-pin.txt is reused. In
GitHub Actions the CEF_PATH line is also written to $GITHUB_ENV.

Run:
    python3 scripts/cef/fetch_cef.py --dest <dir>            (downloads)
    python3 scripts/cef/fetch_cef.py --dest <dir> --archive-cache <dir>
    python3 scripts/cef/fetch_cef.py --dest <dir> --archive <file>
    python3 scripts/cef/fetch_cef.py --self-test --work-dir <new or empty dir>
"""

from __future__ import annotations

import argparse
import hashlib
import io
import json
import os
import re
import shutil
import sys
import tarfile
import tempfile
import urllib.request
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
PIN_FILE = REPO / "scripts" / "cef" / "cef-archive-pin.txt"
CARGO_LOCK = REPO / "src-tauri" / "Cargo.lock"
DEFAULT_CDN = "https://cef-builds.spotifycdn.com"
MARKER = "qr-cef-pin.txt"
PIN_KEYS = ("cef_dll_sys", "target", "cef_dir", "file", "sha1", "sha256", "chromium")


class Problem(Exception):
    pass


def parse_pin(text: str) -> dict[str, str]:
    """`key = value` lines; `#` starts a comment. Every key in PIN_KEYS is required."""
    pin: dict[str, str] = {}
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        key, sep, value = line.partition("=")
        if not sep:
            raise Problem(f"pin line {number} is not `key = value`: {raw!r}")
        key, value = key.strip(), value.strip()
        if key in pin:
            raise Problem(f"pin key {key} appears twice")
        pin[key] = value
    missing = [k for k in PIN_KEYS if not pin.get(k)]
    if missing:
        raise Problem(f"pin is missing {', '.join(missing)}")
    if not re.fullmatch(r"[0-9a-f]{64}", pin["sha256"]):
        raise Problem("pin sha256 is not 64 lower-case hex digits")
    if not re.fullmatch(r"[0-9a-f]{40}", pin["sha1"]):
        raise Problem("pin sha1 is not 40 lower-case hex digits")
    if "/" in pin["file"] or pin["file"].startswith(".") or not pin["file"].endswith(".tar.bz2"):
        raise Problem("pin file must be a bare .tar.bz2 file name")
    if not re.fullmatch(r"[A-Za-z0-9_]+", pin["cef_dir"]):
        raise Problem("pin cef_dir must be a plain folder name")
    return pin


def cef_version(cef_dll_sys: str) -> str:
    """The folder cef-dll-sys uses under CEF_PATH: the semver build metadata
    (156.3.1+156.0.15 -> 156.0.15), or the whole version without one."""
    return cef_dll_sys.split("+", 1)[1] if "+" in cef_dll_sys else cef_dll_sys


def locked_version(lock_text: str, name: str) -> str | None:
    match = re.search(
        r'^\[\[package\]\]\nname = "' + re.escape(name) + r'"\nversion = "([^"]+)"',
        lock_text,
        re.MULTILINE,
    )
    return match.group(1) if match else None


def digests(path: Path) -> tuple[str, str]:
    sha256, sha1 = hashlib.sha256(), hashlib.sha1()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            sha256.update(block)
            sha1.update(block)
    return sha256.hexdigest(), sha1.hexdigest()


def marker_text(pin: dict[str, str]) -> str:
    return f"file = {pin['file']}\nsha256 = {pin['sha256']}\n"


def safe_extract(archive: Path, into: Path) -> None:
    """Unpack, refusing absolute paths, `..`, links that leave the tree and
    device files."""
    root = into.resolve()
    with tarfile.open(archive, "r:bz2") as tar:
        for member in tar.getmembers():
            target = (root / member.name).resolve()
            if root not in target.parents and target != root:
                raise Problem(f"archive entry leaves the folder: {member.name}")
            if member.issym() or member.islnk():
                link = (target.parent / member.linkname).resolve()
                if root not in link.parents:
                    raise Problem(f"archive link leaves the folder: {member.name}")
            elif not (member.isfile() or member.isdir()):
                raise Problem(f"archive entry is not a file, folder or link: {member.name}")
        if sys.version_info >= (3, 12):
            tar.extractall(root, filter="data")
        else:
            tar.extractall(root)


# The layout download-cef 3.0.0 (cef-dll-sys's own downloader) gives the folder
# on Linux: Release/ becomes the folder, Resources/ is merged into it, and these
# five entries move into it. cef-dll-sys builds its wrapper and copies the
# runtime files from that layout.
MOVED_ENTRIES = ("CMakeLists.txt", "cmake", "include", "libcef_dll", "CREDITS.html")


def arrange(top: Path, into: Path) -> None:
    """Move an unpacked archive's files from `top` into the folder `into` (not
    yet existing) the way download-cef does."""
    for needed in ("Release", "Resources", *MOVED_ENTRIES):
        if not (top / needed).exists():
            raise Problem(f"the archive has no {needed} in {top.name}/")
    (top / "Release").rename(into)
    for entry in sorted((top / "Resources").iterdir()):
        target = into / entry.name
        if target.exists():
            raise Problem(f"Resources/{entry.name} would replace Release/{entry.name}")
        entry.rename(target)
    for name in MOVED_ENTRIES:
        if (into / name).exists():
            raise Problem(f"{name} would replace Release/{name}")
        (top / name).rename(into / name)


def install(pin: dict[str, str], archive: Path, dest: Path) -> Path:
    """Check `archive` against the pin and unpack it under `dest`. Returns the
    CEF folder."""
    sha256, sha1 = digests(archive)
    if sha256 != pin["sha256"]:
        raise Problem(
            f"{archive.name}: SHA-256 is {sha256}, the pin says {pin['sha256']}. "
            "The archive is not the one the repository pins; nothing was unpacked."
        )
    if sha1 != pin["sha1"]:
        raise Problem(f"{archive.name}: SHA-1 is {sha1}, the pin says {pin['sha1']}")

    versioned = dest / cef_version(pin["cef_dll_sys"])
    cef_dir = versioned / pin["cef_dir"]
    versioned.mkdir(parents=True, exist_ok=True)
    staging = Path(tempfile.mkdtemp(prefix=".unpack-", dir=versioned))
    try:
        safe_extract(archive, staging)
        top = staging / pin["file"][: -len(".tar.bz2")]
        if not top.is_dir():
            raise Problem(f"{archive.name} does not unpack to {top.name}/")
        arranged = staging / "arranged"
        arrange(top, arranged)
        (arranged / "archive.json").write_text(
            json.dumps({"type": "minimal", "name": pin["file"], "sha1": pin["sha1"]}, indent=2)
        )
        (arranged / MARKER).write_text(marker_text(pin))
        if cef_dir.exists():
            shutil.rmtree(cef_dir)
        arranged.rename(cef_dir)
    finally:
        shutil.rmtree(staging, ignore_errors=True)
    return cef_dir


def already_installed(pin: dict[str, str], dest: Path) -> bool:
    marker = dest / cef_version(pin["cef_dll_sys"]) / pin["cef_dir"] / MARKER
    try:
        return marker.read_text() == marker_text(pin)
    except OSError:
        return False


def download(url: str, to: Path) -> None:
    request = urllib.request.Request(url, headers={"User-Agent": "quietrabbit-fetch-cef"})
    with urllib.request.urlopen(request, timeout=120) as response, to.open("wb") as out:
        shutil.copyfileobj(response, out, 1 << 20)


def check_lock(pin: dict[str, str], lock: Path) -> None:
    locked = locked_version(lock.read_text(), "cef-dll-sys")
    if locked != pin["cef_dll_sys"]:
        raise Problem(
            f"{lock} has cef-dll-sys {locked}, the CEF pin is for {pin['cef_dll_sys']}. "
            "Bump scripts/cef/cef-archive-pin.txt together with the crate (items.id=1037)."
        )


def run(args: argparse.Namespace) -> int:
    pin = parse_pin(Path(args.pin).read_text())
    check_lock(pin, Path(args.lock))
    dest = Path(args.dest).resolve()
    if already_installed(pin, dest):
        print(f"CEF {pin['file']} is already unpacked and checked under {dest}")
    else:
        cache = Path(args.archive_cache).resolve() if args.archive_cache else None
        cached = cache / pin["file"] if cache else None
        if args.archive:
            cef_dir = install(pin, Path(args.archive), dest)
        elif cached and cached.is_file():
            # Checked again on every run, like a fresh download.
            try:
                cef_dir = install(pin, cached, dest)
            except Problem:
                cached.unlink(missing_ok=True)
                raise
        else:
            keep_in = cache or dest
            keep_in.mkdir(parents=True, exist_ok=True)
            partial = keep_in / (pin["file"] + ".part")
            url = f"{args.cdn.rstrip('/')}/{pin['file']}"
            print(f"downloading {url}")
            try:
                download(url, partial)
                cef_dir = install(pin, partial, dest)
                if cached:
                    partial.rename(cached)
            finally:
                partial.unlink(missing_ok=True)
        print(f"CEF checked against the pinned SHA-256 and unpacked to {cef_dir}")
    print(f"CEF_PATH={dest}")
    env_file = os.environ.get("GITHUB_ENV")
    if env_file:
        with open(env_file, "a") as handle:
            handle.write(f"CEF_PATH={dest}\n")
    return 0


# -- self-test ---------------------------------------------------------------


def make_archive(work: Path, top: str) -> Path:
    archive = work / f"{top}.tar.bz2"
    with tarfile.open(archive, "w:bz2") as tar:
        for name, data in (
            ("include/cef_version.h", b"// fake\n"),
            ("Release/libcef.so", b"x"),
            ("Resources/icudtl.dat", b"x"),
            ("CMakeLists.txt", b"# fake\n"),
            ("cmake/cef_variables.cmake", b"# fake\n"),
            ("libcef_dll/wrapper.cc", b"// fake\n"),
            ("CREDITS.html", b"fake"),
        ):
            info = tarfile.TarInfo(f"{top}/{name}")
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return archive


def self_test(work: Path) -> int:
    work.mkdir(parents=True, exist_ok=True)
    if any(work.iterdir()):
        print(f"self-test: {work} must be new or empty", file=sys.stderr)
        return 2
    failures = 0

    def expect(ok: bool, what: str) -> None:
        nonlocal failures
        print(("ok   " if ok else "FAIL ") + what)
        failures += 0 if ok else 1

    top = "cef_binary_9.9.9+gabc+chromium-99.0.1.2_linux64_minimal"
    archive = make_archive(work, top)
    sha256, sha1 = digests(archive)
    pin_text = (
        "# test pin\n"
        "cef_dll_sys = 99.1.0+9.9.9\n"
        "target = x86_64-unknown-linux-gnu\n"
        "cef_dir = cef_linux_x86_64\n"
        f"file = {archive.name}\n"
        f"sha1 = {sha1}\n"
        f"sha256 = {sha256}\n"
        "chromium = 99.0.1.2\n"
    )
    pin = parse_pin(pin_text)

    dest = work / "cef"
    cef_dir = install(pin, archive, dest)
    expect(cef_dir == dest / "9.9.9" / "cef_linux_x86_64", "unpacks where cef-dll-sys looks")
    expect(
        all((cef_dir / name).is_file() for name in (
            "libcef.so", "icudtl.dat", "CMakeLists.txt", "cmake/cef_variables.cmake",
            "include/cef_version.h", "libcef_dll/wrapper.cc", "CREDITS.html",
        )),
        "the files are where cef-dll-sys's own download puts them",
    )
    archive_json = json.loads((cef_dir / "archive.json").read_text())
    expect(archive_json["name"] == archive.name, "archive.json names the archive")
    expect(already_installed(pin, dest), "a second run reuses the checked folder")

    wrong = dict(pin, sha256="0" * 64)
    try:
        install(wrong, archive, work / "cef-wrong")
        expect(False, "an archive with another SHA-256 is refused")
    except Problem:
        expect(not (work / "cef-wrong" / "9.9.9" / "cef_linux_x86_64").exists(),
               "an archive with another SHA-256 is refused and nothing is unpacked")

    evil = work / "evil.tar.bz2"
    with tarfile.open(evil, "w:bz2") as tar:
        info = tarfile.TarInfo("../outside")
        info.size = 1
        tar.addfile(info, io.BytesIO(b"x"))
    try:
        safe_extract(evil, work / "evil")
        expect(False, "an entry that leaves the folder is refused")
    except Problem:
        expect(not (work / "outside").exists(), "an entry that leaves the folder is refused")

    lock = work / "Cargo.lock"
    lock.write_text('[[package]]\nname = "cef-dll-sys"\nversion = "99.2.0+9.9.10"\n')
    try:
        check_lock(pin, lock)
        expect(False, "a crate bump without a new pin is refused")
    except Problem:
        expect(True, "a crate bump without a new pin is refused")

    for bad, what in (
        (pin_text.replace(f"sha256 = {sha256}", "sha256 = abc"), "a short sha256"),
        (pin_text.replace("cef_dir = cef_linux_x86_64\n", ""), "a missing key"),
        (pin_text.replace(f"file = {archive.name}", "file = ../x.tar.bz2"), "a path as file"),
    ):
        try:
            parse_pin(bad)
            expect(False, f"a pin with {what} is refused")
        except Problem:
            expect(True, f"a pin with {what} is refused")

    real = parse_pin(PIN_FILE.read_text())
    try:
        check_lock(real, CARGO_LOCK)
        expect(True, "the repository's pin names the locked cef-dll-sys")
    except Problem as error:
        expect(False, f"the repository's pin names the locked cef-dll-sys ({error})")

    print(f"self-test: {failures} failure(s); files left in {work}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--pin", default=str(PIN_FILE))
    parser.add_argument("--lock", default=str(CARGO_LOCK))
    parser.add_argument("--dest", help="the CEF_PATH folder")
    parser.add_argument("--archive", help="a local copy of the archive instead of downloading")
    parser.add_argument(
        "--archive-cache",
        help="keep the downloaded archive here and reuse it (checked again each run)",
    )
    parser.add_argument("--cdn", default=DEFAULT_CDN)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--work-dir")
    args = parser.parse_args()
    if args.self_test:
        if not args.work_dir:
            parser.error("--self-test needs --work-dir")
        return self_test(Path(args.work_dir))
    if not args.dest:
        parser.error("--dest is required")
    try:
        return run(args)
    except Problem as error:
        print(f"fetch_cef: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
