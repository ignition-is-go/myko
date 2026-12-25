//! Ids. Each is a hash of what it names, never a key and never a random value.

use std::fmt;

use crate::{bytes::Malformed, hash::Digest, key::PublicKey};

macro_rules! hash_id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(pub(crate) Digest);

        impl $name {
            /// # Errors
            ///
            /// Refuses text that is not this id's prefix, a known hash tag and
            /// lowercase hexadecimal of the hash's length.
            pub fn parse(text: &str) -> Result<Self, Malformed> {
                text.strip_prefix(concat!($prefix, "-"))
                    .ok_or_else(|| Malformed::UnknownAlgorithm(text.to_owned()))
                    .and_then(Digest::parse)
                    .map(Self)
            }

            /// The hash itself.
            #[must_use]
            pub const fn as_bytes(&self) -> &[u8; 32] {
                self.0.as_bytes()
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(formatter, concat!($prefix, "-{}"), self.0)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, formatter)
            }
        }
    };
}

hash_id!(
    /// Names a node. It is the hash of the first key the node ever held, so
    /// the id stays when the key is replaced.
    NodeId,
    "node"
);
hash_id!(
    /// Names a principal. It is the hash of the principal's founding header.
    PrincipalId,
    "principal"
);
hash_id!(
    /// Names one decision of an owner's sequence. It is the hash of the
    /// decision, so it covers every decision below. The founding stands below
    /// the first one, and [`DecisionId::founding`] is its name there.
    ///
    /// A list of nodes is named by the decision that made it.
    DecisionId,
    "decision"
);
hash_id!(
    /// Names a top-level thing. It is the hash of the thing's founding header.
    ThingId,
    "thing"
);
hash_id!(
    /// Names an entry. It is the hash of the entry's header and signature, so
    /// one value serves as id, as chain link and as receipt target.
    EntryId,
    "entry"
);
hash_id!(
    /// Names a chain: the entries one key signed under one root. It is a hash
    /// of that key and root, so a header that carries it shows neither.
    ChainId,
    "chain"
);

hash_id!(
    /// Names a program that cannot hold a key. A node signs on its behalf.
    ///
    /// It is opaque. Nothing may split it or read meaning from it.
    KeylessId,
    "keyless"
);

hash_id!(
    /// Names one migration of one package under one root to one major.
    MigrationId,
    "migration"
);

impl KeylessId {
    /// The id of the program that states these three values. `extra` is any
    /// bytes the program uses to tell its own instances on one machine apart.
    ///
    /// # Errors
    ///
    /// Refuses a machine id or a service id that is empty or holds a control
    /// character. Neither is trimmed or normalized.
    pub fn of(machine_id: &str, service_id: &str, extra: &[u8]) -> Result<Self, Malformed> {
        for (text, what) in [
            (
                machine_id,
                "a machine id is not empty and holds no control character",
            ),
            (
                service_id,
                "a service id is not empty and holds no control character",
            ),
        ] {
            if text.is_empty() || text.chars().any(char::is_control) {
                return Err(Malformed::Invalid(what));
            }
        }
        let mut stated = format!("{machine_id}\n{service_id}\n").into_bytes();
        stated.extend_from_slice(extra);
        Ok(Self(Digest::of("myko/keyless-id/1", &stated)))
    }
}

impl DecisionId {
    /// What stands below the first decision of `owner`. It is also the name of
    /// the first list, which the founding holds.
    #[must_use]
    pub const fn founding(owner: &PrincipalId) -> Self {
        Self(owner.0)
    }
}

impl NodeId {
    #[must_use]
    pub fn of_first_key(key: &PublicKey) -> Self {
        Self(Digest::of("myko/node-id/1", key.to_string().as_bytes()))
    }
}

/// What a chain sits under: a principal's own records, or one top-level thing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Root {
    Principal(PrincipalId),
    Thing(ThingId),
}

impl Root {
    pub(crate) fn parse(text: &str) -> Result<Self, Malformed> {
        PrincipalId::parse(text)
            .map(Self::Principal)
            .or_else(|_| ThingId::parse(text).map(Self::Thing))
    }
}

impl fmt::Display for Root {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Principal(id) => fmt::Display::fmt(id, formatter),
            Self::Thing(id) => fmt::Display::fmt(id, formatter),
        }
    }
}

impl ChainId {
    #[must_use]
    pub fn of(key: &PublicKey, root: &Root) -> Self {
        Self(Digest::of(
            "myko/chain-id/1",
            format!("{key}\n{root}").as_bytes(),
        ))
    }
}

#[cfg(test)]
#[allow(clippy::panic_in_result_fn)]
mod tests {
    use super::*;
    use crate::key::{Keypair, Signer as _};

    #[test]
    fn a_node_id_is_76_characters_names_its_hash_and_is_not_the_key() -> Result<(), Malformed> {
        let key = Keypair::from_seed(&[1; 32]).public();
        let id = NodeId::of_first_key(&key);
        let text = id.to_string();
        assert_eq!(text.len(), 76);
        assert!(text.starts_with("node-blake3:"));
        assert!(!text.contains(key.to_string().trim_start_matches("ed25519:")));
        assert_eq!(NodeId::parse(&text)?, id);
        Ok(())
    }

    #[test]
    fn one_kind_of_id_never_reads_as_another() {
        let key = Keypair::from_seed(&[1; 32]).public();
        let text = NodeId::of_first_key(&key).to_string();
        assert!(EntryId::parse(&text).is_err());
        assert!(Root::parse(&text).is_err());
    }

    #[test]
    fn a_chain_is_one_key_under_one_root() {
        let (first, second) = (
            Keypair::from_seed(&[1; 32]).public(),
            Keypair::from_seed(&[2; 32]).public(),
        );
        let root = Root::Thing(ThingId(Digest::of("test", b"thing")));
        let other = Root::Thing(ThingId(Digest::of("test", b"other")));
        assert_eq!(ChainId::of(&first, &root), ChainId::of(&first, &root));
        assert_ne!(ChainId::of(&first, &root), ChainId::of(&second, &root));
        assert_ne!(ChainId::of(&first, &root), ChainId::of(&first, &other));
    }
}
