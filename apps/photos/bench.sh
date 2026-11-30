#!/usr/bin/env bash
# Federation baseline: builds the bench in release, runs it, appends one dated JSON line to bench-results.jsonl.
# Usage: apps/photos/bench.sh [reps] [label]
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
repo="$(cd "$here/../.." && pwd)"
reps="${1:-3}"
label="${2:-}"
cd "$repo"
out="$repo/target/federation-bench.json"
# Journals go under TMPDIR; set it to a directory on disk to measure off tmpfs.
PHOTOS_BENCH_OUT="$out" PHOTOS_BENCH_REPS="$reps" timeout 3600 \
  cargo test --release -p myko-photos-harness --test measure -- --ignored --nocapture
commit="$(git rev-parse --short HEAD)"
dirty="$(git status --porcelain | wc -l)"
printf '{"date":"%s","commit":"%s","dirty_files":%s,"label":"%s","result":%s}\n' \
  "$(date -Iseconds)" "$commit" "$dirty" "$label" "$(cat "$out")" >>"$here/bench-results.jsonl"
echo "appended to $here/bench-results.jsonl"
