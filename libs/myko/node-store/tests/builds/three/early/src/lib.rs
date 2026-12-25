//! It records them from here on. Builds before wrote its rows at major 0.

use myko::prelude::*;

myko::stored_types!();

#[myko_item(undoable)]
pub struct Early {
    pub count: u32,
}
