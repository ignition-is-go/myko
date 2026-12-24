//! Shapes as text: how a definition states one, and when two are equal.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    marker::PhantomData,
};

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
        Shapes::unknown(std::any::type_name::<T>())
    }
}

impl<T: Stored + ?Sized> Probed for &&Probe<T> {
    fn probed(self, shapes: &mut Shapes) -> String {
        T::stored(shapes)
    }
}

/// What a form that is not known starts with. No text in quotes can hold it,
/// because a quote in there is escaped.
pub(super) const UNKNOWN: &str = "unknown \"";

/// A field name or a tag as a shape writes it. A plain name stands bare.
fn named(name: &str) -> String {
    let plain = !name.is_empty()
        && name
            .chars()
            .all(|letter| letter.is_alphanumeric() || letter == '_' || letter == '-');
    if plain {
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

    /// Another name that `of` is read from.
    pub fn alias(&mut self, name: &str, of: &str) {
        self.line(name, &format!("alias of {}", named(of)), "");
    }

    /// Every part of another type, among the parts of this one.
    pub fn flatten(&mut self, form: &str) {
        self.lines.push(format!("..: {form}"));
    }

    fn sorted(mut self) -> Self {
        if !self.is_ordered {
            self.lines.sort();
        }
        self
    }

    /// This on one line, for the fields of a variant.
    #[must_use]
    pub fn inline(self) -> String {
        format!("{{{}}}", self.sorted().lines.join(", "))
    }
}

/// The types found while the form of a stored type is taken.
#[derive(Default)]
pub struct Shapes {
    by_path: HashMap<&'static str, usize>,
    found: Vec<(&'static str, &'static str, Body)>,
}

impl Shapes {
    /// Records the parts of a type once, and answers with a reference to it.
    /// `path` tells types with one name apart.
    pub fn define(
        &mut self,
        path: &'static str,
        name: &'static str,
        parts: impl FnOnce(&mut Self) -> Body,
    ) -> String {
        if let Some(at) = self.by_path.get(path) {
            return format!("@{at}");
        }
        let at = self.found.len();
        self.by_path.insert(path, at);
        // The place is taken before the parts are looked at, so a type that
        // holds itself ends here.
        self.found.push((path, name, Body::default()));
        let body = parts(self).sorted();
        if let Some((_, _, place)) = self.found.get_mut(at) {
            *place = body;
        }
        format!("@{at}")
    }

    /// The form of something whose serde says nothing of it.
    #[must_use]
    pub fn unknown(what: &str) -> String {
        format!("unknown {what:?}")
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
        order.sort_by_key(|at| self.found.get(*at).map(|(path, ..)| *path));
        let mut taken = BTreeSet::new();
        let mut names = BTreeMap::new();
        for at in order {
            let Some((path, name, _)) = self.found.get(at) else {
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
                let def = Def {
                    head: body.head.clone(),
                    lines: body.lines.iter().map(|line| renamed(line)).collect(),
                };
                Some((names.get(&at.to_string())?.clone(), def))
            })
            .collect();
        (defs, names)
    }
}

const fn is_of_name(letter: char) -> bool {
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
        self.lines
            .iter()
            .map(|line| {
                if line.starts_with('"') {
                    // A name in quotes can hold a colon.
                    let mut names = serde_json::Deserializer::from_str(line).into_iter::<String>();
                    return names.next()?.ok();
                }
                let (name, _) = line.split_once(':')?;
                (name != "..").then(|| name.to_owned())
            })
            .collect()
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
        let all_default = self.head.contains(" or ") || self.head.starts_with("or ");
        self.lines.iter().filter_map(move |line| {
            let (name, form) = line.split_once(": ")?;
            let form = form
                .strip_suffix(", written under another name")
                .unwrap_or(form);
            let form = form.strip_suffix(", never written").unwrap_or(form);
            let may_lack = all_default
                || name == ".."
                || form.starts_with("alias of ")
                || form.ends_with('?')
                || form.ends_with(" or default")
                || form.ends_with(", never read")
                || (form.contains(" or \"") && form.ends_with('"'));
            (!may_lack).then_some(name)
        })
    }
}

/// A type and the definitions its lines name.
#[derive(Clone, Copy)]
pub(super) struct Shape<'a> {
    pub def: &'a Def,
    pub types: &'a Defs,
}

impl Shape<'_> {
    /// Whether the two describe the same values. The names of the types
    /// inside play no part.
    pub fn is_same_as(&self, other: &Shape<'_>) -> bool {
        let mut left = vec![(self.def, other.def)];
        // Two types that hold themselves are equal when nothing that can be
        // reached from both differs. So a pair is looked at once.
        let mut seen = BTreeSet::new();
        while let Some((one, two)) = left.pop() {
            if one.head != two.head || one.lines.len() != two.lines.len() {
                return false;
            }
            for (one, two) in one.lines.iter().zip(&two.lines) {
                let (one, two) = (pieces(one), pieces(two));
                if one.len() != two.len() {
                    return false;
                }
                for pair in one.into_iter().zip(two) {
                    match pair {
                        (Piece::Text(one), Piece::Text(two)) if one == two => {}
                        (Piece::Type(one), Piece::Type(two)) => {
                            if !seen.insert((one.to_owned(), two.to_owned())) {
                                continue;
                            }
                            let (Some(one), Some(two)) =
                                (self.types.get(one), other.types.get(two))
                            else {
                                return false;
                            };
                            left.push((one, two));
                        }
                        _ => return false,
                    }
                }
            }
        }
        true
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
            "b: u32 or default",
            "c: u32 or \"path::to\"",
            "d: u32 or default, never written",
            "e: alias of f",
            "f: list<u32?>",
            "g: custom \"x\"",
        ];
        assert_eq!(def("", &lines).needed().collect::<Vec<_>>(), ["f", "g"]);
        assert_eq!(def("or default", &lines).needed().count(), 0);
    }

    #[test]
    fn fields_are_the_names_on_the_wire() {
        let fields = def("", &["\"a: b\": i64", "id: string", "old: alias of new"]).fields();
        let expected = ["a: b", "id", "old"].map(str::to_owned);
        assert_eq!(fields, Some(expected.into_iter().collect()));
        assert_eq!(def("", &["..: any", "id: string"]).fields(), None);
    }
}
