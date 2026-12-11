//! Real sockets. Silent death is simulated by dropping the client's packets
//! with iptables inside a private network namespace, so nothing comes back,
//! not even a TCP ACK, exactly as when a cable is pulled. A userspace proxy
//! that stops forwarding cannot simulate this on its own: its kernel would
//! keep acknowledging.
#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    net::SocketAddr,
    process::Command,
    sync::Arc,
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use myko_server::{MykoServer, router::route_connection};
use tokio::net::{TcpListener, TcpStream};

const CHILD: &str = "MYKO_LIVENESS_NETNS";

/// Runs `test` inside `unshare -rn`; returns false in the parent after the child ran.
fn in_netns(test: &str) -> bool {
    if std::env::var_os(CHILD).is_some() {
        sh("ip link set lo up");
        return true;
    }
    let out = Command::new("unshare")
        .args([
            "-rn",
            std::env::current_exe().unwrap().to_str().unwrap(),
            test,
            "--exact",
            "--nocapture",
            "--include-ignored",
            "--test-threads=1",
        ])
        .env(CHILD, "1")
        .output()
        .expect("unshare");
    print!("{}", String::from_utf8_lossy(&out.stdout));
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    false
}

fn sh(cmd: &str) {
    assert!(
        Command::new("sh")
            .args(["-c", cmd])
            .status()
            .unwrap()
            .success(),
        "{cmd}"
    );
}

fn blackhole(port: u16) {
    sh(&format!("iptables -A INPUT -p tcp --sport {port} -j DROP"));
}

async fn serve() -> (Arc<MykoServer>, SocketAddr) {
    let server = Arc::new(MykoServer::builder().build());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let runtime = server.clone();
    tokio::spawn(async move {
        while let Ok((stream, peer)) = listener.accept().await {
            let server = runtime.clone();
            tokio::spawn(async move {
                route_connection(stream, peer, Arc::new(server.ctx()), server.server_info()).await
            });
        }
    });
    (server, addr)
}

/// Forwards bytes both ways and never looks inside them.
async fn proxy(upstream: SocketAddr) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut outbound = TcpStream::connect(upstream).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    });
    addr
}

fn clients(server: &MykoServer) -> usize {
    server
        .ctx()
        .registry
        .get_or_create("Client")
        .snapshot()
        .len()
}

/// A client that reads, so tungstenite answers every ping. Returns its local port.
async fn connect(addr: SocketAddr) -> (u16, tokio::task::JoinHandle<()>) {
    let (socket, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/myko"))
        .await
        .unwrap();
    let port = match socket.get_ref() {
        tokio_tungstenite::MaybeTlsStream::Plain(stream) => stream.local_addr().unwrap().port(),
        _ => panic!("plain ws"),
    };
    let reader = tokio::spawn(async move {
        let (_write, mut read) = socket.split();
        while let Some(Ok(_)) = read.next().await {}
    });
    (port, reader)
}

async fn wait_for_clients(server: &MykoServer, want: usize, limit: Duration) -> Duration {
    let start = Instant::now();
    while clients(server) != want {
        assert!(
            start.elapsed() < limit,
            "still {} clients after {limit:?}",
            clients(server)
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    start.elapsed()
}

#[tokio::test]
#[ignore = "needs unprivileged user namespaces (unshare -rn), which CI runners deny; run with --ignored"]
async fn a_blackholed_client_is_dropped_within_six_seconds() {
    if !in_netns("a_blackholed_client_is_dropped_within_six_seconds") {
        return;
    }
    let (server, addr) = serve().await;
    let (port, _reader) = connect(addr).await;
    wait_for_clients(&server, 1, Duration::from_secs(2)).await;
    let before = myko_server::ws_handler::ws_liveness_disconnects();
    blackhole(port);
    let took = wait_for_clients(&server, 0, Duration::from_secs(10)).await;
    println!("blackholed client dropped after {took:?}");
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_millis(6500),
        "{took:?}"
    );
    assert_eq!(
        myko_server::ws_handler::ws_liveness_disconnects(),
        before + 1
    );
}

#[tokio::test]
#[ignore = "needs unprivileged user namespaces (unshare -rn), which CI runners deny; run with --ignored"]
async fn a_client_behind_a_forwarding_proxy_that_dies_is_dropped() {
    if !in_netns("a_client_behind_a_forwarding_proxy_that_dies_is_dropped") {
        return;
    }
    let (server, addr) = serve().await;
    let via = proxy(addr).await;
    let (port, _reader) = connect(via).await;
    wait_for_clients(&server, 1, Duration::from_secs(2)).await;
    blackhole(port);
    let took = wait_for_clients(&server, 0, Duration::from_secs(10)).await;
    println!("client behind proxy dropped after {took:?}");
    assert!(
        took >= Duration::from_secs(5) && took < Duration::from_millis(6500),
        "{took:?}"
    );
}

#[tokio::test]
async fn a_healthy_idle_client_stays_connected() {
    let (server, addr) = serve().await;
    let (_port, reader) = connect(addr).await;
    wait_for_clients(&server, 1, Duration::from_secs(2)).await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert_eq!(clients(&server), 1);
    assert!(!reader.is_finished(), "server closed a healthy idle client");
}

#[test]
fn a_server_stall_does_not_drop_healthy_clients() {
    let server_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let handle = server_rt.handle().clone();
    let (server, addr) = server_rt.block_on(serve());
    std::thread::spawn(move || server_rt.block_on(std::future::pending::<()>()));
    let client_rt = tokio::runtime::Runtime::new().unwrap();
    client_rt.block_on(async {
        let (_port, reader) = connect(addr).await;
        wait_for_clients(&server, 1, Duration::from_secs(2)).await;
        let before = myko_server::ws_handler::ws_liveness_disconnects();
        handle.spawn(async { std::thread::sleep(Duration::from_secs(8)) });
        tokio::time::sleep(Duration::from_secs(12)).await;
        assert_eq!(clients(&server), 1);
        assert!(
            !reader.is_finished(),
            "server stall dropped a healthy client"
        );
        assert_eq!(myko_server::ws_handler::ws_liveness_disconnects(), before);
    });
}
