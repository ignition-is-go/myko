//! A walk of which the source goes on by itself: what it may give without
//! being asked, how much of that waits, and how it ends.

#![allow(clippy::panic_in_result_fn)]

mod common;

use common::{
    Net, Outcome, given_in,
    hand::{Hand, LINK, alone, asks, closed, frames, terms, walk_of},
    options,
};
use myko_entry::{
    Access, Ask, Grant, Holder, NodeId, Part, PublicKey, Removal, Removed, Reply, Root,
    Signer as _, Statement, Unverified,
};
use myko_peer::{
    About, Channel, Closing, Event, Frame, Limit, Options, Out, Outcome as Given, Released,
    Setting, kind,
};
use myko_proof_slice::relaxed;

const ROOM: usize = 4000;

/// Replies of a few entries each, and room for a few of them.
fn small() -> Options {
    Options {
        reply_bytes: 1500,
        ahead_bytes: ROOM,
        // The peers here are played by hand and do not say what they took.
        run_wait_ms: 0,
        ..options()
    }
}

/// One node with a project of many notes, and a peer that may read them, with
/// its ask for all of them.
fn source(options: Options, notes: usize) -> Outcome<(Net, Hand, Vec<u8>)> {
    let (mut net, project) = alone(options)?;
    for note in 0..notes {
        net.write(0, project, &format!("note {note}"), &[7; 100])?;
    }
    let from = net.key(0)?;
    let ask = walk_of(&net, 1, project, from)?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    hand.enter(hub);
    let mut terms = terms();
    terms.kinds.clear();
    hand.give(hub, &Frame::Terms(terms));
    Ok((net, hand, ask))
}

fn run(id: u64, body: &[u8]) -> Frame {
    Frame::Ask {
        id,
        kind: kind::RUN.into(),
        body: body.to_vec(),
    }
}

/// The answers among what was released, by the number of their asks.
fn answers(released: &Released) -> Vec<(u64, Given)> {
    let answers = frames(released)
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Answer { id, outcome } => Some((id, outcome)),
            _ => None,
        });
    answers.collect()
}

/// Gives a frame without the driver writing any that come of it.
fn give(net: &mut Net, frame: &Frame) -> Outcome<Released> {
    let hub = net.hub(0)?;
    hub.received(LINK, Channel::Walk, &frame.encode(), 1);
    Ok(hub.release(1))
}

/// Gives a run its turns for as long as it goes on by itself.
fn turns(net: &mut Net) -> Outcome<Vec<Released>> {
    let hub = net.hub(0)?;
    let mut all = Vec::new();
    while hub.goes_on(LINK) {
        hub.go_on_with(LINK, 1);
        all.push(hub.release(1));
        if all.len() > 1000 {
            return Err("it never waits".into());
        }
    }
    Ok(all)
}

fn bytes(all: &[Released]) -> usize {
    let out = all.iter().flat_map(|released| &released.out);
    out.map(|out| match out {
        Out::Send(_, _, bytes) => bytes.len(),
        _ => 0,
    })
    .sum()
}

/// Everything a run gives when the driver writes all of it.
fn whole_run(net: &mut Net, first: Released) -> Outcome<Vec<Given>> {
    let mut all = vec![first];
    loop {
        let hub = net.hub(0)?;
        for channel in Channel::ALL {
            for _ in 0..8 {
                hub.sent(LINK, channel);
            }
        }
        let more = hub.release(1);
        let is_more = !more.out.is_empty();
        all.push(more);
        let turns = turns(net)?;
        if turns.is_empty() && !is_more {
            break;
        }
        all.extend(turns);
    }
    Ok(all
        .iter()
        .flat_map(answers)
        .map(|(_, given)| given)
        .collect())
}

/// Two owners' nodes, where the second lacks all that the first has.
fn behind(asker: Options, notes: usize) -> Outcome<(Net, Root)> {
    let mut net = Net::default();
    let source = net.add("source", options())?;
    let asker = net.add("asker", asker)?;
    let (_, project) = net.found(&[source, asker])?;
    for note in 0..notes {
        net.write(source, project, &format!("note {note}"), &[7; 100])?;
    }
    net.name(source, asker, About::Everything)?;
    net.name(asker, source, About::Everything)?;
    Ok((net, project))
}

fn count(sent: &[(usize, Vec<u8>)], is_it: impl Fn(&Frame) -> bool) -> usize {
    let frames = sent
        .iter()
        .filter_map(|(_, bytes)| Frame::decode(bytes).ok());
    frames.filter(|frame| is_it(frame)).count()
}

const fn is_run_reply(frame: &Frame) -> bool {
    matches!(
        frame,
        Frame::Answer {
            outcome: Given::Run { .. },
            ..
        }
    )
}

fn is_walk_ask(frame: &Frame) -> bool {
    matches!(frame, Frame::Ask { kind, .. } if kind == kind::RUN || kind == kind::WALK)
}

#[test]
fn one_ask_brings_all_the_replies() -> Outcome {
    let (mut net, _) = behind(small(), 200)?;
    net.spy = Some(Vec::new());
    net.dial(1, 0)?;
    net.settle()?;
    assert_eq!(net.stored(1)?, net.stored(0)?);
    let sent = net.spy.take().unwrap_or_default();
    let (replies, asks) = (count(&sent, is_run_reply), count(&sent, is_walk_ask));
    assert!(replies > 40, "{replies} replies");
    assert!(asks < 20, "{asks} asks");
    let enough = count(&sent, |frame| matches!(frame, Frame::Enough(_)));
    assert_eq!(enough, 0);
    Ok(())
}

/// Both ends work out the same next ask, for each reply.
#[test]
fn a_reply_names_the_ask_that_the_next_one_answers() -> Outcome {
    let (mut net, _, ask) = source(small(), 30)?;
    let key = net.key(1)?;
    let ask = Ask::decode(&ask)?;
    let node = net.hub(0)?;
    let mut coming = Some(node.local(|node| node.serve_on(&key, &ask.encode(), 1500))??);
    let first = give(&mut net, &run(1, &ask.encode()))?;
    let all = whole_run(&mut net, first)?;
    assert!(all.len() > 5, "{}", all.len());
    for given in all {
        let (reply, then) = coming.take().ok_or("more than there is")?;
        let node = net.hub(0)?;
        match given {
            Given::Run {
                reply: got,
                next: digest,
            } => {
                assert_eq!(got, reply);
                let then = then.ok_or("it goes on")?;
                assert_eq!(digest, then.digest());
                coming = Some(node.local(|node| node.serve_next(&key, then, 1500))??);
            }
            Given::Body(got) => {
                assert_eq!(got, reply);
                assert!(then.is_none());
            }
            other => return Err(format!("{other:?}").into()),
        }
    }
    Ok(())
}

/// The peer does not read, so nothing more is made for it.
#[test]
fn a_run_waits_for_room() -> Outcome {
    let (mut net, _, ask) = source(small(), 100)?;
    let mut all = vec![give(&mut net, &run(1, &ask))?];
    all.extend(turns(&mut net)?);
    let before = bytes(&all);
    assert!(before < ROOM + 2000, "{before} bytes");
    assert!(!net.hub(0)?.goes_on(LINK));
    for _ in 0..50 {
        net.hub(0)?.go_on_with(LINK, 1);
        assert!(net.hub(0)?.release(1).out.is_empty());
    }
    // One is written, so there is room for about one.
    net.hub(0)?.sent(LINK, Channel::Walk);
    let more = turns(&mut net)?;
    assert!((1..=2).contains(&more.len()), "{}", more.len());
    Ok(())
}

/// How many replies the hub gives for a frame when its driver writes all of
/// them and the peer takes none.
fn given_for(net: &mut Net, frame: &Frame, now: u64) -> Outcome<usize> {
    let hub = net.hub(0)?;
    hub.received(LINK, Channel::First, &frame.encode(), now);
    let mut count = answers(&hub.release(now)).len();
    loop {
        for channel in Channel::ALL {
            hub.sent(LINK, channel);
        }
        if !hub.goes_on(LINK) {
            return Ok(count);
        }
        hub.go_on_with(LINK, now);
        count = count.saturating_add(answers(&hub.release(now)).len());
    }
}

const fn took(ask: u64) -> Frame {
    Frame::Took { ask, space: 1500 }
}

/// The peer takes so many replies at once. Gives how many it is given for them.
fn taken(net: &mut Net, count: usize, now: u64) -> Outcome<usize> {
    let mut more = 0_usize;
    for _ in 0..count {
        more = more.saturating_add(given_for(net, &took(1), now)?);
    }
    Ok(more)
}

fn paced() -> Options {
    Options {
        run_wait_ms: 50,
        ..small()
    }
}

/// What the peer did not take is on the line or waits at the peer. It is given
/// one reply, and as many more as it takes in the time.
#[test]
fn a_run_waits_for_what_the_peer_took() -> Outcome {
    let (mut net, _, ask) = source(paced(), 100)?;
    let mut most = given_for(&mut net, &run(1, &ask), 10)?;
    assert_eq!(most, 1);
    for round in 1..6_u64 {
        let more = taken(&mut net, most, round.saturating_mul(100))?;
        assert!(more > most, "{more} after {most}");
        most = more;
    }
    // Now it takes ten times as long, so less is given.
    let more = taken(&mut net, most, 1600)?;
    assert!(more < most, "{more} after {most}");
    Ok(())
}

/// Nobody says any more what was taken of a run that ended.
#[test]
fn a_run_that_was_left_takes_no_room() -> Outcome {
    let (mut net, _, ask) = source(paced(), 100)?;
    assert_eq!(given_for(&mut net, &run(1, &ask), 10)?, 1);
    // The last answer of the one, and the first of the next.
    assert_eq!(given_for(&mut net, &Frame::Enough(1), 20)?, 1);
    assert_eq!(given_for(&mut net, &run(2, &ask), 30)?, 1);
    assert!(given_for(&mut net, &took(2), 40)? > 0);
    Ok(())
}

/// The peer says how long the next replies should be, and this node gives them
/// so long, up to what it gives at most.
#[test]
fn a_peer_with_a_slow_disk_is_given_long_replies() -> Outcome {
    let options = Options {
        ahead_bytes: usize::MAX,
        run_bytes: 6000,
        ..small()
    };
    let (mut net, _, ask) = source(options, 200)?;
    give(&mut net, &run(1, &ask))?;
    let mut longest = |space: u64| -> Outcome<usize> {
        let frame = Frame::Took { ask: 1, space }.encode();
        let hub = net.hub(0)?;
        hub.received(LINK, Channel::First, &frame, 1);
        hub.go_on_with(LINK, 1);
        Ok(bytes(&[hub.release(1)]))
    };
    assert!((500..2000).contains(&longest(1500)?));
    assert!((3000..4500).contains(&longest(4000)?));
    assert!((4500..6500).contains(&longest(u64::MAX)?));
    assert!((500..2000).contains(&longest(1500)?));
    Ok(())
}

/// As long as nobody knows what the line takes, a reply is not longer.
#[test]
fn a_line_without_room_is_given_no_long_reply() -> Outcome {
    let options = Options {
        run_bytes: 6000,
        ..paced()
    };
    let (mut net, _, ask) = source(options, 200)?;
    let hub = net.hub(0)?;
    hub.received(LINK, Channel::First, &run(1, &ask).encode(), 1);
    hub.release(1);
    let space = 6000;
    let frame = Frame::Took { ask: 1, space }.encode();
    hub.received(LINK, Channel::First, &frame, 10);
    hub.go_on_with(LINK, 10);
    let given = bytes(&[hub.release(10)]);
    assert!((500..2000).contains(&given), "{given}");
    Ok(())
}

/// The driver says how long the disk took, and the source is told a length.
#[test]
fn a_node_with_a_slow_disk_wishes_for_long_replies() -> Outcome {
    for (millis, least) in [(0, 1500), (1000, 6000)] {
        let slow = Options {
            run_bytes: 6000,
            slow_ms: 20,
            ..small()
        };
        let (mut net, _) = behind(slow, 200)?;
        net.spy = Some(Vec::new());
        net.dial(1, 0)?;
        for _ in 0..2000 {
            let ready = net.ready();
            if ready.is_empty() {
                break;
            }
            for (link, end) in ready {
                net.step(link, end)?;
                net.hub(1)?.stored(millis);
            }
        }
        let sent = net.spy.take().unwrap_or_default();
        let spaces = sent
            .iter()
            .filter_map(|(_, bytes)| match Frame::decode(bytes).ok()? {
                Frame::Took { space, .. } => Some(space),
                _ => None,
            });
        assert_eq!(spaces.max(), Some(least));
        assert_eq!(net.stored(1)?, net.stored(0)?);
    }
    Ok(())
}

/// The peer takes longer each time, and the driver knows that it is not the
/// line. Then it is the line.
#[test]
fn a_slow_peer_is_no_slow_line() -> Outcome {
    let (mut net, _, ask) = source(paced(), 100)?;
    let mut most = given_for(&mut net, &run(1, &ask), 10)?;
    let mut now = 10_u64;
    for round in 1..6_u64 {
        now = now.saturating_add(round.saturating_mul(1000));
        net.hub(0)?.line(LINK, 5);
        let more = taken(&mut net, most, now)?;
        assert!(more > most, "{more} after {most}");
        most = more;
    }
    net.hub(0)?.line(LINK, 500);
    let more = taken(&mut net, most, now.saturating_add(100))?;
    assert!(more < most, "{more} after {most}");
    Ok(())
}

#[test]
fn a_turn_gives_one_reply() -> Outcome {
    let (mut net, _, ask) = source(small(), 100)?;
    give(&mut net, &run(1, &ask))?;
    give(&mut net, &run(2, &ask))?;
    for channel in Channel::ALL {
        for _ in 0..4 {
            net.hub(0)?.sent(LINK, channel);
        }
    }
    let mut of = Vec::new();
    for _ in 0..2 {
        let hub = net.hub(0)?;
        assert!(hub.goes_on(LINK));
        hub.go_on_with(LINK, 1);
        let given = answers(&hub.release(1));
        let [(id, _)] = given.as_slice() else {
            return Err(format!("{} replies", given.len()).into());
        };
        of.push(*id);
    }
    of.sort_unstable();
    assert_eq!(of, [1, 2], "the runs take turns");
    Ok(())
}

#[test]
fn enough_ends_a_run_with_one_last_answer() -> Outcome {
    let (mut net, _, ask) = source(small(), 100)?;
    let first = give(&mut net, &run(1, &ask))?;
    let after = give(&mut net, &Frame::Enough(1))?;
    let given: Vec<_> = answers(&first).into_iter().chain(answers(&after)).collect();
    assert!(
        matches!(given.as_slice(), [(1, Given::Run { .. }), (1, Given::Over)]),
        "{given:?}"
    );
    assert!(!net.hub(0)?.goes_on(LINK));
    // One that is over, or never was, is no fault.
    let more = give(&mut net, &Frame::Enough(1))?;
    assert_eq!((answers(&more).len(), closed(&more)), (0, Vec::new()));
    Ok(())
}

/// A run is an ask that is not answered to its end, and takes a place.
#[test]
fn runs_count_as_asks() -> Outcome {
    let few = Options { asks: 2, ..small() };
    let (mut net, _, ask) = source(few, 100)?;
    for id in 1..=2 {
        assert_eq!(closed(&give(&mut net, &run(id, &ask))?), []);
        net.hub(0)?.sent(LINK, Channel::Walk);
    }
    assert_eq!(closed(&give(&mut net, &run(3, &ask))?), [Closing::TooMany]);
    Ok(())
}

#[test]
fn a_number_names_one_run() -> Outcome {
    let (mut net, _, ask) = source(small(), 100)?;
    give(&mut net, &run(1, &ask))?;
    assert_eq!(closed(&give(&mut net, &run(1, &ask))?), [Closing::Garbage]);
    Ok(())
}

/// Each reply passes the limit on walks, as an ask for it would.
#[test]
fn a_run_costs_as_much_as_its_asks() -> Outcome {
    let limits = [(
        kind::WALK.to_owned(),
        Limit {
            count: 3,
            every_ms: 60_000,
        },
    )];
    let (mut net, _, ask) = source(
        Options {
            limits: limits.into(),
            ..small()
        },
        100,
    )?;
    let first = give(&mut net, &run(1, &ask))?;
    let given = whole_run(&mut net, first)?;
    assert!(
        matches!(
            given.as_slice(),
            [
                Given::Run { .. },
                Given::Run { .. },
                Given::Run { .. },
                Given::Later(1..)
            ]
        ),
        "{}",
        given.len()
    );
    Ok(())
}

/// The right to read ends in the middle of a run. None of the rest is given.
#[test]
fn a_run_ends_with_the_right_to_it() -> Outcome {
    let (mut net, project) = alone(small())?;
    let reader = net.add("reader", options())?;
    let key = net.key(reader)?;
    let grant = Grant {
        holder: Holder::Node(NodeId::of_first_key(&key)),
        access: Access::Read,
        scope: myko_entry::Scope::Root,
        not_before: None,
        not_after: None,
    };
    let grant = net.local(0, |node| node.state(project, Statement::Grant(grant)))??;
    for note in 0..200 {
        net.write(0, project, &format!("note {note}"), &[7; 100])?;
    }
    net.local(reader, |node| node.want(project, [Part::All]))??;
    net.name(reader, 0, About::Everything)?;
    net.dial(reader, 0)?;
    for _ in 0..60 {
        for (link, end) in net.ready() {
            net.step(link, end)?;
        }
        if net.stored(reader)?.len() > 20 {
            break;
        }
    }
    let before = net.stored(reader)?.len();
    assert!((20..150).contains(&before), "{before} entries");
    net.spy = Some(Vec::new());
    let removed = Removed::Statement(grant.header().id());
    let removal = Removal::new(removed, Vec::new()).ok_or("no removal")?;
    net.local(0, |node| node.state(project, Statement::Removal(removal)))??;
    for _ in 0..5 {
        net.settle()?;
        net.pass(100)?;
    }
    let sent = net.spy.take().unwrap_or_default();
    let more = sent.iter().filter(|(at, _)| *at == 0);
    let given: usize = more.map(|(_, bytes)| given_in(bytes).len()).sum();
    assert_eq!(given, 0);
    Ok(())
}

type Asker = (Net, Hand, PublicKey, Root, (u64, Ask));

/// The hub with an empty node, and a peer that has a project it wants. Gives
/// the first ask for it.
fn asker(notes: usize) -> Outcome<Asker> {
    asker_of(notes, "source")
}

/// The same with a source of this name. One that is not the owner's is asked
/// because it is named.
fn asker_of(notes: usize, name: &str) -> Outcome<Asker> {
    asker_with(small(), notes, name)
}

fn asker_with(options: Options, notes: usize, name: &str) -> Outcome<Asker> {
    let (mut net, project) = behind(options, notes)?;
    let key = net.key(1)?;
    let hand = Hand::new(name);
    let hub = net.hub(1)?;
    hub.name(hand.keys.public(), About::Everything);
    hand.enter(hub);
    let mut terms = terms();
    terms.kinds.push(kind::RUN.into());
    let mut waiting = asks(&hand.give(hub, &Frame::Terms(terms)));
    while let Some((id, kind, body)) = waiting.pop() {
        let ask = Ask::decode(&body);
        if let Ok(ask) = &ask
            && *ask.root() == project
        {
            assert_eq!(kind, kind::RUN);
            return Ok((net, hand, key, project, (id, ask.clone())));
        }
        let body = match ask {
            Ok(ask) => {
                net.hub(0)?
                    .local(|node| node.serve_on(&key, &ask.encode(), 1500))??
                    .0
            }
            Err(_) => Vec::new(),
        };
        let outcome = Given::Body(body);
        let answer = Frame::Answer { id, outcome };
        waiting.extend(asks(&hand.give(net.hub(1)?, &answer)));
    }
    Err("no ask for the project".into())
}

/// The source goes on with something else than what this node would ask. It is
/// told to stop, what still comes is passed over, and the next ask is its own.
#[test]
fn a_run_that_goes_elsewhere_is_left() -> Outcome {
    let (mut net, hand, key, project, (id, ask)) = asker(60)?;
    let (reply, coming) = net
        .hub(0)?
        .local(|node| node.serve_on(&key, &ask.encode(), 1500))??;
    let coming = coming.ok_or("it goes on")?;
    let (second, _) = net
        .hub(0)?
        .local(|node| node.serve_next(&key, coming, 1500))??;
    let outcome = Given::Run {
        reply,
        next: [0; 32],
    };
    let given = given_in(
        &Frame::Answer {
            id,
            outcome: outcome.clone(),
        }
        .encode(),
    );
    let hub = net.hub(1)?;
    let released = hand.give(hub, &Frame::Answer { id, outcome });
    assert!(frames(&released).contains(&Frame::Enough(id)));
    let mut own = asks(&released);
    own.retain(|(_, kind, _)| kind == kind::RUN);
    let [(other, _, body)] = own.as_slice() else {
        return Err(format!("{} asks", own.len()).into());
    };
    assert_ne!(*other, id);
    // It lists what it was given.
    let Ask::Entries { root, tips, .. } = Ask::decode(body)? else {
        return Err("another ask".into());
    };
    assert_eq!(root, project);
    assert!(tips.iter().any(|(_, tip)| given.contains(tip)));
    // One that was on its way.
    let held = hub.known_front(&project)?;
    let outcome = Given::Run {
        reply: second,
        next: [0; 32],
    };
    let released = hand.give(hub, &Frame::Answer { id, outcome });
    assert_eq!(
        (frames(&released), closed(&released)),
        (Vec::new(), Vec::new())
    );
    assert_eq!(hub.known_front(&project)?, held);
    let outcome = Given::Over;
    let released = hand.give(hub, &Frame::Answer { id, outcome });
    assert_eq!(
        (asks(&released), closed(&released)),
        (Vec::new(), Vec::new())
    );
    Ok(())
}

/// The source is no longer one to ask, in the middle of a run.
#[test]
fn a_run_ends_with_the_right_to_ask() -> Outcome {
    let (mut net, hand, key, _, (id, ask)) = asker_of(60, "stranger")?;
    let (reply, then) = net
        .hub(0)?
        .local(|node| node.serve_on(&key, &ask.encode(), 1500))??;
    let outcome = Given::Run {
        reply,
        next: then.ok_or("it goes on")?.digest(),
    };
    let hub = net.hub(1)?;
    hub.name(hand.keys.public(), About::Roots([].into()));
    let released = hand.give(hub, &Frame::Answer { id, outcome });
    assert!(frames(&released).contains(&Frame::Enough(id)));
    let is_asked = |(_, kind, _): &(_, String, _)| kind == kind::RUN;
    assert!(!asks(&released).iter().any(is_asked));
    Ok(())
}

/// The same entries again and again, each time as what this node would ask
/// next. Each reply costs the walk, so it ends.
#[test]
fn a_run_that_repeats_itself_is_not_taken_for_ever() -> Outcome {
    let (mut net, hand, key, _, (id, ask)) = asker(60)?;
    let (reply, coming) = net
        .hub(0)?
        .local(|node| node.serve_on(&key, &ask.encode(), 1500))??;
    let coming = coming.ok_or("it goes on")?.digest();
    let hub = net.hub(1)?;
    for count in 0..100 {
        let reply = reply.clone();
        let outcome = Given::Run {
            reply,
            next: coming,
        };
        let released = hand.give(hub, &Frame::Answer { id, outcome });
        if frames(&released).contains(&Frame::Enough(id)) || !closed(&released).is_empty() {
            println!("left after {count}");
            return Ok(());
        }
    }
    Err("it is taken for ever".into())
}

/// A source that was told to stop, and goes on all the same. It may send what
/// it may have had on its way, and nothing after that.
#[test]
fn a_run_that_was_left_does_not_go_on_for_ever() -> Outcome {
    let most = 20_000;
    let few = Options {
        whole_bytes: most,
        frame_bytes: most,
        ..small()
    };
    let (mut net, hand, key, _, (id, ask)) = asker_with(few, 60, "source")?;
    let (reply, _) = net
        .hub(0)?
        .local(|node| node.serve_on(&key, &ask.encode(), 1500))??;
    let hub = net.hub(1)?;
    let run = Frame::Answer {
        id,
        outcome: Given::Run {
            reply,
            next: [0; 32],
        },
    };
    let mut own = asks(&hand.give(hub, &run));
    // Those that the peer left open before this one.
    own.extend((0..id).map(|id| (id, String::new(), Vec::new())));
    let size = run.encode().len();
    let mut came = 0;
    let held = net.stored(1)?;
    let hub = net.hub(1)?;
    for now in (1..1_000_000).step_by(1000) {
        // All else is answered as it should be.
        while let Some((id, kind, _)) = own.pop() {
            let outcome = match kind.as_str() {
                kind::NEWS => Given::Body(Vec::new()),
                _ => Given::Later(1000),
            };
            let answer = Frame::Answer { id, outcome };
            own.extend(asks(&hand.give_at(hub, &answer, now)));
        }
        let released = hand.give_at(hub, &run, now);
        own.extend(asks(&released));
        let ends = closed(&released);
        hub.tick(now);
        own.extend(asks(&hub.release(now)));
        came += size;
        if let [why] = ends.as_slice() {
            assert_eq!(*why, Closing::Unasked);
            assert!(came > most, "too early, after {came} bytes");
            assert!(came <= most + 3 * size, "too late, after {came} bytes");
            assert_eq!(net.stored(1)?, held, "it kept what it passed over");
            return Ok(());
        }
    }
    Err("it goes on for ever".into())
}

/// What is left may be empty each time.
#[test]
fn a_run_that_was_left_does_not_go_on_with_nothing() -> Outcome {
    let most = 20_000;
    let few = Options {
        whole_bytes: most,
        frame_bytes: most,
        ..small()
    };
    let (mut net, hand, _, _, (id, _)) = asker_with(few, 60, "source")?;
    let hub = net.hub(1)?;
    let run = |reply| Frame::Answer {
        id,
        outcome: Given::Run {
            reply,
            next: [0; 32],
        },
    };
    hand.give(hub, &run(Reply::Nothing.encode()));
    for _ in 0..most {
        if let [why] = closed(&hand.give(hub, &run(Vec::new()))).as_slice() {
            assert_eq!(*why, Closing::Unasked);
            return Ok(());
        }
    }
    Err("it goes on for ever".into())
}

/// Of a long reply that it may not send any more, nothing but the first part is
/// taken.
#[test]
fn a_run_that_was_left_begins_no_other_long_reply() -> Outcome {
    let most = 20_000;
    let few = Options {
        whole_bytes: most,
        frame_bytes: most,
        ..small()
    };
    let (mut net, hand, _, _, (id, _)) = asker_with(few, 60, "source")?;
    let hub = net.hub(1)?;
    let run = |reply| Frame::Answer {
        id,
        outcome: Given::Run {
            reply,
            next: [0; 32],
        },
    };
    hand.give(hub, &run(Reply::Nothing.encode()));
    for _ in 0..3 {
        let released = hand.give(hub, &run(vec![0; 9_000]));
        assert_eq!(closed(&released), []);
    }
    let first = Frame::Part {
        left: 5_000,
        bytes: run(vec![0; 9_000])
            .encode()
            .into_iter()
            .take(4_000)
            .collect(),
    };
    assert_eq!(closed(&hand.give(hub, &first)), [Closing::Unasked]);
    Ok(())
}

/// A source on a slow line had a reply on its way when it was told to stop.
/// The parts of it go on to come, one each five seconds, for longer than an ask
/// may take without a sign.
#[test]
fn a_slow_line_may_finish_the_reply_that_it_had_begun() -> Outcome {
    let (mut net, hand, key, _, (id, ask)) = asker(60)?;
    let (first, coming) = net
        .hub(0)?
        .local(|node| node.serve_on(&key, &ask.encode(), 1500))??;
    let coming = coming.ok_or("it goes on")?;
    let (second, _) = net
        .hub(0)?
        .local(|node| node.serve_next(&key, coming, 1500))??;
    let hub = net.hub(1)?;
    let given = |reply| Frame::Answer {
        id,
        outcome: Given::Run {
            reply,
            next: [0; 32],
        },
    };
    let released = hand.give(hub, &given(first));
    assert!(frames(&released).contains(&Frame::Enough(id)));
    let mut waiting = asks(&released);
    waiting.extend((0..id).map(|id| (id, String::new(), Vec::new())));
    let whole = given(second).encode();
    let mut left = whole.len();
    let mut now = 1;
    for part in whole.chunks(whole.len().div_ceil(20)) {
        now += 5000;
        left -= part.len();
        // The other asks are answered in time.
        while let Some((id, kind, _)) = waiting.pop() {
            let outcome = match kind.as_str() {
                kind::NEWS => Given::Body(Vec::new()),
                _ => Given::Later(1000),
            };
            let answer = Frame::Answer { id, outcome };
            waiting.extend(asks(&hand.give_at(hub, &answer, now)));
        }
        let part = Frame::Part {
            left: u64::try_from(left)?,
            bytes: part.to_vec(),
        };
        hub.received(LINK, Channel::Bulk, &part.encode(), now);
        hub.tick(now);
        let released = hub.release(now);
        waiting.extend(asks(&released));
        assert_eq!(closed(&released), [], "at {now}, {left} bytes left");
    }
    assert!(now > 2 * options().answer_ms);
    // Its last word comes too, and the ask is over.
    let over = Frame::Answer {
        id,
        outcome: Given::Over,
    };
    assert_eq!(closed(&hand.give_at(hub, &over, now)), []);
    Ok(())
}

/// The source finishes the reply of which some parts went, drops those that
/// wait, and says that it is over.
#[test]
fn a_source_that_is_told_to_stop_begins_no_other_reply() -> Outcome {
    let parts = Options {
        reply_bytes: 3000,
        ahead_bytes: 1000,
        ..small()
    };
    let (mut net, _, ask) = source(parts, 60)?;
    let mut all = vec![give(&mut net, &run(1, &ask))?];
    all.extend(turns(&mut net)?);
    all.push(give(&mut net, &Frame::Enough(1))?);
    for _ in 0..100 {
        let hub = net.hub(0)?;
        for channel in Channel::ALL {
            hub.sent(LINK, channel);
        }
        all.push(hub.release(1));
    }
    let (mut message, mut whole) = (Vec::new(), Vec::new());
    for frame in all.iter().flat_map(frames) {
        match frame {
            Frame::Part { left, bytes } => {
                message.extend(bytes);
                if left == 0 {
                    whole.push(Frame::decode(&std::mem::take(&mut message))?);
                }
            }
            frame => whole.push(frame),
        }
    }
    whole.retain(|frame| matches!(frame, Frame::Answer { id: 1, .. }));
    assert!(message.is_empty(), "one was not finished");
    let [first, last] = whole.as_slice() else {
        return Err(format!("{} answers", whole.len()).into());
    };
    let is_run = |outcome: &_| matches!(outcome, Given::Run { .. });
    assert!(matches!(first, Frame::Answer { outcome, .. } if is_run(outcome)));
    assert!(matches!(
        last,
        Frame::Answer {
            outcome: Given::Over,
            ..
        }
    ));
    Ok(())
}

/// A reply that waits behind the one of another run is dropped, and the run is
/// over at once.
#[test]
fn a_reply_that_waits_does_not_begin_after_enough() -> Outcome {
    let parts = Options {
        reply_bytes: 3000,
        ahead_bytes: 1000,
        ..small()
    };
    let (mut net, _, ask) = source(parts, 60)?;
    give(&mut net, &run(1, &ask))?;
    give(&mut net, &run(2, &ask))?;
    let mut all = vec![give(&mut net, &Frame::Enough(2))?];
    for _ in 0..100 {
        let hub = net.hub(0)?;
        for channel in Channel::ALL {
            hub.sent(LINK, channel);
        }
        all.push(hub.release(1));
    }
    let mut message = Vec::new();
    let mut second = Vec::new();
    for frame in all.iter().flat_map(frames) {
        let whole = match frame {
            Frame::Part { left, bytes } => {
                message.extend(bytes);
                if left > 0 {
                    continue;
                }
                // The first one began before this was looked at.
                let whole = Frame::decode(&std::mem::take(&mut message));
                let Ok(whole) = whole else { continue };
                whole
            }
            whole => whole,
        };
        if let Frame::Answer { id: 2, outcome } = whole {
            second.push(outcome);
        }
    }
    assert!(matches!(second.as_slice(), [Given::Over]), "{second:?}");
    Ok(())
}

/// A source has no more on its way than the peer takes in one message, however
/// fast the driver writes it.
#[test]
fn no_more_is_given_ahead_than_the_peer_takes_in_one_message() -> Outcome {
    for run_wait_ms in [0, 1_000_000] {
        let options = Options {
            run_wait_ms,
            ..small()
        };
        let (mut net, hand, ask) = source(options, 200)?;
        let few = myko_peer::Terms {
            frame_bytes: 8000,
            whole_bytes: 8000,
            ..terms()
        };
        hand.give(net.hub(0)?, &Frame::Terms(few));
        let first = give(&mut net, &run(1, &ask))?;
        let given = whole_run(&mut net, first)?;
        let sizes = given.into_iter().map(|outcome| {
            let Given::Run { reply, .. } = outcome else {
                return 0;
            };
            reply.len()
        });
        let size: usize = sizes.sum();
        assert!(size > 1000 && size <= 8000, "{size}");
    }
    Ok(())
}

/// A source gives what this node cannot believe, and never says so. There is no
/// room for it, which is an end and no fault, and nothing begins again by itself.
#[test]
fn a_walk_without_room_ends_and_does_not_begin_again() -> Outcome {
    let tight = Options {
        walk_idle: 16,
        walk_unproved: 1,
        ..small()
    };
    let (mut net, hand, key, project, first) = asker_with(tight, 3, "stranger")?;
    let guest = net.add("guest", options())?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&net.key(guest)?)),
        access: Access::Write,
        scope: myko_entry::Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = net.local(0, |node| node.state(project, grant))??;
    let grant = grant.header().id();
    net.local(guest, |node| node.want(project, [Part::All]))??;
    net.name(guest, 0, About::Everything)?;
    net.name(0, guest, About::Everything)?;
    net.dial(guest, 0)?;
    net.settle()?;
    let draft = relaxed("a", "title", b"who wrote this")?;
    let written = net.local(guest, |node| node.write_under(project, grant, draft))??;
    net.settle()?;
    assert!(net.stored(0)?.contains(&(written.header().id(), true)));
    let mut waiting = vec![(first.0, kind::RUN.to_owned(), first.1.encode())];
    let mut walks = 0;
    let mut now = 1;
    let mut short = Vec::new();
    // The second time the same setting is given again, and is as small.
    for round in 0..2 {
        while let Some((id, kind, body)) = waiting.pop() {
            let outcome = match Ask::decode(&body) {
                _ if kind == kind::NEWS => Given::Body(Vec::new()),
                Ok(ask) => {
                    walks += i32::from(*ask.root() == project);
                    let given = net
                        .hub(0)?
                        .local(|node| node.serve_on(&key, &ask.encode(), 1 << 20))??;
                    let mut reply = Reply::decode(&given.0)?;
                    if let Reply::Entries { entries, .. } | Reply::Named { entries, .. } =
                        &mut reply
                    {
                        entries.retain(|entry| {
                            Unverified::decode(entry)
                                .is_ok_and(|entry| entry.header().id() != grant)
                        });
                    }
                    Given::Body(reply.encode())
                }
                Err(_) => Given::Later(1000),
            };
            assert!(walks < 200, "it begins again and again");
            now += 1;
            let answer = Frame::Answer { id, outcome };
            let released = hand.give_at(net.hub(1)?, &answer, now);
            assert_eq!(closed(&released), Vec::new());
            let is_blamed = |event: &Event| matches!(event, Event::AtFault { .. });
            assert!(!released.events.iter().any(is_blamed), "{released:?}");
            short.extend(too_small(&released));
            waiting.extend(asks(&released));
        }
        if round == 0 {
            let hub = net.hub(1)?;
            hub.set_walk_limits(16, 1, 0);
            waiting = asks(&hub.release(now));
            assert!(!waiting.is_empty(), "it does not try again");
        }
    }
    // Nothing new is said, so no time brings another ask.
    for _ in 0..20 {
        now += 1000;
        let hub = net.hub(1)?;
        hub.tick(now);
        let released = hub.release(now);
        assert_eq!(closed(&released), []);
        let again = asks(&released);
        assert!(again.is_empty(), "it asks again: {again:?}");
        short.extend(too_small(&released));
    }
    // It was said once, with the peer, the root and the setting.
    let source = hand.keys.public();
    let [(peer, root, Setting::WalkUnproved, needs)] = short.as_slice() else {
        return Err(format!("{short:?}").into());
    };
    assert_eq!((*peer, *root), (source, project));
    assert!(*needs > 1);
    // With more room it asks at once.
    let hub = net.hub(1)?;
    hub.set_walk_limits(16, usize::try_from(*needs)?, 0);
    let again = asks(&hub.release(now));
    assert!(
        again.iter().any(|(_, kind, _)| kind == kind::RUN),
        "{again:?} {needs}"
    );
    assert!(
        !net.stored(1)?
            .iter()
            .any(|(id, _)| *id == written.header().id())
    );
    Ok(())
}

/// Every walk that is said to have ended for a setting.
fn too_small(released: &Released) -> Vec<(PublicKey, Root, Setting, u64)> {
    let ends = released.events.iter().filter_map(|event| match event {
        Event::TooSmall {
            peer,
            root,
            setting,
            needs,
        } => Some((*peer, *root, *setting, *needs)),
        _ => None,
    });
    ends.collect()
}

#[test]
fn only_a_walk_is_answered_with_a_run() -> Outcome {
    let (mut net, project) = behind(small(), 1)?;
    let hand = Hand::new("asker");
    let hub = net.hub(0)?;
    hand.enter(hub);
    let mut open = asks(&hand.give(hub, &Frame::Terms(terms())));
    let draft = myko_proof_slice::relaxed("own", "title", b"1")?;
    hub.local(|node| node.write_seen(project, draft))??;
    open.extend(asks(&hub.release(2)));
    let news = open.into_iter().find(|(_, kind, _)| kind == kind::NEWS);
    let (id, ..) = news.ok_or("no news")?;
    let outcome = Given::Run {
        reply: Reply::Nothing.encode(),
        next: [0; 32],
    };
    let released = hand.give(net.hub(0)?, &Frame::Answer { id, outcome });
    assert_eq!(closed(&released), [Closing::Garbage]);
    Ok(())
}

/// More roots than places. The long ones make way, so each has something long
/// before any is whole.
#[test]
fn a_run_makes_way_for_the_walks_that_wait() -> Outcome {
    const ROOTS: usize = 6;
    let mut net = Net::default();
    let source = net.add("source", options())?;
    let few = Options { asks: 2, ..small() };
    let asker = net.add("asker", few)?;
    let mut projects = Vec::new();
    for _ in 0..ROOTS {
        let (_, project) = net.found(&[source, asker])?;
        for note in 0..100 {
            net.write(source, project, &format!("note {note}"), &[7; 100])?;
        }
        projects.push(project);
    }
    net.name(source, asker, About::Everything)?;
    net.name(asker, source, About::Everything)?;
    net.dial(asker, source)?;
    loop {
        let mut begun = 0;
        for root in &projects {
            let listed = net.node(asker)?.list(*root, &Part::All)?.value.len();
            assert!(listed < 100, "whole after {begun} begun");
            begun += usize::from(listed > 0);
        }
        if begun == ROOTS {
            break;
        }
        let ready = net.ready();
        assert!(!ready.is_empty());
        for (link, end) in ready {
            net.step(link, end)?;
        }
    }
    net.settle()?;
    assert_eq!(net.stored(asker)?, net.stored(source)?);
    assert_eq!(net.closings, []);
    Ok(())
}

/// A source that ends each run before it gave anything. That is as good as a
/// refusal, so the next ask waits.
#[test]
fn a_run_that_ends_with_nothing_is_not_asked_for_at_once() -> Outcome {
    let (mut net, hand, .., (id, _)) = asker(5)?;
    let hub = net.hub(1)?;
    let over = Frame::Answer {
        id,
        outcome: Given::Over,
    };
    let released = hand.give(hub, &over);
    let mut asked = asks(&released);
    asked.retain(|(_, kind, _)| kind == kind::RUN);
    assert_eq!((asked.len(), closed(&released)), (0, Vec::new()));
    // It is asked again after a while.
    let later = small().again_first_ms.saturating_add(2);
    hub.tick(later);
    let released = hub.release(later);
    assert_eq!(closed(&released), []);
    let mut asked = asks(&released);
    asked.retain(|(_, kind, _)| kind == kind::RUN);
    assert_eq!(asked.len(), 1);
    Ok(())
}
