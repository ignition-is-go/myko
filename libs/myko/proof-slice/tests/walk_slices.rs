//! An ask is answered in slices, and anything may happen between two of them.
//! How long one is, is counted in what is looked at and never in time.

#![allow(clippy::panic_in_result_fn, clippy::print_stdout)]

use std::collections::BTreeSet;

use myko_entry::{
    Ask, ChainId, Content, Delivery, EntityRef, Entry, EntryId, Keypair, NodeId, Part, Removal,
    Removed, Reply, Root, Scope, Sequence, Signer as _, Statement, Subject, Unverified,
};
use myko_journal::Journal as _;
use myko_node::{End, Serving, Slice, Verdict};
use myko_proof_slice::{EVERY_ROLE, Outcome, Session, Who, World, note, relaxed};

const SPACE: usize = 1 << 24;
/// How many of a thing an ask names, or a reply gives.
const MANY: usize = 2_000;

/// A source with so many notes, and a node that wants them and holds none.
fn world(notes: usize) -> Outcome<(World, Who, Who)> {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.unaudited = true;
    for at in 0..notes {
        let entity = format!("note {at}");
        w.mesh.write(a, w.project, &entity, "title", b"one")?;
    }
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    Ok((w, a, b))
}

fn one(entity: &str) -> Part {
    Part::subject(&note(), &Subject::Entity(entity.into()))
}

fn unknown(at: usize) -> Outcome<EntryId> {
    Ok(EntryId::parse(&format!("entry-blake3:{at:064x}"))?)
}

/// Works on an answer to `ask`, and does `between` after each slice. Answers the
/// reply and how many slices it took.
fn in_slices(
    w: &mut World,
    (from, to): (Who, Who),
    ask: Vec<u8>,
    work: usize,
    mut between: impl FnMut(&mut World, usize) -> Outcome,
) -> Outcome<(Reply, usize)> {
    let asker = w.mesh.key(to)?.public();
    let mut serving = Serving::new(ask, SPACE);
    let mut slices = 1;
    loop {
        match w.mesh.node_mut(from)?.serve_some(&asker, serving, work)? {
            Slice::Done(reply, _) => return Ok((Reply::decode(&reply)?, slices)),
            Slice::More(more) => serving = more,
        }
        between(w, slices)?;
        slices = slices.saturating_add(1);
        if slices > 20_000 {
            return Err("the answer does not end".into());
        }
    }
}

/// Asks that are long in one thing each, with how often that is looked at.
fn long_asks(root: Root, chain: ChainId) -> Outcome<[(&'static str, usize, Ask); 8]> {
    let entries = |tips, parts| Ask::Entries {
        root,
        bare: false,
        after: None,
        until: None,
        tips,
        parts,
    };
    let named = |parts, runs, lacks, rests| Ask::Named {
        root,
        parts,
        places: true,
        runs,
        lacks,
        rests,
    };
    let mut tips = Vec::new();
    for at in 0..MANY {
        let mut seed = [3; 32];
        for (to, byte) in seed.iter_mut().zip(at.to_be_bytes()) {
            *to = byte;
        }
        tips.push((
            ChainId::of(&Keypair::from_seed(&seed).public(), &root),
            unknown(at)?,
        ));
    }
    tips.sort_unstable();
    let ids = (0..MANY).map(unknown).collect::<Outcome<Vec<_>>>()?;
    let parts: Vec<_> = (0..MANY).map(|at| one(&format!("other {at}"))).collect();
    let runs = vec![(chain, vec![(Sequence::FIRST, Sequence::FIRST); MANY])];
    let every = vec![(chain, vec![(Sequence::FIRST, Sequence::LAST)])];
    let all = || vec![Part::All];
    // The parts are read, sorted out, and held against what is found. An entry
    // is found and then given.
    Ok([
        ("tips", 3, entries(tips, all())),
        ("given", 2, entries(Vec::new(), all())),
        ("parts", 4, entries(Vec::new(), parts.clone())),
        (
            "parts of named",
            4,
            named(parts, every.clone(), Vec::new(), Vec::new()),
        ),
        ("runs", 9, named(all(), runs, Vec::new(), Vec::new())),
        ("named", 3, named(all(), every, Vec::new(), Vec::new())),
        (
            "lacks",
            4,
            named(all(), Vec::new(), ids.clone(), Vec::new()),
        ),
        ("rests", 4, named(all(), Vec::new(), Vec::new(), ids)),
    ])
}

/// Each thing is looked at so many times at the least, and no slice looks at
/// more than it may. So there are that many slices at the least, whatever is
/// long in the ask or in the reply.
#[test]
fn a_slice_looks_at_no_more_than_it_may() -> Outcome {
    // NOTE(ts): with many notes too, the parts are gone through so often that
    // one time less would not be seen.
    for (notes, is_of_parts) in [(MANY, false), (1, true)] {
        let (mut w, a, b) = world(notes)?;
        // It has nothing on its chain that an asker is told of whatever it asks.
        let entry = w.mesh.write(b, w.project, "note", "title", b"one")?;
        w.mesh.deliver(a, &entry)?;
        let chain = ChainId::of(&w.mesh.key(a)?.public(), &w.project);
        for (name, times, ask) in long_asks(w.project, chain)? {
            if name.starts_with("parts") != is_of_parts {
                continue;
            }
            for work in [10, 100] {
                let (_, slices) = in_slices(&mut w, (a, b), ask.encode(), work, |_, _| Ok(()))?;
                println!("{name}: {slices} slices of {work}");
                let least = MANY.saturating_mul(times) / work;
                assert!(
                    slices >= least,
                    "{name}: {slices} slices of {work}, not {least}"
                );
            }
        }
    }
    Ok(())
}

/// A node that is on no list, with a grant of each of two notes.
struct Case {
    w: World,
    a: Who,
    reader: Who,
    grants: [Entry; 2],
    /// The write of each of those notes.
    writes: [EntryId; 2],
    /// Two asks for both, by what is missing and by name.
    asks: [Vec<u8>; 2],
}

const MINE: [&str; 2] = ["note 3", "note 7"];

fn reader() -> Outcome<Case> {
    let (mut w, a, _) = world(20)?;
    let root = w.project;
    let reader = w.mesh.start("reader")?;
    w.join(reader)?;
    let mut grants = Vec::new();
    let mut writes = Vec::new();
    for entity in MINE {
        grants.push(w.mesh.grant(a, root, reader, entity)?);
        let entry = w.mesh.write(a, root, entity, "title", b"two")?;
        writes.push(entry.header().id());
    }
    let parts = MINE.map(one).to_vec();
    w.mesh.node_mut(reader)?.want(root, parts.clone())?;
    let source = w.mesh.key(a)?.public();
    let node = w.mesh.node(reader)?;
    let mut walk = node.walk(root, source)?;
    let newer = node.ask(&mut walk, SPACE)?.ok_or("no ask")?;
    let named = Ask::Named {
        root,
        parts,
        places: true,
        runs: vec![(
            ChainId::of(&source, &root),
            vec![(Sequence::FIRST, Sequence::LAST)],
        )],
        lacks: writes.clone(),
        rests: Vec::new(),
    };
    Ok(Case {
        w,
        a,
        reader,
        grants: <[Entry; 2]>::try_from(grants).map_err(|_| "two of them")?,
        writes: <[EntryId; 2]>::try_from(writes).map_err(|_| "two of them")?,
        asks: [newer, named.encode()],
    })
}

/// Which of `ids` a reply gives whole. `None` when it says nothing.
fn gives(reply: &Reply, ids: &[EntryId; 2]) -> Outcome<Option<[bool; 2]>> {
    let (Reply::Entries { entries, .. } | Reply::Named { entries, .. }) = reply else {
        return Ok(None);
    };
    let mut gives = [false; 2];
    for bytes in entries {
        let entry = Unverified::decode(bytes)?;
        for (has, id) in gives.iter_mut().zip(ids) {
            *has |= entry.is_full() && entry.header().id() == *id;
        }
    }
    Ok(Some(gives))
}

/// One of two rights ends after each slice in turn, and then the other one. What
/// is given is judged by what is left at the last slice, though the reply held
/// the rest already.
#[test]
fn a_right_that_ends_between_two_slices_is_heeded_by_the_next() -> Outcome {
    for kind in 0..2 {
        let mut had_both = 0;
        for ends in 1..500 {
            let mut case = reader()?;
            let ask = case.asks.get(kind).ok_or("no such ask")?.clone();
            let (root, a) = (case.w.project, case.a);
            let mut left = 2;
            let (reply, slices) = in_slices(&mut case.w, (a, case.reader), ask, 1, |w, slices| {
                for (at, grant) in case.grants.iter().enumerate() {
                    if slices == ends + at * 3 {
                        w.mesh.remove(a, root, grant, grant)?;
                        left -= 1;
                    }
                }
                Ok(())
            })?;
            let given = gives(&reply, &case.writes)?;
            let expected = match left {
                0 => None,
                1 => Some([false, true]),
                _ => Some([true, true]),
            };
            assert_eq!(given, expected, "ask {kind}, after {ends} of {slices}");
            if left == 2 {
                had_both += 1;
                break;
            }
        }
        assert_eq!(had_both, 1);
    }
    Ok(())
}

/// The source loses its own right after each slice in turn. Then it passes on no
/// more of what others wrote, though the reply held that already.
#[test]
fn a_right_of_the_source_that_ends_between_two_slices_is_heeded_too() -> Outcome {
    for ends in 1..500 {
        let mut case = reader()?;
        let (root, a, source) = (case.w.project, case.a, case.reader);
        case.w.mesh.walk(a, source, root)?;
        let parts = MINE.map(one).to_vec();
        let ask = Ask::Entries {
            root,
            bare: false,
            after: None,
            until: None,
            tips: Vec::new(),
            parts,
        };
        let mut left = 2;
        let (reply, slices) = in_slices(&mut case.w, (source, a), ask.encode(), 1, |w, slices| {
            for (at, grant) in case.grants.iter().enumerate() {
                if slices == ends + at * 3 {
                    let removal = w.mesh.remove(a, root, grant, grant)?;
                    w.mesh.deliver(source, &removal)?;
                    left -= 1;
                }
            }
            Ok(())
        })?;
        let given = gives(&reply, &case.writes)?.unwrap_or_default();
        let expected = [left == 2, left >= 1];
        assert_eq!(given, expected, "after {ends} of {slices}");
        if left == 2 {
            assert!(ends > 5, "{ends}");
            return Ok(());
        }
    }
    Err("the answer takes too many slices".into())
}

/// Many parts, and one more that is of all that an entity contains. To find what
/// an entry is contained in is done once and kept, however few of the parts one
/// slice gets through.
#[test]
fn a_part_of_what_an_entity_contains_makes_no_answer_long() -> Outcome {
    for depth in [1, 5, 300] {
        let (mut w, [a, b]) = World::pair()?;
        w.mesh.unaudited = true;
        let root = w.project;
        let mut path = String::from("d");
        for _ in 0..depth {
            w.mesh.write(a, root, &path, "title", b"x")?;
            path.push_str("/e");
        }
        for at in 0..100 {
            w.mesh
                .write(a, root, &format!("{path}{at}"), "title", b"x")?;
        }
        let entity = |id: &str| EntityRef {
            ty: note().plain(),
            id: id.into(),
        };
        let mut given = Vec::new();
        for under in ["zz", "d"] {
            let mut slices = Vec::new();
            for extra in [None, Some(Part::Under(entity(under)))] {
                let mut parts: Vec<_> = (0..MANY).map(|at| one(&format!("other {at}"))).collect();
                parts.extend(extra);
                let ask = Ask::Entries {
                    root,
                    bare: false,
                    after: None,
                    until: None,
                    tips: Vec::new(),
                    parts,
                };
                let (reply, count) = in_slices(&mut w, (a, b), ask.encode(), 200, |_, _| Ok(()))?;
                slices.push(count);
                given.push(gives_whole(&reply)?);
            }
            println!("depth {depth}, under {under}: {slices:?} slices");
            let [without, with] = slices.as_slice() else {
                return Err("two".into());
            };
            // Each container is looked up once.
            assert!(
                *with <= without + without / 4 + depth / 20,
                "depth {depth}: {slices:?}"
            );
        }
        // All that is under the first one is given, and else nothing of them.
        let [none, outside, again, all] = given.as_slice() else {
            return Err("four".into());
        };
        assert_eq!((none, again), (outside, outside));
        assert_eq!(*all, none + 100 + depth, "depth {depth}");
    }
    Ok(())
}

/// How many entries a reply gives whole.
fn gives_whole(reply: &Reply) -> Outcome<usize> {
    let Reply::Entries { entries, .. } = reply else {
        return Err("another reply".into());
    };
    let mut count = 0_usize;
    for bytes in entries {
        if Unverified::decode(bytes)?.is_full() {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}

/// Long names are looked at for what they are. A part with one takes as much of a
/// slice as its bytes do.
#[test]
fn a_part_with_a_long_name_costs_what_it_is_long() -> Outcome {
    let (mut w, a, b) = world(1)?;
    let mut all = Vec::new();
    for len in [10, 20 << 10] {
        let name = "x".repeat(len);
        let parts = (0..200).map(|at| one(&format!("{at}{name}"))).collect();
        let ask = Ask::Entries {
            root: w.project,
            bare: false,
            after: None,
            until: None,
            tips: Vec::new(),
            parts,
        };
        let (_, slices) = in_slices(&mut w, (a, b), ask.encode(), 100, |_, _| Ok(()))?;
        all.push(slices);
    }
    println!("{all:?} slices");
    // They are gone through three times, and each has twenty things in it.
    let [short, long] = all.as_slice() else {
        return Err("two".into());
    };
    assert!(*short < 20 && *long > 3 * 200 * 20 / 100, "{all:?}");
    Ok(())
}

/// The program says again what is to be copied, after every slice. As long as that
/// is the same the answer goes on.
#[test]
fn a_program_that_wants_the_same_again_holds_up_no_answer() -> Outcome {
    let (mut w, a, b) = world(20)?;
    let root = w.project;
    let chain = ChainId::of(&w.mesh.key(a)?.public(), &root);
    w.mesh.node_mut(a)?.want(root, [one("note 1"), Part::All])?;
    for (name, _, ask) in long_asks(root, chain)? {
        let ask = ask.encode();
        let (quiet, alone) = in_slices(&mut w, (a, b), ask.clone(), 50, |_, _| Ok(()))?;
        let (reply, slices) = in_slices(&mut w, (a, b), ask, 50, |w, _| {
            w.mesh.node_mut(a)?.want(root, [one("note 1"), Part::All])?;
            Ok(())
        })?;
        assert_eq!((says(&reply), slices), (says(&quiet), alone), "{name}");
    }
    Ok(())
}

/// What is looked at again counts once in what a reply takes. So one that began
/// again for what the source is to copy says as much as any other.
#[test]
fn an_answer_that_begins_again_says_no_less() -> Outcome {
    let (mut w, [writer, source]) = World::pair()?;
    w.mesh.unaudited = true;
    let root = w.project;
    w.mesh.node_mut(source)?.want(root, [Part::All])?;
    // Each second one is outside of all the parts, and begins a run of each.
    for at in 0..60 {
        let entity = format!("note {}", at % 2 * 100);
        w.mesh.write(writer, root, &entity, "title", b"one")?;
    }
    w.mesh.walk(writer, source, root)?;
    let parts: Vec<_> = (0..90).map(|at| one(&format!("note {at}"))).collect();
    let chain = ChainId::of(&w.mesh.key(writer)?.public(), &root);
    let ask = Ask::Named {
        root,
        parts,
        places: false,
        runs: vec![(chain, vec![(Sequence::FIRST, Sequence::LAST)])],
        lacks: Vec::new(),
        rests: Vec::new(),
    }
    .encode();
    let asker = w.mesh.key(writer)?.public();
    let mut all = Vec::new();
    for from in (0..400).step_by(3) {
        let (mut serving, mut slices) = (Serving::new(ask.clone(), 12_000), 0);
        let reply = loop {
            let node = w.mesh.node_mut(source)?;
            match node.serve_some(&asker, serving, 20)? {
                Slice::Done(reply, _) => break Reply::decode(&reply)?,
                Slice::More(more) => serving = more,
            }
            slices += 1;
            // The first time it is left alone.
            if from > 0 && (from..from + 3).contains(&slices) {
                let other = one(&format!("other {from} {slices}"));
                node.want(root, [Part::All, other])?;
            }
        };
        let Reply::Named { done, .. } = reply else {
            return Err("another reply".into());
        };
        all.push(done);
        if from > slices {
            break;
        }
    }
    println!("{all:?}");
    assert!((10..40).contains(&all.len()), "{}", all.len());
    let alone = all.first().copied().ok_or("one")?;
    assert!((3..55).contains(&alone), "{alone}");
    assert!(all.iter().all(|done| *done == alone), "{all:?}");
    Ok(())
}

/// A reply is full once the last chain that fits is given, and says nothing of
/// the ones after that. Each of those would be a head more.
#[test]
fn a_full_reply_names_no_more_heads() -> Outcome {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.unaudited = true;
    let root = w.project;
    let mut chains = Vec::new();
    for at in 0..12 {
        let writer = w.mesh.start(&format!("writer {at}"))?;
        w.join(writer)?;
        let entity = format!("note {at}");
        let grant = w.mesh.grant(a, root, writer, &entity)?;
        let draft = relaxed(&entity, "title", &[7; 5_000])?;
        let entry = w.mesh.write_under(writer, &grant, root, &draft)?;
        w.mesh.deliver(a, &entry)?;
        chains.push(entry.header().chain());
    }
    // The first one after its own has one entry, which is longer than the reply
    // may be. Of the others the asker lists only what nobody has.
    let own = ChainId::of(&w.mesh.key(a)?.public(), &root);
    chains.push(own);
    chains.sort_unstable();
    let first = usize::from(chains.first() == Some(&own));
    let after = first.checked_sub(1).and_then(|at| chains.get(at)).copied();
    let mut tips = Vec::new();
    for (at, chain) in chains.iter().enumerate().skip(first + 1) {
        tips.push((*chain, unknown(at)?));
    }
    let ask = Ask::Entries {
        root,
        bare: false,
        after,
        until: None,
        tips,
        parts: vec![Part::All],
    };
    let asker = w.mesh.key(b)?.public();
    let mut given = Vec::new();
    for space in [1_000, SPACE] {
        let reply = w.mesh.node_mut(a)?.serve(&asker, &ask.encode(), space)?;
        let Reply::Entries {
            entries,
            heads,
            more,
            ..
        } = Reply::decode(&reply)?
        else {
            return Err("another reply".into());
        };
        given.push((entries.len(), heads.len(), more));
    }
    assert_eq!(given, [(1, 0, true), (1, chains.len() - 1 - first, false)]);
    Ok(())
}

/// The source writes after each slice. The reply is taken for what it is, and
/// nothing that came meanwhile is taken for given.
#[test]
fn what_arrives_between_two_slices_is_not_missed() -> Outcome {
    for work in [1, 3, 17, 60] {
        let (mut w, a, b) = world(60)?;
        let root = w.project;
        let source = w.mesh.key(a)?.public();
        let mut walk = w.mesh.node(b)?.walk(root, source)?;
        let mut written = 0;
        while let Some(ask) = w.mesh.node(b)?.ask(&mut walk, SPACE)? {
            let (reply, _) = in_slices(&mut w, (a, b), ask, work, |w, _| {
                if written < 200 {
                    written += 1;
                    let entity = format!("note {}", written % 90);
                    w.mesh.write(a, root, &entity, "title", b"later")?;
                }
                Ok(())
            })?;
            w.mesh.node_mut(b)?.take_reply(&mut walk, &reply.encode())?;
            w.mesh.audited(b)?;
        }
        assert!(written > 0, "nothing came between slices of {work}");
        assert!(walk.end().is_some());
        // What the walk did not bring, the next one does.
        w.mesh.walk(a, b, root)?;
        let [here, there] = [a, b].map(|who| w.mesh.node(who).map(|n| n.list(root, &Part::All)));
        assert_eq!(here??.value, there??.value, "slices of {work}");
    }
    Ok(())
}

/// Nothing is said on what a journal did not take.
#[test]
fn a_journal_that_fails_between_two_slices_ends_the_answer() -> Outcome {
    let (mut w, a, b) = world(50)?;
    let root = w.project;
    let source = w.mesh.key(a)?.public();
    let mut walk = w.mesh.node(b)?.walk(root, source)?;
    let ask = w.mesh.node(b)?.ask(&mut walk, SPACE)?.ok_or("no ask")?;
    let failed = in_slices(&mut w, (a, b), ask, 5, |w, slices| {
        if slices == 3 {
            w.mesh.fail_after(a, Some(0), false)?;
            assert!(w.mesh.write(a, root, "note 1", "title", b"two").is_err());
        }
        assert!(slices <= 3, "it went on");
        Ok(())
    });
    assert!(failed.is_err());
    Ok(())
}

/// What a source holds of a project, and what is asked of it, by `dice`.
struct Partial {
    w: World,
    /// It copies some parts of what the two others write.
    source: Who,
    asker: Who,
    asks: [Vec<u8>; 2],
    /// What it is to copy from then on.
    later: Vec<Part>,
}

const NOTES: u64 = 3;

struct Dice(u64);

impl Dice {
    const fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        (mixed ^ (mixed >> 31)).checked_rem(bound).unwrap_or(0)
    }

    fn between(&mut self, least: u64, most: u64) -> u64 {
        let more = self.below(most.saturating_sub(least).saturating_add(1));
        least.saturating_add(more)
    }
}

fn partial(dice: &mut Dice) -> Outcome<Partial> {
    let these = |dice: &mut Dice, most: u64| {
        let count = dice.between(1, most);
        let some = (0..count).map(|_| EntityRef {
            ty: note().plain(),
            id: format!("note {}", dice.below(NOTES)).into(),
        });
        Part::These(some.collect())
    };
    let parts = |dice: &mut Dice, is_ask: bool| -> Vec<Part> {
        let count = dice.between(1, 3);
        (0..count)
            .map(|_| match dice.below(6) {
                0..=2 if !is_ask => one(&format!("note {}", dice.below(NOTES))),
                3 if !is_ask => Part::Of(Scope::Type(note().plain())),
                _ => these(dice, NOTES),
            })
            .collect()
    };
    let (mut w, [asker, other, source]) = World::trio()?;
    w.mesh.unaudited = true;
    let root = w.project;
    let mut wants = parts(dice, false);
    w.mesh.node_mut(source)?.want(root, wants.clone())?;
    // It learns who may read what, and that is judged here before it is asked.
    w.mesh.walk(asker, source, root)?;
    for at in 0..8 {
        let by = if dice.below(2) == 0 { asker } else { other };
        let entity = format!("note {}", dice.below(NOTES));
        w.mesh.write(by, root, &entity, "title", &[at])?;
        if dice.below(4) == 0 {
            w.mesh.walk(by, source, root)?;
        }
    }
    if dice.below(2) == 0 {
        w.mesh.walk(asker, source, root)?;
    }
    if dice.below(2) == 0 {
        wants.extend(parts(dice, false));
        w.mesh.node_mut(source)?.want(root, wants.clone())?;
    }
    let named = if dice.below(2) == 0 {
        wants.clone()
    } else {
        parts(dice, true)
    };
    let every = vec![(Sequence::FIRST, Sequence::LAST)];
    let mut runs = Vec::new();
    for by in [asker, other] {
        runs.push((ChainId::of(&w.mesh.key(by)?.public(), &root), every.clone()));
    }
    runs.sort_unstable();
    let newer = Ask::Entries {
        root,
        bare: false,
        after: None,
        until: None,
        tips: Vec::new(),
        parts: named.clone(),
    };
    let named = Ask::Named {
        root,
        parts: named,
        places: true,
        runs,
        lacks: Vec::new(),
        rests: Vec::new(),
    };
    let later = if dice.below(4) == 0 {
        parts(dice, false)
    } else {
        // It leaves out some.
        wants.retain(|_| dice.below(2) == 0);
        wants
    };
    Ok(Partial {
        w,
        source,
        asker,
        asks: [newer.encode(), named.encode()],
        later,
    })
}

/// Each thing that a reply says, by itself.
fn says(reply: &Reply) -> BTreeSet<String> {
    let mut says = BTreeSet::new();
    match reply {
        Reply::Nothing => {}
        Reply::Entries {
            entries,
            walked,
            heads,
            ..
        } => {
            says.extend(entries.iter().map(|entry| format!("entry {entry:?}")));
            says.extend(walked.iter().map(|place| format!("walked {place}")));
            says.extend(heads.iter().map(|head| format!("head {head:?}")));
        }
        Reply::Named {
            entries,
            outside,
            labels,
            ..
        } => {
            says.extend(entries.iter().map(|entry| format!("entry {entry:?}")));
            for (what, counts) in outside
                .iter()
                .map(|(place, counts)| (format!("outside {place}"), counts))
                .chain(
                    labels
                        .iter()
                        .map(|(label, counts)| (format!("label {label:?}"), counts)),
                )
            {
                for (from, to) in counts {
                    says.extend((*from..=*to).map(|count| format!("{what} {count}")));
                }
            }
        }
    }
    says
}

/// The source is told to copy something else after one of the slices. So what it
/// noted of its parts is of others then. What it says is what it would say at
/// once, before that or after it. Each thing that both of these say is in it, and
/// nothing that neither of them says.
#[test]
fn a_source_that_copies_something_else_from_a_slice_on_says_nothing_wrong() -> Outcome {
    let mut changed = 0_u64;
    let count = match std::env::var("MYKO_HISTORIES") {
        Ok(count) => count.parse()?,
        Err(_) => 4_000,
    };
    // In the last one a chain would be passed over that has an unexplained header.
    for seed in (0..count).chain([36_300]) {
        let ends = Dice::new(seed).between(1, 30);
        let mut replies = Vec::new();
        for at in [None, Some(0), usize::try_from(ends).ok()] {
            let mut case = partial(&mut Dice::new(seed))?;
            let kind = usize::try_from(seed % 2)?;
            let ask = case.asks.get(kind).ok_or("no such ask")?.clone();
            let (root, source) = (case.w.project, case.source);
            let mut later = Some(case.later);
            if at == Some(0) {
                case.w
                    .mesh
                    .node_mut(source)?
                    .want(root, later.take().unwrap_or_default())?;
            }
            let work = if at.is_some_and(|at| at > 0) {
                1
            } else {
                usize::MAX
            };
            let (reply, _) =
                in_slices(&mut case.w, (source, case.asker), ask, work, |w, slices| {
                    if Some(slices) == at {
                        changed += 1;
                        w.mesh
                            .node_mut(source)?
                            .want(root, later.take().unwrap_or_default())?;
                    }
                    Ok(())
                })?;
            assert!(reply != Reply::Nothing, "seed {seed}");
            replies.push(says(&reply));
        }
        let [before, after, sliced] = &replies[..] else {
            return Err("three replies".into());
        };
        let missing: Vec<_> = before
            .intersection(after)
            .filter(|said| !sliced.contains(*said))
            .collect();
        let wrong: Vec<_> = sliced
            .iter()
            .filter(|said| !before.contains(*said) && !after.contains(*said))
            .collect();
        assert!(
            missing.is_empty() && wrong.is_empty(),
            "seed {seed}, after {ends}: not {missing:?}, but {wrong:?}"
        );
    }
    println!("{changed} changes in the middle");
    assert!(changed > count / 2, "{changed}");
    Ok(())
}

/// A chain is forked after one of the slices. Numbers past the fork are of either
/// branch then, so an answer by number ends there. Of each before that it
/// gives the entry or says that it is outside.
#[test]
fn a_chain_that_is_forked_between_two_slices_is_spoken_of_to_the_fork() -> Outcome {
    for after in 1..200_u8 {
        let (mut w, [writer, source]) = World::pair()?;
        w.mesh.unaudited = true;
        let root = w.project;
        w.mesh.node_mut(source)?.want(root, [Part::All])?;
        // The first one is the founding.
        let mut right = vec![(0, false)];
        let mut twin = writer;
        for at in 0..20 {
            if at == 8 {
                twin = w.mesh.clone_machine(writer)?;
            }
            let entity = format!("note {}", at % 3);
            let entry = w.mesh.write(writer, root, &entity, "title", b"one")?;
            let number = entry.header().number().ok_or("a number")?.get();
            right.push((number.saturating_sub(1), at % 3 == 1));
        }
        w.mesh.walk(writer, source, root)?;
        let other = w.mesh.write(twin, root, "note 1", "title", &[after])?;
        let chain = ChainId::of(&w.mesh.key(writer)?.public(), &root);
        let ask = Ask::Named {
            root,
            parts: vec![one("note 1")],
            places: true,
            runs: vec![(chain, vec![(Sequence::FIRST, Sequence::LAST)])],
            lacks: Vec::new(),
            rests: Vec::new(),
        };
        let mut is_forked = false;
        let ask = ask.encode();
        let (reply, _) = in_slices(&mut w, (source, writer), ask, 1, |w, slices| {
            if slices == usize::from(after) {
                w.mesh.deliver(source, &other)?;
                is_forked = true;
            }
            Ok(())
        })?;
        let Reply::Named {
            entries, outside, ..
        } = reply
        else {
            return Err(format!("after {after}: {reply:?}").into());
        };
        let mut said = Vec::new();
        for bytes in &entries {
            let number = Unverified::decode(bytes)?
                .header()
                .number()
                .ok_or("a number")?
                .get();
            said.push((number.saturating_sub(1), true));
        }
        for (from, to) in outside.iter().flat_map(|(_, counts)| counts) {
            said.extend((*from..=*to).map(|count| (count, false)));
        }
        said.sort_unstable();
        assert!(right.starts_with(&said), "after {after}: {said:?}");
        if !is_forked {
            assert_eq!(said, right);
            assert!(after > 10, "{after}");
            return Ok(());
        }
    }
    Err("the answer takes too many slices".into())
}

/// A source noted that an entry is outside of one part. It takes another part to
/// copy, which has that entry in it, and drops it after one of the slices. It
/// never says that the entry is outside of that one.
#[test]
fn what_is_noted_of_one_part_is_not_said_of_another() -> Outcome {
    let these = |ids: [&str; 2]| {
        let entity = |id: &str| EntityRef {
            ty: note().plain(),
            id: id.into(),
        };
        Part::These(ids.map(entity).into())
    };
    let (dropped, kept) = (these(["note 0", "note 1"]), these(["note 1", "note 2"]));
    for after in 1..200 {
        let (mut w, [writer, source]) = World::pair()?;
        w.mesh.unaudited = true;
        let root = w.project;
        let entry = w.mesh.write(writer, root, "note 0", "title", b"one")?;
        let number = entry.header().number().ok_or("a number")?;
        w.mesh.node_mut(source)?.want(root, [kept.clone()])?;
        w.mesh.walk(writer, source, root)?;
        let both = [dropped.clone(), kept.clone()];
        w.mesh.node_mut(source)?.want(root, both)?;
        let ask = |part: &Part| {
            let ask = Ask::Named {
                root,
                parts: vec![part.clone()],
                places: false,
                runs: vec![(entry.header().chain(), vec![(number, number)])],
                lacks: Vec::new(),
                rests: Vec::new(),
            };
            ask.encode()
        };
        let is_outside = |reply: Reply| match reply {
            Reply::Named { outside, .. } => Ok(!outside.is_empty()),
            _ => Err("another reply"),
        };
        let (reply, _) = in_slices(&mut w, (source, writer), ask(&kept), 1, |_, _| Ok(()))?;
        assert!(is_outside(reply)?, "it is noted of the one");
        let mut is_dropped = false;
        let (reply, _) = in_slices(&mut w, (source, writer), ask(&dropped), 1, |w, slices| {
            if slices == after {
                is_dropped = true;
                w.mesh.node_mut(source)?.want(root, [kept.clone()])?;
            }
            Ok(())
        })?;
        assert!(!is_outside(reply)?, "after {after}");
        if !is_dropped {
            assert!(after > 5, "{after}");
            return Ok(());
        }
    }
    Err("the answer takes too many slices".into())
}

/// What happens to a browser sign-in at the source while it answers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Happens {
    /// What states the sign-in arrives. Until then the chain of the browser
    /// counts for nobody.
    SignsIn,
    /// The person signs out, in the browser.
    SignsOut,
    /// A voter of the owner ends the sign-in.
    IsRemoved,
    /// Its time is over.
    Expires,
}

/// A source that holds the writes of a browser under the owner's root, and a
/// node that wants all of that root and holds none.
struct Signing {
    w: World,
    from: Who,
    to: Who,
    /// The root that is walked.
    home: Root,
    session: Session,
    writes: [Entry; 2],
    /// What happens, when that is an entry.
    comes: Option<Entry>,
}

/// Until its last entry `comes`, the source holds all the rest. `browsers`
/// others signed in before and wrote something. So the chain of this one lies
/// elsewhere among the chains for each number of them, and a reply can end
/// between it and the chain that states its sign-in.
fn signing(happens: Happens, browsers: usize) -> Outcome<Signing> {
    let (mut w, [a, edge, third]) =
        World::with([("a", EVERY_ROLE), ("b", EVERY_ROLE), ("c", EVERY_ROLE)])?;
    w.mesh.unaudited = true;
    let home = Root::Principal(w.owner);
    let level = w.mesh.raise(a, home, &[(&*note().package, 1)])?;
    for who in [edge, third] {
        w.mesh.deliver(who, &level)?;
    }
    for at in 0..browsers {
        let other = w.mesh.session(edge, w.owner, &[(home, note())])?;
        let draft = relaxed(&format!("other {at}"), "title", &[7; 900])?;
        let write = w.mesh.session_write(&other, home, &draft)?;
        w.mesh.deliver(edge, &write)?;
    }
    let session = w.mesh.session(edge, w.owner, &[(home, note())])?;
    // The edge holds all of it. The source learns what it holds by a walk.
    let mut writes = Vec::new();
    for id in ["n", "m"] {
        let write = w
            .mesh
            .session_write(&session, home, &relaxed(id, "title", b"n")?)?;
        assert_eq!(w.mesh.deliver(edge, &write)?, Verdict::Accepted);
        writes.push(write);
    }
    let removal = Removal::new(
        Removed::Statement(session.statement.header().id()),
        Vec::new(),
    )
    .ok_or("an end")?;
    let removal = Statement::Removal(removal);
    let comes = match happens {
        Happens::SignsIn => Some(session.statement.clone()),
        Happens::SignsOut => {
            let out = Content::Statement(Box::new(removal));
            Some(w.mesh.forge_in_session(&session, home, &out)?)
        }
        Happens::IsRemoved => {
            // Only to have the statement of a voter that the source lacks.
            let voter = w.mesh.blank_twin(edge)?;
            w.mesh.node_mut(voter)?.want(home, [Part::All])?;
            w.mesh.walk(edge, voter, home)?;
            Some(w.mesh.node_mut(voter)?.state(home, removal)?)
        }
        Happens::Expires => None,
    };
    let records: Vec<_> = w
        .mesh
        .node(edge)?
        .journal()
        .records()
        .map(|record| record.delivery().clone())
        .collect();
    // The first entry of a chain may come after another one of it.
    for delivery in records.iter().chain(&records) {
        if let Delivery::Full(entry) = delivery
            && comes.as_ref() != Some(entry)
        {
            w.mesh.deliver(a, entry)?;
        }
    }
    let is_accepted = w
        .mesh
        .node(a)?
        .standing_of(&writes.first().ok_or("a write")?.header().id())?
        .is_some_and(|standing| standing.verdict == Verdict::Accepted);
    assert_eq!(is_accepted, happens != Happens::SignsIn);
    let to = w.mesh.blank_twin(third)?;
    w.mesh.node_mut(to)?.want(home, [Part::All])?;
    Ok(Signing {
        w,
        from: a,
        to,
        home,
        session,
        writes: <[Entry; 2]>::try_from(writes).map_err(|_| "two of them")?,
        comes,
    })
}

impl Signing {
    /// Walks with replies in slices of `work`, and does `between` after so many
    /// of them in all. Answers how the walk ended and how many there were.
    fn walk(
        &mut self,
        (space, work): (usize, usize),
        mut between: impl FnMut(&mut Self, usize) -> Outcome,
    ) -> Outcome<(End, usize)> {
        let (source, asker) = (
            self.w.mesh.node(self.from)?.key(),
            self.w.mesh.node(self.to)?.key(),
        );
        let mut walk = self.w.mesh.node(self.to)?.walk(self.home, source)?;
        let mut slices = 0_usize;
        while let Some(ask) = self.w.mesh.node(self.to)?.ask(&mut walk, space)? {
            let mut serving = Serving::new(ask, space);
            let reply = loop {
                let source = self.w.mesh.node_mut(self.from)?;
                let slice = source.serve_some(&asker, serving, work)?;
                slices = slices.saturating_add(1);
                between(self, slices)?;
                match slice {
                    Slice::Done(reply, _) => break reply,
                    Slice::More(more) => serving = more,
                }
            };
            self.w
                .mesh
                .node_mut(self.to)?
                .take_reply(&mut walk, &reply)?;
        }
        Ok((walk.end().ok_or("it did not end")?, slices))
    }

    fn happens(&mut self) -> Outcome {
        if let Some(entry) = self.comes.clone() {
            let taken = self.w.mesh.deliver(self.from, &entry)?;
            assert_eq!(taken, Verdict::Accepted);
        } else {
            let day = 24 * 3_600_000;
            let now = self.w.mesh.now().0.saturating_add(day);
            self.w.mesh.set_now(now);
            for who in [self.from, self.to] {
                self.w.mesh.node_mut(who)?.expire()?;
            }
        }
        Ok(())
    }

    /// Has the walks go on with the project. The key of the browser signs two
    /// entries with one number there, and the source is given both. The asker
    /// learns all that the source knows of sign-ins until now.
    fn moved_to_the_project(&mut self) -> Outcome<[Entry; 2]> {
        assert_eq!(
            self.walk((SPACE, usize::MAX), |_, _| Ok(()))?.0,
            End::Through
        );
        let project = self.w.project;
        let place = self
            .w
            .mesh
            .next_place(self.from, &self.session.key, project)?;
        let key = self.w.mesh.session_key(&self.session)?;
        let mut twins = Vec::new();
        for title in [b"1", b"2"] {
            let draft = relaxed("n", "title", title)?;
            let mut change = self.w.mesh.change(self.from, self.w.owner, draft)?;
            change.writer = NodeId::of_first_key(&self.session.key);
            let content = Content::Change(Box::new(change));
            let twin = self
                .w
                .mesh
                .forge_with_key(&key, self.from, place, &content)?;
            self.w.mesh.deliver(self.from, &twin)?;
            twins.push(twin);
        }
        self.home = project;
        self.w.mesh.node_mut(self.to)?.want(project, [Part::All])?;
        Ok(<[Entry; 2]>::try_from(twins).map_err(|_| "two of them")?)
    }

    fn is_whole(&self, who: Who, entry: &Entry) -> Outcome<bool> {
        let record = self
            .w
            .mesh
            .node(who)?
            .journal()
            .entry(&entry.header().id())?;
        Ok(record.is_some_and(|record| matches!(record.delivery(), Delivery::Full(_))))
    }

    /// How each write stands at `who`.
    fn stand(&self, who: Who) -> Outcome<Vec<Option<Verdict>>> {
        let node = self.w.mesh.node(who)?;
        self.writes
            .iter()
            .map(|write| {
                let standing = node.standing_of(&write.header().id())?;
                Ok(standing.map(|standing| standing.verdict))
            })
            .collect()
    }
}

/// A sign-in, a sign-out, an end by a voter and an expiry each arrive at the
/// source after each slice of a walk in turn, within a reply and between two.
///
/// A walk that ends `Through` with no gap has missed nothing that it could name.
/// A node that holds the sign-in holds what was written in it, and one that holds
/// an end judges by it. What came at the source after its place was passed may be
/// missing, with all that only it made count. The next walk brings it.
#[test]
fn a_sign_in_that_begins_or_ends_between_two_slices_leaves_nothing_out_unsaid() -> Outcome {
    for happens in [
        Happens::SignsIn,
        Happens::SignsOut,
        Happens::IsRemoved,
        Happens::Expires,
    ] {
        let (mut without, mut with, mut open) = (0_u32, 0_u32, 0_u32);
        let mut wrong = Vec::new();
        for browsers in 0..4 {
            for space in [2_500, SPACE] {
                let mut at = 1;
                loop {
                    let mut case = signing(happens, browsers)?;
                    let (end, slices) = case.walk((space, 1), |case, slices| {
                        if slices == at { case.happens() } else { Ok(()) }
                    })?;
                    if at > slices {
                        break;
                    }
                    let name = format!(
                        "{happens:?} after {at} of {slices} in {space}, beside {browsers}: {end:?}"
                    );
                    let gaps = case.w.mesh.node(case.to)?.gaps(&case.home, &Part::All)?;
                    let holds = [
                        case.is_whole(case.to, &case.session.statement)?,
                        case.is_whole(case.to, &case.writes[0])?,
                        case.is_whole(case.to, &case.writes[1])?,
                    ];
                    if end == End::Through && gaps.is_empty() {
                        // The sign-in and what it wrote come together.
                        if holds.iter().any(|has| *has != holds[0]) {
                            wrong.push(format!("{name}: holds {holds:?}"));
                        }
                        if holds[0] {
                            with += 1;
                        } else {
                            without += 1;
                        }
                        if let Some(comes) = case.comes.clone()
                            && !case.is_whole(case.to, &comes)?
                        {
                            assert!(!holds[0] || happens != Happens::SignsIn, "{name}");
                        } else if case.stand(case.to)? != case.stand(case.from)? {
                            wrong.push(format!("{name}: stands otherwise"));
                        }
                    } else {
                        open += 1;
                    }
                    // The next one has all of it.
                    let mut again = 0;
                    while case.walk((SPACE, usize::MAX), |_, _| Ok(()))?.0 != End::Through {
                        again += 1;
                        assert!(again < 3, "{name}");
                    }
                    assert_eq!(
                        case.stand(case.to)?,
                        case.stand(case.from)?,
                        "{name}, again"
                    );
                    let gaps = case.w.mesh.node(case.to)?.gaps(&case.home, &Part::All)?;
                    assert_eq!(gaps, [], "{name}, again");
                    at += 1;
                }
            }
        }
        println!("{happens:?}: {without} without it, {with} with it, {open} not complete");
        assert!(with > 0);
        assert_eq!(wrong, Vec::<String>::new());
    }
    Ok(())
}

/// The key of a browser signed two entries with one number under a thing that
/// its sign-in does not reach. That ends the sign-in under every root, so a walk
/// of the thing has to bring both. The source gives neither before it knows of
/// the sign-in, and here it learns of it in the middle of that walk, as the
/// asker does.
#[test]
fn a_fork_under_a_root_that_a_sign_in_does_not_reach_is_not_passed_over() -> Outcome {
    let mut through = 0_u32;
    for browsers in 0..4 {
        for space in [2_500, SPACE] {
            let mut at = 1;
            loop {
                let mut case = signing(Happens::SignsIn, browsers)?;
                let twins = case.moved_to_the_project()?;
                let (end, slices) = case.walk((space, 1), |case, slices| {
                    if slices == at {
                        case.happens()?;
                        let taken = case.w.mesh.deliver(case.to, &case.session.statement)?;
                        assert_eq!(taken, Verdict::Accepted);
                    }
                    Ok(())
                })?;
                if at > slices {
                    break;
                }
                let gaps = case.w.mesh.node(case.to)?.gaps(&case.home, &Part::All)?;
                if end == End::Through && gaps.is_empty() {
                    through += 1;
                    for twin in &twins {
                        assert!(
                            case.is_whole(case.to, twin)?,
                            "after {at} of {slices} in {space}, beside {browsers}"
                        );
                    }
                }
                at += 1;
            }
        }
    }
    assert!(through > 0);
    Ok(())
}
