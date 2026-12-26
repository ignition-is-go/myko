//! What a strict record means to the nodes that hold it, and to an operator.
//! How they are decided, in any order of messages, is in `sequences.rs`.

#![allow(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

use std::{cell::Cell, rc::Rc, sync::Arc};

use myko_entry::{
    ChainId, Content, Control, Delivery, Entry, EntryId, Finished, FoundPrincipal, Keypair, Link,
    Majors, Member, Message, Motion, NodeId, NodeList, Opens, Place, PrincipalId, PublicKey,
    Receipt, RecordId, RecordVersion, Roles, Root, Round, Sequence, Signature, Signer, Signs,
    Starts, Term, WallTime,
};
use myko_journal::{Journal, JournalError, MemoryJournal, Note, Record};
use myko_node::{
    Build, Clock, Draft, Entropy, Env, Identity, Node, Outcome as Learned, Refusal, Shown, Step,
    Verdict, WriteError,
};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Who, World, decided as decision_of, head_of, named, note, relaxed,
};

const JOB: &str = "job";
const HOLDER: &str = "holder";

const LAMPS: &str = "proof-slice-lamps";

const RECEIPTS: Roles = Roles {
    signs: Signs::Receipts,
    hosts_proof_page: false,
};

fn holds(who: &str) -> Outcome<Draft> {
    relaxed(JOB, HOLDER, who.as_bytes())
}

fn numbered(version: u64) -> Outcome<Motion> {
    Ok(Motion::from(&holds(&version.to_string())?))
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
    let draft = holds(who)?;
    let version = RecordVersion(version);
    let step = w
        .mesh
        .node_mut(by)?
        .decide(w.project, Motion::from(&draft), version)?;
    let learned = w.mesh.carry_messages(by, step, voters)?;
    match decision_of(&learned, w.project, &draft, Some(version)) {
        Some((_, Some(entry))) => Ok(entry),
        _ => Err(format!("not decided: {learned:?}").into()),
    }
}

/// The finished decision and the entries of the last one in `learned`.
fn last_decided(learned: Vec<Learned>) -> Outcome<(Finished, Vec<Entry>)> {
    let mut found = Err(format!("nothing is decided: {learned:?}").into());
    for one in learned {
        if let Learned::Decided { finished, entries } = one {
            found = Ok((*finished, entries));
        }
    }
    found
}

/// The only change of a record in a decision.
fn motion_of(finished: &Finished) -> Outcome<(RecordVersion, Motion)> {
    match finished.decision.leaves() {
        [leaf] => match &leaf.act {
            myko_entry::Act::Change(change) => Ok((change.version, change.motion.clone())),
            other => Err(format!("another act: {other:?}").into()),
        },
        leaves => Err(format!("{} changes", leaves.len()).into()),
    }
}

/// A proposer stops after one voter signed. Every voter that voted shows
/// what waits, for whom, and since when, also after a restart. Another
/// proposer finishes it without wanting anything itself, and then nothing
/// waits.
#[test]
fn a_half_decided_version_is_seen_and_finished_by_another() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (project, job, owner) = (w.project, record(w.project)?, w.owner);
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
    let waiting = w.mesh.node(a)?.waiting()?;
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].wanted, [job]);
    assert_eq!(waiting[0].voted, None);
    assert_eq!(waiting[0].missing.len(), 2);
    let ask = step
        .send
        .into_iter()
        .find(|(to, _)| *to == b_id)
        .ok_or("it asks b")?;
    let promise = w.mesh.node_mut(b)?.answer(a_id, ask.1)?;
    assert!(w.mesh.node(b)?.waiting()?.is_empty(), "b voted for nothing");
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
        let waiting = w.mesh.node(who)?.waiting()?;
        assert_eq!(waiting.len(), 1);
        let one = &waiting[0];
        assert_eq!(one.owner, owner);
        assert_eq!(one.below, myko_entry::DecisionId::founding(&owner));
        let voted = one.voted.as_ref().ok_or("it voted")?;
        assert!(matches!(&voted.leaves()[0].act,
            myko_entry::Act::Change(change) if change.motion == motion));
        assert_eq!(one.since, WallTime(since));
        assert_eq!(one.round.ok_or("a round")?.proposer, a_id);
        assert_eq!(one.answered, [w.mesh.node(who)?.id()]);
        assert_eq!(one.missing.len(), 2);
        assert!(one.missing.contains(&c_id));
    }
    // a stays down. c only wants what is there to be finished.
    let step = w.mesh.node_mut(c)?.finish(owner)?;
    let learned = w.mesh.carry_messages(c, step, &[b])?;
    let (finished, entries) = last_decided(learned)?;
    assert_eq!(motion_of(&finished)?, (RecordVersion(1), motion));
    let step = w.mesh.node_mut(a)?.catch_up(owner)?;
    w.mesh.carry_messages(a, step, &[b, c])?;
    for who in [a, b] {
        w.mesh.deliver(who, &entries[0])?;
    }
    for who in [a, b, c] {
        assert!(w.mesh.node(who)?.waiting()?.is_empty());
        assert_eq!(shown(&w, who)?, value("a"));
        assert!(w.mesh.node_mut(who)?.uncarried()?.is_empty());
    }
    // With nothing left half decided, the place is finished with nothing in
    // it, and no entry carries that.
    let step = w.mesh.node_mut(c)?.finish(owner)?;
    let learned = w.mesh.carry_messages(c, step, &[a, b])?;
    let (finished, entries) = last_decided(learned)?;
    assert_eq!(finished.decision.leaves(), []);
    assert!(entries.is_empty());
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
    let learned = w.mesh.carry_messages(a, step, &[b, c])?;
    let one = last_decided(learned)?.1.remove(0);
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
    // a can still have a version decided. Another voter carries it.
    let step =
        w.mesh
            .node_mut(a)?
            .decide(project, Motion::from(&holds("a again")?), RecordVersion(2))?;
    let learned = w.mesh.carry_messages(a, step, &[b, c])?;
    let (finished, entries) = last_decided(learned)?;
    assert!(entries.is_empty(), "a cannot carry it");
    w.mesh.restart(a)?;
    let id = finished.decision.id();
    assert_eq!(w.mesh.node(a)?.newest_decision(w.owner)?.0, id);
    assert_eq!(w.mesh.node(a)?.finished(w.owner, &id)?, Some(finished));
    assert_eq!(w.mesh.node_mut(a)?.uncarried()?, [id]);
    let two = w.mesh.node_mut(b)?.carry(&id)?.remove(0);
    for who in [a, c] {
        w.mesh.deliver(who, &two)?;
        assert_eq!(shown(&w, who)?, value("a again"));
    }
    Ok(())
}

/// A vote comes to its proposer after others finished that place and the one
/// after it. The proposer learned both, and the vote changes nothing.
#[test]
fn a_vote_that_comes_too_late_is_no_error() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let (a_id, b_id) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let to_b = |step: Step| {
        let mut sent = step.send.into_iter().filter(|(to, _)| *to == b_id);
        sent.next().map(|(_, message)| message).ok_or("nothing")
    };
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, Motion::from(&holds("a")?), RecordVersion(1))?;
    let promise = w.mesh.node_mut(b)?.answer(a_id, to_b(step)?)?;
    let step = w
        .mesh
        .node_mut(a)?
        .answer(b_id, promise.send[0].1.clone())?;
    let late = w.mesh.node_mut(b)?.answer(a_id, to_b(step)?)?;

    let step = w.mesh.node_mut(c)?.finish(w.owner)?;
    let learned = w.mesh.carry_messages(c, step, &[b])?;
    let (first, one) = last_decided(learned)?;
    let two = decided(&mut w, c, &[b], "c", 2)?;
    let step = w.mesh.node_mut(a)?.catch_up(w.owner)?;
    let learned = w.mesh.carry_messages(a, step, &[b, c])?;
    assert_eq!(last_decided(learned)?.0.decision, first.decision);
    for entry in [&one[0], &two] {
        assert_eq!(w.mesh.deliver(a, entry)?, Verdict::Accepted);
    }
    let step = w.mesh.node_mut(a)?.answer(b_id, late.send[0].1.clone())?;
    assert!(step.send.is_empty() && step.outcomes.is_empty());
    // It goes on from version 2.
    assert_eq!(shown(&w, a)?, value("c"));
    // Its round is below theirs, so the first try only brings it up.
    let mut last = Err("not tried".into());
    for _ in 0..3 {
        last = decided(&mut w, a, &[a, b, c], "a again", 3);
        if last.is_ok() {
            break;
        }
    }
    last?;
    assert_eq!(shown(&w, a)?, value("a again"));
    Ok(())
}

/// The only voter's own chain is forked, so it cannot write. It decides all
/// the same, keeps the finished version on disk, and another node carries it.
#[test]
fn a_sole_voter_whose_chain_is_forked_decides() -> Outcome {
    let (mut w, [a, b]) = World::with([("a", EVERY_ROLE), ("b", RECEIPTS)])?;
    let project = w.project;
    let first = w.mesh.write(a, project, "other", "title", b"1")?;
    w.mesh.write(a, project, "other", "title", b"2")?;
    let change = w
        .mesh
        .change(a, w.owner, relaxed("other", "title", b"3")?)?;
    let twin = w.mesh.forge_at(
        a,
        Place::Next(Link::after(&head_of(&first)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    w.mesh.deliver(a, &twin)?;
    w.mesh.deliver(b, &first)?;
    for (version, who) in [(1, "one"), (2, "two")] {
        let step = w.mesh.node_mut(a)?.decide(
            project,
            Motion::from(&holds(who)?),
            RecordVersion(version),
        )?;
        assert!(step.send.is_empty());
        let (finished, entries) = last_decided(step.outcomes)?;
        assert!(entries.is_empty());
        w.mesh.restart(a)?;
        let id = finished.decision.id();
        assert_eq!(w.mesh.node(a)?.newest_decision(w.owner)?.0, id);
        // Only a voter may bring a decision out, and b is told of it.
        let told = Message::Decisions {
            owner: w.owner,
            above: vec![finished],
            more: false,
        };
        let from = w.mesh.node(a)?.id();
        let _ = w.mesh.node_mut(b)?.answer(from, told)?;
        let entry = w.mesh.node_mut(b)?.carry(&id)?.remove(0);
        assert_eq!(shown(&w, b)?, value(who));
        w.mesh.deliver(a, &entry)?;
        assert_eq!(shown(&w, a)?, value(who));
        assert!(w.mesh.node_mut(a)?.uncarried()?.is_empty());
    }
    Ok(())
}

/// Only the voters replace what they decided. So a migration writes no new
/// form of it, the level rises all the same, and it is shown in its old form.
#[test]
fn a_migration_leaves_a_decided_value_to_the_voters() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (project, package) = (w.project, note().package);
    let build = |newest| Build::storing().reading(&package, newest);
    w.mesh.install(
        a,
        build(2).upgrading(
            &package,
            1,
            Arc::new(|_, _, value| Some(value.to_ascii_uppercase())),
        ),
    )?;
    w.mesh.install(b, build(2))?;
    decided(&mut w, a, &[a, b, c], "a", 1)?;
    w.mesh.write(a, project, "other", "title", b"own")?;
    let run = w.mesh.node_mut(a)?.migrate(project, &package, 2)?;
    assert_eq!(run.values.len(), 1, "only the relaxed value is migrated");
    w.mesh.raise(a, project, &[(&package, 2)])?;
    assert_eq!(
        shown(&w, a)?,
        Shown::Older {
            value: b"a".to_vec(),
            major: 1
        }
    );
    assert_eq!(
        w.mesh.shown(a, project, "other", "title")?,
        Shown::Value(b"OWN".to_vec())
    );
    Ok(())
}

/// Two nodes may carry one decision. The later copy of a version that a
/// newer one replaced is refused, and it changes nothing for the first.
#[test]
fn a_late_copy_of_an_old_version_is_refused() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let one = decided(&mut w, a, &[a, b, c], "a", 1)?;
    let first = w.mesh.node(c)?.newest_decision(w.owner)?.0;
    // c holds the decision and no entry of it, and says it again. The copy
    // that is lowest in its chain is the one that counts, so that every node
    // picks the same.
    for _ in 0..4 {
        let own = w.mesh.write(c, project, "other", "title", b"own")?;
        w.mesh.deliver(b, &own)?;
    }
    let copy = w.mesh.node_mut(c)?.carry(&first)?.remove(0);
    let two = decided(&mut w, a, &[a, b, c], "b", 2)?;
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
/// fork, each under its own list, and that is no majority. Two that signed under
/// the list before it changed are one, also after the change.
#[test]
fn receipts_under_different_lists_never_add_up() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let reader = w.mesh.start("reader")?;
    let other_reader = w.mesh.start("another reader")?;
    w.join(reader)?;
    w.join(other_reader)?;
    let project = w.project;
    let first = w.mesh.write(c, project, "note", "title", b"1")?;
    let covered = w.mesh.write(c, project, "note", "title", b"2")?;
    let change = w.mesh.change(c, w.owner, relaxed("note", "title", b"3")?)?;
    let twin = w.mesh.forge_at(
        c,
        Place::Next(Link::after(&head_of(&first)?).ok_or("the chain is full")?),
        &Content::Change(Box::new(change)),
    )?;
    for who in [a, b] {
        w.mesh.deliver(who, &first)?;
        w.mesh.deliver(who, &covered)?;
    }
    let one = w.mesh.receipt(a, project)?;
    let same = w.mesh.receipt(b, project)?;
    let founding = myko_entry::DecisionId::founding(&w.owner);
    // The voters change the list, and it names the same voters.
    let members = [
        (a, EVERY_ROLE),
        (b, EVERY_ROLE),
        (c, EVERY_ROLE),
        (reader, RECEIPTS),
    ];
    let changed = w
        .mesh
        .change_list(a, w.owner, &members, &[b, c, reader, other_reader])?;
    assert!(!changed.is_empty());
    let next = w.mesh.list_known(reader, w.owner)?;
    assert_ne!(next, founding);
    // Another first receipt of b, under the new list.
    let receipt = Receipt::new(
        w.owner,
        next,
        w.mesh.node(b)?.id(),
        vec![head_of(&covered)?],
        WallTime(1),
    )
    .ok_or("one chain")?;
    let opens = Place::First {
        key: w.mesh.node(b)?.key(),
        opens: Opens::Under(project),
    };
    let other = w.mesh.forge_at(b, opens, &Content::Receipt(receipt))?;
    for (reader, of_b, holds) in [(reader, &other, false), (other_reader, &same, true)] {
        for entry in [&first, &covered, &twin, &one, of_b] {
            w.mesh.deliver(reader, entry)?;
        }
        let standing = w.mesh.node(reader)?.standing_of(&covered.header().id());
        let verdict = standing.ok_or("held")?.verdict;
        assert_eq!(verdict == Verdict::Accepted, holds, "{verdict:?}");
    }
    Ok(())
}

fn term_of(message: &Message) -> Outcome<Term> {
    match message {
        Message::Prepare { term, .. }
        | Message::Promised { term, .. }
        | Message::Voted { term, .. }
        | Message::Outranked { term, .. } => Ok(*term),
        Message::Propose(proposal) => Ok(proposal.term),
        other => Err(format!("no term: {other:?}").into()),
    }
}

/// Only a voter asks for a decision, and nobody else is answered.
#[test]
fn only_voters_take_part() -> Outcome {
    let (mut w, [a, b, _, outsider]) = World::with([
        ("a", EVERY_ROLE),
        ("b", EVERY_ROLE),
        ("c", EVERY_ROLE),
        ("d", RECEIPTS),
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
        assert!(answer.send.is_empty() && answer.outcomes.is_empty());
    }
    let from = w.mesh.node(a)?.id();
    let answer = w.mesh.node_mut(outsider)?.answer(from, ask.clone())?;
    assert!(answer.send.is_empty() && answer.outcomes.is_empty());
    // Nor may a node that is no voter ask in a round of its own, or decline.
    let stranger = w.mesh.node(outsider)?.id();
    let term = term_of(&ask)?;
    let mut own = term;
    own.round.proposer = stranger;
    let above = Round {
        number: own.round.number + 1,
        ..own.round
    };
    let prepare = Message::Prepare {
        term: own,
        finished: myko_entry::DecisionId::founding(&w.owner),
    };
    let declined = Message::Outranked {
        term,
        own: Some(above),
    };
    for (to, message) in [(b, prepare), (a, declined)] {
        let answer = w.mesh.node_mut(to)?.answer(stranger, message)?;
        assert!(answer.send.is_empty() && answer.outcomes.is_empty());
    }
    Ok(())
}

/// A decision names what changed under every root of the owner, so only who
/// voted on a place, or is about to, may have it. A voter that was taken off
/// is owed what was decided while it was one.
#[test]
fn decisions_go_to_voters_alone() -> Outcome {
    let (mut w, [a, b, c, outsider]) = World::with([
        ("a", EVERY_ROLE),
        ("b", EVERY_ROLE),
        ("c", EVERY_ROLE),
        ("d", RECEIPTS),
    ])?;
    decided(&mut w, a, &[a, b], "first", 1)?;
    let two = [(a, EVERY_ROLE), (b, EVERY_ROLE)];
    assert!(!w.mesh.change_list(a, w.owner, &two, &[a, b])?.is_empty());
    decided(&mut w, a, &[a, b], "second", 2)?;
    for (who, brought) in [(b, 3), (c, 2), (outsider, 0)] {
        let from = w.mesh.node(who)?.id();
        let asked = Message::Behind {
            owner: w.owner,
            finished: myko_entry::DecisionId::founding(&w.owner),
            admission: w.mesh.node(who)?.admission(),
        };
        let step = w.mesh.node_mut(a)?.answer(from, asked)?;
        let above: usize = step
            .send
            .iter()
            .map(|(_, message)| match message {
                Message::Decisions { above, .. } => above.len(),
                _ => 0,
            })
            .sum();
        assert_eq!(above, brought);
    }
    // It waits for votes now, and `c` may have no more. Shown the proposal, `c`
    // would only ask again.
    let (owner, root) = (w.owner, w.project);
    let motion = Motion::from(&holds("third")?);
    let taken_off = w.mesh.node(c)?.id();
    let admission = w.mesh.node(c)?.admission();
    let node = w.mesh.node_mut(a)?;
    let list = node.newest_list_of(&owner)?.ok_or("the owner")?.0;
    let step = node.decide(root, motion, RecordVersion(3))?;
    assert!(matches!(step.send[..], [(_, Message::Propose(_))]));
    let asked = Message::Behind {
        owner,
        finished: list,
        admission,
    };
    assert_eq!(node.answer(taken_off, asked)?.send, []);
    Ok(())
}

/// A voter that is far above a proposer says so, and the proposer believes no
/// number it is told. It goes up by one for each try until its number is
/// above the voter's, also when it is stopped in between.
#[test]
fn a_proposer_goes_up_by_one_number_for_each_try() -> Outcome {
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
    for number in 1..=3 {
        let node = w.mesh.node_mut(c)?;
        let ask = asks(&node.decide(project, motion.clone(), version)?, second)?;
        assert_eq!(term_of(&ask)?.round.number, number);
        let _ = w.mesh.node_mut(b)?.answer(third, ask)?;
    }
    let (mut tries, mut is_restarted) = (0, false);
    loop {
        tries += 1;
        let node = w.mesh.node_mut(a)?;
        let ask = asks(&node.decide(project, motion.clone(), version)?, second)?;
        assert_eq!(term_of(&ask)?.round.number, tries);
        let answer = asks(&w.mesh.node_mut(b)?.answer(first, ask)?, first)?;
        if matches!(answer, Message::Promised { .. }) {
            break;
        }
        // The answer names the highest number there is. The voter lies.
        let Message::Outranked { term, .. } = answer else {
            return Err("it declines".into());
        };
        let own = Round {
            number: u64::MAX,
            proposer: third,
        };
        let lie = Message::Outranked {
            term,
            own: Some(own),
        };
        let step = w.mesh.node_mut(a)?.answer(second, lie)?;
        assert_eq!(step.outcomes, [Learned::Outranked(own)]);
        assert!(step.send.is_empty());
        if tries == 2 && !is_restarted {
            is_restarted = true;
            // Its own round is on its disk, so it goes on from there.
            w.mesh.restart(a)?;
        }
        assert!(tries < 5);
    }
    let is_third_above = third > first;
    assert_eq!(tries, if is_third_above { 4 } else { 3 });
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
    let decided = |step: &Step| motion_of(&last_decided(step.outcomes.clone())?.0);
    assert_eq!(decided(&step)?, (RecordVersion(1), theirs));
    // It hands the decision over before it proposes above it.
    for (to, message) in step.send {
        if to == second {
            let answer = w.mesh.node_mut(b)?.answer(first, message)?;
            if let Some((_, answer)) = answer.send.into_iter().next() {
                let step = w.mesh.node_mut(a)?.answer(second, answer)?;
                assert_eq!(decided(&step)?, (RecordVersion(2), own));
                return Ok(());
            }
        }
    }
    Err("it goes on to its own".into())
}

/// Whoever brings a finished decision, a node takes it only with its proof,
/// and only as the next one of its owner's sequence.
#[test]
fn a_finished_decision_from_another_is_checked() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (project, owner) = (w.project, w.owner);
    let from = w.mesh.node(b)?.id();
    let founding = myko_entry::DecisionId::founding(&owner);
    let finished = |w: &World, value: &str, voters: &[Who]| -> Outcome<Finished> {
        let leaf = w
            .mesh
            .leaf(b, owner, project, &holds(value)?, RecordVersion(1))?;
        let decision = w.mesh.next_decision(b, owner, vec![leaf])?;
        let proof = w.mesh.proof(b, &decision, founding, voters)?;
        Ok(Finished { decision, proof })
    };
    let one = finished(&w, "a", &[b, c])?;
    // The votes are for another decision.
    let mut other = finished(&w, "b", &[b, c])?;
    other.proof = one.proof.clone();
    // It lies above a decision that nobody holds.
    let mut higher = finished(&w, "c", &[b, c])?;
    higher.decision = myko_entry::Decision::new(
        owner,
        founding,
        one.decision.id(),
        myko_entry::Salt([1; 32]),
        higher.decision.leaves().to_vec(),
    )
    .ok_or("one change")?;
    higher.proof = w.mesh.proof(b, &higher.decision, founding, &[b, c])?;
    for (told, is_taken) in [
        (finished(&w, "a", &[b])?, false),
        (other, false),
        (higher, false),
        (one, true),
    ] {
        let id = told.decision.id();
        let message = Message::Decisions {
            owner,
            above: vec![told],
            more: false,
        };
        let step = w.mesh.node_mut(a)?.answer(from, message)?;
        assert_eq!(!step.outcomes.is_empty(), is_taken);
        let newest = w.mesh.node(a)?.newest_decision(owner)?.0;
        assert_eq!(newest == id, is_taken);
    }
    Ok(())
}

/// A motion is asked for in the shape of the root's level. When it is half
/// decided and another raises the level, it comes first in the sequence, in
/// the shape it was voted in. One that nobody voted for is not decided in its
/// old shape after that.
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
    let old = Motion::from(&holds("a")?);
    let (a_id, b_id) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let to_b = |step: Step| {
        let mut sent = step.send.into_iter().filter(|(to, _)| *to == b_id);
        sent.next().map(|(_, message)| message).ok_or("nothing")
    };
    let step = w
        .mesh
        .node_mut(a)?
        .decide(project, old.clone(), RecordVersion(1))?;
    let promise = w.mesh.node_mut(b)?.answer(a_id, to_b(step)?)?;
    let step = w
        .mesh
        .node_mut(a)?
        .answer(b_id, promise.send[0].1.clone())?;
    let _ = w.mesh.node_mut(b)?.answer(a_id, to_b(step)?)?;
    // b voted, and its vote is lost. It wants the level, and finishes the
    // version first.
    let raise = w.mesh.raise(b, project, &[(&note().package, 2)])?;
    for chain in w.mesh.snapshot(b)?.chains()? {
        for who in [a, c] {
            w.mesh.relay(b, who, &chain, None)?;
        }
    }
    assert_eq!(w.mesh.deliver(a, &raise)?, Verdict::Duplicate);
    let again = w.mesh.node_mut(a)?.decide(project, old, RecordVersion(2));
    assert!(matches!(again, Err(WriteError::Level(_))), "{again:?}");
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
    let learned = w.mesh.carry_messages(a, step, &[b, c])?;
    last_decided(learned)?;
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
            let node = Node::open(
                Identity::first(Pen {
                    key: Keypair::from_seed(&[voter; 32]),
                    signed: Rc::clone(&signed),
                }),
                Disk {
                    inner: MemoryJournal::new(),
                    commits: Rc::clone(&commits),
                    is_full: Rc::clone(&is_full),
                },
                Build::opaque().reading(LAMPS, 9),
                Env {
                    clock: Box::new(Still),
                    entropy: Box::new(Still),
                },
            )?;
            members.push(Member {
                node: node.id(),
                key: key.public(),
                roles: EVERY_ROLE,
                admission: node.admission(),
            });
            nodes.push(node);
        }
        let (owner, first) = nodes[0].found_principal(FoundPrincipal {
            nodes: NodeList::new(members)?,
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
    fn decide(&mut self, version: u64, motion: Motion) -> Outcome<Cost> {
        let (signed, commits) = (self.signed.get(), self.commits.get());
        let mut step = self.nodes[0].decide(self.root, motion, RecordVersion(version))?;
        let first = self.nodes[0].id();
        let (mut trips, mut messages) = (0, 0);
        let mut learned = step.outcomes;
        let others = self.nodes.len().div_ceil(2).saturating_sub(1);
        // A trip is what the first node has to say at once, and the answers.
        while !step.send.is_empty() {
            let mut answers = Vec::new();
            let mut is_asked = false;
            for (to, message) in step.send {
                let at = self.nodes.iter().position(|node| node.id() == to);
                let at = at.ok_or("a stranger")?;
                if at <= others {
                    messages += 1;
                    let answer = self.nodes[at].answer(first, message)?;
                    is_asked |= !answer.send.is_empty();
                    answers.extend(answer.send.into_iter().map(|(_, one)| (to, one)));
                }
            }
            trips += u64::from(is_asked);
            assert!(trips < 100, "it asks without end");
            step.send = Vec::new();
            for (from, answer) in answers {
                messages += 1;
                let next = self.nodes[0].answer(from, answer)?;
                step.send.extend(next.send);
                learned.extend(next.outcomes);
            }
        }
        last_decided(learned)?;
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
    let level = |version: u64| -> Outcome<_> {
        let (ty, subject) = Control::levels();
        let majors = [(LAMPS.into(), u32::try_from(version)?)].into();
        let majors = Majors::new(majors).ok_or("a package")?;
        Ok(Motion {
            ty,
            subject,
            edit: majors.edit().ok_or("an edit")?,
            ready: Vec::new(),
        })
    };
    for (voters, first, next) in [
        (1, cost(2, 0, 0, 1), cost(2, 0, 0, 1)),
        (3, cost(5, 2, 5, 6), cost(3, 1, 3, 4)),
        (5, cost(7, 2, 10, 9), cost(4, 1, 6, 6)),
    ] {
        let mut counted = Counted::new(voters)?;
        assert_eq!(counted.decide(1, numbered(1)?)?, first, "{voters} voters");
        assert_eq!(counted.decide(2, numbered(2)?)?, next, "{voters} voters");
        // Its admission, the count of its signatures, its round and its two
        // decisions. A proposer of several keeps its vote as well.
        let notes = counted.nodes[0].journal().notes()?;
        assert_eq!(notes.len(), if voters == 1 { 5 } else { 6 });
    }
    // Each voter of the majority signs what it reads as well, for each change
    // anew.
    for (voters, first, next) in [
        (1, cost(3, 0, 0, 1), cost(3, 0, 0, 1)),
        (3, cost(7, 2, 7, 7), cost(5, 2, 5, 5)),
        (5, cost(10, 2, 14, 11), cost(7, 2, 10, 8)),
    ] {
        let mut counted = Counted::new(voters)?;
        let both = (counted.decide(1, level(1)?)?, counted.decide(2, level(2)?)?);
        assert_eq!(both, (first, next), "{voters} voters");
    }
    Ok(())
}

/// The numbers of the rounds that `messages` ask for.
fn asks(messages: &[(NodeId, Message)]) -> Vec<u64> {
    messages
        .iter()
        .filter_map(|(_, message)| match message {
            Message::Prepare { term, .. } => Some(term.round.number),
            _ => None,
        })
        .collect()
}

impl Counted {
    fn owner(&self) -> Outcome<PrincipalId> {
        Ok(self.nodes[0].owner_of(&self.root)?.ok_or("the owner")?)
    }

    fn prepare(&self, number: u64, proposer: NodeId) -> Outcome<Message> {
        let owner = self.owner()?;
        let list = myko_entry::DecisionId::founding(&owner);
        Ok(Message::Prepare {
            term: Term {
                owner,
                list,
                round: Round { number, proposer },
            },
            finished: list,
        })
    }
}

/// Two voters of three are up, one with a round of number 5 and one with a
/// round of number 1. They decide, whichever of them proposes. The one ahead
/// asks the other for each number between, in one try. The one behind goes up
/// by one number for each try.
#[test]
fn a_voter_far_behind_is_brought_up_and_the_two_decide() -> Outcome {
    for (by, tries, trips) in [(0, 1, 7), (1, 5, 6)] {
        let mut counted = Counted::new(3)?;
        let third = counted.nodes[2].id();
        for (at, highest) in [(0, 5), (1, 1)] {
            for number in 1..=highest {
                let prepare = counted.prepare(number, third)?;
                let answer = counted.nodes[at].answer(third, prepare)?;
                assert!(matches!(answer.send[0].1, Message::Promised { .. }));
            }
        }
        let other = 1 - by;
        let ids = [0, 1].map(|at| counted.nodes[at].id());
        let motion = Motion::from(&holds("a")?);
        let (mut tried, mut there_and_back, mut asked) = (0, 0, Vec::new());
        let decided = 'tries: loop {
            tried += 1;
            assert!(tried <= tries, "it is not decided");
            let mut step =
                counted.nodes[by].decide(counted.root, motion.clone(), RecordVersion(1))?;
            loop {
                step.send.retain(|(to, _)| *to == ids[other]);
                if let Ok((finished, _)) = last_decided(step.outcomes.clone()) {
                    break 'tries finished;
                }
                let Some((_, message)) = step.send.first().cloned() else {
                    break;
                };
                asked.extend(asks(&step.send));
                there_and_back += 1;
                assert!(there_and_back <= trips, "it asks without end: {asked:?}");
                let answer = counted.nodes[other].answer(ids[by], message)?;
                let (_, answer) = answer.send.into_iter().next().ok_or("no answer")?;
                step = counted.nodes[by].answer(ids[other], answer)?;
            }
        };
        assert_eq!((tried, there_and_back), (tries, trips), "proposer {by}");
        assert_eq!(motion_of(&decided)?.1, motion);
        assert_eq!(decided.proof.round.number, 6);
        let all: &[u64] = if by == 0 {
            &[6, 2, 3, 4, 5, 6]
        } else {
            &[2, 3, 4, 5, 6]
        };
        assert_eq!(asked, all);
    }
    Ok(())
}

/// A voter that asks to finish what others left, when nothing was left,
/// finishes the place with nothing in it, since another voter may wait for
/// that. Its try is over then and waits for nobody. A sole voter that waits
/// for nothing decides nothing.
#[test]
fn a_try_with_nothing_to_finish_is_over() -> Outcome {
    let mut counted = Counted::new(3)?;
    counted.decide(1, numbered(1)?)?;
    let owner = counted.owner()?;
    let place = counted.nodes[0].newest_decision(owner)?.0;
    let mut wire: std::collections::VecDeque<_> = counted.nodes[1]
        .finish(owner)?
        .send
        .into_iter()
        .map(|(to, message)| (counted.nodes[1].id(), to, message))
        .collect();
    while let Some((from, to, message)) = wire.pop_front() {
        let Some(node) = counted.nodes[..2].iter_mut().find(|node| node.id() == to) else {
            continue;
        };
        let step = node.answer(from, message)?;
        wire.extend(step.send.into_iter().map(|(next, one)| (to, next, one)));
    }
    for node in &counted.nodes[..2] {
        let newest = node.newest_decision(owner)?.0;
        let finished = node.finished(owner, &newest)?.ok_or("it is held")?;
        assert_eq!(finished.decision.below(), place);
        assert_eq!(finished.decision.leaves(), []);
        assert_eq!(node.waiting()?, []);
    }
    let mut alone = Counted::new(1)?;
    let owner = alone.owner()?;
    let before = alone.commits.get();
    let step = alone.nodes[0].finish(owner)?;
    assert_eq!(step.outcomes, [Learned::Nothing]);
    assert_eq!(alone.commits.get(), before);
    Ok(())
}

/// A sole voter that waits to put a second voter on the list is asked for a
/// change too. With the new list it begins a round of that list for the change,
/// and it stays in that round.
#[test]
fn a_sole_voter_stays_in_the_round_that_it_begins_with_a_new_list() -> Outcome {
    let mut counted = Counted::new(1)?;
    let mut second = Counted::new(2)?.nodes.pop().ok_or("a second node")?;
    let owner = counted.owner()?;
    let first = &mut counted.nodes[0];
    let (root, one, two) = (counted.root, first.id(), second.id());
    for record in myko_proof_slice::Disk::everything(&first.journal().inner)? {
        second.receive(&record.delivery().encode())?;
    }
    let members = [&*first, &second].map(|node| Member {
        node: node.id(),
        key: node.key(),
        roles: EVERY_ROLE,
        admission: node.admission(),
    });
    let mut step = first.change_list(owner, NodeList::new(members.into())?)?;
    // It decides one thing at a time, and the list comes first.
    let waits = first.decide(root, numbered(1)?, RecordVersion(1))?;
    assert_eq!(waits.outcomes, []);
    let list = loop {
        let listed = step.outcomes.iter().find_map(|one| match one {
            Learned::Decided { finished, .. } => finished.decision.list().map(|_| finished),
            _ => None,
        });
        if let Some(finished) = listed {
            break finished.decision.id();
        }
        let (_, message) = step.send.first().cloned().ok_or("it asks for nothing")?;
        let answer = second.answer(one, message)?;
        let (_, answer) = answer.send.into_iter().next().ok_or("no answer")?;
        step = first.answer(two, answer)?;
    };
    let asks_of_the_new_list = |(_, message): &(NodeId, Message)| matches!(message, Message::Prepare { term, .. } if term.list == list);
    assert!(step.send.iter().any(asks_of_the_new_list));
    let prepare = Message::Prepare {
        term: Term {
            owner,
            list,
            round: Round {
                number: 2,
                proposer: two,
            },
        },
        finished: list,
    };
    let answer = first.answer(two, prepare)?;
    assert!(matches!(answer.send[..], [(_, Message::Promised { .. })]));
    Ok(())
}

/// Messages overtake each other. A node that is told a decision before the
/// ones below it asks for those.
#[test]
fn a_node_that_is_told_the_second_decision_first_asks_for_both() -> Outcome {
    let mut counted = Counted::new(3)?;
    counted.decide(1, numbered(1)?)?;
    counted.decide(2, numbered(2)?)?;
    let owner = counted.owner()?;
    let newest = counted.nodes[0].newest_decision(owner)?.0;
    let finished = counted.nodes[0]
        .finished(owner, &newest)?
        .ok_or("it is held")?;
    let (one, last) = (counted.nodes[0].id(), counted.nodes[2].id());
    let told = Message::Decisions {
        owner,
        above: vec![finished],
        more: false,
    };
    let step = counted.nodes[2].answer(one, told)?;
    let (_, behind) = step.send.into_iter().next().ok_or("it asks")?;
    let step = counted.nodes[0].answer(last, behind)?;
    let (_, both) = step.send.into_iter().next().ok_or("it is told")?;
    drop(counted.nodes[2].answer(one, both)?);
    assert_eq!(counted.nodes[2].newest_decision(owner)?.0, newest);
    Ok(())
}

/// What a voter that lies as a proposer can cost. Each request moves one
/// voter up by one number, for one signature and one commit. One that asks
/// for more costs neither. An honest proposer then needs one request for
/// each of them.
#[test]
fn a_lying_proposer_pays_a_request_for_each_number() -> Outcome {
    const REQUESTS: u64 = 40;
    let mut counted = Counted::new(3)?;
    let liar = counted.nodes[2].id();
    let ask = |counted: &mut Counted, number| -> Outcome<bool> {
        let prepare = counted.prepare(number, liar)?;
        let answer = counted.nodes[0].answer(liar, prepare)?;
        Ok(matches!(answer.send[0].1, Message::Promised { .. }))
    };
    let (signed, commits) = (counted.signed.get(), counted.commits.get());
    for number in [2, 1_000, u64::MAX] {
        assert!(!ask(&mut counted, number)?);
    }
    assert_eq!(
        (counted.signed.get(), counted.commits.get()),
        (signed, commits)
    );
    for number in 1..=REQUESTS {
        assert!(ask(&mut counted, number)?);
    }
    assert_eq!(counted.signed.get() - signed, REQUESTS);
    assert_eq!(counted.commits.get() - commits, REQUESTS);
    // The voter it moved proposes. Each of the 40 numbers, and the one it
    // proposes in, takes a trip to the other voter, after one that says how
    // far behind that voter is.
    let cost = counted.decide(1, numbered(1)?)?;
    assert_eq!(cost.trips, REQUESTS + 3);
    // Both are level from there on.
    assert_eq!(counted.decide(2, numbered(2)?)?.trips, 1);
    Ok(())
}

/// A voter whose disk refuses a write hands out nothing, at every step, and
/// nothing after it, to a voter or to an operator.
#[test]
fn a_voter_whose_disk_failed_is_silent_until_it_is_opened_again() -> Outcome {
    for failing in 0..4 {
        let mut counted = Counted::new(3)?;
        let owner = counted.owner()?;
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
            assert!(matches!(node.finish(owner), Err(WriteError::Journal(_))));
            assert!(matches!(
                node.decide(counted.root, motion, RecordVersion(1)),
                Err(WriteError::Journal(_))
            ));
            // It shows nothing, neither what it kept before nor what failed.
            assert!(node.failure().is_some());
            assert!(node.waiting().is_err());
            assert!(node.newest_decision(owner).is_err());
            break;
        }
    }
    Ok(())
}
