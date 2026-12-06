#!/usr/bin/env python3
"""Check the CEF in built Linux packages (.deb, .rpm, .AppImage).

items.id=996, decisions.id=981. `ldd` alone is not enough: CEF reads
icudtl.dat, the V8 snapshot, the paks and locales/ from the directory of the
libcef.so that was loaded, so a package whose binary resolves a libcef.so with
nothing beside it passes `ldd` and cannot work.

For each package this unpacks it into a new directory, runs `ldd` on the
unpacked binary with an empty environment and the local build and CEF folders
hidden, and checks that:

  * every library resolves, and libcef.so resolves inside the unpacked tree;
  * the directory of THAT libcef.so holds every data file and every locale;
  * the shipped files are where the format puts them, with the contents of the
    release stage (src-tauri/resources/cef/), and the libraries are stripped;
  * the package carries no chrome-sandbox.

The CEF subprocess helper (usr/bin/qr-cef-helper, items.id=1010) is checked the
same way, and nothing it loads may be WebKitGTK or GTK: the helper exists so
that CEF's children do not load them.

An AppImage is checked twice. Its AppRun puts the package's own library
folders first on LD_LIBRARY_PATH, which beats the binary's RUNPATH, so what
`ldd` finds with an empty environment is not what loads when it is started.

Nothing from the package is launched. An AppImage is unpacked by its own
runtime (--appimage-extract), which does not start the application.

Packages built on a development machine prove file layout only, not that they
run elsewhere or that their declared dependencies are right.

Needs Linux, bwrap, bsdtar, readelf and ldd. The unpacked trees are left in the
work directory.

Run (after a release build):
    python3 scripts/cef/check_package.py --work-dir <new or empty dir> <package>...
    python3 scripts/cef/check_package.py --work-dir <dir> --self-test
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
PRODUCT = "Quiet Rabbit"
BINARY = "usr/bin/quietrabbit"
HELPER = "usr/bin/qr-cef-helper"
HELPER_MUST_NOT_LOAD = re.compile(r"lib(webkit2?gtk|javascriptcoregtk|gtk-|gdk-\d)")
RESOURCE_CEF = f"usr/lib/{PRODUCT}/cef"
APPIMAGE_FLAT = "usr/lib"

# Written out here, not read from cef_stage.rs: this is the check on it.
LIBRARIES = ("libcef.so", "libvk_swiftshader.so", "libvulkan.so.1")
DATA = (
    "vk_swiftshader_icd.json",
    "v8_context_snapshot.bin",
    "icudtl.dat",
    "resources.pak",
    "chrome_100_percent.pak",
    "chrome_200_percent.pak",
    "CREDITS.html",
)
REQUIRED_LOCALE = "locales/en-US.pak"
MUST_NOT_SHIP = ("chrome-sandbox",)
# The host's in an AppImage (repack_appimage.py removes the same two groups).
APPIMAGE_HOST_LIBRARIES = re.compile(
    r"libwayland-|(?:libnss3|libnssutil3|libsmime3|libnspr4|libplc4|libplds4)\.so(?:\.|$)"
)
# The folders the AppImage's AppRun puts on LD_LIBRARY_PATH, in its order
# (read from the strings of the AppRun binary the bundler downloads).
APPRUN_LIBRARY_DIRS = (
    "usr/lib/", "usr/lib/i386-linux-gnu/", "usr/lib/x86_64-linux-gnu/", "usr/lib32/",
    "usr/lib64/", "lib/", "lib/i386-linux-gnu/", "lib/x86_64-linux-gnu/", "lib32/", "lib64/",
)  # fmt: skip


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while chunk := handle.read(1 << 20):
            digest.update(chunk)
    return digest.hexdigest()


def stage_manifest(stage: Path) -> dict[str, str]:
    """relative path -> sha256 for everything in the release stage."""
    files = {
        str(p.relative_to(stage)): sha256(p) for p in sorted(stage.rglob("*")) if p.is_file()
    }
    expected = set(LIBRARIES) | set(DATA) | {REQUIRED_LOCALE}
    problems = sorted(expected - set(files))
    problems += sorted(
        f for f in files if f not in expected and not re.fullmatch(r"locales/[^/]+\.pak", f)
    )
    if problems:
        raise SystemExit(f"the stage {stage} is not the approved file set: {problems}")
    return files


def hidden_dirs(extra: list[str]) -> list[Path]:
    """Where a libcef.so or its data could come from outside the package, plus
    `extra`, less any folder inside another. Hiding the inner one would
    recreate it in the emptied outer one, and the proof that every hidden folder
    is empty would then fail. Hiding the outer one hides both. The ggml check
    uses this too (items.id=998)."""
    home = Path.home()
    candidates = [
        REPO,  # target/ (cargo's CEF copies) and resources/cef/
        home / ".local/share/cef",
        home / ".cache/qr-985",  # items.id=985 scratch copy with CEF added
        home / "privacy-filter.cpp",
        *(Path(p) for p in (os.environ.get("CEF_PATH"), os.environ.get("CARGO_TARGET_DIR")) if p),
        *(Path(p) for p in extra),
    ]
    found = list(dict.fromkeys(p.resolve() for p in candidates if p.is_dir()))
    return [d for d in found if not any(d != o and d.is_relative_to(o) for o in found)]


def isolated_ldd(binary: Path, hidden: list[Path], library_path: str | None = None) -> str:
    command = ["bwrap", "--dev-bind", "/", "/"]
    for directory in hidden:
        command += ["--tmpfs", str(directory)]
    # An empty environment, so no LD_LIBRARY_PATH unless one is passed. The
    # leading test proves each hidden directory is empty in here.
    script = 'for d in "$@"; do [ -z "$(ls -A "$d")" ] || exit 97; done; exec /usr/bin/ldd "$0"'
    command += ["--chdir", "/", "--", "/usr/bin/env", "-i"]
    if library_path is not None:
        command.append(f"LD_LIBRARY_PATH={library_path}")
    command += ["/bin/sh", "-c", script, str(binary)]
    command += [str(d) for d in hidden]
    result = subprocess.run(command, capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(f"isolated ldd failed ({result.returncode}): {result.stderr.strip()}")
    return result.stdout


def parse_ldd(output: str) -> tuple[dict[str, str], list[str]]:
    resolved: dict[str, str] = {}
    missing: list[str] = []
    for line in output.splitlines():
        match = re.match(r"\s*(\S+) => (.*?)(?: \(0x[0-9a-f]+\))?\s*$", line)
        if not match:
            continue
        name, target = match.groups()
        if target == "not found":
            missing.append(name)
        else:
            resolved[name] = target
    return resolved, missing


def unstripped_sections(library: Path) -> list[str]:
    output = subprocess.run(
        ["readelf", "-SW", str(library)], capture_output=True, text=True, check=True
    ).stdout
    return sorted(set(re.findall(r"\s(\.debug_\w+|\.symtab)\s", output)))


def runpath(binary: Path) -> str:
    output = subprocess.run(
        ["readelf", "-d", str(binary)], capture_output=True, text=True, check=True
    ).stdout
    match = re.search(r"\((?:RUNPATH|RPATH)\).*\[(.*)\]", output)
    return match.group(1) if match else ""


def inside(path: Path, tree: Path) -> bool:
    return path.resolve().is_relative_to(tree.resolve())


def check_loaded_libcef(
    tree: Path, resolved: dict[str, str], manifest: dict[str, str]
) -> tuple[list[str], Path | None]:
    """The check that `ldd` alone does not make."""
    target = resolved.get("libcef.so")
    if target is None:
        return ["libcef.so did not resolve"], None
    # Not resolve(): CEF takes the directory of the path it was loaded by.
    loaded = Path(os.path.normpath(target))
    if not inside(loaded, tree):
        return [f"libcef.so resolved outside the package: {loaded}"], loaded
    problems = []
    for relative in manifest:
        if relative in LIBRARIES or relative == "CREDITS.html":
            continue
        beside = loaded.parent / relative
        if not beside.is_file():
            problems.append(f"not beside the loaded libcef.so: {relative}")
        elif not inside(beside, tree):
            problems.append(f"beside the loaded libcef.so but outside the package: {relative}")
        elif sha256(beside) != manifest[relative]:
            problems.append(f"beside the loaded libcef.so with other contents: {relative}")
    return summarise(problems), loaded


def summarise(problems: list[str], limit: int = 12) -> list[str]:
    if len(problems) <= limit:
        return problems
    return problems[:limit] + [f"... and {len(problems) - limit} more"]


def check_layout(
    tree: Path, directory: str, manifest: dict[str, str], patched_ok: bool
) -> tuple[list[str], list[str]]:
    """Every staged file at `directory`. For an AppImage the packaging tool may
    rewrite a library's RUNPATH, so a changed library is a note there."""
    base = tree / directory
    problems, notes = [], []
    for relative, digest in manifest.items():
        path = base / relative
        if not path.is_file():
            problems.append(f"missing: {directory}/{relative}")
        elif sha256(path) != digest:
            if patched_ok and relative in LIBRARIES:
                notes.append(f"changed by packaging: {directory}/{relative}")
            else:
                problems.append(f"contents differ from the stage: {directory}/{relative}")
    # usr/lib/ in an AppImage holds other libraries too; cef/ holds nothing else.
    if directory == RESOURCE_CEF and base.is_dir():
        present = {str(p.relative_to(base)) for p in base.rglob("*") if not p.is_dir()}
        problems += [f"not in the stage: {directory}/{r}" for r in sorted(present - set(manifest))]
    elif (base / "locales").is_dir():
        present = {f"locales/{p.name}" for p in (base / "locales").iterdir()}
        problems += [f"not in the stage: {directory}/{r}" for r in sorted(present - set(manifest))]
    for library in LIBRARIES:
        if (base / library).is_file():
            sections = unstripped_sections(base / library)
            if sections:
                problems.append(f"not stripped: {directory}/{library} ({', '.join(sections[:4])})")
    return summarise(problems), notes


def unpack(package: Path, into: Path) -> None:
    if package.suffix in (".deb", ".rpm"):
        if package.suffix == ".deb":
            outer = into / "outer"
            tree = into / "tree"
            outer.mkdir()
            tree.mkdir()
            subprocess.run(["bsdtar", "-xf", str(package), "-C", str(outer)], check=True)
            data = next(outer.glob("data.tar*"))
            subprocess.run(["bsdtar", "-xf", str(data), "-C", str(tree)], check=True)
        else:
            (into / "tree").mkdir()
            subprocess.run(["bsdtar", "-xf", str(package), "-C", str(into / "tree")], check=True)
        return
    # AppImage: a copy, so the build output is not made executable or touched.
    copy = into / "package.AppImage"
    shutil.copyfile(package, copy)
    copy.chmod(0o755)
    subprocess.run(
        [str(copy), "--appimage-extract"], cwd=into, check=True, stdout=subprocess.DEVNULL
    )
    (into / "squashfs-root").rename(into / "tree")


def tree_bytes(tree: Path) -> int:
    return sum(p.lstat().st_size for p in tree.rglob("*") if not p.is_dir())


def check_helper(
    tree: Path, kind: str, manifest: dict[str, str], hidden: list[Path]
) -> tuple[list[str], list[str]]:
    helper = tree / HELPER
    if not helper.is_file():
        return [f"no {HELPER}"], []
    problems = [] if os.access(helper, os.X_OK) else [f"{HELPER} is not executable"]
    paths: list[tuple[str, str | None]] = [("helper", None)]
    if kind == "appimage":
        paths.append(("helper, AppRun library path",
                      ":".join(f"{tree}/{d}" for d in APPRUN_LIBRARY_DIRS)))  # fmt: skip
    for label, library_path in paths:
        resolved, missing = parse_ldd(isolated_ldd(helper, hidden, library_path))
        if missing:
            problems.append(f"{label}: not found: {', '.join(missing)}")
        found, _ = check_loaded_libcef(tree, resolved, manifest)
        problems += [f"{label}: {p}" for p in found]
        # The whole closure, found or not.
        banned = sorted(n for n in {*resolved, *missing} if HELPER_MUST_NOT_LOAD.match(n))
        if banned:
            problems.append(f"{label} loads what it exists to keep out: {', '.join(banned)}")
    return problems, [f"helper RUNPATH: {runpath(helper)}"]


def check_tree(
    tree: Path, kind: str, manifest: dict[str, str], hidden: list[Path]
) -> tuple[list[str], list[str]]:
    problems: list[str] = []
    notes: list[str] = []
    binary = tree / BINARY
    if not binary.is_file():
        return [f"no {BINARY}"], notes
    for directory in hidden:
        if inside(tree, directory):
            raise SystemExit(f"the work directory is inside a hidden folder: {directory}")

    notes.append(f"RUNPATH: {runpath(binary)}")
    found, said = check_helper(tree, kind, manifest, hidden)
    problems += found
    notes += said
    resolved, missing = parse_ldd(isolated_ldd(binary, hidden))
    if missing:
        problems.append(f"ldd, empty environment: not found: {', '.join(missing)}")
    found, loaded = check_loaded_libcef(tree, resolved, manifest)
    problems += found

    if kind == "appimage":
        apprun = ":".join(f"{tree}/{d}" for d in APPRUN_LIBRARY_DIRS)
        started, gone = parse_ldd(isolated_ldd(binary, hidden, apprun))
        if gone:
            problems.append(f"ldd, AppRun library path: not found: {', '.join(gone)}")
        found, as_started = check_loaded_libcef(tree, started, manifest)
        problems += [f"AppRun library path: {p}" for p in found]
        if as_started is not None and inside(as_started, tree):
            where = as_started.resolve().relative_to(tree.resolve())
            notes.append(f"loaded under AppRun's library path: {where}")

    if kind == "appimage":
        # items.id=1010 (repack_appimage.py): a bundled libwayland breaks the
        # host's Mesa; bundled NSS or NSPR clashes with the host's NSS modules.
        problems += [
            f"must not ship: {p.relative_to(tree)}"
            for p in sorted(tree.rglob("*"))
            if APPIMAGE_HOST_LIBRARIES.match(p.name)
        ]

    expected_dirs = [APPIMAGE_FLAT, RESOURCE_CEF] if kind == "appimage" else [RESOURCE_CEF]
    if loaded is not None and inside(loaded, tree):
        where = str(loaded.parent.resolve().relative_to(tree.resolve()))
        notes.append(f"loaded libcef.so: {where}/libcef.so")
        if where not in expected_dirs:
            problems.append(f"loaded libcef.so is in {where}, expected one of {expected_dirs}")

    # The approved place: flat usr/lib in an AppImage, <resource_dir>/cef in
    # the others. A post-processed AppImage may keep only the resource copy.
    if kind == "appimage":
        layout = APPIMAGE_FLAT if (tree / APPIMAGE_FLAT / "libcef.so").is_file() else RESOURCE_CEF
    else:
        layout = RESOURCE_CEF
    found, changed = check_layout(tree, layout, manifest, kind == "appimage")
    problems += found
    notes += changed

    for name in MUST_NOT_SHIP:
        problems += [f"must not ship: {p.relative_to(tree)}" for p in tree.rglob(name)]

    copies = sorted(str(p.relative_to(tree)) for p in tree.rglob("libcef.so"))
    notes.append(f"libcef.so copies: {copies}")
    if kind != "appimage" and copies != [f"{RESOURCE_CEF}/libcef.so"]:
        problems.append(f"expected exactly one libcef.so, in {RESOURCE_CEF}")
    return problems, notes


def kind_of(package: Path) -> str:
    kinds = {".deb": "deb", ".rpm": "rpm", ".AppImage": "appimage"}
    if package.suffix not in kinds:
        raise SystemExit(f"not a .deb, .rpm or .AppImage: {package}")
    return kinds[package.suffix]


# -- self-test ---------------------------------------------------------------


def self_test(work: Path) -> int:
    """Builds small trees with a real ELF binary and libcef.so, one good and
    several broken, and requires the check to tell them apart."""
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    (root / "src").mkdir()
    (root / "src/cef.c").write_text("int cef_marker(void) { return 1; }\n")
    (root / "src/main.c").write_text("int cef_marker(void); int main(void) { return !cef_marker(); }\n")

    def gcc(*args: str) -> None:
        subprocess.run(["gcc", *args], check=True)

    library = root / "src/libcef.so"
    gcc("-shared", "-fPIC", "-g", "-Wl,-soname,libcef.so", "-o", str(library), str(root / "src/cef.c"))
    stripped = root / "src/stripped.so"
    subprocess.run(["strip", "--strip-unneeded", "-o", str(stripped), str(library)], check=True)

    stage = root / "stage"
    (stage / "locales").mkdir(parents=True)
    for name in LIBRARIES:
        shutil.copyfile(stripped, stage / name)
    for name in (*DATA, REQUIRED_LOCALE, "locales/de.pak"):
        (stage / name).write_text(name)
    manifest = stage_manifest(stage)

    def tree(name: str, rpath: str) -> Path:
        base = root / name
        (base / "usr/bin").mkdir(parents=True)
        shutil.copytree(stage, base / RESOURCE_CEF)
        gcc(
            "-o", str(base / BINARY), str(root / "src/main.c"), str(library),
            "-Wl,--enable-new-dtags", f"-Wl,-rpath,{rpath}",
        )  # fmt: skip
        shutil.copy2(base / BINARY, base / HELPER)
        return base

    installed = f"$ORIGIN/../lib/{PRODUCT}/cef"
    failures = 0

    def expect(
        label: str, base: Path, kind: str, wanted: str | None, also: tuple[Path, ...] = ()
    ) -> None:
        nonlocal failures
        hidden = hidden_dirs([str(root / "src"), *(str(p) for p in also)])
        problems, _ = check_tree(base, kind, manifest, hidden)
        ok = not problems if wanted is None else any(wanted in p for p in problems)
        failures += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {problems}"))

    expect("a good deb tree passes", tree("good", installed), "deb", None)

    # What linuxdeploy does to an AppImage with only the resource layout: a bare
    # copy in usr/lib and the binary's RUNPATH pointed at it. ldd is satisfied.
    bare = tree("bare", "$ORIGIN/../lib")
    shutil.copyfile(stripped, bare / "usr/lib/libcef.so")
    expect("a bare libcef.so in usr/lib fails", bare, "appimage", "not beside the loaded libcef.so")

    flat = tree("flat", "$ORIGIN/../lib")
    shutil.copytree(stage, flat / "usr/lib", dirs_exist_ok=True)
    expect("the flat AppImage layout passes", flat, "appimage", None)
    expect("the flat layout is not a deb layout", flat, "deb", "expected one of")

    # The binary's own RUNPATH finds the complete copy, so ldd with an empty
    # environment is satisfied; AppRun's path puts the bare one first.
    shadow = tree("shadow", installed)
    shutil.copyfile(stripped, shadow / "usr/lib/libcef.so")
    expect("a bare libcef.so that only AppRun's path finds fails", shadow, "appimage",
           "AppRun library path: not beside the loaded libcef.so")  # fmt: skip

    expect("a libcef.so outside the package fails", tree("outside", str(root / "stage")), "deb",
           "resolved outside the package")  # fmt: skip
    expect("a libcef.so only in a hidden folder is not found", tree("leak", str(root / "src")),
           "deb", "not found: libcef.so")  # fmt: skip

    gone = tree("gone", installed)
    (gone / RESOURCE_CEF / "icudtl.dat").rename(gone / "icudtl.moved")
    expect("a missing data file fails", gone, "deb", "icudtl.dat")

    fat = tree("fat", installed)
    shutil.copyfile(library, fat / RESOURCE_CEF / "libvulkan.so.1")
    expect("an unstripped library fails", fat, "deb", "not stripped")

    wayland = tree("wayland", "$ORIGIN/../lib")
    shutil.copytree(stage, wayland / "usr/lib", dirs_exist_ok=True)
    (wayland / "usr/lib/libwayland-client.so.0").write_text("x")
    expect("libwayland in an AppImage fails", wayland, "appimage",
           "must not ship: usr/lib/libwayland-client.so.0")  # fmt: skip

    for name in ("libnss3", "libnssutil3", "libsmime3", "libnspr4", "libplc4", "libplds4"):
        nss = tree(f"nss-{name}", "$ORIGIN/../lib")
        shutil.copytree(stage, nss / "usr/lib", dirs_exist_ok=True)
        (nss / "usr/lib/deep").mkdir()
        (nss / f"usr/lib/deep/{name}.so").write_text("x")
        expect(f"{name} in an AppImage fails", nss, "appimage",
               f"must not ship: usr/lib/deep/{name}.so")  # fmt: skip

    sandbox = tree("sandbox", installed)
    (sandbox / RESOURCE_CEF / "chrome-sandbox").write_text("x")
    expect("chrome-sandbox fails", sandbox, "deb", "must not ship")

    without = tree("no-helper", installed)
    (without / HELPER).unlink()
    expect("a missing helper fails", without, "deb", f"no {HELPER}")

    def helper(base: Path, rpath: str, *libraries: Path) -> None:
        gcc(
            "-o", str(base / HELPER), str(root / "src/main.c"), str(library),
            "-Wl,--no-as-needed", *(str(p) for p in libraries),
            "-Wl,--enable-new-dtags", f"-Wl,-rpath,{rpath}",
        )  # fmt: skip

    lost = tree("lost-helper", installed)
    helper(lost, "$ORIGIN/nowhere")
    expect("a helper that cannot resolve libcef.so fails", lost, "deb",
           "helper: not found: libcef.so")  # fmt: skip

    for name in ("libwebkit2gtk-4.1.so.0", "libjavascriptcoregtk-4.1.so.0", "libgtk-3.so.0",
                 "libgdk-3.so.0"):  # fmt: skip
        stub = root / "src" / name
        (root / "src/stub.c").write_text("int stub(void) { return 0; }\n")
        gcc("-shared", "-fPIC", f"-Wl,-soname,{name}", "-o", str(stub), str(root / "src/stub.c"))
        linked = tree(f"helper-{name}", installed)
        helper(linked, installed, stub)
        expect(f"a helper that needs {name} fails", linked, "deb", "exists to keep out")

    # Hidden folders inside one another: a --hide inside another, or inside the
    # repo, which is always hidden. Whatever the order and repeats, each folder
    # asked for stays hidden and no hidden folder is inside another.
    outer = root / "src"
    inner = outer / "build/preset"
    inner.mkdir(parents=True)
    link = root / "link-to-inner"
    link.symlink_to(inner)
    for label, asked in (
        ("outer first", [outer, inner, outer]),
        ("through a link", [outer, link]),
        ("inner first", [inner, outer]),
        ("inside the repo", [REPO / "scripts", REPO / "scripts/cef"]),
    ):
        got = hidden_dirs([str(p) for p in asked])
        covered = all(any(p.resolve().is_relative_to(h) for h in got) for p in [*asked, REPO])
        # Judged on real paths: a link into a hidden folder is inside it.
        real = [d.resolve() for d in got]
        flat = len(real) == len(set(real)) and not any(
            a != b and a.is_relative_to(b) for a in real for b in real
        )
        failures += not (covered and flat)
        print(f"{'ok  ' if covered and flat else 'FAIL'} hidden folders, {label}: "
              "covered and not nested")  # fmt: skip
    # And ldd still runs, with its proof that every hidden folder is empty.
    expect("a hidden folder inside another does not stop the check",
           tree("nested-hide", installed), "deb", None, (inner, outer, REPO / "scripts"))  # fmt: skip

    # A work directory inside a hidden folder cannot be checked (hiding the
    # folder would hide the package): it must say so, not fail inside ldd.
    blocked = tree("hidden-tree", installed)
    try:
        check_tree(blocked, "deb", manifest, hidden_dirs([str(root), str(outer)]))
        said = "nothing"
    except SystemExit as stop:
        said = str(stop)
    ok = said.startswith("the work directory is inside a hidden folder")
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'} a work directory inside a hidden folder is refused by name"
          + ("" if ok else f": {said}"))  # fmt: skip

    print(f"self-test: {failures} failure(s); trees left in {root}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("packages", nargs="*", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path, help="where packages are unpacked")
    parser.add_argument("--stage", type=Path, default=REPO / "src-tauri/resources/cef")
    parser.add_argument("--hide", action="append", default=[], help="another folder to hide")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    if not args.packages:
        parser.error("no packages given")

    manifest = stage_manifest(args.stage)
    locales = sum(1 for f in manifest if f.startswith("locales/"))
    print(f"stage: {len(manifest)} files, {locales} locales")
    hidden = hidden_dirs(args.hide)
    print(f"hidden during ldd: {json.dumps([str(d) for d in hidden])}")

    failed = False
    for package in args.packages:
        package = package.resolve()
        kind = kind_of(package)
        into = Path(tempfile.mkdtemp(prefix=f"{kind}-", dir=work))
        unpack(package, into)
        tree = into / "tree"
        problems, notes = check_tree(tree, kind, manifest, hidden)
        print(f"\n== {package.name}")
        print(f"   package bytes: {package.stat().st_size}")
        print(f"   unpacked bytes: {tree_bytes(tree)}  (in {tree})")
        for note in notes:
            print(f"   note: {note}")
        for problem in problems:
            print(f"   PROBLEM: {problem}")
        print(f"   {'FAIL' if problems else 'PASS'}")
        failed = failed or bool(problems)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
