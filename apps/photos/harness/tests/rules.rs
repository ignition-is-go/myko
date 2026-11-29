//! One test per numbered rule on the docs site (`apps/docs-site/content/guide.html`; list the rules with
//! `python3 apps/docs-site/check_docs.py apps/docs-site --rules`), plus roles/spans and the come-back flow.
//!
//! Tests for behaviour that exists run. Tests for unbuilt rules are ignored
//! specs whose reason quotes the design, so `cargo test -- --ignored --list`
//! is the roadmap.
#![allow(clippy::expect_used, clippy::panic)]

use myko_photos_harness::{
    Copying, Device, Mesh, PhotoNode, Role, Share, album_grant,
    core::{
        AddPhoto, AlbumId, CreateAlbum, GetAllOriginalChunks, GetAllPhotos, PhotoId,
        RecordThumbnail, SetCaption, fake_image, reassemble,
    },
    eventually,
};

type TestResult = Result<(), String>;

async fn create_album(node: &PhotoNode, id: &str) -> Result<AlbumId, String> {
    let album_id = AlbumId::from(id);
    node.exec(CreateAlbum {
        album_id: album_id.clone(),
        title: format!("{id} album"),
    })
    .await?;
    Ok(album_id)
}

async fn add_photo(
    node: &PhotoNode,
    album: &AlbumId,
    id: &str,
    seed: u64,
    len: usize,
) -> Result<PhotoId, String> {
    let photo_id = PhotoId::from(id);
    node.exec(AddPhoto {
        album_id: album.clone(),
        photo_id: photo_id.clone(),
        caption: String::new(),
        width: 4,
        height: 3,
        original: fake_image(seed, len),
    })
    .await?;
    Ok(photo_id)
}

// ---- Rule 1 ------------------------------------------------------------------------------------

#[tokio::test]
async fn rule_01_a_save_shows_up_right_away() -> TestResult {
    let mesh = Mesh::start(&[Device::Laptop]).await?;
    let laptop = mesh.get(Device::Laptop)?;
    let album = create_album(laptop, "trip").await?;
    let photo = add_photo(laptop, &album, "beach", 1, 100).await?;
    let captioned = laptop
        .exec(SetCaption {
            album_id: album.clone(),
            photo_id: photo,
            caption: "sunset".to_owned(),
        })
        .await?;

    // NOTE(ts): read right after the command returns, with no wait: that is the rule.
    let albums = laptop.albums(laptop.node_id(), &album)?;
    let photos = laptop.local_items(laptop.node_id(), &album, GetAllPhotos {})?;
    mesh.shutdown().await?;
    if albums.len() != 1
        || photos != vec![captioned]
        || photos.first().map(|p| p.caption.as_str()) != Some("sunset")
    {
        return Err(format!(
            "laptop did not see its own saves at once: {albums:?} {photos:?}"
        ));
    }
    Ok(())
}

// ---- Rule 2 ------------------------------------------------------------------------------------

/// Today's copying: per-peer replication, switched on by `AddPeer`, carries the
/// album, photo, and every original chunk to the home box.
#[tokio::test]
async fn rule_02_today_per_peer_copying_carries_album_to_home_box() -> TestResult {
    let mesh = Mesh::start(&[Device::Laptop, Device::HomeBox]).await?;
    let laptop = mesh.get(Device::Laptop)?;
    let home = mesh.get(Device::HomeBox)?;
    let album = create_album(laptop, "family").await?;
    let original_len = myko_photos_harness::core::CHUNK_BYTES * 2 + 17;
    let photo_id = add_photo(laptop, &album, "portrait", 9, original_len).await?;

    mesh.follow(Device::HomeBox, Device::Laptop).await?;
    let origin = laptop.node_id();
    eventually("home box never received the laptop's album", || {
        Ok(home.albums(origin, &album)?.len() == 1
            && home
                .local_items(origin, &album, GetAllOriginalChunks {})?
                .len()
                == 3)
    })
    .await?;

    let photos = home.local_items(origin, &album, GetAllPhotos {})?;
    let chunks = home.local_items(origin, &album, GetAllOriginalChunks {})?;
    let photo = photos
        .iter()
        .find(|photo| photo.id == photo_id)
        .ok_or("photo missing on home box")?;
    let restored = reassemble(photo, &chunks);
    mesh.shutdown().await?;
    if restored != Some(fake_image(9, original_len)) {
        return Err("home box could not reassemble the original from replicated chunks".to_owned());
    }
    Ok(())
}

#[tokio::test]
#[ignore = "rule 2 not built: copying is a per-peer switch (SetPeerReplication), separate from watching; \
            opening a watch does not add a scope to the ReplicationSelection"]
async fn rule_02_watching_an_album_keeps_a_copy_by_role() -> TestResult {
    let mesh = Mesh::start(&[Device::Laptop, Device::Phone]).await?;
    let laptop = mesh.get(Device::Laptop)?;
    let phone = mesh.get(Device::Phone)?;
    let album = create_album(laptop, "watched").await?;
    // NOTE(ts): spec: the phone only reads (watches) the album remotely; no AddPeer.
    let _photos = phone.read_remote_photos(laptop, &album).await?;
    mesh.shutdown().await?;
    Err("spec: the phone should now hold a cached copy without per-peer copying".to_owned())
}

// ---- Rule 3 ------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 3 partly built: CommandState has Replicating and Replicated, but nothing in production \
            reports a copy back"]
async fn rule_03_save_is_not_backed_up_until_another_node_has_it() -> TestResult {
    Err(
        "spec: a phone save reads 'not backed up' until the home box copies it, then 'backed up'"
            .to_owned(),
    )
}

// ---- Rule 4 ------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 4 not built: commands route to the node that advertises the service or holds an execution \
            assignment; nothing lets any copy-holding node do the work"]
async fn rule_04_any_node_holding_the_album_may_make_thumbnails() -> TestResult {
    Err(
        "spec: with the laptop gone, the GPU box records thumbnails for the laptop's album"
            .to_owned(),
    )
}

// ---- Rule 5 ------------------------------------------------------------------------------------

/// The work list as a pure view over replicated items: laptop and home box
/// compute the same "photos with no thumbnail", and saving a thumbnail removes
/// the item on both. Built from app code; the framework has no work-list pattern.
#[tokio::test]
async fn rule_05_every_copy_computes_the_same_thumbnail_work_list() -> TestResult {
    let mesh = Mesh::start(&[Device::Laptop, Device::HomeBox]).await?;
    let laptop = mesh.get(Device::Laptop)?;
    let home = mesh.get(Device::HomeBox)?;
    let album = create_album(laptop, "work").await?;
    let first = add_photo(laptop, &album, "p1", 1, 64).await?;
    let second = add_photo(laptop, &album, "p2", 2, 64).await?;
    mesh.follow(Device::HomeBox, Device::Laptop).await?;
    let origin = laptop.node_id();
    let expected = vec![first.clone(), second.clone()];
    eventually("home box work list never matched the laptop's", || {
        Ok(home.missing_thumbnails(origin, &album)? == expected)
    })
    .await?;
    if laptop.missing_thumbnails(origin, &album)? != expected {
        return Err("laptop computed a different work list".to_owned());
    }

    laptop
        .exec(RecordThumbnail {
            album_id: album.clone(),
            photo_id: first,
            bytes: fake_image(3, 8),
        })
        .await?;
    eventually(
        "saved thumbnail never removed the item on the home box",
        || Ok(home.missing_thumbnails(origin, &album)? == vec![second.clone()]),
    )
    .await?;
    mesh.shutdown().await
}

// ---- Rule 6 ------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 6 not built: nodes advertise services (AdvertisedService); resources, claims, expiry, and \
            costs are not in the framework"]
async fn rule_06_cheapest_candidate_claims_thumbnail_work() -> TestResult {
    Err("spec: the GPU box declares the lowest cost, is first in line, and claims each thumbnail item".to_owned())
}

// ---- Rule 7 ------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 7 not built: concurrent edits to one item resolve by node ID with no signal; collision \
            detection from parent links and pending alternates do not exist"]
async fn rule_07_colliding_captions_leave_a_pending_alternate() -> TestResult {
    Err("spec: phone and laptop caption one photo offline; one stays, the other is a pending alternate".to_owned())
}

// ---- Rule 8 ------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 8 not built: the voting primitive exists (control_quorum, control_chain) but a general \
            strict command does not"]
async fn rule_08_strict_album_delete_is_refused_without_a_guarantee() -> TestResult {
    Err("spec: a strict command is refused when one acting node cannot be guaranteed".to_owned())
}

// ---- Rule 9 ------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 9 not built: grants name a principal; ownership by a person across devices is not modeled"]
async fn rule_09_a_person_owns_the_album_not_the_laptop() -> TestResult {
    Err(
        "spec: the album is owned by a person; phone and laptop both hold copies on their behalf"
            .to_owned(),
    )
}

// ---- Rule 10 -----------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 10 partly built: nodes have identities and DelegationRecord exists, but nothing ties \
            devices to a person on this branch"]
async fn rule_10_phone_carries_a_slip_acting_as_its_owner() -> TestResult {
    Err("spec: the phone's slip lets the home box treat it as the owner".to_owned())
}

// ---- Rule 11 -----------------------------------------------------------------------------------

/// A `ScopeGrant` on the album lets the laptop read and subscribe to the home
/// box's album; without it, and after it is taken back, a new read is refused.
#[tokio::test]
async fn rule_11_grant_lets_laptop_read_and_removal_stops_it() -> TestResult {
    let mesh = Mesh::start(&[Device::Laptop, Device::HomeBox]).await?;
    let laptop = mesh.get(Device::Laptop)?;
    let home = mesh.get(Device::HomeBox)?;
    let album = create_album(home, "archive").await?;
    let photo = add_photo(home, &album, "old", 4, 32).await?;

    home.serve_grants(Vec::new())?;
    let before = laptop.read_remote_photos(home, &album).await;

    home.serve_grants(vec![album_grant(&album, laptop.principal(), Share::Watch)])?;
    let granted = laptop.read_remote_photos(home, &album).await;

    home.serve_grants(Vec::new())?;
    let after = laptop.read_remote_photos(home, &album).await;
    mesh.shutdown().await?;

    if before.is_ok() {
        return Err("laptop read the album before any grant".to_owned());
    }
    let granted = granted.map_err(|error| format!("granted read failed: {error}"))?;
    if granted.iter().map(|p| &p.id).collect::<Vec<_>>() != vec![&photo] {
        return Err(format!("granted read returned {granted:?}"));
    }
    if after.is_ok() {
        return Err("laptop still read the album after the grant was removed".to_owned());
    }
    Ok(())
}

#[tokio::test]
#[ignore = "rule 11 not built: ordering removals ahead of data is not built; a removal does not cut an \
            already-open subscription or travel as a signed slip"]
async fn rule_11_removal_is_applied_before_newer_data_is_served() -> TestResult {
    Err("spec: after the grant is taken back, the laptop's open subscription receives no newer photos".to_owned())
}

// ---- Rule 12 -----------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 12 not built on this branch: Myko 6 has groups, roles, and memberships, stored outside the \
            event log"]
async fn rule_12_family_team_owns_and_shares_the_album() -> TestResult {
    Err(
        "spec: a family team identity owns the album and publishes its signed member list"
            .to_owned(),
    )
}

// ---- Rule 13 -----------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "rule 13 not built: peers are added one at a time (AddPeer); LAN discovery exists, introductions \
            do not"]
async fn rule_13_introduced_devices_connect_directly() -> TestResult {
    Err(
        "spec: the home box introduces the TV to the laptop; afterwards they connect directly"
            .to_owned(),
    )
}

// ---- Roles and spans ---------------------------------------------------------------------------

/// Today's stand-in: the cast only declares role labels; no node acts on a role.
#[test]
fn roles_today_the_cast_declares_labels() {
    assert_eq!(Device::HomeBox.role(), Role::Archive);
    assert_eq!(Device::Tv.role(), Role::Screen);
    for device in [Device::Phone, Device::Laptop, Device::GpuBox] {
        assert_eq!(device.role(), Role::Cached);
    }
}

#[tokio::test]
#[ignore = "roles not built: dropping history, spans, and the archive check are not built; every node keeps \
            everything"]
async fn roles_tv_keeps_nothing_and_cached_drops_only_once_archived() -> TestResult {
    Err(
        "spec: the TV stores nothing; the phone drops old history only after the home box holds it"
            .to_owned(),
    )
}

#[tokio::test]
#[ignore = "spans not built: nodes do not state the span they have reliable information for"]
async fn spans_returning_phone_asks_the_archive_for_older_history() -> TestResult {
    Err("spec: the phone's span starts late, so it compares against the home box whose span covers it".to_owned())
}

// ---- Coming back -------------------------------------------------------------------------------

/// Step 1 of coming back, as far as today's code goes: the phone saves while
/// the home box is not copying from it, then copying resumes and the save arrives.
#[tokio::test]
async fn come_back_step_1_saves_made_offline_arrive_on_reconnect() -> TestResult {
    let mesh = Mesh::start(&[Device::Phone, Device::HomeBox]).await?;
    let phone = mesh.get(Device::Phone)?;
    let home = mesh.get(Device::HomeBox)?;
    mesh.follow(Device::HomeBox, Device::Phone).await?;
    mesh.set_copying(Device::HomeBox, Device::Phone, Copying::Off)
        .await?;

    let album = create_album(phone, "offline").await?;
    let photo = add_photo(phone, &album, "snap", 5, 48).await?;
    let origin = phone.node_id();
    if !home.albums(origin, &album)?.is_empty() {
        return Err("home box copied while copying was off".to_owned());
    }

    mesh.set_copying(Device::HomeBox, Device::Phone, Copying::On)
        .await?;
    eventually("phone's offline save never reached the home box", || {
        Ok(home
            .local_items(origin, &album, GetAllPhotos {})?
            .iter()
            .any(|p| p.id == photo))
    })
    .await?;
    mesh.unfollow(Device::HomeBox, Device::Phone).await?;
    mesh.shutdown().await
}

#[tokio::test]
#[ignore = "come-back steps 2-6 not built: collision detection from parent links and pending alternates \
            do not exist; a save replaces the whole item (MutationOperation::Set)"]
async fn come_back_colliding_save_becomes_a_question_not_a_change() -> TestResult {
    Err("spec: different-field edits merge; same-field edits keep the mesh's version and send an alternate".to_owned())
}
