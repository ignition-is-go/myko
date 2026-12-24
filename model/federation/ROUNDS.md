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
6. The proposal is the proposer's own vote with the change and the finished record below it, and a voter signs it when
   the round is not below its promise, the version is not below its latest vote, and the change is valid judged only
   by itself and the finished version below, never by something that one voter knows and another may not. (A voter
   that already holds that version finished answers with the finished record.)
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
13. The removal of a key is a strict record decided by these rounds, whose change names the last accepted entry of
    each branch, called the cut, and a promise for it also shows the voter's last receipts for that key.
14. From that promise until the list changes, and while its latest vote is for the removal, a voter signs no receipt
    for that key, and a proposer free to choose takes a cut that covers every receipt shown.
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
version, so no two majority signed removals can contradict each other.

The rule in FINDINGS.md section 6 says that a voter refuses to sign a cut below an entry it receipted. That rule and
rounds do not fit together. A receipts a2, and B signs a cut at e1 in round 1. If C is lost, every later round must
propose e1, and A refuses it for good (`refuse-at-vote`, STUCK in 3 steps). So the receipts are shown in the promise,
before a cut is chosen, and no voter refuses a cut for its own receipts afterward.

Sentence 14 costs something. A proposed removal stops receipts for that key at the voters that promised, until the
removal is decided. Sentence 10 costs something too. A voter that signed a change of the list signs no receipts until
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

A round trip is one message to the voters and their answers. The counts are the fewest that decide. A proposer's
promise to itself needs no signature. The finished record then goes out with ordinary replication.

| voters | first decision by a proposer on a record | next versions by the same proposer | votes in the finished record |
| --- | --- | --- | --- |
| 1 | no round trip, 1 signature | no round trip, 1 signature | 1 |
| 3 | 2 round trips, 3 signatures (1 promise, 2 votes) | 1 round trip, 2 signatures | 2 |
| 5 | 2 round trips, 5 signatures (2 promises, 3 votes) | 1 round trip, 3 signatures | 3 |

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
| nothing | New `Promise`: text `myko/promise/1`, owner, record, list version, round, the voter's latest vote (record version, list version, round, change hash) or none, for a removal the last receipts for the key, voter, signature. It goes to the proposer and is in no entry |
| nothing | New state on disk per record: the promised round, the latest vote, the whole change it names, and the finished record below it |

## Earlier rules

| rule | verdict |
| --- | --- |
| 1. A claim and the acceptance of its result are one strict record | Stands. Not touched and not rerun here |
| 2. A change of the list carries each old signer's votes | Changes. It carries the latest vote per record with its round and the voter's last receipts, and votes taken over at an earlier change count. Carrying only a voter's own votes splits across two changes (`carry-own-only`). Carrying only votes whose version the voter does not hold finished splits (`carry-open-only`) |
| 3. A voter that signed a change signs nothing more under the older list | Stands (sentence 10). `no-freeze` splits |
| 4. A forked entry stands only with receipts from a majority of voters | Stands, read as the voters of one list version. A new voter is bound by the carried receipts, or both branches end with a majority (`receipts-not-carried`, `ignore-taken-receipts`) |
| A voter refuses a cut below an entry it receipted | Goes. It gets stuck with rounds. The promise shows the receipts and the proposer covers them (sentences 13 and 14) |
| A voter signs no receipt after it signed a cut | Changes. Receipts stop earlier, at the promise |
| New-voter rule: sign only the one possible value, wait while two are possible | Goes. A new voter takes the highest carried vote and never waits (sentence 11) |
| One value per version under one list | Goes. A voter signs one value per round, and may sign again in a higher round |
| Round 1 is free for every voter (`rounds` in check.py) | Goes. With one voter of three down it is stuck in 2 steps (measured, below) |
| Both majorities sign a change | Stands, reordered. The new list's majority signs an acceptance first. The old list's majority then decides. Property 1 does not need the acceptances (inferred: the model has no acceptance step) |
| Two signatures at one version prove a fault | Changes. Two signatures in one round of one version prove it. Signing again in a higher round is normal |

RESULTS
