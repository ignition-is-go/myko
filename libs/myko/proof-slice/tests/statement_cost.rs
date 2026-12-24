//! What a chain number that an entry only claims can make a node pay when
//! it judges by statements. An entry whose predecessor is missing is kept in
//! quarantine under whatever number it states, so no walk may be bounded by
//! one. The cost is counted in journal reads, never in time.
//!
//! A node answers from indexes it keeps in memory, so the second count here
//! is of judgments: how many entries an arrival made the node try or judge
//! again.

#![allow(clippy::panic_in_result_fn)]

use std::{cell::Cell, rc::Rc};

use myko_entry::{
    Access, ActsBy, ChainHead, ChainId, Content, Delivery, Entry, EntryId, Grant, Holder, Keypair,
    Link, NodeId, Place, Removal, Removed, Scope, Sequence, Signer as _, Starts, Statement,
    WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Noted, Record, Shelf};
use myko_node::{Build, Clock, Entropy, Env, HeadReading, Identity, Lapse, Node, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, note, relaxed};

/// Far above what any of these nodes reads. A walk that a claimed number
/// bounds fails here and does not hang the test.
const TOO_MANY: u64 = 10_000;

/// The two numbers a stray entry claims. A node reads the same for both.
const CLAIMED: [u64; 2] = [9, 1 << 62];

/// A journal that counts its reads.
struct Counting {
    inner: MemoryJournal,
    reads: Rc<Cell<u64>>,
}

impl Counting {
    fn read(&self) -> Result<(), JournalError> {
        self.reads.set(self.reads.get().saturating_add(1));
        if self.reads.get() > TOO_MANY {
            return Err(JournalError("too many reads".to_owned()));
        }
        Ok(())
    }
}

impl Journal for Counting {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }

    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.inner.commit(batch)
    }

    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        self.read()?;
        self.inner.entry(id)
    }

    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.read()?;
        self.inner.at(chain, number)
    }

    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.read()?;
        self.inner.top(chain)
    }

    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.read()?;
        self.inner.chains()
    }

    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.read()?;
        self.inner.forks()
    }

    fn shed(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.inner.shed(batch)
    }

    fn note(&mut self, notes: Vec<Note>) -> Result<(), JournalError> {
        self.inner.note(notes)
    }

    fn notes(&self) -> Result<Vec<Noted>, JournalError> {
        self.inner.notes()
    }

    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.read()?;
        self.inner.set_aside()
    }
}

/// A clock that stands at one moment, and bytes that repeat.
struct Still(u64);

impl Clock for Still {
    fn now(&self) -> WallTime {
        WallTime(self.0)
    }
}

impl Entropy for Still {
    fn fill(&mut self, bytes: &mut [u8]) {
        bytes.fill(5);
    }
}

type CountingNode = Node<Counting, Keypair>;

/// Opens a node on a copy of `who`'s disk at the moment `now`, with the
/// reads it took to open.
fn open_counted(w: &World, who: Who, now: u64) -> Outcome<(CountingNode, Rc<Cell<u64>>)> {
    let reads = Rc::new(Cell::new(0));
    let node = Node::open(
        Identity::first(w.mesh.key(who)?),
        Counting {
            inner: w.mesh.snapshot(who)?,
            reads: Rc::clone(&reads),
        },
        Build::opaque(),
        Env {
            clock: Box::new(Still(now)),
            entropy: Box::new(Still(now)),
        },
    )?;
    Ok((node, reads))
}

/// An entry of `by` at `number` whose predecessor nobody holds.
fn stray(w: &World, by: Who, number: u64) -> Outcome<Entry> {
    let before = ChainHead {
        chain: ChainId::of(&w.mesh.key(by)?.public(), &w.project),
        number: Sequence::new(number.saturating_sub(1)).ok_or("a predecessor has a number")?,
        entry: EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?,
    };
    let change = w
        .mesh
        .change(by, w.owner, relaxed("note", "title", b"stray")?)?;
    w.mesh.forge_at(
        by,
        Place::Next(Link::after(&before).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )
}

/// Hands `node` the quarantined entries of two keys. A stranger, whose key
/// nobody designated, sends a first entry and one that claims `number`. A
/// designated node, whose key can be stolen, sends one that claims `number`
/// after the entries of its chain that `node` holds. Returns the
/// stranger's chain.
fn visit(w: &mut World, node: Who, designated: Who, number: u64) -> Outcome<ChainId> {
    let stranger = w.mesh.start("stranger")?;
    // It names a statement nobody holds, so it waits and is kept.
    let nothing = EntryId::parse(&format!("entry-blake3:{}", "1".repeat(64)))?;
    let mut change = w
        .mesh
        .change(stranger, w.owner, relaxed("note", "title", b"first")?)?;
    change.by = ActsBy::Statement(nothing);
    let first = w
        .mesh
        .forge_content(stranger, w.project, &Content::Change(Box::new(change)))?;
    let chain = first.header().chain();
    for entry in [
        first,
        stray(w, stranger, number)?,
        stray(w, designated, number)?,
    ] {
        w.mesh.deliver(node, &entry)?;
        assert_eq!(w.mesh.shelf(node, &entry)?, Some(Shelf::Quarantined));
    }
    Ok(chain)
}

fn hand(node: &mut CountingNode, entry: &Entry) -> Outcome<Verdict> {
    Ok(node.receive(&Delivery::Full(entry.clone()).encode())?)
}

#[test]
fn open_finds_its_provisional_entries_without_a_walk_from_a_claimed_number() -> Outcome {
    let mut counts = Vec::new();
    for number in CLAIMED {
        let (mut w, [granter, node]) = World::pair()?;
        let guest = w.mesh.start("guest")?;
        w.join(guest)?;
        let statement = w
            .mesh
            .acts_for(granter, w.project, guest, WallTime(1_000))?;
        let write =
            w.mesh
                .write_under(guest, &statement, w.project, &relaxed("note", "t", b"x")?)?;
        for entry in [&statement, &write] {
            assert_eq!(w.mesh.deliver(node, entry)?, Verdict::Accepted);
        }
        visit(&mut w, node, granter, number)?;

        // Before the expiry the node finds the provisional entry again.
        let (opened, reads) = open_counted(&w, node, 500)?;
        assert!(opened.is_provisional(&write.header().id()));
        counts.push(reads.get());
        // After it, the node holds the entry as it opens.
        let (opened, reads) = open_counted(&w, node, 2_000)?;
        assert_eq!(
            opened.verdict_of(&write.header().id())?,
            Some(Verdict::NotInForce(Lapse::Expired {
                statement: statement.header().id(),
            }))
        );
        counts.push(reads.get());
    }
    let [small, small_late, large, large_late] = counts.as_slice() else {
        return Err("four counts".into());
    };
    assert_eq!(small, large);
    assert_eq!(small_late, large_late);
    Ok(())
}

#[test]
fn a_write_is_judged_by_statements_without_a_walk_to_a_claimed_number() -> Outcome {
    let mut counts = Vec::new();
    for number in CLAIMED {
        let (mut w, [granter, node]) = World::pair()?;
        let guest = w.mesh.start("guest")?;
        w.join(guest)?;
        let grant = w.mesh.grant(granter, w.project, guest, "note")?;
        let write = w
            .mesh
            .write_under(guest, &grant, w.project, &relaxed("note", "t", b"x")?)?;
        assert_eq!(w.mesh.deliver(node, &grant)?, Verdict::Accepted);
        let strangers = visit(&mut w, node, granter, number)?;

        // The node reads the granter's chain for a removal of the grant.
        let (mut opened, reads) = open_counted(&w, node, 0)?;
        // A stray entry that arrives while the node runs counts for no more
        // than one it finds when it opens.
        let live = stray(&w, granter, number.saturating_add(1))?;
        assert!(matches!(hand(&mut opened, &live)?, Verdict::Pending(_)));
        reads.set(0);
        assert_eq!(hand(&mut opened, &write)?, Verdict::Accepted);
        // It shows nothing of a chain whose entries are all set aside.
        assert_eq!(opened.head(&strangers)?, HeadReading::Unknown);
        counts.push(reads.get());
    }
    assert_eq!(counts.first(), counts.last());
    Ok(())
}

#[test]
fn a_removal_moves_the_writes_past_it_without_a_walk_from_a_claimed_number() -> Outcome {
    let mut counts = Vec::new();
    for number in CLAIMED {
        let (mut w, [granter, node, other]) = World::trio()?;
        let guest = w.mesh.start("guest")?;
        w.join(guest)?;
        let grant = w.mesh.grant(granter, w.project, guest, "note")?;
        let write = w
            .mesh
            .write_under(guest, &grant, w.project, &relaxed("note", "t", b"x")?)?;
        let past = w
            .mesh
            .write_under(guest, &grant, w.project, &relaxed("note", "t", b"y")?)?;
        let removal = w.mesh.remove(granter, w.project, &grant, &write)?;
        let theirs = w.mesh.write(other, w.project, "other", "t", b"z")?;
        for entry in [&grant, &write, &past, &theirs] {
            assert_eq!(w.mesh.deliver(node, entry)?, Verdict::Accepted);
        }
        // The stray entry of a designated node is in another chain than the
        // removal's, so the removal still follows what the node holds.
        visit(&mut w, node, other, number)?;

        let (mut opened, reads) = open_counted(&w, node, 0)?;
        reads.set(0);
        assert_eq!(hand(&mut opened, &removal)?, Verdict::Accepted);
        counts.push(reads.get());
        assert_eq!(
            opened.verdict_of(&past.header().id())?,
            Some(Verdict::NotInForce(Lapse::Removed {
                statement: grant.header().id(),
                removal: removal.header().id(),
            }))
        );
    }
    assert_eq!(counts.first(), counts.last());
    Ok(())
}

/// The journal reads and the judgments one accepted arrival costs `node`.
fn cost_of(node: &mut CountingNode, reads: &Rc<Cell<u64>>, entry: &Entry) -> Outcome<(u64, u64)> {
    reads.set(0);
    let before = node.judgments();
    assert_eq!(hand(node, entry)?, Verdict::Accepted);
    Ok((reads.get(), node.judgments().saturating_sub(before)))
}

/// How the grants a node holds are spread when a principal's write arrives.
#[derive(Debug, Clone, Copy)]
enum Spread {
    /// Every grant is to the principal that writes.
    AllToTheWriter,
    /// One grant is to the writer. The rest are to nodes nobody runs.
    ToOtherHolders,
    /// Every grant is to the writer, and all but the last are removed.
    AllButOneRemoved,
}

#[test]
fn a_principals_write_costs_the_same_under_ten_grants_and_under_a_thousand() -> Outcome {
    for spread in [
        Spread::AllToTheWriter,
        Spread::ToOtherHolders,
        Spread::AllButOneRemoved,
    ] {
        let mut costs = Vec::new();
        for grants in [10_u64, 1_000] {
            let (mut w, [granter, node]) = World::pair()?;
            // NOTE(ts): the audit makes the whole answer again after each
            // delivery, which a thousand grants make slow. The node's own
            // answer is what is counted here.
            w.mesh.unaudited = true;
            let person_node = w.mesh.start("person")?;
            w.join(person_node)?;
            let (person, founding) = w
                .mesh
                .found_principal(person_node, &[(person_node, EVERY_ROLE)])?;
            w.mesh.deliver(node, &founding)?;
            // The last grant to the writer, which is never removed.
            let mut theirs = founding;
            for number in 0..grants {
                let other = matches!(spread, Spread::ToOtherHolders) && number > 0;
                let holder = if other {
                    let key = Keypair::from_seed(blake3::hash(&number.to_be_bytes()).as_bytes());
                    Holder::Node(NodeId::of_first_key(&key.public()))
                } else {
                    Holder::Principal(person)
                };
                let grant = w.mesh.node_mut(granter)?.state(
                    w.project,
                    Statement::Grant(Grant {
                        holder,
                        access: Access::Write,
                        scope: Scope::Type(note()),
                        not_before: None,
                        not_after: None,
                    }),
                )?;
                assert_eq!(w.mesh.deliver(node, &grant)?, Verdict::Accepted);
                if !other {
                    theirs = grant.clone();
                }
                let last = number.saturating_add(1) == grants;
                if matches!(spread, Spread::AllButOneRemoved) && !last {
                    let removal = Removal::new(Removed::Statement(grant.header().id()), Vec::new())
                        .ok_or("a removal")?;
                    let removal = w
                        .mesh
                        .node_mut(granter)?
                        .state(w.project, Statement::Removal(removal))?;
                    assert_eq!(w.mesh.deliver(node, &removal)?, Verdict::Accepted);
                }
            }
            let change =
                w.mesh
                    .change_as(person_node, person, &theirs, relaxed("note", "t", b"x")?)?;
            let write =
                w.mesh
                    .forge_content(person_node, w.project, &Content::Change(Box::new(change)))?;
            let (mut opened, reads) = open_counted(&w, node, 0)?;
            costs.push(cost_of(&mut opened, &reads, &write)?);
        }
        println!("{spread:?}: (journal reads, judgments) at 10 grants and at 1,000: {costs:?}");
        assert_eq!(costs.first(), costs.last(), "{spread:?}");
    }
    Ok(())
}

#[test]
fn an_owners_write_costs_the_same_whoever_waits_in_quarantine() -> Outcome {
    let mut costs = Vec::new();
    for strangers in [0_u64, 100] {
        let (mut w, [writer, node]) = World::pair()?;
        w.mesh.unaudited = true;
        for number in 0..400_u64 {
            let write = w
                .mesh
                .write(writer, w.project, "n", "t", &number.to_be_bytes())?;
            assert_eq!(w.mesh.deliver(node, &write)?, Verdict::Accepted);
        }
        // Each stranger founds its own principal and writes for it under
        // the owner's project, where it holds no grant. The first of them
        // writes as many entries again in one chain.
        for number in 0..strangers {
            let stranger = w.mesh.start(&format!("stranger-{number}"))?;
            let (theirs, founding) = w
                .mesh
                .found_principal(stranger, &[(stranger, EVERY_ROLE)])?;
            assert_eq!(w.mesh.deliver(node, &founding)?, Verdict::Accepted);
            let mut before: Option<Entry> = None;
            for value in 0..if number == 0 { strangers } else { 1 } {
                // It names a grant that nobody signed.
                let draft = relaxed("n", "t", &value.to_be_bytes())?;
                let mut change = w.mesh.change_as(stranger, theirs, &founding, draft)?;
                if let ActsBy::Grant { grant, .. } = &mut change.by {
                    *grant = EntryId::parse(&format!("entry-blake3:{}", "3".repeat(64)))?;
                }
                let place = match &before {
                    None => Place::First {
                        key: w.mesh.key(stranger)?.public(),
                        opens: myko_entry::Opens::Under(w.project),
                    },
                    Some(before) => {
                        Place::Next(Link::after(&myko_proof_slice::head_of(before)?).ok_or("full")?)
                    }
                };
                let entry = w
                    .mesh
                    .forge_at(stranger, place, &Content::Change(Box::new(change)))?;
                assert!(matches!(w.mesh.deliver(node, &entry)?, Verdict::Pending(_)));
                before = Some(entry);
            }
        }
        let last = w.mesh.write(writer, w.project, "n", "t", b"last")?;
        let (mut opened, reads) = open_counted(&w, node, 0)?;
        costs.push(cost_of(&mut opened, &reads, &last)?);
    }
    println!(
        "one owner write after 400: (journal reads, judgments) with no stranger and with 100: \
         {costs:?}"
    );
    assert_eq!(costs.first(), costs.last());
    Ok(())
}

/// What a key that nothing accepted names makes a node do for each entry it
/// sends: one try as it arrives, whatever the node holds and whatever the
/// key sent before. The key signs a chain, first as headers and then whole,
/// and then many entries with one number.
#[test]
fn an_outsiders_entry_costs_one_try_whatever_a_node_holds() -> Outcome {
    let mut costs = Vec::new();
    for held in [10_u64, 400] {
        let (mut w, [writer, node]) = World::pair()?;
        w.mesh.unaudited = true;
        for number in 0..held {
            let write = w
                .mesh
                .write(writer, w.project, "n", "t", &number.to_be_bytes())?;
            assert_eq!(w.mesh.deliver(node, &write)?, Verdict::Accepted);
        }
        let outsider = w.mesh.start("outsider")?;
        w.join(outsider)?;
        let draft = |value: u64| relaxed("n", "t", &value.to_be_bytes());
        let mut sent = Vec::new();
        for value in 0..50 {
            let entry = w.mesh.forge(outsider, w.owner, w.project, draft(value)?)?;
            sent.push(entry);
        }
        let mut twins = Vec::new();
        for value in 100..150 {
            let change = w.mesh.change(outsider, w.owner, draft(value)?)?;
            let first = Place::First {
                key: w.mesh.key(outsider)?.public(),
                opens: myko_entry::Opens::Under(w.project),
            };
            twins.push(
                w.mesh
                    .forge_at(outsider, first, &Content::Change(Box::new(change)))?,
            );
        }
        let mut worst = 0;
        for (entry, whole) in sent
            .iter()
            .map(|entry| (entry, false))
            .chain(sent.iter().map(|entry| (entry, true)))
            .chain(twins.iter().map(|entry| (entry, true)))
            .skip(1)
        {
            let before = w.mesh.node(node)?.judgments();
            if whole {
                w.mesh.deliver(node, entry)?;
            } else {
                w.mesh.deliver_header(node, entry)?;
            }
            let after = w.mesh.node(node)?.judgments();
            // The first of the twins forks the chain it was sent before, and
            // looks once at each entry past the fork.
            if Some(entry) != twins.first() {
                worst = worst.max(after.saturating_sub(before));
            }
        }
        costs.push(worst);
    }
    println!("the most tries for one entry of an outsider, with 10 held and with 400: {costs:?}");
    assert!(costs.iter().all(|cost| *cost <= 1), "{costs:?}");
    Ok(())
}

/// A receipt settles a write for good, so the next receipt over the same
/// writes judges none of them again.
#[test]
fn a_second_receipt_over_settled_writes_judges_none_of_them() -> Outcome {
    let mut costs = Vec::new();
    for writes in [10_u64, 400] {
        let (mut w, [granter, signer, node]) = World::trio()?;
        w.mesh.unaudited = true;
        let guest = w.mesh.start("guest")?;
        w.join(guest)?;
        let statement = w
            .mesh
            .acts_for(granter, w.project, guest, WallTime(1_000))?;
        for to in [signer, node] {
            w.mesh.deliver(to, &statement)?;
        }
        for number in 0..writes {
            let draft = relaxed("n", "t", &number.to_be_bytes())?;
            let write = w.mesh.write_under(guest, &statement, w.project, &draft)?;
            for to in [signer, node] {
                assert_eq!(w.mesh.deliver(to, &write)?, Verdict::Accepted);
            }
        }
        let mut each = Vec::new();
        for _ in 0..2 {
            let receipt = w.mesh.receipt(signer, w.project)?;
            let before = w.mesh.node(node)?.judgments();
            assert_eq!(w.mesh.deliver(node, &receipt)?, Verdict::Accepted);
            each.push(w.mesh.node(node)?.judgments().saturating_sub(before));
        }
        costs.push(each);
    }
    println!("judgments for a first and a second receipt over 10 writes and over 400: {costs:?}");
    let seconds: Vec<_> = costs.iter().map(|each| each.last()).collect();
    assert_eq!(seconds.first(), seconds.last());
    Ok(())
}
