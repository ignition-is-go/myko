//! A node's own commands in its own open views.
//!
//! The test holds hyphae's process-wide tick open from a second thread, which
//! changes how every other view in the process is delivered, so it has a test
//! binary to itself.

// Assertions report what the views held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::sync::{Arc, mpsc};

use myko::{
    ApplicationHost, MykoApplication,
    blob::{Blob, BlobHash},
};
use myko_federation::NodeHandle;
use myko_photos_core::{
    AddPhoto, AlbumId, Albums, CreateAlbum, PhotoId, PhotosInAlbum, PhotosWithAlbums, PlaceInAlbum,
};

type TestResult = Result<(), String>;

fn run<C>(host: &ApplicationHost, command: C) -> Result<C::Output, String>
where
    C: myko::CommandHandler
        + myko_federation::MykoCommand
        + myko_federation::MykoCommandContract<Output = C::Result>,
{
    host.exec_command(command)
        .map_err(|error| error.to_string())
}

fn create_album(host: &ApplicationHost, album: &str) -> TestResult {
    run(
        host,
        CreateAlbum {
            album: AlbumId::from(album),
            title: format!("Album {album}"),
        },
    )
    .map(drop)
}

/// Holds a hyphae batch open on another thread until dropped, which is when
/// a row change made on this thread is queued for that thread to deliver.
struct OpenBatch {
    close: Option<mpsc::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl OpenBatch {
    fn open() -> Result<Self, String> {
        let (opened, is_open) = mpsc::channel();
        let (close, closed) = mpsc::channel::<()>();
        let thread = std::thread::spawn(move || {
            myko::hyphae::batch(|| {
                let _sent = opened.send(());
                let _closed = closed.recv();
            });
        });
        is_open.recv().map_err(|error| error.to_string())?;
        Ok(Self {
            close: Some(close),
            thread: Some(thread),
        })
    }
}

impl Drop for OpenBatch {
    fn drop(&mut self) {
        drop(self.close.take());
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

const TRIES: usize = 50;

#[test]
fn an_open_view_shows_a_command_by_the_time_it_returns() -> TestResult {
    let host = ApplicationHost::new(NodeHandle::in_memory(), MykoApplication::linked())?;
    create_album(&host, "summer")?;
    run(
        &host,
        AddPhoto {
            album: AlbumId::from("summer"),
            photo: PhotoId::from("beach"),
            caption: "Beach".to_owned(),
            width: 4,
            height: 3,
            original: Blob {
                blake3: BlobHash::from_bytes([5; 32]),
                size: 10,
                media_type: "image/jpeg".to_owned(),
            },
        },
    )?;
    let albums = host.watch_view(&Albums {})?;
    let photos = host.watch_view(&PhotosWithAlbums {})?;
    let _batch = OpenBatch::open()?;

    let mut missed = Vec::new();
    for index in 0..TRIES {
        let album = format!("album-{index}");
        create_album(&host, &album)?;
        if albums.get_value(&Arc::from(album.as_str())).is_none() {
            missed.push(format!("{album} in the album list"));
        }
        let listed = host.watch_view(&PhotosInAlbum {
            album: AlbumId::from(album.as_str()),
        })?;
        run(
            &host,
            PlaceInAlbum {
                album: AlbumId::from(album.as_str()),
                photo: PhotoId::from("beach"),
            },
        )?;
        if listed.get_value(&Arc::from("beach")).is_none() {
            missed.push(format!("beach in {album}"));
        }
        // NOTE(ts): summer and every album placed so far.
        let placed = photos
            .get_value(&Arc::from("beach"))
            .map_or(0, |row| row.albums.len());
        if placed != index.saturating_add(2) {
            missed.push(format!("{album} among the albums of beach"));
        }
    }
    assert!(
        missed.is_empty(),
        "open views lacked {} of {} rows when the command returned: {missed:?}",
        missed.len(),
        TRIES.saturating_mul(3)
    );
    Ok(())
}
