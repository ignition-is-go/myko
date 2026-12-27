//! An ask in the bytes that it came in, read a little at a time.
//!
//! A peer may name a great many things in one ask. Read whole, each takes more
//! memory than it took bytes, and all of them take a while. A cursor keeps the
//! place in the bytes and nothing else, so whoever answers can stop anywhere
//! and go through a list again.

use crate::{
    bytes::{Malformed, Reader},
    hash::Digest,
    header::Sequence,
    id::{ChainId, EntryId, Root},
    statement::Scope,
    subject::EntityRef,
    walk::{ENTRIES, NAMED, Part, read_bound, read_chain, read_entry, read_flag, read_run},
};

/// What an ask says before its lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskHead {
    /// Of an [`crate::Ask::Entries`]. The tips follow, and then the parts.
    Entries {
        root: Root,
        bare: bool,
        after: Option<ChainId>,
        until: Option<ChainId>,
    },
    /// Of an [`crate::Ask::Named`]. The parts follow, the flag, the runs, and
    /// then the entries by id.
    Named { root: Root },
}

/// One thing that an ask names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AskItem {
    Tip(ChainId, EntryId),
    /// Any part but a [`Part::These`].
    Part(Part),
    /// A [`Part::These`] of so many entities, which follow.
    These(u64),
    Entity(EntityRef),
    /// Whether the asker is to be told which entity each entry changes.
    Places(bool),
    /// A chain with so many runs of numbers, which follow.
    Chain(ChainId, u64),
    Run(Sequence, Sequence),
    Lack(EntryId),
    Rest(EntryId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum List {
    Tips,
    /// The parts, and whether they end the ask.
    Parts {
        are_last: bool,
    },
    Places,
    Runs,
    Lacks,
    Rests,
    Over,
}

/// A place in an ask. It says nothing without the bytes, which it is given each
/// time and which must be the same.
#[derive(Debug, Clone)]
pub struct AskCursor {
    /// How many bytes come before it.
    at: usize,
    list: List,
    /// How many of the list are left.
    left: u64,
    /// How many are left of what the last item holds.
    inner: u64,
    /// The last entity of the part that is gone through.
    last: Option<EntityRef>,
    /// The parts that were named and that take next to no bytes.
    seen: [bool; 4],
}

impl AskCursor {
    /// Reads what comes before the lists.
    ///
    /// # Errors
    ///
    /// Refuses bytes that do not begin as an ask does.
    pub fn begin(bytes: &[u8]) -> Result<(AskHead, Self), Malformed> {
        let (kind, mut reader) = Reader::any(bytes)?;
        let root = Root::parse(match kind {
            ENTRIES | NAMED => reader.text("the root")?,
            _ => return Err(Malformed::Invalid("an ask of a known kind")),
        })?;
        let (head, list) = if kind == ENTRIES {
            let head = AskHead::Entries {
                root,
                bare: read_flag(&mut reader, "whether the foundings are missing")?,
                after: read_bound(&mut reader)?,
                until: read_bound(&mut reader)?,
            };
            (head, List::Tips)
        } else {
            (AskHead::Named { root }, List::Parts { are_last: false })
        };
        let mut cursor = Self {
            at: 0,
            list,
            left: reader.u64("how many there are")?,
            inner: 0,
            last: None,
            seen: [false; 4],
        };
        cursor.go_on(&mut reader)?;
        cursor.at = bytes.len().saturating_sub(reader.rest().len());
        Ok((head, cursor))
    }

    /// How many bytes come before what is read next.
    #[must_use]
    pub const fn offset(&self) -> usize {
        self.at
    }

    /// The same place once the first `gone` bytes are taken away.
    #[must_use]
    pub const fn moved(mut self, gone: usize) -> Self {
        self.at = self.at.saturating_sub(gone);
        self
    }

    /// Whether the next item is a part, or an entity of one.
    #[must_use]
    pub const fn is_in_parts(&self) -> bool {
        matches!(self.list, List::Parts { .. })
    }

    /// Whether nothing comes next.
    #[must_use]
    pub const fn is_at_end(&self) -> bool {
        matches!(self.list, List::Over)
    }

    /// What comes next. `None` at the end of the ask.
    ///
    /// Of the parts it refuses to have one twice only where that takes a byte
    /// or two. [`crate::Ask::decode`] keeps them all in mind and refuses the
    /// rest too.
    ///
    /// # Errors
    ///
    /// Refuses bytes that are not an ask in its one form, once it comes to them.
    pub fn next(&mut self, bytes: &[u8]) -> Result<Option<AskItem>, Malformed> {
        let mut reader = Reader::past(bytes, self.at);
        let item = self.read(&mut reader)?;
        self.go_on(&mut reader)?;
        self.at = bytes.len().saturating_sub(reader.rest().len());
        Ok(item)
    }

    /// Goes past the lists that have nothing more.
    fn go_on(&mut self, reader: &mut Reader<'_>) -> Result<(), Malformed> {
        while self.inner == 0 && self.left == 0 {
            self.list = match self.list {
                List::Tips => List::Parts { are_last: true },
                List::Parts { are_last: false } => List::Places,
                List::Places => List::Runs,
                List::Runs => List::Lacks,
                List::Lacks => List::Rests,
                List::Parts { are_last: true } | List::Rests | List::Over => List::Over,
            };
            self.left = match self.list {
                List::Places => 1,
                List::Over => return Ok(()),
                _ => reader.u64("how many there are")?,
            };
        }
        Ok(())
    }

    fn read(&mut self, reader: &mut Reader<'_>) -> Result<Option<AskItem>, Malformed> {
        if let Some(inner) = self.inner.checked_sub(1) {
            self.inner = inner;
            return self.read_inner(reader).map(Some);
        }
        if self.list == List::Over {
            return reader.finish().map(|()| None);
        }
        self.left = self.left.saturating_sub(1);
        self.read_item(reader).map(Some)
    }

    fn read_inner(&mut self, reader: &mut Reader<'_>) -> Result<AskItem, Malformed> {
        if self.list == List::Runs {
            let (from, to) = read_run(reader)?;
            return Ok(AskItem::Run(from, to));
        }
        let entity = EntityRef::read(reader)?;
        if self.last.as_ref().is_some_and(|last| *last >= entity) {
            return Err(Malformed::Invalid("the entities are in order"));
        }
        if entity.plain() != entity {
            return Err(Malformed::Invalid("a part names no major"));
        }
        self.last = (self.inner > 0).then(|| entity.clone());
        Ok(AskItem::Entity(entity))
    }

    fn read_item(&mut self, reader: &mut Reader<'_>) -> Result<AskItem, Malformed> {
        Ok(match self.list {
            List::Tips => AskItem::Tip(read_chain(reader)?, read_entry(reader)?),
            List::Parts { .. } => {
                if let Some(count) = Part::read_these(reader)? {
                    self.inner = count;
                    self.last = None;
                    return Ok(AskItem::These(count));
                }
                let part = Part::read(reader)?;
                let short = match part {
                    Part::All => Some(0),
                    Part::Evidence => Some(1),
                    Part::Mine => Some(2),
                    Part::Of(Scope::Root) => Some(3),
                    _ => None,
                };
                if let Some(seen) = short.and_then(|at: usize| self.seen.get_mut(at))
                    && std::mem::replace(seen, true)
                {
                    return Err(Malformed::Invalid("each part once"));
                }
                AskItem::Part(part)
            }
            List::Runs => {
                let chain = read_chain(reader)?;
                self.inner = reader.u64("the runs")?;
                AskItem::Chain(chain, self.inner)
            }
            List::Rests => AskItem::Rest(read_entry(reader)?),
            List::Places => AskItem::Places(read_flag(reader, "whether to say what is changed")?),
            List::Lacks | List::Over => AskItem::Lack(read_entry(reader)?),
        })
    }
}

/// [`crate::Ask::digest_of`], of bytes that are given one piece after another.
#[derive(Debug, Clone)]
pub struct AskDigest(blake3::Hasher);

impl Default for AskDigest {
    fn default() -> Self {
        Self(Digest::begin(ENTRIES))
    }
}

impl AskDigest {
    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    #[must_use]
    pub fn finish(&self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::{Ask, TypeName};

    fn entity(id: &str) -> EntityRef {
        EntityRef {
            ty: TypeName {
                package: "a".into(),
                name: "Note".into(),
                major: 0,
            },
            id: id.into(),
        }
    }

    fn asks() -> Vec<Ask> {
        let root = Root::Principal(crate::PrincipalId::LEAST);
        let (chain, id) = (ChainId::LEAST, EntryId::LEAST);
        let these = BTreeSet::from([entity("a"), entity("b")]);
        let parts = vec![
            Part::Evidence,
            Part::These(these),
            Part::Under(entity("c")),
            Part::These(BTreeSet::new()),
            Part::Of(Scope::Root),
            Part::Mine,
        ];
        let (one, two) = (Sequence::FIRST, Sequence::LAST);
        let mut asks = Vec::new();
        for parts in [parts, Vec::new()] {
            asks.push(Ask::Entries {
                root,
                bare: true,
                after: Some(chain),
                until: None,
                tips: vec![(chain, id), (chain, id)],
                parts: parts.clone(),
            });
            asks.push(Ask::Entries {
                root,
                bare: false,
                after: None,
                until: Some(chain),
                tips: Vec::new(),
                parts: parts.clone(),
            });
            asks.push(Ask::Named {
                root,
                parts,
                places: true,
                runs: vec![(chain, vec![(one, two), (two, two)]), (chain, Vec::new())],
                lacks: vec![id],
                rests: vec![id, id],
            });
        }
        asks
    }

    fn items(bytes: &[u8]) -> Result<Vec<AskItem>, Malformed> {
        let (_, mut cursor) = AskCursor::begin(bytes)?;
        let mut items = Vec::new();
        loop {
            let was_part = cursor.is_in_parts();
            let Some(item) = cursor.next(bytes)? else {
                return Ok(items);
            };
            let is_part = matches!(
                item,
                AskItem::Part(_) | AskItem::These(_) | AskItem::Entity(_)
            );
            assert_eq!(was_part, is_part);
            items.push(item);
        }
    }

    /// What was gone through, put together as an ask again.
    fn whole(bytes: &[u8]) -> Result<Ask, Malformed> {
        let (head, _) = AskCursor::begin(bytes)?;
        let mut ask = match head {
            AskHead::Entries {
                root,
                bare,
                after,
                until,
            } => Ask::Entries {
                root,
                bare,
                after,
                until,
                tips: Vec::new(),
                parts: Vec::new(),
            },
            AskHead::Named { root } => Ask::Named {
                root,
                parts: Vec::new(),
                places: false,
                runs: Vec::new(),
                lacks: Vec::new(),
                rests: Vec::new(),
            },
        };
        for item in items(bytes)? {
            match (item, &mut ask) {
                (AskItem::Tip(chain, id), Ask::Entries { tips, .. }) => tips.push((chain, id)),
                (AskItem::Part(part), Ask::Entries { parts, .. } | Ask::Named { parts, .. }) => {
                    parts.push(part);
                }
                (AskItem::These(_), Ask::Entries { parts, .. } | Ask::Named { parts, .. }) => {
                    parts.push(Part::These(BTreeSet::new()));
                }
                (AskItem::Entity(one), Ask::Entries { parts, .. } | Ask::Named { parts, .. }) => {
                    if let Some(Part::These(these)) = parts.last_mut() {
                        these.insert(one);
                    }
                }
                (AskItem::Places(is_so), Ask::Named { places, .. }) => *places = is_so,
                (AskItem::Chain(chain, _), Ask::Named { runs, .. }) => {
                    runs.push((chain, Vec::new()));
                }
                (AskItem::Run(from, to), Ask::Named { runs, .. }) => {
                    if let Some((_, runs)) = runs.last_mut() {
                        runs.push((from, to));
                    }
                }
                (AskItem::Lack(id), Ask::Named { lacks, .. }) => lacks.push(id),
                (AskItem::Rest(id), Ask::Named { rests, .. }) => rests.push(id),
                _ => return Err(Malformed::Invalid("an item of the other kind")),
            }
        }
        Ok(ask)
    }

    #[test]
    fn an_ask_read_in_pieces_is_the_ask() {
        for ask in asks() {
            let bytes = ask.encode();
            assert_eq!(whole(&bytes), Ok(ask.clone()));
            let mut digest = AskDigest::default();
            for piece in bytes.chunks(7) {
                digest.update(piece);
            }
            assert_eq!(digest.finish(), ask.digest());
        }
    }

    #[test]
    fn what_is_no_ask_is_refused_in_pieces_too() {
        for ask in asks() {
            let bytes = ask.encode();
            for at in 0..bytes.len() {
                assert!(whole(bytes.get(..at).unwrap_or_default()).is_err());
                let mut other = bytes.clone();
                if let Some(byte) = other.get_mut(at) {
                    *byte ^= 1;
                }
                assert_eq!(whole(&other).ok(), Ask::decode(&other).ok(), "byte {at}");
            }
            let longer: Vec<_> = bytes.iter().copied().chain([0]).collect();
            assert!(whole(&longer).is_err());
        }
    }

    #[test]
    fn a_part_that_takes_a_byte_is_named_once() {
        for part in [Part::All, Part::Evidence, Part::Mine, Part::Of(Scope::Root)] {
            let ask = Ask::Named {
                root: Root::Principal(crate::PrincipalId::LEAST),
                parts: vec![part.clone(), Part::Under(entity("a")), part],
                places: false,
                runs: Vec::new(),
                lacks: Vec::new(),
                rests: Vec::new(),
            };
            assert!(items(&ask.encode()).is_err());
        }
    }
}
