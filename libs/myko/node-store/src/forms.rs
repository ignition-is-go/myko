//! The form that the rows of each type were written in.
//!
//! An entry names the major of its type. Until a release has that major, two
//! builds can give it two forms, and the entry does not say which one it has.
//! So the store notes the form of each type when a build first writes it here,
//! with the number of the entry it counts from. A build with another form of
//! the same major then finds out which rows it reads exactly. The others are
//! kept: they stay in the journal as they are, the server does not get them,
//! and a write to them is refused. Every other row of the type goes on, and so
//! do new ones.
//!
//! What it is to read a row exactly is in `core/stored/form.rs` of `myko`.
//!
//! | The rows | The store |
//! | --- | --- |
//! | of the form this build has | reads them, and looks at none |
//! | of another form | looks at each one at every start |
//! | from before this store took notes | takes them to be of the form this build has, looks at each one once, and says which lose a value |
//! | of another node | looks at each one at every start. It has no note of their form, so it keeps those with a value that this build does not read |
//!
//! The note is not an entry, because it says nothing to another node. It is
//! in the journal, so it is stored in one commit with what waits, before any
//! entry in the new form.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko::stored::{self, Again, Between, Form, Linked};
use myko_entry::{ChainId, Root, Sequence, Signer, Subject, TypeName};
use myko_journal::{Journal, Note, NoteEdit};
use myko_node::{LevelReading, Node, OWNER_NOTE, PlainType};
use serde_json::{Map, Value};

use crate::{
    folder::StartError,
    grouped::Shared,
    levels::{HeldPackages, stopped},
    moves,
    rows::Row,
};

/// The entries from one number on that name `major` are in `form`, up to the
/// next era of that major.
#[derive(Clone)]
struct Era {
    from: u64,
    major: u32,
    form: Arc<Form>,
}

impl Era {
    fn new(from: u64, major: u32, form: Form) -> Self {
        Self {
            from,
            major,
            form: Arc::new(form),
        }
    }
}

/// An [`Era`] as the note has it: its number, its major and its form.
type Noted = (u64, u32, String);

/// What this store noted of each type.
#[derive(Clone, Default)]
pub struct Forms {
    noted: BTreeMap<PlainType, Vec<Era>>,
    /// The types some of whose rows can be in a form that this build does not
    /// have.
    mixed: BTreeSet<PlainType>,
}

/// The rows that a store keeps back one by one.
#[derive(Default)]
pub struct Kept {
    rows: BTreeMap<PlainType, KeptType>,
    /// Those that are loaded without a value they have. They are from before
    /// the store took notes.
    lost: BTreeMap<PlainType, KeptType>,
}

#[derive(Default)]
struct KeptType {
    ids: BTreeSet<Arc<str>>,
    /// Each reason, with the rows it is of.
    why: BTreeMap<String, u64>,
}

/// Why the rows of a type are looked at one by one.
#[derive(Default)]
struct Suspect<'a> {
    /// The eras whose form is not the one this build has of their major.
    eras: Vec<(&'a Era, Form)>,
    /// Whether the store has no note of the type.
    is_new: bool,
}

const PREFIX: &str = "form/";

fn name_of((package, name): &PlainType) -> Vec<u8> {
    let mut bytes = vec![OWNER_NOTE];
    bytes.extend_from_slice(format!("{PREFIX}{package}/{name}").as_bytes());
    bytes
}

fn type_of(name: &[u8]) -> Option<PlainType> {
    let text = std::str::from_utf8(name.strip_prefix(&[OWNER_NOTE])?).ok()?;
    let (package, name) = text.strip_prefix(PREFIX)?.rsplit_once('/')?;
    Some((package.into(), name.into()))
}

fn plain(ty: &TypeName) -> PlainType {
    (Arc::clone(&ty.package), Arc::clone(&ty.name))
}

impl Forms {
    /// What the journal has.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails or a note does not read.
    pub fn load<J: Journal>(journal: &Shared<J>) -> Result<Self, StartError> {
        let mut all = BTreeMap::new();
        for note in journal.notes()? {
            let Some(ty) = type_of(&note.name) else {
                continue;
            };
            let bad = |error: String| {
                StartError::Level(format!(
                    "the note of the form of {}/{} does not read: {error}",
                    ty.0, ty.1
                ))
            };
            let noted: Vec<Noted> =
                serde_json::from_slice(&note.value).map_err(|error| bad(error.to_string()))?;
            let mut eras = Vec::new();
            for (from, major, form) in noted {
                eras.push(Era::new(from, major, Form::parse(&form).map_err(bad)?));
            }
            all.insert(ty, eras);
        }
        Ok(Self {
            noted: all,
            mixed: BTreeSet::new(),
        })
    }

    /// The form that entry `number` has, when it names `major` of the type.
    /// `None` when the store has no note of it.
    fn at(&self, ty: &PlainType, number: u64, major: u32) -> Option<&Era> {
        let mut eras = self.noted.get(ty)?.iter().rev();
        eras.find(|era| era.major == major && era.from <= number)
    }

    /// Whether some row of the type can be in a form that this build does not
    /// have. It is known once the store has begun.
    pub fn has_others(&self, package: &str, name: &str) -> bool {
        !self.mixed.is_empty() && self.mixed.contains(&(package.into(), name.into()))
    }

    fn others(&self, linked: &Linked, ty: &PlainType, level: u32) -> Vec<(&Era, Form)> {
        let eras = self.noted.get(ty).into_iter().flatten();
        eras.filter(|era| era.major <= level)
            .filter_map(|era| {
                let here = linked.form(&ty.1, era.major)?;
                Between::new(&era.form, &here)?;
                Some((era, here))
            })
            .collect()
    }

    /// Why this build does not read `row` exactly, a row of `package` and
    /// `name` as entry `number` left it, at `major`. `None` when it does.
    pub fn misread(
        &self,
        (package, name): (&str, &str),
        (number, major): (u64, u32),
        row: &Map<String, Value>,
    ) -> Option<String> {
        let ty: PlainType = (package.into(), name.into());
        let linked = stored::linked().get(package)?;
        let era = self.at(&ty, number, major)?;
        misread(linked, &ty, era, &linked.form(name, major)?, row)
    }

    /// Looks at the rows that can be in another form than this build has, and
    /// tells the node to leave those as they are that it does not read
    /// exactly.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is stopped.
    pub fn judge<J: Journal, S: Signer>(
        &self,
        node: &mut Node<Shared<J>, S>,
        root: Root,
    ) -> Result<Kept, StartError> {
        let kept = self.judged(node, root)?;
        node.know_forms(myko_node::Forms {
            left: kept.subjects(),
            ..myko_node::Forms::default()
        });
        Ok(kept)
    }

    fn judged<J: Journal, S: Signer>(
        &self,
        node: &Node<Shared<J>, S>,
        root: Root,
    ) -> Result<Kept, StartError> {
        let mut kept = Kept::default();
        let own = ChainId::of(&node.key(), &root);
        let has_others = node.journal().chains()?.iter().any(|chain| *chain != own);
        let mut levels: BTreeMap<Arc<str>, Option<u32>> = BTreeMap::new();
        let mut suspects: BTreeMap<PlainType, Option<Suspect<'_>>> = BTreeMap::new();
        for (ty, subject) in node.subjects(root)? {
            let Subject::Entity(id) = subject else {
                continue;
            };
            let Some(linked) = stored::linked().get(&*ty.package) else {
                continue;
            };
            let level = match levels.get(&ty.package) {
                Some(level) => *level,
                None => {
                    let level = match node.level(&root, &ty.package) {
                        LevelReading::At(level) => {
                            Some(level).filter(|level| Some(*level) <= linked.major())
                        }
                        LevelReading::Stopped => return Err(stopped(node)),
                        _ => None,
                    };
                    *levels.entry(Arc::clone(&ty.package)).or_insert(level)
                }
            };
            let Some(level) = level else {
                continue;
            };
            let key = plain(ty);
            let suspect = suspects.entry(key.clone()).or_insert_with(|| {
                let found = Suspect {
                    eras: self.others(linked, &key, level),
                    is_new: !self.noted.contains_key(&key),
                };
                let is_one = found.is_new || has_others || !found.eras.is_empty();
                (is_one && linked.knows(&key.1)).then_some(found)
            });
            let Some(suspect) = suspect else {
                continue;
            };
            let at = TypeName {
                major: level,
                ..ty.clone()
            };
            let changed = node.changed(root, &at, subject)?;
            let of_another_form = changed.own.and_then(|(number, major)| {
                let era = self.at(&key, number.get(), major)?;
                let mut eras = suspect.eras.iter();
                eras.find(|(other, _)| (other.from, other.major) == (era.from, era.major))
            });
            if of_another_form.is_none() && !changed.has_others && !suspect.is_new {
                continue;
            }
            let shown = Row::of(node.fields(root, &at, subject)?, level);
            if shown.is_empty() {
                continue;
            }
            let mut majors = BTreeSet::new();
            let mut row = Map::new();
            for (field, value, major) in shown.values() {
                majors.insert(major);
                // One that is no JSON is of a row that does not decode.
                if let Ok(value) = serde_json::from_slice(value) {
                    row.insert(field.to_owned(), value);
                }
            }
            if let Some((era, here)) = of_another_form {
                let why = if majors.iter().eq([&era.major]) {
                    misread(linked, &key, era, here, &row)
                } else {
                    Some("it has values of several majors".to_owned())
                };
                if let Some(why) = why {
                    kept.keep(&key, id, why);
                    continue;
                }
            }
            if !changed.has_others && !suspect.is_new {
                continue;
            }
            let Some(field) = unread(linked, &key, level, &row) else {
                continue;
            };
            if changed.has_others {
                let why = format!(
                    "another node wrote it, and this build does not read what it has in {field}"
                );
                kept.keep(&key, id, why);
            } else {
                let lost = kept.lost.entry(key).or_default();
                lost.add(
                    id,
                    format!("the build does not read what it has in {field}"),
                );
            }
        }
        Ok(kept)
    }

    /// Notes the form in which this build writes each type, before it writes
    /// one, and tells the node which values are in another. `next` is the
    /// number of the next entry.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn begin<J: Journal, S: Signer>(
        &mut self,
        node: &mut Node<Shared<J>, S>,
        root: Root,
        (packages, held): (&BTreeMap<&'static str, u32>, &HeldPackages),
        next: u64,
        kept: &Kept,
    ) -> Result<(), StartError> {
        let mut told = myko_node::Forms {
            left: kept.subjects(),
            ..myko_node::Forms::default()
        };
        let mut there: BTreeSet<PlainType> = BTreeSet::new();
        for (ty, _) in node.subjects(root)? {
            let is_known = there.contains(&plain(ty));
            if !is_known && packages.contains_key(&*ty.package) {
                there.insert(plain(ty));
            }
        }
        let mut noted: BTreeSet<PlainType> = BTreeSet::new();
        for (package, writes) in packages {
            let Some(linked) = stored::linked().get(package) else {
                continue;
            };
            if held.contains_key(package) {
                continue;
            }
            let level = match node.level(&root, package) {
                LevelReading::At(level) => Some(level),
                LevelReading::Stopped => return Err(stopped(node)),
                _ => None,
            };
            // Rows under a name that a type had before are migrated under it.
            let earlier = there
                .iter()
                .filter(|(of, name)| **of == **package && linked.knows(name));
            let types: BTreeSet<PlainType> = linked
                .types()
                .map(|name| (Arc::from(*package), Arc::from(name)))
                .chain(earlier.cloned())
                .collect();
            for ty in types {
                let Some(form) = linked.form(&ty.1, *writes) else {
                    continue;
                };
                if let Some(level) =
                    level.filter(|_| there.contains(&ty) && !self.noted.contains_key(&ty))
                    && let Some(form) = linked.form(&ty.1, level)
                {
                    self.noted
                        .insert(ty.clone(), vec![Era::new(1, level, form)]);
                    noted.insert(ty.clone());
                }
                let eras = self.noted.entry(ty.clone()).or_default();
                let is_noted = eras
                    .last()
                    .is_some_and(|era| era.major == *writes && era.form.is_same_as(&form));
                if !is_noted {
                    // Nothing was written since one with the same number.
                    eras.retain(|era| era.from < next);
                    eras.push(Era::new(next, *writes, form));
                    noted.insert(ty.clone());
                }
                if level.is_some_and(|level| level < *writes)
                    && let Some(from) = eras.last().and_then(|era| Sequence::new(era.from))
                {
                    told.migrated_from.insert(ty, from);
                }
            }
        }
        let edits = noted
            .iter()
            .map(|ty| self.note(ty).map(NoteEdit::Keep))
            .collect::<Result<Vec<_>, _>>()?;
        node.know_forms(told);
        self.mixed = self
            .noted
            .keys()
            .filter(|ty| {
                let linked = stored::linked().get(&*ty.0);
                linked.is_some_and(|linked| !self.others(linked, ty, u32::MAX).is_empty())
            })
            .cloned()
            .collect();
        if !edits.is_empty() {
            node.journal().note(edits)?;
        }
        Ok(())
    }

    fn note(&self, ty: &PlainType) -> Result<Note, StartError> {
        let eras = self.noted.get(ty).into_iter().flatten();
        let noted: Vec<Noted> = eras
            .map(|era| (era.from, era.major, era.form.to_string()))
            .collect();
        Ok(Note {
            name: name_of(ty),
            value: serde_json::to_vec(&noted)
                .map_err(|error| StartError::Level(error.to_string()))?,
        })
    }
}

/// How many rows the log names for each type.
const IDS_LOGGED: usize = 5;

/// Why this build does not read `row` exactly, a row in the form of `era`.
/// `here` is the form that this build has of that major.
fn misread(
    linked: &Linked,
    ty: &PlainType,
    era: &Era,
    here: &Form,
    row: &Map<String, Value>,
) -> Option<String> {
    let between = Between::new(&era.form, here)?;
    // Only a type as it is now has a reader. An older form is one in the file.
    let reads = Again::of(&ty.0, &ty.1).filter(|_| linked.major() == Some(era.major));
    let (is_exact, error) = match reads.map(|reads| reads.row(row)) {
        Some(Ok(again)) => (between.is_read_exactly(row, &again), None),
        Some(Err(error)) => (false, Some(error)),
        None => (between.is_in_both(row), None),
    };
    (!is_exact).then(|| {
        let error = error.map_or_else(String::new, |error| format!(" ({error})"));
        format!("major {} was {between} here{error}", era.major)
    })
}

/// A field with a value in `row` that this build does not read, for a row of
/// which nothing says the form.
fn unread(linked: &Linked, ty: &PlainType, level: u32, row: &Map<String, Value>) -> Option<String> {
    let reads = Again::of(&ty.0, &ty.1).filter(|_| linked.major() == Some(level));
    // One that does not decode is said to be so by the load.
    let again = reads.map(|reads| reads.row(row)).transpose().ok()?;
    linked.form(&ty.1, level)?.unread(row, again.as_ref())
}

impl KeptType {
    fn first(&self) -> Vec<&Arc<str>> {
        self.ids.iter().take(IDS_LOGGED).collect()
    }

    fn add(&mut self, id: &Arc<str>, why: String) {
        self.ids.insert(Arc::clone(id));
        let count = self.why.entry(why).or_default();
        *count = count.saturating_add(1);
    }
}

impl Kept {
    fn keep(&mut self, ty: &PlainType, id: &Arc<str>, why: String) {
        self.rows.entry(ty.clone()).or_default().add(id, why);
    }

    pub fn has(&self, ty: &TypeName, id: &str) -> bool {
        !self.rows.is_empty()
            && self
                .rows
                .get(&plain(ty))
                .is_some_and(|kept| kept.ids.contains(id))
    }

    fn subjects(&self) -> BTreeMap<PlainType, BTreeSet<Subject>> {
        let of = |kept: &KeptType| kept.ids.iter().cloned().map(Subject::Entity).collect();
        self.rows
            .iter()
            .map(|(ty, kept)| (ty.clone(), of(kept)))
            .collect()
    }

    /// The ids that take no write, by the name that a server has for the type.
    pub fn refused(&self) -> BTreeMap<String, BTreeSet<Arc<str>>> {
        let mut refused: BTreeMap<String, BTreeSet<Arc<str>>> = BTreeMap::new();
        for ((package, name), kept) in &self.rows {
            let now = moves::now(package, name).map_or(&**name, |(_, now)| now);
            refused
                .entry(now.to_owned())
                .or_default()
                .extend(kept.ids.iter().cloned());
        }
        refused
    }

    /// What the health says of the rows that are kept. It is also logged, with
    /// some ids, and so are those that lose a value.
    pub fn told(&self) -> Option<String> {
        for ((package, name), lost) in &self.lost {
            tracing::error!(
                r#type = %format!("{package}/{name}"),
                rows = lost.ids.len(),
                first_ids = ?lost.first(),
                why = %lost.why.keys().map(String::as_str).collect::<Vec<_>>().join("; "),
                "rows from before this store took note of the forms of its types have values that \
                 this build does not read; they are loaded without those, and stay in the journal"
            );
        }
        let mut told = Vec::new();
        for ((package, name), kept) in &self.rows {
            let why: Vec<_> = kept
                .why
                .iter()
                .map(|(why, rows)| format!("{rows} because {why}"))
                .collect();
            let why = why.join("; ");
            tracing::error!(
                r#type = %format!("{package}/{name}"),
                rows = kept.ids.len(),
                first_ids = ?kept.first(),
                %why,
                "keeping rows that this build does not read exactly: they stay in the journal, \
                 the server does not get them, and a write to them is refused"
            );
            told.push(format!("{} of {package}/{name} ({why})", kept.ids.len()));
        }
        (!told.is_empty()).then(|| {
            format!(
                "the store keeps rows that this build does not read exactly, and refuses writes \
                 to them: {}",
                told.join(", ")
            )
        })
    }
}
