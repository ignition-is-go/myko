//! The rows a node's chain adds up to, by field.
//!
//! This table is what the store compares each write with, and what it loads
//! a server from. It holds the newest value of every field of every row, and
//! the entry that set it. A removed row keeps only its removal, so a later
//! write of the same row can name it.
//!
//! It is rebuilt by reading the whole chain at each start. A state index in
//! the journal, kept by root, type, subject and field and written in the
//! same commit as each entry, would replace both the scan and this copy in
//! memory.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::Arc,
};

use myko_entry::{Edit, EntryId, FieldEdit, FieldEdits, Payload, Seen, TypeName};
use serde_json::{Map, Value};

struct Field {
    value: Payload,
    entry: EntryId,
}

enum Row {
    Live(BTreeMap<Arc<str>, Field>),
    Removed(EntryId),
}

#[derive(Default)]
pub struct Rows {
    types: HashMap<TypeName, HashMap<Arc<str>, Row>>,
    /// One copy of each field name, shared by every row that has the field.
    names: HashSet<Arc<str>>,
}

#[derive(Debug, thiserror::Error)]
#[error("a field of {ty} {id} cannot be written as JSON: {error}")]
pub struct Unwritable {
    ty: TypeName,
    id: Arc<str>,
    error: serde_json::Error,
}

impl Rows {
    fn row(&self, ty: &TypeName, id: &str) -> Option<&Row> {
        self.types.get(ty)?.get(id)
    }

    /// The edit that turns the row held for `id` into `row`: one field edit
    /// for each top-level key whose value differs, and one for each key the
    /// held row has and `row` lacks. `None` when nothing differs.
    ///
    /// # Errors
    ///
    /// Returns an error when a value cannot be written as JSON.
    pub fn set(
        &self,
        ty: &TypeName,
        id: &Arc<str>,
        row: &Map<String, Value>,
    ) -> Result<Option<Edit>, Unwritable> {
        let held = self.row(ty, id);
        let (fields, removal) = match held {
            Some(Row::Live(fields)) => (Some(fields), None),
            Some(Row::Removed(removal)) => (None, Some(*removal)),
            None => (None, None),
        };
        let mut edits = Vec::new();
        for (name, value) in row {
            let bytes = serde_json::to_vec(value).map_err(|error| Unwritable {
                ty: ty.clone(),
                id: Arc::clone(id),
                error,
            })?;
            let before = fields.and_then(|fields| fields.get(name.as_str()));
            if before.is_some_and(|field| field.value.as_bytes() == bytes) {
                continue;
            }
            edits.push(FieldEdit {
                field: Arc::from(name.as_str()),
                value: Some(Payload::new(bytes)),
                seen: Seen::new(
                    before
                        .map(|field| field.entry)
                        .or(removal)
                        .into_iter()
                        .collect(),
                ),
            });
        }
        for (name, field) in fields.into_iter().flatten() {
            if !row.contains_key(name.as_ref()) {
                edits.push(FieldEdit {
                    field: Arc::clone(name),
                    value: None,
                    seen: Seen::new(vec![field.entry]),
                });
            }
        }
        Ok(FieldEdits::new(edits).map(Edit::Fields))
    }

    /// The removal of the row held for `id`, naming every entry that set one
    /// of its fields. `None` when no live row is held.
    pub fn remove(&self, ty: &TypeName, id: &str) -> Option<Edit> {
        match self.row(ty, id)? {
            Row::Live(fields) => Some(Edit::Remove(Seen::new(
                fields.values().map(|field| field.entry).collect(),
            ))),
            Row::Removed(_) => None,
        }
    }

    /// Takes in one accepted change, written by `entry`.
    pub fn apply(&mut self, ty: &TypeName, id: &Arc<str>, edit: &Edit, entry: EntryId) {
        let Self { types, names } = self;
        let rows = types.entry(ty.clone()).or_default();
        match edit {
            Edit::Remove(_) => {
                rows.insert(Arc::clone(id), Row::Removed(entry));
            }
            Edit::Fields(edits) => {
                let row = rows
                    .entry(Arc::clone(id))
                    .or_insert_with(|| Row::Live(BTreeMap::new()));
                if matches!(row, Row::Removed(_)) {
                    *row = Row::Live(BTreeMap::new());
                }
                let Row::Live(fields) = row else {
                    return;
                };
                for edit in edits.edits() {
                    match &edit.value {
                        Some(value) => {
                            let name = names.get(&edit.field).cloned().unwrap_or_else(|| {
                                names.insert(Arc::clone(&edit.field));
                                Arc::clone(&edit.field)
                            });
                            fields.insert(
                                name,
                                Field {
                                    value: value.clone(),
                                    entry,
                                },
                            );
                        }
                        None => {
                            fields.remove(&edit.field);
                        }
                    }
                }
            }
        }
    }

    /// Every type the table holds a row of, live or removed.
    pub fn types(&self) -> impl Iterator<Item = &TypeName> {
        self.types.keys()
    }

    /// Every live row, as the JSON object its fields make.
    ///
    /// # Errors
    ///
    /// Returns the type, id and field of a value that is not JSON.
    pub fn live(&self) -> impl Iterator<Item = Result<(&TypeName, Value), String>> {
        self.types.iter().flat_map(|(ty, rows)| {
            rows.iter().filter_map(move |(id, row)| {
                let Row::Live(fields) = row else {
                    return None;
                };
                let object: Result<Map<String, Value>, String> = fields
                    .iter()
                    .map(|(name, field)| {
                        serde_json::from_slice(field.value.as_bytes())
                            .map(|value| (name.to_string(), value))
                            .map_err(|error| {
                                format!("field {name} of {ty} {id} is not JSON: {error}")
                            })
                    })
                    .collect();
                Some(object.map(|object| (ty, Value::Object(object))))
            })
        })
    }
}

#[cfg(test)]
#[allow(
    clippy::panic_in_result_fn,
    clippy::unwrap_used,
    clippy::indexing_slicing
)]
mod tests {
    use myko_entry::Keypair;
    use serde_json::json;

    use super::*;

    fn entry(seed: u8) -> EntryId {
        // Any distinct entry ids do: the table only compares and stores them.
        use myko_entry::{
            Content, FoundPrincipal, Member, Millis, NodeId, NodeList, Opens, Place, Roles,
            RootKind, RuleSet, Salt, Signer as _, Signs, Starts, Unsigned,
        };
        let key = Keypair::from_seed(&[seed; 32]);
        let nodes = NodeList::new(vec![Member {
            node: NodeId::of_first_key(&key.public()),
            key: key.public(),
            roles: Roles {
                signs: Signs::Votes,
                hosts_proof_page: false,
            },
        }])
        .unwrap();
        Unsigned::new(
            RuleSet::CURRENT,
            Starts(1),
            Place::First {
                key: key.public(),
                opens: Opens::Founding(RootKind::Principal),
            },
            &Content::FoundPrincipal(FoundPrincipal {
                nodes,
                recovery: Vec::new(),
                undo_window: Millis(0),
            }),
            Salt([seed; 32]),
        )
        .sign(&key)
        .header()
        .id()
    }

    fn object(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    fn fields(edit: &Edit) -> Vec<(String, Option<String>, Vec<EntryId>)> {
        let Edit::Fields(edits) = edit else {
            return Vec::new();
        };
        edits
            .edits()
            .iter()
            .map(|edit| {
                (
                    edit.field.to_string(),
                    edit.value
                        .as_ref()
                        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned()),
                    edit.seen.entries().to_vec(),
                )
            })
            .collect()
    }

    #[test]
    fn a_write_names_only_the_fields_that_changed_and_what_it_had_seen() {
        let ty = TypeName::new("pkg", "Note", 1);
        let id: Arc<str> = "n1".into();
        let (first, second, third) = (entry(1), entry(2), entry(3));
        let mut rows = Rows::default();

        let whole = object(&json!({"id": "n1", "title": "a", "body": "b"}));
        let edit = rows.set(&ty, &id, &whole).unwrap().unwrap();
        assert_eq!(fields(&edit).len(), 3);
        assert!(fields(&edit).iter().all(|(_, _, seen)| seen.is_empty()));
        rows.apply(&ty, &id, &edit, first);

        assert!(rows.set(&ty, &id, &whole).unwrap().is_none());

        let retitled = object(&json!({"id": "n1", "title": "c", "body": "b"}));
        let edit = rows.set(&ty, &id, &retitled).unwrap().unwrap();
        assert_eq!(
            fields(&edit),
            [("title".to_owned(), Some("\"c\"".to_owned()), vec![first])]
        );
        rows.apply(&ty, &id, &edit, second);

        let shorter = object(&json!({"id": "n1", "title": "c"}));
        let edit = rows.set(&ty, &id, &shorter).unwrap().unwrap();
        assert_eq!(fields(&edit), [("body".to_owned(), None, vec![first])]);
        rows.apply(&ty, &id, &edit, third);

        let live: Vec<_> = rows.live().map(Result::unwrap).collect();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].1, json!({"id": "n1", "title": "c"}));
    }

    #[test]
    fn a_removal_names_every_entry_of_the_row_and_a_later_write_names_the_removal() {
        let ty = TypeName::new("pkg", "Note", 1);
        let id: Arc<str> = "n1".into();
        let (first, second, removal) = (entry(1), entry(2), entry(3));
        let mut rows = Rows::default();
        let whole = object(&json!({"id": "n1", "title": "a"}));
        let edit = rows.set(&ty, &id, &whole).unwrap().unwrap();
        rows.apply(&ty, &id, &edit, first);
        let edit = rows
            .set(&ty, &id, &object(&json!({"id": "n1", "title": "b"})))
            .unwrap()
            .unwrap();
        rows.apply(&ty, &id, &edit, second);

        let edit = rows.remove(&ty, &id).unwrap();
        let mut both = vec![first, second];
        both.sort();
        assert_eq!(edit, Edit::Remove(Seen::new(both)));
        rows.apply(&ty, &id, &edit, removal);
        assert!(rows.remove(&ty, &id).is_none());
        assert_eq!(rows.live().count(), 0);

        let edit = rows.set(&ty, &id, &whole).unwrap().unwrap();
        assert!(
            fields(&edit)
                .iter()
                .all(|(_, _, seen)| seen == &vec![removal])
        );
    }
}
