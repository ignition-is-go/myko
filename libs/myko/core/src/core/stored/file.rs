//! `stored-types.txt`: the shape of each stored type of one crate, for each
//! major at which a shape changed.
//!
//! A type that a major does not name is as the major before had it. So the
//! file grows only with the changes.
//!
//! The newest major is open until a release has it. A change is then part of
//! it. A release closes it with a seal over its text and that of every major
//! before it. So a change that reaches the text of a released major, as a merge
//! or a hand can make it, is refused.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fmt::Write as _,
};

use uuid::Uuid;

use super::{
    MovedFrom,
    shape::{Def, Defs, Shape},
};

const ABOUT: &str = "\
# The stored types of this crate, for each major at which one changed.
# After a change run:  MYKO_STORED_TYPES=write cargo test --test stored_types
# A major that was released is never edited.
";

/// What the seals of this file are made in.
const SEALS: Uuid = Uuid::from_u128(0x6d79_6b6f_2073_746f_7265_6420_7479_7065);

/// How the file writes what a type was, when another crate defined it.
pub(super) fn moved(name: &str, from: &MovedFrom) -> String {
    format!("{}/{name} until {}", from.package, from.until)
}

/// One stored type at one major.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Entry {
    /// What it was before: the name of another type of this crate, or a type
    /// of another crate as [`moved`] writes it.
    pub was: BTreeSet<String>,
    pub def: Def,
}

/// Whether a release has a major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum State {
    /// None has. It holds the version of the crate at the last change of it.
    Open { since: String },
    /// One has: `in` and its version, or [`FIRST`].
    Released(String),
}

/// How the first major is released: builds from before the file wrote rows of
/// it.
pub(super) const FIRST: &str = "before this file";

/// What changed at one major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Section {
    pub state: State,
    pub stored: BTreeMap<String, Entry>,
    pub gone: BTreeSet<String>,
    pub types: Defs,
}

impl Default for Section {
    fn default() -> Self {
        Self {
            state: State::Released(FIRST.to_owned()),
            stored: BTreeMap::new(),
            gone: BTreeSet::new(),
            types: Defs::new(),
        }
    }
}

impl Section {
    /// The types of this crate that end here, renamed or gone.
    pub fn ended(&self) -> impl Iterator<Item = &str> {
        self.renamed()
            .map(|(old, _)| old)
            .chain(self.gone.iter().map(String::as_str))
    }

    /// Each type of this crate that has another name from here on. One that
    /// was gone and came back under its own name is not among them.
    pub fn renamed(&self) -> impl Iterator<Item = (&str, &str)> {
        self.stored.iter().flat_map(|(new, entry)| {
            entry
                .was
                .iter()
                .filter(move |was| !was.contains('/') && *was != new)
                .map(|was| (was.as_str(), new.as_str()))
        })
    }

    pub fn is_empty(&self) -> bool {
        self.stored.is_empty() && self.gone.is_empty()
    }

    fn recorded(&self, major: u32, name: &str) -> Option<Recorded<'_>> {
        Some(Recorded {
            major,
            entry: self.stored.get(name)?,
            types: &self.types,
        })
    }
}

/// One type at the major that recorded it.
#[derive(Clone, Copy)]
pub(super) struct Recorded<'a> {
    pub major: u32,
    pub entry: &'a Entry,
    pub types: &'a Defs,
}

impl<'a> Recorded<'a> {
    pub const fn shape(&self) -> Shape<'a> {
        Shape {
            def: &self.entry.def,
            types: self.types,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct File {
    /// The major that an author says the rows from before the file are at,
    /// until the first one is recorded.
    pub starts_at: Option<u32>,
    /// Whether rows at major 0 are read as rows of the first major. Builds
    /// wrote them before the crate had this file.
    pub takes_zero: bool,
    pub sections: BTreeMap<u32, Section>,
}

impl File {
    /// The major that rows are written at. `None` while nothing is recorded.
    pub fn major(&self) -> Option<u32> {
        self.sections.keys().next_back().copied()
    }

    pub fn first(&self) -> Option<u32> {
        self.sections.keys().next().copied()
    }

    /// Every shape recorded for `name`, the oldest first.
    pub fn history(&self, name: &str) -> Vec<Recorded<'_>> {
        self.sections
            .iter()
            .filter_map(|(major, section)| section.recorded(*major, name))
            .collect()
    }

    /// The types the newest major has, each as it was last recorded.
    pub fn newest(&self) -> BTreeMap<&str, Recorded<'_>> {
        let mut newest = BTreeMap::new();
        for (major, section) in &self.sections {
            for name in section.ended() {
                newest.remove(name);
            }
            for (name, entry) in &section.stored {
                let recorded = Recorded {
                    major: *major,
                    entry,
                    types: &section.types,
                };
                newest.insert(name.as_str(), recorded);
            }
        }
        newest
    }

    /// The version on which the newest major was last changed, while no
    /// release has it.
    pub fn open_since(&self) -> Option<&str> {
        match &self.sections.values().next_back()?.state {
            State::Open { since } => Some(since),
            State::Released(_) => None,
        }
    }

    /// The record that says how rows of `name` at `major` are.
    pub fn record_at(&self, name: &str, major: u32) -> Option<Recorded<'_>> {
        let (major, section) = self
            .sections
            .range(..=major)
            .rfind(|(_, section)| section.stored.contains_key(name))?;
        section.recorded(*major, name)
    }

    /// The next record of the type that `name` was at `major`, and the name
    /// it has there.
    fn next(&self, name: &str, major: u32) -> Option<(&str, Recorded<'_>)> {
        let above = major.checked_add(1)?;
        self.sections.range(above..).find_map(|(major, section)| {
            let taken = section.renamed().find(|(old, _)| *old == name);
            let (new, _) = match taken {
                Some((_, new)) => section.stored.get_key_value(new)?,
                None => section.stored.get_key_value(name)?,
            };
            Some((new.as_str(), section.recorded(*major, new)?))
        })
    }

    /// Every record of the type that `name` was at `major`, from the one its
    /// rows were of there to the newest, each with the name it has there.
    pub fn line(&self, name: &str, major: u32) -> Vec<(&str, Recorded<'_>)> {
        let mut line = Vec::new();
        let first = self.sections.range(..=major).rev().find_map(|(at, all)| {
            let (name, _) = all.stored.get_key_value(name)?;
            Some((name.as_str(), all.recorded(*at, name)?))
        });
        let mut next = first;
        while let Some((name, record)) = next {
            line.push((name, record));
            next = self.next(name, record.major);
        }
        line
    }

    /// The name that the type `name` ever was has now, or had last.
    pub fn latest<'a>(&'a self, name: &'a str) -> &'a str {
        let first = self.history(name).first().map_or(0, |one| one.major);
        self.line(name, first).last().map_or(name, |(name, _)| name)
    }

    /// The names `name` had in this crate before, the oldest first, and
    /// `name` itself.
    pub fn names_of<'a>(&'a self, name: &'a str) -> Vec<&'a str> {
        let mut found = vec![name];
        let mut left = vec![name];
        while let Some(name) = left.pop() {
            for (old, _) in self
                .sections
                .values()
                .flat_map(Section::renamed)
                .filter(|(_, new)| *new == name)
            {
                if !found.contains(&old) {
                    found.push(old);
                    left.push(old);
                }
            }
        }
        found.reverse();
        found
    }

    /// Every type of another crate that `name`, or a name it had, was.
    pub fn moved_to(&self, name: &str) -> BTreeMap<&str, u32> {
        let names = self.names_of(name);
        let mut found = BTreeMap::new();
        for (major, section) in &self.sections {
            for (name, entry) in &section.stored {
                if names.contains(&name.as_str()) {
                    for was in entry.was.iter().filter(|was| was.contains('/')) {
                        found.entry(was.as_str()).or_insert(*major);
                    }
                }
            }
        }
        found
    }

    /// Reads the file.
    ///
    /// # Errors
    ///
    /// Names the line that is not in the form [`fmt::Display`] writes.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut file = Self::default();
        let mut newest = None;
        let mut seals: BTreeMap<u32, String> = BTreeMap::new();
        let mut current = 0;
        let mut section: Option<&mut Section> = None;
        let mut part: Option<Part> = None;
        for (at, line) in text.lines().enumerate() {
            let bad = |why: &str| {
                format!(
                    "stored-types.txt, line {}: {why}: {line}",
                    at.saturating_add(1)
                )
            };
            if line.trim().is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some(line) = line.strip_prefix("  ") {
                let (Some(section), Some(part)) = (section.as_deref_mut(), &part) else {
                    return Err(bad("a line of no type"));
                };
                part.take(section, line);
                continue;
            }
            let (word, rest) = line.split_once(' ').unwrap_or((line, ""));
            let (name, head) = rest.split_once(' ').unwrap_or((rest, ""));
            let number = || rest.parse::<u32>().map_err(|_| bad("not a number"));
            match (word, section.as_deref_mut()) {
                ("major", None) if newest.is_none() => newest = Some(number()?),
                ("first", None) => {
                    let major = rest.strip_prefix("major ").map(str::parse::<u32>);
                    let Some(Ok(major @ 1..)) = major else {
                        return Err(bad("not a major from 1 up"));
                    };
                    file.starts_at = Some(major);
                }
                ("0", None) if rest == "is the first major" => file.takes_zero = true,
                ("at", _) => {
                    let major = number()?;
                    if newest.is_none_or(|newest| major > newest) || major == 0 {
                        return Err(bad("above the major of the file, or 0"));
                    }
                    if file.sections.contains_key(&major) {
                        return Err(bad("a major is here twice"));
                    }
                    part = None;
                    current = major;
                    section = Some(file.sections.entry(major).or_insert_with(|| Section {
                        // Replaced by the line that has to follow.
                        state: State::Open {
                            since: String::new(),
                        },
                        ..Section::default()
                    }));
                }
                ("not", Some(section)) => {
                    let since = rest
                        .strip_prefix("released, since ")
                        .ok_or_else(|| bad("not understood"))?;
                    section.state = State::Open {
                        since: since.to_owned(),
                    };
                }
                ("released", Some(section)) => {
                    let (by, seal) = rest
                        .split_once(", sealed ")
                        .ok_or_else(|| bad("a released major has a seal"))?;
                    section.state = State::Released(by.to_owned());
                    seals.insert(current, seal.to_owned());
                }
                ("stored" | "type", Some(section)) if !name.is_empty() => {
                    let def = Def {
                        head: head.to_owned(),
                        lines: Vec::new(),
                    };
                    let is_new = if word == "stored" {
                        part = Some(Part::Stored(name.to_owned()));
                        let entry = Entry {
                            was: BTreeSet::new(),
                            def,
                        };
                        section.stored.insert(name.to_owned(), entry).is_none()
                    } else {
                        part = Some(Part::Type(name.to_owned()));
                        section.types.insert(name.to_owned(), def).is_none()
                    };
                    if !is_new {
                        return Err(bad("a name is here twice"));
                    }
                }
                ("gone", Some(section)) if !name.is_empty() => {
                    part = None;
                    section.gone.insert(name.to_owned());
                }
                _ => return Err(bad("not understood")),
            }
        }
        file.check_head(newest)?;
        file.check_seals(&seals)?;
        Ok(file)
    }

    /// Checks what stands above the majors against them.
    fn check_head(&self, newest: Option<u32>) -> Result<(), String> {
        if newest != self.major() {
            return Err(format!(
                "stored-types.txt names the major {newest:?}, and the newest it describes is {:?}",
                self.major()
            ));
        }
        if self.takes_zero && self.first() != Some(1) {
            return Err("stored-types.txt says 0 is the first major, and that is not 1".to_owned());
        }
        if self.starts_at.is_some() && newest.is_some() {
            return Err(
                "stored-types.txt states its first major and has one already. Take the line \
                 `first major` out"
                    .to_owned(),
            );
        }
        Ok(())
    }

    /// Checks that nothing changed in a major since a release has it.
    fn check_seals(&self, seals: &BTreeMap<u32, String>) -> Result<(), String> {
        for ((major, section), (_, made)) in self.sections.iter().zip(self.seals()) {
            match &section.state {
                State::Open { since } if since.is_empty() => {
                    return Err(format!(
                        "stored-types.txt does not say whether a release has major {major}"
                    ));
                }
                State::Open { .. } if Some(*major) != self.major() => {
                    return Err(format!(
                        "stored-types.txt says that major {major} is not released, and a later \
                         one is there"
                    ));
                }
                State::Released(by) if seals.get(major) != Some(&made) => {
                    return Err(format!(
                        "stored-types.txt was changed at major {major} or before, and that was \
                         released {by}. A store may have its rows. Take the file as the release \
                         has it, such as with `git checkout origin/main -- stored-types.txt`, and \
                         then run: MYKO_STORED_TYPES=write cargo test --test stored_types"
                    ));
                }
                State::Open { .. } | State::Released(_) => {}
            }
        }
        Ok(())
    }

    /// The seal of each major: a hash of its text and of all before it.
    fn seals(&self) -> impl Iterator<Item = (u32, String)> + '_ {
        let mut text = String::new();
        if self.takes_zero {
            text.push_str("0 is the first major\n");
        }
        self.sections.iter().map(move |(major, section)| {
            text = format!("{text}at {major}\n{section}");
            (*major, Uuid::new_v5(&SEALS, text.as_bytes()).to_string())
        })
    }
}

/// What indented lines belong to.
enum Part {
    Stored(String),
    Type(String),
}

impl Part {
    fn take(&self, section: &mut Section, line: &str) {
        let was = line.strip_prefix("was ");
        let def = match self {
            Self::Stored(name) => section.stored.get_mut(name).and_then(|entry| {
                if let Some(was) = was {
                    entry.was.insert(was.to_owned());
                    return None;
                }
                Some(&mut entry.def)
            }),
            Self::Type(name) => section.types.get_mut(name),
        };
        if let Some(def) = def {
            def.lines.push(line.to_owned());
        }
    }
}

impl fmt::Display for File {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(major) = self.major() else {
            return self
                .starts_at
                .map_or(Ok(()), |major| writeln!(formatter, "first major {major}"));
        };
        writeln!(formatter, "{ABOUT}\nmajor {major}")?;
        if self.takes_zero {
            writeln!(formatter, "0 is the first major")?;
        }
        let seals: Vec<_> = self.seals().collect();
        for ((major, section), (_, seal)) in self.sections.iter().zip(seals).rev() {
            writeln!(formatter, "\nat {major}")?;
            match &section.state {
                State::Open { since } => writeln!(formatter, "not released, since {since}")?,
                State::Released(by) => writeln!(formatter, "released {by}, sealed {seal}")?,
            }
            write!(formatter, "{section}")?;
        }
        Ok(())
    }
}

/// What is stored at a major, without whether a release has it.
impl fmt::Display for Section {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut text = String::new();
        for name in &self.gone {
            writeln!(text, "gone {name}")?;
        }
        for (name, entry) in &self.stored {
            part(&mut text, "stored", name, &entry.def, &entry.was)?;
        }
        for (name, def) in &self.types {
            part(&mut text, "type", name, def, &BTreeSet::new())?;
        }
        formatter.write_str(&text)
    }
}

fn part(
    text: &mut String,
    word: &str,
    name: &str,
    def: &Def,
    was: &BTreeSet<String>,
) -> fmt::Result {
    writeln!(text, "{}", format!("{word} {name} {}", def.head).trim_end())?;
    for was in was {
        writeln!(text, "  was {was}")?;
    }
    for line in &def.lines {
        writeln!(text, "  {line}")?;
    }
    Ok(())
}
