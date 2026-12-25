//! Compares a crate's stored types with its file, and records what changed.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use super::{
    Gone, Shapes, StoredItem, StoredTypes,
    file::{Entry, FIRST, File, Section, State, moved},
    lineage::{linked, unread},
    shape::{Defs, Shape, unknown_in},
};

/// What the check does besides checking.
///
/// `write` records what changed: in the newest major while no release has it,
/// and else in a new one. `release` closes the newest major, and refuses what
/// must not be released. A release runs it on the version it is about to have,
/// before it makes a tag.
const ENV: &str = "MYKO_STORED_TYPES";

const COMMAND: &str = "Run: MYKO_STORED_TYPES=write cargo test --test stored_types";

/// A crate's stored types as the code states them.
pub(super) struct Code {
    pub version: String,
    pub items: Vec<&'static StoredItem>,
    pub gone: &'static [Gone],
    /// The types that only some builds define, such as with a feature.
    pub optional: &'static [&'static str],
    stored: BTreeMap<String, Entry>,
    types: Defs,
}

impl Code {
    /// Every type this program links of the crate that `file` is of.
    pub fn of(file: &StoredTypes) -> Self {
        let items = inventory::iter::<StoredItem>
            .into_iter()
            .filter(|item| item.package == file.package)
            .collect();
        Self {
            optional: file.optional,
            ..Self::new(file.version, items, file.gone)
        }
    }

    /// Whether some builds define `name` and this one does not.
    pub fn is_left_out(&self, name: &str) -> bool {
        self.optional.contains(&name) && !self.stored.contains_key(name)
    }

    pub fn new(version: &str, items: Vec<&'static StoredItem>, gone: &'static [Gone]) -> Self {
        let mut shapes = Shapes::default();
        let forms: Vec<_> = items
            .iter()
            .map(|item| (*item, (item.shape)(&mut shapes)))
            .collect();
        let (mut types, names) = shapes.named();
        let stored = forms
            .into_iter()
            .map(|(item, form)| {
                let def = form
                    .strip_prefix('@')
                    .and_then(|at| types.get(names.get(at)?).cloned())
                    .unwrap_or_else(|| super::shape::Def {
                        head: form.clone(),
                        lines: Vec::new(),
                    });
                let was = item
                    .was
                    .iter()
                    .map(|was| {
                        was.moved
                            .as_ref()
                            .map_or_else(|| was.name.to_owned(), |from| moved(was.name, from))
                    })
                    .collect();
                (item.entity_type.to_owned(), Entry { was, def })
            })
            .collect::<BTreeMap<String, Entry>>();
        let reached: BTreeSet<String> = stored
            .values()
            .flat_map(|entry| entry.def.reached(&types))
            .map(str::to_owned)
            .collect();
        types.retain(|name, _| reached.contains(name));
        Self {
            version: version.to_owned(),
            items,
            gone,
            optional: &[],
            stored,
            types,
        }
    }

    /// What nobody can compare, because its definition does not say what is
    /// stored.
    fn unknown(&self) -> Vec<String> {
        let stored = self.stored.iter().map(|(name, entry)| (name, &entry.def));
        stored
            .chain(&self.types)
            .flat_map(|(name, def)| {
                std::iter::once(&def.head)
                    .chain(&def.lines)
                    .filter_map(move |line| {
                        let why = unknown_in(line)?;
                        let part = line.split_once(": ").map_or("", |(part, _)| part);
                        Some(format!("{name} {part}: {why}"))
                    })
            })
            .collect()
    }

    /// Every type that says it was `old`.
    fn heirs(&self, old: &str) -> Vec<&str> {
        self.stored
            .iter()
            .filter(|(_, entry)| entry.was.contains(old))
            .map(|(name, _)| name.as_str())
            .collect()
    }

    /// Why `name`, which this crate defines, may not have the rows that are
    /// stored under it. A name belongs to one type for good: a row that was
    /// written for another one would be read as this one.
    fn taken(&self, name: &str, entry: &Entry, base: &File) -> Option<String> {
        if base.history(name).is_empty() || base.newest().contains_key(name) {
            return None;
        }
        let last = base.latest(name);
        // That `last` is not defined beside it is seen to in `takes`.
        let is_back = entry.was.contains(last);
        let what = if last == name {
            "a type that is gone".to_owned()
        } else {
            format!("a type that is now {last}")
        };
        (!is_back).then(|| {
            format!(
                "{name} was the name of {what}. A store may still have its rows, and would read \
                 them as this type. Take another name. Only if this is the same type, and has its \
                 name again, say `was(\"{last}\")`"
            )
        })
    }

    /// Whether `name` takes the rows of `old`, which `base` has the last word
    /// on: `true` when that is recorded now, `false` when it is already.
    fn takes(&self, name: &str, old: &str, base: &File) -> Result<bool, String> {
        if old != name && self.stored.contains_key(old) {
            return Err(format!(
                "{name} says it was {old}, and {old} is still defined"
            ));
        }
        if let [first, second, ..] = self.heirs(old).as_slice() {
            return Err(format!(
                "{first} and {second} both say they were {old}. Its rows can be of one of them"
            ));
        }
        if base.history(old).is_empty() {
            return Err(format!(
                "{name} says it was {old}, and no major records {old}"
            ));
        }
        let last = base.latest(old);
        if last == old {
            // Either it has the name still, or it is gone and comes back.
            return Ok(old != name || !base.newest().contains_key(name));
        }
        let takes_last = || {
            self.stored
                .get(name)
                .is_some_and(|one| one.was.contains(last))
        };
        if last == name || takes_last() {
            return Ok(false);
        }
        Err(format!("{name} says it was {old}, and {old} is now {last}"))
    }

    /// What changed since the newest major of `base`, or why that cannot be
    /// recorded.
    fn since(&self, base: &File) -> Result<Section, Vec<String>> {
        let newest = base.newest();
        let mut wrong = self.unknown();
        let mut section = Section::default();
        for (name, entry) in &self.stored {
            wrong.extend(self.taken(name, entry, base));
            let before = newest.get(name.as_str());
            let moved = base.moved_to(name);
            let mut was = BTreeSet::new();
            for old in &entry.was {
                let is_new = if old.contains('/') {
                    match self.heirs(old).as_slice() {
                        [first, second, ..] => Err(format!(
                            "{first} and {second} both say they were {old}. Its rows can be of \
                             one of them"
                        )),
                        _ => Ok(!moved.contains_key(old.as_str())),
                    }
                } else {
                    self.takes(name, old, base)
                };
                match is_new {
                    Ok(true) => drop(was.insert(old.clone())),
                    Ok(false) => {}
                    Err(why) => wrong.push(why),
                }
            }
            for old in moved.keys().filter(|old| !entry.was.contains(**old)) {
                wrong.push(format!(
                    "{name} was {old}, and a store may still have those rows. Keep it in \
                     `was(...)`"
                ));
            }
            let is_same = before.is_some_and(|before| {
                before.shape().is_same_as(&Shape {
                    def: &entry.def,
                    types: &self.types,
                })
            });
            if !is_same || !was.is_empty() {
                let entry = Entry {
                    was,
                    def: entry.def.clone(),
                };
                section.stored.insert(name.clone(), entry);
            }
        }
        let now_named: BTreeSet<&str> = section.renamed().map(|(old, _)| old).collect();
        let mut gone = BTreeSet::new();
        for name in newest.keys() {
            if self.stored.contains_key(*name) || now_named.contains(name) || self.is_left_out(name)
            {
                continue;
            }
            if self.gone.iter().any(|gone| gone.name == *name) {
                gone.insert((*name).to_owned());
            } else {
                wrong.push(format!(
                    "{name} is not defined any more. If it has another name now, say \
                     `was(\"{name}\")` in the `#[myko_item]` of that type. If it is gone, or \
                     another crate defines it, say `gone(\"{name}\")` in `stored_types!`. If only \
                     some builds define it, say `optional(\"{name}\")` there"
                ));
            }
        }
        for gone in self.gone {
            if self.stored.contains_key(gone.name) {
                wrong.push(format!(
                    "{} is said to be gone and is still defined",
                    gone.name
                ));
            }
        }
        if !wrong.is_empty() {
            return Err(wrong);
        }
        section.gone = gone;
        let reached: BTreeSet<&str> = section
            .stored
            .values()
            .flat_map(|entry| entry.def.reached(&self.types))
            .collect();
        section.types = self
            .types
            .iter()
            .filter(|(name, _)| reached.contains(name.as_str()))
            .map(|(name, def)| (name.clone(), def.clone()))
            .collect();
        Ok(section)
    }

    /// Everything that keeps `file` from saying how each row is read.
    pub fn problems(&self, file: &File) -> Vec<String> {
        match self.since(file) {
            Ok(section) if section.is_empty() => unread(file, self),
            Ok(section) => {
                let names: Vec<_> = section
                    .stored
                    .keys()
                    .chain(&section.gone)
                    .map(String::as_str)
                    .collect();
                vec![format!(
                    "stored-types.txt does not describe these types as they are: {}. {COMMAND}",
                    names.join(", ")
                )]
            }
            Err(wrong) => wrong,
        }
    }

    /// `file` with what changed.
    pub fn record(&self, file: &File) -> Result<File, Vec<String>> {
        let version = Version::parse(&self.version);
        let Some(newest) = file.major() else {
            // Builds from before the file may have written rows of these
            // shapes, so the first major is never open.
            let first = Section {
                state: State::Released(FIRST.to_owned()),
                ..self.since(file)?
            };
            let major = file.starts_at.unwrap_or_else(|| version.major.max(1));
            return Ok(File {
                starts_at: None,
                takes_zero: file.starts_at.is_none() && version.major == 0,
                sections: BTreeMap::from([(major, first)]),
            });
        };
        let mut base = file.clone();
        let is_open = file.open_since().is_some();
        let left_out = file
            .sections
            .get(&newest)
            .filter(|_| is_open)
            .and_then(|open| open.stored.keys().find(|name| self.is_left_out(name)));
        if let Some(name) = left_out {
            if self.since(file)?.is_empty() {
                return Ok(base);
            }
            return Err(vec![format!(
                "{name} changed since the last release, and this build does not define it. Write \
                 the file in a build that does"
            )]);
        }
        if is_open {
            base.sections.remove(&newest);
        }
        let section = self.since(&base)?;
        if !section.is_empty() {
            let major = if is_open {
                newest
            } else {
                version.major_after(newest)
            };
            let state = State::Open {
                since: self.version.clone(),
            };
            base.sections.insert(major, Section { state, ..section });
        }
        Ok(base)
    }

    /// `file` as the release of this version has it: with the newest major
    /// closed.
    ///
    /// # Errors
    ///
    /// Says what must be put right before there is a release.
    pub fn release(&self, file: &File) -> Result<File, Vec<String>> {
        let wrong = self.problems(file);
        if !wrong.is_empty() {
            return Err(wrong);
        }
        let mut released = file.clone();
        let Some(mut newest) = released.sections.last_entry() else {
            return Ok(released);
        };
        if let State::Open { since } = &newest.get().state {
            if !Version::parse(since).may_break_as(&self.version) {
                return Err(vec![format!(
                    "a stored type changed since {since}, and {} is no breaking release. A build \
                     of {since} holds the rows of this one. Release it as a breaking change, with \
                     `!` in the header of a commit",
                    self.version
                )]);
            }
            newest.get_mut().state = State::Released(format!("in {}", self.version));
        }
        Ok(released)
    }

    /// Whether the version that the newest major was last changed on is still
    /// this one. A release compares its version with that.
    fn is_behind(&self, file: &File) -> Option<String> {
        let since = file.open_since().filter(|since| *since != self.version)?;
        Some(format!(
            "the newest major of stored-types.txt is of a change since {since}, and the crate is \
             at {} now. {COMMAND}",
            self.version
        ))
    }
}

/// What a crate's version says of the releases around it.
struct Version<'a> {
    text: &'a str,
    major: u32,
    minor: u32,
    patch: u32,
    is_early: bool,
}

impl<'a> Version<'a> {
    fn parse(text: &'a str) -> Self {
        let plain = text.split(['-', '+']).next().unwrap_or(text);
        let mut numbers = plain.split('.').map(|part| part.parse().unwrap_or(0));
        let mut next = || numbers.next().unwrap_or(0);
        Self {
            text,
            major: next(),
            minor: next(),
            patch: next(),
            is_early: text.contains('-'),
        }
    }

    /// A crate that no release stamps stays at 0.0.0.
    const fn is_unset(&self) -> bool {
        self.major == 0 && self.minor == 0 && self.patch == 0
    }

    /// The major a change made on this version takes, above `newest`.
    fn major_after(&self, newest: u32) -> u32 {
        let next = if self.is_early {
            self.major
        } else {
            self.major.saturating_add(1)
        };
        next.max(newest.saturating_add(1))
    }

    /// Whether a release as `now` tells who takes it that a change since this
    /// version is a breaking one. A crate that no release stamps tells nothing
    /// by its version.
    fn may_break_as(&self, now: &str) -> bool {
        let now = Version::parse(now);
        if self.is_unset() || now.is_unset() {
            return true;
        }
        if self.is_early {
            return self.text != now.text;
        }
        if self.major > 0 {
            now.major > self.major
        } else {
            now.major > 0 || now.minor > self.minor
        }
    }
}

/// Checks the file in `directory` against the types of `package`. With
/// `MYKO_STORED_TYPES=write` it records what changed first, and with `release`
/// it closes the newest major.
///
/// # Errors
///
/// Returns everything that is wrong, each with what to do about it.
pub fn check_crate(package: &str, directory: &str) -> Result<(), String> {
    let Some(linked) = inventory::iter::<StoredTypes>
        .into_iter()
        .find(|file| file.package == package)
    else {
        return Err(format!(
            "{package} does not call `myko::stored_types!()` at its root"
        ));
    };
    let path = Path::new(directory).join("stored-types.txt");
    let failed = |error: std::io::Error| format!("{}: {error}", path.display());
    let text = std::fs::read_to_string(&path).map_err(failed)?;
    let mut file = File::parse(&text)?;
    let code = Code::of(linked);
    let told = |wrong: Vec<String>| listed(package, &wrong);
    match std::env::var(ENV).as_deref().unwrap_or_default() {
        "" => {
            if let Some(why) = code.is_behind(&file) {
                return Err(told(vec![why]));
            }
        }
        asked => {
            file = match asked {
                "write" => code.record(&file),
                "release" => code.release(&file),
                _ => Err(vec![format!(
                    "{ENV} is {asked}, and it can be `write` or `release`"
                )]),
            }
            .map_err(told)?;
            let now = file.to_string();
            if now != text {
                std::fs::write(&path, now).map_err(failed)?;
            }
        }
    }
    let wrong = code.problems(&file);
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(listed(package, &wrong))
    }
}

fn listed(package: &str, wrong: &[String]) -> String {
    format!("{package}:\n- {}", wrong.join("\n- "))
}

/// Everything that would keep a store from reading or writing the rows of a
/// crate this program links. An application asserts that it is empty.
#[must_use]
pub fn problems() -> Vec<String> {
    let linked = linked();
    let mut wrong: Vec<String> = linked
        .iter()
        .flat_map(|(package, linked)| {
            linked
                .problems()
                .iter()
                .map(move |why| format!("{package}: {why}"))
        })
        .collect();
    wrong.extend(without_file().into_iter().map(|package| {
        format!(
            "{package}: it defines stored types and has no stored-types.txt, so its next major \
             release hides every row of this one"
        )
    }));
    wrong
}

/// Each linked crate that defines stored types and has no file of them.
#[must_use]
pub fn without_file() -> BTreeSet<&'static str> {
    inventory::iter::<StoredItem>
        .into_iter()
        .map(|item| item.package)
        .filter(|package| !linked().contains_key(package))
        .collect()
}

#[cfg(test)]
mod tests;
