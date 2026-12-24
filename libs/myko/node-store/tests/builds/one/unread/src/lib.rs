//! The first major.

use myko::prelude::*;

myko::stored_types!();

#[myko_item]
pub struct Loose {
    pub size: i64,
}
