//! Browser side of the spike: an iroh endpoint and a redb journal on OPFS.
//!
//! The endpoint functions run on the page. The journal functions must run in a
//! dedicated worker, because synchronous OPFS access handles exist only there.

use std::cell::RefCell;

use iroh::{Endpoint, RelayUrl};
use redb::{Database, ReadableDatabase, ReadableTableMetadata, TableDefinition};
use spike_common as common;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{FileSystemDirectoryHandle, FileSystemFileHandle, FileSystemSyncAccessHandle};
use web_time::Instant;

thread_local! {
    static NODE: RefCell<Option<(Endpoint, RelayUrl)>> = const { RefCell::new(None) };
    static JOURNAL: RefCell<Option<Database>> = const { RefCell::new(None) };
}

fn err(e: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&e.to_string())
}

#[wasm_bindgen(start)]
fn start() {
    console_error_panic_hook::set_once();
}

/// Binds an endpoint behind `relay`. Pass the 32 secret bytes to keep an identity.
#[wasm_bindgen]
pub async fn node_start(relay: String, secret: Option<Vec<u8>>) -> Result<String, JsValue> {
    let relay: RelayUrl = relay.parse().map_err(err)?;
    let secret = match secret {
        Some(v) => Some(<[u8; 32]>::try_from(v.as_slice()).map_err(err)?),
        None => None,
    };
    let ep = common::bind(&relay, secret).await.map_err(err)?;
    let id = ep.id().to_string();
    NODE.with(|n| *n.borrow_mut() = Some((ep, relay)));
    Ok(id)
}

fn node() -> Result<(Endpoint, RelayUrl), JsValue> {
    NODE.with(|n| n.borrow().clone()).ok_or_else(|| err("node not started"))
}

/// The raw secret key bytes. iroh only accepts a key in this form.
#[wasm_bindgen]
pub fn node_secret() -> Result<Vec<u8>, JsValue> {
    Ok(node()?.0.secret_key().to_bytes().to_vec())
}

/// Accepts incoming connections and serves the echo protocol on each.
#[wasm_bindgen]
pub fn node_serve() -> Result<(), JsValue> {
    let (ep, _) = node()?;
    wasm_bindgen_futures::spawn_local(async move {
        while let Some(incoming) = ep.accept().await {
            wasm_bindgen_futures::spawn_local(async move {
                match incoming.await {
                    Ok(conn) => {
                        if let Err(e) = common::serve_connection(conn).await {
                            web_sys::console::log_1(&format!("serve error: {e:#}").into());
                        }
                    }
                    Err(e) => web_sys::console::log_1(&format!("accept error: {e:#}").into()),
                }
            });
        }
    });
    Ok(())
}

/// Dials `peer` through the relay and returns the benchmark report as JSON.
#[wasm_bindgen]
pub async fn node_bench(peer: String, pings: usize, bytes: u64) -> Result<String, JsValue> {
    let (ep, relay) = node()?;
    let peer = common::parse_id(&peer).map_err(err)?;
    let conn = ep.connect(common::relay_addr(peer, &relay), common::ALPN).await.map_err(err)?;
    let report = common::bench(&conn, pings, bytes).await.map_err(err)?;
    conn.close(0u32.into(), b"done");
    serde_json::to_string(&report).map_err(err)
}

/// redb storage over an OPFS synchronous access handle.
#[derive(Debug)]
struct OpfsBackend {
    handle: FileSystemSyncAccessHandle,
    // false only for the control run that shows what flush() costs.
    flush: bool,
}

// SAFETY: wasm32-unknown-unknown without threads has one thread, so the handle
// is never touched from another thread. redb requires these bounds anyway.
unsafe impl Send for OpfsBackend {}
unsafe impl Sync for OpfsBackend {}

fn io(e: JsValue) -> std::io::Error {
    std::io::Error::other(format!("{e:?}"))
}

fn at(offset: u64) -> web_sys::FileSystemReadWriteOptions {
    let o = web_sys::FileSystemReadWriteOptions::new();
    o.set_at(offset as f64);
    o
}

impl redb::StorageBackend for OpfsBackend {
    fn len(&self) -> std::io::Result<u64> {
        Ok(self.handle.get_size().map_err(io)? as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> std::io::Result<()> {
        let n = self.handle.read_with_u8_array_and_options(out, &at(offset)).map_err(io)? as usize;
        if n != out.len() {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof));
        }
        Ok(())
    }

    fn set_len(&self, len: u64) -> std::io::Result<()> {
        // The File System spec zero-fills a file that truncate() grows.
        self.handle.truncate_with_f64(len as f64).map_err(io)
    }

    fn sync_data(&self) -> std::io::Result<()> {
        if self.flush {
            self.handle.flush().map_err(io)?;
        }
        Ok(())
    }

    fn write(&self, offset: u64, data: &[u8]) -> std::io::Result<()> {
        let n = self.handle.write_with_u8_array_and_options(data, &at(offset)).map_err(io)? as usize;
        if n != data.len() {
            return Err(std::io::Error::other("short write"));
        }
        Ok(())
    }

    fn close(&self) -> std::io::Result<()> {
        self.handle.close();
        Ok(())
    }
}

const LOG: TableDefinition<u64, &[u8]> = TableDefinition::new("log");

async fn opfs_handle(name: &str) -> Result<FileSystemSyncAccessHandle, JsValue> {
    let scope: web_sys::WorkerGlobalScope = js_sys::global().dyn_into()?;
    let root: FileSystemDirectoryHandle =
        JsFuture::from(scope.navigator().storage().get_directory()).await?.dyn_into()?;
    let opts = web_sys::FileSystemGetFileOptions::new();
    opts.set_create(true);
    let file: FileSystemFileHandle =
        JsFuture::from(root.get_file_handle_with_options(name, &opts)).await?.dyn_into()?;
    JsFuture::from(file.create_sync_access_handle()).await?.dyn_into()
}

/// Opens (or creates) the redb journal in OPFS file `name`. Worker only.
/// `flush: false` skips flush() and is only for measuring its cost.
#[wasm_bindgen]
pub async fn journal_open(name: String, flush: bool) -> Result<(), JsValue> {
    JOURNAL.with(|j| j.borrow_mut().take());
    let handle = opfs_handle(&name).await?;
    let db = Database::builder().create_with_backend(OpfsBackend { handle, flush }).map_err(err)?;
    JOURNAL.with(|j| *j.borrow_mut() = Some(db));
    Ok(())
}

#[wasm_bindgen]
pub fn journal_close() {
    JOURNAL.with(|j| j.borrow_mut().take());
}

fn with_db<T>(f: impl FnOnce(&Database) -> Result<T, redb::Error>) -> Result<T, JsValue> {
    JOURNAL.with(|j| match j.borrow().as_ref() {
        Some(db) => f(db).map_err(err),
        None => Err(err("journal not open")),
    })
}

/// Appends `entries` 300-byte entries, `batch` per durable commit. Returns JSON.
#[wasm_bindgen]
pub fn journal_append(entries: u64, batch: u64) -> Result<String, JsValue> {
    let (start, secs) = with_db(|db| {
        let start = db.begin_read()?.open_table(LOG).map(|t| t.len()).unwrap_or(Ok(0))?;
        let t = Instant::now();
        let mut seq = start;
        let end = start + entries;
        let mut entry = [7u8; 300];
        while seq < end {
            let tx = db.begin_write()?;
            {
                let mut table = tx.open_table(LOG)?;
                for _ in 0..batch.min(end - seq) {
                    entry[..8].copy_from_slice(&seq.to_le_bytes());
                    table.insert(seq, entry.as_slice())?;
                    seq += 1;
                }
            }
            tx.commit()?;
        }
        Ok((start, t.elapsed().as_secs_f64()))
    })?;
    let commits = entries.div_ceil(batch);
    Ok(serde_json::json!({
        "start": start, "entries": entries, "batch": batch,
        "entries_per_s": entries as f64 / secs, "commits_per_s": commits as f64 / secs,
        "ms_per_commit": secs * 1000.0 / commits as f64,
    })
    .to_string())
}

/// Counts entries and checks each one carries its own sequence number.
#[wasm_bindgen]
pub fn journal_verify() -> Result<String, JsValue> {
    with_db(|db| {
        let tx = db.begin_read()?;
        let table = match tx.open_table(LOG) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(r#"{"count":0,"bad":0}"#.into()),
            Err(e) => return Err(e.into()),
        };
        let mut count = 0u64;
        let mut bad = 0u64;
        for row in redb::ReadableTable::iter(&table)? {
            let (k, v) = row?;
            let v = v.value();
            if v.len() != 300 || v[..8] != k.value().to_le_bytes() {
                bad += 1;
            }
            count += 1;
        }
        Ok(format!(r#"{{"count":{count},"bad":{bad}}}"#))
    })
}
