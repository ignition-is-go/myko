//! When a hub walks a peer again. A receipt can name any number, so a peer can
//! say for ever that it gets there. It is walked again at once only while each
//! walk begins further on than the one before. And a walk that ended for what an
//! earlier one was given is followed by one that begins at the start.

#![allow(clippy::arithmetic_side_effects, clippy::panic_in_result_fn)]

mod common;

use common::{
    Net, Outcome,
    hand::{Hand, alone, asks, closed},
    options,
};
use myko_entry::{
    Ask, ChainHead, ChainId, Content, Delivery, Entry, EntryId, Keypair, Link, ListVersion, NodeId,
    Opens, Part, Place, PrincipalId, Receipt, Reply, Root, RuleSet, Salt, Sequence, Signer as _,
    Subject, Unsigned, WallTime,
};
use myko_peer::{About, Event, Frame, Options, Outcome as Given, Released, kind};
use myko_proof_slice::{head_of, note};

const IDLE: u64 = 20;

/// What the peer says of the numbers that it is asked about, one with each reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Says {
    /// Nothing at all.
    Nothing,
    /// That it is outside what the hub wants.
    Outside,
    /// The same in one reply, and in the next that the chain ends otherwise. So
    /// this node drops what it noted.
    TakesBack,
    /// The same in one walk, and in the next that the chain ends otherwise.
    TakesBackLater,
}

/// A receipt that the peer signed, which names `far`. It comes after `before` in
/// the chain of the peer.
fn receipt(
    net: &Net,
    hand: &Hand,
    (root, owner): (Root, PrincipalId),
    far: ChainHead,
    before: Option<&Entry>,
) -> Outcome<Entry> {
    let key = hand.keys.public();
    let signer = NodeId::of_first_key(&key);
    let receipt = Receipt::new(owner, ListVersion::FIRST, signer, vec![far], WallTime(1));
    let content = Content::Receipt(receipt.ok_or("one head")?);
    let place = match before {
        None => Place::First {
            key,
            opens: Opens::Under(root),
        },
        Some(before) => Place::Next(Link::after(&head_of(before)?).ok_or("a number")?),
    };
    let starts = net.node(0)?.starts();
    let entry = Unsigned::new(RuleSet::CURRENT, starts, place, &content, Salt([9; 32]));
    Ok(entry.sign(&hand.keys))
}

struct Case {
    net: Net,
    /// A node of the owner, so it is believed.
    hand: Hand,
    root: Root,
    far: ChainHead,
    says: Says,
    waiting: Vec<(u64, String, Vec<u8>)>,
    now: u64,
    /// How many walks of the root began.
    walks: u32,
    replies: u32,
    events: Vec<Event>,
}

impl Case {
    /// A hub that wants one note and holds a receipt of the peer. It names entry
    /// `number` of a chain that the hub holds nothing of.
    fn new(says: Says, number: u64, more: Options) -> Outcome<Self> {
        let settings = Options {
            walk_idle: IDLE,
            ..more
        };
        let (mut net, root) = alone(settings)?;
        let hand = Hand::new("server 1");
        let owner = net.node(0)?.owner_of(&root)?.ok_or("an owner")?;
        let far = ChainHead {
            chain: ChainId::of(&Keypair::from_seed(&[5; 32]).public(), &root),
            number: Sequence::new(number).ok_or("a number")?,
            entry: EntryId::LEAST,
        };
        let key = hand.keys.public();
        let receipt = receipt(&net, &hand, (root, owner), far, None)?;
        let receipt = Delivery::Full(receipt).encode();
        let one = Part::subject(&note(), &Subject::Entity("a".into()));
        net.local(0, |node| node.want(root, [one]))??;
        net.local(0, |node| node.receive(&receipt))??;
        net.hub(0)?.name(key, About::Everything);
        Ok(Self {
            net,
            hand,
            root,
            far,
            says,
            waiting: Vec::new(),
            now: 1,
            walks: 0,
            replies: 0,
            events: Vec::new(),
        })
    }

    /// The peer connects. Answers how many walks there were, as
    /// [`Case::answer`].
    fn come(&mut self, most: u32) -> Outcome<u32> {
        let first = self.hand.come(self.net.hub(0)?);
        self.heard(first);
        self.answer(most)
    }

    fn heard(&mut self, released: Released) {
        assert_eq!(closed(&released), []);
        self.waiting.extend(asks(&released));
        self.events.extend(released.events);
    }

    fn reply(&mut self, ask: &[u8]) -> Outcome<Reply> {
        let ask = Ask::decode(ask)?;
        if *ask.root() != self.root {
            return Ok(Reply::Nothing);
        }
        self.replies += 1;
        if matches!(ask, Ask::Entries { .. }) {
            self.walks += 1;
            return Ok(Reply::Entries {
                entries: Vec::new(),
                walked: Vec::new(),
                heads: Vec::new(),
                more: false,
            });
        }
        let is_back = match self.says {
            Says::Nothing | Says::Outside => false,
            Says::TakesBack => self.replies.is_multiple_of(2),
            Says::TakesBackLater => self.walks.is_multiple_of(2),
        };
        let other = ChainHead {
            entry: self.net.stored(0)?.first().ok_or("an entry")?.0,
            ..self.far
        };
        let says = self.says != Says::Nothing && !is_back;
        Ok(Reply::Named {
            entries: Vec::new(),
            by: if is_back {
                vec![self.far, other]
            } else {
                vec![self.far]
            },
            outside: (0..3)
                .filter(|_| says)
                .map(|part| (part, vec![(0, 0)]))
                .collect(),
            labels: Vec::new(),
            done: 1,
        })
    }

    /// Answers every ask until the hub asks no more, or until `most` walks. No
    /// time goes by. Answers how many walks there were.
    fn answer(&mut self, most: u32) -> Outcome<u32> {
        let before = self.walks;
        while let Some((id, kind, body)) = self.waiting.pop() {
            let body = if kind == kind::NEWS {
                Vec::new()
            } else {
                self.reply(&body)?.encode()
            };
            if self.walks - before > most {
                break;
            }
            let outcome = Given::Body(body);
            let hub = self.net.hub(0)?;
            let released = self
                .hand
                .give_at(hub, &Frame::Answer { id, outcome }, self.now);
            self.heard(released);
        }
        Ok(self.walks - before)
    }

    /// The same after `millis` more.
    fn wait(&mut self, millis: u64, most: u32) -> Outcome<u32> {
        self.now += millis;
        let hub = self.net.hub(0)?;
        hub.tick(self.now);
        let released = hub.release(self.now);
        self.heard(released);
        self.answer(most)
    }

    /// What was told of slow walks: what was left, whether something was noted,
    /// and the setting that would do.
    fn slow(&self) -> Vec<(u64, bool, u64)> {
        let slow = self.events.iter().filter_map(|event| match event {
            Event::Slow {
                left,
                is_noted,
                needs,
                ..
            } => Some((*left, *is_noted, *needs)),
            _ => None,
        });
        slow.collect()
    }
}

/// The peer is a node of the owner and the number is far ahead of all there is.
/// However it lies, the hub walks it once or twice, and then once in each
/// refresh.
#[test]
fn a_peer_that_gets_nowhere_is_not_walked_again_without_a_pause() -> Outcome {
    for (says, at_first) in [
        (Says::Nothing, 1),
        (Says::TakesBack, 1),
        (Says::TakesBackLater, 2),
    ] {
        let every = 60_000;
        let settings = Options {
            refresh_ms: every,
            ..options()
        };
        let mut case = Case::new(says, 1 << 60, settings)?;
        let mut walks = vec![case.come(1000)?];
        // Nothing here has it begin again before the refresh.
        for _ in 0..20 {
            walks.push(case.wait(every / 100, 1000)?);
        }
        assert_eq!(walks.iter().sum::<u32>(), at_first, "{says:?}: {walks:?}");
        let mut later = Vec::new();
        for _ in 0..50 {
            later.push(case.wait(every, 1000)?);
        }
        println!("{says:?}: {at_first} walks at first, {later:?} in each refresh");
        assert!(later.iter().all(|walks| *walks == 1), "{says:?}: {later:?}");
        assert!(!case.slow().is_empty());
        if says == Says::Nothing {
            assert_eq!(case.slow().len(), 1, "said once for each place");
        }
        let is_blamed = |event: &Event| matches!(event, Event::AtFault { .. });
        assert!(!case.events.iter().any(is_blamed), "{says:?}");
    }
    Ok(())
}

/// A peer that says something of the next number with each reply gets a little
/// further in each walk. The walks follow each other until the hub lacks nothing,
/// and no time goes by.
#[test]
fn a_slow_peer_is_walked_on_until_nothing_is_left() -> Outcome {
    let mut case = Case::new(Says::Outside, 300, options())?;
    let one = Part::subject(&note(), &Subject::Entity("a".into()));
    let walks = case.come(1000)?;
    assert!(walks > 300 / 40, "{walks} walks");
    let slow = case.slow();
    let is_falling = slow.is_sorted_by(|before, after| before.0 > after.0);
    assert!(is_falling && slow.iter().all(|slow| slow.1), "{slow:?}");
    let gaps = case.net.node(0)?.gaps(&case.root, &one)?;
    let behind = |gap: &myko_node::Gap| matches!(gap, myko_node::Gap::Behind(_));
    assert!(!gaps.iter().any(behind), "{gaps:?}");
    Ok(())
}

/// The number that the hub names is one with which a single walk comes to the
/// end, also when nothing can be noted. It walks at once when it is set.
#[test]
fn the_setting_that_the_hub_names_gets_one_walk_to_the_end() -> Outcome {
    let mut case = Case::new(Says::Nothing, 300, options())?;
    assert_eq!(case.come(1000)?, 1);
    let [(left, false, needs)] = case.slow()[..] else {
        return Err(format!("{:?}", case.slow()).into());
    };
    assert_eq!(needs, IDLE + left);
    for (idle, is_enough) in [(needs - 1, false), (needs, true)] {
        case.events.clear();
        case.net.hub(0)?.set_walk_limits(idle, 1 << 20, 1 << 20);
        assert!(case.wait(0, 1000)? > 0, "it does not begin again");
        assert_eq!(case.slow().is_empty(), is_enough, "{idle}");
    }
    Ok(())
}

/// A walk was cut after it was given an entry that it could not take. The place
/// that is kept says that something was, and not what. So the next walk goes on
/// there and cannot say that it is through, though the peer lacks nothing. One
/// more follows at once, and then no other.
#[test]
fn a_walk_that_goes_on_after_a_cut_and_breaks_off_is_followed_by_one() -> Outcome {
    let mut case = Case::new(Says::Nothing, 5, options())?;
    let source = case.hand.keys.public();
    let (root, far) = (case.root, case.far);
    let owner = case.net.node(0)?.owner_of(&root)?.ok_or("an owner")?;
    // The second entry of a chain that the hub holds nothing of.
    let writer = Hand::new("writer");
    let first = receipt(&case.net, &writer, (root, owner), far, None)?;
    let second = receipt(&case.net, &writer, (root, owner), far, Some(&first))?;
    let page = |entries| Reply::Entries {
        entries,
        walked: Vec::new(),
        heads: Vec::new(),
        more: false,
    };
    let past = |done| Reply::Named {
        entries: Vec::new(),
        by: Vec::new(),
        outside: Vec::new(),
        labels: Vec::new(),
        done,
    };
    // The first walk is cut on its way. The second goes on there, begins its last
    // pass and is cut in it, when it was given an entry that it could not take.
    let early = vec![Delivery::Full(second).encode()];
    for replies in [vec![page(Vec::new()), past(1)], vec![past(9), page(early)]] {
        case.net.local(0, |node| -> Outcome {
            let mut walk = node.walk(root, source)?;
            for reply in &replies {
                node.ask(&mut walk, 1 << 16)?.ok_or("the walk is over")?;
                node.take_reply(&mut walk, &reply.encode())?;
            }
            assert_eq!(walk.end(), None);
            Ok(())
        })??;
    }
    let walk = case.net.node(0)?.walk(root, source)?;
    assert!(walk.is_resumed());
    // The walk that goes on, and the one that begins at the start.
    assert_eq!(case.come(1000)?, 2);
    assert_eq!(case.wait(1_000_000, 1000)?, 0);
    Ok(())
}
