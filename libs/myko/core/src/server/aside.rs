//! Waiting for a disk or a database without keeping a thread that others need.
//!
//! A server runs commands and builds subscriptions on few threads. One that
//! waits for a disk that hangs keeps such a thread, and a few of them stop
//! everybody. Code that has to wait there runs through [`aside`], and the
//! server says once how a thread of its own steps aside.

use std::sync::OnceLock;

/// Runs the work it is given once, on this thread.
pub type StepAside = fn(&mut dyn FnMut());

static STEP_ASIDE: OnceLock<StepAside> = OnceLock::new();

/// Sets how a thread of this process waits. The first one stays.
pub fn set_step_aside(how: StepAside) {
    STEP_ASIDE.get_or_init(|| how);
}

/// Runs `work`, which can wait for a disk. It must hold no lock.
pub fn aside<T>(work: impl FnOnce() -> T) -> T {
    crate::store::transactions::AccessGate::assert_not_held("wait for a disk");
    let Some(step_aside) = STEP_ASIDE.get() else {
        return work();
    };
    let mut work = Some(work);
    let mut done = None;
    step_aside(&mut || {
        if let Some(work) = work.take() {
            done = Some(work());
        }
    });
    if let Some(work) = work {
        return work();
    }
    #[allow(
        clippy::unreachable,
        reason = "the work was taken, so it returned something or its panic is on its way"
    )]
    done.unwrap_or_else(|| unreachable!("the work ran and returned nothing"))
}
