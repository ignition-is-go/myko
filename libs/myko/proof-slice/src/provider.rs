//! An outside provider that people sign in with, in memory.

use std::{
    collections::BTreeMap,
    sync::{Arc, LazyLock},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use myko_entry::{Digest, IssuerKey, WallTime};
use rsa::{
    BigUint, Pkcs1v15Sign, RsaPrivateKey,
    sha2::{Digest as _, Sha256},
    traits::PublicKeyParts as _,
};
use serde_json::{Value, json};

use crate::mesh::Outcome;

/// The two primes of each key. They were made for these tests and are used
/// nowhere else, so nothing here is a secret.
const PRIMES: [(&str, &str); 4] = [
    (
        "\
         ed54df2b30b29fcdb0185fcd94c718276b0a41477d415f5edccc2ab3abb68b3e\
         35e5b3638898a8e3ca300816e6d22887a05ea61c6fd8d1f52ddc7a008ab35752\
         e3d1dbc0f23107e9f7bda9255c9a7ff976144dd8049a0cc127f5a5eed8f5ba19\
         2f9f15655ee577c0fab1faaf93f824036909b84782cf20f6b940a0af9972fe85\
",
        "\
         d2d23099410cfe171a6dcee930891e389f8db0758d8f49781ce420731370ca24\
         d83ecb3fd13ed8b226e9517e3cd6c558fd63120b1234c3447316e5c0f2edb5ca\
         e8465aab71004e22ba6c047d7cfbb254d6e5b8c76372ee4c884245a1976d6bd8\
         8750037cfb5a63136802d7e01895e020717944b95c65ae450aee7900edaac5b9\
",
    ),
    (
        "\
         fd9f54b8558bf10669c82f5ea60a753edf90d5f7bea7f183ca971865da5ba26b\
         c60282c5f33792513fc7db5a7dfc35025092bdacec1a69000cfa9d1258686478\
         833febb43f153037bccc2b544243b0bfa488feb65b693a3e837247271f75e688\
         4564a276b7676a5d339e84b47b57bd8951cd229df79dad5d833c9cfc03d4b8bd\
",
        "\
         fb84b1eb3bbf3c1a13b556cd7b99db8fb207c535d5ed53e91c60ecb3eb0dc954\
         c8896d1ba4cfe9aeb9078d0b25c336f6d11a69558b7edbc51b36fa2b12989795\
         a30ceb6cbeb666756011bad3932c1cdd9a952d86aad34e9d3db4e78eb3d59563\
         0a6f9fa874f718ae692d79a95ccdba5952022b037ff68bd07b3ffdf2b8b8b8ab\
",
    ),
    (
        "\
         cf43267d36ab7535162efa214aeb70e4e63abb062576382a43e6f2cc623bbe77\
         36f40d41a4b852f07544074f78f31f5d53b0ac7b765d624bee1ecb65101f7ee7\
         c1c4de463ee8d49a86de8bc8a44cb0e4718e3607de92da71fca9699025dd2498\
         3af057247410256ddc6293bbd933637f12c4a1bbdd9d6d2e0dc206c9fc78477f\
",
        "\
         cdcd3edca666f36e273e4cc7ce8e5d282484c7ba2d43af9d4c4c777fdd97d48c\
         9737c4a7d394ec7488ebc1478db707925ae8b5d07af2953ca20d75ded27b335c\
         0ba4b19124905e0719f30e739846ddf74a21768257127652a9ecb99231b49111\
         ec12c29eef454ae50d389e84ed7039de1ec88fa7c76078996034e6525a9837dd\
",
    ),
    // This one is of 1024 bits, and too short.
    (
        "\
         fd1747195bfa5c5ed8bdebcfc5b4e6ac30dee3650f6d1b70bfab810b57d66a7f\
         0074a197c22f01e346cf4444e569064d96e35880531686d69dd46d97cfe242eb\
",
        "\
         e57cefbff5f97c96bfd2086f0dd3f49b78468602fcf687b9fb27dee6ff4bb294\
         f56fc872830d892019d43b407c645bfd436352c3409fa0abeebb848ddf735d05\
",
    ),
];

static KEYS: LazyLock<Vec<RsaPrivateKey>> = LazyLock::new(|| {
    let number = |digits: &str| BigUint::parse_bytes(digits.as_bytes(), 16);
    PRIMES
        .iter()
        .filter_map(|(p, q)| {
            RsaPrivateKey::from_p_q(number(p)?, number(q)?, BigUint::from(65_537_u32)).ok()
        })
        .collect()
});

/// What a provider says in a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    pub client: Arc<str>,
    pub subject: Arc<str>,
    pub nonce: String,
    pub issued: WallTime,
    /// When it last asked for the person.
    pub person_seen: Option<WallTime>,
    /// An address that it adds, though no page asks for one.
    pub mail: Option<Arc<str>>,
}

/// A provider and every token it ever issued, with the number of the key it
/// signed each with. A plain reference looks a
/// token up here instead of checking its signature.
#[derive(Debug, Clone)]
pub struct Provider {
    pub issuer: Arc<str>,
    pub issued: BTreeMap<Arc<str>, (usize, Said)>,
}

impl Provider {
    #[must_use]
    pub fn new(issuer: &str) -> Self {
        Self {
            issuer: issuer.into(),
            issued: BTreeMap::new(),
        }
    }

    /// The public half of the provider's key number `which`.
    pub fn key(which: usize) -> Outcome<IssuerKey> {
        let key = KEYS.get(which).ok_or("no such key")?;
        Ok(IssuerKey {
            id: format!("key-{which}").into(),
            modulus: key.n().to_bytes_be().into(),
            exponent: key.e().to_bytes_be().into(),
        })
    }

    /// The token for `said`, signed with key number `which`.
    pub fn issue(&mut self, which: usize, said: Said) -> Outcome<Arc<str>> {
        let mut claims = json!({
            "iss": *self.issuer,
            "sub": *said.subject,
            "aud": *said.client,
            "nonce": said.nonce,
            "iat": said.issued.0 / 1000,
            "exp": (said.issued.0 / 1000).saturating_add(300),
        });
        if let (Some(seen), Some(claims)) = (said.person_seen, claims.as_object_mut()) {
            claims.insert("auth_time".to_owned(), (seen.0 / 1000).into());
        }
        if let (Some(mail), Some(claims)) = (&said.mail, claims.as_object_mut()) {
            claims.insert("email".to_owned(), (**mail).into());
        }
        let token = Self::sign(
            which,
            &json!({"alg": "RS256", "kid": format!("key-{which}")}),
            &claims,
        )?;
        self.issued.insert(Arc::clone(&token), (which, said));
        Ok(token)
    }

    /// Any head and claims signed with key number `which`.
    pub fn sign(which: usize, head: &Value, claims: &Value) -> Outcome<Arc<str>> {
        let part = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
        let signed = format!("{}.{}", part(head), part(claims));
        let signature = KEYS.get(which).ok_or("no such key")?.sign(
            Pkcs1v15Sign::new::<Sha256>(),
            &Sha256::digest(signed.as_bytes()),
        );
        let signature = signature.map_err(|error| error.to_string())?;
        Ok(format!("{signed}.{}", URL_SAFE_NO_PAD.encode(signature)).into())
    }

    /// The token of a person who signed in at this moment on the page the
    /// provider knows as `client`.
    pub fn sign_in(
        &mut self,
        client: &Arc<str>,
        subject: &Arc<str>,
        nonce: &Digest,
        now: WallTime,
    ) -> Outcome<Arc<str>> {
        self.issue(
            0,
            Said {
                client: Arc::clone(client),
                subject: Arc::clone(subject),
                nonce: nonce.to_string(),
                issued: now,
                person_seen: Some(now),
                mail: None,
            },
        )
    }
}
