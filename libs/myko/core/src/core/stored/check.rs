//! Compares a crate's stored types with its file, and records what changed.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use super::{
    Gone, Shapes, StoredItem, StoredTypes,
    file::{Entry, File, Section, moved},
    lineage::{linked, unread},
    shape::{Defs, Shape, UNKNOWN},
};

/// Set to `write` to record what changed, as a new major when a release may
/// have the newest one. Set to `amend` to change the newest major all the
/// same. That is right only while no build that anyone keeps the data of has
/// it.
const ENV: &str = "MYKO_STORED_TYPES";

const COMMAND: &str = "Run: MYKO_STORED_TYPES=write cargo test --test stored_types";

/// A crate's stored types as the code states them.
pub(super) struct Code {
    pub version: String,
    pub items: Vec<&'static StoredItem>,
    pub gone: &'static [Gone],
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
        Self::new(file.version, items, file.gone)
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
            stored,
            types,
        }
    }

    /// What nobody can compare, because its serde says nothing of its form.
    fn unknown(&self) -> Vec<String> {
        let stored = self.stored.iter().map(|(name, entry)| (name, &entry.def));
        stored
            .chain(&self.types)
            .flat_map(|(name, def)| {
                std::iter::once(&def.head)
                    .chain(&def.lines)
                    .filter(|line| line.contains(UNKNOWN))
                    .map(move |line| {
                        format!(
                            "{name} has a part whose stored form is not known: {line}. Derive \
                             `myko::Stored` for its type if it derives serde, or state the form \
                             with `#[stored_as(\"...\")]` on the field"
                        )
                    })
            })
            .collect()
    }

    /// What changed since the newest major of `base`, or why that cannot be
    /// recorded.
    fn since(&self, base: &File) -> Result<Section, Vec<String>> {
        let newest = base.newest();
        let renamed = base.renamed();
        let mut wrong = self.unknown();
        let mut section = Section::default();
        for (name, entry) in &self.stored {
            if let Some(new) = renamed.get(name.as_str()) {
                wrong.push(format!(
                    "{name} was the name of a type that is now {new}. A store may still have its \
                     rows, so take another name"
                ));
            }
            let known = base.names_of(name);
            let before = newest.get(name.as_str());
            let moved = base.moved_to(name);
            let mut was = BTreeSet::new();
            for old in &entry.was {
                if old.contains('/') {
                    if !moved.contains_key(old.as_str()) {
                        was.insert(old.clone());
                    }
                } else if self.stored.contains_key(old) {
                    wrong.push(format!(
                        "{name} says it was {old}, and {old} is still defined"
                    ));
                } else if newest.contains_key(old.as_str()) {
                    was.insert(old.clone());
                } else if !known.contains(&old.as_str()) {
                    wrong.push(format!(
                        "{name} says it was {old}, and no major records {old}"
                    ));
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
            if self.stored.contains_key(*name) || now_named.contains(name) {
                continue;
            }
            if self.gone.iter().any(|gone| gone.name == *name) {
                gone.insert((*name).to_owned());
            } else {
                wrong.push(format!(
                    "{name} is not defined any more. If it has another name now, say \
                     `was(\"{name}\")` in the `#[myko_item]` of that type. If it is gone, or \
                     another crate defines it, say `gone(\"{name}\")` in `stored_types!`"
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
    pub fn record(&self, file: &File, amends: bool) -> Result<File, Vec<String>> {
        let Some(newest) = file.major() else {
            let version = Version::parse(&self.version);
            let mut first = File {
                takes_zero: version.major == 0,
                ..File::default()
            };
            first
                .sections
                .insert(version.major.max(1), self.since(file)?);
            return Ok(first);
        };
        let is_open = file
            .opened
            .as_ref()
            .is_some_and(|on| !Version::parse(on).may_have_been_followed_by(&self.version));
        let mut base = file.clone();
        if amends || is_open {
            base.sections.remove(&newest);
            if base.sections.is_empty() {
                let mut first = file.clone();
                first.sections.insert(newest, self.since(&base)?);
                return Ok(first);
            }
        }
        let section = self.since(&base)?;
        if section.is_empty() {
            if base.sections.len() < file.sections.len() {
                base.opened = None;
                return Ok(base);
            }
            return Ok(file.clone());
        }
        let version = Version::parse(&self.version);
        let major = if amends || is_open {
            newest
        } else {
            version.major_after(newest)
        };
        base.sections.insert(major, section);
        base.opened = (!version.is_unset()).then(|| self.version.clone());
        Ok(base)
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

    /// Whether `now` can be a release of a change that was made on this
    /// version. `myko-macros` refuses to build one that cannot.
    fn may_have_been_followed_by(&self, now: &str) -> bool {
        let now = Version::parse(now);
        if self.is_early || self.is_unset() {
            return self.text != now.text;
        }
        if self.major > 0 {
            now.major > self.major
        } else {
            now.major > 0 || now.minor > self.minor
        }
    }
}

/// Checks the file in `directory` against the types of `package`, and records
/// what changed when `MYKO_STORED_TYPES` says so.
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
    let asked = std::env::var(ENV).unwrap_or_default();
    if asked == "write" || asked == "amend" {
        file = code
            .record(&file, asked == "amend")
            .map_err(|wrong| listed(package, &wrong))?;
        let now = file.to_string();
        if now != text {
            std::fs::write(&path, now).map_err(failed)?;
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
