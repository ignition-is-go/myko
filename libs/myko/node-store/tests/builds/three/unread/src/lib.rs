//! The reader that the build before lacks.

use myko::prelude::*;
use serde_json::Value;

myko::stored_types!();

#[myko_item(undoable, reads(1 = size_as_text))]
pub struct Loose {
    pub size: String,
}

fn size_as_text(field: &str, value: Value) -> Option<Value> {
    match field {
        "size" => Some(value.as_i64()?.to_string().into()),
        _ => Some(value),
    }
}
