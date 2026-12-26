//! What the end of a walk does to the connection and the peer, and what a
//! peer gets that may read less from now on.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::collections::BTreeMap;

use common::{
    Net, Outcome, TestHub, given_in, group,
    hand::{Hand, LINK, alone, asks, closed, terms, told},
    options,
};
use myko_entry::{
    Access, Ask, EntryId, Grant, Holder, NodeId, Part, PublicKey, Removal, Removed, Reply, Root,
    Scope, Signer as _, Statement, Subject,
};
use myko_journal::Journal as _;
use myko_node::Fault;
use myko_peer::{
    About, Channel, Closing, Event, Frame, Options, Out, Outcome as Given, Released, kind,
};
use myko_proof_slice::note;

/// Answers every ask of a hub until it asks no more, a walk of a root with
/// what `reply` gives. Counts the asks of each root.
fn answer_walks(
    hub: &mut TestHub,
    hand: &Hand,
    first: &Released,
    reply: impl Fn(Root) -> Vec<u8>,
) -> Outcome<BTreeMap<Root, u32>> {
    let mut count = BTreeMap::new();
    let mut open = asks(first);
    while let Some((id, kind, body)) = open.pop() {
        let body = if kind == kind::WALK {
            let root = *Ask::decode(&body)?.root();
            let count: &mut u32 = count.entry(root).or_default();
            *count = count.saturating_add(1);
            reply(root)
        } else {
            Vec::new()
        };
        let outcome = Given::Body(body);
        let released = hand.give(hub, &Frame::Answer { id, outcome });
        assert_eq!(closed(&released), []);
        open.extend(asks(&released));
    }
    Ok(count)
}

fn news(hub: &mut TestHub, hand: &Hand, id: u64, root: Root) -> Released {
    let news = myko_peer::News { root, front: None };
    let ask = Frame::Ask {
        id,
        kind: kind::NEWS.into(),
        body: myko_peer::News::encode_all(&[news]),
    };
    hand.give(hub, &ask)
}

fn faults_of(hub: &TestHub, peer: &PublicKey) -> Outcome<BTreeMap<Root, Fault>> {
    let all = hub.peers()?;
    let one = all.into_iter().find(|one| one.key == *peer);
    Ok(one.ok_or("no such peer")?.faults)
}

#[test]
fn a_source_that_does_not_answer_as_a_node_is_named_and_not_asked_again() -> Outcome {
    let (mut net, project) = alone(options())?;
    let hub = net.hub(0)?;
    let liar = Hand::new("server 1");
    let peer = liar.keys.public();
    hub.name(peer, About::Everything);
    let lie = |root| {
        if root == project {
            b"garbage".to_vec()
        } else {
            Reply::Nothing.encode()
        }
    };
    let first = liar.come(hub);
    let count = answer_walks(hub, &liar, &first, lie)?;
    assert_eq!(count.get(&project), Some(&1));
    assert_eq!(count.len(), 2, "the other root is asked about as well");
    let named = BTreeMap::from([(project, Fault::NoAnswer)]);
    assert_eq!(faults_of(hub, &peer)?, named);
    // Nothing has it asked again: no news, no change here, no time.
    let mut again = Released::default();
    for id in 0..20 {
        let released = news(hub, &liar, id, project);
        again.out.extend(released.out);
    }
    hub.local(|node| node.want(project, [Part::All]))??;
    hub.tick(1_000_000);
    again.out.extend(hub.release(1_000_000).out);
    let count = answer_walks(hub, &liar, &again, lie)?;
    assert_eq!(count.get(&project), None);
    // The other root is walked on, and the peer is answered as before.
    let other = count.keys().next().copied().ok_or("no other root")?;
    let released = news(hub, &liar, 50, other);
    assert_eq!(answer_walks(hub, &liar, &released, lie)?.len(), 1);
    // On a new connection it is asked once more. The name stays while it says
    // nothing of the root, and goes when it answers a walk to its end.
    hub.closed(LINK, 1_000_001);
    assert_eq!(faults_of(hub, &peer)?, named);
    let empty = Reply::Entries {
        entries: Vec::new(),
        walked: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    for (reply, left) in [(Reply::Nothing, named), (empty, BTreeMap::new())] {
        let first = liar.come(hub);
        let count = answer_walks(hub, &liar, &first, |_| reply.encode())?;
        assert!(count.contains_key(&project));
        assert_eq!(faults_of(hub, &peer)?, left);
        hub.closed(LINK, 1_000_001);
    }
    Ok(())
}

#[test]
fn a_source_that_only_costs_is_given_up_after_as_much_as_the_options_say() -> Outcome {
    let settings = Options {
        walk_idle: 5,
        again_first_ms: 0,
        lull_after: 0,
        ..options()
    };
    let (mut net, project) = alone(settings)?;
    let hub = net.hub(0)?;
    let liar = Hand::new("server 1");
    hub.name(liar.keys.public(), About::Everything);
    // It says each time that there is more, and gives nothing.
    let empty = Reply::Entries {
        entries: Vec::new(),
        walked: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    let first = liar.come(hub);
    let count = answer_walks(hub, &liar, &first, |_| empty.encode())?;
    assert!(
        count.get(&project).is_some_and(|count| *count < 20),
        "{count:?}"
    );
    Ok(())
}

/// A node that lost its disk comes back with the same key. It has less than
/// it told of before, and that is no fault.
#[test]
fn a_peer_that_lost_data_in_a_crash_comes_back() -> Outcome {
    let (mut net, project) = group(3)?;
    for number in 0..30_u8 {
        net.write(1, project, &format!("n{number}"), &[number])?;
    }
    net.settle()?;
    let old = net.seat(1)?.disk.0.borrow().journal.clone();
    net.write(1, project, "late", b"1")?;
    net.settle()?;
    let all = net.stored(0)?;
    for lost in [old, myko_journal::MemoryJournal::default()] {
        net.kill(1)?;
        net.seat(1)?.disk.0.borrow_mut().journal = lost;
        net.start(1)?;
        let owner = net.node(0)?.roots()?;
        for root in owner {
            net.local(1, |node| node.want(root, [Part::All]))??;
        }
        net.dial(1, 0)?;
        net.settle()?;
        assert_eq!(net.stored(1)?, all);
        assert_eq!(net.closings, []);
        let peers = net.hub(0)?.peers()?;
        assert!(peers.iter().all(|peer| peer.faults.is_empty()));
        assert!(
            net.seat(0)?
                .events
                .iter()
                .all(|event| !matches!(event, Event::AtFault { .. }))
        );
    }
    // What another one writes now goes through it as before.
    net.write(0, project, "after", b"1")?;
    net.settle()?;
    assert_eq!(net.stored(1)?, net.stored(0)?);
    Ok(())
}

/// A walk that goes on where a cut one was goes only past the rest. What the
/// source got before that place meanwhile is asked for by one more walk, though
/// no news of it comes.
#[test]
fn what_a_source_got_while_a_walk_was_cut_is_not_missed() -> Outcome {
    const WRITERS: usize = 24;
    for cut in (1..).step_by(2) {
        let mut net = Net::default();
        let source = net.add("source", options())?;
        let writers: Vec<_> = (0..WRITERS)
            .map(|number| net.add(&format!("writer {number}"), options()))
            .collect::<Outcome<_>>()?;
        let small = Options {
            reply_bytes: 900,
            ..options()
        };
        let asker = net.add("asker", small)?;
        let all: Vec<_> = (0..=asker).collect();
        let (_, project) = net.found(&all)?;
        for other in all.into_iter().skip(1) {
            net.name(source, other, About::Everything)?;
            net.name(other, source, About::Everything)?;
        }
        for writer in &writers {
            net.dial(*writer, source)?;
        }
        net.settle()?;
        for writer in &writers {
            net.write(*writer, project, &format!("of {writer}"), b"1")?;
        }
        net.settle()?;
        let ready = |net: &Net, own| net.ready().into_iter().find(|(link, _)| *link == own);
        // One that was never cut goes past all of it once. The second cut is
        // in the pass over all that follows the rest.
        let mut is_over = false;
        for most in [18, cut] {
            let own = net.dial(asker, source)?;
            let mut steps = 0;
            while steps < most
                && let Some((link, end)) = ready(&net, own)
            {
                net.step(link, end)?;
                steps += 1;
            }
            is_over = steps < most;
            net.cut(own)?;
        }
        for writer in &writers {
            net.write(*writer, project, "late", b"1")?;
        }
        net.settle()?;
        let own = net.dial(asker, source)?;
        while let Some((link, end)) = ready(&net, own) {
            let Some((to, frame)) = net.take(link, end)? else {
                continue;
            };
            let is_news = matches!(
                Frame::decode(&frame.1),
                Ok(Frame::Ask { kind, .. }) if kind == kind::NEWS
            );
            if !is_news || to != asker {
                net.hand(link, to, &frame)?;
                net.release(to)?;
            }
        }
        let is_same = net.stored(asker)? == net.stored(source)?;
        assert!(is_same, "cut after {cut} frames");
        if is_over {
            assert!(cut > 40, "{cut}");
            println!("{cut} frames");
            break;
        }
    }
    Ok(())
}

/// A source gave an entry without the one before it, and never gives either
/// again. Asking it once more gets this node nowhere, so nothing begins the
/// next walk but news or time.
#[test]
fn a_walk_that_was_broken_off_and_brought_nothing_is_not_begun_again() -> Outcome {
    let (mut net, project) = group(2)?;
    let links: Vec<_> = net.wires.keys().copied().collect();
    for link in links {
        net.cut(link)?;
    }
    net.write(1, project, "a", b"1")?;
    let second = net.write(1, project, "a", b"2")?;
    let record = net.seat(1)?.disk.0.borrow().journal.entry(&second)?;
    let second = record.ok_or("not stored")?.delivery().encode();
    let hub = net.hub(0)?;
    let liar = Hand::new("server 1");
    hub.name(liar.keys.public(), About::Everything);
    let mut open = asks(&liar.come(hub));
    let (mut given, mut walks) = (Some(second), 0);
    while let Some((id, kind, body)) = open.pop() {
        let body = if kind == kind::WALK {
            match Ask::decode(&body)? {
                Ask::Entries { after, root, .. } if root == project => {
                    walks += u32::from(after.is_none());
                    let entries: Vec<_> = given.take().into_iter().collect();
                    Reply::Entries {
                        more: !entries.is_empty(),
                        entries,
                        walked: Vec::new(),
                        heads: Vec::new(),
                    }
                }
                Ask::Entries { .. } => Reply::Nothing,
                Ask::Named { .. } => Reply::Named {
                    entries: Vec::new(),
                    by: Vec::new(),
                    outside: Vec::new(),
                    labels: Vec::new(),
                    done: u64::MAX,
                },
            }
            .encode()
        } else {
            Vec::new()
        };
        let outcome = Given::Body(body);
        open.extend(asks(&liar.give(hub, &Frame::Answer { id, outcome })));
    }
    assert_eq!(walks, 1);
    Ok(())
}

// Rights that end in part.

fn one(id: &str) -> Scope {
    Scope::Subject {
        ty: note(),
        subject: Subject::Entity(id.into()),
    }
}

fn state(net: &mut Net, root: Root, statement: Statement) -> Outcome<EntryId> {
    let entry = net.hub(0)?.local(|node| node.state(root, statement))??;
    Ok(entry.header().id())
}

/// A peer that may read two notes asked for them, and may read one of them
/// from now on. The driver takes a part of an answer at a time.
fn part_removed() -> Outcome<Vec<Released>> {
    let (mut net, project) = alone(Options {
        ahead_bytes: 1,
        ..options()
    })?;
    let hand = Hand::new("reader");
    let peer = hand.keys.public();
    let mut grants = Vec::new();
    for id in ["a", "b"] {
        let grant = Grant {
            holder: Holder::Node(NodeId::of_first_key(&peer)),
            access: Access::Read,
            scope: one(id),
            not_before: None,
            not_after: None,
        };
        grants.push(state(&mut net, project, Statement::Grant(grant))?);
    }
    net.write(0, project, "b", b"secret")?;
    let reader = net.add("reader", options())?;
    let wants = [Part::Of(one("a")), Part::Of(one("b"))];
    net.local(reader, |node| node.want(project, wants))??;
    let from = net.key(0)?;
    let ask = common::hand::walk_of(&net, reader, project, from)?;
    let hub = net.hub(0)?;
    hand.enter(hub);
    let mut terms = terms();
    terms.kinds.clear();
    hand.give(hub, &Frame::Terms(terms));
    let mut given = Vec::new();
    for id in 0..2 {
        let ask = Frame::Ask {
            id,
            kind: kind::WALK.into(),
            body: ask.clone(),
        };
        hub.received(LINK, Channel::Walk, &ask.encode(), 1);
        given.push(hub.release(1));
    }
    let grant = *grants.last().ok_or("no grant")?;
    let removal = Removal::new(Removed::Statement(grant), Vec::new()).ok_or("no removal")?;
    state(&mut net, project, Statement::Removal(removal))?;
    let hub = net.hub(0)?;
    given.push(hub.release(1));
    Ok(given)
}

#[test]
fn an_answer_that_waits_is_not_sent_when_a_part_was_withdrawn() -> Outcome {
    // The first answer is with the driver, and the second waits here. So the
    // connection ends, which drops both.
    let given = part_removed()?;
    let [first, second, after] = given.as_slice() else {
        return Err("three".into());
    };
    let sends = |released: &Released| {
        let is_send = |out: &&Out| matches!(out, Out::Send(..));
        released.out.iter().any(|out| is_send(&out))
    };
    assert_eq!([first, second, after].map(sends), [true, false, false]);
    assert_eq!(closed(after), [Closing::Withdrawn]);
    assert_eq!(told(after), [Closing::Refused]);
    Ok(())
}

#[test]
fn an_answer_that_waits_is_asked_for_again_when_a_part_was_withdrawn() -> Outcome {
    asked_again(0)
}

/// The same with a reply that has more behind it, which the source gives
/// without being asked.
#[test]
fn a_run_that_waits_is_asked_for_again_when_a_part_was_withdrawn() -> Outcome {
    asked_again(30)
}

/// Withdraws a part while a reply with it waits. So many entries follow it.
fn asked_again(more: u8) -> Outcome {
    let (mut net, project) = alone(Options {
        reply_bytes: 6000,
        ahead_bytes: 1000,
        channels: [("fill".to_owned(), Channel::Walk)].into(),
        ..options()
    })?;
    let guest = net.add("guest", options())?;
    let key = net.key(guest)?;
    let mut grants = Vec::new();
    for id in ["a", "b"] {
        let grant = Grant {
            holder: Holder::Node(NodeId::of_first_key(&key)),
            access: Access::Read,
            scope: one(id),
            not_before: None,
            not_after: None,
        };
        grants.push(state(&mut net, project, Statement::Grant(grant))?);
    }
    let shown = net.write(0, project, "a", b"open")?;
    let secret = net.write(0, project, "b", b"secret")?;
    let mut last = shown;
    for number in 0..more {
        last = net.write(0, project, "a", &[number; 500])?;
    }
    let fill = |_: &mut _, _: &_, _: &[u8]| Ok(vec![0; 900]);
    net.hub(0)?
        .on("fill", myko_peer::Limit::NONE, Box::new(fill));
    let parts = [Part::Of(one("a")), Part::Of(one("b"))];
    net.local(guest, |node| node.want(project, parts))??;
    net.name(guest, 0, About::Everything)?;
    let link = net.dial(guest, 0)?;
    // The driver has something else for the channel, which it does not take.
    for _ in 0..4 {
        for end in 0..2 {
            while let Some((to, frame)) = net.take_of(link, end, Channel::First)? {
                net.hand(link, to, &frame)?;
                net.release(to)?;
            }
        }
    }
    let server = net.key(0)?;
    for _ in 0..2 {
        let fill = net.hub(guest)?.ask(&server, "fill", Vec::new());
        fill.ok_or("no ask")?;
    }
    net.release(guest)?;
    while let Some((to, frame)) = net.take_of(link, 1, Channel::Live)? {
        net.hand(link, to, &frame)?;
    }
    net.release(0)?;
    net.spy = Some(Vec::new());
    while let Some((to, frame)) = net.take_of(link, 1, Channel::Walk)? {
        net.hand(link, to, &frame)?;
    }
    net.release(0)?;
    let grant = *grants.last().ok_or("no grant")?;
    let removal = Removal::new(Removed::Statement(grant), Vec::new()).ok_or("no removal")?;
    state(&mut net, project, Statement::Removal(removal))?;
    net.release(0)?;
    for _ in 0..5 {
        net.settle()?;
        net.pass(100)?;
    }
    let sent = net.spy.take().unwrap_or_default();
    assert!(
        sent.iter()
            .all(|(_, bytes)| !given_in(bytes).contains(&secret))
    );
    // What was asked for before ends there, with the word to ask again.
    let answers = sent.iter().filter(|(at, _)| *at == 0);
    let mut answers = answers.filter_map(|(_, bytes)| match Frame::decode(bytes) {
        Ok(Frame::Answer { id, outcome }) => Some((id, outcome)),
        _ => None,
    });
    let later = answers.find(|(_, outcome)| matches!(outcome, Given::Later(_)));
    let (withdrawn, _) = later.ok_or("nothing was withdrawn")?;
    assert!(answers.all(|(id, _)| id != withdrawn));
    assert_eq!(net.closings, []);
    let holds = |net: &Net, id| net.stored(guest).map(|all| all.contains(&(id, true)));
    assert!(holds(&net, shown)?, "what it may read came all the same");
    assert!(holds(&net, last)?, "and all that followed");
    assert!(!holds(&net, secret)?);
    Ok(())
}
