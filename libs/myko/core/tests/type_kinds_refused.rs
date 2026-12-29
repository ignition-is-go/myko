//! Kinds that only show as wrong once all linked types are known: a server and
//! a client refuse them before they do anything.
#![allow(clippy::unwrap_used, clippy::expect_used)]

// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;

use myko::{
    item::{SharedAt, TypeKind, root_types, type_kind, validate_type_kinds},
    server::HandlerRegistry,
};

mod plan {
    use myko::prelude::*;

    #[myko_item(securable)]
    pub struct KrPlan {
        pub name: String,
    }
}

mod cursor {
    use myko::prelude::*;

    #[myko_item(transient)]
    pub struct KrCursor {
        pub name: String,
    }
}

// The macro of `KrMark` does not know that `KrCursor` is transient.
mod mark {
    use super::cursor::{KrCursor, KrCursorId};
    use myko::prelude::*;

    #[myko_item]
    pub struct KrMark {
        #[belongs_to(KrCursor)]
        pub cursor_id: KrCursorId,
    }
}

#[test]
fn a_stored_type_below_a_transient_one_stops_a_server_and_a_client() {
    let refused = validate_type_kinds().unwrap_err().to_string();
    assert!(
        refused.contains("`KrMark` is stored and belongs to `KrCursor`, which is transient"),
        "{refused}"
    );
    assert!(!refused.contains("`KrPlan`"), "{refused}");
    assert_eq!(root_types("KrPlan"), ["KrPlan"]);
    assert_eq!(type_kind("KrPlan"), TypeKind::Shared(SharedAt::Root));
    assert_eq!(type_kind("KrMark"), TypeKind::Local);
    assert_eq!(type_kind("KrCursor"), TypeKind::Transient);

    let refused = |start: fn()| {
        let panic = std::panic::catch_unwind(start).expect_err("it started");
        let said = panic.downcast_ref::<String>().expect("a text").clone();
        assert!(said.contains("`KrMark`"), "{said}");
    };
    refused(|| drop(HandlerRegistry::new()));
    refused(|| drop(myko::client::MykoClient::new_with_auto_reconnect(false)));
}
