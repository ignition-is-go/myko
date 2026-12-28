//! Cell-based reactive query types
//!
//! Provides type aliases for cell-based query results.
//!
//! For querying, use `store.select(predicate)` directly:
//!
//! ```text
//! // 1) Build a reactive query map from MykoServerContext:
//! let map = ctx.query_map(GetTargetsByQuery { active: Some(true), ..Default::default() }, req);
//!
//! // 2) Derive values from the map:
//! let names = map
//!   .entries()
//!   .map(|entries| entries.iter().map(|(_, item)| item.id().to_string()).collect::<Vec<_>>());
//!
//! // 3) Subscribe once in UI/server code and react to updates.
//! // The map stays hot and updates when underlying entities change.
//! ```

use std::sync::Arc;

use hyphae::{Cell, CellImmutable, CellMap, MapDiff, Mutable, WeakCellMap, scheduler::Domain};
use parking_lot::Mutex;

use super::super::item::AnyItem;
use crate::{
    store::EntityStore,
    wire::{QueryCursorWindow, QueryWindow},
};

/// Type alias for a filtered `CellMap` of entities.
///
/// This is an immutable `CellMap` that automatically stays synchronized
/// with its source store. The subscription is managed internally by
/// hyphae's `CellMap`.
pub type FilteredCellMap = CellMap<Arc<str>, Arc<dyn AnyItem>, CellImmutable>;

/// One authoritative bounded query page plus the cardinality of its full
/// logical result set.
///
/// The entries are ordered exactly as they should appear on the client. A
/// pushed-down source retains only enough state to produce this page; it does
/// not need to materialize the full result map in the WebSocket session.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowedQuerySnapshot {
    pub entries: Vec<(Arc<str>, Arc<dyn AnyItem>)>,
    pub total_count: usize,
    pub window: Option<QueryWindow>,
}

/// A live bounded query source with an in-place window controller.
#[derive(Clone)]
pub struct WindowedQuerySource {
    snapshots: Cell<Arc<WindowedQuerySnapshot>, CellImmutable>,
    set_window: Arc<dyn Fn(Option<QueryWindow>) + Send + Sync>,
    set_cursor_window: Arc<dyn Fn(QueryCursorWindow) + Send + Sync>,
    /// Stores that were made for this source and that nothing else holds.
    stores: Arc<[Arc<EntityStore>]>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum WindowSelection {
    Offset(Option<QueryWindow>),
    Cursor(QueryCursorWindow),
}

impl WindowedQuerySource {
    #[must_use]
    pub fn new(
        snapshots: Cell<Arc<WindowedQuerySnapshot>, CellImmutable>,
        set_window: impl Fn(Option<QueryWindow>) + Send + Sync + 'static,
    ) -> Self {
        Self {
            snapshots,
            set_window: Arc::new(set_window),
            set_cursor_window: Arc::new(|_| {}),
            stores: Arc::default(),
        }
    }

    #[must_use]
    pub fn new_with_cursor(
        snapshots: Cell<Arc<WindowedQuerySnapshot>, CellImmutable>,
        set_window: impl Fn(Option<QueryWindow>) + Send + Sync + 'static,
        set_cursor_window: impl Fn(QueryCursorWindow) + Send + Sync + 'static,
    ) -> Self {
        Self {
            snapshots,
            set_window: Arc::new(set_window),
            set_cursor_window: Arc::new(set_cursor_window),
            stores: Arc::default(),
        }
    }

    /// This source, which `stores` live as long as.
    pub(super) fn holding(mut self, stores: Vec<Arc<EntityStore>>) -> Self {
        self.stores = stores.into();
        self
    }

    #[must_use]
    pub const fn snapshots(&self) -> &Cell<Arc<WindowedQuerySnapshot>, CellImmutable> {
        &self.snapshots
    }

    /// Push an ordered ID window into an existing reactive map.
    ///
    /// Insertions and removals can shift the page and therefore rebuild its
    /// bounded snapshot. Value updates rebuild only when their key is visible,
    /// suppressing off-page work while the full source map remains reactive.
    #[doc(hidden)]
    #[must_use]
    pub fn from_map(map: &FilteredCellMap, initial_window: QueryWindow) -> Self {
        let selection = WindowSelection::Offset(Some(initial_window));
        // From the start, since a delivery can come after who opens it looks.
        let shown = Arc::new(selection.page_of(map.snapshot()));
        let snapshots = Cell::new(shown.clone());
        let pager = Arc::new(Pager {
            page: Mutex::new(Page {
                selection,
                shown,
                turn: 0,
            }),
            made: CellMap::new(),
            rows: map.downgrade(),
            domain: Domain::current(),
        });

        let to = snapshots.downgrade();
        snapshots.own(pager.made.subscribe_diffs(move |diff| {
            if let MapDiff::Insert { value, .. }
            | MapDiff::Update {
                new_value: value, ..
            } = diff
                && let Some(snapshots) = to.upgrade()
            {
                snapshots.set(value.1.clone());
            }
        }));
        let follower = pager.clone();
        snapshots.own(map.subscribe_diffs(move |diff| {
            // The rows of the start are on the page already.
            let again = matches!(diff, MapDiff::Initial { .. });
            follower.turn(!again, |page| affects_page(diff, &page.shown.entries));
        }));

        let for_cursor = pager.clone();
        Self::new_with_cursor(
            snapshots.lock(),
            move |next| pager.select(WindowSelection::Offset(next)),
            move |next| {
                if next.validate().is_ok() {
                    for_cursor.select(WindowSelection::Cursor(next));
                }
            },
        )
    }

    pub fn set_window(&self, window: Option<QueryWindow>) {
        (self.set_window)(window);
    }

    pub fn set_cursor_window(&self, window: QueryCursorWindow) {
        (self.set_cursor_window)(window);
    }
}

/// Makes the pages of one source.
struct Pager {
    page: Mutex<Page>,
    /// The newest page under its turn. A map, since a map delivers what is
    /// stored in it in the order in which it was stored, whichever thread
    /// delivers. A cell does not.
    made: CellMap<(), (u64, Arc<WindowedQuerySnapshot>)>,
    rows: WeakCellMap<Arc<str>, Arc<dyn AnyItem>>,
    /// Where the pages are delivered.
    domain: Domain,
}

struct Page {
    selection: WindowSelection,
    /// The newest page. It can be on its way.
    shown: Arc<WindowedQuerySnapshot>,
    turn: u64,
}

impl Pager {
    fn select(&self, next: WindowSelection) {
        self.turn(true, |page| {
            let other = page.selection != next;
            page.selection = next;
            other
        });
    }

    /// Makes the page again if `needed` says so, and tells it. An equal one is
    /// told only if `equal_too`. The page is let go before anything is
    /// delivered: the delivery can want it on another thread, and wait for
    /// that.
    fn turn(&self, equal_too: bool, needed: impl FnOnce(&mut Page) -> bool) {
        self.domain.batch(|| {
            let mut page = self.page.lock();
            if !needed(&mut page) {
                return;
            }
            let Some(rows) = self.rows.upgrade() else {
                return;
            };
            let next = page.selection.page_of(rows.snapshot());
            if !equal_too && next == *page.shown {
                return;
            }
            page.shown = Arc::new(next);
            page.turn = page.turn.wrapping_add(1);
            drop(self.made.insert((), (page.turn, page.shown.clone())));
        });
    }
}

impl WindowSelection {
    /// The page that this selects of all `entries`.
    fn page_of(&self, mut entries: Vec<(Arc<str>, Arc<dyn AnyItem>)>) -> WindowedQuerySnapshot {
        let total_count = entries.len();
        entries.sort_unstable_by(|(left, _), (right, _)| left.cmp(right));
        let window = match self {
            Self::Offset(window) => {
                if let Some(window) = window {
                    let start = window.offset.min(entries.len());
                    let end = start.saturating_add(window.limit).min(entries.len());
                    entries = entries.get(start..end).unwrap_or_default().to_vec();
                }
                window.clone()
            }
            Self::Cursor(cursor) => {
                let (start, end) = cursor.after.as_ref().map_or_else(
                    || {
                        cursor.before.as_ref().map_or_else(
                            || (0, cursor.limit.min(entries.len())),
                            |before| {
                                let end = entries.partition_point(|(id, _)| id < before);
                                (end.saturating_sub(cursor.limit), end)
                            },
                        )
                    },
                    |after| {
                        let start = entries.partition_point(|(id, _)| id <= after);
                        (start, start.saturating_add(cursor.limit).min(entries.len()))
                    },
                );
                entries = entries.get(start..end).unwrap_or_default().to_vec();
                None
            }
        };
        WindowedQuerySnapshot {
            entries,
            total_count,
            window,
        }
    }
}

fn affects_page(
    diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>,
    visible: &[(Arc<str>, Arc<dyn AnyItem>)],
) -> bool {
    match diff {
        MapDiff::Initial { .. } | MapDiff::Insert { .. } | MapDiff::Remove { .. } => true,
        MapDiff::Update { key, .. } => visible.iter().any(|(id, _)| id == key),
        MapDiff::Batch { changes } => changes.iter().any(|change| affects_page(change, visible)),
    }
}
