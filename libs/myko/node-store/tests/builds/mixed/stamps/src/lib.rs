//! Types that other crates defined, under names of their own.

use myko::{prelude::*, stored::as_is};

myko::stored_types!();

pub mod badge {
    use super::*;

    #[myko_item(was("fixture-notes/Tag", until = 3, reads(1..=2 = as_is)))]
    pub struct Badge {
        pub label: String,
    }
}

pub mod stamp {
    use super::*;

    #[myko_item(was("fixture-first/Mark", until = 2, reads(1 = as_is)))]
    pub struct Stamp {
        pub at: i64,
    }
}
