//! A source that goes on by itself after a reply, and checks that others do:
//! both must come to what one ask at a time and one check at a time come to.

#![allow(clippy::panic_in_result_fn)]

use std::{
    cell::Cell,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};

use myko_entry::{Ask, Part, Reply, Signer as _};
use myko_node::Hands;
use myko_proof_slice::{Outcome, Who, World};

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
    let mut ask = Ask::decode(&first)?;
    let mut replies = 0;
    loop {
        let (reply, next) = w.mesh.node_mut(a)?.serve_on(&asker, &ask, ROOM)?;
        w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
        let own = w.mesh.node(b)?.ask_on(&mut walk)?;
        assert_eq!(own, next, "after {replies}");
        // It is asked once.
        assert_eq!(w.mesh.node(b)?.ask_on(&mut walk)?, None);
        replies = i32::saturating_add(replies, 1);
        let Some(next) = next else { break };
        ask = next;
    }
    assert!(replies > 5, "{replies}");
    let listed = |w: &World, who| -> Outcome<usize> {
        Ok(w.mesh.node(who)?.list(w.project, &Part::All)?.value.len())
    };
    assert_eq!(listed(&w, b)?, listed(&w, a)?);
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
    let (reply, next) = w.mesh.node_mut(a)?.serve_on(&asker, &ask, ROOM)?;
    assert!(next.is_some());
    w.mesh.walk(a, b, w.project)?;
    w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
    assert_eq!(w.mesh.node(b)?.ask_on(&mut walk)?, None);
    Ok(())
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
