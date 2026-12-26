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
    Acceptance, Act, ActsBy, Admission, Authority, Beside, ChainHead, ChainId, Change, Content,
    Control, Decided, Decision, DecisionId, Delivery, Edit, EntryId, FieldEdit, FieldEdits,
    Finished, Following, FoundPrincipal, Kept, Keypair, Leaf, ListChange, Majors, Member, Message,
    Motion, NodeId, NodeList, Payload, Promise, Proof, Proposal, Receipt, ReceiptStatement,
    RecordChange, RecordVersion, Removal, Removed, Root, Round, Said, Salt, Seen, Sequence,
    SignedReads, Signer as _, StatedReceipts, Statement, Strict, Subject, Term, Vote, WallTime,
    Wants,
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

/// A round of voter `a` for the first place, for shapes that the voter `b` is
/// sent.
struct Asked<'w> {
    w: &'w World,
    a: Who,
    term: Term,
}

impl Asked<'_> {
    fn new(w: &World, a: Who) -> Outcome<Asked<'_>> {
        let round = Round {
            number: 1,
            proposer: w.mesh.node(a)?.id(),
        };
        let list = DecisionId::founding(&w.owner);
        let term = Term {
            owner: w.owner,
            list,
            round,
        };
        Ok(Asked { w, a, term })
    }

    /// The first place with each of `motions` as a first version.
    fn decision(&self, motions: Vec<Motion>) -> Outcome<Decision> {
        let last = self.term.list;
        let leaves = motions
            .into_iter()
            .map(|motion| Leaf {
                root: self.w.project,
                last_in_root: last,
                act: Act::Change(Box::new(RecordChange {
                    last,
                    version: RecordVersion(1),
                    motion,
                })),
            })
            .collect();
        Ok(
            Decision::new(self.w.owner, self.term.list, last, Salt([1; 32]), leaves)
                .ok_or("other changes")?,
        )
    }

    fn vote(&self, decision: &Decision, by: Who) -> Outcome<Vote> {
        let id = self.w.mesh.node(by)?.id();
        let ballot = self.term.ballot(decision.id());
        Ok(ballot.vote(id, UNSEEN, &self.w.mesh.key(by)?))
    }

    fn proposal(&self, decision: Decision, promises: Vec<Promise>) -> Outcome<Message> {
        let vote = self.vote(&decision, self.a)?;
        Ok(Message::Propose(Box::new(Proposal {
            term: self.term,
            decision,
            promises,
            vote,
        })))
    }

    fn promise(&self, by: Who) -> Outcome<Promise> {
        let id = self.w.mesh.node(by)?.id();
        let key = self.w.mesh.key(by)?;
        Ok(self.term.promise(id, self.term.list, None, UNSEEN, &key))
    }

    fn finished(&self, decision: Decision, votes: Vec<Vote>) -> Finished {
        Finished {
            decision,
            proof: Proof::new(self.term.round, votes),
        }
    }
}

/// The entry form of a decision of one change.
fn strict(decision: &Decision, proof: &Proof) -> Outcome<Strict> {
    let (leaf, backing) = decision.shown(proof).pop().ok_or("one change")?;
    let Act::Change(change) = leaf.act else {
        return Err("a change".into());
    };
    Ok(Strict {
        last_in_root: leaf.last_in_root,
        last: change.last,
        version: change.version,
        backing,
    })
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
    let mut sent: Vec<(&str, Message)> = Vec::new();
    {
        let asked = Asked::new(&w, a)?;
        let term = asked.term;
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
        let one = asked.decision(vec![plain.clone()])?;
        let prepare = Message::Prepare {
            term,
            finished: term.list,
        };
        sent.push(("prepare", prepare));
        sent.push((
            "one promise again and again",
            asked.proposal(one.clone(), vec![own; many])?,
        ));
        sent.push((
            "promises of strangers",
            asked.proposal(one.clone(), of_strangers)?,
        ));
        let long = motion(
            "short",
            fields(vec![
                field("f".into(), half, 0),
                field("g".into(), 1, half / 90),
            ])?,
        );
        let ready = (0..many)
            .map(|number| {
                let reads = Majors::new([("p".into(), 1)].into()).ok_or("a package")?;
                Ok(SignedReads {
                    voter: stranger_id(number),
                    reads,
                    mark: UNSEEN.into(),
                    signature: own.signature,
                }
                .sealed())
            })
            .collect::<Outcome<_>>()?;
        let with_ready = Motion {
            ready: sorted(ready),
            ..plain
        };
        sent.push((
            "statements beside a change that needs none",
            asked.proposal(asked.decision(vec![with_ready])?, vec![own])?,
        ));
        let told = |above| Message::Decisions {
            owner: term.owner,
            above,
            more: false,
        };
        let forged = asked.finished(one.clone(), votes);
        sent.push((
            "a finished decision with votes of strangers",
            told(vec![forged]),
        ));
        let empty = asked.finished(asked.decision(Vec::new())?, vec![asked.vote(&one, a)?]);
        sent.push((
            "one empty decision again and again",
            told(vec![empty; size / 600]),
        ));
        let long = asked.decision(vec![long])?;
        let kept = Kept {
            round: term.round,
            decision: long.id(),
        };
        sent.push((
            "a promise that shows a long change",
            Message::Promised {
                term,
                promise: term.promise(own.voter, term.list, Some(kept), UNSEEN, &w.mesh.key(a)?),
                kept: Some(Box::new(long.clone())),
            },
        ));
        sent.push((
            "a vote",
            Message::Voted {
                term,
                decision: one.id(),
                vote: asked.vote(&one, a)?,
            },
        ));
        let small = (0..half / 400)
            .map(|number| {
                let edit = fields(vec![field("f".into(), 1, 0)])?;
                Ok(motion(&format!("n{number}"), edit))
            })
            .collect::<Outcome<Vec<_>>>()?;
        let promises = vec![own, asked.promise(c)?];
        sent.push((
            "many small changes in one decision",
            asked.proposal(asked.decision(small)?, promises.clone())?,
        ));
        // Valid, and decided on.
        sent.push((
            "a proposal that is signed",
            asked.proposal(one, promises.clone())?,
        ));
        sent.push((
            "a long proposal that is signed",
            asked.proposal(long, promises)?,
        ));
        let parts: Vec<_> = (0..4)
            .map(|number| {
                let heads = (0..half / 720).map(|at| head(number * size + at)).collect();
                StatedReceipts::new(Salt([1; 32]), w.project, None, heads)
            })
            .collect();
        let id = w.mesh.node(a)?.id();
        let key = w.mesh.key(a)?;
        let statement = ReceiptStatement::sign(term.owner, term.list, id, &parts, UNSEEN, &key);
        sent.push((
            "many heads that nobody asked for",
            Message::Stated {
                owner: term.owner,
                finished: term.list,
                admission: Admission {
                    since: WallTime(1),
                    id: [7; 16],
                },
                said: Said {
                    receipts: Some((statement, parts)),
                    ..Said::default()
                },
            },
        ));
        sent.push((
            "a question of a list of strangers",
            Message::Ask {
                owner: term.owner,
                finished: term.list,
                wants: Wants {
                    accepts: Some(strangers(0, many)?),
                    ..Wants::default()
                },
            },
        ));
    }
    for (packages, length) in [(1, size), (size / 40, 16)] {
        let (motion, majors) = level(packages, length)?;
        let asked = Asked::new(&w, a)?;
        let term = asked.term;
        let sign = |who: Who| -> Outcome<SignedReads> {
            let id = w.mesh.node(who)?.id();
            let following = Following {
                owner: w.owner,
                root: w.project,
                last: term.list,
            };
            let key = w.mesh.key(who)?;
            Ok(SignedReads::sign(
                &following,
                id,
                majors.clone(),
                UNSEEN,
                &key,
            ))
        };
        let stated = sign(a)?;
        let ready = sorted(vec![stated.clone().sealed(), sign(c)?.sealed()]);
        let promises = vec![asked.promise(a)?, asked.promise(c)?];
        let whole = asked.decision(vec![Motion { ready, ..motion }])?;
        sent.push((
            "a level with its statements",
            asked.proposal(whole, promises)?,
        ));
        sent.push((
            "what a voter reads",
            Message::Stated {
                owner: term.owner,
                finished: term.list,
                admission: Admission {
                    since: WallTime(1),
                    id: [7; 16],
                },
                said: Said {
                    reads: vec![(w.project, stated)],
                    ..Said::default()
                },
            },
        ));
        let packages = majors.get().keys().cloned().collect();
        sent.push((
            "a question of what it reads",
            Message::Ask {
                owner: term.owner,
                finished: term.list,
                wants: Wants {
                    reads: [(w.project, packages)].into(),
                    ..Wants::default()
                },
            },
        ));
    }
    for (what, message) in &sent {
        hand(&mut w, a, b, what, message)?;
    }
    Ok(())
}

/// A list of `count` voters that nobody knows, from `first` on.
fn strangers(first: usize, count: usize) -> Outcome<NodeList> {
    let members = (first..first + count)
        .map(|number| Member {
            node: stranger_id(number),
            key: stranger(number).public(),
            roles: EVERY_ROLE,
            admission: Admission {
                since: WallTime(1),
                id: [0; 16],
            },
        })
        .collect();
    Ok(NodeList::new(members)?)
}

fn head(number: usize) -> ChainHead {
    ChainHead {
        chain: chain_id(number),
        number: Sequence::FIRST,
        entry: entry_id(number),
    }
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
        let asked = Asked::new(&w, a)?;
        let mut term = asked.term;
        let promises = vec![asked.promise(a)?, asked.promise(c)?];
        let proposal = asked.proposal(asked.decision(vec![long])?, promises)?;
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
            let bytes = Message::Prepare {
                term,
                finished: term.list,
            }
            .encode();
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
        let step = w.mesh.node_mut(b)?.answer(
            a_id,
            Message::Prepare {
                term,
                finished: term.list,
            },
        )?;
        let [(_, Message::Outranked { own: Some(own), .. })] = step.send.as_slice() else {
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
                .node_mut(a)?
                .last_change(&long.record(project))?
                .version,
            RecordVersion(version)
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
    assert_eq!(
        change.by,
        ActsBy::Designation(DecisionId::founding(&w.owner))
    );
    Ok(Content::Change(Box::new(change)))
}

fn every_entry(size: usize) -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let half = size / 2;
    let many = half / 240;
    let long = "n".repeat(half);
    let asked = Asked::new(&w, a)?;
    let signature = asked.promise(a)?.signature;
    let votes = |count: usize| -> Vec<Vote> {
        (0..count)
            .map(|number| Vote {
                voter: stranger_id(number),
                mark: UNSEEN.into(),
                signature,
            })
            .collect()
    };
    let founding = asked.term.list;
    let proof = |count| Proof::new(asked.term.round, votes(count));
    let short = || fields(vec![field("f".into(), 1, 0)]);
    let heads = |count: usize| (0..count).map(head).collect::<Vec<_>>();
    let (raise, majors) = level(half / 40, 16)?;
    let ready = sorted(
        (0..4)
            .map(|number| SignedReads {
                voter: stranger_id(number),
                reads: majors.clone(),
                mark: UNSEEN.into(),
                signature,
            })
            .map(SignedReads::sealed)
            .collect(),
    );
    // A decision that changes the list to strangers, with their acceptances
    // and with what as many state of their receipts.
    let nodes = strangers(0, many)?;
    let some = many.min(64);
    let acceptances = (0..some)
        .map(|number| {
            let member = nodes.member(&stranger_id(number)).ok_or("a member")?;
            let key = stranger(number);
            Ok(Acceptance::sign(
                w.owner, founding, &nodes, member, UNSEEN, &key,
            ))
        })
        .collect::<Outcome<Vec<_>>>()?;
    let mut stated = Vec::new();
    let mut statements = Vec::new();
    for number in 0..some {
        let parts = vec![StatedReceipts::new(
            Salt([1; 32]),
            Root::Principal(w.owner),
            None,
            (0..half / 180 / some.max(1)).map(head).collect(),
        )];
        let id = stranger_id(number);
        let key = stranger(number);
        statements.push(ReceiptStatement::sign(
            w.owner, founding, id, &parts, UNSEEN, &key,
        ));
        stated.extend(parts.into_iter().map(|part| (id, part)));
    }
    let of_the_list = Decision::new(
        w.owner,
        founding,
        founding,
        Salt([1; 32]),
        [
            Act::List(Box::new(ListChange::new(nodes, acceptances, statements))),
            Act::Beside(Beside::new(stated)),
        ]
        .into_iter()
        .map(|act| Leaf {
            root: Root::Principal(w.owner),
            last_in_root: founding,
            act,
        })
        .collect(),
    )
    .ok_or("two changes")?;
    let mut parts = of_the_list
        .shown(&proof(many))
        .into_iter()
        .map(|(leaf, backing)| {
            Content::Decided(Box::new(Decided {
                owner: w.owner,
                leaf,
                backing,
            }))
        });
    let (one_part, other_part) = (parts.next().ok_or("two")?, parts.next().ok_or("two")?);
    let long_strict = strict(
        &asked.decision(vec![motion(&long, short()?)])?,
        &proof(many),
    )?;
    let raised = Motion {
        ready: ready.clone(),
        ..raise.clone()
    };
    let raise_strict = strict(&asked.decision(vec![raised])?, &proof(2))?;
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
                Authority::Strict(Box::new(long_strict)),
            )?,
        ),
        (
            "a level with statements of strangers",
            change(
                &w,
                a,
                raise,
                Authority::Level {
                    decision: Box::new(raise_strict),
                    ready,
                },
            )?,
        ),
        (
            "a founding",
            Content::FoundPrincipal(FoundPrincipal {
                nodes: strangers(0, many)?,
            }),
        ),
        ("one part of a change of the list", one_part),
        ("the other part", other_part),
        (
            "a receipt",
            Content::Receipt(
                Receipt::new(
                    w.owner,
                    founding,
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
    for (what, content) in contents {
        let root: Root = match &content {
            Content::Decided(_) => Root::Principal(w.owner),
            _ => w.project,
        };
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

/// A decision that changes the list is checked by the list before it, with
/// every acceptance and every statement of receipts.
#[test]
fn a_change_of_the_list_is_checked_at_the_cost_of_its_bytes() -> Outcome {
    for (signers, heads) in [(3, (1 << 20) / 180), (200, 40)] {
        let (old, new) = (strangers(0, signers)?, strangers(1_000, signers)?);
        let owner = World::trio()?.0.owner;
        let founding = DecisionId::founding(&owner);
        let acceptances = (1_000..1_000 + signers)
            .map(|number| {
                let member = new.member(&stranger_id(number)).ok_or("a member")?;
                let key = stranger(number);
                Ok(Acceptance::sign(
                    owner, founding, &new, member, UNSEEN, &key,
                ))
            })
            .collect::<Outcome<Vec<_>>>()?;
        let (mut statements, mut stated) = (Vec::new(), Vec::new());
        for number in 0..signers {
            let heads = (0..heads).map(head).collect();
            let root = Root::Principal(owner);
            let parts = vec![StatedReceipts::new(Salt([1; 32]), root, None, heads)];
            let (id, key) = (stranger_id(number), stranger(number));
            statements.push(ReceiptStatement::sign(
                owner, founding, id, &parts, UNSEEN, &key,
            ));
            stated.extend(parts.into_iter().map(|part| (id, part)));
        }
        let whole = ListChange::new(new, acceptances, statements);
        let beside = Beside::new(stated);
        let sent = signers * (heads * 180 + 600);
        let (verified, held, taken) = cost(|| {
            let beside = [(Root::Principal(owner), &beside)];
            whole.verify(owner, founding, founding, &old, beside)
        });
        verified?;
        is_small("a change of the list, checked", sent, held, taken);
    }
    Ok(())
}
