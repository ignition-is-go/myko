# The thirty proof-slice cases against the model

Totals: 13 covered (2 by the carried checker, 11 by the new one, some only in part), 14 that the model can cover with
the addition named, and 3 that are not model questions.

| # | case | status | where, or what it needs |
| --- | --- | --- | --- |
| 1 | Filtered replay | coverable | a chain of headers with withheld content. Property: the reader's link check passes, and it tells withheld from lost |
| 2 | Widening | coverable | the same model with a grant that widens. Property: B2 arrives after sequence 3 is seen. Broken rule: a high-water mark per writer |
| 3 | Removal and replay order | covered | entity_edge, rules-v3: removal wins, order independence, convergence (scenarios 3 to Vd) |
| 4 | Reverse replay | covered | federation merge, "reverse replay": convergence and the same collisions in every delivery order |
| 5 | Concurrent offline edits | covered | federation merge, "concurrent offline edits": the SILENT-WIN oracle |
| 6 | Unwilling borrower | coverable | acts-for statements that need the borrower's acceptance. Property: no entry made for the borrower is accepted |
| 7 | Competing workers | covered | federation claims: TWO-RESULTS |
| 8 | Crash after effect | not a model question | the effect happens outside the system. Only the destination's deduplication by operation id can be tested, on real stores |
| 9 | Stale completion | covered | federation claims: STALE-COMPLETION. Found finding 1 |
| 10 | Mixed versions | coverable | per-root levels and node read levels. Property: no node shows two types at different levels at any point |
| 11 | Keyless client | not a model question | the claim is "behaves exactly as today". That is a regression test against the current client |
| 12 | Partial copy with local children | covered, in part | entity_edge holding rule and no-stall (7c, 9/7p). The "no sweep ran" part needs sweeps in the model |
| 13 | Late old-shape write | coverable | the merge model with a level rise as an entry that names predecessors. Property: a collision, both values kept |
| 14 | Hostile edge | coverable | a proof field on strict entries. Property: without a fresh proof every change is refused |
| 15 | Three-voter handover | covered | federation handover (SPLIT) and claims (fence). Found findings 2 and 3 |
| 16 | Two separate groups | covered | federation claims, broken rule group-local: TWO-HOLDERS |
| 17 | Crash mid-migration | coverable | migration steps with a crash action. Property: no reader sees a mixed level |
| 18 | Header privacy | not a model question | a property of the header bytes and the hash with a random value, tested on the format |
| 19 | New holder | coverable | a holder takeover with state transfer. Property: never serves empty state as current |
| 20 | Forked chain | covered | federation fork: convergence, keep both, freeze, removal, new key. Found finding 4 |
| 21 | Restore then write | coverable | the fork model with a rolled-back writer that asks a peer at start |
| 22 | Cloned machine | coverable | the fork model with two live writers on one key |
| 23 | Second founding | covered | federation founding: STRANGER and convergence |
| 24 | Recovery inside the undo window | coverable | recovery keys of rank, with the window as receipts. Who judges the window is not determined in the roadmap |
| 25 | Designated-node change | covered | federation verify (every signer subset, walk orders) and handover |
| 26 | Relay hiding newest entries | coverable | the fork model's receipts plus a relay that drops the newest entries |
| 27 | Edge session beyond its rights | coverable | a rights list on session statements. Property: every entry outside it is refused |
| 28 | Late write | coverable | receipts with times and an expiry. Property: same answer for a new holder reading later |
| 29 | Minority strict write | covered | federation verify (MINORITY) and claims, broken rule one-signature |
| 30 | Dead writer | covered, in part | federation claims, broken rule volatile-generation. The transient lifetime part is not modeled |
