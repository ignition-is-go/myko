//! Numbers that somebody only wrote. A receipt can name any number of a chain
//! that this node holds nothing of, and a source can go there as slowly as it
//! likes. Whatever it says on the way, how long the walk is does not follow
//! that number. What an honest source says on the way is not lost.

#![allow(clippy::panic_in_result_fn, clippy::arithmetic_side_effects)]

mod writers;

use myko_entry::{
    Ask, ChainHead, ChainId, Content, EntityRef, EntryId, Keypair, ListVersion, Part, Placing,
    Receipt, Reply, Sequence, Signer as _, Subject, WallTime,
};
use myko_journal::Journal as _;
use myko_node::{End, Limits};
use myko_proof_slice::{Outcome, Who, World, note};
use writers::{Writer, guest};

const ROOM: usize = 16_384;

const FEW: Limits = Limits {
    idle: 20,
    unproved: 3_000,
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
                Some(End::Slow { left }) => {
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
