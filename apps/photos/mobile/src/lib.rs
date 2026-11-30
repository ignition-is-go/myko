//! The phone node for the iOS app: a small blocking `UniFFI` surface over the same [`App`] the desktop nodes run,
//! so every phone action is one of the desktop [`Command`]s.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use myko_photos::{
    app::{App, MeshDir, Reach, Reply, Watching},
    command::{Command, PeerName, PhotoSource},
};
use myko_photos_core::{AlbumId, Device, KeepingRole};
use myko_photos_harness::{Network, Share};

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

/// What a peer an album is shared with may do with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum ShareMode {
    Watch,
    Change,
}

impl From<ShareMode> for Share {
    fn from(mode: ShareMode) -> Self {
        match mode {
            ShareMode::Watch => Self::Watch,
            ShareMode::Change => Self::Change,
        }
    }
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
    pub chunks_held: u32,
    pub chunks_total: u32,
    pub thumbnail: Option<Vec<u8>>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct AlbumView {
    pub id: String,
    pub title: String,
    pub watch: WatchState,
    pub photos: Vec<PhotoView>,
}

/// An album a linked peer shared with this phone.
#[derive(Debug, Clone, uniffi::Record)]
pub struct OfferedView {
    pub album_id: String,
    pub title: String,
    /// The peer that shared it, as [`PeerView::name`] names it.
    pub from: String,
    pub watch: WatchState,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PeerView {
    /// The name the node gave itself, or its short id until its record arrives.
    pub name: String,
    pub hostname: Option<String>,
    pub model: Option<String>,
    pub keeping: Option<NodeKeeping>,
    /// The short endpoint id; `unlink` and `share` take it.
    pub short_id: String,
    pub reach: PeerReach,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PhoneSnapshot {
    /// This node's device name, so the UI can say plainly which node it is.
    pub device: String,
    /// Albums the phone holds.
    pub albums: Vec<AlbumView>,
    /// Albums linked peers shared with the phone, held or not.
    pub offered: Vec<OfferedView>,
    /// Places the phone links to.
    pub peers: Vec<PeerView>,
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
    /// Opens (or reopens) the phone's node under `mesh_dir`; `add next` takes photos from `photos_dir`.
    /// The node names itself `label`, and its record says it runs on `model`.
    ///
    /// # Errors
    ///
    /// Returns an error if the runtime cannot start or the node cannot be opened.
    #[uniffi::constructor]
    pub fn open(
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
            Device::Phone,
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
                albums: snapshot
                    .albums
                    .into_iter()
                    .map(|row| AlbumView {
                        id: row.id.to_string(),
                        title: row.title,
                        watch: row.watch.into(),
                        photos: row
                            .photos
                            .into_iter()
                            .map(|photo| PhotoView {
                                id: photo.id.to_string(),
                                caption: photo.caption,
                                width: photo.width,
                                height: photo.height,
                                chunks_held: photo.chunks_held,
                                chunks_total: photo.chunks_total,
                                thumbnail: photo.thumbnail,
                            })
                            .collect(),
                    })
                    .collect(),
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
                        reach: peer.reach.into(),
                    })
                    .collect(),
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

    /// Shares one of the phone's albums with a linked peer, which then finds it after linking the phone.
    ///
    /// # Errors
    ///
    /// Returns an error if the phone does not hold the album or the peer is unknown.
    pub fn share(
        &self,
        album_id: &str,
        peer: &str,
        mode: ShareMode,
    ) -> Result<String, PhotosError> {
        self.run_command(Command::Share {
            album: AlbumId::from(album_id),
            peer: peer.parse::<PeerName>()?,
            share: mode.into(),
        })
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
        offered: Vec<(String, WatchState)>,
        watched: Vec<(String, WatchState, usize)>,
        peer_names: Vec<String>,
    }

    /// The phone adds bytes and makes its own thumbnail by work; a laptop shares an album, the
    /// phone links it, sees the offer, watches it and receives the photo, and what the phone
    /// then adds to that album reaches the laptop with nothing shared back.
    fn scenario() -> Result<Seen, PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let mesh = dir.path().join("mesh");
        let photos = dir.path().join("photos").display().to_string();
        let open = |device: &str| -> Result<Arc<PhoneNode>, PhotosError> {
            PhoneNode::open(
                mesh.join(device).display().to_string(),
                photos.clone(),
                NetworkMode::Loopback,
                device.to_owned(),
                Some("test machine".to_owned()),
            )
        };
        let phone = open("phone")?;
        let laptop = open("laptop")?;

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

        let holiday = laptop.run("album new Holiday")?;
        let holiday = holiday
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| format!("no album id in {holiday:?}"))?
            .to_owned();
        laptop.add_photo("blue.png".to_owned(), png([30, 30, 200])?)?;
        let laptop_address = laptop.address()?;
        let phone_address = phone.address()?;
        laptop.share(&holiday, &phone_address, ShareMode::Change)?;
        phone.link(&laptop_address)?;
        eventually("the phone sees the laptop's offer", || {
            Ok(!phone.snapshot()?.offered.is_empty())
        })?;
        let offered = phone.snapshot()?.offered;
        eventually("the phone shows the laptop as it describes itself", || {
            Ok(phone.snapshot()?.peers.iter().any(|peer| {
                peer.name == "laptop"
                    && peer.model.as_deref() == Some("test machine")
                    && peer.keeping == Some(NodeKeeping::Cached)
                    && peer.hostname.is_some()
            }))
        })?;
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
        phone.close()?;
        laptop.close()?;

        let photos: Vec<&PhotoView> = own.albums.iter().flat_map(|album| &album.photos).collect();
        Ok(Seen {
            device: own.device,
            captions: photos.iter().map(|photo| photo.caption.clone()).collect(),
            thumbs: photos
                .iter()
                .filter(|photo| photo.thumbnail.is_some())
                .count(),
            offered: offered
                .into_iter()
                .map(|offer| (offer.title, offer.watch))
                .collect(),
            watched: after
                .albums
                .into_iter()
                .map(|album| (album.title, album.watch, album.photos.len()))
                .collect(),
            peer_names: after.peers.into_iter().map(|peer| peer.short_id).collect(),
        })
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
            assert_eq!(
                seen.offered,
                vec![("Holiday".to_owned(), WatchState::NotWatching)]
            );
            assert_eq!(
                seen.watched,
                vec![
                    ("Holiday".to_owned(), WatchState::Watching, 1),
                    ("Phone".to_owned(), WatchState::Watching, 1),
                ]
            );
            assert_eq!(seen.peer_names.len(), 1, "the phone links one place");
        }
    }

    #[test]
    fn bad_names_are_refused() {
        let dir = tempfile::tempdir().map_err(|error| error.to_string());
        assert!(dir.is_ok());
        let Ok(dir) = dir else { return };
        let phone = PhoneNode::open(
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
}
