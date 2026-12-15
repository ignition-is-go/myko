//! A crate marked with `shared_types!` may not define sagas: every service
//! linking it would run them against the same shared log.

pub use myko::*;
use std::sync::Arc;

use myko::{
    command::{CommandContext, CommandError},
    entities::server::Server,
    prelude::*,
    wire::{MEvent, MEventType},
};

myko::shared_types!();

#[myko_command]
pub struct Noop {}

impl CommandHandler for Noop {
    fn execute(self, _ctx: CommandContext) -> Result<(), CommandError> {
        Ok(())
    }
}

#[myko_saga]
pub struct SagaInSharedCrate;

impl myko::saga::SagaHandler for SagaInSharedCrate {
    type EventItem = Server;
    type Command = Noop;
    const EVENT_TYPE: MEventType = MEventType::SET;

    fn handle(_item: Server, _event: MEvent, _ctx: Arc<myko::saga::SagaContext>) -> Option<Noop> {
        None
    }
}

#[test]
fn a_saga_in_a_shared_types_crate_is_refused() {
    let error = myko::saga::check_no_sagas_in_shared_crates().err();
    assert!(
        error
            .as_deref()
            .is_some_and(|message| message.contains("SagaInSharedCrate")),
        "{error:?}"
    );
}
