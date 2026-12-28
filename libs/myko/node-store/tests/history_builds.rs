//! What a reader gets of a query that builds its answer from the history.
//!
//! The history has rows as they were and rows that are gone. A build can pick
//! stored rows by it, and its reader gets those that it may read as they are
//! stored.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, SystemTime},
};

use myko::{
    core::capability::HistoryReading as _,
    hyphae::{CellImmutable, CellMap, MapDiff, MapQuery, scheduler::Domain},
    prelude::{AnyItem, QueryBuildArgs, QueryHandler, QueryTestContext, Querying as _},
    query::{FilteredCellMap, QueryBuildContext},
    report::ReportContext,
    request::RequestContext,
    server::{HistoryEntityKey, MykoServerContext},
    wire::{MEventType, QueryWindow},
};
use myko_auth::{
    Access, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
    Capability, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef, RoleKey,
    SubjectRef, Who,
};
use myko_node_store::NodeStore;
use myko_server::MykoServer;

mod shelf {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct HbShelf {
        pub text: String,
    }
}
mod page {
    use super::shelf::{HbShelf, HbShelfId};
    use myko::prelude::*;
    #[myko_item]
    pub struct HbPage {
        #[belongs_to(HbShelf)]
        pub shelf_id: HbShelfId,
        pub text: String,
    }
}
mod line {
    use myko::prelude::*;
    /// A type that nothing protects.
    #[myko_item]
    pub struct HbLine {
        pub text: String,
    }
}
use line::HbLine;
use page::HbPage;
use shelf::HbShelf;

type Rows = CellMap<Arc<str>, Arc<dyn AnyItem>, CellImmutable>;

fn page(id: &str, shelf: &str, text: &str) -> HbPage {
    HbPage {
        id: id.into(),
        shelf_id: shelf.into(),
        text: text.into(),
    }
}

/// Every version of `p1` and `p2` that the history has. The newest version of
/// a page has the id of the page, the ones before it have ids of their own.
fn versions(ctx: &QueryBuildContext) -> Vec<HbPage> {
    let mut found = Vec::new();
    for id in ["p1", "p2"] {
        let key = HistoryEntityKey::new("HbPage", id);
        let window = QueryWindow {
            offset: 0,
            limit: 10,
        };
        let history = ctx.entity_history_page(&key, &window).unwrap();
        let sets = history
            .events
            .iter()
            .filter(|event| event.event.change_type == MEventType::SET);
        for (age, event) in sets.enumerate() {
            let mut row: HbPage = serde_json::from_value(event.event.item.clone()).unwrap();
            if age > 0 {
                row.id = format!("{id}-{age}").as_str().into();
            }
            found.push(row);
        }
    }
    found
}

fn kept(rows: impl IntoIterator<Item = Arc<dyn AnyItem>>) -> Rows {
    let out = CellMap::<Arc<str>, Arc<dyn AnyItem>>::new();
    for row in rows {
        drop(out.insert(row.id(), row));
    }
    out.lock()
}

/// The pages that the history has.
#[myko::myko_query(HbPage)]
pub struct HbVersions {}
impl QueryHandler for HbVersions {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let rows = versions(&ctx.query_context);
        Some(kept(
            rows.into_iter()
                .map(|row| -> Arc<dyn AnyItem> { Arc::new(row) }),
        ))
    }
}

/// [`HbVersions`] as rows of a type that nothing protects.
#[myko::myko_query(HbLine)]
pub struct HbVersionLines {}
impl QueryHandler for HbVersionLines {
    fn test_entity(_: QueryTestContext<Self>) -> bool {
        true
    }
    fn build_view(
        ctx: QueryBuildArgs<Self>,
    ) -> Option<impl MapQuery<Key = Arc<str>, Value = Arc<dyn AnyItem>>> {
        let line = |row: HbPage| -> Arc<dyn AnyItem> {
            Arc::new(HbLine {
                id: row.id.to_string().as_str().into(),
                text: row.text,
            })
        };
        Some(kept(versions(&ctx.query_context).into_iter().map(line)))
    }
}

/// A reader with a grant on shelf `mine`.
struct OnMine;
impl Authorizer for OnMine {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        let scope = |entity_type| EntityScope {
            entity_type,
            action: EntityAction::Read,
        };
        let who = Who {
            principal: "r".to_owned().into(),
            roles: Arc::from([RoleKey("reader".into())]),
        };
        let mine = ResourceRef {
            entity_type: "HbShelf",
            id: "mine".into(),
        };
        let read = Capability::new(vec![scope("HbShelf"), scope("HbPage")]);
        let grant = (mine, SubjectRef::Principal("r".to_owned().into()), read);
        Some(Access::compile(who, [], [grant]))
    }
}

fn reader(ctx: &MykoServerContext) -> ReportContext {
    let identity = AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "test".into(),
            kind: PrincipalKind::User,
            subject: "r".into(),
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: serde_json::Value::Null,
        expires_at: SystemTime::now()
            .checked_add(Duration::from_secs(3600))
            .unwrap(),
    };
    let request = RequestContext::from_client("tx".into(), "r".into(), ctx.host_id)
        .with_auth(Some(AuthSession::new(identity, Arc::new(OnMine))));
    ReportContext::new(Arc::new(request), Arc::new(ctx.clone()))
}

fn held(map: &FilteredCellMap) -> BTreeMap<String, String> {
    Domain::root().flush();
    let text = |row: &Arc<dyn AnyItem>| {
        let page = row.as_any().downcast_ref::<HbPage>();
        let line = row.as_any().downcast_ref::<HbLine>();
        page.map(|row| row.text.clone())
            .or_else(|| line.map(|row| row.text.clone()))
            .expect("a page or a line")
    };
    let rows = map.snapshot();
    rows.iter()
        .map(|(id, row)| (id.to_string(), text(row)))
        .collect()
}

fn rows(rows: &[(&str, &str)]) -> BTreeMap<String, String> {
    rows.iter()
        .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
        .collect()
}

#[test]
fn a_build_over_the_history_gives_the_stored_rows_its_reader_may_read() {
    let folder = common::folder("history-builds");
    let store = Arc::new(NodeStore::open(&folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    let ctx = server.ctx();
    for id in ["mine", "theirs"] {
        let text = String::new();
        ctx.set(&HbShelf {
            id: id.into(),
            text,
        })
        .unwrap();
    }
    ctx.set(&page("p1", "mine", "one")).unwrap();
    ctx.set(&page("p1", "mine", "two")).unwrap();
    ctx.set(&page("p2", "theirs", "hidden")).unwrap();
    let reader = reader(&ctx);
    // The history has what is on disk.
    let ask = || {
        store.flush().unwrap();
        held(&reader.query_map_untyped(HbVersions {}))
    };

    // An older version is no stored row, and `p2` is out of reach.
    assert_eq!(ask(), rows(&[("p1", "two")]));
    // Also as a type that nothing protects, a build has of the history only
    // what its reader may read.
    let lines = reader.query_map_untyped(HbVersionLines {});
    let mine = [("p1", "two"), ("p1-1", "one")];
    assert_eq!(held(&lines), rows(&mine));

    // The step that brings `p2` within reach gives it a new text. An answer
    // from before has only the old one.
    let before = reader.query_map_untyped(HbVersions {});
    assert_eq!(held(&before), rows(&[("p1", "two")]));
    let told = Arc::new(std::sync::Mutex::new(Vec::new()));
    let guard = before.subscribe_diffs({
        let told = told.clone();
        move |diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>| {
            told.lock().unwrap().push(format!("{diff:?}"));
        }
    });
    ctx.set(&page("p2", "mine", "clean")).unwrap();
    assert_eq!(held(&before), rows(&[("p1", "two")]));
    // An answer is shared while someone holds it, so this one goes first.
    drop((guard, before));
    let told = told.lock().unwrap().concat();
    assert!(!told.contains("hidden"), "{told}");
    assert_eq!(ask(), rows(&[("p1", "two"), ("p2", "clean")]));

    // A page that was out of reach is deleted. The history still has it.
    let before = reader.query_map_untyped(HbVersions {});
    ctx.set(&page("p2", "theirs", "hidden")).unwrap();
    assert_eq!(held(&before), rows(&[("p1", "two")]));
    ctx.del(&page("p2", "theirs", "hidden")).unwrap();
    assert_eq!(held(&before), rows(&[("p1", "two")]));
    drop(before);
    assert_eq!(ask(), rows(&[("p1", "two")]));

    drop((lines, reader, ctx, server));
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&folder).unwrap();
}
