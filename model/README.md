# Model checks for the federation target model

Three standard-library Python 3 checkers. Each one explores every interleaving of a small scenario breadth first and
deduplicates states. Both run on one thread.

| checker | run | runtime (measured, one thread) |
| --- | --- | --- |
| `entity_edge/check.py` | `python3 model/entity_edge/check.py [-v]` | 29 to 43 s |
| `federation/check.py` | `python3 model/federation/check.py [-v] [model ...]` | see the table below |
| `federation/sequence.py` | `python3 model/federation/sequence.py [-v] [--jobs=N] [group ...]` | about 10 h, peak 2.5 GB a run, seconds for most groups with `--cap=400000`. See [SEQUENCE.md](federation/SEQUENCE.md), the protocol for strict changes |

## entity_edge (carried)

This checker comes unchanged from the prior-art branch, file `docs/models/entity-edge-replication/check.py`. Its own
README is beside it. It covers removal against concurrent grants, grantee writes that race a revoke, the holding rule
for partial copies, and convergence over 26 scenarios. Its partial-copy scenarios have child-only holders, and no
partial holder writes. It does not cover forged entries, chains, receipts, strict records, ownership transfer or
trimming.

## federation

One command runs every model with its intended rules and then once per mutation. A mutation breaks exactly one
intended rule. The run ends with a table of every mutation and the check that caught it, and it exits non-zero, with
a line starting `!!! MUTATIONS SURVIVED`, if any mutation is not caught or any intended run fails. A full run of a
model also fails if a check written in it ended none of its runs (`!!! CHECKS THAT ENDED NO RUN`).

Checks run on every explored state unless the property is about rest by nature. The final-state checks are agreement
and completeness after every message is delivered (merge, founding, fork), which are false in mid-flight by
design. The reachability checks (`post`) say that an outcome can happen: each claim's result can stand, the
handover can commit under the new list, and each removal cut can take effect, with or without a fork. Oracles
are literal tables or expected values written apart from the rule code, and never call the function under test.

Full run: 26 intended runs pass, 70 of 70 mutations are caught, 32 findings end as expected, 1908 s on one thread
with a peak of 2.7 GB (measured). The largest single run is 8.01M states. Run time per model is
the sum over its intended, mutation and alternative runs.

| model | cases | bounds | intended states | run time | mutations |
| --- | --- | --- | --- | --- | --- |
| merge | reverse replay, concurrent offline edits | 5 scenarios, 2 or 3 nodes, 2 to 4 fixed entries with literal predecessors, every delivery order | 4 to 160 | under 0.1 s | 8 |
| fork | forked chain, removal of a forked or a lost key | 1 to 4 voters, optionally one receipt-only signer, entries e1, a2, a3, b2, c1, receipts, a removal with any cut of the entries, new key, one vote per voter on the cut. The fifteen scenarios are listed at `FORK_SCEN` | 444 to 8.01M | 1536 s | 21 |
| founding | second founding | 3 nodes, 2 owner and 2 project foundings, every arrival order | 1625 | under 0.1 s | 4 |
| verify | designated-node change, minority strict write | every subset of 9 signers, lists of 4, 5 and 4 voters, every walk order of two changes, three replays | 521 cases | under 0.1 s | 11 |
| handover | three-voter handover, designated-node change | 4 voters, one change from ABC to BCD, two values at version 1, one at version 2, one free value after the change, every signature its own step, no lost voter | 1.41M | 249 s | 7 |
| stuck | split votes | the handover model with one record version, up to three values, and one run where an old voter stops for good | 237 to 94,488 | 10 s | 0, findings only |
| rounds | split votes, the vote on a removal | 3 voters, any one may stop for good, one version, rounds 1 to 3 with one value each, no change of the list. Once with 3 plain values, and once with the 6 cuts of a removal and receipts on a2, a3 and b2 | 94,144 and 1.47M | 111 s | 9 |
| claims | competing workers, stale completion, two separate groups, minority strict write at the destination, dead writer (generation part) | 3 voters, 2 workers, generations 1 and 2, effects carrying their promises, one restart | 0.13M | 2.6 s | 10 |

Runs marked `expect:` in the registry are findings: a rule set that must end on a named check, or must pass. A wrong
result fails the whole run. `name~CHECK` is the rule set `name` with that check off, to show what the others see. One
alternative is reported and not gated: `alt-hold-both` (fork).

"Stuck" means that no continuation reaches a decision. `bfs_stuck` keeps every edge and searches back from the decided
states. It does not show that every schedule decides.

Messages are not modeled as lost, but any message may stay undelivered at any point. Signatures in the handover model
are visible to all at once, except commits, which each voter learns in its own step. Learning the committed change is
not a step. A voter may always wait, so such a step only delays it (the same checks passed with it).

`--filter=TEXT` runs the entries whose scenario and rule set contain TEXT. The full run peaks at 2.7 GB (measured), so
run it under a memory cap.

The fork model, and the rounds model with cuts, rename interchangeable voters to cut states. Every check
counts voters and never names one, so this is sound. Names in such a trace refer to the state before each step. The
voters' own views are not checked. N1 and N2 are the checked holders.

Findings are in [FINDINGS.md](FINDINGS.md). The table of all thirty-one cases is in [CASES.md](CASES.md).
