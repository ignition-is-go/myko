//! What an operator can set about the connections themselves.

use iroh::endpoint::{QuicTransportConfig, QuicTransportConfigBuilder, VarInt};
use myko_peer::Channel;

/// Limits and times, besides those of [`myko_peer::Options`]. A time is in
/// milliseconds. 0 is no limit in every one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    pub peer: myko_peer::Options,
    /// The wait before a peer whose connection was lost is dialed again. It
    /// doubles each time that a dial fails, and each wait is a random part
    /// shorter, up to a half. It is as at first once a dial got through or
    /// the peer called.
    pub dial_first_ms: u64,
    /// The longest such wait.
    pub dial_most_ms: u64,
    /// How long the first dial may take. It doubles in the same way. A dial
    /// into a line that is cut sends less and less often, so a new one gets
    /// through sooner when the line is back. An endpoint sends its first
    /// packet again after a second, so one that is shorter is lost with it.
    pub dial_try_ms: u64,
    /// How long one dial may take at the most. The endpoint has a limit of
    /// its own.
    pub dial_ms: u64,
    /// For how long nothing may come on a connection in the middle of a
    /// frame. A frame that comes slowly may take as long as it takes.
    pub frame_ms: u64,
    /// How many bytes a peer may have on their way on each channel that this
    /// node has not read. The endpoint says it to the peer in the handshake,
    /// so it holds only for an endpoint that is made with
    /// [`Options::transport`]. For all channels together it is as much for
    /// each, which holds for every endpoint.
    pub window_bytes: u32,
    /// The same before the peer proved its key. The endpoint says it to the
    /// peer in the handshake and cannot take it back, so it holds only for an
    /// endpoint that is made with [`Options::transport`].
    pub stranger_window_bytes: u32,
    /// How often the hub looks at the clock. This is no limit, and 0 is as
    /// often as there is a millisecond.
    pub tick_ms: u64,
    /// For how long the program's own work goes first in a round. What is
    /// left then waits until peers were heard.
    pub work_ms: u64,
    /// For how long peers are heard in a round before what they brought is
    /// stored together. Without a limit it is all that had arrived when the
    /// round began.
    pub round_ms: u64,
    /// Peers have at the least one part of so many of the time that the program's
    /// work and the disk take in a round, also when that is longer than `round_ms`.
    /// As long as it lasts, one with more to do has another turn after all others.
    /// So a long ask ends however long the rounds are. 0 is no such part, and then
    /// each has one turn in a round.
    pub round_part: u32,
    /// After a round with a reply of a walk that took the disk longer than
    /// [`myko_peer::Options::slow_ms`], no walk is heard for one part of so
    /// many of that time. What must not wait then finds the thread free. 0 is
    /// no rest.
    pub rest_part: u32,
    /// How many threads check the signatures of what a walk brings, the node's
    /// own among them. Nothing else of the node is done meanwhile. 0 is as many
    /// as the machine has.
    pub check_threads: usize,
    /// How many events are kept for a slow reader. As many are kept besides
    /// of those that tell of guests.
    pub events: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            peer: myko_peer::Options::default(),
            dial_first_ms: 200,
            dial_most_ms: 30_000,
            dial_try_ms: 2000,
            dial_ms: 10_000,
            frame_ms: 30_000,
            window_bytes: 1024 * 1024,
            stranger_window_bytes: 16 * 1024,
            tick_ms: 250,
            work_ms: 20,
            round_ms: 5,
            round_part: 4,
            rest_part: 4,
            check_threads: 4,
            events: 1024,
        }
    }
}

impl Options {
    /// As [`myko_peer::Options::without_zeros`]. The windows keep theirs, and
    /// so do the times that tokio waits.
    pub(crate) fn without_zeros(mut self) -> Self {
        self.peer = self.peer.without_zeros();
        for time in [
            &mut self.dial_most_ms,
            &mut self.work_ms,
            &mut self.round_ms,
        ] {
            if *time == 0 {
                *time = u64::MAX;
            }
        }
        if self.check_threads == 0 {
            self.check_threads =
                std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
        }
        if self.events == 0 {
            self.events = usize::MAX;
        }
        self
    }

    /// To be built by the program, which can set more. The endpoint's own
    /// defaults, with `stranger_window_bytes` for what a
    /// connection may send at first. An endpoint without this keeps up to
    /// 1.25 MB for each stream of a connection that proved nothing.
    ///
    /// Another protocol on the same endpoint has this window as well, until
    /// it sets one of its own on the connection.
    #[must_use]
    pub fn transport(&self) -> QuicTransportConfigBuilder {
        QuicTransportConfig::builder()
            .receive_window(window(self.stranger_window_bytes))
            .stream_receive_window(window(self.window_bytes))
    }

    /// What a connection may send that proved its key: enough that one
    /// channel which is not read takes nothing from the others.
    pub(crate) fn all_channels(&self) -> VarInt {
        let channels = u64::try_from(Channel::ALL.len()).unwrap_or(1);
        let all = u64::from(self.window_bytes).saturating_mul(channels);
        if all == 0 {
            VarInt::MAX
        } else {
            VarInt::from_u64(all).unwrap_or(VarInt::MAX)
        }
    }
}

/// A window of so many bytes, where 0 is no limit.
const fn window(bytes: u32) -> VarInt {
    if bytes == 0 {
        VarInt::MAX
    } else {
        VarInt::from_u32(bytes)
    }
}

#[cfg(test)]
mod tests {
    use iroh::endpoint::VarInt;

    use super::Options;

    #[test]
    fn a_channel_that_is_not_read_leaves_the_others_theirs() {
        let mut options = Options {
            window_bytes: 1000,
            ..Options::default()
        };
        assert_eq!(options.all_channels(), VarInt::from_u32(4000));
        options.window_bytes = 0;
        assert_eq!(options.all_channels(), VarInt::MAX);
    }
}
