use std::future::Future;

use autosocket::CallbackGuard;
use futures::future::{AbortHandle, Abortable, Aborted};

// NOTE(CLYDE): Await delivery instead of waking every 8ms while idle. The
// guard must also cancel a pending receive: the client retains a receiver.
pub(super) fn worker<T>(
    receiver: flume::Receiver<T>,
    mut dispatch: impl FnMut(T) -> bool,
) -> (impl Future<Output = Result<(), Aborted>>, CallbackGuard) {
    let (abort, registration) = AbortHandle::new_pair();
    let future = async move {
        while let Ok(delivery) = receiver.recv_async().await {
            if !dispatch(delivery) {
                break;
            }
        }
    };
    (
        Abortable::new(future, registration),
        CallbackGuard::new(move || abort.abort()),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
    };

    use futures::{
        FutureExt,
        task::{ArcWake, waker_ref},
    };

    use super::*;

    #[derive(Default)]
    struct WakeCounter(AtomicUsize);

    impl ArcWake for WakeCounter {
        fn wake_by_ref(counter: &Arc<Self>) {
            counter.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn idle_worker_sleeps_until_delivery_and_dispatches_fifo() {
        let (tx, rx) = flume::unbounded();
        let deliveries = Rc::new(RefCell::new(Vec::new()));
        let observed = deliveries.clone();
        let (worker, _guard) = worker(rx, move |value| {
            observed.borrow_mut().push(value);
            true
        });
        let mut worker = Box::pin(worker);
        let counter = Arc::new(WakeCounter::default());
        let waker = waker_ref(&counter);
        let mut cx = Context::from_waker(&waker);
        assert!(worker.as_mut().poll(&mut cx).is_pending());
        assert_eq!(counter.0.load(Ordering::SeqCst), 0);
        assert!(tx.send(1).is_ok());
        assert!(tx.send(2).is_ok());
        assert!(counter.0.load(Ordering::SeqCst) > 0);
        assert!(worker.as_mut().poll(&mut cx).is_pending());
        assert_eq!(*deliveries.borrow(), vec![1, 2]);
        let count = counter.0.load(Ordering::SeqCst);
        assert!(worker.as_mut().poll(&mut cx).is_pending());
        assert_eq!(counter.0.load(Ordering::SeqCst), count);
        drop(tx);
        assert_eq!(worker.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    }

    #[test]
    fn dropping_guard_wakes_idle_worker_and_prevents_queued_delivery() {
        let (tx, rx) = flume::unbounded::<()>();
        let retained_receiver = rx.clone();
        let dispatched = Rc::new(std::cell::Cell::new(false));
        let observed = dispatched.clone();
        let (worker, guard) = worker(rx, move |()| {
            observed.set(true);
            true
        });
        let mut worker = Box::pin(worker);
        let counter = Arc::new(WakeCounter::default());
        let waker = waker_ref(&counter);
        let mut cx = Context::from_waker(&waker);
        assert!(worker.as_mut().poll(&mut cx).is_pending());
        drop(guard);
        assert!(counter.0.load(Ordering::SeqCst) > 0);
        assert!(tx.send(()).is_ok());
        assert_eq!(worker.as_mut().poll(&mut cx), Poll::Ready(Err(Aborted)));
        assert_eq!(retained_receiver.len(), 1);
        assert!(!dispatched.get());
    }

    #[test]
    fn expired_dispatch_owner_stops_without_draining_remaining_deliveries() {
        let (tx, rx) = flume::unbounded();
        let retained_receiver = rx.clone();
        assert!(tx.send(1).is_ok());
        assert!(tx.send(2).is_ok());
        let (worker, _guard) = worker(rx, |_| false);
        assert_eq!(worker.now_or_never(), Some(Ok(())));
        assert_eq!(retained_receiver.len(), 1);
    }
}
