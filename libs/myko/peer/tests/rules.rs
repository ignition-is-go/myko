//! One rule of a hub at a time, against a peer that is played by hand.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::collections::BTreeSet;

use common::{Net, Outcome, TestHub, group, options, pair};
use myko_entry::{Ask, Keypair, Part, PublicKey, Reply, Root, Signer as _, WallTime};
use myko_peer::{
    About, Admit, Binding, Closing, End, Event, Frame, Front, Hello, LinkId, News, Options, Out,
    Outcome as Given, Released, Terms, kind,
};

const LINK: LinkId = LinkId(5000);
const BINDING: Binding = [3; 32];
const RUN: [u8; 16] = [1; 16];

/// A peer under a test's own control, on a link of its own.
struct Hand {
    keys: Keypair,
    link: LinkId,
    binding: Binding,
}

impl Hand {
    fn new(name: &str) -> Self {
        Self {
            keys: Keypair::from_seed(&common::seed(name)),
            link: LINK,
            binding: BINDING,
        }
    }

    fn proof(&self, end: End) -> Hello {
        proof(&self.keys, end, &self.binding, RUN, None)
    }

    /// Dials the hub and proves the key.
    fn enter(&self, hub: &mut TestHub) -> Released {
        hub.attach(self.link, self.binding, None, 0);
        self.give(hub, &Frame::Hello(self.proof(End::Dialer)))
    }

    /// Dials, proves the key and says what this end takes.
    fn come(&self, hub: &mut TestHub) -> Released {
        let mut released = self.enter(hub);
        let more = self.give(hub, &Frame::Terms(terms()));
        released.out.extend(more.out);
        released.events.extend(more.events);
        released
    }

    fn give(&self, hub: &mut TestHub, frame: &Frame) -> Released {
        hub.received(self.link, &frame.encode(), 1);
        let released = hub.release(1);
        for out in &released.out {
            if let Out::Send(link, _) = out {
                hub.sent(*link);
            }
        }
        released
    }

    fn ask(&self, hub: &mut TestHub, id: u64, kind: &str, body: Vec<u8>) -> Option<Given> {
        let kind = kind.to_owned();
        let released = self.give(hub, &Frame::Ask { id, kind, body });
        frames(&released).into_iter().find_map(|frame| match frame {
            Frame::Answer { id: of, outcome } if of == id => Some(outcome),
            _ => None,
        })
    }
}

fn proof(
    keys: &Keypair,
    end: End,
    binding: &Binding,
    run: [u8; 16],
    lost: Option<Binding>,
) -> Hello {
    let key = keys.public();
    Hello {
        key,
        run,
        lost,
        signature: keys.sign(&Hello::signing_bytes(
            end,
            binding,
            &key,
            &run,
            lost.as_ref(),
        )),
    }
}

fn terms() -> Terms {
    Terms {
        frame_bytes: 1 << 20,
        reply_bytes: 1 << 16,
        asks: 8,
        kinds: vec![kind::WALK.to_owned(), kind::NEWS.to_owned()],
    }
}

fn frames(released: &Released) -> Vec<Frame> {
    released
        .out
        .iter()
        .filter_map(|out| match out {
            Out::Send(_, bytes) => Frame::decode(bytes).ok(),
            Out::Close(..) => None,
        })
        .collect()
}

fn closed(released: &Released) -> Vec<Closing> {
    released
        .out
        .iter()
        .filter_map(|out| match out {
            Out::Close(_, why) => Some(*why),
            Out::Send(..) => None,
        })
        .collect()
}

fn asks(released: &Released) -> Vec<(u64, String, Vec<u8>)> {
    frames(released)
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Ask { id, kind, body } => Some((id, kind, body)),
            _ => None,
        })
        .collect()
}

/// One node with a project that holds one note, and nobody connected.
fn alone(options: Options) -> Outcome<(Net, Root)> {
    let mut net = Net::default();
    net.add("server 0", options)?;
    net.add("server 1", common::options())?;
    let (_, project) = net.found(&[0, 1])?;
    net.write(0, project, "a", b"secret")?;
    Ok((net, project))
}

fn walk_of(net: &Net, by: usize, root: Root, from: PublicKey) -> Outcome<Vec<u8>> {
    let node = net.node(by)?;
    let mut walk = node.walk(root, from);
    Ok(node.ask(&mut walk, 4096).ok_or("nothing to ask")?)
}

#[test]
fn a_listener_says_nothing_before_the_dialer_proved_a_key() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    hub.attach(LINK, BINDING, None, 0);
    assert_eq!(hub.release(0).out, []);
    // Another binding, the other end's proof, another key's signature, and
    // an ask with no proof at all.
    let hand = Hand::new("stranger");
    let other = Keypair::from_seed(&[8; 32]);
    let mut stolen = hand.proof(End::Dialer);
    stolen.key = other.public();
    let mut rerun = hand.proof(End::Dialer);
    rerun.run = [2; 16];
    let mut lost = hand.proof(End::Dialer);
    lost.lost = Some([4; 32]);
    let bad = [
        Frame::Hello(proof(&hand.keys, End::Dialer, &[4; 32], RUN, None)),
        Frame::Hello(hand.proof(End::Listener)),
        Frame::Hello(stolen),
        Frame::Hello(rerun),
        Frame::Hello(lost),
        Frame::Terms(terms()),
        Frame::Ask {
            id: 1,
            kind: kind::WALK.into(),
            body: Vec::new(),
        },
        Frame::Unknown("myko/peer/other/1".into()),
    ];
    for frame in bad {
        hub.attach(LINK, BINDING, None, 0);
        let released = hand.give(hub, &frame);
        assert_eq!(
            released.out,
            [Out::Close(LINK, Closing::Refused)],
            "{frame:?}"
        );
        assert!(hub.peers().iter().all(|peer| peer.link.is_none()));
    }
    hub.attach(LINK, BINDING, None, 0);
    hub.received(LINK, b"garbage", 0);
    assert_eq!(hub.release(0).out, [Out::Close(LINK, Closing::Refused)]);
    // The right proof is answered.
    let released = hand.enter(hub);
    assert!(
        matches!(frames(&released).first(), Some(Frame::Hello(hello))
        if hello.is_proof(End::Listener, &BINDING))
    );
    Ok(())
}

#[test]
fn a_dialer_goes_on_only_with_the_key_it_dialed() -> Outcome {
    let (mut net, _) = alone(options())?;
    let wanted = Hand::new("server 1");
    let other = Hand::new("stranger");
    let peer = wanted.keys.public();
    net.hub(0)?.name(peer, About::Everything);
    let hub = net.hub(0)?;
    hub.attach(LINK, BINDING, Some(peer), 0);
    let first = hub.release(0);
    // Its own proof and nothing else.
    assert_eq!(frames(&first).len(), 1);
    let released = other.give(hub, &Frame::Hello(other.proof(End::Listener)));
    assert_eq!(released.out, [Out::Close(LINK, Closing::Refused)]);
    // The dialer's own proof sent back to it proves nothing.
    hub.attach(LINK, BINDING, Some(peer), 0);
    let mine = frames(&hub.release(0)).remove(0);
    let released = other.give(hub, &mine);
    assert_eq!(released.out, [Out::Close(LINK, Closing::Refused)]);
    hub.attach(LINK, BINDING, Some(peer), 0);
    hub.release(0);
    let released = wanted.give(hub, &Frame::Hello(wanted.proof(End::Listener)));
    assert_eq!(closed(&released), []);
    assert!(matches!(released.events.as_slice(), [Event::Opened { .. }]));
    // Nothing is asked before the peer said what it takes.
    assert_eq!(asks(&released), []);
    let released = wanted.give(hub, &Frame::Terms(terms()));
    assert!(!asks(&released).is_empty());
    Ok(())
}

#[test]
fn a_node_does_not_talk_to_itself() -> Outcome {
    let (mut net, _) = alone(options())?;
    let released = Hand::new("server 0").enter(net.hub(0)?);
    assert_eq!(released.out, [Out::Close(LINK, Closing::Refused)]);
    Ok(())
}

#[test]
fn only_those_let_in_learn_even_the_key() -> Outcome {
    let guest = Hand::new("friend");
    let (mut net, _) = alone(Options {
        admit: Admit::Only(BTreeSet::from([guest.keys.public()])),
        ..options()
    })?;
    let hub = net.hub(0)?;
    let released = Hand::new("stranger").enter(hub);
    assert_eq!(released.out, [Out::Close(LINK, Closing::Refused)]);
    assert_eq!(closed(&guest.enter(hub)), []);
    let named = Hand {
        link: LinkId(5001),
        ..Hand::new("named")
    };
    hub.name(named.keys.public(), About::Everything);
    assert_eq!(closed(&named.enter(hub)), []);
    Ok(())
}

#[test]
fn a_peer_with_no_right_learns_of_no_root() -> Outcome {
    let (mut net, project) = alone(options())?;
    let hand = Hand::new("stranger");
    let body = walk_of(&net, 1, project, net.key(0)?)?;
    let hub = net.hub(0)?;
    let released = hand.come(hub);
    assert_eq!(asks(&released), []);
    let first = hand.ask(hub, 1, kind::WALK, body);
    // The same answer as for a root that nobody has.
    let mut name = project.to_string();
    name.truncate(name.len().saturating_sub(4));
    name.push_str("0000");
    let nowhere = Ask::Entries {
        root: Root::parse(&name)?,
        bare: true,
        tips: Vec::new(),
        parts: Vec::new(),
    };
    let other = hand.ask(hub, 2, kind::WALK, nowhere.encode());
    assert_eq!(first, other);
    assert_eq!(first, Some(Given::Body(Reply::Nothing.encode())));
    // News of the root is told to nobody that may not read it.
    net.spy = Some(Vec::new());
    net.write(0, project, "a", b"more")?;
    assert_eq!(net.spy.take().unwrap_or_default().len(), 0);
    Ok(())
}
#[test]
fn a_dialed_stranger_is_asked_nothing_unless_named() -> Outcome {
    let (mut net, project) = alone(options())?;
    let hand = Hand::new("stranger");
    // It says it has something new.
    let news = News::encode_all(&[News {
        root: project,
        front: Some(Front {
            hash: [1; 32],
            whole: true,
        }),
    }]);
    let hub = net.hub(0)?;
    hand.come(hub);
    assert_eq!(
        hand.ask(hub, 1, kind::NEWS, news.clone()),
        Some(Given::Body(Vec::new()))
    );
    assert_eq!(asks(&hub.release(1)), []);
    // Named for another root, it is still not asked about this one.
    hub.name(hand.keys.public(), About::Roots(BTreeSet::new()));
    hand.ask(hub, 2, kind::NEWS, news);
    assert_eq!(asks(&hub.release(1)), []);
    hub.name(hand.keys.public(), About::Roots(BTreeSet::from([project])));
    let asked = asks(&hub.release(1));
    assert_eq!(asked.len(), 1);
    Ok(())
}

#[test]
fn nothing_leaves_when_the_flush_failed() -> Outcome {
    for stores_failing in [false, true] {
        let (mut net, project) = group(3)?;
        net.write(1, project, "a", b"new")?;
        // Everything is delivered up to the reply that carries the entry.
        let mut failed = false;
        for _ in 0..200 {
            let Some((link, end)) = net.ready().first().copied() else {
                break;
            };
            let Some((to, frame)) = net.take(link, end)? else {
                break;
            };
            if to == 0 && !common::given_in(&frame).is_empty() {
                let mut disk = net.seat(0)?.disk.0.borrow_mut();
                disk.left = Some(0);
                disk.stores_failing = stores_failing;
                drop(disk);
                net.hand(link, to, &frame)?;
                let released = net.hub(0)?.release(1);
                assert!(
                    released
                        .out
                        .iter()
                        .all(|out| matches!(out, Out::Close(_, Closing::Stopped)))
                );
                assert_eq!(released.out.len(), 2);
                assert!(matches!(released.events.last(), Some(Event::Stopped(_))));
                failed = true;
                break;
            }
            net.hand(link, to, &frame)?;
            net.release(to)?;
        }
        assert!(failed, "no entry came");
        // It does nothing more, though the disk works again.
        net.seat(0)?.disk.0.borrow_mut().left = None;
        let hub = net.hub(0)?;
        assert!(hub.stopped().is_some());
        assert!(hub.local(|_| ()).is_err());
        assert_eq!(
            Hand::new("server 1").enter(hub).out,
            [Out::Close(LINK, Closing::Stopped)]
        );
        net.start(0)?;
        assert_eq!(net.node(0)?.gaps(&project, &Part::All), []);
    }
    Ok(())
}

#[test]
fn a_write_that_was_not_stored_is_told_to_nobody() -> Outcome {
    let (mut net, project) = pair()?;
    net.seat(0)?.disk.0.borrow_mut().left = Some(0);
    net.spy = Some(Vec::new());
    let draft = myko_proof_slice::relaxed("a", "title", b"1")?;
    let hub = net.hub(0)?;
    assert!(hub.local(|node| node.write_seen(project, draft)).is_err());
    net.release(0)?;
    assert_eq!(net.spy.take().unwrap_or_default().len(), 0);
    assert_eq!(
        net.closings.last().map(|(_, _, why)| *why),
        Some(Closing::Stopped)
    );
    Ok(())
}

#[test]
fn many_messages_are_stored_in_one_flush() -> Outcome {
    let (mut net, project) = alone(options())?;
    for number in 0..100 {
        net.write(0, project, &format!("note {number}"), b"value")?;
    }
    let before = net.seat(1)?.disk.0.borrow().writes;
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    net.dial(0, 1)?;
    net.settle()?;
    assert_eq!(net.stored(0)?, net.stored(1)?);
    let writes = net.seat(1)?.disk.0.borrow().writes.saturating_sub(before);
    assert!(writes < 20, "{writes} flushes for 100 entries");
    Ok(())
}

#[test]
fn limits_hold() -> Outcome {
    let (mut net, _) = alone(Options {
        strangers: 2,
        guests: 1,
        ..options()
    })?;
    let hand = Hand::new("stranger");
    let hub = net.hub(0)?;
    // Too long for a stranger, then for a guest.
    hub.attach(LINK, BINDING, None, 0);
    assert_eq!(hub.longest(LINK), 1024);
    hub.received(LINK, &[0; 1025], 0);
    assert_eq!(closed(&hub.release(0)), [Closing::TooLong]);
    hand.come(hub);
    assert_eq!(hub.longest(LINK), 64 * 1024);
    hub.received(LINK, &vec![0; 64 * 1024 + 1], 0);
    assert_eq!(closed(&hub.release(0)), [Closing::TooLong]);
    // Garbage from a guest.
    hand.come(hub);
    hub.received(LINK, b"garbage", 0);
    assert_eq!(closed(&hub.release(0)), [Closing::Garbage]);
    // A second proof.
    hand.come(hub);
    let released = hand.give(hub, &Frame::Hello(hand.proof(End::Dialer)));
    assert_eq!(closed(&released), [Closing::Garbage]);
    // Only so many that have proved nothing.
    for number in 1..=3 {
        hub.attach(LinkId(number), BINDING, None, 0);
    }
    assert_eq!(hub.release(0).out, [Out::Close(LinkId(3), Closing::Busy)]);
    hub.tick(10_000);
    assert_eq!(
        closed(&hub.release(10_000)),
        [Closing::Silent, Closing::Silent]
    );
    // Only so many that may read nothing.
    hand.come(hub);
    let second = Hand {
        link: LinkId(5001),
        ..Hand::new("another")
    };
    assert_eq!(
        second.enter(hub).out,
        [Out::Close(LinkId(5001), Closing::Busy)]
    );
    // One that is named is no guest.
    let named = Hand {
        link: LinkId(5002),
        ..Hand::new("named")
    };
    hub.name(named.keys.public(), About::Everything);
    assert_eq!(closed(&named.enter(hub)), []);
    assert_eq!(hub.longest(LinkId(5002)), 8 * 1024 * 1024);
    Ok(())
}

#[test]
fn a_peer_that_reads_no_answers_is_cut_off() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hand = Hand::new("stranger");
    let hub = net.hub(0)?;
    hand.come(hub);
    let ask = |id| Frame::Ask {
        id,
        kind: "other".into(),
        body: Vec::new(),
    };
    for id in 0..8 {
        hub.received(LINK, &ask(id).encode(), 1);
    }
    assert_eq!(closed(&hub.release(1)), []);
    hub.received(LINK, &ask(9).encode(), 1);
    assert_eq!(closed(&hub.release(1)), [Closing::TooMany]);
    Ok(())
}

#[test]
fn a_silent_peer_is_cut_off_and_a_limit_of_nothing_is_none() -> Outcome {
    for (answer_ms, expected) in [(30_000, vec![Closing::Silent]), (0, Vec::new())] {
        let (mut net, _) = alone(Options {
            answer_ms,
            hello_ms: 0,
            ..options()
        })?;
        let hand = Hand::new("server 1");
        let hub = net.hub(0)?;
        assert!(!asks(&hand.come(hub)).is_empty());
        hub.attach(LinkId(1), BINDING, None, 0);
        hub.tick(29_000);
        assert_eq!(closed(&hub.release(29_000)), []);
        hub.tick(1_000_000);
        assert_eq!(closed(&hub.release(1_000_000)), expected);
    }
    Ok(())
}

#[test]
fn a_kind_that_is_not_known_is_refused_politely() -> Outcome {
    let (mut net, _) = pair()?;
    let (one, other) = (net.key(0)?, net.key(1)?);
    // The peer did not say that it knows it, so it is not asked.
    assert_eq!(net.hub(0)?.ask(&other, "app/echo/1", vec![1]), None);
    assert!(!net.hub(0)?.tell(&other, "app/echo/1", vec![1]));
    let hand = Hand::new("stranger");
    let hub = net.hub(0)?;
    hand.come(hub);
    assert_eq!(
        hand.ask(hub, 1, "app/echo/1", vec![1]),
        Some(Given::UnknownKind)
    );
    let tell = Frame::Tell {
        kind: "app/other/1".into(),
        body: Vec::new(),
    };
    assert_eq!(hand.give(hub, &tell).out, []);
    assert_eq!(
        hand.give(hub, &Frame::Unknown("myko/peer/new/1".into()))
            .out,
        []
    );
    // Known on both sides, it is answered.
    net.kill(1)?;
    net.start(1)?;
    net.hub(1)?.on(
        "app/echo/1",
        Box::new(|_, peer, body| Ok([body, peer.to_string().as_bytes()].concat())),
    );
    net.dial(0, 1)?;
    net.settle()?;
    let id = net
        .hub(0)?
        .ask(&other, "app/echo/1", vec![7])
        .ok_or("not asked")?;
    assert!(net.hub(0)?.tell(&other, "app/echo/1", vec![7]));
    net.release(0)?;
    net.settle()?;
    let expected = [&[7][..], one.to_string().as_bytes()].concat();
    assert!(net.seat(0)?.events.contains(&Event::Answered {
        peer: other,
        ask: id,
        outcome: Some(Given::Body(expected)),
    }));
    // One that is not answered is said to be lost.
    let id = net
        .hub(0)?
        .ask(&other, "app/echo/1", vec![7])
        .ok_or("not asked")?;
    net.release(0)?;
    net.kill(1)?;
    assert!(net.seat(0)?.events.contains(&Event::Answered {
        peer: other,
        ask: id,
        outcome: None,
    }));
    Ok(())
}

#[test]
fn what_a_handler_writes_is_stored_and_told() -> Outcome {
    let (mut net, project) = pair()?;
    net.kill(1)?;
    net.start(1)?;
    net.hub(1)?.on(
        "app/write/1",
        Box::new(move |node, _, body| {
            let id = String::from_utf8_lossy(body).into_owned();
            let draft = myko_proof_slice::relaxed(&id, "title", b"1")
                .map_err(|error| myko_journal::JournalError(error.to_string()))?;
            node.write_seen(project, draft)
                .map(|entry| entry.header().id().to_string().into_bytes())
                .map_err(|error| myko_journal::JournalError(error.to_string()))
        }),
    );
    net.dial(0, 1)?;
    net.settle()?;
    let other = net.key(1)?;
    net.hub(0)?.ask(&other, "app/write/1", b"made".to_vec());
    net.release(0)?;
    net.settle()?;
    assert_eq!(net.stored(0)?, net.stored(1)?);
    let shown = net.node(0)?.list(project, &Part::All).value;
    assert!(
        shown
            .iter()
            .any(|(_, subject)| *subject == myko_entry::Subject::Entity("made".into()))
    );
    Ok(())
}

#[test]
fn messages_that_want_no_answer_do_not_pile_up() -> Outcome {
    let (mut net, _) = alone(Options {
        tell_bytes: 100,
        ..options()
    })?;
    let hand = Hand::new("stranger");
    let hub = net.hub(0)?;
    hand.enter(hub);
    let mut terms = terms();
    terms.kinds.push("live".into());
    hand.give(hub, &Frame::Terms(terms));
    let peer = hand.keys.public();
    assert!(hub.tell(&peer, "live", vec![0; 90]));
    assert!(!hub.tell(&peer, "live", vec![0; 90]));
    hub.sent(LINK);
    assert!(hub.tell(&peer, "live", vec![0; 90]));
    Ok(())
}

#[test]
fn two_nodes_that_dial_each_other_keep_one_connection() -> Outcome {
    let mut net = Net::default();
    for name in ["server 0", "server 1"] {
        net.add(name, options())?;
    }
    let (_, project) = net.found(&[0, 1])?;
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    // Whatever the order, both ends keep the same one.
    let one = net.dial(0, 1)?;
    let two = net.dial(1, 0)?;
    net.settle()?;
    assert_eq!(net.wires.len(), 1);
    let smaller = if net.key(0)? < net.key(1)? { one } else { two };
    assert!(net.wires.contains_key(&smaller));
    net.write(0, project, "a", b"1")?;
    net.settle()?;
    assert_eq!(net.stored(0)?, net.stored(1)?);
    Ok(())
}

#[test]
fn a_peer_that_came_back_takes_the_place_of_its_old_connection() -> Outcome {
    let (mut net, _) = alone(options())?;
    let peer = Hand::new("server 1").keys;
    let hub = net.hub(0)?;
    let hand = |number: u64| Hand {
        keys: Keypair::from_seed(&common::seed("server 1")),
        link: LinkId(number),
        binding: [u8::try_from(number).unwrap_or(0); 32],
    };
    hub.name(peer.public(), About::Everything);
    // The same end dialed again.
    hand(1).come(hub);
    let released = hand(2).come(hub);
    assert!(
        released
            .out
            .contains(&Out::Close(LinkId(1), Closing::Replaced))
    );
    // This node dials while the other's connection 2 is still open here. The
    // peer is another run, so 2 is gone there.
    let dial = |hub: &mut TestHub, number: u64, run, lost| {
        let hand = hand(number);
        hub.attach(hand.link, hand.binding, Some(peer.public()), 0);
        let hello = proof(&peer, End::Listener, &hand.binding, run, lost);
        hand.give(hub, &Frame::Hello(hello))
    };
    let released = dial(hub, 3, [2; 16], None);
    assert!(
        released
            .out
            .contains(&Out::Close(LinkId(2), Closing::Replaced))
    );
    // The same run, which lost 3. It dials back.
    let back = hand(4);
    hub.attach(back.link, back.binding, None, 0);
    let hello = proof(&peer, End::Dialer, &back.binding, [2; 16], Some([3; 32]));
    let released = back.give(hub, &Frame::Hello(hello));
    assert!(
        released
            .out
            .contains(&Out::Close(LinkId(3), Closing::Replaced))
    );
    Ok(())
}

#[test]
fn a_lost_connection_is_named_to_the_peer() -> Outcome {
    let (mut net, _) = pair()?;
    let link = *net.wires.keys().next().ok_or("no connection")?;
    net.cut(link)?;
    net.spy = Some(Vec::new());
    net.dial(0, 1)?;
    let sent = net.spy.take().unwrap_or_default();
    let (_, first) = sent.first().ok_or("nothing was sent")?;
    let Frame::Hello(hello) = Frame::decode(first)? else {
        return Err("the first frame is the proof".into());
    };
    assert!(hello.lost.is_some());
    Ok(())
}

#[test]
fn when_a_peer_was_last_seen_outlives_the_process() -> Outcome {
    let (mut net, _) = pair()?;
    let other = net.key(1)?;
    let at = |net: &Net| -> Outcome<Option<WallTime>> {
        Ok(net.node(0)?.last_seen().get(&other).copied())
    };
    assert_eq!(at(&net)?, Some(WallTime(1000)));
    // While it is connected.
    net.pass(60_000)?;
    assert_eq!(at(&net)?, Some(WallTime(61_000)));
    // When it goes.
    net.pass(5000)?;
    net.kill(1)?;
    assert_eq!(at(&net)?, Some(WallTime(66_000)));
    net.pass(500_000)?;
    net.kill(0)?;
    net.start(0)?;
    assert_eq!(at(&net)?, Some(WallTime(66_000)));
    let peers = net.hub(0)?.peers();
    assert!(
        peers
            .iter()
            .any(|peer| peer.key == other && peer.last_seen == Some(WallTime(66_000)))
    );
    Ok(())
}

#[test]
fn a_guest_leaves_no_trace_on_the_disk() -> Outcome {
    let (mut net, _) = alone(options())?;
    let hub = net.hub(0)?;
    let before = hub.node().last_seen().clone();
    Hand::new("stranger").come(hub);
    hub.tick(100_000);
    hub.release(100_000);
    hub.closed(LINK, 100_001);
    hub.release(100_001);
    assert_eq!(*hub.node().last_seen(), before);
    assert_eq!(hub.peers(), []);
    Ok(())
}

#[test]
fn lies_in_news_cost_little_and_change_nothing() -> Outcome {
    let (mut net, project) = alone(options())?;
    let hand = Hand::new("server 1");
    let before = net.stored(0)?;
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    // Walks bring nothing, whatever the peer says is new.
    let mut walks = 0_u32;
    let mut now = 1;
    let mut pending = asks(&hand.come(hub));
    for number in 0..200_u64 {
        while let Some((id, kind, body)) = pending.pop() {
            let outcome = if kind == kind::NEWS {
                Given::Body(Vec::new())
            } else {
                walks = walks.saturating_add(1);
                assert!(Ask::decode(&body).is_ok());
                Given::Body(Reply::Nothing.encode())
            };
            hub.received(LINK, &Frame::Answer { id, outcome }.encode(), now);
            let released = hub.release(now);
            for _ in &released.out {
                hub.sent(LINK);
            }
            pending.extend(asks(&released));
        }
        let news = News::encode_all(&[News {
            root: project,
            front: Some(Front {
                hash: [u8::try_from(number % 256)?; 32],
                whole: true,
            }),
        }]);
        let frame = Frame::Ask {
            id: number,
            kind: kind::NEWS.into(),
            body: news,
        };
        now = now.saturating_add(1);
        hub.received(LINK, &frame.encode(), now);
        let released = hub.release(now);
        for _ in &released.out {
            hub.sent(LINK);
        }
        pending.extend(asks(&released));
        assert_eq!(closed(&released), []);
    }
    assert!(walks < 40, "{walks} walks in {now} ms");
    assert_eq!(net.stored(0)?, before);
    Ok(())
}

#[test]
fn an_entry_too_long_for_the_peer_is_reported() -> Outcome {
    let (mut net, project) = alone(options())?;
    net.seat(1)?.options.frame_bytes = 2000;
    net.kill(1)?;
    net.start(1)?;
    net.write(0, project, "long", &[7; 4000])?;
    net.name(0, 1, About::Everything)?;
    net.name(1, 0, About::Everything)?;
    net.dial(1, 0)?;
    net.settle()?;
    assert!(net.seat(1)?.events.iter().any(|event| matches!(event,
        Event::Stuck { bytes, limit: 2000, .. } if *bytes > 4000)));
    // The connection lives, and other roots go on.
    assert_eq!(net.wires.len(), 1);
    Ok(())
}

#[test]
fn a_refresh_finds_what_no_news_told_of() -> Outcome {
    let (mut net, project) = pair()?;
    net.seat(1)?.options.refresh_ms = 5000;
    net.kill(1)?;
    net.start(1)?;
    net.dial(0, 1)?;
    net.settle()?;
    net.write(0, project, "a", b"1")?;
    // The news is dropped and answered as if it had come.
    let (link, end) = *net.ready().first().ok_or("no news")?;
    net.take(link, end)?;
    net.settle()?;
    assert_ne!(net.stored(0)?, net.stored(1)?);
    net.pass(5000)?;
    net.settle()?;
    assert_eq!(net.stored(0)?, net.stored(1)?);
    Ok(())
}

#[test]
fn a_node_that_is_given_a_grant_later_is_told_then() -> Outcome {
    let (mut net, project) = alone(options())?;
    let guest = net.add("guest", options())?;
    net.name(guest, 0, About::Everything)?;
    net.local(guest, |node| {
        node.want(project, [Part::Of(myko_entry::Scope::Root)])
    })??;
    net.dial(guest, 0)?;
    net.settle()?;
    assert_eq!(
        net.node(guest)?
            .list(project, &Part::Of(myko_entry::Scope::Root))
            .value,
        []
    );
    let holder = myko_entry::NodeId::of_first_key(&net.key(guest)?);
    net.local(0, |node| {
        node.state(
            project,
            myko_entry::Statement::Grant(myko_entry::Grant {
                holder: myko_entry::Holder::Node(holder),
                access: myko_entry::Access::Read,
                scope: myko_entry::Scope::Root,
                not_before: None,
                not_after: None,
            }),
        )
    })??;
    net.settle()?;
    assert_eq!(
        net.node(guest)?
            .list(project, &Part::Of(myko_entry::Scope::Root))
            .value
            .len(),
        1
    );
    // Its frames may be longer now, and it was told.
    let link = *net.wires.keys().next().ok_or("no connection")?;
    assert_eq!(net.hub(0)?.longest(link), 8 * 1024 * 1024);
    Ok(())
}
