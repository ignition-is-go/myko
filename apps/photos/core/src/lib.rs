//! Shared photo library: the domain the photos harness uses to exercise federation.
//!
//! Albums, photos and thumbnails are entities. A photo's place in an album is
//! an `InAlbum` edge, so one photo sits in any number of albums with one
//! history. A photo's original and a thumbnail's image are blobs: the entity
//! holds the hash, and a node fetches the bytes from one that may serve them.
//! A photo contains its thumbnail, so whatever reaches a photo reaches both.

pub use myko::blob::Blob;
pub use myko::entities::node::KeepingRole;
use myko::{CommandContext, CommandError, CommandHandler, myko_command, myko_edge, myko_item};

mod views;

pub use views::{
    AlbumListing, AlbumPhoto, AlbumTitle, Albums, MakeThumbnail, MissingThumbnail, PhotoWithAlbums,
    PhotosInAlbum, PhotosWithAlbums, ThumbnailImage, Thumbnails, ThumbnailsMissing,
};

/// Longest side a thumbnail is made to fit in. A thumbnail made for a smaller bound is made again.
///
/// NOTE(ts): the iPad and Mac grids draw square cells of up to about 220 points, cropping a 3:2 photo
/// to its short side; at 2x that wants about 430 pixels on the short side, which a 640 bound gives.
pub const THUMBNAIL_FITS: u32 = 640;

#[myko_item(filters = false, deletes = false)]
pub struct Album {
    pub title: String,
}

#[myko_item(filters = false, deletes = false)]
pub struct Photo {
    pub caption: String,
    /// Marked by the person browsing.
    pub favorite: Favorite,
    pub width: u32,
    pub height: u32,
    #[blob]
    pub original: Blob,
}

/// A photo's thumbnail. Its id is the photo's id, so two nodes that make one
/// for the same photo write the same entity.
#[myko_item(filters = false, deletes = false)]
pub struct Thumbnail {
    #[blob]
    pub image: Blob,
    /// The longest side it was made to fit in.
    pub fits: u32,
}

/// A photo sits in any number of albums.
#[myko_edge(Album => Photo, member)]
pub struct InAlbum;

#[myko_edge(Photo => Thumbnail, contains)]
pub struct ThumbnailOf;

/// Whether a photo is one of the person's favourites.
#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    myko::TS,
    myko::schemars::JsonSchema,
)]
#[ts(crate = "myko::ts_rs")]
#[schemars(crate = "myko::schemars")]
#[serde(rename_all = "camelCase")]
pub enum Favorite {
    Marked,
    #[default]
    NotMarked,
}

#[myko_command(AlbumId)]
pub struct CreateAlbum {
    pub album: AlbumId,
    pub title: String,
}

impl CommandHandler for CreateAlbum {
    fn execute(self, ctx: CommandContext) -> Result<AlbumId, CommandError> {
        ctx.own::<Album>(&self.album)?;
        ctx.emit_set(&Album {
            id: self.album.clone(),
            title: self.title,
        })?;
        Ok(self.album)
    }
}

/// Adds a photo to an album: the photo and its place in the album, as one
/// group. The original is in this node's blob store already, and the command
/// carries only the [`Blob`] that names it.
#[myko_command(PhotoId)]
pub struct AddPhoto {
    pub album: AlbumId,
    pub photo: PhotoId,
    pub caption: String,
    pub width: u32,
    pub height: u32,
    pub original: Blob,
}

impl CommandHandler for AddPhoto {
    fn execute(self, ctx: CommandContext) -> Result<PhotoId, CommandError> {
        if ctx.get::<Album>(&self.album)?.is_none() {
            return Err(CommandError::reject("no such album"));
        }
        // NOTE(ts): a photo is placed in an album, not contained by it, so it
        // is a top-level thing with an owner of its own.
        ctx.own::<Photo>(&self.photo)?;
        ctx.emit_set(&Photo {
            id: self.photo.clone(),
            caption: self.caption,
            favorite: Favorite::NotMarked,
            width: self.width,
            height: self.height,
            original: self.original,
        })?;
        ctx.connect(&self.album, &self.photo, InAlbum)?;
        Ok(self.photo)
    }
}

/// Puts a photo that already exists into another album.
#[myko_command]
pub struct PlaceInAlbum {
    pub album: AlbumId,
    pub photo: PhotoId,
}

impl CommandHandler for PlaceInAlbum {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        if ctx.get::<Album>(&self.album)?.is_none() {
            return Err(CommandError::reject("no such album"));
        }
        if ctx.get::<Photo>(&self.photo)?.is_none() {
            return Err(CommandError::reject("no such photo"));
        }
        ctx.connect(&self.album, &self.photo, InAlbum)
    }
}

fn photo(ctx: &CommandContext, id: &PhotoId) -> Result<Photo, CommandError> {
    ctx.get::<Photo>(id)?
        .map(|photo| Photo::clone(&photo))
        .ok_or_else(|| CommandError::reject("no such photo"))
}

#[myko_command]
pub struct SetCaption {
    pub photo: PhotoId,
    pub caption: String,
}

impl CommandHandler for SetCaption {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let photo = photo(&ctx, &self.photo)?;
        ctx.emit_set(&Photo {
            caption: self.caption,
            ..photo
        })
    }
}

#[myko_command]
pub struct SetFavorite {
    pub photo: PhotoId,
    pub favorite: Favorite,
}

impl CommandHandler for SetFavorite {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let photo = photo(&ctx, &self.photo)?;
        ctx.emit_set(&Photo {
            favorite: self.favorite,
            ..photo
        })
    }
}

/// Saves a photo's thumbnail under the photo.
#[myko_command(ThumbnailId)]
pub struct RecordThumbnail {
    pub photo: PhotoId,
    /// The image, in this node's blob store already.
    pub image: Blob,
    /// The longest side the image was made to fit in.
    pub fits: u32,
}

impl CommandHandler for RecordThumbnail {
    fn execute(self, ctx: CommandContext) -> Result<ThumbnailId, CommandError> {
        if ctx.get::<Photo>(&self.photo)?.is_none() {
            return Err(CommandError::reject("no such photo"));
        }
        let thumbnail = ThumbnailId::from(self.photo.as_ref());
        ctx.emit_set(&Thumbnail {
            id: thumbnail.clone(),
            image: self.image,
            fits: self.fits,
        })?;
        ctx.connect(&self.photo, &thumbnail, ThumbnailOf)?;
        Ok(thumbnail)
    }
}

/// The cast. Nodes are named by who they are, not by index.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Device {
    Phone,
    Laptop,
    HomeBox,
    GpuBox,
    Tv,
}

/// Relative storage a cached node is expected to have; drives future history policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Capacity {
    Small,
    Large,
    Unbounded,
    None,
}

impl Device {
    pub const ALL: [Self; 5] = [
        Self::Phone,
        Self::Laptop,
        Self::HomeBox,
        Self::GpuBox,
        Self::Tv,
    ];

    /// How much of what it watches this device's node keeps. Its node says so in its own
    /// `Node`; nothing enforces it yet.
    #[must_use]
    pub const fn keeping(self) -> KeepingRole {
        match self {
            Self::Phone | Self::Laptop | Self::GpuBox => KeepingRole::Cached,
            Self::HomeBox => KeepingRole::Archive,
            Self::Tv => KeepingRole::Screen,
        }
    }

    #[must_use]
    pub const fn capacity(self) -> Capacity {
        match self {
            Self::Phone => Capacity::Small,
            Self::Laptop | Self::GpuBox => Capacity::Large,
            Self::HomeBox => Capacity::Unbounded,
            Self::Tv => Capacity::None,
        }
    }

    /// Stable kebab-case name used for directories, peer files, and the command line.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Phone => "phone",
            Self::Laptop => "laptop",
            Self::HomeBox => "home-box",
            Self::GpuBox => "gpu-box",
            Self::Tv => "tv",
        }
    }
}

impl std::fmt::Display for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for Device {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        Self::ALL
            .into_iter()
            .find(|device| device.name() == text)
            .ok_or_else(|| {
                format!("unknown device {text:?}; expected phone, laptop, home-box, gpu-box or tv")
            })
    }
}

/// Deterministic fake image bytes; tests never touch real images.
#[must_use]
pub fn fake_image(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    std::iter::repeat_with(|| {
        // NOTE(ts): xorshift is enough to make distinct seeds give distinct hashes.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()[0]
    })
    .take(len)
    .collect()
}
