//! Each signature of a voter names the start it was made in and its count
//! there. So a voter that was put back to an older copy of its disk can tell,
//! once it is shown one that this copy does not count.

#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::{collections::BTreeSet, num::NonZeroU64};

use myko_entry::{
    Control, Declined, Entry, Finished, ListVersion, Majors, Mark, Message, Motion, NodeId,
    Promised, RecordVersion, Round, Term,
};
use myko_journal::{Failure, Journal as _};
use myko_node::{Outcome as Learned, Step, Verdict};
use myko_proof_slice::{Outcome, Who, World, relaxed};

const LAMPS: &str = "proof-slice-lamps";

fn change(value: &str) -> Outcome<Motion> {
    Ok(Motion::from(&relaxed("n", "title", value.as_bytes())?))
}

fn level(to: u32) -> Outcome<Motion> {
    let majors = Majors::new([(LAMPS.into(), to)].into()).ok_or("a package")?;
    let (ty, subject) = Control::levels();
    Ok(Motion {
        ty,
        subject,
        edit: majors.edit().ok_or("an edit")?,
        ready: Vec::new(),
    })
}

fn to(step: &Step, voter: &NodeId) -> Outcome<Message> {
    let found = step.send.iter().find(|(to, _)| to == voter);
    Ok(found.ok_or("nothing is sent to it")?.1.clone())
}

fn answer(w: &mut World, who: Who, from: Who, message: &Message) -> Outcome<Step> {
    let from = w.mesh.node(from)?.id();
    let message = Message::decode(&message.encode())?;
    Ok(w.mesh.node_mut(who)?.answer(from, message)?)
}

/// Every mark in what a voter sends of its own.
fn mark_of(message: &Message) -> Outcome<Mark> {
    match message {
        Message::Promised { promised, .. } => Ok(promised.promise.mark),
        Message::Voted { vote, .. } => Ok(vote.mark),
        Message::Reads {
            stated: Some(stated),
            ..
        } => Ok(stated.mark),
        other => Err(format!("it signs nothing of its own in {other:?}").into()),
    }
}

/// How many signatures of the start of `mark` the disk of `who` counts.
fn counted(w: &World, who: Who, mark: &Mark) -> Outcome<Option<u64>> {
    let notes = w.mesh.node(who)?.journal().notes()?;
    let kept = notes.iter().find(|note| note.name == mark.name());
    Ok(kept
        .map(|note| Mark::decode(&note.value))
        .transpose()?
        .map(|mark| mark.count.get()))
}

/// `a` asks `b` for a promise and for a vote for `motion` as `version`, and
/// decides. Answers all that was sent to `b`, what `b` sent, and the entry.
fn decided(
    w: &mut World,
    [a, b]: [Who; 2],
    motion: Motion,
    version: u64,
) -> Outcome<(Vec<Message>, Vec<Message>, Entry)> {
    let b_id = w.mesh.node(b)?.id();
    let project = w.project;
    let mut step = w
        .mesh
        .node_mut(a)?
        .decide(project, motion, RecordVersion(version))?;
    let (mut asked, mut said) = (Vec::new(), Vec::new());
    loop {
        let mut next = Step::default();
        for (_, message) in step.send.into_iter().filter(|(to, _)| *to == b_id) {
            asked.push(message.clone());
            for (_, message) in answer(w, b, a, &message)?.send {
                said.push(message.clone());
                let heard = answer(w, a, b, &message)?;
                next.send.extend(heard.send);
                next.outcome = heard.outcome.or(next.outcome);
            }
        }
        if let Some(Learned::Decided {
            entry: Some(entry), ..
        }) = next.outcome
        {
            return Ok((asked, said, *entry));
        }
        if next.send.is_empty() {
            return Err("it is not decided".into());
        }
        step = next;
    }
}

/// The count goes up by one for each signature, whatever it is for, and is
/// on the disk when the signature leaves. A new start counts from 1 again
/// under a name of its own.
#[test]
fn every_signature_counts_one_and_every_start_has_a_name() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let mut starts = BTreeSet::new();
    for version in 1..4 {
        let (_, said, entry) = decided(&mut w, [a, b], level(u32::try_from(version)?)?, version)?;
        let marks = said.iter().map(mark_of).collect::<Outcome<Vec<_>>>()?;
        assert!(marks.len() >= 2, "a statement and a vote");
        for (at, mark) in marks.iter().enumerate() {
            assert_eq!(mark.start, marks[0].start);
            assert_eq!(mark.count.get(), u64::try_from(at)? + 1);
        }
        let last = marks.last().ok_or("it signed")?;
        assert_eq!(counted(&w, b, last)?, Some(last.count.get()));
        assert!(starts.insert(last.start), "a start is named twice");
        w.mesh.deliver(b, &entry)?;
        w.mesh.restart(b)?;
        // The disk still counts what the starts before signed.
        assert_eq!(counted(&w, b, last)?, Some(last.count.get()));
        assert_eq!(w.mesh.node(b)?.forgotten()?, None);
    }
    Ok(())
}

/// A proposal that comes again is voted for again. That is a signature more.
#[test]
fn a_vote_given_again_is_counted_again() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let (asked, said, _) = decided(&mut w, [a, b], change("x")?, 1)?;
    let proposal = asked.last().ok_or("a proposal")?.clone();
    let first = mark_of(said.last().ok_or("a vote")?)?;
    let step = answer(&mut w, b, a, &proposal)?;
    let again = mark_of(&step.send[0].1)?;
    assert_eq!(again.start, first.start);
    assert_eq!(again.count.get(), first.count.get() + 1);
    assert_eq!(counted(&w, b, &again)?, Some(again.count.get()));
    Ok(())
}

/// A voter is put back to a backup from before it promised, voted and said
/// what it reads. Whatever shows it one of those is named, and gets no answer.
#[test]
fn a_restored_voter_is_told_by_its_own_signature() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (a_id, b_id) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let backup = w.mesh.snapshot(b)?;
    let (asked, said, entry) = decided(&mut w, [a, b], level(2)?, 1)?;
    let marks = said.iter().map(mark_of).collect::<Outcome<BTreeSet<_>>>()?;
    let job = level(2)?.record(w.project);
    let finished = w.mesh.node(a)?.newest(&job)?.ok_or("it is decided")?;
    let proposal = asked.last().ok_or("a proposal")?.clone();
    let term = Term {
        round: Round {
            number: 2,
            proposer: a_id,
        },
        ..proposal.term().clone()
    };
    let mine = |found: fn(&Message) -> bool| {
        let one = said.iter().find(|message| found(message)).cloned();
        one.ok_or("b said it")
    };
    let promised = mine(|one| matches!(one, Message::Promised { .. }))?;
    let shows = [
        // Its promise and its statement, in the proposal it voted for.
        proposal,
        // Its vote, in a finished version.
        Message::Declined {
            term: term.clone(),
            why: Declined::Finished(Box::new(finished.clone())),
        },
        Message::AskReads {
            term: term.clone(),
            packages: vec![LAMPS.into()],
            below: Some(Box::new(finished.clone())),
        },
        // Its promise, handed back.
        promised,
    ];
    for shown in shows {
        // The voter that was not put back knows all of it.
        let step = answer(&mut w, b, a, &shown)?;
        assert!(!matches!(step.outcome, Some(Learned::Forgotten(_))));
        assert_eq!(w.mesh.node(b)?.forgotten()?, None);

        let now = w.mesh.snapshot(b)?;
        w.mesh.roll_back(b, backup.clone())?;
        let step = answer(&mut w, b, a, &shown)?;
        let Some(Learned::Forgotten(mark)) = step.outcome else {
            return Err(format!("{shown:?} is taken: {step:?}").into());
        };
        assert!(step.send.is_empty() && marks.contains(&mark));
        assert_eq!(w.mesh.node(b)?.forgotten()?, Some(mark));
        w.mesh.roll_back(b, now)?;
    }

    // An entry stands on this node as on every other, and tells it as well.
    w.mesh.roll_back(b, backup)?;
    assert_eq!(w.mesh.deliver(c, &entry)?, Verdict::Accepted);
    assert_eq!(w.mesh.node(c)?.forgotten()?, None);
    assert_eq!(w.mesh.deliver(b, &entry)?, Verdict::Accepted);
    let told = w.mesh.node(b)?.forgotten()?.ok_or("the entry shows it")?;
    assert!(marks.contains(&told));

    // A mark alone tells nothing. Anybody can write one.
    let forged = |finished: &Finished| {
        let mut finished = finished.clone();
        let mut votes = finished.decision.votes().to_vec();
        for vote in votes.iter_mut().filter(|vote| vote.voter == b_id) {
            vote.mark.count = NonZeroU64::MAX;
        }
        finished.decision = myko_entry::Decision::new(
            finished.decision.record,
            finished.decision.list,
            finished.decision.round,
            votes,
        );
        finished.motion.ready.clear();
        finished
    };
    w.mesh.restart(b)?;
    let lie = Message::Declined {
        term,
        why: Declined::Finished(Box::new(forged(&finished))),
    };
    let step = answer(&mut w, b, a, &lie)?;
    assert!(step.outcome.is_none() && step.send.is_empty());
    assert_eq!(w.mesh.node(b)?.forgotten()?, None);
    Ok(())
}

/// The only voter keeps its count in the commit of the entry. Put back, it is
/// told by that entry.
#[test]
fn a_restored_sole_voter_is_told_by_its_entry() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let backup = w.mesh.snapshot(a)?;
    let project = w.project;
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, change("x")?, RecordVersion(1))?;
    let Some(Learned::Decided {
        entry: Some(entry),
        finished,
    }) = step.outcome
    else {
        return Err("it decides".into());
    };
    let mark = finished.decision.votes()[0].mark;
    assert_eq!(counted(&w, a, &mark)?, Some(1));
    w.mesh.restart(a)?;
    w.mesh.deliver(a, &entry)?;
    assert_eq!(w.mesh.node(a)?.forgotten()?, None);
    w.mesh.roll_back(a, backup)?;
    w.mesh.deliver(a, &entry)?;
    assert_eq!(w.mesh.node(a)?.forgotten()?, Some(mark));
    Ok(())
}

/// A commit fails, or the node stops before it, and the signature is lost with
/// its count. Nothing had left, so nothing can show it, and the voter goes on.
#[test]
fn a_signature_that_never_left_is_no_rollback() -> Outcome {
    for failure in [Failure::Nothing, Failure::Everything] {
        for fails_at in 0..3 {
            let (mut w, [a, b, _]) = World::trio()?;
            let b_id = w.mesh.node(b)?.id();
            let project = w.project;
            let step = w
                .mesh
                .node_mut(a)?
                .decide(project, level(2)?, RecordVersion(1))?;
            // The promise, the statement, and the vote.
            let mut wire = step.send;
            let mut answered = 0;
            while let Some(at) = wire.iter().position(|(to, _)| *to == b_id) {
                let (_, message) = wire.remove(at);
                if answered == fails_at {
                    w.mesh.node(b)?.journal().fail_next(Some(failure));
                    assert!(answer(&mut w, b, a, &message).is_err());
                    w.mesh.restart(b)?;
                }
                let step = answer(&mut w, b, a, &message)?;
                answered += 1;
                for (_, message) in step.send {
                    wire.extend(answer(&mut w, a, b, &message)?.send);
                }
            }
            assert!(answered > fails_at, "{fails_at} commits did not come");
            // A new try decides, and shows b every signature that left it.
            let (_, _, entry) = match decided(&mut w, [a, b], level(3)?, 2) {
                Ok(done) => done,
                Err(_) => decided(&mut w, [a, b], level(2)?, 1)?,
            };
            w.mesh.deliver(b, &entry)?;
            assert_eq!(w.mesh.node(b)?.forgotten()?, None, "{failure:?} {fails_at}");
        }
    }
    Ok(())
}

/// Wherever a level that was voted for goes, what the voters said goes with
/// it: in a promise, a proposal, a finished version, an entry and a note.
/// So a proposer is never bound to a level that it cannot propose.
#[test]
fn a_level_never_travels_without_its_statements() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let b_id = w.mesh.node(b)?.id();
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, level(2)?, RecordVersion(1))?;
    // b votes, and the vote is lost.
    let mut wire: Vec<_> = step.send;
    while let Some(at) = wire.iter().position(|(to, _)| *to == b_id) {
        let (_, message) = wire.remove(at);
        for (_, message) in answer(&mut w, b, a, &message)?.send {
            if !matches!(message, Message::Voted { .. }) {
                wire.extend(answer(&mut w, a, b, &message)?.send);
            }
        }
    }
    assert_eq!(w.mesh.node(b)?.waiting()?.len(), 1, "b voted");
    // From here on b has it from its disk alone.
    w.mesh.restart(b)?;
    let job = level(2)?.record(project);
    let step = w.mesh.node_mut(c)?.finish(job.clone())?;
    let (mut seen, mut entry) = (0, None);
    let mut wire = vec![to(&step, &b_id)?];
    let is_whole = |motion: &Motion| motion.levels().is_none() || motion.ready.len() == 2;
    while let Some(message) = wire.pop() {
        for (_, said) in answer(&mut w, b, c, &message)?.send {
            if let Message::Promised { promised, .. } = &said {
                let Promised { motion, .. } = &**promised;
                assert!(is_whole(motion.as_ref().ok_or("it shows its vote")?));
                seen += 1;
            }
            let step = answer(&mut w, c, b, &said)?;
            for (_, message) in step.send.into_iter().filter(|(to, _)| *to == b_id) {
                if let Message::Propose(proposal) = &message {
                    assert!(is_whole(&proposal.motion));
                    seen += 1;
                }
                wire.push(message);
            }
            if let Some(Learned::Decided {
                finished,
                entry: Some(carries),
            }) = step.outcome
            {
                assert!(is_whole(&finished.motion));
                entry = Some(*carries);
            }
        }
    }
    assert_eq!(seen, 2);
    let entry = entry.ok_or("c finishes it")?;
    // a learns of it by a message, b from the entry, and each after a restart.
    let finished = w.mesh.node(c)?.newest(&job)?.ok_or("c decided it")?;
    let step = w.mesh.node_mut(a)?.finish(job.clone())?;
    let term = to(&step, &b_id)?.term().clone();
    let why = Declined::Finished(Box::new(finished));
    let _ = answer(&mut w, a, c, &Message::Declined { term, why })?;
    w.mesh.deliver(b, &entry)?;
    for who in [a, b, c] {
        w.mesh.restart(who)?;
        let known = w.mesh.node(who)?.newest(&job)?.ok_or("all know it")?;
        assert!(is_whole(&known.motion));
        let nodes = w.mesh.node(who)?.designated(&w.owner)?.ok_or("a list")?;
        assert_eq!(
            known.verify(w.owner, project, &nodes, ListVersion::FIRST),
            Ok(())
        );
    }
    // The next proposal and the next question carry it as the version below.
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, level(3)?, RecordVersion(2))?;
    let below = step.send.iter().find_map(|(_, message)| match message {
        Message::AskReads { below, .. } => below.as_deref(),
        _ => None,
    });
    assert!(is_whole(&below.ok_or("it asks what they read")?.motion));
    Ok(())
}
