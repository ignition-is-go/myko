//! The phone node for the iOS app: a small blocking `UniFFI` surface over the same [`App`] the desktop nodes run,
//! so every phone action is one of the desktop [`Command`]s.

use std::{
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use myko_photos::{
    app::{App, MeshDir, Reply, ThumbMode},
    command::{Command, PhotoSource},
};
use myko_photos_core::{Copying, Device};
use myko_photos_harness::Network;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum CopyingState {
    On,
    Off,
}

impl From<Copying> for CopyingState {
    fn from(copying: Copying) -> Self {
        match copying {
            Copying::On => Self::On,
            Copying::Off => Self::Off,
        }
    }
}

impl From<CopyingState> for Copying {
    fn from(state: CopyingState) -> Self {
        match state {
            CopyingState::On => Self::On,
            CopyingState::Off => Self::Off,
        }
    }
}

/// How the phone node listens; mirrors the desktop `--network` flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum NetworkMode {
    /// 127.0.0.1 only: the simulator beside Mac-native nodes sharing a mesh dir.
    Loopback,
    /// Reachable from other machines; peers are followed by pasted address or discovery.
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

#[derive(Debug, Clone, uniffi::Record)]
pub struct NearbyView {
    /// What `follow_nearby` takes: the position in this list, from 1.
    pub number: u32,
    pub name: String,
    pub hostname: String,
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
    pub photos: Vec<PhotoView>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PeerView {
    pub name: String,
    pub copying: CopyingState,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PhoneSnapshot {
    /// This node's device name, so the UI can say plainly which node it is.
    pub device: String,
    pub albums: Vec<AlbumView>,
    /// Peers this node follows, with their copying switch.
    pub peers: Vec<PeerView>,
    /// Devices with a `.peer` file in the mesh dir, followed or not.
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

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

#[uniffi::export]
impl PhoneNode {
    /// Opens (or reopens) the phone's node under `mesh_dir`; `add next` takes photos from `photos_dir`.
    /// Other nodes on the LAN see this device as `label`.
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
    ) -> Result<Arc<Self>, PhotosError> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        let app = runtime.block_on(App::open(
            Device::Phone,
            MeshDir::new(mesh_dir),
            PathBuf::from(photos_dir),
            ThumbMode::Manual,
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

    /// Reads the phone's local copy, re-pointing remembered peers every couple of seconds.
    ///
    /// # Errors
    ///
    /// Returns an error if local state cannot be read.
    pub fn snapshot(&self) -> Result<PhoneSnapshot, PhotosError> {
        self.with_open(|open| {
            if open.last_refresh.elapsed() >= PEER_REFRESH {
                open.last_refresh = Instant::now();
                self.runtime.block_on(open.app.refresh_peer_addresses())?;
            }
            let app = &open.app;
            let snapshot = app.snapshot()?;
            Ok(PhoneSnapshot {
                device: app.device.to_string(),
                albums: snapshot
                    .albums
                    .into_iter()
                    .map(|row| AlbumView {
                        id: row.album.id.to_string(),
                        title: row.album.title,
                        photos: row
                            .photos
                            .into_iter()
                            .map(|photo| PhotoView {
                                id: photo.photo.id.to_string(),
                                chunks_held: count(photo.chunks_held),
                                chunks_total: count(photo.photo.original.len()),
                                caption: photo.photo.caption,
                                width: photo.photo.width,
                                height: photo.photo.height,
                                thumbnail: photo.thumbnail,
                            })
                            .collect(),
                    })
                    .collect(),
                peers: snapshot
                    .peers
                    .into_iter()
                    .map(|peer| PeerView {
                        name: peer.name,
                        copying: peer.copying.into(),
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

    /// This node's address as one line, for another node's `follow-address` or paste field.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is closed or the address cannot be encoded.
    pub fn address(&self) -> Result<String, PhotosError> {
        self.run_command(Command::Whoami)
    }

    /// Follows the node a pasted address line names.
    ///
    /// # Errors
    ///
    /// Returns an error if the text is not an address or the peer cannot be added.
    pub fn follow_address(&self, text: &str) -> Result<String, PhotosError> {
        self.run(&format!("follow-address {text}"))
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
                .map(|(node, number)| NearbyView {
                    number,
                    name: node.display_name,
                    hostname: node.hostname,
                })
                .collect())
        })
    }

    /// Follows entry `number` of [`Self::nearby`].
    ///
    /// # Errors
    ///
    /// Returns an error if that entry is gone or the peer cannot be added.
    pub fn follow_nearby(&self, number: u32) -> Result<String, PhotosError> {
        self.run(&format!("follow-nearby {number}"))
    }

    /// Switches copying for a followed peer, by the name the snapshot shows.
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown device or a peer that is not followed.
    pub fn set_copying(&self, device: &str, copying: CopyingState) -> Result<String, PhotosError> {
        self.run_command(Command::Copying(device.parse()?, copying.into()))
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
    use super::*;

    struct Seen {
        device: String,
        captions: Vec<String>,
        thumbs: usize,
    }

    fn scenario() -> Result<Seen, PhotosError> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let node = PhoneNode::open(
            dir.path().join("mesh").display().to_string(),
            dir.path().join("photos").display().to_string(),
            NetworkMode::Loopback,
            "phone".to_owned(),
        )?;
        node.run("album new Phone")?;
        let mut png = Vec::new();
        image::RgbImage::from_pixel(8, 6, image::Rgb([200, 30, 30]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .map_err(|error| error.to_string())?;
        node.add_photo("red.png".to_owned(), png)?;
        node.run("thumbs")?;
        let snapshot = node.snapshot()?;
        node.close()?;
        let photos: Vec<&PhotoView> = snapshot
            .albums
            .iter()
            .flat_map(|album| &album.photos)
            .collect();
        Ok(Seen {
            device: snapshot.device,
            captions: photos.iter().map(|photo| photo.caption.clone()).collect(),
            thumbs: photos
                .iter()
                .filter(|photo| photo.thumbnail.is_some())
                .count(),
        })
    }

    #[test]
    fn phone_runs_desktop_commands_and_adds_bytes() {
        let seen = scenario();
        assert!(seen.is_ok(), "{:?}", seen.as_ref().err());
        if let Ok(seen) = seen {
            assert_eq!(seen.device, "phone");
            assert_eq!(seen.captions, vec!["red".to_owned()]);
            assert_eq!(seen.thumbs, 1);
        }
    }
}
