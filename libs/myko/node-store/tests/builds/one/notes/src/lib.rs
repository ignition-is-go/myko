//! The first major.

use myko::{myko_subtype, prelude::*};

myko::stored_types!();

#[myko_subtype]
pub struct Place {
    pub x: i64,
    pub y: Option<i64>,
}

pub mod plain {
    use super::*;

    #[myko_item(undoable)]
    pub struct Plain {
        pub title: String,
        pub place: Place,
    }
}

pub mod ranked {
    use super::*;

    #[myko_item(undoable)]
    pub struct Ranked {
        pub rank: i64,
        pub note: String,
    }
}

pub mod dropped {
    use super::*;

    #[myko_item(undoable)]
    pub struct Dropped {
        pub text: String,
    }
}

pub mod draft {
    use super::*;

    #[myko_item(undoable)]
    pub struct Draft {
        pub body: String,
    }
}

pub mod tag {
    use super::*;

    #[myko_item(undoable)]
    pub struct Tag {
        pub label: String,
    }
}

/// It is shared, so another node can write rows of it.
pub mod sheet {
    use super::*;

    #[myko_item(shared(root), undoable)]
    pub struct Sheet {
        pub body: String,
    }
}
