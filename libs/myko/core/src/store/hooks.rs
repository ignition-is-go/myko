//! Places where a test can stop a thread, to hold a race open.
//!
//! Without the `test-hooks` feature [`reach`] is empty and is compiled away.

/// A place in the code that a test can stop at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    /// A step has stored the rows of one type and holds the step.
    StoredType,
    /// A step has stored all its rows and let the step go. Its batch is
    /// still open, so nothing of it is delivered.
    Stored,
    /// A whole read is about to read one row.
    ReadRow,
    /// An index of places has read a row and has not kept it yet.
    RowRead,
    /// The policy revision of a caller's access is read, and its rights are
    /// not resolved yet.
    RevisionRead,
    /// An index of places has taken a delivered change down and has told no
    /// answer of it yet.
    Noted,
}

#[cfg(feature = "test-hooks")]
mod on {
    use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

    use super::Place;

    type Hook = Arc<dyn Fn(Place) + Send + Sync>;

    static HOOK: RwLock<Option<Hook>> = RwLock::new(None);
    static ONE_TEST: Mutex<()> = Mutex::new(());

    /// Takes the hook away when dropped.
    pub struct Hooked(#[allow(dead_code)] MutexGuard<'static, ()>);

    impl Drop for Hooked {
        fn drop(&mut self) {
            *HOOK.write().unwrap_or_else(PoisonError::into_inner) = None;
        }
    }

    /// Call `hook` at every [`Place`] that any thread reaches, until the
    /// guard is dropped. One test holds the hook at a time.
    pub fn set(hook: impl Fn(Place) + Send + Sync + 'static) -> Hooked {
        let one = ONE_TEST.lock().unwrap_or_else(PoisonError::into_inner);
        *HOOK.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(hook));
        Hooked(one)
    }

    pub fn reach(place: Place) {
        let hook = HOOK.read().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(hook) = hook {
            hook(place);
        }
    }
}

#[cfg(feature = "test-hooks")]
pub(crate) use on::reach;
#[cfg(feature = "test-hooks")]
pub use on::{Hooked, set};

#[cfg(not(feature = "test-hooks"))]
#[inline(always)]
pub(crate) const fn reach(_place: Place) {}
