//! Shared photo library: the domain the photos harness uses to exercise federation.
//!
//! Albums, photos, the chunks that hold original bytes, and thumbnails are
//! entities. A photo's place in an album is an `InAlbum` edge, so one photo
//! sits in any number of albums with one history. A photo contains its chunks
//! and its thumbnail, so whatever reaches a photo reaches its bytes.

use myko::{CommandContext, CommandError, CommandHandler, myko_command, myko_edge, myko_item};
use sha2::{Digest as _, Sha256};

mod views;

pub use views::{
    AlbumListing, AlbumPhoto, AlbumTitle, Albums, MakeThumbnail, MissingThumbnail, OriginalPart,
    OriginalParts, OriginalStatus, OriginalsComplete, PhotoWithAlbums, PhotosInAlbum,
    PhotosWithAlbums, ShelfListing, Shelves, ThumbnailBytes, Thumbnails, ThumbnailsMissing,
};

/// Largest original chunk. Originals larger than this split into several chunk entities.
pub const CHUNK_BYTES: usize = 64 * 1024;

/// Most chunks one command writes.
///
/// NOTE(ts): one command's group travels in one wire frame of about 48 MB, and the
/// request carries the same bytes again, so a whole large original cannot go in one
/// `AddPhoto`.
pub const CHUNKS_PER_COMMAND: usize = 64;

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
    /// How many chunks the original has, so a holder can tell when it has them all.
    pub chunks: u32,
}

/// One piece of an original. Its id is [`chunk_id`].
#[myko_item(filters = false, deletes = false)]
pub struct OriginalChunk {
    #[serde(with = "myko::bytes")]
    pub bytes: Vec<u8>,
}

/// A photo's thumbnail. Its id is the photo's id, so two nodes that make one
/// for the same photo write the same entity.
#[myko_item(filters = false, deletes = false)]
pub struct Thumbnail {
    #[serde(with = "myko::bytes")]
    pub bytes: Vec<u8>,
}

/// A photo sits in any number of albums.
#[myko_edge(Album => Photo, member)]
pub struct InAlbum;

/// A chunk of a photo's original, at its place in the original.
#[myko_edge(Photo => OriginalChunk, contains)]
pub struct OriginalPiece {
    pub index: u32,
}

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

/// Id of one chunk of one photo: lowercase hex SHA-256 of the photo id, the chunk's index and its bytes.
///
/// NOTE(ts): a `contains` child has one parent, so equal bytes in two photos need two ids. The
/// index is in the hash too, because an edge is one per pair: two equal chunks of one photo
/// sharing an id would leave one index unrecorded.
#[must_use]
pub fn chunk_id(photo: &PhotoId, index: u32, bytes: &[u8]) -> OriginalChunkId {
    let mut hasher = Sha256::new();
    hasher.update(photo.as_bytes());
    hasher.update([0]);
    hasher.update(index.to_le_bytes());
    hasher.update(bytes);
    OriginalChunkId::from(hex::encode(hasher.finalize()))
}

/// Number of chunks an original of `len` bytes splits into.
#[must_use]
pub fn chunk_count(len: usize) -> u32 {
    u32::try_from(len.div_ceil(CHUNK_BYTES)).unwrap_or(u32::MAX)
}

/// Reassembles an original from its pieces, or `None` while any of the photo's chunks is missing.
#[must_use]
pub fn reassemble<'a>(
    photo: &Photo,
    pieces: impl IntoIterator<Item = (u32, &'a [u8])>,
) -> Option<Vec<u8>> {
    let mut ordered = pieces.into_iter().collect::<Vec<_>>();
    ordered.sort_by_key(|(index, _)| *index);
    ordered.dedup_by_key(|(index, _)| *index);
    let in_order = ordered
        .iter()
        .zip(0..photo.chunks)
        .all(|((index, _), expected)| *index == expected);
    (in_order && ordered.len() == usize::try_from(photo.chunks).ok()?).then(|| {
        ordered
            .into_iter()
            .flat_map(|(_, bytes)| bytes.iter().copied())
            .collect()
    })
}

/// Writes chunks of a photo's original, starting at chunk `first`.
fn write_chunks(
    ctx: &CommandContext,
    photo: &PhotoId,
    first: u32,
    bytes: &[u8],
) -> Result<(), CommandError> {
    for (index, piece) in (first..).zip(bytes.chunks(CHUNK_BYTES)) {
        let id = chunk_id(photo, index, piece);
        ctx.emit_set(&OriginalChunk {
            id: id.clone(),
            bytes: piece.to_vec(),
        })?;
        ctx.connect(photo, &id, OriginalPiece { index })?;
    }
    Ok(())
}

#[myko_command(AlbumId)]
pub struct CreateAlbum {
    pub album: AlbumId,
    pub title: String,
}

impl CommandHandler for CreateAlbum {
    fn execute(self, ctx: CommandContext) -> Result<AlbumId, CommandError> {
        ctx.emit_set(&Album {
            id: self.album.clone(),
            title: self.title,
        })?;
        Ok(self.album)
    }
}

/// Adds a photo to an album with the start of its original: the photo, those
/// chunks, their pieces and the photo's place in the album, as one group.
///
/// Build it with [`AddPhoto::split`], which puts the rest of a large original
/// in [`AddOriginalChunks`] commands.
#[myko_command(PhotoId)]
pub struct AddPhoto {
    pub album: AlbumId,
    pub photo: PhotoId,
    pub caption: String,
    pub width: u32,
    pub height: u32,
    /// How many chunks the whole original has.
    pub chunks: u32,
    /// The first chunks of the original, at most [`CHUNKS_PER_COMMAND`] of them.
    #[serde(with = "myko::bytes")]
    pub original: Vec<u8>,
}

impl AddPhoto {
    /// The commands that add a photo and its whole original: this one first,
    /// then one per further [`CHUNKS_PER_COMMAND`] chunks.
    #[must_use]
    pub fn split(
        album: AlbumId,
        photo: PhotoId,
        caption: String,
        (width, height): (u32, u32),
        original: &[u8],
    ) -> (Self, Vec<AddOriginalChunks>) {
        let mut parts = original.chunks(CHUNK_BYTES * CHUNKS_PER_COMMAND);
        let first = parts.next().unwrap_or_default().to_vec();
        let rest = (0..)
            .step_by(CHUNKS_PER_COMMAND)
            .skip(1)
            .zip(parts)
            .map(|(first, bytes)| AddOriginalChunks {
                photo: photo.clone(),
                first,
                bytes: bytes.to_vec(),
            })
            .collect();
        let add = Self {
            album,
            photo,
            caption,
            width,
            height,
            chunks: chunk_count(original.len()),
            original: first,
        };
        (add, rest)
    }
}

impl CommandHandler for AddPhoto {
    fn execute(self, ctx: CommandContext) -> Result<PhotoId, CommandError> {
        if ctx.get::<Album>(&self.album)?.is_none() {
            return Err(CommandError::reject("no such album"));
        }
        ctx.emit_set(&Photo {
            id: self.photo.clone(),
            caption: self.caption,
            favorite: Favorite::NotMarked,
            width: self.width,
            height: self.height,
            chunks: self.chunks,
        })?;
        write_chunks(&ctx, &self.photo, 0, &self.original)?;
        ctx.connect(&self.album, &self.photo, InAlbum)?;
        Ok(self.photo)
    }
}

/// Adds further chunks of a photo's original, starting at chunk `first`.
#[myko_command]
pub struct AddOriginalChunks {
    pub photo: PhotoId,
    pub first: u32,
    #[serde(with = "myko::bytes")]
    pub bytes: Vec<u8>,
}

impl CommandHandler for AddOriginalChunks {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let photo = ctx
            .get::<Photo>(&self.photo)?
            .ok_or_else(|| CommandError::reject("no such photo"))?;
        if self.first.saturating_add(chunk_count(self.bytes.len())) > photo.chunks {
            return Err(CommandError::reject("more chunks than the photo has"));
        }
        write_chunks(&ctx, &self.photo, self.first, &self.bytes)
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
    #[serde(with = "myko::bytes")]
    pub bytes: Vec<u8>,
}

impl CommandHandler for RecordThumbnail {
    fn execute(self, ctx: CommandContext) -> Result<ThumbnailId, CommandError> {
        if ctx.get::<Photo>(&self.photo)?.is_none() {
            return Err(CommandError::reject("no such photo"));
        }
        let thumbnail = ThumbnailId::from(self.photo.as_ref());
        ctx.emit_set(&Thumbnail {
            id: thumbnail.clone(),
            bytes: self.bytes,
        })?;
        ctx.connect(&self.photo, &thumbnail, ThumbnailOf)?;
        Ok(thumbnail)
    }
}

/// The albums one node has shared with one principal.
///
/// It lets that principal find them after linking without being told their
/// ids. Its id is [`shelf_id`]; the owner grants the principal on it, and
/// nothing contains it, so watching it copies only the list.
#[myko_item(filters = false, deletes = false)]
pub struct Shelf {
    pub owner: String,
    pub grantee: String,
    pub albums: Vec<AlbumTitle>,
}

/// Id of the shelf `owner` keeps for `grantee`, both principal ids as text.
#[must_use]
pub fn shelf_id(owner: &str, grantee: &str) -> ShelfId {
    let mut hasher = Sha256::new();
    hasher.update(owner.as_bytes());
    hasher.update([0]);
    hasher.update(grantee.as_bytes());
    ShelfId::from(hex::encode(hasher.finalize()))
}

fn shelf_of(ctx: &CommandContext, owner: String, grantee: String) -> Result<Shelf, CommandError> {
    let id = shelf_id(&owner, &grantee);
    Ok(ctx.get::<Shelf>(&id)?.map_or_else(
        || Shelf {
            id,
            owner,
            grantee,
            albums: Vec::new(),
        },
        |shelf| Shelf::clone(&shelf),
    ))
}

/// Puts an album on the shelf `owner` keeps for `grantee`.
#[myko_command]
pub struct ShelveAlbum {
    pub owner: String,
    pub grantee: String,
    pub album: AlbumId,
}

impl CommandHandler for ShelveAlbum {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let album = ctx
            .get::<Album>(&self.album)?
            .ok_or_else(|| CommandError::reject("no such album"))?;
        let mut kept = shelf_of(&ctx, self.owner, self.grantee)?;
        kept.albums.retain(|listed| listed.album != self.album);
        kept.albums.push(AlbumTitle {
            album: self.album,
            title: album.title.clone(),
        });
        kept.albums.sort();
        ctx.emit_set(&kept)
    }
}

/// Takes an album off the shelf `owner` keeps for `grantee`.
#[myko_command]
pub struct UnshelveAlbum {
    pub owner: String,
    pub grantee: String,
    pub album: AlbumId,
}

impl CommandHandler for UnshelveAlbum {
    fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
        let mut kept = shelf_of(&ctx, self.owner, self.grantee)?;
        kept.albums.retain(|listed| listed.album != self.album);
        ctx.emit_set(&kept)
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

/// How much of what a node watches it keeps (docs site, "Roles"). A label only: nothing enforces it yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Screen,
    Cached,
    Archive,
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

    #[must_use]
    pub const fn role(self) -> Role {
        match self {
            Self::Phone | Self::Laptop | Self::GpuBox => Role::Cached,
            Self::HomeBox => Role::Archive,
            Self::Tv => Role::Screen,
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
        // NOTE(ts): xorshift is enough to make distinct seeds give distinct chunk hashes.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state.to_le_bytes()[0]
    })
    .take(len)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_original_splits_and_reassembles() {
        let bytes = fake_image(7, CHUNK_BYTES * (CHUNKS_PER_COMMAND * 2 + 1) + 3);
        let (add, rest) = AddPhoto::split(
            AlbumId::from("a"),
            PhotoId::from("p"),
            String::new(),
            (1, 1),
            &bytes,
        );
        assert_eq!(add.chunks, chunk_count(bytes.len()));
        assert_eq!(
            rest.iter().map(|part| part.first).collect::<Vec<_>>(),
            [64, 128]
        );
        let photo = Photo {
            id: add.photo.clone(),
            caption: String::new(),
            favorite: Favorite::NotMarked,
            width: 1,
            height: 1,
            chunks: add.chunks,
        };
        let mut pieces = Vec::new();
        for (first, part) in std::iter::once((0, &add.original))
            .chain(rest.iter().map(|part| (part.first, &part.bytes)))
        {
            pieces.extend((first..).zip(part.chunks(CHUNK_BYTES)));
        }
        assert_eq!(reassemble(&photo, pieces.iter().copied()), Some(bytes));
        assert_eq!(reassemble(&photo, pieces.iter().copied().skip(1)), None);
        assert_ne!(
            chunk_id(&photo.id, 0, b"same"),
            chunk_id(&photo.id, 1, b"same")
        );
        assert_ne!(fake_image(1, 32), fake_image(2, 32));
    }
}
