//! The commands that a crash interrupted.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, PoisonError},
};

use myko::{
    graph::EntityRef,
    server::{InterruptedCommand, InterruptedDelete},
};
use myko_entry::{Edit, Subject};
use uuid::Uuid;

use super::{
    History, Reading,
    index::{Unended, Whose, is_own_type},
};

/// Which commands count as interrupted, and what was read of them.
pub struct Interrupted {
    /// The newest entry when the store opened. A command without an end that
    /// an entry after it names still runs.
    until: u64,
    listed: Mutex<Option<Arc<[InterruptedCommand]>>>,
}

impl Interrupted {
    pub const fn until(until: u64) -> Self {
        Self {
            until,
            listed: Mutex::new(None),
        }
    }
}

fn id_of(command: &Unended) -> Arc<str> {
    Uuid::from_bytes(command.command.0).to_string().into()
}

impl History {
    /// Every command that a crash interrupted, the oldest first.
    pub(crate) fn interrupted(self: &Arc<Self>) -> Result<Arc<[InterruptedCommand]>, String> {
        let listed = &self.interrupted.listed;
        // Held while they are read, so what is read is never older than the
        // last call that asked to have it read again.
        let mut listed = listed.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(listed) = listed.as_ref() {
            return Ok(Arc::clone(listed));
        }
        let found: Arc<[_]> = self.checked(|| self.read()?.interrupted())?.into();
        *listed = Some(Arc::clone(&found));
        drop(listed);
        Ok(found)
    }

    pub(crate) fn list_interrupted_again(&self) {
        let listed = &self.interrupted.listed;
        *listed.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// The rows that interrupted commands removed, of those that no operator
    /// has seen.
    pub(crate) fn interrupted_deletes(self: &Arc<Self>) -> Result<Vec<InterruptedDelete>, String> {
        self.checked(|| {
            let mut reading = self.read()?;
            let mut deletes = Vec::new();
            for command in reading.view.commands(self.interrupted.until)? {
                if command.seen {
                    continue;
                }
                for number in reading.view.entries_of(command.command)? {
                    let change = reading.change(number)?;
                    if let (Edit::Remove(_), Subject::Entity(id)) = (&change.edit, &change.subject)
                    {
                        // Nothing in this build belongs to a row of another
                        // package, whatever its type is called.
                        if !is_own_type(&change.ty, &change.ty.name) {
                            continue;
                        }
                        let ty = reading.ty(&change.ty.name)?;
                        deletes.push(InterruptedDelete {
                            id: id_of(&command),
                            record: reading.event(&ty, id, number)?.record,
                        });
                    }
                }
            }
            Ok(deletes)
        })
    }
}

impl Reading<'_> {
    fn interrupted(&mut self) -> Result<Vec<InterruptedCommand>, String> {
        let mut found = Vec::new();
        for command in self.view.commands(self.history.interrupted.until)? {
            let mut rows = BTreeSet::new();
            for number in self.view.entries_of(command.command)? {
                let change = self.change(number)?;
                if let Subject::Entity(id) = &change.subject {
                    rows.insert((Arc::clone(&change.ty.name), Arc::clone(id)));
                }
                self.forget();
            }
            found.push(InterruptedCommand {
                id: id_of(&command),
                command: command.name,
                transaction_id: command.transaction,
                user_id: command.user,
                rows: rows
                    .into_iter()
                    .map(|(ty, id)| EntityRef::new(ty, id))
                    .collect(),
                seen: command.seen,
            });
        }
        Ok(found)
    }

    /// Whether a crash interrupted a command of the transaction `whose`.
    pub(super) fn is_interrupted(&self, whose: Whose<'_>) -> Result<bool, String> {
        let commands = self.view.commands(self.history.interrupted.until)?;
        Ok(commands.iter().any(|command| {
            *command.transaction == *whose.transaction
                && command.user.as_deref().unwrap_or_default() == whose.user
        }))
    }
}
