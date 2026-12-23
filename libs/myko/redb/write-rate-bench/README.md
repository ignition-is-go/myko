# Write-rate benchmark

This benchmark measures how fast the `myko-redb` journal layout accepts events,
how much space it uses, and how long it takes to open and replay. It runs the
Postgres insert pattern of `libs/myko/server/src/postgres.rs` on `main` beside
it.

The crate is its own Cargo workspace, so the Postgres client stays out of the
main lockfile. All data is synthetic.

## What each command writes

- `run` writes `myko_events` and `myko_event_origins` with the same encodings
  and checks as `RedbJournal::append`, plus a latest-value table keyed by
  `(type, id)`. `RedbJournal` commits one event at a time and has no latest
  table, so this path uses raw redb.
- `journal` calls `RedbJournal::append` itself.
- `commands` runs `NodeHandle::admit` and `NodeHandle::commit`, and counts the
  journal events that each command appends.
- `postgres` runs `insert_event_batch` against schema version 11, triggers
  included. `--complete true` adds `record_completions`.
- `fsync` writes a block and calls `fdatasync`, which is the disk's floor.

Each event is one `EventEnvelope` that carries one entity change. The `small`
mix uses 300-byte items and `medium` uses 2 KB items. The `mixed` mix is 89%
300 B, 10% 2 KB, and 1% 100 KB. Updates pick one of 100,000 entities at random.

## Run it

You need `systemd-run --user`, GNU `dd`, `fincore`, and the Postgres server
binaries on `PATH`. The data directory must be on a real disk. The full matrix
takes several hours and about 150 GB.

```sh
export CARGO_TARGET_DIR=/mnt/tank/targets/redb-write-rate
cargo build --release
python3 bench.py fill rates producers modes space replay \
  --dir /mnt/tank/bench/redb-write-rate --results results/<date>.jsonl
python3 bench.py summary --results results/<date>.jsonl
```

Pass `--disk <name>` to the binary when the data is not on `nvme0n1`. The runner
does not delete the data directory.

Run `fill` before `rates`, `producers`, `modes`, or `aged`. It grows each store
past the 4 GB memory limit that the write runs share.

`results/2026-12-22.jsonl` has five rounds of `rates`, `producers`, and `modes`.
Its `replay` and `space` rows come from a shorter run, so it has no journal of
more than one million events:

```sh
python3 bench.py replay space --replay-events 1000000 --rounds 2 --secs 8 \
  --quiet-wait 0 --results results/2026-12-22.jsonl
```

## Signing cost

`signing.sh` measures what it costs to sign, hash-chain and check each entry
(see `src/signing.rs` for the entry layout). It runs:

- `micro`: one thread hashes, signs and checks entries of `--size` bytes.
- `batch-verify`: checks a run of `--n` entries of one chain with one Ed25519
  batch or one at a time, and proves a broken entry fails the batch.
- `run --sign entry|group|off`: the write shapes above, with each entry
  signed, with one signature per commit over a chained head, or unsigned. The
  run reads every entry back and checks the chain and signatures.
- `catchup`: a node receives `--entries` from `--writers` chains and checks them
  with `--threads` workers in runs of `--chunk`, optionally storing each run in
  one durable commit (`--store true --db <path>`). It reads back and checks
  what it stored.

```sh
CARGO_TARGET_DIR=... ./signing.sh /path/to/scratch results.jsonl 5
```
