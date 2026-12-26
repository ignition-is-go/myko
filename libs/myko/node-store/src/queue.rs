//! The one order in which the store has what the server writes.
//!
//! [`Queue`] is where a write gets its place, before anybody sees it.
//! [`Backlog`] is what the node's thread took over and has not built yet. It
//! says where a flush may end. The journal then always holds a beginning of
//! this order.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    entities::undo::UndoPreviewInput,
    server::{EventRecord, OperationId, Replaces},
};
use myko_entry::{Finish, Group};

use crate::store::Found;

/// A row's type and its id.
pub type RowName = (Arc<str>, Arc<str>);

/// The operation that a request is of.
#[derive(Clone)]
pub struct By {
    pub id: OperationId,
    pub name: Option<Arc<str>>,
}

pub enum Request {
    /// Writes that no flush goes through.
    Write(Option<By>, Batch),
    /// A user's transaction is at its end.
    Finish(Option<By>, Finish),
    /// All that the operation writes until the end of it is one whole.
    WholeBegins(OperationId),
    WholeEnds(OperationId, Option<Finish>),
    /// The operation writes nothing more. It is answered once this and all
    /// before it is on the disk.
    End(OperationId),
    /// An operator has seen these interrupted commands.
    Seen(Vec<Group>),
    /// The rows as they are at this place.
    Rows(flume::Sender<Result<Vec<Found>, String>>),
    /// A reader could not read the journal, so the node's thread tries it too.
    Check,
}

impl Request {
    /// The operation that has nothing open after this.
    const fn ends(&self) -> Option<OperationId> {
        match self {
            // Its transaction is at its end, so nothing of it lacks.
            Self::End(id) | Self::WholeEnds(id, Some(_)) => Some(*id),
            _ => None,
        }
    }
}

pub struct Batch {
    pub writes: Vec<Write>,
    /// The interrupted command that they are a part of.
    pub part_of: Option<Group>,
}

pub struct Write {
    pub record: EventRecord,
    pub replaces: Replaces,
    /// What the undo list shows of the change. It is never stored.
    pub preview: Option<Arc<UndoPreviewInput>>,
}

/// One request at its place.
pub struct Item {
    pub place: u64,
    pub at: Instant,
    pub request: Request,
}

/// Places `from` up to and not with `to`. A flush that ends in there would
/// lack a value that somebody can have seen, because a later one replaced it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hole {
    pub from: u64,
    pub to: u64,
}

#[derive(Default)]
pub struct Queue {
    items: BTreeMap<u64, Item>,
    newest: u64,
    /// The rows whose last write is a live value that a later one replaces.
    replaceable: HashMap<RowName, u64>,
    hole: Option<Hole>,
}

impl Queue {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The place that was given last.
    pub const fn newest(&self) -> u64 {
        self.newest
    }

    pub fn push(&mut self, request: Request) {
        self.newest = self.newest.saturating_add(1);
        let item = Item {
            place: self.newest,
            at: Instant::now(),
            request,
        };
        self.items.insert(self.newest, item);
    }

    /// Says that `writes` come next. No later value takes the place of one
    /// that came before them.
    pub fn written(&mut self, writes: &[Write]) {
        if !self.replaceable.is_empty() {
            for write in writes {
                self.replaceable.remove(&write.row());
            }
        }
    }

    /// Queues a live value of `row`, which takes the place of the last one
    /// when that still waits and nobody asked for it. Then it also replaces
    /// what that one did. Returns whether it did.
    pub fn push_live(&mut self, row: RowName, mut live: Write) -> bool {
        let next = self.newest.saturating_add(1);
        let replaced = self.replaceable.insert(row, next);
        if let Some(waited) = replaced.and_then(|place| self.items.remove(&place))
            && let Request::Write(_, batch) = waited.request
            && let Some(write) = batch.writes.into_iter().next()
        {
            live.replaces = write.replaces;
        }
        let batch = Batch {
            writes: vec![live],
            part_of: None,
        };
        self.push(Request::Write(None, batch));
        let Some(replaced) = replaced else {
            return false;
        };
        self.hole = Some(Hole {
            from: self.hole.map_or(replaced, |hole| hole.from.min(replaced)),
            to: self.newest,
        });
        true
    }

    /// Everything that is queued, and the hole in it.
    pub fn take(&mut self) -> (BTreeMap<u64, Item>, Option<Hole>) {
        self.replaceable.clear();
        (std::mem::take(&mut self.items), self.hole.take())
    }
}

impl Write {
    pub fn row(&self) -> RowName {
        let event = &self.record.event;
        let id = event.item.get("id").and_then(serde_json::Value::as_str);
        (Arc::clone(&event.item_type), id.unwrap_or_default().into())
    }
}

/// What a flush that ends after an item leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cut {
    /// A part of a whole, or a hole.
    Never,
    /// A part of a command that is short, or that nobody weighed.
    Through,
    /// A part of commands that all run for long. See [`Backlog::weigh`].
    Long,
    /// Every command that is not in parts yet is there with its end, or not
    /// at all.
    Clean,
}

#[derive(Default)]
pub struct Backlog {
    items: VecDeque<(Item, Cut)>,
    holes: VecDeque<Hole>,
    /// How many items have their cut.
    judged: usize,
    /// Commands that are open at the last item that has its cut.
    open: HashSet<OperationId>,
    wholes: HashSet<OperationId>,
}

impl Backlog {
    /// Takes over what is queued. `in_parts` says of a command whether a part
    /// of it is stored without its end.
    pub fn take_over(
        &mut self,
        (items, hole): (BTreeMap<u64, Item>, Option<Hole>),
        in_parts: impl Fn(OperationId) -> bool,
    ) {
        self.items
            .extend(items.into_values().map(|item| (item, Cut::Never)));
        self.holes.extend(hole);
        self.judge(in_parts);
    }

    fn judge(&mut self, in_parts: impl Fn(OperationId) -> bool) {
        for (item, cut) in self.items.iter_mut().skip(self.judged) {
            match &item.request {
                Request::Write(Some(by), _) | Request::Finish(Some(by), _) if !in_parts(by.id) => {
                    self.open.insert(by.id);
                }
                Request::WholeBegins(id) => {
                    self.wholes.insert(*id);
                }
                Request::WholeEnds(id, _) => {
                    self.wholes.remove(id);
                }
                _ => {}
            }
            if let Some(id) = item.request.ends() {
                self.open.remove(&id);
            }
            let in_hole = |hole: &Hole| (hole.from..hole.to).contains(&item.place);
            *cut = if !self.wholes.is_empty() || self.holes.iter().any(in_hole) {
                Cut::Never
            } else if self.open.is_empty() {
                Cut::Clean
            } else {
                Cut::Through
            };
        }
        self.judged = self.items.len();
    }

    /// Judges every item again, after a flush went through commands.
    pub fn judge_again(&mut self, in_parts: impl Fn(OperationId) -> bool) {
        self.judged = 0;
        self.open.clear();
        self.wholes.clear();
        self.judge(in_parts);
    }

    /// How many items a flush takes that ends as late as it can at a `cut`.
    pub fn until(&self, cut: Cut) -> usize {
        self.items
            .iter()
            .rposition(|(_, held)| *held >= cut)
            .map_or(0, |index| index.saturating_add(1))
    }

    /// Since when a flush could end somewhere. It could not before the end of
    /// a whole that takes long, and the command that wrote it ends soon after.
    pub fn could_end_since(&self) -> Option<Instant> {
        let mut items = self.items.iter();
        items
            .find(|(_, cut)| *cut != Cut::Never)
            .map(|(item, _)| item.at)
    }

    /// Finds the places where every open command runs for `gap` or longer. A
    /// command runs from its first write to its end, or until `now` without
    /// one. How long its flush waits says nothing of it.
    pub fn weigh(&mut self, gap: Duration, now: Instant, in_parts: impl Fn(OperationId) -> bool) {
        let ends: HashMap<_, _> = self
            .items
            .iter()
            .filter_map(|(item, _)| Some((item.request.ends()?, item.at)))
            .collect();
        let mut long = HashSet::new();
        let mut short = HashSet::new();
        for (item, cut) in &mut self.items {
            if let Request::Write(Some(by), _) | Request::Finish(Some(by), _) = &item.request
                && !in_parts(by.id)
                && !long.contains(&by.id)
            {
                let end = ends.get(&by.id).copied().unwrap_or(now);
                let runs = end.saturating_duration_since(item.at);
                if runs >= gap && !short.contains(&by.id) {
                    long.insert(by.id);
                } else {
                    short.insert(by.id);
                }
            }
            if let Some(id) = item.request.ends() {
                short.remove(&id);
            }
            if *cut == Cut::Through && short.is_empty() {
                *cut = Cut::Long;
            }
        }
    }

    /// How many more items a full group takes, of the `most` that come next.
    /// It ended with an item that was made at `at` and has the cut `here`.
    ///
    /// It looks for a place where no command is open as a flush without a
    /// backlog does: in what was written within `gap`. The next best is one
    /// where only long commands are.
    pub fn until_better(&self, here: Cut, at: Instant, gap: Duration, most: usize) -> usize {
        let mut best = (here, 0);
        for (index, (item, cut)) in self.items.iter().take(most).enumerate() {
            if best.0 == Cut::Clean || item.at.saturating_duration_since(at) > gap {
                break;
            }
            if *cut > best.0 {
                best = (*cut, index.saturating_add(1));
            }
        }
        best.1
    }

    pub fn pop(&mut self) -> Option<(Item, Cut)> {
        let popped = self.items.pop_front()?;
        self.judged = self.judged.saturating_sub(1);
        while self
            .holes
            .front()
            .is_some_and(|hole| hole.to <= popped.0.place)
        {
            self.holes.pop_front();
        }
        Some(popped)
    }

    /// Puts back an item that could not be built.
    pub fn put_back(&mut self, item: (Item, Cut)) {
        self.items.push_front(item);
        self.judged = self.judged.saturating_add(1);
    }
}
