//! A server's row as the fields a node shows, and the edit a write makes.
//!
//! The node holds the state. This module reads it as a row, and compares a
//! write with it. It decides nothing about which change stands: that is the
//! node's rule, and so are the names and the height an edit goes out with.

use std::collections::BTreeMap;

use myko::{prelude::ToValue as _, server::Replaces};
use myko_entry::{Edit, EntryId, FieldEdit, FieldEdits, Payload, Seen};
use myko_node::Shown;
use serde_json::{Map, Value};

/// Every field a node holds a change of for one row, with what it shows.
pub struct Row<'a> {
    fields: BTreeMap<&'a str, Shown>,
    /// The major the row's values are in, unless a value says otherwise.
    level: u32,
}

/// The row that a write replaces, as its writer knew it.
pub enum Replaced {
    Row(Map<String, Value>),
    Nothing,
    /// The writer did not know the row, so the write is of all that the node
    /// shows.
    Unknown,
}

impl Replaced {
    pub fn of(replaces: &Replaces) -> Self {
        match replaces {
            Replaces::Row(row) => match row.to_value() {
                Value::Object(row) => Self::Row(row),
                _ => Self::Unknown,
            },
            Replaces::Nothing => Self::Nothing,
            Replaces::Unknown => Self::Unknown,
        }
    }
}

/// A value a field displays, and the major it was written at.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Displayed<'v> {
    value: &'v [u8],
    major: u32,
}

/// A field whose changes collide, and the entry of each value of it, the one
/// it displays first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Collided {
    pub field: String,
    pub entries: Vec<EntryId>,
}

impl<'a> Row<'a> {
    pub fn of(fields: impl Iterator<Item = (&'a str, Shown)>, level: u32) -> Self {
        Self {
            fields: fields.collect(),
            level,
        }
    }

    /// The value a field displays. A collision displays its first alternate.
    fn displayed<'v>(&self, shown: &'v Shown) -> Option<Displayed<'v>> {
        let (value, major) = match shown {
            // `Node::fields` returns an error once a node is stopped, so no
            // row is made of its answers.
            Shown::Unknown | Shown::Absent | Shown::NeedsNewer { .. } | Shown::Stopped => {
                return None;
            }
            Shown::Value(value) => (value.as_slice(), self.level),
            Shown::Older { value, major } => (value.as_slice(), *major),
            Shown::Collision(alternates) => {
                let first = alternates.first()?;
                (first.value.as_deref()?, first.major)
            }
        };
        Some(Displayed { value, major })
    }

    /// The fields that display a value.
    fn live(&self) -> impl Iterator<Item = (&'a str, Displayed<'_>)> {
        self.fields
            .iter()
            .filter_map(|(name, shown)| Some((*name, self.displayed(shown)?)))
    }

    /// The row as a JSON object, or the field that is not JSON. `None` when
    /// no field displays a value, as after a removal.
    pub fn value(&self) -> Option<Result<Value, String>> {
        self.live().next()?;
        let object: Result<Map<String, Value>, String> = self
            .live()
            .map(|(name, Displayed { value, major })| {
                if major != self.level {
                    return Err(format!(
                        "field {name} is as major {major} has it, and the row is at {}",
                        self.level
                    ));
                }
                serde_json::from_slice(value)
                    .map(|value| (name.to_owned(), value))
                    .map_err(|error| format!("field {name} is not JSON: {error}"))
            })
            .collect();
        Some(object.map(Value::Object))
    }

    /// The fields that hold a collision.
    pub fn collided(&self) -> Vec<Collided> {
        self.fields
            .iter()
            .filter_map(|(name, shown)| match shown {
                Shown::Collision(alternates) => Some(Collided {
                    field: (*name).to_owned(),
                    entries: alternates.iter().map(|value| value.entry).collect(),
                }),
                _ => None,
            })
            .collect()
    }

    /// The collisions that `edit` replaces.
    pub fn settled_by(&self, edit: &Edit) -> Vec<Collided> {
        let mut settled = self.collided();
        if let Edit::Fields(edits) = edit {
            settled.retain(|collided| {
                edits
                    .edits()
                    .iter()
                    .any(|edit| *edit.field == *collided.field)
            });
        }
        settled
    }

    /// The edit that a write of the whole `row` makes, which replaces
    /// `replaced`: one field edit for each top-level key that it changes and
    /// one for each that it takes away. `None` when it changes nothing. The
    /// node fills in what each had seen.
    ///
    /// A field with the value that it had in `replaced` is no change of this
    /// writer. It is written all the same when the node holds no change of it,
    /// or has it as an older level wrote it.
    ///
    /// # Errors
    ///
    /// Returns an error when a value cannot be written as JSON.
    pub fn set(
        &self,
        row: &Map<String, Value>,
        replaced: &Replaced,
    ) -> Result<Option<Edit>, serde_json::Error> {
        let mut edits = Vec::new();
        // Somebody else removed the row since. A part of it would be no row.
        let is_there = self.live().next().is_some();
        for (name, value) in row {
            let bytes = serde_json::to_vec(value)?;
            let shown = self.fields.get(name.as_str());
            if is_there
                && let Replaced::Row(old) = replaced
                && let Some(old) = old.get(name)
                && self.is_of_this_level(shown)
                && serde_json::to_vec(old)? == bytes
            {
                continue;
            }
            let same = Displayed {
                value: &bytes,
                major: self.level,
            };
            if shown.and_then(|shown| self.displayed(shown)) != Some(same) {
                edits.push(FieldEdit {
                    field: name.as_str().into(),
                    value: Some(Payload::new(bytes)),
                    seen: Seen::default(),
                });
            }
        }
        for (name, _) in self.live() {
            let had = match replaced {
                Replaced::Row(old) => old.contains_key(name),
                Replaced::Nothing => false,
                Replaced::Unknown => true,
            };
            if had && !row.contains_key(name) {
                edits.push(FieldEdit {
                    field: name.into(),
                    value: None,
                    seen: Seen::default(),
                });
            }
        }
        Ok(FieldEdits::new(edits).map(Edit::Fields))
    }

    /// Whether the node holds a change of a field, and shows it as this level
    /// has it or as nothing.
    fn is_of_this_level(&self, shown: Option<&Shown>) -> bool {
        shown.is_some_and(|shown| {
            !matches!(shown, Shown::Unknown)
                && self
                    .displayed(shown)
                    .is_none_or(|displayed| displayed.major == self.level)
        })
    }

    /// The removal of this row, or `None` when it displays no value.
    pub fn remove(&self) -> Option<Edit> {
        self.live().next()?;
        Some(Edit::Remove(Seen::default()))
    }
}
