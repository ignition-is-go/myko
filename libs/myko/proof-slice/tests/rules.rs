//! One test for each rule a node applies to an entry before it holds it,
//! and to its own writes. Each test fails when its rule is broken. The
//! README lists them with the rule each one holds.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ActsBy, Authority, ChainHead, Change, Content, Decision, Delivery, Entry, Finish,
    FinishedTransactions, Lifetime, Link, ListVersion, Opened, Place, Receipt, RecordVersion,
    Roles, Root, Round, Sequence, SignedHeader, Signs, Unverified,
};
use myko_journal::{Journal as _, Shelf};
use myko_node::{Awaiting, Missing, Refusal, Verdict, WriteError};
use myko_proof_slice::{
    EVERY_ROLE, Outcome, Shown, Who, World, garble, head_of, note, relaxed, renew, tamper,
};

const RECEIPTS_ONLY: Roles = Roles {
    signs: Signs::Receipts,
    hosts_proof_page: false,
};

#[test]
fn a_transient_entry_is_answered_and_never_journaled() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let bytes = w.mesh.transient(
        writer,
        w.owner,
        w.project,
        relaxed("note", "title", b"one")?,
        Lifetime::Never,
    )?;
    let id = Unverified::decode(&bytes)?.header().id();
    assert_eq!(
        w.mesh.deliver_bytes(peer, &bytes)?,
        Verdict::Unjudged(Missing::Transient)
    );
    let journal = w.mesh.node(peer)?.journal();
    assert_eq!(journal.entry(&id)?, None);
    assert!(journal.set_aside()?.is_empty());
    Ok(())
}

#[test]
fn a_nodes_own_write_that_it_would_not_accept_is_not_kept() -> Outcome {
    let (mut w, _) = World::pair()?;
    let outsider = w.mesh.start("outsider")?;
    w.join(outsider)?;
    let chains = w.mesh.node(outsider)?.journal().chains()?;
    let refused = w.mesh.found_thing(outsider, w.owner, &note());
    let Err(error) = refused else {
        return Err("a node founded a thing for an owner that did not designate it".into());
    };
    assert_eq!(
        error.downcast_ref::<WriteError>(),
        Some(&WriteError::NotAccepted(Verdict::Refused(
            Refusal::NotDesignated
        )))
    );
    let journal = w.mesh.node(outsider)?.journal();
    assert_eq!(journal.chains()?, chains);
    assert!(journal.set_aside()?.is_empty());
    Ok(())
}

#[test]
fn an_entry_of_a_chain_whose_first_entry_is_not_held_is_refused() -> Outcome {
    let (mut w, [_, writer]) = World::pair()?;
    w.mesh.write(writer, w.project, "note", "title", b"one")?;
    let second = w.mesh.write(writer, w.project, "note", "title", b"two")?;
    let stranger = w.mesh.start("stranger")?;
    w.join(stranger)?;
    assert_eq!(
        w.mesh.deliver(stranger, &second)?,
        Verdict::Refused(Refusal::UnknownChain(second.header().chain()))
    );
    Ok(())
}

#[test]
fn a_link_to_an_entry_that_is_not_the_one_before_is_refused() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let first = w.mesh.write(writer, w.project, "note", "title", b"one")?;
    let skip = ChainHead {
        number: Sequence::new(3).ok_or("three")?,
        ..head_of(&first)?
    };
    let link = Link::after(&skip).ok_or("four")?;
    let forged = w.mesh.forge_at(
        writer,
        myko_entry::Place::Next(link),
        &Content::Change(Box::new(w.mesh.change(
            writer,
            w.owner,
            relaxed("note", "t", b"x")?,
        )?)),
    )?;
    assert_eq!(w.mesh.deliver(peer, &first)?, Verdict::Accepted);
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Refused(Refusal::BrokenLink)
    );
    Ok(())
}

#[test]
fn an_entry_after_a_quarantined_one_leaves_quarantine_with_it() -> Outcome {
    let (mut w, [_, writer]) = World::pair()?;
    let first = w.mesh.write(writer, w.project, "note", "title", b"one")?;
    let second = w.mesh.write(writer, w.project, "note", "title", b"two")?;
    let early = w.mesh.start("early")?;
    // The second links to the first, which is held. Both wait for the same
    // founding, and neither for the other.
    for entry in [&first, &second] {
        assert_eq!(
            w.mesh.deliver(early, entry)?,
            Verdict::Pending(Awaiting::Founding(w.project))
        );
    }
    w.join(early)?;
    assert_eq!(w.mesh.shelf(early, &second)?, Some(Shelf::Accepted));
    assert_eq!(w.mesh.deliver(early, &second)?, Verdict::Duplicate);
    Ok(())
}

#[test]
fn an_entry_under_rules_this_build_does_not_apply_waits() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let entry = w.mesh.write(writer, w.project, "note", "title", b"one")?;
    let key = w.mesh.key(writer)?;
    // The rule set is the second 4-byte field after the 20 bytes of kind.
    let bytes = tamper(
        &entry,
        &key,
        |header| {
            if let Some(rules) = header.get_mut(24..28) {
                rules.copy_from_slice(&2_u32.to_be_bytes());
            }
        },
        |_| {},
    )?;
    let verdict = w.mesh.deliver_bytes(peer, &bytes)?;
    assert!(
        matches!(verdict, Verdict::Pending(Awaiting::Rules(rules)) if rules.get() == 2),
        "{verdict:?}"
    );
    Ok(())
}

#[test]
fn content_of_an_unknown_kind_waits_and_malformed_content_is_refused() -> Outcome {
    let (mut w, [writer, peer, other]) = World::trio()?;
    let entry = w.mesh.write(writer, w.project, "note", "title", b"one")?;
    let key = w.mesh.key(writer)?;
    let rename = |content: &mut Vec<u8>| {
        if let Some(at) = content
            .windows(13)
            .position(|window| window == b"myko/change/5")
        {
            content.splice(at..at.saturating_add(13), b"myko/future/1".iter().copied());
        }
    };
    let unknown = tamper(&entry, &key, |_| {}, rename)?;
    assert_eq!(
        w.mesh.deliver_bytes(peer, &unknown)?,
        Verdict::Pending(Awaiting::Reader("myko/future/1".to_owned()))
    );
    let longer = tamper(&entry, &key, |_| {}, |content| content.push(0))?;
    assert!(matches!(
        w.mesh.deliver_bytes(other, &longer)?,
        Verdict::Refused(Refusal::Malformed(_))
    ));
    Ok(())
}

#[test]
fn a_node_stores_and_passes_on_a_statement_of_a_kind_it_does_not_read() -> Outcome {
    let (mut w, [granter, old, next]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    // A build from before grants reads the kind text and nothing after it.
    // A kind text this build does not read stands in for that.
    let key = w.mesh.key(granter)?;
    let rename = |content: &mut Vec<u8>| {
        if let Some(at) = content
            .windows(12)
            .position(|window| window == b"myko/grant/1")
        {
            content.splice(at..at.saturating_add(12), b"myko/grant/9".iter().copied());
        }
    };
    let unread = tamper(&grant, &key, |_| {}, rename)?;
    let id = Unverified::decode(&unread)?.header().id();
    let waits = Verdict::Pending(Awaiting::Reader("myko/grant/9".to_owned()));
    assert_eq!(w.mesh.deliver_bytes(old, &unread)?, waits);

    // The node checked the signature and the link, stored the entry as it
    // was written, and hands on the same bytes. It never shows it.
    let stored = w
        .mesh
        .node(old)?
        .journal()
        .entry(&id)?
        .ok_or("the node did not store the entry")?;
    assert_eq!(stored.shelf, Shelf::Quarantined);
    assert_eq!(stored.delivery().encode(), unread);
    assert_eq!(
        w.mesh.deliver_bytes(next, &stored.delivery().encode())?,
        waits
    );

    // It still refuses what does not verify, whatever the kind.
    let other_key = w.mesh.key(guest)?;
    let forged = tamper(&grant, &other_key, |_| {}, rename)?;
    assert!(matches!(
        w.mesh.deliver_bytes(old, &forged)?,
        Verdict::Refused(Refusal::Unsound(_))
    ));
    Ok(())
}

#[test]
fn a_change_for_another_principal_is_not_judged_as_designation() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let (other, _) = w.mesh.found_principal(writer, &[(writer, EVERY_ROLE)])?;
    let draft = relaxed("note", "t", b"x")?;
    let forged = w.mesh.forge(writer, other, w.project, draft.clone())?;
    // The writer is designated by the root's owner. That does not carry to
    // a change made for another principal, which names no grant.
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Refused(Refusal::NamesNoGrant)
    );
    // One that names a grant is judged by what the grant says first. The founding
    // of the principal is not asked for.
    let [_, named] = w.foundings.clone();
    let change = w.mesh.change_as(writer, other, &named, draft)?;
    let forged = w
        .mesh
        .forge_content(writer, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Refused(Refusal::NotAStatement)
    );
    // With a grant to that principal it waits for who the principal is.
    let grant = w.mesh.grant_type(writer, w.project, other, &note())?;
    w.mesh.deliver(peer, &grant)?;
    let change = w
        .mesh
        .change_as(writer, other, &grant, relaxed("note", "t", b"y")?)?;
    let forged = w
        .mesh
        .forge_content(writer, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Pending(Awaiting::Founding(Root::Principal(other)))
    );
    assert_eq!(w.mesh.shelf(peer, &forged)?, Some(Shelf::Quarantined));
    Ok(())
}

#[test]
fn a_writer_off_the_owners_list_is_refused() -> Outcome {
    let (mut w, [_, peer]) = World::pair()?;
    let outsider = w.mesh.start("outsider")?;
    w.join(outsider)?;
    let forged = w
        .mesh
        .forge(outsider, w.owner, w.project, relaxed("note", "t", b"x")?)?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Refused(Refusal::NotDesignated)
    );
    Ok(())
}

#[test]
fn a_node_says_only_of_its_own_chain_that_a_transaction_is_at_its_end() -> Outcome {
    let (mut w, [member, peer]) = World::pair()?;
    let outsider = w.mesh.start("outsider")?;
    w.join(outsider)?;
    let finish = || {
        vec![Finish {
            transaction: "tx".into(),
            user: "ann".into(),
        }]
    };
    let own = w
        .mesh
        .node_mut(member)?
        .finish_transactions(w.project, finish())?;
    assert_eq!(w.mesh.deliver(peer, &own)?, Verdict::Accepted);
    let writer = w.mesh.node(member)?.id();
    let finished = FinishedTransactions::new(writer, finish()).ok_or("one transaction")?;
    let forged = w.mesh.forge_content(
        outsider,
        w.project,
        &Content::FinishedTransactions(finished),
    )?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Refused(Refusal::NotDesignated)
    );
    Ok(())
}

#[test]
fn a_writer_on_the_list_signed_by_another_key_is_refused() -> Outcome {
    let (mut w, [member, peer]) = World::pair()?;
    let outsider = w.mesh.start("outsider")?;
    w.join(outsider)?;
    let mut change = w
        .mesh
        .change(outsider, w.owner, relaxed("note", "t", b"x")?)?;
    change.writer = w.mesh.node(member)?.id();
    let forged = w
        .mesh
        .forge_content(outsider, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Refused(Refusal::NotDesignated)
    );
    Ok(())
}

#[test]
fn a_receipt_from_a_member_that_signs_none_is_refused() -> Outcome {
    let (mut w, [a, silent]) = World::with([("a", EVERY_ROLE), ("silent", Roles::default())])?;
    let receipt = Content::Receipt(
        Receipt::new(
            w.owner,
            ListVersion::FIRST,
            w.mesh.node(silent)?.id(),
            Vec::new(),
            myko_entry::WallTime(0),
        )
        .ok_or("no heads")?,
    );
    let forged = w.mesh.forge_content(silent, w.project, &receipt)?;
    assert_eq!(
        w.mesh.deliver(a, &forged)?,
        Verdict::Refused(Refusal::NotAReceiptSigner)
    );
    Ok(())
}

#[test]
fn evidence_under_a_later_list_version_is_not_judged() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let later = ListVersion::FIRST.next().ok_or("two")?;
    let receipt = Content::Receipt(
        Receipt::new(
            w.owner,
            later,
            w.mesh.node(writer)?.id(),
            Vec::new(),
            myko_entry::WallTime(0),
        )
        .ok_or("no heads")?,
    );
    let forged = w.mesh.forge_content(writer, w.project, &receipt)?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Unjudged(Missing::ListChange)
    );
    Ok(())
}

/// Three voters and three receipt signers. Two voters cover the left
/// branch, which is a majority of the voters and not of the members.
#[test]
fn a_majority_of_the_voters_covers_a_fork_whatever_the_other_members_sign() -> Outcome {
    let (mut world, [writer, one, two, ..]) = World::with([
        ("writer", EVERY_ROLE),
        ("voter one", EVERY_ROLE),
        ("voter two", EVERY_ROLE),
        ("signer one", RECEIPTS_ONLY),
        ("signer two", RECEIPTS_ONLY),
        ("signer three", RECEIPTS_ONLY),
    ])?;
    let disk = world.mesh.snapshot(writer)?;
    let left = world
        .mesh
        .write(writer, world.project, "note", "title", b"left")?;
    world.mesh.roll_back(writer, disk)?;
    let right = world
        .mesh
        .write(writer, world.project, "note", "title", b"right")?;
    let mut receipts = Vec::new();
    for voter in [one, two] {
        assert_eq!(world.mesh.deliver(voter, &left)?, Verdict::Accepted);
        receipts.push(world.mesh.receipt(voter, world.project)?);
    }
    let reader = world.mesh.start("reader")?;
    world.join(reader)?;
    for entry in [&left, &right].into_iter().chain(&receipts) {
        world.mesh.deliver(reader, entry)?;
    }
    assert_eq!(world.mesh.shelf(reader, &left)?, Some(Shelf::Accepted));
    assert_eq!(world.mesh.shelf(reader, &right)?, Some(Shelf::Held));

    let key = world.mesh.node(writer)?.key();
    assert!(world.mesh.node(reader)?.is_frozen(&key)?);
    world.mesh.restart(reader)?;
    assert!(
        world.mesh.node(reader)?.is_frozen(&key)?,
        "a restart forgot the fork"
    );
    Ok(())
}

#[test]
fn a_designation_under_a_later_list_version_is_not_judged() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let mut change = w
        .mesh
        .change(writer, w.owner, relaxed("note", "t", b"x")?)?;
    change.by = ActsBy::Designation(ListVersion::FIRST.next().ok_or("two")?);
    let forged = w
        .mesh
        .forge_content(writer, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Unjudged(Missing::ListChange)
    );
    Ok(())
}

#[test]
fn a_decision_under_a_later_list_version_is_not_judged() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let mut change = w
        .mesh
        .change(writer, w.owner, relaxed("note", "t", b"x")?)?;
    change.authority = Authority::Strict(Decision::new(
        RecordVersion(1),
        ListVersion::FIRST.next().ok_or("two")?,
        Round {
            number: 1,
            proposer: change.writer,
        },
        Vec::new(),
    ));
    let forged = w
        .mesh
        .forge_content(writer, w.project, &Content::Change(Box::new(change)))?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Unjudged(Missing::ListChange)
    );
    Ok(())
}

#[test]
fn a_receipt_for_another_owner_is_refused() -> Outcome {
    let (mut w, [writer, peer]) = World::pair()?;
    let (other, _) = w.mesh.found_principal(writer, &[(writer, EVERY_ROLE)])?;
    let receipt = Content::Receipt(
        Receipt::new(
            other,
            ListVersion::FIRST,
            w.mesh.node(writer)?.id(),
            Vec::new(),
            myko_entry::WallTime(0),
        )
        .ok_or("no heads")?,
    );
    let forged = w.mesh.forge_content(writer, w.project, &receipt)?;
    assert_eq!(
        w.mesh.deliver(peer, &forged)?,
        Verdict::Refused(Refusal::NotAReceiptSigner)
    );
    Ok(())
}

#[test]
fn a_later_entry_of_a_frozen_key_is_held() -> Outcome {
    let (mut w, [writer, reader]) = World::pair()?;
    let disk = w.mesh.snapshot(writer)?;
    let left = w.mesh.write(writer, w.project, "note", "title", b"left")?;
    w.mesh.roll_back(writer, disk)?;
    let right = w.mesh.write(writer, w.project, "note", "title", b"right")?;
    let later = w.mesh.write(writer, w.project, "note", "title", b"later")?;
    assert_eq!(w.mesh.deliver(reader, &left)?, Verdict::Accepted);
    assert!(matches!(
        w.mesh.deliver(reader, &right)?,
        Verdict::Forked(_)
    ));
    assert_eq!(w.mesh.deliver(reader, &later)?, Verdict::Held);
    Ok(())
}

/// A signer names one entry at one number, so after a fork its receipt
/// repeats the head it named before.
#[test]
fn a_receipt_on_a_forked_chain_repeats_the_head_named_before() -> Outcome {
    let (mut w, [writer, signer]) = World::pair()?;
    let disk = w.mesh.snapshot(writer)?;
    let left = w.mesh.write(writer, w.project, "note", "title", b"left")?;
    w.mesh.roll_back(writer, disk)?;
    let right = w.mesh.write(writer, w.project, "note", "title", b"right")?;
    assert_eq!(w.mesh.deliver(signer, &left)?, Verdict::Accepted);
    w.mesh.receipt(signer, w.project)?;
    assert!(matches!(
        w.mesh.deliver(signer, &right)?,
        Verdict::Forked(_)
    ));
    let receipt = w.mesh.receipt(signer, w.project)?;
    let myko_entry::Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
        return Err("a receipt opens as a receipt".into());
    };
    assert!(receipt.heads().contains(&head_of(&left)?));
    Ok(())
}

/// A designated writer signs an entry that no node can accept, here with a
/// height of 0, and one after it. A node given the first whole and a node
/// given its header stand the second alike.
#[test]
fn a_refused_entry_and_its_header_leave_the_same_place() -> Outcome {
    let (mut w, [a, whole, header]) = World::trio()?;
    let key = w.mesh.key(a)?;
    let good = w.mesh.write(a, w.project, "n", "title", b"a value")?;
    let height = 1_u64.to_be_bytes();
    let bad = tamper(
        &good,
        &key,
        |_| {},
        |content| {
            if let Some(at) = content
                .windows(height.len())
                .rposition(|window| window == height)
            {
                content.splice(at..at.saturating_add(height.len()), [0; 8]);
            }
        },
    )?;
    let first = Unverified::decode(&bad)?.header().clone();
    let refused = w.mesh.deliver_bytes(whole, &bad)?;
    assert!(
        matches!(refused, Verdict::Refused(Refusal::Malformed(_))),
        "{refused:?}"
    );
    let after = ChainHead {
        chain: first.chain(),
        number: first.number().ok_or("no number")?,
        entry: first.id(),
    };
    let withheld = Delivery::Withheld(first).encode();
    assert_eq!(w.mesh.deliver_bytes(header, &withheld)?, Verdict::Withheld);
    let next = w.mesh.change(a, w.owner, relaxed("m", "title", b"next")?)?;
    let next = w.mesh.forge_at(
        a,
        Place::Next(Link::after(&after).ok_or("the chain is full")?),
        &Content::Change(Box::new(next)),
    )?;
    for node in [whole, header] {
        assert_eq!(w.mesh.deliver(node, &next)?, Verdict::Accepted);
        assert_eq!(
            w.mesh.shown(node, w.project, "m", "title")?,
            Shown::Value(b"next".to_vec())
        );
    }
    Ok(())
}

/// A voter's entry of a kind this build does not read may be a removal, for
/// all the node can tell. So what rests on a statement names it, as it would
/// a header.
#[test]
fn content_of_an_unknown_kind_is_content_the_node_lacks() -> Outcome {
    let (mut w, [granter, voter, reader]) = World::trio()?;
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(granter, w.project, guest, "note")?;
    let draft = relaxed("note", "title", b"one")?;
    let write = w.mesh.write_under(guest, &grant, w.project, &draft)?;
    let theirs = w.mesh.write(voter, w.project, "note", "title", b"two")?;
    let rename = |content: &mut Vec<u8>| {
        if let Some(at) = content
            .windows(13)
            .position(|window| window == b"myko/change/5")
        {
            content.splice(at..at.saturating_add(13), b"myko/future/1".iter().copied());
        }
    };
    let unread = tamper(&theirs, &w.mesh.key(voter)?, |_| {}, rename)?;
    let id = Unverified::decode(&unread)?.header().id();
    for entry in [&grant, &write] {
        w.mesh.deliver(reader, entry)?;
    }
    w.mesh.deliver_bytes(reader, &unread)?;
    let standing = w
        .mesh
        .node(reader)?
        .standing_of(&write.header().id())?
        .ok_or("the write is kept")?;
    assert_eq!(standing.verdict, Verdict::Accepted);
    assert!(standing.provisional);
    assert_eq!(standing.lacks, Some(id));
    Ok(())
}

/// Whether the next receipt of `signer` names `entry`, which is the last one of
/// its chain.
fn names(w: &mut World, signer: Who, entry: &SignedHeader) -> Outcome<bool> {
    let receipt = w.mesh.receipt(signer, w.project)?;
    let Opened::Content(Content::Receipt(receipt)) = receipt.open()? else {
        return Err("a receipt opens as a receipt".into());
    };
    let head = receipt.head_in(&entry.chain()).ok_or("the chain")?;
    Ok(head.entry == entry.id())
}

/// A receipt goes on past an entry that is refused for good. It ends before one
/// that this build does not read or does not judge, and before one that waits
/// for a founding.
#[test]
fn a_receipt_ends_before_what_its_signer_cannot_judge() -> Outcome {
    let (mut w, [writer, granter, signer]) = World::trio()?;
    let person = w.mesh.start("person")?;
    w.join(person)?;
    let (principal, founding) = w.mesh.found_principal(person, &[(person, EVERY_ROLE)])?;
    let own = |w: &World, value: &[u8]| -> Outcome<Change> {
        w.mesh
            .change(writer, w.owner, relaxed("note", "title", value)?)
    };
    let first = w.mesh.write(writer, w.project, "note", "title", b"first")?;
    let place = |entry: &Entry| -> Outcome<Place> {
        Ok(Place::Next(
            Link::after(&head_of(entry)?).ok_or("the chain is full")?,
        ))
    };
    let next = |w: &World, change: Change| -> Outcome<Entry> {
        w.mesh
            .forge_at(writer, place(&first)?, &Content::Change(Box::new(change)))
    };
    let key = w.mesh.key(writer)?;
    let good = next(&w, own(&w, b"second")?)?;
    let rename = |content: &mut Vec<u8>| {
        if let Some(at) = content
            .windows(13)
            .position(|window| window == b"myko/change/5")
        {
            content.splice(at..at.saturating_add(13), b"myko/future/1".iter().copied());
        }
    };
    let unread = tamper(&good, &key, |_| {}, rename)?;
    let malformed = tamper(&good, &key, |_| {}, |content| content.push(0))?;
    let later_form = tamper(&good, &key, |_| {}, renew)?;
    let garbled = tamper(&good, &key, |_| {}, garble)?;
    let whole = |entry: Entry| Delivery::Full(entry).encode();
    let mut on_a_later_list = own(&w, b"later")?;
    let later = ListVersion::FIRST.next().ok_or("a second list")?;
    on_a_later_list.by = ActsBy::Designation(later);
    let on_a_later_list = whole(next(&w, on_a_later_list)?);
    let grant = w.mesh.grant(granter, w.project, writer, "note")?;
    let mut outside = w
        .mesh
        .change(writer, w.owner, relaxed("other", "title", b"outside")?)?;
    outside.by = ActsBy::Statement(grant.header().id());
    let outside = whole(next(&w, outside)?);
    let mut for_another = own(&w, b"for another")?;
    for_another.made_for = principal;
    let for_another = whole(next(&w, for_another)?);
    for (what, bytes, judged) in [
        ("a good write", whole(good), true),
        ("a kind this build does not read", unread, false),
        ("malformed content", malformed, true),
        ("a form this build does not read", later_form, false),
        ("an id of no form", garbled, true),
        ("a later list", on_a_later_list, false),
        ("a write outside its grant", outside, true),
        ("a write for another principal", for_another, true),
    ] {
        let disk = w.mesh.snapshot(signer)?;
        w.mesh.deliver(signer, &first)?;
        w.mesh.deliver(signer, &grant)?;
        w.mesh.deliver_bytes(signer, &bytes)?;
        let header = Unverified::decode(&bytes)?.header().clone();
        assert_eq!(names(&mut w, signer, &header)?, judged, "{what}");
        w.mesh.roll_back(signer, disk)?;
    }

    // A write for a principal waits for the founding of that principal. A
    // grant to the node itself puts the chain in the receipts.
    let its_own = w.mesh.grant(granter, w.project, person, "note")?;
    let theirs = w.mesh.grant_type(granter, w.project, principal, &note())?;
    let draft = relaxed("note", "title", b"theirs")?;
    let write = w.mesh.write_under(person, &its_own, w.project, &draft)?;
    let change = w.mesh.change_as(person, principal, &theirs, draft)?;
    let waits = w
        .mesh
        .forge_at(person, place(&write)?, &Content::Change(Box::new(change)))?;
    for entry in [&grant, &its_own, &theirs, &write, &waits] {
        w.mesh.deliver(signer, entry)?;
    }
    assert!(!names(&mut w, signer, waits.header())?);
    w.mesh.deliver(signer, &founding)?;
    assert!(names(&mut w, signer, waits.header())?);
    Ok(())
}
