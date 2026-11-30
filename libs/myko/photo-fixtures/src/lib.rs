//! A scoped photo library: fixture types for the server-runtime tests and examples.
//!
//! The photos app itself moved to entities and edges; these keep the old shape
//! the server runtime still exercises. An album is the scope root. Photos, thumbnails, and the content-addressed
//! chunks that hold original bytes are all scoped by their album, so one
//! album is the unit that is granted, replicated, and watched.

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
#[myko_item(service = PhotosService, scoped_by = Album, undoable)]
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
