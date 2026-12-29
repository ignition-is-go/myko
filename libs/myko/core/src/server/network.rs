//! Joining a server to other servers.
//!
//! A server shares rows with other servers when its store is joined to a
//! network. The network is a crate of its own, so a server without one links
//! no transport. A program builds it and hands it to the server's builder,
//! which joins the server's store to it before the rows are loaded.

use std::{sync::Arc, time::Duration};

use serde::{Deserialize, Serialize};

use super::DurableStore;
use crate::{graph::EntityRef, wire::MEvent};

/// What joins the store of a server to other nodes.
pub trait Network: Send + 'static {
    /// Joins `store`. It is called once, before the server loads its rows.
    ///
    /// # Errors
    ///
    /// Returns why the store cannot be joined. The server does not start then.
    fn join(self: Box<Self>, store: &Arc<dyn DurableStore>) -> Result<Arc<dyn Joined>, String>;
}

/// A store that is joined. To drop it leaves the network.
pub trait Joined: Send + Sync + 'static {
    fn health(&self) -> NetworkHealth;

    /// The next rows that other nodes changed, each as it is to be shown now:
    /// a SET with all of its fields, or a DEL with its id. It waits for them
    /// for as long as `wait`.
    fn next_rows(&self, wait: Duration) -> Option<Vec<MEvent>> {
        let _ = wait;
        None
    }

    /// Whether a local write of the row waits for the store, see
    /// [`crate::server::PeerRows::show`].
    fn newer_here(&self, entity_type: &str, id: &str) -> bool {
        let _ = (entity_type, id);
        false
    }

    /// Asks for rows once more that were passed over because a local write of
    /// them waited.
    fn show_again(&self, rows: &[EntityRef]) {
        let _ = rows;
    }

    /// Gives or takes access to a root.
    ///
    /// # Errors
    ///
    /// Returns why nothing was changed.
    fn change_access(&self, change: &RootAccess) -> Result<(), String> {
        let _ = change;
        Err("this server is not joined to a network".to_owned())
    }
}

/// A change of who may read or write under one root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RootAccess {
    /// The type of the row that is the root.
    pub root_type: String,
    pub root_id: String,
    /// The key of a node, or the id of a principal, as health shows them.
    pub to: String,
    /// What is given. `None` takes away what was given before.
    pub access: Option<RootAccessKind>,
    /// The one type it is for. `None` is the whole root.
    pub item_type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootAccessKind {
    Read,
    /// To read, and to write rows that go back to the owner.
    Write,
}

/// What a server knows of the other nodes and of the roots it copies.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkHealth {
    /// Whether the network is switched on.
    pub on: bool,
    /// The key of this node, which a peer names in its settings.
    pub key: Option<String>,
    /// Where peers reach this node.
    pub address: Option<String>,
    pub peers: Vec<PeerHealth>,
    pub roots: Vec<RootHealth>,
    /// The rows that no server of another principal gets, though they are
    /// securable rows or name a parent under the root of one. One for each
    /// type that has such rows.
    pub not_copied: Vec<NotCopied>,
}

/// Rows of one type that stay with this server, see
/// [`NetworkHealth::not_copied`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NotCopied {
    pub item_type: String,
    pub rows: u64,
    /// Why they stay, in words for a person.
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PeerHealth {
    pub key: String,
    pub connected: bool,
    /// Milliseconds since 1970, by the clock of this node.
    pub last_seen: Option<u64>,
    /// The roots it did not answer for as a node does.
    pub faults: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RootHealth {
    pub root: String,
    /// The type of the row that the root was founded for.
    pub root_type: Option<String>,
    /// Whether this node founded it.
    pub own: bool,
    /// Whether this node lacks nothing of what it copies of the root.
    pub complete: bool,
    /// Why it is not complete.
    pub reason: Option<String>,
    /// Rows that are held and not loaded, each with the reason.
    pub held: Vec<String>,
    /// Whether the owner's node said that this node may read the root no
    /// more. Nothing of the root is shown then, and nothing more is copied.
    pub withdrawn: bool,
    /// The rows that this node changed under the root and whose change does
    /// not count, each once as `Type id: why`. This node answered for each
    /// change when it wrote it. The owner took the right to write away
    /// before a node of the owner had the change, so nobody else has it. The
    /// change stays in the journal of this node, and the row is shown as it
    /// counts.
    pub not_counted: Vec<String>,
}
