//! What a peer can make this node hold. A message is taken in parts, and what is
//! in it is chosen by the peer.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::panic_in_result_fn,
    clippy::print_stdout
)]

mod common;

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
    time::{Duration, Instant},
};

use common::{
    Net, Outcome,
    hand::{Hand, LINK, alone, asks, closed, terms, walk_of},
    options,
};
use myko_entry::{Ask, ChainId, EntryId, Keypair, Part, Reply, Signer as _};
use myko_peer::{
    About, Channel, Event, Frame, Options, Out, Outcome as Given, Released, Terms, kind,
};

const MIB: usize = 1 << 20;

struct Counting;

thread_local! {
    static HOLDS: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
}

fn holds(more: usize, less: usize) {
    let signed = |bytes| isize::try_from(bytes).unwrap_or(isize::MAX);
    let (now, most) = HOLDS.get();
    let now = now
        .saturating_add(signed(more))
        .saturating_sub(signed(less));
    HOLDS.set((now, most.max(now)));
}

// SAFETY: every call is handed to `System` unchanged. The counter is a cell of
// the thread that needs no allocation and no destructor.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        holds(layout.size(), 0);
        // SAFETY: with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        holds(0, layout.size());
        // SAFETY: with the caller's pointer and layout.
        unsafe { System.dealloc(at, layout) }
    }

    // NOTE(ts): long ones are moved by the system without a second copy.
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        holds(size, layout.size());
        // SAFETY: with the caller's pointer, layout and size.
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// What `work` gave, the most bytes that it held at once, and those that it
/// left.
fn held_by<T>(work: impl FnOnce() -> T) -> (T, usize, usize) {
    let (before, _) = HOLDS.get();
    HOLDS.set((before, before));
    let given = work();
    let (now, most) = HOLDS.get();
    let since = |bytes: isize| usize::try_from(bytes.saturating_sub(before)).unwrap_or(0);
    (given, since(most), since(now))
}

/// Gives a whole message in parts, as a line does.
fn in_parts(net: &mut Net, at: usize, whole: &[u8]) -> Outcome<Vec<Released>> {
    let hub = net.hub(at)?;
    let mut left = whole.len();
    let mut all = Vec::new();
    for part in whole.chunks(64 * 1024) {
        left -= part.len();
        let frame = Frame::Part {
            left: u64::try_from(left)?,
            bytes: part.to_vec(),
        };
        hub.received(LINK, Channel::Bulk, &frame.encode(), 1);
        let released = hub.release(1);
        for out in &released.out {
            if let Out::Send(link, channel, _) = out {
                hub.sent(*link, *channel);
            }
        }
        all.push(released);
    }
    Ok(all)
}

fn all_kinds() -> Terms {
    let mut terms = terms();
    terms.kinds.push(kind::RUN.into());
    terms
}

/// A source answers with entries that are none, as many as the message holds.
/// It loses its walk, and this node held little more than the message.
#[test]
fn a_reply_of_empty_entries_takes_little_more_than_its_bytes() -> Outcome {
    let mut net = Net::default();
    let asker = net.add("asker", options())?;
    let source = net.add("source", options())?;
    net.found(&[source, asker])?;
    let hand = Hand::new("source");
    let hub = net.hub(asker)?;
    hub.name(hand.keys.public(), About::Everything);
    hand.enter(hub);
    let open = asks(&hand.give(hub, &Frame::Terms(all_kinds())));
    let is_walk = |(_, kind, _): &&(u64, String, Vec<u8>)| kind != kind::NEWS;
    let (id, ..) = open.iter().find(is_walk).ok_or("no walk")?;
    let reply = Reply::Entries {
        entries: vec![Vec::new(); 32 * MIB / 8],
        walked: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    let whole = Frame::Answer {
        id: *id,
        outcome: Given::Body(reply.encode()),
    }
    .encode();
    drop(reply);
    let (released, most, _) = held_by(|| in_parts(&mut net, asker, &whole));
    let released = released?;
    let beyond = most.saturating_sub(whole.len());
    println!("{} KiB beyond {} KiB", beyond / 1024, whole.len() / 1024);
    let events: Vec<_> = released.iter().flat_map(|one| &one.events).collect();
    let is_blamed = |event: &&&Event| matches!(event, Event::AtFault { .. });
    assert!(events.iter().any(|event| is_blamed(&event)), "{events:?}");
    let most = options().walk_reading + MIB;
    assert!(beyond <= most, "{beyond} bytes of {most}");
    Ok(())
}

/// An ask with more tips than there are entries: each of a chain of its own, or
/// all of one chain, of which the asker has the entry too.
fn ask_of(ask: &[u8], tips: u32, of: Option<(ChainId, EntryId)>) -> Outcome<Vec<u8>> {
    let mut ask = Ask::decode(ask)?;
    let root = *ask.root();
    let Ask::Entries { tips: listed, .. } = &mut ask else {
        return Err("another ask".into());
    };
    for at in 0..tips {
        let mut seed = [3; 32];
        for (to, byte) in seed.iter_mut().zip(at.to_be_bytes()) {
            *to = byte;
        }
        let made = || ChainId::of(&Keypair::from_seed(&seed).public(), &root);
        let chain = of.map_or_else(made, |(chain, _)| chain);
        listed.push((chain, EntryId::parse(&format!("entry-blake3:{at:064x}"))?));
    }
    listed.extend(of);
    listed.sort();
    Ok(ask.encode())
}

/// A reader asks with a long list of chains that are not there, or of entries
/// that are not in the one that is, eight times, and takes nothing. What is kept
/// for that is what the source goes on with.
#[test]
fn a_run_holds_what_it_goes_on_with_and_not_the_whole_ask() -> Outcome {
    const RUNS: u64 = 8;
    let tips = if cfg!(debug_assertions) {
        2_000
    } else {
        50_000
    };
    let (mut net, project) = alone(Options::default())?;
    let first = net.write(0, project, "note", &[7; 200])?;
    for note in 0..2000 {
        net.write(0, project, &format!("note {note}"), &[7; 200])?;
    }
    let from = net.key(0)?;
    let ask = |tips, of| ask_of(&walk_of(&net, 1, project, from)?, tips, of);
    // The asker has the first entry of the chain that there is.
    let own = (ChainId::of(&from, &project), first);
    let short = ask(0, None)?;
    let long = [ask(tips, None)?, ask(tips, Some(own))?];
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    hand.enter(hub);
    hand.give(hub, &Frame::Terms(all_kinds()));
    let mut held = Vec::new();
    let mut times = Vec::new();
    for (first, body) in (0..)
        .map(|at| 1 + at * RUNS)
        .zip([&short, &long[0], &long[1]])
    {
        let (ended, _, left) = held_by(|| -> Outcome {
            for id in first..first + RUNS {
                let kind = kind::RUN.into();
                let body = body.clone();
                let whole = Frame::Ask { id, kind, body }.encode();
                for released in in_parts(&mut net, 0, &whole)? {
                    assert_eq!(closed(&released), []);
                }
                // It is read in slices.
                let hub = net.hub(0)?;
                while hub.goes_on(LINK) {
                    hub.go_on_with(LINK, 1);
                    drop(hub.release(1));
                }
            }
            Ok(())
        });
        ended?;
        held.push(left);
        let hub = net.hub(0)?;
        let (mut turns, mut spent) = (0_u32, Duration::ZERO);
        for channel in Channel::ALL {
            for _ in 0..100 {
                hub.sent(LINK, channel);
                drop(hub.release(2));
            }
        }
        for id in first..first + RUNS {
            let took = Frame::Took {
                ask: id,
                space: 100_000,
            };
            let mut start = Instant::now();
            hub.received(LINK, Channel::First, &took.encode(), 2);
            drop(hub.release(2));
            while hub.goes_on(LINK) {
                hub.go_on_with(LINK, 2);
                let released = hub.release(2);
                spent += start.elapsed();
                start = Instant::now();
                turns += u32::from(!released.out.is_empty());
                for out in released.out {
                    if let Out::Send(link, channel, _) = out {
                        hub.sent(link, channel);
                    }
                }
            }
        }
        assert!(turns > 0, "none went on");
        let best = spent / turns;
        times.push(best);
        for id in first..first + RUNS {
            hand.give(hub, &Frame::Enough(id));
        }
        for channel in Channel::ALL {
            for _ in 0..100 {
                hub.sent(LINK, channel);
                drop(hub.release(2));
            }
        }
    }
    println!("held {held:?} bytes, {times:?} for each that went on");
    let [little, strange, own] = held.as_slice() else {
        return Err("three of them".into());
    };
    for (much, long) in [(strange, &long[0]), (own, &long[1])] {
        assert!(much.saturating_sub(*little) < long.len(), "{held:?}");
    }
    Ok(())
}

/// A peer that may read nothing asks with a great many names. It gets the one
/// answer for that, and nothing of its ask is copied.
#[test]
fn an_ask_without_a_right_costs_its_bytes_and_one_look() -> Outcome {
    let (mut net, project) = alone(Options::default())?;
    let from = net.key(0)?;
    let mut entries = Ask::decode(&walk_of(&net, 1, project, from)?)?;
    let Ask::Entries { tips, .. } = &mut entries else {
        return Err("another ask".into());
    };
    let chain = ChainId::of(&from, &project);
    *tips = vec![(chain, EntryId::LEAST); 8 * MIB / 170];
    let named = Ask::Named {
        root: project,
        parts: vec![Part::All],
        places: false,
        runs: Vec::new(),
        lacks: vec![EntryId::LEAST; 8 * MIB / 85],
        rests: Vec::new(),
    };
    let hand = Hand::new("stranger");
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    hand.enter(hub);
    hand.give(hub, &Frame::Terms(all_kinds()));
    let mut id = 0;
    for ask in [entries, named] {
        for kind in [kind::RUN, kind::WALK] {
            id += 1;
            let body = ask.encode();
            let kind = kind.into();
            let whole = Frame::Ask { id, kind, body }.encode();
            let (released, most, _) = held_by(|| in_parts(&mut net, 0, &whole));
            let answer = Frame::Answer {
                id,
                outcome: Given::Body(Reply::Nothing.encode()),
            };
            let answer = answer.encode();
            let released = released?;
            let mut out = released.iter().flat_map(|one| &one.out);
            let is_it = |out: &Out| matches!(out, Out::Send(_, _, bytes) if *bytes == answer);
            assert!(out.any(is_it), "ask {id} has another answer");
            let beyond = most.saturating_sub(whole.len());
            assert!(beyond < MIB, "{beyond} bytes for ask {id}");
        }
    }
    Ok(())
}

/// A reader names one part as often as an ask holds it.
#[test]
fn an_ask_names_a_part_once() -> Outcome {
    let (net, project) = alone(options())?;
    let from = net.key(0)?;
    let mut ask = Ask::decode(&walk_of(&net, 1, project, from)?)?;
    let Ask::Entries { parts, .. } = &mut ask else {
        return Err("another ask".into());
    };
    *parts = vec![Part::All; 4 * MIB];
    let bytes = ask.encode();
    drop(ask);
    let (read, most, _) = held_by(|| Ask::decode(&bytes));
    assert!(read.is_err());
    assert!(most < MIB, "{most} bytes");
    Ok(())
}

/// A peer goes away while its long ask is worked on, or is let go, or the node
/// stops. All of the ask goes with it.
#[test]
fn an_ask_that_is_dropped_half_way_leaves_nothing() -> Outcome {
    for how in ["closed", "forgotten", "stopped"] {
        let options = Options {
            serve_work: 100,
            ..Options::default()
        };
        let (mut net, project) = alone(options)?;
        let from = net.key(0)?;
        let long = ask_of(&walk_of(&net, 1, project, from)?, 5_000, None)?;
        let hand = Hand::new("server 1");
        let hub = net.hub(0)?;
        hand.enter(hub);
        hand.give(hub, &Frame::Terms(all_kinds()));
        let size = long.len();
        let (ended, _, left) = held_by(|| -> Outcome {
            let kind = kind::RUN.into();
            let whole = Frame::Ask {
                id: 1,
                kind,
                body: long.clone(),
            }
            .encode();
            let (begun, _, held) = held_by(|| in_parts(&mut net, 0, &whole).map(drop));
            begun?;
            assert!(held > size, "it holds the ask");
            let disk = net.seat(0)?.disk.clone();
            let hub = net.hub(0)?;
            for _ in 0..10 {
                assert!(hub.goes_on(LINK));
                hub.go_on_with(LINK, 1);
                drop(hub.release(1));
            }
            match how {
                "closed" => hub.closed(LINK, 1),
                "forgotten" => hub.forget(&hand.keys.public()),
                _ => {
                    disk.0.borrow_mut().left = Some(0);
                    let draft = myko_proof_slice::relaxed("b", "title", b"")?;
                    assert!(hub.local(|node| node.write_seen(project, draft)).is_err());
                }
            }
            drop(hub.release(1));
            assert!(!hub.goes_on(LINK));
            Ok(())
        });
        ended?;
        assert!(left < size / 10, "{how}: {left} of {size} are left");
    }
    Ok(())
}
