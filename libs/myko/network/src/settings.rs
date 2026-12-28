//! What an operator sets about the network, and how it is read from the
//! environment.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};

use myko_entry::PublicKey;

use crate::Error;

/// Whether the server joins the network at all. `1`, `true` or `on` joins.
/// Anything else, and no value, leaves the server alone.
pub const ON_ENV: &str = "MYKO_NETWORK";
/// The UDP port that peers reach this node on. 0, the default, is any free
/// one, which suits a node that only dials.
pub const PORT_ENV: &str = "MYKO_NETWORK_PORT";
/// The address that the port is bound on. The default is every address of
/// the machine.
pub const BIND_ENV: &str = "MYKO_NETWORK_BIND";
/// The peers, separated by commas or spaces, each as `key@host:port`. The key
/// is the one that the peer logs when it starts.
pub const PEERS_ENV: &str = "MYKO_NETWORK_PEERS";
/// The URL of a relay for peers that cannot be reached directly. None by
/// default: the node then talks only to the addresses it was given.
pub const RELAY_ENV: &str = "MYKO_NETWORK_RELAY";

/// How long a connection may be silent before it counts as lost, in
/// milliseconds. 0 is no limit, and then a peer that is gone is noticed only
/// when the transport gives up.
pub const IDLE_ENV: &str = "MYKO_NETWORK_IDLE_MS";
/// How long the start waits for the port when another process still has it,
/// in milliseconds. 0 is no limit.
pub const BIND_WAIT_ENV: &str = "MYKO_NETWORK_BIND_WAIT_MS";

/// A peer and where to reach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerAt {
    pub key: PublicKey,
    pub address: SocketAddr,
}

impl PeerAt {
    /// Reads `key@host:port`.
    ///
    /// # Errors
    ///
    /// Returns which part does not read.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let bad = |why: &str| Error::Setting(format!("the peer `{text}` {why}"));
        let (key, address) = text
            .split_once('@')
            .ok_or_else(|| bad("is not written as key@host:port"))?;
        let key = PublicKey::parse(key).map_err(|_| bad("has a key that does not read"))?;
        let address = address
            .parse()
            .map_err(|_| bad("has an address that is not ip:port"))?;
        Ok(Self { key, address })
    }
}

/// The settings of a network. [`Settings::from_env`] reads them from the
/// environment, and a program can set each one itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub on: bool,
    pub bind: SocketAddr,
    pub peers: Vec<PeerAt>,
    pub relay: Option<String>,
    /// See [`IDLE_ENV`].
    pub idle_ms: u64,
    /// See [`BIND_WAIT_ENV`].
    pub bind_wait_ms: u64,
    /// The limits and times of the connections. Each has a default, and 0 is
    /// no limit.
    pub options: myko_iroh::Options,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            on: false,
            bind: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            peers: Vec::new(),
            relay: None,
            idle_ms: 10_000,
            bind_wait_ms: 5000,
            options: myko_iroh::Options::default(),
        }
    }
}

impl Settings {
    /// Reads the settings from the environment, see [`ON_ENV`], [`PORT_ENV`],
    /// [`BIND_ENV`], [`PEERS_ENV`], [`RELAY_ENV`], [`IDLE_ENV`] and
    /// [`BIND_WAIT_ENV`].
    ///
    /// # Errors
    ///
    /// Returns the setting that does not read. A network that is off reads
    /// the others all the same, so a wrong one shows before it is needed.
    pub fn from_env() -> Result<Self, Error> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// As [`Settings::from_env`], from any source of names and values.
    ///
    /// # Errors
    ///
    /// As [`Settings::from_env`].
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, Error> {
        let value = |name: &str| lookup(name).filter(|value| !value.trim().is_empty());
        let mut settings = Self::default();
        if let Some(on) = value(ON_ENV) {
            settings.on = matches!(on.trim().to_ascii_lowercase().as_str(), "1" | "true" | "on");
        }
        if let Some(bind) = value(BIND_ENV) {
            let ip = bind.trim().parse().map_err(|_| {
                Error::Setting(format!("{BIND_ENV} is `{bind}`, which is no address"))
            })?;
            settings.bind.set_ip(ip);
        }
        if let Some(port) = value(PORT_ENV) {
            let port = port
                .trim()
                .parse()
                .map_err(|_| Error::Setting(format!("{PORT_ENV} is `{port}`, which is no port")))?;
            settings.bind.set_port(port);
        }
        if let Some(peers) = value(PEERS_ENV) {
            let each = peers
                .split([',', ' ', '\n'])
                .filter(|peer| !peer.is_empty());
            settings.peers = each.map(PeerAt::parse).collect::<Result<_, _>>()?;
        }
        settings.relay = value(RELAY_ENV).map(|relay| relay.trim().to_owned());
        for (name, time) in [
            (IDLE_ENV, &mut settings.idle_ms),
            (BIND_WAIT_ENV, &mut settings.bind_wait_ms),
        ] {
            if let Some(millis) = value(name) {
                *time = millis.trim().parse().map_err(|_| {
                    Error::Setting(format!("{name} is `{millis}`, which is no number"))
                })?;
            }
        }
        Ok(settings)
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use myko_entry::{Keypair, Signer as _};

    use super::{BIND_ENV, ON_ENV, PEERS_ENV, PORT_ENV, Settings};
    use crate::Error;

    fn read(pairs: &[(&str, String)]) -> Result<Settings, Error> {
        Settings::from_lookup(|name| {
            let found = pairs.iter().find(|(key, _)| *key == name);
            found.map(|(_, value)| value.clone())
        })
    }

    #[test]
    fn nothing_set_is_a_network_that_is_off() -> Result<(), Error> {
        let settings = read(&[])?;
        assert!(!settings.on);
        assert!(settings.peers.is_empty());
        assert_eq!(settings.relay, None);
        Ok(())
    }

    #[test]
    fn the_port_the_address_and_the_peers_are_read() -> Result<(), Error> {
        let key = Keypair::from_seed(&[7; 32]).public();
        let settings = read(&[
            (ON_ENV, "1".to_owned()),
            (BIND_ENV, "127.0.0.1".to_owned()),
            (PORT_ENV, "4101".to_owned()),
            (
                PEERS_ENV,
                format!("{key}@127.0.0.1:4102, {key}@127.0.0.1:4103"),
            ),
        ])?;
        assert!(settings.on);
        assert_eq!(settings.bind.to_string(), "127.0.0.1:4101");
        let addresses: Vec<_> = settings
            .peers
            .iter()
            .map(|peer| peer.address.port())
            .collect();
        assert_eq!(addresses, [4102, 4103]);
        assert!(settings.peers.iter().all(|peer| peer.key == key));
        Ok(())
    }

    #[test]
    fn a_peer_that_does_not_read_is_an_error_also_when_the_network_is_off() {
        let read = read(&[(PEERS_ENV, "nobody@nowhere".to_owned())]);
        assert!(matches!(read, Err(Error::Setting(_))));
    }
}
