//! A peer that a test plays by hand, one frame at a time.

use myko_entry::{Keypair, PublicKey, Root, Signer as _};
use myko_peer::{
    About, Binding, Channel, Closing, End, Event, Frame, Hello, Limit, LinkId, Options, Out,
    Outcome as Given, Released, Terms, kind,
};

use super::{Net, Outcome, TestHub, seed};

pub const LINK: LinkId = LinkId(5000);
pub const BINDING: Binding = [3; 32];
pub const RUN: [u8; 16] = [1; 16];

/// A peer under a test's own control, on a link of its own.
pub struct Hand {
    pub keys: Keypair,
    pub link: LinkId,
    pub binding: Binding,
}

impl Hand {
    pub fn new(name: &str) -> Self {
        Self {
            keys: Keypair::from_seed(&seed(name)),
            link: LINK,
            binding: BINDING,
        }
    }

    pub fn proof(&self, end: End) -> Hello {
        proof(&self.keys, end, &self.binding, RUN, None)
    }

    /// Dials the hub and proves the key.
    pub fn enter(&self, hub: &mut TestHub) -> Released {
        hub.attach(self.link, self.binding, None, None, 0);
        self.give(hub, &Frame::Hello(self.proof(End::Dialer)))
    }

    /// Dials, proves the key and says what this end takes.
    pub fn come(&self, hub: &mut TestHub) -> Released {
        let mut released = self.enter(hub);
        let more = self.give(hub, &Frame::Terms(terms()));
        released.out.extend(more.out);
        released.events.extend(more.events);
        released
    }

    pub fn give(&self, hub: &mut TestHub, frame: &Frame) -> Released {
        self.give_at(hub, frame, 1)
    }

    pub fn give_at(&self, hub: &mut TestHub, frame: &Frame, now: u64) -> Released {
        hub.received(self.link, Channel::First, &frame.encode(), now);
        let released = hub.release(now);
        for out in &released.out {
            if let Out::Send(link, channel, _) = out {
                hub.sent(*link, *channel);
            }
        }
        released
    }

    pub fn ask(&self, hub: &mut TestHub, id: u64, kind: &str, body: Vec<u8>) -> Option<Given> {
        let kind = kind.to_owned();
        let released = self.give(hub, &Frame::Ask { id, kind, body });
        frames(&released).into_iter().find_map(|frame| match frame {
            Frame::Answer { id: of, outcome } if of == id => Some(outcome),
            _ => None,
        })
    }
}

pub fn proof(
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

pub fn terms() -> Terms {
    Terms {
        frame_bytes: 1 << 20,
        whole_bytes: 1 << 24,
        reply_bytes: 1 << 16,
        asks: 8,
        answer_ms: 0,
        kinds: [kind::WALK, kind::NEWS, kind::REMOVAL]
            .map(str::to_owned)
            .to_vec(),
    }
}

pub fn frames(released: &Released) -> Vec<Frame> {
    released
        .out
        .iter()
        .filter_map(|out| match out {
            Out::Send(_, _, bytes) => Frame::decode(bytes).ok(),
            Out::Close(..) | Out::Longest(..) | Out::Ready(_) => None,
        })
        .collect()
}

/// Why connections were closed, as the node knows it.
pub fn closed(released: &Released) -> Vec<Closing> {
    let closings = released.events.iter().filter_map(|event| match event {
        Event::Closed { why, .. } => *why,
        _ => None,
    });
    closings.collect()
}

/// What the other ends were told.
pub fn told(released: &Released) -> Vec<Closing> {
    let closings = released.out.iter().filter_map(|out| match out {
        Out::Close(_, why) => Some(*why),
        Out::Send(..) | Out::Longest(..) | Out::Ready(_) => None,
    });
    closings.collect()
}

pub fn asks(released: &Released) -> Vec<(u64, String, Vec<u8>)> {
    frames(released)
        .into_iter()
        .filter_map(|frame| match frame {
            Frame::Ask { id, kind, body } => Some((id, kind, body)),
            _ => None,
        })
        .collect()
}

/// One node with a project that holds one note, and nobody connected.
pub fn alone(options: Options) -> Outcome<(Net, Root)> {
    let mut net = Net::default();
    net.add("server 0", options)?;
    net.add("server 1", super::options())?;
    let (_, project) = net.found(&[0, 1])?;
    net.write(0, project, "a", b"secret")?;
    Ok((net, project))
}

pub fn walk_of(net: &Net, by: usize, root: Root, from: PublicKey) -> Outcome<Vec<u8>> {
    let node = net.node(by)?;
    let mut walk = node.walk(root, from)?;
    Ok(node.ask(&mut walk, 4096)?.ok_or("nothing to ask")?)
}

/// Has the driver write one frame of each channel.
pub fn wrote(hub: &mut TestHub) {
    for channel in Channel::ALL {
        hub.sent(LINK, channel);
    }
}

/// A hub with a named peer that knows its kinds, all of whose asks for walks
/// and news are answered with nothing.
pub fn quiet(settings: Options) -> Outcome<(Net, Hand)> {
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

pub fn give_on(hub: &mut TestHub, channel: Channel, frame: &Frame, now: u64) -> Released {
    hub.received(LINK, channel, &frame.encode(), now);
    hub.release(now)
}
