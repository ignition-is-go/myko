//! What this program reads of older rows: the readers of each linked crate,
//! put in the order of its majors.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::OnceLock,
};

use serde_json::{Map, Value};

use super::{
    MovedFrom, ReadField, Reads, ReadsThere, StoredItem, StoredTypes, Was,
    check::Code,
    file::{File, Recorded, moved},
    form::Form,
};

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
            let last = file.latest(name);
            let reads = live.get(last).or_else(|| gone.get(last))?;
            Some((name.clone(), *reads))
        })
        .collect()
}

/// What rows of the shape `before` have or lack that `after` cannot do with,
/// whatever their readers do. A reader gives no field another name, and is not
/// asked for one that a row does not have.
fn misfits(before: &Recorded<'_>, to: &str, after: &Recorded<'_>) -> Vec<String> {
    let mut wrong = Vec::new();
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
    wrong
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
        for before in file.history(name) {
            // Each step is looked at under the name it starts from.
            let line = file.line(name, before.major);
            let Some((to, after)) = line.get(1) else {
                continue;
            };
            if before.shape().is_same_as(&after.shape()) {
                continue;
            }
            wrong.extend(misfits(&before, to, after));
            let last = file.latest(name);
            if code.is_left_out(last) {
                continue;
            }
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
                    "{name} changed from major {} to {} ({to}), and nothing reads the older rows. \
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
    /// The rows of `now` that are under `name` in its own crate.
    pub(super) fn here(package: &str, name: &str, now: &'static str) -> Self {
        Self {
            package: package.to_owned(),
            name: name.to_owned(),
            now,
            until: None,
            was: None,
        }
    }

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

    /// The form that a row under `name` has at `major`, as the file states it,
    /// also when its type had another name by then. For a type that is first
    /// recorded after `major` it is that record: only a build that no release
    /// has can have written such a row.
    #[must_use]
    pub fn form(&self, name: &str, major: u32) -> Option<Form> {
        let major = self.counted(major);
        let line = self.file.line(name, major);
        let of_line = line.iter().take_while(|(_, one)| one.major <= major).last();
        let recorded = of_line
            .map(|(_, one)| *one)
            .or_else(|| self.file.history(name).into_iter().next())?;
        Some(Form::of(name, &recorded))
    }

    /// The types that this program defines of the crate.
    pub fn types(&self) -> impl Iterator<Item = &'static str> {
        self.items.iter().map(|item| item.entity_type)
    }

    /// Whether any major records a type of this name. One that none does is of
    /// a newer build.
    #[must_use]
    pub fn knows(&self, name: &str) -> bool {
        !self.file.history(name).is_empty()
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

    /// What a row of `name` goes through from `major` to the next. It is
    /// empty when the shape stays as it is. A type that had another name for a
    /// time went through the shapes it had there.
    ///
    /// # Errors
    ///
    /// Returns an error when nothing says how the step is read.
    fn step(&self, name: &str, major: u32) -> Result<Vec<Hop<'_>>, Unread> {
        let first = self.file.first().ok_or(Unread)?;
        if major < first {
            return if major == 0 && self.file.takes_zero {
                Ok(Vec::new())
            } else {
                Err(Unread)
            };
        }
        let to = major.saturating_add(1);
        let is_recorded = |one: &Recorded<'_>| one.major == to;
        if !self.file.history(name).iter().any(is_recorded) {
            return Ok(Vec::new());
        }
        let mut line = self.file.line(name, major);
        if line.is_empty() {
            // The type is recorded from here on, so nothing changed yet.
            return Ok(Vec::new());
        }
        let end = line
            .iter()
            .position(|(_, one)| one.major == to)
            .ok_or(Unread)?;
        line.truncate(end.saturating_add(1));
        self.hops(&line)
    }

    /// The reader of each change along `line`.
    fn hops<'a>(&self, line: &[(&str, Recorded<'a>)]) -> Result<Vec<Hop<'a>>, Unread> {
        line.iter()
            .zip(line.iter().skip(1))
            .filter(|((_, before), (_, after))| !before.shape().is_same_as(&after.shape()))
            .map(|((name, before), (_, after))| {
                Ok(Hop {
                    reads: self.reader(name, before.major)?,
                    after: *after,
                })
            })
            .collect()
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
        through(&self.step(name, major)?, field, value.to_vec()).ok_or(Unread)
    }

    /// Whether the rows of `name` were under another name, here or in another
    /// crate, before this major. `None` when they never were. A change from
    /// before it is under that other name.
    #[must_use]
    pub fn named_since(&self, name: &str) -> Option<u32> {
        let renamed = self
            .file
            .sections
            .iter()
            .filter(|(_, section)| section.renamed().any(|(_, new)| new == name))
            .map(|(at, _)| at.major);
        renamed.chain(self.file.moved_to(name).into_values()).max()
    }

    /// The major at which the type took the rows of `source`. A removal under
    /// its name from then on is of a row that it had.
    #[must_use]
    pub fn took(&self, source: &Source) -> Option<u32> {
        if let Some((was, from)) = source.was.and_then(|was| Some((was, was.moved.as_ref()?))) {
            let text = moved(was.name, from);
            return self.file.moved_to(source.now).get(text.as_str()).copied();
        }
        let first = self.file.history(&source.name).first()?.major;
        let line = self.file.line(&source.name, first);
        line.iter()
            .zip(line.iter().skip(1))
            .filter(|((before, _), (after, _))| before != after)
            .map(|(_, (_, record))| record.major)
            .next_back()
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
                    .map(|name| Source::here(package, name, item.entity_type)),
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
        let line = if let Some((was, from)) =
            source.was.and_then(|was| Some((was, was.moved.as_ref()?)))
        {
            // A build that raised the package past the type wrote its rows
            // again as they were.
            let major = major.min(from.until.saturating_sub(1));
            let start = from
                .reads
                .iter()
                .position(|one| (one.from..=one.to).contains(&major))
                .ok_or_else(|| unread(major))?;
            for one in from.reads.iter().skip(start) {
                value = apply(one.read, field, &value).ok_or_else(|| unread(one.from))?;
            }
            let text = moved(was.name, from);
            let taken = self.took(source).ok_or_else(|| unread(major))?;
            let line = self
                .file
                .names_of(source.now)
                .into_iter()
                .filter_map(|name| Some((name, self.file.record_at(name, taken)?)))
                .find(|(_, one)| one.major == taken && one.entry.was.contains(text.as_str()))
                .map(|(name, _)| self.file.line(name, taken))
                .ok_or_else(|| unread(major))?;
            if line.first().is_some_and(|(_, first)| lacks(first, field)) {
                return Ok(None);
            }
            line
        } else {
            self.file.line(&source.name, self.counted(major))
        };
        let Some((_, first)) = line.first() else {
            return Err(unread(major));
        };
        let hops = self.hops(&line).map_err(|Unread| unread(first.major))?;
        through(&hops, field, value).ok_or_else(|| unread(first.major))
    }
}

/// One change of a shape: what reads the values before it, and the shape after.
struct Hop<'a> {
    reads: Reads,
    after: Recorded<'a>,
}

/// `value` after each of `hops`. The inner `None` says that a shape on the way
/// has no such field, and the outer one that a reader refused the value.
#[allow(clippy::option_option, reason = "the two say different things")]
fn through(hops: &[Hop<'_>], field: &str, mut value: Vec<u8>) -> Option<Option<Vec<u8>>> {
    for Hop { reads, after } in hops {
        if lacks(after, field) {
            return Some(None);
        }
        value = apply(reads.read, field, &value)?;
    }
    Some(Some(value))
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

fn apply(read: ReadField, field: &str, value: &[u8]) -> Option<Vec<u8>> {
    let read = read(field, serde_json::from_slice(value).ok()?)?;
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
        for (package, why) in at_odds(&linked) {
            if let Some(one) = linked.get_mut(package) {
                one.problems.push(why);
            }
        }
        linked
    })
}

/// What linked crates say of types that moved between them and that cannot
/// all be so, with the crate that says it.
pub(super) fn at_odds(linked: &BTreeMap<&'static str, Linked>) -> Vec<(&'static str, String)> {
    let mut wrong = Vec::new();
    let mut heirs: BTreeMap<(String, String), (&'static str, &'static str)> = BTreeMap::new();
    for (package, one) in linked {
        for source in one.sources(package) {
            let from = (source.package.clone(), source.name.clone());
            if let Some((other, now)) = heirs.insert(from, (package, source.now)) {
                let why = format!(
                    "{package}/{} and {other}/{now} both take the rows of {}/{}",
                    source.now, source.package, source.name
                );
                wrong.extend([(*package, why.clone()), (other, why)]);
            }
            let Some(moved) = source.was.and_then(|was| was.moved.as_ref()) else {
                continue;
            };
            let there = linked.get(moved.package).map(|one| &one.file);
            wrong.extend(
                there
                    .and_then(|file| unlike(moved, &source.name, file))
                    .map(|why| (*package, why)),
            );
        }
    }
    wrong
}

/// Why what `moved` says is not what the crate that had the type recorded.
pub(super) fn unlike(moved: &MovedFrom, name: &str, there: &File) -> Option<String> {
    let history = there.history(name);
    if history.is_empty() {
        return Some(format!("{} records no type {name}", moved.package));
    }
    let ended = there
        .sections
        .iter()
        .rfind(|(_, section)| section.ended().any(|ended| ended == name))
        .map(|(at, _)| at.major);
    if let Some(ended) = ended.filter(|ended| *ended != moved.until) {
        return Some(format!(
            "{} has no {name} from major {ended} on, and `until` says {}",
            moved.package, moved.until
        ));
    }
    let newest = there.major().filter(|_| ended.is_none());
    if let Some(newest) = newest.filter(|newest| *newest >= moved.until) {
        return Some(format!(
            "{} still has {name} at major {newest}, and `until` says {}. It is the first major \
             without the type",
            moved.package, moved.until
        ));
    }
    let mixed = moved.reads.iter().find_map(|reads| {
        let ReadsThere { from, to, .. } = reads;
        let before = there.record_at(name, *from)?;
        history
            .iter()
            .find(|one| {
                (*from..=*to).contains(&one.major) && !before.shape().is_same_as(&one.shape())
            })
            .map(|one| (from, to, one.major))
    });
    let (from, to, changed) = mixed?;
    Some(format!(
        "one reader takes majors {from} to {to} of {}/{name}, and the type changed there at \
         {changed}. Name a reader from {changed} on",
        moved.package
    ))
}
