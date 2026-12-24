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

## 2. What a new voter may sign after a change of the designated nodes (handover)

Voters sign one at a time. List 1 = A, B, C and list 2 = B, C, D. Two values, x and z, compete at version 1. Each old
signer's signature on the change carries its own votes.

**The safe rule.** Call a value *possible* when its carried votes, plus the old voters whose change signature the new
voter does not hold, make a majority of the old list. If one value is possible, the new voter signs only that value.
If two are possible, it signs nothing until another old voter's change signature arrives. If none is possible, it may
sign any value. SPLIT holds on every state (5,179,634 states).

Each restriction is needed. Dropping either one splits:

| rule for a new voter | result |
| --- | --- |
| any carried value (`pick-any`) | SPLIT in 9 steps |
| as the safe rule, but either value when two are possible (`pick-possible-either`) | SPLIT in 9 steps |
| the value a majority of the old list is seen to have signed, else any value (`pick-maj-free`) | SPLIT in 8 steps |
| only a value every carried vote names (`pick-unanimous`) | safe, 3,982,418 states, but can get stuck |
| the old majority's value, else the unanimous one (`pick-maj-unan`) | safe, 4,170,482 states, but can get stuck |
| the safe rule, using only the signatures the change committed with (`pick-possible-at-commit`) | safe, 4,192,178 states, but can get stuck |
| the change carries only known commits (`carry-committed`), or nothing (`no-carry`) | SPLIT in 8 steps |

"Weakest" means the weakest of the rules tried here. It is not a proof over all rules. The 9-step trace:

1. A and B sign x under list 1. x has a majority and commits.
2. B signs the change and carries x. C signs z under list 1, then signs the change and carries z. The change commits.
3. B and C learn the change. They hold one vote for x and one for z, and nothing from A. Both sign z under list 2.

The safe rule refuses step 3, because A's vote could complete either value.

Bounds: one change, four voters, two values at version 1 and one at version 2, one free value under list 2. A run with
two values at both versions was not completed.

## 3. Rules that stay beside it (handover)

- **A voter that signed the change signs nothing more under the older list.** `no-freeze` splits in 8 steps. The safe
  rule counts on this: a signer's carried votes are final. Freezing voters that only learned the change is not needed.
- **One value per version, under one list.** An earlier version of this file called this rule not needed. That was an
  effect of offering one value per version. With two values, `two-values` splits in 4 steps. The rule must be read per
  list version. If a voter that voted under the old list may never vote again at that record version, three split
  votes stay stuck through the change (`one-per-version`, STUCK in 3 steps).
- **Both majorities on the change.** With the CHANGE-PROOF check off, neither a change signed by the old majority alone
  (8,390,952 states) nor one signed by the new majority alone (8,763,000 states) splits a record. The safe rule already
  counts every old voter that has not signed the change as undecided. Both majorities stay as design rules, because
  the receiver refuses anything less (verify, `old-only` and `new-only`). Two more reasons are design judgment, not
  results: without the old majority two rival changes could each be valid, and without the new one a list could name
  voters that never agreed to serve. Only one change is modeled, so rival changes are not checked.

## 4. Strict commit can get stuck on a split vote (stuck, rounds)

**Yes, as written it can.** Three voters, three values, one version, three steps: A signs w, B signs x, C signs z. No
value can reach a majority, and no voter may sign again. With two values and three voters it cannot happen (237
states). Four voters can also split two against two (inferred, not run).

**A change of the list helps only in part.** Under the safe rule, a version whose carried votes disagree is decided
once enough change signatures show that no value is possible (192,626 states with two values, 414,292 with three). A
change to the same three voters does it as well (205,672 states). The other safe rules stay stuck, in 5 steps. But the
new voters can split in turn when they are free to choose: with three free values the version is stuck again in 8
steps. And the node list is itself a strict record, so a split vote on the change has the same fault (inferred, not
modeled).

**Numbered rounds remove it.** This is the smallest addition tried:

- A vote names a round within the version. A voter signs one value per round.
- A voter may promise a higher round. It then signs nothing in a lower one.
- A round from 2 up has one proposer and one value. The proposer needs promises from a majority, and each promise
  carries the voter's earlier votes.
- The value comes from the latest earlier round voted in. If that is round 1, the test of section 2 applies: the one
  possible value, wait while two are possible, any value when none is.

With three voters, three values and rounds 1 to 3, no state splits and a decision stays reachable from every state
(64,224 states). Each part is needed: `round-free`, `vote-below-promise` and `round-two-values` all split. Reachable
means that some continuation decides. It does not mean that competing proposers always finish.

**The design text does not imply rounds.** Its signed vote holds the owner, record, record version, list version and
hash, with no round, and it treats two different signatures at one version as proof of a fault. Its numbered terms
belong to swarm voters. Bounds: rounds are modeled without a change of the list, and the two together are not checked.

## 5. A forked entry stands only if receipts from a majority of the voters cover it (fork)

Read as "covered before the fork was first reported" (`receipt-before-report`), the outcome depends on arrival order
and holders disagree at rest (CONVERGENCE). Read as "one trusted receipt covers it" (`one-receipt`), it fails with
two voters: each honest voter signs a different branch, and both branches stand (HOLD, AT-MOST-ONE). The earlier
sentence "at most one branch can be covered" was false for more than one voter.

The adopted rule counts receipts from a majority of the voters, and never a receipt from a signer that does not vote
(`count-non-voter` is caught). It passes with one, two, three and four voters, and with a receipt-only signer (two
voters). It holds on every state: no holder lets a post-fork entry stand without that majority, at most one branch
stands before the removal, an entry that stands after the fork is seen is never held again, removal included (FLIP),
and two holders agree at rest.

The verifier's alternative, one receipt suffices unless receipts cover two branches (`alt-hold-both`), never lets
both branches stand and never leaves holders disagreeing at rest. That is measured with FLIP off
(`alt-hold-both~FLIP`, undecided, two voters with a3, three and four without). It does
flip: with two or more voters, a holder lets a2 stand on one receipt, then a receipt for b2 arrives and a2 is held
again. With one voter it is the adopted rule. The adopted rule has no flip, so it is the better of the two.

## 6. What a removal must carry, and what a holder needs before it acts (fork)

**The removal carries** the new key, the last accepted entry of each branch (its cut), and signatures from a majority
of the voters over that one content. **The holder needs only that.** It does not need both branches. From then on it
treats the key as frozen, lets old-key entries stand only up to the cut, and accepts the new key.

1. *A holder without both branches.* If it freezes only on seeing the fork, an entry past the cut stands: N1 holds e1,
   a2 and a3, a removal cut at a2 arrives, and a3 stands (`removal-needs-both~FREEZE`, REMOVAL in 10 steps).
2. *A minority's removal.* If one signature is enough, the new key is accepted on one voter's word
   (`removal-minority~FREEZE`, NEW-KEY in 5 steps). With the rule, a minority's signatures change nothing.
3. *An entry a voter majority receipted.* The rule that the removal names the last accepted entry conflicts with this
   when the owner may name any entry. Two of three voters receipt a3. A majority then cuts at a2, and a3 is dropped
   (`removal-below-receipt`, MAJORITY-LOST in 14 steps with three voters, 6 with one).

The rule that gives is the free choice of the cut. **A voter refuses to sign a cut below any entry it receipted, and
signs no receipt after it has seen the fork.** Any two majorities share a voter, so a cut below an entry that a
majority receipted cannot reach a majority. The second half matters too: a voter that signs a cut and then receipts a
later entry on the same branch loses that entry (`receipt-same-branch`, MAJORITY-LOST).

The rules pass with three voters and a3 (686,190 states) and with four (2,339,260 states), each with one holder. With
three voters, entries reach that holder in any order. With four, it starts with every entry, because the freer run
passed 14 GB without finishing. They also pass with two holders, for one and two voters with a3 and three without.
Both cuts take effect in some run (REMOVAL-LIVE).
An entry past the cut that a holder accepted before it saw the fork, and that no majority receipted,
is held when the removal arrives. That is by design. The removal is a strict record, so voters that sign different
cuts can split and get stuck as in section 4.
