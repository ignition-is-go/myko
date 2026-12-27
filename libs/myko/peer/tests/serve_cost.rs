//! What it takes to serve asks: the longest that one call keeps the thread, the
//! time of all of it and the memory. It says and asserts nothing, so it is run
//! by hand, in release: `cargo test --release -p myko-peer --test serve_cost --
//! --ignored --nocapture --test-threads 1`.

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
    Outcome, TestHub,
    hand::{Hand, LINK, alone, closed, frames, terms, walk_of},
};
use myko_entry::{
    Access, Ask, ChainId, EntityRef, EntryId, Grant, Holder, Keypair, Part, Root, Scope,
    Signer as _, Statement,
};
use myko_peer::{About, Channel, Frame, LinkId, Options, Out, Outcome as Given, Released, kind};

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

    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        holds(size, layout.size());
        // SAFETY: with the caller's pointer, layout and size.
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// How long the calls of a hub took.
#[derive(Default)]
struct Times {
    longest: Duration,
    all: Duration,
    calls: u32,
    answers: u32,
}

impl Times {
    fn call(&mut self, hub: &mut TestHub, work: impl FnOnce(&mut TestHub)) -> Released {
        let start = Instant::now();
        work(hub);
        let released = hub.release(1);
        let took = start.elapsed();
        self.longest = self.longest.max(took);
        self.all += took;
        self.calls += 1;
        for out in &released.out {
            if let Out::Send(link, channel, _) = out {
                hub.sent(*link, *channel);
            }
        }
        let is_answer = |frame: &Frame| matches!(frame, Frame::Answer { .. });
        let said = frames(&released)
            .iter()
            .filter(|one| is_answer(one))
            .count();
        self.answers += u32::try_from(said).unwrap_or(0);
        released
    }
}

fn note_of(id: &str) -> Part {
    Part::Under(EntityRef {
        ty: myko_proof_slice::note().plain(),
        id: id.into(),
    })
}

/// An ask of about so many bytes, all of one kind of thing.
fn long_ask(short: &[u8], project: &Root, shape: &str, size: usize) -> Outcome<Vec<u8>> {
    let mut ask = Ask::decode(short)?;
    let Ask::Entries { tips, parts, .. } = &mut ask else {
        return Err("another ask".into());
    };
    let id = |at: usize| EntryId::parse(&format!("entry-blake3:{at:064x}"));
    match shape {
        "tips" => {
            for at in 0..size / 170 {
                let mut seed = [3; 32];
                for (to, byte) in seed.iter_mut().zip(at.to_be_bytes()) {
                    *to = byte;
                }
                let chain = ChainId::of(&Keypair::from_seed(&seed).public(), project);
                tips.push((chain, id(at)?));
            }
            tips.sort_unstable();
        }
        "parts" => {
            let each = Part::size_all(&[note_of("aaaaaa")]);
            *parts = (0..size / each)
                .map(|at| note_of(&format!("{at:06x}")))
                .collect();
        }
        "named" => {
            let lacks = (0..size / 85).map(id).collect::<Result<_, _>>()?;
            return Ok(Ask::Named {
                root: *project,
                parts: vec![Part::All],
                places: false,
                runs: Vec::new(),
                lacks,
                rests: Vec::new(),
            }
            .encode());
        }
        _ => return Err("no such shape".into()),
    }
    Ok(ask.encode())
}

#[test]
#[ignore = "measures"]
fn an_ask_of_sixty_mebibytes() -> Outcome {
    for who in ["stranger", "server 1"] {
        for shape in ["parts", "tips", "named"] {
            let (mut net, project) = alone(Options::default())?;
            for note in 0..2000 {
                net.write(0, project, &format!("note {note}"), &[7; 200])?;
            }
            let from = net.key(0)?;
            let short = walk_of(&net, 1, project, from)?;
            let body = long_ask(&short, &project, shape, 60 * MIB)?;
            let hand = Hand::new(who);
            let hub = net.hub(0)?;
            hub.name(hand.keys.public(), About::Everything);
            hand.enter(hub);
            let mut terms = terms();
            terms.whole_bytes = 1 << 26;
            terms.kinds.push(kind::RUN.into());
            hand.give(hub, &Frame::Terms(terms));
            let kind = kind::RUN.into();
            let whole = Frame::Ask { id: 1, kind, body }.encode();
            let (before, _) = HOLDS.get();
            HOLDS.set((before, before));
            let mut times = Times::default();
            let mut closes = Vec::new();
            let mut left = whole.len();
            for part in whole.chunks(64 * 1024) {
                left -= part.len();
                let bytes = part.to_vec();
                let left = u64::try_from(left)?;
                let frame = Frame::Part { left, bytes }.encode();
                let released = times.call(hub, |hub| hub.received(LINK, Channel::Bulk, &frame, 1));
                closes.extend(closed(&released));
            }
            while times.answers == 0 && hub.goes_on(LINK) {
                times.call(hub, |hub| hub.go_on_with(LINK, 1));
            }
            let (_, most) = HOLDS.get();
            let most = usize::try_from(most - before)?;
            println!(
                "{who} {shape}: {} MiB, longest {:.1} ms, all {:.1} ms in {} calls, \
                 {} KiB beyond the message, {} answers, closed {closes:?}",
                whole.len() / MIB,
                times.longest.as_secs_f64() * 1e3,
                times.all.as_secs_f64() * 1e3,
                times.calls,
                most.saturating_sub(whole.len()) / 1024,
                times.answers,
            );
        }
    }
    Ok(())
}

/// Asks of a usual size, from so many peers in turn: one that brings nothing new,
/// and one of an asker that has nothing yet and gets a page.
#[test]
#[ignore = "measures"]
fn short_asks() -> Outcome {
    for (name, is_new) in [("nothing new", false), ("a page", true)] {
        for peers in [1_u64, 10, 100] {
            let (mut net, project) = alone(Options::default())?;
            for note in 0..2000 {
                net.write(0, project, &format!("note {note}"), &[7; 200])?;
            }
            let from = net.key(0)?;
            let mut ask = Ask::decode(&walk_of(&net, 1, project, from)?)?;
            let last = net.write(0, project, "last", &[7; 200])?;
            let Ask::Entries { tips, .. } = &mut ask else {
                return Err("another ask".into());
            };
            if !is_new {
                *tips = vec![(ChainId::of(&from, &project), last)];
            }
            let body = ask.encode();
            let hub = net.hub(0)?;
            let hand = Hand::new("server 1");
            // One key has one connection, so each peer after the first is a
            // reader by a grant of its own.
            let mut links = vec![hand];
            for at in 1..peers {
                let mut hand = Hand::new(&format!("reader {at}"));
                hand.link = LinkId(LINK.0 + at);
                hand.binding = [u8::try_from(at)?; 32];
                let node = myko_entry::NodeId::of_first_key(&hand.keys.public());
                let grant = Statement::Grant(Grant {
                    holder: Holder::Node(node),
                    scope: Scope::Root,
                    access: Access::Read,
                    not_before: None,
                    not_after: None,
                });
                hub.local(|node| node.state(project, grant))??;
                links.push(hand);
            }
            for hand in &links {
                hub.name(hand.keys.public(), About::Roots([].into()));
                hand.enter(hub);
                hand.give(hub, &Frame::Terms(terms()));
            }
            let mut times = Times::default();
            let start = Instant::now();
            let mut id = 1;
            let mut bytes = 0;
            while start.elapsed() < Duration::from_secs(3) {
                id += 1;
                for hand in &links {
                    let ask = Frame::Ask {
                        id,
                        kind: kind::WALK.into(),
                        body: body.clone(),
                    };
                    let frame = ask.encode();
                    let mut released =
                        times.call(hub, |hub| hub.received(hand.link, Channel::Walk, &frame, 1));
                    while hub.goes_on(hand.link) {
                        let more = times.call(hub, |hub| hub.go_on_with(hand.link, 1));
                        released.out.extend(more.out);
                    }
                    bytes += frames(&released)
                        .iter()
                        .map(|frame| match frame {
                            Frame::Answer {
                                outcome: Given::Body(body),
                                ..
                            } => body.len(),
                            _ => 0,
                        })
                        .sum::<usize>();
                }
            }
            println!(
                "{name}, {peers} peers: {:.0} asks a second of hub time, longest {:.2} ms, {} bytes each",
                f64::from(times.answers) / times.all.as_secs_f64(),
                times.longest.as_secs_f64() * 1e3,
                bytes / usize::try_from(times.answers.max(1))?,
            );
        }
    }
    Ok(())
}
