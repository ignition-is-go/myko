//! What goes on which channel, what each order on the line was good for, and
//! when a line is silent.

#![allow(clippy::panic_in_result_fn)]

mod common;

use common::{
    Dice, Net, Outcome, TestHub, group,
    hand::{BINDING, Hand, LINK, alone, asks, closed, frames, terms},
    options,
};
use myko_entry::{
    Access, EntryId, Grant, Holder, NodeId, Part, Removal, Removed, Root, Scope, Signer as _,
    Statement,
};
use myko_peer::{
    About, Channel, Closing, End, Event, Frame, Limit, LinkId, Options, Origin, Out,
    Outcome as Given, Released, kind,
};

const OTHERS: [Channel; 3] = [Channel::Live, Channel::Walk, Channel::Bulk];

/// What was sent, by channel, without saying that it was written.
fn sent(released: &Released) -> Vec<(Channel, Frame)> {
    let sent = released.out.iter().filter_map(|out| match out {
        Out::Send(_, channel, bytes) => Some((*channel, Frame::decode(bytes).ok()?)),
        _ => None,
    });
    sent.collect()
}

fn bytes_on(released: &Released, on: Channel) -> usize {
    let sent = released.out.iter().filter_map(|out| match out {
        Out::Send(_, channel, bytes) if *channel == on => Some(bytes.len()),
        _ => None,
    });
    sent.sum()
}

/// A hub with a named peer that knows its kinds, all of whose asks for walks
/// and news are answered with nothing.
fn quiet(settings: Options) -> Outcome<(Net, Hand)> {
    let (mut net, _) = alone(settings)?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    for name in [kind::VOTE, kind::LIVE, "other", "echo"] {
        hub.on(name, Limit::NONE, Box::new(|_, _, body| Ok(body.to_vec())));
    }
    hub.name(hand.keys.public(), About::Everything);
    hand.enter(hub);
    let mut terms = terms();
    terms.answer_ms = 4000;
    for name in [kind::VOTE, kind::LIVE, "other", "echo"] {
        terms.kinds.push(name.into());
    }
    let mut waiting = asks(&hand.give(hub, &Frame::Terms(terms)));
    while let Some((id, kind, _)) = waiting.pop() {
        let body = if kind == kind::NEWS {
            Vec::new()
        } else {
            myko_entry::Reply::Nothing.encode()
        };
        let outcome = Given::Body(body);
        waiting.extend(asks(&hand.give(hub, &Frame::Answer { id, outcome })));
    }
    Ok((net, hand))
}

fn give_on(hub: &mut TestHub, channel: Channel, frame: &Frame, now: u64) -> Released {
    hub.received(LINK, channel, &frame.encode(), now);
    hub.release(now)
}

// The order of a connection, which was one stream before.

#[test]
fn a_proof_comes_before_all_else_and_only_on_the_first_channel() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    let hand = Hand::new("stranger");
    for channel in OTHERS {
        hub.attach(LINK, BINDING, None, None, 0);
        let released = give_on(hub, channel, &Frame::Hello(hand.proof(End::Dialer)), 0);
        assert_eq!(closed(&released), [Closing::Refused], "{channel:?}");
    }
    Ok(())
}

#[test]
fn what_the_peer_takes_is_known_before_the_other_channels_are_read() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    let hand = Hand::new("stranger");
    let ready = |released: &Released| {
        let ready = released.out.iter().filter(|out| **out == Out::Ready(LINK));
        ready.count()
    };
    let ask = Frame::Ask {
        id: 0,
        kind: "echo".into(),
        body: Vec::new(),
    };
    for channel in OTHERS {
        // The driver is not told to read them, and one that does is wrong.
        assert_eq!(ready(&hand.enter(hub)), 0);
        assert_eq!(closed(&give_on(hub, channel, &ask, 0)), [Closing::Garbage]);
        // What belongs to the connection comes nowhere else.
        assert_eq!(ready(&hand.enter(hub)), 0);
        assert_eq!(ready(&hand.give(hub, &Frame::Terms(terms()))), 1);
        // Said again, they are only what is taken from now on.
        assert_eq!(ready(&hand.give(hub, &Frame::Terms(terms()))), 0);
        assert_eq!(closed(&give_on(hub, channel, &ask, 0)), []);
        let released = give_on(hub, channel, &Frame::Terms(terms()), 0);
        assert_eq!(closed(&released), [Closing::Garbage]);
    }
    Ok(())
}

#[test]
fn the_parts_of_two_channels_do_not_mix() -> Outcome {
    let (mut net, _) = quiet(options())?;
    let hub = net.hub(0)?;
    let ask = |id, byte| {
        let (kind, body) = ("echo".to_owned(), vec![byte; 5000]);
        Frame::Ask { id, kind, body }.encode()
    };
    let (one, two) = (ask(1, 1), ask(2, 2));
    let part = |whole: &[u8], from: usize| Frame::Part {
        left: u64::try_from(whole.len().saturating_sub(from + 1000)).unwrap_or(0),
        bytes: whole.iter().skip(from).take(1000).copied().collect(),
    };
    let mut answers = Vec::new();
    for from in (0..one.len()).step_by(1000) {
        answers.extend(sent(&give_on(hub, Channel::Live, &part(&one, from), 1)));
        answers.extend(sent(&give_on(hub, Channel::Bulk, &part(&two, from), 1)));
    }
    let answer = |id, byte| {
        let outcome = Given::Body(vec![byte; 5000]);
        (Channel::Live, Frame::Answer { id, outcome })
    };
    assert_eq!(answers, [answer(1, 1), answer(2, 2)]);
    Ok(())
}

#[test]
fn one_channel_has_one_message_in_parts_at_a_time() -> Outcome {
    let settings = Options {
        ahead_bytes: 1000,
        ..options()
    };
    let (mut net, hand) = quiet(settings)?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    assert!(hub.tell(&peer, kind::LIVE, vec![1; 20_000]));
    assert!(hub.tell(&peer, "other", vec![2; 20_000]));
    let mut parts = Vec::new();
    for _ in 0..100 {
        parts.extend(sent(&hub.release(1)));
        hub.sent(LINK, Channel::Live);
    }
    // Put together in order they are the two messages.
    let (mut whole, mut open) = (Vec::new(), Vec::new());
    for (channel, frame) in parts {
        assert_eq!(channel, Channel::Live);
        let Frame::Part { left, bytes, .. } = frame else {
            return Err("it goes in parts".into());
        };
        open.extend(bytes);
        if left == 0 {
            whole.push(Frame::decode(&std::mem::take(&mut open))?);
        }
    }
    let tell = |kind: &str, byte| Frame::Tell {
        kind: kind.into(),
        body: vec![byte; 20_000],
    };
    assert_eq!(whole, [tell(kind::LIVE, 1), tell("other", 2)]);
    Ok(())
}

#[test]
fn what_is_written_makes_room_on_its_own_channel_only() -> Outcome {
    let settings = Options {
        ahead_bytes: 1000,
        ..options()
    };
    let (mut net, hand) = quiet(settings)?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    for _ in 0..50 {
        assert!(hub.tell(&peer, kind::LIVE, vec![1; 400]));
    }
    let first = hub.release(1);
    assert!((1000..1500).contains(&bytes_on(&first, Channel::Live)));
    // Live values fill their channel, and a vote goes at once.
    assert!(hub.ask(&peer, kind::VOTE, vec![1]).is_some());
    let released = hub.release(1);
    assert_eq!(bytes_on(&released, Channel::Live), 0);
    assert_eq!(frames(&released).len(), 1);
    assert!(bytes_on(&released, Channel::First) > 0);
    for channel in [Channel::First, Channel::Walk, Channel::Bulk] {
        hub.sent(LINK, channel);
        assert_eq!(hub.release(1).out, []);
    }
    hub.sent(LINK, Channel::Live);
    assert!(bytes_on(&hub.release(1), Channel::Live) > 0);
    Ok(())
}

#[test]
fn the_channels_of_a_connection_take_turns_and_the_first_goes_first() {
    // All have something without end.
    let (mut was_first, mut last, mut turns) = (false, None, Vec::new());
    for _ in 0..8 {
        let Some(channel) = Channel::next(was_first, last, |_| true) else {
            break;
        };
        was_first = channel == Channel::First;
        last = if was_first { last } else { Some(channel) };
        turns.push(channel);
    }
    let [live, walk, bulk] = OTHERS;
    let first = Channel::First;
    assert_eq!(turns, [first, live, first, walk, first, bulk, first, live]);
    let only = |one: Channel| Channel::next(true, Some(one), |channel| channel == one);
    for channel in Channel::ALL {
        assert_eq!(only(channel), Some(channel));
        assert_eq!(Channel::of_number(channel.number()), Some(channel));
    }
    assert_eq!(Channel::next(false, None, |_| false), None);
}

#[test]
fn live_values_that_wait_leave_room_for_what_must_not() -> Outcome {
    let settings = Options {
        tell_bytes: 1000,
        channels: [("other".to_owned(), Channel::First)].into(),
        ..options()
    };
    let (mut net, hand) = quiet(settings)?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    while hub.tell(&peer, kind::LIVE, vec![1; 100]) {}
    assert!(hub.tell(&peer, "other", vec![1; 800]));
    let on = sent(&hub.release(1));
    assert!(on.iter().any(|(channel, _)| *channel == Channel::First));
    Ok(())
}

#[test]
fn a_kind_keeps_one_channel_and_its_order() -> Outcome {
    let (mut net, hand) = quiet(options())?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    let mut seen = Vec::new();
    for number in 0..20 {
        assert!(hub.tell(&peer, kind::LIVE, vec![number; 10]));
        let is_asked = hub.ask(&peer, kind::VOTE, vec![number]).is_some();
        assert_eq!(is_asked, number < 8);
    }
    for (channel, frame) in sent(&hub.release(1)) {
        match frame {
            Frame::Tell { body, .. } => {
                assert_eq!(channel, Channel::Live);
                seen.extend(body.first().copied());
            }
            Frame::Ask { .. } => assert_eq!(channel, Channel::First),
            other => return Err(format!("{other:?}").into()),
        }
    }
    assert_eq!(seen, (0..20).collect::<Vec<_>>());
    Ok(())
}

#[test]
fn answers_are_known_by_their_number_and_not_by_when_they_come() -> Outcome {
    let (mut net, hand) = quiet(options())?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    let numbers: Vec<_> = (0..3)
        .filter_map(|byte| hub.ask(&peer, "echo", vec![byte]))
        .collect();
    hub.release(1);
    let mut heard = Vec::new();
    for (id, channel) in numbers.iter().zip(OTHERS).rev() {
        let outcome = Given::Body(id.to_be_bytes().to_vec());
        heard.extend(give_on(hub, channel, &Frame::Answer { id: *id, outcome }, 1).events);
    }
    let expected = numbers.iter().rev().map(|ask| Event::Answered {
        peer,
        ask: *ask,
        outcome: Some(Given::Body(ask.to_be_bytes().to_vec())),
    });
    assert_eq!(heard, expected.collect::<Vec<_>>());
    Ok(())
}

#[test]
fn a_long_answer_of_a_walk_goes_apart_from_the_short_ones() -> Outcome {
    let mut net = group(2)?.0;
    let project = root_of(&net)?;
    net.spy = Some(Vec::new());
    let mut seen = Vec::new();
    net.write(0, project, "short", b"1")?;
    net.write(0, project, "long", &vec![1; 100_000])?;
    loop {
        for wire in net.wires.values() {
            for ways in &wire.on_way {
                for channel in Channel::ALL {
                    let sizes = ways.of(channel).iter().map(|(_, frame)| frame.len());
                    seen.extend(sizes.map(|size| (channel, size)));
                }
            }
        }
        let ready = net.ready();
        if ready.is_empty() {
            break;
        }
        for (link, end) in ready {
            net.step(link, end)?;
        }
    }
    assert!(
        seen.iter()
            .any(|(on, size)| *on == Channel::Bulk && *size > 100_000)
    );
    assert!(seen.iter().any(|(on, _)| *on == Channel::Walk));
    for (on, size) in seen {
        assert_eq!(on == Channel::Bulk, size > 16 * 1024, "{size} on {on:?}");
    }
    Ok(())
}

fn root_of(net: &Net) -> Outcome<Root> {
    let things = net.node(0)?.roots()?.into_iter();
    let mut things = things.filter(|root| matches!(root, Root::Thing(_)));
    Ok(things.next().ok_or("no project")?)
}

// Removals, which go ahead of the walks.

fn state(net: &mut Net, at: usize, root: Root, statement: Statement) -> Outcome<EntryId> {
    let entry = net.local(at, |node| node.state(root, statement))??;
    Ok(entry.header().id())
}

/// Two servers, and a phone that may read the project and is connected with
/// both.
fn with_phone() -> Outcome<(Net, Root, EntryId)> {
    let (mut net, project) = group(2)?;
    let phone = net.add("phone", options())?;
    let key = net.key(phone)?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&key)),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = state(&mut net, 0, project, grant)?;
    net.local(phone, |node| node.want(project, [Part::All]))??;
    net.settle()?;
    for server in 0..2 {
        net.name(phone, server, About::Everything)?;
        net.dial(phone, server)?;
    }
    net.settle()?;
    assert_eq!(net.hub(1)?.connected().count(), 2);
    Ok((net, project, grant))
}

/// Delivers what is on its way on some channels, and nothing else.
fn settle_on(net: &mut Net, on: &[Channel]) -> Outcome {
    loop {
        let found = net.wires.iter().find_map(|(link, wire)| {
            (0..2).find_map(|end| {
                let mut waiting = wire.readable(end).into_iter();
                let channel = waiting.find(|channel| on.contains(channel))?;
                Some((*link, end, channel))
            })
        });
        let Some((link, end, channel)) = found else {
            return Ok(());
        };
        if let Some((to, frame)) = net.take_of(link, end, channel)? {
            net.hand(link, to, &frame)?;
            net.release(to)?;
        }
    }
}

fn removal(of: EntryId) -> Outcome<Statement> {
    let removal = Removal::new(Removed::Statement(of), Vec::new());
    Ok(Statement::Removal(removal.ok_or("no removal")?))
}

#[test]
fn a_removal_waits_for_no_walk_and_ends_every_channel_at_once() -> Outcome {
    let (mut net, project, grant) = with_phone()?;
    // Much is on its way to everybody, on each channel.
    net.write(1, project, "long", &vec![1; 100_000])?;
    for (link, end) in net.ready() {
        net.step(link, end)?;
    }
    state(&mut net, 0, project, removal(grant)?)?;
    // The one that wrote it has cut the phone off by now, with all that was
    // on its way.
    let key = net.key(2)?;
    assert!(!net.hub(0)?.connected().any(|peer| peer == key));
    assert_eq!(
        net.wires
            .values()
            .filter(|wire| wire.ends.contains(&2))
            .count(),
        1
    );
    settle_on(&mut net, &[Channel::First])?;
    assert!(net.hub(1)?.is_withdrawn(&key)?);
    assert!(net.wires.values().all(|wire| !wire.ends.contains(&2)));
    net.settle()?;
    assert_eq!(net.stored(0)?, net.stored(1)?);
    Ok(())
}

#[test]
fn a_removal_that_comes_before_what_it_follows_is_fetched() -> Outcome {
    let (mut net, project, grant) = with_phone()?;
    // Its writer wrote something before it that the other does not have.
    net.write(0, project, "a", b"1")?;
    let ids = net.stored(1)?;
    state(&mut net, 0, project, removal(grant)?)?;
    settle_on(&mut net, &[Channel::First])?;
    assert_eq!(net.stored(1)?, ids, "it is not kept on its own");
    let key = net.key(2)?;
    settle_on(&mut net, &[Channel::First, Channel::Walk])?;
    assert!(net.hub(1)?.is_withdrawn(&key)?);
    assert_eq!(net.stored(0)?, net.stored(1)?);
    Ok(())
}

#[test]
fn a_removal_is_passed_on_once_and_only_by_those_who_are_trusted() -> Outcome {
    // Three in a row. The last hears of it through the one in the middle.
    let mut net = Net::default();
    for name in ["one", "two", "three", "apart"] {
        net.add(name, options())?;
    }
    let (_, project) = net.found(&[0, 1, 2, 3])?;
    let key = net.key(1)?;
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&key)),
        access: Access::Read,
        scope: Scope::Root,
        not_before: None,
        not_after: None,
    });
    let grant = state(&mut net, 0, project, grant)?;
    for (one, other) in [(0, 1), (1, 2)] {
        net.name(one, other, About::Everything)?;
        net.name(other, one, About::Everything)?;
        net.dial(one, other)?;
    }
    // One more has all but the removal.
    net.name(3, 0, About::Everything)?;
    let apart = net.dial(3, 0)?;
    net.settle()?;
    net.cut(apart)?;
    net.spy = Some(Vec::new());
    state(&mut net, 0, project, removal(grant)?)?;
    settle_on(&mut net, &[Channel::First])?;
    assert_eq!(net.stored(2)?, net.stored(0)?);
    let sent = net.spy.take().unwrap_or_default();
    let removals: Vec<_> = sent
        .iter()
        .filter(|(_, bytes)| {
            matches!(Frame::decode(bytes), Ok(Frame::Tell { kind, .. }) if kind == kind::REMOVAL)
        })
        .collect();
    // One hears it back from each that did not have it.
    assert!((2..=4).contains(&removals.len()), "{}", removals.len());
    // A guest that says the same is not heard, and one that says something
    // else is cut off.
    let first = removals.first().map(|(_, bytes)| Frame::decode(bytes));
    let Some(Ok(Frame::Tell { body, .. })) = first else {
        return Err("a removal".into());
    };
    let guest = Hand::new("stranger");
    let hub = net.hub(3)?;
    guest.come(hub);
    let tell = Frame::Tell {
        kind: kind::REMOVAL.to_owned(),
        body,
    };
    assert_eq!(closed(&guest.give(hub, &tell)), []);
    assert_ne!(net.stored(3)?, net.stored(0)?);
    let hub = net.hub(3)?;
    hub.name(guest.keys.public(), About::Everything);
    assert_eq!(closed(&guest.give(hub, &tell)), []);
    assert_eq!(net.stored(3)?, net.stored(0)?);
    let hub = net.hub(3)?;
    let kind = kind::REMOVAL.to_owned();
    let body = b"garbage".to_vec();
    let released = guest.give(hub, &Frame::Tell { kind, body });
    assert_eq!(closed(&released), [Closing::Garbage]);
    Ok(())
}

#[test]
fn whatever_channel_is_read_first_all_agree() -> Outcome {
    for seed in 0..200 {
        let (mut net, project) = group(3)?;
        net.mix = Some(Dice(seed));
        for write in 0..6 {
            let size = if write % 2 == 0 { 10 } else { 40_000 };
            net.write(write % 3, project, &format!("{write}"), &vec![1; size])?;
            for (link, end) in net.ready() {
                net.step(link, end)?;
            }
        }
        net.settle()?;
        let all = net.stored(0)?;
        for at in 1..3 {
            assert_eq!(net.stored(at)?, all, "seed {seed}");
        }
        assert_eq!(net.closings.len(), 0, "seed {seed}: {:?}", net.closings);
    }
    Ok(())
}

// When a line is silent.

const WAIT: u64 = 1000;

fn asked(settings: Options) -> Outcome<(Net, Hand, u64)> {
    let settings = Options {
        answer_ms: WAIT,
        ..settings
    };
    let (mut net, hand) = quiet(settings)?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    let ask = hub.ask(&peer, "echo", vec![1]).ok_or("no ask")?;
    hub.release(1);
    Ok((net, hand, ask))
}

/// What the hub makes of `now`.
fn tick(hub: &mut TestHub, now: u64) -> (Vec<Closing>, Vec<Frame>) {
    hub.tick(now);
    let released = hub.release(now);
    (closed(&released), frames(&released))
}

#[test]
fn an_ask_runs_out_only_when_nothing_comes() -> Outcome {
    let (mut net, _, _) = asked(options())?;
    let hub = net.hub(0)?;
    // The same frame comes on, a little more of it each time.
    for step in 1..=20 {
        hub.moved(
            LINK,
            Channel::Bulk,
            1000 * usize::try_from(step)?,
            step * 900,
        );
        assert_eq!(tick(hub, step * 900 + 50).0, []);
    }
    // So does a whole one of another kind, and parts of an answer to
    // something else.
    let tell = Frame::Tell {
        kind: kind::LIVE.into(),
        body: vec![1],
    };
    give_on(hub, Channel::Live, &tell, 18_900);
    assert_eq!(tick(hub, 19_800).0, []);
    let part = Frame::Part {
        left: 500,
        bytes: vec![1; 10],
    };
    give_on(hub, Channel::Walk, &part, 19_800);
    assert_eq!(tick(hub, 20_799).0, []);
    assert_eq!(tick(hub, 20_800).0, [Closing::Silent]);
    Ok(())
}

#[test]
fn an_ask_that_is_still_on_its_way_does_not_run_out() -> Outcome {
    let (mut net, hand, _) = asked(options())?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    assert!(hub.tell(&peer, kind::LIVE, vec![1; 100_000]));
    hub.release(1);
    let hearing = |hub: &mut TestHub, bytes, now| {
        give_on(hub, Channel::First, &Frame::Hearing { bytes }, now);
    };
    // The peer says that it gets more and more of what this node sends.
    for step in 1..=10 {
        hearing(hub, step * 1000, step * 900);
        assert_eq!(tick(hub, step * 900 + 50).0, []);
    }
    // Saying the same again, less or more than there is gains it nothing.
    for bytes in [10_000, 5000, 10_000_000, u64::MAX] {
        hearing(hub, bytes, 9900);
    }
    assert_eq!(tick(hub, 9999).0, []);
    assert_eq!(tick(hub, 10_000).0, [Closing::Silent]);
    Ok(())
}

#[test]
fn a_node_says_that_it_hears_when_it_says_nothing_else() -> Outcome {
    let (mut net, hand) = quiet(options())?;
    let hub = net.hub(0)?;
    let said = |frames: Vec<Frame>| match frames.as_slice() {
        [] => None,
        [Frame::Hearing { bytes }] => Some(*bytes),
        other => Some(u64::try_from(other.len()).unwrap_or(0)),
    };
    let start = 10_000;
    hub.release(start);
    let first = said(tick(hub, start).1);
    // The peer waits four seconds for an answer, so it is told each second.
    hub.moved(LINK, Channel::Bulk, 1000, start);
    assert_eq!(said(tick(hub, start + 999).1), None);
    let one = said(tick(hub, start + 1000).1).ok_or("nothing said")?;
    assert!(first.is_none_or(|first| first < one));
    // Nothing new came since, so there is nothing to say.
    assert_eq!(said(tick(hub, start + 9000).1), None);
    hub.moved(LINK, Channel::Bulk, 3000, start + 9000);
    let two = said(tick(hub, start + 10_000).1);
    assert_eq!(two, Some(one + 2000));
    // Whatever else goes to the peer says it as well.
    hub.moved(LINK, Channel::Bulk, 4000, start + 10_000);
    assert!(hub.tell(&hand.keys.public(), kind::LIVE, vec![1]));
    hub.release(start + 10_500);
    assert_eq!(said(tick(hub, start + 11_200).1), None);
    Ok(())
}

#[test]
fn a_frame_that_waits_for_this_node_is_no_silence_of_the_peer() -> Outcome {
    let (mut net, _, _) = asked(options())?;
    let hub = net.hub(0)?;
    hub.waits(LINK, 5000);
    assert_eq!(tick(hub, 5000).0, []);
    assert_eq!(tick(hub, 5999).0, []);
    assert_eq!(tick(hub, 6000).0, [Closing::Silent]);
    // The same of a proof. One that comes slowly has no more time by that.
    let hello = net.hub(0)?.options().hello_ms;
    let hub = net.hub(0)?;
    hub.attach(LinkId(1), BINDING, None, None, 10_000);
    hub.waits(LinkId(1), 11_000);
    hub.moved(LinkId(1), Channel::First, 10, 12_000);
    assert_eq!(tick(hub, 10_999 + hello).0, []);
    assert_eq!(tick(hub, 11_000 + hello).0, [Closing::Silent]);
    Ok(())
}

// The places of guests.

#[test]
fn one_endpoint_takes_only_its_share_of_the_places_of_guests() -> Outcome {
    let come = |hub: &mut TestHub, number: u64, from: Option<u8>| {
        let mut hand = Hand::new(&format!("guest {number}"));
        (hand.link, hand.binding) = (LinkId(number), [u8::try_from(number).unwrap_or(0); 32]);
        let origin = from.map(|from| Origin([from; 32]));
        hub.attach(hand.link, hand.binding, origin, None, 0);
        (
            closed(&hand.give(hub, &Frame::Hello(hand.proof(End::Dialer)))),
            hand,
        )
    };
    let settings = |guests, guests_each| Options {
        guests,
        guests_each,
        ..options()
    };
    let (mut net, _) = alone(settings(5, 2))?;
    let hub = net.hub(0)?;
    assert_eq!(come(hub, 1, Some(1)).0, []);
    let (why, second) = come(hub, 2, Some(1));
    assert_eq!(why, []);
    assert_eq!(come(hub, 3, Some(1)).0, [Closing::Busy]);
    // Others still find a place, until there is none.
    assert_eq!(come(hub, 4, Some(2)).0, []);
    // Of a driver that proves no origin nothing can be said.
    for number in 5..=6 {
        assert_eq!(come(hub, number, None).0, []);
    }
    assert_eq!(come(hub, 7, Some(3)).0, [Closing::Busy]);
    // Whoever is named takes no place of a guest.
    hub.name(second.keys.public(), About::Everything);
    assert_eq!(come(hub, 8, Some(1)).0, []);
    assert_eq!(come(hub, 9, Some(1)).0, [Closing::Busy]);
    // Nothing is no limit.
    let (mut net, _) = alone(settings(0, 0))?;
    let hub = net.hub(0)?;
    for number in 1..=200 {
        assert_eq!(come(hub, number, Some(1)).0, []);
    }
    Ok(())
}
