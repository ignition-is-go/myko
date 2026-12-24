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

impl<T: chrono::TimeZone> Stored for chrono::DateTime<T> {
    fn stored(_: &mut Shapes) -> String {
        "instant".to_owned()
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
