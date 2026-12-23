//! A server's durable store as a node.
//!
//! [`NodeStore`] is what a server starts from in place of a shared log. It
//! opens a data folder, finds or makes the node whose journal is there, and
//! gives the server a persister, the rows the node's chain adds up to, and a
//! host id that is the same on every start. Every durable write becomes a
//! signed entry in the node's own chain.
//!
//! The store runs over any [`myko_journal::Journal`].
//! [`NodeStore::open`] opens a `myko-journal-redb` journal in the folder.
//!
//! # Rows that are not loaded
//!
//! A row whose type the server does not register, or that does not decode as
//! its type, does not stop the start. It is logged, at WARN for each
//! unregistered type and at ERROR for each type with rows that do not
//! decode, counted in [`Status`], and left in the journal as it is. A write
//! to the id of such a row is compared with what the journal holds, like any
//! other write. Its entry sets the fields that differ, takes away the fields
//! the new row lacks, and names the entries it replaces. Those entries stay
//! in the chain.
//!
//! # Numbers
//!
//! A finite double is stored as the shortest decimal that names it, and
//! reads back bit for bit. JSON has no NaN and no infinity, so each is stored
//! as `null`. A field of type `f64` does not read `null`, so such a row is
//! one that does not decode at the next start. An `Option<f64>` reads `None`.
//!
//! # What is not here yet
//!
//! - History, undo and replay read nothing from the journal.
//! - No saga cursor is kept.
//! - Nothing is sent to another node, and no grant is written or checked.
//! - Every row sits under one owner, founded at the first start.
//! - A write's provenance and transaction have no place in an entry.
//! - Every type is written to the chain. A type meant to be transient is
//!   not told apart.
//! - Rows are not moved between major versions of the package that defines
//!   their type. A journal that holds rows of another major is refused.

#![forbid(unsafe_code)]

mod folder;
mod grouped;
mod rows;
mod store;

pub use folder::{DataFolder, StartError};
pub use grouped::{Grouped, Reopen};
pub use store::{
    CLOSED, FLUSH_TIMEOUT_ENV, MAX_PENDING_ENV, NodeStore, RETRY_DELAY_ENV, Status, StoreOptions,
};

/// An empty folder for one test, under `MYKO_NODE_STORE_TEST_DIR` when that
/// is set and under the system's temporary folder when it is not.
#[cfg(test)]
pub(crate) fn test_folder(name: &str) -> Result<std::path::PathBuf, String> {
    let root = std::env::var_os("MYKO_NODE_STORE_TEST_DIR")
        .map_or_else(std::env::temp_dir, std::path::PathBuf::from);
    let folder = root.join(format!("myko-node-store-{name}-{}", std::process::id()));
    if folder.exists() {
        std::fs::remove_dir_all(&folder).map_err(|error| error.to_string())?;
    }
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    Ok(folder)
}
