//! What the screen reads about this node's own settings: where it links, and which albums it watches.

use std::sync::Arc;

use myko::{
    MykoItem as _,
    hyphae::{MapEntriesExt as _, SelectExt as _},
    myko_view, myko_view_item,
    view::{LocalView, ViewBuildArgs, ViewBuildOutput, ViewHandler},
};
use myko_node::{LinkedPeer, WatchedWalk};
use myko_photos_core::Album;

/// One linked place. `endpoint` is its endpoint address as JSON, so a stale one can be told apart.
#[myko_view_item]
#[derive(Eq)]
pub struct LinkRow {
    pub id: Arc<str>,
    pub endpoint_id: String,
    pub endpoint: String,
}

/// Every place this node links to.
#[myko_view(LinkRow)]
#[derive(PartialEq, Eq)]
pub struct Links {}

impl ViewHandler for Links {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        Ok(LocalView::new(ctx.entities::<LinkedPeer>()?.map_entries(
            |id, link| {
                (
                    Arc::clone(id),
                    Arc::new(LinkRow {
                        id: Arc::clone(id),
                        endpoint_id: link.endpoint.id.to_string(),
                        endpoint: serde_json::to_string(&link.endpoint).unwrap_or_default(),
                    }),
                )
            },
        )))
    }
}

/// One album this node watches. `id` is the album's id.
#[myko_view_item]
#[derive(Eq)]
pub struct WatchedAlbum {
    pub id: Arc<str>,
}

/// Every album this node watches.
#[myko_view(WatchedAlbum)]
#[derive(PartialEq, Eq)]
pub struct WatchedAlbums {}

impl ViewHandler for WatchedAlbums {
    fn build_cell(
        ctx: ViewBuildArgs<Self>,
    ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
        Ok(LocalView::new(
            ctx.entities::<WatchedWalk>()?
                .select(|watched| watched.walk.start.ty == Album::TYPE_NAME)
                .map_entries(|_, watched| {
                    let album = Arc::clone(&watched.walk.start.id);
                    (Arc::clone(&album), Arc::new(WatchedAlbum { id: album }))
                }),
        ))
    }
}
