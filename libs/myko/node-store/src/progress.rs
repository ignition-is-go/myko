//! Says in the log how far a raise is, at a steady pace in time.
//!
//! The time is counted on a thread of its own, so a line also comes while the
//! disk is busy with one commit. When it hangs there, the lines go on and
//! their numbers stand still.

use std::{
    sync::{Arc, Mutex, PoisonError},
    thread::JoinHandle,
    time::Duration,
};

use crate::folder::StartError;

/// What a raise is at.
#[derive(Clone, Copy)]
struct Now {
    package: &'static str,
    step: &'static str,
    done: usize,
    total: usize,
}

/// It logs until it is dropped, and nothing before [`Progress::at`] is called.
pub struct Progress {
    now: Arc<Mutex<Option<Now>>>,
    logs: Option<(flume::Sender<()>, JoinHandle<()>)>,
}

impl Progress {
    /// Logs each time that `every` has passed. `None` never does.
    ///
    /// # Errors
    ///
    /// Returns an error if the thread does not start.
    pub fn start(every: Option<Duration>) -> Result<Self, StartError> {
        let now: Arc<Mutex<Option<Now>>> = Arc::default();
        let logs = every
            .map(|every| {
                let (ends, ended) = flume::bounded::<()>(0);
                let now = Arc::clone(&now);
                std::thread::Builder::new()
                    .name("myko-node-raise".to_owned())
                    .spawn(move || {
                        while ended.recv_timeout(every) == Err(flume::RecvTimeoutError::Timeout) {
                            let now = *now.lock().unwrap_or_else(PoisonError::into_inner);
                            if let Some(now) = now {
                                now.log();
                            }
                        }
                    })
                    .map(|thread| (ends, thread))
                    .map_err(|error| StartError::Thread(error.to_string()))
            })
            .transpose()?;
        Ok(Self { now, logs })
    }

    /// `done` of `total` rows of `package` are through `step`.
    pub fn at(&self, package: &'static str, step: &'static str, (done, total): (usize, usize)) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) = Some(Now {
            package,
            step,
            done,
            total,
        });
    }

    /// The rows are as they were, and `step` is what comes now.
    pub fn then(&self, step: &'static str) {
        let mut now = self.now.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(now) = &mut *now {
            now.step = step;
        }
        drop(now);
    }

    /// Nothing is said until [`Progress::at`] is called again.
    pub fn pause(&self) {
        *self.now.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

impl Now {
    fn log(self) {
        let Self {
            package,
            step,
            done,
            total,
        } = self;
        tracing::warn!(
            package,
            step,
            done,
            total,
            "still raising the package's level"
        );
    }
}

impl Drop for Progress {
    /// No line comes after this.
    fn drop(&mut self) {
        if let Some((ends, thread)) = self.logs.take() {
            drop(ends);
            drop(thread.join());
        }
    }
}
