//! A node's own commands in its own open views.

// Assertions report what the view held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::sync::Arc;

use myko_federation::Walk;
use myko_photos_harness::{
    Blob, BlobHash, Device, JPEG, Network, PhotoNode,
    core::{
        AddPhoto, Album, AlbumId, Albums, PhotoId, PhotosInAlbum, PhotosWithAlbums, PlaceInAlbum,
    },
};

type TestResult = Result<(), String>;

const TRIES: usize = 50;

/// How often each kind of already-open view lacked a command's row at the
/// instant the command returned.
#[derive(Debug, Default, PartialEq, Eq)]
struct Misses {
    /// `Albums`: one type's entities, mapped.
    entities: usize,
    /// `PhotosInAlbum`: an edge type joined to an entity type.
    join: usize,
    /// `PhotosWithAlbums`: two joins deep.
    nested_join: usize,
}

fn misses(node: &PhotoNode) -> Result<Misses, String> {
    let mut misses = Misses::default();
    let photo = PhotoId::from("beach");
    node.create_album(&AlbumId::from("summer"), "Summer")?;
    // NOTE(ts): views are what is measured, so the photo names bytes it never stores.
    node.run(AddPhoto {
        album: AlbumId::from("summer"),
        photo: photo.clone(),
        caption: String::new(),
        width: 4,
        height: 3,
        original: Blob {
            blake3: BlobHash::from_bytes([7; 32]),
            size: 10,
            media_type: JPEG.to_owned(),
        },
    })?;
    let albums = node.view(&Albums {})?;
    let photos = node.view(&PhotosWithAlbums {})?;
    for index in 0..TRIES {
        let album = AlbumId::from(format!("album-{index}"));
        node.create_album(&album, "Another")?;
        if albums.get_value(&Arc::from(album.as_ref())).is_none() {
            misses.entities = misses.entities.saturating_add(1);
        }
        let listed = node.view(&PhotosInAlbum {
            album: album.clone(),
        })?;
        node.run(PlaceInAlbum {
            album,
            photo: photo.clone(),
        })?;
        if listed.get_value(&Arc::from(photo.as_ref())).is_none() {
            misses.join = misses.join.saturating_add(1);
        }
        // NOTE(ts): summer and every album placed so far.
        let placed = photos
            .get_value(&Arc::from(photo.as_ref()))
            .map_or(0, |row| row.albums.len());
        if placed != index.saturating_add(2) {
            misses.nested_join = misses.nested_join.saturating_add(1);
        }
    }
    Ok(misses)
}

async fn open() -> Result<(PhotoNode, tempfile::TempDir), String> {
    let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
    let node = PhotoNode::open(Device::Laptop, None, dir.path(), Network::Loopback).await?;
    Ok((node, dir))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_view_shows_a_command_run_on_a_runtime_worker() -> TestResult {
    let (node, _dir) = open().await?;
    assert_eq!(misses(&node)?, Misses::default(), "of {TRIES} commands");
    node.close().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_open_view_shows_a_command_run_on_a_blocking_thread() -> TestResult {
    let (node, _dir) = open().await?;
    let node = Arc::new(node);
    let runner = Arc::clone(&node);
    let missed = tokio::task::spawn_blocking(move || misses(&runner))
        .await
        .map_err(|error| error.to_string())??;
    assert_eq!(missed, Misses::default(), "of {TRIES} commands");
    Arc::into_inner(node)
        .ok_or("the node is still shared")?
        .close()
        .await
}

#[tokio::test(flavor = "current_thread")]
async fn an_open_view_shows_a_command_run_on_a_single_threaded_runtime() -> TestResult {
    let (node, _dir) = open().await?;
    assert_eq!(misses(&node)?, Misses::default(), "of {TRIES} commands");
    node.close().await
}

/// Entries copied from another node reach an open view on whichever thread is
/// propagating, so only a settled node is sure to show them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_settled_node_shows_a_copied_batch_in_an_open_view() -> TestResult {
    let (owner, _owner_dir) = open().await?;
    let (watcher, _watcher_dir) = open().await?;
    let album = AlbumId::from("summer");
    owner.create_album(&album, "Summer")?;
    let walk = Walk::from::<Album>(&album);
    let listed = watcher.view(&PhotosInAlbum {
        album: album.clone(),
    })?;
    let mut after = None;
    for index in 0..TRIES {
        let photo = PhotoId::from(format!("photo-{index}"));
        owner.add_photo(&album, &photo, (4, 3), &[7; 10]).await?;
        let batch = owner
            .node
            .node()
            .export_walk(&walk, after)
            .map_err(|error| error.to_string())?;
        after = batch.through;
        watcher
            .node
            .node()
            .ingest_walk_batch(batch)
            .map_err(|error| error.to_string())?;
        watcher.node.node().settle();
        assert!(
            listed.get_value(&Arc::from(photo.as_ref())).is_some(),
            "the settled watcher lists {photo}"
        );
    }
    watcher.close().await?;
    owner.close().await
}
