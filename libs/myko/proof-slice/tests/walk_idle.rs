//! What a walk that brings nothing costs with many chains. `MYKO_CHAINS` sets
//! how many. The time follows the chains and not their square.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use std::time::{Duration, Instant};

use myko_entry::Part;
use myko_node::End;
use myko_proof_slice::{Outcome, Who, World};
use writers::Writer;

const DEFAULT_CHAINS: u16 = 500;

fn idle(w: &mut World, from: Who, to: Who, room: usize) -> Outcome<(usize, Duration)> {
    let (source, asker) = (w.mesh.node(from)?.key(), w.mesh.node(to)?.key());
    let started = Instant::now();
    let mut walk = w.mesh.node(to)?.walk(w.project, source)?;
    let mut replies = 0_usize;
    while let Some(ask) = w.mesh.node(to)?.ask(&mut walk, room)? {
        let reply = w.mesh.node_mut(from)?.serve(&asker, &ask, room)?;
        w.mesh.node_mut(to)?.take_reply(&mut walk, &reply)?;
        replies = replies.saturating_add(1);
    }
    assert_eq!(walk.end(), Some(End::Through));
    Ok((replies, started.elapsed()))
}

#[test]
fn a_walk_that_brings_nothing_ends_with_many_chains() -> Outcome {
    let chains: u16 = std::env::var("MYKO_CHAINS")
        .ok()
        .and_then(|count| count.parse().ok())
        .unwrap_or(DEFAULT_CHAINS);
    let (mut w, [from, to]) = World::of(["source", "asker"])?;
    w.mesh.unaudited = true;
    for number in 0..chains {
        Writer::new(&mut w, from, number)?.write(&mut w, &[from], "a")?;
    }
    w.mesh.node_mut(to)?.want(w.project, [Part::All])?;
    let (replies, time) = idle(&mut w, from, to, 1_048_576)?;
    println!("{chains} chains: {replies} replies and {time:?} to copy them");
    for room in [16_384, 1_048_576] {
        idle(&mut w, from, to, room)?;
        let (replies, time) = idle(&mut w, from, to, room)?;
        println!("{chains} chains, room {room}: {replies} replies, {time:?}");
    }
    Ok(())
}
