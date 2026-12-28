//! Kinds that only show as wrong once all linked types are known: a server and
//! a client refuse them before they do anything.
#![allow(clippy::unwrap_used, clippy::expect_used)]

// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;

use myko::{
    item::{SharedAt, TypeKind, TypeKindRegistration, root_type, type_kind, validate_type_kinds},
    server::HandlerRegistry,
};

mod plan {
    use myko::prelude::*;

    #[myko_item(shared(root))]
    pub struct KrPlan {
        pub name: String,
    }
}

mod note {
    use myko::prelude::*;

    #[myko_item]
    pub struct KrNote {
        pub name: String,
    }
}

// Written by hand, so no compiler asked `KrNote` whether it is shared.
myko::submit! {
    TypeKindRegistration {
        entity_type: "KrPage",
        kind: TypeKind::Shared(SharedAt::Below {
            parent: "KrNote",
            field: "noteId",
            optional: false,
        }),
    }
}

#[test]
fn a_shared_type_without_a_root_stops_a_server_and_a_client() {
    let refused = validate_type_kinds().unwrap_err().to_string();
    assert!(
        refused.contains("`KrPage` is shared and has no path to a root"),
        "{refused}"
    );
    assert!(!refused.contains("`KrPlan`"), "{refused}");
    assert_eq!(root_type("KrPage"), None);
    assert_eq!(root_type("KrPlan"), Some("KrPlan"));
    assert_eq!(type_kind("KrNote"), TypeKind::Local);

    let refused = |start: fn()| {
        let panic = std::panic::catch_unwind(start).expect_err("it started");
        let said = panic.downcast_ref::<String>().expect("a text").clone();
        assert!(said.contains("`KrPage`"), "{said}");
    };
    refused(|| drop(HandlerRegistry::new()));
    refused(|| drop(myko::client::MykoClient::new_with_auto_reconnect(false)));
}
