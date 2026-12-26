//! Spike only. A type that one of the two programs defines and the other
//! does not know.

use join_spike_project::{SpikeProject, SpikeProjectId};
use myko::prelude::*;

#[myko_item]
#[myko_external(SET, DEL)]
pub struct StageCue {
    #[belongs_to(SpikeProject)]
    pub project_id: SpikeProjectId,
    pub name: String,
}
