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
    index::{Unended, Whose, name_of},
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
        // They are all in the node's own chain, whatever other chains there are.
        let found = self.checked(|| self.reading(self.view_of_own_chain()?).interrupted())?;
        let found: Arc<[_]> = found.into();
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
    ///
    /// One that this build does not read as it was is left out. The start then
    /// removes what belongs to it as it does for any row that is not there, and
    /// not as a part of the command.
    pub(crate) fn interrupted_deletes(self: &Arc<Self>) -> Result<Vec<InterruptedDelete>, String> {
        if let Some(foreign) = &self.lock().foreign {
            tracing::warn!(
                %foreign,
                "what an interrupted command removed is not looked up"
            );
            return Ok(Vec::new());
        }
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
                        let name = name_of(&change.ty);
                        let ty = reading.ty(&name);
                        match ty.and_then(|ty| reading.event(&ty, id, number)) {
                            Ok(event) => deletes.push(InterruptedDelete {
                                id: id_of(&command),
                                record: event.record,
                            }),
                            Err(error) if reading.is_cut_off.get() => return Err(error),
                            Err(error) => tracing::warn!(
                                command = %command.name,
                                r#type = %name,
                                %id,
                                %error,
                                "this build does not read a row that an interrupted command \
                                 removed as it was"
                            ),
                        }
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
                    rows.insert((Arc::from(name_of(&change.ty)), Arc::clone(id)));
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
