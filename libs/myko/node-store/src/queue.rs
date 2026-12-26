//! The one order in which the store has what the server writes.
//!
//! [`Queue`] is where a write gets its place, before anybody sees it.
//! [`Backlog`] is what the node's thread took over and has not built yet. It
//! says where a flush may end. The journal then always holds a beginning of
//! this order.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    sync::Arc,
    time::Instant,
};

use myko::{
    entities::undo::UndoPreviewInput,
    server::{EventRecord, OperationId},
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

pub struct Batch {
    pub writes: Vec<Write>,
    /// The interrupted command that they are a part of.
    pub part_of: Option<Group>,
}

pub struct Write {
    pub record: EventRecord,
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
    /// when that still waits and nobody asked for it. Returns whether it did.
    pub fn push_live(&mut self, row: RowName, request: Request) -> bool {
        self.push(request);
        let Some(replaced) = self.replaceable.insert(row, self.newest) else {
            return false;
        };
        self.items.remove(&replaced);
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
    /// A part of a command.
    Through,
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
                Request::WholeEnds(id, finish) => {
                    self.wholes.remove(id);
                    // Its transaction is at its end, so nothing of it lacks.
                    if finish.is_some() {
                        self.open.remove(id);
                    }
                }
                Request::End(id) => {
                    self.open.remove(id);
                }
                _ => {}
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
