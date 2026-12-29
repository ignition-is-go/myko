//! The form that the rows of each type were written in.
//!
//! An entry names the major of its type. Until a release has that major, two
//! builds can give it two forms, and the entry does not say which one it has.
//! So the store notes the form of each type when a build first writes it here,
//! with the position of the entry it counts from. That is the entry's place
//! in the order in which the node stored its entries, under whatever root, see
//! [`myko_journal::Position`]. A build with another form of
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
//! | from before this store took notes | takes them to be of the form this build has, serves them all, and says how many the first start did not keep as they are. Each start says that nothing tells their form, for as long as one is left |
//! | of another node | looks at each one at every start. It has no note of their form, so it keeps those that this build would not write back as they are. Of the others it says that nothing tells their form, unless they name the major that this build writes |
//!
//! What rows lost, and what is kept, is wrong, and the health is bad for it.
//! That nothing tells a form is only not known, and the health says it beside.
//! An operator can say that both were seen. Both notes stay, and the health
//! says a thing again once there is more of it than was seen.
//!
//! The note is not an entry, because it says nothing to another node. It is
//! in the journal, so it is stored in one commit with what waits, before any
//! entry in the new form. What the rows from before the notes lose is in the
//! same commit, so no start can note the forms and forget it.
//!
//! # A store that a later build changed
//!
//! A note says which build opened the store last, and the [`FORMAT`] of what
//! it keeps beside its entries. A build that knows only an earlier one refuses
//! the store in plain words, before it reads anything else of it.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use myko::stored::{self, Again, Between, Form, Linked};
use myko_entry::{ChainId, Root, Sequence, Signer, Subject, TypeName};
use myko_journal::{Journal, JournalError, Note, NoteEdit, Position};
use myko_node::{LevelReading, Node, OWNER_NOTE, PlainType, Sources};
use myko_peer::Held as HubJournal;
use serde_json::{Map, Value};

use crate::{
    folder::StartError,
    grouped::Shared,
    levels::{Held, stopped},
    moves,
    rows::Row,
};

/// The entries from one position on that name `major` are in `form`, up to the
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

/// An [`Era`] as the note has it: its position, its major and its form. In a
/// store of [`FORMAT`] 1 it is the number in the node's chain under its owner.
type Noted = (u64, u32, String);

/// What the rows of one type lost, as its note has it: how many they are, the
/// first ids, and each reason with its number of rows.
type Lost = (usize, Vec<Arc<str>>, BTreeMap<String, u64>);

/// Why nothing says the form of rows of a type.
#[derive(Clone, Default)]
struct Unknown {
    /// Whether some are from before this store took notes.
    is_older: bool,
    /// The majors of those that other nodes wrote.
    others: BTreeSet<u32>,
}

impl Unknown {
    fn is_empty(&self) -> bool {
        !self.is_older && self.others.is_empty()
    }

    /// Whether there is nothing here that `seen` does not have.
    fn is_in(&self, seen: &Self) -> bool {
        (!self.is_older || seen.is_older) && self.others.is_subset(&seen.others)
    }
}

/// What an operator saw of one type.
#[derive(Clone, Default)]
struct Seen {
    lost: Option<Lost>,
    unknown: Unknown,
}

/// What was [`Seen`], as the note has it: what is lost, whether rows are from
/// before the notes, and the majors of other nodes.
type SeenNoted = (Option<Lost>, bool, BTreeSet<u32>);

/// That an operator saw what is said of a type, as it was then.
pub struct Mark {
    ty: PlainType,
    seen: Seen,
}

impl Mark {
    pub fn note(&self) -> Result<NoteEdit, String> {
        let Seen { lost, unknown } = &self.seen;
        let value = serde_json::to_vec(&(lost, unknown.is_older, &unknown.others))
            .map_err(|error| error.to_string())?;
        let name = named_of(SEEN, &self.ty);
        Ok(NoteEdit::Keep(Note { name, value }))
    }
}

/// What the health says of the forms of rows that are served.
#[derive(Clone, Default)]
pub struct Served {
    /// What rows from before the store took notes lost, as it was found then.
    lost: BTreeMap<PlainType, Lost>,
    /// The types with rows whose form nothing says.
    unknown: BTreeMap<PlainType, Unknown>,
    seen: BTreeMap<PlainType, Seen>,
}

/// What a store keeps beside its entries, counted up with each change that an
/// older build does not read: a note of another kind, of this crate or of
/// `myko-node`, or another text of one that there is.
///
/// | Format | What it has more |
/// | --- | --- |
/// | 1 | the notes of forms, which count from a number in one chain |
/// | 2 | the notes of the order of the entries, and forms that count from a position in it |
/// | 3 | the notes of the roots that their owners let this node read no more |
const FORMAT: u32 = 3;

/// The position of the first entry of a journal.
const FIRST: u64 = Position::FIRST.get();

/// This build, as the note names it.
const BUILD: &str = concat!("myko-node-store ", env!("CARGO_PKG_VERSION"));

/// Refuses a store that a later build changed, before a node reads it. It
/// changes nothing.
///
/// # Errors
///
/// Returns [`StartError::LaterBuild`] then, or an error if the journal fails.
pub fn is_known<J: Journal>(journal: &Shared<J>) -> Result<(), StartError> {
    match opened_by(journal)? {
        Some((format, build)) if format > FORMAT => Err(StartError::LaterBuild {
            build,
            format,
            reads: FORMAT,
        }),
        _ => Ok(()),
    }
}

/// The format of the store and the build that opened it last.
fn opened_by<J: Journal>(journal: &Shared<J>) -> Result<Option<(u32, String)>, StartError> {
    let notes = journal.notes()?;
    let note = notes.iter().find(|note| note.name == named(OPENED));
    note.map(|note| serde_json::from_slice(&note.value))
        .transpose()
        .map_err(|error| {
            StartError::Level(format!(
                "the note of the build that opened the store last does not read: {error}"
            ))
        })
}

/// What this store noted of each type.
#[derive(Clone, Default)]
pub struct Forms {
    noted: BTreeMap<PlainType, Vec<Era>>,
    /// What rows from before the notes lost, as it was found then.
    lost: BTreeMap<PlainType, Lost>,
    seen: BTreeMap<PlainType, Seen>,
    /// The types some of whose rows can be in a form that this build does not
    /// have.
    mixed: BTreeSet<PlainType>,
    /// The format and the build that the note of the last open names.
    opened: Option<(u32, String)>,
    /// Whether [`Forms::begin`] was called for one root.
    has_begun: bool,
    /// Whether the notes on the disk count from numbers in one chain. What
    /// is here counts from positions, and the next [`Forms::begin`] stores it.
    is_translated: bool,
}

/// The rows that a store keeps back one by one.
#[derive(Default)]
pub struct Kept {
    rows: BTreeMap<PlainType, KeptType>,
    /// Those that are loaded all the same.
    pub served: Served,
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
    /// See [`Forms::known_from`].
    known_from: u64,
}

const FORM: &str = "form/";
const LOST: &str = "lost/";
const SEEN: &str = "seen/";
const OPENED: &str = "opened";
const GONE: &str = "gone/";

/// The note that the owner of `root` lets this node read it no more, and
/// that `taken` is the number of the last entry of this node there that the
/// owner's node took. `None` removes the note.
pub fn gone_note(root: &Root, taken: Option<u64>) -> NoteEdit {
    let name = named(&format!("{GONE}{root}"));
    match taken {
        Some(taken) => NoteEdit::Keep(Note {
            name,
            value: taken.to_be_bytes().to_vec(),
        }),
        None => NoteEdit::Remove(name),
    }
}

/// What the notes of [`gone_note`] say. One that does not read is passed
/// over: it only says what the health names.
///
/// # Errors
///
/// Returns an error if the journal fails.
pub fn gone<J: Journal>(journal: &Shared<J>) -> Result<BTreeMap<Root, u64>, JournalError> {
    let mut gone = BTreeMap::new();
    for note in journal.notes()? {
        let name = note.name.strip_prefix(&[OWNER_NOTE]);
        let name = name.and_then(|name| std::str::from_utf8(name).ok());
        let root = name.and_then(|name| Root::parse(name.strip_prefix(GONE)?).ok());
        let taken = <[u8; 8]>::try_from(note.value.as_slice()).map(u64::from_be_bytes);
        if let (Some(root), Ok(taken)) = (root, taken) {
            gone.insert(root, taken);
        }
    }
    Ok(gone)
}

fn named(text: &str) -> Vec<u8> {
    let mut bytes = vec![OWNER_NOTE];
    bytes.extend_from_slice(text.as_bytes());
    bytes
}

/// The name of a note of `kind` for a type.
fn named_of(kind: &str, (package, name): &PlainType) -> Vec<u8> {
    named(&format!("{kind}{package}/{name}"))
}

fn type_of(kind: &str, name: &[u8]) -> Option<PlainType> {
    let text = std::str::from_utf8(name.strip_prefix(&[OWNER_NOTE])?).ok()?;
    let (package, name) = text.strip_prefix(kind)?.rsplit_once('/')?;
    Some((package.into(), name.into()))
}

fn plain(ty: &TypeName) -> PlainType {
    (Arc::clone(&ty.package), Arc::clone(&ty.name))
}

/// The types of `packages` that have a row under `root`.
fn types_under<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
    root: Root,
    packages: &BTreeMap<&'static str, u32>,
) -> Result<BTreeSet<PlainType>, StartError> {
    let mut there: BTreeSet<PlainType> = BTreeSet::new();
    for (ty, _) in node.subjects(root)? {
        let is_known = there.contains(&plain(ty));
        if !is_known && packages.contains_key(&*ty.package) {
            there.insert(plain(ty));
        }
    }
    Ok(there)
}

impl Forms {
    /// What the journal has. `own` is the chain of the node under its owner,
    /// which a store of format 1 counted in.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails or a note does not read.
    pub fn load<J: Journal>(journal: &Shared<J>, own: &ChainId) -> Result<Self, StartError> {
        let opened = opened_by(journal)?;
        let counts_in_chain = opened.as_ref().is_some_and(|(format, _)| *format < 2);
        // An era that began after the last entry begins with the next one.
        let position = |from: u64| -> Result<u64, StartError> {
            if !counts_in_chain || from == FIRST {
                return Ok(from);
            }
            let number = Sequence::new(from).ok_or_else(|| {
                StartError::Level("a note of a form counts from entry 0".to_owned())
            })?;
            Ok(match journal.position_at(own, number)? {
                Some(position) => position.get(),
                None => journal.next_position()?.get(),
            })
        };
        let mut all = BTreeMap::new();
        let mut lost = BTreeMap::new();
        let mut seen = BTreeMap::new();
        for note in journal.notes()? {
            if let Some(ty) = type_of(SEEN, &note.name) {
                let (lost, is_older, others): SeenNoted = serde_json::from_slice(&note.value)
                    .map_err(|error| {
                        StartError::Level(format!(
                            "the note of what was seen of {}/{} does not read: {error}",
                            ty.0, ty.1
                        ))
                    })?;
                let unknown = Unknown { is_older, others };
                seen.insert(ty, Seen { lost, unknown });
                continue;
            }
            if let Some(ty) = type_of(LOST, &note.name) {
                let found: Lost = serde_json::from_slice(&note.value).map_err(|error| {
                    StartError::Level(format!(
                        "the note of what rows of {}/{} lost does not read: {error}",
                        ty.0, ty.1
                    ))
                })?;
                lost.insert(ty, found);
                continue;
            }
            let Some(ty) = type_of(FORM, &note.name) else {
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
                let form = Form::parse(&form).map_err(bad)?;
                eras.push(Era::new(position(from)?, major, form));
            }
            all.insert(ty, eras);
        }
        Ok(Self {
            noted: all,
            lost,
            seen,
            mixed: BTreeSet::new(),
            opened,
            has_begun: false,
            is_translated: counts_in_chain,
        })
    }

    /// The form that the entry at position `number` has, when it names
    /// `major` of the type.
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

    /// The position from which on the store knows the form of each row of the
    /// type that it wrote. One before it is from before the store took notes.
    ///
    /// The form it took those rows to have is noted from the first entry on,
    /// which founds the owner. So no form that a build noted as it began to
    /// write is.
    fn known_from(&self, ty: &PlainType) -> u64 {
        let Some(eras) = self.noted.get(ty) else {
            return u64::MAX;
        };
        match eras.as_slice() {
            [first, rest @ ..] if first.from == FIRST => {
                rest.first().map_or(u64::MAX, |second| second.from)
            }
            _ => FIRST,
        }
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
    /// `name` as the entry at position `number` left it, at `major`. `None`
    /// when it does.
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
        node: &mut Node<HubJournal<Shared<J>>, S>,
        roots: &[Root],
    ) -> Result<Kept, StartError> {
        let mut kept = Kept {
            served: Served {
                lost: self.lost.clone(),
                seen: self.seen.clone(),
                ..Served::default()
            },
            ..Kept::default()
        };
        // A row is under one root, so what is kept of each adds up.
        let has_others = others(node)?;
        for root in roots {
            self.judged(node, *root, has_others, &mut kept)?;
        }
        node.know_forms(myko_node::Forms {
            left: kept.subjects(),
            ..myko_node::Forms::default()
        });
        Ok(kept)
    }

    fn judged<J: Journal, S: Signer>(
        &self,
        node: &Node<HubJournal<Shared<J>>, S>,
        root: Root,
        has_others: bool,
        kept: &mut Kept,
    ) -> Result<(), StartError> {
        let chain = ChainId::of(&node.key(), &root);
        let mut levels: BTreeMap<Arc<str>, Option<u32>> = BTreeMap::new();
        let mut suspects: BTreeMap<PlainType, Option<Suspect<'_>>> = BTreeMap::new();
        for (ty, subject) in node.subjects(root)? {
            let Subject::Entity(id) = subject else {
                continue;
            };
            let Some(linked) = stored::linked().get(&*ty.package) else {
                continue;
            };
            let level = if let Some(level) = levels.get(&ty.package) {
                *level
            } else {
                let level = match node.level(&root, &ty.package) {
                    LevelReading::At(level) => {
                        Some(level).filter(|level| Some(*level) <= linked.major())
                    }
                    LevelReading::Stopped => return Err(stopped(node)),
                    _ => None,
                };
                *levels.entry(Arc::clone(&ty.package)).or_insert(level)
            };
            let Some(level) = level else {
                continue;
            };
            let key = plain(ty);
            let suspect = suspects.entry(key.clone()).or_insert_with(|| {
                let found = Suspect {
                    eras: self.others(linked, &key, level),
                    is_new: !self.noted.contains_key(&key),
                    known_from: self.known_from(&key),
                };
                let is_one = has_others || !found.eras.is_empty() || found.known_from > FIRST;
                (is_one && linked.knows(&key.1)).then_some(found)
            });
            let Some(suspect) = suspect else { continue };
            let at = TypeName {
                major: level,
                ..ty.clone()
            };
            // One that is kept is told of as that, and nothing more.
            let sources = sources(node, root, &at, subject)?;
            let oldest = sources.own.map(|own| position(node, &chain, own));
            let unknown = suspect.unknown(sources, oldest.transpose()?, linked);
            let changed = node.changed(root, &at, subject)?;
            let newest = changed
                .own
                .map(|(number, _)| position(node, &chain, number));
            let newest = newest.transpose()?.zip(changed.own);
            let of_another_form = newest.and_then(|(number, (_, major))| {
                let era = self.at(&key, number, major)?;
                let mut eras = suspect.eras.iter();
                eras.find(|(other, _)| (other.from, other.major) == (era.from, era.major))
            });
            if of_another_form.is_none() && !changed.has_others && !suspect.is_new {
                kept.served.not_known(&key, unknown);
                continue;
            }
            let shown = Row::of(node.fields(root, &at, subject)?, level);
            if shown.is_empty() {
                kept.served.not_known(&key, unknown);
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
            let lost = (changed.has_others || suspect.is_new)
                .then(|| unread(linked, &key, level, &row))
                .flatten();
            if let Some(field) = lost.as_ref().filter(|_| changed.has_others) {
                let why = format!(
                    "another node wrote it, and this build does not keep what it has in {field}"
                );
                kept.keep(&key, id, why);
                continue;
            }
            kept.served.not_known(&key, unknown);
            if let Some(field) = lost {
                kept.served.lose(key, id, field);
            }
        }
        Ok(())
    }

    /// Names every note in `noted` once after the notes were translated, so
    /// each is stored again in the commit that says the format.
    fn all_once_translated(&mut self, noted: &mut BTreeSet<PlainType>) {
        if !std::mem::take(&mut self.is_translated) {
            return;
        }
        noted.extend(self.noted.keys().cloned());
        tracing::info!(
            types = self.noted.len(),
            "the store now keeps the order in which it stored its entries, and its notes \
             of forms count from a place in that order; an earlier build no longer opens it"
        );
    }

    /// Notes the form in which this build writes each type, before it writes
    /// one, and tells the node which values are in another. `next` is the
    /// position of the next entry.
    ///
    /// # Errors
    ///
    /// Returns an error if the journal fails.
    pub fn begin<J: Journal, S: Signer>(
        &mut self,
        node: &mut Node<HubJournal<Shared<J>>, S>,
        root: Root,
        (packages, held): (&BTreeMap<&'static str, u32>, &Held),
        next: u64,
        kept: &Kept,
    ) -> Result<(), StartError> {
        let there = types_under(node, root, packages)?;
        // The notes are of types and not of roots. So a root that has no row to
        // migrate adds nothing to what the first one noted.
        let is_behind = packages.iter().any(|(package, writes)| {
            matches!(node.level(&root, package), LevelReading::At(level) if level < *writes)
        });
        if self.has_begun && !is_behind && there.iter().all(|ty| self.noted.contains_key(ty)) {
            return Ok(());
        }
        self.has_begun = true;
        let mut told = myko_node::Forms {
            left: kept.subjects(),
            ..myko_node::Forms::default()
        };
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
                        .insert(ty.clone(), vec![Era::new(FIRST, level, form)]);
                    noted.insert(ty.clone());
                }
                let eras = self.noted.entry(ty.clone()).or_default();
                // The one that was only taken to be so says nothing of what
                // comes now, also when the two are the same.
                let is_noted = eras.last().is_some_and(|era| {
                    era.from != FIRST && era.major == *writes && era.form.is_same_as(&form)
                });
                if !is_noted {
                    // Nothing was written since one with the same number.
                    eras.retain(|era| era.from < next);
                    eras.push(Era::new(next, *writes, form));
                    noted.insert(ty.clone());
                }
                if level.is_some_and(|level| level < *writes)
                    && let Some(era) = eras.last()
                {
                    // The node counts in its chain under this root.
                    let from = first_from(node, &root, era.from)?;
                    told.migrated_from.insert(ty, from);
                }
            }
        }
        self.all_once_translated(&mut noted);
        let mut edits = Vec::new();
        for ty in &noted {
            let eras = self.noted.get(ty).into_iter().flatten();
            let eras: Vec<Noted> = eras
                .map(|era| (era.from, era.major, era.form.to_string()))
                .collect();
            edits.push((named_of(FORM, ty), serde_json::to_vec(&eras)));
            // Its rows are not looked at again once this is stored.
            if let Some(lost) = kept.served.lost.get(ty) {
                edits.push((named_of(LOST, ty), serde_json::to_vec(lost)));
            }
        }
        let opened = (FORMAT, BUILD.to_owned());
        if self.opened.as_ref() != Some(&opened) {
            edits.push((named(OPENED), serde_json::to_vec(&opened)));
        }
        let edits = edits
            .into_iter()
            .map(|(name, value)| {
                let value = value.map_err(|error| StartError::Level(error.to_string()))?;
                Ok(NoteEdit::Keep(Note { name, value }))
            })
            .collect::<Result<Vec<_>, StartError>>()?;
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
            node.journal().below().note(edits)?;
        }
        self.opened = Some(opened);
        Ok(())
    }
}

/// Where an older build can be started. One of an older major holds the rows
/// once they are raised.
const ON_A_COPY: &str = "on a copy of the folder. If the rows were raised to a newer major since \
                         that build, only a copy from before the raise will do";

const SEE_NOTES: &str = "SeeFormNotes says that this was seen";

/// How many rows the log names for each type.
const IDS_LOGGED: usize = 5;

/// Whether the journal holds a chain that another node writes.
fn others<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
) -> Result<bool, StartError> {
    let key = node.key();
    for chain in node.journal().below().chains()? {
        let root = node.root_of(&chain)?;
        if root.is_none_or(|root| ChainId::of(&key, &root) != chain) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The position of entry `number` of the chain `own`, which the node writes.
fn position<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
    own: &ChainId,
    number: Sequence,
) -> Result<u64, StartError> {
    let position = node.journal().below().position_at(own, number)?;
    position.map(Position::get).ok_or_else(|| {
        StartError::Level(format!(
            "the journal has no position for entry {} of the node's chain {own}",
            number.get()
        ))
    })
}

/// The number of the first entry in the node's chain under `root` that is at
/// position `from` or after it. It is the next number when there is none.
fn first_from<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
    root: &Root,
    from: u64,
) -> Result<Sequence, StartError> {
    let own = ChainId::of(&node.key(), root);
    let top = node.journal().below().top(&own)?.map_or(0, Sequence::get);
    // The node wrote its chain in the order of its numbers, so the positions
    // rise with them.
    let (mut low, mut high) = (1, top.saturating_add(1));
    while low < high {
        let middle = low.midpoint(high);
        let number = Sequence::new(middle).unwrap_or(Sequence::FIRST);
        if position(node, &own, number)? < from {
            low = middle.saturating_add(1);
        } else {
            high = middle;
        }
    }
    Sequence::new(low).ok_or_else(|| StartError::Level("a chain has no entry 0".to_owned()))
}

/// Whose changes the values of a row are from. One that a start wrote under the
/// new name of its type has them from what was removed under `ty`.
fn sources<J: Journal, S: Signer>(
    node: &Node<HubJournal<Shared<J>>, S>,
    root: Root,
    ty: &TypeName,
    subject: &Subject,
) -> Result<Sources, StartError> {
    let here = node.sources(root, ty, subject)?;
    let now = moves::now(&ty.package, &ty.name).filter(|_| here == Sources::default());
    if let Some((package, name)) = now
        && node.sources(root, &TypeName::new(package, name, 0), subject)? != here
    {
        return Ok(node.removed_sources(root, ty, subject)?);
    }
    Ok(here)
}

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

/// The first part of `row` that this build does not keep as it is stored, for
/// a row of which nothing says the form.
fn unread(linked: &Linked, ty: &PlainType, level: u32, row: &Map<String, Value>) -> Option<String> {
    let reads = Again::of(&ty.0, &ty.1).filter(|_| linked.major() == Some(level));
    // One that does not decode is said to be so by the load.
    let again = reads.map(|reads| move || reads.row(row).ok());
    let form = linked.form(&ty.1, level)?;
    again.as_ref().map_or_else(
        || form.unread(row, None),
        |again| form.unread(row, Some(again)),
    )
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

impl Suspect<'_> {
    /// Why nothing says the form of a row whose values are from `sources`.
    /// `oldest` is the position of the oldest change of the node itself.
    fn unknown(&self, sources: Sources, oldest: Option<u64>, linked: &Linked) -> Unknown {
        let mut others = sources.others;
        // Two builds that write one major are two builds of one release, or
        // of what becomes one.
        others.retain(|major| Some(*major) != linked.major());
        Unknown {
            is_older: oldest.is_some_and(|oldest| oldest < self.known_from),
            others,
        }
    }
}

impl Served {
    fn not_known(&mut self, ty: &PlainType, why: Unknown) {
        if why.is_empty() {
            return;
        }
        let unknown = self.unknown.entry(ty.clone()).or_default();
        unknown.is_older |= why.is_older;
        unknown.others.extend(why.others);
    }

    /// The row `id` was loaded without what it has in `field`.
    fn lose(&mut self, ty: PlainType, id: &Arc<str>, field: String) {
        let (rows, first, fields) = self.lost.entry(ty).or_default();
        *rows = rows.saturating_add(1);
        if first.len() < IDS_LOGGED {
            first.push(Arc::clone(id));
        }
        let count = fields.entry(field).or_default();
        *count = count.saturating_add(1);
    }

    /// What says that all there is of `types` was seen. Each is named as the
    /// health names it.
    ///
    /// # Errors
    ///
    /// Returns an error if nothing is said of one of them.
    pub fn marks(&self, types: &[Arc<str>]) -> Result<Vec<Mark>, String> {
        let mark = |name: &Arc<str>| {
            let ty = name.rsplit_once('/');
            let ty = ty.map(|(package, name)| (package.into(), name.into()));
            let ty: PlainType = ty
                .filter(|ty| self.lost.contains_key(ty) || self.unknown.contains_key(ty))
                .ok_or_else(|| format!("the store has nothing to say of the form of {name}"))?;
            let seen = Seen {
                lost: self.lost.get(&ty).cloned(),
                unknown: self.unknown.get(&ty).cloned().unwrap_or_default(),
            };
            Ok(Mark { ty, seen })
        };
        types.iter().map(mark).collect()
    }

    pub fn see(&mut self, marks: Vec<Mark>) {
        for Mark { ty, seen } in marks {
            self.seen.insert(ty, seen);
        }
    }

    /// The losses that nobody has seen.
    fn open_losses(&self) -> impl Iterator<Item = (&PlainType, &Lost)> {
        self.lost.iter().filter(|(ty, lost)| {
            let seen = self.seen.get(*ty).and_then(|seen| seen.lost.as_ref());
            seen != Some(*lost)
        })
    }

    /// The types with rows whose form nothing says, of which nobody has seen
    /// that.
    fn open_unknown(&self) -> Vec<String> {
        let open = self.unknown.iter().filter(|(ty, unknown)| {
            let seen = self.seen.get(*ty);
            !seen.is_some_and(|seen| unknown.is_in(&seen.unknown))
        });
        open.map(|((package, name), _)| format!("{package}/{name}"))
            .collect()
    }

    /// Logs what [`Served::told_lost`] and [`Served::told_unknown`] say, with
    /// some ids.
    pub fn log(&self) {
        let types = self.open_unknown().join(", ");
        if !types.is_empty() {
            tracing::warn!(
                %types,
                "nothing says in which form rows of these types were stored, so a default or a \
                 unit that changed since cannot be told"
            );
        }
        for ((package, name), (rows, first_ids, why)) in self.open_losses() {
            tracing::error!(
                r#type = %format!("{package}/{name}"),
                rows,
                ?first_ids,
                why = %counted(why),
                "rows from before this store took note of the forms of its types had values that \
                 the build did not keep as they were; they are served without those"
            );
        }
    }

    /// What is not known, and is no reason to call the store unhealthy.
    pub fn told_unknown(&self) -> Option<String> {
        let types = self.open_unknown().join(", ");
        (!types.is_empty()).then(|| {
            format!(
                "nothing says in which form rows of these types were stored, because they are \
                 from before this store took note of it or another node wrote them: {types}. They \
                 are served, and a default or a unit that changed since cannot be told. If one \
                 did, see what they meant in a build from before that change, {ON_A_COPY}. \
                 {SEE_NOTES}"
            )
        })
    }

    /// What is lost.
    pub fn told_lost(&self) -> Option<String> {
        let told: Vec<_> = self
            .open_losses()
            .map(|((package, name), (rows, _, why))| {
                format!("{rows} of {package}/{name} ({})", counted(why))
            })
            .collect();
        (!told.is_empty()).then(|| {
            format!(
                "rows from before this store took note of the forms of its types had values that \
                 the build of that start did not keep as they were, and they are served all the \
                 same: {}. The journal still has what was stored. To see it, start a build that \
                 has the types as they were, {ON_A_COPY}. It reads each row that nothing wrote \
                 over since. {SEE_NOTES}",
                told.join(", ")
            )
        })
    }
}

fn counted(why: &BTreeMap<String, u64>) -> String {
    let why: Vec<_> = why
        .iter()
        .map(|(field, rows)| format!("{rows} in {field}"))
        .collect();
    why.join(", ")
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
    /// some ids.
    pub fn told(&self) -> Option<String> {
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
                 to them: {}. They are as they were stored. Start the build that wrote them to have \
                 them back, or go on without them",
                told.join(", ")
            )
        })
    }
}
