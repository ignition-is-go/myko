//! What a walk tells the other side. An ask for a root names nothing of what
//! the asker holds under another one, and no lie of a source changes that. An
//! answer tells as little of what the source holds there.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use std::collections::BTreeSet;

use myko_entry::{
    ActsBy, Ask, ChainHead, ChainId, Content, Delivery, Entry, EntryId, ListVersion, Part, Receipt,
    Reply, Root, Sequence, Subject, WallTime,
};
use myko_node::End;
use myko_proof_slice::{Outcome, Who, World, head_of, note, relaxed};
use writers::{Writer, guest};

const ROOM: usize = 16_384;

/// A root of the same owner beside the project, with a few entries that `by`
/// signs there and each of `to` holds.
fn elsewhere(w: &mut World, by: Who, to: &[Who], count: usize) -> Outcome<(Root, Vec<Entry>)> {
    let (thing, founding) = w.mesh.found_thing(by, w.owner, &note())?;
    let root = Root::Thing(thing);
    let mut all = vec![founding];
    for _ in 0..count {
        all.push(w.mesh.write(by, root, "secret", "title", b"one")?);
    }
    for who in to {
        w.mesh.node_mut(*who)?.want(root, [Part::All])?;
        for entry in &all {
            w.mesh.deliver(*who, entry)?;
        }
    }
    Ok((root, all))
}

const fn page(entries: Vec<Vec<u8>>, heads: Vec<ChainHead>, more: bool) -> Reply {
    Reply::Entries {
        entries,
        walked: Vec::new(),
        heads,
        more,
    }
}

/// Every chain and entry that an ask names. Where it goes on can be a chain that
/// the source itself gave.
fn names(ask: &Ask) -> (BTreeSet<ChainId>, BTreeSet<EntryId>) {
    match ask {
        Ask::Entries {
            after, until, tips, ..
        } => (
            tips.iter()
                .map(|(chain, _)| *chain)
                .chain(*after)
                .chain(*until)
                .collect(),
            tips.iter().map(|(_, id)| *id).collect(),
        ),
        Ask::Named {
            runs, lacks, rests, ..
        } => (
            runs.iter().map(|(chain, _)| *chain).collect(),
            lacks.iter().chain(rests).copied().collect(),
        ),
    }
}

/// Answers each ask of one walk of `to` from `from` with the next of `pages`,
/// and then with nothing. Gives back the asks.
fn asks(w: &mut World, from: Who, to: Who, pages: &[Reply]) -> Outcome<Vec<Ask>> {
    let source = w.mesh.node(from)?.key();
    let root = w.project;
    let node = w.mesh.node_mut(to)?;
    let mut walk = node.walk(root, source)?;
    let mut pages = pages.iter().cloned();
    let mut all = Vec::new();
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        let ask = Ask::decode(&ask)?;
        let reply = match &ask {
            Ask::Entries { .. } => pages
                .next()
                .unwrap_or_else(|| page(Vec::new(), Vec::new(), false)),
            Ask::Named { .. } => Reply::Named {
                entries: Vec::new(),
                by: Vec::new(),
                outside: Vec::new(),
                labels: Vec::new(),
                done: u64::MAX,
            },
        };
        all.push(ask);
        node.take_reply(&mut walk, &reply.encode())?;
    }
    Ok(all)
}

/// The asker, and one with the same key that holds the same but for the other
/// root.
fn twins(w: &mut World, asker: Who, by: Who) -> Outcome<(Who, Vec<Entry>)> {
    let disk = w.mesh.snapshot(asker)?;
    let twin = w.mesh.blank_twin(asker)?;
    w.mesh.roll_back(twin, disk)?;
    let (_, all) = elsewhere(w, by, &[asker], 4)?;
    Ok((twin, all))
}

/// A source gives one header of another root that the asker holds. The next
/// asks for this root do not say how much the asker holds there.
#[test]
fn an_ask_names_no_chain_of_another_root() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let liar = guest(&mut w, a, "liar")?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let (_, all) = elsewhere(&mut w, a, &[b], 4)?;
    let secret = all.first().ok_or("a founding")?.header().chain();
    for given in &all {
        let header = Delivery::Withheld(given.header().clone()).encode();
        let pages = [true, true, false].map(|more| page(vec![header.clone()], Vec::new(), more));
        for mut ask in asks(&mut w, liar, b, &pages)? {
            if let Ask::Entries { after, .. } = &mut ask {
                after.take_if(|after| *after == secret);
            }
            assert!(!names(&ask).0.contains(&secret), "{ask:?}");
        }
    }
    Ok(())
}

/// An honest source gives the founding of the owner with that of the root. The
/// asker holds more of the owner's own root, and does not say so.
#[test]
fn the_founding_of_the_owner_has_nothing_of_its_root_named() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let owners = Root::Principal(w.owner);
    let blank = w.mesh.blank_twin(b)?;
    for value in [b"one", b"two"] {
        w.mesh.write(a, w.project, "a", "title", value)?;
    }
    w.mesh.node_mut(blank)?.want(owners, [Part::All])?;
    w.mesh.node_mut(blank)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, blank, owners)?;
    let secret = w.foundings.first().ok_or("the owner")?.header().chain();
    let held = w.mesh.node(blank)?.journal();
    assert!(held.records().any(|one| one.header().chain() == secret));
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(blank)?.walk(w.project, source)?;
    let mut chains = BTreeSet::new();
    let mesh = &mut w.mesh;
    while mesh
        .step(&mut walk, a, blank, 1, |ask| chains.extend(names(ask).0))?
        .is_some()
    {}
    assert!(!chains.is_empty());
    assert!(!chains.contains(&secret));
    Ok(())
}

/// Whatever a source gives and names of another root, an asker that holds it
/// asks the same as one that does not.
#[test]
fn what_is_held_of_another_root_changes_no_ask() -> Outcome {
    for lie in 0..6 {
        let (mut w, [a, b]) = World::pair()?;
        let liar = guest(&mut w, a, "liar")?;
        let mut writer = Writer::new(&mut w, a, 1)?;
        for _ in 0..3 {
            writer.write(&mut w, &[a], "a")?;
        }
        w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
        w.mesh.walk(a, b, w.project)?;
        let (twin, all) = twins(&mut w, b, a)?;
        let last = head_of(all.last().ok_or("a last one")?)?;
        let listed = head_of(writer.last.as_ref().ok_or("written")?)?;
        let whole = |entry: &Entry| Delivery::Full(entry.clone()).encode();
        let first = whole(all.first().ok_or("a founding")?);
        let later = whole(all.last().ok_or("a last one")?);
        // An entry of another root as a head of a chain that was listed.
        let moved = ChainHead {
            entry: last.entry,
            ..listed
        };
        let pages = match lie {
            0 => vec![page(vec![first], Vec::new(), true)],
            1 => vec![page(vec![later.clone()], Vec::new(), true)],
            2 => vec![page(vec![later], Vec::new(), false)],
            3 => vec![page(Vec::new(), vec![moved], false)],
            4 => vec![page(Vec::new(), vec![last], false)],
            _ => vec![page(
                vec![whole(writer.last.as_ref().ok_or("one")?)],
                vec![moved],
                true,
            )],
        };
        let (one, other) = (
            asks(&mut w, liar, b, &pages)?,
            asks(&mut w, liar, twin, &pages)?,
        );
        assert_eq!(one, other, "lie {lie}");
        // The place of a walk says it as little.
        assert_eq!(
            asks(&mut w, a, b, &[])?,
            asks(&mut w, a, twin, &[])?,
            "lie {lie}"
        );
    }
    Ok(())
}

/// A receipt under this root names an entry of a chain, and a removal, of
/// another one. How far the asker is there shows in no ask.
#[test]
fn a_receipt_that_names_another_root_brings_out_nothing_of_it() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let liar = guest(&mut w, a, "liar")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let (twin, all) = twins(&mut w, b, a)?;
    let last = head_of(all.last().ok_or("a last one")?)?;
    for further in [0, 3] {
        let head = ChainHead {
            number: Sequence::new(last.number.get() + further).ok_or("a number")?,
            ..last
        };
        let signer = w.mesh.node(a)?.id();
        let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, vec![head], WallTime(1));
        let receipt = receipt.ok_or("one head")?.naming(vec![last.entry]);
        let receipt = w
            .mesh
            .forge_content(a, w.project, &Content::Receipt(receipt))?;
        for who in [a, b, twin] {
            w.mesh.deliver(who, &receipt)?;
        }
        let (one, other) = (asks(&mut w, liar, b, &[])?, asks(&mut w, liar, twin, &[])?);
        assert_eq!(one, other, "{further}");
    }
    Ok(())
}

/// One source gives headers of signers that may not write, and the asker keeps
/// a note of each such chain. No other source is told of them.
#[test]
fn a_chain_that_was_left_out_is_named_to_nobody() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let liar = guest(&mut w, a, "liar")?;
    for number in 0..6 {
        Writer::new(&mut w, a, number)?.write(&mut w, &[a], "a")?;
    }
    let mut headers = Vec::new();
    for number in 0..12 {
        let reader = guest(&mut w, a, &format!("reader {number}"))?;
        let mut change = w
            .mesh
            .change(reader, w.owner, relaxed("a", "title", b"mine")?)?;
        change.by = ActsBy::Statement(EntryId::LEAST);
        let content = Content::Change(Box::new(change));
        let entry = w.mesh.forge_content(reader, w.project, &content)?;
        headers.push(Delivery::Withheld(entry.header().clone()).encode());
    }
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    asks(&mut w, liar, b, &[page(headers, Vec::new(), false)])?;
    let left_out = w.mesh.node(b)?.list(w.project, &Part::All)?.left_out;
    assert_eq!(left_out.len(), 12);
    let source = w.mesh.node(a)?.key();
    for room in [1, 300, 700] {
        let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
        let mesh = &mut w.mesh;
        let mut check = |ask: &mut Ask| {
            let named = names(ask).0;
            assert!(
                left_out.iter().all(|chain| !named.contains(chain)),
                "{ask:?}"
            );
        };
        while mesh.step(&mut walk, a, b, room, &mut check)?.is_some() {}
        assert_eq!(walk.end(), Some(End::Through));
    }
    Ok(())
}

/// An asker names what it knows of another root in every place that an ask has.
/// A source that holds that root answers as one that does not, also when a
/// receipt under this root names it.
#[test]
fn what_a_source_holds_of_another_root_changes_no_answer() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let narrow = w.mesh.start("narrow")?;
    w.join(narrow)?;
    w.mesh.grant(a, w.project, narrow, "a")?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.write(a, w.project, "b", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let (twin, all) = twins(&mut w, b, a)?;
    let last = head_of(all.last().ok_or("a last one")?)?;
    let ids: Vec<_> = all.iter().map(|entry| entry.header().id()).collect();
    let signer = w.mesh.node(a)?.id();
    let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, vec![last], WallTime(1));
    let receipt = receipt.ok_or("one head")?.naming(vec![last.entry]);
    let receipt = w
        .mesh
        .forge_content(a, w.project, &Content::Receipt(receipt))?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    let places = [
        (last.chain, Sequence::FIRST),
        (
            ChainId::of(&w.mesh.node(a)?.key(), &w.project),
            Sequence::FIRST,
        ),
    ];
    for is_named in [false, true] {
        if is_named {
            w.mesh.deliver(b, &receipt)?;
            w.mesh.deliver(twin, &receipt)?;
        }
        for (asker, part) in [(a, Part::All), (narrow, one.clone())] {
            let parts = vec![Part::Evidence, Part::Mine, part];
            let mut asks = Vec::new();
            for bare in [false, true] {
                asks.push(Ask::Entries {
                    root: w.project,
                    bare,
                    after: None,
                    until: None,
                    tips: ids.iter().map(|id| (last.chain, *id)).collect(),
                    parts: parts.clone(),
                });
            }
            for (chain, from) in places {
                let far = Sequence::new(9).ok_or("a number")?;
                asks.push(Ask::Named {
                    root: w.project,
                    parts: parts.clone(),
                    places: true,
                    runs: vec![(chain, vec![(from, far)])],
                    lacks: ids.clone(),
                    rests: ids.clone(),
                });
            }
            let key = w.mesh.node(asker)?.key();
            for ask in asks {
                let ask = ask.encode();
                let here = w.mesh.node_mut(b)?.serve(&key, &ask, ROOM)?;
                let there = w.mesh.node_mut(twin)?.serve(&key, &ask, ROOM)?;
                assert_ne!(Reply::decode(&here)?, Reply::Nothing);
                assert_eq!(here, there, "{:?}", Ask::decode(&ask)?);
            }
        }
    }
    Ok(())
}

/// The first walk from a source goes on where one from a node of the owner was.
/// When that is a chain that the asker keeps nothing of, the new source is told
/// of the one before it that the asker holds.
#[test]
fn a_place_that_is_borrowed_names_a_chain_that_is_held() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let other = guest(&mut w, a, "other")?;
    for number in 0..4 {
        Writer::new(&mut w, a, number)?.write(&mut w, &[a], "a")?;
    }
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let journal = w.mesh.node(b)?.journal();
    let held: BTreeSet<_> = journal
        .records()
        .map(|record| record.header().chain())
        .collect();
    let least = *held.first().ok_or("a chain")?;
    // One that comes after a chain that is held.
    let given = loop {
        let (_, all) = elsewhere(&mut w, a, &[], 0)?;
        let founding = all.into_iter().next().ok_or("a founding")?;
        if founding.header().chain() > least {
            break founding;
        }
    };
    let owners = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(b)?.walk(w.project, owners)?;
    let node = w.mesh.node_mut(b)?;
    // The second time the walk goes past it.
    for _ in 0..2 {
        assert!(node.ask(&mut walk, ROOM)?.is_some());
        let entries = vec![Delivery::Full(given.clone()).encode()];
        node.take_reply(&mut walk, &page(entries, Vec::new(), true).encode())?;
    }
    let asks = asks(&mut w, other, b, &[])?;
    let Some(Ask::Entries { after, .. }) = asks.first() else {
        return Err("a first ask".into());
    };
    assert!(
        after.is_some_and(|after| held.contains(&after)),
        "{after:?}"
    );
    Ok(())
}
