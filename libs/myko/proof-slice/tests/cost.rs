//! What a stranger can make a node pay. A chain number is a claim until the
//! entries before it are held, so no walk may be bounded by one. The cost is
//! counted in journal reads, never in time.

#![allow(clippy::panic_in_result_fn)]

use std::{cell::Cell, rc::Rc};

use myko_entry::{
    ActsBy, ChainHead, ChainId, Content, Delivery, Entry, EntryId, Link, Place, Sequence,
    Signer as _, Starts,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Noted, Record, Shelf};
use myko_node::{Build, Clock, Comparison, Entropy, Env, HeadReading, Identity, Node, Verdict};
use myko_proof_slice::{Outcome, Who, World, head_of, relaxed};

/// Far above what any of these nodes reads. A walk that a claimed number
/// bounds fails here and does not hang the test.
const TOO_MANY: u64 = 10_000;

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

struct Still;

impl Clock for Still {
    fn now(&self) -> myko_entry::WallTime {
        myko_entry::WallTime(0)
    }
}

impl Entropy for Still {
    fn fill(&mut self, bytes: &mut [u8]) {
        bytes.fill(5);
    }
}

type CountingNode = Node<Counting, myko_entry::Keypair>;

/// Opens a node on a copy of `who`'s disk, with the reads it took to open.
fn open_counted(w: &World, who: Who) -> Outcome<(CountingNode, Rc<Cell<u64>>)> {
    let reads = Rc::new(Cell::new(0));
    let node = Node::open(
        Identity::first(w.mesh.key(who)?),
        Counting {
            inner: w.mesh.snapshot(who)?,
            reads: Rc::clone(&reads),
        },
        Build::opaque(),
        Env {
            clock: Box::new(Still),
            entropy: Box::new(Still),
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

/// A node that a stranger, whose key nobody designated, sent two entries.
/// Both are quarantined, and the second claims `number`.
fn visited(number: u64) -> Outcome<(World, Who, Entry)> {
    let (mut w, [_, node]) = World::pair()?;
    w.mesh
        .write(node, w.project, "note", "title", b"the node's own")?;
    let stranger = w.mesh.start("stranger")?;
    let mut change = w
        .mesh
        .change(stranger, w.owner, relaxed("note", "title", b"first")?)?;
    // NOTE(ts): it names a statement nobody holds, so it waits.
    change.by = ActsBy::Statement(EntryId::parse(&format!("entry-blake3:{}", "0".repeat(64)))?);
    let first = w
        .mesh
        .forge_content(stranger, w.project, &Content::Change(Box::new(change)))?;
    let second = stray(&w, stranger, number)?;
    for entry in [&first, &second] {
        w.mesh.deliver(node, entry)?;
        assert_eq!(w.mesh.shelf(node, entry)?, Some(Shelf::Quarantined));
    }
    Ok((w, node, first))
}

#[test]
fn open_reads_what_the_journal_holds_and_not_what_a_number_claims() -> Outcome {
    let mut counts = Vec::new();
    for number in [3, 1 << 62] {
        let (w, node, _) = visited(number)?;
        let (_, reads) = open_counted(&w, node)?;
        counts.push(reads.get());
    }
    assert_eq!(counts.first(), counts.last());
    Ok(())
}

#[test]
fn a_head_is_read_without_a_walk_from_a_claimed_number() -> Outcome {
    let mut counts = Vec::new();
    for number in [3, 1 << 62] {
        let (w, node, first) = visited(number)?;
        let (mut node, reads) = open_counted(&w, node)?;
        let theirs = head_of(&first)?;
        assert_eq!(node.head(&theirs.chain)?, HeadReading::Unknown);
        assert_eq!(node.compare(&theirs)?, Comparison::Unknown);
        node.sign_receipt(w.project)?;
        counts.push(reads.get());
    }
    assert_eq!(counts.first(), counts.last());
    Ok(())
}

/// A receipt signer is no stranger, and its key can still be stolen.
#[test]
fn a_signers_latest_receipt_is_found_without_a_walk_from_a_claimed_number() -> Outcome {
    let mut counts = Vec::new();
    for number in [9, 1 << 62] {
        let (mut w, [writer, signer, node]) = World::trio()?;
        let one = w.mesh.write(writer, w.project, "note", "title", b"one")?;
        let two = w.mesh.write(writer, w.project, "note", "title", b"two")?;
        for entry in [&one, &two] {
            assert_eq!(w.mesh.deliver(signer, entry)?, Verdict::Accepted);
        }
        let receipt = w.mesh.receipt(signer, w.project)?;
        assert_eq!(w.mesh.deliver(node, &one)?, Verdict::Accepted);
        assert_eq!(w.mesh.deliver(node, &receipt)?, Verdict::Accepted);
        let claimed = stray(&w, signer, number)?;
        w.mesh.deliver(node, &claimed)?;
        assert_eq!(w.mesh.shelf(node, &claimed)?, Some(Shelf::Quarantined));

        let (node, reads) = open_counted(&w, node)?;
        assert_eq!(
            node.head(&one.header().chain())?,
            HeadReading::Behind {
                copy: head_of(&one)?,
                known: head_of(&two)?,
            }
        );
        counts.push(reads.get());
    }
    assert_eq!(counts.first(), counts.last());
    Ok(())
}

/// A chain that is forked at 2 on a node that also holds a claim of `number`
/// in it. The claim arrives while the node runs, before the fork does.
#[test]
fn a_number_claimed_since_open_bounds_no_walk() -> Outcome {
    let mut counts = Vec::new();
    for number in [9, 1 << 62] {
        let (mut w, [writer, node]) = World::pair()?;
        let one = w.mesh.write(writer, w.project, "note", "title", b"one")?;
        let disk = w.mesh.snapshot(writer)?;
        let two = w.mesh.write(writer, w.project, "note", "title", b"two")?;
        let claimed = stray(&w, writer, number)?;
        w.mesh.roll_back(writer, disk)?;
        let other = w.mesh.write(writer, w.project, "note", "title", b"other")?;

        let (mut node, reads) = open_counted(&w, node)?;
        let mut hand = |entry: &Entry| node.receive(&Delivery::Full(entry.clone()).encode());
        assert_eq!(hand(&one)?, Verdict::Accepted);
        assert_eq!(hand(&two)?, Verdict::Accepted);
        assert!(matches!(hand(&claimed)?, Verdict::Pending(_)));
        // The head is walked to from what left quarantine, not from the claim.
        assert_eq!(
            node.head(&one.header().chain())?,
            HeadReading::Current(head_of(&two)?)
        );
        // Entries from the fork on are judged again, as far as they are held.
        let verdict = node.receive(&Delivery::Full(other).encode())?;
        assert!(matches!(verdict, Verdict::Forked(_)));
        counts.push(reads.get());
    }
    assert_eq!(counts.first(), counts.last());
    Ok(())
}
