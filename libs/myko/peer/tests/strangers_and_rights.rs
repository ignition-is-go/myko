//! What strangers cost, what a cut off peer is told, and what is sent to
//! whom when a right changes.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::collections::{BTreeMap, BTreeSet};

use common::{
    Net, Outcome, TestHub, group,
    hand::{BINDING, Hand, LINK, alone, asks, closed, frames, terms, told, walk_of, wrote},
    options, pair,
};
use myko_entry::{
    Access, EntryId, Grant, Holder, NodeId, Part, PublicKey, Removal, Removed, Reply, Root, Scope,
    Signer as _, Statement, Subject, WallTime,
};
use myko_peer::{
    About, Admit, Channel, Class, Closing, End, Event, Frame, Front, Limit, LinkId, News, Options,
    Origin, Out, Outcome as Given, Proved, kind,
};
use myko_proof_slice::note;

const fn origin(number: u8) -> Origin {
    Origin([number; 32])
}

fn come_from(hub: &mut TestHub, link: u64, from: Option<Origin>) {
    hub.attach(LinkId(link), BINDING, from, None, 0);
}

fn grant(holder: &PublicKey, scope: Scope, ends: Option<u64>) -> Statement {
    Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(holder)),
        access: Access::Read,
        scope,
        not_before: None,
        not_after: ends.map(WallTime),
    })
}

fn removal(of: EntryId) -> Outcome<Statement> {
    Ok(Statement::Removal(
        Removal::new(Removed::Statement(of), Vec::new()).ok_or("no removal")?,
    ))
}

fn state(net: &mut Net, at: usize, root: Root, statement: Statement) -> Outcome<EntryId> {
    let entry = net.local(at, |node| node.state(root, statement))??;
    Ok(entry.header().id())
}

fn one(id: &str) -> Scope {
    Scope::Subject {
        ty: note(),
        subject: Subject::Entity(id.into()),
    }
}

/// Answers all that a hub asks a hand, until it asks no more: news with
/// nothing, and a walk with `reply`. Gives the kinds that were asked.
fn answer_all(
    hub: &mut TestHub,
    hand: &Hand,
    mut asked: Vec<(u64, String, Vec<u8>)>,
    now: u64,
    reply: &Given,
) -> (Vec<String>, Vec<Event>) {
    let (mut kinds, mut events) = (Vec::new(), Vec::new());
    while let Some((id, kind, _)) = asked.pop() {
        let outcome = if kind == kind::NEWS {
            Given::Body(Vec::new())
        } else {
            reply.clone()
        };
        kinds.push(kind);
        hub.received(
            hand.link,
            Channel::First,
            &Frame::Answer { id, outcome }.encode(),
            now,
        );
        let released = hub.release(now);
        asked.extend(asks(&released));
        events.extend(released.events);
    }
    (kinds, events)
}

#[test]
fn an_endpoint_has_one_place_and_the_newest_strangers_stay() -> Outcome {
    let (mut net, _) = alone(Options {
        strangers: 2,
        ..options()
    })?;
    let hub = net.hub(0)?;
    // The same endpoint, again and again, moves nobody but itself.
    come_from(hub, 1, Some(origin(1)));
    for link in 2..50 {
        come_from(hub, link, Some(origin(2)));
    }
    let released = hub.release(0);
    assert_eq!(closed(&released), vec![Closing::Again; 47]);
    assert!(
        !released
            .out
            .contains(&Out::Close(LinkId(1), Closing::Refused))
    );
    // Of others the oldest makes room, and the newcomer stays.
    come_from(hub, 50, Some(origin(3)));
    let released = hub.release(0);
    assert_eq!(released.out, [Out::Close(LinkId(1), Closing::Refused)]);
    assert_eq!(closed(&released), [Closing::Busy]);
    // Without an origin each counts for itself.
    come_from(hub, 51, None);
    come_from(hub, 52, None);
    let released = hub.release(0);
    assert_eq!(
        released.out,
        [49, 50].map(|link| Out::Close(LinkId(link), Closing::Refused))
    );
    // One that proves its key in time is out of their way.
    let hand = Hand {
        link: LinkId(52),
        ..Hand::new("stranger")
    };
    hand.give(hub, &Frame::Hello(hand.proof(End::Dialer)));
    for link in 53..60 {
        come_from(hub, link, None);
    }
    assert!(
        !hub.release(0)
            .out
            .contains(&Out::Close(LinkId(52), Closing::Refused))
    );
    Ok(())
}

#[test]
fn a_named_peer_has_a_place_that_no_stranger_takes() -> Outcome {
    let (mut net, _) = alone(Options {
        strangers: 2,
        ..options()
    })?;
    let hand = |link| Hand {
        link: LinkId(link),
        ..Hand::new("server 1")
    };
    let peer = hand(0).keys.public();
    let crowd = |hub: &mut TestHub, from: u64| {
        for link in from..from.saturating_add(100) {
            let number = u8::try_from(link % 200).unwrap_or(0).saturating_add(50);
            come_from(hub, link, Some(origin(number)));
        }
        told(&hub.release(0)).len()
    };
    let enters = |hub: &mut TestHub, link: u64, from| {
        come_from(hub, link, from);
        crowd(hub, link.saturating_add(1));
        let hand = hand(link);
        hand.give(hub, &Frame::Hello(hand.proof(End::Dialer)));
        let is_in = hub
            .peers()
            .is_ok_and(|all| all.iter().any(|one| one.link == Some(hand.link)));
        hub.closed(hand.link, 0);
        hub.release(0);
        is_in
    };
    let hub = net.hub(0)?;
    // Before it is named, what is expected of it says nothing.
    hub.expect(peer, origin(7));
    hub.name(peer, About::Everything);
    assert!(!enters(hub, 1000, Some(origin(7))));
    // The program says where it comes from.
    hub.expect(peer, origin(7));
    assert!(enters(hub, 2000, Some(origin(7))));
    // It proved its key from there, and then from another endpoint.
    assert!(!enters(hub, 3000, Some(origin(8))));
    come_from(hub, 4000, Some(origin(8)));
    let first = hand(4000);
    first.give(hub, &Frame::Hello(first.proof(End::Dialer)));
    hub.closed(LinkId(4000), 0);
    assert!(enters(hub, 5000, Some(origin(8))));
    let shown = hub.peers()?;
    let shown = shown.iter().find(|one| one.key == peer);
    assert_eq!(shown.and_then(|one| one.origin), Some(origin(8)));
    // No more than two for a peer, however many it proves its key from.
    for number in 9..20 {
        let link = 6000 + u64::from(number);
        come_from(hub, link, Some(origin(number)));
        let hand = hand(link);
        hand.give(hub, &Frame::Hello(hand.proof(End::Dialer)));
        hub.closed(hand.link, 0);
    }
    assert!(!enters(hub, 7000, Some(origin(8))));
    assert!(enters(hub, 8000, Some(origin(7))));
    hub.forget(&peer);
    assert!(!enters(hub, 9000, Some(origin(7))));
    // A stranger that proves its key has none.
    let stranger = Hand {
        link: LinkId(9500),
        ..Hand::new("stranger")
    };
    come_from(hub, 9500, Some(origin(30)));
    stranger.give(hub, &Frame::Hello(stranger.proof(End::Dialer)));
    assert_eq!(hub.connected().count(), 1);
    hub.closed(stranger.link, 0);
    come_from(hub, 10_000, Some(origin(30)));
    crowd(hub, 10_001);
    assert_eq!(hub.class(LinkId(10_000)), Class::Proving);
    assert_eq!(hub.longest(LinkId(10_000)), 1024);
    let hand = Hand {
        link: LinkId(10_000),
        ..Hand::new("stranger")
    };
    let released = hand.give(hub, &Frame::Hello(hand.proof(End::Dialer)));
    assert_eq!(released.out, []);
    Ok(())
}

#[test]
fn a_peer_that_is_connected_when_it_is_named_has_a_place() -> Outcome {
    let (mut net, _) = alone(Options {
        strangers: 1,
        ..options()
    })?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    come_from(hub, 1, Some(origin(5)));
    come_from(hub, 2, Some(origin(6)));
    assert_eq!(closed(&hub.release(0)), [Closing::Busy]);
    // This node dialed it.
    hub.attach(LINK, BINDING, Some(origin(5)), Some(hand.keys.public()), 0);
    hand.give(hub, &Frame::Hello(hand.proof(End::Listener)));
    hub.name(hand.keys.public(), About::Everything);
    hub.closed(LINK, 0);
    come_from(hub, 3, Some(origin(5)));
    come_from(hub, 4, Some(origin(7)));
    // Only the stranger from before made room.
    let released = hub.release(0);
    assert_eq!(released.out, [Out::Close(LinkId(2), Closing::Refused)]);
    Ok(())
}

#[test]
fn whoever_proved_no_key_is_told_one_thing_whatever_the_cause() -> Outcome {
    let refused = [Closing::Refused];
    let friend = Hand::new("friend");
    let limits = || Options {
        strangers: 1,
        admit: Admit::Only(BTreeSet::from([friend.keys.public()])),
        ..options()
    };
    let (mut net, _) = alone(limits())?;
    let hub = net.hub(0)?;
    // Too long.
    come_from(hub, 1, None);
    hub.received(LinkId(1), Channel::First, &[0; 2000], 0);
    let released = hub.release(0);
    assert_eq!(
        (told(&released), closed(&released)),
        (refused.into(), vec![Closing::TooLong])
    );
    // The driver could not read it.
    come_from(hub, 1, None);
    hub.broke(LinkId(1), Closing::TooLong, 0);
    let released = hub.release(0);
    assert_eq!(
        (told(&released), closed(&released)),
        (refused.into(), vec![Closing::TooLong])
    );
    // Too slow.
    come_from(hub, 1, None);
    hub.tick(10_000);
    let released = hub.release(10_000);
    assert_eq!(
        (told(&released), closed(&released)),
        (refused.into(), vec![Closing::Silent])
    );
    // Not let in, with a proof and with none.
    for hand in [Hand::new("stranger"), Hand::new("server 0")] {
        let released = hand.enter(hub);
        assert_eq!(
            (told(&released), closed(&released)),
            (refused.into(), refused.into())
        );
    }
    // The node leaves, or stops.
    come_from(hub, 1, None);
    hub.leave();
    let released = hub.release(0);
    assert_eq!(
        (told(&released), closed(&released)),
        (refused.into(), vec![Closing::Leaving])
    );
    friend.enter(hub);
    come_from(hub, 1, None);
    net.seat(0)?.disk.0.borrow_mut().left = Some(0);
    let hub = net.hub(0)?;
    hub.local(|node| node.saw([friend.keys.public()]).is_ok())
        .ok();
    let released = hub.release(0);
    // Whoever proved a key is told why nothing more comes.
    assert_eq!(told(&released), [Closing::Refused, Closing::Stopped]);
    assert_eq!(closed(&released), [Closing::Stopped, Closing::Stopped]);
    let hub = net.hub(0)?;
    come_from(hub, 2, None);
    let released = hub.release(0);
    assert_eq!(
        (told(&released), closed(&released)),
        (refused.into(), vec![Closing::Stopped])
    );
    Ok(())
}

#[test]
fn a_proof_that_was_read_elsewhere_counts_only_where_it_belongs() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    let hand = Hand::new("stranger");
    let frame = Frame::Hello(hand.proof(End::Dialer)).encode();
    let proof = Proved::read(&frame, End::Dialer, &BINDING).ok_or("a good proof")?;
    assert_eq!(Proved::read(&frame, End::Listener, &BINDING), None);
    assert_eq!(Proved::read(&frame, End::Dialer, &[4; 32]), None);
    assert_eq!(Proved::read(&terms_frame(), End::Dialer, &BINDING), None);
    // On another connection, and on one that this node dialed.
    hub.attach(LINK, [4; 32], None, None, 0);
    hub.proved(LINK, proof.clone(), 0);
    assert_eq!(closed(&hub.release(0)), [Closing::Refused]);
    hub.attach(LINK, BINDING, None, Some(hand.keys.public()), 0);
    hub.proved(LINK, proof.clone(), 0);
    assert_eq!(closed(&hub.release(0)), [Closing::Refused]);
    hub.attach(LINK, BINDING, None, None, 0);
    hub.proved(LINK, proof.clone(), 0);
    let released = hub.release(0);
    assert_eq!(closed(&released), []);
    assert!(matches!(released.events.as_slice(), [Event::Opened { .. }]));
    // A second one is a fault.
    hub.proved(LINK, proof, 0);
    assert_eq!(closed(&hub.release(0)), [Closing::Refused]);
    Ok(())
}

fn terms_frame() -> Vec<u8> {
    Frame::Terms(terms()).encode()
}

/// Sends news of a root again and again to a node that answers each walk
/// with `reply`, a millisecond apart. Gives the walks and the events.
fn liar(reply: impl Fn(u64) -> Given, count: u64) -> Outcome<(usize, Vec<Event>)> {
    let (mut net, project) = alone(options())?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    let first = hand.come(hub);
    let (kinds, mut events) = answer_all(hub, &hand, asks(&first), 1, &reply(0));
    let mut walks = kinds.iter().filter(|kind| *kind == kind::WALK).count();
    for number in 0..count {
        let news = News::encode_all(&[News {
            root: project,
            front: Some(Front {
                hash: [u8::try_from(number % 251)?; 32],
                whole: true,
            }),
        }]);
        let now = number.saturating_add(2);
        let frame = Frame::Ask {
            id: number,
            kind: kind::NEWS.into(),
            body: news,
        };
        hub.received(LINK, Channel::First, &frame.encode(), now);
        let released = hub.release(now);
        for _ in &released.out {
            wrote(hub);
        }
        events.extend(released.events.clone());
        let (kinds, more) = answer_all(hub, &hand, asks(&released), now, &reply(number));
        walks = walks.saturating_add(kinds.iter().filter(|kind| *kind == kind::WALK).count());
        events.extend(more);
        for _ in 0..4 {
            wrote(hub);
        }
    }
    Ok((walks, events))
}

#[test]
fn every_walk_that_brings_nothing_leads_to_a_lull() -> Outcome {
    let is_stuck = |event: &&Event| matches!(event, Event::Stuck { .. });
    for reply in [
        Given::UnknownKind,
        Given::TooLong(1 << 40),
        Given::Body(Reply::Nothing.encode()),
        Given::Body(b"garbage".to_vec()),
    ] {
        let (walks, events) = liar(|_| reply.clone(), 200)?;
        assert!(walks < 25, "{walks} walks for {reply:?}");
        // The program is told once of the size that is in the way.
        assert!(events.iter().filter(is_stuck).count() <= 2, "{reply:?}");
    }
    let (walks, events) = liar(|number| Given::TooLong((1 << 40) + number), 200)?;
    assert!(walks < 25, "{walks} walks");
    let stuck = events.iter().filter(is_stuck).count();
    assert!((3..25).contains(&stuck), "{stuck} times stuck");
    Ok(())
}

#[test]
fn writes_of_this_node_do_not_end_a_lull() -> Outcome {
    let (mut net, project) = alone(options())?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    let mut asked = asks(&hand.come(hub));
    let mut walks = 0;
    // The peer answers each ask only after this node wrote once more.
    for number in 2..200 {
        let draft = myko_proof_slice::relaxed("a", "title", &[1])?;
        let hub = net.hub(0)?;
        hub.local(|node| node.write_seen(project, draft))??;
        let released = hub.release(number);
        asked.extend(asks(&released));
        for (id, kind, _) in std::mem::take(&mut asked) {
            let outcome = if kind == kind::NEWS {
                Given::Body(Vec::new())
            } else {
                walks += 1;
                Given::Body(Reply::Nothing.encode())
            };
            hub.received(
                LINK,
                Channel::First,
                &Frame::Answer { id, outcome }.encode(),
                number,
            );
        }
        asked.extend(asks(&hub.release(number)));
    }
    assert!(walks < 30, "{walks} walks");
    Ok(())
}

#[test]
fn a_guest_that_is_named_is_told_what_it_may_send_now() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hand = Hand::new("server 9");
    let hub = net.hub(0)?;
    let said = |frames: Vec<Frame>| -> Vec<u64> {
        let terms = frames.into_iter().filter_map(|frame| match frame {
            Frame::Terms(terms) => Some(terms.frame_bytes),
            _ => None,
        });
        terms.collect()
    };
    assert_eq!(said(frames(&hand.come(hub))), [64 * 1024]);
    hub.name(hand.keys.public(), About::Everything);
    let released = hub.release(1);
    // The driver is told first, so it never cuts off a peer that keeps to it.
    let place = |what: fn(&Out) -> bool| released.out.iter().position(what);
    let longest = place(|out| *out == Out::Longest(LINK, 8 * 1024 * 1024));
    let sent = place(|out| matches!(out, Out::Send(..)));
    assert!(longest.is_some() && longest < sent, "{longest:?} {sent:?}");
    assert_eq!(said(frames(&released)), [8 * 1024 * 1024]);
    // Named again, it is told nothing that it knows.
    hub.name(hand.keys.public(), About::Everything);
    assert_eq!(hub.release(1).out, []);
    Ok(())
}

/// A node with a project and a guest that dialed it and may read `scope`.
fn partial(scope: Scope) -> Outcome<(Net, Root, EntryId)> {
    let (mut net, project) = alone(options())?;
    let guest = net.add("guest", options())?;
    let key = net.key(guest)?;
    let given = state(&mut net, 0, project, grant(&key, scope.clone(), None))?;
    net.local(guest, |node| node.want(project, [Part::Of(scope)]))??;
    net.name(guest, 0, About::Everything)?;
    net.name(0, guest, About::Everything)?;
    net.dial(guest, 0)?;
    net.settle()?;
    Ok((net, project, given))
}

fn values(net: &Net, at: usize, root: Root, id: &str) -> Outcome<myko_node::Shown> {
    let subject = Subject::Entity(id.into());
    Ok(net.node(at)?.shown(root, &note(), &subject, "title").value)
}

#[test]
fn a_partial_reader_hears_of_what_it_may_read_and_of_nothing_else() -> Outcome {
    let (mut net, project, _) = partial(one("a"))?;
    let shown = myko_node::Shown::Value(b"secret".to_vec());
    assert_eq!(values(&net, 2, project, "a")?, shown);
    net.spy = Some(Vec::new());
    // Not of a change of another entity, nor of a grant to another node.
    for number in 0..5_u8 {
        net.write(0, project, "b", &[number])?;
    }
    let other = net.key(1)?;
    state(&mut net, 0, project, grant(&other, Scope::Root, None))?;
    net.settle()?;
    assert_eq!(net.spy.replace(Vec::new()).unwrap_or_default(), []);
    // Of its own, without a hash of what else there is.
    net.write(0, project, "a", b"more")?;
    let sent = net.spy.replace(Vec::new()).unwrap_or_default();
    let [(0, frame)] = sent.as_slice() else {
        return Err(format!("{} frames", sent.len()).into());
    };
    let Frame::Ask { kind, body, .. } = Frame::decode(frame)? else {
        return Err("news is an ask".into());
    };
    assert_eq!(kind, kind::NEWS);
    assert_eq!(
        News::decode_all(&body)?,
        [News {
            root: project,
            front: None
        }]
    );
    net.settle()?;
    let shown = myko_node::Shown::Value(b"more".to_vec());
    assert_eq!(values(&net, 2, project, "a")?, shown);
    assert_eq!(net.node(2)?.gaps(&project, &Part::Of(one("a")))?, []);
    // Of a grant to itself, and of what everyone may read.
    net.spy = Some(Vec::new());
    let guest = net.key(2)?;
    state(&mut net, 0, project, grant(&guest, one("b"), None))?;
    assert!(!net.spy.replace(Vec::new()).unwrap_or_default().is_empty());
    net.settle()?;
    net.spy = Some(Vec::new());
    net.local(0, |node| node.sign_receipt(project))??;
    assert_eq!(net.spy.replace(Vec::new()).unwrap_or_default().len(), 1);
    net.settle()?;
    // One that reads all is told the hash.
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    net.dial(1, 0)?;
    net.settle()?;
    net.spy = Some(Vec::new());
    net.write(0, project, "c", b"1")?;
    let sent = net.spy.take().unwrap_or_default();
    let fronts: Vec<_> = sent
        .iter()
        .filter_map(|(_, frame)| match Frame::decode(frame).ok()? {
            Frame::Ask { body, .. } => News::decode_all(&body).ok(),
            _ => None,
        })
        .flatten()
        .map(|news| news.front.is_some())
        .collect();
    assert_eq!(fronts, [true]);
    Ok(())
}

/// A walk has questions that bring nothing to store, before the last ones. One
/// that began anew after each `later` would spend what it is allowed on the
/// first ones for ever.
#[test]
fn a_walk_gets_to_its_last_question_though_only_one_is_allowed_at_a_time() -> Outcome {
    let (mut net, project) = alone(options())?;
    net.seat(0)?.options.limits.insert(
        kind::WALK.into(),
        Limit {
            count: 1,
            every_ms: 300,
        },
    );
    net.kill(0)?;
    net.start(0)?;
    let guest = net.add("guest", options())?;
    let key = net.key(guest)?;
    state(&mut net, 0, project, grant(&key, one("a"), None))?;
    for number in 0..5_u8 {
        net.write(0, project, "b", &[number])?;
    }
    net.write(0, project, "a", b"last")?;
    net.write(0, project, "b", b"more")?;
    let part = Part::Of(one("a"));
    let wanted = part.clone();
    net.local(guest, |node| node.want(project, [wanted]))??;
    net.name(guest, 0, About::Everything)?;
    net.dial(guest, 0)?;
    let shown = myko_node::Shown::Value(b"last".to_vec());
    for _ in 0..200 {
        net.settle()?;
        net.pass(50)?;
    }
    assert_eq!(values(&net, guest, project, "a")?, shown);
    assert_eq!(net.node(guest)?.gaps(&project, &part)?, []);
    Ok(())
}

#[test]
fn a_partial_reader_hears_when_its_source_knows_more() -> Outcome {
    // Node 1 is behind node 0, and the guest asks only node 1.
    let mut net = Net::default();
    for name in ["server 0", "server 1", "guest"] {
        let small = Options {
            reply_bytes: 700,
            ..options()
        };
        net.add(name, small)?;
    }
    let (_, project) = net.found(&[0, 1])?;
    let guest = net.key(2)?;
    state(&mut net, 0, project, grant(&guest, one("a"), None))?;
    net.write(0, project, "a", b"1")?;
    // What makes node 1 sure in the end is nothing that the guest may read.
    for number in 0..20_u8 {
        net.write(0, project, "b", &[number; 90])?;
    }
    for (at, peer) in [(0, 1), (1, 0), (1, 2), (2, 1)] {
        net.name(at, peer, About::Everything)?;
    }
    net.local(2, |node| node.want(project, [Part::Of(one("a"))]))??;
    net.dial(2, 1)?;
    net.settle()?;
    assert!(!net.node(2)?.gaps(&project, &Part::Of(one("a")))?.is_empty());
    // The guest is done with all that it heard of before the next frame
    // reaches node 1. So only a notice can bring it back.
    let source = net.dial(1, 0)?;
    loop {
        let ready = net.ready();
        let frame = ready
            .iter()
            .find(|(link, _)| *link != source)
            .or_else(|| ready.first());
        let Some((link, end)) = frame.copied() else {
            break;
        };
        net.step(link, end)?;
    }
    assert_eq!(net.node(2)?.gaps(&project, &Part::Of(one("a")))?, []);
    assert_eq!(
        values(&net, 2, project, "a")?,
        myko_node::Shown::Value(b"1".to_vec())
    );
    Ok(())
}

#[test]
fn a_peer_that_was_shut_out_is_sent_nothing_from_that_moment() -> Outcome {
    let (mut net, project, given) = partial(Scope::Root)?;
    let guest = net.key(2)?;
    // An answer for it waits when the removal is stored.
    let body = walk_of(&net, 2, project, net.key(0)?)?;
    let link = *net.wires.keys().next().ok_or("no connection")?;
    let ask = Frame::Ask {
        id: 900,
        kind: kind::WALK.into(),
        body,
    };
    net.write(0, project, "a", b"late")?;
    let hub = net.hub(0)?;
    hub.received(link, Channel::First, &ask.encode(), 1);
    let statement = removal(given)?;
    hub.local(|node| node.state(project, statement))??;
    net.spy = Some(Vec::new());
    net.release(0)?;
    assert_eq!(net.spy.take().unwrap_or_default(), []);
    assert_eq!(
        net.closings.last().map(|last| last.2),
        Some(Closing::Withdrawn)
    );
    assert!(net.wires.is_empty());
    assert_shut_out(&mut net, project, &guest)
}

#[test]
fn a_named_peer_that_lost_every_right_is_let_in_where_the_options_say_so() -> Outcome {
    let (mut net, project) = alone(Options {
        lets_withdrawn_in: true,
        ..options()
    })?;
    let guest = net.add("guest", options())?;
    let key = net.key(guest)?;
    let given = state(&mut net, 0, project, grant(&key, one("a"), None))?;
    net.local(guest, |node| node.want(project, [Part::Of(one("a"))]))??;
    net.name(guest, 0, About::Everything)?;
    net.name(0, guest, About::Everything)?;
    net.dial(guest, 0)?;
    net.settle()?;
    let shown = myko_node::Shown::Value(b"secret".to_vec());
    assert_eq!(values(&net, guest, project, "a")?, shown);

    // The removal ends the connection, as it does without the option.
    let statement = removal(given)?;
    net.hub(0)?.local(|node| node.state(project, statement))??;
    net.release(0)?;
    assert_eq!(
        net.closings.last().map(|last| last.2),
        Some(Closing::Withdrawn)
    );
    assert!(net.wires.is_empty());

    // It is let in again, from either side, and is given nothing of the root.
    assert!(!net.hub(0)?.is_withdrawn(&key)?);
    assert!(net.node(0)?.is_withdrawn(&project, &key)?);
    net.write(0, project, "a", b"late")?;
    for (from, to) in [(guest, 0), (0, guest)] {
        let link = net.dial(from, to)?;
        net.settle()?;
        assert_eq!(net.wires.len(), 1, "{from}");
        assert_eq!(values(&net, guest, project, "a")?, shown);
        net.cut(link)?;
        net.settle()?;
    }
    Ok(())
}

/// Neither dialed nor let in, though it is named, and not after a restart.
fn assert_shut_out(net: &mut Net, project: Root, guest: &PublicKey) -> Outcome {
    for again in [false, true] {
        if again {
            net.kill(0)?;
            net.start(0)?;
        }
        assert!(net.hub(0)?.is_withdrawn(guest)?);
        for (from, to) in [(0, 2), (2, 0)] {
            net.spy = Some(Vec::new());
            net.dial(from, to)?;
            net.settle()?;
            let sent = net.spy.take().unwrap_or_default();
            assert!(sent.iter().all(|(at, _)| *at != 0), "{again} {from}");
            assert!(net.wires.is_empty());
        }
    }
    // A new grant lets it in again.
    state(net, 0, project, grant(guest, one("a"), None))?;
    assert!(!net.hub(0)?.is_withdrawn(guest)?);
    assert!(!net.node(0)?.is_withdrawn(&project, guest)?);
    net.dial(2, 0)?;
    net.settle()?;
    assert_eq!(net.wires.len(), 1);
    Ok(())
}

#[test]
fn a_right_that_the_clock_ends_shuts_out_as_a_removal_does() -> Outcome {
    for rights in [0, 1] {
        let (mut net, project) = alone(Options {
            rights,
            ..options()
        })?;
        let hand = Hand::new("guest");
        let guest = hand.keys.public();
        state(&mut net, 0, project, grant(&guest, one("a"), Some(5000)))?;
        let hub = net.hub(0)?;
        hub.name(guest, About::Everything);
        let first = hand.come(hub);
        assert!(!asks(&first).is_empty());
        let mut now = 1000;
        let mut end = None;
        while now < 8000 {
            now += 100;
            net.clock.set(now);
            let hub = net.hub(0)?;
            hub.tick(now);
            let released = hub.release(now);
            if !closed(&released).is_empty() {
                assert_eq!(closed(&released), [Closing::Withdrawn]);
                assert_eq!(told(&released), [Closing::Refused]);
                end = Some(now);
                break;
            }
        }
        let end = end.ok_or("it stays")?;
        assert!((5001..5500).contains(&end), "{end}");
        assert!(net.hub(0)?.is_withdrawn(&guest)?);
    }
    Ok(())
}

/// All that a node holds, as the reply to an ask that more is to follow.
fn all_of(net: &Net, at: usize) -> Outcome<Given> {
    let disk = &net.seats.get(at).ok_or("no seat")?.disk;
    let entries = disk
        .0
        .borrow()
        .journal
        .records()
        .map(|record| record.durable().stored_bytes())
        .collect();
    let reply = Reply::Entries {
        entries,
        walked: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    Ok(Given::Body(reply.encode()))
}

#[test]
fn a_walk_under_way_stops_when_the_name_covers_the_root_no_more() -> Outcome {
    for is_covered in [true, false] {
        let (mut net, project) = pair()?;
        // The peer is no node of the owner, so only its name lets it be
        // asked. It brings what node 1 wrote.
        let hand = Hand::new("relay");
        let hub = net.hub(0)?;
        hub.name(hand.keys.public(), About::Roots([project].into()));
        let asked = asks(&hand.come(hub));
        let [(id, _, _)] = asked.as_slice() else {
            return Err("one walk".into());
        };
        net.write(1, project, "a", b"new")?;
        let outcome = all_of(&net, 1)?;
        let hub = net.hub(0)?;
        if !is_covered {
            hub.name(hand.keys.public(), About::Roots(BTreeSet::new()));
        }
        let released = hand.give(hub, &Frame::Answer { id: *id, outcome });
        let walks = asks(&released)
            .iter()
            .filter(|ask| ask.1 == kind::WALK)
            .count();
        assert_eq!(walks, usize::from(is_covered));
    }
    Ok(())
}

#[test]
fn a_peer_is_named_for_a_root_whose_owner_is_not_known_yet() -> Outcome {
    // Node 2 took a grant back from node 0, and is told to copy a root from
    // it that it holds nothing of. It must ask, or it never learns of it.
    let (mut net, project) = alone(options())?;
    net.add("person", options())?;
    let (_, own) = net.found(&[2])?;
    let server = net.key(0)?;
    let given = state(&mut net, 2, own, grant(&server, Scope::Root, None))?;
    let statement = removal(given)?;
    state(&mut net, 2, own, statement)?;
    net.name(2, 0, About::Everything)?;
    assert!(net.hub(2)?.is_withdrawn(&server)?);
    net.local(2, |node| node.want(project, [Part::All]))??;
    assert!(!net.hub(2)?.is_withdrawn(&server)?);
    net.spy = Some(Vec::new());
    net.dial(2, 0)?;
    net.settle()?;
    let own = own.to_string();
    let asked = net.spy.take().unwrap_or_default();
    let names = |root: &str| {
        asked.iter().any(|(at, frame)| {
            *at == 2
                && frame
                    .windows(root.len())
                    .any(|part| part == root.as_bytes())
        })
    };
    assert!(names(&project.to_string()));
    assert!(
        !names(&own),
        "it is asked about the root it was shut out of"
    );
    Ok(())
}

#[test]
fn news_of_a_root_that_is_not_wanted_takes_no_memory_and_no_walk() -> Outcome {
    let (mut net, project) = alone(options())?;
    let hand = Hand::new("server 1");
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    let first = asks(&hand.come(hub));
    let nothing = Given::Body(Reply::Nothing.encode());
    answer_all(hub, &hand, first, 1, &nothing);
    let before = hub.walks_of(&hand.keys.public());
    let name = project.to_string();
    let mut news = Vec::new();
    for number in 0..500 {
        let end = name.len().saturating_sub(4);
        let other = format!("{}{number:04x}", name.get(..end).ok_or("too short")?);
        news.push(News {
            root: Root::parse(&other)?,
            front: None,
        });
    }
    let frame = Frame::Ask {
        id: 1,
        kind: kind::NEWS.into(),
        body: News::encode_all(&news),
    };
    let released = hand.give(hub, &frame);
    assert_eq!(asks(&released), []);
    assert_eq!(hub.walks_of(&hand.keys.public()), before);
    Ok(())
}

#[test]
fn the_same_run_that_says_it_lost_a_connection_is_believed() -> Outcome {
    // Both ends dialed. The one that stays is the one the smaller key
    // dialed, unless the peer says that it is gone.
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    let mine = hub.node().key();
    let mut tried = (0, 0);
    for name in ["one", "two", "three", "four", "five", "six"] {
        for says_so in [false, true] {
            let hand = Hand::new(name);
            let peer = hand.keys.public();
            hub.name(peer, About::Everything);
            // This node dialed the first.
            hub.attach(LinkId(1), [1; 32], None, Some(peer), 0);
            let first = Hand {
                link: LinkId(1),
                binding: [1; 32],
                ..Hand::new(name)
            };
            first.give(hub, &Frame::Hello(first.proof(End::Listener)));
            let lost = says_so.then_some([1; 32]);
            hub.attach(LINK, BINDING, None, None, 0);
            let hello =
                common::hand::proof(&hand.keys, End::Dialer, &BINDING, common::hand::RUN, lost);
            let released = hand.give(hub, &Frame::Hello(hello));
            let expected = if says_so || mine > peer {
                tried.0 += 1;
                Closing::Replaced
            } else {
                tried.1 += 1;
                Closing::Twice
            };
            assert_eq!(closed(&released), [expected], "{name} {says_so}");
            hub.forget(&peer);
            hub.release(0);
        }
    }
    assert!(tried.0 > 6 && tried.1 > 0, "{tried:?}");
    Ok(())
}

#[test]
fn over_its_limit_a_peer_is_asked_to_come_later() -> Outcome {
    let two = Limit {
        count: 2,
        every_ms: 1000,
    };
    let (mut net, _) = alone(Options {
        limits: BTreeMap::from([("app/kept/1".to_owned(), two)]),
        ..options()
    })?;
    let hub = net.hub(0)?;
    let heard = std::rc::Rc::new(std::cell::Cell::new(0));
    for (kind, limit) in [
        ("app/two/1", two),
        ("app/free/1", Limit::NONE),
        // The operator's limit goes before the one in the program.
        ("app/kept/1", Limit::NONE),
        (
            "app/none/1",
            Limit {
                count: 0,
                every_ms: 50,
            },
        ),
    ] {
        let heard = std::rc::Rc::clone(&heard);
        let handler = move |_: &mut common::TestNode, _: &PublicKey, _: &[u8]| {
            heard.set(heard.get() + 1);
            Ok(Vec::new())
        };
        hub.on(kind, limit, Box::new(handler));
    }
    let hand = Hand::new("server 1");
    hub.name(hand.keys.public(), About::Everything);
    hand.come(hub);
    let given = Some(Given::Body(Vec::new()));
    for kind in ["app/two/1", "app/kept/1"] {
        assert_eq!(hand.ask(hub, 1, kind, Vec::new()), given);
        assert_eq!(hand.ask(hub, 2, kind, Vec::new()), given);
        let later = Some(Given::Later(500));
        assert_eq!(hand.ask(hub, 3, kind, Vec::new()), later);
    }
    for id in 0..20 {
        assert_eq!(hand.ask(hub, id, "app/free/1", Vec::new()), given);
    }
    // Nothing is no limit, in the count as in the time.
    assert_eq!(hand.ask(hub, 9, "app/none/1", Vec::new()), given);
    assert_eq!(heard.get(), 25);
    // A message past the limit is dropped, and the connection lives.
    let tell = Frame::Tell {
        kind: "app/two/1".into(),
        body: Vec::new(),
    };
    assert_eq!(hand.give(hub, &tell).out, []);
    assert_eq!(heard.get(), 25);
    // It is counted for the peer and not for the connection. Another peer
    // has room of its own.
    hub.closed(LINK, 1);
    hand.come(hub);
    let later = Some(Given::Later(500));
    assert_eq!(hand.ask(hub, 3, "app/two/1", Vec::new()), later);
    let other = Hand {
        link: LinkId(6000),
        ..Hand::new("other")
    };
    other.come(hub);
    assert_eq!(other.ask(hub, 1, "app/two/1", Vec::new()), given);
    // Room for one is there after the half of the time, and no more.
    hub.tick(502);
    hub.received(LINK, Channel::First, &ask_two(4).encode(), 502);
    hub.received(LINK, Channel::First, &ask_two(5).encode(), 502);
    let outcomes: Vec<_> = frames(&hub.release(502))
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Answer { outcome, .. } => Some(outcome),
            _ => None,
        })
        .collect();
    assert!(matches!(
        outcomes.as_slice(),
        [Given::Body(_), Given::Later(499 | 500)]
    ));
    Ok(())
}

fn ask_two(id: u64) -> Frame {
    Frame::Ask {
        id,
        kind: "app/two/1".into(),
        body: Vec::new(),
    }
}

#[test]
fn nodes_with_limits_on_walks_and_news_agree_all_the_same() -> Outcome {
    let (mut net, project) = pair()?;
    let slow = Limit {
        count: 1,
        every_ms: 300,
    };
    for at in 0..2 {
        net.seat(at)?.options.limits = [kind::WALK, kind::NEWS]
            .map(|kind| (kind.to_owned(), slow))
            .into();
        net.kill(at)?;
        net.start(at)?;
    }
    net.dial(0, 1)?;
    for number in 0..10_u8 {
        net.write(usize::from(number % 2), project, &format!("{number}"), &[1])?;
    }
    let mut passes = 0;
    while net.stored(0)? != net.stored(1)? || !net.ready().is_empty() {
        net.settle()?;
        net.pass(50)?;
        passes += 1;
        assert!(passes < 200, "they never agree");
    }
    assert!(passes > 2, "no limit held");
    assert_eq!(net.wires.len(), 1);
    let walks = net.frames_of("myko/peer/ask/1");
    assert!(walks < 200, "{walks} asks");
    Ok(())
}

#[test]
fn two_nodes_on_one_endpoint_do_not_shut_out_each_other() -> Outcome {
    // Three nodes of one owner. The last two share an endpoint.
    let (mut net, _) = group(3)?;
    let shared = Some(origin(9));
    let links: Vec<_> = net.wires.keys().copied().collect();
    for link in links {
        net.cut(link)?;
    }
    let strangers = Options {
        strangers: 1,
        ..options()
    };
    net.seat(0)?.options = strangers;
    net.kill(0)?;
    net.start(0)?;
    let hub = net.hub(0)?;
    for (link, name) in [(1, "server 1"), (2, "server 2")] {
        let hand = Hand {
            link: LinkId(link),
            ..Hand::new(name)
        };
        hub.expect(hand.keys.public(), origin(9));
        hub.attach(LinkId(link), BINDING, shared, None, 0);
        hand.give(hub, &Frame::Hello(hand.proof(End::Dialer)));
    }
    assert_eq!(hub.connected().count(), 2);
    // Taking the name from one leaves the other its place.
    let gone = Hand::new("server 1").keys.public();
    hub.forget(&gone);
    hub.closed(LinkId(2), 0);
    hub.release(0);
    hub.attach(LinkId(3), BINDING, shared, None, 0);
    come_from(hub, 4, Some(origin(10)));
    assert_eq!(closed(&hub.release(0)), []);
    Ok(())
}

#[test]
fn a_node_whose_journal_failed_does_not_look_like_one_that_has_nothing() -> Outcome {
    // An ask of a root that it holds, news and a new connection, each in the
    // round in which the journal fails and after it.
    for case in 0..3 {
        let (mut net, project) = pair()?;
        let source = net.key(0)?;
        let body = walk_of(&net, 1, project, source)?;
        let link = *net.wires.keys().next().ok_or("no connection")?;
        let ask = |kind: &str, body| Frame::Ask {
            id: 900,
            kind: kind.into(),
            body,
        };
        let news = News {
            root: project,
            front: None,
        };
        net.seat(0)?.disk.0.borrow_mut().left = Some(0);
        let hub = net.hub(0)?;
        let draft = myko_proof_slice::relaxed("a", "title", b"lost")?;
        if case > 0 {
            assert!(hub.local(|node| node.write_seen(project, draft)).is_err());
        } else {
            hub.tick(1_000_000);
        }
        hub.received(
            link,
            Channel::First,
            &ask(kind::WALK, body).encode(),
            1_000_000,
        );
        hub.received(
            link,
            Channel::First,
            &ask(kind::NEWS, News::encode_all(&[news])).encode(),
            1_000_000,
        );
        let released = hub.release(1_000_000);
        assert_eq!(released.out, [Out::Close(link, Closing::Stopped)], "{case}");
        assert!(matches!(released.events.last(), Some(Event::Stopped(_))));
        // Nobody is asked, let in or judged by what is held no more.
        assert!(hub.is_withdrawn(&source).is_err());
        assert!(hub.known_front(&project).is_err());
        assert!(hub.peers().is_err());
        let released = Hand::new("server 1").enter(hub);
        assert_eq!(released.out, [Out::Close(LINK, Closing::Refused)]);
    }
    Ok(())
}

#[test]
fn a_walk_that_another_one_overtook_still_brings_the_rest() -> Outcome {
    // Node 2 copies the same from both others at once, in small pages, and
    // loses one of them after any number of frames. No news and no refresh
    // tells it to ask the other again.
    let mut finished = false;
    for cut_after in 1..500 {
        let mut net = Net::default();
        for at in 0..3 {
            let small = Options {
                reply_bytes: 700,
                ..options()
            };
            net.add(&format!("server {at}"), small)?;
        }
        let (owner, project) = net.found(&[0, 1, 2])?;
        for number in 0..8_u8 {
            net.write(0, project, &format!("{number}"), &[number; 90])?;
        }
        for (at, peer) in [(0, 1), (1, 0), (2, 0), (2, 1), (0, 2), (1, 2)] {
            net.name(at, peer, About::Everything)?;
        }
        for root in [owner, project] {
            net.local(1, |node| node.want(root, [Part::All]))??;
        }
        let between = net.dial(1, 0)?;
        net.settle()?;
        assert_eq!(net.stored(0)?, net.stored(1)?);
        net.cut(between)?;
        let first = net.dial(2, 0)?;
        net.dial(2, 1)?;
        let mut steps = 0;
        while steps < cut_after {
            let ready = net.ready();
            if ready.is_empty() {
                finished = true;
                break;
            }
            for (link, end) in ready {
                net.step(link, end)?;
                steps += 1;
            }
        }
        net.cut(first)?;
        net.settle()?;
        assert_eq!(net.stored(1)?, net.stored(2)?, "cut after {cut_after}");
        if finished {
            break;
        }
    }
    assert!(finished, "it was still copying");
    Ok(())
}

#[test]
fn a_named_peer_is_no_stranger_from_its_first_byte_on() -> Outcome {
    let (mut net, _) = alone(Options {
        strangers: 1,
        ..options()
    })?;
    let hub = net.hub(0)?;
    let peer = Hand::new("server 1").keys.public();
    hub.name(peer, About::Everything);
    hub.expect(peer, origin(7));
    come_from(hub, 1, Some(origin(50)));
    come_from(hub, 2, Some(origin(7)));
    // It is read before strangers, and takes the place of none.
    assert_eq!(hub.class(LinkId(2)), Class::Named);
    assert_eq!(hub.class(LinkId(1)), Class::Proving);
    assert_eq!(told(&hub.release(0)), []);
    Ok(())
}

#[test]
fn a_peer_that_is_named_while_it_connects_keeps_its_connection() -> Outcome {
    let (mut net, _) = alone(Options {
        strangers: 1,
        ..options()
    })?;
    let hub = net.hub(0)?;
    let peer = Hand::new("server 1").keys.public();
    come_from(hub, 1, Some(origin(7)));
    hub.name(peer, About::Everything);
    hub.expect(peer, origin(7));
    come_from(hub, 2, Some(origin(50)));
    come_from(hub, 3, Some(origin(51)));
    // Only the older one of the two strangers went.
    let released = hub.release(0);
    assert_eq!(released.out, [Out::Close(LinkId(2), Closing::Refused)]);
    Ok(())
}

#[test]
fn news_waits_as_long_as_the_peer_says_and_is_told_again() -> Outcome {
    let (mut net, project) = alone(options())?;
    let hub = net.hub(0)?;
    let hand = Hand::new("server 1");
    hub.name(hand.keys.public(), About::Everything);
    let first = asks(&hand.come(hub));
    answer_all(hub, &hand, first, 1, &Given::Body(Reply::Nothing.encode()));
    let draft = myko_proof_slice::relaxed("b", "title", b"1")?;
    hub.local(|node| node.write_seen(project, draft))??;
    let news = |asked: Vec<(u64, String, Vec<u8>)>| {
        let news = asked.into_iter().filter(|(_, kind, _)| kind == kind::NEWS);
        news.map(|(id, _, _)| id).collect::<Vec<_>>()
    };
    let told = news(asks(&hub.release(1)));
    let [id] = told.as_slice() else {
        return Err(format!("news told {} times", told.len()).into());
    };
    let outcome = Given::Later(500);
    hub.received(
        LINK,
        Channel::First,
        &Frame::Answer { id: *id, outcome }.encode(),
        1,
    );
    assert_eq!(news(asks(&hub.release(1))), [0_u64; 0]);
    hub.tick(500);
    assert_eq!(news(asks(&hub.release(500))), [0_u64; 0]);
    hub.tick(501);
    assert_eq!(news(asks(&hub.release(501))).len(), 1);
    Ok(())
}
