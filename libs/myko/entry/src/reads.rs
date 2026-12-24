//! What a voter's build reads, said for a change of a level.
//!
//! A change of a level is valid with such statements by a majority of the
//! voters, and without them for nobody. So whether it is valid can be read
//! from the change alone, and no voter is asked what its own build reads
//! once the change is made.

use std::collections::BTreeMap;

use crate::{
    bytes::{Malformed, Reader, Writer, strictly_ascending},
    id::{NodeId, PrincipalId},
    key::{Signature, Signer},
    level::Majors,
    strict::{MajorityRefused, NodeList},
};

/// A voter's signature over the greatest major of some packages that the
/// build it runs reads.
///
/// It names the owner the voter votes for, and no root, version or round. So
/// it serves every change of these packages up to these majors. It says what
/// ran when it was signed, and nothing takes it back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedReads {
    pub voter: NodeId,
    pub reads: Majors,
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
    fn text(owner: PrincipalId) -> Writer {
        let mut writer = Writer::new("myko/signed-reads/1");
        writer.text(&owner.to_string());
        writer
    }

    fn write_signed(writer: &mut Writer, voter: NodeId, reads: &Majors) {
        writer.text(&voter.to_string());
        reads.write(writer);
    }

    /// States for `owner` that the build of `voter` reads these.
    #[must_use]
    pub fn sign(owner: PrincipalId, voter: NodeId, reads: Majors, signer: &impl Signer) -> Self {
        let mut text = Self::text(owner);
        Self::write_signed(&mut text, voter, &reads);
        let signature = signer.sign(text.written());
        Self {
            voter,
            reads,
            signature,
        }
    }

    /// Checks that a voter of `nodes`, the list of `owner`, signed this.
    #[must_use]
    pub fn is_signed(&self, owner: PrincipalId, nodes: &NodeList) -> bool {
        nodes.voter(&self.voter).is_some_and(|member| {
            let mut text = Self::text(owner);
            Self::write_signed(&mut text, self.voter, &self.reads);
            member.key.verify(text.written(), &self.signature).is_ok()
        })
    }

    pub(crate) fn write(&self, writer: &mut Writer) {
        Self::write_signed(writer, self.voter, &self.reads);
        writer.text(&self.signature.to_string());
    }

    pub(crate) fn read(reader: &mut Reader<'_>) -> Result<Self, Malformed> {
        Ok(Self {
            voter: NodeId::parse(reader.text("a voter")?)?,
            reads: Majors::read_list(reader)?,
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

/// Checks that a majority of the voters of `nodes`, the list of `owner`, said
/// that they read `levels`. Every statement must be of a voter, and cover
/// them.
///
/// `None` is for a change of anything else, which carries no statement.
pub fn verify_ready(
    levels: Option<&Majors>,
    ready: &[SignedReads],
    owner: PrincipalId,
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
    let mut text = SignedReads::text(owner);
    let start = text.len();
    nodes.tally(
        ready,
        |stated| stated.voter,
        |stated, key| {
            text.truncate(start);
            SignedReads::write_signed(&mut text, stated.voter, &stated.reads);
            key.verify(text.written(), &stated.signature).is_ok()
        },
    )
}
