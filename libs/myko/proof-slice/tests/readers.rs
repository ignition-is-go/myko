//! What a node believes of decisions when it votes on none of them, or is
//! behind the voters.
//!
//! A decision counts under the list in force at its place, and nowhere else.
//! So voters that were taken off cannot make anybody believe them.

#![allow(clippy::panic_in_result_fn)]

use std::collections::VecDeque;

use myko_entry::{
    Act, ActsBy, Authority, Change, Content, Control, Majors, Decided, Decision, DecisionId, Delivery, Entry,
    Finished, Leaf, Link, ListChange, Message, Motion, NodeId, NodeList, Opened, Place, PrincipalId,
    RecordVersion, Root, Salt, Strict,
};
use myko_journal::Journal as _;
use myko_node::{
    Awaiting, Draft, Lapse, Outcome as Learned, Refusal, Removing, Shown, Step, TwoLists, Verdict,
    WriteError,
};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, note, relaxed};

/// `leaves` as the decision above `below`, with votes of `by` under `list`.
fn signed(
    w: &World,
    list: DecisionId,
    below: DecisionId,
    leaves: Vec<Leaf>,
    by: &[Who],
) -> Outcome<Finished> {
    let decision = Decision::new(w.owner, below, Salt([9; 32]), leaves).ok_or("each thing once")?;
    let first = *by.first().ok_or("nobody votes")?;
    let proof = w.mesh.proof(first, &decision, list, by)?;
    Ok(Finished { decision, proof })
}

/// The entries of `by` that carry `finished`.
fn carried(w: &World, by: Who, finished: &Finished) -> Outcome<Vec<Entry>> {
    let mut entries = Vec::new();
    for (leaf, backing) in finished.decision.shown(&finished.proof) {
        let root = leaf.root;
        let content = match leaf.act {
            Act::Change(change) => {
                let draft = Draft {
                    ty: change.motion.ty,
                    subject: change.motion.subject,
                    edit: change.motion.edit,
                    authority: Authority::Strict(Box::new(Strict {
                        last_in_root: leaf.last_in_root,
                        last: change.last,
                        version: change.version,
                        backing: backing.clone(),
                    })),
                };
                let founding = DecisionId::founding(&w.owner);
                let change = w.mesh.change(by, w.owner, draft)?;
                Content::Change(Box::new(Change {
                    by: ActsBy::Designation(founding),
                    ..change
                }))
            }
            act => Content::Decided(Box::new(Decided {
                owner: w.owner,
                leaf: Leaf { act, ..leaf },
                backing,
            })),
        };
        entries.push(w.mesh.forge_content(by, root, &content)?);
    }
    Ok(entries)
}

/// A change of one record under the project, for the place that `at` is at.
fn sets(w: &World, at: Who, value: &[u8]) -> Outcome<Leaf> {
    let draft = relaxed("job", "holder", value)?;
    w.mesh
        .leaf(at, w.owner, w.project, &draft, RecordVersion(1))
}

/// A list of `to` alone. Nobody accepted it and nobody stated receipts, so
/// only voters that break the rules sign it.
fn hands_over(w: &World, to: Who) -> Outcome<Leaf> {
    let nodes = NodeList::new(vec![w.mesh.member(to, EVERY_ROLE)?])?;
    Ok(Leaf {
        root: Root::Principal(w.owner),
        last_in_root: DecisionId::founding(&w.owner),
        act: Act::List(Box::new(ListChange::new(nodes, Vec::new(), Vec::new()))),
    })
}

fn shown(w: &World, at: Who) -> Outcome<Shown> {
    w.mesh.shown(at, w.project, "job", "holder")
}

/// Hands `to` all that `from` holds.
fn sync(w: &mut World, from: Who, to: Who) -> Outcome {
    for chain in w.mesh.snapshot(from)?.chains()? {
        w.mesh.relay(from, to, &chain, None)?;
    }
    w.mesh.audited(to)
}

fn newcomer(w: &mut World, name: &str) -> Outcome<Who> {
    let who = w.mesh.start(name)?;
    w.join(who)?;
    Ok(who)
}

fn waits_for(on: DecisionId) -> Verdict {
    Verdict::Pending(Awaiting::Decisions(on))
}

/// a, b and c found the owner, and the list changes to c alone. a and b are a
/// majority of the first list, and they go on signing under it. Nobody that
/// holds the change believes them: not the voter, and not a reader.
#[test]
fn voters_that_left_decide_for_nobody() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let owner = w.owner;
    let founding = DecisionId::founding(&owner);
    w.mesh.change_list(a, owner, &[(c, EVERY_ROLE)], &[b, c])?;
    let second = w.mesh.list_known(c, owner)?;
    assert_ne!(second, founding);
    let reader = newcomer(&mut w, "reader")?;
    for from in [a, c] {
        sync(&mut w, from, reader)?;
    }
    sync(&mut w, a, c)?;

    // Above the change of the list, and beside it.
    let above = signed(&w, founding, second, vec![sets(&w, a, b"above")?], &[a, b])?;
    let mut leaf = sets(&w, a, b"beside")?;
    leaf.last_in_root = founding;
    let beside = signed(&w, founding, founding, vec![leaf], &[a, b])?;
    // A change of the list, by the voters that left, to a node of their own.
    let thief = newcomer(&mut w, "thief")?;
    let other = signed(&w, founding, second, vec![hands_over(&w, thief)?], &[a, b])?;
    let mut entries = carried(&w, a, &above)?;
    entries.extend(carried(&w, a, &beside)?);
    entries.extend(carried(&w, thief, &other)?);
    for at in [c, reader] {
        for entry in &entries {
            assert_eq!(
                w.mesh.deliver(at, entry)?,
                Verdict::Refused(Refusal::OffTheLine)
            );
        }
        assert_eq!(shown(&w, at)?, Shown::Unknown);
        assert_eq!(w.mesh.list_known(at, owner)?, second);
        let two = TwoLists {
            owner,
            list: founding,
            held: second,
            other: other.decision.id(),
        };
        assert_eq!(w.mesh.node(at)?.two_lists()?, [two]);
        w.mesh.restart(at)?;
        assert_eq!(w.mesh.list_known(at, owner)?, second);
        assert_eq!(w.mesh.node(at)?.two_lists()?, [two]);
        w.mesh.audited(at)?;
    }
    // The voter in force goes on.
    w.mesh.receipt(c, w.project)?;
    w.mesh.write(c, w.project, "note", "title", b"after")?;
    Ok(())
}

/// Of two finished changes of one list a reader keeps the first that it held,
/// whatever their names are, and says so. A restart changes nothing of it.
#[test]
fn a_reader_keeps_the_list_that_it_held_first() -> Outcome {
    for goes_first in [0, 1] {
        let (mut w, [a, b, _]) = World::trio()?;
        let owner = w.owner;
        let founding = DecisionId::founding(&owner);
        let mut two = Vec::new();
        for name in ["one", "two"] {
            let to = newcomer(&mut w, name)?;
            two.push(signed(
                &w,
                founding,
                founding,
                vec![hands_over(&w, to)?],
                &[a, b],
            )?);
        }
        let reader = newcomer(&mut w, "reader")?;
        let (first, other) = (&two[goes_first], &two[1 - goes_first]);
        for (by, finished) in [(a, first), (b, other)] {
            for entry in carried(&w, by, finished)? {
                w.mesh.deliver(reader, &entry)?;
            }
            w.mesh.restart(reader)?;
        }
        assert_eq!(w.mesh.list_known(reader, owner)?, first.decision.id());
        assert_eq!(
            w.mesh.node(reader)?.two_lists()?,
            [TwoLists {
                owner,
                list: founding,
                held: first.decision.id(),
                other: other.decision.id(),
            }]
        );
        w.mesh.audited(reader)?;
    }
    Ok(())
}

/// A decision under a list that ended waits until the reader holds what tells
/// whether it came before the end. It is judged then, in either order.
#[test]
fn a_decision_waits_for_the_part_that_places_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let mut entries = Vec::new();
    for version in 1..=2 {
        let draft = relaxed("job", "holder", b"in time")?;
        let version = RecordVersion(version);
        let commit = w.mesh.commit_strict(a, project, &draft, version, &[b, c])?;
        entries.push(commit.entry.ok_or("it is written")?);
    }
    let keeps = [(a, EVERY_ROLE), (c, EVERY_ROLE)];
    let changed = w.mesh.change_list(a, owner, &keeps, &[b, c])?;
    let second = w.mesh.list_known(a, owner)?;
    let list = changed.iter().find(|entry| is_of_the_owner(&w, entry));
    let list = list.ok_or("the new list")?.clone();
    let of_project = entries[0].header().chain();
    let reader = newcomer(&mut w, "reader")?;
    // The list names the decision under it. The one before that it does not
    // name, and the reader holds only that one.
    let first = entries[0].clone();
    assert_eq!(w.mesh.deliver(reader, &first)?, Verdict::Accepted);
    assert_eq!(shown(&w, reader)?, Shown::Value(b"in time".to_vec()));
    w.mesh.relay(a, reader, &list.header().chain(), None)?;
    w.mesh.audited(reader)?;
    assert_eq!(w.mesh.list_known(reader, owner)?, second);
    assert_eq!(verdict(&w, reader, &first)?, waits_for(second));
    assert_eq!(shown(&w, reader)?, Shown::Unknown);
    w.mesh.relay(a, reader, &of_project, None)?;
    w.mesh.audited(reader)?;
    assert_eq!(verdict(&w, reader, &first)?, Verdict::Accepted);
    assert_eq!(shown(&w, reader)?, Shown::Value(b"in time".to_vec()));
    Ok(())
}

fn is_of_the_owner(w: &World, entry: &Entry) -> bool {
    matches!(
        entry.open(),
        Ok(Opened::Content(Content::Decided(decided)))
            if decided.leaf.root == Root::Principal(w.owner)
    )
}

fn verdict(w: &World, at: Who, entry: &Entry) -> Outcome<Verdict> {
    let standing = w.mesh.node(at)?.standing_of(&entry.header().id());
    Ok(standing.ok_or("it is held")?.verdict)
}

/// A node that left the list keeps what it could write under the things that
/// were there, and founds nothing new. The removal of its key ends the rest,
/// under every root of the owner, whether the owner knew of it or not.
#[test]
fn a_node_that_left_founds_nothing() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let founding = DecisionId::founding(&owner);
    w.mesh
        .change_list(b, owner, &[(b, EVERY_ROLE), (c, EVERY_ROLE)], &[c])?;
    let second = w.mesh.list_known(c, owner)?;

    let row = relaxed("note", "title", b"from a node that left")?;
    let row = w.mesh.forge_on_list(a, owner, project, row, founding)?;
    assert_eq!(w.mesh.deliver(c, &row)?, Verdict::Accepted);

    let thing = w.mesh.forge_founding(a, owner, &note())?;
    let link = Link::after(&head_of(&thing)?).ok_or("a full chain")?;
    let row_of_it = |w: &World| -> Outcome<Entry> {
        let change = w
            .mesh
            .change(a, owner, relaxed("note", "title", b"under it")?)?;
        let content = Content::Change(Box::new(Change {
            by: ActsBy::Designation(founding),
            ..change
        }));
        w.mesh.forge_at(a, Place::Next(link), &content)
    };
    let under = row_of_it(&w)?;
    for entry in [&thing, &under] {
        assert_eq!(w.mesh.deliver(c, entry)?, waits_for(second));
    }

    // Its key is removed, and only the project is named. It holds everywhere.
    let key = w.mesh.node(a)?.key();
    let last = head_of(&row)?;
    let removed = w
        .mesh
        .remove_key(b, project, key, Removing::Here(vec![last]), &[c]);
    // b lacks the row, so it cannot judge the cut.
    assert!(removed?.is_empty());
    w.mesh.deliver(b, &row)?;
    let removed = w
        .mesh
        .remove_key(b, project, key, Removing::Here(vec![last]), &[c])?;
    assert_eq!(removed.len(), 2, "the project and the owner's own root");
    let after = Link::after(&last).ok_or("a full chain")?;
    let change = w
        .mesh
        .change(a, owner, relaxed("note", "title", b"after the cut")?)?;
    let late = w.mesh.forge_at(
        a,
        Place::Next(after),
        &Content::Change(Box::new(Change {
            by: ActsBy::Designation(founding),
            ..change
        })),
    )?;
    assert!(matches!(
        w.mesh.deliver(c, &late)?,
        Verdict::NotInForce(Lapse::KeyRemoved { .. })
    ));
    assert_eq!(verdict(&w, c, &row)?, Verdict::Accepted);
    for entry in [&thing, &under] {
        assert!(matches!(verdict(&w, c, entry)?, Verdict::Pending(_)));
    }
    // What the others write under the project stands.
    let own = w.mesh.write(b, project, "note", "title", b"b goes on")?;
    assert_eq!(w.mesh.deliver(c, &own)?, Verdict::Accepted);
    Ok(())
}

/// A cut with no entry takes everything of the key, the thing that it founded
/// as well.
#[test]
fn a_cut_founding_takes_its_thing_along() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let row = w.mesh.write(b, project, "note", "title", b"of b")?;
    w.mesh.deliver(c, &row)?;
    let key = w.mesh.node(a)?.key();
    w.mesh
        .remove_key(b, project, key, Removing::Here(Vec::new()), &[c])?;
    assert!(matches!(
        verdict(&w, c, &row)?,
        Verdict::NotInForce(Lapse::KeyRemoved { .. })
    ));
    w.mesh.audited(c)
}

/// A voter carries the removal of its own key. The entries that show it are
/// past the cut, and they count all the same, since the voters decided them.
#[test]
fn a_key_shows_its_own_removal() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let row = w.mesh.write(a, project, "note", "title", b"kept")?;
    for who in [b, c] {
        w.mesh.deliver(who, &row)?;
    }
    let key = w.mesh.node(a)?.key();
    let cut = Removing::Here(vec![head_of(&row)?]);
    let removed = w.mesh.remove_key(a, project, key, cut, &[b, c])?;
    assert_eq!(removed.len(), 2, "the project and the owner's own root");
    let reader = newcomer(&mut w, "reader")?;
    for entry in std::iter::once(&row).chain(&removed) {
        assert_eq!(w.mesh.deliver(reader, entry)?, Verdict::Accepted);
    }
    assert_eq!(verdict(&w, reader, &row)?, Verdict::Accepted);
    assert!(matches!(
        w.mesh
            .node_mut(a)?
            .write(project, relaxed("note", "title", b"late")?),
        Err(WriteError::NotAccepted(Verdict::NotInForce(_)))
    ));
    w.mesh.audited(reader)
}

/// A key is removed twice. An entry stands when both removals leave it, on
/// every node and in either order.
#[test]
fn of_two_removals_of_a_key_each_has_to_leave_an_entry() -> Outcome {
    for swapped in [false, true] {
        let (mut w, [a, b, c]) = World::trio()?;
        let project = w.project;
        let mut rows = Vec::new();
        for value in 0..4_u8 {
            let row = w.mesh.write(c, project, "note", "title", &[value])?;
            w.mesh.deliver(a, &row)?;
            w.mesh.deliver(b, &row)?;
            rows.push(row);
        }
        let key = w.mesh.node(c)?.key();
        let mut removed = Vec::new();
        for last in if swapped { [0, 2] } else { [2, 0] } {
            let cut = Removing::Here(vec![head_of(&rows[last])?]);
            removed.extend(w.mesh.remove_key(a, project, key, cut, &[b, c])?);
        }
        let late = newcomer(&mut w, "late")?;
        sync(&mut w, c, late)?;
        for entry in rows.iter().chain(removed.iter().rev()) {
            w.mesh.deliver(late, entry)?;
        }
        w.mesh.audited(late)?;
        for at in [a, b, c, late] {
            let stands: Vec<bool> = rows
                .iter()
                .map(|row| Ok(verdict(&w, at, row)? == Verdict::Accepted))
                .collect::<Outcome<_>>()?;
            assert_eq!(stands, [true, false, false, false]);
        }
    }
    Ok(())
}

/// Carries messages among the nodes of `up`, as bytes, and answers how large
/// the largest was and how many of each of the last kinds there were.
fn talk(w: &mut World, from: Who, step: Step, up: &[Who]) -> Outcome<(Vec<Learned>, usize, usize)> {
    let start = w.mesh.node(from)?.id();
    let mut learned = step.outcomes;
    let mut wire: VecDeque<(NodeId, NodeId, Message)> = step
        .send
        .into_iter()
        .map(|(to, message)| (start, to, message))
        .collect();
    let (mut largest, mut parts) = (0, 0);
    while let Some((sender, to, message)) = wire.pop_front() {
        let bytes = message.encode();
        largest = largest.max(bytes.len());
        if matches!(
            message,
            Message::Entries { .. } | Message::Way { .. } | Message::Decisions { .. }
        ) {
            parts += 1;
        }
        for who in up {
            if w.mesh.node(*who)?.id() == to {
                let step = w
                    .mesh
                    .node_mut(*who)?
                    .answer(sender, Message::decode(&bytes)?)?;
                learned.extend(step.outcomes);
                wire.extend(step.send.into_iter().map(|(next, one)| (to, next, one)));
            }
        }
    }
    Ok((learned, largest, parts))
}

/// A voter was away while the list changed. An entry tells it of the change
/// before the decisions come. Then voters that left hand it a decision of their
/// own for a place that it lacks. It does not take that, and it catches up with
/// the ones that are true.
#[test]
fn a_voter_that_is_behind_takes_no_decision_of_the_old_list() -> Outcome {
    for part in [1, 1 << 20] {
        let (mut w, [a, b, c]) = World::trio()?;
        let (owner, project) = (w.owner, w.project);
        let founding = DecisionId::founding(&owner);
        let behind = w.mesh.snapshot(c)?;
        for version in 1..=5_u64 {
            let draft = relaxed("job", "holder", &version.to_be_bytes())?;
            w.mesh
                .commit_strict(a, project, &draft, RecordVersion(version), &[b])?;
        }
        let keeps = [(b, EVERY_ROLE), (c, EVERY_ROLE)];
        let changed = w.mesh.change_list(a, owner, &keeps, &[b, c])?;
        let second = w.mesh.list_known(b, owner)?;
        assert_ne!(second, founding);
        w.mesh.roll_back(c, behind)?;
        for entry in &changed {
            w.mesh.deliver(c, entry)?;
        }
        assert_eq!(w.mesh.list_known(c, owner)?, second);

        let mut leaf = sets(&w, c, b"of the voters that left")?;
        leaf.last_in_root = founding;
        let forged = signed(&w, founding, founding, vec![leaf], &[a, b])?;
        let message = Message::Decisions {
            owner,
            above: vec![forged.clone()],
            more: false,
        };
        let from = w.mesh.node(a)?.id();
        let step = w.mesh.node_mut(c)?.answer(from, message)?;
        assert!(step.outcomes.is_empty(), "{:?}", step.outcomes);
        assert_eq!(w.mesh.node(c)?.newest_decision(owner)?.0, founding);

        for who in [a, b, c] {
            w.mesh.node_mut(who)?.set_part(part);
        }
        // It asks the one that told it for the way down, and then for the rest.
        let (_, _, first) = talk(&mut w, c, step, &[a, b, c])?;
        let step = w.mesh.node_mut(c)?.catch_up(owner)?;
        let (_, _, then) = talk(&mut w, c, step, &[a, b, c])?;
        let newest = w.mesh.node(b)?.newest_decision(owner)?;
        assert_eq!(w.mesh.node(c)?.newest_decision(owner)?, newest);
        assert_eq!(newest.1, second);
        assert!(part > 1 || first + then > 5, "one part has one decision");
        // It holds the line now, and still does not take the other one.
        let entries = carried(&w, a, &forged)?;
        sync(&mut w, b, c)?;
        for entry in entries {
            assert_eq!(
                w.mesh.deliver(c, &entry)?,
                Verdict::Refused(Refusal::OffTheLine)
            );
        }
        w.mesh.restart(c)?;
        assert_eq!(w.mesh.node(c)?.newest_decision(owner)?, newest);
    }
    Ok(())
}

/// A voter whose line has the change of the list does not take another change
/// of the same list from anybody, and keeps it as proof.
#[test]
fn a_voter_keeps_a_second_change_of_a_list_as_proof() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let owner = w.owner;
    let founding = DecisionId::founding(&owner);
    let thief = newcomer(&mut w, "thief")?;
    let other = signed(
        &w,
        founding,
        founding,
        vec![hands_over(&w, thief)?],
        &[a, b],
    )?;
    let keeps = [(b, EVERY_ROLE), (c, EVERY_ROLE)];
    w.mesh.change_list(a, owner, &keeps, &[b, c])?;
    let second = w.mesh.list_known(c, owner)?;
    let two = TwoLists {
        owner,
        list: founding,
        held: second,
        other: other.decision.id(),
    };
    let message = Message::Decisions {
        owner,
        above: vec![other],
        more: false,
    };
    let from = w.mesh.node(a)?.id();
    let step = w.mesh.node_mut(c)?.answer(from, message.clone())?;
    assert_eq!(step.outcomes, [Learned::TwoLists(two)]);
    let again = w.mesh.node_mut(c)?.answer(from, message)?;
    assert!(again.outcomes.is_empty());
    w.mesh.restart(c)?;
    assert_eq!(w.mesh.node(c)?.two_lists()?, [two]);
    assert_eq!(w.mesh.node(c)?.newest_decision(owner)?.1, second);
    w.mesh.audited(c)
}

/// The size of the entries that carry the removal of a key does not grow with
/// the chain. A voter that lacks the entries asks for them, in parts of the
/// size that was set, and signs then.
#[test]
fn a_removal_names_its_cut_and_the_entries_travel_apart() -> Outcome {
    const PART: usize = 4096;
    let mut sizes = Vec::new();
    for rows in [10_u32, 400] {
        let (mut w, [a, b, c]) = World::trio()?;
        w.mesh.unaudited = true;
        let project = w.project;
        let mut last = None;
        for row in 0..rows {
            let row = w
                .mesh
                .write(c, project, "note", "title", &row.to_be_bytes())?;
            w.mesh.deliver(a, &row)?;
            last = Some(row);
        }
        w.mesh.receipt(a, project)?;
        for who in [a, b, c] {
            w.mesh.node_mut(who)?.set_part(PART);
        }
        // c is not there. b holds none of the rows, and its vote is needed.
        let key = w.mesh.node(c)?.key();
        let step = w
            .mesh
            .node_mut(a)?
            .remove_key(project, key, Removing::KeepsFinished)?;
        let (learned, largest, parts) = talk(&mut w, a, step, &[a, b])?;
        let entries: Vec<Entry> = learned
            .into_iter()
            .filter_map(|one| match one {
                Learned::Decided { entries, .. } => Some(entries),
                _ => None,
            })
            .flatten()
            .collect();
        assert_eq!(entries.len(), 2, "the project and the owner's own root");
        let size: usize = entries.iter().map(size_of).sum();
        sizes.push(size);
        println!("{rows} rows: {size} bytes of entries, largest message {largest}, {parts} parts");
        assert!(largest < 4 * PART, "{largest}");
        assert!(rows < 100 || parts > 20, "{parts}");
        let last = last.ok_or("a row")?;
        assert_eq!(verdict(&w, b, &last)?, Verdict::Accepted);
        w.mesh.unaudited = false;
        w.mesh.audited(b)?;
    }
    assert_eq!(sizes[0], sizes[1]);
    Ok(())
}

fn size_of(entry: &Entry) -> usize {
    Delivery::Full(entry.clone()).encode().len()
}

/// One node votes for two owners. It states its receipts for the first, and in
/// the same moment its own engine refuses what it decides alone for the second.
/// The statement is stored all the same, so after a restart it still signs no
/// receipt for the first.
#[test]
fn a_refusal_for_one_owner_keeps_what_was_signed_for_another() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let (alone, root) = second_owner(&mut w, a)?;
    w.mesh.receipt(a, project)?;

    // a is the proposer for the first owner. Its own statement waits for the
    // proposal, which waits for the statements of the others.
    let keeps = [(a, EVERY_ROLE), (b, EVERY_ROLE)];
    let nodes = keeps
        .iter()
        .map(|(who, roles)| w.mesh.member(*who, *roles))
        .collect::<Outcome<Vec<_>>>()?;
    let step = w
        .mesh
        .node_mut(a)?
        .change_list(owner, NodeList::new(nodes)?)?;
    let mut wire: VecDeque<_> = step.send.into();
    let (id_a, id_b) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let mut to_a = Vec::new();
    // b answers all that a asks, until a stated its receipts.
    while let Some((to, message)) = wire.pop_front() {
        if to != id_b {
            continue;
        }
        let asks_receipts =
            matches!(&message, Message::Ask { wants, .. } if wants.receipts.is_some());
        let answer = w.mesh.node_mut(b)?.answer(id_a, message)?;
        for (to, message) in answer.send {
            if to == id_a && asks_receipts {
                to_a.push(message);
            } else if to == id_a {
                let next = w.mesh.node_mut(a)?.answer(id_b, message)?;
                wire.extend(next.send);
            }
        }
    }
    assert_eq!(to_a.len(), 1, "a waits for the receipts of b");
    assert!(matches!(
        w.mesh.node_mut(a)?.sign_receipt(project),
        Err(WriteError::ReceiptsStated)
    ));
    // Its own engine refuses a change of the second owner: the key is removed
    // there, so it writes nothing under the root.
    refused_alone(&mut w, a, alone, root)?;
    // The statement leaves only now, with the proposal.
    for message in to_a {
        let _ = w.mesh.node_mut(a)?.answer(id_b, message)?;
    }
    w.mesh.restart(a)?;
    assert!(matches!(
        w.mesh.node_mut(a)?.sign_receipt(project),
        Err(WriteError::ReceiptsStated)
    ));
    let _ = c;
    Ok(())
}

/// Another owner whose only voter is `who`, with a thing.
fn second_owner(w: &mut World, who: Who) -> Outcome<(PrincipalId, Root)> {
    let (owner, _) = w.mesh.found_principal(who, &[(who, EVERY_ROLE)])?;
    let (thing, _) = w.mesh.found_thing(who, owner, &note())?;
    Ok((owner, Root::Thing(thing)))
}

fn refused_alone(w: &mut World, who: Who, owner: PrincipalId, root: Root) -> Outcome {
    let _ = owner;
    let key = w.mesh.node(who)?.key();
    let last = w.mesh.write(who, root, "note", "title", b"the last one")?;
    let cut = Removing::Here(vec![head_of(&last)?]);
    w.mesh.node_mut(who)?.remove_key(root, key, cut)?;
    let draft = relaxed("job", "holder", b"alone")?;
    let refused = w
        .mesh
        .node_mut(who)?
        .decide(root, (&draft).into(), RecordVersion(1));
    assert!(
        matches!(refused, Err(WriteError::NotAccepted(_))),
        "{refused:?}"
    );
    Ok(())
}

/// A sole voter was told of a removal with a change of the list, and lacks the
/// entry that carries the part for the project. It decides all the same, and
/// writes the entries later.
#[test]
fn a_sole_voter_does_not_wait_for_an_entry_that_it_can_write() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let row = w.mesh.write(a, project, "note", "title", b"kept")?;
    for who in [b, c] {
        w.mesh.deliver(who, &row)?;
    }
    let nodes = NodeList::new(vec![w.mesh.member(b, EVERY_ROLE)?])?;
    let removal = [(
        project,
        w.mesh.node(a)?.key(),
        Removing::Here(vec![head_of(&row)?]),
    )];
    let step = w
        .mesh
        .node_mut(a)?
        .change_list_removing(owner, nodes, removal)?;
    let (learned, ..) = talk(&mut w, a, step, &[a, b, c])?;
    let removed = learned
        .into_iter()
        .find_map(|one| match one {
            Learned::Decided { entries, .. } => Some(entries),
            _ => None,
        })
        .ok_or("not decided")?;
    let of_the_owner: Vec<&Entry> = removed
        .iter()
        .filter(|entry| is_of_the_owner(&w, entry))
        .collect();
    for entry in of_the_owner {
        assert_eq!(w.mesh.deliver(b, entry)?, Verdict::Accepted);
    }
    assert!(matches!(
        verdict(&w, b, &row)?,
        Verdict::Pending(Awaiting::Decisions(_))
    ));

    let (ty, subject) = Control::levels();
    let edit = Majors::new([("proof-slice-notes".into(), 1)].into())
        .and_then(|majors| majors.edit())
        .ok_or("a level")?;
    let motion = Motion {
        ty,
        subject,
        edit,
        ready: Vec::new(),
    };
    let step = w
        .mesh
        .node_mut(b)?
        .decide(project, motion, RecordVersion(1))?;
    assert!(matches!(
        step.outcomes.first(),
        Some(Learned::Decided { entries, .. }) if entries.is_empty()
    ), "{:?}", step.outcomes);
    let waiting = w.mesh.node_mut(b)?.uncarried()?;
    assert_eq!(waiting.len(), 2);
    for decision in &waiting {
        assert!(!w.mesh.node_mut(b)?.carry(decision)?.is_empty());
    }
    assert_eq!(verdict(&w, b, &row)?, Verdict::Accepted);
    w.mesh.audited(b)
}
