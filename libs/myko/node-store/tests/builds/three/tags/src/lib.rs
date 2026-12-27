//! `Tag`, which was of `fixture-notes` until its major 3, and `Mark`, which was
//! of `fixture-first`.

use myko::{prelude::*, stored::as_is};
use serde_json::Value;

myko::stored_types!();

pub mod tag {
    use super::*;

    #[myko_item(undoable, was("fixture-notes/Tag", until = 3, reads(1..=2 = as_is)))]
    pub struct Tag {
        pub label: String,
        #[serde(default)]
        pub weight: u32,
    }
}

pub mod mark {
    use super::*;

    #[myko_item(undoable, was("fixture-first/Mark", until = 2, reads(1 = at_as_text)))]
    pub struct Mark {
        pub at: String,
    }
}

fn at_as_text(field: &str, value: Value) -> Option<Value> {
    match field {
        "at" => Some(value.as_i64()?.to_string().into()),
        _ => Some(value),
    }
}
