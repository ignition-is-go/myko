# Strict commit by numbered rounds, with changes of the node list

This file states one protocol for strict records and the model runs that back it. The checkers are
[rounds.py](rounds.py) and [removal.py](removal.py). Run both with
`python3 model/federation/rounds.py [-v] [--filter=TEXT] [group ...]`.

The core is single-value Paxos for each version of each record, with the node list changed by a decision of the old
list that carries the old voters' state (a known design, not a result of these runs). It was adapted to signed votes,
one line of versions per record, one node list per owner, no fixed leader, and voters that may be away for days.

## The protocol

1. A vote is a voter's signature over the text `myko/vote/2`, the owner, the record (root, type, subject), the
   record version, the list version, the round, and the hash of the proposed change.
2. A round is a number and its proposer's node id, ordered by number and then id, so two proposers never share a
   round, and a proposer signs one change per version in its round.
3. Before it answers, a voter writes to disk, for each record, the highest round it has promised and its latest vote,
   together with the whole change that vote names and the finished record of the version below it.
4. A promise is a voter's signed answer that it will sign nothing for that record in a lower round, and it shows the
   voter's newest finished record and its latest vote with everything kept beside it, because a hash alone cannot be
   proposed again.
5. Any voter of the current list may propose once a majority of that list, itself included, has promised its round,
   and it must propose the change of the highest vote shown (by version, then list version, then round), or a change
   of its own at the next version when no vote is shown above the newest finished version.
6. The proposal is the proposer's own vote with the change, the finished record below it and the promises, and a voter
   signs it when the promises bear out sentence 5, the round is not below its own promise, the version is not below
   its latest vote or already finished, and the change is valid judged only by itself and the finished version below,
   never by something that one voter knows and another may not.
7. A version is decided when a majority of one list's voters signed the same version, list version, round and hash,
   and the finished record carries exactly those votes, so a node that holds that list checks it alone.
8. A promise covers the record and not one version, so after a decision the same proposer proposes the next version in
   the same round without asking again.
9. The node list is itself a strict record whose version is the list version, so its change is decided by the current
   list's voters under these same rules, at most one of two rival changes is decided, and a proposed change also
   carries acceptances signed by a majority of the new list's voters.
10. A vote for a change of the list carries the voter's latest vote on every other strict record of the owner and the
    last receipt it signed for each chain, and from then on that voter signs nothing under the old list except higher
    rounds of the change of the list.
11. A node acts under a new list only when it holds the finished change that made it, and for every record the highest
    vote carried in that change then replaces its own latest vote, even when none is carried, while the carried
    receipts bind it like its own.
12. With one voter, its own promise and vote are the majority, so a decision costs one signature and no message.
13. The removal of a key is a strict record with one version, decided by these rounds, whose change names the new key
    and the last accepted entry of each branch, called the cut, and those entries travel with the change.
14. A promise for a removal also shows the voter's receipts for that key, from that promise or a vote, own or taken
    over, the voter signs no more receipts for that key, and a proposer free to choose takes a cut that covers every
    receipt shown.
15. Where a promise for a removal shows a receipt signed under the current list, votes shown from older lists do not
    count.

What follows from them:

- **Half decided records at a change.** A version that may have been decided under the old list is named by a carried
  vote, because the two majorities share a voter. The new list finishes it with the same change. A version that no
  carried vote names was not decided and is free.
- **Two rival changes.** They are two values for one version of the list. A voter that signed the losing one signs
  the winning one in a higher round.
- **Two changes in a row.** A vote taken over at the first change is the voter's latest vote, so the second change
  carries it on.
- **Competing proposers.** They can keep raising the round and delay each other without end. The runs show that a
  decision stays possible, not that every schedule reaches one. A proposer that is refused waits a random time.
- **A record finished in two rounds.** Both finished records name the same change, and either one serves.
- **A claim and a result for one job.** The next claim and the acceptance of a result are two values for the same next
  version of one record, so at most one is decided. The extra promise "no later generation after a result" is then not
  needed (inferred, not run).

## Removals

**A removal is decided by the same rounds, with sentences 13 to 15 added.** Two rival cuts are two values of one
version, so no two majority signed removals can contradict each other. Sentence 2 serves a removal unchanged. It
supplies the one proposer per round that [FINDINGS.md](../FINDINGS.md) section 6 assumes. That section reached
sentences 13 and 14 on its own, with one list. This model adds the change of the list.

**A removal half decided when the list changes** goes on like any record. If a cut may have been decided, a carried
vote names it, and the new voters finish that cut. If not, they are free. What is special is the receipts. The new
voters are bound by the carried ones, so no other branch gains a majority. Two new voters may hold the change with
different signers, one with a vote for the removal and one without. The one without may go on signing receipts. Its
receipt under the new list proves that no cut was decided before, because a decided cut is named in every finished
change. So the old votes no longer count (sentence 15). Without that sentence a cut from the old list drops an entry
that a majority of the new list receipted (`old-vote-over-receipt`, MAJORITY-LOST).

A voter must not refuse a cut because of its own receipts. A receipts a2, and B signs a cut at e1 in round 1. If C is lost, every later round must
propose e1, and A refuses it for good (`refuse-at-vote`, STUCK in 3 steps). So the receipts are shown in the promise,
before a cut is chosen, and no voter refuses a cut for its own receipts afterward.

Sentence 14 costs something. A proposed removal stops receipts for that key for good at the voters that promised, so
a removal once proposed should be finished. Sentence 10 costs something too. A voter that signed a change of the list signs no receipts until
it holds the finished change. Receipts of a signer that does not vote go on.

A majority of receipts means a majority of the voters of one list version. Receipts under two list versions are not
added together.

## Recovery

Recovery is outside the sentences and was not modeled. A change signed by a recovery key replaces voters that are
gone, so it cannot carry their votes. A version those voters finished, and that no new voter holds, can then be decided
again with another change (inferred). The change should carry the latest votes of every old voter that can still be
reached, each signed as in sentence 10 (inferred). What was decided and never seen again is a loss that no rule can
prevent. The roadmap already holds entries that relied on a voided change for the owner. The same treatment fits an
older finished record that turns up after a recovery (inferred, not decided here).

## What a normal decision costs

A round trip is one message to the voters and their answers. The counts are the fewest that decide. The proposer's
own promise is counted, because the proposal carries it. The finished record then goes out with ordinary replication.

| voters | first decision by a proposer on a record | next versions by the same proposer | votes in the finished record |
| --- | --- | --- | --- |
| 1 | no round trip, 1 signature | no round trip, 1 signature | 1 |
| 3 | 2 round trips, 4 signatures (2 promises, 2 votes) | 1 round trip, 2 signatures | 2 |
| 5 | 2 round trips, 6 signatures (3 promises, 3 votes) | 1 round trip, 3 signatures | 3 |

A change of the list adds one round trip and a majority of the new list's signatures, for the acceptances. Its size
grows with the owner's strict records, because each old signer carries one latest vote for every record that has one.
Leaving out the finished ones splits (`carry-open-only`).

## Changes to the signed format

Compared with `libs/myko/entry/src/strict.rs` on the federation branch at f4c20e35 (read from code).

| item today | change |
| --- | --- |
| `Ballot` signs `myko/vote/1`, owner, root, type, subject, record version, list version, change hash | Add `round` (a number and the proposer's node id) after the list version. The text becomes `myko/vote/2` |
| `Vote` is a voter and a signature | None |
| `Decision` carries record version, list version, votes | Add `round`. `verify_majority` rebuilds the ballot with it, so a vote from another round fails as a bad signature |
| `Cast` is type, subject, record version, change hash | Add list version and `round`. A voter carries one cast per record, its latest vote, where today it carries every vote it cast under the old list. A vote it took over at an earlier change counts as its latest. The whole change and the finished record below travel beside each cast, unsigned, and are checked against the hash and the votes |
| `Outgoing` is an old voter's signature over `myko/list-change/old/1`, owner, from, list hash, voter, casts | It becomes that voter's vote on the list record. Add `round` to the signed bytes, and the last receipts it signed. Receipts are entries in the signer's own chain, so the number and id of that chain's last receipt can stand for all of them, if the new voters must hold that chain up to there (inferred) |
| `ListProposal::incoming` signs `myko/list-change/new/1` over owner, from, list hash and every old signer's casts | The new voters sign an acceptance over owner, from and list hash only, before the old voters vote. It no longer covers the old signers' casts |
| `ListChange` carries proposal, outgoing, incoming | Add `round`. All outgoing votes must be in that one round |
| nothing | New `Promise`: text `myko/promise/1`, owner, record, list version, round, the voter's latest vote (record version, list version, round, change hash) or none, for a removal the last receipts for the key, voter, signature. It travels in the round's first proposal and is in no entry |
| nothing | New state on disk per record: the promised round, the latest vote, the whole change it names, and the finished record below it |

## Earlier rules

| rule | verdict |
| --- | --- |
| 1. A claim and the acceptance of its result are one strict record | Stands. Not touched and not rerun here |
| 2. A change of the list carries each old signer's votes | Changes. It carries the latest vote per record with its round and the voter's last receipts, and votes taken over at an earlier change count. Carrying only a voter's own votes splits across two changes (`carry-own-only`). Carrying only votes whose version the voter does not hold finished splits (`carry-open-only`) |
| 3. A voter that signed a change signs nothing more under the older list | Stands (sentence 10). `no-freeze` splits |
| 4. A forked entry stands only with receipts from a majority of voters | Stands, read as the voters of one list version. A new voter is bound by the carried receipts, or both branches end with a majority (`receipts-not-carried`, `ignore-taken-receipts`) |
| A voter refuses a cut below an entry it receipted | Goes. It gets stuck with rounds. The promise shows the receipts and the proposer covers them (sentences 13 and 14) |
| A voter signs no receipt after it signed a cut | Changes. Receipts stop earlier, at the promise, for the whole key |
| New-voter rule: sign only the one possible value, wait while two are possible | Goes. A new voter takes the highest carried vote and never waits (sentence 11) |
| One value per version under one list | Goes. A voter signs one value per round, and may sign again in a higher round |
| Round 1 is free for every voter (`rounds` in check.py) | Goes. With one voter of three down it is stuck in 2 steps in the run made before the merge, and in 3 steps in check.py now (`round1-open`) |
| Both majorities sign a change | Stands, reordered. The new list's majority signs an acceptance first. The old list's majority then decides. Property 1 does not need the acceptances (inferred: the model has no acceptance step) |
| Two signatures at one version prove a fault | Changes. Two signatures in one round of one version prove it. Signing again in a higher round is normal |

## Results

Every number in this section is measured. The groups ran one after another under a 24 GB cap. "Steps" is the length of
the shortest trace. `-v` prints the traces.

**rounds**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| 3 voters, 1 version, rounds 1-4 | 10,919 | 1 s | pass | `vote-below-promise` SPLIT 6, `round-free` SPLIT 6, `round-two-values` SPLIT 8, `forgot-vote` SPLIT 6, `forgot-promise` SPLIT 7, `mixed-rounds-decide` SPLIT 8 |
| 3 voters, 2 versions, rounds 1-3 | 1,017,048 | 78 s | pass | `vote-below-promise` SPLIT 6, `round-free` SPLIT 6, `round-two-values` SPLIT 8, `forgot-vote` SPLIT 6, `forgot-promise` SPLIT 7 |
| 4 voters, 1 version, rounds 1-3 | 2,332 | 0 s | pass | `vote-below-promise` SPLIT 8, `round-free` SPLIT 8, `round-two-values` SPLIT 10, `forgot-vote` pass, `forgot-promise` pass |
| 5 voters, 1 version, rounds 1-3 | 12,430 | 2 s | pass | `vote-below-promise` SPLIT 8, `round-free` SPLIT 8, `round-two-values` SPLIT 10, `forgot-vote` SPLIT 8, `forgot-promise` SPLIT 9 |
| 1 voter, 2 versions, rounds 1-2 | 192 | 0 s | pass | none |

**change**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| ABC to BCD, R rounds 2 and 2 | 272,751 | 18 s | pass | `no-freeze` SPLIT 11, `no-carry` SPLIT 11, `adopt-lowest` SPLIT 13, `report-own-only` SPLIT 11, `round-before-list` SPLIT 15, `act-on-minority-change` SPLIT 10 |
| ABC to BCD, finished versions tracked | 308,151 | 17 s | pass | `carry-open-only` SPLIT 12 |
| ABC to BCD, 2 versions | 922,836 | 54 s | pass | `no-freeze` SPLIT 11, `no-carry` SPLIT 11, `adopt-lowest` SPLIT 14, `carry-open-only` SPLIT 12 |
| ABC to ABCD | 28,109 | 1 s | pass | `no-carry` SPLIT 13 |
| ABCD to ABC | 43,421 | 2 s | pass | `no-carry` SPLIT 13 |
| A to ABC | 4,520 | 0 s | pass | `no-carry` SPLIT 9 |
| ABC to D | 5,421 | 0 s | pass | `no-carry` SPLIT 9 |

**rival**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| ABC to BCD or ABD, change rounds 1-2 | 347,618 | 16 s | pass | `list-round-free` LIST-SPLIT 6, `list-vote-below-promise` LIST-SPLIT 6, `list-two-values` LIST-SPLIT 8, `no-freeze` SPLIT 11, `no-carry` SPLIT 11 |
| ABC to BCD or ABD, R rounds 2 and 1 | 5,401,939 | 288 s | pass | none |

**chain**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| ABC to BCD to E | 76,485 | 4 s | pass | `carry-own-only` SPLIT 15, `no-carry` SPLIT 11, `no-freeze` SPLIT 11 |
| ABC to BCD to CDE | 681,735 | 37 s | pass | none |
| ABC to BC to BCD, one voter at a time | 15,988 | 1 s | pass | `no-carry` SPLIT 11 |

**live**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| live: 3 voters, 1 version | 22,612 | 1 s | pass | `one-vote-per-version` STUCK 2 |
| live: 3 voters, 2 versions | 50,931 | 2 s | pass | `below-not-carried` STUCK 5 |
| live: 5 voters, 1 version | 172,541 | 16 s | pass | none |
| live: AB to BC, both lists half decided | 8,853 | 0 s | pass | `hash-without-change` STUCK 6 |
| live: AB to BC, 2 versions | 22,733 | 1 s | pass | `below-not-carried` STUCK 5 |
| live: AB to BC to C, two changes | 282,831 | 12 s | pass | none |
| live: A to ABC, both lists half decided | 59,618 | 2 s | pass | none |
| live: ABC to BCD | 2,775,456 | 192 s | pass | `no-revote-list` STUCK 2, `hash-without-change` STUCK 6 |
| live: ABC to BCD, premise as first written | 2,775,456 | 215 s | STUCK 2 | none |
| live: ABC to BCD or ABD | 9,705,009 | 692 s | pass | `list-no-rounds` STUCK 1 |

**removal**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| removal: ABC, rounds 1-3 | 1,277,325 | 29 s | pass | `refuse-at-vote` STUCK 3, `receipt-after-promise` MAJORITY-LOST 5, `cut-ignores-receipts` MAJORITY-LOST 5, `round-free` SPLIT 6, `round-two-cuts` SPLIT 8 |
| removal: AB to BC, rounds 1-2 | 22,915 | 0 s | pass | `receipts-not-carried` pass, `ignore-taken-receipts` BOTH-STAND 8 |
| removal: ABC to BCD, round 1 | 2,218,353 | 64 s | pass | `receipts-not-carried` BOTH-STAND 8, `ignore-taken-receipts` BOTH-STAND 8, `receipt-after-take-over` MAJORITY-LOST 9, `old-vote-over-receipt` MAJORITY-LOST 13 |

**record**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| finished records, every signer subset | 183,126 | 0 s | pass | `mix-rounds` RECORD, `mix-hashes` RECORD, `other-list` RECORD, `count-non-voter` RECORD, `half-counts` RECORD, `no-carried` CHANGE-RECORD, `no-new-accept` CHANGE-RECORD, `old-minority` CHANGE-RECORD, `new-minority` CHANGE-RECORD, `accept-other-list` CHANGE-RECORD |

**bad**

| scenario | states | time | result | mutations, how each ends, steps |
| --- | --- | --- | --- | --- |
| C signs twice in a round, nothing else | 2,667 | 0 s | FOUND 4 | none |
| C hides or signs late, promises not signed | 552 | 0 s | NOT-FOUND 5 | none |
| C proposes against the promises, not checked | 342 | 0 s | NOT-FOUND 5 | none |
| C signs twice, late, hides; promises signed | 25,439 | 1 s | FOUND 4 | none |
| C also invents a vote; promises signed | 16,672 | 1 s | NOT-FOUND 7 | none |
| B hides votes across ABC to BCD | 14,648 | 0 s | FOUND 11 | none |
| live: C dishonest, A and B finish | 684,252 | 33 s | pass | none |

Counts: 45 of 45 rule breaks (a group and a mutation) are caught, none survives. A mutation listed as "pass" in one
scenario is caught in another one of its group.

**One scenario was not completed.** Property 2 for ABC to BCD with two versions passed 24 GB and was stopped. It is not
in the registry. AB to BC with two versions stands in for it. The cut is fair for this reason (inferred): what two
versions add is the finished record below a vote, and that is handed over per vote, whoever the voters are. What three
voters add is a change signed by a majority that leaves a voter out, and the one-version run covers that.

### Property 1. No version is decided two ways

Holds in every safety run: two versions, up to five voters, one change, two rival changes, two changes in a row, and a
removal with receipts. A vote may stay undelivered or arrive late in all of them. A voter's state in the model is what
it keeps on disk, so a restart changes nothing. Keeping less is a mutation (`forgot-vote`, `forgot-promise`).

### Property 2. What can get stuck

**Read literally, the property does not hold.** "A majority of the current list is alive" is not enough, because the
voters that decided a change may be gone before a new voter hears of it. The shortest trace has two steps. AB promise a
round of the change from ABC to BCD, and A signs the change. C is lost, and A and B are alive. A signs nothing more
under the old list. A and B can finish the change, but the new list is B, C, D and only B is alive.

It holds with this premise, checked from every state and for every set of live nodes: the live nodes hold a majority of
every list from the newest finished change one of them holds up to the newest decided one, and of any undecided list
that one of them has voted for. So the operating rule is: **do not retire an old voter until a majority of the new
list holds the finished change.** The acceptances of sentence 9 show that the new voters answered before the old ones
stop. They do not show that they still answer later. Where the premise fails for good, only a recovery key helps.

The check says that some continuation decides. It does not say that every schedule does.

### Property 3. What a finished record must carry

The `record` group tries every set of signers and every way a vote can be wrong against literal tables. A record is
refused with votes from two rounds, two hashes, or another list version, with a signer that is not a voter, and with
exactly half. A change of the list is refused without the carried votes, without a majority of either list, and with
an acceptance of another list. The group does not cover the added receipts field, which is under the same signature.

### Property 4. One dishonest voter of three

It **can** split a version. Whether that is found depends on what it did:

| what it does | split | found |
| --- | --- | --- |
| signs two changes in one round | 4 steps | Yes, by its two votes, from the two finished records alone |
| hides a vote in a promise, or signs below a promise | 5 steps | Yes, by its signed promise, which the proposal carries, and its vote. Without signed promises, no |
| hides a vote in its vote for a change of the list | 11 steps | Yes, by that vote, which is in the finished change, and its older vote |
| proposes a change of its own against the promises it was shown | Refused, because voters check the promises. Unchecked, 5 steps | Unchecked, no |
| shows a vote it invented in a round it owns, with no promises behind it | 7 steps | No |

It **cannot** decide anything alone, because every majority needs an honest voter. It cannot make an honest voter sign
two changes in one round. It cannot stop the two honest voters from deciding. A split always shows itself to a node
that holds both finished records. That node knows that some voter lied, and not always which one.

The last row stays open. To close it, every vote shown must come with the promises behind its round, and so on downward
(inferred). The protocol does not do that, because the design already says that a majority assumes honest voters. This
does weaken one sentence of the design: two signatures at one version no longer prove a fault. Two in one round do.

### Bounds

- Three voters for most runs, four and five with one version and three rounds. Two competing changes per version.
- Rounds 1 to 4 at most. More rounds repeat the same step (inferred, the usual induction over rounds).
- One owner, one ordinary record, versions 1 and 2. Records share only the list (inferred to be independent).
- One change of the list with one round, or two rival changes with two rounds, or two changes with one round each. The
  safety runs do not combine three rounds, two versions and two changes. The liveness run with rival changes has three
  rounds of the change and one round of the record.
- Liveness reserves the highest round for the live nodes. States that already used that round are not starting points.
- Acceptances, bad signatures, the size of messages, and time are not modeled.
- The removal has one key, one fork, one version. Its runs have three rounds with one list, two with AB to BC, one per
  list with ABC to BCD (safety only), and at most one change of the list, with one round.
- The property 4 runs have one version and three rounds, or one change and one round. A dishonest voter's receipts are
  not modeled.
- Not modeled: two removals of one key with different new keys, a removed key that belongs to a voter, recovery keys, checkpoints, and a claim with its result under rounds.
