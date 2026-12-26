//! What a node believes of decisions when it votes on none of them, or is
//! behind the voters.
//!
//! A decision counts under the list in force at its place, and nowhere else.
//! So voters that were taken off cannot make anybody believe them.

#![allow(
    clippy::panic_in_result_fn,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod by_hand;

use std::collections::VecDeque;

use by_hand::{carried, newcomer, signed, sync, verdict};
use myko_entry::{
    Act, ActsBy, Change, Content, Control, Cut, DecisionId, Delivery, Entry, KeyRemoval, Leaf,
    Link, ListChange, ListRefused, Majors, Message, Motion, NodeId, NodeList, Opened, Place,
    Receipt, RecordChange, RecordVersion, Roles, Root, Signs, WallTime,
};
use myko_node::{
    Awaiting, DecisionRefused, Lapse, Outcome as Learned, ProposalRefused, Refusal, Removing,
    Shown, Step, TwoLists, Verdict, WriteError,
};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, note, relaxed};

const RECEIPTS: Roles = Roles {
    signs: Signs::Receipts,
    hosts_proof_page: false,
};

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

const fn waits_for(on: DecisionId) -> Verdict {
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

/// A voter leaves the list and its key is not removed. It gives no rights then,
/// also under a thing that was founded later, and it takes none away.
#[test]
#[ignore = "a key that left the list still gives and takes rights until it is removed. \
            Whoever takes a voter off removes its key too"]
fn a_voter_that_left_gives_and_takes_no_rights() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let stay = [(b, EVERY_ROLE), (c, EVERY_ROLE)];
    assert!(!w.mesh.change_list(b, owner, &stay, &[c])?.is_empty());
    for from in [b, c] {
        sync(&mut w, from, a)?;
    }
    let holder = newcomer(&mut w, "holder")?;
    let (thing, founding) = w.mesh.found_thing(b, owner, &note())?;
    for to in [a, c] {
        w.mesh.deliver(to, &founding)?;
    }
    for root in [project, Root::Thing(thing)] {
        let grant = w.mesh.grant(a, root, holder, "title")?;
        assert_ne!(w.mesh.deliver(c, &grant)?, Verdict::Accepted);
    }
    let given = w.mesh.grant(b, project, holder, "title")?;
    for to in [a, c, holder] {
        w.mesh.deliver(to, &given)?;
    }
    let row = relaxed("title", "text", b"under the grant of b")?;
    let row = w.mesh.write_under(holder, &given, project, &row)?;
    for to in [a, c] {
        assert_eq!(w.mesh.deliver(to, &row)?, Verdict::Accepted);
    }
    let removal = w.mesh.remove(a, project, &given, &row)?;
    assert_ne!(w.mesh.deliver(c, &removal)?, Verdict::Accepted);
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

        // The way down is a chain of hashes, so a says in vain that the change
        // leads down to its own decision.
        let mut made_up = forged.decision.step();
        made_up.below = forged.decision.id();
        let asked = step.send.iter().find_map(|(_, message)| match message {
            Message::Leads { from, .. } => Some(*from),
            _ => None,
        });
        let way = Message::Way {
            owner,
            from: asked.ok_or("c asks for the way down")?,
            steps: vec![made_up, forged.decision.step()],
        };
        let _ = w.mesh.node_mut(c)?.answer(from, way)?;
        let message = Message::Decisions {
            owner,
            above: vec![forged.clone()],
            more: false,
        };
        let _ = w.mesh.node_mut(c)?.answer(from, message)?;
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
    // The key is removed under the thing of the second owner, so its own engine
    // refuses what a decides there from now on.
    let root = second_owner(&mut w, a)?;
    let key = w.mesh.node(a)?.key();
    let last = w.mesh.write(a, root, "note", "title", b"the last one")?;
    let cut = Removing::Here(vec![head_of(&last)?]);
    let _ = w.mesh.node_mut(a)?.remove_key(root, key, cut)?;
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
    let draft = relaxed("job", "holder", b"alone")?;
    let refused = w
        .mesh
        .node_mut(a)?
        .decide(root, (&draft).into(), RecordVersion(1));
    assert!(
        matches!(refused, Err(WriteError::NotAccepted(_))),
        "{refused:?}"
    );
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
fn second_owner(w: &mut World, who: Who) -> Outcome<Root> {
    let (owner, _) = w.mesh.found_principal(who, &[(who, EVERY_ROLE)])?;
    let (thing, _) = w.mesh.found_thing(who, owner, &note())?;
    Ok(Root::Thing(thing))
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
    assert!(
        matches!(
            step.outcomes.first(),
            Some(Learned::Decided { entries, .. }) if entries.is_empty()
        ),
        "{:?}",
        step.outcomes
    );
    let waiting = w.mesh.node_mut(b)?.uncarried()?;
    assert_eq!(waiting.len(), 2);
    for decision in &waiting {
        assert!(!w.mesh.node_mut(b)?.carry(decision)?.is_empty());
    }
    assert_eq!(verdict(&w, b, &row)?, Verdict::Accepted);
    w.mesh.audited(b)
}

/// a and b were taken off, and then sign receipts under the first list for one
/// branch of a forked chain. They are a majority of that list, and they stated
/// for its end that they had signed none. So the branch is not covered.
#[test]
fn voters_that_left_cover_no_branch() -> Outcome {
    let (mut w, [a, b, c, writer]) = World::with([
        ("a", EVERY_ROLE),
        ("b", EVERY_ROLE),
        ("c", EVERY_ROLE),
        ("writer", RECEIPTS),
    ])?;
    let (owner, project) = (w.owner, w.project);
    let founding = DecisionId::founding(&owner);
    let reader = newcomer(&mut w, "reader")?;
    let unaware = newcomer(&mut w, "unaware")?;
    for to in [reader, unaware] {
        sync(&mut w, a, to)?;
    }
    let first = w.mesh.write(writer, project, "note", "title", b"1")?;
    let branch = w.mesh.write(writer, project, "note", "title", b"2")?;
    let change = w
        .mesh
        .change(writer, owner, relaxed("note", "title", b"3")?)?;
    let twin = w.mesh.forge_at(
        writer,
        Place::Next(Link::after(&head_of(&first)?).ok_or("a full chain")?),
        &Content::Change(Box::new(change)),
    )?;
    let left = [(c, EVERY_ROLE), (writer, RECEIPTS)];
    w.mesh.change_list(c, owner, &left, &[a, b, reader])?;
    assert_ne!(w.mesh.list_known(reader, owner)?, founding);
    let mut entries = vec![first, branch.clone(), twin];
    for by in [a, b] {
        let heads = vec![head_of(&branch)?];
        let signer = w.mesh.node(by)?.id();
        let receipt =
            Receipt::new(owner, founding, signer, heads, WallTime(1)).ok_or("one chain")?;
        let content = Content::Receipt(receipt);
        entries.push(w.mesh.forge_content(by, project, &content)?);
    }
    for entry in &entries {
        for at in [reader, unaware] {
            w.mesh.deliver(at, entry)?;
        }
    }
    assert!(matches!(verdict(&w, reader, &branch)?, Verdict::Forked(_)));
    assert_eq!(verdict(&w, unaware, &branch)?, Verdict::Accepted);
    w.mesh.audited(reader)
}

/// No voter knew that a key wrote under some thing, so the removal of the key
/// has no part for it. It holds there all the same, and what the key wrote
/// there waits.
#[test]
fn a_removal_holds_under_a_thing_that_it_does_not_name() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let (thing, founding) = w.mesh.found_thing(b, owner, &note())?;
    let thing = Root::Thing(thing);
    for who in [a, c] {
        w.mesh.deliver(who, &founding)?;
    }
    let row = w
        .mesh
        .forge(a, owner, thing, relaxed("note", "title", b"unseen")?)?;
    let key = w.mesh.node(a)?.key();
    let removed = w
        .mesh
        .remove_key(b, project, key, Removing::Here(Vec::new()), &[c])?;
    let removal = removed.first().ok_or("no entry")?;
    let Opened::Content(Content::Decided(decided)) = removal.open()? else {
        return Err("a removal is decided".into());
    };
    assert_eq!(w.mesh.deliver(c, &row)?, waits_for(decided.decision()));
    w.mesh.audited(c)
}

/// The one answer that `at` sends to `message` of `from`.
fn answered(w: &mut World, at: Who, from: Who, message: Message) -> Outcome<Message> {
    let from = w.mesh.node(from)?.id();
    let mut step = w.mesh.node_mut(at)?.answer(from, message)?;
    match (step.send.pop(), step.send.is_empty()) {
        (Some((to, message)), true) if to == from => Ok(message),
        other => Err(format!("one answer: {other:?}").into()),
    }
}

/// A sole voter hands its owner over to b. b accepts, and then its disk is put
/// back. Once the voter hears of the new admission it does not decide with what
/// b accepted before, however late that arrives. It decides on a list with the
/// new admission, and b goes on alone.
///
/// The word of b may come too late. Then nobody may vote, and only a recovery
/// key helps.
#[test]
fn an_acceptance_is_void_once_its_voter_was_put_back() -> Outcome {
    for hears_in_time in [true, false] {
        let (mut w, [a]) = World::with([("a", EVERY_ROLE)])?;
        let b = newcomer(&mut w, "b")?;
        let (owner, project) = (w.owner, w.project);
        let to_b = |w: &World| -> Outcome<NodeList> {
            Ok(NodeList::new(vec![w.mesh.member(b, EVERY_ROLE)?])?)
        };
        let nodes = to_b(&w)?;
        let mut step = w.mesh.node_mut(a)?.change_list(owner, nodes.clone())?;
        let (_, ask) = step.send.pop().ok_or("a asks b")?;
        let accepted = answered(&mut w, b, a, ask)?;

        w.mesh.node_mut(b)?.renew_admission()?;
        let mut step = w.mesh.node_mut(b)?.catch_up(owner)?;
        let (_, word) = step.send.pop().ok_or("b tells a")?;
        let from = w.mesh.node(b)?.id();
        let sent = if hears_in_time {
            [word, accepted]
        } else {
            [accepted, word]
        };
        let mut step = Step::default();
        for message in sent {
            step.join(w.mesh.node_mut(a)?.answer(from, message)?);
            // The word or the acceptance settles it, whichever comes first.
            assert_eq!(step.outcomes.len(), 1);
        }
        let is_replaced = |refused: &DecisionRefused| matches!(refused, DecisionRefused::List(ListRefused::AdmissionReplaced(node)) if *node == from);
        let alone = Motion::from(&relaxed("job", "holder", b"on its own")?);
        if hears_in_time {
            assert!(
                matches!(&step.outcomes[..], [Learned::Refused(ProposalRefused::Decision(why))] if is_replaced(why)),
                "{:?}",
                step.outcomes
            );
            // Asked for again, the old list is refused by the answer of b.
            let again = w.mesh.node_mut(a)?.change_list(owner, nodes)?;
            let (learned, ..) = talk(&mut w, a, again, &[a, b])?;
            assert!(matches!(&learned[..], [Learned::Refused(_)]), "{learned:?}");
            let nodes = to_b(&w)?;
            let step = w.mesh.node_mut(a)?.change_list(owner, nodes)?;
            let (learned, ..) = talk(&mut w, a, step, &[a, b])?;
            assert!(
                learned
                    .iter()
                    .any(|one| matches!(one, Learned::Decided { .. }))
            );
            sync(&mut w, a, b)?;
        } else {
            assert!(matches!(&step.outcomes[..], [Learned::Decided { .. }]));
            let (_, _, _) = talk(&mut w, a, step, &[a, b])?;
        }
        for who in [a, b] {
            let decides = w
                .mesh
                .node_mut(who)?
                .decide(project, alone.clone(), RecordVersion(1));
            assert_eq!(decides.is_ok(), hears_in_time && who == b, "{decides:?}");
        }
    }
    Ok(())
}

/// Another owner removed the key as well. That says nothing under the things
/// of this one.
#[test]
fn a_removal_by_one_owner_leaves_the_things_of_another() -> Outcome {
    let (mut w, [a, _, c]) = World::trio()?;
    let project = w.project;
    let row = w.mesh.write(a, project, "note", "title", b"of the first")?;
    assert_eq!(w.mesh.deliver(c, &row)?, Verdict::Accepted);
    let (other, founding) = w
        .mesh
        .found_principal(c, &[(c, EVERY_ROLE), (a, RECEIPTS)])?;
    let key = w.mesh.node(a)?.key();
    let removed = w.mesh.remove_key(
        c,
        Root::Principal(other),
        key,
        Removing::Here(Vec::new()),
        &[],
    )?;
    assert_eq!(removed.len(), 1);
    assert_eq!(verdict(&w, c, &row)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(a, &founding)?, Verdict::Accepted);
    for entry in &removed {
        assert_eq!(w.mesh.deliver(a, entry)?, Verdict::Accepted);
    }
    let more = w.mesh.write(a, project, "note", "title", b"goes on")?;
    assert_eq!(w.mesh.deliver(c, &more)?, Verdict::Accepted);
    w.mesh.audited(c)
}

/// The list ended, and a removal under it is shown before a decision that
/// places it. What it cuts waits. It is not cut, since the removal may be one of voters that
/// left.
#[test]
fn a_removal_waits_for_the_part_that_places_it() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let founding = DecisionId::founding(&owner);
    let reader = newcomer(&mut w, "reader")?;
    let row = w.mesh.write(c, project, "note", "title", b"kept")?;
    assert_eq!(w.mesh.deliver(reader, &row)?, Verdict::Accepted);
    w.mesh.deliver(a, &row)?;
    // The true line goes on by a decision that the reader is not shown, and by
    // a change of the list.
    let draft = relaxed("job", "holder", b"before the end")?;
    w.mesh
        .commit_strict(a, project, &draft, RecordVersion(1), &[b, c])?;
    let changed = w.mesh.change_list(a, owner, &[(c, EVERY_ROLE)], &[b, c])?;
    for entry in &changed {
        // Another node carries the part for the project, since the chain of a
        // there holds the decision.
        if is_of_the_owner(&w, entry) {
            w.mesh.deliver(reader, entry)?;
        } else if let Opened::Content(content) = entry.open()? {
            let copy = w.mesh.forge_content(c, project, &content)?;
            assert_eq!(w.mesh.deliver(reader, &copy)?, Verdict::Accepted);
        }
    }
    assert_eq!(verdict(&w, reader, &row)?, Verdict::Accepted);
    let end = w.mesh.list_known(reader, owner)?;
    assert_ne!(end, founding);

    let key = w.mesh.node(c)?.key();
    let removal = KeyRemoval::new(key, Cut::Here(Vec::new()), Vec::new(), Vec::new());
    let leaf = Leaf {
        root: project,
        last_in_root: founding,
        act: Act::Removal(Box::new(removal)),
    };
    let forged = signed(&w, founding, founding, vec![leaf], &[a, b])?;
    for entry in carried(&w, b, &forged)? {
        assert_eq!(w.mesh.deliver(reader, &entry)?, waits_for(end));
    }
    assert_eq!(verdict(&w, reader, &row)?, waits_for(end));
    // The rest places it off the line.
    sync(&mut w, c, reader)?;
    assert_eq!(verdict(&w, reader, &row)?, Verdict::Accepted);
    Ok(())
}

/// Voters that left signed a version of a record beside the line. The true
/// version with the same number gets an entry all the same, so everybody
/// learns of it.
#[test]
fn a_version_off_the_line_does_not_hide_the_true_one() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let founding = DecisionId::founding(&owner);
    w.mesh.change_list(c, owner, &[(c, EVERY_ROLE)], &[a, b])?;
    let leaf = Leaf {
        root: project,
        last_in_root: founding,
        act: Act::Change(Box::new(RecordChange {
            last: founding,
            version: RecordVersion(1),
            motion: Motion::from(&relaxed("job", "holder", b"made up")?),
        })),
    };
    let forged = signed(&w, founding, founding, vec![leaf], &[a, b])?;
    for entry in carried(&w, a, &forged)? {
        assert_eq!(
            w.mesh.deliver(c, &entry)?,
            Verdict::Refused(Refusal::OffTheLine)
        );
    }
    let draft = relaxed("job", "holder", b"true")?;
    w.mesh
        .commit_strict(c, project, &draft, RecordVersion(1), &[])?;
    let reader = newcomer(&mut w, "reader")?;
    sync(&mut w, c, reader)?;
    for at in [c, reader] {
        assert_eq!(shown(&w, at)?, Shown::Value(b"true".to_vec()));
    }
    Ok(())
}

/// One decision takes a voter off and removes a key. The owner's root then has
/// an entry for each, and whichever comes first, a reader follows the list.
#[test]
fn a_removal_shown_first_does_not_hide_the_new_list() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let key = w.mesh.node(c)?.key();
    let left = [w.mesh.member(a, EVERY_ROLE)?, w.mesh.member(b, EVERY_ROLE)?];
    let removal = [(project, key, Removing::Here(Vec::new()))];
    let step =
        w.mesh
            .node_mut(a)?
            .change_list_removing(owner, NodeList::new(left.to_vec())?, removal)?;
    let (learned, ..) = talk(&mut w, a, step, &[a, b, c])?;
    let entries: Vec<Entry> = learned
        .into_iter()
        .filter_map(|one| match one {
            Learned::Decided { entries, .. } => Some(entries),
            _ => None,
        })
        .flatten()
        .collect();
    let made = w.mesh.list_known(a, owner)?;
    assert_ne!(made, DecisionId::founding(&owner));
    let reader = newcomer(&mut w, "reader")?;
    let shows = |entry: &Entry, what: fn(&Act) -> bool| {
        matches!(entry.open(), Ok(Opened::Content(Content::Decided(decided)))
            if decided.leaf.root == Root::Principal(owner) && what(&decided.leaf.act))
    };
    let removal = entries
        .iter()
        .find(|entry| shows(entry, |act| matches!(act, Act::Removal(_))));
    let new_list = entries
        .iter()
        .find(|entry| shows(entry, |act| matches!(act, Act::List(_))));
    // Two others carry them, each in its own chain.
    let by_others = [
        (b, removal.ok_or("the removal")?),
        (c, new_list.ok_or("the list")?),
    ];
    for (by, entry) in by_others {
        let Opened::Content(content) = entry.open()? else {
            return Err("it is read".into());
        };
        let copy = w.mesh.forge_content(by, Root::Principal(owner), &content)?;
        w.mesh.deliver(reader, &copy)?;
    }
    assert_eq!(w.mesh.list_known(reader, owner)?, made);
    w.mesh.audited(reader)
}

/// A part of the decisions ends at the first one that fills it, and says that
/// there is more.
#[test]
fn decisions_go_out_in_parts() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let behind = w.mesh.snapshot(c)?;
    for version in 1..=3_u64 {
        let draft = relaxed("job", "holder", &version.to_be_bytes())?;
        w.mesh
            .commit_strict(a, project, &draft, RecordVersion(version), &[b, c])?;
    }
    w.mesh.roll_back(c, behind)?;
    for (part, expected) in [(1, 1), (1 << 20, 3)] {
        w.mesh.node_mut(a)?.set_part(part);
        let mut step = w.mesh.node_mut(c)?.catch_up(owner)?;
        let of_a = w.mesh.node(a)?.id();
        step.send.retain(|(to, _)| *to == of_a);
        let (_, asks) = step.send.pop().ok_or("c asks a")?;
        let Message::Decisions { above, more, .. } = answered(&mut w, a, c, asks)? else {
            return Err("a hands on its decisions".into());
        };
        assert_eq!((above.len(), more), (expected, expected < 3));
    }
    Ok(())
}

/// A voter of one owner asks for entries of another one. It gets none, since
/// it may not read there.
#[test]
fn a_voter_gets_no_entries_of_another_owner() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let root = second_owner(&mut w, a)?;
    let private = w.mesh.write(a, root, "note", "title", b"private")?;
    let shared = w.mesh.write(a, project, "note", "title", b"shared")?;
    let from = w.mesh.node(b)?.id();
    for (entry, is_handed) in [(shared, true), (private, false)] {
        let lacks = Message::Lacks {
            owner,
            head: head_of(&entry)?,
            after: None,
        };
        let step = w.mesh.node_mut(a)?.answer(from, lacks)?;
        assert_eq!(!step.send.is_empty(), is_handed);
    }
    Ok(())
}

/// What a voter states for one owner names no root of another one.
#[test]
fn a_statement_of_receipts_says_nothing_of_another_owner() -> Outcome {
    let (mut w, [a, b, _]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    let root = second_owner(&mut w, b)?;
    for at in [root, project] {
        w.mesh.write(b, at, "note", "title", b"a row")?;
        w.mesh.receipt(b, at)?;
    }
    let keeps = [(a, EVERY_ROLE), (b, EVERY_ROLE)];
    let members: Outcome<Vec<_>> = keeps
        .iter()
        .map(|(who, roles)| w.mesh.member(*who, *roles))
        .collect();
    let step = w
        .mesh
        .node_mut(a)?
        .change_list(owner, NodeList::new(members?)?)?;
    let (id_a, id_b) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
    let mut wire: VecDeque<_> = step.send.into();
    let mut stated = Vec::new();
    while let Some((to, message)) = wire.pop_front() {
        if to != id_b {
            continue;
        }
        for (to, message) in w.mesh.node_mut(b)?.answer(id_a, message)?.send {
            if let Message::Stated { said, .. } = &message
                && let Some((_, parts)) = &said.receipts
            {
                stated.extend(parts.iter().map(|part| part.root));
            }
            if to == id_a {
                wire.extend(w.mesh.node_mut(a)?.answer(id_b, message)?.send);
            }
        }
    }
    assert!(stated.contains(&project));
    assert!(!stated.contains(&root));
    Ok(())
}

/// A reader that was shown two changes of one list follows the first one after
/// a restart as well, whichever chain it reads first then.
#[test]
fn a_reader_follows_the_first_change_after_a_restart() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let owner = w.owner;
    let founding = DecisionId::founding(&owner);
    let mut shown = Vec::new();
    for to in [a, c] {
        let leaves = vec![hands_over(&w, to)?];
        let change = signed(&w, founding, founding, leaves, &[a, b])?;
        // Each in a chain of its own.
        let entry = carried(&w, to, &change)?.pop().ok_or("one entry")?;
        shown.push((change.decision.id(), entry));
    }
    for name in ["reader", "another reader"] {
        let reader = newcomer(&mut w, name)?;
        for (_, entry) in &shown {
            w.mesh.deliver(reader, entry)?;
        }
        let first = shown[0].0;
        assert_eq!(w.mesh.list_known(reader, owner)?, first);
        w.mesh.restart(reader)?;
        assert_eq!(w.mesh.list_known(reader, owner)?, first);
        w.mesh.audited(reader)?;
        shown.reverse();
    }
    Ok(())
}

/// Two nodes carried one version. The second copy lapses only when a later
/// version counts, and one of voters that left does not.
#[test]
fn a_version_off_the_line_replaces_no_copy() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let project = w.project;
    let founding = DecisionId::founding(&w.owner);
    let reader = newcomer(&mut w, "reader")?;
    let first = signed(&w, founding, founding, vec![sets(&w, a, b"true")?], &[a, b])?;
    let entry = carried(&w, a, &first)?.pop().ok_or("one entry")?;
    let row = w.mesh.write(c, project, "note", "title", b"a row")?;
    let copy = carried(&w, c, &first)?.pop().ok_or("one entry")?;
    let leaves = vec![hands_over(&w, c)?];
    let end = signed(&w, founding, first.decision.id(), leaves, &[a, b])?;
    let end = carried(&w, a, &end)?.pop().ok_or("one entry")?;
    for entry in [&entry, &row, &copy, &end] {
        w.mesh.deliver(reader, entry)?;
    }
    assert_eq!(verdict(&w, reader, &copy)?, Verdict::Accepted);
    let leaf = Leaf {
        root: project,
        last_in_root: founding,
        act: Act::Change(Box::new(RecordChange {
            last: founding,
            version: RecordVersion(2),
            motion: Motion::from(&relaxed("job", "holder", b"made up")?),
        })),
    };
    let forged = signed(&w, founding, founding, vec![leaf], &[a, b])?;
    for entry in carried(&w, b, &forged)? {
        assert_eq!(
            w.mesh.deliver(reader, &entry)?,
            Verdict::Refused(Refusal::OffTheLine)
        );
    }
    assert_eq!(verdict(&w, reader, &copy)?, Verdict::Accepted);
    w.mesh.audited(reader)
}

/// The entry of a new list is the last one of its decision. A reader that has
/// it holds back what lies under each root until the part for that root comes.
#[test]
fn the_entry_of_a_new_list_comes_last() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let (owner, project) = (w.owner, w.project);
    w.mesh.write(a, project, "note", "title", b"a row")?;
    w.mesh.receipt(a, project)?;
    let keeps = [(a, EVERY_ROLE), (b, EVERY_ROLE)];
    let changed = w.mesh.change_list(a, owner, &keeps, &[b, c])?;
    let makes_the_list = |entry: &Entry| {
        matches!(entry.open(), Ok(Opened::Content(Content::Decided(decided)))
            if matches!(decided.leaf.act, Act::List(_)))
    };
    assert!(changed.len() > 1);
    assert_eq!(
        changed.iter().position(makes_the_list),
        changed.len().checked_sub(1)
    );
    Ok(())
}

/// a is the sole voter and b told it its admission. Then the disk of b is put
/// back, and a does not hear of it. The owner asks a for a list of b alone, with
/// the admission that b has now. That is the newer one of the two, so a asks b
/// and decides with what b accepts.
#[test]
fn a_list_may_know_a_newer_admission_than_the_proposer() -> Outcome {
    let (mut w, [a]) = World::with([("a", EVERY_ROLE)])?;
    let b = newcomer(&mut w, "b")?;
    let owner = w.owner;
    let id_b = w.mesh.node(b)?.id();
    let word = w.mesh.node_mut(b)?.catch_up(owner)?;
    talk(&mut w, b, word, &[a, b])?;
    w.mesh.node_mut(b)?.renew_admission()?;
    let nodes = NodeList::new(vec![w.mesh.member(b, EVERY_ROLE)?])?;
    let mut step = w.mesh.node_mut(a)?.change_list(owner, nodes)?;
    let (_, ask) = step.send.pop().ok_or("a asks b")?;
    assert!(step.outcomes.is_empty());
    let answer = answered(&mut w, b, a, ask)?;
    let heard = w.mesh.node_mut(a)?.answer(id_b, answer)?;
    let is_decided = |one: &Learned| matches!(one, Learned::Decided { .. });
    assert!(heard.outcomes.iter().any(is_decided), "{heard:?}");
    Ok(())
}

/// The disk of b goes back over many starts. So it counts fewer starts than when
/// b spoke before, and its new admission is the newer one all the same. A word
/// from before that comes last takes nothing back.
#[test]
fn a_word_from_before_the_disk_went_back_is_the_older_one() -> Outcome {
    let (mut w, [a]) = World::with([("a", EVERY_ROLE)])?;
    let b = newcomer(&mut w, "b")?;
    let owner = w.owner;
    let id_b = w.mesh.node(b)?.id();
    w.mesh.advance(1);
    w.mesh.node_mut(b)?.renew_admission()?;
    let copy = w.mesh.snapshot(b)?;
    for _ in 0..5 {
        w.mesh.restart(b)?;
    }
    w.mesh.advance(1);
    w.mesh.node_mut(b)?.renew_admission()?;
    let before = w.mesh.member(b, EVERY_ROLE)?;
    let mut said = w.mesh.node_mut(b)?.catch_up(owner)?.send;
    let (_, old_word) = said.pop().ok_or("b tells a")?;
    let _ = w.mesh.node_mut(a)?.answer(id_b, old_word.clone())?;

    w.mesh.roll_back(b, copy)?;
    w.mesh.advance(1);
    w.mesh.node_mut(b)?.renew_admission()?;
    let now = w.mesh.member(b, EVERY_ROLE)?;
    assert!(now.admission > before.admission);
    let mut said = w.mesh.node_mut(b)?.catch_up(owner)?.send;
    let (_, new_word) = said.pop().ok_or("b tells a")?;
    let _ = w.mesh.node_mut(a)?.answer(id_b, new_word)?;
    let _ = w.mesh.node_mut(a)?.answer(id_b, old_word)?;

    // A list with what b had before is refused at once.
    let old = NodeList::new(vec![before])?;
    let step = w.mesh.node_mut(a)?.change_list(owner, old)?;
    let is_replaced = |one: &Learned| {
        matches!(
            one,
            Learned::Refused(ProposalRefused::Decision(DecisionRefused::List(
                ListRefused::AdmissionReplaced(node)
            ))) if *node == id_b
        )
    };
    assert!(step.outcomes.iter().any(is_replaced), "{step:?}");
    assert!(step.send.is_empty());
    // One with what it has now is decided.
    let mut step = w
        .mesh
        .node_mut(a)?
        .change_list(owner, NodeList::new(vec![now])?)?;
    let (_, ask) = step.send.pop().ok_or("a asks b")?;
    let answer = answered(&mut w, b, a, ask)?;
    let heard = w.mesh.node_mut(a)?.answer(id_b, answer)?;
    let is_decided = |one: &Learned| matches!(one, Learned::Decided { .. });
    assert!(heard.outcomes.iter().any(is_decided), "{heard:?}");
    Ok(())
}

/// A voter that stays on the list accepted the new one, and then its disk was
/// put back. The acceptance is void. The change is given up only when too few
/// voters of the new list are left.
#[test]
fn a_voter_that_stays_accepts_again_after_it_was_put_back() -> Outcome {
    for stays in [2, 3] {
        let (mut w, [a, b, c]) = World::trio()?;
        let owner = w.owner;
        let lender = newcomer(&mut w, "it signs receipts")?;
        let mut members = vec![w.mesh.member(lender, RECEIPTS)?];
        for who in [a, b, c].into_iter().take(stays) {
            members.push(w.mesh.member(who, EVERY_ROLE)?);
        }
        let nodes = NodeList::new(members)?;
        let step = w.mesh.node_mut(a)?.change_list(owner, nodes)?;
        let (id_a, id_b) = (w.mesh.node(a)?.id(), w.mesh.node(b)?.id());
        let mut send = step.send;
        send.retain(|(to, _)| *to == id_b);
        let (_, ask) = send.pop().ok_or("a asks b")?;
        let accepted = answered(&mut w, b, a, ask)?;
        w.mesh.node_mut(b)?.renew_admission()?;
        let step = w.mesh.node_mut(b)?.catch_up(owner)?;
        let mut heard = Step::default();
        let words = step.send.into_iter().filter(|(to, _)| *to == id_a);
        for message in words.map(|(_, word)| word).chain([accepted]) {
            heard.join(w.mesh.node_mut(a)?.answer(id_b, message)?);
        }
        let is_given_up = heard.outcomes.iter().any(|one| {
            matches!(one, Learned::Refused(ProposalRefused::Decision(
                DecisionRefused::List(ListRefused::AdmissionReplaced(node)))) if *node == id_b)
        });
        assert_eq!(is_given_up, stays == 2, "{:?}", heard.outcomes);
        let goes_on = heard.send.iter().any(
            |(_, message)| matches!(message, Message::Ask { wants, .. } if wants.receipts.is_some()),
        );
        assert!(!goes_on, "b did not accept under its new admission");
    }
    Ok(())
}

/// Voters of a later list sign a change above a decision of an earlier list,
/// which ended without it. That change says nothing of the earlier list, so the
/// decision stays off the line, also when it is shown last.
#[test]
fn a_later_list_places_no_decision_of_an_earlier_one() -> Outcome {
    for shown_last in [true, false] {
        let (mut w, [a, b, c]) = World::trio()?;
        let owner = w.owner;
        let founding = DecisionId::founding(&owner);
        let reader = newcomer(&mut w, "reader")?;
        let first = signed(&w, founding, founding, vec![hands_over(&w, a)?], &[a, b])?;
        let list = first.decision.id();
        let late = signed(&w, founding, founding, vec![sets(&w, a, b"late")?], &[a, b])?;
        let mut leaf = hands_over(&w, c)?;
        leaf.last_in_root = list;
        let second = signed(&w, list, late.decision.id(), vec![leaf], &[a])?;
        let first = carried(&w, a, &first)?.pop().ok_or("one entry")?;
        w.mesh.deliver(a, &first)?;
        let second = carried(&w, a, &second)?.pop().ok_or("one entry")?;
        let late = carried(&w, b, &late)?.pop().ok_or("one entry")?;
        let order = if shown_last {
            [&first, &second, &late]
        } else {
            [&first, &late, &second]
        };
        for entry in order {
            w.mesh.deliver(reader, entry)?;
        }
        assert_eq!(
            verdict(&w, reader, &late)?,
            Verdict::Refused(Refusal::OffTheLine)
        );
        w.mesh.audited(reader)?;
    }
    Ok(())
}

/// A node that only asks for decisions shows what it holds. A voter that lacks
/// that asks for it, and two that lack what the other holds do not go on
/// asking.
#[test]
fn a_voter_asks_a_node_that_shows_a_decision_that_it_lacks() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let owner = w.owner;
    let founding = DecisionId::founding(&owner);
    let ids = [w.mesh.node(a)?.id(), w.mesh.node(c)?.id()];
    let decision = signed(&w, founding, founding, vec![sets(&w, a, b"x")?], &[a, b])?;
    let above = vec![decision.clone()];
    let told = Message::Decisions {
        owner,
        above,
        more: false,
    };
    let from = w.mesh.node(b)?.id();
    let _ = w.mesh.node_mut(a)?.answer(from, told)?;
    let asks = w.mesh.node_mut(a)?.catch_up(owner)?;
    w.mesh.carry_messages(a, asks, &[c])?;
    assert_eq!(
        w.mesh.node(c)?.newest_decision(owner)?.0,
        decision.decision.id()
    );

    // One of another line, which nobody can hand over.
    let other = signed(&w, founding, founding, vec![sets(&w, a, b"y")?], &[a, b])?;
    let unknown = |admission| Message::Behind {
        owner,
        finished: other.decision.id(),
        admission,
    };
    let admission = w.mesh.node(a)?.admission();
    let first = w.mesh.node_mut(c)?.answer(ids[0], unknown(admission))?;
    assert!(matches!(
        first.send.as_slice(),
        [(to, Message::Behind { finished, .. })]
            if *to == ids[0] && *finished == decision.decision.id()
    ));
    let second = w.mesh.node_mut(c)?.answer(ids[0], unknown(admission))?;
    assert!(second.send.is_empty());
    Ok(())
}
