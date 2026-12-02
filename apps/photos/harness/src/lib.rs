//! In-process mesh of photo-library nodes for federation integration tests.
//!
//! Each node is a real `myko_node::NodeRuntime` with its own Redb journal and an Iroh
//! endpoint, opened with every entity, edge, command, view and work the binary
//! links. A node holds only what it watches: it links to places that may hold
//! things, watches walks from albums, and serves an album only to principals
//! it shared that album with. Every read is a view.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    time::Duration,
};

use base64::Engine as _;
pub use myko::entities::principal::{PrincipalId, SlipStanding};
use myko::{
    MykoApplication, MykoItem as _,
    entities::{
        node::{Node, NodeConnection, NodeKey},
        principal::{OWNS, Principal, Slip, SlipId},
    },
    view::{TypedViewCellMap, ViewParams},
};
pub use myko_federation::PermissionRole;
use myko_federation::{
    AccessPolicy, DenyAllAccessPolicy, MykoCommand, MykoCommandContract, NodeId, Walk,
    entry::EntityRef,
};
pub use myko_node::blobs::{Blob, BlobError, BlobFetch, BlobHash, BlobRef, Blobs, Fetching, Held};
use myko_node::{
    Adopt, AnswerJoinNotice, ConfigureLanDiscovery, CreatePrincipal, EndpointId, EntityGrant,
    Grant, LanPresence, Link, NativeNodeDescriptor, NearbyNodesView, NodeProfile, NodeRuntime,
    RemoveGrant, RemoveSlip, RenameNode, Standing, Unlink, Unwatch, Vouch, WalkSyncStatus, Watch,
    WatchedWalk, WorkTally, node_key, peer_id, slip_walk,
};
pub use myko_node::{
    Heard, JoinAnswer, JoinNotice, LanDiscoveryStatus, NoticeAnswer, WorkError, WorkPace,
};
pub use myko_photos_core as core;
use myko_photos_core::{
    AddPhoto, Album, AlbumId, CreateAlbum, MakeThumbnail, Photo, PhotoId, RecordThumbnail,
    THUMBNAIL_FITS, Thumbnail, ThumbnailId,
};
pub use myko_photos_core::{Capacity, Device};

/// The media type photos and thumbnails are stored as.
pub const JPEG: &str = "image/jpeg";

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

/// The principal a node acts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Me {
    pub principal: PrincipalId,
    /// What the principal is called, once its record is held.
    pub name: String,
    pub role: PermissionRole,
}

/// Whether a node has asked to be vouched for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinRequest {
    NotAsked,
    /// It watches its own slip on every linked node, so any of them that vouches for it is heard.
    Asked,
}

/// One node in the list of the principal this node acts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnNode {
    pub key: NodeKey,
    /// The name the node gave itself, once its record arrives.
    pub name: Option<String>,
    pub role: PermissionRole,
    pub standing: SlipStanding,
}

/// An album another principal gave the principal this node acts for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Given {
    pub album: AlbumId,
    /// What the giver called the album when it gave it.
    pub title: String,
    pub from: PrincipalId,
    pub from_name: String,
    pub role: PermissionRole,
}

/// One running photo node.
pub struct PhotoNode {
    pub device: Device,
    pub node: NodeRuntime,
    /// The runtime the node was opened on, which reads of its blob store wait on.
    runtime: tokio::runtime::Handle,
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
        Ok(Self {
            device,
            node,
            runtime: tokio::runtime::Handle::current(),
        })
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

    /// The principal this node acts for, if it carries a slip.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn me(&self) -> Result<Option<Me>, String> {
        let Some(slip) = self.node.slip().map_err(|error| error.to_string())? else {
            return Ok(None);
        };
        Ok(Some(Me {
            name: self.principal_name(&slip.principal)?,
            principal: slip.principal.clone(),
            role: slip.role,
        }))
    }

    /// The principal this node acts for; shares name a principal.
    ///
    /// # Errors
    ///
    /// Returns an error if this node acts for nobody.
    pub fn principal(&self) -> Result<PrincipalId, String> {
        self.me()?
            .map(|me| me.principal)
            .ok_or_else(|| format!("{} acts for nobody yet", self.device))
    }

    fn principal_name(&self, principal: &PrincipalId) -> Result<String, String> {
        Ok(self
            .node
            .node()
            .entity::<Principal>(principal)
            .map_err(|error| error.to_string())?
            .map_or_else(String::new, |principal| principal.name.clone()))
    }

    /// Starts a principal on this node, which then acts for it, and gives it what the node
    /// made before it acted for anyone.
    ///
    /// # Errors
    ///
    /// Returns an error if the node already acts for a principal.
    pub fn start_principal(&self, name: &str) -> Result<PrincipalId, String> {
        let principal = PrincipalId::from(uuid::Uuid::new_v4().simple().to_string());
        self.run(CreatePrincipal {
            principal: principal.clone(),
            name: name.to_owned(),
            label: None,
        })?;
        self.adopt()?;
        Ok(principal)
    }

    /// Asks to be told when a linked node vouches for this one.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn ask_to_join(&self) -> Result<(), String> {
        self.run(Watch {
            walk: slip_walk(&self.key()),
        })
        .map(drop)
    }

    /// Whether this node has asked to join, which it keeps asking every linked node until a
    /// slip for it arrives.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn join_request(&self) -> Result<JoinRequest, String> {
        let walk = slip_walk(&self.key());
        let asked = self
            .node
            .node()
            .entities::<WatchedWalk>()
            .map_err(|error| error.to_string())?
            .snapshot()
            .into_iter()
            .any(|(_, watched)| watched.walk == walk);
        Ok(if asked {
            JoinRequest::Asked
        } else {
            JoinRequest::NotAsked
        })
    }

    /// Says a linked node is another node of the principal this one acts for.
    ///
    /// # Errors
    ///
    /// Returns an error if this node acts for nobody or does not link that node.
    pub fn vouch(&self, node: EndpointId) -> Result<(), String> {
        self.run(Vouch {
            node: node_key(node),
            role: PermissionRole::Full,
        })
        .map(drop)
    }

    /// What callers told this node about joining: nodes that vouched for it, and nodes that
    /// ask this one to vouch for them. Each is a claim nobody signed.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn join_notices(&self) -> Result<Vec<Arc<JoinNotice>>, String> {
        Ok(self
            .node
            .node()
            .entities::<JoinNotice>()
            .map_err(|error| error.to_string())?
            .snapshot()
            .into_iter()
            .map(|(_, notice)| notice)
            .collect())
    }

    /// Answers a notice: accepting links its node and, for a vouch, asks for the slip.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn answer_notice(&self, node: EndpointId, answer: JoinAnswer) -> Result<(), String> {
        self.run(AnswerJoinNotice {
            node: node_key(node),
            answer,
        })
    }

    /// Removes a node from the principal this one acts for.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn remove_node(&self, node: &NodeKey) -> Result<(), String> {
        self.run(RemoveSlip { node: node.clone() })
    }

    /// Gives the principal this node acts for the albums and photos this node made with no
    /// owner. Does nothing on a node that acts for nobody, and nothing the second time.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read or the command fails.
    pub fn adopt(&self) -> Result<usize, String> {
        if !matches!(self.me()?, Some(me) if me.role == PermissionRole::Full) {
            return Ok(0);
        }
        let mut things = self
            .node
            .ownerless::<Album>()
            .map_err(|error| error.to_string())?;
        things.extend(
            self.node
                .ownerless::<Photo>()
                .map_err(|error| error.to_string())?,
        );
        let adopted = things.len();
        if adopted > 0 {
            self.run(Adopt { things })?;
        }
        Ok(adopted)
    }

    /// The principal that owns each album this node holds an owner for, and what it is called.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn album_owners(&self) -> Result<BTreeMap<AlbumId, (PrincipalId, String)>, String> {
        let owners: Vec<(AlbumId, PrincipalId)> =
            self.node
                .node()
                .read_entities(|held| {
                    held.subjects()
                        .filter_map(|subject| match subject {
                            myko_federation::Subject::Entity(entity)
                                if entity.ty == Album::TYPE_NAME =>
                            {
                                held.reaching(entity, &OWNS).next().map(|owner| {
                                    (
                                        AlbumId::from(entity.id.as_ref()),
                                        PrincipalId::from(owner.id.as_ref()),
                                    )
                                })
                            }
                            myko_federation::Subject::Entity(_)
                            | myko_federation::Subject::Edge(_) => None,
                        })
                        .collect()
                })
                .map_err(|error| error.to_string())?;
        owners
            .into_iter()
            .map(|(album, principal)| {
                let name = self.principal_name(&principal)?;
                Ok((album, (principal, name)))
            })
            .collect()
    }

    /// The albums this node made before it acted for anyone, which have no owner yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn albums_made_here_without_owner(&self) -> Result<BTreeSet<AlbumId>, String> {
        Ok(self
            .node
            .ownerless::<Album>()
            .map_err(|error| error.to_string())?
            .into_iter()
            .map(|entity| AlbumId::from(entity.id.as_ref()))
            .collect())
    }

    /// The principal a linked node says it acts for, and what it is called.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn acts_for(&self, node: EndpointId) -> Result<Option<(PrincipalId, String)>, String> {
        let slip = self
            .node
            .node()
            .entity::<Slip>(&SlipId::from(node_key(node).as_ref()))
            .map_err(|error| error.to_string())?;
        slip.as_deref()
            .and_then(Slip::acting_for)
            .map(|principal| Ok((principal.clone(), self.principal_name(principal)?)))
            .transpose()
    }

    /// Every node of the principal this node acts for, this one included, by name.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn own_nodes(&self) -> Result<Vec<OwnNode>, String> {
        let Some(me) = self.me()? else {
            return Ok(Vec::new());
        };
        let nodes = self
            .node
            .node()
            .entities::<Node>()
            .map_err(|error| error.to_string())?;
        let mut own: Vec<OwnNode> = self
            .node
            .node()
            .entities::<Slip>()
            .map_err(|error| error.to_string())?
            .snapshot()
            .into_iter()
            .filter(|(_, slip)| slip.principal == me.principal)
            .map(|(_, slip)| OwnNode {
                name: nodes
                    .get_value(&Arc::<str>::from(slip.node().as_ref()))
                    .map(|node| node.name.clone()),
                key: slip.node(),
                role: slip.role,
                standing: slip.standing,
            })
            .collect();
        own.sort_by(|a, b| (&a.name, &a.key).cmp(&(&b.name, &b.key)));
        Ok(own)
    }

    /// The albums other principals gave the principal this node acts for, held or not.
    ///
    /// # Errors
    ///
    /// Returns an error if the node's entities cannot be read.
    pub fn given(&self) -> Result<Vec<Given>, String> {
        let Some(me) = self.me()? else {
            return Ok(Vec::new());
        };
        let mut given: Vec<Given> = self
            .node
            .node()
            .entities::<EntityGrant>()
            .map_err(|error| error.to_string())?
            .snapshot()
            .into_iter()
            .filter_map(|(_, grant)| {
                let (Standing::Given(role), Some(notice)) = (grant.standing, &grant.notice) else {
                    return None;
                };
                (grant.grantee == me.principal && grant.start.ty == Album::TYPE_NAME).then(|| {
                    Given {
                        album: AlbumId::from(grant.start.id.as_ref()),
                        title: notice.what.clone(),
                        from: notice.from.clone(),
                        from_name: notice.from_name.clone(),
                        role,
                    }
                })
            })
            .collect();
        given.sort_by(|a, b| (&a.title, &a.album).cmp(&(&b.title, &b.album)));
        Ok(given)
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

    /// Stores a photo's original in this node's blob store and adds the photo to an album.
    ///
    /// # Errors
    ///
    /// Returns the store or command error.
    pub async fn add_photo(
        &self,
        album: &AlbumId,
        photo: &PhotoId,
        size: (u32, u32),
        original: &[u8],
    ) -> Result<Blob, String> {
        self.add_photo_captioned(album, photo, String::new(), size, original)
            .await
    }

    /// [`Self::add_photo`] with a caption.
    ///
    /// # Errors
    ///
    /// Returns the store or command error.
    pub async fn add_photo_captioned(
        &self,
        album: &AlbumId,
        photo: &PhotoId,
        caption: String,
        (width, height): (u32, u32),
        original: &[u8],
    ) -> Result<Blob, String> {
        let original = self
            .blobs()
            .add(original.to_vec(), JPEG)
            .await
            .map_err(|error| error.to_string())?;
        self.run(AddPhoto {
            album: album.clone(),
            photo: photo.clone(),
            caption,
            width,
            height,
            original: original.clone(),
        })?;
        Ok(original)
    }

    /// This node's blobs.
    #[must_use]
    pub const fn blobs(&self) -> &Blobs {
        self.node.blobs()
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

    /// Lets another principal follow `album` from every node that holds it, and tells that
    /// principal's nodes so. The grant is saved in the album, so whoever copies it serves by it.
    ///
    /// # Errors
    ///
    /// Returns the command error.
    pub fn share(
        &self,
        album: &AlbumId,
        with: PrincipalId,
        role: PermissionRole,
    ) -> Result<(), String> {
        let title = self
            .node
            .node()
            .entity::<Album>(album)
            .map_err(|error| error.to_string())?
            .map_or_else(String::new, |album| album.title.clone());
        self.run(Grant {
            start: album_ref(album),
            grantee: with,
            role,
            what: title,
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

    /// A photo's original as this node holds it, or `None` while the photo or any of its bytes is
    /// missing here.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    pub fn original(&self, photo: &PhotoId) -> Result<Option<Vec<u8>>, String> {
        let Some(photo) = self
            .node
            .node()
            .entity::<Photo>(photo)
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        self.held(&photo.original)
    }

    /// A photo's thumbnail image as this node holds it, or `None`.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    pub fn thumbnail(&self, photo: &PhotoId) -> Result<Option<Vec<u8>>, String> {
        let Some(thumbnail) = self
            .node
            .node()
            .entity::<Thumbnail>(&ThumbnailId::from(photo.as_ref()))
            .map_err(|error| error.to_string())?
        else {
            return Ok(None);
        };
        self.held(&thumbnail.image)
    }

    /// The bytes of a blob this node holds whole, or `None`.
    ///
    /// It waits on the store, so call it from a blocking thread, a multi-threaded runtime, or
    /// outside any runtime.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    pub fn held(&self, blob: &Blob) -> Result<Option<Vec<u8>>, String> {
        Ok(self
            .wait(self.blobs().read(blob))?
            .map_err(|error| error.to_string())?
            .map(|bytes| bytes.to_vec()))
    }

    /// What this node holds of a blob. It waits on the store as [`Self::held`] does.
    ///
    /// # Errors
    ///
    /// Returns an error if the store cannot be read.
    pub fn holding(&self, blob: &Blob) -> Result<Held, String> {
        self.wait(self.blobs().held(blob))?
            .map_err(|error| error.to_string())
    }

    fn wait<T>(&self, future: impl std::future::Future<Output = T>) -> Result<T, String> {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                Ok(tokio::task::block_in_place(|| handle.block_on(future)))
            }
            Ok(_) => Err("blob reads need a multi-threaded runtime".to_owned()),
            Err(_) => Ok(self.runtime.block_on(future)),
        }
    }

    /// Starts fetching a photo's original, if this node holds the photo and nothing is fetching
    /// it already, from any thread.
    pub fn start_fetching_original(&self, photo: &PhotoId) {
        let _entered = self.runtime.enter();
        let _started = self.fetch_original(photo);
    }

    /// Fetches a photo's original from linked nodes unless this node holds it, sharing a fetch
    /// already running, with its progress.
    ///
    /// # Errors
    ///
    /// Returns [`BlobError::NotNamed`] when this node holds no such photo.
    pub fn fetch_original(&self, photo: &PhotoId) -> Result<BlobFetch, BlobError> {
        self.blobs()
            .fetch(&BlobRef::new::<Photo>(photo, Photo::ORIGINAL))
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
        make: impl Fn(&Photo, &[u8]) -> Result<Vec<u8>, WorkError> + Send + Sync + 'static,
    ) -> Result<(), String> {
        let blobs = self.blobs().clone();
        let runtime = tokio::runtime::Handle::current();
        self.node
            .perform_at::<MakeThumbnail, _>(pace, move |photo, _| {
                // NOTE(ts): work runs on a blocking thread, so it may wait on the store here; a
                // node that cannot get the original leaves the photo to the next in line.
                let original = runtime
                    .block_on(blobs.get::<Photo>(&photo.id, Photo::ORIGINAL))
                    .map_err(|error| WorkError::new(error.to_string()))?;
                let image = make(&photo, &original)?;
                let image = runtime
                    .block_on(blobs.add(image, JPEG))
                    .map_err(|error| WorkError::new(error.to_string()))?;
                Ok(RecordThumbnail {
                    image,
                    fits: THUMBNAIL_FITS,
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

/// The running cast on loopback, each node with its own journal under one temp directory.
///
/// [`Self::start`] makes every device a principal of its own, so each is a friend of the
/// others. [`Self::household`] makes them nodes of one principal.
pub struct Mesh {
    nodes: BTreeMap<Device, PhotoNode>,
    // NOTE(ts): declared after the nodes so journals outlive them.
    dir: tempfile::TempDir,
}

impl Mesh {
    /// Starts the given devices, each acting for a principal of its own. None of them links,
    /// watches or shares anything yet.
    ///
    /// # Errors
    ///
    /// Returns an error if a temp directory or node cannot be opened.
    pub async fn start(devices: &[Device]) -> Result<Self, String> {
        let mesh = Self::bare(devices).await?;
        for &device in devices {
            mesh.get(device)?.start_principal(device.name())?;
        }
        Ok(mesh)
    }

    /// Starts the given devices as nodes of one principal: the first starts it, and vouches
    /// for each of the others, which links it and asks. Nothing else is linked or watched.
    ///
    /// # Errors
    ///
    /// Returns an error if a node cannot be opened or does not take its slip.
    pub async fn household(devices: &[Device]) -> Result<Self, String> {
        let mesh = Self::bare(devices).await?;
        let Some((&first, rest)) = devices.split_first() else {
            return Ok(mesh);
        };
        let principal = mesh.get(first)?.start_principal("household")?;
        for &device in rest {
            mesh.join(device, first)?;
        }
        mesh.on_all(devices, "every device acts for the household", |node| {
            Ok(node.me()?.is_some_and(|me| me.principal == principal))
        })
        .await?;
        Ok(mesh)
    }

    /// Makes `new` a node of the principal `existing` acts for: they link each other, the new
    /// one asks, and the existing one vouches.
    ///
    /// # Errors
    ///
    /// Returns an error if either device is not running or a command is refused.
    pub fn join(&self, new: Device, existing: Device) -> Result<(), String> {
        self.link(new, existing)?;
        self.link(existing, new)?;
        self.get(new)?.ask_to_join()?;
        self.get(existing)?.vouch(self.get(new)?.node.address().id)
    }

    /// Starts the given devices acting for nobody.
    ///
    /// # Errors
    ///
    /// Returns an error if a temp directory or node cannot be opened.
    pub async fn bare(devices: &[Device]) -> Result<Self, String> {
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

    /// `owner` lets the principal `with` acts for follow `album` from every node that holds it.
    ///
    /// # Errors
    ///
    /// Returns an error if either device is not running or the share fails.
    pub fn share(
        &self,
        owner: Device,
        album: &AlbumId,
        with: Device,
        role: PermissionRole,
    ) -> Result<(), String> {
        self.get(owner)?
            .share(album, self.get(with)?.principal()?, role)
    }

    /// `owner` takes back what it shared of `album` with `with`.
    ///
    /// # Errors
    ///
    /// Returns an error if either device is not running or the command fails.
    pub fn unshare(&self, owner: Device, album: &AlbumId, with: Device) -> Result<(), String> {
        self.get(owner)?
            .unshare(album, self.get(with)?.principal()?)
    }

    /// Every device in `circle` links every other and watches `album`, so whatever any of them
    /// writes into it reaches all of them: a node receives only from places it linked, and only
    /// what it watches. Devices of the owner's principal need nothing more. `owner` shares the
    /// album, for everything, with each other principal in the circle, once.
    ///
    /// # Errors
    ///
    /// Returns the first device or command error.
    pub fn gather(&self, owner: Device, album: &AlbumId, circle: &[Device]) -> Result<(), String> {
        let own = self.get(owner)?.principal()?;
        let mut others = Vec::new();
        for &device in circle {
            let principal = self.get(device)?.principal()?;
            if principal != own && !others.contains(&principal) {
                others.push(principal);
            }
        }
        for principal in others {
            self.get(owner)?
                .share(album, principal, PermissionRole::Full)?;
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
