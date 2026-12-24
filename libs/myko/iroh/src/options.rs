//! What an operator can set about the connections themselves.

use iroh::endpoint::{QuicTransportConfig, QuicTransportConfigBuilder, VarInt};

/// Limits and times, besides those of [`myko_peer::Options`]. A time is in
/// milliseconds. A limit in time is off at 0.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub peer: myko_peer::Options,
    /// The first wait after a connection was lost or a dial failed. It
    /// doubles each time, and each wait is a random part shorter, up to a
    /// half.
    pub dial_first_ms: u64,
    /// The longest such wait.
    pub dial_most_ms: u64,
    /// How long one dial may take. The endpoint has a limit of its own.
    pub dial_ms: u64,
    /// How long the rest of a frame may take after its first bytes.
    pub frame_ms: u64,
    /// How many bytes a peer may have on their way that this node has not
    /// read.
    pub window_bytes: u32,
    /// The same before the peer proved its key. The endpoint says it to the
    /// peer in the handshake and cannot take it back, so it holds only for an
    /// endpoint that is made with [`Options::transport`].
    pub stranger_window_bytes: u32,
    /// How often the hub looks at the clock.
    pub tick_ms: u64,
    /// For how long messages of peers are taken in before they are stored
    /// together. Local work goes first in each round, so this is about what
    /// it waits.
    pub round_ms: u64,
    /// How many events are kept for a slow reader.
    pub events: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            peer: myko_peer::Options::default(),
            dial_first_ms: 200,
            dial_most_ms: 30_000,
            dial_ms: 10_000,
            frame_ms: 30_000,
            window_bytes: 1024 * 1024,
            stranger_window_bytes: 16 * 1024,
            tick_ms: 250,
            round_ms: 5,
            events: 1024,
        }
    }
}

impl Options {
    /// To be built by the program, which can set more. The endpoint's own
    /// defaults, with `stranger_window_bytes` for what a
    /// connection may send at first. An endpoint without this keeps up to
    /// 1.25 MB for each stream of a connection that proved nothing.
    ///
    /// Another protocol on the same endpoint has this window as well, until
    /// it sets one of its own on the connection.
    #[must_use]
    pub fn transport(&self) -> QuicTransportConfigBuilder {
        QuicTransportConfig::builder().receive_window(window(self.stranger_window_bytes))
    }
}

/// A window of so many bytes, where 0 is no limit.
pub fn window(bytes: u32) -> VarInt {
    if bytes == 0 {
        VarInt::MAX
    } else {
        VarInt::from_u32(bytes)
    }
}
