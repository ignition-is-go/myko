# One sequence of decisions for each owner

An owner has one sequence of decisions for all its strict records. This text is what the code is written from. The
checker is [sequence.py](sequence.py), with the searches in [search.py](search.py) and the time of a claim in
[lease.py](lease.py) and what a node believes that votes on nothing in [reader.py](reader.py). [rate.py](rate.py)
computes the rates. An earlier design with votes for each record is in the
history of this branch, up to 4196af8f. It is not built.

`python3 model/federation/sequence.py [-v] [--filter=TEXT] [--jobs=N] [--cap=STATES] [--slow] [group ...]`

Statements are marked measured, computed, read (from code), argued (a proof by hand) or inferred.

## The rules

1. **Sequence.** An owner's strict changes are one sequence of decisions. A decision names the list that it is made
   under. It holds the hash of the one below it and any number of changes, also none, and at most one for each record.
   For each root that it changes it names the last decision that changed that root. The founding is at the bottom. A
   voter keeps a finished decision only with every one below it. A node asks for the decisions above its own when it
   starts, and when it hears of one that it lacks. That is how a node learns that it became a voter.
2. **List.** The newest change of the node list below a place says who votes on that place. The hash of the decision
   that made the change is the name of the list. The list names each voter with an admission, the time and 16 random
   bytes that the voter keeps in its journal. It also names the recovery keys in order of rank, two by default. A voter
   signs only under a list that names its present admission.
3. **Vote.** A vote is a voter's signature over the owner, the list, the round and the hash of the decision. That hash
   covers the hash of the decision below, so it says the place. It covers the list as well. So the votes of another list
   are for another decision or for none, and they change nothing about this one.
4. **Round.** A round belongs to one list. It is a number and the id of the one proposer that may use it, ordered by
   number and then id. Numbers start at 1 under each list, and a voter promises a number at most one above its own.
5. **Disk.** A voter keeps the finished decisions, its own round, which is the highest it promised or signed in under
   the list in force, and its last vote for a place that it does not hold finished. It reads, checks and writes in one
   transaction, and sends only what is on disk.
6. **Promise.** A promise is a voter's signed answer that it will sign nothing under this list in a lower round. It
   shows the voter's newest finished decision and the kept vote. A vote is shown with the whole decision and all that
   makes it valid.
7. **Proposal.** A proposer first takes over every finished decision that it was shown. With promises for its round
   from a majority of the voters in force, itself included, it proposes the next place. The decision is the one of the
   highest vote shown for that place. Only when none is shown is the proposer free to choose. A proposer that is free
   and that was asked to remove a key proposes that removal, and asks for the statements that it needs, before any
   other change. A voter with an open statement (13) proposes that place itself after a wait that it chooses, with an
   empty decision if it wants nothing. The promises serve for later places until the list changes. A sole voter is no
   exception.
8. **Signing.** A proposal travels with its promises and the finished decisions that the voter lacks. A voter signs it
   when the promises bear out 7, it holds everything below and not that place, the round is not below its own, it
   signed no other decision for that place in that round, and each change is valid judged only by the proposal and the
   decisions below. Signing in a round raises the voter's own round to it. The proposer is bound by all of this and
   signs first.
9. **Finished.** A decision is finished when a majority of the voters of the list in force signed it in one round, or
   when a recovery key signed it (18). That list is the one that the decision names. A majority is more than half. A
   node learned of a decision when it holds it finished, and not when it saw votes for it.
10. **Ordinary change.** It names its record, and the last change of that record by the hash of the decision that made
    it, or none. It is valid only while that is the last. A voter judges nothing else. The voter that a change is
    handed to checks content and permission before it proposes, and each reader checks them again. A finished change
    that a reader refuses has no effect, and is still the last change of its record.
11. **Every other kind.** The other kinds are a change of the list, a removal of a key, a level, a takeover and every
    kind added later. The forms in this text are read by every build that votes. A form that is added later is proposed
    only when every voter in force reads it. A voter signs nothing that its build cannot read, and nothing above a
    finished decision that it cannot read, until its build can. It still holds that decision and hands it on.
12. **Change of the list.** It is valid only with an acceptance from every added voter and from a majority of the new
    voters. An acceptance names the voter's admission, the list in force and the content of the new list. An added
    voter is one whose admission the list in force does not name. A node accepts only when it holds everything below
    and its build reads all of it. An acceptance says nothing of levels. A new admission makes every acceptance void
    that its voter gave before. A free proposer counts none of a voter that told it of a newer admission. It
    proposes no list in which no majority can vote, as far as it was told. The change also carries statements of
    receipts (13) for every key from a majority of the voters in force, and names the newest receipts that they show.
    The key of a node that leaves still gives and takes rights for the owner. Whoever takes a node off the list removes
    its key too, best in the same decision.
13. **Statement of receipts.** It names the newest finished decision, and the newest receipts that the voter signed,
    for all keys. It counts only for the place right above that decision. From then on, until it holds that place
    finished, the voter signs no receipts and acknowledges no renewal (17). It also ends when the voter takes another
    line.
14. **Receipts.** A receipt names the list in force and counts only when its signer votes on that list. An entry on a
    branch of a fork stands when a majority of the voters of one list signed receipts for it. Receipts under two lists
    do not add up. A voter signs receipts for one branch only, and is bound by the receipts that a change of the list
    or a recovery names as by its own. A voter bound to receipts on two branches signs for neither.
15. **Removal of a key.** It names the cut by hash, which is the last accepted entry of each branch, or none. It
    carries statements of receipts for that key from a majority of the voters in force. It says one of two things.
    "Keep what was finished" is valid only when the cut covers every receipt that the statements show, and every one
    that a change of the list or a recovery below names. "Cut here" may cut before them, and then lists each entry
    named there that it cuts. The entries of the cut are not in the decision. A voter signs only when it holds them. One
    that lacks them asks the voters that signed. No receipts for the key follow the removal. It holds under every root
    of the owner. A founding above the cut has no effect, also when it comes later. A key may be removed again. An
    entry then stands only when every removal of its key leaves it.
16. **Level.** A raise of a package's level carries statements from a majority of the voters in force that their builds
    read the major. A statement names the decision that set the level before, and counts for the next change of that
    level only. A level is never lowered.
17. **Claim.** A claim of a job is an ordinary change that names its holder and a time T. The holder works only while a
    majority of the voters of one list acknowledged a renewal that it sent less than T ago by its own clock. The
    holder's clock counts sleep, and a voter's clock never jumps ahead. The claim counts as the first renewal, sent
    when the holder asked for it. A takeover names the claim (10) and carries statements of silence for it from a
    majority of the voters in force. A statement of silence names the claim and the list in force, and counts under
    that list only. A voter states silence when T and a margin have passed by its own clock since it last acknowledged
    a renewal of that claim, since it learned of the claim, since it held the change that made the list in force, and
    since it started. The margin is the most that a voter's clock can gain on a holder's clock in T. The statement is
    on disk before it is sent, and from then on the voter acknowledges no renewal of that claim. A holder may replace
    its own claim without statements. A result names the claim that it is for.
18. **Recovery.** When a majority is lost, a listed recovery key signs one decision without votes. It follows the
    newest finished decision that any node in reach holds on the line that the owner keeps. Each voter of the list in
    force there that is in reach first promises on its disk to sign no vote and no promise under that list any more,
    and shows its kept vote. If the recovery then follows another decision, it asks again. The decision keeps the
    changes of the highest vote shown for its place, except a change of the list. It names the new voters, with an
    acceptance from each of them. It names the receipts of the old voters that are held in reach. Of the receipts under
    the lists below it, only those bind and count. It may take off only recovery keys that are not above its own.
19. **Which line stands.** At the first place where two lines differ, the line stands that carries the signature of the
    higher recovery key at or above that place. Rank is read in the list in force at that place, and keys are added
    only below the signer's rank. When these are equal, the one that was voted at that place stands, and of two
    recoveries the one with the greater hash. A change of the list that adds or takes off a recovery key also carries
    the signature of a listed recovery key. That key is above the one that is added, or not below the one that is taken
    off. Votes alone add the first one. What a node held on the other line is void, kept, and shown to the owner.
20. **Restored voter.** A tool that puts a disk back writes a new admission. So does a voter that is shown a signature
    of its own under its present admission that its journal lacks. By 2 it then signs nothing, neither a receipt nor an
    acknowledgment, but an acceptance under its new admission. It returns as an added voter by a decision made without
    it. It tells the voters its admission whenever it asks for decisions or answers a proposer. Of two admissions of one
    node the one with the later time is the newer, in whatever order they are heard. Nothing on the disk can say that, a
    count of its starts neither, since all of it goes back with the disk. The word may come after the change was
    decided, or the disk may go back after that. If the new list then has no majority that can vote, only a recovery key
    helps (18).

21. **What a node believes.** This is for every node, whether it votes or not. A decision counts only when the list that
    it names is the one in force at its place, on the line that the node holds. When a list ended, only what lies below
    the change that ended it was decided under it. While the node cannot tell whether a place lies there, the decision
    waits, and nothing rests on it. Of two finished changes of one list a node keeps the first that it held. It keeps
    the other as proof, names both to the owner, and never changes over by itself. Only a recovery settles it. After the
    end of a list a receipt under it counts only up to what its signer stated for that change (12). A node that left the
    list keeps what it was allowed to write. It founds nothing new for the owner, and a thing of its own stands when the
    change of the list or a decision below it names the thing.

"Refuse" always means that a voter could judge a change and found it invalid. A voter that cannot read a form refuses
nothing. It waits for a newer build.

### Left out for now

- **A size limit** for the changes of one decision. Nothing bounds a decision but the transport.
- **Moving a recovery key** to another rank. A key can be added below and taken off.
- **A statement of receipts for one key.** A statement is always for all keys.
- **Signing a form that the build does not read.** With 11 nobody needs it.
- **An undo window.** 19 has none.

### What it means in each case

| case | what happens |
| --- | --- |
| One voter to two, to three and back | Each is one decision of the list before it. The next place belongs to the new list |
| A lost voter | The others are a majority and go on. They take it off the list and remove its key by one decision |
| A removed voter returns after a year | Its promises and votes name an old list and count for nothing. It takes the decisions that it lacks. To vote it must be added |
| Removed voters go on signing together | Whoever holds the change of the list refuses it (21). A node that was never told of the change believes them until it is told, and then takes it back |
| Removed voters also signed another change of their list | A node keeps the change that it held first and shows both to the owner (21) |
| Two changes at once | One wins the place. The other is proposed again for the next place, to the new voters, and judged again. If both are for one record, the other is refused, because it does not name the last change |
| A thief wrote entries that were receipted | "Cut here" before them. The decision lists what it cuts, and the owner sees the list |
| An older backup | Rule 20. A list of one or two voters needs a recovery key |
| A new voter accepted, and then its disk was put back | Its acceptance is void (12). The proposer gives the change up and says so. The owner asks again, with the new admission |
| The same, and the change was decided before the proposer heard of it | The others go on when they are a majority of the new list. If not, a recovery key (18) |
| The majority is lost | Rule 18 |

### What stays out of the sequence

Renewals, acknowledgments, heartbeats, progress, offers, the shard claims of a swarm, and removals of statements. A
removal of a statement is final on one signature. Everything here is one sequence. There is no second one for work.

In it are the list, roles, grants, removals of keys, levels, unique names, a claim, its takeover and its result.

## How receipts, removals of statements and the sequence fit together

There are two kinds of removal and one kind of receipt.

- **A receipt** says two things (read, `myko/receipt/2`). Its heads say how far the signer holds each chain. A head ends
  before the first entry that the signer cannot judge. Its removals say which removals of statements the signer held,
  each named once. New is only that the list is named by its hash.
- **A removal of a statement** is one signed entry of its writer and is final on it. If it names a last entry, it cuts
  everything after that entry, whatever receipts say (rule M). If it names none, it leaves the work that was finished
  before, and finished means that a receipt of an owner's voter covers it whose chain had not named the removal. No vote
  is needed, because the receipts themselves say what came first.
- **A removal of a key** is a decision, because two branches of one key can each have receipts, and one signature cannot
  order them. It also names a last entry for each branch and cuts everything after it. "Cut here" is rule M for a key.
  "Keep what was finished" is the same cut, chosen so that it covers all receipts. A reader treats both alike. The word
  decides only what the voters demand, and what the owner is shown.
- **A second removal of a key** only takes more away (15). It is made when more of the chain turns out to be a thief's.
- **The cut of a removed key covers its receipts too**, because they are entries of its chain. So a receipt that a
  removed voter signs later finishes nothing.
- **Which receipts count** depends on the line that a node holds. The list that the receipt names must be on that line,
  its signer must vote on that list, and above a recovery the recovery must name it.
- **Where the two meet** a node applies the key's cut first and then the removals of statements to what is left. Each
  only takes away, so the order does not change the result (argued).
- **A statement of receipts is not a receipt.** It repeats which receipts there are and stops new ones for one place.

## Recovery, for the owner

The tool does each step and shows what it found.

1. **Lost majority.** Bring every node that is left in reach. More nodes save more.
2. Start the recovery. The tool stops the old voters in reach, on their disks, and shows the newest finished decision
   and an open vote if there is one.
3. Choose the new voters and sign with the lowest recovery key that you have. Keep the higher ones offline.
4. If a lost node may be in other hands, remove its key in the next decision, with "cut here" at an entry you trust.
5. When a lost node returns it takes over the new line. What it alone held is shown to you as void.
6. **Stolen lower key.** If the thief signed nothing yet, take the key off by a change of the list, with the votes and a
   higher key.
7. If the thief signed a recovery, recover with a higher key, name the line to keep, and leave the stolen key out.
8. **Stolen highest key.** Nothing in the rules stops it or undoes what it signed. Start a new owner, and keep this one
   to read.
9. **One voter put back, a majority still there.** Use the tool. The others add the voter again by one decision.
10. **So many put back that no majority is left** (two of three, one of two, a sole voter). Steps 1 to 3, with the new
    admissions in the new list. The same when a new sole voter was put back while it was added.

What only lost nodes knew is gone, also when it was finished. A receipt that no node in reach holds does not count.
After step 6 a stolen lower key gains nothing. At or below that decision its lines lose to the higher signature (19),
and above it the key is not listed (18).
An owner starts with two recovery keys. Both are kept off the nodes, the higher one in two copies, and both are tested
at the founding. The tool tests the key before it stops a voter, because voters that stopped wait for that signature.

## What a reader of one root learns

The hash of a decision is over the list, the hash below and a tree with one leaf for each change. A leaf is the hash of
a random number, the root, the record, the last change of the record that it names, and the change. No signed form holds
the number of a place, and no step of the proof uses one (argued).

- **It gets** the changes of its root with their paths in the tree, the hashes and votes of those decisions, and every
  change of the list from the founding with the same proof. It gets no decision between them.
- **It believes** a decision when it can place it (21). The change that ended a list names the last decision of each
  root below it. So a reader of one root tells what came before the end from its own entries, and what it cannot
  place waits.
- **To see a gap** each change also names the last decision that changed anything under its root. A change of the list
  and a recovery have one leaf for each root, with that decision in it. So a recovery that dropped a decision of its
  root is seen too.
- **It learns** that there were other decisions between two of its own or not, but not how many. It learns about how
  many changes a decision has, from the length of the path. It learns when a decision was made, the number of the round
  and its proposer, who votes, every change of the list with its time, and how many roots there are, within a factor of
  two.
- **The mark** of a vote holds a count of the voter's signatures, which would give the number of decisions away. So the
  signed text holds only the hash of the mark, which also covers the 16 random bytes of the start. Voters are sent the
  mark, and a decision and an entry hold its hash alone (read, `entry/src/mark.rs`).
- **The version number of a record** stays in the entry. It counts changes of that record only.

The bytes of a proof are measured with the code, by `proof-slice/tests/sequence_cost.rs`.

## Why it holds

The numbers name the sentence that each step uses.

**Honest voters.** All of this is for voters that follow the rules. One dishonest voter of three can split a place
(`bad`).

**One decision for a place.** Take the first place with two finished decisions. Everything below is one line, so one
list decides the place (2), and only its voters count (9). Let v be finished in round r by a majority M. Take the lowest
later round in which something else is proposed for the place. Its promises come from a majority (7), so one promiser q
is in M. After its promise q signs nothing in round r (5, 6, 8), so it signed v before. It held everything below then
(1, 8). So it shows the place finished, and then nobody proposes it on these promises (7), or it shows a vote for the
place in round r or later (5, 6). The highest vote shown is then from round r or from a round between, and that is v,
because the round is the lowest exception, or because a round has one proposer that signs once (4, 8). So the proposal
is v (7). A restored voter forgot its promise, but no list names its new admission before a decision made without it,
and there it is an added voter with no history (2, 12, 20).

**A change of the list carries no votes.** A vote holds the hash of the decision below (3), and nobody signs above an
unfinished place (8). So when the list changes there are no votes above, and the place itself is settled. Whoever votes
above holds the change and knows the new list (1, 2). A list is named by a decision and not by a number, so a list with
the same voters again is another list, and old promises do not count for it (4).

**One line for each record.** A line has one last change of a record. A second change for the same one names an older
one and is not valid (10). So of two claims, or of a takeover and a late result, one counts (10, 17).

**Receipts.** Let a majority of a list have signed receipts for an entry e. A decision under that list with statements
of a majority shares a voter with them. That voter signed for e before its statement and shows it, or it signs again
only when it holds the decision (13). Then the key is removed or the list is another one, and it signs nothing more for
e under the old list (14, 15). So the cut covers e or the decision lists it (15), or the change of the list names e
(12), and every later voter and every later cut is bound by that (14, 15). Two branches cannot both stand, because one
voter would have signed for both (14). A voter that a change of the list bound to both signs for neither (14), so it is
in no majority of either branch.

**One holder.** Let a takeover be finished with silence from a majority S of a list, and let the holder work on
acknowledgments from a majority Q of one list. Time that the holder slept counts for it (17). If it is the same list,
one voter is in both. It acknowledged before its silence, so T and the margin passed since (17). The holder sent that
renewal before it was acknowledged, so its time is over (17). If Q is of an older list, a majority of that list stated
all receipts for the change (12), and one of them is in Q. It acknowledges nothing from then until it holds the change
(13), and no acknowledgment after that names the old list. The voters in S named the newer list, so they waited T from
when they held the change (17). The holder's time from Q ended before. If Q is of a newer list, its voters hold the
takeover below their list, so the claim is not the last change (1, 10) and they do not acknowledge it. A restart waits T
again, and the silence is on disk (17).

**It never sticks.** Suppose a majority of the voters after the newest decision that a node in reach holds is in reach
too. If somebody signed a change of the list for the next place, suppose the same of that list. A voter that was put
back is not in reach in this sense until a list names its new admission (20). The holder hands on its decisions (1). A
proposer in reach climbs to a round above all of theirs (4). No voter refuses a higher round (8). The vote that binds
the proposer comes with all that makes it valid (6), and each voter judges that alike, also a change that it does not
find in order (10). Each reads its form, because every voter in force did when it was proposed (11). They sign, and the
place is finished. A voter that stopped its receipts proposes the place itself, so they go on (7, 13). An added voter
accepted, so it is not a typing error (12). Rivals can delay each other, so a refused proposer waits a random time.

**A removal is not delayed for long.** When a voter is asked for one, at most one place is open. It is finished without
the removal, and at the next one the proposer is free and proposes it (7). Statements for a place that went elsewhere
are asked for again (13).

**Lines.** Take the lines that all differ first at one place. They share the list there, and rank is read in it (19).
Let h be the highest rank that signed a line at or above the place. A key that this list does not name was added above,
and the first of these was added by a listed key, which signed there and ranks above it (19). So leaving out unlisted
keys does not lower h. When the list names no key, votes decided the place, and honest voters decide one thing. 19
compares h, then votes against recovery, then the hash, so it is a total order. Take three lines where a and b differ
first at a lower place than b and c. Then a differs from c at that lower place too. No key moves to another rank, so two
keys that both lists name are in the same order in both. If c stands over b, the key that decided it is listed at the
lower place, or a listed key above it signed between the two places, which b and c share. So h of c at the lower place
is at least that of b, and c compares with a as b does or better. So there are no rings, and nodes with the same
decisions choose the same line. A stolen lower key loses to every line that a higher key signed at or above the place
(19), it cannot take the higher key off, and it cannot put a key above it (18, 19).

**A recovery with receipts.** Above a recovery only the receipts that it names count from below (18). They bind the new
voters and every later cut like a change of the list (14, 15). So two branches cannot both stand on one line.

**A reader follows the voters.** Take a node that holds the change that ended a list as the voters in force made it. A
decision of voters that were taken off is under a list that ended, and it does not lie below that change, because the
hash of the change covers everything below it (1). So the node refuses it, or it waits (21). A decision of the line that
the node waits for is placed when it holds what lies between. A node that holds only part of the line can be told
something false by voters of the newest list that it knows. It cannot know better, and takes that back when it holds the
change. Two finished changes of one list need two majorities of it, so one of its voters broke the rules or was taken
off and signed again. No node can tell which from the signatures. So it keeps what it had, and a person decides (18).

**A level is read.** A majority of the list in force stated that its builds read the major, after the level before was
set (16). A lower level would hide what was written (16).

### What a reader rests on

Three reviews each found a sequence that broke one of these. Each has a test, in `proof-slice/tests/` where no other
place is named.

1. **All that an entry shows of a decision is in its hash**, the list too. So every entry shows the same, and none that
   comes later changes it. No list follows itself either, not even by way of others. Before, the voters of a new list
   could vote for the decision that made it, and a node that took that entry went along the lists without an end until
   its memory was used up (measured). `signed_again.rs`, `an_entry_cannot_name_another_list` and
   `a_list_does_not_follow_itself`.
2. **Votes prove a decision only under the list that it names.** `signed_again.rs`,
   `voters_that_left_take_no_true_decision_away` and `voters_to_come_take_no_true_decision_away`.
3. **One line leads down from the change that ended a list**, in all and under each root. When a decision names two last
   ones for one root, the way under that root stops there for everybody. `signed_again.rs`,
   `a_decision_that_names_two_before_it_leads_everybody_the_same_way`.
4. **Under one list the way down ends at the first thing that is not a decision of that list.** That is the change that
   made the list, or the founding. The voters check that when they sign (8). An end that names anything else gives no
   place, and what it leaves open waits. `signed_again.rs`, `an_end_that_skips_the_start_of_its_list_places_nothing`.
5. **A majority of the list in force is trusted, also about the place.** What it signs counts until its list ends. Then
   what does not lie below the end is taken back. `signed_again.rs`,
   `what_voters_in_force_make_up_is_taken_back_at_the_end`.
6. **The first finished change of a list that a node holds stays.** Two nodes that hold two such changes may differ, and
   both say so. This is the one answer that rests on the order of arrival. `readers.rs`,
   `a_reader_keeps_the_list_that_it_held_first`.
7. **A key counts until it is removed**, also when its node left the list. `readers.rs`,
   `a_voter_that_left_gives_and_takes_no_rights` states what should hold and is ignored until then.
8. **The clock of a node goes on when its disk goes back.** With a clock that was set back, a proposer takes the new
   admission for the older one. Nobody signs anything wrong then, but that proposer adds the node only after it was
   started again, or after the node took one more admission with its clock past the old time. `readers.rs`,
   `a_word_from_before_the_disk_went_back_is_the_older_one`.

## The faults of the review, as runs

Each history is a run with one part of the text left out. `-v` prints it.

| fault | part left out | what happens | with it |
| --- | --- | --- | --- |
| 1. An older change of the list serves as the return of a restored voter | `list-names-no-admission` | SPLIT in 11 steps | pass, 3,013,520 states |
| 2. Two claims for one job | `stale-change` | TWO-CLAIMS in 7 steps | pass, 90,872 states |
| 2, across a recovery. "Place" in the review's sentence is not enough | `names-a-number` | STALE in 11 steps | pass, 8,272,224 states |
| 3. All stated their receipts and the proposer is gone | `no-empty` | STUCK in 1 steps | pass, 1,231,480 states |
| 4. A stolen lower key signs at an old place | `recovery-by-place` | THIEF-STANDS | pass, 208,362 states |
| 4, with the sentence of the review | `unlisting-blocks` | PARTED | the same |
| 5. The entries of the cut stay behind | `cut-stays-behind` | STUCK in 2 steps | pass, 6,423,732 states |
| Third review. Voters that left decide for a reader | `any-known-list` | FOOLED in 2 steps | pass, 1,703,936 states |
| The same. What the reader cannot place counts | `place-unknown-counts` | FOOLED in 2 steps | the same |
| Third review. A reader changes over to another list by its name | `turns-by-name` | TURNED in 2 steps | the same |
| Third review. Receipts of voters that left go on counting | `late-receipts-count` | FOOLED in 3 steps | the same |
| Third review. A node that left founds a thing | `founds-after-leaving` | FOOLED in 2 steps | the same |
| Third review. The newest of two removals of a key counts alone | `last-removal-counts` | RETURNED in 6 steps | pass, 1,476 states |
| Third review. Nobody tells a new voter, and it does not ask | `nobody-asks` | STUCK in 3 steps | pass, 127,518 states |
| Fourth review. A voter accepted, and then its disk was put back | `old-acceptance-counts` | STUCK in 2 steps | pass, 262 states |
| Fifth review. Voters of another list sign a true decision again | `list-outside-the-hash` | LOST in 6 steps | pass, 1,703,936 states |
| Fifth review. A word of an admission comes late | `last-word-counts` | TAKEN-BACK in 6 steps | pass, 1,850 states |
| The same. The owner knows a newer admission than the proposer | `word-beats-list` | GIVEN-UP in 5 steps | the same |
| Found here. Admissions are ordered by a count on the disk | `admission-counts-starts` | GIVEN-UP in 6 steps | the same |
| 5. A level is lowered | `level-lowered` | LOWERED in 11 steps | pass, 1,212,496 states |
| A voter refuses a content that another one signed | `judges-by-own` | STUCK | pass, 134,650 states |
| Second review. A voter bound to two branches picks one | `bound-to-two-picks` | BOTH-STAND in 11 steps | pass, 223,771 states |
| Second review. The holder's machine sleeps and its clock stops | `holder-clock-stops` | TWO-HOLDERS in 9 steps | pass, 4,414 states |
| The same from the other side. A voter's clock jumps ahead | `voter-clock-jumps` | TWO-HOLDERS in 9 steps | the same |
| Second review. A stolen lower key adds a key above the owner's | `adds-above-signer` | THIEF-STANDS | pass, 554,400 pairs and triples |
| The same. Rank is read in the newest list of each line | `rank-of-its-own-line` | RECOVERY-UNDONE | the same |
| Second review. A returned voter is shown a signature from before | `shown-any-admission` | AGAIN in 5 steps | pass, 73 states |
| It goes on after it was shown one that it lacks | `shown-ignored` | RETRACTED in 5 steps | the same |
| Second review. A majority reads a new form, and one of it is lost | `form-by-majority` | STUCK in 3 steps | pass, 12,723 states |
| Second review. A statement names a decision that became void | `statement-outlives-line` | STUCK in 8 steps | pass, 2,094,088 states |
| Found here. A promise for a recovery is taken for a newer list | `recovery-old-promise` | RECOVERY-LOST in 12 steps | pass, 24,588 states |
| Found here. A voter of a smaller new list counts the silence from before the change | `waited-under-old-list` | TWO-HOLDERS in 14 steps | pass, 154,032 states |

The sentence of the review for fault 4 said that a recovery does not stand over a line that unlists its key or holds a
higher key's recovery. Two recoveries at one place then block each other when the lower key takes the higher one off,
and no node can choose. By hand, a stolen majority can also take the recovery key off above the recovery, and so undo
it.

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

The checker crosses 8 roles with 11 states. A pair must be reached by an intended run exactly when the text allows it,
and the run fails for a pair that is missing and for one that is not allowed.

| state | the four roles that vote | restored voter | removed voter | receipt signer, node on no list yet |
| --- | --- | --- | --- | --- |
| open vote, open vote for a change of the list, for its own removal | yes | on its disk, not used | no | no |
| promised without a vote, promised a recovery | yes | on its disk, not used | no | no |
| behind, does not know the newest list, after a recovery | yes | yes | yes | yes |
| stated its receipts for the open place | yes | signed before | no | no |
| its statement of receipts is over | yes | signed before | yes | no |
| stated its silence for the claim in force | yes | signed before | yes | no |

The four roles that vote are a voter from the start, an added voter, a voter that left and came back, and a restored
voter that returned. "No" has one of two reasons. The node never voted, or it dropped its round and its vote when it
took the list without it (5). The text allows 66 of the 88 pairs, and the intended runs reach exactly these (measured).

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

The code is slower than the parts (measured, `proof-slice/tests/sequence_cost.rs`, on a machine with a load of 8 to
25). All voters share one thread there, and no network is in between. "At 100" is 100 changes asked for at once.

| voters | decisions a second in memory, on disk | changes a second at 100 in memory, on disk | a change of the list in memory, on disk |
| --- | --- | --- | --- |
| 1 | 2,000 to 3,900, 110 to 670 | 2,200 to 4,700, 180 to 670 | 2 to 13 ms, 11 to 36 ms |
| 3 | 470 to 680, 40 to 150 | 2,000 to 3,300, 150 to 590 | 3 to 20 ms, 19 to 81 ms |
| 5 | 230 to 350, 17 to 62 | 1,300 to 2,600, 190 to 470 | 7 to 39 ms, 40 to 126 ms |

A change of the list there adds or takes off one voter, after up to 100 such changes, and its time holds the reading of
its entries by every node. The three rows are a list that goes between 1 and 2 voters, 2 and 3, and 4 and 5.

A reader pays 0.1 to 0.4 ms and 1,756, 2,064 or 2,372 bytes for an entry of a decision with 1, 3 or 5 voters. An entry
that nobody votes on is 940 bytes. In a decision of 1,000 changes each entry has 414 bytes more, for its path.

- **The delay to the nearest majority sets the rate**, and changes in one decision make up for it. If each voter
  proposed its own changes they would take the round from each other all the time (inferred). So a voter hands its
  changes to the one that holds the round. Claims are put together in one decision.
- **A sole voter** decides with one vote, one commit and no message. The code decides each change when it is asked for,
  so several share a commit only when the journal puts commits together. The signature of the entry is one more.
  It does not check the two signatures that it made in the same call. That took it from 5,200 to 8,500 decisions a
  second in memory (measured, medians of six runs each by turns, load 32 to 36). What comes from the journal or from a
  peer is checked. It decides as
  well while an entry of its own line is not written yet, since it can write that entry itself.
- **A decision that nobody finishes** blocks every strict change of that owner, and nothing else. Any voter with a
  majority in reach finishes it in two round trips.

## For the engineer

Paths are under `libs/myko/`.

### Signed forms

Every form starts with its tag. `hash` is the hash of a decision, and the hash of the founding is the name of the first
list and stands for "none". Every signature of a voter also covers the hash of its mark. No statement lists the forms
that a build reads. The first form that is added later brings its own statement for that (11).

| form | fields | signed by |
| --- | --- | --- |
| Decision `myko/decision/2` | owner, list, hash below, hash of the tree | nobody. Votes sign its hash |
| Leaf `myko/decision-leaf/1` | salt, root, last decision that changed this root, kind, name of what it changes, body | |
| Leaf `change` | last change of the record as hash, record version, type, subject, edit, and for a level the statements of what the voters read | |
| Leaf `list` | the new list, acceptances, statements of receipts | |
| Leaf `beside-a-list`, one for each other root | for each voter that stated, its receipt and its heads under that root | |
| Leaf `removal-of-a-key` | key, "keep" or "cut here" with the entries that it cuts, the last entry of each branch, statements of receipts and their parts for this root. One for the owner itself, one for each root where a voter stated receipts for the key, and one for each root where the proposer holds a chain of it | |
| Node list `myko/node-list/3` | members (node, key, roles, admission), recovery keys in order of rank | in a leaf, or in the founding |
| Vote `myko/vote/4` | owner, list, round (number, proposer), hash | voter |
| Promise `myko/promise/3` | owner, list, round, hash of the newest finished decision, kept vote (round, hash) or none | voter |
| Acceptance `myko/acceptance/2` | owner, list in force, hash of the new list, node, key, admission | added or staying voter |
| Statement of receipts `myko/receipt-statement/1` | owner, hash of the newest finished decision, voter, the hash of its part for each root | voter |
| Readiness `myko/signed-reads/4` | owner, root, decision that set the level before, voter, majors | voter |
| Receipt `myko/receipt/3` | as `receipt/2`, with the list as hash | receipt signer |

Recovery, claims and the forms that they need are not built. A leaf of a kind that a build does not know is kept as it
was written, so they can be added as new kinds (11).

### What a voter stores

- Its admission. With it the start id and count of today.
- The finished decisions, each with its votes, by hash and in the order of the line that it holds. Void lines apart.
- For the list in force: its own round, or that it stopped for a recovery. The kept vote with the whole decision and
  what makes it valid. Each names its list and place, so it says nothing once the list changes or the place is
  finished, and need not be taken off the disk.
- The open statement of receipts: the decision that it names.

Not built yet:

- For each claim in force that it stated silence for: the hash of the claim, and the list.
- In memory: for each claim, when it last acknowledged or learned of it. The moment of the start, and the moment when it
  held the newest change of the list, stand for all others.

### The order of a voter's checks for a proposal

1. The bytes parse, and the round's proposer signed the vote that comes with it.
2. Take over the finished decisions that came along. Each needs a majority of its list in one round, or a listed
   recovery key. If they are another line, 19 decides which one is held. If they change the list, drop round and vote.
3. The hash below is the newest finished decision that the voter holds. If the voter holds more, it answers with that.
4. The list in force names the voter with its present admission. It did not stop for a recovery. It holds no finished
   decision that it cannot read.
5. The round is not below its own round.
6. The promises are for this round and list and from a majority of its voters, the proposer included. None shows a newer
   finished decision. The highest vote shown for this place is this decision, or none is shown.
7. The voter signed no other decision for this place in this round.
8. One change for each record. Each ordinary change names the last change of its record, and of its root.
9. The voter reads every form in it. Each other kind carries its statements, from a majority of the voters in force, for
   this place, level or claim. The voter checks the rest of 12, 15, 16 or 17.
10. Write the round, the vote and the mark in one transaction with the checks. Then sign and send.

A promise uses 4 and 5, with a number at most one above its own. A statement of receipts and a receipt use 4, and
exclude each other in one transaction (13).

### Where the rules are in the code

| place | sentences |
| --- | --- |
| `entry/src/decision.rs` | the hash, the tree and what proves one change of it (1, 3, 9) |
| `entry/src/strict.rs`, `rounds.rs` | list, admission, vote, round, promise, proposal, the messages and what a voter keeps (2 to 9) |
| `entry/src/list_change.rs`, `key_removal.rs`, `reads.rs` | what makes each other kind valid (12, 13, 15, 16) |
| `node/src/line.rs` | the finished decisions of one owner, and what the next one has to fit (1, 2, 10 to 16) |
| `node/src/strict.rs` | a voter and a proposer of one owner, on pages alone (4 to 9, 20) |
| `node/src/node/deciding.rs` | the same on disk, with messages, wishes, statements and the entries that carry a decision |
| `node/src/standing/lines.rs` | which list is in force at a place, on the line that a node holds. Every other file asks here (2, 21) |
| `node/src/standing.rs` | what a reader accepts: receipts by their list, cuts of removed keys, decided changes (9, 14, 15, 21) |
| `node/src/node/handing.rs` | decisions and entries handed over in parts, and the way down from a change of the list (1, 15, 21) |
| `proof-slice/src/plain_sequence.rs` | the voter of `sequence.py` once more, which `proof-slice/tests/sequences.rs` compares every answer with |

A node does five things that the sentences leave open.

- It tells the other voters of a decision that its proposal finished. They would learn of it with the next proposal.
- A voter that is shown a list or a decision that it lacks, also by a node that asks it for decisions, asks for the
  decisions, and asks again only after it learned something. Otherwise two nodes that wait for each other's decisions
  could send without end (measured, by the kills in `proof-slice/tests/strict_kill.rs`).
- Decisions and entries go out in parts. A part ends at the first one that makes it larger than a size that the program
  sets, 1 MiB at first. A message says that there is more, and the other side then asks for the next part.
- A voter that is behind may know from an entry that its list ended before it holds the decisions. It then takes a
  decision under that list only when the decision lies below the end. When it cannot tell, it asks for the way down from
  the change, which is one hash and one tree hash for each decision and needs no trust.
- A proposer keeps the newest admission that each node told it in memory only. After a restart it judges by what it is
  told from then on, and it asks every added voter for its acceptance again. A new list may name a newer admission than
  the proposer heard of. It then asks that voter. It gives the change up when it heard of a newer one than the list
  names.

`ActsBy::Grant` names the list of another principal. A node that judges it needs the changes of the list of that
principal, which it gets as a reader of one root does.

## What is not covered

- **A disk that is put back without the tool**, or a copied node with the same key. It keeps an admission that the list
  names, so it is an honest voter to all others until it is shown a signature that it lacks. It can split a place before
  that (`restore-unnoticed`). The tool must be the only way, and no rule can see it from outside.
- **An undo window.** 19 has none. A recovery by a lower key can be undone by a higher key at any time, until a key as
  high signs above it on the same line.
- **The highest recovery key** when it is lost cannot be taken off, and when it is stolen it cannot be stopped.
- **A holder over a recovery.** A holder that only lost voters acknowledge may work until its time is over, and longer
  while lost voters that are alive acknowledge it. Its result is void when it hears of the recovery.
- **Dishonest voters.** One of three can split a place. A vote that it invented is not proved. A voter that hands in a
  change with false statements is found by readers and not by voters that do not read the form.
- **A voter that is put back while it is added.** No other round closes this. The disk can always go back right after
  the last answer, before the change is decided. So the proposer judges by the last word that it has, and a recovery key
  is there for the rest (12, 18). A receiver cannot see it either, since both signatures are good.
- **What only a person ends.** A new form while a voter in force cannot read it, voters that stopped for a recovery that
  nobody signs, voters whose build was put back below a finished form, and a removal whose statements never come. That
  removal goes first, so it blocks every other change until a majority states its receipts.
- **A voter that took decisions of voters that left before it heard of the change** holds another line than the others.
  It says so and signs nothing with them until a recovery (18).
- **A node that left the list without a removal of its key** can still sign grants and other statements under the roots
  of the owner, also under a thing that was founded after it left. It can take away a grant that a voter gave. This is a
  fault that is known and not repaired yet. Until then remove the key whenever a node leaves the list, with the same
  decision (12).
- **By hand only:** the tree, which roots an entry names, the margin of the clocks, two keys or packages at once, who
  holds the round, and how long a voter waits before it proposes an empty decision.
- **Receipts over a change of three voters**, ABC to BCD, did not end in one run. It was stopped at 40,000,000 states at
  4196af8f, without a failure. It ends in five parts, one for each pair of proposers, with every voter promised at the
  start. With one round under each list that leaves out no run. A round has one proposer, a promise with nothing to show
  is never a reason not to act, and B and C are alike (argued). The same holds for the recovery with receipts in four
  parts. It was stopped by hand after 85 minutes in one run. With two rounds under one list the proof stands alone.
- **AB to AC to A with receipts and two rounds** passed at 4196af8f with 36,243,300 states, and was not run again. With
  one round it was.

## Results

Every number is measured, on a busy machine and with four runs at a time. "Steps" is the length of the shortest trace.
The runs that are meant to end in a failure say "as meant". A run that stopped at the cap is not a pass. "Not run in one
piece" is explained under "What is not covered", except for the older change of the list from the start. That one stands
in the table with that change already made.

| group | scenario | states | time | result | one part dropped: how it ends, steps |
| --- | --- | --- | --- | --- | --- |
| fixed | 3 voters, 1 place, rounds 1-3 | 181,148 | 23 s | pass | `promise-in-memory` SPLIT 9, `vote-in-memory` SPLIT 9, `torn-promise` SPLIT 9, `torn-vote` SPLIT 9, `sign-below-promise` SPLIT 8, `minority-promises` SPLIT 6, `free-choice` SPLIT 8, `take-lowest` SPLIT 11, `proposer-exempt` SPLIT 8, `two-in-a-round` SPLIT 6, `vote-no-promise` SPLIT 11, `minority-decides` SPLIT 6 |
| fixed | 3 voters, 1 place, rounds 1-4 | 778,984 | 74 s | pass | `mixed-rounds` SPLIT 12 |
| fixed | 3 voters, 2 places, rounds 1-2 | 92,863 | 10 s | pass | `above-unfinished` SPLIT 11, `hides-finished` SPLIT 9, `free-choice` SPLIT 8 |
| fixed | 4 voters, 1 place, rounds 1-2 | 14,137 | 2 s | pass | none |
| fixed | 5 voters, 1 place, rounds 1-2 | 368,733 | 94 s | pass | none |
| fixed | 1 voter, 3 places, rounds 1-2 | 141 | 0 s | pass | none |
| change | ABC to BCD, 2 places, rounds 1-2, then 1 | 3,674,284 | 779 s | pass | none |
| change | ABC to BCD, 2 places, round 1, then 1-2 | 3,117,163 | 742 s | pass | none |
| change | ABC to BCD, 3 places, round 1 | 448,162 | 97 s | pass | none |
| change | AB to BC, 3 places, rounds 1-2 | 252,176 | 38 s | pass | none |
| change | ABC to C, 3 places, round 1 | 20,559 | 3 s | pass | none |
| change | ABC to C, 2 places, rounds 1-2 | 853,467 | 129 s | pass | `old-list-goes-on` SPLIT 10 |
| change | ABC to D, 2 places, rounds 1-2 | 778,380 | 165 s | pass | none |
| change | A to ABC, 2 places, rounds 1-2 | 96,536 | 15 s | pass | `sole-voter-skips` SPLIT 2 |
| change | A to AB to ABC to AB to A, 5 places, round 1 | 236,682 | 40 s | pass | none |
| rival | ABC to BC or AB, 2 places, rounds 1-2 | 7,938,508 | 1281 s | pass | none |
| rival | ABC to BCD or ABD, 1 place, rounds 1-3 | 366,848 | 66 s | pass | `free-choice` SPLIT 8, `sign-below-promise` SPLIT 8 |
| rival | ABC to BCD or ABD, then the other, 3 places | 6,387,603 | 1543 s | pass | none |
| chain | A to B to C, 4 places, round 1 | 2,740 | 0 s | pass | none |
| chain | AB to B to BC, 3 places, rounds 1-2 | 342,236 | 42 s | pass | none |
| chain | AB to BC to CD, 3 places, round 1 | 6,376 | 1 s | pass | none |
| chain | ABC to BCD to D, 3 places, round 1 | 755,498 | 136 s | pass | none |
| return | A stays, ABC to ABD, rounds 1-2, then 1 | 3,674,284 | 851 s | pass | none |
| return | A leaves and returns, AB to B to AB | 132,500 | 11 s | pass | `promises-outlive-list` SPLIT 8 |
| return | A leaves and returns, ABC to BCD to ABC | 2,372,011 | 595 s | pass | none |
| return | A stays through two, ABC to ABD to ABC | 2,372,011 | 639 s | pass | none |
| return | live: AB to B to AB | 1,553 | 0 s | pass | none |
| return | live: ABC to BCD to ABC | 34,275,200 | 7560 s | pass | none |
| return | ABC to ABC to ABD, a list with the same voters | 3,881,135 | 686 s | pass | none |
| live | 3 voters, 1 place, 3 rounds | 134,650 | 12 s | pass | `refuse-second` STUCK 3 |
| live | 3 voters, 2 places, 2 rounds | 21,381 | 5 s | pass | none |
| live | 3 voters, 3 places, 2 rounds | 52,315 | 10 s | pass | `holds-only-the-top` STUCK 11 |
| live | 5 voters, 1 place, 2 rounds | 603,903 | 155 s | pass | none |
| live | AB to BC, 2 places, 3 rounds | 127,518 | 20 s | pass | `refuse-second` STUCK 3, `nobody-asks` STUCK 3 |
| live | ABC to ABD, 2 places, 2 rounds | 762,430 | 101 s | pass | `hash-only` STUCK 4 |
| live | ABC to ABD, 1 place, 3 rounds | 4,761,184 | 574 s | pass | none |
| live | ABC to BCD or ABD, 2 places, 2 rounds | 1,403,211 | 162 s | pass | `refuse-second` STUCK 3 |
| live | AB to BC to C, 3 places, 2 rounds | 8,638 | 2 s | pass | none |
| live | ABC to BCD, old voters leave early | 62,216 | 19 s | STUCK 3, as meant | none |
| live | ABC to ADE, D and E vanish | 24,794 | 8 s | STUCK 6, as meant | none |
| live | ABC to ADE, D and E never answered | 11,557 | 3 s | pass | `no-acceptance` STUCK 4 |
| live | ABC to ABD, D never answered | 66,228 | 10 s | pass | `no-acceptance` STUCK 3, `added-by-majority` STUCK 5 |
| live | ABC to C, C never answered | 164 | 0 s | pass | `only-added-accept` STUCK 3 |
| live | ABC to ABD, D accepts and is lost, A and B stay | 178,945 | 28 s | pass | none |
| live | ABC to ABD, D accepts and is lost, A too | 33,859 | 7 s | STUCK 5, as meant | none |
| bad | C signs or proposes twice in a round | 27,165 | 6 s | FOUND 6, as meant | none |
| bad | C also signs late and hides | 54,955 | 10 s | FOUND 6, as meant | none |
| bad | C hides a finished decision or a vote, 2 places | 695,424 | 139 s | FOUND 8, as meant | none |
| bad | C shows a vote it invented | 2,303 | 1 s | NOT-FOUND 8, as meant | none |
| bad | live: C dishonest, A and B finish | 4,178 | 1 s | pass | none |
| removal | ABC, 1 place, rounds 1-2, receipts to a3 | 488,956 | 101 s | pass | `receipts-after-statement` MAJORITY-LOST 8, `minority-states` MAJORITY-LOST 7, `cut-ignores-statements` MAJORITY-LOST 8, `two-in-a-round` SPLIT 8, `torn-statement` MAJORITY-LOST 9, `both-branches` BOTH-STAND 4 |
| removal | ABC, 1 place, rounds 1-2, a cut here | 208,044 | 28 s | pass | `cut-lists-nothing` SILENT-CUT 8, `receipts-after-statement` MAJORITY-LOST 8 |
| removal | ABC, 2 places, round 1 | 6,333,172 | 1258 s | pass | `statement-ages` MAJORITY-LOST 11 |
| removal | ABC to BCD, 2 places, round 1 |  |  | not run in one piece, see above | `change-without-statements` BOTH-STAND 10, `forgets-bound` BOTH-STAND 12, `cut-ignores-bound` MAJORITY-LOST 16, `receipts-add` BOTH-STAND 13 |
| removal | ABC to BCD, A proposes, then B, promised before | 20,081,208 | 7356 s | pass | none |
| removal | ABC to BCD, A proposes, then D, promised before | 10,054,837 | 4068 s | pass | none |
| removal | ABC to BCD, B proposes, then B, promised before | 20,081,208 | 6566 s | pass | none |
| removal | ABC to BCD, B proposes, then C, promised before | 20,081,208 | 6024 s | pass | none |
| removal | ABC to BCD, B proposes, then D, promised before | 20,090,256 | 5498 s | pass | none |
| removal | ABC to C, receipts on two branches below | 223,771 | 80 s | pass | `bound-to-two-picks` BOTH-STAND 11 |
| removal | AB to ABC, 2 places, round 1 | 545,354 | 108 s | pass | none |
| removal | ABC to BC, 2 places, round 1 | 3,947,619 | 761 s | pass | none |
| removal | AB to B, the list and the key in one decision | 93,212 | 12 s | pass | `cut-ignores-statements` MAJORITY-LOST 8 |
| removal | ABC to BC, the list and the key in one decision | 4,157,235 | 862 s | pass | `cut-ignores-statements` MAJORITY-LOST 8 |
| removal | A to B to C, 3 places, rounds 1-2 | 278,568 | 78 s | pass | `change-without-statements` BOTH-STAND 5, `forgets-bound` BOTH-STAND 6, `cut-ignores-bound` MAJORITY-LOST 8 |
| removal | A to B to C, R signs receipts only, then votes | 9,395,498 | 2703 s | pass | `count-non-voter` BOTH-STAND 2, `receipts-add` BOTH-STAND 7 |
| removal | A to B to A to B, 4 places, round 1 | 3,366 | 1 s | pass | none |
| removal | AB to AC to A, 3 places, rounds 1-2 |  |  | not run in one piece, see above | none |
| removal | AB to AC to A, 3 places, round 1 | 54,346 | 16 s | pass | none |
| removal | asked for, ABC, 2 places, round 1 | 5,030,192 | 1372 s | pass | `removal-waits` LATE 6 |
| removal | A removes the key twice, 2 places, rounds 1-2 | 1,476 | 0 s | pass | `last-removal-counts` RETURNED 6 |
| removal | AB, the key twice, 2 places, round 1 | 1,878 | 0 s | pass | `last-removal-counts` RETURNED 12 |
| removal | AB to B, the key twice, 3 places, round 1 | 18,374 | 2 s | pass | none |
| removal | live, AB, the key twice, 2 places, 2 rounds | 10,656 | 2 s | pass | none |
| removal | live, ABC, 1 place, 3 rounds | 6,423,732 | 907 s | pass | `refuse-at-vote` STUCK 6, `cut-stays-behind` STUCK 2 |
| removal | live, AB to BC, 2 places, 2 rounds | 292,740 | 53 s | pass | none |
| removal | live, ABC, only A wants the removal, receipts go on | 1,231,480 | 147 s | pass | `no-empty` STUCK 1 |
| kinds | live, ABC, B and C do not know the content | 134,650 | 14 s | pass | `judges-by-own` STUCK |
| kinds | live, ABC, C has an old build | 12,723 | 1 s | pass | `form-by-majority` STUCK 3 |
| kinds | live, ABC to AB, C has an old build and leaves | 31,818 | 4 s | pass | none |
| level | ABC to BCD, raise twice | 1,212,496 | 347 s | pass | `level-without-majority` UNREADABLE 6, `old-list-reads` UNREADABLE 14, `level-lowered` LOWERED 11 |
| level | ABC, raise twice, builds put back | 27,556 | 4 s | pass | `readiness-ages` UNREADABLE 11 |
| level | live: ABC to BCD, raise | 22,999,102 | 2827 s | pass | none |
| job | ABC, claim, takeover, the first comes back | 90,872 | 17 s | pass | `stale-change` TWO-CLAIMS 7, `takeover-unstated` TAKEN-EARLY 7 |
| job | ABC, claimed once, takeover, the first comes back | 90,872 | 20 s | pass | `stale-change` AFTER-RESULT 10 |
| job | ABC, two claims at once, rounds 1-2 | 1,647,122 | 240 s | pass | `stale-change` TWO-CLAIMS 7 |
| job | AB to BC, claim, takeover, result | 18,162 | 3 s | pass | `stale-change` TWO-CLAIMS 7 |
| job | a claim on each side of a recovery, then D proposes | 8,272,224 | 1334 s | pass | `names-a-number` STALE 11 |
| job | live, ABC, 2 places, 2 rounds | 241,488 | 14 s | pass | none |
| recovery | ABC, B and C lost, A in reach, D new, 2 places | 6,770,282 | 1157 s | pass | `recovery-hides-vote` RECOVERY-LOST 6, `recovery-hides-finished` RECOVERY-LOST 7, `recovery-no-promise` RECOVERY-LOST 5 |
| recovery | ABC to BCD unseen, A recovers to ACD, 2 places | 1,824,493 | 316 s | pass | `no-hash-below` HOLE 13, `recovery-loses` PARTED 7 |
| recovery | ABC to BCD unseen, A recovers to ACD, 3 places | 11,855,035 | 2291 s | pass | none |
| recovery | sole voter A lost, D recovers | 71,710 | 11 s | pass | none |
| recovery | two recovery keys, ranks 1 and 2 | 81,150 | 19 s | pass | none |
| recovery | receipts, ABC, B and C lost, new list AD |  |  | not run in one piece, see above | `recovery-not-bind` BOTH-STAND 7, `recovery-counts-unnamed` BOTH-STAND 7 |
| recovery | receipts, ABC, B and C lost, A proposes, then A | 4,083,508 | 834 s | pass | none |
| recovery | receipts, ABC, B and C lost, A proposes, then D | 4,083,508 | 820 s | pass | none |
| recovery | receipts, ABC, B and C lost, B proposes, then A | 16,661,108 | 3465 s | pass | none |
| recovery | receipts, ABC, B and C lost, B proposes, then D | 16,661,108 | 3471 s | pass | none |
| recovery | receipts, AB, B lost, new list A | 454,702 | 78 s | pass | none |
| recovery | AB to B to AB, then a recovery, 4 places | 9,800 | 2 s | pass | none |
| recovery | a claim, A to B to A, then a recovery, 4 places | 24,588 | 4 s | pass | `recovery-old-promise` RECOVERY-LOST 12 |
| recovery | R signs receipts only, a recovery | 5,764 | 1 s | pass | none |
| recovery | live, AB, a statement on a line that a recovery made void | 2,094,088 | 230 s | pass | `statement-outlives-line` STUCK 8 |
| restore | ABC, B put back, 1 place, rounds 1-2 | 130,400 | 9 s | pass | `restore-unnoticed` SPLIT 10, `restore-own-vote` SPLIT 10 |
| restore | ABC, B put back, 2 places, rounds 1-2, then 1 | 4,827,000 | 666 s | pass | none |
| restore | receipts, ABC, B put back, 2 places, round 1 | 16,896,656 | 2549 s | pass | none |
| restore | a claim, ABC, B put back, 2 places, round 1 | 334,181 | 61 s | pass | none |
| restore | AB, B put back, a recovery leaves it out | 7,098 | 1 s | pass | none |
| restore | B returned, then leaves or is recovered | 2,482 | 0 s | pass | none |
| restore | ABC, an older change lists B, B put back | 3,013,520 | 681 s | pass | `list-names-no-admission` SPLIT 11 |
| restore | ABC, an older change lists B, from the start |  |  | not run in one piece, see above | `list-names-no-admission` SPLIT 17 |
| restore | AB, B put back, the key and A bring it back | 131,650 | 10 s | pass | none |
| restore | A alone, put back, the key brings it back | 63,788 | 5 s | pass | none |
| restore | live, A to B, B accepted and was put back | 262 | 0 s | pass | `old-acceptance-counts` STUCK 2 |
| restore | live, A to AB, B accepted and was put back | 404 | 0 s | pass | `old-acceptance-counts` STUCK 3 |
| restore | live, AC to BC, B accepted and was put back | 2,396 | 0 s | pass | `old-acceptance-counts` STUCK 4 |
| restore | live, A to B, B is put back at any time | 436 | 0 s | STUCK 6, as meant | none |
| restore | one voter, put back with and without the tool | 73 | 0 s | pass | `shown-ignored` RETRACTED 5, `shown-any-admission` AGAIN 5 |
| restore | what a proposer hears of an admission | 1,850 | 0 s | pass | `last-word-counts` TAKEN-BACK 6, `word-beats-list` GIVEN-UP 5, `admission-counts-starts` GIVEN-UP 6 |
| order | two lines, every order of keys and votes | 554,400 | 0 s | pass | `recovery-by-place` THIEF-STANDS, `unlisting-blocks` PARTED, `keys-unsigned` THIEF-STANDS, `rank-of-its-own-line` RECOVERY-UNDONE, `adds-above-signer` THIEF-STANDS |
| climb | 3 voters, numbers to 9, 6 requests | 23 | 0 s | pass | `any-number` LOCKED 2 |
| record | finished decisions, every signer subset | 293,395 | 0 s | pass | `mix-rounds` RECORD, `mix-hashes` RECORD, `other-list` RECORD, `count-non-voter` RECORD, `half-counts` RECORD, `no-new-accept` CHANGE-RECORD, `added-missing` CHANGE-RECORD, `old-minority` CHANGE-RECORD, `new-minority` CHANGE-RECORD, `accept-other-list` CHANGE-RECORD, `accept-other-admission` CHANGE-RECORD |
| reader | a reader, everything in every order | 1,703,936 | 91 s | pass | `any-known-list` FOOLED 2, `place-unknown-counts` FOOLED 2, `turns-by-name` TURNED 2, `second-list-unsaid` UNSAID 2, `late-receipts-count` FOOLED 3, `founds-after-leaving` FOOLED 2, `list-outside-the-hash` LOST 6 |
| lease | ABC, one restart | 4,414 | 0 s | pass | `silence-in-memory` TWO-HOLDERS 12, `acks-after-silence` TWO-HOLDERS 10, `silence-by-minority` TWO-HOLDERS 10, `acks-by-minority` TWO-HOLDERS 10, `restart-counts-as-silence` TWO-HOLDERS 12, `holder-counts-from-arrival` TWO-HOLDERS 9, `holder-clock-stops` TWO-HOLDERS 9, `voter-clock-jumps` TWO-HOLDERS 9 |
| lease | A to B under the holder, one restart | 1,384 | 0 s | pass | `acks-while-list-open` TWO-HOLDERS 11, `learned-late` TWO-HOLDERS 8 |
| lease | ABC to A under the holder, one restart | 154,032 | 3 s | pass | `silence-outlives-list` TWO-HOLDERS 13, `waited-under-old-list` TWO-HOLDERS 14 |
| lease | ABC to AD under the holder, one restart | 896,197 | 22 s | pass | none |
| lease | AB to BC under the holder, one restart | 20,653 | 0 s | pass | none |
| lease | ABC to CDE under the holder | 2,251,123 | 60 s | pass | `acks-while-list-open` TWO-HOLDERS 17, `acks-add` TWO-HOLDERS 19 |

106 of 106 rule breaks (a group and a part) are caught. All of it ran once more as one run over this text, four at a
time, and passed in 19,852 s. The times above add up to more, 77,573 s with the breaks, since other work took more than
half of the machine.
