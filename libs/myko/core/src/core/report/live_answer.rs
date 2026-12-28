//! An answer that is made again when a row that it rests on can have moved.

use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU64, Ordering},
};

use hyphae::{Cell, CellImmutable, CellMutable, Gettable, Mutable, Watchable, WeakCell};

use crate::{
    relationship::AncestryIndex,
    store::{EntityStore, StoreRegistry},
};

struct LiveAnswer<T, F> {
    make: F,
    /// How many answers were begun.
    begun: AtomicU64,
    shown: Mutex<Shown<T>>,
}

struct Shown<T> {
    /// Which answer is out, counted as they were begun.
    begun: u64,
    out: Option<WeakCell<Arc<T>, CellMutable>>,
}

impl<T, F> LiveAnswer<T, F>
where
    T: std::fmt::Debug + PartialEq + Send + Sync + 'static,
    F: Fn() -> T,
{
    /// The first answer, in the cell that gets the later ones.
    fn begin(&self) -> Cell<Arc<T>, CellMutable> {
        let before = self.begun.load(Ordering::SeqCst);
        let out = Cell::new(Arc::new((self.make)()));
        self.lock().out = Some(out.downgrade());
        if self.begun.load(Ordering::SeqCst) != before {
            // It found no cell to go to.
            self.refresh();
        }
        out
    }

    /// Every change that woke an answer was stored before that answer was
    /// begun, so the one that was begun last knows of all of them.
    // The answer that is out is held until the batch has the new one.
    #[allow(clippy::significant_drop_tightening)]
    fn refresh(&self) {
        let begun = self.begun.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        let Some(out) = self.lock().out.as_ref().and_then(WeakCell::upgrade) else {
            return;
        };
        let answer = Arc::new((self.make)());
        let mut shown = self.lock();
        if begun < shown.begun {
            return;
        }
        shown.begun = begun;
        // So two of them go out in the order in which they were begun.
        crate::store::order::batch(move || {
            if out.get() != answer {
                out.set(answer);
            }
            drop(shown);
        });
    }

    fn lock(&self) -> MutexGuard<'_, Shown<T>> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What `make` says, now and after each delivered change of `rows` and each
/// one after which a row of `types` can sit elsewhere. `make` reads the stores
/// itself.
pub fn live_answer<'a, T>(
    registry: &Arc<StoreRegistry>,
    rows: Option<&EntityStore>,
    types: impl IntoIterator<Item = &'a str>,
    make: impl Fn() -> T + Send + Sync + 'static,
) -> Cell<Arc<T>, CellImmutable>
where
    T: std::fmt::Debug + PartialEq + Send + Sync + 'static,
{
    let live = Arc::new(LiveAnswer {
        make,
        begun: AtomicU64::new(0),
        shown: Mutex::new(Shown {
            begun: 0,
            out: None,
        }),
    });
    let mut woken: Vec<_> = types
        .into_iter()
        .filter_map(|entity_type| AncestryIndex::of(registry, entity_type))
        .map(|places| {
            let live = live.clone();
            places.noted().subscribe(move |_| live.refresh())
        })
        .collect();
    if let Some(rows) = rows {
        let live = live.clone();
        woken.push(rows.subscribe_diffs(move |_| live.refresh()));
    }
    let out = live.begin();
    for guard in woken {
        out.own(guard);
    }
    out.lock()
}
