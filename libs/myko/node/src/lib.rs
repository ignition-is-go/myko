//! A node: one key, one journal, and the checks an entry passes before the
//! node holds it.
//!
//! This build judges a narrow world. A writer is a designated node, on a list
//! of its principal, or a node that a statement under the
//! root lets act for the root's owner. Anything wider is answered with the
//! [`Missing`] unit it waits for.

#![forbid(unsafe_code)]

mod env;
mod level;
mod line;
mod marks;
mod node;
mod standing;
mod state;
mod strict;
mod verdict;

pub use env::{Clock, Entropy, Env};
pub use level::{Build, LevelReading, LevelRefused, Migration, Readiness, Upgrade};
pub use line::{DecisionRefused, LastChange};
pub use node::{
    Disagreement, Draft, Identity, Node, Outcome, Removing, Step, TwoLists, Waiting, WriteError,
};
pub use standing::{
    Standing,
    reference::{standing, standing_on},
};
pub use state::{Alternate, Shown, shown_by};
pub use strict::ProposalRefused;
pub use verdict::{
    Awaiting, ChainStop, Comparison, Fork, HeadReading, Lapse, Missing, Refusal, StoppedBy, Verdict,
};
