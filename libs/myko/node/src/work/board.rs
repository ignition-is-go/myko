//! What one node knows about one work list, and when its turn comes.
//!
//! The board is told what changed and what time it is, and answers with the
//! work to start. It reads no clock and touches no node, so the same changes
//! at the same times always give the same answers.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    num::NonZeroUsize,
    sync::Arc,
    time::Duration,
};

use myko_federation::{Candidate, Line, NodeId};
use tokio::time::Instant;

/// How long a node waits for the candidates ahead of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkPace {
    /// How long each candidate ahead in the line is given to claim an item
    /// before the next one takes it.
    pub step_in: Duration,
    /// How long a claim another node made is trusted, counted on this node's
    /// clock from when this node saw the claim. Nothing renews a claim, so
    /// work that takes longer than this is started again by the next in line.
    pub claim_expiry: Duration,
    /// How many items this node works on at once. An item waiting for a free
    /// worker is not claimed, so the next in line takes it after `step_in`.
    pub parallel: NonZeroUsize,
}

impl WorkPace {
    /// Trusts a claim for as long as it gives a candidate to make one.
    #[must_use]
    pub fn every(step_in: Duration) -> Self {
        Self {
            step_in,
            claim_expiry: step_in,
            parallel: std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        }
    }
}

impl Default for WorkPace {
    fn default() -> Self {
        Self::every(Duration::from_secs(5))
    }
}

/// How one attempt at an item ended on this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// This node saved the result.
    Saved,
    /// The item left the list while this node worked, so what it made was
    /// thrown away unsaved.
    Dropped,
    /// The work or the save failed here. This node leaves the item to the
    /// next in line.
    Failed(String),
}

/// One row of the list: an item that lacks its result under one anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub key: Arc<str>,
    pub anchor: Arc<str>,
    pub item: Arc<str>,
}

/// A claim on an item, as held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub node: NodeId,
    pub resource: Arc<str>,
}

/// Something the board is told.
#[derive(Debug)]
pub enum Signal {
    Listed {
        row: Row,
        /// The claim held on the item when the row appeared.
        claim: Option<Holder>,
    },
    Unlisted(Row),
    Offered {
        id: Arc<str>,
        anchor: Arc<str>,
        candidate: Candidate,
    },
    Withdrawn {
        id: Arc<str>,
        anchor: Arc<str>,
    },
    Claimed {
        item: Arc<str>,
        holder: Holder,
    },
    Released {
        item: Arc<str>,
    },
    Finished {
        item: Arc<str>,
        outcome: Outcome,
    },
}

/// Work for this node to claim and do now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub item: Arc<str>,
    pub resource: Arc<str>,
    /// The rows that list the item, any of which still being there means the
    /// result is still wanted.
    pub rows: Vec<Arc<str>>,
}

/// What this node waits on for an item, and since when by its own clock.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Clock {
    /// Nobody claimed the item. Counted from when this node saw the row.
    Listed { seen: Instant },
    /// A node claimed it. Counted from when this node saw that claim.
    Claimed {
        holder: Holder,
        seen: Instant,
        /// The nodes whose claims this node saw replaced. They had their
        /// turn, so they are not waited for again.
        passed: BTreeSet<NodeId>,
    },
}

/// Where this node is with an item.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stage {
    /// This node offered nothing on any anchor that lists the item.
    Bystander,
    /// Candidates ahead have until `due`.
    Waiting { due: Instant, resource: Arc<str> },
    /// This node's turn came and every worker is busy.
    Ready { resource: Arc<str> },
    /// Claimed here and being done.
    Working,
    /// This node made its attempt and will not make another while the item
    /// stays listed.
    Settled,
}

#[derive(Debug)]
struct Missing {
    /// The anchor of each row that lists the item.
    rows: BTreeMap<Arc<str>, Arc<str>>,
    clock: Clock,
    stage: Stage,
}

#[derive(Debug, Default)]
struct Anchor {
    offers: BTreeMap<Arc<str>, Candidate>,
    items: BTreeSet<Arc<str>>,
}

#[derive(Debug)]
pub struct Board {
    me: NodeId,
    pace: WorkPace,
    anchors: HashMap<Arc<str>, Anchor>,
    missing: HashMap<Arc<str>, Missing>,
    /// When each waiting item comes due, soonest first.
    due: BTreeSet<(Instant, Arc<str>)>,
    /// Items whose turn came, in the order it came. An entry whose item is
    /// no longer [`Stage::Ready`] is skipped.
    ready: VecDeque<Arc<str>>,
    working: usize,
}

impl Board {
    #[must_use]
    pub fn new(me: NodeId, pace: WorkPace) -> Self {
        Self {
            me,
            pace,
            anchors: HashMap::new(),
            missing: HashMap::new(),
            due: BTreeSet::new(),
            ready: VecDeque::new(),
            working: 0,
        }
    }

    /// Returns when the board next needs to be woken with nothing to tell it.
    #[must_use]
    pub fn next_due(&self) -> Option<Instant> {
        self.due.first().map(|(due, _)| *due)
    }

    /// Takes in one change. Call [`Self::start`] afterwards.
    pub fn tell(&mut self, signal: Signal, now: Instant) {
        match signal {
            Signal::Listed { row, claim } => self.listed(row, claim, now),
            Signal::Unlisted(row) => self.unlisted(&row, now),
            Signal::Offered {
                id,
                anchor,
                candidate,
            } => {
                self.anchors
                    .entry(Arc::clone(&anchor))
                    .or_default()
                    .offers
                    .insert(id, candidate);
                self.rerank(&anchor, now);
            }
            Signal::Withdrawn { id, anchor } => {
                if let Some(known) = self.anchors.get_mut(&anchor) {
                    known.offers.remove(&id);
                }
                self.rerank(&anchor, now);
                self.forget_if_empty(&anchor);
            }
            Signal::Claimed { item, holder } => {
                let Some(missing) = self.missing.get_mut(&item) else {
                    return;
                };
                let passed = match &mut missing.clock {
                    // NOTE(ts): a claim seen again keeps the time it was first
                    // seen, or a repeated delivery would keep it alive for ever.
                    Clock::Claimed { holder: known, .. } if known == &holder => return,
                    Clock::Claimed {
                        holder: replaced,
                        passed,
                        ..
                    } => {
                        passed.insert(replaced.node);
                        std::mem::take(passed)
                    }
                    Clock::Listed { .. } => BTreeSet::new(),
                };
                missing.clock = Clock::Claimed {
                    holder,
                    seen: now,
                    passed,
                };
                self.place(&item, now);
            }
            Signal::Released { item } => {
                if let Some(missing) = self.missing.get_mut(&item) {
                    missing.clock = Clock::Listed { seen: now };
                    self.place(&item, now);
                }
            }
            Signal::Finished { item, .. } => {
                self.working = self.working.saturating_sub(1);
                if let Some(missing) = self.missing.get_mut(&item) {
                    missing.stage = Stage::Settled;
                }
            }
        }
    }

    /// Returns the work to start at `now`: every item whose turn came, as far
    /// as workers are free.
    pub fn start(&mut self, now: Instant) -> Vec<Start> {
        while let Some((due, item)) = self.due.first().cloned() {
            if due > now {
                break;
            }
            self.due.remove(&(due, Arc::clone(&item)));
            if let Some(missing) = self.missing.get_mut(&item)
                && let Stage::Waiting { resource, .. } = &missing.stage
            {
                missing.stage = Stage::Ready {
                    resource: Arc::clone(resource),
                };
                self.ready.push_back(item);
            }
        }
        let mut started = Vec::new();
        while self.working < self.pace.parallel.get() {
            let Some(item) = self.ready.pop_front() else {
                break;
            };
            let Some(missing) = self.missing.get_mut(&item) else {
                continue;
            };
            let Stage::Ready { resource } = &missing.stage else {
                continue;
            };
            started.push(Start {
                item: Arc::clone(&item),
                resource: Arc::clone(resource),
                rows: missing.rows.keys().cloned().collect(),
            });
            missing.stage = Stage::Working;
            self.working = self.working.saturating_add(1);
        }
        started
    }

    fn listed(&mut self, row: Row, claim: Option<Holder>, now: Instant) {
        self.anchors
            .entry(Arc::clone(&row.anchor))
            .or_default()
            .items
            .insert(Arc::clone(&row.item));
        self.missing
            .entry(Arc::clone(&row.item))
            .or_insert_with(|| Missing {
                rows: BTreeMap::new(),
                clock: claim.map_or(Clock::Listed { seen: now }, |holder| Clock::Claimed {
                    holder,
                    seen: now,
                    passed: BTreeSet::new(),
                }),
                stage: Stage::Bystander,
            })
            .rows
            .insert(row.key, row.anchor);
        self.place(&row.item, now);
    }

    fn unlisted(&mut self, row: &Row, now: Instant) {
        let Some(missing) = self.missing.get_mut(&row.item) else {
            return;
        };
        missing.rows.remove(&row.key);
        let still_under_anchor = missing.rows.values().any(|anchor| anchor == &row.anchor);
        let gone = missing.rows.is_empty();
        if !still_under_anchor {
            if let Some(anchor) = self.anchors.get_mut(&row.anchor) {
                anchor.items.remove(&row.item);
            }
            self.forget_if_empty(&row.anchor);
        }
        if gone {
            if let Some(Missing {
                stage: Stage::Waiting { due, .. },
                ..
            }) = self.missing.remove(&row.item)
            {
                self.due.remove(&(due, Arc::clone(&row.item)));
            }
        } else {
            self.place(&row.item, now);
        }
    }

    fn forget_if_empty(&mut self, anchor: &Arc<str>) {
        if self
            .anchors
            .get(anchor)
            .is_some_and(|known| known.offers.is_empty() && known.items.is_empty())
        {
            self.anchors.remove(anchor);
        }
    }

    fn rerank(&mut self, anchor: &Arc<str>, now: Instant) {
        let items = self
            .anchors
            .get(anchor)
            .map(|known| known.items.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        for item in items {
            self.place(&item, now);
        }
    }

    /// Works out when this node's turn for an item comes, from the lines of
    /// every anchor that lists it, and moves the item to the matching stage.
    fn place(&mut self, item: &Arc<str>, now: Instant) {
        let Some(missing) = self.missing.get(item) else {
            return;
        };
        if matches!(missing.stage, Stage::Working | Stage::Settled) {
            return;
        }
        let turn = match &missing.clock {
            // NOTE(ts): this node's own claim outlived the run that made it,
            // because a running attempt is `Working` and never gets here. The
            // node takes the item up again at once.
            Clock::Claimed { holder, .. } if holder.node == self.me => {
                Some((now, Arc::clone(&holder.resource)))
            }
            clock => missing
                .rows
                .values()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .filter_map(|anchor| self.turn_under(anchor, item, clock))
                .min_by_key(|(due, _)| *due),
        };
        let stage = match turn {
            None => Stage::Bystander,
            Some((due, resource)) if due <= now => Stage::Ready { resource },
            Some((due, resource)) => Stage::Waiting { due, resource },
        };
        let Some(missing) = self.missing.get_mut(item) else {
            return;
        };
        let previous = std::mem::replace(&mut missing.stage, stage);
        if let Stage::Waiting { due, .. } = previous {
            self.due.remove(&(due, Arc::clone(item)));
        }
        match &missing.stage {
            Stage::Waiting { due, .. } => {
                self.due.insert((*due, Arc::clone(item)));
            }
            Stage::Ready { .. } if !matches!(previous, Stage::Ready { .. }) => {
                self.ready.push_back(Arc::clone(item));
            }
            Stage::Ready { .. } | Stage::Bystander | Stage::Working | Stage::Settled => {}
        }
    }

    fn turn_under(
        &self,
        anchor: &Arc<str>,
        item: &Arc<str>,
        clock: &Clock,
    ) -> Option<(Instant, Arc<str>)> {
        let offers = self.anchors.get(anchor)?.offers.values().cloned();
        let line = Line::for_item(item, offers);
        let nobody = BTreeSet::new();
        let (from, place) = match clock {
            Clock::Listed { seen } => (*seen, line.place(self.me, &nobody)?),
            Clock::Claimed {
                holder,
                seen,
                passed,
            } => {
                let mut passed = passed.clone();
                passed.insert(holder.node);
                (
                    seen.checked_add(self.pace.claim_expiry)?,
                    line.place(self.me, &passed)?,
                )
            }
        };
        let ahead = u32::try_from(place.ahead).unwrap_or(u32::MAX);
        // NOTE(ts): a wait too long for the clock to hold never ends, which is
        // what a pace of `Duration::MAX` asks for.
        let due = from.checked_add(self.pace.step_in.saturating_mul(ahead))?;
        Some((due, place.resource))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: Duration = Duration::from_secs(10);
    const EXPIRY: Duration = Duration::from_secs(60);

    fn pace(parallel: usize) -> WorkPace {
        WorkPace {
            step_in: STEP,
            claim_expiry: EXPIRY,
            parallel: NonZeroUsize::new(parallel).unwrap_or(NonZeroUsize::MIN),
        }
    }

    fn row(anchor: &str, item: &str) -> Row {
        Row {
            key: Arc::from(format!("{anchor}/{item}")),
            anchor: Arc::from(anchor),
            item: Arc::from(item),
        }
    }

    fn offered(anchor: &str, node: NodeId, cost: u32) -> Signal {
        Signal::Offered {
            id: Arc::from(format!("{anchor}/{node}")),
            anchor: Arc::from(anchor),
            candidate: Candidate {
                node,
                resource: Arc::from("cpu"),
                cost,
            },
        }
    }

    fn listed(anchor: &str, item: &str) -> Signal {
        Signal::Listed {
            row: row(anchor, item),
            claim: None,
        }
    }

    fn items(started: &[Start]) -> Vec<&str> {
        started.iter().map(|start| &*start.item).collect()
    }

    /// A board for `me`, third in a line of three under anchor `a`.
    fn third_in_line(me: NodeId, first: NodeId, second: NodeId, now: Instant) -> Board {
        let mut board = Board::new(me, pace(4));
        for (node, cost) in [(first, 1), (second, 2), (me, 3)] {
            board.tell(offered("a", node, cost), now);
        }
        board
    }

    #[test]
    fn the_first_in_line_starts_at_once_and_the_rest_wait_their_turn() {
        let (me, other) = (NodeId::new(), NodeId::new());
        let now = Instant::now();

        let mut first = Board::new(me, pace(4));
        first.tell(offered("a", me, 1), now);
        first.tell(offered("a", other, 2), now);
        first.tell(listed("a", "p"), now);
        assert_eq!(items(&first.start(now)), ["p"]);
        assert_eq!(first.next_due(), None);

        let mut third = third_in_line(me, other, NodeId::new(), now);
        third.tell(listed("a", "p"), now);
        assert!(third.start(now).is_empty());
        assert_eq!(third.next_due(), Some(now + STEP * 2));
        assert!(
            third
                .start(now + STEP * 2 - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(items(&third.start(now + STEP * 2)), ["p"]);
    }

    #[test]
    fn a_claim_is_trusted_from_when_it_was_seen_and_its_holder_leaves_the_line() {
        let (me, first, second) = (NodeId::new(), NodeId::new(), NodeId::new());
        let now = Instant::now();
        let mut board = third_in_line(me, first, second, now);
        board.tell(listed("a", "p"), now);

        let seen = now + Duration::from_secs(3);
        let claim = || Signal::Claimed {
            item: Arc::from("p"),
            holder: Holder {
                node: first,
                resource: Arc::from("cpu"),
            },
        };
        board.tell(claim(), seen);
        assert_eq!(
            board.next_due(),
            Some(seen + EXPIRY + STEP),
            "the claim's holder is out of the line, so one candidate is still ahead"
        );
        board.tell(claim(), seen + Duration::from_secs(30));
        assert_eq!(
            board.next_due(),
            Some(seen + EXPIRY + STEP),
            "seeing the same claim again does not extend it"
        );

        board.tell(
            Signal::Claimed {
                item: Arc::from("p"),
                holder: Holder {
                    node: second,
                    resource: Arc::from("cpu"),
                },
            },
            seen + EXPIRY,
        );
        assert_eq!(
            board.next_due(),
            Some(seen + EXPIRY + EXPIRY),
            "the next in line claimed: its claim is trusted from when it was seen, and the \
             node it replaced is not waited for again"
        );
        assert_eq!(items(&board.start(seen + EXPIRY + EXPIRY)), ["p"]);
    }

    #[test]
    fn a_row_that_leaves_cancels_the_wait_and_a_finished_attempt_is_not_repeated() {
        let (me, first) = (NodeId::new(), NodeId::new());
        let now = Instant::now();
        let mut board = third_in_line(me, first, NodeId::new(), now);
        board.tell(listed("a", "p"), now);
        board.tell(Signal::Unlisted(row("a", "p")), now);
        assert_eq!(board.next_due(), None);
        assert!(board.start(now + STEP * 9).is_empty());

        let mut alone = Board::new(me, pace(4));
        alone.tell(offered("a", me, 1), now);
        alone.tell(listed("a", "p"), now);
        assert_eq!(items(&alone.start(now)), ["p"]);
        alone.tell(
            Signal::Finished {
                item: Arc::from("p"),
                outcome: Outcome::Failed("no decoder".to_owned()),
            },
            now,
        );
        alone.tell(offered("a", first, 9), now);
        assert!(
            alone.start(now + STEP * 9).is_empty(),
            "the node that failed leaves the item to the others"
        );
    }

    #[test]
    fn an_item_under_two_anchors_is_done_once_at_its_earlier_turn() {
        let (me, other) = (NodeId::new(), NodeId::new());
        let now = Instant::now();
        let mut board = Board::new(me, pace(4));
        board.tell(offered("a", other, 1), now);
        board.tell(offered("a", me, 2), now);
        board.tell(offered("b", me, 2), now);
        board.tell(listed("a", "p"), now);
        assert_eq!(board.next_due(), Some(now + STEP));
        board.tell(listed("b", "p"), now);
        let started = board.start(now);
        assert_eq!(
            items(&started),
            ["p"],
            "first in line under the second album"
        );
        assert_eq!(
            started.first().map(|start| start.rows.len()),
            Some(2),
            "one attempt covers both rows"
        );
        assert!(board.start(now + STEP).is_empty());
    }

    #[test]
    fn items_past_the_worker_limit_wait_unclaimed_for_a_free_worker() {
        let me = NodeId::new();
        let now = Instant::now();
        let mut board = Board::new(me, pace(1));
        board.tell(offered("a", me, 1), now);
        board.tell(listed("a", "p"), now);
        board.tell(listed("a", "q"), now);
        assert_eq!(items(&board.start(now)), ["p"]);
        assert!(board.start(now).is_empty());
        board.tell(
            Signal::Finished {
                item: Arc::from("p"),
                outcome: Outcome::Saved,
            },
            now,
        );
        assert_eq!(items(&board.start(now)), ["q"]);
    }

    /// Measures what one more row costs a node that already waits on many.
    ///
    /// `cargo test -p myko-node --release --lib -- --ignored --nocapture one_more_row`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn measure_one_more_row_at_three_list_sizes() {
        const SAMPLES: u32 = 2_000;
        let (me, first) = (NodeId::new(), NodeId::new());
        for size in [1_000_u32, 100_000, 1_000_000] {
            let now = Instant::now();
            let mut board = Board::new(me, pace(4));
            board.tell(offered("a", first, 1), now);
            board.tell(offered("a", me, 2), now);
            for index in 0..size {
                board.tell(listed("a", &format!("held-{index}")), now);
            }
            let rows = (0..SAMPLES)
                .map(|index| listed("a", &format!("new-{index}")))
                .collect::<Vec<_>>();
            let started = std::time::Instant::now();
            for row in rows {
                board.tell(row, now);
                assert!(board.start(now).is_empty());
            }
            println!(
                "{size} rows waiting: one more row took {:?}",
                started.elapsed() / SAMPLES
            );
        }
    }
}
