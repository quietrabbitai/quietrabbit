#!/usr/bin/env python3
"""Fail when the pinned CEF's Chromium lags a Chrome stable security release.

items.id=1037 (Duet audit M-12), enforcing decisions.id=935: with component
updates off, bumping the CEF pin is Quiet Rabbit's only route to Chromium
fixes, so it must happen within 7 days of a Chrome fix marked exploited in the
wild, and the pin must not trail a security release for long.

The pinned Chromium version is the `chromium` line of
scripts/cef/cef-archive-pin.txt. Chrome's releases come from the Chrome
Releases blog's Desktop Update feed: each "Stable Channel Update for Desktop"
post names the Linux version ("... for Linux" or "... to Linux"), and each
"Extended Stable Updates for Desktop" post names the version of an older
milestone that Google still patches (Windows and Mac only, but the same
Chromium branch the Linux CEF build is cut from). Both list their security
fixes and say when an exploit "exists in the wild".

A release counts against the pin when it has security fixes and either:
  * it is on the pin's own milestone (major version) and newer than the pin; or
  * it is on a later milestone and Google no longer patches the pin's
    milestone, that is, no Stable or Extended Stable post for the pin's
    milestone was published from 2 days before that release onwards. A
    patched Extended Stable pin is not behind only because later milestones
    exist (items.id=1037 rider).

For every release that counts:
  * exploited in the wild and published more than 7 days ago: FAIL;
  * published more than 56 days ago: FAIL;
  * otherwise: a warning naming the release and the days left.

Exit status: 0 ok or warnings only, 1 a limit is passed, 2 the check could not
run (feed unreachable, unreadable, or no stable post found).

It also cannot run, and says so with status 2, when the feed it was given cannot
show a lag it must fail on (items.id=1037 follow-up, task120 P7-1 and P7-2):
  * the feed's oldest post is not older than MIN_WINDOW_DAYS: a release that is
    just past MAX_LAG_DAYS must still be in the window on the next weekly run;
  * the newest stable post has no Linux version this check can read: Google's
    wording changed and newer releases would be skipped without a word;
  * no stable or extended post in the feed says anything about security fixes:
    the same, for the security wording. A check that
cannot run fails too: a passing check that saw nothing would be the old
problem again (the crate-age check always exited 0).

Run:
    python3 scripts/cef/check_chromium_currency.py
    python3 scripts/cef/check_chromium_currency.py --feed-file <atom.xml> --now 2026-12-13
    python3 scripts/cef/check_chromium_currency.py --self-test
"""

from __future__ import annotations

import argparse
import datetime as dt
import html
import io
import os
import re
import sys
import urllib.request
from urllib.parse import parse_qs, urlparse
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
PIN_FILE = REPO / "scripts" / "cef" / "cef-archive-pin.txt"
# How many posts one read of the feed asks for (items.id=1037 J1, task149 M1). The
# Desktop Update label also carries Beta, Dev and Early Stable posts, so in a busy
# stretch 50 posts can cover less than MIN_WINDOW_DAYS, and the check then cannot
# run and blocks every release with nothing out of date. 150 covers about three
# times the window at five posts a week (Blogger's own cap per read is not checked
# here). Every run prints how far back the feed reached, and warns before a
# shrinking reach blocks a release (REACH_WARN_DAYS).
FEED_MAX_RESULTS = 150
FEED_URL = (
    "https://chromereleases.googleblog.com/feeds/posts/default/-/Desktop%20Update"
    f"?max-results={FEED_MAX_RESULTS}"
)
ITW_DAYS = 7
MAX_LAG_DAYS = 56
# The feed must reach further back than MAX_LAG_DAYS by one run of the weekly
# schedule (.github/workflows/cef-currency.yml), or a release that passes the
# limit between two runs can drop out of the feed's posts before a run sees it.
SCHEDULE_DAYS = 7
MIN_WINDOW_DAYS = MAX_LAG_DAYS + SCHEDULE_DAYS
# items.id=1037 L5 (task149): a run that can check still warns when the feed reaches
# back less than one more weekly run than it needs, so the reach shrinking towards
# MIN_WINDOW_DAYS shows in a green run before it blocks a release.
REACH_WARN_DAYS = MIN_WINDOW_DAYS + SCHEDULE_DAYS
ATOM = "{http://www.w3.org/2005/Atom}"
VERSION = r"(\d+\.\d+\.\d+\.\d+)"
# "143.0.7499.40 for Linux", "143.0.7499.40 to Linux", "... for Windows, Mac and
# Linux", "... for Windows/Mac and Linux", "... for Mac and Linux".
LINUX_VERSION = re.compile(
    VERSION
    + r"(?:/\.?\d+(?:\.\d+)*)?\s+(?:for|to)\s+"
    + r"(?:Linux|Windows(?:,|/)?\s*(?:Mac\s+)?and\s+Linux|Mac\s+and\s+Linux)\b",
    re.IGNORECASE,
)
# "The Extended Stable channel has been updated to 142.0.7444.229/.230 for Windows
# and Mac": the first version named after "updated to".
EXTENDED_VERSION = re.compile(r"updated\s+to\s+" + VERSION, re.IGNORECASE)
STABLE_TITLE = re.compile(r"Stable Channel Update for Desktop", re.IGNORECASE)
EXTENDED_TITLE = re.compile(
    r"Extended Stable (?:Channel )?Updates? for Desktop", re.IGNORECASE
)
STILL_PATCHED_GRACE = dt.timedelta(days=2)
SECURITY = re.compile(r"security fix|CVE-\d{4}-\d+", re.IGNORECASE)
IN_THE_WILD = re.compile(r"exploit[^.]{0,200}?\bin the wild", re.IGNORECASE)


class CannotCheck(Exception):
    pass


@dataclass
class Release:
    title: str
    published: dt.datetime
    linux_version: tuple[int, ...]
    security: bool
    in_the_wild: bool
    channel: str = "stable"

    @property
    def milestone(self) -> int:
        return self.linux_version[0]

    @property
    def version_text(self) -> str:
        return ".".join(map(str, self.linux_version))


def version_tuple(text: str) -> tuple[int, ...]:
    return tuple(int(part) for part in text.split("."))


def pinned_chromium(pin_text: str) -> tuple[int, ...]:
    for raw in pin_text.splitlines():
        key, _, value = raw.split("#", 1)[0].partition("=")
        if key.strip() == "chromium" and re.fullmatch(r"\d+\.\d+\.\d+\.\d+", value.strip()):
            return version_tuple(value.strip())
    raise CannotCheck("no `chromium = a.b.c.d` line in the CEF pin")


def to_text(fragment: str) -> str:
    """Blog post HTML as plain text."""
    return re.sub(r"\s+", " ", html.unescape(re.sub(r"<[^>]+>", " ", fragment)))


@dataclass
class FeedWindow:
    """What one read of the feed holds, and what it can show."""

    releases: list[Release]
    # The oldest post of any kind in the feed, or None when no post has a date.
    oldest: dt.datetime | None
    # How many posts of any kind the feed holds.
    posts: int
    # The newest post titled as a stable desktop update, and whether its Linux
    # version could be read.
    newest_stable: dt.datetime | None
    newest_stable_readable: bool
    # True when any stable or extended post says anything about security fixes.
    any_security_wording: bool


def parse_published(entry: ET.Element) -> dt.datetime | None:
    text = (entry.findtext(f"{ATOM}published") or "").strip()
    try:
        return dt.datetime.fromisoformat(text.replace("Z", "+00:00")).astimezone(dt.timezone.utc)
    except ValueError:
        return None


def parse_feed(xml_text: str) -> list[Release]:
    return parse_feed_window(xml_text).releases


def parse_feed_window(xml_text: str) -> FeedWindow:
    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError as error:
        raise CannotCheck(f"the feed is not readable XML: {error}") from error
    releases = []
    oldest = newest_stable = None
    newest_stable_readable = False
    any_security_wording = False
    posts = 0
    for entry in root.iter(f"{ATOM}entry"):
        posts += 1
        title = (entry.findtext(f"{ATOM}title") or "").strip()
        published = parse_published(entry)
        if published is not None and (oldest is None or published < oldest):
            oldest = published
        if STABLE_TITLE.fullmatch(title):
            channel, pattern = "stable", LINUX_VERSION
        elif EXTENDED_TITLE.fullmatch(title):
            channel, pattern = "extended", EXTENDED_VERSION
        else:
            continue
        if published is None:
            continue
        body = to_text(entry.findtext(f"{ATOM}content") or "")
        any_security_wording |= bool(SECURITY.search(body))
        match = pattern.search(body)
        if channel == "stable" and (newest_stable is None or published > newest_stable):
            newest_stable, newest_stable_readable = published, bool(match)
        if not match:
            continue
        releases.append(
            Release(
                title=title,
                published=published,
                linux_version=version_tuple(match.group(1)),
                security=bool(SECURITY.search(body)),
                in_the_wild=bool(IN_THE_WILD.search(body)),
                channel=channel,
            )
        )
    if not any(r.channel == "stable" for r in releases):
        raise CannotCheck("the feed has no stable desktop release this check can read")
    return FeedWindow(
        releases=releases,
        oldest=oldest,
        posts=posts,
        newest_stable=newest_stable,
        newest_stable_readable=newest_stable_readable,
        any_security_wording=any_security_wording,
    )


def check_window(window: FeedWindow, now: dt.datetime) -> None:
    """Raise CannotCheck when this read of the feed cannot show a lag the check
    must fail on (task120 P7-1 and P7-2)."""
    if window.oldest is None or (now - window.oldest).days < MIN_WINDOW_DAYS:
        reach = "no dated post" if window.oldest is None else f"posts back to {window.oldest.date()}"
        raise CannotCheck(
            f"the feed holds {reach}, less than the {MIN_WINDOW_DAYS} days this check needs "
            f"to see every release past the {MAX_LAG_DAYS}-day limit: ask for more posts "
            "(--feed-url with a larger max-results)"
        )
    if not window.newest_stable_readable:
        raise CannotCheck(
            f"the newest stable desktop post ({window.newest_stable.date()}) names no Linux "
            "version this check can read: Google's wording may have changed, so newer "
            "releases would be skipped (update LINUX_VERSION)"
        )
    if not window.any_security_wording:
        raise CannotCheck(
            "no stable or extended desktop post in the feed mentions security fixes: Google's "
            "wording may have changed (update SECURITY)"
        )


def judge(
    pinned: tuple[int, ...], releases: list[Release], now: dt.datetime
) -> tuple[list[str], list[str]]:
    """(failures, warnings)."""
    failures, warnings = [], []
    own = [r for r in releases if r.milestone == pinned[0]]

    def still_patched(release: Release) -> bool:
        return any(r.published >= release.published - STILL_PATCHED_GRACE for r in own)

    for release in sorted(releases, key=lambda r: r.published):
        if not release.security or release.linux_version <= pinned:
            continue
        if release.milestone > pinned[0] and still_patched(release):
            continue
        days = (now - release.published).days
        what = (
            f"Chrome {release.version_text} ({release.channel}, published "
            f"{release.published.date()}, "
            f"{days} days ago) has security fixes the pinned Chromium "
            f"{'.'.join(map(str, pinned))} lacks"
        )
        if release.in_the_wild and days > ITW_DAYS:
            failures.append(
                f"{what}, including one exploited in the wild. decisions.id=935 asks for a CEF "
                f"bump within {ITW_DAYS} days; this blocks a release."
            )
        elif days > MAX_LAG_DAYS:
            failures.append(f"{what}, for more than {MAX_LAG_DAYS} days.")
        elif release.in_the_wild:
            warnings.append(
                f"{what}, including one exploited in the wild: bump CEF within "
                f"{ITW_DAYS - days} more day(s)."
            )
        else:
            warnings.append(f"{what}: bump within {MAX_LAG_DAYS - days} more day(s).")
    return failures, warnings


def report(line: str) -> None:
    print(line)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as handle:
            handle.write(line + "\n")


def fetch(url: str) -> str:
    request = urllib.request.Request(url, headers={"User-Agent": "quietrabbit-cef-currency"})
    try:
        with urllib.request.urlopen(request, timeout=30) as response:
            return response.read().decode("utf-8", "replace")
    except OSError as error:
        raise CannotCheck(f"could not read {url}: {error}") from error


def cannot_check(error: Exception) -> int:
    print(f"::error title=Chromium security currency::the check could not run: {error}")
    report(f"Chromium security currency check could not run: {error}")
    return 2


def run(pin_text: str, feed_text: str, now: dt.datetime) -> int:
    try:
        pinned = pinned_chromium(pin_text)
        window = parse_feed_window(feed_text)
        check_window(window, now)
        releases = window.releases
    except CannotCheck as error:
        return cannot_check(error)
    failures, warnings = judge(pinned, releases, now)
    newest = max((r for r in releases if r.channel == "stable"), key=lambda r: r.linux_version)
    report("### Chromium security currency")
    report(f"- pinned Chromium: {'.'.join(map(str, pinned))}")
    report(f"- newest stable desktop release in the feed: {newest.version_text} "
           f"({newest.published.date()})")
    # check_window passed, so the feed has a dated post at least MIN_WINDOW_DAYS old.
    reach = (now - window.oldest).days
    report(f"- the feed reaches back to {window.oldest.date()} ({reach} days, "
           f"{window.posts} posts; the check needs {MIN_WINDOW_DAYS} days)")
    if reach < REACH_WARN_DAYS:
        line = (
            f"the feed reaches back only {reach} days, under {REACH_WARN_DAYS}: below "
            f"{MIN_WINDOW_DAYS} the check cannot run and blocks a release. Raise "
            "FEED_MAX_RESULTS."
        )
        print(f"::warning title=Chromium security currency::{line}")
        report(f"- feed reach: {line}")
    for line in warnings:
        print(f"::warning title=Chromium security currency::{line}")
        report(f"- due: {line}")
    for line in failures:
        print(f"::error title=Chromium security currency::{line}")
        report(f"- OVERDUE: {line}")
    if not failures and not warnings:
        report("- ok: no newer stable security release")
    return 1 if failures else 0


# -- self-test ---------------------------------------------------------------


def feed(*entries: tuple[str, str, str]) -> str:
    items = "".join(
        f"<entry><published>{published}</published><title type='text'>{title}</title>"
        f"<content type='html'>{html.escape(body)}</content></entry>"
        for title, published, body in entries
    )
    return f"<?xml version='1.0'?><feed xmlns='http://www.w3.org/2005/Atom'>{items}</feed>"


STABLE = "Stable Channel Update for Desktop"
EXTENDED = "Extended Stable Updates for Desktop"
# An old Beta post: it makes a test feed reach back past MIN_WINDOW_DAYS, as the
# live feed's posts do, without counting as a release.
OLD_BETA = ("Beta Channel Update for Desktop", "2026-08-01T18:00:00Z", "<p>The Beta channel...</p>")


def covered(*entries: tuple[str, str, str]) -> str:
    return feed(*entries, OLD_BETA)


def post(version: str, cves: bool = True, itw: bool = False, linux: str = "to") -> str:
    """A stable post in Google's current wording ("... to Linux") or the older
    one ("... for Linux")."""
    body = (
        f"<p>The Stable channel has been updated to {version}/.81 for Windows/Mac and "
        f"{version} {linux} Linux which will roll out over the coming days/weeks.</p>"
    )
    return body + fixes(cves, itw)


def extended(version: str, cves: bool = True, itw: bool = False) -> str:
    body = (
        f"<p>The Extended Stable channel has been updated to {version}/.{int(version.split('.')[-1]) + 1} "
        "for Windows and Mac which will roll out over the coming days/weeks.</p>"
    )
    return body + fixes(cves, itw)


def fixes(cves: bool, itw: bool) -> str:
    body = ""
    if cves:
        body += "<p>This update includes 2 security fixes.</p><p>[$NA][123] High CVE-2026-1234: Use after free</p>"
    if itw:
        body += "<p>Google is aware that an exploit for CVE-2026-1234 exists in the wild.</p>"
    return body


def self_test() -> int:
    failures = 0

    def expect(ok: bool, what: str) -> None:
        nonlocal failures
        print(("ok   " if ok else "FAIL ") + what)
        failures += 0 if ok else 1

    pin = "chromium = 158.0.8127.108\n"
    now = dt.datetime(2026, 12, 13, tzinfo=dt.timezone.utc)
    quiet = open(os.devnull, "w")
    real_stdout = sys.stdout

    def status(feed_text: str) -> int:
        sys.stdout = quiet
        try:
            return run(pin, feed_text, now)
        finally:
            sys.stdout = real_stdout

    # Google's wording, both forms.
    for wording in ("to", "for"):
        found = parse_feed(feed((STABLE, "2026-12-01T18:00:00Z", post("158.0.8127.120", linux=wording))))
        expect([r.linux_version for r in found] == [(158, 0, 8127, 120)],
               f"\"{wording} Linux\" names the Linux version")
    expect(status(covered((STABLE, "2026-12-01T18:00:00Z", post("158.0.8127.108")))) == 0,
           "the pinned version itself passes")
    expect(status(covered((STABLE, "2026-12-01T18:00:00Z", post("158.0.8127.120", itw=True)))) == 1,
           "an exploited-in-the-wild fix 12 days old fails")
    expect(status(covered((STABLE, "2026-12-09T18:00:00Z", post("158.0.8127.120", itw=True)))) == 0,
           "an exploited-in-the-wild fix 3 days old only warns")
    expect(status(covered((STABLE, "2026-10-01T18:00:00Z", post("158.0.8127.110")))) == 1,
           "a security release more than 56 days old fails")
    expect(status(covered((STABLE, "2026-11-20T18:00:00Z", post("158.0.8127.110")))) == 0,
           "a security release 23 days old only warns")
    # An older milestone's patch carries the security wording the feed must have.
    older = (EXTENDED, "2026-11-25T18:00:00Z", extended("157.0.8000.10"))
    expect(status(covered((STABLE, "2026-10-01T18:00:00Z", post("158.0.8127.110", cves=False)), older)) == 0,
           "a release without security fixes does not count")

    # Extended Stable: a later milestone is not a lag while Google still patches the
    # pin's milestone, and the pin is judged against that milestone's patches.
    later = (STABLE, "2026-12-01T18:00:00Z", post("159.0.8200.50", itw=True))
    expect(status(covered(later, (EXTENDED, "2026-12-02T18:00:00Z", extended("158.0.8127.108")))) == 0,
           "a patched Extended Stable pin is not behind because 159 exists")
    expect(status(covered(later, (EXTENDED, "2026-12-02T18:00:00Z", extended("158.0.8127.130", itw=True)))) == 1,
           "an Extended Stable patch of the pin's milestone it lacks, exploited, 11 days old, fails")
    expect(status(covered(later, (EXTENDED, "2026-12-11T18:00:00Z", extended("158.0.8127.130")))) == 0,
           "an Extended Stable patch 2 days old only warns")
    expect(status(covered(later, (EXTENDED, "2026-10-20T18:00:00Z", extended("158.0.8127.108", cves=False)))) == 1,
           "once the pin's milestone is no longer patched, a later exploited release counts")
    expect(status(covered(later)) == 1,
           "a later exploited release counts when the feed has no post for the pin's milestone")
    expect(status(covered((STABLE, "2026-12-11T18:00:00Z", post("159.0.8200.50", itw=True)))) == 0,
           "a later exploited release 2 days old only warns")

    # Fails closed when it cannot check.
    expect(status(covered((EXTENDED, "2026-10-01T18:00:00Z", extended("158.0.8127.130", itw=True)))) == 2,
           "a feed with no stable post cannot be checked")

    # P7-1: a feed that does not reach back far enough cannot be checked, however
    # clean it looks: a release just past the limit may have dropped out of it.
    recent = (STABLE, "2026-12-01T18:00:00Z", post("158.0.8127.108"))
    expect(status(feed(recent)) == 2,
           "a feed whose oldest post is 12 days old cannot be checked")
    expect(status(feed(recent, (STABLE, "2026-10-11T18:00:00Z", post("158.0.8127.100")))) == 2,
           f"a feed reaching back 62 days, under {MIN_WINDOW_DAYS}, cannot be checked")
    expect(status(feed(recent, (STABLE, "2026-10-10T18:00:00Z", post("158.0.8127.100")))) == 0,
           f"a feed reaching back {MIN_WINDOW_DAYS} days can be checked")
    # items.id=1037 L5 (task149): every run that can check says how far back the
    # feed reached, and warns one weekly run before the reach would stop it.
    def output(feed_text: str) -> tuple[int, str]:
        captured = io.StringIO()
        sys.stdout = captured
        try:
            return run(pin, feed_text, now), captured.getvalue()
        finally:
            sys.stdout = real_stdout

    code, text = output(feed(recent, (STABLE, "2026-10-10T18:00:00Z", post("158.0.8127.100"))))
    expect(code == 0 and "the feed reaches back to 2026-10-10 (63 days, 2 posts;" in text,
           "a green run says how far back the feed reached")
    expect("::warning title=Chromium security currency::the feed reaches back only 63 days" in text,
           "a reach under one more weekly run than the check needs warns")
    code, text = output(feed(recent, (STABLE, "2026-09-01T18:00:00Z", post("158.0.8127.100"))))
    expect(code == 0 and "the feed reaches back to 2026-09-01 (102 days, 2 posts;" in text
           and "reaches back only" not in text,
           "a long enough reach is reported without a warning")
    code, text = output(covered((STABLE, "2026-10-01T18:00:00Z", post("158.0.8127.110"))))
    expect(code == 1 and "the feed reaches back to 2026-08-01" in text,
           "a red run also says how far back the feed reached")
    # P7-2: Google rewords the Linux line or the security line.
    reworded = (
        "<p>The Stable channel has been updated to 158.0.8127.140 for all desktop platforms.</p>"
        + fixes(True, True)
    )
    expect(status(covered((STABLE, "2026-12-01T18:00:00Z", reworded),
                          (STABLE, "2026-11-20T18:00:00Z", post("158.0.8127.108")))) == 2,
           "a newest stable post with no readable Linux version cannot be checked")
    expect(status(covered((STABLE, "2026-11-20T18:00:00Z", reworded),
                          (STABLE, "2026-12-01T18:00:00Z", post("158.0.8127.108")))) == 0,
           "an older stable post with no readable Linux version is only skipped")
    no_security = post("158.0.8127.140", cves=False) + "<p>This update includes 2 bug patches.</p>"
    expect(status(covered((STABLE, "2026-12-01T18:00:00Z", no_security),
                          (EXTENDED, "2026-11-25T18:00:00Z", extended("157.0.8000.10", cves=False)))) == 2,
           "a feed in which no post mentions security fixes cannot be checked")
    try:
        parse_feed("not xml")
        expect(False, "unreadable XML cannot be checked")
    except CannotCheck:
        expect(True, "unreadable XML cannot be checked")
    sys.stdout = quiet
    try:
        unreachable = run(pin, "", now)
    finally:
        sys.stdout = real_stdout
    expect(unreachable == 2, "an empty answer from the feed cannot be checked")
    expect(pinned_chromium(PIN_FILE.read_text())[0] >= 1, "the repository's pin names a Chromium")
    # items.id=1037 J1 (task149 M1): the feed is asked for enough posts to reach
    # back MIN_WINDOW_DAYS even when Google posts often.
    asked = parse_qs(urlparse(FEED_URL).query).get("max-results", ["0"])
    expect(int(asked[0]) >= 150, f"the feed is asked for at least 150 posts ({asked[0]})")
    print(f"self-test: {failures} failure(s)")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--pin", default=str(PIN_FILE))
    parser.add_argument("--feed-url", default=FEED_URL)
    parser.add_argument("--feed-file", help="read the feed from a file (tests)")
    parser.add_argument("--now", help="ISO date to use as today (tests)")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    try:
        now = (
            dt.datetime.fromisoformat(args.now).replace(tzinfo=dt.timezone.utc)
            if args.now
            else dt.datetime.now(dt.timezone.utc)
        )
        feed_text = Path(args.feed_file).read_text() if args.feed_file else fetch(args.feed_url)
        return run(Path(args.pin).read_text(), feed_text, now)
    except (CannotCheck, OSError, ValueError) as error:
        return cannot_check(error)


if __name__ == "__main__":
    sys.exit(main())
