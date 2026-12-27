//! A child of a type that had another name before.

use fixture_notes::page::Page;
use myko::prelude::*;

myko::stored_types!();

#[myko_item]
pub struct Slip {
    #[belongs_to(Page)]
    pub page_id: fixture_notes::page::PageId,
}
