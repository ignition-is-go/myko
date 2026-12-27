//! Whether a value that was written again is the one that is stored.
//!
//! This is the one place that decides it. Both values are what a store has:
//! the stored one, and what the store would write once a type has read it.
//! They are the same when both are the same JSON. A number is the same when it
//! is written the same, so `7` and `7.0` differ.
//!
//! A form says more than the JSON in two cases. The order of a set says
//! nothing, and a field can be under another of its names. Whatever the form
//! does not settle is a difference.

use serde_json::{Map, Value};

use super::{
    fit::json_at,
    shape::{Def, Defs, is_of_name, is_plain, outside},
};

type Row = Map<String, Value>;

/// Compares values whose form is described with `types`.
#[derive(Clone, Copy)]
pub(super) struct Same<'a> {
    pub types: &'a Defs,
    /// Whether the form is the one that the stored value was written in. When
    /// nobody states that one, a part that only the written value has is new,
    /// and a part that says nothing can be left out.
    pub is_stated: bool,
    /// Whether the order of a set says nothing.
    pub is_set_free: bool,
}

/// What a form says of one part of a value.
#[derive(Default)]
struct Part<'a> {
    /// `None` when the form does not say.
    form: Option<&'a str>,
    /// The name that it is written under.
    name: Option<String>,
    /// The head of the type it is of.
    head: &'a str,
}

impl<'a> Part<'a> {
    /// Whether a type that writes nothing for `value` reads it from nothing.
    fn may_lack(&self, value: &Value) -> bool {
        let form = self.form.unwrap_or_default();
        if value.is_null() || outside(form, ", written under another name").is_some() {
            return true;
        }
        let after = |text: &'a str| {
            let at = outside(text, " or ")?;
            text.get(at..)?.strip_prefix(" or ")
        };
        let own = after(form).map(|default| {
            // One that is stated in words can be any.
            default.starts_with("varying ")
                || json_at(default).is_some_and(|(default, _)| default == *value)
        });
        own.unwrap_or_else(|| {
            let of_all = self.head.strip_prefix("or ").or_else(|| after(self.head));
            let of_all = of_all.and_then(json_at);
            let default = of_all.and_then(|(all, _)| all.get(self.name.as_ref()?).cloned());
            default.as_ref() == Some(value)
        })
    }

    fn of(form: &'a str) -> Self {
        Self {
            form: Some(form),
            ..Self::default()
        }
    }
}

/// The parts of a type, whether a file has them in lines or in one.
struct Lines<'a> {
    head: &'a str,
    lines: Vec<&'a str>,
}

impl<'a> Same<'a> {
    /// The first part of `stored` that `written` does not have as it was: its
    /// path, which is empty for the value itself. `form` is that of `stored`.
    pub fn differs(self, form: Option<&'a str>, stored: &Value, written: &Value) -> Option<String> {
        match (stored, written) {
            (Value::Object(one), Value::Object(two)) => {
                let part = |name: &str| self.named(form?, one, name);
                self.objects(one, two, part)
            }
            (Value::Array(one), Value::Array(two)) => {
                if one.len() != two.len() {
                    return Some(String::new());
                }
                let mut pairs = one.iter().zip(two).enumerate();
                let first = pairs.find_map(|(at, (one, two))| {
                    let form = form.and_then(|form| self.placed(form, at));
                    let inner = self.differs(form, one, two)?;
                    Some(join(&at.to_string(), &inner))
                })?;
                let is_set = self.is_set_free && form.is_some_and(is_set);
                (!is_set || !self.has_each(form, one, two)).then_some(first)
            }
            // `-0.0` equals `0.0` as a number, and is another value.
            (Value::Number(one), Value::Number(two)) => {
                (one.to_string() != two.to_string()).then(String::new)
            }
            _ => (stored != written).then(String::new),
        }
    }

    /// As [`Self::differs`], for a whole row of the type `def`.
    pub fn rows(self, def: &'a Def, stored: &Row, written: &Row) -> Option<String> {
        let lines = Lines::from(def);
        self.objects(stored, written, |name| self.field(&lines, stored, name))
    }

    /// The form of the field `name` of `row`, a row of the type `def`.
    pub fn form_in(self, def: &'a Def, row: &Row, name: &str) -> Option<&'a str> {
        self.field(&Lines::from(def), row, name)?.form
    }

    fn objects(
        self,
        stored: &Row,
        written: &Row,
        part: impl Fn(&str) -> Option<Part<'a>>,
    ) -> Option<String> {
        for (name, value) in stored {
            let part = part(name).unwrap_or_default();
            let again = written
                .get(name)
                .or_else(|| written.get(part.name.as_ref()?));
            let Some(again) = again else {
                if !self.is_stated && part.may_lack(value) {
                    continue;
                }
                return Some(name.clone());
            };
            if let Some(inner) = self.differs(part.form, value, again) {
                return Some(join(name, &inner));
            }
        }
        (self.is_stated && stored.len() != written.len()).then(String::new)
    }

    /// Whether each of `one` is in `two`, in any order.
    fn has_each(self, form: Option<&'a str>, one: &[Value], two: &[Value]) -> bool {
        let form = form.and_then(|form| self.placed(form, 0));
        let mut left: Vec<_> = two.iter().collect();
        one.iter().all(|one| {
            let mut left_over = left.iter();
            let found = left_over.position(|two| self.differs(form, one, two).is_none());
            found.map(|at| left.swap_remove(at)).is_some()
        })
    }

    /// The parts of the type that `form` starts with. `None` for a form
    /// without parts of its own.
    fn lines(self, form: &'a str) -> Option<Lines<'a>> {
        let form = bare(form);
        if let Some(rest) = form.strip_prefix('@') {
            let end = rest.find(|letter| !is_of_name(letter));
            let name = rest.get(..end.unwrap_or(rest.len()))?;
            return self.types.get(name).map(Lines::from);
        }
        let inside = enclosed(form.strip_prefix('{')?)?;
        // What the form of a field ends with can have commas too.
        let mut starts: Vec<usize> = split(inside)
            .into_iter()
            .filter(|(_, piece)| named(piece).is_some())
            .map(|(at, _)| at)
            .collect();
        starts.push(inside.len().saturating_add(SEPARATOR));
        let lines = starts.windows(2).filter_map(|pair| {
            let [from, next] = pair else { return None };
            inside.get(*from..next.checked_sub(SEPARATOR)?)
        });
        Some(Lines {
            head: "",
            lines: lines.collect(),
        })
    }

    /// What `form` says of the part `name` of `whole`, which has that form.
    fn named(self, form: &'a str, whole: &Row, name: &str) -> Option<Part<'a>> {
        if let Some(inside) = bare(form).strip_prefix("map<").and_then(enclosed) {
            return split(inside).get(1).map(|(_, value)| Part::of(value));
        }
        let lines = self.lines(form)?;
        if lines.head == "enum" {
            return lines.part(name);
        }
        if let Some(tags) = lines.head.strip_prefix("enum tagged ") {
            return self.of_variant(&lines, tags, whole, name);
        }
        if lines.head.starts_with("enum") {
            return None;
        }
        self.field(&lines, whole, name)
    }

    /// The field `name`, also when it is one of a type inside whose fields are
    /// among these.
    fn field(self, lines: &Lines<'a>, whole: &Row, name: &str) -> Option<Part<'a>> {
        lines.part(name).or_else(|| {
            let all = lines.lines.iter();
            let mut inside = all.filter_map(|line| line.strip_prefix("..: "));
            inside.find_map(|form| self.named(form, whole, name))
        })
    }

    /// A field of an enum that writes the name of its variant in one.
    fn of_variant(
        self,
        lines: &Lines<'a>,
        tags: &str,
        whole: &Row,
        name: &str,
    ) -> Option<Part<'a>> {
        let (tag, rest) = json_at(tags)?;
        let tag = tag.as_str()?;
        if name == tag {
            return Some(Part::of("string"));
        }
        let variant = lines.part(whole.get(tag)?.as_str()?)?;
        match rest.strip_prefix(" beside ").and_then(json_at) {
            Some((content, _)) => (content.as_str()? == name).then_some(variant),
            None => self.named(variant.form?, whole, name),
        }
    }

    /// The form of the value at one place of a list.
    fn placed(self, form: &'a str, at: usize) -> Option<&'a str> {
        let form = bare(form);
        let list = ["list<", "set<", "["];
        if let Some(inside) = list.iter().find_map(|open| form.strip_prefix(open)) {
            return Some(inside);
        }
        if let Some(inside) = form.strip_prefix('(').and_then(enclosed) {
            return split(inside).get(at).map(|(_, form)| *form);
        }
        self.lines(form)?.part(&at.to_string())?.form
    }
}

impl<'a> From<&'a Def> for Lines<'a> {
    fn from(def: &'a Def) -> Self {
        let lines = def.lines.iter().map(|line| {
            // Variants that are tried in order have their place before them.
            match line.split_once(' ') {
                Some((at, line)) if at.parse::<u32>().is_ok() => line,
                _ => line,
            }
        });
        Self {
            head: &def.head,
            lines: lines.collect(),
        }
    }
}

impl<'a> Lines<'a> {
    fn part(&self, name: &str) -> Option<Part<'a>> {
        let mut lines = self.lines.iter().filter_map(|line| self::named(line));
        let (_, form) = lines.find(|(one, _)| one == name)?;
        if let Some(of) = form.strip_prefix("alias of ") {
            let quoted = json_at(of).and_then(|(of, _)| Some(of.as_str()?.to_owned()));
            return self.part(&quoted.unwrap_or_else(|| of.to_owned()));
        }
        Some(Part {
            form: Some(form),
            name: Some(name.to_owned()),
            head: self.head,
        })
    }
}

/// The name of the part that `line` describes, and what it says of it. `None`
/// when the line begins with something else than a name.
fn named(line: &str) -> Option<(String, &str)> {
    if line.starts_with('"') {
        let (name, rest) = json_at(line)?;
        return Some((name.as_str()?.to_owned(), rest.strip_prefix(": ")?));
    }
    let (name, rest) = line.split_once(": ")?;
    is_plain(name).then(|| (name.to_owned(), rest))
}

/// `form` without what stands around it.
fn bare(form: &str) -> &str {
    let mut form = form;
    while let Some(inner) = form.strip_prefix("only<") {
        form = inner;
    }
    form
}

fn is_set(form: &str) -> bool {
    bare(form).starts_with("set<")
}

fn join(name: &str, inner: &str) -> String {
    if inner.is_empty() {
        name.to_owned()
    } else {
        format!("{name}.{inner}")
    }
}

/// How long the `, ` between two parts is.
const SEPARATOR: usize = 2;

/// `text` up to the bracket that closes the one before it.
fn enclosed(text: &str) -> Option<&str> {
    let end = outside_quotes(text).find(|(_, _, depth)| *depth < 0);
    text.get(..end?.0)
}

/// `text` cut at each comma that is in no bracket, each piece with its place.
fn split(text: &str) -> Vec<(usize, &str)> {
    let cuts = outside_quotes(text).filter(|(_, letter, depth)| *letter == ',' && *depth == 0);
    let mut from = 0;
    let mut pieces = Vec::new();
    for (at, ..) in cuts {
        pieces.extend(text.get(from..at).map(|piece| (from, piece)));
        from = at.saturating_add(SEPARATOR);
    }
    pieces.extend(text.get(from..).map(|piece| (from, piece)));
    pieces
}

/// Each letter of `text` that is not in quotes, with its place, and how many
/// brackets are open after it.
fn outside_quotes(text: &str) -> impl Iterator<Item = (usize, char, i32)> {
    let mut depth = 0_i32;
    let mut is_quoted = false;
    let mut is_escaped = false;
    text.char_indices().filter_map(move |(at, letter)| {
        if is_escaped {
            is_escaped = false;
        } else if letter == '\\' && is_quoted {
            is_escaped = true;
        } else if letter == '"' {
            is_quoted = !is_quoted;
        } else if !is_quoted {
            depth = match letter {
                '<' | '(' | '[' | '{' => depth.saturating_add(1),
                '>' | ')' | ']' | '}' => depth.saturating_sub(1),
                _ => depth,
            };
            return Some((at, letter, depth));
        }
        None
    })
}
