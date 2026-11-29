//! Shared photo library: the domain the photos harness uses to exercise federation.
//!
//! An album is the scope root. Photos, thumbnails, and the content-addressed
//! chunks that hold original bytes are all scoped by their album, so one
//! album is the unit that is granted, replicated, and watched.

use std::collections::BTreeSet;

use myko::{CommandContext, CommandError, CommandHandler, myko_command, myko_item, myko_query};
use myko_federation::{
    AccessOperation, FederationPermission, NodeId, ResourceClaim, ResourceClaimKind, ScopeId,
};
use myko_items::myko_service;
use sha2::{Digest as _, Sha256};

mod with_album;

pub use with_album::{GetPhotosWithAlbum, PhotoWithAlbum};

/// Largest original chunk. Originals larger than this split into several chunk items.
pub const CHUNK_BYTES: usize = 64 * 1024;

#[myko_service(Album, Photo, Thumbnail, OriginalChunk)]
pub struct PhotosService;

#[myko_item(service = PhotosService, scope_root)]
pub struct Album {
    #[searchable]
    pub title: String,
}

/// A photo in one album. Caption edits can be undone.
///
/// A client connected to a single server may write photo events directly.
#[myko_item(service = PhotosService, scoped_by = Album, undoable)]
#[myko::myko_external(SET, DEL)]
pub struct Photo {
    #[searchable]
    pub caption: String,
    /// Marked by the person browsing. Photos saved before favourites existed read as not marked.
    #[serde(default)]
    pub favorite: Favorite,
    pub width: u32,
    pub height: u32,
    /// Ordered chunk ids that reassemble the original bytes.
    pub original: Vec<OriginalChunkId>,
}

#[myko_item(service = PhotosService, scoped_by = Album)]
pub struct Thumbnail {
    pub photo_id: PhotoId,
    #[serde(with = "hex_bytes")]
    pub bytes: Vec<u8>,
}

/// One piece of an original, keyed by the hash of its bytes so equal chunks dedupe.
#[myko_item(service = PhotosService, scoped_by = Album)]
pub struct OriginalChunk {
    #[serde(with = "hex_bytes")]
    pub bytes: Vec<u8>,
}

/// Stores bytes as one hex string.
///
/// NOTE(ts): serde's default for `Vec<u8>` in JSON is an array with one number per byte. Events
/// are held and copied as JSON values, so a 64 KiB chunk cost well over a megabyte per copy.
mod hex_bytes {
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&hex::encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        hex::decode(text).map_err(serde::de::Error::custom)
    }
}

/// Content address of one chunk within one album: lowercase hex SHA-256 of the album id and the bytes.
///
/// NOTE(ts): item ids are unique across the whole node, not per album, so the same bytes in two
/// albums must get two ids. Without the album in the hash, adding a photo to a second album moved
/// it out of the first.
#[must_use]
pub fn chunk_id(album_id: &AlbumId, bytes: &[u8]) -> OriginalChunkId {
    let mut hasher = Sha256::new();
    hasher.update(album_id.to_string().as_bytes());
    hasher.update([0]);
    hasher.update(bytes);
    OriginalChunkId::from(hex::encode(hasher.finalize()))
}

/// Splits original bytes into content-addressed chunk items for one album.
#[must_use]
pub fn chunk_original(album_id: &AlbumId, original: &[u8]) -> Vec<OriginalChunk> {
    original
        .chunks(CHUNK_BYTES)
        .map(|bytes| OriginalChunk {
            id: chunk_id(album_id, bytes),
            album_id: album_id.clone(),
            bytes: bytes.to_vec(),
        })
        .collect()
}

/// Reassembles an original from its photo's chunk list, or `None` if a chunk is missing.
#[must_use]
pub fn reassemble(photo: &Photo, chunks: &[OriginalChunk]) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    for id in &photo.original {
        bytes.extend_from_slice(&chunks.iter().find(|chunk| &chunk.id == id)?.bytes);
    }
    Some(bytes)
}

/// The thumbnail work list (rule 5): photos that no saved thumbnail covers yet.
///
/// Pure so every node holding a copy computes the same list from the same items.
#[must_use]
pub fn photos_missing_thumbnails(photos: &[Photo], thumbnails: &[Thumbnail]) -> Vec<PhotoId> {
    let done: BTreeSet<&PhotoId> = thumbnails.iter().map(|thumb| &thumb.photo_id).collect();
    let mut missing: Vec<PhotoId> = photos
        .iter()
        .filter(|photo| !done.contains(&photo.id))
        .map(|photo| photo.id.clone())
        .collect();
    missing.sort();
    missing
}

/// Scope of one album and everything in it.
#[must_use]
pub fn album_scope(album_id: &AlbumId) -> ScopeId {
    ScopeId::for_item::<Album>(album_id)
}

/// Every photos command reads and writes inside one album.
///
/// NOTE(ts): the framework stamps a primary claim with the command's own `item` type only, so a command
/// that writes photos, chunks, and thumbnails must name each item type or its writes are refused.
fn album_claims(album_id: &AlbumId) -> Vec<ResourceClaim> {
    use myko::MykoItem as _;
    [
        Album::ITEM_TYPE,
        Photo::ITEM_TYPE,
        Thumbnail::ITEM_TYPE,
        OriginalChunk::ITEM_TYPE,
    ]
    .into_iter()
    .map(|item_type| {
        let mut claim = ResourceClaim::scope(album_scope(album_id), ResourceClaimKind::Primary);
        claim.item_type = Some(item_type.to_owned());
        claim.required_permissions =
            vec![FederationPermission::ReadState, FederationPermission::Write];
        claim.required_operations.push(AccessOperation::ReadItems);
        claim
    })
    .collect()
}

#[myko_command(Album, item = Album)]
pub struct CreateAlbum {
    pub album_id: AlbumId,
    pub title: String,
}

impl CommandHandler for CreateAlbum {
    fn scope(&self, _local_node: NodeId) -> AlbumId {
        self.album_id.clone()
    }

    fn authority_claims(&self, _local_node: NodeId) -> Vec<ResourceClaim> {
        album_claims(&self.album_id)
    }

    fn execute(self, context: CommandContext) -> Result<Album, CommandError> {
        let album = Album {
            id: self.album_id,
            title: self.title,
        };
        context.emit_set(&album)?;
        Ok(album)
    }
}

#[myko_command(Photo, item = Album)]
pub struct AddPhoto {
    pub album_id: AlbumId,
    pub photo_id: PhotoId,
    pub caption: String,
    pub width: u32,
    pub height: u32,
    #[serde(with = "hex_bytes")]
    pub original: Vec<u8>,
}

impl CommandHandler for AddPhoto {
    fn scope(&self, _local_node: NodeId) -> AlbumId {
        self.album_id.clone()
    }

    fn authority_claims(&self, _local_node: NodeId) -> Vec<ResourceClaim> {
        album_claims(&self.album_id)
    }

    fn execute(self, context: CommandContext) -> Result<Photo, CommandError> {
        let chunks = chunk_original(&self.album_id, &self.original);
        for chunk in &chunks {
            context.emit_set(chunk)?;
        }
        let photo = Photo {
            id: self.photo_id,
            album_id: self.album_id,
            caption: self.caption,
            favorite: Favorite::NotMarked,
            width: self.width,
            height: self.height,
            original: chunks.into_iter().map(|chunk| chunk.id).collect(),
        };
        context.emit_set(&photo)?;
        Ok(photo)
    }
}

#[myko_command(Photo, item = Album)]
pub struct SetCaption {
    pub album_id: AlbumId,
    pub photo_id: PhotoId,
    pub caption: String,
}

impl CommandHandler for SetCaption {
    fn scope(&self, _local_node: NodeId) -> AlbumId {
        self.album_id.clone()
    }

    fn authority_claims(&self, _local_node: NodeId) -> Vec<ResourceClaim> {
        album_claims(&self.album_id)
    }

    fn execute(self, context: CommandContext) -> Result<Photo, CommandError> {
        let mut photo = context
            .exec_item_query(GetPhotosByIds {
                ids: vec![self.photo_id],
            })?
            .into_iter()
            .next()
            .ok_or_else(|| CommandError::reject("photo is not in this album"))?;
        photo.caption = self.caption;
        context.emit_set(&photo)?;
        Ok(photo)
    }
}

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

myko::impl_filterable_eq!(Favorite);

#[myko_command(Photo, item = Album)]
pub struct SetFavorite {
    pub album_id: AlbumId,
    pub photo_id: PhotoId,
    pub favorite: Favorite,
}

impl CommandHandler for SetFavorite {
    fn scope(&self, _local_node: NodeId) -> AlbumId {
        self.album_id.clone()
    }

    fn authority_claims(&self, _local_node: NodeId) -> Vec<ResourceClaim> {
        album_claims(&self.album_id)
    }

    fn execute(self, context: CommandContext) -> Result<Photo, CommandError> {
        let mut photo = context
            .exec_item_query(GetPhotosByIds {
                ids: vec![self.photo_id],
            })?
            .into_iter()
            .next()
            .ok_or_else(|| CommandError::reject("photo is not in this album"))?;
        photo.favorite = self.favorite;
        context.emit_set(&photo)?;
        Ok(photo)
    }
}

#[myko_command(Thumbnail, item = Album)]
pub struct RecordThumbnail {
    pub album_id: AlbumId,
    pub photo_id: PhotoId,
    #[serde(with = "hex_bytes")]
    pub bytes: Vec<u8>,
}

impl CommandHandler for RecordThumbnail {
    fn scope(&self, _local_node: NodeId) -> AlbumId {
        self.album_id.clone()
    }

    fn authority_claims(&self, _local_node: NodeId) -> Vec<ResourceClaim> {
        album_claims(&self.album_id)
    }

    fn execute(self, context: CommandContext) -> Result<Thumbnail, CommandError> {
        // NOTE(ts): one thumbnail per photo, keyed by the photo, so a second result overwrites rather than piles up.
        let thumbnail = Thumbnail {
            id: ThumbnailId::from(self.photo_id.to_string()),
            album_id: self.album_id,
            photo_id: self.photo_id,
            bytes: self.bytes,
        };
        context.emit_set(&thumbnail)?;
        Ok(thumbnail)
    }
}

/// Photos in one album, served to remote readers. `origin` narrows to one node's saves.
#[myko_query(Photo, item = Photo)]
#[derive(PartialEq, Eq)]
pub struct AlbumPhotos {
    pub origin: Option<NodeId>,
    pub scope_id: ScopeId,
}

impl myko::query::QueryHandler for AlbumPhotos {
    fn source_node(&self, _local_node: NodeId) -> Option<NodeId> {
        self.origin
    }

    fn scope_id(&self, _local_node: NodeId) -> Option<ScopeId> {
        Some(self.scope_id.clone())
    }

    fn build_view(
        context: myko::query::QueryBuildArgs<Self>,
    ) -> Result<Option<impl myko::query::QueryBuildOutput>, String> {
        Ok(Some(myko::query::RetainedQuery::new(
            context.federated_items::<Photo>()?,
        )))
    }
}

/// The application every photos node serves.
#[must_use]
pub fn photos_application() -> myko::MykoApplication {
    myko::MykoApplication::builder()
        .service::<PhotosService>()
        .build()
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

/// Per-peer replication switch, as `SetPeerReplication` models it today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Copying {
    On,
    Off,
}

impl std::fmt::Display for Copying {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::On => "on",
            Self::Off => "off",
        })
    }
}

impl std::str::FromStr for Copying {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        match text {
            "on" => Ok(Self::On),
            "off" => Ok(Self::Off),
            other => Err(format!("copying is on or off, not {other:?}")),
        }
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
    fn chunks_round_trip_and_dedupe() {
        let album = AlbumId::from("a");
        let bytes = fake_image(7, CHUNK_BYTES * 2 + 3);
        let chunks = chunk_original(&album, &bytes);
        assert_eq!(chunks.len(), 3);
        let photo = Photo {
            id: PhotoId::from("p"),
            album_id: album,
            caption: String::new(),
            favorite: Favorite::NotMarked,
            width: 1,
            height: 1,
            original: chunks.iter().map(|chunk| chunk.id.clone()).collect(),
        };
        assert_eq!(reassemble(&photo, &chunks), Some(bytes));
        assert_ne!(fake_image(1, 32), fake_image(2, 32));
    }

    #[test]
    fn work_list_drops_photos_with_thumbnails() {
        let album = AlbumId::from("a");
        let photo = |id: &str| Photo {
            id: PhotoId::from(id),
            album_id: album.clone(),
            caption: String::new(),
            favorite: Favorite::NotMarked,
            width: 1,
            height: 1,
            original: Vec::new(),
        };
        let thumb = Thumbnail {
            id: ThumbnailId::from("p1"),
            album_id: album.clone(),
            photo_id: PhotoId::from("p1"),
            bytes: vec![1],
        };
        assert_eq!(
            photos_missing_thumbnails(&[photo("p1"), photo("p2")], &[thumb]),
            vec![PhotoId::from("p2")]
        );
    }
}
