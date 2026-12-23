//! The cases of the proof slice. One test for each case, named after
//! it, with the case's "must show" text as its doc line.
//!
//! A case that this build cannot pass is ignored, and its reason names the
//! unit of work it waits for. Its body is the whole case all the same. Run it
//! with `--ignored` and it fails at the first verb that unit has to supply.

#![allow(clippy::panic_in_result_fn)]

mod authority;
mod chain;
mod replay;
mod versions;
mod voting;
mod work;
