# One sequence of decisions for each owner

An owner has one sequence of decisions for all its strict records. This text is what the code is written from. The
checker is [sequence.py](sequence.py), with the searches in [search.py](search.py) and the time of a claim in
[lease.py](lease.py). [rate.py](rate.py) computes the rates. An earlier design with votes for each record is in the
history of this branch, up to 4196af8f. It is not built.

`python3 model/federation/sequence.py [-v] [--filter=TEXT] [--jobs=N] [--cap=STATES] [--slow] [group ...]`

Statements are marked measured, computed, read (from code), argued (a proof by hand) or inferred.

## The rules

1. **Sequence.** An owner's strict changes are one sequence of decisions. A decision holds the hash of the one below it
   and any number of changes, also none, and at most one for each record. The founding is at the bottom. A node keeps a
   finished decision only with every one below it.
2. **List.** The newest change of the node list below a place says who votes on that place. The hash of the decision
   that made the change is the name of the list. The list names each voter with an admission, 16 random bytes that the
   voter keeps in its journal. It also names the recovery keys in order of rank, and the size limit if the owner set
   one. A voter signs only under a list that names its present admission.
3. **Vote.** A vote is a voter's signature over the owner, the list, the round and the hash of the decision. That hash
   covers the hash of the decision below, so it says the place.
4. **Round.** A round belongs to one list. It is a number and the id of the one proposer that may use it, ordered by
   number and then id. Numbers start at 1 under each list, and a voter promises a number at most one above its own.
5. **Disk.** A voter keeps the finished decisions, its own round, which is the highest it promised or signed in under the
   list in force, and its last vote for a place that it does not hold finished. It reads, checks and writes in one
   transaction, and sends only what is on disk.
6. **Promise.** A promise is a voter's signed answer that it will sign nothing under this list in a lower round. It
   shows the voter's newest finished decision and the kept vote. A vote is shown with the whole decision and all that
   makes it valid.
7. **Proposal.** A proposer first takes over every finished decision that it was shown. With promises for its round from
   a majority of the voters in force, itself included, it proposes the next place. The decision is the one of the
   highest vote shown for that place. Only when none is shown is the proposer free to choose. A proposer that is free
   and that was asked to remove a key proposes that removal, and asks for the statements that it needs, before any other
   change. A voter with an open statement (13) proposes that place itself after a wait that it chooses, with an empty
   decision if it wants nothing. The promises serve for later places until the list changes. A sole voter is no
   exception.
8. **Signing.** A proposal travels with its promises and the finished decisions that the voter lacks. A voter signs it
   when the promises bear out 7, it holds everything below and not that place, the round is not below its own, it signed
   no other decision for that place in that round, and each change is valid judged only by the proposal and the
   decisions below. Signing in a round raises the voter's own round to it. The proposer is bound by all of this and signs
   first.
9. **Finished.** A decision is finished when a majority of the voters of the list in force signed it in one round. A
   majority is more than half.
10. **Ordinary change.** It names its record, and the last change of that record by the hash of the decision that made
    it, or none. It is valid only while that is the last. The ordinary changes of one decision together are not larger
    than the limit that the list names. A voter judges nothing else. The voter that a change is handed to checks content
    and permission before it proposes, and each reader checks them again. A finished change that a reader refuses has no
    effect, and is still the last change of its record.
11. **Every other kind.** The other kinds are a change of the list, a removal of a key, a level, a takeover, a recovery
    and every kind added later. Such a change carries signed statements from a majority of the voters in force that their
    builds read its form. They are part of the statements that the kind needs anyway. With them a voter signs it also
    when its own build does not read it. A voter that holds a finished decision that it cannot read signs nothing above
    it until its build can.
12. **Change of the list.** It is valid only with an acceptance from every added voter and from a majority of the new
    voters. An acceptance names the voter's admission, the list in force and the content of the new list. An added voter
    is one whose admission the list in force does not name. The change also carries statements of receipts (13) for every
    key from a majority of the voters in force, and names the newest receipts that they show. When a node leaves that is
    no longer trusted, the same decision removes its key.
13. **Statement of receipts.** It names the newest finished decision, and the newest receipts that the voter signed, for
    one key or for all. It counts only for the place right above that decision. From then on, until it holds that place
    finished, the voter signs no receipts for those keys, and acknowledges no renewal (17) if the statement is for all.
14. **Receipts.** A receipt names the list in force and counts only when its signer votes on that list. An entry on a
    branch of a fork stands when a majority of the voters of one list signed receipts for it. Receipts under two lists
    do not add up. A voter signs receipts for one branch only, and is bound by the receipts that a change of the list or
    a recovery names as by its own.
15. **Removal of a key.** It names the cut, which is the last accepted entry of each branch, or none. It carries
    statements of receipts for that key from a majority of the voters in force. It says one of two things. "Keep what
    was finished" is valid only when the cut covers every receipt that the statements show, and every one that a change
    of the list or a recovery below names. "Cut here" may cut before them, and then lists each entry named there that it
    cuts. The entries of the cut travel with the decision. No receipts for the key follow it.
16. **Level.** A raise of a package's level carries statements from a majority of the voters in force that their builds
    read the major. A statement names the decision that set the level before, and counts for the next change of that
    level only. A level is never lowered.
17. **Claim.** A claim of a job is an ordinary change that names its holder and a time T. The holder works only while a
    majority of the voters of one list acknowledged a renewal that it sent less than T ago by its own clock. The claim
    counts as the first renewal, sent when the holder asked for it. A takeover names the claim (10) and carries
    statements of silence for it from a majority of the voters in force. A voter states silence when T and a margin for
    the clocks have passed since it last acknowledged a renewal of that claim, since it learned of the claim, and since
    it started. The statement is on disk before it is sent, and from then on the voter acknowledges no renewal of that
    claim. A holder may replace its own claim without statements. A result names the claim that it is for.
18. **Recovery.** When a majority is lost, a listed recovery key signs one decision without votes. It follows the newest
    finished decision that any node in reach holds on the line that the owner keeps. Each voter of the list in force there
    that is in reach first promises on its disk to sign nothing more under that list, and shows its kept vote. If the
    recovery then follows another decision, it asks again. The decision keeps the changes of the highest vote shown for
    its place, except a change of the list. It names the new voters, with an acceptance from each of them. It names the
    receipts of the old voters that are held in reach. Of the receipts under the lists below it, only those bind and
    count. It may add, take off or move only recovery keys that are not above its own.
19. **Which line stands.** At the first place where two lines differ, the line stands that carries the signature of the
    higher recovery key at or above that place. When these are equal, the one that was voted at that place stands, and of
    two recoveries the one with the greater hash. A change of the list that adds or takes off a recovery key also carries
    the signature of a listed recovery key that is not below it. The highest listed key may also add a higher one, and
    votes alone add the first one. What a node held on the other line is void, kept, and shown to the owner.
20. **Restored voter.** A tool that puts a disk back writes a new admission. So does a voter that is shown a signature of
    its own that its journal lacks. By 2 it then signs nothing, not even a receipt, but an acceptance under its new
    admission. It returns as an added voter by a decision made without it.

### What it means in each case

| case | what happens |
| --- | --- |
| One voter to two, to three and back | Each is one decision of the list before it. The next place belongs to the new list |
| A lost voter | The others are a majority and go on. They remove it by a decision |
| A removed voter returns after a year | Its promises and votes name an old list and count for nothing. It takes the decisions that it lacks. To vote it must be added |
| Two changes at once | One wins the place. The other is proposed again for the next place, to the new voters, and judged again. If both are for one record, the other is refused, because it does not name the last change |
| A thief wrote entries that were receipted | "Cut here" before them. The decision lists what it cuts, and the owner sees the list |
| An older backup | Rule 20. A list of one or two voters needs a recovery key |
| The majority is lost | Rule 18 |

### What stays out of the sequence

Renewals, acknowledgments, heartbeats, progress, offers, the shard claims of a swarm, and removals of statements. A
removal of a statement is final on one signature. Everything here is one sequence. There is no second one for work.

In it are the list, roles, grants, removals of keys, levels, unique names, a claim, its takeover and its result.

## How receipts, removals of statements and the sequence fit together

There are two kinds of removal and one kind of receipt.

- **A receipt** says two things (read, `myko/receipt/2`). Its heads say how far the signer holds each chain. A head ends
  before the first entry that the signer cannot judge. Its removals say which removals of statements the signer held, each
  named once. New is only that the list is named by its hash.
- **A removal of a statement** is one signed entry of its writer and is final on it. If it names a last entry, it cuts
  everything after that entry, whatever receipts say (rule M). If it names none, it leaves the work that was finished
  before, and finished means that a receipt of an owner's voter covers it whose chain had not named the removal. No vote
  is needed, because the receipts themselves say what came first.
- **A removal of a key** is a decision, because two branches of one key can each have receipts, and one signature cannot
  order them. It also names a last entry for each branch and cuts everything after it. "Cut here" is rule M for a key.
  "Keep what was finished" is the same cut, chosen so that it covers all receipts. A reader treats both alike. The word
  decides only what the voters demand, and what the owner is shown.
- **The cut of a removed key covers its receipts too**, because they are entries of its chain. So a receipt that a removed
  voter signs later finishes nothing.
- **Which receipts count** depends on the line that a node holds. The list that the receipt names must be on that line,
  its signer must vote on that list, and above a recovery the recovery must name it.
- **Where the two meet** a node applies the key's cut first and then the removals of statements to what is left. Each only
  takes away, so the order does not change the result (argued).
- **A statement of receipts is not a receipt.** It repeats which receipts there are and stops new ones for one place.

## Recovery, for the owner

The tool does each step and shows what it found.

1. **Lost majority.** Bring every node that is left in reach. More nodes save more.
2. Start the recovery. The tool stops the old voters in reach, on their disks, and shows the newest finished decision and
   an open vote if there is one.
3. Choose the new voters and sign with the lowest recovery key that you have. Keep the higher ones offline.
4. If a lost node may be in other hands, remove its key in the next decision, with "cut here" at an entry you trust.
5. When a lost node returns it takes over the new line. What it alone held is shown to you as void.
6. **Stolen lower key.** If the thief signed nothing yet, take the key off by a change of the list, with the votes and a
   higher key.
7. If the thief signed a recovery, recover with a higher key, name the line to keep, and leave the stolen key out.
8. **Stolen highest key.** Nothing in the rules stops it or undoes what it signed. Start a new owner, and keep this one to
   read.
9. **One voter put back, a majority still there.** Use the tool. The others add the voter again by one decision.
10. **So many put back that no majority is left** (two of three, one of two, a sole voter). Steps 1 to 3, with the new
    admissions in the new list.

What only lost nodes knew is gone, also when it was finished. A receipt that no node in reach holds does not count. After
step 6 a stolen lower key gains nothing. At or below that decision its lines lose to the higher signature (19), and above it
the key is not listed (18).

## What a reader of one root learns

The hash of a decision is over the hash below and a tree with one leaf for each change. A leaf is the hash of a random
number, the root, the record, the last change of the record that it names, and the change. No signed form holds the
number of a place, and no step of the proof uses one (argued).

- **It gets** the changes of its root with their paths in the tree, the hashes and votes of those decisions, and every
  change of the list from the founding with the same proof. It gets no decision between them.
- **To see a gap** each change also names the last decision that changed anything under its root. A change of the list
  and a recovery have one leaf for each root, with that decision in it. So a recovery that dropped a decision of its root
  is seen too.
- **It learns** that there were other decisions between two of its own or not, but not how many. It learns about how
  many changes a decision has, from the length of the path. It learns when a decision was made, the number of the round
  and its proposer, who votes, every change of the list with its time, and how many roots there are, within a factor of
  two.
- **The mark** of a vote holds a count of the voter's signatures today (read, `entry/src/mark.rs`), which gives the number
  of decisions away. The signed text holds the hash of the mark with a random number. Voters are sent the mark, and a
  reader of one root only its hash.
- **The version number of a record** stays in the entry. It counts changes of that record only.

The bytes were computed for the form at 4196af8f, 826 for three voters and one change. The forms below add about 100
(inferred).

## Why it holds

The numbers name the sentence that each step uses.

**Honest voters.** All of this is for voters that follow the rules. One dishonest voter of three can split a place (`bad`).

**One decision for a place.** Take the first place with two finished decisions. Everything below is one line, so one list
decides the place (2), and only its voters count (9). Let v be finished in round r by a majority M. Take the lowest later
round in which something else is proposed for the place. Its promises come from a majority (7), so one promiser q is in M.
After its promise q signs nothing in round r (5, 6, 8), so it signed v before. It held everything below then (1, 8). So it
shows the place finished, and then nobody proposes it on these promises (7), or it shows a vote for the place in round r
or later (5, 6). The highest vote shown is then from round r or from a round between, and that is v, because the round is
the lowest exception, or because a round has one proposer that signs once (4, 8). So the proposal is v (7). A restored
voter forgot its promise, but no list names its new admission before a decision made without it, and there it is an added
voter with no history (2, 12, 20).

**A change of the list carries no votes.** A vote holds the hash of the decision below (3), and nobody signs above an
unfinished place (8). So when the list changes there are no votes above, and the place itself is settled. Whoever votes
above holds the change and knows the new list (1, 2). A list is named by a decision and not by a number, so a list with
the same voters again is another list, and old promises do not count for it (4).

**One line for each record.** A line has one last change of a record. A second change for the same one names an older one
and is not valid (10). So of two claims, or of a takeover and a late result, one counts (10, 17).

**Receipts.** Let a majority of a list have signed receipts for an entry e. A decision under that list with statements of
a majority shares a voter with them. That voter signed for e before its statement and shows it, or it signs again only when
it holds the decision (13). Then the key is removed or the list is another one, and it signs nothing more for e under the
old list (14, 15). So the cut covers e or the decision lists it (15), or the change of the list names e (12), and every
later voter and every later cut is bound by that (14, 15). Two branches cannot both stand, because one voter would have
signed for both (14).

**One holder.** Let a takeover be finished with silence from a majority S of a list, and let the holder work on
acknowledgments from a majority Q of one list. If it is the same list, one voter is in both. It acknowledged before its
silence, so T and the margin passed since (17). The holder sent that renewal before it was acknowledged, so its time is
over (17). If Q is of an older list, a majority of that list stated all receipts for the change (12), and one of them is in
Q. It acknowledges nothing from then until it holds the change (13), and no acknowledgment after that names the old list.
The voters in S learned of the claim after they held the change, so they waited T from then (17). The holder's time from Q
ended before. If Q is of a newer list, its voters hold the takeover below their list, so the claim is not the last change
(1, 10) and they do not acknowledge it. A restart waits T again, and the silence is on disk (17).

**It never sticks.** Suppose a majority of the voters after the newest decision that a node in reach holds is in reach
too. If somebody signed a change of the list for the next place, suppose the same of that list. The holder hands on its
decisions (1). A proposer in reach climbs to a round above all of theirs (4). No voter refuses a higher round (8). The
vote that binds the proposer comes with all that makes it valid (6), and each voter judges that alike, also a change that
it does not find in order or does not read (10, 11). They sign, and the place is finished. A voter that stopped its
receipts proposes the place itself, so they go on (7, 13). An added voter accepted, so it is not a typing error (12).
Rivals can delay each other, so a refused proposer waits a random time.

**A removal is not delayed for long.** When a voter is asked for one, at most one place is open. It is finished without the
removal, and at the next one the proposer is free and proposes it (7). Statements for a place that went elsewhere are
asked for again (13).

**Lines.** Let h be the highest recovery key that signed a line at or above a place. For lines that all differ first at
one place, 19 compares h, then votes against recovery, then the hash, so it is a total order. Take three lines where a and
b differ first at a lower place than b and c. Then a differs from c at that lower place too. The value h of a line at the
lower place is not smaller than at the higher one. If c stands over b, its signature is at least that of b above the higher
place, so its h at the lower place is at least that of b, and c compares with a as b does or better. So there are no rings,
and nodes with the same decisions choose the same line. A stolen lower key loses to every line that a higher key signed at
or above the place (19), and it cannot take the higher key off (18, 19).

**A recovery with receipts.** Above a recovery only the receipts that it names count from below (18). They bind the new
voters and every later cut like a change of the list (14, 15). So two branches cannot both stand on one line.

**A level is read.** A majority of the list in force stated that its builds read the major, after the level before was set
(16). A lower level would hide what was written (16).

## The faults of the review, as runs

Each history is a run with one part of the text left out. `-v` prints it.

| fault | part left out | what happens | with it |
| --- | --- | --- | --- |
| 1. An older change of the list serves as the return of a restored voter | `list-names-no-admission` | NOT RUN | NOT RUN |
| 2. Two claims for one job | `stale-change` | NOT RUN | NOT RUN |
| 2, across a recovery. "Place" in the review's sentence is not enough | `names-a-number` | NOT RUN | NOT RUN |
| 3. All stated their receipts and the proposer is gone | `no-empty` | NOT RUN | NOT RUN |
| 4. A stolen lower key signs at an old place | `recovery-by-place` | NOT RUN | NOT RUN |
| 4, with the sentence of the review | `unlisting-blocks` | NOT RUN | the same |
| 5. The entries of the cut stay behind | `cut-stays-behind` | NOT RUN | NOT RUN |
| 5. A level is lowered | `level-lowered` | NOT RUN | NOT RUN |
| A voter refuses a content that another one signed | `judges-by-own` | NOT RUN | NOT RUN |
| A voter with an old build refuses a form | `only-readers-sign` | NOT RUN | NOT RUN |
| Found here. A promise for a recovery is taken for a newer list | `recovery-old-promise` | NOT RUN | NOT RUN |

The sentence of the review for fault 4 said that a recovery does not stand over a line that unlists its key or holds a
higher key's recovery. Two recoveries at one place then block each other when the lower key takes the higher one off, and
no node can choose. By hand, a stolen majority can also take the recovery key off above the recovery, and so undo it.

## The histories that broke the other rules

| history | here |
| --- | --- |
| 92c80b90, 1 to 9: a vote that hides a later one, a change that arrives twice, two changes in a round, a proposer below its promise, torn steps, receipts taken over or added over lists, a sole voter that skips the check, a number nobody can pass | `fixed`, `change`, `removal`, `climb` |
| 88f741e8, 1: ABC to C and ABC to BCD, votes of two versions in the wrong order | Cannot be written down. A vote for the next place holds the hash of the one below. `change` |
| 88f741e8, 2: B is lost after the change is signed, A and C stick | `live`, ABC to ABD |
| 88f741e8, 3: the tables are dropped | There are no tables |
| 88f741e8, 4: a mistyped D | `added-by-majority` |
| Only a lost voter held a version that a table names | `live`, ABC to ABD. The others sign the open place again |
| f0624f8a, 1: a receipt signer that becomes a voter voids a cut | `removal`, R signs receipts only. No receipt voids a vote |
| f0624f8a, 2: A holds the finished change and may not sign it again | `live`, ABC to ABD. A hands the decision on, and nobody has to sign again |
| f0624f8a, 3: nobody knows when a voter has moved | Nobody has to know |
| A voter returns after two changes | `return` |

## Roles and states

The checker crosses 8 roles with 11 states. A pair must be reached by an intended run exactly when the text allows it, and
the run fails for a pair that is missing and for one that is not allowed.

| state | the four roles that vote | restored voter | removed voter | receipt signer, node on no list yet |
| --- | --- | --- | --- | --- |
| open vote, open vote for a change of the list, for its own removal | yes | on its disk, not used | no | no |
| promised without a vote, promised a recovery | yes | on its disk, not used | no | no |
| behind, does not know the newest list, after a recovery | yes | yes | yes | yes |
| stated its receipts for the open place | yes | signed before | no | no |
| its statement of receipts is over | yes | signed before | yes | no |
| stated its silence for the claim in force | yes | signed before | yes | no |

The four roles that vote are a voter from the start, an added voter, a voter that left and came back, and a restored voter
that returned. "No" has one of two reasons. The node never voted, or it dropped its round and its vote when it took the
list without it (5). The text allows 66 of the 88 pairs, and the intended runs reach MISSING ['a list and an ordinary change in one decision', 'added voter', 'added voter, after a recovery', 'added voter, behind', 'added voter, does not know of the newest list', 'added voter, its statement of receipts is over', 'added voter, open vote', 'added voter, open vote for a change of the list', 'added voter, open vote for its own removal', 'added voter, promised a recovery', 'added voter, promised and has no open vote', 'added voter, stated its receipts for the open place', 'added voter, stated its silence', 'node on no list yet', 'node on no list yet, after a recovery', 'node on no list yet, behind', 'node on no list yet, does not know of the newest list', 'receipt signer', 'receipt signer, after a recovery', 'receipt signer, behind', 'receipt signer, does not know of the newest list', 'removed voter', 'removed voter, after a recovery', 'removed voter, behind', 'removed voter, does not know of the newest list', 'removed voter, its statement of receipts is over', 'removed voter, stated its silence', 'restored voter', 'restored voter that returned', 'restored voter that returned, after a recovery', 'restored voter that returned, behind', 'restored voter that returned, does not know of the newest list', 'restored voter that returned, its statement of receipts is over', 'restored voter that returned, open vote', 'restored voter that returned, open vote for a change of the list', 'restored voter that returned, open vote for its own removal', 'restored voter that returned, promised a recovery', 'restored voter that returned, promised and has no open vote', 'restored voter that returned, stated its receipts for the open place', 'restored voter that returned, stated its silence', 'restored voter, after a recovery', 'restored voter, behind', 'restored voter, does not know of the newest list', 'restored voter, its statement of receipts is over', 'restored voter, open vote', 'restored voter, open vote for a change of the list', 'restored voter, open vote for its own removal', 'restored voter, promised a recovery', 'restored voter, promised and has no open vote', 'restored voter, stated its receipts for the open place', 'restored voter, stated its silence', 'voter', 'voter that left and came back', 'voter that left and came back, after a recovery', 'voter that left and came back, behind', 'voter that left and came back, does not know of the newest list', 'voter that left and came back, its statement of receipts is over', 'voter that left and came back, open vote', 'voter that left and came back, open vote for a change of the list', 'voter that left and came back, open vote for its own removal', 'voter that left and came back, promised a recovery', 'voter that left and came back, promised and has no open vote', 'voter that left and came back, stated its receipts for the open place', 'voter that left and came back, stated its silence', 'voter, after a recovery', 'voter, behind', 'voter, does not know of the newest list', 'voter, its statement of receipts is over', 'voter, open vote', 'voter, open vote for a change of the list', 'voter, open vote for its own removal', 'voter, promised a recovery', 'voter, promised and has no open vote', 'voter, stated its receipts for the open place', 'voter, stated its silence'] EXTRA [] (measured).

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

- **The delay to the nearest majority sets the rate**, and changes in one decision make up for it. If each voter proposed
  its own changes they would take the round from each other all the time (inferred). So a voter hands its changes to the
  one that holds the round. Claims are put together in one decision.
- **A sole voter** decides with one signature, one commit and no message. Several strict changes share one commit.
- **A decision that nobody finishes** blocks every strict change of that owner, and nothing else. Any voter with a majority
  in reach finishes it in two round trips.

## For the engineer

Paths are under `libs/myko/`. They were read at 36ecd73a on `feat/federation`, and the receipts at 08b649bc.

### Signed forms

Every form starts with its tag, and the names of tags are proposals. `hash` is the hash of a decision. Every signature of
a voter also covers the hash of its mark.

| form | fields | signed by |
| --- | --- | --- |
| Decision `myko/decision/1` | owner, hash below, hash of the tree | nobody. Votes or a recovery key sign its hash |
| Leaf, ordinary `myko/decision-leaf/1` | random number, root, last decision that changed this root or none, record (type, subject), last change of the record as hash or none, record version, the change | |
| Leaf, change of the list | the new list, acceptances, statements of receipts, the receipts named, the signature of a recovery key when 19 asks for it. With one leaf for each root beside it: random number, root, last decision of the root | |
| Leaf, removal of a key | root, key, cut (a last entry for each branch), "keep" or "cut here", the entries that it cuts, statements of receipts | |
| Leaf, level | root, package, major, decision that set the level before, statements | |
| Leaf, takeover | as an ordinary change, with the new holder and T, and the statements of silence | |
| Leaf, recovery | the new list, acceptances, the void line as the hash of its newest known decision or none, the promises for the recovery, the receipts named. With one leaf for each root as above. The kept changes are leaves of their own | |
| Node list `myko/node-list/2` | members (node, key, roles, admission), recovery keys in order of rank, size limit in bytes or none | in a leaf, or in the founding |
| Vote `myko/vote/4` | owner, list, round (number, proposer), hash | voter |
| Recovery signature | owner, list below, hash | recovery key |
| Promise `myko/promise/3` | owner, list, round, hash of the newest finished decision, kept vote (round, hash) or none | voter |
| Promise for a recovery | owner, list, hash of the newest finished decision, kept vote or none | voter |
| Acceptance | node, key, admission, owner, list in force, hash of the new list, forms that the build reads | added or staying voter |
| Statement of receipts | owner, hash of the newest finished decision, one key or all, for each root the voter's newest receipt (for one key the heads that it receipted), forms that the build reads | voter |
| Readiness `myko/signed-reads/4` | owner, root, majors, decision that set the level before, forms that the build reads | voter |
| Silence | owner, record, hash of the claim, forms that the build reads | voter |
| Receipt `myko/receipt/3` | as `receipt/2`, with the list as hash | receipt signer |
| Renewal, acknowledgment | owner, record, hash of the claim, number of the renewal, and in the acknowledgment the list. A message, never kept in an entry | holder, voter |

The hash of the founding is the name of the first list, and stands for "the decision below" at the first place.

### What a voter stores

- Its admission. With it the start id and count of today.
- The finished decisions, each with its votes, by hash and in the order of the line that it holds. Void lines apart.
- For the list in force: its own round, or that it stopped for a recovery. The kept vote with the whole decision and what
  makes it valid. Both go when the list changes. The kept vote also goes when the place is finished.
- The open statement of receipts: the decision that it names, and the key or "all".
- For each claim in force that it stated silence for: the hash of the claim.
- In memory: for each claim, when it last acknowledged or learned of it. The moment of the start stands for all others.

### The order of a voter's checks for a proposal

1. The bytes parse, and the round's proposer signed the vote that comes with it.
2. Take over the finished decisions that came along. Each needs a majority of its list in one round, or a listed recovery
   key. If they are another line, 19 decides which one is held. If they change the list, drop round and vote.
3. The hash below is the newest finished decision that the voter holds. If the voter holds more, it answers with that.
4. The list in force names the voter with its present admission. It did not stop for a recovery. It holds no finished
   decision that it cannot read.
5. The round is not below its own round.
6. The promises are for this round and list and from a majority of its voters, the proposer included. None shows a newer
   finished decision. The highest vote shown for this place is this decision, or none is shown.
7. The voter signed no other decision for this place in this round.
8. One change for each record. Each ordinary change names the last change of its record, and of its root. The size is
   within the limit.
9. Each other kind carries its statements, from a majority of the voters in force, for this place, level or claim, and
   they say that the form is read. If the voter reads the form, it checks the rest of 12, 15, 16 or 17.
10. Write the round, the vote and the mark in one transaction with the checks. Then sign and send.

A promise uses 4 and 5, with a number at most one above its own. A statement of receipts and a receipt use 4, and exclude
each other in one transaction (13).

### What changes in the landed code

| place | what |
| --- | --- |
| `entry/src/strict.rs` | `Ballot`, `Vote`, `Decision` take the list by hash and lose record and version. `Member` gets the admission, `NodeList` the recovery keys and the limit. `ListVersion`, `Cast`, `Outgoing`, `Incoming`, `ListProposal`, `ListChange` go. `RecordVersion` stays as a field of a leaf |
| `entry/src/rounds.rs` | `Term`, `Promise`, `Proposal`, `Message`, `Memory`, `OwnRound` are for an owner and not for a record. `Motion` becomes a leaf |
| `entry/src/reads.rs` | `Following` and `SignedReads` name the decision that set the level before |
| `entry/src/mark.rs` | The signed text holds the hash of the mark |
| `entry/src/content.rs` 92, 126, 159, 174 to 201 | `ChangeNodes` goes. The founding holds the new list form. Its recovery keys move into the list |
| `entry/src/content.rs` 214 to 225, 438 to 474, 687, 739, 743, 772 | `ActsBy` and the authority of a change name a list and a decision by hash |
| `entry/src/content.rs` 806 to 856 | The receipt's list |
| `node/src/strict.rs` | `Seat`, `choose`, `Attempt`, `may_follow`, `is_borne_out` work for the next place of an owner. The checks above |
| `node/src/node/deciding.rs` 111 | One memory and one attempt for each owner in place of the maps by `RecordId` |
| `node/src/node/deciding.rs` 1009, and `forgot`, `carry` | The list comes from the line. A forgotten signature leads to a new admission. A decision is carried with all its leaves |
| `node/src/marks.rs` | The admission beside the start id |
| `node/src/standing.rs` 251, 254, 290, 311, 459, 460, 608, 882, 935 to 946, 980 | The owner's list comes from the line and not from the founding. Decisions of another list, `ChangeNodes`, receipts and designations of another list are judged now. A stale change is one that does not name the last. `covered` counts by list and line |
| `node/src/standing/engine.rs` 109, 277 to 284, 426 to 431, 545, 878, and `reference.rs` 122 to 129, 283 to 287 | Not in the review's list. They read the same versions and lists |
| `node/src/node.rs` 526, 572, 1043, 1152 | Not in the review's list. They write `ListVersion::FIRST` and draft levels by record version |
| `node/src/level.rs` 392, 471 to 473, `node/src/state.rs` 169, 352, `node/src/verdict.rs` | Not in the review's list. The latest level is that of the line. Values are ordered by the line. The verdict for a void recovery follows 19 |
| `node-store/src/levels.rs` 170 | A raise goes into the sequence with its statements |
| New | Decisions by place in the journal, catching up, handing changes to the proposer, the tree, renewals, recovery |
| Tests | `proof-slice`, `journal`, `journal-redb` and `node-store` build these forms |

`ActsBy::Grant` names the list of another principal. A node that judges it needs the changes of the list of that
principal, which it gets as a reader of one root does.

## What is not covered

- **A disk that is put back without the tool**, or a copied node with the same key. It keeps an admission that the list
  names, so it is an honest voter to all others until it is shown a signature that it lacks. It can split a place before
  that (`restore-unnoticed`). The tool must be the only way, and no rule can see it from outside.
- **An undo window.** 19 has none. A recovery by a lower key can be undone by a higher key at any time, until a key as high
  signs above it on the same line. The founding has a field `undo_window` (read), and no sentence here uses it. A window
  needs a clock that all nodes agree on. To be decided.
- **The highest recovery key** when it is lost cannot be taken off, and when it is stolen it cannot be stopped.
- **A holder over a recovery.** A holder that only lost voters acknowledge may work until its time is over, and longer
  while lost voters that are alive acknowledge it. Its result is void when it hears of the recovery.
- **Dishonest voters.** One of three can split a place. A vote that it invented is not proved. A voter that hands in a
  change with false statements is found by readers and not by voters that do not read the form.
- **By hand only:** the tree, sizes, the reader of one root, the margin of the clocks, two keys or packages at once, who
  holds the round, and how long a voter waits before it proposes an empty decision.
- **Receipts over a change of three voters** beyond the bounds of the table below. The proof above, under Receipts, stands
  for the rest, and it is argued.

## Results

Every number is measured, on a busy machine and with four runs at a time. "Steps" is the length of the shortest trace. The
runs that are meant to end in a failure are marked so. A run that stopped at the cap is not a pass.

| group | scenario | states | time | result | one part dropped: how it ends, steps |
| --- | --- | --- | --- | --- | --- |
| fixed | 3 voters, 1 place, rounds 1-3 | 181,148 | 12 s | pass | `promise-in-memory` SPLIT 9, `vote-in-memory` SPLIT 9, `torn-promise` SPLIT 9, `torn-vote` SPLIT 9, `sign-below-promise` SPLIT 8, `minority-promises` SPLIT 6, `free-choice` SPLIT 8, `take-lowest` SPLIT 11, `proposer-exempt` SPLIT 8, `two-in-a-round` SPLIT 6, `vote-no-promise` SPLIT 11, `minority-decides` SPLIT 6 |
| fixed | 3 voters, 1 place, rounds 1-4 | 778,984 | 44 s | pass | `mixed-rounds` SPLIT 12 |
| fixed | 3 voters, 2 places, rounds 1-2 | 92,863 | 5 s | pass | `above-unfinished` SPLIT 11, `hides-finished` SPLIT 9, `free-choice` SPLIT 8 |
| fixed | 4 voters, 1 place, rounds 1-2 | 14,137 | 1 s | pass | none |
| fixed | 5 voters, 1 place, rounds 1-2 | 368,733 | 46 s | pass | none |
| fixed | 1 voter, 3 places, rounds 1-2 | 141 | 0 s | pass | none |
| change | ABC to BCD, 2 places, rounds 1-2, then 1 |  |  | not run | none |
| change | ABC to BCD, 2 places, round 1, then 1-2 |  |  | not run | none |
| change | ABC to BCD, 3 places, round 1 | 448,162 | 33 s | pass | none |
| change | AB to BC, 3 places, rounds 1-2 | 252,176 | 13 s | pass | none |
| change | ABC to C, 3 places, round 1 | 20,559 | 1 s | pass | none |
| change | ABC to C, 2 places, rounds 1-2 | 853,467 | 49 s | pass | `old-list-goes-on` SPLIT 10 |
| change | ABC to D, 2 places, rounds 1-2 | 778,380 | 64 s | pass | none |
| change | A to ABC, 2 places, rounds 1-2 | 96,536 | 6 s | pass | `sole-voter-skips` SPLIT 2 |
| change | A to AB to ABC to AB to A, 5 places, round 1 | 236,682 | 16 s | pass | none |
| rival | ABC to BC or AB, 2 places, rounds 1-2 |  |  | not run | none |
| rival | ABC to BCD or ABD, 1 place, rounds 1-3 | 366,848 | 21 s | pass | `free-choice` SPLIT 8, `sign-below-promise` SPLIT 8 |
| rival | ABC to BCD or ABD, then the other, 3 places |  |  | not run | none |
| chain | A to B to C, 4 places, round 1 |  |  | not run | none |
| chain | AB to B to BC, 3 places, rounds 1-2 |  |  | not run | none |
| chain | AB to BC to CD, 3 places, round 1 |  |  | not run | none |
| chain | ABC to BCD to D, 3 places, round 1 |  |  | not run | none |
| return | A stays, ABC to ABD, rounds 1-2, then 1 |  |  | not run | none |
| return | A leaves and returns, AB to B to AB |  |  | not run | `promises-outlive-list` NOT RUN |
| return | A leaves and returns, ABC to BCD to ABC |  |  | not run | none |
| return | A stays through two, ABC to ABD to ABC |  |  | not run | none |
| return | live: AB to B to AB |  |  | not run | none |
| return | live: ABC to BCD to ABC |  |  | not run | none |
| live | 3 voters, 1 place, 3 rounds |  |  | not run | `refuse-second` NOT RUN |
| live | 3 voters, 2 places, 2 rounds |  |  | not run | none |
| live | 3 voters, 3 places, 2 rounds |  |  | not run | `holds-only-the-top` NOT RUN |
| live | 5 voters, 1 place, 2 rounds |  |  | not run | none |
| live | AB to BC, 2 places, 3 rounds |  |  | not run | `refuse-second` NOT RUN |
| live | ABC to ABD, 2 places, 2 rounds |  |  | not run | `hash-only` NOT RUN |
| live | ABC to ABD, 1 place, 3 rounds |  |  | not run | none |
| live | ABC to BCD or ABD, 2 places, 2 rounds |  |  | not run | `refuse-second` NOT RUN |
| live | AB to BC to C, 3 places, 2 rounds |  |  | not run | none |
| live | ABC to BCD, old voters leave early |  |  | not run | none |
| live | ABC to ADE, D and E vanish |  |  | not run | none |
| live | ABC to ADE, D and E never answered |  |  | not run | `no-acceptance` NOT RUN |
| live | ABC to ABD, D never answered |  |  | not run | `no-acceptance` NOT RUN, `added-by-majority` NOT RUN |
| live | ABC to C, C never answered |  |  | not run | `only-added-accept` NOT RUN |
| live | ABC to ABD, D accepts and is lost, A and B stay |  |  | not run | none |
| live | ABC to ABD, D accepts and is lost, A too |  |  | not run | none |
| bad | C signs or proposes twice in a round |  |  | not run | none |
| bad | C also signs late and hides |  |  | not run | none |
| bad | C hides a finished decision or a vote, 2 places |  |  | not run | none |
| bad | C shows a vote it invented |  |  | not run | none |
| bad | live: C dishonest, A and B finish |  |  | not run | none |
| return | ABC to ABC to ABD, a list with the same voters |  |  | not run | none |
| removal | ABC, 1 place, rounds 1-2, receipts to a3 |  |  | not run | `receipts-after-statement` NOT RUN, `minority-states` NOT RUN, `cut-ignores-statements` NOT RUN, `two-in-a-round` NOT RUN, `torn-statement` NOT RUN, `both-branches` NOT RUN |
| removal | ABC, 1 place, rounds 1-2, a cut here |  |  | not run | `cut-lists-nothing` NOT RUN, `receipts-after-statement` NOT RUN |
| removal | ABC, 2 places, round 1 |  |  | not run | `statement-ages` NOT RUN |
| removal | ABC to BCD, 2 places, round 1 |  |  | not run | `change-without-statements` NOT RUN, `forgets-bound` NOT RUN, `cut-ignores-bound` NOT RUN, `receipts-add` NOT RUN |
| removal | ABC to BCD, A proposes, then B, promised before |  |  | not run | none |
| removal | ABC to BCD, A proposes, then D, promised before |  |  | not run | none |
| removal | ABC to BCD, B proposes, then C, promised before |  |  | not run | none |
| removal | AB to ABC, 2 places, round 1 |  |  | not run | none |
| removal | ABC to BC, 2 places, round 1 |  |  | not run | none |
| removal | AB to B, the list and the key in one decision |  |  | not run | `cut-ignores-statements` NOT RUN |
| removal | ABC to BC, the list and the key in one decision |  |  | not run | `cut-ignores-statements` NOT RUN |
| removal | A to B to C, 3 places, rounds 1-2 |  |  | not run | `change-without-statements` NOT RUN, `forgets-bound` NOT RUN, `cut-ignores-bound` NOT RUN |
| removal | A to B to C, R signs receipts only, then votes |  |  | not run | `count-non-voter` NOT RUN, `receipts-add` NOT RUN |
| removal | A to B to A to B, 4 places, round 1 |  |  | not run | none |
| removal | AB to AC to A, 3 places, rounds 1-2 |  |  | not run | none |
| removal | AB to AC to A, 3 places, round 1 |  |  | not run | none |
| removal | asked for, ABC, 2 places, round 1 |  |  | not run | `removal-waits` NOT RUN |
| removal | live, ABC, 1 place, 3 rounds |  |  | not run | `refuse-at-vote` NOT RUN, `cut-stays-behind` NOT RUN |
| removal | live, AB to BC, 2 places, 2 rounds |  |  | not run | none |
| removal | live, ABC, only A wants the removal, receipts go on |  |  | not run | `no-empty` NOT RUN |
| kinds | live, ABC, B and C do not know the content |  |  | not run | `judges-by-own` NOT RUN |
| kinds | live, ABC, C has an old build |  |  | not run | `no-form-statement` NOT RUN, `only-readers-sign` NOT RUN |
| kinds | live, AB, B has an old build |  |  | not run | `no-form-statement` NOT RUN |
| level | ABC to BCD, raise twice |  |  | not run | `level-without-majority` NOT RUN, `old-list-reads` NOT RUN, `level-lowered` NOT RUN |
| level | ABC, raise twice, builds put back |  |  | not run | `readiness-ages` NOT RUN |
| level | live: ABC to BCD, raise |  |  | not run | none |
| job | ABC, claim, takeover, the first comes back |  |  | not run | `stale-change` NOT RUN, `takeover-unstated` NOT RUN |
| job | ABC, claimed once, takeover, the first comes back |  |  | not run | `stale-change` NOT RUN |
| job | ABC, two claims at once, rounds 1-2 |  |  | not run | `stale-change` NOT RUN |
| job | AB to BC, claim, takeover, result |  |  | not run | `stale-change` NOT RUN |
| job | a claim on each side of a recovery, 2 places |  |  | not run | `names-a-number` NOT RUN |
| job | live, ABC, 2 places, 2 rounds |  |  | not run | none |
| recovery | ABC, B and C lost, A in reach, D new, 2 places |  |  | not run | `recovery-hides-vote` NOT RUN, `recovery-hides-finished` NOT RUN, `recovery-no-promise` NOT RUN |
| recovery | ABC to BCD unseen, A recovers to ACD, 2 places |  |  | not run | `no-hash-below` NOT RUN, `recovery-loses` NOT RUN |
| recovery | ABC to BCD unseen, A recovers to ACD, 3 places |  |  | not run | none |
| recovery | sole voter A lost, D recovers |  |  | not run | none |
| recovery | two recovery keys, ranks 1 and 2 |  |  | not run | none |
| recovery | receipts, ABC, B and C lost, new list AD |  |  | not run | `recovery-not-bind` NOT RUN, `recovery-counts-unnamed` NOT RUN |
| recovery | receipts, AB, B lost, new list A |  |  | not run | none |
| recovery | AB to B to AB, then a recovery, 4 places |  |  | not run | none |
| recovery | a claim, A to B to A, then a recovery, 4 places |  |  | not run | `recovery-old-promise` NOT RUN |
| recovery | R signs receipts only, a recovery |  |  | not run | none |
| restore | ABC, B put back, 1 place, rounds 1-2 |  |  | not run | `restore-unnoticed` NOT RUN, `restore-own-vote` NOT RUN |
| restore | ABC, B put back, 2 places, rounds 1-2, then 1 |  |  | not run | none |
| restore | receipts, ABC, B put back, 2 places, round 1 |  |  | not run | none |
| restore | a claim, ABC, B put back, 2 places, round 1 |  |  | not run | none |
| restore | AB, B put back, a recovery leaves it out |  |  | not run | none |
| restore | B returned, then leaves or is recovered |  |  | not run | none |
| restore | ABC, an older change lists B, B put back |  |  | not run | `list-names-no-admission` NOT RUN |
| restore | ABC, an older change lists B, from the start |  |  | not run | `list-names-no-admission` NOT RUN |
| restore | AB, B put back, the key and A bring it back |  |  | not run | none |
| restore | A alone, put back, the key brings it back |  |  | not run | none |
| order | two lines, every order of keys and votes |  |  | not run | `recovery-by-place` NOT RUN, `unlisting-blocks` NOT RUN, `keys-unsigned` NOT RUN |
| climb | 3 voters, numbers to 9, 6 requests |  |  | not run | `any-number` NOT RUN |
| record | finished decisions, every signer subset |  |  | not run | `mix-rounds` NOT RUN, `mix-hashes` NOT RUN, `other-list` NOT RUN, `count-non-voter` NOT RUN, `half-counts` NOT RUN, `no-new-accept` NOT RUN, `added-missing` NOT RUN, `old-minority` NOT RUN, `new-minority` NOT RUN, `accept-other-list` NOT RUN, `accept-other-admission` NOT RUN |
| lease | ABC, one restart |  |  | not run | `silence-in-memory` NOT RUN, `acks-after-silence` NOT RUN, `silence-by-minority` NOT RUN, `acks-by-minority` NOT RUN, `restart-counts-as-silence` NOT RUN, `holder-counts-from-arrival` NOT RUN |
| lease | A to B under the holder, one restart |  |  | not run | `acks-while-list-open` NOT RUN, `learned-late` NOT RUN |
| lease | AB to BC under the holder, one restart |  |  | not run | none |
| lease | ABC to CDE under the holder |  |  | not run | `acks-while-list-open` NOT RUN, `acks-add` NOT RUN |

19 of 88 rule breaks (a group and a part) are caught. The runs took 321 s together.
