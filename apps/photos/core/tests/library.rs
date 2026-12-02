// Assertions report what the node held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use myko::blob::{Blob, BlobHash};
use myko::{ApplicationHost, MykoApplication, MykoItem as _, hyphae::MapDiff};
use myko_federation::{
    ChangeKind, NodeEvent, NodeHandle, Subject,
    entry::{Change, EntityRef},
};
use myko_photos_core::{
    AddPhoto, AlbumId, CreateAlbum, Favorite, InAlbum, Photo, PhotoId, PhotosInAlbum,
    PhotosWithAlbums, PlaceInAlbum, RecordThumbnail, SetCaption, SetFavorite, THUMBNAIL_FITS,
    Thumbnail, ThumbnailId, ThumbnailOf, ThumbnailsMissing,
};

type TestResult = Result<(), String>;

fn eventually(what: &str, done: impl Fn() -> bool) -> TestResult {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > Duration::from_secs(10) {
            return Err(format!("timed out waiting until {what}"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(())
}

fn host() -> Result<ApplicationHost, String> {
    ApplicationHost::new(NodeHandle::in_memory(), MykoApplication::linked())
}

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
    )?;
    Ok(())
}

/// A blob value; these hosts keep no bytes, so nothing is stored under it.
fn blob(fill: u8, size: u64) -> Blob {
    Blob {
        blake3: BlobHash::from_bytes([fill; 32]),
        size,
        media_type: "image/jpeg".to_owned(),
    }
}

/// Adds a photo whose original is `len` bytes.
fn add_photo(host: &ApplicationHost, album: &str, photo: &str, len: usize) -> TestResult {
    run(
        host,
        AddPhoto {
            album: AlbumId::from(album),
            photo: PhotoId::from(photo),
            caption: format!("Photo {photo}"),
            width: 4,
            height: 3,
            original: blob(
                photo.len().try_into().unwrap_or_default(),
                len.try_into().unwrap_or_default(),
            ),
        },
    )?;
    Ok(())
}

fn sorted_keys<V: Clone>(snapshot: Vec<(Arc<str>, V)>) -> Vec<String> {
    let mut keys = snapshot
        .into_iter()
        .map(|(key, _)| key.to_string())
        .collect::<Vec<_>>();
    keys.sort();
    keys
}

/// Records every row change a view makes, as `insert k`, `update k` or `remove k`.
fn record<V: Send + Sync + 'static>(diff: &MapDiff<Arc<str>, Arc<V>>, into: &mut Vec<String>) {
    match diff {
        MapDiff::Initial { entries } => into.push(format!("initial {}", entries.len())),
        MapDiff::Insert { key, .. } => into.push(format!("insert {key}")),
        MapDiff::Update { key, .. } => into.push(format!("update {key}")),
        MapDiff::Remove { key, .. } => into.push(format!("remove {key}")),
        MapDiff::Batch { changes } => changes.iter().for_each(|change| record(change, into)),
    }
}

fn set_entries(host: &ApplicationHost, subject: &Subject) -> Result<usize, String> {
    Ok(host
        .node()
        .held_entries(subject)
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|held| ChangeKind::from(&held.entry.change) == ChangeKind::Set)
        .count())
}

#[test]
fn one_photo_in_two_albums_appears_under_both_with_one_history() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    create_album(&host, "family")?;
    add_photo(&host, "summer", "beach", 10)?;
    run(
        &host,
        PlaceInAlbum {
            album: AlbumId::from("family"),
            photo: PhotoId::from("beach"),
        },
    )?;

    for album in ["summer", "family"] {
        let rows = host.watch_view(&PhotosInAlbum {
            album: AlbumId::from(album),
        })?;
        eventually("the album lists its photo", || rows.snapshot().len() == 1)?;
        assert_eq!(
            sorted_keys(rows.snapshot()),
            ["beach"],
            "{album} lists beach"
        );
    }
    let photos = host.watch_view(&PhotosWithAlbums {})?;
    eventually("the photo shows both albums", || {
        photos
            .get_value(&Arc::from("beach"))
            .is_some_and(|row| row.albums.len() == 2)
    })?;
    let row = photos
        .get_value(&Arc::from("beach"))
        .ok_or("no row for beach")?;
    assert_eq!(
        row.albums
            .iter()
            .map(|album| album.title.as_str())
            .collect::<Vec<_>>(),
        ["Album family", "Album summer"]
    );

    run(
        &host,
        SetCaption {
            photo: PhotoId::from("beach"),
            caption: "At the beach".to_owned(),
        },
    )?;
    for album in ["summer", "family"] {
        let rows = host.watch_view(&PhotosInAlbum {
            album: AlbumId::from(album),
        })?;
        eventually("both albums show the new caption", || {
            rows.get_value(&Arc::from("beach"))
                .is_some_and(|row| row.caption == "At the beach")
        })?;
    }
    assert_eq!(
        set_entries(
            &host,
            &Subject::Entity(EntityRef::new(Photo::TYPE_NAME, "beach"))
        )?,
        2,
        "the photo has one history: added once, captioned once, in both albums"
    );
    Ok(())
}

#[test]
fn add_photo_writes_its_entries_as_one_group_and_never_the_bytes() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    add_photo(&host, "summer", "beach", 12 * 1024 * 1024)?;

    let committed = host
        .node()
        .events_after(None)
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter_map(|envelope| match envelope.event {
            NodeEvent::CommandCommitted { batch, .. } => Some(batch),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        committed
            .iter()
            .map(|batch| (batch.entries.len(), batch.changes.len()))
            .collect::<Vec<_>>(),
        [(1, 0), (2, 0)],
        "the album, then the photo and its place in the album, each one group of entries and no \
         scoped mutation"
    );
    let largest = committed
        .iter()
        .flat_map(|batch| &batch.entries)
        .filter_map(|draft| match &draft.change {
            Change::Set { payload } => Some(payload.as_bytes().len()),
            Change::Removed => None,
        })
        .max()
        .ok_or("no entry was written")?;
    assert!(
        largest < 512,
        "a 12 MiB original is named in {largest} bytes"
    );
    let photo = PhotoId::from("beach");
    assert!(
        host.node()
            .edge::<InAlbum>(&AlbumId::from("summer"), &photo)
            .map_err(|error| error.to_string())?
            .is_some()
    );
    Ok(())
}

#[test]
fn views_change_exactly_the_affected_rows() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    create_album(&host, "family")?;
    add_photo(&host, "summer", "beach", 10)?;
    add_photo(&host, "summer", "dunes", 10)?;
    let photos = host.watch_view(&PhotosWithAlbums {})?;
    let summer = host.watch_view(&PhotosInAlbum {
        album: AlbumId::from("summer"),
    })?;
    eventually("both views show both photos", || {
        photos.snapshot().len() == 2 && summer.snapshot().len() == 2
    })?;
    let dunes = (
        photos.get_value(&Arc::from("dunes")).ok_or("no dunes")?,
        summer.get_value(&Arc::from("dunes")).ok_or("no dunes")?,
    );
    let seen = [
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(Mutex::new(Vec::new())),
    ];
    let recorded = seen.clone();
    let _photos = photos.subscribe_diffs(move |diff| {
        if let Ok(mut into) = recorded[0].lock() {
            record(diff, &mut into);
        }
    });
    let recorded = seen.clone();
    let _summer = summer.subscribe_diffs(move |diff| {
        if let Ok(mut into) = recorded[1].lock() {
            record(diff, &mut into);
        }
    });

    run(
        &host,
        SetFavorite {
            photo: PhotoId::from("beach"),
            favorite: Favorite::Marked,
        },
    )?;
    run(
        &host,
        PlaceInAlbum {
            album: AlbumId::from("family"),
            photo: PhotoId::from("beach"),
        },
    )?;
    eventually("beach is marked and in two albums", || {
        photos
            .get_value(&Arc::from("beach"))
            .is_some_and(|row| row.favorite == Favorite::Marked && row.albums.len() == 2)
    })?;

    let lock = |seen: &Mutex<Vec<String>>| {
        seen.lock()
            .map(|seen| seen.clone())
            .map_err(|error| error.to_string())
    };
    assert_eq!(
        lock(&seen[0])?,
        ["initial 2", "update beach", "update beach"],
        "the favourite and the new album each changed beach's row and nothing else"
    );
    assert_eq!(
        lock(&seen[1])?,
        ["initial 2", "update beach"],
        "placing beach in another album did not touch the summer list"
    );
    assert!(
        Arc::ptr_eq(
            &dunes.0,
            &photos.get_value(&Arc::from("dunes")).ok_or("dunes gone")?
        ) && Arc::ptr_eq(
            &dunes.1,
            &summer.get_value(&Arc::from("dunes")).ok_or("dunes gone")?
        ),
        "the row of the photo that did not change was not rebuilt"
    );
    Ok(())
}

#[test]
fn recording_a_thumbnail_takes_the_photo_off_the_work_list() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    add_photo(&host, "summer", "beach", 10)?;
    add_photo(&host, "summer", "dunes", 10)?;
    let missing = host.watch_view(&ThumbnailsMissing {})?;
    eventually("both photos lack a thumbnail", || {
        missing.snapshot().len() == 2
    })?;

    run(
        &host,
        RecordThumbnail {
            photo: PhotoId::from("beach"),
            image: blob(1, 1),
            fits: THUMBNAIL_FITS,
        },
    )?;
    eventually("beach left the list", || missing.snapshot().len() == 1)?;
    assert_eq!(sorted_keys(missing.snapshot()), ["summer/dunes"]);
    Ok(())
}

#[test]
fn a_thumbnail_made_for_a_smaller_bound_stays_on_the_work_list_until_remade() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    add_photo(&host, "summer", "beach", 10)?;
    let missing = host.watch_view(&ThumbnailsMissing {})?;
    let record = |fits| {
        run(
            &host,
            RecordThumbnail {
                photo: PhotoId::from("beach"),
                image: blob(1, 1),
                fits,
            },
        )
    };
    record(160)?;
    let saved = |fits| {
        host.node()
            .entity::<Thumbnail>(&ThumbnailId::from("beach"))
            .ok()
            .flatten()
            .is_some_and(|thumbnail| thumbnail.fits == fits)
    };
    eventually("the small thumbnail is saved", || saved(160))?;
    assert_eq!(
        sorted_keys(missing.snapshot()),
        ["summer/beach"],
        "a small thumbnail is still work"
    );
    record(THUMBNAIL_FITS)?;
    eventually("the remade thumbnail takes the photo off the list", || {
        missing.snapshot().is_empty()
    })?;
    Ok(())
}

#[test]
fn a_second_thumbnail_for_a_photo_converges_to_one() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    add_photo(&host, "summer", "beach", 10)?;
    let photo = PhotoId::from("beach");
    for image in [blob(1, 1), blob(2, 1)] {
        let saved = run(
            &host,
            RecordThumbnail {
                photo: photo.clone(),
                image,
                fits: THUMBNAIL_FITS,
            },
        )?;
        assert_eq!(saved, ThumbnailId::from("beach"), "the id is the photo's");
    }

    let node = host.node();
    let read = |error: myko_federation::NodeError| error.to_string();
    let thumbnails = node.entities::<Thumbnail>().map_err(read)?;
    assert_eq!(thumbnails.items_snapshot().len(), 1, "one thumbnail entity");
    assert_eq!(
        node.entity::<Thumbnail>(&ThumbnailId::from("beach"))
            .map_err(read)?
            .map(|thumbnail| thumbnail.image.clone()),
        Some(blob(2, 1)),
        "the later save is the value"
    );
    assert_eq!(
        node.edges::<ThumbnailOf>()
            .map_err(read)?
            .items_snapshot()
            .len(),
        1,
        "one edge under the photo"
    );
    assert_eq!(
        set_entries(
            &host,
            &Subject::Entity(EntityRef::new(Thumbnail::TYPE_NAME, "beach"))
        )?,
        2,
        "both saves are in the thumbnail's one history"
    );
    Ok(())
}
