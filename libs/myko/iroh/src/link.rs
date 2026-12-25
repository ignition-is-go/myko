//! One connection: its streams, what is read and what is written.
//!
//! [`Channel::First`] is the one stream that the dialer opens, on which both
//! sides send. Once a side knows what the other takes it opens a stream of its
//! own for each other channel, which begins with the channel's number in one
//! byte. On each stream there are frames. A frame is its length in four bytes,
//! the highest first, and then its bytes.

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use iroh::{
    EndpointId,
    endpoint::{Connection, RecvStream, SendStream, VarInt},
};
use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;
use myko_peer::{Binding, Channel, Closing, Each, End, LinkId, Proved};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{
    Shared,
    inbox::{Arrived, Fresh, Read},
};

/// How much room is made for a frame at once. What a peer only says that it
/// will send takes no memory.
const STEP: usize = 64 * 1024;

/// How many streams a peer opens besides the first.
const OTHERS: u32 = 3;

/// Closes a connection whose other end proved no key. It is told the same
/// whatever the cause.
pub fn refuse(connection: &Connection) {
    let why = Closing::Refused.to_string();
    connection.close(VarInt::from_u32(1), why.as_bytes());
}

/// Runs `work` for `millis` at the most, and for as long as it takes when
/// that is 0.
pub async fn within<T>(millis: u64, work: impl Future<Output = T>) -> Option<T> {
    if millis == 0 {
        Some(work.await)
    } else {
        timeout(Duration::from_millis(millis), work).await.ok()
    }
}

/// What names a connection to its two ends: a secret that both draw from
/// its encryption, with the two endpoints. A proof that is made for it is of
/// no use on another.
fn binding(connection: &Connection, from: EndpointId, to: EndpointId) -> Option<Binding> {
    let mut secret = [0; 32];
    connection
        .export_keying_material(&mut secret, b"myko/peer/binding/1", b"")
        .ok()?;
    let mut hasher = blake3::Hasher::new();
    hasher
        .update(b"myko/peer/binding/1\n")
        .update(&secret)
        .update(from.as_bytes())
        .update(to.as_bytes());
    Some(*hasher.finalize().as_bytes())
}

/// Speaks the protocol on a connection until it is gone. Answers whether the
/// two nodes let each other in.
pub async fn run<J: Journal, S: Signer>(
    shared: &Shared<J, S>,
    connection: Connection,
    dialed: Option<PublicKey>,
) -> bool {
    let (mine, theirs) = (shared.endpoint.id(), connection.remote_id());
    let is_dialer = dialed.is_some();
    let (from, to) = if is_dialer {
        (mine, theirs)
    } else {
        (theirs, mine)
    };
    connection.set_max_concurrent_uni_streams(VarInt::from_u32(0));
    connection.set_max_concurrent_bi_streams(VarInt::from_u32(u32::from(!is_dialer)));
    let Some(binding) = binding(&connection, from, to) else {
        refuse(&connection);
        return false;
    };
    let longest = Arc::new(AtomicUsize::new(shared.options.peer.hello_bytes));
    let mut waiting = Each::make(|_| None);
    let frames = Each::make(|channel| {
        let (sender, frames) = mpsc::unbounded_channel();
        *waiting.of_mut(channel) = Some(frames);
        sender
    });
    let (ready, is_ready) = oneshot::channel();
    let fresh = Fresh {
        connection: connection.clone(),
        binding,
        dialed,
        frames,
        ready,
        longest: Arc::clone(&longest),
    };
    let Some(id) = shared.inbox.attach(fresh) else {
        refuse(&connection);
        return false;
    };
    let theirs = if is_dialer {
        End::Listener
    } else {
        End::Dialer
    };
    let line = Line {
        shared,
        id,
        connection: &connection,
        longest: &longest,
        is_in: AtomicBool::new(false),
        is_proved: AtomicBool::new(false),
        from: theirs,
        binding,
        heard: Mutex::new(Instant::now()),
    };
    tokio::select! {
        () = line.speak(is_dialer, waiting, is_ready) => {}
        _ = connection.closed() => {}
        () = shared.inbox.ended() => {}
    }
    shared.inbox.lane(id, |lane| lane.closed = true);
    connection.close(VarInt::from_u32(0), b"");
    line.is_in.into_inner()
}

type Frames = mpsc::UnboundedReceiver<Vec<u8>>;

struct Line<'a, J: Journal, S: Signer> {
    shared: &'a Shared<J, S>,
    id: LinkId,
    connection: &'a Connection,
    longest: &'a AtomicUsize,
    is_in: AtomicBool,
    /// Whether the peer proved a key, whatever the hub makes of it.
    is_proved: AtomicBool,
    /// Which end the peer is.
    from: End,
    binding: Binding,
    /// When a byte last came, on whichever stream.
    heard: Mutex<Instant>,
}

impl<J: Journal, S: Signer> Line<'_, J, S> {
    /// Reads and writes every channel until one of them ends.
    async fn speak(
        &self,
        is_dialer: bool,
        mut waiting: Each<Option<Frames>>,
        is_ready: oneshot::Receiver<()>,
    ) {
        let streams = if is_dialer {
            self.connection.open_bi().await
        } else {
            tokio::select! {
                streams = self.connection.accept_bi() => streams,
                _ = self.connection.accept_uni() => return,
            }
        };
        let (Ok((send, receive)), Some(first)) = (streams, waiting.first.take()) else {
            return;
        };
        // NOTE(ts): the endpoint sends what waits on this stream before all
        // else, and gives equal ones a turn each.
        send.set_priority(1).ok();
        tokio::select! {
            () = self.write(Channel::First, send, first) => {}
            () = self.read(Channel::First, receive) => {}
            () = self.others(waiting, is_ready) => {}
            // NOTE(ts): what arrives on a stream that nobody reads is
            // kept, up to a window for each. The endpoint's settings
            // allow many streams before this node has a say.
            _ = self.connection.accept_bi() => {}
        }
    }

    /// Opens and reads the other streams once the hub says so. One that comes
    /// before the peer proved its key ends the connection. After that the
    /// peer may know sooner than this node that it can open them, since
    /// nothing orders one stream after another.
    async fn others(&self, waiting: Each<Option<Frames>>, is_ready: oneshot::Receiver<()>) {
        let mut early = VecDeque::new();
        let mut is_ready = std::pin::pin!(is_ready);
        loop {
            tokio::select! {
                is_ready = &mut is_ready => if is_ready.is_ok() {
                    break;
                } else {
                    // The hub closed the connection.
                    return std::future::pending().await;
                },
                stream = self.connection.accept_uni() => match stream {
                    Ok(stream) if self.is_proved.load(Ordering::Relaxed)
                        && early.len() < Channel::ALL.len() => early.push_back(stream),
                    _ => return,
                },
            }
        }
        self.connection
            .set_max_concurrent_uni_streams(VarInt::from_u32(OTHERS));
        let is_taken = Each::default();
        let Each {
            live, walk, bulk, ..
        } = waiting;
        tokio::select! {
            () = self.open(Channel::Live, live) => {}
            () = self.open(Channel::Walk, walk) => {}
            () = self.open(Channel::Bulk, bulk) => {}
            () = self.take(&is_taken, early.pop_front()) => {}
            () = self.take(&is_taken, early.pop_front()) => {}
            () = self.take(&is_taken, early.pop_front()) => {}
        }
    }

    async fn open(&self, channel: Channel, frames: Option<Frames>) {
        let Some(frames) = frames else { return };
        if let Ok(mut send) = self.connection.open_uni().await
            && send.write_all(&[channel.number()]).await.is_ok()
        {
            self.write(channel, send, frames).await;
        }
    }

    /// Reads one of the streams that the peer opens. Ends when that should
    /// not be.
    async fn take(&self, is_taken: &Each<AtomicBool>, early: Option<RecvStream>) {
        let stream = match early {
            Some(stream) => Ok(stream),
            None => self.connection.accept_uni().await,
        };
        let Ok(mut receive) = stream else { return };
        let mut number = [0];
        if receive.read_exact(&mut number).await.is_err() {
            return;
        }
        let [number] = number;
        match Channel::of_number(number) {
            None | Some(Channel::First) => {}
            Some(channel) => {
                if !is_taken.of(channel).swap(true, Ordering::Relaxed) {
                    self.read(channel, receive).await;
                }
            }
        }
    }

    async fn write(&self, channel: Channel, mut send: SendStream, mut frames: Frames) {
        while let Some(frame) = frames.recv().await {
            self.shared.inbox.lane(self.id, |lane| {
                let taken = lane.taken.of_mut(channel);
                *taken = taken.saturating_add(1);
            });
            let Ok(length) = u32::try_from(frame.len()) else {
                return;
            };
            if send.write_all(&length.to_be_bytes()).await.is_err()
                || send.write_all(&frame).await.is_err()
            {
                return;
            }
        }
    }

    fn heard(&self) -> std::sync::MutexGuard<'_, Instant> {
        self.heard.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Reads some bytes. `None` when the stream is over, or when for too long
    /// nothing came on any stream of the connection.
    async fn read_some(
        &self,
        receive: &mut RecvStream,
        room: &mut [u8],
    ) -> Result<usize, Option<Closing>> {
        let most = Duration::from_millis(self.shared.options.frame_ms);
        loop {
            // NOTE(ts): what else came may have been before this on the line.
            let left = most.saturating_sub(self.heard().elapsed());
            let read = receive.read(room);
            let read = if most.is_zero() {
                read.await
            } else {
                match timeout(left.max(Duration::from_millis(1)), read).await {
                    Ok(read) => read,
                    Err(_) if self.heard().elapsed() >= most => {
                        return Err(Some(Closing::Silent));
                    }
                    Err(_) => continue,
                }
            };
            return match read {
                Ok(Some(size)) => {
                    *self.heard() = Instant::now();
                    Ok(size)
                }
                Ok(None) | Err(_) => Err(None),
            };
        }
    }

    /// Reads `length` bytes, and makes room for them as they come.
    async fn read_bytes(
        &self,
        channel: Channel,
        receive: &mut RecvStream,
        length: usize,
    ) -> Result<Vec<u8>, Option<Closing>> {
        let mut bytes = Vec::new();
        let mut size = 0_usize;
        let every = Duration::from_millis(self.shared.options.tick_ms);
        let mut said = Instant::now();
        while size < length {
            if size == bytes.len() {
                // Twice as much each time, so that a long frame is not moved
                // often.
                let more = size.max(STEP).min(length.saturating_sub(size));
                bytes.resize(size.saturating_add(more), 0);
            }
            let room = bytes.get_mut(size..).unwrap_or_default();
            size = size.saturating_add(self.read_some(receive, room).await?);
            if said.elapsed() >= every && size < length {
                said = Instant::now();
                self.shared.inbox.lane(self.id, |lane| {
                    *lane.moved.of_mut(channel) = Some(size);
                });
            }
        }
        Ok(bytes)
    }

    async fn read(&self, channel: Channel, mut receive: RecvStream) {
        let mut is_proof = channel == Channel::First;
        loop {
            let mut length = [0; 4];
            if receive.read_exact(&mut length).await.is_err() {
                return;
            }
            *self.heard() = Instant::now();
            let length = usize::try_from(u32::from_be_bytes(length)).unwrap_or(usize::MAX);
            // NOTE(ts): a peer may be told that it can send more while this
            // waits, so the limit is read when a frame begins.
            if length > self.longest.load(Ordering::Acquire) {
                return self.broke(Closing::TooLong).await;
            }
            let bytes = match self.read_bytes(channel, &mut receive, length).await {
                Ok(bytes) => bytes,
                Err(None) => return,
                Err(Some(why)) => return self.broke(why).await,
            };
            let read = if is_proof {
                match Proved::read(&bytes, self.from, &self.binding) {
                    Some(proof) => {
                        self.is_proved.store(true, Ordering::Relaxed);
                        Read::Proof(proof)
                    }
                    None => return self.broke(Closing::Refused).await,
                }
            } else {
                Read::Frame(bytes)
            };
            let (next, taken) = oneshot::channel();
            self.shared.inbox.lane(self.id, |lane| {
                *lane.moved.of_mut(channel) = None;
                *lane.frames.of_mut(channel) = Some(Arrived { read, next });
            });
            if taken.await.is_err() {
                // NOTE(ts): the hub closed the connection.
                return std::future::pending().await;
            }
            if is_proof {
                self.is_in.store(true, Ordering::Relaxed);
                self.connection
                    .set_receive_window(self.shared.options.all_channels());
                is_proof = false;
            }
        }
    }

    /// Has the hub close the connection, which ends this by that.
    async fn broke(&self, why: Closing) {
        self.shared
            .inbox
            .lane(self.id, |lane| lane.broke = Some(why));
        std::future::pending::<()>().await;
    }
}

#[cfg(test)]
mod tests {
    use iroh::{
        Endpoint, EndpointAddr, RelayMode, TransportAddr,
        endpoint::{PortmapperConfig, presets},
    };

    use super::binding;
    use crate::ALPN;

    type Outcome<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

    async fn local() -> Outcome<Endpoint> {
        Ok(Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr("127.0.0.1:0")?
            .alpns(vec![ALPN.to_vec()])
            .bind()
            .await?)
    }

    #[tokio::test]
    #[allow(clippy::panic_in_result_fn)]
    async fn each_connection_has_a_binding_of_its_own() -> Outcome<()> {
        let (one, two) = (local().await?, local().await?);
        let socket = *two.bound_sockets().first().ok_or("no socket")?;
        let address = EndpointAddr::from_parts(two.id(), [TransportAddr::Ip(socket)]);
        let mut seen = Vec::new();
        for _ in 0..2 {
            let (dialed, taken) = tokio::join!(one.connect(address.clone(), ALPN), async {
                Outcome::Ok(two.accept().await.ok_or("closed")?.await?)
            });
            let (dialed, taken) = (dialed?, taken?);
            let mine = binding(&dialed, one.id(), two.id()).ok_or("no secret")?;
            assert_eq!(Some(mine), binding(&taken, one.id(), two.id()));
            seen.push(mine);
        }
        assert_ne!(seen.first(), seen.last());
        Ok(())
    }
}
