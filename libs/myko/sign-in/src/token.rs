//! An ID token, checked against keys the caller holds.
//!
//! It is `OpenID` Connect's own token, signed with RS256, which every provider
//! must offer. The provider is never called.

use std::{collections::BTreeSet, fmt};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use myko_entry::{IssuerKey, IssuerKeys, Millis, WallTime};
use rsa::{
    BigUint, Pkcs1v15Sign, RsaPublicKey,
    sha2::{Digest as _, Sha256},
    traits::PublicKeyParts as _,
};
use serde::{
    Deserialize, Deserializer,
    de::{DeserializeOwned, MapAccess, Visitor},
};
use serde_json::Value;

/// RFC 7518 section 3.3: a key of 2048 bits or larger must be used.
const SMALLEST_KEY: usize = 2048;

/// Why a token is not the sign-in it was handed over as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum BadToken {
    #[error("the token is not in the form of a signed ID token")]
    Form,
    #[error("the token is signed another way than RS256")]
    Algorithm,
    #[error("none of the keys held for the provider is the one the token names")]
    UnknownKey,
    #[error("the key is not a usable RSA key")]
    UnusableKey,
    #[error("the provider's key did not sign the token")]
    Signature,
    #[error("the token is from another provider")]
    Issuer,
    #[error("the token was issued to another page")]
    Client,
    #[error("the token was made for something else")]
    Nonce,
    #[error("the token names another account")]
    Account,
    #[error("the keys held for the provider were too old when it issued the token")]
    StaleKeys,
}

/// What a genuine token says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Claims {
    pub subject: String,
    pub issued: WallTime,
    pub expires: WallTime,
    /// When the provider last asked for the person. `None` when it does not
    /// say, and then the token is no proof that anybody was there.
    pub person_seen: Option<WallTime>,
}

impl Claims {
    /// Whether the provider asked for the person no more than `within`
    /// before it issued the token.
    #[must_use]
    pub fn person_was_there(&self, within: Millis) -> bool {
        self.person_seen
            .and_then(|seen| self.issued.0.checked_sub(seen.0))
            .is_some_and(|age| age <= within.0)
    }
}

/// What a claim may hold.
#[derive(Clone, Copy)]
enum Holds {
    /// Text that this side fixed, so it is compared and holds nothing else.
    Known,
    /// The account, as the owner's login names it: ASCII, and no mail
    /// address.
    Account,
    /// An id or a class: visible ASCII, and no mail address.
    Id,
    Ids,
    Time,
    /// Half of a SHA-256 hash in base64url.
    HalfHash,
}

/// The claims a token may hold, and there is no other. An entry is kept for
/// good, and a token cannot be cut without breaking its signature, so a token
/// that says anything else goes into none.
///
/// A list of the claims that name a person would never be whole, since a
/// provider may call a name whatever it likes.
const ALLOWED: [(&str, Holds); 15] = [
    // `OpenID` Connect Core 1.0, section 2.
    ("iss", Holds::Known),
    ("sub", Holds::Account),
    ("aud", Holds::Known),
    ("azp", Holds::Known),
    ("nonce", Holds::Known),
    ("iat", Holds::Time),
    ("exp", Holds::Time),
    ("auth_time", Holds::Time),
    ("acr", Holds::Id),
    ("amr", Holds::Ids),
    // `OpenID` Connect Core 1.0, sections 3.1.3.6 and 3.3.2.11.
    ("at_hash", Holds::HalfHash),
    ("c_hash", Holds::HalfHash),
    // `OpenID` Connect Front-Channel Logout 1.0, section 3.
    ("sid", Holds::Id),
    // RFC 7519, sections 4.1.5 and 4.1.7.
    ("nbf", Holds::Time),
    ("jti", Holds::Id),
];

/// The header parameters a token may hold: RFC 7515, sections 4.1.1, 4.1.4 and
/// 4.1.7 to 4.1.9.
const ALLOWED_IN_HEAD: [(&str, Holds); 5] = [
    ("alg", Holds::Id),
    ("kid", Holds::Id),
    ("x5t", Holds::Id),
    ("x5t#S256", Holds::Id),
    ("typ", Holds::Id),
];

impl Holds {
    fn fits(self, value: &Value) -> bool {
        let is_id = |value: &Value| {
            value.as_str().is_some_and(|text| {
                text.bytes()
                    .all(|byte| byte.is_ascii_graphic() && byte != b'@')
            })
        };
        match (self, value) {
            (Self::Known, Value::Array(all)) => all.iter().all(Value::is_string),
            (Self::Known, value) => value.is_string(),
            (Self::Account, value) => value
                .as_str()
                .is_some_and(|text| text.is_ascii() && !text.contains('@')),
            (Self::Id, value) => is_id(value),
            (Self::Ids, Value::Array(all)) => all.iter().all(is_id),
            (Self::Ids, _) => false,
            (Self::Time, value) => value.is_u64(),
            (Self::HalfHash, value) => value.as_str().is_some_and(|text| {
                URL_SAFE_NO_PAD
                    .decode(text)
                    .is_ok_and(|hash| hash.len() == 16)
            }),
        }
    }
}

/// The members of a JSON object, each as often as it is written. A map keeps
/// one of two with one name, and would hide the other.
struct Members(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(from: D) -> Result<Self, D::Error> {
        struct Each;
        impl<'de> Visitor<'de> for Each {
            type Value = Members;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                let mut members = Vec::new();
                while let Some(member) = map.next_entry()? {
                    members.push(member);
                }
                Ok(Members(members))
            }
        }
        from.deserialize_map(Each)
    }
}

/// The first claim or header parameter in `token` that a sign-in has no use
/// for, or that holds what it should not, if any does. Such a token may name
/// the person, so no entry carries it. See [`ALLOWED`].
///
/// # Errors
///
/// Refuses what is not in the form of a token, and one with two claims of one
/// name.
pub fn unexpected_claim(token: &str) -> Result<Option<String>, BadToken> {
    let mut parts = token.split('.');
    let (Some(head), Some(payload), Some(signature), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(BadToken::Form);
    };
    URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| BadToken::Form)?;
    for (part, allowed) in [
        (head, ALLOWED_IN_HEAD.as_slice()),
        (payload, ALLOWED.as_slice()),
    ] {
        let Members(members) = read(part)?;
        let mut seen = BTreeSet::new();
        for (name, value) in members {
            let holds = allowed.iter().find(|(known, _)| *known == name);
            if holds.is_none_or(|(_, holds)| !holds.fits(&value)) {
                return Ok(Some(name));
            }
            if !seen.insert(name) {
                return Err(BadToken::Form);
            }
        }
    }
    Ok(None)
}

#[derive(Deserialize)]
struct Head {
    alg: String,
    kid: Option<String>,
    /// Extensions that a reader must understand. This one understands none.
    crit: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Payload {
    iss: String,
    sub: String,
    aud: Audience,
    azp: Option<String>,
    nonce: Option<String>,
    iat: u64,
    exp: u64,
    auth_time: Option<u64>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

impl Payload {
    /// Whether the token was issued to `client` and to nobody beside it.
    fn is_for(&self, client: &str) -> bool {
        let sole = match &self.aud {
            Audience::One(one) => one == client,
            Audience::Many(many) => matches!(many.as_slice(), [one] if one == client),
        };
        sole && self.azp.as_deref().is_none_or(|party| party == client)
    }
}

fn read<T: DeserializeOwned>(part: &str) -> Result<T, BadToken> {
    let bytes = URL_SAFE_NO_PAD.decode(part).map_err(|_| BadToken::Form)?;
    serde_json::from_slice(&bytes).map_err(|_| BadToken::Form)
}

fn signed_with(key: &IssuerKey, signed: &str, signature: &[u8]) -> Result<(), BadToken> {
    let modulus = BigUint::from_bytes_be(&key.modulus);
    let bits = modulus.bits();
    let key = RsaPublicKey::new_with_max_size(modulus, BigUint::from_bytes_be(&key.exponent), bits)
        .map_err(|_| BadToken::UnusableKey)?;
    if key.n().bits() < SMALLEST_KEY {
        return Err(BadToken::UnusableKey);
    }
    key.verify(
        Pkcs1v15Sign::new::<Sha256>(),
        &Sha256::digest(signed.as_bytes()),
        signature,
    )
    .map_err(|_| BadToken::Signature)
}

/// Reads `token` as a sign-in at `client` for `nonce`, signed with one of
/// `known`, keys that were not too old when the provider issued it.
///
/// It reads no clock. Whether the token is still good to start something new
/// is for the node that is handed it: see [`Claims::expires`].
///
/// # Errors
///
/// Says which check failed.
pub fn check(
    token: &str,
    known: &IssuerKeys,
    client: &str,
    nonce: &str,
) -> Result<Claims, BadToken> {
    let (signed, signature) = token.rsplit_once('.').ok_or(BadToken::Form)?;
    let (head, payload) = signed.split_once('.').ok_or(BadToken::Form)?;
    let head: Head = read(head)?;
    if head.alg != "RS256" || head.crit.is_some() {
        return Err(BadToken::Algorithm);
    }
    let key = match (&head.kid, known.keys()) {
        (Some(id), keys) => keys.iter().find(|key| *key.id == **id),
        (None, [only]) => Some(only),
        (None, _) => None,
    }
    .ok_or(BadToken::UnknownKey)?;
    let signature = URL_SAFE_NO_PAD
        .decode(signature)
        .map_err(|_| BadToken::Form)?;
    signed_with(key, signed, &signature)?;
    let payload: Payload = read(payload)?;
    if payload.iss != *known.issuer {
        return Err(BadToken::Issuer);
    }
    if !payload.is_for(client) {
        return Err(BadToken::Client);
    }
    if payload.nonce.as_deref() != Some(nonce) {
        return Err(BadToken::Nonce);
    }
    let time = |seconds: u64| {
        seconds
            .checked_mul(1000)
            .map(WallTime)
            .ok_or(BadToken::Form)
    };
    let issued = time(payload.iat)?;
    if issued > known.not_after {
        return Err(BadToken::StaleKeys);
    }
    Ok(Claims {
        subject: payload.sub,
        issued,
        expires: time(payload.exp)?,
        person_seen: payload.auth_time.map(time).transpose()?,
    })
}
