//! A node: one key, one journal, and the checks an entry passes before the
//! node holds it.
//!
//! This build judges a narrow world. A writer is a designated node, on the
//! list its principal's founding names, or a node that a statement under the
//! root lets act for the root's owner. Anything wider is answered with the
//! [`Missing`] unit it waits for.

#![forbid(unsafe_code)]

mod checks;
mod env;
mod node;
mod state;
mod statements;
mod verdict;

pub use env::{Clock, Entropy, Env};
pub use node::{Draft, Identity, Node, WriteError};
pub use state::{Alternate, Shown};
pub use verdict::{Awaiting, Comparison, Fork, HeadReading, Lapse, Missing, Refusal, Verdict};
