//! A crash cuts the delete of a shared row that rows in partitions belong to.
//! The next start ends it, and an undo then finds what it finds without a crash.
#![allow(
    clippy::unwrap_used,
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects
)]

mod common;

use std::{path::PathBuf, sync::Arc, time::Duration};

use common::{
    held::{self, Control},
    user::command,
};
use cup::IpCup;
use hall::{IpHall, IpHallId};
use myko::{
    command::CommandHandler as _,
    entities::undo::{UndoTransaction, UndoTransactionResult},
    prelude::*,
    server::{MykoServerContext, PartitionKey, PartitionSchema},
};
use myko_node_store::{NodeStore, StoreOptions};
use myko_server::MykoServer;
use shelf::{IpShelf, IpShelfId};

mod hall {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct IpHall {
        pub name: String,
    }
}

impl myko::server::PartitionKeyField for IpHallId {
    fn partition_key(&self) -> Option<PartitionKey> {
        self.0.partition_key()
    }
}

mod shelf {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct IpShelf {
        pub name: String,
    }
}

mod cup {
    use myko::prelude::*;

    use super::{
        hall::{IpHall, IpHallId},
        shelf::{IpShelf, IpShelfId},
    };

    /// No undo takes it back. It lives in a hall and goes with its shelf.
    #[myko_item]
    pub struct IpCup {
        #[belongs_to(IpHall)]
        #[myko_partition_key]
        pub hall_id: IpHallId,
        #[belongs_to(IpShelf)]
        pub shelf_id: IpShelfId,
    }
}

const NO_WAIT: StoreOptions = StoreOptions {
    max_pending: None,
    retry_delay: Duration::from_millis(5),
    flush_limit: Some(Duration::from_secs(60)),
    stall_limit: None,
    gap: Duration::ZERO,
    raise_logged_every: None,
};

const HALLS: [&str; 2] = ["a", "b"];
const CUPS: usize = 40;

struct Life {
    store: Arc<NodeStore>,
    control: Arc<Control>,
    path: PathBuf,
    started: MykoServer,
    server: Arc<MykoServerContext>,
}

impl Life {
    fn on(store: Arc<NodeStore>, control: Arc<Control>, path: PathBuf) -> Self {
        let started = MykoServer::builder()
            .with_store(store.clone())
            .with_partitions(PartitionSchema::new().lifecycle::<IpHall>())
            .build();
        started.load_store().unwrap();
        started.establish_relations();
        let server = Arc::new(started.ctx());
        server.settle();
        Self {
            store,
            control,
            path,
            started,
            server,
        }
    }

    fn cups(&self) -> usize {
        let halls = HALLS.map(|hall| self.server.partition(&PartitionKey::new(hall)).unwrap());
        let held = halls.iter().filter_map(|hall| hall.registry.get("IpCup"));
        held.map(|cups| cups.snapshot().len()).sum()
    }

    fn undo_the_delete(&self) -> UndoTransactionResult {
        let undo = UndoTransaction {
            transaction_id: "gone".into(),
        };
        undo.execute(command(&self.server, "ann", "undo")).unwrap()
    }

    fn close(self) {
        drop((self.started, self.server));
        held::close(self.store, &self.path);
    }
}

fn shelf() -> IpShelf {
    IpShelf {
        id: IpShelfId::from("s"),
        name: "s".to_owned(),
    }
}

/// Returns how many cuts left a part of the delete.
fn cut_deletes() -> usize {
    let (store, control, path) = held::open("interrupted-partitions", NO_WAIT);
    let life = Life::on(store, control, path);
    for hall in HALLS {
        let hall = IpHall {
            id: hall.into(),
            name: hall.to_owned(),
        };
        life.server.set(&hall).unwrap();
    }
    life.server.set(&shelf()).unwrap();
    for number in 0..CUPS {
        let cup = IpCup {
            id: format!("c{number}").as_str().into(),
            hall_id: IpHallId::from(HALLS[number % 2]),
            shelf_id: IpShelfId::from("s"),
        };
        life.server.set(&cup).unwrap();
    }
    life.server.settle();
    life.store.flush().unwrap();
    assert_eq!(life.cups(), CUPS);
    let from = life.control.committed();
    let ctx = command(&life.server, "ann", "gone");
    let ((), unstored) = life.server.operate(|| {
        ctx.emit_del(&shelf()).unwrap();
        // The commit that this waits for can go through the command.
        life.store.flush().unwrap();
    });
    drop(ctx);
    unstored.wait().unwrap();
    life.server.settle();
    life.store.flush().unwrap();
    assert_eq!(life.cups(), 0);
    let mut cut = 0;
    let ends = life.control.ends();
    for (number, end) in ends.into_iter().filter(|end| *end > from).enumerate() {
        let name = format!("interrupted-partitions-{number}");
        let (control, path) = held::cut(&life.control, &life.path, end, &name);
        let store = held::open_again(&control, &path, NO_WAIT);
        let after = Life::on(store, control, path);
        if !after.server.interrupted_commands().is_empty() {
            cut += 1;
            assert_eq!(after.cups(), 0);
            let undone = after.undo_the_delete();
            assert_eq!((undone.events_applied, undone.lost.len()), (1, CUPS));
        }
        after.close();
    }
    let undone = life.undo_the_delete();
    assert_eq!((undone.events_applied, undone.lost.len()), (1, CUPS));
    life.close();
    cut
}

#[test]
fn an_undo_of_an_interrupted_delete_names_what_went_in_partitions() {
    let cut = (0..50).any(|_| cut_deletes() > 0);
    assert!(cut, "no commit went through the delete");
}
