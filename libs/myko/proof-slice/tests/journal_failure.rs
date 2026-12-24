//! A journal that fails once and then works. A failed commit may be stored
//! or lost, and the node cannot tell. So it answers nothing more, writes
//! nothing more, and opens again on whichever of the two it finds.

#![allow(clippy::panic_in_result_fn)]

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use myko_entry::{
    ChainId, Delivery, Entry, EntryId, Keypair, Part, Receipt, Removal, Removed, Root, Scope,
    Sequence, Signer as _, Starts, Statement, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Noted, Record};
use myko_node::{
    Clock, Entropy, Env, Gap, Identity, LevelReading, LevelRefused, Node, Shown, WriteError,
};
use myko_proof_slice::{Outcome, Who, World, head_of, note, relaxed};

/// The one call that fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// A commit that stores nothing.
    Lost,
    /// A commit that stores the whole batch and still returns an error.
    Stored,
    /// The read of a record that is to change its shelf.
    Read,
}

struct FailsOnce {
    inner: MemoryJournal,
    fault: Rc<Cell<Option<Fault>>>,
    /// Every commit this journal was asked for.
    commits: Rc<Cell<u64>>,
}

fn broken() -> JournalError {
    JournalError("the disk failed".to_owned())
}

impl Journal for FailsOnce {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }
    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.commits.set(self.commits.get().saturating_add(1));
        match self.fault.get() {
            Some(Fault::Lost) => {
                self.fault.set(None);
                Err(broken())
            }
            Some(Fault::Stored) => {
                self.fault.set(None);
                self.inner.commit(batch)?;
                Err(broken())
            }
            _ => self.inner.commit(batch),
        }
    }
    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
        if self.fault.get() == Some(Fault::Read) {
            self.fault.set(None);
            return Err(broken());
        }
        self.inner.entry(id)
    }
    fn at(&self, chain: &ChainId, number: Sequence) -> Result<Vec<Record>, JournalError> {
        self.inner.at(chain, number)
    }
    fn top(&self, chain: &ChainId) -> Result<Option<Sequence>, JournalError> {
        self.inner.top(chain)
    }
    fn chains(&self) -> Result<Vec<ChainId>, JournalError> {
        self.inner.chains()
    }
    fn forks(&self) -> Result<Vec<(ChainId, Sequence)>, JournalError> {
        self.inner.forks()
    }
    fn note(&mut self, notes: Vec<Note>) -> Result<(), JournalError> {
        self.inner.note(notes)
    }
    fn notes(&self) -> Result<Vec<Noted>, JournalError> {
        self.inner.notes()
    }
    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.inner.set_aside()
    }
}

struct Shared(Rc<Cell<u64>>);

impl Clock for Shared {
    fn now(&self) -> WallTime {
        WallTime(self.0.get())
    }
}

/// Gives other bytes every time, so no two entries are the same.
struct Fresh(Rc<RefCell<u64>>);

impl Entropy for Fresh {
    fn fill(&mut self, bytes: &mut [u8]) {
        let mut drawn = self.0.borrow_mut();
        *drawn = drawn.saturating_add(1);
        for (to, from) in bytes.iter_mut().zip(drawn.to_be_bytes().iter().cycle()) {
            *to = *from;
        }
    }
}

type Failing = Node<FailsOnce, Keypair>;

/// What a node is given that must reach its journal.
#[derive(Debug, Clone)]
enum Step {
    Entry(Entry),
    Header(Entry),
    /// The clock moves here and the node reads it.
    Clock(u64),
    /// The node's own write.
    Write,
    /// The node's own receipt.
    Receipt,
}

/// A node on a disk that can fail, with what the test turns to make it.
struct Bench<'a> {
    w: &'a World,
    who: Who,
    root: Root,
    now: Rc<Cell<u64>>,
    drawn: Rc<RefCell<u64>>,
    fault: Rc<Cell<Option<Fault>>>,
    commits: Rc<Cell<u64>>,
}

impl<'a> Bench<'a> {
    fn of(w: &'a World, who: Who, now: u64) -> Self {
        Self {
            w,
            who,
            root: w.project,
            now: Rc::new(Cell::new(now)),
            drawn: Rc::default(),
            fault: Rc::default(),
            commits: Rc::default(),
        }
    }

    fn open(&self, disk: MemoryJournal) -> Outcome<Failing> {
        Ok(Node::open(
            Identity::first(self.w.mesh.key(self.who)?),
            FailsOnce {
                inner: disk,
                fault: Rc::clone(&self.fault),
                commits: Rc::clone(&self.commits),
            },
            self.w.mesh.build(self.who)?,
            Env {
                clock: Box::new(Shared(Rc::clone(&self.now))),
                entropy: Box::new(Fresh(Rc::clone(&self.drawn))),
            },
        )?)
    }

    fn take(&self, node: &mut Failing, step: &Step) -> Result<(), WriteError> {
        match step {
            Step::Entry(entry) => node.receive(&Delivery::Full(entry.clone()).encode())?,
            Step::Header(entry) => {
                node.receive(&Delivery::Withheld(entry.header().clone()).encode())?
            }
            Step::Clock(now) => {
                self.now.set(*now);
                return Ok(node.expire()?);
            }
            Step::Write => {
                let draft = relaxed("own", "title", b"own")
                    .map_err(|_| WriteError::Unbuildable("the draft of the test"))?;
                return node.write(self.root, draft).map(drop);
            }
            Step::Receipt => return node.sign_receipt(self.root).map(drop),
        };
        Ok(())
    }

    /// All a node answers of the entries it holds, the level and one field.
    fn answers(&self, node: &Failing) -> Outcome<String> {
        let mut entries = Vec::new();
        for chain in node.journal().chains()? {
            let mut at = Some(Sequence::FIRST);
            while let Some(number) = at {
                let found = node.journal().at(&chain, number)?;
                if found.is_empty() {
                    break;
                }
                for record in found {
                    let id = record.header().id();
                    entries.push((id, record.shelf, node.standing_of(&id)));
                }
                at = number.next();
            }
            entries.sort_by_key(|(id, ..)| *id);
        }
        let subject = myko_entry::Subject::Entity("note".into());
        Ok(format!(
            "{entries:?} {:?} {:?}",
            node.level(&self.root, &note().package),
            node.shown(self.root, &note(), &subject, "title").value,
        ))
    }

    /// Nothing is answered from memory and nothing more is asked of the
    /// journal, though the journal works again.
    fn assert_stopped(&self, node: &mut Failing, step: &Step, known: &Entry) -> Outcome {
        let id = known.header().id();
        let root = self.root;
        let subject = myko_entry::Subject::Entity("note".into());
        let asked = self.commits.get();
        assert!(node.failure().is_some());
        assert_eq!(node.standing_of(&id), None);
        let shown = node.shown(root, &note(), &subject, "title");
        assert_eq!(shown.value, Shown::Stopped);
        assert_eq!(shown.gaps, [Gap::Stopped]);
        assert_eq!(node.level(&root, &note().package), LevelReading::Stopped);
        assert!(!node.serves(&root));
        assert!(node.fields(root, &note(), &subject).is_err());
        assert!(node.subjects(root).is_err());
        assert!(node.first_withheld(&known.header().chain()).is_err());
        assert!(node.verdict_of(&id).is_err());
        assert!(node.head(&known.header().chain()).is_err());
        assert!(node.compare(&head_of(known)?).is_err());
        assert!(node.owner_of(&root).is_err());
        assert!(node.ready(&root).is_err());
        assert!(node.held(&root).is_err());
        assert!(node.audit().is_err());
        self.assert_no_walks(node)?;
        assert!(node.expire().is_err());
        assert_eq!(
            node.draft_levels(root, &[(note().package, 2)].into())
                .map(drop),
            Err(LevelRefused::Stopped)
        );
        let draft = relaxed("note", "title", b"more")?;
        let writes = [
            node.write(root, draft.clone()).map(drop),
            node.write_seen(root, draft.clone()).map(drop),
            node.write_under(root, id, draft).map(drop),
            node.sign_receipt(root).map(drop),
            node.migrate(root, &note().package, 2).map(drop),
            node.state_reads(root).map(drop),
            node.found_thing(myko_entry::PrincipalId::parse(OWNER)?, note())
                .map(drop),
            self.take(node, step),
        ];
        for (at, refused) in writes.into_iter().enumerate() {
            assert!(
                matches!(refused, Err(WriteError::Journal(_))),
                "write {at}: {refused:?}"
            );
        }
        assert_eq!(self.commits.get(), asked, "the journal was asked again");
        Ok(())
    }

    /// A stopped node knows nothing of what it copies. None of these answers
    /// as a node does that copies nothing, lacks nothing or holds nothing.
    fn assert_no_walks(&self, node: &mut Failing) -> Outcome {
        let root = self.root;
        let key = self.w.mesh.key(self.who)?.public();
        let part = Part::Of(Scope::Root);
        assert!(node.copies(&root).is_err());
        assert!(node.wants(&root).is_err());
        assert!(node.newest(&root).is_err());
        assert!(node.gaps(&root, &part).is_err());
        assert!(node.missing(&root).is_err());
        assert!(node.list(root, &part).is_err());
        assert!(node.holders(&root).is_err());
        assert!(node.readable(&root, &key).is_err());
        assert!(node.walk(root, key).is_err());
        assert!(node.serve(&key, &[], 100).is_err());
        assert!(node.want(root, [part]).is_err());
        assert!(node.stop_copying(root).is_err());
        assert!(node.sweep(root).is_err());
        // A walk that was under way has no end either.
        let mut walk = self.w.mesh.node(self.who)?.walk(root, key)?;
        let end = walk.end();
        assert!(node.ask(&mut walk, 100).is_err());
        assert!(node.take_reply(&mut walk, &[]).is_err());
        assert_eq!(walk.end(), end);
        Ok(())
    }

    /// Fails `step` in each way it can fail, and compares the node that is
    /// opened again with one that never failed.
    fn each_fault(&self, disk: &MemoryJournal, step: &Step, known: &Entry) -> Outcome {
        let (start, moves) = (self.now.get(), matches!(step, Step::Clock(_)));
        *self.drawn.borrow_mut() = 0;
        let mut unfailed = self.open(disk.clone())?;
        let before = self.answers(&unfailed)?;
        self.take(&mut unfailed, step)?;
        let after = self.answers(&unfailed)?;
        assert_ne!(before, after, "the step changes nothing");
        let own = matches!(step, Step::Write | Step::Receipt);
        for fault in [Fault::Lost, Fault::Stored, Fault::Read] {
            self.now.set(start);
            *self.drawn.borrow_mut() = 0;
            let mut node = self.open(disk.clone())?;
            self.fault.set(Some(fault));
            let taken = self.take(&mut node, step);
            if self.fault.replace(None).is_some() {
                // This step reads no record.
                assert_eq!(fault, Fault::Read);
                continue;
            }
            assert!(
                matches!(taken, Err(WriteError::Journal(_))),
                "{fault:?}: {taken:?}"
            );
            self.assert_stopped(&mut node, step, known)?;
            let mut node = self.open(node.close().inner)?;
            assert_eq!(node.failure(), None);
            assert_eq!(node.audit()?, Vec::new());
            // A clock that moved is read again at open, stored or not.
            if fault == Fault::Stored || moves {
                assert_eq!(self.answers(&node)?, after, "{fault:?}");
            } else {
                assert_eq!(self.answers(&node)?, before, "{fault:?}");
            }
            self.take(&mut node, step)?;
            assert_eq!(node.audit()?, Vec::new());
            assert_eq!(node.journal().forks()?, Vec::new());
            if own {
                let chain = ChainId::of(&self.w.mesh.key(self.who)?.public(), &self.root);
                let expected = u64::from(fault == Fault::Stored).saturating_add(1);
                assert_eq!(
                    node.journal().top(&chain)?.map(Sequence::get),
                    Some(expected),
                    "{fault:?}"
                );
            } else {
                assert_eq!(self.answers(&node)?, after, "{fault:?}");
            }
        }
        Ok(())
    }
}

const OWNER: &str =
    "principal-blake3:0000000000000000000000000000000000000000000000000000000000000000";

/// A project whose founder granted a guest a note until time 100, and a
/// reader that holds the grant and the guest's write.
struct Setting {
    w: World,
    granter: Who,
    reader: Who,
    grant: Entry,
    write: Entry,
}

fn setting() -> Outcome<Setting> {
    let (mut w, [granter, reader]) = World::pair()?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = Statement::Grant(myko_entry::Grant {
        holder: myko_entry::Holder::Node(w.mesh.node(guest)?.id()),
        access: myko_entry::Access::Write,
        scope: myko_entry::Scope::Root,
        not_before: None,
        not_after: Some(WallTime(100)),
    });
    let grant = w.mesh.node_mut(granter)?.state(w.project, grant)?;
    let draft = relaxed("note", "title", b"1")?;
    let write = w.mesh.write_under(guest, &grant, w.project, &draft)?;
    w.mesh.deliver(reader, &grant)?;
    w.mesh.deliver(reader, &write)?;
    Ok(Setting {
        w,
        granter,
        reader,
        grant,
        write,
    })
}

#[test]
fn a_received_entry_that_is_not_stored_is_not_answered_for() -> Outcome {
    let mut s = setting()?;
    let entry =
        s.w.mesh
            .write(s.granter, s.w.project, "note", "title", b"3")?;
    let bench = Bench::of(&s.w, s.reader, 0);
    let disk = s.w.mesh.snapshot(s.reader)?;
    bench.each_fault(&disk, &Step::Entry(entry.clone()), &s.grant)?;
    bench.each_fault(&disk, &Step::Header(entry), &s.grant)
}

#[test]
fn a_statement_that_is_not_stored_lets_nothing_in() -> Outcome {
    let mut s = setting()?;
    // The write waits for its grant, so the grant moves it.
    let late = s.w.mesh.start("late")?;
    s.w.join(late)?;
    s.w.mesh.deliver(late, &s.write)?;
    let founding = s.w.foundings.first().ok_or("a founding")?.clone();
    let bench = Bench::of(&s.w, late, 0);
    bench.each_fault(
        &s.w.mesh.snapshot(late)?,
        &Step::Entry(s.grant.clone()),
        &founding,
    )
}

#[test]
fn a_receipt_that_is_not_stored_settles_nothing() -> Outcome {
    let mut s = setting()?;
    let receipt = Receipt::new(
        s.w.owner,
        myko_entry::ListVersion::FIRST,
        s.w.mesh.node(s.granter)?.id(),
        vec![head_of(&s.write)?],
        WallTime(50),
    )
    .ok_or("a receipt names each chain once")?;
    let receipt = s.w.mesh.forge_content(
        s.granter,
        s.w.project,
        &myko_entry::Content::Receipt(receipt),
    )?;
    // The write is held as expired until the receipt dates it.
    s.w.mesh.set_now(200);
    s.w.mesh.expire(s.reader)?;
    let bench = Bench::of(&s.w, s.reader, 200);
    bench.each_fault(
        &s.w.mesh.snapshot(s.reader)?,
        &Step::Entry(receipt),
        &s.grant,
    )
}

#[test]
fn a_removal_that_is_not_stored_cuts_nothing() -> Outcome {
    let mut s = setting()?;
    let removal = Removal::new(Removed::Statement(s.grant.header().id()), Vec::new())
        .ok_or("a removal names each chain once")?;
    let removal =
        s.w.mesh
            .node_mut(s.granter)?
            .state(s.w.project, Statement::Removal(removal))?;
    let bench = Bench::of(&s.w, s.reader, 0);
    bench.each_fault(
        &s.w.mesh.snapshot(s.reader)?,
        &Step::Entry(removal),
        &s.grant,
    )
}

#[test]
fn a_level_decision_that_is_not_stored_raises_nothing() -> Outcome {
    let mut s = setting()?;
    let raise = s.w.mesh.raise_level(s.granter, s.w.project, &[note()], 2)?;
    let bench = Bench::of(&s.w, s.reader, 0);
    bench.each_fault(&s.w.mesh.snapshot(s.reader)?, &Step::Entry(raise), &s.grant)
}

#[test]
fn a_clock_whose_moves_are_not_stored_ends_nothing() -> Outcome {
    let s = setting()?;
    let bench = Bench::of(&s.w, s.reader, 0);
    bench.each_fault(&s.w.mesh.snapshot(s.reader)?, &Step::Clock(200), &s.grant)
}

#[test]
fn an_own_write_that_is_not_stored_is_no_head_to_sign_after() -> Outcome {
    let s = setting()?;
    let bench = Bench::of(&s.w, s.reader, 0);
    let disk = s.w.mesh.snapshot(s.reader)?;
    bench.each_fault(&disk, &Step::Write, &s.grant)?;
    bench.each_fault(&disk, &Step::Receipt, &s.grant)
}
