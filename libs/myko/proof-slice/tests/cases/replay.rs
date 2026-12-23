use myko_entry::{Authority, Delivery, Edit, Seen, Subject};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Awaiting, Draft, HeadReading, Refusal, Verdict};
use myko_proof_slice::{Outcome, Shown, World, head_of, note, relaxed};

/// One writer emits visible entry A1, private B2, visible A3. A peer granted
/// only A validates and resumes without B’s content, and can tell a withheld
/// entry from a lost one
#[test]
#[ignore = "needs statements: a grant; then walks: the serving gate"]
fn filtered_replay() -> Outcome {
    // NOTE(ts): the grant is signed by a third node, whose chain holds nothing
    // before it, so the peer can accept it without the writer's entries.
    let (mut w, [writer, peer, granter]) = World::trio()?;
    let a1 = w.mesh.write(writer, w.project, "a", "title", b"one")?;
    let b2 = w.mesh.write(writer, w.project, "b", "title", b"two")?;
    let a3 = w.mesh.write(writer, w.project, "a", "title", b"three")?;
    let chain = a1.header().chain();
    let grant = w.mesh.grant(granter, w.project, peer, "a")?;
    assert_eq!(w.mesh.deliver(peer, &grant)?, Verdict::Accepted);

    // The walk is interrupted after A1 and resumed from its cursor. The
    // resumed walk starts after A1 and sends nothing twice.
    let through = head_of(&a1)?.number;
    let (first, cursor) = w.mesh.serve_through(writer, peer, &chain, through)?;
    assert_eq!(first, [Verdict::Duplicate, Verdict::Accepted]);
    assert_eq!(cursor.chain, chain);
    assert_eq!(cursor.after, through);
    assert_eq!(
        w.mesh.node(peer)?.head(&chain)?,
        HeadReading::Current(head_of(&a1)?)
    );
    assert_eq!(
        w.mesh.resume(writer, peer, &cursor)?,
        [Verdict::Withheld, Verdict::Accepted]
    );
    let node = w.mesh.node(peer)?;
    assert_eq!(node.head(&chain)?, HeadReading::Current(head_of(&a3)?));
    let held = node
        .journal()
        .entry(&b2.header().id())?
        .ok_or("the peer holds nothing of the private entry")?;
    assert!(matches!(held.delivery(), Delivery::Withheld(_)));

    // A second peer loses the private entry instead of being refused it.
    let unlucky = w.mesh.start("unlucky")?;
    w.join(unlucky)?;
    assert_eq!(w.mesh.deliver(unlucky, &a1)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.deliver(unlucky, &a3)?,
        Verdict::Pending(Awaiting::Predecessor {
            chain,
            number: head_of(&b2)?.number,
        })
    );
    Ok(())
}

/// That peer is then granted B. It receives B2 even though it has already
/// seen sequence 3. A high-water mark per writer alone would lose B2
#[test]
#[ignore = "needs statements: a grant; then walks: widening"]
fn widening() -> Outcome {
    // NOTE(ts): a third node signs both grants, so the peer holds every entry
    // before each one when it arrives.
    let (mut w, [writer, peer, granter]) = World::trio()?;
    let a1 = w.mesh.write(writer, w.project, "a", "title", b"one")?;
    let b2 = w.mesh.write(writer, w.project, "b", "title", b"two")?;
    let a3 = w.mesh.write(writer, w.project, "a", "title", b"three")?;
    let chain = a1.header().chain();
    let narrow = w.mesh.grant(granter, w.project, peer, "a")?;
    assert_eq!(w.mesh.deliver(peer, &narrow)?, Verdict::Accepted);
    w.mesh.serve(writer, peer, &chain)?;
    let narrow_copy = w
        .mesh
        .node(peer)?
        .journal()
        .entry(&b2.header().id())?
        .ok_or("the peer holds nothing of the private entry")?;
    assert!(matches!(narrow_copy.delivery(), Delivery::Withheld(_)));
    assert_eq!(
        w.mesh.node(peer)?.head(&chain)?,
        HeadReading::Current(head_of(&a3)?)
    );

    let wider = w.mesh.grant(granter, w.project, peer, "b")?;
    assert_eq!(w.mesh.deliver(peer, &wider)?, Verdict::Accepted);
    w.mesh.serve(writer, peer, &chain)?;
    let held = w
        .mesh
        .node(peer)?
        .journal()
        .entry(&b2.header().id())?
        .ok_or("the peer holds nothing of the private entry")?;
    assert_eq!(held.delivery(), &Delivery::Full(b2));
    Ok(())
}

/// A write is replayed before and after a removal on two replicas. Both end
/// with the same visibility
#[test]
fn removal_and_replay_order() -> Outcome {
    // NOTE(ts): the receipt is signed on a fourth designated node. Signed on
    // the granter, the removal would link to it and wait for it.
    let (mut w, [granter, before, after, signer]) = World::of(["a", "b", "c", "d"])?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    // An entry before the one the removal names. It stands too, so the
    // removal accepts a chain up to an entry and not that entry alone.
    let first = w.mesh.write_under(
        guest,
        &grant,
        w.project,
        &relaxed("note", "body", b"before")?,
    )?;
    let write = w.mesh.write_under(
        guest,
        &grant,
        w.project,
        &relaxed("note", "title", b"hello")?,
    )?;
    let late = w.mesh.write_under(
        guest,
        &grant,
        w.project,
        &relaxed("note", "title", b"after the removal")?,
    )?;
    // NOTE(ts): the removal names `write` as the last accepted entry on the
    // guest's chain. That alone decides. `late` is past it, so it does not
    // stand, and no receipt is needed for `write` to stand.
    for entry in [&first, &write, &late] {
        w.mesh.deliver(granter, entry)?;
    }
    for entry in [&grant, &first, &write, &late] {
        w.mesh.deliver(signer, entry)?;
    }
    let receipt = w.mesh.receipt(signer, w.project)?;
    let removal = w.mesh.remove(granter, w.project, &grant, &write)?;
    for entry in [&grant, &first, &write, &late, &removal] {
        w.mesh.deliver(before, entry)?;
    }
    // The second replica holds the removal before any write under the
    // grant, and receives the guest's chain in order. So it keeps `late`,
    // and the removal decides for an entry that came after it.
    for entry in [&grant, &removal, &first, &write, &late] {
        w.mesh.deliver(after, entry)?;
    }
    for node in [before, after] {
        assert!(w.mesh.visible(node, w.project, &first)?);
        assert!(w.mesh.visible(node, w.project, &write)?);
        assert!(!w.mesh.visible(node, w.project, &late)?);
        assert_eq!(w.mesh.shelf(node, &late)?, Some(Shelf::Held));
    }

    // The receipt covers `late` and was signed before the removal. Handed
    // to both replicas afterwards, it changes nothing.
    for node in [before, after] {
        assert_eq!(w.mesh.deliver(node, &receipt)?, Verdict::Accepted);
        assert!(w.mesh.visible(node, w.project, &first)?);
        assert!(w.mesh.visible(node, w.project, &write)?);
        assert!(!w.mesh.visible(node, w.project, &late)?);
    }
    Ok(())
}

/// The same entries applied in opposite orders on two nodes give the same
/// state and the same collisions
#[test]
#[ignore = "needs merge: state by field, and collisions"]
fn reverse_replay() -> Outcome {
    let (mut w, [one, two, forward]) = World::trio()?;
    let backward = w.mesh.start("backward")?;
    w.join(backward)?;
    let title_one = w.mesh.write(one, w.project, "note", "title", b"from one")?;
    let body = w.mesh.write(one, w.project, "note", "body", b"text")?;
    let title_two = w.mesh.write(two, w.project, "note", "title", b"from two")?;

    for entry in [&title_one, &body, &title_two] {
        assert_eq!(w.mesh.deliver(forward, entry)?, Verdict::Accepted);
    }
    // In the exact reverse order the body arrives before the entry that
    // precedes it in its chain. It waits, and stands once that arrives.
    assert_eq!(w.mesh.deliver(backward, &title_two)?, Verdict::Accepted);
    assert!(matches!(
        w.mesh.deliver(backward, &body)?,
        Verdict::Pending(Awaiting::Predecessor { .. })
    ));
    assert_eq!(w.mesh.deliver(backward, &title_one)?, Verdict::Accepted);
    for entry in [&title_one, &body, &title_two] {
        assert_eq!(w.mesh.shelf(backward, entry)?, Some(Shelf::Accepted));
    }
    for field in ["title", "body"] {
        assert_eq!(
            sorted(w.mesh.shown(forward, w.project, "note", field)?),
            sorted(w.mesh.shown(backward, w.project, "note", field)?)
        );
    }
    assert_eq!(
        w.mesh.shown(forward, w.project, "note", "body")?,
        Shown::Value(b"text".to_vec())
    );
    let Shown::Collision(mut values) = w.mesh.shown(forward, w.project, "note", "title")? else {
        return Err("the concurrent titles did not show as a collision".into());
    };
    values.sort();
    assert_eq!(values, [b"from one".to_vec(), b"from two".to_vec()]);
    Ok(())
}

/// A collision's values in one order, so two nodes compare as sets.
fn sorted(shown: Shown) -> Shown {
    match shown {
        Shown::Collision(mut values) => {
            values.sort();
            Shown::Collision(values)
        }
        other => other,
    }
}

/// One node writes a field twice and another writes it once from the same
/// base. The result is a collision, not a silent win
#[test]
#[ignore = "needs merge: writes that name what they had seen, and collisions"]
fn concurrent_offline_edits() -> Outcome {
    let (mut w, [twice, once]) = World::pair()?;
    let base = w.mesh.write(twice, w.project, "note", "title", b"base")?;
    assert_eq!(w.mesh.deliver(once, &base)?, Verdict::Accepted);

    let first = w.mesh.write_seen(
        twice,
        w.project,
        &relaxed("note", "title", b"twice, first")?,
    )?;
    let second = w.mesh.write_seen(
        twice,
        w.project,
        &relaxed("note", "title", b"twice, second")?,
    )?;
    let single = w
        .mesh
        .write_seen(once, w.project, &relaxed("note", "title", b"once")?)?;
    for entry in [&first, &second] {
        assert_eq!(w.mesh.deliver(once, entry)?, Verdict::Accepted);
    }
    assert_eq!(w.mesh.deliver(twice, &single)?, Verdict::Accepted);

    let shown = w.mesh.shown(twice, w.project, "note", "title")?;
    assert_eq!(shown, w.mesh.shown(once, w.project, "note", "title")?);
    let Shown::Collision(mut values) = shown else {
        return Err(format!("one side won silently: {shown:?}").into());
    };
    values.sort();
    assert_eq!(values, [b"once".to_vec(), b"twice, second".to_vec()]);
    Ok(())
}

/// A node writes offline while the designated nodes make a checkpoint without
/// it. On reconnect its chain continues past the cut. A field whose named
/// predecessor is the checkpoint's winner is replaced, and any other is a
/// collision. Nothing is lost, and a holder that trimmed refuses a stray fork
/// from before the cut and keeps it as evidence
#[test]
#[ignore = "needs merge: writes that name what they had seen; then checkpoints: a cut, trimming, and links to a cut"]
fn offline_writer_across_a_checkpoint() -> Outcome {
    let (mut w, [offline, first, second]) = World::trio()?;
    let before_any_write = w.mesh.snapshot(offline)?;
    let early = w.mesh.write(offline, w.project, "note", "tag", b"early")?;
    let title = w.mesh.write(first, w.project, "note", "title", b"base")?;
    let body = w.mesh.write(first, w.project, "note", "body", b"base")?;
    for node in [first, second] {
        assert_eq!(w.mesh.deliver(node, &early)?, Verdict::Accepted);
    }
    for entry in [&title, &body] {
        for node in [offline, second] {
            assert_eq!(w.mesh.deliver(node, entry)?, Verdict::Accepted);
        }
    }

    // The node is offline from here. It replaces both fields from the base.
    let offline_title =
        w.mesh
            .write_seen(offline, w.project, &relaxed("note", "title", b"offline")?)?;
    let offline_body =
        w.mesh
            .write_seen(offline, w.project, &relaxed("note", "body", b"offline")?)?;

    // The voters replace the body, so the base title is the checkpoint's
    // winner and the base body is not.
    let newer_body = w
        .mesh
        .write_seen(second, w.project, &relaxed("note", "body", b"newer")?)?;
    assert_eq!(w.mesh.deliver(first, &newer_body)?, Verdict::Accepted);
    let checkpoint = w.mesh.checkpoint(first, w.project, &[first, second])?;
    assert_eq!(w.mesh.deliver(second, &checkpoint)?, Verdict::Accepted);
    assert!(w.mesh.trim(first, &checkpoint)? > 0);

    for entry in [&offline_title, &offline_body] {
        assert_eq!(w.mesh.deliver(first, entry)?, Verdict::Accepted);
    }
    assert_eq!(
        w.mesh.shown(first, w.project, "note", "title")?,
        Shown::Value(b"offline".to_vec())
    );
    let Shown::Collision(mut values) = w.mesh.shown(first, w.project, "note", "body")? else {
        return Err("a concurrent field did not show as a collision".into());
    };
    values.sort();
    assert_eq!(values, [b"newer".to_vec(), b"offline".to_vec()]);

    // A second entry at the number of `early`, which is before the cut.
    let now = w.mesh.snapshot(offline)?;
    w.mesh.roll_back(offline, before_any_write)?;
    let stray = w.mesh.write(offline, w.project, "note", "tag", b"stray")?;
    w.mesh.roll_back(offline, now)?;
    assert_eq!(head_of(&stray)?.number, head_of(&early)?.number);
    assert_eq!(
        w.mesh.deliver(first, &stray)?,
        Verdict::Refused(Refusal::BeforeCheckpoint)
    );
    assert!(w.mesh.kept_as_evidence(first, &stray)?);
    assert!(!w.mesh.node(first)?.is_frozen(&w.mesh.node(offline)?.key()));
    Ok(())
}

/// A node holding a parent without its local children edits the parent and
/// sends it back. The children on the full node are intact, and no sweep ran
/// on the partial copy
#[test]
#[ignore = "needs statements: a grant; then walks: a partial copy; then merge"]
fn partial_copy_with_local_children() -> Outcome {
    let (mut w, [full, granter]) = World::pair()?;
    let partial = w.mesh.start("partial")?;
    w.join(partial)?;
    let parent = w.mesh.write(full, w.project, "parent", "title", b"old")?;
    let child = w
        .mesh
        .write(full, w.project, "parent/child", "title", b"kept")?;
    // NOTE(ts): the other designated node signs the grant, so the partial
    // copy holds every entry before it without holding the child.
    let grant = w.mesh.grant(granter, w.project, partial, "parent")?;
    assert_eq!(w.mesh.deliver(partial, &grant)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(full, &grant)?, Verdict::Accepted);
    w.mesh.serve(full, partial, &parent.header().chain())?;
    // The grant names the parent alone, so the copy holds the child's header
    // at most, never its content.
    let held = w
        .mesh
        .node(partial)?
        .journal()
        .entry(&child.header().id())?;
    assert!(
        held.is_none_or(|record| matches!(record.delivery(), Delivery::Withheld(_))),
        "the partial copy holds the child"
    );

    let edit = w.mesh.write_under(
        partial,
        &grant,
        w.project,
        &relaxed("parent", "title", b"new")?,
    )?;
    assert_eq!(w.mesh.deliver(full, &edit)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(full, &edit)?, Some(Shelf::Accepted));
    assert_eq!(
        w.mesh.shown(full, w.project, "parent", "title")?,
        Shown::Value(b"new".to_vec())
    );
    assert_eq!(
        w.mesh.shown(full, w.project, "parent/child", "title")?,
        Shown::Value(b"kept".to_vec())
    );
    assert_eq!(w.mesh.sweeps(partial)?, 0);

    // A control: the full node removes a parent it holds whole. Its child
    // lost its parent, a sweep runs there, and the partial copy still ran
    // none.
    let other = w.mesh.write(full, w.project, "other", "title", b"gone")?;
    let orphan = w
        .mesh
        .write(full, w.project, "other/child", "title", b"orphan")?;
    let removed = w.mesh.node_mut(full)?.write(
        w.project,
        Draft {
            ty: note(),
            subject: Subject::Entity("other".into()),
            edit: Edit::Remove(Seen::default()),
            authority: Authority::Relaxed,
        },
    )?;
    for entry in [&other, &orphan, &removed] {
        assert_eq!(w.mesh.shelf(full, entry)?, Some(Shelf::Accepted));
    }
    assert!(
        w.mesh.sweeps(full)? > 0,
        "removing a parent with a child ran no sweep"
    );
    assert_eq!(
        w.mesh.shown(full, w.project, "other/child", "title")?,
        Shown::Absent
    );
    assert_eq!(w.mesh.sweeps(partial)?, 0);
    Ok(())
}
