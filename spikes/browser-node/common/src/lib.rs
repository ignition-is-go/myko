//! Echo and benchmark protocol shared by the native and browser endpoints.
//!
//! One bidirectional stream per test. The first byte names the test:
//! `P` echoes 32-byte pings until the client finishes its side.
//! `U` counts bytes the client uploads, then replies with the count.
//! `D` reads a u64 length, then sends that many bytes.

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl, SecretKey,
    endpoint::{Connection, presets},
};
use web_time::Instant;

pub const ALPN: &[u8] = b"spike/echo/0";
const PING_LEN: usize = 32;
const CHUNK: usize = 64 * 1024;

/// Binds an endpoint that reaches peers only through `relay`.
pub async fn bind(relay: &RelayUrl, secret: Option<[u8; 32]>) -> Result<Endpoint> {
    let mut builder = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::custom([relay.clone()]))
        .clear_address_lookup()
        .alpns(vec![ALPN.to_vec()]);
    #[cfg(not(target_family = "wasm"))]
    {
        builder = builder.clear_ip_transports();
    }
    if let Some(bytes) = secret {
        builder = builder.secret_key(SecretKey::from_bytes(&bytes));
    }
    let endpoint = builder.bind().await?;
    endpoint.online().await;
    Ok(endpoint)
}

pub fn relay_addr(id: EndpointId, relay: &RelayUrl) -> EndpointAddr {
    EndpointAddr::new(id).with_relay_url(relay.clone())
}

/// Serves every stream of one connection until the peer closes it.
pub async fn serve_connection(conn: Connection) -> Result<()> {
    while let Ok((mut send, mut recv)) = conn.accept_bi().await {
        let mut op = [0u8; 1];
        recv.read_exact(&mut op).await?;
        match op[0] {
            b'P' => {
                let mut buf = [0u8; PING_LEN];
                while recv.read_exact(&mut buf).await.is_ok() {
                    send.write_all(&buf).await?;
                }
            }
            b'U' => {
                let mut buf = vec![0u8; CHUNK];
                let mut total = 0u64;
                let mut sum = 0u64;
                while let Some(n) = recv.read(&mut buf).await? {
                    total += n as u64;
                    sum = buf[..n].iter().fold(sum, |a, b| a.wrapping_add(*b as u64));
                }
                send.write_all(&total.to_le_bytes()).await?;
                send.write_all(&sum.to_le_bytes()).await?;
            }
            b'D' => {
                let mut len = [0u8; 8];
                recv.read_exact(&mut len).await?;
                let mut left = u64::from_le_bytes(len);
                let buf = pattern(CHUNK);
                while left > 0 {
                    let n = left.min(CHUNK as u64) as usize;
                    send.write_all(&buf[..n]).await?;
                    left -= n as u64;
                }
            }
            other => bail!("unknown op {other}"),
        }
        send.finish()?;
    }
    Ok(())
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Report {
    pub pings: usize,
    pub rtt_ms_p50: f64,
    pub rtt_ms_p99: f64,
    pub rtt_ms_mean: f64,
    pub upload_bytes: u64,
    pub upload_mbit_s: f64,
    pub download_bytes: u64,
    pub download_mbit_s: f64,
}

/// Runs ping, upload and download tests over `conn`, checking every reply.
pub async fn bench(conn: &Connection, pings: usize, bytes: u64) -> Result<Report> {
    let (mut send, mut recv) = conn.open_bi().await?;
    send.write_all(b"P").await?;
    let mut rtts = Vec::with_capacity(pings);
    let mut back = [0u8; PING_LEN];
    for i in 0..pings {
        let mut ping = [0u8; PING_LEN];
        ping[..8].copy_from_slice(&(i as u64).to_le_bytes());
        let t = Instant::now();
        send.write_all(&ping).await?;
        recv.read_exact(&mut back).await?;
        rtts.push(t.elapsed().as_secs_f64() * 1000.0);
        if back != ping {
            bail!("ping {i} came back altered");
        }
    }
    send.finish()?;
    rtts.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let pct = |p: f64| rtts[((rtts.len() - 1) as f64 * p).round() as usize];

    let (mut send, mut recv) = conn.open_bi().await?;
    let buf = pattern(CHUNK);
    let t = Instant::now();
    send.write_all(b"U").await?;
    let mut left = bytes;
    let mut sum = 0u64;
    while left > 0 {
        let n = left.min(CHUNK as u64) as usize;
        send.write_all(&buf[..n]).await?;
        sum = buf[..n].iter().fold(sum, |a, b| a.wrapping_add(*b as u64));
        left -= n as u64;
    }
    send.finish()?;
    let reply = recv.read_to_end(16).await?;
    let up_secs = t.elapsed().as_secs_f64();
    let got = u64::from_le_bytes(reply[..8].try_into()?);
    let got_sum = u64::from_le_bytes(reply[8..16].try_into()?);
    if got != bytes || got_sum != sum {
        bail!("upload check failed: sent {bytes} sum {sum}, peer saw {got} sum {got_sum}");
    }

    let (mut send, mut recv) = conn.open_bi().await?;
    let t = Instant::now();
    send.write_all(b"D").await?;
    send.write_all(&bytes.to_le_bytes()).await?;
    send.finish()?;
    let mut rbuf = vec![0u8; CHUNK];
    let mut total = 0u64;
    while let Some(n) = recv.read(&mut rbuf).await? {
        for (k, b) in rbuf[..n].iter().enumerate() {
            if *b != (((total as usize) + k) % CHUNK % 251) as u8 {
                bail!("download byte {} wrong", total as usize + k);
            }
        }
        total += n as u64;
    }
    let down_secs = t.elapsed().as_secs_f64();
    if total != bytes {
        bail!("download got {total} of {bytes}");
    }

    Ok(Report {
        pings,
        rtt_ms_p50: pct(0.5),
        rtt_ms_p99: pct(0.99),
        rtt_ms_mean: rtts.iter().sum::<f64>() / rtts.len() as f64,
        upload_bytes: bytes,
        upload_mbit_s: bytes as f64 * 8.0 / up_secs / 1e6,
        download_bytes: bytes,
        download_mbit_s: bytes as f64 * 8.0 / down_secs / 1e6,
    })
}

pub fn parse_id(s: &str) -> Result<EndpointId> {
    s.parse().context("bad endpoint id")
}
