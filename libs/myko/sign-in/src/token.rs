//! An ID token, checked against keys the caller holds.
//!
//! It is `OpenID` Connect's own token, signed with RS256, which every provider
//! must offer. The provider is never called.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use myko_entry::{IssuerKey, IssuerKeys, Millis, WallTime};
use rsa::{
    BigUint, Pkcs1v15Sign, RsaPublicKey,
    sha2::{Digest as _, Sha256},
    traits::PublicKeyParts as _,
};
use serde::{Deserialize, de::DeserializeOwned};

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

/// The claims that say who a person is to somebody who does not know the
/// account: those of `OpenID` Connect Core section 5.1, and the names that
/// common providers give the same things.
const PERSONAL: [&str; 29] = [
    "address",
    "birthdate",
    "email",
    "email_verified",
    "emails",
    "family_name",
    "first_name",
    "full_name",
    "gender",
    "given_name",
    "last_name",
    "login",
    "mail",
    "middle_name",
    "mobile",
    "name",
    "nickname",
    "phone",
    "phone_number",
    "phone_number_verified",
    "picture",
    "preferred_username",
    "profile",
    "surname",
    "unique_name",
    "upn",
    "username",
    "verified_email",
    "website",
];

/// The first claim in `token` that names the person, if any does. An entry
/// is kept for good, and a token cannot be cut without breaking its
/// signature, so such a token goes into none.
///
/// A claim with a prefix, as `https://example.com/email`, counts by its last
/// part. A mail address counts in any claim, the subject among them.
///
/// # Errors
///
/// Refuses what is not in the form of a token.
pub fn names_the_person(token: &str) -> Result<Option<String>, BadToken> {
    let payload = token.split('.').nth(1).ok_or(BadToken::Form)?;
    let claims: serde_json::Map<String, serde_json::Value> = read(payload)?;
    Ok(claims
        .into_iter()
        .find(|(claim, value)| {
            let name = claim.rsplit(['/', ':']).next().unwrap_or(claim);
            let is_address = value.as_str().is_some_and(|text| text.contains('@'))
                && !matches!(claim.as_str(), "iss" | "aud" | "azp" | "nonce");
            PERSONAL.contains(&name.to_ascii_lowercase().as_str()) || is_address
        })
        .map(|(claim, _)| claim))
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
