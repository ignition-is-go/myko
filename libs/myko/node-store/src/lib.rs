//! A server's durable store as a node.
//!
//! [`NodeStore`] is what a server starts from in place of a shared log. It
//! opens a data folder, finds or makes the node whose journal is there, and
//! gives the server a persister, the rows the node shows, and a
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
//! A row that is not loaded is not absent. The store names each one to the
//! server, which removes, changes or refuses nothing for want of it: a start
//! keeps the children of a parent that is held, that no type is registered
//! for, or that does not decode. The parent is known by its type's name and
//! its id, so a row that another package defines under the same name counts
//! too. While a parent that owns its children by a list is not loaded, no
//! child of that relation is taken for an orphan. The first start that loads
//! every parent removes the true orphans.
//!
//! # Collisions
//!
//! A write names what the node shows as current for each field it changes, so
//! writes of one server never collide with each other. Changes from another
//! node that had not seen each other can. A field with a collision then loads
//! as the change that states the greatest height, and as absent when that is a
//! removal. The other changes stay in the journal. Each type with such rows is
//! logged at ERROR, with the entry id and the writer of each value for the
//! first few, and counted in [`Status::collisions`]. There is no way yet to
//! look at the alternates or to choose one. A later write that changes the
//! field, or removes the row, names all of them, and so replaces them. Once
//! it is on the disk the store logs what it replaced, at WARN.
//!
//! # Levels
//!
//! The store records one major for each package that defines a type, its
//! level, and writes the package's rows at it. The major comes from the
//! package's `stored-types.txt`, which [`myko::stored`] describes. It is the
//! last one at which a stored type changed. So a build of another release that
//! changed none has the same level, and the two read each other's rows. A
//! package without that file has the major of its version, and its next major
//! hides its rows. The store logs that at WARN.
//!
//! - A program with a greater major whose readers take every row of the majors
//!   before it rewrites those rows at the start and raises the level. A type
//!   that did not change needs no reader. This cannot be undone: a level never
//!   goes down.
//! - A program that lacks a reader, or whose reader refuses a value, one with
//!   a lower major, and one whose types are not as its file has them, hold the
//!   package. Its rows stay in the journal, the server does not get them, and
//!   a write of its types is refused with the reason. The log and the health
//!   report say why and how many rows of which type and major, for as long as
//!   the store is open, and [`Status::held`] counts them. Other packages go
//!   on. The first program that can take the rows shows them again.
//!   A raise has no limit in time. It logs how many rows are ahead, and then
//!   every [`RAISE_LOG_ENV`] how many are done. When the numbers stand still,
//!   the disk hangs.
//! - Rows of a type that has another name or another package now are written
//!   under the new one at the start.
//!
//! # A folder that is refused
//!
//! An open refuses, says why, and writes no entry when another process holds
//! the folder, when the journal is damaged or gone, when the key file and the
//! journal do not belong together, when another build wrote entries that this
//! one does not read, and when the node's own chain has an entry that is
//! missing, forked, held without its content or not accepted. See
//! [`StartError`]. A damaged journal file is left byte for byte as it was. A
//! store written before levels were recorded, or before a change named the
//! statement it is written under, need not open.
//!
//! # A disk that hangs or fails
//!
//! The store keeps what it accepts and goes on by itself when the disk is
//! back. A commit that failed may be stored all the same. The entries that
//! waited are kept as they were signed and committed again, which changes
//! nothing where they are stored, so no number is signed twice. A node whose
//! journal failed in one of its own calls answers nothing more, and the store
//! opens another on the same journal. [`NodeStore::status`] is read from memory and answers meanwhile. It
//! gives out only what is on the disk. When writes have waited for
//! [`STALL_TIMEOUT_ENV`] with none stored, the health report is unhealthy. It
//! is unhealthy too while writes are stored and one still waited that long,
//! because then they arrive faster than they are stored.
//!
//! # One order
//!
//! The journal always holds a beginning of the order in which all writes were
//! made in memory. An answer waits until everything written before its end is
//! stored, so it waits for all that its command saw. A flush ends where no
//! command is open, when there is such a place within [`GAP_ENV`], and else
//! goes through the commands that run. An entry then names those, and another
//! one says when they ended. After a crash, a command without an end is listed
//! as interrupted. A change that comes from no command and can write more than
//! one row, such as a removal that a client publishes, is one too. The README
//! says what a person and an operator do then.
//!
//! An answer says nothing of a command of a saga that a write set off, nor of a
//! thread that a command left behind. They write later.
//!
//! # Roots
//!
//! A row sits under the private root of the node, which the first start
//! founds, unless its type is securable or a field of the type leads to a
//! securable type (see `myko::item::kind`). Then it sits under the root of
//! the topmost securable row above it: a row of a root type under a root of
//! its own, which the store founds with the row, and a row below it under
//! the root of the row that it names.
//!
//! A row keeps the root of its first write. No write is refused for where
//! its row would go: a new row that names no parent under a root, or parents
//! under different roots, is under the private root. A write that names
//! another parent later is refused only when a node of another principal
//! holds the root of the row, or when that parent is under a root of another
//! principal. A root with a row that named a parent outside it is given to
//! no node of another principal. The README has the list.
//!
//! A journal from before this has every row under the private root. They
//! stay there with every row that is written below them. The store logs each
//! type that has such rows once, and [`Status::not_copied`] counts them.
//!
//! One commit holds what a command wrote under every root, so a crash leaves
//! all of it or none. Its transaction is one, whatever roots its rows are
//! under.
//!
//! # Undo, history and replay
//!
//! The entry of a write says which transaction it belongs to, and which
//! command made it for which user. The node signs that. The user did not, so
//! it is the node's word and not proof. When a transaction is at its end an
//! entry says so, and only then can it be undone.
//!
//! An undo is a transaction of its own. Its entries set what was before, name
//! what they replace, and say which transaction they undo. Nothing is taken
//! out of the chain. A transaction is undone once. A later change of somebody
//! else's to a row of it is a conflict.
//!
//! The journal keeps the order in which the node stored its entries: its own
//! under every root, and those of other nodes. History, undo, replay and the
//! list of interrupted commands go by that order. A change that another node
//! wrote is nobody's transaction here. It is in the way of an undo as a later
//! change of somebody else is, and no undo takes it back.
//!
//! `history.redb` in the folder is an index over that order, made from the
//! journal alone. The values stay in the journal and are read when asked for.
//! It holds only what is on the disk, and is made again when it is missing or
//! damaged.
//!
//! What a package's rewrite to a new major wrote is no user's change. What a
//! transaction before it changed is brought to the new major by the
//! [`Readers`] of the program that runs. A program without the reader does not
//! offer the transaction, and refuses to undo it.
//!
//! A replay leaves out rows that this program does not read exactly, and rows
//! of types that the server does not have. It logs how many of which type.
//!
//! # Closing
//!
//! [`NodeStore::close`] lets the commands that run write until their end. One
//! that has not ended after [`FLUSH_TIMEOUT_ENV`] is stored as far as it came,
//! and the next start lists it as interrupted. A read of the history returns
//! that the store is closed from the start of the close on, so a command that
//! the disk blocks in one ends too.
//!
//! A close goes on for as long as writes reach the disk. When
//! none did for [`FLUSH_TIMEOUT_ENV`], it gives up and returns how many are
//! lost. One commit that takes longer than that looks the same as a disk that
//! hangs, because a commit says nothing until it returns. So the limit must be
//! longer than the disk's slowest commit. A server logs that at ERROR, and `MykoServer::run` returns the error.
//! A second signal to a server that closes its store is logged and changes
//! nothing.
//!
//! A start that is stopped has nothing to close. What it notes of the forms of
//! its types is in one commit, so the next start finds all of it or nothing.
//! A read of the history that a close cuts short says that the store is closed,
//! and never that a row does not read.
//!
//! After the last commit it lets go of the history index and of the journal,
//! and each has the same limit. For a store with 1,000,000 rows that took 0.3
//! seconds at most for the index and 0.04 for the journal, and in a debug build
//! 0.7 and 0.04 (measured). The index holds at most 65,536 entries that are not
//! flushed, so that part does not grow with the store (read from the code). A
//! disk that others write to can take seconds for one flush, and says nothing
//! until it is done. Freeing the memory of that store took 6 to 20 seconds, and
//! a close does not wait for it.
//!
//! # Memory
//!
//! The node keeps every change it holds in memory, replaced ones included.
//! So memory grows with the number of writes, and not only of rows: by about
//! 4.8 KB of resident memory for each rewrite of one field (measured).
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
//! - No saga cursor is kept.
//! - Nothing is sent to another node, and no grant is written or checked.
//! - A server that has loaded its rows does not see what another node wrote
//!   before its next start. [`NodeStore::receive`] takes such entries.
//! - The store writes nothing under a root that another principal owns.

#![forbid(unsafe_code)]

mod counts;
mod folder;
mod forms;
mod grouped;
mod history;
mod levels;
mod limits;
mod moves;
pub mod net;
mod offers;
mod places;
mod progress;
mod queue;
pub mod reversal;
mod rows;
mod store;

pub use folder::{DataFolder, StartError};
pub use grouped::{Grouped, Reopen};
pub use levels::{Readers, Upgrade};
pub use store::{
    CLOSED, FLUSH_TIMEOUT_ENV, GAP_ENV, MAX_PENDING_ENV, NodeStore, RAISE_LOG_ENV, RETRY_DELAY_ENV,
    STALL_TIMEOUT_ENV, Status, StoreOptions,
};

/// An empty folder for one test, in memory where the system has a folder for
/// that. The tests beside the code are about the store, and a real disk that is
/// busy would add waits of its own.
#[cfg(test)]
pub(crate) fn test_folder(name: &str) -> Result<std::path::PathBuf, String> {
    let memory = std::path::PathBuf::from("/dev/shm");
    let root = if memory.is_dir() {
        memory
    } else {
        std::env::temp_dir()
    };
    let folder = root.join(format!("myko-node-store-{name}-{}", std::process::id()));
    if folder.exists() {
        std::fs::remove_dir_all(&folder).map_err(|error| error.to_string())?;
    }
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    Ok(folder)
}
