//! What a source can make a node hold and how long it can go on, over real
//! connections on this machine. The source is played by hand.

#![allow(
    clippy::arithmetic_side_effects,
    clippy::panic_in_result_fn,
    clippy::print_stdout
)]

mod common;

use std::{
    alloc::{GlobalAlloc, Layout, System},
    collections::VecDeque,
    sync::atomic::{AtomicUsize, Ordering},
    time::{Duration, Instant},
};

use common::{Opened, Outcome, Station, Stranger, keys, scratch, station};
use myko_entry::{Ask, Reply, Root, Signer as _};
use myko_iroh::Options;
use myko_peer::{About, Channel, Closing, Event, Frame, Outcome as Given, Terms, kind};
use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

const MIB: usize = 1 << 20;
const PART: usize = 64 * 1024;

struct Counting;

static HOLDS: AtomicUsize = AtomicUsize::new(0);
static MOST: AtomicUsize = AtomicUsize::new(0);

fn holds(more: usize) {
    let now = HOLDS.fetch_add(more, Ordering::Relaxed).wrapping_add(more);
    MOST.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every call is handed to `System` unchanged.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        holds(layout.size());
        // SAFETY: with the caller's layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        HOLDS.fetch_sub(layout.size(), Ordering::Relaxed);
        // SAFETY: with the caller's pointer and layout.
        unsafe { System.dealloc(at, layout) }
    }

    // NOTE(ts): long ones are moved by the system without a second copy.
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        HOLDS.fetch_sub(layout.size(), Ordering::Relaxed);
        holds(size);
        // SAFETY: with the caller's pointer, layout and size.
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static COUNTING: Counting = Counting;

/// A node that lacks a project, one that has it, and a third of the same owner
/// that is played by hand and says what the second one would.
struct Case {
    asker: Station,
    source: Station,
    connection: iroh::endpoint::Connection,
    /// The first channel, and the endpoint. Dropping one ends the connection.
    _kept: (iroh::endpoint::SendStream, Stranger),
    bulk: iroh::endpoint::SendStream,
    frames: UnboundedReceiver<Frame>,
    waiting: VecDeque<(u64, String, Vec<u8>)>,
    enough: Vec<u64>,
    _folder: tempfile::TempDir,
}

async fn case(options: Options) -> Outcome<Case> {
    let folder = scratch()?;
    let asker = station(folder.path(), 0, 0, options).await?;
    let source = station(folder.path(), 1, 0, Options::default()).await?;
    let (owner, project) = source.found(3).await?;
    for number in 0..60 {
        source
            .write(project, &format!("note {number}"), &[7; 100])
            .await?;
    }
    asker.want(&[owner, project]).await?;
    let hand = keys(2);
    asker.handle.name(hand.public(), About::Everything).await?;
    let stranger = Stranger::new(1).await?;
    let to = asker.address()?;
    let mut opened = stranger.open(&to).await?;
    let hello = stranger.proof(&opened.connection, &to, &hand)?;
    opened.send(&Frame::Hello(hello)).await?;
    let whole = u64::try_from(64 * MIB)?;
    opened
        .send(&Frame::Terms(Terms {
            frame_bytes: whole,
            whole_bytes: whole,
            reply_bytes: 1500,
            asks: 8,
            answer_ms: 0,
            kinds: [kind::WALK, kind::RUN, kind::NEWS]
                .map(str::to_owned)
                .into(),
        }))
        .await?;
    let (sender, frames) = unbounded_channel();
    let mut streams = Vec::new();
    for _ in 0..3 {
        let mut stream = opened.connection.accept_uni().await?;
        stream.read_exact(&mut [0]).await?;
        streams.push(stream);
    }
    let Opened {
        connection,
        send,
        receive,
        ..
    } = opened;
    streams.push(receive);
    for mut stream in streams {
        let sender = sender.clone();
        tokio::spawn(async move {
            loop {
                let mut length = [0; 4];
                if stream.read_exact(&mut length).await.is_err() {
                    return;
                }
                let length = usize::try_from(u32::from_be_bytes(length)).unwrap_or(0);
                let mut bytes = vec![0; length];
                if stream.read_exact(&mut bytes).await.is_err() {
                    return;
                }
                if let Ok(frame) = Frame::decode(&bytes) {
                    sender.send(frame).ok();
                }
            }
        });
    }
    let mut bulk = connection.open_uni().await?;
    bulk.write_all(&[Channel::Bulk.number()]).await?;
    Ok(Case {
        asker,
        source,
        connection,
        _kept: (send, stranger),
        bulk,
        frames,
        waiting: VecDeque::new(),
        enough: Vec::new(),
        _folder: folder,
    })
}

impl Case {
    fn hear(&mut self, frame: Frame) {
        match frame {
            Frame::Ask { id, kind, body } => self.waiting.push_back((id, kind, body)),
            Frame::Enough(id) => self.enough.push(id),
            _ => {}
        }
    }

    async fn give(&mut self, frame: &Frame) -> Outcome {
        let bytes = frame.encode();
        let length = u32::try_from(bytes.len())?.to_be_bytes();
        self.bulk.write_all(&length).await?;
        Ok(self.bulk.write_all(&bytes).await?)
    }

    /// Answers what waits as the source does, up to the first ask for the notes.
    async fn walk(&mut self) -> Outcome<(u64, Ask)> {
        loop {
            while let Some((id, kind, body)) = self.waiting.pop_front() {
                let ask = Ask::decode(&body);
                if let Ok(ask @ Ask::Entries { .. }) = &ask
                    && matches!(ask.root(), Root::Thing(_))
                {
                    return Ok((id, ask.clone()));
                }
                self.answer(id, &kind, &body).await?;
            }
            let frame = tokio::time::timeout(Duration::from_secs(20), self.frames.recv());
            let frame = frame.await?.ok_or("closed")?;
            self.hear(frame);
        }
    }

    async fn answer(&mut self, id: u64, kind: &str, body: &[u8]) -> Outcome {
        let given = if kind == kind::NEWS {
            Vec::new()
        } else {
            let (key, ask) = (keys(0).public(), body.to_vec());
            let source = &self.source.handle;
            source
                .with(move |node| node.serve(&key, &ask, 100_000))
                .await??
        };
        let outcome = Given::Body(given);
        self.give(&Frame::Answer { id, outcome }).await
    }

    /// Answers all but the walk that is played, as it comes, for so long.
    async fn rest(&mut self, most: Duration) -> Outcome {
        let until = Instant::now() + most;
        loop {
            let left = until.saturating_duration_since(Instant::now());
            let Ok(Some(frame)) = tokio::time::timeout(left, self.frames.recv()).await else {
                return Ok(());
            };
            self.hear(frame);
            while let Some((id, kind, _)) = self.waiting.pop_front() {
                let outcome = match kind.as_str() {
                    kind::NEWS => Given::Body(Vec::new()),
                    _ => Given::Later(500),
                };
                self.give(&Frame::Answer { id, outcome }).await?;
            }
        }
    }

    /// Two replies to an ask, one after the other.
    async fn replies(&self, ask: Ask) -> Outcome<[Vec<u8>; 2]> {
        let key = keys(0).public();
        let replies = self.source.handle.with(move |node| -> Outcome<_> {
            let (first, on) = node.serve_on(&key, &ask.encode(), 1500)?;
            let (second, _) = node.serve_next(&key, on.ok_or("it goes on")?, 1500)?;
            Ok([first, second])
        });
        replies.await?
    }

    async fn stop(self) -> Outcome {
        self.connection.close(0_u32.into(), b"");
        self.source.stop().await?;
        self.asker.stop().await
    }
}

/// A reply that goes elsewhere than the node would ask.
const fn elsewhere(id: u64, reply: Vec<u8>) -> Frame {
    let next = [0; 32];
    let outcome = Given::Run { reply, next };
    Frame::Answer { id, outcome }
}

fn part(left: usize, bytes: &[u8]) -> Outcome<Frame> {
    Ok(Frame::Part {
        left: u64::try_from(left)?,
        bytes: bytes.to_vec(),
    })
}

fn quick() -> Options {
    let mut options = Options::default();
    options.peer.answer_ms = 1500;
    options.peer.whole_bytes = MIB;
    options.tick_ms = 50;
    options
}

async fn closing(events: &mut myko_iroh::Events) -> Outcome<Option<Closing>> {
    loop {
        let next = tokio::time::timeout(Duration::from_secs(20), events.recv());
        if let Event::Closed { why, .. } = next.await?? {
            return Ok(why);
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_of_empty_entries_takes_little_more_than_its_bytes() -> Outcome {
    let mut case = case(Options::default()).await?;
    let mut events = case.asker.handle.events();
    let (id, _) = case.walk().await?;
    let reply = Reply::Entries {
        entries: vec![Vec::new(); 32 * MIB / 8],
        walked: Vec::new(),
        heads: Vec::new(),
        more: true,
    };
    let outcome = Given::Body(reply.encode());
    drop(reply);
    let whole = Frame::Answer { id, outcome }.encode();
    let before = HOLDS.load(Ordering::Relaxed);
    MOST.store(before, Ordering::Relaxed);
    let mut left = whole.len();
    for bytes in whole.chunks(PART) {
        left -= bytes.len();
        case.give(&part(left, bytes)?).await?;
    }
    loop {
        let next = tokio::time::timeout(Duration::from_secs(60), events.recv());
        if let Event::AtFault { .. } = next.await?? {
            break;
        }
    }
    let most = MOST.load(Ordering::Relaxed).saturating_sub(before);
    let beyond = most.saturating_sub(whole.len());
    println!("{} KiB beyond {} KiB", beyond / 1024, whole.len() / 1024);
    // The connection holds some of it on both ends besides.
    assert!(beyond < 32 * MIB, "{beyond} bytes");
    case.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_slow_line_may_finish_the_reply_that_it_had_begun() -> Outcome {
    let mut case = case(quick()).await?;
    let mut events = case.asker.handle.events();
    let (id, ask) = case.walk().await?;
    let [first, second] = case.replies(ask).await?;
    case.give(&elsewhere(id, first)).await?;
    let whole = elsewhere(id, second).encode();
    let mut left = whole.len();
    let start = Instant::now();
    for bytes in whole.chunks(whole.len().div_ceil(16)) {
        left -= bytes.len();
        case.rest(Duration::from_millis(400)).await?;
        case.give(&part(left, bytes)?).await?;
    }
    assert!(start.elapsed() > Duration::from_secs(4));
    assert_eq!(case.enough, [id]);
    let outcome = Given::Over;
    case.give(&Frame::Answer { id, outcome }).await?;
    case.rest(Duration::from_secs(2)).await?;
    while let Some(event) = events.try_recv() {
        assert!(!matches!(event, Ok(Event::Closed { .. })), "{event:?}");
    }
    case.stop().await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_never_stops_is_cut_off() -> Outcome {
    let mut case = case(quick()).await?;
    let mut events = case.asker.handle.events();
    let (id, ask) = case.walk().await?;
    let [first, second] = case.replies(ask).await?;
    case.give(&elsewhere(id, first)).await?;
    let again = elsewhere(id, second);
    let size = again.encode().len();
    let mut sent = 0;
    while case.give(&again).await.is_ok() {
        sent += size;
        assert!(sent < 64 * MIB, "it goes on for ever");
    }
    assert_eq!(closing(&mut events).await?, Some(Closing::Unasked));
    case.stop().await
}
