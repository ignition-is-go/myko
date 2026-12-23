#!/usr/bin/env bash
# Runs the signing-cost matrix. Every side alternates within each repeat, so
# machine load drifts across all sides alike.
# Usage: signing.sh <scratch dir> <results.jsonl> [repeats]
set -euo pipefail
ulimit -c 0
dir=$1
out=$2
repeats=${3:-5}
bin=${CARGO_TARGET_DIR:-target}/release/myko-redb-write-rate
mkdir -p "$dir"

for _ in $(seq "$repeats"); do
  for size in 200 1024 16384; do
    "$bin" micro --size "$size" >>"$out"
  done
  for n in 100 1000; do
    "$bin" batch-verify --n "$n" >>"$out"
  done
done

for _ in $(seq "$repeats"); do
  for shape in "alone 1 1" "alone 100 1" "grouped 1000 16" "grouped 1000 64"; do
    read -r writer batch producers <<<"$shape"
    for sign in off entry group; do
      rm -f "$dir/run.redb"
      "$bin" run --db "$dir/run.redb" --writer "$writer" --batch "$batch" \
        --producers "$producers" --sign "$sign" --secs 10 >>"$out"
    done
  done
done
rm -f "$dir/run.redb"

for _ in $(seq "$repeats"); do
  for threads in 1 2 4 8 12 24; do
    for batch in false true; do
      "$bin" catchup --entries 300000 --threads "$threads" --batch "$batch" >>"$out"
    done
  done
done

for _ in $(seq "$repeats"); do
  for threads in 1 24; do
    for batch in false true; do
      for store in false true; do
        "$bin" catchup --entries 1000000 --writers 10 --threads "$threads" \
          --batch "$batch" --store "$store" --db "$dir/catchup.redb" >>"$out"
      done
    done
  done
done
