//! Each signature of a voter names the start it was made in and its count
//! there. So a voter that was put back to an older copy of its disk can tell,
//! once it is shown one that this copy does not count. It votes no more under
//! the admission that it had.

#![allow(
    clippy::panic,
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::{collections::BTreeSet, num::NonZeroU64};

use myko_entry::{
    Act, Control, Entry, Finished, Leaf, Majors, Mark, Marked, Message, Motion, NodeId, Proof,
    RecordVersion,
};
use myko_journal::{Failure, Journal as _};
use myko_node::{Outcome as Learned, Step, Verdict, WriteError};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, relaxed};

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

fn answer(w: &mut World, who: Who, from: Who, message: &Message) -> Outcome<Step> {
    let from = w.mesh.node(from)?.id();
    let message = Message::decode(&message.encode())?;
    Ok(w.mesh.node_mut(who)?.answer(from, message)?)
}

/// Every mark in what a voter sends of its own.
fn marks_of(message: &Message) -> Vec<Mark> {
    let marked = match message {
        Message::Promised { promise, .. } => vec![promise.mark],
        Message::Voted { vote, .. } => vec![vote.mark],
        Message::Stated { said, .. } => said
            .reads
            .iter()
            .map(|(_, stated)| stated.mark)
            .chain(said.receipts.iter().map(|(statement, _)| statement.mark))
            .chain(said.acceptance.iter().map(|accepted| accepted.mark))
            .collect(),
        _ => Vec::new(),
    };
    marked.iter().filter_map(Marked::mark).collect()
}

/// How many signatures of the start of `mark` the disk of `who` counts.
fn counted(w: &World, who: Who, mark: &Mark) -> Outcome<Option<u64>> {
    let kept = w.mesh.node(who)?.journal().note(&mark.name())?;
    Ok(kept
        .map(|value| Mark::decode(&value))
        .transpose()?
        .map(|mark| mark.count.get()))
}

fn is_forgotten(step: &Step) -> bool {
    let is = |one: &Learned| matches!(one, Learned::Forgotten(_));
    step.outcomes.iter().any(is)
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
    let (mut asked, mut said, mut entry) = (Vec::new(), Vec::new(), None);
    while !step.send.is_empty() {
        let mut next = Step::default();
        for (_, message) in step.send.into_iter().filter(|(to, _)| *to == b_id) {
            asked.push(message.clone());
            for (_, message) in answer(w, b, a, &message)?.send {
                said.push(message.clone());
                let heard = answer(w, a, b, &message)?;
                next.send.extend(heard.send);
                for one in heard.outcomes {
                    if let Learned::Decided { mut entries, .. } = one {
                        entry = entries.pop();
                    }
                }
            }
        }
        step = next;
    }
    Ok((asked, said, entry.ok_or("it is not decided")?))
}

/// The newest decision that `at` holds.
fn newest(w: &World, at: Who) -> Outcome<Finished> {
    let node = w.mesh.node(at)?;
    let id = node.newest_decision(w.owner)?.0;
    Ok(node.finished(w.owner, &id)?.ok_or("a decision")?)
}

fn told(w: &World, above: Finished) -> Message {
    Message::Decisions {
        owner: w.owner,
        above: vec![above],
        more: false,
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
        let marks: Vec<_> = said.iter().flat_map(marks_of).collect();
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
        assert_eq!(w.mesh.node(b)?.forgotten(), None);
    }
    Ok(())
}

/// A proposal that comes again before the place is finished is voted for
/// again. That is a signature more.
#[test]
fn a_vote_given_again_is_counted_again() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let b_id = w.mesh.node(b)?.id();
    let project = w.project;
    let mut step = w
        .mesh
        .node_mut(a)?
        .decide(project, change("x")?, RecordVersion(1))?;
    let to_b = |step: Step| {
        let mut sent = step.send.into_iter().filter(|(to, _)| *to == b_id);
        sent.next().map(|(_, message)| message).ok_or("nothing")
    };
    step = answer(&mut w, b, a, &to_b(step)?)?;
    let proposal = to_b(answer(&mut w, a, b, &step.send[0].1)?)?;
    let first = answer(&mut w, b, a, &proposal)?;
    let again = answer(&mut w, b, a, &proposal)?;
    let (first, again) = (marks_of(&first.send[0].1)[0], marks_of(&again.send[0].1)[0]);
    assert_eq!(again.start, first.start);
    assert_eq!(again.count.get(), first.count.get() + 1);
    assert_eq!(counted(&w, b, &again)?, Some(again.count.get()));
    Ok(())
}

/// A voter is put back to a backup from before it promised, voted and said
/// what it reads. Whatever shows it one of those is named, and nothing is
/// signed for it.
/// It then votes, promises and states nothing, also after a restart, until a
/// new list names its new admission.
#[test]
fn a_restored_voter_is_told_by_its_own_signature() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (a_id, b_id) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let backup = w.mesh.snapshot(b)?;
    let (asked, said, entry) = decided(&mut w, [a, b], level(2)?, 1)?;
    let marks: Vec<_> = said
        .iter()
        .flat_map(marks_of)
        .map(|mark| Marked::from(mark).sealed())
        .collect();
    let finished = newest(&w, a)?;
    let mine = |all: &[Message], found: fn(&Message) -> bool| {
        let one = all.iter().find(|message| found(message)).cloned();
        one.ok_or("it was said")
    };
    let promised = mine(&said, |one| matches!(one, Message::Promised { .. }))?;
    let proposal = mine(&asked, |one| matches!(one, Message::Propose(_)))?;
    let shows = [
        // Its promise, in the proposal it voted for.
        proposal.clone(),
        // Its vote, in a finished decision.
        told(&w, finished.clone()),
        // Its promise, handed back.
        promised,
    ];
    for shown in shows {
        // The voter that was not put back knows all of it.
        let step = answer(&mut w, b, a, &shown)?;
        assert!(!is_forgotten(&step));
        assert_eq!(w.mesh.node(b)?.forgotten(), None);

        let now = w.mesh.snapshot(b)?;
        w.mesh.roll_back(b, backup.clone())?;
        let admission = w.mesh.node(b)?.admission();
        let step = answer(&mut w, b, a, &shown)?;
        let named = step.outcomes.iter().find_map(|one| match one {
            Learned::Forgotten(mark) => Some(*mark),
            _ => None,
        });
        let mark = named.ok_or_else(|| format!("{shown:?} is taken: {step:?}"))?;
        assert!(marks.contains(&mark.sealed()));
        // It says only where it stands, and its new admission with that.
        let now_has = w.mesh.node(b)?.admission();
        assert!(step.send.iter().all(|(_, one)| matches!(
            one,
            Message::Behind { admission, .. } if *admission == now_has
        )));
        assert_eq!(w.mesh.node(b)?.forgotten(), Some(mark));
        for _ in 0..2 {
            assert_ne!(w.mesh.node(b)?.admission(), admission);
            let step = answer(&mut w, b, a, &proposal)?;
            assert!(!step.send.iter().any(|(_, one)| !marks_of(one).is_empty()));
            let refused = w.mesh.node_mut(b)?.finish(w.owner);
            assert!(matches!(refused, Err(WriteError::NotAVoter)));
            w.mesh.restart(b)?;
        }
        w.mesh.roll_back(b, now)?;
    }

    // An entry stands on this node as on every other, and tells it as well.
    let now = w.mesh.snapshot(b)?;
    assert_eq!(w.mesh.deliver(c, &entry)?, Verdict::Accepted);
    assert_eq!(w.mesh.node(c)?.forgotten(), None);
    for is_handed in [true, false] {
        w.mesh.roll_back(b, backup.clone())?;
        assert_eq!(w.mesh.deliver(b, &entry)?, Verdict::Accepted);
        let mark = w.mesh.node(b)?.forgotten().ok_or("the entry shows it")?;
        assert!(marks.contains(&mark.sealed()));
        if is_handed {
            // It is handed the decision too, so it has nothing to ask for. It
            // tells its new admission all the same.
            let handed = told(&w, finished.clone());
            let step = answer(&mut w, b, a, &handed)?;
            w.mesh.carry_messages(b, step, &[a])?;
        }
        // The others list it anew, and it votes again. What the proposer heard
        // from it before does not count against the list.
        let nodes = [a, b, c].map(|who| (who, EVERY_ROLE));
        let mut listed = w.mesh.change_list(a, w.owner, &nodes, &[b, c])?;
        if listed.is_empty() {
            // The other one promised a higher round before.
            listed = w.mesh.change_list(a, w.owner, &nodes, &[b, c])?;
        }
        assert!(!listed.is_empty());
        if is_handed {
            decided(&mut w, [b, c], change("again")?, 1)?;
        }
    }
    w.mesh.roll_back(b, now)?;

    // A mark alone tells nothing. Anybody can write one.
    let mut votes = finished.proof.votes().to_vec();
    for vote in votes.iter_mut().filter(|vote| vote.voter == b_id) {
        let mut mark = vote.mark.mark().ok_or("a voter is shown it")?;
        mark.count = NonZeroU64::MAX;
        vote.mark = mark.into();
    }
    let forged = Finished {
        decision: finished.decision.clone(),
        proof: Proof::new(finished.proof.list, finished.proof.round, votes),
    };
    let lie = told(&w, forged);
    let step = w.mesh.node_mut(b)?.answer(a_id, lie)?;
    assert!(step.outcomes.is_empty() && step.send.is_empty());
    assert_eq!(w.mesh.node(b)?.forgotten(), None);
    Ok(())
}

/// The only voter keeps its count in the commit of the entry. Put back, it is
/// told by that entry.
#[test]
fn a_restored_sole_voter_is_told_by_its_entry() -> Outcome {
    let (mut w, [a]) = World::of(["a"])?;
    let backup = w.mesh.snapshot(a)?;
    let project = w.project;
    let mut step = w
        .mesh
        .node_mut(a)?
        .decide(project, change("x")?, RecordVersion(1))?;
    let Some(Learned::Decided {
        mut entries,
        finished,
    }) = step.outcomes.pop()
    else {
        return Err("it decides".into());
    };
    let entry = entries.pop().ok_or("one entry")?;
    let marked = finished.proof.votes()[0].mark;
    let mark = marked.mark().ok_or("its own")?;
    assert_eq!(counted(&w, a, &mark)?, Some(1));
    w.mesh.restart(a)?;
    w.mesh.deliver(a, &entry)?;
    assert_eq!(w.mesh.node(a)?.forgotten(), None);
    w.mesh.roll_back(a, backup)?;
    w.mesh.deliver(a, &entry)?;
    assert_eq!(
        w.mesh.node(a)?.forgotten().map(Marked::sealed),
        Some(marked.sealed())
    );
    Ok(())
}

/// A commit fails, or the node stops before it, and the signature is lost with
/// its count. Nothing had left, so nothing can show it, and the voter goes on.
#[test]
fn a_signature_that_never_left_is_no_rollback() -> Outcome {
    for failure in [Failure::Nothing, Failure::Everything] {
        for fails_at in 0..4 {
            let (mut w, [a, b, _]) = World::trio()?;
            let b_id = w.mesh.node(b)?.id();
            let project = w.project;
            let step = w
                .mesh
                .node_mut(a)?
                .decide(project, level(2)?, RecordVersion(1))?;
            // The promise, the statement, the vote, and the decision it is
            // told.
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
            assert_eq!(w.mesh.node(b)?.forgotten(), None, "{failure:?} {fails_at}");
        }
    }
    Ok(())
}

/// Wherever a level that was voted for goes, what the voters said goes with
/// it: in a promise, a proposal, a finished decision, an entry and a note.
/// So a proposer is never bound to a level that it cannot propose.
#[test]
fn a_level_never_travels_without_its_statements() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let b_id: NodeId = w.mesh.node(b)?.id();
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
    let is_whole = |leaves: &[Leaf]| {
        leaves.iter().all(|leaf| match &leaf.act {
            Act::Change(change) => {
                change.motion.levels().is_none() || change.motion.ready.len() == 2
            }
            _ => false,
        }) && !leaves.is_empty()
    };
    let step = w.mesh.node_mut(c)?.finish(w.owner)?;
    let (mut seen, mut entry) = (0, None);
    let mut wire: Vec<_> = step.send;
    while let Some((to, message)) = wire.pop() {
        if to != b_id {
            continue;
        }
        for (_, said) in answer(&mut w, b, c, &message)?.send {
            if let Message::Promised { kept, .. } = &said {
                let kept = kept.as_ref().ok_or("it shows its vote")?;
                assert!(is_whole(kept.leaves()));
                seen += 1;
            }
            let step = answer(&mut w, c, b, &said)?;
            for (to, message) in step.send {
                if let Message::Propose(proposal) = &message
                    && to == b_id
                {
                    assert!(is_whole(proposal.decision.leaves()));
                    seen += 1;
                }
                wire.push((to, message));
            }
            for one in step.outcomes {
                if let Learned::Decided {
                    finished,
                    mut entries,
                } = one
                {
                    assert!(is_whole(finished.decision.leaves()));
                    entry = entries.pop();
                }
            }
        }
    }
    assert_eq!(seen, 2);
    let entry = entry.ok_or("c finishes it")?;
    // a learns of it by a message, b from the entry, and each after a restart.
    let lesson = told(&w, newest(&w, c)?);
    let _ = answer(&mut w, a, c, &lesson)?;
    w.mesh.deliver(b, &entry)?;
    for who in [a, b, c] {
        w.mesh.restart(who)?;
        let known = newest(&w, who)?;
        assert!(is_whole(known.decision.leaves()));
        let nodes = w.mesh.node(who)?.designated(&w.owner)?.ok_or("a list")?;
        let founding = myko_entry::DecisionId::founding(&w.owner);
        assert_eq!(known.verify(founding, &nodes), Ok(()));
    }
    Ok(())
}
