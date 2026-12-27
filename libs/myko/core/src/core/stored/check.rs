//! Compares a crate's stored types with its file, and records what changed.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use super::{
    Gone, Shapes, StoredItem, StoredTypes,
    file::{At, Entry, FIRST, File, Section, State, moved},
    fit::{misread, unnamed},
    lineage::{linked, unread},
    release::{self, Crate, Last},
    shape::{Defs, Shape, unknown_in},
};

/// What the check does besides checking.
///
/// `write` records what changed since the last release. `release` compares the
/// file with that release and closes what is open, and refuses what must not
/// be released. A release runs it before it stamps a version. See
/// [`release`](super::release) for what else it is told.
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
    fn taken(name: &str, entry: &Entry, base: &File) -> Option<String> {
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
            wrong.extend(Self::taken(name, entry, base));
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

    /// Everything that is wrong with `file`, also what only a test can see: a
    /// reader whose values the type does not take.
    fn wrong(&self, package: &str, file: &File) -> Vec<String> {
        let mut wrong = self.problems(file);
        if wrong.is_empty() {
            let decode = |name: &str, row: &serde_json::Map<String, serde_json::Value>| {
                // Another version of a crate that had the type can be linked.
                let mut all = inventory::iter::<crate::item::ItemRegistration>.into_iter();
                let one = all.find(|one| {
                    let of = one.crate_name.split("::").next();
                    one.entity_type == name && of == Some(&*package.replace('-', "_"))
                })?;
                let read = (one.parse)(serde_json::Value::Object(row.clone()));
                Some(read.map(drop).map_err(|error| error.to_string()))
            };
            wrong = misread(package, file, self, &others(package), &decode);
        }
        wrong
    }

    /// `file` with what changed since `last`, or since what it says was
    /// released when it goes on from there.
    pub fn record(&self, file: &File, last: Option<&File>) -> Result<File, Vec<String>> {
        let version = Version::parse(&self.version);
        let mut base = file.closed();
        if let Some(last) = last.filter(|last| !base.goes_on_from(last)) {
            base = last.clone();
        }
        let Some(newest) = base.sections.keys().next_back().copied() else {
            // Builds from before the file may have written rows of these
            // shapes, so the first major is never open.
            let first = Section {
                state: State::Released(FIRST.to_owned()),
                ..self.since(&base)?
            };
            let major = file.starts_at.unwrap_or_else(|| version.major.max(1));
            return Ok(File {
                starts_at: None,
                takes_zero: file.starts_at.is_none() && version.major == 0,
                sections: BTreeMap::from([(At::major(major), first)]),
            });
        };
        let left_out = file
            .open()
            .and_then(|(_, open)| open.stored.keys().find(|name| self.is_left_out(name)));
        if let Some(name) = left_out {
            if file.goes_on_from(&base) && self.since(file)?.is_empty() {
                return Ok(file.clone());
            }
            return Err(vec![format!(
                "{name} changed since the last release, and this build does not define it. Write \
                 the file in a build that does"
            )]);
        }
        let section = self.since(&base)?;
        if !section.is_empty() {
            let at = if section.only_adds_to(&base) {
                At {
                    added: newest.added.saturating_add(1),
                    ..newest
                }
            } else {
                At::major(version.major_after(newest.major))
            };
            let state = State::Open;
            base.sections.insert(at, Section { state, ..section });
        }
        Ok(base)
    }

    /// `file` as the release `version` has it. What is open is closed, unless
    /// the release is a canary. `last` is the release before it, and `None`
    /// when there is none.
    ///
    /// Every release goes through here, wherever its commit ends up. So it
    /// asks what the last release has, and never whether this file knows of
    /// that release.
    ///
    /// # Errors
    ///
    /// Says what must be put right before there is a release.
    pub fn release(
        &self,
        file: &File,
        last: Option<&Last>,
        version: &str,
    ) -> Result<File, Vec<String>> {
        let wrong = self.problems(file);
        if !wrong.is_empty() {
            return Err(wrong);
        }
        let mut released = file.clone();
        if let Some(last) = last {
            if let Some(then) = &last.file {
                if !file.goes_on_from(then) {
                    return Err(vec![format!(
                        "stored-types.txt does not go on from that of {tag}, so a type that is \
                         released changed, or is recorded otherwise. Run: MYKO_STORED_TYPES=write \
                         {last}={tag} cargo test --test stored_types. It records what changed \
                         since, and names the readers that are missing",
                        tag = last.tag,
                        last = release::LAST,
                    )]);
                }
                // The same types, and the seals that the release gave them.
                released.sections.extend(then.sections.clone());
            }
            let known = last.file.as_ref().map_or(1, |then| then.sections.len());
            let mut new = released.sections.keys().skip(known).peekable();
            if last.is_behind && new.peek().is_some() {
                return Err(vec![format!(
                    "a stored type changed or is new since {}, and a later release than {version} \
                     is out, which does not know of it. Make the change in a release after that one",
                    last.tag
                )]);
            }
            let is_change = new.any(|at| at.is_major());
            if is_change && !Version::parse(&last.version).breaks_as(version) {
                return Err(vec![format!(
                    "a stored type changed since {}, and {version} is no breaking release. A \
                     build of {} holds the rows of this one. Release it as a breaking change, \
                     with `!` in the header of a commit",
                    last.tag, last.tag
                )]);
            }
        }
        // The types of a canary can still change, so it closes nothing.
        if !release::is_canary(version)
            && let Some(mut newest) = released.sections.last_entry()
            && newest.get().state == State::Open
        {
            newest.get_mut().state = State::Released(format!("in {version}"));
        }
        Ok(released)
    }
}

/// What a crate's version says of the releases around it.
struct Version {
    major: u32,
    minor: u32,
    is_early: bool,
}

impl Version {
    fn parse(text: &str) -> Self {
        let plain = text.split(['-', '+']).next().unwrap_or(text);
        let mut numbers = plain.split('.').map(|part| part.parse().unwrap_or(0));
        let mut next = || numbers.next().unwrap_or(0);
        Self {
            major: next(),
            minor: next(),
            is_early: release::is_canary(text),
        }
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

    /// Whether the release `now` tells who has this one that it is a breaking
    /// one.
    fn breaks_as(&self, now: &str) -> bool {
        let now = Self::parse(now);
        if self.major > 0 {
            now.major > self.major
        } else {
            now.major > 0 || now.minor > self.minor
        }
    }
}

/// What the release check has to know of a crate.
fn made_of<'a>(package: &'a str, directory: &'a str, code: &'a Code) -> Crate<'a> {
    let from = code
        .items
        .iter()
        .flat_map(|item| item.was)
        .filter_map(|was| Some(was.moved.as_ref()?.package));
    Crate {
        package,
        directory,
        types: code.stored.keys().map(String::as_str).collect(),
        takes_from: from.collect(),
    }
}

/// Checks the file in `directory` against the types of `package`.
///
/// With `MYKO_STORED_TYPES=write` it records what changed first, and with
/// `release` it compares the file with the last release and closes the newest
/// major.
///
/// It also reads rows of every shape that the file has, so it finds a reader
/// whose values the type does not take.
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
    let strange = unnamed(&code, &file, &others(package));
    let told = |wrong: Vec<String>| listed(package, &wrong);
    let asked = std::env::var(ENV).unwrap_or_default();
    let made = match asked.as_str() {
        "write" if !strange.is_empty() => Err(strange),
        "" => Ok(None),
        "write" => release::before_this(&made_of(package, directory, &code))
            .and_then(|last| code.record(&file, last.and_then(|last| last.file).as_ref()))
            .map(Some),
        "release" => release::asked(&made_of(package, directory, &code))
            .and_then(|(version, last)| code.release(&file, last.as_ref(), &version))
            .map(Some),
        _ => Err(vec![format!(
            "{ENV} is {asked}, and it can be `write` or `release`"
        )]),
    };
    if let Some(made) = made.map_err(told)? {
        file = made;
    }
    let wrong = code.wrong(package, &file);
    // What an author wrote is there while they add the readers. A release that
    // is refused leaves the file as it was.
    let now = file.to_string();
    if now != text && (asked == "write" || asked == "release" && wrong.is_empty()) {
        std::fs::write(&path, now).map_err(failed)?;
    }
    if wrong.is_empty() {
        Ok(())
    } else {
        Err(told(wrong))
    }
}

/// The files of the other crates that this program links.
fn others(package: &str) -> BTreeMap<&'static str, File> {
    inventory::iter::<StoredTypes>
        .into_iter()
        .filter(|other| other.package != package)
        .filter_map(|other| Some((other.package, File::parse(other.text).ok()?)))
        .collect()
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
