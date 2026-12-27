# The proof slice

The proof slice is the smallest end-to-end version of the federated model. Its thirty-one failure cases gate the entry format. Nothing else is built on the format until they pass.

This is the first unit of it. It holds the shape of the code and the cases as tests. Sixteen cases pass. Fifteen are ignored, and each names the unit of work it waits for.

| Crate | Holds |
| --- | --- |
| `myko-entry` | The signed format. Ids, the one byte form of every signed value, chain links, receipts and majority proofs. It reads no clock, file or random source. |
| `myko-journal` | The `Journal` trait, an in-memory journal, and one check of the trait's contract for every journal to run. |
| `myko-node` | A node. One key, one journal, and the checks an entry passes before the node holds it. |
| `myko-proof-slice` | The test mesh and the cases. |

None of the four is published.

## Shapes

### Ids

Every id is a tagged BLAKE3 hash, written as text with the hash name in it. The text form is the form that is signed.

| Id | Text | Hash of |
| --- | --- | --- |
| `NodeId` | `node-blake3:<hex>` | The node's first key. It stays when the key is replaced. |
| `KeylessId` | `keyless-blake3:<hex>` | A machine id, a service id and bytes the program supplies. It names a program that cannot hold a key. |
| `PrincipalId` | `principal-blake3:<hex>` | The header bytes of the principal's founding entry. |
| `ThingId` | `thing-blake3:<hex>` | The header bytes of the thing's founding entry. |
| `EntryId` | `entry-blake3:<hex>` | An entry's header bytes and its signature. |
| `ChainId` | `chain-blake3:<hex>` | A key and a root. |

`NodeId` and `KeylessId` reproduce the published vectors of the id rules (measured). `tests/format.rs` in `myko-entry` holds both node vectors and one keyless vector.

An owner is a principal. A `Root` is a principal or a top-level thing. A chain is the entries one key signed under one root.

A founded id leaves the signature out and an entry id takes it in. So a thing's id is never the id of its founding entry.

### The entry and its signed bytes

An `Entry` is a `SignedHeader` and its content. The signature covers the header bytes and nothing else. The header holds a salted hash of the content.

```text
Header   rules: RuleSet        the version of the rules the entry was written under
         starts: Starts        how many times the writer had started
         place: Place          where the entry sits
         content: ContentHash  BLAKE3 of a 32-byte salt and the content bytes

Place    First { key, opens }                       number 1 of a chain
         Next(Link { chain, number, previous })     number 2 or more
         Transient { chain, counter, lifetime }     a number and no link

Opens    Founding(Principal | Thing)                this entry founds its root
         Under(Root)                                the chain sits under a root that exists
```

Only the first header of a chain names the key and the root. Every later header carries the chain id, which shows neither. A header never holds the subject, the type, the writer's node id, whom the entry was made for, or the size of the content.

`SignedHeader` keeps the bytes that were signed. Its fields are read from those bytes once and are never encoded again. The entry id, the chain id and a founded id are computed from those bytes. None of them is carried.

The entry id covers the signature, so a signature is checked strictly. One that is valid but not in the standard form is refused, and so is a weak key.

Each signed value has one byte form. It starts with its kind as text, such as `myko/entry/1`. Fields follow in a fixed order, each with a length or a fixed width. Sets are sorted, and a reader refuses a set that is not. A reader refuses any trailing byte.

Bytes off the wire become an `Unverified`. Only `Unverified::verify`, with the chain's key, gives a `Verified`. A node's own write passes through `verify` too. `Verified::placed` splits it into a `Durable`, which has a number in its chain, and a `Transient`. A journal `Record` holds a `Durable` and nothing else, so nothing unverified and nothing transient can be stored. A `compile_fail` doc test on `Record` shows that a `Record` cannot be built from a `Delivery` (read from code). `Unsigned::signed` checks the signature it attaches.

A journal that stores bytes writes `Durable::stored_bytes`, which is the delivery's own encoding and holds no key. It reads them back with `myko_entry::stored::read_own_committed(expected, bytes)`, which does not check the signature again. It returns a `Durable` only when the header in the bytes has the entry id `expected` and the content, when present, matches the header's hash (read from code). The entry id covers the whole signed header and its signature, so those bytes are the entry the journal verified. Other bytes are refused as `StoredRefused::NotThisEntry`, which for a journal means disk damage. The caller guarantees only that `expected` is an id the journal committed after verification.

A `Delivery` is `Full(Entry)` or `Withheld(SignedHeader)`. A holder that is refused the content still gets the header, so its chain continues.

### Content

| Kind | Holds |
| --- | --- |
| `FoundPrincipal` | The first node list, the ranked recovery keys and the undo window. |
| `FoundThing` | The owner and the type. |
| `Change` | Writer, made-for, acting evidence, group, type, subject, the edit, the authority, an optional fresh proof and a time. |
| `Receipt` | Owner, list version, signer, chain heads, the removals its signer holds and had not named, and a time. |
| `ChangeNodes` | A change of the owner's node list. |
| `Statement` | One of the six statement kinds below. |

A node stores and passes on content of a kind it does not read. It checks the signature, keeps the entry in quarantine as it was written, and hands on the same bytes (measured, `a_node_stores_and_passes_on_a_statement_of_a_kind_it_does_not_read`). The entries after it in that chain do not wait for it, since the chain goes on past what a node cannot judge (read from code).

**A later form of a known kind counts as an unknown kind.** A published kind takes a new form by a new kind text, a new tag or a new algorithm. The bytes of the forms that exist never change. So what separates a later form from garbage is where reading stops. When the content is in order as far as a tag or a well-formed algorithm name that the build does not know, a later build may read it. The node names it, such as `myko/removal/1 with removal tag 9`, and it waits for a build that reads it (`Awaiting::Reader`). It may be a removal, so it holds back what a removal could cut, and receipts end before it. Content that ends early, that has bytes after its last field, that is out of order or out of bounds, or that has text which names no algorithm is garbage to every build. So is a known algorithm with a value that is not its own. It is refused for good, and receipts go on past it (measured, `garbage_in_a_known_kind_is_no_later_form`, `a_receipt_ends_before_what_its_signer_cannot_judge`). A writer that invents a tag does what one that invents a kind could do before. It stops its own chain in the receipts, and when its key could remove something it leaves the answers for now. Bytes after an unknown tag are not checked, since no rule of this build says what they are.

A node keeps the bytes and reads them again when it opens, so the build that reads the form judges it with what comes after it (measured, `a_form_that_an_older_build_could_not_read_is_judged_after_an_upgrade`). That test stores the shelf that an older build leaves. No older build was run.

An edit is a set of fields or a removal. Each field names the entries its writer had seen for it, and states a height. A removal names entries once and states one height. Fields are named, so a node that does not know a field keeps it.

The bytes of an edit, inside the content of a change. Every number is big-endian, every length and count is 64 bits wide, and a tag is one byte.

| Form | Bytes, in order |
| --- | --- |
| A set of fields | tag 1, the count of fields, then each field in name order |
| One field | name (length and text), tag 1 and the value (length and bytes) or tag 0 for a delete, then what was seen |
| A removal | tag 2, then what was seen |
| What was seen | the count of names, each entry id (length and text) in id order, then the height as an unsigned 64-bit number |

A reader refuses a height of 0, since heights start at 1. It refuses names or fields that are out of order or named twice. `entry/src/rules.rs` holds a vector for each form, which this crate computed and no other implementation has reproduced yet.

The first field of the acting evidence says what a change was written under. Every change names one thing, and it stands or falls with that thing.

| Form | Bytes, in order | Who writes it |
| --- | --- | --- |
| `Designation` | tag 1, the node list version | A node of the root's owner, for the owner. Version 1 is the founding, so an owner's own write under its own founding names the founding. |
| `Statement` | tag 2, the statement's entry id | A node that an acts-for, a lending or a grant to that node lets write. |
| `Grant` | tag 3, the grant's entry id, the version of the holder's node list | A node of a principal that holds a grant, for that principal. |

This is change kind `myko/change/5`. A build reads none of the kinds before it. `what_a_change_is_written_under_reproduces_its_vectors` holds the bytes of all three.

### Statements

A statement says who may act. It is an entry like any other, so it carries its own signature and replicates under the root it governs.

| Kind text | Fields, in signed order |
| --- | --- |
| `myko/node-key/1` | node id, key, endpoint (tag 0, or tag 1 and text) |
| `myko/acts-for/1` | node id, principal, start, end |
| `myko/lending/1` | lender, node id, borrower, start, end |
| `myko/lending-accepted/1` | the lending's entry id |
| `myko/grant/1` | holder (tag 1 principal, tag 2 node), access (tag 1 read, tag 2 write), scope (tag 1 the root, tag 2 one type, tag 3 one type and one subject), start, end |
| `myko/removal/1` | what is removed (tag 1 a statement's entry id), then one last entry for each chain, sorted by chain |

A start and an end are each tag 0 for none, or tag 1 and a time. Every kind that has an end has a start, as the roadmap's statement format lists `not-before` beside `not-after`. A statement whose start is after its end has no byte form and is refused. Ids are text. Each kind has a test vector spelled field by field, and every unknown tag is refused (`entry/src/statement_rules.rs`).

A grant names no product and no application type. Its scope is the root it sits under, one type under that root, or one subject of one type. A grant on the root covers entities and no edges. A grant of one subject covers that entity or that edge and nothing under it. Write access includes read access.

Where a statement sits and who signs it:

- A grant and an acts-for speak for the owner of the root they sit under. A voter on that owner's list signs them. A member that only signs receipts, or only hosts the proof page, states nothing and removes nothing.
- A lending speaks for its lender. A voter of the lender signs it, about a node of the lender, under the borrower's root.
- An acceptance speaks for the borrower. A voter of the borrower signs it under the borrower's root, and it names the lending.
- A removal is signed by a voter of the principal the removed statement speaks for. So neither side of a lending can withdraw the other's half.
- A node key statement is signed by the key it states. It waits in quarantine until the owner's list names its node, or an accepted acts-for, lending or grant under the same root names the node or a principal whose founding lists it. Any key can write a well-formed one, so being well formed lets it into nobody's root.

One voter's signature is enough. Whether a majority should be asked for is not settled (see below).

### How an entry stands

How an entry stands is a function of three things: the entries the node holds, the node lists those entries found, and the node's clock. It does not depend on the order the entries arrived in, or on whether the node stopped in between. The rules are in `node/src/standing.rs`. There are three steps, and no step reads its own answer.

**Step one, shape.** It reads headers alone. An entry is linked when its rules are current and the entry before it in its chain is linked and has the number before. A chain forks at the lowest number that holds two linked entries. So a node that holds an entry whole and a node that holds its header give the same answer about the shape of every chain.

**Step two, permission.** It reads content. An entry waits until something permitted names its signer. That is the owner's node list, a permitted acts-for or grant that names the node, a permitted grant to a principal whose list holds the key, or an accepted lending, which names the lent node and the lender's voters. A founding and a lender's own statement need no name, and they put nothing else of their chain in. A named entry is permitted when its signer may say what it says. Permission asks only whether other entries are permitted, so more entries never shrink the permitted set.

**A refused entry keeps its place.** It is held, it shows nothing, and it is evidence of nothing. The chain goes on past it, and a second entry with its number still makes a fork, as it does for a node that holds the header. `Node::held` lists the held entries of a root with the reason for each.

**A holder of a header knows less and never says otherwise.** It answers `Withheld` for that entry. Where the content it lacks could change an answer, `Standing::lacks` names one entry whose content is missing.

- **Whatever rests on a statement is provisional** while the node holds a header from a voter that could have withdrawn the statement. A receipt of a voter that covers the entry ends that. `lacks` still names the header, because it may be a removal, and a removal can cut for a full holder whatever a receipt says.
- **A removal that waits is named too.** The node may hold a removal, or a header that may be one, whose earlier entries it lacks, or the removal of an acceptance it lacks. It cuts nothing yet. `lacks` names the missing entry, which may be one the node does not hold at all, so the write is not settled.
- **A missing acceptance is not a refusal.** A lent write waits with `Awaiting::Content` while a header from a voter of the borrower may be the acceptance.
- **A missing receipt is named too.** A write that is held as expired or as forked names a header from a receipt signer that may be the receipt it needs.

So `provisional` says whether to wait for more, and `Standing::is_settled` says whether the answer is a full holder's answer. An answer that lacks nothing is always a full holder's answer (measured over random histories). One that is covered and still lacks an entry can turn out withdrawn.

**Step three, force.** Each permitted entry is judged by reading the permitted set.

- **A fork.** An entry below the fork of its chain is judged as if there were no fork, whenever its grant arrives. An entry at or past it stands only when receipts from a majority of the owner's voters cover it. Otherwise it is held. Key replacement (unit 4) decides the branches.
- **A voter speaks for one branch.** That is the branch of the first head it names past the fork, as far as its later heads follow it. So at most one branch stands, though a voter names both, and a later receipt that names less or another branch takes nothing back.
- **Evidence past a fork.** A statement at or past an uncovered fork of its own chain is in force for nothing. A write under such a statement is held with `Lapse::SetAside`. A receipt past the fork of its signer's chain counts toward no branch. What it says of finished work still counts, as told below.
- **What a fork does to a date.** A receipt of a voter past the fork of the voter's chain dates nothing unless a majority of the voters covers it. So a voter can expire by a fork what it dated, as it can withdraw the statement. A receipt of a signer with no vote dates as soon as one voter speaks for its branch. So such a signer expires nothing by a fork once a voter has named its receipt. When the voter named a later entry of that chain, the write shows as expired until that entry arrives. Before that it still can, since nobody else says which branch came first.
- **A removal is final.** A permitted removal that a node holds cuts, wherever it lies in its signer's chain. Whether its signer may remove is read from the owner's node list and from the statement it names, and never from the fork. So a fork can take away more than was meant, and it gives nothing back. The thief of a voter's key can withdraw every statement of that principal for good, with all the work that rests on it, and each new statement as well until the key is retired (unit 4). What designated nodes wrote for the owner rests on no statement and stays.
- **A removal names an entry by id.** For each chain a removal names, the entries that stand are the named entry and those it links back to. While the node does not hold the named entry, entries at or below its number stand for now, and the answer is provisional. When the named entry arrives, its branch decides. A name whose id belongs to another number or another chain covers nothing in that chain. It cuts everything after that entry, whatever receipts say. Every removal of a statement cuts, so two removals leave what both leave.
- **A removal that names no last entry of a chain leaves finished work there.** That holds for a grant, an acts-for, a lending and an acceptance. Work is finished when a receipt of a voter of the root's owner covers it, and neither that receipt nor one before it on its own branch names the removal. For a lending the root's owner is the borrower, which may vouch for data in its own root. What a voter knew is read from the removals its receipts name, and never from the heads they name or from where the removal lies. No clock is read. A fork of the voter's chain plays no part, because a voter that went back to an older disk is a voter that is behind, and the thief of its key could state a new grant.
- **A receipt covers what its signer can judge.** The head of a chain in a receipt ends before the first entry whose right the signer cannot judge yet. That is an entry held as a header, one that waits for its statement, for the acceptance of its lending or for a founding, one of a kind the build does not read, and one that needs a rule this build does not have. An entry that is refused for good is judged, and the chain goes on past it. A permitted entry is judged. So a receipt never vouches for work by silence. The rule asks step two and lists no kind of right, so a new kind needs nothing here (`is_judged` in `node/src/standing.rs`).
- **What that costs.** A signer that lacks one entry covers less of one chain. Its next receipt after the entry arrives goes on from there, also when the chain forked in the meantime, as far as the fork. Only a node on the owner's list signs receipts, and such a node may read every entry under the root, which Walks (unit 3) is to hand over whole. So no signer stays behind for an entry that it may not read. A writer whose write names a statement that never arrives, or a lending that nobody accepts, or whose content is lost, stops its own chain in every receipt for good, and no other chain. What it wrote after that still shows, and is never finished work. A write that a late receipt covers can expire, when no other signer dated it in time.
- **A node says where its receipts stop.** `Node::receipt_stops` gives each chain under a root that a receipt of the node does not cover to its end, with the first entry it leaves out and what is missing. A write that waits for a statement passes on what the statement waits for. It says since when the node holds that entry and could not go on. That date is not stored, so after a start it is the date of the start. It also gives the last head that the node's receipts name in that chain, with the date of the first receipt that did. That is read from the journal and stands after a start. A chain of a key that nothing names is given too, and marked, since a lost statement can be the reason. The node logs nothing for it. A service asks when it wants to show it, and pays for one look at each chain the node holds.
- **How late that makes receipts.** Two voters of three followed a guest whose grant was renewed after every ten writes. When entries arrived in the order they were made, no write was covered later than it was held. When each entry took up to 3 rounds on its own, 12 of 240 writes were covered later, by at most 2 rounds. With up to 10 rounds it was 19 of 240, by at most 4 (measured, `an_ordinary_history_is_covered_as_it_arrives`).
- **A signer names what it holds.** `Node::sign_receipt` names each removal under the root that no earlier receipt in its chain names. It names one on either branch of a forked chain, one that waits for another entry, and the header of an entry whose key may remove something there, since it may be a removal. The keys that may are those of the voters of the owner, and of each principal that a statement speaks for on which a permitted write rests. A receipt covers no other write, so nobody else can withdraw what it covers. It leaves out what a stranger signed. A name costs 85 bytes, once in a signer's chain. A receipt that names 1,000 removals is 85,000 bytes longer, and the next one is not (measured, `a_removal_is_named_once_in_a_signers_chain`).
- **The window.** A voter that has not heard of a removal that names no last entry can still finish work until it hears. So can a voter that was restored from a backup, until it is handed the removal again. Whoever needs an end with no window names the last entry of each chain. A chain from which nothing should stand has no such form yet, since a removal can name no entry before the first.
- **A start and an end.** A write under a statement with a start or an end stands for good when a receipt in force covers it and is dated from the start through the end. The receipt is from a receipt signer of the root's owner, under the same root. Such a receipt counts past the fork of its signer's chain as told above. Failing that, the write is held as expired when such a receipt is dated after the end. Failing both, the node's clock answers: held before the start, held after the end, accepted for now between them. A receipt dated before the start decides nothing. The writer's own date is never read.
- **A lending** needs both halves in force: the lender's statement and one acceptance by the borrower. A lent write that arrives before the acceptance waits for it, so one delivery of each entry ends the same in every order. One acceptance in force is enough. The removal of any acceptance ends the lending for the borrower, past the entries it names, whoever else accepted. So no acceptance that is signed or delivered later brings the lent node back, and the lender lends again with a new statement.
- **A grant to a principal** lets that principal's designated nodes write. Each write names one grant, and only that grant is asked. A renewal is a new grant, and it brings back nothing written under the old one. A writer that holds several names the one in force that ends last.

The roadmap lists `not-before` in the statement format and says nothing of how to judge it (read from the roadmap). The rule above is this unit's proposal. It treats the start as the end is treated, and it keeps the roadmap's bound for a lying receipt signer: one can let a write in, and none can keep one out. A receipt dated before the start is ignored for that reason. If it held the write, one signer could keep any write out.

An entry that is held for a removal, a start, an end or a statement set aside answers `NotInForce(Lapse)` and goes to the held shelf for the owner. It is never dropped. When more than one of these holds an entry, the answer gives the removal first, then the statement or the acceptance that is set aside, and the time last. `lacks` names only what could undo the one that is given.

A node keeps the same answer up to date without making it again (`node/src/standing/engine.rs`). It keeps indexes over the permitted entries, and for each entry the list of entries whose standing rests on it. An arrival is linked and tried for permission, then every entry it can change is judged again: the writes under a statement, the entries a receipt or a removal names, the entries past a new fork, and what rests on each of those in turn. The clock judges again only the entries whose answer changes at a moment it crossed, and it may move either way. Content that arrives for a held header only adds to what the node knows, so nothing is ever made again from the start while a node runs.

An entry whose signer nothing names is tried once as it arrives and is in no receipt. It is tried again when something permitted names its signer. So an outsider's entry costs one try, whatever the node holds (measured, `an_outsiders_entry_costs_one_try_whatever_a_node_holds`). A write that a receipt settled is not judged again for a later receipt (measured, `a_second_receipt_over_settled_writes_judges_none_of_them`).

A node opens by making the answer again from its journal and correcting any shelf that differs, so a node that stopped at any point opens as if it had never stopped.

**A node whose journal failed is stopped.** A commit that returns an error may still be stored, and nobody can say which until the journal is read again. So the node forgets what it holds and answers nothing more, though the journal may work again at the next call. Every read of what it holds returns a `Result` with the journal's error, and a test looks at the signature of each, `shown` and `level` answer `Stopped`, and `Node::failure` gives the reason. `Node::close` hands the journal back, and `Node::open` starts from what it stored. The node could not do less. If it went on from the state before the commit, it would sign a second entry for a number that is stored.

An arrival and every entry it moves to another shelf are stored in one journal commit (measured, `an_arrival_and_what_it_moves_are_stored_together_or_not_at_all`).

The test harness compares the two after every delivery, every restart and every clock move. `Mesh::audit` reads a node's disk whole, applies the standing function, and fails the test when the node's answer or a stored shelf differs. `tests/histories.rs` adds random histories, and at the end compares each node with the function applied to the whole set of entries, and the function with `src/plain.rs`, a second form of the rules that shares no code with the node. `tests/lendings.rs` does the same for lendings alone, with duplicate acceptances, receipts that forget, forks and headers. In `tests/judged_receipts.rs` real nodes sign the receipts, and each holds any part of the history, whole or as headers, with restarts and older disks. Each receipt is compared with the rule in `src/plain.rs`. The harness also remembers what each signer held, which no rule reads, and fails when withdrawn work is shown though each voter that covered it held the removal. `tests/dated_by_signers.rs` holds what a fork does to a date. The first three also grow a set by one entry at a time, and fail when an entry that a removal cut is shown again with no receipt that says it was finished, when a settled answer changes for no reason the rules give, and when two branches of one chain stand (`src/finality.rs`).

A later kind of removal, such as one that retires a key after a fork, is a new tag in `Removed` with its own fields after the tag. The bytes of tag 1 do not change, and a node that does not know the new tag never reads it as tag 1, and waits for a build that reads it (measured, `an_unknown_tag_in_a_statement_is_a_later_form`). What such a removal must carry is for unit 4 to settle.

### Chain link, head and receipt

A `Link` names the chain, the entry's number and the id of the entry before it. A `ChainHead` is a chain, a number and an entry id. Two nodes compare heads by entry id, because equal numbers do not show a fork.

A `Receipt` is an entry in its signer's own chain under the same root. So it travels beside the entries it covers. It names its signer, the list version it was signed under, one head for each chain, the removals its signer holds, and a time. It is kind `myko/receipt/2`, and a build reads no `myko/receipt/1`. The removals are a count and then each entry id as text, in id order, between the heads and the time.

A forked entry stands only if receipts from a majority of the owner's voters cover it. The node counts voters. It does not keep a flag. Two majorities share a voter, and a voter speaks for one branch, so at most one branch stands in any order of arrival. A receipt from a signer with no vote shows that entries were seen. It never counts toward a fork.

### Strict record

A strict record is one subject with one line of versions.

| Type | Holds |
| --- | --- |
| `Roles` | What a member signs, and whether it hosts the proof page. `Signs` is `Nothing`, `Receipts` or `Votes`. A voter that signs no receipts cannot be written. |
| `NodeList` | Members with roles. Sorted, with no node or key twice and at least one voter. A majority counts voters only. |
| `Motion` | Type, subject and edit. It is what is voted on, and it names no carrier. A change of a level also carries what a majority of the voters reads. That stands outside its hash. |
| `SignedReads` | A voter, the greatest major its build reads of each package it was asked for, and its mark, and its signature over a `Following` and those. |
| `Following` | Owner, root and the finished version of the level that a change follows, 0 for the first. It names the one change that a statement is for. |
| `Ballot` | Owner, root, type, subject, record version, list version and the motion's hash. A voter signs it with the round and a mark. |
| `Mark` | The start of the voter that a signature was made in, 16 random bytes, and its count in that start, from 1. |
| `Round` | A number and the proposer's node id. The higher number is higher, then the greater id. |
| `Decision` | Record version, list version, round and votes. A strict change carries it. |
| `Finished` | A motion and its decision. Its votes and the list they name prove it, with nothing else. |
| `RecordId` | Root, type and subject. A type is one record at every major. |
| `ListChange` | The new list, each old signer's signature with its own votes, and the new voters' signatures. |

The model checker's four rules are expressible in these.

1. A claim and its result are two versions of one record, since a record has one line of versions.
2. An old voter's signature on a list change covers the votes it cast under the old list (`Outgoing`). A new voter's signature covers what every old signer carried. So a new voter cannot sign before it holds that.
3. Every vote names the list version it was cast under. A voter that signed a change can be held to signing nothing more under the older list.
4. A receipt names its signer, its list version and one entry for each chain. Coverage of a forked entry is a count over voters. A receipt under another list version than the one being counted adds nothing.

#### The fifteen sentences

The protocol is fifteen sentences, checked by a model. `node/src/strict.rs` and `node/src/node/deciding.rs` do the first eight.

| Sentence | Where | Tests that fail without it |
| --- | --- | --- |
| 1. A vote signs owner, record, version, list version, round and hash, and its mark | `Ballot::signing_bytes` | `a_vote_and_a_promise_reproduce_their_vectors`, `a_majority_votes_in_one_round` |
| 2. A round is a number and its proposer. A voter goes up by one number at most, from 1 under each list | `Seat::take_round` | `a_voter_goes_up_by_one_number_at_most`, `a_lying_proposer_pays_a_request_for_each_number` |
| 3. The own round, the newest finished version and the kept vote are on disk | `Memory`, `OwnRound`, `Node::keep`, `Node::keep_round`, `Deciding::memory` | `a_killed_voter_never_contradicts_what_it_sent`, `what_a_voter_keeps_survives_or_is_refused` |
| 4. Read, check and write are one step, and nothing is sent before it is on disk | `Node::answer`, `Node::keep` | `a_voter_whose_disk_failed_is_silent_until_it_is_opened_again`, `a_killed_voter_never_contradicts_what_it_sent`, `a_node_leaves_the_trace_of_a_broken_rule_where_the_rule_is_broken` |
| 5. A promise is for one record, list version and round above the own one, and shows the kept vote and the newest finished version, whole | `Seat::promise`, `Term::promise` | `a_promise_holds_within_one_list_version`, `a_promise_covers_every_field`, `nodes_do_what_the_model_does` |
| 6. The version after the newest finished one, with the change of the highest vote shown for it. A sole voter too | `choose`, `is_borne_out`, `Seat::decide_alone` | `a_proposer_checks_what_a_promise_shows`, `a_proposal_follows_the_highest_vote_shown`, `a_sole_voter_is_bound_to_the_highest_vote_it_holds` |
| 7. What a voter checks before it signs, the proposer first. A level needs statements of a majority that it reads it, made for the change after the version below | `Seat::check`, `Attempt::propose`, `Motion::verify_ready` | `a_voter_refuses_a_proposal_that_breaks_a_rule`, `a_voter_signs_one_change_in_a_round`, `a_proposer_obeys_its_own_promise`, `a_change_is_judged_by_itself_and_the_version_below`, `a_voter_signs_a_level_that_a_majority_reads`, `statements_made_before_a_level_was_decided_raise_no_later_one` |
| 8. A majority of one list signed one version, round and hash, and the finished version carries the votes. A finished level carries those statements too, and proves nothing without them | `Attempt::voted`, `Finished::verify`, `Motion::verify_ready` | `votes_of_two_rounds_are_no_decision`, `a_finished_record_proves_itself_to_one_list`, `a_proposer_counts_votes_for_its_own_proposal`, `statements_prove_one_change` |
| 9. Change of the list | Not built. Unit 6 | |
| 10. What a vote for it carries | Not built. Unit 6 | |
| 11. Move to the next list | Not built. Unit 6 | |
| 12. Receipts of one branch, under one list | Not built. Unit 4, and unit 6 for receipts that are carried | |
| 13. Removal of a key | Not built. Unit 4 | |
| 14. No more receipts after the first promise for it, and a cut that covers those shown | Not built. Unit 4 | |
| 15. Old votes for a removal | Not built. Unit 4 | |

**What the later units need.** The text that is signed and the note on disk stay as they are for every record but two types.

| Sentence | What it adds | What is there for it |
| --- | --- | --- |
| 9 | The type of the node list, whose change is one `Edit`. Its acceptances travel beside the edit, so that the hash leaves them out | The hash covers type, subject and edit. The list version is in every vote, promise, own round and finished version |
| 10 | A tail after the hash in the vote text, for this type alone: kept votes, the hash of the table, receipts | The type is written before the tail, so a reader knows whether one follows. Every other vote keeps its bytes |
| 10 | A frozen voter: no promise and no other vote under the old list | The kept vote of the list record says so. It is one more check in `Seat::take_round` and `Seat::check` |
| 11 | A note that says which list the owner's voter moved to, and all votes taken over, in one commit | `commit_noted` takes any number of notes. A note's name starts with its kind, and `Deciding::load` tells the kinds there are apart by it |
| 11 | The list a finished version names, which may be an older one | `Seat::verify` takes the current list. `seat` is the one place that says which that is, and answers `ListVersion::FIRST` now |
| 13 | A tail after the kept vote in the promise text, for this type alone: receipts, each with its list version. The entries of the cut travel beside the edit | As for the vote text. `Promised` and `Proposal` carry them as they carry a motion |
| 14 | A check before a receipt is signed, and one in `choose` for the cut | `Deciding` holds the note of the removal's record, in the same node and journal as the receipts |
| 15 | A filter before the highest vote is taken, in `choose` and in `is_borne_out` | Both take the promises whole |

`ListChange`, `ListProposal`, `Outgoing` and `Cast` in `entry/src/strict.rs` are an older form of sentences 9 and 10 with no round. Unit 6 replaces them.

**No message fits between two steps of a voter.** Every call takes the node by `&mut self`, so the compiler lets no second call in before the first returns (read from code). A clock, a random source, a key and a journal are all a call reaches, and none of them holds the node. The journal belongs to one node, and a second handle on its file is refused as `Locked` (`tests/refusals.rs` in the redb journal). So a message arrives before a step or after it, and never within. The model splits the steps in the traces `torn-promise` and `torn-vote`. Run on real nodes, each leaves its trace at the step where the split would show.

**The bound on rounds.** A voter goes up by one number for each request, so one that lags is brought up. Of three voters one is at number 5, one at 1, and the third is off (measured, `a_voter_far_behind_is_brought_up_and_the_two_decide`).

| Proposer | Calls of `decide` | Trips | Rounds asked for |
| --- | --- | --- | --- |
| The voter at 5 | 1 | 7 | 6, then 2, 3, 4, 5, 6, then the proposal |
| The voter at 1 | 5 | 6 | 2, 3, 4, 5, 6, then the proposal |

The voter at 5 brings the other up by itself. The voter at 1 tells its caller each time that it is outranked, and the caller tries again. No wait is needed between those tries. A vote is under no bound, since the promises of a majority come with the proposal. So a vote brings a voter to the round at once.

**What a proposer that lies can cost.** Each request it sends moves one voter up by one number, for one signature and one commit there. A later honest proposer pays one trip for each number of the gap (measured, `a_lying_proposer_pays_a_request_for_each_number`). A request that goes further costs no signature and no commit. An answer that names a false high round costs the proposer one refused try, since it believes no number it is told. The rate of requests is for the transport to bound.

#### How a version is decided

The voters of the root's owner decide each version of a record by numbered rounds. It is single-value Paxos for each version, with signed promises and votes. `node/src/strict.rs` holds the rules. They are functions from what a voter keeps and one message to what it must keep and its answer. They store nothing, send nothing and read no clock.

1. A proposer asks every voter for a promise in the round one number above its own. When it wants to change a level, it asks each voter beside that what its build reads.
2. A voter's own round is the highest it promised or signed in. It promises a round above that whose number is at most one more, and answers any other with its own round. It shows its latest vote, that vote's motion, and the newest finished version it knows. It signs all but the last two, which prove themselves by hash and by votes.
3. With promises from a majority, its own among them, the proposer proposes one motion at the version after the newest finished one. The motion is the one of the highest vote it was shown at that version. When there is none it is its own, and its own change of a level waits for a majority that reads it.
4. A voter signs when the promises are a majority for this round, when the motion is the one they oblige, when the version below is proven, when it promised no higher round, and when it signed no other motion for this version, list and round. Signing in a round promises the round.
5. Votes of a majority in one round are the decision. The proposer writes the entry that carries it.

A promise covers the record and not one version. So a proposer whose version was decided proposes the next one in the same round, while that is still its own round. A promise, and a round held, count under one list version only.

An owner with one voter signs one vote and writes one entry. Nothing is sent, and nothing else is kept. It still proposes the highest vote it holds first. For a level it signs what it reads as well. When its own chain is forked it cannot write the entry. It then keeps the finished version on disk, and any other designated node may carry it (measured, `a_sole_voter_whose_chain_is_forked_decides`).

| Message | Fields, in order |
| --- | --- |
| `Prepare` | term |
| `Promised` | term, promise (voter, latest vote or none, mark, signature), the latest vote's motion or none, newest finished record or none |
| `Propose` | term, record version, motion, the finished record below or none, promises, the proposer's vote |
| `Voted` | term, vote (voter, mark, signature) |
| `Declined` | term, then one of: the voter's own round or none, the newest finished record |
| `AskReads` | term, the names of the packages in order, the finished record that the change follows or none |
| `Reads` | term, then what the voter reads of those, signed, or none when it reads none |

A term is owner, record, list version and round. A latest vote is record version, list version, round and motion hash. `Prepare`, `Declined` and `AskReads` carry no signature, so the transport must say truthfully who sent a message. Every vote, promise and finished record is checked by its signatures.

A node uses it through six calls. `Node::decide` asks for a motion at a version. `Node::finish` completes what another proposer left. `Node::answer` takes a message. Each returns a `Step`: messages to send, and an `Outcome` when there is one. `Node::newest` gives the newest finished version. `Node::waiting` lists every version that waits, with its motion, its round, since when, and which voters did not answer. `Node::carry` writes the entry for a finished record whose proposer could not. No call has a timeout. A caller that wants to try again calls `decide` again, and waits a random time first so that two proposers do not keep outranking each other.

**A voter judges a change by the change and by the version below it, and by nothing else.** After a promise a refusal could leave the version half decided for good. So no voter refuses a level because its own build does not read it. `Node::willing` guards only what a node asks for itself.

**A change of a level carries who reads it.** The proposer asks the voters what they read, and each signs the greatest major of each package asked for. The change carries such statements of a majority of the voters, and each must reach the new level. Everybody checks that, voters before they sign and receivers before they accept. A change without them is refused as `NotReady`, whoever voted for it.

- **They stand outside the hash of the change**, as the acceptances of a list change do. So the same change with other statements is the same version, and votes for it add up.
- **A half-finished level is carried onward with the statements it came with.** Whoever finishes it asks nobody, and may read nothing of it (measured, `a_half_decided_level_is_finished_by_voters_that_do_not_read_it`). A promise that shows a level without its statements is not counted.
- **A statement is for one change.** It names the finished version that the change follows. It counts for the change after that one and for no other, so what a build said before a level was decided raises nothing after it (measured, `statements_made_before_a_level_was_decided_raise_no_later_one`). A later try for the same version uses it again, for every level it covers.
- **A voter is shown the version below.** It checks that this version is finished, since it may not know it yet. When it knows a newer one it signs nothing and answers with that (measured, `a_voter_speaks_only_for_the_change_that_is_next`). So a proposer asks only once the version below is finished (measured, `nobody_speaks_for_a_change_that_follows_an_open_one`).
- **A statement says what ran when it was signed.** One that an older build made does not reach a newer level, so that voter is asked again after its upgrade (measured, `a_statement_says_what_ran_when_it_was_signed`).
- **A build that is put back after it signed takes nothing back.** Its voter still votes, and holds the package once the level is decided. So does a voter that never stated it.
- **A voter answers only the proposer of a round on that root's level.** It answers for the packages it is asked about and signs nothing else.
- **`Outcome::NotReady` tells the proposer** which voter does not read the level, and what it reads. `Node::waiting` lists it among those that are missing.

**What a message costs.** A node takes a small multiple of a message's bytes to read and check it, and what its answer carries. A request for a promise costs its own bytes and those of the answer, and stores only the round (measured, `a_small_question_costs_what_its_answer_carries`). A vote stores the change once. A list of votes, promises or statements may hold no more than the list has voters and one for each. The names are checked before the first signature, and one signed text is held at a time. So the bound comes from the list, and no number is fixed (measured, `tests/message_cost.rs`, from 4 kB to 8 MB for each kind of message and entry). It checks at most one signature of each voter in each list, and each covers a text that names the subject.

**On disk before it is sent.** For each record it voted on, a voter keeps the round it promised with its list version, its latest vote with the motion and the time it first voted for that version, and the newest finished version. The round alone moves far more often than the rest, so it has a small note of its own. The other note is written again only when the vote or the finished version changes. Both are sealed with their own hash, and the higher round of the two counts at open. A note that does not read stops the node at open. A note is replaced in one transaction, and the message is handed out after it. A failed commit may be on disk whole or not at all. So after one the node answers no voter and asks nothing until it is opened again. `tests/strict_kill.rs` kills voters on disk before and after every commit.

**Every signature is counted.** A promise, a vote and a statement of readiness each carry a mark: which start of the voter made it, and which one of that start it is. A start is random and new at each open of the journal. The count is a note of its own, one for each start that signed, and is committed with what was signed, before anything leaves (measured, `every_signature_counts_one_and_every_start_has_a_name`).

- **A voter that was put back is told.** A message or an entry may show it a signature of its own that its journal does not count. To the message it answers `Outcome::Forgotten` with the mark and sends nothing. The entry stands as on every other node. In both cases `Node::forgotten` names the mark (measured, `a_restored_voter_is_told_by_its_own_signature`). The signature is checked first, since anybody can write a mark.
- **A crash is no rollback.** A signature that was not committed never left, so nothing can show it (measured, `a_signature_that_never_left_is_no_rollback`, and in the random histories).
- **What it does then is not built.** `Node::forgot` in `node/src/node/deciding.rs` is the place for unit 6. Until then such a voter answers whatever does not show it such a signature.
- **An entry needs no mark.** Its number in the chain and the hash of the entry before are signed. So a receipt of a voter that was put back forks its chain, and the fork shows it. `Outgoing` and `Incoming` have none, since no node signs them and unit 6 replaces them.

**What each decision does to state.** The newest decided version of a record rules each field it sets. A relaxed change to that field is accepted and takes no part, whatever it names and whenever it arrives. Fields that no decision set stay relaxed. A decision counts while its carrier is held for a fork or a lapse, since the voters made it.

**A field that moved while votes were gathered changes nothing.** Versions order a strict record, and heights and names in a strict change decide nothing there. A caller that must not overwrite what it did not see names the version after the one it saw.

**Two carriers of one version.** Any designated node may carry a finished record. Once a later version is known, every carrier but the one lowest in its chain is refused as `StaleRecordVersion`. This is the same on every node.

| Voters | Version | Signatures | Trips | Messages | Journal commits |
| --- | --- | --- | --- | --- | --- |
| 1 | any | 2 | 0 | 0 | 1 |
| 3 | first | 5 | 2 | 4 | 4 |
| 3 | next | 3 | 1 | 2 | 3 |
| 5 | first | 7 | 2 | 8 | 6 |
| 5 | next | 4 | 1 | 4 | 4 |

The table counts the least majority, and the signature of the carrying entry (measured, `what_a_decision_costs` in `tests/strict.rs`). A trip is a message to the voters and their answers. The commits are those of all nodes together.

A level costs more by what the voters state.

| Voters | Level | Signatures | Trips | Messages | Journal commits |
| --- | --- | --- | --- | --- | --- |
| 1 | any | 3 | 0 | 0 | 1 |
| 3 | first | 7 | 2 | 6 | 5 |
| 3 | next | 5 | 2 | 4 | 4 |
| 5 | first | 10 | 2 | 12 | 8 |
| 5 | next | 7 | 2 | 8 | 6 |

The question goes out beside the request for a promise when there is one. For the next level the proposer still holds its round and needs no promise, so the question is a trip of its own.

### Journal

```text
start()              count one more start, durably
commit(batch)        store every record or none, durable before it returns
commit_noted(batch, notes)
                     the same, and keep, replace or remove notes, all in one step
entry(id)            one record
at(chain, number)    every record at that place, and more than one is a fork
top(chain)           the highest number stored
chains()
forks()              every place that holds more than one entry
set_aside()          every record that is not on the accepted shelf
notes()              every note, ordered by name
```

A `Record` is a `Durable` and a `Shelf`. The shelves are accepted, quarantined and held. The journal stores and indexes. The node judges. Reads go by id and by place, so nothing loads the whole history.

A `Note` is a name and a value that the node may replace or remove. It holds what a voter must remember, and where a walk goes on, which are no entries. `commit_noted` is the only way to write one. So one rule is kept in one place: a note is on disk together with or after every entry that was handed over before it. A store that gathers entries for one flush writes them out with the next note. The redb journal keeps notes in a table of their own. That is layout 7, and a file of any other layout is refused by name. Layouts 3 to 5 were given to forms that were built apart, and the changes in some of them did not name their transaction. Layout 6 was given to receipts that name removals and, apart from them, to the notes of walks.

### Node

`Node::receive(bytes)` answers with a `Verdict`.

| Verdict | Meaning | Kept as |
| --- | --- | --- |
| `Accepted` | Every check passed. | accepted |
| `Withheld` | The header continues its chain and its signer is named. The node does not hold the content. | accepted |
| `Pending(Awaiting)` | Its evidence has not arrived, the content of its evidence is not held, or nothing permitted names its signer. It is never displayed. | quarantined |
| `Unjudged(Missing)` | This build cannot judge it. | quarantined |
| `Unjudged(Missing::Transient)` | A transient entry. It is held in memory for its lifetime by unit 7, which is not built. | not kept, never journaled |
| `Held` | It sits past the fork of its chain and receipts do not cover it. | held |
| `NotInForce(Lapse)` | The statement it rests on was removed before it, had not started, had ended, or is itself past an uncovered fork. | held |
| `Forked(Fork)` | It shares its number with another entry. | held |
| `Duplicate` | Already held. | no change |
| `Refused(Refusal)` | It breaks a rule. | held, as its header would be. Not kept when it does not decode, when its link is broken or when its chain is not known. A lent write that nobody accepted waits in quarantine. |

A `Fork` names a key, a chain and a number. It has no field for a cause.

`Node::head(chain)` answers with `Unknown`, `Current`, `Behind` or `Forked`. A copy cannot be read without its standing, so a copy that ends early is never shown as current.

A node's own write passes the same checks as a received entry. Nothing is written unless it is accepted.

A writer is a designated node of the root's owner on the list the founding names, or a node that a statement lets act, or a designated node of a principal that holds a grant. Everything wider answers with the `Missing` unit it waits for.

`Node::standing_of(entry)` gives the verdict of an entry the node holds, whether it is provisional, and an entry whose content it lacks for a full answer. `Node::held(root)` gives the same for each held entry of a root, and lists nothing that waits in quarantine. An entry is provisional when it is accepted by this node's clock alone, or while an entry a removal names is not held. `Node::expire()` reads the clock and judges again what the clock decides. The node calls it at each delivery and each own write. `Node::audit()` compares the node with the standing function applied to its journal, and a correct node returns nothing.

### State by field

A node keeps the state of every subject it holds accepted changes of, in an index it rebuilds from the journal at open (read from code). A change names, for each field it sets or deletes, the entries its writer had seen there. A removal names entries for the whole subject. The rule:

1. A change that names an entry for a field replaces that entry in that field. A removal that names an entry replaces it in every field.
2. A name counts only within its root, type and subject.
3. What no accepted change replaces is current. When all that is current agrees, the field shows that value, or absent. Otherwise it shows a `Collision`. Equal values agree, and so do two absences.
4. A collision is one ordered list of alternates. An alternate is a value or an absence, with its entry id and its height. An absence is a delete of the field or a removal of the subject.
5. The list is ordered by height, then by entry id compared as bytes, the greatest pair first. The first member is the one displayed. So a delete at height 3 against a stale value at height 1 displays as absent.
6. A name of an entry the node does not hold is kept, so the entry is replaced when it arrives. An entry that leaves the accepted shelf leaves the state.

**The writer states the height.** It is one more than the greatest height among the entries the change names for that field, and 1 when it names none. A removal's height is one more than the greatest among all it names. Deletes and removals count. A name of an entry that did not touch the field, or that the writer does not hold in full, adds nothing. Above the maximum of an unsigned 64-bit number the height stays at the maximum. `Node::write` computes the height and replaces any height in its draft. Readers use the stated number and never compute it, so a node that holds a named entry as a header alone displays what a full node displays.

**A wrong height is accepted.** Only some nodes hold the named entries and could check it, so a refusal would make nodes disagree. Height decides only which member of a collision is displayed. It never decides whether a collision exists. The consequence is that a writer can push its own value to the front of a collision by stating a great height. It could already do that with a private line of writes. The other members stay in the list for a person to settle.

**A stated maximum is permanent for that field.** A change above the maximum states the maximum again, so once one writer states it, every later change that names it does too. From then on height no longer separates a new change from a stale one there. A collision between two changes at the maximum is ordered by entry id alone, so a stale write can be displayed above several honest later ones. Both stay in the list. Nothing lowers a height again, and no rule here undoes the push.

So state is a function of the set of accepted entries. `the_same_entries_give_the_same_state_in_every_order` in `tests/merge.rs` delivers one set of eleven entries from three writers to fresh nodes in 200 seeded orders, and five of them in all 120 orders, and every node shows the same (measured). In 100 of the 200 orders the node gets three replaced entries as headers alone, and it shows what a full node shows, heights and order included (measured). A read looks at one field's writes and the subject's removals, never at a chain. The `Journal` trait is unchanged.

`Node::write` names what its draft names. `Node::write_seen` names every entry the node shows as current for each field, so it replaces what its writer saw and settles a collision it saw.

The votes of a strict change cover its edit with the heights. The carrier writes the edit as it was voted on.

#### What Merge does not decide

- **Whether a subject is complete.** A header hides its subject by design. State is exact for a subject only when every change to that subject is held in full. The section on walks says how a node knows, and `Node::shown` answers with what is lacking.

#### What a claimed number costs

A quarantined entry can claim any number in its chain, and any key can send one. An entry leaves quarantine only after the one before it. So the load at open stops at the first number the journal does not hold, and adds the set-aside list. A head and a signer's latest receipt are read from indexes over the entries of named chains, and the journal's top is never read. `tests/cost.rs` counts journal reads and finds the same count for a claimed number of 2^62 as for a small one (measured). Once checkpoints (unit 8) let a chain start later than 1, the rebuild starts at the cut the chain links to.

### Levels

A type's version is the major of the package that defines it. A root has one level for each package, so two types of one package have one level between them (read from code). There is no other place a level is kept, so they cannot come apart. The rule:

1. The level of a package under a root is the greatest major that the root's founding or a level decision names for it. The standing function says which entries count: every one it permits, held or not. An entry that waits, that is refused or that is held as a header alone says nothing. The founding of a thing names the package of the thing's type. A package that nothing names has no level, and nothing of it is shown or written until a decision names it.
2. A change says at which major it was written. A change above the level is kept and passed on, shows no value and replaces nothing. It becomes current when the level reaches it, and nothing is written then.
3. A change below the level still counts. It keeps its own shape, and what the node shows says which shape that is.
4. A change never replaces one written at a higher major, even when it names it.
5. What a migration wrote takes part only when its own major is the level, or was named by the founding or by a decision.
6. A decision that counts is never undone by a lower one.

**The level is a function of the entries held.** `Levels` in `node/src/level.rs` judges nothing. It asks the standing function whether each entry is permitted. The shelf does not say, since a refused entry is held. `reference::level` in `myko-proof-slice` is the plain form. It applies the standing function to the whole set, reads no shelf, and shares no code with the node's index of levels. The order tests and the random histories compare the two after every delivery and after every restart.

**A level decision is a strict change.** It is one record for each root, of the control type `myko-control/Levels`, with one field for each package. One decision can name several packages, and they rise in one step. Its proof is a form of its own. It holds the decision and what a majority of the voters reads. Every other change keeps its bytes. The edit and that proof name no shape of a package, so a node of any version that knows this form can read the decision that leaves it behind. `Control` in `myko-entry` holds the form and a vector.

**The voters decide a level, whoever carries it.** A decision needs the signatures of a majority of the owner's voters over that one edit, and signed statements of a majority that they read it. A node that acts for the owner may carry it, by its designation or under a statement that covers the control type, and its own signature decides nothing. A grant of an ordinary type covers no control type. Votes on a later node list wait for the unit that changes the list (unit 6). So today no voter can be removed, and a decision that names such a list gives no level.

**A decision outlives what carried it.** The carrier's chain can fork, or the statement it wrote under can end or be removed. The decision is held then and still counts, because the voters made it and their votes are in it. If it did not count, a fork or a removal would take a level down.

**The subject is the same at every level.** State leaves the major out of a subject's name, and out of the names of an edge's two ends. A change that names one package at two majors is refused.

**Equal bytes in two shapes do not agree.** Five can be dollars in one shape and cents in the next. So they are two members of a collision. Two absences agree at any level.

#### What a node writes

`Node::write` takes a change only in the shape of the level. It never changes the major a draft states, since only the caller knows what shape the bytes are in. `Node::decide` asks only for a motion in that shape too. When the level rises while votes are gathered, the change is carried in the shape it was decided in, and reads as `Shown::Older`.

**A grant covers a type at every major.** The major that a grant names is kept in its bytes and compared with nothing, so a grant holds on when a level rises. It lifts no level: a build that does not read the level writes nothing, whatever it was granted. Each form of a control type is a type of its own, and a grant of one covers no other.

#### Migration

`Node::migrate` writes each current value of a package as the new major has it, through the readers in the node's `Build`. The new values name the old ones and sit above the level, so nobody sees them until the level is published. That is one decision, so all of them become current at once.

- **It needs the owner's authority over the whole package.** The roadmap has "a node acting for the owner" write the values. In this build that is a designated node. A node with a grant is refused before it writes anything, since a grant can cover some types of a package and not others. Nothing marks a migration's entries as allowed. Each is judged as any change of its signer, so one signed under a grant stands only inside that grant. A node that acts under an acts-for statement cannot run one yet.
- **There is one migration for each root, package and major.** Its id is a hash of the three. The old major is not in the id. Each value states its own major, and a migration that began at one level can finish at a later one.
- **Each change of a migration has an id too.** It is a hash of the migration's id and, for each field, its name and every entry the value is made from. So it covers the root, the package, the major it goes to and the source. The change carries the first 16 bytes as its group. A reader works the same hash out from the change alone, and so tells a migrated value from one that a person or a program wrote. The same run twice gives the same ids.
- **A migration replaces an earlier one that was never published.** Its changes name their source, and what the earlier migration made from that source. A node that never held the earlier values cannot name them. So rule 5 leaves them out for every reader, whoever ran which step and wherever it stopped.
- **It can stop at any point.** Run again, by the same node or by another that holds what was written, it writes what is left. Two nodes that ran it apart wrote equal values, since a reader is a pure function, and equal values agree.
- **A collision stays a collision.** Each of its values is migrated by itself. Two values at one height can change places in the order, since the order then falls to the entry id.
- **A value changed while it ran is migrated again.** The new entry names the migrated value that is out of date, and only a value that carries the migration's group can be out of date.
- **Once the level is there it lifts what arrives late.** A value in an old shape, in a field that has none in the new one, is migrated when the migration runs again. One that arrives beside a value in the new shape collides with it, and is for a person to settle. That holds for the second of two concurrent late values too, when the run stops between them or the second arrives after it.
- **A source that is held is out of date.** A removal or a fork can hold the entry a value was made from. Run again before the level is published, the migration takes the value that came back, or takes the migrated one back when none did. Once the level is published, the migrated value stays, since it is the owner's own entry. The value that came back collides with it in its old shape, for a person to settle.
- **It writes nothing when it cannot finish.** All values are read before the first is written.
- **A node can hold the decision before the migrated values.** Until they arrive it shows `Shown::Older` for a type whose values it lacks beside new values of another type, each with its shape.
- **A node that lacks an earlier level decision can show another old value until it catches up.** A migrated value below the level takes part only when a decision the node holds names its major.

`Node::draft_levels` drafts the decision. It refuses while values are left to migrate, when this build does not read the new major or does not state that it does, when the level would not rise, and when it would break what one package needs of another. An owner whose build has no reader can raise a level by hand with no migration. The old values then show as `Shown::Older`.

**A level needs a majority whose builds read it.** Each of them signs that, and the decision carries it. So every receiver can check it, and refuses a level without it. A voter votes for a level that its own build does not read, and holds the package from then on. A node asks only for a level that its own build reads, and `Node::willing` refuses any other with `LevelRefused::NeedsNewer`. A build reads a package as a whole, so this covers every type in it. `Build::opaque` hands out bytes and does not know what its caller reads. So it states the majors with `Build::reading`, and drafts, asks for and signs a statement of nothing above them. Without a statement the answer is `LevelRefused::Unstated`.

**`Node::ready` says what is in the way.** Each designated node says which majors it reads, with `Node::state_reads`. For each package `ready` gives the level, the major it can rise to, and each designated node that keeps it from the newest major any of them reads, with what that node last said. One that has said nothing is listed as such. `Mesh::raise_when_ready` migrates and publishes for a test.

#### What a node does that cannot read

- **A type above what it reads.** The node holds that package under that root. It keeps every entry whole and passes it on, answers `LevelReading::Held`, shows `Shown::NeedsNewer` and writes nothing of the package. It serves all the same, other packages included.
- **A control type it does not read.** Every node must judge by a control type. So a strict change of one that the build does not name stops the node from serving that root. `Node::unread` names it. A relaxed one stops nothing, since one writer could then stop every older node.
- **A field it does not know.** The node keeps it and passes it on. `Node::unknown_fields` names it.

#### What Levels leaves to others

- **A program states its `Build` when it opens a node.** `Build::storing` reads no package. `Build::opaque` hands bytes to a caller that reads them itself.
- **A program decides the first level of each package it stores.** A principal's own root gives none, and a thing's founding gives one.
- **A level waits for every holder.** `Node::ready` counts the owner's nodes, each node that a statement names, and the nodes of each principal with a grant. Each can state what it reads, whatever its grant covers. A partial copy can lack a holder, so its answer lists gaps, and a level is raised only on an answer without one.
- **A header alone hides a decision.** A node that was refused the content of a level decision does not learn the level, as with any change.
- **Two majors that declare one shape are not joined by the node.** A node that reads the first is held at the second. A type crate's `stored-types.txt` avoids it: its major rises only when a stored shape changes, and `Build` states that major (see `myko::stored`).
- **Publishers are not pinned.** The level record names packages and no publisher.
- **A reader maps one field to itself, or takes it away.** A major that splits or joins fields needs a wider reader. One that renames a field keeps the old name as an alias.
- **The rule set version is not in the level record yet.** There is one rule set.
- **A type that moves to another package is not built.** Its values stay under the package they were written in, and no migration takes them across.
- **Two level decisions that race are ordered.** They are two versions of one record. The later one is voted on over the earlier, and a voter refuses it when it lowers a level that the version below decided.
- **A dishonest majority can still name a level that no build reads.** Its voters sign that they read it, and nobody can check that. Every node then holds that package under that root for good. No data is lost, since every entry is kept and passed on. The way out is a new root.
- **A level that is half decided when the list changes may wait.** Its statements are by voters of the older list. The next voters are obliged to it and must show statements of their own majority. Until that many read it, the record of levels stands still (inferred, since no list can change yet). Unit 6 must judge the statements by the list of the vote that obliges, or put the list in the statement.

### Walks

A walk copies what a node wants of a root from one other node. It is a function from an ask to a reply on `Node`. It reads no clock, opens no connection and needs no runtime.

```text
want(root, parts)          what this node copies from now on
walk(root, source)         start a walk from the node with that key
walk_within(.., limits)    the same, with what the source may cost
ask(walk, space)           the next ask, or nothing when the walk is done
serve(asker, ask, space)   the source's reply, of about that many bytes
take_reply(walk, reply)    take what it brought
gaps(root, part)           what this node knows it lacks of one part
missing(root)              the same for each part that it wants
newest(root)               one hash of its newest entries and of what it wants
stop_copying(root)         take nothing more, and keep what is held
```

A part is everything, the open evidence, a scope as a grant has it, or an entity with all it contains. A server, a phone and a browser differ in their parts and in nothing else.

**Which roots a node keeps.** It keeps entries under a root that it founded and under one it was told to copy with `want`. For everything else the answer is `NotCopied`, before the signature is checked, and nothing is stored. A grant brings no root in, since anyone can found a root, list any key in it and sign that key a grant.

Taking up an invitation is a call to `want` with the root that the invitation names. For a grant that is the root shared. For a lent node it is the root of the lender, and the offer itself sits under the borrower's root. So a node refuses an offer, although it copies the root it sits under, until it copies the lender's root and holds the lender's founding, which says who may sign the offer. A walk of the lender's root brings the founding when the lender lets this node read there. Else the invitation has to bring it. The next walk of the borrower's root from the lender's node then brings the offer. The borrower's other nodes take the offer from the first one, since a node of the owner gave it. They take the founding once the owner accepted the offer. Until then nothing but the offer names the lender.

The founding of a principal comes in without a call to `want` in three cases: a founding that is kept names it as the owner, a permitted grant names it, or an offer that was taken names it as the lender. That is one entry for each. How a node hears of a new root of its own owner is not built.

**What a source gives.** A source judges each ask by the statements that stand at it then. It gives content only where the asker asked for it and may read it, and where the source itself may read it or wrote it. Every other entry of a chain it tells of goes as a header. Open evidence goes to every reader. It is the foundings, receipts, removals, acceptances and level decisions. A grant goes whole to its holder, and to a node that holds a write under it and cannot judge the write. `Part::Mine` is what a source must give for being about the asker. Each ask names it. A source that does not know whose node the holder of a grant is leaves that part open and no other. So each later walk asks again, and the holder gets its grant once the source knows. The gaps of `Part::Mine` say so, and `Node::missing` leaves them out, since they change no answer.

**What a walk tells of another root.** An ask, an answer, their number and the end of a walk do not depend on what the node holds of another root (measured with twins that differ only there, `tests/walk_tells.rs` and `tests/walk_hostile.rs`). Three things stay open. Each is of a principal that the root names, and each is accepted:

- The root has a grant to a principal, and the asker holds the principal's founding by the principal's own root. Then the asker does not ask what the grant rests on. A source that knows of the grant sees that no ask comes, so it learns that the asker holds the founding (measured, a whole asker sent one ask where its twin sent two). To close this a node would note through which root each founding came, or ask about every grant in every walk.
- A voter of a lender signs an offer to lend a node. The asker takes it only when it copies the lender's root and holds its founding, so its next ask tells whether it does (read from code). That is how an invitation is taken up, so it stays. An offer that somebody else signed is not taken from a source that is no node of the owner, and tells nothing (measured, `tests/walk_tells.rs`).
- What rests on an offer that a voter of the lender signed stands otherwise at an asker that holds the lender's founding (measured, the same tests). Such an offer counts as the root naming the lender, also before the owner accepts it. Only a node of the lender can make one, so it can ask about its own principal and no other. To hold back what rests on the offer would make true offers wait for something that nobody can tell. What rests on an offer that somebody else signed tells nothing.

The docs of `standing` list each place that looks up something which can be held through another root. The rule is the same for all. What this root says comes first, and then who that is.

**What an outsider learns.** One reply, `Nothing`, answers for a root that does not exist, that the source does not hold or may not serve, that the asker may not read, and for an ask that is malformed. A reader of a part learns from headers how many entries each chain has and when a key started again. It learns no subject, type or reader. A part it was not granted is left out of the reply in the same way as one that does not exist.

**How a node knows that its copy is complete.** Each answer is as of the entries the node holds. A header that it holds without its content may hide a change. So the node keeps two facts of each such header: that it is outside a part, or which entity it changes and where it places it. Both are about one signed entry and stay true whatever happens later. A header that neither explains is a gap. So is an entry that a receipt names and the node lacks, and one it cannot judge. No number explains an entry past a fork, so there each fact names the entry by its id. Only a node on the owner's list is believed about what a header hides. Entries from anyone carry their own proof. An answer with no gap holds all that comes before any entry the node knows of. What no source it walked had seen, it cannot name.

**No source is taken to be current.** An earlier version of Walks took a node of the owner to have seen everything. A review showed two faults of that. A source that lacked one entry gave nothing of a part, and a source that was behind had an asker drop what was newer. The premise stood in eight places, and each is gone:

- A source gave an entity's members only when its own copy was whole.
- A source said up to which number it had given a part whole.
- A source said that its members were different, and the asker took its list.
- The asker noted such a number, and a list of members with a version that only went forward.
- The asker noted as outside what the source did not name.
- The asker dropped what had moved out by the source's list.
- A narrowing dropped content because the source was known to have had it.
- An asker's own newer move was a gap until a source agreed with it.

Now a source answers from the entries it holds, entry by entry. It does not say how far it is, and the asker does not need to know. For each chain that a statement by number is about, the source names its own entry at the last number and the one before the first, at about 200 bytes each. The asker takes what is said of headers that it holds only up to an entry that both hold. Below a fork a chain is one line, so both then speak of the same entries. What is said of entries that it does not hold is kept apart, with the entry that a receipt names, and explains no header that comes later. So a header of another branch stays a gap until a source that has that branch explains it (measured, `tests/walk_written.rs`).

The same premise let a reply speak for more than it was asked. Two walks can run at once. A reply could be on its way for a set of members while the other walk made that set larger, and it was then noted for the larger one. A fact about one entry says the same whenever it arrives.

**An entity that moves.** Five rules hold in whatever order the moves are seen.

1. A node that wants what an entity contains follows every entity that any entry it knows of ever placed in it, at any depth.
2. It fetches the whole history of each and goes on fetching after it moved out.
3. It decides what is contained now from its own entries, and takes no source's opinion.
4. A source says of each other entry which entity it changes and where it places it, and that stays true whatever the source has not seen.
5. The answer is complete when every header is explained and every followed entity's history is held.

What moved out goes on costing its changes. A build that does not know what places an entity in another cannot answer what one contains, and always has a gap there.

**How a walk ends.** From a source that holds something the asker lacks and may read, each walk brings it, however small the room. A reply holds at least one entry, or says something of at least one header. `Walk::end` says why a walk is over.

- `Through`: the source was asked for all that was lacking when the last pass over it began. `Node::missing` names what it did not give.
- `Refused`: the source answers nothing of the root.
- `BrokenOff`: the node went past something that it did not take and was not given again, or it was told to copy nothing more. No fault of the source shows.
- `RoomTooSmall`: what the source gave did not fit in the room for what may change nothing here. No fault of the source shows. The end names the room to walk with next. That is at least twice what there was, so a few walks find the one that would do. Until then `Node::gaps` has `Gap::NoRoom` beside any other gap. It is no gap by itself, since anyone can give what nothing speaks for, and that must make no complete answer unsure.
- `Slow`: the replies that may bring nothing were used up, and the source only got a little further in numbers that a receipt names. It has too little room for a reply, or it does not answer as it should. The asker cannot tell which, so the end names both. It says how many of the numbers the walk got through, how many are left, and whether the next walk begins further on. That is looked at once, when the walk ends, since a source can take back what it said. When the next one begins no further on, a higher `Limits::idle` helps, that of this walk and what is left together, or more room.
- `ReadingTooSmall`: the replies that may bring nothing were used up by the pieces of long ones, or by replies that did not fit in `Limits::reading`. That is a limit of the asker and no fault of the source. The end names the `Limits::reading` to walk with next, about twice what there was.
- `Fault`: the source does not answer as a node does. It names what the source did. Another one is worth asking.

**What a walk may cost.** Two lists of bad replies came before this rule. Each had a price for every line, and each time a source found a reply that no line named. The list rested on one premise, that the kinds of replies can be known. They cannot, since the source makes them. So the price now follows what the asker holds after a reply, and not what the reply was.

> Each reply costs one of `Limits::idle`. It gives that one back when the asker holds a new entry after it, knows something new of a header that it holds, or has one of its own questions behind it. An entry that counts gives one more. What is kept and does not count takes its bytes from `Limits::unproved`. A long reply is read in slices of what half of `Limits::reading` holds, and each slice costs as a reply does. So a source that gives a great many things that are nothing loses the walk before the next slice is read.

An entry counts when its signer may write there and nothing speaks against it. So a walk takes no more replies than this sum, whatever the source sends:

- `Limits::idle`, 1,024 if nothing else is said
- twice the entries it gained that count
- the entries it kept that do not count, which all fit in `Limits::unproved`, 8 MiB if nothing else is said
- the headers held here that a node of the owner explained, each once for a part and once by what it changes. The asker keeps that for good. What any other source says earns nothing
- its own questions, each once in a pass and in at most three passes. They are the chains and the headers that the asker holds, and for each number that a receipt names the whole run up to it. A part of such a run earns nothing

Three guards before this one shared a premise, that what is new is limited. It is not. A receipt can name the number 2^62 of a chain that nobody holds, and a node of the owner can say something new of one more entry with each reply. The asker keeps only how far it was told of each part without a break, in one record for each chain that a receipt names, and it earns nothing. So the length of a walk does not follow a number that is written (measured with 2^20, 2^41 and 2^62, with nine ways to go slowly, `tests/walk_written.rs`). An honest node of the owner with little room loses nothing by that, unless the asker follows an entity and may not be told what each entry changes. The next walk goes on after what it said of the run.

`Walk::settle` says the rule, and every reply passes through it. The disk grows by what was gained, by `Limits::unproved` for each source over all walks and restarts, by one note for each chain that was left out, by one for each chain that a receipt names and that is not held, and by one place. A walk that is open keeps as much again as `Limits::unproved` in memory. The transport sets how long one reply is.

`tests/walk_hostile.rs` has a source that draws every field of every reply at random, and signs with the keys of a reader, of two that lost their right to write, and of strangers. In some histories it answers as a node of the owner. It also names a person whom the asker knows by another root, in grants, offers to lend, contents and changes. A twin of the asker that lacks the other root sends the same asks and gives the same answers. Histories 71,000,000 to 71,019,999 ended with no failure (measured). They took 493,377 replies, at most 364 in one walk, and 158,960 answers were compared. For a source that is not believed, the notes on disk came to at most 75 percent of what the rule allows, and the memory of a walk to at most 47 percent. An honest walk afterwards was whole each time. `tests/walk_honest.rs` has sources that answer as a node does, in rooms from one byte on, with 3 replies that may bring nothing. Histories 72,000,000 to 72,019,999 ended with no fault of the source (measured). 4,891 walks ended since the room was too small and 783 since the source was slow, and said so. A node that took the room it was told needed at most 9 walks in all.

**Who may write.** `Engine::right` answers it for an entry before anything is kept.

- Yes: the signer is a node of the owner, or a statement that is in force there lets it write.
- No: something names the signer, and nothing will let it write at that point. A grant to read is such a name. So is a grant to write whose removal names the last entry that it leaves, for all that comes after that one.
- Lapsed: what let the signer write was removed or ended, by all that is held, and only something that is not here could say otherwise. A removal that names no last entry is such a case, since a receipt that comes later can say that work was finished. An entry of such a signer takes room and earns nothing. It is no gap, whoever gave it and whenever it came, and `Answer::left_out` names its chain. When something comes that gives the right back, it is a gap again.
- Open: nothing names the signer, or what names it is not in force yet. An entry of an open signer takes room and earns nothing. It is a gap only when a node of the owner gave it.

An entry of a signer without the right earns nothing and is not kept, whole or as a header. The asker keeps one note for the chain, with the signer and the furthest entry that it was given. Such a chain is no gap, and `Answer::left_out` names it. When its signer gets the right, the chain is a gap (`Gap::Behind`) and the next walk asks for it. The note goes when all that it is of is held.

**A removal in the middle of a walk.** A removal is judged like any other entry, at once. From then on the entries past the last one that it leaves count for nothing. Those that came before it stay on the disk and are judged anew. Those that come after it are left out, or take room when the node cannot tell yet on which side they are. The entries that it leaves still come and count. The walk goes on and ends `Through` (measured with the removal after each of the first 8 replies, `tests/walk_rights.rs`). A receipt that names a removal which the node does not hold is a gap (`Gap::Removal`) until the removal comes. A signer that held a header alone names it in the same way, whatever it is. Such an entry can lie outside every part that the asker wants, and then no honest source gives it or its chain. So the asker asks for it by its id, and the gap ends when a node of the owner says that the entry is no evidence. Before that, a node could be unsure of all its parts for good, in 4 of 30,000 random histories (measured).

What is left to trust. A writer that is permitted can sign without end, and each entry is one that the asker wants. A node of the owner can name signers without end. A caller that asks many sources gives each its own room.

Nineteen kinds of sources that lie on purpose, and a mix of them, ended every walk within the same bound (measured, `tests/walk_liar_histories.rs`). A slow source, one that restarts and one that holds a part only are never at fault (measured, `tests/walk_histories.rs`, with 12 replies that may bring nothing).

**A walk that stops.** A source keeps nothing about an asker. An asker works out each ask from what it holds. So a walk cut anywhere goes on in a new one and is given nothing twice.

After each reply the asker also notes where the walk goes on. That is after a chain, or at a header it asks about. The note holds what the asker found out by itself. The note is one small record for each root and source, in the notes of the journal, and the end of the walk removes it. So each reply that was taken counts, also when every walk is cut after one reply and when the node was stopped in between.

- What is held does not say where a walk was. A chain with nothing new looks the same before and after it was asked about. An asker without a note could begin at a chance place, and then only most replies count. So the note is new durable state (inferred).
- A reply that ends inside a chain moves the walk past the chains before that one. It stays before a chain with an entry that the asker did not take.
- The first walk from another source goes on where the furthest one from a node of the owner is. From then on each source has its own place. So a chain that only one source has is asked for from that source, and a source that never comes back hides nothing.
- A walk that went on in the middle goes to the end and then once through all of it. Only then is its end `Through`. That second pass costs as much as a walk that brings nothing. It can be cut too, and the next walk goes on in it. So walks that are cut after every reply come to `Through`, after as many replies as one whole walk and one that brings nothing (measured, `tests/walk_cuts.rs`). `Walk::is_resumed` then says that the pass began in an earlier walk, so what came to the source since needs one more.
- The place also says which parts each reply so far called known from the founding on. The place of a source that is not believed says that of none.

With 1,000 chains, replies of 4,000 bytes and one entry in each chain, a walk that was not cut took 417 replies. Walks cut after each reply took 417, also with a restart after each. With two sources in turn and a restart after every 5 they took 457. What was held was the same, byte for byte (measured, `tests/walk_cuts.rs`).

**A walk and the voters.** An entry that a walk brings goes the way of any other. If it carries a decided version, the node takes the version as one that was decided here. `Node::newest` answers it, no vote of this node goes to another change at it, and an open try for it ends without an outcome. Only a try in a round that led to that version keeps its round, since the next version can be proposed in it. The caller of `Node::decide` reads `Node::newest` or `Node::waiting` after a walk to learn that its try is over. When late votes then finish the version once more, the outcome has no entry, since one carries it already. Promises, votes and notes are no entries, and no walk gives them. So a version that no entry carries does not come by a walk. That is so when the chain of the proposer forked, since such a node writes nothing. `Node::decide` then answers with no entry, and another voter has to carry the version with `Node::carry`. When the chain of every voter forked, only a new key helps (read from code, met in 1 of 30,000 random histories). A reader who may not read the record gets the header of the entry that carries the decision, and nothing of the record or its votes.

**A part that changes.** A wider part fetches the content of headers the node has already. A narrower one asks for less from then on and drops nothing, since no node can tell yet how many others keep a copy. `Node::stop_copying` ends the copying of a root, forgets what was noted of it and keeps every entry. To drop content needs a role that says who keeps it, and unit 8, Trimming, brings that.

**A sweep** removes what a removed entity contained, at any depth. It runs only on a node of the owner, and only where the node has no gap for the container and for the entity in it. It leaves an entity with a value that the voters decided, and what is in it. Only they take that value away, so a removal would change nothing and each sweep would write one more.

`Node::holders` lists every node that may hold something of a root, with the time of the newest change or receipt it wrote. When a grant is for a principal whose founding the node lacks, it cannot name the nodes, and the grant is listed as a gap. A holder that keeps a level from rising and was silent for long shows there. A person decides about it, and removing its grant takes it off the list. That time is when it last wrote. When it was last connected is in `Node::last_seen`, which the transport keeps up to date.

A quarantine limit goes with one rule. An entry that a walk brings from a node on the owner's list needs no room. Such a source gives only chains that something named there, and the asker may not be shown what names them. Without the rule a node with a narrow part refuses the headers of such a chain, cannot check what follows them, and is never complete. In a scratch copy that kept nothing of a signer that nothing names, 8,000 histories passed with the rule. With a note of each refused entry in its place, 17 of 4,000 failed (measured). An entry refused outside a walk leaves no trace, and the next walk brings it from the first of its chain on, since an ask lists what the node holds.

A transport proves the key of each end before the first ask, sets the limit of bytes for each reply and for each ask, runs one walk for each root and source, and starts a new one when a connection comes back or a source says it has more. `Node::newest_digest` is what two nodes compare to learn whether a new walk can bring newer entries. The first ask of a walk does not serve for that, since it is of as many chains as fit in the room. `myko-peer` does this for any connection, and `myko-iroh` runs it over iroh.

#### What a walk costs

Counted at 100 and at 1,000 entries held besides, with the same counts at both (measured, `tests/walk_cost.rs`).

| Walk | Asks | Entries given | Reads of the source's journal | Reads of the asker's journal |
| --- | --- | --- | --- | --- |
| Nothing missing | 1 | 0 | 0 | 0 |
| 5 entries missing | 1 | 5 | 5 | 0 |
| 10 entries missing | 1 | 10 | 10 | 0 |
| One subject more in the parts | 2 | 1 | 1 | 0 |
| An entity with two entries moves in | 2 | 2 | 2 | 0 |
| It moves out again, from a copy that saw it in | 3 | 2 | 2 | 0 |

One asker that lacked 1,000,000 entries of one chain, over 1,000 notes, in replies of 1 MiB (measured twice with the same replies and bytes, and with the shorter times shown, since other work slowed the second run, both nodes in one process on journals in memory, `MYKO_BEHIND=1000000` with `tests/walk_behind.rs`). The source took 5.1 GiB to hold them.

| What it wants | Replies | Bytes asked | Bytes given | Time | Of that at the source | Memory of the asker at the end |
| --- | --- | --- | --- | --- | --- | --- |
| Everything | 821 | 252 kB | 868 MB | 72 s | 3.8 s | 5.1 GiB |
| One note | 446 | 176 kB | 474 MB | 73 s | 8.4 s | 2.9 GiB |
| What one note contains, 101 notes | 656 | 4.5 MB | 538 MB | 82 s | 7.8 s | 3.2 GiB |

Both sides grow in line with the entries from 30,000 on (measured at 30,000, 100,000 and 1,000,000). An asker of one note holds a header of every entry in the chain, and those are most of its memory.

A walk that brings nothing goes over every chain, a few with each ask. Each ask and its answer look at the chains of that ask alone (measured, both nodes in one process, `MYKO_CHAINS` with `tests/walk_idle.rs`). Before, each looked at all chains.

| Chains | Replies of 16 KiB | Time | Before | Replies of 1 MiB | Time | Before |
| --- | --- | --- | --- | --- | --- | --- |
| 2,000 | 21 | 5 ms | 52 ms | 1 | 5 ms | 9 ms |
| 8,000 | 84 | 29 ms | 500 ms | 2 | 45 ms | 75 ms |
| 32,000 | 334 | 203 ms | 6.7 s | 6 | 217 ms | 179 ms |

An ask that claims to have nothing, or a number no chain has, costs the source one reply of the space given. Finding what to give also takes steps in memory. They are bounded by what the asker may read and asks for again.

### The test mesh

`Mesh` holds nodes in one process. Each has its own `MemoryJournal`. Nothing moves between nodes unless a case delivers it, so a case decides what each node sees and in what order. The clock is moved by the case. Random bytes repeat on every run.

A copy of a `MemoryJournal` is a copy of the disk as it was. A case uses that to roll a node back, to restart it, and to run two copies of one machine.

`World::pair()` and `World::trio()` give two or three designated nodes with one owner and one project.

## Seams

| Seam | Where | What plugs in |
| --- | --- | --- |
| What one signature covers | `Unsigned::signing_bytes` and `Unsigned::signed`, which checks the signature | Today one signature covers one header. A signature over one grouped commit would sign other bytes here. `Journal::commit` already takes a batch, so one flush can cover many entries. A running benchmark informs this. |
| A key outside the process | `Signer`, or `signing_bytes` then `signed` | A key store that signs elsewhere or asynchronously. |
| A second algorithm | `PublicKey`, `Signature` and the hash name in each id | Each is an enum with one variant, and its text names the algorithm. |
| A durable journal | `Journal` and `conformance` | A journal on disk, or one for a browser. |
| The transport | `Node::ask`, `Node::serve` and `Node::take_reply` | Nodes exchange bytes. `myko-peer` proves the key of the other end and carries an ask one way and a reply back, and `myko-iroh` gives it connections. |
| Rule set versions | `RuleSet` | An entry under an unknown rule set is quarantined and says so. |
| Other content kinds | `Opened::UnknownKind` | Offers and checkpoints are new kinds. The six statement kinds came in this way. |
| Acting evidence | `ActsBy::Statement` | A grant, an acts-for or a lending is judged. A session statement is a new statement kind. |
| What a removal removes | `Removed` | A statement today. Retiring a key is a new tag with its own fields. |
| Who holds a grant | `Holder` | A principal or a node. A role is a new tag, and needs state by field to resolve. |
| Node list versions | `ListVersion` | Today every check is against version 1. |
| Fresh proof | `FreshProof` | The provider's token, as opaque bytes. |
| Transient entries | `Placed::Transient`, `Transient` and `Lifetime` | A node answers `Unjudged(Missing::Transient)` and keeps nothing. Unit 7 holds them in memory. |
| Key replacement | `Identity` | It holds the node id apart from the key. The handover that a new key's first entry carries has no shape yet. |
| Checkpoints | `Place` and the fork rule | No place links to a cut yet. A checkpoint is final, so the fork rule must stop at the newest cut. It does not yet. |
| Clock and random bytes | `Env` | A node reads neither any other way. |
| What a program reads | `Build` | The newest major of each package, a reader from each major to the next, and the control types it knows. |
| Later control types | `Control::Other` | A statement that every node must judge by. |

## What is not settled

- **No padding.** The header holds no size, so a header shows nothing that padding would hide (inferred). The size of a delivery still shows to whoever carries it. If a carrier must not learn which entries were withheld, that needs padding at the transport.
- **A chain holder knows the chain's root and key.** The first header of a chain names both. The chain id of later headers hides them only from a holder that lacks the first one.
- **Ids are text inside signed bytes.** That follows the decision to use the text form everywhere. It costs size. A linked header is 290 bytes and a withheld delivery is 466 bytes (measured).
- **The byte layout of the entry id is this crate's own.** The rule says the id covers the header and the signature. The exact bytes are not in the id rules yet, so there is no vector to test against (read from the id rules).
- **A majority assumes honest voters.** A voter that signs two motions in one round can have a version decided two ways. So can one that hides from a promise a vote that it cast in a lower round. In both cases two of its signatures contradict each other and prove it (measured, `tests/rounds.rs`). Nothing collects that proof yet. A voter that lies about what it reads can only add its own name to the readers. It splits nothing.
- **A voter restored from an old copy of its disk forgets its promises.** It can then sign against them, and one version is decided two ways. Its own disk cannot show this. It learns of it once it is shown a signature that its journal does not count, which may be too late (inferred). So a restore must mark the journal, or the start must compare its count with what other nodes last saw of it. To ask the others for its highest round is not enough (inferred), since a proposer that it does not hear may still hold a promise of its own. So it must sign no promise, vote or proposal under that version of the list, and return under a later one, with a new key or with the votes that the change of the list carries. A sole voter has nobody to compare with, so its backup needs a rule of its own.
- **Two notes stay on disk for each record that several voters decided, and one for each start that signed.** Nothing removes one.
- **A relaxed write to a decided field is accepted and shows nothing.** `Node::write` does not refuse it.
- **The journal trait is synchronous.** Whether that fits a browser store is not determined.
- **`reach` walks a forked chain one step at a time**, from the entry a head names down to the entry asked about. Below the fork it walks nothing.
- **The node list comes only from the founding entry.** Node list change (unit 6) adds later versions.
- **A relaxed change that names a decision its reader does not hold is shown until the decision arrives.** The reader cannot know which kind of entry a name is of.
- **Both branches of a fork are held until receipts from a majority cover one.** Which branch stands after that is decided by key replacement (unit 4). A fork holds back one chain from the forked number up. It no longer holds the key's other chains, and `Node::is_frozen` only reports that a key forked.
- **A read of a field scans every write the field ever had.** A later performance unit bounds it.
- **`chains`, `forks` and `set_aside` return whole lists with no limit.** The unit that needs paging adds it.
- **A statement stands on one voter's signature.** The roadmap lists grants and removals as strict records. A statement carries no `Decision`, and whether it must is not decided. `Node::decide` decides changes only.
- **Quarantine has no limit.** An entry that waits is kept, with no bound on how many a key may leave, how large they are, or how long they stay. The limits are a unit of their own, which is not built. That unit may drop a whole entry only when its signer is not named or it is not linked. In a named chain it may drop content and must keep the header, since the shape of the chain is judged from headers. It can count by the key that signed. `Standing::in_chain` tells the two apart.
- **A lender can cut finished work by naming an early entry.** A lender's removal that names a last entry decides by that entry, and nothing compares it with the receipts.
- **A later version takes back a settled copy.** Two nodes can each carry one strict version. Both copies are accepted until a later version is known. Then only the copy that is lowest in its chain counts, and the others are refused as `StaleRecordVersion`, also when the lowest one is cut by a removal. So a settled answer changes though no removal and no fork arrived, and a node that holds the lowest copy as a header calls the other one settled when a full holder refuses it. The value that is shown is the same either way (measured, `a_version_stands_through_any_copy_of_it`). Two ways out are to keep every copy accepted, or to say in `is_settled` that a copy of a version is not settled. Neither is chosen.
- **A fork still takes back a settled answer.** A second entry with one number holds back what lies past it. So a settled write can be held again when a twin of it arrives, of the statement it rests on, or of a receipt it needs. The shortest history is a write and its twin.
- **A fork can bring back an expired write.** A receipt dated after the end holds a write as expired. A fork of its signer's chain takes that receipt out of force, unless a majority covers it, or a voter named it and its signer has no vote. Then the node's clock answers again. A node whose clock is before the end then shows the write for now. No removal is undone by it.
- **A holder of headers names more than removals.** It cannot tell a voter's withheld write from a removal, so its receipts name each such header once, at 85 bytes.
- **The end of something under another root.** A name in a receipt is an entry id and no root. So a receipt can name an entry that ends work here and lies under another root. No rule in this crate needs that yet.
- **A write that waits for good stops the receipts of its chain.** Nothing tells a statement that is lost from one that is late. The unit that limits quarantine may settle when to give up.
- **A signer with no vote can expire by a fork what no voter saw.** It forks its chain before a voter named the receipt that dated a write. The write then stands by the clock, or by the next receipt in time.
- **A lending is accepted under the borrower's root because it is well formed.** Its signer is a voter of the lender it names, and nothing asks whether the borrower knows that lender. It lets nobody act until the borrower accepts it. A node keeps it only when it copies the lender's root, or when a node of the owner gave it in a walk.
- **A node of a principal that acts for it by an acts-for statement cannot use that principal's grant under another root.** Such a write names a statement under another root and is refused. No unit is named for it.
- **A node's indexes are in memory.** They are made again from the journal at open, which reads every entry the node holds. The journal has no shelf for them.
- **Judging a write under a statement with a start or an end reads every receipt that names its chain** (read from code). A principal's write reads the one grant it names. Choosing the grant for a node's own write reads every grant to that principal under the root. All are reads of memory. One write costs no journal read and two judgments at ten grants and at a thousand, and with a hundred strangers' entries in quarantine (measured, `tests/statement_cost.rs`).
- **A node key statement is accepted only from the key it states.** A later key for the same node id answers `Unjudged(Missing::KeyReplacement)`, and so does the removal of a node key.
- **A grant has no role as holder.** The roadmap's Grant row says "This principal may read or write this thing and what it contains". The scope of one subject comes from the case bodies, not from that row.
- **A grant covers one subject and not what it contains.** The roadmap says "Access follows edges" and that a grant on a project covers what the project contains. The scopes built here are a root, a type and a subject. A walk of what an entity contains needs the right to every entity of the root. A scope that follows containment has to say who may move something into it.
- **Nothing drops content.** A node that narrows or stops copying keeps all it held. Dropping comes with roles that say who keeps a copy.
- **A walk lists the newest entry of every chain that counts.** That is about 170 bytes a chain. An ask is of as many chains as fit in the room and the next one goes on after them. It does not grow with entries. A chain whose signer nothing names is listed only to a source that gave an entry of it.
- **What a source that is not believed says of headers is kept only while its walk is open.** When that walk is cut, the next one goes on after those headers. They stay a gap that `Node::missing` names. The pass that follows the end asks about them again.
- **A node of the owner is trusted about two things.** They are what a header hides, and which chains count. One that gives the header of a stranger's entry leaves a gap that no honest source explains.
- **An authorized writer can keep a walk running.** It can sign new valid entries as fast as it is asked, and each is one that the asker wants.
- **An offer that nobody took up stays with the node that heard it.** No walk tells another node of the borrower about the lender's chain before the offer is accepted, save when a node of the owner gives it.
- **Builds that disagree on what places an entity give different answers.** A label is taken from a build that knows the type, and nothing compares the two readings.
- **A copy of a part serves no guest whose grant it was not shown.** Grants are given to their holder and to who copies everything. Any other node holds them as headers, so it answers that guest with nothing.
- **A write that names a grant the node does not hold waits in quarantine.** It is never shown. A write for a principal that names no grant is refused.

## Carried from the prior art, and left

Read from the code of `archive/federation-prior-art`.

| Carried | Into |
| --- | --- |
| Signing bytes that start with a domain | The kind text that starts every signed value and tags every hash. |
| The majority rule of the control quorum. A strict majority, distinct signers, strict signature check and weak keys refused. | `NodeList::verify_majority` and `PublicKey::verify`. |
| Type name, entity reference, subject, and an edge named by both ends | `subject.rs`. |
| A journal whose append is durable before it returns | `Journal::commit`. |
| A group on each entry, and whom an entry was made for | `Change::group` and `Change::made_for`. |
| Tests where each node has its own store | `Mesh`. |
| A stored height | `Seen::height`, stated for each field and not for the whole row. |

| Left | Why |
| --- | --- |
| The entry id of node, sequence and index | An entry id is a hash now. |
| The node id as a random value | A node id is the hash of the first key. |
| An entry with no signature and no link | The envelope is new. The prior entry could not show a fork. |
| `replay()` of the whole log | A node never loads its whole history. |
| Whole-row ranking by height and id | State is by field, from the entries each change had seen. |
| The ballot and promise code of the control quorum | Only its verification rule is carried. The rounds here are new. |
| Tests on real sockets with a polling helper | A case must choose each delivery and its order. |

## The rules and the tests that hold them

Each rule that `myko-entry` and `myko-node` enforce on signed bytes and on entries is listed here with one test that fails when the rule is broken. A rule was broken by changing its code in a scratch copy, and the full test suite of the four crates was run. Before this round 85 of rows 1 to 87 failed their named test alone (measured). Row 28 did not, because it is redundant with the strict signature check (see below). Row 77 did not, because no test tried a listed node id signed by another key. `a_writer_on_the_list_signed_by_another_key_is_refused` now covers row 77 and fails when the key filter is removed (measured). Rows 88 and 89 were broken and their test failed (measured). Row 90 is a round trip, not a refusal, and was not broken separately. So 88 of the 90 rows fail their named test alone: all but row 28 and row 90 (measured). Bad bytes in these tests are made the way an attacker makes them, by encoding a valid value and editing its bytes, or by signing edited bytes with the writer's key.

| # | Crate | Rule | Test that fails when it is broken | Broken and seen to fail |
| --- | --- | --- | --- | --- |
| 1 | myko-entry | Trailing byte refused | `a_delivery_is_refused_unless_it_is_the_bytes_that_were_signed` (entry `tests/format.rs`) | yes |
| 2 | myko-entry | Wrong kind refused | `a_reader_refuses_another_kind_a_short_value_and_a_long_one` (entry `src/bytes.rs`) | yes |
| 3 | myko-entry | Hex lowercase only | `hexadecimal_is_lowercase_and_exact_length` (entry `src/bytes.rs`) | yes |
| 4 | myko-entry | Unknown format refused | `an_unknown_entry_format_is_refused` (entry `src/rules.rs`) | yes |
| 5 | myko-entry | Rule sets start at 1 | `rule_sets_start_at_1` (entry `src/rules.rs`) | yes |
| 6 | myko-entry | Linked number >= 2 | `a_linked_entry_is_numbered_2_or_more` (entry `src/rules.rs`) | yes |
| 7 | myko-entry | Unknown place refused | `an_unknown_place_is_refused` (entry `src/rules.rs`) | yes |
| 8 | myko-entry | Salt is 32 bytes | `a_salt_is_32_bytes` (entry `src/rules.rs`) | yes |
| 9 | myko-entry | Group is 16 bytes | `a_group_is_16_bytes` (entry `src/rules.rs`) | yes |
| 10 | myko-entry | Node list read in node order | `a_node_list_is_read_in_node_order` (entry `src/rules.rs`) | yes |
| 11 | myko-entry | Node list: no node twice | `a_node_list_names_each_node_and_each_key_once_and_has_a_voter` (entry `src/rules.rs`) | yes |
| 12 | myko-entry | Node list: no key twice | `a_node_list_names_each_node_and_each_key_once_and_has_a_voter` (entry `src/rules.rs`) | yes |
| 13 | myko-entry | Node list: a voter | `a_node_list_names_each_node_and_each_key_once_and_has_a_voter` (entry `src/rules.rs`) | yes |
| 14 | myko-entry | Recovery key once | `a_recovery_key_is_named_once` (entry `src/rules.rs`) | yes |
| 15 | myko-entry | Sets strictly ascending (shared reader) | `entries_seen_are_named_once_in_order` (entry `src/rules.rs`) | yes |
| 16 | myko-entry | Entries seen once, in order | `entries_seen_are_named_once_in_order` (entry `src/rules.rs`) | yes |
| 17 | myko-entry | Fields once, in order | `fields_are_named_once_in_order` (entry `src/rules.rs`) | yes |
| 18 | myko-entry | Votes once, in voter order | `votes_are_named_once_in_voter_order` (entry `src/rules.rs`) | yes |
| 19 | myko-entry | Receipt heads once, in chain order | `receipt_heads_are_named_once_in_chain_order` (entry `src/rules.rs`) | yes |
| 20 | myko-entry | Old signers once, in order | `old_signers_and_their_votes_are_named_once_in_order` (entry `src/rules.rs`) | yes |
| 21 | myko-entry | An old signer's votes once, in order | `old_signers_and_their_votes_are_named_once_in_order` (entry `src/rules.rs`) | yes |
| 22 | myko-entry | An edit names a field | `an_edit_names_at_least_one_field` (entry `src/rules.rs`) | yes |
| 23 | myko-entry | A receipt: one head per chain (build) | `a_receipt_names_one_head_for_each_chain_and_numbers_from_1` (entry `src/rules.rs`) | yes |
| 24 | myko-entry | A receipt head numbers from 1 | `a_receipt_names_one_head_for_each_chain_and_numbers_from_1` (entry `src/rules.rs`) | yes |
| 25 | myko-entry | Founding content only at a founding place | `a_founding_is_the_content_of_a_founding_place_and_of_no_other` (entry `tests/format.rs`) | yes |
| 26 | myko-entry | Signature matches the chain key | `a_delivery_is_refused_unless_it_is_the_bytes_that_were_signed` (entry `tests/format.rs`) | yes |
| 27 | myko-entry | Signature checked strictly | `a_signature_is_checked_strictly` (entry `src/rules.rs`) | yes |
| 28 | myko-entry | Weak key refused | `a_weak_key_is_refused` (entry `src/key.rs`) | no, see below |
| 29 | myko-entry | Weak key refused (both checks) | `a_weak_key_is_refused` (entry `src/key.rs`) | yes |
| 30 | myko-entry | Content matches header hash | `bytes_that_were_changed_on_the_way_are_refused_and_not_kept` (`tests/mechanics.rs`) | yes |
| 31 | myko-entry | Content hash covers the salt | `a_content_hash_covers_the_salt_and_the_content` (entry `src/rules.rs`) | yes |
| 32 | myko-entry | Entry id covers the signature | `an_entry_id_covers_the_signature_and_a_founded_id_does_not` (entry `src/rules.rs`) | yes |
| 33 | myko-entry | Founded id leaves the signature out | `an_entry_id_covers_the_signature_and_a_founded_id_does_not` (entry `src/rules.rs`) | yes |
| 34 | myko-entry | Chain id covers the root | `a_chain_is_one_key_under_one_root` (entry `src/id.rs`) | yes |
| 35 | myko-entry | Chain id covers the key | `a_chain_is_one_key_under_one_root` (entry `src/id.rs`) | yes |
| 36 | myko-entry | Node id is the published rule | `ids_reproduce_the_published_vectors` (entry `tests/format.rs`) | yes |
| 37 | myko-entry | Ballot covers the owner | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 38 | myko-entry | Ballot covers the root | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 39 | myko-entry | Ballot covers the type | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 40 | myko-entry | Ballot covers the subject | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 41 | myko-entry | Ballot covers the record version | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 42 | myko-entry | Ballot covers the list version | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 43 | myko-entry | Ballot covers the change hash | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 44 | myko-entry | Change hash covers the edit | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 45 | myko-entry | A vote from a non-voter refused | `only_a_voter_on_the_list_votes` (entry `src/rules.rs`) | yes |
| 46 | myko-entry | A voter votes once | `a_voter_votes_once_and_with_its_own_key` (entry `src/rules.rs`) | yes |
| 47 | myko-entry | A vote matches its voter's key | `a_voter_votes_once_and_with_its_own_key` (entry `src/rules.rs`) | yes |
| 48 | myko-entry | A majority counts voters only | `a_majority_is_more_than_half_of_the_voters` (entry `src/rules.rs`) | yes |
| 49 | myko-entry | A majority is more than half | `a_majority_is_more_than_half_of_the_voters` (entry `src/rules.rs`) | yes |
| 50 | myko-entry | A list change needs the old majority | `a_node_list_changes_only_when_both_lists_agree` (entry `tests/format.rs`) | yes |
| 51 | myko-entry | A list change needs the new majority | `a_node_list_changes_only_when_both_lists_agree` (entry `tests/format.rs`) | yes |
| 52 | myko-entry | A new voter's signature covers the old signers | `a_node_list_changes_only_when_both_lists_agree` (entry `tests/format.rs`) | yes |
| 53 | myko-entry | An old voter's signature covers its votes | `an_old_voters_signature_covers_its_votes` (entry `src/rules.rs`) | yes |
| 54 | myko-entry | Every voter signs receipts | `every_voter_signs_receipts` (entry `src/rules.rs`) | yes |
| 55 | myko-entry | Only verify makes a Verified | `compile_fail` doc test on `Verified` | yes |
| 56 | myko-journal | A Record holds only a Durable | `compile_fail` doc test on `Record` | yes |
| 57 | myko-node | A transient entry is answered and not kept | `a_transient_entry_is_answered_and_never_journaled` (`tests/rules.rs`) | yes |
| 58 | myko-node | A node keeps no own write it would not accept | `a_nodes_own_write_that_it_would_not_accept_is_not_kept` (`tests/rules.rs`) | yes |
| 59 | myko-node | An unknown rule set waits | `an_entry_under_rules_this_build_does_not_apply_waits` (`tests/rules.rs`) | yes |
| 60 | myko-node | A missing predecessor waits | `a_withheld_entry_is_told_from_a_lost_one` (`tests/mechanics.rs`) | yes |
| 61 | myko-node | An entry after one whose signer is not named waits with it | `an_entry_after_a_quarantined_one_leaves_quarantine_with_it` (`tests/rules.rs`) | yes |
| 62 | myko-node | A broken link is refused | `a_link_to_an_entry_that_is_not_the_one_before_is_refused` (`tests/rules.rs`) | yes |
| 63 | myko-node | An unknown chain is refused | `an_entry_of_a_chain_whose_first_entry_is_not_held_is_refused` (`tests/rules.rs`) | yes |
| 64 | myko-node | A fork not covered is held | `a_forked_entry_stands_only_with_receipts_from_a_majority` (`tests/mechanics.rs`) | yes |
| 65 | myko-node | An entry past the fork of its chain is held | `a_later_entry_of_a_frozen_key_is_held` (`tests/rules.rs`) | yes |
| 66 | myko-node | Coverage counts voters' receipts only | `a_receipt_from_a_signer_with_no_vote_never_counts_toward_a_fork` (`tests/mechanics.rs`) | yes |
| 67 | myko-node | Coverage is a majority of voters, not members | `a_majority_of_the_voters_covers_a_fork_whatever_the_other_members_sign` (`tests/rules.rs`) | yes |
| 68 | myko-node | A header alone is withheld | `a_withheld_entry_is_told_from_a_lost_one` (`tests/mechanics.rs`) | yes |
| 69 | myko-node | An unknown content kind waits, stored as written | `content_of_an_unknown_kind_waits_and_malformed_content_is_refused` and `a_node_stores_and_passes_on_a_statement_of_a_kind_it_does_not_read` (`tests/rules.rs`) | yes |
| 70 | myko-node | Malformed content is refused | `content_of_an_unknown_kind_waits_and_malformed_content_is_refused` (`tests/rules.rs`) | yes |
| 71 | myko-node | A thing founded by an undesignated key is refused | `a_nodes_own_write_that_it_would_not_accept_is_not_kept` (`tests/rules.rs`) | yes |
| 72 | myko-node | A receipt under a later list is not judged | `evidence_under_a_later_list_version_is_not_judged` (`tests/rules.rs`) | yes |
| 73 | myko-node | A receipt signer signs receipts | `a_receipt_from_a_member_that_signs_none_is_refused` (`tests/rules.rs`) | yes |
| 74 | myko-node | A receipt names the root's owner | `a_receipt_for_another_owner_is_refused` (`tests/rules.rs`) | yes |
| 75 | myko-node | A change for another principal waits for that principal's founding | `a_change_for_another_principal_is_not_judged_as_designation` (`tests/rules.rs`) | yes |
| 76 | myko-node | A designation under a later list is not judged | `a_designation_under_a_later_list_version_is_not_judged` (`tests/rules.rs`) | yes |
| 77 | myko-node | A writer is on the list under its key | `a_writer_on_the_list_signed_by_another_key_is_refused` (`tests/rules.rs`) | yes |
| 78 | myko-node | A decision under a later list is not judged | `a_decision_under_a_later_list_version_is_not_judged` (`tests/rules.rs`) | yes |
| 79 | myko-node | A strict change proves a majority | `minority_strict_write` (`tests/cases`) | yes |
| 80 | myko-node | A delivery already held is a duplicate | `an_entry_after_a_quarantined_one_leaves_quarantine_with_it` (`tests/rules.rs`) | yes |
| 81 | myko-node | A fork holds its chain from the forked number up | `a_forked_entry_stands_only_with_receipts_from_a_majority` (`tests/mechanics.rs`) | yes |
| 82 | myko-node | A fork holds its chain across a restart | `a_majority_of_the_voters_covers_a_fork_whatever_the_other_members_sign` (`tests/rules.rs`) | yes |
| 83 | myko-node | Entries before a fork are judged again | `a_forked_entry_stands_only_with_receipts_from_a_majority` (`tests/mechanics.rs`) | yes |
| 84 | myko-node | Set-aside entries are judged again | `an_entry_after_a_quarantined_one_leaves_quarantine_with_it` (`tests/rules.rs`) | yes |
| 85 | myko-node | A copy behind a receipt reads Behind | `relay_hiding_newest_entries` (`tests/cases`) | yes |
| 86 | myko-node | Heads compare by entry id | `a_rolled_back_node_can_learn_it_is_behind_and_forks_if_it_writes` (`tests/mechanics.rs`) | yes |
| 87 | myko-node | A signer names one entry at one number | `a_receipt_on_a_forked_chain_repeats_the_head_named_before` (`tests/rules.rs`) | yes |
| 88 | myko-entry | Stored bytes read back only under their entry id | `stored_bytes_are_read_back_only_as_the_entry_with_their_id` (entry `tests/format.rs`) | yes |
| 89 | myko-entry | Stored content matches the header hash | `stored_bytes_are_read_back_only_as_the_entry_with_their_id` (entry `tests/format.rs`) | yes |
| 90 | myko-entry | Stored bytes round trip, full and withheld | `a_journal_reads_back_what_it_stored` (entry `tests/format.rs`) | no, a round trip |
| 91 | myko-node | A change that names an entry for a field replaces it there | `a_change_that_names_an_entry_replaces_it` (`tests/merge.rs`) | yes |
| 92 | myko-node | Changes that do not name each other collide | `changes_that_do_not_name_each_other_collide` (`tests/merge.rs`) | yes |
| 93 | myko-node | Equal concurrent values show as one value | `equal_concurrent_values_show_as_one_value` (`tests/merge.rs`) | yes |
| 94 | myko-node | A name replaces only in its own field | `a_name_replaces_only_in_its_own_field` (`tests/merge.rs`) | yes |
| 95 | myko-node | A name replaces only within its subject | `a_name_replaces_only_within_its_subject` (`tests/merge.rs`) | yes |
| 96 | myko-node | A removal replaces what it names in every field | `a_removal_replaces_what_it_names_in_every_field` (`tests/merge.rs`) | yes |
| 97 | myko-node | A delete or removal concurrent with a value shows both | `a_delete_racing_a_value_shows_both` (`tests/merge.rs`) | yes |
| 98 | myko-node | A name of an entry not yet held replaces it when it arrives | `a_name_of_an_entry_not_yet_held_replaces_it_when_it_arrives` (`tests/merge.rs`) | yes |
| 99 | myko-node | A write that names what it saw names every current entry | `a_write_that_names_what_it_saw_settles_a_collision` (`tests/merge.rs`) | yes |
| 100 | myko-node | State is rebuilt from the journal at open | `state_is_rebuilt_from_the_journal_at_open` (`tests/merge.rs`) | yes |
| 101 | myko-node | An entry that leaves the accepted shelf leaves the state | `an_entry_that_leaves_the_accepted_shelf_leaves_the_state` (`tests/merge.rs`) | yes |
| 102 | myko-node | A collision is ordered by height, then by entry id, the greatest first | `a_collision_puts_the_greatest_height_first_then_the_greater_entry_id` (`tests/merge.rs`) | yes |
| 103 | myko-node | A name replaces only within its type | `a_name_replaces_only_within_its_type` (`tests/merge.rs`) | yes |
| 104 | myko-node | A name replaces only within its root | `a_name_replaces_only_within_its_root` (`tests/merge.rs`) | yes |
| 105 | myko-node | A field's name of a removal replaces it in that field only | `a_fields_name_of_a_removal_replaces_it_in_that_field_only` (`tests/merge.rs`) | yes |
| 106 | myko-node | A quarantined or held entry is not in the state | `an_entry_off_the_accepted_shelf_is_not_in_the_state` (`tests/merge.rs`) | yes |
| 107 | myko-node | Two concurrent absences agree | `two_concurrent_absences_agree` (`tests/merge.rs`) | yes |
| 108 | myko-node | An absence takes its place in the order | `an_absence_takes_its_place_in_the_order_like_a_value` (`tests/merge.rs`) | yes |
| 109 | myko-node | A reader uses the stated height, of a value and of a removal | `a_node_that_lacks_a_named_entry_displays_the_same_value` (`tests/merge.rs`) | yes |
| 110 | myko-node | A wrong height is accepted | `a_wrong_height_is_accepted_and_decides_only_what_is_displayed` (`tests/merge.rs`) | yes |
| 111 | myko-node | A writer states one more than the greatest height it names in the field, deletes and removals included | `a_writer_states_one_more_than_the_greatest_height_it_names` (`tests/merge.rs`) | yes |
| 112 | myko-node | A writer above the maximum states the maximum | `a_writer_above_the_greatest_height_there_is_states_it_again` (`tests/merge.rs`) | yes |
| 113 | myko-entry | A height is 64 bits beside the names | `a_change_and_a_removal_state_a_height_beside_the_names` (entry `src/rules.rs`) | yes |
| 114 | myko-entry | A change and a removal keep their published bytes | `a_change_and_a_removal_reproduce_their_vectors` (entry `src/rules.rs`) | yes |
| 115 | myko-entry | Heights start at 1 | `a_height_of_0_or_a_missing_height_is_refused` (entry `src/rules.rs`) | yes |
| 116 | myko-entry | A height is one more than the greatest below it | `a_height_is_one_more_than_the_greatest_below_it_and_never_overflows` (entry `src/rules.rs`) | yes |
| 117 | myko-entry | A ballot covers the height | `a_ballot_covers_every_field` (entry `src/rules.rs`) | yes |
| 118 | myko-node | Open reads what the journal holds, whatever a number claims | `open_reads_what_the_journal_holds_and_not_what_a_number_claims` (`tests/cost.rs`) | yes |
| 119 | myko-node | A head is read without a walk from a claimed number | `a_head_is_read_without_a_walk_from_a_claimed_number` (`tests/cost.rs`) | yes |
| 120 | myko-node | A signer's latest receipt is found without a walk from a claimed number | `a_signers_latest_receipt_is_found_without_a_walk_from_a_claimed_number` (`tests/cost.rs`) | yes |
| 121 | myko-node | A number claimed while the node runs bounds no walk: a quarantined entry is not reached, and a fork is judged again only as far as entries are held | `a_number_claimed_since_open_bounds_no_walk` (`tests/cost.rs`) | yes |
| 122 | myko-node | Values that agree take the place and the entry of the greatest of them | `values_that_agree_take_the_place_of_the_greatest_of_them` (`tests/merge.rs`) | yes |
| 123 | myko-node | A removal by what was seen names a removal that still stands | `a_removal_by_what_was_seen_names_a_removal_that_still_stands` (`tests/merge.rs`) | yes |
| 124 | myko-entry | A level is a strict decision of a root's one level record | `a_level_is_a_strict_decision_of_the_one_record` (entry `src/rules.rs`) | yes |
| 125 | myko-entry | A stated major is four bytes and is never taken back | `a_stated_major_is_four_bytes_and_is_never_taken_back` (entry `src/rules.rs`) | yes |
| 126 | myko-entry | No level governs the control types | `no_level_governs_the_control_types` (entry `src/rules.rs`) | yes |
| 127 | myko-entry | A node says what it reads for itself alone | `a_node_says_what_it_reads_for_itself_alone` (entry `src/rules.rs`) | yes |
| 128 | myko-entry | A change names each package at one major | `an_edge_names_each_package_at_one_major` (entry `src/rules.rs`) | yes |
| 129 | myko-entry | A level decision and a migration keep their published bytes | `a_level_and_a_migration_reproduce_their_vectors` (entry `src/rules.rs`) | yes |
| 130 | myko-node | The level is the greatest decided and never goes down | `a_level_is_the_greatest_decided_and_never_goes_down` (`tests/levels.rs`) | yes |
| 131 | myko-node | A thing's founding gives its package the first level, and a package nothing names has none | `a_founding_gives_its_package_the_first_level_and_no_other_has_one` (`tests/levels.rs`) | yes |
| 132 | myko-node | A decision counts after its carrier's key forks, and only with a majority | `a_level_stands_when_the_key_that_carried_it_forks` (`tests/levels.rs`) | yes |
| 133 | myko-node | A decision in quarantine gives no level | `a_decision_in_quarantine_gives_no_level` (`tests/levels.rs`) | yes |
| 134 | myko-node | A level that no majority decided is refused | `a_level_that_no_majority_decided_is_refused` (`tests/levels.rs`) | yes |
| 135 | myko-node | One decision raises every package it names | `one_decision_raises_several_packages_at_once` (`tests/levels.rs`) | yes |
| 136 | myko-node | A level is the same in every order, at every step and after a restart | `every_order_of_a_small_set_gives_one_level_at_every_step` (`tests/level_order.rs`) | yes |
| 137 | myko-node | A value above the level shows nothing and replaces nothing | `a_value_above_the_level_waits_for_it` (`tests/levels.rs`) | yes |
| 138 | myko-node | A removal above the level removes nothing | `a_removal_above_the_level_waits_for_it` (`tests/levels.rs`) | yes |
| 139 | myko-node | An older shape never replaces a newer one | `an_older_shape_never_replaces_a_newer_one` (`tests/levels.rs`) | yes |
| 140 | myko-node | Equal bytes in two shapes do not agree, and two absences do | `equal_bytes_in_two_shapes_do_not_agree` (`tests/levels.rs`) | yes |
| 141 | myko-node | One value below the level says its shape | `one_value_below_the_level_says_its_shape` (`tests/levels.rs`) | yes |
| 142 | myko-node | A subject is the same at every level, an edge's ends included | `a_subject_is_the_same_at_every_level` (`tests/levels.rs`) | yes |
| 143 | myko-node | A node refuses a change that names one package at two majors | `a_change_names_each_package_at_one_major` (`tests/levels.rs`) | yes |
| 144 | myko-node | A node that cannot read the level shows and writes nothing of the package, passes it on and serves | `a_node_that_cannot_read_the_level_holds` (`tests/levels.rs`) | yes |
| 145 | myko-node | A node writes at the level and never relabels a value | `a_node_writes_at_the_level_and_never_relabels_a_value` (`tests/levels.rs`) | yes |
| 146 | myko-node | A strict control type the build does not read stops serving, and a relaxed one does not | `a_node_that_cannot_read_a_control_type_stops_serving` (`tests/levels.rs`) | yes |
| 147 | myko-node | A node names the fields it does not know | `a_node_names_the_fields_it_does_not_know` (`tests/levels.rs`) | yes |
| 148 | myko-node | A raise that does not rise, that this build does not read or that breaks a requirement is not drafted | `a_raise_that_would_hurt_is_not_drafted` (`tests/levels.rs`) | yes |
| 149 | myko-node | A level is not drafted while values are left to migrate | `a_level_is_not_drafted_before_its_values_are_migrated` (`tests/levels.rs`) | yes |
| 150 | myko-node | A level rises to the least that every designated node said it reads, and `ready` names each node in the way | `a_level_rises_to_the_least_that_every_designated_node_reads` (`tests/levels.rs`) | yes |
| 151 | myko-node | A node refuses what another says for it | `a_node_says_only_what_it_reads_itself` (`tests/levels.rs`) | yes |
| 152 | myko-node | A migration stopped at any point ends the same, by the same node or another | `a_migration_stopped_at_any_point_ends_the_same` (`tests/levels.rs`) | yes |
| 153 | myko-node | A change made while a migration runs is migrated too, and one beside a value at the level is left | `a_change_made_during_a_migration_is_migrated_too` (`tests/levels.rs`) | yes |
| 154 | myko-node | A migration replaces only what a migration wrote | `a_migration_replaces_only_what_a_migration_wrote` (`tests/levels.rs`) | yes |
| 155 | myko-node | A migrated value of an entry not held is left alone | `a_migrated_value_of_an_entry_not_held_is_left_alone` (`tests/levels.rs`) | yes |
| 156 | myko-node | A migration that cannot finish writes nothing | `a_migration_that_cannot_finish_writes_nothing` (`tests/levels.rs`) | yes |
| 157 | myko-node | Each value is read from the major it was written at, one reader for each step | `a_migration_reads_each_value_from_the_major_it_was_written_at` (`tests/levels.rs`) | yes |
| 158 | myko-node | A migrated edge names its ends at the new major | `a_migrated_edge_is_the_same_edge_in_one_shape` (`tests/levels.rs`) | yes |
| 159 | myko-node | A decision held before the owner's founding counts once the founding comes, its carrier forked or not | `a_forked_decision_gives_one_level_in_every_order` (`tests/level_order.rs`) | yes |
| 160 | myko-node | A founding that is set aside keeps its levels, before a restart and after | `a_founding_that_is_set_aside_keeps_its_levels` (`tests/level_order.rs`) | yes |
| 161 | myko-node | The level is the reference function of what is held, in random histories with and without forks | `every_seed_with_forks_gives_the_reference_level`, `every_seed_without_a_fork_gives_the_reference_level` (`tests/level_seeds.rs`) | yes |
| 162 | myko-node | A migration replaces an earlier one never published, whoever ran which step and wherever it stopped | `a_migration_replaces_an_earlier_one_never_published` (`tests/levels.rs`) | yes |
| 163 | myko-node | A migration change names its source and what it supersedes of that source, and the same run gives the same ids | `a_migration_change_names_what_it_is_made_from` (`tests/levels.rs`) | yes |
| 164 | myko-node | Values and names of a migration never published take no part above its major | `a_migration_never_published_takes_no_part_above` (`tests/levels.rs`) | yes |
| 165 | myko-node | A node asks for and drafts only a level its build reads or states | `a_node_asks_only_for_a_level_its_build_reads` (`tests/levels.rs`) | yes |
| 166 | myko-node | A late edit in the old shape is lifted in a fresh field or subject, and left beside a migrated value | `an_offline_edit_in_the_old_shape_is_lifted` (`tests/levels.rs`) | yes |
| 167 | myko-node | A node that said two things reads the least of them | `a_node_that_said_two_things_reads_the_least` (`tests/levels.rs`) | yes |
| 168 | myko-node | A migrated edge names an end of another package at that package's level | `a_migrated_edge_names_the_other_package_at_its_level` (`tests/levels.rs`) | yes |
| 169 | myko-node | A published migration is not listed as unpublished | `a_published_migration_is_not_listed_as_unpublished` (`tests/levels.rs`) | yes |
| 170 | myko-node | A migrated value whose source is out of date is written over, though an earlier migrated value it names is not held | `an_earlier_migration_not_held_does_not_keep_an_outdated_value` (`tests/levels.rs`) | yes |
| 171 | myko-entry | Each statement kind has one byte form | `each_statement_kind_has_the_bytes_of_its_vector` (entry `src/statement_rules.rs`) | yes |
| 172 | myko-entry | A byte after a statement's last field is refused | `a_statement_with_bytes_after_its_last_field_is_refused` (entry `src/statement_rules.rs`) | yes |
| 173 | myko-entry | An unknown tag for an end makes a later form | `an_unknown_tag_in_a_statement_is_a_later_form` (entry `src/statement_rules.rs`) | yes |
| 174 | myko-entry | An unknown tag for an endpoint makes a later form | `an_unknown_tag_in_a_statement_is_a_later_form` (entry `src/statement_rules.rs`) | yes |
| 175 | myko-entry | An unknown tag for a holder makes a later form | `an_unknown_tag_in_a_statement_is_a_later_form` (entry `src/statement_rules.rs`) | yes |
| 176 | myko-entry | An unknown tag for an access makes a later form | `an_unknown_tag_in_a_statement_is_a_later_form` (entry `src/statement_rules.rs`) | yes |
| 177 | myko-entry | An unknown tag for a scope makes a later form | `an_unknown_tag_in_a_statement_is_a_later_form` (entry `src/statement_rules.rs`) | yes |
| 178 | myko-entry | An unknown tag for what a removal removes makes a later form | `an_unknown_tag_in_a_statement_is_a_later_form` (entry `src/statement_rules.rs`) | yes |
| 179 | myko-entry | A removal's last entries are read once, in chain order | `a_removal_names_one_last_entry_for_each_chain_in_chain_order` (entry `src/statement_rules.rs`) | yes |
| 180 | myko-entry | A removal is built with one last entry for each chain | `a_removal_names_one_last_entry_for_each_chain_in_chain_order` (entry `src/statement_rules.rs`) | yes |
| 181 | myko-entry | A removal's last entry numbers from 1 | `a_removal_names_one_last_entry_for_each_chain_in_chain_order` (entry `src/statement_rules.rs`) | yes |
| 182 | myko-entry | A grant on a root covers entities and no edges | `a_grant_covers_what_its_scope_names_and_no_more` (entry `src/statement_rules.rs`) | yes |
| 183 | myko-entry | A grant of a type covers that type at every major, and no other type | `a_grant_covers_what_its_scope_names_and_no_more` (entry `src/statement_rules.rs`) | yes |
| 184 | myko-entry | A grant of one subject covers that subject of that type at every major, and no other | `a_grant_covers_what_its_scope_names_and_no_more` (entry `src/statement_rules.rs`) | yes |
| 185 | myko-entry | Read access does not write | `write_access_reads_and_read_access_does_not_write` (entry `src/statement_rules.rs`) | yes |
| 186 | myko-entry | A grant allows only its own access | `write_access_reads_and_read_access_does_not_write` (entry `src/statement_rules.rs`) | yes |
| 187 | myko-entry | A later version of a statement kind is not read as this one | `a_later_version_of_a_statement_kind_is_an_unknown_kind` (entry `src/statement_rules.rs`) | yes |
| 188 | myko-node | A grant or an acts-for is signed by a voter of the root's owner | `only_a_voter_states_or_removes_for_its_principal` (`tests/standing.rs`) | yes |
| 189 | myko-node | An acts-for names the owner of the root it sits under | `an_acts_for_statement_names_the_owner_of_the_root_it_sits_under` (`tests/statements.rs`) | yes |
| 190 | myko-node | A lending sits under its borrower | `a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower` (`tests/statements.rs`) | yes |
| 191 | myko-node | A lending is signed by a voter of its lender | `a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower` (`tests/statements.rs`) | yes |
| 192 | myko-node | A lending lends a node of its lender | `a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower` (`tests/statements.rs`) | yes |
| 193 | myko-node | A lending waits for its lender's founding | `a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower` (`tests/statements.rs`) | yes |
| 194 | myko-node | An acceptance is signed by a voter of the borrower | `only_a_node_of_the_borrower_accepts_and_only_a_lending_it_holds` (`tests/statements.rs`) | yes |
| 195 | myko-node | An acceptance names a lending and no other statement | `only_a_node_of_the_borrower_accepts_and_only_a_lending_it_holds` (`tests/statements.rs`) | yes |
| 196 | myko-node | An acceptance waits for its lending | `only_a_node_of_the_borrower_accepts_and_only_a_lending_it_holds` (`tests/statements.rs`) | yes |
| 197 | myko-node | A removal waits for the statement it removes | `a_statement_is_removed_only_by_a_node_of_the_principal_it_speaks_for` (`tests/statements.rs`) | yes |
| 198 | myko-node | A removal is signed by a voter of the principal the statement speaks for | `a_statement_is_removed_only_by_a_node_of_the_principal_it_speaks_for` (`tests/statements.rs`) | yes |
| 199 | myko-node | A lending speaks for its lender, so only the lender's voters remove it | `each_half_of_a_lending_is_withdrawn_by_its_own_side` (`tests/statements.rs`) | yes |
| 200 | myko-node | A lender's removal of its lending ends what the lent node may do | `a_lender_withdraws_its_offer_and_the_node_acts_no_further` (`tests/statements.rs`) | yes |
| 201 | myko-node | A removal is never removed | `a_removal_is_never_withdrawn_and_a_key_is_not_retired_by_one` (`tests/statements.rs`) | yes |
| 202 | myko-node | A removal of a node key is not judged | `a_removal_is_never_withdrawn_and_a_key_is_not_retired_by_one` (`tests/statements.rs`) | yes |
| 203 | myko-node | A first key states its own key and its own node id | `a_first_key_states_its_own_node_id_and_no_other` (`tests/statements.rs`) | yes |
| 204 | myko-node | A change for a principal that does not own the root needs a grant to that principal | `a_change_for_a_principal_that_does_not_own_the_root_rests_on_its_grant` (`tests/statements.rs`) | yes |
| 205 | myko-node | Its writer is a designated node of that principal | `a_change_for_a_principal_that_does_not_own_the_root_rests_on_its_grant` (`tests/statements.rs`) | yes |
| 206 | myko-node | Only a grant to that principal counts | `a_change_for_a_principal_that_does_not_own_the_root_rests_on_its_grant` (`tests/statements.rs`) | yes |
| 207 | myko-node | That grant covers the write's type and subject, for writing | `a_change_for_a_principal_that_does_not_own_the_root_rests_on_its_grant` (`tests/statements.rs`) | yes |
| 208 | myko-node | A write names one grant, and no other grant is asked | `a_write_stands_or_falls_with_the_grant_it_names` (`tests/standing.rs`) | yes |
| 209 | myko-node | A writer under a statement signs with the key its node id comes from | `a_writer_under_a_statement_signs_with_the_key_its_id_comes_from` (`tests/statements.rs`) | yes |
| 210 | myko-node | A statement lets only the node it names act | `a_statement_lets_only_the_node_and_the_principal_it_names_act` (`tests/statements.rs`) | yes |
| 211 | myko-node | A statement lets a node act only for the principal it names | `a_statement_lets_only_the_node_and_the_principal_it_names_act` (`tests/statements.rs`) | yes |
| 212 | myko-node | A lending lets only the lent node act, and only for the borrower | `only_the_lent_node_acts_under_a_lending_and_only_for_the_borrower` (`tests/statements.rs`) | yes |
| 213 | myko-node | A write under a grant stays inside the grant | `a_write_under_a_standing_grant_stays_inside_it` (`tests/statements.rs`) | yes |
| 214 | myko-node | A lent node acts only once the borrower accepted | `unwilling_borrower` (`tests/cases`) | yes |
| 215 | myko-node | The acceptance is of the lending the write names | `an_acceptance_of_one_lending_does_not_stand_for_another` (`tests/statements.rs`) | yes |
| 216 | myko-node | Both halves of a lending are in force | `each_half_of_a_lending_is_withdrawn_by_its_own_side` (`tests/statements.rs`) | yes |
| 217 | myko-node | A node key, an acceptance or a removal lets nobody write | `a_write_names_a_statement_that_lets_a_node_act_under_its_root` (`tests/statements.rs`) | yes |
| 218 | myko-node | A grant to a principal is not named by a node | `a_write_names_a_statement_that_lets_a_node_act_under_its_root` (`tests/statements.rs`) | yes |
| 219 | myko-node | An entry that is no statement is refused where a statement is named | `a_write_names_a_statement_that_lets_a_node_act_under_its_root` (`tests/statements.rs`) | yes |
| 220 | myko-node | A statement sits under the root of the write that names it | `a_write_names_a_statement_that_lets_a_node_act_under_its_root` (`tests/statements.rs`) | yes |
| 221 | myko-node | A write waits for the statement it names | `a_write_waits_for_the_statement_it_names` (`tests/statements.rs`) | yes |
| 222 | myko-node | A statement that is set aside allows nothing | `a_statement_that_is_set_aside_allows_nothing_and_cuts_nothing` (`tests/statements.rs`) | yes |
| 223 | myko-node | A removal that is held cuts all the same | `a_removal_on_a_branch_that_does_not_stand_cuts_all_the_same` (`tests/statements.rs`) | yes |
| 224 | myko-node | A removal cuts only the statement it names | `a_removal_cuts_at_the_entry_it_names_and_at_no_other_statement` (`tests/statements.rs`) | yes |
| 225 | myko-node | Past the entry a removal names nothing stands | `removal_and_replay_order` (`tests/cases`) | yes |
| 226 | myko-node | Nothing stands in a chain that an owner's removal does not name | `nothing_stands_in_a_chain_a_removal_does_not_name` (`tests/statements.rs`) | yes |
| 227 | myko-node | An entry on another branch than the named one does not stand | `an_entry_on_another_branch_than_the_named_one_does_not_stand` (`tests/statements.rs`) | yes |
| 228 | myko-node | A removal that arrives moves the entries on that other branch | `an_entry_on_another_branch_than_the_named_one_does_not_stand` (`tests/statements.rs`) | yes |
| 229 | myko-node | While the entry a removal names is not held, an entry at or below its number stands for now | `a_removal_that_names_an_entry_not_yet_held_splits_no_nodes` (`tests/standing.rs`) | yes |
| 230 | myko-node | A removal moves the writes past it in the step that accepts it | `a_removal_cuts_at_the_entry_it_names_and_at_no_other_statement` (`tests/statements.rs`) | yes |
| 231 | myko-node | A receipt decides nothing past a removal | `a_receipt_does_not_carry_a_write_past_a_removal` (`tests/statements.rs`) | yes |
| 232 | myko-node | Only a receipt signed by the end of a statement makes an entry final | `late_write` (`tests/cases`) | yes |
| 233 | myko-node | A receipt signed at the last moment counts | `a_receipt_decides_expiry_by_its_own_time_whatever_the_clock_says` (`tests/statements.rs`) | yes |
| 234 | myko-node | A receipt covers only what its head reaches | `a_receipt_that_does_not_reach_the_entry_does_not_cover_it` (`tests/statements.rs`) | yes |
| 235 | myko-node | A covering receipt from after the end holds the entry, whatever the clock says | `a_receipt_decides_expiry_by_its_own_time_whatever_the_clock_says` (`tests/statements.rs`) | yes |
| 236 | myko-node | With no covering receipt, an entry is held once the clock passes the end | `a_provisional_entry_is_held_when_its_statement_expires_first` (`tests/statements.rs`) | yes |
| 237 | myko-node | The last moment of a statement is inside it | `a_provisional_entry_is_held_when_its_statement_expires_first` (`tests/statements.rs`) | yes |
| 238 | myko-node | An entry with no covering receipt is listed as provisional | `an_entry_is_provisional_until_a_trusted_receipt_covers_it` (`tests/statements.rs`) | yes |
| 239 | myko-node | A receipt moves the provisional entries in the step that accepts it | `a_receipt_decides_expiry_by_its_own_time_whatever_the_clock_says` (`tests/statements.rs`) | yes |
| 240 | myko-node | A node looks for expired statements at each delivery | `a_provisional_entry_is_held_at_the_next_delivery_after_its_statement_expired` (`tests/statements.rs`) | yes |
| 241 | myko-node | A node finds its provisional entries again when it opens | `a_provisional_entry_is_found_again_after_a_restart` (`tests/statements.rs`) | yes |
| 242 | myko-node | A write under a statement costs the same whatever number a quarantined entry claims | `a_write_is_judged_by_statements_without_a_walk_to_a_claimed_number` (`tests/statement_cost.rs`) | yes |
| 243 | myko-node | A removal costs the same whatever number a quarantined entry claims | `a_removal_moves_the_writes_past_it_without_a_walk_from_a_claimed_number` (`tests/statement_cost.rs`) | yes |
| 244 | myko-node | Open costs the same whatever number a quarantined entry claims | `open_finds_its_provisional_entries_without_a_walk_from_a_claimed_number` (`tests/statement_cost.rs`) | yes |
| 245 | myko-node | A quarantined entry's number is never counted as reached | `a_write_is_judged_by_statements_without_a_walk_to_a_claimed_number` (`tests/statement_cost.rs`) | yes |
| 246 | myko-node | A head is read from the entries of named chains, and a stranger's chain has none | `a_write_is_judged_by_statements_without_a_walk_to_a_claimed_number` (`tests/statement_cost.rs`) | yes |
| 247 | myko-node | A write that needs two things is held when one lapsed, though the other is still open | `an_entry_that_stands_for_now_by_a_removal_is_still_held_when_its_statement_ended` (`tests/standing.rs`) | yes |
| 248 | myko-node | A write falls with the grant it names, though another grant runs | `a_write_stands_or_falls_with_the_grant_it_names` (`tests/standing.rs`) | yes |
| 249 | myko-node | A renewal brings back nothing written under the old grant | `a_renewal_brings_back_no_write_made_under_the_old_grant` (`tests/standing.rs`) | yes |
| 250 | myko-node | Every removal of a statement cuts | `each_removal_of_one_statement_cuts` (`tests/standing.rs`) | yes |
| 251 | myko-node | A receipt in time decides beside a late one | `an_expiry_is_judged_the_same_in_every_order` (`tests/order.rs`) | yes |
| 252 | myko-node | A receipt dated before the start decides nothing | `a_receipt_dated_before_the_start_decides_nothing` (`tests/spans.rs`) | yes |
| 253 | myko-node | A receipt under another root dates nothing | `a_receipt_under_another_root_decides_no_expiry` (`tests/spans.rs`) | yes |
| 254 | myko-node | A receipt past the fork of its signer's chain dates nothing | `a_receipt_past_the_fork_of_its_signers_chain_decides_no_expiry` (`tests/standing.rs`) | yes |
| 255 | myko-node | A receipt dates only what its head reaches | `late_write` (`tests/cases`) | yes |
| 256 | myko-node | A name whose id belongs to another number or chain covers nothing | `a_name_with_another_number_or_another_chain_covers_nothing` (`tests/standing.rs`) | yes |
| 257 | myko-node | While a named entry is not held, an entry below its number is not final | `a_restart_keeps_what_a_receipt_has_yet_to_decide` (`tests/standing.rs`) | yes |
| 258 | myko-node | While a named entry is not held, an entry below its number stands for now | `a_removal_that_names_an_entry_not_yet_held_splits_no_nodes` (`tests/standing.rs`) | yes |
| 259 | myko-node | Nothing stands in a chain that an owner's removal does not name | `nothing_stands_in_a_chain_a_removal_does_not_name` (`tests/statements.rs`) | yes |
| 260 | myko-node | Past the entry a removal names nothing stands | `late_write` (`tests/cases`) | yes |
| 261 | myko-node | At the named number only the named entry stands | `receipts_for_both_branches_let_neither_stand` (`tests/mechanics.rs`) | yes |
| 262 | myko-node | A head on one branch of a fork reaches nothing on the other | `a_head_on_one_branch_reaches_nothing_on_the_other` (`tests/standing.rs`) | yes |
| 263 | myko-node | The removal of an acceptance cuts for every acceptance whose signer had seen it | `a_second_acceptance_brings_back_nothing_the_removal_of_the_first_cut` (`tests/standing.rs`) | yes |
| 264 | myko-node | A lent node acts only after the borrower accepts | `unwilling_borrower` (`tests/cases`) | yes |
| 265 | myko-node | A write under a statement still carries its strict proof | `a_write_under_a_statement_still_carries_its_strict_proof` (`tests/standing.rs`) | yes |
| 266 | myko-node | A designation under a later list version is not judged | `a_designation_under_a_later_list_version_is_not_judged` (`tests/rules.rs`) | yes |
| 267 | myko-node | A node of a principal that holds a grant writes under its own node id | `a_listed_node_writes_under_no_other_nodes_id` (`tests/standing.rs`) | yes |
| 268 | myko-node | A listed node writes under its own node id | `a_listed_node_writes_under_no_other_nodes_id` (`tests/standing.rs`) | yes |
| 269 | myko-node | A listed node does not write under a statement as the node it names | `a_listed_node_writes_under_no_other_nodes_id` (`tests/standing.rs`) | yes |
| 270 | myko-node | A statement with an end is judged by time | `late_write` (`tests/cases`) | yes |
| 271 | myko-node | With no covering receipt, a write is held while the clock is before the start | `the_clock_holds_a_write_before_the_start_and_after_the_end` (`tests/spans.rs`) | yes |
| 272 | myko-node | With no covering receipt, a write is held once the clock passes the end | `late_write` (`tests/cases`) | yes |
| 273 | myko-node | A node key statement is signed by the key it states | `a_first_key_states_its_own_node_id_and_no_other` (`tests/statements.rs`) | yes |
| 274 | myko-node | A node key statement waits until something accepted names its node | `a_node_key_statement_waits_until_something_accepted_names_its_node` (`tests/statements.rs`) | yes |
| 275 | myko-node | Only a voter states a grant, an acts-for or a removal for its principal | `only_a_voter_states_or_removes_for_its_principal` (`tests/standing.rs`) | yes |
| 276 | myko-node | Only a designated node founds a thing for its owner | `second_founding` (`tests/cases`) | yes |
| 277 | myko-node | A receipt is signed by a member with the receipt role | `a_receipt_from_a_member_that_signs_none_is_refused` (`tests/rules.rs`) | yes |
| 278 | myko-node | A statement past an uncovered fork of its chain allows nothing | `a_fork_of_a_statements_chain_holds_what_rests_on_it_in_any_order` (`tests/standing.rs`) | yes |
| 279 | myko-node | A removal past an uncovered fork of its chain cuts | `a_fork_anywhere_in_the_voters_chain_brings_back_nothing` (`tests/removal_is_final.rs`) | yes |
| 280 | myko-node | An entry below the fork of its chain is judged as if there were none | `a_rolled_back_node_can_learn_it_is_behind_and_forks_if_it_writes` (`tests/mechanics.rs`) | yes |
| 281 | myko-node | Only voters' receipts cover a fork | `a_receipt_from_a_signer_with_no_vote_never_counts_toward_a_fork` (`tests/mechanics.rs`) | yes |
| 282 | myko-node | A removal is never removed | `a_removal_is_never_withdrawn_and_a_key_is_not_retired_by_one` (`tests/statements.rs`) | yes |
| 283 | myko-node | A removal is signed by a voter of the principal the statement speaks for | `only_a_voter_states_or_removes_for_its_principal` (`tests/standing.rs`) | yes |
| 284 | myko-node | A lending speaks for its lender, so only the lender's voters remove it | `a_lender_withdraws_its_offer_and_the_node_acts_no_further` (`tests/statements.rs`) | yes |
| 285 | myko-node | A statement sits under the root of the write that names it | `a_write_names_a_statement_that_lets_a_node_act_under_its_root` (`tests/statements.rs`) | yes |
| 286 | myko-node | A write under a grant stays inside the grant | `a_write_under_a_standing_grant_stays_inside_it` (`tests/statements.rs`) | yes |
| 287 | myko-node | A principal's grant covers the write's type and subject, for writing | `a_change_for_a_principal_that_does_not_own_the_root_rests_on_its_grant` (`tests/statements.rs`) | yes |
| 288 | myko-node | A statement lets only the node and the principal it names act | `a_statement_lets_only_the_node_and_the_principal_it_names_act` (`tests/statements.rs`) | yes |
| 289 | myko-node | A statement in quarantine allows nothing | `an_entry_off_the_accepted_shelf_is_not_in_the_state` (`tests/merge.rs`) | yes |
| 290 | myko-node | A link to an entry that is not the one before is refused | `a_link_to_an_entry_that_is_not_the_one_before_is_refused` (`tests/rules.rs`) | yes |
| 291 | myko-node | An entry leaves quarantine with the one before it | `the_same_entries_give_the_same_state_in_every_order` (`tests/merge.rs`) | yes |
| 292 | myko-node | An acts-for names the owner of the root it sits under | `an_acts_for_statement_names_the_owner_of_the_root_it_sits_under` (`tests/statements.rs`) | yes |
| 293 | myko-node | A lending sits under its borrower | `a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower` (`tests/statements.rs`) | yes |
| 294 | myko-node | A lending lends a node of its lender | `a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower` (`tests/statements.rs`) | yes |
| 295 | myko-node | A grant to a principal is not named by a node | `a_write_names_a_statement_that_lets_a_node_act_under_its_root` (`tests/statements.rs`) | yes |
| 296 | myko-entry | A removal's name for one chain is not read for another | `a_removal_names_one_last_entry_for_each_chain_in_chain_order` (entry `src/statement_rules.rs`) | yes |
| 297 | myko-entry | Write access reads | `write_access_reads_and_read_access_does_not_write` (entry `src/statement_rules.rs`) | yes |
| 298 | myko-entry | The end of a statement is inside it | `a_span_includes_its_start_and_its_end` (entry `src/statement_rules.rs`) | yes |
| 299 | myko-entry | The start of a statement is inside it | `a_span_includes_its_start_and_its_end` (entry `src/statement_rules.rs`) | yes |
| 300 | myko-entry | A statement that ends before it starts is refused | `a_statement_that_ends_before_it_starts_is_refused` (entry `src/statement_rules.rs`) | yes |
| 301 | myko-entry | A lending has a start and an end | `only_a_statement_with_a_start_or_an_end_has_one` (entry `src/statement_rules.rs`) | yes |
| 302 | myko-entry | An acts-for has a start and an end | `each_statement_kind_has_the_bytes_of_its_vector` (entry `src/statement_rules.rs`) | yes |
| 303 | myko-entry | A grant has a start | `only_a_statement_with_a_start_or_an_end_has_one` (entry `src/statement_rules.rs`) | yes |
| 304 | myko-entry | A grant has an end | `only_a_statement_with_a_start_or_an_end_has_one` (entry `src/statement_rules.rs`) | yes |
| 305 | myko-node | An arrival judges again what rests on it | `late_write` (`tests/cases`) | yes |
| 306 | myko-node | A fork judges again every entry from the forked number up | `a_head_on_one_branch_reaches_nothing_on_the_other` (`tests/standing.rs`) | yes |
| 307 | myko-node | A named entry that arrives judges again what the removal or receipt that names it decides | `removal_and_replay_order` (`tests/cases`) | yes |
| 308 | myko-node | The clock judges again the entries whose answer changes at a moment it crossed | `a_receipt_dated_before_the_start_decides_nothing` (`tests/spans.rs`) | yes |
| 309 | myko-node | A clock that moves back gives back what it took | `the_clock_holds_a_write_before_the_start_and_after_the_end` (`tests/spans.rs`) | yes |
| 310 | myko-node | An entry that waits is tried again when what it waits for arrives | `second_founding` (`tests/cases`) | yes |
| 311 | myko-node | A write that waits for its grant is tried again when the grant arrives | `a_change_for_a_principal_that_does_not_own_the_root_rests_on_its_grant` (`tests/statements.rs`) | yes |
| 312 | myko-node | An acceptance judges again the writes under its lending | `a_lent_write_ends_the_same_in_any_order_of_one_delivery_each` (`tests/standing.rs`) | yes |
| 313 | myko-node | A removal judges again the writes under the statement it removes | `removal_and_replay_order` (`tests/cases`) | yes |
| 314 | myko-node | A receipt judges again the timed entries of the chains it names | `late_write` (`tests/cases`) | yes |
| 315 | myko-node | A receipt judges again the entries past the fork of the chains it names | `a_forked_entry_stands_only_with_receipts_from_a_majority` (`tests/mechanics.rs`) | yes |
| 316 | myko-node | A chain forks at the lowest number that holds two entries | `a_second_fork_lower_in_a_chain_holds_the_entries_between` (`tests/standing.rs`) | yes |
| 317 | myko-node | A receipt past the fork of its signer's chain covers no fork | `a_receipt_past_the_fork_of_its_signers_chain_covers_no_fork` (`tests/standing.rs`) | yes |
| 318 | myko-node | A refused entry keeps its place, and the chain goes on past it | `an_entry_after_a_refused_one_stands_the_same_beside_its_header` (`tests/standing.rs`) | yes |
| 319 | myko-node | A grant to a node names that node for its node key statement | `a_node_key_statement_waits_until_something_accepted_names_its_node` (`tests/statements.rs`) | yes |
| 320 | myko-node | A founding that lists a node wakes that node's waiting node key statement | `a_node_key_statement_waits_until_something_accepted_names_its_node` (`tests/statements.rs`) | yes |
| 321 | myko-node | An arrival and what it moves are stored in one commit | `an_arrival_and_what_it_moves_are_stored_together_or_not_at_all` (`tests/standing.rs`) | yes |
| 322 | myko-node | A node that opens corrects every shelf that differs from the standing function | `a_node_opens_on_stale_shelves_as_if_it_never_stopped` (`tests/standing.rs`) | yes |
| 323 | myko-node | Content that arrives for a held header is taken even when it is refused | `an_entry_after_a_refused_one_stands_the_same_beside_its_header` (`tests/standing.rs`) | yes |
| 324 | myko-node | A refused entry shows nothing | `minority_strict_write` (`tests/cases`) | yes |
| 325 | myko-node | A node writes nothing it would not accept | `a_nodes_own_write_that_it_would_not_accept_is_not_kept` (`tests/rules.rs`) | yes |
| 326 | myko-node | A clock move stores the shelves it changes | `the_clock_holds_a_write_before_the_start_and_after_the_end` (`tests/spans.rs`) | yes |
| 327 | myko-node | A node reads its clock at each delivery | `late_write` (`tests/cases`) | yes |
| 328 | myko-node | A node reads its clock at each own write | `a_node_writes_nothing_under_a_statement_that_expired_by_its_clock` (`tests/statements.rs`) | yes |
| 329 | myko-node | A node writes nothing more in its own chain once it forked | `a_node_whose_own_chain_forked_writes_nothing_more_in_it` (`tests/standing.rs`) | yes |
| 330 | myko-node | A signer that nothing accepted names puts no entry in its chain, header or whole | `an_unnamed_signers_entries_wait_until_something_accepted_names_it` (`tests/standing.rs`) | yes |
| 331 | myko-node | A type grant given before a level rises holds after it, and a build that does not read the level writes nothing under it | `a_type_grant_holds_on_when_the_level_rises` (`tests/standing_levels.rs`) | yes |
| 332 | myko-entry | Each form of a control type is a type of its own to a grant | `a_grant_covers_what_its_scope_names_and_no_more` (entry `src/statement_rules.rs`) | yes |
| 333 | myko-node | A level counts whether its entry is accepted or held, and not in quarantine. Only the voters decide it, whoever carries it | `only_the_voters_decide_a_level_whoever_carries_it` (`tests/standing_levels.rs`) | yes |
| 334 | myko-node | A migrated value whose source is held is out of date | `a_migration_run_again_takes_the_value_that_came_back` (`tests/standing_levels.rs`) | yes |
| 335 | myko-node | A migrated value whose source is held and that nothing replaces is taken back | `a_migrated_value_goes_when_its_source_is_held` (`tests/standing_levels.rs`) | yes |
| 336 | myko-node | A refused entry forks its chain as its header does | `a_refused_entry_forks_its_chain_as_its_header_does` (`tests/standing.rs`) | yes |
| 337 | myko-node | What rests on a statement is provisional while the node holds a header from a voter of the owner or the lender | `a_voters_header_keeps_what_rests_on_a_statement_provisional` (`tests/standing.rs`) | yes |
| 338 | myko-node | A lent write, its lending and its acceptance end the same in any order of one delivery each | `a_lent_write_ends_the_same_in_any_order_of_one_delivery_each` (`tests/standing.rs`) | yes |
| 339 | myko-node | A lending that nobody accepted names nobody | `a_lending_that_nobody_accepted_puts_its_chain_in_no_receipt` (`tests/standing.rs`) | yes |
| 340 | myko-node | A writer names the grant in force that ends last | `a_writer_names_the_grant_in_force_that_ends_last` (`tests/standing.rs`) | yes |
| 341 | myko-node | A lender's removal that names no entry leaves what a receipt covered before it | `a_lenders_removal_that_names_no_entry_leaves_finished_work` (`tests/standing.rs`) | yes |
| 342 | myko-node | A lender's removal that names an entry ends the work there | `a_lenders_removal_that_names_an_entry_ends_the_work_there` (`tests/standing.rs`) | yes |
| 343 | myko-node | A receipt is signed with the key the list gives its signer | `a_receipt_is_signed_with_the_key_the_list_gives_its_signer` (`tests/standing.rs`) | yes |
| 344 | myko-node | A link into another chain is broken | `a_link_into_another_chain_is_broken` (`tests/standing.rs`) | yes |
| 345 | myko-node | A head that no receipt signer named is not known | `a_head_that_no_receipt_signer_named_is_not_known` (`tests/standing.rs`) | yes |
| 346 | myko-entry | What a change is written under keeps its published bytes | `what_a_change_is_written_under_reproduces_its_vectors` (entry `src/rules.rs`) | yes |
| 347 | myko-node | An outsider's entry is tried once, whatever the node holds | `an_outsiders_entry_costs_one_try_whatever_a_node_holds` (`tests/statement_cost.rs`) | yes |
| 348 | myko-node | A write that a receipt settled is not judged again for a later receipt | `a_second_receipt_over_settled_writes_judges_none_of_them` (`tests/statement_cost.rs`) | yes |
| 349 | myko-node | A write under a second lending waits for that lending's own acceptance | `a_write_under_a_second_lending_waits_for_its_own_acceptance` (`tests/standing.rs`) | yes |
| 350 | myko-node | An acceptance past an uncovered fork is in force for nothing, and one that stands gives the write back | `an_acceptance_past_a_fork_lets_nobody_act` (`tests/standing.rs`) | yes |
| 351 | myko-node | An accepted lending names the lender's voters and no other member | `an_accepted_lending_names_no_member_without_a_vote` (`tests/standing.rs`) | yes |
| 352 | myko-node | A header from a voter of the lender keeps what rests on the lending provisional | `a_lenders_header_keeps_what_rests_on_the_lending_provisional` (`tests/standing.rs`) | yes |
| 353 | myko-node | A refused change is no source that was set aside | `a_migrated_value_of_a_refused_change_is_left_alone` (`tests/standing_levels.rs`) | yes |
| 354 | myko-node | A signer that named a removal knows of it in every later receipt on that branch | `a_signer_that_named_a_removal_knows_of_it_in_every_later_receipt` (`tests/seen.rs`) | yes |
| 355 | myko-node | The heads a receipt names say nothing of a removal | `a_head_that_a_receipt_names_tells_nothing_of_a_removal` (`tests/seen.rs`) | yes |
| 356 | myko-node | A signer with no vote finishes no work | `a_signer_with_no_vote_finishes_no_work` (`tests/seen.rs`) | yes |
| 357 | myko-node | The removal of one of two acceptances ends the lending | `the_removal_of_one_of_two_acceptances_ends_the_lending` (`tests/seen.rs`) | yes |
| 358 | myko-node | An acceptance by a voter that saw the removal brings nothing back | `an_acceptance_by_a_voter_that_saw_the_removal_brings_back_nothing` (`tests/seen.rs`) | yes |
| 359 | myko-node | A receipt of a voter, and of no other signer, ends the wait beside a header, and the header is still named | `a_voters_receipt_ends_the_wait_beside_a_header` (`tests/seen.rs`) | yes |
| 360 | myko-node | A lent write waits while a header may be its acceptance | `a_write_waits_for_an_acceptance_held_as_a_header` (`tests/seen.rs`) | yes |
| 361 | myko-node | A write held as expired or forked names the header that may be its receipt. Half the voters cover no fork | `a_write_names_the_receipt_it_may_need` (`tests/seen.rs`) | yes |
| 362 | myko-node | What a removal past a covered fork cut stays cut when the receipts turn | `a_write_cut_past_a_fork_stays_cut_when_the_receipts_turn` (`tests/seen.rs`) | yes |
| 363 | myko-node | A write under a grant that names a later list is not judged | `a_write_under_a_grant_names_a_list_this_build_judges` (`tests/seen.rs`) | yes |
| 364 | myko-node | An entry with a broken link is not kept, and one that waited for the entry it names is judged when that arrives | `an_entry_with_a_broken_link_is_not_kept` (`tests/seen.rs`) | yes |
| 365 | myko-node | The list of held entries leaves quarantine out | `the_held_list_leaves_quarantine_out` (`tests/seen.rs`) | yes |
| 366 | myko-node | Content of a kind the build does not read is content the node lacks | `content_of_an_unknown_kind_is_content_the_node_lacks` (`tests/rules.rs`) | yes |
| 367 | myko-node | A node whose journal failed forgets what it holds, answers nothing and asks the journal nothing more | `a_received_entry_that_is_not_stored_is_not_answered_for` (`tests/journal_failure.rs`) | yes |
| 368 | myko-node | That holds for a statement that moves a write | `a_statement_that_is_not_stored_lets_nothing_in` (`tests/journal_failure.rs`) | yes |
| 369 | myko-node | That holds for a receipt | `a_receipt_that_is_not_stored_settles_nothing` (`tests/journal_failure.rs`) | yes |
| 370 | myko-node | That holds for a removal | `a_removal_that_is_not_stored_cuts_nothing` (`tests/journal_failure.rs`) | yes |
| 371 | myko-node | That holds for a level decision | `a_level_decision_that_is_not_stored_raises_nothing` (`tests/journal_failure.rs`) | yes |
| 372 | myko-node | That holds for what the clock moves | `a_clock_whose_moves_are_not_stored_ends_nothing` (`tests/journal_failure.rs`) | yes |
| 373 | myko-node | A node signs nothing after an own entry that may not be stored | `an_own_write_that_is_not_stored_is_no_head_to_sign_after` (`tests/journal_failure.rs`) | yes |
| 374 | myko-node | A signature in a round promises that round | `signing_in_a_round_promises_it` (node `src/strict/rules.rs`) | yes |
| 375 | myko-node | A promise is kept, and a lower round is neither promised nor signed after it | `a_promise_holds_within_one_list_version` (node `src/strict/rules.rs`) | yes |
| 376 | myko-node | A promise and a signed round hold within one list version | `a_promise_holds_within_one_list_version` (node `src/strict/rules.rs`) | yes |
| 377 | myko-node | One change is signed per version in one round | `a_voter_signs_one_change_in_a_round` (node `src/strict/rules.rs`) | yes |
| 378 | myko-node | A proposer's own vote passes the checks of every voter | `a_proposer_obeys_its_own_promise` (node `src/strict/rules.rs`) | yes |
| 379 | myko-node | A proposal is for its record, and carries its proposer's vote and a majority of promises | `a_voter_refuses_a_proposal_that_breaks_a_rule` (node `src/strict/rules.rs`) | yes |
| 380 | myko-node | A version is proposed over the proven one below it, and none is skipped or signed again | `a_version_is_proposed_over_the_finished_one_below_it` (node `src/strict/rules.rs`) | yes |
| 381 | myko-node | A voter checks that the proposal follows the highest vote shown | `a_proposal_follows_the_highest_vote_shown` (node `src/strict/rules.rs`) | yes |
| 382 | myko-node | A level is not lowered, and an unsound change is not signed, by a voter, a sole voter or a proposer | `a_change_is_judged_by_itself_and_the_version_below` (node `src/strict/rules.rs`) | yes |
| 383 | myko-node | A proposer follows the highest vote and the newest version it was shown or kept | `a_proposer_checks_what_a_promise_shows` (node `src/strict/rules.rs`) | yes |
| 384 | myko-node | A promise counts by its signature, its motion and its proof, and a majority is needed | `a_proposer_checks_what_a_promise_shows` (node `src/strict/rules.rs`) | yes |
| 385 | myko-node | A sole voter follows the highest vote it holds | `a_sole_voter_is_bound_to_the_highest_vote_it_holds` (node `src/strict/rules.rs`) | yes |
| 386 | myko-node | A version waits since the first vote for it | `a_version_waits_since_its_first_vote` (node `src/strict/rules.rs`) | yes |
| 387 | myko-node | A vote counts once, from a voter, by its signature, and a majority decides | `a_proposer_counts_votes_for_its_own_proposal` (node `src/strict/rules.rs`) | yes |
| 388 | myko-node | A held round is used again only after a decision | `no_version_is_decided_two_ways_and_every_one_can_be_decided` (`tests/rounds.rs`) | yes |
| 389 | myko-node | Promise and vote are in the journal before the message leaves, and are read at open | `a_killed_voter_never_contradicts_what_it_sent` (`tests/strict_kill.rs`) | yes |
| 390 | myko-node | After a failed commit a voter says nothing and shows nothing new | `a_voter_whose_disk_failed_is_silent_until_it_is_opened_again` (`tests/strict.rs`) | yes |
| 391 | myko-node | Only voters take part, and only the round's proposer asks | `only_voters_take_part` (`tests/strict.rs`) | yes |
| 392 | myko-node | A voter signs a level it does not read when a majority reads it | `a_level_is_decided_once_a_majority_reads_it` (`tests/readiness.rs`) | yes |
| 393 | myko-node | A motion has the shape of the root's level | `a_motion_is_asked_for_in_the_shape_of_the_level` (`tests/strict.rs`) | yes |
| 394 | myko-node | A finished version from a voter that declines is checked | `a_finished_record_from_a_voter_is_checked` (`tests/strict.rs`) | yes |
| 395 | myko-node | The next round is one number above the node's own, whatever it is told | `a_proposer_goes_up_by_one_number_for_each_try` (`tests/strict.rs`) | yes |
| 396 | myko-node | A proposer that finished another's version goes on to its own change | `a_proposer_finishes_a_version_and_goes_on_to_its_own` (`tests/strict.rs`) | yes |
| 397 | myko-node | A half-decided version is shown until it is finished | `a_half_decided_version_is_seen_and_finished_by_another` (`tests/strict.rs`) | yes |
| 398 | myko-node | A decided version rules its field over a relaxed change | `a_decided_version_rules_its_field` (`tests/strict.rs`) | yes |
| 399 | myko-node | A decision counts when its carrier's chain is forked | `a_decision_outlives_the_chain_that_carries_it` (`tests/strict.rs`) | yes |
| 400 | myko-node | A late copy of an old version is refused | `a_late_copy_of_an_old_version_is_refused` (`tests/strict.rs`) | yes |
| 401 | myko-entry | A finished record proves itself to the list it names | `a_finished_record_proves_itself_to_one_list` (entry `src/rules.rs`) | yes |
| 402 | myko-entry | A promise covers its latest vote and its list version | `a_promise_covers_every_field` (entry `src/rules.rs`) | yes |
| 403 | myko-entry | A damaged note is refused at open | `what_a_voter_keeps_survives_or_is_refused` (entry `src/rules.rs`) | yes |
| 404 | myko-node | A voter promises a number at most one above its own, and none below 1 | `a_voter_goes_up_by_one_number_at_most` (node `src/strict/rules.rs`) | yes |
| 405 | myko-node | A voter that is behind is asked for each number up to the try's | `a_voter_far_behind_is_brought_up_and_the_two_decide` (`tests/strict.rs`) | yes |
| 406 | myko-node | Votes of two rounds are not added | `votes_of_two_rounds_are_no_decision` (`tests/model_traces.rs`) | yes |
| 407 | myko-node | A level without signed statements of a majority that reads it is refused by every node | `a_level_without_its_statements_is_refused_by_everybody` (`tests/readiness.rs`) | yes |
| 408 | myko-node | A voter signs a level only with those statements, and other statements are no other change | `a_voter_signs_a_level_that_a_majority_reads` (node `src/strict/rules.rs`) | yes |
| 409 | myko-node | A proposer waits for the statements, and counts no promise that shows a level without them | `a_proposer_needs_the_statements_of_a_level` (node `src/strict/rules.rs`) | yes |
| 410 | myko-node | A half-decided level is finished by voters that do not read it | `a_half_decided_level_is_finished_by_voters_that_do_not_read_it` (`tests/readiness.rs`) | yes |
| 411 | myko-node | A statement serves every try for its change, after the build is put back too | `a_statement_says_what_ran_when_it_was_signed` (`tests/readiness.rs`) | yes |
| 412 | myko-node | A statement counts whenever it comes | `a_statement_counts_whenever_it_comes` (`tests/readiness.rs`) | yes |
| 413 | myko-node | A voter tells what it reads only to the proposer of a round on the level | `only_a_voter_that_proposes_a_level_is_told` (`tests/readiness.rs`) | yes |
| 414 | myko-node | A sole voter states it for itself and asks nobody | `a_sole_voter_says_it_for_itself` (`tests/readiness.rs`) | yes |
| 415 | myko-node | A vote that comes after a later version is learned is no error | `a_vote_that_comes_too_late_is_no_error` (`tests/strict.rs`) | yes |
| 416 | myko-node | A sole voter whose chain is forked keeps what it decided | `a_sole_voter_whose_chain_is_forked_decides` (`tests/strict.rs`) | yes |
| 417 | myko-node | A message costs a small multiple of its bytes | `a_message_costs_a_small_multiple_of_its_bytes` (`tests/message_cost.rs`) | yes |
| 418 | myko-node | An entry costs a small multiple of its bytes | `an_entry_costs_a_small_multiple_of_its_bytes` (`tests/message_cost.rs`) | yes |
| 419 | myko-node | A migration writes no new form of what the voters decided | `a_migration_leaves_a_decided_value_to_the_voters` (`tests/strict.rs`) | yes |
| 420 | myko-entry | A statement counts for the change after the version it names, and for no other | `statements_prove_one_change` (entry `src/rules/reads.rs`) | yes |
| 421 | myko-node | Statements made before a level was decided raise no later one | `statements_made_before_a_level_was_decided_raise_no_later_one` (`tests/readiness.rs`) | yes |
| 422 | myko-node | A voter speaks only for the change that is next, and is shown that the one below is finished | `a_voter_speaks_only_for_the_change_that_is_next` (`tests/readiness.rs`) | yes |
| 423 | myko-node | Nobody is asked about a change that follows an open one | `nobody_speaks_for_a_change_that_follows_an_open_one` (`tests/readiness.rs`) | yes |
| 424 | myko-node | A small question costs its bytes and those of its answer, and rewrites no change | `a_small_question_costs_what_its_answer_carries` (`tests/message_cost.rs`) | yes |
| 425 | myko-entry | A mark is signed with a vote, a promise and a statement | `a_ballot_covers_every_field`, `a_promise_covers_every_field` (entry `src/rules.rs`), `a_statement_of_what_a_voter_reads_covers_every_field` (entry `src/rules/reads.rs`) | yes |
| 426 | myko-node | Every signature counts one, on disk before it leaves, under a start that is new at each open | `every_signature_counts_one_and_every_start_has_a_name` (`tests/marks.rs`) | yes |
| 427 | myko-node | A voter that is shown its own signature that its journal does not count says so | `a_restored_voter_is_told_by_its_own_signature`, `a_restored_sole_voter_is_told_by_its_entry` (`tests/marks.rs`) | yes |
| 428 | myko-node | A signature that never left is no sign of a rollback | `a_signature_that_never_left_is_no_rollback` (`tests/marks.rs`) | yes |
| 429 | myko-node | A level travels with its statements | `a_level_never_travels_without_its_statements` (`tests/marks.rs`) | yes |
| 430 | myko-node | A source answers nothing to a node that may read nothing of the root | `a_grant_that_ended_ends_what_a_source_gives` (`tests/walks.rs`) | yes |
| 431 | myko-node | A source that cannot read a rule of the root answers nothing | `a_node_that_cannot_read_a_rule_of_the_root_answers_nothing` (`tests/walks.rs`) | yes |
| 432 | myko-node | A part the asker may not read is left out of the entries it is given | `a_source_gives_headers_of_what_the_asker_may_not_read_or_did_not_ask` (`tests/walks.rs`) | yes |
| 433 | myko-node | A part the asker may not read is left out when it names entries | `a_source_gives_headers_of_what_the_asker_may_not_read_or_did_not_ask` (`tests/walks.rs`) | yes |
| 434 | myko-node | What an entity contains is told only to who may read every entity | `a_start_that_was_not_granted_looks_like_one_that_is_not_there` (`tests/walks.rs`) | yes |
| 435 | myko-node | A source tells what an entity contains only while it may read that itself | `a_node_whose_right_ended_passes_on_only_what_it_wrote` (`tests/walks.rs`) | yes |
| 436 | myko-node | A grant that ended gives no right to read | `a_grant_that_ended_ends_what_a_source_gives` (`tests/walks.rs`) | yes |
| 437 | myko-node | A source passes on content only while it may read it itself | `a_node_whose_right_ended_passes_on_only_what_it_wrote` (`tests/walks.rs`) | yes |
| 438 | myko-node | A source whose right ended still gives what it wrote | `a_node_whose_right_ended_passes_on_only_what_it_wrote` (`tests/walks.rs`) | yes |
| 439 | myko-node | A node is given each statement that names it, whatever it asks for | `a_node_whose_right_ended_passes_on_only_what_it_wrote` (`tests/walks.rs`) | yes |
| 440 | myko-node | A part counts as walked only by the word of a node of the owner | `only_a_node_of_the_owner_is_believed` (`tests/walks.rs`) | yes |
| 441 | myko-node | A source whose right to a part ended does not say that it knows the part from the founding on | `a_node_whose_right_ended_passes_on_only_what_it_wrote` (`tests/walks.rs`) | yes |
| 442 | myko-node | A header of an entity that is followed is a gap until its content is held | `a_walk_that_stops_while_entities_move_in_is_not_complete` (`tests/walks.rs`) | yes |
| 443 | myko-node | Every entity that an entry ever placed in what is wanted is followed | `an_entity_moved_here_is_shown_as_not_yet_complete` (`tests/walks.rs`) | yes |
| 444 | myko-node | An asker without the foundings is given both in one reply | `a_change_that_waits_is_given_what_it_rests_on` (`tests/walks.rs`) | yes |
| 445 | myko-node | The headers of a followed entity are asked for themselves | `an_entity_that_moves_in_brings_its_history_and_is_followed_out` (`tests/walks.rs`) | yes |
| 446 | myko-node | What a receipt names and the node lacks is asked about | `a_receipt_that_comes_for_a_header_is_followed_up` (`tests/walks.rs`) | yes |
| 447 | myko-node | The headers are gone over again when a reply names a new receipt or signer | `a_receipt_that_comes_for_a_header_is_followed_up` (`tests/walks.rs`) | yes |
| 448 | myko-node | The content of a header the asker has is given when a part grows | `a_wider_scope_costs_what_it_adds` (`tests/walk_cost.rs`) | yes |
| 449 | myko-node | What the asker has of one part is not given again for another | `a_wider_part_fetches_what_is_missing_and_no_more` (`tests/walks.rs`) | yes |
| 450 | myko-node | Past a fork, an entry the asker has is not given again | `a_fork_inside_a_fork_is_copied_in_the_smallest_replies` (`tests/walks.rs`) | yes |
| 451 | myko-node | Of a chain the asker lists no known entry of, a source gives its newest heads first | `two_nodes_whose_newest_entries_differ_find_where_they_part` (`tests/walks.rs`) | yes |
| 452 | myko-node | A reply holds entries up to the room given, and one more at most | `an_ask_costs_a_source_one_reply_whatever_it_claims` (`tests/walk_cost.rs`) | yes |
| 453 | myko-node | What a waiting change rests on is given whole or in the next reply | `a_source_does_no_more_for_an_ask_than_the_room_is_worth` (`tests/walks.rs`) | yes |
| 454 | myko-node | A source says of a header only what it was told of it | `every_node_holds_and_answers_what_its_scope_covers` (`tests/walk_histories.rs`) | yes |
| 455 | myko-node | Naming an entry gives no content the asker may not read | `a_source_gives_headers_of_what_the_asker_may_not_read_or_did_not_ask` (`tests/walks.rs`) | yes |
| 456 | myko-node | A change that waits for a statement is given that statement | `a_change_that_waits_is_given_what_it_rests_on` (`tests/walks.rs`) | yes |
| 457 | myko-node | The runs of numbers in an ask are counted before its ids | `what_a_reply_says_is_taken_for_the_entry_it_is_of` (`tests/walks.rs`) | yes |
| 458 | myko-node | Only a node of the owner is believed about what is outside | `only_a_node_of_the_owner_is_believed` (`tests/walks.rs`) | yes |
| 459 | myko-node | Only an entry the asker named is noted as outside | `an_entry_that_was_not_named_is_not_noted_as_outside` (`tests/walks.rs`) | yes |
| 460 | myko-node | An entry of another root is not taken from a walk | `a_source_can_make_a_node_store_only_what_it_asked_for` (`tests/walks.rs`) | yes |
| 461 | myko-node | A walk ends when a source says there is more and gives nothing new | `a_walk_from_a_source_that_repeats_itself_ends` (`tests/walks.rs`) | yes |
| 462 | myko-node | A reply that says nothing of what it was asked ends the walk | `a_walk_from_a_source_that_repeats_itself_ends` (`tests/walks.rs`) | yes |
| 463 | myko-node | What is said by number is taken only with an entry that both hold or that a receipt names | `a_number_is_noted_only_with_the_entry_it_names` (`tests/walks.rs`) | yes |
| 464 | myko-node | What is said by number is taken up to that entry and no further | `what_a_source_says_past_the_entry_it_names_is_not_taken` (`tests/walks.rs`) | yes |
| 465 | myko-node | A source speaks by number only before a fork | `a_source_speaks_by_number_only_before_a_fork` (`tests/walks.rs`) | yes |
| 466 | myko-node | No entry is outside of what an entity contains, whoever says so | `no_entry_is_outside_of_what_an_entity_contains` (`tests/walks.rs`) | yes |
| 467 | myko-node | A part is walked only when the source says so in every window | `a_part_is_walked_only_when_every_window_says_so` (`tests/walks.rs`) | yes |
| 468 | myko-node | A chain that was passed over leaves every part unsure | `a_walk_that_passed_over_a_chain_makes_no_part_sure` (`tests/walks.rs`) | yes |
| 469 | myko-node | What a source placed in an entity is followed in the same walk, though the source is not believed | `what_moved_through_is_fetched_from_a_source_that_is_not_believed` (`tests/walks.rs`) | yes |
| 470 | myko-node | A change that the source cannot place is fetched | `a_change_that_the_source_cannot_place_is_fetched` (`tests/walks.rs`) | yes |
| 471 | myko-node | A source tells of a chain that holds a header it cannot explain | `a_partial_source_passes_on_its_doubt_and_what_it_was_told` (`tests/walks.rs`) | yes |
| 472 | myko-node | A source passes on what it was told of a header | `a_partial_source_passes_on_its_doubt_and_what_it_was_told` (`tests/walks.rs`) | yes |
| 473 | myko-node | Each entry that is named takes room in the reply, also one the source lacks | `a_source_does_no_more_for_an_ask_than_the_room_is_worth` (`tests/walks.rs`) | yes |
| 474 | myko-node | A part inside what an entity contains is known when all it is about is followed | `what_an_entity_contains_makes_sure_only_what_is_followed` (`tests/walks.rs`) | yes |
| 475 | myko-node | When the source knows none of the newest entries, older ones are listed | `two_nodes_whose_newest_entries_differ_find_where_they_part` (`tests/walks.rs`) | yes |
| 476 | myko-node | Only a node of the owner sweeps | `a_partial_copy_that_sees_a_parent_removed_sweeps_nothing` (`tests/walks.rs`) | yes |
| 477 | myko-node | A sweep removes an entity only when the node has no gap for it | `a_sweep_needs_both_the_container_and_the_child_whole` (`tests/walks.rs`) | yes |
| 478 | myko-node | A sweep acts only under a container the node has no gap for | `a_sweep_needs_both_the_container_and_the_child_whole` (`tests/walks.rs`) | yes |
| 479 | myko-node | A sweep goes on into what a swept entity contained | `a_sweep_reaches_every_depth_at_once` (`tests/walks.rs`) | yes |
| 480 | myko-node | A part that no source was walked for has a gap | `a_part_is_complete_only_with_the_evidence` (`tests/walks.rs`) | yes |
| 481 | myko-node | A header that nothing explains is a gap | `a_copy_is_exact_or_says_what_it_lacks` (`tests/walks.rs`) | yes |
| 482 | myko-node | A header in a chain that a node of the owner gave is a gap though nothing names the chain | `a_chain_given_by_the_owner_counts_though_its_signer_is_not_named` (`tests/walks.rs`) | yes |
| 483 | myko-node | An entry that a receipt names and the node lacks is a gap | `a_copy_is_exact_or_says_what_it_lacks` (`tests/walks.rs`) | yes |
| 484 | myko-node | An entry the node cannot judge is a gap | `an_entry_that_is_not_judged_leaves_its_subject_unsure` (`tests/walks.rs`) | yes |
| 485 | myko-node | Members whose history is on its way are a gap | `a_walk_that_stops_while_entities_move_in_is_not_complete` (`tests/walks.rs`) | yes |
| 486 | myko-node | An entity that this node sees move in is a gap until its history is held | `an_entity_moved_here_is_shown_as_not_yet_complete` (`tests/walks.rs`) | yes |
| 487 | myko-node | A gap in the open evidence is a gap in every part | `a_part_is_complete_only_with_the_evidence` (`tests/walks.rs`) | yes |
| 488 | myko-node | Past a fork a number explains no header | `a_header_on_another_branch_is_not_explained_by_its_number` (`tests/walks.rs`) | yes |
| 489 | myko-node | A removal that waits for a statement this node was not shown is no gap | `every_node_holds_and_answers_what_its_scope_covers` (`tests/walk_histories.rs`) | yes |
| 490 | myko-node | A reply made before a move was known makes nothing sure of what moved in | `a_reply_made_before_a_move_was_known_makes_nothing_sure` (`tests/walks.rs`) | yes |
| 491 | myko-node | A level waits for every holder, not only the owner's nodes | `a_level_waits_for_every_holder_and_not_only_the_owners_nodes` (`tests/walks.rs`) | yes |
| 492 | myko-node | Whether a level is ready is unsure on a partial copy | `a_holder_that_a_node_cannot_name_leaves_a_level_unsure` (`tests/walks.rs`) | yes |
| 493 | myko-node | The chains a node of the owner gave are known after a restart | `a_chain_given_by_the_owner_counts_though_its_signer_is_not_named` (`tests/walks.rs`) | yes |
| 494 | myko-node | What was said of headers is known after a restart | `each_commit_of_a_walk_can_fail_and_the_next_walk_ends_the_same` (`tests/walk_failures.rs`) | yes |
| 495 | myko-node | What a source gave of a forked chain is listed in the next ask | `a_fork_inside_a_fork_is_copied_in_the_smallest_replies` (`tests/walks.rs`) | yes |
| 496 | myko-node | Nothing is kept of a root the node was not told to copy | `a_root_that_nobody_asked_for_costs_a_node_nothing` (`tests/walks.rs`) | yes |
| 497 | myko-node | The founding of a principal that something kept names is taken | `a_level_waits_for_every_holder_and_not_only_the_owners_nodes` (`tests/walks.rs`) | yes |
| 498 | myko-node | A grant that stands lets the founding of its principal in | `a_holder_that_a_node_cannot_name_leaves_a_level_unsure` (`tests/walks.rs`) | yes |
| 499 | myko-node | A holder that cannot be named is a gap in the holders and in a level | `a_holder_that_a_node_cannot_name_leaves_a_level_unsure` (`tests/walks.rs`) | yes |
| 500 | myko-node | A grant whose nodes cannot be named is named to the source | `a_holder_that_a_node_cannot_name_leaves_a_level_unsure` (`tests/walks.rs`) | yes |
| 501 | myko-node | A source gives the founding of the principal a grant is for | `a_holder_that_a_node_cannot_name_leaves_a_level_unsure` (`tests/walks.rs`) | yes |
| 502 | myko-node | An offer is kept only when this node copies the lender's root or a node of the owner gave it | `an_offer_is_taken_only_from_a_lender_that_was_asked_for` (`tests/walks.rs`) | yes |
| 503 | myko-node | The owner's other nodes take an offer from the one that took it | `an_offer_is_taken_only_from_a_lender_that_was_asked_for` (`tests/walks.rs`) | yes |
| 504 | myko-node | An entry that waits brings a principal's founding in only when it is a founding or an offer that was taken | `a_change_that_waits_brings_no_founding_in` (`tests/walks.rs`) | yes |
| 505 | myko-node | A lender gives its own offer before anything names it | `an_offer_is_taken_only_from_a_lender_that_was_asked_for` (`tests/walks.rs`) | yes |
| 506 | myko-node | An offer goes whole to every node of the borrower | `an_offer_is_taken_only_from_a_lender_that_was_asked_for` (`tests/walks.rs`) | yes |
| 507 | myko-node | An offer that waits is named to the source | `an_offer_is_taken_only_from_a_lender_that_was_asked_for` (`tests/walks.rs`) | yes |
| 508 | myko-node | A source gives the lender's founding with an offer | `an_offer_is_taken_only_from_a_lender_that_was_asked_for` (`tests/walks.rs`) | yes |
| 509 | myko-node | A source gives a statement before the founding of whom it names | `every_node_holds_and_answers_what_its_scope_covers` (`tests/walk_histories.rs`) | yes |
| 510 | myko-node | An entry that shows an entity in a start is named to a source when no number explains it | `an_entity_shown_by_an_entry_past_a_fork_is_settled_by_a_walk` (`tests/walks.rs`) | yes |
| 511 | myko-node | A note is stored before the node acts on it | `each_commit_of_a_walk_can_fail_and_the_next_walk_ends_the_same` (`tests/walk_failures.rs`) | yes |
| 512 | myko-node | A walk goes on when another source brought its page first | `a_walk_goes_on_when_another_source_brought_its_page_first` (`tests/walks.rs`) | yes |
| 513 | myko-node | A source that hands on strangers' chains without end is left | `a_source_that_hands_on_strangers_without_end_is_left` (`tests/walks.rs`) | yes |
| 514 | myko-node | A grant to a principal the source does not know leaves no part unsure | `a_grant_to_a_principal_nobody_knows_yet_leaves_no_part_unsure` (`tests/walks.rs`) | yes |
| 515 | myko-node | A source does not say that such a grant is not the asker's | `a_source_leaves_open_what_it_cannot_say` (`tests/walks.rs`) | yes |
| 516 | myko-node | A build that reads no container is never sure of what one contains | `a_build_that_reads_no_container_is_never_sure_of_what_one_contains` (`tests/walks.rs`) | yes |
| 517 | myko-node | Where a walk is is noted after each reply | `walks_that_are_always_cut_bring_a_thousand_chains` (`tests/walk_cuts.rs`) | yes |
| 518 | myko-node | A walk that began in the middle goes through all of it before it is through | `a_walk_that_went_on_is_through_only_after_every_chain` (`tests/walk_cuts.rs`) | yes |
| 519 | myko-node | A source goes on from its own place, though another one is further | `a_source_that_never_came_back_hides_no_chain_of_another` (`tests/walk_cuts.rs`) | yes |
| 520 | myko-node | A source that was not asked before goes on where the furthest one of the owner is | `another_source_goes_on_where_the_first_one_was` (`tests/walk_cuts.rs`) | yes |
| 521 | myko-node | The place of a source that is not believed makes no part sure | `a_part_is_not_sure_by_the_word_of_a_source_that_is_not_believed` (`tests/walk_cuts.rs`) | yes |
| 522 | myko-node | Each reply that moves a walk on says which parts the source knows | `a_part_is_not_sure_by_the_word_of_a_source_that_is_not_believed` (`tests/walk_cuts.rs`) | yes |
| 523 | myko-node | A page moves the walk past the chains before the one it ends in | `chains_that_nothing_names_are_passed_like_any_other` (`tests/walk_cuts.rs`) | yes |
| 524 | myko-node | A page moves the walk past no chain that it broke off in | `a_walk_that_was_cut_goes_on_and_gives_nothing_twice` (`tests/walks.rs`) | yes |
| 525 | myko-node | A page moves the walk past no chain with an entry that was not taken | `an_entry_that_came_damaged_is_asked_for_again` (`tests/walk_cuts.rs`) | yes |
| 526 | myko-node | A page moves the walk past no chain that the source has another branch of | `the_other_branch_of_a_chain_comes_by_walks_that_are_cut` (`tests/walk_cuts.rs`) | yes |
| 527 | myko-node | A page with the foundings moves the walk past no chain | `foundings_that_come_first_move_a_walk_past_no_chain` (`tests/walk_cuts.rs`) | yes |
| 528 | myko-node | A walk goes on after the headers it asked about | `headers_that_stay_in_question_do_not_hold_up_a_walk_that_is_cut` (`tests/walk_cuts.rs`) | yes |
| 529 | myko-node | How far back a walk listed a forked chain is noted | `the_other_branch_of_a_chain_comes_by_walks_that_are_cut` (`tests/walk_cuts.rs`) | yes |
| 530 | myko-node | What the source gave of a forked chain is noted | `the_other_branch_of_a_chain_comes_by_walks_that_are_cut` (`tests/walk_cuts.rs`) | yes |
| 531 | myko-node | The chains that nothing names are noted while the walk is before them | `chains_that_nothing_names_are_passed_like_any_other` (`tests/walk_cuts.rs`) | yes |
| 532 | myko-node | A node that stops copying forgets where its walks were | `a_node_that_stops_copying_forgets_where_a_walk_was` (`tests/walk_cuts.rs`) | yes |
| 533 | myko-node | A reply that comes after a node stopped copying notes nothing | `a_node_that_stops_copying_forgets_where_a_walk_was` (`tests/walk_cuts.rs`) | yes |
| 534 | myko-node | A source that refuses keeps its place | `a_source_that_refuses_keeps_its_place` (`tests/walk_cuts.rs`) | yes |
| 535 | myko-node | A stopped node answers no question about a copy, and gives the error of its journal | `a_received_entry_that_is_not_stored_is_not_answered_for` (`tests/journal_failure.rs`) | yes |
| 536 | myko-node-store | A note reaches the disk in one commit with every entry that waits | `a_note_is_stored_at_once_with_every_entry_that_waits` (`node-store/tests/notes.rs`) | yes |
| 537 | myko-journal-redb | A journal of an older layout is refused by name | `a_journal_of_an_older_layout_is_refused_by_name_and_left_as_it_was` (`node-store/tests/refused_files.rs`) | yes |
| 538 | myko-node | A place before the first chain that is taken over says nothing of any part | `a_place_before_the_first_chain_leaves_no_part_unsure` (`tests/walk_cuts.rs`) | yes |
| 539 | myko-node | An entry that carries a version ends the open try for it | `a_walk_ends_the_try_for_a_version_that_it_brings` (`tests/walk_decisions.rs`) | yes |
| 540 | myko-node | A try that ends so leaves its round to the node as its own | `no_version_is_decided_two_ways_and_every_one_can_be_decided` (`tests/rounds.rs`) | yes |
| 541 | myko-node | A try whose round led to the version keeps its round | `a_late_vote_after_a_walk_writes_no_second_entry` (`tests/walk_decisions.rs`) | yes |
| 542 | myko-node | An older version ends no try for a later one | `no_version_is_decided_two_ways_and_every_one_can_be_decided` (`tests/rounds.rs`) | yes |
| 543 | myko-node | A try that goes on in its round is for the next version from then on | `a_try_for_the_next_version_outlives_an_entry_that_arrives` (`tests/walk_decisions.rs`) | yes |
| 544 | myko-node | A version that an entry carries is not written again | `a_late_vote_after_a_walk_writes_no_second_entry` (`tests/walk_decisions.rs`) | yes |
| 545 | myko-node | The notes of walks and those of a voter are told apart | `a_voter_that_walks_keeps_both_kinds_of_notes` (`tests/walk_decisions.rs`) | yes |
| 546 | myko-node | A sweep leaves what the voters decided | `a_sweep_leaves_what_the_voters_decided` (`tests/walk_decisions.rs`) | yes |
| 547 | myko-journal | A note that is removed is gone, in the order of the edits | `the_memory_journal_keeps_the_journal_contract` (journal `src/memory.rs`), `the_redb_journal_keeps_the_journal_contract` (journal-redb) | yes |
| 548 | myko-node | Every reply costs one of the replies that may bring nothing, unless the asker holds more after it or has a question of its own behind it | `a_far_number_is_not_walked_to_one_by_one` (`tests/walk_liars.rs`) | yes |
| 549 | myko-node | An entry of a stranger pays for no reply | `strangers_do_not_pay_for_replies_that_bring_nothing` (`tests/walk_liars.rs`) | yes |
| 550 | myko-node | An entry that counts pays for one more reply | `entries_that_are_believed_pay_for_replies_that_bring_nothing` (`tests/walk_liars.rs`) | yes |
| 551 | myko-node | What is kept and not believed stays within the room of its source, over walks and restarts | `many_walks_from_one_source_share_its_room` (`tests/walk_liars.rs`) | yes |
| 552 | myko-node | An entry that is believed later gives its room back | `an_entry_that_is_believed_later_leaves_its_room_to_others` (`tests/walk_liars.rs`) | yes |
| 553 | myko-node | What a node of the owner gives takes up no room | `a_node_of_the_owner_is_charged_for_nothing` (`tests/walk_liars.rs`) | yes |
| 554 | myko-node | What an unbelieved source says of headers takes up room | `a_header_is_not_placed_by_the_word_of_a_source_that_is_not_believed` (`tests/walks.rs`) | yes |
| 555 | myko-node | A node that stops copying gives the room back | `a_node_that_stops_copying_gives_the_room_back` (`tests/walk_liars.rs`) | yes |
| 556 | myko-node | A walk that had no room for something is not through | `whatever_a_source_says_a_walk_ends_and_keeps_a_bounded_amount` (`tests/walk_liar_histories.rs`) | yes |
| 557 | myko-node | An entry that was given and not taken has to come again before a walk is through | `whatever_a_source_says_a_walk_ends_and_keeps_a_bounded_amount` (`tests/walk_liar_histories.rs`) | yes |
| 558 | myko-node | The same holds over a cut | `an_entry_that_was_not_taken_is_remembered_over_a_cut` (`tests/walk_liars.rs`) | yes |
| 559 | myko-node | The replies that brought nothing are counted over cuts | `replies_that_bring_nothing_are_counted_over_walks_that_are_cut` (`tests/walk_liars.rs`) | yes |
| 560 | myko-node | The place of a source that is not believed is lent to no other, and says nothing of the parts | `the_place_of_a_source_that_is_not_believed_is_its_own` (`tests/walk_liars.rs`) | yes |
| 561 | myko-node | Only a header that is held, or the end of a run, is passed for free | `a_far_number_is_not_walked_to_one_by_one` (`tests/walk_liars.rs`), `every_node_holds_and_answers_what_its_scope_covers` (`tests/walk_histories.rs`) | yes |
| 562 | myko-node | Only a chain that was listed is listed further back | `a_source_that_always_has_one_more_stranger_is_left` (`tests/walk_liars.rs`) | yes |
| 563 | myko-node | A reply after the end changes nothing | `a_reply_that_comes_late_leaves_the_end_as_it_was` (`tests/walk_liars.rs`) | yes |
| 564 | myko-node | An answer that fits no ask is a fault, and no refusal | `an_answer_about_nothing_that_was_asked_is_a_fault` (`tests/walk_liars.rs`) | yes |
| 565 | myko-node | A last page that came damaged is asked for again | `a_last_page_that_came_damaged_is_asked_for_again` (`tests/walk_liars.rs`) | yes |
| 566 | myko-node | What is said twice of a header is looked at once | `counts_that_are_said_again_cost_nothing` (`tests/walk_liars.rs`) | yes |
| 567 | myko-node | The pass that ends a walk goes on over cuts | `walks_that_are_always_cut_come_to_the_end` (`tests/walk_cuts.rs`) | yes |
| 568 | myko-node | A walk that was left with nothing to ask begins again | `a_walk_that_was_left_with_nothing_to_ask_begins_again` (`tests/walk_cuts.rs`) | yes |
| 569 | myko-node | A chain that is named after the walk passed it is asked for | `whatever_a_source_says_a_walk_ends_and_keeps_a_bounded_amount` (`tests/walk_liar_histories.rs`) | yes |
| 570 | myko-node | An entry of another chain says nothing of the one it is listed for | `an_entry_of_another_chain_says_nothing_of_the_one_it_is_listed_for` (`tests/walks.rs`) | yes |
| 571 | myko-node | Every read of a stopped node answers the error of its journal | `every_read_of_a_node_can_answer_with_an_error` (`tests/journal_failure.rs`) | yes |
| 572 | myko-node | The end of a transaction is shown only to one who reads all of the root | `the_end_of_a_transaction_is_not_shown_to_one_who_reads_a_part` (`tests/walks.rs`) | yes |
| 600 | myko-node | A copy of a voter's disk that writes on brings back nothing the voter took away | `a_copy_of_a_voters_disk_brings_back_nothing_the_voter_took_away` (`tests/removal_is_final.rs`) | yes |
| 601 | myko-node | Receipts on either branch of a fork bring nothing back | `receipts_on_either_branch_bring_back_nothing` (`tests/removal_is_final.rs`) | yes |
| 602 | myko-node | A voter restored from a backup brings nothing back | `a_voter_restored_from_a_backup_brings_back_nothing` (`tests/removal_is_final.rs`) | yes |
| 603 | myko-node | A header that may be a removal past a fork leaves the write unsettled | `a_header_of_a_forked_removal_leaves_the_write_unsettled` (`tests/removal_is_final.rs`) | yes |
| 604 | myko-node | Only a new grant lets in again, and it does | `a_removal_on_a_branch_nobody_covers_cuts_until_a_new_grant` (`tests/removal_is_final.rs`) | yes |
| 605 | myko-node | A fork leaves the last entry that each removal names | `a_fork_leaves_the_last_entry_of_each_removal` (`tests/removal_is_final.rs`) | yes |
| 606 | myko-node | A lender's fork brings back no lent node | `a_lenders_fork_brings_back_no_lent_node` (`tests/removal_is_final.rs`) | yes |
| 607 | myko-node | A lending whose acceptance was removed is not accepted again | `a_removed_acceptance_is_not_given_again` (`tests/removal_is_final.rs`) | yes |
| 608 | myko-node | A voter's receipt on a branch that never named the removal finishes work, whoever covers that branch | `a_voter_that_has_not_heard_finishes_work_beside_its_fork` (`tests/removal_is_final.rs`) | yes |
| 609 | myko-node | A removal is the reason that is given, though the statement expired too | `an_expired_lending_shows_that_its_acceptance_was_removed` (`tests/removal_is_final.rs`) | yes |
| 610 | myko-node | A signer that holds a removal on a forked chain names it, and finishes nothing after it, for a grant and for a lending | `a_signer_that_holds_a_removal_on_a_forked_chain_finishes_nothing_after_it` (`tests/named_removals.rs`) | yes |
| 611 | myko-node | A removal that names the last entry cuts what comes after it, whatever a receipt covers. One that names none leaves finished work | `only_a_removal_that_names_no_entry_leaves_finished_work` (`tests/named_removals.rs`) | yes |
| 612 | myko-node | The removal of an acceptance leaves finished work too | `a_removed_acceptance_leaves_finished_work` (`tests/named_removals.rs`) | yes |
| 613 | myko-node | A signer names a removal that it holds as a header or that waits | `a_signer_names_a_removal_that_it_cannot_read_or_place_yet` (`tests/named_removals.rs`) | yes |
| 614 | myko-node | A signer that lacks the acceptance of a lending finishes nothing under it | `a_signer_finishes_nothing_under_a_lending_whose_acceptance_it_lacks` (`tests/named_removals.rs`) | yes |
| 615 | myko-node | A receipt names nothing that a stranger signed | `a_strangers_removal_is_in_no_receipt` (`tests/named_removals.rs`) | yes |
| 616 | myko-node | A removal is named once in a signer's chain | `a_removal_is_named_once_in_a_signers_chain` (`tests/named_removals.rs`) | yes |
| 617 | myko-node | A write is not settled while a removal that could withdraw it waits for an entry | `a_removal_that_waits_for_an_entry_leaves_the_write_unsettled` (`tests/seen.rs`) | yes |
| 618 | myko-node | A voter speaks for the first branch it names, and for no other | `receipts_on_either_branch_bring_back_nothing` (`tests/removal_is_final.rs`) | yes |
| 619 | myko-entry | A receipt names removals once each, in id order | `a_receipt_names_removals_once_in_id_order` (entry `src/rules.rs`) | yes |
| 620 | myko-node | An entry past a fork is not settled while a header of a voter waits, though it rests on no statement | `a_header_that_waits_leaves_an_entry_past_a_fork_unsettled` (`tests/removal_is_final.rs`) | yes |
| 621 | myko-node | Of an acceptance set aside and an end that passed, the acceptance is the reason that is given | `an_acceptance_past_a_fork_is_the_reason_before_the_time` (`tests/seen.rs`) | yes |
| 622 | myko-node | A receipt ends before a write whose content, statement or acceptance its signer lacks, and covers it and names the removal once those arrive | `a_signer_covers_no_write_whose_right_it_cannot_judge` (`tests/named_removals.rs`) | yes |
| 623 | myko-node | A receipt goes on past an entry that is refused for good, and ends before one that the build does not read or judge, or that waits for a founding | `a_receipt_ends_before_what_its_signer_cannot_judge` (`tests/rules.rs`) | yes |
| 624 | myko-node | A write under a statement that is refused for good is judged, and one under a statement that is lost is not | `a_chain_goes_on_past_a_right_that_is_refused_for_good` (`tests/named_removals.rs`) | yes |
| 625 | myko-node | A signer that could not judge an entry below a fork covers the chain as far as the fork once it can | `a_signer_catches_up_as_far_as_a_fork` (`tests/named_removals.rs`) | yes |
| 626 | myko-node | A node that is not on the owner's list signs no receipt | `a_node_that_is_not_on_the_owners_list_signs_no_receipt` (`tests/named_removals.rs`) | yes |
| 627 | myko-node | A signer with no vote expires nothing by a fork once a voter named its receipt, and a voter does | `a_signer_with_no_vote_expires_nothing_by_a_fork_once_a_voter_named_its_receipt` (`tests/spans.rs`) | yes |
| 628 | myko-node | A signer that went back to an older disk covers what it can judge now, whatever its own later receipt says | `a_restored_signer_covers_what_it_can_judge_now` (`tests/named_removals.rs`) | yes |
| 629 | myko-entry | A tag or a well-formed algorithm that the build does not know makes content a later form. Anything else that it cannot read is garbage | `garbage_in_a_known_kind_is_no_later_form` (entry `src/statement_rules.rs`) | yes |
| 630 | myko-node | A later form of a known kind waits for a reader, is named, holds back what a removal could cut, and is judged by the build that reads it | `a_form_that_an_older_build_could_not_read_is_judged_after_an_upgrade` (`tests/receipt_stops.rs`) | yes |
| 631 | myko-node | A node says at which entry its receipts stop, since when, and how far they came | `a_node_says_where_its_receipts_stop_and_since_when` (`tests/receipt_stops.rs`) | yes |
| 632 | myko-node | A stop names a lost entry, a lost statement, a form that is not read, or a fork. Garbage stops nothing | `a_stop_says_what_is_missing` (`tests/receipt_stops.rs`) | yes |
| 633 | myko-node | A stop follows a statement that waits to what it waits for, and names a lending that nobody accepted | `a_stop_follows_a_statement_to_what_that_waits_for` (`tests/receipt_stops.rs`) | yes |
| 634 | myko-node | A decided version stands when the right of its carrier is withdrawn | `a_decided_version_outlives_the_right_it_was_written_under` and `a_version_carried_under_a_grant_outlives_the_grant` (`tests/strict_removals.rs`) | yes |
| 635 | myko-node | Votes count on when every statement for the nodes that gave them is removed | `votes_outlive_the_rights_of_the_nodes_that_gave_them` (`tests/strict_removals.rs`) | yes |
| 636 | myko-node | A change of the node list is not judged, takes back no decided version, and stops a receipt | `a_change_of_the_list_takes_back_no_decided_version` (`tests/strict_removals.rs`) | yes |
| 637 | myko-node | A version stands through any copy, and once a later one is known only the lowest copy counts, cut or not | `a_version_stands_through_any_copy_of_it` (`tests/strict_removals.rs`) | yes |
| 638 | myko-node | A receipt says nothing of promises and votes. It goes past a decided version, one without a majority and a level nobody states to read, and ends before one of a later list | `a_receipt_goes_past_what_its_signer_can_judge_of_a_decision` (`tests/strict_removals.rs`) | yes |
| 639 | myko-node | A right that rests on a statement refused for good is judged, though a statement between them lacks its place, and a receipt covers it | `a_right_that_is_refused_for_good_waits_for_no_place` (`tests/receipt_stops.rs`) | yes |
| 640 | myko-node | Whatever a source draws, a walk takes no more replies, disk and memory than its rule says | `whatever_is_drawn_a_walk_costs_what_its_rule_says` (`tests/walk_hostile.rs`) | yes |
| 641 | myko-node | A source that answers as a node does is never at fault | `a_source_that_answers_as_a_node_does_is_never_at_fault` (`tests/walk_honest.rs`) | yes |
| 642 | myko-node | The headers of a signer that may only read earn nothing, and are not kept | `the_headers_of_a_reader_get_a_walk_no_further` (`tests/walk_liars.rs`) | yes |
| 643 | myko-node | A chain whose signer may not write is no gap, and the answer names it | `a_header_of_a_reader_is_no_gap` (`tests/walk_liars.rs`) | yes |
| 644 | myko-node | A room that is too small is no fault of the source, and the end names one to walk with next | `a_room_that_is_too_small_is_no_fault_of_the_source` (`tests/walk_liars.rs`) | yes |
| 645 | myko-node | A chain that was left out is asked for once its signer may write | `a_chain_that_was_left_out_is_asked_for_once_its_signer_may_write` (`tests/walk_rights.rs`) | yes |
| 646 | myko-node | A chain that was left out is behind until all that was seen of it is held | `a_chain_that_came_in_part_is_still_behind` (`tests/walk_rights.rs`) | yes |
| 647 | myko-node | A node that stops copying forgets which chains it left out | `a_node_that_stops_copying_forgets_what_it_left_out` (`tests/walk_rights.rs`) | yes |
| 648 | myko-node | A walk ends `Through` when a removal arrives in the middle of it, and the entries it leaves count | `a_removal_that_arrives_in_the_middle_of_a_walk` (`tests/walk_rights.rs`) | yes |
| 649 | myko-node | A removal that a receipt names is a gap until it is held | `a_removal_that_a_receipt_names_is_a_gap_until_it_comes` (`tests/walk_rights.rs`) | yes |
| 650 | myko-node | The two foundings of a root need no room | `the_foundings_need_no_room` (`tests/walk_rights.rs`) | yes |
| 651 | myko-node | A header is worth what its signer may do at that point of its chain | `a_header_is_worth_what_its_signer_may_do` (`tests/walk_rights.rs`) | yes |
| 652 | myko-node | A header of a voter that lent a node is a gap | `a_header_of_a_voter_that_lent_a_node_is_a_gap` (`tests/walk_rights.rs`) | yes |
| 653 | myko-node | What fits by the end of a pass is asked for again in the same walk | `an_entry_that_fits_by_the_end_of_a_pass_is_asked_for_again` (`tests/walk_liars.rs`) | yes |
| 654 | myko-node | More entries without a place than there is room to remember keep a walk from being through | `more_than_a_walk_can_remember_keeps_it_from_being_through` (`tests/walk_liars.rs`) | yes |
| 655 | myko-node | What an unbelieved source says of a header needs room by its length | `a_long_name_needs_room` (`tests/walk_liars.rs`) | yes |
| 656 | myko-node | A source that came to its end begins at the first chain again, while another one has a place | `a_source_that_came_to_its_end_begins_at_the_start_again` (`tests/walk_cuts.rs`) | yes |
| 657 | myko-node | An ask names about twice what the last reply got through | `an_ask_names_about_as_much_as_a_reply_has_room_for` (`tests/walks.rs`) | yes |
| 658 | myko-node | The room that an end names would have held all that the source gave | `the_room_that_an_end_names_would_have_done` (`tests/walk_liars.rs`) | yes |
| 659 | myko-node | A reply looks at each chain and each branch once, however many entries of it come | `entries_that_come_before_a_branch_that_was_given_cost_little` (`tests/walk_liars.rs`) | yes |
| 660 | myko-node | What a reply says of a chain is taken for what was asked, also when a receipt in the same reply names more of it | `a_receipt_does_not_undo_what_its_own_reply_says` (`tests/walks.rs`) | yes |
| 661 | myko-node | Each thing that a reply says of what was asked is taken once, however often it is said | `what_a_reply_says_again_costs_little` (`tests/walk_liars.rs`) | yes |
| 662 | myko-node | The asker puts each of its questions once in a pass, also when a receipt names more | `a_receipt_has_no_question_asked_twice` (`tests/walk_liars.rs`) | yes |
| 663 | myko-node | A right that comes in a walk has the same walk ask again for the chain that it left out | `a_right_that_comes_in_a_walk_has_it_ask_again` (`tests/walk_rights.rs`) | yes |
| 664 | myko-node | A right that comes in the last pass leaves the walk broken off, and not through | `a_right_that_comes_in_the_last_pass_leaves_the_walk_broken_off` (`tests/walk_rights.rs`) | yes |
| 665 | myko-node | To pass a chain that is left out costs the source nothing | `many_chains_that_are_left_out_are_no_fault_of_the_source` (`tests/walk_rights.rs`) | yes |
| 666 | myko-node | A note of a chain that is held by now is no gap, also after a stop between the two | `a_note_that_outlives_what_it_is_of_is_no_gap` (`tests/walk_rights.rs`) | yes |
| 667 | myko-node | A source whose entries another one brought first is not at fault | `a_source_that_is_always_second_is_not_at_fault` (`tests/walk_rights.rs`) | yes |
| 668 | myko-node | To look back in a chain costs the source nothing | `a_source_with_other_branches_is_not_at_fault` (`tests/walk_rights.rs`) | yes |
| 669 | myko-node | Foundings from which this build cannot tell the owner end the walk with no fault | `foundings_that_cannot_be_read_are_no_fault_of_the_source` (`tests/walk_rights.rs`) | yes |
| 670 | myko-node | What a node of the owner says of an entry that is not held is kept, and the next walk asks about those after it | `what_an_owners_node_says_of_an_entry_is_kept_for_the_next_walk` (`tests/walk_rights.rs`) | yes |
| 671 | myko-node | An entry that a receipt names as a removal, and that the asker does not hold, is asked for by its id | `an_entry_that_a_receipt_names_as_a_removal_is_asked_for` (`tests/walk_rights.rs`) | yes |
| 672 | myko-node | Once a node of the owner says that such an entry is no evidence, it is no gap | `an_entry_that_a_receipt_names_as_a_removal_is_asked_for` (`tests/walk_rights.rs`) | yes |
| 673 | myko-node | A version that no entry carries does not come by a walk, and it comes once a voter without a fork carries it | `a_version_that_no_entry_carries_comes_once_a_voter_carries_it` (`tests/walk_decisions.rs`) | yes |
| 674 | myko-node | What an asker holds of another root is in none of its asks, whatever a source gives | `an_ask_names_no_chain_of_another_root` (`tests/walk_tells.rs`) | yes |
| 675 | myko-node | The founding of the owner, which an honest source gives, has nothing of the owner's own root named | `the_founding_of_the_owner_has_nothing_of_its_root_named` (`tests/walk_tells.rs`) | yes |
| 676 | myko-node | An asker that holds another root asks the same, to the byte, as one that does not | `what_is_held_of_another_root_changes_no_ask` (`tests/walk_tells.rs`) | yes |
| 677 | myko-node | The same when a receipt under this root names a chain and a removal of the other | `a_receipt_that_names_another_root_brings_out_nothing_of_it` (`tests/walk_tells.rs`) | yes |
| 678 | myko-node | A chain that was left out is named to no source | `a_chain_that_was_left_out_is_named_to_nobody` (`tests/walk_tells.rs`) | yes |
| 679 | myko-node | A source answers the same, to the byte, whether or not it holds the other root that an ask names | `what_a_source_holds_of_another_root_changes_no_answer` (`tests/walk_tells.rs`) | yes |
| 680 | myko-node | A source that goes through a long run a little at a time is not at fault, also over cuts, and the end names no limit | `a_slow_source_is_not_at_fault` (`tests/walk_liars.rs`) | yes |
| 681 | myko-node | With the default limits a source with 200 bytes for a reply is too slow, and one with 300 is not | `by_default_only_a_source_with_hardly_any_room_is_too_slow` (`tests/walk_liars.rs`) | yes |
| 682 | myko-node | What had no room is remembered over a cut, so the end speaks of the room | `what_had_no_room_is_remembered_over_a_cut` (`tests/walk_liars.rs`) | yes |
| 683 | myko-node | A source gets through no more than it was asked, whatever it says | `a_source_gets_through_no_more_than_it_was_asked` (`tests/walk_liars.rs`) | yes |
| 684 | myko-node | A refused entry takes room, though its signer has a right to write | `what_a_writer_may_not_write_takes_room` (`tests/walk_rights.rs`) | yes |
| 685 | myko-node | The note of what an entry took goes once the entry counts | `a_charge_goes_once_the_entry_counts` (`tests/walk_rights.rs`) | yes |
| 686 | myko-node | What a node of the owner says again of a header is nothing new, so it is left too | `whatever_a_source_says_a_walk_ends_and_keeps_a_bounded_amount` (`tests/walk_liar_histories.rs`) | yes |
| 687 | myko-node | What a source says by number counts only up to a head that the asker holds in that place, or that a receipt names | `a_head_that_is_held_in_another_place_says_nothing` (`tests/walk_rights.rs`) | yes |
| 688 | myko-node | A place that is borrowed for a new source names a chain that is held | `a_place_that_is_borrowed_names_a_chain_that_is_held` (`tests/walk_tells.rs`) | yes |
| 689 | myko-node | The same for asks when the asker holds headers of the other root alone, whatever a source draws | `whatever_is_drawn_a_walk_costs_what_its_rule_says` (`tests/walk_hostile.rs`) | yes |
| 690 | myko-node | What a source marks of numbers that a receipt names under this root is taken the same, whatever is held of them under another root | `a_mark_brings_out_nothing_of_another_root` (`tests/walk_tells.rs`) | yes |
| 691 | myko-node | An entry that is held under another root fills no gap under this one | `an_entry_of_another_root_fills_no_gap` (`tests/walk_tells.rs`) | yes |
| 692 | myko-node | A walk takes a founding only when something under its own root waits for it | `a_founding_that_another_root_waits_for_is_not_taken` (`tests/walk_tells.rs`) | yes |
| 693 | myko-node | A statement that an entry names under another root is asked for like one that is not held | `a_statement_of_another_root_is_asked_for_as_one_that_is_not_held` (`tests/walk_tells.rs`) | yes |
| 694 | myko-node | An entry that says it comes after one of another root waits, whether or not that one is held | `a_link_into_another_root_is_taken_as_one_to_nothing` (`tests/walk_tells.rs`) | yes |
| 695 | myko-node | A source gives the founding of a principal only when something that counts under the root names the principal | `a_source_does_not_tell_whom_it_knows_from_elsewhere` (`tests/walk_tells.rs`) | yes |
| 696 | myko-node | A place that is borrowed names no chain of which no entry is held | `a_place_that_is_borrowed_names_no_chain_without_an_entry` (`tests/walk_tells.rs`) | yes |
| 697 | myko-node | How long a walk is does not follow a number that a receipt names | `how_long_a_walk_is_does_not_follow_a_number_that_is_written` (`tests/walk_written.rs`) | yes |
| 698 | myko-node | A header that is held pays once for what explains it | `a_header_is_explained_once` (`tests/walk_written.rs`) | yes |
| 699 | myko-node | What a slow source of the owner said of a long run is not asked again, also after a restart | `what_a_slow_source_of_the_owner_said_is_not_asked_again` (`tests/walk_written.rs`) | yes |
| 700 | myko-node | What two walks were told of a run explains it together | `two_things_said_of_a_run_explain_it_together` (`tests/walk_written.rs`) | yes |
| 701 | myko-node | A change by a grant is judged by the grant under this root before the person is looked up | `a_stranger_that_names_a_person_is_not_told_whether_they_are_known` (`tests/walk_tells.rs`) | yes |
| 702 | myko-node | An offer that no voter of the lender signed changes no ask | `a_stranger_that_names_a_person_is_not_told_whether_they_are_known` (`tests/walk_tells.rs`) | yes |
| 703 | myko-node | An offer is asked about only once the owner accepted it, and is no gap before | `an_offer_is_asked_about_once_the_owner_accepted_it` (`tests/walk_tells.rs`) | yes |
| 704 | myko-node | An offer that is refused has no founding taken for it | `whatever_is_drawn_a_walk_costs_what_its_rule_says` (`tests/walk_hostile.rs`) | yes |
| 705 | myko-node | A head that names an entry of another root is taken as one that is not held | `a_removal_that_leaves_an_entry_of_another_root_tells_nothing_of_it` (`tests/walk_tells.rs`) | yes |
| 706 | myko-node | What an answer lacks does not follow a link into another root | `what_an_answer_lacks_does_not_follow_another_root` (`tests/walk_tells.rs`) | yes |
| 707 | myko-node | A source looks up whom a grant is for only when the grant is permitted | `a_grant_that_does_not_count_tells_no_node_that_its_person_is_known` (`tests/walk_tells.rs`) | yes |
| 708 | myko-node | What is said by number is taken only for the branch that the source names | `what_is_said_by_number_is_said_of_one_branch` (`tests/walk_written.rs`) | yes |
| 709 | myko-node | What was told of one branch gives way when the source holds another | `what_was_told_of_one_branch_gives_way_to_another` (`tests/walk_written.rs`) | yes |
| 710 | myko-node | What was told goes on when the chain grows | `what_was_told_goes_on_when_the_chain_grows` (`tests/walk_written.rs`) | yes |
| 711 | myko-node | The next ask begins after what every part was told | `a_run_is_asked_about_from_the_part_that_was_told_least` (`tests/walk_written.rs`) | yes |
| 712 | myko-node | To get past a header that is held is a step | `to_get_past_a_header_that_is_held_is_a_step` (`tests/walk_written.rs`) | yes |
| 713 | myko-node | A slow end says whether the next walk comes further | `a_slow_end_says_whether_the_next_walk_comes_further` (`tests/walk_written.rs`) | yes |
| 714 | myko-node | Of numbers that are not held only what goes on from the first untold one is kept | `a_number_that_was_left_out_stays_a_gap` (`tests/walk_written.rs`) | yes |
| 715 | myko-node | A reply that adds nothing to what was told by number writes no note of it | `a_number_that_was_left_out_stays_a_gap` (`tests/walk_written.rs`) | yes |
| 716 | myko-node | Each header that is held and that a node of the owner explains pays for one reply | `each_header_that_is_explained_pays_for_a_reply` (`tests/walk_written.rs`) | yes |
| 717 | myko-node | What is said of a number that only a receipt names pays for no reply | `how_long_a_walk_is_does_not_follow_a_number_that_is_written` (`tests/walk_written.rs`) | yes |
| 718 | myko-node | What was told of a branch is kept only when the source names the end of it | `what_was_told_is_not_joined_to_a_branch_that_does_not_name_its_end` (`tests/walk_written.rs`) | yes |
| 719 | myko-node | What was told of one end counts for no other end of the chain | `what_was_told_of_one_end_says_nothing_of_another_at_its_number` (`tests/walk_written.rs`) | yes |
| 720 | myko-node | An offer is not taken before the founding that says who may sign it, unless a node of the owner gave it | `a_lending_is_its_lenders_statement_about_its_own_node_and_sits_under_the_borrower` (`tests/statements.rs`) | yes |
| 721 | myko-node | A header of a right that was removed is left out, also when its entity is known | `a_header_of_a_lost_right_is_left_out_though_its_entity_is_known` (`tests/first_giver.rs`) | yes |
| 722 | myko-node | A chain that was left out stays so when the right that its signer had is lost | `a_chain_that_was_left_out_stays_so_when_the_right_it_had_is_lost` (`tests/first_giver.rs`) | yes |
| 723 | myko-node | A walk does not go past headers of which it had no room to read what was said | `a_walk_does_not_go_past_what_it_had_no_room_to_read` (`tests/walk_written.rs`) | yes |
| 724 | myko-node | A header of a right that ended by the clock is left out, whether it came before the end or after | `a_header_of_a_right_that_ended_is_left_out_whenever_it_came` (`tests/first_giver.rs`) | yes |
| 725 | myko-node | A write below the number that a removal leaves with the id of an entry of another root stands for now, whether or not that entry is held | `a_removal_that_leaves_an_entry_of_another_root_leaves_a_write_for_now` (`tests/other_roots.rs`) | yes |
| 726 | myko-node | Such a removal cuts nothing that can be told, so a write that waits for its time names the header that may date it | `a_removal_that_leaves_an_entry_of_another_root_leaves_a_header_to_decide` (`tests/other_roots.rs`) | yes |
| 727 | myko-node | A write names the entry before a removal that waits as what it lacks, also when that entry is held under another root | `a_removal_that_links_into_another_root_waits_for_the_entry_before_it` (`tests/other_roots.rs`) | yes |
| 728 | myko-node | A write under a lending names what a voter of the borrower removes as what it lacks, also when that is held under another root | `a_removal_of_an_entry_of_another_root_waits_for_it` (`tests/other_roots.rs`) | yes |

Rows 91 to 120 were broken in a scratch copy, one at a time, and the named test was run. There were 40 breaks, since some rows can be broken in more than one way, such as the delete half and the removal half of row 97. All 40 made their named test fail (measured).

A second review broke five rules that no test held. Rows 121 to 123 hold them, and row 109 now also covers a removal's height. Six breaks were made in a scratch copy, one at a time, and each made its named test fail (measured).

Rows 124 to 158 hold the levels. 71 breaks were made in a scratch copy, one at a time, and each made its named test fail (measured). `tests/level_order.rs` gives five entries in all 120 orders, and 22 entries in 60 seeded orders, to nodes that read up to 1, up to 2, up to 3 and any major. Each node restarts once, and one more joins at the end. The level is checked after every delivery against `reference::level` (measured).

Rows 159 to 170 came from a review. 66 breaks were made in a scratch copy, one at a time, in the levels, the migration, the votes and the ids, and each made at least one test fail (measured).

`tests/level_seeds.rs` makes a random history from each seed. Three nodes write, migrate, raise, sign receipts and, in one of the two tests, go back to an older disk and write another branch. Three receivers take every entry in orders of their own, and one restarts after every delivery. With 1000 seeds without forks and 1000 with, each receiver matched `reference::level` after all 54027 deliveries, and all 6000 pairs of receivers ended with the same shelves, the same levels and the same state (measured). No pair is left out. Before standing was a function of the entries held, 623 pairs differed in which entries stood.

Row 28 does not fail alone (measured). `verify_strict` also refuses a key of small order, so the weak-key check is a second guard. Row 29 removes both, and the test fails (measured).

An entry id covers the header bytes only through the signature, which covers them. There is no separate row for that (inferred).

Rows 171 to 246 came with the first build of unit 1, Statements. Each was broken alone in a scratch copy of that build, by 83 changes in all, and all 83 failed the test their row names (measured, against that build). The fix round then wrote the judging of statements again, as the standing function and its engine. Rows 188, 191, 194, 198, 199, 229 and 242 to 246 are worded for the code as it is now. The code behind rows 188 to 246 is new, so their answer is carried by rows 247 to 330 and by the random histories, and not by the earlier run.

Rows 247 to 330 came with the fix round. They are 84 changes to `node/src/standing.rs`, `node/src/standing/engine.rs`, `node/src/node.rs` and the statement format, each made alone in a scratch copy. Some rows repeat a rule of an earlier row, since the code that holds it is new.

- The first 83 were first run with all four crates' tests and 200 random histories. 74 failed a test and nine passed (measured). The nine are rows 247, 248, 249, 262, 273, 312, 316, 317 and 329. A test was added for each.
- 13 of the 74 failed only the random histories. Run again with the histories switched off, 11 failed a rule test, and rows 318 and 323 passed (measured). Two tests were added for those.
- Row 330 came from a fault that history 26689 of the random histories found, in a run of 70,000. The rules no longer allow that fault, and the row now holds the rule that took its place.
- All 84 were then run against the code as it is now, with the random histories switched off. All 84 failed the rule test their row names (measured).

`tests/histories.rs` holds no row of its own. It makes random histories of statements with starts and ends, lendings, acceptances, node keys, removals with right and wrong names, receipts and forks. It hands each history to three nodes in three random orders, with headers before content, restarts, restarts on stale shelves, and a clock that moves both ways. After every delivery the node's incremental answer is compared with the standing function over what the node holds. At the end every node is compared with the standing function over the whole set. `MYKO_HISTORIES` sets how many histories run, 400 by default, and `MYKO_HISTORY_THREADS` how many threads, 2 by default. A history that disagrees is printed with its number, and `MYKO_HISTORY_FROM` set to that number runs it again. A number names a history of one form of the generator, so it is run again at the commit that printed it. With `MYKO_HISTORY_SHRINK` set, a history where the standing function and `src/plain.rs` disagree is also printed as the smallest part of it that keeps both answers.

A history has two roots, and an entry under one names entries of the other. It does so as the last entry that a removal leaves of a chain, as what a removal removes, as the head that a receipt names, and as the entry before it. At the end each root is also compared with itself alone. That is the set without the entries of other roots. A founding stays, since a root names its owner, a lender and a person by theirs. Every entry of the root gets the same answer there, in the form of `src/plain.rs`.

Histories 0 to 279,999 ended with no disagreement, in one run of 70,000 and one of 210,000 (measured). 191,188 of them held a fork. They made 36,325,916 deliveries, 1,447,841 restarts, 963,182 restarts on a stale disk and 2,411,772 clock moves (measured). An earlier run of the first 70,000 had one disagreement, history 26689. All of this was measured against the rules before structure and permission were separated.

Rows 331 to 335 came when Statements and Levels were joined. Six breaks were made, one at a time, and each made its named test fail (measured). Three more tests in `tests/standing_levels.rs` hold what follows from rules above: a grant of one type migrates no other, a type grant covers no level decision, and a replaced value comes back at its own height when its replacement is held.

Rows 336 to 353, and the reworded rows among 61 to 330, came when structure and permission were separated. 71 rules were then broken alone against that code, with the random histories switched off. 70 made a rule test fail (measured). The one left is the check that a node writes nothing more in its own forked chain. It is a second guard, since the entry would be held and a node keeps no own write that is held (measured, no test and none of 400 histories tells them apart).

Rows 354 to 373 came from a second review, from the lead's answer to it and from a journal that failed. 38 breaks were made one at a time, and each made its named test fail (measured). `tests/journal_failure.rs` fails each step in three ways: the commit is lost, the commit is stored and still returns an error, or the read of a record to move fails.

After that change histories 0 to 119,999 ended with no disagreement (measured). 82,337 held a fork, and they made 20,670,144 deliveries, 827,315 restarts and 551,139 restarts on a stale disk. A fourth node is never given the content of some entries, and a fifth joins last and is given each entry once. No answer of the fourth contradicted a full holder.

Rows 600 to 610, and the reworded rows 223, 279, 356, 357 and 362, came when a removal was made final. 22 rules were broken alone against that code, with the random histories switched off, and each made a rule test fail (measured). Histories 0 to 61,999 then ended with no disagreement (measured). 49,841 held a fork, and they made 11,326,572 deliveries, 453,970 restarts and 303,234 restarts on a stale disk. 31,049 of them were also grown by one entry at a time, and none showed a cut entry again. 20,000 histories of `tests/lendings.rs`, with 339,648 entries, gave no disagreement (measured).

Rows 354 to 356, 601, 608 and 610 to 621 came when receipts began to name removals. 37 rules were broken alone against that code, with the random histories switched off, and each made a rule test fail (measured). Histories 0 to 31,999 then ended with no disagreement (measured). 25,775 held a fork, and they made 5,849,832 deliveries, 234,122 restarts and 156,881 restarts on a stale disk. 15,846 of them were also grown by one entry at a time. 36,000 histories of `tests/lendings.rs`, with 600,382 entries, gave no disagreement (measured). `tests/lendings.rs` also has a voter sign receipts through its own node, first when it holds part of a history and then when it holds all of it. None of them showed a write again that a removal cut which that node held (measured).

Rows 622 to 628, and the reworded row 614, came when a receipt was cut to what its signer can judge and one voter's word began to hold a date. 35 rules were broken alone against that code, and 34 breaks made a test fail (measured). The one left keeps an entry on the list of the unjudged after it was permitted. The next receipt takes it off, so no answer changes (read from code). Only the random histories catch a receipt that names what a node of a lender with no vote signed. Histories 0 to 53,999 of `tests/judged_receipts.rs` ended with no disagreement (measured). In the first 48,000 real signers made receipts over 1,443,669 chains and cut 87,524 of those short. None let work through that every voter that covered it knew to be withdrawn. 20,000 histories of `tests/dated_by_signers.rs`, 8,000 of `tests/histories.rs` and 20,000 of `tests/lendings.rs` gave no disagreement either (measured). Times against the code before stay within the noise of a shared machine up to 3,000 grants with 3,000 writes each (measured, `tests/removal_cost.rs`). `MYKO_JUDGED` and `MYKO_DATED` set how many run, and `MYKO_HISTORY_FROM` the first.

Rows 629 to 639 came when strict versions, undo and final removals were joined. 25 rules were broken alone against that code, with the random histories switched off, and each made a test fail (measured). Row 639 came last, from 1 of 16,000 histories. Histories 1 to 16,000 of `tests/judged_receipts.rs`, in which real voters decided 13,555 strict versions, and 32,000 of `tests/histories.rs` then ended with no disagreement (measured). Opening 1,500 writes beside 1,500 removals takes 0.8 to 2.3 s before that and 0.9 to 3.2 s after (measured, ten sets of keys each on a shared machine). The keys decide the order in which chains are read, and with it how often a write is judged again.

Growing a set one entry at a time showed four ways in which a settled answer changed though no removal and no fork arrived, before that code (measured). A removal was held and waited for the entry before it, or for the acceptance it removes. A header that may be a removal waited in the same way. A voter that had covered a branch named an older head later, and its cover was gone. The first two now leave the write unsettled. The third no longer happens, since the first word of a voter counts. The fourth came last, in 3 of 32,000 histories. An entry past a fork that rests on no statement turned unsettled when a header of a voter was linked, and not when that header arrived. It is unsettled from the arrival on. What still changes a settled answer is a removal or a fork.

1,000 removals of 1,000 grants take 91 to 319 ms, and 300 removals of one grant over 300 writes that receipts cover take 191 to 506 ms (measured, five runs of `tests/removal_cost.rs` on a shared machine under changing load). The second took 5.1 s while each removal judged each write again against every earlier removal. A new removal is now looked at alone.

`tests/combined.rs` holds no row. Its random histories hold grants, removals, acts-for statements, writes under them, migrations, raises, receipts, restarts, a moving clock and forks. Three receivers take each in orders of their own, and a fourth joins at the end. The reference is made of the standing function and `reference::level`. Histories 0 to 4,999 gave no mismatch in 492,920 deliveries, and no pair was left out (measured). 1,374 of them held a fork, and 946 of those a raise too. `COMBINED_HISTORIES`, `COMBINED_FROM` and `COMBINED_THREADS` set a run, as for `tests/histories.rs`.

Rows 430 to 516 came with Walks, and were written again when it stopped taking any source to be current. 71 rules were broken alone in a scratch copy, and 70 made a test fail (measured). 66 failed a fixed test. Four failed only the random histories of `tests/walk_histories.rs`, in 19 of 2,000 or in 1, 36 and 73 of 600. The one left replaces what is known of a header by the same fact again, which changes nothing (inferred, no test and none of 600 histories tells them apart). `tests/walk_failures.rs` fails each commit of a walk, of a change of parts and of an end of copying, both when the commit is lost and when it is stored and still returns an error.

Rows 517 to 538 came when a walk that is cut began to go on, and when Walks met a node that stops. 32 changes were made one at a time, and 31 made a test fail (measured). Row 538 came from 10 of 60,000 random histories, where a whole walk left its parts unsure. Row 535 is ten of them, one for each question. The one left lists a subject that holds no field and no removal. The state drops such a subject, so the check is a second guard (inferred).

Rows 539 to 547 came when Walks and Strict commit were joined. 43 changes to that code were made one at a time, 32 of them the ones of rows 517 to 538 again. 42 made a test fail (measured). The one left is the second guard named above, and its run was stopped before it ended. Rows 527, 539 and 543 needed a new fixed test. Before, row 527 failed only for some orders of the chain ids, and row 539 only in the random rounds.

Rows 548 to 572 came when a source that lies was found to keep a walk going for ever, and when the undo was joined. 44 rules were broken one at a time, and 42 made a test fail (measured). Fifteen of them were caught only after a test was added. The two left were second guards, and both are gone.

Rows 640 to 673 came when one rule took the place of a price for each kind of reply. 61 rules were broken alone in a scratch copy, and each break made a test fail (measured). Guards that no test could tell from their absence were taken out. One of them was needed. 30,000 random histories then failed in 4, and rows 671 and 672 hold what it did and what it had missed. So a break that no test notices is no proof that a guard does nothing.

Rows 674 to 689 came when a source was found to learn, by one header, that an asker holds a chain of another root. In `tests/walk_hostile.rs` a twin of the asker holds everything but the other root and gets the same replies, and each ask and each end of the two has to be the same. In `tests/walk_histories.rs` each ask and each honest answer is read for anything that its receiver may not know. A first form of the twin held the other root whole. Only when it held some headers alone did it show that a removal which a receipt names led to them. The table in `node/src/node/walk.rs` lists what each side tells the other, and what is still open.

Rows 701 to 715 came with the list of places in `standing` that look up something of another root. Each rule was broken alone in the checkout, and each break made the named test fail (measured). `what_is_kept_of_numbers_that_are_written_does_not_grow` (`tests/walk_written.rs`) holds that the notes do not grow with what is said, and `what_is_said_by_number_is_there_or_not_after_any_write_failed` (`journal-redb/tests/failed_commit.rs`) fails each write of such a walk.

Rows 725 to 728 came when `src/plain.rs` was found to read an entry of another root in three places where the node takes it as not held. The node had the rule since rows 701 to 715, and `src/plain.rs` has it now. Each of the three was broken alone in the node, and each break made its named test and some of 4,000 random histories fail (measured, 11, 11 and 4 of them). The histories now name entries of the other root on purpose, where before only a wrong id that happened to lie there did. With the rule taken out of `src/plain.rs` again, 11 of 4,000 histories fail for a head, 11 for a link and 4 for what is removed (measured). Before, 2 of 20,000 failed, both for a head.

Rows 716 to 724 came when the walks met the reading of replies in pieces. Each rule was broken alone in the checkout, and each break made the named test fail (measured). With the rule of row 717 broken the walk of its test does not end.

`tests/walk_histories.rs` compares a node with a plain statement of what its parts should hold and answer. Its histories hold grants, also to principals that no source knows, removals, lendings, level decisions, moves, forks, parts that change, ends of copying and restarts. The sources are partial, behind, or handed what they hold without ever walking, and some lie. Replies have room for one entry or for thousands. Several walks run at once, and their replies cross. Commits fail. Histories 0 to 59,999 ended with no failure in 4,988,816 walks (measured). 93,516 walks were cut, 190,325 replies crossed others, 42,286 walks were from a liar and 101,278 commits failed. 457,922 answers were complete and 578,518 said what they lacked. In one history the chain of every voter forked and no entry carried a decided version. The test proves that case before it lets a node lack the version. A removal is final, so the plain statement of who may read counts one past a fork too, and an offer ends with the removal of any acceptance of it. An earlier generator had each reply arrive before the next ask of any walk, so it missed the fault that row 490 holds.

Since the join its histories mix walks with decisions. The owner's nodes ask for versions of notes and links, and their messages are lost, repeated and late while walks bring the entries. Histories 200,000 to 229,999 ended with no failure (measured). They made 2,486,756 walks, 589,621 messages between voters and 57,501 decisions. 50,832 commits failed, 6,626 of them of a voter that acted on a message or a wish of its own. 19 versions were finished by late votes after an entry had brought them.

`tests/order.rs` holds no row. It hands one set of 15 entries to a node in many orders and expects the same answer for each entry. Three parts of the set are tried in every order, 720, 120 and 120 of them, and the whole set in 300 orders from a seed written in the test (measured).

Rows 374 to 406 hold the decisions by rounds. 79 rules were broken alone in a scratch copy, and each break made a test fail (measured). About seventy of them ran before one flag was taken out of the proposer, and no other rule changed with it. That flag was the eightieth. Nothing failed without it, since a proposal that is refused ends the round anyway. Two breaks needed a new test or a bound in one: a try that is over and stays open, and a lift that jumps, which had only made a test run without end.

`tests/rounds.rs` holds a row and compares more. Voters exchange messages in any order. Messages are lost, repeated and late, nodes restart, disks fail with all or none of a commit stored, chains fork, and in some histories one voter lies. After every message the node is compared with a plain account in `src/plain_rounds.rs`. One history of ten runs on redb, on storage that forgets at a stop what was not synced. Histories 1,000 to 64,999 ended with no disagreement (measured). They made 4,725,796 deliveries, 318,211 restarts and 50,016 failed commits, and 6,400 of them ran on redb. 60,118 versions were half decided at the end, and trying again decided all of them, in at most 9 tries. The widest gap between two voters at the end was 8 numbers. In 210 histories a voter that signed two changes in one round split a version. There the two signatures are the evidence, and the test asks for them. An earlier run of the same histories ended with 2 disagreements. Both were faults of the account, which expected a stored vote where the node had refused to lower a level.

`tests/model_traces.rs` runs schedules of the model checker through real nodes. `faults.txt` holds the shortest trace of each of 14 broken rules, one of them at two versions. In 12 of the 15 traces a node leaves at a step the test names. The other three break no step, and the version is decided one way after them. `walks.txt` holds 60 random schedules in which the model breaks no rule. With 5,000 more from `generate.py`, nodes did what the model did at each of 95,108 steps (measured).

`tests/strict_kill.rs` kills a voter on the redb journal while it promises and votes, opens it again, and compares it with what it had sent. 1,656 kills gave no contradiction (measured).

## The cases

The last column is what each body asserts of its roadmap text.

| Case | Status | Needs next | Asserts |
| --- | --- | --- | --- |
| Filtered replay | passing |  | Validates and resumes after an interruption from a cursor without B's content. Tells withheld from lost. |
| Widening | passing |  | After the narrow walk B2 is a header and the head is A3. After widening B2 arrives in full. |
| Removal and replay order | passing |  | Both replicas show the two writes up to the named one and hold the write after the removal, in either order. |
| Reverse replay | passing |  | The exact reverse order gives the same state. The body is its value and the titles collide. |
| Concurrent offline edits | passing |  | A collision of the two latest values, the same on both nodes. |
| Unwilling borrower | passing |  | Refused for no acceptance. The same entry stands once the borrower accepts. |
| Competing workers | ignored | Work. | In both orders exactly one completion is accepted, the other is refused for a stale record version, and every node shows the winner. |
| Crash after effect | ignored | Work. | The job reads open before the effect. A retry on another worker either reaches the destination no second time, or the result reads unknown. |
| Stale completion | ignored | Work, for claim generations and a claim's expiry. | Refused for a stale generation, and again after the stale holder learns of the newer claim and proposes at the next record version. The current claim's result stands. |
| Mixed versions | passing |  | A node that lacks the field passes it on. It holds at a higher level. Both types share one level after every delivery in all 24 orders. Only the node that cannot read a required statement stops serving. |
| Keyless client | ignored | Keyless clients. | The client's entry matches the node's own write of the same change in chain and content, and reads the same value. |
| Partial copy with local children | passing |  | The copy never holds the child's content. Its edit stands, the child is intact, and it swept nothing. |
| Late old-shape write | passing |  | The migrated and the old-shape values collide on the migrator and on the writer. |
| Hostile edge | ignored | Sessions with fresh proofs. | The five changes without a proof are refused for no fresh proof, and so is a grant change that carries a silent sign-in's proof or a proof from the edge's own page. Each of the five is accepted with a proof made on a designated node's page for that change. A proof for a grant does not carry to an owner change. A strict role write under a standing grant stands inside the grant and is refused beyond it. |
| Three-voter handover | ignored | Node list change. | A's action at the version it committed is refused as stale and accepted by a node that holds neither version. A shows the new term after healing. After the replacement A votes under the new list and not the old. |
| Two separate groups | passing |  | In both orders one of two racing groups wins, the shared voter declines the second, and every node shows the winner. |
| Crash mid-migration | passing |  | The resumed migration has the same id. The reader shows the old value at level 1 and the migrated value at level 2. |
| Header privacy | passing |  | No subject, type, type hash, reader or writer in the header. No guess confirmed with a derived salt. The salt is in no header and differs between two seals. |
| New holder | ignored | Leases. | Unknown before the last state, then that state. |
| Forked chain | ignored | Key replacement for the removal. | Both report the fork. After the removal the writer has a new key and its old id, and all three nodes show the same. |
| Restore then write | ignored | Key replacement: the start check, the second record of chain heads and the handover. | The peer is ahead and the old key is refused. The new key's first entry carries the handover. The second record catches a journal restore. Alone, the node forks and both branches are held. A crash causes no fork. |
| Cloned machine | ignored | Key replacement. | The key is frozen and both copies held. The handover does not rebind it until the owner's removal. Two handovers from one key freeze it. |
| Second founding | passing |  | Distinct ids, and the original list stands on a receiver in all 720 orders. |
| Recovery inside the undo window | ignored | Recovery. | A void inside the window restores the list and holds what relied on the theft. A void after a receipt from the earlier list's signer plus the window is refused. A receipt from the new list starts no window. A second run with the old voter gone. |
| Designated-node change | ignored | Node list change. | Old-only and new-only entries are refused with their reason. A new voter refuses to sign when old signers leave out their votes. The list version rises, a missed version is walked, the old strict entry verifies, and a signer votes nothing under the old list. |
| Relay hiding newest entries | passing |  | Behind, not current, once the receipt arrives. |
| Edge session beyond its rights | ignored | Sessions. | Another project and another type are refused as outside the session's rights, though the person holds grants for both. The edge's own key is refused as not the session key. Inside the list is accepted. |
| Late write | passing |  | The early entry stands and the late one is held, on a receiver and a new holder long afterward, and still after a receipt signed after the expiry covers it. |
| Minority strict write | passing |  | Refused for a minority, and accepted with a majority. |
| Dead writer | ignored | Transient entries, then work. | The status lapses at its deadline on every reader, a relayed copy included. After restarts the generation is known, the next claim is one higher, and the dead holder is refused for a stale generation. |
| Offline writer across a checkpoint | ignored | Checkpoints. | Replaced and collided fields as the rule says, and a stray fork refused as before the checkpoint and kept as evidence. |

Passing 16, ignored 15, failing 0 (measured). Run with `--ignored`, each of the 15 fails with the `Missing` unit its reason names first, and at no assertion before it (measured).

A refusal in a case names its reason, never any refusal. Where an actor could be refused for something else, the case shows the same attempt accepted with its one fault put right.

## Known weaknesses of the case bodies, to settle when each unit is built

The bodies were written before the rules they test, so a review can name wrong builds that still pass and setups a correct build may not get through. Each is listed below with the unit that owns it. The rule for unit owners is this.

1. A unit is done when its cases pass unmodified.
2. A body may be changed only where the roadmap row or a rule requires it, in its own commit that quotes the row.
3. Each entry below that belongs to the unit is closed by the unit, by strengthening the body, before its cases are counted.

Wrong builds that would still pass (inferred):

- Recovery inside the undo window, both runs (Node list change and recovery). A build that starts the window from the signer's latest covering receipt passes, since `counted_head` in `node/src/standing/engine.rs` returns the latest. Add a second kept receipt after the window closes (`voting.rs:370` and `voting.rs:470`). A build that judges a void by the receiver's clock on arrival also passes; add a node that receives everything long afterward.
- Designated-node change (Node list change). A `sign_incoming` that only checks the casts are present passes, because no voter that lacks the entries is asked (`src/unbuilt.rs:212`, `voting.rs:536`). Ask `absent` and expect `None`.
- Restore then write (Key replacement). A build where the guard lifts once the node caught up passes. Add a `try_write` after `chain.rs:305` and expect `RolledBack`.
- Hostile edge (Sessions). A build with no freshness check passes, because the silent proof names no change, so the check at `authority.rs:122` is the same as the one at `authority.rs:132`. Use a silent proof that names the change. A page on the list without the proof page role also passes, since all three deciders hold every role; give one decider no proof page role and make the proof there.
- Forked chain and cloned machine (Key replacement). A build that accepts exactly the entries at the forked number passes, since both removals name those (`chain.rs:231`, `chain.rs:436`). Name `past_left` in one case.
- Header privacy (passing, owned by the unit that gives a write its group from the command). The check is in its interim form: two rewrites from one restored disk share rules, start count and place, and their salts must differ. A salt made from the content alone still passes (measured), because the two contents differ by their random group. Once a case can fix the group, compare the two content hashes instead (`chain.rs:128` to `chain.rs:166`).

Setups a correct build may not get through (inferred):

- Recovery inside the undo window (Node list change and recovery). `kept` never received `void` before `later_theft` (`voting.rs:469`), and `replaced` signs a receipt after accepting its own replacement (`voting.rs:451`). Deliver `void` to `kept` first, and sign the replaced receipt before the replacement is accepted.
- Cloned machine (Key replacement). The pair has two voters, the removal needs both, and one is frozen (roadmap line 941). Use three voters (`chain.rs:436`).
- Three-voter handover (Node list change). `Mesh::commit_strict` hands the entry to the voters it reached, and the comment at `voting.rs:108` says the fresh node holds neither version while it holds version 1 (`voting.rs:102` to `voting.rs:112`). Hand `term` to `c` and correct the comment.

Closed by unit 1, Statements, each by strengthening the body in its own commit:

- Removal and replay order. The second replica now receives the grant, the removal, then the writes in chain order, so a build that applies a removal only to entries it already holds fails. A write before the named one is added, so a build where only the named entry stands fails.
- Late write. The signer now signs a receipt after the expiry that covers the late entry, and both receivers accept it. A build that takes any covering receipt, ignoring its date, fails (measured, row 233).
- Filtered replay, Widening, Partial copy and Removal and replay order. The Statements unit places a grant and a removal on its signer's chain under the thing, as the bodies assume. No delivery moved.

Held by a test beside the case, by unit 3, Walks:

- Partial copy with local children. The body passes on a build that sweeps wherever a removal arrives, because the partial copy never receives one. The body is left as it was. `a_partial_copy_that_sees_a_parent_removed_sweeps_nothing` in `tests/walks.rs` grants `other`, delivers the removal to two partial copies and expects no sweep on either.

Untested before and after (inferred):

- Competing workers, Stale completion and Dead writer (Work). A voter that accepted a result promises no later generation (roadmap line 641). No case asserts it. Add a claim at a later generation after a result stands and expect it refused.
- New holder (Leases). A lease carries a generation (roadmap lines 855 and 864), and the case asserts none. Assert the successor's generation is one above the dying holder's.

## The work that remains

Each unit is small and turns a few cases green. A later unit builds on the earlier ones it names.

| Unit | Builds | Turns green |
| --- | --- | --- |
| 1. Statements (built) | Node key, acts-for, lending with both halves, grant and removal as content kinds, each with a start and an end where it has one. Standing as a function of the entries held. Start and end judged by receipts. | Unwilling borrower, Late write, Removal and replay order |
| 2. Merge | State by field from what each change had seen. Collisions. Writes that name what they saw. | Reverse replay, Concurrent offline edits |
| 3. Walks (built) | The serving gate, widening and a partial copy. Needs 1 and 2. | Filtered replay, Widening, Partial copy with local children |
| 4. Key replacement | The start check, a new key under the same node id, and the removal that closes a fork, by sentences 12 to 15. Needs 1, 2 and 5. | Forked chain, Restore then write, Cloned machine |
| 5. Strict commit (built) | Votes gathered between nodes. A voter's promise kept durably. One line of versions for each record. Needs 2. | Two separate groups |
| 6. Node list change and recovery | Sentences 9 to 11 in place of `ListChange`, walking list versions, recovery keys and the undo window. Needs 5. | Designated-node change, Three-voter handover, Recovery inside the undo window |
| 7. Leases, work and transient entries | A lease and its generation. A claim and its result as one strict record. Lifetimes. Needs 5. | New holder, Competing workers, Crash after effect, Stale completion, Dead writer |
| 8. Checkpoints | A cut as a strict record, a link to a cut, trimming, and a fork rule that stops at the newest cut. Needs 2 and 5. | Offline writer across a checkpoint |
| 9. Levels (built) | Type versions for each root, migration, and a node that holds. Needs 2. | Mixed versions, Late old-shape write, Crash mid-migration |
| 10. Sessions and keyless clients | Session statements with a list of rights, fresh proofs, and a client with no key. Needs 1. | Hostile edge, Edge session beyond its rights, Keyless client |

Three more units turn no case green. A journal on disk goes behind `Journal` and runs `conformance`. The transport is built, in `myko-peer` and `myko-iroh`. Quarantine limits bound what waits: how many entries and how many bytes one key, and one writer, may leave in a node's quarantine, and for how long. That unit is missing. Until it is built any key can fill the quarantine of a node that copies the root it writes under. A root that the node was not told to copy costs it nothing.

## Turning a case green

1. Build the unit in `myko-entry` and `myko-node`. Delete its variant from `Missing`. The compiler then points at every place that waited for it.
2. Move the unit's verbs out of the table in `src/unbuilt.rs`, and give them bodies in `src/mesh.rs`.
3. Remove the `#[ignore]` from the case. Its body is already the whole case.

## Running

```sh
cargo test -p myko-entry -p myko-journal -p myko-node -p myko-proof-slice --features ci
cargo test -p myko-proof-slice --features ci --test cases -- --ignored
MYKO_HISTORIES=70000 MYKO_HISTORY_THREADS=6 cargo test --release -p myko-proof-slice --features ci --test histories -- --nocapture
MYKO_HISTORIES=50000 MYKO_HISTORY_THREADS=6 cargo test --release -p myko-proof-slice --features ci --test walk_histories -- --nocapture
MYKO_HISTORIES=50000 MYKO_HISTORY_THREADS=4 cargo test --release -p myko-proof-slice --features ci --test walk_hostile -- --nocapture
MYKO_HISTORIES=5000 MYKO_HISTORY_THREADS=4 cargo test --release -p myko-proof-slice --features ci --test walk_honest -- --nocapture
MYKO_JUDGED=30000 MYKO_HISTORY_THREADS=6 cargo test --release -p myko-proof-slice --features ci --test judged_receipts -- --nocapture
MYKO_ROUNDS=64000 MYKO_ROUNDS_THREADS=6 cargo test --release -p myko-proof-slice --features ci --test rounds -- --nocapture
```

The first line runs 400 random histories of `tests/histories.rs`. The last three run as many as they are told and print what they tried.
