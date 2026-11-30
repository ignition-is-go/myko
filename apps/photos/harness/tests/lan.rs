//! Two LAN nodes find each other without a pasted address.

use myko_photos_harness::{
    Device, LanDiscoveryStatus, Network, PhotoNode, Share,
    core::{AlbumId, Albums},
    eventually,
};

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lan_node_links_a_nearby_one_and_watches_its_album() -> Result<(), String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let laptop = PhotoNode::open(
        Device::Laptop,
        &directory.path().join("laptop"),
        Network::Lan,
    )
    .await?;
    let phone =
        PhotoNode::open(Device::Phone, &directory.path().join("phone"), Network::Lan).await?;
    laptop.enable_discovery("laptop-on-the-lan".to_owned())?;
    phone.enable_discovery("phone-on-the-lan".to_owned())?;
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

    let album = AlbumId::from("trip");
    laptop.create_album(&album, "Trip")?;
    laptop.share(&album, phone.principal(), Share::Watch)?;

    eventually("the phone sees the laptop nearby", || {
        Ok(phone
            .nearby()?
            .iter()
            .any(|node| node.display_name == "laptop-on-the-lan"))
    })
    .await?;
    let seen = phone
        .nearby()?
        .into_iter()
        .find(|node| node.display_name == "laptop-on-the-lan")
        .ok_or("the laptop left the nearby list")?;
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
