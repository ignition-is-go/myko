//! An ask is answered in slices, and anything may happen between two of them.
//! How long one is, is counted in what is looked at and never in time.

#![allow(clippy::panic_in_result_fn, clippy::print_stdout)]

use myko_entry::{
    Ask, ChainId, Entry, EntryId, Keypair, Part, Reply, Sequence, Signer as _, Subject, Unverified,
};
use myko_node::{Serving, Slice};
use myko_proof_slice::{Outcome, Who, World, note};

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
        if slices > 1_000_000 {
            return Err("the answer does not end".into());
        }
    }
}

/// Each thing is looked at so many times at the least, and no slice looks at
/// more than it may. So there are that many slices at the least, whatever is
/// long in the ask or in the reply.
#[test]
fn a_slice_looks_at_no_more_than_it_may() -> Outcome {
    let (mut w, a, b) = world(MANY)?;
    let root = w.project;
    let chain = ChainId::of(&w.mesh.key(a)?.public(), &root);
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
    // The parts are read, sorted out, and held against what is found.
    for (name, times, ask) in [
        ("tips", 1, entries(tips, all())),
        ("given", 2, entries(Vec::new(), all())),
        ("parts", 3, entries(Vec::new(), parts.clone())),
        (
            "parts of named",
            3,
            named(parts, every.clone(), Vec::new(), Vec::new()),
        ),
        ("runs", 2, named(all(), runs, Vec::new(), Vec::new())),
        ("named", 2, named(all(), every, Vec::new(), Vec::new())),
        (
            "lacks",
            2,
            named(all(), Vec::new(), ids.clone(), Vec::new()),
        ),
        ("rests", 2, named(all(), Vec::new(), Vec::new(), ids)),
    ] {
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
        for ends in 1.. {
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
