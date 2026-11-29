//! One durable photo node on disk, and every operation a person or script can ask of it.

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use myko_node::{NativeNodeDescriptor, Peer};
use myko_photos_core::{
    AddPhoto, Album, AlbumId, Copying, CreateAlbum, Device, OriginalChunk, OriginalChunkId, Photo,
    PhotoId, RecordThumbnail, SetCaption, SetFavorite, Thumbnail, chunk_id,
    photos_missing_thumbnails, reassemble,
};
use myko_photos_harness::{Network, PhotoNode};

use crate::{
    command::{Command, Count, PeerName, PhotoSource},
    images,
};

const WAIT_LIMIT: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_millis(100);
const PHOTO_ID_LEN: usize = 12;
/// How long `whoami` waits in Lan mode for the endpoint to learn its relay before printing anyway.
const ADDRESS_SETTLE: Duration = Duration::from_secs(5);

/// Whether this node makes thumbnails on its own as photos arrive.
///
/// NOTE(ts): `Auto` stands in for the claims mechanism on the docs site, which is not built.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbMode {
    Manual,
    Auto,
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

/// Everything the screen shows, read from the node's local copy.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub albums: Vec<AlbumRow>,
    pub peers: Vec<PeerRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AlbumRow {
    pub album: Album,
    pub photos: Vec<PhotoRow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PhotoRow {
    pub photo: Photo,
    pub thumbnail: Option<Vec<u8>>,
    pub chunks_held: usize,
}

impl PhotoRow {
    #[must_use]
    pub const fn complete(&self) -> bool {
        self.chunks_held == self.photo.original.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRow {
    /// The device whose `.peer` file names this endpoint, or the endpoint id when none does.
    pub name: String,
    pub copying: Copying,
}

impl Snapshot {
    #[must_use]
    pub fn count(&self, what: Count) -> usize {
        let photos = self.albums.iter().flat_map(|album| &album.photos);
        match what {
            Count::Albums => self.albums.len(),
            Count::Photos => photos.count(),
            Count::Complete => photos.filter(|row| row.complete()).count(),
            Count::Thumbs => photos.filter(|row| row.thumbnail.is_some()).count(),
        }
    }

    fn photo(&self, id: &PhotoId) -> Option<&PhotoRow> {
        self.albums
            .iter()
            .flat_map(|album| &album.photos)
            .find(|row| &row.photo.id == id)
    }
}

/// What a command produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    Line(String),
    Quit,
}

pub struct App {
    pub device: Device,
    pub thumbs: ThumbMode,
    pub network: Network,
    mesh: MeshDir,
    photos_dir: PathBuf,
    node: PhotoNode,
    current_album: Option<AlbumId>,
    screen: std::sync::Mutex<ScreenCache>,
}

/// The albums last read from the node, and how far into its log that read reached.
///
/// NOTE(ts): reading albums replays the node's whole history, photo chunks included. The screen
/// refreshes several times a second, so it only rereads when the log has grown.
#[derive(Default)]
struct ScreenCache {
    read_through: Option<myko_federation::LogPosition>,
    albums: Option<Vec<AlbumRow>>,
}

impl App {
    /// Opens the device's node under the mesh dir, publishes its descriptor, and re-points remembered peers.
    ///
    /// # Errors
    ///
    /// Returns an error if the node cannot be opened or its descriptor cannot be written.
    pub async fn open(
        device: Device,
        mesh: MeshDir,
        photos_dir: PathBuf,
        thumbs: ThumbMode,
        network: Network,
        label: String,
    ) -> Result<Self, String> {
        fs::create_dir_all(&mesh.0).map_err(|error| error.to_string())?;
        // NOTE(ts): the screen role is not built. The TV stands in for it by
        // starting empty every time and deleting its copy when it quits.
        if device == Device::Tv {
            Self::forget_copy(&mesh)?;
        }
        let node = PhotoNode::open(device, &mesh.node_dir(device), network).await?;
        mesh.publish(device, &node.node.descriptor())?;
        if network == Network::Lan {
            node.enable_discovery(label).await?;
        }
        let app = Self {
            device,
            thumbs,
            network,
            mesh,
            photos_dir,
            node,
            current_album: None,
            screen: std::sync::Mutex::default(),
        };
        app.refresh_peer_addresses().await?;
        Ok(app)
    }

    /// Stops the node cleanly so the journal is closed before the process exits.
    ///
    /// # Errors
    ///
    /// Returns the node's shutdown error.
    pub async fn shutdown(self) -> Result<(), String> {
        let (device, mesh) = (self.device, self.mesh);
        self.node
            .node
            .shutdown()
            .await
            .map_err(|error| error.to_string())?;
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
                | Command::Thumbs
        );
        if self.device == Device::Tv && saves {
            return Err(
                "the tv only shows albums from the nodes it follows; it saves nothing".to_owned(),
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

    /// The framework restores remembered peers on reopen, but a loopback endpoint binds a fresh port each start.
    ///
    /// NOTE(ts): so a remembered peer's stored address goes stale when that peer restarts. Re-adding it from its
    /// current `.peer` file keeps the relationship; the copying switch is put back the way it was.
    ///
    /// # Errors
    ///
    /// Returns an error if the peer roster cannot be read or a peer cannot be re-added.
    pub async fn refresh_peer_addresses(&self) -> Result<(), String> {
        for peer in self.peer_items()? {
            let Some((_, descriptor)) = self.descriptor_for(&peer)? else {
                continue;
            };
            if descriptor.endpoint == peer.endpoint {
                continue;
            }
            let id = descriptor.endpoint.id;
            self.node.follow(descriptor).await?;
            if !peer.replication_enabled {
                self.node.set_copying(id, Copying::Off).await?;
            }
        }
        Ok(())
    }

    fn peer_items(&self) -> Result<Vec<Peer>, String> {
        let local = self.node.node_id();
        Ok(self
            .node
            .node
            .node()
            .project_items_from::<Peer>(Some(local))
            .map_err(|error| error.to_string())?
            .values()
            .cloned()
            .collect())
    }

    fn descriptor_for(
        &self,
        peer: &Peer,
    ) -> Result<Option<(Device, NativeNodeDescriptor)>, String> {
        for device in self.mesh.published(self.device) {
            if let Some(descriptor) = self.mesh.descriptor(device)?
                && descriptor.endpoint.id == peer.endpoint.id
            {
                return Ok(Some((device, descriptor)));
            }
        }
        Ok(None)
    }

    fn items<T: myko::MykoItem + Clone>(&self) -> Result<Vec<T>, String> {
        Ok(self
            .node
            .node
            .node()
            .project_items::<T>()
            .map_err(|error| error.to_string())?
            .values()
            .cloned()
            .collect())
    }

    /// Reads albums, photos, thumbnails, held chunks, and peers from this node's local copy.
    ///
    /// # Errors
    ///
    /// Returns an error if local state cannot be read.
    pub fn snapshot(&self) -> Result<Snapshot, String> {
        let albums = self.albums_if_changed()?;
        let mut peers = Vec::new();
        for peer in self.peer_items()? {
            let name = self.descriptor_for(&peer)?.map_or_else(
                || peer.endpoint.id.fmt_short().to_string(),
                |(device, _)| device.to_string(),
            );
            peers.push(PeerRow {
                name,
                copying: if peer.replication_enabled {
                    Copying::On
                } else {
                    Copying::Off
                },
            });
        }
        peers.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(Snapshot { albums, peers })
    }

    fn albums_if_changed(&self) -> Result<Vec<AlbumRow>, String> {
        let (read_through, cached) = {
            let screen = self
                .screen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (screen.read_through, screen.albums.clone())
        };
        let newer = self
            .node
            .node
            .node()
            .events_after(read_through)
            .map_err(|error| error.to_string())?;
        if let (Some(albums), true) = (cached, newer.is_empty()) {
            return Ok(albums);
        }
        let read_through = newer
            .last()
            .map_or(read_through, |last| Some(last.position));
        drop(newer);
        let albums = self.read_albums()?;
        let mut screen = self
            .screen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        screen.read_through = read_through;
        screen.albums = Some(albums.clone());
        drop(screen);
        Ok(albums)
    }

    fn read_albums(&self) -> Result<Vec<AlbumRow>, String> {
        let photos = self.items::<Photo>()?;
        let thumbnails = self.items::<Thumbnail>()?;
        let held: BTreeSet<OriginalChunkId> = self
            .items::<OriginalChunk>()?
            .into_iter()
            .map(|chunk| chunk.id)
            .collect();
        let mut albums: Vec<AlbumRow> = self
            .items::<Album>()?
            .into_iter()
            .map(|album| {
                let mut rows: Vec<PhotoRow> = photos
                    .iter()
                    .filter(|photo| photo.album_id == album.id)
                    .map(|photo| PhotoRow {
                        thumbnail: thumbnails
                            .iter()
                            .find(|thumb| thumb.photo_id == photo.id)
                            .map(|thumb| thumb.bytes.clone()),
                        chunks_held: photo
                            .original
                            .iter()
                            .filter(|id| held.contains(*id))
                            .count(),
                        photo: photo.clone(),
                    })
                    .collect();
                rows.sort_by(|a, b| {
                    a.photo
                        .caption
                        .cmp(&b.photo.caption)
                        .then(a.photo.id.cmp(&b.photo.id))
                });
                AlbumRow {
                    album,
                    photos: rows,
                }
            })
            .collect();
        albums.sort_by(|a, b| {
            a.album
                .title
                .cmp(&b.album.title)
                .then(a.album.id.cmp(&b.album.id))
        });
        Ok(albums)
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
                let album_id = AlbumId::from(uuid::Uuid::new_v4().simple().to_string());
                self.node
                    .exec(CreateAlbum {
                        album_id: album_id.clone(),
                        title: title.clone(),
                    })
                    .await?;
                self.current_album = Some(album_id.clone());
                format!("album {album_id} {title:?}")
            }
            Command::UseAlbum(album_id) => {
                if !self
                    .snapshot()?
                    .albums
                    .iter()
                    .any(|row| row.album.id == album_id)
                {
                    return Err(format!("no album {album_id} on this node"));
                }
                self.current_album = Some(album_id.clone());
                format!("using album {album_id}")
            }
            Command::Add(source) => self.add(source).await?,
            Command::Caption { photo, text } => {
                let snapshot = self.snapshot()?;
                let row = snapshot
                    .photo(&photo)
                    .ok_or_else(|| format!("no photo {photo} on this node"))?;
                self.node
                    .exec(SetCaption {
                        album_id: row.photo.album_id.clone(),
                        photo_id: photo.clone(),
                        caption: text.clone(),
                    })
                    .await?;
                format!("caption {photo} {text:?}")
            }
            Command::Favorite { photo, favorite } => {
                let snapshot = self.snapshot()?;
                let row = snapshot
                    .photo(&photo)
                    .ok_or_else(|| format!("no photo {photo} on this node"))?;
                self.node
                    .exec(SetFavorite {
                        album_id: row.photo.album_id.clone(),
                        photo_id: photo.clone(),
                        favorite,
                    })
                    .await?;
                format!("favorite {photo} {favorite:?}")
            }
            Command::Thumbs => {
                let (made, waiting) = self.make_thumbnails().await?;
                format!("thumbs made {made} waiting {waiting}")
            }
            Command::Follow(device) => {
                let descriptor = self.published_descriptor(device)?;
                self.node.follow(descriptor).await?;
                format!("following {device}")
            }
            Command::FollowAddress(_)
            | Command::Whoami
            | Command::Nearby
            | Command::FollowNearby(_)
            | Command::Copying(..)
            | Command::Unfollow(_) => self.run_peer_command(command).await?,
            Command::Ls => describe(&self.snapshot()?),
            Command::Peers => {
                let peers = self.snapshot()?.peers;
                if peers.is_empty() {
                    "no peers".to_owned()
                } else {
                    peers
                        .iter()
                        .map(|peer| format!("{} copying {}", peer.name, peer.copying))
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            }
            Command::Wait { what, at_least } => {
                let deadline = tokio::time::Instant::now().checked_add(WAIT_LIMIT);
                loop {
                    let have = self.snapshot()?.count(what);
                    if have >= at_least {
                        break format!("have {have} {what:?}").to_lowercase();
                    }
                    if deadline.is_none_or(|deadline| tokio::time::Instant::now() >= deadline) {
                        return Err(
                            format!("timed out with {have} of {at_least} {what:?}").to_lowercase()
                        );
                    }
                    tokio::time::sleep(POLL).await;
                }
            }
            Command::Quit => return Ok(Reply::Quit),
        };
        Ok(Reply::Line(line))
    }

    /// The commands that name peers by address, discovery, or short id rather than by `.peer` file.
    async fn run_peer_command(&self, command: Command) -> Result<String, String> {
        Ok(match command {
            Command::FollowAddress(descriptor) => {
                if descriptor.node_id == self.node.node_id() {
                    return Err("a node cannot follow itself".to_owned());
                }
                let short = descriptor.endpoint.id.fmt_short().to_string();
                self.node.follow(descriptor).await?;
                format!("following {short}")
            }
            Command::Whoami => self.address().await?,
            Command::Nearby => {
                let nearby = self.node.nearby()?;
                if nearby.is_empty() {
                    match self.network {
                        Network::Lan => "nobody nearby yet".to_owned(),
                        Network::Loopback => {
                            "discovery is off in loopback mode (run with --network lan)".to_owned()
                        }
                    }
                } else {
                    nearby
                        .iter()
                        .zip(1_usize..)
                        .map(|(node, n)| {
                            format!(
                                "{n} {}@{} {}",
                                node.display_name,
                                node.hostname,
                                node.descriptor.endpoint.id.fmt_short()
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; ")
                }
            }
            Command::FollowNearby(n) => {
                let node = self
                    .node
                    .nearby()?
                    .into_iter()
                    .nth(n.saturating_sub(1))
                    .ok_or_else(|| format!("no nearby node {n}; run `nearby`"))?;
                self.node.follow(node.descriptor).await?;
                format!("following {}@{}", node.display_name, node.hostname)
            }
            Command::Copying(peer, copying) => {
                let id = self.peer_endpoint(&peer)?;
                self.node.set_copying(id, copying).await?;
                format!("copying {peer} {copying}")
            }
            Command::Unfollow(peer) => {
                let id = self.peer_endpoint(&peer)?;
                self.node.unfollow(id).await?;
                format!("unfollowed {peer}")
            }
            other => return Err(format!("not a peer command: {other:?}")),
        })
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

    fn peer_endpoint(&self, peer: &PeerName) -> Result<myko_node::EndpointId, String> {
        match peer {
            PeerName::Device(device) => Ok(self.published_descriptor(*device)?.endpoint.id),
            PeerName::Endpoint(short) => self
                .peer_items()?
                .into_iter()
                .map(|peer| peer.endpoint.id)
                .find(|id| id.fmt_short().to_string() == *short)
                .ok_or_else(|| format!("no followed peer {short}")),
        }
    }

    fn published_descriptor(&self, device: Device) -> Result<NativeNodeDescriptor, String> {
        if device == self.device {
            return Err("a node cannot follow itself".to_owned());
        }
        self.mesh
            .descriptor(device)?
            .ok_or_else(|| format!("{device} has not started in this mesh dir (no {device}.peer)"))
    }

    async fn add(&self, source: PhotoSource) -> Result<String, String> {
        let album_id = self
            .current_album
            .clone()
            .ok_or("no album selected: run `album new <title>` or `album use <id>` first")?;
        let snapshot = self.snapshot()?;
        let present: BTreeSet<&PhotoId> = snapshot
            .albums
            .iter()
            .filter(|row| row.album.id == album_id)
            .flat_map(|row| row.photos.iter().map(|photo| &photo.photo.id))
            .collect();
        let (path, bytes) = match source {
            PhotoSource::Path(path) => {
                let bytes =
                    fs::read(&path).map_err(|error| format!("{}: {error}", path.display()))?;
                (path, bytes)
            }
            PhotoSource::Bytes { name, bytes } => (PathBuf::from(name), bytes),
            PhotoSource::NextFromFolder => {
                self.next_from_folder(&album_id, &present)?.ok_or_else(|| {
                    format!(
                        "every photo in {} is already in this album",
                        self.photos_dir.display()
                    )
                })?
            }
        };
        let photo_id = photo_id(&album_id, &bytes);
        if present.contains(&photo_id) {
            return Ok(format!("already have {photo_id}"));
        }
        let (width, height) = images::dimensions(&bytes)?;
        let photo = self
            .node
            .exec(AddPhoto {
                album_id,
                photo_id,
                caption: path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                width,
                height,
                original: bytes,
            })
            .await?;
        Ok(format!(
            "added {} {width}x{height} chunks {}",
            photo.id,
            photo.original.len()
        ))
    }

    fn next_from_folder(
        &self,
        album_id: &AlbumId,
        present: &BTreeSet<&PhotoId>,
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
            if !present.contains(&photo_id(album_id, &bytes)) {
                return Ok(Some((path, bytes)));
            }
        }
        Ok(None)
    }

    /// Makes a thumbnail for every photo on this node's work list whose chunks are all here.
    ///
    /// # Errors
    ///
    /// Returns an error if local state cannot be read or a thumbnail cannot be made or saved.
    pub async fn make_thumbnails(&self) -> Result<(usize, usize), String> {
        let photos = self.items::<Photo>()?;
        let missing = photos_missing_thumbnails(&photos, &self.items::<Thumbnail>()?);
        if missing.is_empty() {
            return Ok((0, 0));
        }
        let chunks = self.items::<OriginalChunk>()?;
        let (mut made, mut waiting) = (0_usize, 0_usize);
        for photo in photos.iter().filter(|photo| missing.contains(&photo.id)) {
            let Some(original) = reassemble(photo, &chunks) else {
                waiting = waiting.saturating_add(1);
                continue;
            };
            self.node
                .exec(RecordThumbnail {
                    album_id: photo.album_id.clone(),
                    photo_id: photo.id.clone(),
                    bytes: images::make_thumbnail(&original)?,
                })
                .await?;
            made = made.saturating_add(1);
        }
        Ok((made, waiting))
    }
}

/// The id of a photo is a prefix of its content hash within its album, so adding the same file
/// to one album twice is a no-op and adding it to a second album makes a second photo.
fn photo_id(album_id: &AlbumId, bytes: &[u8]) -> PhotoId {
    PhotoId::from(
        chunk_id(album_id, bytes)
            .to_string()
            .chars()
            .take(PHOTO_ID_LEN)
            .collect::<String>(),
    )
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
                        photo.photo.id,
                        photo.photo.width,
                        photo.photo.height,
                        photo.chunks_held,
                        photo.photo.original.len(),
                        if photo.thumbnail.is_some() {
                            "yes"
                        } else {
                            "no"
                        },
                        photo.photo.caption,
                    )
                })
                .collect();
            format!(
                "album {} {:?} [{}]",
                row.album.id,
                row.album.title,
                photos.join(", ")
            )
        })
        .collect::<Vec<_>>()
        .join(" | ")
}
