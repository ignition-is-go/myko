//! Shapes as text: how a definition states one, and when two are equal.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    marker::PhantomData,
};

use serde::Serialize;
use serde_json::Value;

/// A type whose stored form is known.
///
/// Derive it for a type that derives serde. For one whose serde is written by
/// hand, use [`stored_as!`](crate::stored_as).
pub trait Stored {
    /// The form of a value of this type. A type with parts records them in
    /// `shapes` and answers with a reference.
    fn stored(shapes: &mut Shapes) -> String;
}

/// Finds the form of a field's type, or that it has none.
///
/// The derive uses a double reference to a concrete type. Autoderef takes the
/// fallback when the type has no [`Stored`].
pub struct Probe<T: ?Sized>(PhantomData<T>);

impl<T: ?Sized> Default for Probe<T> {
    fn default() -> Self {
        Self(PhantomData)
    }
}

pub trait Probed {
    fn probed(self, shapes: &mut Shapes) -> String;
}

impl<T: ?Sized> Probed for &Probe<T> {
    fn probed(self, _: &mut Shapes) -> String {
        Shapes::unknown(&format!(
            "the stored form of {} is not known. Derive `myko::Stored` for it if it derives serde, \
             or state the form with `#[stored_as(\"...\", sample = ...)]` on the field",
            std::any::type_name::<T>()
        ))
    }
}

impl<T: Stored + ?Sized> Probed for &&Probe<T> {
    fn probed(self, shapes: &mut Shapes) -> String {
        T::stored(shapes)
    }
}

/// Finds the stored text of a value, or that its type does not derive serde.
/// It works as [`Probed`] does.
pub trait ProbedValue<T: ?Sized> {
    fn value(self, of: &T) -> Option<Value>;
}

impl<T: ?Sized> ProbedValue<T> for &Probe<T> {
    fn value(self, _: &T) -> Option<Value> {
        None
    }
}

impl<T: Serialize + ?Sized> ProbedValue<T> for &&Probe<T> {
    fn value(self, of: &T) -> Option<Value> {
        serde_json::to_value(of).ok()
    }
}

/// How a form that is not known is written. The file never has one.
const UNKNOWN: &str = "unknown ";

/// Where `needle` starts in `text`, outside of quotes.
pub(super) fn outside(text: &str, needle: &str) -> Option<usize> {
    let mut is_quoted = false;
    let mut is_escaped = false;
    for (at, letter) in text.char_indices() {
        if is_escaped {
            is_escaped = false;
        } else if is_quoted && letter == '\\' {
            is_escaped = true;
        } else {
            if !is_quoted && text.get(at..).is_some_and(|rest| rest.starts_with(needle)) {
                return Some(at);
            }
            if letter == '"' {
                is_quoted = !is_quoted;
            }
        }
    }
    None
}

/// Whether a struct with this head takes what a row lacks from its default.
fn has_default(head: &str) -> bool {
    head.starts_with("or ") || outside(head, " or ").is_some()
}

/// Why nothing can compare the part that `line` describes.
pub(super) fn unknown_in(line: &str) -> Option<String> {
    let at = outside(line, "unknown \"")?;
    let text = line.get(at.saturating_add(UNKNOWN.len())..)?;
    serde_json::Deserializer::from_str(text)
        .into_iter::<String>()
        .next()?
        .ok()
}

/// `value` as one text, whatever the order of its fields.
fn canonical(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(name, _)| *name);
            let fields: Vec<_> = fields
                .into_iter()
                .map(|(name, value)| format!("{}:{}", Value::from(name.as_str()), canonical(value)))
                .collect();
            format!("{{{}}}", fields.join(","))
        }
        Value::Array(all) => {
            let all: Vec<_> = all.iter().map(canonical).collect();
            format!("[{}]", all.join(","))
        }
        plain => plain.to_string(),
    }
}

/// How often a value is made to see that it is always the same one. A set of
/// two entries comes in either order, so this many agree by chance once in
/// some ten thousand times.
const MADE: usize = 16;

/// Whether a shape writes `name` without quotes.
pub(super) fn is_plain(name: &str) -> bool {
    let is_bare = |letter: char| letter.is_alphanumeric() || letter == '_' || letter == '-';
    !name.is_empty() && name.chars().all(is_bare)
}

/// A field name or a tag as a shape writes it. A plain name stands bare.
fn named(name: &str) -> String {
    if is_plain(name) {
        name.to_owned()
    } else {
        serde_json::Value::from(name).to_string()
    }
}

/// The parts of one type: a line for each field or variant.
#[derive(Debug, Default, Clone)]
pub struct Body {
    head: String,
    lines: Vec<String>,
    is_ordered: bool,
}

impl Body {
    #[must_use]
    pub fn new(head: &str) -> Self {
        Self {
            head: head.to_owned(),
            ..Self::default()
        }
    }

    /// Parts that serde tries in order, so their order is part of the shape.
    #[must_use]
    pub const fn ordered(mut self) -> Self {
        self.is_ordered = true;
        self
    }

    pub fn line(&mut self, name: &str, form: &str, flags: &str) {
        let name = named(name);
        self.lines.push(if self.is_ordered {
            format!("{} {name}: {form}{flags}", self.lines.len())
        } else {
            format!("{name}: {form}{flags}")
        });
    }

    /// A field, with what decides whether a row has it and what it is without.
    pub fn field(&mut self, field: &Field<'_>) {
        let Field {
            name,
            form,
            default,
            left_out,
            flags,
        } = field;
        let is_optional = form.ends_with('?');
        // Without a value an optional field is null already.
        let default = default
            .as_deref()
            .filter(|default| !(is_optional && *default == "null"));
        let mut text = default.map_or_else(String::new, |default| format!(" or {default}"));
        if let Some(when) = left_out {
            let has_value = is_optional || default.is_some() || has_default(&self.head);
            if !has_value {
                let why = format!(
                    "it is left out of a row when {when} says so, and a row without it is not \
                     read. Give it a default"
                );
                self.line(name, &Shapes::unknown(&why), "");
                return;
            }
            let says_null = is_optional && when.rsplit("::").next() == Some("is_none");
            if !says_null {
                text = format!("{text}, left out when {when:?}");
            }
        }
        text.push_str(flags);
        self.line(name, form, &text);
    }

    /// The field in which serde writes the name of a struct.
    pub fn tag(&mut self, tag: &str, name: &str) {
        self.line(tag, &format!("the name {name:?}"), "");
    }

    /// Another name that `of` is read from.
    pub fn alias(&mut self, name: &str, of: &str) {
        self.line(name, &format!("alias of {}", named(of)), "");
    }

    /// Every part of another type, among the parts of this one.
    pub fn flatten(&mut self, form: &str) {
        self.lines.push(format!("..: {form}"));
    }

    /// This on one line, for the fields of a variant. No part of another type
    /// is among them, since the order of such parts would be that in which the
    /// types were found.
    #[must_use]
    pub fn inline(mut self) -> String {
        self.lines.sort();
        format!("{{{}}}", self.lines.join(", "))
    }
}

/// A field as its definition states it.
pub struct Field<'a> {
    pub name: &'a str,
    pub form: &'a str,
    /// The text of the value it takes when a row does not have it.
    pub default: Option<String>,
    /// What says that a row is written without it.
    pub left_out: Option<&'a str>,
    pub flags: &'a str,
}

/// What tells one type from another: where it is defined, with the version of
/// its crate, and its path. Two versions of a crate have types of one path.
type Key = (&'static str, String);

/// The types found while the form of a stored type is taken.
#[derive(Default)]
pub struct Shapes {
    by_key: HashMap<Key, usize>,
    found: Vec<(Key, &'static str, Body)>,
}

impl Shapes {
    /// Records the parts of a type once, and answers with a reference to it.
    /// `path` and the place of its definition tell types of one name apart.
    pub fn define(
        &mut self,
        path: &'static str,
        place: impl Into<String>,
        name: &'static str,
        parts: impl FnOnce(&mut Self) -> Body,
    ) -> String {
        let key = (path, place.into());
        if let Some(at) = self.by_key.get(&key) {
            return format!("@{at}");
        }
        let at = self.found.len();
        self.by_key.insert(key.clone(), at);
        // The place is taken before the parts are looked at, so a type that
        // holds itself ends here.
        self.found.push((key, name, Body::default()));
        let body = parts(self);
        if let Some((_, _, place)) = self.found.get_mut(at) {
            *place = body;
        }
        format!("@{at}")
    }

    /// The form of a struct of one field without a name, which is written as
    /// that field. An optional one is not null when a row does not have it, as
    /// the field alone would be.
    #[must_use]
    pub fn newtype(form: String) -> String {
        if form.ends_with('?') {
            format!("only<{form}>")
        } else {
            form
        }
    }

    /// The form that an author states in words, with the stored text of the
    /// values that show it.
    #[must_use]
    pub fn stated(form: &str, samples: &[String]) -> String {
        format!("custom {form:?} as {}", samples.join(", "))
    }

    /// The stored text of the value that `make` gives. `None` from it says
    /// that the type of the value does not derive serde.
    pub fn text(make: impl Fn() -> Option<Value>) -> String {
        let mut text: Option<String> = None;
        for _ in 0..MADE {
            let Some(next) = make().as_ref().map(canonical) else {
                return Self::unknown(
                    "a value it states has no stored text, as its type does not derive serde's \
                     Serialize. State it with `#[stored_default(\"...\")]`",
                );
            };
            if text.replace(next.clone()).is_some_and(|text| text != next) {
                return Self::unknown(
                    "a value it states is another one each time. Say what it is with \
                     `#[stored_default(\"...\")]`",
                );
            }
        }
        text.unwrap_or_default()
    }

    /// The form of something whose serde says nothing of it.
    #[must_use]
    pub fn unknown(what: &str) -> String {
        format!("{UNKNOWN}{}", Value::from(what))
    }

    /// The definitions under names a person can read, and the name of each
    /// reference.
    pub(super) fn named(self) -> (Defs, BTreeMap<String, String>) {
        let mut paths: BTreeMap<&str, usize> = BTreeMap::new();
        for (_, name, _) in &self.found {
            let count = paths.entry(name).or_default();
            *count = count.saturating_add(1);
        }
        let mut order: Vec<usize> = (0..self.found.len()).collect();
        order.sort_by_key(|at| self.found.get(*at).map(|(key, ..)| key));
        let mut taken = BTreeSet::new();
        let mut names = BTreeMap::new();
        for at in order {
            let Some(((path, _), name, _)) = self.found.get(at) else {
                continue;
            };
            let plain = if paths.get(name) == Some(&1) {
                (*name).to_owned()
            } else {
                path.replace(|letter: char| !is_of_name(letter), "_")
            };
            let mut unique = plain.clone();
            let mut next = 2_u32;
            while !taken.insert(unique.clone()) {
                unique = format!("{plain}_{next}");
                next = next.saturating_add(1);
            }
            names.insert(at.to_string(), unique);
        }
        let renamed = |text: &str| {
            pieces(text)
                .into_iter()
                .map(|piece| match piece {
                    Piece::Text(text) => text.to_owned(),
                    Piece::Type(at) => {
                        format!("@{}", names.get(at).map_or(at, String::as_str))
                    }
                })
                .collect::<String>()
        };
        let defs = self
            .found
            .iter()
            .enumerate()
            .filter_map(|(at, (_, _, body))| {
                let mut lines: Vec<_> = body.lines.iter().map(|line| renamed(line)).collect();
                // By the names, and not by the order in which the types were
                // found.
                if !body.is_ordered {
                    lines.sort();
                }
                let def = Def {
                    head: body.head.clone(),
                    lines,
                };
                Some((names.get(&at.to_string())?.clone(), def))
            })
            .collect();
        (defs, names)
    }
}

pub(super) const fn is_of_name(letter: char) -> bool {
    letter.is_ascii_alphanumeric() || matches!(letter, '_' | ':')
}

/// One type's parts, as the file states them.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Def {
    pub head: String,
    pub lines: Vec<String>,
}

pub(super) type Defs = BTreeMap<String, Def>;

#[derive(Debug, PartialEq, Eq)]
enum Piece<'a> {
    Text(&'a str),
    /// A type by its name.
    Type(&'a str),
}

/// `text` cut at each type it names. Nothing in quotes is a name.
fn pieces(text: &str) -> Vec<Piece<'_>> {
    let mut pieces = Vec::new();
    let mut from = 0;
    let mut letters = text.char_indices().peekable();
    let mut is_quoted = false;
    while let Some((at, letter)) = letters.next() {
        match letter {
            '\\' if is_quoted => drop(letters.next()),
            '"' => is_quoted = !is_quoted,
            '@' if !is_quoted => {
                let start = at.saturating_add(1);
                let mut end = start;
                while let Some((at, letter)) = letters.next_if(|(_, letter)| is_of_name(*letter)) {
                    end = at.saturating_add(letter.len_utf8());
                }
                pieces.extend(text.get(from..at).map(Piece::Text));
                pieces.extend(text.get(start..end).map(Piece::Type));
                from = end;
            }
            _ => {}
        }
    }
    pieces.extend(text.get(from..).map(Piece::Text));
    pieces
}

impl Def {
    /// The types it names.
    fn names(&self) -> impl Iterator<Item = &str> {
        self.lines
            .iter()
            .flat_map(|line| pieces(line))
            .filter_map(|piece| match piece {
                Piece::Type(name) => Some(name),
                Piece::Text(_) => None,
            })
    }

    /// The types of `all` that it reaches.
    pub(super) fn reached<'a>(&'a self, all: &'a Defs) -> BTreeSet<&'a str> {
        let mut found = BTreeSet::new();
        let mut left: Vec<&str> = self.names().collect();
        while let Some(name) = left.pop() {
            if found.insert(name) {
                left.extend(all.get(name).into_iter().flat_map(Self::names));
            }
        }
        found
    }

    /// The names a value of this type may have a field under. `None` when
    /// some are those of a type inside, which is not looked into.
    pub(super) fn fields(&self) -> Option<BTreeSet<String>> {
        self.lines.iter().map(|line| Self::name_of(line)).collect()
    }

    /// The name of the part that `line` describes. `None` when it is a whole
    /// type among the parts.
    pub(super) fn name_of(line: &str) -> Option<String> {
        if line.starts_with('"') {
            // A name in quotes can hold a colon.
            let mut names = serde_json::Deserializer::from_str(line).into_iter::<String>();
            return names.next()?.ok();
        }
        let (name, _) = line.split_once(':')?;
        (name != "..").then(|| name.to_owned())
    }
}

impl Def {
    /// The names a field is read from besides its own, each with that one.
    pub(super) fn aliases(&self) -> impl Iterator<Item = (&str, &str)> {
        self.lines
            .iter()
            .filter_map(|line| line.split_once(": alias of "))
    }

    /// The fields that a value must have to be read.
    pub(super) fn needed(&self) -> impl Iterator<Item = &str> {
        let all_default = has_default(&self.head);
        self.lines.iter().filter_map(move |line| {
            let (name, form) = line.split_once(": ")?;
            let plain = without_flags(form);
            let may_lack = all_default
                || name == ".."
                || plain.starts_with("alias of ")
                || plain.starts_with("the name ")
                || plain.ends_with('?')
                || outside(plain, " or ").is_some()
                || outside(plain, ", never read").is_some();
            (!may_lack).then_some(name)
        })
    }
}

/// The form of a field and its default, without what else a line says.
fn without_flags(form: &str) -> &str {
    [", left out when ", ", never written", ", written under "]
        .into_iter()
        .filter_map(|flag| outside(form, flag))
        .min()
        .and_then(|at| form.get(..at))
        .unwrap_or(form)
}

impl Def {
    /// Whether the field that `line` describes is read as null when a row does
    /// not have it.
    pub(super) fn is_null_when_absent(&self, line: &str) -> bool {
        let plain = without_flags(line);
        plain.ends_with('?') && outside(plain, " or ").is_none() && !has_default(&self.head)
    }
}

/// A type and the definitions its lines name.
#[derive(Clone, Copy)]
pub(super) struct Shape<'a> {
    pub def: &'a Def,
    pub types: &'a Defs,
}

/// Pairs of types that are taken to be the same while their parts are looked
/// at. Two types that hold themselves are equal when nothing that can be
/// reached from both differs, so a pair is looked at once.
type Paired = BTreeSet<(String, String)>;

impl Shape<'_> {
    /// Whether `one` of this describes the same as `two` of `other`.
    pub fn has_line_as(&self, one: &str, other: &Shape<'_>, two: &str) -> bool {
        self.is_line_same(one, other, two, &mut Paired::new())
    }

    /// Whether the whole types among the parts are the same in both.
    pub fn has_rest_as(&self, other: &Shape<'_>) -> bool {
        let rest = |def: &Def| Def {
            head: String::new(),
            lines: def
                .lines
                .iter()
                .filter(|line| line.starts_with("..: "))
                .cloned()
                .collect(),
        };
        self.is_def_same(&rest(self.def), other, &rest(other.def), &mut Paired::new())
    }

    /// Every form that `line` or a type it names has in the words of its
    /// author, each with the names of the parts that lead to it.
    pub fn words_in(&self, line: &str) -> BTreeSet<(String, String)> {
        let mut found = BTreeSet::new();
        self.find_words(line, "", &mut Vec::new(), &mut found);
        found
    }

    fn find_words<'n>(
        &'n self,
        line: &'n str,
        path: &str,
        within: &mut Vec<&'n str>,
        found: &mut BTreeSet<(String, String)>,
    ) {
        for piece in pieces(line) {
            match piece {
                Piece::Text(text) => {
                    for (place, (at, _)) in text.match_indices("custom \"").enumerate() {
                        let words = text.get(at.saturating_add("custom ".len())..);
                        let words = words.map(serde_json::Deserializer::from_str);
                        let words = words.and_then(|words| words.into_iter::<String>().next());
                        let words = words.and_then(Result::ok);
                        found.extend(words.map(|words| (format!("{path}#{place}"), words)));
                    }
                }
                // A type inside itself says nothing new.
                Piece::Type(name) if within.contains(&name) => {}
                Piece::Type(name) => {
                    within.push(name);
                    for line in self.types.get(name).into_iter().flat_map(|def| &def.lines) {
                        let part = Def::name_of(line).unwrap_or_default();
                        self.find_words(line, &format!("{path}/{part}"), within, found);
                    }
                    within.pop();
                }
            }
        }
    }

    /// Whether the two describe the same values. The names of the types
    /// inside play no part.
    pub fn is_same_as(&self, other: &Shape<'_>) -> bool {
        self.is_def_same(self.def, other, other.def, &mut Paired::new())
    }

    fn is_def_same(&self, one: &Def, other: &Shape<'_>, two: &Def, paired: &mut Paired) -> bool {
        if one.head != two.head || one.lines.len() != two.lines.len() {
            return false;
        }
        // Whole types among the parts have no name of their own, so they are
        // in the order of their types' names, which say nothing.
        let is_part = |line: &&String| line.starts_with("..: ");
        let (parts, lines): (Vec<_>, Vec<_>) = one.lines.iter().partition(is_part);
        let (mut left, others): (Vec<_>, Vec<_>) = two.lines.iter().partition(is_part);
        lines.len() == others.len()
            && lines
                .into_iter()
                .zip(others)
                .all(|(one, two)| self.is_line_same(one, other, two, paired))
            && parts.into_iter().all(|one| {
                let found = left.iter().position(|two| {
                    let mut tried = paired.clone();
                    let is_same = self.is_line_same(one, other, two, &mut tried);
                    if is_same {
                        *paired = tried;
                    }
                    is_same
                });
                found.map(|at| left.swap_remove(at)).is_some()
            })
    }

    fn is_line_same(&self, one: &str, other: &Shape<'_>, two: &str, paired: &mut Paired) -> bool {
        let (one, two) = (pieces(one), pieces(two));
        one.len() == two.len()
            && one.into_iter().zip(two).all(|pair| match pair {
                (Piece::Text(one), Piece::Text(two)) => one == two,
                (Piece::Type(one), Piece::Type(two)) => {
                    if !paired.insert((one.to_owned(), two.to_owned())) {
                        return true;
                    }
                    match (self.types.get(one), other.types.get(two)) {
                        (Some(one), Some(two)) => self.is_def_same(one, other, two, paired),
                        _ => false,
                    }
                }
                _ => false,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(head: &str, lines: &[&str]) -> Def {
        Def {
            head: head.to_owned(),
            lines: lines.iter().map(|line| (*line).to_owned()).collect(),
        }
    }

    fn types(all: &[(&str, Def)]) -> Defs {
        all.iter()
            .map(|(name, def)| ((*name).to_owned(), def.clone()))
            .collect()
    }

    #[test]
    fn a_type_that_holds_itself_is_compared_by_its_parts() {
        let one = types(&[
            ("Tree", def("", &["leaf: @Leaf", "under: list<@Tree>"])),
            ("Leaf", def("", &["n: i64"])),
        ]);
        let renamed = types(&[
            ("Node", def("", &["leaf: @End", "under: list<@Node>"])),
            ("End", def("", &["n: i64"])),
        ]);
        let deep = types(&[
            ("Tree", def("", &["leaf: @Leaf", "under: list<@Tree>"])),
            ("Leaf", def("", &["n: u64"])),
        ]);
        let of = |types| {
            let root = def("", &["tree: @Tree"]);
            (root, types)
        };
        let ((first, first_types), (last, last_types)) = (of(one), of(deep));
        let second = def("", &["tree: @Node"]);
        let shape = Shape {
            def: &first,
            types: &first_types,
        };
        assert!(shape.is_same_as(&shape));
        assert!(shape.is_same_as(&Shape {
            def: &second,
            types: &renamed
        }));
        assert!(!shape.is_same_as(&Shape {
            def: &last,
            types: &last_types
        }));
    }

    #[test]
    fn a_name_in_quotes_is_no_type() {
        assert_eq!(
            pieces(r#"a: custom "x \" @Not" list<@a::B>"#),
            [
                Piece::Text(r#"a: custom "x \" @Not" list<"#),
                Piece::Type("a::B"),
                Piece::Text(">"),
            ]
        );
    }

    #[test]
    fn a_field_may_be_missing_when_serde_says_so() {
        let lines = [
            "..: @Inner",
            "a: string?",
            "b: u32 or 0",
            "c: u32 or \"path::to\"",
            "d: u32 or 0, never written",
            "e: alias of f",
            "f: list<u32?>",
            "g: custom \"this or that\" as \"x\"",
            "h: string or \"a, never written\", left out when \"f\", written under another name",
            "i: only<u32?>",
            "j: the name \"S\"",
            "k: u32, never read",
            "l: u32, left out when \"this or that\"",
        ];
        let needed = ["f", "g", "i", "l"];
        assert_eq!(def("", &lines).needed().collect::<Vec<_>>(), needed);
        assert_eq!(def("no other fields", &lines).needed().count(), 4);
        assert_eq!(def("or {\"f\":1}", &lines).needed().count(), 0);
        let both = def("no other fields or {}", &lines);
        assert_eq!(both.needed().count(), 0);
    }

    #[test]
    fn what_is_not_known_is_never_a_text_that_somebody_states() {
        let line = format!("a: list<{}>", Shapes::unknown("why \"so\""));
        assert_eq!(unknown_in(&line).as_deref(), Some("why \"so\""));
        for stated in [
            r#"a: string or "unknown ""#,
            r#"a: custom "unknown \"x\"" as "y""#,
        ] {
            assert_eq!(unknown_in(stated), None, "{stated}");
        }
    }

    #[test]
    fn fields_are_the_names_on_the_wire() {
        let fields = def("", &["\"a: b\": i64", "id: string", "old: alias of new"]).fields();
        let expected = ["a: b", "id", "old"].map(str::to_owned);
        assert_eq!(fields, Some(expected.into_iter().collect()));
        assert_eq!(def("", &["..: any", "id: string"]).fields(), None);
    }
}
