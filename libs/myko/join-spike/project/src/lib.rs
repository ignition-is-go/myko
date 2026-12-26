//! Spike only. The row that both programs know: the shared root shows as it.

use myko::prelude::*;

#[myko_item(securable)]
#[myko_external(SET, DEL)]
pub struct SpikeProject {
    pub name: String,
    /// Each program writes one of these, to show that two writers of one row
    /// do not take each other's fields back.
    pub stage_note: Option<String>,
    pub shelf_note: Option<String>,
}

mod note;
pub use note::*;
