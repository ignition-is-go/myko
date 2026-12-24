//! What a message costs whoever takes it, against how many bytes it has.
//!
//! Each kind of message, and each kind of entry, is built in the shapes that
//! repeat most for a byte sent: a long name beside many signatures, many
//! packages, one field that names many entries. Some are valid. Most are
//! what one that lies sends. The allocator counts what the thread holds at
//! most and what it takes in all.

// One long list of shapes reads better than the same list in pieces.
#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::too_many_lines,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    collections::BTreeMap,
};

use myko_entry::{
    ActsBy, Authority, Cast, ChainHead, ChainId, Change, Content, Control, Decision, Declined,
    Delivery, Edit, EntryId, FieldEdit, FieldEdits, Finished, Following, FoundPrincipal, Incoming,
    Keypair, LatestVote, ListProposal, ListVersion, Majors, Member, Message, Millis, Motion,
    NodeId, NodeList, Payload, Promise, Promised, Proposal, Receipt, RecordId, RecordVersion,
    Removal, Removed, Root, Round, Seen, Sequence, SignedReads, Signer as _, Statement, Subject,
    Term, Vote, WallTime,
};
use myko_journal::Journal as _;
use myko_proof_slice::{EVERY_ROLE, Outcome, UNSEEN, Who, World, note};

/// The most bytes that a thread may hold for a byte it was sent.
const HELD: usize = 24;
/// The most bytes that a thread may take in all for a byte it was sent.
const TAKEN: usize = 40;
/// What a message costs that has almost no bytes.
const SMALL: usize = 64 * 1024;

struct Counting;

thread_local! {
    static HOLDS: Cell<usize> = const { Cell::new(0) };
    static MOST: Cell<usize> = const { Cell::new(0) };
    static ALL: Cell<usize> = const { Cell::new(0) };
}

fn takes(bytes: usize) {
    let holds = HOLDS.get().saturating_add(bytes);
    HOLDS.set(holds);
    MOST.set(MOST.get().max(holds));
    ALL.set(ALL.get().saturating_add(bytes));
}

fn gives(bytes: usize) {
    HOLDS.set(HOLDS.get().saturating_sub(bytes));
}

// SAFETY: every call is handed to `System` unchanged. The counters are cells of
// the thread that need no allocation and no destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        takes(layout.size());
        // SAFETY: with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        gives(layout.size());
        // SAFETY: with the caller's pointer and layout.
        unsafe { System.dealloc(at, layout) }
    }

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        // The old bytes and the new ones are there at once.
        takes(size);
        gives(layout.size());
        // SAFETY: with the caller's pointer and layout.
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// What `act` held at most beyond what was there before, and took in all.
fn cost<T>(act: impl FnOnce() -> T) -> (T, usize, usize) {
    let before = HOLDS.get();
    MOST.set(before);
    ALL.set(0);
    let done = act();
    (done, MOST.get().saturating_sub(before), ALL.get())
}

fn is_small(what: &str, sent: usize, held: usize, taken: usize) {
    println!(
        "{what}: {sent} bytes, holds {:.1} and takes {:.1} for each",
        ratio(held, sent),
        ratio(taken, sent)
    );
    assert!(
        held <= sent * HELD + SMALL,
        "{what} holds {held} for {sent}"
    );
    assert!(
        taken <= sent * TAKEN + 4 * SMALL,
        "{what} takes {taken} for {sent}"
    );
}

#[expect(clippy::cast_precision_loss, clippy::as_conversions)]
fn ratio(bytes: usize, of: usize) -> f64 {
    bytes as f64 / of as f64
}

fn sorted(mut ready: Vec<SignedReads>) -> Vec<SignedReads> {
    ready.sort_by_key(|stated| stated.voter);
    ready
}

/// Someone who is on no list.
fn stranger(number: usize) -> Keypair {
    let mut seed = [0; 32];
    seed[..8].copy_from_slice(&number.to_be_bytes());
    seed[31] = 1;
    Keypair::from_seed(&seed)
}

fn stranger_id(number: usize) -> NodeId {
    NodeId::of_first_key(&stranger(number).public())
}

fn entry_id(number: usize) -> EntryId {
    EntryId::parse(&format!("entry-blake3:{number:064x}")).unwrap_or_else(|error| panic!("{error}"))
}

fn chain_id(number: usize) -> ChainId {
    ChainId::parse(&format!("chain-blake3:{number:064x}")).unwrap_or_else(|error| panic!("{error}"))
}

fn fields(edits: Vec<FieldEdit>) -> Outcome<Edit> {
    Ok(Edit::Fields(FieldEdits::new(edits).ok_or("a field")?))
}

fn field(name: String, value: usize, seen: usize) -> FieldEdit {
    FieldEdit {
        field: name.into(),
        value: Some(Payload::new(vec![7; value])),
        seen: Seen::new((0..seen).map(entry_id).collect()),
    }
}

fn motion(subject: &str, edit: Edit) -> Motion {
    Motion {
        ty: note(),
        subject: Subject::Entity(subject.into()),
        edit,
        ready: Vec::new(),
    }
}

/// A level that names `packages`, each with a name of `length` bytes.
fn level(packages: usize, length: usize) -> Outcome<(Motion, Majors)> {
    let majors: BTreeMap<_, _> = (0..packages)
        .map(|number| {
            (
                format!("{number:016}{}", "p".repeat(length.saturating_sub(16))).into(),
                2,
            )
        })
        .collect();
    let majors = Majors::new(majors).ok_or("packages")?;
    let (ty, subject) = Control::levels();
    let edit = majors.edit().ok_or("packages")?;
    let motion = Motion {
        ty,
        subject,
        edit,
        ready: Vec::new(),
    };
    Ok((motion, majors))
}

/// A round of voter `a` on a record, for shapes that the voter `b` is sent.
struct Asked<'w> {
    w: &'w World,
    a: Who,
    term: Term,
}

impl Asked<'_> {
    fn new(w: &World, a: Who, record: RecordId) -> Outcome<Asked<'_>> {
        let round = Round {
            number: 1,
            proposer: w.mesh.node(a)?.id(),
        };
        Ok(Asked {
            w,
            a,
            term: Term {
                owner: w.owner,
                record,
                list: ListVersion::FIRST,
                round,
            },
        })
    }

    fn vote(&self, motion: &Motion, by: Who) -> Outcome<Vote> {
        let ballot = motion.ballot(
            self.w.owner,
            self.w.project,
            RecordVersion(1),
            ListVersion::FIRST,
        );
        let id = self.w.mesh.node(by)?.id();
        Ok(ballot.vote(&self.term.round, id, UNSEEN, &self.w.mesh.key(by)?))
    }

    fn proposal(&self, motion: Motion, promises: Vec<Promise>) -> Outcome<Message> {
        let vote = self.vote(&motion, self.a)?;
        Ok(Message::Propose(Box::new(Proposal {
            term: self.term.clone(),
            record: RecordVersion(1),
            motion,
            below: None,
            promises,
            vote,
        })))
    }

    fn promise(&self, by: Who) -> Outcome<Promise> {
        let id = self.w.mesh.node(by)?.id();
        Ok(self.term.promise(id, None, UNSEEN, &self.w.mesh.key(by)?))
    }
}

fn finished(motion: &Motion, votes: Vec<Vote>, round: Round) -> Finished {
    Finished {
        motion: motion.clone(),
        decision: Decision::new(RecordVersion(1), ListVersion::FIRST, round, votes),
    }
}

/// Hands `to` the bytes of `message`, and holds it to the bound.
fn hand(w: &mut World, from: Who, to: Who, what: &str, message: &Message) -> Outcome {
    let bytes = message.encode();
    let from = w.mesh.node(from)?.id();
    let kept: usize = w
        .mesh
        .node(to)?
        .journal()
        .notes()?
        .iter()
        .map(|note| note.value.len())
        .sum();
    let node = w.mesh.node_mut(to)?;
    let (step, held, taken) =
        cost(|| Message::decode(&bytes).map(|message| node.answer(from, message)));
    let _ = step??;
    is_small(what, bytes.len() + kept, held, taken);
    Ok(())
}

/// `size` is about how long each message is.
fn every_message(size: usize) -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let half = size / 2;
    let name = "n".repeat(half);
    // A signature in a list takes about 230 bytes, and an empty promise 240.
    let many = half / 240;
    let plain = motion(&name, fields(vec![field("f".into(), 1, 0)])?);
    let record = plain.record(w.project);
    let mut sent: Vec<(&str, Message)> = Vec::new();
    {
        let asked = Asked::new(&w, a, record)?;
        let term = asked.term.clone();
        let own = asked.promise(a)?;
        let of_strangers: Vec<_> = (0..many)
            .map(|number| Promise {
                voter: stranger_id(number),
                ..own
            })
            .collect();
        let votes: Vec<_> = of_strangers
            .iter()
            .map(|promise| Vote {
                voter: promise.voter,
                mark: promise.mark,
                signature: promise.signature,
            })
            .collect();
        sent.push(("prepare", Message::Prepare { term: term.clone() }));
        sent.push((
            "one promise again and again",
            asked.proposal(plain.clone(), vec![own; many])?,
        ));
        sent.push((
            "promises of strangers",
            asked.proposal(plain.clone(), of_strangers)?,
        ));
        let long = motion(
            "short",
            fields(vec![
                field("f".into(), half, 0),
                field("g".into(), 1, half / 90),
            ])?,
        );
        let with_ready = Motion {
            ready: sorted(
                (0..many)
                    .map(|number| {
                        let reads = Majors::new([("p".into(), 1)].into()).ok_or("a package")?;
                        Ok(SignedReads {
                            voter: stranger_id(number),
                            reads,
                            mark: UNSEEN,
                            signature: own.signature,
                        })
                    })
                    .collect::<Outcome<_>>()?,
            ),
            ..plain.clone()
        };
        sent.push((
            "statements beside a change that needs none",
            asked.proposal(with_ready, vec![own])?,
        ));
        let proof = finished(&plain, votes, term.round);
        sent.push((
            "a finished version with votes of strangers",
            Message::Declined {
                term: term.clone(),
                why: Declined::Finished(Box::new(proof)),
            },
        ));
        let latest = LatestVote {
            record: RecordVersion(1),
            list: ListVersion::FIRST,
            round: term.round,
            change: long.hash(),
        };
        sent.push((
            "a promise that shows a long change",
            Message::Promised {
                term: term.clone(),
                promised: Box::new(Promised {
                    promise: term.promise(own.voter, Some(latest), UNSEEN, &w.mesh.key(a)?),
                    motion: Some(long.clone()),
                    finished: None,
                }),
            },
        ));
        sent.push((
            "a vote",
            Message::Voted {
                term,
                vote: asked.vote(&plain, a)?,
            },
        ));
        // Valid, and decided on.
        sent.push((
            "a proposal that is signed",
            asked.proposal(plain, vec![own, asked.promise(c)?])?,
        ));
        let long_asked = Asked::new(&w, a, long.record(w.project))?;
        let promises = vec![long_asked.promise(a)?, long_asked.promise(c)?];
        sent.push((
            "a long proposal that is signed",
            long_asked.proposal(long, promises)?,
        ));
    }
    for (packages, length) in [(1, size), (size / 40, 16)] {
        let (motion, majors) = level(packages, length)?;
        let asked = Asked::new(&w, a, motion.record(w.project))?;
        let term = asked.term.clone();
        let sign = |who: Who| -> Outcome<SignedReads> {
            let id = w.mesh.node(who)?.id();
            Ok(SignedReads::sign(
                &Following::below(w.owner, w.project, RecordVersion(1)),
                id,
                majors.clone(),
                UNSEEN,
                &w.mesh.key(who)?,
            ))
        };
        let ready = sorted(vec![sign(a)?, sign(c)?]);
        let promises = vec![asked.promise(a)?, asked.promise(c)?];
        let stated = ready.first().cloned();
        let whole = Motion {
            ready: ready.clone(),
            ..motion.clone()
        };
        let votes = vec![asked.vote(&whole, a)?, asked.vote(&whole, c)?];
        let below = finished(&whole, votes, term.round);
        sent.push((
            "a level with its statements",
            asked.proposal(Motion { ready, ..motion }, promises)?,
        ));
        sent.push((
            "what a voter reads",
            Message::Reads {
                term: term.clone(),
                stated,
            },
        ));
        for below in [None, Some(Box::new(below))] {
            sent.push((
                "a question of what it reads",
                Message::AskReads {
                    term: term.clone(),
                    packages: majors.get().keys().cloned().collect(),
                    below,
                },
            ));
        }
    }
    for (what, message) in &sent {
        hand(&mut w, a, b, what, message)?;
    }
    Ok(())
}

#[test]
fn a_message_costs_a_small_multiple_of_its_bytes() -> Outcome {
    for size in [1 << 12, 1 << 16, 1 << 20] {
        every_message(size)?;
    }
    Ok(())
}

/// A voter that keeps a long change is asked for one promise after another.
/// Each costs the bytes of the question and of the answer, which shows the
/// change, and stores a few bytes. A question that gets no promise costs its
/// own bytes.
#[test]
fn a_small_question_costs_what_its_answer_carries() -> Outcome {
    for (value, seen) in [(1 << 21, 0), (1, (1 << 21) / 90)] {
        let (mut w, [a, b, c]) = World::trio()?;
        let long = motion("note", fields(vec![field("f".into(), value, seen)])?);
        let asked = Asked::new(&w, a, long.record(w.project))?;
        let mut term = asked.term.clone();
        let promises = vec![asked.promise(a)?, asked.promise(c)?];
        let proposal = asked.proposal(long, promises)?;
        let a_id = w.mesh.node(a)?.id();
        let voted = w.mesh.node_mut(b)?.answer(a_id, proposal)?;
        assert!(matches!(voted.send[..], [(_, Message::Voted { .. })]));
        let kept = |w: &World| -> Outcome<Vec<myko_journal::Note>> {
            let mut notes = w.mesh.node(b)?.journal().notes()?;
            notes.retain(|note| note.value.len() > 1 << 20);
            Ok(notes)
        };
        let before = kept(&w)?;
        assert_eq!(before.len(), 1);
        for number in 2..5 {
            term.round.number = number;
            let bytes = Message::Prepare { term: term.clone() }.encode();
            for is_new in [true, false] {
                let node = w.mesh.node_mut(b)?;
                let (step, held, taken) =
                    cost(|| Message::decode(&bytes).map(|message| node.answer(a_id, message)));
                let step = step??;
                let [(_, answer)] = step.send.as_slice() else {
                    return Err("one answer".into());
                };
                assert_eq!(matches!(answer, Message::Promised { .. }), is_new);
                let carries = answer.encode().len();
                println!(
                    "{} bytes, answer {carries}, holds {held}, takes {taken}",
                    bytes.len()
                );
                assert_eq!(carries > 1 << 20, is_new);
                assert!(held <= bytes.len() + carries + SMALL, "holds {held}");
                assert!(taken <= bytes.len() + carries + 2 * SMALL, "takes {taken}");
            }
        }
        assert_eq!(kept(&w)?, before);
        // It stands after a restart: the round, and the change it signed.
        w.mesh.restart(b)?;
        term.round.number = 6;
        let step = w
            .mesh
            .node_mut(b)?
            .answer(a_id, Message::Prepare { term })?;
        let [
            (
                _,
                Message::Declined {
                    why: Declined::At(Some(own)),
                    ..
                },
            ),
        ] = step.send.as_slice()
        else {
            return Err(format!("it says its own round: {step:?}").into());
        };
        assert_eq!(own.number, 4);
    }
    Ok(())
}

/// The messages of a whole decision, of a note with a long value and of a
/// level with many packages. The proposer is held to the bound as well.
#[test]
fn a_decision_costs_a_small_multiple_of_its_messages() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let long = motion("note", fields(vec![field("f".into(), 1 << 20, 0)])?);
    for version in 1..=3 {
        let project = w.project;
        let step = w
            .mesh
            .node_mut(a)?
            .decide(project, long.clone(), RecordVersion(version))?;
        let mut wire: Vec<_> = step
            .send
            .into_iter()
            .map(|(to, one)| (a, to, one))
            .collect();
        while let Some((from, to, message)) = wire.pop() {
            let to = [a, b, c]
                .into_iter()
                .find(|who| w.mesh.node(*who).is_ok_and(|node| node.id() == to))
                .ok_or("a stranger")?;
            let sender = w.mesh.node(from)?.id();
            let bytes = message.encode();
            // What a node keeps, and what it proposes, is about one change
            // and the one below it, each in a note and in an entry.
            let sent = bytes.len() + (4 << 20);
            let node = w.mesh.node_mut(to)?;
            let (step, held, taken) =
                cost(|| Message::decode(&bytes).map(|message| node.answer(sender, message)));
            is_small("a step of a decision", sent, held, taken);
            wire.extend(step??.send.into_iter().map(|(next, one)| (to, next, one)));
        }
        assert_eq!(
            w.mesh
                .node(a)?
                .newest(&long.record(project))?
                .map(|one| one.version()),
            Some(RecordVersion(version))
        );
    }
    Ok(())
}

fn change(w: &World, by: Who, motion: Motion, authority: Authority) -> Outcome<Content> {
    let draft = myko_node::Draft {
        ty: motion.ty,
        subject: motion.subject,
        edit: motion.edit,
        authority,
    };
    let change: Change = w.mesh.change(by, w.owner, draft)?;
    assert_eq!(change.by, ActsBy::Designation(ListVersion::FIRST));
    Ok(Content::Change(Box::new(change)))
}

fn every_entry(size: usize) -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let half = size / 2;
    let many = half / 240;
    let long = "n".repeat(half);
    let signature = Asked::new(
        &w,
        a,
        motion("x", Edit::Remove(Seen::default())).record(w.project),
    )?
    .promise(a)?
    .signature;
    let votes = |count: usize| -> Vec<Vote> {
        (0..count)
            .map(|number| Vote {
                voter: stranger_id(number),
                mark: UNSEEN,
                signature,
            })
            .collect()
    };
    let round = Round {
        number: 1,
        proposer: w.mesh.node(a)?.id(),
    };
    let decision = |votes| Decision::new(RecordVersion(1), ListVersion::FIRST, round, votes);
    let short = || fields(vec![field("f".into(), 1, 0)]);
    let head = |number| ChainHead {
        chain: chain_id(number),
        number: Sequence::FIRST,
        entry: entry_id(number),
    };
    let heads = |count: usize| (0..count).map(head).collect::<Vec<_>>();
    let members = |count: usize| -> Outcome<NodeList> {
        let members = (0..count)
            .map(|number| Member {
                node: stranger_id(number),
                key: stranger(number).public(),
                roles: EVERY_ROLE,
            })
            .collect();
        Ok(NodeList::new(members)?)
    };
    let (raise, majors) = level(half / 40, 16)?;
    let ready = sorted(
        (0..4)
            .map(|number| SignedReads {
                voter: stranger_id(number),
                reads: majors.clone(),
                mark: UNSEEN,
                signature,
            })
            .collect(),
    );
    let proposal = ListProposal {
        owner: w.owner,
        from: ListVersion::FIRST,
        nodes: members(many)?,
    };
    let cast = Cast {
        ty: note(),
        subject: Subject::Entity(long.as_str().into()),
        record: RecordVersion(1),
        change: motion("x", short()?).hash(),
    };
    let outgoing: Vec<_> = (0..many.min(64))
        .map(|number| {
            let casts = if number == 0 {
                vec![cast.clone()]
            } else {
                vec![]
            };
            proposal.outgoing(stranger_id(number), casts, &stranger(number))
        })
        .collect();
    let list_change = proposal.signed(
        outgoing,
        votes(many)
            .into_iter()
            .map(
                |Vote {
                     voter, signature, ..
                 }| Incoming { voter, signature },
            )
            .collect(),
    );
    let relaxed = |motion| change(&w, a, motion, Authority::Relaxed);
    let contents = [
        (
            "one long field that names many entries",
            relaxed(motion(
                "one",
                fields(vec![field(long.clone(), 1, half / 90)])?,
            ))?,
        ),
        (
            "many fields",
            relaxed(motion(
                &long,
                fields(
                    (0..half / 60)
                        .map(|number| field(number.to_string(), 1, 0))
                        .collect(),
                )?,
            ))?,
        ),
        (
            "a removal that names many",
            relaxed(motion(
                &long,
                Edit::Remove(Seen::new((0..half / 90).map(entry_id).collect())),
            ))?,
        ),
        (
            "a long name with votes of strangers",
            change(
                &w,
                a,
                motion(&long, short()?),
                Authority::Strict(decision(votes(many))),
            )?,
        ),
        (
            "a level with statements of strangers",
            change(
                &w,
                a,
                raise,
                Authority::Level {
                    decision: decision(votes(2)),
                    ready,
                },
            )?,
        ),
        (
            "a founding",
            Content::FoundPrincipal(FoundPrincipal {
                nodes: members(many)?,
                recovery: Vec::new(),
                undo_window: Millis(0),
            }),
        ),
        ("a change of the list", Content::ChangeNodes(list_change)),
        (
            "a receipt",
            Content::Receipt(
                Receipt::new(
                    w.owner,
                    ListVersion::FIRST,
                    w.mesh.node(a)?.id(),
                    heads(size / 180),
                    WallTime(1),
                )
                .ok_or("a receipt")?,
            ),
        ),
        (
            "a removal of a statement",
            Content::Statement(Box::new(Statement::Removal(
                Removal::new(Removed::Statement(entry_id(1)), heads(size / 180))
                    .ok_or("a removal")?,
            ))),
        ),
    ];
    let root: Root = w.project;
    for (what, content) in contents {
        let entry = w.mesh.forge_content(a, root, &content)?;
        let bytes = Delivery::Full(entry).encode();
        let node = w.mesh.node_mut(b)?;
        let (verdict, most, taken) = cost(|| node.receive(&bytes));
        println!("{:.90}", format!("{:?}", verdict?));
        is_small(what, bytes.len(), most, taken);
    }
    Ok(())
}

#[test]
fn an_entry_costs_a_small_multiple_of_its_bytes() -> Outcome {
    for size in [1 << 12, 1 << 16, 1 << 20] {
        every_entry(size)?;
    }
    Ok(())
}

/// A change of the list is checked by the list before it, in the entry crate
/// alone so far.
#[test]
fn a_change_of_the_list_is_checked_at_the_cost_of_its_bytes() -> Outcome {
    for (signers, name) in [(3, 1 << 20), (200, 1 << 16)] {
        let members = |from: usize| -> Outcome<NodeList> {
            let members = (from..from + signers)
                .map(|number| Member {
                    node: stranger_id(number),
                    key: stranger(number).public(),
                    roles: EVERY_ROLE,
                })
                .collect();
            Ok(NodeList::new(members)?)
        };
        let (old, new) = (members(0)?, members(1_000)?);
        let proposal = ListProposal {
            owner: World::trio()?.0.owner,
            from: ListVersion::FIRST,
            nodes: new,
        };
        let cast = Cast {
            ty: note(),
            subject: Subject::Entity("n".repeat(name).as_str().into()),
            record: RecordVersion(1),
            change: motion("x", Edit::Remove(Seen::default())).hash(),
        };
        let outgoing: Vec<_> = (0..signers)
            .map(|number| {
                let casts = if number == 0 {
                    vec![cast.clone()]
                } else {
                    vec![]
                };
                proposal.outgoing(stranger_id(number), casts, &stranger(number))
            })
            .collect();
        let incoming: Vec<_> = (1_000..1_000 + signers)
            .map(|number| proposal.incoming(stranger_id(number), &outgoing, &stranger(number)))
            .collect();
        let whole = proposal.signed(outgoing, incoming);
        let sent = name + signers * 600;
        let (verified, held, taken) = cost(|| whole.verify(&old));
        verified?;
        is_small("a change of the list, checked", sent, held, taken);
    }
    Ok(())
}
