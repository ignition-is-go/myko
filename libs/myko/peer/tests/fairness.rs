//! Who may make whom wait, and for what: turns, places, waits and sizes.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::collections::BTreeMap;

use common::{
    Net, Outcome,
    hand::{BINDING, Hand, LINK, alone, asks, closed, frames, terms, wrote},
    options,
};
use myko_entry::{Reply, Signer as _};
use myko_peer::{
    About, Channel, Class, Closing, End, Event, Frame, Limit, LinkId, Options, Out,
    Outcome as Given, Shares, Turns, kind,
};

/// Gives `count` turns of a cost to connections that always want the next
/// one. Answers how many each class had.
fn serve(turns: &mut Turns, count: usize, cost: impl Fn(Class) -> u64) -> BTreeMap<Class, usize> {
    let mut had = BTreeMap::new();
    for _ in 0..count {
        let Some((class, link)) = turns.take_turn() else {
            break;
        };
        turns.took(class, cost(class));
        turns.wait(class, link);
        let of_class: &mut usize = had.entry(class).or_default();
        *of_class = of_class.saturating_add(1);
    }
    had
}

fn crowd(shares: &Shares, classes: &[Class]) -> Turns {
    let mut turns = Turns::new(shares);
    for (first, class) in [0_u64, 100, 200].into_iter().zip(classes) {
        for link in (first..).take(50) {
            turns.wait(*class, LinkId(link));
        }
    }
    turns
}

const ALL: [Class; 3] = [Class::Named, Class::Proving, Class::Guest];

#[test]
fn each_class_has_its_share_of_the_time_and_none_waits_for_another_to_end() {
    let mut turns = crowd(&Shares::default(), &ALL);
    let had = serve(&mut turns, 1300, |_| 1000);
    let expected = [
        (Class::Named, 800),
        (Class::Proving, 400),
        (Class::Guest, 100),
    ];
    for (class, count) in expected {
        let had = had.get(&class).copied().unwrap_or(0);
        assert!(had.abs_diff(count) <= 2, "{class:?} had {had} turns");
    }
    // It is the time that is shared. Guests that cost a hundred times as much
    // have a hundredth of the turns.
    let mut turns = crowd(&Shares::default(), &ALL);
    let had = serve(&mut turns, 12_100, |class| match class {
        Class::Guest => 100_000,
        Class::Named | Class::Proving => 1000,
    });
    assert!(
        had.get(&Class::Guest).is_some_and(|had| *had <= 12),
        "{had:?}"
    );
}

#[test]
fn a_class_without_work_gives_its_share_away_and_saves_none_up() {
    let mut turns = crowd(&Shares::default(), &[Class::Guest]);
    let had = serve(&mut turns, 1000, |_| 1000);
    assert_eq!(had, BTreeMap::from([(Class::Guest, 1000)]));
    // Whoever comes now is next, and does not make up for the time before.
    for link in 200..250 {
        turns.wait(Class::Named, LinkId(link));
        turns.wait(Class::Proving, LinkId(link + 100));
    }
    let had = serve(&mut turns, 130, |_| 1000);
    assert!(
        had.get(&Class::Guest).is_some_and(|had| *had >= 9),
        "{had:?}"
    );
    assert!(
        had.get(&Class::Proving).is_some_and(|had| *had >= 38),
        "{had:?}"
    );
}

#[test]
fn in_a_class_the_connections_take_turns() {
    let mut turns = Turns::new(&Shares::default());
    for link in 0..10 {
        turns.wait(Class::Guest, LinkId(link));
        // Asked for again, it keeps its one place.
        turns.wait(Class::Guest, LinkId(link));
    }
    for round in 0..3 {
        for link in 0..10 {
            assert_eq!(
                turns.take_turn(),
                Some((Class::Guest, LinkId(link))),
                "{round}"
            );
            turns.took(Class::Guest, 1);
            turns.wait(Class::Guest, LinkId(link));
        }
    }
    let mut left = 0;
    while turns.take_turn().is_some() {
        left += 1;
    }
    assert_eq!((left, turns.is_empty()), (10, true));
}

#[test]
fn a_share_of_nothing_is_without_limit() {
    for class in ALL {
        let mut shares = Shares::default();
        *match class {
            Class::Named => &mut shares.named,
            Class::Proving => &mut shares.proving,
            Class::Guest => &mut shares.guests,
        } = 0;
        let mut turns = crowd(&shares, &ALL);
        let had = serve(&mut turns, 100, |_| 1000);
        assert_eq!(had, BTreeMap::from([(class, 100)]));
    }
}

#[test]
fn the_hub_says_whose_turn_it_is() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    assert_eq!(hub.class(LINK), Class::Proving);
    let hand = Hand::new("stranger");
    hand.come(hub);
    assert_eq!(hub.class(LINK), Class::Guest);
    hub.name(hand.keys.public(), About::Everything);
    assert_eq!(hub.class(LINK), Class::Named);
    // One that this node dialed.
    hub.attach(LinkId(1), BINDING, None, Some(hand.keys.public()), 0);
    assert_eq!(hub.class(LinkId(1)), Class::Named);
    Ok(())
}

/// A named peer that gives every ask the same answer, for as long as `until`.
/// Answers when it was asked.
fn asked_at(
    options: Options,
    until: u64,
    mut outcome: impl FnMut(&str, usize) -> Given,
) -> Outcome<Vec<u64>> {
    let (mut net, _) = alone(options)?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    let mut pending = asks(&hand.come(hub));
    // One root is enough.
    let first = pending.first().ok_or("no ask")?.2.clone();
    let root = *myko_entry::Ask::decode(&first)?.root();
    let mut at = Vec::new();
    let mut now = 1_u64;
    while now < until {
        let mut in_one_moment = 0_u32;
        while let Some((id, kind, body)) = pending.pop() {
            in_one_moment = in_one_moment.saturating_add(1);
            assert!(in_one_moment < 1000, "it asks without end at {now} ms");
            let is_it = kind == kind::WALK && *myko_entry::Ask::decode(&body)?.root() == root;
            if is_it {
                at.push(now);
            }
            let outcome = outcome(&kind, at.len());
            pending.extend(asks(&hand.give_at(
                hub,
                &Frame::Answer { id, outcome },
                now,
            )));
        }
        now = now.saturating_add(1);
        hub.tick(now);
        let released = hub.release(now);
        for _ in &released.out {
            wrote(hub);
        }
        pending.extend(asks(&released));
    }
    Ok(at)
}

fn waits(at: &[u64]) -> Vec<u64> {
    at.windows(2)
        .filter_map(|pair| Some(pair.last()?.saturating_sub(*pair.first()?)))
        .collect()
}

#[test]
fn the_asker_decides_the_least_wait_whatever_the_peer_says() -> Outcome {
    let grown = [10, 20, 40, 80, 160, 320, 640, 1000, 1000];
    for refusal in [
        Given::Later(0),
        Given::UnknownKind,
        Given::TooLong(u64::MAX),
    ] {
        // There is always a reason to ask again.
        let settings = with(|o| o.refresh_ms = 1);
        let at = asked_at(settings, 3300, |_, _| refusal.clone())?;
        assert_eq!(waits(&at), grown, "{refusal:?}");
    }
    let at = asked_at(options(), 3300, |_, _| Given::Later(0))?;
    assert_eq!(waits(&at), grown);
    // Empty answers have the same waits, after as many as are allowed.
    let empty = |_: &str, _| Given::Body(Reply::Nothing.encode());
    let mut settings = options();
    settings.refresh_ms = 1;
    let at = asked_at(settings, 3300, empty)?;
    let waits_of_empty = waits(&at);
    let tail = waits_of_empty.get(7..).unwrap_or_default();
    assert!(tail.starts_with(&grown), "{waits_of_empty:?}");
    Ok(())
}

#[test]
fn a_longer_wait_of_the_peer_holds_up_to_a_limit() -> Outcome {
    let at = asked_at(options(), 2000, |_, _| Given::Later(300))?;
    assert_eq!(waits(&at).get(..5), Some(&[300; 5][..]));
    let settings = Options {
        later_ms: 700,
        ..options()
    };
    let at = asked_at(settings, 3000, |_, _| Given::Later(u64::MAX))?;
    assert_eq!(waits(&at).get(..3), Some(&[700; 3][..]));
    Ok(())
}

#[test]
fn an_answer_ends_the_growing_of_the_wait() -> Outcome {
    let mut settings = options();
    settings.refresh_ms = 1;
    let at = asked_at(settings, 400, |_, number| match number {
        1..=4 | 6.. => Given::Later(0),
        _ => Given::Body(Reply::Nothing.encode()),
    })?;
    let waits = waits(&at);
    assert_eq!(waits.get(..4), Some(&[10, 20, 40, 80][..]), "{waits:?}");
    assert_eq!(waits.get(5..8), Some(&[10, 20, 40][..]), "{waits:?}");
    Ok(())
}

/// Walks may take far more asks than one time limit allows. One that began
/// anew after each `later` would never end.
#[test]
fn a_walk_goes_on_after_later() -> Outcome {
    let mut settings = options();
    settings.reply_bytes = 2000;
    settings.limits.insert(
        kind::WALK.into(),
        Limit {
            count: 2,
            every_ms: 100,
        },
    );
    let (mut net, project) = alone(settings)?;
    for number in 0..40 {
        net.write(0, project, &format!("note {number}"), &[7; 1000])?;
    }
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    net.dial(1, 0)?;
    net.settle()?;
    let before = net.stored(1)?.len();
    for _ in 0..100 {
        net.pass(100)?;
        net.settle()?;
    }
    assert!(before < 20, "{before} entries came within the limit");
    assert_eq!(net.stored(0)?, net.stored(1)?);
    Ok(())
}

/// A hub that knows the kinds `vote` and `live`, and a named peer that wants
/// frames of `frame` bytes at the most.
fn with_kinds(options: Options, frame: u64, roots: usize) -> Outcome<(Net, Hand, Vec<Frame>)> {
    let (mut net, project) = alone(options)?;
    let owner = net
        .node(0)?
        .roots()?
        .into_iter()
        .find(|root| *root != project)
        .ok_or("no owner")?;
    let myko_entry::Root::Principal(owner) = owner else {
        return Err("the owner is a principal".into());
    };
    for _ in 0..roots {
        let ty = myko_proof_slice::note();
        let (thing, _) = net.local(0, |node| node.found_thing(owner, ty))??;
        let root = myko_entry::Root::Thing(thing);
        net.local(0, |node| node.want(root, [myko_entry::Part::All]))??;
    }
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    for name in ["vote", "live"] {
        hub.on(name, Limit::NONE, Box::new(|_, _, body| Ok(body.to_vec())));
    }
    hub.name(hand.keys.public(), About::Everything);
    hand.enter(hub);
    let mut terms = terms();
    terms.frame_bytes = frame;
    terms.kinds.extend(["vote".into(), "live".into()]);
    let released = hand.give(hub, &Frame::Terms(terms));
    let seen = frames(&released);
    Ok((net, hand, seen))
}

#[test]
fn walks_take_no_places_of_other_kinds() -> Outcome {
    let (mut net, hand, seen) = with_kinds(options(), 1 << 20, 60)?;
    let walks = seen
        .iter()
        .filter(|frame| matches!(frame, Frame::Ask { kind, .. } if kind == kind::WALK));
    assert_eq!(walks.count(), 8);
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    for _ in 0..8 {
        assert!(hub.ask(&peer, "vote", vec![1]).is_some());
    }
    assert_eq!(hub.ask(&peer, "vote", vec![1]), None);
    assert!(hub.ask(&peer, "live", vec![1]).is_some());
    // The same for what the peer asks here and does not read.
    let ask = |id, kind: &str| Frame::Ask {
        id,
        kind: kind.into(),
        body: Vec::new(),
    };
    for kind in ["vote", "live"] {
        for id in 0..8 {
            hub.received(LINK, Channel::First, &ask(id, kind).encode(), 1);
        }
    }
    // Kinds that are not known share their places, however many they are.
    for id in 0..8 {
        hub.received(
            LINK,
            Channel::First,
            &ask(id, &format!("other {id}")).encode(),
            1,
        );
    }
    assert_eq!(closed(&hub.release(1)), []);
    hub.received(LINK, Channel::First, &ask(9, "one more").encode(), 1);
    assert_eq!(closed(&hub.release(1)), [Closing::TooMany]);
    Ok(())
}

fn whole(parts: &[Frame]) -> Vec<u8> {
    let mut all = Vec::new();
    for part in parts {
        if let Frame::Part { bytes, .. } = part {
            all.extend_from_slice(bytes);
        }
    }
    all
}

#[test]
fn a_long_message_goes_in_parts_and_a_short_one_goes_between() -> Outcome {
    let settings = Options {
        ahead_bytes: 5000,
        channels: [("vote".to_owned(), Channel::Live)].into(),
        ..options()
    };
    let (mut net, hand, _) = with_kinds(settings, 2000, 0)?;
    let hub = net.hub(0)?;
    let peer = hand.keys.public();
    let long = vec![7; 100_000];
    assert!(hub.tell(&peer, "live", long.clone()));
    let first = hub.release(1);
    let ahead: usize = first
        .out
        .iter()
        .map(|out| match out {
            Out::Send(_, _, bytes) => bytes.len(),
            _ => 0,
        })
        .sum();
    assert!((5000..=7000).contains(&ahead), "{ahead} bytes ahead");
    assert!(hub.ask(&peer, "vote", vec![1]).is_some());
    let mut parts = frames(&first);
    let mut before_vote = None;
    for _ in 0..200 {
        wrote(hub);
        for frame in frames(&hub.release(1)) {
            assert!(frame.encode().len() <= 2000);
            if matches!(&frame, Frame::Ask { kind, .. } if kind == "vote") {
                before_vote = Some(parts.len());
            }
            parts.push(frame);
        }
    }
    assert!(
        before_vote.is_some_and(|before| before <= 5),
        "{before_vote:?}"
    );
    let expected = Frame::Tell {
        kind: "live".into(),
        body: long,
    };
    assert_eq!(Frame::decode(&whole(&parts))?, expected);
    Ok(())
}

#[test]
fn an_entry_longer_than_a_frame_is_copied() -> Outcome {
    let (mut net, project) = alone(options())?;
    net.seat(1)?.options.frame_bytes = 2000;
    net.kill(1)?;
    net.start(1)?;
    for version in 0..3_u8 {
        net.write(0, project, "long", &vec![version; 50_000])?;
    }
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    net.dial(1, 0)?;
    net.settle()?;
    assert_eq!(net.stored(0)?, net.stored(1)?);
    let stuck = |event: &Event| matches!(event, Event::Stuck { .. });
    assert!(!net.seat(1)?.events.iter().any(stuck));
    Ok(())
}

/// `bytes` in parts of `size`.
fn in_parts(bytes: &[u8], size: usize) -> Vec<Frame> {
    let mut left = u64::try_from(bytes.len()).unwrap_or(0);
    bytes
        .chunks(size)
        .map(|chunk| {
            left = left.saturating_sub(u64::try_from(chunk.len()).unwrap_or(0));
            Frame::Part {
                left,
                bytes: chunk.to_vec(),
            }
        })
        .collect()
}

#[test]
fn parts_that_do_not_fit_together_or_are_too_much_end_the_connection() -> Outcome {
    let part = |left, bytes: &[u8]| Frame::Part {
        left,
        bytes: bytes.to_vec(),
    };
    let hello = Frame::Hello(Hand::new("stranger").proof(End::Dialer)).encode();
    let nested = part(0, b"abc").encode();
    let cases = [
        (vec![part(5, b"")], Closing::Garbage),
        (vec![part(5, b"ab"), part(4, b"ab")], Closing::Garbage),
        (vec![part(5, b"ab"), part(0, b"ab")], Closing::Garbage),
        (vec![part(0, b"garbage")], Closing::Garbage),
        (in_parts(&hello, 10), Closing::Garbage),
        (in_parts(&nested, 4), Closing::Garbage),
        // It is refused by what it says that will come.
        (vec![part(1 << 40, b"ab")], Closing::TooLong),
        (vec![part(u64::MAX, b"ab")], Closing::TooLong),
        (vec![part(64 * 1024, b"ab")], Closing::TooLong),
    ];
    for (parts, why) in cases {
        let (mut net, _) = alone(options())?;
        let hub = net.hub(0)?;
        let hand = Hand::new("stranger");
        hand.come(hub);
        let mut closings = Vec::new();
        for part in &parts {
            closings.extend(closed(&hand.give(hub, part)));
        }
        assert_eq!(closings, [why], "{parts:?}");
    }
    // The same in a message that is right.
    let (mut net, hand, _) = with_kinds(options(), 1 << 20, 0)?;
    let hub = net.hub(0)?;
    let ask = Frame::Ask {
        id: 3,
        kind: "vote".into(),
        body: vec![9; 300_000],
    };
    let mut seen = Vec::new();
    for part in in_parts(&ask.encode(), 1000) {
        seen.extend(frames(&hand.give(hub, &part)));
    }
    let outcome = Given::Body(vec![9; 300_000]);
    let answer = Frame::Answer { id: 3, outcome };
    if seen.len() == 1 {
        assert_eq!(seen, [answer]);
    } else {
        assert_eq!(Frame::decode(&whole(&seen))?, answer);
    }
    Ok(())
}

#[test]
fn a_slow_answer_in_parts_is_no_silence_and_one_that_stops_is() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    let mut pending = asks(&hand.come(hub));
    let (id, ..) = pending.pop().ok_or("no ask")?;
    for (id, ..) in pending {
        let outcome = Given::Body(Reply::Nothing.encode());
        hand.give(hub, &Frame::Answer { id, outcome });
    }
    let outcome = Given::Body(vec![0; 1000]);
    let answer = Frame::Answer { id, outcome }.encode();
    let mut now = 1;
    for part in in_parts(&answer, 100).iter().take(5) {
        now += 20_000;
        hub.tick(now);
        assert_eq!(closed(&hand.give_at(hub, part, now)), []);
    }
    hub.tick(now + 29_999);
    assert_eq!(closed(&hub.release(now + 29_999)), []);
    hub.tick(now + 30_000);
    assert_eq!(closed(&hub.release(now + 30_000)), [Closing::Silent]);
    Ok(())
}

fn with(change: impl FnOnce(&mut Options)) -> Options {
    let mut options = options();
    change(&mut options);
    options
}

/// Every option of a size or a count, one at a time.
#[test]
fn nothing_is_no_limit_for_each_size_and_count() -> Outcome {
    let hand = Hand::new("stranger");
    let peer = hand.keys.public();
    let longest = |options, is_in, is_named| -> Outcome<usize> {
        let (mut net, _) = alone(options)?;
        let hub = net.hub(0)?;
        if is_named {
            hub.name(peer, About::Everything);
        }
        if is_in {
            hand.come(hub);
        }
        Ok(hub.longest(LINK))
    };
    let most = usize::MAX;
    assert_eq!(longest(with(|o| o.hello_bytes = 0), false, false)?, most);
    assert_eq!(longest(with(|o| o.guest_bytes = 0), true, false)?, most);
    assert_eq!(longest(with(|o| o.frame_bytes = 0), true, true)?, most);

    // One part says that more will come than any limit but none allows.
    let huge = Frame::Part {
        left: 1 << 50,
        bytes: vec![1],
    };
    for (whole_bytes, expected) in [(0, vec![]), (1 << 30, vec![Closing::TooLong])] {
        let (mut net, _) = alone(with(|o| o.whole_bytes = whole_bytes))?;
        let hub = net.hub(0)?;
        hub.name(peer, About::Everything);
        hand.come(hub);
        assert_eq!(closed(&hand.give(hub, &huge)), expected);
    }

    // All goes to the driver at once, and any number may wait.
    let settings = with(|o| (o.ahead_bytes, o.tell_bytes) = (0, 0));
    let (mut net, named, _) = with_kinds(settings, 1 << 20, 0)?;
    let hub = net.hub(0)?;
    for _ in 0..100 {
        assert!(hub.tell(&named.keys.public(), "live", vec![0; 100_000]));
    }
    assert_eq!(frames(&hub.release(1)).len(), 100);

    // As many asks as the peer allows, and as many of the peer as it likes.
    let (mut net, named, _) = with_kinds(with(|o| o.asks = 0), 1 << 20, 0)?;
    let hub = net.hub(0)?;
    let allowed = (0..100).filter(|_| hub.ask(&named.keys.public(), "vote", vec![]).is_some());
    assert_eq!(allowed.count(), 8);
    for id in 0..1000 {
        let kind = "vote".into();
        let body = Vec::new();
        hub.received(
            LINK,
            Channel::First,
            &Frame::Ask { id, kind, body }.encode(),
            1,
        );
    }
    assert_eq!(closed(&hub.release(1)), []);

    let (mut net, _) = alone(with(|o| (o.strangers, o.guests) = (0, 0)))?;
    let hub = net.hub(0)?;
    for number in 0..3000 {
        hub.attach(LinkId(number), BINDING, None, None, 0);
    }
    for number in 0..200 {
        let guest = Hand {
            link: LinkId(10_000 + number),
            ..Hand::new(&format!("guest {number}"))
        };
        assert_eq!(closed(&guest.come(hub)), []);
    }
    assert_eq!(hub.peers()?.len(), 200);

    // Everything of a root in one reply.
    let (mut net, project) = alone(with(|o| (o.reply_bytes, o.ahead_bytes) = (0, 0)))?;
    net.seat(1)?.options.reply_bytes = 0;
    net.kill(1)?;
    net.start(1)?;
    for number in 0..30 {
        net.write(0, project, &format!("note {number}"), &vec![7; 50_000])?;
    }
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    net.dial(1, 0)?;
    net.spy = Some(Vec::new());
    net.settle()?;
    let sent = net.spy.take().unwrap_or_default();
    let most_in_one = sent.iter().map(|(_, bytes)| common::given_in(bytes).len());
    assert!(most_in_one.max().unwrap_or(0) >= 30);
    assert_eq!(net.stored(0)?, net.stored(1)?);
    Ok(())
}

/// Every option of a time, one at a time.
#[test]
fn nothing_is_no_limit_for_each_time() -> Outcome {
    let far = 1 << 40;
    let hand = Hand::new("server 1");
    let run = |options: Options| -> Outcome<(Vec<Closing>, usize, u64)> {
        let (mut net, _) = alone(options)?;
        net.hub(0)?.name(hand.keys.public(), About::Everything);
        let hub = net.hub(0)?;
        let mut pending = asks(&hand.come(hub));
        while let Some((id, ..)) = pending.pop() {
            let outcome = Given::Body(Reply::Nothing.encode());
            pending.extend(asks(&hand.give(hub, &Frame::Answer { id, outcome })));
        }
        hub.attach(LinkId(1), [4; 32], None, None, 1);
        hub.release(1);
        let before = net.seat(0)?.disk.0.borrow().writes;
        let hub = net.hub(0)?;
        hub.tick(far);
        let released = hub.release(far);
        let writes = net.seat(0)?.disk.0.borrow().writes.saturating_sub(before);
        Ok((closed(&released), asks(&released).len(), writes))
    };
    let none = |o: &mut Options| (o.hello_ms, o.refresh_ms, o.seen_ms) = (0, 0, 0);
    assert_eq!(run(with(none))?, (vec![], 0, 0));
    let hello = |o: &mut Options| (none(o), o.hello_ms = 10).1;
    assert_eq!(run(with(hello))?, (vec![Closing::Silent], 0, 0));
    let refresh = |o: &mut Options| (none(o), o.refresh_ms = 10).1;
    assert_eq!(run(with(refresh))?, (vec![], 2, 0));
    let seen = |o: &mut Options| (none(o), o.seen_ms = 10).1;
    assert_eq!(run(with(seen))?, (vec![], 0, 1));

    // The wait of the asker grows without end, or is left to the peer.
    let later = |said| move |_: &str, _: usize| Given::Later(said);
    let at = asked_at(with(|o| o.again_most_ms = 0), 6000, later(0))?;
    assert_eq!(waits(&at).last(), Some(&2560));
    let at = asked_at(with(|o| o.again_first_ms = 0), 100, later(7))?;
    assert!(waits(&at).iter().all(|wait| *wait == 7), "{at:?}");
    let at = asked_at(with(|o| o.later_ms = 0), 200_000, later(150_000))?;
    assert_eq!(waits(&at), [150_000]);
    // No number of walks that bring nothing is too many.
    let empty = |_: &str, _: usize| Given::Body(Reply::Nothing.encode());
    let settings = with(|o| (o.lull_after, o.refresh_ms) = (0, 1));
    let at = asked_at(settings, 500, empty)?;
    assert!(at.len() > 490, "{} walks", at.len());
    Ok(())
}
