use std::{sync::Arc, time::Duration};

use myko::{MykoApplication, entities::node::KeepingRole};
use myko_federation::{AccessPolicy, DenyAllAccessPolicy};
use myko_node::{
    ConfigureLanDiscovery, LanDiscoverySetting, LanDiscoveryStatus, LanPresence, NearbyNodesView,
    NodeProfile, NodeRuntime,
};

/// Opens a node the way an application that serves nothing does: every
/// linked handler, and a policy that refuses every remote caller.
async fn open_serving_nothing(data_dir: &std::path::Path) -> Result<NodeRuntime, String> {
    NodeRuntime::open_loopback_application_with_policy(
        data_dir,
        Duration::from_millis(20),
        MykoApplication::linked(),
        NodeProfile::new(KeepingRole::Cached),
        |_: &_| -> Result<Arc<dyn AccessPolicy>, _> { Ok(Arc::new(DenyAllAccessPolicy)) },
    )
    .await
    .map_err(|error| error.to_string())
}

fn held_setting(node: &NodeRuntime) -> Result<Option<LanDiscoverySetting>, String> {
    Ok(node
        .node()
        .entities::<LanDiscoverySetting>()
        .map_err(|error| error.to_string())?
        .snapshot()
        .into_iter()
        .next()
        .map(|(_, setting)| setting.as_ref().clone()))
}

#[tokio::test]
async fn a_node_that_serves_nothing_can_still_configure_lan_discovery() -> Result<(), String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let node = open_serving_nothing(directory.path()).await?;
    let configured = node
        .application()
        .exec_command(ConfigureLanDiscovery {
            presence: LanPresence::Hidden,
        })
        .map_err(|error| error.to_string())?;
    if configured.presence != LanPresence::Hidden {
        return Err(format!("unexpected setting: {configured:?}"));
    }
    if held_setting(&node)?.as_ref() != Some(&configured) {
        return Err("the node does not hold the setting it just saved".to_owned());
    }
    node.application().watch_view(&NearbyNodesView {
        source_node: node.node().node_id(),
    })?;
    node.shutdown().await.map_err(|error| error.to_string())?;

    let reopened = open_serving_nothing(directory.path()).await?;
    if held_setting(&reopened)?.as_ref() != Some(&configured) {
        return Err("LAN discovery setting did not survive restart".to_owned());
    }
    reopened.shutdown().await.map_err(|error| error.to_string())
}

#[tokio::test]
async fn a_loopback_node_says_why_it_does_not_advertise() -> Result<(), String> {
    let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
    let node = open_serving_nothing(directory.path()).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let status = loop {
        let status = node
            .lan_discovery_status()
            .map_err(|error| error.to_string())?;
        if status != LanDiscoveryStatus::Settling || tokio::time::Instant::now() >= deadline {
            break status;
        }
        tokio::task::yield_now().await;
    };
    node.shutdown().await.map_err(|error| error.to_string())?;
    if status != LanDiscoveryStatus::LoopbackOnly {
        return Err(format!("loopback node reported {status:?}"));
    }
    Ok(())
}

/// The setting as the build before nodes described themselves saved it.
#[derive(serde::Serialize)]
struct PreviousLanDiscoverySetting {
    id: String,
    display_name: String,
    hostname: String,
    presence: LanPresence,
}

#[test]
fn a_setting_saved_by_the_previous_build_keeps_whether_it_advertises() -> Result<(), String> {
    let saved = serde_json::to_vec(&PreviousLanDiscoverySetting {
        id: "previous".to_owned(),
        display_name: "home-box".to_owned(),
        hostname: "desk.local".to_owned(),
        presence: LanPresence::Hidden,
    })
    .map_err(|error| error.to_string())?;
    let read: LanDiscoverySetting =
        serde_json::from_slice(&saved).map_err(|error| error.to_string())?;
    if read.presence != LanPresence::Hidden {
        return Err(format!("the previous setting read as {read:?}"));
    }
    Ok(())
}
