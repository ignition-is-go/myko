//! Whether what the readers give is what the types take.
//!
//! The file says what an older row looks like. So rows of each older shape are
//! made from it here, given to the readers, and then read by the type as a
//! store does. A reader may refuse a value. One that gives a value the type
//! does not take would leave rows that nobody can read.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Map, Value, json};

use super::{
    Source,
    check::Code,
    file::{File, Recorded, moved},
    lineage::{Linked, unlike},
    shape::{Def, Defs},
};

/// How many values are made of one form. More say nothing new.
const MOST: usize = 64;

/// Reads the rows of one type. `None` when nothing does.
type Decode<'a> = &'a dyn Fn(&str, &Row) -> Option<Result<(), String>>;

/// Gives a value as the readers do. `None` when it is of a field that is gone.
type Read<'a> = &'a dyn Fn(&str, &Value) -> Result<Option<Vec<u8>>, String>;

type Row = Map<String, Value>;

/// Each older shape with rows that a reader gives a value for and the type
/// does not take. `others` are the files of the crates that types came from.
pub(super) fn misread(
    package: &str,
    file: &File,
    code: &Code,
    others: &BTreeMap<&str, File>,
    decode: Decode<'_>,
) -> Vec<String> {
    let linked = Linked::new(file.clone(), code, Vec::new());
    let mut wrong = Vec::new();
    for item in &code.items {
        let now = item.entity_type;
        let newest = file.newest();
        let Some(newest) = newest.get(now) else {
            continue;
        };
        // A type can ask more of a row than its shape says. Then no row that
        // is made here says anything of the readers.
        let Some(whole) = rows(newest)
            .into_iter()
            .find(|row| matches!(decode(now, row), Some(Ok(()))))
        else {
            continue;
        };
        let here = Source::here(package, now, now);
        for source in std::iter::once(here).chain(linked.sources(package)) {
            if source.now != now {
                continue;
            }
            let there = source
                .moved_from()
                .map_or(Some(file), |from| others.get(from));
            let until = source.until.unwrap_or(u32::MAX);
            for before in there
                .into_iter()
                .flat_map(|file| file.history(&source.name))
            {
                if before.major >= until {
                    continue;
                }
                let read = |field: &str, value: &Value| {
                    let text = value.to_string();
                    linked.bring(&source, before.major, field, text.as_bytes())
                };
                if let Some(why) = first_misfit(&before, &whole, now, &read, decode) {
                    wrong.push(format!(
                        "{}/{} at major {} does not come out as {now} takes it: {why}. Its reader \
                         gives a value of another type. Give one that {now} reads, or `None` for a \
                         value that has none",
                        source.package, source.name, before.major
                    ));
                }
            }
        }
    }
    wrong
}

/// What the type says of the first row of the shape `before` that comes out of
/// the readers and that it does not take.
fn first_misfit(
    before: &Recorded<'_>,
    whole: &Row,
    now: &str,
    read: Read<'_>,
    decode: Decode<'_>,
) -> Option<String> {
    // A field whose reader refuses a value takes one that it did not refuse,
    // so that the other fields of the row are looked at all the same.
    let mut taken: BTreeMap<String, Option<Value>> = BTreeMap::new();
    let mut read_rows = Vec::new();
    for row in rows(before) {
        let mut out = BTreeMap::new();
        for (field, value) in row {
            let value = match read(&field, &value) {
                Ok(Some(text)) => Ok(serde_json::from_slice(&text).ok()),
                Ok(None) => Ok(None),
                Err(_) => Err(()),
            };
            if let Ok(value) = &value {
                taken.entry(field.clone()).or_insert_with(|| value.clone());
            }
            out.insert(field, value);
        }
        read_rows.push(out);
    }
    read_rows.into_iter().find_map(|row| {
        let row: Row = row
            .into_iter()
            .filter_map(|(field, value)| {
                let value = value.unwrap_or_else(|()| {
                    let other = taken.get(&field).cloned();
                    other.unwrap_or_else(|| whole.get(&field).cloned())
                });
                Some((field, value?))
            })
            .collect();
        let why = decode(now, &row)?.err()?;
        Some(format!("{why}, in {}", Value::Object(row)))
    })
}

/// Why a type that takes the rows of another crate names one that is not
/// there. It is asked once, when the file does not say so yet.
pub(super) fn unnamed(code: &Code, file: &File, others: &BTreeMap<&str, File>) -> Vec<String> {
    let mut wrong = Vec::new();
    for item in &code.items {
        let known = file.moved_to(item.entity_type);
        for was in item.was {
            let Some(from) = &was.moved else {
                continue;
            };
            if known.contains_key(moved(was.name, from).as_str()) {
                continue;
            }
            let name = format!(
                "{} says it was {}/{}",
                item.entity_type, from.package, was.name
            );
            match others.get(from.package) {
                None => wrong.push(format!(
                    "{name}, and this test does not link {package}, so nothing shows that it is \
                     so. Until the file is written, make a version of {package} that has {} a \
                     dev-dependency, and name it after this crate in `myko::check_stored_types!`",
                    was.name,
                    package = from.package,
                )),
                Some(there) => {
                    wrong.extend(unlike(from, was.name, there).map(|why| format!("{name}: {why}")));
                }
            }
        }
    }
    wrong
}

/// Rows of a recorded shape: one of a first value for each field, and more in
/// which one field has another value.
pub(super) fn rows(of: &Recorded<'_>) -> Vec<Row> {
    let mut made = Made {
        types: of.types,
        within: BTreeSet::new(),
    };
    made.def(&of.entry.def)
        .into_iter()
        .filter_map(|value| match value {
            Value::Object(row) => Some(row),
            _ => None,
        })
        .collect()
}

/// Makes values of the forms that a file has.
struct Made<'a> {
    types: &'a Defs,
    /// The types that this is inside of. None is made within itself.
    within: BTreeSet<&'a str>,
}

/// A field or a variant as its line says.
struct Part<'a> {
    name: String,
    values: Vec<Value>,
    is_written: bool,
    is_read: bool,
    has_tag: bool,
    /// What the line has after it.
    rest: &'a str,
}

impl<'a> Made<'a> {
    fn def(&mut self, def: &'a Def) -> Vec<Value> {
        let head = def.head.as_str();
        let lines = def.lines.iter();
        if head == "tuple" {
            let mut parts: Vec<_> = lines.filter_map(|line| self.part(line)).collect();
            parts.sort_by_key(|part| part.name.parse::<u32>().unwrap_or(u32::MAX));
            return each(parts.into_iter().map(|part| part.values).collect())
                .map(Value::Array)
                .collect();
        }
        if head == "enum" || head.starts_with("enum ") {
            return self.variants(head, lines);
        }
        let mut names = Vec::new();
        let mut values = Vec::new();
        for line in lines {
            if let Some(form) = line.strip_prefix("..: ") {
                names.push(None);
                values.push(self.form(form).0);
                continue;
            }
            let Some(part) = self.part(line) else {
                return Vec::new();
            };
            if part.is_written {
                names.push(Some(part.name));
                values.push(part.values);
            }
        }
        each(values)
            .map(|values| {
                let mut row = Row::new();
                for (name, value) in names.iter().zip(values) {
                    match (name, value) {
                        (Some(name), value) => drop(row.insert(name.clone(), value)),
                        (None, Value::Object(inner)) => row.extend(inner),
                        (None, _) => {}
                    }
                }
                Value::Object(row)
            })
            .collect()
    }

    fn variants(&mut self, head: &str, lines: impl Iterator<Item = &'a String>) -> Vec<Value> {
        let quoted: Vec<&str> = head.split('"').skip(1).step_by(2).collect();
        let mut found = Vec::new();
        for line in lines {
            // Variants that are tried in order have their place before them.
            let line = match line.split_once(' ') {
                Some((at, line)) if at.parse::<u32>().is_ok() => line,
                _ => line,
            };
            let is_unit = line.contains(": nothing");
            let Some(part) = self
                .part(line)
                .filter(|part| part.is_written && part.is_read)
            else {
                continue;
            };
            let Part { name, values, .. } = part;
            let is_bare = !part.has_tag || head.ends_with("without a tag");
            found.extend(values.into_iter().filter_map(|value| {
                Some(match quoted.as_slice() {
                    _ if is_bare => value,
                    [] if is_unit => json!(name),
                    [] => json!({ name.clone(): value }),
                    [tag, _] if is_unit => json!({ *tag: name }),
                    [tag, content] => json!({ *tag: name, *content: value }),
                    [tag] => {
                        let mut row = Row::from_iter([((*tag).to_owned(), json!(name))]);
                        match value {
                            Value::Object(inner) => row.extend(inner),
                            Value::Null => {}
                            _ => return None,
                        }
                        Value::Object(row)
                    }
                    _ => return None,
                })
            }));
        }
        found.truncate(MOST);
        found
    }

    /// `name: form`, and what stands after the form.
    fn part(&mut self, line: &'a str) -> Option<Part<'a>> {
        let (name, rest) = if line.starts_with('"') {
            let (name, rest) = json_at(line)?;
            (name.as_str()?.to_owned(), rest.strip_prefix(": ")?)
        } else {
            let (name, rest) = line.split_once(": ")?;
            (name.to_owned(), rest)
        };
        // An alias has no value of its own.
        let alias = rest.strip_prefix("alias of ").map(|of| {
            let end = of.find([',', '}']).unwrap_or(of.len());
            (Vec::new(), of.get(end..).unwrap_or_default())
        });
        let is_written = alias.is_none();
        let (values, mut rest) = alias.unwrap_or_else(|| self.form(rest));
        let mut part = Part {
            name,
            values,
            is_written,
            is_read: true,
            has_tag: true,
            rest: "",
        };
        loop {
            if let Some(default) = rest.strip_prefix(" or ") {
                let text = default.strip_prefix("varying ").unwrap_or(default);
                rest = json_at(text)?.1;
            } else if let Some(when) = rest.strip_prefix(", left out when ") {
                rest = json_at(when)?.1;
            } else if let Some(next) = rest.strip_prefix(", never written") {
                part.is_written = false;
                rest = next;
            } else if let Some(next) = rest.strip_prefix(", written under another name") {
                // The line does not say which.
                part.is_written = false;
                rest = next;
            } else if let Some(next) = rest.strip_prefix(", never read") {
                part.is_read = false;
                rest = next;
            } else if let Some(next) = rest.strip_prefix(", takes any other") {
                rest = next;
            } else if let Some(next) = rest.strip_prefix(", without a tag") {
                part.has_tag = false;
                rest = next;
            } else {
                break;
            }
        }
        part.rest = rest;
        Some(part)
    }

    /// Values of the form that `text` starts with, and what stands after it.
    fn form(&mut self, text: &'a str) -> (Vec<Value>, &'a str) {
        let (mut values, mut rest) = self.whole(text);
        while let Some(next) = rest.strip_prefix('?') {
            values.push(Value::Null);
            rest = next;
        }
        (values, rest)
    }

    fn whole(&mut self, text: &'a str) -> (Vec<Value>, &'a str) {
        if let Some(form) = text.strip_prefix("custom ") {
            return stated(form);
        }
        if let Some(name) = text.strip_prefix("the name ") {
            return json_at(name).map_or((Vec::new(), ""), |(name, rest)| (vec![name], rest));
        }
        if let Some(rest) = text.strip_prefix("only<") {
            let (values, rest) = self.form(rest);
            return (values, rest.strip_prefix('>').unwrap_or(rest));
        }
        if let Some(rest) = text
            .strip_prefix("list<")
            .or_else(|| text.strip_prefix("set<"))
        {
            let (values, rest) = self.form(rest);
            let mut lists: Vec<_> = values.into_iter().map(|value| json!([value])).collect();
            lists.push(json!([]));
            return (lists, rest.strip_prefix('>').unwrap_or(rest));
        }
        if let Some(rest) = text.strip_prefix("map<") {
            let (keys, rest) = self.form(rest);
            let (values, rest) = self.form(rest.strip_prefix(", ").unwrap_or(rest));
            let keys: Vec<_> = keys.iter().filter_map(key).map(Value::String).collect();
            let mut maps: Vec<_> = each(vec![keys, values])
                .filter_map(|pair| {
                    let [Value::String(key), value] = <[Value; 2]>::try_from(pair).ok()? else {
                        return None;
                    };
                    Some(json!({ key: value }))
                })
                .collect();
            maps.push(json!({}));
            return (maps, rest.strip_prefix('>').unwrap_or(rest));
        }
        if let Some(rest) = text.strip_prefix('[') {
            let (values, rest) = self.form(rest);
            let count = rest
                .strip_prefix("; ")
                .and_then(|rest| rest.split_once(']'));
            let Some((Ok(count), rest)) = count.map(|(count, rest)| (count.parse(), rest)) else {
                return (Vec::new(), "");
            };
            let lists = values
                .into_iter()
                .map(|value| Value::Array(vec![value; count]));
            return (lists.collect(), rest);
        }
        if let Some(mut rest) = text.strip_prefix('(') {
            let mut parts = Vec::new();
            loop {
                let (values, next) = self.form(rest);
                parts.push(values);
                rest = next;
                match rest.strip_prefix(", ") {
                    Some(next) => rest = next,
                    None => break,
                }
            }
            let lists = each(parts).map(Value::Array).collect();
            return (lists, rest.strip_prefix(')').unwrap_or(rest));
        }
        if let Some(rest) = text.strip_prefix('{') {
            return self.inline(rest);
        }
        if let Some(rest) = text.strip_prefix('@') {
            let end = rest
                .find(|letter: char| !super::shape::is_of_name(letter))
                .unwrap_or(rest.len());
            let (name, rest) = rest.split_at(end);
            let types = self.types;
            let values = types
                .get(name)
                .filter(|_| self.within.insert(name))
                .map(|def| {
                    let values = self.def(def);
                    self.within.remove(name);
                    values
                });
            return (values.unwrap_or_default(), rest);
        }
        plain(text)
    }

    /// The fields of a variant, up to the brace that closes them.
    fn inline(&mut self, text: &'a str) -> (Vec<Value>, &'a str) {
        let mut names = Vec::new();
        let mut values = Vec::new();
        let mut rest = text;
        while !rest.starts_with('}') {
            let Some(part) = self.part(rest) else {
                return (Vec::new(), "");
            };
            rest = part.rest.strip_prefix(", ").unwrap_or(part.rest);
            if part.is_written {
                names.push(part.name);
                values.push(part.values);
            }
            if rest.is_empty() {
                return (Vec::new(), "");
            }
        }
        let is_tuple = !names.is_empty() && names.iter().all(|name| name.parse::<u32>().is_ok());
        let found = each(values)
            .map(|values| {
                if is_tuple {
                    Value::Array(values)
                } else {
                    Value::Object(names.iter().cloned().zip(values).collect())
                }
            })
            .collect();
        (found, rest.strip_prefix('}').unwrap_or(rest))
    }
}

/// One list of a first value of each, and more in which one has another.
fn each(all: Vec<Vec<Value>>) -> impl Iterator<Item = Vec<Value>> {
    let first: Option<Vec<Value>> = all.iter().map(|values| values.first().cloned()).collect();
    let mut found = Vec::new();
    if let Some(first) = first {
        for (at, values) in all.into_iter().enumerate() {
            for value in values.into_iter().skip(1) {
                let mut other = first.clone();
                if let Some(place) = other.get_mut(at) {
                    *place = value;
                }
                found.push(other);
            }
        }
        found.insert(0, first);
    }
    found.into_iter().take(MOST)
}

/// The JSON that `text` starts with, and what stands after it.
pub(super) fn json_at(text: &str) -> Option<(Value, &str)> {
    let mut read = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let value = read.next()?.ok()?;
    Some((value, text.get(read.byte_offset()..)?))
}

/// The samples of a form that is stated by hand.
fn stated(text: &str) -> (Vec<Value>, &str) {
    let Some((_, rest)) = json_at(text) else {
        return (Vec::new(), "");
    };
    let mut values = Vec::new();
    let mut rest = rest;
    let mut next = rest.strip_prefix(" as ");
    while let Some((value, after)) = next.and_then(json_at) {
        // The name of the next field can be in quotes too.
        if after.starts_with(':') {
            break;
        }
        values.push(value);
        rest = after;
        next = rest.strip_prefix(", ");
    }
    (values, rest)
}

/// `value` as the key of an object.
fn key(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        _ => None,
    }
}

/// Values of the forms that `kinds` names. The first is an ordinary one.
fn plain(text: &str) -> (Vec<Value>, &str) {
    let forms: [(&str, Vec<Value>); 32] = [
        ("date and time", vec![json!("2026-12-24T10:11:12.500")]),
        (
            "socket address",
            vec![json!("10.0.0.1:80"), json!("[::1]:80")],
        ),
        (
            "system time",
            vec![json!({ "secs_since_epoch": 1, "nanos_since_epoch": 5 })],
        ),
        ("duration", vec![json!({ "secs": 1, "nanos": 5 })]),
        (
            "instant with its offset",
            vec![json!("2026-12-24T10:11:12.500+02:00")],
        ),
        (
            "instant in local time",
            vec![json!("2026-12-24T10:11:12.500Z")],
        ),
        ("instant", vec![json!("2026-12-24T10:11:12.500Z")]),
        ("nothing", vec![Value::Null]),
        ("string", vec![json!("text"), json!("")]),
        ("date", vec![json!("2026-12-24")]),
        ("time", vec![json!("10:11:12.500")]),
        ("uuid", vec![json!("6d796b6f-2073-746f-7265-642074797065")]),
        ("ipv4", vec![json!("10.0.0.1")]),
        ("ipv6", vec![json!("::1")]),
        ("null", vec![Value::Null]),
        ("bool", vec![json!(true), json!(false)]),
        ("char", vec![json!("a")]),
        ("i128", vec![json!(1), json!(i64::MIN)]),
        ("u128", vec![json!(1), json!(u64::MAX)]),
        ("url", vec![json!("https://example.com/")]),
        (
            "any",
            vec![json!({ "a": 1 }), json!([1]), json!("text"), Value::Null],
        ),
        ("ip", vec![json!("10.0.0.1"), json!("::1")]),
        ("i16", vec![json!(1), json!(i16::MIN), json!(i16::MAX)]),
        ("i32", vec![json!(1), json!(i32::MIN), json!(i32::MAX)]),
        ("i64", vec![json!(1), json!(i64::MIN), json!(i64::MAX)]),
        ("i8", vec![json!(1), json!(i8::MIN), json!(i8::MAX)]),
        ("u16", vec![json!(1), json!(u16::MAX)]),
        ("u32", vec![json!(1), json!(u32::MAX)]),
        ("u64", vec![json!(1), json!(u64::MAX)]),
        ("u8", vec![json!(1), json!(u8::MAX)]),
        ("f32", vec![json!(0.5), json!(-2.0)]),
        ("f64", vec![json!(0.5), json!(-2.0)]),
    ];
    forms
        .into_iter()
        .find_map(|(form, values)| Some((values, text.strip_prefix(form)?)))
        .unwrap_or_default()
}

/// The first values of `form`, for the tests of the forms.
#[cfg(test)]
pub(super) fn values_of(form: &str, types: &Defs) -> Vec<Value> {
    let mut made = Made {
        types,
        within: BTreeSet::new(),
    };
    let (values, rest) = made.form(form);
    assert_eq!(rest, "", "{form}");
    values
}
