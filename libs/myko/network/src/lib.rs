//! Joins a Myko server to other servers, so that they share rows.
//!
//! # Use
//!
//! ```no_run
//! # fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
//! use std::sync::Arc;
//! let store = Arc::new(myko_node_store::NodeStore::open("data")?);
//! let server = myko_server::MykoServer::builder()
//!     .with_store(store)
//!     .with_network(myko_network::Network::from_env()?)
//!     .build();
//! # drop(server); Ok(()) }
//! ```
//!
//! That is all a program does. The settings switch the network on and name
//! the peers, see [`Settings`]. With `MYKO_NETWORK` unset the call joins
//! nothing, so a program makes it always.
//!
//! # What is shared
//!
//! `securable` is the boundary, for access and for what is copied. A type
//! says nothing else of it in `#[myko_item]`. A row of a securable type with
//! no securable type above it founds a root with its first write. Every
//! other row goes with the topmost securable row that its fields lead to. A
//! field leads to its parent when it has `#[belongs_to(..)]` and is in the
//! securable tree, or `#[securable_via(Parent)]`, which is for a field that
//! is no `belongs_to`.
//!
//! Whoever founds a root owns it and gives other nodes access to it with the
//! stock command, whole or by type, while everything runs. Access for a
//! principal is not built yet, and the command refuses it. A node copies what
//! it may read and shows it, and writes back what it may write. A row whose
//! fields lead to no securable row never leaves the server.

#![forbid(unsafe_code)]

mod join;
mod settings;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use iroh::Endpoint;
use myko::{
    graph::EntityRef,
    server::{DurableStore, Joined, NetworkHealth, RootAccess, RootAccessKind},
    wire::MEvent,
};
use myko_entry::{Access, PrincipalId, PublicKey};
pub use myko_iroh::Options;
use myko_journal_redb::RedbJournal;
use myko_node_store::NodeStore;
use myko_node_store::net::{AccessChange, To};
pub use settings::{
    BIND_ENV, BIND_WAIT_ENV, IDLE_ENV, ON_ENV, PEERS_ENV, PORT_ENV, PeerAt, RELAY_ENV, Settings,
};
use tokio::runtime::Handle;

/// Why a network was not made, or did not join a store.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Setting(String),
    #[error("the store cannot be joined: {0}")]
    Store(String),
    #[error("the endpoint could not be opened: {0}")]
    Endpoint(String),
}

/// A network that a server's builder takes, see the crate's first page.
#[derive(Debug)]
pub struct Network {
    settings: Settings,
    endpoint: Option<Endpoint>,
    runtime: Option<Handle>,
}

impl Network {
    /// A network as the environment describes it, see [`Settings::from_env`].
    ///
    /// # Errors
    ///
    /// Returns the setting that does not read.
    pub fn from_env() -> Result<Self, Error> {
        Ok(Self::from_settings(Settings::from_env()?))
    }

    #[must_use]
    pub const fn from_settings(settings: Settings) -> Self {
        Self {
            settings,
            endpoint: None,
            runtime: None,
        }
    }

    /// A network that the program describes itself. It is on unless the
    /// program says otherwise.
    #[must_use]
    pub fn builder() -> Builder {
        Builder(Self::from_settings(Settings {
            on: true,
            ..Settings::default()
        }))
    }

    #[must_use]
    pub const fn settings(&self) -> &Settings {
        &self.settings
    }
}

/// Builds a [`Network`] in a program, in place of the environment.
#[derive(Debug)]
pub struct Builder(Network);

impl Builder {
    /// Starts from the settings of the environment, so that the program only
    /// adds what they cannot say.
    ///
    /// # Errors
    ///
    /// As [`Settings::from_env`].
    pub fn from_env() -> Result<Self, Error> {
        Ok(Self(Network::from_env()?))
    }

    #[must_use]
    pub const fn on(mut self, on: bool) -> Self {
        self.0.settings.on = on;
        self
    }

    /// The UDP port that peers reach this node on.
    #[must_use]
    pub const fn port(mut self, port: u16) -> Self {
        self.0.settings.bind.set_port(port);
        self
    }

    #[must_use]
    pub const fn bind(mut self, address: IpAddr) -> Self {
        self.0.settings.bind.set_ip(address);
        self
    }

    /// One more peer: the key of its node, and where its endpoint is.
    #[must_use]
    pub fn peer(mut self, key: PublicKey, address: SocketAddr) -> Self {
        self.0.settings.peers.push(PeerAt { key, address });
        self
    }

    #[must_use]
    pub fn relay(mut self, url: impl Into<String>) -> Self {
        self.0.settings.relay = Some(url.into());
        self
    }

    #[must_use]
    pub fn options(mut self, options: Options) -> Self {
        self.0.settings.options = options;
        self
    }

    /// An endpoint that the program built, in place of the one that the
    /// settings describe. Its relays, lookups and addresses are the
    /// program's. It must have the key of the node, which is the key of the
    /// store, so that peers find the node by one key.
    #[must_use]
    pub fn endpoint(mut self, endpoint: Endpoint) -> Self {
        self.0.endpoint = Some(endpoint);
        self
    }

    /// The runtime that the connections run on. Without this the network has
    /// one of its own, with two threads. The join blocks on it from the thread
    /// of the store, so one that is given must have a thread free to run.
    #[must_use]
    pub fn runtime(mut self, runtime: Handle) -> Self {
        self.0.runtime = Some(runtime);
        self
    }

    #[must_use]
    pub fn build(self) -> Network {
        self.0
    }
}

impl myko::server::Network for Network {
    fn join(self: Box<Self>, store: &Arc<dyn DurableStore>) -> Result<Arc<dyn Joined>, String> {
        if !self.settings.on {
            tracing::info!("the network is off: {ON_ENV} is not set");
            return Ok(Arc::new(Off));
        }
        let node_store = node_store(store)
            .ok_or_else(|| Error::Store("it is no node store".to_owned()).to_string())?;
        let tasks = match self.runtime {
            Some(handle) => join::Tasks::Given(handle),
            None => join::Tasks::Own(join::own_runtime()?),
        };
        let joiner = join::Joiner {
            settings: self.settings,
            endpoint: self.endpoint,
            tasks,
        };
        node_store
            .join::<RedbJournal, _>(joiner)
            .map_err(|why| Error::Store(why).to_string())?;
        Ok(Arc::new(On(Arc::clone(store))))
    }
}

fn node_store(store: &Arc<dyn DurableStore>) -> Option<&NodeStore> {
    store.as_any()?.downcast_ref()
}

/// A network that is switched off.
struct Off;

impl Joined for Off {
    fn health(&self) -> NetworkHealth {
        NetworkHealth::default()
    }
}

/// A store that is joined.
struct On(Arc<dyn DurableStore>);

impl Joined for On {
    fn health(&self) -> NetworkHealth {
        node_store(&self.0).map_or_else(NetworkHealth::default, NodeStore::network_health)
    }

    fn next_rows(&self, wait: Duration) -> Option<Vec<MEvent>> {
        node_store(&self.0)?.next_peer_rows(wait)
    }

    fn newer_here(&self, entity_type: &str, id: &str) -> bool {
        node_store(&self.0).is_some_and(|store| store.newer_here(entity_type, id))
    }

    fn show_again(&self, rows: &[EntityRef]) {
        if let Some(store) = node_store(&self.0) {
            let rows = rows.iter();
            store.show_again(rows.map(|row| (Arc::clone(&row.entity_type), Arc::clone(&row.id))));
        }
    }

    fn change_access(&self, change: &RootAccess) -> Result<(), String> {
        let store = node_store(&self.0).ok_or("the store is no node store")?;
        let to = match PublicKey::parse(&change.to) {
            Ok(key) => To::Node(key),
            Err(_) => To::Principal(PrincipalId::parse(&change.to).map_err(|_| {
                format!(
                    "`{}` is neither the key of a node nor the id of a principal",
                    change.to
                )
            })?),
        };
        store.change_access(AccessChange {
            root: (
                change.root_type.as_str().into(),
                change.root_id.as_str().into(),
            ),
            to,
            access: change.access.map(|access| match access {
                RootAccessKind::Read => Access::Read,
                RootAccessKind::Write => Access::Write,
            }),
            only: change.item_type.as_deref().map(Into::into),
        })
    }
}

/// The key of the node whose data folder is `path`, as other nodes name it in
/// [`PEERS_ENV`]. The folder is made when it is not there, so the key can be
/// handed out before the first start.
///
/// # Errors
///
/// Returns an error if the folder cannot be read or made.
pub fn key_of(path: impl Into<std::path::PathBuf>) -> Result<PublicKey, Error> {
    NodeStore::key_of(path).map_err(Error::Store)
}
