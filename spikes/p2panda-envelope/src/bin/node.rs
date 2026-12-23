//! Two processes catch up one log over iroh 1.7 with p2panda-sync's LogSync.
//!
//! `node serve <file> <n>`  write n entries, print id and address to <file>, serve.
//!   Each new connection first reads one u32: entries to append before syncing.
//! `node fetch <file>`      sync, then ask the server to append more, resync (resume).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use iroh::endpoint::presets;
use iroh::{Endpoint, EndpointAddr, EndpointId, RelayMode};
use p2panda_envelope_spike::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ALPN: &[u8] = b"spike/p2panda-log/0";
const NODE: [u8; 32] = [7; 32];

async fn bind() -> Result<Endpoint> {
    Ok(Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Disabled)
        .clear_address_lookup()
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await?)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("serve") => serve(&args[2], args[3].parse()?).await,
        Some("fetch") => fetch(&args[2]).await,
        _ => anyhow::bail!("usage: serve <file> <n> | fetch <file>"),
    }
}

async fn serve(file: &str, n: u32) -> Result<()> {
    let store = MemStore::default();
    let writer = Arc::new(Mutex::new(Writer::new(NODE)));
    let append = |count: u32| {
        let mut w = writer.lock().unwrap();
        for i in 0..count {
            let e = Entry::new(NODE, "acme_items::Widget@3", format!("s{i}").as_bytes(), &change_300());
            store.ingest(w.write(chain_id(1), &e));
        }
    };
    append(n);
    let author = writer.lock().unwrap().key.verifying_key();
    let ep = bind().await?;
    let addr = ep.bound_sockets().into_iter().find(|a| a.is_ipv4()).context("no ipv4")?;
    let local: SocketAddr = ([127, 0, 0, 1], addr.port()).into();
    std::fs::write(file, format!("{}\n{}\n{}\n", ep.id(), local, author.to_hex()))?;
    while let Some(inc) = ep.accept().await {
        let conn = inc.await?;
        let (mut send, mut recv) = conn.accept_bi().await?;
        let mut more = [0u8; 4];
        recv.read_exact(&mut more).await?;
        append(u32::from_le_bytes(more));
        send.write_all(&[1]).await?;
        let (sink, stream) = bridge(recv, send);
        let logs = BTreeMap::from([(author, vec![chain_id(1)])]);
        let (m, _) = run_session(store.clone(), store.clone(), logs, sink, stream).await?;
        eprintln!("serve: sent_ops={} sent_bytes={}", m.sent_operations, m.sent_bytes);
        conn.closed().await;
    }
    Ok(())
}

async fn session(ep: &Endpoint, addr: &EndpointAddr, store: &MemStore, author: p2panda_core::VerifyingKey, more: u32) -> Result<()> {
    let conn = ep.connect(addr.clone(), ALPN).await?;
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(&more.to_le_bytes()).await?;
    let mut ack = [0u8; 1];
    recv.read_exact(&mut ack).await?;
    let (sink, stream) = bridge(recv, send);
    let logs = BTreeMap::from([(author, vec![chain_id(1)])]);
    let t = std::time::Instant::now();
    let (m, r) = run_session(store.clone(), store.clone(), logs, sink, stream).await?;
    let audit = store.audit(&author, &chain_id(1));
    println!(
        "RESULT iroh_session more={more} received_ops={} new={} recv_bytes={} ms={:.1} height={:?} lost={} broken={}",
        r.len(),
        r.iter().filter(|x| **x == Ingest::New).count(),
        m.received_bytes,
        t.elapsed().as_secs_f64() * 1e3,
        audit.height,
        audit.lost.len(),
        audit.broken_links.len()
    );
    conn.close(0u32.into(), b"done");
    Ok(())
}

async fn fetch(file: &str) -> Result<()> {
    let text = std::fs::read_to_string(file)?;
    let mut lines = text.lines();
    let id: EndpointId = lines.next().context("id")?.parse()?;
    let sock: SocketAddr = lines.next().context("addr")?.parse()?;
    let author_hex = lines.next().context("author")?;
    let mut kb = [0u8; 32];
    for (i, b) in kb.iter_mut().enumerate() {
        *b = u8::from_str_radix(&author_hex[i * 2..i * 2 + 2], 16)?;
    }
    let author = p2panda_core::VerifyingKey::from_bytes(&kb)?;
    let addr = EndpointAddr::new(id).with_ip_addr(sock);
    let ep = bind().await?;
    let store = MemStore::default();
    session(&ep, &addr, &store, author, 0).await?;
    // Gap: the server appends 500 entries while we are disconnected. Resume.
    session(&ep, &addr, &store, author, 500).await?;
    session(&ep, &addr, &store, author, 0).await?;
    ep.close().await;
    Ok(())
}
