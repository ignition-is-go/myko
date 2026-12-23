# Entity/edge replication: exhaustive model check

`check.py` is a standard-library Python 3 script. It explores every interleaving of the scripted steps and of message
deliveries (in any order) for small scenarios, deduplicating states by hash. Run `python3 check.py` (add `-v` for all
control traces and all final outcomes). It exits non-zero if `rules-v3` fails anywhere or if a negative control is not
caught. The rule sets under test are explored exhaustively. The two controls stop at their first violation; BFS
guarantees that this is the shortest counterexample. Without that stop, the arrival-order control alone reached more
than 9.8M states on Va. The full run takes about 29 s.

## Rule sets

| name | rule |
|---|---|
| `rules-v1` | removal records a per-grantee-node contiguous seq prefix; a write is valid iff `seq <= prefix` for every removal that descends from its cited grant |
| `rules-v2` | removal records `accepts`, the exact set of grantee entry ids citing a grant in its ancestry that the remover held. **First removals only**: a write is judged only by the removals that descend from its cited grant and have no other such removal in their ancestry. Several concurrent first removals: the write is valid iff it is in the **union** of their sets |
| `v2-intersection` | as v2, but the write must be in **every** first removal's set |
| `rules-v3` (intended) | v2, plus **removal beats concurrent grant**: an owner Present grant entry that is concurrent with any owner removal on the same grant target (neither in the other's ancestry) is void, and so is every write citing it |
| `ctrl-arrival-order` | v3, but a write is void iff a judging removal arrived first at that node (deliberately wrong) |
| `ctrl-no-holding-rule` | v3, without parent-chain holding (deliberately wrong) |

## Interpretation choices (* = mine)

- An entry is `(target, eid, author, seq, parents, value, authorised_by, prefix, accepts)`. Parents are the author's
  derived valid heads. *`seq` counts per (author node, target).*
- Heads are the valid entries that are not an ancestor (through void or valid entries) of another valid entry.
  Equal values merge silently; different values give `CONFLICT{..}`.
- Owner entries are valid, and so are all entries on targets with no owner (edges, open entities). *Grant targets
  accept only owner writes.* *The owner may have several nodes; each may grant, remove and write.* *A write whose cited
  grant has not arrived is void until it arrives.*
- *v3: each grant entry is judged on its own, against every removal it is concurrent with. A grant that descends from a
  void grant is void only if it is itself concurrent with a removal. A grant that descends from the removal is a
  re-grant and stays valid. With two concurrent grants and a removal that descends from one of them, that one is judged
  by the removal's accepts set and the other is void outright (Vb).* *A void grant is ignored for heads, so the grant
  target derives Absent.*
- *Concurrency is computed from the ancestry the node holds. A node that lacks an intermediate entry can see a re-grant
  as concurrent with a later removal and void it until that intermediate arrives. This converges, but it adds transient
  void→valid flips (scenario 8: 0 under v2, 1372 under v3).*
- *A grantee that knows of a removal still writes, citing its latest Present grant entry (`cite="first"` cites the
  oldest).* *Grants are keyed per (principal, target), so a removal for one principal cannot touch another principal's
  grant (Vd is true by construction).*
- *Liveness: deletion cascades transitively down the required-parent chain. The holding rule covers the whole ancestor
  chain plus the grant targets of each held entity.* An edge's state is its own history.

The checker tests five properties:

- **Convergence:** in every state with nothing left to deliver, all nodes that hold a target agree.
- **Order independence:** a final entry set always gives the same derived state.
- **Removal wins:** an oracle check at final states.
- **No stall:** in every state, a target's derived state is unchanged when the node's entries are cut down to that target's dependencies.
- **Monotonicity:** valid→void and void→valid transitions are counted. "late" means the receiving node already held every
  created entry of the affected target.

## Scenarios

1, 2a, 2b concurrent entity/edge writes · 3, 3b revoke racing grantee writes · 4 two grantee nodes · 5 owner node builds on
a voidable write · 6 edge before target · 7, 7c delete vs child (7c: C holds only the grandchild) · 8 revoke/re-grant/revoke ·
9/* partial holders · R1 owner has #2 not #1 · O1 concurrent removals · O2 removal vs fresh grant · O3 removal vs owner
writes · O4 sibling builds on an unaccepted write · O5, O5b grant/remove/grant across owners · Va long-separated owner
node · Vb two concurrent grants, one removal · Vc remove, re-grant, remove vs a third grant · Vd removal vs a grant to
another principal.

## Results (actual run). Each cell: intended-rule states / result / valid→void (late) / void→valid

| scenario | rules-v2 | rules-v3 | arrival ctrl | no-holding ctrl |
|---|---|---|---|---|
| 1, 2a, 2b | 13 pass 0/0 | 13 pass 0/0 | pass | pass |
| 3 | 989 pass 552(452)/558 | 989 pass 552(452)/558 | FAIL | pass |
| 3b | 123 pass 68/0 | 123 pass 68/0 | FAIL | pass |
| 4 | 453 pass 352/20 | 453 pass 352/20 | FAIL | pass |
| 5 | 245 pass 100/50 | 245 pass 100/50 | FAIL | pass |
| 6 | 25 pass | 25 pass | pass | pass |
| 7 | 61 pass | 61 pass | pass | pass |
| 7c | 221 pass | 221 pass | pass | FAIL |
| 8 | 4497 pass 3834/0 | 5041 pass 4392(3852)/1372 | FAIL | pass |
| 9/1p | 65 pass | 65 pass | pass | pass |
| 9/3p | 205 pass 70/0 | 205 pass 70/0 | FAIL | pass |
| 9/7p | 61 pass | 61 pass | pass | FAIL |
| 9/7q | 41 pass | 41 pass | pass | pass |
| O1 | 1469 pass 660(624)/414 | 1549 pass 896(740)/730 | FAIL | pass |
| O2 | 1701 pass 632(536)/424, 9 grant conflicts | 1797 pass 2198(1148)/122, 0 conflicts | FAIL | pass |
| O3 | 2741 pass 1380/50 | 2741 pass 1380/50 | FAIL | pass |
| O4 | 245 pass 100/50 | 245 pass 100/50 | FAIL | pass |
| O5 | 5325 pass 4108(3584)/438 | 5325 pass 4108(3584)/438 | FAIL | pass |
| O5b | 3445 pass 1904(1600)/546, 14 conflicts | 3637 pass 4126(2280)/428, 0 conflicts | FAIL | pass |
| R1 | 15 pass 2/0 | 15 pass 2/0 | FAIL | pass |
| Va | 20957 pass 11832(6528)/12008, 10 conflicts | 20957 pass 51098(21936)/1610, 0 conflicts | FAIL | pass |
| Vb | 2505 pass 452(420)/1050, 9 conflicts | 2697 pass 3548(1636)/410, 0 conflicts | FAIL | pass |
| Vc | 11957 pass 4608(3840)/3184, 9 conflicts | 12725 pass 18384(8736)/2804, 0 conflicts | FAIL | pass |
| Vd | 26705 pass | 26705 pass, other principal's grant always Present | FAIL | pass |

`rules-v3: PASS   runtime 28.7s`, exit 0. rules-v1 and v2-intersection also pass everywhere; run the script to see them.
