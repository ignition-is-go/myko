//! A Leptos client over the photo library.

use leptos::prelude::*;
use myko_photo_fixtures::{AlbumId, GetAllPhotos};
use myko_leptos::{live_query, provide_myko};

/// Lists the photos in one album and keeps the list current.
// NOTE(ts): the `component` macro moves the body into a props wrapper, so a
// `#[must_use]` written here never reaches the function clippy checks.
#[expect(clippy::must_use_candidate)]
#[component]
pub fn AlbumPhotos(album_id: AlbumId) -> impl IntoView {
    provide_myko("localhost:5155");
    let photos = live_query(|| GetAllPhotos {});
    view! {
        <ul>
            {move || {
                photos
                    .get()
                    .iter()
                    .filter(|photo| photo.album_id == album_id)
                    .map(|photo| view! { <li>{photo.caption.clone()}</li> })
                    .collect_view()
            }}
        </ul>
    }
}
