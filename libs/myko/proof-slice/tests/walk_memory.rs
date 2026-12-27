//! What it takes to read a reply. A source chooses what is in one, so many
//! things that are short on the wire must not each take a lot here.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::panic_in_result_fn,
    clippy::print_stdout,
    clippy::too_many_lines
)]

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

use myko_entry::{
    Ask, ChainHead, EntityRef, EntryId, Part, Placing, PublicKey, Reply, Sequence, Subject,
};
use myko_node::{End, Fault, Limits, Serving, Slice, Walk};
use myko_proof_slice::{Outcome, Who, World, note};

/// The bytes of a reply.
const WIRE: usize = 8 << 20;
const READING: usize = 1 << 20;
const IDLE: u64 = 40;
const LONG: &str = "placings with long names";

struct Counting;

thread_local! {
    static HOLDS: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
}

fn holds(bytes: usize, is_more: bool) {
    let bytes = isize::try_from(bytes).unwrap_or(isize::MAX);
    let (now, most) = HOLDS.get();
    let now = now.saturating_add(if is_more { bytes } else { -bytes });
    HOLDS.set((now, most.max(now)));
}

// SAFETY: every call is handed to `System` unchanged. The counter is a cell of
// the thread that needs no allocation and no destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        holds(layout.size(), true);
        // SAFETY: with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        holds(layout.size(), false);
        // SAFETY: with the caller's pointer and layout.
        unsafe { System.dealloc(at, layout) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// The most bytes that `work` held at once besides those that were there, and
/// those that it left.
fn most_of<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
    let (now, _) = HOLDS.get();
    HOLDS.set((now, now));
    let given = work();
    let (left, most) = HOLDS.get();
    let past = |bytes: isize| usize::try_from(bytes.saturating_sub(now)).unwrap_or(0);
    (given, past(most), past(left))
}

/// A source with many notes, a node that wants one of them, and the key of one
/// that nothing names.
fn behind() -> Outcome<(World, Who, Who, PublicKey)> {
    let (mut w, [a, b]) = World::pair()?;
    w.mesh.unaudited = true;
    let mut written = Vec::new();
    for note in 0..400 {
        let name = format!("note {note}");
        written.push(w.mesh.write(a, w.project, &name, "title", b"one")?);
    }
    let one = Part::subject(&note(), &Subject::Entity("note 1".into()));
    w.mesh.node_mut(b)?.want(w.project, [one])?;
    // Of some it holds the header, and not what it changes.
    for entry in &written {
        w.mesh.deliver_header(b, entry)?;
    }
    let stranger = w.mesh.blank_twin(b)?;
    let stranger = w.mesh.node(stranger)?.key();
    Ok((w, a, b, stranger))
}

type Case = (&'static str, Reply);

fn many<T: Clone>(one: &T, bytes: usize) -> Vec<T> {
    vec![one.clone(); WIRE / bytes]
}

/// Replies to an ask for entries, each with a great many of one thing.
fn pages(entry: &[u8], head: ChainHead) -> Vec<Case> {
    let page = |entries, walked, heads| Reply::Entries {
        entries,
        walked,
        heads,
        more: true,
    };
    let again = many(&entry.to_vec(), entry.len() + 8);
    vec![
        ("empty entries", page(many(&Vec::new(), 8), vec![], vec![])),
        ("short entries", page(many(&vec![0; 3], 11), vec![], vec![])),
        ("one entry again and again", page(again, vec![], vec![])),
        ("parts", page(vec![], many(&0, 8), vec![])),
        ("heads", page(vec![], vec![], many(&head, 180))),
    ]
}

/// The same for one that names headers.
fn answers(head: ChainHead) -> Vec<Case> {
    let singles = |bytes: usize| {
        let count = u64::try_from(WIRE / bytes).unwrap_or(0);
        (0..count).map(|at| (at * 2, at * 2))
    };
    let placing = Placing {
        entity: EntityRef {
            ty: note(),
            id: "a".into(),
        },
        into: None,
        is_known: true,
    };
    let empty = Reply::Named {
        entries: Vec::new(),
        by: vec![head],
        outside: Vec::new(),
        labels: Vec::new(),
        done: 1,
    };
    let with = |change: &dyn Fn(&mut Reply)| {
        let mut reply = empty.clone();
        change(&mut reply);
        reply
    };
    vec![
        // First, since what is said of a header once is known from then on.
        (
            LONG,
            with(&|reply| {
                if let Reply::Named { labels, .. } = reply {
                    let count = 128;
                    let mut placing = placing.clone();
                    placing.entity.id = "a".repeat(WIRE / 128).into();
                    *labels = (0..count)
                        .map(|at| (Some(placing.clone()), vec![(at, at)]))
                        .collect();
                }
            }),
        ),
        (
            "empty entries of an answer",
            with(&|reply| {
                if let Reply::Named { entries, .. } = reply {
                    *entries = many(&Vec::new(), 8);
                }
            }),
        ),
        (
            "heads of an answer",
            with(&|reply| {
                if let Reply::Named { by, .. } = reply {
                    *by = many(&head, 180);
                }
            }),
        ),
        (
            "parts without counts",
            with(&|reply| {
                if let Reply::Named { outside, .. } = reply {
                    *outside = many(&(0, Vec::new()), 16);
                }
            }),
        ),
        (
            "counts of a part",
            with(&|reply| {
                if let Reply::Named { outside, .. } = reply {
                    *outside = vec![(0, singles(16).collect())];
                }
            }),
        ),
        (
            "labels without counts",
            with(&|reply| {
                if let Reply::Named { labels, .. } = reply {
                    *labels = many(&(None, Vec::new()), 9);
                }
            }),
        ),
        (
            "labels of one count",
            with(&|reply| {
                if let Reply::Named { labels, .. } = reply {
                    *labels = singles(25).map(|one| (None, vec![one])).collect();
                }
            }),
        ),
        (
            "counts of one label",
            with(&|reply| {
                if let Reply::Named { labels, .. } = reply {
                    *labels = vec![(None, singles(16).collect())];
                }
            }),
        ),
        (
            "placings",
            with(&|reply| {
                if let Reply::Named { labels, .. } = reply {
                    *labels = singles(100)
                        .map(|one| (Some(placing.clone()), vec![one]))
                        .collect();
                }
            }),
        ),
    ]
}

fn limits() -> Limits {
    Limits {
        idle: IDLE,
        reading: READING,
        ..Limits::default()
    }
}

/// Brings a walk to where it asks for entries, or for what headers hide.
fn at(w: &mut World, (a, b): (Who, Who), by: PublicKey, is_named: bool) -> Outcome<Walk> {
    let mut walk = w.mesh.node(b)?.walk_within(w.project, by, limits())?;
    let key = w.mesh.node(b)?.key();
    loop {
        let ask = w.mesh.node(b)?.ask(&mut walk, 100_000)?;
        let ask = ask.ok_or("nothing to ask")?;
        if matches!(Ask::decode(&ask)?, Ask::Named { .. }) == is_named {
            return Ok(walk);
        }
        let reply = w.mesh.node_mut(a)?.serve(&key, &ask, 100_000)?;
        w.mesh.node_mut(b)?.take_reply(&mut walk, &reply)?;
    }
}

/// Of what an asker listed of a chain a source keeps the last entry, to go on by
/// itself. The others would be as many as it holds, and an asker may list all.
#[test]
fn what_a_source_keeps_of_a_list_is_short() -> Outcome {
    let (mut w, a, b, _) = behind()?;
    let asker = w.mesh.node(b)?.key();
    let mut listed = Vec::new();
    for at in 0..1_000 {
        let entry = w
            .mesh
            .write(a, w.project, &format!("more {at}"), "title", b"one")?;
        listed.push((entry.header().chain(), entry.header().id()));
    }
    // So the reply has more behind it.
    for at in 0..100 {
        w.mesh
            .write(a, w.project, &format!("last {at}"), "title", b"one")?;
    }
    let mut kept = Vec::new();
    for tips in [listed.split_off(999), listed] {
        let ask = Ask::Entries {
            root: w.project,
            bare: false,
            after: None,
            until: None,
            tips,
            parts: vec![Part::All],
        };
        let node = w.mesh.node_mut(a)?;
        let (slice, _, left) = most_of(|| {
            let serving = Serving::new(ask.encode(), 5_000);
            node.serve_some(&asker, serving, usize::MAX)
        });
        let Slice::Done(reply, Some(_)) = slice? else {
            return Err("it does not go on".into());
        };
        kept.push(left.saturating_sub(reply.capacity()));
    }
    println!("{kept:?} bytes");
    let [one, many] = kept.as_slice() else {
        return Err("two".into());
    };
    assert!(*many < one + 1_000, "{kept:?}");
    Ok(())
}

#[test]
fn a_reply_takes_a_set_amount_of_memory_besides_its_own_bytes() -> Outcome {
    let (mut w, a, b, stranger) = behind()?;
    let listed = w.mesh.node(a)?.key();
    let known = w.mesh.write(a, w.project, "note 1", "title", b"two")?;
    let head = ChainHead {
        chain: known.header().chain(),
        number: Sequence::FIRST,
        entry: EntryId::LEAST,
    };
    // What is said of headers counts as far as both ends hold the same.
    let shared = ChainHead {
        number: known.header().number().ok_or("no number")?,
        entry: known.header().id(),
        ..head
    };
    let known = myko_entry::Delivery::Full(known).encode();
    let mut worst = Vec::new();
    // A stranger is asked for entries only.
    let kinds = [
        (listed, false, pages(&known, head)),
        (stranger, false, pages(&known, head)),
        (listed, true, answers(shared)),
    ];
    {
        for (by, is_named, cases) in kinds {
            for (what, reply) in cases {
                let mut walk = at(&mut w, (a, b), by, is_named)?;
                let reply = reply.encode();
                let node = w.mesh.node_mut(b)?;
                let (taken, most, left) = most_of(|| node.take_reply(&mut walk, &reply));
                drop(taken?);
                println!(
                    "{what}: {} KiB for {} KiB, {} KiB kept, {:?}",
                    most / 1024,
                    reply.len() / 1024,
                    left / 1024,
                    walk.end()
                );
                // What a node of the owner says of a header is kept for good.
                let kept = if what == LONG { left } else { 0 };
                if most - kept > READING + READING / 4 {
                    worst.push((what, most - kept));
                }
                if what.starts_with("empty") {
                    let end = Some(End::Fault(Fault::NothingBelieved));
                    assert_eq!(walk.end(), end, "{what}");
                }
            }
        }
    }
    assert_eq!(worst, [], "of {READING}");
    Ok(())
}
