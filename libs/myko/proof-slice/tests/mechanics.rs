//! What the nodes already do on their own, beneath the proof cases.
//!
//! These are the parts of ignored cases that this build performs. They pass
//! today, so a later unit that breaks one of them is caught before its case
//! turns green.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{Delivery, Entry, Malformed, Roles, Signs, Unsound};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Awaiting, Comparison, Fork, HeadReading, Refusal, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of};

#[test]
fn a_withheld_entry_is_told_from_a_lost_one() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let first = w.mesh.write(writer, w.project, "a", "title", b"one")?;
    let private = w.mesh.write(writer, w.project, "b", "title", b"two")?;
    let third = w.mesh.write(writer, w.project, "a", "title", b"three")?;
    let chain = first.header().chain();

    assert_eq!(w.mesh.deliver(peer, &first)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver_header(peer, &private)?, Verdict::Withheld);
    assert_eq!(w.mesh.deliver(peer, &third)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.node(peer)?.head(&chain)?,
        HeadReading::Current(head_of(&third)?)
    );

    let unlucky = w.mesh.start("unlucky")?;
    w.join(unlucky)?;
    assert_eq!(w.mesh.deliver(unlucky, &first)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.deliver(unlucky, &third)?,
        Verdict::Pending(Awaiting::Predecessor {
            chain,
            number: head_of(&private)?.number,
        })
    );
    assert_eq!(
        w.mesh.node(unlucky)?.head(&chain)?,
        HeadReading::Current(head_of(&first)?)
    );

    // The content arrives later, for a header the peer already holds, and
    // the lost entry arrives for the node that waited for it.
    assert_eq!(w.mesh.deliver(peer, &private)?, Verdict::Accepted);
    let held = w
        .mesh
        .node(peer)?
        .journal()
        .entry(&private.header().id())?
        .ok_or("the peer dropped the entry")?;
    assert_eq!(held.delivery(), &Delivery::Full(private.clone()));
    assert_eq!(w.mesh.deliver(unlucky, &private)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(unlucky, &third)?, Some(Shelf::Accepted));
    Ok(())
}

/// A writer that signed two entries with one number, among five voters.
/// Three of them saw the left entry only, and one the right.
struct Split {
    world: World,
    left: Entry,
    right: Entry,
    saw_left: [Who; 3],
    saw_right: Who,
    fork: Fork,
}

fn split() -> Outcome<Split> {
    let (mut world, [writer, saw_right, saw_left @ ..]) =
        World::of(["writer", "right", "left one", "left two", "left three"])?;
    let disk = world.mesh.snapshot(writer)?;
    let left = world
        .mesh
        .write(writer, world.project, "note", "title", b"left")?;
    world.mesh.roll_back(writer, disk)?;
    let right = world
        .mesh
        .write(writer, world.project, "note", "title", b"right")?;
    for node in saw_left {
        assert_eq!(world.mesh.deliver(node, &left)?, Verdict::Accepted);
    }
    assert_eq!(world.mesh.deliver(saw_right, &right)?, Verdict::Accepted);
    let fork = Fork {
        key: world.mesh.node(writer)?.key(),
        chain: left.header().chain(),
        number: head_of(&left)?.number,
    };
    Ok(Split {
        world,
        left,
        right,
        saw_left,
        saw_right,
        fork,
    })
}

#[test]
fn a_forked_entry_stands_only_with_receipts_from_a_majority() -> Outcome {
    let Split {
        mut world,
        left,
        right,
        saw_left,
        fork,
        ..
    } = split()?;
    let mut receipts = Vec::new();
    for signer in saw_left {
        receipts.push(world.mesh.receipt(signer, world.project)?);
    }
    let [first, second, third] = receipts.as_slice() else {
        return Err("three signers saw the left entry".into());
    };

    let entries_first = world.mesh.start("entries first")?;
    world.join(entries_first)?;
    assert_eq!(world.mesh.deliver(entries_first, &left)?, Verdict::Accepted);
    assert_eq!(
        world.mesh.deliver(entries_first, &right)?,
        Verdict::Forked(fork)
    );
    for receipt in [first, second] {
        assert_eq!(
            world.mesh.deliver(entries_first, receipt)?,
            Verdict::Accepted
        );
        for branch in [&left, &right] {
            assert_eq!(
                world.mesh.shelf(entries_first, branch)?,
                Some(Shelf::Held),
                "a branch stood without a majority of the five voters"
            );
        }
    }
    assert_eq!(world.mesh.deliver(entries_first, third)?, Verdict::Accepted);

    let receipts_first = world.mesh.start("receipts first")?;
    world.join(receipts_first)?;
    for entry in [third, second, first, &right, &left] {
        world.mesh.deliver(receipts_first, entry)?;
    }
    for node in [entries_first, receipts_first] {
        assert_eq!(world.mesh.shelf(node, &left)?, Some(Shelf::Accepted));
        assert_eq!(world.mesh.shelf(node, &right)?, Some(Shelf::Held));
        assert!(world.mesh.node(node)?.is_frozen(&fork.key)?);
    }
    Ok(())
}

#[test]
fn receipts_for_both_branches_let_neither_stand() -> Outcome {
    let Split {
        mut world,
        left,
        right,
        saw_left: [one, two, _],
        saw_right,
        ..
    } = split()?;
    let mut receipts = Vec::new();
    for signer in [one, two, saw_right] {
        receipts.push(world.mesh.receipt(signer, world.project)?);
    }
    let reader = world.mesh.start("reader")?;
    world.join(reader)?;
    for entry in [&left, &right].into_iter().chain(&receipts) {
        world.mesh.deliver(reader, entry)?;
    }
    for branch in [&left, &right] {
        assert_eq!(world.mesh.shelf(reader, branch)?, Some(Shelf::Held));
    }
    Ok(())
}

#[test]
fn a_receipt_from_a_signer_with_no_vote_never_counts_toward_a_fork() -> Outcome {
    let receipts_only = Roles {
        signs: Signs::Receipts,
        hosts_proof_page: false,
    };
    let (mut world, [writer, voter, _, one, two, three]) = World::with([
        ("writer", EVERY_ROLE),
        ("voter", EVERY_ROLE),
        ("other voter", EVERY_ROLE),
        ("signer one", receipts_only),
        ("signer two", receipts_only),
        ("signer three", receipts_only),
    ])?;
    let disk = world.mesh.snapshot(writer)?;
    let left = world
        .mesh
        .write(writer, world.project, "note", "title", b"left")?;
    world.mesh.roll_back(writer, disk)?;
    let right = world
        .mesh
        .write(writer, world.project, "note", "title", b"right")?;

    // Four of the six receipt signers sign for the left entry. Only one of
    // them is among the three voters.
    let mut receipts = Vec::new();
    for signer in [voter, one, two, three] {
        assert_eq!(world.mesh.deliver(signer, &left)?, Verdict::Accepted);
        receipts.push(world.mesh.receipt(signer, world.project)?);
    }
    let reader = world.mesh.start("reader")?;
    world.join(reader)?;
    for entry in [&left, &right].into_iter().chain(&receipts) {
        world.mesh.deliver(reader, entry)?;
    }
    for receipt in &receipts {
        assert_eq!(world.mesh.shelf(reader, receipt)?, Some(Shelf::Accepted));
    }
    for branch in [&left, &right] {
        assert_eq!(world.mesh.shelf(reader, branch)?, Some(Shelf::Held));
    }
    Ok(())
}

#[test]
fn a_restart_between_writing_and_sending_causes_no_fork() -> Outcome {
    let (mut w, [node, peer]) = World::pair()?;
    let unsent = w.mesh.write(node, w.project, "note", "title", b"one")?;
    w.mesh.restart(node)?;
    let next = w.mesh.write(node, w.project, "note", "title", b"two")?;
    assert!(next.header().fields().starts > unsent.header().fields().starts);
    for entry in [&unsent, &next] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    assert_eq!(
        w.mesh.node(peer)?.head(&next.header().chain())?,
        HeadReading::Current(head_of(&next)?)
    );
    Ok(())
}

#[test]
fn a_rolled_back_node_can_learn_it_is_behind_and_forks_if_it_writes() -> Outcome {
    let (mut w, [node, peer]) = World::pair()?;
    let backup = w.mesh.snapshot(node)?;
    let lost = w.mesh.write(node, w.project, "note", "title", b"one")?;
    assert_eq!(w.mesh.deliver(peer, &lost)?, Verdict::Accepted);
    w.mesh.roll_back(node, backup)?;
    assert_eq!(
        w.mesh.node(node)?.compare(&head_of(&lost)?)?,
        Comparison::TheyAreAhead
    );

    let unaware = w.mesh.write(node, w.project, "note", "title", b"two")?;
    // NOTE(ts): the two heads have one number. Only their ids differ, so a
    // comparison of numbers alone would call the copies equal.
    assert_eq!(head_of(&unaware)?.number, head_of(&lost)?.number);
    assert_eq!(
        w.mesh.node(peer)?.compare(&head_of(&unaware)?)?,
        Comparison::Diverged
    );
    assert!(matches!(
        w.mesh.deliver(peer, &unaware)?,
        Verdict::Forked(_)
    ));
    for branch in [&lost, &unaware] {
        assert_eq!(w.mesh.shelf(peer, branch)?, Some(Shelf::Held));
    }
    assert!(
        w.mesh
            .write(peer, w.project, "note", "title", b"three")
            .is_ok(),
        "a fork of one key froze another"
    );
    Ok(())
}

#[test]
fn bytes_that_were_changed_on_the_way_are_refused_and_not_kept() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let entry = w.mesh.write(writer, w.project, "note", "title", b"one")?;
    let sent = Delivery::Full(entry.clone()).encode();

    let mut longer = sent.clone();
    longer.push(0);
    assert!(matches!(
        w.mesh.deliver_bytes(peer, &longer)?,
        Verdict::Refused(Refusal::Malformed(Malformed::Trailing(_)))
    ));
    let mut altered = sent;
    let last = altered.last_mut().ok_or("the delivery is empty")?;
    *last ^= 1;
    assert_eq!(
        w.mesh.deliver_bytes(peer, &altered)?,
        Verdict::Refused(Refusal::Unsound(Unsound::ContentMismatch))
    );
    assert_eq!(w.mesh.shelf(peer, &entry)?, None);
    Ok(())
}
