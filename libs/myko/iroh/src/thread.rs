//! The one thread that owns the node and its journal.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::endpoint::{Connection, VarInt};
use myko_entry::Signer;
use myko_journal::{Journal, JournalError};
use myko_peer::{Closing, Event, Hub, LinkId, Origin, Out};
use tokio::sync::{mpsc, oneshot};

use crate::{
    Error, Load, Shared,
    inbox::{Arrived, Lane, Read, Waiting},
};

/// A connection as this thread holds it.
struct Line {
    connection: Connection,
    frames: mpsc::UnboundedSender<Vec<u8>>,
    longest: Arc<AtomicUsize>,
}

/// The frames that were taken, each with who waits to read the next.
type Taken = Vec<(LinkId, oneshot::Sender<()>)>;

struct Owner<J: Journal, S: Signer> {
    shared: Arc<Shared<J, S>>,
    hub: Hub<J, S>,
    started: Instant,
    ticked: Instant,
    lanes: BTreeMap<LinkId, Lane>,
    lines: BTreeMap<LinkId, Line>,
    waiting: Waiting,
    /// Whose frame was taken last, so that each connection gets its turn.
    last: Option<LinkId>,
    /// How many strangers were turned away since the last tick, and why.
    turned_away: BTreeMap<Option<Closing>, u64>,
}

/// Says that the thread is done, however it ends.
struct End<J: Journal, S: Signer>(Arc<Shared<J, S>>);

impl<J: Journal, S: Signer> Drop for End<J, S> {
    fn drop(&mut self) {
        self.0.inbox.end();
    }
}

/// Opens the node on a new thread and has it run there.
pub async fn start<J: Journal + 'static, S: Signer + 'static>(
    shared: Arc<Shared<J, S>>,
    run: [u8; 16],
    open: impl FnOnce(myko_peer::Options, [u8; 16]) -> Result<Hub<J, S>, JournalError> + Send + 'static,
) -> Result<(), Error> {
    let (sender, opened) = oneshot::channel();
    let work = move || {
        let _end = End(Arc::clone(&shared));
        match open(shared.options.peer.clone(), run) {
            Err(error) => {
                sender.send(Err(Error::Stopped(error))).ok();
            }
            Ok(hub) => {
                sender.send(Ok(())).ok();
                let now = Instant::now();
                Owner {
                    shared,
                    hub,
                    started: now,
                    ticked: now,
                    lanes: BTreeMap::new(),
                    lines: BTreeMap::new(),
                    waiting: Waiting::new(),
                    last: None,
                    turned_away: BTreeMap::new(),
                }
                .run();
            }
        }
    };
    std::thread::Builder::new()
        .name("myko-node".into())
        .spawn(work)
        .map_err(|error| Error::Stopped(JournalError(format!("no thread: {error}"))))?;
    opened.await.map_err(|_| Error::Closed)?
}

impl<J: Journal, S: Signer> Owner<J, S> {
    fn run(mut self) {
        let every = Duration::from_millis(self.shared.options.tick_ms.max(1));
        loop {
            let rest = if self.lanes.is_empty() {
                every.saturating_sub(self.ticked.elapsed())
            } else {
                Duration::ZERO
            };
            let batch = self.shared.inbox.take(rest);
            let started = Instant::now();
            let mut load = Load::default();
            let mut read = Taken::new();
            for work in batch.works {
                let started = Instant::now();
                work(&mut self.hub, &mut self.waiting);
                load.work = load.work.max(started.elapsed());
            }
            let arrived = Instant::now();
            for (id, new) in batch.lanes {
                self.merge(id, new, &mut read);
            }
            load.arrivals = arrived.elapsed();
            self.take_frames(&mut read, &mut load);
            self.take_ends();
            if batch.stopping {
                self.hub.leave();
            }
            if self.ticked.elapsed() >= every {
                self.ticked = Instant::now();
                self.hub.tick(self.now());
                self.say_turned_away();
                load.tick = self.ticked.elapsed();
            }
            let released = Instant::now();
            self.release();
            load.release = released.elapsed();
            load.round = started.elapsed();
            self.shared.note_load(&load);
            for (id, next) in read {
                if self.lines.contains_key(&id) {
                    next.send(()).ok();
                }
            }
            if batch.stopping {
                return self.say_turned_away();
            }
        }
    }

    fn now(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn merge(&mut self, id: LinkId, mut new: Lane, read: &mut Taken) {
        if let Some(fresh) = new.fresh {
            let origin = Origin(*fresh.connection.remote_id().as_bytes());
            self.lines.insert(
                id,
                Line {
                    connection: fresh.connection,
                    frames: fresh.frames,
                    longest: fresh.longest,
                },
            );
            let now = self.now();
            self.hub
                .attach(id, fresh.binding, Some(origin), fresh.dialed, now);
            // NOTE(ts): a proof that is here already counts before the next
            // connection asks for a place.
            if let Some(arrived) = new.frame.take() {
                self.hear(id, arrived, read);
            }
        }
        for _ in 0..new.taken {
            self.hub.sent(id);
        }
        if new.frame.is_none() && new.broke.is_none() && !new.closed {
            return;
        }
        let lane = self.lanes.entry(id).or_default();
        lane.frame = new.frame.or_else(|| lane.frame.take());
        lane.broke = new.broke.or(lane.broke);
        lane.closed |= new.closed;
    }

    /// Takes one frame of each connection that has one, for as long as a
    /// round lasts, those of strangers last.
    fn take_frames(&mut self, read: &mut Taken, load: &mut Load) {
        let most = Duration::from_millis(self.shared.options.round_ms);
        let started = Instant::now();
        let ready = |(id, lane): (&LinkId, &Lane)| lane.frame.is_some().then_some(*id);
        let last = self.last;
        let mut order: Vec<_> = self.lanes.iter().filter_map(ready).collect();
        order.sort_by_cached_key(|id| (!self.hub.is_familiar(*id), Some(*id) <= last, *id));
        for id in order {
            let frame = self.lanes.get_mut(&id).and_then(|lane| lane.frame.take());
            if let Some(arrived) = frame {
                let started = Instant::now();
                self.hear(id, arrived, read);
                self.last = Some(id);
                load.frame = load.frame.max(started.elapsed());
            }
            if started.elapsed() >= most {
                break;
            }
        }
    }

    fn hear(&mut self, id: LinkId, arrived: Arrived, read: &mut Taken) {
        let now = self.now();
        match arrived.read {
            Read::Proof(proof) => self.hub.proved(id, proof, now),
            Read::Frame(bytes) => self.hub.received(id, &bytes, now),
        }
        read.push((id, arrived.next));
    }

    /// Says how many strangers were turned away, in few words however many
    /// there were.
    fn say_turned_away(&mut self) {
        for (why, count) in std::mem::take(&mut self.turned_away) {
            let cause = why.map_or_else(|| "they left".to_owned(), |why| why.to_string());
            tracing::info!(count, cause, "connections that proved no key are closed");
            let event = Event::TurnedAway { why, count };
            self.shared.events.send(event).ok();
        }
    }

    /// Ends the connections that broke or are gone and whose last frame was
    /// taken.
    fn take_ends(&mut self) {
        let now = self.now();
        let (hub, lines) = (&mut self.hub, &mut self.lines);
        self.lanes.retain(|id, lane| {
            if lane.frame.is_some() {
                return true;
            }
            if let Some(why) = lane.broke.take() {
                hub.broke(*id, why, now);
            }
            if lane.closed {
                hub.closed(*id, now);
                lines.remove(id);
            }
            false
        });
    }

    fn release(&mut self) {
        let released = self.hub.release(self.now());
        for out in released.out {
            match out {
                Out::Send(id, bytes) => {
                    if let Some(line) = self.lines.get(&id) {
                        line.frames.send(bytes).ok();
                    }
                }
                Out::Longest(id, most) => {
                    if let Some(line) = self.lines.get(&id) {
                        line.longest.store(most, Ordering::Release);
                    }
                }
                Out::Close(id, why) => {
                    if let Some(line) = self.lines.remove(&id) {
                        let text = why.to_string();
                        line.connection.close(VarInt::from_u32(1), text.as_bytes());
                    }
                }
            }
        }
        let is_other = released
            .events
            .iter()
            .any(|event| matches!(event, Event::Opened { .. } | Event::Closed { .. }));
        if is_other {
            let open = self.hub.connected().collect();
            self.shared.inbox.open.send_replace(open);
        }
        for event in released.events {
            match event {
                Event::Answered { peer, ask, outcome } => {
                    if let Some(sender) = self.waiting.remove(&(peer, ask)) {
                        sender.send(outcome).ok();
                    }
                }
                Event::Closed {
                    peer: None,
                    dialed: None,
                    why,
                    ..
                } => {
                    let count = self.turned_away.entry(why).or_default();
                    *count = count.saturating_add(1);
                }
                event => {
                    self.shared.events.send(event).ok();
                }
            }
        }
    }
}
