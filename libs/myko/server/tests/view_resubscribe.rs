//! A view-map watch can ask for a fresh initial response on its connection.
#![allow(clippy::panic_in_result_fn)]

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use myko::{
    client::{MykoClient, ViewMapWatch},
    core::view::ViewRequest,
    entities::demo::{
        DemoStatus, DemoStatusId, DemoTask, DemoTaskId, DemoTaskWithStatus, GetDemoTasksWithStatus,
    },
    hyphae::{Gettable as _, MapDiff, Signal, Watchable as _},
    wire::ViewSampleRate,
};
use myko_server::{GatewayAccess, MykoServer, router::route_connection_with_access};
use tokio::net::TcpListener;

type Result<T = ()> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// Upper bound for every wait, from `MYKO_TEST_DEADLINE_MS`; 0 disables it.
fn deadline() -> Option<Duration> {
    let ms = std::env::var("MYKO_TEST_DEADLINE_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(10_000);
    (ms != 0).then(|| Duration::from_millis(ms))
}

async fn until(what: &str, mut condition: impl FnMut() -> bool) -> Result {
    let started = Instant::now();
    while !condition() {
        if deadline().is_some_and(|limit| started.elapsed() > limit) {
            return Err(format!("timed out waiting for {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

async fn gateway(server: Arc<MykoServer>) -> Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let task = tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let ctx = Arc::new(server.ctx());
            let info = server.server_info();
            tokio::spawn(async move {
                route_connection_with_access(stream, peer, ctx, info, GatewayAccess::Full).await
            });
        }
    });
    Ok((addr, task))
}

fn status() -> DemoStatus {
    DemoStatus {
        id: DemoStatusId::from("todo"),
        name: "To do".into(),
        color: "gray".into(),
        emoji: "-".into(),
    }
}

fn task(id: &str) -> DemoTask {
    DemoTask {
        id: DemoTaskId::from(id),
        title: id.to_owned(),
        completed: false,
        status_id: DemoStatusId::from("todo"),
    }
}

fn server_with(ids: &[&str]) -> Result<Arc<MykoServer>> {
    let server = Arc::new(MykoServer::builder().build());
    server.ctx().set(&status())?;
    for id in ids {
        server.ctx().set(&task(id))?;
    }
    Ok(server)
}

fn ids(watch: &ViewMapWatch<DemoTaskWithStatus>) -> Vec<String> {
    let mut ids: Vec<String> = watch
        .map()
        .keys_snapshot()
        .iter()
        .map(ToString::to_string)
        .collect();
    ids.sort();
    ids
}

/// Every value `ready` takes, in order.
fn record_ready(
    watch: &ViewMapWatch<DemoTaskWithStatus>,
) -> (Arc<Mutex<Vec<bool>>>, myko::hyphae::SubscriptionGuard) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let guard = watch.ready().subscribe(move |signal| {
        if let Signal::Value(value) = signal {
            sink.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(**value);
        }
    });
    (seen, guard)
}

fn connected(addr: SocketAddr) -> MykoClient {
    let client = MykoClient::new_with_auto_reconnect(false);
    client.set_address(Some(format!("ws://{addr}/myko")));
    client
}

#[tokio::test]
async fn resubscribe_replaces_a_stale_map_with_the_server_snapshot() -> Result {
    let server = server_with(&["a", "b"])?;
    let (addr, gateway_task) = gateway(server.clone()).await?;
    let client = connected(addr);
    // A very slow sample rate holds every diff on the server, so the client
    // keeps rows the server has already removed.
    let rate = ViewSampleRate::try_from(0.001)?;
    let watch = client.watch_view_map_state(
        ViewRequest::new(GetDemoTasksWithStatus {}).with_sample_rate(Some(rate)),
    );
    until("initial snapshot", || watch.ready().get()).await?;
    assert_eq!(ids(&watch), ["a", "b"]);

    server.ctx().del(&task("a"))?;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(ids(&watch), ["a", "b"], "the delete must still be held");

    let (seen, _guard) = record_ready(&watch);
    watch.resubscribe()?;
    assert!(
        !watch.ready().get(),
        "ready drops as soon as resubscribe runs"
    );
    until("fresh snapshot", || watch.ready().get()).await?;
    assert_eq!(ids(&watch), ["b"]);
    let seen = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(seen.first(), Some(&true));
    assert!(
        seen.windows(2).any(|pair| pair == [false, true]),
        "{seen:?}"
    );

    client.close();
    gateway_task.abort();
    Ok(())
}

#[tokio::test]
async fn diffs_after_resubscribe_arrive_exactly_once() -> Result {
    let server = server_with(&["a"])?;
    let (addr, gateway_task) = gateway(server.clone()).await?;
    let client = connected(addr);
    let watch = client.watch_view_map_state(GetDemoTasksWithStatus {});
    until("initial snapshot", || watch.ready().get()).await?;

    watch.resubscribe()?;
    until("fresh snapshot", || watch.ready().get()).await?;

    let inserts = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = inserts.clone();
    let _diffs = watch.map().subscribe_diffs(move |diff| {
        fn collect(diff: &MapDiff<Arc<str>, Arc<DemoTaskWithStatus>>, out: &mut Vec<String>) {
            match diff {
                MapDiff::Insert { key, .. } | MapDiff::Update { key, .. } => {
                    out.push(key.to_string());
                }
                MapDiff::Batch { changes } => {
                    for change in changes {
                        collect(change, out);
                    }
                }
                MapDiff::Initial { .. } | MapDiff::Remove { .. } => {}
            }
        }
        collect(
            diff,
            &mut sink
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
    });

    server.ctx().set(&task("b"))?;
    server.ctx().set(&task("c"))?;
    until("live inserts", || ids(&watch) == ["a", "b", "c"]).await?;
    // Leave room for a duplicate from a leaked subscription to show up.
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut inserts = inserts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    inserts.sort();
    assert_eq!(inserts, ["b", "c"]);

    client.close();
    gateway_task.abort();
    Ok(())
}

#[tokio::test]
async fn resubscribe_while_disconnected_recovers_on_connect() -> Result {
    let server = server_with(&["a"])?;
    let (addr, gateway_task) = gateway(server.clone()).await?;
    let client = MykoClient::new_with_auto_reconnect(false);
    let watch = client.watch_view_map_state(GetDemoTasksWithStatus {});

    watch.resubscribe()?;
    assert!(!watch.ready().get());
    assert!(watch.error().get().is_none());

    client.set_address(Some(format!("ws://{addr}/myko")));
    until("snapshot after connect", || watch.ready().get()).await?;
    assert_eq!(ids(&watch), ["a"]);

    client.close();
    gateway_task.abort();
    Ok(())
}

#[tokio::test]
async fn clones_share_the_fresh_snapshot() -> Result {
    let server = server_with(&["a", "b"])?;
    let (addr, gateway_task) = gateway(server.clone()).await?;
    let client = connected(addr);
    let rate = ViewSampleRate::try_from(0.001)?;
    let watch = client.watch_view_map_state(
        ViewRequest::new(GetDemoTasksWithStatus {}).with_sample_rate(Some(rate)),
    );
    let other = watch.clone();
    until("initial snapshot", || other.ready().get()).await?;

    server.ctx().del(&task("b"))?;
    let (seen, _guard) = record_ready(&other);
    watch.resubscribe()?;
    assert!(!other.ready().get());
    until("fresh snapshot", || other.ready().get()).await?;
    assert_eq!(ids(&watch), ["a"]);
    assert_eq!(ids(&other), ["a"]);
    assert!(
        seen.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .windows(2)
            .any(|pair| pair == [false, true])
    );

    client.close();
    gateway_task.abort();
    Ok(())
}
