//! Joining a server to other servers.
//!
//! A server shares rows with other servers when its store is joined to a
//! network. The network is a crate of its own, so a server without one links
//! no transport. A program builds it and hands it to the server's builder,
//! which joins the server's store to it before the rows are loaded.

use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::DurableStore;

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
}
