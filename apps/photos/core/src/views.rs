//! What the app's screens read, and the thumbnail work list. Each view
//! changes only the rows a change affects.

use std::sync::Arc;

use myko::{
    WorkRow,
    hyphae::{InnerJoinExt as _, LeftJoinExt as _, MapEntriesExt as _, SelectExt as _},
    myko_subtype, myko_view, myko_view_item, myko_work,
    view::{LocalView, ViewBuildArgs, ViewBuildOutput, ViewHandler},
};

use crate::{Album, AlbumId, Blob, Favorite, InAlbum, Photo, PhotoId, THUMBNAIL_FITS, Thumbnail};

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
    pub original: Blob,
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
                            original: photo.original.clone(),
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

/// A photo in an album with no thumbnail, or one made for a smaller bound than [`THUMBNAIL_FITS`]. `id` is `album/photo`.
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

/// Every photo in an album whose thumbnail is missing or too small: the work list of [`MakeThumbnail`].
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
                .map_joined_values(|_, _, thumbnails| {
                    thumbnails
                        .iter()
                        .all(|(_, thumbnail)| thumbnail.fits < THUMBNAIL_FITS)
                })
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

/// A thumbnail's image. `id` is the photo's id.
#[myko_view_item]
#[derive(Eq)]
pub struct ThumbnailImage {
    pub id: Arc<str>,
    pub image: Blob,
}

/// Every thumbnail this node holds.
#[myko_view(ThumbnailImage)]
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
                    Arc::new(ThumbnailImage {
                        id: Arc::clone(id),
                        image: thumbnail.image.clone(),
                    }),
                )
            },
        )))
    }
}

/// Making a photo's thumbnail, saved with [`crate::RecordThumbnail`].
#[myko_work(list = ThumbnailsMissing)]
pub struct MakeThumbnail;
