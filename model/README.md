# Model checks for the federation target model

Two standard-library Python 3 checkers. Each one explores every interleaving of a small scenario breadth first and
deduplicates states. Both run on one thread.

| checker | run | runtime (measured, one thread) |
| --- | --- | --- |
| `entity_edge/check.py` | `python3 model/entity_edge/check.py [-v]` | 29 to 43 s |
| `federation/check.py` | `python3 model/federation/check.py [-v] [model ...]` | see the table below |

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
design. The reachability checks (`post`) say that an outcome can happen: each claim's result can stand, and the
handover can commit under the new list. Oracles are literal tables or expected values written apart from the rule
code, and never call the function under test.

Full run: 39 mutations, all caught, 17 intended runs pass, 281 s on one thread (measured). Run time per model is
the sum over its intended, mutation and alternative runs.

| model | cases | bounds | intended states | run time | mutations |
| --- | --- | --- | --- | --- | --- |
| merge | reverse replay, concurrent offline edits | 4 scenarios, 2 or 3 nodes, 2 to 4 fixed entries with literal predecessors, every delivery order | 4 to 160 | under 0.1 s | 5 |
| fork | forked chain | holders N1 and N2, 1 to 4 voters, optionally one receipt-only signer, entries e1, a2, a3, b2, c1, receipts, removal, new key. 9 scenarios: decided with 1, 2 and 4 voters, undecided with 1 to 4. Runs with 4 voters, and the signer run, leave out a3. The 3-voter run with a3 runs the intended rules only | 444 to 0.42M | 209 s | 12 |
| founding | second founding | 3 nodes, 2 owner and 2 project foundings, every arrival order | 1625 | under 0.1 s | 2 |
| verify | designated-node change, minority strict write | every subset of 8 signers, lists of 4, 5 and 3 voters, every walk order of two changes | 261 cases | under 0.1 s | 8 |
| handover | three-voter handover, designated-node change | 4 voters, lists ABC then BCD, 2 record versions, every signature its own step | 1.06M | 70 s | 4 |
| claims | competing workers, stale completion, two separate groups, minority strict write at the destination, dead writer (generation part) | 3 voters, 2 workers, generations 1 and 2, effects carrying their promises, one restart | 0.12M | 2.5 s | 8 |

Two alternatives run beside the mutations and are reported, not gated: the verifier's fork rule `alt-hold-both`
(judged on the rule-neutral checks only) and handover `freeze-on-learn`. See [FINDINGS.md](FINDINGS.md).

The fork model renames interchangeable voters to cut states. Every check counts voters and never names one, so this
is sound. Names in a printed fork trace refer to the state before each step. The voters' own views are not checked;
N1 and N2 are the checked holders.

Findings are in [FINDINGS.md](FINDINGS.md). The table of all thirty-one cases is in [CASES.md](CASES.md).
