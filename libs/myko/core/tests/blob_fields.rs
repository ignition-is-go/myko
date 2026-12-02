//! A field is a blob when it is marked `#[blob]`, not when its type is named
//! `Blob`: an app's own type of that name stays an ordinary field.

// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;

pub mod own {
    use myko::{TS, serde};

    /// An app's own type that happens to be named `Blob`.
    #[derive(Clone, Debug, Default, PartialEq, serde::Serialize, serde::Deserialize, TS)]
    #[serde(crate = "myko::serde")]
    pub struct Blob(pub String);
}

pub mod items {
    use myko::{blob::Blob, myko_item};

    #[myko_item(filters = false, deletes = false)]
    pub struct Settings {
        /// Not a blob: no constant, and the item compiles.
        pub data: super::own::Blob,
    }

    #[myko_item(filters = false, deletes = false)]
    pub struct Picture {
        #[blob]
        pub full_size: Blob,
        /// Holds a framework blob but is not marked, so it gets no constant.
        pub preview: Blob,
    }
}

#[test]
fn only_a_marked_field_gets_a_blob_field_under_its_stored_name() {
    use items::{Picture, PictureId};
    use myko::blob::{Blob, BlobHash};

    let blob = |fill| Blob {
        blake3: BlobHash::from_bytes([fill; 32]),
        size: 1,
        media_type: "image/jpeg".to_owned(),
    };
    let picture = Picture {
        full_size: blob(1),
        preview: blob(2),
        id: PictureId::from("p"),
    };
    assert_eq!(Picture::FULL_SIZE.name(), "fullSize");
    assert_eq!(Picture::FULL_SIZE.of(&picture), &blob(1));

    let settings = items::Settings {
        data: own::Blob("x".to_owned()),
        id: items::SettingsId::from("s"),
    };
    assert_eq!(settings.data.0, "x");
}
