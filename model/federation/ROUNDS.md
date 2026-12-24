# Strict commit by numbered rounds, with changes of the node list

This file states one protocol for strict records and the model runs that back it. The checker is
[rounds.py](rounds.py). Run it with `python3 model/federation/rounds.py [-v] [--filter=TEXT] [group ...]`.

The protocol is single-value Paxos for each version of each record, with the node list changed by a decision of the
old list that carries the old voters' state. That is the known answer to majority agreement with changing membership
(inferred from the published designs, not from a run). It was adapted to signed votes, one line of versions per
record, one node list per owner, no fixed leader, and voters that may be away for days.

## The protocol

1. A vote is a voter's signature over the text `myko/vote/2`, the owner, the record (root, type, subject), the
   record version, the list version, the round, and the hash of the proposed change.
2. A round is a number and its proposer's node id, ordered by number and then id, so two proposers never share a
   round, and a proposer puts one value per version in its round.
3. Before it answers anything, a voter writes to disk, for each record, the highest round it has promised and its
   latest vote, where latest means the highest version, then list version, then round.
4. A promise is a voter's signed answer to a proposer, which says that it will sign nothing for that record in a
   lower round and shows its latest vote.
5. Any voter of the current list may propose. It promises its own round first, then needs promises from a majority
   of the list, and it must propose the value of the highest-round vote those promises show at the version being
   decided, or its own value when they show none.
6. The proposal is the proposer's own vote together with those promises, and a voter signs it only after it has
   checked the value against them, only in a round at or above its own promise, and never at a version below its
   latest vote.
7. A version is decided when a majority of the voters of one list have signed the same version, list version, round
   and hash. The finished record carries exactly those votes, so a node that holds that list checks it alone, and it
   refuses any mix of rounds, lists or hashes, any signer that is not a voter, and anything short of a majority.
8. A promise covers the record and not one version, so a proposer whose round decided a version proposes the next
   one in the same round without asking again.
9. A proposer proposes at a version only when it holds the finished record below it, or has been shown a vote at
   that version, which proves that the version below was decided.
10. The node list is a strict record whose version is the list version. A change is a decision of its next version
    by the voters of the current list under these same rules, so two rival changes are two values for one version
    and at most one is decided.
11. A proposed change carries acceptances signed by a majority of the new list's voters, and each old voter's vote
    for it carries that voter's latest vote on every other record of the owner.
12. A vote for a change is also a promise on every record to sign nothing more under the old list, and any voter
    finishes a change that is not yet decided by proposing it again in a higher round.
13. A node acts under a list only when it holds the finished change that made it. Before it promises or votes under
    the new list it takes, for each record, the highest carried vote in that finished change as its own latest
    vote, unless its own is higher.
14. Rounds under a newer list are above all rounds under an older one. So a version half decided under the old list
    is finished under the new list with the carried value, and a version that no carried vote names is free.
15. With one voter, its own promise and vote are the majority, so a decision costs one signature and no message.

Sentence 6 has two parts that a build may take separately. "The proposal is the proposer's own vote" costs nothing.
"Together with those promises" makes the proposal larger and makes each voter repeat the proposer's choice. What
each part buys is in [Property 4](#property-4-one-dishonest-voter-of-three).

Recovery is outside these sentences and was not modeled. A change signed by a recovery key replaces voters that are
gone, so it cannot carry their votes. A version those voters finished, and that no new voter holds, can then be
decided again with another value (inferred). The roadmap already holds entries that relied on a voided change for
the owner. The same treatment fits an older finished record that turns up after a recovery (inferred, not decided
here).

## What a normal decision costs

A round trip is one message to the voters and their answers. Signatures are the fewest that decide. More voters may
answer.

| voters | first decision by a proposer on a record | next versions by the same proposer | votes in the finished record |
| --- | --- | --- | --- |
| 1 | no round trip, 1 signature | no round trip, 1 signature | 1 |
| 3 | 2 round trips, 2 promises and 2 votes | 1 round trip, 2 votes | 2 |
| 5 | 2 round trips, 3 promises and 3 votes | 1 round trip, 3 votes | 3 |

The proposer's own promise and vote are counted. The second column follows from sentence 8. A proposer that finds a
higher promise in the way starts again with two round trips.

## Changes to the signed format

Compared with `libs/myko/entry/src/strict.rs` on the federation branch at f4c20e35 (read from code).

| item today | change |
| --- | --- |
| `Ballot` signs `myko/vote/1`, owner, root, type, subject, record version, list version, change hash | Add `round` (a number and the proposer's node id) after the list version. The text becomes `myko/vote/2` |
| `Vote` is a voter and a signature | None |
| `Decision` carries record version, list version, votes | Add `round`. `verify_majority` rebuilds the ballot with it, so a vote from another round fails as a bad signature |
| `Cast` is type, subject, record version, change hash | Add list version and `round`. A voter carries one cast per record, its latest vote, where today it carries every vote it cast under the old list. A vote it took over at an earlier change counts as its latest |
| `Outgoing` is an old voter's signature over `myko/list-change/old/1`, owner, from, list hash, voter, casts | It becomes that voter's vote on the list record. Add `round` to the signed bytes |
| `ListProposal::incoming` signs `myko/list-change/new/1` over owner, from, list hash and every old signer's casts | The new voters sign an acceptance over owner, from and list hash only, before the old voters vote. It no longer covers the old signers' casts |
| `ListChange` carries proposal, outgoing, incoming | Add `round`. All outgoing votes must be in that one round |
| nothing | New `Promise`: text `myko/promise/1`, owner, record, list version, round, the voter's latest vote (record version, list version, round, change hash) or none, voter, signature. It travels in proposals and is in no entry |
| nothing | New state on disk per record: the promised round and the latest vote |

## Earlier rules

| rule | verdict |
| --- | --- |
| 1. A claim and the acceptance of its result are one strict record | Stands. Not touched and not rerun here |
| 2. A change of the list carries each old signer's votes | Changes. It carries the latest vote per record with its round, and votes taken over at an earlier change count. Carrying only a voter's own votes splits across two changes (`carry-own-only`). Carrying only votes whose version the voter does not hold finished splits (`carry-open-only`) |
| 3. A voter that signed a change signs nothing more under the older list | Stands, as a promise (sentence 12). `no-freeze` splits |
| 4. A forked entry stands only with receipts from a majority of voters | Stands. Not touched and not rerun here |
| New-voter rule: sign only the one possible value, wait while two are possible | Goes. A new voter takes the highest carried vote and never waits (sentence 13) |
| One value per version under one list | Goes. A voter signs one value per round, and may sign again in a higher round |
| Round 1 is free for every voter (`rounds` in check.py) | Goes. With one voter of three down it is stuck in 2 steps (measured, below) |
| Both majorities sign a change | Stands, reordered. The new list's majority signs an acceptance first. The old list's majority then decides. Property 1 does not need the acceptances (inferred: the model has no acceptance step) |
| Two signatures at one version prove a fault | Changes. Two signatures in one round of one version prove it. Signing again in a higher round is normal |

RESULTS
