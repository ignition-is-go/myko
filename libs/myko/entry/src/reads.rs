//! What a voter's build reads, said for a change of a level.
//!
//! A change of a level is valid with such statements by a majority of the
//! voters, and without them for nobody. So whether it is valid can be read
//! from the change alone, and no voter is asked what its own build reads
//! once the change is made.
//!
//! A statement is for one change of the level: the one that follows the
//! finished version it names. Once another version is finished it is for
//! nothing, and the voters are asked again. So a build that is gone since
//! then never speaks for a later level.

use std::collections::BTreeMap;

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    id::{NodeId, PrincipalId, Root},
    key::{Signature, Signer},
    level::Majors,
    mark::Mark,
    strict::{MajorityRefused, NodeList, RecordVersion},
};

/// The one change of a root's level that a statement is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Following {
    pub owner: PrincipalId,
    pub root: Root,
    /// The finished version of the level record that the change follows. 0
    /// for the first change.
    pub version: RecordVersion,
}

impl Following {
    /// What the change that is version `record` follows.
    #[must_use]
    pub const fn below(owner: PrincipalId, root: Root, record: RecordVersion) -> Self {
        Self {
            owner,
            root,
            version: RecordVersion(record.0.saturating_sub(1)),
        }
    }
}

/// A voter's signature over the greatest major of some packages that the
/// build it runs reads.
///
/// The signature is also over what [`Following`] names. No round and no major
/// of the change is in it, so whoever finishes a change that was left half
/// decided uses the same statements.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedReads {
    pub voter: NodeId,
    pub reads: Majors,
    pub mark: Mark,
    pub signature: Signature,
}

impl Majors {
    fn write(&self, writer: &mut Writer) {
        let majors: Vec<_> = self.get().iter().collect();
        writer.list(&majors, |writer, (package, major)| {
            writer.text(package).u32(**major);
        });
    }

    fn read_list(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        let majors = reader.list("the packages", |reader| {
            Ok((reader.text("a package")?, reader.u32("its major")?))
        })?;
        strictly_ascending(&majors, |(package, _)| *package, "packages are ordered")?;
        let majors: BTreeMap<_, _> = majors
            .into_iter()
            .map(|(package, major)| (package.into(), major))
            .collect();
        Self::new(majors).ok_or(Malformed::Invalid("no level governs the control types"))
    }

    /// Whether these name the packages of `levels` and no other, each at its
    /// major there or a later one.
    #[must_use]
    pub fn cover(&self, levels: &Self) -> bool {
        self.get().len() == levels.get().len()
            && self
                .get()
                .iter()
                .zip(levels.get())
                .all(|((package, reads), (named, level))| package == named && reads >= level)
    }
}

impl SignedReads {
    fn text(following: &Following) -> Writer {
        let mut writer = Writer::new("myko/signed-reads/3");
        writer
            .text(&following.owner.to_string())
            .text(&following.root.to_string())
            .u64(following.version.0);
        writer
    }

    fn write_signed(writer: &mut Writer, voter: NodeId, reads: &Majors, mark: &Mark) {
        writer.text(&voter.to_string());
        reads.write(writer);
        mark.write(writer);
    }

    /// States for the change `following` names that the build of `voter`
    /// reads these.
    #[must_use]
    pub fn sign(
        following: &Following,
        voter: NodeId,
        reads: Majors,
        mark: Mark,
        signer: &impl Signer,
    ) -> Self {
        let mut text = Self::text(following);
        Self::write_signed(&mut text, voter, &reads, &mark);
        let signature = signer.sign(text.written());
        Self {
            voter,
            reads,
            mark,
            signature,
        }
    }

    /// Checks that a voter of `nodes`, the owner's list, signed this for the
    /// change `following` names.
    #[must_use]
    pub fn is_signed(&self, following: &Following, nodes: &NodeList) -> bool {
        nodes.voter(&self.voter).is_some_and(|member| {
            let mut text = Self::text(following);
            Self::write_signed(&mut text, self.voter, &self.reads, &self.mark);
            member.key.verify(text.written(), &self.signature).is_ok()
        })
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        Self::write_signed(writer, self.voter, &self.reads, &self.mark);
        writer.text(&self.signature.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            voter: NodeId::parse(reader.text("a voter")?)?,
            reads: Majors::read_list(reader)?,
            mark: Mark::read(reader)?,
            signature: Signature::parse(reader.text("what a voter reads")?)?,
        })
    }
}

pub fn write_ready(writer: &mut Writer, ready: &[SignedReads]) {
    writer.list(ready, |writer, stated| stated.write(writer));
}

/// Reads statements in their one order, which is by voter.
pub fn read_ready(reader: &mut Reader<'_>) -> Result<Vec<SignedReads>, Malformed> {
    let ready = reader.list("what the voters read", SignedReads::read)?;
    strictly_ascending(
        &ready,
        |stated| stated.voter,
        "what the voters read is ordered by voter",
    )?;
    Ok(ready)
}

/// Checks that a majority of the voters of `nodes`, the owner's list, said
/// for this change that they read `levels`. Every statement must be of a
/// voter, and cover them.
///
/// `None` is for a change of anything else, which carries no statement.
pub fn verify_ready(
    levels: Option<&Majors>,
    ready: &[SignedReads],
    following: &Following,
    nodes: &NodeList,
) -> Result<(), MajorityRefused> {
    let Some(levels) = levels else {
        return ready.first().map_or(Ok(()), |stated| {
            Err(MajorityRefused::DoesNotRead(stated.voter))
        });
    };
    if let Some(short) = ready.iter().find(|stated| !stated.reads.cover(levels)) {
        return Err(MajorityRefused::DoesNotRead(short.voter));
    }
    let mut text = SignedReads::text(following);
    let start = text.len();
    nodes.tally(
        ready,
        |stated| stated.voter,
        |stated, key| {
            text.truncate(start);
            SignedReads::write_signed(&mut text, stated.voter, &stated.reads, &stated.mark);
            key.verify(text.written(), &stated.signature).is_ok()
        },
    )
}
