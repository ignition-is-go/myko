//! One durable photo node on disk, and every operation a person or script can ask of it.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};

use myko::{
    entities::node::{KeepingRole, NodeConnection},
    view::TypedViewCellMap,
};
use myko_node::{EndpointId, NativeNodeDescriptor, node_key};
use myko_photos_core::{
    AddPhoto, AlbumId, AlbumListing, AlbumPhoto, Albums, Device, Favorite, OriginalStatus,
    OriginalsComplete, PhotoId, PhotosInAlbum, PlaceInAlbum, SetCaption, SetFavorite,
    ThumbnailBytes, Thumbnails,
};
use myko_photos_harness::{
    LanDiscoveryStatus, Me, Network, PermissionRole, PhotoNode, PrincipalId, SlipStanding,
    WorkError, WorkPace,
};
use sha2::{Digest as _, Sha256};

use crate::{
    command::{Command, Count, PeerName, PhotoSource},
    images,
    views::{LinkRow, Links, WatchedAlbum, WatchedAlbums},
};

const WAIT_LIMIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);
const PHOTO_ID_LEN: usize = 12;
/// How long `whoami` waits in Lan mode for the endpoint to learn its relay before printing anyway.
const ADDRESS_SETTLE: Duration = Duration::from_secs(5);

/// Whether a device takes part in thumbnail work, and at what cost. Lower costs go first,
/// so a desktop with a GPU or a fan is asked before a phone on a battery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thumbnailing {
    Offers {
        cost: u32,
    },
    /// The screen stand-in saves nothing, thumbnails included.
    Declines,
}

impl Thumbnailing {
    #[must_use]
    pub const fn of(device: Device) -> Self {
        match device {
            Device::GpuBox => Self::Offers { cost: 1 },
            Device::HomeBox => Self::Offers { cost: 2 },
            Device::Laptop => Self::Offers { cost: 4 },
            Device::Phone => Self::Offers { cost: 16 },
            Device::Tv => Self::Declines,
        }
    }
}

/// The shared directory every node on one machine uses to find the others by device name.
#[derive(Debug, Clone)]
pub struct MeshDir(PathBuf);

impl MeshDir {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    #[must_use]
    pub fn node_dir(&self, device: Device) -> PathBuf {
        self.0.join(device.name())
    }

    #[must_use]
    pub fn peer_file(&self, device: Device) -> PathBuf {
        self.0.join(format!("{}.peer", device.name()))
    }

    /// The descriptor `device` last published, if it has ever started here.
    ///
    /// # Errors
    ///
    /// Returns an error if the file exists but cannot be read or parsed.
    pub fn descriptor(&self, device: Device) -> Result<Option<NativeNodeDescriptor>, String> {
        let path = self.peer_file(device);
        if !path.exists() {
            return Ok(None);
        }
        let text =
            fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Devices other than `except` that have published a descriptor.
    #[must_use]
    pub fn published(&self, except: Device) -> Vec<Device> {
        Device::ALL
            .into_iter()
            .filter(|&device| device != except && self.peer_file(device).exists())
            .collect()
    }

    fn publish(&self, device: Device, descriptor: &NativeNodeDescriptor) -> Result<(), String> {
        let text = serde_json::to_string_pretty(descriptor).map_err(|error| error.to_string())?;
        // NOTE(ts): write then rename so a peer reading mid-write never parses half a file.
        let tmp = self.0.join(format!(".{}.peer.tmp", device.name()));
        fs::write(&tmp, text).map_err(|error| error.to_string())?;
        fs::rename(&tmp, self.peer_file(device)).map_err(|error| error.to_string())
    }
}

/// Whether this node keeps a copy of an album from its linked places.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Watching {
    Watched,
    NotWatched,
}

impl std::fmt::Display for Watching {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Watched => "watching",
            Self::NotWatched => "not-watching",
        })
    }
}

/// Whether a linked place answers right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reach {
    Connected,
    Away,
}

impl std::fmt::Display for Reach {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Connected => "connected",
            Self::Away => "away",
        })
    }
}

/// Everything the screen shows, read from the node's views.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// The principal this node acts for, once it acts for one.
    pub me: Option<Me>,
    /// Every node of that principal, this one included.
    pub nodes: Vec<OwnNodeRow>,
    /// Albums this node lists: those its principal owns, kept here or not, and those it
    /// keeps from other principals.
    pub albums: Vec<AlbumRow>,
    /// Albums other principals gave this node's principal, held or not.
    pub offered: Vec<OfferedRow>,
    pub peers: Vec<PeerRow>,
}

/// One node of the principal this node acts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnNodeRow {
    /// The name the node gave itself, or its short id until its record arrives.
    pub name: String,
    pub short: String,
    pub which: WhichNode,
    pub standing: SlipStanding,
}

/// Whether a listed node is the one showing the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhichNode {
    This,
    Another,
}

/// Whom a linked node acts for, as far as this node was told.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActsFor {
    /// The node has not said, or acts for nobody.
    Unknown,
    /// The same principal as this node: nothing needs sharing with it.
    Me,
    /// Another principal, by name.
    Other {
        principal: PrincipalId,
        name: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumRow {
    pub id: AlbumId,
    pub title: String,
    pub watch: Watching,
    pub photos: Vec<PhotoRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhotoRow {
    pub id: PhotoId,
    pub caption: String,
    pub favorite: Favorite,
    pub width: u32,
    pub height: u32,
    pub thumbnail: Option<Vec<u8>>,
    pub chunks_held: u32,
    pub chunks_total: u32,
}

impl PhotoRow {
    #[must_use]
    pub const fn complete(&self) -> bool {
        self.chunks_held == self.chunks_total
    }
}

/// An album another principal gave the principal this node acts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfferedRow {
    pub album: AlbumId,
    /// What the giver called the album when it shared it.
    pub title: String,
    /// What the principal that shared it is called.
    pub from: String,
    pub watch: Watching,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRow {
    /// The name the node gave itself when it is one of this principal's, else whom it acts
    /// for, else its short id.
    pub name: String,
    /// The machine it runs on and how much it keeps, for a node of this principal.
    pub hostname: Option<String>,
    pub model: Option<String>,
    pub keeping: Option<KeepingRole>,
    /// The short endpoint id, which `unlink`, `vouch` and `share` also take.
    pub short: String,
    /// The device whose `.peer` file in the mesh dir names this node, if one does.
    pub device: Option<Device>,
    pub reach: Reach,
    pub acts_for: ActsFor,
}

impl Snapshot {
    fn photos(&self) -> BTreeMap<&PhotoId, &PhotoRow> {
        self.albums
            .iter()
            .flat_map(|album| &album.photos)
            .map(|photo| (&photo.id, photo))
            .collect()
    }

    /// Photos count once however many albums they are in.
    #[must_use]
    pub fn count(&self, what: Count) -> usize {
        let photos = self.photos().into_values();
        match what {
            Count::Albums => self.albums.len(),
            Count::Photos => photos.count(),
            Count::Complete => photos.filter(|row| row.complete()).count(),
            Count::Thumbs => photos.filter(|row| row.thumbnail.is_some()).count(),
            Count::Offered => self.offered.len(),
            Count::Nodes => self
                .nodes
                .iter()
                .filter(|node| node.standing == SlipStanding::Held)
                .count(),
        }
    }

    /// The albums a person can pick from: those held, then those offered and not held yet.
    #[must_use]
    pub fn not_held_offers(&self) -> Vec<&OfferedRow> {
        let held: BTreeSet<&AlbumId> = self.albums.iter().map(|row| &row.id).collect();
        self.offered
            .iter()
            .filter(|offer| !held.contains(&offer.album))
            .collect()
    }
}

/// What a command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Line(String),
    Quit,
}

/// The views the screen reads, opened once.
struct Screen {
    albums: TypedViewCellMap<AlbumListing>,
    photos: Mutex<BTreeMap<AlbumId, TypedViewCellMap<AlbumPhoto>>>,
    originals: TypedViewCellMap<OriginalStatus>,
    thumbnails: TypedViewCellMap<ThumbnailBytes>,
    links: TypedViewCellMap<LinkRow>,
    watched: TypedViewCellMap<WatchedAlbum>,
}

fn rows<T>(view: &TypedViewCellMap<T>) -> Vec<Arc<T>>
where
    T: Clone + std::fmt::Debug + PartialEq + Send + Sync + 'static,
{
    view.snapshot().into_iter().map(|(_, row)| row).collect()
}

pub struct App {
    pub device: Device,
    pub network: Network,
    mesh: MeshDir,
    photos_dir: PathBuf,
    node: PhotoNode,
    current_album: Option<AlbumId>,
    screen: Screen,
    /// The principal whose adoption of what this node made with no owner has run.
    adopted_for: Mutex<Option<PrincipalId>>,
}

impl App {
    /// Opens the device's node under the mesh dir, names it `label`, publishes its descriptor,
    /// starts its thumbnail work, and re-points remembered links. `model` is what the platform
    /// calls the machine, when it says.
    ///
    /// # Errors
    ///
    /// Returns an error if the node cannot be opened or its descriptor cannot be written.
    pub async fn open(
        device: Device,
        model: Option<String>,
        mesh: MeshDir,
        photos_dir: PathBuf,
        network: Network,
        label: String,
    ) -> Result<Self, String> {
        fs::create_dir_all(&mesh.0).map_err(|error| error.to_string())?;
        // NOTE(ts): the screen role is not built. The TV stands in for it by
        // starting empty every time and deleting its copy when it quits.
        if device == Device::Tv {
            Self::forget_copy(&mesh)?;
        }
        let node = PhotoNode::open(device, model, &mesh.node_dir(device), network).await?;
        mesh.publish(device, &node.node.descriptor())?;
        node.rename(label)?;
        if network == Network::Lan {
            node.enable_discovery()?;
        }
        if let Thumbnailing::Offers { .. } = Thumbnailing::of(device) {
            // NOTE(ts): the work runner hands over only the photo, so the original's bytes come
            // from this node's own views; a node missing a chunk leaves the photo to the next in line.
            let originals = node.originals();
            node.make_thumbnails(WorkPace::default(), move |photo| {
                let original = originals
                    .get(&photo.id)
                    .map_err(WorkError::new)?
                    .ok_or_else(|| WorkError::new("the original is not all here yet"))?;
                images::make_thumbnail(&original).map_err(WorkError::new)
            })?;
        }
        let screen = Screen {
            albums: node.view(&Albums {})?,
            photos: Mutex::default(),
            originals: node.view(&OriginalsComplete {})?,
            thumbnails: node.view(&Thumbnails {})?,
            links: node.view(&Links {})?,
            watched: node.view(&WatchedAlbums {})?,
        };
        let app = Self {
            device,
            network,
            mesh,
            photos_dir,
            node,
            current_album: None,
            screen,
            adopted_for: Mutex::default(),
        };
        app.adopt_once()?;
        app.refresh_peer_addresses()?;
        Ok(app)
    }

    /// Stops the node cleanly so the journal is closed before the process exits.
    ///
    /// # Errors
    ///
    /// Returns the node's shutdown error.
    pub async fn shutdown(self) -> Result<(), String> {
        let (device, mesh) = (self.device, self.mesh);
        self.node.close().await?;
        if device == Device::Tv {
            Self::forget_copy(&mesh)?;
        }
        Ok(())
    }

    fn refuse_saves_on_screen(&self, command: &Command) -> Result<(), String> {
        let saves = matches!(
            command,
            Command::NewAlbum { .. }
                | Command::Add(_)
                | Command::Caption { .. }
                | Command::Favorite { .. }
                | Command::Share { .. }
                | Command::Unshare { .. }
        );
        if self.device.keeping() == KeepingRole::Screen && saves {
            return Err(
                "the tv only shows albums it watches; it saves and shares nothing".to_owned(),
            );
        }
        Ok(())
    }

    fn forget_copy(mesh: &MeshDir) -> Result<(), String> {
        match fs::remove_dir_all(mesh.node_dir(Device::Tv)) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.to_string()),
        }
    }

    /// Writes this node's address line beside its data and says where it went.
    #[must_use]
    pub fn save_address(&self, address: &str) -> String {
        let path = self.mesh.0.join(format!("{}.address", self.device));
        match fs::write(&path, format!("{address}\n")) {
            Ok(()) => format!("address saved to {}", path.display()),
            Err(error) => format!(
                "error: could not save address to {}: {error}",
                path.display()
            ),
        }
    }

    /// Other devices that have published a `.peer` file in this mesh dir.
    #[must_use]
    pub fn published_peers(&self) -> Vec<Device> {
        self.mesh.published(self.device)
    }

    #[must_use]
    pub const fn current_album(&self) -> Option<&AlbumId> {
        self.current_album.as_ref()
    }

    /// Gives the principal this node acts for what the node made before it acted for anyone,
    /// once per principal: after `me new`, and after another node vouched for this one.
    fn adopt_once(&self) -> Result<Option<Me>, String> {
        let me = self.node.me()?;
        let principal = me.as_ref().map(|me| me.principal.clone());
        let mut adopted = self
            .adopted_for
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if *adopted != principal {
            self.node.adopt()?;
            *adopted = principal;
        }
        drop(adopted);
        Ok(me)
    }

    /// Every node of the principal this node acts for, as the screen lists them.
    fn own_nodes(&self) -> Result<Vec<OwnNodeRow>, String> {
        let own = self.node.key();
        Ok(self
            .node
            .own_nodes()?
            .into_iter()
            .map(|node| {
                let short = node.key.as_ref().parse::<EndpointId>().map_or_else(
                    |_| node.key.to_string(),
                    |endpoint| endpoint.fmt_short().to_string(),
                );
                OwnNodeRow {
                    name: node.name.unwrap_or_else(|| short.clone()),
                    short,
                    which: if node.key == own {
                        WhichNode::This
                    } else {
                        WhichNode::Another
                    },
                    standing: node.standing,
                }
            })
            .collect())
    }

    fn acts_for(&self, me: Option<&Me>, endpoint: EndpointId) -> Result<ActsFor, String> {
        Ok(match (self.node.acts_for(endpoint)?, me) {
            (None, _) => ActsFor::Unknown,
            (Some((principal, _)), Some(me)) if principal == me.principal => ActsFor::Me,
            (Some((principal, name)), _) => ActsFor::Other { principal, name },
        })
    }

    /// A loopback endpoint binds a fresh port each start, so a linked peer's stored address goes
    /// stale when that peer restarts. Linking it again from its current `.peer` file fixes that.
    ///
    /// # Errors
    ///
    /// Returns an error if a `.peer` file cannot be read or a link cannot be saved.
    pub fn refresh_peer_addresses(&self) -> Result<(), String> {
        let links = rows(&self.screen.links);
        for device in self.mesh.published(self.device) {
            let Some(descriptor) = self.mesh.descriptor(device)? else {
                continue;
            };
            let id = descriptor.endpoint.id.to_string();
            let current = serde_json::to_string(&descriptor.endpoint).unwrap_or_default();
            if links
                .iter()
                .any(|link| link.endpoint_id == id && link.endpoint != current)
            {
                self.node.link(descriptor)?;
            }
        }
        Ok(())
    }

    fn linked(&self) -> Vec<EndpointId> {
        rows(&self.screen.links)
            .iter()
            .filter_map(|link| link.endpoint_id.parse().ok())
            .collect()
    }

    /// The name a linked node gave itself, which only a node of the same principal is told.
    /// Another principal's node goes by whom it acts for, and a node that has said nothing
    /// by its short id.
    fn peer_name(&self, endpoint: EndpointId) -> String {
        if let Ok(Some(node)) = self.node.node_record(endpoint) {
            return node.name.clone();
        }
        match self.node.acts_for(endpoint) {
            Ok(Some((_, name))) if !name.is_empty() => format!("{name}'s node"),
            Ok(_) | Err(_) => endpoint.fmt_short().to_string(),
        }
    }

    fn album_photos(&self, album: &AlbumId) -> Result<Vec<Arc<AlbumPhoto>>, String> {
        let mut open = self
            .screen
            .photos
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !open.contains_key(album) {
            let view = self.node.view(&PhotosInAlbum {
                album: album.clone(),
            })?;
            open.insert(album.clone(), view);
        }
        Ok(open.get(album).map(rows).unwrap_or_default())
    }

    /// Reads albums, photos, thumbnails, held chunks, offers and peers from this node's views.
    ///
    /// # Errors
    ///
    /// Returns an error if a view cannot be opened.
    pub fn snapshot(&self) -> Result<Snapshot, String> {
        let watched: BTreeSet<Arc<str>> = rows(&self.screen.watched)
            .iter()
            .map(|row| Arc::clone(&row.id))
            .collect();
        let watch = |album: &str| {
            if watched.contains(album) {
                Watching::Watched
            } else {
                Watching::NotWatched
            }
        };
        let mut albums = Vec::new();
        for listing in rows(&self.screen.albums) {
            let id = AlbumId::from(Arc::clone(&listing.id));
            let mut photos: Vec<PhotoRow> = self
                .album_photos(&id)?
                .iter()
                .map(|photo| {
                    let status = self.screen.originals.get_value(&photo.id);
                    PhotoRow {
                        id: PhotoId::from(Arc::clone(&photo.id)),
                        caption: photo.caption.clone(),
                        favorite: photo.favorite,
                        width: photo.width,
                        height: photo.height,
                        thumbnail: self
                            .screen
                            .thumbnails
                            .get_value(&photo.id)
                            .map(|thumbnail| thumbnail.bytes.clone()),
                        chunks_held: status.as_ref().map_or(0, |status| status.held),
                        chunks_total: status.as_ref().map_or(0, |status| status.total),
                    }
                })
                .collect();
            photos.sort_by(|a, b| a.caption.cmp(&b.caption).then(a.id.cmp(&b.id)));
            albums.push(AlbumRow {
                watch: watch(&listing.id),
                id,
                title: listing.title.clone(),
                photos,
            });
        }
        albums.sort_by(|a, b| a.title.cmp(&b.title).then(a.id.cmp(&b.id)));

        let me = self.adopt_once()?;
        let linked = self.linked();
        let offered: Vec<OfferedRow> = self
            .node
            .given()?
            .into_iter()
            .map(|given| OfferedRow {
                watch: watch(given.album.as_ref()),
                album: given.album,
                title: given.title,
                from: given.from_name,
            })
            .collect();
        let nodes = self.own_nodes()?;

        let published: BTreeMap<EndpointId, Device> = self
            .mesh
            .published(self.device)
            .into_iter()
            .filter_map(|device| {
                let descriptor = self.mesh.descriptor(device).ok().flatten()?;
                Some((descriptor.endpoint.id, device))
            })
            .collect();
        let mut peers = Vec::new();
        for endpoint in linked {
            let record = self.node.node_record(endpoint)?;
            peers.push(PeerRow {
                name: self.peer_name(endpoint),
                hostname: record
                    .as_ref()
                    .and_then(|node| node.hardware.hostname.clone()),
                model: record.as_ref().and_then(|node| node.hardware.model.clone()),
                keeping: record.as_ref().map(|node| node.keeping),
                short: endpoint.fmt_short().to_string(),
                device: published.get(&endpoint).copied(),
                reach: match self.node.connection(endpoint)? {
                    NodeConnection::Connected => Reach::Connected,
                    NodeConnection::Absent => Reach::Away,
                },
                acts_for: self.acts_for(me.as_ref(), endpoint)?,
            });
        }
        peers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Snapshot {
            me,
            nodes,
            albums,
            offered,
            peers,
        })
    }

    /// Runs one command and describes the result on one line.
    ///
    /// # Errors
    ///
    /// Returns the reason the command failed, on one line.
    pub async fn run(&mut self, command: Command) -> Result<Reply, String> {
        self.refuse_saves_on_screen(&command)?;
        let line = match command {
            Command::NewAlbum { title } => {
                let album = AlbumId::from(uuid::Uuid::new_v4().simple().to_string());
                self.node.create_album(&album, &title)?;
                // NOTE(ts): the owner watches its own album too, so what a peer it shares with
                // changes comes back from that peer.
                self.watch(&album)?;
                self.current_album = Some(album.clone());
                format!("album {album} {title:?}")
            }
            Command::UseAlbum(album) => {
                if self
                    .screen
                    .albums
                    .get_value(&Arc::from(album.as_ref()))
                    .is_none()
                {
                    return Err(format!("no album {album} on this node"));
                }
                self.current_album = Some(album.clone());
                format!("using album {album}")
            }
            Command::Add(source) => self.add(source)?,
            Command::Caption { photo, text } => {
                self.node.run(SetCaption {
                    photo: photo.clone(),
                    caption: text.clone(),
                })?;
                format!("caption {photo} {text:?}")
            }
            Command::Favorite { photo, favorite } => {
                self.node.run(SetFavorite {
                    photo: photo.clone(),
                    favorite,
                })?;
                format!("favorite {photo} {favorite:?}")
            }
            Command::Link(peer) => self.link(&peer)?,
            Command::Unlink(peer) => self.unlink(&peer)?,
            Command::Watch(album) => {
                self.watch(&album)?;
                format!("watching {album}")
            }
            Command::Unwatch(album) => {
                self.node.unwatch(&album)?;
                format!("unwatched {album}")
            }
            Command::Share { album, peer, role } => self.share(&album, &peer, role).await?,
            Command::Unshare { album, peer } => self.unshare(&album, &peer).await?,
            Command::MeNew { name } => {
                self.node.start_principal(&name)?;
                self.adopt_once()?;
                format!("this node acts for {name}")
            }
            Command::MeJoin(through) => self.join(through.as_ref())?,
            Command::Vouch(peer) => self.vouch(&peer)?,
            Command::Unvouch(peer) => {
                let endpoint = self.endpoint(&peer)?;
                self.node.remove_node(&node_key(endpoint))?;
                format!("{} no longer acts for you", self.peer_name(endpoint))
            }
            Command::Who => describe_who(&self.snapshot()?),
            Command::Whoami => self.address().await?,
            Command::Nearby => self.describe_nearby()?,
            Command::Ls => describe(&self.snapshot()?),
            Command::Offered => describe_offered(&self.snapshot()?),
            Command::Peers => {
                let peers = self.snapshot()?.peers;
                if peers.is_empty() {
                    "no peers".to_owned()
                } else {
                    peers
                        .iter()
                        .map(|peer| format!("{} {} {}", peer.name, peer.short, peer.reach))
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            }
            Command::Wait { what, at_least } => self.wait(what, at_least).await?,
            Command::Quit => return Ok(Reply::Quit),
        };
        Ok(Reply::Line(line))
    }

    fn unlink(&self, peer: &PeerName) -> Result<String, String> {
        let endpoint = self.endpoint(peer)?;
        let name = self.peer_name(endpoint);
        self.node.unlink(endpoint)?;
        Ok(format!("unlinked {name}"))
    }

    async fn unshare(&self, album: &AlbumId, peer: &PeerName) -> Result<String, String> {
        let (principal, name) = self.other_principal(peer).await?;
        self.node.unshare(album, principal)?;
        Ok(format!("unshared {album} with {name}"))
    }

    /// Asks to be vouched for, through `through` when one is named, which is linked first.
    fn join(&self, through: Option<&PeerName>) -> Result<String, String> {
        if let Some(me) = self.node.me()? {
            return Err(format!("this node already acts for {}", me.name));
        }
        if let Some(peer) = through
            && !self.linked().contains(&self.endpoint(peer)?)
        {
            self.link(peer)?;
        }
        self.node.ask_to_join()?;
        Ok("asked: run `vouch` for this node on a node that already acts for you".to_owned())
    }

    /// Says a linked node is another of this principal's nodes.
    fn vouch(&self, peer: &PeerName) -> Result<String, String> {
        let endpoint = self.endpoint(peer)?;
        // NOTE(ts): a node follows its principal's list only on places it linked, so the new
        // node's record comes back only once it is one of them.
        if !self.linked().contains(&endpoint) {
            self.link(peer)?;
        }
        self.node.vouch(endpoint)?;
        Ok(format!(
            "vouched for {}: it acts for you once it runs `me join`",
            self.peer_name(endpoint)
        ))
    }

    /// The principal a share names: the one a linked node says it acts for, or one this node
    /// knows by name or id. A node says whom it acts for a moment after it is linked, so this
    /// waits briefly for it.
    async fn other_principal(&self, peer: &PeerName) -> Result<(PrincipalId, String), String> {
        let me = self.node.me()?;
        let known = |text: &str| -> Result<Option<(PrincipalId, String)>, String> {
            Ok(self
                .snapshot()?
                .peers
                .into_iter()
                .find_map(|row| match row.acts_for {
                    ActsFor::Other { principal, name }
                        if name == text || principal.as_ref() == text =>
                    {
                        Some((principal, name))
                    }
                    ActsFor::Other { .. } | ActsFor::Me | ActsFor::Unknown => None,
                }))
        };
        if let PeerName::Endpoint(text) = peer
            && let Some(named) = known(text)?
        {
            return Ok(named);
        }
        let endpoint = self.endpoint(peer)?;
        // NOTE(ts): this node receives only from places it linked, so what the other
        // principal changes comes back only once its node is one of them.
        if !self.linked().contains(&endpoint) {
            self.link(peer)?;
        }
        let deadline = tokio::time::Instant::now().checked_add(ADDRESS_SETTLE);
        loop {
            match self.acts_for(me.as_ref(), endpoint)? {
                ActsFor::Other { principal, name } => return Ok((principal, name)),
                ActsFor::Me => {
                    return Err(format!(
                        "{} is one of your own nodes, which need no sharing",
                        self.peer_name(endpoint)
                    ));
                }
                ActsFor::Unknown => {}
            }
            if deadline.is_none_or(|deadline| tokio::time::Instant::now() >= deadline) {
                return Err(format!(
                    "{} has not said whom it acts for; its owner runs `me new <name>` there",
                    self.peer_name(endpoint)
                ));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn wait(&self, what: Count, at_least: usize) -> Result<String, String> {
        let deadline = tokio::time::Instant::now().checked_add(WAIT_LIMIT);
        loop {
            let have = self.snapshot()?.count(what);
            if have >= at_least {
                return Ok(format!("have {have} {what:?}").to_lowercase());
            }
            if deadline.is_none_or(|deadline| tokio::time::Instant::now() >= deadline) {
                return Err(format!("timed out with {have} of {at_least} {what:?}").to_lowercase());
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Watches an album and offers this node for its thumbnails.
    fn watch(&self, album: &AlbumId) -> Result<(), String> {
        self.node.watch(album)?;
        if let Thumbnailing::Offers { cost } = Thumbnailing::of(self.device) {
            self.node.offer_thumbnails(album, cost)?;
        }
        Ok(())
    }

    fn link(&self, peer: &PeerName) -> Result<String, String> {
        let descriptor = match peer {
            PeerName::Device(device) => self.published_descriptor(*device)?,
            PeerName::Address(descriptor) => descriptor.clone(),
            PeerName::Nearby(n) => self.nearby_node(*n)?.descriptor,
            PeerName::Endpoint(short) => {
                return Err(format!(
                    "link needs a device, a myko1: address or a nearby number, not {short}"
                ));
            }
        };
        if descriptor.node_id == self.node.node_id() {
            return Err("a node cannot link to itself".to_owned());
        }
        let endpoint = descriptor.endpoint.id;
        self.node.link(descriptor)?;
        Ok(format!("linked {}", self.peer_name(endpoint)))
    }

    async fn share(
        &self,
        album: &AlbumId,
        peer: &PeerName,
        role: PermissionRole,
    ) -> Result<String, String> {
        if self
            .screen
            .albums
            .get_value(&Arc::from(album.as_ref()))
            .is_none()
        {
            return Err(format!("no album {album} on this node"));
        }
        let (principal, name) = self.other_principal(peer).await?;
        self.node.share(album, principal, role)?;
        let role = match role {
            PermissionRole::Viewer => "watch",
            PermissionRole::Full => "change",
        };
        Ok(format!("shared {album} with {name} {role}"))
    }

    /// The endpoint a peer name points at.
    fn endpoint(&self, peer: &PeerName) -> Result<EndpointId, String> {
        match peer {
            PeerName::Device(device) => Ok(self.published_descriptor(*device)?.endpoint.id),
            PeerName::Address(descriptor) => Ok(descriptor.endpoint.id),
            PeerName::Nearby(n) => Ok(self.nearby_node(*n)?.descriptor.endpoint.id),
            PeerName::Endpoint(short) => self
                .linked()
                .into_iter()
                .find(|id| id.fmt_short().to_string() == *short)
                .ok_or_else(|| format!("no linked peer {short}; run `peers`")),
        }
    }

    fn nearby_node(&self, n: usize) -> Result<myko_photos_harness::NearbyNode, String> {
        self.node
            .nearby()?
            .into_iter()
            .nth(n.saturating_sub(1))
            .ok_or_else(|| format!("no nearby node {n}; run `nearby`"))
    }

    fn describe_nearby(&self) -> Result<String, String> {
        let nearby = self.node.nearby()?;
        if nearby.is_empty() {
            return Ok(match self.node.discovery_status()? {
                LanDiscoveryStatus::Browsing | LanDiscoveryStatus::Settling => {
                    "nobody nearby yet".to_owned()
                }
                LanDiscoveryStatus::Hidden => "discovery is turned off".to_owned(),
                LanDiscoveryStatus::LoopbackOnly => {
                    "discovery is off in loopback mode (run with --network lan)".to_owned()
                }
                LanDiscoveryStatus::Failed(reason) => {
                    format!("discovery could not start ({reason}); link by pasted address")
                }
            });
        }
        Ok(nearby
            .iter()
            .zip(1_usize..)
            .map(|(node, n)| {
                format!(
                    "{n} {}@{} {}",
                    node.node.name,
                    node.node.hardware.hostname.as_deref().unwrap_or("?"),
                    node.descriptor.endpoint.id.fmt_short()
                )
            })
            .collect::<Vec<_>>()
            .join("; "))
    }

    /// This node's address as one pasteable line.
    ///
    /// NOTE(ts): a Lan endpoint learns its relay a moment after binding; an address without it only works
    /// where a direct path exists, so this waits briefly for one.
    ///
    /// # Errors
    ///
    /// Returns an error if the descriptor cannot be encoded.
    pub async fn address(&self) -> Result<String, String> {
        if self.network == Network::Lan {
            let deadline = tokio::time::Instant::now().checked_add(ADDRESS_SETTLE);
            while self.node.node.address().relay_urls().next().is_none()
                && deadline.is_some_and(|deadline| tokio::time::Instant::now() < deadline)
            {
                tokio::time::sleep(POLL).await;
            }
        }
        self.node.address()
    }

    /// Nodes advertising on the LAN, in the order `nearby` numbers them.
    ///
    /// # Errors
    ///
    /// Returns an error if the discovery view cannot be read.
    pub fn nearby(&self) -> Result<Vec<myko_photos_harness::NearbyNode>, String> {
        self.node.nearby()
    }

    fn published_descriptor(&self, device: Device) -> Result<NativeNodeDescriptor, String> {
        if device == self.device {
            return Err("a node cannot link to itself".to_owned());
        }
        self.mesh
            .descriptor(device)?
            .ok_or_else(|| format!("{device} has not started in this mesh dir (no {device}.peer)"))
    }

    fn add(&self, source: PhotoSource) -> Result<String, String> {
        let album = self
            .current_album
            .clone()
            .ok_or("no album selected: run `album new <title>` or `album use <id>` first")?;
        let present: BTreeSet<PhotoId> = self
            .album_photos(&album)?
            .iter()
            .map(|photo| PhotoId::from(Arc::clone(&photo.id)))
            .collect();
        let (path, bytes) = match source {
            PhotoSource::Path(path) => {
                let bytes =
                    fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                (path, bytes)
            }
            PhotoSource::Bytes { name, bytes } => (PathBuf::from(name), bytes),
            PhotoSource::NextFromFolder => self.next_from_folder(&present)?.ok_or_else(|| {
                format!(
                    "every photo in {} is already in this album",
                    self.photos_dir.display()
                )
            })?,
        };
        let photo = photo_id(&bytes);
        if present.contains(&photo) {
            return Ok(format!("already have {photo}"));
        }
        // NOTE(ts): one file is one photo; adding it to a second album places the same photo there.
        if self
            .screen
            .originals
            .get_value(&Arc::from(photo.as_ref()))
            .is_some()
        {
            self.node.run(PlaceInAlbum {
                album: album.clone(),
                photo: photo.clone(),
            })?;
            return Ok(format!("placed {photo} in {album}"));
        }
        let (width, height) = images::dimensions(&bytes)?;
        let caption = path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let (add, rest) = AddPhoto::split(album, photo.clone(), caption, (width, height), &bytes);
        let chunks = add.chunks;
        self.node.run(add)?;
        for more in rest {
            self.node.run(more)?;
        }
        Ok(format!("added {photo} {width}x{height} chunks {chunks}"))
    }

    fn next_from_folder(
        &self,
        present: &BTreeSet<PhotoId>,
    ) -> Result<Option<(PathBuf, Vec<u8>)>, String> {
        let mut files: Vec<PathBuf> = fs::read_dir(&self.photos_dir)
            .map_err(|error| {
                format!(
                    "{}: {error} (run fetch-photos.sh)",
                    self.photos_dir.display()
                )
            })?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| is_image(path))
            .collect();
        files.sort();
        for path in files {
            let bytes = fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
            if !present.contains(&photo_id(&bytes)) {
                return Ok(Some((path, bytes)));
            }
        }
        Ok(None)
    }
}

/// A photo's id is a prefix of its content hash, so one file is one photo in every album it is in.
fn photo_id(bytes: &[u8]) -> PhotoId {
    let mut id = hex::encode(Sha256::digest(bytes));
    id.truncate(PHOTO_ID_LEN);
    PhotoId::from(id)
}

fn is_image(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "jpg" | "jpeg" | "png"))
}

fn describe(snapshot: &Snapshot) -> String {
    if snapshot.albums.is_empty() {
        return "no albums".to_owned();
    }
    snapshot
        .albums
        .iter()
        .map(|row| {
            let photos: Vec<String> = row
                .photos
                .iter()
                .map(|photo| {
                    format!(
                        "{} {}x{} chunks {}/{} thumb {} {:?}",
                        photo.id,
                        photo.width,
                        photo.height,
                        photo.chunks_held,
                        photo.chunks_total,
                        if photo.thumbnail.is_some() {
                            "yes"
                        } else {
                            "no"
                        },
                        photo.caption,
                    )
                })
                .collect();
            format!(
                "album {} {:?} {} [{}]",
                row.id,
                row.title,
                row.watch,
                photos.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}

fn describe_who(snapshot: &Snapshot) -> String {
    let Some(me) = &snapshot.me else {
        return "this node acts for nobody: `me new <name>` starts a principal, `me join` asks \
                a node that acts for you to vouch"
            .to_owned();
    };
    let nodes: Vec<String> = snapshot
        .nodes
        .iter()
        .map(|node| {
            format!(
                "{} {}{}{}",
                node.name,
                node.short,
                match node.which {
                    WhichNode::This => " (this node)",
                    WhichNode::Another => "",
                },
                match node.standing {
                    SlipStanding::Held => "",
                    SlipStanding::Removed => " (removed)",
                }
            )
        })
        .collect();
    format!(
        "me {:?} principal {} nodes [{}]",
        me.name,
        me.principal,
        nodes.join(", ")
    )
}

fn describe_offered(snapshot: &Snapshot) -> String {
    if snapshot.offered.is_empty() {
        return "nothing offered: another principal has to `share` an album with you".to_owned();
    }
    snapshot
        .offered
        .iter()
        .map(|offer| {
            format!(
                "offered {} {:?} from {} {}",
                offer.album, offer.title, offer.from, offer.watch
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}
