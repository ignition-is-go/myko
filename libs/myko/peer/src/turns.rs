//! Whose turn it is on the thread that owns the node.

use std::collections::{BTreeSet, VecDeque};

use crate::{hub::LinkId, options::Shares};

/// Who may make whom wait. See [`Shares`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// A peer that is named or may read something, or a connection from where
    /// a named peer is known to come from.
    Named,
    /// Any other connection that proved no key yet.
    Proving,
    /// A peer that proved a key, is not named and may read nothing.
    Guest,
}

/// The connections of one class that have something to do, in the order in
/// which they came to it.
#[derive(Debug, Default)]
struct Queue {
    share: u32,
    waiting: VecDeque<LinkId>,
    /// The time this class had, longer the smaller its share is.
    had: u128,
}

/// What a share of 1 counts for a nanosecond.
const WHOLE: u128 = 1 << 32;

/// Shares the time of one thread between the classes, and in each class
/// between the connections.
///
/// The class that had the least for its share goes next. So none waits until
/// another has nothing more to do, and one that did nothing for long saved
/// nothing up. In a class whoever waits longest goes first, and a connection
/// is in the queue once at the most. So one that sends much waits for all of
/// its class before it is heard again.
#[derive(Debug)]
pub struct Turns {
    named: Queue,
    proving: Queue,
    guests: Queue,
    queued: BTreeSet<LinkId>,
    /// What the class whose turn was last had before it.
    clock: u128,
}

impl Turns {
    #[must_use]
    pub fn new(shares: &Shares) -> Self {
        let queue = |share| Queue {
            share,
            ..Queue::default()
        };
        Self {
            named: queue(shares.named),
            proving: queue(shares.proving),
            guests: queue(shares.guests),
            queued: BTreeSet::new(),
            clock: 0,
        }
    }

    const fn of(&mut self, class: Class) -> &mut Queue {
        match class {
            Class::Named => &mut self.named,
            Class::Proving => &mut self.proving,
            Class::Guest => &mut self.guests,
        }
    }

    /// A connection has something to do. It keeps its place when it waits
    /// already.
    pub fn wait(&mut self, class: Class, link: LinkId) {
        if !self.queued.insert(link) {
            return;
        }
        let clock = self.clock;
        let queue = self.of(class);
        if queue.waiting.is_empty() {
            queue.had = queue.had.max(clock);
        }
        queue.waiting.push_back(link);
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.queued.is_empty()
    }

    /// Whose turn it is. Whoever serves it says with [`Turns::took`] how long
    /// that took.
    pub fn take_turn(&mut self) -> Option<(Class, LinkId)> {
        let queues = [
            (Class::Named, &self.named),
            (Class::Proving, &self.proving),
            (Class::Guest, &self.guests),
        ];
        let ready = queues
            .into_iter()
            .filter(|(_, queue)| !queue.waiting.is_empty());
        let (class, _) = ready.min_by_key(|(_, queue)| (queue.share > 0, queue.had))?;
        let queue = self.of(class);
        let (had, is_limited) = (queue.had, queue.share > 0);
        let link = queue.waiting.pop_front()?;
        if is_limited {
            self.clock = self.clock.max(had);
        }
        self.queued.remove(&link);
        Some((class, link))
    }

    /// Counts what a turn of this class cost, in nanoseconds.
    pub fn took(&mut self, class: Class, nanos: u64) {
        let queue = self.of(class);
        let whole = u128::from(nanos.max(1)).saturating_mul(WHOLE);
        if let Some(cost) = whole.checked_div(u128::from(queue.share)) {
            queue.had = queue.had.saturating_add(cost);
        }
    }
}
