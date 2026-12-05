#!/usr/bin/env python3
"""Rebuild the bundled AppImage without libwayland.

items.id=1010. A bundled libwayland-* older than the host's Mesa stops the CEF
GPU process from getting an EGL display, and Cloud Chat then has no WebGL
(measured with the Debian 12 libraries on a Garuda host). The AppImage must use
the host's. linuxdeploy offers the bundler no exclusion: the pinned one ignores
LINUXDEPLOY_EXCLUDED_LIBRARIES (tried), and tauri-cli passes no option. So the
image is unpacked, the files removed, and packed again with the SAME pinned
plugin and runtime the bundler used.

FAILS CLOSED, leaving the original in place: the new image is unpacked again and
every entry (type, permissions, contents, link target) must equal the old one,
less the removed files. Nothing from the package is launched: an AppImage is
unpacked by its own runtime (--appimage-extract).

Run after bundling and BEFORE every package check and checksum:
    python3 scripts/release/repack_appimage.py --work-dir <new dir> \\
        --tools <the bundler's tool cache> <package.AppImage>
    python3 scripts/release/repack_appimage.py --self-test --work-dir <dir>
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
from pathlib import Path

MANIFEST = Path(__file__).resolve().parent / "appimage_tools.json"
PLUGIN = "linuxdeploy-plugin-appimage.AppImage"
RUNTIME = "runtime-x86_64"


class RepackError(Exception):
    pass


def removed(relative: str) -> bool:
    """libwayland-client, -cursor, -egl, -server, at any depth. Not GTK's
    im-wayland.so, which is no copy of the system's library."""
    return Path(relative).name.startswith("libwayland-")


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1 << 20):
            digest.update(chunk)
    return digest.hexdigest()


def entries(tree: Path) -> dict[str, tuple]:
    found = {}
    for path in tree.rglob("*"):
        mode = path.lstat().st_mode
        relative = str(path.relative_to(tree))
        if stat.S_ISLNK(mode):
            found[relative] = ("link", os.readlink(path))
        elif stat.S_ISDIR(mode):
            found[relative] = ("dir", stat.S_IMODE(mode))
        else:
            found[relative] = ("file", stat.S_IMODE(mode), sha256(path))
    return found


def verify_tool(tools: Path, name: str, manifest: Path) -> Path:
    pinned = {t["name"]: t for t in json.loads(manifest.read_text())["tools"]}[name]
    path = tools / name
    if not path.is_file() or sha256(path) != pinned["sha256"]:
        raise RepackError(f"{path} is missing or is not the pinned file")
    return path


def extract(package: Path, into: Path) -> Path:
    into.mkdir()
    copy = into / "package.AppImage"
    shutil.copyfile(package, copy)
    copy.chmod(0o755)
    subprocess.run(
        [str(copy), "--appimage-extract"], cwd=into, check=True, stdout=subprocess.DEVNULL
    )
    copy.unlink()
    return into / "squashfs-root"


def pack(tree: Path, output: Path, plugin: Path, runtime: Path) -> None:
    plugin.chmod(0o755)
    env = {
        **os.environ,
        "APPIMAGE_EXTRACT_AND_RUN": "1",  # no FUSE in a build container
        "ARCH": "x86_64",
        "LDAI_OUTPUT": str(output),
        "LDAI_RUNTIME_FILE": str(runtime),
    }
    subprocess.run(
        [str(plugin), "--appdir", str(tree)], cwd=output.parent, env=env, check=True
    )
    if not output.is_file():
        raise RepackError("the packing tool wrote no AppImage")


def repack(package: Path, work: Path, tools: Path, manifest: Path, packer=pack) -> list[str]:
    plugin = verify_tool(tools, PLUGIN, manifest)
    runtime = verify_tool(tools, RUNTIME, manifest)
    work.mkdir(parents=True, exist_ok=True)
    scratch = Path(tempfile.mkdtemp(prefix="repack-", dir=work))
    tree = extract(package, scratch / "old")
    before = entries(tree)
    doomed = sorted(r for r, e in before.items() if removed(r) and e[0] != "dir")
    if not doomed:
        # The bundler stopped adding it, or the pattern is wrong: look.
        raise RepackError("the AppImage holds no libwayland file to remove")
    for relative in doomed:
        (tree / relative).unlink()

    output = scratch / package.name
    packer(tree, output, plugin, runtime)
    after = entries(extract(output, scratch / "new"))
    wanted = {r: e for r, e in before.items() if r not in doomed}
    if after != wanted:
        differ = sorted(
            r for r in {*after, *wanted} if after.get(r) != wanted.get(r)
        )
        raise RepackError(f"the repacked AppImage differs: {differ[:12]}")
    output.chmod(0o755)
    shutil.move(output, package)
    shutil.rmtree(scratch)
    return doomed


# -- self-test ---------------------------------------------------------------


def self_test(work: Path) -> int:
    """Stub "AppImages" (a shell script that unpacks a tar) and stub packers, so
    that no AppImage tool is needed."""
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    tools = root / "tools"
    tools.mkdir()
    for name in (PLUGIN, RUNTIME):
        (tools / name).write_text(name)
    manifest = root / "manifest.json"
    manifest.write_text(
        json.dumps({"tools": [{"name": n, "sha256": sha256(tools / n)} for n in (PLUGIN, RUNTIME)]})
    )

    def image(tree: Path, output: Path) -> None:
        archive = output.with_suffix(".tar")
        subprocess.run(["tar", "-C", str(tree), "-cf", str(archive), "."], check=True)
        header = (
            "#!/bin/sh\n"
            "mkdir squashfs-root && tail -n +4 \"$0\" | tar -C squashfs-root -xf -\n"
            "exit\n"
        )
        output.write_bytes(header.encode() + archive.read_bytes())
        archive.unlink()

    def source(name: str, wayland: bool) -> Path:
        tree = root / f"{name}-tree"
        (tree / "usr/lib").mkdir(parents=True)
        (tree / "usr/lib/libkeep.so.0").write_text("keep")
        (tree / "usr/lib/im-wayland.so").write_text("a GTK module")
        (tree / "AppRun").symlink_to("usr/lib/libkeep.so.0")
        if wayland:
            (tree / "usr/lib/libwayland-client.so.0").write_text("wayland")
            (tree / "usr/lib/libwayland-egl.so.1").symlink_to("libwayland-client.so.0")
        package = root / f"{name}.AppImage"
        image(tree, package)
        return package

    def good(tree: Path, output: Path, *_: Path) -> None:
        image(tree, output)

    def loses(tree: Path, output: Path, *_: Path) -> None:
        (tree / "usr/lib/libkeep.so.0").unlink()
        image(tree, output)

    def changes_mode(tree: Path, output: Path, *_: Path) -> None:
        (tree / "usr/lib/libkeep.so.0").chmod(0o700)
        image(tree, output)

    def nothing(*_: Path) -> None:
        raise RepackError("the packing tool wrote no AppImage")

    failures = 0

    def expect(label: str, package: Path, packer, wanted: str | None, used: Path = manifest) -> None:
        nonlocal failures
        original = package.read_bytes()
        try:
            gone = repack(package, root / "work", tools, used, packer)
            said = ""
        except RepackError as error:
            said, gone = str(error), []
        if wanted is None:
            left = entries(extract(package, Path(tempfile.mkdtemp(dir=root)) / "out"))
            ok = (
                not said
                and gone == ["usr/lib/libwayland-client.so.0", "usr/lib/libwayland-egl.so.1"]
                and "usr/lib/im-wayland.so" in left
                and not any(removed(r) for r in left)
            )
        else:
            ok = wanted in said and package.read_bytes() == original
        failures += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {said or gone}"))

    expect("libwayland is removed and the rest kept", source("good", True), good, None)
    expect("an image without libwayland is refused", source("none", False), good, "no libwayland")
    expect("a packer that loses a file is refused", source("loses", True), loses, "differs")
    expect("a changed permission is refused", source("mode", True), changes_mode, "differs")
    expect("a packer that writes nothing is refused", source("empty", True), nothing, "no AppImage")
    other = root / "other.json"
    other.write_text(
        json.dumps({"tools": [{"name": n, "sha256": "0" * 64} for n in (PLUGIN, RUNTIME)]})
    )
    expect("an unpinned tool is refused", source("tool", True), good, "not the pinned", other)

    print(f"self-test: {failures} failure(s)")
    shutil.rmtree(root)
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("package", nargs="?", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path)
    parser.add_argument("--tools", type=Path, help="the bundler's tool cache")
    # For a development machine, whose cache holds other builds of the tools.
    parser.add_argument("--manifest", type=Path, default=MANIFEST)
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    if args.package is None or args.tools is None:
        parser.error("a package and --tools are needed")
    try:
        gone = repack(args.package.resolve(), work, args.tools.resolve(), args.manifest)
    except (RepackError, OSError, subprocess.CalledProcessError, KeyError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    for relative in gone:
        print(f"removed {relative}")
    print(f"repacked {args.package.name}: {args.package.stat().st_size} bytes")
    return 0


if __name__ == "__main__":
    sys.exit(main())
