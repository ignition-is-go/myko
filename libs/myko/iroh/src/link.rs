//! One connection: its stream, what is read and what is written.
//!
//! Each side sends frames on the one stream that the dialer opens. A frame
//! is its length in four bytes, the highest first, and then its bytes.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use iroh::{
    EndpointId,
    endpoint::{Connection, ReadExactError, RecvStream, SendStream, VarInt},
};
use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;
use myko_peer::{Binding, Closing, End, LinkId, Proved};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{
    Shared,
    inbox::{Arrived, Fresh, Read},
    options::window,
};

/// How much room is made for a frame at once. What a peer only says that it
/// will send takes no memory.
const STEP: usize = 64 * 1024;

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
    let (frames, waiting) = mpsc::unbounded_channel();
    let fresh = Fresh {
        connection: connection.clone(),
        binding,
        dialed,
        frames,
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
    let is_in = AtomicBool::new(false);
    let speak = async {
        let streams = if is_dialer {
            connection.open_bi().await
        } else {
            tokio::select! {
                streams = connection.accept_bi() => streams,
                _ = connection.accept_uni() => return,
            }
        };
        if let Ok((send, receive)) = streams {
            tokio::select! {
                () = write(shared, id, send, waiting) => {}
                () = read(shared, id, (&connection, receive), (&longest, &is_in), (theirs, binding)) => {}
                // NOTE(ts): what arrives on a stream that nobody reads is
                // kept, up to a window for each. The endpoint's settings
                // allow many streams before this node has a say.
                _ = connection.accept_bi() => {}
                _ = connection.accept_uni() => {}
            }
        }
    };
    tokio::select! {
        () = speak => {}
        _ = connection.closed() => {}
        () = shared.inbox.ended() => {}
    }
    shared.inbox.lane(id, |lane| lane.closed = true);
    connection.close(VarInt::from_u32(0), b"");
    is_in.into_inner()
}

/// Reads `length` bytes, and makes room for them as they come.
async fn read_bytes(receive: &mut RecvStream, length: usize) -> Result<Vec<u8>, ReadExactError> {
    let mut bytes = Vec::new();
    while bytes.len() < length {
        let from = bytes.len();
        // Twice as much each time, so that a long frame is not moved often.
        let more = from.max(STEP).min(length.saturating_sub(from));
        bytes.resize(from.saturating_add(more), 0);
        let room = bytes.get_mut(from..).unwrap_or_default();
        receive.read_exact(room).await?;
    }
    Ok(bytes)
}

async fn write<J: Journal, S: Signer>(
    shared: &Shared<J, S>,
    id: LinkId,
    mut send: SendStream,
    mut frames: mpsc::UnboundedReceiver<Vec<u8>>,
) {
    while let Some(frame) = frames.recv().await {
        shared
            .inbox
            .lane(id, |lane| lane.taken = lane.taken.saturating_add(1));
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

async fn read<J: Journal, S: Signer>(
    shared: &Shared<J, S>,
    id: LinkId,
    (connection, mut receive): (&Connection, RecvStream),
    (longest, is_in): (&AtomicUsize, &AtomicBool),
    (from, binding): (End, Binding),
) {
    let mut is_proof = true;
    loop {
        let mut length = [0; 4];
        if receive.read_exact(&mut length).await.is_err() {
            return;
        }
        let length = usize::try_from(u32::from_be_bytes(length)).unwrap_or(usize::MAX);
        // NOTE(ts): a peer may be told that it can send more while this
        // waits, so the limit is read when a frame begins.
        if length > longest.load(Ordering::Acquire) {
            return broke(shared, id, Closing::TooLong).await;
        }
        let frame = read_bytes(&mut receive, length);
        let bytes = match within(shared.options.frame_ms, frame).await {
            Some(Ok(bytes)) => bytes,
            Some(Err(_)) => return,
            None => return broke(shared, id, Closing::Silent).await,
        };
        let read = if is_proof {
            match Proved::read(&bytes, from, &binding) {
                Some(proof) => Read::Proof(proof),
                None => return broke(shared, id, Closing::Refused).await,
            }
        } else {
            Read::Frame(bytes)
        };
        let (next, taken) = oneshot::channel();
        shared
            .inbox
            .lane(id, |lane| lane.frame = Some(Arrived { read, next }));
        if taken.await.is_err() {
            // NOTE(ts): the hub closed the connection.
            return std::future::pending().await;
        }
        if is_proof {
            is_in.store(true, Ordering::Relaxed);
            connection.set_receive_window(window(shared.options.window_bytes));
            is_proof = false;
        }
    }
}

/// Has the hub close the connection, which ends this by that.
async fn broke<J: Journal, S: Signer>(shared: &Shared<J, S>, id: LinkId, why: Closing) {
    shared.inbox.lane(id, |lane| lane.broke = Some(why));
    std::future::pending::<()>().await;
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
