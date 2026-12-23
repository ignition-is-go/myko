//! What the store's tests share: rows defined here, and a folder for each
//! test.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;

pub mod note {
    use myko::prelude::*;

    #[myko_item]
    pub struct StoreNote {
        pub title: String,
        pub body: String,
        pub rank: i64,
    }
}

pub mod tag {
    use myko::prelude::*;

    #[myko_item]
    pub struct StoreTag {
        pub label: String,
    }
}

/// An empty folder for one test, under `MYKO_NODE_STORE_TEST_DIR` when that
/// is set and under the system's temporary folder when it is not.
pub fn folder(name: &str) -> PathBuf {
    let root =
        std::env::var_os("MYKO_NODE_STORE_TEST_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
    let folder = root.join(format!("myko-node-store-{name}-{}", std::process::id()));
    if folder.exists() {
        std::fs::remove_dir_all(&folder).unwrap();
    }
    folder
}
