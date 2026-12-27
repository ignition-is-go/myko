//! Numbers that somebody only wrote. A receipt can name any number of a chain
//! that this node holds nothing of, and a source can go there as slowly as it
//! likes. Whatever it says on the way, how long the walk is does not follow
//! that number. What an honest source says on the way is not lost.

#![allow(clippy::panic_in_result_fn, clippy::arithmetic_side_effects)]

mod writers;

use std::collections::BTreeSet;

use myko_entry::{
    ActsBy, Ask, ChainHead, ChainId, Content, Delivery, EntityRef, Entry, EntryId, Keypair, Link,
    ListVersion, NodeId, Opens, Part, Place, Placing, Receipt, Reply, Sequence, Signer as _,
    Subject, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{End, Gap, Learned, Limits};
use myko_proof_slice::{Outcome, Who, World, head_of, note, relaxed};
use writers::{Writer, guest};

const ROOM: usize = 16_384;

const FEW: Limits = Limits {
    idle: 20,
    unproved: 3_000,
    reading: 8 << 20,
};

/// The bytes of all notes that `who` keeps.
fn noted(w: &World, who: Who) -> Outcome<usize> {
    let notes = w.mesh.node(who)?.journal().notes()?;
    Ok(notes
        .iter()
        .map(|note| note.name.len() + note.value.len())
        .sum())
}

/// What a source says of the entries it was asked about, by how many replies
/// it gave before.
type Said = fn(u64) -> (Vec<(u64, u64)>, Kind, u64);

#[derive(Clone, Copy)]
enum Kind {
    /// These entries are outside each part.
    Outside,
    /// They are outside one part, another one with each reply.
    InTurn,
    /// They change no entity.
    Nothing,
    /// They change one, another one with each reply.
    Something,
    /// All of that.
    All,
}

/// Replies that get through a run of numbers, each as little further as can be.
const SLOW: [(&str, Said); 9] = [
    ("nothing", |_| (Vec::new(), Kind::Outside, 1)),
    ("one is outside", |_| (vec![(0, 0)], Kind::Outside, 1)),
    ("outside of parts in turn", |_| {
        (vec![(0, 0)], Kind::InTurn, 1)
    }),
    ("one changes nothing", |_| (vec![(0, 0)], Kind::Nothing, 1)),
    ("one changes something", |_| {
        (vec![(0, 0)], Kind::Something, 1)
    }),
    ("every other one", |_| (vec![(1, 1)], Kind::All, 2)),
    ("one far ahead", |before| {
        let at = 5_000 - 2 * before;
        (vec![(at, at)], Kind::All, 1)
    }),
    ("more each time", |before| {
        (vec![(0, 3 * before)], Kind::All, 1)
    }),
    ("a thousand", |_| (vec![(0, 999)], Kind::All, 1_000)),
];

/// The end of a chain that nobody holds. `a` names it in a receipt and gives that
/// to `b`.
fn far_receipt(w: &mut World, a: Who, b: Who, number: u64) -> Outcome<ChainHead> {
    let far = ChainHead {
        chain: ChainId::of(&Keypair::from_seed(&[5; 32]).public(), &w.project),
        number: Sequence::new(number).ok_or("a number")?,
        entry: EntryId::LEAST,
    };
    let signer = w.mesh.node(a)?.id();
    let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, vec![far], WallTime(1));
    let receipt = Content::Receipt(receipt.ok_or("one head")?);
    let receipt = w.mesh.forge_content(a, w.project, &receipt)?;
    w.mesh.deliver(a, &receipt)?;
    w.mesh.relay(a, b, &receipt.header().chain(), None)?;
    Ok(far)
}

/// The replies that one walk takes from a source which goes that slowly through
/// `number` entries that a receipt names, with its end and the notes it left.
fn go_slowly(number: u64, is_believed: bool, said: Said) -> Outcome<(u64, Option<End>, usize)> {
    let (mut w, [a, b]) = World::pair()?;
    let from = if is_believed {
        a
    } else {
        guest(&mut w, a, "liar")?
    };
    let start = EntityRef {
        ty: note().plain(),
        id: "a".into(),
    };
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [Part::Under(start)])?;
    w.mesh.walk(a, b, w.project)?;
    let far = far_receipt(&mut w, a, b, number)?;
    let before = noted(&w, b)?;
    let source = w.mesh.node(from)?.key();
    let node = w.mesh.node_mut(b)?;
    let mut walk = node.walk_within(w.project, source, FEW)?;
    let mut replies = 0;
    while let Some(ask) = node.ask(&mut walk, ROOM)? {
        let reply = match Ask::decode(&ask)? {
            Ask::Entries { .. } => Reply::Entries {
                entries: Vec::new(),
                walked: Vec::new(),
                heads: Vec::new(),
                more: false,
            },
            Ask::Named { .. } => {
                let (counts, kind, done) = said(replies);
                let mut outside = Vec::new();
                let mut labels = Vec::new();
                if matches!(kind, Kind::Outside | Kind::All) {
                    outside.extend((0..4).map(|part| (part, counts.clone())));
                }
                if matches!(kind, Kind::InTurn) {
                    outside.push((replies % 3, counts.clone()));
                }
                if matches!(kind, Kind::Nothing | Kind::All) {
                    labels.push((None, counts.clone()));
                }
                if matches!(kind, Kind::Something) {
                    let entity = EntityRef {
                        ty: note().plain(),
                        id: format!("place {replies}").into(),
                    };
                    let placing = Placing {
                        entity,
                        into: None,
                        is_known: true,
                    };
                    labels.push((Some(placing), counts));
                }
                Reply::Named {
                    entries: Vec::new(),
                    by: vec![far],
                    outside,
                    labels,
                    done,
                }
            }
        };
        replies += 1;
        if replies > 2_000 {
            return Err("the walk does not end".into());
        }
        node.take_reply(&mut walk, &reply.encode())?;
    }
    let end = walk.end();
    Ok((replies, end, noted(&w, b)?.saturating_sub(before)))
}

/// The premise that each endless walk so far had in common was that what is new
/// is limited. Of the numbers that somebody wrote there is always a new one.
#[test]
fn how_long_a_walk_is_does_not_follow_a_number_that_is_written() {
    let mut failures = Vec::new();
    for is_believed in [true, false] {
        for (name, said) in SLOW {
            let mut seen = Vec::new();
            for number in [1 << 20, 1 << 41, 1 << 62] {
                match go_slowly(number, is_believed, said) {
                    Ok(walk) => seen.push(walk),
                    Err(error) => {
                        failures.push(format!("{name}, {is_believed}, {number}: {error}"));
                    }
                }
            }
            for (replies, end, noted) in &seen {
                let is_slow = matches!(end, Some(End::Slow { .. }));
                // One for the entries, and one past the last that may bring nothing.
                if *replies > FEW.idle + 2 || !is_slow || *noted > 40_000 {
                    failures.push(format!(
                        "{name}, {is_believed}: {replies} replies, {end:?}, {noted} bytes"
                    ));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}

/// A header that is held is explained once. A source that says the same of it
/// again, with more numbers after it that nobody holds, says nothing new of it.
#[test]
fn a_header_is_explained_once() -> Outcome {
    // A source that cannot tell what an entity is contained in says so with a
    // label that is not kept.
    let unknown = Placing {
        entity: EntityRef {
            ty: note().plain(),
            id: "z".into(),
        },
        into: None,
        is_known: false,
    };
    // It says that the entries are outside the part, or this of them.
    for (number, label) in [
        (1 << 20, None),
        (1 << 62, None),
        (1 << 20, Some(None)),
        (1 << 62, Some(None)),
        (1 << 20, Some(Some(unknown.clone()))),
        (1 << 62, Some(Some(unknown))),
    ] {
        let (mut w, [a, b]) = World::pair()?;
        let start = EntityRef {
            ty: note().plain(),
            id: "a".into(),
        };
        w.mesh.write(a, w.project, "a", "title", b"one")?;
        let part = match label {
            None => Part::subject(&note(), &Subject::Entity("a".into())),
            Some(_) => Part::Under(start),
        };
        w.mesh.node_mut(b)?.want(w.project, [part])?;
        let mut writer = Writer::new(&mut w, a, 1)?;
        w.mesh.walk(a, b, w.project)?;
        writer.write(&mut w, &[a], "z")?;
        let chain = ChainId::of(&writer.key.public(), &w.project);
        let entry = writer.last.clone().ok_or("the first entry")?;
        w.mesh.deliver_header(b, &entry)?;
        // One that is asked about before that chain, and is as long as can be.
        let before = (0..=255_u8)
            .map(|seed| Keypair::from_seed(&[seed; 32]).public())
            .map(|key| ChainId::of(&key, &w.project))
            .find(|before| *before < chain)
            .ok_or("a chain before")?;
        let number = Sequence::new(number).ok_or("a number")?;
        let heads: Vec<_> = [before, chain]
            .into_iter()
            .map(|chain| ChainHead {
                chain,
                number,
                entry: EntryId::LEAST,
            })
            .collect();
        let signer = w.mesh.node(a)?.id();
        let receipt = Receipt::new(
            w.owner,
            ListVersion::FIRST,
            signer,
            heads.clone(),
            WallTime(1),
        );
        let receipt = Content::Receipt(receipt.ok_or("two heads")?);
        let receipt = w.mesh.forge_content(a, w.project, &receipt)?;
        w.mesh.deliver(a, &receipt)?;
        w.mesh.relay(a, b, &receipt.header().chain(), None)?;
        let source = w.mesh.node(a)?.key();
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, FEW)?;
        let (mut replies, mut both) = (0, 0);
        while let Some(ask) = node.ask(&mut walk, ROOM)? {
            let reply = match Ask::decode(&ask)? {
                Ask::Entries { .. } => Reply::Entries {
                    entries: Vec::new(),
                    walked: Vec::new(),
                    heads: Vec::new(),
                    more: false,
                },
                Ask::Named { runs, .. } => {
                    let first = runs.first().and_then(|(_, runs)| runs.first());
                    let first = first.map_or(1, |(from, to)| to.get() - from.get() + 1);
                    both += u64::from(runs.len() > 1);
                    let after = (first, first.saturating_add(replies));
                    let counts = vec![(0, 0), after];
                    let (mut outside, mut labels) = (Vec::new(), Vec::new());
                    match &label {
                        None => outside.extend((0..3).map(|part| (part, counts.clone()))),
                        Some(label) => labels.push((label.clone(), counts)),
                    }
                    Reply::Named {
                        entries: Vec::new(),
                        by: heads.clone(),
                        outside,
                        labels,
                        done: 1,
                    }
                }
            };
            replies += 1;
            assert!(replies < 2_000, "the walk does not end");
            node.take_reply(&mut walk, &reply.encode())?;
        }
        assert!(both > 0, "no ask names both");
        assert!(replies <= FEW.idle + 3, "{replies}");
        assert!(matches!(walk.end(), Some(End::Slow { .. })));
    }
    Ok(())
}

/// A receipt names a long chain that is nothing to `b`. An honest node of the
/// owner with little room says so of one entry with each reply. A walk ends
/// before it is through, and the next one goes on from what it said. So walks
/// with the same few replies come to the end.
#[test]
fn what_a_slow_source_of_the_owner_said_is_not_asked_again() -> Outcome {
    for (cut, is_restarted) in [(usize::MAX, false), (3, false), (1, true)] {
        let (mut w, [a, b]) = World::pair()?;
        let one = Part::subject(&note(), &Subject::Entity("a".into()));
        w.mesh.write(a, w.project, "a", "title", b"one")?;
        w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
        w.mesh.walk(a, b, w.project)?;
        let mut writer = Writer::new(&mut w, a, 9)?;
        for _ in 0..60 {
            writer.write(&mut w, &[a], "z")?;
        }
        let receipt = w.mesh.receipt(a, w.project)?;
        w.mesh.relay(a, b, &receipt.header().chain(), None)?;
        assert!(!w.mesh.node(b)?.gaps(&w.project, &one)?.is_empty());
        let limits = Limits {
            idle: 10,
            ..Limits::default()
        };
        let source = w.mesh.node(a)?.key();
        let (mut slow, mut walks, mut replies) = (0, 0, 0);
        loop {
            walks += 1;
            assert!(walks < 200, "the walks do not come to an end");
            let mut walk = w.mesh.node(b)?.walk_within(w.project, source, limits)?;
            for _ in 0..cut {
                if w.mesh.step(&mut walk, a, b, 90, |_| ())?.is_none() {
                    break;
                }
                replies += 1;
            }
            match walk.end() {
                Some(End::Slow { left, .. }) => {
                    assert!(left < 60);
                    slow += 1;
                }
                None => {
                    if is_restarted {
                        w.mesh.restart(b)?;
                    }
                }
                end => {
                    assert_eq!(end, Some(End::Through));
                    if !walk.is_resumed() {
                        break;
                    }
                }
            }
        }
        println!("cut {cut}: {walks} walks, {slow} of them slow, {replies} replies");
        assert!(slow > 0);
        assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    }
    Ok(())
}

/// One walk is told that the first entries of a run change no entity, and is
/// cut. The next ones ask about the rest alone, and are told that it is outside
/// the part. The two together explain the run.
#[test]
fn two_things_said_of_a_run_explain_it_together() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
    w.mesh.walk(a, b, w.project)?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    for _ in 0..4 {
        writer.write(&mut w, &[a], "z")?;
    }
    let receipt = w.mesh.receipt(a, w.project)?;
    w.mesh.relay(a, b, &receipt.header().chain(), None)?;
    w.mesh.walk(a, b, w.project)?;
    let chain = ChainId::of(&writer.key.public(), &w.project);
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    // The same, but for a source that says the two things.
    let blank = w.mesh.blank_twin(b)?;
    w.mesh.node_mut(blank)?.want(w.project, [one.clone()])?;
    let source = w.mesh.node(a)?.key();
    let mut from = Vec::new();
    for _ in 0..8 {
        let mut walk = w.mesh.node(blank)?.walk(w.project, source)?;
        loop {
            let mut is_cut = false;
            let is_first = from.is_empty();
            let said = |ask: &Ask, reply: &mut Reply| {
                let (
                    Ask::Named { runs, parts, .. },
                    Reply::Named {
                        outside,
                        labels,
                        done,
                        ..
                    },
                ) = (ask, reply)
                else {
                    return;
                };
                let before = runs.iter().take_while(|(of, _)| *of != chain);
                let before: u64 = before
                    .flat_map(|(_, runs)| runs)
                    .map(|(from, to)| to.get() - from.get() + 1)
                    .sum();
                let run = runs.iter().find(|(of, _)| *of == chain);
                let Some((first, _)) = run.and_then(|(_, runs)| runs.first()) else {
                    return;
                };
                from.push(first.get());
                if is_first {
                    let two = vec![(before, before + 1)];
                    outside.clear();
                    for (place, part) in (0..).zip(parts) {
                        if *part != one {
                            outside.push((place, two.clone()));
                        }
                    }
                    *labels = vec![(None, two)];
                    *done = before + 2;
                    is_cut = true;
                }
            };
            let step = w
                .mesh
                .step_changed(&mut walk, a, blank, ROOM, |_| (), said)?;
            if step.is_none() || is_cut {
                break;
            }
        }
    }
    println!("asked from {from:?}");
    assert_eq!(from.first(), Some(&1));
    assert!(from.len() > 1 && from.iter().skip(1).all(|from| *from == 3));
    assert_eq!(w.mesh.node(blank)?.gaps(&w.project, &one)?, []);
    Ok(())
}

/// How many notes `who` keeps.
fn count(w: &World, who: Who) -> Outcome<usize> {
    Ok(w.mesh.node(who)?.journal().notes()?.len())
}

/// A node of the owner says something of a few numbers far apart with each
/// reply, in one walk after another. The numbers come from a receipt, so there
/// are always more. What is kept of them does not grow with what is said.
#[test]
fn what_is_kept_of_numbers_that_are_written_does_not_grow() -> Outcome {
    for (outside_is_said, label_is_said) in [(true, false), (false, true), (true, true)] {
        let (mut w, [a, b]) = World::pair()?;
        let start = EntityRef {
            ty: note().plain(),
            id: "a".into(),
        };
        w.mesh.write(a, w.project, "a", "title", b"one")?;
        w.mesh.node_mut(b)?.want(w.project, [Part::Under(start)])?;
        w.mesh.walk(a, b, w.project)?;
        let far = ChainHead {
            chain: ChainId::of(&Keypair::from_seed(&[5; 32]).public(), &w.project),
            number: Sequence::new(1 << 62).ok_or("a number")?,
            entry: EntryId::LEAST,
        };
        let signer = w.mesh.node(a)?.id();
        let receipt = Receipt::new(w.owner, ListVersion::FIRST, signer, vec![far], WallTime(1));
        let receipt = Content::Receipt(receipt.ok_or("one head")?);
        let receipt = w.mesh.forge_content(a, w.project, &receipt)?;
        w.mesh.deliver(a, &receipt)?;
        w.mesh.relay(a, b, &receipt.header().chain(), None)?;
        let source = w.mesh.node(a)?.key();
        let (notes, bytes) = (count(&w, b)?, noted(&w, b)?);
        let names = |w: &World| -> Outcome<BTreeSet<Vec<u8>>> {
            let notes = w.mesh.node(b)?.journal().notes()?;
            Ok(notes.iter().map(|note| note.name.clone()).collect())
        };
        let before = names(&w)?;
        let mut said = 0;
        for _ in 0..6 {
            let node = w.mesh.node_mut(b)?;
            let mut walk = node.walk_within(w.project, source, FEW)?;
            while let Some(ask) = node.ask(&mut walk, ROOM)? {
                let reply = match Ask::decode(&ask)? {
                    Ask::Entries { .. } => Reply::Entries {
                        entries: Vec::new(),
                        walked: Vec::new(),
                        heads: Vec::new(),
                        more: false,
                    },
                    Ask::Named { .. } => {
                        // Among them the first that was asked about.
                        let mut counts = vec![(0, 0)];
                        for _ in 0..50 {
                            said += 1;
                            counts.push((2 * said, 2 * said));
                        }
                        let every = (0..4).map(|part| (part, counts.clone()));
                        Reply::Named {
                            entries: Vec::new(),
                            by: vec![far],
                            outside: every.filter(|_| outside_is_said).collect(),
                            labels: if label_is_said {
                                vec![(None, counts)]
                            } else {
                                Vec::new()
                            },
                            done: 1,
                        }
                    }
                };
                node.take_reply(&mut walk, &reply.encode())?;
            }
            let more = (count(&w, b)? - notes, noted(&w, b)?.saturating_sub(bytes));
            assert!(more.0 <= 1 && more.1 < 1_000, "{more:?}");
        }
        assert!(said > 1_000);
        // What it keeps is something that it knows more of.
        let learned: Vec<_> = names(&w)?
            .difference(&before)
            .map(|name| Learned::of_note(name))
            .collect();
        assert_eq!(learned, [Some(Learned::Knows(w.project))]);
    }
    Ok(())
}

/// A change signed with the key of `writer` at `place`.
fn branch(w: &World, writer: &Writer, by: Who, place: Place, value: &[u8]) -> Outcome<Entry> {
    let mut change = w.mesh.change(by, w.owner, relaxed("a", "title", value)?)?;
    change.writer = NodeId::of_first_key(&writer.key.public());
    change.by = ActsBy::Statement(writer.grant);
    let content = Content::Change(Box::new(change));
    w.mesh.forge_with_key(&writer.key, by, place, &content)
}

/// A writer signs two branches of its chain. The node of the owner holds one,
/// which is nothing to the asker, and names its end in a receipt. The asker is
/// given the headers of the other one, which changes what it wants. What is said
/// by number of the first branch explains no header of the second, in whatever
/// order they come. Once the source holds the second branch as well, the gap is
/// closed.
#[test]
fn what_is_said_by_number_is_said_of_one_branch() -> Outcome {
    for headers_first in [false, true] {
        // How many entries the two branches share, and how many follow in the one
        // that the receipt names. With two both end at the same number.
        for (shared, longer) in [(0, 4), (2, 4), (0, 2), (2, 2)] {
            let (mut w, [a, b]) = World::pair()?;
            let liar = guest(&mut w, a, "liar")?;
            let one = Part::subject(&note(), &Subject::Entity("a".into()));
            w.mesh.write(a, w.project, "a", "title", b"one")?;
            w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
            let mut writer = Writer::new(&mut w, a, 9)?;
            w.mesh.walk(a, b, w.project)?;
            let grant = w.mesh.node(a)?.journal().entry(&writer.grant)?;
            let grant = grant.ok_or("the grant")?.durable().clone().stored_bytes();
            w.mesh.node_mut(b)?.receive(&grant)?;
            for _ in 0..shared {
                writer.write(&mut w, &[a], "z")?;
            }
            let mut place = match &writer.last {
                None => Place::First {
                    key: writer.key.public(),
                    opens: Opens::Under(w.project),
                },
                Some(last) => Place::Next(Link::after(&head_of(last)?).ok_or("a number")?),
            };
            let mut other = Vec::new();
            for value in [b"two", b"six"] {
                let entry = branch(&w, &writer, a, place, value)?;
                place = Place::Next(Link::after(&head_of(&entry)?).ok_or("a number")?);
                other.push(entry);
            }
            for _ in 0..longer {
                writer.write(&mut w, &[a], "z")?;
            }
            let receipt = w.mesh.receipt(a, w.project)?;
            let give = |w: &mut World| -> Outcome {
                let source = w.mesh.node(liar)?.key();
                let node = w.mesh.node_mut(b)?;
                let mut walk = node.walk(w.project, source)?;
                let mut entries: Vec<_> = other
                    .iter()
                    .map(|entry| Delivery::Withheld(entry.header().clone()).encode())
                    .collect();
                while let Some(ask) = node.ask(&mut walk, ROOM)? {
                    let reply = match Ask::decode(&ask)? {
                        Ask::Entries { .. } => Reply::Entries {
                            entries: std::mem::take(&mut entries),
                            walked: Vec::new(),
                            heads: Vec::new(),
                            more: false,
                        },
                        Ask::Named { .. } => Reply::Named {
                            entries: Vec::new(),
                            by: Vec::new(),
                            outside: Vec::new(),
                            labels: Vec::new(),
                            done: u64::MAX,
                        },
                    };
                    node.take_reply(&mut walk, &reply.encode())?;
                }
                Ok(())
            };
            let hold = |w: &World| -> Outcome<usize> {
                let journal = w.mesh.node(b)?.journal();
                let ids: Vec<_> = other.iter().map(|entry| entry.header().id()).collect();
                Ok(journal
                    .records()
                    .filter(|record| ids.contains(&record.header().id()))
                    .count())
            };
            let name = format!("headers first {headers_first}, {shared} shared, {longer} more");
            if headers_first {
                give(&mut w)?;
            }
            w.mesh.walk(a, b, w.project)?;
            w.mesh.relay(a, b, &receipt.header().chain(), None)?;
            w.mesh.walk(a, b, w.project)?;
            if !headers_first {
                give(&mut w)?;
            }
            for _ in 0..2 {
                w.mesh.walk(a, b, w.project)?;
                let gaps = w.mesh.node(b)?.gaps(&w.project, &one)?;
                assert!(hold(&w)? == 0 || !gaps.is_empty(), "{name}");
                w.mesh.restart(b)?;
            }
            // An honest source that has it closes the gap.
            for entry in &other {
                w.mesh.deliver(a, entry)?;
            }
            for _ in 0..2 {
                w.mesh.walk(a, b, w.project)?;
            }
            let gaps = w.mesh.node(b)?.gaps(&w.project, &one)?;
            assert_eq!(gaps, [], "{name}");
        }
    }
    Ok(())
}

/// An honest node of the owner with little room, a receipt that names a long
/// chain, and few replies that may bring nothing. The end of each walk says
/// whether the next one with the same limits comes further, and that is so.
#[test]
fn a_slow_end_says_whether_the_next_walk_comes_further() -> Outcome {
    for (follows, is_guest) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut w, [a, b]) = World::pair()?;
        let asker = if is_guest {
            let asker = w.mesh.start("asker")?;
            w.join(asker)?;
            w.mesh.grant(a, w.project, asker, "a")?;
            asker
        } else {
            b
        };
        let part = if follows {
            Part::Under(EntityRef {
                ty: note().plain(),
                id: "a".into(),
            })
        } else {
            Part::subject(&note(), &Subject::Entity("a".into()))
        };
        w.mesh.node_mut(asker)?.want(w.project, [part])?;
        let mut writer = Writer::new(&mut w, a, 9)?;
        w.mesh.walk(a, asker, w.project)?;
        for _ in 0..40 {
            writer.write(&mut w, &[a], "z")?;
        }
        let receipt = w.mesh.receipt(a, w.project)?;
        w.mesh.deliver(asker, &receipt)?;
        let source = w.mesh.node(a)?.key();
        let few = Limits {
            idle: 2,
            ..Limits::default()
        };
        let name = format!("follows {follows}, a guest {is_guest}");
        let mut before: Option<(u64, bool)> = None;
        let mut walks = 0;
        let end = loop {
            walks += 1;
            assert!(walks < 60, "{name}: no end");
            let mut walk = w.mesh.node(asker)?.walk_within(w.project, source, few)?;
            while w.mesh.step(&mut walk, a, asker, 1, |_| ())?.is_some() {}
            let Some(End::Slow {
                passed,
                left,
                is_noted,
            }) = walk.end()
            else {
                break walk.end();
            };
            assert!(passed > 0 && passed <= few.idle + 1, "{name}: {passed}");
            if let Some((was, true)) = before {
                assert!(left < was, "{name}: {left} of {was}");
            }
            if let Some((was, false)) = before {
                assert_eq!(left, was, "{name}");
                break walk.end();
            }
            before = Some((left, is_noted));
        };
        // One that follows an entity by a grant is not told what each entry
        // changes. So nothing can be noted, and a higher limit helps.
        if follows && is_guest {
            let Some(End::Slow {
                left,
                is_noted: false,
                ..
            }) = end
            else {
                return Err(format!("{name}: {end:?}").into());
            };
            // That is the one of this walk and what is left, and no less.
            for (idle, is_enough) in [(left + few.idle - 1, false), (left + few.idle, true)] {
                let more = Limits { idle, ..few };
                let mut walk = w.mesh.node(asker)?.walk_within(w.project, source, more)?;
                while w.mesh.step(&mut walk, a, asker, 1, |_| ())?.is_some() {}
                let is_through = walk.end() == Some(End::Through);
                assert_eq!(is_through, is_enough, "{name}, {idle}: {:?}", walk.end());
            }
        } else {
            assert_eq!(end, Some(End::Through), "{name}");
            assert_eq!(w.mesh.node(asker)?.missing(&w.project)?, [], "{name}");
        }
    }
    Ok(())
}

/// A node of the owner says with one reply that the first number is outside every
/// part, and with the next that it has another branch. So each walk begins where
/// the one before began, and no end says that it comes further.
#[test]
fn what_a_source_takes_back_gets_the_next_walk_no_further() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    let real = w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [one])?;
    w.mesh.walk(a, b, w.project)?;
    let far = far_receipt(&mut w, a, b, 1 << 62)?;
    let other = ChainHead {
        entry: real.header().id(),
        ..far
    };
    let source = w.mesh.node(a)?.key();
    for replies in 4..8 {
        let limits = Limits {
            idle: replies,
            ..Limits::default()
        };
        let mut before = None;
        for count in 0..5 {
            let node = w.mesh.node_mut(b)?;
            let mut walk = node.walk_within(w.project, source, limits)?;
            let (mut named, mut first) = (0, None);
            while let Some(ask) = node.ask(&mut walk, ROOM)? {
                let reply = match Ask::decode(&ask)? {
                    Ask::Entries { .. } => Reply::Entries {
                        entries: Vec::new(),
                        walked: Vec::new(),
                        heads: Vec::new(),
                        more: false,
                    },
                    Ask::Named { runs, .. } => {
                        let run = runs.first().and_then(|(_, runs)| runs.first().copied());
                        first = first.or_else(|| run.map(|(from, _)| from));
                        named += 1;
                        let says = named % 2 == 1;
                        let part = |part| (part, vec![(0, 0)]);
                        Reply::Named {
                            entries: Vec::new(),
                            by: if says { vec![far] } else { vec![far, other] },
                            outside: (0..3).filter(|_| says).map(part).collect(),
                            labels: Vec::new(),
                            done: 1,
                        }
                    }
                };
                node.take_reply(&mut walk, &reply.encode())?;
            }
            if let Some((was, is_noted)) = before {
                assert_eq!(is_noted, first > was, "{replies}, {count}");
            }
            let Some(End::Slow { is_noted, .. }) = walk.end() else {
                return Err(format!("{:?}", walk.end()).into());
            };
            before = Some((first, is_noted));
        }
    }
    Ok(())
}

/// An owner's node said of a whole branch that it is nothing to `b`. Then a
/// receipt names a later entry. A source of the owner says something of what comes
/// after the branch, and does not name the entry that ends it. So nobody can tell
/// that both are of one line, and the numbers before stay a gap.
#[test]
fn what_was_told_is_not_joined_to_a_branch_that_does_not_name_its_end() -> Outcome {
    for names_the_end in [true, false] {
        let (mut w, [a, b]) = World::pair()?;
        let one = Part::subject(&note(), &Subject::Entity("a".into()));
        w.mesh.write(a, w.project, "a", "title", b"one")?;
        w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
        let mut writer = Writer::new(&mut w, a, 9)?;
        w.mesh.walk(a, b, w.project)?;
        grow(&mut w, &mut writer, a, b, 4)?;
        w.mesh.walk(a, b, w.project)?;
        assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
        let ends = head_of(writer.last.as_ref().ok_or("written")?)?;
        grow(&mut w, &mut writer, a, b, 3)?;
        let further = head_of(writer.last.as_ref().ok_or("written")?)?;
        let source = w.mesh.node(a)?.key();
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk(w.project, source)?;
        while let Some(ask) = node.ask(&mut walk, ROOM)? {
            let reply = match Ask::decode(&ask)? {
                Ask::Entries { .. } => Reply::Entries {
                    entries: Vec::new(),
                    walked: Vec::new(),
                    heads: Vec::new(),
                    more: false,
                },
                Ask::Named { parts, .. } => Reply::Named {
                    entries: Vec::new(),
                    by: if names_the_end {
                        vec![ends, further]
                    } else {
                        vec![further]
                    },
                    outside: (0..)
                        .zip(&parts)
                        .map(|(at, _)| (at, vec![(0, 9)]))
                        .collect(),
                    labels: Vec::new(),
                    done: 10,
                },
            };
            node.take_reply(&mut walk, &reply.encode())?;
        }
        let gaps = node.gaps(&w.project, &one)?;
        assert_eq!(gaps.is_empty(), names_the_end, "{gaps:?}");
        w.mesh.walk(a, b, w.project)?;
        assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    }
    Ok(())
}

/// Two nodes of the owner name two entries at one number of a chain. What was
/// said of the one is not said of the other. Which of the two is a gap does not
/// follow which receipt came first.
#[test]
fn what_was_told_of_one_end_says_nothing_of_another_at_its_number() -> Outcome {
    for swapped in [false, true] {
        let (mut w, [a, b, c]) = World::trio()?;
        let one = Part::subject(&note(), &Subject::Entity("a".into()));
        w.mesh.write(a, w.project, "a", "title", b"one")?;
        w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
        w.mesh.node_mut(c)?.want(w.project, [Part::All])?;
        let mut writer = Writer::new(&mut w, a, 9)?;
        let mut other = Writer::new(&mut w, a, 9)?;
        other.grant = writer.grant;
        w.mesh.walk(a, c, w.project)?;
        w.mesh.walk(a, b, w.project)?;
        for _ in 0..4 {
            writer.write(&mut w, &[a], "z")?;
            other.write(&mut w, &[c], "y")?;
        }
        let mut ends = Vec::new();
        for (by, writer) in [(a, &writer), (c, &other)] {
            let receipt = w.mesh.receipt(by, w.project)?;
            let end = head_of(writer.last.as_ref().ok_or("written")?)?;
            ends.push((end, by, receipt.header().chain()));
        }
        // The first one is the one that gives way.
        ends.sort_unstable_by_key(|(end, ..)| *end);
        let last = ends.last().ok_or("two ends")?.0;
        // The first is told of alone, before the other one is named.
        let (_, by, chain) = *ends.first().ok_or("two ends")?;
        if !swapped {
            w.mesh.relay(by, b, &chain, None)?;
            w.mesh.walk(by, b, w.project)?;
            assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
        }
        for (_, by, chain) in ends.iter().rev() {
            w.mesh.relay(*by, b, chain, None)?;
        }
        let gaps = w.mesh.node(b)?.gaps(&w.project, &one)?;
        assert_eq!(gaps, [Gap::Behind(last)], "swapped {swapped}");
        for (_, by, _) in &ends {
            w.mesh.walk(*by, b, w.project)?;
        }
        assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    }
    Ok(())
}

/// A source says of a run that it is outside one of two parts. The next walk
/// asks about the run from its start, since the other part was not told of.
#[test]
fn a_run_is_asked_about_from_the_part_that_was_told_least() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let [one, two] = ["a", "b"].map(|id| Part::subject(&note(), &Subject::Entity(id.into())));
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh
        .node_mut(b)?
        .want(w.project, [one.clone(), two.clone()])?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    w.mesh.walk(a, b, w.project)?;
    for _ in 0..4 {
        writer.write(&mut w, &[a], "z")?;
    }
    let receipt = w.mesh.receipt(a, w.project)?;
    w.mesh.relay(a, b, &receipt.header().chain(), None)?;
    let source = w.mesh.node(a)?.key();
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    let half = |ask: &Ask, reply: &mut Reply| {
        if let (Ask::Named { parts, .. }, Reply::Named { outside, .. }) = (ask, reply) {
            outside.retain(|(place, _)| {
                let part = usize::try_from(*place).ok().and_then(|at| parts.get(at));
                part != Some(&two)
            });
        }
    };
    while w
        .mesh
        .step_changed(&mut walk, a, b, ROOM, |_| (), half)?
        .is_some()
    {}
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    assert!(!w.mesh.node(b)?.gaps(&w.project, &two)?.is_empty());
    w.mesh.walk(a, b, w.project)?;
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &two)?, []);
    Ok(())
}

/// A source that is no node of the owner explains no header. With the least room
/// it gets past one that is held with each reply. That is a step each time, so
/// few replies that may bring nothing are enough.
#[test]
fn to_get_past_a_header_that_is_held_is_a_step() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let other = guest(&mut w, a, "other")?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    for _ in 0..30 {
        w.mesh.write(a, w.project, "z", "title", b"two")?;
    }
    w.mesh.node_mut(other)?.want(w.project, [Part::All])?;
    w.mesh.walk(a, other, w.project)?;
    w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
    w.mesh.walk(other, b, w.project)?;
    assert!(!w.mesh.node(b)?.gaps(&w.project, &one)?.is_empty());
    let few = Limits {
        idle: 3,
        ..Limits::default()
    };
    let source = w.mesh.node(other)?.key();
    let mut walk = w.mesh.node(b)?.walk_within(w.project, source, few)?;
    let mut replies = 0;
    while w.mesh.step(&mut walk, other, b, 1, |_| ())?.is_some() {
        replies += 1;
    }
    assert!(replies > 30, "{replies} {:?}", walk.end());
    assert_eq!(walk.end(), Some(End::Through));
    Ok(())
}

/// The chain of a writer that is nothing to `b`, as `to` holds it: `count` more
/// entries, a receipt of `by` that names the last one, and the receipt at `b`.
fn grow(w: &mut World, writer: &mut Writer, by: Who, b: Who, count: usize) -> Outcome {
    for _ in 0..count {
        writer.write(w, &[by], "z")?;
    }
    let receipt = w.mesh.receipt(by, w.project)?;
    w.mesh.relay(by, b, &receipt.header().chain(), None)?;
    Ok(())
}

/// Headers of a chain are held, and a receipt names an entry further on that is
/// not. The source says something of both, and each is noted.
#[test]
fn what_is_held_and_what_comes_after_it_are_both_explained() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    w.mesh.walk(a, b, w.project)?;
    let grant = w.mesh.node(a)?.journal().entry(&writer.grant)?;
    let grant = grant.ok_or("the grant")?.durable().clone().stored_bytes();
    w.mesh.node_mut(b)?.receive(&grant)?;
    for _ in 0..3 {
        writer.write(&mut w, &[a], "z")?;
        let last = writer.last.clone().ok_or("written")?;
        w.mesh.deliver_header(b, &last)?;
    }
    grow(&mut w, &mut writer, a, b, 4)?;
    assert!(!w.mesh.node(b)?.gaps(&w.project, &one)?.is_empty());
    w.mesh.walk(a, b, w.project)?;
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    Ok(())
}

/// A walk is told of the first numbers of a chain. Then the chain grows, and a
/// later receipt names an entry further on. What was told still counts, since the
/// source shows that both ends are of one branch.
#[test]
fn what_was_told_goes_on_when_the_chain_grows() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    w.mesh.walk(a, b, w.project)?;
    grow(&mut w, &mut writer, a, b, 10)?;
    let few = Limits {
        idle: 3,
        ..Limits::default()
    };
    let source = w.mesh.node(a)?.key();
    let slowly = |w: &mut World| -> Outcome<Option<End>> {
        let mut walk = w.mesh.node(b)?.walk_within(w.project, source, few)?;
        while w.mesh.step(&mut walk, a, b, 1, |_| ())?.is_some() {}
        Ok(walk.end())
    };
    let Some(End::Slow { left: first, .. }) = slowly(&mut w)? else {
        return Err("the first walk is slow".into());
    };
    grow(&mut w, &mut writer, a, b, 6)?;
    let Some(End::Slow { left, .. }) = slowly(&mut w)? else {
        return Err("the second walk is slow".into());
    };
    assert!(left < first + 6, "{left} of {first} and 6");
    w.mesh.walk(a, b, w.project)?;
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    Ok(())
}

/// Two nodes of the owner hold two branches of one chain, and each names the end
/// of its own in a receipt. What the one said of its branch does not stand in the
/// way of what the other says.
#[test]
fn what_was_told_of_one_branch_gives_way_to_another() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
    w.mesh.node_mut(c)?.want(w.project, [Part::All])?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    let mut other = Writer::new(&mut w, a, 9)?;
    other.grant = writer.grant;
    w.mesh.walk(a, c, w.project)?;
    w.mesh.walk(a, b, w.project)?;
    grow(&mut w, &mut writer, a, b, 4)?;
    w.mesh.walk(a, b, w.project)?;
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    // The other branch differs from the first entry on.
    for id in ["y", "y", "y", "y", "y", "y", "y"] {
        other.write(&mut w, &[c], id)?;
    }
    grow(&mut w, &mut other, c, b, 1)?;
    assert!(!w.mesh.node(b)?.gaps(&w.project, &one)?.is_empty());
    for _ in 0..2 {
        w.mesh.walk(c, b, w.project)?;
    }
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    Ok(())
}

/// A source of the owner says something of the numbers after one that it leaves
/// out. That one stays a gap, and is what the next walk asks about. A reply that
/// adds nothing to what is known writes only where the walk is.
#[test]
fn a_number_that_was_left_out_stays_a_gap() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    w.mesh.walk(a, b, w.project)?;
    grow(&mut w, &mut writer, a, b, 5)?;
    let head = head_of(writer.last.as_ref().ok_or("written")?)?;
    let (source, asker) = (w.mesh.node(a)?.key(), w.mesh.node(b)?.key());
    // The first number and all after the second, and then some that do not go on
    // from what was said.
    for (counts, writes) in [(vec![(0, 0), (2, 4)], true), (vec![(1, 2)], false)] {
        let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
        loop {
            let ask = w.mesh.node_mut(b)?.ask(&mut walk, ROOM)?;
            let ask = ask.ok_or("the numbers are asked about")?;
            if let Ask::Named { runs, parts, .. } = Ask::decode(&ask)? {
                let first = Sequence::new(if writes { 1 } else { 2 }).ok_or("a number")?;
                assert_eq!(runs, [(head.chain, vec![(first, head.number)])]);
                let every = (0..).zip(&parts).map(|(at, _)| (at, counts.clone()));
                let reply = Reply::Named {
                    entries: Vec::new(),
                    by: vec![head],
                    outside: every.collect(),
                    labels: vec![(None, counts)],
                    done: if writes { 5 } else { 1 },
                };
                if !writes {
                    // Where the walk is now is the one thing to write.
                    w.mesh.fail_after(b, Some(1), false)?;
                }
                w.mesh.node_mut(b)?.take_reply(&mut walk, &reply.encode())?;
                w.mesh.fail_after(b, None, false)?;
                break;
            }
            let reply = w.mesh.node_mut(a)?.serve(&asker, &ask, ROOM)?;
            w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
        }
        assert!(!w.mesh.node(b)?.gaps(&w.project, &one)?.is_empty());
    }
    w.mesh.walk(a, b, w.project)?;
    assert_eq!(w.mesh.node(b)?.gaps(&w.project, &one)?, []);
    Ok(())
}

/// The node asks about a far number, which comes first, and about headers that it
/// holds. A source of the owner gets one further in the far run with each reply,
/// and explains one header besides, by a part or by what it changes. Each header
/// pays for its reply. Past the last one the replies that may bring nothing run out.
#[test]
fn each_header_that_is_explained_pays_for_a_reply() -> Outcome {
    const HEADERS: u64 = 30;
    for by_part in [true, false] {
        let (mut w, [a, b]) = World::pair()?;
        let one = Part::subject(&note(), &Subject::Entity("a".into()));
        w.mesh.write(a, w.project, "a", "title", b"one")?;
        w.mesh.node_mut(b)?.want(w.project, [one])?;
        let far = far_receipt(&mut w, a, b, 1 << 40)?;
        let after =
            |writer: &Writer, w: &World| ChainId::of(&writer.key.public(), &w.project) > far.chain;
        let mut writer = None;
        for number in 0..40 {
            let next = Writer::new(&mut w, a, number)?;
            if after(&next, &w) {
                writer = Some(next);
                break;
            }
        }
        let mut writer = writer.ok_or("a chain after the far one")?;
        w.mesh.walk(a, b, w.project)?;
        let grant = w.mesh.node(a)?.journal().entry(&writer.grant)?;
        let grant = grant.ok_or("the grant")?.durable().clone().stored_bytes();
        w.mesh.node_mut(b)?.receive(&grant)?;
        for _ in 0..HEADERS {
            writer.write(&mut w, &[a], "z")?;
            let last = writer.last.clone().ok_or("written")?;
            w.mesh.deliver_header(b, &last)?;
        }
        let held = head_of(writer.last.as_ref().ok_or("written")?)?;
        let source = w.mesh.node(a)?.key();
        let few = Limits {
            idle: 3,
            ..Limits::default()
        };
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, few)?;
        let mut named = 0;
        while let Some(ask) = node.ask(&mut walk, ROOM)? {
            let reply = match Ask::decode(&ask)? {
                Ask::Entries { .. } => Reply::Entries {
                    entries: Vec::new(),
                    walked: Vec::new(),
                    heads: Vec::new(),
                    more: false,
                },
                Ask::Named { runs, .. } => {
                    let [(first, before), (second, _)] = &runs[..] else {
                        return Err(format!("{runs:?}").into());
                    };
                    assert_eq!((*first, *second), (far.chain, held.chain));
                    let before: u64 = before
                        .iter()
                        .map(|(from, to)| to.get() - from.get() + 1)
                        .sum();
                    let at = before + named.min(HEADERS - 1);
                    named += 1;
                    let counts = vec![(at, at)];
                    Reply::Named {
                        entries: Vec::new(),
                        by: vec![held],
                        outside: (0..1)
                            .filter(|_| by_part)
                            .map(|part| (part, counts.clone()))
                            .collect(),
                        labels: (0..1)
                            .filter(|_| !by_part)
                            .map(|_| (None, counts.clone()))
                            .collect(),
                        done: 1,
                    }
                }
            };
            node.take_reply(&mut walk, &reply.encode())?;
        }
        assert!(matches!(walk.end(), Some(End::Slow { .. })), "{walk:?}");
        assert!(
            (HEADERS..HEADERS + 6).contains(&named),
            "{by_part}: {named}"
        );
    }
    Ok(())
}

/// A source of the owner says in one reply what each of 40 headers changes, in
/// more pieces than the node has room to read. What was not read was not said, so
/// the walk does not go past those headers. It names the room that it needs, and
/// with that the node lacks nothing.
#[test]
fn a_walk_does_not_go_past_what_it_had_no_room_to_read() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    let one = Part::Under(EntityRef {
        ty: note().plain(),
        id: "a".into(),
    });
    w.mesh.write(a, w.project, "a", "title", b"one")?;
    w.mesh.node_mut(b)?.want(w.project, [one.clone()])?;
    let mut writer = Writer::new(&mut w, a, 9)?;
    w.mesh.walk(a, b, w.project)?;
    let grant = w.mesh.node(a)?.journal().entry(&writer.grant)?;
    let grant = grant.ok_or("the grant")?.durable().clone().stored_bytes();
    w.mesh.node_mut(b)?.receive(&grant)?;
    for _ in 0..40 {
        writer.write(&mut w, &[a], "z")?;
        let last = writer.last.clone().ok_or("written")?;
        w.mesh.deliver_header(b, &last)?;
    }
    let held = head_of(writer.last.as_ref().ok_or("written")?)?;
    let source = w.mesh.node(a)?.key();
    let every_other = |first: u64| {
        let placing = Placing {
            entity: EntityRef {
                ty: note().plain(),
                id: "z".into(),
            },
            is_known: true,
            into: None,
        };
        let at = (first..40).step_by(2).map(|at| (at, at));
        (Some(placing), at.collect())
    };
    let mut limits = Limits {
        idle: 3,
        reading: 256,
        ..Limits::default()
    };
    for walks in 0.. {
        let node = w.mesh.node_mut(b)?;
        let mut walk = node.walk_within(w.project, source, limits)?;
        while let Some(ask) = node.ask(&mut walk, ROOM)? {
            let reply = match Ask::decode(&ask)? {
                Ask::Entries { .. } => Reply::Entries {
                    entries: Vec::new(),
                    walked: Vec::new(),
                    heads: Vec::new(),
                    more: false,
                },
                Ask::Named { parts, .. } => Reply::Named {
                    entries: Vec::new(),
                    by: vec![held],
                    outside: (0..)
                        .zip(&parts)
                        .map(|(part, _)| (part, vec![(0, 39)]))
                        .collect(),
                    labels: vec![every_other(0), every_other(1)],
                    done: 40,
                },
            };
            node.take_reply(&mut walk, &reply.encode())?;
        }
        let gaps = node.gaps(&w.project, &one)?;
        match walk.end() {
            Some(End::ReadingTooSmall { needs }) => {
                assert!(!gaps.is_empty() && needs > 2 * limits.reading, "{needs}");
                limits.reading = needs;
            }
            Some(End::Through) => {
                assert_eq!(gaps, []);
                assert!(walks > 0);
                return Ok(());
            }
            end => return Err(format!("{end:?}").into()),
        }
    }
    Ok(())
}
