//! Photos listed with the title of the album they are in.

use std::sync::Arc;

use myko::{
    hyphae::{InnerJoinExt as _, MapEntriesExt as _, MapQuery},
    myko_view, myko_view_item,
    prelude::Querying as _,
    view::{LocalView, ViewBuildArgs, ViewBuildOutput, ViewHandler},
};

use crate::{Album, AlbumId, Favorite, GetAllAlbums, GetAllPhotos, Photo, PhotoAlbumIdRelation};

/// A photo with the title of its album.
///
/// `id` is always the photo ID, so a list keeps its rows when either the photo
/// or its album changes.
#[allow(clippy::derive_partial_eq_without_eq)]
#[myko_view_item]
pub struct PhotoWithAlbum {
    pub id: Arc<str>,
    pub caption: String,
    pub favorite: Favorite,
    pub album_id: AlbumId,
    pub album_title: String,
}

/// Returns every photo whose album currently exists.
#[myko_view(PhotoWithAlbum)]
pub struct GetPhotosWithAlbum {}

impl ViewHandler for GetPhotosWithAlbum {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        Ok(LocalView::new(photos_with_album(
            ctx.view_context.query_map_by_str(GetAllPhotos {})?,
            ctx.view_context.query_map_by_str(GetAllAlbums {})?,
        )))
    }
}

fn photos_with_album(
    photos: impl MapQuery<Key = Arc<str>, Value = Arc<Photo>>,
    albums: impl MapQuery<Key = Arc<str>, Value = Arc<Album>>,
) -> impl MapQuery<Key = Arc<str>, Value = Arc<PhotoWithAlbum>> {
    albums
        .inner_join_fk::<PhotoAlbumIdRelation, _>(photos)
        .map_entries(|(_album_id, photo_id), (album, photo)| {
            (
                photo_id.clone(),
                Arc::new(PhotoWithAlbum {
                    id: photo_id.clone(),
                    caption: photo.caption.clone(),
                    favorite: photo.favorite,
                    album_id: photo.album_id.clone(),
                    album_title: album.title.clone(),
                }),
            )
        })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use myko::hyphae::{CellMap, MapDiff};

    use super::*;

    // NOTE(ts): hyphae's scheduler is process-wide, so tests that sample reactive
    // state at an instant take this lock first.
    static SCHEDULER: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SCHEDULER
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn photo(id: &str, album_id: &str) -> Arc<Photo> {
        Arc::new(Photo {
            id: id.into(),
            album_id: album_id.into(),
            caption: id.to_owned(),
            favorite: Favorite::NotMarked,
            width: 1,
            height: 1,
            original: Vec::new(),
        })
    }

    fn album(id: &str, title: &str) -> Arc<Album> {
        Arc::new(Album {
            id: id.into(),
            title: title.to_owned(),
        })
    }

    fn collect_updates(diff: &MapDiff<Arc<str>, Arc<PhotoWithAlbum>>, into: &mut Vec<Arc<str>>) {
        match diff {
            MapDiff::Update { key, .. } => into.push(key.clone()),
            MapDiff::Batch { changes } => {
                for change in changes {
                    collect_updates(change, into);
                }
            }
            MapDiff::Initial { .. } | MapDiff::Insert { .. } | MapDiff::Remove { .. } => {}
        }
    }

    #[test]
    fn renaming_an_album_updates_only_its_photos() {
        let _serial = serial();
        let photos = CellMap::new();
        let albums = CellMap::new();
        photos.insert("photo-a".into(), photo("photo-a", "summer"));
        photos.insert("photo-b".into(), photo("photo-b", "winter"));
        albums.insert("summer".into(), album("summer", "Summer"));
        albums.insert("winter".into(), album("winter", "Winter"));
        let joined = photos_with_album(photos, albums.clone()).materialize();
        let changed = Arc::new(Mutex::new(Vec::new()));
        let changed_for_guard = changed.clone();
        let _guard = joined.subscribe_diffs(move |diff| {
            collect_updates(
                diff,
                &mut changed_for_guard
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            );
        });

        albums.insert("summer".into(), album("summer", "Summer 2026"));

        let changed = changed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(!changed.is_empty());
        assert!(changed.iter().all(|key| key.as_ref() == "photo-a"));
        drop(changed);
        assert_eq!(
            joined
                .get_value(&Arc::<str>::from("photo-a"))
                .map(|row| row.album_title.clone()),
            Some("Summer 2026".to_owned())
        );
        assert_eq!(
            joined
                .get_value(&Arc::<str>::from("photo-b"))
                .map(|row| row.album_title.clone()),
            Some("Winter".to_owned())
        );
    }

    #[test]
    fn a_row_needs_its_album_and_keeps_the_photo_id() {
        let _serial = serial();
        let photos = CellMap::new();
        let albums = CellMap::new();
        photos.insert("photo-a".into(), photo("photo-a", "summer"));
        let joined = photos_with_album(photos.clone(), albums.clone()).materialize();
        assert!(joined.is_empty());

        albums.insert("summer".into(), album("summer", "Summer"));
        let key: Arc<str> = "photo-a".into();
        assert_eq!(
            joined.get_value(&key).map(|row| row.id.clone()),
            Some(key.clone())
        );

        photos.insert("photo-a".into(), photo("photo-a", "spring"));
        assert!(!joined.contains_key(&key));
        albums.insert("spring".into(), album("spring", "Spring"));
        assert_eq!(joined.get_value(&key).map(|row| row.id.clone()), Some(key));
    }
}
