use myko_entry::{Delivery, Opened, Root, Salt, Sealed};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Comparison, Fork, HeadReading, Verdict};
use myko_proof_slice::{EVERY_ROLE, Mesh, Outcome, World, head_of, note, relaxed};

fn contains(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|window| window == text.as_bytes())
}

/// A holder of withheld headers cannot learn the subject, type or intended
/// reader of a withheld entry, and cannot confirm a guess at its content
#[test]
fn header_privacy() -> Outcome {
    let (mut w, [writer, holder]) = World::pair()?;
    let open = w
        .mesh
        .write(writer, w.project, "public", "title", b"hello")?;
    let secret = w
        .mesh
        .write(writer, w.project, "launch-plan", "budget", b"moon")?;
    let longer = w
        .mesh
        .write(writer, w.project, "launch-plan", "budget", &[7; 4096])?;
    assert_eq!(w.mesh.deliver(holder, &open)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver_header(holder, &secret)?, Verdict::Withheld);
    assert_eq!(w.mesh.deliver_header(holder, &longer)?, Verdict::Withheld);

    let journal = w.mesh.node(holder)?.journal();
    let held = journal
        .entry(&secret.header().id())?
        .ok_or("the holder kept nothing")?;
    let Delivery::Withheld(header) = held.delivery() else {
        return Err("the holder has the content".into());
    };
    let bytes = held.delivery().encode();
    let ty = note();
    let reader = w.owner.to_string();
    let writer_node = w.mesh.node(writer)?.id().to_string();
    assert!(
        contains(&Delivery::Full(secret.clone()).encode(), "launch-plan"),
        "the search would not find the subject where it is written"
    );
    for hidden in [
        "launch-plan",
        "budget",
        &*ty.package,
        &*ty.name,
        reader.as_str(),
        writer_node.as_str(),
    ] {
        assert!(!contains(&bytes, hidden), "the header shows {hidden}");
    }

    let other = journal
        .entry(&longer.header().id())?
        .ok_or("the holder kept nothing")?;
    assert_eq!(
        bytes.len(),
        other.delivery().encode().len(),
        "the header shows the size of the content"
    );

    let Opened::Content(guess) = secret.content().open()? else {
        return Err("the content did not open".into());
    };
    assert_eq!(secret.content().hash(), header.fields().content);
    assert_ne!(
        Sealed::seal(&guess, Salt([0; 32])).hash(),
        header.fields().content,
        "a right guess at the content is confirmed without its salt"
    );
    Ok(())
}

/// A writer signs two entries with one number, and each reaches a different
/// node. When the nodes meet, both report the fork, freeze the key and keep
/// both branches. Neither calls it theft. The owner’s removal statement names
/// the last accepted entry of each branch and a new key. Every node then
/// shows the same entries, and the node writes again under the same node id
#[test]
#[ignore = "needs key replacement: the removal that closes a fork; then merge, to compare what nodes show"]
fn forked_chain() -> Outcome {
    let (mut w, [writer, left_node, right_node]) = World::trio()?;
    let disk = w.mesh.snapshot(writer)?;
    let left = w.mesh.write(writer, w.project, "note", "title", b"left")?;
    w.mesh.roll_back(writer, disk)?;
    let right = w.mesh.write(writer, w.project, "note", "title", b"right")?;
    assert_eq!(w.mesh.deliver(left_node, &left)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(right_node, &right)?, Verdict::Accepted);

    // NOTE(ts): the report names a key, a chain and a number, and has no
    // field for a cause. That is how neither node calls it theft.
    let fork = Fork {
        key: w.mesh.node(writer)?.key(),
        chain: left.header().chain(),
        number: head_of(&left)?.number,
    };
    assert_eq!(w.mesh.deliver(left_node, &right)?, Verdict::Forked(fork));
    assert_eq!(w.mesh.deliver(right_node, &left)?, Verdict::Forked(fork));
    for node in [left_node, right_node] {
        let node = w.mesh.node(node)?;
        assert!(node.is_frozen(&fork.key));
        assert_eq!(node.head(&fork.chain)?, HeadReading::Forked(fork));
        assert_eq!(node.journal().at(&fork.chain, fork.number)?.len(), 2);
    }

    let id = w.mesh.node(writer)?.id();
    let branches = [left.header().id(), right.header().id()];
    let removal = w.mesh.remove_key(left_node, fork, &branches, writer)?;
    for node in [writer, left_node, right_node] {
        assert_eq!(w.mesh.deliver(node, &removal)?, Verdict::Accepted);
    }
    let after = w.mesh.write(writer, w.project, "note", "title", b"after")?;
    assert_eq!(w.mesh.node(writer)?.id(), id);
    for node in [left_node, right_node] {
        assert_eq!(w.mesh.deliver(node, &after)?, Verdict::Accepted);
    }
    assert_eq!(
        w.mesh.shown(left_node, w.project, "note", "title")?,
        w.mesh.shown(right_node, w.project, "note", "title")?
    );
    Ok(())
}

/// A node’s disk is rolled back without its knowledge. At start it asks a
/// peer, learns that the peer is ahead, and writes nothing under the old key.
/// It takes a new key, keeps its node id and catches up. The case is run
/// again with no peer in reach, and the node writes. On reconnect the fork is
/// found, the key is frozen, both branches are kept and nothing is lost. A
/// crash between writing an entry and sending it causes no fork
#[test]
#[ignore = "needs key replacement: the start check and a new key under the same node id"]
fn restore_then_write() -> Outcome {
    let (mut w, [node, peer]) = World::pair()?;
    let backup = w.mesh.snapshot(node)?;
    let written = w.mesh.write(node, w.project, "note", "title", b"one")?;
    assert_eq!(w.mesh.deliver(peer, &written)?, Verdict::Accepted);
    w.mesh.roll_back(node, backup)?;

    let ahead = head_of(&written)?;
    assert_eq!(
        w.mesh.node(node)?.compare(&ahead)?,
        Comparison::TheyAreAhead
    );
    let id = w.mesh.node(node)?.id();
    let old_key = w.mesh.node(node)?.key();
    let new_key = w.mesh.replace_key(node)?;
    assert_ne!(new_key, old_key);
    assert_eq!(w.mesh.node(node)?.id(), id);
    assert_eq!(w.mesh.deliver(node, &written)?, Verdict::Accepted);
    let caught_up = w.mesh.write(node, w.project, "note", "title", b"two")?;
    assert_eq!(w.mesh.deliver(peer, &caught_up)?, Verdict::Accepted);
    assert!(!w.mesh.node(peer)?.is_frozen(&old_key));

    // The case again, with no peer in reach at the start.
    let (mut w, [node, peer]) = World::pair()?;
    let backup = w.mesh.snapshot(node)?;
    let lost = w.mesh.write(node, w.project, "note", "title", b"one")?;
    assert_eq!(w.mesh.deliver(peer, &lost)?, Verdict::Accepted);
    w.mesh.roll_back(node, backup)?;
    let unaware = w.mesh.write(node, w.project, "note", "title", b"two")?;
    assert!(matches!(
        w.mesh.deliver(peer, &unaware)?,
        Verdict::Forked(_)
    ));
    assert!(w.mesh.node(peer)?.is_frozen(&w.mesh.node(node)?.key()));
    for branch in [&lost, &unaware] {
        assert_eq!(w.mesh.shelf(peer, branch)?, Some(Shelf::Held));
    }

    // A crash between writing an entry and sending it.
    let (mut w, [node, peer]) = World::pair()?;
    let unsent = w.mesh.write(node, w.project, "note", "title", b"one")?;
    w.mesh.restart(node)?;
    let next = w.mesh.write(node, w.project, "note", "title", b"two")?;
    for entry in [&unsent, &next] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    Ok(())
}

/// Two copies of one node run at once with one key, and both write. The key
/// is frozen, and work from both copies is kept for the owner. One copy
/// continues under a new key and the old node id. The other becomes a new
/// node with an id of its own
#[test]
#[ignore = "needs key replacement: a new key under the old node id, and a copy that becomes a new node"]
fn cloned_machine() -> Outcome {
    let (mut w, [node, peer]) = World::pair()?;
    let copy = w.mesh.clone_machine(node)?;
    let first = w.mesh.write(node, w.project, "note", "title", b"one")?;
    let second = w.mesh.write(copy, w.project, "note", "title", b"two")?;
    assert_eq!(w.mesh.deliver(peer, &first)?, Verdict::Accepted);
    assert!(matches!(w.mesh.deliver(peer, &second)?, Verdict::Forked(_)));
    let key = w.mesh.node(node)?.key();
    assert!(w.mesh.node(peer)?.is_frozen(&key));
    for work in [&first, &second] {
        assert_eq!(w.mesh.shelf(peer, work)?, Some(Shelf::Held));
    }

    let id = w.mesh.node(node)?.id();
    assert_ne!(w.mesh.replace_key(node)?, key);
    assert_eq!(w.mesh.node(node)?.id(), id);
    assert_ne!(w.mesh.become_new_node(copy)?, id);
    assert_ne!(w.mesh.node(copy)?.key(), key);
    Ok(())
}

/// A stranger writes a second founding for an existing owner and for an
/// existing project, naming their own designated nodes. Each gets a different
/// id. No node takes the stranger’s nodes as designated for the original, in
/// any order of arrival
#[test]
fn second_founding() -> Outcome {
    let mut mesh = Mesh::new();
    let original = mesh.start("original")?;
    let stranger = mesh.start("stranger")?;
    let (owner, owner_founding) = mesh.found_principal(original, &[(original, EVERY_ROLE)])?;
    let (project, project_founding) = mesh.found_thing(original, owner, &note())?;
    let (second_owner, second_owner_founding) =
        mesh.found_principal(stranger, &[(stranger, EVERY_ROLE)])?;
    let (second_project, second_project_founding) =
        mesh.found_thing(stranger, second_owner, &note())?;
    assert_ne!(second_owner, owner);
    assert_ne!(second_project, project);

    // The stranger also founds a project in the original owner's name, and
    // writes under the original project as one of its designated nodes.
    let grab = mesh.forge_founding(stranger, owner, &note())?;
    let claim = mesh.forge(
        stranger,
        owner,
        Root::Thing(project),
        relaxed("note", "title", b"mine")?,
    )?;

    let mut order = vec![
        &owner_founding,
        &project_founding,
        &second_owner_founding,
        &second_project_founding,
        &grab,
        &claim,
    ];
    let originals = [mesh.member(original, EVERY_ROLE)?];
    let strangers = [mesh.member(stranger, EVERY_ROLE)?];
    for turn in 0..order.len().saturating_mul(2) {
        if turn == order.len() {
            order.reverse();
        }
        order.rotate_left(1);
        let receiver = mesh.start(&format!("receiver {turn}"))?;
        for entry in &order {
            mesh.deliver(receiver, entry)?;
        }
        let node = mesh.node(receiver)?;
        let designated = node.designated(&owner)?.ok_or("the owner is not held")?;
        assert_eq!(designated.members(), originals);
        let theirs = node
            .designated(&second_owner)?
            .ok_or("the second owner is not held")?;
        assert_eq!(theirs.members(), strangers);
        for taken in [&grab, &claim] {
            assert_ne!(mesh.shelf(receiver, taken)?, Some(Shelf::Accepted));
        }
    }
    Ok(())
}

/// A relay passes on a chain and leaves out its newest entries. The reader
/// holds a designated node’s receipt for a later chain head. It reports that
/// entries are missing, and does not show its copy as current
#[test]
fn relay_hiding_newest_entries() -> Outcome {
    let (mut w, [writer, signer]) = World::pair()?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    let older = w.mesh.write(writer, w.project, "note", "title", b"one")?;
    let newest = w.mesh.write(writer, w.project, "note", "title", b"two")?;
    let chain = newest.header().chain();
    w.mesh.relay(writer, signer, &chain, None)?;
    let receipt = w.mesh.receipt(signer, w.project)?;

    w.mesh
        .relay(writer, reader, &chain, older.header().number())?;
    assert_eq!(
        w.mesh.node(reader)?.head(&chain)?,
        HeadReading::Current(head_of(&older)?),
        "without a receipt the reader cannot know"
    );
    assert_eq!(w.mesh.deliver(reader, &receipt)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.node(reader)?.head(&chain)?,
        HeadReading::Behind {
            copy: head_of(&older)?,
            known: head_of(&newest)?,
        }
    );

    assert_eq!(w.mesh.deliver(reader, &newest)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.node(reader)?.head(&chain)?,
        HeadReading::Current(head_of(&newest)?)
    );
    Ok(())
}
