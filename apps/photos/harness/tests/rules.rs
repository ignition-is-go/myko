//! The rules on the docs site (`apps/docs-site/content/guide.html`; list them with
//! `python3 apps/docs-site/check_docs.py apps/docs-site --rules`) that the photo app keeps,
//! each run across three or more real nodes over loopback Iroh.

// Assertions report what each node held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::{
    sync::{Arc, Mutex, mpsc},
    time::Duration,
};

use myko::{
    MykoItem as _,
    entities::principal::{Principal, SLIP_FOR, Slip},
};
use myko_federation::{ChangeKind, NodeEvent, NodeId, Subject, entry::EntityRef};
use myko_node::{EntityGrant, GIVEN, WalkLinkState, WorkClaim, WorkOffer, WorkTally};
use myko_photos_harness::{
    Device, Mesh, PermissionRole, PhotoNode, WorkError, WorkPace,
    core::{
        AlbumId, Albums, InAlbum, PhotoId, PhotosInAlbum, PhotosWithAlbums, PlaceInAlbum,
        SetCaption, Thumbnail, ThumbnailsMissing, fake_image,
    },
    eventually, sketch,
};

type TestResult = Result<(), String>;

use Device::{GpuBox, HomeBox, Laptop, Phone, Tv};

fn album_ids(node: &PhotoNode) -> Result<Vec<String>, String> {
    let mut ids = node
        .rows(&Albums {})?
        .iter()
        .map(|row| row.id.to_string())
        .collect::<Vec<_>>();
    ids.sort();
    Ok(ids)
}

fn photo_ids(node: &PhotoNode, album: &AlbumId) -> Result<Vec<String>, String> {
    let mut ids = node
        .rows(&PhotosInAlbum {
            album: album.clone(),
        })?
        .iter()
        .map(|row| row.id.to_string())
        .collect::<Vec<_>>();
    ids.sort();
    Ok(ids)
}

fn caption(node: &PhotoNode, album: &AlbumId, photo: &PhotoId) -> Result<Option<String>, String> {
    Ok(node
        .view(&PhotosInAlbum {
            album: album.clone(),
        })?
        .get_value(&Arc::from(photo.as_ref()))
        .map(|row| row.caption.clone()))
}

fn set_caption(node: &PhotoNode, photo: &PhotoId, text: &str) -> TestResult {
    node.run(SetCaption {
        photo: photo.clone(),
        caption: text.to_owned(),
    })
}

/// Whether `node` lists `photo` in `album` with a thumbnail.
fn has_thumbnail(node: &PhotoNode, album: &AlbumId, photo: &PhotoId) -> Result<bool, String> {
    let listed = photo_ids(node, album)?.contains(&photo.to_string());
    let missing = node
        .view(&ThumbnailsMissing {})?
        .get_value(&Arc::from(format!("{album}/{photo}")))
        .is_some();
    Ok(listed && !missing)
}

/// The entries `node` copied from any other node, leaving out what it is sent without
/// watching anything: whom each linked node acts for, and the notice of each grant that
/// names its principal.
fn copied_entries(node: &PhotoNode) -> Result<usize, String> {
    let description = [
        Slip::TYPE_NAME,
        Principal::TYPE_NAME,
        SLIP_FOR,
        EntityGrant::TYPE_NAME,
        GIVEN,
    ];
    Ok(node
        .node
        .node()
        .events_after(None)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|envelope| match envelope.event {
            NodeEvent::EntriesCopied { entries, .. } => entries
                .iter()
                .filter(|entry| !description.contains(entry.subject.ty()))
                .count(),
            _ => 0,
        })
        .sum())
}

/// The nodes that wrote the Set entries `node` holds for a photo's thumbnail.
fn thumbnail_writers(node: &PhotoNode, photo: &PhotoId) -> Result<Vec<NodeId>, String> {
    let subject = Subject::Entity(EntityRef::new(Thumbnail::TYPE_NAME, photo.as_ref()));
    Ok(node
        .node
        .node()
        .held_entries(&subject)
        .map_err(|error| error.to_string())?
        .into_iter()
        .filter(|held| ChangeKind::from(&held.entry.change) == ChangeKind::Set)
        .map(|held| held.entry.id.node)
        .collect())
}

fn offers(node: &PhotoNode) -> usize {
    node.node
        .node()
        .entities::<WorkOffer>()
        .map(|offers| offers.items_snapshot().len())
        .unwrap_or_default()
}

fn claimer(node: &PhotoNode, photo: &PhotoId) -> Option<NodeId> {
    node.node
        .node()
        .entities::<WorkClaim>()
        .ok()?
        .items_snapshot()
        .into_iter()
        .find(|claim| claim.item.id.as_ref() == photo.as_ref())
        .map(|claim| claim.node)
}

fn quick() -> WorkPace {
    WorkPace {
        parallel: std::num::NonZeroUsize::MIN,
        ..WorkPace::every(Duration::from_millis(400))
    }
}

/// A mesh of `devices`, each a principal of its own, with album `trip` made on the laptop.
async fn trip(devices: &[Device]) -> Result<(Mesh, AlbumId), String> {
    let mesh = Mesh::start(devices).await?;
    let album = AlbumId::from("trip");
    mesh.get(Laptop)?.create_album(&album, "Trip")?;
    Ok((mesh, album))
}

/// A mesh of `devices`, all nodes of one principal, with album `trip` made on the laptop.
async fn household_trip(devices: &[Device]) -> Result<(Mesh, AlbumId), String> {
    let mesh = Mesh::household(devices).await?;
    let album = AlbumId::from("trip");
    mesh.get(Laptop)?.create_album(&album, "Trip")?;
    Ok((mesh, album))
}

fn grants(node: &PhotoNode) -> Result<usize, String> {
    Ok(node
        .node
        .node()
        .entities::<EntityGrant>()
        .map_err(|error| error.to_string())?
        .snapshot()
        .len())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn my_own_devices_need_no_sharing() -> TestResult {
    let mine = [Laptop, Phone, HomeBox];
    let (mesh, album) = household_trip(&mine).await?;
    let (beach, original) = (PhotoId::from("beach"), fake_image(1, 100_000));
    let (laptop, phone) = (mesh.get(Laptop)?, mesh.get(Phone)?);
    laptop.watch(&album)?;
    laptop.add_photo(&album, &beach, (4, 3), &original).await?;

    mesh.on_all(&mine, "every device lists the album", |node| {
        Ok(album_ids(node)? == ["trip"])
    })
    .await?;
    assert_eq!(
        (photo_ids(phone, &album)?, phone.original(&beach)?),
        (Vec::new(), None),
        "a device lists what its principal owns and keeps only what it chooses"
    );

    phone.watch(&album)?;
    eventually("the phone keeps the album it chose", || {
        Ok(phone.original(&beach)?.as_ref() == Some(&original))
    })
    .await?;
    set_caption(phone, &beach, "from the phone")?;
    eventually("a change on the phone reaches the laptop", || {
        Ok(caption(laptop, &album, &beach)?.as_deref() == Some("from the phone"))
    })
    .await?;

    let made_on_phone = AlbumId::from("made-on-the-phone");
    phone.create_album(&made_on_phone, "Made on the phone")?;
    mesh.on_all(
        &mine,
        "an album made on the phone is listed everywhere, the home box included",
        |node| Ok(album_ids(node)?.len() == 2),
    )
    .await?;
    for device in mine {
        let node = mesh.get(device)?;
        assert_eq!(grants(node)?, 0, "nothing was shared with {device}");
        assert_eq!(node.own_nodes()?.len(), 3, "{device} lists its three nodes");
        assert!(node.given()?.is_empty());
    }
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_friend_reaches_only_what_was_shared() -> TestResult {
    let mesh = Mesh::bare(&[Laptop, Phone, HomeBox, Tv]).await?;
    let me = mesh.get(Laptop)?.start_principal("Ada")?;
    mesh.join(Phone, Laptop)?;
    let friend = mesh.get(HomeBox)?.start_principal("Grace")?;
    mesh.join(Tv, HomeBox)?;
    let (laptop, friends_box, friends_tv) = (mesh.get(Laptop)?, mesh.get(HomeBox)?, mesh.get(Tv)?);
    eventually("the friend's TV acts for the friend", || {
        Ok(friends_tv.principal().ok().as_ref() == Some(&friend))
    })
    .await?;

    let (trip, private) = (AlbumId::from("trip"), AlbumId::from("private"));
    laptop.create_album(&trip, "Trip")?;
    laptop.create_album(&private, "Private")?;
    let beach = PhotoId::from("beach");
    laptop
        .add_photo(&trip, &beach, (4, 3), &fake_image(1, 1_000))
        .await?;
    mesh.link(HomeBox, Laptop)?;
    for album in [&trip, &private] {
        friends_box.watch(album)?;
    }
    eventually("the friend's node knows whom the laptop acts for", || {
        Ok(friends_box
            .acts_for(laptop.node.address().id)?
            .is_some_and(|(principal, name)| principal == me && name == "Ada"))
    })
    .await?;
    assert_eq!(
        (
            album_ids(friends_box)?,
            friends_box.rows(&PhotosWithAlbums {})?.len()
        ),
        (Vec::<String>::new(), 0),
        "a friend who links and asks is sent nothing that was not shared"
    );

    laptop.share(&trip, friend, PermissionRole::Viewer)?;
    eventually("the shared album reaches the friend", || {
        Ok(album_ids(friends_box)? == ["trip"] && photo_ids(friends_box, &trip)? == ["beach"])
    })
    .await?;
    eventually("the notice reaches the friend's other node", || {
        Ok(friends_tv.given()?.iter().any(|given| {
            given.album == trip
                && given.title == "Trip"
                && given.from == me
                && given.from_name == "Ada"
                && given.role == PermissionRole::Viewer
        }))
    })
    .await?;
    assert!(
        album_ids(friends_tv)?.is_empty(),
        "the notice says what was given without bringing the album"
    );
    assert!(
        mesh.get(Phone)?.given()?.is_empty(),
        "a notice names the principal it was given to and reaches nobody else"
    );
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_02_watching_an_album_keeps_a_copy() -> TestResult {
    let (mesh, album) = trip(&[Laptop, HomeBox, Phone]).await?;
    let (beach, original) = (PhotoId::from("beach"), fake_image(1, 100_000));
    let laptop = mesh.get(Laptop)?;
    laptop.add_photo(&album, &beach, (4, 3), &original).await?;
    for watcher in [HomeBox, Phone] {
        mesh.share(Laptop, &album, watcher, PermissionRole::Viewer)?;
        mesh.link(watcher, Laptop)?;
        mesh.get(watcher)?.watch(&album)?;
    }

    let watchers = [HomeBox, Phone];
    mesh.on_all(
        &watchers,
        "both watchers hold the album and its photo",
        |node| {
            Ok(album_ids(node)? == ["trip"] && node.original(&beach)?.as_ref() == Some(&original))
        },
    )
    .await?;
    set_caption(laptop, &beach, "at the beach")?;
    mesh.on_all(&watchers, "a later change reaches both copies", |node| {
        Ok(caption(node, &album, &beach)?.as_deref() == Some("at the beach"))
    })
    .await?;
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roles_today_the_cast_declares_labels() -> TestResult {
    let mesh = Mesh::household(&[Phone, HomeBox, Tv]).await?;
    let phone = mesh.get(Phone)?;
    eventually(
        "the phone holds the record of each node of its principal",
        || {
            [HomeBox, Tv].into_iter().try_fold(true, |all, device| {
                Ok(all
                    && phone
                        .node_record(mesh.get(device)?.node.address().id)?
                        .is_some())
            })
        },
    )
    .await?;
    for device in [HomeBox, Tv] {
        let record = phone
            .node_record(mesh.get(device)?.node.address().id)?
            .ok_or("a record went away")?;
        assert_eq!(
            record.keeping,
            device.keeping(),
            "{device} says how much it keeps"
        );
        assert_eq!(
            record.id,
            mesh.get(device)?.key(),
            "{device} is known by its key"
        );
    }
    let home_box = mesh.get(HomeBox)?.node.address().id;
    eventually(
        "the TV, which links only the phone, lists the home box too",
        || Ok(mesh.get(Tv)?.node_record(home_box)?.is_some()),
    )
    .await?;
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_linked_node_that_did_not_ask_receives_nothing() -> TestResult {
    let (mesh, album) = trip(&[Laptop, Phone, Tv]).await?;
    let beach = PhotoId::from("beach");
    let laptop = mesh.get(Laptop)?;
    laptop
        .add_photo(&album, &beach, (4, 3), &fake_image(1, 1000))
        .await?;
    // NOTE(ts): the TV is shared with and linked, so only its not watching keeps it empty.
    for device in [Phone, Tv] {
        mesh.share(Laptop, &album, device, PermissionRole::Viewer)?;
        mesh.link(device, Laptop)?;
    }
    mesh.get(Phone)?.watch(&album)?;
    set_caption(laptop, &beach, "changed")?;
    mesh.on_all(&[Phone], "the watcher holds the change", |node| {
        Ok(caption(node, &album, &beach)?.as_deref() == Some("changed"))
    })
    .await?;

    let tv = mesh.get(Tv)?;
    assert_eq!(
        album_ids(tv)?,
        Vec::<String>::new(),
        "the TV lists no album"
    );
    assert_eq!(copied_entries(tv)?, 0, "the TV copied no entry");
    assert!(tv.follows()?.is_empty(), "the TV follows nothing");
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_photo_in_two_albums_reaches_a_watcher_of_one() -> TestResult {
    let mesh = Mesh::start(&[Laptop, HomeBox, Phone]).await?;
    let (a, b, shared) = (AlbumId::from("a"), AlbumId::from("b"), PhotoId::from("p"));
    let original = fake_image(5, 200_011);
    let laptop = mesh.get(Laptop)?;
    laptop.create_album(&a, "A")?;
    laptop.create_album(&b, "B")?;
    laptop.add_photo(&a, &shared, (4, 3), &original).await?;
    laptop.run(PlaceInAlbum {
        album: b.clone(),
        photo: shared.clone(),
    })?;
    for (watcher, album) in [(Phone, &b), (HomeBox, &a)] {
        mesh.share(Laptop, album, watcher, PermissionRole::Viewer)?;
        mesh.link(watcher, Laptop)?;
        mesh.get(watcher)?.watch(album)?;
    }
    mesh.on_all(&[HomeBox], "the watcher of A holds A", |node| {
        Ok(photo_ids(node, &a)? == ["p"])
    })
    .await?;
    mesh.on_all(
        &[Phone],
        "the watcher of B holds the photo and its bytes",
        |node| {
            Ok(
                photo_ids(node, &b)? == ["p"]
                    && node.original(&shared)?.as_ref() == Some(&original),
            )
        },
    )
    .await?;

    let phone = mesh.get(Phone)?;
    assert_eq!(album_ids(phone)?, ["b"], "album A did not reach the phone");
    assert_eq!(photo_ids(phone, &a)?, Vec::<String>::new());
    assert_eq!(
        phone
            .node
            .node()
            .edge::<InAlbum>(&a, &shared)
            .map_err(|error| error.to_string())?,
        None,
        "the edge from A to the photo did not reach the phone"
    );
    let row = phone
        .view(&PhotosWithAlbums {})?
        .get_value(&Arc::from("p"))
        .ok_or("the phone lists the photo")?;
    assert_eq!(
        row.albums
            .iter()
            .map(|album| album.album.to_string())
            .collect::<Vec<_>>(),
        ["b"]
    );
    mesh.shutdown().await
}

/// Following state, error and batch count: what a follower sees of a walk.
fn seen_from(node: &PhotoNode, album: &AlbumId) -> Result<Option<(WalkLinkState, u64)>, String> {
    let walk = myko_federation::Walk::from::<myko_photos_harness::core::Album>(album);
    Ok(node
        .follows()?
        .into_iter()
        .find(|status| status.walk == walk)
        .filter(|status| status.last_error.is_none())
        .map(|status| (status.link, status.batches)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_11_an_entity_grant_decides_what_a_watcher_receives() -> TestResult {
    let mesh = Mesh::start(&[Laptop, HomeBox, Phone]).await?;
    let (private, open, ghost) = (
        AlbumId::from("private"),
        AlbumId::from("open"),
        AlbumId::from("ghost"),
    );
    let (kept, shown) = (PhotoId::from("kept"), PhotoId::from("shown"));
    let laptop = mesh.get(Laptop)?;
    let original = fake_image(2, 5000);
    for (album, photo) in [(&private, &kept), (&open, &shown)] {
        laptop.create_album(album, album.as_ref())?;
        laptop.add_photo(album, photo, (4, 3), &original).await?;
    }
    // Nothing is shared with the phone; the home box gets the open album only.
    mesh.share(Laptop, &open, HomeBox, PermissionRole::Full)?;
    for watcher in [HomeBox, Phone] {
        mesh.link(watcher, Laptop)?;
    }
    mesh.get(HomeBox)?.watch(&open)?;
    mesh.get(HomeBox)?.watch(&private)?;
    let phone = mesh.get(Phone)?;
    phone.watch(&private)?;
    phone.watch(&ghost)?;

    mesh.on_all(
        &[HomeBox],
        "the shared album reaches the home box",
        |node| Ok(photo_ids(node, &open)? == ["shown"]),
    )
    .await?;
    eventually("the phone follows both albums", || {
        Ok([&private, &ghost]
            .into_iter()
            .map(|album| seen_from(phone, album))
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .all(|seen| seen.is_some_and(|(link, _)| link == WalkLinkState::Following)))
    })
    .await?;
    assert_eq!(
        seen_from(phone, &private)?,
        seen_from(phone, &ghost)?,
        "following an album it was not shown looks like following one that does not exist"
    );
    for device in [HomeBox, Phone] {
        let node = mesh.get(device)?;
        assert!(
            !album_ids(node)?.contains(&"private".to_owned()),
            "{device} holds nothing of an album nobody shared with it"
        );
    }
    assert_eq!(
        copied_entries(phone)?,
        0,
        "default deny: the phone copied nothing"
    );

    set_caption(laptop, &kept, "before the grant")?;
    mesh.share(Laptop, &private, Phone, PermissionRole::Viewer)?;
    mesh.on_all(
        &[Phone],
        "a grant given later delivers the whole album",
        |node| {
            Ok(
                caption(node, &private, &kept)?.as_deref() == Some("before the grant")
                    && node.original(&kept)?.as_ref() == Some(&original),
            )
        },
    )
    .await?;

    mesh.unshare(Laptop, &private, Phone)?;
    mesh.share(Laptop, &open, Phone, PermissionRole::Viewer)?;
    phone.watch(&open)?;
    mesh.on_all(&[Phone], "the phone holds the open album", |node| {
        Ok(photo_ids(node, &open)? == ["shown"])
    })
    .await?;
    set_caption(laptop, &kept, "after the grant was removed")?;
    set_caption(laptop, &shown, "later still")?;
    mesh.on_all(
        &[Phone],
        "a change made later in a shared album arrives",
        |node| Ok(caption(node, &open, &shown)?.as_deref() == Some("later still")),
    )
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        caption(phone, &private, &kept)?.as_deref(),
        Some("before the grant"),
        "a removed grant stops further changes; what was copied stays"
    );
    assert!(
        !album_ids(mesh.get(HomeBox)?)?.contains(&"private".to_owned()),
        "the home box was never shown the private album"
    );
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_11_a_grant_and_its_removal_travel_with_the_album() -> TestResult {
    let (mesh, album) = trip(&[Laptop, HomeBox, Phone]).await?;
    let beach = PhotoId::from("beach");
    let (laptop, home_box, phone) = (mesh.get(Laptop)?, mesh.get(HomeBox)?, mesh.get(Phone)?);
    laptop
        .add_photo(&album, &beach, (4, 3), &fake_image(1, 3000))
        .await?;
    // Only the laptop grants. The phone links only the home box, which granted nothing.
    mesh.share(Laptop, &album, HomeBox, PermissionRole::Full)?;
    mesh.share(Laptop, &album, Phone, PermissionRole::Viewer)?;
    mesh.link(HomeBox, Laptop)?;
    home_box.watch(&album)?;
    mesh.link(Phone, HomeBox)?;
    phone.watch(&album)?;
    mesh.on_all(
        &[Phone],
        "a holder that granted nothing serves the phone by the laptop's grant",
        |node| Ok(photo_ids(node, &album)? == ["beach"]),
    )
    .await?;
    set_caption(home_box, &beach, "from the home box")?;
    mesh.on_all(&[Phone], "and sends it its own changes", |node| {
        Ok(caption(node, &album, &beach)?.as_deref() == Some("from the home box"))
    })
    .await?;

    mesh.unshare(Laptop, &album, Phone)?;
    // NOTE(ts): a new photo, not another caption: the laptop links nobody, so its caption
    // would be a concurrent save against the home box's.
    let dunes = PhotoId::from("dunes");
    laptop
        .add_photo(&album, &dunes, (4, 3), &fake_image(2, 3000))
        .await?;
    mesh.on_all(&[HomeBox], "the home box keeps receiving", |node| {
        Ok(photo_ids(node, &album)? == ["beach", "dunes"])
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        photo_ids(phone, &album)?,
        ["beach"],
        "the home box heard the grant was taken back and stopped serving the phone"
    );
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_shared_album_flows_both_ways_after_one_share_and_one_watch() -> TestResult {
    let (mesh, album) = trip(&[Laptop, Phone, Tv]).await?;
    let (beach, dunes) = (PhotoId::from("beach"), PhotoId::from("dunes"));
    let (laptop, phone, tv) = (mesh.get(Laptop)?, mesh.get(Phone)?, mesh.get(Tv)?);
    laptop
        .add_photo(&album, &beach, (4, 3), &fake_image(1, 3000))
        .await?;
    // The owner watches its own album and links whom it shares with: the app's `album new`
    // and `share` do both. The one share and the one watch are the lines marked below.
    laptop.watch(&album)?;
    mesh.link(Laptop, Phone)?;
    mesh.link(Phone, Laptop)?;
    for other in [Laptop, Phone] {
        mesh.link(Tv, other)?;
    }
    tv.watch(&album)?;

    mesh.share(Laptop, &album, Phone, PermissionRole::Full)?; // the one share
    phone.watch(&album)?; // the one watch
    mesh.on_all(&[Phone], "the phone holds the album", |node| {
        Ok(photo_ids(node, &album)? == ["beach"])
    })
    .await?;

    set_caption(phone, &beach, "captioned on the phone")?;
    let original = fake_image(2, 70_009);
    phone.add_photo(&album, &dunes, (4, 3), &original).await?;
    mesh.on_all(
        &[Laptop],
        "what the phone changed and added reaches the laptop",
        |node| {
            Ok(
                caption(node, &album, &beach)?.as_deref() == Some("captioned on the phone")
                    && node.original(&dunes)?.as_ref() == Some(&original),
            )
        },
    )
    .await?;
    set_caption(laptop, &dunes, "captioned on the laptop")?;
    mesh.on_all(
        &[Phone],
        "what the laptop changes in the phone's photo reaches the phone",
        |node| Ok(caption(node, &album, &dunes)?.as_deref() == Some("captioned on the laptop")),
    )
    .await?;
    assert_eq!(
        (copied_entries(tv)?, album_ids(tv)?),
        (0, Vec::<String>::new()),
        "the TV links both, watches the album and was named by no grant, so neither sent it anything"
    );
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_original_arrives_complete_and_reassembles() -> TestResult {
    let (mesh, album) = trip(&[Laptop, HomeBox, Phone]).await?;
    let panorama = PhotoId::from("panorama");
    let original = fake_image(8, 12 * 1024 * 1024 + 17);
    for watcher in [HomeBox, Phone] {
        mesh.share(Laptop, &album, watcher, PermissionRole::Viewer)?;
        mesh.link(watcher, Laptop)?;
        mesh.get(watcher)?.watch(&album)?;
    }
    mesh.get(Laptop)?
        .add_photo(&album, &panorama, (12, 3), &original)
        .await?;
    mesh.on_all(
        &[HomeBox, Phone],
        "the original, written by three commands, is complete on both watchers",
        |node| Ok(node.original(&panorama)?.as_ref() == Some(&original)),
    )
    .await?;
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_04_any_holder_does_what_the_work_list_says_is_missing() -> TestResult {
    let circle = [Laptop, GpuBox, Phone];
    let (mut mesh, album) = household_trip(&circle).await?;
    mesh.gather(Laptop, &album, &circle)?;
    for (device, cost) in [(GpuBox, 1), (Phone, 2)] {
        mesh.get(device)?.offer_thumbnails(&album, cost)?;
    }
    let beach = PhotoId::from("beach");
    mesh.get(Laptop)?
        .add_photo(&album, &beach, (4, 3), &fake_image(3, 2000))
        .await?;
    mesh.on_all(
        &circle,
        "every holder lists the photo as missing its thumbnail",
        |node| Ok(offers(node) == 2 && node.rows(&ThumbnailsMissing {})?.len() == 1),
    )
    .await?;

    // The node that added the photo goes away before anyone does the work.
    mesh.stop(Laptop).await?;
    for device in [GpuBox, Phone] {
        mesh.get(device)?
            .make_thumbnails(quick(), |photo, _| Ok(sketch(photo)))?;
    }
    mesh.on_all(&[GpuBox, Phone], "a holder made the thumbnail", |node| {
        has_thumbnail(node, &album, &beach)
    })
    .await?;
    mesh.open(Laptop).await?;
    mesh.on_all(&circle, "the saved result left every node's list", |node| {
        Ok(has_thumbnail(node, &album, &beach)? && node.rows(&ThumbnailsMissing {})?.is_empty())
    })
    .await?;
    for device in circle {
        assert_eq!(
            grants(mesh.get(device)?)?,
            0,
            "nodes of one principal did the work with nothing granted"
        );
    }
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_06_the_cheapest_candidate_makes_the_one_thumbnail() -> TestResult {
    let circle = [Laptop, GpuBox, Phone];
    let (mesh, album) = household_trip(&circle).await?;
    mesh.gather(Laptop, &album, &circle)?;
    for (device, cost) in [(Laptop, 5), (GpuBox, 1), (Phone, 9)] {
        mesh.get(device)?.offer_thumbnails(&album, cost)?;
    }
    mesh.on_all(&circle, "every node holds every offer", |node| {
        Ok(offers(node) == 3)
    })
    .await?;
    for device in circle {
        mesh.get(device)?
            .make_thumbnails(quick(), |photo, _| Ok(sketch(photo)))?;
    }
    let photos = (0..4)
        .map(|index| PhotoId::from(format!("p{index}")))
        .collect::<Vec<_>>();
    for (photo, device) in photos.iter().zip(circle.iter().cycle()) {
        mesh.get(*device)?
            .add_photo(&album, photo, (4, 3), &fake_image(9, 500))
            .await?;
    }
    mesh.on_all(&circle, "every node holds every thumbnail", |node| {
        photos.iter().try_fold(true, |all, photo| {
            Ok(all && has_thumbnail(node, &album, photo)?)
        })
    })
    .await?;
    // Long enough for the second and third in line to have stepped in, had the result not left
    // their lists.
    tokio::time::sleep(Duration::from_millis(1_000)).await;

    let cheapest = mesh.get(GpuBox)?.node_id();
    for device in circle {
        let node = mesh.get(device)?;
        for photo in &photos {
            assert_eq!(
                thumbnail_writers(node, photo)?,
                [cheapest],
                "{device} holds one saved thumbnail for {photo}, made by the cheapest candidate"
            );
        }
        let expected = match device {
            GpuBox => WorkTally {
                saved: 4,
                ..WorkTally::default()
            },
            _ => WorkTally::default(),
        };
        assert_eq!(node.thumbnail_tally()?, expected, "{device}'s attempts");
    }
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rule_06_another_holder_steps_in_when_the_claimer_is_gone() -> TestResult {
    let circle = [Laptop, GpuBox, Phone];
    let (mut mesh, album) = household_trip(&circle).await?;
    mesh.gather(Laptop, &album, &circle)?;
    for (device, cost) in [(Phone, 1), (GpuBox, 2), (Laptop, 3)] {
        mesh.get(device)?.offer_thumbnails(&album, cost)?;
    }
    mesh.on_all(&circle, "every node holds every offer", |node| {
        Ok(offers(node) == 3)
    })
    .await?;
    // The phone claims first, starts, and never finishes.
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    mesh.get(Phone)?.make_thumbnails(quick(), move |_, _| {
        let _released = held.lock().map(|held| held.recv());
        Err(WorkError::new("the phone went away"))
    })?;
    for device in [GpuBox, Laptop] {
        mesh.get(device)?
            .make_thumbnails(quick(), |photo, _| Ok(sketch(photo)))?;
    }
    let beach = PhotoId::from("beach");
    mesh.get(Laptop)?
        .add_photo(&album, &beach, (4, 3), &fake_image(4, 700))
        .await?;
    let phone = mesh.get(Phone)?.node_id();
    mesh.on_all(
        &circle,
        "every node saw the phone claim the photo",
        |node| Ok(claimer(node, &beach) == Some(phone)),
    )
    .await?;
    for device in circle {
        assert!(
            !has_thumbnail(mesh.get(device)?, &album, &beach)?,
            "nobody made the thumbnail while the claim stood"
        );
    }

    mesh.stop(Phone).await?;
    drop(release);
    let left = [GpuBox, Laptop];
    mesh.on_all(&left, "the two nodes left hold the thumbnail", |node| {
        has_thumbnail(node, &album, &beach)
    })
    .await?;
    tokio::time::sleep(quick().step_in * 2).await;
    let next = mesh.get(GpuBox)?.node_id();
    for device in left {
        let node = mesh.get(device)?;
        assert_eq!(
            thumbnail_writers(node, &beach)?,
            [next],
            "{device}: the next in line made the one thumbnail"
        );
        assert_eq!(
            claimer(node, &beach),
            Some(next),
            "its claim replaced the one that ran out"
        );
    }
    assert_eq!(mesh.get(Laptop)?.thumbnail_tally()?, WorkTally::default());
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_watcher_away_or_restarted_catches_up_and_keeps_its_watches() -> TestResult {
    let (mut mesh, album) = trip(&[Laptop, HomeBox, Phone]).await?;
    let (beach, dunes) = (PhotoId::from("beach"), PhotoId::from("dunes"));
    mesh.get(Laptop)?
        .add_photo(&album, &beach, (4, 3), &fake_image(1, 3000))
        .await?;
    // The phone reaches the laptop's album only through the home box, which serves it by the
    // laptop's grant.
    mesh.share(Laptop, &album, HomeBox, PermissionRole::Full)?;
    mesh.link(HomeBox, Laptop)?;
    mesh.get(HomeBox)?.watch(&album)?;
    mesh.share(Laptop, &album, Phone, PermissionRole::Viewer)?;
    mesh.link(Phone, HomeBox)?;
    mesh.get(Phone)?.watch(&album)?;
    mesh.on_all(
        &[Phone],
        "the phone holds the album through the home box",
        |node| Ok(photo_ids(node, &album)? == ["beach"]),
    )
    .await?;

    mesh.stop(Phone).await?;
    let laptop = mesh.get(Laptop)?;
    set_caption(laptop, &beach, "changed while away")?;
    let original = fake_image(2, 70_009);
    laptop.add_photo(&album, &dunes, (4, 3), &original).await?;
    mesh.on_all(&[HomeBox], "the home box holds what changed", |node| {
        Ok(node.original(&dunes)?.as_ref() == Some(&original))
    })
    .await?;

    let phone = mesh.open(Phone).await?;
    eventually("the phone, reopened from disk, catches up", || {
        Ok(
            caption(phone, &album, &beach)?.as_deref() == Some("changed while away")
                && phone.original(&dunes)?.as_ref() == Some(&original),
        )
    })
    .await?;
    assert!(
        phone
            .follows()?
            .iter()
            .all(|status| status.resumed_from.is_some()),
        "the phone kept its watch and resumed from where it was"
    );
    set_caption(mesh.get(Laptop)?, &dunes, "after the return")?;
    let phone = mesh.get(Phone)?;
    eventually("a change made after the return arrives", || {
        Ok(caption(phone, &album, &dunes)?.as_deref() == Some("after the return"))
    })
    .await?;
    mesh.shutdown().await
}
