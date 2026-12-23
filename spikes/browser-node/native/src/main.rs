//! Native side of the spike.
//!
//! `relay <port>`                 run a plain-HTTP relay on 127.0.0.1
//! `serve <relay-url>`            echo server; prints its endpoint id
//! `bench <relay-url> <peer-id> <pings> <bytes>`  dial a peer and benchmark
//! `journal <dir> <entries> <batch>`  redb write rate on a native file, for comparison

use std::{net::SocketAddr, time::Instant};

use anyhow::{Result, bail};
use redb::{ReadableDatabase, ReadableTableMetadata};
use iroh::RelayUrl;
use iroh_relay::server::{RelayConfig, Server, ServerConfig};
use spike_common as common;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("relay") => {
            let port: u16 = args[1].parse()?;
            let mut config = ServerConfig::default();
            config.relay = Some(RelayConfig::new(SocketAddr::from(([127, 0, 0, 1], port))));
            let server = Server::spawn(config).await?;
            println!("relay http://{}", server.http_addr().unwrap());
            tokio::signal::ctrl_c().await?;
            server.shutdown().await?;
        }
        Some("serve") => {
            let relay: RelayUrl = args[1].parse()?;
            let ep = common::bind(&relay, None).await?;
            println!("id {}", ep.id());
            while let Some(incoming) = ep.accept().await {
                tokio::spawn(async move {
                    match incoming.await {
                        Ok(conn) => {
                            if let Err(e) = common::serve_connection(conn).await {
                                eprintln!("serve error: {e:#}");
                            }
                        }
                        Err(e) => eprintln!("accept error: {e:#}"),
                    }
                });
            }
        }
        Some("bench") => {
            let relay: RelayUrl = args[1].parse()?;
            let peer = common::parse_id(&args[2])?;
            let pings: usize = args[3].parse()?;
            let bytes: u64 = args[4].parse()?;
            let ep = common::bind(&relay, None).await?;
            let conn = ep.connect(common::relay_addr(peer, &relay), common::ALPN).await?;
            let report = common::bench(&conn, pings, bytes).await?;
            println!("{}", serde_json::to_string(&report)?);
            conn.close(0u32.into(), b"done");
            ep.close().await;
        }
        Some("journal") => journal(&args[1], args[2].parse()?, args[3].parse()?)?,
        _ => bail!("usage: relay|serve|bench|journal"),
    }
    Ok(())
}

const LOG: redb::TableDefinition<u64, &[u8]> = redb::TableDefinition::new("log");

fn journal(dir: &str, entries: u64, batch: u64) -> Result<()> {
    let path = std::path::Path::new(dir).join(format!("journal-{entries}-{batch}.redb"));
    let _ = std::fs::remove_file(&path);
    let db = redb::Database::create(&path)?;
    let entry = [7u8; 300];
    let t = Instant::now();
    let mut seq = 0u64;
    while seq < entries {
        let tx = db.begin_write()?;
        {
            let mut table = tx.open_table(LOG)?;
            for _ in 0..batch {
                table.insert(seq, entry.as_slice())?;
                seq += 1;
            }
        }
        tx.commit()?;
    }
    let secs = t.elapsed().as_secs_f64();
    let count = db.begin_read()?.open_table(LOG)?.len()?;
    drop(db);
    std::fs::remove_file(&path)?;
    println!(
        "{}",
        serde_json::json!({"entries": entries, "batch": batch, "read_back": count,
            "entries_per_s": entries as f64 / secs, "commits_per_s": (entries / batch) as f64 / secs})
    );
    Ok(())
}
