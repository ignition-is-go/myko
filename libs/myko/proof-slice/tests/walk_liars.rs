//! Sources that lie. Whatever a source answers, the walk ends, what the asker
//! keeps of it stays within what the caller allowed, and a walk is not called
//! through when something is known to be missing.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use myko_entry::{
    ActsBy, Ask, ChainHead, ChainId, Content, Delivery, EntityRef, Entry, EntryId, Keypair,
    ListVersion, Opens, Part, Place, Placing, Receipt, Reply, Sequence, Signer as _, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{End, Fault, Limits};
use myko_proof_slice::{Outcome, Who, World, head_of, note, relaxed};
use writers::{Writer, guest};

const ROOM: usize = 16_384;

/// The first entry of a chain whose signer nothing names.
fn stray(w: &World, at: Who, number: u32) -> Outcome<myko_entry::Entry> {
    let mut seed = [9; 32];
    for (to, from) in seed.iter_mut().zip(number.to_be_bytes()) {
        *to = from;
    }
    let key = Keypair::from_seed(&seed);
    let mut change = w
        .mesh
        .change(at, w.owner, relaxed("a", "title", b"mine")?)?;
    change.by = ActsBy::Statement(EntryId::LEAST);
    let place = Place::First {
        key: key.public(),
        opens: Opens::Under(w.project),
    };
    w.mesh
        .forge_with_key(&key, at, place, &Content::Change(Box::new(change)))
}

/// Each reply says that it is the last one, brings the first entry of one more
/// new chain, and names another branch of it that is not there.
#[test]
fn a_source_that_always_has_one_more_stranger_is_left() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.unaudited = true;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let liar = guest(&mut w, a, "liar")?;
    let source = w.mesh.node(liar)?.key();
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    let mut asks = 0_u32;
    while let Some(ask) = w.mesh.node(b)?.ask(&mut walk, ROOM)? {
        asks = asks.saturating_add(1);
        assert!(asks < 2_000, "the walk does not end");
        assert!(ask.len() < ROOM * 2, "{} bytes in ask {asks}", ask.len());
        let entry = stray(&w, a, asks)?;
        let reply = Reply::Entries {
            heads: vec![ChainHead {
                number: Sequence::LAST,
                entry: EntryId::LEAST,
                ..head_of(&entry)?
            }],
            entries: vec![Delivery::Full(entry).encode()],
            walked: Vec::new(),
            more: false,
        };
        w.mesh.node_mut(b)?.take_reply(&mut walk, &reply.encode())?;
    }
    println!("left after {asks} replies");
    Ok(())
}

/// A writer whose chain `b` holds as `a` does, and a source that is not
/// believed.
fn lied_to(entries: u32) -> Outcome<(World, [Who; 3], Vec<Entry>)> {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.unaudited = true;
    let mut writer = Writer::new(&mut w, a, 1)?;
    let mut all = Vec::new();
    for _ in 0..entries {
        writer.write(&mut w, &[a], "a")?;
        all.extend(writer.last.clone());
    }
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let liar = guest(&mut w, a, "liar")?;
    Ok((w, [a, b, liar], all))
}

const FEW: Limits = Limits {
    idle: 10,
    unproved: 3_000,
};

const fn page(entries: Vec<Vec<u8>>, heads: Vec<ChainHead>, more: bool) -> Reply {
    Reply::Entries {
        entries,
        walked: Vec::new(),
        heads,
        more,
    }
}

/// A receipt can name a number that is far ahead of all there is. A source
/// that goes there one by one gets the walk no further.
#[test]
fn a_far_number_is_not_walked_to_one_by_one() -> Outcome {
    let (mut w, [_, b, liar], _) = lied_to(1)?;
    let far = ChainHead {
        chain: ChainId::of(&Keypair::from_seed(&[5; 32]).public(), &w.project),
        number: Sequence::new(1 << 60).ok_or("a number")?,
        entry: EntryId::LEAST,
    };
    let (list, signer) = (ListVersion::FIRST, w.mesh.node(b)?.id());
    let receipt = Receipt::new(w.owner, list, signer, vec![far], WallTime(1)).ok_or("one head")?;
    let receipt = w
        .mesh
        .forge_content(b, w.project, &Content::Receipt(receipt))?;
    w.mesh.deliver(b, &receipt)?;
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk_within(w.project, source, FEW)?;
    let mut asks = 0_u32;
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        asks = asks.saturating_add(1);
        assert!(asks < 30, "the walk does not end");
        let reply = match Ask::decode(&ask)? {
            Ask::Entries { .. } => page(Vec::new(), Vec::new(), false),
            Ask::Named { .. } => Reply::Named {
                entries: Vec::new(),
                by: Vec::new(),
                outside: Vec::new(),
                labels: Vec::new(),
                done: 1,
            },
        };
        node.take_reply(&mut walk, &reply.encode())?;
    }
    assert_eq!(walk.end(), Some(End::Fault(Fault::NothingBelieved)));
    Ok(())
}

/// A source that says it knew none of the newest entries, and then gives two
/// that the asker holds in turn, changes what the asker lists only once.
#[test]
fn the_same_entries_in_turn_get_a_walk_no_further() -> Outcome {
    let (mut w, [_, b, liar], all) = lied_to(8)?;
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk_within(w.project, source, FEW)?;
    let last = all.last().ok_or("a chain")?;
    let head = ChainHead {
        entry: EntryId::LEAST,
        ..head_of(last)?
    };
    let mut asks = 0_usize;
    while node.ask(&mut walk, ROOM)?.is_some() {
        let one = all.get(if asks % 2 == 0 { 5 } else { 4 }).ok_or("one")?;
        let reply = if asks == 0 {
            page(Vec::new(), vec![head], false)
        } else {
            page(vec![Delivery::Full(one.clone()).encode()], Vec::new(), true)
        };
        asks = asks.saturating_add(1);
        assert!(asks < 30, "the walk does not end");
        node.take_reply(&mut walk, &reply.encode())?;
    }
    assert_eq!(walk.end(), Some(End::Fault(Fault::NothingBelieved)));
    Ok(())
}

/// A reply that comes after the end changes nothing.
#[test]
fn a_reply_that_comes_late_leaves_the_end_as_it_was() -> Outcome {
    let (mut w, [_, b, liar], all) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let entry = stray(&w, liar, 1)?;
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    while node.ask(&mut walk, ROOM)?.is_some() {
        node.take_reply(&mut walk, &page(Vec::new(), Vec::new(), false).encode())?;
    }
    let end = walk.end();
    assert_eq!(end, Some(End::Through));
    let held = node.journal().records().count();
    let late = [entry, all.first().ok_or("one")?.clone()].map(|one| Delivery::Full(one).encode());
    for reply in [Reply::Nothing, page(late.to_vec(), Vec::new(), true)] {
        assert!(node.take_reply(&mut walk, &reply.encode())?.is_empty());
        assert_eq!(walk.end(), end);
    }
    assert_eq!(node.journal().records().count(), held);
    Ok(())
}

/// What is kept of a source and not believed is counted over all its walks,
/// also when the asker is stopped in between. Another source has its own room.
#[test]
fn many_walks_from_one_source_share_its_room() -> Outcome {
    let (mut w, [_, b, liar], _) = lied_to(1)?;
    let before = w.mesh.node(b)?.journal().records().count();
    let kept = |w: &World| -> Outcome<usize> {
        let sizes = w.mesh.node(b)?.journal();
        let sizes = sizes
            .records()
            .map(|record| record.durable().stored_bytes().len());
        Ok(sizes.skip(before).count())
    };
    let other = guest(&mut w, b, "other")?;
    let mut number = 0;
    let mut first = 0;
    for (from, times) in [(liar, 2_usize), (other, 4)] {
        let source = w.mesh.node(from)?.key();
        for _ in 0..12 {
            let mut walk = w.mesh.node(b)?.walk_within(w.project, source, FEW)?;
            assert!(w.mesh.node(b)?.ask(&mut walk, ROOM)?.is_some());
            let mut some = Vec::new();
            for _ in 0..5 {
                number += 1;
                some.push(stray(&w, b, number)?);
            }
            some.sort_by_key(|entry| entry.header().chain());
            let size = Delivery::Full(some.first().ok_or("one")?.clone())
                .encode()
                .len();
            let some = some.into_iter().map(|one| Delivery::Full(one).encode());
            let reply = page(some.collect(), Vec::new(), false);
            w.mesh.node_mut(b)?.take_reply(&mut walk, &reply.encode())?;
            w.mesh.restart(b)?;
            let most = (FEW.unproved / size).saturating_mul(times) / 2;
            assert!(
                kept(&w)? <= most.saturating_add(2),
                "{} of {most}",
                kept(&w)?
            );
        }
        let now = kept(&w)?;
        assert!(now > first, "nothing of the source is kept");
        first = now;
    }
    Ok(())
}

/// A stranger that a grant names later is one no more, and takes no room.
#[test]
fn an_entry_that_is_believed_later_gives_its_room_back() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let mut chains = Vec::new();
    for number in 10..14 {
        // Its entries are forged where the grant is held.
        let mut writer = Writer::new(&mut w, a, number)?;
        writer.write(&mut w, &[a], "a")?;
        chains.push(writer.last.ok_or("written")?);
    }
    let size = Delivery::Full(chains.first().ok_or("one")?.clone())
        .encode()
        .len();
    let limits = Limits {
        idle: 10,
        unproved: size.saturating_mul(2).saturating_add(20),
    };
    let held = |w: &World| -> Outcome<usize> {
        let mut count = 0_usize;
        for entry in &chains {
            let node = w.mesh.node(b)?;
            count = count.saturating_add(usize::from(
                node.verdict_of(&entry.header().id())?.is_some(),
            ));
        }
        Ok(count)
    };
    let give = |w: &mut World| -> Outcome<Option<End>> {
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, limits)?;
        let mut all = chains.clone();
        all.sort_by_key(|entry| entry.header().chain());
        let all = all.into_iter().map(|one| Delivery::Full(one).encode());
        let reply = page(all.collect(), Vec::new(), false).encode();
        while node.ask(&mut walk, ROOM)?.is_some() {
            node.take_reply(&mut walk, &reply)?;
        }
        Ok(walk.end())
    };
    let end = give(&mut w)?;
    assert_ne!(end, Some(End::Through));
    assert_eq!(held(&w)?, 2);
    // The grants come, and with them the first two are believed.
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    give(&mut w)?;
    assert_eq!(held(&w)?, 4);
    Ok(())
}

/// A source can say the same of the same headers as often as a reply has room
/// for. The asker looks at each header once.
#[test]
fn counts_that_are_said_again_cost_nothing() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    w.mesh.unaudited = true;
    for _ in 0..1_500 {
        w.mesh.write(a, w.project, "b", "title", b"one")?;
    }
    let part = Part::Under(EntityRef {
        ty: note().plain(),
        id: "a".into(),
    });
    let liar = guest(&mut w, a, "liar")?;
    let asker = guest(&mut w, a, "asker")?;
    w.mesh.node_mut(asker)?.want(w.project, [part])?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(asker)?.walk(w.project, source)?;
    w.mesh.step(&mut walk, a, asker, 4 << 20, |_| ())?;
    let source = w.mesh.node(liar)?.key();
    let head = w
        .mesh
        .node(a)?
        .head(&ChainId::of(&w.mesh.node(a)?.key(), &w.project))?;
    let myko_node::HeadReading::Current(head) = head else {
        return Err("no head".into());
    };
    let node = w.mesh.node_mut(asker)?;
    let mut walk = node.walk_within(w.project, source, FEW)?;
    let reply = Reply::Named {
        entries: Vec::new(),
        by: vec![head],
        outside: Vec::new(),
        labels: (0..20_000)
            .map(|number| {
                let entity = EntityRef {
                    ty: note().plain(),
                    id: format!("place {number}").into(),
                };
                let placing = Placing {
                    entity,
                    into: None,
                    is_known: true,
                };
                (Some(placing), vec![(0, u64::MAX)])
            })
            .collect(),
        done: 1,
    }
    .encode();
    let mut asks = 0_u32;
    let began = std::time::Instant::now();
    while asks < 20
        && let Some(ask) = node.ask(&mut walk, 4 << 20)?
    {
        asks = asks.saturating_add(1);
        match Ask::decode(&ask)? {
            Ask::Entries { .. } => {
                node.take_reply(&mut walk, &page(Vec::new(), Vec::new(), false).encode())?
            }
            Ask::Named { .. } => node.take_reply(&mut walk, &reply)?,
        };
    }
    println!("{asks} replies took {:?}", began.elapsed());
    assert!(asks > 5);
    assert!(began.elapsed().as_secs() < 5, "{:?}", began.elapsed());
    Ok(())
}
