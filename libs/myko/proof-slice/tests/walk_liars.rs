//! Sources that lie. Whatever a source answers, the walk ends, what the asker
//! keeps of it stays within what the caller allowed, and a walk is not called
//! through when something is known to be missing.

#![allow(
    clippy::panic_in_result_fn,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod writers;

use std::collections::BTreeSet;

use myko_entry::{
    ActsBy, Ask, Bookmark, ChainHead, ChainId, Content, Delivery, EntityRef, Entry, EntryId,
    Keypair, Link, ListVersion, Opens, Part, Place, Placing, Receipt, Reply, Scope, Sequence,
    Signer as _, Stop, WallTime,
};
use myko_journal::{Journal as _, Note};
use myko_node::{End, Fault, Limits, Verdict};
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
    reading: 8 << 20,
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
    // One that has little room does the same, so no fault is named. Nothing was
    // said for the next walk, so it comes no further.
    let passed = u64::from(asks) - 1;
    let end = End::Slow {
        passed,
        left: (1 << 60) - passed,
        is_noted: false,
    };
    assert_eq!(walk.end(), Some(end));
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
        let one = all
            .get(if asks.is_multiple_of(2) { 5 } else { 4 })
            .ok_or("one")?;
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
        reading: 8 << 20,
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

/// The room that an entry took is there for others once it is believed.
#[test]
fn an_entry_that_is_believed_later_leaves_its_room_to_others() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let mut named = Vec::new();
    for number in 10..12 {
        let mut writer = Writer::new(&mut w, a, number)?;
        writer.write(&mut w, &[a], "a")?;
        named.push(writer.last.ok_or("written")?);
    }
    let others = vec![stray(&w, liar, 1)?, stray(&w, liar, 2)?];
    let size = |entry: &Entry| Delivery::Full(entry.clone()).encode().len();
    let largest = named.iter().chain(&others).map(size).max();
    let limits = Limits {
        idle: 10,
        unproved: largest.ok_or("one")?.saturating_mul(2),
        reading: 8 << 20,
    };
    let give = |w: &mut World, some: &[Entry]| -> Outcome<usize> {
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, limits)?;
        let mut some = some.to_vec();
        some.sort_by_key(|entry| entry.header().chain());
        let held: Vec<EntryId> = some.iter().map(|entry| entry.header().id()).collect();
        let some = some.into_iter().map(|one| Delivery::Full(one).encode());
        assert!(node.ask(&mut walk, ROOM)?.is_some());
        let reply = page(some.collect(), Vec::new(), false);
        node.take_reply(&mut walk, &reply.encode())?;
        let mut count = 0_usize;
        for id in held {
            count = count.saturating_add(usize::from(node.verdict_of(&id)?.is_some()));
        }
        Ok(count)
    };
    assert_eq!(give(&mut w, &named)?, 2);
    assert_eq!(give(&mut w, &others)?, 0, "the room is used up");
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    assert_eq!(give(&mut w, &others)?, 2);
    Ok(())
}

/// The grants come from elsewhere while the walk is open. What had no room
/// before fits then, and the same walk asks for it.
#[test]
fn an_entry_that_fits_by_the_end_of_a_pass_is_asked_for_again() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let mut chains = Vec::new();
    for number in 10..14 {
        let mut writer = Writer::new(&mut w, a, number)?;
        writer.write(&mut w, &[a], "a")?;
        chains.push(writer.last.ok_or("written")?);
    }
    chains.sort_by_key(|entry| entry.header().chain());
    let all: Vec<_> = chains
        .iter()
        .map(|one| Delivery::Full(one.clone()).encode())
        .collect();
    let limits = Limits {
        idle: 10,
        unproved: all.iter().map(Vec::len).sum::<usize>() / 2 + 20,
        reading: 8 << 20,
    };
    let held = |w: &World| -> Outcome<usize> {
        let records = w.mesh.node(b)?.journal().records();
        let ids: Vec<_> = records.map(|record| record.header().id()).collect();
        let is_held = |entry: &&Entry| ids.contains(&entry.header().id());
        Ok(chains.iter().filter(is_held).count())
    };
    let mut walk = w.mesh.node(b)?.walk_within(w.project, source, limits)?;
    let mut is_first = true;
    while let Some(ask) = w.mesh.node(b)?.ask(&mut walk, ROOM)? {
        let reply = match Ask::decode(&ask)? {
            Ask::Entries { .. } => page(all.clone(), Vec::new(), false),
            Ask::Named { .. } => Reply::Named {
                entries: Vec::new(),
                by: Vec::new(),
                outside: Vec::new(),
                labels: Vec::new(),
                done: u64::MAX,
            },
        };
        if is_first {
            // A question of its own keeps the walk open past this page.
            let far = head_of(&stray(&w, a, 1)?)?;
            let signer = w.mesh.node(a)?.id();
            let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, vec![far], WallTime(1));
            let receipt = Content::Receipt(receipt.ok_or("one head")?);
            let receipt = w.mesh.forge_content(a, w.project, &receipt)?;
            w.mesh.deliver(a, &receipt)?;
            w.mesh.relay(a, b, &receipt.header().chain(), None)?;
        }
        w.mesh.node_mut(b)?.take_reply(&mut walk, &reply.encode())?;
        is_first = false;
    }
    assert_eq!(held(&w)?, 4, "{:?}", walk.end());
    Ok(())
}

/// Gives each of `news` in a reply, and after each one a reply that brings
/// nothing. Says how many replies the walk took, and how it ended.
fn by_turns(w: &mut World, b: Who, source: Who, news: &[Entry]) -> Outcome<(usize, Option<End>)> {
    let source = w.mesh.node(source)?.key();
    let node = w.mesh.node_mut(b)?;
    let limits = Limits {
        idle: 10,
        unproved: 1 << 20,
        reading: 8 << 20,
    };
    let mut walk = node.walk_within(w.project, source, limits)?;
    let mut replies = 0_usize;
    for one in news {
        for _ in 0..2 {
            if node.ask(&mut walk, ROOM)?.is_none() {
                return Ok((replies, walk.end()));
            }
            let reply = page(vec![Delivery::Full(one.clone()).encode()], Vec::new(), true);
            node.take_reply(&mut walk, &reply.encode())?;
            replies = replies.saturating_add(1);
        }
    }
    Ok((replies, walk.end()))
}

/// A stranger that the asker has room for costs nothing and earns nothing, so
/// strangers do not make up for replies that bring nothing.
#[test]
fn strangers_do_not_pay_for_replies_that_bring_nothing() -> Outcome {
    let (mut w, [_, b, liar], _) = lied_to(1)?;
    let mut news = Vec::new();
    for number in 0..40 {
        news.push(stray(&w, liar, number)?);
    }
    let (replies, end) = by_turns(&mut w, b, liar, &news)?;
    assert_eq!(end, Some(End::Fault(Fault::NothingBelieved)));
    assert!(replies < 40, "{replies} replies");
    Ok(())
}

/// An entry that is believed pays for one reply that brings nothing. So a
/// source that brings something half of the time is not left.
#[test]
fn entries_that_are_believed_pay_for_replies_that_bring_nothing() -> Outcome {
    let (mut w, [a, b, liar], all) = lied_to(1)?;
    let first = all.first().ok_or("one")?.header().chain();
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    let mut news = Vec::new();
    for number in 0..40 {
        let title = format!("{number}");
        news.push(w.mesh.write(a, w.project, "a", "title", title.as_bytes())?);
    }
    assert!(news.iter().all(|entry| entry.header().chain() != first));
    let (replies, end) = by_turns(&mut w, b, liar, &news)?;
    assert_eq!((replies, end), (80, None));
    Ok(())
}

/// A node of the owner can hold what is refused, and hands it on. That takes
/// up no room, since the owner answers for it.
#[test]
fn a_node_of_the_owner_is_charged_for_nothing() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let grant = w.mesh.grant(a, w.project, liar, "a")?;
    let mut change = w
        .mesh
        .change(liar, w.owner, relaxed("b", "title", b"mine")?)?;
    change.by = ActsBy::Statement(grant.header().id());
    let entry = w
        .mesh
        .forge_content(liar, w.project, &Content::Change(Box::new(change)))?;
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let limits = Limits {
        idle: 10,
        unproved: 0,
        reading: 8 << 20,
    };
    let mut walk = node.walk_within(w.project, source, limits)?;
    assert!(node.ask(&mut walk, ROOM)?.is_some());
    let reply = page(
        vec![Delivery::Full(entry.clone()).encode()],
        Vec::new(),
        false,
    );
    node.take_reply(&mut walk, &reply.encode())?;
    let verdict = node.verdict_of(&entry.header().id())?;
    assert!(matches!(verdict, Some(Verdict::Refused(_))), "{verdict:?}");
    Ok(())
}

/// The place of one walk that was cut, as the disk has it.
fn place(w: &World, who: Who) -> Outcome<Bookmark> {
    let notes: Vec<Note> = w.mesh.node(who)?.journal().notes()?;
    let is_place = |note: &&Note| {
        let kind = note.name.split(|byte| *byte == 0).nth(1);
        kind.and_then(<[u8]>::first) == Some(&b'b')
    };
    let mut places = notes.iter().filter(is_place);
    let place = places.next().ok_or("no place")?;
    assert!(places.next().is_none(), "one place");
    Ok(Bookmark::decode(&place.value)?)
}

/// A source that is not believed goes far with one reply that brings nothing,
/// and says that it knows every part. Its place says nothing of the parts, and
/// a walk from a node of the owner does not begin there.
#[test]
fn the_place_of_a_source_that_is_not_believed_is_its_own() -> Outcome {
    let (mut w, [a, b, liar], all) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let held = Delivery::Full(all.first().ok_or("one")?.clone()).encode();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    assert!(node.ask(&mut walk, ROOM)?.is_some());
    let reply = Reply::Entries {
        entries: vec![held],
        walked: vec![0],
        heads: Vec::new(),
        more: true,
    };
    node.take_reply(&mut walk, &reply.encode())?;
    let Stop::Entries { after, walked, .. } = place(&w, b)?.place else {
        return Err("another place".into());
    };
    assert!(after.is_some(), "the walk went on");
    assert!(walked.is_none_or(|walked| walked.is_empty()));
    let believed = w.mesh.node(a)?.key();
    let node = w.mesh.node(b)?;
    for (from, begins) in [(believed, true), (source, false)] {
        let mut walk = node.walk(w.project, from)?;
        let ask = node.ask(&mut walk, ROOM)?.ok_or("no ask")?;
        let Ask::Entries { after, .. } = Ask::decode(&ask)? else {
            return Err("another ask".into());
        };
        assert_eq!(after.is_none(), begins);
    }
    Ok(())
}

/// What a source spent is noted where its walk was cut. So one that is cut
/// after each reply is found out as well.
#[test]
fn replies_that_bring_nothing_are_counted_over_walks_that_are_cut() -> Outcome {
    let (mut w, [_, b, liar], all) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let held = Delivery::Full(all.first().ok_or("one")?.clone()).encode();
    let reply = page(vec![held], Vec::new(), true).encode();
    for _ in 0..30 {
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, FEW)?;
        if node.ask(&mut walk, ROOM)?.is_some() {
            node.take_reply(&mut walk, &reply)?;
        }
        if walk.end() == Some(End::Fault(Fault::NothingBelieved)) {
            return Ok(());
        }
        w.mesh.restart(b)?;
    }
    Err("the source is never left".into())
}

/// An entry that was given and could not be taken is remembered where a walk
/// is cut, so the walk that goes on there is not through.
#[test]
fn an_entry_that_was_not_taken_is_remembered_over_a_cut() -> Outcome {
    let (mut w, [a, b, liar], all) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let mut writer = Writer::new(&mut w, a, 5)?;
    writer.write(&mut w, &[a], "a")?;
    writer.write(&mut w, &[a], "a")?;
    // Its chain cannot be told without the first one.
    let second = Delivery::Full(writer.last.ok_or("two")?).encode();
    let held = Delivery::Full(all.first().ok_or("one")?.clone()).encode();
    let nothing = |ask: &[u8]| -> Outcome<Vec<u8>> {
        Ok(match Ask::decode(ask)? {
            Ask::Entries { .. } => page(Vec::new(), Vec::new(), false),
            Ask::Named { .. } => Reply::Named {
                entries: Vec::new(),
                by: Vec::new(),
                outside: Vec::new(),
                labels: Vec::new(),
                done: u64::MAX,
            },
        }
        .encode())
    };
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    assert!(node.ask(&mut walk, ROOM)?.is_some());
    node.take_reply(
        &mut walk,
        &page(vec![held.clone()], Vec::new(), true).encode(),
    )?;
    // The next one comes to the end and begins again, and is cut there.
    let mut walk = node.walk(w.project, source)?;
    let mut is_again = false;
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        is_again = matches!(Ask::decode(&ask)?, Ask::Entries { after: None, .. });
        if is_again {
            break;
        }
        node.take_reply(&mut walk, &nothing(&ask)?)?;
    }
    assert!(is_again, "it goes through all of it");
    let reply = page(vec![second, held], Vec::new(), true);
    node.take_reply(&mut walk, &reply.encode())?;
    let mut walk = node.walk(w.project, source)?;
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        node.take_reply(&mut walk, &nothing(&ask)?)?;
    }
    assert_eq!(walk.end(), Some(End::BrokenOff));
    Ok(())
}

/// The room that an end names would have held all that the source gave, also
/// what came after the first entry that did not fit.
#[test]
fn the_room_that_an_end_names_would_have_done() -> Outcome {
    let (mut w, [_, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let strays = changes_of(&w, liar, &Keypair::from_seed(&[5; 32]), 10, None)?;
    let all: Vec<_> = strays
        .iter()
        .map(|one| Delivery::Full(one.clone()).encode())
        .collect();
    let mut limits = Limits {
        idle: 10,
        unproved: 0,
        reading: 8 << 20,
    };
    for is_enough in [false, true] {
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, limits)?;
        while node.ask(&mut walk, ROOM)?.is_some() {
            let reply = page(all.clone(), Vec::new(), false);
            node.take_reply(&mut walk, &reply.encode())?;
        }
        match walk.end() {
            Some(End::RoomTooSmall { needs }) if !is_enough => limits.unproved = needs,
            end => assert!(is_enough && end == Some(End::Through), "{end:?}"),
        }
    }
    let last = strays.last().ok_or("a last one")?.header().id();
    assert!(w.mesh.node(b)?.verdict_of(&last)?.is_some());
    Ok(())
}

/// A source can give more entries without a place than there is room to
/// remember. Then nothing says that each came again, so the walk is not
/// through, and the next one is.
#[test]
fn more_than_a_walk_can_remember_keeps_it_from_being_through() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let mut writer = Writer::new(&mut w, a, 5)?;
    let mut line = Vec::new();
    for _ in 0..30 {
        writer.write(&mut w, &[a], "a")?;
        line.push(Delivery::Full(writer.last.clone().ok_or("written")?).encode());
    }
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    for (first, last) in [
        // The second is first, so that all but one have no place.
        (line[1..].to_vec(), End::BrokenOff),
        (Vec::new(), End::Through),
    ] {
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, FEW)?;
        let mut first = Some(first);
        while node.ask(&mut walk, ROOM)?.is_some() {
            let reply = first.take().map_or_else(
                || page(line.clone(), Vec::new(), false),
                |some| page(some, Vec::new(), true),
            );
            node.take_reply(&mut walk, &reply.encode())?;
        }
        assert_eq!(walk.end(), Some(last));
    }
    Ok(())
}

/// What a source that is not believed says of headers takes room while the
/// walk is open. When there is none left, the end says so.
#[test]
fn a_long_name_needs_room() -> Outcome {
    let (mut w, [a, _, liar], _) = lied_to(1)?;
    w.mesh.write(a, w.project, "b", "title", b"one")?;
    let asker = guest(&mut w, a, "asker")?;
    let part = Part::Under(EntityRef {
        ty: note().plain(),
        id: "a".into(),
    });
    w.mesh.node_mut(asker)?.want(w.project, [part])?;
    let believed = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(asker)?.walk(w.project, believed)?;
    w.mesh.step(&mut walk, a, asker, ROOM, |_| ())?;
    let source = w.mesh.node(liar)?.key();
    let own = ChainId::of(&believed, &w.project);
    let myko_node::HeadReading::Current(head) = w.mesh.node(a)?.head(&own)? else {
        return Err("no head".into());
    };
    for (length, is_small) in [(10, false), (4_000, true)] {
        let node = w.mesh.node_mut(asker)?;
        let mut walk = node.walk_within(w.project, source, FEW)?;
        let mut names = 0_u32;
        while let Some(ask) = node.ask(&mut walk, ROOM)? {
            let reply = match Ask::decode(&ask)? {
                Ask::Entries { .. } => page(Vec::new(), Vec::new(), false),
                Ask::Named { .. } => {
                    names += 1;
                    let placing = Placing {
                        entity: EntityRef {
                            ty: note().plain(),
                            id: "x".repeat(length).into(),
                        },
                        into: None,
                        is_known: true,
                    };
                    Reply::Named {
                        entries: Vec::new(),
                        by: vec![head],
                        outside: Vec::new(),
                        labels: vec![(Some(placing), vec![(0, u64::MAX)])],
                        done: u64::MAX,
                    }
                }
            };
            node.take_reply(&mut walk, &reply.encode())?;
        }
        assert!(names > 0);
        let end = walk.end();
        let is_full = matches!(end, Some(End::RoomTooSmall { needs }) if needs > 4_000);
        assert_eq!(is_full, is_small, "{end:?}");
    }
    Ok(())
}

/// An answer about headers that gets past none of what was asked is none that
/// a node gives.
#[test]
fn an_answer_about_nothing_that_was_asked_is_a_fault() -> Outcome {
    let (mut w, [a, _]) = World::pair()?;
    w.mesh.unaudited = true;
    let asker = guest(&mut w, a, "asker")?;
    let part = Part::subject(&note(), &myko_entry::Subject::Entity("a".into()));
    w.mesh.write(a, w.project, "b", "title", b"one")?;
    w.mesh.node_mut(asker)?.want(w.project, [part])?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(asker)?.walk(w.project, source)?;
    while let Some(ask) = w.mesh.node(asker)?.ask(&mut walk, ROOM)? {
        if matches!(Ask::decode(&ask)?, Ask::Named { .. }) {
            let reply = Reply::Named {
                entries: Vec::new(),
                by: Vec::new(),
                outside: Vec::new(),
                labels: Vec::new(),
                done: 0,
            };
            let node = w.mesh.node_mut(asker)?;
            node.take_reply(&mut walk, &reply.encode())?;
            assert_eq!(walk.end(), Some(End::Fault(Fault::NoAnswer)));
            return Ok(());
        }
        w.mesh.step(&mut walk, a, asker, ROOM, |_| ())?;
    }
    Err("no header was asked about".into())
}

/// A last page with bytes that nobody can read is asked for again.
#[test]
fn a_last_page_that_came_damaged_is_asked_for_again() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    for value in [b"one", b"two"] {
        w.mesh.write(a, w.project, "a", "title", value)?;
    }
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    let mut is_damaged = false;
    let mesh = &mut w.mesh;
    let damage = |_: &Ask, reply: &mut Reply| {
        if let Reply::Entries { entries, more, .. } = reply
            && !*more
            && !is_damaged
            && let Some(last) = entries.last_mut()
        {
            *last = vec![0];
            is_damaged = true;
        }
    };
    let mut damage = damage;
    while mesh
        .step_changed(&mut walk, a, b, ROOM, |_| (), &mut damage)?
        .is_some()
    {}
    assert!(is_damaged);
    assert_eq!(walk.end(), Some(End::Through));
    let held = |who| -> Outcome<usize> { Ok(w.mesh.node(who)?.journal().records().count()) };
    assert_eq!(held(b)?, held(a)?);
    Ok(())
}

/// A node that stops copying forgets what it charged to a source.
#[test]
fn a_node_that_stops_copying_gives_the_room_back() -> Outcome {
    let (mut w, [_, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let some = [stray(&w, liar, 1)?, stray(&w, liar, 2)?];
    let size = |entry: &Entry| Delivery::Full(entry.clone()).encode().len();
    let limits = Limits {
        idle: 10,
        unproved: some.iter().map(size).max().ok_or("one")?,
        reading: 8 << 20,
    };
    for (turn, entry) in some.iter().enumerate() {
        if turn == 1 {
            w.mesh.node_mut(b)?.stop_copying(w.project)?;
            w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
        }
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, limits)?;
        assert!(node.ask(&mut walk, ROOM)?.is_some());
        let reply = page(
            vec![Delivery::Full(entry.clone()).encode()],
            Vec::new(),
            false,
        );
        node.take_reply(&mut walk, &reply.encode())?;
        assert!(node.verdict_of(&entry.header().id())?.is_some(), "{turn}");
    }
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

/// A source gives entries of a forked chain that come before what it gave
/// already. The asker does not go back along the chain for each of them.
#[test]
fn entries_that_come_before_a_branch_that_was_given_cost_little() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let writer = Writer::new(&mut w, a, 5)?;
    let line = changes_of(&w, a, &writer.key, 20_000, None)?;
    let first = head_of(line.first().ok_or("a first one")?)?;
    // Two branches after the first entry.
    let twin = {
        let place = Place::Next(Link::after(&first).ok_or("the chain is full")?);
        let change = w.mesh.change(a, w.owner, relaxed("b", "title", b"twin")?)?;
        let content = Content::Change(Box::new(change));
        w.mesh.forge_with_key(&writer.key, a, place, &content)?
    };
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    for entry in line.iter().chain([&twin]) {
        w.mesh.deliver(b, entry)?;
    }
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    let mut give = |some: Vec<Vec<u8>>| -> Outcome<std::time::Duration> {
        let _ask = node.ask(&mut walk, ROOM)?.ok_or("nothing to ask")?;
        let reply = page(some, Vec::new(), true).encode();
        let began = std::time::Instant::now();
        node.take_reply(&mut walk, &reply)?;
        Ok(began.elapsed())
    };
    let last = line.last().ok_or("a last one")?;
    give(vec![header_of(&twin), header_of(last)])?;
    let before = line.iter().rev().skip(1).take(4_000).map(header_of);
    let took = give(before.collect())?;
    println!("4000 entries took {took:?}");
    assert!(took.as_secs() < 5, "{took:?}");
    Ok(())
}

/// A reply can say one thing of all that was asked as often as it has room
/// for. The asker takes each once.
#[test]
fn what_a_reply_says_again_costs_little() -> Outcome {
    let (mut w, [a, b, _], _) = lied_to(1)?;
    let writer = Writer::new(&mut w, a, 5)?;
    let line = changes_of(&w, a, &writer.key, 4_000, None)?;
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    // Every other one is a header alone, so each is a run of its own.
    for pair in line.chunks(2) {
        if let [withheld, whole] = pair {
            w.mesh.deliver_header(b, withheld)?;
            w.mesh.deliver(b, whole)?;
        }
    }
    let last = head_of(line.last().ok_or("a last one")?)?;
    let source = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    let room = 1 << 20;
    let _ask = node.ask(&mut walk, room)?.ok_or("nothing to ask")?;
    let nothing = page(Vec::new(), Vec::new(), false).encode();
    node.take_reply(&mut walk, &nothing)?;
    let ask = node
        .ask(&mut walk, room)?
        .ok_or("no headers to ask about")?;
    let Ask::Named { runs, .. } = Ask::decode(&ask)? else {
        return Err("it asks about no header".into());
    };
    let asked: usize = runs.iter().map(|(_, runs)| runs.len()).sum();
    assert!(asked >= 2_000, "{asked}");
    let all = vec![(0, u64::MAX)];
    let reply = Reply::Named {
        entries: Vec::new(),
        by: vec![last],
        outside: vec![(0, all.clone()); 200_000],
        labels: vec![(None, all); 200_000],
        done: 1,
    }
    .encode();
    let began = std::time::Instant::now();
    node.take_reply(&mut walk, &reply)?;
    let took = began.elapsed();
    println!("400000 statements took {took:?}");
    assert!(took.as_secs() < 2, "{took:?}");
    Ok(())
}

/// While a walk asks about headers, a receipt comes that names more. The asker
/// asks about what is new alone. Else each receipt would let a source have all
/// of the other questions put to it again.
#[test]
fn a_receipt_has_no_question_asked_twice() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let writer = Writer::new(&mut w, a, 5)?;
    let other = Writer::new(&mut w, a, 6)?;
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    // One chain has two branches, so what is past its fork is asked by id.
    let line = changes_of(&w, a, &writer.key, 4, None)?;
    let first = head_of(line.first().ok_or("a first one")?)?;
    let place = Place::Next(Link::after(&first).ok_or("the chain is full")?);
    let change = w.mesh.change(a, w.owner, relaxed("b", "title", b"twin")?)?;
    let content = Content::Change(Box::new(change));
    let twin = w.mesh.forge_with_key(&writer.key, a, place, &content)?;
    let straight = changes_of(&w, a, &other.key, 4, None)?;
    for entry in line.iter().chain([&twin]).chain(&straight) {
        w.mesh.deliver_header(b, entry)?;
    }
    let mut late = Writer::new(&mut w, a, 7)?;
    w.mesh.relay(a, b, &signer, None)?;
    late.write(&mut w, &[a], "late")?;
    let receipt = w.mesh.receipt(a, w.project)?;
    let mut give = vec![Delivery::Full(receipt).encode()];
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    let _ask = node.ask(&mut walk, ROOM)?.ok_or("nothing to ask")?;
    node.take_reply(&mut walk, &page(Vec::new(), Vec::new(), false).encode())?;
    let (mut numbers, mut ids, mut asks) = (BTreeSet::new(), BTreeSet::new(), 0);
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        let Ask::Named { runs, lacks, .. } = Ask::decode(&ask)? else {
            break;
        };
        asks += 1;
        for (chain, runs) in runs {
            for (from, to) in runs {
                for number in from.get()..=to.get() {
                    assert!(numbers.insert((chain, number)), "{chain} {number} again");
                }
            }
        }
        for id in lacks {
            assert!(ids.insert(id), "{id} again");
        }
        let reply = Reply::Named {
            entries: std::mem::take(&mut give),
            by: Vec::new(),
            outside: Vec::new(),
            labels: Vec::new(),
            done: u64::MAX,
        };
        node.take_reply(&mut walk, &reply.encode())?;
    }
    assert!(asks > 1, "the receipt named nothing new");
    assert!(!numbers.is_empty() && !ids.is_empty());
    Ok(())
}

/// Entries that `who` signs with its own key after `last`, whatever lets it.
fn own_changes(w: &World, who: Who, count: u32, last: Option<ChainHead>) -> Outcome<Vec<Entry>> {
    changes_of(w, who, &w.mesh.key(who)?, count, last)
}

/// The same, signed with any key.
fn changes_of(
    w: &World,
    who: Who,
    key: &Keypair,
    count: u32,
    mut last: Option<ChainHead>,
) -> Outcome<Vec<Entry>> {
    let mut all = Vec::new();
    for _ in 0..count {
        let place = match last {
            None => Place::First {
                key: key.public(),
                opens: Opens::Under(w.project),
            },
            Some(last) => Place::Next(Link::after(&last).ok_or("the chain is full")?),
        };
        let mut change = w
            .mesh
            .change(who, w.owner, relaxed("a", "title", b"mine")?)?;
        change.by = ActsBy::Statement(EntryId::LEAST);
        let entry = w
            .mesh
            .forge_with_key(key, who, place, &Content::Change(Box::new(change)))?;
        last = Some(head_of(&entry)?);
        all.push(entry);
    }
    Ok(all)
}

fn header_of(entry: &Entry) -> Vec<u8> {
    Delivery::Withheld(entry.header().clone()).encode()
}

fn stored(w: &World, who: Who) -> Outcome<usize> {
    let journal = w.mesh.node(who)?.journal();
    let notes = journal.notes()?;
    let notes = notes.iter().map(|note| note.name.len() + note.value.len());
    let entries = journal.records();
    let entries = entries.map(|record| record.durable().stored_bytes().len());
    Ok(notes.sum::<usize>() + entries.sum::<usize>())
}

/// A grant to read names its holder, so nothing that the holder signs is of a
/// stranger. It may write nothing all the same, and its headers are worth
/// nothing to the asker.
#[test]
fn the_headers_of_a_reader_get_a_walk_no_further() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let signer = ChainId::of(&w.mesh.node(a)?.key(), &w.project);
    w.mesh.relay(a, b, &signer, None)?;
    let before = stored(&w, b)?;
    let source = w.mesh.node(liar)?.key();
    let mut walk = w.mesh.node(b)?.walk_within(w.project, source, FEW)?;
    let mut last = None;
    let mut replies = 0_u32;
    while w.mesh.node(b)?.ask(&mut walk, ROOM)?.is_some() {
        replies += 1;
        assert!(replies < 100, "the walk does not end");
        let one = own_changes(&w, liar, 1, last)?;
        let one = one.first().ok_or("one")?;
        last = Some(head_of(one)?);
        let reply = page(vec![header_of(one)], Vec::new(), true).encode();
        w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
    }
    assert_eq!(walk.end(), Some(End::Fault(Fault::NothingBelieved)));
    let more = stored(&w, b)? - before;
    assert!(more < 2_000, "{more} bytes stored for {replies} replies");
    Ok(())
}

/// One header of a reader says nothing of what the asker shows, so it leaves
/// no gap. The answer names the chain that was left out.
#[test]
fn a_header_of_a_reader_is_no_gap() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let one = own_changes(&w, liar, 1, None)?;
    w.mesh.walk(a, b, w.project)?;
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk_within(w.project, source, FEW)?;
    assert!(node.ask(&mut walk, ROOM)?.is_some());
    let reply = page(vec![header_of(&one[0])], Vec::new(), true).encode();
    node.take_reply(&mut walk, &reply)?;
    for _ in 0..3 {
        w.mesh.walk(a, b, w.project)?;
    }
    let node = w.mesh.node(b)?;
    assert_eq!(node.missing(&w.project)?, Vec::new());
    let answer = node.list(w.project, &Part::All)?;
    assert!(answer.is_complete(), "{:?}", answer.gaps);
    Ok(())
}

/// An honest source gives chains of writers whose grants the asker never saw,
/// and none of them fits in the room there is. It did nothing wrong. The end
/// says which room would do, and walks with that one come to the end.
#[test]
fn a_room_that_is_too_small_is_no_fault_of_the_source() -> Outcome {
    let (mut w, [a, b, honest], _) = lied_to(1)?;
    w.mesh
        .node_mut(honest)?
        .want(w.project, [Part::Of(Scope::Root)])?;
    for number in 0..20 {
        let mut writer = Writer::new(&mut w, a, 100 + number)?;
        for _ in 0..3 {
            writer.write(&mut w, &[a], "a")?;
        }
    }
    let mut long = Writer::new(&mut w, a, 200)?;
    for _ in 0..100 {
        long.write(&mut w, &[a], "a")?;
    }
    w.mesh.walk(a, honest, w.project)?;
    let source = w.mesh.node(honest)?.key();
    let mut limits = Limits {
        idle: 3,
        unproved: 0,
        reading: 8 << 20,
    };
    let mut walks = 0;
    let end = loop {
        walks += 1;
        let mut walk = w.mesh.node(b)?.walk_within(w.project, source, limits)?;
        while w.mesh.step(&mut walk, honest, b, 400, |_| ())?.is_some() {}
        match walk.end() {
            Some(End::RoomTooSmall { needs }) if walks < 20 => limits.unproved = needs,
            end => break end,
        }
    };
    assert_eq!(end, Some(End::Through));
    assert!(walks > 1, "the first room was enough");
    Ok(())
}

/// A receipt names a chain of `count` entries that are nothing to `b`. An honest
/// guest holds them.
fn far_ahead(count: usize) -> Outcome<(World, Who, Who)> {
    let (mut w, [a, b, honest], _) = lied_to(1)?;
    let every = Part::Of(Scope::Root);
    w.mesh.node_mut(honest)?.want(w.project, [every])?;
    let one = Part::subject(&note(), &myko_entry::Subject::Entity("a".into()));
    w.mesh.node_mut(b)?.want(w.project, [one])?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    for _ in 0..count {
        writer.write(&mut w, &[a], "z")?;
    }
    w.mesh.walk(a, honest, w.project)?;
    let receipt = w.mesh.receipt(a, w.project)?;
    w.mesh.relay(a, b, &receipt.header().chain(), None)?;
    Ok((w, b, honest))
}

/// One walk from `honest` with replies of `room`.
fn walk_slowly(
    w: &mut World,
    [b, honest]: [Who; 2],
    limits: Limits,
    room: usize,
    cut: usize,
) -> Outcome<(usize, Option<End>)> {
    let source = w.mesh.node(honest)?.key();
    let mut walk = w.mesh.node(b)?.walk_within(w.project, source, limits)?;
    let mut replies = 0;
    while replies < cut && w.mesh.step(&mut walk, honest, b, room, |_| ())?.is_some() {
        replies += 1;
    }
    Ok((replies, walk.end()))
}

/// An honest source with little room for a reply looks at one entry of a long
/// run with each. It is slow and not at fault, and walks with more replies come
/// through. That holds also when the walk is cut on the way.
#[test]
fn a_slow_source_is_not_at_fault() -> Outcome {
    for cut in [usize::MAX, 1, 4] {
        for count in [2, 30] {
            let (mut w, b, honest) = far_ahead(count)?;
            let mut limits = Limits {
                idle: 0,
                ..Limits::default()
            };
            let mut grown = 0;
            for walks in 0.. {
                assert!(walks < 500, "the walks do not come to an end");
                match walk_slowly(&mut w, [b, honest], limits, 90, cut)?.1 {
                    // This source is known to be honest, so more replies help.
                    Some(End::Slow { left, .. }) => {
                        assert!(left > 0 && left <= u64::try_from(count)?);
                        limits.idle = 2 * limits.idle + 1;
                        grown += 1;
                    }
                    None => w.mesh.restart(b)?,
                    end => {
                        assert_eq!(end, Some(End::Through));
                        break;
                    }
                }
            }
            assert!(grown > 0, "{cut} {count}");
        }
    }
    Ok(())
}

/// What the limits that a caller gets by default leave a slow source. Below
/// about 300 bytes for a reply it gets through one entry with each. Naming the two
/// entries that say which branch it speaks of takes most of that.
#[test]
fn by_default_only_a_source_with_hardly_any_room_is_too_slow() -> Outcome {
    let (mut w, b, honest) = far_ahead(1_100)?;
    let disk = w.mesh.snapshot(b)?;
    for (room, is_slow) in [(90, true), (200, true), (300, false), (16_384, false)] {
        w.mesh.roll_back(b, disk.clone())?;
        let limits = Limits::default();
        let (replies, end) = walk_slowly(&mut w, [b, honest], limits, room, usize::MAX)?;
        println!("room {room}: {replies} replies, {end:?}");
        let is = matches!(end, Some(End::Slow { .. }));
        assert_eq!(is, is_slow, "{room}: {end:?}");
        assert!(is_slow || end == Some(End::Through), "{room}: {end:?}");
    }
    Ok(())
}

/// What had no room is remembered where a walk is cut. So when the next one is
/// left without anything new, the end speaks of the room and names no fault.
#[test]
fn what_had_no_room_is_remembered_over_a_cut() -> Outcome {
    let (mut w, [_, b, liar], _) = lied_to(1)?;
    let source = w.mesh.node(liar)?.key();
    let first = Delivery::Full(stray(&w, liar, 1)?).encode();
    let limits = Limits {
        idle: 3,
        unproved: 0,
        reading: 8 << 20,
    };
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk_within(w.project, source, limits)?;
    assert!(node.ask(&mut walk, ROOM)?.is_some());
    node.take_reply(&mut walk, &page(vec![first], Vec::new(), true).encode())?;
    w.mesh.restart(b)?;
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk_within(w.project, source, limits)?;
    while node.ask(&mut walk, ROOM)?.is_some() {
        let nothing = page(Vec::new(), Vec::new(), true);
        node.take_reply(&mut walk, &nothing.encode())?;
    }
    let end = walk.end();
    assert!(matches!(end, Some(End::RoomTooSmall { .. })), "{end:?}");
    Ok(())
}

/// A source says that it got through more than it was asked. Only what was
/// asked is behind the asker then, and it asks about all the rest.
#[test]
fn a_source_gets_through_no_more_than_it_was_asked() -> Outcome {
    let (mut w, [a, b, liar], _) = lied_to(1)?;
    let chains: BTreeSet<ChainId> = (1..5)
        .map(|seed| ChainId::of(&Keypair::from_seed(&[seed; 32]).public(), &w.project))
        .collect();
    let heads = chains.iter().map(|chain| ChainHead {
        chain: *chain,
        number: Sequence::FIRST,
        entry: EntryId::LEAST,
    });
    let signer = w.mesh.node(a)?.id();
    let list = ListVersion::FIRST;
    let receipt = Receipt::new(w.owner, list, signer, heads.collect(), WallTime(1));
    let receipt = Content::Receipt(receipt.ok_or("each once")?);
    let receipt = w.mesh.forge_content(a, w.project, &receipt)?;
    w.mesh.deliver(a, &receipt)?;
    w.mesh.relay(a, b, &receipt.header().chain(), None)?;
    let source = w.mesh.node(liar)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, source)?;
    let mut asked = BTreeSet::new();
    while let Some(ask) = node.ask(&mut walk, 1)? {
        let reply = match Ask::decode(&ask)? {
            Ask::Entries { .. } => page(Vec::new(), Vec::new(), false),
            Ask::Named { runs, .. } => {
                assert_eq!(runs.len(), 1);
                asked.extend(runs.into_iter().map(|(chain, _)| chain));
                Reply::Named {
                    entries: Vec::new(),
                    by: Vec::new(),
                    outside: Vec::new(),
                    labels: Vec::new(),
                    done: u64::MAX,
                }
            }
        };
        node.take_reply(&mut walk, &reply.encode())?;
    }
    assert_eq!(asked, chains);
    Ok(())
}
