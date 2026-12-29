//! The loop of the one thread that owns the node and its journal, one round at a
//! time.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fmt,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::{
    Endpoint, EndpointId,
    endpoint::{Connection, VarInt},
};
use myko_entry::Signer;
use myko_journal::{Journal, JournalError};
use myko_node::Hands;
use myko_peer::{Channel, Class, Closing, Each, Event, Hub, LinkId, Origin, Out, Turns};
use tokio::sync::{mpsc, oneshot};

use crate::{
    Error, Load, Peering, Shared,
    inbox::{Arrived, Lane, Read, Waiting, Work},
    link::refuse,
};

/// A connection as this thread holds it.
struct Line {
    connection: Connection,
    frames: Each<mpsc::UnboundedSender<Vec<u8>>>,
    ready: Option<oneshot::Sender<()>>,
    longest: Arc<AtomicUsize>,
    /// Whether [`Channel::First`] had the last turn, and which of the others
    /// had one last.
    was_first: bool,
    last: Option<Channel>,
    /// Whether the last turn went to what the peer is given without asking.
    was_run: bool,
}

impl Line {
    /// How long the path that is used takes there and back.
    fn millis(&self) -> Option<u64> {
        let paths = self.connection.paths();
        let used = paths.iter().find(iroh::endpoint::Path::is_selected)?;
        u64::try_from(used.rtt().as_millis()).ok()
    }
}

/// Who waits to read the frame after a proof that was taken.
type Taken = Vec<(LinkId, oneshot::Sender<()>)>;

/// What a turn left to do for a connection.
enum Left {
    Nothing,
    /// It can have another turn in this round.
    More,
    /// Nothing more can be done for it before the next round.
    Later,
}

struct Owner<J: Journal, S: Signer> {
    shared: Arc<Shared<J, S>>,
    hub: Hub<J, S>,
    clock: Clock,
    ticked: Instant,
    /// How long the last flush took.
    flushed: Duration,
    rest: Rest,
    works: VecDeque<Work<J, S>>,
    /// What waits of each connection. One that is in here waits for its turn.
    lanes: BTreeMap<LinkId, Lane>,
    turns: Turns,
    comers: Comers,
    lines: BTreeMap<LinkId, Line>,
    waiting: Waiting,
    /// The connections of guests, as they were when they opened.
    guests: BTreeSet<LinkId>,
    /// How many strangers were turned away since the last tick, and why.
    turned_away: BTreeMap<Option<Closing>, u64>,
}

/// The time by which peers are judged. While this thread is kept by one thing
/// for long it hears nobody, so of such a time only a little counts.
struct Clock {
    now: Duration,
    looked: Instant,
    most: Duration,
}

impl Clock {
    fn now(&mut self) -> u64 {
        let passed = self.looked.elapsed();
        self.looked = Instant::now();
        self.now = self.now.saturating_add(passed.min(self.most));
        u64::try_from(self.now.as_millis()).unwrap_or(u64::MAX)
    }
}

/// The time after a slow round with a walk in it, in which no walk is heard.
///
/// A peer that catches up has the next reply here before the last one is
/// stored. Without this each thing that must not wait would come behind a
/// reply, on its way out and once more on its way back.
#[derive(Default)]
struct Rest {
    until: Option<Instant>,
    /// Whether this round heard something of a walk.
    is_walk: bool,
    /// Whether this round did anything for a connection.
    has_done: bool,
}

impl Rest {
    /// How much of it is left.
    fn left(&mut self) -> Option<Duration> {
        let left = self.until?.saturating_duration_since(Instant::now());
        if left.is_zero() {
            self.until = None;
        }
        self.until.map(|_| left)
    }

    /// A round ended, and its flush took so long. The rest is one part of so
    /// many of that, and there is none for 0.
    fn ended(&mut self, flush: Duration, slow: Duration, part: u32) {
        if std::mem::take(&mut self.is_walk) && flush >= slow {
            let rest = flush.checked_div(part);
            self.until = rest.and_then(|rest| Instant::now().checked_add(rest));
        }
    }
}

/// The connections that others opened and whose first turn did not come yet.
/// They have the same places as those that proved no key, so a crowd takes no
/// more memory by being quicker than this thread.
#[derive(Default)]
struct Comers {
    /// One of each endpoint.
    from: BTreeMap<EndpointId, LinkId>,
    /// Those from endpoints that are not known, the oldest first.
    strangers: BTreeSet<LinkId>,
}

impl Comers {
    /// Gives a new connection a place, and answers which ones lose theirs, by
    /// the rules that the hub has for the same after the first turn.
    fn come(
        &mut self,
        id: LinkId,
        from: EndpointId,
        is_stranger: bool,
        places: usize,
    ) -> Vec<(LinkId, Closing)> {
        let mut out = Vec::new();
        if let Some(older) = self.from.insert(from, id) {
            self.strangers.remove(&older);
            out.push((older, Closing::Again));
        }
        if is_stranger {
            self.strangers.insert(id);
        }
        while self.strangers.len() > places
            && let Some(oldest) = self.strangers.pop_first()
        {
            out.push((oldest, Closing::Busy));
        }
        out
    }

    fn leave(&mut self, id: LinkId, from: EndpointId) {
        self.strangers.remove(&id);
        if self.from.get(&from) == Some(&id) {
            self.from.remove(&from);
        }
    }
}

/// So many threads, which last as long as one piece of work.
struct Crew(usize);

impl Hands for Crew {
    fn each(&self, count: usize, work: &(dyn Fn(usize) + Sync)) {
        let next = AtomicUsize::new(0);
        let run = || {
            loop {
                let at = next.fetch_add(1, Ordering::Relaxed);
                if at >= count {
                    break;
                }
                work(at);
            }
        };
        std::thread::scope(|scope| {
            for _ in 1..self.0.min(count) {
                // NOTE(ts): without another thread this one does more of it.
                std::thread::Builder::new().spawn_scoped(scope, run).ok();
            }
            run();
        });
    }
}

/// Says that the thread is done, however it ends.
struct End<J: Journal, S: Signer>(Arc<Shared<J, S>>);

impl<J: Journal, S: Signer> Drop for End<J, S> {
    fn drop(&mut self) {
        self.0.inbox.end();
        self.0.readers.close();
    }
}

/// What a round came to.
#[derive(Debug)]
#[must_use]
pub struct Stepped<T> {
    /// What the caller's own work gave.
    pub given: T,
    /// Whether the node was told to stop. No connection is left then. Drop the
    /// [`Stepper`], which closes the journal.
    pub is_over: bool,
}

/// A round that heard its peers and has sent nothing yet, see
/// [`Stepper::hear`].
#[must_use]
pub struct Heard {
    started: Instant,
    load: Load,
    read: Taken,
    is_over: bool,
}

impl fmt::Debug for Heard {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Heard")
            .field("is_over", &self.is_over)
            .finish_non_exhaustive()
    }
}

/// A node, its journal and its connections, for a thread that does more than that.
///
/// It does nothing by itself. One thread has it, sleeps no longer than
/// [`Stepper::rest`] says, and calls [`Stepper::step`] then or when it is woken.
/// See [`crate::Peering::stepped`].
///
/// To drop it closes the node.
pub struct Stepper<J: Journal, S: Signer> {
    // NOTE(ts): they are dropped in this order. The journal is closed before
    // anybody hears that the node is.
    owner: Owner<J, S>,
    _end: End<J, S>,
}

impl<J: Journal, S: Signer> fmt::Debug for Stepper<J, S> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Stepper").finish_non_exhaustive()
    }
}

impl<J: Journal, S: Signer> Stepper<J, S> {
    pub(crate) fn new(
        shared: Arc<Shared<J, S>>,
        run: [u8; 16],
        open: impl FnOnce(myko_peer::Options, [u8; 16]) -> Result<Hub<J, S>, JournalError>,
    ) -> Result<Self, Error> {
        let end = End(Arc::clone(&shared));
        let mut hub = open(shared.options.peer.clone(), run).map_err(Error::Stopped)?;
        if shared.options.check_threads > 1 {
            hub.lend(Some(Box::new(Crew(shared.options.check_threads))));
        }
        let now = Instant::now();
        let tick = Duration::from_millis(shared.options.tick_ms.max(1));
        let owner = Owner {
            shared,
            turns: Turns::new(&hub.options().shares),
            hub,
            clock: Clock {
                now: Duration::ZERO,
                looked: now,
                // Two ticks, so that a thread that is only a little late loses
                // nothing.
                most: tick.saturating_mul(2),
            },
            ticked: now,
            flushed: Duration::ZERO,
            rest: Rest::default(),
            works: VecDeque::new(),
            lanes: BTreeMap::new(),
            comers: Comers::default(),
            lines: BTreeMap::new(),
            waiting: Waiting::new(),
            guests: BTreeSet::new(),
            turned_away: BTreeMap::new(),
        };
        Ok(Self { owner, _end: end })
    }

    /// The node and its connections, to read. What changes them goes into a
    /// [`Stepper::step`].
    #[must_use]
    pub const fn hub(&self) -> &Hub<J, S> {
        &self.owner.hub
    }

    /// How long the thread may sleep before the next round, unless it is woken.
    /// Nothing when there is something to do.
    pub fn rest(&mut self) -> Duration {
        if self.owner.shared.inbox.is_empty() {
            self.owner.wait()
        } else {
            Duration::ZERO
        }
    }

    /// One round. First `work`, all of it. Then what the program left with the
    /// [`crate::Peering`] and the turns of the peers, each for as long as
    /// [`crate::Options`] says and not at all when there is none. Then all that
    /// was written is stored at once, and then it is sent what rests on it.
    ///
    /// So what `work` wrote is stored when this returns, unless
    /// [`Hub::stopped`] says that the journal failed. A write through
    /// [`Hub::local`] does not wait for that. It is a commit of its own, and
    /// each one waits for the disk before the next begins.
    ///
    /// When `work` panics and the caller goes on after that, the rest of the
    /// round comes with the next one, and nothing that arrived is lost.
    pub fn step<T>(&mut self, work: impl FnOnce(&mut Hub<J, S>) -> T) -> Stepped<T> {
        self.owner.step(work)
    }

    /// The first part of [`Stepper::step`], for a journal that keeps what the
    /// hub flushes in memory until the caller stores it. `work` runs, the
    /// peers are heard, and the hub flushes. Nothing is sent. The caller then
    /// makes the journal durable and calls [`Stepper::send`]. A round that the
    /// caller could not store is dropped, and then nothing of it leaves.
    pub fn hear<T>(&mut self, work: impl FnOnce(&mut Hub<J, S>) -> T) -> (T, Heard) {
        self.owner.hear_all(work)
    }

    /// The second part: sends what rests on what the journal holds now.
    /// Returns whether the node was told to stop, as [`Stepped::is_over`].
    pub fn send(&mut self, heard: Heard) -> bool {
        self.owner.send_all(heard)
    }

    /// The node and its connections, for the thread that steps them. What is
    /// written through this is sent with the next round.
    pub const fn hub_mut(&mut self) -> &mut Hub<J, S> {
        &mut self.owner.hub
    }

    /// Puts another hub in the place of the one that is here, and returns
    /// that one. Every connection is closed, and whoever dials does so again.
    /// It is for a node whose journal failed and was opened again. The new hub
    /// knows no peer by name yet.
    pub fn replace(&mut self, hub: Hub<J, S>) -> Hub<J, S> {
        let old = std::mem::replace(&mut self.owner.hub, hub);
        self.owner.forget_all();
        old
    }
}

/// Opens the node on a new thread and has it run there.
pub async fn start<J: Journal + 'static, S: Signer + 'static>(
    endpoint: Endpoint,
    options: crate::Options,
    open: impl FnOnce(myko_peer::Options, [u8; 16]) -> Result<Hub<J, S>, JournalError> + Send + 'static,
) -> Result<Peering<J, S>, Error> {
    let (sender, opened) = oneshot::channel();
    let runtime = tokio::runtime::Handle::current();
    let work = move || {
        let thread = std::thread::current();
        let wake = move || thread.unpark();
        let entered = runtime.enter();
        let made = Peering::stepped(endpoint, options, wake, open);
        drop(entered);
        let mut node = match made {
            Err(error) => {
                sender.send(Err(error)).ok();
                return;
            }
            Ok((handle, node)) => {
                sender.send(Ok(handle)).ok();
                node
            }
        };
        loop {
            let rest = node.rest();
            // NOTE(ts): a call that comes before this ends it at once.
            if !rest.is_zero() {
                std::thread::park_timeout(rest);
            } else if node.step(|_| ()).is_over {
                return;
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
    fn every(&self) -> Duration {
        Duration::from_millis(self.shared.options.tick_ms.max(1))
    }

    /// How long there is nothing to do, when nothing new comes.
    fn wait(&mut self) -> Duration {
        let tick = self.every().saturating_sub(self.ticked.elapsed());
        match self.rest.left() {
            _ if !self.works.is_empty() => Duration::ZERO,
            _ if self.turns.is_empty() => tick,
            Some(left) if !self.rest.has_done => left.min(tick),
            _ => Duration::ZERO,
        }
    }

    /// One round. In it the program's own work goes first and for a time only,
    /// then the connections take turns for a time, then all that was written is
    /// stored at once, and then it is sent what rests on it. So whoever waits
    /// for a turn waits for no more than the rest of one round and for its share
    /// of the next ones.
    fn step<T>(&mut self, own: impl FnOnce(&mut Hub<J, S>) -> T) -> Stepped<T> {
        let (given, heard) = self.hear_all(own);
        Stepped {
            given,
            is_over: self.send_all(heard),
        }
    }

    /// The first part of a round, up to the flush of the hub.
    fn hear_all<T>(&mut self, own: impl FnOnce(&mut Hub<J, S>) -> T) -> (T, Heard) {
        self.rest.has_done = false;
        let started = Instant::now();
        let mut load = Load::default();
        let mut read = Taken::new();
        let given = own(&mut self.hub);
        // NOTE(ts): after the caller's work. What was taken before it would be
        // lost with a panic in there that the caller catches.
        let batch = self.shared.inbox.take();
        load.work = started.elapsed();
        let arrived = Instant::now();
        for (id, new) in batch.lanes {
            self.merge(id, new);
        }
        load.arrivals = arrived.elapsed();
        self.works.extend(batch.works);
        self.do_works(batch.stopping, &mut load);
        let rest = started.elapsed().saturating_add(self.flushed);
        let writers = self.take_turns(rest, &mut read, &mut load);
        if batch.stopping {
            self.hub.leave();
        }
        if self.ticked.elapsed() >= self.every() {
            self.ticked = Instant::now();
            let now = self.clock.now();
            for (id, lane) in &self.lanes {
                for channel in Channel::ALL {
                    if lane.frames.of(channel).is_some() {
                        self.hub.waits(*id, channel, now);
                    }
                }
            }
            self.hub.tick(now);
            self.say_turned_away();
            load.tick = self.ticked.elapsed();
        }
        let flushed = Instant::now();
        self.hub.flush();
        load.flush = flushed.elapsed();
        self.flushed = load.flush;
        let millis = u64::try_from(load.flush.as_millis()).unwrap_or(u64::MAX);
        self.hub.stored(millis);
        let slow = Duration::from_millis(self.hub.options().slow_ms);
        let part = self.shared.options.rest_part;
        self.rest.ended(load.flush, slow, part);
        // NOTE(ts): everybody waits for the disk, so those who had it
        // write pay for that with their next turns.
        for class in &writers {
            let part = u128::try_from(writers.len()).unwrap_or(1);
            let cost = load.flush.as_nanos().checked_div(part).unwrap_or(0);
            self.turns
                .took(*class, u64::try_from(cost).unwrap_or(u64::MAX));
        }
        let heard = Heard {
            started,
            load,
            read,
            is_over: batch.stopping,
        };
        (given, heard)
    }

    /// The rest of a round: what rests on what is stored leaves. Returns
    /// whether the node was told to stop.
    fn send_all(&mut self, heard: Heard) -> bool {
        let Heard {
            started,
            mut load,
            read,
            is_over,
        } = heard;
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
        if is_over {
            self.say_turned_away();
        }
        is_over
    }

    /// Lets go of every connection, for a hub that is put in the place of one
    /// whose journal failed. Whoever dials does so again.
    fn forget_all(&mut self) {
        for (_, line) in std::mem::take(&mut self.lines) {
            line.connection
                .close(VarInt::from_u32(1), b"the node opens again");
        }
        self.lanes.clear();
        self.guests.clear();
        self.comers = Comers::default();
        self.waiting = Waiting::new();
        self.turns = Turns::new(&self.hub.options().shares);
        self.shared.inbox.open.send_replace(BTreeSet::new());
    }

    /// Does the program's own work for as long as the options say, and all of
    /// it when the node is about to stop.
    fn do_works(&mut self, all: bool, load: &mut Load) {
        let most = Duration::from_millis(self.shared.options.work_ms);
        let began = Instant::now();
        while let Some(work) = self.works.pop_front() {
            let started = Instant::now();
            work(&mut self.hub, &mut self.waiting);
            load.work = load.work.max(started.elapsed());
            if !all && began.elapsed() >= most {
                break;
            }
        }
    }

    /// Takes in what arrived of a connection. It costs little, whatever it
    /// is. All else waits for its turn.
    fn merge(&mut self, id: LinkId, mut new: Lane) {
        let mut class = self.hub.class(id);
        if let Some(fresh) = &new.fresh {
            let from = fresh.connection.remote_id();
            if fresh.dialed.is_some() {
                class = Class::Named;
            } else {
                class = self.hub.class_of(Some(Origin(*from.as_bytes())));
                let places = self.shared.options.peer.strangers;
                let is_stranger = class == Class::Proving;
                for (id, why) in self.comers.come(id, from, is_stranger, places) {
                    self.turn_away(id, why);
                }
            }
        } else if !self.lines.contains_key(&id) && !self.lanes.contains_key(&id) {
            // It was closed here, and its task did not know yet.
            return;
        }
        let now = self.clock.now();
        for channel in Channel::ALL {
            for _ in 0..*new.taken.of(channel) {
                self.hub.sent(id, channel);
            }
            if let Some(bytes) = *new.moved.of(channel) {
                self.hub.moved(id, channel, bytes, now);
            }
        }
        if new.fresh.is_none() && !new.has_frame() && new.broke.is_none() && !new.closed {
            if self.hub.goes_on(id) {
                self.turns.wait(class, id);
            }
            return;
        }
        let lane = self.lanes.entry(id).or_default();
        lane.fresh = new.fresh.or_else(|| lane.fresh.take());
        for channel in Channel::ALL {
            if let Some(frame) = new.frames.of_mut(channel).take() {
                *lane.frames.of_mut(channel) = Some(frame);
            }
        }
        lane.broke = new.broke.or(lane.broke);
        lane.closed |= new.closed;
        self.turns.wait(class, id);
    }

    /// Closes a connection that the hub never heard of.
    fn turn_away(&mut self, id: LinkId, why: Closing) {
        if let Some(fresh) = self.lanes.remove(&id).and_then(|lane| lane.fresh) {
            self.comers.leave(id, fresh.connection.remote_id());
            refuse(&fresh.connection);
            let count = self.turned_away.entry(Some(why)).or_default();
            *count = count.saturating_add(1);
        }
    }

    /// Gives each connection that has something to do a turn, and those that
    /// have more to do another one after all others, for as long as a round lasts.
    /// Answers the classes that had something written.
    ///
    /// `rest` is what the rest of a round takes. The peers have a part of that at
    /// the least. So what they ask for takes so many times as long as the work on
    /// it, and not a number of rounds, which last as long as the program and the
    /// disk have them.
    ///
    /// There is one frame here of each channel. So a connection that got a
    /// turn for each would get one for each channel it uses.
    fn take_turns(&mut self, rest: Duration, read: &mut Taken, load: &mut Load) -> BTreeSet<Class> {
        let options = &self.shared.options;
        let part = rest.checked_div(options.round_part).unwrap_or_default();
        let most = Duration::from_millis(options.round_ms).max(part);
        let began = Instant::now();
        let mut writers = BTreeSet::new();
        let mut has_more = Vec::new();
        while let Some((class, id)) = self.turns.take_turn() {
            let started = Instant::now();
            let before = self.hub.writes();
            let lane = self.lanes.remove(&id).unwrap_or_default();
            let left = self.serve(id, lane, read);
            if self.hub.writes() != before {
                writers.insert(class);
            }
            let took = started.elapsed();
            let nanos = u64::try_from(took.as_nanos()).unwrap_or(u64::MAX);
            self.turns.took(class, nanos);
            load.turn = load.turn.max(took);
            let passed = began.elapsed();
            match left {
                Left::Nothing => {}
                Left::More if passed < part => self.turns.wait(self.hub.class(id), id),
                Left::More | Left::Later => has_more.push(id),
            }
            if passed >= most {
                break;
            }
        }
        for id in has_more {
            self.turns.wait(self.hub.class(id), id);
        }
        writers
    }

    /// One turn of a connection: it is let in, and one frame of it is heard,
    /// whichever channel that is on, or it is given one more reply of what it
    /// need not ask for. It is let go when it is gone and all of it was heard.
    fn serve(&mut self, id: LinkId, mut lane: Lane, read: &mut Taken) -> Left {
        let now = self.clock.now();
        let is_resting = self.rest.left().is_some();
        if let Some(fresh) = lane.fresh.take() {
            let from = fresh.connection.remote_id();
            self.comers.leave(id, from);
            if lane.closed && fresh.dialed.is_none() {
                let count = self.turned_away.entry(None).or_default();
                *count = count.saturating_add(1);
                return Left::Nothing;
            }
            self.lines.insert(
                id,
                Line {
                    connection: fresh.connection,
                    frames: fresh.frames,
                    ready: Some(fresh.ready),
                    was_first: false,
                    last: None,
                    was_run: false,
                    longest: fresh.longest,
                },
            );
            let origin = Origin(*from.as_bytes());
            self.hub
                .attach(id, fresh.binding, Some(origin), fresh.dialed, now);
        }
        let Some(open) = self.lines.get_mut(&id) else {
            return Left::Nothing;
        };
        let is_walk = |channel| matches!(channel, Channel::Walk | Channel::Bulk);
        let has_some = |channel| {
            lane.frames.of(channel).is_some()
                && !(is_resting && is_walk(channel))
                && self.hub.takes(id, channel)
        };
        let next = Channel::next(open.was_first, open.last, has_some);
        // NOTE(ts): the asks that are worked on and the frames take turns, and
        // what must not wait goes before both, though not twice in a row.
        let is_run = self.hub.goes_on(id)
            && match next {
                None => true,
                Some(Channel::First) => open.was_first,
                Some(_) => !open.was_run,
            };
        open.was_run = is_run;
        let has_done = is_run || next.is_some();
        self.rest.has_done |= has_done;
        let more = if has_done { Left::More } else { Left::Later };
        self.rest.is_walk |= !is_run && next.is_some_and(is_walk);
        if is_run {
            open.was_first = false;
            self.hub.go_on_with(id, now);
        } else if let Some(channel) = next {
            open.was_first = channel == Channel::First;
            if !open.was_first {
                open.last = Some(channel);
            }
            if let Some(arrived) = lane.frames.of_mut(channel).take() {
                self.hear((id, channel), arrived, read);
            }
        }
        if lane.has_frame() {
            self.lanes.insert(id, lane);
            return more;
        }
        if let Some(why) = lane.broke {
            self.hub.broke(id, why, now);
        }
        if lane.closed {
            self.hub.closed(id, now);
            self.lines.remove(&id);
        }
        if self.hub.goes_on(id) {
            more
        } else {
            Left::Nothing
        }
    }

    fn hear(&mut self, (id, channel): (LinkId, Channel), arrived: Arrived, read: &mut Taken) {
        let now = self.clock.now();
        match arrived.read {
            // NOTE(ts): how long the next frame may be is known only after
            // the round.
            Read::Proof(proof) => {
                self.hub.proved(id, proof, now);
                read.push((id, arrived.next));
            }
            // NOTE(ts): the next one is read while this one is heard. After it,
            // a peer that uses one channel would miss each second round, and
            // one that uses more would not.
            Read::Frame(bytes) => {
                arrived.next.send(()).ok();
                if let Some(line) = self.lines.get(&id).and_then(Line::millis) {
                    self.hub.line(id, line);
                }
                self.hub.received(id, channel, &bytes, now);
            }
        }
    }

    /// Says how many strangers were turned away, in few words however many
    /// there were.
    fn say_turned_away(&mut self) {
        for (why, count) in std::mem::take(&mut self.turned_away) {
            let cause = why.map_or_else(|| "they left".to_owned(), |why| why.to_string());
            tracing::info!(count, cause, "connections that proved no key are closed");
            let event = Event::TurnedAway { why, count };
            self.shared.readers.send(&event, false);
        }
    }

    fn release(&mut self) {
        let now = self.clock.now();
        let released = self.hub.release(now);
        for out in released.out {
            match out {
                Out::Send(id, channel, bytes) => {
                    if let Some(line) = self.lines.get(&id) {
                        line.frames.of(channel).send(bytes).ok();
                    }
                }
                Out::Ready(id) => {
                    let line = self.lines.get_mut(&id);
                    if let Some(ready) = line.and_then(|line| line.ready.take()) {
                        ready.send(()).ok();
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
        let mut is_other = false;
        for event in released.events {
            match event {
                Event::Answered { peer, ask, outcome } => {
                    if let Some(sender) = self.waiting.remove(&(peer, ask)) {
                        sender.send(outcome).ok();
                    } else {
                        // Whoever steps the hub asked it directly, and reads
                        // the answer among the events.
                        let event = Event::Answered { peer, ask, outcome };
                        self.shared.readers.send(&event, false);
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
                    if let Event::AtFault { peer, root, fault } = &event {
                        tracing::warn!(%peer, %root, ?fault, "a peer did not answer as a node does");
                    }
                    let is_of_guest = self.is_of_guest(&event);
                    is_other |= !is_of_guest
                        && matches!(event, Event::Opened { .. } | Event::Closed { .. });
                    self.shared.readers.send(&event, is_of_guest);
                }
            }
        }
        // NOTE(ts): every task that dials hears of this, so guests that come
        // and go do not show in it.
        if is_other {
            let named = self.hub.connected().filter(|peer| self.hub.is_named(peer));
            self.shared.inbox.open.send_replace(named.collect());
        }
    }

    fn is_of_guest(&mut self, event: &Event) -> bool {
        match event {
            Event::Opened { link, .. } if self.hub.class(*link) == Class::Guest => {
                self.guests.insert(*link)
            }
            Event::Closed {
                link,
                peer: Some(peer),
                ..
            } => self.guests.remove(link) && !self.hub.is_named(peer),
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use iroh::SecretKey;
    use myko_peer::{Closing, LinkId};

    use super::{Clock, Comers, Rest};

    #[test]
    fn those_that_wait_for_a_first_turn_have_the_places_of_strangers() {
        let from = |number: u8| SecretKey::from_bytes(&[number; 32]).public();
        let mut comers = Comers::default();
        let mut come =
            |id, number, is_stranger| comers.come(LinkId(id), from(number), is_stranger, 2);
        assert_eq!(come(1, 1, true), []);
        assert_eq!(come(2, 2, false), []);
        assert_eq!(come(3, 3, true), []);
        // The oldest stranger goes, and not the one from a known endpoint.
        assert_eq!(come(4, 4, true), [(LinkId(1), Closing::Busy)]);
        // An endpoint has one place.
        assert_eq!(come(5, 3, true), [(LinkId(3), Closing::Again)]);
        assert_eq!(come(6, 2, false), [(LinkId(2), Closing::Again)]);
        comers.leave(LinkId(5), from(3));
        assert_eq!(comers.come(LinkId(7), from(7), true, 2), []);
    }

    #[test]
    fn walks_rest_after_a_slow_round_with_one() {
        let (slow, minute) = (Duration::from_millis(20), Duration::from_mins(1));
        let mut rest = Rest::default();
        let mut ends = |is_walk, flush, part| {
            rest.is_walk = is_walk;
            rest.ended(flush, slow, part);
            let left = rest.left();
            rest.until = None;
            left
        };
        assert_eq!(ends(true, Duration::from_millis(19), 1), None);
        assert_eq!(ends(false, minute, 4), None);
        assert_eq!(ends(true, minute, 0), None);
        let left = ends(true, minute, 4).unwrap_or_default();
        assert!(left > Duration::from_secs(14) && left <= Duration::from_secs(15));
        // It is over by itself.
        rest.is_walk = true;
        rest.ended(slow, slow, 20);
        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(rest.left(), None);
    }

    #[test]
    fn the_time_that_the_thread_was_kept_counts_against_nobody() {
        let minute = Duration::from_mins(1);
        let mut clock = Clock {
            now: Duration::ZERO,
            looked: Instant::now()
                .checked_sub(minute)
                .unwrap_or_else(Instant::now),
            most: Duration::from_millis(500),
        };
        assert_eq!(clock.now(), 500);
        let next = clock.now();
        assert!(next < 600, "{next}");
        std::thread::sleep(Duration::from_millis(30));
        assert!(clock.now() >= next.saturating_add(29));
    }
}
