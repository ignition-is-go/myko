#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::similar_names
)]

use std::{sync::Arc, time::Duration};

use hyphae::scheduler::Domain;

use super::{Reader, Watchers, lock};
use crate::{
    auth::{
        Access, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
        Capability, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef, SubjectRef,
        Who,
    },
    item::AnyItem,
    query::{FilteredCellMap, ReadAccess, readable},
    store::StoreRegistry,
    test_util::scheduler_test_serial,
};

mod shelf {
    #[allow(clippy::wildcard_imports)]
    use crate::prelude::*;
    #[myko_item(securable)]
    pub struct WtShelf {}
}
mod book {
    use super::shelf::{WtShelf, WtShelfId};
    #[allow(clippy::wildcard_imports)]
    use crate::prelude::*;
    #[myko_item]
    pub struct WtBook {
        #[belongs_to(WtShelf)]
        pub shelf_id: WtShelfId,
        pub text: String,
    }
}

struct ReadsBooks;
impl Authorizer for ReadsBooks {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        let who = Who {
            principal: "r".into(),
            roles: Arc::from([]),
        };
        let shelf = ResourceRef {
            entity_type: "WtShelf",
            id: "s".into(),
        };
        let read = EntityScope {
            entity_type: "WtBook",
            action: EntityAction::Read,
        };
        let grant = (
            shelf,
            SubjectRef::Principal("r".into()),
            Capability::new(vec![read]),
        );
        Some(Access::compile(who, [], [grant]))
    }
}

fn reads_books() -> ReadAccess {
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
        expires_at: std::time::SystemTime::now() + Duration::from_hours(1),
    };
    ReadAccess::of(Some(&AuthSession::new(identity, Arc::new(ReadsBooks))))
}

fn put(registry: &StoreRegistry, entity_type: &str, row: Arc<dyn AnyItem>) {
    let store = registry.get_or_create(entity_type);
    registry.step([entity_type], || drop(store.insert(row.id(), row)));
    Domain::root().flush();
}

fn put_book(registry: &StoreRegistry, id: &str, text: &str) {
    let book = book::WtBook {
        id: id.into(),
        shelf_id: "s".into(),
        text: text.into(),
    };
    put(registry, "WtBook", Arc::new(book));
}

/// The verdicts that the only reader of the books keeps.
fn kept(registry: &Arc<StoreRegistry>) -> usize {
    let watchers = Watchers::of(registry, "WtBook").expect("books are protected");
    let readers: Vec<Arc<Reader>> = lock(&watchers.readers)
        .values()
        .filter_map(std::sync::Weak::upgrade)
        .collect();
    let [reader] = readers.as_slice() else {
        panic!("one reader");
    };
    lock(&reader.verdicts).by_id.len()
}

/// A verdict is kept for the other answers of the reader. Without any, none
/// is kept, however many rows the one answer holds.
#[test]
fn verdicts_are_kept_only_while_two_answers_can_use_them() {
    let _alone = scheduler_test_serial();
    let registry = Arc::new(StoreRegistry::new());
    let shelf = shelf::WtShelf { id: "s".into() };
    put(&registry, "WtShelf", Arc::new(shelf));
    for n in 0..100 {
        put_book(&registry, &format!("b{n}"), "0");
    }
    let read = reads_books();
    let open = || -> FilteredCellMap {
        let every = registry.get_or_create("WtBook").as_ref().clone().lock();
        readable(every, "WtBook", &read, &registry)
    };
    let first = open();
    assert_eq!((first.snapshot().len(), kept(&registry)), (100, 0));
    put_book(&registry, "b0", "1");
    assert_eq!(kept(&registry), 0);

    let second = open();
    assert_eq!((second.snapshot().len(), kept(&registry)), (100, 100));
    drop(second);
    // The next verdict finds that it is the only answer again.
    put_book(&registry, "b0", "2");
    let shelf = shelf::WtShelf { id: "s".into() };
    put(&registry, "WtShelf", Arc::new(shelf));
    assert_eq!((first.snapshot().len(), kept(&registry)), (100, 0));
}
