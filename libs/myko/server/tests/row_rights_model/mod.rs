//! Shapes of data for the row rights tests, and a
//! model of who may read what that is worked out from the stored rows alone.
#![allow(
    dead_code,
    unused_imports,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::too_many_lines,
    clippy::cmp_owned,
    clippy::missing_const_for_fn,
    clippy::derive_partial_eq_without_eq,
    clippy::needless_range_loop,
    clippy::needless_collect,
    clippy::redundant_clone,
    clippy::option_if_let_else,
    clippy::format_push_string,
    clippy::unnested_or_patterns,
    clippy::significant_drop_tightening,
    clippy::or_fun_call,
    clippy::collapsible_if,
    clippy::redundant_closure,
    clippy::type_complexity
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, SystemTime},
};

use myko::{
    hyphae::{MapDiff, SubscriptionGuard, scheduler::Domain},
    prelude::{AnyItem, Eventable, ToValue as _},
    query::FilteredCellMap,
    report::ReportContext,
    request::RequestContext,
    server::MykoServerContext,
    wire::{MEvent, MEventType},
};
use myko_auth::{
    Access, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
    Capability, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef, RoleKey,
    SubjectRef, Who,
};

pub mod org {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct VrOrg {
        pub text: String,
    }
}
pub mod team {
    use super::org::{VrOrg, VrOrgId};
    use myko::prelude::*;
    /// A securable row under a securable row.
    #[myko_item(securable)]
    pub struct VrTeam {
        #[belongs_to(VrOrg)]
        pub org_id: VrOrgId,
        pub text: String,
    }
}
pub mod dir {
    use super::team::{VrTeam, VrTeamId};
    use myko::prelude::*;
    /// A row that can sit under a row of its own type.
    #[myko_item]
    pub struct VrDir {
        #[belongs_to(VrTeam)]
        pub team_id: VrTeamId,
        #[belongs_to(VrDir)]
        pub parent_id: Option<VrDirId>,
        pub text: String,
    }
}
pub mod doc {
    use super::dir::{VrDir, VrDirId};
    use myko::prelude::*;
    #[myko_item(row_rule = super::doc_rule)]
    pub struct VrDoc {
        #[belongs_to(VrDir)]
        pub dir_id: VrDirId,
        pub locked: bool,
        #[searchable]
        pub text: String,
    }
}
pub mod mid {
    use myko::prelude::*;
    /// Not protected. Sorts between the rows and the rows that place them.
    #[myko_item]
    pub struct VrMid {
        pub text: String,
    }
}
pub mod note {
    use myko::prelude::*;
    #[myko_item]
    #[securable_via(super::pin::VrPin, note_id -> dir_id)]
    pub struct VrNote {
        pub text: String,
    }
}
pub mod pin {
    use super::{
        dir::{VrDir, VrDirId},
        note::{VrNote, VrNoteId},
    };
    use myko::prelude::*;
    #[myko_item]
    pub struct VrPin {
        #[belongs_to(VrDir)]
        pub dir_id: VrDirId,
        #[belongs_to(VrNote)]
        pub note_id: VrNoteId,
        pub text: String,
    }
}
pub mod tie {
    use super::{
        dir::{VrDir, VrDirId},
        doc::{VrDoc, VrDocId},
    };
    use myko::prelude::*;
    /// An edge whose own row is protected, and whose ends are.
    #[myko_item]
    pub struct VrTie {
        #[belongs_to(VrDir)]
        pub dir_id: VrDirId,
        pub from_id: VrDocId,
        pub to_id: VrDocId,
        pub text: String,
    }
    #[myko_edge]
    impl GraphEdge for VrTie {
        type Ends = Directed<ConcreteEndpoint<VrDoc>, ConcreteEndpoint<VrDoc>>;
        fn ends(&self) -> (VrDocId, VrDocId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub mod arc {
    use super::{
        dir::{VrDir, VrDirId},
        doc::{VrDoc, VrDocId},
    };
    use myko::prelude::*;
    /// As `VrTie`, with a name that is stored before every other type.
    #[myko_item]
    pub struct VrArc {
        #[belongs_to(VrDir)]
        pub dir_id: VrDirId,
        pub from_id: VrDocId,
        pub to_id: VrDocId,
        pub text: String,
    }
    #[myko_edge]
    impl GraphEdge for VrArc {
        type Ends = Directed<ConcreteEndpoint<VrDoc>, ConcreteEndpoint<VrDoc>>;
        fn ends(&self) -> (VrDocId, VrDocId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
pub use arc::VrArc;
pub use dir::VrDir;
pub use doc::VrDoc;
pub use mid::VrMid;
pub use note::VrNote;
pub use org::VrOrg;
pub use pin::VrPin;
pub use team::VrTeam;
pub use tie::VrTie;

pub const KEEPER: &str = "keeper";

pub fn doc_rule(row: &VrDoc, action: EntityAction, who: &Who) -> bool {
    action != EntityAction::Read || !row.locked || &*who.principal == KEEPER
}

pub const PROTECTED: [&str; 8] = [
    "VrOrg", "VrTeam", "VrDir", "VrDoc", "VrNote", "VrPin", "VrTie", "VrArc",
];

pub struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    pub fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }
}

struct Fixed(Arc<Access>);
impl Authorizer for Fixed {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        Some(self.0.clone())
    }
}

/// Securable rows a reader holds a read grant on: (type, id).
pub type Grants = BTreeSet<(&'static str, String)>;

/// An authorizer whose policy a test moves.
pub struct Moving {
    access: Mutex<Arc<Access>>,
    revision: std::sync::atomic::AtomicU64,
}
impl Moving {
    pub fn new(access: Arc<Access>) -> Self {
        Self {
            access: Mutex::new(access),
            revision: std::sync::atomic::AtomicU64::new(0),
        }
    }
    /// Give `access` from now on, under the next revision of the policy.
    pub fn give(&self, access: Arc<Access>) {
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.access.lock().expect("access") = access;
    }
}
impl Authorizer for Moving {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        Some(self.access.lock().expect("access").clone())
    }
    fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// What `who` may read with a read grant on each row of `grants`.
pub fn access(who: &str, grants: &Grants) -> Arc<Access> {
    let read = || {
        Capability::new(
            PROTECTED
                .iter()
                .map(|entity_type| EntityScope {
                    entity_type,
                    action: EntityAction::Read,
                })
                .collect::<Vec<_>>(),
        )
    };
    Access::compile(
        Who {
            principal: who.to_owned().into(),
            roles: Arc::from([RoleKey("reader".into())]),
        },
        [],
        grants.iter().map(|(entity_type, id)| {
            (
                ResourceRef {
                    entity_type,
                    id: id.as_str().into(),
                },
                SubjectRef::Principal(who.to_owned().into()),
                read(),
            )
        }),
    )
}

pub fn context(ctx: &MykoServerContext, who: &str, grants: &Grants) -> ReportContext {
    context_under(ctx, who, Arc::new(Fixed(access(who, grants))))
}

/// A reader `who` whose rights `authorizer` gives.
pub fn context_under(
    ctx: &MykoServerContext,
    who: &str,
    authorizer: Arc<dyn Authorizer>,
) -> ReportContext {
    let identity = AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "verify".into(),
            kind: PrincipalKind::User,
            subject: who.into(),
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: serde_json::Value::Null,
        expires_at: SystemTime::now() + std::time::Duration::from_secs(3600),
    };
    let request = RequestContext::from_client(format!("tx-{who}").into(), who.into(), ctx.host_id)
        .with_auth(Some(AuthSession::new(identity, authorizer)));
    ReportContext::new(Arc::new(request), Arc::new(ctx.clone()))
}

pub const ALL_TYPES: [&str; 8] = [
    "VrOrg", "VrTeam", "VrDir", "VrDoc", "VrNote", "VrPin", "VrTie", "VrMid",
];

/// The stored rows, as JSON, and nothing of the code under test.
#[derive(Clone, PartialEq)]
pub struct World {
    pub stores: BTreeMap<&'static str, BTreeMap<String, serde_json::Value>>,
}

impl World {
    /// Rows whose id starts with `prefix`.
    pub fn read(ctx: &MykoServerContext, prefix: &str) -> Self {
        Self {
            stores: PROTECTED
                .into_iter()
                .map(|entity_type| {
                    let rows = ctx.registry.get_or_create(entity_type).snapshot();
                    let rows = rows
                        .into_iter()
                        .filter(|(id, _)| id.starts_with(prefix))
                        .map(|(id, row)| (id.to_string(), row.to_value()))
                        .collect();
                    (entity_type, rows)
                })
                .collect(),
        }
    }

    fn field<'a>(&'a self, entity_type: &str, id: &str, field: &str) -> Option<&'a str> {
        self.stores[entity_type].get(id)?[field].as_str()
    }

    /// The rows that exist and that row `id` sits under directly.
    fn parents(&self, entity_type: &'static str, id: &str) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        let mut to = |parent: &'static str, pid: Option<&str>| {
            if let Some(pid) = pid
                && self.stores[parent].contains_key(pid)
            {
                out.push((parent, pid.to_owned()));
            }
        };
        match entity_type {
            "VrTeam" => to("VrOrg", self.field("VrTeam", id, "orgId")),
            "VrDir" => {
                to("VrTeam", self.field("VrDir", id, "teamId"));
                to("VrDir", self.field("VrDir", id, "parentId"));
            }
            "VrDoc" => to("VrDir", self.field("VrDoc", id, "dirId")),
            "VrTie" => to("VrDir", self.field("VrTie", id, "dirId")),
            "VrArc" => to("VrDir", self.field("VrArc", id, "dirId")),
            "VrPin" => {
                to("VrDir", self.field("VrPin", id, "dirId"));
                to("VrNote", self.field("VrPin", id, "noteId"));
            }
            "VrNote" => {
                for pin in self.stores["VrPin"].values() {
                    if pin["noteId"] == id {
                        to("VrDir", pin["dirId"].as_str());
                    }
                }
            }
            _ => {}
        }
        out
    }

    /// Every securable row at or above row `id`.
    pub fn securables(&self, entity_type: &'static str, id: &str) -> Grants {
        let mut seen = BTreeSet::new();
        let mut found = Grants::new();
        if !self.stores[entity_type].contains_key(id) {
            return found;
        }
        let mut pending = vec![(entity_type, id.to_owned())];
        while let Some((t, i)) = pending.pop() {
            if !seen.insert((t, i.clone())) {
                continue;
            }
            if t == "VrOrg" || t == "VrTeam" {
                found.insert((t, i.clone()));
            }
            pending.extend(self.parents(t, &i));
        }
        found
    }

    pub fn may_read(
        &self,
        entity_type: &'static str,
        id: &str,
        who: &str,
        grants: &Grants,
    ) -> bool {
        let Some(row) = self.stores[entity_type].get(id) else {
            return false;
        };
        if entity_type == "VrDoc" && row["locked"] == true && who != KEEPER {
            return false;
        }
        self.securables(entity_type, id)
            .iter()
            .any(|node| grants.contains(node))
    }

    /// Whether an edge watch may show tie `id`: its row and both ends.
    pub fn may_see_tie(&self, id: &str, who: &str, grants: &Grants) -> bool {
        self.may_see_edge("VrTie", id, who, grants)
    }

    pub fn may_see_edge(&self, edge: &'static str, id: &str, who: &str, grants: &Grants) -> bool {
        self.may_read(edge, id, who, grants)
            && ["fromId", "toId"].iter().all(|end| {
                self.field(edge, id, end)
                    .is_some_and(|doc| self.may_read("VrDoc", doc, who, grants))
            })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Frame {
    Upsert(String, String),
    Delete(String),
}

pub fn record(diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>, to: &mut Vec<Frame>) {
    let upsert = |value: &Arc<dyn AnyItem>| {
        let value = value.to_value();
        Frame::Upsert(
            value["id"].as_str().unwrap_or_default().into(),
            value.to_string(),
        )
    };
    match diff {
        MapDiff::Initial { entries } => to.extend(entries.iter().map(|(_, value)| upsert(value))),
        MapDiff::Insert { value, .. }
        | MapDiff::Update {
            new_value: value, ..
        } => to.push(upsert(value)),
        MapDiff::Remove { key, .. } => to.push(Frame::Delete(key.to_string())),
        MapDiff::Batch { changes } => changes.iter().for_each(|change| record(change, to)),
    }
}

pub fn event<T: Eventable + AnyItem>(item: &T, change: MEventType) -> MEvent {
    let mut event = MEvent::set_from_value(T::ENTITY_NAME_STATIC, item.to_value(), "another-node");
    event.change_type = change;
    event
}

pub fn parse(event: &MEvent) -> Arc<dyn AnyItem> {
    macro_rules! of {
        ($($t:ty),*) => {
            match &*event.item_type {
                $(<$t>::ENTITY_NAME_STATIC => Arc::new(
                    serde_json::from_value::<$t>(event.item.clone()).expect("row"),
                ) as Arc<dyn AnyItem>,)*
                other => panic!("{other}"),
            }
        };
    }
    of!(
        VrOrg, VrTeam, VrDir, VrDoc, VrNote, VrPin, VrTie, VrMid, VrArc
    )
}

/// A live answer and the frames that it gave.
pub struct Tap {
    pub frames: Arc<Mutex<Vec<Frame>>>,
    pub map: FilteredCellMap,
    _guard: SubscriptionGuard,
}

impl Tap {
    pub fn new(map: FilteredCellMap) -> Self {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let to = frames.clone();
        let guard = map.subscribe_diffs(move |diff| {
            record(diff, &mut to.lock().expect("frames"));
        });
        Self {
            frames,
            map,
            _guard: guard,
        }
    }
    pub fn taken(&self) -> Vec<Frame> {
        std::mem::take(&mut *self.frames.lock().expect("frames"))
    }
}

/// Run `f` while a thread is delivering something else and does not come to
/// an end, so that nothing else is delivered.
pub fn while_nothing_is_delivered(ctx: &MykoServerContext, f: impl FnOnce()) {
    let mids = ctx.registry.get_or_create("VrMid");
    let (reached, at) = mpsc::channel();
    let (go, wait) = mpsc::channel::<()>();
    let (armed, wait) = (AtomicBool::new(false), Mutex::new(wait));
    let armed = Arc::new(armed);
    let on = armed.clone();
    let _busy = mids.subscribe_diffs(move |_| {
        if on.swap(false, Ordering::SeqCst) {
            let _ = reached.send(());
            // Ends also when `f` panics.
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(60));
        }
    });
    armed.store(true, Ordering::SeqCst);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            Domain::root().batch(|| {
                ctx.set(&VrMid {
                    id: "busy".into(),
                    text: String::new(),
                })
                .unwrap();
            });
        });
        at.recv_timeout(Duration::from_secs(20)).unwrap();
        // Moved in, so that it goes and the thread goes on also after a panic.
        let _go = go;
        f();
    });
}

/// Held by each test of a file while it runs. The tests of a file share one
/// process and so one root domain, and they flush it. A root flush on one
/// thread while another thread opens an answer can take a change away from
/// the one who listens to that answer, or give it out of order (hyphae
/// 4.1.0: a flush holds the writes made outside the drain behind those made
/// inside it. Measured with two maps and no server, 419 of 4,000 rounds, and
/// none without the flush). Server code makes no root flush.
pub fn alone() -> std::sync::MutexGuard<'static, ()> {
    static ALONE: Mutex<()> = Mutex::new(());
    ALONE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().expect("a number"))
}
