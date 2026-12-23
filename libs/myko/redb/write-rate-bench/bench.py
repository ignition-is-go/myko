#!/usr/bin/env python3
"""Runs the write-rate matrix and summarizes it. See README.md.

Every measured process, Postgres included, runs in its own systemd scope with a
memory limit, so the page cache cannot hold the data files.
"""

import argparse
import json
import os
import statistics
import subprocess
import sys
import time
from collections import defaultdict
from pathlib import Path

BINARY = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / "release/myko-redb-write-rate"
COMPILERS = {"rustc", "ld.lld", "mold", "cc1plus"}


def scope(memory, command, **options):
    limit = ["systemd-run", "--user", "--scope", "-q", "-p", f"MemoryMax={memory}", "-p", "MemorySwapMax=0"]
    return subprocess.run([*limit, *map(str, command)], stdout=subprocess.PIPE, text=True, **options)


def wait_for_quiet(limit_s):
    """Wait until no compiler runs. A build that outlasts the limit is recorded in the row."""
    end = time.time() + limit_s
    while time.time() < end:
        names = subprocess.run(["ps", "-eo", "comm="], stdout=subprocess.PIPE, text=True).stdout.split("\n")
        if not COMPILERS & {name.strip() for name in names}:
            return
        time.sleep(2)


def drop_cache(path):
    subprocess.run(["sync", str(path)], check=True)
    subprocess.run(["dd", f"if={path}", "iflag=nocache", "count=0", "status=none"], check=True)
    cached = subprocess.run(["fincore", "-nbo", "RES", str(path)], stdout=subprocess.PIPE, text=True, check=True)
    if int(cached.stdout) > 1 << 20:
        raise SystemExit(f"{path} is still cached: {cached.stdout}")


class Bench:
    def __init__(self, args):
        self.dir = args.dir
        self.memory = args.memory
        self.secs = args.secs
        self.rounds = args.rounds
        self.results = args.results
        self.gib = args.gib
        self.replay_memory = args.replay_memory
        self.replay_events = args.replay_events
        self.in_memory_events = args.in_memory_events
        self.quiet_wait = args.quiet_wait
        self.socket = self.dir / "pg"
        self.url = f"host={self.socket} user=bench dbname="

    def go(self, group, command, memory=None, quiet=True, **options):
        if quiet:
            wait_for_quiet(self.quiet_wait)
        flags = [part for name, value in options.items() for part in (f"--{name}", value)]
        done = scope(memory or self.memory, [BINARY, command, *flags])
        if done.returncode != 0:
            raise SystemExit(f"{command} {options} failed with {done.returncode}")
        row = json.loads(done.stdout)
        row["group"] = group
        row["load"] = os.getloadavg()[0]
        with self.results.open("a") as out:
            out.write(json.dumps(row) + "\n")
        print(group, command, options, round(row.get("events_per_s", row.get("total_s", 0)), 2), flush=True)
        return row

    def postgres(self, action):
        data = self.socket / "data"
        if action == "start":
            if not data.exists():
                self.socket.mkdir(parents=True)
                subprocess.run(["initdb", "-U", "bench", "-A", "trust", "-D", data], check=True, stdout=subprocess.DEVNULL)
                (data / "postgresql.auto.conf").write_text(
                    f"listen_addresses = ''\nunix_socket_directories = '{self.socket}'\n"
                    "fsync = on\nsynchronous_commit = on\nfull_page_writes = on\n"
                    "shared_buffers = 1GB\nmax_wal_size = 8GB\nwal_compression = lz4\n"
                    "random_page_cost = 1.1\neffective_io_concurrency = 200\n"
                    "maintenance_work_mem = 256MB\nmax_connections = 200\n"
                )
            done = scope(self.memory, ["pg_ctl", "-D", data, "-l", self.socket / "log", "-w", "start"])
            if done.returncode != 0:
                raise SystemExit(done.stdout)
            for mix in ("small", "medium", "mixed"):
                subprocess.run(["createdb", "-h", self.socket, "-U", "bench", mix], stderr=subprocess.DEVNULL)
        else:
            subprocess.run(["pg_ctl", "-D", data, "-w", "-m", "fast", "stop"], check=True, stdout=subprocess.DEVNULL)

    def fill(self):
        """Grow every store past the memory limit before anything is measured."""
        for mix in ("small", "medium", "mixed"):
            self.go("fill", "fill", quiet=False, db=self.dir / f"{mix}.redb", mix=mix, gib=self.gib)
            while True:
                row = self.go("fill", "postgres", quiet=False, url=self.url + mix, mix=mix, batch=1000, secs=20)
                if row["database_bytes"][1] > self.gib * 2**30:
                    break

    def rates(self):
        for _ in range(self.rounds):
            for mix in ("small", "medium", "mixed"):
                for batch in (1, 10, 100, 1000):
                    common = {"mix": mix, "batch": batch, "secs": self.secs}
                    self.go("rates", "run", db=self.dir / f"{mix}.redb", **common)
                    self.go("rates", "postgres", url=self.url + mix, **common)
                self.go("rates", "postgres", url=self.url + mix, mix=mix, batch=1, complete="true", secs=self.secs)

    def producers(self):
        for _ in range(self.rounds):
            for producers in (1, 4, 16, 64, 256):
                common = {"mix": "small", "producers": producers, "secs": self.secs}
                if producers < 256:
                    self.go("producers", "run", db=self.dir / "small.redb", writer="contended", **common)
                    self.go("producers", "postgres", url=self.url + "small", **common)
                self.go("producers", "run", db=self.dir / "small.redb", writer="grouped", **common)

    def modes(self):
        small = {"db": self.dir / "small.redb", "mix": "small", "secs": self.secs}
        for _ in range(self.rounds):
            for batch in (1, 100):
                for durability in ("immediate", "two-phase", "quick-repair", "none"):
                    self.go("modes", "run", durability=durability, batch=batch, **small)
                self.go("modes", "run", latest="false", batch=batch, **small)
            self.go("modes", "journal", **small)
            self.go("modes", "commands", db=self.dir / "commands.redb", mix="small", secs=self.secs)
            (self.dir / "commands.redb").unlink()
            for grow in ("false", "true"):
                self.go("modes", "fsync", db=self.dir / "fsync", grow=grow, secs=self.secs)

    def aged(self):
        """Walks every page of the filled files, which takes minutes each."""
        for mix in ("small", "medium", "mixed"):
            self.go("aged", "stats", quiet=False, db=self.dir / f"{mix}.redb")

    def space(self):
        for mix in ("small", "medium", "mixed"):
            for batch in (1, 100):
                path = self.dir / f"space-{mix}-{batch}.redb"
                self.go("space", "run", db=path, mix=mix, batch=batch, secs=self.secs)
                self.go("space", "stats", quiet=False, db=path)
                path.unlink()

    def replay(self):
        for events in self.replay_events:
            path = self.dir / f"replay-{events}.redb"
            self.go("replay", "fill", quiet=False, db=path, mix="small", events=events)
            self.go("replay", "stats", quiet=False, db=path)
            for _ in range(self.rounds):
                for how in ("only", "latest", "stream", "replay", "node"):
                    if how in ("replay", "node") and events > self.in_memory_events:
                        continue
                    drop_cache(path)
                    self.go("replay", "open", self.replay_memory, db=path, how=how)
            for repeat in range(1, self.rounds + 1):
                for step, durability in enumerate(("immediate", "quick-repair")):
                    self.crash(path, events + (2 * repeat + step) * 1000, durability)
                    drop_cache(path)
                    group = f"crashed-{durability}"
                    self.go(group, "open", self.replay_memory, db=path, how="only")
            path.unlink()

    def crash(self, path, events, durability):
        options = ["--mix", "small", "--events", events, "--durability", durability, "--crash", "true"]
        scope(self.memory, [BINARY, "fill", "--db", path, *options]).check_returncode()


def summarize(path):
    groups = defaultdict(list)
    for line in path.read_text().splitlines():
        row = json.loads(line)
        shown = {k: v for k, v in row["args"].items() if k not in ("db", "url", "secs")}
        name = Path(row["args"].get("db", "")).stem
        groups[(row["group"], row["command"], name, tuple(sorted(shown.items())))].append(row)

    def spread(rows, read):
        values = [value for value in map(read, rows) if value is not None]
        if not values:
            return "-"
        return f"{statistics.median(values):.4g} [{min(values):.4g}..{max(values):.4g}]"

    columns = {
        "events/s": lambda r: r.get("events_per_s"),
        "commits/s": lambda r: r.get("commits_per_s"),
        "p50 ms": lambda r: r.get("commit", {}).get("p50_ms"),
        "p99 ms": lambda r: r.get("commit", {}).get("p99_ms"),
        "max ms": lambda r: r.get("commit", {}).get("max_ms"),
        "ack p50": lambda r: (r.get("ack") or {}).get("p50_ms"),
        "ack p99": lambda r: (r.get("ack") or {}).get("p99_ms"),
        "commit share": lambda r: r.get("share_of_wall", {}).get("commit"),
        "insert share": lambda r: r.get("share_of_wall", {}).get("insert"),
        "cores": lambda r: r.get("cpu_cores"),
        "disk MB/s": lambda r: r.get("disk_mb_per_s"),
        "flushes/commit": lambda r: r.get("disk_flushes_per_commit"),
        "disk B/item B": lambda r: r["disk_written_bytes"] / r["item_bytes"] if r.get("item_bytes") else None,
        "open s": lambda r: r.get("open_s"),
        "total s": lambda r: r.get("total_s"),
        "peak MiB": lambda r: r.get("peak_memory_mib"),
        "events/cmd": lambda r: r.get("journal_events_per_command"),
        "file GB": lambda r: r["file_bytes"] / 1e9 if "file_bytes" in r else None,
        "alloc GB": lambda r: r["allocated_bytes"] / 1e9 if "allocated_bytes" in r else None,
        "stored GB": lambda r: r["stored_bytes"] / 1e9 if "stored_bytes" in r else None,
        "busy rows": lambda r: float(sum(r["compilers_running"]) > 0) if isinstance(r.get("compilers_running"), list) else None,
    }
    for (group, command, name, options), rows in groups.items():
        print(f"\n{group} {command} {name} {dict(options)} n={len(rows)}")
        print("   " + "; ".join(f"{c} {spread(rows, f)}" for c, f in columns.items() if spread(rows, f) != "-"))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("steps", nargs="+", help="fill, rates, producers, modes, space, aged, replay, or summary")
    parser.add_argument("--dir", type=Path, default=Path("/mnt/tank/bench/redb-write-rate"))
    parser.add_argument("--results", type=Path, required=True)
    parser.add_argument("--memory", default="4G")
    parser.add_argument("--replay-memory", default="18G")
    parser.add_argument("--replay-events", type=int, nargs="+", default=[1_000_000, 3_000_000, 10_000_000])
    parser.add_argument(
        "--in-memory-events",
        type=int,
        default=3_000_000,
        help="largest journal to load whole, which takes about 4 GB per million events",
    )
    parser.add_argument("--gib", type=float, default=12)
    parser.add_argument("--secs", type=int, default=15)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--quiet-wait", type=int, default=30, help="seconds to wait for compilers to finish")
    args = parser.parse_args()
    if args.steps == ["summary"]:
        return summarize(args.results)
    bench = Bench(args)
    args.dir.mkdir(parents=True, exist_ok=True)
    postgres = {"fill", "rates", "producers"} & set(args.steps)
    if postgres:
        bench.postgres("start")
    try:
        for step in args.steps:
            getattr(bench, step)()
    finally:
        if postgres:
            bench.postgres("stop")
    return 0


if __name__ == "__main__":
    sys.exit(main())
