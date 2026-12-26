//! What happens, for readers that may be slow.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

use myko_peer::Event;
use tokio::sync::Notify;

/// Why there is no event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Lost {
    /// The reader fell behind by more than [`crate::Options::events`]. This
    /// many were dropped, the oldest first. The next call goes on after them.
    #[error("{events} events and {of_guests} of guests were dropped")]
    Missed { events: u64, of_guests: u64 },
    /// The node is closed, and there will be no more.
    #[error("the node is closed")]
    Closed,
}

#[derive(Default)]
struct Queue {
    /// Each with its place among all, so that a reader gets them in order.
    /// Guests come and go as they like, so what tells of them has room of its
    /// own and pushes out nothing else.
    events: VecDeque<(u64, Event)>,
    of_guests: VecDeque<(u64, Event)>,
    next: u64,
    missed: (u64, u64),
    is_closed: bool,
}

#[derive(Default)]
struct Reader {
    queue: Mutex<Queue>,
    bell: Notify,
}

impl Reader {
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Option<Result<Event, Lost>> {
        let mut queue = self.queue();
        let (events, of_guests) = std::mem::take(&mut queue.missed);
        if events > 0 || of_guests > 0 {
            return Some(Err(Lost::Missed { events, of_guests }));
        }
        let first = |queue: &VecDeque<(u64, Event)>| queue.front().map(|(place, _)| *place);
        let is_guest = match (first(&queue.events), first(&queue.of_guests)) {
            (Some(event), Some(guest)) => guest < event,
            (event, _) => event.is_none(),
        };
        let from = if is_guest {
            &mut queue.of_guests
        } else {
            &mut queue.events
        };
        match from.pop_front() {
            Some((_, event)) => Some(Ok(event)),
            None => queue.is_closed.then_some(Err(Lost::Closed)),
        }
    }
}

/// What happens from the call of [`crate::Peering::events`] on.
pub struct Events(Arc<Reader>);

impl std::fmt::Debug for Events {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Events").finish_non_exhaustive()
    }
}

impl Events {
    /// Waits for the next event. Nothing is lost when this is dropped.
    ///
    /// # Errors
    ///
    /// Says how many were missed, once, or that the node is closed.
    pub async fn recv(&mut self) -> Result<Event, Lost> {
        loop {
            let rings = self.0.bell.notified();
            if let Some(given) = self.0.take() {
                return given;
            }
            rings.await;
        }
    }

    /// The next event, if there is one now.
    pub fn try_recv(&mut self) -> Option<Result<Event, Lost>> {
        self.0.take()
    }
}

/// Every reader of one node.
pub struct Readers {
    most: usize,
    readers: Mutex<Vec<Weak<Reader>>>,
}

impl Readers {
    /// Each reader keeps `most` events that it has not taken.
    pub const fn new(most: usize) -> Self {
        Self {
            most,
            readers: Mutex::new(Vec::new()),
        }
    }

    fn readers(&self) -> MutexGuard<'_, Vec<Weak<Reader>>> {
        self.readers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn add(&self, is_closed: bool) -> Events {
        let reader = Arc::new(Reader::default());
        reader.queue().is_closed = is_closed;
        self.readers().push(Arc::downgrade(&reader));
        Events(reader)
    }

    fn each(&self, mut change: impl FnMut(&mut Queue)) {
        self.readers().retain(|reader| {
            let Some(reader) = reader.upgrade() else {
                return false;
            };
            change(&mut reader.queue());
            reader.bell.notify_one();
            true
        });
    }

    pub fn send(&self, event: &Event, is_of_guest: bool) {
        self.each(|queue| {
            let place = queue.next;
            queue.next = queue.next.wrapping_add(1);
            let (events, of_guests) = &mut queue.missed;
            let (into, missed) = if is_of_guest {
                (&mut queue.of_guests, of_guests)
            } else {
                (&mut queue.events, events)
            };
            into.push_back((place, event.clone()));
            if into.len() > self.most {
                into.pop_front();
                *missed = missed.saturating_add(1);
            }
        });
    }

    pub fn close(&self) {
        self.each(|queue| queue.is_closed = true);
    }
}

#[cfg(test)]
mod tests {
    use myko_entry::{Keypair, Signer as _};
    use myko_peer::{Event, LinkId};

    use super::{Lost, Readers};

    fn opened(link: u64) -> Event {
        Event::Opened {
            link: LinkId(link),
            peer: Keypair::from_seed(&[1; 32]).public(),
        }
    }

    #[tokio::test]
    async fn guests_push_out_no_other_event() {
        let readers = Readers::new(2);
        let mut slow = readers.add(false);
        readers.send(&opened(1), false);
        for link in 2..100 {
            readers.send(&opened(link), true);
        }
        readers.send(&opened(100), false);
        let missed = Lost::Missed {
            events: 0,
            of_guests: 96,
        };
        assert_eq!(slow.recv().await, Err(missed));
        for link in [1, 98, 99, 100] {
            assert_eq!(slow.recv().await, Ok(opened(link)));
        }
        assert_eq!(slow.try_recv(), None);
        for link in 0..3 {
            readers.send(&opened(link), false);
        }
        let missed = Lost::Missed {
            events: 1,
            of_guests: 0,
        };
        assert_eq!(slow.recv().await, Err(missed));
        readers.close();
        assert_eq!(slow.recv().await, Ok(opened(1)));
        assert_eq!(slow.recv().await, Ok(opened(2)));
        assert_eq!(slow.recv().await, Err(Lost::Closed));
        assert_eq!(readers.add(true).recv().await, Err(Lost::Closed));
    }
}
