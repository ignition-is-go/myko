//! In-memory Myko server for client and UI development.
//!
//! Run with:
//! `cargo run -p myko-server --example dummy_server --target-dir target/agent`
//!
//! Override the listener with `MYKO_DEMO_BIND_ADDR` (default: `127.0.0.1:5155`)
//! and its advertised host with `MYKO_DEMO_ADVERTISE_ADDR`.

use std::{env, net::SocketAddr, sync::Arc};

use myko::tracing;
use myko_photo_fixtures::{Album, AlbumId, Favorite, Photo, PhotoId};
use myko_server::{MykoServer, NullPersister, peer_registry::PeerRegistryConfig};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let _telemetry = myko_server::telemetry::init_from_env();
    let bind_addr = env::var("MYKO_DEMO_BIND_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:5155".to_owned())
        .parse::<SocketAddr>()?;

    let advertise_address =
        env::var("MYKO_DEMO_ADVERTISE_ADDR").unwrap_or_else(|_| bind_addr.ip().to_string());
    let server = MykoServer::builder()
        .with_bind_addr(bind_addr)
        .with_peer_registry(PeerRegistryConfig {
            address: advertise_address,
            port: bind_addr.port(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        })
        .with_default_persister(Arc::new(NullPersister))
        .after_init(|server| {
            let ctx = server.ctx();
            let albums = [
                ("album-summer", "Summer"),
                ("album-winter", "Winter"),
                ("album-garden", "Garden"),
            ];
            for (id, title) in albums {
                let album = Album {
                    id: AlbumId::from(id),
                    title: title.to_owned(),
                };
                if let Err(error) = ctx.set(&album) {
                    tracing::error!(%error, album_id = id, "failed to seed album");
                }
            }

            let photos = [
                ("photo-1", "Harbour at dusk", Favorite::Marked, "album-summer"),
                ("photo-2", "Beach morning", Favorite::Marked, "album-summer"),
                ("photo-3", "First snow", Favorite::NotMarked, "album-winter"),
            ];
            for (id, caption, favorite, album_id) in photos {
                let photo = Photo {
                    id: PhotoId::from(id),
                    album_id: AlbumId::from(album_id),
                    caption: caption.to_owned(),
                    favorite,
                    width: 1600,
                    height: 1067,
                    original: Vec::new(),
                };
                if let Err(error) = ctx.set(&photo) {
                    tracing::error!(%error, photo_id = id, "failed to seed photo");
                }
            }
        })
        .build();

    server.run().await
}
