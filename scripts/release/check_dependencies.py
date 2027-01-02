#!/usr/bin/env python3
"""Checks what the Linux packages declare against what their files need.

items.id=1002, decisions.id=980 point 6. The one home of the declarations is
linux_dependencies.json; tauri.linux.conf.json is rendered from it.

--config (no package, runs on every push): the merged Tauri configuration
declares exactly the table's lists. --write renders them into
tauri.linux.conf.json.

With packages (the Linux release job): for the .deb and the .rpm it reads every
ELF file in the unpacked package. A NEEDED name counts as shipped only when a
file of that name is on THAT FILE'S OWN search path ($ORIGIN entries of its
RUNPATH), apart from the table's loaded_by_parent entries. A name match anywhere
in the package would not do: CEF ships a libvulkan.so.1 that Ollama's Vulkan
library cannot reach. It FAILS on:

1. a system NEEDED with no table row;
2. a table row that no file in the package needs;
3. a .deb Depends/Recommends or .rpm requires/recommends that is not exactly the
   table plus what tauri-cli injects;
4. a directory at or under the resource root without its own entry in the
   package, which removal would leave behind (the .rpm is rebuilt by
   repack_rpm.py for this);
5. a description, maintainer, licence or desktop entry that is not what the
   Tauri configuration says; a homepage (none is set, and an empty one must not
   be written either); or any sandbox, safety or security claim in them
   (decisions.id=986: the GPU process is not sandboxed);
6. a .deb whose maintainer scripts are not exactly packaging/linux/deb's
   postinst and postrm, byte for byte, with the AppArmor profile source as in
   the repo; an .rpm with any scriptlet or trigger; an AppArmor file in an .rpm
   or an AppImage (decisions.id=984);
7. anything it cannot read;
8. in any of the three packages, icon files for the desktop entry's name that
   are not exactly the configuration's PNG icons, byte for byte; in an AppImage,
   a .DirIcon that is not a relative link to the largest of them (items.id=654);
9. in any of the three packages, a LICENSE or COPYRIGHT under the resource
   root that is not the repository's, byte for byte; in the .deb, the same for
   its usr/share/doc copyright file (items.id=1044);
10. in any of the three packages, no THIRD_PARTY_NOTICES.txt under the resource
   root, or one that generate_notices.py did not write for this target
   (items.id=600). Its contents are the generator's to check. This is what
   stops a release without the notices: the build itself does not
   (generate_notices.py's docstring says why).

--config also checks that the configuration ships those files, and that the
notices are shipped by the release overlay (src-tauri/tauri.notices.conf.json)
and not named by the everyday configuration.

--config also checks the icon list itself: every file is there, the PNGs are the
five sizes, the 256 px one comes first (Tauri embeds the first PNG as the window
icon), and there is an .ico and an .icns.

--debian-host (in the debian:12 release container, whose libraries the table's
first Debian names describe): the package that owns each system library there is
one the row names, and apt accepts the whole Depends line.

An AppImage declares nothing; it is unpacked only to show that it carries no
AppArmor file and has its icons.

WHAT IT DOES NOT SHOW: that a clean system installs the package or that the app
starts (items.id=985); libraries loaded by name at run time, which only the
table's by-name entries cover; that the Ubuntu or Fedora names resolve.

Needs Linux, readelf and bsdtar; rpm for an .rpm (and gcc for the self-test).

Run:
    python3 scripts/release/check_dependencies.py --config [--write]
    python3 scripts/release/check_dependencies.py --print-depends
    python3 scripts/release/check_dependencies.py --work-dir <new dir> [--debian-host] <package>...
    python3 scripts/release/check_dependencies.py --work-dir <dir> --self-test
"""

from __future__ import annotations

import argparse
import copy
import importlib.util
import json
import os
import re
import struct
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from pathlib import Path

sys.dont_write_bytecode = True  # no __pycache__ in the repo


def _load(name: str, relative: str):
    """A sibling check, loaded by path."""
    path = Path(__file__).resolve().parents[1] / relative
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


# The packages' one unpacker, readelf's one reader and rpm header's.
cef = _load("qr_cef_check_package", "cef/check_package.py")
elf = _load("qr_check_crypto_linkage", "release/check_crypto_linkage.py")
rpm = _load("qr_repack_rpm", "release/repack_rpm.py")

REPO = Path(__file__).resolve().parents[2]
RESOURCE_ROOT = "/usr/lib/Quiet Rabbit"
BINARY_NAME = Path(cef.BINARY).name
PACKAGING = REPO / "packaging/linux"
DEB_SCRIPTS = ("postinst", "postrm")
PROFILE_IN_PACKAGE = "usr/lib/Quiet Rabbit/apparmor/quietrabbit"
CARGO_MANIFEST = REPO / "src-tauri/Cargo.toml"
# Where each package carries the licence and the notice (items.id=1044): the
# path in the package and the repository file it must equal. All three formats
# get the resource files; the .deb also has Debian's copyright file.
NOTICE_SOURCE = "packaging/linux/COPYRIGHT"
LICENCE_FILES = {
    f"{RESOURCE_ROOT[1:]}/LICENSE": "LICENSE",
    f"{RESOURCE_ROOT[1:]}/COPYRIGHT": NOTICE_SOURCE,
}
DEB_COPYRIGHT = "usr/share/doc/quiet-rabbit/copyright"
# The third-party notices (items.id=600): generated by the release job into
# src-tauri/resources/, never in the repository, so only its header is checked.
NOTICES_RESOURCE = ("resources/THIRD_PARTY_NOTICES.txt", "THIRD_PARTY_NOTICES.txt")
NOTICES_CONFIG = REPO / "src-tauri/tauri.notices.conf.json"
NOTICES_IN_PACKAGE = f"{RESOURCE_ROOT[1:]}/THIRD_PARTY_NOTICES.txt"
NOTICES_HEADER = re.compile(
    r"Quiet Rabbit \S+: third-party notices\nPackage target: x86_64-unknown-linux-gnu\n"
)
# What Tauri writes into a desktop entry for bundle.category.
DESKTOP_CATEGORIES = {"Productivity": "Office;"}
# No package text claims anything about a sandbox, safety or security: the
# substrings catch "sandboxed", "safely", "unsafe", "secure" and "security".
CLAIM = re.compile(r"sandbox|safe|secur", re.IGNORECASE)
TABLE = Path(__file__).resolve().parent / "linux_dependencies.json"
BASE_CONFIG = REPO / "src-tauri/tauri.conf.json"
LINUX_CONFIG = REPO / "src-tauri/tauri.linux.conf.json"
RPM_SUFFIX = "()(64bit)"
# The PNG sizes bundle.icon lists; the first listed must be WINDOW_ICON_SIZE.
ICON_SIZES = (32, 64, 128, 256, 512)
WINDOW_ICON_SIZE = 256


class Unreadable(Exception):
    pass


def load_table(path: Path = TABLE) -> dict:
    table = json.loads(path.read_text())
    names = [s for row in table["libraries"] for s in row["sonames"]]
    repeated = sorted({n for n in names if names.count(n) > 1})
    if repeated:
        raise SystemExit(f"{path.name}: sonames in more than one row: {repeated}")
    return table


def unique(items: list[str]) -> list[str]:
    return list(dict.fromkeys(items))


def render(table: dict) -> dict[str, dict[str, list[str]]]:
    """What tauri.linux.conf.json must say."""
    sonames = [s for row in table["libraries"] for s in row["sonames"]]
    return {
        "deb": {
            "depends": unique(
                [row["deb"] for row in table["libraries"]]
                + [row["requires"] for row in table["deb_by_name"]]
            ),
            "recommends": [row["deb"] for row in table["recommends"]],
        },
        "rpm": {
            "depends": table["rpm_floors"]
            + [s + RPM_SUFFIX for s in sonames]
            + [row["requires"] for row in table["rpm_by_name"]],
            "recommends": [row["rpm"] for row in table["recommends"]],
        },
    }


def declared(table: dict, kind: str) -> dict[str, set[str]]:
    """What a built package must declare: the table plus tauri-cli's own."""
    wanted = render(table)[kind]
    return {
        "depends": set(wanted["depends"]) | set(table["bundler_injected"][kind]),
        "recommends": set(wanted["recommends"]),
    }


# -- the Tauri configuration -------------------------------------------------


def merge(base, over):
    """JSON merge patch (RFC 7396), which Tauri applies to a platform file."""
    if not isinstance(over, dict):
        return copy.deepcopy(over)
    result = copy.deepcopy(base) if isinstance(base, dict) else {}
    for key, value in over.items():
        if value is None:
            result.pop(key, None)
        else:
            result[key] = merge(result.get(key), value)
    return result


def merged_config(base: Path, linux: Path) -> dict:
    return merge(json.loads(base.read_text()), json.loads(linux.read_text()))


def claims(label: str, text: str) -> list[str]:
    found = sorted({m.lower() for m in CLAIM.findall(text)})
    return [f"{label}: makes a {'/'.join(found)} claim (decisions.id=986)"] if found else []


def metadata_of(config: dict) -> dict[str, str]:
    """What the packages must say, as the configuration has it."""
    bundle = config.get("bundle", {})
    keys = ("shortDescription", "longDescription", "license", "category", "publisher")
    return {key: bundle.get(key) or "" for key in keys} | {"name": config.get("productName", "")}


def check_metadata_config(config: dict, manifest: dict) -> list[str]:
    wanted = metadata_of(config)
    problems = [f"bundle.{key} is empty" for key, value in wanted.items() if not value.strip()]
    for key in ("shortDescription", "longDescription"):
        problems += claims(f"bundle.{key}", wanted[key])
        if "\n" in wanted[key]:
            problems.append(f"bundle.{key} is more than one line")
    if wanted["category"] and wanted["category"] not in DESKTOP_CATEGORIES:
        problems.append(f"bundle.category {wanted['category']!r} has no desktop category here")
    # Either would give the packages a Homepage and a URL.
    if "homepage" in config.get("bundle", {}):
        problems.append("bundle.homepage is set; the decision is to leave it unset")
    if "homepage" in manifest.get("package", {}):
        problems.append("Cargo.toml sets a homepage; the decision is to leave it unset")
    return problems


def compare(label: str, found: set[str], wanted: set[str]) -> list[str]:
    problems = [f"{label}: missing {name!r}" for name in sorted(wanted - found)]
    return problems + [f"{label}: not in the table {name!r}" for name in sorted(found - wanted)]


def check_config(config: dict, table: dict) -> list[str]:
    problems = []
    linux = config.get("bundle", {}).get("linux", {})
    for kind, lists in render(table).items():
        for field, wanted in lists.items():
            found = linux.get(kind, {}).get(field) or []
            label = f"bundle.linux.{kind}.{field}"
            problems += compare(label, set(found), set(wanted))
            if set(found) == set(wanted) and found != wanted:
                problems.append(f"{label}: not in the table's order or repeats an entry")
    return problems


def write_config(path: Path, table: dict) -> None:
    config = json.loads(path.read_text())
    linux = config.setdefault("bundle", {}).setdefault("linux", {})
    for kind, lists in render(table).items():
        linux.setdefault(kind, {}).update(lists)
    path.write_text(json.dumps(config, indent=2) + "\n")


# -- the files in a package --------------------------------------------------


def is_elf(path: Path) -> bool:
    if path.is_symlink() or not path.is_file():
        return False
    with path.open("rb") as handle:
        return handle.read(4) == b"\x7fELF"


def dynamic_entries(path: Path) -> tuple[list[str], list[str]]:
    """(NEEDED names, RUNPATH or RPATH entries) of one ELF file."""
    # Not elf.readelf: on a cut file readelf says "no dynamic section", exits 0
    # and reports the damage on stderr only, which would read as "needs nothing".
    result = subprocess.run(
        ["readelf", "-d", "--wide", str(path)],
        capture_output=True,
        text=True,
        errors="replace",
        env={**os.environ, "LC_ALL": "C"},
    )
    if result.returncode != 0 or "readelf: Error" in result.stderr:
        raise Unreadable(f"{path.name}: readelf: {result.stderr.strip()[:300]}")
    output = result.stdout
    if "There is no dynamic section in this file" in output:
        return [], []
    try:
        needed = elf.parse_needed(output)
    except elf.Unreadable as error:
        raise Unreadable(f"{path.name}: {error}") from error
    search = re.findall(r"\((?:RUNPATH|RPATH)\)\s+Library r(?:un)?path: \[(.*)\]\s*$", output, re.M)
    return needed, [entry for value in search for entry in value.split(":")]


def shipped_for(tree: Path, user: Path, name: str, search: list[str]) -> bool:
    """Whether `user`'s own $ORIGIN search entries reach a packaged `name`."""
    for entry in search:
        for token in ("$ORIGIN", "${ORIGIN}"):
            if entry == token or entry.startswith(token + "/"):
                found = Path(os.path.normpath(f"{user.parent}{entry[len(token):]}")) / name
                if found.is_file() and found.resolve().is_relative_to(tree.resolve()):
                    return True
    return False


def system_needs(tree: Path, table: dict) -> tuple[dict[str, list[str]], int]:
    """(system soname -> the packaged files that NEED it, ELF files read)."""
    parents = {(row["file"], row["soname"]) for row in table["loaded_by_parent"]}
    needs: dict[str, list[str]] = {}
    count = 0
    for path in sorted(tree.rglob("*")):
        if not is_elf(path):
            continue
        count += 1
        relative = path.relative_to(tree).as_posix()
        needed, search = dynamic_entries(path)
        for name in needed:
            if (relative, name) in parents or shipped_for(tree, path, name, search):
                continue
            needs.setdefault(name, []).append(relative)
    return needs, count


def judge_needs(needs: dict[str, list[str]], table: dict) -> list[str]:
    rows = {s for row in table["libraries"] for s in row["sonames"]}
    problems = [
        f"NEEDED {name} has no table row (needed by {', '.join(needs[name][:3])})"
        for name in sorted(set(needs) - rows)
    ]
    return problems + [
        f"table row {name} is needed by no file in the package"
        for name in sorted(rows - set(needs))
    ]


# -- what a package declares -------------------------------------------------


def parse_control(text: str) -> dict[str, str]:
    """The fields of a Debian control file; continuation lines are kept."""
    fields: dict[str, str] = {}
    key = None
    for line in text.splitlines():
        if line[:1] in (" ", "\t"):
            if key is None:
                raise Unreadable(f"control file: unreadable line {line!r}")
            fields[key] += "\n" + line.strip()
        elif line.strip():
            key, sep, value = line.partition(":")
            if not sep or key in fields:
                raise Unreadable(f"control file: unreadable line {line!r}")
            fields[key] = value.strip()
    return fields


def relations(value: str) -> set[str]:
    return {part.strip() for part in value.split(",") if part.strip()}


def deb_control_dir(package: Path, into: Path) -> Path:
    """The control members, from the .deb that cef.unpack() unpacked."""
    members = list((into / "outer").glob("control.tar*"))
    if len(members) != 1:
        raise Unreadable(f"{package.name}: expected one control.tar, found {len(members)}")
    control = into / "control"
    control.mkdir()
    subprocess.run(["bsdtar", "-xf", str(members[0]), "-C", str(control)], check=True)
    return control


def rpm_query(package: Path, options: list[str]) -> str:
    try:
        result = subprocess.run(
            ["rpm", "-qp", *options, str(package)],
            capture_output=True,
            text=True,
            env={**os.environ, "LC_ALL": "C"},
        )
    except OSError as error:
        raise Unreadable(f"rpm could not be run: {error}") from error
    if result.returncode != 0:
        raise Unreadable(f"rpm -qp {' '.join(options)} failed: {result.stderr.strip()[:300]}")
    return result.stdout


def rpm_relations(output: str) -> set[str]:
    """`rpm -qp --requires` lines, less rpm's own feature requirements."""
    lines = (line.strip() for line in output.splitlines())
    return {line for line in lines if line and not line.startswith("rpmlib(")}


def package_declarations(package: Path, into: Path, kind: str) -> dict[str, set[str]]:
    if kind == "deb":
        control = deb_control_dir(package, into) / "control"
        fields = parse_control(control.read_text())
        return {
            "depends": relations(fields.get("Depends", "")),
            "recommends": relations(fields.get("Recommends", "")),
        }
    return {
        "depends": rpm_relations(rpm_query(package, ["--requires"])),
        "recommends": rpm_relations(rpm_query(package, ["--recommends"])),
    }


def check_declarations(found: dict[str, set[str]], table: dict, kind: str) -> list[str]:
    wanted = declared(table, kind)
    return [p for field in wanted for p in compare(field, found[field], wanted[field])]


def equal(label: str, found: str | None, wanted: str) -> list[str]:
    return [] if found == wanted else [f"{label}: {found!r}, expected {wanted!r}"]


def check_deb_metadata(fields: dict[str, str], wanted: dict[str, str]) -> list[str]:
    description = f"{wanted['shortDescription']}\n{wanted['longDescription']}"
    problems = equal("Description", fields.get("Description"), description)
    problems += equal("Maintainer", fields.get("Maintainer"), wanted["publisher"])
    if "Homepage" in fields:
        problems.append(f"has a Homepage field: {fields['Homepage']!r}")
    return problems + claims("Description", fields.get("Description", ""))


def check_rpm_metadata(header: dict[str, list[str]], wanted: dict[str, str]) -> list[str]:
    """`header` as repack_rpm.parse_xml reads it: an absent tag is absent."""
    problems = []
    for tag, key in (
        ("Summary", "shortDescription"),
        ("Description", "longDescription"),
        ("License", "license"),
    ):
        value = header.get(tag, [None])[0]
        problems += equal(tag, value, wanted[key]) + claims(tag, value or "")
    if "Url" in header:
        problems.append(f"has a URL tag: {header['Url']!r}")
    return problems


def check_desktop(text: str, wanted: dict[str, str]) -> list[str]:
    lines = text.splitlines()
    if not lines or lines[0] != "[Desktop Entry]":
        return ["desktop entry: no [Desktop Entry] header"]
    found = dict(line.partition("=")[::2] for line in lines[1:] if line.strip())
    expected = {
        "Name": wanted["name"],
        "Comment": wanted["shortDescription"],
        "Categories": DESKTOP_CATEGORIES.get(wanted["category"], ""),
        "Exec": BINARY_NAME,
        "Icon": BINARY_NAME,
        "StartupWMClass": BINARY_NAME,
        "Terminal": "false",
        "Type": "Application",
    }
    problems = []
    for key, value in expected.items():
        problems += equal(f"desktop entry {key}", found.get(key), value)
    return problems + claims("desktop entry", text)


def package_metadata(package: Path, into: Path, kind: str, wanted: dict[str, str]) -> list[str]:
    if kind == "deb":
        fields = parse_control((into / "control/control").read_text())
        problems = check_deb_metadata(fields, wanted)
    else:
        header = rpm.parse_xml(rpm_query(package, ["--xml"]))
        problems = check_rpm_metadata(header, wanted)
    entry = into / "tree/usr/share/applications" / f"{wanted['name']}.desktop"
    if not entry.is_file():
        return problems + [f"no desktop entry {entry.name!r}"]
    return problems + check_desktop(entry.read_text(), wanted)


# -- the maintainer scripts and the AppArmor profile -------------------------


def apparmor_files(tree: Path) -> list[str]:
    """Anything under a folder named for AppArmor. A library whose name holds
    the word (libapparmor.so.1) is not one."""
    found = []
    for path in sorted(tree.rglob("*")):
        relative = path.relative_to(tree)
        if not path.is_dir() and {"apparmor", "apparmor.d"} & set(relative.parts[:-1]):
            found.append(relative.as_posix())
    return found


def same_bytes(label: str, packaged: Path, repo: Path) -> list[str]:
    if not packaged.is_file():
        return [f"{label}: not in the package"]
    if packaged.read_bytes() != repo.read_bytes():
        return [f"{label}: not the repository's {repo.name}"]
    return []


def check_deb_scripts(control: Path, tree: Path, packaging: Path) -> list[str]:
    members = sorted(p.name for p in control.iterdir())
    wanted = sorted({"control", "md5sums", *DEB_SCRIPTS})
    problems = [] if members == wanted else [f"control members {members}, expected {wanted}"]
    for name in DEB_SCRIPTS:
        problems += same_bytes(name, control / name, packaging / "deb" / name)
        if (control / name).is_file() and not os.access(control / name, os.X_OK):
            problems.append(f"{name}: not executable")
    source = PROFILE_IN_PACKAGE
    problems += same_bytes(source, tree / source, packaging / "apparmor/quietrabbit")
    extra = [f for f in apparmor_files(tree) if f != source]
    return problems + [f"another AppArmor file: {f}" for f in extra]


def check_no_apparmor(tree: Path, scripts: str = "") -> list[str]:
    """For an .rpm (with `scripts`, its scriptlets and triggers) or AppImage."""
    problems = [f"carries an AppArmor file: {f}" for f in apparmor_files(tree)]
    if scripts.strip():
        problems.append(f"has a scriptlet or trigger: {scripts.strip()[:80]!r}")
    return problems


def package_scripts(package: Path, into: Path, kind: str) -> list[str]:
    if kind == "deb":
        return check_deb_scripts(into / "control", into / "tree", PACKAGING)
    return check_no_apparmor(into / "tree", rpm_query(package, ["--scripts", "--triggers"]))


def check_script_config(config: dict) -> list[str]:
    """Only the .deb gets the profile and the scripts."""
    linux = config.get("bundle", {}).get("linux", {})
    deb = linux.get("deb", {})
    wanted = {
        "postInstallScript": "../packaging/linux/deb/postinst",
        "postRemoveScript": "../packaging/linux/deb/postrm",
        "files": {
            f"/{PROFILE_IN_PACKAGE}": "../packaging/linux/apparmor/quietrabbit",
            f"/{DEB_COPYRIGHT}": f"../{NOTICE_SOURCE}",
        },
    }
    problems = []
    for key, value in wanted.items():
        problems += [] if deb.get(key) == value else [f"bundle.linux.deb.{key}: not {value!r}"]
    for key in ("preInstallScript", "preRemoveScript"):
        problems += [f"bundle.linux.deb.{key} is set"] if deb.get(key) else []
    rpm_scripts = sorted(k for k in linux.get("rpm", {}) if k.endswith("Script"))
    problems += [f"bundle.linux.rpm.{key} is set" for key in rpm_scripts]
    for kind, files in (
        ("rpm", linux.get("rpm", {}).get("files", {})),
        ("appimage", linux.get("appimage", {}).get("files", {})),
    ):
        problems += [
            f"bundle.linux.{kind}.files carries an AppArmor file: {k}"
            for k, v in files.items()
            if "apparmor" in f"{k} {v}"
        ]
    return problems


# -- the licence and the copyright notice ------------------------------------


def check_licence_config(config: dict) -> list[str]:
    """bundle.resources puts both files in every package (items.id=1044)."""
    resources = config.get("bundle", {}).get("resources", {})
    problems = []
    for packaged, source in LICENCE_FILES.items():
        key, name = f"../{source}", Path(packaged).name
        if resources.get(key) != name:
            problems.append(f"bundle.resources: {key!r} is not shipped as {name!r}")
    return problems


def check_notices_config(config: dict, overlay: dict) -> list[str]:
    """The release overlay puts the generated notices in every package; the
    everyday configuration does not name them, so a build without the file
    goes on."""
    source, name = NOTICES_RESOURCE
    problems = []
    if merge(config, overlay).get("bundle", {}).get("resources", {}).get(source) != name:
        problems.append(f"bundle.resources with the release overlay: {source!r} is not shipped as {name!r}")
    if source in config.get("bundle", {}).get("resources", {}):
        problems.append(f"bundle.resources: {source!r} is named without the release overlay")
    return problems


def check_notices_file(tree: Path) -> list[str]:
    path = tree / NOTICES_IN_PACKAGE
    if not path.is_file():
        return [f"{NOTICES_IN_PACKAGE}: not in the package"]
    with path.open("rb") as handle:
        head = handle.read(200).decode("utf-8", errors="replace")
    if not NOTICES_HEADER.match(head):
        return [f"{NOTICES_IN_PACKAGE}: not the Linux notices generate_notices.py writes"]
    return []


def check_licence_files(tree: Path, kind: str, repo: Path = REPO) -> list[str]:
    wanted = dict(LICENCE_FILES)
    if kind == "deb":
        wanted[DEB_COPYRIGHT] = NOTICE_SOURCE
    problems = []
    for packaged, source in wanted.items():
        problems += same_bytes(packaged, tree / packaged, repo / source)
    return problems


# -- the application icon ----------------------------------------------------


def png_header(path: Path) -> tuple[int, int, int]:
    """(width, height, colour type)."""
    head = path.read_bytes()[:26]
    if len(head) < 26 or head[:8] != b"\x89PNG\r\n\x1a\n" or head[12:16] != b"IHDR":
        raise Unreadable(f"{path.name}: not a PNG")
    width, height = struct.unpack(">II", head[16:24])
    return width, height, head[25]


def check_icon_config(config: dict, base: Path) -> list[str]:
    """`base` is the folder the configuration's paths start from."""
    listed = config.get("bundle", {}).get("icon") or []
    problems = [f"bundle.icon: no file {name}" for name in listed if not (base / name).is_file()]
    if problems:
        return problems
    sizes = []
    for name in (n for n in listed if n.endswith(".png")):
        try:
            width, height, colour = png_header(base / name)
        except Unreadable as error:
            return [str(error)]
        # Tauri's context macro refuses a window icon that is not RGBA.
        if width != height or colour != 6:
            problems.append(f"bundle.icon: {name} is not a square RGBA PNG")
        sizes.append(width)
    if sorted(sizes) != list(ICON_SIZES):
        problems.append(f"bundle.icon: PNG sizes {sorted(sizes)}, expected {list(ICON_SIZES)}")
    elif sizes[0] != WINDOW_ICON_SIZE:
        problems.append(
            f"bundle.icon: the first PNG is {sizes[0]} px, expected {WINDOW_ICON_SIZE}"
        )
    for suffix in (".ico", ".icns"):
        if not any(name.endswith(suffix) for name in listed):
            problems.append(f"bundle.icon: no {suffix} file")
    return problems


def icon_files(config: dict, base: Path) -> dict[int, bytes]:
    """{size: contents} of the configuration's PNG icons."""
    listed = config.get("bundle", {}).get("icon") or []
    return {png_header(base / n)[0]: (base / n).read_bytes() for n in listed if n.endswith(".png")}


def check_icons(tree: Path, icons: dict[int, bytes]) -> list[str]:
    """What the desktop entry's Icon= name finds in the package."""
    wanted = {
        f"usr/share/icons/hicolor/{size}x{size}/apps/{BINARY_NAME}.png": data
        for size, data in icons.items()
    }
    if not wanted:
        return ["the configuration lists no PNG icon"]
    found = {
        p.relative_to(tree).as_posix(): p
        for p in (tree / "usr/share/icons").rglob(f"{BINARY_NAME}.*")
    }
    problems = [f"icon not in the package: {name}" for name in sorted(set(wanted) - set(found))]
    problems += [f"an icon the configuration does not list: {n}" for n in sorted(set(found) - set(wanted))]
    for name in sorted(set(wanted) & set(found)):
        if found[name].read_bytes() != wanted[name]:
            problems.append(f"{name}: not the repository's icon")
    return problems


def check_dir_icon(tree: Path, icons: dict[int, bytes]) -> list[str]:
    """The bundler links .DirIcon to the build folder; repack_appimage.py makes
    the link relative."""
    link = tree / ".DirIcon"
    if not link.is_symlink():
        return [".DirIcon: not a link"]
    target = os.readlink(link)
    if os.path.isabs(target):
        return [f".DirIcon: an absolute link, to {target}"]
    resolved = Path(os.path.realpath(link))
    if not resolved.is_relative_to(os.path.realpath(tree)) or not resolved.is_file():
        return [f".DirIcon: {target} is no file inside the AppImage"]
    if not icons or resolved.read_bytes() != icons[max(icons)]:
        return [f".DirIcon: {target} is not the repository's largest icon"]
    return []


# -- directory ownership -----------------------------------------------------


def unowned_directories(entries: dict[str, bool], root: str = RESOURCE_ROOT) -> list[str]:
    """`entries` is {path: is a directory entry}. Every directory from the
    resource root down to a packaged entry must have its own entry, or removing
    the package leaves it behind. Checked on the final file, so a rebuild that
    did not happen is caught here."""
    needed = set()
    for path, directory in entries.items():
        current = path if directory else os.path.dirname(path)
        while current == root or current.startswith(root + "/"):
            needed.add(current)
            current = os.path.dirname(current)
    if not needed:
        return [f"nothing is packaged under {root}"]
    return [f"no directory entry: {path}" for path in sorted(needed) if not entries.get(path)]


def package_entries(package: Path, into: Path, kind: str) -> dict[str, bool]:
    if kind == "deb":
        members = list((into / "outer").glob("data.tar*"))
        if len(members) != 1:
            raise Unreadable(f"{package.name}: expected one data.tar, found {len(members)}")
        with tarfile.open(members[0]) as archive:
            return {"/" + m.name.removeprefix("./").strip("/"): m.isdir() for m in archive}
    output = rpm_query(package, ["--qf", "[%{FILEMODES:perms}\\t%{FILENAMES}\\n]"])
    entries = {}
    for line in output.splitlines():
        permissions, tab, path = line.partition("\t")
        if not tab or not path.startswith("/"):
            raise Unreadable(f"unreadable file line: {line!r}")
        entries[path] = permissions.startswith("d")
    return entries


# -- the Debian release host -------------------------------------------------


def clause_names(clause: str) -> list[str]:
    """'a (>= 1) | b' -> ['a', 'b']."""
    return [part.split("(")[0].strip() for part in clause.split("|")]


def host_library(name: str, cache: str) -> str | None:
    for line in cache.splitlines():
        parts = line.split()
        if parts and parts[0] == name and "x86-64" in line:
            return parts[-1]
    return None


def host_owner(path: str) -> str | None:
    """The package that owns `path`, also under its pre-merged-/usr name."""
    candidates = [path, os.path.realpath(path)]
    candidates += [c.removeprefix("/usr") for c in candidates if c.startswith("/usr/")]
    for candidate in unique(candidates):
        result = subprocess.run(["dpkg", "-S", candidate], capture_output=True, text=True)
        if result.returncode == 0:
            return result.stdout.split(":", 1)[0].strip()
    return None


def judge_owners(owners: dict[str, str | None], table: dict) -> list[str]:
    problems = []
    for row in table["libraries"]:
        for soname in row["sonames"]:
            if soname not in owners:
                continue
            if owners[soname] not in clause_names(row["deb"]):
                problems.append(
                    f"{soname}: this host's owner is {owners[soname]}, the row says {row['deb']}"
                )
    return problems


def check_debian_host(sonames: list[str], depends: set[str], table: dict) -> list[str]:
    cache = subprocess.run(
        ["/sbin/ldconfig", "-p"], capture_output=True, text=True, check=True
    ).stdout
    rows = {s for row in table["libraries"] for s in row["sonames"]}
    owners = {}
    for soname in sorted(set(sonames) & rows):
        path = host_library(soname, cache)
        owners[soname] = host_owner(path) if path else None
    problems = judge_owners(owners, table)
    simulated = subprocess.run(
        ["apt-get", "satisfy", "--simulate", ", ".join(sorted(depends))],
        capture_output=True,
        text=True,
    )
    if simulated.returncode != 0:
        problems.append(f"apt cannot satisfy Depends: {simulated.stderr.strip()[:400]}")
    return problems


# -- one package -------------------------------------------------------------


def report(label: str, notes: list[str], problems: list[str]) -> None:
    print(f"\n== {label}")
    for note in notes:
        print(f"   note: {note}")
    for problem in problems:
        print(f"   PROBLEM: {problem}")
    print(f"   {'FAIL' if problems else 'PASS'}  ({len(problems)} problem(s))")


def check_package(
    package: Path,
    work: Path,
    table: dict,
    wanted: dict[str, str],
    icons: dict[int, bytes],
    debian_host: bool,
) -> tuple[list[str], list[str]]:
    kind = cef.kind_of(package)
    into = Path(tempfile.mkdtemp(prefix=f"{kind}-", dir=work))
    cef.unpack(package, into)
    try:
        needs, files = system_needs(into / "tree", table)
        found = package_declarations(package, into, kind)
        entries = package_entries(package, into, kind)
        described = package_metadata(package, into, kind, wanted)
        described += package_scripts(package, into, kind)
    except rpm.Refused as error:
        return [], [str(error)]
    except Unreadable as error:
        return [], [str(error)]
    notes = [f"ELF files: {files}; system libraries needed: {len(needs)}"]
    problems = [] if (into / "tree" / cef.BINARY).is_file() else [f"no {cef.BINARY}"]
    problems += judge_needs(needs, table)
    problems += check_declarations(found, table, kind)
    problems += unowned_directories(entries) + described
    problems += check_icons(into / "tree", icons)
    problems += check_licence_files(into / "tree", kind)
    problems += check_notices_file(into / "tree")
    if debian_host and kind == "deb":
        problems += check_debian_host(list(needs), found["depends"], table)
        notes.append("owners and Depends checked against this host")
    return notes, problems


# -- self-test ---------------------------------------------------------------


def self_test(work: Path) -> int:
    root = Path(tempfile.mkdtemp(prefix="selftest-", dir=work))
    failures = 0
    cases = 0

    def expect(label: str, problems: list[str], wanted: str | None) -> None:
        """A pass says nothing; a failing case has exactly its one problem."""
        nonlocal failures, cases
        cases += 1
        ok = not problems if wanted is None else len(problems) == 1 and wanted in problems[0]
        failures += not ok
        print(f"{'ok  ' if ok else 'FAIL'} {label}" + ("" if ok else f": {problems}"))

    # Real ELF files: a program, a library beside it, and one it cannot reach.
    src = root / "src"
    src.mkdir()
    (src / "lib.c").write_text("int qr_one(void) { return 1; }\n")
    (src / "main.c").write_text("int qr_one(void); int main(void) { return !qr_one(); }\n")

    def gcc(*args: str) -> None:
        subprocess.run(["gcc", *args], check=True, cwd=src)

    gcc("-shared", "-fPIC", "lib.c", "-o", "libqrdep.so.1", "-Wl,-soname,libqrdep.so.1")

    def tree(name: str, rpath: str | None, library_dir: str) -> Path:
        base = root / name
        (base / "usr/bin").mkdir(parents=True)
        (base / library_dir).mkdir(parents=True, exist_ok=True)
        (base / library_dir / "libqrdep.so.1").write_bytes((src / "libqrdep.so.1").read_bytes())
        flags = ["-Wl,--enable-new-dtags", f"-Wl,-rpath,{rpath}"] if rpath else []
        gcc("main.c", "libqrdep.so.1", "-o", str(base / cef.BINARY), *flags)
        return base

    table = {
        "libraries": [{"deb": "libc6 (>= 2.36)", "sonames": ["libc.so.6"]}],
        "rpm_floors": ["floor(64bit)"],
        "rpm_by_name": [{"requires": "byname()(64bit)"}],
        "deb_by_name": [{"requires": "deb-byname"}],
        "recommends": [{"deb": "rec-d", "rpm": "rec-r"}],
        "bundler_injected": {"deb": ["inj-d"], "rpm": ["inj-r"]},
        "loaded_by_parent": [],
    }

    def needs_of(base: Path, using: dict = table) -> list[str]:
        needs, _ = system_needs(base, using)
        return judge_needs({n: f for n, f in needs.items() if not n.startswith("ld-linux")}, using)

    good = tree("reached", "$ORIGIN/../lib/q r", "usr/lib/q r")
    expect("a library on the user's own search path is shipped", needs_of(good), None)
    expect(
        "the same library off its search path is a system need",
        needs_of(tree("elsewhere", "$ORIGIN/../lib/q r", "usr/lib/other")),
        "NEEDED libqrdep.so.1 has no table row",
    )
    expect(
        "a user with no search path reaches nothing",
        needs_of(tree("nopath", None, "usr/bin")),
        "NEEDED libqrdep.so.1 has no table row",
    )
    expect(
        "an absolute search entry is not a shipped one",
        needs_of(tree("absolute", str(src), "usr/lib/other")),
        "NEEDED libqrdep.so.1 has no table row",
    )
    parent = dict(table, loaded_by_parent=[{"file": cef.BINARY, "soname": "libqrdep.so.1"}])
    expect(
        "a loaded_by_parent entry covers its one file",
        needs_of(root / "nopath", parent),
        None,
    )
    other = dict(table, loaded_by_parent=[{"file": "usr/bin/x", "soname": "libqrdep.so.1"}])
    expect(
        "and no other file",
        needs_of(root / "nopath", other),
        "NEEDED libqrdep.so.1 has no table row",
    )
    stale = dict(
        table,
        libraries=table["libraries"] + [{"deb": "gone", "sonames": ["libgone.so.1"]}],
    )
    expect(
        "a row nothing needs", needs_of(good, stale), "libgone.so.1 is needed by no file"
    )
    broken = root / "broken"
    (broken / "usr/bin").mkdir(parents=True)
    (broken / "usr/bin/cut").write_bytes((good / cef.BINARY).read_bytes()[:100])
    try:
        system_needs(broken, table)
        expect("a truncated ELF file is unreadable", ["accepted"], None)
    except Unreadable:
        expect("a truncated ELF file is unreadable", [], None)

    control = (
        "Package: p\nDepends: libc6 (>= 2.36), inj-d, deb-byname\nRecommends: rec-d\nDescription: s\n l\n"
    )
    fields = parse_control(control)
    found = {k: relations(fields[k.capitalize()]) for k in ("depends", "recommends")}
    expect("a deb declaring the table passes", check_declarations(found, table, "deb"), None)
    expect(
        "a missing deb dependency",
        check_declarations(dict(found, depends={"inj-d", "deb-byname"}), table, "deb"),
        "depends: missing 'libc6 (>= 2.36)'",
    )
    expect(
        "a deb dependency from nowhere",
        check_declarations(dict(found, depends=found["depends"] | {"x"}), table, "deb"),
        "depends: not in the table 'x'",
    )
    expect(
        "a missing recommends",
        check_declarations(dict(found, recommends=set()), table, "deb"),
        "recommends: missing 'rec-d'",
    )
    requires = rpm_relations(
        "rpmlib(FileDigests) <= 4.6.0-1\nfloor(64bit)\nlibc.so.6()(64bit)\n"
        "byname()(64bit)\ninj-r\ninj-r\n"
    )
    rpm_found = {"depends": requires, "recommends": {"rec-r"}}
    expect("an rpm declaring the table passes", check_declarations(rpm_found, table, "rpm"), None)
    expect(
        "an rpm without its floor",
        check_declarations(
            dict(rpm_found, depends=requires - {"floor(64bit)"}), table, "rpm"
        ),
        "depends: missing 'floor(64bit)'",
    )

    base = "/usr/lib/R S"
    owned = {base: True, f"{base}/a": True, f"{base}/a/b": True, f"{base}/a/b/f": False}
    owned["/usr/bin/p"] = False
    expect("every directory under the root owned", unowned_directories(owned, base), None)
    for gone in (base, f"{base}/a"):
        expect(
            f"a directory without its entry: {gone}",
            unowned_directories({k: v for k, v in owned.items() if k != gone}, base),
            f"no directory entry: {gone}",
        )
    expect(
        "a file entry where a directory entry belongs",
        unowned_directories(dict(owned, **{f"{base}/a": False}), base),
        f"no directory entry: {base}/a",
    )
    expect("nothing under the root", unowned_directories({"/usr/bin/p": False}, base), "nothing")

    row = {"libraries": [{"deb": "a (>= 1) | b", "sonames": ["liba.so"]}]}
    expect("either alternative may own a library", judge_owners({"liba.so": "b"}, row), None)
    expect("another owner fails", judge_owners({"liba.so": "c"}, row), "owner is c")
    expect("no owner fails", judge_owners({"liba.so": None}, row), "owner is None")

    config = {"bundle": {"linux": {k: dict(v) for k, v in render(table).items()}}}
    expect("a rendered config passes", check_config(config, table), None)
    short = copy.deepcopy(config)
    short["bundle"]["linux"]["rpm"]["depends"].remove("byname()(64bit)")
    expect("a config short of one entry", check_config(short, table), "missing 'byname()(64bit)'")
    short = copy.deepcopy(config)
    short["bundle"]["linux"]["deb"]["depends"].remove("deb-byname")
    expect("a config short of a by-name .deb entry", check_config(short, table), "missing 'deb-byname'")
    expect(
        "the platform file wins over the base file",
        check_config(merge({"bundle": {"linux": {"deb": {"depends": ["old"]}}}}, config), table),
        None,
    )
    written = root / "linux.json"
    written.write_text(json.dumps({"bundle": {"resources": {"a": "b"}}}))
    write_config(written, table)
    expect("--write renders a config that passes", check_config(json.loads(written.read_text()), table), None)
    kept = json.loads(written.read_text())["bundle"].get("resources")
    expect("--write keeps the other settings", [] if kept == {"a": "b"} else ["lost"], None)

    wanted = {
        "shortDescription": "Short text",
        "longDescription": "Long text.",
        "license": "L",
        "category": "Productivity",
        "publisher": "P <p@example.invalid>",
        "name": "N",
    }
    named = {k: v for k, v in wanted.items() if k != "name"}
    good_config = {"productName": "N", "bundle": named}
    expect("good metadata in the config", check_metadata_config(good_config, {}), None)

    def with_bundle(**changes) -> dict:
        return {"productName": "N", "bundle": dict(named, **changes)}

    expect("an empty field", check_metadata_config(with_bundle(license=""), {}), "license is empty")
    for word in ("Sandboxed pages.", "Runs SAFELY.", "Your data is secure.", "Security first."):
        expect(
            f"a claim: {word}",
            check_metadata_config(with_bundle(longDescription=word), {}),
            "claim",
        )
    expect(
        "a claim in the summary",
        check_metadata_config(with_bundle(shortDescription="Safe AI"), {}),
        "bundle.shortDescription",
    )
    expect(
        "a homepage in the config",
        check_metadata_config(with_bundle(homepage=""), {}),
        "bundle.homepage",
    )
    expect(
        "a homepage in Cargo.toml",
        check_metadata_config(good_config, {"package": {"homepage": "x"}}),
        "Cargo.toml",
    )

    fields = parse_control(
        "Maintainer: P <p@example.invalid>\nDescription: Short text\n Long text.\n"
    )
    expect("a good control file", check_deb_metadata(fields, wanted), None)
    expect(
        "another maintainer",
        check_deb_metadata(dict(fields, Maintainer="quietrabbit"), wanted),
        "Maintainer",
    )
    expect("an empty Homepage field", check_deb_metadata(dict(fields, Homepage=""), wanted), "Homepage")
    expect(
        "another description",
        check_deb_metadata(dict(fields, Description="(none)\n(none)"), wanted),
        "Description",
    )
    header = {"Summary": ["Short text"], "Description": ["Long text."], "License": ["L"]}
    expect("a good rpm header", check_rpm_metadata(header, wanted), None)
    expect("an empty URL tag", check_rpm_metadata(dict(header, Url=[""]), wanted), "URL tag")
    expect("another summary", check_rpm_metadata(dict(header, Summary=["x"]), wanted), "Summary")
    entry = (
        "[Desktop Entry]\nCategories=Office;\nComment=Short text\nExec=quietrabbit\n"
        "StartupWMClass=quietrabbit\nIcon=quietrabbit\nName=N\nTerminal=false\nType=Application\n"
    )
    expect("a good desktop entry", check_desktop(entry, wanted), None)
    expect(
        "an empty category",
        check_desktop(entry.replace("Office;", ""), wanted),
        "Categories",
    )
    expect("a claim added to the entry", check_desktop(entry + "Keywords=secure;\n", wanted), "claim")

    packaging = root / "packaging"
    for relative in ("deb/postinst", "deb/postrm", "apparmor/quietrabbit"):
        (packaging / relative).parent.mkdir(parents=True, exist_ok=True)
        (packaging / relative).write_text(relative)

    def scripted(name: str) -> tuple[Path, Path]:
        control, files = root / name / "control", root / name / "tree"
        control.mkdir(parents=True)
        (files / PROFILE_IN_PACKAGE).parent.mkdir(parents=True)
        (files / PROFILE_IN_PACKAGE).write_text("apparmor/quietrabbit")
        for member in ("control", "md5sums", *DEB_SCRIPTS):
            (control / member).write_text(f"deb/{member}")
            (control / member).chmod(0o755)
        return control, files

    control, files = scripted("exact")
    expect("the repo's scripts and profile pass", check_deb_scripts(control, files, packaging), None)
    control, files = scripted("edited")
    (control / "postinst").write_text("deb/postinst\ncurl x\n")
    expect("an edited postinst", check_deb_scripts(control, files, packaging), "postinst: not the")
    control, files = scripted("preinst")
    (control / "preinst").write_text("x")
    expect("an extra script", check_deb_scripts(control, files, packaging), "control members")
    control, files = scripted("mode")
    (control / "postrm").chmod(0o644)
    expect("a script not executable", check_deb_scripts(control, files, packaging), "executable")
    control, files = scripted("profile")
    (files / PROFILE_IN_PACKAGE).write_text("flags=(complain)")
    expect("another profile", check_deb_scripts(control, files, packaging), "not the repository's")
    control, files = scripted("two")
    (files / "etc/apparmor.d").mkdir(parents=True)
    (files / "etc/apparmor.d/x").write_text("x")
    expect("a second AppArmor file", check_deb_scripts(control, files, packaging), "another")
    clean = root / "clean/usr/lib"
    clean.mkdir(parents=True)
    (clean / "libapparmor.so.1").write_text("x")
    expect("libapparmor is not a profile", check_no_apparmor(root / "clean"), None)
    expect("an AppArmor file elsewhere", check_no_apparmor(root / "exact/tree"), "carries")
    expect("a scriptlet", check_no_apparmor(root / "clean", "postinstall scriptlet"), "scriptlet")

    scripts_config = {
        "bundle": {
            "linux": {
                "deb": {
                    "postInstallScript": "../packaging/linux/deb/postinst",
                    "postRemoveScript": "../packaging/linux/deb/postrm",
                    "files": {
                        f"/{PROFILE_IN_PACKAGE}": "../packaging/linux/apparmor/quietrabbit",
                        f"/{DEB_COPYRIGHT}": f"../{NOTICE_SOURCE}",
                    },
                }
            }
        }
    }
    expect("the .deb-only script settings pass", check_script_config(scripts_config), None)
    for label, change, wanted_text in (
        ("an rpm script", {"rpm": {"postInstallScript": "x"}}, "rpm.postInstallScript"),
        ("a preinst", {"deb": {"preInstallScript": "x"}}, "deb.preInstallScript"),
        ("no postrm", {"deb": {"postRemoveScript": None}}, "deb.postRemoveScript"),
        ("the profile in the AppImage", {"appimage": {"files": {"etc/apparmor.d/q": "y"}}}, "appimage"),
    ):
        expect(label, check_script_config(merge(scripts_config, {"bundle": {"linux": change}})), wanted_text)

    licensed = root / "licence-repo"
    for source in LICENCE_FILES.values():
        (licensed / source).parent.mkdir(parents=True, exist_ok=True)
        (licensed / source).write_text(source)

    def shipped(name: str, *extra: str) -> Path:
        base = root / name
        for packaged, source in [*LICENCE_FILES.items(), *((p, NOTICE_SOURCE) for p in extra)]:
            (base / packaged).parent.mkdir(parents=True, exist_ok=True)
            (base / packaged).write_text(source)
        return base

    licence, notice = LICENCE_FILES
    expect("the licence files pass", check_licence_files(shipped("lic"), "rpm", licensed), None)
    base = shipped("lic-deb", DEB_COPYRIGHT)
    expect("the .deb's copyright file passes", check_licence_files(base, "deb", licensed), None)
    expect(
        "a .deb without it",
        check_licence_files(shipped("lic-nodoc"), "deb", licensed),
        f"{DEB_COPYRIGHT}: not in the package",
    )
    base = shipped("lic-gone")
    (base / licence).unlink()
    expect("no LICENSE", check_licence_files(base, "appimage", licensed), "not in the package")
    base = shipped("lic-edited")
    (base / notice).write_text("x")
    expect("another notice", check_licence_files(base, "rpm", licensed), "not the repository's")

    resources = {f"../{source}": Path(p).name for p, source in LICENCE_FILES.items()}
    expect("the licence resources pass", check_licence_config({"bundle": {"resources": resources}}), None)
    expect(
        "no LICENSE resource",
        check_licence_config({"bundle": {"resources": dict(resources, **{"../LICENSE": "x"})}}),
        "'../LICENSE'",
    )

    source, name = NOTICES_RESOURCE
    ships = {"bundle": {"resources": {source: name}}}
    empty = {"bundle": {"resources": {}}}
    expect("the notices overlay passes", check_notices_config(empty, ships), None)
    expect("no notices resource", check_notices_config(empty, empty), "not shipped")
    expect("the notices in the everyday config", check_notices_config(ships, ships), "named without")
    base = root / "notices"
    expect("no notices file", check_notices_file(base), "not in the package")
    (base / NOTICES_IN_PACKAGE).parent.mkdir(parents=True, exist_ok=True)
    (base / NOTICES_IN_PACKAGE).write_text(
        "Quiet Rabbit 1.0.0: third-party notices\nPackage target: x86_64-pc-windows-msvc\n"
    )
    expect("the Windows notices", check_notices_file(base), "not the Linux notices")
    (base / NOTICES_IN_PACKAGE).write_text(
        "Quiet Rabbit 1.0.0: third-party notices\nPackage target: x86_64-unknown-linux-gnu\n\nx\n"
    )
    expect("the Linux notices pass", check_notices_file(base), None)

    def png(size: int, colour: int = 6, height: int | None = None) -> bytes:
        """As much of a PNG as the checks read."""
        return b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" + struct.pack(
            ">IIBB", size, height or size, 8, colour
        )

    source = root / "icon-source"
    source.mkdir()
    listed = [f"{size}.png" for size in (256, 32, 64, 128, 512)] + ["a.ico", "a.icns"]
    for name in listed:
        (source / name).write_bytes(png(int(name[:-4])) if name.endswith(".png") else b"x")

    def icon_config(names: list[str]) -> list[str]:
        return check_icon_config({"bundle": {"icon": names}}, source)

    expect("the full icon list passes", icon_config(listed), None)
    expect("a listed file that is not there", icon_config(listed + ["gone.png"]), "no file gone.png")
    expect("an empty icon list", icon_config([])[:1], "PNG sizes []")
    expect("a size left out", icon_config([n for n in listed if n != "64.png"]), "PNG sizes")
    expect("a small window icon first", icon_config(["32.png", "256.png", *listed[2:]]), "first PNG")
    expect("no .ico", icon_config([n for n in listed if n != "a.ico"]), "no .ico")
    expect("no .icns", icon_config([n for n in listed if n != "a.icns"]), "no .icns")
    for label, data in (("no alpha", png(64, colour=2)), ("not square", png(64, height=32))):
        (source / "64.png").write_bytes(data)
        expect(f"a PNG with {label}", icon_config(listed), "square RGBA")
    (source / "64.png").write_bytes(b"GIF89a")
    expect("a file that is no PNG", icon_config(listed), "not a PNG")
    (source / "64.png").write_bytes(png(64))
    icons = icon_files({"bundle": {"icon": listed}}, source)

    def iconed(name: str, link: str | None = "Q R.png") -> Path:
        base = root / name
        for size, data in icons.items():
            folder = base / f"usr/share/icons/hicolor/{size}x{size}/apps"
            folder.mkdir(parents=True)
            (folder / f"{BINARY_NAME}.png").write_bytes(data)
        (base / "Q R.png").write_bytes(icons[512])
        if link is not None:
            (base / ".DirIcon").symlink_to(link)
        return base

    small = f"usr/share/icons/hicolor/32x32/apps/{BINARY_NAME}.png"
    expect("the five icons pass", check_icons(iconed("icons"), icons), None)
    base = iconed("icon-gone")
    (base / small).unlink()
    expect("an icon left out of the package", check_icons(base, icons), "not in the package")
    base = iconed("icon-other")
    (base / small).write_bytes(png(32) + b"x")
    expect("another icon under the name", check_icons(base, icons), "not the repository's")
    base = iconed("icon-extra")
    (base / "usr/share/icons/hicolor/32x32/apps" / f"{BINARY_NAME}.svg").write_text("x")
    expect("an unlisted icon", check_icons(base, icons), "does not list")
    expect("a relative .DirIcon passes", check_dir_icon(iconed("dir"), icons), None)
    expect("no .DirIcon", check_dir_icon(iconed("dir-none", None), icons), "not a link")
    absolute = str(root / "dir" / "Q R.png")
    expect("an absolute .DirIcon", check_dir_icon(iconed("dir-abs", absolute), icons), "absolute")
    expect("a .DirIcon out of the image", check_dir_icon(iconed("dir-out", "../dir/Q R.png"), icons), "inside")
    expect("a dangling .DirIcon", check_dir_icon(iconed("dir-gone", "gone.png"), icons), "inside")
    expect("a .DirIcon to a small icon", check_dir_icon(iconed("dir-small", small), icons), "largest")

    print(f"self-test: {cases} cases, {failures} failure(s); files left in {root}")
    return 1 if failures else 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("packages", nargs="*", type=Path)
    parser.add_argument("--work-dir", type=Path, help="where packages are unpacked")
    parser.add_argument("--config", action="store_true", help="check the Tauri configuration")
    parser.add_argument("--write", action="store_true", help="with --config: render the lists")
    parser.add_argument("--debian-host", action="store_true")
    parser.add_argument("--appimage-only", action="store_true",
                        help="the job that builds no .deb or .rpm")  # fmt: skip
    parser.add_argument("--print-depends", action="store_true", help="the .deb's Depends line")
    parser.add_argument("--self-test", action="store_true")
    args = parser.parse_args()

    if args.write and not args.config:
        parser.error("--write needs --config")
    table = load_table()
    if args.print_depends:
        wanted_lists = render(table)["deb"]["depends"] + table["bundler_injected"]["deb"]
        print(", ".join(wanted_lists))
        return 0
    if args.config:
        if args.packages or args.self_test:
            parser.error("--config takes no packages and no --self-test")
        if args.write:
            write_config(LINUX_CONFIG, table)
        config = merged_config(BASE_CONFIG, LINUX_CONFIG)
        problems = check_config(config, table)
        problems += check_metadata_config(config, tomllib.loads(CARGO_MANIFEST.read_text()))
        problems += check_script_config(config)
        problems += check_icon_config(config, BASE_CONFIG.parent)
        problems += check_licence_config(config)
        problems += check_notices_config(config, json.loads(NOTICES_CONFIG.read_text()))
        report("Tauri configuration", [], problems)
        return 1 if problems else 0

    if args.work_dir is None:
        parser.error("--work-dir is required")
    work = args.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=True)
    if args.self_test:
        return self_test(work)
    if not args.packages:
        parser.error("no packages given")

    config = merged_config(BASE_CONFIG, LINUX_CONFIG)
    wanted = metadata_of(config)
    icons = icon_files(config, BASE_CONFIG.parent)
    failed = False
    checked = 0
    for package in args.packages:
        package = package.resolve()
        if cef.kind_of(package) == "appimage":
            into = Path(tempfile.mkdtemp(prefix="appimage-", dir=work))
            cef.unpack(package, into)
            problems = check_no_apparmor(into / "tree")
            problems += check_icons(into / "tree", icons)
            problems += check_dir_icon(into / "tree", icons)
            problems += check_licence_files(into / "tree", "appimage")
            problems += check_notices_file(into / "tree")
            report(package.name, ["an AppImage declares no dependencies"], problems)
            failed = failed or bool(problems)
            continue
        checked += 1
        notes, problems = check_package(package, work, table, wanted, icons, args.debian_host)
        report(package.name, notes, problems)
        failed = failed or bool(problems)
    if not checked and not args.appimage_only:
        print("no .deb or .rpm was checked")
        return 1
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
