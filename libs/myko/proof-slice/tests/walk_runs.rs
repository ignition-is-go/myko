//! A source that goes on by itself after a reply, and checks that others do:
//! both must come to what one ask at a time and one check at a time come to.

#![allow(clippy::panic_in_result_fn)]

use std::{
    cell::Cell,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use myko_entry::{Ask, Part, Reply, Signer as _, Subject, Unverified};
use myko_node::{End, Fault, Hands, Limits, Onward};
use myko_proof_slice::{Outcome, Who, World, note};

const ROOM: usize = 2000;

/// A source with many notes, and a node that wants them and holds none.
fn behind() -> Outcome<(World, Who, Who)> {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.unaudited = true;
    for note in 0..40 {
        w.mesh
            .write(a, w.project, &format!("note {note}"), "title", b"one")?;
    }
    w.mesh.node_mut(b)?.want(w.project, [Part::All])?;
    Ok((w, a, b))
}

#[test]
fn a_source_and_an_asker_find_the_same_next_ask() -> Outcome {
    let (mut w, a, b) = behind()?;
    let (source, asker) = (w.mesh.key(a)?.public(), w.mesh.key(b)?.public());
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    let first = w.mesh.node(b)?.ask(&mut walk, ROOM)?.ok_or("no ask")?;
    let ask = Ask::decode(&first)?;
    let (mut reply, mut next) = w.mesh.node_mut(a)?.serve_on(&asker, &ask.encode(), ROOM)?;
    let mut replies = 0;
    loop {
        w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
        let own = w.mesh.node(b)?.ask_on(&mut walk)?;
        assert_eq!(own, next.as_ref().map(Onward::digest), "after {replies}");
        // It is asked once.
        assert_eq!(w.mesh.node(b)?.ask_on(&mut walk)?, None);
        replies = i32::saturating_add(replies, 1);
        let Some(on) = next else { break };
        // It is what an ask for the same would have been answered with.
        let same = walk.asked_entries().encode();
        let answer = w.mesh.node_mut(a)?.serve(&asker, &same, ROOM)?;
        (reply, next) = w.mesh.node_mut(a)?.serve_next(&asker, on, ROOM)?;
        assert_eq!(reply, answer, "after {replies}");
    }
    assert!(replies > 5, "{replies}");
    let listed = |w: &World, who| -> Outcome<usize> {
        Ok(w.mesh.node(who)?.list(w.project, &Part::All)?.value.len())
    };
    assert_eq!(listed(&w, b)?, listed(&w, a)?);
    Ok(())
}

/// A reply holds more than there is room to read. What was not read is asked for
/// again, whether the source had more behind it or not. A walk that took such a
/// reply for the last one would call a copy complete that is not.
#[test]
fn a_reply_that_is_not_read_to_its_end_is_not_the_last_one() -> Outcome {
    for (space, has_more) in [(ROOM * 4, true), (1 << 20, false)] {
        let (mut w, a, b) = behind()?;
        let (source, asker) = (w.mesh.key(a)?.public(), w.mesh.key(b)?.public());
        let limits = Limits {
            reading: 6_000,
            ..Limits::default()
        };
        let mut walk = w.mesh.node(b)?.walk_within(w.project, source, limits)?;
        let mut replies = 0_usize;
        while let Some(ask) = w.mesh.node(b)?.ask(&mut walk, space)? {
            let (reply, next) = w.mesh.node_mut(a)?.serve_on(&asker, &ask, space)?;
            w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
            if replies == 0 {
                assert_eq!(next.is_some(), has_more);
                let held = w.mesh.node(b)?.list(w.project, &Part::All)?.value.len();
                assert!(held < 40, "the first reply was read to its end");
                // The source would go on after what this node did not read.
                assert_eq!(w.mesh.node(b)?.ask_on(&mut walk)?, None);
            }
            replies = replies.saturating_add(1);
            assert!(replies < 100, "the walk does not end");
        }
        assert_eq!(walk.end(), Some(End::Through));
        let held = w.mesh.node(b)?.list(w.project, &Part::All)?;
        assert_eq!((held.value.len(), held.gaps), (40, Vec::new()));
    }
    Ok(())
}

/// Each page is judged by all of the parts. An asker that names more of them than
/// a page has bytes gets that page, and has to ask for the next one.
#[test]
fn a_source_does_not_go_on_for_more_parts_than_a_page_is_long() -> Outcome {
    let (mut w, a, b) = behind()?;
    let (source, asker) = (w.mesh.key(a)?.public(), w.mesh.key(b)?.public());
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    let first = w.mesh.node(b)?.ask(&mut walk, ROOM)?.ok_or("no ask")?;
    for (count, goes_on) in [(1, true), (1_000, false)] {
        let mut ask = Ask::decode(&first)?;
        let Ask::Entries { parts, .. } = &mut ask else {
            return Err("another ask".into());
        };
        let one = |at| Part::subject(&note(), &Subject::Entity(format!("note {at}").into()));
        parts.extend((0..count).map(one));
        let (reply, next) = w.mesh.node_mut(a)?.serve_on(&asker, &ask.encode(), ROOM)?;
        assert!(matches!(
            Reply::decode(&reply)?,
            Reply::Entries { more: true, .. }
        ));
        assert_eq!(next.is_some(), goes_on, "{count} parts");
    }
    Ok(())
}

/// Another source brought the rest while a reply was on its way. What follows
/// on the reply would all be known, so this node asks for itself.
#[test]
fn what_came_from_elsewhere_ends_a_run() -> Outcome {
    let (mut w, a, b) = behind()?;
    let (source, asker) = (w.mesh.key(a)?.public(), w.mesh.key(b)?.public());
    let mut walk = w.mesh.node(b)?.walk(w.project, source)?;
    // The first ask of an empty node lists nothing. The second does.
    w.mesh.step(&mut walk, a, b, ROOM, |_| ())?;
    let ask = w.mesh.node(b)?.ask(&mut walk, ROOM)?.ok_or("no ask")?;
    let ask = Ask::decode(&ask)?;
    let (reply, next) = w.mesh.node_mut(a)?.serve_on(&asker, &ask.encode(), ROOM)?;
    assert!(next.is_some());
    w.mesh.walk(a, b, w.project)?;
    w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
    assert_eq!(w.mesh.node(b)?.ask_on(&mut walk)?, None);
    Ok(())
}

/// The last reply again and again. Both ends agree on what is asked next, so
/// only what each reply costs ends such a run.
#[test]
fn a_run_that_brings_nothing_costs_what_its_replies_cost() -> Outcome {
    let (mut w, a, b) = behind()?;
    let (source, asker) = (w.mesh.key(a)?.public(), w.mesh.key(b)?.public());
    let limits = Limits {
        idle: 12,
        ..Limits::default()
    };
    let mut walk = w.mesh.node(b)?.walk_within(w.project, source, limits)?;
    w.mesh.step(&mut walk, a, b, ROOM, |_| ())?;
    let ask = w.mesh.node(b)?.ask(&mut walk, ROOM)?.ok_or("no ask")?;
    let ask = Ask::decode(&ask)?;
    let (reply, _) = w.mesh.node_mut(a)?.serve_on(&asker, &ask.encode(), ROOM)?;
    let (mut went_on, mut by_hand) = (0, 0);
    for _ in 0..100 {
        w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
        if let Some(end) = walk.end() {
            assert_eq!(end, End::Fault(Fault::NothingBelieved));
            assert!(
                went_on > by_hand,
                "{went_on} by themselves, {by_hand} by_hand"
            );
            return Ok(());
        }
        if w.mesh.node(b)?.ask_on(&mut walk)?.is_some() {
            went_on += 1;
        } else {
            w.mesh.node(b)?.ask(&mut walk, ROOM)?.ok_or("no ask")?;
            by_hand += 1;
        }
    }
    Err(format!("{went_on} by themselves and no end").into())
}

/// What the source goes on with speaks of what was wanted before.
#[test]
fn a_node_that_wants_something_else_asks_for_itself() -> Outcome {
    let (mut w, a, b) = behind()?;
    let source = w.mesh.key(a)?.public();
    let one = w.mesh.blank_twin(b)?;
    let part = Part::subject(&note(), &Subject::Entity("note 1".into()));
    let other = Part::subject(&note(), &Subject::Entity("note 2".into()));
    w.mesh.node_mut(one)?.want(w.project, [part.clone()])?;
    for changes in [false, true] {
        let mut walk = w.mesh.node(one)?.walk(w.project, source)?;
        w.mesh.step(&mut walk, a, one, 600, |_| ())?;
        if changes {
            let both = [part.clone(), other.clone()];
            w.mesh.node_mut(one)?.want(w.project, both)?;
        }
        let on = w.mesh.node(one)?.ask_on(&mut walk)?;
        assert_eq!(on.is_none(), changes);
    }
    Ok(())
}

/// Of an early chain of a page one entry is broken. The source goes on past
/// that chain, and this node does not.
#[test]
fn a_run_does_not_pass_a_chain_that_was_refused() -> Outcome {
    let (mut w, [a, b, c]) = World::trio()?;
    w.mesh.unaudited = true;
    for note in 0..60 {
        for by in [a, b] {
            w.mesh
                .write(by, w.project, &format!("note {note}"), "title", b"one")?;
        }
    }
    w.mesh.node_mut(a)?.want(w.project, [Part::All])?;
    w.mesh.walk(b, a, w.project)?;
    w.mesh.node_mut(c)?.want(w.project, [Part::All])?;
    let (source, asker) = (w.mesh.key(a)?.public(), w.mesh.key(c)?.public());
    let mut walk = w.mesh.node(c)?.walk(w.project, source)?;
    for _ in 0..200 {
        let ask = w.mesh.node(c)?.ask(&mut walk, ROOM * 8)?.ok_or("no ask")?;
        let ask = Ask::decode(&ask)?;
        let (reply, next) = w
            .mesh
            .node_mut(a)?
            .serve_on(&asker, &ask.encode(), ROOM * 8)?;
        let mut reply = Reply::decode(&reply)?;
        let mut is_broken = false;
        if let Reply::Entries { entries, .. } = &mut reply
            && next.is_some()
        {
            let chains = entries
                .iter()
                .map(|entry| Ok(Unverified::decode(entry)?.header().chain()))
                .collect::<Outcome<Vec<_>>>()?;
            // The last entry of the first chain, when another follows.
            let last = chains
                .iter()
                .rposition(|chain| chains.first() == Some(chain));
            if let Some(last) = last.filter(|last| last + 1 < chains.len())
                && let Some(byte) = entries.get_mut(last).and_then(|entry| entry.last_mut())
            {
                *byte ^= 1;
                is_broken = true;
            }
        }
        w.mesh.node_mut(c)?.take_reply(&mut walk, &reply.encode())?;
        if is_broken {
            assert_eq!(w.mesh.node(c)?.ask_on(&mut walk)?, None);
            return Ok(());
        }
    }
    Err("no page had two chains".into())
}

/// Threads that count what they were given.
struct Crew(Rc<Cell<usize>>);

impl Hands for Crew {
    fn each(&self, count: usize, work: &(dyn Fn(usize) + Sync)) {
        self.0.set(self.0.get().saturating_add(count));
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for _ in 0..3 {
                scope.spawn(|| {
                    while let at = next.fetch_add(1, Ordering::Relaxed)
                        && at < count
                    {
                        work(at);
                    }
                });
            }
        });
    }
}

/// One entry of a reply was changed on its way: at any byte, one node with
/// threads and one without take the same of it and end the same.
#[test]
fn threads_refuse_what_one_check_after_another_refuses() -> Outcome {
    let (mut w, a, b) = behind()?;
    let given = Rc::new(Cell::new(0));
    let source = w.mesh.key(a)?.public();
    let mut kinds = std::collections::BTreeSet::new();
    for place in (0..900).step_by(13) {
        let mut ends = Vec::new();
        for is_lent in [false, true] {
            let twin = w.mesh.blank_twin(b)?;
            let node = w.mesh.node_mut(twin)?;
            node.want(w.project, [Part::All])?;
            let crew = || -> Box<dyn Hands> { Box::new(Crew(Rc::clone(&given))) };
            node.lend(is_lent.then(crew));
            let mut walk = node.walk(w.project, source)?;
            let mut verdicts = Vec::new();
            for step in 0..3 {
                let lie = |_: &Ask, reply: &mut Reply| {
                    if step == 1
                        && let Reply::Entries { entries, .. } = reply
                        && let Some(entry) = entries.get_mut(2)
                        && let Some(byte) = entry.get_mut(place)
                    {
                        *byte ^= 1;
                    }
                };
                let taken = w
                    .mesh
                    .step_changed(&mut walk, a, twin, ROOM * 4, |_| (), lie)?;
                verdicts.push(format!("{taken:?}"));
            }
            let held = w.mesh.snapshot(twin)?;
            let mut held: Vec<_> = held.records().map(|record| record.header().id()).collect();
            held.sort_unstable();
            ends.push((verdicts, held));
        }
        assert_eq!(ends.first(), ends.last(), "byte {place}");
        // What was refused comes whole with the next ask, so the end is the same.
        kinds.insert(ends.pop().map(|(verdicts, _)| verdicts));
    }
    assert!(given.get() > 0, "no thread was asked");
    assert!(kinds.len() > 1, "no change made a difference");
    Ok(())
}
