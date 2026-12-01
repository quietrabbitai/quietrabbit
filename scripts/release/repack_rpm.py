#!/usr/bin/env python3
"""Rebuilds Tauri's .rpm with rpmbuild so that it owns its directories.

items.id=1002. Tauri's bundler gives the .rpm one directory entry, the resource
root, so removing the package leaves every folder under it behind. Nothing in
Tauri's configuration can add directory entries. This reads Tauri's package,
writes a spec from its header, rebuilds it with a %dir line for every directory
at or under the root, and replaces the file under the same name.

IT FAILS CLOSED, and leaves Tauri's file untouched, when:

1. Tauri's header holds a tag that is neither compared (COMPARED, PER_FILE,
   RELATIONS) nor known to be written by the build tool (GENERATED). A
   scriptlet, trigger, conflict or obsolete is such a tag;
2. a value cannot be carried into a spec: a versioned requirement, a symbolic
   link or special file, an owner other than root, a file flag, an unsafe path;
3. the rebuilt package differs from Tauri's in any compared tag, any
   relationship, or any file's path, mode, digest, size, owner, group, flags,
   link target or language, or holds a tag or entry it should not.

The only additions allowed are the directory entries, rpm's own rpmlib()
requirements, and the two self-provides rpmbuild always writes.

RE-RUN ON EVERY tauri-cli BUMP (the release job runs it on every tag): a new
bundler may write a tag this refuses. Decide what it means before listing it.

WHAT IT DOES NOT SHOW: that the rebuilt package installs, owns its directories
on a real system or leaves nothing behind (items.id=985).

Needs Linux, rpm, rpmbuild, rpm2cpio and cpio. --self-test judges made-up
headers anywhere; --require-rpm adds a real round trip and fails without them.

Run:
    python3 scripts/release/repack_rpm.py --work-dir <new dir> <package.rpm>
    python3 scripts/release/repack_rpm.py --work-dir <dir> --self-test [--require-rpm]
"""

from __future__ import annotations

import argparse
import copy
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ElementTree
from pathlib import Path

ROOT = "/usr/lib/Quiet Rabbit"
TOOLS = ("rpm", "rpmbuild", "rpm2cpio", "cpio")

# One value each; the rebuilt package must have the same, or also lack it.
COMPARED = (
    "Name", "Version", "Release", "Epoch", "Summary", "Description", "License", "Url",
    "Group", "Os", "Arch", "Payloadformat", "Payloadcompressor", "Payloadflags",
    "Filedigestalgo",
)  # fmt: skip
# One value per file. Together with the path these must not change.
PER_FILE = (
    "Filemodes", "Filedigests", "Filesizes", "Fileusername", "Filegroupname", "Fileflags",
    "Filelinktos", "Filelangs", "Filerdevs",
)  # fmt: skip
PATH_TAGS = ("Basenames", "Dirnames", "Dirindexes")
RELATIONS = ("Require", "Provide", "Recommend")
RELATION_TAGS = tuple(f"{r}{part}" for r in RELATIONS for part in ("name", "flags", "version"))
# What a build tool writes about its own work. Not compared.
GENERATED = (
    "Headeri18ntable", "Sha256header", "Sha1header", "Sigmd5", "Sigsize", "Siglongsize",
    "Buildtime", "Buildhost", "Rpmversion", "Cookie", "Optflags", "Platform", "Sourcerpm",
    "Size", "Longsize", "Archivesize", "Payloaddigest", "Payloaddigestalgo",
    "Payloaddigestalt", "Encoding", "Filemtimes", "Filedevices", "Fileinodes",
    "Fileverifyflags", "Longfilesizes",
    # rpmbuild's file classification, which Tauri's bundler does not write.
    "Filecolors", "Fileclass", "Classdict", "Filedependsx", "Filedependsn", "Dependsdict",
)  # fmt: skip
EQUAL = "8"  # RPMSENSE_EQUAL


class Refused(Exception):
    pass


Header = dict[str, list[str]]


def run(command: list[str], **options) -> str:
    try:
        result = subprocess.run(
            command, capture_output=True, text=True, env={**os.environ, "LC_ALL": "C"}, **options
        )
    except OSError as error:
        raise Refused(f"{command[0]} could not be run: {error}") from error
    if result.returncode != 0:
        raise Refused(f"{command[0]} failed ({result.returncode}): {result.stderr.strip()[-600:]}")
    return result.stdout


def parse_xml(text: str) -> Header:
    """`rpm -qp --xml`: every header tag with its values."""
    try:
        root = ElementTree.fromstring(text)
    except ElementTree.ParseError as error:
        raise Refused(f"unreadable header XML: {error}") from error
    header: Header = {}
    for tag in root:
        name = tag.get("name")
        if not name or name in header:
            raise Refused(f"unreadable header XML: tag {name!r}")
        header[name] = [value.text or "" for value in tag]
    if "Name" not in header:
        raise Refused("unreadable header XML: no Name")
    return header


def read_header(package: Path) -> Header:
    return parse_xml(run(["rpm", "-qp", "--xml", str(package)]))


def one(header: Header, tag: str) -> str | None:
    values = header.get(tag)
    if values is None:
        return None
    if len(values) != 1:
        raise Refused(f"{tag} has {len(values)} values")
    return values[0]


def files_of(header: Header) -> dict[str, dict[str, str]]:
    """path -> the PER_FILE values (absent tags read as an empty string)."""
    bases = header.get("Basenames", [])
    dirs = header.get("Dirnames", [])
    indexes = header.get("Dirindexes", [])
    if not bases or len(indexes) != len(bases):
        raise Refused("the file list cannot be read")
    for tag in PER_FILE:
        if tag in header and len(header[tag]) != len(bases):
            raise Refused(f"{tag} does not have one value per file")
    files: dict[str, dict[str, str]] = {}
    for i, base in enumerate(bases):
        path = dirs[int(indexes[i])] + base
        if path in files:
            raise Refused(f"listed twice: {path}")
        files[path] = {tag: header[tag][i] if tag in header else "" for tag in PER_FILE}
    return files


def relations(header: Header, kind: str) -> set[tuple[str, str, str]]:
    """{(name, flags, version)}; rpm's own rpmlib() features are left out."""
    names = header.get(f"{kind}name", [])
    flags = header.get(f"{kind}flags", [])
    versions = header.get(f"{kind}version", [])
    if not len(names) == len(flags) == len(versions):
        raise Refused(f"the {kind} lists differ in length")
    return {
        (n, f, v) for n, f, v in zip(names, flags, versions) if not n.startswith("rpmlib(")
    }


def is_dir(entry: dict[str, str]) -> bool:
    return stat.S_ISDIR(int(entry["Filemodes"]))


def check_original(header: Header) -> None:
    """Refuses what cannot be carried into a spec."""
    known = set(COMPARED) | set(PER_FILE) | set(PATH_TAGS) | set(RELATION_TAGS) | set(GENERATED)
    unknown = sorted(set(header) - known)
    if unknown:
        raise Refused(f"Tauri's header has tags this does not carry over: {', '.join(unknown)}")
    for tag in ("Name", "Version", "Release", "Summary", "Description", "License", "Arch"):
        value = one(header, tag)
        if not value or value == "(none)":
            raise Refused(f"{tag} is empty")
    for tag in COMPARED:
        value = one(header, tag) or ""
        if "%" in value or (tag != "Description" and "\n" in value):
            raise Refused(f"{tag} cannot be written into a spec: {value!r}")
    if (one(header, "Payloadcompressor"), one(header, "Payloadflags")) != ("gzip", "6"):
        raise Refused("the payload is not gzip level 6, which is what the rebuild writes")
    for kind in ("Require", "Recommend"):
        for name, flags, version in sorted(relations(header, kind)):
            if flags != "0" or version:
                raise Refused(f"a versioned or flagged {kind}: {name} {flags} {version}")
            if any(c in name for c in "%\n"):
                raise Refused(f"a {kind} that cannot be written into a spec: {name!r}")
    for name, flags, version in sorted(relations(header, "Provide")):
        if flags != EQUAL or not version or any(c in name + version for c in "% \n"):
            raise Refused(f"a Provide this does not carry over: {name} {flags} {version}")
    for path, entry in files_of(header).items():
        if any(c in path for c in '%"*?[]{}\\\n') or os.path.normpath(path) != path:
            raise Refused(f"a path that cannot be written into a spec: {path!r}")
        mode = int(entry["Filemodes"])
        if not (stat.S_ISREG(mode) or stat.S_ISDIR(mode)) or entry["Filelinktos"]:
            raise Refused(f"not a regular file or directory: {path}")
        if (entry["Fileusername"], entry["Filegroupname"]) != ("root", "root"):
            raise Refused(f"not owned by root: {path}")
        if entry["Fileflags"] not in ("", "0") or entry["Filelangs"]:
            raise Refused(f"a file flag or language: {path}")
        if mode & (stat.S_ISUID | stat.S_ISGID):
            raise Refused(f"setuid or setgid: {path}")


def owned_directories(files: dict[str, dict[str, str]], root: str = ROOT) -> list[str]:
    """The root and every directory between it and a packaged entry. Nothing
    above it: /usr/bin and the icon and desktop folders belong to the system."""
    found = set()
    for path, entry in files.items():
        current = path if is_dir(entry) else os.path.dirname(path)
        while current == root or current.startswith(root + "/"):
            found.add(current)
            current = os.path.dirname(current)
    if root not in found:
        raise Refused(f"nothing is packaged under {root}")
    return sorted(found)


def write_spec(header: Header, payload: Path, root: str = ROOT) -> str:
    files = files_of(header)
    directories = owned_directories(files, root)
    lines = [
        # The payload goes in as it is: no stripping, byte-compiling or links.
        "%global __os_install_post %{nil}",
        "%global debug_package %{nil}",
        "%global _build_id_links none",
        "AutoReqProv: no",
    ]
    for tag in ("Name", "Version", "Release", "Epoch", "Summary", "License", "Group", "Url"):
        value = one(header, tag)
        if value is not None and value != "(none)":
            lines.append(f"{'URL' if tag == 'Url' else tag}: {value}")
    lines += [f"Requires: {name}" for name, _, _ in sorted(relations(header, "Require"))]
    lines += [f"Recommends: {name}" for name, _, _ in sorted(relations(header, "Recommend"))]
    lines += [f"Provides: {name} = {v}" for name, _, v in sorted(relations(header, "Provide"))]
    lines += ["", "%description", one(header, "Description"), "", "%install"]
    lines += ["mkdir -p %{buildroot}", f'cp -a "{payload}/." %{{buildroot}}/', "", "%files"]
    for path in directories:
        lines.append(f'%dir %attr(0755,root,root) "{path}"')
    for path, entry in sorted(files.items()):
        if path not in directories:
            if is_dir(entry):
                raise Refused(f"a directory outside {root}: {path}")
            mode = stat.S_IMODE(int(entry["Filemodes"]))
            lines.append(f'%attr({mode:04o},root,root) "{path}"')
    return "\n".join(lines) + "\n"


def differences(original: Header, rebuilt: Header, root: str = ROOT) -> list[str]:
    """Everything that changed and may not."""
    problems = []
    known = set(COMPARED) | set(PER_FILE) | set(PATH_TAGS) | set(RELATION_TAGS) | set(GENERATED)
    for tag in sorted(set(rebuilt) - known):
        problems.append(f"the rebuilt header has an unexpected tag: {tag}")
    for tag in COMPARED:
        if one(original, tag) != one(rebuilt, tag):
            problems.append(f"{tag}: {one(original, tag)!r} became {one(rebuilt, tag)!r}")

    for kind in ("Require", "Recommend"):
        before, after = relations(original, kind), relations(rebuilt, kind)
        problems += [f"{kind} lost: {r[0]}" for r in sorted(before - after)]
        problems += [f"{kind} added: {r}" for r in sorted(after - before)]
    before, after = relations(original, "Provide"), relations(rebuilt, "Provide")
    evr = f"{one(original, 'Version')}-{one(original, 'Release')}"
    if one(original, "Epoch") not in (None, "(none)"):
        evr = f"{one(original, 'Epoch')}:{evr}"
    name = one(original, "Name")
    isa = (one(original, "Arch") or "").replace("_", "-")
    own = {(name, EQUAL, evr), (f"{name}({isa})", EQUAL, evr)}
    problems += [f"Provide lost: {r}" for r in sorted(before - after)]
    problems += [f"Provide added: {r}" for r in sorted(after - before - own)]

    old, new = files_of(original), files_of(rebuilt)
    directories = set(owned_directories(old, root))
    problems += [f"file lost: {p}" for p in sorted(set(old) - set(new))]
    problems += [f"file added: {p}" for p in sorted(set(new) - set(old) - directories)]
    problems += [f"directory not owned: {p}" for p in sorted(directories - set(new))]
    for path in sorted(set(new) & directories):
        entry = new[path]
        if int(entry["Filemodes"]) != stat.S_IFDIR | 0o755:
            problems.append(f"not a 0755 directory: {path}")
        if (entry["Fileusername"], entry["Filegroupname"]) != ("root", "root"):
            problems.append(f"directory not owned by root: {path}")
    for path in sorted(set(old) & set(new) - directories):
        for tag in PER_FILE:
            if old[path][tag] != new[path][tag]:
                problems.append(f"{path}: {tag} {old[path][tag]!r} became {new[path][tag]!r}")
    return problems


def repack(package: Path, work: Path, root: str = ROOT) -> None:
    """Replaces `package` with the rebuilt one, or raises and leaves it."""
    original = read_header(package)
    check_original(original)
    build = Path(tempfile.mkdtemp(prefix="repack-", dir=work))
    payload = build / "payload"
    payload.mkdir()
    archive = build / "payload.cpio"
    # rpm2cpio's exit status is not the test. Debian 12's (4.18.0) exits 1 on
    # the package Tauri writes although the archive it wrote is complete (cause
    # not established). What proves the payload is differences(): every file
    # Tauri's header lists must come out with that digest and size.
    with archive.open("wb") as handle:
        unpacked = subprocess.run(["rpm2cpio", str(package)], stdout=handle).returncode
    if unpacked != 0:
        print(f"note: rpm2cpio exited {unpacked}; every file is compared after the rebuild")
    previous = os.umask(0o022)
    try:
        with archive.open("rb") as handle:
            command = ["cpio", "--extract", "--make-directories", "--preserve-modification-time",
                       "--no-absolute-filenames", "--quiet"]  # fmt: skip
            if subprocess.run(command, stdin=handle, cwd=payload).returncode != 0:
                raise Refused("cpio failed")
        archive.unlink()
        spec = build / "package.spec"
        spec.write_text(write_spec(original, payload, root))
        run(
            ["rpmbuild", "-bb", "--target", one(original, "Arch"),
             "--define", f"_topdir {build / 'top'}",
             "--define", "_binary_payload w6.gzdio",
             "--define", "_binary_filedigest_algorithm 8",
             str(spec)]  # fmt: skip
        )
    finally:
        os.umask(previous)
    built = list((build / "top/RPMS").rglob("*.rpm"))
    if len(built) != 1:
        raise Refused(f"rpmbuild left {len(built)} packages")
    problems = differences(original, read_header(built[0]), root)
    if problems:
        shown = "\n  ".join(problems[:20])
        raise Refused(f"the rebuilt package differs ({len(problems)}):\n  {shown}")
    os.replace(shutil.move(built[0], package.with_name(package.name + ".repack")), package)
    shutil.rmtree(build)
    directories = owned_directories(files_of(original), root)
    print(f"{package.name}: rebuilt; {len(directories)} directories owned")
    for path in directories:
        print(f"   {path}")


# -- self-test ---------------------------------------------------------------


def sample() -> Header:
    """A header as Tauri's bundler writes one, in small."""
    regular, directory = str(stat.S_IFREG | 0o644), str(stat.S_IFDIR | 0o755)
    entries = [
        ("/usr/bin/", "prog", str(stat.S_IFREG | 0o755), "aa", "3"),
        ("/usr/lib/", "R S", directory, "", "0"),
        ("/usr/lib/R S/a/b/", "data", regular, "bb", "4"),
    ]
    header = {
        "Name": ["p"], "Version": ["1.0"], "Release": ["1"], "Epoch": ["0"],
        "Summary": ["s"], "Description": ["line one\nline two"], "License": ["L"],
        "Group": ["Unspecified"], "Os": ["linux"], "Arch": ["x86_64"],
        "Payloadformat": ["cpio"], "Payloadcompressor": ["gzip"], "Payloadflags": ["6"],
        "Filedigestalgo": ["8"], "Rpmversion": ["rpm-rs"],
        "Dirnames": [e[0] for e in entries], "Basenames": [e[1] for e in entries],
        "Dirindexes": ["0", "1", "2"],
        "Filemodes": [e[2] for e in entries], "Filedigests": [e[3] for e in entries],
        "Filesizes": [e[4] for e in entries], "Fileusername": ["root"] * 3,
        "Filegroupname": ["root"] * 3, "Fileflags": ["0"] * 3, "Filelinktos": [""] * 3,
        "Filelangs": [""] * 3, "Filerdevs": ["0"] * 3,
        "Requirename": ["dep()(64bit)", "dep()(64bit)", "rpmlib(X)"],
        "Requireflags": ["0", "0", "16777226"], "Requireversion": ["", "", "1"],
        "Recommendname": ["rec"], "Recommendflags": ["0"], "Recommendversion": [""],
        "Providename": ["p", "p(x86_64)"], "Provideflags": ["8", "8"],
        "Provideversion": ["1.0", "1.0"],
    }  # fmt: skip
    return header


def with_directories(header: Header) -> Header:
    """What a good rebuild of `sample()` looks like."""
    new = copy.deepcopy(header)
    new["Rpmversion"] = ["4.18"]
    new["Filecolors"] = ["0"] * 5
    for parent, base in (("/usr/lib/R S/", "a"), ("/usr/lib/R S/a/", "b")):
        new["Dirnames"].append(parent)
        new["Dirindexes"].append(str(len(new["Dirnames"]) - 1))
        new["Basenames"].append(base)
        values = {
            "Filemodes": str(stat.S_IFDIR | 0o755), "Filedigests": "", "Filesizes": "4096",
            "Fileusername": "root", "Filegroupname": "root", "Fileflags": "0",
            "Filelinktos": "", "Filelangs": "", "Filerdevs": "0",
        }  # fmt: skip
        for tag, value in values.items():
            new[tag].append(value)
    new["Providename"] += ["p", "p(x86-64)"]
    new["Provideflags"] += ["8", "8"]
    new["Provideversion"] += ["0:1.0-1", "0:1.0-1"]
    return new


def changed(header: Header, tag: str, index: int, value: str) -> Header:
    new = copy.deepcopy(header)
    new[tag][index] = value
    return new


def self_test(work: Path, require_rpm: bool) -> int:
    root = "/usr/lib/R S"
    failures = 0
    cases = 0

    def result(label: str, ok: bool, said: object = "") -> None:
        nonlocal failures, cases
        cases += 1
        failures += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {said}"))

    def refused(label: str, header: Header, wanted: str) -> None:
        try:
            check_original(header)
            write_spec(header, Path("/payload"), root)
            result(label, False, "accepted")
        except Refused as stop:
            result(label, wanted in str(stop), stop)

    def differs(label: str, rebuilt: Header, wanted: str | None) -> None:
        found = differences(sample(), rebuilt, root)
        ok = not found if wanted is None else len(found) == 1 and wanted in found[0]
        result(label, ok, found)

    check_original(sample())
    result(
        "directories under the root only, parents included",
        owned_directories(files_of(sample()), root) == [root, f"{root}/a", f"{root}/a/b"],
    )
    spec = write_spec(sample(), Path("/payload"), root)
    wanted = [
        f'%dir %attr(0755,root,root) "{root}/a/b"', '%attr(0755,root,root) "/usr/bin/prog"',
        "Requires: dep()(64bit)", "Recommends: rec", "Provides: p(x86_64) = 1.0", "Epoch: 0",
    ]  # fmt: skip
    result("the spec carries the header", all(line in spec.splitlines() for line in wanted), spec)
    result("no homepage is written when there is none", "URL:" not in spec, spec)
    result("rpmlib features are not carried", "rpmlib" not in spec, spec)
    result("a requirement is written once", spec.count("Requires: dep") == 1, spec)

    header = sample()
    header["Postin"] = ["echo"]
    refused("a scriptlet", header, "Postin")
    header = sample()
    header["Conflictname"] = ["x"]
    refused("a conflict", header, "Conflictname")
    header = sample()
    header["Summary"] = [""]
    refused("an empty summary", header, "Summary is empty")
    header = sample()
    header["Summary"] = ["100% local"]
    refused("a macro character", header, "cannot be written")
    refused("a versioned requirement", changed(sample(), "Requireflags", 0, "12"), "versioned")
    refused("a glob in a path", changed(sample(), "Basenames", 2, "da*a"), "path")
    link = str(stat.S_IFLNK | 0o777)
    refused("a symbolic link", changed(sample(), "Filemodes", 2, link), "not a regular")
    refused("another owner", changed(sample(), "Fileusername", 2, "bin"), "not owned by root")
    refused("a config flag", changed(sample(), "Fileflags", 2, "1"), "file flag")
    setuid = str(stat.S_IFREG | 0o4755)
    refused("a setuid file", changed(sample(), "Filemodes", 0, setuid), "setuid")
    refused("another compression", changed(sample(), "Payloadcompressor", 0, "zstd"), "gzip")

    good = with_directories(sample())
    differs("a good rebuild has no difference", good, None)
    differs("a changed summary", changed(good, "Summary", 0, "t"), "Summary")
    differs("a changed description", changed(good, "Description", 0, "line one"), "Description")
    homepage = dict(copy.deepcopy(good), Url=["https://example.invalid"])
    differs("an added homepage", homepage, "Url")
    differs("an added scriptlet", dict(good, Postin=["x"]), "unexpected tag: Postin")
    for tag, value in (
        ("Filemodes", str(stat.S_IFREG | 0o755)),
        ("Filedigests", "cc"),
        ("Filesizes", "5"),
        ("Fileusername", "bin"),
    ):
        differs(f"a changed {tag}", changed(good, tag, 2, value), f"data: {tag}")
    extra = copy.deepcopy(good)
    extra["Requirename"].append("more")
    extra["Requireflags"].append("0")
    extra["Requireversion"].append("")
    differs("an added requirement", extra, "Require added")
    lost = copy.deepcopy(good)
    for tag in ("Recommendname", "Recommendflags", "Recommendversion"):
        lost[tag] = []
    differs("a lost recommendation", lost, "Recommend lost: rec")
    odd = changed(good, "Providename", 3, "other")
    differs("an unexpected provide", odd, "Provide added")
    unowned = copy.deepcopy(good)
    for tag in ("Basenames", "Dirindexes", *PER_FILE):
        del unowned[tag][-1]
    differs("a directory left unowned", unowned, "directory not owned: /usr/lib/R S/a/b")
    differs(
        "a directory with another mode",
        changed(good, "Filemodes", 4, str(stat.S_IFDIR | 0o775)),
        "not a 0755 directory",
    )

    missing = [tool for tool in TOOLS if shutil.which(tool) is None]
    if not require_rpm:
        print("note: no real round trip (pass --require-rpm where rpmbuild is installed)")
    elif missing:
        result("the round trip's tools are installed", False, f"missing {missing}")
    else:
        round_trip(work, result)
    print(f"self-test: {cases} cases, {failures} failure(s)")
    return 1 if failures else 0


def round_trip(work: Path, result) -> None:
    """A real package that owns no subdirectory, repacked by the real tools."""
    top = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    root = "/usr/lib/R S"

    def build(name: str, extra: str = "") -> Path:
        spec = top / f"{name}.spec"
        spec.write_text(
            "%global __os_install_post %{nil}\n%global debug_package %{nil}\n"
            f"Name: {name}\nVersion: 1.0\nRelease: 1\nEpoch: 0\nSummary: s\nLicense: L\n"
            "Group: Unspecified\nAutoReqProv: no\nRequires: dep()(64bit)\nRecommends: rec\n"
            f"%description\nline one\nline two\n{extra}\n%install\n"
            f'mkdir -p "%{{buildroot}}{root}/a/b"\n'
            f'echo data > "%{{buildroot}}{root}/a/b/data"\n'
            f'%files\n%dir "{root}"\n"{root}/a/b/data"\n'
        )
        run(
            ["rpmbuild", "-bb", "--define", f"_topdir {top / name}",
             "--define", "_binary_payload w6.gzdio",
             "--define", "_binary_filedigest_algorithm 8", str(spec)]  # fmt: skip
        )
        return next((top / name / "RPMS").rglob("*.rpm"))

    package = build("plain")
    try:
        repack(package, top, root)
        listed = run(["rpm", "-qp", "--qf", "[%{FILENAMES}\\n]", str(package)]).splitlines()
        wanted = {root, f"{root}/a", f"{root}/a/b", f"{root}/a/b/data"}
        result("a real package gains its directories", set(listed) == wanted, listed)
    except Refused as stop:
        result("a real package gains its directories", False, stop)
    # What the exit status is not trusted for: a file damaged while unpacking.
    damaged = build("damaged")
    before = damaged.read_bytes()
    real_spec = write_spec

    def tampering(header: Header, payload: Path, root: str) -> str:
        (payload / root.lstrip("/") / "a/b/data").write_text("date\n")
        return real_spec(header, payload, root)

    globals()["write_spec"] = tampering
    try:
        repack(damaged, top, root)
        result("a payload that changed on the way is refused", False, "accepted")
    except Refused as stop:
        ok = "Filedigests" in str(stop) and damaged.read_bytes() == before
        result("a payload that changed on the way is refused", ok, stop)
    finally:
        globals()["write_spec"] = real_spec

    scripted = build("scripted", "%post\necho hello\n")
    before = scripted.read_bytes()
    try:
        repack(scripted, top, root)
        result("a real package with a scriptlet is refused", False, "accepted")
    except Refused as stop:
        ok = "Postin" in str(stop) and scripted.read_bytes() == before
        result("a real package with a scriptlet is refused", ok, stop)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("package", nargs="?", type=Path)
    parser.add_argument("--work-dir", required=True, type=Path)
    parser.add_argument("--self-test", action="store_true")
    parser.add_argument("--require-rpm", action="store_true")
    args = parser.parse_args()

    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work, args.require_rpm)
    if args.package is None:
        parser.error("no package given")
    try:
        repack(args.package.resolve(), work)
    except Refused as stop:
        print(f"REFUSED: {stop}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
