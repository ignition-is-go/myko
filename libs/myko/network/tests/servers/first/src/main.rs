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

fn main() -> std::process::ExitCode {
    two_servers_types::run()
}
