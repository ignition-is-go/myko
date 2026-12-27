//! `Ranked` holds types of its own, `Dropped` is gone, `Draft` is `Page`,
//! `Sheet` is `Leaflet`, and another crate has `Tag`.

use myko::{myko_subtype, prelude::*, stored::as_is};
use serde_json::{Value, json};

myko::stored_types!(gone("Dropped"), gone("Tag"));

/// Another name in the program, and the same on the wire.
#[myko_subtype]
pub struct Position {
    pub y: Option<i64>,
    pub x: i64,
}

pub mod plain {
    use super::*;

    #[myko_item(undoable)]
    pub struct Plain {
        pub title: String,
        pub place: Position,
    }
}

#[myko_subtype]
pub enum Unit {
    Steps,
    Other(String),
}

#[myko_subtype]
pub struct Rank {
    pub value: i64,
    pub unit: Unit,
}

pub mod ranked {
    use super::*;

    #[myko_item(undoable, reads(1 = rank_as_text, 2 = rank_with_unit))]
    pub struct Ranked {
        pub rank: Rank,
    }
}

fn rank_as_text(field: &str, value: Value) -> Option<Value> {
    match field {
        "rank" => Some(value.as_i64()?.to_string().into()),
        _ => Some(value),
    }
}

fn rank_with_unit(field: &str, value: Value) -> Option<Value> {
    match field {
        "rank" => {
            let rank: i64 = value.as_str()?.parse().ok()?;
            Some(json!({ "value": rank, "unit": "Steps" }))
        }
        _ => Some(value),
    }
}

/// Only the fourth build has it.
#[cfg(feature = "extra")]
pub mod extra {
    use super::*;

    #[myko_item(undoable)]
    pub struct Extra {
        pub text: String,
    }
}

pub mod page {
    use super::*;

    #[myko_item(undoable, was("Draft"), reads(1 = as_is, 2 = pinned_or_not))]
    pub struct Page {
        pub body: String,
        #[serde(default)]
        pub pinned: bool,
    }
}

fn pinned_or_not(field: &str, value: Value) -> Option<Value> {
    match field {
        "pinned" => Some(value.as_bool().unwrap_or_default().into()),
        _ => Some(value),
    }
}

/// It is shared, so another node can write rows of it.
pub mod leaflet {
    use super::*;

    #[myko_item(shared(root), undoable, was("Sheet"))]
    pub struct Leaflet {
        pub body: String,
    }
}
