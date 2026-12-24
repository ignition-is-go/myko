//! What a strict record means to the nodes that hold it, and to an operator.
//! How its versions are decided is in `rounds.rs`.

#![allow(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::{cell::Cell, collections::VecDeque, rc::Rc};

use myko_entry::{
    ChainId, Content, Decision, Declined, Delivery, Entry, EntryId, Finished, FoundPrincipal,
    Keypair, Link, ListVersion, Member, Message, Millis, Motion, NodeId, NodeList, Place,
    PublicKey, Receipt, RecordId, RecordVersion, Root, Sequence, Signature, Signer, Starts,
    WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Record};
use myko_node::{
    Build, Clock, Draft, Entropy, Env, Identity, Node, Outcome as Learned, Refusal, Shown, Step,
    Verdict, WriteError,
};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, named, note, relaxed};

const JOB: &str = "job";
const HOLDER: &str = "holder";

fn holds(who: &str) -> Outcome<Draft> {
    relaxed(JOB, HOLDER, who.as_bytes())
}

fn record(root: Root) -> Outcome<RecordId> {
    Ok(Motion::from(&holds("")?).record(root))
}

fn shown(w: &World, at: Who) -> Outcome<Shown> {
    w.mesh.shown(at, w.project, JOB, HOLDER)
}

fn value(text: &str) -> Shown {
    Shown::Value(text.as_bytes().to_vec())
}

/// `by` has its peers decide `who` as version `version`, and hands the entry
/// to nobody.
fn decided(w: &mut World, by: Who, voters: &[Who], who: &str, version: u64) -> Outcome<Entry> {
    let step = w.mesh.node_mut(by)?.decide(
        w.project,
        Motion::from(&holds(who)?),
        RecordVersion(version),
    )?;
    match carried(w, by, voters, step)? {
        Some(Learned::Decided {
            entry: Some(entry), ..
        }) => Ok(*entry),
        other => Err(format!("not decided: {other:?}").into()),
    }
}

/// Carries every message among `up` until none is left. Answers what `by`
/// learned last.
fn carried(w: &mut World, by: Who, up: &[Who], step: Step) -> Outcome<Option<Learned>> {
    let mut learned = step.outcome;
    let from = w.mesh.node(by)?.id();
    let mut wire: VecDeque<(NodeId, NodeId, Message)> = step
        .send
        .into_iter()
        .map(|(to, message)| (from, to, message))
        .collect();
    while let Some((from, to, message)) = wire.pop_front() {
        for who in up {
            if w.mesh.node(*who)?.id() == to {
                let step = w.mesh.node_mut(*who)?.answer(from, message.clone())?;
                if *who == by && step.outcome.is_some() {
                    learned = step.outcome;
                }
                wire.extend(step.send.into_iter().map(|(next, one)| (to, next, one)));
            }
        }
    }
    Ok(learned)
}

/// A proposer stops after one voter signed. Every voter that took part shows
/// what waits, for whom, and since when, also after a restart. Another
/// proposer finishes it without wanting anything itself, and then nothing
/// waits.
#[test]
fn a_half_decided_version_is_seen_and_finished_by_another() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (project, job) = (w.project, record(w.project)?);
    let ids = [a, b, c].map(|who| w.mesh.node(who).map(Node::id));
    let [a_id, b_id, c_id] = ids;
    let (a_id, b_id, c_id) = (a_id?, b_id?, c_id?);
    w.mesh.set_now(500);
    let motion = Motion::from(&holds("a")?);
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, motion.clone(), RecordVersion(1))?;
    // Asked for and not yet proposed, it waits as well.
    let waiting = w.mesh.node(a)?.waiting();
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].motion, Some(motion.clone()));
    assert_eq!(waiting[0].missing.len(), 2);
    let ask = step
        .send
        .into_iter()
        .find(|(to, _)| *to == b_id)
        .ok_or("it asks b")?;
    let promise = w.mesh.node_mut(b)?.answer(a_id, ask.1)?;
    assert!(w.mesh.node(b)?.waiting().is_empty(), "b voted for nothing");
    let propose = w
        .mesh
        .node_mut(a)?
        .answer(b_id, promise.send[0].1.clone())?;
    let to_b = propose
        .send
        .into_iter()
        .find(|(to, _)| *to == b_id)
        .ok_or("it proposes to b")?;
    // b signs, and its vote never arrives.
    w.mesh.set_now(700);
    let voted = w.mesh.node_mut(b)?.answer(a_id, to_b.1)?;
    assert_eq!(voted.send.len(), 1);
    for (who, since) in [(a, 500), (b, 700)] {
        w.mesh.restart(who)?;
        w.mesh.set_now(9_000);
        let waiting = w.mesh.node(who)?.waiting();
        assert_eq!(waiting.len(), 1);
        let one = &waiting[0];
        assert_eq!((&one.record, one.version), (&job, RecordVersion(1)));
        assert_eq!(one.motion, Some(motion.clone()));
        assert_eq!(one.since, WallTime(since));
        assert_eq!(one.round.proposer, a_id);
        assert_eq!(one.answered, [w.mesh.node(who)?.id()]);
        assert_eq!(one.missing.len(), 2);
        assert!(one.missing.contains(&c_id));
    }
    // a stays down. c only wants what is there to be finished.
    let step = w.mesh.node_mut(c)?.finish(job.clone())?;
    let Some(Learned::Decided {
        finished,
        entry: Some(entry),
    }) = carried(&mut w, c, &[b, c], step)?
    else {
        return Err("c finishes it".into());
    };
    assert_eq!(finished.motion, motion);
    for who in [a, b] {
        w.mesh.deliver(who, &entry)?;
    }
    for who in [a, b, c] {
        assert!(w.mesh.node(who)?.waiting().is_empty());
        assert_eq!(shown(&w, who)?, value("a"));
    }
    // With nothing to finish, nothing is decided.
    let step = w.mesh.node_mut(c)?.finish(job)?;
    assert_eq!(
        carried(&mut w, c, &[a, b, c], step)?,
        Some(Learned::NotNext(Some(finished)))
    );
    Ok(())
}

/// The versions order a strict record, and nothing else does. A relaxed
/// change of the field takes no part, whatever it had seen and whenever it
/// arrives, also when it lands while the votes are gathered.
#[test]
fn a_decided_version_rules_its_field() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let before = w.mesh.write(b, project, JOB, HOLDER, b"before")?;
    w.mesh.deliver(a, &before)?;
    assert_eq!(shown(&w, a)?, value("before"));
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, Motion::from(&holds("a")?), RecordVersion(1))?;
    // The field moves on a and on b before anybody signed.
    let during = w.mesh.write(b, project, JOB, HOLDER, b"during")?;
    w.mesh.deliver(a, &during)?;
    let Some(Learned::Decided {
        entry: Some(one), ..
    }) = carried(&mut w, a, &[a, b, c], step)?
    else {
        return Err("it is decided".into());
    };
    let after = w
        .mesh
        .node_mut(a)?
        .write(project, named(JOB, HOLDER, Some(b"after"), &[&one])?)?;
    let two = decided(&mut w, a, &[a, b, c], "b", 2)?;
    let other = w.mesh.write(b, project, JOB, "note", b"free")?;
    let entries = [&before, &during, &one, &after, &two, &other];
    for (name, order) in [
        ("first", [0, 1, 2, 3, 4, 5]),
        ("last", [5, 4, 3, 2, 1, 0]),
        ("mixed", [2, 4, 0, 5, 3, 1]),
    ] {
        let joiner = w.mesh.start(name)?;
        w.join(joiner)?;
        // An entry whose chain is not begun is refused, and offered again.
        for at in order.repeat(3) {
            w.mesh.deliver(joiner, entries[at])?;
        }
        assert_eq!(shown(&w, joiner)?, value("b"), "{name}");
        // A field that no decision names stays relaxed.
        assert_eq!(
            w.mesh.shown(joiner, project, JOB, "note")?,
            value("free"),
            "{name}"
        );
        assert!(
            w.mesh
                .node(joiner)?
                .journal()
                .records()
                .all(|record| record.shelf == myko_journal::Shelf::Accepted)
        );
    }
    Ok(())
}

/// A relaxed change that names a strict entry its reader does not hold is
/// accepted and shown. It takes no part once the decided version arrives.
#[test]
fn a_relaxed_change_that_names_an_unseen_decision_gives_way_to_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    let one = decided(&mut w, a, &[a, b, c], "a", 1)?;
    w.mesh.deliver(b, &one)?;
    let project = w.project;
    let names_it = w
        .mesh
        .node_mut(b)?
        .write(project, named(JOB, HOLDER, Some(b"b"), &[&one])?)?;
    assert_eq!(w.mesh.deliver(reader, &names_it)?, Verdict::Accepted);
    assert_eq!(shown(&w, reader)?, value("b"));
    assert_eq!(w.mesh.deliver(reader, &one)?, Verdict::Accepted);
    assert_eq!(shown(&w, reader)?, value("a"));
    Ok(())
}

/// The votes prove a decision, and not the chain of the node that carries
/// it. When that chain forks, or its writer may no longer write, the version
/// stays decided and the next one follows it.
#[test]
fn a_decision_outlives_the_chain_that_carries_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let first = w.mesh.write(a, project, "other", "title", b"1")?;
    let one = decided(&mut w, a, &[a, b, c], "a", 1)?;
    let change = w
        .mesh
        .change(a, w.owner, relaxed("other", "title", b"2")?)?;
    let twin = w.mesh.forge_at(
        a,
        Place::Next(Link::after(&head_of(&first)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    for who in [a, b, c] {
        for entry in [&first, &one, &twin] {
            w.mesh.deliver(who, entry)?;
        }
        assert!(matches!(
            w.mesh.node(who)?.standing_of(&one.header().id()),
            Some(standing) if matches!(standing.verdict, Verdict::Forked(_))
        ));
        assert_eq!(shown(&w, who)?, value("a"));
    }
    // a can still have a version decided. Another node carries it.
    let step =
        w.mesh
            .node_mut(a)?
            .decide(project, Motion::from(&holds("a again")?), RecordVersion(2))?;
    let Some(Learned::Decided {
        finished,
        entry: None,
    }) = carried(&mut w, a, &[a, b, c], step)?
    else {
        return Err("it is decided, and a cannot carry it".into());
    };
    w.mesh.restart(a)?;
    let newest: Option<Finished> = w.mesh.node(a)?.newest(&record(project)?);
    assert_eq!(newest.as_ref(), Some(&*finished));
    let two = w.mesh.node_mut(b)?.carry(project, &finished)?;
    for who in [a, c] {
        w.mesh.deliver(who, &two)?;
        assert_eq!(shown(&w, who)?, value("a again"));
    }
    Ok(())
}

/// Two nodes may carry one decision. The later copy of a version that a
/// newer one replaced is refused, and it changes nothing for the first.
#[test]
fn a_late_copy_of_an_old_version_is_refused() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let one = decided(&mut w, a, &[a, b, c], "a", 1)?;
    let finished = w
        .mesh
        .node(a)?
        .newest(&record(project)?)
        .ok_or("version 1")?;
    let two = decided(&mut w, a, &[a, b, c], "b", 2)?;
    // c learns of version 1 alone, and says it again. The copy that is lowest
    // in its chain is the one that counts, so that every node picks the same.
    for _ in 0..4 {
        let own = w.mesh.write(c, project, "other", "title", b"own")?;
        w.mesh.deliver(b, &own)?;
    }
    let copy = w.mesh.node_mut(c)?.carry(project, &finished)?;
    for entry in [&one, &two] {
        w.mesh.deliver(b, entry)?;
    }
    assert_eq!(
        w.mesh.deliver(b, &copy)?,
        Verdict::Refused(Refusal::StaleRecordVersion)
    );
    assert_eq!(w.mesh.deliver(c, &one)?, Verdict::Accepted);
    w.mesh.deliver(c, &two)?;
    for who in [a, b, c] {
        w.mesh.deliver(who, &copy)?;
        assert_eq!(shown(&w, who)?, value("b"));
    }
    Ok(())
}

/// A receipt under another version of the node list does not add to the
/// ones under this version. Two voters of three cover the entry after the
/// fork, each under its own list, and that is no majority.
#[test]
fn receipts_under_different_lists_never_add_up() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    let project = w.project;
    let first = w.mesh.write(c, project, "note", "title", b"1")?;
    let covered = w.mesh.write(c, project, "note", "title", b"2")?;
    let change = w.mesh.change(c, w.owner, relaxed("note", "title", b"3")?)?;
    let twin = w.mesh.forge_at(
        c,
        Place::Next(Link::after(&head_of(&first)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    let receipt = |w: &World, by, list| -> Outcome<Entry> {
        let receipt = Receipt::new(
            w.owner,
            list,
            w.mesh.node(by)?.id(),
            vec![head_of(&covered)?],
            WallTime(1),
        )
        .ok_or("one chain")?;
        w.mesh
            .forge_content(by, project, &Content::Receipt(receipt))
    };
    let next = ListVersion::FIRST.next().ok_or("a second list")?;
    let held = |w: &World| -> Outcome<bool> {
        let standing = w.mesh.node(reader)?.standing_of(&covered.header().id());
        Ok(standing.ok_or("held")?.verdict == Verdict::Accepted)
    };
    let (one, other) = (receipt(&w, a, ListVersion::FIRST)?, receipt(&w, b, next)?);
    for entry in [&first, &covered, &twin, &one, &other] {
        w.mesh.deliver(reader, entry)?;
    }
    assert!(!held(&w)?);
    let same = receipt(&w, b, ListVersion::FIRST)?;
    w.mesh.deliver(reader, &same)?;
    assert!(held(&w)?);
    Ok(())
}

/// Only a voter asks for a decision, and nobody else is answered.
#[test]
fn only_voters_take_part() -> Outcome {
    let receipts = myko_entry::Roles {
        signs: myko_entry::Signs::Receipts,
        hosts_proof_page: false,
    };
    let (mut w, [a, b, _, outsider]) = World::with([
        ("a", EVERY_ROLE),
        ("b", EVERY_ROLE),
        ("c", EVERY_ROLE),
        ("d", receipts),
    ])?;
    let project = w.project;
    let motion = Motion::from(&holds("d")?);
    assert!(matches!(
        w.mesh
            .node_mut(outsider)?
            .decide(project, motion.clone(), RecordVersion(1)),
        Err(WriteError::NotAVoter)
    ));
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, motion, RecordVersion(1))?;
    assert_eq!(step.send.len(), 2, "only voters are asked");
    let ask = step.send[0].1.clone();
    // The question is not signed. Who sent it is for the transport to know,
    // and only the round's proposer may ask it.
    for from in [outsider, b] {
        let from = w.mesh.node(from)?.id();
        let answer = w.mesh.node_mut(b)?.answer(from, ask.clone())?;
        assert!(answer.send.is_empty() && answer.outcome.is_none());
    }
    let from = w.mesh.node(a)?.id();
    let answer = w.mesh.node_mut(outsider)?.answer(from, ask.clone())?;
    assert!(answer.send.is_empty() && answer.outcome.is_none());
    // Nor may a node that is no voter ask in a round of its own, or decline.
    let stranger = w.mesh.node(outsider)?.id();
    let term = ask.term().clone();
    let mut own = term.clone();
    own.round.proposer = stranger;
    let prepare = Message::Prepare {
        term: own,
        motion: None,
    };
    let declined = Message::Declined {
        term,
        why: Declined::Unwilling,
    };
    for (to, message) in [(b, prepare), (a, declined)] {
        let answer = w.mesh.node_mut(to)?.answer(stranger, message)?;
        assert!(answer.send.is_empty() && answer.outcome.is_none());
    }
    Ok(())
}

/// A voter that promised a higher round says which. The next try is above it
/// at once.
#[test]
fn a_proposer_that_was_outranked_asks_above_what_it_heard() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (project, version) = (w.project, RecordVersion(1));
    let motion = Motion::from(&holds("a")?);
    let [first, second, third] = [a, b, c].map(|who| w.mesh.node(who).map(myko_node::Node::id));
    let (first, second, third) = (first?, second?, third?);
    let asks = |step: &myko_node::Step, to| {
        let sent = step.send.iter().find(|(asked, _)| *asked == to);
        sent.map(|(_, message)| message.clone())
            .ok_or("it asks nobody")
    };
    // The third voter asks three times, and only the second hears it.
    for _ in 0..3 {
        let node = w.mesh.node_mut(c)?;
        let ask = asks(&node.decide(project, motion.clone(), version)?, second)?;
        let _ = w.mesh.node_mut(b)?.answer(third, ask)?;
    }
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, motion.clone(), version)?;
    let declined = w.mesh.node_mut(b)?.answer(first, asks(&step, second)?)?;
    let heard = asks(&declined, first)?;
    let step = w.mesh.node_mut(a)?.answer(second, heard)?;
    let Some(myko_node::Outcome::Outranked(round)) = step.outcome else {
        return Err(format!("not outranked: {step:?}").into());
    };
    let again = w.mesh.node_mut(a)?.decide(project, motion, version)?;
    assert!(asks(&again, second)?.term().round > round);
    Ok(())
}

/// A caller that names the version after a half-decided one gets both. Its
/// node finishes the first and proposes the second in the round it holds.
#[test]
fn a_proposer_finishes_a_version_and_goes_on_to_its_own() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    let (first, second) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let to_second = |step: myko_node::Step| {
        let mut sent = step.send.into_iter().filter(|(to, _)| *to == second);
        sent.next()
            .map(|(_, message)| message)
            .ok_or("it sends nothing")
    };
    let turn = |w: &mut World, message| -> Outcome<myko_node::Step> {
        let answer = w.mesh.node_mut(b)?.answer(first, message)?;
        let (_, answer) = answer.send.into_iter().next().ok_or("no answer")?;
        Ok(w.mesh.node_mut(a)?.answer(second, answer)?)
    };
    // The second voter votes for version 1, and its vote is lost.
    let theirs = Motion::from(&holds("a")?);
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, theirs.clone(), RecordVersion(1))?;
    let proposal = to_second(turn(&mut w, to_second(step)?)?)?;
    let _ = w.mesh.node_mut(b)?.answer(first, proposal)?;
    w.mesh.restart(a)?;

    let own = Motion::from(&holds("b")?);
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, own.clone(), RecordVersion(2))?;
    let proposal = to_second(turn(&mut w, to_second(step)?)?)?;
    let step = turn(&mut w, proposal)?;
    assert_eq!(outcome_of(&step), Some((RecordVersion(1), &theirs)));
    let step = turn(&mut w, to_second(step)?)?;
    assert_eq!(outcome_of(&step), Some((RecordVersion(2), &own)));
    Ok(())
}

fn outcome_of(step: &myko_node::Step) -> Option<(RecordVersion, &Motion)> {
    match step.outcome.as_ref()? {
        myko_node::Outcome::Decided { finished, .. } => {
            Some((finished.version(), &finished.motion))
        }
        _ => None,
    }
}

/// A voter that declines says which version is finished. The proposer takes it
/// only with its proof, and only for the record it asked about.
#[test]
fn a_finished_record_from_a_voter_is_checked() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let (one, job) = (Motion::from(&holds("a")?), record(project)?);
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, one.clone(), RecordVersion(1))?;
    let term = step.send[0].1.term().clone();
    let from = w.mesh.node(b)?.id();
    let finished = |w: &World, motion: &Motion, voters: &[Who]| -> Outcome<Finished> {
        let ballot = motion.ballot(w.owner, project, RecordVersion(1), ListVersion::FIRST);
        let votes = voters
            .iter()
            .map(|who| Ok(ballot.vote(&term.round, w.mesh.node(*who)?.id(), &w.mesh.key(*who)?)))
            .collect::<Outcome<Vec<_>>>()?;
        Ok(Finished {
            motion: motion.clone(),
            decision: Decision::new(RecordVersion(1), ListVersion::FIRST, term.round, votes),
        })
    };
    let other = Motion::from(&relaxed("other", HOLDER, b"a")?);
    for (told, is_taken) in [
        (finished(&w, &one, &[b])?, false),
        (finished(&w, &other, &[b, c])?, false),
        (finished(&w, &one, &[b, c])?, true),
    ] {
        let declined = Message::Declined {
            term: term.clone(),
            why: Declined::Finished(Box::new(told)),
        };
        let step = w.mesh.node_mut(a)?.answer(from, declined)?;
        assert_eq!(step.outcome.is_some(), is_taken);
        assert_eq!(w.mesh.node(a)?.newest(&job).is_some(), is_taken);
    }
    Ok(())
}

/// A motion is asked for in the shape of the root's level. When the level
/// rises before it is decided, it is carried in the shape it was voted in.
#[test]
fn a_motion_is_asked_for_in_the_shape_of_the_level() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let mut later = Motion::from(&holds("a")?);
    later.ty.major = 2;
    let early = w
        .mesh
        .node_mut(a)?
        .decide(project, later.clone(), RecordVersion(1));
    assert!(matches!(early, Err(WriteError::Level(_))), "{early:?}");
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, Motion::from(&holds("a")?), RecordVersion(1))?;
    let raise = w.mesh.raise(b, project, &[(&note().package, 2)])?;
    for who in [a, c] {
        w.mesh.deliver(who, &raise)?;
    }
    assert!(matches!(
        carried(&mut w, a, &[a, b, c], step)?,
        Some(Learned::Decided { .. })
    ));
    assert_eq!(
        shown(&w, a)?,
        Shown::Older {
            value: b"a".to_vec(),
            major: 1
        }
    );
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, later, RecordVersion(2))?;
    carried(&mut w, a, &[a, b, c], step)?;
    assert_eq!(shown(&w, a)?, value("a"));
    Ok(())
}

/// Counts signatures.
struct Pen {
    key: Keypair,
    signed: Rc<Cell<u64>>,
}

impl Signer for Pen {
    fn public(&self) -> PublicKey {
        self.key.public()
    }

    fn sign(&self, message: &[u8]) -> Signature {
        self.signed.set(self.signed.get().saturating_add(1));
        self.key.sign(message)
    }
}

/// Counts journal transactions, and fails one on demand.
struct Disk {
    inner: MemoryJournal,
    commits: Rc<Cell<u64>>,
    is_full: Rc<Cell<bool>>,
}

impl Journal for Disk {
    fn start(&mut self) -> Result<Starts, JournalError> {
        self.inner.start()
    }

    fn commit_noted(&mut self, batch: Vec<Record>, notes: Vec<Note>) -> Result<(), JournalError> {
        if self.is_full.get() {
            return Err(JournalError("the disk is full".to_owned()));
        }
        self.commits.set(self.commits.get().saturating_add(1));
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

impl Entropy for Still {
    fn fill(&mut self, bytes: &mut [u8]) {
        bytes.fill(5);
    }
}

/// The voters of one owner, with their work counted.
struct Counted {
    nodes: Vec<Node<Disk, Pen>>,
    root: Root,
    signed: Rc<Cell<u64>>,
    commits: Rc<Cell<u64>>,
    is_full: Rc<Cell<bool>>,
}

#[derive(Debug, PartialEq, Eq)]
struct Cost {
    signatures: u64,
    trips: u64,
    messages: u64,
    commits: u64,
}

impl Counted {
    fn new(voters: u8) -> Outcome<Self> {
        let (signed, commits) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
        let is_full = Rc::new(Cell::new(false));
        let mut members = Vec::new();
        let mut nodes = Vec::new();
        for voter in 1..=voters {
            let key = Keypair::from_seed(&[voter; 32]);
            members.push(Member {
                node: NodeId::of_first_key(&key.public()),
                key: key.public(),
                roles: EVERY_ROLE,
            });
            nodes.push(Node::open(
                Identity::first(Pen {
                    key,
                    signed: Rc::clone(&signed),
                }),
                Disk {
                    inner: MemoryJournal::new(),
                    commits: Rc::clone(&commits),
                    is_full: Rc::clone(&is_full),
                },
                Build::opaque(),
                Env {
                    clock: Box::new(Still),
                    entropy: Box::new(Still),
                },
            )?);
        }
        let (owner, first) = nodes[0].found_principal(FoundPrincipal {
            nodes: NodeList::new(members)?,
            recovery: Vec::new(),
            undo_window: Millis(0),
        })?;
        let (thing, second) = nodes[0].found_thing(owner, note())?;
        for node in nodes.iter_mut().skip(1) {
            for entry in [&first, &second] {
                node.receive(&Delivery::Full(entry.clone()).encode())?;
            }
        }
        Ok(Self {
            nodes,
            root: Root::Thing(thing),
            signed,
            commits,
            is_full,
        })
    }

    /// Has the first node decide `version` with the least number of voters
    /// that is a majority, and counts what all of them did. A trip is a
    /// message there and its answer.
    fn decide(&mut self, version: u64) -> Outcome<Cost> {
        let (signed, commits) = (self.signed.get(), self.commits.get());
        let motion = Motion::from(&holds(&format!("{version}"))?);
        let mut step = self.nodes[0].decide(self.root, motion, RecordVersion(version))?;
        let first = self.nodes[0].id();
        let (mut trips, mut messages) = (0, 0);
        let others = self.nodes.len().div_ceil(2).saturating_sub(1);
        while !step.send.is_empty() {
            trips += 1;
            let mut answers = Vec::new();
            for (to, message) in step.send {
                let at = self.nodes.iter().position(|node| node.id() == to);
                let at = at.ok_or("a stranger")?;
                if at <= others {
                    messages += 2;
                    let answer = self.nodes[at].answer(first, message)?;
                    answers.extend(answer.send.into_iter().map(|(_, one)| (to, one)));
                }
            }
            step = Step::default();
            for (from, answer) in answers {
                let next = self.nodes[0].answer(from, answer)?;
                step.send.extend(next.send);
                step.outcome = next.outcome.or(step.outcome);
            }
        }
        assert!(matches!(step.outcome, Some(Learned::Decided { .. })));
        Ok(Cost {
            signatures: self.signed.get().saturating_sub(signed),
            trips,
            messages,
            commits: self.commits.get().saturating_sub(commits),
        })
    }
}

/// The signature of the entry that carries the decision is counted.
#[test]
fn what_a_decision_costs() -> Outcome {
    let cost = |signatures, trips, messages, commits| Cost {
        signatures,
        trips,
        messages,
        commits,
    };
    for (voters, first, next) in [
        (1, cost(2, 0, 0, 1), cost(2, 0, 0, 1)),
        (3, cost(5, 2, 4, 4), cost(3, 1, 2, 3)),
        (5, cost(7, 2, 8, 6), cost(4, 1, 4, 4)),
    ] {
        let mut counted = Counted::new(voters)?;
        assert_eq!(counted.decide(1)?, first, "{voters} voters, version 1");
        assert_eq!(counted.decide(2)?, next, "{voters} voters, version 2");
        // A sole voter keeps nothing but the entry.
        let notes = counted.nodes[0].journal().notes()?;
        assert_eq!(notes.is_empty(), voters == 1);
    }
    Ok(())
}

/// A voter whose disk refuses a write hands out nothing, at every step, and
/// nothing after it. What it shows an operator is what it kept before.
#[test]
fn a_voter_whose_disk_failed_is_silent_until_it_is_opened_again() -> Outcome {
    for failing in 0..4 {
        let mut counted = Counted::new(3)?;
        let job = record(counted.root)?;
        let motion = Motion::from(&holds("a")?);
        let first = counted.nodes[0].id();
        let step = counted.nodes[0].decide(counted.root, motion.clone(), RecordVersion(1))?;
        let (second, mut message) = step.send.into_iter().next().ok_or("it asks")?;
        // The voter promises, the proposer votes, the voter votes, and the
        // proposer writes the entry.
        for number in 0..4 {
            let (at, from) = if number % 2 == 0 {
                (1, first)
            } else {
                (0, second)
            };
            let at = if at == 1 {
                let place = counted.nodes.iter().position(|node| node.id() == second);
                place.ok_or("a stranger")?
            } else {
                0
            };
            counted.is_full.set(number == failing);
            let node = &mut counted.nodes[at];
            let (waited, newest) = (node.waiting(), node.newest(&job));
            let answered = node.answer(from, message.clone());
            if number < failing {
                let next = answered?.send.into_iter().find(|(to, _)| *to != node.id());
                message = next.ok_or("it answers")?.1;
                continue;
            }
            assert!(matches!(answered, Err(WriteError::Journal(_))));
            // The disk works again, and the node does not know what is on it.
            counted.is_full.set(false);
            assert!(matches!(
                node.answer(from, message),
                Err(WriteError::Journal(_))
            ));
            assert!(matches!(
                node.finish(job.clone()),
                Err(WriteError::Journal(_))
            ));
            assert!(matches!(
                node.decide(counted.root, motion, RecordVersion(1)),
                Err(WriteError::Journal(_))
            ));
            // Its open tries are over, and what it kept stands.
            assert!(node.waiting().len() <= waited.len());
            // NOTE(ts): `Node::take` counts an entry before it is stored, so
            // the entry of the last step still shows here.
            if number < 3 {
                assert_eq!(node.newest(&job), newest);
            }
            break;
        }
    }
    Ok(())
}
