//! An answer that is made again when a row that it rests on can have moved.

use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError,
    atomic::{AtomicU64, Ordering},
};

use hyphae::{Cell, CellImmutable, CellMutable, Mutable, Watchable, WeakCell};

use crate::{relationship::AncestryIndex, store::StoreRegistry};

struct LiveAnswer<T, F> {
    make: F,
    /// How many answers were begun.
    begun: AtomicU64,
    shown: Mutex<Shown<T>>,
}

struct Shown<T> {
    /// Which answer is out, counted as they were begun.
    begun: u64,
    /// That answer. The cell can have it later, when a batch around it closes.
    last: Option<Arc<T>>,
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
        let first = Arc::new((self.make)());
        let out = Cell::new(first.clone());
        let mut shown = self.lock();
        shown.last = Some(first);
        shown.out = Some(out.downgrade());
        drop(shown);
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
        if shown.last.as_ref() == Some(&answer) {
            return;
        }
        shown.last = Some(answer.clone());
        // So two of them go out in the order in which they were begun.
        hyphae::batch(move || {
            out.set(answer);
            drop(shown);
        });
    }

    fn lock(&self) -> MutexGuard<'_, Shown<T>> {
        self.shown.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What `make` says, now and after each delivered change after which a row of
/// `types` can sit elsewhere. `make` reads the stores itself.
pub fn live_answer<'a, T>(
    registry: &Arc<StoreRegistry>,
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
            last: None,
            out: None,
        }),
    });
    let woken: Vec<_> = types
        .into_iter()
        .filter_map(|entity_type| AncestryIndex::of(registry, entity_type))
        .map(|places| {
            let live = live.clone();
            places.noted().subscribe(move |_| live.refresh())
        })
        .collect();
    let out = live.begin();
    for guard in woken {
        out.own(guard);
    }
    out.lock()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use hyphae::Gettable as _;

    use super::*;

    /// An answer goes back to what it was before the one between is out.
    #[test]
    fn an_answer_that_goes_back_within_a_batch_is_the_last_one() {
        let now = Arc::new(AtomicBool::new(false));
        let live = LiveAnswer {
            make: {
                let now = now.clone();
                move || now.load(Ordering::SeqCst)
            },
            begun: AtomicU64::new(0),
            shown: Mutex::new(Shown {
                begun: 0,
                last: None,
                out: None,
            }),
        };
        let out = live.begin();
        hyphae::batch(|| {
            for next in [true, false] {
                now.store(next, Ordering::SeqCst);
                live.refresh();
            }
        });
        assert_eq!(out.get(), Arc::new(false));
        now.store(true, Ordering::SeqCst);
        live.refresh();
        assert_eq!(out.get(), Arc::new(true));
    }
}
