//! `committed_history_event` of the node store tells of every change that is
//! on disk, once and in the order of the history.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::{
    collections::BTreeSet,
    sync::{Arc, mpsc},
    time::Duration,
};

use myko::hyphae::{Signal, Watchable as _};
use myko_node_store::NodeStore;
use myko_server::MykoServer;

mod leaf {
    use myko::prelude::*;
    #[myko_item]
    pub struct CnLeaf {
        pub text: String,
    }
}
use leaf::CnLeaf;

/// Longer than a notice takes, and than a test waits for one that is lost.
const LIMIT: Duration = Duration::from_secs(20);

fn leaf(id: impl std::fmt::Display, text: impl std::fmt::Display) -> CnLeaf {
    CnLeaf {
        id: id.to_string().as_str().into(),
        text: text.to_string(),
    }
}

fn leaves(name: &str, count: usize) -> Vec<CnLeaf> {
    (0..count)
        .map(|at| leaf(format_args!("{name}-{at}"), at))
        .collect()
}

#[test]
fn commit_notices_come_once_and_in_order() {
    let folder = common::folder("commit-notices");
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let ctx = server.ctx();
    let history = ctx.history_replay().cloned().expect("a history");
    let (tell, told) = mpsc::channel();
    let guard = history.committed_history_event().subscribe(move |signal| {
        if let Signal::Value(value) = signal
            && let Some(event) = value.as_ref()
        {
            drop(tell.send((event.key.item_id.to_string(), event.row_id)));
        }
    });

    let mut newest = 0;
    let mut check = |what: &str, wanted: usize, of_rows: usize| {
        let mut ids = BTreeSet::new();
        for at in 0..wanted {
            let (id, row) = told
                .recv_timeout(LIMIT)
                .unwrap_or_else(|_| panic!("{what}: {at} notices of {wanted} came"));
            assert!(row > newest, "{what}: {row} came after {newest}");
            newest = row;
            ids.insert(id);
        }
        assert_eq!(ids.len(), of_rows, "{what}");
        let more = told.recv_timeout(Duration::from_millis(100));
        assert!(more.is_err(), "{what}: one more came, {more:?}");
    };

    for row in leaves("single", 200) {
        ctx.set(&row).unwrap();
    }
    check("single writes", 200, 200);
    ctx.batch_set(&leaves("batch", 300)).unwrap();
    check("one batch", 300, 300);
    for text in 0..200 {
        ctx.set(&leaf("same", text)).unwrap();
    }
    check("writes of one row", 200, 1);

    // A batch that another thread has open keeps what is told waiting. Each
    // notice has to come out of it, and not only the last one.
    let (opened, is_open) = mpsc::channel();
    let (end, ended) = mpsc::channel::<()>();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            myko::hyphae::batch(|| {
                opened.send(()).unwrap();
                let _ = ended.recv_timeout(LIMIT);
            });
        });
        is_open.recv().unwrap();
        let (wrote, is_stored) = mpsc::channel();
        let writer = scope.spawn({
            let (ctx, store) = (&ctx, &store);
            move || {
                ctx.batch_set(&leaves("held", 300)).unwrap();
                store.flush().unwrap();
                wrote.send(()).unwrap();
            }
        });
        is_stored
            .recv_timeout(LIMIT / 2)
            .expect("a batch of another thread kept the write waiting");
        // The notices follow the flush on a thread of their own.
        std::thread::sleep(Duration::from_millis(500));
        end.send(()).unwrap();
        writer.join().unwrap();
    });
    check("while a batch was open", 300, 300);

    drop((guard, history, ctx, server));
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&folder).unwrap();
}
