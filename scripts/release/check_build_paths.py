#!/usr/bin/env python3
"""Check that built Linux packages carry no build-machine path.

items.id=999. scripts/release/path_remap.py rewrites what rustc records; this
reads what was actually built. It reads BYTES (ASCII and UTF-16LE), not
`strings`, in file contents, file names and symlink targets.

Two sets of needles:

  * every file: this machine's own folders (the repository, HOME, CARGO_HOME,
    RUSTUP_HOME, and CARGO_TARGET_DIR, RUNNER_TEMP and GITHUB_WORKSPACE when
    set). A match must not be followed by a letter, digit, "_", "-" or ".", so
    HOME=/root does not match /rootfs.
  * only what QR builds (the app binary and the Privacy Filter ggml libraries,
    every copy): any /home/, /root/, /__w/ or /github/home. Upstream binaries
    (CEF, Ollama, system libraries) carry such strings of their own, so this
    set is not applied to them.

What is read: each package file as it is (an .rpm's header is not compressed),
each package unpacked (a .deb's control archive too), the built app binary, the
ggml libraries in --pf-lib-dir, and the built frontend (the binary embeds it
compressed, so reading the binary cannot see it).

ONE EXCEPTION, printed every time it is used: in an AppImage, the symlink
.DirIcon at the top, which the bundler points at the build folder (items.id=654).

The app binary must also hold /build/cargo/registry/src/: a positive sign that
the remapping was on. It fails closed: a missing binary, library, frontend or
package, or an unusable needle, fails.

--mutation builds a two-crate scratch project with the real compiler, without
and then with the remapping, and requires the first to be caught and the second
to pass.

Needs bsdtar (and, for --mutation, cargo). The unpacked trees are left in the
work directory.

Run (after a release build, in the environment it was built in):
    python3 scripts/release/check_build_paths.py --work-dir <new or empty dir> \\
        --pf-lib-dir <dir> <package>...
    python3 scripts/release/check_build_paths.py --work-dir <dir> --self-test
    python3 scripts/release/check_build_paths.py --work-dir <dir> --mutation
"""

from __future__ import annotations

import argparse
import importlib.util
import io
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


path_remap = _load("qr_path_remap", Path(__file__).resolve().with_name("path_remap.py"))
cef = _load("qr_cef_check_package", REPO / "scripts/cef/check_package.py")

APP = cef.BINARY
BACKENDS = f"usr/lib/{cef.PRODUCT}/ggml-backends"
FLAT = cef.APPIMAGE_FLAT
# The ggml files as the privacy-filter build leaves them.
PF_SHIPPED = ("ggml/src/libggml-base.so.0", "ggml/src/libggml.so.0", "bin/libggml-cpu-*.so")
GENERIC = ("/home/", "/root/", "/__w/", "/github/home")
MARKER = f"{path_remap.TO_CARGO}/registry/src/".encode()
EXCEPTED_LINK = ".DirIcon"
# What continues a folder name, so that the match is of another folder.
NAME_BYTE = frozenset(b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_-.")
SHOWN = 3


class Needle:
    def __init__(self, label: str, text: str):
        self.label = f"{label} {text}"
        # A needle that ends in "/" already ends at a folder boundary.
        self.bounded = not text.endswith("/")
        self.forms = ((text.encode(), 1), (text.encode("utf-16-le"), 2))


def own_needles(environ: dict[str, str], repo: Path = REPO) -> list[Needle]:
    found = {folder: name for name, folder, _ in path_remap.prefixes(environ, repo)}
    for name in ("CARGO_TARGET_DIR", "RUNNER_TEMP", "GITHUB_WORKSPACE"):
        value = environ.get(name)
        if not value:
            continue
        folder = os.path.normpath(value)
        if not os.path.isabs(folder) or folder == os.path.sep:
            raise path_remap.Refused(f"{name} is not a usable folder: {value!r}")
        found.setdefault(folder, name)
    return [Needle(name, folder) for folder, name in sorted(found.items())]


def generic_needles() -> list[Needle]:
    return [Needle("any", text) for text in GENERIC]


def matches(data: bytes, needle: Needle) -> list[bytes]:
    """The text around each match."""
    found = []
    for form, width in needle.forms:
        start = data.find(form)
        while start != -1:
            after = data[start + len(form) : start + len(form) + width]
            continues = (
                needle.bounded
                and len(after) == width
                and after[0] in NAME_BYTE
                and not any(after[1:])
            )
            if not continues:
                around = data[start : start + 160 * width : width]
                found.append(re.match(rb"[\x20-\x7e]*", around).group(0))
            start = data.find(form, start + 1)
    return found


class Report:
    def __init__(self) -> None:
        self.problems: list[str] = []
        self.exceptions: list[str] = []
        self.files = 0

    def scan(self, where: str, data: bytes, needles: list[Needle]) -> None:
        for needle in needles:
            found = matches(data, needle)
            if not found:
                continue
            some = sorted({text.decode("ascii") for text in found})[:SHOWN]
            self.problems.append(f"{where}: {len(found)} x {needle.label}: {some}")


def is_qr_built(relative: str, ggml_names: set[str]) -> bool:
    """The app binary, the ggml libraries and their flat copies in an AppImage.
    Ollama's own ggml libraries are upstream's, and are in neither place."""
    if relative == APP or relative.startswith(f"{BACKENDS}/"):
        return True
    parent, _, name = relative.rpartition("/")
    return parent == FLAT and name in ggml_names


def tree_files(tree: Path):
    """(relative path, path) for everything in the tree; links not followed."""
    for folder, folders, files in os.walk(tree, onerror=_raise):
        for name in sorted(folders) + sorted(files):
            path = Path(folder) / name
            yield path.relative_to(tree).as_posix(), path


def _raise(error: OSError):
    raise error


def scan_tree(
    report: Report, tree: Path, shown: str, kind: str, own: list[Needle], strict: list[Needle]
) -> None:
    ggml_names = set()
    if (tree / BACKENDS).is_dir():
        ggml_names = {p.name for p in (tree / BACKENDS).iterdir()}
    for relative, path in tree_files(tree):
        where = f"{shown}:{relative}"
        needles = own + strict if is_qr_built(relative, ggml_names) else own
        report.scan(f"{where} (name)", os.fsencode(f"/{relative}"), own)
        if path.is_symlink():
            target = os.readlink(path)
            if kind == "appimage" and relative == EXCEPTED_LINK:
                report.exceptions.append(f"{where} -> {target} (symlink, allowed by name)")
                continue
            report.scan(f"{where} (symlink)", os.fsencode(target), needles)
        elif path.is_file():
            report.files += 1
            report.scan(where, path.read_bytes(), needles)


def scan_unpacked_package(
    report: Report, tree: Path, shown: str, kind: str, own: list[Needle], strict: list[Needle]
) -> None:
    scan_tree(report, tree, shown, kind, own, strict)
    binary = tree / APP
    if not binary.is_file():
        report.problems.append(f"{shown}: no {APP}")
    elif MARKER not in binary.read_bytes():
        report.problems.append(f"{shown}:{APP}: no {MARKER.decode()}, so it was not remapped")
    backends = tree / BACKENDS
    if not backends.is_dir() or not any(backends.iterdir()):
        report.problems.append(f"{shown}: nothing in {BACKENDS}")


def scan_package(
    report: Report, package: Path, work: Path, own: list[Needle], strict: list[Needle]
) -> None:
    kind = cef.kind_of(package)
    into = Path(tempfile.mkdtemp(prefix=f"{kind}-", dir=work))
    report.scan(f"{package.name} (the package file)", package.read_bytes(), own)
    report.scan(f"{package.name} (its name)", os.fsencode(package.name), own)
    cef.unpack(package, into)
    scan_unpacked_package(report, into / "tree", package.name, kind, own, strict)
    if kind == "deb":
        controls = sorted((into / "outer").glob("control.tar*"))
        if len(controls) != 1:
            report.problems.append(f"{package.name}: expected one control archive")
            return
        control = into / "control"
        control.mkdir()
        subprocess.run(["bsdtar", "-xf", str(controls[0]), "-C", str(control)], check=True)
        scan_tree(report, control, f"{package.name} control", kind, own, strict)


def scan_build(
    report: Report,
    binary: Path,
    pf_lib_dir: Path,
    dist: Path,
    own: list[Needle],
    strict: list[Needle],
) -> None:
    if binary.is_file():
        data = binary.read_bytes()
        report.files += 1
        report.scan(str(binary), data, own + strict)
        if MARKER not in data:
            report.problems.append(f"{binary}: no {MARKER.decode()}, so it was not remapped")
    else:
        report.problems.append(f"no app binary at {binary}")
    for pattern in PF_SHIPPED:
        found = sorted(pf_lib_dir.glob(pattern))
        if not found:
            report.problems.append(f"no {pattern} under {pf_lib_dir}")
        for library in found:
            report.files += 1
            report.scan(str(library), library.read_bytes(), own + strict)
    if (dist / "index.html").is_file():
        scan_tree(report, dist, str(dist), "dist", own, [])
    else:
        report.problems.append(f"no built frontend at {dist}")


def finish(report: Report) -> int:
    if report.files == 0:
        report.problems.append("no file was read")
    for exception in report.exceptions:
        print(f"EXCEPTION: {exception}")
    for problem in report.problems:
        print(f"PROBLEM: {problem}")
    print(f"files read: {report.files}; problems: {len(report.problems)}")
    print("FAIL" if report.problems else "PASS")
    return 1 if report.problems else 0


# -- mutation ----------------------------------------------------------------


def scratch_build(root: Path, flags: str | None) -> bytes:
    """A binary with a dependency whose panic location is an absolute path."""
    environ = {k: v for k, v in os.environ.items() if k not in path_remap.ALREADY}
    environ["CARGO_TARGET_DIR"] = str(root / ("remapped" if flags else "plain"))
    if flags:
        environ["RUSTFLAGS"] = flags
    pinned = re.search(r'channel\s*=\s*"([^"]+)"', (REPO / "rust-toolchain.toml").read_text())
    environ["RUSTUP_TOOLCHAIN"] = pinned.group(1)
    subprocess.run(
        ["cargo", "build", "--release", "--offline", "--quiet"],
        cwd=root / "app",
        env=environ,
        check=True,
    )
    return (Path(environ["CARGO_TARGET_DIR"]) / "release/app").read_bytes()


def mutation() -> int:
    """Under HOME, which the remapping covers; removed afterwards."""
    environ = dict(os.environ)
    # The job's own flags when they are set, so that those are what is tried.
    flags = environ.pop("RUSTFLAGS", None) or path_remap.rustflags(environ)
    root = Path(tempfile.mkdtemp(prefix=".qr-path-remap-", dir=environ["HOME"]))
    try:
        for name, manifest, source, code in (
            ("dep", "", "lib.rs",
             "#[inline(never)]\npub fn first(v: &[u8]) -> u8 { v.first().copied().expect(\"empty\") }\n"),
            ("app", '[dependencies]\ndep = { path = "../dep" }\n[workspace]\n', "main.rs",
             "fn main() { let v: Vec<u8> = std::env::args().map(|a| a.len() as u8).collect();\n"
             "    println!(\"{}\", dep::first(&v)); }\n"),
        ):  # fmt: skip
            (root / name / "src").mkdir(parents=True)
            (root / name / "Cargo.toml").write_text(
                f'[package]\nname = "{name}"\nversion = "0.0.0"\nedition = "2021"\n{manifest}'
            )
            (root / name / "src" / source).write_text(code)
        needle = Needle("scratch", str(root))
        plain = matches(scratch_build(root, None), needle)
        remapped_binary = scratch_build(root, flags)
        left = [m for n in own_needles(environ) for m in matches(remapped_binary, n)]
        remapped = f"{path_remap.TO_HOME}/{root.name}".encode() in remapped_binary
    finally:
        shutil.rmtree(root)
    failures = 0
    for label, ok in (
        (f"without the remapping the check finds the folder ({len(plain)} x)", bool(plain)),
        (f"with it nothing of this machine is left ({len(left)} x)", not left),
        ("and the location was rewritten, not dropped", remapped),
    ):
        failures += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {label}")
    print(f"mutation: {failures} failure(s)")
    return 1 if failures else 0


# -- self-test ---------------------------------------------------------------


def _ar(path: Path, members: list[tuple[str, bytes]]) -> None:
    with path.open("wb") as out:
        out.write(b"!<arch>\n")
        for name, data in members:
            header = f"{name:<16}{0:<12}{0:<6}{0:<6}{'100644':<8}{len(data):<10}`\n"
            out.write(header.encode() + data + b"\n" * (len(data) % 2))


def _tar(files: dict[str, bytes]) -> bytes:
    out = io.BytesIO()
    with tarfile.open(fileobj=out, mode="w:xz") as archive:
        for name, data in files.items():
            info = tarfile.TarInfo(name)
            info.size = len(data)
            archive.addfile(info, io.BytesIO(data))
    return out.getvalue()


def self_test(work: Path, require_bsdtar: bool) -> int:
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    environ = {"HOME": "/bh/user", "CARGO_HOME": "/bc/cargo", "RUNNER_TEMP": "/bt/_temp"}
    own = own_needles(environ, Path("/bw/repo"))
    strict = generic_needles()
    flat_name = "libggml.so.0"
    good = {
        APP: MARKER + b"serde-1/src/lib.rs\0",
        f"{BACKENDS}/{flat_name}": b"ggml",
        f"{FLAT}/{flat_name}": b"ggml",
        f"{FLAT}/libcef.so": b"/home/cid/ https://example.org/home/\0",
        f"usr/lib/{cef.PRODUCT}/ollama/lib/libggml.so.0": b"/home/runner/work\0",
    }
    failures = 0
    count = 0

    def tree(changes: dict[str, bytes]) -> Path:
        nonlocal count
        count += 1
        base = root / f"tree-{count}"
        for relative, data in {**good, **changes}.items():
            (base / relative).parent.mkdir(parents=True, exist_ok=True)
            (base / relative).write_bytes(data)
        return base

    def expect(label: str, report: Report, wanted: str | None) -> None:
        nonlocal failures
        problems = report.problems
        ok = not problems if wanted is None else any(wanted in p for p in problems)
        failures += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {problems}"))

    def run(base: Path, kind: str = "deb") -> Report:
        report = Report()
        scan_unpacked_package(report, base, "p", kind, own, strict)
        return report

    expect("a clean tree passes, upstream /home/ strings and all", run(tree({})), None)
    for needle in ("/bw/repo", "/bh/user", "/bc/cargo", "/bh/user/.rustup", "/bt/_temp"):
        expect(f"{needle} in an upstream file fails",
               run(tree({f"{FLAT}/libcef.so": f"x{needle}/y".encode()})), needle)  # fmt: skip
    for relative in (APP, f"{BACKENDS}/{flat_name}", f"{FLAT}/{flat_name}"):
        for generic in GENERIC:
            data = good[relative] + f"{generic.rstrip('/')}/other/x".encode()
            expect(f"{generic} in {relative} fails", run(tree({relative: data})), f"any {generic}")
    expect("UTF-16 is read",
           run(tree({"usr/share/a": "/bh/user/x".encode("utf-16-le")})), "/bh/user")  # fmt: skip
    expect("a folder followed by nothing fails", run(tree({"usr/share/a": b"/bh/user"})), "/bh/user")
    expect("a longer folder name passes",
           run(tree({"usr/share/a": b"/bh/username /bc/cargo-x /bw/repo.git"})), None)  # fmt: skip
    expect("a file name holding a needle fails", run(tree({"usr/bh/user/a": b""})), "(name)")

    linked = tree({})
    (linked / "usr/share").mkdir(parents=True, exist_ok=True)
    (linked / "usr/share/icon").symlink_to("/bw/repo/icon.png")
    expect("a symlink target fails", run(linked, "appimage"), "(symlink)")

    icon = tree({})
    (icon / EXCEPTED_LINK).symlink_to("/bw/repo/icon.png")
    report = run(icon, "appimage")
    expect("an AppImage's .DirIcon link is allowed", report, None)
    failures += len(report.exceptions) != 1
    print(f"{'ok  ' if len(report.exceptions) == 1 else 'FAIL'} and printed as an exception")
    expect("the same link in a .deb fails", run(icon, "deb"), "(symlink)")
    nested = tree({})
    (nested / "usr/.DirIcon").symlink_to("/bw/repo/icon.png")
    expect(".DirIcon elsewhere fails", run(nested, "appimage"), "(symlink)")
    filed = tree({EXCEPTED_LINK: b"/bw/repo/icon.png"})
    expect(".DirIcon as a file fails", run(filed, "appimage"), "/bw/repo")

    expect("a binary that was not remapped fails", run(tree({APP: b"x"})), "was not remapped")
    bare = tree({})
    (bare / APP).unlink()
    expect("a missing binary fails", run(bare), f"no {APP}")
    empty = tree({})
    (empty / BACKENDS / flat_name).unlink()
    expect("no ggml library fails", run(empty), "nothing in")

    pf = root / "pf"
    for name in ("ggml/src/libggml-base.so.0", "ggml/src/libggml.so.0", "bin/libggml-cpu-x.so"):
        (pf / name).parent.mkdir(parents=True, exist_ok=True)
        (pf / name).write_bytes(b"ggml")
    (root / "dist").mkdir()
    (root / "dist/index.html").write_text("<html>")
    binary = root / "binary"
    binary.write_bytes(MARKER)

    def build(**other: Path) -> Report:
        report = Report()
        paths = {"binary": binary, "pf_lib_dir": pf, "dist": root / "dist", **other}
        scan_build(report, own=own, strict=strict, **paths)
        return report

    expect("a clean build passes", build(), None)
    expect("no built binary fails", build(binary=root / "none"), "no app binary")
    expect("no ggml build fails", build(pf_lib_dir=root / "none"), "under")
    expect("no frontend fails", build(dist=root / "none"), "no built frontend")
    (root / "dist/app.js").write_text("//# /bw/repo/frontend")
    expect("a path in the frontend fails", build(), "app.js")

    for bad in ({"HOME": "/"}, {**environ, "RUNNER_TEMP": "/"}, {**environ, "RUNNER_TEMP": "t"}):
        try:
            own_needles(bad, Path("/bw/repo"))
            refused = False
        except path_remap.Refused:
            refused = True
        failures += not refused
        print(f"{'ok  ' if refused else 'FAIL'} an unusable folder is refused: {bad}")

    nothing = Report()
    with open(os.devnull, "w") as quiet:
        previous, sys.stdout = sys.stdout, quiet
        try:
            status = finish(nothing)
        finally:
            sys.stdout = previous
    failures += status != 1
    print(f"{'ok  ' if status == 1 else 'FAIL'} reading no file fails")

    if shutil.which("bsdtar"):
        for label, control, wanted in (
            ("a real .deb passes", b"Package: x\n", None),
            ("a path in a .deb's control archive fails", b"/bw/repo/x\n", " control:"),
        ):
            package = root / f"{count}-{len(control)}.deb"
            _ar(package, [
                ("debian-binary", b"2.0\n"),
                ("control.tar.xz", _tar({"control": control})),
                ("data.tar.xz", _tar(good)),
            ])  # fmt: skip
            report = Report()
            scan_package(report, package, root, own, strict)
            expect(label, report, wanted)
    else:
        failures += require_bsdtar
        print(f"{'FAIL' if require_bsdtar else 'SKIP'} the real .deb cases: no bsdtar")

    print(f"self-test: {failures} failure(s); trees left in {root}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("packages", nargs="*", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path, help="where packages are unpacked")
    target = Path(os.environ.get("CARGO_TARGET_DIR") or REPO / "src-tauri/target")
    parser.add_argument("--app-binary", type=Path, default=target / "release/quietrabbit")
    parser.add_argument("--pf-lib-dir", type=Path)
    parser.add_argument("--dist", type=Path, default=REPO / "frontend/dist")
    parser.add_argument("--no-packages", action="store_true", help="a local build, not bundled")
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--require-bsdtar", action="store_true", help="for --self-test")
    parser.add_argument("--mutation", action="store_true")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work, args.require_bsdtar)
    if args.mutation:
        return mutation()
    if bool(args.packages) == args.no_packages:
        parser.error("give the packages, or --no-packages")
    if not args.pf_lib_dir:
        parser.error("--pf-lib-dir is needed")

    try:
        own = own_needles(dict(os.environ))
    except path_remap.Refused as why:
        print(f"error: {why}", file=sys.stderr)
        return 1
    strict = generic_needles()
    for needle in own:
        print(f"needle, every file: {needle.label}")
    print(f"needles, files QR builds: {', '.join(GENERIC)}")

    report = Report()
    scan_build(report, args.app_binary, args.pf_lib_dir, args.dist, own, strict)
    for package in args.packages:
        scan_package(report, package.resolve(), work, own, strict)
    return finish(report)


if __name__ == "__main__":
    sys.exit(main())
