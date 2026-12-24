//! `Tag`, which was of `fixture-notes` until its major 3.

use myko::{prelude::*, stored::as_is};

myko::stored_types!();

#[myko_item(was("fixture-notes/Tag", until = 3, reads(1 = as_is)))]
pub struct Tag {
    pub label: String,
    #[serde(default)]
    pub weight: u32,
}
