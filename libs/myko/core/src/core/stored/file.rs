//! `stored-types.txt`: the shape of each stored type of one crate, for each
//! major at which a shape changed.
//!
//! A type that a major does not name is as the major before had it. So the
//! file grows only with the changes.
//!
//! What changed since the last release is open until the next one has it. A
//! release closes it with a seal over its text and all before it. So a change
//! that reaches the text of a release, as a merge or a hand can make it, is
//! refused.
//!
//! A type that is new changes no row that an older build reads. So it needs no
//! major of its own. The file has it as an addition to the newest one.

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

/// The place of a section: a major, and which addition to it. The major itself
/// is the addition 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct At {
    pub major: u32,
    pub added: u32,
}

impl At {
    pub const fn major(major: u32) -> Self {
        Self { major, added: 0 }
    }

    pub const fn is_major(self) -> bool {
        self.added == 0
    }

    fn parse(text: &str) -> Option<Self> {
        let (major, added) = match text.split_once(", added ") {
            Some((major, added)) => (major, added.parse().ok().filter(|added| *added > 0)?),
            None => (text, 0),
        };
        let major = major.parse().ok().filter(|major| *major > 0)?;
        Some(Self { major, added })
    }
}

impl fmt::Display for At {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self { major, added } = self;
        write!(formatter, "{major}")?;
        if self.is_major() {
            Ok(())
        } else {
            write!(formatter, ", added {added}")
        }
    }
}

/// Whether a release has a section.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum State {
    /// None has.
    Open,
    /// One has: `in` and its version, or [`FIRST`].
    Released(String),
}

/// How the first major is released: builds from before the file wrote rows of
/// it.
pub(super) const FIRST: &str = "before this file";

/// What changed at one major, or was added to it.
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

    /// Whether this only has types that no build before `base` or at it knows.
    pub fn only_adds_to(&self, base: &File) -> bool {
        self.gone.is_empty()
            && self
                .stored
                .iter()
                .all(|(name, entry)| entry.was.is_empty() && base.history(name).is_empty())
    }

    /// Whether both say the same of the types, whichever release has them.
    fn says_as(&self, other: &Self) -> bool {
        (&self.stored, &self.gone, &self.types) == (&other.stored, &other.gone, &other.types)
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
    pub sections: BTreeMap<At, Section>,
}

impl File {
    /// The major that rows are written at. `None` while nothing is recorded.
    pub fn major(&self) -> Option<u32> {
        self.sections.keys().next_back().map(|at| at.major)
    }

    pub fn first(&self) -> Option<u32> {
        self.sections.keys().next().map(|at| at.major)
    }

    /// Every shape recorded for `name`, the oldest first.
    pub fn history(&self, name: &str) -> Vec<Recorded<'_>> {
        self.sections
            .iter()
            .filter_map(|(at, section)| section.recorded(at.major, name))
            .collect()
    }

    /// The types the newest major has, each as it was last recorded.
    pub fn newest(&self) -> BTreeMap<&str, Recorded<'_>> {
        let mut newest = BTreeMap::new();
        for (at, section) in &self.sections {
            for name in section.ended() {
                newest.remove(name);
            }
            for (name, entry) in &section.stored {
                let recorded = Recorded {
                    major: at.major,
                    entry,
                    types: &section.types,
                };
                newest.insert(name.as_str(), recorded);
            }
        }
        newest
    }

    /// What changed since the last release that this file knows of.
    pub fn open(&self) -> Option<(At, &Section)> {
        let (at, section) = self.sections.last_key_value()?;
        (section.state == State::Open).then_some((*at, section))
    }

    /// This file without what no release has.
    pub fn closed(&self) -> Self {
        let mut closed = self.clone();
        closed
            .sections
            .retain(|_, section| section.state != State::Open);
        closed
    }

    /// Whether this says all that `older` says, and maybe more after it.
    pub fn goes_on_from(&self, older: &Self) -> bool {
        let mut here = self.sections.iter();
        self.takes_zero == older.takes_zero
            && older.sections.iter().all(|(at, then)| {
                here.next()
                    .is_some_and(|(here, now)| here == at && now.says_as(then))
            })
    }

    /// The record that says how rows of `name` at `major` are.
    pub fn record_at(&self, name: &str, major: u32) -> Option<Recorded<'_>> {
        let (at, section) = self
            .until(major)
            .rfind(|(_, section)| section.stored.contains_key(name))?;
        section.recorded(at.major, name)
    }

    /// Every section up to `major`, with the additions to it.
    fn until(&self, major: u32) -> std::collections::btree_map::Range<'_, At, Section> {
        self.sections.range(
            ..=At {
                major,
                added: u32::MAX,
            },
        )
    }

    /// The next record of the type that `name` was at `major`, and the name
    /// it has there.
    fn next(&self, name: &str, major: u32) -> Option<(&str, Recorded<'_>)> {
        let above = major.checked_add(1)?;
        self.sections
            .range(At::major(above)..)
            .find_map(|(at, section)| {
                let taken = section.renamed().find(|(old, _)| *old == name);
                let (new, _) = match taken {
                    Some((_, new)) => section.stored.get_key_value(new)?,
                    None => section.stored.get_key_value(name)?,
                };
                Some((new.as_str(), section.recorded(at.major, new)?))
            })
    }

    /// Every record of the type that `name` was at `major`, from the one its
    /// rows were of there to the newest, each with the name it has there.
    pub fn line(&self, name: &str, major: u32) -> Vec<(&str, Recorded<'_>)> {
        let mut line = Vec::new();
        let first = self.until(major).rev().find_map(|(at, all)| {
            let (name, _) = all.stored.get_key_value(name)?;
            Some((name.as_str(), all.recorded(at.major, name)?))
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
        for (at, section) in &self.sections {
            for (name, entry) in &section.stored {
                if names.contains(&name.as_str()) {
                    for was in entry.was.iter().filter(|was| was.contains('/')) {
                        found.entry(was.as_str()).or_insert(at.major);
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
        let mut seals: BTreeMap<At, String> = BTreeMap::new();
        let mut current = At::major(0);
        let mut section: Option<&mut Section> = None;
        let mut part: Option<Part> = None;
        // Whether the section says if a release has it.
        let mut is_said = true;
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
                    let at = At::parse(rest).ok_or_else(|| bad("not a major from 1 up"))?;
                    if newest.is_none_or(|newest| at.major > newest) {
                        return Err(bad("above the major of the file"));
                    }
                    if file.sections.contains_key(&at) {
                        return Err(bad("a major is here twice"));
                    }
                    part = None;
                    current = at;
                    is_said = false;
                    section = Some(file.sections.entry(at).or_default());
                }
                ("not", Some(section)) if rest == "released" => {
                    section.state = State::Open;
                    is_said = true;
                }
                ("released", Some(section)) => {
                    let (by, seal) = rest
                        .split_once(", sealed ")
                        .ok_or_else(|| bad("a released major has a seal"))?;
                    section.state = State::Released(by.to_owned());
                    is_said = true;
                    seals.insert(current, seal.to_owned());
                }
                (_, Some(_)) if !is_said => {
                    return Err(bad("nothing says whether a release has this major"));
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
        if !is_said {
            return Err(format!(
                "stored-types.txt does not say whether a release has major {current}"
            ));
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
    fn check_seals(&self, seals: &BTreeMap<At, String>) -> Result<(), String> {
        let last = self.sections.keys().next_back();
        for ((at, section), (_, made)) in self.sections.iter().zip(self.seals()) {
            if !at.is_major() && !self.sections.contains_key(&At::major(at.major)) {
                return Err(format!(
                    "stored-types.txt has an addition to major {}, and not that major",
                    at.major
                ));
            }
            match &section.state {
                State::Open if Some(at) != last => {
                    return Err(format!(
                        "stored-types.txt says that major {at} is not released, and a later one \
                         is there"
                    ));
                }
                State::Released(by) if seals.get(at) != Some(&made) => {
                    return Err(format!(
                        "stored-types.txt was changed at major {at} or before, and that was \
                         released {by}. A store may have its rows. Take the file as the release \
                         has it, such as with `git checkout origin/main -- stored-types.txt`, and \
                         then run: MYKO_STORED_TYPES=write cargo test --test stored_types"
                    ));
                }
                State::Open | State::Released(_) => {}
            }
        }
        Ok(())
    }

    /// The seal of each major: a hash of its text and of all before it.
    fn seals(&self) -> impl Iterator<Item = (At, String)> + '_ {
        let mut text = String::new();
        if self.takes_zero {
            text.push_str("0 is the first major\n");
        }
        self.sections.iter().map(move |(at, section)| {
            text = format!("{text}at {at}\n{section}");
            (*at, Uuid::new_v5(&SEALS, text.as_bytes()).to_string())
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
        for ((at, section), (_, seal)) in self.sections.iter().zip(seals).rev() {
            writeln!(formatter, "\nat {at}")?;
            match &section.state {
                State::Open => writeln!(formatter, "not released")?,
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
