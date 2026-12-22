#!/usr/bin/env python3
"""Fail when the pinned CEF's Chromium lags Chrome's releases (decisions.id=935).

items.id=1037 (Duet audit M-12): with component updates off, bumping the CEF pin
is Quiet Rabbit's only route to Chromium fixes. This reads structured data only
(no release-note prose) and has no lookback window.

Sources, per pinned platform:
  * Google's VersionHistory API: which Chrome releases exist, and when;
  * CISA's Known Exploited Vulnerabilities catalogue (KEV): which flaws are
    exploited;
  * the CVE record of each such flaw: the version that fixes it;
  * the CEF builds index and crates.io: what a bump could move to. These two are
    information only, except that a waiver needs the CEF index.

A release counts when at least MIN_FRACTION of users were offered it, which
leaves out Chrome's early stable rollout.

THE PIN'S LINE. A pin's milestone (major version) is LIVE while it is the newest
stable one, or the newest one in the Extended Stable channel; otherwise it has
ENDED. Google publishes Extended Stable for Windows and macOS only, so a Linux
pin is judged by the win64 extended releases.

RULE 1, 56 days. The clock starts at the oldest release the pin has not adopted:
a newer one on its own milestone, or, on an ended line, also any later-milestone
release after the line's last one. More than MAX_LAG_DAYS fails.

RULE 2, exploited flaws. KEV entries with vendor Google, or naming Chrome or
Chromium, added no earlier than KEV_MARGIN_DAYS before the pin was built. The
pin has the fix when it is at or above the version the CVE record names, or, on
a milestone Extended Stable patched, at or above the first extended release on
that milestone from BACKPORT_GRACE before the CVE's publication. A pin without
the fix fails ITW_DAYS after publication (at once with --scheduled, so the
scheduled run says so early while a release still has the grace).

An entry that is a Chromium flaw (assigned by Chrome, or a product naming
Chrome or Chromium) and names no fixed version stops the check. The way out is a
reviewed line in kev-fixed-versions.txt. Other entries (Android, Pixel, ...)
are listed and skipped. A failure of rule 2 can be waived for at most
WAIVER_MAX_DAYS in kev-waivers.txt, and only while no stable CEF build for the
platform has the fix.

Exit status: 0 ok or warnings only, 1 a limit is passed, 2 the check could not
run. A check that cannot run fails: a passing check that saw nothing would be
the old problem again.

Run:
    python3 scripts/cef/check_chromium_currency.py
    python3 scripts/cef/check_chromium_currency.py --scheduled
    python3 scripts/cef/check_chromium_currency.py --self-test
"""

from __future__ import annotations

import argparse
import copy
import datetime as dt
import http.client
import io
import json
import os
import re
import sys
import tempfile
import time
import urllib.parse
import urllib.request
from dataclasses import dataclass, field
from pathlib import Path

from fetch_cef import PIN_FILE, Problem, parse_pin

HERE = Path(__file__).resolve().parent
FIXTURES = HERE / "fixtures"
FIXED_FILE = HERE / "kev-fixed-versions.txt"
WAIVER_FILE = HERE / "kev-waivers.txt"
# One pin per shipped platform (items.id=700).
PIN_FILES = [PIN_FILE] + [
    PIN_FILE.with_name(f"cef-archive-pin-{name}.txt")
    for name in ("windows64", "macosarm64", "macosx64")
]

MAX_LAG_DAYS = 56
ITW_DAYS = 7
MIN_FRACTION = 0.2
# Extended Stable is read from this many milestones below the pin's, two of its
# cycles: a pin newer than the current extended line must still get an answer.
EXTENDED_BACK = 8
# A source whose newest data is older than this is taken to be frozen.
STALE_DAYS = 30
KEV_MARGIN_DAYS = 30
BACKPORT_GRACE = dt.timedelta(days=2)
WAIVER_MAX_DAYS = 14
TRIES = 3
MAX_PAGES = 20

VH_URL = "https://versionhistory.googleapis.com/v1/chrome/platforms/{}/channels/{}/versions/all/releases"
# CISA's own site first, then CISA's copy on GitHub.
KEV_URLS = (
    "https://www.cisa.gov/sites/default/files/feeds/known_exploited_vulnerabilities.json",
    "https://raw.githubusercontent.com/cisagov/kev-data/develop/known_exploited_vulnerabilities.json",
)
CVE_URL = "https://cveawg.mitre.org/api/cve/{}"
CEF_INDEX_URL = "https://cef-builds.spotifycdn.com/index.json"
CRATES_URL = "https://crates.io/api/v1/crates/cef-dll-sys/versions?per_page=100"

VERSION = re.compile(r"\d+\.\d+\.\d+\.\d+")
CVE_ID = re.compile(r"CVE-\d{4}-\d+")
CHROMIUM = re.compile(r"chrom(e|ium)", re.IGNORECASE)


class CannotCheck(Exception):
    pass


@dataclass(frozen=True)
class Platform:
    name: str  # the CEF index's key
    history: str  # VersionHistory's platform
    extended: str  # VersionHistory's platform for Extended Stable


PLATFORMS = {
    "x86_64-unknown-linux-gnu": Platform("linux64", "linux", "win64"),
    "x86_64-pc-windows-msvc": Platform("windows64", "win64", "win64"),
    "aarch64-apple-darwin": Platform("macosarm64", "mac_arm64", "mac_arm64"),
    "x86_64-apple-darwin": Platform("macosx64", "mac", "mac"),
}


def version_tuple(text: str) -> tuple[int, ...]:
    return tuple(int(part) for part in text.split("."))


def dotted(version: tuple[int, ...]) -> str:
    return ".".join(map(str, version))


def timestamp(text: str) -> dt.datetime:
    moment = dt.datetime.fromisoformat(text.replace("Z", "+00:00"))
    if moment.tzinfo is None:
        moment = moment.replace(tzinfo=dt.timezone.utc)
    return moment.astimezone(dt.timezone.utc)


# -- sources ------------------------------------------------------------------


class Web:
    """The live sources. The self-test replaces it with recorded responses."""

    def get(self, url: str):
        request = urllib.request.Request(url, headers={"User-Agent": "quietrabbit-cef-currency"})
        for attempt in range(1, TRIES + 1):
            try:
                with urllib.request.urlopen(request, timeout=60) as response:
                    return json.load(response)
            except (OSError, ValueError, http.client.HTTPException) as error:
                if attempt == TRIES:
                    raise CannotCheck(f"could not read {url}: {error}") from error
                time.sleep(2 * attempt)

    def releases(self, platform: str, channel: str, milestone: int) -> list:
        """Every release from `milestone` on, as the API's own JSON pages."""
        query = {
            "filter": f"version>={milestone},fraction>={MIN_FRACTION}",
            "order_by": "starttime asc",
            "pageSize": "1000",
        }
        pages = []
        while True:
            url = VH_URL.format(platform, channel) + "?" + urllib.parse.urlencode(query)
            page = self.get(url)
            pages.append(page)
            token = page.get("nextPageToken") if isinstance(page, dict) else None
            if not token:
                return pages
            if len(pages) == MAX_PAGES:
                raise CannotCheck(f"VersionHistory has more than {MAX_PAGES} pages for {url}")
            query["pageToken"] = token

    def kev(self):
        errors = []
        for url in KEV_URLS:
            try:
                return self.get(url)
            except CannotCheck as error:
                errors.append(str(error))
        raise CannotCheck("; ".join(errors))

    def cve(self, cve_id: str):
        return self.get(CVE_URL.format(cve_id))

    def cef_index(self):
        return self.get(CEF_INDEX_URL)

    def crates(self):
        return self.get(CRATES_URL)


@dataclass(frozen=True)
class Release:
    version: tuple[int, ...]
    started: dt.datetime

    @property
    def milestone(self) -> int:
        return self.version[0]


def parse_releases(pages: list, what: str, now: dt.datetime) -> list[Release]:
    """One Release per version, at the time it first reached MIN_FRACTION."""
    first: dict[tuple[int, ...], dt.datetime] = {}
    try:
        for page in pages:
            for entry in page["releases"]:
                if float(entry["fraction"]) < MIN_FRACTION:
                    continue
                if not VERSION.fullmatch(entry["version"]):
                    raise ValueError(f"version {entry['version']!r}")
                version = version_tuple(entry["version"])
                started = timestamp(entry["serving"]["startTime"])
                first[version] = min(started, first.get(version, started))
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise CannotCheck(f"{what}: the response changed shape ({error!r})") from error
    if not first:
        raise CannotCheck(f"{what}: no release at all")
    newest = max(first.values())
    if (now - newest).days > STALE_DAYS:
        raise CannotCheck(f"{what}: the newest release is from {newest.date()}: the source looks frozen")
    return [Release(version, started) for version, started in first.items()]


# -- rule 1 -------------------------------------------------------------------


@dataclass
class Line:
    live: bool
    # When an ended line ended, or None.
    ended: dt.datetime | None
    # Where the 56-day clock started, or None when nothing is unadopted.
    unadopted: Release | None


def judge_line(pinned: tuple[int, ...], stable: list[Release], extended: list[Release]) -> Line:
    milestone = pinned[0]
    live = milestone >= max(r.milestone for r in stable) or (
        milestone == max(r.milestone for r in extended)
    )
    releases = stable + extended
    own = [r for r in releases if r.milestone == milestone]
    candidates = [r for r in own if r.version > pinned]
    ended = None
    if not live:
        last_own = max((r.started for r in own), default=None)
        later = [
            r for r in releases
            if r.milestone > milestone and (last_own is None or r.started > last_own)
        ]
        if later:
            candidates += later
            ended = min(r.started for r in later)
        else:
            # Every later release overlapped the line's last one.
            ended = last_own
    unadopted = min(candidates, key=lambda r: (r.started, r.version), default=None)
    return Line(live, ended, unadopted)


def red_date(line: Line) -> dt.date | None:
    if line.unadopted is None:
        return None
    return (line.unadopted.started + dt.timedelta(days=MAX_LAG_DAYS + 1)).date()


# -- rule 2 -------------------------------------------------------------------


@dataclass(frozen=True)
class RepoFix:
    cve: str
    version: tuple[int, ...]
    url: str
    added: dt.date


@dataclass(frozen=True)
class Waiver:
    cve: str
    decision: str
    added: dt.date
    expires: dt.date


def repo_lines(text: str, name: str) -> list[list[str]]:
    """`a | b | c | d` lines; `#` at the start of a line is a comment."""
    rows = []
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        row = [part.strip() for part in line.split("|")]
        if len(row) != 4 or not CVE_ID.fullmatch(row[0]):
            raise CannotCheck(f"{name} line {number} is not four fields starting with a CVE: {raw!r}")
        if any(other[0] == row[0] for other in rows):
            raise CannotCheck(f"{name} names {row[0]} twice")
        rows.append(row)
    return rows


def parse_fixes(text: str) -> dict[str, RepoFix]:
    fixes = {}
    for cve, version, url, added in repo_lines(text, FIXED_FILE.name):
        if not VERSION.fullmatch(version) or not url.startswith("https://"):
            raise CannotCheck(f"{FIXED_FILE.name}: {cve} needs a version a.b.c.d and an https URL")
        fixes[cve] = RepoFix(cve, version_tuple(version), url, iso_date(added, FIXED_FILE.name))
    return fixes


def parse_waivers(text: str) -> dict[str, Waiver]:
    waivers = {}
    for cve, decision, added, expires in repo_lines(text, WAIVER_FILE.name):
        waiver = Waiver(cve, decision, iso_date(added, WAIVER_FILE.name), iso_date(expires, WAIVER_FILE.name))
        if not re.fullmatch(r"decisions\.id=\d+", decision):
            raise CannotCheck(f"{WAIVER_FILE.name}: {cve} must name its decision as decisions.id=N")
        if not 0 <= (waiver.expires - waiver.added).days <= WAIVER_MAX_DAYS:
            raise CannotCheck(f"{WAIVER_FILE.name}: {cve} must expire within {WAIVER_MAX_DAYS} days of {waiver.added}")
        waivers[cve] = waiver
    return waivers


def iso_date(text: str, name: str) -> dt.date:
    try:
        return dt.date.fromisoformat(text)
    except ValueError as error:
        raise CannotCheck(f"{name}: {text!r} is not a YYYY-MM-DD date") from error


def parse_kev(catalogue, now: dt.datetime) -> list[dict]:
    keys = ("cveID", "vendorProject", "product", "vulnerabilityName", "shortDescription", "dateAdded")
    try:
        released = timestamp(catalogue["dateReleased"])
        entries = [{key: str(entry[key]) for key in keys} for entry in catalogue["vulnerabilities"]]
        for entry in entries:
            entry["added"] = dt.date.fromisoformat(entry["dateAdded"])
            if not CVE_ID.fullmatch(entry["cveID"]):
                raise ValueError(f"cveID {entry['cveID']!r}")
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise CannotCheck(f"KEV: the catalogue changed shape ({error!r})") from error
    if not entries:
        raise CannotCheck("KEV: the catalogue is empty")
    if (now - released).days > STALE_DAYS:
        raise CannotCheck(f"KEV: the catalogue is from {released.date()}: the source looks frozen")
    return entries


def relevant(entry: dict, since: dt.date) -> bool:
    text = " ".join(entry[k] for k in ("vendorProject", "product", "vulnerabilityName", "shortDescription"))
    return entry["added"] >= since and (entry["vendorProject"] == "Google" or bool(CHROMIUM.search(text)))


@dataclass
class Record:
    assigner: str
    published: dt.datetime
    fixed: tuple[int, ...] | None


def parse_record(data, cve_id: str) -> Record:
    try:
        meta = data["cveMetadata"]
        if meta["cveId"] != cve_id or meta["state"] != "PUBLISHED":
            raise ValueError(f"{meta['cveId']} is {meta['state']}")
        versions = [
            version_tuple(v["lessThan"])
            for product in data["containers"]["cna"].get("affected", [])
            if product.get("vendor") == "Google" and product.get("product") in ("Chrome", "Google Chrome")
            for v in product.get("versions", [])
            if VERSION.fullmatch(str(v.get("lessThan", "")))
        ]
        return Record(meta["assignerShortName"], timestamp(meta["datePublished"]), max(versions, default=None))
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise CannotCheck(f"{cve_id}: its CVE record cannot be read ({error!r})") from error


def has_fix(
    version: tuple[int, ...], fixed: tuple[int, ...], published: dt.datetime, extended: list[Release]
) -> bool:
    if version >= fixed:
        return True
    backports = [
        r for r in extended
        if r.milestone == version[0] and r.started >= published - BACKPORT_GRACE
    ]
    if not backports:
        return False
    return version >= min(backports, key=lambda r: (r.started, r.version)).version


# -- what a bump could move to (information, and the waiver's condition) ------


def cef_builds(index, platform: Platform) -> list[tuple[tuple[int, ...], str]]:
    """(Chromium version, CEF version) of the platform's stable builds."""
    try:
        stable = [v for v in index[platform.name]["versions"] if v["channel"] == "stable"]
        # Old builds are numbered differently (3.x.y.gHASH); they are skipped.
        builds = [
            (version_tuple(v["chromium_version"]), v["cef_version"].split("+")[0])
            for v in stable
            if VERSION.fullmatch(v["chromium_version"])
            and re.fullmatch(r"\d+\.\d+\.\d+", v["cef_version"].split("+")[0])
        ]
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise CannotCheck(f"the CEF index changed shape ({error!r})") from error
    if not builds:
        raise CannotCheck(f"the CEF index has no stable {platform.name} build")
    return builds


def newest_cef(builds) -> str:
    chromium, cef = max(builds, key=lambda b: (b[0], version_tuple(b[1])))
    return f"{cef}, Chromium {dotted(chromium)}"


def newest_crate(data) -> str:
    try:
        numbers = [v["num"] for v in data["versions"] if not v["yanked"] and "+" in v["num"]]
        return max(numbers, key=lambda n: (version_tuple(n.split("+")[1]), version_tuple(n.split("+")[0])))
    except (KeyError, TypeError, ValueError, AttributeError) as error:
        raise CannotCheck(f"crates.io changed shape ({error!r})") from error


# -- the check ----------------------------------------------------------------


@dataclass
class Result:
    failures: list[str] = field(default_factory=list)
    warnings: list[str] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)

    @property
    def status(self) -> int:
        return 1 if self.failures else 2 if self.errors else 0


@dataclass
class Repo:
    fixes: dict[str, RepoFix]
    waivers: dict[str, Waiver]


def report(line: str) -> None:
    print(line)
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    if summary:
        with open(summary, "a") as handle:
            handle.write(line + "\n")


def check_pin(pin_text: str, sources, repo: Repo, now: dt.datetime, scheduled: bool, result: Result) -> None:
    """Judge one pin, print its lines and add what it finds to `result`."""
    try:
        pin = parse_pin(pin_text)
        platform = PLATFORMS[pin["target"]]
        if not VERSION.fullmatch(pin["chromium"]):
            raise Problem(f"chromium = {pin['chromium']!r} is not a.b.c.d")
        pinned = version_tuple(pin["chromium"])
        built = dt.date.fromisoformat(
            re.search(r"^built\s*=\s*(\S+)\s*$", pin_text, re.MULTILINE).group(1)
        )
    except (Problem, KeyError, ValueError, AttributeError) as error:
        result.errors.append(f"the CEF pin cannot be read (it needs target, chromium and built): {error!r}")
        return
    report(f"- {platform.name} pin: Chromium {dotted(pinned)}, built {built}")

    extended = None
    try:
        stable = parse_releases(
            sources.releases(platform.history, "stable", pinned[0]),
            f"VersionHistory {platform.history} stable", now,
        )
        extended = parse_releases(
            sources.releases(platform.extended, "extended", pinned[0] - EXTENDED_BACK),
            f"VersionHistory {platform.extended} extended", now,
        )
        line = judge_line(pinned, stable, extended)
    except CannotCheck as error:
        result.errors.append(str(error))
        report(f"  - line {pinned[0]}: unknown ({error})")
        report(f"  - 56-day rule turns red on: unknown ({error})")
    else:
        if line.live:
            report(f"  - line {pinned[0]}: LIVE")
        else:
            report(f"  - line {pinned[0]}: ENDED on {line.ended.date()}, {(now - line.ended).days} days ago")

    try:
        builds = cef_builds(sources.cef_index(), platform)
        report(f"  - newest CEF build ({platform.name}, stable): {newest_cef(builds)}")
    except CannotCheck as error:
        builds = None
        report(f"  - newest CEF build ({platform.name}, stable): unavailable ({error})")
        result.warnings.append(f"newest CEF build unavailable: {error}")
    try:
        report(f"  - newest crate: cef-dll-sys {newest_crate(sources.crates())}")
    except CannotCheck as error:
        report(f"  - newest crate: unavailable ({error})")
        result.warnings.append(f"newest crate unavailable: {error}")

    if extended is None:
        return
    red = red_date(line)
    report(f"  - 56-day rule turns red on: {red or 'not running'}")
    if line.unadopted is not None:
        days = (now - line.unadopted.started).days
        what = (
            f"{platform.name}: Chrome {dotted(line.unadopted.version)} "
            f"({line.unadopted.started.date()}, {days} days ago) is not in the pinned "
            f"Chromium {dotted(pinned)}"
        )
        if days > MAX_LAG_DAYS:
            result.failures.append(f"{what}, for more than {MAX_LAG_DAYS} days.")
        else:
            result.warnings.append(f"{what}: bump CEF before {red}.")

    try:
        check_exploited(platform, pinned, built, extended, builds, sources, repo, now, scheduled, result)
    except CannotCheck as error:
        result.errors.append(str(error))
        report(f"  - exploited flaws: unknown ({error})")


def check_exploited(platform, pinned, built, extended, builds, sources, repo, now, scheduled, result) -> None:
    since = built - dt.timedelta(days=KEV_MARGIN_DAYS)
    entries = [e for e in parse_kev(sources.kev(), now) if relevant(e, since)]
    skipped, lacking = [], 0
    for entry in entries:
        cve = entry["cveID"]
        fallback = repo.fixes.get(cve)
        try:
            record = parse_record(sources.cve(cve), cve)
        except CannotCheck as error:
            if fallback is None:
                result.errors.append(f"{error}; see {FIXED_FILE.name}")
                continue
            record = None
        fixed = record.fixed if record else None
        published = record.published if record else dt.datetime.combine(
            entry["added"], dt.time(), dt.timezone.utc
        )
        if fixed is None and fallback is not None:
            fixed = fallback.version
            report(
                f"  - {cve}: fixed version {dotted(fixed)} comes from the repository "
                f"({FIXED_FILE.name}, added {fallback.added}, {fallback.url})"
            )
        if fixed is None:
            if record.assigner == "Chrome" or CHROMIUM.search(entry["product"]):
                result.errors.append(
                    f"{cve} ({entry['product']}) is a Chromium flaw and its CVE record names no "
                    f"fixed version: add a reviewed line to {FIXED_FILE.name}"
                )
            else:
                skipped.append(f"{cve} ({entry['vendorProject']} {entry['product']})")
            continue
        if has_fix(pinned, fixed, published, extended):
            continue
        lacking += 1
        days = (now - published).days
        what = (
            f"{platform.name}: {cve}, exploited in the wild, is fixed in Chrome {dotted(fixed)} "
            f"(published {published.date()}, {days} days ago) and not in the pinned "
            f"Chromium {dotted(pinned)}"
        )
        waiver = repo.waivers.get(cve)
        if waiver and waiver.added <= now.date() <= waiver.expires:
            if builds is None:
                what += " (its waiver needs the CEF index, which is unavailable)"
            elif any(has_fix(chromium, fixed, published, extended) for chromium, _ in builds):
                what += " (its waiver does not apply: a stable CEF build has the fix)"
            else:
                result.warnings.append(f"{what}. WAIVED until {waiver.expires} ({waiver.decision}).")
                continue
        if days > ITW_DAYS or scheduled:
            result.failures.append(f"{what}. decisions.id=935 asks for a CEF bump within {ITW_DAYS} days.")
        else:
            result.warnings.append(f"{what}: bump CEF within {ITW_DAYS - days} more day(s).")
    report(f"  - exploited flaws since {since}: {len(entries)} KEV entries, {lacking} missing from the pin")
    if skipped:
        report(f"  - skipped, not Chromium flaws: {', '.join(skipped)}")


def stale_fixes(sources, repo: Repo, result: Result) -> None:
    """A repository line whose CVE record now names a fixed version is stale."""
    for cve, fix in repo.fixes.items():
        try:
            record = parse_record(sources.cve(cve), cve)
        except CannotCheck:
            continue
        if record.fixed is not None:
            result.warnings.append(
                f"the CVE record of {cve} now names {dotted(record.fixed)}: remove its line from "
                f"{FIXED_FILE.name} (it says {dotted(fix.version)}); the record's version is used."
            )


def run(pin_texts: list[str], sources, fixes_text: str, waivers_text: str,
        now: dt.datetime, scheduled: bool = False) -> int:
    result = Result()
    report("### Chromium security currency")
    try:
        repo = Repo(parse_fixes(fixes_text), parse_waivers(waivers_text))
    except CannotCheck as error:
        result.errors.append(str(error))
        repo = Repo({}, {})
    for pin_text in pin_texts:
        check_pin(pin_text, sources, repo, now, scheduled, result)
    stale_fixes(sources, repo, result)
    for level, title, lines in (
        ("warning", "due", result.warnings),
        ("error", "OVERDUE", result.failures),
        ("error", "COULD NOT CHECK", result.errors),
    ):
        for line in lines:
            print(f"::{level} title=Chromium security currency::{line}")
            report(f"- {title}: {line}")
    if not (result.warnings or result.failures or result.errors):
        report("- ok")
    return result.status


# -- self-test ----------------------------------------------------------------


class Recorded:
    """Web's answers from scripts/cef/fixtures/, changed per case. A value that
    is a CannotCheck is raised: that source is down."""

    def __init__(self) -> None:
        def load(name: str):
            return json.loads((FIXTURES / name).read_text())

        self.pages = {
            key: [load(f"releases-{key[0]}-{key[1]}.json")]
            for key in (("linux", "stable"), ("win64", "extended"))
        }
        self.catalogue = load("kev.json")
        self.records = {p.stem: load(f"cve/{p.name}") for p in (FIXTURES / "cve").glob("*.json")}
        self.index = load("cef-index.json")
        self.listing = load("crates.json")

    @staticmethod
    def give(value):
        if isinstance(value, CannotCheck):
            raise value
        return copy.deepcopy(value)

    def releases(self, platform, channel, milestone):
        pages = self.give(self.pages[platform, channel])
        for page in pages:
            page["releases"] = [
                r for r in page["releases"] if int(r["version"].split(".")[0]) >= milestone
            ]
        return pages

    def kev(self):
        return self.give(self.catalogue)

    def cve(self, cve_id):
        return self.give(self.records.get(cve_id, CannotCheck(f"could not read {cve_id}: 404")))

    def cef_index(self):
        return self.give(self.index)

    def crates(self):
        return self.give(self.listing)

    # Changes for a case.
    def release(self, key, version: str, day: str, fraction=1) -> None:
        self.pages[key][0]["releases"].append(
            {"version": version, "fraction": fraction, "serving": {"startTime": f"{day}T18:00:00Z"}}
        )

    def exploited(self, cve: str, added: str, fixed: str | None, *, published: str | None = None,
                  vendor="Google", product="Chromium V8", assigner="Chrome", text="") -> None:
        self.catalogue["vulnerabilities"].append(
            {"cveID": cve, "vendorProject": vendor, "product": product,
             "vulnerabilityName": "test", "shortDescription": text, "dateAdded": added}
        )
        versions = [{"status": "affected", "lessThan": fixed}] if fixed else [{"version": "n/a"}]
        self.records[cve] = {
            "cveMetadata": {"cveId": cve, "state": "PUBLISHED", "assignerShortName": assigner,
                            "datePublished": f"{published or added}T00:00:00.000Z"},
            "containers": {"cna": {"affected": [
                {"vendor": "Google", "product": "Chrome", "versions": versions}]}},
        }


def self_test() -> int:
    failed = 0

    def expect(ok: bool, what: str) -> None:
        nonlocal failed
        print(("ok   " if ok else "FAIL ") + what)
        failed += 0 if ok else 1

    pin_text = "\n".join(
        ["cef_dll_sys = 158.1.1+158.0.7", "target = x86_64-unknown-linux-gnu",
         "cef_dir = cef_linux_x86_64", "file = f.tar.bz2", f"sha1 = {'a' * 40}",
         f"sha256 = {'b' * 64}", "chromium = 158.0.8127.108", "built = 2026-12-03", ""]
    )
    today = dt.datetime(2026, 12, 21, 23, tzinfo=dt.timezone.utc)
    stable, extended = ("linux", "stable"), ("win64", "extended")

    def check(sources, *, pin=pin_text, now=today, scheduled=False, fixes="", waivers=""):
        captured, real = io.StringIO(), sys.stdout
        summary = os.environ.pop("GITHUB_STEP_SUMMARY", None)
        sys.stdout = captured
        try:
            status = run([pin], sources, fixes, waivers, now, scheduled)
        finally:
            sys.stdout = real
            if summary is not None:
                os.environ["GITHUB_STEP_SUMMARY"] = summary
        return status, captured.getvalue()

    def case(change=None) -> Recorded:
        sources = Recorded()
        if change:
            change(sources)
        return sources

    def later(day: int, month=1, year=2027) -> tuple[Recorded, dt.datetime]:
        """The recorded sources as they would look if they had gone on."""
        sources = case()
        now = dt.datetime(year, month, day, 20, tzinfo=dt.timezone.utc)
        recent = (now - dt.timedelta(days=3)).date().isoformat()
        sources.release(stable, "160.0.8195.90", recent)
        sources.release(extended, "160.0.8195.91", recent)
        sources.catalogue["dateReleased"] = f"{recent}T00:00:00Z"
        return sources, now

    # The recorded responses, on the day they were recorded.
    status, text = check(case())
    for line in (
        "- linux64 pin: Chromium 158.0.8127.108, built 2026-12-03",
        "  - line 158: ENDED on 2026-12-08, 13 days ago",
        "  - newest CEF build (linux64, stable): 158.0.7, Chromium 158.0.8127.108",
        "  - newest crate: cef-dll-sys 158.1.1+158.0.7",
        "  - 56-day rule turns red on: 2027-02-03",
    ):
        expect(line in text, f"prints {line.strip()!r}")
    expect(status == 0 and "::error" not in text, "the recorded responses pass, with a warning")

    # Rule 1: its day boundary, on the ended line.
    sources, now = later(2, month=2)
    expect(check(sources, now=now)[0] == 0, "56 days after the line ended still passes")
    sources, now = later(3, month=2)
    status, text = check(sources, now=now)
    expect(status == 1 and "for more than 56 days" in text, "57 days after it fails")

    # A live line: only its own milestone counts.
    def live(sources):
        sources.pages[stable][0]["releases"] = [
            r for r in sources.pages[stable][0]["releases"] if r["version"].startswith("158.")
        ]

    status, text = check(case(live))
    expect(status == 0 and "line 158: LIVE" in text and "turns red on: not running" in text,
           "a live line with nothing newer has no clock")

    def live_newer(sources):
        live(sources)
        sources.release(stable, "158.0.8127.120", "2026-12-10")

    status, text = check(case(live_newer))
    expect(status == 0 and "turns red on: 2027-02-05" in text,
           "a newer release on a live line starts the clock")

    # Extended Stable: a later milestone is not a lag while the pin's is patched.
    old = pin_text.replace("158.0.8127.108", "156.0.8078.159").replace("2026-12-03", "2026-12-14")
    status, text = check(case(), pin=old)
    expect(status == 0 and "line 156: LIVE" in text and "turns red on: not running" in text,
           "a patched Extended Stable pin is not behind because 159 exists")

    # A rollout under MIN_FRACTION is not a release.
    def early(sources):
        sources.release(stable, "158.0.8127.130", "2026-10-01", fraction=0.1)

    expect("turns red on: 2027-02-03" in check(case(early))[1], "an early rollout is ignored")

    def split(sources):
        sources.release(stable, "158.0.8127.130", "2026-12-02", fraction=0.2475)

    expect("turns red on: 2027-01-28" in check(case(split))[1], "a split rollout counts")

    # Rule 2.
    def flaw(added="2026-12-10", fixed="159.0.8154.112", **more):
        return lambda sources: sources.exploited("CVE-2026-900001", added, fixed, **more)

    status, text = check(case(flaw()))
    expect(status == 1 and "CVE-2026-900001" in text, "an exploited fix 11 days old fails")
    expect(check(case(flaw("2026-12-14")))[0] == 0, "7 days old only warns")
    expect(check(case(flaw("2026-12-13")))[0] == 1, "8 days old fails")
    expect(check(case(flaw("2026-12-20")), scheduled=True)[0] == 1,
           "the scheduled run fails on it at once")
    expect(check(case(flaw(fixed="158.0.8127.108")))[0] == 0, "the pin that is the fix passes")
    expect(check(case(flaw(vendor="WebRTC", product="WebRTC")))[0] == 0,
           "another vendor whose text never names Chrome is not selected")
    expect(check(case(flaw(vendor="WebRTC", product="WebRTC", text="in Google Chrome")))[0] == 1,
           "another vendor naming Chrome is selected")
    expect(check(case(flaw(product="Skia")))[0] == 1, "a Google entry filed as Skia counts")
    expect(check(case(flaw("2026-11-02")))[0] == 0, "an entry from before the margin is not read")
    expect(check(case(flaw("2026-11-03")))[0] == 1, "an entry on the margin's first day is read")

    # The backport to an Extended Stable milestone.
    patched = flaw("2026-12-10", "159.0.8154.112")
    def at(build: str) -> str:
        return old.replace("8078.159", f"8078.{build}")

    expect(check(case(patched), pin=at("129"))[0] == 1,
           "an extended pin older than the first extended release after the CVE fails")
    expect(check(case(patched), pin=at("149"))[0] == 0,
           "an extended release 2 days before the CVE has the backport")
    expect(check(case(flaw("2026-12-11")), pin=at("149"))[0] == 1,
           "one 3 days before the CVE does not")
    expect(check(case(flaw("2026-12-11")), pin=at("157"))[0] == 0,
           "the first extended release after the CVE has it")

    # The real catalogue entries Chat-PM checked (items.id=1037).
    def real(cve):
        def change(sources):
            entry = json.loads((FIXTURES / "kev-real.json").read_text())[cve]
            sources.catalogue["vulnerabilities"].append(dict(entry, dateAdded="2026-12-10"))

        return change

    status, text = check(case(real("CVE-2022-2294")))
    expect(status == 0 and "1 KEV entries, 0 missing" in text,
           "CVE-2022-2294 (vendor WebRTC, Chrome record) is compared with the pin")
    status, text = check(case(real("CVE-2025-48543")))
    expect(status == 0 and "skipped, not Chromium flaws: CVE-2025-48543 (Android Runtime)" in text,
           "CVE-2025-48543 (Android, naming Chrome) is skipped and listed")
    status, text = check(case(real("CVE-2016-1646")))
    expect(status == 2 and "CVE-2016-1646" in text and "names no fixed version" in text,
           "CVE-2016-1646 (Chrome record, version n/a) cannot be checked")
    status, text = check(case(flaw(assigner="other", fixed=None)))
    expect(status == 2, "a Chromium product with no version from another assigner cannot be checked")

    def gone(sources):
        flaw()(sources)
        del sources.records["CVE-2026-900001"]

    status, text = check(case(gone))
    expect(status == 2 and "CVE-2026-900001" in text, "a missing CVE record cannot be checked")

    def rejected(sources):
        flaw()(sources)
        sources.records["CVE-2026-900001"]["cveMetadata"]["state"] = "REJECTED"

    expect(check(case(rejected))[0] == 2, "a rejected CVE record cannot be checked")

    # The repository's fixed-version lines.
    line = "CVE-2026-900001 | 158.0.8127.100 | https://example.invalid/post | 2026-12-15\n"
    status, text = check(case(flaw(fixed=None)), fixes=line)
    expect(status == 0 and "comes from the repository" in text and "added 2026-12-15" in text,
           "a repository line maps a flaw and the output says so")
    expect(check(case(flaw(fixed=None)), fixes=line.replace("127.100", "127.200"))[0] == 1,
           "the pin is still compared with a repository version")
    expect(check(case(gone), fixes=line)[0] == 0, "a repository line also covers a missing record")
    status, text = check(case(flaw()), fixes=line)
    expect(status == 1 and "remove its line" in text,
           "a record that gained a version wins, and the stale line is warned about")
    status, text = check(case(flaw("2026-10-01", "150.0.0.1")), fixes=line)
    expect("remove its line" in text, "a stale line is warned about outside the date range too")
    for bad in ("CVE-2026-900001 | 158 | https://x | 2026-12-15\n",
                "CVE-2026-900001 | 158.0.8127.1 | | 2026-12-15\n",
                "CVE-2026-900001 | 158.0.8127.1 | https://x\n", line + line):
        expect(check(case(), fixes=bad)[0] == 2, f"a bad repository line is refused: {bad.split(chr(10))[0]}")

    # Waivers.
    waiver = "CVE-2026-900001 | decisions.id=1 | 2026-12-15 | 2026-12-29\n"
    status, text = check(case(flaw("2026-12-12")), waivers=waiver)
    expect(status == 0 and "WAIVED until 2026-12-29" in text, "a waiver holds while no CEF build has the fix")
    expect(check(case(flaw("2026-12-12", "158.0.8127.110")), waivers=waiver)[0] == 0,
           "waived: a fix no CEF build reaches")
    status, text = check(case(flaw("2026-12-12")), waivers=waiver, now=today + dt.timedelta(days=9))
    expect(status == 1, "an expired waiver does nothing")

    def cef_has_it(sources):
        flaw("2026-12-12")(sources)
        sources.index["linux64"]["versions"].append(
            {"channel": "stable", "cef_version": "159.0.1+g+chromium-159.0.8154.112",
             "chromium_version": "159.0.8154.112"}
        )

    status, text = check(case(cef_has_it), waivers=waiver)
    expect(status == 1 and "a stable CEF build has the fix" in text,
           "a waiver is refused once a CEF build has the fix")

    status, text = check(case(flaw()), waivers=waiver)
    expect(status == 1 and "a stable CEF build has the fix" in text,
           "a CEF build on an Extended Stable milestone with the backport refuses the waiver")

    def old_numbering(sources):
        sources.index["linux64"]["versions"].append(
            {"channel": "stable", "cef_version": "3.3239.1723.g071d1c1",
             "chromium_version": "63.0.3239.109"}
        )

    status, text = check(case(old_numbering))
    expect(status == 0 and "newest CEF build (linux64, stable): 158.0.7," in text,
           "a build in CEF's old numbering is skipped")

    def no_index(sources):
        flaw("2026-12-12")(sources)
        sources.index = CannotCheck("down")

    expect(check(case(no_index), waivers=waiver)[0] == 1, "a waiver needs the CEF index")
    expect(check(case(), waivers=waiver.replace("12-29", "12-30"))[0] == 2,
           "a waiver longer than 14 days is refused")
    expect(check(case(), waivers=waiver.replace("decisions.id=1", "Jason"))[0] == 2,
           "a waiver without a decision is refused")

    # Sources that fail. Each says which.
    def broken(attribute, value, key=None):
        def change(sources):
            if key:
                sources.pages[key] = value
            else:
                setattr(sources, attribute, value)

        return case(change)

    down = CannotCheck("could not read it: HTTP 503")
    for what, sources in (
        ("VersionHistory stable down", broken("pages", down, stable)),
        ("VersionHistory extended down", broken("pages", down, extended)),
        ("VersionHistory changes shape", broken("pages", [{"releases": [{"version": "159.0.0.1"}]}], stable)),
        ("VersionHistory answers nothing", broken("pages", [{"releases": []}], stable)),
        ("KEV down", broken("catalogue", down)),
        ("KEV changes shape", broken("catalogue", {"dateReleased": "2026-12-18T00:00:00Z", "items": []})),
        ("KEV is empty", broken("catalogue", {"dateReleased": "2026-12-18T00:00:00Z", "vulnerabilities": []})),
    ):
        status, text = check(sources)
        expect(status == 2 and "COULD NOT CHECK" in text, f"{what}: cannot check")
    status, text = check(broken("pages", down, stable))
    expect("line 158: unknown (could not read it: HTTP 503)" in text
           and "turns red on: unknown" in text, "what cannot be worked out prints as unknown")
    def fresh_catalogue(sources):
        sources.catalogue["dateReleased"] = "2027-01-28T00:00:00Z"

    status, text = check(case(fresh_catalogue), now=today + dt.timedelta(days=40))
    expect(status == 2 and "VersionHistory linux stable: the newest release is from" in text,
           "a VersionHistory with nothing for 30 days cannot be checked")

    def old_catalogue(sources):
        sources.catalogue["dateReleased"] = "2026-11-01T00:00:00Z"

    status, text = check(case(old_catalogue))
    expect(status == 2 and "KEV: the catalogue is from" in text, "a frozen catalogue cannot be checked")
    for attribute, label in (("index", "newest CEF build"), ("listing", "newest crate")):
        status, text = check(broken(attribute, down))
        expect(status == 0 and f"{label}" in text and "unavailable (could not read it" in text,
               f"{label} unavailable warns and does not change the exit status")
    expect(check(case(), pin=pin_text.replace("built = 2026-12-03", ""))[0] == 2,
           "a pin without its build date cannot be checked")

    repo_pin = PIN_FILE.read_text()
    status, text = check(case(), pin=repo_pin)
    expect("the CEF pin cannot be read" not in text, "the repository's pin can be read")
    try:
        parse_fixes(FIXED_FILE.read_text())
        parse_waivers(WAIVER_FILE.read_text())
        expect(True, "the repository's fixed-version and waiver files parse")
    except (CannotCheck, OSError) as error:
        expect(False, f"the repository's fixed-version and waiver files parse ({error})")
    print(f"self-test: {failed} failure(s)")
    return 1 if failed else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--scheduled", action="store_true",
                        help="fail on an exploited flaw at once, without the 7-day grace")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        return self_test()
    try:
        pins = [Path(path).read_text() for path in PIN_FILES]
        return run(pins, Web(), FIXED_FILE.read_text(), WAIVER_FILE.read_text(),
                   dt.datetime.now(dt.timezone.utc), args.scheduled)
    except OSError as error:
        print(f"::error title=Chromium security currency::the check could not run: {error}")
        return 2


if __name__ == "__main__":
    sys.exit(main())
