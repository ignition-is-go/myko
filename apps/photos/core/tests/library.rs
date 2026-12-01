// Assertions report what the node held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use myko::{ApplicationHost, MykoApplication, MykoItem as _, hyphae::MapDiff};
use myko_federation::{
    ChangeKind, NodeEvent, NodeHandle, Subject,
    entry::{Change, EntityRef},
};
use myko_photos_core::{
    AddPhoto, AlbumId, CHUNK_BYTES, CHUNKS_PER_COMMAND, CreateAlbum, Favorite, InAlbum,
    OriginalParts, OriginalsComplete, Photo, PhotoId, PhotosInAlbum, PhotosWithAlbums,
    PlaceInAlbum, RecordThumbnail, SetCaption, SetFavorite, THUMBNAIL_FITS, Thumbnail, ThumbnailId,
    ThumbnailOf, ThumbnailsMissing, fake_image,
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

/// Adds a photo and its whole original, in as many commands as it takes.
fn add_photo(host: &ApplicationHost, album: &str, photo: &str, len: usize) -> TestResult {
    let (add, rest) = AddPhoto::split(
        AlbumId::from(album),
        PhotoId::from(photo),
        format!("Photo {photo}"),
        (4, 3),
        &fake_image(photo.len().try_into().unwrap_or_default(), len),
    );
    run(host, add)?;
    for more in rest {
        run(host, more)?;
    }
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
fn add_photo_writes_its_entries_as_one_group() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    let chunks = 3;
    add_photo(&host, "summer", "beach", CHUNK_BYTES * (chunks - 1) + 1)?;

    let groups = host
        .node()
        .events_after(None)
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter_map(|envelope| match envelope.event {
            NodeEvent::CommandCommitted { batch, .. } => {
                Some((batch.entries.len(), batch.changes.len()))
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        groups,
        [(1, 0), (1 + chunks * 2 + 1, 0)],
        "the album, then the photo with its chunks, their pieces and its place in the album, \
         each one group of entries and no scoped mutation"
    );
    let photo = PhotoId::from("beach");
    assert!(
        host.node()
            .edge::<InAlbum>(&AlbumId::from("summer"), &photo)
            .map_err(|error| error.to_string())?
            .is_some()
    );
    let complete = host.watch_view(&OriginalsComplete {})?;
    eventually("the original is complete", || {
        complete
            .get_value(&Arc::from("beach"))
            .is_some_and(|row| row.is_complete() && row.total == 3)
    })
}

#[test]
fn a_chunk_is_stored_at_about_its_own_size() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    add_photo(&host, "summer", "beach", CHUNK_BYTES)?;

    let largest = host
        .node()
        .events_after(None)
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter_map(|envelope| match envelope.event {
            NodeEvent::CommandCommitted { batch, .. } => Some(batch.entries),
            _ => None,
        })
        .flatten()
        .filter_map(|draft| match draft.change {
            Change::Set { payload } => Some(payload.as_bytes().len()),
            Change::Removed => None,
        })
        .max()
        .ok_or("no entry was written")?;
    assert!(
        (CHUNK_BYTES..CHUNK_BYTES * 3 / 2).contains(&largest),
        "a {CHUNK_BYTES} byte chunk was stored as {largest} bytes"
    );
    Ok(())
}

#[test]
fn a_large_original_completes_over_several_commands() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    let total = CHUNKS_PER_COMMAND + 1;
    let (add, rest) = AddPhoto::split(
        AlbumId::from("summer"),
        PhotoId::from("panorama"),
        String::new(),
        (1, 1),
        &fake_image(3, CHUNK_BYTES * total),
    );
    assert_eq!(rest.len(), 1, "the last chunk goes in a second command");
    let complete = host.watch_view(&OriginalsComplete {})?;
    run(&host, add)?;
    eventually("the first command's chunks are held", || {
        complete
            .get_value(&Arc::from("panorama"))
            .is_some_and(|row| usize::try_from(row.held).ok() == Some(CHUNKS_PER_COMMAND))
    })?;
    let row = complete.get_value(&Arc::from("panorama")).ok_or("no row")?;
    assert!(!row.is_complete(), "one chunk is still missing");
    for more in rest {
        run(&host, more)?;
    }
    eventually("the original is complete", || {
        complete
            .get_value(&Arc::from("panorama"))
            .is_some_and(|row| row.is_complete())
    })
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
            bytes: vec![1],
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
                bytes: vec![1],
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
fn a_thumbnail_saved_before_the_bound_was_recorded_reads_as_made_for_none() -> TestResult {
    let old: Thumbnail = serde_json::from_str(r#"{"id":"beach","hash":"h","bytes":[1]}"#)
        .map_err(|error| error.to_string())?;
    assert_eq!(old.fits, 0);
    Ok(())
}

#[test]
fn a_second_thumbnail_for_a_photo_converges_to_one() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    add_photo(&host, "summer", "beach", 10)?;
    let photo = PhotoId::from("beach");
    for bytes in [vec![1], vec![2]] {
        let saved = run(
            &host,
            RecordThumbnail {
                photo: photo.clone(),
                bytes,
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
            .map(|thumbnail| thumbnail.bytes.clone()),
        Some(vec![2]),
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

#[test]
fn original_parts_reassemble_to_the_bytes_that_were_added() -> TestResult {
    let host = host()?;
    create_album(&host, "summer")?;
    let bytes = fake_image(9, CHUNK_BYTES * (CHUNKS_PER_COMMAND + 1) + 5);
    let (add, rest) = AddPhoto::split(
        AlbumId::from("summer"),
        PhotoId::from("panorama"),
        String::new(),
        (1, 1),
        &bytes,
    );
    let photo = Photo {
        id: add.photo.clone(),
        caption: String::new(),
        favorite: Favorite::NotMarked,
        width: 1,
        height: 1,
        chunks: add.chunks,
    };
    run(&host, add)?;
    for more in rest {
        run(&host, more)?;
    }
    let parts = host.watch_view(&OriginalParts {
        photo: PhotoId::from("panorama"),
    })?;
    let whole = || {
        let rows = parts.snapshot();
        myko_photos_core::reassemble(
            &photo,
            rows.iter()
                .map(|(_, part)| (part.index, part.bytes.as_slice())),
        )
    };
    eventually("every part is listed", || whole().is_some())?;
    assert_eq!(whole(), Some(bytes));
    Ok(())
}
