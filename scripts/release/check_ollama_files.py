#!/usr/bin/env python3
"""Check that the Ollama files in built Linux packages (.deb, .rpm, .AppImage)
are the staged, hash-pinned ones.

items.id=1000, decisions.id=977. stage_ollama.py accepts only the pinned
archive and stages src-tauri/resources/ollama/. Packaging tools run after that,
and linuxdeploy rewrites library search paths inside an AppImage, so this
compares what each package really holds under <resource_dir>/ollama with the
staged tree:

  * the same relative paths, none missing and none extra;
  * a staged regular file ships as a regular file with the same SHA-256;
  * a staged symlink ships as a symlink with the same target, or as a regular
    copy of what it leads to (below);
  * a staged symlink must lead to a staged regular file, however it ships;
  * anything else on either side is a failure.

THE BUNDLER COPIES RESOURCES BY VALUE: Tauri copies each resource with its
links followed, so Ollama's library name links arrive in all three package
formats as full copies. Such a copy passes only when (a) following the staged
link chain, at most MAX_HOPS hops, each a relative target that stays inside the
staged tree, with no loop, ends at a staged regular file, and (b) the shipped
file's SHA-256 is that file's. How many staged links shipped as copies is
printed for each package.

It fails when a package has no Ollama directory, and when the staged tree is
missing or empty. It does not check the staged tree against the pin: staging
did. It looks only at the Ollama directory: copies of Ollama's libraries that
linuxdeploy places elsewhere in an AppImage are not compared.

Needs Linux and bsdtar. The unpacking is the CEF check's
(scripts/cef/check_package.py), which has an AppImage unpack itself with its
own runtime; the application is not started. The unpacked trees are left in the
work directory.

Run (after a release build, from the repo root):
    python3 scripts/release/check_ollama_files.py --work-dir <new dir> <package>...
    python3 scripts/release/check_ollama_files.py --work-dir <dir> --self-test
"""

from __future__ import annotations

import argparse
import importlib.util
import os
import shutil
import stat
import sys
import tempfile
from pathlib import Path


def _load_cef_check():
    """Loaded by path: the sibling checks share a file name."""
    path = Path(__file__).resolve().parents[1] / "cef/check_package.py"
    spec = importlib.util.spec_from_file_location("qr_cef_check_package", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


sys.dont_write_bytecode = True  # no __pycache__ in the repo
cef = _load_cef_check()

OLLAMA = f"usr/lib/{cef.PRODUCT}/ollama"
STAGED = cef.REPO / "src-tauri/resources/ollama"
MAX_HOPS = 8


def entries(root: Path) -> dict[str, tuple[str, str]]:
    """relative path -> ("file", sha256), ("link", target) or ("other", "") for
    everything below `root` that is not a real directory. No link is followed."""
    found: dict[str, tuple[str, str]] = {}

    def stop(error: OSError) -> None:
        raise error  # a directory that cannot be read must not look empty

    for directory, directories, names in os.walk(root, onerror=stop):
        links = [d for d in directories if os.path.islink(os.path.join(directory, d))]
        for name in [*names, *links]:
            path = Path(directory) / name
            mode = path.lstat().st_mode
            if stat.S_ISLNK(mode):
                entry = ("link", os.readlink(path))
            elif stat.S_ISREG(mode):
                entry = ("file", cef.sha256(path))
            else:
                entry = ("other", "")
            found[path.relative_to(root).as_posix()] = entry
    return found


def staged_entries(staged: Path) -> dict[str, tuple[str, str]]:
    if staged.is_symlink() or not staged.is_dir():
        raise SystemExit(f"no staged Ollama directory at {staged}")
    found = entries(staged)
    if not any(kind == "file" for kind, _ in found.values()):
        raise SystemExit(f"the staged Ollama tree is empty: {staged}")
    odd = sorted(name for name, (kind, _) in found.items() if kind == "other")
    if odd:
        raise SystemExit(f"the staged tree holds something that is not a file or link: {odd}")
    return found


def describe(entry: tuple[str, str], root: Path, name: str) -> str:
    """One side of a difference, with a hash wherever one can be had."""
    kind, value = entry
    if kind == "file":
        return f"file, sha256 {value}"
    if kind == "link":
        path = root / name
        target = ""
        if path.is_file() and cef.inside(path, root):
            target = f" (its target's sha256 {cef.sha256(path)})"
        return f"symlink -> {value}{target}"
    return "not a file or a symlink"


class BadLink(Exception):
    pass


def follow(expected: dict[str, tuple[str, str]], name: str) -> str:
    """The staged regular file that the staged link `name` leads to. Worked out
    from the staged entries alone, a path component at a time, so nothing here
    depends on how the file system would resolve a link."""
    current, seen = name, {name}
    for _ in range(MAX_HOPS):
        target = expected[current][1]
        if target.startswith("/"):
            raise BadLink(f"an absolute target: {current} -> {target}")
        reached = current.split("/")[:-1]
        parts = [p for p in target.split("/") if p not in ("", ".")]
        for index, part in enumerate(parts):
            if part == "..":
                if not reached:
                    raise BadLink(f"leaves the staged tree: {current} -> {target}")
                reached.pop()
                continue
            reached.append(part)
            # A directory on the way must be a real one: an entry is a file or
            # a link, and ".." after a link would not mean what it reads as.
            if index < len(parts) - 1:
                way = "/".join(reached)
                if way in expected or not any(e.startswith(f"{way}/") for e in expected):
                    raise BadLink(f"goes through {way}, not a staged directory: {current} -> {target}")
        current = "/".join(reached)
        if current not in expected:
            raise BadLink(f"does not lead to a staged file: {name} reaches '{current}'")
        kind = expected[current][0]
        if kind == "file":
            return current
        if current in seen:
            raise BadLink(f"a loop through {current}")
        seen.add(current)
    raise BadLink(f"more than {MAX_HOPS} hops from {name}")


def compare(
    staged: Path, expected: dict[str, tuple[str, str]], shipped: Path
) -> tuple[list[str], int]:
    """The problems, and how many staged links shipped as identical copies."""
    if shipped.is_symlink() or not shipped.is_dir():
        return [f"no {OLLAMA} directory in the package"], 0
    present = entries(shipped)
    problems = [
        f"missing from the package: {name}  (staged: {describe(expected[name], staged, name)})"
        for name in sorted(set(expected) - set(present))
    ]
    problems += [
        f"not in the staged tree: {name}  (package: {describe(present[name], shipped, name)})"
        for name in sorted(set(present) - set(expected))
    ]
    copies = 0
    for name in sorted(set(expected) & set(present)):
        wanted, got = expected[name], present[name]
        reason = ""
        if wanted[0] == "link":
            try:
                final = follow(expected, name)
            except BadLink as bad:
                reason = f"\n      the staged link {bad}"
            else:
                if got == wanted:
                    continue
                if got == expected[final]:  # a regular file with its bytes
                    copies += 1
                    continue
        elif got == wanted:
            continue
        problems.append(
            f"differs: {name}\n      staged:  {describe(wanted, staged, name)}"
            f"\n      package: {describe(got, shipped, name)}{reason}"
        )
    # Every problem: a cut list would hide which file matters.
    return problems, copies


# -- self-test ---------------------------------------------------------------


def self_test(work: Path) -> int:
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    staged = root / "staged"
    (staged / "bin").mkdir(parents=True)
    (staged / "lib/ollama").mkdir(parents=True)
    (staged / "bin/qr-ollama").write_bytes(b"\x7fELF" + b"o" * 4096)
    (staged / "lib/ollama/libx.so.1.0").write_bytes(b"library one")
    (staged / "lib/ollama/libz.so.1.0").write_bytes(b"library two")
    # A two-hop chain, as libggml-base.so -> .so.1 -> .so.1.0.0 is.
    (staged / "lib/ollama/libx.so.1").symlink_to("libx.so.1.0")
    (staged / "lib/ollama/libx.so").symlink_to("libx.so.1")
    results: list[bool] = []

    def package(name: str) -> Path:
        made = root / name / OLLAMA
        shutil.copytree(staged, made, symlinks=True)
        return made

    def expect(label: str, shipped: Path, wanted: str | None, source: Path = staged) -> None:
        try:
            problems, _ = compare(source, staged_entries(source), shipped)
        except SystemExit as stop:
            problems = [str(stop)]
        ok = not problems if wanted is None else any(wanted in p for p in problems)
        results.append(ok)
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {problems}"))

    expect("an identical tree passes", package("same"), None)

    made = package("byte")
    data = bytearray((made / "bin/qr-ollama").read_bytes())
    data[100] ^= 1
    (made / "bin/qr-ollama").write_bytes(bytes(data))
    expect("one changed byte fails", made, "differs: bin/qr-ollama")
    wanted_hash = cef.sha256(staged / "bin/qr-ollama")
    shown, _ = compare(staged, staged_entries(staged), made)
    both = len(shown) == 1 and wanted_hash in shown[0] and cef.sha256(made / "bin/qr-ollama") in shown[0]
    results.append(both)
    print(f"{'ok  ' if both else 'FAIL'} and both hashes are named")

    made = package("missing")
    (made / "lib/ollama/libz.so.1.0").rename(root / "moved-away")
    expect("one missing file fails", made, "missing from the package: lib/ollama/libz.so.1.0")

    made = package("extra")
    (made / "lib/ollama/more.so").write_bytes(b"x")
    expect("one extra file fails", made, "not in the staged tree: lib/ollama/more.so")

    made = package("retarget")
    (made / "lib/ollama/libx.so.1").unlink()
    (made / "lib/ollama/libx.so.1").symlink_to("libz.so.1.0")
    expect("a changed symlink target fails", made, "differs: lib/ollama/libx.so.1\n")

    def flatten(made: Path, name: str, data: bytes) -> None:
        (made / name).unlink()
        (made / name).write_bytes(data)

    def counted(label: str, made: Path, wanted: int, source: Path = staged) -> None:
        problems, copies = compare(source, staged_entries(source), made)
        ok = not problems and copies == wanted
        results.append(ok)
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {copies} {problems}"))

    made = package("one-copy")
    flatten(made, "lib/ollama/libx.so.1", b"library one")
    counted("a link shipped as an identical copy passes and is counted", made, 1)

    made = package("chain-copies")
    flatten(made, "lib/ollama/libx.so.1", b"library one")
    flatten(made, "lib/ollama/libx.so", b"library one")
    counted("a two-hop chain shipped as identical copies passes", made, 2)
    counted("links shipped as links are not counted as copies", package("as-links"), 0)

    made = package("chain-byte")
    flatten(made, "lib/ollama/libx.so", b"library onf")
    expect("a copy with one changed byte fails", made, "differs: lib/ollama/libx.so\n")

    made = package("other-copy")
    flatten(made, "lib/ollama/libx.so.1", b"library two")
    expect("a copy of another library fails", made, "differs: lib/ollama/libx.so.1\n")

    # Staged links that must not pass. Each package ships, under the link's
    # name, a copy of real library bytes, so equal content cannot rescue it.
    (root / "outside.so").write_bytes(b"library one")

    def bad_links(case: str, links: dict[str, str], label: str, wanted: str) -> None:
        source = root / f"{case}-staged"
        shutil.copytree(staged, source, symlinks=True)
        for name, target in links.items():
            (source / name).symlink_to(target)
        made = root / case / OLLAMA
        shutil.copytree(source, made, symlinks=True)
        first = next(iter(links))
        # The same links first: shipping them unflattened must fail too.
        expect(f"{label} fails shipped as a link", made, wanted, source)
        flatten(made, first, b"library one")
        expect(f"{label} fails shipped as a copy", made, wanted, source)

    lib = "lib/ollama"
    # From lib/ollama, the third ".." is above the tree.
    bad_links("leaves", {f"{lib}/a.so": "../../../outside.so"},
              "a link out of the tree", "leaves the staged tree")  # fmt: skip
    bad_links("chain-leaves", {f"{lib}/a.so": "b.so", f"{lib}/b.so": "../../../outside.so"},
              "a chain that leaves the tree", "leaves the staged tree")  # fmt: skip
    bad_links("loop", {f"{lib}/a.so": "b.so", f"{lib}/b.so": "a.so"}, "a loop", "a loop through")
    bad_links("itself", {f"{lib}/a.so": "a.so"}, "a link to itself", "a loop through")
    bad_links("absolute", {f"{lib}/a.so": str(staged / lib / "libx.so.1.0")},
              "an absolute target", "an absolute target")  # fmt: skip
    bad_links("to-directory", {f"{lib}/a.so": "../ollama"}, "a link to a directory",
              "does not lead to a staged file")  # fmt: skip
    bad_links("dangling", {f"{lib}/a.so": "gone.so"}, "a dangling link",
              "does not lead to a staged file")  # fmt: skip
    bad_links("through-link", {f"{lib}/a.so": "d/libx.so.1.0", f"{lib}/d": "."},
              "a path through a linked directory", "not a staged directory")  # fmt: skip
    bad_links("through-nothing", {f"{lib}/a.so": "nothing/../libx.so.1.0"},
              "a path through a directory that is not there", "not a staged directory")  # fmt: skip

    def chain(hops: int) -> dict[str, str]:
        names = [f"{lib}/h{i}.so" for i in range(hops)]
        targets = [f"h{i + 1}.so" for i in range(hops - 1)] + ["libx.so.1.0"]
        return dict(zip(names, targets))

    source = root / "eight-staged"
    shutil.copytree(staged, source, symlinks=True)
    for name, target in chain(MAX_HOPS).items():
        (source / name).symlink_to(target)
    made = root / "eight" / OLLAMA
    shutil.copytree(source, made, symlinks=True)
    flatten(made, f"{lib}/h0.so", b"library one")
    counted(f"a chain of {MAX_HOPS} hops passes", made, 1, source)
    bad_links("nine", chain(MAX_HOPS + 1), f"a chain of {MAX_HOPS + 1} hops",
              f"more than {MAX_HOPS} hops")  # fmt: skip

    made = package("linked-file")
    (made / "lib/ollama/libz.so.1.0").unlink()
    (made / "lib/ollama/libz.so.1.0").symlink_to(staged / "lib/ollama/libz.so.1.0")
    expect("a file shipped as a link to the right bytes fails", made,
           "differs: lib/ollama/libz.so.1.0")  # fmt: skip

    made = package("linked-dir")
    (made / "extra-dir").symlink_to(staged / "bin")
    expect("an extra link to a directory fails", made, "not in the staged tree: extra-dir")

    made = package("fifo")
    os.mkfifo(made / "pipe")
    expect("something that is not a file or a link fails", made, "not in the staged tree: pipe")

    (root / "no-ollama/usr/lib").mkdir(parents=True)
    expect("a package without the Ollama directory fails", root / "no-ollama" / OLLAMA, "no usr/lib")
    (root / "dir-is-link").symlink_to(staged)
    expect("an Ollama directory that is a link fails", root / "dir-is-link", "no usr/lib")

    empty = root / "empty-staged"
    empty.mkdir()
    expect("an empty staged tree fails", package("for-empty"), "staged Ollama tree is empty", empty)
    (root / "empty-package").mkdir()
    expect("even against an empty package", root / "empty-package", "staged Ollama tree is empty", empty)
    expect("a missing staged tree fails", package("for-absent"), "no staged Ollama directory",
           root / "not-there")  # fmt: skip

    failures = results.count(False)
    print(f"self-test: {len(results)} cases, {failures} failure(s); trees left in {root}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("packages", nargs="*", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path, help="where packages are unpacked")
    parser.add_argument("--staged", type=Path, default=STAGED, help="the staged Ollama tree")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    if not args.packages:
        parser.error("no packages given")

    expected = staged_entries(args.staged)
    links = sum(1 for kind, _ in expected.values() if kind == "link")
    print(f"staged: {args.staged}: {len(expected) - links} files, {links} symlinks")

    failed = False
    for package in args.packages:
        package = package.resolve()
        into = Path(tempfile.mkdtemp(prefix=f"{cef.kind_of(package)}-", dir=work))
        cef.unpack(package, into)
        problems, copies = compare(args.staged, expected, into / "tree" / OLLAMA)
        print(f"\n== {package.name}  (in {into / 'tree'})")
        print(f"   note: staged symlinks shipped as copies of identical content: {copies} of {links}")
        for problem in problems:
            print(f"   PROBLEM: {problem}")
        print(f"   {'FAIL' if problems else 'PASS'}  ({len(problems)} problem(s))")
        failed = failed or bool(problems)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
