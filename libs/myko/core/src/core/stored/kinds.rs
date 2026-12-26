//! The forms of the types that `std` and this crate's dependencies define.

use std::{
    borrow::Cow,
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    marker::PhantomData,
    rc::Rc,
    sync::Arc,
};

use super::{Shapes, Stored};

macro_rules! plain {
    ($($form:literal: $($ty:ty),+;)+) => {
        $($(impl Stored for $ty {
            fn stored(_: &mut Shapes) -> String {
                $form.to_owned()
            }
        })+)+
    };
}

plain! {
    "bool": bool;
    "char": char;
    "string": str, String, std::path::Path, std::path::PathBuf;
    "i8": i8;
    "i16": i16;
    "i32": i32;
    "i64": i64, isize;
    "i128": i128;
    "u8": u8;
    "u16": u16;
    "u32": u32;
    "u64": u64, usize;
    "u128": u128;
    "f32": f32;
    "f64": f64;
    "null": ();
    "any": serde_json::Value;
    "map<string, any>": serde_json::Map<String, serde_json::Value>;
    "duration": std::time::Duration;
    "system time": std::time::SystemTime;
    "ip": std::net::IpAddr;
    "ipv4": std::net::Ipv4Addr;
    "ipv6": std::net::Ipv6Addr;
    "socket address": std::net::SocketAddr;
    "uuid": uuid::Uuid;
    "url": url::Url;
    "date": chrono::NaiveDate;
    "time": chrono::NaiveTime;
    "date and time": chrono::NaiveDateTime;
    "instant": chrono::DateTime<chrono::Utc>;
    "instant with its offset": chrono::DateTime<chrono::FixedOffset>;
    "instant in local time": chrono::DateTime<chrono::Local>;
}

macro_rules! through {
    ($($holder:ident),+) => {
        $(impl<T: Stored + ?Sized> Stored for $holder<T> {
            fn stored(shapes: &mut Shapes) -> String {
                T::stored(shapes)
            }
        })+
    };
}

through!(Arc, Rc, Box);

impl<T: Stored> Stored for Cell<T> {
    fn stored(shapes: &mut Shapes) -> String {
        T::stored(shapes)
    }
}

impl<T: Stored> Stored for RefCell<T> {
    fn stored(shapes: &mut Shapes) -> String {
        T::stored(shapes)
    }
}

impl<T: Stored + ToOwned + ?Sized> Stored for Cow<'_, T> {
    fn stored(shapes: &mut Shapes) -> String {
        T::stored(shapes)
    }
}

impl<T: Stored + ?Sized> Stored for &T {
    fn stored(shapes: &mut Shapes) -> String {
        T::stored(shapes)
    }
}

impl<T: ?Sized> Stored for PhantomData<T> {
    fn stored(_: &mut Shapes) -> String {
        "null".to_owned()
    }
}

#[cfg(feature = "ordered-float")]
impl<T: Stored> Stored for ordered_float::OrderedFloat<T> {
    fn stored(shapes: &mut Shapes) -> String {
        T::stored(shapes)
    }
}

impl<T: Stored> Stored for Option<T> {
    fn stored(shapes: &mut Shapes) -> String {
        format!("{}?", T::stored(shapes))
    }
}

fn list<T: Stored + ?Sized>(shapes: &mut Shapes) -> String {
    format!("list<{}>", T::stored(shapes))
}

impl<T: Stored> Stored for [T] {
    fn stored(shapes: &mut Shapes) -> String {
        list::<T>(shapes)
    }
}

impl<T: Stored> Stored for Vec<T> {
    fn stored(shapes: &mut Shapes) -> String {
        list::<T>(shapes)
    }
}

impl<T: Stored> Stored for VecDeque<T> {
    fn stored(shapes: &mut Shapes) -> String {
        list::<T>(shapes)
    }
}

impl<T: Stored, const N: usize> Stored for [T; N] {
    fn stored(shapes: &mut Shapes) -> String {
        format!("[{}; {N}]", T::stored(shapes))
    }
}

impl<T: Stored> Stored for BTreeSet<T> {
    fn stored(shapes: &mut Shapes) -> String {
        format!("set<{}>", T::stored(shapes))
    }
}

impl<T: Stored, S> Stored for HashSet<T, S> {
    fn stored(shapes: &mut Shapes) -> String {
        format!("set<{}>", T::stored(shapes))
    }
}

fn map<K: Stored, V: Stored>(shapes: &mut Shapes) -> String {
    let key = K::stored(shapes);
    format!("map<{key}, {}>", V::stored(shapes))
}

impl<K: Stored, V: Stored> Stored for BTreeMap<K, V> {
    fn stored(shapes: &mut Shapes) -> String {
        map::<K, V>(shapes)
    }
}

impl<K: Stored, V: Stored, S> Stored for HashMap<K, V, S> {
    fn stored(shapes: &mut Shapes) -> String {
        map::<K, V>(shapes)
    }
}

macro_rules! tuples {
    ($(($($part:ident),+);)+) => {
        $(impl<$($part: Stored),+> Stored for ($($part,)+) {
            fn stored(shapes: &mut Shapes) -> String {
                let parts = [$($part::stored(shapes)),+];
                format!("({})", parts.join(", "))
            }
        })+
    };
}

tuples! {
    (A);
    (A, B);
    (A, B, C);
    (A, B, C, D);
    (A, B, C, D, E);
    (A, B, C, D, E, F);
}

#[cfg(test)]
#[allow(clippy::panic, reason = "tests")]
mod tests {
    use std::time::Duration;

    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::{Value, json};

    use super::*;

    fn is<T: Stored + Serialize + DeserializeOwned>(form: &str, text: &Value) {
        assert_eq!(T::stored(&mut Shapes::default()), form);
        let read: T = serde_json::from_value(text.clone()).unwrap_or_else(|error| {
            panic!("{form} does not read {text}: {error}");
        });
        assert_eq!(
            serde_json::to_value(read).ok().as_ref(),
            Some(text),
            "{form}"
        );
        let made = crate::stored::fit::values_of(form, &std::collections::BTreeMap::new());
        assert!(!made.is_empty(), "{form}");
        for value in made {
            let read = serde_json::from_value::<T>(value.clone());
            assert!(read.is_ok(), "{form} does not read {value}");
        }
    }

    /// Another crate decides what is stored for these. When one of them stores
    /// something else, its form here needs another text.
    #[test]
    fn the_types_of_other_crates_are_stored_as_their_form_says() {
        is::<i8>("i8", &json!(-1));
        is::<i16>("i16", &json!(-1));
        is::<i32>("i32", &json!(-1));
        is::<i64>("i64", &json!(-1));
        is::<i128>("i128", &json!(-1));
        is::<u8>("u8", &json!(1));
        is::<u16>("u16", &json!(1));
        is::<u32>("u32", &json!(1));
        is::<u64>("u64", &json!(1));
        is::<u128>("u128", &json!(1));
        is::<f32>("f32", &json!(0.5));
        is::<String>("string", &json!("a"));
        is::<Value>("any", &json!({}));
        is::<Duration>("duration", &json!({ "secs": 1, "nanos": 5 }));
        is::<std::time::SystemTime>(
            "system time",
            &json!({ "secs_since_epoch": 1, "nanos_since_epoch": 5 }),
        );
        is::<std::net::IpAddr>("ip", &json!("::1"));
        is::<std::net::Ipv4Addr>("ipv4", &json!("10.0.0.1"));
        is::<std::net::Ipv6Addr>("ipv6", &json!("::1"));
        is::<std::net::SocketAddr>("socket address", &json!("10.0.0.1:80"));
        is::<uuid::Uuid>("uuid", &json!("6d796b6f-2073-746f-7265-642074797065"));
        is::<chrono::NaiveDate>("date", &json!("2026-12-24"));
        is::<chrono::NaiveTime>("time", &json!("10:11:12.500"));
        is::<chrono::NaiveDateTime>("date and time", &json!("2026-12-24T10:11:12.500"));
        is::<chrono::DateTime<chrono::Utc>>("instant", &json!("2026-12-24T10:11:12.500Z"));
        is::<chrono::DateTime<chrono::FixedOffset>>(
            "instant with its offset",
            &json!("2026-12-24T10:11:12.500+02:00"),
        );
        is::<Option<Vec<[u8; 2]>>>("list<[u8; 2]>?", &json!([[1, 2]]));
        is::<BTreeMap<u8, BTreeSet<char>>>("map<u8, set<char>>", &json!({ "1": ["a"] }));
        is::<(bool, f64, ())>("(bool, f64, null)", &json!([true, 0.5, null]));
        #[cfg(feature = "ordered-float")]
        is::<ordered_float::OrderedFloat<f64>>("f64", &json!(0.5));
    }
}
