//! What a node keeps of entries that nothing accepted has a use for yet, when
//! its owner sets a limit.

#![allow(clippy::panic_in_result_fn)]

use myko_entry::{
    ChainHead, Content, Entry, Lending, LendingAccepted, Link, ListVersion, Opens, Place, Receipt,
    Root, Signer as _, Statement, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{Awaiting, QuarantineLimit, Refusal, Room, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, relaxed};

const fn entries(entries: u64) -> Room {
    Room {
        entries,
        bytes: u64::MAX,
    }
}

const fn limit(each: u64, strangers: u64) -> QuarantineLimit {
    QuarantineLimit {
        each: entries(each),
        strangers: entries(strangers),
    }
}

/// A project of one voter, and a reader with a limit.
fn reader(limit: Option<QuarantineLimit>) -> Outcome<(World, Who, Who)> {
    let (mut w, [voter]) = World::of(["voter"])?;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    w.mesh.limit_quarantine(reader, limit)?;
    Ok((w, voter, reader))
}

/// The entries of a node that nothing names, one after another.
fn chain_of(w: &mut World, name: &str, length: usize) -> Outcome<(Who, Vec<Entry>)> {
    let who = w.mesh.start(name)?;
    let mut made: Vec<Entry> = Vec::new();
    for at in 0..length {
        let draft = relaxed("x", "f", &u64::try_from(at)?.to_be_bytes())?;
        let change = Content::Change(Box::new(w.mesh.change(who, w.owner, draft)?));
        let place = place_after(w, who, made.last())?;
        made.push(w.mesh.forge_at(who, place, &change)?);
    }
    Ok((who, made))
}

fn place_after(w: &World, who: Who, last: Option<&Entry>) -> Outcome<Place> {
    Ok(match last {
        None => Place::First {
            key: w.mesh.key(who)?.public(),
            opens: Opens::Under(w.project),
        },
        Some(last) => Place::Next(Link::after(&head_of(last)?).ok_or("the chain is full")?),
    })
}

fn hand(w: &mut World, to: Who, made: &[Entry]) -> Outcome<Vec<bool>> {
    made.iter()
        .map(|entry| Ok(w.mesh.deliver(to, entry)? != Verdict::NoRoom))
        .collect()
}

fn holds(w: &World, at: Who, entry: &Entry) -> Outcome<bool> {
    let node = w.mesh.node(at)?;
    let id = entry.header().id();
    let stored = node.journal().entry(&id)?.is_some();
    assert_eq!(stored, node.standing_of(&id).is_some());
    Ok(stored)
}

fn receipt(w: &World, by: Who, heads: Vec<ChainHead>) -> Outcome<Entry> {
    let receipt = Receipt::new(
        w.owner,
        ListVersion::FIRST,
        w.mesh.node(by)?.id(),
        heads,
        WallTime(1),
    )
    .ok_or("a receipt names each chain once")?;
    w.mesh
        .forge_content(by, w.project, &Content::Receipt(receipt))
}

#[test]
fn a_node_with_no_limit_keeps_every_entry() -> Outcome {
    let (mut w, _, reader) = reader(None)?;
    let (_, made) = chain_of(&mut w, "stranger", 40)?;
    assert_eq!(hand(&mut w, reader, &made)?, [true; 40]);
    let quarantine = w.mesh.node(reader)?.quarantine();
    assert_eq!(quarantine.limit(), None);
    assert_eq!(quarantine.strangers().entries, 40);
    assert_eq!(quarantine.refused(), Room::default());
    Ok(())
}

/// One key has its share and no more, and the strangers together have theirs.
/// What is in stays in, whoever comes later.
#[test]
fn a_key_has_its_share_and_strangers_share_the_rest() -> Outcome {
    let (mut w, _, reader) = reader(Some(limit(2, 3)))?;
    let (one, first) = chain_of(&mut w, "one", 3)?;
    let (other, second) = chain_of(&mut w, "other", 2)?;
    assert_eq!(hand(&mut w, reader, &first)?, [true, true, false]);
    assert_eq!(hand(&mut w, reader, &second)?, [true, false]);
    assert!(holds(&w, reader, first.first().ok_or("one")?)?);
    assert!(!holds(&w, reader, first.last().ok_or("three")?)?);

    // The owner of the node sees whose entries wait and whose were not kept.
    let quarantine = w.mesh.node(reader)?.quarantine();
    let seen = |who: Who| -> Outcome<_> {
        let key = w.mesh.key(who)?.public();
        let signer = quarantine.signers().get(&key).ok_or("it is listed")?;
        Ok((signer.waiting.entries, signer.refused.entries))
    };
    assert_eq!(seen(one)?, (2, 1));
    assert_eq!(seen(other)?, (1, 1));
    assert_eq!(quarantine.strangers().entries, 3);
    assert_eq!(quarantine.refused().entries, 2);

    // It counts again from its journal.
    w.mesh.restart(reader)?;
    assert_eq!(w.mesh.node(reader)?.quarantine().strangers().entries, 3);
    assert_eq!(hand(&mut w, reader, &second)?, [true, false]);
    Ok(())
}

#[test]
fn bytes_run_out_as_entries_do() -> Outcome {
    let (mut w, _, reader) = reader(None)?;
    let (_, made) = chain_of(&mut w, "stranger", 3)?;
    let [first, second, third] = made.as_slice() else {
        return Err("three entries".into());
    };
    let size = |entry: &Entry| -> Outcome<u64> {
        Ok(u64::try_from(
            myko_entry::Delivery::Full(entry.clone()).encode().len(),
        )?)
    };
    let two = size(first)?.saturating_add(size(second)?);
    let bytes = |bytes: u64| Room {
        entries: u64::MAX,
        bytes,
    };
    for (each, strangers) in [(two, u64::MAX), (u64::MAX, two)] {
        w.mesh.limit_quarantine(
            reader,
            Some(QuarantineLimit {
                each: bytes(each),
                strangers: bytes(strangers),
            }),
        )?;
        assert_eq!(hand(&mut w, reader, &made)?, [true, true, false]);
        assert!(!holds(&w, reader, third)?);
    }

    // A header takes less, and the content that finds no room leaves it.
    let less = size(first)?.saturating_sub(1);
    let fresh = w.mesh.start("fresh")?;
    w.join(fresh)?;
    let small = Some(QuarantineLimit {
        each: bytes(less),
        strangers: bytes(u64::MAX),
    });
    w.mesh.limit_quarantine(fresh, small)?;
    w.mesh.deliver_header(fresh, first)?;
    assert_eq!(w.mesh.deliver(fresh, first)?, Verdict::NoRoom);
    assert!(holds(&w, fresh, first)?);
    let waiting = w.mesh.node(fresh)?.quarantine().strangers();
    assert_eq!(waiting.entries, 1);
    assert!(waiting.bytes < less);
    // With room it takes the place of the header, and is counted once.
    w.mesh.limit_quarantine(fresh, Some(limit(1, 1)))?;
    assert_ne!(w.mesh.deliver(fresh, first)?, Verdict::NoRoom);
    assert_eq!(
        w.mesh.node(fresh)?.quarantine().strangers(),
        Room {
            entries: 1,
            bytes: size(first)?
        }
    );
    Ok(())
}

/// Strangers can fill what they share before a signer is named. Its entries
/// find no room then. Once it is named they need none, and what the signer
/// had waiting makes room for others.
#[test]
fn a_signer_that_is_named_needs_no_room() -> Outcome {
    let (mut w, voter, reader) = reader(Some(limit(1, 1)))?;
    let (_, noise) = chain_of(&mut w, "stranger", 1)?;
    assert_eq!(hand(&mut w, reader, &noise)?, [true]);
    let guest = w.mesh.start("guest")?;
    w.join(guest)?;
    let grant = w.mesh.grant(voter, w.project, guest, "note")?;
    let write = w
        .mesh
        .write_under(guest, &grant, w.project, &relaxed("note", "title", b"1")?)?;
    assert_eq!(w.mesh.deliver(reader, &write)?, Verdict::NoRoom);
    assert_eq!(w.mesh.deliver(reader, &grant)?, Verdict::Accepted);
    // It is sent again, and is judged as new.
    assert_eq!(w.mesh.deliver(reader, &write)?, Verdict::Accepted);
    assert!(!w.mesh.node(reader)?.quarantine().signers().is_empty());

    let early = w.mesh.start("early")?;
    w.join(early)?;
    w.mesh.limit_quarantine(early, Some(limit(1, 1)))?;
    assert_ne!(w.mesh.deliver(early, &write)?, Verdict::NoRoom);
    assert_eq!(hand(&mut w, early, &noise)?, [false]);
    w.mesh.deliver(early, &grant)?;
    assert_eq!(
        w.mesh.node(early)?.quarantine().strangers(),
        Room::default()
    );
    assert_eq!(hand(&mut w, early, &noise)?, [true]);
    Ok(())
}

/// The entries of a named signer that arrive before the one they follow wait
/// in its own share, whatever strangers do.
#[test]
fn strangers_take_nothing_from_a_named_signer() -> Outcome {
    let (mut w, voter, reader) = reader(Some(limit(1, 0)))?;
    let mut made = Vec::new();
    for value in [b"1", b"2", b"3"] {
        made.push(w.mesh.write(voter, w.project, "note", "title", value)?);
    }
    let [first, second, third] = made.as_slice() else {
        return Err("three writes".into());
    };
    let (_, noise) = chain_of(&mut w, "stranger", 1)?;
    assert_eq!(hand(&mut w, reader, &noise)?, [false]);
    assert!(matches!(
        w.mesh.deliver(reader, third)?,
        Verdict::Pending(Awaiting::Predecessor { .. })
    ));
    assert_eq!(w.mesh.deliver(reader, second)?, Verdict::NoRoom);
    assert_eq!(w.mesh.deliver(reader, first)?, Verdict::Accepted);
    assert_eq!(w.mesh.deliver(reader, second)?, Verdict::Accepted);
    let stands = w.mesh.node(reader)?.verdict_of(&third.header().id())?;
    assert_eq!(stands, Some(Verdict::Accepted));
    assert!(w.mesh.node(reader)?.quarantine().signers().len() <= 1);
    Ok(())
}

/// An entry that a receipt names as a head may be of another chain, and the
/// answers that rest on the receipt turn on that. So it is kept.
#[test]
fn an_entry_that_a_receipt_names_needs_no_room() -> Outcome {
    let (mut w, voter, reader) = reader(Some(limit(0, 0)))?;
    let (_, made) = chain_of(&mut w, "stranger", 2)?;
    let [first, second] = made.as_slice() else {
        return Err("two entries".into());
    };
    assert_eq!(w.mesh.deliver(reader, first)?, Verdict::NoRoom);
    let named = receipt(&w, voter, vec![head_of(first)?])?;
    w.mesh.deliver(reader, &named)?;
    assert_ne!(w.mesh.deliver(reader, first)?, Verdict::NoRoom);
    assert_eq!(w.mesh.deliver(reader, second)?, Verdict::NoRoom);
    Ok(())
}

/// A lender's offer is in its chain before anything names the lender. A
/// second entry with its number forks the chain, and the offer turns on that.
#[test]
fn an_entry_that_may_fork_a_chain_in_use_needs_no_room() -> Outcome {
    let (mut w, voter, reader) = reader(Some(limit(0, 0)))?;
    let lender = w.mesh.start("lender")?;
    let (theirs, founding) = w.mesh.found_principal(lender, &[(lender, EVERY_ROLE)])?;
    w.mesh.deliver(reader, &founding)?;
    let root = Root::Principal(w.owner);
    let lending = Statement::Lending(Lending {
        lender: theirs,
        node: w.mesh.node(lender)?.id(),
        borrower: w.owner,
        not_before: None,
        not_after: None,
    });
    let lending = Content::Statement(Box::new(lending));
    let offer = w.mesh.forge_content(lender, root, &lending)?;
    let change = w.mesh.change(lender, w.owner, relaxed("x", "f", b"1")?)?;
    let place = Place::First {
        key: w.mesh.key(lender)?.public(),
        opens: Opens::Under(root),
    };
    let twin = w
        .mesh
        .forge_at(lender, place, &Content::Change(Box::new(change)))?;
    assert_eq!(w.mesh.deliver(reader, &twin)?, Verdict::NoRoom);
    assert_eq!(w.mesh.deliver(reader, &offer)?, Verdict::Accepted);
    assert_ne!(w.mesh.deliver(reader, &twin)?, Verdict::NoRoom);
    let stands = w.mesh.node(reader)?.verdict_of(&offer.header().id())?;
    assert!(matches!(stands, Some(Verdict::Forked(_))), "{stands:?}");

    // An acceptance waits for an entry after one of the lender that nothing
    // names. Both are needed, the second at once and the first through it.
    let (_, made) = chain_of(&mut w, "other", 3)?;
    let [first, second, third] = made.as_slice() else {
        return Err("three entries".into());
    };
    let accepted = LendingAccepted {
        lending: third.header().id(),
    };
    let accepted = Content::Statement(Box::new(Statement::LendingAccepted(accepted)));
    let accepted = w.mesh.forge_content(voter, w.project, &accepted)?;
    w.mesh.deliver(reader, &accepted)?;
    assert!(matches!(
        w.mesh.deliver(reader, third)?,
        Verdict::Refused(Refusal::UnknownChain(_))
    ));
    w.mesh.limit_quarantine(reader, Some(limit(1, 2)))?;
    // The twin has one place of the strangers, and the first takes the other.
    assert_ne!(w.mesh.deliver(reader, first)?, Verdict::NoRoom);
    assert_eq!(w.mesh.deliver(reader, second)?, Verdict::NoRoom);
    assert_ne!(w.mesh.deliver(reader, third)?, Verdict::NoRoom);
    assert_ne!(w.mesh.deliver(reader, second)?, Verdict::NoRoom);
    Ok(())
}

/// A stranger makes keys without end, so the list of those that found no
/// room ends where the owner's limit does. The rest are counted together.
#[test]
fn the_list_of_signers_is_bounded_as_the_quarantine_is() -> Outcome {
    let (mut w, _, reader) = reader(Some(limit(1, 2)))?;
    for name in ["a", "b", "c", "d", "e", "f"] {
        let (_, made) = chain_of(&mut w, name, 1)?;
        hand(&mut w, reader, &made)?;
    }
    let quarantine = w.mesh.node(reader)?.quarantine();
    assert_eq!(quarantine.signers().len(), 4);
    assert_eq!(quarantine.unlisted().entries, 2);
    assert_eq!(quarantine.refused().entries, 4);
    Ok(())
}

/// A lower limit drops nothing. The node takes no more until there is room.
#[test]
fn a_lower_limit_drops_nothing_and_takes_nothing_more() -> Outcome {
    let (mut w, _, reader) = reader(Some(limit(5, 5)))?;
    let (_, made) = chain_of(&mut w, "stranger", 4)?;
    let (_, late) = chain_of(&mut w, "late", 1)?;
    assert_eq!(hand(&mut w, reader, &made)?, [true; 4]);
    w.mesh.limit_quarantine(reader, Some(limit(1, 2)))?;
    assert_eq!(w.mesh.node(reader)?.quarantine().strangers().entries, 4);
    assert_eq!(hand(&mut w, reader, &late)?, [false]);
    for entry in &made {
        assert!(holds(&w, reader, entry)?);
    }
    Ok(())
}

/// The memory a full quarantine takes. Run by hand, in release.
#[test]
#[ignore = "a measurement, by hand in release"]
fn by_hand_memory_of_a_full_quarantine() -> Outcome {
    let resident = || -> Outcome<u64> {
        let status = std::fs::read_to_string("/proc/self/status")?;
        let line = status
            .lines()
            .find(|line| line.starts_with("VmRSS"))
            .ok_or("no VmRSS")?;
        Ok(line.split_whitespace().nth(1).ok_or("no number")?.parse()?)
    };
    let full = 20_000_u64;
    let each = 200;
    let (mut w, _, reader) = reader(Some(limit(each, full)))?;
    w.mesh.unaudited = true;
    let before = resident()?;
    let mut sent = 0_u64;
    for name in 0..full.saturating_mul(3).checked_div(each).unwrap_or(0) {
        let (_, made) = chain_of(&mut w, &format!("stranger-{name}"), usize::try_from(each)?)?;
        hand(&mut w, reader, &made)?;
        sent = sent.saturating_add(each);
        if sent.is_multiple_of(full) {
            let strangers = w.mesh.node(reader)?.quarantine().strangers();
            println!(
                "{sent} sent, {} kept of {} KB, resident grew {} KB",
                strangers.entries,
                strangers.bytes / 1024,
                resident()?.saturating_sub(before)
            );
        }
    }
    Ok(())
}
