//! What the app's screens read, and the thumbnail work list. Each view
//! changes only the rows a change affects.

use std::sync::Arc;

use myko::{
    WorkRow,
    hyphae::{InnerJoinExt as _, LeftJoinExt as _, MapEntriesExt as _, SelectExt as _},
    myko_subtype, myko_view, myko_view_item, myko_work,
    view::{LocalView, ViewBuildArgs, ViewBuildOutput, ViewHandler},
};

use crate::{
    Album, AlbumId, Favorite, InAlbum, OriginalChunk, OriginalPiece, Photo, PhotoId, Shelf,
    Thumbnail,
};

type EdgeKey = (Arc<str>, Arc<str>);

#[myko_view_item]
#[derive(Eq)]
pub struct AlbumListing {
    pub id: Arc<str>,
    pub title: String,
}

/// Every album.
#[myko_view(AlbumListing)]
#[derive(PartialEq, Eq)]
pub struct Albums {}

impl ViewHandler for Albums {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        Ok(LocalView::new(ctx.entities::<Album>()?.map_entries(
            |id, album| {
                (
                    Arc::clone(id),
                    Arc::new(AlbumListing {
                        id: Arc::clone(id),
                        title: album.title.clone(),
                    }),
                )
            },
        )))
    }
}

/// A photo as one album lists it. `id` is the photo's id.
#[myko_view_item]
#[derive(Eq)]
pub struct AlbumPhoto {
    pub id: Arc<str>,
    pub caption: String,
    pub favorite: Favorite,
    pub width: u32,
    pub height: u32,
}

/// The photos in one album.
#[myko_view(AlbumPhoto)]
#[derive(PartialEq, Eq)]
pub struct PhotosInAlbum {
    pub album: AlbumId,
}

impl ViewHandler for PhotosInAlbum {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        let album = Arc::<str>::from(ctx.view.album.clone());
        Ok(LocalView::new(
            ctx.edges::<InAlbum>()?
                .select_by(move |(from, _): &EdgeKey, _| *from == album)
                .inner_join_by(
                    ctx.entities::<Photo>()?,
                    |(_, photo): &EdgeKey, _| Arc::clone(photo),
                    |photo: &Arc<str>, _| Arc::clone(photo),
                )
                .map_entries(|((_, id), _), (_, photo)| {
                    (
                        Arc::clone(id),
                        Arc::new(AlbumPhoto {
                            id: Arc::clone(id),
                            caption: photo.caption.clone(),
                            favorite: photo.favorite,
                            width: photo.width,
                            height: photo.height,
                        }),
                    )
                }),
        ))
    }
}

/// One album a photo is in.
#[myko_subtype]
#[derive(Eq, PartialOrd, Ord)]
pub struct AlbumTitle {
    pub album: AlbumId,
    pub title: String,
}

/// A photo with the titles of every album it is in. `id` is the photo's id.
#[myko_view_item]
#[derive(Eq)]
pub struct PhotoWithAlbums {
    pub id: Arc<str>,
    pub caption: String,
    pub favorite: Favorite,
    pub albums: Vec<AlbumTitle>,
}

/// Every photo, with the albums it is in, ordered by album id.
#[myko_view(PhotoWithAlbums)]
#[derive(PartialEq, Eq)]
pub struct PhotosWithAlbums {}

impl ViewHandler for PhotosWithAlbums {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        let placed = ctx.edges::<InAlbum>()?.inner_join_by(
            ctx.entities::<Album>()?,
            |(album, _): &EdgeKey, _| Arc::clone(album),
            |album: &Arc<str>, _| Arc::clone(album),
        );
        Ok(LocalView::new(
            ctx.entities::<Photo>()?
                .left_join_by(
                    placed,
                    |photo: &Arc<str>, _| Arc::clone(photo),
                    |((_, photo), _): &(EdgeKey, Arc<str>), _| Arc::clone(photo),
                )
                .map_joined_values(|id, photo, placed| {
                    let mut albums = placed
                        .iter()
                        .map(|((_, album), (_, in_album))| AlbumTitle {
                            album: AlbumId::from(Arc::clone(album)),
                            title: in_album.title.clone(),
                        })
                        .collect::<Vec<_>>();
                    albums.sort();
                    Arc::new(PhotoWithAlbums {
                        id: Arc::clone(id),
                        caption: photo.caption.clone(),
                        favorite: photo.favorite,
                        albums,
                    })
                }),
        ))
    }
}

/// How much of a photo's original a node holds. `id` is the photo's id.
#[myko_view_item]
#[derive(Eq)]
pub struct OriginalStatus {
    pub id: Arc<str>,
    pub held: u32,
    pub total: u32,
}

impl OriginalStatus {
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.held == self.total
    }
}

/// For every photo, how many of its original's chunks this node holds.
#[myko_view(OriginalStatus)]
#[derive(PartialEq, Eq)]
pub struct OriginalsComplete {}

impl ViewHandler for OriginalsComplete {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        let held = ctx.edges::<OriginalPiece>()?.inner_join_by(
            ctx.entities::<OriginalChunk>()?,
            |(_, chunk): &EdgeKey, _| Arc::clone(chunk),
            |chunk: &Arc<str>, _| Arc::clone(chunk),
        );
        Ok(LocalView::new(
            ctx.entities::<Photo>()?
                .left_join_by(
                    held,
                    |photo: &Arc<str>, _| Arc::clone(photo),
                    |((photo, _), _): &(EdgeKey, Arc<str>), _| Arc::clone(photo),
                )
                .map_joined_values(|id, photo, held| {
                    Arc::new(OriginalStatus {
                        id: Arc::clone(id),
                        held: u32::try_from(held.len()).unwrap_or(u32::MAX),
                        total: photo.chunks,
                    })
                }),
        ))
    }
}

/// One chunk of a photo's original. `id` is the chunk's id.
#[myko_view_item]
#[derive(Eq)]
pub struct OriginalPart {
    pub id: Arc<str>,
    pub index: u32,
    #[serde(with = "myko::bytes")]
    pub bytes: Vec<u8>,
}

/// The chunks of one photo's original this node holds, for reassembling it with [`crate::reassemble`].
#[myko_view(OriginalPart)]
#[derive(PartialEq, Eq)]
pub struct OriginalParts {
    pub photo: PhotoId,
}

impl ViewHandler for OriginalParts {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        let photo = Arc::<str>::from(ctx.view.photo.clone());
        Ok(LocalView::new(
            ctx.edges::<OriginalPiece>()?
                .select_by(move |(from, _): &EdgeKey, _| *from == photo)
                .inner_join_by(
                    ctx.entities::<OriginalChunk>()?,
                    |(_, chunk): &EdgeKey, _| Arc::clone(chunk),
                    |chunk: &Arc<str>, _| Arc::clone(chunk),
                )
                .map_entries(|((_, id), _), (piece, chunk)| {
                    (
                        Arc::clone(id),
                        Arc::new(OriginalPart {
                            id: Arc::clone(id),
                            index: piece.payload.index,
                            bytes: chunk.bytes.clone(),
                        }),
                    )
                }),
        ))
    }
}

/// A photo in an album that has no thumbnail. `id` is `album/photo`.
#[myko_view_item]
#[derive(Eq)]
pub struct MissingThumbnail {
    pub id: Arc<str>,
    pub album: AlbumId,
    pub photo: PhotoId,
}

impl WorkRow for MissingThumbnail {
    type Anchor = Album;
    type Item = Photo;

    fn anchor(&self) -> &AlbumId {
        &self.album
    }

    fn item(&self) -> &PhotoId {
        &self.photo
    }
}

/// Every photo in an album that has no thumbnail: the work list of [`MakeThumbnail`].
#[myko_view(MissingThumbnail)]
#[derive(PartialEq, Eq)]
pub struct ThumbnailsMissing {}

impl ViewHandler for ThumbnailsMissing {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        Ok(LocalView::new(
            ctx.edges::<InAlbum>()?
                .left_join_by(
                    ctx.entities::<Thumbnail>()?,
                    |(_, photo): &EdgeKey, _| Arc::clone(photo),
                    |thumbnail: &Arc<str>, _| Arc::clone(thumbnail),
                )
                .map_joined_values(|_, _, thumbnails| thumbnails.is_empty())
                .select(|missing| *missing)
                .map_entries(|(album, photo), _| {
                    let id = Arc::<str>::from(format!("{album}/{photo}"));
                    (
                        Arc::clone(&id),
                        Arc::new(MissingThumbnail {
                            id,
                            album: AlbumId::from(Arc::clone(album)),
                            photo: PhotoId::from(Arc::clone(photo)),
                        }),
                    )
                }),
        ))
    }
}

/// A thumbnail's bytes. `id` is the photo's id.
#[myko_view_item]
#[derive(Eq)]
pub struct ThumbnailBytes {
    pub id: Arc<str>,
    #[serde(with = "myko::bytes")]
    pub bytes: Vec<u8>,
}

/// Every thumbnail this node holds.
#[myko_view(ThumbnailBytes)]
#[derive(PartialEq, Eq)]
pub struct Thumbnails {}

impl ViewHandler for Thumbnails {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        Ok(LocalView::new(ctx.entities::<Thumbnail>()?.map_entries(
            |id, thumbnail| {
                (
                    Arc::clone(id),
                    Arc::new(ThumbnailBytes {
                        id: Arc::clone(id),
                        bytes: thumbnail.bytes.clone(),
                    }),
                )
            },
        )))
    }
}

/// A shelf of albums one node shared with one principal. `id` is the shelf's id.
#[myko_view_item]
#[derive(Eq)]
pub struct ShelfListing {
    pub id: Arc<str>,
    pub owner: String,
    pub grantee: String,
    pub albums: Vec<AlbumTitle>,
}

/// Every shelf this node holds: its own, and those shared with it.
#[myko_view(ShelfListing)]
#[derive(PartialEq, Eq)]
pub struct Shelves {}

impl ViewHandler for Shelves {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        Ok(LocalView::new(ctx.entities::<Shelf>()?.map_entries(
            |id, shelf| {
                (
                    Arc::clone(id),
                    Arc::new(ShelfListing {
                        id: Arc::clone(id),
                        owner: shelf.owner.clone(),
                        grantee: shelf.grantee.clone(),
                        albums: shelf.albums.clone(),
                    }),
                )
            },
        )))
    }
}

/// Making a photo's thumbnail, saved with [`crate::RecordThumbnail`].
#[myko_work(list = ThumbnailsMissing)]
pub struct MakeThumbnail;
