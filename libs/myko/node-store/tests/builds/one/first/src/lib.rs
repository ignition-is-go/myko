//! A crate that the third build does not link any more.

use myko::prelude::*;

myko::stored_types!();

#[myko_item(undoable)]
pub struct Mark {
    pub at: i64,
}
