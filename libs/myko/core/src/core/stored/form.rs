//! The form that one type has at one major, and whether a row in one form is
//! read as another.
//!
//! Until a release has a major, two builds can give it two forms. A store
//! notes the form that its rows were written in, and asks here before a build
//! with another one reads them.
//!
//! # What is read exactly
//!
//! A row is read exactly when the type, having read it, writes every stored
//! value back as it was, and adds only fields that the form of the row does
//! not have.
//!
//! A field that both forms declare alike needs no look at its value. So what
//! is asked of each row is only the rest.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
};

use serde_json::{Map, Value};

use super::{
    file::{Entry, File, Recorded, Section, State},
    shape::{Def, Shape},
};
use crate::item::ItemRegistration;

/// One stored type at one major, with every type inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Form {
    name: String,
    section: Section,
}

impl Form {
    pub(super) fn of(name: &str, recorded: &Recorded<'_>) -> Self {
        let def = recorded.entry.def.clone();
        let reached = def.reached(recorded.types);
        let types = recorded
            .types
            .iter()
            .filter(|(name, _)| reached.contains(name.as_str()))
            .map(|(name, def)| (name.clone(), def.clone()))
            .collect();
        let entry = Entry {
            was: BTreeSet::new(),
            def,
        };
        Self {
            name: name.to_owned(),
            section: Section {
                state: State::Open,
                stored: BTreeMap::from([(name.to_owned(), entry)]),
                gone: BTreeSet::new(),
                types,
            },
        }
    }

    /// Reads what [`fmt::Display`] writes.
    ///
    /// # Errors
    ///
    /// Says why the text is no form.
    pub fn parse(text: &str) -> Result<Self, String> {
        let file = File::parse(&format!("major 1\n\nat 1\nnot released\n{text}"))?;
        let mut sections = file.sections.into_values();
        let section = sections.next().ok_or("it is empty")?;
        let mut names = section.stored.keys();
        match (names.next(), names.next()) {
            (Some(name), None) => Ok(Self {
                name: name.clone(),
                section,
            }),
            _ => Err("it is not of one type".to_owned()),
        }
    }

    fn shape(&self) -> Option<Shape<'_>> {
        Some(Shape {
            def: &self.section.stored.get(&self.name)?.def,
            types: &self.section.types,
        })
    }

    /// The first field of `row` with a value that a type of this form does not
    /// read. It is asked of a row whose own form nobody states, as of one that
    /// another node wrote. `again` is what the type writes once it has read
    /// the row. Without it, only the fields of the type itself are looked at,
    /// and none when others are among them.
    #[must_use]
    pub fn unread(&self, row: &Row, again: Option<&Row>) -> Option<String> {
        let parts = Parts::of(self.shape()?);
        if !parts.has_rest {
            let is_unknown = |name: &&String| !parts.fields.contains_key(name.as_str());
            let mut names = row.iter().filter(|(_, value)| !value.is_null());
            if let Some((name, _)) = names.find(|(name, _)| is_unknown(name)) {
                return Some(name.clone());
            }
        }
        // A part that the form has was left out for what it holds, or is under
        // its other name.
        let inside = self.section.types.values().flat_map(|def| &def.lines);
        let known: BTreeSet<_> = inside.filter_map(|line| Def::name_of(line)).collect();
        row.iter().find_map(|(name, value)| match again?.get(name) {
            Some(again) => dropped(value, again, &known).map(|inner| format!("{name}.{inner}")),
            None => {
                let is_known = parts.fields.contains_key(name) || known.contains(name);
                (!is_known && !value.is_null()).then(|| name.clone())
            }
        })
    }

    /// Whether both describe the same rows.
    #[must_use]
    pub fn is_same_as(&self, other: &Self) -> bool {
        self.shape()
            .zip(other.shape())
            .is_some_and(|(one, two)| one.is_same_as(&two))
    }
}

impl fmt::Display for Form {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.section.fmt(formatter)
    }
}

type Row = Map<String, Value>;

/// The parts of a type by the names that a row has them under.
struct Parts<'a> {
    shape: Shape<'a>,
    fields: BTreeMap<String, &'a str>,
    /// Another name that a field is read from, with that field.
    aliases: BTreeMap<&'a str, &'a str>,
    /// Whether the fields of a type inside are among those of this one.
    has_rest: bool,
}

impl<'a> Parts<'a> {
    fn of(shape: Shape<'a>) -> Self {
        let mut fields = BTreeMap::new();
        let mut has_rest = false;
        for line in &shape.def.lines {
            match Def::name_of(line) {
                Some(name) => drop(fields.insert(name, line.as_str())),
                None => has_rest = true,
            }
        }
        Self {
            aliases: shape.def.aliases().collect(),
            shape,
            fields,
            has_rest,
        }
    }

    /// The field that is read from `name`.
    fn target<'n>(&self, name: &'n str) -> &'n str
    where
        'a: 'n,
    {
        self.aliases.get(name).copied().unwrap_or(name)
    }

    /// Each field that `row` does not have, under any name.
    fn absent<'s>(&'s self, row: &'s Row) -> impl Iterator<Item = &'s str> {
        let names = self.fields.keys().map(String::as_str);
        names.filter(|name| {
            !self.aliases.contains_key(name)
                && !row.contains_key(*name)
                && !self
                    .aliases
                    .iter()
                    .any(|(alias, of)| of == name && row.contains_key(*alias))
        })
    }
}

/// What tells the form that rows were written in from the one of this build.
pub struct Between<'a> {
    then: Parts<'a>,
    now: Parts<'a>,
    /// The fields that both declare alike.
    alike: BTreeSet<String>,
    /// The fields whose form was stated by hand in other words. Their values
    /// can look the same and mean something else.
    restated: BTreeSet<String>,
    /// Whether a type gives the same to all that a row lacks, and does the
    /// same with what it does not know.
    is_head_alike: bool,
    /// Whether the types inside whose fields are among these are alike.
    is_rest_alike: bool,
}

impl<'a> Between<'a> {
    /// `None` when both describe the same rows.
    #[must_use]
    pub fn new(then: &'a Form, now: &'a Form) -> Option<Self> {
        if then.is_same_as(now) {
            return None;
        }
        let (then, now) = (Parts::of(then.shape()?), Parts::of(now.shape()?));
        let mut alike = BTreeSet::new();
        let mut restated = BTreeSet::new();
        for (name, one) in &then.fields {
            let two = now.fields.get(name);
            if two.is_some_and(|two| then.shape.has_line_as(one, &now.shape, two)) {
                alike.insert(name.clone());
                continue;
            }
            // Its words are at the field that it is read as now.
            let two = now.fields.get(now.target(name));
            if two.is_some_and(|two| then.shape.words_in(one) != now.shape.words_in(two)) {
                restated.insert(name.clone());
            }
        }
        Some(Self {
            is_head_alike: then.shape.def.head == now.shape.def.head,
            is_rest_alike: then.shape.has_rest_as(&now.shape),
            alike,
            restated,
            then,
            now,
        })
    }

    /// Whether each field that `row` lacks means the same in both. One that the
    /// type does not have any more means nothing: no value of it is stored.
    fn lacks_alike(&self, row: &Row) -> bool {
        (self.is_rest_alike || !self.then.has_rest)
            && self.then.absent(row).all(|name| {
                !self.now.fields.contains_key(self.now.target(name))
                    || self.is_head_alike && self.alike.contains(name)
            })
    }

    /// Whether the value of `row` under `name` is read without a look at it.
    fn is_alike(&self, name: &str) -> bool {
        let is_known = |parts: &Parts<'_>| parts.fields.contains_key(name);
        if is_known(&self.then) || is_known(&self.now) {
            self.alike.contains(name) && self.alike.contains(self.then.target(name))
        } else if self.then.has_rest || self.now.has_rest {
            self.is_rest_alike
        } else {
            // Neither has it, so both do the same with it.
            self.is_head_alike
        }
    }

    /// Whether `value` says that a field which the type does not have any more
    /// was empty, so nothing is lost with it.
    fn is_nothing(&self, name: &str, value: &Value) -> bool {
        value.is_null() && !self.now.has_rest && !self.now.fields.contains_key(name)
    }

    /// Whether `row` is in both forms, as far as they alone say. It is asked
    /// where the program does not have the type as it is `now`, such as for a
    /// major before its own.
    #[must_use]
    pub fn is_in_both(&self, row: &Row) -> bool {
        let needed: BTreeSet<_> = self.now.shape.def.needed().collect();
        self.is_head_alike
            && row
                .iter()
                .all(|(name, value)| self.is_alike(name) || self.is_nothing(name, value))
            && self.lacks_alike(row)
            && self
                .now
                .absent(row)
                .all(|name| self.alike.contains(name) || !needed.contains(name))
    }

    /// Whether the type reads `row` exactly. `again` is what it writes once it
    /// has read it.
    #[must_use]
    pub fn is_read_exactly(&self, row: &Row, again: &Row) -> bool {
        self.lacks_alike(row)
            && row.iter().all(|(name, value)| {
                self.is_alike(name)
                    || self.is_nothing(name, value)
                    || !self.restated.contains(name)
                        && again
                            .get(self.now.target(name))
                            .is_some_and(|again| is_same_value(value, again))
            })
            // Fields of a type inside have no names here.
            && (!self.then.has_rest || again.keys().all(|name| row.contains_key(name)))
    }
}

/// Each part that the two declare otherwise, as it was and as it is now.
impl fmt::Display for Between<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (then, now) = (self.then.shape, self.now.shape);
        let names = then
            .types
            .keys()
            .filter(|name| now.types.contains_key(*name));
        let inside = names.filter_map(|name| {
            let (one, two) = (then.types.get(name)?, now.types.get(name)?);
            Some((format!("{name}."), one, two))
        });
        let mut told = Vec::new();
        for (within, one, two) in std::iter::once((String::new(), then.def, now.def)).chain(inside)
        {
            let of = |def: &Def| {
                std::iter::once(def.head.clone())
                    .filter(|head| !head.is_empty())
                    .chain(def.lines.iter().cloned())
                    .collect::<BTreeSet<_>>()
            };
            let (one, two) = (of(one), of(two));
            let only = |one: &BTreeSet<String>, two: &BTreeSet<String>| {
                let lines: Vec<_> = one
                    .difference(two)
                    .map(|line| format!("`{within}{line}`"))
                    .collect();
                if lines.is_empty() {
                    "nothing".to_owned()
                } else {
                    lines.join(", ")
                }
            };
            if one != two {
                told.push(format!(
                    "stored with {}, read with {}",
                    only(&one, &two),
                    only(&two, &one)
                ));
            }
        }
        if told.is_empty() {
            // Types inside that have other names and other parts.
            let whole = |shape: Shape<'_>| shape.def.lines.join(", ");
            told.push(format!("stored as {}, read as {}", whole(then), whole(now)));
        }
        formatter.write_str(&told.join("; "))
    }
}

/// Whether two values are equal, whatever the order of a list: a set comes
/// back in any.
fn is_same_value(one: &Value, two: &Value) -> bool {
    match (one, two) {
        (Value::Array(one), Value::Array(two)) => {
            let mut left: Vec<_> = two.iter().collect();
            one.len() == two.len()
                && one.iter().all(|one| {
                    let found = left.iter().position(|two| is_same_value(one, two));
                    found.map(|at| left.remove(at)).is_some()
                })
        }
        (Value::Object(one), Value::Object(two)) => {
            one.len() == two.len()
                && one
                    .iter()
                    .all(|(name, one)| two.get(name).is_some_and(|two| is_same_value(one, two)))
        }
        _ => one == two,
    }
}

/// The first part with a value in `stored` that `again` does not have, at any
/// depth, and that is not among the `known`.
fn dropped(stored: &Value, again: &Value, known: &BTreeSet<String>) -> Option<String> {
    match (stored, again) {
        (Value::Object(stored), Value::Object(again)) => {
            stored
                .iter()
                .find_map(|(name, value)| match again.get(name) {
                    Some(again) => {
                        dropped(value, again, known).map(|inner| format!("{name}.{inner}"))
                    }
                    None => (!value.is_null() && !known.contains(name)).then(|| name.clone()),
                })
        }
        (Value::Array(stored), Value::Array(again)) => {
            stored.iter().enumerate().find_map(|(at, one)| {
                let is_whole = |again: &Value| dropped(one, again, known).is_none();
                // A set comes back in any order.
                let is_there = again.get(at).is_some_and(is_whole) || again.iter().any(is_whole);
                (!is_there).then(|| at.to_string())
            })
        }
        _ => None,
    }
}

/// What a type of this program writes once it has read a row.
#[derive(Clone, Copy)]
pub struct Again(&'static ItemRegistration);

impl Again {
    /// `None` when `package` defines no type `name` here.
    #[must_use]
    pub fn of(package: &str, name: &str) -> Option<Self> {
        let package = package.replace('-', "_");
        let mut all = inventory::iter::<ItemRegistration>.into_iter();
        all.find(|one| {
            one.entity_type == name && one.crate_name.split("::").next() == Some(&*package)
        })
        .map(Self)
    }

    /// The row, read and written again.
    ///
    /// # Errors
    ///
    /// Returns why the type does not read it.
    pub fn row(self, row: &Row) -> Result<Row, String> {
        let item = (self.0.parse)(Value::Object(row.clone())).map_err(|error| error.to_string())?;
        let text = (self.0.serialize_json)(item.as_ref()).map_err(|error| error.to_string())?;
        serde_json::from_str(text.get()).map_err(|error| error.to_string())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use serde_json::json;

    use super::*;

    fn form(lines: &[&str]) -> Form {
        let mut text = "stored Note\n".to_owned();
        for line in lines {
            let inside = line.starts_with("type ");
            text.push_str(if inside { "" } else { "  " });
            text.push_str(line);
            text.push('\n');
        }
        Form::parse(&text).unwrap()
    }

    fn row(value: Value) -> Row {
        let Value::Object(row) = value else {
            return Row::new();
        };
        row
    }

    /// Whether a type of the form `now` that writes `again` read `stored`, a
    /// row of the form `then`, exactly.
    fn is_exact(then: &[&str], now: &[&str], stored: Value, again: Value) -> bool {
        let (then, now) = (form(then), form(now));
        let between = Between::new(&then, &now).unwrap();
        between.is_read_exactly(&row(stored), &row(again))
    }

    #[test]
    fn a_form_reads_as_it_was_written() {
        for lines in [
            &["id: string"][..],
            &["id: string", "place: Place?", "type Place", "  x: i64"],
        ] {
            let one = form(lines);
            assert_eq!(Form::parse(&one.to_string()), Ok(one.clone()));
            assert!(Between::new(&one, &one).is_none());
        }
        assert!(Form::parse("").is_err());
        assert!(Form::parse("stored A\n  id: string\nstored B\n  id: string\n").is_err());
    }

    #[test]
    fn a_row_is_exact_when_nothing_that_is_stored_is_lost_or_changed() {
        let red = ["id: string", "red: string?"];
        let blue = ["id: string", "blue: string?"];
        // A field that is gone had a value, or had none.
        assert!(!is_exact(
            &red,
            &blue,
            json!({ "id": "a", "red": "r" }),
            json!({ "id": "a", "blue": null })
        ));
        assert!(is_exact(
            &red,
            &blue,
            json!({ "id": "a", "red": null }),
            json!({ "id": "a", "blue": null })
        ));
        assert!(is_exact(
            &red,
            &blue,
            json!({ "id": "a" }),
            json!({ "id": "a", "blue": null })
        ));
        // A value that comes back, and one that comes back as another.
        let (whole, text) = (["n: i64"], ["n: string"]);
        assert!(!is_exact(
            &whole,
            &text,
            json!({ "n": 1 }),
            json!({ "n": "1" })
        ));
        assert!(is_exact(
            &whole,
            &["n: i64?"],
            json!({ "n": 1 }),
            json!({ "n": 1 })
        ));
        // A set comes back in another order.
        let (list, set) = (["l: [string]"], ["l: [string]?"]);
        assert!(is_exact(
            &list,
            &set,
            json!({ "l": ["a", "b"] }),
            json!({ "l": ["b", "a"] })
        ));
        assert!(!is_exact(
            &list,
            &set,
            json!({ "l": ["a", "a"] }),
            json!({ "l": ["a", "b"] })
        ));
    }

    /// The text of the value is the same, and means something else.
    #[test]
    fn words_that_changed_are_never_exact() {
        let then = ["wait: custom \"seconds\" as 3"];
        let now = ["wait: custom \"minutes\" as 3"];
        assert!(!is_exact(
            &then,
            &now,
            json!({ "wait": 3 }),
            json!({ "wait": 3 })
        ));
    }

    /// What a row lacks is read from a default, and that is of the form too.
    #[test]
    fn a_default_that_changed_counts_for_a_row_that_lacks_the_field() {
        let (then, now) = (["id: string", "n: i64 or 0"], ["id: string", "n: i64 or 5"]);
        assert!(!is_exact(
            &then,
            &now,
            json!({ "id": "a" }),
            json!({ "id": "a", "n": 5 })
        ));
        assert!(is_exact(
            &then,
            &now,
            json!({ "id": "a", "n": 3 }),
            json!({ "id": "a", "n": 3 })
        ));
    }

    #[test]
    fn a_name_that_is_read_under_another_is_exact() {
        let (then, now) = (["text: string"], ["body: string", "text: alias of body"]);
        assert!(is_exact(
            &then,
            &now,
            json!({ "text": "t" }),
            json!({ "body": "t" })
        ));
        assert!(!is_exact(
            &then,
            &now,
            json!({ "text": "t" }),
            json!({ "body": "" })
        ));
    }

    /// An older major has no program that reads it, so the forms decide.
    #[test]
    fn without_a_reader_only_what_both_declare_is_exact() {
        let (then, now) = (
            form(&["id: string", "red: string?"]),
            form(&["id: string", "n: i64"]),
        );
        let between = Between::new(&then, &now).unwrap();
        assert!(
            !between.is_in_both(&row(json!({ "id": "a" }))),
            "n is needed"
        );
        let now = form(&["id: string", "blue: string?"]);
        let between = Between::new(&then, &now).unwrap();
        assert!(between.is_in_both(&row(json!({ "id": "a", "red": null }))));
        assert!(!between.is_in_both(&row(json!({ "id": "a", "red": "r" }))));
        assert_eq!(
            between.to_string(),
            "stored with `red: string?`, read with `blue: string?`"
        );
    }

    #[test]
    fn a_value_that_no_form_explains_is_named() {
        let place = ["id: string", "place: Place?", "type Place", "  x: i64"];
        let now = form(&place);
        let unread =
            |stored: Value, again: Option<Value>| now.unread(&row(stored), again.map(row).as_ref());
        let known = json!({ "id": "a", "place": { "x": 1 } });
        assert_eq!(unread(known.clone(), Some(known.clone())), None);
        assert_eq!(
            unread(
                json!({ "id": "a", "red": null }),
                Some(json!({ "id": "a", "place": null }))
            ),
            None
        );
        for again in [None, Some(known.clone())] {
            let found = unread(json!({ "id": "a", "red": "r" }), again);
            assert_eq!(found.as_deref(), Some("red"));
        }
        let more = json!({ "id": "a", "place": { "x": 1, "y": 2 } });
        assert_eq!(unread(more, Some(known)).as_deref(), Some("place.y"));
    }
}
