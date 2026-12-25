//! What a walk does to the voters. A version that a walk brings counts as one
//! that was decided here, and votes and promises never travel by a walk.

#![allow(clippy::panic_in_result_fn, clippy::indexing_slicing)]

use myko_entry::{
    Access, Declined, Entry, Grant, Holder, Message, Motion, Part, RecordId, RecordVersion, Reply,
    Scope, Statement, Subject,
};
use myko_journal::Journal as _;
use myko_node::{End, Outcome as Learned, Shown, Step};
use myko_proof_slice::{Outcome, Who, World, note, relaxed};

const JOB: &str = "job";
const HOLDER: &str = "holder";
const ROOM: usize = 4_096;
const FIRST: RecordVersion = RecordVersion(1);

fn motion(value: &str) -> Outcome<Motion> {
    Ok(Motion::from(&relaxed(JOB, HOLDER, value.as_bytes())?))
}

fn record(w: &World) -> Outcome<RecordId> {
    Ok(motion("")?.record(w.project))
}

/// Has `by` ask for `value` as version 1. Answers what it sends.
fn asks(w: &mut World, by: Who, value: &str) -> Outcome<Step> {
    let project = w.project;
    Ok(w.mesh
        .node_mut(by)?
        .decide(project, motion(value)?, FIRST)?)
}

/// The message of `step` that is for `to`.
fn sent(w: &World, step: &Step, to: Who) -> Outcome<Message> {
    let id = w.mesh.node(to)?.id();
    let one = step.send.iter().find(|(who, _)| *who == id);
    Ok(one.ok_or("nothing for this node")?.1.clone())
}

/// Hands `to` what `step` of `from` sends it.
fn hears(w: &mut World, from: Who, to: Who, step: &Step) -> Outcome<Step> {
    let message = sent(w, step, to)?;
    let from = w.mesh.node(from)?.id();
    Ok(w.mesh.node_mut(to)?.answer(from, message)?)
}

fn entry_of(step: Step) -> Outcome<Entry> {
    match step.outcome {
        Some(Learned::Decided {
            entry: Some(entry), ..
        }) => Ok(*entry),
        other => Err(format!("not decided: {other:?}").into()),
    }
}

/// Has `by` decide `value` as version 1 with `with`, while no other node
/// hears of it.
fn decides(w: &mut World, by: Who, with: Who, value: &str) -> Outcome<Entry> {
    let step = asks(w, by, value)?;
    let step = hears(w, by, with, &step)?;
    let step = hears(w, with, by, &step)?;
    let step = hears(w, by, with, &step)?;
    entry_of(hears(w, with, by, &step)?)
}

fn want_all(w: &mut World, who: Who) -> Outcome {
    let project = w.project;
    Ok(w.mesh.node_mut(who)?.want(project, [Part::All])?)
}

/// The motion that `who` knows as the newest version.
fn newest(w: &World, who: Who) -> Outcome<Option<Motion>> {
    let newest = w.mesh.node(who)?.newest(&record(w)?)?;
    Ok(newest.map(|finished| finished.motion))
}

/// Whether `who` keeps a note as a voter does. The name of a note of a walk
/// starts with a root.
fn keeps_votes(w: &World, who: Who) -> Outcome<bool> {
    let notes = w.mesh.node(who)?.journal().notes()?;
    Ok(notes.iter().any(|note| note.name.first() == Some(&0)))
}

/// A node asks for a version while two others decide it. The walk that brings
/// it ends the open try. The node signs nothing more at that version, says
/// what was decided, and goes on with the next one.
#[test]
fn a_walk_ends_the_try_for_a_version_that_it_brings() -> Outcome {
    for restarts in [false, true] {
        let (mut w, [a, b, c]) = World::trio()?;
        want_all(&mut w, c)?;
        let open = asks(&mut w, c, "c")?;
        assert_eq!(w.mesh.node(c)?.waiting()?.len(), 1);
        decides(&mut w, a, b, "a")?;
        w.mesh.walk(a, c, w.project)?;
        if restarts {
            w.mesh.restart(c)?;
        }
        assert!(w.mesh.node(c)?.waiting()?.is_empty());
        assert_eq!(newest(&w, c)?, Some(motion("a")?));

        // The answer to its old question comes now, and it proposes nothing.
        let late = hears(&mut w, c, b, &open)?;
        let step = hears(&mut w, b, c, &late)?;
        assert!(
            step.send.is_empty() && step.outcome.is_none(),
            "its try is over: {step:?}"
        );
        let again = asks(&mut w, c, "c")?;
        assert!(again.send.is_empty());
        assert!(matches!(again.outcome, Some(Learned::NotNext(Some(_)))));

        let project = w.project;
        let next = w
            .mesh
            .node_mut(c)?
            .decide(project, motion("c")?, RecordVersion(2))?;
        assert!(!next.send.is_empty());
    }
    Ok(())
}

/// A proposer goes on to the next version in the round it holds. An entry that
/// has nothing to do with it arrives before the votes, and the try stays.
#[test]
fn a_try_for_the_next_version_outlives_an_entry_that_arrives() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    decides(&mut w, a, b, "one")?;
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, motion("two")?, RecordVersion(2))?;
    assert!(matches!(sent(&w, &step, b)?, Message::Propose(_)));
    let other = w.mesh.write(b, project, "other", "title", b"1")?;
    w.mesh.deliver(a, &other)?;
    assert_eq!(w.mesh.node(a)?.waiting()?.len(), 1);
    let vote = hears(&mut w, a, b, &step)?;
    entry_of(hears(&mut w, b, a, &vote)?)?;
    assert_eq!(newest(&w, a)?, Some(motion("two")?));
    Ok(())
}

/// A proposal for a version arrives after the walk that brought the version.
/// The voter answers that it is finished, and signs nothing.
#[test]
fn a_voter_signs_nothing_for_a_version_that_a_walk_brought() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    want_all(&mut w, c)?;
    let step = asks(&mut w, b, "b")?;
    let from_a = hears(&mut w, b, a, &step)?;
    let proposal = hears(&mut w, a, b, &from_a)?;
    let vote = hears(&mut w, b, a, &proposal)?;
    entry_of(hears(&mut w, a, b, &vote)?)?;
    w.mesh.walk(b, c, w.project)?;
    for _ in 0..2 {
        let step = hears(&mut w, b, c, &proposal)?;
        assert!(
            matches!(
                sent(&w, &step, b)?,
                Message::Declined {
                    why: Declined::Finished(_),
                    ..
                }
            ),
            "{step:?}"
        );
        assert!(w.mesh.node(c)?.waiting()?.is_empty());
        w.mesh.restart(c)?;
    }
    Ok(())
}

/// A vote comes to its proposer after a walk brought the version from another
/// that finished it. It is decided, and the proposer writes no second entry.
#[test]
fn a_late_vote_after_a_walk_writes_no_second_entry() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    want_all(&mut w, a)?;
    let step = asks(&mut w, a, "a")?;
    let step = hears(&mut w, a, b, &step)?;
    let step = hears(&mut w, b, a, &step)?;
    let late = hears(&mut w, a, b, &step)?;
    // c finishes it with b, in a round of its own.
    let job = record(&w)?;
    let mut step = w.mesh.node_mut(c)?.finish(job)?;
    let mut carried = None;
    for _ in 0..8 {
        if step.outcome.is_some() || step.send.is_empty() {
            break;
        }
        let answer = hears(&mut w, c, b, &step)?;
        step = hears(&mut w, b, c, &answer)?;
    }
    if let Some(Learned::Decided { entry, .. }) = step.outcome {
        carried = entry;
    }
    assert!(carried.is_some(), "c finishes it");

    w.mesh.walk(c, a, w.project)?;
    let before = w.mesh.node(a)?.journal().records().count();
    let step = hears(&mut w, b, a, &late)?;
    let Some(Learned::Decided {
        finished,
        entry: None,
    }) = step.outcome
    else {
        return Err(format!("decided and carried: {:?}", step.outcome).into());
    };
    assert_eq!(finished.motion, motion("a")?);
    assert_eq!(w.mesh.node(a)?.journal().records().count(), before);
    Ok(())
}

/// Two voters signed, and nobody carries the version yet. A walk from either
/// gives nothing of it, and says nothing is missing, since a vote is no entry.
#[test]
fn votes_and_promises_do_not_travel_by_a_walk() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    want_all(&mut w, c)?;
    let step = asks(&mut w, a, "a")?;
    let step = hears(&mut w, a, b, &step)?;
    let step = hears(&mut w, b, a, &step)?;
    assert_eq!(hears(&mut w, a, b, &step)?.send.len(), 1, "it votes");
    for from in [a, b] {
        assert!(keeps_votes(&w, from)?);
        let source = w.mesh.node(from)?.key();
        let mut walk = w.mesh.node(c)?.walk(w.project, source)?;
        let mut given = Vec::new();
        while w
            .mesh
            .step_changed(
                &mut walk,
                from,
                c,
                ROOM,
                |_| (),
                |_, reply| given.push(reply.encode()),
            )?
            .is_some()
        {}
        assert_eq!(walk.end(), Some(End::Through));
        assert!(!given.iter().any(|reply| holds(reply, b"holder")));
        assert!(!keeps_votes(&w, c)?);
        assert!(w.mesh.node(c)?.waiting()?.is_empty());
        assert_eq!(newest(&w, c)?, None);
    }
    Ok(())
}

fn holds(bytes: &[u8], part: &[u8]) -> bool {
    bytes.windows(part.len()).any(|window| window == part)
}

/// Someone who may read one entity walks from a voter that holds a decision
/// about another. The chain comes whole, with the bare header of the entry
/// that carries it. No reply holds the subject, the value or a vote.
#[test]
fn a_reader_of_a_part_learns_nothing_of_a_decision() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    let read = Statement::Grant(Grant {
        holder: Holder::Node(w.mesh.node(reader)?.id()),
        access: Access::Read,
        scope: Scope::Subject {
            ty: note(),
            subject: Subject::Entity("open".into()),
        },
        not_before: None,
        not_after: None,
    });
    let project = w.project;
    w.mesh.node_mut(a)?.state(project, read)?;
    w.mesh.write(a, project, "open", "title", b"seen")?;
    let entry = decides(&mut w, a, b, "secret-value")?;
    let again = relaxed("open", "title", b"seen again")?;
    w.mesh.write_seen(a, project, &again)?;
    let part = Part::subject(&note(), &Subject::Entity("open".into()));
    w.mesh.node_mut(reader)?.want(project, [part, Part::All])?;

    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(reader)?.walk(project, source)?;
    let mut given: Vec<Vec<u8>> = Vec::new();
    let mut keep = |reply: &mut Reply| match reply {
        Reply::Nothing => {}
        Reply::Entries { entries, .. } | Reply::Named { entries, .. } => {
            given.extend(entries.iter().cloned());
            given.push(reply.encode());
        }
    };
    while w
        .mesh
        .step_changed(&mut walk, a, reader, ROOM, |_| (), |_, reply| keep(reply))?
        .is_some()
    {}
    let node = w.mesh.node(reader)?;
    let kept = node.journal().entry(&entry.header().id())?;
    let kept = kept.ok_or("the chain comes whole")?;
    assert!(matches!(kept.delivery(), myko_entry::Delivery::Withheld(_)));
    let finished = w.mesh.node(a)?.newest(&record(&w)?)?.ok_or("version 1")?;
    let votes = finished.decision.votes().iter();
    let signatures = votes.map(|vote| match &vote.signature {
        myko_entry::Signature::Ed25519(bytes) => bytes.to_vec(),
    });
    let secrets = [b"secret-value".to_vec(), JOB.into(), HOLDER.into()];
    for secret in signatures.chain(secrets) {
        assert!(!given.iter().any(|reply| holds(reply, &secret)));
    }
    assert_eq!(node.newest(&record(&w)?)?, None);
    assert!(node.waiting()?.is_empty());
    assert!(!keeps_votes(&w, reader)?);
    assert_eq!(
        w.mesh.shown(reader, project, "open", "title")?,
        Shown::Value(b"seen again".to_vec())
    );
    Ok(())
}

/// Only the voters take away what they decided. A sweep that removed it would
/// change nothing, and the next one would write the same again.
#[test]
fn a_sweep_leaves_what_the_voters_decided() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let project = w.project;
    let parent = w.mesh.write(a, project, "p", "title", b"one")?;
    for child in [JOB, "plain"] {
        let inside = relaxed(child, "in", b"p")?;
        w.mesh.node_mut(a)?.write(project, inside)?;
    }
    decides(&mut w, a, b, "a")?;
    let gone = myko_proof_slice::removal("p", &[&parent]);
    w.mesh.node_mut(a)?.write(project, gone)?;
    assert_eq!(w.mesh.sweeps(a)?, 1);
    assert_eq!(w.mesh.sweeps(a)?, 0);
    assert_eq!(
        w.mesh.shown(a, project, JOB, HOLDER)?,
        Shown::Value(b"a".to_vec())
    );
    Ok(())
}

/// Each commit of a walk that brings a version fails once, stored and not
/// stored, on a node that has a try open for it. Opened again the node knows
/// the version or nothing of it, and the next walk ends the same.
#[test]
fn each_commit_of_a_walk_that_ends_a_try_can_fail() -> Outcome {
    for stored in [false, true] {
        let mut failed = 0_u32;
        loop {
            let (mut w, [a, b, c]) = World::trio()?;
            want_all(&mut w, c)?;
            // Behind in a round that another one made, it leaves its own.
            let open = asks(&mut w, c, "c")?;
            assert_eq!(open.send.len(), 2);
            decides(&mut w, a, b, "a")?;
            let source = w.mesh.node(a)?.key();
            let mut walk = w.mesh.node(c)?.walk(w.project, source)?;
            w.mesh.fail_after(c, Some(failed), stored)?;
            let mut stopped = false;
            while let Some(ask) = w.mesh.node(c)?.ask(&mut walk, ROOM)? {
                let asker = w.mesh.node(c)?.key();
                let reply = w.mesh.node_mut(a)?.serve(&asker, &ask, ROOM)?;
                if w.mesh.node_mut(c)?.take_reply(&mut walk, &reply).is_err() {
                    stopped = true;
                    break;
                }
            }
            w.mesh.fail_after(c, None, stored)?;
            if !stopped {
                break;
            }
            assert!(w.mesh.node(c)?.waiting().is_err());
            w.mesh.restart(c)?;
            let known = newest(&w, c)?;
            assert!(known.is_none() || known == Some(motion("a")?));
            assert!(w.mesh.node(c)?.waiting()?.is_empty());
            w.mesh.walk(a, c, w.project)?;
            assert_eq!(newest(&w, c)?, Some(motion("a")?));
            assert!(matches!(
                asks(&mut w, c, "c")?.outcome,
                Some(Learned::NotNext(Some(_)))
            ));
            failed = failed.checked_add(1).ok_or("without end")?;
        }
        // The entry, the round that the try leaves, and the place of the walk.
        assert!(failed >= 3, "only {failed} commits");
    }
    Ok(())
}

/// The two kinds of notes are told apart when a node opens.
#[test]
fn a_voter_that_walks_keeps_both_kinds_of_notes() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    want_all(&mut w, b)?;
    let project = w.project;
    for name in ["x", "y", "z"] {
        w.mesh.write(a, project, name, "title", b"1")?;
    }
    let step = asks(&mut w, a, "a")?;
    let step = hears(&mut w, a, b, &step)?;
    let step = hears(&mut w, b, a, &step)?;
    assert_eq!(hears(&mut w, a, b, &step)?.send.len(), 1, "it votes");
    w.mesh.restart(b)?;
    let node = w.mesh.node(b)?;
    assert_eq!(node.waiting()?.len(), 1);
    let wants: Vec<_> = node.wants(&project)?.cloned().collect();
    assert_eq!(wants, [Part::All]);
    w.mesh.walk(a, b, project)?;
    assert_eq!(
        w.mesh.shown(b, project, "x", "title")?,
        Shown::Value(b"1".to_vec())
    );
    Ok(())
}

/// The disk of a voter is set back by one entry, and its chain forks.
fn forks(w: &mut World, who: Who, tell: Who) -> Outcome {
    let disk = w.mesh.snapshot(who)?;
    let lost = w.mesh.write(who, w.project, "other", "title", b"lost")?;
    w.mesh.roll_back(who, disk)?;
    let other = w.mesh.write(who, w.project, "other", "title", b"again")?;
    w.mesh.deliver(tell, &lost)?;
    w.mesh.deliver(tell, &other)?;
    w.mesh.deliver(who, &lost)?;
    assert!(w.mesh.node(who)?.is_frozen(&w.mesh.node(who)?.key())?);
    Ok(())
}

/// The chain of the proposer forked, so it writes no entry for what the
/// voters decided. A walk brings what an entry carries, and no more. Once a voter without a fork carries the version, a walk brings it.
#[test]
fn a_version_that_no_entry_carries_comes_once_a_voter_carries_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    want_all(&mut w, c)?;
    let project = w.project;
    forks(&mut w, a, b)?;
    let step = asks(&mut w, a, "a")?;
    let step = hears(&mut w, a, b, &step)?;
    let step = hears(&mut w, b, a, &step)?;
    let step = hears(&mut w, a, b, &step)?;
    let decided = hears(&mut w, b, a, &step)?;
    let Some(Learned::Decided { finished, entry }) = decided.outcome else {
        return Err("the votes decide it".into());
    };
    assert!(entry.is_none(), "a node with a fork writes nothing");
    assert!(w.mesh.node_mut(a)?.carry(project, &finished).is_err());
    w.mesh.walk(a, c, project)?;
    assert_eq!(newest(&w, c)?, None);

    let _carried = w.mesh.node_mut(b)?.carry(project, &finished)?;
    w.mesh.walk(b, c, project)?;
    assert_eq!(newest(&w, c)?, Some(motion("a")?));
    Ok(())
}
