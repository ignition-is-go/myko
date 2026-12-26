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
    /// What the last load found.
    not_loaded: Vec<String>,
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
            not_loaded: Vec::new(),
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

    /// Notes what a load found.
    pub fn loaded(&self, not_loaded: Vec<String>) {
        self.said().not_loaded = not_loaded;
        self.say();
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
            .chain(said.served.told_lost())
            .chain(said.not_loaded.iter().cloned())
            .chain(self.interrupted())
            .collect();
        self.health
            .set_limited((!all.is_empty()).then(|| all.join(". ")));
        self.health.set_not_known(said.served.told_unknown());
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
