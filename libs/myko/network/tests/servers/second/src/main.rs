//! Test only. A server with one type that the other program does not know.
//! That program owns the project in the test, so its build never opened the
//! project for this package.

use myko::prelude::*;
use two_servers_types::{ConnectProject, ConnectProjectId};
// Linked for the types and the command that it registers.
use two_servers_rows as _;

/// A row under the project that only this program knows.
#[myko_item(shared(below = project_id))]
pub struct HouseLight {
    #[belongs_to(ConnectProject)]
    pub project_id: ConnectProjectId,
    pub name: String,
}

fn main() -> std::process::ExitCode {
    two_servers_types::run()
}
