//! One connection: its stream, what is read and what is written.
//!
//! Each side sends frames on the one stream that the dialer opens. A frame
//! is its length in four bytes, the highest first, and then its bytes.

use std::time::Duration;

use iroh::{
    EndpointId,
    endpoint::{Connection, RecvStream, SendStream, VarInt},
};
use myko_entry::{PublicKey, Signer};
use myko_journal::Journal;
use myko_peer::{Binding, Closing, LinkId};
use tokio::{
    sync::{mpsc, oneshot},
    time::timeout,
};

use crate::{
    Shared,
    inbox::{Arrived, Fresh},
};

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

/// Speaks the protocol on a connection until it is gone.
pub async fn run<J: Journal, S: Signer>(
    shared: &Shared<J, S>,
    connection: Connection,
    dialed: Option<PublicKey>,
) {
    let (mine, theirs) = (shared.endpoint.id(), connection.remote_id());
    let is_dialer = dialed.is_some();
    let (from, to) = if is_dialer {
        (mine, theirs)
    } else {
        (theirs, mine)
    };
    connection.set_max_concurrent_uni_streams(VarInt::from_u32(0));
    connection.set_max_concurrent_bi_streams(VarInt::from_u32(u32::from(!is_dialer)));
    connection.set_receive_window(VarInt::from_u32(shared.options.window_bytes));
    let Some(binding) = binding(&connection, from, to) else {
        connection.close(VarInt::from_u32(0), b"");
        return;
    };
    let (frames, waiting) = mpsc::unbounded_channel();
    let fresh = Fresh {
        connection: connection.clone(),
        binding,
        dialed,
        frames,
    };
    let Some(id) = shared.inbox.attach(fresh) else {
        connection.close(VarInt::from_u32(0), b"leaving");
        return;
    };
    let speak = async {
        let streams = if is_dialer {
            connection.open_bi().await
        } else {
            connection.accept_bi().await
        };
        if let Ok((send, receive)) = streams {
            tokio::select! {
                () = write(shared, id, send, waiting) => {}
                () = read(shared, id, receive) => {}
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

async fn read<J: Journal, S: Signer>(shared: &Shared<J, S>, id: LinkId, mut receive: RecvStream) {
    let mut longest = shared.options.peer.hello_bytes;
    loop {
        let mut length = [0; 4];
        if receive.read_exact(&mut length).await.is_err() {
            return;
        }
        let length = usize::try_from(u32::from_be_bytes(length)).unwrap_or(usize::MAX);
        if length > longest {
            return broke(shared, id, Closing::TooLong).await;
        }
        let mut bytes = vec![0; length];
        match within(shared.options.frame_ms, receive.read_exact(&mut bytes)).await {
            Some(Ok(())) => {}
            Some(Err(_)) => return,
            None => return broke(shared, id, Closing::Silent).await,
        }
        let (next, told) = oneshot::channel();
        shared
            .inbox
            .lane(id, |lane| lane.frame = Some(Arrived { bytes, next }));
        match told.await {
            Ok(most) => longest = most,
            // NOTE(ts): the hub closed the connection.
            Err(_) => return std::future::pending().await,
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
