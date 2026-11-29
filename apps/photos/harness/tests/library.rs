//! The library features a person uses on one node: favourites, caption search, and photos listed
//! with their album's title.

#![allow(clippy::expect_used, clippy::panic)]

use myko_photos_harness::{
    Mesh, SETTLE,
    core::{AddPhoto, AlbumId, CreateAlbum, Device, Favorite, PhotoId, SetFavorite},
};

type TestResult = Result<(), String>;

/// Retries `read` until `done` accepts its value; reads are served as the node catches up.
async fn settle<T: std::fmt::Debug, F: std::future::Future<Output = Result<T, String>>>(
    mut read: impl FnMut() -> F,
    done: impl Fn(&T) -> bool,
) -> Result<T, String> {
    let deadline = tokio::time::Instant::now() + SETTLE;
    loop {
        let value = read().await?;
        if done(&value) {
            return Ok(value);
        }
        if tokio::time::Instant::now() > deadline {
            return Err(format!("never settled; last value {value:?}"));
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

async fn library() -> Result<(Mesh, AlbumId), String> {
    let mesh = Mesh::start(&[Device::Laptop]).await?;
    let laptop = mesh.get(Device::Laptop)?;
    let album = AlbumId::from("trip");
    laptop
        .exec(CreateAlbum {
            album_id: album.clone(),
            title: "Summer trip".to_owned(),
        })
        .await?;
    for (id, caption) in [
        ("beach", "a red boat on the beach"),
        ("hills", "green hills"),
    ] {
        laptop
            .exec(AddPhoto {
                album_id: album.clone(),
                photo_id: PhotoId::from(id),
                caption: caption.to_owned(),
                width: 4,
                height: 3,
                original: vec![1, 2, 3],
            })
            .await?;
    }
    Ok((mesh, album))
}

#[tokio::test]
async fn marking_a_favourite_is_saved_on_the_photo() -> TestResult {
    let (mesh, album) = library().await?;
    let laptop = mesh.get(Device::Laptop)?;
    let marked = laptop
        .exec(SetFavorite {
            album_id: album,
            photo_id: PhotoId::from("beach"),
            favorite: Favorite::Marked,
        })
        .await?;
    assert_eq!(marked.favorite, Favorite::Marked);
    mesh.shutdown().await
}

#[tokio::test]
#[ignore = "search not built on nodes: the report runs, but a node does not index the federated photos it holds, so it finds nothing"]
async fn caption_search_finds_the_matching_photo() -> TestResult {
    let (mesh, _album) = library().await?;
    let laptop = mesh.get(Device::Laptop)?;
    let found = settle(
        || laptop.search_captions("boat"),
        |ids| ids == &[PhotoId::from("beach")],
    )
    .await?;
    assert_eq!(found, [PhotoId::from("beach")]);
    mesh.shutdown().await
}

#[tokio::test]
#[ignore = "views not built on nodes: a view cannot join federated items (\"retained query output cannot be converted to a local map\")"]
async fn photos_list_with_their_album_title() -> TestResult {
    let (mesh, _album) = library().await?;
    let laptop = mesh.get(Device::Laptop)?;
    let rows = settle(|| laptop.photos_with_album(), |rows| rows.len() == 2).await?;
    assert!(rows.iter().all(|row| row.album_title == "Summer trip"));
    mesh.shutdown().await
}
