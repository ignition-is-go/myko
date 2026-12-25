# One sequence of decisions for each owner

This is an alternative to [ROUNDS.md](ROUNDS.md), written to be compared with it. There each strict record has votes of
its own. Here an owner has one sequence of decisions for all its strict records. Nothing in the product uses it. The
checker is [sequence.py](sequence.py), and [rate.py](rate.py) computes the rates.

`python3 model/federation/sequence.py [-v] [--filter=TEXT] [--jobs=N] [group ...]`

## The rules

1. **Sequence.** An owner's strict changes are one sequence of decisions with places 1, 2, 3 and so on. A decision holds
   the hash of the one below it and one or more changes, at most one for each record. The founding is place 0. A node
   keeps a finished decision only with every one below it.
2. **List.** The newest change of the node list below a place says who votes on that place. The hash of the decision
   that made the change is the name of the list.
3. **Vote.** A vote is a voter's signature over the owner, the list, the place, the round and the hash of the decision.
4. **Round.** A round belongs to one list. It is a number and the id of the one proposer that may use it, ordered by
   number and then id. Numbers start at 1 under each list, and a voter promises a number at most one above its own.
5. **Disk.** A voter keeps the finished decisions, its own round, which is the highest it promised or signed in under the
   current list, and its last vote for a place that it does not hold finished. It reads, checks and writes in one
   transaction, and sends only what is on disk.
6. **Promise.** A promise is a voter's signed answer that it will sign nothing under this list in a lower round. It
   shows the voter's newest finished decision and that vote. A vote is shown with the whole decision and all that makes
   it valid.
7. **Proposal.** A proposer first takes over every finished decision that it was shown. With promises for its round from
   a majority of the current voters, itself included, it proposes the next place. The decision is the one of the highest
   vote shown for that place, and is free only when none is shown. The promises serve for later places until the list
   changes. A sole voter is no exception.
8. **Signing.** A proposal travels with its promises and the finished decisions that the voter lacks. A voter signs it
   when the promises bear out 7, it holds everything below and not that place, the round is not below its own, it signed
   no other decision for that place in that round, and each change is valid judged only by the proposal and the
   decisions below. The proposer is bound by this and signs first.
9. **Finished.** A decision is finished when a majority of the voters of its list signed it for that place in one round.
10. **Change of the list.** It is valid only with an acceptance from every added voter and from a majority of the new
    voters, each naming the old and the new list, and with statements of receipts (11) from a majority of the current
    voters. It names the receipts that these statements show.
11. **Statement of receipts.** It names one place, and the last entry that the voter receipted on each branch, of one
    key for a removal and of every key for a change of the list. From then on the voter signs no receipts for those
    keys until it holds that place finished.
12. **Receipts.** A receipt names the current list and counts only when its signer votes on that list. A branch of a
    fork stands when a majority of one list's voters signed receipts for it. A voter signs for one branch only, and is
    bound by the receipts that changes of the list name as by its own.
13. **Removal of a key.** It names the last accepted entry of each branch, the cut. It is valid only with statements of
    receipts from a majority of the current voters, and when the cut covers every receipt that they show or that a
    change of the list below names. No receipts for the key follow it.
14. **Level.** A raise of a package's level is valid only with statements from a majority of the current voters that
    their builds read the major. A statement names the decision that set the level before and counts for the next change
    of that level only.
15. **Recovery.** When a majority is lost, a listed recovery key signs one decision without votes. Each old voter in
    reach first promises to sign nothing more under the old list. The decision follows the newest finished one that
    they hold, keeps the changes of the highest vote that they show for its place, and names new voters. At the first
    place where two lines differ, a recovery stands over votes and a higher key over a lower one. What a node held on
    the other line is void and shown to the owner.
16. **Restored voter.** Each signature of a voter names a start id and a count, and a tool that restores a backup marks
    the journal. A voter with a marked journal, or one that is shown a signature of its own that its journal lacks,
    signs nothing but an acceptance under its new start id. It returns as an added voter by a decision made without it.

### What it means in each case

| case | what happens |
| --- | --- |
| One voter to two, to three and back | Each is one decision of the list before it. The next place belongs to the new list |
| A lost voter | The others are a majority and go on. They remove it by a decision |
| A removed voter returns after a year | Its promises and votes name an old list and count for nothing. It takes the decisions that it lacks. To vote it must be added |
| Two changes at once | One wins the place. The other is proposed again for the next place, to the new voters, and judged again |
| A removed node's entries | The change of the list and the removal with its cut may be one decision |
| An older backup | Rule 16. A list of one or two voters needs a recovery key, as today |
| The majority is lost | Rule 15 |

### Against ROUNDS.md

| sentence there | here |
| --- | --- |
| 1 to 8 | Stay in substance, for one line and not for each record. The list in force follows from the place |
| 9 acceptance | Stays (10) |
| 10 what a list vote carries, tables, the freeze | Goes. What is left is the statement of receipts (11) |
| 11 the move, and the order of votes over lists | Goes. A node acts under a new list when it holds the decision |
| 12 receipts | Stays, without the receipts that a voter took over (12) |
| 13, 14 removal | One rule (13). A voter pauses its receipts for one place, not for good |
| 15 old votes and newer receipts | Goes. No vote outlives its list |
| 16 readiness | Stays (14), without the case of a raise carried to a new list |
| Recovery, restored voter (outside the sentences) | 15 and 16 |

## Why it holds

**One decision for a place.** Take the first place n with two finished decisions. Everything below is one line, so by 2
one list decides n, and by 9 only its voters count. Let v be finished in round r by a majority M. Take the lowest later
round r' in which something else is proposed for n. Its promises come from a majority, so one promiser q is in M. After
its promise for r' voter q signs nothing in round r (6, 8), so it signed v before. By 8 it held place n - 1 then. So it
shows n finished, and then nobody proposes n on these promises (7), or it shows a vote for n in round r or later. The
highest vote shown is then from a round between r and r', which is v because r' is the lowest exception, or because a
round has one proposer that signs once (4, 8). So the proposal is v.

**A change of the list carries no votes.** A vote for place n + 1 holds the hash of decision n. Nobody signs it before n
is finished (8). So when the list changes at n there are no votes above n, and the votes for n are settled. Whoever
votes above n holds n and knows the new list. A list is named by a decision and not by a number, so a list with the same
voters again is another list, and old promises do not count for it.

**Receipts.** Let a majority of list L have signed receipts for an entry e. A decision under L with statements of a
majority shares a voter with them. That voter signed for e before its statement, and shows it, or it signs again only
when it holds the decision (11). Then the key is removed or the list is another one, and it signs nothing more for e
under L. So the cut covers e (13), or the change of the list names e, and every later voter and every later cut is bound
by that (12, 13).

**It never sticks.** Suppose a majority of the voters after the newest decision that a node in reach holds is in reach
too. If somebody signed a change of the list for the next place, suppose the same of that list. The holder hands on its
decisions (1). A proposer in reach climbs to a round above all of theirs. No voter refuses a higher round. The vote that
binds the proposer comes with all that makes it valid, and each voter judges that alike (6, 8). They sign, the place is
finished, and the same holds for the next one. Rivals can delay each other, so a refused proposer waits a random time.

**Recovery.** The order in 15 compares two lines at one place, so all nodes with the same decisions choose the same line
(argued). It cannot save what only lost voters knew.

## The price

Computed from measured parts, for one-way delays. A commit takes 0.7 ms, a signature 0.03 ms and a check 0.06 ms. One
voter holds the round and proposes all that waits.

| voters | one way | decisions a second | changes a second at 10 in each, at 100 | median, 95 % to finish at 100 changes a second |
| --- | --- | --- | --- | --- |
| 1 | none | 1,370 | 13,700, 137,000 | 1 ms, 1 ms |
| 3 | 1 ms | 262 | 2,600, 26,000 | 6 ms, 9 ms |
| 5 | 1 ms | 250 | 2,500, 25,000 | 6 ms, 9 ms |
| 3 or 5 | 50 ms | 9.8 | 98, 980 | 0.25 s, 0.30 s |

The large numbers leave out the size of the changes and the checks of what they carry, so they are upper bounds.

- **The delay to the nearest majority sets the rate**, and changes in one decision make up for it. Two trips more are
  needed when another voter takes the round. If each voter proposed its own changes they would take the round from each
  other all the time (inferred). So a voter hands its changes to the one that holds the round.
- **The code that landed is not faster.** A node does one commit at a time for all records (read), so records decided
  side by side share the same disk. It can have several records on the way at once, which this cannot.
- **What belongs in it:** the list, roles, grants, removals, levels, unique names, the start of a lease, a claim with its
  generation, the accepted result.
- **What does not:** renewals, heartbeats, progress, offers. 500 leases renewed every 5 seconds are 100 changes a
  second. That fits, but each is kept for good, about 4 GB a day at 500 bytes (inferred). A renewal is a message to the
  voters, kept in memory. A takeover is a decision, valid with statements from a majority that they heard no renewal for
  the agreed time. That is the pattern of 11 and 14. It was not modeled.

### A node that may read one root

The hash of a decision is over a tree with one leaf for each change. A leaf is the hash of a random number, the root, the
record, the place of the record's version below, and the change.

- **What it needs:** the changes of its root, each with its path in the tree, the votes and the hash below, and every
  change of the list from the founding with the same proof. The place of the version below shows a gap in a record.
- **What it learns of other roots:** how many decisions there were, about how many changes one has, and when. Not which
  root, record or change, because of the random number.
- **Size** (computed from the byte form in the code): 826 bytes for three voters and one change, 1,050 with 100 changes
  in the decision. A proof is 636 bytes today. With five voters each is 260 more.

### A decision that nobody finishes

It blocks every strict change of that owner, and nothing else. Any voter with a majority in reach finishes it in two
round trips, by taking the next round and proposing what it is shown. Only a lost majority blocks for long, and that
blocks each record under the present rules too, because the voters are the same. What is new is that one bad decision
stops everything. If voters cannot take a decision, because of its size or a fault in a build, no other record goes on.
So a voter checks form and size before it signs, and never needs to understand the type.

## What changes in the code

Line counts are read. The shares are estimates.

| part | lines now | what happens |
| --- | --- | --- |
| `node/src/strict.rs` | 770 | Promise, check, choose and count stay. About 250 change |
| `entry/src/rounds.rs` | 738 | One memory and one round for each owner. A proposal holds a decision with several changes. About 350 change |
| `entry/src/strict.rs` | 714 | `Cast`, `Outgoing`, `Incoming` and `ListChange` go, about 280. About 100 change |
| `node/src/node/deciding.rs` | 1,102 | One attempt in place of a map. About 500 change |
| New | | Decisions by place in the journal, catching up, handing changes to the proposer, the tree. About 800 |
| Tests | about 6,300 in `proof-slice`, 1,133 of the rules | About half is rewritten |

Unit 6 under the present rules would add the tables, the carrying, the move, frozen voters and votes judged under an
older list. None of that is needed here.

| signed text | change |
| --- | --- |
| `myko/vote/3` | New version: owner, list by hash, place, round, hash of the decision |
| `myko/promise/2` | New version: owner, list, round, the newest finished place and hash, the vote |
| `myko/signed-reads/3` | New version: names the decision that set the level before |
| `myko/motion/1` | Becomes the leaf. The decision, its tree and the acceptance are new |
| `myko/list-change/old/1`, `new/1` | Go |
| Statement of receipts, recovery | New |
| Receipt | Names the list by hash and not by number |

**A sole voter**, which is every store today, still decides with one signature, one commit and no message. A strict entry
grows by about 190 bytes (computed). Several strict changes can share one commit and one signature, which they cannot today.

## Judgment

**Replace.** Each of the three failed reviews found holes where a change of the list meets the open votes or the receipts
of other records. Here that meeting does not exist for votes, and for receipts it is one signed statement. The landed
protocol for a fixed list is kept, for one line. The rate is enough when renewals stay out.

**Keep** the present rules only if strict changes of one owner must be decided side by side over long distances.

**A third way**, a sequence for the list alone, does not help. The list must then settle the open votes of all other
records when it changes, and that is sentence 10 of ROUNDS.md.

What would change this judgment:

- A need for more decisions than one line carries when changes are put together, or a wait of a quarter of a second at 50
  ms that a caller cannot bear.
- A kind of strict change that voters may be unable to take, so that it would block all others.
- A receipts table that is too large for a change of the list. It has a row for each chain that a voter receipted, as the
  present rules need it too (inferred).

## The histories that broke the other rules

| history | here |
| --- | --- |
| 92c80b90, 1 to 9: a vote that hides a later one, a change that arrives twice, two changes in a round, a proposer below its promise, torn steps, receipts taken over or added over lists, a sole voter that skips the check, a number nobody can pass | `fixed`, `change`, `removal`, `climb` |
| 88f741e8, 1: ABC to C and ABC to BCD, votes of two versions in the wrong order | Cannot be written down. A vote for the next place holds the hash of the one below. `change` |
| 88f741e8, 2: B is lost after the change is signed, A and C stick | `live`, ABC to ABD |
| 88f741e8, 3: the tables are dropped | There are no tables |
| 88f741e8, 4: a mistyped D | `added-by-majority` |
| Fault 22: only a lost voter held a version that a table names | `live`, ABC to ABD. The others sign the open place again |
| f0624f8a, 1: a receipt signer that becomes a voter voids a cut | `removal`, R signs receipts only. No receipt voids a vote |
| f0624f8a, 2: A holds the finished change and may not sign it again | `live`, ABC to ABD. A hands the decision on, and nobody has to sign again |
| f0624f8a, 3: nobody knows when a voter has moved | Nobody has to know |
| A voter returns after two changes | `return` |

## Roles and states

The text allows a node to be a voter from the start, an added voter, a voter that left and came back, a removed voter, a
receipt signer that does not vote, or a node on no list yet. A voter may have an open vote, also for a change of the
list or for its own removal, or a promise and no vote. It may be behind, know nothing of the newest list, have stated its
receipts for the open place, or hold a statement whose place went elsewhere. Each may stand before or after a recovery.
`ALLOWED` in the checker names 31 of these pairs, and the intended runs reach them all (measured).

## What was not checked

- Recovery together with receipts. A recovery cannot have statements from a majority, so two branches could each hold a
  majority of receipts across it (inferred). The undo window, and a stolen key that signs far back, are not settled.
- Receipts for the removed key over a list change of three voters, ABC to BCD and ABC to ACD to A. Both were stopped at
  40,000,000 states without a failure, which is not a pass. AB to ABC, ABC to BC and AB to AC to A stand for them, and
  they passed. The four rule breaks of ABC to BCD are caught.
- Two scenarios cannot show that promises end with their list. It is caught in AB to B to AB only. A restored
  voter was run with two rounds in one place and with one round in two, not with both.
- Leases, time, the tree, and more than one key or package.
- Two changes in one decision only for a list with an ordinary change, and for a list with a removal.
- That voters judge every kind of change alike. The proof needs it, and the code has to give it.
- That a voter signs receipts again when the place went to another decision (11). Without it nothing splits, and a
  fork may wait for its removal (argued).
- Who holds the round, and what happens when that voter is slow.
- One dishonest voter of three can split a place, as under the present rules. A vote that it invented is not proved.

## Results

Every number is measured, on a busy machine and with several runs at a time. "Steps" is the length of the shortest
trace. A run that is meant to fail says so in the text of ROUNDS.md: three `live` runs end in STUCK, and the `bad` runs
end in a split.

| group | scenario | states | time | result | one rule dropped: how it ends, steps |
| --- | --- | --- | --- | --- | --- |
| fixed | 3 voters, 1 place, rounds 1-3 | 181,148 | 38 s | pass | `promise-in-memory` SPLIT 9, `vote-in-memory` SPLIT 9, `torn-promise` SPLIT 9, `torn-vote` SPLIT 9, `sign-below-promise` SPLIT 8, `minority-promises` SPLIT 6, `free-choice` SPLIT 8, `take-lowest` SPLIT 11, `proposer-exempt` SPLIT 8, `two-in-a-round` SPLIT 6, `vote-no-promise` SPLIT 11, `minority-decides` SPLIT 6 |
| fixed | 3 voters, 1 place, rounds 1-4 | 778,984 | 87 s | pass | `mixed-rounds` SPLIT 12 |
| fixed | 3 voters, 2 places, rounds 1-2 | 92,863 | 17 s | pass | `above-unfinished` SPLIT 11, `hides-finished` SPLIT 9, `free-choice` SPLIT 8 |
| fixed | 4 voters, 1 place, rounds 1-2 | 14,137 | 4 s | pass | none |
| fixed | 5 voters, 1 place, rounds 1-2 | 368,733 | 80 s | pass | none |
| fixed | 1 voter, 3 places, rounds 1-2 | 141 | 0 s | pass | none |
| change | ABC to BCD, 2 places, rounds 1-2, then 1 | 3,674,284 | 538 s | pass | none |
| change | ABC to BCD, 2 places, round 1, then 1-2 | 3,117,163 | 506 s | pass | none |
| change | ABC to BCD, 3 places, round 1 | 448,162 | 58 s | pass | none |
| change | AB to BC, 3 places, rounds 1-2 | 252,176 | 23 s | pass | none |
| change | ABC to C, 3 places, round 1 | 20,559 | 1 s | pass | none |
| change | ABC to C, 2 places, rounds 1-2 | 853,467 | 83 s | pass | `old-list-goes-on` SPLIT 10 |
| change | ABC to D, 2 places, rounds 1-2 | 778,380 | 141 s | pass | none |
| change | A to ABC, 2 places, rounds 1-2 | 96,536 | 12 s | pass | `sole-voter-skips` SPLIT 2 |
| change | A to AB to ABC to AB to A, 5 places, round 1 | 236,682 | 28 s | pass | none |
| rival | ABC to BC or AB, 2 places, rounds 1-2 | 7,938,508 | 719 s | pass | none |
| rival | ABC to BCD or ABD, 1 place, rounds 1-3 | 366,848 | 40 s | pass | `free-choice` SPLIT 8, `sign-below-promise` SPLIT 8 |
| rival | ABC to BCD or ABD, then the other, 3 places | 6,387,603 | 806 s | pass | none |
| chain | A to B to C, 4 places, round 1 | 2,740 | 0 s | pass | none |
| chain | AB to B to BC, 3 places, rounds 1-2 | 342,236 | 32 s | pass | none |
| chain | AB to BC to CD, 3 places, round 1 | 6,376 | 0 s | pass | none |
| chain | ABC to BCD to D, 3 places, round 1 | 755,498 | 102 s | pass | none |
| return | A stays, ABC to ABD, rounds 1-2, then 1 | 3,674,284 | 555 s | pass | none |
| return | A leaves and returns, AB to B to AB | 132,500 | 11 s | pass | `promises-outlive-list` SPLIT 8 |
| return | A leaves and returns, ABC to BCD to ABC | 2,372,011 | 310 s | pass | none |
| return | A stays through two, ABC to ABD to ABC | 2,372,011 | 359 s | pass | none |
| return | live: AB to B to AB | 1,553 | 0 s | pass | none |
| return | live: ABC to BCD to ABC | 34,275,200 | 2353 s | pass | none |
| live | 3 voters, 1 place, 3 rounds | 134,650 | 9 s | pass | `refuse-second` STUCK 3 |
| live | 3 voters, 2 places, 2 rounds | 21,381 | 2 s | pass | none |
| live | 3 voters, 3 places, 2 rounds | 52,315 | 4 s | pass | `holds-only-the-top` STUCK 11 |
| live | 5 voters, 1 place, 2 rounds | 603,903 | 47 s | pass | none |
| live | AB to BC, 2 places, 3 rounds | 127,518 | 4 s | pass | `refuse-second` STUCK 3 |
| live | ABC to ABD, 2 places, 2 rounds | 762,430 | 31 s | pass | `hash-only` STUCK 4 |
| live | ABC to ABD, 1 place, 3 rounds | 4,761,184 | 245 s | pass | none |
| live | ABC to BCD or ABD, 2 places, 2 rounds | 1,403,211 | 73 s | pass | `refuse-second` STUCK 3 |
| live | AB to BC to C, 3 places, 2 rounds | 8,638 | 0 s | pass | none |
| live | ABC to BCD, old voters leave early | 62,216 | 6 s | STUCK 3 | none |
| live | ABC to ADE, D and E vanish | 24,794 | 2 s | STUCK 6 | none |
| live | ABC to ADE, D and E never answered | 11,557 | 1 s | pass | `no-acceptance` STUCK 4 |
| live | ABC to ABD, D never answered | 66,228 | 3 s | pass | `no-acceptance` STUCK 3, `added-by-majority` STUCK 5 |
| live | ABC to C, C never answered | 164 | 0 s | pass | `only-added-accept` STUCK 3 |
| live | ABC to ABD, D accepts and is lost, A and B stay | 178,945 | 9 s | pass | none |
| live | ABC to ABD, D accepts and is lost, A too | 33,859 | 3 s | STUCK 5 | none |
| bad | C signs or proposes twice in a round | 27,165 | 3 s | FOUND 6 | none |
| bad | C also signs late and hides | 54,955 | 5 s | FOUND 6 | none |
| bad | C hides a finished decision or a vote, 2 places | 695,424 | 53 s | FOUND 8 | none |
| bad | C shows a vote it invented | 2,303 | 0 s | NOT-FOUND 8 | none |
| bad | live: C dishonest, A and B finish | 4,178 | 0 s | pass | none |
| removal | ABC, 1 place, rounds 1-2, receipts to a3 | 488,956 | 34 s | pass | `receipts-after-statement` MAJORITY-LOST 8, `minority-states` MAJORITY-LOST 7, `cut-ignores-statements` MAJORITY-LOST 8, `two-in-a-round` SPLIT 8, `torn-statement` MAJORITY-LOST 9, `both-branches` BOTH-STAND 4 |
| removal | ABC, 2 places, round 1 | 6,333,172 | 497 s | pass | `statement-ages` MAJORITY-LOST 11 |
| removal | ABC to BCD, 2 places, round 1 | 40,000,001 | 3052 s | CAPPED | `change-without-statements` BOTH-STAND 10, `forgets-bound` BOTH-STAND 12, `cut-ignores-bound` MAJORITY-LOST 16, `receipts-add` BOTH-STAND 13 |
| removal | AB to ABC, 2 places, round 1 | 545,354 | 75 s | pass | none |
| removal | ABC to BC, 2 places, round 1 | 3,947,619 | 299 s | pass | none |
| removal | AB to B, the list and the key in one decision | 93,212 | 4 s | pass | `cut-ignores-statements` MAJORITY-LOST 8 |
| removal | ABC to BC, the list and the key in one decision | 4,157,235 | 344 s | pass | `cut-ignores-statements` MAJORITY-LOST 8 |
| removal | A to B to C, 3 places, rounds 1-2 | 278,568 | 18 s | pass | `change-without-statements` BOTH-STAND 5, `forgets-bound` BOTH-STAND 6, `cut-ignores-bound` MAJORITY-LOST 8 |
| removal | A to B to C, R signs receipts only, then votes | 9,395,498 | 741 s | pass | `count-non-voter` BOTH-STAND 2, `receipts-add` BOTH-STAND 7 |
| removal | AB to AC to A, 3 places, rounds 1-2 | 36,243,300 | 3088 s | pass | none |
| removal | live, ABC, 1 place, 3 rounds | 6,423,732 | 317 s | pass | `refuse-at-vote` STUCK 6 |
| removal | live, AB to BC, 2 places, 2 rounds | 292,740 | 23 s | pass | none |
| level | ABC to BCD, raise, lower, raise | 409,536 | 29 s | pass | `level-without-majority` UNREADABLE 6, `old-list-reads` UNREADABLE 14 |
| level | ABC, raise, lower, raise, builds put back | 95,026 | 5 s | pass | `readiness-ages` UNREADABLE 14 |
| level | live: ABC to BCD, raise | 8,433,198 | 466 s | pass | none |
| recovery | ABC, B and C lost, A in reach, D new, 2 places | 6,770,282 | 547 s | pass | `recovery-hides-vote` RECOVERY-LOST 6, `recovery-hides-finished` RECOVERY-LOST 7, `recovery-no-promise` RECOVERY-LOST 5 |
| recovery | ABC to BCD unseen, A recovers to ACD, 2 places | 1,824,493 | 131 s | pass | `no-hash-below` HOLE 13, `recovery-loses` PARTED 7 |
| recovery | ABC to BCD unseen, A recovers to ACD, 3 places | 11,855,035 | 984 s | pass | none |
| recovery | sole voter A lost, D recovers | 71,710 | 3 s | pass | none |
| recovery | two recovery keys, ranks 1 and 2 | 81,150 | 5 s | pass | none |
| restore | B restored, shown its signatures, 1 place, rounds 1-2 | 6,022,734 | 599 s | pass | `restore-unnoticed` SPLIT 10, `restore-noticed-late` SPLIT 10, `restore-own-vote` SPLIT 10 |
| restore | B restored, shown its signatures, 2 places, round 1 | 518,280 | 48 s | pass | none |
| restore | B restored, marked by the tool, 1 place, rounds 1-2 | 6,325,340 | 605 s | pass | none |
| restore | B restored, marked by the tool, 2 places, round 1 | 563,218 | 43 s | pass | none |
| climb | 3 voters, numbers to 9, 6 requests | 23 | 0 s | pass | `any-number` LOCKED 2 |
| record | finished decisions, every signer subset | 183,126 | 0 s | pass | `mix-rounds` RECORD, `mix-hashes` RECORD, `other-list` RECORD, `count-non-voter` RECORD, `half-counts` RECORD, `no-new-accept` CHANGE-RECORD, `added-missing` CHANGE-RECORD, `new-minority` CHANGE-RECORD, `accept-other-list` CHANGE-RECORD |

60 of 60 rule breaks (a group and a rule) are caught. The runs took 19,595 s together.
