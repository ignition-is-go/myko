//! One connection, as the hub sees it.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use myko_entry::{Part, PublicKey, Root};
use myko_node::Walk;

use super::Origin;
use crate::frame::{Binding, End, Front, OVERHEAD, Terms};

/// The first wait after walks that brought nothing, in milliseconds.
const FIRST_LULL: u64 = 10;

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
    /// When the last one started.
    pub started: u64,
    /// The bytes and the limit that the program was last told of.
    pub stuck: Option<(u64, u64)>,
}

impl Course {
    /// There may be something to ask for. After walks that brought nothing
    /// the next one waits, longer each time and `most` milliseconds at the
    /// most.
    pub(super) fn look(&mut self, now: u64, after: u32, most: u64) {
        if let Some(beyond) = self.empty.checked_sub(after)
            && !self.due
        {
            let wait = 1_u64
                .checked_shl(beyond)
                .unwrap_or(u64::MAX)
                .saturating_mul(FIRST_LULL);
            self.after = now.saturating_add(wait.min(most));
        }
        self.due = true;
    }
}

pub(super) struct Running {
    pub walk: Walk,
    /// [`super::Hub::wants`] when it started.
    pub wants: u64,
    /// Whether it brought anything.
    pub got: bool,
    /// Whether the last reply did not.
    pub idle: bool,
    /// [`super::Hub::changes`] of the root when it last asked.
    pub asked: u64,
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
    /// What it may read of each root, by the statements held here.
    pub reads: BTreeMap<Root, Vec<Part>>,
    /// The parts of what it may read of a root that this node was sure of
    /// when it last answered or told it something. Only for a peer that may
    /// not read all.
    pub sure: BTreeMap<Root, BTreeSet<Part>>,
    /// The roots it is still to hear of, each with whether an entry changed.
    pub news: BTreeMap<Root, bool>,
    /// No news before this moment, since the peer said so.
    pub quiet: u64,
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
            reads: BTreeMap::new(),
            sure: BTreeMap::new(),
            news: BTreeMap::new(),
            quiet: 0,
            told: BTreeMap::new(),
            heard: BTreeMap::new(),
            courses: BTreeMap::new(),
            last: None,
        }
    }

    pub(super) fn has_news_out(&self) -> bool {
        self.pending
            .values()
            .any(|pending| matches!(pending.what, Awaited::News(_)))
    }

    /// The next root to walk, after the last one in turn.
    pub(super) fn next_course(&self, now: u64, may: &BTreeSet<Root>) -> Option<Root> {
        let is_ready = |(root, course): &(&Root, &Course)| {
            course.due && course.running.is_none() && course.after <= now && may.contains(*root)
        };
        let past = |(root, _): &(&Root, &Course)| Some(**root) > self.last;
        let mut ready = self.courses.iter().filter(is_ready);
        let first = ready.clone().next();
        ready.find(past).or(first).map(|(root, _)| *root)
    }
}

/// A frame that the driver has not taken yet.
struct Waiting {
    is_answer: bool,
    told: usize,
}

pub(super) struct Link {
    pub stage: Stage,
    pub binding: Binding,
    /// Which end this node is.
    pub end: End,
    /// Where its other end is, as far as the driver proved that.
    pub origin: Option<Origin>,
    pub since: u64,
    waiting: VecDeque<Waiting>,
    /// The bytes that wait of messages that want no answer.
    pub told: usize,
    pub sent: (u64, u64),
    pub received: (u64, u64),
}

/// Whether a body of `size` goes in a frame of `most` bytes.
pub(super) const fn fits(size: usize, most: usize) -> bool {
    size.saturating_add(OVERHEAD) <= most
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
            waiting: VecDeque::new(),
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

    pub(super) fn takes(&self, size: usize) -> bool {
        fits(size, self.frame_bytes())
    }

    /// How many more asks may be open, when this node opens `most`.
    pub(super) fn room(&self, most: usize) -> usize {
        let theirs = self.terms().map_or(0, |terms| small(terms.asks));
        let open = match &self.stage {
            Stage::Open(open) => open.pending.len(),
            Stage::Listening | Stage::Dialed(_) => 0,
        };
        theirs.min(most).saturating_sub(open)
    }

    pub(super) fn put(&mut self, is_answer: bool, told: usize, bytes: usize) {
        self.told = self.told.saturating_add(told);
        self.waiting.push_back(Waiting { is_answer, told });
        add(&mut self.sent, bytes);
    }

    pub(super) fn taken(&mut self) {
        if let Some(frame) = self.waiting.pop_front() {
            self.told = self.told.saturating_sub(frame.told);
        }
    }

    /// The answers that the driver has not taken yet.
    pub(super) fn answers(&self) -> usize {
        self.waiting.iter().filter(|frame| frame.is_answer).count()
    }

    pub(super) fn count(&mut self, bytes: usize) {
        add(&mut self.received, bytes);
    }
}
