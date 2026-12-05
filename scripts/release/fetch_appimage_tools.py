#!/usr/bin/env python3
"""Put the pinned AppImage tools in the Tauri bundler's tool cache.

items.id=1000. The bundler downloads a tool only when its cache lacks the file,
and checks no hash. So every file in appimage_tools.json is placed there first,
each accepted only when both its size and its SHA-256 match. Anything else in
the cache directory stops the run, as the bundler or linuxdeploy would use it.

The cache directory is $XDG_CACHE_HOME/tauri, or ~/.cache/tauri, and this must
run BEFORE the bundler: the bundler rewrites three bytes of linuxdeploy on every
run, so a verified cache no longer verifies afterwards.

Nothing here runs a tool. A file that fails is never left in the cache under
its own name. The sixth file, the AppImage runtime, is only used when
LDAI_RUNTIME_FILE names it.

Run:
    python3 scripts/release/fetch_appimage_tools.py --dest <cache dir>
    python3 scripts/release/fetch_appimage_tools.py --dest <dir> --from <dir>
    python3 scripts/release/fetch_appimage_tools.py --self-test --work-dir <dir>

--from takes the files from a local directory instead of downloading them; they
are checked the same way.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import sys
import tempfile
import urllib.request
from pathlib import Path

MANIFEST = Path(__file__).resolve().parent / "appimage_tools.json"
USER_AGENT = "appimage-tool-fetch"


class FetchError(Exception):
    pass


def load_manifest(path: Path) -> list[dict]:
    tools = json.loads(path.read_text(encoding="utf-8"))["tools"]
    names = [t["name"] for t in tools]
    if not tools or len(set(names)) != len(names):
        raise FetchError("the manifest is empty or lists a name twice")
    for tool in tools:
        name = tool["name"]
        if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name):
            raise FetchError(f"unsafe file name in the manifest: {name!r}")
        if not tool["url"].startswith("https://"):
            raise FetchError(f"{name}: the URL is not https")
        # A rolling release is replaced in place and a branch moves.
        if re.search(r"/(continuous|master|main)/", tool["url"]):
            raise FetchError(f"{name}: the URL is not pinned: {tool['url']}")
        if not re.fullmatch(r"[0-9a-f]{64}", tool["sha256"]):
            raise FetchError(f"{name}: sha256 is not 64 lower-case hex digits")
        if not isinstance(tool["size"], int) or tool["size"] <= 0:
            raise FetchError(f"{name}: size is not a positive whole number")
    return tools


def check_bytes(tool: dict, data: bytes) -> None:
    name = tool["name"]
    if len(data) != tool["size"]:
        raise FetchError(f"{name}: {len(data)} bytes, the manifest says {tool['size']}")
    actual = hashlib.sha256(data).hexdigest()
    if actual != tool["sha256"]:
        raise FetchError(f"{name}: SHA-256 {actual}, expected {tool['sha256']}")


def read_limited(source, limit: int) -> bytes:
    """At most one byte more than expected, so a wrong source cannot fill memory."""
    chunks, total = [], 0
    while total <= limit:
        chunk = source.read(min(1 << 20, limit + 1 - total))
        if not chunk:
            break
        chunks.append(chunk)
        total += len(chunk)
    return b"".join(chunks)


def obtain(tool: dict, local: Path | None) -> bytes:
    if local is not None:
        with open(local / tool["name"], "rb") as handle:
            return read_limited(handle, tool["size"])
    print(f"downloading {tool['url']}", flush=True)
    request = urllib.request.Request(tool["url"], headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request, timeout=300) as response:
        return read_limited(response, tool["size"])


def refuse_unlisted(dest: Path, tools: list[dict]) -> None:
    listed = {t["name"] for t in tools}
    unlisted = sorted(p.name for p in dest.iterdir() if p.name not in listed)
    if unlisted:
        raise FetchError(f"{dest} holds files that are not in the manifest: {', '.join(unlisted)}")
    odd = sorted(p.name for p in dest.iterdir() if p.is_symlink() or not p.is_file())
    if odd:
        raise FetchError(f"{dest} holds something that is not a plain file: {', '.join(odd)}")


def fetch_all(tools: list[dict], dest: Path, local: Path | None) -> None:
    dest.mkdir(parents=True, exist_ok=True)
    refuse_unlisted(dest, tools)
    for tool in tools:
        path = dest / tool["name"]
        if path.exists():
            # Never replaced: a wrong file here is something to look at.
            check_bytes(tool, path.read_bytes())
            print(f"ok, already there: {tool['name']}")
        else:
            data = obtain(tool, local)
            check_bytes(tool, data)
            partial = dest / f".{tool['name']}.partial"
            try:
                partial.write_bytes(data)
                partial.chmod(0o755)
                partial.rename(path)
            finally:
                partial.unlink(missing_ok=True)
            print(f"ok: {tool['name']} ({tool['size']} bytes, {tool['sha256_origin']} hash)")
        # The bundler sets this only on files it downloads itself.
        path.chmod(0o755)
    # The end state, whatever happened on the way.
    refuse_unlisted(dest, tools)
    for tool in tools:
        check_bytes(tool, (dest / tool["name"]).read_bytes())


# -- self-test ---------------------------------------------------------------


def self_test(work: Path) -> int:
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    source = root / "source"
    source.mkdir()
    contents = {"tool-a": b"a" * 100, "tool-b": b"b" * 200}
    for name, data in contents.items():
        (source / name).write_bytes(data)
    tools = [
        {"name": n, "url": f"https://example.invalid/v1/{n}", "size": len(d),
         "sha256": hashlib.sha256(d).hexdigest(), "sha256_origin": "published"}
        for n, d in contents.items()
    ]  # fmt: skip
    results: list[bool] = []

    def expect(label: str, wanted: str | None, run, absent: Path | None = None) -> None:
        try:
            run()
            said = None
        except (FetchError, OSError) as error:
            said = str(error)
        ok = said is None if wanted is None else said is not None and wanted in said
        ok = ok and (absent is None or not absent.exists())
        results.append(ok)
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {said}"))

    def made(name: str, files: dict[str, bytes] | None = None) -> Path:
        directory = root / name
        directory.mkdir()
        for file_name, data in (files or {}).items():
            (directory / file_name).write_bytes(data)
        return directory

    good = made("good")
    expect("an empty cache is filled", None, lambda: fetch_all(tools, good, source))
    executable = all(os.access(good / n, os.X_OK) for n in contents)
    results.append(executable)
    print(f"{'ok  ' if executable else 'FAIL'} the files are executable")
    expect("a filled cache verifies again", None, lambda: fetch_all(tools, good, source))

    for label, data, wanted in (
        ("a wrong hash", b"x" * 100, "SHA-256"),
        ("a short file", b"a" * 99, "99 bytes"),
        ("a long file", b"a" * 101, "101 bytes"),
    ):
        key = label.replace(" ", "-")
        bad = made(f"{key}-source", {**contents, "tool-a": data})
        dest = made(f"{key}-dest")
        expect(f"{label} from the source is refused and not placed", wanted,
               lambda: fetch_all(tools, dest, bad), dest / "tool-a")  # fmt: skip
        cached = made(f"{key}-cached", {**contents, "tool-a": data})
        expect(f"{label} already in the cache is refused", wanted,
               lambda: fetch_all(tools, cached, source))  # fmt: skip
        left = (cached / "tool-a").read_bytes() == data
        results.append(left)
        print(f"{'ok  ' if left else 'FAIL'} and it is left as it was")

    extra = made("extra", {**contents, "linuxdeploy-plugin-other.sh": b"x"})
    expect("an extra file is refused", "not in the manifest",
           lambda: fetch_all(tools, extra, source))  # fmt: skip
    linked = made("linked", {"tool-b": contents["tool-b"]})
    (linked / "tool-a").symlink_to(source / "tool-a")
    expect("a link in the cache is refused", "not a plain file",
           lambda: fetch_all(tools, linked, source))  # fmt: skip
    expect("a missing source file is refused", "tool-a",
           lambda: fetch_all(tools, made("none-dest"), made("none-source")))  # fmt: skip

    def manifest_with(change: dict) -> Path:
        path = root / f"manifest-{len(results)}.json"
        path.write_text(json.dumps({"tools": [{**tools[0], **change}]}))
        return path

    for label, change, wanted in (
        ("a rolling tag", {"url": "https://x.invalid/download/continuous/t"}, "not pinned"),
        ("a branch", {"url": "https://x.invalid/owner/repo/master/t"}, "not pinned"),
        ("plain http", {"url": "http://x.invalid/v1/t"}, "not https"),
        ("a name with a path", {"name": "../t"}, "unsafe file name"),
        ("a short hash", {"sha256": "abc"}, "64"),
    ):
        path = manifest_with(change)
        expect(f"a manifest with {label} is refused", wanted, lambda: load_manifest(path))

    real = load_manifest(MANIFEST)
    six = len(real) == 6
    results.append(six)
    print(f"{'ok  ' if six else 'FAIL'} the committed manifest loads, six files")

    failures = results.count(False)
    print(f"self-test: {len(results)} cases, {failures} failure(s); files left in {root}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--dest", type=Path, help="the bundler's tool cache")
    parser.add_argument("--from", dest="local", type=Path, help="take the files from here")
    parser.add_argument("--self-test", action="store_true")
    # Another pin list handled the same way: tauri_cli.json (items.id=1010).
    parser.add_argument("--manifest", type=Path, default=MANIFEST)
    parser.add_argument("--work-dir", type=Path, help="for --self-test")
    args = parser.parse_args()

    if args.self_test:
        if args.work_dir is None:
            parser.error("--self-test needs --work-dir")
        args.work_dir.mkdir(parents=True, exist_ok=True)
        return self_test(args.work_dir.resolve())
    if args.dest is None:
        parser.error("--dest is needed")
    try:
        fetch_all(load_manifest(args.manifest), args.dest.resolve(), args.local)
    except (FetchError, OSError, ValueError, KeyError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
