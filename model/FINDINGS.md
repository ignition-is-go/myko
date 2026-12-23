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

## 2. A change of designated nodes must carry each old signer's own votes (handover)

Voters sign one at a time. List 1 = A, B, C and list 2 = B, C, D. If the change carries only the commits its signers
knew (mutation `carry-committed`), an eight-step trace splits a record version:

1. A and B sign version 1 = x1 under list 1. That is a majority of list 1, so x1 commits.
2. B and C sign the change. Neither has learned that x1 committed, so the change carries nothing.
3. C and D learn the change and sign version 1 = y1 under list 2. Both proofs verify.

The same trace with no carry at all (`no-carry`) also splits. Rule in the model: each old signer's signature on the
change names its own votes, and a list-2 voter signs, for a version, the value the change carries for it. With it,
SPLIT holds on every state over 1.06M states, and a run can still commit version 2 under list 2.

## 3. A voter that signed a change signs nothing more under the older list (handover, `no-freeze`)

Trace: A signs x1 under list 1. B signs the change, then signs x1 under list 1, so x1 commits with A. C signs the
change, which commits carrying nothing for version 1, since B signed it before voting. C and D commit y1 under list 2.
Rule in the model: a signer of the change signs nothing more under list 1. Freezing voters that only learned the
change as well is not needed: the intended rules pass without it, and the variant with it also passes (measured).

Two more rules turned out not to be needed for SPLIT in this model (measured): a change committed on the old list's
majority alone, and a voter signing a second value at one version. The receiver still refuses the first, which the
verify model checks. The second cannot split because each list offers one value per version.

## 4. A forked entry stands only if receipts from a majority of the voters cover it (fork)

Read as "covered before the fork was first reported" (`receipt-before-report`), the outcome depends on arrival order
and holders disagree at rest (CONVERGENCE). Read as "one trusted receipt covers it" (`one-receipt`), it fails with
two voters: each honest voter signs a different branch, and both branches stand (HOLD, AT-MOST-ONE). The earlier
sentence "at most one branch can be covered" was false for more than one voter.

The adopted rule counts receipts from a majority of the voters, and never a receipt from a signer that does not vote
(`count-non-voter` is caught). It passes with one, two, three and four voters, and with a receipt-only signer. It
holds on every state: no holder lets a post-fork entry stand without that majority, at most one branch stands, an
entry that stands after the fork is seen is never held again before the removal (FLIP), and holders agree at rest.

The verifier's alternative, one receipt suffices unless receipts cover two branches (`alt-hold-both`), never lets
both branches stand and never leaves holders disagreeing at rest (measured with two, three and four voters). It does
flip: with two or more voters, a holder lets a2 stand on one receipt, then a receipt for b2 arrives and a2 is held
again. With one voter it is the adopted rule. The adopted rule has no flip, so it is the better of the two.
