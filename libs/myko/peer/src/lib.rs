//! What two Myko nodes say to each other, over any connection that carries
//! frames in order on a few channels.
//!
//! A [`Hub`] owns a node and knows its connections. It opens no socket, reads
//! no clock and starts no thread. A driver hands it what arrived and sends
//! what it gives back, so the same hub serves an endpoint on a server and a
//! socket in a browser. See the README for what a driver must do.

#![forbid(unsafe_code)]

mod channel;
mod frame;
mod held;
mod hub;
mod options;
mod turns;

pub use channel::{Channel, Each};
pub use frame::{Binding, End, Frame, Front, Hello, News, OVERHEAD, Outcome, Proved, Terms};
pub use held::Held;
pub use hub::{
    About, Closing, Event, Handler, Hub, LinkId, Origin, Out, Peer, Released, Setting, Stopped,
    kind,
};
pub use options::{Admit, Limit, Options, Shares};
pub use turns::{Class, Turns};
