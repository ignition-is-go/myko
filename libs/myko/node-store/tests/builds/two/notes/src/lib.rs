//! `Ranked` is another shape, and `Draft` has one more field that may be
//! missing.

use myko::{myko_subtype, prelude::*, stored::as_is};
use serde_json::Value;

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

    #[myko_item(undoable, reads(1 = rank_as_text))]
    pub struct Ranked {
        pub rank: String,
        pub note: String,
    }
}

fn rank_as_text(field: &str, value: Value) -> Option<Value> {
    match field {
        "rank" => Some(value.as_i64()?.to_string().into()),
        _ => Some(value),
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

    #[myko_item(undoable, reads(1 = as_is))]
    pub struct Draft {
        pub body: String,
        pub pinned: Option<bool>,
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
