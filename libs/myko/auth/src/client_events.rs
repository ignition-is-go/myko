//! Explicit per-operation opt-in for raw remote entity mutations.
use crate::{AuthError, EventChange};
use std::{collections::HashMap, sync::OnceLock};

/// Raw remote changes admitted by an entity's schema, subject to authorization.
pub struct ExternalEventRegistration {
    pub entity_type: &'static str,
    pub set: bool,
    pub delete: bool,
    /// A raw remote SET whose item already heads the durable log may be dropped there.
    pub dedupe_set: bool,
}
inventory::collect!(ExternalEventRegistration);

#[derive(Clone, Copy, Default)]
struct Admitted {
    set: bool,
    delete: bool,
    dedupe_set: bool,
}

fn external_events() -> &'static HashMap<&'static str, Admitted> {
    static ENTITIES: OnceLock<HashMap<&'static str, Admitted>> = OnceLock::new();
    ENTITIES.get_or_init(|| {
        let mut entities = HashMap::<_, Admitted>::new();
        for registration in inventory::iter::<ExternalEventRegistration> {
            let admitted = entities.entry(registration.entity_type).or_default();
            admitted.set |= registration.set;
            admitted.delete |= registration.delete;
            admitted.dedupe_set |= registration.dedupe_set;
        }
        entities
    })
}

/// Whether raw remote SETs of this entity type opted into durable deduplication.
#[must_use]
pub fn dedupes_set(entity_type: &str) -> bool {
    external_events()
        .get(entity_type)
        .is_some_and(|admitted| admitted.dedupe_set)
}

/// Enforce per-operation opt-in before accepting raw remote entity events.
/// # Errors
/// Rejects events whose SET or DEL operation is not declared on the entity.
pub fn authorize(entity_type: &str, change: EventChange) -> Result<(), AuthError> {
    if external_events()
        .get(entity_type)
        .is_some_and(|admitted| match change {
            EventChange::Set => admitted.set,
            EventChange::Delete => admitted.delete,
        })
    {
        Ok(())
    } else {
        Err(AuthError::Forbidden)
    }
}
