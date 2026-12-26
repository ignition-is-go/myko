//! Spike only. The program that founds the shared root and links the stage
//! types.

// Linked for the types it registers.
use join_spike_project as _;
use join_spike_stage as _;

fn main() -> Result<(), join_spike::Failure> {
    join_spike::main_with(
        &[("join-spike-project", 1), ("join-spike-stage", 1)],
        // A shortcut: the founder is told the package that only the other
        // program links, so that it can record its level.
        &[("join-spike-shelf", 1)],
        &["SpikeProject", "SpikeNote", "StageCue"],
    )
}
