# Findings from the model checks

Each finding below is a trace the checker produced (measured). The fix named is the rule the intended model uses. Each
one is a reading of the roadmap that the roadmap does not state. The owner has not ruled on any of them.

## 1. A late result can stand after a newer claim committed (claims, rule set `separate-records`)

The roadmap makes claim generations and the acceptance of a result two strict records. Nothing in it orders them.

Trace, with voters V1, V2 and V3:

1. V1 and V2 promise worker W1 generation 1. The claim commits.
2. V1 accepts W1's result for generation 1.
3. V1 and V3 promise worker W2 generation 2. The claim commits, because W2 thinks W1 expired.
4. V2 still holds generation 1. It accepts W1's result. With V1 that is a majority, so the result stands.

So a result from an expired claim stands after a newer generation committed. The stale completion case says it must
be refused. The intended model adds one rule: a voter that has accepted a result for a job promises no later
generation for it. In effect the claim and the result are one strict record. With it, every case in the model passes.

## 2. The new designated nodes can decide a record version the old nodes already decided (handover, `freeze`)

Trace, with list 1 = A, B, C and list 2 = B, C, D:

1. A and B commit record version 1 = x under list 1.
2. The change to list 2 is signed by old A and B and new C and D. A and B stop signing under list 1.
3. C and D have not seen x. They commit record version 1 = y under list 2.

Both proofs verify. The roadmap says "A strict entry decided under the old list still verifies", so a receiver holds
two records at one version. The intended model makes the change carry the record state its old signers held, and a
voter that learns the change learns that state. The roadmap does not say that the change carries state, or that new
voters must hold the last committed state before they sign.

## 3. Old voters must stop signing under the old list (handover, `carry`)

Trace: the change to list 2 is signed by old A and B and new B and D. Then A and C commit version 1 = x under list 1,
and B and D commit version 1 = y under list 2. Both verify. The rule that prevents it: a voter that signed or learned
a change of list signs nothing more under the older list. The roadmap implies this for honest voters but does not
state it.

## 4. "Covered before the fork was first reported" depends on arrival order (fork, `receipt-before-report`)

Read literally, each node checks whether it held the receipt before it saw the fork. Trace: D signs a receipt for a2
before it sees b2. N1 and N2 see both branches before the receipt arrives. D accepts a2, and N1 and N2 hold it. Until
the owner decides, the nodes disagree forever. The intended model uses "a trusted receipt covers the entry". An honest
designated node never signs two hashes at one number, so at most one branch can be covered. That reading is order
independent. Who reports the fork, and when, then plays no part.
