// Assertions report what each node held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::{
    path::Path,
    time::{Duration, Instant},
};

use myko::{CommandHandler, entities::principal::PrincipalId};
use myko_federation::{
    MykoCommand, MykoCommandContract, MykoItem, PermissionRole, Walk, entry::EntityRef,
};
use myko_iroh::BlobAsk;
use myko_node::{
    CreatePrincipal, Grant, Link, NodeRuntime, Watch,
    blobs::{Blob, BlobRef, Held},
    presented,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

mod library {
    use myko::{
        CommandContext, CommandError, CommandHandler, blob::Blob, myko_command, myko_edge,
        myko_item,
    };

    #[myko_item(filters = false, deletes = false)]
    pub struct Album {
        pub title: String,
    }

    #[myko_item(filters = false, deletes = false)]
    pub struct Photo {
        pub caption: String,
        #[blob]
        pub original: Blob,
    }

    #[myko_edge(Album => Photo, member)]
    pub struct InAlbum;

    #[myko_command]
    pub struct CreateAlbum {
        pub album: AlbumId,
    }

    impl CommandHandler for CreateAlbum {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.own::<Album>(&self.album)?;
            ctx.emit_set(&Album {
                title: String::new(),
                id: self.album,
            })
        }
    }

    /// Saves a photo whose original is already in this node's blob store.
    #[myko_command]
    pub struct AddPhoto {
        pub album: AlbumId,
        pub photo: PhotoId,
        pub original: Blob,
    }

    impl CommandHandler for AddPhoto {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_set(&Photo {
                id: self.photo.clone(),
                caption: String::new(),
                original: self.original,
            })?;
            ctx.connect(&self.album, &self.photo, InAlbum)
        }
    }
}

use library::{AddPhoto, Album, AlbumId, CreateAlbum, Photo, PhotoId};

const RETRY: Duration = Duration::from_millis(50);

async fn open(directory: &Path) -> Result<NodeRuntime, Box<dyn std::error::Error>> {
    let node = NodeRuntime::open_loopback(directory, RETRY).await?;
    if node.slip()?.is_none() {
        run(
            &node,
            CreatePrincipal {
                principal: principal(&node),
                name: "Owner".to_owned(),
                label: None,
            },
        )?;
    }
    Ok(node)
}

fn principal(node: &NodeRuntime) -> PrincipalId {
    PrincipalId::from(format!("owner-of-{}", node.node_key()))
}

fn run<C>(node: &NodeRuntime, command: C) -> Result<C::Output, myko::AppError>
where
    C: CommandHandler + MykoCommand + MykoCommandContract<Output = C::Result>,
{
    node.application().exec_command(command)
}

async fn eventually_async<F: std::future::Future<Output = bool>>(
    what: &str,
    done: impl Fn() -> F,
) -> Result<(), String> {
    let started = Instant::now();
    while !done().await {
        if started.elapsed() > Duration::from_secs(60) {
            return Err(format!("timed out waiting until {what}"));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Ok(())
}

fn bytes(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|at| (at as u8).wrapping_mul(31).wrapping_add(seed) ^ ((at >> 10) as u8))
        .collect()
}

fn album() -> AlbumId {
    AlbumId::from("album")
}

async fn add_photo(
    owner: &NodeRuntime,
    photo: &str,
    original: Vec<u8>,
) -> Result<(PhotoId, Blob), Box<dyn std::error::Error>> {
    let original = owner.blobs().add(original, "image/jpeg").await?;
    let photo = PhotoId::from(photo);
    run(
        owner,
        AddPhoto {
            album: album(),
            photo: photo.clone(),
            original: original.clone(),
        },
    )?;
    Ok((photo, original))
}

/// An album on `owner`, granted to each of `grantees` for everything, which
/// each links to `through` and watches.
fn share(owner: &NodeRuntime, grantees: &[(&NodeRuntime, &NodeRuntime)]) -> TestResult {
    if owner.node().entity::<Album>(&album())?.is_none() {
        run(owner, CreateAlbum { album: album() })?;
    }
    for (grantee, through) in grantees {
        run(
            owner,
            Grant {
                start: EntityRef::new(Album::TYPE_NAME, album().as_ref()),
                grantee: principal(grantee),
                role: PermissionRole::Full,
                what: "album".to_owned(),
            },
        )?;
        link(grantee, through)?;
        run(
            grantee,
            Watch {
                walk: Walk::from::<Album>(&album()),
            },
        )?;
    }
    Ok(())
}

fn link(node: &NodeRuntime, to: &NodeRuntime) -> TestResult {
    run(
        node,
        Link {
            reference: to.descriptor().into(),
        },
    )?;
    Ok(())
}

async fn holds(node: &NodeRuntime, blob: &Blob) -> bool {
    matches!(node.blobs().held(blob).await, Ok(Held::Complete { .. }))
}

/// What `caller` gets back when it asks `source` for a photo's original.
async fn ask(
    caller: &NodeRuntime,
    source: &NodeRuntime,
    photo: &str,
    walk: Walk,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
    let mut answer = caller
        .replicator()
        .ask_blob(
            source.address(),
            &BlobAsk {
                walk,
                entity: EntityRef::new(Photo::TYPE_NAME, photo),
                field: Photo::ORIGINAL.name().to_owned(),
                slip: caller.slip()?.and_then(|slip| presented(&slip)),
                missing: vec![0],
            },
        )
        .await?;
    Ok(answer.read_to_end(1 << 30).await?)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blob_added_on_one_node_arrives_verified_on_a_watcher() -> TestResult {
    let (owner_dir, friend_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    share(&owner, &[(&friend, &owner)])?;
    let original = bytes(1, 3 * 1024 * 1024 + 17);
    let (photo, blob) = add_photo(&owner, "p", original.clone()).await?;

    eventually_async("the watcher holds the original", || holds(&friend, &blob)).await?;
    assert_eq!(
        friend
            .blobs()
            .get::<Photo>(&photo, Photo::ORIGINAL)
            .await?
            .as_ref(),
        original.as_slice(),
        "the watcher's bytes are the owner's"
    );
    friend.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_with_no_path_gets_what_a_missing_blob_gets() -> TestResult {
    let (owner_dir, friend_dir, stranger_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    let stranger = open(stranger_dir.path()).await?;
    share(&owner, &[(&friend, &owner)])?;
    let (photo, _) = add_photo(&owner, "p", bytes(2, 70_000)).await?;
    link(&stranger, &owner)?;

    let walk = Walk::from::<Album>(&album());
    let asked = ask(&stranger, &owner, photo.as_ref(), walk.clone()).await?;
    let missing = ask(&stranger, &owner, "no-such-photo", walk).await?;
    let from_photo = ask(
        &stranger,
        &owner,
        photo.as_ref(),
        Walk::from::<Photo>(&photo),
    )
    .await?;
    assert_eq!(
        (asked.len(), missing.len(), from_photo.len()),
        (0, 0, 0),
        "a caller with no path to the photo is answered as for a photo that does not exist"
    );
    let granted = ask(
        &friend,
        &owner,
        photo.as_ref(),
        Walk::from::<Album>(&album()),
    )
    .await?;
    assert!(
        granted.len() > 70_000,
        "a node with a path is served the bytes"
    );
    friend.shutdown().await?;
    stranger.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_transfer_broken_halfway_resumes_and_completes() -> TestResult {
    let (owner_dir, friend_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    share(&owner, &[(&friend, &owner)])?;
    let original = bytes(3, 192 * 1024 * 1024);
    let (_, blob) = add_photo(&owner, "big", original.clone()).await?;

    eventually_async("part of the original has arrived", || async {
        matches!(friend.blobs().held(&blob).await, Ok(Held::Partial { .. }))
    })
    .await?;
    friend.shutdown().await?;
    owner.shutdown().await?;

    let friend = open(friend_dir.path()).await?;
    let partial = friend.blobs().held(&blob).await?;
    assert!(
        matches!(partial, Held::Partial { bytes } if bytes > 0 && bytes < blob.size),
        "what was verified before the break is kept: {partial:?}"
    );
    let owner = open(owner_dir.path()).await?;
    link(&friend, &owner)?;
    eventually_async("the original completes", || holds(&friend, &blob)).await?;
    assert_eq!(
        friend.blobs().read(&blob).await?.as_deref(),
        Some(original.as_slice()),
        "the resumed bytes are the owner's"
    );
    friend.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

fn stored_files(dir: &Path) -> usize {
    std::fs::read_dir(dir.join("blobs").join("data"))
        .map(|files| {
            files
                .filter_map(Result::ok)
                .filter(|file| file.path().extension().is_some_and(|ext| ext == "data"))
                .count()
        })
        .unwrap_or(0)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn equal_bytes_are_stored_once_and_unnamed_bytes_are_swept() -> TestResult {
    let dir = tempfile::tempdir()?;
    let owner = open(dir.path()).await?;
    share(&owner, &[])?;
    let (first, a) = add_photo(&owner, "one", bytes(4, 200_000)).await?;
    let (_, again) = add_photo(&owner, "two", bytes(4, 200_000)).await?;
    assert_eq!(a.blake3, again.blake3, "equal bytes have one key");
    assert_eq!(stored_files(dir.path()), 1, "equal bytes are stored once");

    let (_, b) = add_photo(&owner, "one", bytes(5, 200_000)).await?;
    let (_, c) = add_photo(&owner, "two", bytes(6, 200_000)).await?;
    assert_eq!(first.as_ref(), "one");
    eventually_async("bytes no entity names are swept", || async {
        matches!(owner.blobs().held(&a).await, Ok(Held::Missing))
    })
    .await?;
    assert!(
        holds(&owner, &b).await && holds(&owner, &c).await,
        "named bytes stay"
    );
    owner.shutdown().await?;

    let owner = open(dir.path()).await?;
    assert!(
        holds(&owner, &b).await && holds(&owner, &c).await,
        "a restart keeps the blobs"
    );
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_watching_through_another_gets_the_blob_from_it() -> TestResult {
    let (owner_dir, middle_dir, far_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let owner = open(owner_dir.path()).await?;
    let middle = open(middle_dir.path()).await?;
    let far = open(far_dir.path()).await?;
    share(&owner, &[(&middle, &owner), (&far, &middle)])?;
    let original = bytes(7, 1024 * 1024);
    let (photo, blob) = add_photo(&owner, "p", original.clone()).await?;

    eventually_async("the far node holds the original", || holds(&far, &blob)).await?;
    assert_eq!(
        far.blobs()
            .get::<Photo>(&photo, Photo::ORIGINAL)
            .await?
            .as_ref(),
        original.as_slice()
    );
    owner.shutdown().await?;
    far.shutdown().await?;
    middle.shutdown().await?;
    Ok(())
}

#[test]
fn a_blob_ref_names_the_field_as_it_is_stored() {
    let of = BlobRef::new::<Photo>(&PhotoId::from("p"), Photo::ORIGINAL);
    assert_eq!(of.field, "original");
    assert_eq!(of.entity, EntityRef::new(Photo::TYPE_NAME, "p"));
}

/// Bytes are served only through Myko's own ask, which the walk gate decides:
/// a node that speaks the Iroh blob protocol, which names bytes by hash alone,
/// is refused before it can name a hash, so a held hash and an unknown one are
/// answered alike.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_iroh_blob_protocol_is_refused_for_held_and_unknown_hashes() -> TestResult {
    let owner_dir = tempfile::tempdir()?;
    let owner = open(owner_dir.path()).await?;
    let (_, blob) = add_photo(&owner, "p", bytes(3, 70_000)).await?;
    assert!(holds(&owner, &blob).await, "the owner holds the bytes");
    let raw = iroh::Endpoint::builder(iroh::endpoint::presets::Minimal)
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")?
        .bind()
        .await?;

    let mut answers = Vec::new();
    for hash in [*blob.blake3.as_bytes(), [7; 32]] {
        let answer = match raw.connect(owner.address(), iroh_blobs::ALPN).await {
            Ok(connection) => {
                match iroh_blobs::get::request::get_blob(connection, hash.into())
                    .bytes()
                    .await
                {
                    Ok(bytes) => format!("served {} bytes", bytes.len()),
                    Err(_) => "no bytes".to_owned(),
                }
            }
            Err(_) => "refused".to_owned(),
        };
        answers.push(answer);
    }
    let myko = raw
        .connect(owner.address(), myko_iroh::MYKO_BLOB_ALPN)
        .await;
    raw.close().await;
    owner.shutdown().await?;

    assert_eq!(
        answers,
        ["refused", "refused"],
        "the Iroh blob protocol serves no hash, held or not"
    );
    assert!(
        myko.is_ok(),
        "the same endpoint reaches Myko's blob ask: {myko:?}"
    );
    Ok(())
}
