use myko_entry::Delivery;
use myko_journal::{Journal as _, Shelf};
use myko_node::{Awaiting, HeadReading, Verdict};
use myko_proof_slice::{Outcome, Shown, World, head_of, relaxed};

/// One writer emits visible entry A1, private B2, visible A3. A peer granted
/// only A validates and resumes without B’s content, and can tell a withheld
/// entry from a lost one
#[test]
#[ignore = "needs statements: a grant; then walks: the serving gate"]
fn filtered_replay() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let a1 = w.mesh.write(writer, w.project, "a", "title", b"one")?;
    let b2 = w.mesh.write(writer, w.project, "b", "title", b"two")?;
    let a3 = w.mesh.write(writer, w.project, "a", "title", b"three")?;
    let chain = a1.header().chain();
    let grant = w.mesh.grant(writer, w.project, peer, "a")?;
    assert_eq!(w.mesh.deliver(peer, &grant)?, Verdict::Accepted);

    assert_eq!(
        w.mesh.serve(writer, peer, &chain)?,
        [
            Verdict::Duplicate,
            Verdict::Accepted,
            Verdict::Withheld,
            Verdict::Accepted
        ]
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
    let (mut w, [writer, peer]) = World::pair()?;
    let a1 = w.mesh.write(writer, w.project, "a", "title", b"one")?;
    let b2 = w.mesh.write(writer, w.project, "b", "title", b"two")?;
    w.mesh.write(writer, w.project, "a", "title", b"three")?;
    let chain = a1.header().chain();
    let narrow = w.mesh.grant(writer, w.project, peer, "a")?;
    assert_eq!(w.mesh.deliver(peer, &narrow)?, Verdict::Accepted);
    w.mesh.serve(writer, peer, &chain)?;

    let wider = w.mesh.grant(writer, w.project, peer, "b")?;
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
#[ignore = "needs statements: a grant and its removal"]
fn removal_and_replay_order() -> Outcome {
    let (mut w, [granter, before, after]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let write = w.mesh.write_under(
        guest,
        &grant,
        w.project,
        &relaxed("note", "title", b"hello")?,
    )?;
    let removal = w.mesh.remove(granter, w.project, &grant)?;

    for entry in [&grant, &write, &removal] {
        w.mesh.deliver(before, entry)?;
    }
    for entry in [&grant, &removal, &write] {
        w.mesh.deliver(after, entry)?;
    }
    assert_eq!(
        w.mesh.visible(before, w.project, &write)?,
        w.mesh.visible(after, w.project, &write)?
    );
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
    for entry in [&title_two, &title_one, &body] {
        assert_eq!(w.mesh.deliver(backward, entry)?, Verdict::Accepted);
    }
    for field in ["title", "body"] {
        assert_eq!(
            w.mesh.shown(forward, w.project, "note", field)?,
            w.mesh.shown(backward, w.project, "note", field)?
        );
    }
    assert!(matches!(
        w.mesh.shown(forward, w.project, "note", "title")?,
        Shown::Collision(values) if values.len() == 2
    ));
    Ok(())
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
    assert!(matches!(
        w.mesh.deliver(first, &stray)?,
        Verdict::Refused(_)
    ));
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
    let (mut w, [full, _]) = World::pair()?;
    let partial = w.mesh.start("partial")?;
    w.join(partial)?;
    let parent = w.mesh.write(full, w.project, "parent", "title", b"old")?;
    w.mesh
        .write(full, w.project, "parent/child", "title", b"kept")?;
    let grant = w.mesh.grant(full, w.project, partial, "parent")?;
    assert_eq!(w.mesh.deliver(partial, &grant)?, Verdict::Accepted);
    w.mesh.serve(full, partial, &parent.header().chain())?;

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
    Ok(())
}
