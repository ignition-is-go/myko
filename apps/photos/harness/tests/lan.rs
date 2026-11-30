//! Two LAN nodes find each other without a pasted address.

use myko_photos_harness::{
    Device, LanDiscoveryStatus, Network, PermissionRole, PhotoNode,
    core::{AlbumId, Albums},
    eventually,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lan_node_links_a_nearby_one_and_watches_its_album() -> Result<(), String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let laptop = PhotoNode::open(
        Device::Laptop,
        Some("ThinkPad".to_owned()),
        &directory.path().join("laptop"),
        Network::Lan,
    )
    .await?;
    let phone = PhotoNode::open(
        Device::Phone,
        Some("iPhone".to_owned()),
        &directory.path().join("phone"),
        Network::Lan,
    )
    .await?;
    laptop.rename("laptop-on-the-lan".to_owned())?;
    phone.rename("phone-on-the-lan".to_owned())?;
    laptop.enable_discovery()?;
    phone.enable_discovery()?;
    for node in [&laptop, &phone] {
        eventually("discovery has started", || {
            match node.discovery_status()? {
                LanDiscoveryStatus::Browsing => Ok(true),
                LanDiscoveryStatus::Settling => Ok(false),
                other => Err(format!("{}: discovery is {other:?}", node.device)),
            }
        })
        .await?;
    }

    laptop.start_principal("Ada")?;
    phone.start_principal("Grace")?;
    let album = AlbumId::from("trip");
    laptop.create_album(&album, "Trip")?;
    laptop.share(&album, phone.principal()?, PermissionRole::Viewer)?;

    eventually("the phone sees the laptop nearby", || {
        Ok(phone
            .nearby()?
            .iter()
            .any(|node| node.node.name == "laptop-on-the-lan"))
    })
    .await?;
    let seen = phone
        .nearby()?
        .into_iter()
        .find(|node| node.node.name == "laptop-on-the-lan")
        .ok_or("the laptop left the nearby list")?;
    if seen.node.hardware.model.as_deref() != Some("ThinkPad")
        || seen.node.keeping != Device::Laptop.keeping()
    {
        return Err(format!("the laptop describes itself wrongly: {:?}", seen.node));
    }
    phone.link(seen.descriptor)?;
    phone.watch(&album)?;

    eventually("the phone holds the laptop's album", || {
        Ok(phone
            .rows(&Albums {})?
            .iter()
            .any(|row| row.id.as_ref() == album.as_ref()))
    })
    .await?;
    phone.close().await?;
    laptop.close().await
}
