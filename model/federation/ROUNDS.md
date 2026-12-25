# Strict commit by numbered rounds, with changes of the node list

This file states one protocol for strict records and the model runs that back it. The checkers are
[rounds.py](rounds.py), [removal.py](removal.py) and [level.py](level.py). Run all three with
`python3 model/federation/rounds.py [-v] [--filter=TEXT] [group ...]`.

The core is Paxos for each version of each record. The node list is changed by a decision of the old list that carries
the old voters' state (a known design, not a result of these runs).

**The text at 92c80b90 was not safe to build from.** The model passed because it kept rules that the sentences did not
state. This model does what a literal reader does. Each part of a sentence is a named rule that a run can drop, every
message is kept forever and may arrive late or twice, and a voter may be caught between reading and writing. The old
text splits a version in 8 steps in this model (group `literal`).

## The protocol

1. **Vote.** A vote is a voter's signature over the text `myko/vote/3`, the owner, the record (root, type, subject),
   the record version, the list version, the round, the hash of the change, the start id and count of the signature
   (see "A voter restored from a backup") and, for a change of the list, what sentence 10 makes it carry. The hash
   leaves the acceptances of sentence 9 out.
2. **Round.** A round belongs to one list version. It is a number and the node id of the one proposer that may use it,
   ordered by number and then id. Numbers start again at 1 under each list version, and a voter refuses to promise a
   number more than one above the number of its own round for that record.
3. **Disk.** For each record a voter keeps on disk its own round, its newest finished version and its kept vote. Its own
   round is the highest it promised or signed in under the current list. Its kept vote is the last vote it signed or
   took over. Votes and finished versions are always kept, shown and carried whole. Whole means with the change, and
   with the acceptances (9) or the statements of readiness (16) that the change needs. A whole vote also comes with the
   finished version below it.
4. **One step at a time.** A voter reads, checks and writes each promise, vote, receipt and move to a new list in one
   transaction for the whole owner, and sends only what is already on disk.
5. **Promise.** A promise is a voter's signed answer, for one record, one list version and one round above its own, that
   it will sign nothing for that record under that list version in a lower round. It shows the voter's newest finished
   version and its kept vote, both whole.
6. **Proposal.** With promises for its round from a majority of the current list's voters, itself included, a voter may
   propose the version after the newest finished one that it holds or was shown. The change must be the one named by the
   highest vote (11) shown for that version, and is free only when no vote for that version is shown. The same promises
   serve for later versions in that round. A sole voter is no exception.
7. **Signing.** A proposal travels with its promises and the finished version below it. A voter signs it when the
   promises bear out sentence 6, the round is not below its own, it has signed no other change for that version in that
   round, it does not hold that version finished, and the change is valid judged only by itself and the finished version
   below, never by something that one voter knows and another may not. A voter that signs also keeps that finished
   version. The proposer is bound by all of this and signs first.
8. **Decision.** A version is decided when a majority of one list's voters signed the same version, list version, round
   and hash, and the finished version carries those votes.
9. **Change of the list.** The node list is a strict record whose version is the list version, so the current list's
   voters decide its change under these same sentences. They sign it only when it carries an acceptance signed by every
   voter that it adds, and acceptances signed by a majority of the new list's voters.
10. **What that vote carries.** A vote for a change of the list carries, for the owner's other records, each kept vote
    whole, own or taken over, whose version the voter does not hold finished, the hash of a table that names the newest
    finished version of every record it holds, and the receipts that bind it. From then on the voter signs nothing
    under the old list but promises and votes for the change of the list.
11. **Move.** Votes of a record are ordered by version, then list version, then round. A node acts only under the
    newest list it moved to, and may pass over a list. A node, on the new list or not, moves to it once, when it holds
    the finished change and every finished version that its tables name, or a later one. The same change may be finished
    in more than one round, with other votes and tables, and a node may move with any of them. For each record it then
    takes over the highest vote carried if that is higher than its own. A vote for list version L+1 names list version
    L. A voter that holds that change finished and has not moved still promises, proposes and signs it under sentences
    5, 6 and 7, as if it did not hold it, and nothing above it. A node keeps the tables until every voter of the new
    list signed something under that list or a newer one, or until the node itself moved to a newer list.
12. **Receipts.** A voter signs receipts for one branch of a fork only, and carried receipts bind it like its own. A
    branch stands when a majority of one list's voters signed receipts for it under that list version. Receipts under
    two list versions are never added together.
13. **Removal of a key.** It is a strict record with one version, whose change names the new key and the last accepted
    entry of each branch, called the cut, and those entries travel with the change. A promise for it also shows the
    receipts that bind the voter for that key, each with its signer and its list version.
14. **Receipts and the cut.** From its first promise for a removal, its first vote for one, own or taken over, or the
    moment it holds one finished, a voter signs no more receipts for that key. A proposer that is free to choose takes
    a cut that covers every receipt shown.
15. **Old votes.** A vote for a removal does not count in sentence 6 when a receipt shown was signed by a
    voter of a list version newer than that vote's, under that version.
16. **Change of a level.** A change of a package's level is valid only with statements of readiness for that major
    signed by a majority of the voters of the list that the vote names. A statement names the voter, the package, the
    newest major that its build reads, and the finished version that the change follows. It counts for that change only.
    A level is never lowered. When a change was carried to a new list and lacks statements there, voters of the new list
    whose builds read that major add theirs.

What follows from them:

- **One voter.** Its own promise and vote are a majority, so a decision needs no message. Sentence 6 still binds it. A
  sole voter that skips it overwrites a version decided before a change from three voters to one
  (`sole-voter-skips`, SPLIT in 8 steps).
- **Half decided versions at a change.** Two majorities of the old list share a voter, so a version that may have been
  decided is carried whole or named in a table. The new list finishes a carried one with the same change. A new voter
  that holds the named ones never votes on them again. What is neither carried nor named was not decided.
- **Two changes in a row.** A voter moves only when it holds everything named, so its own table names it again. A vote
  it took over is its kept vote, so it carries that on. The newest change alone is enough for every voter, also for one
  that was on a list between and passed over it.
- **A voter that comes back after a year.** The promises it gave and the ones it collected name an older list version.
  No voter that moved signs for them or counts them (5, 11). Its kept vote ranks below every vote for that version
  under a newer list (11).
  It moves with the newest change like any other voter (group `return`).
- **Two rival changes** are two values for one version of the list. A voter that signed one may sign the other in a
  higher round.
- **Competing proposers** can delay each other without end. The runs show that a decision stays possible, not that
  every schedule reaches one. A proposer that is refused waits a random time.
- **The proposer goes offline.** Any other voter takes the next round. No voter is bound to one proposer.
- **A claim and a result for one job** are two values for the next version of one record, so at most one is decided.

## What was wrong in the text at 92c80b90

Every row is a run that fails when only that correction is left out. Group and rule name it in the tables below.

| fault | correction | the run without it |
| --- | --- | --- |
| 1. A vote in an old round hides a later one | Signing in a round raises the voter's own round (7) | `vote-no-promise`, SPLIT 11 |
| 2. A change that arrives again erases a vote | A voter moves once to each list version (11) | `move-again`, SPLIT 12 |
| 3. Two changes signed in one round | One change for each version in a round (7) | `two-in-a-round`, SPLIT 6 |
| 4. The proposer signs below its own promise | The proposer is bound by sentence 7 | `proposer-exempt`, SPLIT 8 |
| 5. A vote between reading and signing a change | One transaction (4) | `torn-carry`, SPLIT 13 |
| 6. Receipts taken over are not carried on | "The receipts that bind it" (10) | `carry-own-receipts`, BOTH-STAND 7 |
| 7. Receipts under two lists are added | Never added (12) | `receipts-add`, BOTH-STAND 9 |
| 8. A sole voter skips the check | No exception (6) | `sole-voter-skips`, SPLIT 8 |
| 9. A round number that nobody can pass | At most one above the voter's own (2) | `any-number`, LOCKED 2 |

For fault 1 one correction is enough. The kept vote can stay "the last one", because no later vote can be lower.

The literal model shows five more:

| fault | correction | the run without it |
| --- | --- | --- |
| 10. A vote signed between reading the kept vote and sending the promise | One transaction (4) | `torn-promise`, SPLIT 9 |
| 11. A promise given between checking a proposal and signing it | One transaction (4) | `torn-vote`, SPLIT 9 |
| 12. A promise from the old list counted under the new one, because the numbers start again | A promise names its list version (5) | `restart-rounds`, SPLIT 10 |
| 13. "A receipt signed under the current list" misses one from the list between, across two changes | Newer than the vote (15) | `only-current-list`, MAJORITY-LOST 15 |
| 14. A receipt signed between reading the receipts and sending the promise for a removal | One transaction (4) | `torn-receipts`, MAJORITY-LOST 7 |

"Even when none is carried" is gone. A run where the carried vote replaces the voter's own, and one where the voter
keeps the higher of the two, both pass (`replace-own` is the first). The text now has the second, which never drops a
vote.

The final review of 88f741e8 showed that this model still kept rules which no sentence stated. These were found:

| what the model did, and no sentence said | now | the run without it |
| --- | --- | --- |
| 15. Votes were ordered by version before list version and round | Stated (11) | `version-first`, SPLIT 12 (ABC to C) and 16 (ABC to BCD) |
| 16. A proposal brought the finished version below it, and the voter kept that | Stated (3, 7) | `below-missing`, SPLIT 11 |
| 17. A proposer that was shown a vote for a version above the next one waited | Dropped. With 16 no such vote is shown | It hid that `below-missing` splits. It was reported as STUCK |
| 18. A frozen voter promised rounds of the change of the list. Sentence 10 forbade it | Stated (10) | `frozen-no-promise`, STUCK 3 |
| 19. Old messages were kept forever, and with them the tables | Stated (11) | `tables-dropped`, STUCK 3 |
| 20. A voter moved through every list in order | Dropped. A voter may pass over a list (11) | passes (groups `chain` and `return`) |
| 21. A vote for a change named no finished version for a record with an open vote | Dropped. The table names every record (10) | passes |
| 22. A voter that is not on the new list never moved, unless it was on a later one. Sentence 11 made it act under the new list as soon as it held the change | It moves like every other node, and only when it holds what the tables name (11) | `removed-not-held`, STUCK 8 |
| 23. A round of an older list with the same number was another round | Stated (2) | not a rule that can split. Without it a voter only refuses more (inferred) |

Fault 22 is new, and the review did not have it. In A, B, C to A, B, D, voters B and C decide a version and only B holds
it finished. A and B sign the change, and the table of B names that version. C hears of the change and stops acting
under the old list. Now B is lost. No machine that is left can show the finished version, so nobody moves, and A alone
cannot sign the change again. With sentence 11 as it is now, C stays under the old list, and A and C sign the change
again with the open vote of C. Whoever moved holds everything that the next one needs.

Two rules of the text were not strong enough or were never dropped alone:

| rule | now | the run without it |
| --- | --- | --- |
| 24. A and B alone met sentence 9 for A, B, D, so a mistyped D passed | Every added voter accepts (9) | `added-by-majority`, STUCK 3 |
| 25. A node acts only under the newest list | Dropped alone for the first time (11) | `serves-old-list`, SPLIT 12 |

The review of f0624f8a found two more, 26 and 27. Both came from a role or a state that the model did not have. So every
role was set against every state (next section), and that found 28 to 31.

| fault | correction | the run without it |
| --- | --- | --- |
| 26. A node that signs receipts and does not vote is not bound by sentence 14. It votes later, and its receipt voids a cut that was decided | Only the receipt of a voter of that list version voids a vote (15) | `any-signer-voids`, SPLIT 10 (A to A to R) and 18 |
| 27. Sentences 7 and 9 forbade to sign a change again that the voter holds finished, and the correction of fault 22 needs that | The voter that has not moved still signs it (11) | `held-not-signed`, STUCK 8 |
| 28. With sentence 6 a voter that holds list version 2 and has not moved proposes list version 3 under list 1 | Nothing above it (11). A vote for version L+1 names list L | `above-held`, LIST-SPLIT 6 |
| 29. A change finished twice has two sets of tables. A node that keeps to the first one can wait for a version that is lost | Any finished form will do (11) | `first-form`, STUCK 8 |
| 30. A new voter that holds the removal finished, by name and without a vote, signs receipts past the cut | Receipts stop there too (14) | `receipt-after-finished`, MAJORITY-LOST 11 |
| 31. "Drops the tables when it holds a newer finished change". It may be unable to move with the newer one, and another voter needs the older tables | Only when it moved to a newer list (11) | `tables-dropped-early`, STUCK 12 |

## Every role against every state

`f` is reached by the runs of f0624f8a, `n` only by the runs added since, `-` by no run, and `x` cannot be. The columns
are for one node under the list that it acts under. "Open vote" is a vote of another record than the list whose version
it does not hold finished. In the removal runs that record is the removal.

| role | holds a finished change, not moved | moved | not moved yet | open vote | no open vote | promised | not promised |
| --- | --- | --- | --- | --- | --- | --- | --- |
| voter that stays | n | f | f | f | f | f | f |
| voter that the change removes | n | f | f | f | f | f | f |
| proposer | n | f | f | f | f | f | f |
| added, before its list | n | f | f | f | f | x | f |
| removed, not on a later list | - | f | x | f | f | x | f |
| returning, before its list | n | f | x | f | f | x | f |
| receipt signer without a vote | - | n | n | n | n | x | n |
| reader | - | x | - | x | - | x | - |
| restored, before its return | n | n | f | f | f | f | f |
| voter, removal held finished | - | n | n | x | n | n | n |
| receipt signer, removal held finished | - | n | n | x | n | x | n |

What the pairs that no run reaches could do (inferred):

- **Removed, not on a later list.** It signs nothing more. It can only hand on what it holds.
- **Reader.** It has nothing to move. It checks a finished version against the voters of the list version that the
  version names, which it knows from the history of the list, whatever list is the newest. It may keep and hand on
  tables like any node.
- **Receipt signer, and the removal runs, with a held change.** `removal.py` has no such state. The node acts under
  its old list until it moves, exactly as one that has not heard of the change, and that one is in every run. Its
  change of the list has one round there, so there is nothing to sign again.
- **Restored, with receipts for a removed key.** Not run. The change that brings the voter back is signed by a majority
  without it, and that majority shares a voter with every majority that signed receipts.

## A round number that nobody can pass

| way | what is wrong with it |
| --- | --- |
| A number one above the highest shown by signed promises | One dishonest voter signs a promise for any number itself. Only promises of a majority would prove anything, and they add bytes to every request |
| Numbers without a limit | A request with a number of a megabyte is copied into every later promise, vote and finished version of that record. It needs a ceiling on size |
| Numbers that start again with each list version | It frees the records and not the list itself, whose change is the way out. The text has it anyway, because a promise holds for one list version |
| **At most one above the voter's own number** | **Chosen.** No proof, no ceiling, no clock, one comparison with what is on disk |

A hostile node then moves one voter by one number for each request, and the voter signs and writes each time. To use up
64 bits at 24,000 signatures a second takes more than 20 million years (inferred from the measured signing rate). The
cost is a voter far behind the others. A proposer asks it for each number between, or lets it sign, because a vote
needs no promise by that voter and lifts it to the round at once. A hostile node pays as many requests as it causes.

## The size of a change of the list

A vote for a change carries whole only the versions that are open, which are few. The finished ones are named in a
table of 40 bytes each, a hash of the record and a version. The signature covers the hash of the table, and the table
travels beside the change. Every node that has it keeps it until every voter of the new list signed something under that
list or a newer one, or until the node moved to a newer list itself, because a voter that comes late may find only one
mover alive (`tables-dropped`). A newer change in hand is not enough (`tables-dropped-early`). No later reader of the
change needs it. Leaving the names out splits (`no-names`, SPLIT 13 with one change, 18 with two), and so does moving
without holding what they name (`names-not-held`, SPLIT 13).

For an owner with 100,000 strict records that replaces one of three voters:

| what | bytes | time |
| --- | --- | --- |
| Before the change, while the old list works: the new machine copies the records like any replica | about 200 MB at 2 KB each (inferred) | 200,000 signatures at 8,600 a second on one core, 23 s (rate measured on a busy machine, sum inferred), plus the transfer |
| The change, kept in history | two votes, their open versions, two hashes of 32 bytes, the acceptances: a few KB (inferred). Before, about 200 MB for each signer | none |
| The tables, dropped when every new voter moved | 4 MB for each old signer, 8 MB in all (measured size of 100,000 rows). Tables with the same hash are sent once | 0.6 s at 100 Mbit/s (inferred), 0.08 s to sort and hash and 0.07 s to compare (measured) |
| What was finished since the copy | 2 KB for each such record (inferred) | none to speak of |

So the new voter can vote about a second after the change is finished if it was a caught-up replica, and after about
40 s at 100 Mbit/s if it starts with nothing (inferred). Strict records of that owner wait from the moment a majority
of the old list signed the change until a majority of the new list has moved. Ordinary writes go on.

## For the operator

**Replace one machine at a time.**

1. Add the new machine as a plain replica. Wait until it reports that it has caught up.
2. Start the change. The new machine must accept it first, so a mistyped machine stops here and nothing has changed.
   Leave every machine on, the one you retire too.
3. Wait until a majority of the new list reports the new list version. Until then any one of the machines may fail and
   the change still finishes (measured for three voters, A, B, C to A, B, D. Any three of the four hold both
   majorities. With the old sentence 11 this was not so, see fault 22).
4. Now turn the old machine off. From here on any one machine of the new list may fail (measured for A, B, D, also when
   the third voter has not moved yet).

**If the new machine is lost after it accepted**, the change still finishes with A and B, and the project works
(measured). A, B, D then has no machine to spare. Keep A and B on and replace D with a second change. If A or B is lost
too, nothing may be decided until one of the lost machines is back (measured, stuck after 3 steps).

If you replace more than one machine in one change, a majority of the old machines and a majority of the new ones must
both stay on from step 2 until step 3 is reached. If an old machine leaves early, the change can hang. The shortest
case is one step (measured).

**If both new machines vanish half way** when A, B, C becomes A, D, E:

- While fewer than a majority of the old machines have signed, the others can still decide another list, as long as a
  majority of them is on and none of that majority has signed (inferred from sentence 6).
- Once A and B have signed, there is no way out short of recovery keys (measured, stuck after 4 steps). The list A, D,
  E is decided, and D and E may have acted under it unseen, so no rule can let A and B take it back. If D or E comes
  back, the change goes on where it was.
- Replacing one machine at a time avoids this. A and B are a majority of A, B, D without D.

Sentence 9 keeps a list with a machine that never existed from being signed (`no-acceptance` and `added-by-majority`).

**If a level was half raised when the list changed**, the raise waits for a majority of the new list that reads the new
major. Upgrade the build on those machines. A machine that reads it states so, and the raise finishes (measured). Until
then the levels stay as they are, and other records and changes of the list go on (inferred).

## Removals

Two rival cuts are two values of one version, so no two removals can contradict each other. A voter must not refuse a
cut because of its own receipts. If a cut that misses its receipt may be decided, every later round must propose that
cut, and the voter would refuse for good (`refuse-at-vote`, STUCK). So the receipts are shown in the promise, before a
cut is chosen.

Stopping only the receipts past the cut is not enough, because the cut is not known at the promise. A proposed removal
therefore stops receipts for that key for good at the voters that promised, so finish a removal once it is proposed. A
voter that signed a change of the list signs no receipts until it has moved. Receipts of a signer that does not vote
go on.

Sentence 15 is safe for this reason (inferred, and the runs agree). A voter of list 2 that signs a receipt under list 2
moved to it and knows no vote for the removal, open or finished (14). A cut decided under list 1 is named or carried in
every finished change to list 2. So that receipt proves that no older vote was part of a decision. A node that signs
receipts and does not vote is not bound by sentence 14, so its receipt proves nothing, also when that node votes under
a later list (`any-signer-voids`). A free cut still covers it.

A holder that acts on a removal accepts old-key entries only up to the cut. That part is in the checker of
[FINDINGS.md](../FINDINGS.md) section 6 and is not repeated here.

## A voter restored from a backup

This is not part of the sentences. They assume that a disk never goes back. A voter whose disk was put back to an older
backup has forgotten promises and votes that others hold, and a version splits in 8 steps (`restore-unnoticed`).

1. **Admission.** The list names each voter by its node id and its admission, 16 random bytes that the voter keeps in
   its journal. It signs as a voter only while the newest list it moved to names that admission. An ordinary
   start changes nothing here.
2. **Start and count.** Every signature names a start id and a count. The start id is new each time the journal is
   opened. The count goes up by one for each signature. The journal keeps the highest count of each start, written in
   the same transaction as what was signed, before the signature is sent.
3. **Lacks.** A journal lacks a signature of its own voter when it does not name the start of that signature, or when
   the highest count it keeps for that start is lower. Otherwise it holds everything that was signed up to there,
   because one start writes one journal in order.
4. **New admission.** The tool that restores a backup puts a new admission in the journal. A voter that is shown a valid
   signature of its own key that its journal lacks does the same before it answers anything. Peers show a voter the
   newest signature of its own that they hold. No list names the new admission, so by rule 1 the voter has stopped.
5. **What it may still sign.** One thing, the acceptance (9) of a list that names its new admission. It signs no
   promise, vote, receipt or statement of readiness. It goes on as a replica. It copies finished versions, and it moves
   when it holds what a change names.
6. **Return.** A list with the new admission is a change of the list, and the voter counts as added, so its acceptance
   is needed. The current list decides that change without its vote. It votes again once it moved to that list. A
   change that was decided before, and names the old admission, does not bring it back.

| run | result |
| --- | --- |
| No rule | SPLIT 8 (`restore-unnoticed`) |
| Every peer shows what it holds before the voter signs | pass |
| Only the peer that it answers shows what it holds | SPLIT 8 (`restore-noticed-late`) |
| It votes for the change by which it returns | SPLIT 16 (`restore-own-vote`) |
| The tool marked the journal | pass |
| It is put back to before an older change, and moves with that change first | pass |
| Any change brings it back | SPLIT 14 (`restore-any-change`) |

**What is left.** Showing alone does not close it. B and C decided x. B is restored without the tool, C is off, and A
holds none of the lost signatures. B then decides another value with A before anybody notices. So the tool is the
protection, and rule 4 finds a disk that was put back by other means, if a peer that knows better is reached in time.

Why the return is safe (inferred, and the runs agree). The change is decided by a majority of the old list without the
restored voter. Every decision and every branch that stands under the old list has a voter in that majority, which
still has its disk and carries what it knows.

## Lists of one and two voters, and the recovery key

A list of one or two voters has no majority without the restored voter, or without one that is lost for good. The
recovery key then signs the change of the list in the place of that voter. It signs the same text as a vote for the
change. It signs nothing else, and carries nothing, because a key has no disk.

- **Two voters.** The other voter signs too, with everything that sentence 10 makes it carry. Every decision of two
  voters has its vote, so nothing decided is lost. This is as safe as any change of the list (measured). The key beside
  the restored voter alone splits in 15 steps (`restore-key-alone`).
- **One voter.** Nobody else has a vote to carry. Before the key signs, the owner asks every replica for its newest
  finished versions, and the change names the newest of each record in a table. The kept votes of the restored journal
  are carried too. A version that the lost disk finished, and that no replica that was asked holds, can be decided
  again with another value. No rule closes that. A node that holds the recovery change must refuse a version of an older
  list above the ones that its table names, and tell the owner when it applied one before (inferred, not modeled).
- **Both of two voters lost or restored** is the case of one voter (inferred).
- With three voters or more the key is needed only when a majority is lost or restored. The voters that are left sign
  as above, and what only the lost ones finished has the same gap as with one voter (inferred, not modeled).

The rank of the keys and the time in which a higher key can undo a change are not part of this file.

## What a normal decision costs

A round trip is one message to the voters and their answers. The counts are the fewest that decide.

| voters | first decision by a proposer on a record | next versions by the same proposer | votes in the finished version |
| --- | --- | --- | --- |
| 1 | no round trip, 1 signature (its own promise goes to nobody) | no round trip, 1 signature | 1 |
| 3 | 2 round trips, 4 signatures (2 promises, 2 votes) | 1 round trip, 2 signatures | 2 |
| 5 | 2 round trips, 6 signatures (3 promises, 3 votes) | 1 round trip, 3 signatures | 3 |

A change of the list adds one round trip and a majority of the new list's signatures, for the acceptances.

## Changes to the signed format

Against 88f741e8:

| item | change |
| --- | --- |
| Every signature of a voter | Names a start id and a count (see "A voter restored from a backup"). The text of a vote is `myko/vote/3` for that |
| The node list | Names the admission of each voter beside its node id. The acceptance covers it, because it covers the hash of the list |
| A change signed by a recovery key | The text of a vote for that change, with the key in the place of the voter and nothing carried |
| Statement of readiness | Voter, owner, package, newest major, and the finished version that the change follows. Outside the hash of the change, as acceptances are |
| Vote, promise, table, receipt | None |

88f741e8 against 92c80b90:

| item | change since 92c80b90 |
| --- | --- |
| Vote on a record | None. `myko/vote/2`, owner, root, type, subject, record version, list version, round, change hash. New only in words: the hash leaves out the acceptances |
| Vote on a change of the list | It is the same text with more at the end. It carried one cast for every record. Now: the open votes only (record, version, list version, round, hash), the hash of the table of finished versions, and the receipts that bind the voter, each with its list version |
| Table of finished versions | New, unsigned, `myko/finished-table/1`: rows of record hash and version, in order. The hash is what the vote covers |
| Promise | The list version was there and now matters, because numbers start again. For a removal each receipt shown has its list version |
| Receipt | None. It names its list version already (read from code), and sentences 12 and 15 need that |
| Acceptance | None. Owner, list version, hash of the new list |
| On disk | The voter's own round now rises with a vote. Nothing else is new |

Against `libs/myko/entry/src/strict.rs` on the federation branch at f4c20e35 (read from code): `Ballot`, `Decision`
and `ListChange` gain a round, `Outgoing` becomes the voter's vote on the list with what sentence 10 names,
`ListProposal::incoming` signs owner, list version and list hash only, and `Promise` is new.

## Earlier rules

| rule | verdict |
| --- | --- |
| A claim and the acceptance of its result are one strict record | Stands. Not rerun here |
| A change of the list carries each old signer's votes | Open votes whole, finished versions by name |
| A voter that signed a change signs nothing more under the older list | Stands (sentence 10). `no-freeze` splits |
| A forked entry stands only with receipts from a majority of voters | Stands, for the voters of one list version |
| A voter refuses a cut below an entry it receipted | Goes (`refuse-at-vote`) |
| New-voter rule: sign only the one possible value, wait while two are possible | Goes (sentence 11) |
| One value per version under one list | Goes. One value per version in one round |
| Both majorities sign a change | The new list's majority accepts first, then the old list's majority decides |
| Two signatures at one version prove a fault | Two in one round of one version prove it |

## Results

Every number in this section is measured. The groups ran on a busy machine, several at a time, so the
times are high. `literal` to `record` below are one run of each group on the final model. "Steps" is the length of
the shortest trace. `-v` prints the traces. A run that is meant to fail says so in its group: `literal` is the old
text, and three `live` runs, four `bad` runs and one `level` run show what the rules do not promise.

**literal**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| the old text, ABC | 2,369 | 0 s | SPLIT 8 | none |
| the old text, ABC to BCD | 28,511 | 2 s | SPLIT 10 | none |
| the old text, ABC to D | 1,604 | 0 s | SPLIT 8 | none |

**rounds**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| 3 voters, 1 version, rounds 1-3 | 181,148 | 23 s | pass | `promise-in-memory` SPLIT 9, `vote-in-memory` SPLIT 7, `torn-promise` SPLIT 9, `torn-vote` SPLIT 9, `sign-below-promise` SPLIT 8, `minority-promises` SPLIT 6, `free-choice` SPLIT 8, `take-lowest` SPLIT 11, `proposer-exempt` SPLIT 8, `two-in-a-round` SPLIT 6, `vote-no-promise` SPLIT 11 |
| 3 voters, 1 version, rounds 1-4 | 778,984 | 93 s | pass | `mixed-rounds` SPLIT 12 |
| 3 voters, 2 versions, rounds 1-2 | 92,863 | 10 s | pass | `free-choice` SPLIT 8, `below-missing` SPLIT 11 |
| 4 voters, 1 version, rounds 1-2 | 14,137 | 2 s | pass | none |
| 5 voters, 1 version, rounds 1-2 | 368,733 | 93 s | pass | none |
| 1 voter, 2 versions, rounds 1-2 | 49 | 0 s | pass | none |

**change**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| ABC to BCD, 1 version | 225,414 | 35 s | pass | `restart-rounds` SPLIT 10, `torn-carry` SPLIT 13, `show-own-only` SPLIT 12, `no-freeze` SPLIT 12, `carry-nothing` SPLIT 12, `no-names` SPLIT 13, `names-not-held` SPLIT 13, `minority-change` SPLIT 11, `move-again` SPLIT 12, `serves-old-list` SPLIT 12 |
| ABC to ABC, 1 version | 94,412 | 10 s | pass | `round-before-list` SPLIT 16 |
| ABC to BCD, own vote replaced | 228,756 | 31 s | pass (`replace-own`) | none |
| ABC to ABC, own vote replaced | 101,440 | 9 s | pass (`replace-own`) | none |
| AB to BC, 1 version, rounds 1-2 | 40,064 | 3 s | pass | none |
| AB to BC, 2 versions | 3,360 | 0 s | pass | `no-names` pass, `carry-nothing` pass |
| ABC to C, 2 versions | 98,264 | 10 s | pass | `version-first` SPLIT 12 |
| ABC to BCD, 2 versions | 9,573,116 | 992 s | pass | `version-first` SPLIT 16 |
| ABC to D | 262,655 | 19 s | pass | `sole-voter-skips` SPLIT 8, `take-lower` SPLIT 9 |
| A to ABC | 104,368 | 7 s | pass | `sole-voter-skips` SPLIT 2 |

**rival**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| ABC to BC or AB, change rounds 1-2 | 5,715,062 | 403 s | pass | none |
| ABC to BCD or ABD, 1-3, the list alone | 2,836,466 | 338 s | pass | `list-free-choice` LIST-SPLIT 8, `list-below-promise` LIST-SPLIT 8 |

**chain**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| A to B to C | 5,412 | 1 s | pass | `carry-own` SPLIT 8, `carry-nothing` SPLIT 6 |
| A to B to A or AB, changes are held | 3,144 | 0 s | pass | `above-held` LIST-SPLIT 6 |
| AB to B to BC | 5,212 | 0 s | pass | none |
| AB to BC to CD | 31,314 | 3 s | pass | `no-names` SPLIT 18 |
| ABC to BCD to D | 6,253,317 | 854 s | pass | `no-names` SPLIT 13 |

**return**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| A stays, ABC to ABD | 225,414 | 16 s | pass | `restart-rounds` SPLIT 10, `serves-old-list` SPLIT 12 |
| A leaves and returns, AB to B to AB | 480,862 | 24 s | pass | `restart-rounds` SPLIT 7 |
| A leaves and returns, ABC to BCD to ABC | 6,135,627 | 408 s | pass | `restart-rounds` SPLIT 10 |
| A stays through two, ABC to ABD to ABC | 6,135,627 | 469 s | pass | `restart-rounds` SPLIT 10 |
| live: A leaves and returns, AB to B to AB | 7,009 | 0 s | pass | none |
| live: A leaves and returns, ABC to BCD to ABC | 979,958 | 134 s | pass | none |

**live**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| 3 voters, 1 version | 134,650 | 10 s | pass | `refuse-second` STUCK 3 |
| 3 voters, 2 versions | 21,381 | 1 s | pass | none |
| 5 voters, 1 version | 603,903 | 83 s | pass | none |
| AB to BC, 1 version | 3,964 | 0 s | pass | `hash-only` STUCK 7, `list-refuse-second` STUCK 1 |
| AB to BC, 2 versions | 4,334 | 0 s | pass | none |
| ABC to ABD, majorities stay | 959,330 | 138 s | pass | `tables-dropped` STUCK 3, `removed-not-held` STUCK 8 |
| ABC to BCD or ABD, majorities stay | 1,232,922 | 144 s | pass | `list-no-rounds` STUCK 1, `frozen-no-promise` STUCK 3 |
| ABC to ABD, the change is held before the move | 7,696,735 | 1580 s | pass | `held-not-signed` STUCK 8, `first-form` STUCK 8 |
| AB to ABC to C, changes are held | 1,224,984 | 177 s | pass | `tables-dropped-early` STUCK 12 |
| AB to BC to C, majorities stay | 101,039 | 4 s | pass | none |
| ABC to BCD, old voters leave early | 68 | 0 s | STUCK 1 | none |
| ABC to ADE, D and E vanish | 78 | 0 s | STUCK 4 | none |
| ABC to ADE, D and E never answered | 9 | 0 s | pass | `no-acceptance` STUCK 2 |
| ABC to ABD, D never answered | 52 | 0 s | pass | `no-acceptance` STUCK 1, `added-by-majority` STUCK 3 |
| ABC to ABD, D accepts and is lost, A and B stay | 831 | 0 s | pass | none |
| ABC to ABD, D accepts and is lost, A too | 113 | 0 s | STUCK 3 | none |

**bad**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| C signs or proposes twice in a round | 23,890 | 1 s | FOUND 6 | none |
| C also signs late and hides | 41,455 | 3 s | FOUND 6 | none |
| C shows a vote it invented | 2,251 | 0 s | NOT-FOUND 8 | none |
| B hides votes across ABC to BCD | 1,218,394 | 84 s | FOUND 12 | none |
| live: C dishonest, A and B finish | 3,588 | 0 s | pass | none |
| live: A names a version that is not there | 1,971 | 0 s | pass | none |

**removal**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| ABC, rounds 1-2, receipts to a3 | 112,914 | 6 s | pass | `receipt-after-promise` MAJORITY-LOST 6, `receipts-not-shown` MAJORITY-LOST 6, `cut-ignores-receipts` MAJORITY-LOST 6, `two-in-a-round` SPLIT 6, `torn-receipts` MAJORITY-LOST 7, `receipt-other-branch` BOTH-STAND 4 |
| ABC, rounds 1-3 | 920,496 | 84 s | pass | `free-choice` SPLIT 8, `vote-no-promise` SPLIT 11 |
| live, ABC, rounds 1-3 | 868,320 | 40 s | pass | `refuse-at-vote` STUCK 4 |
| live, AB to BC, rounds 1-2 | 18,252 | 0 s | pass | none |
| ABC to BCD, round 1 | 1,551,798 | 109 s | pass | `receipts-not-carried` BOTH-STAND 8, `ignore-taken-receipts` BOTH-STAND 8, `receipt-after-take-over` MAJORITY-LOST 10, `old-votes-count` MAJORITY-LOST 14, `receipts-add` BOTH-STAND 9, `receipt-after-freeze` BOTH-STAND 8 |
| A to B to C, rounds 1-2 | 24,240 | 1 s | pass | `carry-own-receipts` BOTH-STAND 7, `receipts-not-carried` BOTH-STAND 4 |
| R signs receipts, then votes, A to A to R | 929,712 | 49 s | pass | `any-signer-voids` SPLIT 10 |
| R signs receipts, then votes, AB to AB to BR | 6,393,632 | 299 s | pass | `any-signer-voids` SPLIT 18 |
| R votes, signs receipts, votes, AR to A to AR | 230,036 | 9 s | pass | none |
| the finished removal held, AB to C | 66,276 | 2 s | pass | `receipt-after-finished` MAJORITY-LOST 11 |
| the finished removal held, ABC to BCD | 1,654,762 | 138 s | pass | `receipt-after-finished` MAJORITY-LOST 13 |
| ABC to ACD to A, no round under ACD | 1,607,572 | 124 s | pass | `only-current-list` MAJORITY-LOST 15, `old-votes-count` MAJORITY-LOST 15 |

**restore**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| B restored, shown its signatures | 796,882 | 72 s | pass | `restore-unnoticed` SPLIT 8, `restore-noticed-late` SPLIT 8, `restore-own-vote` SPLIT 16 |
| B restored, marked by the tool | 871,763 | 63 s | pass | none |
| B restored to before a change of the list | 7,447,130 | 626 s | pass | `restore-any-change` SPLIT 14 |
| B of two restored, A and a recovery key, AB to BC | 46,276 | 3 s | pass | `restore-key-alone` SPLIT 15 |

**level**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| ABC to BCD, two raises of two packages | 2,905,682 | 105 s | pass | `statement-ages` UNREADABLE 9, `old-list-majority` UNREADABLE 9, `carry-bare` STUCK 5, `new-voters-silent` STUCK 7 |
| ABC to BCD, the new voters do not read it | 799 | 0 s | STUCK 6 | none |

**climb**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| 3 voters, numbers to 9, 6 requests | 23 | 0 s | pass | `any-number` LOCKED 2 |

**record**

| scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- |
| finished records, every signer subset | 183,126 | 0 s | pass | `mix-rounds` RECORD, `mix-hashes` RECORD, `other-list` RECORD, `count-non-voter` RECORD, `half-counts` RECORD, `no-carried` CHANGE-RECORD, `no-new-accept` CHANGE-RECORD, `added-missing` CHANGE-RECORD, `old-minority` CHANGE-RECORD, `new-minority` CHANGE-RECORD, `accept-other-list` CHANGE-RECORD |

87 of 87 rule breaks (a group and a rule) are caught. The runs took 9,095 s together, and no process more than 2.1 GB.

### One dishonest voter of three

It **can** split a version. Whether that is found depends on what it did:

| what it does | found |
| --- | --- |
| signs or proposes two changes in one round | Yes, by its two votes |
| hides a vote in a promise, or signs below a promise | Yes, by its signed promise, which travels with the proposal, and its vote |
| hides a vote in its vote for a change of the list | Yes, by that vote and its older one |
| shows a vote it invented, with no promises behind it | No. To close it, every vote shown must come with the promises behind its round (inferred). The design already says that a majority assumes honest voters |

It **cannot** stop the two honest voters from deciding. It cannot block a change of the list by naming a version that
does not exist. No honest voter moves with such a change, and the other two sign the change again in a higher round.

### What is argued by hand only

- Acceptances leave the hash (1), because the list vote is signed over a hash that must not change when they arrive.
- The table hash, the size figures and the way out before a majority signed.
- Three or more rounds together with two versions and two changes were not run. More rounds repeat the same step (the
  usual induction over rounds, inferred).
- Records share only the list, so one record stands for all (inferred). Sentence 4 says "for the whole owner" because
  the vote for a change reads all of them.
- The recovery key of an owner with one voter, two removals of one key, a removed key that belongs to a voter,
  checkpoints, and time.

### Bounds

- Three voters for most runs, four and five with one version and two rounds. Two competing changes per version.
- One owner, one ordinary record, versions 1 and 2. One change of the list, two rival ones, or two in a row.
- ABC to ABC has only round 2 under list 1. Round 1 there would only add lower votes (inferred). `fin=False` runs leave
  finished versions out, so every vote travels whole.
- With one candidate for a change its promises are left out, because every round then has the same value.
- The larger run with two rival changes, ABC to BCD or ABD, decides the list alone. ABC to BC or AB has the record with
  one round under each list. With both together the larger one was stopped after 15 minutes and is not in the registry.
  What the record adds is judged under whichever list was decided, and only one is (inferred).
- Liveness reserves the highest round for the live nodes. The check says that some continuation decides, not that every
  schedule does. The premise is a live majority of the newest list that a majority of its voters moved to, alive or
  not, and of every later list that somebody voted for.
- The removal has one key, one fork, one version, and changes of the list with one round. ABC to ACD to A has no round
  of the removal under ACD. Such a round only adds votes that bind (inferred).
- `climb` checks sentence 2 alone, with numbers to 9. No other run has the limit of one step, so they allow more.
- ABC to ABD with majorities that stay was also run with two versions, once and outside the registry. It passes, with
  15,544,465 states in 2,377 s (measured).
- `return` has one version and one round under each list. Where ABC changes twice it leaves finished versions out. A may
  be away at any time, because every interleaving is searched. In the live run over ABC to BCD to ABC the second change
  has only the reserved round. With one round more it was stopped after about 50 minutes without a failure, which is not
  a pass. That larger run is the one that showed fault 22 before the correction.
- `level.py` leaves the rounds out, and takes a raise that one voter signed as bound. It has at most three versions of
  the levels and one change of the list.
- `restore` has three voters, one version, one backup and one restore. It has rounds 1 and 2 under list 1 and one change
  of the list, which is the return, or two changes with no round of the record under list 1. The case of two voters has
  one change, AB to BC. A restore of a voter that signed receipts, and two restored voters, were not run.
- In `removal.py` only a node that is not on a list passes over it, but in the runs with a receipt signer every node
  may, as in rounds.py. A held removal is a state of those runs and of the two runs named for it.
- "The change is held before the move" lets each node hold one finished form at a time. Several at once was stopped
  after about 25 minutes and is not a pass. A second form only adds ways to move (inferred). The run ABC to BCD for the
  held removal has no round of the removal under list 2. With one it was stopped at 3.5 GB, no failure, not a pass.
- In a safe run a node that is on no later list does not move, because it signs nothing afterwards. In a live run it
  moves, and that is how fault 22 was found.
