//! A node: one key, one journal, and the checks an entry passes before the
//! node holds it.
//!
//! This build judges a narrow world. A writer is a designated node of the
//! root's owner, on the list the owner's founding names, and acts for that
//! owner. Anything wider is answered with the [`Missing`] unit it waits for.

#![forbid(unsafe_code)]

mod checks;
mod env;
mod level;
mod node;
mod state;
mod verdict;

pub use env::{Clock, Entropy, Env};
pub use level::{Build, LevelReading, LevelRefused, Migration, Readiness, Upgrade};
pub use node::{Draft, Identity, Node, WriteError};
pub use state::{Alternate, Shown, shown_by};
pub use verdict::{Awaiting, Comparison, Fork, HeadReading, Missing, Refusal, Verdict};
