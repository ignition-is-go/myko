use myko_entry::{
    Content, DecisionId, Delivery, Entry, Link, Opened, Place, Receipt, Root, Salt, Sealed,
    WallTime,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Fork, HeadReading, Refusal, Removing, Verdict, WriteError};
use myko_proof_slice::{
    EVERY_ROLE, Mesh, Outcome, Shown, StartCheck, World, head_of, note, relaxed,
};

use crate::every_order;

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
    let before_secret = w.mesh.snapshot(writer)?;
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

    // Neither a hash of the type's name nor its text is in the header.
    let header_bytes = header.signed_bytes();
    for name in [ty.to_string(), ty.package.to_string(), ty.name.to_string()] {
        let hash = blake3::hash(name.as_bytes());
        assert!(
            !contains_bytes(&bytes, hash.as_bytes()),
            "the header holds a hash of {name}"
        );
        assert!(
            !contains(&bytes, &hash.to_hex()),
            "the header holds a hash of {name} as text"
        );
        assert!(
            !contains(header_bytes, &name),
            "the signed header holds {name}"
        );
    }

    let Opened::Content(guess) = secret.content().open()? else {
        return Err("the content did not open".into());
    };
    assert_eq!(secret.content().hash(), header.fields().content);
    for derived in [
        [0; 32],
        *blake3::hash(b"moon").as_bytes(),
        *blake3::hash(header_bytes).as_bytes(),
    ] {
        assert_ne!(
            Sealed::seal(&guess, Salt(derived)).hash(),
            header.fields().content,
            "a right guess at the content is confirmed without its salt"
        );
    }

    // The salt is drawn for each seal. It is found in the full delivery and
    // nowhere in the header, and the same content sealed with another
    // entry's salt gives another hash.
    let salt = salt_of(&secret)?;
    assert!(
        !contains_bytes(&bytes, &salt.0),
        "the header holds the salt"
    );
    let twin = w
        .mesh
        .write(writer, w.project, "launch-plan", "budget", b"moon")?;
    let twin_salt = salt_of(&twin)?;
    assert_ne!(twin_salt, salt, "two seals drew one salt");
    assert_ne!(
        Sealed::seal(&guess, twin_salt).hash(),
        Sealed::seal(&guess, salt).hash(),
        "two seals of one content give one hash"
    );
    assert_ne!(twin.header().fields().content, header.fields().content);

    // The same draft written twice from one restored disk lands with the
    // same rules, the same start count and the same place, so the header
    // around the content is identical. The salts still differ, so the salt
    // is not a function of the place or the start count.
    // NOTE(ts): this is the interim form. The observable form fixes the
    // command's group so the content bytes match too and compares the
    // content hashes, which would also stop a salt made from the content.
    // `Node::write` draws the group from its entropy and `Draft` carries
    // none, so a case cannot fix it yet. The unit that gives a write its
    // group from the command should move this check to that form.
    let mut rewrites = Vec::new();
    for _ in 0..2 {
        w.mesh.roll_back(writer, before_secret.clone())?;
        rewrites.push(
            w.mesh
                .write(writer, w.project, "launch-plan", "budget", b"moon")?,
        );
    }
    let [one, other] = rewrites.as_slice() else {
        return Err("two rewrites were not made".into());
    };
    let (first, second) = (one.header().fields(), other.header().fields());
    assert_eq!(first.rules, second.rules, "the rewrites differ in rules");
    assert_eq!(first.starts, second.starts, "the rewrites differ in starts");
    assert_eq!(first.place, second.place, "the rewrites differ in place");
    assert_eq!(
        first.place,
        header.fields().place,
        "the rewrite did not land at the same place"
    );
    assert_ne!(
        salt_of(one)?,
        salt_of(other)?,
        "one place and one start count gave one salt"
    );
    assert_ne!(
        first.content, second.content,
        "one content at one place gives one hash"
    );
    Ok(())
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The salt of an entry: the 32 bytes of its full delivery that, sealed with
/// its content, give the hash its header names.
fn salt_of(entry: &Entry) -> Outcome<Salt> {
    let Opened::Content(content) = entry.content().open()? else {
        return Err("the content did not open".into());
    };
    let full = Delivery::Full(entry.clone()).encode();
    full.windows(32)
        .filter_map(|window| <[u8; 32]>::try_from(window).ok())
        .map(Salt)
        .find(|salt| Sealed::seal(&content, *salt).hash() == entry.header().fields().content)
        .ok_or_else(|| "no salt in the delivery seals the content".into())
}

/// A writer signs two entries with one number, and each reaches a different
/// node. When the nodes meet, both report the fork, freeze the key and keep
/// both branches. Neither calls it theft. The owner’s removal statement names
/// the last accepted entry of each branch and a new key. Every node then
/// shows the same entries, and the node writes again under the same node id
#[test]
#[ignore = "needs key replacement: the removal that closes a fork"]
fn forked_chain() -> Outcome {
    let (mut w, [writer, left_node, right_node]) = World::trio()?;
    let disk = w.mesh.snapshot(writer)?;
    let left = w.mesh.write(writer, w.project, "note", "title", b"left")?;
    // The left branch goes one entry further. The owner's removal names
    // `left` as the branch's last accepted entry, so this one must not
    // stand, though it arrived before the removal.
    let past_left = w
        .mesh
        .write(writer, w.project, "note", "title", b"past left")?;
    w.mesh.roll_back(writer, disk)?;
    let right = w.mesh.write(writer, w.project, "note", "title", b"right")?;
    assert_eq!(w.mesh.deliver(left_node, &left)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(left_node, &past_left)?, Verdict::Accepted);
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
    let replacement = w.mesh.replace_key(writer)?;
    let heads = vec![head_of(&left)?, head_of(&right)?];
    let removal = w
        .mesh
        .remove_key(
            left_node,
            w.project,
            fork.key,
            Removing::Here(heads),
            &[right_node],
        )?
        .pop()
        .ok_or("the key is removed")?;
    assert!(matches!(w.mesh.deliver(writer, &left)?, Verdict::Forked(_)));
    // The removal's maker holds it already.
    assert_eq!(w.mesh.deliver(left_node, &removal)?, Verdict::Duplicate);
    for node in [writer, right_node] {
        assert_eq!(w.mesh.deliver(node, &removal)?, Verdict::Accepted);
    }
    for node in [writer, left_node, right_node] {
        w.mesh.deliver(node, &past_left)?;
    }
    for node in [writer, left_node, right_node] {
        for named in [&left, &right] {
            assert_eq!(w.mesh.shelf(node, named)?, Some(Shelf::Accepted));
        }
        assert_ne!(
            w.mesh.shelf(node, &past_left)?,
            Some(Shelf::Accepted),
            "an entry past the removal's last accepted entry stands"
        );
    }
    let collided = w.mesh.shown(left_node, w.project, "note", "title")?;
    let Shown::Collision(mut values) = collided else {
        return Err(format!("the two named branches do not collide: {collided:?}").into());
    };
    values.sort();
    assert_eq!(values, [b"left".to_vec(), b"right".to_vec()]);
    let after = w
        .mesh
        .write_seen(writer, w.project, &relaxed("note", "title", b"after")?)?;
    let new_key = w.mesh.node(writer)?.key();
    assert_ne!(new_key, fork.key);
    assert_eq!(new_key, replacement.key);
    assert_eq!(w.mesh.node(writer)?.id(), id);
    for node in [left_node, right_node] {
        assert_eq!(w.mesh.deliver(node, &after)?, Verdict::Accepted);
    }
    for node in [writer, left_node, right_node] {
        assert_eq!(
            w.mesh.shown(node, w.project, "note", "title")?,
            Shown::Value(b"after".to_vec())
        );
    }
    Ok(())
}

/// A node’s disk is rolled back without its knowledge. At start it asks a
/// peer, learns that the peer is ahead, and writes nothing under the old key.
/// It takes a new key, keeps its node id and catches up, and its new key's
/// first entry carries the old key's handover. The case runs with the second
/// record of chain heads in place. The case is run again with no peer in
/// reach, and the node writes. On reconnect the fork is found, the key is
/// frozen, both branches are kept and nothing is lost. A crash between
/// writing an entry and sending it causes no fork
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
        w.mesh.start_check(node, &[peer])?,
        StartCheck::PeerAhead(ahead)
    );
    assert_eq!(
        w.mesh.try_write(node, w.project, "note", "title", b"two")?,
        Err(WriteError::RolledBack)
    );
    let id = w.mesh.node(node)?.id();
    let old_key = w.mesh.node(node)?.key();
    let old_pair = w.mesh.key(node)?;
    assert_eq!(w.mesh.deliver(node, &written)?, Verdict::Accepted);
    let replacement = w.mesh.replace_key(node)?;
    assert_ne!(replacement.key, old_key);
    assert_eq!(w.mesh.node(node)?.key(), replacement.key);
    assert_eq!(w.mesh.node(node)?.id(), id);
    // The handover names the old key's last entry, the one the peer held.
    let ahead_on_chain: Vec<_> = replacement
        .handover
        .last
        .iter()
        .filter(|head| head.chain == ahead.chain)
        .collect();
    assert_eq!(ahead_on_chain, [&ahead]);
    let caught_up = w.mesh.write(node, w.project, "note", "title", b"two")?;
    assert_eq!(
        caught_up.header().opening(),
        Some((replacement.key, w.project)),
        "the new key's entry is not its first"
    );
    assert_eq!(replacement.handover.node, id);
    assert_eq!(replacement.handover.old, old_key);
    assert_eq!(replacement.handover.new, replacement.key);
    assert_eq!(w.mesh.deliver(peer, &caught_up)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.handover(peer, &caught_up)?,
        Some(replacement.handover)
    );
    assert!(!w.mesh.node(peer)?.is_frozen(&old_key));
    // A node that learns of the handover first still takes the old key's
    // entry from before it.
    let late = w.mesh.start("late")?;
    w.join(late)?;
    assert_eq!(w.mesh.deliver(late, &caught_up)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(late, &written)?, Verdict::Accepted);
    // The old key signs nothing past the entry its handover names.
    let stale = w.mesh.forge_with_key(
        &old_pair,
        node,
        Place::Next(Link::after(&ahead).ok_or("the chain is full")?),
        &Content::Change(Box::new(w.mesh.change(
            node,
            w.owner,
            relaxed("note", "title", b"under the old key")?,
        )?)),
    )?;
    for receiver in [peer, late] {
        assert_eq!(
            w.mesh.deliver(receiver, &stale)?,
            Verdict::Refused(Refusal::KeyHandedOver)
        );
    }

    // The second record of chain heads catches a restore of the journal
    // file alone, with no peer in reach.
    let (mut w, [node, _]) = World::pair()?;
    let backup = w.mesh.snapshot(node)?;
    let written = w.mesh.write(node, w.project, "note", "title", b"one")?;
    w.mesh.restore_journal(node, backup)?;
    assert_eq!(
        w.mesh.start_check(node, &[])?,
        StartCheck::RecordAhead(head_of(&written)?)
    );
    assert_eq!(
        w.mesh.try_write(node, w.project, "note", "title", b"two")?,
        Err(WriteError::RolledBack)
    );

    // The case again, with the whole disk restored, the record with it, and
    // no peer in reach at the start.
    let (mut w, [node, peer]) = World::pair()?;
    let backup = w.mesh.snapshot(node)?;
    let lost = w.mesh.write(node, w.project, "note", "title", b"one")?;
    assert_eq!(w.mesh.deliver(peer, &lost)?, Verdict::Accepted);
    w.mesh.roll_back(node, backup)?;
    assert_eq!(w.mesh.start_check(node, &[])?, StartCheck::Alone);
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
    assert_eq!(w.mesh.start_check(node, &[peer])?, StartCheck::Clean);
    let next = w.mesh.write(node, w.project, "note", "title", b"two")?;
    for entry in [&unsent, &next] {
        assert_eq!(w.mesh.deliver(peer, entry)?, Verdict::Accepted);
    }
    Ok(())
}

/// Two copies of one node run at once with one key, and both write. The key
/// is frozen, and work from both copies is kept for the owner. One copy
/// continues under a new key and the old node id. The other becomes a new
/// node with an id of its own. Two handovers signed by the one old key freeze
/// it, and no handover rebinds it automatically
#[test]
#[ignore = "needs key replacement: a new key under the old node id, and a copy that becomes a new node"]
fn cloned_machine() -> Outcome {
    let (mut w, [node, peer]) = World::pair()?;
    let copy = w.mesh.clone_machine(node)?;
    let first = w.mesh.write(node, w.project, "note", "title", b"one")?;
    let past_first = w
        .mesh
        .write(node, w.project, "note", "title", b"past one")?;
    let second = w.mesh.write(copy, w.project, "note", "title", b"two")?;
    let key = w.mesh.node(node)?.key();
    let id = w.mesh.node(node)?.id();
    let replacement = w.mesh.replace_key(node)?;
    assert_eq!(w.mesh.deliver(peer, &first)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(peer, &past_first)?, Verdict::Accepted);
    let Verdict::Forked(fork) = w.mesh.deliver(peer, &second)? else {
        return Err("the second copy's entry did not fork the chain".into());
    };
    assert!(w.mesh.node(peer)?.is_frozen(&key));
    for work in [&first, &past_first, &second] {
        assert_eq!(w.mesh.shelf(peer, work)?, Some(Shelf::Held));
    }

    // The handover does not rebind the frozen key. The owner does.
    assert_ne!(replacement.key, key);
    assert_eq!(w.mesh.node(node)?.id(), id);
    let continued = w.mesh.write(node, w.project, "note", "title", b"three")?;
    assert_eq!(w.mesh.deliver(peer, &continued)?, Verdict::Held);
    let heads = vec![head_of(&first)?, head_of(&second)?];
    let removal = w
        .mesh
        .remove_key(peer, w.project, fork.key, Removing::Here(heads), &[node])?
        .pop()
        .ok_or("the key is removed")?;
    // The removal's maker holds it already.
    assert_eq!(w.mesh.deliver(peer, &removal)?, Verdict::Duplicate);
    assert_eq!(w.mesh.deliver(node, &removal)?, Verdict::Accepted);
    assert_eq!(w.mesh.shelf(peer, &continued)?, Some(Shelf::Accepted));
    for named in [&first, &second] {
        assert_eq!(w.mesh.shelf(peer, named)?, Some(Shelf::Accepted));
    }
    assert_ne!(
        w.mesh.shelf(peer, &past_first)?,
        Some(Shelf::Accepted),
        "an entry past the removal's last accepted entry stands"
    );
    // The handover names the old key's last entry on the chain. A node that
    // receives the new key's entry and the removal first still takes the
    // old key's named entries when they arrive after them.
    let on_chain: Vec<_> = replacement
        .handover
        .last
        .iter()
        .filter(|head| head.chain == fork.chain)
        .collect();
    assert_eq!(on_chain, [&head_of(&past_first)?]);
    let late = w.mesh.start("late")?;
    w.join(late)?;
    for entry in [&continued, &removal, &first, &past_first, &second] {
        w.mesh.deliver(late, entry)?;
    }
    for named in [&continued, &first, &second] {
        assert_eq!(w.mesh.shelf(late, named)?, Some(Shelf::Accepted));
    }
    assert_ne!(w.mesh.shelf(late, &past_first)?, Some(Shelf::Accepted));
    assert_ne!(w.mesh.become_new_node(copy)?, id);
    assert_ne!(w.mesh.node(copy)?.key(), key);
    assert_ne!(w.mesh.node(copy)?.key(), replacement.key);

    // Two copies that have not forked both hand the one key over.
    let (mut w, [node, peer]) = World::pair()?;
    let copy = w.mesh.clone_machine(node)?;
    let key = w.mesh.node(node)?.key();
    let ours = w.mesh.replace_key(node)?;
    let theirs = w.mesh.replace_key(copy)?;
    assert_eq!(ours.handover.old, key);
    assert_eq!(theirs.handover.old, key);
    let ours_first = w.mesh.write(node, w.project, "note", "title", b"ours")?;
    let theirs_first = w.mesh.write(copy, w.project, "note", "title", b"theirs")?;
    assert_eq!(w.mesh.deliver(peer, &ours_first)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(peer, &theirs_first)?, Verdict::Held);
    assert!(w.mesh.node(peer)?.is_frozen(&key));
    assert_ne!(w.mesh.shelf(peer, &theirs_first)?, Some(Shelf::Accepted));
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

    let entries = [
        &owner_founding,
        &project_founding,
        &second_owner_founding,
        &second_project_founding,
        &grab,
        &claim,
    ];
    let originals = [mesh.member(original, EVERY_ROLE)?];
    let strangers = [mesh.member(stranger, EVERY_ROLE)?];
    let orders = every_order(entries.len());
    assert_eq!(orders.len(), 720);
    for (turn, order) in orders.iter().enumerate() {
        let receiver = mesh.start(&format!("receiver {turn}"))?;
        for at in order {
            mesh.deliver(receiver, entries.get(*at).ok_or("no such entry")?)?;
        }
        let node = mesh.node(receiver)?;
        let designated = node.designated(&owner)?.ok_or("the owner is not held")?;
        assert_eq!(designated.members(), originals, "order {order:?}");
        let theirs = node
            .designated(&second_owner)?
            .ok_or("the second owner is not held")?;
        assert_eq!(theirs.members(), strangers, "order {order:?}");
        for taken in [&grab, &claim] {
            assert_ne!(
                mesh.shelf(receiver, taken)?,
                Some(Shelf::Accepted),
                "order {order:?}"
            );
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
    let stranger = w.mesh.start("stranger")?;
    w.join(reader)?;
    w.join(stranger)?;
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
    // The control: the same claim from a node the owner did not designate
    // tells the reader nothing.
    let untrusted = w.mesh.forge_content(
        stranger,
        w.project,
        &Content::Receipt(
            Receipt::new(
                w.owner,
                DecisionId::founding(&w.owner),
                w.mesh.node(stranger)?.id(),
                vec![head_of(&newest)?],
                WallTime(0),
            )
            .ok_or("a receipt names each chain once")?,
        ),
    )?;
    assert_eq!(
        w.mesh.deliver(reader, &untrusted)?,
        Verdict::Refused(Refusal::NotAReceiptSigner)
    );
    assert_eq!(
        w.mesh.node(reader)?.head(&chain)?,
        HeadReading::Current(head_of(&older)?),
        "an untrusted receipt moved the known head"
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
