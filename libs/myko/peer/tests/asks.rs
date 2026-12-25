//! When an ask ends without an answer, and how much a peer has this node hold
//! in parts.

#![allow(clippy::panic_in_result_fn)]

mod common;

use common::{
    Net, Outcome, TestHub,
    hand::{BINDING, Hand, LINK, alone, closed, frames, give_on, quiet},
    options,
};
use myko_entry::Signer as _;
use myko_peer::{
    About, Channel, Closing, Each, Event, Frame, Limit, LinkId, Options, Out, Outcome as Given,
    Released, Terms, kind,
};

const WAIT: u64 = 1000;

/// A hub that asked a peer so many things, all of which left.
fn asked(count: u8) -> Outcome<(Net, Hand, Vec<u64>)> {
    let settings = Options {
        answer_ms: WAIT,
        ..options()
    };
    let (mut net, hand) = quiet(settings)?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    let mut open = Vec::new();
    for byte in 0..count {
        open.push(hub.ask(&peer, "echo", vec![byte]).ok_or("no ask")?);
    }
    hub.release(1);
    Ok((net, hand, open))
}

/// What the hub makes of `now`.
fn tick(hub: &mut TestHub, now: u64) -> (Vec<Closing>, Vec<Frame>) {
    hub.tick(now);
    let released = hub.release(now);
    (closed(&released), frames(&released))
}

/// When the hub cuts the peer off, which does `other` each 900 ms.
fn cut_at(hub: &mut TestHub, mut other: impl FnMut(&mut TestHub, u64)) -> Option<u64> {
    (100..5000).step_by(100).find(|now| {
        if now % 900 == 0 {
            other(hub, *now);
        }
        !tick(hub, *now).0.is_empty()
    })
}

fn part_of(answer: &[u8], from: usize, size: usize) -> Frame {
    let upto = from.saturating_add(size).min(answer.len());
    Frame::Part {
        left: u64::try_from(answer.len().saturating_sub(upto)).unwrap_or(0),
        bytes: answer.get(from..upto).unwrap_or_default().to_vec(),
    }
}

fn answer(id: u64) -> Vec<u8> {
    let outcome = Given::Body(vec![1; 1000]);
    Frame::Answer { id, outcome }.encode()
}

#[test]
fn an_ask_ends_whatever_else_comes() -> Outcome {
    let tell = Frame::Tell {
        kind: kind::LIVE.into(),
        body: vec![1],
    };
    let ask = Frame::Ask {
        id: 0,
        kind: "vote".into(),
        body: vec![1],
    };
    for frame in [Frame::Unknown("x".into()), tell, ask] {
        let (mut net, _, _) = asked(8)?;
        let cut = cut_at(net.hub(0)?, |hub, now| {
            for channel in Channel::ALL {
                give_on(hub, channel, &frame, now);
                hub.sent(LINK, channel);
            }
        });
        // It was asked at 1, and it is looked at each 100.
        assert_eq!(cut, Some(1100), "{frame:?}");
    }
    // An answer that came already brings no other ask nearer to its end.
    let (mut net, _, open) = asked(2)?;
    let first = *open.first().ok_or("no ask")?;
    let cut = cut_at(net.hub(0)?, |hub, now| {
        let outcome = Given::Body(Vec::new());
        give_on(
            hub,
            Channel::Live,
            &Frame::Answer { id: first, outcome },
            now,
        );
    });
    assert_eq!(cut, Some(1900));
    Ok(())
}

#[test]
fn a_frame_that_is_here_in_part_may_be_the_answer_if_it_began_in_time() -> Outcome {
    let (mut net, _, _) = asked(1)?;
    let mut size = 0;
    let cut = cut_at(net.hub(0)?, |hub, now| {
        size += 10;
        if now < 3000 {
            hub.moved(LINK, Channel::Bulk, size, now);
        }
    });
    assert_eq!(cut, Some(3700));
    // One after the other puts nothing off.
    let (mut net, _, _) = asked(1)?;
    let cut = cut_at(net.hub(0)?, |hub, now| {
        give_on(hub, Channel::Bulk, &Frame::Unknown("x".into()), now);
        hub.moved(LINK, Channel::Bulk, 10, now);
    });
    // The one from 900 on was there in time. The next one was not.
    assert_eq!(cut, Some(1800));
    // The same of whole ones that wait for this node.
    let (mut net, _, _) = asked(1)?;
    let hub = net.hub(0)?;
    hub.waits(LINK, Channel::Walk, 500);
    assert_eq!(tick(hub, 1499).0, []);
    assert_eq!(tick(hub, 1500).0, [Closing::Silent]);
    Ok(())
}

#[test]
fn a_proof_that_waits_for_this_node_is_not_late() -> Outcome {
    let (mut net, _) = quiet(options())?;
    let hub = net.hub(0)?;
    let hello = hub.options().hello_ms;
    hub.attach(LinkId(1), BINDING, None, None, 10_000);
    hub.waits(LinkId(1), Channel::First, 11_000);
    // One that comes slowly has no more time by that.
    hub.moved(LinkId(1), Channel::First, 10, 12_000);
    assert_eq!(tick(hub, 10_999 + hello).0, []);
    assert_eq!(tick(hub, 11_000 + hello).0, [Closing::Silent]);
    Ok(())
}

#[test]
fn an_answer_gives_time_to_its_ask_and_to_those_that_left_after_it() -> Outcome {
    for (which, expected) in [(0, None), (1, Some(1100))] {
        let (mut net, _, open) = asked(2)?;
        let bytes = answer(*open.get(which).ok_or("no ask")?);
        let mut from = 0;
        let cut = cut_at(net.hub(0)?, |hub, now| {
            give_on(hub, Channel::Live, &part_of(&bytes, from, 50), now);
            from += 50;
        });
        // The first ask waits for no answer to the second.
        assert_eq!(cut, expected, "{which}");
    }
    Ok(())
}

#[test]
fn an_ask_that_is_still_on_its_way_does_not_run_out() -> Outcome {
    let (mut net, hand, _) = asked(0)?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    hub.ask(&peer, "echo", vec![1; 9000]).ok_or("no ask")?;
    // What goes after it brings it no nearer.
    assert!(hub.tell(&peer, kind::LIVE, vec![1; 100_000]));
    hub.release(1);
    let hearing = |hub: &mut TestHub, live, now| {
        let came = Each {
            live,
            ..Each::default()
        };
        give_on(hub, Channel::First, &Frame::Hearing(came), now);
    };
    for step in 1..=10 {
        hearing(hub, step * 1000, step * 900);
        assert_eq!(tick(hub, step * 900 + 50).0, []);
    }
    for live in [11_000, 5000, 20_000, 10_000_000, u64::MAX] {
        hearing(hub, live, 9900);
    }
    assert_eq!(tick(hub, 9999).0, []);
    assert_eq!(tick(hub, 10_000).0, [Closing::Silent]);
    Ok(())
}

#[test]
fn a_node_says_what_came_of_the_other_end() -> Outcome {
    let (mut net, _) = quiet(options())?;
    let hub = net.hub(0)?;
    let said = |frames: Vec<Frame>| {
        frames.into_iter().find_map(|frame| match frame {
            Frame::Hearing(came) => Some(came),
            _ => None,
        })
    };
    let start = 10_000;
    let first = said(tick(hub, start).1).ok_or("nothing said")?;
    // The peer waits four seconds for an answer, so it is told each second.
    hub.moved(LINK, Channel::Bulk, 1000, start);
    assert_eq!(said(tick(hub, start + 999).1), None);
    let one = said(tick(hub, start + 1000).1).ok_or("nothing said")?;
    assert_eq!((first.bulk, one.bulk, one.walk), (0, 1000, first.walk));
    // Nothing new came since, so there is nothing to say.
    assert_eq!(said(tick(hub, start + 9000).1), None);
    // It is said though something else goes to the peer.
    hub.moved(LINK, Channel::Bulk, 3000, start + 9000);
    let live = Frame::Ask {
        id: 0,
        kind: "echo".into(),
        body: vec![1],
    };
    give_on(hub, Channel::Live, &live, start + 9500);
    let two = said(tick(hub, start + 10_000).1).ok_or("nothing said")?;
    let size = u64::try_from(live.encode().len())?;
    assert_eq!((two.bulk, two.live), (3000, first.live + size));
    Ok(())
}

// What a peer has this node hold.

#[test]
fn an_announced_answer_to_nothing_ends_the_connection() -> Outcome {
    let (mut net, _, open) = asked(1)?;
    let hub = net.hub(0)?;
    let other = answer(open.iter().max().ok_or("no ask")? + 1);
    // What it answers shows only in the third part.
    let mut seen = Vec::new();
    for from in [0, 15, 30] {
        seen.push(closed(&give_on(
            hub,
            Channel::Bulk,
            &part_of(&other, from, 15),
            2,
        )));
    }
    assert_eq!(seen, [vec![], vec![], vec![Closing::Unasked]]);
    Ok(())
}

#[test]
fn the_parts_of_all_channels_have_one_limit() -> Outcome {
    let settings = Options {
        whole_bytes: 10_000,
        frame_bytes: 5000,
        ..options()
    };
    let (mut net, _) = quiet(settings)?;
    let hub = net.hub(0)?;
    let ask = |id| Frame::Ask {
        id,
        kind: "echo".into(),
        body: vec![1; 3900],
    };
    let first = |id: u64| part_of(&ask(id).encode(), 0, 100);
    for (id, channel) in [(1, Channel::Live), (2, Channel::Walk)] {
        assert_eq!(closed(&give_on(hub, channel, &first(id), 2)), []);
    }
    // One that is whole makes room again.
    let rest = part_of(&ask(1).encode(), 100, 9000);
    assert_eq!(closed(&give_on(hub, Channel::Live, &rest, 2)), []);
    assert_eq!(closed(&give_on(hub, Channel::Live, &first(3), 2)), []);
    let released = give_on(hub, Channel::Bulk, &first(4), 2);
    assert_eq!(closed(&released), [Closing::TooLong]);
    Ok(())
}

/// Two hubs that each hold no more than 300,000 bytes in parts, and answer
/// two kinds on two channels.
fn narrow() -> Outcome<(Net, LinkId)> {
    let mut net = Net::default();
    let settings = || Options {
        whole_bytes: 300_000,
        frame_bytes: 100_000,
        ahead_bytes: 10_000,
        channels: [("two".to_owned(), Channel::Walk)].into(),
        ..options()
    };
    for (at, name) in ["one", "two"].into_iter().enumerate() {
        net.add(name, settings())?;
        for name in ["one", "two"] {
            let echo = |_: &mut _, _: &_, body: &[u8]| Ok(body.to_vec());
            net.hub(at)?.on(name, Limit::NONE, Box::new(echo));
        }
    }
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    let link = net.dial(0, 1)?;
    net.settle()?;
    Ok((net, link))
}

#[test]
fn honest_nodes_stay_within_what_the_other_holds() -> Outcome {
    for seed in 0..20 {
        let (mut net, _) = narrow()?;
        net.mix = Some(common::Dice(seed));
        let peers = [net.key(1)?, net.key(0)?];
        for (at, peer) in peers.iter().enumerate() {
            for (kind, size) in [("one", 200_000), ("two", 200_000), ("one", 290_000)] {
                let ask = net.hub(at)?.ask(peer, kind, vec![1; size]);
                ask.ok_or("no ask")?;
            }
            net.release(at)?;
        }
        net.settle()?;
        assert_eq!(net.closings, [], "seed {seed}");
        for at in 0..2 {
            let events = &net.seat(at)?.events;
            let sizes = events.iter().filter_map(|event| match event {
                Event::Answered {
                    outcome: Some(Given::Body(body)),
                    ..
                } => Some(body.len()),
                _ => None,
            });
            assert_eq!(sizes.sum::<usize>(), 690_000, "seed {seed}");
        }
    }
    Ok(())
}

/// A line on which each frame takes most of the time that an ask has. Two
/// kinds have long answers on one channel, and the asks go on.
#[test]
fn a_busy_line_that_is_slow_is_not_silent() -> Outcome {
    let (mut net, link) = narrow()?;
    let peer = net.key(1)?;
    let wait = net.hub(0)?.options().answer_ms;
    let (mut open, mut answered) = (0_usize, 0);
    for round in 0..400_u64 {
        for (kind, size) in [("one", 50_000), ("other", 3), ("two", 60_000)] {
            let is_time = round < 200;
            if is_time && net.hub(0)?.ask(&peer, kind, vec![1; size]).is_some() {
                open += 1;
            }
        }
        net.release(0)?;
        // The way there is quick, and back comes one frame on each channel.
        while net.step(link, 1)? {}
        for channel in Channel::ALL {
            if let Some((to, frame)) = net.take_of(link, 0, channel)? {
                net.hand(link, to, &frame)?;
            }
        }
        net.release(0)?;
        net.pass(wait * 9 / 10)?;
        answered = net.seat(0)?.events.iter().fold(0, |count, event| {
            count
                + usize::from(matches!(
                    event,
                    Event::Answered {
                        outcome: Some(_),
                        ..
                    }
                ))
        });
        assert_eq!(net.closings, [], "round {round}, {answered} of {open}");
    }
    assert!(open > 20 && answered == open, "{answered} of {open}");
    Ok(())
}

#[test]
fn a_message_that_waits_for_room_is_not_overtaken_for_ever() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    let hand = Hand::new("server 1");
    hub.name(hand.keys.public(), About::Everything);
    let mut terms: Terms = common::hand::terms();
    terms.frame_bytes = 1000;
    terms.whole_bytes = 10_000;
    terms.kinds = vec!["one".into(), kind::VOTE.into()];
    // The peer tells at once how much came.
    let mut handed = Each::<u64>::default();
    let mut order = Vec::new();
    let mut count = |released: &Released, handed: &mut Each<u64>| {
        for out in &released.out {
            if let Out::Send(_, channel, bytes) = out
                && let Ok(frame) = Frame::decode(bytes)
                && !matches!(frame, Frame::Hearing(_) | Frame::Hello(_))
            {
                *handed.of_mut(*channel) += u64::try_from(bytes.len()).unwrap_or(0);
                if matches!(frame, Frame::Part { .. }) && order.last() != Some(channel) {
                    order.push(*channel);
                }
            }
        }
    };
    count(&hand.enter(hub), &mut handed);
    count(&hand.give(hub, &Frame::Terms(terms)), &mut handed);
    let peer = hand.keys.public();
    // Live has a long one under way, then First wants all of the room.
    assert!(hub.tell(&peer, "one", vec![1; 5000]));
    count(&hub.release(1), &mut handed);
    assert!(hub.tell(&peer, kind::VOTE, vec![2; 9500]));
    for _ in 0..3 {
        assert!(hub.tell(&peer, "one", vec![1; 5000]));
    }
    for _ in 0..20 {
        let released = hand.give(hub, &Frame::Hearing(handed));
        count(&released, &mut handed);
    }
    assert_eq!(order, [Channel::Live, Channel::First, Channel::Live]);
    Ok(())
}
