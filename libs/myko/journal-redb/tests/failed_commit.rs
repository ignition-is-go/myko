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
    Act, Admission, Authority, ChainId, DecisionId, Delivery, Edit, EntryId, FieldEdit, FieldEdits,
    Finished, FoundPrincipal, Keypair, Member, Message, Motion, NodeId, NodeList, Payload,
    RecordVersion, Roles, Root, Round, Seen, Sequence, Signer as _, Signs, Starts, Subject, Term,
    TypeName, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal, StorageBackend};
use myko_node::{Build, Clock, Draft, Entropy, Env, Identity, Node, Outcome, WriteError};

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
    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        self.asked.borrow_mut().extend(
            batch
                .iter()
                .map(|record| (record.number(), record.header().id())),
        );
        self.inner.commit_noted(batch, notes)
    }
    fn note(&self, name: &[u8]) -> Result<Option<Vec<u8>>, JournalError> {
        self.inner.note(name)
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
        let founding = founding(&[(7, first.admission())]);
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

/// A principal with these voters, by seed.
fn founding(voters: &[(u8, Admission)]) -> FoundPrincipal {
    let members = voters.iter().map(|(seed, admission)| {
        let key = Keypair::from_seed(&[*seed; 32]).public();
        Member {
            node: NodeId::of_first_key(&key),
            key,
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
            admission: *admission,
        }
    });
    FoundPrincipal {
        nodes: NodeList::new(members.collect()).unwrap_or_else(|error| panic!("{error}")),
    }
}

fn only(step: myko_node::Step) -> Option<Message> {
    step.send.into_iter().next().map(|(_, message)| message)
}

/// Two of three voters: one on `disk`, and one that proposes to it.
fn two_voters(
    disk: &Faulty,
    count: &Rc<RefCell<u64>>,
    ty: &TypeName,
) -> (
    Node<RedbJournal, Keypair>,
    Node<MemoryJournal, Keypair>,
    Root,
) {
    let mut voter = node_on(7, opened(disk), count);
    let mut proposer = node_on(8, MemoryJournal::new(), count);
    let founding = founding(&[
        (7, voter.admission()),
        (8, proposer.admission()),
        (
            9,
            Admission {
                since: WallTime(1),
                id: [9; 16],
            },
        ),
    ]);
    let (owner, first) = voter
        .found_principal(founding)
        .unwrap_or_else(|error| panic!("{error}"));
    let (thing, second) = voter
        .found_thing(owner, ty.clone())
        .unwrap_or_else(|error| panic!("{error}"));
    for entry in [first, second] {
        proposer
            .receive(&Delivery::Full(entry).encode())
            .unwrap_or_else(|error| panic!("{error}"));
    }
    (voter, proposer, Root::Thing(thing))
}

fn prepared(asked: &Message) -> Term {
    let Message::Prepare { term, .. } = asked else {
        panic!("it asks for a promise first");
    };
    *term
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
            let (mut voter, mut proposer, root) = two_voters(&disk, &count, &motion.ty);
            let (voter_id, proposer_id) = (voter.id(), proposer.id());
            let asks = proposer
                .decide(root, motion.clone(), RecordVersion(1))
                .unwrap_or_else(|error| panic!("{error}"));
            let mut asked = only(asks).unwrap_or_else(|| panic!("it asks"));
            let term = prepared(&asked);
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
            let far = Message::Prepare {
                term: Term {
                    round: Round {
                        number: u64::MAX,
                        ..term.round
                    },
                    ..term
                },
                finished: DecisionId::founding(&term.owner),
            };
            let own = voter
                .answer(proposer_id, far)
                .unwrap_or_else(|error| panic!("{error}"));
            let Some(Message::Outranked { own, .. }) = only(own) else {
                panic!("it says its own round");
            };
            let is_stored = if is_vote {
                assert_eq!(own, Some(term.round), "step {step}: it forgot its promise");
                voter.waiting().is_ok_and(|waiting| !waiting.is_empty())
            } else {
                assert!(
                    own.is_none_or(|own| own == term.round),
                    "step {step}: {own:?}"
                );
                own.is_some()
            };
            let again = voter
                .answer(proposer_id, asked)
                .unwrap_or_else(|error| panic!("{error}"));
            // What it signed and never sent is no sign that it was put back.
            assert_eq!(voter.forgotten(), None, "step {step}");
            match only(again) {
                Some(Message::Voted { .. }) => assert!(is_vote),
                Some(Message::Promised { .. }) => assert!(!is_vote && !is_stored),
                Some(Message::Outranked { .. }) => assert!(!is_vote && is_stored),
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
#[allow(clippy::too_many_lines)]
fn a_sole_voter_holds_all_or_none_of_a_decision_that_failed() {
    let ty = TypeName::new("journal-redb-test", "Note", 1);
    let draft = || Draft {
        ty: ty.clone(),
        subject: Subject::Entity("other".into()),
        edit: Edit::Remove(Seen::default()),
        authority: Authority::Relaxed,
    };
    let motion = |value: &str| {
        let edit = FieldEdit {
            field: "holder".into(),
            value: Some(Payload::new(value.as_bytes().to_vec())),
            seen: Seen::default(),
        };
        Motion {
            ty: ty.clone(),
            subject: Subject::Entity("note".into()),
            edit: FieldEdits::new(vec![edit]).map_or_else(|| panic!("one field"), Edit::Fields),
            ready: Vec::new(),
        }
    };
    let (mut back, mut gone) = (0, 0);
    for step in 0.. {
        let disk = Faulty::new();
        let count = Rc::new(RefCell::new(0));
        let mut voter = node_on(7, opened(&disk), &count);
        let mut twin = node_on(7, MemoryJournal::new(), &count);
        let founding = founding(&[(7, voter.admission())]);
        let (owner, first) = voter
            .found_principal(founding)
            .unwrap_or_else(|error| panic!("{error}"));
        let (thing, second) = voter
            .found_thing(owner, ty.clone())
            .unwrap_or_else(|error| panic!("{error}"));
        for entry in [first, second] {
            twin.receive(&Delivery::Full(entry).encode())
                .unwrap_or_else(|error| panic!("{error}"));
        }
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

        let wish = motion("x");
        let job = wish.record(root);
        disk.arm(Some(step));
        let result = voter.decide(root, wish.clone(), RecordVersion(1));
        if disk.armed() {
            let decided = result.unwrap_or_else(|error| panic!("{error}"));
            assert!(
                matches!(&decided.outcomes[..], [Outcome::Decided { entries, .. }] if entries.is_empty())
            );
            break;
        }
        disk.arm(None);
        assert!(result.is_err(), "step {step} failed and it decided");
        assert!(voter.decide(root, wish.clone(), RecordVersion(1)).is_err());
        drop(voter);

        let mut voter = node_on(7, opened(&disk), &count);
        let last = |voter: &mut Node<RedbJournal, Keypair>| {
            let last = voter
                .last_change(&job)
                .unwrap_or_else(|error| panic!("{error}"));
            let decision = voter
                .finished(owner, &last.decision)
                .unwrap_or_else(|error| panic!("{error}"));
            (last.version, decision)
        };
        let (version, kept) = last(&mut voter);
        // It wants something else now, at the same version.
        let step = voter
            .decide(root, motion("y"), RecordVersion(1))
            .unwrap_or_else(|error| panic!("{error}"));
        let (newest, decision) = last(&mut voter);
        let changes = |finished: &Finished| match &finished.decision.leaves()[0].act {
            Act::Change(change) => change.motion.hash(),
            other => panic!("{other:?}"),
        };
        assert_eq!(newest, RecordVersion(1));
        let decision = decision.unwrap_or_else(|| panic!("a decision is finished"));
        if version == newest {
            let kept = kept.unwrap_or_else(|| panic!("a decision is finished"));
            assert_eq!(changes(&kept), wish.hash());
            assert_eq!(decision, kept, "it decided one place twice");
            assert!(
                !step
                    .outcomes
                    .iter()
                    .any(|outcome| matches!(outcome, Outcome::Decided { .. }))
            );
            back += 1;
        } else {
            assert_eq!(changes(&decision), motion("y").hash());
            gone += 1;
        }
    }
    assert!(back > 0 && gone > 0, "{back} back, {gone} gone");
}
