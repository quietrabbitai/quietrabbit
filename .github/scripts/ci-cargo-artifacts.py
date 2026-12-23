#!/usr/bin/env python3
"""Prints the files cargo linked, from `--message-format=json` output
(items.id=700: the macOS job names what the linkage check reads).

    ci-cargo-artifacts.py <messages.json>... -- <wanted>...

A <wanted> is kind:target-name, where kind is bin, test, lib-test (the library's
unit tests) or cdylib. Each must match exactly one file, or nothing is printed
and the exit status is 1: a file that was not found is never a file that passed.
"""

import json
import sys


def files(message: dict) -> list[tuple[str, str]]:
    """(kind:name, path) of everything one compiler-artifact message linked."""
    if message.get("reason") != "compiler-artifact":
        return []
    name = message["target"]["name"]
    kinds = message["target"]["kind"]
    testing = message["profile"]["test"]
    found = []
    executable = message.get("executable")
    if executable:
        if "bin" in kinds and not testing:
            found.append((f"bin:{name}", executable))
        elif "test" in kinds:
            found.append((f"test:{name}", executable))
        elif "lib" in kinds or "rlib" in kinds or "cdylib" in kinds:
            found.append((f"lib-test:{name}", executable))
    elif "cdylib" in kinds and not testing:
        found += [
            (f"cdylib:{name}", path)
            for path in message["filenames"]
            if path.endswith((".dylib", ".so"))
        ]
    return found


def main() -> int:
    arguments = sys.argv[1:]
    if "--" not in arguments:
        print(__doc__, file=sys.stderr)
        return 1
    split = arguments.index("--")
    inputs, wanted = arguments[:split], arguments[split + 1 :]
    found: dict[str, set[str]] = {}
    for path in inputs:
        with open(path, encoding="utf-8") as lines:
            for line in lines:
                for key, file in files(json.loads(line)):
                    found.setdefault(key, set()).add(file)
    paths = []
    for key in wanted:
        matches = sorted(found.get(key, ()))
        if len(matches) != 1:
            print(f"expected one {key}, found {matches}", file=sys.stderr)
            return 1
        paths.append(matches[0])
    if not paths:
        print("nothing was asked for", file=sys.stderr)
        return 1
    print("\n".join(paths))
    return 0


if __name__ == "__main__":
    sys.exit(main())
