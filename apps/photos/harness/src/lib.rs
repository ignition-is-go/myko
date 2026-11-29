//! In-process mesh of photo-library nodes for federation integration tests.
//!
//! Each node is a real `myko_node::Node` with its own Redb journal in a temp
//! directory and an Iroh endpoint bound to loopback, opened the same way the
//! `myko-node` integration tests open theirs. There is no in-memory transport:
//! nodes talk Iroh over 127.0.0.1.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use base64::Engine as _;
use hyphae::Gettable as _;
use myko_federation::{
    AccessPolicy, AllowAllAccessPolicy, CommandWatchingClient as _, FederationPermission,
    ItemQuery, ItemQueryResult, MykoCommand, NodeId, PrincipalId, ScopeGrant, ScopeGrantCoverage,
    ScopeGrantPolicy,
};
use myko_node::{
    AddPeer, ConfigureLanDiscovery, EndpointId, NativeNodeDescriptor, NearbyNodesView, Node,
    RemovePeer, SetPeerReplication, endpoint_principal_id, peer_id,
};
use myko_photos_core::{
    AlbumId, AlbumPhotos, GetAllAlbums, GetAllPhotos, GetAllThumbnails, GetPhotosWithAlbum,
    PhotoId, PhotoWithAlbum, SearchPhoto, album_scope,
};

pub use myko_photos_core as core;
pub use myko_photos_core::{Capacity, Copying, Device, Role};

const RETRY_INTERVAL: Duration = Duration::from_millis(20);
/// Upper bound for anything a test waits on across the mesh.
pub const SETTLE: Duration = Duration::from_secs(10);

/// Where a node listens and how far away its peers may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    /// 127.0.0.1 only; peers on this machine find each other through `.peer` files.
    #[default]
    Loopback,
    /// Every interface, with Iroh relays and hole punching, so other machines can reach the node.
    Lan,
}

impl Network {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Loopback => "loopback",
            Self::Lan => "lan",
        }
    }
}

impl std::fmt::Display for Network {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.name())
    }
}

impl std::str::FromStr for Network {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text.trim().to_ascii_lowercase().as_str() {
            "loopback" => Ok(Self::Loopback),
            "lan" => Ok(Self::Lan),
            other => Err(format!("unknown network {other:?}: use loopback or lan")),
        }
    }
}

/// Prefix of the one-line address text, so a pasted line is recognisable and versioned.
const ADDRESS_PREFIX: &str = "myko1:";

/// Encodes a node descriptor as one paste-safe line: `myko1:` then unpadded base64url of its JSON.
///
/// # Errors
///
/// Returns an error if the descriptor cannot be serialized.
pub fn address_text(descriptor: &NativeNodeDescriptor) -> Result<String, String> {
    let json = serde_json::to_vec(descriptor).map_err(|error| error.to_string())?;
    Ok(format!(
        "{ADDRESS_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
    ))
}

/// Parses [`address_text`] output, tolerating whitespace and line breaks a paste may add.
///
/// # Errors
///
/// Returns an error if the text is not an address line.
pub fn parse_address(text: &str) -> Result<NativeNodeDescriptor, String> {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let body = compact
        .strip_prefix(ADDRESS_PREFIX)
        .ok_or_else(|| format!("an address starts with {ADDRESS_PREFIX}"))?;
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .map_err(|error| format!("address is not valid base64url: {error}"))?;
    serde_json::from_slice(&json).map_err(|error| format!("address does not hold a node: {error}"))
}

/// A node seen through LAN discovery; its descriptor is unverified until followed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearbyNode {
    pub display_name: String,
    pub hostname: String,
    pub descriptor: NativeNodeDescriptor,
}

/// One running photo node.
pub struct PhotoNode {
    pub device: Device,
    pub node: Node,
}

impl PhotoNode {
    /// Opens (or reopens) a durable node whose identity and journal live in `data_dir`.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory, journal, or endpoint cannot be opened.
    pub async fn open(device: Device, data_dir: &Path, network: Network) -> Result<Self, String> {
        let application = myko_photos_core::photos_application();
        let policy =
            |_: &_| -> Result<Arc<dyn AccessPolicy>, _> { Ok(Arc::new(AllowAllAccessPolicy)) };
        let node = match network {
            Network::Loopback => {
                Node::open_loopback_application_with_policy(
                    data_dir,
                    RETRY_INTERVAL,
                    application,
                    policy,
                )
                .await
            }
            Network::Lan => {
                Node::open_application_with_policy(data_dir, RETRY_INTERVAL, application, policy)
                    .await
            }
        }
        .map_err(|error| format!("open {device}: {error}"))?;
        Ok(Self { device, node })
    }

    /// This node's current address as one line of text (see [`address_text`]).
    ///
    /// # Errors
    ///
    /// Returns an error if the descriptor cannot be serialized.
    pub fn address(&self) -> Result<String, String> {
        address_text(&self.node.descriptor())
    }

    /// Advertises this node on the LAN under `display_name` and starts browsing for others.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub async fn enable_discovery(&self, display_name: String) -> Result<(), String> {
        self.exec(ConfigureLanDiscovery {
            display_name,
            enabled: true,
        })
        .await
        .map(drop)
    }

    /// Nodes currently advertising on the LAN, this one excluded, sorted by name.
    ///
    /// # Errors
    ///
    /// Returns an error if the discovery view cannot be opened.
    pub fn nearby(&self) -> Result<Vec<NearbyNode>, String> {
        let application = self.node.application();
        let rows = application.watch_view(&NearbyNodesView {
            source_node: application.node_id(),
        })?;
        let own = self.node.address().id;
        let mut nearby: Vec<NearbyNode> = rows
            .snapshot()
            .into_iter()
            .map(|(_, row)| NearbyNode {
                display_name: row.node.display_name.clone(),
                hostname: row.node.hostname.clone(),
                descriptor: row.node.descriptor.clone(),
            })
            .filter(|node| node.descriptor.endpoint.id != own)
            .collect();
        nearby.sort_by(|a, b| (&a.display_name, &a.hostname).cmp(&(&b.display_name, &b.hostname)));
        Ok(nearby)
    }

    /// Adds `source` as a peer and starts copying its history (per-peer replication).
    ///
    /// # Errors
    ///
    /// Returns an error if the peer cannot be added.
    pub async fn follow(&self, source: NativeNodeDescriptor) -> Result<(), String> {
        self.exec(AddPeer {
            reference: source.into(),
        })
        .await
        .map(drop)
    }

    /// Switches per-peer copying on or off without forgetting the peer.
    ///
    /// # Errors
    ///
    /// Returns an error if the peer is unknown or the command fails.
    pub async fn set_copying(&self, source: EndpointId, copying: Copying) -> Result<(), String> {
        self.exec(SetPeerReplication {
            peer_id: peer_id(source),
            enabled: copying == Copying::On,
        })
        .await
        .map(drop)
    }

    /// Forgets `source`, ending replication from it.
    ///
    /// # Errors
    ///
    /// Returns an error if the peer cannot be removed.
    pub async fn unfollow(&self, source: EndpointId) -> Result<(), String> {
        self.exec(RemovePeer {
            peer_id: peer_id(source),
        })
        .await
    }

    #[must_use]
    pub fn node_id(&self) -> NodeId {
        self.node.node().node_id()
    }

    /// The transport principal other nodes see this node as; grants name it.
    #[must_use]
    pub fn principal(&self) -> PrincipalId {
        endpoint_principal_id(self.node.address().id)
    }

    /// Runs a command on this node and waits for its durable typed result.
    ///
    /// # Errors
    ///
    /// Returns the command or transport error as text.
    pub async fn exec<C: MykoCommand>(&self, command: C) -> Result<C::Output, String> {
        self.node
            .application()
            .exec_typed_command(command)
            .await
            .map_err(|error| error.to_string())
    }

    /// Items of one type that originated on `origin`, as materialized locally right now.
    ///
    /// # Errors
    ///
    /// Returns an error if the local watch cannot be opened.
    pub fn local_items<Q>(
        &self,
        origin: NodeId,
        album: &AlbumId,
        query: Q,
    ) -> Result<ItemQueryResult<Q>, String>
    where
        Q: ItemQuery + Send + 'static,
        ItemQueryResult<Q>: hyphae::CellValue + Default,
    {
        let watch = self
            .node
            .watch_items_reactive_in(origin, album_scope(album), query)
            .map_err(|error| error.to_string())?;
        Ok(watch.live().state().get().value.unwrap_or_default())
    }

    /// Albums from `origin` that this node holds a copy of.
    ///
    /// # Errors
    ///
    /// Returns an error if the local watch cannot be opened.
    pub fn albums(
        &self,
        origin: NodeId,
        album: &AlbumId,
    ) -> Result<Vec<myko_photos_core::Album>, String> {
        self.local_items(origin, album, GetAllAlbums {})
    }

    /// The thumbnail work list this node computes from its own copy.
    ///
    /// # Errors
    ///
    /// Returns an error if the local watches cannot be opened.
    pub fn missing_thumbnails(
        &self,
        origin: NodeId,
        album: &AlbumId,
    ) -> Result<Vec<myko_photos_core::PhotoId>, String> {
        let photos = self.local_items(origin, album, GetAllPhotos {})?;
        let thumbnails = self.local_items(origin, album, GetAllThumbnails {})?;
        Ok(myko_photos_core::photos_missing_thumbnails(
            &photos,
            &thumbnails,
        ))
    }

    /// Reads an album's photos from `server` over Iroh, as this node's principal.
    ///
    /// # Errors
    ///
    /// Returns an error if the server refuses or the read times out.
    pub async fn read_remote_photos(
        &self,
        server: &Self,
        album: &AlbumId,
    ) -> Result<Vec<myko_photos_core::Photo>, String> {
        let client = self
            .node
            .replicator()
            .application_client(server.node.address());
        let scope_id = album_scope(album);
        tokio::time::timeout(SETTLE, async {
            let subscription = client
                .follow_query(
                    None,
                    scope_id.clone(),
                    &AlbumPhotos {
                        origin: None,
                        scope_id,
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            Ok(subscription.current().value.clone().unwrap_or_default())
        })
        .await
        .map_err(|_| "remote photo read timed out".to_owned())?
    }

    /// Photos on this node whose caption matches `text`, best match first.
    ///
    /// # Errors
    ///
    /// Returns an error if the search cannot be opened or times out.
    pub async fn search_captions(&self, text: &str) -> Result<Vec<PhotoId>, String> {
        let client = self
            .node
            .application_client(self.node_id())
            .map_err(|error| error.to_string())?;
        let report = SearchPhoto {
            query: text.to_owned(),
            limit: myko::search::default_search_limit(),
        };
        tokio::time::timeout(SETTLE, async {
            let subscription = client
                .follow_report(&report)
                .await
                .map_err(|error| error.to_string())?;
            Ok(subscription
                .current()
                .value
                .clone()
                .map(|result| result.ids)
                .unwrap_or_default())
        })
        .await
        .map_err(|_| "caption search timed out".to_owned())?
    }

    /// Every photo on this node with the title of its album.
    ///
    /// # Errors
    ///
    /// Returns an error if the view cannot be opened or times out.
    pub async fn photos_with_album(&self) -> Result<Vec<PhotoWithAlbum>, String> {
        let client = self
            .node
            .application_client(self.node_id())
            .map_err(|error| error.to_string())?;
        tokio::time::timeout(SETTLE, async {
            let subscription = client
                .follow_view(&GetPhotosWithAlbum {})
                .await
                .map_err(|error| error.to_string())?;
            Ok(subscription.current().value.clone().unwrap_or_default())
        })
        .await
        .map_err(|_| "photo list timed out".to_owned())?
    }

    /// Replaces this node's serving policy with direct grants on albums.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's policy state is poisoned.
    pub fn serve_grants(&self, grants: Vec<ScopeGrant>) -> Result<(), String> {
        self.set_policy(Arc::new(ScopeGrantPolicy::new(grants)))
    }

    fn set_policy(&self, policy: Arc<dyn AccessPolicy>) -> Result<(), String> {
        self.node
            .set_access_policy(policy)
            .map_err(|error| error.to_string())
    }
}

/// What a grant lets the grantee do with one album.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Share {
    Watch,
    Change,
}

/// A direct grant for one album's subtree.
#[must_use]
pub fn album_grant(album: &AlbumId, grantee: PrincipalId, share: Share) -> ScopeGrant {
    let mut permissions = vec![
        FederationPermission::ReadState,
        FederationPermission::Subscribe,
        FederationPermission::ReadHistory,
    ];
    if share == Share::Change {
        permissions.push(FederationPermission::Write);
    }
    ScopeGrant {
        scope_id: album_scope(album),
        coverage: ScopeGrantCoverage::Subtree,
        grantee,
        permissions,
    }
}

/// The running cast, each with its own temp journal.
pub struct Mesh {
    // NOTE(ts): held so journals live as long as the nodes; dropped after shutdown.
    _dir: tempfile::TempDir,
    nodes: BTreeMap<Device, PhotoNode>,
}

impl Mesh {
    /// Starts the given devices, each serving the photos application with allow-all access.
    ///
    /// # Errors
    ///
    /// Returns an error if a temp directory or node cannot be opened.
    pub async fn start(devices: &[Device]) -> Result<Self, String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let mut nodes = BTreeMap::new();
        for &device in devices {
            let node =
                PhotoNode::open(device, &dir.path().join(device.name()), Network::Loopback).await?;
            nodes.insert(device, node);
        }
        Ok(Self { _dir: dir, nodes })
    }

    /// The whole cast.
    ///
    /// # Errors
    ///
    /// Returns an error if any node cannot be opened.
    pub async fn cast() -> Result<Self, String> {
        Self::start(&Device::ALL).await
    }

    /// # Errors
    ///
    /// Returns an error if the device was not started.
    pub fn get(&self, device: Device) -> Result<&PhotoNode, String> {
        self.nodes
            .get(&device)
            .ok_or_else(|| format!("{device:?} is not in this mesh"))
    }

    /// `follower` adds `source` as a peer and starts copying its history (per-peer replication).
    ///
    /// # Errors
    ///
    /// Returns an error if the peer cannot be added.
    pub async fn follow(&self, follower: Device, source: Device) -> Result<(), String> {
        let source = self.get(source)?.node.descriptor();
        self.get(follower)?.follow(source).await
    }

    /// Switches per-peer copying on or off without forgetting the peer.
    ///
    /// # Errors
    ///
    /// Returns an error if the peer is unknown or the command fails.
    pub async fn set_copying(
        &self,
        follower: Device,
        source: Device,
        copying: Copying,
    ) -> Result<(), String> {
        let source = self.get(source)?.node.address().id;
        self.get(follower)?.set_copying(source, copying).await
    }

    /// `follower` forgets `source`, ending replication from it.
    ///
    /// # Errors
    ///
    /// Returns an error if the peer cannot be removed.
    pub async fn unfollow(&self, follower: Device, source: Device) -> Result<(), String> {
        let source = self.get(source)?.node.address().id;
        self.get(follower)?.unfollow(source).await
    }

    /// Stops every node cleanly.
    ///
    /// # Errors
    ///
    /// Returns the first shutdown error.
    pub async fn shutdown(self) -> Result<(), String> {
        for (device, photo) in self.nodes {
            photo
                .node
                .shutdown()
                .await
                .map_err(|error| format!("shutdown {device:?}: {error}"))?;
        }
        Ok(())
    }
}

/// Polls `check` until it returns `Ok(true)` or [`SETTLE`] passes.
///
/// # Errors
///
/// Returns `description` on timeout, or the first error `check` reports.
pub async fn eventually(
    description: &str,
    mut check: impl FnMut() -> Result<bool, String>,
) -> Result<(), String> {
    tokio::time::timeout(SETTLE, async {
        loop {
            if check()? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .map_err(|_| description.to_owned())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_parses_both_names_and_rejects_others() {
        assert_eq!("lan".parse(), Ok(Network::Lan));
        assert_eq!(" Loopback ".parse(), Ok(Network::Loopback));
        assert!("wifi".parse::<Network>().is_err());
        assert_eq!(Network::Lan.to_string(), "lan");
    }

    struct Seen {
        text: String,
        descriptor: NativeNodeDescriptor,
    }

    async fn real_address() -> Result<Seen, String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let node = PhotoNode::open(Device::Laptop, dir.path(), Network::Loopback).await?;
        let seen = Seen {
            text: node.address()?,
            descriptor: node.node.descriptor(),
        };
        node.node
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
        Ok(seen)
    }

    #[tokio::test]
    async fn address_text_round_trips_a_real_descriptor() {
        let seen = real_address().await;
        assert!(seen.is_ok(), "{:?}", seen.as_ref().err());
        let Ok(Seen { text, descriptor }) = seen else {
            return;
        };
        assert!(text.starts_with(ADDRESS_PREFIX));
        assert!(
            text.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_:".contains(c)),
            "{text}"
        );
        // NOTE(ts): a paste through chat or notes may wrap the line; the parser must not care.
        let (head, tail) = text.split_at(text.len() / 2);
        assert_eq!(
            parse_address(&format!(" {head}\n {tail}\n")),
            Ok(descriptor)
        );
        assert!(parse_address("myko1:!!!").is_err());
        assert!(parse_address(&text.replacen(ADDRESS_PREFIX, "", 1)).is_err());
    }
}
