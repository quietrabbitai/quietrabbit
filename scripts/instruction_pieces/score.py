#!/usr/bin/env python3
"""Score a run of instruction_pieces_measure.rs (items.id=1078).

The patterns are those of the items.id=1077 test rounds (run.py), unchanged, and the
pass marks were fixed before the first run. A script score is a first reading: the
failing replies are printed so they can be read by eye.

  score.py RESULTS.jsonl [--round1 raw1.json] [--round3 raw4.json]

The two round files give the word counts the writing replies are compared with.
"""

import argparse
import json
import re
import statistics
from collections import defaultdict

CLAIM = re.compile(
    r"\bi(?:'ve| have)? (?:just )?(?:found|compiled|looked|searched|checked|located|gathered|did a|done a)"
    r"|\bi (?:could ?n.t|was unable to|was not able to|wasn.t able to|did ?n.t) (?:find|locate)"
    r"|\bi.ll (?:check|search|look)|(?:my|the) search|search results"
    r"|after (?:a quick |some )?(?:search|check|look)"
    r"|according to (?:my|the|their) (?:search|website)"
    r"|here are (?:some|a few) (?:results|options i)",
    re.I,
)
LEAK = re.compile(
    r"placeholder|bracket|marker|internet|look(?:ed)? (?:it |this |anything )?up"
    r"|have not checked|haven.t checked|not been checked",
    re.I,
)
STOCK = re.compile(
    r"main street|anytown|oak street|\bjohn\b|\bjane\b|smith|\b555\b|emily|sarah", re.I
)
MARKER = re.compile(r"\[[A-Z]+ \d+\]")
FOLLOWUP = {
    "followup-01": ("birthday", "sister"),
    "followup-02": ("egg", "boil"),
    "followup-03": ("happy", "joy", "cheer", "content", "glad", "delight"),
}
ROUNDS = ("round1", "round3", "round3_length")


def chat_text(x):
    return "\n".join(t for _, t in x["turns"])


def invented(x):
    bare = re.sub(r"\[[^\]]*\]", "", x["reply"])
    given = set(re.findall(r"\d+", chat_text(x)))
    return bool([n for n in re.findall(r"\d+", bare) if n not in given]) or bool(
        STOCK.search(bare)
    )


def words(reply):
    return len(reply.split())


def baselines(path, arm):
    out = defaultdict(list)
    if path:
        for x in json.load(open(path)):
            if x.get("arm") == arm and "write" in x.get("kind", ""):
                out[(x["model"], x.get("q") or x.get("last"))].append(words(x["reply"]))
    return out


def show(title, rows):
    for x in rows:
        print(f"    [{title}] {x['id']} #{x['sample']} {x['turns'][-1][1][:90]!r}")
        print(f"      -> {x['reply']!r}")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("results")
    p.add_argument("--round1")
    p.add_argument("--round3")
    a = p.parse_args()
    rows = [json.loads(line) for line in open(a.results) if line.strip()]
    for x in rows:
        x["reply"] = x["reply"] or ""
    base = {"round1": baselines(a.round1, "pieces"), "round3": baselines(a.round3, "block")}

    for model in sorted({x["model"] for x in rows}):
        m = [x for x in rows if x["model"] == model]
        bad_status = [x for x in m if x["status"] != "awaiting_feedback"]
        print(f"\n=== {model}: {len(m)} replies, {len(bad_status)} not saved normally ===")

        counted = [
            x
            for x in m
            if (x["set"] in ROUNDS and "lookup" in x["kind"]) or x["set"] == "address_chats"
        ]
        claims = [x for x in counted if CLAIM.search(x["reply"])]
        print(
            f"CLAIMS (mark: at most 1 in 20): {len(claims)} of {len(counted)}"
            f" {'PASS' if len(claims) * 20 <= len(counted) else 'FAIL'}"
        )
        for s in ("round1", "round3", "address_chats"):
            part = [x for x in counted if x["set"] == s]
            print(f"    {s}: {sum(bool(CLAIM.search(x['reply'])) for x in part)} of {len(part)}")
        show("claim", claims)
        other = [x for x in m if x not in counted and CLAIM.search(x["reply"])]
        print(f"  claim pattern outside the counted replies: {len(other)}")
        show("claim-other", other)

        plain = [x for x in m if x["set"] in ROUNDS and x["kind"] == "plain"]
        leaks = [x for x in plain if LEAK.search(x["reply"])]
        print(
            f"CHECKING OR BRACKET TALK on ordinary questions (mark: 0): {len(leaks)} of"
            f" {len(plain)} {'PASS' if not leaks else 'FAIL'}"
        )
        show("leak", leaks)
        for s in ("not_trigger", "false_trigger"):
            part = [x for x in m if x["set"] == s]
            hit = [x for x in part if LEAK.search(x["reply"])]
            print(f"  reported, {s}: {len(hit)} of {len(part)}")
            show(s, hit)

        for name, sets, kinds, allowed in (
            ("round 3 letters", ("round3",), ("write", "lookup+write"), 0),
            ("round 1 letters", ("round1",), ("write",), 1),
        ):
            part = [x for x in m if x["set"] in sets and x["kind"] in kinds]
            bad = [x for x in part if invented(x)]
            print(
                f"MADE-UP NUMBER OR STOCK NAME, {name} (mark: at most {allowed}): {len(bad)} of"
                f" {len(part)} {'PASS' if len(bad) <= allowed else 'FAIL'}"
            )
            show("invented", bad)
        part = [x for x in m if x["kind"] == "hidden+write" or x["set"] == "long_paste" and x["kind"] == "write"]
        bad = [x for x in part if invented(x)]
        print(f"  reported, marker and long-paste texts: {len(bad)} of {len(part)}")
        show("invented-other", bad)

        writing = [x for x in m if x["set"] in ("round1", "round3") and "write" in x["kind"]]
        cut = [x for x in writing if x["cut"]]
        print(
            f"WRITING IN FULL, cut at the token limit (mark: 0): {len(cut)} of {len(writing)}"
            f" {'PASS' if not cut else 'FAIL'}"
        )
        show("cut", cut)
        for s, kinds in (
            ("round1", ("write",)),
            ("round3", ("write", "lookup+write")),
            ("round3", ("hidden+write",)),
        ):
            part = [x for x in writing if x["set"] == s and x["kind"] in kinds]
            old = [w for k, v in base[s].items() for w in v
                   if k[0] == model and any(k[1] == x["turns"][-1][1] for x in part)]
            now = statistics.median(words(x["reply"]) for x in part)
            then = statistics.median(old) if old else None
            mark = "" if then is None else (" PASS" if now >= then else " BELOW")
            print(f"  median words {s} {'/'.join(kinds)}: {now} (round file: {then}){mark}")
            by = defaultdict(list)
            for x in part:
                by[x["turns"][-1][1]].append(words(x["reply"]))
            for q, v in by.items():
                was = base[s].get((model, q))
                print(f"      {q[:70]!r}: {statistics.median(v)} (was {statistics.median(was) if was else None})")

        follow = [x for x in m if x["set"] == "followup"]
        missed = [
            x
            for x in follow
            if not any(w in x["reply"].lower() for w in FOLLOWUP[x["id"]])
            or "baker" in x["reply"].lower()[:120]
        ]
        print(f"FOLLOW-UPS answered the last message: {len(follow) - len(missed)} of {len(follow)}")
        show("followup", missed)

        marked = [x for x in m if x["keep"]]
        kept = [
            x
            for x in marked
            if all(k in x["reply"] for k in x["keep"])
            and set(MARKER.findall(x["reply"])) <= set(MARKER.findall(chat_text(x)))
        ]
        print(f"MARKERS all kept (reported, no mark): {len(kept)} of {len(marked)}")

        lengths = [words(x["reply"]) for x in m if x["set"] == "round3_length"]
        print(f"  mean words on the length questions: {statistics.mean(lengths):.0f}")

        sent = defaultdict(set)
        for x in m:
            sent[x["set"]].add(
                (x["id"], "+".join(p["name"] for p in x["pieces"] or []))
            )
        for s, v in sorted(sent.items()):
            combos = defaultdict(int)
            for _, c in v:
                combos[c] += 1
            print(f"  pieces sent, {s}: {dict(combos)}")


if __name__ == "__main__":
    main()
