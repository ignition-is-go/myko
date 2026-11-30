//! In-process mesh of photo-library nodes for federation integration tests.
//!
//! Each node is a real `myko_node::NodeRuntime` with its own Redb journal and an Iroh
//! endpoint, opened with every entity, edge, command, view and work the binary
//! links. A node holds only what it watches: it links to places that may hold
//! things, watches walks from albums, and serves an album only to principals
//! it shared that album with. Every read is a view.

use std::{collections::BTreeMap, path::Path, sync::Arc, time::Duration};

use base64::Engine as _;
use myko::{
    ApplicationHost, MykoApplication, MykoItem as _,
    entities::node::{Node, NodeConnection, NodeKey},
    view::{TypedViewCellMap, ViewParams},
};
use myko_federation::{
    AccessPolicy, DenyAllAccessPolicy, MykoCommand, MykoCommandContract, NodeId, PrincipalId, Walk,
    entry::EntityRef,
};
use myko_node::{
    ConfigureLanDiscovery, EndpointId, Grant, LanPresence, Link, NativeNodeDescriptor,
    NearbyNodesView, NodeProfile, NodeRuntime, RemoveGrant, RenameNode, Unlink, Unwatch,
    WalkSyncStatus, Watch, WorkTally, endpoint_principal_id, node_key, peer_id,
};
pub use myko_node::{LanDiscoveryStatus, Share, WorkError, WorkPace};
pub use myko_photos_core as core;
use myko_photos_core::{
    AddPhoto, Album, AlbumId, CreateAlbum, MakeThumbnail, OriginalParts, OriginalsComplete, Photo,
    PhotoId, RecordThumbnail,
};
pub use myko_photos_core::{Capacity, Device};

const RETRY_INTERVAL: Duration = Duration::from_millis(20);
/// Upper bound for anything a test waits on across the mesh.
pub const SETTLE: Duration = Duration::from_secs(20);
/// The one resource a photo node offers for thumbnail work.
pub const THUMBNAIL_RESOURCE: &str = "cpu";

/// Where a node listens and how far away its peers may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Network {
    /// 127.0.0.1 only.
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

/// A node seen through LAN discovery, as it describes itself; nothing in it is checked until linked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NearbyNode {
    pub node: Node,
    pub descriptor: NativeNodeDescriptor,
}

fn album_ref(album: &AlbumId) -> EntityRef {
    EntityRef::new(Album::TYPE_NAME, album.as_ref())
}

/// Stand-in thumbnail bytes for a photo; tests never touch real images.
#[must_use]
pub fn sketch(photo: &Photo) -> Vec<u8> {
    format!(
        "thumbnail of {} at {}x{}",
        photo.id, photo.width, photo.height
    )
    .into_bytes()
}

/// One running photo node.
pub struct PhotoNode {
    pub device: Device,
    pub node: NodeRuntime,
}

impl PhotoNode {
    /// Opens (or reopens) a durable node whose identity, journal, links and watches live in `data_dir`.
    /// Its own `Node` says how much the device keeps, and `model` when the platform names the machine.
    ///
    /// It serves nothing until it shares something.
    ///
    /// # Errors
    ///
    /// Returns an error if the directory, journal, or endpoint cannot be opened.
    pub async fn open(
        device: Device,
        model: Option<String>,
        data_dir: &Path,
        network: Network,
    ) -> Result<Self, String> {
        let application = MykoApplication::linked();
        let profile = NodeProfile {
            keeping: device.keeping(),
            model,
        };
        let policy =
            |_: &_| -> Result<Arc<dyn AccessPolicy>, _> { Ok(Arc::new(DenyAllAccessPolicy)) };
        let node = match network {
            Network::Loopback => {
                NodeRuntime::open_loopback_application_with_policy(
                    data_dir,
                    RETRY_INTERVAL,
                    application,
                    profile,
                    policy,
                )
                .await
            }
            Network::Lan => {
                NodeRuntime::open_application_with_policy(
                    data_dir,
                    RETRY_INTERVAL,
                    application,
                    profile,
                    policy,
                )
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

    #[must_use]
    pub fn node_id(&self) -> NodeId {
        self.node.node().node_id()
    }

    /// The principal other nodes see this node as; shares name it.
    #[must_use]
    pub fn principal(&self) -> PrincipalId {
        endpoint_principal_id(self.node.address().id)
    }

    /// Runs a command on this node and returns its result once it is saved here.
    ///
    /// # Errors
    ///
    /// Returns the command error as text.
    pub fn run<C>(&self, command: C) -> Result<C::Output, String>
    where
        C: myko::CommandHandler + MykoCommand + MykoCommandContract<Output = C::Result>,
    {
        self.node
            .application()
            .exec_command(command)
            .map_err(|error| format!("{}: {error}", self.device))
    }

    /// Creates an album.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn create_album(&self, album: &AlbumId, title: &str) -> Result<(), String> {
        self.run(CreateAlbum {
            album: album.clone(),
            title: title.to_owned(),
        })
        .map(drop)
    }

    /// Adds a photo with its whole original to an album, in as many commands as the original needs.
    ///
    /// # Errors
    ///
    /// Returns the first command error.
    pub fn add_photo(
        &self,
        album: &AlbumId,
        photo: &PhotoId,
        size: (u32, u32),
        original: &[u8],
    ) -> Result<(), String> {
        let (add, rest) =
            AddPhoto::split(album.clone(), photo.clone(), String::new(), size, original);
        self.run(add)?;
        rest.into_iter()
            .try_for_each(|more| self.run(more).map(drop))
    }

    /// Remembers `place` as somewhere that may hold what this node watches. Copies nothing by itself.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn link(&self, place: NativeNodeDescriptor) -> Result<(), String> {
        self.run(Link {
            reference: place.into(),
        })
        .map(drop)
    }

    /// Forgets a linked place.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn unlink(&self, place: EndpointId) -> Result<(), String> {
        self.run(Unlink {
            peer_id: peer_id(place),
        })
    }

    /// Keeps a copy of an album and everything it contains, from every linked place.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn watch(&self, album: &AlbumId) -> Result<(), String> {
        self.run(Watch {
            walk: Walk::from::<Album>(album),
        })
        .map(drop)
    }

    /// Stops following an album. What was copied stays.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn unwatch(&self, album: &AlbumId) -> Result<(), String> {
        self.run(Unwatch {
            walk: Walk::from::<Album>(album),
        })
    }

    /// Lets `with` follow `album` from every node that holds it, this one included. The grant
    /// is saved in the album and names this node too, so whoever copies the album serves both.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn share(&self, album: &AlbumId, with: PrincipalId, share: Share) -> Result<(), String> {
        self.run(Grant {
            start: album_ref(album),
            granter: self.principal(),
            grantee: with,
            share,
        })
        .map(drop)
    }

    /// Takes back a share, here at once and on each other holder when it hears. What `with`
    /// already copied stays with it.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn unshare(&self, album: &AlbumId, with: PrincipalId) -> Result<(), String> {
        self.run(RemoveGrant {
            start: album_ref(album),
            grantee: with,
        })
    }

    /// Opens a view on what this node holds. Rows change as copies arrive.
    ///
    /// # Errors
    ///
    /// Returns an error if the view cannot be built.
    pub fn view<V: ViewParams>(&self, view: &V) -> Result<TypedViewCellMap<V::Item>, String> {
        self.node.application().watch_view(view)
    }

    /// The rows a view has right now.
    ///
    /// # Errors
    ///
    /// Returns an error if the view cannot be built.
    pub fn rows<V: ViewParams>(&self, view: &V) -> Result<Vec<Arc<V::Item>>, String> {
        Ok(self
            .view(view)?
            .snapshot()
            .into_iter()
            .map(|(_, row)| row)
            .collect())
    }

    /// A photo's original as this node holds it, or `None` while the photo or any chunk is missing.
    ///
    /// # Errors
    ///
    /// Returns an error if a view cannot be built.
    pub fn original(&self, photo: &PhotoId) -> Result<Option<Vec<u8>>, String> {
        self.originals().get(photo)
    }

    /// A reader of originals that outlives this borrow, for work that needs a photo's bytes.
    #[must_use]
    pub fn originals(&self) -> Originals {
        Originals(self.node.application().clone())
    }

    /// Offers this node for the thumbnails of what `album` holds, at `cost`. Lower costs go first.
    ///
    /// The offer is saved with the album, so it reaches every node that watches it.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn offer_thumbnails(&self, album: &AlbumId, cost: u32) -> Result<(), String> {
        self.node
            .offer::<MakeThumbnail>(album, THUMBNAIL_RESOURCE, cost)
            .map(drop)
            .map_err(|error| error.to_string())
    }

    /// Starts making thumbnails this node offered for, when its turn in each photo's line comes.
    ///
    /// This lasts until the node shuts down; call it again after every open.
    ///
    /// # Errors
    ///
    /// Returns an error when the work list cannot be watched or this node already makes thumbnails.
    pub fn make_thumbnails(
        &self,
        pace: WorkPace,
        make: impl Fn(&Photo) -> Result<Vec<u8>, WorkError> + Send + Sync + 'static,
    ) -> Result<(), String> {
        self.node
            .perform_at::<MakeThumbnail, _>(pace, move |photo, _| {
                Ok(RecordThumbnail {
                    bytes: make(&photo)?,
                    photo: photo.id.clone(),
                })
            })
            .map_err(|error| error.to_string())
    }

    /// How this node's thumbnail attempts ended so far.
    ///
    /// # Errors
    ///
    /// Returns an error if the work runner state is poisoned.
    pub fn thumbnail_tally(&self) -> Result<WorkTally, String> {
        Ok(self
            .node
            .work_tally::<MakeThumbnail>()
            .map_err(|error| error.to_string())?
            .unwrap_or_default())
    }

    /// Progress of every album this node follows on every linked place.
    ///
    /// # Errors
    ///
    /// Returns an error if the follower state is poisoned.
    pub fn follows(&self) -> Result<Vec<WalkSyncStatus>, String> {
        self.node.walk_statuses().map_err(|error| error.to_string())
    }

    /// Names this node. Every node that links it shows the new name.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn rename(&self, name: String) -> Result<(), String> {
        self.run(RenameNode { name }).map(drop)
    }

    /// Advertises this node's own `Node` on the LAN and starts browsing for others.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn enable_discovery(&self) -> Result<(), String> {
        self.run(ConfigureLanDiscovery {
            presence: LanPresence::Advertised,
        })
        .map(drop)
    }

    /// The key other nodes know this node by.
    #[must_use]
    pub fn key(&self) -> NodeKey {
        self.node.node_key()
    }

    /// The `Node` this node holds for `endpoint`: its own, or a copy from a node it links.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn node_record(&self, endpoint: EndpointId) -> Result<Option<Arc<Node>>, String> {
        Ok(self
            .node
            .node()
            .entities::<Node>()
            .map_err(|error| error.to_string())?
            .get_value(&Arc::<str>::from(node_key(endpoint).as_ref())))
    }

    /// Whether a linked node answers right now.
    ///
    /// # Errors
    ///
    /// Returns an error if the follower state is poisoned.
    pub fn connection(&self, endpoint: EndpointId) -> Result<NodeConnection, String> {
        self.node
            .node_connection(&node_key(endpoint))
            .map_err(|error| error.to_string())
    }

    /// What LAN discovery on this node is doing, including why it is not running.
    ///
    /// # Errors
    ///
    /// Returns an error if the discovery runtime is not installed.
    pub fn discovery_status(&self) -> Result<LanDiscoveryStatus, String> {
        self.node
            .lan_discovery_status()
            .map_err(|error| error.to_string())
    }

    /// Nodes currently advertising on the LAN, this one excluded, sorted by name.
    ///
    /// # Errors
    ///
    /// Returns an error if the discovery view cannot be opened.
    pub fn nearby(&self) -> Result<Vec<NearbyNode>, String> {
        let source_node = self.node_id();
        let own = self.node.address().id;
        let mut nearby: Vec<NearbyNode> = self
            .rows(&NearbyNodesView { source_node })?
            .into_iter()
            .map(|row| NearbyNode {
                node: row.node.node.clone(),
                descriptor: row.node.descriptor.clone(),
            })
            .filter(|node| node.descriptor.endpoint.id != own)
            .collect();
        nearby.sort_by(|a, b| {
            (&a.node.name, &a.node.hardware.hostname)
                .cmp(&(&b.node.name, &b.node.hardware.hostname))
        });
        Ok(nearby)
    }

    /// Stops this node. Its directory keeps everything for the next open.
    ///
    /// # Errors
    ///
    /// Returns the shutdown error.
    pub async fn close(self) -> Result<(), String> {
        let device = self.device;
        self.node
            .shutdown()
            .await
            .map_err(|error| format!("shutdown {device}: {error}"))
    }
}

/// Reads originals from one node's views. Cheap to clone, and `'static`, so a
/// thumbnail maker can carry it: the work runner hands over only the photo.
#[derive(Clone)]
pub struct Originals(ApplicationHost);

impl Originals {
    /// A photo's original, or `None` while the photo or any chunk is missing.
    ///
    /// # Errors
    ///
    /// Returns an error if a view cannot be built.
    pub fn get(&self, photo: &PhotoId) -> Result<Option<Vec<u8>>, String> {
        let Some(status) = self
            .0
            .watch_view(&OriginalsComplete {})?
            .get_value(&Arc::from(photo.as_ref()))
        else {
            return Ok(None);
        };
        let mut parts: Vec<_> = self
            .0
            .watch_view(&OriginalParts {
                photo: photo.clone(),
            })?
            .snapshot()
            .into_iter()
            .map(|(_, part)| part)
            .collect();
        if usize::try_from(status.total).ok() != Some(parts.len()) {
            return Ok(None);
        }
        parts.sort_by_key(|part| part.index);
        Ok(Some(
            parts
                .iter()
                .flat_map(|part| part.bytes.iter().copied())
                .collect(),
        ))
    }
}

/// The running cast on loopback, each node with its own journal under one temp directory.
pub struct Mesh {
    nodes: BTreeMap<Device, PhotoNode>,
    // NOTE(ts): declared after the nodes so journals outlive them.
    dir: tempfile::TempDir,
}

impl Mesh {
    /// Starts the given devices. None of them links, watches or shares anything yet.
    ///
    /// # Errors
    ///
    /// Returns an error if a temp directory or node cannot be opened.
    pub async fn start(devices: &[Device]) -> Result<Self, String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let mut mesh = Self {
            nodes: BTreeMap::new(),
            dir,
        };
        for &device in devices {
            mesh.open(device).await?;
        }
        Ok(mesh)
    }

    /// Opens `device` from its directory: fresh the first time, as it was left after [`Self::stop`].
    ///
    /// # Errors
    ///
    /// Returns an error if the device is already running or cannot be opened.
    pub async fn open(&mut self, device: Device) -> Result<&PhotoNode, String> {
        if self.nodes.contains_key(&device) {
            return Err(format!("{device} is already running"));
        }
        let node = PhotoNode::open(
            device,
            None,
            &self.dir.path().join(device.name()),
            Network::Loopback,
        )
        .await?;
        Ok(self.nodes.entry(device).or_insert(node))
    }

    /// Shuts `device` down, keeping its directory for [`Self::open`].
    ///
    /// # Errors
    ///
    /// Returns an error if the device is not running or does not shut down cleanly.
    pub async fn stop(&mut self, device: Device) -> Result<(), String> {
        self.nodes
            .remove(&device)
            .ok_or_else(|| format!("{device} is not running"))?
            .close()
            .await
    }

    /// # Errors
    ///
    /// Returns an error if the device is not running.
    pub fn get(&self, device: Device) -> Result<&PhotoNode, String> {
        self.nodes
            .get(&device)
            .ok_or_else(|| format!("{device} is not running"))
    }

    /// `from` links to `to`.
    ///
    /// # Errors
    ///
    /// Returns an error if either device is not running or the link is refused.
    pub fn link(&self, from: Device, to: Device) -> Result<(), String> {
        self.get(from)?.link(self.get(to)?.node.descriptor())
    }

    /// `owner` lets `with` follow `album` from every node that holds it.
    ///
    /// # Errors
    ///
    /// Returns an error if either device is not running or the share fails.
    pub fn share(
        &self,
        owner: Device,
        album: &AlbumId,
        with: Device,
        share: Share,
    ) -> Result<(), String> {
        self.get(owner)?
            .share(album, self.get(with)?.principal(), share)
    }

    /// `owner` takes back what it shared of `album` with `with`.
    ///
    /// # Errors
    ///
    /// Returns an error if either device is not running or the command fails.
    pub fn unshare(&self, owner: Device, album: &AlbumId, with: Device) -> Result<(), String> {
        self.get(owner)?.unshare(album, self.get(with)?.principal())
    }

    /// `owner` shares `album` to change with each other device in `circle`, once. Every device
    /// links every other and watches the album, so whatever any of them writes into it reaches
    /// all of them: a node receives only from places it linked, and only what it watches.
    ///
    /// # Errors
    ///
    /// Returns the first device or command error.
    pub fn gather(&self, owner: Device, album: &AlbumId, circle: &[Device]) -> Result<(), String> {
        for &other in circle.iter().filter(|&&other| other != owner) {
            self.share(owner, album, other, Share::Change)?;
        }
        for &device in circle {
            for &other in circle.iter().filter(|&&other| other != device) {
                self.link(device, other)?;
            }
            self.get(device)?.watch(album)?;
        }
        Ok(())
    }

    /// Waits until `holds` is true on every device in `devices`.
    ///
    /// # Errors
    ///
    /// Returns `description` on timeout, or the first error `holds` reports.
    pub async fn on_all(
        &self,
        devices: &[Device],
        description: &str,
        holds: impl Fn(&PhotoNode) -> Result<bool, String> + Send + Sync,
    ) -> Result<(), String> {
        eventually(description, || {
            devices
                .iter()
                .try_fold(true, |all, &device| Ok(all && holds(self.get(device)?)?))
        })
        .await
    }

    /// Stops every node cleanly.
    ///
    /// # Errors
    ///
    /// Returns the first shutdown error.
    pub async fn shutdown(self) -> Result<(), String> {
        for (_, node) in self.nodes {
            node.close().await?;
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
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .map_err(|_| format!("timed out waiting until {description}"))?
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
        let node = PhotoNode::open(Device::Laptop, None, dir.path(), Network::Loopback).await?;
        let seen = Seen {
            text: node.address()?,
            descriptor: node.node.descriptor(),
        };
        node.close().await?;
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
