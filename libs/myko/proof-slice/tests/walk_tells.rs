//! What a walk tells the other side. An ask for a root names nothing of what
//! the asker holds under another one, and no lie of a source changes that. An
//! answer tells as little of what the source holds there.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use std::collections::BTreeSet;

use myko_entry::{
    Access, ActsBy, Ask, ChainHead, ChainId, Content, Counts, Delivery, EntityRef, Entry, EntryId,
    FoundThing, Grant, Holder, Keypair, Lending, Link, ListVersion, NodeId, Opened, Opens, Part,
    Place, Placing, PrincipalId, Receipt, Removal, Removed, Reply, Root, Scope, Sequence,
    Signer as _, Statement, Subject, Through, WallTime,
};
use myko_node::{Awaiting, End, Gap, Limits, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Who, World, head_of, note, relaxed};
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
            1 => vec![page(vec![later], Vec::new(), true)],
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
        let check = |ask: &mut Ask| {
            let named = names(ask).0;
            assert!(
                left_out.iter().all(|chain| !named.contains(chain)),
                "{ask:?}"
            );
        };
        while mesh.step(&mut walk, a, b, room, check)?.is_some() {}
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

/// What an asker said in one walk, and how the walk ended.
#[derive(Debug, PartialEq, Eq)]
struct Talk {
    asks: Vec<Ask>,
    end: Option<End>,
}

const FEW: Limits = Limits {
    idle: 3,
    unproved: 3_000,
    reading: 8 << 20,
};

/// What a walk may cost, as [`Limits`] has it. With one byte to read each entry of
/// a reply is a piece of its own.
const COSTS: [(u64, usize, usize); 6] = [
    (0, 0, 8 << 20),
    (1, 0, 8 << 20),
    (0, 3_000, 8 << 20),
    (1, 3_000, 8 << 20),
    (3, 3_000, 8 << 20),
    (3, 3_000, 1),
];

/// One walk of `to` from `from`, which answers the ask with this count so.
fn talk(
    w: &mut World,
    who: [Who; 2],
    limits: Limits,
    answer: &dyn Fn(usize, &Ask) -> Reply,
) -> Outcome<Talk> {
    talk_of(w, w.project, who, limits, answer)
}

fn talk_of(
    w: &mut World,
    root: Root,
    [from, to]: [Who; 2],
    limits: Limits,
    answer: &dyn Fn(usize, &Ask) -> Reply,
) -> Outcome<Talk> {
    let source = w.mesh.node(from)?.key();
    let node = w.mesh.node_mut(to)?;
    let mut walk = node.walk_within(root, source, limits)?;
    let mut asks = Vec::new();
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        assert!(asks.len() < 500, "the walk does not end");
        // Each ask has one form, so two that are the same are so to the byte.
        let ask = Ask::decode(&ask)?;
        let reply = answer(asks.len(), &ask);
        asks.push(ask);
        node.take_reply(&mut walk, &reply.encode())?;
    }
    let end = walk.end();
    Ok(Talk { asks, end })
}

const fn nothing(done: u64) -> Reply {
    Reply::Named {
        entries: Vec::new(),
        by: Vec::new(),
        outside: Vec::new(),
        labels: Vec::new(),
        done,
    }
}

/// Has each of `to` hold a receipt under the project that names `head`, and
/// its entry as a removal.
fn name(w: &mut World, by: Who, to: &[Who], head: ChainHead) -> Outcome {
    let signer = w.mesh.node(by)?.id();
    let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, vec![head], WallTime(1));
    let receipt = receipt.ok_or("one head")?.naming(vec![head.entry]);
    let receipt = w
        .mesh
        .forge_content(by, w.project, &Content::Receipt(receipt))?;
    for who in to {
        assert_eq!(w.mesh.deliver(*who, &receipt)?, Verdict::Accepted);
    }
    Ok(())
}

/// As [`twins`]. The asker holds the changes under the other root as headers
/// alone unless `is_whole`.
fn twins_with(w: &mut World, asker: Who, by: Who, is_whole: bool) -> Outcome<(Who, Vec<Entry>)> {
    if is_whole {
        return twins(w, asker, by);
    }
    let disk = w.mesh.snapshot(asker)?;
    let twin = w.mesh.blank_twin(asker)?;
    w.mesh.roll_back(twin, disk)?;
    let (root, all) = elsewhere(w, by, &[], 4)?;
    w.mesh.node_mut(asker)?.want(root, [Part::All])?;
    for entry in &all {
        if entry.header().founds().is_some() {
            w.mesh.deliver(asker, entry)?;
        } else {
            w.mesh.deliver_header(asker, entry)?;
        }
    }
    Ok((twin, all))
}

/// A receipt under this root names a chain of another one, and a source marks
/// some of its numbers, as far apart as it likes. What the asker holds between
/// them there shows in no ask, no end and no gap.
#[test]
fn a_mark_brings_out_nothing_of_another_root() -> Outcome {
    let start = EntityRef {
        ty: note().plain(),
        id: "a".into(),
    };
    let ends: Counts = vec![(0, 0), (4, 4)];
    let placing = Placing {
        entity: EntityRef {
            id: "x".into(),
            ..start.clone()
        },
        into: Some(start.clone()),
        is_known: true,
    };
    for is_believed in [true, false] {
        for is_whole in [true, false] {
            for want in [Part::All, Part::Under(start.clone())] {
                for further in [0, 3] {
                    for lie in 0..6 {
                        let (mut w, [a, b]) = World::pair()?;
                        let liar = guest(&mut w, a, "liar")?;
                        let from = if is_believed { a } else { liar };
                        w.mesh.write(a, w.project, "a", "title", b"one")?;
                        w.mesh.node_mut(b)?.want(w.project, [want.clone()])?;
                        w.mesh.walk(a, b, w.project)?;
                        let (twin, all) = twins_with(&mut w, b, a, is_whole)?;
                        let last = head_of(all.last().ok_or("a last one")?)?;
                        let number = last.number.get() + further;
                        let named = ChainHead {
                            number: Sequence::new(number).ok_or("a number")?,
                            ..last
                        };
                        name(&mut w, a, &[a, b, twin], named)?;
                        let all: Counts = vec![(0, u64::MAX)];
                        let answer = |_: usize, ask: &Ask| {
                            if matches!(ask, Ask::Entries { .. }) {
                                return page(Vec::new(), Vec::new(), false);
                            }
                            let outside = |counts: &Counts| {
                                (0..4).map(|part| (part, counts.clone())).collect()
                            };
                            let (outside, labels, done) = match lie {
                                0 => (outside(&ends), Vec::new(), u64::MAX),
                                1 => (outside(&ends), Vec::new(), 1),
                                2 => (Vec::new(), vec![(None, ends.clone())], u64::MAX),
                                3 => (outside(&ends), vec![(None, ends.clone())], 1),
                                4 => (
                                    Vec::new(),
                                    vec![(Some(placing.clone()), all.clone())],
                                    u64::MAX,
                                ),
                                _ => (Vec::new(), Vec::new(), 1),
                            };
                            Reply::Named {
                                entries: Vec::new(),
                                by: vec![named],
                                outside,
                                labels,
                                done,
                            }
                        };
                        let what = format!(
                            "believed {is_believed}, whole {is_whole}, {want:?}, {further}, {lie}"
                        );
                        // What was noted of the first walk shows in the second.
                        for walk in 0..2 {
                            let one = talk(&mut w, [from, b], FEW, &answer)?;
                            let other = talk(&mut w, [from, twin], FEW, &answer)?;
                            assert_eq!(one, other, "{what}, walk {walk}");
                        }
                        let gaps = |who| -> Outcome<Vec<Gap>> {
                            Ok(w.mesh.node(who)?.gaps(&w.project, &want)?)
                        };
                        assert_eq!(gaps(b)?, gaps(twin)?, "{what}");
                    }
                }
            }
        }
    }
    Ok(())
}

/// A receipt names an entry that this node holds under another root. It lacks
/// that entry here, and says so.
#[test]
fn an_entry_of_another_root_fills_no_gap() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let (twin, all) = twins(&mut w, b, a)?;
    let last = head_of(all.last().ok_or("a last one")?)?;
    name(&mut w, a, &[a, b, twin], last)?;
    let gaps = w.mesh.node(b)?.gaps(&w.project, &Part::All)?;
    assert!(gaps.contains(&Gap::Behind(last)), "{gaps:?}");
    assert_eq!(gaps, w.mesh.node(twin)?.gaps(&w.project, &Part::All)?);
    Ok(())
}

/// A person that this root says nothing of, with their node and founding.
fn person(w: &mut World) -> Outcome<(Who, myko_entry::PrincipalId, Entry)> {
    let node = w.mesh.start("person")?;
    let (person, founding) = w.mesh.found_principal(node, &[(node, EVERY_ROLE)])?;
    Ok((node, person, founding))
}

/// A grant under another root waits for the founding of a person, or that root is
/// of a thing which the person owns. A source that gives the founding in a walk
/// of this root is not told so.
#[test]
fn a_founding_that_another_root_waits_for_is_not_taken() -> Outcome {
    for is_owner in [false, true] {
        founding_waits_elsewhere(is_owner)?;
    }
    Ok(())
}

fn founding_waits_elsewhere(is_owner: bool) -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let liar = guest(&mut w, a, "liar")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let (twin, all) = twins(&mut w, b, a)?;
    let other = named_root(&all)?;
    let (node, person, founding) = person(&mut w)?;
    if is_owner {
        let (thing, waits) = w.mesh.found_thing(node, person, &note())?;
        w.mesh.node_mut(b)?.want(Root::Thing(thing), [Part::All])?;
        assert!(matches!(
            w.mesh.deliver(b, &waits)?,
            Verdict::Pending(Awaiting::Founding(_))
        ));
    } else {
        let grant = w.mesh.grant_type(a, other, person, &note())?;
        assert_eq!(w.mesh.deliver(b, &grant)?, Verdict::Accepted);
    }
    let given = Delivery::Full(founding).encode();
    let answer = |_: usize, ask: &Ask| match ask {
        Ask::Entries { .. } => page(vec![given.clone()], Vec::new(), true),
        Ask::Named { .. } => nothing(u64::MAX),
    };
    for (idle, unproved, reading) in COSTS {
        let limits = Limits {
            idle,
            unproved,
            reading,
        };
        assert_eq!(
            talk(&mut w, [liar, b], limits, &answer)?,
            talk(&mut w, [liar, twin], limits, &answer)?,
        );
    }
    Ok(())
}

/// A change under this root names an entry of another one as the statement that
/// lets it be written. An asker that holds that entry asks for it all the same.
#[test]
fn a_statement_of_another_root_is_asked_for_as_one_that_is_not_held() -> Outcome {
    for is_statement in [false, true] {
        let (mut w, [a, b]) = World::pair()?;
        let liar = guest(&mut w, a, "liar")?;
        let person = w.mesh.start("writer")?;
        w.mesh.grant(a, w.project, person, "a")?;
        w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
        w.mesh.walk(a, b, w.project)?;
        let (twin, all) = twins(&mut w, b, a)?;
        let mut named = all.last().ok_or("a last one")?.clone();
        if is_statement {
            let other = named_root(&all)?;
            named = w.mesh.grant(a, other, person, "a")?;
            assert_eq!(w.mesh.deliver(b, &named)?, Verdict::Accepted);
        }
        let changes = [a, person].map(|by| {
            let mut change = w.mesh.change(by, w.owner, relaxed("a", "title", b"x")?)?;
            change.by = ActsBy::Statement(named.header().id());
            let content = Content::Change(Box::new(change));
            w.mesh.forge_at(by, first_of(&w, by)?, &content)
        });
        let mut given = Vec::new();
        for change in changes {
            given.push(Delivery::Full(change?).encode());
        }
        let answer = |count: usize, ask: &Ask| match ask {
            Ask::Entries { .. } => page(
                given.get(count).cloned().into_iter().collect(),
                Vec::new(),
                count < given.len(),
            ),
            Ask::Named { .. } => nothing(1),
        };
        for (idle, unproved, reading) in COSTS {
            let limits = Limits {
                idle,
                unproved,
                reading,
            };
            assert_eq!(
                talk(&mut w, [liar, b], limits, &answer)?,
                talk(&mut w, [liar, twin], limits, &answer)?,
                "{is_statement} {idle}"
            );
        }
    }
    Ok(())
}

/// Where an entry made in a browser names something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Names {
    Session,
    Grant,
    Page,
    Login,
    Keys,
}

/// The same for what was made in a browser. The person is signed in under the
/// owner, and both askers hold that. The entry names something of a third root
/// as its sign-in, its grant, or a part of its proof.
#[test]
fn a_browser_that_names_an_entry_of_another_root_learns_nothing_of_it() -> Outcome {
    let places = [
        Names::Session,
        Names::Grant,
        Names::Page,
        Names::Login,
        Names::Keys,
    ];
    for (at, is_statement) in places.into_iter().flat_map(|at| [(at, false), (at, true)]) {
        let (mut w, [a, b]) = World::pair()?;
        w.mesh.state_quietly();
        let liar = guest(&mut w, a, "liar")?;
        let person = w.mesh.start("writer")?;
        let session = w.mesh.session(a, w.owner, &[(w.project, note())])?;
        let proof = w.mesh.proof_with(a, &session, |_| String::new(), None)?;
        for root in [Root::Principal(w.owner), w.project] {
            w.mesh.node_mut(b)?.want(root, [Part::All])?;
            w.mesh.walk(a, b, root)?;
        }
        let (twin, all) = twins(&mut w, b, a)?;
        let named = if is_statement {
            let grant = w.mesh.grant(a, named_root(&all)?, person, "a")?;
            assert_eq!(w.mesh.deliver(b, &grant)?, Verdict::Accepted);
            grant.header().id()
        } else {
            all.last().ok_or("a last one")?.header().id()
        };
        let began = session.statement.header().id();
        let content = if matches!(at, Names::Session | Names::Grant) {
            let mut change = w.mesh.change(a, w.owner, relaxed("a", "title", b"x")?)?;
            change.writer = NodeId::of_first_key(&session.key);
            change.by = ActsBy::Session {
                session: if at == Names::Session { named } else { began },
                grant: (at == Names::Grant).then_some(named),
                proof: None,
            };
            Content::Change(Box::new(change))
        } else {
            let mut proof = proof;
            match at {
                Names::Page => proof.page = named,
                Names::Login => proof.login = named,
                _ => proof.keys = named,
            }
            Content::Through(Box::new(Through {
                session: began,
                proof: Some(Box::new(proof)),
                statement: Statement::Removal(
                    Removal::new(Removed::Statement(began), Vec::new()).ok_or("an end")?,
                ),
            }))
        };
        let given = w.mesh.forge_in_session(&session, w.project, &content)?;
        let given = Delivery::Full(given).encode();
        let answer = |count: usize, ask: &Ask| match ask {
            Ask::Entries { .. } => page(
                (count == 0).then(|| given.clone()).into_iter().collect(),
                Vec::new(),
                count == 0,
            ),
            Ask::Named { .. } => nothing(1),
        };
        for (idle, unproved, reading) in COSTS {
            let limits = Limits {
                idle,
                unproved,
                reading,
            };
            assert_eq!(
                talk(&mut w, [liar, b], limits, &answer)?,
                talk(&mut w, [liar, twin], limits, &answer)?,
                "{at:?} {is_statement} {idle} {unproved} {reading}"
            );
        }
    }
    Ok(())
}

fn named_root(all: &[Entry]) -> Outcome<Root> {
    let founding = all.first().ok_or("a founding")?;
    Ok(founding.header().founds().ok_or("a root")?)
}

/// The place after the last entry that `by` holds of its own chain under the
/// project.
fn first_of(w: &World, by: Who) -> Outcome<Place> {
    let key = w.mesh.key(by)?.public();
    let chain = ChainId::of(&key, &w.project);
    Ok(match w.mesh.node(by)?.head(&chain)? {
        myko_node::HeadReading::Current(head) => {
            Place::Next(Link::after(&head).ok_or("the chain is full")?)
        }
        _ => Place::First {
            key,
            opens: Opens::Under(w.project),
        },
    })
}

/// An entry under this root says that it comes after one of another root. An
/// asker that holds that one takes it as one that does not.
#[test]
fn a_link_into_another_root_is_taken_as_one_to_nothing() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let liar = guest(&mut w, a, "liar")?;
    let writer = Writer::new(&mut w, a, 1)?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let (twin, all) = twins(&mut w, b, a)?;
    let last = head_of(all.last().ok_or("a last one")?)?;
    let mut given = Vec::new();
    for key in [&writer.key, &Keypair::from_seed(&[3; 32])] {
        let chain = ChainId::of(&key.public(), &w.project);
        let first = Place::First {
            key: key.public(),
            opens: Opens::Under(w.project),
        };
        let crossed = Place::Next(Link::after(&ChainHead { chain, ..last }).ok_or("a number")?);
        for place in [first, crossed] {
            let mut change = w.mesh.change(a, w.owner, relaxed("a", "title", b"x")?)?;
            change.by = ActsBy::Statement(writer.grant);
            let content = Content::Change(Box::new(change));
            let entry = w.mesh.forge_with_key(key, a, place, &content)?;
            given.push(Delivery::Full(entry).encode());
        }
    }
    let answer = |count: usize, ask: &Ask| match ask {
        Ask::Entries { .. } => page(
            given.get(count).cloned().into_iter().collect(),
            Vec::new(),
            true,
        ),
        Ask::Named { .. } => nothing(1),
    };
    for (idle, unproved, reading) in COSTS {
        let limits = Limits {
            idle,
            unproved,
            reading,
        };
        assert_eq!(
            talk(&mut w, [liar, b], limits, &answer)?,
            talk(&mut w, [liar, twin], limits, &answer)?,
            "{idle}"
        );
    }
    Ok(())
}

/// A sign-in that `a` stated under `root` and not under the owner, with `keys`.
fn sign_in_under(w: &mut World, a: Who, root: Root, keys: EntryId) -> Outcome<Entry> {
    let real = w.mesh.session(a, w.owner, &[(w.project, note())])?;
    let Opened::Content(Content::Statement(real)) = real.statement.open()? else {
        return Err("a statement".into());
    };
    let Statement::Session(mut signed_in) = *real else {
        return Err("a sign-in".into());
    };
    signed_in.keys = keys;
    let signed_in = Content::Statement(Box::new(Statement::Session(signed_in)));
    w.mesh.forge_content(a, root, &signed_in)
}

/// Asks two nodes with one key what each of `rests` rests on. They say the same.
fn answer_alike(w: &mut World, askers: [Who; 2], twins: [Who; 2], rests: &[EntryId]) -> Outcome {
    for asker in askers {
        let key = w.mesh.node(asker)?.key();
        for id in rests {
            let ask = Ask::Named {
                root: w.project,
                parts: vec![Part::Evidence, Part::Mine, Part::All, Part::Of(Scope::Root)],
                places: false,
                runs: Vec::new(),
                lacks: Vec::new(),
                rests: vec![*id],
            };
            let ask = ask.encode();
            let [here, there] = twins;
            let here = w.mesh.node_mut(here)?.serve(&key, &ask, ROOM)?;
            let there = w.mesh.node_mut(there)?.serve(&key, &ask, ROOM)?;
            assert_ne!(Reply::decode(&here)?, Reply::Nothing);
            assert_eq!(here, there);
        }
    }
    Ok(())
}

/// An entry under this root names a person or a statement, and nothing that
/// counts here does. A source that knows it by another root does not say so.
#[test]
fn a_source_does_not_tell_whom_it_knows_from_elsewhere() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let reader = guest(&mut w, a, "reader")?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let (_, person, founding) = person(&mut w)?;
    let mut change = w
        .mesh
        .change(reader, person, relaxed("a", "title", b"x")?)?;
    change.by = ActsBy::Grant {
        grant: EntryId::LEAST,
        list: ListVersion::FIRST,
    };
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(person),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    // An offer that the lender did not sign.
    let offer = Statement::Lending(Lending {
        lender: person,
        node: w.mesh.node(reader)?.id(),
        borrower: w.owner,
        not_before: None,
        not_after: None,
    });
    let (other, all) = elsewhere(&mut w, a, &[], 1)?;
    let stated = w.mesh.grant(a, other, reader, "a")?;
    w.mesh
        .node_mut(b)?
        .want(Root::Principal(person), [Part::All])?;
    let mut rests = Vec::new();
    for content in [
        Content::Change(Box::new(change.clone())),
        Content::Statement(Box::new(grant)),
    ] {
        let entry = w.mesh.forge_content(reader, w.project, &content)?;
        w.mesh.deliver(b, &entry)?;
        rests.push(entry.header().id());
    }
    change.by = ActsBy::Statement(stated.header().id());
    change.made_for = w.owner;
    let content = Content::Change(Box::new(change.clone()));
    let entry = w.mesh.forge_content(reader, w.project, &content)?;
    w.mesh.deliver(b, &entry)?;
    rests.push(entry.header().id());
    // A sign-in that is stated under the other root names a grant of this one
    // as its keys. Nobody who did not know that grant is given it.
    let known = w.mesh.grant(a, w.project, reader, "b")?.header().id();
    let signed_in = sign_in_under(&mut w, a, other, known)?;
    change.by = ActsBy::Session {
        session: signed_in.header().id(),
        grant: None,
        proof: None,
    };
    let entry = w.mesh.forge_content(
        reader,
        w.project,
        &Content::Change(Box::new(change.clone())),
    )?;
    w.mesh.deliver(b, &entry)?;
    rests.push(entry.header().id());
    // A source gives nothing for what is not in its chain, and that would hide
    // whatever this looks for.
    for id in &rests {
        let stands = w.mesh.node(b)?.standing_of(id)?;
        assert!(stands.is_some_and(|stands| stands.in_chain), "{id}");
    }
    // The node keeps no such offer, so what follows it waits.
    let offer = w
        .mesh
        .forge_content(reader, w.project, &Content::Statement(Box::new(offer)))?;
    w.mesh.deliver(b, &offer)?;
    rests.push(offer.header().id());
    change.by = ActsBy::Statement(offer.header().id());
    let content = Content::Change(Box::new(change));
    let entry = w.mesh.forge_content(reader, w.project, &content)?;
    w.mesh.deliver(b, &entry)?;
    rests.push(entry.header().id());
    w.mesh.walk(a, b, w.project)?;
    assert!(w.mesh.node(b)?.standing_of(&known)?.is_some());

    let disk = w.mesh.snapshot(b)?;
    let twin = w.mesh.blank_twin(b)?;
    w.mesh.roll_back(twin, disk)?;
    assert_eq!(w.mesh.deliver(b, &founding)?, Verdict::Accepted);
    w.mesh.node_mut(b)?.want(other, [Part::All])?;
    for entry in all.iter().chain([&stated]) {
        assert_eq!(w.mesh.deliver(b, entry)?, Verdict::Accepted);
    }
    w.mesh.deliver(b, &signed_in)?;
    assert!(
        w.mesh
            .node(b)?
            .standing_of(&signed_in.header().id())?
            .is_some()
    );
    answer_alike(&mut w, [reader, a], [b, twin], &rests)
}

/// A grant names a person, and their node writes under it. Who asks what the
/// write rests on is given the grant and the founding together.
#[test]
fn a_source_gives_the_founding_of_whom_a_grant_names_with_what_they_wrote() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let (writer, person, founding) = person(&mut w)?;
    assert_eq!(w.mesh.deliver(a, &founding)?, Verdict::Accepted);
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(person),
        access: Access::Write,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = w.mesh.node_mut(a)?.state(w.project, grant)?;
    let mut change = w
        .mesh
        .change(writer, person, relaxed("a", "title", b"x")?)?;
    change.by = ActsBy::Grant {
        grant: grant.header().id(),
        list: ListVersion::FIRST,
    };
    let change = Content::Change(Box::new(change));
    let written = w.mesh.forge_content(writer, w.project, &change)?;
    assert_eq!(w.mesh.deliver(a, &written)?, Verdict::Accepted);

    let key = w.mesh.node(b)?.key();
    let ask = Ask::Named {
        root: w.project,
        parts: vec![Part::All],
        places: false,
        runs: Vec::new(),
        lacks: Vec::new(),
        rests: vec![written.header().id()],
    };
    let reply = w.mesh.node_mut(a)?.serve(&key, &ask.encode(), ROOM)?;
    let Reply::Named { entries, .. } = Reply::decode(&reply)? else {
        return Err("an answer about what was named".into());
    };
    let given: BTreeSet<_> = entries.into_iter().collect();
    let rests = [grant, founding].map(|entry| Delivery::Full(entry).encode());
    assert_eq!(given, BTreeSet::from(rests));
    Ok(())
}

/// A node of the owner gives an entry that its signer did not sign, of a chain
/// that the asker holds nothing of. The walk goes past it. No other source is
/// told of that chain.
#[test]
fn a_place_that_is_borrowed_names_no_chain_without_an_entry() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let other = guest(&mut w, a, "other")?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let journal = w.mesh.node(b)?.journal();
    let held: BTreeSet<_> = journal
        .records()
        .map(|record| record.header().chain())
        .collect();
    let least = *held.first().ok_or("a chain")?;
    let key = (1..=255_u8)
        .map(|seed| Keypair::from_seed(&[seed; 32]).public())
        .find(|key| ChainId::of(key, &w.project) > least)
        .ok_or("a later chain")?;
    let chain = ChainId::of(&key, &w.project);
    let place = Place::First {
        key,
        opens: Opens::Under(w.project),
    };
    let change = w.mesh.change(a, w.owner, relaxed("a", "title", b"x")?)?;
    let content = Content::Change(Box::new(change));
    let wrong = Keypair::from_seed(&[0; 32]);
    let given = w.mesh.forge_with_key(&wrong, a, place, &content)?;
    let owners = w.mesh.node(a)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk(w.project, owners)?;
    let after = |ask: Option<&Ask>| match ask {
        Some(Ask::Entries { after, .. }) => *after,
        _ => None,
    };
    let page = page(vec![Delivery::Full(given).encode()], Vec::new(), true).encode();
    let mut asked = None;
    for _ in 0..4 {
        let ask = node.ask(&mut walk, ROOM)?.ok_or("the walk is over")?;
        asked = Some(Ask::decode(&ask)?);
        node.take_reply(&mut walk, &page)?;
    }
    // This source gave the chain, so it may be told of it.
    assert_eq!(after(asked.as_ref()), Some(chain));
    let told = after(asks(&mut w, other, b, &[])?.first());
    assert!(
        told.is_some_and(|told| told != chain && held.contains(&told)),
        "{told:?}"
    );
    Ok(())
}

/// What a stranger can sign that names a person.
const NAMING: [&str; 7] = [
    "a change by a grant that nobody holds",
    "a change by a grant to a node here",
    "a change by an entry that is no statement",
    "a founding of a thing in the middle of a chain",
    "a grant to the person",
    "an offer of the person's node",
    "an offer of the person's node and a change by it",
];

/// Each entry with a key of its own, which has no right anywhere.
fn naming(
    w: &World,
    by: Who,
    root: Root,
    what: usize,
    person: PrincipalId,
    grant: EntryId,
) -> Outcome<Vec<Entry>> {
    let sign = |seed: u8, content: &Content| {
        let key = Keypair::from_seed(&[seed; 32]);
        let place = Place::First {
            key: key.public(),
            opens: Opens::Under(root),
        };
        w.mesh.forge_with_key(&key, by, place, content)
    };
    let change = |made_for: PrincipalId, acts: ActsBy| -> Outcome<Content> {
        let mut change = w.mesh.change(by, w.owner, relaxed("a", "title", b"x")?)?;
        change.made_for = made_for;
        change.by = acts;
        Ok(Content::Change(Box::new(change)))
    };
    let by_grant = |grant: EntryId| {
        change(
            person,
            ActsBy::Grant {
                grant,
                list: ListVersion::FIRST,
            },
        )
    };
    let node = NodeId::of_first_key(&Keypair::from_seed(&[3; 32]).public());
    let offer = Content::Statement(Box::new(Statement::Lending(Lending {
        lender: person,
        node,
        borrower: w.owner,
        not_before: None,
        not_after: None,
    })));
    let founding = w.foundings.first().ok_or("the owner")?.header().id();
    Ok(match what {
        0 => vec![sign(3, &by_grant(EntryId::LEAST)?)?],
        1 => vec![sign(3, &by_grant(grant)?)?],
        2 => vec![sign(3, &by_grant(founding)?)?],
        3 => {
            let founding = FoundThing {
                owner: person,
                ty: note(),
            };
            vec![sign(3, &Content::FoundThing(founding))?]
        }
        4 => {
            let grant = Statement::Grant(Grant {
                holder: Holder::Principal(person),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: None,
            });
            vec![sign(3, &Content::Statement(Box::new(grant)))?]
        }
        5 => vec![sign(3, &offer)?],
        _ => {
            let offer = sign(3, &offer)?;
            let under = ActsBy::Statement(offer.header().id());
            vec![offer, sign(4, &change(w.owner, under)?)?]
        }
    })
}

/// A source with no right anywhere signs entries that name a person. Nothing
/// that counts under this root names that person. So an asker that knows the
/// person by another root, or was told to copy the person's root and has nothing
/// of it yet, says and ends the same as one that does not.
#[test]
fn a_stranger_that_names_a_person_is_not_told_whether_they_are_known() -> Outcome {
    let mut differ = Vec::new();
    for is_of_owner in [false, true] {
        for knows in ["their root", "a thing of theirs", "their root to come"] {
            for (what, name_of) in NAMING.iter().enumerate() {
                let (mut w, [a, b]) = World::pair()?;
                let root = if is_of_owner {
                    Root::Principal(w.owner)
                } else {
                    w.project
                };
                let liar = w.mesh.start("liar")?;
                w.join(liar)?;
                let helper = w.mesh.start("helper")?;
                let grant = w.mesh.grant(a, root, helper, "a")?.header().id();
                w.mesh.node_mut(b)?.want(root, [Part::All])?;
                w.mesh.walk(a, b, root)?;
                let disk = w.mesh.snapshot(b)?;
                let twin = w.mesh.blank_twin(b)?;
                w.mesh.roll_back(twin, disk)?;
                let (node, person, founding) = person(&mut w)?;
                let all = [Part::All];
                if knows == "a thing of theirs" {
                    let (thing, waits) = w.mesh.found_thing(node, person, &note())?;
                    w.mesh.node_mut(b)?.want(Root::Thing(thing), all)?;
                    w.mesh.deliver(b, &waits)?;
                } else {
                    w.mesh.node_mut(b)?.want(Root::Principal(person), all)?;
                }
                if knows != "their root to come" {
                    assert_eq!(w.mesh.deliver(b, &founding)?, Verdict::Accepted);
                }
                let given: Vec<_> = naming(&w, a, root, what, person, grant)?
                    .into_iter()
                    .map(|entry| Delivery::Full(entry).encode())
                    .collect();
                let answer = |count: usize, ask: &Ask| match ask {
                    Ask::Entries { .. } => page(
                        given.get(count).cloned().into_iter().collect(),
                        Vec::new(),
                        count < given.len(),
                    ),
                    Ask::Named { .. } => nothing(u64::MAX),
                };
                for limits in [FEW, Limits::default()] {
                    let one = talk_of(&mut w, root, [liar, b], limits, &answer)?;
                    let other = talk_of(&mut w, root, [liar, twin], limits, &answer)?;
                    if one != other {
                        differ.push(format!(
                            "{name_of}, of the owner's root {is_of_owner}, {knows}: \
                             {} and {} asks, {:?} and {:?}",
                            one.asks.len(),
                            other.asks.len(),
                            one.end,
                            other.end
                        ));
                    }
                }
            }
        }
    }
    assert!(differ.is_empty(), "{differ:#?}");
    Ok(())
}

/// A removal says that the last entry it leaves of a chain is one of another
/// root. An asker that holds that one judges the chain as one that does not.
#[test]
fn a_removal_that_leaves_an_entry_of_another_root_tells_nothing_of_it() -> Outcome {
    for further in [0, 3] {
        let (mut w, [a, b]) = World::pair()?;
        let liar = guest(&mut w, a, "liar")?;
        let mut writer = Writer::new(&mut w, a, 1)?;
        writer.write(&mut w, &[a], "a")?;
        w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
        w.mesh.walk(a, b, w.project)?;
        let (twin, all) = twins(&mut w, b, a)?;
        let last = head_of(all.last().ok_or("a last one")?)?;
        let left = ChainHead {
            chain: ChainId::of(&writer.key.public(), &w.project),
            number: Sequence::new(2 + further).ok_or("a number")?,
            entry: last.entry,
        };
        let removal = Removal::new(Removed::Statement(writer.grant), vec![left]);
        let removal = Statement::Removal(removal.ok_or("one head")?);
        let place = first_of(&w, a)?;
        let content = Content::Statement(Box::new(removal));
        let removal = w.mesh.forge_at(a, place, &content)?;
        let before = writer.last.clone().ok_or("the first")?;
        writer.write(&mut w, &[a], "a")?;
        let later = writer.last.clone().ok_or("the second")?;
        for who in [b, twin] {
            assert_eq!(w.mesh.deliver(who, &removal)?, Verdict::Accepted);
        }
        for entry in [&before, &later] {
            let id = entry.header().id();
            assert_eq!(
                w.mesh.node(b)?.standing_of(&id)?,
                w.mesh.node(twin)?.standing_of(&id)?,
                "{further}"
            );
        }
        let given = Delivery::Full(later.clone()).encode();
        let answer = |count: usize, ask: &Ask| match ask {
            Ask::Entries { .. } if count == 0 => page(vec![given.clone()], Vec::new(), true),
            Ask::Entries { .. } => page(Vec::new(), Vec::new(), false),
            Ask::Named { .. } => nothing(1),
        };
        for limits in [FEW, Limits::default()] {
            assert_eq!(
                talk(&mut w, [liar, b], limits, &answer)?,
                talk(&mut w, [liar, twin], limits, &answer)?,
                "{further}"
            );
        }
        for entry in [&before, &later] {
            let id = entry.header().id();
            assert_eq!(
                w.mesh.node(b)?.standing_of(&id)?,
                w.mesh.node(twin)?.standing_of(&id)?,
                "{further}"
            );
        }
    }
    Ok(())
}

/// A grant that no node of the owner signed names a person, and a node of that
/// person asks. A source that knows whose node it is by another root answers as
/// one that does not.
#[test]
fn a_grant_that_does_not_count_tells_no_node_that_its_person_is_known() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let stranger = guest(&mut w, a, "forger")?;
    let (node, person, founding) = person(&mut w)?;
    // The person's node may read by a grant to the node.
    w.join(node)?;
    w.mesh.grant(a, w.project, node, "a")?;
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, b, w.project)?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Principal(person),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let content = Content::Statement(Box::new(grant));
    let forged = w.mesh.forge_content(stranger, w.project, &content)?;
    w.mesh.deliver(b, &forged)?;
    let disk = w.mesh.snapshot(b)?;
    let twin = w.mesh.blank_twin(b)?;
    w.mesh.roll_back(twin, disk)?;
    w.mesh
        .node_mut(b)?
        .want(Root::Principal(person), [Part::All])?;
    assert_eq!(w.mesh.deliver(b, &founding)?, Verdict::Accepted);
    let head = head_of(&forged)?;
    let key = w.mesh.node(node)?.key();
    let parts = vec![Part::Evidence, Part::Mine];
    for ask in [
        Ask::Entries {
            root: w.project,
            bare: false,
            after: None,
            until: None,
            tips: Vec::new(),
            parts: parts.clone(),
        },
        Ask::Named {
            root: w.project,
            parts,
            places: false,
            runs: vec![(head.chain, vec![(Sequence::FIRST, Sequence::FIRST)])],
            lacks: vec![head.entry],
            rests: vec![head.entry],
        },
    ] {
        let ask = ask.encode();
        let here = w.mesh.node_mut(b)?.serve(&key, &ask, ROOM)?;
        let there = w.mesh.node_mut(twin)?.serve(&key, &ask, ROOM)?;
        assert_ne!(Reply::decode(&here)?, Reply::Nothing);
        assert_eq!(Reply::decode(&here)?, Reply::decode(&there)?);
    }
    Ok(())
}

/// A removal of a voter comes after an entry of another root, or removes one.
/// What a write that rests on a statement lacks is the same whether that entry
/// is held.
#[test]
fn what_an_answer_lacks_does_not_follow_another_root() -> Outcome {
    for is_after in [false, true] {
        let (mut w, [a, b]) = World::pair()?;
        let (node, lender, founding) = person(&mut w)?;
        w.join(node)?;
        let offer = w.mesh.lend(node, w.owner)?;
        let _ = (lender, &founding);
        for who in [a, b] {
            w.mesh.deliver(who, &founding)?;
            assert_eq!(w.mesh.deliver(who, &offer)?, Verdict::Accepted);
        }
        let owners = Root::Principal(w.owner);
        let half = w.mesh.accept_lending(a, &offer)?;
        w.mesh.deliver(node, &half)?;
        w.mesh.deliver(b, &half)?;
        let draft = relaxed("a", "title", b"one")?;
        let write = w.mesh.write_under(node, &offer, owners, &draft)?;
        assert_eq!(w.mesh.deliver(b, &write)?, Verdict::Accepted);
        let (twin, all) = twins(&mut w, b, a)?;
        let last = head_of(all.last().ok_or("a last one")?)?;
        let chain = ChainId::of(&w.mesh.node(a)?.key(), &owners);
        let place = if is_after {
            ChainHead { chain, ..last }
        } else {
            head_of(&half)?
        };
        let removed = if is_after {
            half.header().id()
        } else {
            last.entry
        };
        let removal = Removal::new(Removed::Statement(removed), Vec::new());
        let removal = Statement::Removal(removal.ok_or("no head")?);
        let place = Place::Next(Link::after(&place).ok_or("a number")?);
        let content = Content::Statement(Box::new(removal));
        let removal = w.mesh.forge_at(a, place, &content)?;
        let mut stands = Vec::new();
        for who in [b, twin] {
            w.mesh.deliver(who, &removal)?;
            stands.push(w.mesh.node(who)?.standing_of(&write.header().id())?);
        }
        assert_eq!(stands.first(), stands.last(), "{is_after}");
        let lacks = stands.pop().flatten().and_then(|stands| stands.lacks);
        assert_eq!(lacks, Some(last.entry), "{is_after}");
    }
    Ok(())
}

/// An offer to lend, by a voter of the lender or by another writer, and an entry
/// that rests on it. An asker holds the lender's founding by another root and its
/// twin does not. The offer of a voter names the lender under this root, so what
/// rests on it may tell the two apart. That of anybody else does not.
#[test]
#[allow(clippy::too_many_lines)]
fn what_rests_on_an_offer_tells_of_a_lender_that_signed_it_alone() -> Outcome {
    let mut differ = Vec::new();
    for is_theirs in [true, false] {
        for by_owner in [true, false] {
            for what in ["nothing", "a change", "a removal", "a removal by another"] {
                let (mut w, [a, b]) = World::pair()?;
                let root = Root::Principal(w.owner);
                let (node, lender, founding) = person(&mut w)?;
                w.join(node)?;
                let writer = Writer::new(&mut w, a, 41)?;
                let grant = Statement::Grant(Grant {
                    holder: Holder::Node(NodeId::of_first_key(&writer.key.public())),
                    access: Access::Write,
                    scope: Scope::Root,
                    not_before: None,
                    not_after: None,
                });
                w.mesh.node_mut(a)?.state(root, grant)?;
                w.mesh.grant(a, root, node, "a")?;
                let first = |key: &Keypair| Place::First {
                    key: key.public(),
                    opens: Opens::Under(root),
                };
                let offer = if is_theirs {
                    w.mesh.lend(node, w.owner)?
                } else {
                    let lending = Statement::Lending(Lending {
                        lender,
                        node: w.mesh.node(node)?.id(),
                        borrower: w.owner,
                        not_before: None,
                        not_after: None,
                    });
                    let lending = Content::Statement(Box::new(lending));
                    w.mesh
                        .forge_with_key(&writer.key, a, first(&writer.key), &lending)?
                };
                let offered = offer.header().id();
                w.mesh.node_mut(b)?.want(root, [Part::All])?;
                if is_theirs {
                    // A node of the owner was invited, and gives it to the asker.
                    let node = w.mesh.node_mut(a)?;
                    node.want(root, [Part::All])?;
                    node.want(Root::Principal(lender), [Part::All])?;
                    w.mesh.deliver(a, &founding)?;
                    assert_eq!(w.mesh.deliver(a, &offer)?, Verdict::Accepted);
                }
                w.mesh.walk(a, b, root)?;
                let disk = w.mesh.snapshot(b)?;
                let twin = w.mesh.blank_twin(b)?;
                w.mesh.roll_back(twin, disk)?;
                let (thing, waits) = w.mesh.found_thing(node, lender, &note())?;
                w.mesh.node_mut(b)?.want(Root::Thing(thing), [Part::All])?;
                w.mesh.deliver(b, &waits)?;
                assert_eq!(w.mesh.deliver(b, &founding)?, Verdict::Accepted);

                let other = Keypair::from_seed(&[42; 32]);
                let removal = Removal::new(Removed::Statement(offered), Vec::new());
                let removal = Statement::Removal(removal.ok_or("a removal")?);
                let removal = Content::Statement(Box::new(removal));
                let mut change = w.mesh.change(a, w.owner, relaxed("a", "title", b"x")?)?;
                change.writer = NodeId::of_first_key(&writer.key.public());
                change.by = ActsBy::Statement(offered);
                let change = Content::Change(Box::new(change));
                let next = Place::Next(Link::after(&head_of(&offer)?).ok_or("a number")?);
                let mut given = vec![offer.clone()];
                given.extend(match (what, is_theirs) {
                    ("nothing", _) => None,
                    ("a change", true) => {
                        Some(
                            w.mesh
                                .forge_with_key(&writer.key, a, first(&writer.key), &change)?,
                        )
                    }
                    ("a change", false) => {
                        Some(w.mesh.forge_with_key(&writer.key, a, next, &change)?)
                    }
                    ("a removal", true) => {
                        Some(
                            w.mesh
                                .forge_with_key(&writer.key, a, first(&writer.key), &removal)?,
                        )
                    }
                    ("a removal", false) => {
                        Some(w.mesh.forge_with_key(&writer.key, a, next, &removal)?)
                    }
                    _ => Some(w.mesh.forge_with_key(&other, a, first(&other), &removal)?),
                });
                let given: Vec<_> = given
                    .into_iter()
                    .map(|entry| Delivery::Full(entry).encode())
                    .collect();
                let answer = |count: usize, ask: &Ask| match ask {
                    Ask::Entries { .. } => page(
                        given.get(count).cloned().into_iter().collect(),
                        Vec::new(),
                        count < given.len(),
                    ),
                    Ask::Named { .. } => nothing(u64::MAX),
                };
                let source = if by_owner { a } else { w.mesh.start("liar")? };
                for limits in [FEW, Limits::default()] {
                    let one = talk_of(&mut w, root, [source, b], limits, &answer)?;
                    let two = talk_of(&mut w, root, [source, twin], limits, &answer)?;
                    if one != two {
                        differ.push((is_theirs, what, by_owner));
                    }
                }
            }
        }
    }
    assert!(
        differ.iter().all(|(is_theirs, ..)| *is_theirs),
        "{differ:?}"
    );
    // What the docs say is accepted.
    assert!(!differ.is_empty());
    Ok(())
}

/// A node of the owner copies the root of a lender and holds its offer. Another
/// one that does not is given the offer. It asks nothing about the lender, and
/// the offer is no gap, since it lets nobody act. Once the owner accepted it, the
/// other node asks who the lender is.
#[test]
fn an_offer_is_asked_about_once_the_owner_accepted_it() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let owners = Root::Principal(w.owner);
    let (node, lender, founding) = person(&mut w)?;
    w.join(node)?;
    // A grant names the lender's node, so its chain is given to whoever asks.
    w.mesh.grant(a, owners, node, "a")?;
    let offer = w.mesh.lend(node, w.owner)?;
    for who in [a, b] {
        w.mesh.node_mut(who)?.want(owners, [Part::All])?;
    }
    w.mesh
        .node_mut(a)?
        .want(Root::Principal(lender), [Part::All])?;
    w.mesh.deliver(a, &founding)?;
    assert_eq!(w.mesh.deliver(a, &offer)?, Verdict::Accepted);
    let source = w.mesh.node(a)?.key();
    let offered = offer.header().id();
    for is_accepted in [false, true] {
        if is_accepted {
            w.mesh.accept_lending(a, &offer)?;
        }
        let mut walk = w.mesh.node(b)?.walk(owners, source)?;
        let mut is_asked = false;
        let look = |ask: &mut Ask| {
            is_asked |= matches!(ask, Ask::Named { rests, .. } if rests.contains(&offered));
        };
        let (mesh, mut look) = (&mut w.mesh, look);
        while mesh.step(&mut walk, a, b, ROOM, &mut look)?.is_some() {}
        assert_eq!(walk.end(), Some(End::Through));
        let node = w.mesh.node(b)?;
        assert_eq!(node.missing(&owners)?, [], "{is_accepted}");
        let verdict = node.verdict_of(&offered)?;
        assert!(verdict.is_some(), "the offer is not given");
        assert_eq!(is_asked, is_accepted);
        assert_eq!(verdict == Some(Verdict::Accepted), is_accepted);
    }
    Ok(())
}
