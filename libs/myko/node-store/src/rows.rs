//! A server's row as the fields a node shows, and the edit a write makes.
//!
//! The node holds the state. This module reads it as a row, and compares a
//! write with it. It decides nothing about which change stands: that is the
//! node's rule, and so are the names and the height an edit goes out with.

use std::collections::BTreeMap;

use myko_entry::{Edit, FieldEdit, FieldEdits, Payload, Seen};
use myko_node::Shown;
use serde_json::{Map, Value};

/// Every field a node holds a change of for one row, with what it shows.
pub struct Row<'a>(BTreeMap<&'a str, Shown>);

/// The value a field displays. A collision displays its first alternate.
fn displayed(shown: &Shown) -> Option<&[u8]> {
    match shown {
        Shown::Unknown | Shown::Absent => None,
        Shown::Value(value) => Some(value),
        Shown::Collision(alternates) => alternates.first()?.value.as_deref(),
    }
}

impl<'a> Row<'a> {
    pub fn of(fields: impl Iterator<Item = (&'a str, Shown)>) -> Self {
        Self(fields.collect())
    }

    /// The fields that display a value.
    fn live(&self) -> impl Iterator<Item = (&'a str, &[u8])> {
        self.0
            .iter()
            .filter_map(|(name, shown)| Some((*name, displayed(shown)?)))
    }

    /// The row as a JSON object, or the field that is not JSON. `None` when
    /// no field displays a value, as after a removal.
    pub fn value(&self) -> Option<Result<Value, String>> {
        self.live().next()?;
        let object: Result<Map<String, Value>, String> = self
            .live()
            .map(|(name, value)| {
                serde_json::from_slice(value)
                    .map(|value| (name.to_owned(), value))
                    .map_err(|error| format!("field {name} is not JSON: {error}"))
            })
            .collect();
        Some(object.map(Value::Object))
    }

    /// The fields that hold a collision.
    pub fn collided(&self) -> Vec<String> {
        self.0
            .iter()
            .filter(|(_, shown)| matches!(shown, Shown::Collision(_)))
            .map(|(name, _)| (*name).to_owned())
            .collect()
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
            if self.0.get(name.as_str()).and_then(displayed) != Some(&bytes) {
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
        self.live().next()?;
        Some(Edit::Remove(Seen::default()))
    }
}
