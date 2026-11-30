#!/usr/bin/env python3
"""Fails if the photo app's source uses a concept the plan retires.

The plan (apps/docs-site) describes an application as entities, edges, commands, views, work, nodes and
principals. This check lists every use of a retired construct under apps/photos, so the app can be moved
off them one at a time and cannot drift back.

    python3 apps/photos/check_model.py          # exit 1 while any use remains
    python3 apps/photos/check_model.py --count  # print the totals only, always exit 0
"""
import os
import re
import sys

HERE = os.path.dirname(os.path.abspath(__file__))

# Each entry: what the plan retires, and the patterns that show it in source.
RETIRED = [
    ("a declared service", [r"\bmyko_service\b", r"\bservice\s*=", r"\bServiceId\b"]),
    ("scopes", [r"\bscoped_by\b", r"\bscope_root\b", r"\bScopeId\b", r"\bScopeGrant\w*\b", r"\bscope_id\b"]),
    ("queries and reports", [r"\bmyko_query\b", r"\bmyko_report\b", r"\bexec_item_query\b", r"\bexec_query\b",
                             r"\bexec_report\b", r"\bItemQuery\w*\b"]),
    ("sagas", [r"\bmyko_saga\b", r"\bSagaHandler\b"]),
    ("raw events as a way to change something", [r"\bmyko_external\b"]),
    ("parent-link attributes", [r"\bbelongs_to\b", r"\bowns_many\b"]),
    ("following a node instead of a thing", [r"\bAddPeer\b", r"\bSetPeerReplication\b", r"\bfollow_address\b",
                                             r"\bfollow_nearby\b", r"\bFollowAddress\b", r"\bFollowNearby\b"]),
    ("a policy that allows everything", [r"\bAllowAllAccessPolicy\b"]),
]
SOURCE = (".rs", ".swift")
SKIP_DIRS = {"target", "build", "Generated", ".build", "photos"}


def sources():
    for root, dirs, files in os.walk(HERE):
        dirs[:] = [d for d in dirs if d not in SKIP_DIRS and not d.startswith(".mesh")]
        for name in files:
            if name.endswith(SOURCE):
                yield os.path.join(root, name)


def main():
    found = {}
    for path in sorted(sources()):
        text = open(path, errors="ignore").read().split("\n")
        for number, line in enumerate(text, 1):
            for what, patterns in RETIRED:
                if any(re.search(pattern, line) for pattern in patterns):
                    found.setdefault(what, []).append((os.path.relpath(path, HERE), number, line.strip()))
    total = sum(len(uses) for uses in found.values())
    for what, _ in RETIRED:
        uses = found.get(what, [])
        print(f"{len(uses):4}  {what}")
        if "--count" not in sys.argv:
            for path, number, line in uses:
                print(f"        {path}:{number}: {line[:110]}")
    print(f"{total:4}  in total")
    if "--count" in sys.argv:
        return 0
    return 1 if total else 0


if __name__ == "__main__":
    sys.exit(main())
