#!/usr/bin/env python3
"""Fails when the pinned OpenSSL is not the newest 3.5.x release.

items.id=1001, decisions.id=983 point 3: the shipped app links OpenSSL
statically, so a security release reaches users only when QR rebuilds
(decisions.id=980 point 2). This is the trigger, run by the Linux release job.

The pin is read from build_sqlcipher.sh, its only home. The releases are read
from OpenSSL's download page, which lists the newest release of each series.
It FAILS CLOSED: an unreachable page, a page with no 3.5 release on it (a
changed layout, or 3.5 past its end of life on 2030-04-08) and a pin that
differs from the newest in either direction all fail.

Run:
    python3 scripts/release/check_openssl_current.py
    python3 scripts/release/check_openssl_current.py --self-test
"""

from __future__ import annotations

import argparse
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Callable

SERIES = "3.5"
PAGE = "https://openssl-library.org/source/"
PAGE_HOST = "https://openssl-library.org/"
MAX_BYTES = 4 * 1024 * 1024
RECIPE = Path(__file__).resolve().with_name("build_sqlcipher.sh")

# The source tarball's own link: not a checksum or signature beside it, and not
# a pre-release (openssl-3.5.0-beta1.tar.gz).
RELEASE_LINK = re.compile(
    r"https://github\.com/openssl/openssl/releases/download/"
    r"openssl-3\.5\.(\d{1,3})/openssl-3\.5\.\1\.tar\.gz(?![\w.])"
)


class CheckFailed(Exception):
    pass


def pinned_version(recipe: Path = RECIPE) -> str:
    result = subprocess.run(
        ["bash", str(recipe), "--print-openssl-version"], capture_output=True, text=True
    )
    version = result.stdout.strip()
    if result.returncode != 0 or not re.fullmatch(rf"{re.escape(SERIES)}\.\d+", version):
        raise CheckFailed(
            f"{recipe.name} did not give a {SERIES}.x pin: exit {result.returncode}, '{version}'"
        )
    return version


def newest_listed(page: str) -> str:
    patches = [int(patch) for patch in RELEASE_LINK.findall(page)]
    if not patches:
        raise CheckFailed(
            f"no {SERIES}.x release is linked from {PAGE}: the page changed, or {SERIES} "
            "is past its end of life"
        )
    return f"{SERIES}.{max(patches)}"


def fetch_page(attempts: int = 3, pause: float = 15.0) -> str:
    request = urllib.request.Request(PAGE, headers={"User-Agent": "release-version-check"})
    for attempt in range(1, attempts + 1):
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                if not response.geturl().startswith(PAGE_HOST):
                    raise CheckFailed(f"{PAGE} redirected to {response.geturl()}")
                body = response.read(MAX_BYTES + 1)
            if len(body) > MAX_BYTES:
                raise CheckFailed(f"{PAGE} is larger than {MAX_BYTES} bytes")
            return body.decode("utf-8", errors="replace")
        except (urllib.error.URLError, TimeoutError, OSError) as error:
            if attempt == attempts:
                raise CheckFailed(f"could not read {PAGE}: {error}") from error
            time.sleep(pause)
    raise CheckFailed(f"could not read {PAGE}")


def check(pinned: str, fetch: Callable[[], str]) -> str:
    newest = newest_listed(fetch())
    if pinned != newest:
        raise CheckFailed(
            f"the pinned OpenSSL is {pinned} but {PAGE} lists {newest}. Move the pin in "
            f"scripts/release/{RECIPE.name} (version, SHA-256 from the release, and its note)."
        )
    return f"OpenSSL {pinned} is the newest {SERIES}.x listed at {PAGE}"


def self_test() -> int:
    def row(version: str, suffix: str = "") -> str:
        name = f"openssl-{version}.tar.gz{suffix}"
        url = f"https://github.com/openssl/openssl/releases/download/openssl-{version}/{name}"
        return f'<a href="{url}">{name}</a>'

    def page(*versions: str) -> str:
        return "".join(row(v) + row(v, ".sha256") + row(v, ".asc") for v in versions)

    def unreachable() -> str:
        raise CheckFailed("could not read the page: simulated")

    # label, pin, page, text wanted in the failure ("" for a pass)
    cases: list[tuple[str, str, Callable[[], str], str]] = [
        ("the newest pin passes", "3.5.9", lambda: page("4.0.3", "3.5.9", "3.0.23"), ""),
        ("a newer patch fails", "3.5.9", lambda: page("3.5.10"), "lists 3.5.10"),
        ("patches compare as numbers", "3.5.10", lambda: page("3.5.9", "3.5.10"), ""),
        ("a pin ahead of the page fails", "3.5.9", lambda: page("3.5.8"), "lists 3.5.8"),
        ("another series does not count", "3.5.9", lambda: page("3.5.9", "3.6.10", "4.1.0"), ""),
        ("a pre-release does not count", "3.5.9", lambda: page("3.5.9", "3.5.10-beta1"), ""),
        (
            "a checksum link alone does not count",
            "3.5.9",
            lambda: page("3.5.9") + row("3.5.10", ".sha256"),
            "",
        ),
        ("a plain mention does not count", "3.5.9", lambda: "openssl-3.5.9.tar.gz", "no 3.5.x"),
        ("a page with no 3.5 fails", "3.5.9", lambda: page("3.6.5", "4.0.3"), "no 3.5.x"),
        ("an empty page fails", "3.5.9", lambda: "", "no 3.5.x"),
        ("an unreachable page fails", "3.5.9", unreachable, "could not read"),
    ]
    failures = 0
    for label, pin, fetch, wanted in cases:
        try:
            check(pin, fetch)
            said = ""
        except CheckFailed as error:
            said = str(error)
        passed = (said == "") if wanted == "" else wanted in said
        failures += not passed
        print(f"{'ok  ' if passed else 'FAIL'} {label}" + ("" if passed else f": {said!r}"))
    try:
        print(f"ok   the recipe gives its pin: {pinned_version()}")
    except CheckFailed as error:
        failures += 1
        print(f"FAIL the recipe gives its pin: {error}")
    print(f"self-test: {len(cases) + 1} cases, {failures} failure(s)")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    parser.add_argument("--self-test", action="store_true")
    if parser.parse_args().self_test:
        return self_test()
    try:
        print(check(pinned_version(), fetch_page))
    except CheckFailed as error:
        print(f"::error::{error}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
