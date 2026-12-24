# Model checks for the federation target model

Three standard-library Python 3 checkers. Each one explores every interleaving of a small scenario breadth first and
deduplicates states. Both run on one thread.

| checker | run | runtime (measured, one thread) |
| --- | --- | --- |
| `entity_edge/check.py` | `python3 model/entity_edge/check.py [-v]` | 29 to 43 s |
| `federation/check.py` | `python3 model/federation/check.py [-v] [model ...]` | see the table below |
| `federation/rounds.py` | `python3 model/federation/rounds.py [-v] [group ...]` | about 50 min, peak 8.4 GB when the groups run one by one. See [ROUNDS.md](federation/ROUNDS.md), the protocol for strict records |

## entity_edge (carried)

This checker comes unchanged from the prior-art branch, file `docs/models/entity-edge-replication/check.py`. Its own
README is beside it. It covers removal against concurrent grants, grantee writes that race a revoke, the holding rule
for partial copies, and convergence over 26 scenarios. Its partial-copy scenarios have child-only holders, and no
partial holder writes. It does not cover forged entries, chains, receipts, strict records, ownership transfer or
trimming.

## federation

One command runs every model with its intended rules and then once per mutation. A mutation breaks exactly one
intended rule. The run ends with a table of every mutation and the check that caught it, and it exits non-zero, with
a line starting `!!! MUTATIONS SURVIVED`, if any mutation is not caught or any intended run fails.

Checks run on every explored state unless the property is about rest by nature. The final-state checks are agreement
and completeness after every message is delivered (merge, founding, fork), which are false in mid-flight by
design. The reachability checks (`post`) say that an outcome can happen: each claim's result can stand, the
handover can commit under the new list, and each removal cut can take effect. Oracles are literal tables or expected values written apart from the rule
code, and never call the function under test.

Full run: 21 intended runs pass, 53 of 53 mutations are caught, 23 findings end as expected, 2085 s on one thread with
a peak of 6.3 GB (measured). The largest single run is 8.76M states. Run time per model is
the sum over its intended, mutation and alternative runs.

| model | cases | bounds | intended states | run time | mutations |
| --- | --- | --- | --- | --- | --- |
| merge | reverse replay, concurrent offline edits | 5 scenarios, 2 or 3 nodes, 2 to 4 fixed entries with literal predecessors, every delivery order | 4 to 160 | under 0.1 s | 6 |
| fork | forked chain | 1 to 4 voters, optionally one receipt-only signer, entries e1, a2, a3, b2, c1, receipts, a removal cut at a2 or a3, new key. Two holders: decided with 1 and 2 voters, and 3 without a3. Undecided with 1 to 3 voters, 3 and 4 without a3, and 2 with a signer without a3. One holder: decided with 3 and 4 voters. Mutations run in eight of the eleven scenarios | 444 to 2.34M | 1002 s | 17 |
| founding | second founding | 3 nodes, 2 owner and 2 project foundings, every arrival order | 1625 | under 0.1 s | 2 |
| verify | designated-node change, minority strict write | every subset of 9 signers, lists of 4, 5 and 4 voters, every walk order of two changes, three replays | 520 cases | under 0.1 s | 10 |
| handover | three-voter handover, designated-node change | 4 voters, one change from ABC to BCD, two values at version 1, one at version 2, one free value after the change, every signature its own step | 5.18M | 1037 s | 6 |
| stuck | split votes | the handover model with one record version, and up to three values | 237 to 0.41M | 37 s | 0, findings only |
| rounds | split votes | 3 voters, 3 values, one version, rounds 1 to 3, no change of the list | 64,224 | 7 s | 3 |
| claims | competing workers, stale completion, two separate groups, minority strict write at the destination, dead writer (generation part) | 3 voters, 2 workers, generations 1 and 2, effects carrying their promises, one restart | 0.12M | 2.8 s | 9 |

Runs marked `expect:` in the registry are findings: a rule set that must end on a named check, or must pass. A wrong
result fails the whole run. `name~CHECK` is the rule set `name` with that check off, to show what the others see. Two
alternatives are reported and not gated: `alt-hold-both` (fork) and `freeze-on-learn` (handover).

"Stuck" means that no continuation reaches a decision. `bfs_stuck` keeps every edge and searches back from the decided
states. It does not show that every schedule decides.

Messages are not modeled as lost, but any message may stay undelivered at any point. Signatures in the handover model
are visible to all at once, except the change itself and commits, which each voter learns in its own step.

`--filter=TEXT` runs the entries whose scenario and rule set contain TEXT. The largest run peaks at 6.3 GB (measured), so run it
under a memory cap.

The fork model renames interchangeable voters to cut states. Every check counts voters and never names one, so this
is sound. Names in a printed fork trace refer to the state before each step. The voters' own views are not checked;
N1 and N2 are the checked holders.

Findings are in [FINDINGS.md](FINDINGS.md). The table of all thirty-one cases is in [CASES.md](CASES.md).
