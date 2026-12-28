//! Rows of rooms and of root with every relation that an undo looks at, and a
//! node on them that can be stopped and started again.
//!
//! A leaf and a twig belong to rows that can be in another room. A wire is an
//! edge, a case and a chain own a list, a point refers, a setting is made by
//! `ensure_for`, and a mark is routed by its owner.
// Each test uses some of the rows.
#![allow(
    dead_code,
    unused_imports,
    clippy::needless_pass_by_value,
    clippy::unwrap_used,
    clippy::panic,
    clippy::missing_errors_doc
)]
use std::{collections::BTreeMap, sync::Arc};

use myko::{
    command::CommandHandler as _,
    entities::undo::{UndoTransaction, UndoTransactions},
    prelude::{EventPublishing as _, Eventable, ToValue as _},
    server::{MykoServerContext, PartitionKey, PartitionSchema, persister::BlackholePersister},
};
use myko_node_store::NodeStore;
use myko_server::MykoServer;

use crate::support::{self, user};

mod room {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QRoom {
        pub n: u64,
    }
}
pub use room::*;
mod kind {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QKind {
        pub n: u64,
    }
}
pub use kind::*;
mod owner {
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QOwner {
        pub room: Arc<str>,
        pub n: u64,
    }
}
pub use owner::*;
// Shared, belongs to shared.
mod tag {
    use super::{QOwner, QOwnerId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QTag {
        #[belongs_to(QOwner)]
        pub owner_id: QOwnerId,
        pub n: u64,
    }
}
pub use tag::*;
// Keyed rows. A box can belong to a box of any room, and is itself an end of an edge.
mod bx {
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QBox {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub n: u64,
    }
}
pub use bx::*;
mod leaf {
    use super::{QBox, QBoxId};
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QLeaf {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        #[belongs_to(QBox)]
        pub box_id: QBoxId,
        pub n: u64,
    }
}
pub use leaf::*;
mod twig {
    use super::{QLeaf, QLeafId, QOwner, QOwnerId};
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QTwig {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        #[belongs_to(QLeaf)]
        pub leaf_id: QLeafId,
        #[belongs_to(QOwner)]
        pub owner_id: QOwnerId,
        pub n: u64,
    }
}
pub use twig::*;
mod wire {
    use super::{QBox, QBoxId};
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QWire {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub from_id: QBoxId,
        pub to_id: QBoxId,
        pub n: u64,
    }
    #[myko_edge]
    impl GraphEdge for QWire {
        type Ends = Directed<ConcreteEndpoint<QBox>, ConcreteEndpoint<QBox>>;
        fn ends(&self) -> (QBoxId, QBoxId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use wire::*;
mod part {
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QPart {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub n: u64,
    }
}
pub use part::*;
mod case {
    use super::QPartId;
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QCase {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        #[owns_many(QPart)]
        pub items: Vec<QPartId>,
        pub n: u64,
    }
}
pub use case::*;
mod spart {
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QBead {
        pub n: u64,
    }
}
pub use spart::*;
mod scase {
    use super::QBeadId;
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QChain {
        #[owns_many(QBead)]
        pub items: Vec<QBeadId>,
        pub n: u64,
    }
}
pub use scase::*;
mod setting {
    use super::{QKind, QKindId, QRoom, QRoomId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QSetting {
        #[belongs_to(QKind)]
        #[ensure_for(QKind)]
        pub kind_id: QKindId,
        #[myko_partition_key]
        #[belongs_to(QRoom)]
        #[ensure_for(QRoom)]
        pub room_id: QRoomId,
        #[serde(default)]
        pub n: Option<u64>,
    }
}
pub use setting::*;
impl myko::server::PartitionKeyField for QRoomId {
    fn partition_key(&self) -> Option<PartitionKey> {
        self.0.partition_key()
    }
}
mod remark {
    use super::{QSetting, QSettingId};
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QRemark {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        #[belongs_to(QSetting)]
        pub setting_id: QSettingId,
        pub n: u64,
    }
}
pub use remark::*;
mod point {
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QPoint {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub target: Arc<str>,
        pub n: u64,
    }
}
pub use point::*;
mod mark {
    use super::{QOwner, QOwnerId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QMark {
        #[belongs_to(QOwner)]
        pub owner_id: QOwnerId,
        pub n: u64,
    }
}
pub use mark::*;
mod pin {
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QPin {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub n: u64,
    }
}
pub use pin::*;
// Goes with its owner, and owns.
mod bin {
    use super::{QOwner, QOwnerId, QPinId};
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QBin {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        #[belongs_to(QOwner)]
        pub owner_id: QOwnerId,
        #[owns_many(QPin)]
        pub items: Vec<QPinId>,
    }
}
pub use bin::*;
// An edge at a row that a shared row can move.
mod seal {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::{QBox, QBoxId, QMark, QMarkId};

    #[myko_item(undoable)]
    pub struct QSeal {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub from_id: QMarkId,
        pub to_id: QBoxId,
    }
    #[myko_edge]
    impl GraphEdge for QSeal {
        type Ends = Directed<ConcreteEndpoint<QMark>, ConcreteEndpoint<QBox>>;
        fn ends(&self) -> (QMarkId, QBoxId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use seal::*;
// An edge at that edge.
mod knot {
    use std::sync::Arc;

    use myko::prelude::*;

    use super::{QBox, QBoxId, QSeal, QSealId};

    #[myko_item(undoable)]
    pub struct QKnot {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub from_id: QSealId,
        pub to_id: QBoxId,
    }
    #[myko_edge]
    impl GraphEdge for QKnot {
        type Ends = Directed<ConcreteEndpoint<QSeal>, ConcreteEndpoint<QBox>>;
        fn ends(&self) -> (QSealId, QBoxId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use knot::*;
// An edge that ends at an edge.
mod tie {
    use super::{QBox, QBoxId, QWire, QWireId};
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QTie {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub from_id: QWireId,
        pub to_id: QBoxId,
    }
    #[myko_edge]
    impl GraphEdge for QTie {
        type Ends = Directed<ConcreteEndpoint<QWire>, ConcreteEndpoint<QBox>>;
        fn ends(&self) -> (QWireId, QBoxId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use tie::*;
// An edge that keeps a leaf from being deleted.
mod hook {
    use super::{QBox, QBoxId, QLeaf, QLeafId};
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item(undoable)]
    pub struct QHook {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub from_id: QLeafId,
        pub to_id: QBoxId,
    }
    #[myko_edge]
    impl GraphEdge for QHook {
        type Ends = Directed<ConcreteEndpoint<QLeaf>, ConcreteEndpoint<QBox>>;
        const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RestrictEndpointDelete;
        fn ends(&self) -> (QLeafId, QBoxId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use hook::*;
// Refers to a box, and nothing stores it.
mod echo {
    use myko::prelude::*;
    use std::sync::Arc;

    #[myko_item]
    pub struct QEcho {
        #[myko_partition_key]
        pub room_id: Arc<str>,
        pub target: Arc<str>,
    }
}
pub use echo::*;
// Shared edge that keeps its end.
mod rope {
    use super::{QBead, QBeadId};
    use myko::prelude::*;

    #[myko_item(undoable)]
    pub struct QRope {
        pub from_id: QBeadId,
        pub to_id: QBeadId,
        pub n: u64,
    }
    #[myko_edge]
    impl GraphEdge for QRope {
        type Ends = Directed<ConcreteEndpoint<QBead>, ConcreteEndpoint<QBead>>;
        const A_DELETE: EndpointDeletePolicy = EndpointDeletePolicy::RetainDangling;
        fn ends(&self) -> (QBeadId, QBeadId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use rope::*;

fn box_named(target: &Arc<str>) -> Vec<myko::graph::EntityRef> {
    vec![myko::graph::EntityRef::new(
        QBox::ENTITY_NAME_STATIC,
        target.clone(),
    )]
}
myko::submit! {
    myko::relationship::ReferenceRegistration {
        local_type: QPoint::ENTITY_NAME_STATIC,
        extract_refs: |row| row.downcast_ref::<QPoint>().map_or_else(Vec::new, |row| box_named(&row.target)),
    }
}
myko::submit! {
    myko::relationship::ReferenceRegistration {
        local_type: QEcho::ENTITY_NAME_STATIC,
        extract_refs: |row| row.downcast_ref::<QEcho>().map_or_else(Vec::new, |row| box_named(&row.target)),
    }
}

pub const SHARED: [&str; 7] = [
    "QRoom", "QKind", "QOwner", "QTag", "QBead", "QChain", "QRope",
];
pub const IN_ROOMS: [&str; 17] = [
    "QBox", "QLeaf", "QTwig", "QWire", "QPart", "QCase", "QSetting", "QRemark", "QPoint", "QMark",
    "QBin", "QPin", "QTie", "QHook", "QEcho", "QSeal", "QKnot",
];

pub fn schema() -> PartitionSchema {
    PartitionSchema::new().lifecycle::<QRoom>().route::<QMark>(
        &[QOwner::ENTITY_NAME_STATIC],
        |root, mark| {
            let owner = root.entity_snapshot::<QOwner>(&mark.owner_id)?;
            Some(PartitionKey::new(owner.room.clone()))
        },
    )
}

pub struct World {
    pub folder: std::path::PathBuf,
    pub store: Option<Arc<NodeStore>>,
    pub server: Option<Arc<MykoServerContext>>,
    pub started: Option<MykoServer>,
}

pub type Snap = BTreeMap<(String, String), (String, serde_json::Value)>;

impl World {
    pub fn new(name: &str) -> Self {
        Self::on(&support::folder(name))
    }
    pub fn on(folder: &std::path::Path) -> Self {
        let mut world = Self {
            folder: folder.to_owned(),
            store: None,
            server: None,
            started: None,
        };
        world.start().unwrap();
        world
    }
    pub fn start(&mut self) -> Result<(), String> {
        let store = Arc::new(NodeStore::open(&self.folder).map_err(|e| e.to_string())?);
        let started = MykoServer::builder()
            .with_store(store.clone())
            .with_partitions(schema())
            .with_persister_override(QEcho::ENTITY_NAME_STATIC, Arc::new(BlackholePersister))
            .build();
        self.store = Some(store);
        started.load_store().map_err(|e| format!("LOAD {e}"))?;
        started.establish_relations();
        let server = Arc::new(started.ctx());
        server.settle();
        self.server = Some(server);
        self.started = Some(started);
        self.settle();
        Ok(())
    }
    pub fn stop(&mut self) {
        self.server = None;
        self.started = None;
        if let Some(store) = self.store.take() {
            store.close().unwrap();
        }
    }
    pub fn restart(&mut self) -> Result<(), String> {
        self.settle();
        self.stop();
        self.start()
    }
    pub fn settle(&self) {
        if let Some(s) = &self.server {
            for _ in 0..3 {
                s.settle();
            }
        }
        if let Some(s) = &self.store {
            s.flush().unwrap();
        }
    }
    pub const fn ctx(&self) -> &Arc<MykoServerContext> {
        self.server.as_ref().unwrap()
    }
    pub fn at(&self, room: &str) -> Result<Arc<MykoServerContext>, String> {
        if room.is_empty() {
            Ok(self.ctx().clone())
        } else {
            self.ctx()
                .partition(&PartitionKey::new(room))
                .map(Arc::new)
                .ok_or_else(|| "closed".into())
        }
    }
    pub fn set<T: Eventable + Clone + serde::Serialize>(
        &self,
        who: &str,
        tx: &str,
        room: &str,
        row: T,
    ) -> Result<(), String> {
        let r = user::command(&self.at(room)?, who, tx)
            .emit_set(&row)
            .map_err(|e| e.message);
        self.settle();
        r
    }
    pub fn del<T: Eventable + Clone + serde::Serialize>(
        &self,
        who: &str,
        tx: &str,
        room: &str,
        row: T,
    ) -> Result<(), String> {
        let r = user::command(&self.at(room)?, who, tx)
            .emit_del(&row)
            .map_err(|e| e.message);
        self.settle();
        r
    }
    pub fn undo(&self, who: &str, u: &str, txs: &[&str]) -> Result<String, String> {
        let ctx = user::command(self.ctx(), who, u);
        let r = if let [tx] = txs {
            UndoTransaction {
                transaction_id: (*tx).into(),
            }
            .execute(ctx)
            .map(|r| r.lost)
            .map_err(|e| e.message)
        } else {
            UndoTransactions {
                transaction_ids: txs.iter().map(|t| Arc::from(*t)).collect(),
            }
            .execute(ctx)
            .map(|r| r.lost)
            .map_err(|e| e.message)
        };
        self.settle();
        r.map(|l| {
            format!(
                "lost {:?}",
                l.iter()
                    .map(|r| format!("{}:{}", r.entity_type, r.id))
                    .collect::<Vec<_>>()
            )
        })
    }
    pub fn snap(&self) -> Snap {
        let mut all = Snap::new();
        for kind in SHARED {
            if let Some(store) = self.ctx().registry.get(kind) {
                for (id, row) in store.snapshot() {
                    all.insert(
                        (kind.into(), id.to_string()),
                        ("root".into(), row.to_value()),
                    );
                }
            }
        }
        let mut rooms: Vec<_> = self.ctx().partition_keys().into_iter().collect();
        rooms.sort();
        for room in rooms {
            let Some(part) = self.ctx().partition(&room) else {
                continue;
            };
            for kind in IN_ROOMS {
                if let Some(store) = part.registry.get(kind) {
                    for (id, row) in store.snapshot() {
                        let mut key = (kind.to_string(), id.to_string());
                        if all.contains_key(&key) {
                            key.1 += "#dup";
                        }
                        all.insert(key, (room.to_string(), row.to_value()));
                    }
                }
            }
        }
        all
    }
    pub fn names(&self) -> Vec<String> {
        self.snap()
            .iter()
            .map(|((k, id), (room, _))| format!("{k}:{id}@{room}"))
            .collect()
    }
}
impl Drop for World {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}
