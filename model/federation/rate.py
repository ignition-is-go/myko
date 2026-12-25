#!/usr/bin/env python3
"""How many decisions a second one sequence carries, computed. It is not a measurement of the product.

Run:  python3 rate.py

One voter holds the round and proposes, for every other voter as well, all that waits. It proposes the next place when
the one before is finished. For each decision it checks nothing before it commits its own vote and sends. A voter checks
the promises, the votes of the place below and the proposer's vote, signs and commits. The proposer checks the votes.
"""
import random

COMMIT = 0.7e-3         # seconds, from a measured 1,300 to 1,500 commits a second on a busy machine
SIGN, CHECK = 0.03e-3, 0.06e-3          # between the rates measured on an idle core and on a busy one


def cycle(voters, one_way):
    """The time from one proposal to the next."""
    major = voters // 2 + 1
    if voters == 1:
        return COMMIT + SIGN
    return 2 * one_way + 2 * (COMMIT + SIGN) + (2 * major + 1) * CHECK + (major - 1) * CHECK


def waits(T, one_way, load, seconds=60, seed=1):
    """Median and 95 % time in ms from the arrival of a change at a voter until it is finished there."""
    rnd, t, ends, times = random.Random(seed), 0.0, 0.0, []
    batch = []
    while t < seconds:
        t += rnd.expovariate(load)
        if batch and t > ends:                  # those that waited were proposed when the one before finished
            times += [ends + T - a for a in batch]
            batch, ends = [], ends + T
        if t > ends:
            times.append(T)
            ends = t + T
        else:
            batch.append(t)
    times.sort()
    return [1e3 * (2 * one_way + times[int(p * len(times))]) for p in (0.5, 0.95)]


if __name__ == "__main__":
    print("voters  one-way ms  decisions/s  changes/s at 1, 10, 100 each  ms to finish (median, 95 %) at 100 changes/s")
    for voters in (1, 3, 5):
        for one_way in (1e-3, 50e-3) if voters > 1 else (0.0,):
            T = cycle(voters, one_way)
            m, p = waits(T, one_way, 100)
            print(f"{voters:6}  {one_way * 1e3:10.0f}  {1 / T:11.1f}  {1 / T:9.0f} {10 / T:7.0f} {100 / T:8.0f}"
                  f"  {m:16.0f} {p:6.0f}")
