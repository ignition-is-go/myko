//! What a node says about itself, and which other nodes learn of it: the
//! nodes that act for the same principal.

use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use myko::{
    MykoApplication,
    entities::{
        node::{KeepingRole, Node, NodeConnection, NodeKey, NodePresence, NodePresenceId},
        principal::PrincipalId,
    },
};
use myko_federation::{AccessPolicy, DenyAllAccessPolicy, PermissionRole};
use myko_node::{
    CreatePrincipal, Link, NodeProfile, NodeRuntime, RenameNode, Vouch, Watch, dial, slip_walk,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

async fn open(directory: &Path, profile: NodeProfile) -> Result<NodeRuntime, myko_node::NodeError> {
    NodeRuntime::open_loopback_application_with_policy(
        directory,
        Duration::from_millis(20),
        MykoApplication::linked(),
        profile,
        |_: &_| -> Result<Arc<dyn AccessPolicy>, _> { Ok(Arc::new(DenyAllAccessPolicy)) },
    )
    .await
}

fn link(from: &NodeRuntime, to: &NodeRuntime) -> Result<(), myko::AppError> {
    from.application()
        .exec_command(Link {
            reference: to.descriptor().into(),
        })
        .map(drop)
}

/// Links two nodes both ways and makes them nodes of one new principal: the
/// first creates it and vouches for the second.
async fn same_principal(first: &NodeRuntime, second: &NodeRuntime) -> TestResult {
    link(first, second)?;
    link(second, first)?;
    first.application().exec_command(CreatePrincipal {
        principal: PrincipalId::from("the-owner"),
        name: "Owner".to_owned(),
        label: None,
    })?;
    second.application().exec_command(Watch {
        walk: slip_walk(&second.node_key()),
    })?;
    first.application().exec_command(Vouch {
        node: second.node_key(),
        role: PermissionRole::Full,
    })?;
    eventually("the second node carries its slip", || {
        matches!(second.slip(), Ok(Some(_)))
    })
    .await?;
    Ok(())
}

/// The `Node` a node holds under `key`, its own or a copy.
fn held(on: &NodeRuntime, key: &NodeKey) -> Option<Arc<Node>> {
    on.node()
        .entities::<Node>()
        .ok()?
        .get_value(&Arc::<str>::from(key.as_ref()))
}

fn held_presence(on: &NodeRuntime, key: &NodeKey) -> Option<Arc<NodePresence>> {
    on.node()
        .entities::<NodePresence>()
        .ok()?
        .get_value(&Arc::<str>::from(
            NodePresenceId::from(key.as_ref()).as_ref(),
        ))
}

fn keys_held(on: &NodeRuntime) -> Result<Vec<String>, myko_node::NodeError> {
    let mut keys: Vec<String> = on
        .node()
        .entities::<Node>()?
        .snapshot()
        .into_iter()
        .map(|(key, _)| key.to_string())
        .collect();
    keys.sort();
    Ok(keys)
}

async fn eventually(what: &str, done: impl Fn() -> bool) -> Result<(), String> {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > Duration::from_secs(20) {
            return Err(format!("timed out waiting until {what}"));
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}

fn name_of(on: &NodeRuntime, key: &NodeKey) -> Option<String> {
    held(on, key).map(|node| node.name.clone())
}

#[tokio::test]
async fn nodes_of_one_principal_see_each_others_name_hardware_and_roles() -> TestResult {
    let directories = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(
        directories.0.path(),
        NodeProfile::new(KeepingRole::Archive).with_model("Mac mini"),
    )
    .await?;
    let tablet = open(
        directories.1.path(),
        NodeProfile::new(KeepingRole::Cached).with_model("iPad"),
    )
    .await?;
    desk.application().exec_command(RenameNode {
        name: "desk".to_owned(),
    })?;
    tablet.application().exec_command(RenameNode {
        name: "tablet".to_owned(),
    })?;
    same_principal(&desk, &tablet).await?;

    let (desk_key, tablet_key) = (desk.node_key(), tablet.node_key());
    eventually("each node holds the other's record", || {
        name_of(&desk, &tablet_key).as_deref() == Some("tablet")
            && name_of(&tablet, &desk_key).as_deref() == Some("desk")
    })
    .await?;
    let seen = held(&tablet, &desk_key).ok_or("the desk's record went away")?;
    assert_eq!(seen.hardware.model.as_deref(), Some("Mac mini"));
    assert_eq!(
        seen.hardware.hostname.as_deref(),
        Some(myko_discovery::machine_hostname().as_str())
    );
    assert_eq!(seen.keeping, KeepingRole::Archive);
    let seen = held(&desk, &tablet_key).ok_or("the tablet's record went away")?;
    assert_eq!(seen.hardware.model.as_deref(), Some("iPad"));
    assert_eq!(seen.keeping, KeepingRole::Cached);

    tablet.application().exec_command(RenameNode {
        name: "kitchen tablet".to_owned(),
    })?;
    eventually("the desk sees the tablet's new name", || {
        name_of(&desk, &tablet_key).as_deref() == Some("kitchen tablet")
    })
    .await?;

    desk.shutdown().await?;
    tablet.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn presence_says_how_to_reach_a_node_and_the_link_says_whether_it_answers() -> TestResult {
    let directories = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let desk = open(directories.0.path(), NodeProfile::new(KeepingRole::Archive)).await?;
    let tablet = open(directories.1.path(), NodeProfile::new(KeepingRole::Cached)).await?;
    let guest = open(directories.2.path(), NodeProfile::new(KeepingRole::Cached)).await?;
    same_principal(&desk, &tablet).await?;
    link(&guest, &desk)?;
    let desk_key = desk.node_key();

    eventually(
        "the tablet holds the desk's presence and is connected",
        || {
            held_presence(&tablet, &desk_key).is_some()
                && tablet.node_connection(&desk_key).ok() == Some(NodeConnection::Connected)
        },
    )
    .await?;
    let presence = held_presence(&tablet, &desk_key).ok_or("the presence went away")?;
    assert_eq!(
        dial(&presence).map(|address| address.endpoint.id),
        Some(desk.address().id),
        "a copied presence names the endpoint to dial"
    );
    assert_eq!(
        desk.node_connection(&guest.node_key())?,
        NodeConnection::Absent,
        "the desk does not link the guest, so it follows nothing there"
    );
    eventually("the guest sees that the desk answers", || {
        guest.node_connection(&desk_key).ok() == Some(NodeConnection::Connected)
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        held_presence(&guest, &desk_key).is_none() && held(&guest, &desk_key).is_none(),
        "a node that acts for nobody links and is not told where the desk is"
    );
    guest.shutdown().await?;

    desk.shutdown().await?;
    eventually("the tablet sees the desk away", || {
        tablet.node_connection(&desk_key).ok() == Some(NodeConnection::Absent)
    })
    .await?;
    assert!(
        held_presence(&tablet, &desk_key).is_some(),
        "a copied presence stays; only the link says whether the node answers"
    );
    tablet.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_restart_keeps_the_nodes_key_and_its_name() -> TestResult {
    let directory = tempfile::tempdir()?;
    let node = open(directory.path(), NodeProfile::new(KeepingRole::Cached)).await?;
    let key = node.node_key();
    node.application().exec_command(RenameNode {
        name: "studio".to_owned(),
    })?;
    let first_start = held_presence(&node, &key)
        .ok_or("no presence after open")?
        .started_at
        .clone();
    node.shutdown().await?;

    let reopened = open(
        directory.path(),
        NodeProfile::new(KeepingRole::Archive).with_model("Mac Studio"),
    )
    .await?;
    assert_eq!(reopened.node_key(), key);
    let own = held(&reopened, &key).ok_or("the node lost its record")?;
    assert_eq!(own.name, "studio");
    assert_eq!(
        own.keeping,
        KeepingRole::Archive,
        "the role is the one given at open"
    );
    assert_eq!(own.hardware.model.as_deref(), Some("Mac Studio"));
    let presence = held_presence(&reopened, &key).ok_or("no presence after reopen")?;
    assert_ne!(
        presence.started_at, first_start,
        "presence is rewritten each start"
    );
    reopened.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_node_of_no_principal_holds_only_its_own_record() -> TestResult {
    let directories = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let desk = open(directories.0.path(), NodeProfile::new(KeepingRole::Archive)).await?;
    let tablet = open(directories.1.path(), NodeProfile::new(KeepingRole::Cached)).await?;
    let stranger = open(directories.2.path(), NodeProfile::new(KeepingRole::Cached)).await?;
    same_principal(&desk, &tablet).await?;
    link(&stranger, &desk)?;
    link(&desk, &stranger)?;
    eventually("the pair hold each other's records", || {
        held(&desk, &tablet.node_key()).is_some() && held(&tablet, &desk.node_key()).is_some()
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(keys_held(&stranger)?, vec![stranger.node_key().to_string()]);
    let mut pair = vec![desk.node_key().to_string(), tablet.node_key().to_string()];
    pair.sort();
    assert_eq!(
        keys_held(&desk)?,
        pair,
        "the desk holds nothing of the stranger"
    );

    desk.shutdown().await?;
    tablet.shutdown().await?;
    stranger.shutdown().await?;
    Ok(())
}
