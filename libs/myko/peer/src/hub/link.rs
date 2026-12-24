//! One connection, as the hub sees it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use myko_entry::{Part, PublicKey, Root};
use myko_node::Walk;

use super::{LinkId, Origin, Out};
use crate::{
    frame::{Binding, End, Frame, Front, OVERHEAD, Terms},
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
    /// The roots it told of.
    News(Vec<Root>),
    Program,
}

pub(super) struct Pending {
    pub what: Awaited,
    pub kind: String,
    /// When it was asked, or when a part of its answer came last.
    pub at: u64,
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
    /// When the last one started.
    pub started: u64,
    /// The bytes and the limit that the program was last told of.
    pub stuck: Option<(u64, u64)>,
}

impl Course {
    /// A walk brought nothing. After many in a row the next one waits,
    /// longer each time.
    pub(super) fn brought_nothing(&mut self, now: u64, patience: Patience) {
        self.empty = self.empty.saturating_add(1);
        let beyond = self.empty.saturating_sub(patience.free);
        if beyond > 0 {
            self.wait(now, patience.wait(beyond, 0));
        }
    }

    /// The peer refused an ask, or said to come later than after `said`
    /// milliseconds.
    pub(super) fn was_refused(&mut self, now: u64, said: u64, patience: Patience) {
        self.refused = self.refused.saturating_add(1);
        self.wait(now, patience.wait(self.refused, said));
    }

    /// Whether there is something to ask now, if the peer may be asked.
    pub(super) fn is_ready(&self, now: u64) -> bool {
        let has_more = match &self.running {
            Some(running) => running.again,
            None => self.due,
        };
        has_more && self.after <= now && !self.barred
    }

    fn wait(&mut self, now: u64, wait: u64) {
        self.after = self.after.max(now.saturating_add(wait));
    }
}

pub(super) struct Running {
    pub walk: Walk,
    /// [`super::Hub::wants`] when it started.
    pub wants: u64,
    /// Whether it brought anything.
    pub got: bool,
    /// The peer said `later`, so its last ask is to be asked again. A walk
    /// that began anew each time would never get past the asks that fit
    /// into one time limit.
    pub again: bool,
}

/// A message of which parts came and more are to come.
pub(super) struct Partial {
    pub bytes: Vec<u8>,
    pub left: u64,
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
    pub partial: Option<Partial>,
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
}

impl Open {
    pub(super) const fn new(key: PublicKey, run: [u8; 16]) -> Self {
        Self {
            key,
            run,
            terms: None,
            ours: None,
            next: 0,
            pending: BTreeMap::new(),
            asked: BTreeMap::new(),
            partial: None,
            reads: BTreeMap::new(),
            sure: BTreeMap::new(),
            news: BTreeMap::new(),
            quiet: 0,
            refused: 0,
            told: BTreeMap::new(),
            heard: BTreeMap::new(),
            courses: BTreeMap::new(),
            last: None,
        }
    }

    /// Notes an ask and gives it its number.
    pub(super) fn note_ask(&mut self, kind: &str, what: Awaited, at: u64) -> u64 {
        let ask = self.next;
        self.next = self.next.wrapping_add(1);
        let kind = kind.to_owned();
        let count = self.asked.entry(kind.clone()).or_default();
        *count = count.saturating_add(1);
        self.pending.insert(ask, Pending { what, kind, at });
        ask
    }

    /// Takes an ask off the list. `None` when it was answered before, or
    /// never asked.
    pub(super) fn take_ask(&mut self, ask: u64) -> Option<Awaited> {
        let Pending { what, kind, .. } = self.pending.remove(&ask)?;
        if let Some(count) = self.asked.get_mut(&kind) {
            *count = count.saturating_sub(1);
        }
        Some(what)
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
    /// The ask it answers.
    answers: Option<u64>,
    /// What counts towards the messages that want no answer.
    told: usize,
}

/// A frame that the driver has and has not taken yet.
struct Handed {
    bytes: usize,
    told: usize,
    /// The kind of the answer that is whole with it.
    answered: Option<String>,
}

pub(super) struct Link {
    pub stage: Stage,
    pub binding: Binding,
    /// Which end this node is.
    pub end: End,
    /// Where its other end is, as far as the driver proved that.
    pub origin: Option<Origin>,
    pub since: u64,
    /// What the driver is to do next. Dropped when the connection ends.
    out: Vec<Out>,
    queues: BTreeMap<String, VecDeque<Message>>,
    /// The kind that was last given to the driver, so that each gets its
    /// turn.
    last: Option<String>,
    /// The kind of the message of which some parts went and not all. There
    /// is one at a time, so that the peer holds no more.
    in_parts: Option<String>,
    handed: VecDeque<Handed>,
    handed_bytes: usize,
    /// How many answers of each kind the driver has not taken whole.
    answers: BTreeMap<String, usize>,
    /// The bytes that wait of messages that want no answer.
    pub told: usize,
    pub sent: (u64, u64),
    pub received: (u64, u64),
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
    pub(super) const fn new(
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
            out: Vec::new(),
            queues: BTreeMap::new(),
            last: None,
            in_parts: None,
            handed: VecDeque::new(),
            handed_bytes: 0,
            answers: BTreeMap::new(),
            told: 0,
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
        self.terms()
            .is_some_and(|terms| terms.kinds.iter().any(|known| known == kind))
    }

    /// The longest frame the peer takes. Before it said, none.
    pub(super) fn frame_bytes(&self) -> usize {
        self.terms().map_or(0, |terms| small(terms.frame_bytes))
    }

    pub(super) fn reply_bytes(&self) -> usize {
        self.terms().map_or(0, |terms| {
            small(terms.reply_bytes).min(small(terms.frame_bytes).saturating_sub(OVERHEAD))
        })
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
        self.hand_over(id, frame.encode(), 0, None);
    }

    fn hand_over(&mut self, id: LinkId, bytes: Vec<u8>, told: usize, answered: Option<String>) {
        add(&mut self.sent, bytes.len());
        self.handed_bytes = self.handed_bytes.saturating_add(bytes.len());
        self.handed.push_back(Handed {
            bytes: bytes.len(),
            told,
            answered,
        });
        self.out.push(Out::Send(id, bytes));
    }

    /// Has a message of a kind wait for its turn. `answers` is the ask it
    /// answers.
    pub(super) fn put(&mut self, kind: &str, bytes: Vec<u8>, answers: Option<u64>, told: usize) {
        if answers.is_some() {
            let count = self.answers.entry(kind.to_owned()).or_default();
            *count = count.saturating_add(1);
        }
        self.told = self.told.saturating_add(told);
        let queue = self.queues.entry(kind.to_owned()).or_default();
        queue.push_back(Message {
            bytes,
            gone: 0,
            answers,
            told,
        });
    }

    /// Gives the driver what it has room for, from each kind in turn.
    pub(super) fn fill(&mut self, id: LinkId, ahead: usize) {
        // NOTE(ts): only short answers go to a peer that did not say yet how
        // long a frame may be.
        let frame = self
            .terms()
            .map_or(usize::MAX, |terms| small(terms.frame_bytes));
        let most = frame.min(ahead);
        while self.handed_bytes < ahead {
            let in_parts = self.in_parts.as_ref();
            let is_ready = |(kind, queue): &(&String, &VecDeque<Message>)| {
                let size = queue.front().map(|message| message.bytes.len());
                in_parts.is_none_or(|other| other == *kind || size.is_some_and(|size| size <= most))
            };
            let mut ready = self.queues.iter().filter(is_ready);
            let first = ready.clone().next();
            let next = ready.find(|(kind, _)| Some(*kind) > self.last.as_ref());
            let Some(kind) = next.or(first).map(|(kind, _)| kind.clone()) else {
                return;
            };
            self.last = Some(kind.clone());
            self.hand_next(id, kind, most);
        }
    }

    /// Gives the driver the next message of a kind, or a part of it when it
    /// is longer than `most`.
    fn hand_next(&mut self, id: LinkId, kind: String, most: usize) {
        let Some(message) = self
            .queues
            .get_mut(&kind)
            .and_then(|queue| queue.front_mut())
        else {
            return;
        };
        let size = message.bytes.len();
        let mut part = None;
        if message.gone > 0 || size > most {
            let from = message.gone;
            let to = from
                .saturating_add(most.saturating_sub(OVERHEAD).max(1))
                .min(size);
            message.gone = to;
            let left = size.saturating_sub(to);
            let bytes = Frame::Part {
                answers: message.answers,
                left: u64::try_from(left).unwrap_or(u64::MAX),
                bytes: message.bytes.get(from..to).unwrap_or_default().to_vec(),
            }
            .encode();
            if left > 0 {
                self.in_parts = Some(kind);
                return self.hand_over(id, bytes, 0, None);
            }
            self.in_parts = None;
            part = Some(bytes);
        }
        if let Some(message) = self.pop(&kind) {
            let answered = message.answers.map(|_| kind);
            self.hand_over(id, part.unwrap_or(message.bytes), message.told, answered);
        }
    }

    fn pop(&mut self, kind: &str) -> Option<Message> {
        let queue = self.queues.get_mut(kind)?;
        let message = queue.pop_front();
        if queue.is_empty() {
            self.queues.remove(kind);
        }
        message
    }

    /// What the driver is to do, in order.
    pub(super) fn take_out(&mut self) -> Vec<Out> {
        std::mem::take(&mut self.out)
    }

    pub(super) fn taken(&mut self) {
        if let Some(frame) = self.handed.pop_front() {
            self.handed_bytes = self.handed_bytes.saturating_sub(frame.bytes);
            self.told = self.told.saturating_sub(frame.told);
            if let Some(kind) = frame.answered
                && let Some(count) = self.answers.get_mut(&kind)
            {
                *count = count.saturating_sub(1);
            }
        }
    }

    /// The answers of a kind that the driver has not taken yet.
    pub(super) fn answers(&self, kind: &str) -> usize {
        self.answers.get(kind).copied().unwrap_or(0)
    }

    pub(super) fn count(&mut self, bytes: usize) {
        add(&mut self.received, bytes);
    }
}
