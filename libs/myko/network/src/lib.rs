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
//! A type says `root` in `#[myko_item]` when other rows live under it. The
//! rows of the types below follow from their relations. Whoever founds a root
//! owns it and gives other nodes or principals access to it with the stock
//! command, whole or by type, while everything runs. A node copies what it may
//! read and shows it, and writes back what it may write. Rows of a type with
//! no path to a root type never leave the server.

#![forbid(unsafe_code)]

mod settings;

use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

use iroh::Endpoint;
use myko::server::{DurableStore, Joined, NetworkHealth};
use myko_entry::PublicKey;
pub use myko_iroh::Options;
pub use settings::{BIND_ENV, ON_ENV, PEERS_ENV, PORT_ENV, PeerAt, RELAY_ENV, Settings};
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

    /// The runtime that the connections run on. Without this it is the one
    /// that the server is built in, and a runtime of the network's own when
    /// there is none.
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
        let _ = (store, self.endpoint, self.runtime);
        Err(Error::Store("the join is not built yet".to_owned()).to_string())
    }
}

/// A network that is switched off.
struct Off;

impl Joined for Off {
    fn health(&self) -> NetworkHealth {
        NetworkHealth::default()
    }
}
