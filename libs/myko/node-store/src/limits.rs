//! What the health says for as long as the store is open: the rows it holds
//! back, what is lost or not known of rows it serves, the rows a server could
//! not load, and the commands that a crash interrupted.
//!
//! Each of these is found at another moment. They are kept apart here, so that
//! none of them takes the place of another.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use myko::server::PersistHealth;

use crate::{
    forms::{Mark, Served},
    history::History,
};

pub struct Limits {
    health: Arc<PersistHealth>,
    history: Arc<History>,
    said: Mutex<Said>,
}

#[derive(Default)]
struct Said {
    /// What the start found.
    held_back: Option<String>,
    served: Served,
    /// How many changes the node refused after the store had taken them, and
    /// why it refused the first.
    refused: Option<(u64, String)>,
    /// What the last load found.
    not_loaded: Vec<String>,
    /// Rows the last load left on purpose. Nothing is wrong with them.
    left: Option<String>,
}

impl Said {
    fn refusal(&self) -> Option<String> {
        self.refused.as_ref().map(|(count, why)| {
            format!(
                "{count} change(s) that the store had taken are not stored, because the node \
                 refused them. The first: {why}. The server shows them until it starts again"
            )
        })
    }
}

impl Limits {
    pub fn new(
        health: Arc<PersistHealth>,
        history: Arc<History>,
        held_back: Option<String>,
        served: Served,
    ) -> Self {
        served.log();
        let said = Said {
            held_back,
            served,
            refused: None,
            not_loaded: Vec::new(),
            left: None,
        };
        let limits = Self {
            health,
            history,
            said: Mutex::new(said),
        };
        limits.say();
        limits
    }

    fn said(&self) -> MutexGuard<'_, Said> {
        self.said.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes what a load found: rows it could not load, and rows it `left`
    /// on purpose.
    pub fn loaded(&self, not_loaded: Vec<String>, left: Option<String>) {
        let mut said = self.said();
        said.not_loaded = not_loaded;
        said.left = left;
        drop(said);
        self.say();
    }

    /// Notes a change that is not stored although the store took it.
    pub fn refused(&self, why: String) {
        let mut said = self.said();
        let (count, _) = said.refused.get_or_insert((0, why));
        *count = count.saturating_add(1);
        drop(said);
        self.say();
    }

    /// What was refused after the store had taken it.
    pub fn refusal(&self) -> Option<String> {
        self.said().refusal()
    }

    /// See [`Served::marks`].
    ///
    /// # Errors
    ///
    /// Returns an error if nothing is said of one of them.
    pub fn marks(&self, types: &[Arc<str>]) -> Result<Vec<Mark>, String> {
        self.said().served.marks(types)
    }

    /// Notes what is on the disk now: that an operator saw these.
    pub fn see(&self, marks: Vec<Mark>) {
        self.said().served.see(marks);
        self.say();
    }

    /// Puts all of it in the health, with what the history says now.
    pub fn say(&self) {
        // Held until it is in the health, so what an earlier call read never
        // comes after what a later one did.
        let said = self.said();
        let all: Vec<_> = said
            .held_back
            .iter()
            .cloned()
            .chain(said.refusal())
            .chain(said.served.told_lost())
            .chain(said.not_loaded.iter().cloned())
            .chain(self.interrupted())
            .collect();
        self.health
            .set_limited((!all.is_empty()).then(|| all.join(". ")));
        let no_fault: Vec<_> = said
            .served
            .told_unknown()
            .into_iter()
            .chain(said.left.iter().cloned())
            .collect();
        self.health
            .set_not_known((!no_fault.is_empty()).then(|| no_fault.join(". ")));
        drop(said);
    }

    fn interrupted(&self) -> Option<String> {
        let commands = match self.history.interrupted() {
            Ok(commands) => commands,
            Err(error) => {
                return Some(format!(
                    "nobody can say whether a crash interrupted a command: {error}"
                ));
            }
        };
        let unseen = commands.iter().filter(|command| !command.seen);
        let named: Vec<_> = unseen
            .map(|command| format!("{} ({})", command.command, command.id))
            .collect();
        (!named.is_empty()).then(|| {
            format!(
                "a crash interrupted {} command(s), and what they wrote until then is stored: {}. \
                 SeeInterruptedCommands says that this was dealt with",
                named.len(),
                named.join(", ")
            )
        })
    }
}
