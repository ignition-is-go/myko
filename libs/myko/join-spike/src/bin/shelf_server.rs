//! Spike only. The program that joins the shared root and links the shelf
//! types.

// Linked for the types it registers.
use join_spike_project as _;
use join_spike_shelf as _;

fn main() -> Result<(), join_spike::Failure> {
    join_spike::main_with(
        &[("join-spike-project", 1), ("join-spike-shelf", 1)],
        &[],
        &["SpikeProject", "SpikeNote", "ShelfClip"],
    )
}
