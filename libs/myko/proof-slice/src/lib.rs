//! The proof slice: the failure cases that gate the entry format.
//!
//! This crate is the harness. The cases are under `tests/cases`. A case runs
//! on a [`Mesh`]: nodes in one process, each with its own journal, with a
//! clock the case moves and random bytes that repeat on every run.

#![forbid(unsafe_code)]
// NOTE(ts): this crate is test support. Every verb returns a result so that a
// case can end at `?`, and none of them needs its errors listed.
#![allow(clippy::missing_errors_doc, clippy::must_use_candidate)]

pub mod apart;
pub mod finality;
mod forged;
mod mesh;
pub mod plain;
pub mod plain_rounds;
pub mod plain_undo;
pub mod provider;
pub mod reference;
mod sessions;
mod unbuilt;

pub use forged::{Rewrite, edited, garble, renew, tamper};
pub use mesh::{
    Cursor, Disk, EVERY_ROLE, Mesh, Outcome, TestNode, UNSEEN, Way, Who, World, draft, head_of,
    named, note, relaxed, removal,
};
pub use sessions::{EdgeAttempt, Session};
pub use unbuilt::{
    Claim, Client, Commit, EffectRun, Handover, Job, JobResult, LevelReading, Migration,
    Replacement, Shown, StartCheck,
};
