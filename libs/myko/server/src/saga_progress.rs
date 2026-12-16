//! How far this server's sagas have got through the events handed to them.
//!
//! A saga cursor may move past a log row only once every saga it reached has
//! handled it: a cursor saved ahead of a saga loses that reaction when the
//! process stops. The Postgres tail asks for a [`Checkpoint`] after applying
//! rows. The saga dispatcher answers it with how many events it had passed to
//! each saga by then, and each saga counts the events it has handled. The
//! checkpoint is reached once every count meets its target.

use std::{
    pin::Pin,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

use futures_util::{Stream, StreamExt as _};
use myko::event::MEvent;

/// Shared by the saga runtime and the Postgres tail.
pub struct SagaProgress {
    requests: flume::Sender<Arc<Checkpoint>>,
    unclaimed: Mutex<Option<flume::Receiver<Arc<Checkpoint>>>>,
    handled: OnceLock<Vec<Arc<AtomicU64>>>,
}

/// Every event handed to sagas before it was requested.
pub struct Checkpoint {
    targets: OnceLock<Vec<u64>>,
}

impl Checkpoint {
    /// Called by the dispatcher once every event sent before this request has
    /// been passed on: `dispatched[i]` is how many saga `i` has been given.
    pub fn settle(&self, dispatched: &[u64]) {
        let _ = self.targets.set(dispatched.to_vec());
    }
}

impl SagaProgress {
    pub fn new() -> Self {
        let (requests, unclaimed) = flume::unbounded();
        Self {
            requests,
            unclaimed: Mutex::new(Some(unclaimed)),
            handled: OnceLock::new(),
        }
    }

    /// Ask for a checkpoint covering every event handed to sagas so far. The
    /// caller's own earlier sends must have returned before it asks.
    pub fn request(&self) -> Arc<Checkpoint> {
        let checkpoint = Arc::new(Checkpoint {
            targets: OnceLock::new(),
        });
        // Nobody answers once the runtime is gone; the checkpoint is then never reached.
        let _ = self.requests.send(checkpoint.clone());
        checkpoint
    }

    /// Whether every saga has handled every event it was given before
    /// `checkpoint` was requested. False until the saga runtime starts.
    pub fn reached(&self, checkpoint: &Checkpoint) -> bool {
        let (Some(targets), Some(handled)) = (checkpoint.targets.get(), self.handled.get()) else {
            return false;
        };
        targets
            .iter()
            .zip(handled)
            .all(|(target, handled)| handled.load(Ordering::Acquire) >= *target)
    }

    /// The checkpoint requests, for the dispatcher. Taken once.
    pub fn take_requests(&self) -> Option<flume::Receiver<Arc<Checkpoint>>> {
        self.unclaimed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
    }

    /// Start tracking one saga per entry of `handled`, in dispatcher order.
    pub fn track(&self, handled: Vec<Arc<AtomicU64>>) {
        let _ = self.handled.set(handled);
    }
}

/// A saga's input, counting the events its stream has pulled and whether its
/// last pull found the channel empty.
pub struct CountedEvents {
    inner: flume::r#async::RecvStream<'static, MEvent>,
    pulled: Arc<AtomicU64>,
    waiting: Arc<AtomicBool>,
}

impl CountedEvents {
    pub fn new(
        events: flume::Receiver<MEvent>,
        pulled: Arc<AtomicU64>,
        waiting: Arc<AtomicBool>,
    ) -> Self {
        Self {
            inner: events.into_stream(),
            pulled,
            waiting,
        }
    }
}

impl Stream for CountedEvents {
    type Item = MEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<MEvent>> {
        let polled = self.inner.poll_next_unpin(cx);
        match &polled {
            Poll::Ready(Some(_)) => {
                self.pulled.fetch_add(1, Ordering::Relaxed);
                self.waiting.store(false, Ordering::Relaxed);
            }
            Poll::Pending => self.waiting.store(true, Ordering::Relaxed),
            Poll::Ready(None) => {}
        }
        polled
    }
}

/// Records a saga's handled count each time its command stream waits on an
/// empty input: by then every event it pulled has produced its commands, and
/// the runtime executed each before polling again.
///
/// A stream that keeps an event's work in flight, or holds events back, while
/// it waits for more input is counted as having handled what it pulled; a
/// restart does not rebuild such in-memory saga state. Sagas from
/// `#[myko_saga]` finish each event before they ask for the next.
pub fn note_if_idle(
    polled_pending: bool,
    pulled: &AtomicU64,
    waiting: &AtomicBool,
    handled: &AtomicU64,
) {
    if polled_pending && waiting.load(Ordering::Relaxed) {
        handled.store(pulled.load(Ordering::Relaxed), Ordering::Release);
    }
}
