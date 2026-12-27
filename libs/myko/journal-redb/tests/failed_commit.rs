//! A commit that returns an error may still be in the file, whole. The journal
//! does not know which until it is opened again, so it must answer nothing
//! until then. redb alone would answer from its cache with the top from before
//! the commit, and a node would sign the number a second time.

// A test fails by panicking.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    io::Error,
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
};

use myko_entry::{
    Access, Authority, ChainId, Declined, Delivery, Edit, Entry, EntryId, FieldEdit, FieldEdits,
    FoundPrincipal, Grant, Holder, Keypair, Member, Message, Millis, Motion, NodeId, NodeList,
    Part, Payload, RecordVersion, Roles, Root, Round, Scope, Seen, Sequence, Signer as _, Signs,
    Starts, Statement, Subject, TypeName, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, NoteEdit, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal, StorageBackend};
use myko_node::{
    Build, Clock, Draft, Entropy, Env, Forms, Identity, Node, OWNER_NOTE, Outcome, Shown,
    WriteError,
};

/// Storage that fails one step, counted from when it is armed, and works
/// again after it.
#[derive(Debug, Clone)]
struct Faulty {
    now: common::Memory,
    fails_at: Arc<Mutex<Option<usize>>>,
}

impl Faulty {
    fn new() -> Self {
        Self {
            now: common::Memory::of(Vec::new()),
            fails_at: Arc::default(),
        }
    }

    fn arm(&self, at: Option<usize>) {
        *self.fails_at.lock().unwrap_or_else(PoisonError::into_inner) = at;
    }

    /// Whether the armed failure is still to come.
    fn armed(&self) -> bool {
        self.fails_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    fn step(&self) -> Result<(), Error> {
        let mut left = self.fails_at.lock().unwrap_or_else(PoisonError::into_inner);
        let fails = *left == Some(0);
        *left = left.and_then(|left| left.checked_sub(1));
        drop(left);
        if fails {
            Err(Error::other("the disk failed"))
        } else {
            Ok(())
        }
    }
}

impl StorageBackend for Faulty {
    fn len(&self) -> Result<u64, Error> {
        self.now.len()
    }
    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), Error> {
        self.now.read(offset, out)
    }
    fn set_len(&self, len: u64) -> Result<(), Error> {
        self.step()?;
        self.now.set_len(len)
    }
    fn sync_data(&self) -> Result<(), Error> {
        self.step()
    }
    fn write(&self, offset: u64, data: &[u8]) -> Result<(), Error> {
        self.step()?;
        self.now.write(offset, data)
    }
}

fn opened(disk: &Faulty) -> RedbJournal {
    RedbJournal::open_backend(disk.clone(), Options::default())
        .unwrap_or_else(|error| panic!("{error}"))
}

/// Fails each step of a commit in turn. The journal then refuses every call,
/// and opened again it holds the whole batch or none of it.
#[test]
fn a_failed_commit_leaves_the_journal_refusing_until_it_is_opened_again() {
    let chain = common::Chain::new(5);
    let id = chain.founding.header().chain();
    let failed = chain.after(&chain.founding, 1);
    let other = chain.after(&chain.founding, 2);
    let (mut back, mut gone) = (0, 0);
    for step in 0.. {
        let disk = Faulty::new();
        let mut journal = opened(&disk);
        journal
            .commit(vec![chain.record(&chain.founding, Shelf::Accepted)])
            .unwrap_or_else(|error| panic!("{error}"));
        // Fill the cache, from which redb would go on answering.
        assert_eq!(journal.top(&id), Ok(Some(Sequence::FIRST)));
        disk.arm(Some(step));
        let result = journal.commit(vec![chain.record(&failed, Shelf::Accepted)]);
        if disk.armed() {
            assert_eq!(result, Ok(()));
            break;
        }
        disk.arm(None);
        assert!(result.is_err(), "step {step} failed and the commit did not");
        assert!(journal.top(&id).is_err(), "step {step}: a top was given");
        assert!(journal.entry(&failed.header().id()).is_err());
        assert!(journal.start().is_err());
        assert!(
            journal
                .commit(vec![chain.record(&other, Shelf::Accepted)])
                .is_err(),
            "step {step}: another entry was taken for the number"
        );
        drop(journal);
        let journal = opened(&disk);
        assert_eq!(journal.entry(&other.header().id()), Ok(None));
        let top = journal.top(&id).map(|top| top.map(Sequence::get));
        if journal.entry(&failed.header().id()) == Ok(None) {
            assert_eq!(top, Ok(Some(1)));
            gone += 1;
        } else {
            assert_eq!(top, Ok(Some(2)));
            back += 1;
        }
    }
    println!("failed commits: {back} were whole after a reopen, {gone} were gone");
    assert!(back > 0, "no failed commit came back");
    assert!(gone > 0, "no failed commit was gone");
}

/// As a commit, a start that fails may be in the file.
#[test]
fn a_failed_start_leaves_the_journal_refusing_until_it_is_opened_again() {
    let mut failed = 0;
    for step in 0.. {
        let disk = Faulty::new();
        let mut journal = opened(&disk);
        assert_eq!(journal.start(), Ok(Starts(1)));
        disk.arm(Some(step));
        let result = journal.start();
        if disk.armed() {
            assert_eq!(result, Ok(Starts(2)));
            break;
        }
        disk.arm(None);
        assert!(result.is_err(), "step {step} failed and the start did not");
        assert!(
            journal.chains().is_err(),
            "step {step}: a read was answered"
        );
        assert!(journal.start().is_err(), "step {step}: a start was counted");
        drop(journal);
        let next = opened(&disk).start();
        assert!(
            matches!(next, Ok(Starts(2 | 3))),
            "step {step}: the next start is {next:?}"
        );
        failed += 1;
    }
    assert!(failed > 0, "no start failed");
}

/// A journal that notes every entry it is asked to store.
struct Noting {
    inner: RedbJournal,
    asked: Rc<RefCell<Vec<(Sequence, EntryId)>>>,
}

impl Journal for Noting {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }
    fn commit_noted(
        &mut self,
        batch: Vec<Record>,
        notes: Vec<NoteEdit>,
    ) -> Result<(), JournalError> {
        self.asked.borrow_mut().extend(
            batch
                .iter()
                .map(|record| (record.number(), record.header().id())),
        );
        self.inner.commit_noted(batch, notes)
    }
    fn notes(&self) -> Result<Vec<Note>, JournalError> {
        self.inner.notes()
    }
    fn entry(&self, id: &EntryId) -> Result<Option<Record>, JournalError> {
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
    fn set_aside(&self) -> Result<Vec<Record>, JournalError> {
        self.inner.set_aside()
    }
}

struct Still;

impl Clock for Still {
    fn now(&self) -> WallTime {
        WallTime(0)
    }
}

/// Gives other bytes every time, so no two entries are the same.
struct Counting(Rc<RefCell<u64>>);

impl Entropy for Counting {
    fn fill(&mut self, bytes: &mut [u8]) {
        let mut count = self.0.borrow_mut();
        *count += 1;
        bytes[..8].copy_from_slice(&count.to_be_bytes());
    }
}

/// A node whose write failed signs nothing more until its journal is opened
/// again. Then its next entry goes after the failed one when that is stored,
/// and nothing in its chain is forked.
#[test]
fn a_node_signs_no_second_entry_for_the_number_of_a_failed_write() {
    let draft = || Draft {
        ty: TypeName::new("journal-redb-test", "Note", 1),
        subject: Subject::Entity("note".into()),
        edit: Edit::Remove(Seen::default()),
        authority: Authority::Relaxed,
    };
    let mut back = 0;
    for step in 0.. {
        let disk = Faulty::new();
        let asked = Rc::new(RefCell::new(Vec::new()));
        let count = Rc::new(RefCell::new(0));
        let node = || {
            let journal = Noting {
                inner: opened(&disk),
                asked: Rc::clone(&asked),
            };
            let env = Env {
                clock: Box::new(Still),
                entropy: Box::new(Counting(Rc::clone(&count))),
            };
            let build = Build::storing().reading(&draft().ty.package, 1);
            Node::open(
                Identity::first(Keypair::from_seed(&[7; 32])),
                journal,
                build,
                env,
            )
            .unwrap_or_else(|error| panic!("{error}"))
        };
        let mut first = node();
        let key = Keypair::from_seed(&[7; 32]).public();
        let founding = FoundPrincipal {
            nodes: NodeList::new(vec![Member {
                node: NodeId::of_first_key(&key),
                key,
                roles: Roles {
                    signs: Signs::Votes,
                    hosts_proof_page: false,
                },
            }])
            .unwrap_or_else(|error| panic!("{error}")),
            recovery: Vec::new(),
            undo_window: Millis(0),
        };
        let (owner, _) = first
            .found_principal(founding)
            .unwrap_or_else(|error| panic!("{error}"));
        // Its founding puts the package of the draft at level 1.
        let (thing, _) = first
            .found_thing(owner, draft().ty)
            .unwrap_or_else(|error| panic!("{error}"));
        let root = Root::Thing(thing);
        let chain = ChainId::of(&key, &root);
        first
            .write(root, draft())
            .unwrap_or_else(|error| panic!("{error}"));
        disk.arm(Some(step));
        let result = first.write(root, draft());
        if disk.armed() {
            assert!(result.is_ok());
            break;
        }
        disk.arm(None);
        assert!(matches!(result, Err(WriteError::Journal(_))), "{result:?}");
        let signed = asked.borrow().len();
        let failed = asked.borrow()[signed - 1];
        for _ in 0..3 {
            assert!(first.write(root, draft()).is_err());
        }
        assert_eq!(
            asked.borrow().len(),
            signed,
            "step {step}: the node signed again before its journal was opened again"
        );
        drop(first);

        let mut second = node();
        let stored = second.journal().entry(&failed.1) != Ok(None);
        let next = second
            .write(root, draft())
            .unwrap_or_else(|error| panic!("{error}"));
        let placed = second
            .journal()
            .top(&chain)
            .unwrap_or_else(|error| panic!("{error}"))
            .unwrap_or_else(|| panic!("the chain is empty"));
        assert_eq!(placed.get(), failed.0.get() + u64::from(stored));
        assert_eq!(
            next.header().head().map(|head| head.number),
            Some(placed),
            "step {step}"
        );
        assert_eq!(second.journal().forks(), Ok(Vec::new()), "step {step}");
        back += u32::from(stored);
    }
    assert!(back > 0, "no failed write came back");
}

fn note_named(id: &str) -> Draft {
    let edit = FieldEdit {
        field: "title".into(),
        value: Some(Payload::new(vec![1])),
        seen: Seen::default(),
    };
    Draft {
        ty: TypeName::new("journal-redb-test", "Note", 1),
        subject: Subject::Entity(id.into()),
        edit: Edit::Fields(
            FieldEdits::new(vec![edit]).unwrap_or_else(|| panic!("the draft has a field")),
        ),
        authority: Authority::Relaxed,
    }
}

fn member(seed: u8) -> Member {
    let key = Keypair::from_seed(&[seed; 32]).public();
    Member {
        node: NodeId::of_first_key(&key),
        key,
        roles: Roles {
            signs: Signs::Votes,
            hosts_proof_page: false,
        },
    }
}

fn node_on<J: Journal>(seed: u8, journal: J, count: &Rc<RefCell<u64>>) -> Node<J, Keypair> {
    let env = Env {
        clock: Box::new(Still),
        entropy: Box::new(Counting(Rc::clone(count))),
    };
    let build = Build::storing().reading("journal-redb-test", 1);
    Node::open(
        Identity::first(Keypair::from_seed(&[seed; 32])),
        journal,
        build,
        env,
    )
    .unwrap_or_else(|error| panic!("{error}"))
}

/// A node chooses what it copies, walks, narrows that and stops copying.
/// Whichever write to the disk fails, it says so and answers nothing more.
/// Opened again it agrees with its journal, and doing the same again ends the
/// same. The walk notes where it is, so those writes fail as well.
#[test]
fn a_walk_goes_on_after_any_write_to_the_disk_failed() {
    let count = Rc::new(RefCell::new(0));
    let mut source = node_on(7, MemoryJournal::new(), &count);
    let members = [7, 8].map(member);
    let founding = FoundPrincipal {
        nodes: NodeList::new(members.to_vec()).unwrap_or_else(|error| panic!("{error}")),
        recovery: Vec::new(),
        undo_window: Millis(0),
    };
    let (owner, _) = source
        .found_principal(founding)
        .unwrap_or_else(|error| panic!("{error}"));
    let (thing, _) = source
        .found_thing(owner, note_named("a").ty)
        .unwrap_or_else(|error| panic!("{error}"));
    let root = Root::Thing(thing);
    source
        .want(root, [Part::All])
        .unwrap_or_else(|error| panic!("{error}"));
    // The walk asks what the header of the last one hides, and notes that place.
    let mut other = note_named("a");
    other.ty.name = "Other".into();
    for draft in [note_named("a"), note_named("b"), note_named("a"), other] {
        source
            .write(root, draft)
            .unwrap_or_else(|error| panic!("{error}"));
    }
    let key = Keypair::from_seed(&[7; 32]).public();
    let asker = Keypair::from_seed(&[8; 32]).public();
    let part = Part::Of(Scope::Subject {
        ty: note_named("a").ty.plain(),
        subject: Subject::Entity("a".into()),
    });
    let places = std::cell::Cell::new(0);
    let is_place = |Note { name, .. }: &Note| {
        name.split(|byte| *byte == 0)
            .nth(1)
            .is_some_and(|kind| kind.starts_with(b"b"))
    };
    let mut copy = |node: &mut Node<RedbJournal, Keypair>| -> Result<(), JournalError> {
        node.want(root, [Part::Of(Scope::Type(note_named("a").ty.plain()))])?;
        let mut walk = node.walk(root, key)?;
        while let Some(ask) = node.ask(&mut walk, 300)? {
            let reply = source
                .serve(&asker, &ask, 300)
                .unwrap_or_else(|error| panic!("{error}"));
            node.take_reply(&mut walk, &reply)?;
            let notes = node.journal().notes()?;
            places.set(places.get() + notes.iter().filter(|note| is_place(note)).count());
        }
        node.want(root, [part.clone()])?;
        node.saw([key])
    };
    let wholly = |node: &Node<RedbJournal, Keypair>| {
        let shown = node
            .list(root, &part)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(shown.value.len(), 1);
        assert!(shown.is_complete());
        let seen = node.last_seen().unwrap_or_else(|error| panic!("{error}"));
        assert!(seen.contains_key(&key));
    };
    let mut stopped = 0;
    let mut last = false;
    for step in 0.. {
        let disk = Faulty::new();
        let mut first = node_on(8, opened(&disk), &count);
        disk.arm(Some(step));
        let result = copy(&mut first).and_then(|()| first.stop_copying(root));
        if disk.armed() {
            assert_eq!(result, Ok(()));
            last = true;
        }
        disk.arm(None);
        if !last {
            assert!(result.is_err(), "write {step} failed unseen");
            assert!(first.failure().is_some());
            assert!(first.list(root, &part).is_err());
            assert!(first.newest_digest(&root).is_err());
            stopped += 1;
        }
        drop(first);
        let mut second = node_on(8, opened(&disk), &count);
        assert_eq!(second.audit(), Ok(Vec::new()), "write {step}");
        copy(&mut second).unwrap_or_else(|error| panic!("{error}"));
        wholly(&second);
        drop(second);
        // The holder of a node keeps notes of its own there, whatever they say.
        let mut journal = opened(&disk);
        let name = [&[OWNER_NOTE], &b"seen\0"[..]].concat();
        let value = b"of the holder".to_vec();
        journal
            .commit_noted(Vec::new(), vec![Note { name, value }.into()])
            .unwrap_or_else(|error| panic!("{error}"));
        wholly(&node_on(8, journal, &count));
        if last {
            break;
        }
    }
    assert!(stopped > 20, "only {stopped} writes failed");
    assert!(places.get() > 0, "no walk noted where it was");
}

/// A node of an owner that holds six entries of a writer and a receipt that
/// names the last one. Node 8 may read its root.
fn source_with_a_receipt(count: &Rc<RefCell<u64>>) -> (Node<MemoryJournal, Keypair>, Root) {
    let mut source = node_on(7, MemoryJournal::new(), count);
    let mut writer = node_on(9, MemoryJournal::new(), count);
    let key = Keypair::from_seed(&[7; 32]).public();
    let founding = FoundPrincipal {
        nodes: NodeList::new(vec![Member {
            node: NodeId::of_first_key(&key),
            key,
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
        }])
        .unwrap_or_else(|error| panic!("{error}")),
        recovery: Vec::new(),
        undo_window: Millis(0),
    };
    let (owner, person) = source
        .found_principal(founding)
        .unwrap_or_else(|error| panic!("{error}"));
    let (thing, found) = source
        .found_thing(owner, note_named("a").ty)
        .unwrap_or_else(|error| panic!("{error}"));
    let root = Root::Thing(thing);
    source
        .want(root, [Part::All])
        .unwrap_or_else(|error| panic!("{error}"));
    let holders = [(9, Access::Write), (8, Access::Read)];
    let grants = holders.map(|(seed, access)| {
        let holder = Keypair::from_seed(&[seed; 32]).public();
        let grant = Grant {
            holder: Holder::Node(NodeId::of_first_key(&holder)),
            access,
            scope: Scope::Root,
            not_before: None,
            not_after: None,
        };
        source
            .state(root, Statement::Grant(grant))
            .unwrap_or_else(|error| panic!("{error}"))
    });
    told(
        &mut writer,
        &[(Root::Principal(owner), person), (root, found)],
    );
    writer
        .receive(&Delivery::Full(grants[0].clone()).encode())
        .unwrap_or_else(|error| panic!("{error}"));
    for _ in 0..6 {
        let entry = writer
            .write_under(root, grants[0].header().id(), note_named("z"))
            .unwrap_or_else(|error| panic!("{error}"));
        source
            .receive(&Delivery::Full(entry).encode())
            .unwrap_or_else(|error| panic!("{error}"));
    }
    source
        .sign_receipt(root)
        .unwrap_or_else(|error| panic!("{error}"));
    (source, root)
}

/// A receipt names the end of a chain of which this node may be given nothing,
/// and the source gets through its numbers in small steps. What it said is one
/// note. Whichever write to the disk fails, the node opened again agrees with
/// its journal, and the next walks end the same.
#[test]
fn what_is_said_by_number_is_there_or_not_after_any_write_failed() {
    let count = Rc::new(RefCell::new(0));
    let (mut source, root) = source_with_a_receipt(&count);
    let key = Keypair::from_seed(&[7; 32]).public();
    let asker = Keypair::from_seed(&[8; 32]).public();
    let part = Part::Of(Scope::Subject {
        ty: note_named("a").ty.plain(),
        subject: Subject::Entity("a".into()),
    });
    let is_told = |Note { name, .. }: &Note| {
        name.split(|byte| *byte == 0)
            .nth(1)
            .is_some_and(|kind| kind.starts_with(b"t"))
    };
    let seen = std::cell::Cell::new(0);
    let mut copy = |node: &mut Node<RedbJournal, Keypair>| -> Result<(), JournalError> {
        node.want(root, [part.clone()])?;
        let mut walk = node.walk(root, key)?;
        while let Some(ask) = node.ask(&mut walk, 1)? {
            let reply = source
                .serve(&asker, &ask, 1)
                .unwrap_or_else(|error| panic!("{error}"));
            node.take_reply(&mut walk, &reply)?;
            let notes = node.journal().notes()?;
            seen.set(seen.get() + notes.iter().filter(|note| is_told(note)).count());
        }
        Ok(())
    };
    let wholly = |node: &Node<RedbJournal, Keypair>| {
        assert_eq!(node.gaps(&root, &part), Ok(Vec::new()));
    };
    let mut stopped = 0;
    for step in 0.. {
        let disk = Faulty::new();
        let mut first = node_on(8, opened(&disk), &count);
        disk.arm(Some(step));
        let result = copy(&mut first);
        let is_last = disk.armed();
        disk.arm(None);
        assert_eq!(result.is_ok(), is_last, "write {step}");
        stopped += usize::from(!is_last);
        drop(first);
        let mut second = node_on(8, opened(&disk), &count);
        assert_eq!(second.audit(), Ok(Vec::new()), "write {step}");
        copy(&mut second).unwrap_or_else(|error| panic!("{error}"));
        wholly(&second);
        drop(second);
        wholly(&node_on(8, opened(&disk), &count));
        if is_last {
            break;
        }
    }
    assert!(stopped > 20, "only {stopped} writes failed");
    assert!(seen.get() > 0, "nothing was said by number");
}

fn only(step: myko_node::Step) -> Option<Message> {
    step.send.into_iter().next().map(|(_, message)| message)
}

/// The foundings of an owner and of a thing, each with its root.
type Foundings = [(Root, Entry); 2];

/// Has `to` copy these roots and hands it their foundings.
fn told<J: Journal>(to: &mut Node<J, Keypair>, foundings: &Foundings) {
    for (root, _) in foundings {
        to.want(*root, []).unwrap_or_else(|error| panic!("{error}"));
    }
    for (_, entry) in foundings {
        to.receive(&Delivery::Full(entry.clone()).encode())
            .unwrap_or_else(|error| panic!("{error}"));
    }
}

/// A change that sets the holder of one note.
fn held_by(value: &str) -> Motion {
    let edit = FieldEdit {
        field: "holder".into(),
        value: Some(Payload::new(value.as_bytes().to_vec())),
        seen: Seen::default(),
    };
    Motion {
        ty: TypeName::new("journal-redb-test", "Note", 1),
        subject: Subject::Entity("note".into()),
        edit: FieldEdits::new(vec![edit]).map_or_else(|| panic!("one field"), Edit::Fields),
        ready: Vec::new(),
    }
}

/// Two of three voters: one on `disk`, and one that proposes to it.
fn two_voters(
    disk: &Faulty,
    count: &Rc<RefCell<u64>>,
    ty: &TypeName,
) -> (
    Node<RedbJournal, Keypair>,
    Node<MemoryJournal, Keypair>,
    Foundings,
) {
    let mut voter = node_on(7, opened(disk), count);
    let mut proposer = node_on(8, MemoryJournal::new(), count);
    let members = [7, 8, 9].map(|seed| {
        let key = Keypair::from_seed(&[seed; 32]).public();
        Member {
            node: NodeId::of_first_key(&key),
            key,
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
        }
    });
    let founding = FoundPrincipal {
        nodes: NodeList::new(members.to_vec()).unwrap_or_else(|error| panic!("{error}")),
        recovery: Vec::new(),
        undo_window: Millis(0),
    };
    let (owner, first) = voter
        .found_principal(founding)
        .unwrap_or_else(|error| panic!("{error}"));
    let (thing, second) = voter
        .found_thing(owner, ty.clone())
        .unwrap_or_else(|error| panic!("{error}"));
    let foundings = [
        (Root::Principal(owner), first),
        (Root::Thing(thing), second),
    ];
    told(&mut proposer, &foundings);
    (voter, proposer, foundings)
}

/// A voter whose commit failed says nothing. Opened again it holds the whole
/// promise or vote, or nothing of it, and what it kept before in any case.
#[test]
fn a_voter_holds_all_or_none_of_a_promise_or_vote_that_failed() {
    let motion = Motion {
        ty: TypeName::new("journal-redb-test", "Note", 1),
        subject: Subject::Entity("note".into()),
        edit: Edit::Remove(Seen::default()),
        ready: Vec::new(),
    };
    for is_vote in [false, true] {
        let (mut back, mut gone) = (0, 0);
        for step in 0.. {
            let disk = Faulty::new();
            let count = Rc::new(RefCell::new(0));
            let (mut voter, mut proposer, [_, (root, _)]) = two_voters(&disk, &count, &motion.ty);
            let (voter_id, proposer_id) = (voter.id(), proposer.id());
            let asks = proposer
                .decide(root, motion.clone(), RecordVersion(1))
                .unwrap_or_else(|error| panic!("{error}"));
            let mut asked = only(asks).unwrap_or_else(|| panic!("it asks"));
            let round = asked.term().round;
            if is_vote {
                let promised = voter
                    .answer(proposer_id, asked)
                    .unwrap_or_else(|error| panic!("{error}"));
                let promised = only(promised).unwrap_or_else(|| panic!("a promise"));
                let step = proposer
                    .answer(voter_id, promised)
                    .unwrap_or_else(|error| panic!("{error}"));
                asked = only(step).unwrap_or_else(|| panic!("a proposal"));
            }
            disk.arm(Some(step));
            let answer = voter.answer(proposer_id, asked.clone());
            if disk.armed() {
                assert!(answer.is_ok());
                break;
            }
            disk.arm(None);
            assert!(answer.is_err(), "step {step} failed and it answered");
            assert!(voter.answer(proposer_id, asked.clone()).is_err());
            assert!(voter.waiting().is_err());
            drop(voter);

            let mut voter = node_on(7, opened(&disk), &count);
            let mut term = asked.term().clone();
            term.round = Round {
                number: u64::MAX,
                ..round
            };
            let own = voter
                .answer(proposer_id, Message::Prepare { term })
                .unwrap_or_else(|error| panic!("{error}"));
            let Some(Message::Declined {
                why: Declined::At(own),
                ..
            }) = only(own)
            else {
                panic!("it says its own round");
            };
            let is_stored = if is_vote {
                assert_eq!(own, Some(round), "step {step}: it forgot its promise");
                voter.waiting().is_ok_and(|waiting| !waiting.is_empty())
            } else {
                assert!(own.is_none_or(|own| own == round), "step {step}: {own:?}");
                own.is_some()
            };
            let again = voter
                .answer(proposer_id, asked)
                .unwrap_or_else(|error| panic!("{error}"));
            // What it signed and never sent is no sign that it was put back.
            assert_eq!(voter.forgotten(), Ok(None), "step {step}");
            match only(again) {
                Some(Message::Voted { .. }) => assert!(is_vote),
                Some(Message::Promised { .. }) => assert!(!is_vote && !is_stored),
                Some(Message::Declined { .. }) => assert!(!is_vote && is_stored),
                other => panic!("step {step}: {other:?}"),
            }
            if is_stored {
                back += 1;
            } else {
                gone += 1;
            }
        }
        assert!(
            back > 0 && gone > 0,
            "vote {is_vote}: {back} back, {gone} gone"
        );
    }
}

/// A sole voter whose chain is forked decides without an entry. When that
/// commit fails it answers an error, and opened again it holds the whole
/// finished version or nothing of it. Either way it never signs another
/// change for a version that it stored.
#[test]
fn a_sole_voter_holds_all_or_none_of_a_decision_that_failed() {
    let ty = TypeName::new("journal-redb-test", "Note", 1);
    let draft = || Draft {
        ty: ty.clone(),
        subject: Subject::Entity("other".into()),
        edit: Edit::Remove(Seen::default()),
        authority: Authority::Relaxed,
    };
    let (mut back, mut gone) = (0, 0);
    for step in 0.. {
        let disk = Faulty::new();
        let count = Rc::new(RefCell::new(0));
        let mut voter = node_on(7, opened(&disk), &count);
        let mut twin = node_on(7, MemoryJournal::new(), &count);
        let key = Keypair::from_seed(&[7; 32]).public();
        let founding = FoundPrincipal {
            nodes: NodeList::new(vec![Member {
                node: NodeId::of_first_key(&key),
                key,
                roles: Roles {
                    signs: Signs::Votes,
                    hosts_proof_page: false,
                },
            }])
            .unwrap_or_else(|error| panic!("{error}")),
            recovery: Vec::new(),
            undo_window: Millis(0),
        };
        let (owner, first) = voter
            .found_principal(founding)
            .unwrap_or_else(|error| panic!("{error}"));
        let (thing, second) = voter
            .found_thing(owner, ty.clone())
            .unwrap_or_else(|error| panic!("{error}"));
        told(
            &mut twin,
            &[
                (Root::Principal(owner), first),
                (Root::Thing(thing), second),
            ],
        );
        let root = Root::Thing(thing);
        // Two programs with one key wrote at one number.
        voter
            .write(root, draft())
            .unwrap_or_else(|error| panic!("{error}"));
        let other = twin
            .write(root, draft())
            .unwrap_or_else(|error| panic!("{error}"));
        voter
            .receive(&Delivery::Full(other).encode())
            .unwrap_or_else(|error| panic!("{error}"));
        assert!(voter.write(root, draft()).is_err(), "its chain is forked");

        let wish = held_by("x");
        let job = wish.record(root);
        disk.arm(Some(step));
        let result = voter.decide(root, wish.clone(), RecordVersion(1));
        if disk.armed() {
            let decided = result.unwrap_or_else(|error| panic!("{error}"));
            assert!(matches!(
                decided.outcome,
                Some(Outcome::Decided { entry: None, .. })
            ));
            break;
        }
        disk.arm(None);
        assert!(result.is_err(), "step {step} failed and it decided");
        assert!(voter.decide(root, wish.clone(), RecordVersion(1)).is_err());
        drop(voter);

        let mut voter = node_on(7, opened(&disk), &count);
        let kept = voter.newest(&job).unwrap_or_else(|error| panic!("{error}"));
        // It wants something else now, at the same version.
        let step = voter
            .decide(root, held_by("y"), RecordVersion(1))
            .unwrap_or_else(|error| panic!("{error}"));
        let newest = voter
            .newest(&job)
            .unwrap_or_else(|error| panic!("{error}"))
            .unwrap_or_else(|| panic!("a version is finished"));
        assert_eq!(newest.version(), RecordVersion(1));
        if let Some(kept) = kept {
            assert_eq!(kept.motion.hash(), wish.hash());
            assert_eq!(newest, kept, "it decided one version twice");
            assert!(!matches!(step.outcome, Some(Outcome::Decided { .. })));
            back += 1;
        } else {
            assert_eq!(newest.motion.hash(), held_by("y").hash());
            gone += 1;
        }
    }
    assert!(back > 0 && gone > 0, "{back} back, {gone} gone");
}

/// A voter asks for a version while another decides it, and learns it by a
/// walk. Whichever write to the disk fails, it says so and answers nothing
/// more. Opened again it holds the whole version or nothing of it, signs for
/// no other change at it once it knows it, and the next walk ends the same.
#[test]
fn a_voter_holds_all_or_none_of_a_version_that_a_walk_brings() {
    let asker = Keypair::from_seed(&[7; 32]).public();
    let source = Keypair::from_seed(&[8; 32]).public();
    let (mut back, mut gone) = (0, 0);
    for step in 0.. {
        let disk = Faulty::new();
        let count = Rc::new(RefCell::new(0));
        let (mut voter, mut proposer, foundings) = two_voters(&disk, &count, &held_by("").ty);
        let mut third = node_on(9, MemoryJournal::new(), &count);
        told(&mut third, &foundings);
        let root = foundings[1].0;
        voter
            .want(root, [Part::All])
            .unwrap_or_else(|error| panic!("{error}"));
        let open = voter
            .decide(root, held_by("mine"), RecordVersion(1))
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(open.send.len(), 2);
        // The proposer and the third voter decide it. The voter hears nothing.
        let mut asks = proposer
            .decide(root, held_by("theirs"), RecordVersion(1))
            .unwrap_or_else(|error| panic!("{error}"));
        while asks.outcome.is_none() {
            let to_third = asks.send.into_iter().find(|(to, _)| *to == third.id());
            let (_, message) = to_third.unwrap_or_else(|| panic!("it asks the third"));
            let answer = third
                .answer(proposer.id(), message)
                .unwrap_or_else(|error| panic!("{error}"));
            let answer = only(answer).unwrap_or_else(|| panic!("an answer"));
            asks = proposer
                .answer(third.id(), answer)
                .unwrap_or_else(|error| panic!("{error}"));
        }
        let job = held_by("").record(root);
        let mut copy = |node: &mut Node<RedbJournal, Keypair>| -> Result<(), JournalError> {
            let mut walk = node.walk(root, source)?;
            while let Some(ask) = node.ask(&mut walk, 4_096)? {
                let reply = proposer
                    .serve(&asker, &ask, 4_096)
                    .unwrap_or_else(|error| panic!("{error}"));
                node.take_reply(&mut walk, &reply)?;
            }
            Ok(())
        };
        let knows = |node: &mut Node<RedbJournal, Keypair>| {
            let newest = node.newest(&job).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(newest.map(|one| one.motion), Some(held_by("theirs")));
            assert_eq!(node.waiting(), Ok(Vec::new()));
            let again = node
                .decide(root, held_by("mine"), RecordVersion(1))
                .unwrap_or_else(|error| panic!("{error}"));
            assert!(again.send.is_empty());
            assert!(matches!(again.outcome, Some(Outcome::NotNext(Some(_)))));
        };
        disk.arm(Some(step));
        let result = copy(&mut voter);
        if disk.armed() {
            assert_eq!(result, Ok(()));
            disk.arm(None);
            knows(&mut voter);
            break;
        }
        disk.arm(None);
        assert!(result.is_err(), "write {step} failed unseen");
        assert!(voter.newest(&job).is_err());
        assert!(voter.waiting().is_err());
        drop(voter);

        let mut voter = node_on(7, opened(&disk), &count);
        assert_eq!(voter.audit(), Ok(Vec::new()), "write {step}");
        let is_known = voter
            .newest(&job)
            .unwrap_or_else(|error| panic!("{error}"))
            .is_some();
        if is_known {
            knows(&mut voter);
            back += 1;
        } else {
            gone += 1;
        }
        copy(&mut voter).unwrap_or_else(|error| panic!("{error}"));
        knows(&mut voter);
    }
    assert!(back > 0 && gone > 0, "{back} back, {gone} gone");
}

/// A build that gives every value `gives` at major 2.
fn raising(disk: &Faulty, count: &Rc<RefCell<u64>>, gives: u8) -> Node<RedbJournal, Keypair> {
    let env = Env {
        clock: Box::new(Still),
        entropy: Box::new(Counting(Rc::clone(count))),
    };
    let package = "journal-redb-test";
    let build = Build::storing().reading(package, 2).upgrading(
        package,
        1,
        Arc::new(move |_, _, _| Some(vec![gives])),
    );
    Node::open(
        Identity::first(Keypair::from_seed(&[7; 32])),
        opened(disk),
        build,
        env,
    )
    .unwrap_or_else(|error| panic!("{error}"))
}

/// The root of a node that has the rows `ids` at major 1.
fn with_rows(disk: &Faulty, count: &Rc<RefCell<u64>>, ids: [&str; 3]) -> Root {
    let mut node = node_on(7, opened(disk), count);
    let key = Keypair::from_seed(&[7; 32]).public();
    let founding = FoundPrincipal {
        nodes: NodeList::new(vec![Member {
            node: NodeId::of_first_key(&key),
            key,
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
        }])
        .unwrap_or_else(|error| panic!("{error}")),
        recovery: Vec::new(),
        undo_window: Millis(0),
    };
    let (owner, _) = node
        .found_principal(founding)
        .unwrap_or_else(|error| panic!("{error}"));
    let (thing, _) = node
        .found_thing(owner, note_named("a").ty)
        .unwrap_or_else(|error| panic!("{error}"));
    let root = Root::Thing(thing);
    for id in ids {
        node.write(root, note_named(id))
            .unwrap_or_else(|error| panic!("{error}"));
    }
    root
}

/// A build began to raise the package and stopped. Another one gives the same
/// major another form, and must leave one subject as it is. It writes the
/// values again, whichever write to the disk fails on the way.
#[test]
fn a_raise_in_another_form_goes_on_after_any_write_to_the_disk_failed() {
    let package: Arc<str> = "journal-redb-test".into();
    let ty = TypeName::new("journal-redb-test", "Note", 2);
    let subject = |id: &str| Subject::Entity(id.into());
    let mut stopped = 0;
    for step in 0.. {
        let count = Rc::new(RefCell::new(0));
        let disk = Faulty::new();
        let root = with_rows(&disk, &count, ["left", "moved", "other"]);
        let key = Keypair::from_seed(&[7; 32]).public();
        let top = |node: &Node<RedbJournal, Keypair>| {
            let top = node.journal().top(&ChainId::of(&key, &root));
            top.ok().flatten().unwrap_or_else(|| panic!("a chain"))
        };
        let plain = (Arc::clone(&package), Arc::from("Note"));
        let left: BTreeMap<_, _> =
            std::iter::once((plain.clone(), BTreeSet::from([subject("left")]))).collect();

        let mut trial = raising(&disk, &count, 9);
        trial.know_forms(Forms {
            left: left.clone(),
            ..Forms::default()
        });
        trial
            .migrate(root, &package, 2)
            .unwrap_or_else(|error| panic!("{error}"));
        let from = top(&trial).next().unwrap_or_else(|| panic!("a number"));
        drop(trial);

        let forms = Forms {
            left,
            migrated_from: std::iter::once((plain, from)).collect(),
        };
        let raise = |node: &mut Node<RedbJournal, Keypair>| -> Result<(), String> {
            node.know_forms(forms.clone());
            let failed = |error: &dyn std::fmt::Debug| format!("{error:?}");
            node.migrate(root, &package, 2)
                .map_err(|error| failed(&error))?;
            let raises = std::iter::once((Arc::clone(&package), 2)).collect();
            let (draft, version) = node
                .draft_levels(root, &raises)
                .map_err(|error| failed(&error))?;
            node.decide(root, Motion::from(&draft), version)
                .map(drop)
                .map_err(|error| failed(&error))
        };
        let mut last = raising(&disk, &count, 2);
        disk.arm(Some(step));
        let done = raise(&mut last);
        let is_whole = disk.armed();
        disk.arm(None);
        drop(last);
        let mut last = raising(&disk, &count, 2);
        if is_whole {
            assert_eq!(done, Ok(()));
        } else {
            stopped += 1;
            if last.level(&root, &package) != myko_node::LevelReading::At(2) {
                raise(&mut last).unwrap_or_else(|error| panic!("write {step}: {error}"));
            }
        }
        assert_eq!(last.audit(), Ok(Vec::new()), "write {step}");
        assert_eq!(
            last.level(&root, &package),
            myko_node::LevelReading::At(2),
            "write {step}"
        );
        for id in ["moved", "other"] {
            let shown = last.shown(root, &ty, &subject(id), "title").value;
            assert_eq!(shown, Shown::Value(vec![2]), "write {step}: {id}");
        }
        let changed = last
            .changed(root, &ty, &subject("left"))
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(changed.own.map(|(_, major)| major), Some(1), "write {step}");
        assert!(!changed.has_others);
        if is_whole {
            break;
        }
    }
    assert!(stopped > 5, "only {stopped} writes failed");
}
