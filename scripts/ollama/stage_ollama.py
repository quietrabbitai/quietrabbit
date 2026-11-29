#!/usr/bin/env python3
"""Stage the pinned Ollama baseline into src-tauri/resources/ollama/.

items.id=984, decisions.id=977. Layout produced (the bundle resource "ollama/"):

    bin/qr-ollama[.exe]     the upstream `ollama` binary, renamed
    lib/ollama/...          llama-server, the base and CPU libraries, Vulkan
    licenses/...            texts the upstream archive does not carry
    THIRD_PARTY_NOTICES.md
    qr-stage.json           what was staged; build.rs compares it with pin.json

GPU packs (CUDA, ROCm) and the macOS MLX libraries are left out. The archive is
accepted only if its SHA-256 equals BOTH the hash committed in pin.json and the
entry in upstream's sha256sum.txt.

Needs Python 3.12 or newer, and the `zstd` command for the Linux archive.
Run:  python3 scripts/ollama/stage_ollama.py
"""

from __future__ import annotations

import argparse
import contextlib
import fnmatch
import hashlib
import json
import os
import platform as host_platform
import posixpath
import shutil
import subprocess
import sys
import tarfile
import tempfile
import urllib.request
import zipfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
PIN_PATH = REPO / "scripts" / "ollama" / "pin.json"
LICENSE_DIR = REPO / "licenses" / "ollama"
DEFAULT_DEST = REPO / "src-tauri" / "resources" / "ollama"
STAMP_NAME = "qr-stage.json"
NOTICES_NAME = "THIRD_PARTY_NOTICES.md"
OLLAMA_LICENSE_MARKER = b"github.com/ollama/ollama/LICENSE"
USER_AGENT = "ollama-stage"

# Directories under lib/ollama that are kept, and those that are known and left
# out. Any other directory stops the run, so a backend added by a later Ollama
# version is looked at before it is shipped or dropped.
KEPT_DIRS = {"linux-amd64": {"vulkan"}, "windows-amd64": {"vulkan"}, "darwin": set()}
LEFT_OUT_DIRS = {
    "linux-amd64": ("cuda_*", "rocm*"),
    "windows-amd64": ("cuda_*", "rocm*"),
    "darwin": ("mlx_metal_*",),
}
# Files left out of lib/ollama. See check_nothing_needs().
LEFT_OUT_FILES = {"linux-amd64": ("libgomp.so*",), "windows-amd64": (), "darwin": ()}
# A retained file naming one of these would break without the file left out.
MUST_NOT_BE_NAMED = {"linux-amd64": (b"libgomp.so",), "windows-amd64": (), "darwin": ()}


class StageError(Exception):
    pass


def host_key() -> str:
    system, machine = host_platform.system(), host_platform.machine().lower()
    if system == "Darwin":
        return "darwin"
    if machine in ("x86_64", "amd64"):
        if system == "Linux":
            return "linux-amd64"
        if system == "Windows":
            return "windows-amd64"
    raise StageError(f"no pinned Ollama build for this machine ({system} {machine})")


def binary_name(key: str) -> str:
    return "qr-ollama.exe" if key == "windows-amd64" else "qr-ollama"


def runner_name(key: str) -> str:
    return "llama-server.exe" if key == "windows-amd64" else "llama-server"


# -- download and verification ------------------------------------------------


def fetch(url: str, dest: Path) -> None:
    print(f"downloading {url}", flush=True)
    request = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(request, timeout=120) as response, open(dest, "wb") as out:
        shutil.copyfileobj(response, out, 1 << 20)


def sha256_of(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def upstream_hash(sums: Path, asset: str) -> str:
    for line in sums.read_text(encoding="utf-8").splitlines():
        parts = line.split()
        if len(parts) == 2 and parts[1].removeprefix("*").removeprefix("./") == asset:
            return parts[0].lower()
    raise StageError(f"{asset} is not listed in {sums.name}")


def verify(archive: Path, sums: Path, entry: dict) -> None:
    asset, pinned = entry["asset"], entry["sha256"].lower()
    listed = upstream_hash(sums, asset)
    if listed != pinned:
        raise StageError(
            f"upstream's list gives {listed} for {asset} but pin.json holds {pinned}"
        )
    size = archive.stat().st_size
    if size != entry["size"]:
        raise StageError(f"{asset} is {size} bytes, pin.json says {entry['size']}")
    actual = sha256_of(archive)
    if actual != pinned:
        raise StageError(f"{asset} hashes to {actual}, expected {pinned}")
    print(f"verified {asset}: matches pin.json and upstream's {sums.name}")


# -- what goes where ----------------------------------------------------------


def clean_member_name(name: str) -> str:
    """The member's path without a leading "./", refusing anything that could
    leave the staging directory."""
    if "\\" in name or name.startswith("/") or (len(name) > 1 and name[1] == ":"):
        raise StageError(f"unsafe path in archive: {name!r}")
    parts = [p for p in name.split("/") if p not in ("", ".")]
    if ".." in parts:
        raise StageError(f"unsafe path in archive: {name!r}")
    return "/".join(parts)


def left_out(key: str, relative: list[str], is_dir: bool) -> bool:
    """`relative` is the path below lib/ollama."""
    if len(relative) > 1 or is_dir:
        top = relative[0]
        if any(fnmatch.fnmatchcase(top, p) for p in LEFT_OUT_DIRS[key]):
            return True
        if top not in KEPT_DIRS[key]:
            raise StageError(
                f"unrecognised directory lib/ollama/{top}: decide whether it ships, "
                "then add it to KEPT_DIRS or LEFT_OUT_DIRS"
            )
        return False
    return any(fnmatch.fnmatchcase(relative[0], p) for p in LEFT_OUT_FILES[key])


def destination(key: str, name: str, is_dir: bool) -> str | None:
    """Where an archive member is staged, or None to leave it out."""
    if not name:
        return None
    parts = name.split("/")
    if key == "darwin":
        # Flat archive: the program and everything it loads sit side by side.
        if parts[-1].startswith("._"):
            return None
        if parts == ["ollama"] and not is_dir:
            return f"bin/{binary_name(key)}"
        if left_out(key, parts, is_dir):
            return None
        return "/".join(["lib", "ollama", *parts])

    program = "ollama.exe" if key == "windows-amd64" else "bin/ollama"
    if name == program and not is_dir:
        return f"bin/{binary_name(key)}"
    if is_dir and name in ("bin", "lib", "lib/ollama"):
        return None
    if len(parts) > 2 and parts[:2] == ["lib", "ollama"]:
        return None if left_out(key, parts[2:], is_dir) else name
    raise StageError(f"unrecognised entry in the archive: {name}")


def check_link(target_rel: str, link: str) -> None:
    if link.startswith("/") or "\\" in link:
        raise StageError(f"unsafe link {target_rel} -> {link}")
    resolved = posixpath.normpath(posixpath.join(posixpath.dirname(target_rel), link))
    if resolved == ".." or resolved.startswith("../"):
        raise StageError(f"link leaves the staging directory: {target_rel} -> {link}")


def write_file(root: Path, rel: str, source, executable: bool) -> None:
    path = root / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "xb") as out:
        shutil.copyfileobj(source, out, 1 << 20)
    os.chmod(path, 0o755 if executable else 0o644)


@contextlib.contextmanager
def open_tar(archive: Path):
    if archive.name.endswith(".zst"):
        if shutil.which("zstd") is None:
            raise StageError("the `zstd` command is needed to unpack this archive")
        process = subprocess.Popen(
            ["zstd", "-dcq", "--", str(archive)], stdout=subprocess.PIPE
        )
        try:
            with tarfile.open(fileobj=process.stdout, mode="r|") as tar:
                yield tar
            # tarfile stops at the end-of-archive block; read the rest so zstd
            # can finish and report its own integrity check.
            while process.stdout.read(1 << 20):
                pass
            if process.wait() != 0:
                raise StageError("zstd failed while unpacking the archive")
        finally:
            process.stdout.close()
            if process.poll() is None:
                process.kill()
                process.wait()
    else:
        with tarfile.open(archive, mode="r|gz") as tar:
            yield tar


def unpack_tar(key: str, archive: Path, root: Path) -> None:
    links: list[tuple[str, str]] = []
    with open_tar(archive) as tar:
        for member in tar:
            name = clean_member_name(member.name)
            rel = destination(key, name, member.isdir())
            if rel is None or member.isdir():
                continue
            if member.issym():
                check_link(rel, member.linkname)
                links.append((rel, member.linkname))
            elif member.isreg():
                source = tar.extractfile(member)
                write_file(root, rel, source, bool(member.mode & 0o111))
            else:
                raise StageError(f"unexpected entry type in archive: {name}")
    # Links last, so no file is ever written through one.
    for rel, link in links:
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        os.symlink(link, path)
    for rel, _ in links:
        resolved = (root / rel).resolve()
        if not resolved.is_relative_to(root.resolve()) or not resolved.exists():
            raise StageError(f"link {rel} does not lead to a staged file")


def unpack_zip(key: str, archive: Path, root: Path) -> None:
    with zipfile.ZipFile(archive) as bundle:
        for info in bundle.infolist():
            name = clean_member_name(info.filename)
            rel = destination(key, name, info.is_dir())
            if rel is None or info.is_dir():
                continue
            with bundle.open(info) as source:
                write_file(root, rel, source, rel.endswith((".exe", ".dll")))


# -- checks on the staged tree ------------------------------------------------


def file_names_any(path: Path, needles: tuple[bytes, ...]) -> bytes | None:
    data = path.read_bytes()
    return next((n for n in needles if n in data), None)


def check_nothing_needs(key: str, root: Path) -> None:
    """A file left out must not be named by any retained binary (a DT_NEEDED
    entry or a dlopen string both appear as the name)."""
    needles = MUST_NOT_BE_NAMED[key]
    if not needles:
        return
    for path in sorted(root.rglob("*")):
        if path.is_file() and not path.is_symlink():
            found = file_names_any(path, needles)
            if found:
                raise StageError(
                    f"{path.relative_to(root)} names {found.decode()}, which is left out"
                )


def check_staged(key: str, root: Path) -> None:
    for rel in (f"bin/{binary_name(key)}", f"lib/ollama/{runner_name(key)}"):
        if not (root / rel).is_file():
            raise StageError(f"the archive did not provide {rel}")
    go_license = root / "lib" / "ollama" / "GO_LICENSE"
    if not go_license.is_file() or OLLAMA_LICENSE_MARKER not in go_license.read_bytes():
        raise StageError("lib/ollama/GO_LICENSE does not carry Ollama's own license")
    check_nothing_needs(key, root)


def copy_notices(root: Path) -> None:
    licenses = root / "licenses"
    if licenses.exists():
        shutil.rmtree(licenses)
    licenses.mkdir(parents=True)
    for source in sorted(LICENSE_DIR.iterdir()):
        if source.name == NOTICES_NAME:
            shutil.copyfile(source, root / NOTICES_NAME)
        elif source.is_file():
            shutil.copyfile(source, licenses / source.name)
    if not (root / NOTICES_NAME).is_file():
        raise StageError(f"{LICENSE_DIR / NOTICES_NAME} is missing")


# -- main ----------------------------------------------------------------------


def stamp_for(version: str, key: str, entry: dict) -> dict:
    return {
        "version": version,
        "platform": key,
        "asset": entry["asset"],
        "sha256": entry["sha256"],
    }


def already_staged(key: str, dest: Path, stamp: dict) -> bool:
    try:
        current = json.loads((dest / STAMP_NAME).read_text(encoding="utf-8"))
        if current != stamp:
            return False
        check_staged(key, dest)
    except (OSError, ValueError, StageError):
        return False
    return True


def stage(args: argparse.Namespace) -> None:
    pin = json.loads(PIN_PATH.read_text(encoding="utf-8"))
    key = args.platform or host_key()
    entry, version = pin["platforms"][key], pin["version"]
    dest = Path(args.dest).resolve()
    stamp = stamp_for(version, key, entry)

    if not args.force and already_staged(key, dest, stamp):
        copy_notices(dest)
        print(f"Ollama {version} ({key}) is already staged at {dest}")
        return
    if dest.exists() and any(dest.iterdir()) and not (dest / STAMP_NAME).is_file():
        raise StageError(f"{dest} is not empty and was not made by this script")

    dest.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="ollama-download-") as scratch:
        sums = Path(args.sums) if args.sums else Path(scratch) / pin["sums_file"]
        if not args.sums:
            fetch(f"{pin['base_url']}/{pin['sums_file']}", sums)
        archive = Path(args.archive) if args.archive else Path(scratch) / entry["asset"]
        if not args.archive:
            fetch(f"{pin['base_url']}/{entry['asset']}", archive)
        verify(archive, sums, entry)

        # Staged beside the destination and renamed into place, so a failed run
        # leaves the previous staging untouched.
        work = Path(tempfile.mkdtemp(prefix=f"{dest.name}.tmp-", dir=dest.parent))
        try:
            unpack = unpack_zip if entry["asset"].endswith(".zip") else unpack_tar
            unpack(key, archive, work)
            check_staged(key, work)
            copy_notices(work)
            (work / STAMP_NAME).write_text(
                json.dumps(stamp, indent=2) + "\n", encoding="utf-8"
            )
            os.chmod(work, 0o755)
            if dest.exists():
                shutil.rmtree(dest)
            work.rename(dest)
        finally:
            if work.exists():
                shutil.rmtree(work)
    print(f"staged Ollama {version} ({key}) at {dest}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--platform", choices=sorted(LEFT_OUT_DIRS), help="default: this machine")
    parser.add_argument("--dest", default=str(DEFAULT_DEST), help="default: src-tauri/resources/ollama")
    parser.add_argument("--archive", help="use this downloaded archive (still verified)")
    parser.add_argument("--sums", help="use this copy of upstream's sha256sum.txt")
    parser.add_argument("--force", action="store_true", help="stage again even if up to date")
    args = parser.parse_args()
    if sys.version_info < (3, 12):
        print("error: Python 3.12 or newer is needed", file=sys.stderr)
        return 1
    try:
        stage(args)
    except (StageError, OSError, tarfile.TarError, zipfile.BadZipFile) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
