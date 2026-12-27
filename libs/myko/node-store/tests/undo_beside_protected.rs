//! An undo beside writes that take rows with them which only some may see. Such
//! a write holds a lock of root for the rows that it takes along, and an undo
//! holds that lock before all others.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::arithmetic_side_effects
)]

#[path = "common/mod.rs"]
mod support;
#[path = "common/user.rs"]
mod user;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use myko::{
    command::CommandHandler as _,
    entities::undo::UndoTransaction,
    prelude::EventPublishing as _,
    server::{MykoServerContext, PartitionKey, PartitionSchema},
};
use myko_node_store::NodeStore;
use myko_server::MykoServer;
use user::command;

mod room {
    use myko::prelude::*;
    #[myko_item]
    pub struct BpRoom {}
}
mod project {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct BpProject {}
}
mod folder {
    use myko::prelude::*;
    /// Everybody sees it, and it holds what not everybody sees.
    #[myko_item]
    pub struct BpFolder {}
}
mod paper {
    use super::{BpFolder, BpFolderId, BpProject, BpProjectId};
    use myko::prelude::*;
    #[myko_item]
    pub struct BpPaper {
        #[belongs_to(BpProject)]
        pub project_id: BpProjectId,
        #[belongs_to(BpFolder)]
        pub folder_id: BpFolderId,
    }
}
mod tray {
    use myko::prelude::*;
    use std::sync::Arc;
    /// A folder in a room.
    #[myko_item]
    pub struct BpTray {
        #[myko_partition_key]
        pub room_id: Arc<str>,
    }
}
mod sheet {
    use super::{BpProject, BpProjectId, BpTray, BpTrayId};
    use myko::prelude::*;
    use std::sync::Arc;
    #[myko_item]
    pub struct BpSheet {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        #[belongs_to(BpProject)]
        pub project_id: BpProjectId,
        #[belongs_to(BpTray)]
        pub tray_id: BpTrayId,
    }
}
mod note {
    use myko::prelude::*;
    use std::sync::Arc;
    #[myko_item(undoable)]
    pub struct BpNote {
        #[myko_partition_key]
        pub room_id: Arc<str>,
    }
}
use folder::*;
use note::*;
use paper::*;
use project::*;
use room::*;
use sheet::*;
use tray::*;

const ROUNDS: usize = 100;
/// How many rows are taken beside each undo, at most.
const TAKEN: usize = 20;
/// How long nobody may get on. The disk can be busy with other things.
const LIMIT: Duration = Duration::from_secs(60);

/// Runs `take` again and again while somebody undoes, and says whether all of
/// it came to an end.
fn ends(name: &str, take: impl Fn(&MykoServerContext, &str) + Send + 'static) -> bool {
    let folder = support::folder(name);
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let schema = PartitionSchema::new().lifecycle::<BpRoom>();
    let server = Arc::new(server.ctx().with_partitions(schema));
    server.set(&BpRoom { id: "red".into() }).unwrap();
    server.set(&BpProject { id: "p".into() }).unwrap();
    server.settle();
    // How many rows may be taken. An undo waits for the disk, so there are only
    // so many for each.
    let may_take = Arc::new(AtomicUsize::new(0));
    let is_done = Arc::new(AtomicBool::new(false));
    let (told, ended) = mpsc::channel();
    let (takes, may, done, tell) = (
        server.clone(),
        may_take.clone(),
        is_done.clone(),
        told.clone(),
    );
    let taker = std::thread::spawn(move || {
        let mut taken = 0;
        while !done.load(Ordering::SeqCst) {
            if taken < may.load(Ordering::SeqCst) {
                take(&takes, &taken.to_string());
                taken += 1;
                tell.send(()).unwrap();
            }
            std::thread::sleep(Duration::from_micros(100));
        }
        taken
    });
    let undoes = server.clone();
    let undoer = std::thread::spawn(move || {
        for round in 0..ROUNDS {
            may_take.store((round + 1) * TAKEN, Ordering::SeqCst);
            let tx = format!("write-{round}");
            let (id, room_id) = (tx.as_str().into(), "red".into());
            let write = command(&undoes, "alice", &tx);
            write.emit_set(&BpNote { id, room_id }).unwrap();
            drop(write);
            let undo = UndoTransaction { transaction_id: tx };
            undo.execute(command(&undoes, "alice", &format!("undo-{round}")))
                .unwrap();
            told.send(()).unwrap();
        }
        is_done.store(true, Ordering::SeqCst);
    });
    // Both end by dropping their sender. Until then one of them gets on, or
    // they wait for each other.
    let ends = loop {
        match ended.recv_timeout(LIMIT) {
            Ok(()) => {}
            Err(error) => break error == mpsc::RecvTimeoutError::Disconnected,
        }
    };
    if ends {
        undoer.join().unwrap();
        assert!(taker.join().unwrap() > ROUNDS, "too few were taken beside");
    }
    if ends {
        server.settle();
        store.close().unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
    }
    ends
}

#[test]
fn an_undo_beside_a_removal_that_takes_protected_rows_comes_to_an_end() {
    let is_there = ends("beside-protected", |server, id| {
        let folder = BpFolder { id: id.into() };
        server.set(&folder).unwrap();
        let (project_id, folder_id) = ("p".into(), id.into());
        let id = id.into();
        let paper = BpPaper {
            id,
            project_id,
            folder_id,
        };
        server.set(&paper).unwrap();
        server.del(&folder).unwrap();
    });
    assert!(is_there, "the two wait for each other");
}

#[test]
fn an_undo_beside_a_removal_in_its_room_that_takes_protected_rows_comes_to_an_end() {
    let is_there = ends("beside-protected-room", |server, id| {
        let room = server.partition(&PartitionKey::new("red")).unwrap();
        let room_id: Arc<str> = "red".into();
        let tray = BpTray {
            id: id.into(),
            room_id: room_id.clone(),
        };
        room.set(&tray).unwrap();
        let sheet = BpSheet {
            id: id.into(),
            room_id,
            project_id: "p".into(),
            tray_id: id.into(),
        };
        room.set(&sheet).unwrap();
        room.del(&tray).unwrap();
    });
    assert!(is_there, "the two wait for each other");
}
