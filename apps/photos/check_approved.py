"""Fails when Rust source of the photo app uses a declaration or call the model retires.

The terms come from apps/docs-site/retired.py, which the docs page checker reads too.
apps/photos/examples is left out: it is the Leptos demo of the retired runtime, on fixture types,
and is not part of the photo app.
"""
import os
import sys

app = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(app, "..", "docs-site"))
from retired import SOURCE  # noqa: E402

EXCLUDED = [os.path.join(app, "examples")]

found = []
for root, dirs, files in os.walk(app):
    dirs[:] = [d for d in dirs if os.path.join(root, d) not in EXCLUDED and d != "target"]
    for name in files:
        if not name.endswith(".rs"):
            continue
        path = os.path.join(root, name)
        with open(path, errors="ignore") as f:
            for number, line in enumerate(f, 1):
                for term in SOURCE:
                    if term in line:
                        found.append(f"{os.path.relpath(path, os.path.join(app, '..', '..'))}:{number}: {term!r}")
for line in found:
    print("RETIRED", line)
print(f"{len(found)} retired terms under apps/photos, apps/photos/examples excluded")
sys.exit(1 if found else 0)
