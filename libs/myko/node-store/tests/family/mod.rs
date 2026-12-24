//! Rows that belong to each other across two packages: `Server` and `Client`
//! are of `myko`, and the rest are of this crate.
//!
//! Only the tests that need them use this module. A start of a server that
//! links it removes every client no `FamOwner` lists.
#![allow(dead_code, unused_imports)]

pub mod leaf {
    use myko::{
        entities::server::{Server, ServerId},
        prelude::*,
    };

    #[myko_item]
    pub struct FamLeaf {
        #[belongs_to(Server)]
        pub server_id: ServerId,
        pub label: String,
    }
}

pub mod twig {
    use myko::prelude::*;

    use super::leaf::{FamLeaf, FamLeafId};

    #[myko_item]
    pub struct FamTwig {
        #[belongs_to(FamLeaf)]
        pub leaf_id: FamLeafId,
        pub label: String,
    }
}

pub mod badge {
    use myko::{
        entities::client::{Client, ClientId},
        prelude::*,
    };

    #[myko_item]
    pub struct FamBadge {
        #[belongs_to(Client)]
        pub client_id: ClientId,
        pub label: String,
    }
}

pub mod owner {
    use myko::{
        entities::{
            client::{Client, ClientId},
            server::{Server, ServerId},
        },
        prelude::*,
    };

    #[myko_item]
    pub struct FamOwner {
        #[belongs_to(Server)]
        pub server_id: ServerId,
        #[owns_many(Client)]
        pub client_ids: Vec<ClientId>,
        pub label: String,
    }
}

pub mod status {
    use myko::{
        entities::server::{Server, ServerId},
        prelude::*,
    };

    #[myko_item]
    pub struct FamStatus {
        #[ensure_for(Server)]
        pub server_id: ServerId,
        #[default_value(String::new())]
        pub label: String,
    }
}

pub use badge::{FamBadge, FamBadgeId};
pub use leaf::{FamLeaf, FamLeafId};
pub use owner::{FamOwner, FamOwnerId};
pub use status::{FamStatus, FamStatusId};
pub use twig::{FamTwig, FamTwigId};
