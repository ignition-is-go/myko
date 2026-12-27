//! Which guest makes room for a newcomer.

#![allow(clippy::panic_in_result_fn)]

mod common;

use common::{
    Outcome, TestHub,
    hand::{Hand, alone, closed, told},
    options,
};
use myko_entry::Signer as _;
use myko_peer::{
    About, Channel, Closing, End, Event, Frame, Limit, LinkId, Options, Origin, Outcome as Given,
    Released,
};

/// Has a guest of its own key come from an endpoint. Gives the connections
/// that are closed by that.
fn come(hub: &mut TestHub, number: u64, from: Option<u8>, now: u64) -> (Vec<u64>, Hand) {
    let mut hand = Hand::new(&format!("guest {number}"));
    (hand.link, hand.binding) = (LinkId(number), [u8::try_from(number).unwrap_or(0); 32]);
    let origin = from.map(|from| Origin([from; 32]));
    hub.attach(hand.link, hand.binding, origin, None, now);
    let released = hand.give_at(hub, &Frame::Hello(hand.proof(End::Dialer)), now);
    (gone(&released), hand)
}

fn gone(released: &Released) -> Vec<u64> {
    let gone = released.events.iter().filter_map(|event| match event {
        Event::Closed { link, .. } => Some(link.0),
        _ => None,
    });
    gone.collect()
}

fn settings(guests: usize, guests_each: usize) -> Options {
    Options {
        guests,
        guests_each,
        ..options()
    }
}

fn ask(id: u64) -> Frame {
    Frame::Ask {
        id,
        kind: "echo".into(),
        body: vec![1],
    }
}

#[test]
fn a_newcomer_takes_the_place_of_the_guest_that_was_of_no_use_for_longest() -> Outcome {
    let (mut net, _) = alone(settings(3, 0))?;
    let hub = net.hub(0)?;
    hub.on(
        "echo",
        Limit::NONE,
        Box::new(|_, _, body| Ok(body.to_vec())),
    );
    let (_, first) = come(hub, 1, None, 1);
    for number in 2..=3 {
        assert_eq!(come(hub, number, None, number).0, [0_u64; 0]);
    }
    // The first is answered something, so the second is the idle one now.
    first.give_at(hub, &ask(0), 10);
    let (out, _) = come(hub, 4, None, 11);
    assert_eq!(out, [2]);
    assert_eq!(come(hub, 5, None, 12).0, [3]);
    assert_eq!(come(hub, 6, None, 13).0, [1]);
    Ok(())
}

#[test]
fn a_guest_that_is_being_answered_keeps_its_place() -> Outcome {
    let (mut net, _) = alone(settings(2, 0))?;
    let hub = net.hub(0)?;
    hub.on(
        "echo",
        Limit::NONE,
        Box::new(|_, _, body| Ok(body.to_vec())),
    );
    for number in 1..=2 {
        let (_, hand) = come(hub, number, None, number);
        // The driver did not take the answer yet.
        hub.received(hand.link, Channel::First, &ask(0).encode(), 3);
        hub.release(3);
    }
    let (out, late) = come(hub, 3, None, 4);
    assert_eq!(out, [late.link.0]);
    hub.sent(LinkId(2), Channel::Live);
    assert_eq!(come(hub, 4, None, 5).0, [2]);
    Ok(())
}

#[test]
fn one_endpoint_takes_only_its_share_of_the_places() -> Outcome {
    let (mut net, _) = alone(settings(5, 2))?;
    let hub = net.hub(0)?;
    // The oldest of all is from elsewhere, and keeps its place.
    assert_eq!(come(hub, 1, Some(2), 1).0, [0_u64; 0]);
    assert_eq!(come(hub, 2, Some(1), 2).0, [0_u64; 0]);
    let (out, second) = come(hub, 3, Some(1), 3);
    assert_eq!(out, [0_u64; 0]);
    assert_eq!(come(hub, 4, Some(1), 4).0, [2]);
    // Whoever is named takes no place of a guest.
    hub.name(second.keys.public(), About::Everything);
    assert_eq!(come(hub, 5, Some(1), 5).0, [0_u64; 0]);
    // Of a driver that proves no origin nothing can be said.
    for number in 6..=7 {
        assert_eq!(come(hub, number, None, number).0, [0_u64; 0]);
    }
    assert_eq!(come(hub, 8, Some(3), 8).0, [1]);
    // Nothing is no limit.
    let (mut net, _) = alone(settings(0, 0))?;
    let hub = net.hub(0)?;
    for number in 1..=200 {
        assert_eq!(come(hub, number, Some(1), 1).0, [0_u64; 0]);
    }
    Ok(())
}

#[test]
fn a_guest_that_makes_room_is_told_that_the_node_is_busy() -> Outcome {
    let (mut net, _) = alone(settings(1, 0))?;
    let hub = net.hub(0)?;
    come(hub, 1, None, 1);
    let hand = Hand::new("another");
    let released = hand.enter(hub);
    assert_eq!(
        (told(&released), closed(&released)),
        (vec![Closing::Busy], vec![Closing::Busy])
    );
    assert_eq!(
        hand.ask(hub, 0, "echo", Vec::new()),
        Some(Given::UnknownKind)
    );
    Ok(())
}
