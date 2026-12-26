//! The types of `fixture-forms`, in the forms that four builds give them.
//!
//! | | `base` | `trial` | `last` | `next` |
//! | --- | --- | --- | --- | --- |
//! | major | 1 | 2 | 2 | 3 |
//! | `Same` | | same | same | same |
//! | `Typed` | a whole number | a text | a double | same as `last` |
//! | `Grown` | | has `extra` | has `other` | has `other` and `third` |
//! | `Timed` | seconds | milliseconds | microseconds | same as `last` |
//! | `First` | | named `Second` | same as `base` | same |
//! | `Late` | | | | new |
//! | `Measured` | | a double | a single | |
//! | `Planned` | | has a list | has a set | |
//! | `Filled` | | has `size`, 5 without a value | has `other` | |
//!
//! `trial` is a build that nobody released. `last` is a release that was built
//! before its file was closed, so both say that no release has major 2.

use myko::prelude::*;
#[cfg(not(feature = "base"))]
use myko::stored::as_is;
#[cfg(not(feature = "base"))]
use serde_json::Value;

myko::stored_types!();

pub mod same {
    use super::*;

    #[myko_item(undoable)]
    pub struct Same {
        pub note: String,
    }
}

#[cfg(feature = "base")]
mod typed {
    use super::*;

    #[myko_item(undoable)]
    pub struct Typed {
        pub size: i64,
    }
}

#[cfg(feature = "trial")]
mod typed {
    use super::*;

    #[myko_item(undoable, reads(1 = as_text))]
    pub struct Typed {
        pub size: String,
    }

    fn as_text(field: &str, value: Value) -> Option<Value> {
        match field {
            "size" => Some(value.as_i64()?.to_string().into()),
            _ => Some(value),
        }
    }
}

#[cfg(any(feature = "last", feature = "next"))]
mod typed {
    use super::*;

    #[myko_item(undoable, reads(1 = as_double))]
    pub struct Typed {
        pub size: f64,
    }

    fn as_double(field: &str, value: Value) -> Option<Value> {
        match field {
            "size" => Some(value.as_f64()?.into()),
            _ => Some(value),
        }
    }
}

#[cfg(feature = "base")]
mod grown {
    use super::*;

    #[myko_item(undoable)]
    pub struct Grown {
        pub name: String,
    }
}

#[cfg(feature = "trial")]
mod grown {
    use super::*;

    #[myko_item(undoable, reads(1 = as_is))]
    pub struct Grown {
        pub name: String,
        pub extra: Option<String>,
    }
}

#[cfg(feature = "last")]
mod grown {
    use super::*;

    #[myko_item(undoable, reads(1 = as_is))]
    pub struct Grown {
        pub name: String,
        pub other: Option<String>,
    }
}

#[cfg(feature = "next")]
mod grown {
    use super::*;

    #[myko_item(undoable, reads(1 = as_is, 2 = as_is))]
    pub struct Grown {
        pub name: String,
        pub other: Option<String>,
        pub third: Option<String>,
    }
}

#[cfg(feature = "base")]
mod timed {
    use super::*;

    #[myko_item(undoable)]
    pub struct Timed {
        #[stored_as("seconds", sample = 3)]
        pub wait: i64,
    }
}

#[cfg(feature = "trial")]
mod timed {
    use super::*;

    #[myko_item(undoable, reads(1 = as_millis))]
    pub struct Timed {
        #[stored_as("milliseconds", sample = 3)]
        pub wait: i64,
    }

    fn as_millis(field: &str, value: Value) -> Option<Value> {
        match field {
            "wait" => Some(value.as_i64()?.checked_mul(1_000)?.into()),
            _ => Some(value),
        }
    }
}

#[cfg(any(feature = "last", feature = "next"))]
mod timed {
    use super::*;

    #[myko_item(undoable, reads(1 = as_micros))]
    pub struct Timed {
        #[stored_as("microseconds", sample = 3)]
        pub wait: i64,
    }

    fn as_micros(field: &str, value: Value) -> Option<Value> {
        match field {
            "wait" => Some(value.as_i64()?.checked_mul(1_000_000)?.into()),
            _ => Some(value),
        }
    }
}

#[cfg(not(feature = "trial"))]
mod named {
    use super::*;

    #[myko_item(undoable)]
    pub struct First {
        pub text: String,
    }
}

#[cfg(feature = "trial")]
mod named {
    use super::*;

    #[myko_item(undoable, was("First"))]
    pub struct Second {
        pub text: String,
    }
}

#[cfg(feature = "next")]
mod late {
    use super::*;

    #[myko_item(undoable)]
    pub struct Late {
        pub text: String,
    }
}

#[cfg(any(feature = "trial", feature = "last"))]
mod measured {
    use super::*;

    #[cfg(feature = "trial")]
    type Size = f64;
    #[cfg(feature = "last")]
    type Size = f32;

    #[myko_item(undoable)]
    pub struct Measured {
        pub size: Size,
    }
}

#[cfg(any(feature = "trial", feature = "last"))]
mod planned {
    use serde::{Deserialize, Serialize};

    use super::*;

    #[cfg(feature = "trial")]
    type Steps = Vec<String>;
    #[cfg(feature = "last")]
    type Steps = std::collections::BTreeSet<String>;

    #[derive(Debug, Clone, PartialEq, Serialize, Deserialize, myko::Stored)]
    pub struct Plan {
        pub steps: Steps,
    }
    myko::impl_filterable_opaque!(Plan);

    #[myko_item(undoable)]
    pub struct Planned {
        pub plan: Plan,
    }
}

#[cfg(feature = "trial")]
mod filled {
    use super::*;

    const fn five() -> Option<i64> {
        Some(5)
    }

    #[myko_item(undoable)]
    pub struct Filled {
        #[serde(default = "five")]
        pub size: Option<i64>,
    }
}

#[cfg(feature = "last")]
mod filled {
    use super::*;

    #[myko_item(undoable)]
    pub struct Filled {
        pub other: Option<String>,
    }
}
