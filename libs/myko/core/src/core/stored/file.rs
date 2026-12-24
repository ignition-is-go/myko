//! `stored-types.txt`: the shape of each stored type of one crate, for each
//! major at which a shape changed.
//!
//! A type that a major does not name is as the major before had it. So the
//! file grows only with the changes.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    fmt::Write as _,
};

use super::{
    MovedFrom,
    shape::{Def, Defs, Shape},
};

const ABOUT: &str = "\
# The stored types of this crate, for each major at which one changed.
# After a change run:  MYKO_STORED_TYPES=write cargo test --test stored_types
# A major that was released is never edited.
";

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

/// What changed at one major.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Section {
    pub stored: BTreeMap<String, Entry>,
    pub gone: BTreeSet<String>,
    pub types: Defs,
}

impl Section {
    /// The types of this crate that end here, renamed or gone.
    pub fn ended(&self) -> impl Iterator<Item = &str> {
        self.renamed()
            .map(|(old, _)| old)
            .chain(self.gone.iter().map(String::as_str))
    }

    /// Each type of this crate that has another name from here on.
    pub fn renamed(&self) -> impl Iterator<Item = (&str, &str)> {
        self.stored.iter().flat_map(|(new, entry)| {
            entry
                .was
                .iter()
                .filter(|was| !was.contains('/'))
                .map(|was| (was.as_str(), new.as_str()))
        })
    }

    pub fn is_empty(&self) -> bool {
        self.stored.is_empty() && self.gone.is_empty()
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
    /// The version of the crate on which the newest major was made, while no
    /// release had it. `None` for a major that a release may have.
    pub opened: Option<String>,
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
            .filter_map(|(major, section)| {
                Some(Recorded {
                    major: *major,
                    entry: section.stored.get(name)?,
                    types: &section.types,
                })
            })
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

    /// The name each renamed type of this crate took.
    pub fn renamed(&self) -> BTreeMap<&str, &str> {
        self.sections.values().flat_map(Section::renamed).collect()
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
                ("opened", None) => {
                    file.opened = Some(
                        rest.strip_prefix("on ")
                            .ok_or_else(|| bad("not understood"))?
                            .to_owned(),
                    );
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
                    section = Some(file.sections.entry(major).or_default());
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
        if newest != file.major() {
            return Err(format!(
                "stored-types.txt names the major {newest:?}, and the newest it describes is {:?}",
                file.major()
            ));
        }
        if file.takes_zero && file.first() != Some(1) {
            return Err("stored-types.txt says 0 is the first major, and that is not 1".to_owned());
        }
        Ok(file)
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
            return Ok(());
        };
        writeln!(formatter, "{ABOUT}\nmajor {major}")?;
        if let Some(version) = &self.opened {
            writeln!(formatter, "opened on {version}")?;
        }
        if self.takes_zero {
            writeln!(formatter, "0 is the first major")?;
        }
        for (major, section) in self.sections.iter().rev() {
            write!(formatter, "\nat {major}\n{section}")?;
        }
        Ok(())
    }
}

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
