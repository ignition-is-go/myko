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
    io::Error,
    rc::Rc,
    sync::{Arc, Mutex, PoisonError},
};

use myko_entry::{
    Authority, ChainId, Edit, EntryId, FieldEdit, FieldEdits, FoundPrincipal, Keypair, Member,
    Millis, NodeId, NodeList, Part, Payload, Roles, Root, Scope, Seen, Sequence, Signer as _,
    Signs, Starts, Subject, TypeName, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Noted, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal, StorageBackend};
use myko_node::{Build, Clock, Draft, Entropy, Env, Identity, Node, WriteError};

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
    fn commit(&mut self, batch: Vec<Record>) -> Result<(), JournalError> {
        self.asked.borrow_mut().extend(
            batch
                .iter()
                .map(|record| (record.number(), record.header().id())),
        );
        self.inner.commit(batch)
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

fn node_on<J: Journal>(journal: J, seed: u8, count: &Rc<RefCell<u64>>) -> Node<J, Keypair> {
    Node::open(
        Identity::first(Keypair::from_seed(&[seed; 32])),
        journal,
        Build::storing().reading("journal-redb-test", 1),
        Env {
            clock: Box::new(Still),
            entropy: Box::new(Counting(Rc::clone(count))),
        },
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
    let mut source = node_on(MemoryJournal::default(), 7, &count);
    let members = [7, 8].map(|seed| {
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
    for id in ["a", "b", "a"] {
        source
            .write(root, note_named(id))
            .unwrap_or_else(|error| panic!("{error}"));
    }
    let key = Keypair::from_seed(&[7; 32]).public();
    let asker = Keypair::from_seed(&[8; 32]).public();
    let part = Part::Of(Scope::Subject {
        ty: note_named("a").ty.plain(),
        subject: Subject::Entity("a".into()),
    });
    let places = std::cell::Cell::new(0);
    let is_place = |(key, _): &Noted| {
        key.split(|byte| *byte == 0)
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
        node.want(root, [part.clone()])
    };
    let wholly = |node: &Node<RedbJournal, Keypair>| {
        let shown = node
            .list(root, &part)
            .unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(shown.value.len(), 1);
        assert!(shown.is_complete());
    };
    let mut stopped = 0;
    let mut last = false;
    for step in 0.. {
        let disk = Faulty::new();
        let mut first = node_on(opened(&disk), 8, &count);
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
            assert!(first.newest(&root).is_err());
            stopped += 1;
        }
        drop(first);
        let mut second = node_on(opened(&disk), 8, &count);
        assert_eq!(second.audit(), Ok(Vec::new()), "write {step}");
        copy(&mut second).unwrap_or_else(|error| panic!("{error}"));
        wholly(&second);
        drop(second);
        wholly(&node_on(opened(&disk), 8, &count));
        if last {
            break;
        }
    }
    assert!(stopped > 20, "only {stopped} writes failed");
    assert!(places.get() > 0, "no walk noted where it was");
}
