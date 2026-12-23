# Model checks for the federation target model

Two standard-library Python 3 checkers. Each one explores every interleaving of a small scenario breadth first and
deduplicates states. Both run on one thread.

| checker | run | runtime (measured, one thread) |
| --- | --- | --- |
| `entity_edge/check.py` | `python3 model/entity_edge/check.py [-v]` | about 30 s |
| `federation/check.py` | `python3 model/federation/check.py [-v] [model ...]` | under 1 s |

Each checker exits 0 only when every intended rule set passes and every deliberately broken rule set is caught.

## entity_edge (carried)

This checker comes unchanged from the prior-art branch, file `docs/models/entity-edge-replication/check.py`. It
needed no change to run under Python 3.14. Its own README is beside it. It covers removal against concurrent grants,
grantee writes that race a revoke, the holding rule for partial copies, and convergence over 26 scenarios. It does not
cover forged entries, chains, receipts, strict records, ownership transfer or trimming.

## federation (new)

Each model has an intended rule set and broken ones. The broken ones show that each property checks something.

| model | proof-slice cases | bounds | broken rule sets, each caught |
| --- | --- | --- | --- |
| merge | reverse replay, concurrent offline edits | 3 nodes, 3 to 4 entries, every delivery order, pending entries | height-wins (the branch's whole-row ranking), arrival-lww |
| fork | forked chain | 3 nodes (two holders, one designated), 4 entries, receipts, removal statement, new key | first-seen (drops a branch), receipt-before-report |
| founding | second founding | 3 nodes, 2 owner and 2 project foundings, every arrival order | claimed-id |
| verify | designated-node change, minority strict write | every signer subset of 6 voters, list versions 1 to 3, both walk orders | new-only, old-only, any-two, one-designated, skip-walk |
| handover | three-voter handover, designated-node change | 4 voters, lists ABC then BCD, 2 record versions | carry without freeze, freeze without carry |
| claims | competing workers, stale completion, two separate groups, dead writer, minority strict write at the destination | 3 voters, 2 workers, generations 1 and 2, one restart | separate-records, group-local, no-fence, once-valid, one-signature, volatile-generation |

The verify model is a check of the receiver function against the case text over every subset. It has no state space.

Findings are in [FINDINGS.md](FINDINGS.md). The table of all thirty cases is in [CASES.md](CASES.md).
