//! Spike only.

use myko::prelude::*;

use crate::{SpikeProject, SpikeProjectId};

/// A child of the project that both programs know. When the project is
/// deleted, each program would delete it by its own cascade.
#[myko_item]
#[myko_external(SET, DEL)]
pub struct SpikeNote {
    #[belongs_to(SpikeProject)]
    pub project_id: SpikeProjectId,
    pub text: String,
}
