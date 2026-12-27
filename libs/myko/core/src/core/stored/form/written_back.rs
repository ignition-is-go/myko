//! Rows that one build stored, read by another one and written back.
//!
//! The rule under test is of values, so nothing here asks a form what a value
//! means. A type says it itself: [`Drawn::means`] gives every part of a value
//! as the program has it. A row that is served must mean the same to the build
//! that stored it, before and after the other one wrote it back.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt::Write as _,
    hash::Hash,
    net::IpAddr,
    time::{Duration, SystemTime},
};

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Utc};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use uuid::Uuid;

use super::{
    super::{Stored, StoredItem, check::Code, file::File},
    *,
};
use crate::Stored;

const PAIRS_ENV: &str = "MYKO_STORED_PAIRS";
const SEED_ENV: &str = "MYKO_STORED_SEED";

struct Dice(u64);

impl Dice {
    const fn next(&mut self) -> u64 {
        // splitmix64
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, end: usize) -> usize {
        usize::try_from(self.next() % u64::try_from(end).unwrap()).unwrap()
    }

    fn one<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len())]
    }
}

trait Drawn: Sized {
    fn drawn(dice: &mut Dice) -> Self;
    /// Every part of the value. Two values that differ in any have other texts.
    fn means(&self) -> String;
}

/// Types whose `Debug` shows every bit of a value.
macro_rules! drawn {
    ($($ty:ty: |$dice:ident| $value:expr;)+) => {
        $(impl Drawn for $ty {
            fn drawn($dice: &mut Dice) -> Self {
                $value
            }
            fn means(&self) -> String {
                format!("{self:?}")
            }
        })+
    };
}

/// A number of the type: one at an end, a small one, or any.
macro_rules! whole {
    ($($ty:ident),+) => {
        drawn! {
            $($ty: |dice| {
                #[allow(
                    clippy::as_conversions,
                    clippy::cast_possible_truncation,
                    clippy::cast_possible_wrap,
                    reason = "any number will do"
                )]
                let any = dice.next() as $ty;
                dice.one(&[$ty::MIN, $ty::MAX, 0, 1, 7, 100, any, any >> ($ty::BITS / 2)])
            };)+
        }
    };
}

whole!(i8, i16, i32, i64, u8, u16, u32, u64);

const TEXTS: [&str; 20] = [
    "",
    "a",
    "b",
    "Red",
    "Green",
    "1",
    "01",
    "0.1",
    "true",
    "null",
    "é",
    "10.0.0.1",
    "2026-12-24T10:11:12.500Z",
    "2026-12-24T10:11:12.500+00:00",
    "2026-12-24T12:11:12.500+02:00",
    "2026-12-24T10:11:12.5",
    "2026-12-24",
    "6D796B6F-2073-746F-7265-642074797065",
    "6d796b6f-2073-746f-7265-642074797065",
    "https://example.com",
];

fn at(dice: &mut Dice) -> DateTime<Utc> {
    let nanos = dice.one(&[0, 5, 500_000_000, 123_456_789]);
    let seconds = dice.one(&[0, -1, 1_766_571_072, 253_402_300_799]);
    DateTime::from_timestamp(seconds, nanos).unwrap()
}

drawn! {
    (): |_dice| ();
    bool: |dice| dice.below(2) == 0;
    char: |dice| dice.one(&['a', '1', '"', '😀']);
    String: |dice| dice.one(&TEXTS).to_owned();
    // Outside of 64 bits there is no JSON value of it, so none is stored.
    i128: |dice| i128::from(i64::drawn(dice));
    u128: |dice| u128::from(u64::drawn(dice));
    f32: |dice| {
        let any = f32::from_bits(u32::drawn(dice));
        dice.one(&[0.0, -0.0, 0.1, 0.5, 7.0, 16_777_216.0, f32::MAX, f32::MIN_POSITIVE, any])
    };
    f64: |dice| {
        let any = f64::from_bits(dice.next());
        dice.one(&[
            0.0, -0.0, 0.1, 0.5, 7.0, 16_777_217.0, 9_007_199_254_740_992.0, 1e300, 5e-324, any,
        ])
    };
    Value: |dice| match dice.below(8) {
        0 => Value::Null,
        1 => json!(i64::drawn(dice)),
        2 => json!(f64::drawn(dice)),
        3 => json!({ "x": i64::drawn(dice), "y": dice.one(&TEXTS) }),
        4 => json!(["b", "a", 1]),
        5 => json!({ "steps": ["b", "a"] }),
        _ => json!(dice.one(&TEXTS)),
    };
    Duration: |dice| Duration::new(dice.one(&[0, 1, u64::MAX]), dice.one(&[0, 5, 999_999_999]));
    SystemTime: |dice| SystemTime::UNIX_EPOCH + Duration::new(7, dice.one(&[0, 5]));
    DateTime<Utc>: |dice| at(dice);
    DateTime<FixedOffset>: |dice| {
        let offset = FixedOffset::east_opt(dice.one(&[0, 7_200, -34_200])).unwrap();
        at(dice).with_timezone(&offset)
    };
    NaiveDateTime: |dice| at(dice).naive_utc();
    NaiveDate: |dice| at(dice).date_naive();
    NaiveTime: |dice| at(dice).time();
    Uuid: |dice| Uuid::from_u128(u128::from(dice.next()));
    IpAddr: |dice| dice.one(&["10.0.0.1", "::1"]).parse().unwrap();
}

impl<T: Drawn> Drawn for Option<T> {
    fn drawn(dice: &mut Dice) -> Self {
        (dice.below(3) > 0).then(|| T::drawn(dice))
    }
    fn means(&self) -> String {
        self.as_ref().map_or_else(
            || "none".to_owned(),
            |value| format!("some {}", value.means()),
        )
    }
}

fn many<T: Drawn, C: FromIterator<T>>(dice: &mut Dice) -> C {
    (0..dice.below(4)).map(|_| T::drawn(dice)).collect()
}

fn all<'a, T: Drawn + 'a>(values: impl Iterator<Item = &'a T>) -> Vec<String> {
    values.map(Drawn::means).collect()
}

impl<T: Drawn> Drawn for Vec<T> {
    fn drawn(dice: &mut Dice) -> Self {
        many(dice)
    }
    fn means(&self) -> String {
        format!("{:?}", all(self.iter()))
    }
}

impl<T: Drawn + Ord> Drawn for BTreeSet<T> {
    fn drawn(dice: &mut Dice) -> Self {
        many(dice)
    }
    fn means(&self) -> String {
        format!(
            "{:?}",
            all(self.iter()).into_iter().collect::<BTreeSet<_>>()
        )
    }
}

impl<T: Drawn + Eq + Hash> Drawn for HashSet<T> {
    fn drawn(dice: &mut Dice) -> Self {
        many(dice)
    }
    fn means(&self) -> String {
        format!(
            "{:?}",
            all(self.iter()).into_iter().collect::<BTreeSet<_>>()
        )
    }
}

impl<K: Drawn + Ord, V: Drawn> Drawn for BTreeMap<K, V> {
    fn drawn(dice: &mut Dice) -> Self {
        (0..dice.below(3))
            .map(|_| (K::drawn(dice), V::drawn(dice)))
            .collect()
    }
    fn means(&self) -> String {
        let pairs = self.iter().map(|(key, value)| (key.means(), value.means()));
        format!("{:?}", pairs.collect::<BTreeMap<_, _>>())
    }
}

impl<A: Drawn, B: Drawn> Drawn for (A, B) {
    fn drawn(dice: &mut Dice) -> Self {
        (A::drawn(dice), B::drawn(dice))
    }
    fn means(&self) -> String {
        format!("({}, {})", self.0.means(), self.1.means())
    }
}

impl<T: Drawn> Drawn for [T; 2] {
    fn drawn(dice: &mut Dice) -> Self {
        [T::drawn(dice), T::drawn(dice)]
    }
    fn means(&self) -> String {
        format!("{:?}", all(self.iter()))
    }
}

macro_rules! structs {
    ($($(#[$attr:meta])* $name:ident $(<$param:ident>)? {
        $($(#[$on:meta])* $field:ident: $ty:ty),* $(,)?
    })+) => {
        $(
            #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
            #[derive(Serialize, Deserialize, Stored)]
            $(#[$attr])*
            struct $name $(<$param>)? { $($(#[$on])* $field: $ty),* }

            impl $(<$param: Drawn>)? Drawn for $name $(<$param>)? {
                fn drawn(dice: &mut Dice) -> Self {
                    let _ = &dice;
                    Self { $($field: Drawn::drawn(dice)),* }
                }
                fn means(&self) -> String {
                    let mut text = String::new();
                    $(write!(text, "{}: {}, ", stringify!($field), self.$field.means()).unwrap();)*
                    text
                }
            }
        )+
    };
}

macro_rules! enums {
    ($($(#[$attr:meta])* $name:ident {
        $($(#[$on:meta])* $variant:ident $({ $field:ident: $ty:ty })?),* $(,)?
    })+) => {
        $(
            #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
            #[derive(Serialize, Deserialize, Stored)]
            $(#[$attr])*
            enum $name { $($(#[$on])* $variant $({ $field: $ty })?),* }

            impl Drawn for $name {
                fn drawn(dice: &mut Dice) -> Self {
                    let mut made = vec![$(Self::$variant $({ $field: <$ty>::drawn(dice) })?),*];
                    made.swap_remove(dice.below(made.len()))
                }
                fn means(&self) -> String {
                    format!("{self:?}")
                }
            }
        )+
    };
}

const fn five() -> i64 {
    5
}

#[expect(clippy::unnecessary_wraps, reason = "serde calls it")]
const fn some_five() -> Option<i64> {
    Some(5)
}

#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde calls it")]
const fn is_zero(value: &i64) -> bool {
    *value == 0
}

structs! {
    // Types inside.
    X { x: i64 }
    XText { x: String }
    XAndY { x: i64, y: i64 }
    XMaybeY { x: i64, y: Option<i64> }
    XDefaultY { x: i64, #[serde(default)] y: i64 }
    XFiveY { x: i64, #[serde(default = "five")] y: i64 }
    XOnly { #[serde(default)] x: i64, #[serde(skip_serializing_if = "Option::is_none")] y: Option<i64> }
    XRenamed { #[serde(alias = "x")] z: i64, #[serde(alias = "y")] w: Option<i64> }
    #[serde(deny_unknown_fields)]
    XStrict { x: i64 }
    Steps { steps: Vec<String> }
    StepSet { steps: BTreeSet<String> }
    StepHash { steps: Unordered }
    Seconds { #[stored_as("seconds", sample = 3)] x: i64 }
    Minutes { #[stored_as("minutes", sample = 3)] x: i64 }
    SecondsMinutes { x: Seconds, y: Minutes }
    MinutesSeconds { x: Minutes, y: Seconds }
    Pair<T> { x: T, y: Option<T> }

    // Rows.
    Plain { id: String, x: i64 }
    Small { id: String, x: i32 }
    Maybe { id: String, x: Option<i64> }
    MaybeOther { id: String, y: Option<i64> }
    MaybeFive { id: String, #[serde(default = "some_five")] x: Option<i64> }
    MaybeLeftOut { id: String, #[serde(skip_serializing_if = "Option::is_none")] x: Option<i64> }
    Zero { id: String, #[serde(default)] x: i64 }
    Five { id: String, #[serde(default = "five")] x: i64, y: Option<i64> }
    ZeroLeftOut { id: String, #[serde(default, skip_serializing_if = "is_zero")] x: i64 }
    FiveLeftOut { id: String, #[serde(default = "five", skip_serializing_if = "is_zero")] x: i64 }
    Renamed { id: String, #[serde(alias = "x")] z: Option<i64> }
    Swapped { id: String, #[serde(alias = "x")] y: Option<i64>, z: Option<i64> }
    #[serde(deny_unknown_fields)]
    Strict { id: String, x: Option<i64> }
    #[serde(default)]
    Whole { id: String, x: i64, y: Option<i64> }
    Flat { id: String, #[serde(flatten)] inner: XMaybeY }
    FlatSame { id: String, #[serde(flatten)] inner: XAndY }
    FlatFive { id: String, #[serde(flatten)] inner: XFiveY }
    FlatSteps { id: String, #[serde(flatten)] inner: Steps }
    FlatSet { id: String, #[serde(flatten)] inner: StepSet }
    FlatHash { id: String, #[serde(flatten)] inner: StepHash }
    FlatSeconds { id: String, #[serde(flatten)] inner: Seconds }
    FlatMinutes { id: String, #[serde(flatten)] inner: Minutes }
    OwnSeconds { id: String, #[stored_as("seconds", sample = 3)] x: i64 }
    OwnMinutes { id: String, #[stored_as("minutes", sample = 3)] x: i64 }
    OwnSteps { id: String, steps: Vec<String> }
    OwnSet { id: String, steps: BTreeSet<String> }
    Text { id: String, x: String }
    Unwritten { id: String, #[serde(default, skip_serializing)] x: i64 }
}

impl Default for Whole {
    fn default() -> Self {
        Self {
            id: "w".to_owned(),
            x: 9,
            y: Some(9),
        }
    }
}

/// A [`HashSet`] that can be in a type which is hashed.
#[derive(Clone, Debug, Serialize, Deserialize, Stored)]
struct Unordered(HashSet<String>);

impl Unordered {
    fn sorted(&self) -> BTreeSet<&String> {
        self.0.iter().collect()
    }
}
impl PartialEq for Unordered {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}
impl Eq for Unordered {}
impl PartialOrd for Unordered {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Unordered {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.sorted().cmp(&other.sorted())
    }
}
impl Hash for Unordered {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.sorted().hash(state);
    }
}
impl Drawn for Unordered {
    fn drawn(dice: &mut Dice) -> Self {
        Self(Drawn::drawn(dice))
    }
    fn means(&self) -> String {
        self.0.means()
    }
}

enums! {
    Color { Red, Blue, Green }
    ColorOrOther { Red, Blue, #[serde(other)] Unknown }
    Named { #[serde(alias = "Red")] Crimson, Blue, Green }
    Outside { Red { x: i64 }, Blue { x: Vec<String> }, Green }
    OutsideSet { Red { x: i64 }, Blue { x: BTreeSet<String> }, Green }
    #[serde(tag = "x")]
    Inside { Red { y: i64 }, Blue { y: Vec<String> }, Green }
    #[serde(tag = "x")]
    InsideSet { Red { y: i64 }, Blue { y: BTreeSet<String> }, #[serde(other)] Green }
    #[serde(tag = "x", content = "y")]
    Beside { Red { y: i64 }, Blue { y: Vec<String> }, Green }
    #[serde(tag = "x", content = "y")]
    BesideSet { Red { y: i64 }, Blue { y: BTreeSet<String> }, Green }
    #[serde(untagged)]
    Any { Red { x: i64 }, Blue { x: Vec<String> } }
    #[serde(untagged)]
    AnySet { Red { x: i64 }, Blue { x: BTreeSet<String> } }
}

/// A row with one field of the type that is looked at.
#[derive(Serialize, Deserialize, Stored)]
struct Holds<T> {
    id: String,
    value: T,
}

impl<T: Drawn> Drawn for Holds<T> {
    fn drawn(dice: &mut Dice) -> Self {
        Self {
            id: "a".to_owned(),
            value: T::drawn(dice),
        }
    }
    fn means(&self) -> String {
        self.value.means()
    }
}

/// One type that a build can give a row.
struct Kind {
    name: &'static str,
    form: Form,
    draw: fn(&mut Dice) -> Option<Row>,
    /// What it writes once it has read a row.
    again: fn(&Row) -> Option<Row>,
    /// What a row means to it.
    means: fn(&Row) -> Option<String>,
}

fn read<T: DeserializeOwned>(row: &Row) -> Option<T> {
    serde_json::from_value(Value::Object(row.clone())).ok()
}

fn written<T: Serialize>(value: &T) -> Option<Row> {
    match value.to_value() {
        Value::Object(row) => Some(row),
        _ => None,
    }
}

fn kind<T: Drawn + Serialize + DeserializeOwned + Stored>() -> Kind {
    let item = StoredItem {
        entity_type: "Row",
        package: "rows",
        shape: T::stored,
        reads: &[],
        was: &[],
    };
    let code = Code::new("1.0.0", vec![Box::leak(Box::new(item))], &[]);
    let file = code.record(&File::default(), None).unwrap();
    Kind {
        name: std::any::type_name::<T>(),
        form: Form::of("Row", &file.newest()["Row"]),
        draw: |dice| written(&T::drawn(dice)),
        again: |row| written(&read::<T>(row)?),
        means: |row| read::<T>(row).map(|value| value.means()),
    }
}

/// Each of the types alone and in each thing that can hold it: a list of rows
/// for each type, in one order.
macro_rules! held {
    ($($ty:ty),+ $(,)?) => {
        vec![$(vec![
            kind::<Holds<$ty>>(),
            kind::<Holds<Option<$ty>>>(),
            kind::<Holds<Vec<$ty>>>(),
            kind::<Holds<BTreeMap<String, $ty>>>(),
            kind::<Holds<BTreeMap<i32, $ty>>>(),
            kind::<Holds<BTreeMap<u8, $ty>>>(),
            kind::<Holds<($ty, i64)>>(),
            kind::<Holds<[$ty; 2]>>(),
            kind::<Holds<Vec<Option<$ty>>>>(),
            kind::<Holds<Pair<$ty>>>(),
        ]),+]
    };
}

fn all_held() -> Vec<Vec<Kind>> {
    held![
        (),
        bool,
        char,
        String,
        i8,
        i16,
        i32,
        i64,
        i128,
        u8,
        u16,
        u32,
        u64,
        u128,
        f32,
        f64,
        Value,
        Duration,
        SystemTime,
        DateTime<Utc>,
        DateTime<FixedOffset>,
        NaiveDateTime,
        NaiveDate,
        NaiveTime,
        Uuid,
        IpAddr,
        Vec<u8>,
        X,
        XText,
        XAndY,
        XMaybeY,
        XDefaultY,
        XFiveY,
        XOnly,
        XRenamed,
        XStrict,
        Steps,
        StepSet,
        StepHash,
        Seconds,
        Minutes,
        SecondsMinutes,
        MinutesSeconds,
        Color,
        ColorOrOther,
        Named,
        Outside,
        OutsideSet,
        Inside,
        InsideSet,
        Beside,
        BesideSet,
        Any,
        AnySet,
        Vec<String>,
        BTreeSet<String>,
        HashSet<String>,
        BTreeSet<i64>,
        BTreeSet<u8>,
        HashSet<i32>,
        Vec<BTreeSet<i64>>,
        BTreeSet<Vec<i64>>,
        BTreeSet<Steps>,
        BTreeSet<StepSet>,
        HashSet<StepHash>,
        BTreeSet<Color>,
        BTreeSet<ColorOrOther>,
    ]
}

macro_rules! rows {
    ($($ty:ty),+ $(,)?) => { vec![$(kind::<$ty>()),+] };
}

fn all_rows() -> Vec<Kind> {
    rows![
        Plain,
        Small,
        Maybe,
        MaybeOther,
        MaybeFive,
        MaybeLeftOut,
        Zero,
        Five,
        ZeroLeftOut,
        FiveLeftOut,
        Renamed,
        Swapped,
        Strict,
        Whole,
        Flat,
        FlatSame,
        FlatFive,
        FlatSteps,
        FlatSet,
        FlatHash,
        FlatSeconds,
        FlatMinutes,
        OwnSeconds,
        OwnMinutes,
        OwnSteps,
        OwnSet,
        Text,
        Unwritten,
    ]
}

type Tally = BTreeMap<&'static str, u64>;

/// `row`, which a build with the form `now` wrote, as the one with the form
/// `then` finds it: each value under the name that it had there, and none that
/// is new.
fn as_it_was(row: &Row, then: &Form, now: &Form) -> Row {
    let (then, now) = (
        Parts::of(then.shape().unwrap()),
        Parts::of(now.shape().unwrap()),
    );
    let mut old = Row::new();
    for (name, value) in row {
        let own = |had: &&String| !then.aliases.contains_key(had.as_str());
        let mut names = then.fields.keys().filter(own);
        let had = names.find(|had| *had != name && now.target(had) == name);
        if let Some(had) = had {
            old.insert(had.clone(), value.clone());
        } else if then.has_rest || then.fields.contains_key(name) {
            old.insert(name.clone(), value.clone());
        }
    }
    old
}

/// Whether the author said that the values of the two mean something else.
fn is_restated(one: &str, two: &str) -> bool {
    let words = |name: &str| {
        let at = ["Seconds", "Minutes"].map(|word| name.find(word));
        let is_first = |one: Option<usize>, two: Option<usize>| {
            one.is_some_and(|one| two.is_none_or(|two| one < two))
        };
        (is_first(at[0], at[1]), is_first(at[1], at[0]))
    };
    words(one) != words(two)
}

/// Stores a row of `then` and lets `now` read it.
fn round(then: &Kind, now: &Kind, dice: &mut Dice, tally: &mut Tally) {
    let mut row = (then.draw)(dice).unwrap();
    // An older build may have left out what this one reads without.
    let mut is_whole = true;
    let names: Vec<_> = row.keys().cloned().collect();
    for name in names {
        if dice.below(4) == 0 {
            let value = row.remove(&name).unwrap();
            if (then.means)(&row).is_none() {
                row.insert(name, value);
            } else {
                is_whole = false;
            }
        }
    }
    let count = |tally: &mut Tally, what| *tally.entry(what).or_default() += 1;
    let Some(before) = (then.means)(&row) else {
        // Such as a double that is not a number. It is stored as null.
        return count(tally, "not read by its own type");
    };
    let told = || {
        format!(
            "{} as {}: {}",
            then.name,
            now.name,
            Value::from(row.clone())
        )
    };
    let Some(again) = (now.again)(&row) else {
        return count(tally, "not read");
    };
    let after = (then.means)(&as_it_was(&again, &then.form, &now.form));
    let is_kept = after.as_ref() == Some(&before);

    let between = Between::new(&then.form, &now.form);
    let is_same_form = between.is_none();
    let is_exact = between.is_none_or(|between| between.is_read_exactly(&row, &again));
    if is_exact {
        assert!(
            is_kept,
            "{} became {}, {before} and {after:?}",
            told(),
            Value::from(again)
        );
        assert!(!is_restated(then.name, now.name), "{}", told());
    }
    count(
        tally,
        match (is_same_form, is_exact, is_kept) {
            (true, ..) => "of the same form",
            (_, true, _) => "served",
            (_, false, true) => "kept, though nothing would be lost",
            (_, false, false) => "kept",
        },
    );

    // Without the form that it was written in, there is less to go by. What it
    // lacks is not seen, nor what an author said, nor the order of a list that
    // is in no order now, nor that a null or another default meant something. A part can
    // have another name.
    let unread = now.form.unread(&row, Some(&|| (now.again)(&row)));
    // The rows of a set without an order look like those of a list.
    if is_same_form && (!then.name.contains("Hash") || now.name.contains("Hash")) {
        assert_eq!(unread, None, "{}", told());
    }
    let lacks = Parts::of(then.form.shape().unwrap()).absent(&row).count();
    let is_seen = is_whole
        && lacks == 0
        && ![
            "XOnly",
            "MaybeFive",
            "Whole",
            "Swapped",
            "Renamed",
            "Strict",
        ]
        .iter()
        .any(|name| then.name.contains(name))
        && !is_restated(then.name, now.name)
        && !["Hash", "ZeroLeftOut", "Unwritten", "Renamed", "Swapped"]
            .iter()
            .any(|name| now.name.contains(name));
    if is_seen && unread.is_none() {
        assert!(is_kept, "{} became {}", told(), Value::from(again));
        count(tally, "of no known form, and as it was");
    } else if unread.is_some() {
        count(tally, "of no known form, and named");
    }
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |text| text.parse().unwrap())
}

#[test]
fn a_row_that_is_served_and_written_back_means_what_it_did() {
    let held = all_held();
    let rows = all_rows();
    let first = number(SEED_ENV, 0);
    let pairs = number(PAIRS_ENV, 60_000);
    let mut tally = Tally::new();
    for seed in first..first + pairs {
        let mut dice = Dice(seed);
        let holders = held[0].len();
        // Two types that have nothing in common say little.
        let (then, now) = match dice.below(8) {
            0..=2 => {
                let holder = dice.below(holders);
                let mut one = || &held[dice.below(held.len())][holder];
                (one(), one())
            }
            3 | 4 => {
                let ty = dice.below(held.len());
                let mut one = || &held[ty][dice.below(holders)];
                (one(), one())
            }
            _ => {
                let mut one = || &rows[dice.below(rows.len())];
                (one(), one())
            }
        };
        let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            round(then, now, &mut dice, &mut tally);
        }));
        assert!(
            done.is_ok(),
            "{SEED_ENV}={seed} {PAIRS_ENV}=1 runs it again"
        );
    }
    println!("{pairs} pairs: {tally:?}");
    if pairs >= 10_000 {
        for what in [
            "served",
            "kept",
            "of the same form",
            "of no known form, and named",
        ] {
            assert!(tally[what] > pairs / 100, "{what}: {tally:?}");
        }
    }
}
