//! Sources that lie. Whatever a source answers, the walk ends, what the asker
//! keeps of it stays within what the caller allowed, and a walk is not called
//! through when something is known to be missing.

#![allow(clippy::panic_in_result_fn)]

mod writers;

use myko_entry::{
    ActsBy, ChainHead, Content, Delivery, EntryId, Keypair, Opens, Part, Place, Reply, Sequence,
    Signer as _,
};
use myko_proof_slice::{Outcome, Who, World, head_of, relaxed};
use writers::guest;

const ROOM: usize = 16_384;

/// The first entry of a chain whose signer nothing names.
fn stray(w: &World, at: Who, number: u32) -> Outcome<myko_entry::Entry> {
    let mut seed = [9; 32];
    for (to, from) in seed.iter_mut().zip(number.to_be_bytes()) {
        *to = from;
    }
    let key = Keypair::from_seed(&seed);
    let mut change = w.mesh.change(at, w.owner, relaxed("a", "title", b"mine")?)?;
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
        w.mesh
            .node_mut(b)?
            .take_reply(&mut walk, &reply.encode())?;
    }
    println!("left after {asks} replies");
    Ok(())
}
