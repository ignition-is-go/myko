//! A parent and a child that belongs to it, for tests of filters, routing and cascades.

use std::sync::Arc;

use myko::prelude::*;

#[myko_item]
#[derive(Eq)]
pub struct Venue {
    pub name: String,
}

#[myko_item]
#[derive(Eq)]
pub struct Seat {
    #[belongs_to(Venue)]
    pub venue_id: VenueId,
    pub label: Option<Arc<str>>,
    pub held_until: Option<Arc<str>>,
}
