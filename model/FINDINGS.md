# Findings from the model checks

Each finding below is a trace the checker produced (measured). The design documents now state the rules these
findings forced. This file records the traces and what the corrected model shows. Voter names in fork traces refer
to the state before each step, because the checker renames interchangeable voters to reduce states.

## 1. A late result can stand after a newer claim committed (claims, mutation `separate-records`)

If claim generations and the acceptance of a result are two strict records with no order between them:

1. V1 and V2 promise worker W1 generation 1. The claim commits.
2. V1 accepts W1's result for generation 1.
3. V1 and V3 promise worker W2 generation 2. The claim commits, because W2 thinks W1 expired.
4. V2 still holds generation 1. It accepts W1's result. With V1 that is a majority, so the result stands.

Rule in the model: a voter that has accepted a result for a job promises no later generation for it. With it,
STALE-COMPLETION and TWO-RESULTS hold on every state, and each claim's result can still stand (RESULT-STANDS).

A result is also tied to its claim: a voter accepts a result only when it holds the committed claim for that worker
and generation. ORPHAN-RESULT checks this on every state. Without the rule (`result-without-claim`), a losing worker's
result stands.

## 2. What a new voter may sign after one change of the designated nodes (handover)

Voters sign one at a time. List 1 = A, B, C and list 2 = B, C, D. Two values, x and z, compete at version 1. Each old
signer's signature on the change carries its own votes.

**The safe rule.** Call a value *possible* when its carried votes, plus the old voters whose change signature the new
voter does not hold, make a majority of the old list. If one value is possible, the new voter signs only that value.
If two are possible, it signs nothing until another old voter's change signature arrives. If none is possible, it may
sign any value. SPLIT holds on every state (1,413,260 states).

**The rule covers one change of the list, and it can wait forever.** If the old voter it needs is lost, no other
signature can take its place. A stops for good, B signs x, C signs z. Either value could still have a majority, so
the version is never decided, though B and C are alive (`stop`, STUCK in 3 steps). A second change is not modeled
here. `federation/SEQUENCE.md` replaces this rule. There a change of the list carries no votes. Build from that.

Each restriction is needed. Dropping either one splits. The step counts below leave out learning the change, which
the model no longer has as a step, because a voter may always wait:

| rule for a new voter | result |
| --- | --- |
| any carried value (`pick-any`) | SPLIT in 7 steps |
| as the safe rule, but either value when two are possible (`pick-possible-either`) | SPLIT in 7 steps |
| the value a majority of the old list is seen to have signed, else any value (`pick-maj-free`) | SPLIT in 6 steps |
| only a value every carried vote names (`pick-unanimous`) | safe, 993,954 states, but can get stuck |
| the old majority's value, else the unanimous one (`pick-maj-unan`) | safe, 1,047,042 states, but can get stuck |
| the safe rule, using only the signatures the change committed with (`pick-possible-at-commit`) | safe, 1,055,334 states, but can get stuck |
| the change carries only known commits (`carry-committed`), or nothing (`no-carry`) | SPLIT in 6 steps |

"Weakest" means the weakest of the rules tried here. It is not a proof over all rules. The 7-step trace:

1. A and B sign x under list 1. x has a majority and commits.
2. B signs the change and carries x. C signs z under list 1, then signs the change and carries z. The change commits.
3. B and C hold the change. They have one vote for x and one for z, and nothing from A. Both sign z under list 2.

The safe rule refuses step 3, because A's vote could complete either value.

Bounds: one change, no lost voter in the SPLIT runs, four voters, two values at version 1 and one at version 2, one
free value under list 2. A run with two values at both versions was not completed.

## 3. Rules that stay beside it (handover)

- **A voter that signed the change signs nothing more under the older list.** `no-freeze` splits in 6 steps. The safe
  rule counts on this: a signer's carried votes are final. Only signers are frozen. A voter that holds the change but
  did not sign it may still vote under the older list.
- **One value per version, under one list.** An earlier version of this file called this rule not needed. That was an
  effect of offering one value per version. With two values, `two-values` splits in 4 steps. The rule must be read per
  list version. If a voter that voted under the old list may never vote again at that record version, three split
  votes stay stuck through the change (`one-per-version`, STUCK in 3 steps).
- **Both majorities on the change.** With the CHANGE-PROOF check off, neither a change signed by the old majority alone
  (2,322,306 states) nor one signed by the new majority alone (2,574,926 states) splits a record. The safe rule already
  counts every old voter that has not signed the change as undecided. Both majorities stay as design rules, because
  the receiver refuses anything less (verify, `old-only` and `new-only`). Two more reasons are design judgment, not
  results: without the old majority two rival changes could each be valid, and without the new one a list could name
  voters that never agreed to serve. Only one change is modeled, so rival changes are not checked.

## 4. Strict commit can get stuck on a split vote (stuck, rounds)

**Yes, as written it can.** Three voters, three values, one version, three steps: A signs w, B signs x, C signs z. No
value can reach a majority, and no voter may sign again. With two values and three voters that all answer it cannot
happen (237 states). Four voters can also split two against two (inferred, not run).

**A change of the list helps only in part.** Under the safe rule of section 2, a version whose carried votes disagree
is decided once enough change signatures show that no value is possible (38,332 states with two values, 83,434 with
three). A change to the same three voters does it as well (41,650 states). The other safe rules stay stuck, in 5
steps. The safe rule itself is stuck when an old voter is lost. The new voters can also split in turn: with three
free values the version is stuck again in 5 steps. And the node list is itself a strict record, so a split vote on
the change has the same fault (inferred, not modeled here).

**Numbered rounds remove it only when every round has one proposer and one value, the first round included.** An
earlier version of this file left round 1 open, so that each voter could sign any value in it, and said that rounds
remove the stuck vote. That held only while every voter answers. With round 1 open, A signs w, B signs x, and C stops
for good. A later round must wait, because C may have signed either value, and C never answers (`round1-open`, STUCK
in 3 steps). The rules that pass:

- A vote names a round within the version. A round has one proposer, which puts one value in it.
- A voter may promise a round. It then signs nothing in a lower one. Voting in a round promises it.
- The proposer needs promises from a majority before it names a value, in round 1 too. Each promise carries the
  voter's earlier votes.
- The value is the one voted in the highest earlier round. If the promises show no vote, the proposer is free.

With three voters, three values, rounds 1 to 3 and any one voter stopping at any point, no state splits and a
decision stays reachable from every state (94,144 states). Each rule is needed. `round-free`, `fix-minority`,
`lowest-vote`, `vote-below-promise` and `round-two-values` all split. Reachable means that some continuation decides.
It does not mean that competing proposers always finish.

Assumed, not shown:

- **Promises are on disk before they are sent.** A voter that restarts and forgets its promise splits the version in
  9 steps, even though it kept its votes (`forget-promise`).
- **A round has one proposer.** This model takes it as given and does not say how. The protocol in
  `federation/SEQUENCE.md` puts the proposer's node id in the round number.
- **Voters and proposers are honest.** Nothing here covers a voter that signs twice or a proposer that lies about the
  promises it holds.
- A proposer reads the promises it holds at one moment.

**The design text does not imply rounds.** Its signed vote holds the owner, record, record version, list version and
hash, with no round, and it treats two different signatures at one version as proof of a fault. Rounds together with
a change of the list, a second change and rival changes are checked by `federation/sequence.py`, not here.

## 5. A forked entry stands only if receipts from a majority of the voters cover it (fork)

Read as "covered before the fork was first reported" (`receipt-before-report`), the outcome depends on arrival order
and holders disagree at rest (CONVERGENCE). Read as "one trusted receipt covers it" (`one-receipt`), it fails with
two voters: each honest voter signs a different branch, and both branches stand (HOLD, AT-MOST-ONE). The earlier
sentence "at most one branch can be covered" was false for more than one voter.

The adopted rule counts receipts from a majority of the voters, and never a receipt from a signer that does not vote
(`count-non-voter` is caught). It passes with one, two, three and four voters, and with a receipt-only signer (two
voters). It holds on every state: no holder lets a post-fork entry stand without that majority, at most one branch
stands before the removal, an entry that stands after the fork is seen is never held again, removal included (FLIP),
and two holders agree at rest. HOLD fires first wherever AT-MOST-ONE would, so AT-MOST-ONE is shown with HOLD off
(`one-receipt~HOLD`).

A voter stops signing receipts for a key once it has seen the fork. A weaker rule is also safe: it may go on with the
branch it already receipted, as long as it stops once it takes part in a removal. That reaches no new state, because
the voter could have signed before it saw the other branch (`receipt-same-branch`, 2,795,418 states with and without
it, two voters). The stronger rule stays as the design rule.

The verifier's alternative, one receipt suffices unless receipts cover two branches (`alt-hold-both`), never lets
both branches stand and never leaves holders disagreeing at rest. That is measured with FLIP off
(`alt-hold-both~FLIP`, undecided, two voters with a3, three and four without). It does
flip: with two or more voters, a holder lets a2 stand on one receipt, then a receipt for b2 arrives and a2 is held
again. With one voter it is the adopted rule. The adopted rule has no flip, so it is the better of the two.

## 6. Removing a key: what the voters sign and when a holder acts (fork, rounds)

Sentences 13 and 15 of `federation/SEQUENCE.md` replace the rules of this section. What the runs here found still holds.

A key is removed because it forked, or because it was wiped, lost or stolen with no fork in sight. The rules are the
same. An earlier version of this file let voters sign only after they saw a fork, and did not say so.

### The rules

1. A removal names the key, the new key, and the cut: the last accepted entry of each branch, or none. The cut covers
   those entries and every entry before them.
2. A key has one removal record with one version. Its cut is never replaced.
3. The voters decide it by the numbered rounds of section 4, like any strict record. A voter signs one cut per round.
4. A voter needs no fork. It holds every entry the cut names before it signs.
5. A promise for a removal also carries the receipts the voter signed for that key.
6. A voter that promised or voted in any round of a key's removal signs no more receipts for that key. It writes this
   to disk with the promise.
7. If the promises show an earlier vote, the proposer takes the cut from the highest round voted in. If they show
   none, it picks a cut that covers every receipt they carry.
8. A voter signs the cut of a round that kept rule 7, even when that cut does not cover a receipt of its own. The
   proposal carries the promises, so that the voter can check rule 7.
9. A holder acts when a majority of the voters signed one cut in one round. It needs no fork and no other entry. It
   counts only voters, never a receipt-only signer.
10. Once it acts, old-key entries stand only if the cut covers them, whatever receipts they have, and the new key is
    accepted. An entry past the cut is kept and not shown.

What this gives: an entry that a majority of the voters receipted, before or after, is always covered by the cut
(MAJORITY-LOST). An entry past the cut that no majority receipted is held when the removal arrives, even if a holder
had accepted it before it saw a fork. That is by design.

### Why a voter stops signing receipts

Without rule 6 a removal can drop an entry that a majority receipted. With three voters, a lost key and no fork, D1
and D2 see a2, both sign the cut that names no entry, then receipt a2. The cut takes effect and a2 is dropped
(`receipt-after-cut`, MAJORITY-LOST in 9 steps). With the rule the same scenario passes (108,582 states).

Does the rule cover all later entries, or only those past the cut? It depends on whether the vote can move:

- If each voter signs one cut and never another, only entries past the cut matter. A voter may go on receipting what
  its cut covers (`receipt-under-cut` passes, and reaches the same states as signing the receipt first).
- With rounds that is not safe. A voter's cut may lose to a cut from another round. B receipts a2, then signs the
  empty cut in round 1. A signs the cut a2 in round 2, then receipts a2, which its cut covers. Now a majority has
  receipted a2. B and C promise round 3, the highest vote they show is the empty cut, and it is decided
  (`receipt-after-vote`, MAJORITY-LOST in 12 steps).

A removal needs rounds, so the rule covers **every** later entry of the key.

### Split votes between two cuts

**With one vote per voter the removal can get stuck.** Three voters sign three cuts and no cut has a majority (STUCK
in 3 steps, nobody lost). This is the problem of section 4, so the removal must use the same rounds. Letting a voter
sign a second cut with no rounds is not a way out. Both cuts can reach a majority, and an entry that stood is held
(`two-cuts`, FLIP).

**The same rounds need two additions, rules 5 to 8.** A free choice that ignores the receipts drops an entry a
majority receipted (`cut-over-receipts`, MAJORITY-LOST in 7 steps). And a voter must not refuse the round's cut
because of its own receipt. B receipted a2. A and C promised round 1, its cut names no entry, C signed it, and A
stopped for good. Every later round must carry C's vote. If B refuses, no round ever decides (`refuse-own`, STUCK from
that state with rounds 1 to 4). B may sign, because A and C showed no receipt and have stopped receipting, so a2 can
never have a majority. With the rules, no state of the vote splits, drops an entry a majority receipted, or gets
stuck (1,469,704 states).

### What the holder needs

1. *It acts without a fork.* If it freezes only on seeing the fork, an entry past the cut stands
   (`removal-needs-both~FREEZE`, REMOVAL in 5 steps).
2. *A minority's removal does nothing.* If one signature is enough, the new key is accepted on one voter's word
   (`removal-minority~FREEZE`, NEW-KEY in 3 steps). A receipt-only signer does not count either
   (`removal-non-voter`, FREEZE in 4 steps).
3. *The cut names entries a majority of the voters holds* (`cut-unheld`, CUT-HELD). Safety does not need this: with
   CUT-HELD off the run passes. Without it a cut can name an entry that nobody can supply.

### Bounds

- The holder and the rounds are two models. The holder model gives each voter one vote and lets it refuse a cut that
  does not cover its own receipts. What links them is one property, checked in both: the cut that takes effect covers
  every entry a voter majority receipted.
- The vote: three voters, rounds 1 to 3, one voter lost, entries a2, a3 and b2, every voter holds every entry, no
  change of the voter list, one removal of one key.
- The holder: one to four voters, every cut of the entries present. Three voters with all entries (8,013,720
  states) have one holder, which entries reach in any order. Four voters have one holder and either no fork
  (1,485,222 states) or no a3 (2,924,460 states). Four voters with all entries were not completed. That run was
  stopped after 18 minutes. With two holders: one and two voters with all entries, and three without a3
  (6,284,960 states). A receipt-only signer: two voters, one holder, no a3.
- The entries after the fork are two on one branch and one on the other. The cut can only name accepted chain heads.
- Not checked: two removals of one key with different new keys, a removed key that belongs to a voter, a removal
  together with a change of the voter list, and dishonest voters. A dishonest owner is covered only as far as it
  offers any cut.
