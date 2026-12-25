//! Strict versions beside removals: what withdraws a right leaves standing of
//! what the voters decided, and what a receipt says of it.

#![allow(clippy::panic_in_result_fn)]

use std::collections::BTreeSet;

use myko_entry::{
    ActsBy, Authority, Change, Content, Entry, EntryId, Link, ListProposal, ListVersion, NodeList,
    Opened, Place, RecordId, RecordVersion, Removal, Removed, Statement, WallTime,
};
use myko_node::{Draft, Lapse, Refusal, Shown, StoppedBy, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, note, relaxed};

const YEAR: WallTime = WallTime(1_000_000);

fn job(value: &[u8]) -> Outcome<Draft> {
    relaxed("job", "holder", value)
}

fn job_record(w: &World) -> RecordId {
    RecordId::new(
        w.project,
        &note(),
        &myko_entry::Subject::Entity("job".into()),
    )
}

fn shown(w: &World, at: Who) -> Outcome<Shown> {
    w.mesh.shown(at, w.project, "job", "holder")
}

fn value(text: &[u8]) -> Shown {
    Shown::Value(text.to_vec())
}

fn verdict(w: &World, at: Who, entry: &Entry) -> Outcome<Verdict> {
    Ok(w.mesh
        .node(at)?
        .standing_of(&entry.header().id())
        .ok_or("the entry is kept")?
        .verdict)
}

fn removes_nothing_else(w: &mut World, by: Who, statement: &Entry) -> Outcome<Entry> {
    let removal =
        Removal::new(Removed::Statement(statement.header().id()), Vec::new()).ok_or("a removal")?;
    let project = w.project;
    Ok(w.mesh
        .node_mut(by)?
        .state(project, Statement::Removal(removal))?)
}

fn covered(receipt: &Entry) -> Outcome<BTreeSet<EntryId>> {
    match receipt.open()? {
        Opened::Content(Content::Receipt(receipt)) => {
            Ok(receipt.heads().iter().map(|head| head.entry).collect())
        }
        _ => Err("a receipt".into()),
    }
}

/// A version that the voters decide, as `writer` carries it, a node with an
/// acts-for statement.
fn carried_under(w: &mut World, voters: [Who; 2], writer: Who, on: &Entry) -> Outcome<Entry> {
    let mut draft = job(b"one")?;
    let project = w.project;
    let [proposer, _] = voters;
    w.mesh
        .commit_strict(proposer, project, &draft, RecordVersion(1), &voters)?
        .entry
        .ok_or("version 1 is decided")?;
    let record = job_record(w);
    let finished = w.mesh.node(proposer)?.newest(&record)?;
    draft.authority = Authority::Strict(finished.ok_or("version 1")?.decision);
    w.mesh.write_under(writer, on, project, &draft)
}

/// A decided version whose carrier wrote under a right that is withdrawn stays
/// decided. The entry is held, since no receipt says that it was finished. The
/// value is shown, since the voters made it and the carrier only said it.
#[test]
fn a_decided_version_outlives_the_right_it_was_written_under() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let writer = w.mesh.start("writer")?;
    w.join(writer)?;
    let project = w.project;
    let acts = w.mesh.acts_for(a, project, writer, YEAR)?;
    w.mesh.deliver(b, &acts)?;
    let one = carried_under(&mut w, [a, b], writer, &acts)?;
    let removal = removes_nothing_else(&mut w, b, &acts)?;
    for entries in [[&acts, &one, &removal], [&removal, &one, &acts]] {
        let disk = w.mesh.snapshot(c)?;
        for entry in entries.into_iter().chain(entries) {
            w.mesh.deliver(c, entry)?;
        }
        assert!(matches!(
            verdict(&w, c, &one)?,
            Verdict::NotInForce(Lapse::Removed { .. })
        ));
        assert_eq!(shown(&w, c)?, value(b"one"));
        // The next version goes on from it.
        let next = w
            .mesh
            .node(c)?
            .newest(&job_record(&w))?
            .ok_or("version 1")?;
        assert_eq!(next.version(), RecordVersion(1));
        w.mesh.roll_back(c, disk)?;
    }
    Ok(())
}

/// The proposer and a voter lose every right that a removal can withdraw. The
/// votes they gave count on: a removal withdraws a statement, and no removal
/// takes a node off the list that the votes were checked against.
#[test]
fn votes_outlive_the_rights_of_the_nodes_that_gave_them() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let acts = w.mesh.acts_for(c, project, a, YEAR)?;
    let also = w.mesh.acts_for(c, project, b, YEAR)?;
    let one = w
        .mesh
        .commit_strict(a, project, &job(b"one")?, RecordVersion(1), &[a, b])?
        .entry
        .ok_or("version 1 is decided")?;
    let gone = removes_nothing_else(&mut w, c, &acts)?;
    let too = removes_nothing_else(&mut w, c, &also)?;
    for entry in [&gone, &too, &one] {
        w.mesh.deliver(c, entry)?;
    }
    assert_eq!(verdict(&w, c, &one)?, Verdict::Accepted);
    assert_eq!(shown(&w, c)?, value(b"one"));
    // They vote on, since the list has them.
    for who in [a, b] {
        for entry in [&acts, &also, &gone, &too] {
            w.mesh.deliver(who, entry)?;
        }
    }
    let two = w
        .mesh
        .commit_strict(b, project, &job(b"two")?, RecordVersion(2), &[a, b])?
        .entry
        .ok_or("version 2 is decided")?;
    assert_eq!(w.mesh.deliver(c, &two)?, Verdict::Accepted);
    assert_eq!(shown(&w, c)?, value(b"two"));
    Ok(())
}

/// Both lists agree to leave a voter out. No rule applies a new list yet, so
/// that entry is not judged, takes back nothing that the voter decided, and
/// stops the receipts of whoever holds it.
#[test]
fn a_change_of_the_list_takes_back_no_decided_version() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let one = w
        .mesh
        .commit_strict(a, project, &job(b"one")?, RecordVersion(1), &[a, b])?
        .entry
        .ok_or("version 1 is decided")?;
    let nodes = NodeList::new(vec![
        w.mesh.member(b, EVERY_ROLE)?,
        w.mesh.member(c, EVERY_ROLE)?,
    ])?;
    let proposal = ListProposal {
        owner: w.owner,
        from: ListVersion::FIRST,
        nodes,
    };
    let outgoing = [b, c]
        .iter()
        .map(|who| Ok(proposal.outgoing(w.mesh.node(*who)?.id(), Vec::new(), &w.mesh.key(*who)?)))
        .collect::<Outcome<Vec<_>>>()?;
    let incoming = [b, c]
        .iter()
        .map(|who| Ok(proposal.incoming(w.mesh.node(*who)?.id(), &outgoing, &w.mesh.key(*who)?)))
        .collect::<Outcome<Vec<_>>>()?;
    let without_a = w.mesh.forge_content(
        b,
        project,
        &Content::ChangeNodes(proposal.signed(outgoing, incoming)),
    )?;
    w.mesh.deliver(c, &one)?;
    assert!(matches!(
        w.mesh.deliver(c, &without_a)?,
        Verdict::Unjudged(_)
    ));
    assert_eq!(verdict(&w, c, &one)?, Verdict::Accepted);
    assert_eq!(shown(&w, c)?, value(b"one"));
    let receipt = covered(&w.mesh.receipt(c, project)?)?;
    assert!(receipt.contains(&one.header().id()));
    assert!(!receipt.contains(&without_a.header().id()));
    let stops = w.mesh.node(c)?.receipt_stops(&project)?;
    let [stop] = stops.as_slice() else {
        return Err(format!("one chain stops: {stops:?}").into());
    };
    assert_eq!(stop.entry, without_a.header().id());
    assert!(matches!(stop.by, StoppedBy::Unjudged(_)));
    Ok(())
}

/// Two nodes carry one version. The one with the lower number is cut by a
/// removal, and the version stands through the other. When a later version
/// arrives, the copy that is lowest in its chain stays the one that counts,
/// though it is cut, and the other is refused. No order changes that, and the
/// value that is shown changes only with the version.
///
/// So this refuses a copy that was settled. See the README.
#[test]
fn a_version_stands_through_any_copy_of_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let writer = w.mesh.start("writer")?;
    w.join(writer)?;
    let project = w.project;
    let acts = w.mesh.acts_for(a, project, writer, YEAR)?;
    w.mesh.deliver(b, &acts)?;
    let low = carried_under(&mut w, [a, b], writer, &acts)?;
    let removal = removes_nothing_else(&mut w, b, &acts)?;
    w.mesh.deliver(c, &removal)?;
    for _ in 0..3 {
        let own = w.mesh.write(b, project, "other", "title", b"own")?;
        w.mesh.deliver(c, &own)?;
    }
    w.mesh.deliver(b, &low)?;
    let finished = w
        .mesh
        .node(b)?
        .newest(&job_record(&w))?
        .ok_or("version 1")?;
    let high = w.mesh.node_mut(b)?.carry(project, &finished)?;
    assert!(high.header().number() > low.header().number());
    for entry in [&acts, &low, &high] {
        w.mesh.deliver(c, entry)?;
    }
    assert!(matches!(
        verdict(&w, c, &low)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    let settled = w
        .mesh
        .node(c)?
        .standing_of(&high.header().id())
        .ok_or("the copy is kept")?;
    assert!(settled.is_settled(), "{settled:?}");
    assert_eq!(shown(&w, c)?, value(b"one"));

    let two = w
        .mesh
        .commit_strict(b, project, &job(b"two")?, RecordVersion(2), &[b, c])?
        .entry
        .ok_or("version 2 is decided")?;
    let late = w.mesh.start("late")?;
    w.join(late)?;
    let theirs: Vec<Entry> = w
        .mesh
        .snapshot(c)?
        .records()
        .filter_map(|record| match record.delivery() {
            myko_entry::Delivery::Full(entry) => Some(entry.clone()),
            myko_entry::Delivery::Withheld(_) => None,
        })
        .collect();
    for _ in 0..2 {
        for entry in theirs.iter().rev() {
            w.mesh.deliver(late, entry)?;
        }
    }
    for who in [c, late] {
        assert_eq!(
            verdict(&w, who, &high)?,
            Verdict::Refused(Refusal::StaleRecordVersion)
        );
        assert!(matches!(
            verdict(&w, who, &low)?,
            Verdict::NotInForce(Lapse::Removed { .. })
        ));
        assert_eq!(verdict(&w, who, &two)?, Verdict::Accepted);
        assert_eq!(shown(&w, who)?, value(b"two"));
        // Its right is judged, so what follows it is covered.
        let head = head_of(&two)?;
        let receipt = w.mesh.receipt(who, project);
        if who == c {
            assert!(covered(&receipt?)?.contains(&head.entry));
        }
    }
    // One that lacks the content of the low copy cannot know that it is one.
    let beside = w.mesh.start("beside")?;
    w.join(beside)?;
    for entry in theirs.iter().chain(&theirs) {
        if *entry == low {
            w.mesh.deliver_header(beside, entry)?;
        } else {
            w.mesh.deliver(beside, entry)?;
        }
    }
    assert_eq!(verdict(&w, beside, &high)?, Verdict::Accepted);
    assert_eq!(shown(&w, beside)?, value(b"two"));
    Ok(())
}

/// Promises and votes are no entries, and a receipt says nothing of them. A
/// decided version is an entry like any other. A head goes past one that
/// stands, one whose carrier was cut, one without a majority, and a level
/// without a statement that its voters read it, since no arrival changes
/// those. It ends before one decided under a later list.
#[test]
fn a_receipt_goes_past_what_its_signer_can_judge_of_a_decision() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    // c votes, and nothing is written of it.
    let first = w.mesh.receipt(c, project)?;
    let before = covered(&first)?;
    let mut draft = job(b"one")?;
    let asked =
        w.mesh
            .node_mut(a)?
            .decide(project, myko_entry::Motion::from(&draft), RecordVersion(1))?;
    assert!(!asked.send.is_empty());
    assert!(!w.mesh.node(a)?.waiting()?.is_empty(), "a waits for votes");
    let records = w.mesh.snapshot(c)?.records().count();
    let ballot = draft.edit.ballot(
        w.owner,
        project,
        &draft.ty,
        &draft.subject,
        RecordVersion(1),
        ListVersion::FIRST,
    );
    w.mesh.vote(c, &ballot)?.ok_or("c votes")?;
    assert_eq!(w.mesh.snapshot(c)?.records().count(), records);
    // It names the receipt before it, and nothing else that is new.
    let after = covered(&w.mesh.receipt(c, project)?)?;
    assert!(after.is_superset(&before));
    assert_eq!(after.len(), before.len().saturating_add(1));

    let first = w.mesh.write(a, project, "other", "title", b"first")?;
    let place = Place::Next(Link::after(&head_of(&first)?).ok_or("the chain is full")?);
    let mut entries = Vec::new();
    let mut add = |w: &World, what: &'static str, draft: Draft, judged: bool| -> Outcome {
        let change: Change = w.mesh.change(a, w.owner, draft)?;
        let entry = w
            .mesh
            .forge_at(a, place.clone(), &Content::Change(Box::new(change)))?;
        entries.push((what, entry, judged));
        Ok(())
    };
    draft.authority = w
        .mesh
        .decide(w.owner, project, &draft, RecordVersion(1), &[a, b])?;
    add(&w, "a decided version", draft.clone(), true)?;
    let mut later = draft.clone();
    if let Authority::Strict(decision) = &mut later.authority {
        decision.list = ListVersion::FIRST.next().ok_or("a second list")?;
    }
    add(&w, "a version of a later list", later, false)?;
    draft.authority = w
        .mesh
        .decide(w.owner, project, &draft, RecordVersion(1), &[a])?;
    add(&w, "a version with one vote", draft, true)?;
    let raises = std::collections::BTreeMap::from([(note().package, 2)]);
    let (mut level, record) = w.mesh.node(a)?.draft_levels(project, &raises)?;
    level.authority = w.mesh.decide(w.owner, project, &level, record, &[a, b])?;
    add(&w, "a level", level.clone(), true)?;
    if let Authority::Level { ready, .. } = &mut level.authority {
        ready.clear();
    }
    add(&w, "a level nobody states to read", level, true)?;
    for (what, entry, judged) in entries {
        let disk = w.mesh.snapshot(c)?;
        w.mesh.deliver(c, &first)?;
        let verdict = w.mesh.deliver(c, &entry)?;
        let receipt = covered(&w.mesh.receipt(c, project)?)?;
        assert_eq!(
            receipt.contains(&entry.header().id()),
            judged,
            "{what}: {verdict:?}"
        );
        assert_eq!(receipt.contains(&first.header().id()), !judged, "{what}");
        w.mesh.roll_back(c, disk)?;
    }
    Ok(())
}

/// A person's grant is withdrawn, and the version that person carried stays.
#[test]
fn a_version_carried_under_a_grant_outlives_the_grant() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let home = w.mesh.start("home")?;
    w.join(home)?;
    let project = w.project;
    let (person, founding) = w.mesh.found_principal(home, &[(home, EVERY_ROLE)])?;
    let grant = w.mesh.grant_type(a, project, person, &note())?;
    let mut draft = job(b"one")?;
    draft.authority = w
        .mesh
        .decide(w.owner, project, &draft, RecordVersion(1), &[a, b])?;
    let change = w.mesh.change_as(home, person, &grant, draft)?;
    assert!(matches!(change.by, ActsBy::Grant { .. }));
    let one = w
        .mesh
        .forge_content(home, project, &Content::Change(Box::new(change)))?;
    let removal = removes_nothing_else(&mut w, a, &grant)?;
    for entry in [&founding, &grant, &one] {
        assert_eq!(w.mesh.deliver(c, entry)?, Verdict::Accepted);
    }
    w.mesh.deliver(c, &removal)?;
    assert!(matches!(
        verdict(&w, c, &one)?,
        Verdict::NotInForce(Lapse::Removed { .. })
    ));
    assert_eq!(shown(&w, c)?, value(b"one"));
    Ok(())
}
