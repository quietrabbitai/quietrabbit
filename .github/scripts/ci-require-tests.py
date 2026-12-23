#!/usr/bin/env python3
"""items.id=700. A cargo test filter that matches nothing passes; this does not.

    ci-require-tests.py <output of `cargo test ... -- --list`> <prefix>...
    ci-require-tests.py --self-test

Prints how many tests each prefix names and fails if any names none.
"""

import sys
from pathlib import Path


def count(listing: str, prefix: str) -> int:
    """The lines `<prefix>...: test` of a test list."""
    return sum(
        1
        for line in listing.splitlines()
        if line.startswith(prefix) and line.endswith(": test")
    )


def check(listing: str, prefixes: list[str]) -> bool:
    found = True
    for prefix in prefixes:
        number = count(listing, prefix)
        print(f"{prefix} {number} tests")
        found = found and number > 0
    return found and bool(prefixes)


def self_test() -> int:
    listing = "a::tests::one: test\r\na::tests::two: test\nb::c: benchmark\n\n2 tests, 1 benchmark\n"
    cases = [
        (["a::"], True),
        (["a::", "missing::"], False),
        # A benchmark is not a test, and a prefix is not a substring.
        (["b::"], False),
        (["tests::"], False),
        ([], False),
    ]
    failed = [prefixes for prefixes, want in cases if check(listing, prefixes) != want]
    if count(listing, "a::") != 2:
        failed.append("count")
    if failed:
        print(f"self-test FAILED: {failed}", file=sys.stderr)
        return 1
    print("self-test passed")
    return 0


def main(args: list[str]) -> int:
    if args == ["--self-test"]:
        return self_test()
    if len(args) < 2:
        print(__doc__, file=sys.stderr)
        return 2
    listing = Path(args[0]).read_text(encoding="utf-8", errors="replace")
    if not check(listing, args[1:]):
        print("a test filter names no test", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
