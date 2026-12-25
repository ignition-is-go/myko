//! The first major.

use myko::prelude::*;

myko::stored_types!();

#[myko_item(undoable)]
pub struct Loose {
    pub size: i64,
}
