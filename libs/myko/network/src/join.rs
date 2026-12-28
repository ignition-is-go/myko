//! The driver of a store that is joined: an endpoint, the tasks that dial
//! and read, and the stepper that the thread of the store calls.

use std::time::Duration;

use iroh::{
    Endpoint, EndpointAddr, RelayMode, SecretKey,
    endpoint::{IdleTimeout, PortmapperConfig, presets},
    protocol::Router,
};
use myko_entry::{PublicKey, Signer};
use myko_iroh::{ALPN, Events, Heard, Peering, Stepper};
use myko_journal::{Journal, JournalError};
use myko_node_store::net::{Driver, Join, Start};
use myko_peer::{About, Event, Hub, Origin};
use tokio::runtime::{Handle, Runtime};

use crate::{PeerAt, Settings};

/// The runtime that the connections run on.
pub enum Tasks {
    Given(Handle),
    Own(Runtime),
}

impl Tasks {
    fn handle(&self) -> Handle {
        match self {
            Self::Given(handle) => handle.clone(),
            Self::Own(runtime) => runtime.handle().clone(),
        }
    }
}

/// What a store needs to join: the settings, and an endpoint when the program
/// built one.
pub struct Joiner {
    pub settings: Settings,
    pub endpoint: Option<Endpoint>,
    pub tasks: Tasks,
}

/// The key of a node as the transport has it. The endpoint of a node has the
/// key of the node.
pub fn endpoint_id(key: &PublicKey) -> Result<iroh::EndpointId, String> {
    let PublicKey::Ed25519(bytes) = key;
    iroh::EndpointId::from_bytes(bytes).map_err(|error| format!("the key {key}: {error}"))
}

fn address_of(peer: &PeerAt) -> Result<EndpointAddr, String> {
    Ok(EndpointAddr::new(endpoint_id(&peer.key)?).with_ip_addr(peer.address))
}

async fn bind(settings: &Settings, secret: [u8; 32]) -> Result<Endpoint, String> {
    let relay = match &settings.relay {
        None => RelayMode::Disabled,
        Some(url) => {
            let url = url
                .parse()
                .map_err(|error| format!("the relay `{url}` is no URL: {error}"))?;
            RelayMode::custom([url])
        }
    };
    let idle = match settings.idle_ms {
        0 => None,
        millis => Some(
            IdleTimeout::try_from(Duration::from_millis(millis))
                .map_err(|error| format!("the idle time of {millis} ms: {error}"))?,
        ),
    };
    let since = std::time::Instant::now();
    loop {
        let mut transport = settings.options.transport().max_idle_timeout(idle);
        if settings.idle_ms > 0 {
            // A third of the idle time, so that a link that works never looks idle.
            let alive = Duration::from_millis(settings.idle_ms.div_ceil(3));
            transport = transport.keep_alive_interval(alive);
        }
        let bound = Endpoint::builder(presets::Minimal)
            .secret_key(SecretKey::from_bytes(&secret))
            .transport_config(transport.build())
            .relay_mode(relay.clone())
            .portmapper_config(PortmapperConfig::Disabled)
            .clear_ip_transports()
            .bind_addr(settings.bind)
            .map_err(|error| format!("the address {}: {error}", settings.bind))?
            .bind()
            .await;
        // A port is free a moment after the process that had it is gone.
        let waited = u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX);
        let may_wait = settings.bind_wait_ms == 0 || waited < settings.bind_wait_ms;
        match bound {
            Ok(endpoint) => return Ok(endpoint),
            Err(_) if settings.bind.port() != 0 && may_wait => {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Err(error) => return Err(format!("binding {}: {error}", settings.bind)),
        }
    }
}

impl Join for Joiner {
    fn join<J: Journal + 'static, S: Signer + 'static>(
        self,
        hub: Hub<J, S>,
        start: Start,
    ) -> Result<Box<dyn Driver<J, S>>, (Option<Box<Hub<J, S>>>, String)> {
        let handle = self.tasks.handle();
        let endpoint = match self.endpoint {
            Some(endpoint) => Ok(endpoint),
            None => handle.block_on(bind(&self.settings, start.secret)),
        };
        let endpoint = match endpoint {
            Ok(endpoint) => endpoint,
            Err(why) => return Err((Some(Box::new(hub)), why)),
        };
        let mut peers = Vec::new();
        for peer in &self.settings.peers {
            match address_of(peer) {
                Ok(address) => peers.push((peer.key, address)),
                Err(why) => return Err((Some(Box::new(hub)), why)),
            }
        }
        let entered = handle.enter();
        let mut slot = Some(hub);
        let mut options = self.settings.options.clone();
        // A peer of the settings is told what it may read, also when that is
        // nothing any more.
        options.peer.lets_withdrawn_in = true;
        let made = Peering::stepped(endpoint.clone(), options, start.wake, |options, run| {
            let mut hub = slot
                .take()
                .ok_or_else(|| JournalError("the hub was taken twice".to_owned()))?;
            hub.renew(options, run);
            Ok(hub)
        });
        let (peering, stepper) = match made {
            Ok(made) => made,
            // The hub is gone when the open took it. The store opens another.
            Err(error) => return Err((slot.map(Box::new), error.to_string())),
        };
        let router = Router::builder(endpoint.clone())
            .accept(ALPN, peering.clone())
            .spawn();
        let events = peering.events();
        drop(entered);
        let address = endpoint
            .bound_sockets()
            .first()
            .map(ToString::to_string)
            .unwrap_or_default();
        tracing::info!(key = %start.key, %address, peers = peers.len(), "the network is on");
        let mut driver = Stepping {
            stepper,
            peering,
            events,
            heard: None,
            peers,
            address,
            _router: router,
            _tasks: self.tasks,
        };
        driver.name_all();
        let entered = handle.enter();
        for (key, address) in &driver.peers {
            driver.peering.keep_dialing(*key, address.clone());
        }
        drop(entered);
        Ok(Box::new(driver))
    }
}

struct Stepping<J: Journal + 'static, S: Signer + 'static> {
    stepper: Stepper<J, S>,
    peering: Peering<J, S>,
    events: Events,
    heard: Option<Heard>,
    peers: Vec<(PublicKey, EndpointAddr)>,
    address: String,
    _router: Router,
    // NOTE(ts): the last field, so that the runtime ends after all that runs on it.
    _tasks: Tasks,
}

impl<J: Journal + 'static, S: Signer + 'static> Stepping<J, S> {
    /// Names the peers of the settings to the hub, and says where each one
    /// comes from, so that no stranger takes its place.
    fn name_all(&mut self) {
        let hub = self.stepper.hub_mut();
        for (key, address) in &self.peers {
            if !hub.is_named(key) {
                hub.name(*key, About::Roots(std::collections::BTreeSet::new()));
            }
            hub.expect(*key, Origin(*address.id.as_bytes()));
        }
    }
}

impl<J: Journal + 'static, S: Signer + 'static> Driver<J, S> for Stepping<J, S> {
    fn hub(&self) -> &Hub<J, S> {
        self.stepper.hub()
    }

    fn hub_mut(&mut self) -> &mut Hub<J, S> {
        self.stepper.hub_mut()
    }

    fn hear(&mut self) {
        if self.heard.is_none() {
            let ((), heard) = self.stepper.hear(|_| ());
            self.heard = Some(heard);
        }
    }

    fn send(&mut self) -> Vec<Event> {
        let Some(heard) = self.heard.take() else {
            return Vec::new();
        };
        if self.stepper.send(heard) {
            tracing::info!("the network was told to stop");
        }
        let mut events = Vec::new();
        while let Some(event) = self.events.try_recv() {
            match event {
                Ok(event) => events.push(event),
                Err(lost) => tracing::warn!(?lost, "events of the network were not read in time"),
            }
        }
        events
    }

    fn rest(&mut self) -> Duration {
        self.stepper.rest()
    }

    fn address(&self) -> Option<String> {
        Some(self.address.clone())
    }

    fn replace(&mut self, hub: Hub<J, S>) {
        self.heard = None;
        drop(self.stepper.replace(hub));
        self.name_all();
    }
}

/// Opens a runtime of the network's own, for a program that has none.
pub fn own_runtime() -> Result<Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("myko-network")
        .enable_all()
        .build()
        .map_err(|error| format!("no runtime for the network: {error}"))
}
