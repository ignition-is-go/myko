//! Test only. A server with one type that the other program does not know.

use myko::prelude::*;
use two_servers_types::{ConnectProject, ConnectProjectId};

/// A row under the project that only this program knows. The other one holds
/// its entries and shows nothing of it.
#[myko_item(shared(below = project_id))]
pub struct StageCue {
    #[belongs_to(ConnectProject)]
    pub project_id: ConnectProjectId,
    pub name: String,
}

// Linked for the types and the command that it registers.
use two_servers_rows as _;

fn main() -> std::process::ExitCode {
    two_servers_types::run()
}
