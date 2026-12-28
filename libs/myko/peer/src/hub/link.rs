//! One connection, as the hub sees it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use myko_entry::{Part, PublicKey, Root};
use myko_node::{Onward, Serving, Walk};

use super::{LinkId, Origin, Out, Setting, pace::Pace};
use crate::{
    channel::{Channel, Each},
    frame::{Binding, End, Frame, Front, OVERHEAD, Outcome, Start, Terms},
    options::Patience,
};

pub(super) enum Stage {
    /// Waits for the other end, which dialed, to prove a key.
    Listening,
    /// Proved its own key, and waits for this one.
    Dialed(PublicKey),
    Open(Box<Open>),
}

/// What an ask is about.
pub(super) enum Awaited {
    Walk(Root),
    /// A run that this node cannot take more of. What still comes of it is
    /// passed over.
    Nothing,
    /// The roots it told of.
    News(Vec<Root>),
    Program,
}

pub(super) struct Pending {
    pub what: Awaited,
    pub kind: String,
    pub channel: Channel,
    /// When it last came nearer to its answer. At first, when it was asked.
    pub at: u64,
    /// When all of it had gone to the driver.
    pub left: Option<Left>,
    /// Whether it is a run of which a reply came.
    pub is_run: bool,
    /// Once the peer was told that this is enough of the run, the bytes of the
    /// replies that came since.
    pub since_enough: Option<u64>,
}

/// An ask of a walk that this node is not done with: one that it works on, or a
/// run that goes on without being asked for each reply.
pub(super) struct Run {
    pub turn: Turn,
    pub to: Replies,
}

/// Where the replies to an ask go.
#[derive(Clone, Copy)]
pub(super) struct Replies {
    pub root: Root,
    /// Whether the peer takes more than one reply.
    pub is_run: bool,
    /// The channel of the replies. The first one takes another when it is long.
    pub channel: Channel,
    pub is_first: bool,
    /// The channel that the ask came on.
    pub came: Channel,
    /// How many bytes the reply may have.
    pub space: usize,
}

/// What the next turn of a [`Run`] is for.
pub(super) enum Turn {
    /// To go on with a reply that was begun.
    Reply(Serving),
    /// To begin the next one, once the peer took enough of those before it.
    Next(Box<Onward>),
}

impl Run {
    /// The bytes of an ask that are held for a reply that is worked on.
    fn held(&self) -> usize {
        match &self.turn {
            Turn::Reply(serving) => serving.held(),
            Turn::Next(_) => 0,
        }
    }
}

/// Where an ask is among what this node sent.
#[derive(Clone, Copy)]
pub(super) struct Left {
    /// Its place among all asks of the connection, in the order they left.
    place: u64,
    /// The bytes of its channel up to its end.
    upto: u64,
}

/// The walks of one root from one peer. There is one at a time.
#[derive(Default)]
pub(super) struct Course {
    /// There may be something to ask for.
    pub due: bool,
    /// Not before this moment.
    pub after: u64,
    pub running: Option<Running>,
    /// How many walks in a row brought nothing.
    pub empty: u32,
    /// How many answers in a row were a refusal or a `later`.
    pub refused: u32,
    /// The peer may not be asked about the root, as far as was known when it
    /// was last looked up.
    pub barred: bool,
    /// The peer did not answer as a node does. It is not asked about the root
    /// again on this connection.
    pub at_fault: bool,
    /// When the last one started.
    pub started: u64,
    /// The bytes and the limit that the program was last told of.
    pub stuck: Option<(u64, u64)>,
    /// What the last walk had too little of, if that is why it ended.
    pub short: Option<Short>,
    /// What the last walk that ended slow had left, until one comes to its end.
    pub slow: Option<Slow>,
}

/// How far the walks of a slow peer came.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Slow {
    /// The numbers that a receipt names and that were not got through.
    pub left: u64,
    pub is_noted: bool,
}

/// A walk that ended since a setting of this node was too small for it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Short {
    pub setting: Setting,
    pub needs: u64,
    /// The bytes that this node kept of the peer then without believing them.
    pub kept: usize,
}

impl Course {
    /// A walk brought nothing. After many in a row the next one waits,
    /// longer each time.
    pub(super) fn brought_nothing(&mut self, now: u64, patience: Patience) {
        self.empty = self.empty.saturating_add(1);
        if let Some(beyond) = self.empty.checked_sub(patience.free) {
            self.wait(now, patience.wait(beyond.saturating_add(1), 0));
        }
    }

    /// The peer refused an ask, or said to come later than after `said`
    /// milliseconds.
    pub(super) fn was_refused(&mut self, now: u64, said: u64, patience: Patience) {
        self.refused = self.refused.saturating_add(1);
        self.wait(now, patience.wait(self.refused, said));
    }

    /// There is room again for a walk that ended for want of it. It waits no
    /// longer for having brought nothing, and for what the peer said it does.
    pub(super) const fn has_room(&mut self) {
        self.due = true;
        self.empty = 0;
        if self.refused == 0 {
            self.after = 0;
        }
    }

    /// Whether there is something to ask now, if the peer may be asked.
    pub(super) fn is_ready(&self, now: u64) -> bool {
        let running = self.running.as_ref();
        let has_more = running.map_or(self.due, |running| running.again);
        has_more && self.after <= now && !self.barred && !self.at_fault
    }

    fn wait(&mut self, now: u64, wait: u64) {
        self.after = self.after.max(now.saturating_add(wait));
    }
}

pub(super) struct Running {
    pub walk: Walk,
    /// [`super::Hub::wants`] when it started.
    pub wants: u64,
    /// Whether an entry was stored that it brought.
    pub got: bool,
    /// It waits for its turn to ask: the next thing, or the last one again
    /// after `later`. A walk that began anew each time would never get past
    /// the asks that fit into one time limit.
    pub again: bool,
}

/// A message of which parts came and more are to come.
pub(super) struct Partial {
    pub bytes: Vec<u8>,
    pub left: u64,
    pub start: Start,
}

impl Partial {
    /// The size of the whole message.
    pub(super) fn size(&self) -> u64 {
        long(self.bytes.len()).saturating_add(self.left)
    }
}

pub(super) struct Open {
    pub key: PublicKey,
    pub run: [u8; 16],
    /// What the peer takes. Nothing is asked before it says so.
    pub terms: Option<Terms>,
    /// What it was last told that this node takes.
    pub ours: Option<Terms>,
    pub next: u64,
    pub pending: BTreeMap<u64, Pending>,
    /// How many of `pending` there are of each kind.
    pub asked: BTreeMap<String, usize>,
    pub partial: Each<Option<Partial>>,
    /// What it may read of each root, by the statements held here.
    pub reads: BTreeMap<Root, Vec<Part>>,
    /// The parts of what it may read of a root that this node was sure of
    /// when it last answered or told it something. Only for a peer that may
    /// not read all.
    pub sure: BTreeMap<Root, BTreeSet<Part>>,
    /// The roots it is still to hear of, each with whether an entry changed.
    pub news: BTreeMap<Root, bool>,
    /// No news before this moment, since the peer said `later` so many times
    /// in a row.
    pub quiet: u64,
    pub refused: u32,
    /// What it was last told of each root, and what it last told.
    pub told: BTreeMap<Root, Front>,
    pub heard: BTreeMap<Root, Front>,
    pub courses: BTreeMap<Root, Course>,
    /// The root that was asked about last, so that each gets its turn.
    pub last: Option<Root>,
    /// When it was last answered something, or when it came.
    pub served: u64,
    /// What it asked and is not answered to its end, by the number of the ask,
    /// and the one that had the last turn.
    pub runs: BTreeMap<u64, Run>,
    pub ran: Option<u64>,
    pub pace: Pace,
}

impl Open {
    pub(super) fn new(key: PublicKey, run: [u8; 16], now: u64) -> Self {
        Self {
            key,
            run,
            terms: None,
            ours: None,
            next: 0,
            pending: BTreeMap::new(),
            asked: BTreeMap::new(),
            partial: Each::make(|_| None),
            reads: BTreeMap::new(),
            sure: BTreeMap::new(),
            news: BTreeMap::new(),
            quiet: 0,
            refused: 0,
            told: BTreeMap::new(),
            heard: BTreeMap::new(),
            courses: BTreeMap::new(),
            last: None,
            served: now,
            runs: BTreeMap::new(),
            ran: None,
            pace: Pace::default(),
        }
    }

    /// Notes an ask and gives it its number.
    pub(super) fn note_ask(&mut self, kind: &str, channel: Channel, what: Awaited, at: u64) -> u64 {
        let ask = self.next;
        self.next = self.next.wrapping_add(1);
        let kind = kind.to_owned();
        let count = self.asked.entry(kind.clone()).or_default();
        *count = count.saturating_add(1);
        let pending = Pending {
            what,
            kind,
            channel,
            at,
            left: None,
            is_run: false,
            since_enough: None,
        };
        self.pending.insert(ask, pending);
        ask
    }

    /// Something came of the answer to an ask. That brings the ask nearer to
    /// its end, and those that left after it, since the peer sends what is
    /// older first. One that left before gains nothing by it, or new asks
    /// could put off the end of an old one for ever. How much may still come of
    /// one that is enough is limited by [`Open::is_past_enough`], and not here.
    pub(super) fn is_answered(&mut self, ask: u64, now: u64) {
        let Some(answered) = self.pending.get_mut(&ask) else {
            return;
        };
        answered.at = now;
        let Some(before) = answered.left else {
            return;
        };
        for pending in self.pending.values_mut() {
            if pending.left.is_none_or(|left| left.place > before.place) {
                pending.at = now;
            }
        }
    }

    /// Whether another reply of a run may not begin. The peer was told that this
    /// is enough, and more came since than the `most` that it may have on its
    /// way: the longest message that it was told this node takes.
    ///
    /// NOTE(ts): it is no limit on the time. A slow line may take as long as it
    /// likes for what was on its way.
    pub(super) fn is_past_enough(&self, ask: u64, most: usize) -> bool {
        let pending = self.pending.get(&ask);
        pending
            .and_then(|pending| pending.since_enough)
            .is_some_and(|came| came > long(most))
    }

    /// Notes that a reply of a run came.
    pub(super) fn count_reply(&mut self, ask: u64, bytes: usize) {
        let pending = self.pending.get_mut(&ask);
        if let Some(came) = pending.and_then(|pending| pending.since_enough.as_mut()) {
            *came = came.saturating_add(long(bytes));
        }
    }

    /// The bytes of the messages of which parts came, all of what they are to
    /// be, but for those on `channel`.
    pub(super) fn held_besides(&self, channel: Channel) -> u64 {
        Channel::ALL
            .into_iter()
            .filter(|other| *other != channel)
            .filter_map(|other| self.partial.of(other).as_ref())
            .fold(0, |sum, partial| sum.saturating_add(partial.size()))
    }

    /// Whether an ask that it sent on `channel` may be heard. While those that
    /// this node works on are long, the next one waits at the driver, and it
    /// takes no more than one of them besides. One on [`Channel::First`] waits
    /// for those alone that came there, since it must wait for no other.
    pub(super) fn takes(&self, channel: Channel, most: usize) -> bool {
        let is_before = |run: &&Run| channel != Channel::First || run.to.came == Channel::First;
        let held = self.runs.values().filter(is_before).map(Run::held);
        held.fold(0, usize::saturating_add) <= most
    }

    /// Takes an ask off the list. `None` when it was answered before, or
    /// never asked.
    pub(super) fn take_ask(&mut self, ask: u64) -> Option<Pending> {
        let pending = self.pending.remove(&ask)?;
        if let Some(count) = self.asked.get_mut(&pending.kind) {
            *count = count.saturating_sub(1);
        }
        Some(pending)
    }

    /// The runs that are to end so that others get their places: as many as
    /// there are walks that wait for one, the oldest first. One that brought
    /// nothing yet goes on.
    pub(super) fn end_runs(&mut self, now: u64) -> Vec<u64> {
        let waiting = self.courses.values().filter(|course| course.is_ready(now));
        let ending = self
            .pending
            .values()
            .filter(|one| one.since_enough.is_some())
            .count();
        let most = waiting.count().saturating_sub(ending);
        let runs = self.pending.iter_mut();
        runs.filter(|(_, one)| one.is_run && one.since_enough.is_none())
            .take(most)
            .map(|(ask, one)| {
                one.since_enough = Some(0);
                *ask
            })
            .collect()
    }

    /// The next root to walk, after the last one in turn.
    pub(super) fn next_course(&self, now: u64) -> Option<Root> {
        let is_ready = |(_, course): &(&Root, &Course)| course.is_ready(now);
        let past = |(root, _): &(&Root, &Course)| Some(**root) > self.last;
        let mut ready = self.courses.iter().filter(is_ready);
        let first = ready.clone().next();
        ready.find(past).or(first).map(|(root, _)| *root)
    }
}

/// What waits here until the driver has room for it.
struct Message {
    bytes: Vec<u8>,
    /// How many of them went in parts.
    gone: usize,
    what: Sent,
    /// Its place among all messages of the connection.
    place: u64,
}

/// What a message is to the connection.
#[derive(Clone, Copy)]
pub(super) enum Sent {
    Ask(u64),
    /// The last answer to an ask.
    Answer(u64),
    /// One with more behind it.
    Reply(u64),
    /// It wants no answer, and counts so many bytes towards those that wait.
    Told(usize),
}

impl Sent {
    const fn told(self) -> usize {
        match self {
            Self::Told(bytes) => bytes,
            Self::Ask(_) | Self::Answer(_) | Self::Reply(_) => 0,
        }
    }
}

/// A frame that the driver has and has not taken yet.
struct Handed {
    bytes: usize,
    told: usize,
    /// The kind of the answer that is whole with it, and whether that is the
    /// last one to its ask.
    answered: Option<(String, bool)>,
}

/// A frame for the driver.
struct Given {
    bytes: Vec<u8>,
    /// The kind of the message that ends with it, and what that is.
    ends: Option<(String, Sent)>,
    /// The size of the message that begins with it and has more parts.
    begins: Option<u64>,
    is_last_part: bool,
}

/// A long message that the other end may still hold in parts.
struct Underway {
    size: u64,
    /// The bytes of its channel up to its end, once all of it left.
    upto: Option<u64>,
}

/// Something that arrives, or came and waits for its turn at the driver.
#[derive(Clone, Copy)]
struct Arriving {
    began: u64,
    last: u64,
}

/// What is to go on one channel.
#[derive(Default)]
struct Lane {
    queues: BTreeMap<String, VecDeque<Message>>,
    /// The kind that was last given to the driver, so that each gets its
    /// turn.
    last: Option<String>,
    /// The kind of the message of which some parts went and not all. There
    /// is one at a time, so that the peer holds no more.
    in_parts: Option<String>,
    handed: VecDeque<Handed>,
    handed_bytes: usize,
    /// The bytes that wait of messages that want no answer.
    told: usize,
}

/// What came of the other end, and what it says that it got.
#[derive(Default)]
struct Coming {
    /// The bytes of whole frames, and of those that are not whole yet.
    whole: Each<u64>,
    arriving: Each<u64>,
    /// Since when there is more than the other end was told of.
    since: Option<u64>,
    /// The bytes of messages in parts that became whole since then.
    long: u64,
    /// What the other end said last that it got.
    theirs: Each<u64>,
    /// The frames that are not taken in yet.
    now: Each<Option<Arriving>>,
}

pub(super) struct Link {
    pub stage: Stage,
    pub binding: Binding,
    /// Which end this node is.
    pub end: End,
    /// Where its other end is, as far as the driver proved that.
    pub origin: Option<Origin>,
    pub since: u64,
    coming: Coming,
    /// What the driver is to do next. Dropped when the connection ends.
    out: Vec<Out>,
    lanes: Each<Lane>,
    /// How many messages and asks there were so far.
    messages: u64,
    asks: u64,
    /// The bytes given to the driver that the other end counts.
    handed: Each<u64>,
    underway: Each<VecDeque<Underway>>,
    /// How many answers of each kind the driver has not taken whole.
    answers: BTreeMap<String, usize>,
    pub sent: (u64, u64),
    pub received: (u64, u64),
}

fn long(size: usize) -> u64 {
    u64::try_from(size).unwrap_or(u64::MAX)
}

fn small(size: u64) -> usize {
    usize::try_from(size).unwrap_or(usize::MAX)
}

fn add(count: &mut (u64, u64), bytes: usize) {
    count.0 = count.0.saturating_add(1);
    count.1 = count
        .1
        .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
}

impl Link {
    pub(super) fn new(
        stage: Stage,
        binding: Binding,
        end: End,
        origin: Option<Origin>,
        since: u64,
    ) -> Self {
        Self {
            stage,
            binding,
            end,
            origin,
            since,
            coming: Coming::default(),
            out: Vec::new(),
            lanes: Each::default(),
            messages: 0,
            asks: 0,
            handed: Each::default(),
            underway: Each::default(),
            answers: BTreeMap::new(),
            sent: (0, 0),
            received: (0, 0),
        }
    }

    fn terms(&self) -> Option<&Terms> {
        match &self.stage {
            Stage::Open(open) => open.terms.as_ref(),
            Stage::Listening | Stage::Dialed(_) => None,
        }
    }

    pub(super) fn knows(&self, kind: &str) -> bool {
        self.terms().is_some_and(|terms| {
            terms
                .kinds
                .binary_search_by(|known| (**known).cmp(kind))
                .is_ok()
        })
    }

    /// The longest frame the peer takes. Before it said, none.
    pub(super) fn frame_bytes(&self) -> usize {
        self.terms().map_or(0, |terms| small(terms.frame_bytes))
    }

    pub(super) fn reply_bytes(&self) -> usize {
        let most = self.terms().map_or(0, |terms| small(terms.reply_bytes));
        most.min(self.reply_most())
    }

    /// The longest reply that goes in one frame.
    pub(super) fn reply_most(&self) -> usize {
        self.frame_bytes().saturating_sub(OVERHEAD)
    }

    /// The longest message the peer takes, whole or in parts.
    pub(super) fn whole_bytes(&self) -> usize {
        self.terms().map_or(0, |terms| {
            small(terms.whole_bytes).max(small(terms.frame_bytes))
        })
    }

    /// How many more asks of a kind may be open, when this node opens `most`.
    pub(super) fn room(&self, kind: &str, most: usize) -> usize {
        let theirs = self.terms().map_or(0, |terms| small(terms.asks));
        let open = match &self.stage {
            Stage::Open(open) => open.asked.get(kind).copied().unwrap_or(0),
            Stage::Listening | Stage::Dialed(_) => 0,
        };
        theirs.min(most).saturating_sub(open)
    }

    /// Tells the driver something, in order with the frames.
    pub(super) fn tell_driver(&mut self, out: Out) {
        self.out.push(out);
    }

    /// Gives a frame of the connection itself to the driver at once.
    pub(super) fn hand(&mut self, id: LinkId, frame: &Frame) {
        let bytes = frame.encode();
        if !matches!(frame, Frame::Hello(_) | Frame::Hearing(_)) {
            let handed = self.handed.of_mut(Channel::First);
            *handed = handed.saturating_add(long(bytes.len()));
        }
        self.hand_over(id, Channel::First, bytes, 0, None);
    }

    fn hand_over(
        &mut self,
        id: LinkId,
        channel: Channel,
        bytes: Vec<u8>,
        told: usize,
        answered: Option<(String, bool)>,
    ) {
        add(&mut self.sent, bytes.len());
        let lane = self.lanes.of_mut(channel);
        lane.handed_bytes = lane.handed_bytes.saturating_add(bytes.len());
        lane.handed.push_back(Handed {
            bytes: bytes.len(),
            told,
            answered,
        });
        self.out.push(Out::Send(id, channel, bytes));
    }

    /// Gives the driver a message, or a part of one, and notes how far that
    /// brings the channel.
    fn give(&mut self, id: LinkId, channel: Channel, given: Given) {
        let handed = self.handed.of_mut(channel);
        *handed = handed.saturating_add(long(given.bytes.len()));
        let upto = *handed;
        let underway = self.underway.of_mut(channel);
        if let Some(size) = given.begins {
            underway.push_back(Underway { size, upto: None });
        }
        if given.is_last_part
            && let Some(last) = underway.back_mut()
        {
            last.upto = Some(upto);
        }
        let (mut told, mut answered) = (0, None);
        if let Some((kind, what)) = given.ends {
            told = what.told();
            match what {
                Sent::Answer(_) => answered = Some((kind, true)),
                Sent::Reply(_) => answered = Some((kind, false)),
                Sent::Ask(ask) => {
                    let place = self.asks;
                    self.asks = place.saturating_add(1);
                    if let Stage::Open(open) = &mut self.stage
                        && let Some(pending) = open.pending.get_mut(&ask)
                    {
                        pending.left = Some(Left { place, upto });
                    }
                }
                Sent::Told(_) => {}
            }
        }
        self.hand_over(id, channel, given.bytes, told, answered);
    }

    /// Has a message of a kind wait for its turn on a channel.
    pub(super) fn put(&mut self, channel: Channel, kind: &str, bytes: Vec<u8>, what: Sent) {
        if matches!(what, Sent::Answer(_)) {
            let count = self.answers.entry(kind.to_owned()).or_default();
            *count = count.saturating_add(1);
        }
        let place = self.messages;
        self.messages = place.saturating_add(1);
        let lane = self.lanes.of_mut(channel);
        lane.told = lane.told.saturating_add(what.told());
        let queue = lane.queues.entry(kind.to_owned()).or_default();
        queue.push_back(Message {
            bytes,
            gone: 0,
            what,
            place,
        });
    }

    /// Puts `later` in place of every answer of a kind that waits, and at the
    /// end of every run of it, so that the other end asks again. Answers false
    /// when the driver has one already, or a part of one. Only the end of the
    /// connection stops those.
    pub(super) fn recall(&mut self, kind: &str) -> bool {
        for channel in Channel::ALL {
            let lane = self.lanes.of_mut(channel);
            if lane.in_parts.as_deref() == Some(kind)
                || lane
                    .handed
                    .iter()
                    .any(|frame| frame.answered.as_ref().is_some_and(|(of, _)| of == kind))
            {
                return false;
            }
            for message in lane.queues.get_mut(kind).into_iter().flatten() {
                if let Sent::Answer(id) = message.what {
                    let outcome = Outcome::Later(0);
                    message.bytes = Frame::Answer { id, outcome }.encode();
                }
            }
            if let Some(queue) = lane.queues.get_mut(kind) {
                queue.retain(|message| !matches!(message.what, Sent::Reply(_)));
                if queue.is_empty() {
                    lane.queues.remove(kind);
                }
            }
        }
        if kind == super::kind::WALK
            && let Stage::Open(open) = &mut self.stage
        {
            open.pace.forget();
            for (id, run) in std::mem::take(&mut open.runs) {
                let outcome = Outcome::Later(0);
                let frame = Frame::Answer { id, outcome }.encode();
                self.put(run.to.channel, kind, frame, Sent::Answer(id));
            }
        }
        true
    }

    /// Drops the replies to an ask that wait and of which nothing went yet, and
    /// has `last` come in place of the last one, if that waits too.
    pub(super) fn drop_replies(&mut self, ask: u64, last: &Frame) {
        for channel in Channel::ALL {
            let lane = self.lanes.of_mut(channel);
            for queue in lane.queues.values_mut() {
                queue.retain(|message| {
                    message.gone > 0 || !matches!(message.what, Sent::Reply(of) if of == ask)
                });
                for message in queue {
                    if message.gone == 0 && matches!(message.what, Sent::Answer(of) if of == ask) {
                        message.bytes = last.encode();
                    }
                }
            }
            lane.queues.retain(|_, queue| !queue.is_empty());
        }
    }

    /// Whether it is being answered, or asks or is asked something.
    pub(super) fn is_busy(&self) -> bool {
        let is_open = match &self.stage {
            Stage::Open(open) => {
                let is_partial = |channel| open.partial.of(channel).is_some();
                !open.pending.is_empty()
                    || !open.runs.is_empty()
                    || Channel::ALL.into_iter().any(is_partial)
            }
            Stage::Listening | Stage::Dialed(_) => false,
        };
        is_open || self.answers.values().any(|count| *count > 0)
    }

    /// The place of the oldest message in parts that is to begin and that the
    /// other end has no room for. It holds no more of them than it said, all
    /// channels together, and what left counts until it says that it came.
    ///
    /// No younger one may begin. That one would wait for ever if they took the
    /// room.
    fn first_without_room(&self, most: usize) -> Option<u64> {
        let all = Channel::ALL.into_iter();
        let mut underway = all
            .clone()
            .flat_map(|channel| self.underway.of(channel))
            .map(|one| one.size)
            .peekable();
        // Nothing is held there. Then any goes, since each was measured when it
        // was put here.
        underway.peek()?;
        let room = underway.fold(long(self.whole_bytes()), u64::saturating_sub);
        all.flat_map(|channel| self.lanes.of(channel).fronts())
            .filter(|message| message.is_to_begin(most) && long(message.bytes.len()) > room)
            .map(|message| message.place)
            .min()
    }

    /// Gives the driver what it has room for on each channel, from each kind
    /// in turn.
    pub(super) fn fill(&mut self, id: LinkId, ahead: usize) {
        // NOTE(ts): only short answers go to a peer that did not say yet how
        // long a frame may be.
        let frame = self
            .terms()
            .map_or(usize::MAX, |terms| small(terms.frame_bytes));
        let most = frame.min(ahead);
        for channel in Channel::ALL {
            while self.lanes.of(channel).has_some(ahead) {
                let until = self.first_without_room(most).unwrap_or(u64::MAX);
                let Some(given) = self.lanes.of_mut(channel).next(most, until) else {
                    break;
                };
                self.give(id, channel, given);
            }
        }
    }

    /// What the driver is to do, in order.
    pub(super) fn take_out(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.out)
    }

    pub(super) fn taken(&mut self, channel: Channel) {
        let lane = self.lanes.of_mut(channel);
        if let Some(frame) = lane.handed.pop_front() {
            lane.handed_bytes = lane.handed_bytes.saturating_sub(frame.bytes);
            lane.told = lane.told.saturating_sub(frame.told);
            if let Some((kind, true)) = frame.answered
                && let Some(count) = self.answers.get_mut(&kind)
            {
                *count = count.saturating_sub(1);
            }
        }
    }

    pub(super) const fn told(&self, channel: Channel) -> usize {
        self.lanes.of(channel).told
    }

    /// The asks of a kind that are not answered to their end, as far as the
    /// driver took the answers.
    pub(super) fn answers(&self, kind: &str) -> usize {
        let runs = match &self.stage {
            Stage::Open(open) if kind == super::kind::WALK => open.runs.len(),
            _ => 0,
        };
        let answers = self.answers.get(kind).copied().unwrap_or(0);
        answers.saturating_add(runs)
    }

    /// The ask whose turn it is: one with a reply that is worked on, or one whose
    /// channel has less than `ahead` bytes that the driver did not take. Of those
    /// none while the peer has not taken what went before, as [`Pace`] has it.
    pub(super) fn next_run(&self, ahead: usize, most: u64) -> Option<u64> {
        let Stage::Open(open) = &self.stage else {
            return None;
        };
        let whole = self.whole_bytes();
        let is_ready = |run: &Run| {
            let next = run.to.space.saturating_add(OVERHEAD);
            // NOTE(ts): room is looked for before a reply is begun. One more
            // than that is made anyhow.
            matches!(run.turn, Turn::Reply(_))
                || self.lanes.of(run.to.channel).waiting() < ahead
                    && open.pace.has_room(most, next, whole)
        };
        let ready = open.runs.iter().filter(|(_, run)| is_ready(run));
        let mut ready = ready.map(|(id, _)| *id);
        let first = ready.clone().next();
        ready.find(|id| Some(*id) > open.ran).or(first)
    }

    pub(super) fn count(&mut self, bytes: usize) {
        add(&mut self.received, bytes);
    }

    /// Notes that so much came on a channel: a whole frame, or as much as
    /// there is of the one that is arriving.
    pub(super) fn came(&mut self, channel: Channel, bytes: usize, is_whole: bool, now: u64) {
        let bytes = long(bytes);
        let coming = &mut self.coming;
        if is_whole {
            let whole = coming.whole.of_mut(channel);
            *whole = whole.saturating_add(bytes);
            self.is_gone(channel);
        } else {
            *coming.arriving.of_mut(channel) = bytes;
            self.is_here(channel, now);
        }
        self.coming.since.get_or_insert(now);
    }

    /// Something of a frame is here that nobody can say yet what it is.
    pub(super) fn is_here(&mut self, channel: Channel, now: u64) {
        let arriving = self.coming.now.of_mut(channel);
        let began = arriving.map_or(now, |arriving| arriving.began);
        *arriving = Some(Arriving { began, last: now });
    }

    /// The frame that was here on a channel is taken in.
    pub(super) const fn is_gone(&mut self, channel: Channel) {
        *self.coming.now.of_mut(channel) = None;
        *self.coming.arriving.of_mut(channel) = 0;
    }

    /// The other end says how much came. It counts for an ask when that is
    /// more of what this node sent up to the end of the ask on its channel.
    /// So a peer that owes an answer can put it off with this for no longer
    /// than there is something on its way. One that says more than was sent
    /// puts it off once.
    pub(super) fn is_heard(&mut self, came: &Each<u64>, now: u64) {
        for channel in Channel::ALL {
            let (said, before) = (*came.of(channel), *self.coming.theirs.of(channel));
            if said <= before {
                continue;
            }
            *self.coming.theirs.of_mut(channel) = said;
            let underway = self.underway.of_mut(channel);
            while underway
                .front()
                .is_some_and(|one| one.upto.is_some_and(|upto| upto <= said))
            {
                underway.pop_front();
            }
            if let Stage::Open(open) = &mut self.stage {
                for pending in open.pending.values_mut() {
                    if pending.channel == channel
                        && pending.left.is_none_or(|left| left.upto > before)
                    {
                        pending.at = now;
                    }
                }
            }
        }
    }

    /// Whether an ask came no nearer to its answer for `limit`. A frame that
    /// is here in part, or waits for its turn, may be the answer. So may only
    /// one that began in time, or one after the other would put it off.
    pub(super) fn is_late(&self, now: u64, limit: u64) -> bool {
        let Stage::Open(open) = &self.stage else {
            return false;
        };
        open.pending.values().any(|pending| {
            let end = pending.at.saturating_add(limit);
            let is_coming = Channel::ALL.into_iter().any(|channel| {
                self.coming.now.of(channel).is_some_and(|arriving| {
                    arriving.began < end && now.saturating_sub(arriving.last) < limit
                })
            });
            now >= end && !is_coming
        })
    }

    /// A message in parts became whole here. Answers whether the other end is
    /// to be told at once, since it may wait for the room.
    pub(super) fn is_whole(&mut self, size: usize, most: usize) -> bool {
        self.coming.long = self.coming.long.saturating_add(long(size));
        let is_told_in_time = self.terms().is_some_and(|terms| terms.answer_ms < u64::MAX);
        let share = long(most).checked_div(8).unwrap_or(0);
        !is_told_in_time || self.coming.long >= share
    }

    /// Whether something came long enough ago that the other end is to be
    /// told.
    pub(super) fn is_unsaid(&self, now: u64) -> bool {
        let waits = self
            .terms()
            .and_then(|terms| terms.answer_ms.checked_div(4));
        let since = self.coming.since;
        since
            .zip(waits)
            .is_some_and(|(since, waits)| now.saturating_sub(since) >= waits.max(1))
    }

    /// Tells the other end what came.
    pub(super) fn say_what_came(&mut self, id: LinkId) {
        self.coming.since = None;
        self.coming.long = 0;
        let came = Each::make(|channel| {
            let whole = *self.coming.whole.of(channel);
            whole.saturating_add(*self.coming.arriving.of(channel))
        });
        self.hand(id, &Frame::Hearing(came));
    }
}

impl Message {
    /// Whether it goes in parts and none of them went yet.
    const fn is_to_begin(&self, most: usize) -> bool {
        self.gone == 0 && self.bytes.len() > most
    }
}

impl Lane {
    /// The oldest message of each kind.
    fn fronts(&self) -> impl Iterator<Item = &Message> {
        self.queues.values().filter_map(VecDeque::front)
    }

    /// The bytes that wait here and at the driver.
    fn waiting(&self) -> usize {
        let queued = self.queues.values().flatten();
        queued.fold(self.handed_bytes, |sum, message| {
            sum.saturating_add(message.bytes.len().saturating_sub(message.gone))
        })
    }

    /// Whether something waits and the driver has less than `ahead` bytes.
    fn has_some(&self, ahead: usize) -> bool {
        self.handed_bytes < ahead && !self.queues.is_empty()
    }

    /// The next frame for the driver, from each kind in turn. A message in
    /// parts begins when it is the oldest of all kinds. So an answer waits for
    /// those that were there before it, and for short ones. It begins only when
    /// its place is before `until`.
    fn next(&mut self, most: usize, until: u64) -> Option<Given> {
        let oldest = self.fronts().map(|message| message.place).min();
        let is_free = self.in_parts.is_none();
        let is_ready = |(_, queue): &(&String, &VecDeque<Message>)| {
            queue.front().is_some_and(|message| {
                !message.is_to_begin(most)
                    || is_free && oldest == Some(message.place) && message.place < until
            })
        };
        let mut ready = self.queues.iter().filter(is_ready);
        let first = ready.clone().next();
        let next = ready.find(|(kind, _)| Some(*kind) > self.last.as_ref());
        let kind = next.or(first).map(|(kind, _)| kind.clone())?;
        self.last = Some(kind.clone());
        self.take(kind, most)
    }

    /// The next message of a kind, or a part of it when it is longer than
    /// `most`.
    fn take(&mut self, kind: String, most: usize) -> Option<Given> {
        let message = self.queues.get_mut(&kind)?.front_mut()?;
        let size = message.bytes.len();
        if message.gone == 0 && size <= most {
            let message = self.pop(&kind)?;
            return Some(Given {
                bytes: message.bytes,
                ends: Some((kind, message.what)),
                begins: None,
                is_last_part: false,
            });
        }
        let from = message.gone;
        let to = from
            .saturating_add(most.saturating_sub(OVERHEAD).max(1))
            .min(size);
        message.gone = to;
        let left = size.saturating_sub(to);
        let bytes = Frame::Part {
            left: long(left),
            bytes: message.bytes.get(from..to).unwrap_or_default().to_vec(),
        }
        .encode();
        let ends = if left > 0 {
            self.in_parts = Some(kind);
            None
        } else {
            self.in_parts = None;
            let message = self.pop(&kind)?;
            Some((kind, message.what))
        };
        Some(Given {
            bytes,
            begins: (from == 0).then(|| long(size)),
            is_last_part: ends.is_some(),
            ends,
        })
    }

    fn pop(&mut self, kind: &str) -> Option<Message> {
        let queue = self.queues.get_mut(kind)?;
        let message = queue.pop_front();
        if queue.is_empty() {
            self.queues.remove(kind);
        }
        message
    }
}
