//! A node: one key, one journal, and the checks an entry passes before the
//! node holds it.
//!
//! This build judges a narrow world. A writer is a designated node, on the
//! list its principal's founding names, or a node that a statement under the
//! root lets act for the root's owner. Anything wider is answered with the
//! [`Missing`] unit it waits for.

#![forbid(unsafe_code)]

mod env;
mod level;
mod marks;
mod node;
mod standing;
mod state;
mod strict;
mod tree;
mod verdict;

pub use env::{Clock, Entropy, Env, Hands};
pub use level::{
    Build, LevelReading, LevelRefused, Lift, Migration, ReadContainer, Readiness, Upgrade,
};
pub use node::{
    Disagreement, Draft, Identity, Node, OWNER_NOTE, Outcome, Step, Waiting, WriteError,
    walk::{Answer, End, Fault, Gap, Learned, Limits, Onward, Serving, Slice, Taken, Walk},
};
pub use standing::{Standing, reference::standing};
pub use state::{
    Alternate, Changed, Forms, HeldChange, PlainType, Shown, Sources, shown_by,
};
pub use strict::ProposalRefused;
pub use verdict::{
    Awaiting, ChainStop, Comparison, Fork, HeadReading, Lapse, Missing, Refusal, StoppedBy, Verdict,
};
