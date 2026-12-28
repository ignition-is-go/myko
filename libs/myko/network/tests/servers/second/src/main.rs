//! Test only. A server that knows the types both programs have, and no other.

// Linked for the types and the command that it registers.
use two_servers_rows as _;

fn main() -> std::process::ExitCode {
    two_servers_types::run()
}
