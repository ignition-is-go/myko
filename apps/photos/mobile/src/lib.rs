//! The phone node for the iOS app: a small blocking `UniFFI` surface over the same [`App`] the desktop nodes run,
//! so every phone action is one of the desktop [`Command`]s.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use myko_photos::{
    app::{
        ActsFor, AlbumOwner, App, Contact, Joining, Keeping, Membership, MeshDir, NoticeRow, Reach,
        Reply, WaitingOn, Watching, WhichNode,
    },
    command::{Command, PeerName, PhotoSource},
};
use myko_photos_core::{AlbumId, Device, KeepingRole, PhotoId};
use myko_photos_harness::{Network, PermissionRole, SlipStanding};

uniffi::setup_scaffolding!();

/// How often re-reading the `.peer` files is worth it; the desktop loops use the same couple of seconds.
const PEER_REFRESH: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum PhotosError {
    #[error("{message}")]
    Failed { message: String },
    #[error("the phone node has been closed")]
    Closed,
}

impl From<String> for PhotosError {
    fn from(message: String) -> Self {
        Self::Failed { message }
    }
}

/// Whether the phone keeps a copy of an album from its linked places.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum WatchState {
    Watching,
    NotWatching,
}

impl From<Watching> for WatchState {
    fn from(watch: Watching) -> Self {
        match watch {
            Watching::Watched => Self::Watching,
            Watching::NotWatched => Self::NotWatching,
        }
    }
}

/// Whether a linked place answers right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PeerReach {
    Connected,
    Away,
}

impl From<Reach> for PeerReach {
    fn from(reach: Reach) -> Self {
        match reach {
            Reach::Connected => Self::Connected,
            Reach::Away => Self::Away,
        }
    }
}

/// What a principal an album is shared with may do with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ShareMode {
    Watch,
    Change,
}

impl From<ShareMode> for PermissionRole {
    fn from(mode: ShareMode) -> Self {
        match mode {
            ShareMode::Watch => Self::Viewer,
            ShareMode::Change => Self::Full,
        }
    }
}

/// Whom a linked node acts for, as far as the phone was told.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum PeerWhose {
    /// The node has not said, or acts for nobody.
    Unknown,
    /// The same principal as the phone: nothing needs sharing with it.
    Mine,
    /// The phone's principal vouched for it, and it has not accepted yet.
    WaitingToAccept,
    /// Another principal, by name.
    Other { name: String },
}

impl From<ActsFor> for PeerWhose {
    fn from(acts_for: ActsFor) -> Self {
        match acts_for {
            ActsFor::Unknown => Self::Unknown,
            ActsFor::Me => Self::Mine,
            ActsFor::WaitingToAccept => Self::WaitingToAccept,
            ActsFor::Other { name, .. } => Self::Other { name },
        }
    }
}

/// Whether a linked node has ever said anything to the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum PeerContact {
    Heard,
    /// No record of it, no word of whom it acts for, and it does not answer: likely gone, so
    /// unlinking it loses nothing.
    NeverReached,
}

/// How far the phone is in becoming another device of a principal.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum JoinState {
    NotAsked,
    /// A device was picked and has not been asked yet: the screen asks whose this one is.
    Considering {
        node: PickedNode,
    },
    Waiting {
        on: JoinWaitingOn,
    },
    Joined,
}

/// Whom a phone that asked to join is waiting on.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum JoinWaitingOn {
    /// It asked before this run, or named no node: any linked node that vouches is heard.
    AnyLinkedNode,
    Node {
        name: String,
        reach: PeerReach,
        /// What the principal it acts for is called, once it has said.
        principal: Option<String>,
    },
}

/// The device picked on the first screen.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct PickedNode {
    pub name: String,
    pub reach: PeerReach,
    /// Whom it acts for, by name, once it has said.
    pub principal: Option<String>,
}

impl From<Joining> for JoinState {
    fn from(joining: Joining) -> Self {
        match joining {
            Joining::NotAsked => Self::NotAsked,
            Joining::Considering(asked) => Self::Considering {
                node: PickedNode {
                    name: asked.name,
                    reach: asked.reach.into(),
                    principal: asked.principal,
                },
            },
            Joining::Joined => Self::Joined,
            Joining::Waiting(WaitingOn::AnyLinked) => Self::Waiting {
                on: JoinWaitingOn::AnyLinkedNode,
            },
            Joining::Waiting(WaitingOn::Node(asked)) => Self::Waiting {
                on: JoinWaitingOn::Node {
                    name: asked.name,
                    reach: asked.reach.into(),
                    principal: asked.principal,
                },
            },
        }
    }
}

/// A node the phone could ask to vouch for it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct JoinOfferView {
    /// What [`PhoneNode::join_through`] takes for it.
    pub peer: String,
    pub name: String,
    pub hostname: Option<String>,
    pub model: Option<String>,
    /// What the principal it acts for is called, once it has said.
    pub principal: Option<String>,
}

impl From<NoticeRow> for NoticeView {
    fn from(row: NoticeRow) -> Self {
        Self {
            peer: row.short,
            name: row.name,
            hostname: row.hostname,
            principal: row.principal,
        }
    }
}

/// The principal the phone acts for.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MeView {
    pub name: String,
    pub principal_id: String,
}

/// Whether a listed node is the phone itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum OwnNodeWhich {
    ThisNode,
    Another,
}

/// Whether a listed node has taken the slip its principal wrote for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum OwnNodeMembership {
    /// Vouched for; it has not accepted on that device yet, so it is not counted.
    WaitingToAccept,
    Joined,
}

/// A device that told the phone something about joining. All but `peer` is its own claim.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct NoticeView {
    /// What `accept_vouch`, `decline_vouch` and `vouch` take for it.
    pub peer: String,
    pub name: String,
    pub hostname: Option<String>,
    /// Whom it says it acts for, by name.
    pub principal: Option<String>,
}

/// Whether a listed node still acts for the principal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum OwnNodeStanding {
    Acting,
    Removed,
}

/// One node of the principal the phone acts for.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct OwnNodeView {
    pub name: String,
    pub short_id: String,
    pub which: OwnNodeWhich,
    pub standing: OwnNodeStanding,
    pub membership: OwnNodeMembership,
}

/// How the phone node listens; mirrors the desktop `--network` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum NetworkMode {
    /// 127.0.0.1 only: the simulator beside Mac-native nodes sharing a mesh dir.
    Loopback,
    /// Reachable from other machines; peers are linked by pasted address or discovery.
    Lan,
}

impl From<NetworkMode> for Network {
    fn from(mode: NetworkMode) -> Self {
        match mode {
            NetworkMode::Loopback => Self::Loopback,
            NetworkMode::Lan => Self::Lan,
        }
    }
}

/// Which kind of device the app runs on. It sets what the node keeps and what thumbnail work costs it, as a
/// cast slot does for a terminal node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum NodeCast {
    /// A phone or tablet: keeps a cache and thumbnails only when nobody cheaper offers.
    Phone,
    /// A desktop: keeps everything it watches and is asked for thumbnails before a phone.
    Desktop,
}

impl From<NodeCast> for Device {
    fn from(cast: NodeCast) -> Self {
        match cast {
            NodeCast::Phone => Self::Phone,
            NodeCast::Desktop => Self::HomeBox,
        }
    }
}

/// How much of what it watches a node keeps, as its own record says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum NodeKeeping {
    Screen,
    Cached,
    Archive,
}

impl From<KeepingRole> for NodeKeeping {
    fn from(keeping: KeepingRole) -> Self {
        match keeping {
            KeepingRole::Screen => Self::Screen,
            KeepingRole::Cached => Self::Cached,
            KeepingRole::Archive => Self::Archive,
        }
    }
}

/// A node advertising on the LAN, as it describes itself.
#[derive(Debug, Clone, uniffi::Record)]
pub struct NearbyView {
    /// What `link` takes for it: the position in this list, from 1.
    pub number: u32,
    pub name: String,
    pub hostname: Option<String>,
    pub model: Option<String>,
    pub keeping: NodeKeeping,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PhotoView {
    pub id: String,
    pub caption: String,
    pub width: u32,
    pub height: u32,
    /// Bytes of the original this device holds, verified as they arrived.
    pub original_held: u64,
    pub original_size: u64,
    pub thumbnail: Option<Vec<u8>>,
}

/// Whose an album is, as the phone holds it.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum AlbumWhose {
    /// The principal the phone acts for.
    Mine,
    /// Another principal, which shared it, by name.
    Other { name: String },
    /// Made on the phone before it acted for anyone; it becomes the phone's principal's once
    /// the phone acts for one.
    MadeHere,
    /// Copied from another device that made it before it acted for anyone. Nobody serves it,
    /// so it never changes and none of the principal's other devices get it.
    NoOwner,
}

impl From<AlbumOwner> for AlbumWhose {
    fn from(owner: AlbumOwner) -> Self {
        match owner {
            AlbumOwner::Me => Self::Mine,
            AlbumOwner::Other { name } => Self::Other { name },
            AlbumOwner::MadeHere => Self::MadeHere,
            AlbumOwner::Nobody => Self::NoOwner,
        }
    }
}

/// Where an album's photos are.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum AlbumKeeping {
    /// Watched here: `photos` is how many the phone holds.
    Kept { photos: u32 },
    /// No longer watched; the `photos` copied before stay, and nothing updates them.
    NotKeptUpToDate { photos: u32 },
    /// Listed with none of its photos on the phone. How many it has is not known until it is
    /// watched: the album's record holds only its title.
    ListedOnly,
}

impl From<Keeping> for AlbumKeeping {
    fn from(keeping: Keeping) -> Self {
        let count = |photos: usize| u32::try_from(photos).unwrap_or(u32::MAX);
        match keeping {
            Keeping::Kept { photos } => Self::Kept {
                photos: count(photos),
            },
            Keeping::NotKeptUpToDate { photos } => Self::NotKeptUpToDate {
                photos: count(photos),
            },
            Keeping::ListedOnly => Self::ListedOnly,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct AlbumView {
    pub id: String,
    pub title: String,
    pub whose: AlbumWhose,
    pub keeping: AlbumKeeping,
    pub watch: WatchState,
    pub photos: Vec<PhotoView>,
}

impl From<myko_photos::app::AlbumRow> for AlbumView {
    fn from(row: myko_photos::app::AlbumRow) -> Self {
        Self {
            keeping: row.keeping().into(),
            id: row.id.to_string(),
            title: row.title,
            whose: row.owner.into(),
            watch: row.watch.into(),
            photos: row
                .photos
                .into_iter()
                .map(|photo| PhotoView {
                    id: photo.id.to_string(),
                    caption: photo.caption,
                    width: photo.width,
                    height: photo.height,
                    original_held: photo.original_held,
                    original_size: photo.original_size,
                    thumbnail: photo.thumbnail.map(|bytes| bytes.to_vec()),
                })
                .collect(),
        }
    }
}

/// An album another principal shared with the principal the phone acts for.
#[derive(Debug, Clone, uniffi::Record)]
pub struct OfferedView {
    pub album_id: String,
    pub title: String,
    /// What the principal that shared it is called.
    pub from: String,
    pub watch: WatchState,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PeerView {
    /// The name the node gave itself when it is one of this principal's, else whom it acts
    /// for, else its short id.
    pub name: String,
    pub hostname: Option<String>,
    pub model: Option<String>,
    pub keeping: Option<NodeKeeping>,
    /// The short endpoint id; `unlink`, `vouch` and `share` take it.
    pub short_id: String,
    /// The device whose `.peer` file in the mesh dir names this node, if one does.
    pub device: Option<String>,
    pub reach: PeerReach,
    pub whose: PeerWhose,
    pub contact: PeerContact,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PhoneSnapshot {
    /// This node's device name, so the UI can say plainly which node it is.
    pub device: String,
    /// The principal the phone acts for, once it acts for one.
    pub me: Option<MeView>,
    /// Every node of that principal, the phone included.
    pub nodes: Vec<OwnNodeView>,
    /// Albums the phone lists: those its principal owns, kept here or not, and those it keeps
    /// from other principals.
    pub albums: Vec<AlbumView>,
    /// Albums other principals shared with the phone's principal, held or not.
    pub offered: Vec<OfferedView>,
    /// Places the phone links to.
    pub peers: Vec<PeerView>,
    pub joining: JoinState,
    /// Nodes the phone could ask to vouch for it, while it acts for nobody.
    pub join_offers: Vec<JoinOfferView>,
    /// Devices that say the phone is their person's, unanswered, while it acts for nobody.
    pub vouched_for_me: Vec<NoticeView>,
    /// Devices that ask to be the phone's person's, while it acts for someone.
    pub asking: Vec<NoticeView>,
    /// Devices with a `.peer` file in the mesh dir, linked or not.
    pub published: Vec<String>,
    pub current_album: Option<String>,
}

struct Open {
    app: App,
    last_refresh: Instant,
}

#[derive(uniffi::Object)]
pub struct PhoneNode {
    runtime: tokio::runtime::Runtime,
    state: Mutex<Option<Open>>,
}

#[uniffi::export]
impl PhoneNode {
    /// Opens (or reopens) the node under `mesh_dir` as a `cast` device; `add next` takes photos from
    /// `photos_dir`. The node names itself `label`, and its record says it runs on `model`.
    ///
    /// # Errors
    ///
    /// Returns an error if the runtime cannot start or the node cannot be opened.
    #[uniffi::constructor]
    pub fn open(
        cast: NodeCast,
        mesh_dir: String,
        photos_dir: String,
        network: NetworkMode,
        label: String,
        model: Option<String>,
    ) -> Result<Arc<Self>, PhotosError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let app = runtime.block_on(App::open(
            cast.into(),
            model,
            MeshDir::new(mesh_dir),
            PathBuf::from(photos_dir),
            network.into(),
            label,
        ))?;
        Ok(Arc::new(Self {
            runtime,
            state: Mutex::new(Some(Open {
                app,
                last_refresh: Instant::now(),
            })),
        }))
    }

    /// Parses and runs one headless command line, returning its reply line.
    ///
    /// # Errors
    ///
    /// Returns the parse or command error.
    pub fn run(&self, line: &str) -> Result<String, PhotosError> {
        let command = Command::parse(line)?;
        self.run_command(command)
    }

    /// Adds `bytes` to the current album; `name` gives the caption, as a file name does on the desktop.
    ///
    /// # Errors
    ///
    /// Returns an error if no album is selected or the image cannot be decoded.
    pub fn add_photo(&self, name: String, bytes: Vec<u8>) -> Result<String, PhotosError> {
        self.run_command(Command::Add(PhotoSource::Bytes { name, bytes }))
    }

    /// Reads the phone's views, re-pointing remembered links every couple of seconds.
    ///
    /// # Errors
    ///
    /// Returns an error if a view cannot be read.
    pub fn snapshot(&self) -> Result<PhoneSnapshot, PhotosError> {
        self.with_open(|open| {
            if open.last_refresh.elapsed() >= PEER_REFRESH {
                open.last_refresh = Instant::now();
                open.app.refresh_peer_addresses()?;
            }
            let app = &open.app;
            let snapshot = app.snapshot()?;
            Ok(PhoneSnapshot {
                device: app.device.to_string(),
                me: snapshot.me.map(|me| MeView {
                    name: me.name,
                    principal_id: me.principal.to_string(),
                }),
                nodes: snapshot
                    .nodes
                    .into_iter()
                    .map(|node| OwnNodeView {
                        name: node.name,
                        short_id: node.short,
                        which: match node.which {
                            WhichNode::This => OwnNodeWhich::ThisNode,
                            WhichNode::Another => OwnNodeWhich::Another,
                        },
                        standing: match node.standing {
                            SlipStanding::Held => OwnNodeStanding::Acting,
                            SlipStanding::Removed => OwnNodeStanding::Removed,
                        },
                        membership: match node.membership {
                            Membership::WaitingToAccept => OwnNodeMembership::WaitingToAccept,
                            Membership::Joined => OwnNodeMembership::Joined,
                        },
                    })
                    .collect(),
                albums: snapshot.albums.into_iter().map(AlbumView::from).collect(),
                offered: snapshot
                    .offered
                    .into_iter()
                    .map(|offer| OfferedView {
                        album_id: offer.album.to_string(),
                        title: offer.title,
                        from: offer.from,
                        watch: offer.watch.into(),
                    })
                    .collect(),
                peers: snapshot
                    .peers
                    .into_iter()
                    .map(|peer| PeerView {
                        name: peer.name,
                        hostname: peer.hostname,
                        model: peer.model,
                        keeping: peer.keeping.map(NodeKeeping::from),
                        short_id: peer.short,
                        device: peer.device.map(|device| device.to_string()),
                        reach: peer.reach.into(),
                        whose: peer.acts_for.into(),
                        contact: match peer.contact {
                            Contact::Heard => PeerContact::Heard,
                            Contact::NeverReached => PeerContact::NeverReached,
                        },
                    })
                    .collect(),
                joining: snapshot.joining.into(),
                join_offers: snapshot
                    .join_offers
                    .into_iter()
                    .map(|offer| JoinOfferView {
                        peer: offer.short,
                        name: offer.name,
                        hostname: offer.hostname,
                        model: offer.model,
                        principal: offer.principal,
                    })
                    .collect(),
                vouched_for_me: snapshot
                    .vouched_for_me
                    .into_iter()
                    .map(NoticeView::from)
                    .collect(),
                asking: snapshot.asking.into_iter().map(NoticeView::from).collect(),
                published: app
                    .published_peers()
                    .into_iter()
                    .map(|device| device.to_string())
                    .collect(),
                current_album: app.current_album().map(ToString::to_string),
            })
        })
    }

    /// This node's address as one line, for another node's `link` or paste field.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed or the address cannot be encoded.
    pub fn address(&self) -> Result<String, PhotosError> {
        self.run_command(Command::Whoami)
    }

    /// A photo's original bytes, or `None` until this device holds all of them. Asking starts
    /// fetching it from a linked device that may serve it, if nothing is fetching it yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed or a view cannot be built.
    pub fn original(&self, photo_id: String) -> Result<Option<Vec<u8>>, PhotosError> {
        self.with_open(|open| Ok(open.app.original(&PhotoId::from(photo_id))?))
    }

    /// Links a place: a device name with a `.peer` file, a pasted `myko1:` address, or a
    /// [`Self::nearby`] number. The phone then sees what that place shares with it.
    ///
    /// # Errors
    ///
    /// Returns an error if the text names no place or the link cannot be saved.
    pub fn link(&self, place: &str) -> Result<String, PhotosError> {
        self.run_command(Command::Link(place.parse()?))
    }

    /// Forgets a linked place, named as the snapshot's peers name it or by short id.
    ///
    /// # Errors
    ///
    /// Returns an error if no linked place has that name.
    pub fn unlink(&self, peer: &str) -> Result<String, PhotosError> {
        self.run_command(Command::Unlink(peer.parse()?))
    }

    /// Keeps a copy of an album from every linked place.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn watch(&self, album_id: &str) -> Result<String, PhotosError> {
        self.run_command(Command::Watch(AlbumId::from(album_id)))
    }

    /// Stops keeping a copy of an album up to date. What was copied stays.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn unwatch(&self, album_id: &str) -> Result<String, PhotosError> {
        self.run_command(Command::Unwatch(AlbumId::from(album_id)))
    }

    /// Shares an album with the principal a linked peer acts for, whose nodes are then told.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone does not hold the album, the peer is unknown, or the peer
    /// is one of the phone's own principal's nodes.
    pub fn share(
        &self,
        album_id: &str,
        peer: &str,
        mode: ShareMode,
    ) -> Result<String, PhotosError> {
        self.run_command(Command::Share {
            album: AlbumId::from(album_id),
            peer: peer.parse::<PeerName>()?,
            role: mode.into(),
        })
    }

    /// Starts a principal on the phone, which then acts for it.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone already acts for a principal or the name is empty.
    pub fn start_principal(&self, name: &str) -> Result<String, PhotosError> {
        self.run_command(Command::MeNew {
            name: name.to_owned(),
        })
    }

    /// Asks to be vouched for by a node that already acts for a principal: `place` (a join
    /// offer's `peer`, or anything `link` takes) is linked first, and the phone acts for that
    /// principal once any linked node vouches for it. The snapshot's `joining` follows it.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone already acts for a principal or the place is unknown.
    pub fn join_through(&self, place: &str) -> Result<String, PhotosError> {
        self.run_command(Command::MeJoin(Some(place.parse::<PeerName>()?)))
    }

    /// Links a device and learns whom it acts for, without asking it anything yet. The
    /// snapshot's `joining` is then `Considering` it; `join_through` asks, `unpick` forgets it.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone already acts for a principal or the place is unknown.
    pub fn pick(&self, place: &str) -> Result<String, PhotosError> {
        self.run_command(Command::MePick(place.parse::<PeerName>()?))
    }

    /// Asks the picked device to confirm the phone is its person's.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone already acts for a principal.
    pub fn ask_picked(&self) -> Result<String, PhotosError> {
        self.run_command(Command::MeJoin(None))
    }

    /// Forgets the picked device.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed.
    pub fn unpick(&self) -> Result<String, PhotosError> {
        self.run_command(Command::MeUnpick)
    }

    /// Accepts a device's word that the phone is its person's: links it and asks for the slip.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone already acts for a principal or no such device spoke.
    pub fn accept_vouch(&self, peer: &str) -> Result<String, PhotosError> {
        self.join_through(peer)
    }

    /// Says no to a device that says the phone is its person's, until it says so again.
    ///
    /// # Errors
    ///
    /// Returns an error if no such device spoke.
    pub fn decline_vouch(&self, peer: &str) -> Result<String, PhotosError> {
        self.run_command(Command::MeDecline(peer.parse::<PeerName>()?))
    }

    /// Says a linked peer is another node of the principal the phone acts for.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone acts for nobody or the peer is unknown.
    pub fn vouch(&self, peer: &str) -> Result<String, PhotosError> {
        self.run_command(Command::Vouch(peer.parse::<PeerName>()?))
    }

    /// Nodes currently advertising on the LAN (empty in loopback mode).
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed or discovery cannot be read.
    pub fn nearby(&self) -> Result<Vec<NearbyView>, PhotosError> {
        self.with_open(|open| {
            Ok(open
                .app
                .nearby()?
                .into_iter()
                .zip(1_u32..)
                .map(|(nearby, number)| NearbyView {
                    number,
                    name: nearby.node.name,
                    hostname: nearby.node.hardware.hostname,
                    model: nearby.node.hardware.model,
                    keeping: nearby.node.keeping.into(),
                })
                .collect())
        })
    }

    /// Stops the node so its journal is closed; later calls return [`PhotosError::Closed`].
    ///
    /// # Errors
    ///
    /// Returns the node's shutdown error.
    pub fn close(&self) -> Result<(), PhotosError> {
        let Some(open) = self.lock()?.take() else {
            return Ok(());
        };
        Ok(self.runtime.block_on(open.app.shutdown())?)
    }
}

impl PhoneNode {
    fn lock(&self) -> Result<MutexGuard<'_, Option<Open>>, PhotosError> {
        self.state.lock().map_err(|_| PhotosError::Failed {
            message: "phone node lock poisoned".to_owned(),
        })
    }

    fn with_open<R>(
        &self,
        f: impl FnOnce(&mut Open) -> Result<R, PhotosError>,
    ) -> Result<R, PhotosError> {
        f(self.lock()?.as_mut().ok_or(PhotosError::Closed)?)
    }

    fn run_command(&self, command: Command) -> Result<String, PhotosError> {
        self.with_open(|open| match self.runtime.block_on(open.app.run(command))? {
            Reply::Line(line) => Ok(line),
            Reply::Quit => Ok("quit is ignored on the phone; close the app".to_owned()),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn png(colour: [u8; 3]) -> Result<Vec<u8>, PhotosError> {
        let mut png = Vec::new();
        image::RgbImage::from_pixel(8, 6, image::Rgb(colour))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|error| error.to_string())?;
        Ok(png)
    }

    fn eventually(
        what: &str,
        mut check: impl FnMut() -> Result<bool, PhotosError>,
    ) -> Result<(), PhotosError> {
        let deadline = Instant::now()
            .checked_add(Duration::from_secs(30))
            .ok_or_else(|| "no deadline".to_owned())?;
        while !check()? {
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting until {what}").into());
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    struct Seen {
        device: String,
        captions: Vec<String>,
        thumbs: usize,
        me: Option<String>,
        nodes: usize,
        listed: Vec<(String, WatchState, usize)>,
        offered: Vec<(String, String, WatchState)>,
        watched: Vec<(String, WatchState, usize)>,
        links: usize,
    }

    fn album_id(reply: &str) -> Result<String, PhotosError> {
        Ok(reply
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| format!("no album id in {reply:?}"))?
            .to_owned())
    }

    /// The phone adds bytes and makes its own thumbnail by work before it acts for anyone. It
    /// then becomes another node of the laptop's principal: the laptop's album is listed on the
    /// phone with nothing shared, the phone keeps it when it chooses to, and what it adds
    /// reaches the laptop. A friend's node shares an album with that principal, and the phone
    /// sees the offer without holding the album.
    #[expect(
        clippy::too_many_lines,
        reason = "one story, told in the order it happens"
    )]
    fn scenario() -> Result<Seen, PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let mesh = dir.path().join("mesh");
        let photos = dir.path().join("photos").display().to_string();
        let open = |device: &str| -> Result<Arc<PhoneNode>, PhotosError> {
            PhoneNode::open(
                NodeCast::Phone,
                mesh.join(device).display().to_string(),
                photos.clone(),
                NetworkMode::Loopback,
                device.to_owned(),
                Some("test machine".to_owned()),
            )
        };
        let phone = open("phone")?;
        let laptop = open("laptop")?;
        let friend = open("home-box")?;

        phone.run("album new Phone")?;
        phone.add_photo("red.png".to_owned(), png([200, 30, 30])?)?;
        eventually("the phone made its thumbnail", || {
            Ok(phone
                .snapshot()?
                .albums
                .iter()
                .flat_map(|album| &album.photos)
                .any(|photo| photo.thumbnail.is_some()))
        })?;
        let own = phone.snapshot()?;

        laptop.start_principal("Ada")?;
        let holiday = album_id(&laptop.run("album new Holiday")?)?;
        laptop.add_photo("blue.png".to_owned(), png([30, 30, 200])?)?;
        let laptop_address = laptop.address()?;
        let phone_address = phone.address()?;
        phone.join_through(&laptop_address)?;
        laptop.vouch(&phone_address)?;
        eventually("the phone acts for the laptop's principal", || {
            let seen = phone.snapshot()?;
            Ok(seen.me.is_some_and(|me| me.name == "Ada") && seen.nodes.len() == 2)
        })?;
        eventually(
            "the phone lists the laptop's album and shows the laptop as it describes itself",
            || {
                let seen = phone.snapshot()?;
                Ok(seen.albums.iter().any(|album| album.id == holiday)
                    && seen.peers.iter().any(|peer| {
                        peer.name == "laptop"
                            && peer.whose == PeerWhose::Mine
                            && peer.model.as_deref() == Some("test machine")
                            && peer.keeping == Some(NodeKeeping::Cached)
                            && peer.hostname.is_some()
                    }))
            },
        )?;
        eventually("the laptop lists the album the phone made before", || {
            Ok(laptop.snapshot()?.albums.len() == 2)
        })?;
        let joined = phone.snapshot()?;
        phone.watch(&holiday)?;
        eventually("the laptop's photo reaches the phone", || {
            Ok(phone
                .snapshot()?
                .albums
                .iter()
                .any(|album| album.id == holiday && album.photos.len() == 1))
        })?;
        let after = phone.snapshot()?;
        phone.run(&format!("album use {holiday}"))?;
        phone.add_photo("green.png".to_owned(), png([30, 200, 30])?)?;
        eventually(
            "what the phone adds to the laptop's album reaches the laptop",
            || {
                Ok(laptop
                    .snapshot()?
                    .albums
                    .iter()
                    .any(|album| album.id == holiday && album.photos.len() == 2))
            },
        )?;

        friend.start_principal("Grace")?;
        let garden = album_id(&friend.run("album new Garden")?)?;
        phone.link(&friend.address()?)?;
        friend.share(&garden, &phone_address, ShareMode::Watch)?;
        eventually(
            "the phone and the laptop both see the friend's offer",
            || Ok(!phone.snapshot()?.offered.is_empty() && !laptop.snapshot()?.offered.is_empty()),
        )?;
        let offered = phone.snapshot()?;
        let refused = laptop.share(&holiday, &phone_address, ShareMode::Watch);
        phone.close()?;
        laptop.close()?;
        friend.close()?;
        if refused.is_ok() {
            return Err("sharing with a node of the same principal was accepted"
                .to_owned()
                .into());
        }

        let photos: Vec<&PhotoView> = own.albums.iter().flat_map(|album| &album.photos).collect();
        let albums = |snapshot: PhoneSnapshot| {
            snapshot
                .albums
                .into_iter()
                .map(|album| (album.title, album.watch, album.photos.len()))
                .collect()
        };
        Ok(Seen {
            device: own.device.clone(),
            captions: photos.iter().map(|photo| photo.caption.clone()).collect(),
            thumbs: photos
                .iter()
                .filter(|photo| photo.thumbnail.is_some())
                .count(),
            me: own.me.clone().map(|me| me.name),
            nodes: joined.nodes.len(),
            listed: albums(joined),
            links: offered.peers.len(),
            offered: offered
                .offered
                .into_iter()
                .map(|offer| (offer.title, offer.from, offer.watch))
                .collect(),
            watched: albums(after),
        })
    }

    struct RoundTrip {
        added: Vec<u8>,
        original: Option<Vec<u8>>,
        unknown: Option<Vec<u8>>,
    }

    /// Adds a photo and reads its original back, and one for an unknown id.
    fn original_round_trip() -> Result<RoundTrip, PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let phone = PhoneNode::open(
            NodeCast::Phone,
            dir.path().join("mesh").display().to_string(),
            dir.path().join("photos").display().to_string(),
            NetworkMode::Loopback,
            "phone".to_owned(),
            None,
        )?;
        phone.run("album new Phone")?;
        let noisy = image::RgbImage::from_fn(400, 300, |x, y| {
            let byte = |n: u32| u8::try_from(n.wrapping_mul(2_654_435_761) >> 24).unwrap_or(0);
            image::Rgb([
                byte(x ^ y),
                byte(x.wrapping_add(y)),
                byte(x.wrapping_mul(y)),
            ])
        });
        let mut bytes = Vec::new();
        noisy
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Png,
            )
            .map_err(|error| error.to_string())?;
        phone.add_photo("noise.png".to_owned(), bytes.clone())?;
        let id = phone
            .snapshot()?
            .albums
            .iter()
            .flat_map(|album| &album.photos)
            .map(|photo| photo.id.clone())
            .next()
            .ok_or_else(|| "no photo".to_owned())?;
        let original = phone.original(id)?;
        let missing = phone.original("no-such-photo".to_owned())?;
        phone.close()?;
        Ok(RoundTrip {
            added: bytes,
            original,
            unknown: missing,
        })
    }

    #[test]
    fn the_original_comes_back_whole_and_an_unknown_photo_has_none() {
        let seen = original_round_trip();
        assert!(seen.is_ok(), "{:?}", seen.as_ref().err());
        if let Ok(seen) = seen {
            assert_eq!(
                seen.original,
                Some(seen.added),
                "the original is the bytes added"
            );
            assert_eq!(seen.unknown, None);
        }
    }

    #[test]
    fn phone_runs_desktop_commands_and_adds_bytes() {
        let seen = scenario();
        assert!(seen.is_ok(), "{:?}", seen.as_ref().err());
        if let Ok(seen) = seen {
            assert_eq!(seen.device, "phone");
            assert_eq!(seen.captions, vec!["red".to_owned()]);
            assert_eq!(
                seen.thumbs, 1,
                "the phone makes thumbnails nobody cheaper offered for"
            );
            assert_eq!(seen.me, None, "a new phone acts for nobody");
            assert_eq!(seen.nodes, 2, "the phone lists itself and the laptop");
            assert_eq!(
                seen.listed,
                vec![
                    ("Holiday".to_owned(), WatchState::NotWatching, 0),
                    ("Phone".to_owned(), WatchState::Watching, 1),
                ],
                "the laptop's album is listed with nothing shared, and nothing of it is kept yet"
            );
            assert_eq!(
                seen.watched,
                vec![
                    ("Holiday".to_owned(), WatchState::Watching, 1),
                    ("Phone".to_owned(), WatchState::Watching, 1),
                ]
            );
            assert_eq!(
                seen.offered,
                vec![(
                    "Garden".to_owned(),
                    "Grace".to_owned(),
                    WatchState::NotWatching
                )]
            );
            assert_eq!(seen.links, 2, "the phone links the laptop and the friend");
        }
    }

    fn open_in(
        dir: &std::path::Path,
        label: &str,
        network: NetworkMode,
    ) -> Result<Arc<PhoneNode>, PhotosError> {
        PhoneNode::open(
            NodeCast::Phone,
            dir.join(label).join("mesh").display().to_string(),
            dir.join("photos").display().to_string(),
            network,
            label.to_owned(),
            Some("test machine".to_owned()),
        )
    }

    /// A node the phone linked once and that will never answer again: its data is gone.
    fn stale_address(dir: &std::path::Path) -> Result<String, PhotosError> {
        let old = open_in(dir, "old-desktop", NetworkMode::Lan)?;
        let address = old.address()?;
        old.close()?;
        std::fs::remove_dir_all(dir.join("old-desktop")).map_err(|error| error.to_string())?;
        Ok(address)
    }

    /// A label only this test's directory uses. Discovery spans the machine, so another test, or another run of
    /// the tests, may advertise a node of the same plain label at the same time.
    fn lan_label(dir: &std::path::Path, base: &str) -> String {
        let unique = dir
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        format!("{base}-{unique}")
    }

    fn ensure(holds: bool, what: impl FnOnce() -> String) -> Result<(), PhotosError> {
        if holds { Ok(()) } else { Err(what().into()) }
    }

    fn waiting_on(state: &JoinState) -> Option<(&str, PeerReach)> {
        match state {
            JoinState::Waiting {
                on: JoinWaitingOn::Node { name, reach, .. },
            } => Some((name, *reach)),
            JoinState::Waiting {
                on: JoinWaitingOn::AnyLinkedNode,
            }
            | JoinState::NotAsked
            | JoinState::Considering { .. }
            | JoinState::Joined => None,
        }
    }

    /// The iPad linked a desktop whose data is since gone, asked through it, and never heard
    /// back; the live desktop, which already vouched for it, is only nearby. The join screen
    /// offers the live desktop by name and not the dead one, and one tap through it joins.
    #[test]
    fn a_phone_joins_through_the_nearby_desktop_not_a_dead_linked_one() -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let stale = stale_address(dir.path())?;
        let phone = open_in(dir.path(), "iPad", NetworkMode::Lan)?;
        let label = lan_label(dir.path(), "home-box");
        let desktop = open_in(dir.path(), &label, NetworkMode::Lan)?;
        phone.link(&stale)?;
        let stale_short = phone
            .snapshot()?
            .peers
            .first()
            .map(|peer| peer.short_id.clone())
            .ok_or_else(|| "the dead node is not linked".to_owned())?;
        phone.join_through(&stale_short)?;
        let asked_stale = phone.snapshot()?;
        desktop.start_principal("Trevor")?;
        desktop.vouch(&phone.address()?)?;

        eventually("the phone offers the nearby desktop", || {
            Ok(phone
                .snapshot()?
                .join_offers
                .iter()
                .any(|offer| offer.name == label))
        })?;
        let offered = phone.snapshot()?;
        let desktop_offer = offered
            .join_offers
            .iter()
            .find(|offer| offer.name == label)
            .ok_or_else(|| format!("{label} left the offers"))?;
        let reply = phone.join_through(&desktop_offer.peer)?;
        let asked = phone.snapshot()?.joining;
        eventually("the phone acts for Trevor", || {
            let seen = phone.snapshot()?;
            Ok(seen.joining == JoinState::Joined && seen.me.is_some_and(|me| me.name == "Trevor"))
        })?;
        let joined = phone.snapshot()?;
        phone.close()?;
        desktop.close()?;

        ensure(
            waiting_on(&asked_stale.joining) == Some((stale_short.as_str(), PeerReach::Away)),
            || {
                format!(
                    "asking through the dead node waits on it, away: {:?}",
                    asked_stale.joining
                )
            },
        )?;
        ensure(
            asked_stale.peers.first().map(|peer| peer.contact) == Some(PeerContact::NeverReached),
            || "the dead node shows as never reached".to_owned(),
        )?;
        ensure(
            offered
                .join_offers
                .iter()
                .all(|offer| offer.peer != stale_short),
            || format!("the dead node is not offered: {:?}", offered.join_offers),
        )?;
        ensure(reply.starts_with(&format!("asked {label}")), || {
            reply.clone()
        })?;
        ensure(
            asked == JoinState::Joined || waiting_on(&asked).is_some_and(|(name, _)| name == label),
            || format!("{asked:?}"),
        )?;
        ensure(joined.join_offers.is_empty(), || {
            "a joined phone offers nothing to join".to_owned()
        })?;
        Ok(())
    }

    /// The phone links a friend's lan node by its pasted address, with no shared folder between
    /// them, and lists it as a peer that says whom it acts for.
    #[test]
    fn a_pasted_address_links_a_lan_node() -> Result<(), PhotosError> {
        let phone_dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let lan_dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let phone = open_in(phone_dir.path(), "phone", NetworkMode::Lan)?;
        let lan = open_in(lan_dir.path(), "home-box", NetworkMode::Lan)?;
        lan.start_principal("Grace")?;
        lan.run("album new Far")?;
        let lake = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../ios/MykoPhotos/Samples/sample-2-lake.png"
        );
        lan.run(&format!("add {lake}"))?;
        lan.run("wait thumbs 1")?;
        phone.start_principal("Ada")?;
        let reply = phone.link(&lan.address()?)?;
        let listed = eventually("the pasted node is listed as a peer", || {
            Ok(phone.snapshot()?.peers.iter().any(|peer| {
                peer.whose
                    == PeerWhose::Other {
                        name: "Grace".to_owned(),
                    }
            }))
        });
        let peers = phone.snapshot()?.peers;
        phone.close()?;
        lan.close()?;
        ensure(reply.starts_with("linked "), || {
            format!("link replied: {reply}")
        })?;
        listed.map_err(|error| format!("{error}: {peers:?}").into())
    }

    /// The iPad links the desktop it found nearby. From then on the desktop is listed once, as a
    /// linked peer that says what it runs on and whom it acts for, and Nearby leaves it out.
    #[test]
    fn a_linked_node_leaves_nearby() -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let phone = open_in(dir.path(), "iPad", NetworkMode::Lan)?;
        let label = lan_label(dir.path(), "home-box");
        let desktop = open_in(dir.path(), &label, NetworkMode::Lan)?;
        desktop.start_principal("Trevor")?;
        let near = |phone: &PhoneNode| -> Result<Option<u32>, PhotosError> {
            Ok(phone
                .nearby()?
                .into_iter()
                .find(|node| node.name == label)
                .map(|node| node.number))
        };
        eventually("the phone finds the desktop nearby", || {
            Ok(near(&phone)?.is_some())
        })?;
        let number = near(&phone)?.ok_or_else(|| format!("{label} left nearby"))?;
        phone.link(&number.to_string())?;
        eventually("the desktop says whom it acts for", || {
            Ok(phone.snapshot()?.peers.iter().any(|peer| {
                peer.whose
                    == PeerWhose::Other {
                        name: "Trevor".to_owned(),
                    }
            }))
        })?;
        let linked = phone.snapshot()?;
        let still_near = phone.nearby()?;
        let reply = phone.run("nearby")?;
        phone.close()?;
        desktop.close()?;

        ensure(linked.peers.len() == 1, || {
            format!("the desktop is linked once: {:?}", linked.peers)
        })?;
        ensure(
            linked
                .peers
                .iter()
                .all(|peer| peer.hostname.is_some() && peer.model.is_some()),
            || {
                format!(
                    "the linked desktop says what it runs on: {:?}",
                    linked.peers
                )
            },
        )?;
        ensure(still_near.iter().all(|node| node.name != label), || {
            format!("a linked node is not offered nearby: {still_near:?}")
        })?;
        ensure(!reply.contains(&label), || {
            format!("`nearby` leaves out a linked node: {reply}")
        })?;
        Ok(())
    }

    /// What the iPad holds from a desktop that made an album before principals existed and whose
    /// data is since gone: such an album is served to nobody now, so the copy is made as it was
    /// then, by handing the album's walk across directly.
    fn copied_from_a_gone_node(dir: &std::path::Path) -> Result<String, PhotosError> {
        use myko_photos_core::Album;
        let runtime = tokio::runtime::Runtime::new().map_err(|error| error.to_string())?;
        runtime.block_on(async {
            let old = myko_photos_harness::PhotoNode::open(
                Device::HomeBox,
                None,
                &dir.join("old-desktop"),
                myko_photos_harness::Network::Loopback,
            )
            .await?;
            let album = AlbumId::from("from-the-old-mac");
            old.create_album(&album, "From the mac")?;
            for (photo, bytes) in [
                ("old-red", png([200, 30, 30])?),
                ("old-blue", png([30, 30, 200])?),
            ] {
                old.add_photo(&album, &PhotoId::from(photo), (8, 6), &bytes)
                    .await?;
            }
            let ipad = myko_photos_harness::PhotoNode::open(
                Device::Phone,
                None,
                &dir.join("iPad").join("mesh").join(Device::Phone.name()),
                myko_photos_harness::Network::Loopback,
            )
            .await?;
            let batch = old
                .node
                .node()
                .export_walk(&myko_federation::Walk::from::<Album>(&album), None)
                .map_err(|error| error.to_string())?;
            ipad.node
                .node()
                .ingest_walk_batch(batch)
                .map_err(|error| error.to_string())?;
            ipad.node.node().settle();
            ipad.close().await?;
            old.close().await?;
            std::fs::remove_dir_all(dir.join("old-desktop")).map_err(|error| error.to_string())?;
            Ok::<_, PhotosError>(album.to_string())
        })
    }

    /// The iPad kept an album from a desktop that acted for nobody and whose data is since gone.
    /// It then joins Trevor, whose new desktop has an album of the same title. The two rows say
    /// whose each is and where its photos are, so they no longer look like one album twice.
    #[test]
    fn two_albums_of_one_title_say_whose_they_are_and_where_their_photos_are()
    -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let orphan = copied_from_a_gone_node(dir.path())?;
        let phone = open_in(dir.path(), "iPad", NetworkMode::Loopback)?;
        phone.watch(&orphan)?;

        let desktop = open_in(dir.path(), "home-box", NetworkMode::Loopback)?;
        desktop.start_principal("Trevor")?;
        let current = album_id(&desktop.run("album new From the mac")?)?;
        desktop.add_photo("green.png".to_owned(), png([30, 200, 30])?)?;
        desktop.add_photo("grey.png".to_owned(), png([90, 90, 90])?)?;
        phone.join_through(&desktop.address()?)?;
        desktop.vouch(&phone.address()?)?;
        eventually("the iPad lists Trevor's album beside the old one", || {
            let seen = phone.snapshot()?;
            Ok(seen.me.is_some_and(|me| me.name == "Trevor")
                && seen.albums.iter().any(|album| album.id == current))
        })?;
        let listed = phone.snapshot()?;
        let reply = phone.run("ls")?;
        phone.close()?;
        desktop.close()?;

        let row = |id: &str| {
            listed
                .albums
                .iter()
                .find(|album| album.id == id)
                .map(|album| (album.title.clone(), album.whose.clone(), album.keeping))
        };
        ensure(
            row(&orphan)
                == Some((
                    "From the mac".to_owned(),
                    AlbumWhose::NoOwner,
                    AlbumKeeping::Kept { photos: 2 },
                )),
            || format!("the old album has no owner and is kept: {:?}", row(&orphan)),
        )?;
        ensure(
            row(&current)
                == Some((
                    "From the mac".to_owned(),
                    AlbumWhose::Mine,
                    AlbumKeeping::ListedOnly,
                )),
            || {
                format!(
                    "Trevor's album is the iPad's, listed only: {:?}",
                    row(&current)
                )
            },
        )?;
        ensure(
            reply.contains("no-owner kept 2") && reply.contains("yours listed-only"),
            || format!("`ls` says the same: {reply}"),
        )?;
        Ok(())
    }

    /// A peer goes by the name `peers` shows for it, and two of one name are refused.
    #[test]
    fn a_peer_is_named_as_peers_shows_it() -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let desktop = open_in(dir.path(), "home-box", NetworkMode::Loopback)?;
        let tablet = open_in(dir.path(), "iPad", NetworkMode::Loopback)?;
        let second = open_in(&dir.path().join("second"), "iPad", NetworkMode::Loopback)?;
        desktop.start_principal("Trevor")?;
        for node in [&tablet, &second] {
            node.join_through(&desktop.address()?)?;
        }
        desktop.vouch(&tablet.address()?)?;
        eventually("the desktop names the tablet", || {
            Ok(desktop.run("peers")?.starts_with("iPad "))
        })?;
        let named = desktop.run("vouch iPad");
        let by_name_on_tablet = tablet.run("unlink home-box");
        desktop.vouch(&second.address()?)?;
        eventually("the desktop names both", || {
            Ok(desktop.run("peers")?.matches("iPad ").count() == 2)
        })?;
        let ambiguous = desktop.run("unvouch ipad");
        tablet.close()?;
        second.close()?;
        desktop.close()?;
        ensure(named.is_ok(), || format!("{named:?}"))?;
        ensure(by_name_on_tablet.is_ok(), || {
            format!("{by_name_on_tablet:?}")
        })?;
        ensure(
            matches!(&ambiguous, Err(PhotosError::Failed { message })
                if message.starts_with("2 peers are called ipad")),
            || format!("{ambiguous:?}"),
        )?;
        Ok(())
    }

    fn membership_of(
        node: &PhoneNode,
        name: &str,
    ) -> Result<Option<OwnNodeMembership>, PhotosError> {
        Ok(node
            .snapshot()?
            .nodes
            .into_iter()
            .find(|row| row.name == name || row.short_id == name)
            .map(|row| row.membership))
    }

    fn joined_count(node: &PhoneNode) -> Result<usize, PhotosError> {
        Ok(node
            .snapshot()?
            .nodes
            .iter()
            .filter(|row| row.membership == OwnNodeMembership::Joined)
            .count())
    }

    /// The desktop says the iPad is Trevor's before the iPad has linked anything. The desktop
    /// lists it as waiting to accept and does not count it; the iPad shows the desktop's word
    /// and, once accepted, is Trevor's, and the desktop counts it.
    #[test]
    fn the_desktop_vouches_first_and_the_ipad_accepts_from_the_prompt() -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let desktop = open_in(dir.path(), "home-box", NetworkMode::Loopback)?;
        let ipad = open_in(dir.path(), "iPad", NetworkMode::Loopback)?;
        desktop.start_principal("Trevor")?;
        desktop.vouch(&ipad.address()?)?;
        let ipad_short = desktop
            .snapshot()?
            .peers
            .first()
            .map(|peer| peer.short_id.clone())
            .ok_or_else(|| "the desktop links the iPad".to_owned())?;
        let waiting = desktop.snapshot()?;
        ensure(
            membership_of(&desktop, &ipad_short)? == Some(OwnNodeMembership::WaitingToAccept),
            || format!("the desktop lists the iPad as waiting: {:?}", waiting.nodes),
        )?;
        ensure(joined_count(&desktop)? == 1, || {
            "a device that has not accepted is not counted".to_owned()
        })?;
        ensure(
            waiting.peers.first().map(|peer| &peer.whose) == Some(&PeerWhose::WaitingToAccept),
            || format!("{:?}", waiting.peers),
        )?;

        eventually("the iPad shows the desktop's word", || {
            Ok(!ipad.snapshot()?.vouched_for_me.is_empty())
        })?;
        let prompt = ipad.snapshot()?;
        let word = prompt
            .vouched_for_me
            .first()
            .cloned()
            .ok_or_else(|| "no prompt".to_owned())?;
        ensure(
            word.name == "home-box" && word.principal.as_deref() == Some("Trevor"),
            || format!("{word:?}"),
        )?;
        ensure(prompt.me.is_none(), || "a prompt is not a yes".to_owned())?;

        ipad.accept_vouch(&word.peer)?;
        eventually("the iPad is Trevor's", || {
            Ok(ipad.snapshot()?.me.is_some_and(|me| me.name == "Trevor"))
        })?;
        eventually("the desktop counts the iPad", || {
            Ok(
                membership_of(&desktop, "iPad")? == Some(OwnNodeMembership::Joined)
                    && joined_count(&desktop)? == 2,
            )
        })?;
        ensure(ipad.snapshot()?.vouched_for_me.is_empty(), || {
            "the prompt is gone once answered".to_owned()
        })?;
        ipad.close()?;
        desktop.close()?;
        Ok(())
    }

    #[test]
    fn saying_no_leaves_the_ipad_nobodys_and_the_desktop_waiting() -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let desktop = open_in(dir.path(), "home-box", NetworkMode::Loopback)?;
        let ipad = open_in(dir.path(), "iPad", NetworkMode::Loopback)?;
        desktop.start_principal("Trevor")?;
        desktop.vouch(&ipad.address()?)?;
        eventually("the iPad shows the desktop's word", || {
            Ok(!ipad.snapshot()?.vouched_for_me.is_empty())
        })?;
        let peer = ipad
            .snapshot()?
            .vouched_for_me
            .first()
            .map(|word| word.peer.clone())
            .ok_or_else(|| "no prompt".to_owned())?;
        ipad.decline_vouch(&peer)?;
        std::thread::sleep(Duration::from_millis(500));
        let after = ipad.snapshot()?;
        ensure(
            after.vouched_for_me.is_empty() && after.me.is_none(),
            || format!("{after:?}"),
        )?;
        ensure(joined_count(&desktop)? == 1, || {
            "the desktop still does not count the iPad".to_owned()
        })?;
        ipad.close()?;
        desktop.close()?;
        Ok(())
    }

    /// The iPad picks the desktop, sees whose it is, says yes, and the desktop sees it asking.
    #[test]
    fn the_ipad_asks_first_and_the_desktop_sees_it_asking() -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let desktop = open_in(dir.path(), "home-box", NetworkMode::Loopback)?;
        let ipad = open_in(dir.path(), "iPad", NetworkMode::Loopback)?;
        desktop.start_principal("Trevor")?;
        ipad.pick(&desktop.address()?)?;
        eventually("the iPad learns whose the desktop is", || {
            Ok(matches!(ipad.snapshot()?.joining,
                JoinState::Considering { node: PickedNode { principal: Some(ref name), .. } } if name == "Trevor"))
        })?;
        ensure(desktop.snapshot()?.asking.is_empty(), || {
            "picking asks nothing yet".to_owned()
        })?;
        ipad.ask_picked()?;
        ensure(waiting_on(&ipad.snapshot()?.joining).is_some(), || {
            "after yes the iPad waits on the picked desktop".to_owned()
        })?;
        eventually("the desktop sees the iPad asking", || {
            Ok(desktop
                .snapshot()?
                .asking
                .iter()
                .any(|asker| asker.name == "iPad"))
        })?;
        let asker = desktop
            .snapshot()?
            .asking
            .first()
            .map(|asker| asker.peer.clone())
            .ok_or_else(|| "no asker".to_owned())?;
        desktop.vouch(&asker)?;
        eventually("the iPad is Trevor's", || {
            Ok(ipad.snapshot()?.me.is_some_and(|me| me.name == "Trevor"))
        })?;
        eventually(
            "the desktop counts it and no longer shows it asking",
            || {
                let seen = desktop.snapshot()?;
                Ok(seen.asking.is_empty() && joined_count(&desktop)? == 2)
            },
        )?;
        ipad.close()?;
        desktop.close()?;
        Ok(())
    }

    #[test]
    fn bad_names_are_refused() {
        let dir = tempfile::tempdir().map_err(|error| error.to_string());
        assert!(dir.is_ok());
        let Ok(dir) = dir else { return };
        let phone = PhoneNode::open(
            NodeCast::Phone,
            dir.path().join("mesh").display().to_string(),
            dir.path().join("photos").display().to_string(),
            NetworkMode::Loopback,
            "phone".to_owned(),
            None,
        );
        assert!(phone.is_ok(), "{:?}", phone.as_ref().err());
        let Ok(phone) = phone else { return };
        assert!(phone.link("phone").is_err(), "a node cannot link itself");
        assert!(phone.link("myko1:nope").is_err());
        assert!(phone.share("missing", "laptop", ShareMode::Watch).is_err());
        assert!(phone.close().is_ok());
        assert!(matches!(phone.watch("a"), Err(PhotosError::Closed)));
    }

    /// Grace shares her album with Ada. Once Ada's device watches it, the row says it is Grace's,
    /// shared with Ada: the album came from a principal, so it is not a copy nobody owns.
    #[test]
    fn an_album_another_principal_shared_reads_as_theirs() -> Result<(), PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let ada = open_in(dir.path(), "ada", NetworkMode::Loopback)?;
        let grace = open_in(dir.path(), "grace", NetworkMode::Loopback)?;
        ada.start_principal("Ada")?;
        grace.start_principal("Grace")?;
        let garden = album_id(&grace.run("album new Garden")?)?;
        grace.add_photo("green.png".to_owned(), png([30, 200, 30])?)?;
        ada.link(&grace.address()?)?;
        grace.share(&garden, &ada.address()?, ShareMode::Watch)?;
        eventually("Ada is offered Grace's album", || {
            Ok(ada
                .snapshot()?
                .offered
                .iter()
                .any(|offer| offer.album_id == garden))
        })?;
        ada.watch(&garden)?;
        eventually("Grace's photo reaches Ada", || {
            Ok(ada
                .snapshot()?
                .albums
                .iter()
                .any(|album| album.id == garden && album.photos.len() == 1))
        })?;
        let whose = ada
            .snapshot()?
            .albums
            .into_iter()
            .find(|album| album.id == garden)
            .map(|album| album.whose);
        ada.close()?;
        grace.close()?;
        ensure(
            whose
                == Some(AlbumWhose::Other {
                    name: "Grace".to_owned(),
                }),
            || format!("Grace's shared album reads as {whose:?} on Ada's device"),
        )
    }
}
