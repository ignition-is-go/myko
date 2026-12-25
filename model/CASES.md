# The thirty-one proof-slice cases against the model

A case is "covered" only when the model shows what the roadmap's "must show" text demands. "Covered in part" names
the part that is missing. "Coverable" means the model can cover it with the addition named.

Totals: 9 covered, 4 covered in part, 15 coverable, 3 not model questions.

| # | case | status | where, or what it needs |
| --- | --- | --- | --- |
| 1 | Filtered replay | coverable | a chain of headers with withheld content. Property: the reader's link check passes, and it tells withheld from lost |
| 2 | Widening | coverable | the same model with a grant that widens. Property: B2 arrives after sequence 3 is seen. Broken rule: a high-water mark per writer |
| 3 | Removal and replay order | covered | entity_edge, rules-v3: removal wins, order independence, convergence (scenarios 3 to Vd) |
| 4 | Reverse replay | covered | merge "reverse replay": every delivery order, ORDER-DEPENDENT on every state, literal final view with its collision |
| 5 | Concurrent offline edits | covered | merge "concurrent offline edits": SILENT-WIN on every state, literal final collision {N12, N21} |
| 6 | Unwilling borrower | coverable | acts-for statements that need the borrower's acceptance. Property: no entry made for the borrower is accepted |
| 7 | Competing workers | covered | claims: TWO-RESULTS on every state, and RESULT-STANDS shows each claim's result can stand, and ORPHAN-RESULT that none stands without its claim |
| 8 | Crash after effect | not a model question | the effect happens outside the system. Only the destination's deduplication by operation id can be tested, on real stores |
| 9 | Stale completion | covered | claims: STALE-COMPLETION. Found finding 1 |
| 10 | Mixed versions | coverable | per-root levels and node read levels. Property: no node shows two types at different levels at any point |
| 11 | Keyless client | not a model question | the claim is "behaves exactly as today". That is a regression test against the current client |
| 12 | Partial copy with local children | covered in part | entity_edge holds the parent chain (7c, 9/7p), but its scenarios have child-only holders. Missing: a partial holder that edits the parent and sends it back, and the "no sweep ran" part |
| 13 | Late old-shape write | coverable | the merge model with a level rise as an entry that names predecessors. Property: a collision, both values kept |
| 14 | Hostile edge | coverable | a proof field on strict entries. Property: without a fresh proof every change is refused |
| 15 | Three-voter handover | covered in part | claims refuses a delayed effect by generation fence (STALE-EFFECT) and handover replaces A by D with no SPLIT with two values at version 1. sequence.py gives the voter term, which is the round. A voter that was cut off cannot sign below the round a majority promised (`sign-below-promise`, `promise-in-memory`), and a replaced voter's votes count for nothing under the new list. Missing: a delayed effect of a stale voter that is refused at the place it acts, which the claims model shows only for workers |
| 16 | Two separate groups | covered | claims, mutation group-local: TWO-HOLDERS |
| 17 | Crash mid-migration | coverable | migration steps with a crash action. Property: no reader sees a mixed level |
| 18 | Header privacy | not a model question | a property of the header bytes and the hash with a random value, tested on the format |
| 19 | New holder | coverable | a holder takeover with state transfer. Property: never serves empty state as current |
| 20 | Forked chain | covered in part | fork: FREEZE, HOLD, AT-MOST-ONE, NEW-KEY, FLIP on every state, KEEP-BOTH and agreement at rest, the removal's literal result with its cut, its voter majority, and a holder that has the removal but not both branches, and a removal of a lost key with no fork. rounds: the vote on the cut. Missing: that the new key keeps the same node id (the model has no node ids), and the cause field ("neither calls it theft") |
| 21 | Restore then write | coverable | the fork model with a rolled-back writer that asks a peer at start |
| 22 | Cloned machine | coverable | the fork model with two live writers on one key |
| 23 | Second founding | covered | founding: STRANGER and ORDER-DEPENDENT on every state, literal final ids |
| 24 | Recovery inside the undo window | coverable | recovery keys of rank, with the window as receipts |
| 25 | Designated-node change | covered | verify: old-only, new-only and exactly-half refused against literal majority tables, version rises by one, walk, a replayed change does not roll the version back, exactly half of a new list refused, old entry verifies on a later list. handover: the change carries each old signer's votes, and a signer of the change signs nothing more under the older list, and a new voter signs only a value the carried votes make safe (SPLIT). sequence.py replaces that last rule. Votes carry a round, no vote crosses a change of the list, and the runs cover rounds across a change, two rival changes and up to four changes in a row |
| 26 | Relay hiding newest entries | coverable | the fork model's receipts plus a relay that drops the newest entries |
| 27 | Edge session beyond its rights | coverable | a rights list on session statements. Property: every entry outside it is refused |
| 28 | Late write | coverable | receipts with times and an expiry. Property: same answer for a new holder reading later |
| 29 | Minority strict write | covered | verify MINORITY against a literal table, with a four-voter list; claims, where the destination checks the proof (dest-no-proof, dest-one-signature); sequence.py `record`, where votes from two rounds, two hashes or another list are refused |
| 30 | Dead writer | covered in part | claims: a restart keeps the generation (volatile-generation is caught). Missing: the transient status lifetime and the relay that resends it |
| 31 | Offline writer across a checkpoint | coverable | not modeled: no checkpoint or trimming. The merge model's replaced-or-collision rule is the same rule for fields, so the addition is a checkpoint entry as a predecessor plus a trimmed holder that refuses a pre-cut fork |
