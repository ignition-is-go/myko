//! What this program reads of older rows: the readers of each linked crate,
//! put in the order of its majors.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use serde_json::{Map, Value};

use super::{
    Reads, StoredItem, StoredTypes, Was,
    check::Code,
    file::{File, Recorded, moved},
};

/// Every recorded shape of `name` and of the names it took later, the oldest
/// first, each with the name it was recorded under.
fn sequence<'a>(file: &'a File, name: &'a str) -> Vec<(&'a str, Recorded<'a>)> {
    let renamed = file.renamed();
    let mut found = Vec::new();
    let mut names = BTreeSet::new();
    let mut next = Some(name);
    while let Some(name) = next.filter(|name| names.insert(*name)) {
        found.extend(file.history(name).into_iter().map(|one| (name, one)));
        next = renamed.get(name).copied();
    }
    found
}

/// The name that `name` has in the newest major.
fn latest<'a>(file: &'a File, name: &'a str) -> &'a str {
    sequence(file, name).last().map_or(name, |(name, _)| *name)
}

/// The readers of each name that rows of the crate can be under.
fn readers(file: &File, code: &Code) -> BTreeMap<String, &'static [Reads]> {
    let live = code
        .items
        .iter()
        .map(|item| (item.entity_type, item.reads))
        .collect::<BTreeMap<_, _>>();
    let gone = code
        .gone
        .iter()
        .map(|gone| (gone.name, gone.reads))
        .collect::<BTreeMap<_, _>>();
    file.sections
        .values()
        .flat_map(|section| section.stored.keys())
        .filter_map(|name| {
            let last = latest(file, name);
            let reads = live.get(last).or_else(|| gone.get(last))?;
            Some((name.clone(), *reads))
        })
        .collect()
}

/// Each reader that is missing, and each that reads no change.
pub(super) fn unread(file: &File, code: &Code) -> Vec<String> {
    let readers = readers(file, code);
    let mut needed: BTreeMap<&str, BTreeSet<u32>> = BTreeMap::new();
    let mut wrong = Vec::new();
    let names: BTreeSet<&str> = file
        .sections
        .values()
        .flat_map(|section| section.stored.keys().map(String::as_str))
        .collect();
    for name in names {
        let sequence = sequence(file, name);
        // Each step is looked at under the name it starts from.
        for ((from, before), (to, after)) in sequence.iter().zip(sequence.iter().skip(1)) {
            if *from != name || before.shape().is_same_as(&after.shape()) {
                continue;
            }
            for (alias, of) in before.entry.def.aliases() {
                // A row keeps the name it was written with, and a reader
                // cannot give a field another one.
                if !lacks(after, of) && lacks(after, alias) {
                    wrong.push(format!(
                        "{to} does not read its field {of} from {alias} any more, and rows may \
                         still have it under that name. Keep the alias"
                    ));
                }
            }
            for field in after.entry.def.needed() {
                let aliases = after.entry.def.aliases();
                let is_there = std::iter::once(field)
                    .chain(
                        aliases
                            .filter(|(_, of)| *of == field)
                            .map(|(alias, _)| alias),
                    )
                    .any(|name| !lacks(before, name));
                if !is_there {
                    wrong.push(format!(
                        "{to} has the field {field} since major {}, and the older rows have no \
                         value for it. Give it a default, or make it optional",
                        after.major
                    ));
                }
            }
            let last = latest(file, name);
            let is_known = readers
                .get(name)
                .is_some_and(|reads| reads.iter().any(|one| one.from == before.major));
            if needed.entry(last).or_default().insert(before.major) && !is_known {
                let is_live = code.items.iter().any(|item| item.entity_type == last);
                let place = if is_live {
                    format!("`#[myko_item(reads({} = ...))]` on {last}", before.major)
                } else {
                    format!(
                        "`stored_types!(gone(\"{last}\", reads({} = ...)))`",
                        before.major
                    )
                };
                let without: Vec<_> = before
                    .entry
                    .def
                    .fields()
                    .into_iter()
                    .flatten()
                    .filter(|field| lacks(after, field))
                    .collect();
                let without = if without.is_empty() {
                    String::new()
                } else {
                    format!(
                        ". The rows lose what they have in {}. If a field only has another name \
                         now, give it the old one as a serde alias",
                        without.join(", ")
                    )
                };
                wrong.push(format!(
                    "{from} changed from major {} to {} ({to}), and nothing reads the older rows. \
                     Name a reader: {place}. `myko::stored::as_is` reads them as they are{without}",
                    before.major, after.major
                ));
            }
        }
    }
    let stated = code
        .items
        .iter()
        .map(|item| (item.entity_type, item.reads))
        .chain(code.gone.iter().map(|gone| (gone.name, gone.reads)));
    for (name, reads) in stated {
        for one in reads {
            if !needed
                .get(name)
                .is_some_and(|majors| majors.contains(&one.from))
            {
                wrong.push(format!(
                    "{name} names a reader for major {}, and no change starts there",
                    one.from
                ));
            }
        }
    }
    wrong
}

/// Where rows of a type can still be under a name it had before.
#[derive(Clone)]
pub struct Source {
    /// The crate and the name the rows are under.
    pub package: String,
    pub name: String,
    /// The type they are of now.
    pub now: &'static str,
    /// The first major of the other crate that does not define the type.
    /// `None` when the type was of the same crate.
    pub until: Option<u32>,
    was: Option<&'static Was>,
}

impl Source {
    /// The other crate that defined the type.
    #[must_use]
    pub fn moved_from(&self) -> Option<&'static str> {
        Some(self.was?.moved.as_ref()?.package)
    }
}

/// Nothing reads a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unread;

/// What this program knows of the stored types of one crate it links.
pub struct Linked {
    major: Option<u32>,
    problems: Vec<String>,
    file: File,
    readers: BTreeMap<String, &'static [Reads]>,
    items: Vec<&'static StoredItem>,
}

impl Linked {
    fn of(text: &'static StoredTypes) -> Self {
        let code = Code::of(text);
        let (file, problems) = match File::parse(text.text) {
            Ok(file) => {
                let problems = code.problems(&file);
                (file, problems)
            }
            Err(error) => (File::default(), vec![error]),
        };
        Self::new(file, &code, problems)
    }

    pub(super) fn new(file: File, code: &Code, problems: Vec<String>) -> Self {
        Self {
            major: file.major(),
            problems,
            readers: readers(&file, code),
            file,
            items: code.items.clone(),
        }
    }

    /// The major this program writes the crate's rows at. `None` when the
    /// file states none.
    #[must_use]
    pub const fn major(&self) -> Option<u32> {
        self.major
    }

    /// Why the file does not say how each row is read. A store writes no row
    /// of the crate while there is a reason, because it would put a wrong
    /// major on it.
    #[must_use]
    pub fn problems(&self) -> &[String] {
        &self.problems
    }

    /// `major` as the file counts it.
    fn counted(&self, major: u32) -> u32 {
        match self.file.first() {
            Some(first) if major == 0 && self.file.takes_zero => first,
            _ => major,
        }
    }

    /// The reader for the step from `major` to the next, and the shape it
    /// gives. `None` when the shape stays as it is.
    ///
    /// # Errors
    ///
    /// Returns an error when nothing says how the step is read.
    fn step(&self, name: &str, major: u32) -> Result<Option<(Reads, Recorded<'_>)>, Unread> {
        let first = self.file.first().ok_or(Unread)?;
        if major < first {
            return if major == 0 && self.file.takes_zero {
                Ok(None)
            } else {
                Err(Unread)
            };
        }
        let history = self.file.history(name);
        let Some(at) = history
            .iter()
            .position(|one| one.major == major.saturating_add(1))
        else {
            return Ok(None);
        };
        let after = history.get(at).ok_or(Unread)?;
        let before = at
            .checked_sub(1)
            .and_then(|at| history.get(at))
            .ok_or(Unread)?;
        if before.shape().is_same_as(&after.shape()) {
            return Ok(None);
        }
        Ok(Some((self.reader(name, before.major)?, *after)))
    }

    fn reader(&self, name: &str, from: u32) -> Result<Reads, Unread> {
        self.readers
            .get(name)
            .and_then(|reads| reads.iter().find(|one| one.from == from))
            .copied()
            .ok_or(Unread)
    }

    /// Every major below the current one that rows can be read from.
    #[must_use]
    pub fn older(&self) -> std::ops::Range<u32> {
        let first = if self.file.takes_zero {
            Some(0)
        } else {
            self.file.first()
        };
        first.unwrap_or_default()..self.major.unwrap_or_default()
    }

    /// The value of one field of a row of `name`, as the major after `major`
    /// has it. `None` when that one has no such field.
    ///
    /// # Errors
    ///
    /// Returns an error when nothing reads it.
    pub fn read(
        &self,
        name: &str,
        major: u32,
        field: &str,
        value: &[u8],
    ) -> Result<Option<Vec<u8>>, Unread> {
        match self.step(name, major)? {
            None => Ok(Some(value.to_vec())),
            Some((_, after)) if lacks(&after, field) => Ok(None),
            Some((reads, _)) => apply(reads, field, value).map(Some).ok_or(Unread),
        }
    }

    /// A whole row of `name`, a type of this crate, written at `major`.
    fn read_row(&self, name: &str, major: u32, row: Row) -> Result<Row, String> {
        let newest = self.major.unwrap_or_default();
        if major > newest {
            return Err(format!(
                "the row of {name} is at major {major}, and this build reads up to {newest}"
            ));
        }
        let read_field = |(field, value): (String, Value)| {
            let mut value = value.to_string().into_bytes();
            for at in major..newest {
                match self.read(name, at, &field, &value) {
                    Ok(Some(next)) => value = next,
                    Ok(None) => return None,
                    Err(Unread) => {
                        return Some(Err(format!("nothing reads field {field} of {name}@{at}")));
                    }
                }
            }
            Some(json(&value).map(|value| (field, value)))
        };
        row.into_iter().filter_map(read_field).collect()
    }

    /// Where rows of this crate's types can be under an earlier name.
    #[must_use]
    pub fn sources(&self, package: &str) -> Vec<Source> {
        let mut found = Vec::new();
        for item in &self.items {
            let earlier = self.file.names_of(item.entity_type);
            found.extend(
                earlier
                    .into_iter()
                    .filter(|name| *name != item.entity_type)
                    .map(|name| Source {
                        package: package.to_owned(),
                        name: name.to_owned(),
                        now: item.entity_type,
                        until: None,
                        was: None,
                    }),
            );
            found.extend(item.was.iter().filter_map(|was| {
                let from = was.moved?;
                Some(Source {
                    package: from.package.to_owned(),
                    name: was.name.to_owned(),
                    now: item.entity_type,
                    until: Some(from.until),
                    was: Some(was),
                })
            }));
        }
        found
    }

    /// The oldest major that rows under `source` are read from.
    fn first_of(&self, source: &Source) -> u32 {
        let there = source.was.and_then(|was| was.moved);
        let first = there.map_or_else(
            || self.file.history(&source.name).first().map(|one| one.major),
            |from| from.reads.iter().map(|one| one.from).min(),
        );
        first.unwrap_or_default()
    }

    /// The value of one field of a row under `source`, written at `major` of
    /// the crate it is under, as this program reads the type now. `None` when
    /// the type has no such field any more.
    ///
    /// # Errors
    ///
    /// Says what nothing reads.
    pub fn bring(
        &self,
        source: &Source,
        major: u32,
        field: &str,
        value: &[u8],
    ) -> Result<Option<Vec<u8>>, String> {
        let unread = |at: u32| {
            format!(
                "nothing reads field {field} of {}/{}@{at} as {}",
                source.package, source.name, source.now
            )
        };
        let mut value = value.to_vec();
        let steps: Vec<(&str, Recorded<'_>)>;
        if let Some((was, from)) = source.was.and_then(|was| Some((was, was.moved.as_ref()?))) {
            let mut chain: Vec<Reads> = from.reads.to_vec();
            chain.sort_by_key(|one| one.from);
            let start = chain
                .iter()
                .rposition(|one| one.from <= major)
                .ok_or_else(|| unread(major))?;
            for reads in chain.into_iter().skip(start) {
                value = apply(reads, field, &value).ok_or_else(|| unread(reads.from))?;
            }
            let text = moved(was.name, from);
            let taken = self.file.moved_to(source.now).get(text.as_str()).copied();
            let taken = taken.ok_or_else(|| unread(major))?;
            steps = self
                .file
                .names_of(source.now)
                .into_iter()
                .map(|name| sequence(&self.file, name))
                .find_map(|all| {
                    let at = all.iter().position(|(_, one)| {
                        one.major == taken && one.entry.was.contains(text.as_str())
                    })?;
                    Some(all.into_iter().skip(at).collect())
                })
                .ok_or_else(|| unread(major))?;
            if steps.first().is_some_and(|(_, first)| lacks(first, field)) {
                return Ok(None);
            }
        } else {
            let all = sequence(&self.file, &source.name);
            let at = all
                .iter()
                .rposition(|(name, one)| *name == source.name && one.major <= self.counted(major))
                .ok_or_else(|| unread(major))?;
            steps = all.into_iter().skip(at).collect();
        }
        for ((name, before), (_, after)) in steps.iter().zip(steps.iter().skip(1)) {
            if before.shape().is_same_as(&after.shape()) {
                continue;
            }
            if lacks(after, field) {
                return Ok(None);
            }
            let reads = self
                .reader(name, before.major)
                .map_err(|Unread| unread(before.major))?;
            value = apply(reads, field, &value).ok_or_else(|| unread(before.major))?;
        }
        Ok(Some(value))
    }
}

/// Whether a type has no field of this name in one shape. A type that takes
/// in the fields of another may have any.
fn lacks(shape: &Recorded<'_>, field: &str) -> bool {
    shape
        .entry
        .def
        .fields()
        .is_some_and(|fields| !fields.contains(field))
}

fn apply(reads: Reads, field: &str, value: &[u8]) -> Option<Vec<u8>> {
    let read = (reads.read)(field, serde_json::from_slice(value).ok()?)?;
    serde_json::to_vec(&read).ok()
}

type Row = Map<String, Value>;

fn json(value: &[u8]) -> Result<Value, String> {
    serde_json::from_slice(value).map_err(|error| error.to_string())
}

/// Each earlier name of a linked type, with the crate that defines it now.
pub fn sources() -> impl Iterator<Item = (&'static str, Source)> {
    linked().iter().flat_map(|(package, linked)| {
        linked
            .sources(package)
            .into_iter()
            .map(move |source| (*package, source))
    })
}

/// A row that was taken out of a store, as an export has it, through the same
/// readers as the rows in one. Answers with the name of its type now.
///
/// `written` is the crate that defined the type and the major the row is at.
/// An export from before crates recorded their shapes does not say. Its rows
/// are read as the first shape that is recorded. A row of a type that no
/// linked crate records is returned as it is.
///
/// # Errors
///
/// Says what nothing reads.
pub fn read_row(
    written: Option<(&str, u32)>,
    name: &str,
    row: Row,
) -> Result<(String, Row), String> {
    let moved = sources().find(|(_, source)| {
        source.name == name && written.is_none_or(|(package, _)| package == source.package)
    });
    if let Some((package, source)) = moved
        && let Some(linked) = linked().get(package)
    {
        let major = written.map_or_else(|| linked.first_of(&source), |(_, major)| major);
        let mut read = Row::new();
        for (field, value) in row {
            if let Some(value) =
                linked.bring(&source, major, &field, value.to_string().as_bytes())?
            {
                read.insert(field, json(&value)?);
            }
        }
        return Ok((source.now.to_owned(), read));
    }
    let here = linked().iter().find(|(package, linked)| {
        written.is_none_or(|(by, _)| by == **package) && !linked.file.history(name).is_empty()
    });
    let Some((_, linked)) = here else {
        return Ok((name.to_owned(), row));
    };
    let major = written.map_or_else(
        || linked.file.history(name).first().map_or(0, |one| one.major),
        |(_, major)| major,
    );
    Ok((name.to_owned(), linked.read_row(name, major, row)?))
}

/// Every linked crate that states its stored types.
///
/// Everything that asks which major a build writes or reads takes it from
/// here.
pub fn linked() -> &'static BTreeMap<&'static str, Linked> {
    static LINKED: OnceLock<BTreeMap<&'static str, Linked>> = OnceLock::new();
    LINKED.get_or_init(|| {
        let mut linked: BTreeMap<&'static str, Linked> = BTreeMap::new();
        for text in inventory::iter::<StoredTypes> {
            let mut one = Linked::of(text);
            if linked.contains_key(text.package) {
                one.problems
                    .push("two versions of the crate are linked".to_owned());
            }
            linked.insert(text.package, one);
        }
        linked
    })
}
