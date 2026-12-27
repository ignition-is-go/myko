//! A long ask is worked on in turns of its connection. What else there is gets
//! its turn in between, and may change what the answer is.

#![allow(clippy::panic_in_result_fn)]

mod common;

use std::collections::BTreeMap;

use common::{
    Net, Outcome,
    hand::{Hand, LINK, alone, asks, closed, frames, walk_of},
    options,
};
use myko_entry::{
    Access, Ask, Delivery, Entry, EntryId, Grant, Holder, NodeId, Part, Removal, Removed, Reply,
    Root, Scope, Signer as _, Statement, Subject, Unverified,
};
use myko_journal::JournalError;
use myko_peer::{
    About, Channel, Closing, Frame, Handler, Limit, LinkId, Options, Outcome as Given, Released,
    Turns, kind,
};
use myko_proof_slice::{note, relaxed};

const MANY: usize = 1_000;
const WORK: usize = 50;

fn few() -> Options {
    Options {
        serve_work: WORK,
        ..options()
    }
}

/// A node with some notes, a peer that may read them and an ask of that peer
/// that names many parts.
fn source(options: Options) -> Outcome<(Net, Root, Hand, Vec<u8>)> {
    let (mut net, project) = alone(options)?;
    for at in 0..20 {
        net.write(0, project, &format!("note {at}"), &[7; 100])?;
    }
    let from = net.key(0)?;
    let ask = long(&walk_of(&net, 1, project, from)?)?;
    let hand = Hand::new("server 1");
    hand.come(net.hub(0)?);
    Ok((net, project, hand, ask))
}

fn long(ask: &[u8]) -> Outcome<Vec<u8>> {
    let mut ask = Ask::decode(ask)?;
    let Ask::Entries { parts, .. } = &mut ask else {
        return Err("another ask".into());
    };
    let one = |at| Part::subject(&note(), &Subject::Entity(format!("note {at}").into()));
    *parts = (0..MANY).map(one).collect();
    Ok(ask.encode())
}

fn asking(id: u64, kind: &str, body: &[u8]) -> Frame {
    Frame::Ask {
        id,
        kind: kind.into(),
        body: body.to_vec(),
    }
}

fn answers(released: &Released) -> Vec<(u64, Given)> {
    let answers = frames(released)
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Answer { id, outcome } => Some((id, outcome)),
            _ => None,
        });
    answers.collect()
}

fn reply_of(given: &Given) -> Outcome<Reply> {
    match given {
        Given::Body(body) | Given::Run { reply: body, .. } => Ok(Reply::decode(body)?),
        other => Err(format!("no reply: {other:?}").into()),
    }
}

/// Gives turns until something is answered. Answers how many that took.
fn finish(net: &mut Net) -> Outcome<(usize, Vec<(u64, Given)>)> {
    let hub = net.hub(0)?;
    let mut turns = 0_usize;
    while hub.goes_on(LINK) {
        hub.go_on_with(LINK, 1);
        turns = turns.saturating_add(1);
        let given = answers(&hub.release(1));
        if !given.is_empty() {
            return Ok((turns, given));
        }
        if turns > 100_000 {
            return Err("it does not end".into());
        }
    }
    Ok((turns, Vec::new()))
}

/// Three turns of an ask that takes many more.
fn begin(net: &mut Net, hand: &Hand, ask: &Frame) -> Outcome {
    let hub = net.hub(0)?;
    let first = hand.give(hub, ask);
    assert_eq!((answers(&first), closed(&first)), (Vec::new(), Vec::new()));
    for _ in 0..3 {
        assert!(hub.goes_on(LINK));
        hub.go_on_with(LINK, 1);
        assert_eq!(answers(&hub.release(1)), []);
    }
    Ok(())
}

#[test]
fn an_ask_takes_as_many_turns_as_the_setting_says() -> Outcome {
    let mut turns = Vec::new();
    for work in [WORK, WORK * 10, 0] {
        let options = Options {
            serve_work: work,
            ..options()
        };
        let (mut net, _, hand, ask) = source(options)?;
        let first = answers(&hand.give(net.hub(0)?, &asking(1, kind::WALK, &ask)));
        turns.push(if first.is_empty() {
            finish(&mut net)?.0
        } else {
            0
        });
    }
    let [short, long, once] = turns.as_slice() else {
        return Err("three of them".into());
    };
    assert!(*short >= MANY * 3 / WORK, "{turns:?}");
    assert!((1..=short / 5).contains(long), "{turns:?}");
    assert_eq!(*once, 0, "0 is no limit");
    Ok(())
}

/// A peer that asks for much, always as often as it may, and ten that ask for
/// little. A driver as the one of a network has them take turns.
#[test]
fn ten_small_peers_do_not_wait_for_a_greedy_one() -> Outcome {
    let (mut net, project, greedy, ask) = source(few())?;
    let from = net.key(0)?;
    let small = walk_of(&net, 1, project, from)?;
    let hub = net.hub(0)?;
    let mut hands = vec![greedy];
    for at in 1..=10_u8 {
        let mut hand = Hand::new(&format!("reader {at}"));
        hand.link = LinkId(LINK.0 + u64::from(at));
        hand.binding = [at; 32];
        let grant = Statement::Grant(Grant {
            holder: Holder::Node(NodeId::of_first_key(&hand.keys.public())),
            scope: Scope::Root,
            access: Access::Read,
            not_before: None,
            not_after: None,
        });
        hub.local(|node| node.state(project, grant))??;
        hand.come(hub);
        hands.push(hand);
    }
    let mut turns = Turns::new(&hub.options().shares);
    let mut coming: BTreeMap<LinkId, Vec<Vec<u8>>> = BTreeMap::new();
    let mut had: BTreeMap<LinkId, usize> = BTreeMap::new();
    let mut answered: BTreeMap<LinkId, usize> = BTreeMap::new();
    for hand in &hands {
        let is_greedy = hand.link == LINK;
        let (count, body) = if is_greedy { (6, &ask) } else { (20, &small) };
        let asks = (1..=count).map(|id| asking(id, kind::WALK, body).encode());
        coming.insert(hand.link, asks.collect());
        turns.wait(hub.class(hand.link), hand.link);
    }
    // How many turns the greedy one had when the last of the others was done.
    let mut meanwhile = None;
    while let Some((class, link)) = turns.take_turn() {
        // One frame of a peer, or one slice of what it asked.
        if hub.goes_on(link) {
            hub.go_on_with(link, 1);
        } else if let Some(frame) = coming.get_mut(&link).and_then(Vec::pop) {
            hub.received(link, Channel::Walk, &frame, 1);
        }
        turns.took(class, 1000);
        let more = had.entry(link).or_default();
        *more = more.saturating_add(1);
        let released = hub.release(1);
        assert_eq!(closed(&released), []);
        for out in &released.out {
            if let myko_peer::Out::Send(link, channel, _) = out {
                hub.sent(*link, *channel);
            }
        }
        let count = answered.entry(link).or_default();
        *count = count.saturating_add(answers(&released).len());
        let has_more = coming.get(&link).is_some_and(|asks| !asks.is_empty());
        if has_more || hub.goes_on(link) {
            turns.wait(class, link);
        }
        let mut others = answered.iter().filter(|(link, _)| **link != LINK);
        if meanwhile.is_none() && answered.len() == 11 && others.all(|(_, count)| *count == 20) {
            meanwhile = Some(had.get(&LINK).copied().unwrap_or(0));
        }
    }
    let others = || had.iter().filter(|(link, _)| **link != LINK);
    let most = others().map(|(_, turns)| *turns).max().ok_or("none")?;
    let meanwhile = meanwhile.ok_or("not all were answered")?;
    assert!(
        meanwhile <= most + 1,
        "it had {meanwhile} turns, and the others {most} at the most"
    );
    assert_eq!(answered.get(&LINK), Some(&6), "it is answered in the end");
    assert!(had.get(&LINK) > Some(&(most * 3)), "it asks for much");
    Ok(())
}

/// A peer with a grant and no other right, and that grant.
fn reader(net: &mut Net, project: Root, scope: Scope) -> Outcome<(Hand, Entry)> {
    let mut hand = Hand::new("reader");
    hand.link = LinkId(LINK.0 + 1);
    hand.binding = [8; 32];
    let grant = Statement::Grant(Grant {
        holder: Holder::Node(NodeId::of_first_key(&hand.keys.public())),
        scope,
        access: Access::Read,
        not_before: None,
        not_after: None,
    });
    let hub = net.hub(0)?;
    hub.name(hand.keys.public(), About::Everything);
    let grant = hub.local(|node| node.state(project, grant))??;
    hand.come(hub);
    Ok((hand, grant))
}

/// The right of a peer ends while its ask is worked on. Nothing of what was
/// found goes to it.
#[test]
fn a_right_that_ends_meanwhile_is_heeded() -> Outcome {
    for turns in [0, 1, 5, 20, 40] {
        let (mut net, project, _, ask) = source(few())?;
        let (hand, grant) = reader(&mut net, project, Scope::Root)?;
        let hub = net.hub(0)?;
        let mut given = answers(&hand.give(hub, &asking(1, kind::RUN, &ask)));
        for _ in 0..turns {
            hub.go_on_with(hand.link, 1);
            given.extend(answers(&hub.release(1)));
        }
        assert_eq!(given, [], "after {turns}");
        let removed = Removed::Statement(grant.header().id());
        let removal = Removal::new(removed, Vec::new()).ok_or("a removal")?;
        hub.local(|node| node.state(project, Statement::Removal(removal)))??;
        given.extend(answers(&hub.release(1)));
        while hub.goes_on(hand.link) {
            hub.go_on_with(hand.link, 1);
            given.extend(answers(&hub.release(1)));
        }
        for (_, given) in &given {
            let is_nothing = match given {
                Given::Later(_) => true,
                given => matches!(reply_of(given)?, Reply::Nothing),
            };
            assert!(is_nothing, "after {turns}: {given:?}");
        }
    }
    Ok(())
}

/// What is written while an ask is worked on is in the answer, or the peer is
/// told that there is news.
#[test]
fn a_write_between_two_turns_is_told() -> Outcome {
    for turns in [0, 10, 20, 40, 60] {
        let (mut net, project, hand, ask) = source(few())?;
        let hub = net.hub(0)?;
        // It takes in all that it is asked, so that it can be told more.
        let mut waiting = asks(&hand.give(hub, &asking(1, kind::WALK, &ask)));
        for _ in 0..turns {
            hub.go_on_with(LINK, 1);
            assert_eq!(answers(&hub.release(1)), []);
        }
        waiting.extend((0..100).map(|id| (id, String::new(), Vec::new())));
        for (id, _, _) in waiting {
            let outcome = Given::Body(Reply::Nothing.encode());
            hub.received(
                LINK,
                Channel::Walk,
                &Frame::Answer { id, outcome }.encode(),
                1,
            );
        }
        drop(hub.release(1));
        let draft = relaxed("note 3", "title", b"later")?;
        let entry = hub.local(|node| node.write_seen(project, draft))??;
        let mut is_told = false;
        loop {
            let released = hub.release(1);
            is_told |= asks(&released).iter().any(|(_, of, _)| of == kind::NEWS);
            for (_, given) in answers(&released) {
                is_told |= gives(&reply_of(&given)?, entry.header().id())?;
            }
            if !hub.goes_on(LINK) {
                break;
            }
            hub.go_on_with(LINK, 1);
        }
        assert!(is_told, "after {turns}");
    }
    Ok(())
}

/// A node holds a header that may hide a change of what a peer reads, and gets
/// the entry while it works on an answer to that peer. It is of something else, so
/// the peer is not given it. But the node lacks nothing now, and says so, since
/// the answer may come from before that.
#[test]
fn what_a_node_becomes_sure_of_between_two_turns_is_told() -> Outcome {
    for turns in [1, 5, 20, 40] {
        let (mut net, project) = alone(few())?;
        net.name(0, 1, About::Everything)?;
        net.name(1, 0, About::Everything)?;
        let link = net.dial(1, 0)?;
        net.settle()?;
        net.cut(link)?;
        let draft = relaxed("other", "title", b"one")?;
        let entry = net.local(1, |node| node.write(project, draft))??;
        let header = Delivery::Withheld(entry.header().clone()).encode();
        let one = Scope::Subject {
            ty: note(),
            subject: Subject::Entity("note 3".into()),
        };
        let from = net.key(0)?;
        let ask = long(&walk_of(&net, 1, project, from)?)?;
        let (hand, _) = reader(&mut net, project, one)?;
        let hub = net.hub(0)?;
        // The peer was answered when the node lacked nothing, and once more now.
        let mut waiting = asks(&hand.give(hub, &asking(1, kind::WALK, &ask)));
        while hub.goes_on(hand.link) {
            hub.go_on_with(hand.link, 1);
            waiting.extend(asks(&hub.release(1)));
        }
        hub.local(|node| node.receive(&header))??;
        waiting.extend(asks(&hand.give(hub, &asking(2, kind::WALK, &ask))));
        waiting.extend((0..100).map(|id| (id, String::new(), Vec::new())));
        for _ in 0..turns {
            hub.go_on_with(hand.link, 1);
            assert_eq!(answers(&hub.release(1)), []);
        }
        for (id, _, _) in waiting {
            let outcome = Given::Body(Reply::Nothing.encode());
            hand.give(hub, &Frame::Answer { id, outcome });
        }
        let whole = Delivery::Full(entry).encode();
        hub.local(|node| node.receive(&whole))??;
        let mut is_told = false;
        loop {
            let released = hub.release(1);
            is_told |= asks(&released).iter().any(|(_, of, _)| of == kind::NEWS);
            if !hub.goes_on(hand.link) {
                break;
            }
            hub.go_on_with(hand.link, 1);
        }
        assert!(is_told, "after {turns}");
    }
    Ok(())
}

fn gives(reply: &Reply, id: EntryId) -> Outcome<bool> {
    let Reply::Entries { entries, .. } = reply else {
        return Ok(false);
    };
    let mut gives = false;
    for bytes in entries {
        gives |= Unverified::decode(bytes)?.header().id() == id;
    }
    Ok(gives)
}

/// A peer that is let go, that leaves or that says it has enough is worked for no
/// more.
#[test]
fn an_ask_of_a_peer_that_is_gone_is_dropped() -> Outcome {
    for how in ["forgotten", "closed", "left"] {
        let (mut net, _, hand, ask) = source(few())?;
        begin(&mut net, &hand, &asking(1, kind::RUN, &ask))?;
        let hub = net.hub(0)?;
        match how {
            "forgotten" => hub.forget(&hand.keys.public()),
            "closed" => hub.closed(LINK, 1),
            _ => hub.leave(),
        }
        assert!(!hub.goes_on(LINK), "{how}");
        hub.go_on_with(LINK, 1);
        assert_eq!(answers(&hub.release(1)), [], "{how}");
    }
    let (mut net, _, hand, ask) = source(few())?;
    begin(&mut net, &hand, &asking(1, kind::RUN, &ask))?;
    let hub = net.hub(0)?;
    let given = answers(&hand.give(hub, &Frame::Enough(1)));
    assert_eq!(given, [(1, Given::Over)]);
    assert!(!hub.goes_on(LINK));
    Ok(())
}

/// Enough is said of a run. An ask for one answer has that one, whatever a peer
/// says of it meanwhile.
#[test]
fn enough_ends_no_ask_for_one_answer() -> Outcome {
    let (mut net, _, hand, ask) = source(few())?;
    begin(&mut net, &hand, &asking(1, kind::WALK, &ask))?;
    let given = answers(&hand.give(net.hub(0)?, &Frame::Enough(1)));
    assert_eq!(given, []);
    let (_, given) = finish(&mut net)?;
    let [(1, given)] = given.as_slice() else {
        return Err(format!("{given:?}").into());
    };
    assert!(matches!(reply_of(given)?, Reply::Entries { .. }));
    Ok(())
}

/// A peer may read less than it might when its ask came, and still something. It
/// is told at once to ask again, and nothing is worked on for it any more.
#[test]
fn an_ask_of_a_peer_that_may_read_less_now_is_dropped() -> Outcome {
    let one = |at: usize| Scope::Subject {
        ty: note(),
        subject: Subject::Entity(format!("note {at}").into()),
    };
    for kind in [kind::WALK, kind::RUN] {
        let (mut net, project, _, ask) = source(few())?;
        let (hand, grant) = reader(&mut net, project, one(3))?;
        let hub = net.hub(0)?;
        let other = Statement::Grant(Grant {
            holder: Holder::Node(NodeId::of_first_key(&hand.keys.public())),
            scope: one(4),
            access: Access::Read,
            not_before: None,
            not_after: None,
        });
        hub.local(|node| node.state(project, other))??;
        drop(hub.release(1));
        assert_eq!(answers(&hand.give(hub, &asking(1, kind, &ask))), []);
        for _ in 0..3 {
            hub.go_on_with(hand.link, 1);
            assert_eq!(answers(&hub.release(1)), []);
        }
        assert!(hub.goes_on(hand.link));
        let removed = Removed::Statement(grant.header().id());
        let removal = Removal::new(removed, Vec::new()).ok_or("a removal")?;
        hub.local(|node| node.state(project, Statement::Removal(removal)))??;
        let released = hub.release(1);
        assert_eq!(closed(&released), []);
        assert_eq!(answers(&released), [(1, Given::Later(0))], "{kind}");
        assert!(!hub.goes_on(hand.link), "{kind}");
    }
    Ok(())
}

/// The limit on walks counts asks and replies, and not the turns that one takes.
#[test]
fn a_long_ask_counts_once() -> Outcome {
    let two = Limit {
        count: 2,
        every_ms: 60_000,
    };
    let limited = Options {
        limits: [(kind::WALK.to_owned(), two)].into(),
        ..few()
    };
    let (mut net, _, hand, ask) = source(limited)?;
    for id in 1..=3 {
        let first = hand.give(net.hub(0)?, &asking(id, kind::WALK, &ask));
        let mut given = answers(&first);
        given.extend(finish(&mut net)?.1);
        let [(_, given)] = given.as_slice() else {
            return Err(format!("{given:?}").into());
        };
        assert_eq!(matches!(given, Given::Later(1..)), id == 3, "{given:?}");
    }
    Ok(())
}

/// What is written between two turns is in the answer, and both wait for one
/// flush. That fails, so neither leaves, and what is still worked on is dropped.
#[test]
fn a_failed_commit_ends_what_is_worked_on() -> Outcome {
    for (stores, is_done) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut net, project, hand, ask) = source(few())?;
        begin(&mut net, &hand, &asking(1, kind::WALK, &ask))?;
        let disk = net.seat(0)?.disk.clone();
        let hub = net.hub(0)?;
        // What a peer has written is stored with the rest of the round.
        let handler: Handler<_, _> = Box::new(move |node, _, _| {
            let draft = relaxed("note 3", "title", b"later");
            let draft = draft.map_err(|error| JournalError(error.to_string()))?;
            node.write_seen(project, draft).ok();
            Ok(Vec::new())
        });
        hub.on("write", Limit::NONE, handler);
        let before = hub.writes();
        let frame = asking(2, "write", &[]).encode();
        hub.received(LINK, Channel::First, &frame, 1);
        assert!(hub.writes() > before);
        while is_done && hub.goes_on(LINK) {
            hub.go_on_with(LINK, 1);
        }
        {
            let mut disk = disk.0.borrow_mut();
            (disk.left, disk.stores_failing) = (Some(0), stores);
        }
        let released = hub.release(1);
        assert_eq!(answers(&released), [], "done {is_done}");
        assert_eq!(closed(&released), [Closing::Stopped]);
        assert!(hub.stopped().is_some() && !hub.goes_on(LINK));
        hub.go_on_with(LINK, 1);
        assert_eq!(answers(&hub.release(1)), []);
    }
    Ok(())
}

/// The number of an ask names its run, so another ask cannot have it meanwhile.
#[test]
fn an_ask_with_the_number_of_one_that_is_worked_on_is_garbage() -> Outcome {
    let (mut net, _, hand, ask) = source(few())?;
    begin(&mut net, &hand, &asking(1, kind::WALK, &ask))?;
    let again = hand.give(net.hub(0)?, &asking(1, kind::WALK, &ask));
    assert_eq!(closed(&again), [Closing::Garbage]);
    Ok(())
}

/// One that is not answered yet takes a place, as one whose answer waits does.
#[test]
fn asks_that_are_worked_on_count() -> Outcome {
    let two = Options { asks: 2, ..few() };
    let (mut net, _, hand, ask) = source(two)?;
    begin(&mut net, &hand, &asking(1, kind::WALK, &ask))?;
    let hub = net.hub(0)?;
    assert_eq!(closed(&hand.give(hub, &asking(2, kind::RUN, &ask))), []);
    let third = hand.give(hub, &asking(3, kind::WALK, &ask));
    assert_eq!(closed(&third), [Closing::TooMany]);
    Ok(())
}

/// While what is worked on holds more than one frame may have, the next frame
/// waits at the driver, save one that must wait for no walk.
#[test]
fn the_next_frame_waits_while_much_is_held() -> Outcome {
    let short = Options {
        frame_bytes: 50_000,
        ..few()
    };
    let (mut net, _, _, ask) = source(short)?;
    assert!(ask.len() > 50_000 && ask.len() < 1 << 20);
    let hub = net.hub(0)?;
    assert!(Channel::ALL.into_iter().all(|on| hub.takes(LINK, on)));
    let mut left = asking(1, kind::WALK, &ask).encode();
    while !left.is_empty() {
        let rest = left.split_off(left.len().min(40_000));
        let left_over = u64::try_from(rest.len())?;
        let part = Frame::Part {
            left: left_over,
            bytes: std::mem::replace(&mut left, rest),
        };
        hub.received(LINK, Channel::Walk, &part.encode(), 1);
        drop(hub.release(1));
    }
    for channel in Channel::ALL {
        assert_eq!(hub.takes(LINK, channel), channel == Channel::First);
    }
    drop(finish(&mut net)?);
    let hub = net.hub(0)?;
    assert!(Channel::ALL.into_iter().all(|on| hub.takes(LINK, on)));
    Ok(())
}
