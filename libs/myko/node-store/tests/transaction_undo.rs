//! Causal undo on a node's journal: the same cases as on `PostgreSQL`. A
//! restart closes the store and opens its folder again.
#![allow(clippy::expect_used)]

use myko::server::{DurableStore as _, HistoryReplayProvider, Persister};
pub use myko::*;
use myko_node_store::NodeStore;
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

// Not `common`, which `myko` exports as well.
#[path = "common/mod.rs"]
mod support;
#[path = "../../server/tests/undo_cases/mod.rs"]
mod undo_cases;

struct Journal {
    folder: PathBuf,
    /// `None` only while a restart has the folder closed.
    store: Option<Arc<NodeStore>>,
}

impl Journal {
    fn store(&self) -> &NodeStore {
        self.store.as_ref().expect("the store is open")
    }
}

impl undo_cases::Store for Journal {
    fn host(&self) -> uuid::Uuid {
        self.store().host_id()
    }
    fn persister(&self) -> Arc<dyn Persister> {
        self.store().persister()
    }
    fn history(&self) -> Arc<dyn HistoryReplayProvider> {
        self.store()
            .history()
            .expect("a node store keeps a history")
    }
    fn restart(&mut self) -> anyhow::Result<()> {
        self.store().close().map_err(anyhow::Error::msg)?;
        self.store = None;
        self.store = Some(Arc::new(NodeStore::open(&self.folder)?));
        Ok(())
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        if let Some(store) = self.store.take() {
            drop(store.close());
        }
        drop(std::fs::remove_dir_all(&self.folder));
    }
}

fn open_store() -> anyhow::Result<Box<dyn undo_cases::Store>> {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let next = NEXT.fetch_add(1, Ordering::Relaxed);
    let folder = support::folder(&format!("undo-{next}"));
    let store = Some(Arc::new(NodeStore::open(&folder)?));
    Ok(Box::new(Journal { folder, store }))
}

macro_rules! run {
    ($($case:ident)*) => {$(
        #[test]
        fn $case() -> anyhow::Result<()> {
            undo_cases::$case()
        }
    )*};
}
for_each_undo_case!(run);
