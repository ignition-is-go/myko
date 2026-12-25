//! `Loose` is another shape, and nobody wrote a reader.

use myko::prelude::*;

myko::stored_types!();

#[myko_item(undoable)]
pub struct Loose {
    pub size: String,
}
