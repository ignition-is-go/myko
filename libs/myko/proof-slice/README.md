# The proof slice

The proof slice is the smallest end-to-end version of the federated model. Its thirty-one failure cases gate the entry format. Nothing else is built on the format until they pass.

This is the first unit of it. It holds the shape of the code and the cases as tests. Four cases pass. Twenty-seven are ignored, and each names the unit of work it waits for.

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

Bytes off the wire become an `Unverified`. Only `Unverified::verify`, with the chain's key, gives a `Delivery`. A journal stores a `Delivery`, so nothing unverified can be stored.

A `Delivery` is `Full(Entry)` or `Withheld(SignedHeader)`. A holder that is refused the content still gets the header, so its chain continues.

### Content

| Kind | Holds |
| --- | --- |
| `FoundPrincipal` | The first node list, the ranked recovery keys and the undo window. |
| `FoundThing` | The owner and the type. |
| `Change` | Writer, made-for, acting evidence, group, type, subject, the edit, the authority, an optional fresh proof and a time. |
| `Receipt` | Owner, list version, signer, chain heads and a time. |
| `ChangeNodes` | A change of the owner's node list. |

A node stores and passes on content of a kind it does not read.

An edit is a set of fields or a removal. Each field names the entries its writer had seen for it. Fields are named, so a node that does not know a field keeps it.

### Chain link, head and receipt

A `Link` names the chain, the entry's number and the id of the entry before it. A `ChainHead` is a chain, a number and an entry id. Two nodes compare heads by entry id, because equal numbers do not show a fork.

A `Receipt` is an entry in its signer's own chain under the same root. So it travels beside the entries it covers. It names its signer, the list version it was signed under, one head for each chain, and a time.

A forked entry stands only if receipts from a majority of the owner's voters cover it. The node counts voters. It does not keep a flag. Two majorities share a voter, and a signer names one entry at one number, so at most one branch stands in any order of arrival. A receipt from a signer with no vote shows that entries were seen. It never counts toward a fork.

### Strict record

A strict record is one subject with one line of versions.

| Type | Holds |
| --- | --- |
| `Roles` | What a member signs, and whether it hosts the proof page. `Signs` is `Nothing`, `Receipts` or `Votes`. A voter that signs no receipts cannot be written. |
| `NodeList` | Members with roles. Sorted, with no node or key twice and at least one voter. A majority counts voters only. |
| `Ballot` | Owner, root, type, subject, record version, list version and a hash of the edit. It is what a voter signs. |
| `Decision` | The votes, the record version and the list version. A strict change carries it. |
| `ListChange` | The new list, each old signer's signature with its own votes, and the new voters' signatures. |

The model checker's four rules are expressible in these.

1. A claim and its result are two versions of one record, since a record has one line of versions.
2. An old voter's signature on a list change covers the votes it cast under the old list (`Outgoing`). A new voter's signature covers what every old signer carried. So a new voter cannot sign before it holds that.
3. Every vote names the list version it was cast under. A voter that signed a change can be held to signing nothing more under the older list.
4. A receipt names its signer and one entry for each chain. Coverage of a forked entry is a count over voters.

### Journal

```text
start()              count one more start, durably
commit(batch)        store every record or none, durable before it returns
entry(id)            one record
at(chain, number)    every record at that place, and more than one is a fork
top(chain)           the highest number stored
chains()
forks()              every place that holds more than one entry
set_aside()          every record that is not on the accepted shelf
```

A `Record` is a `Delivery` and a `Shelf`. The shelves are accepted, quarantined and held. The journal stores and indexes. The node judges. Reads go by id and by place, so nothing loads the whole history.

### Node

`Node::receive(bytes)` answers with a `Verdict`.

| Verdict | Meaning | Kept as |
| --- | --- | --- |
| `Accepted` | Every check passed. | accepted |
| `Withheld` | The header continues its chain. The node does not hold the content. | accepted |
| `Pending(Awaiting)` | Its evidence has not arrived. It is never displayed. | quarantined |
| `Unjudged(Missing)` | This build cannot judge it. | quarantined |
| `Held` | Its key is frozen and receipts do not cover it. | held |
| `Forked(Fork)` | It shares its number with another entry. | held |
| `Duplicate` | Already held. | no change |
| `Refused(Refusal)` | It breaks a rule. | not kept |

A `Fork` names a key, a chain and a number. It has no field for a cause.

`Node::head(chain)` answers with `Unknown`, `Current`, `Behind` or `Forked`. A copy cannot be read without its standing, so a copy that ends early is never shown as current.

A node's own write passes the same checks as a received entry. Nothing is written unless it is accepted.

This build judges a narrow world. A writer is a designated node of the root's owner, on the list the founding names, and acts for that owner. Everything wider answers with the `Missing` unit it waits for.

### The test mesh

`Mesh` holds nodes in one process. Each has its own `MemoryJournal`. Nothing moves between nodes unless a case delivers it, so a case decides what each node sees and in what order. The clock is moved by the case. Random bytes repeat on every run.

A copy of a `MemoryJournal` is a copy of the disk as it was. A case uses that to roll a node back, to restart it, and to run two copies of one machine.

`World::pair()` and `World::trio()` give two or three designated nodes with one owner and one project.

## Seams

| Seam | Where | What plugs in |
| --- | --- | --- |
| What one signature covers | `Unsigned::signing_bytes` and `Unsigned::signed` | Today one signature covers one header. A signature over one grouped commit would sign other bytes here. `Journal::commit` already takes a batch, so one flush can cover many entries. A running benchmark informs this. |
| A key outside the process | `Signer`, or `signing_bytes` then `signed` | A key store that signs elsewhere or asynchronously. |
| A second algorithm | `PublicKey`, `Signature` and the hash name in each id | Each is an enum with one variant, and its text names the algorithm. |
| A durable journal | `Journal` and `conformance` | A journal on disk, or one for a browser. |
| The transport | `Node::receive` and `Delivery::encode` | Nodes exchange bytes. An endpoint calls `receive`. |
| Rule set versions | `RuleSet` | An entry under an unknown rule set is quarantined and says so. |
| Other content kinds | `Opened::UnknownKind` | Statements, grants, removals, offers and checkpoints are new kinds. |
| Acting evidence | `ActsBy::Statement` | An acts-for or session statement. Today only designation is judged. |
| Node list versions | `ListVersion` | Today every check is against version 1. |
| Fresh proof | `FreshProof` | The provider's token, as opaque bytes. |
| Transient entries | `Place::Transient` and `Lifetime` | A node does not keep them yet. |
| Key replacement | `Identity` | It holds the node id apart from the key. The handover that a new key's first entry carries has no shape yet. |
| Checkpoints | `Place` and the fork rule | No place links to a cut yet. A checkpoint is final, so the fork rule must stop at the newest cut. It does not yet. |
| Clock and random bytes | `Env` | A node reads neither any other way. |

## What is not settled

- **No padding.** The header holds no size, so a header shows nothing that padding would hide (inferred). The size of a delivery still shows to whoever carries it. If a carrier must not learn which entries were withheld, that needs padding at the transport.
- **A chain holder knows the chain's root and key.** The first header of a chain names both. The chain id of later headers hides them only from a holder that lacks the first one.
- **Ids are text inside signed bytes.** That follows the decision to use the text form everywhere. It costs size. A linked header is 290 bytes and a withheld delivery is 466 bytes (measured).
- **The byte layout of the entry id is this crate's own.** The rule says the id covers the header and the signature. The exact bytes are not in the id rules yet, so there is no vector to test against (read from the id rules).
- **A strict entry is checked for a majority and no more.** The node does not yet track the line of versions of a record.
- **A quarantined entry that is later refused stays quarantined.** The journal has no removal.
- **The journal trait is synchronous.** Whether that fits a browser store is not determined.
- **Reading a head scans the signers' chains backward** for their latest receipt. A journal index replaces the scan later.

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

| Left | Why |
| --- | --- |
| The entry id of node, sequence and index | An entry id is a hash now. |
| The node id as a random value | A node id is the hash of the first key. |
| An entry with no signature and no link | The envelope is new. The prior entry could not show a fork. |
| `replay()` of the whole log | A node never loads its whole history. |
| Whole-row ranking by height and id | State is by field, from the entries each change had seen. |
| The stored height | It follows from what a change had seen. |
| The ballot and promise code of the control quorum | Only its verification rule is carried. Voting between nodes is a later unit. |
| Tests on real sockets with a polling helper | A case must choose each delivery and its order. |

## The cases

| Case | Status | Needs next |
| --- | --- | --- |
| Filtered replay | ignored | Statements for the grant, then walks for the serving gate. Telling withheld from lost already passes in `tests/mechanics.rs`. |
| Widening | ignored | Statements, then walks. |
| Removal and replay order | ignored | Statements for a grant and its removal. |
| Reverse replay | ignored | Merge. |
| Concurrent offline edits | ignored | Merge. Writes must name what they had seen. |
| Unwilling borrower | ignored | Statements for the two halves of lending. |
| Competing workers | ignored | Work. |
| Crash after effect | ignored | Work. |
| Stale completion | ignored | Work, then leases for expiry. |
| Mixed versions | ignored | Levels. Passing on an unknown field already passes inside the case. |
| Keyless client | ignored | Keyless clients. `KeylessId` exists. |
| Partial copy with local children | ignored | Statements, walks, then merge. |
| Late old-shape write | ignored | Levels, then merge. |
| Hostile edge | ignored | Sessions, then statements for the standing grant. |
| Three-voter handover | ignored | Strict commit, then node list change. |
| Two separate groups | ignored | Strict commit. The receiver's majority check already passes in Minority strict write. |
| Crash mid-migration | ignored | Levels. |
| Header privacy | passing | |
| New holder | ignored | Leases. |
| Forked chain | ignored | Key replacement for the removal, then merge. Reporting the fork, freezing the key and keeping both branches already pass inside the case. |
| Restore then write | ignored | Key replacement. Learning that a peer is ahead already passes inside the case. |
| Cloned machine | ignored | Key replacement. Freezing the key and keeping both copies' work already pass inside the case. |
| Second founding | passing | |
| Recovery inside the undo window | ignored | Recovery. |
| Designated-node change | ignored | Node list change. Refusing a change that one list alone signed already passes inside the case. |
| Relay hiding newest entries | passing | |
| Edge session beyond its rights | ignored | Sessions. |
| Late write | ignored | Statements, with expiry judged by receipts. |
| Minority strict write | passing | |
| Dead writer | ignored | Transient entries, then work. |
| Offline writer across a checkpoint | ignored | Merge, then checkpoints. |

Passing 4, ignored 27, failing 0 (measured). Run with `--ignored`, each of the 27 fails with the `Missing` unit its reason names first (measured).

## The work that remains

Each unit is small and turns a few cases green. A later unit builds on the earlier ones it names.

| Unit | Builds | Turns green |
| --- | --- | --- |
| 1. Statements | Node key, acts-for with both halves, grant and removal as content kinds. Expiry judged by receipts. | Unwilling borrower, Late write, Removal and replay order |
| 2. Merge | State by field from what each change had seen. Collisions. Writes that name what they saw. | Reverse replay, Concurrent offline edits |
| 3. Walks | The serving gate, widening and a partial copy. Needs 1 and 2. | Filtered replay, Widening, Partial copy with local children |
| 4. Key replacement | The start check, a new key under the same node id, and the removal that closes a fork. Needs 1 and 2. | Forked chain, Restore then write, Cloned machine |
| 5. Strict commit | Votes gathered between nodes. A voter's promise kept durably. One line of versions for each record. Needs 2. | Two separate groups |
| 6. Node list change and recovery | Applying a `ListChange`, walking list versions, recovery keys and the undo window. Needs 5. | Designated-node change, Three-voter handover, Recovery inside the undo window |
| 7. Leases, work and transient entries | A lease and its generation. A claim and its result as one strict record. Lifetimes. Needs 5. | New holder, Competing workers, Crash after effect, Stale completion, Dead writer |
| 8. Checkpoints | A cut as a strict record, a link to a cut, trimming, and a fork rule that stops at the newest cut. Needs 2 and 5. | Offline writer across a checkpoint |
| 9. Levels | Type versions for each root, migration, and a node that holds. Needs 2. | Mixed versions, Late old-shape write, Crash mid-migration |
| 10. Sessions and keyless clients | Session statements with a list of rights, fresh proofs, and a client with no key. Needs 1. | Hostile edge, Edge session beyond its rights, Keyless client |

Two more units turn no case green. A journal on disk goes behind `Journal` and runs `conformance`. A transport calls `Node::receive`.

## Turning a case green

1. Build the unit in `myko-entry` and `myko-node`. Delete its variant from `Missing`. The compiler then points at every place that waited for it.
2. Move the unit's verbs out of the table in `src/unbuilt.rs`, and give them bodies in `src/mesh.rs`.
3. Remove the `#[ignore]` from the case. Its body is already the whole case.

## Running

```sh
cargo test -p myko-proof-slice --features ci
cargo test -p myko-proof-slice --features ci --test cases -- --ignored
```
