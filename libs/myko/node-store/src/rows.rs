//! A server's row as the fields a node shows, and the edit a write makes.
//!
//! The node holds the state. This module reads it as a row, and compares a
//! write with it. It decides nothing about which change stands: that is the
//! node's rule, and so are the names and the height an edit goes out with.

use std::collections::BTreeMap;

use myko_entry::{Edit, EntryId, FieldEdit, FieldEdits, Payload, Seen};
use myko_node::Shown;
use serde_json::{Map, Value};

/// Every field a node holds a change of for one row, with what it shows.
pub struct Row<'a> {
    fields: BTreeMap<&'a str, Shown>,
    /// The major the row's values are in, unless a value says otherwise.
    level: u32,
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

    /// Each field that displays a value, the value, and the major it is in.
    pub fn values(&self) -> impl Iterator<Item = (&'a str, &[u8], u32)> {
        self.live()
            .map(|(name, Displayed { value, major })| (name, value, major))
    }

    /// Whether no field displays a value, as after a removal.
    pub fn is_empty(&self) -> bool {
        self.live().next().is_none()
    }

    /// The row as a JSON object, or the field that is not JSON. `None` when
    /// no field displays a value, as after a removal.
    pub fn value(&self) -> Option<Result<Value, String>> {
        if self.is_empty() {
            return None;
        }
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

    /// The edit that turns this row into `row`: one field edit for each
    /// top-level key whose value differs, and one for each field this row
    /// displays and `row` lacks. `None` when nothing differs. The node fills
    /// in what each had seen.
    ///
    /// # Errors
    ///
    /// Returns an error when a value cannot be written as JSON.
    pub fn set(&self, row: &Map<String, Value>) -> Result<Option<Edit>, serde_json::Error> {
        let mut edits = Vec::new();
        for (name, value) in row {
            let bytes = serde_json::to_vec(value)?;
            let shown = self.fields.get(name.as_str());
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
            if !row.contains_key(name) {
                edits.push(FieldEdit {
                    field: name.into(),
                    value: None,
                    seen: Seen::default(),
                });
            }
        }
        Ok(FieldEdits::new(edits).map(Edit::Fields))
    }

    /// The removal of this row, or `None` when it displays no value.
    pub fn remove(&self) -> Option<Edit> {
        if self.is_empty() {
            return None;
        }
        Some(Edit::Remove(Seen::default()))
    }
}
