// Assertions report what each node held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::{
    path::Path,
    time::{Duration, Instant},
};

use myko::{CommandHandler, entities::principal::PrincipalId};
use myko_federation::{
    LogPosition, MykoCommand, MykoCommandContract, MykoItem, NodeEvent, NodeId, PermissionRole,
    PresentedSlip, ReplicationCheckpoint, ReplicationCursorStore as _, Subject, Walk,
    WalkBatchRest,
    entry::{EdgeRef, EntityRef},
};
use myko_node::{
    CreatePrincipal, EntityGrant, Grant, Link, NodeRuntime, RemoveGrant, Standing, Unlink, Unwatch,
    WalkLinkState, Watch, peer_id, presented,
};
use myko_wire::{NodeFrame, NodeRequest, NodeRequestEnvelope};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A photo library declared the way an application declares one: entities,
/// edges and commands, and nothing that names a scope or a service.
mod library {
    use myko::{CommandContext, CommandError, CommandHandler, myko_command, myko_edge, myko_item};

    #[myko_item(filters = false, deletes = false)]
    pub struct Album {
        pub title: String,
    }

    #[myko_item(filters = false, deletes = false)]
    pub struct Photo {
        pub caption: String,
    }

    #[myko_item(filters = false, deletes = false)]
    pub struct Chunk {
        pub bytes: Vec<u8>,
    }

    #[myko_edge(Album => Photo, member)]
    pub struct InAlbum;

    #[myko_edge(Photo => Chunk, contains)]
    pub struct Piece {
        pub index: u32,
    }

    #[myko_command]
    pub struct CreateAlbum {
        pub album: AlbumId,
    }

    impl CommandHandler for CreateAlbum {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.own::<Album>(&self.album)?;
            ctx.emit_set(&Album {
                title: format!("Album {}", self.album),
                id: self.album,
            })
        }
    }

    /// Saves a photo, its bytes and its place in an album as one group.
    #[myko_command]
    pub struct AddPhoto {
        pub album: AlbumId,
        pub photo: PhotoId,
        pub bytes: Vec<u8>,
    }

    impl CommandHandler for AddPhoto {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            let chunk = ChunkId::from(format!("{}-bytes", self.photo));
            ctx.emit_set(&Photo {
                id: self.photo.clone(),
                caption: String::new(),
            })?;
            ctx.emit_set(&Chunk {
                id: chunk.clone(),
                bytes: self.bytes,
            })?;
            ctx.connect(&self.photo, &chunk, Piece { index: 0 })?;
            ctx.connect(&self.album, &self.photo, InAlbum)
        }
    }

    /// Saves many captioned photos into an album as one group.
    #[myko_command]
    pub struct AddPhotos {
        pub album: AlbumId,
        pub prefix: String,
        pub count: u32,
    }

    impl CommandHandler for AddPhotos {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            for index in 0..self.count {
                let photo = PhotoId::from(format!("{}-{index}", self.prefix));
                ctx.emit_set(&Photo {
                    id: photo.clone(),
                    caption: String::new(),
                })?;
                ctx.connect(&self.album, &photo, InAlbum)?;
            }
            Ok(())
        }
    }

    /// Gives the principal this node acts for many more albums and many
    /// more nodes, as one group.
    #[myko_command]
    pub struct Populate {
        pub albums: u32,
        pub nodes: u32,
    }

    impl CommandHandler for Populate {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            use myko::entities::principal::{Established, Slip, SlipId, SlipStanding, owner_edge};
            use myko_federation::{MykoItem as _, PermissionRole, entry::EntityRef};

            let Some(own) = ctx.slip()? else {
                return Err(CommandError::reject("this node acts for nobody"));
            };
            for index in 0..self.albums {
                let album = AlbumId::from(format!("owned-{index}"));
                ctx.own::<Album>(&album)?;
                ctx.emit_set(&Album {
                    title: format!("Owned {index}"),
                    id: album,
                })?;
            }
            for index in 0..self.nodes {
                let id = SlipId::from(format!("node-{index}"));
                ctx.connect_named(owner_edge(
                    &own.principal,
                    EntityRef::new(Slip::TYPE_NAME, id.as_ref()),
                ))?;
                ctx.emit_set(&Slip {
                    id,
                    principal: own.principal.clone(),
                    role: PermissionRole::Full,
                    standing: SlipStanding::Held,
                    established: Established::Vouched { by: own.node() },
                })?;
            }
            Ok(())
        }
    }

    #[myko_command]
    pub struct PlaceInAlbum {
        pub album: AlbumId,
        pub photo: PhotoId,
    }

    impl CommandHandler for PlaceInAlbum {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.connect(&self.album, &self.photo, InAlbum)
        }
    }

    #[myko_command]
    pub struct SetCaption {
        pub photo: PhotoId,
        pub caption: String,
    }

    impl CommandHandler for SetCaption {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_set(&Photo {
                id: self.photo,
                caption: self.caption,
            })
        }
    }
}

use library::{
    AddPhoto, AddPhotos, Album, AlbumId, Chunk, ChunkId, CreateAlbum, InAlbum, Photo, PhotoId,
    Piece, PlaceInAlbum, Populate, SetCaption,
};

const RETRY: Duration = Duration::from_millis(50);

/// Opens a node that acts for a principal of its own, so two nodes opened
/// here are strangers to each other until a grant names one.
async fn open(directory: &Path) -> Result<NodeRuntime, Box<dyn std::error::Error>> {
    let node = NodeRuntime::open_loopback(directory, RETRY).await?;
    if node.slip()?.is_none() {
        run(
            &node,
            CreatePrincipal {
                principal: PrincipalId::from(format!("owner-of-{}", node.node_key())),
                name: "Owner".to_owned(),
                label: None,
            },
        )?;
    }
    Ok(node)
}

fn run<C>(node: &NodeRuntime, command: C) -> Result<C::Output, myko::AppError>
where
    C: CommandHandler + MykoCommand + MykoCommandContract<Output = C::Result>,
{
    node.application().exec_command(command)
}

async fn eventually(what: &str, done: impl Fn() -> bool) -> Result<(), String> {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > Duration::from_secs(20) {
            return Err(format!("timed out waiting until {what}"));
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    Ok(())
}

/// The principal a node acts for.
fn principal(node: &NodeRuntime) -> PrincipalId {
    PrincipalId::from(format!("owner-of-{}", node.node_key()))
}

fn shown(node: &NodeRuntime) -> Option<PresentedSlip> {
    node.slip().ok().flatten().and_then(|slip| presented(&slip))
}

fn album_ref(album: &AlbumId) -> EntityRef {
    EntityRef::new(Album::TYPE_NAME, album.as_ref())
}

fn grant(
    source: &NodeRuntime,
    album: &AlbumId,
    grantee: PrincipalId,
    role: PermissionRole,
) -> TestResult {
    run(
        source,
        Grant {
            start: album_ref(album),
            grantee,
            role,
            what: album.to_string(),
        },
    )?;
    Ok(())
}

fn share(source: &NodeRuntime, album: &AlbumId, with: &NodeRuntime) -> TestResult {
    grant(source, album, principal(with), PermissionRole::Viewer)
}

/// What a node holds of the grant on an album to a principal.
fn granted(node: &NodeRuntime, album: &AlbumId, to: &NodeRuntime) -> Option<Standing> {
    let (start, grantee) = (album_ref(album), principal(to));
    node.node()
        .entities::<EntityGrant>()
        .ok()?
        .snapshot()
        .into_iter()
        .find(|(_, grant)| grant.start == start && grant.grantee == grantee)
        .map(|(_, grant)| grant.standing)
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

fn watch(node: &NodeRuntime, album: &AlbumId) -> TestResult {
    run(
        node,
        Watch {
            walk: Walk::from::<Album>(album),
        },
    )?;
    Ok(())
}

fn caption(node: &NodeRuntime, photo: &PhotoId) -> Option<String> {
    node.node()
        .entity::<Photo>(photo)
        .ok()
        .flatten()
        .map(|photo| photo.caption.clone())
}

fn has_album(node: &NodeRuntime, album: &AlbumId) -> bool {
    matches!(node.node().entity::<Album>(album), Ok(Some(_)))
}

/// Entries copied from other nodes, leaving out what a node is sent without
/// watching anything: whom each linked node acts for, and the notice of each
/// grant that names its principal.
fn copied_entries(node: &NodeRuntime) -> Result<usize, myko_federation::NodeError> {
    use myko::entities::principal::{Principal, SLIP_FOR, Slip};
    let description = [
        Slip::TYPE_NAME,
        Principal::TYPE_NAME,
        SLIP_FOR,
        EntityGrant::TYPE_NAME,
        myko_node::GIVEN,
    ];
    Ok(node
        .node()
        .events_after(None)?
        .into_iter()
        .map(|envelope| match envelope.event {
            NodeEvent::EntriesCopied { entries, .. } => entries
                .iter()
                .filter(|entry| !description.contains(entry.subject.ty()))
                .count(),
            _ => 0,
        })
        .sum())
}

async fn following(node: &NodeRuntime) -> Result<(), String> {
    eventually("every walk follower has a stream open", || {
        node.walk_statuses().is_ok_and(|statuses| {
            !statuses.is_empty()
                && statuses
                    .iter()
                    .all(|status| status.link == WalkLinkState::Following)
        })
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn linked_node_receives_nothing_until_it_watches() -> TestResult {
    let (source_dir, watcher_dir, bystander_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let source = open(source_dir.path()).await?;
    let watcher = open(watcher_dir.path()).await?;
    let bystander = open(bystander_dir.path()).await?;
    let (album, photo) = (AlbumId::from("a"), PhotoId::from("p"));
    run(
        &source,
        CreateAlbum {
            album: album.clone(),
        },
    )?;
    run(
        &source,
        AddPhoto {
            album: album.clone(),
            photo: photo.clone(),
            bytes: vec![7; 64],
        },
    )?;
    share(&source, &album, &watcher)?;
    share(&source, &album, &bystander)?;

    link(&watcher, &source)?;
    link(&bystander, &source)?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        (copied_entries(&watcher)?, watcher.walk_statuses()?.len()),
        (0, 0),
        "a link alone copies nothing and follows nothing"
    );
    assert_eq!(
        granted(&watcher, &album, &watcher),
        Some(Standing::Given(PermissionRole::Viewer)),
        "the notice of the grant arrived without the album"
    );
    assert!(!has_album(&watcher, &album));

    watch(&watcher, &album)?;
    eventually("the watcher holds the album and its photo", || {
        has_album(&watcher, &album) && caption(&watcher, &photo).is_some()
    })
    .await?;
    let bytes = watcher
        .node()
        .entity::<Chunk>(&ChunkId::from("p-bytes"))?
        .map(|chunk| chunk.bytes.clone());
    assert_eq!(bytes, Some(vec![7; 64]), "the photo's bytes came with it");
    assert_eq!(
        (copied_entries(&bystander)?, has_album(&bystander, &album)),
        (0, false),
        "a node linked to the same peer that did not ask received nothing"
    );

    run(
        &source,
        SetCaption {
            photo: photo.clone(),
            caption: "later".to_owned(),
        },
    )?;
    eventually("a later change reaches the watcher", || {
        caption(&watcher, &photo).as_deref() == Some("later")
    })
    .await?;
    assert_eq!(copied_entries(&bystander)?, 0);

    bystander.shutdown().await?;
    watcher.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watch_survives_restart() -> TestResult {
    let (source_dir, watcher_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let source = open(source_dir.path()).await?;
    let (album, photo) = (AlbumId::from("a"), PhotoId::from("p"));
    run(
        &source,
        CreateAlbum {
            album: album.clone(),
        },
    )?;
    run(
        &source,
        AddPhoto {
            album: album.clone(),
            photo: photo.clone(),
            bytes: vec![1; 8],
        },
    )?;

    let watcher = open(watcher_dir.path()).await?;
    share(&source, &album, &watcher)?;
    link(&watcher, &source)?;
    watch(&watcher, &album)?;
    eventually("the watcher holds the photo", || {
        caption(&watcher, &photo).is_some()
    })
    .await?;
    let held_before = copied_entries(&watcher)?;
    watcher.shutdown().await?;

    let watcher = open(watcher_dir.path()).await?;
    following(&watcher).await?;
    let statuses = watcher.walk_statuses()?;
    assert_eq!(statuses.len(), 1, "the watch and the link were restored");
    assert!(
        statuses.iter().all(|status| status.resumed_from.is_some()),
        "the follower asked from its saved checkpoint, not from the start: {statuses:?}"
    );
    assert_eq!(
        copied_entries(&watcher)?,
        held_before,
        "nothing was copied again"
    );

    run(
        &source,
        SetCaption {
            photo: photo.clone(),
            caption: "after restart".to_owned(),
        },
    )?;
    eventually("a change made after the restart arrives", || {
        caption(&watcher, &photo).as_deref() == Some("after restart")
    })
    .await?;
    assert_eq!(
        copied_entries(&watcher)?,
        held_before.saturating_add(1),
        "only the new entry was copied"
    );

    watcher.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_made_while_the_watcher_was_away_arrive_when_it_returns() -> TestResult {
    let (source_dir, watcher_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let source = open(source_dir.path()).await?;
    let (album, other) = (AlbumId::from("a"), AlbumId::from("other"));
    let (first, older, newer) = (
        PhotoId::from("first"),
        PhotoId::from("older"),
        PhotoId::from("newer"),
    );
    run(
        &source,
        CreateAlbum {
            album: album.clone(),
        },
    )?;
    run(
        &source,
        CreateAlbum {
            album: other.clone(),
        },
    )?;
    for (into, photo) in [(&album, &first), (&other, &older)] {
        run(
            &source,
            AddPhoto {
                album: into.clone(),
                photo: photo.clone(),
                bytes: vec![2; 8],
            },
        )?;
    }

    let watcher = open(watcher_dir.path()).await?;
    share(&source, &album, &watcher)?;
    link(&watcher, &source)?;
    watch(&watcher, &album)?;
    eventually("the watcher holds the first photo", || {
        caption(&watcher, &first).is_some()
    })
    .await?;
    assert_eq!(caption(&watcher, &older), None);
    let held_before = copied_entries(&watcher)?;
    watcher.shutdown().await?;

    run(
        &source,
        SetCaption {
            photo: first.clone(),
            caption: "changed while away".to_owned(),
        },
    )?;
    run(
        &source,
        AddPhoto {
            album: album.clone(),
            photo: newer.clone(),
            bytes: vec![3; 8],
        },
    )?;
    run(
        &source,
        PlaceInAlbum {
            album: album.clone(),
            photo: older.clone(),
        },
    )?;

    let watcher = open(watcher_dir.path()).await?;
    eventually("everything written while away arrives", || {
        caption(&watcher, &first).as_deref() == Some("changed while away")
            && caption(&watcher, &newer).is_some()
            && caption(&watcher, &older).is_some()
    })
    .await?;
    assert!(
        matches!(
            watcher
                .node()
                .entity::<Chunk>(&ChunkId::from("older-bytes")),
            Ok(Some(_))
        ),
        "a photo placed in the album while away came with the history it already had"
    );
    assert!(
        watcher
            .walk_statuses()?
            .iter()
            .all(|status| status.resumed_from.is_some()),
        "the follower resumed from its checkpoint"
    );
    // The caption; the new photo, its bytes and two edges; the edge to the
    // older photo; and the older photo, its bytes and the edge between them.
    assert_eq!(
        copied_entries(&watcher)?,
        held_before.saturating_add(9),
        "only what was written or newly reached while away was copied"
    );

    watcher.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watcher_of_one_album_holds_a_shared_photo_but_not_the_other_album() -> TestResult {
    let (source_dir, watcher_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let source = open(source_dir.path()).await?;
    let watcher = open(watcher_dir.path()).await?;
    let (a, b, photo) = (AlbumId::from("a"), AlbumId::from("b"), PhotoId::from("p"));
    let chunk = ChunkId::from("p-bytes");
    run(&source, CreateAlbum { album: a.clone() })?;
    run(&source, CreateAlbum { album: b.clone() })?;
    run(
        &source,
        AddPhoto {
            album: a.clone(),
            photo: photo.clone(),
            bytes: vec![9; 32],
        },
    )?;
    run(
        &source,
        PlaceInAlbum {
            album: b.clone(),
            photo: photo.clone(),
        },
    )?;
    share(&source, &b, &watcher)?;
    link(&watcher, &source)?;
    watch(&watcher, &b)?;

    eventually("the watcher holds album b and the shared photo", || {
        has_album(&watcher, &b) && caption(&watcher, &photo).is_some()
    })
    .await?;
    let node = watcher.node();
    assert_eq!(
        node.entity::<Chunk>(&chunk)?
            .map(|chunk| chunk.bytes.clone()),
        Some(vec![9; 32]),
        "the photo's bytes came with it"
    );
    assert!(node.edge::<InAlbum>(&b, &photo)?.is_some());
    assert!(node.edge::<Piece>(&photo, &chunk)?.is_some());
    assert!(!has_album(&watcher, &a), "album a was not asked for");
    assert!(node.edge::<InAlbum>(&a, &photo)?.is_none());
    let never_held = [
        Subject::Entity(album_ref(&a)),
        Subject::Edge(EdgeRef::of::<InAlbum>(&a, &photo)),
    ];
    for subject in &never_held {
        assert!(
            node.held_entries(subject)?.is_empty(),
            "no entry about {subject:?} reached the watcher"
        );
    }

    run(
        &source,
        SetCaption {
            photo: photo.clone(),
            caption: "seen from b".to_owned(),
        },
    )?;
    eventually("a change to the shared photo reaches the watcher", || {
        caption(&watcher, &photo).as_deref() == Some("seen from b")
    })
    .await?;
    for subject in &never_held {
        assert!(node.held_entries(subject)?.is_empty());
    }

    watcher.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

/// Opens a walk stream from `caller` to `source` and returns its frames as
/// they arrive.
fn follow_raw(
    caller: &NodeRuntime,
    source: &NodeRuntime,
    walk: Walk,
    after: Option<LogPosition>,
) -> flume::Receiver<NodeFrame> {
    let (frames, received) = flume::unbounded();
    let replicator = caller.replicator().clone();
    let peer = source.address();
    let slip = shown(caller);
    tokio::spawn(async move {
        let request = NodeRequestEnvelope::connected(NodeRequest::FollowWalk {
            walk,
            after,
            slip,
            introduction: None,
        });
        let _closed = replicator.forward_request(peer, request, &frames).await;
    });
    received
}

async fn next_frame(frames: &flume::Receiver<NodeFrame>) -> Result<NodeFrame, String> {
    tokio::time::timeout(Duration::from_secs(20), frames.recv_async())
        .await
        .map_err(|_| "no frame arrived".to_owned())?
        .map_err(|error| error.to_string())
}

/// The entries of a walk frame, or an error for any other frame.
fn entries_in(frame: NodeFrame) -> Result<usize, String> {
    match frame {
        NodeFrame::WalkBatch { part } => Ok(part.groups.iter().map(Vec::len).sum()),
        other => Err(format!("expected walk entries, got {other:?}")),
    }
}

/// Two albums of one photo each on `source`, the first granted to `caller`.
fn granted_and_ungranted(
    source: &NodeRuntime,
    caller: &NodeRuntime,
) -> Result<(AlbumId, AlbumId), Box<dyn std::error::Error>> {
    let (granted, ungranted) = (AlbumId::from("granted"), AlbumId::from("ungranted"));
    for album in [&granted, &ungranted] {
        run(
            source,
            CreateAlbum {
                album: album.clone(),
            },
        )?;
        run(
            source,
            AddPhoto {
                album: album.clone(),
                photo: PhotoId::from(format!("{album}-photo")),
                bytes: vec![5; 16],
            },
        )?;
    }
    share(source, &granted, caller)?;
    Ok((granted, ungranted))
}

/// Changes the photo of each album, the granted album's last.
fn recaption(source: &NodeRuntime, albums: [&AlbumId; 2], caption: &str) -> TestResult {
    for album in albums {
        run(
            source,
            SetCaption {
                photo: PhotoId::from(format!("{album}-photo")),
                caption: caption.to_owned(),
            },
        )?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ungranted_start_looks_like_missing_start() -> TestResult {
    let (source_dir, caller_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let source = open(source_dir.path()).await?;
    let caller = open(caller_dir.path()).await?;
    let (granted, ungranted) = granted_and_ungranted(&source, &caller)?;
    let no_such = AlbumId::from("no-such");
    let follow =
        |album: &AlbumId, after| follow_raw(&caller, &source, Walk::from::<Album>(album), after);

    let (held, missing, open_to_caller) = (
        follow(&ungranted, None),
        follow(&no_such, None),
        follow(&granted, None),
    );
    let (held_first, missing_first) = (next_frame(&held).await?, next_frame(&missing).await?);
    assert_eq!(
        held_first, missing_first,
        "a start the caller has no grant for answers exactly like a start that does not exist"
    );
    assert_eq!(
        serde_json::to_vec(&held_first)?,
        serde_json::to_vec(&missing_first)?
    );
    let NodeFrame::WalkBatch { part } = held_first else {
        return Err(format!("expected an open walk stream, got {held_first:?}").into());
    };
    assert!(part.groups.is_empty(), "nothing about the album was sent");
    assert!(matches!(
        part.rest,
        WalkBatchRest::Done { through: Some(_) }
    ));
    assert_eq!(
        entries_in(next_frame(&open_to_caller).await?)?,
        9,
        "the granted album came whole: album, photo, bytes, two edges, and both grants with their edges"
    );

    let past_the_journal = Some(LogPosition::new(u64::MAX));
    let (held_ahead, missing_ahead) = (
        next_frame(&follow(&ungranted, past_the_journal)).await?,
        next_frame(&follow(&no_such, past_the_journal)).await?,
    );
    assert!(
        matches!(held_ahead, NodeFrame::WalkCursorUnavailable { .. }),
        "a cursor past the journal is refused: {held_ahead:?}"
    );
    assert_eq!(held_ahead, missing_ahead);

    recaption(&source, [&ungranted, &granted], "changed")?;
    assert_eq!(entries_in(next_frame(&open_to_caller).await?)?, 1);
    assert!(
        held.is_empty() && missing.is_empty() && !held.is_disconnected(),
        "a change inside the ungranted album sent nothing, and the stream stayed open"
    );

    caller.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_given_later_sends_the_whole_walk_and_one_taken_back_stops_it() -> TestResult {
    let (source_dir, caller_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let source = open(source_dir.path()).await?;
    let caller = open(caller_dir.path()).await?;
    let (granted, ungranted) = granted_and_ungranted(&source, &caller)?;
    let held = follow_raw(&caller, &source, Walk::from::<Album>(&ungranted), None);
    let open_to_caller = follow_raw(&caller, &source, Walk::from::<Album>(&granted), None);
    assert_eq!(entries_in(next_frame(&held).await?)?, 0);
    assert_eq!(entries_in(next_frame(&open_to_caller).await?)?, 9);

    // The stream's cursor moves past this change while nothing is sent.
    recaption(&source, [&ungranted, &granted], "changed")?;
    assert_eq!(entries_in(next_frame(&open_to_caller).await?)?, 1);
    assert!(held.is_empty());

    share(&source, &ungranted, &caller)?;
    assert_eq!(
        entries_in(next_frame(&held).await?)?,
        10,
        "the grant sent the whole album, the change made before it included"
    );

    run(
        &source,
        RemoveGrant {
            start: album_ref(&ungranted),
            grantee: principal(&caller),
        },
    )?;
    assert_eq!(
        entries_in(next_frame(&held).await?)?,
        1,
        "the caller is sent the removal of its grant"
    );
    recaption(&source, [&ungranted, &granted], "changed again")?;
    assert_eq!(entries_in(next_frame(&open_to_caller).await?)?, 1);
    assert!(
        held.is_empty() && !held.is_disconnected(),
        "a grant taken back stops the stream sending and leaves it open"
    );

    caller.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

/// An album of one photo on `owner`, granted to each of `grantees`. Every
/// node, `bystanders` included, links every other and watches the album.
async fn shared_album(
    owner: &NodeRuntime,
    grantees: &[(&NodeRuntime, PermissionRole)],
    bystanders: &[&NodeRuntime],
) -> Result<(AlbumId, PhotoId), Box<dyn std::error::Error>> {
    let (album, photo) = (AlbumId::from("shared"), PhotoId::from("shared-photo"));
    run(
        owner,
        CreateAlbum {
            album: album.clone(),
        },
    )?;
    run(
        owner,
        AddPhoto {
            album: album.clone(),
            photo: photo.clone(),
            bytes: vec![9; 32],
        },
    )?;
    for (grantee, share) in grantees {
        grant(owner, &album, principal(grantee), *share)?;
    }
    let nodes = std::iter::once(owner)
        .chain(grantees.iter().map(|(grantee, _)| *grantee))
        .chain(bystanders.iter().copied())
        .collect::<Vec<_>>();
    for node in &nodes {
        for other in &nodes {
            if node.address().id != other.address().id {
                link(node, other)?;
            }
        }
        watch(node, &album)?;
    }
    for (grantee, _) in grantees {
        eventually("each grantee holds the photo", || {
            caption(grantee, &photo).is_some()
        })
        .await?;
    }
    Ok((album, photo))
}

fn set_caption(node: &NodeRuntime, photo: &PhotoId, caption: &str) -> TestResult {
    run(
        node,
        SetCaption {
            photo: photo.clone(),
            caption: caption.to_owned(),
        },
    )?;
    Ok(())
}

/// Waits long enough for a change to have arrived, had anything carried it.
async fn settled() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

/// Returns the first frames `caller` gets from `source` for an album and for
/// an album that does not exist.
async fn asked_and_missing(
    caller: &NodeRuntime,
    source: &NodeRuntime,
    album: &AlbumId,
) -> Result<(NodeFrame, NodeFrame), String> {
    let follow = |album: &AlbumId| follow_raw(caller, source, Walk::from::<Album>(album), None);
    Ok((
        next_frame(&follow(album)).await?,
        next_frame(&follow(&AlbumId::from("no-such"))).await?,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_granted_once_and_watched_once_flows_both_ways() -> TestResult {
    let (owner_dir, friend_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    let (album, photo) = shared_album(&owner, &[(&friend, PermissionRole::Full)], &[]).await?;
    assert_eq!(
        (
            granted(&friend, &album, &friend),
            granted(&friend, &album, &owner)
        ),
        (
            Some(Standing::Given(PermissionRole::Full)),
            Some(Standing::Given(PermissionRole::Full))
        ),
        "the grants came with the album, the owner's own included"
    );

    set_caption(&friend, &photo, "from the friend")?;
    let added = PhotoId::from("added-by-the-friend");
    run(
        &friend,
        AddPhoto {
            album: album.clone(),
            photo: added.clone(),
            bytes: vec![4; 16],
        },
    )?;
    eventually("the friend's changes reach the owner", || {
        caption(&owner, &photo).as_deref() == Some("from the friend")
            && caption(&owner, &added).is_some()
    })
    .await?;

    set_caption(&owner, &added, "from the owner")?;
    eventually(
        "the owner's change to the friend's photo reaches the friend",
        || caption(&friend, &added).as_deref() == Some("from the owner"),
    )
    .await?;

    friend.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_no_grant_names_gets_nothing_from_any_holder() -> TestResult {
    let (owner_dir, friend_dir, stranger_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    let stranger = open(stranger_dir.path()).await?;
    let (album, photo) =
        shared_album(&owner, &[(&friend, PermissionRole::Full)], &[&stranger]).await?;

    for holder in [&owner, &friend] {
        let (asked, missing) = asked_and_missing(&stranger, holder, &album).await?;
        assert_eq!(
            serde_json::to_vec(&asked)?,
            serde_json::to_vec(&missing)?,
            "a holder answers a node no grant names exactly as for an album that does not exist"
        );
    }
    set_caption(&friend, &photo, "changed by the friend")?;
    eventually("the change reaches the owner", || {
        caption(&owner, &photo).as_deref() == Some("changed by the friend")
    })
    .await?;
    settled().await;
    assert_eq!(
        (copied_entries(&stranger)?, has_album(&stranger, &album)),
        (0, false),
        "linking both holders and watching brought nothing"
    );

    stranger.shutdown().await?;
    friend.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_may_only_watch_serves_nobody() -> TestResult {
    let (owner_dir, viewer_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let owner = open(owner_dir.path()).await?;
    let viewer = open(viewer_dir.path()).await?;
    let (album, photo) = shared_album(&owner, &[(&viewer, PermissionRole::Viewer)], &[]).await?;

    set_caption(&viewer, &photo, "changed on the viewer")?;
    let (asked, missing) = asked_and_missing(&owner, &viewer, &album).await?;
    assert_eq!(
        serde_json::to_vec(&asked)?,
        serde_json::to_vec(&missing)?,
        "a node that may only watch answers even the owner as if it held nothing"
    );
    settled().await;
    assert_eq!(
        caption(&owner, &photo).as_deref(),
        Some(""),
        "what the viewer changed in its copy stayed on the viewer"
    );

    grant(&owner, &album, principal(&viewer), PermissionRole::Full)?;
    eventually(
        "once it may change, what it changed reaches the owner",
        || caption(&owner, &photo).as_deref() == Some("changed on the viewer"),
    )
    .await?;

    viewer.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_taken_back_reaches_every_holder_and_silences_the_removed_node() -> TestResult {
    let (owner_dir, friend_dir, removed_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    let removed = open(removed_dir.path()).await?;
    let (album, photo) = shared_album(
        &owner,
        &[
            (&friend, PermissionRole::Full),
            (&removed, PermissionRole::Full),
        ],
        &[],
    )
    .await?;
    eventually(
        "the friend holds the grant it will serve the third node by",
        || granted(&friend, &album, &removed).is_some(),
    )
    .await?;
    let walk = Walk::from::<Album>(&album);
    let at_owner = follow_raw(&removed, &owner, walk.clone(), None);
    let at_friend = follow_raw(&removed, &friend, walk.clone(), None);
    for stream in [&at_owner, &at_friend] {
        assert!(
            entries_in(next_frame(stream).await?)? > 1,
            "both holders served the album while the grant stood"
        );
    }

    run(
        &owner,
        RemoveGrant {
            start: album_ref(&album),
            grantee: principal(&removed),
        },
    )?;
    assert_eq!(
        entries_in(next_frame(&at_owner).await?)?,
        1,
        "the owner sends the removal of the grant and nothing else"
    );
    eventually("the removal reaches the friend with the album", || {
        granted(&friend, &album, &removed) == Some(Standing::TakenBack)
    })
    .await?;
    assert_eq!(
        entries_in(next_frame(&at_friend).await?)?,
        1,
        "a holder that heard of the removal sends it on and nothing else"
    );

    set_caption(&owner, &photo, "after the removal")?;
    eventually("holders still named keep receiving", || {
        caption(&friend, &photo).as_deref() == Some("after the removal")
    })
    .await?;
    eventually("the removed node hears that its grant is gone", || {
        granted(&removed, &album, &removed) == Some(Standing::TakenBack)
    })
    .await?;
    settled().await;
    assert!(
        at_owner.is_empty() && at_friend.is_empty(),
        "neither holder sent the removed node anything newer"
    );
    assert_eq!(
        (has_album(&removed, &album), caption(&removed, &photo)),
        (true, Some(String::new())),
        "the removed node keeps the copy it had, as it was"
    );

    set_caption(&removed, &photo, "written after losing access")?;
    for holder in [&owner, &friend] {
        let (asked, missing) = asked_and_missing(holder, &removed, &album).await?;
        assert_eq!(
            serde_json::to_vec(&asked)?,
            serde_json::to_vec(&missing)?,
            "a node whose own grant is gone serves the album to nobody"
        );
    }
    settled().await;
    assert_eq!(
        (caption(&owner, &photo), caption(&friend, &photo)),
        (
            Some("after the removal".to_owned()),
            Some("after the removal".to_owned())
        ),
        "what the removed node wrote afterwards stayed on it"
    );

    removed.shutdown().await?;
    friend.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_grant_copied_after_a_follower_began_sends_the_whole_walk() -> TestResult {
    let (owner_dir, friend_dir, late_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    let late = open(late_dir.path()).await?;
    let (album, photo) = shared_album(&owner, &[(&friend, PermissionRole::Full)], &[]).await?;
    let walk = Walk::from::<Album>(&album);

    let at_friend = follow_raw(&late, &friend, walk.clone(), None);
    assert_eq!(
        entries_in(next_frame(&at_friend).await?)?,
        0,
        "the friend holds no grant for the late node yet"
    );
    // The stream's cursor on the friend moves past this while nothing is sent.
    set_caption(&owner, &photo, "before the grant")?;
    eventually("the change reaches the friend", || {
        caption(&friend, &photo).as_deref() == Some("before the grant")
    })
    .await?;
    settled().await;
    assert!(at_friend.is_empty());

    grant(&owner, &album, principal(&late), PermissionRole::Viewer)?;
    let sent = entries_in(next_frame(&at_friend).await?)?;
    let whole = friend
        .node()
        .export_walk(&walk, None)?
        .groups
        .iter()
        .map(Vec::len)
        .sum::<usize>();
    assert_eq!(
        (sent, sent > 9),
        (whole, true),
        "the grant arrived at the friend by copy and the friend sent everything it holds of the walk"
    );

    late.shutdown().await?;
    friend.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copied_grants_decide_the_same_after_a_restart() -> TestResult {
    let (owner_dir, friend_dir, stranger_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    let stranger = open(stranger_dir.path()).await?;
    let (album, photo) =
        shared_album(&owner, &[(&friend, PermissionRole::Full)], &[&stranger]).await?;
    friend.shutdown().await?;
    owner.shutdown().await?;

    let owner = open(owner_dir.path()).await?;
    let friend = open(friend_dir.path()).await?;
    // A loopback node comes back at another address.
    link(&owner, &friend)?;
    link(&friend, &owner)?;
    assert_eq!(
        granted(&friend, &album, &owner),
        Some(Standing::Given(PermissionRole::Full)),
        "the friend still holds the grant that names the owner"
    );
    set_caption(&friend, &photo, "after the restart")?;
    eventually("the friend's change reaches the owner again", || {
        caption(&owner, &photo).as_deref() == Some("after the restart")
    })
    .await?;
    let (asked, missing) = asked_and_missing(&stranger, &friend, &album).await?;
    assert_eq!(serde_json::to_vec(&asked)?, serde_json::to_vec(&missing)?);
    settled().await;
    assert_eq!(copied_entries(&stranger)?, 0);

    stranger.shutdown().await?;
    friend.shutdown().await?;
    owner.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unwatching_and_unlinking_stop_the_follower() -> TestResult {
    let (source_dir, watcher_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let source = open(source_dir.path()).await?;
    let watcher = open(watcher_dir.path()).await?;
    let album = AlbumId::from("a");
    run(
        &source,
        CreateAlbum {
            album: album.clone(),
        },
    )?;
    share(&source, &album, &watcher)?;
    link(&watcher, &source)?;
    watch(&watcher, &album)?;
    eventually("the watcher holds the album", || {
        has_album(&watcher, &album)
    })
    .await?;

    run(
        &watcher,
        Unwatch {
            walk: Walk::from::<Album>(&album),
        },
    )?;
    eventually("the follower stops", || {
        watcher
            .walk_statuses()
            .is_ok_and(|statuses| statuses.is_empty())
    })
    .await?;
    assert!(has_album(&watcher, &album), "what was copied stays");

    watch(&watcher, &album)?;
    following(&watcher).await?;
    run(
        &watcher,
        Unlink {
            peer_id: peer_id(source.address().id),
        },
    )?;
    eventually("the follower stops", || {
        watcher
            .walk_statuses()
            .is_ok_and(|statuses| statuses.is_empty())
    })
    .await?;

    watcher.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

/// Saves a checkpoint for the watcher's follower of `album` on `source`, as
/// if an earlier run had left it.
fn leave_checkpoint(
    watcher: &NodeRuntime,
    source: &NodeRuntime,
    album: &AlbumId,
    checkpoint: ReplicationCheckpoint,
) -> TestResult {
    let key = myko_iroh::walk_cursor_key(
        source.address().id,
        &Walk::from::<Album>(album),
        shown(watcher).as_ref(),
    )?;
    watcher.journal().save_checkpoint(&key, checkpoint)?;
    Ok(())
}

fn saved_cursor(
    watcher: &NodeRuntime,
    source: &NodeRuntime,
    album: &AlbumId,
) -> Result<Option<LogPosition>, Box<dyn std::error::Error>> {
    let key = myko_iroh::walk_cursor_key(
        source.address().id,
        &Walk::from::<Album>(album),
        shown(watcher).as_ref(),
    )?;
    Ok(watcher
        .journal()
        .load_checkpoint(&key)?
        .and_then(|checkpoint| checkpoint.position))
}

/// A follower whose checkpoint does not describe the journal its peer serves
/// reads the walk again from the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_checkpoint_from_another_journal_restarts_from_the_beginning() -> TestResult {
    let (source_dir, ahead_dir, foreign_dir) = (
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    );
    let source = open(source_dir.path()).await?;
    let ahead = open(ahead_dir.path()).await?;
    let foreign = open(foreign_dir.path()).await?;
    let (album, photo) = (AlbumId::from("a"), PhotoId::from("p"));
    run(
        &source,
        CreateAlbum {
            album: album.clone(),
        },
    )?;
    run(
        &source,
        AddPhoto {
            album: album.clone(),
            photo: photo.clone(),
            bytes: vec![4; 8],
        },
    )?;
    share(&source, &album, &ahead)?;
    share(&source, &album, &foreign)?;
    let end = source
        .node()
        .events_after(None)?
        .last()
        .map(|event| event.position);

    // One watcher's checkpoint is past the end of the source's journal.
    let past = LogPosition::new(u64::MAX);
    leave_checkpoint(
        &ahead,
        &source,
        &album,
        ReplicationCheckpoint::new(source.node().node_id(), Some(past)),
    )?;
    // The other's names a different history, at a position this journal has:
    // asked from there the source has nothing newer to send.
    leave_checkpoint(
        &foreign,
        &source,
        &album,
        ReplicationCheckpoint::new(NodeId::new(), end),
    )?;

    for watcher in [&ahead, &foreign] {
        link(watcher, &source)?;
        watch(watcher, &album)?;
        eventually("the whole album arrives", || {
            has_album(watcher, &album) && caption(watcher, &photo).is_some()
        })
        .await?;
        assert!(
            watcher
                .walk_statuses()?
                .iter()
                .all(|status| status.resumed_from.is_some()),
            "the follower started from the checkpoint it was left"
        );
    }
    ahead.shutdown().await?;
    assert_eq!(
        saved_cursor(&open(ahead_dir.path()).await?, &source, &album)?,
        end,
        "the checkpoint now describes the source's journal"
    );

    foreign.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}

/// Milliseconds at the 10th, 50th and 90th percentile, and the extremes.
fn spread(samples: &[Duration]) -> String {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    let at = |percent: usize| {
        let index = sorted.len().saturating_sub(1).saturating_mul(percent) / 100;
        sorted.get(index).copied().map_or(0.0, millis)
    };
    format!(
        "n={} median {:.2} ms (p10 {:.2}, p90 {:.2}, min {:.2}, max {:.2})",
        sorted.len(),
        at(50),
        at(10),
        at(90),
        at(0),
        at(100)
    )
}

/// Rows of a diff, so a batch of arrivals counts each record once.
fn rows_in<K, V>(diff: &hyphae::MapDiff<K, V>) -> usize {
    match diff {
        hyphae::MapDiff::Initial { entries } => entries.len(),
        hyphae::MapDiff::Batch { changes } => changes.iter().map(rows_in).sum(),
        hyphae::MapDiff::Insert { .. }
        | hyphae::MapDiff::Update { .. }
        | hyphae::MapDiff::Remove { .. } => 1,
    }
}

/// Waits until `count` more photo rows changed on the watcher and returns
/// when the last one did.
async fn arrivals(
    arrived: &flume::Receiver<(Instant, usize)>,
    count: usize,
) -> Result<Instant, String> {
    let mut seen = 0_usize;
    loop {
        let (at, rows) = tokio::time::timeout(Duration::from_secs(120), arrived.recv_async())
            .await
            .map_err(|_| format!("only {seen} of {count} records arrived"))?
            .map_err(|error| error.to_string())?;
        seen = seen.saturating_add(rows);
        if seen >= count {
            return Ok(at);
        }
    }
}

/// Changes one photo on the source `samples` times, one change at a time, and
/// reports how long each took to be held by the watcher.
async fn measure_changes(
    label: &str,
    source: &NodeRuntime,
    arrived: &flume::Receiver<(Instant, usize)>,
    photo: &PhotoId,
    samples: usize,
) -> TestResult {
    let (mut end_to_end, mut command, mut after_commit) = (Vec::new(), Vec::new(), Vec::new());
    for sample in 0..samples {
        let started = Instant::now();
        run(
            source,
            SetCaption {
                photo: photo.clone(),
                caption: format!("{label} {sample}"),
            },
        )?;
        let committed = Instant::now();
        let held = arrivals(arrived, 1).await?;
        end_to_end.push(held.saturating_duration_since(started));
        command.push(committed.saturating_duration_since(started));
        after_commit.push(held.saturating_duration_since(committed));
    }
    println!(
        "{label}: change held by the watcher   {}",
        spread(&end_to_end)
    );
    println!(
        "{label}:   of which the source's command {}",
        spread(&command)
    );
    println!(
        "{label}:   and after the command returned {}",
        spread(&after_commit)
    );
    Ok(())
}

fn setting(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn count(records: u32) -> Result<usize, std::num::TryFromIntError> {
    usize::try_from(records)
}

fn millis(elapsed: Duration) -> f64 {
    elapsed.as_secs_f64() * 1_000.0
}

fn per_second(records: u32, elapsed: Duration) -> f64 {
    f64::from(records) / elapsed.as_secs_f64()
}

fn journal_len(node: &NodeRuntime) -> Result<usize, myko_federation::NodeError> {
    node.node().events_after(None).map(|events| events.len())
}

/// Two linked nodes, the second watching an album of the first, and every
/// photo row that changes on the second.
struct Measured {
    source: NodeRuntime,
    watcher: NodeRuntime,
    album: AlbumId,
    photo: PhotoId,
    arrived: flume::Receiver<(Instant, usize)>,
    _watching: hyphae::SubscriptionGuard,
    _directories: (tempfile::TempDir, tempfile::TempDir),
}

impl Measured {
    async fn open() -> Result<Self, Box<dyn std::error::Error>> {
        let directories = (tempfile::tempdir()?, tempfile::tempdir()?);
        let source = open(directories.0.path()).await?;
        let watcher = open(directories.1.path()).await?;
        let (album, photo) = (AlbumId::from("a"), PhotoId::from("measured"));
        run(
            &source,
            CreateAlbum {
                album: album.clone(),
            },
        )?;
        run(
            &source,
            AddPhoto {
                album: album.clone(),
                photo: photo.clone(),
                bytes: vec![1; 64],
            },
        )?;
        share(&source, &album, &watcher)?;
        for extra in 0..setting("WALK_GRANTS", 0) {
            grant(
                &source,
                &album,
                PrincipalId::new(format!("measured:{extra}")),
                PermissionRole::Full,
            )?;
        }
        link(&watcher, &source)?;
        watch(&watcher, &album)?;
        eventually("the watcher holds the measured photo", || {
            caption(&watcher, &photo).is_some()
        })
        .await?;
        let (arrival, arrived) = flume::unbounded();
        let watching = watcher
            .node()
            .entities::<Photo>()?
            .subscribe_diffs(move |diff| {
                if !matches!(diff, hyphae::MapDiff::Initial { .. }) {
                    let _sent = arrival.send((Instant::now(), rows_in(diff)));
                }
            });
        Ok(Self {
            source,
            watcher,
            album,
            photo,
            arrived,
            _watching: watching,
            _directories: directories,
        })
    }

    /// Writes `records` new photos, one command each, and returns how long
    /// the writing took.
    fn write_singly(&self, prefix: &str, records: u32) -> Result<Duration, myko::AppError> {
        let started = Instant::now();
        for index in 0..records {
            run(
                &self.source,
                AddPhotos {
                    album: self.album.clone(),
                    prefix: format!("{prefix}-{index}"),
                    count: 1,
                },
            )?;
        }
        Ok(started.elapsed())
    }

    /// Grows the album by `groups` commands of `group_size` photos each, then
    /// the journal by `commands` changes to one of them.
    async fn grow_history(&self, groups: u32, group_size: u32, commands: u32) -> TestResult {
        let started = Instant::now();
        for group in 0..groups {
            run(
                &self.source,
                AddPhotos {
                    album: self.album.clone(),
                    prefix: format!("bulk-{group}"),
                    count: group_size,
                },
            )?;
        }
        let members = groups.saturating_mul(group_size);
        let held = arrivals(&self.arrived, count(members)?).await?;
        println!(
            "bulk: {members} photos and their edges in {groups} groups held after {:.0} ms",
            millis(held.saturating_duration_since(started))
        );
        let filler = PhotoId::from("bulk-0-0");
        for index in 0..commands {
            run(
                &self.source,
                SetCaption {
                    photo: filler.clone(),
                    caption: format!("filler {index}"),
                },
            )?;
        }
        // NOTE(ts): successive values of one photo may arrive as one row
        // change, so the last value is waited for and the arrivals dropped.
        let last = commands
            .checked_sub(1)
            .map(|index| format!("filler {index}"));
        eventually("the filler history is held", || {
            last.is_none() || caption(&self.watcher, &filler) == last
        })
        .await?;
        self.arrived.drain().for_each(drop);
        println!(
            "large history: source journal {} records, watcher {}, album of {} photos",
            journal_len(&self.source)?,
            journal_len(&self.watcher)?,
            members.saturating_add(1)
        );
        Ok(())
    }

    async fn measure_live_burst(&self, records: u32) -> TestResult {
        let started = Instant::now();
        let written = self.write_singly("burst", records)?;
        let held = arrivals(&self.arrived, count(records)?)
            .await?
            .saturating_duration_since(started);
        println!(
            "live burst: {records} small records written in {:.0} ms ({:.0}/s) and all held after {:.0} ms ({:.0}/s)",
            millis(written),
            per_second(records, written),
            millis(held),
            per_second(records, held)
        );
        Ok(())
    }

    async fn measure_catch_up(&self, records: u32) -> TestResult {
        run(
            &self.watcher,
            Unlink {
                peer_id: peer_id(self.source.address().id),
            },
        )?;
        eventually("the follower stops", || {
            self.watcher
                .walk_statuses()
                .is_ok_and(|statuses| statuses.is_empty())
        })
        .await?;
        self.write_singly("away", records)?;
        let returned = Instant::now();
        link(&self.watcher, &self.source)?;
        let caught_up = arrivals(&self.arrived, count(records)?)
            .await?
            .saturating_duration_since(returned);
        println!(
            "catch-up: {records} small records written while unlinked held {:.0} ms after linking again ({:.0}/s)",
            millis(caught_up),
            per_second(records, caught_up)
        );
        assert!(
            self.watcher
                .walk_statuses()?
                .iter()
                .all(|status| status.resumed_from.is_some()),
            "catching up started from the checkpoint"
        );
        Ok(())
    }
}

/// How long a small change takes to reach a watcher at two history sizes, and
/// how many small records a second are copied. Nothing here asserts a time.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement: run in release with --ignored --nocapture"]
async fn small_change_latency_and_burst_rate() -> TestResult {
    let samples = count(setting("WALK_SAMPLES", 200))?;
    let burst = setting("WALK_BURST", 500);
    let measured = Measured::open().await?;
    let (source, arrived, photo) = (&measured.source, &measured.arrived, &measured.photo);

    println!(
        "small history: source journal {} records, watcher {}",
        journal_len(source)?,
        journal_len(&measured.watcher)?
    );
    measure_changes("small history", source, arrived, photo, samples).await?;
    measured
        .grow_history(
            setting("WALK_BULK_GROUPS", 20),
            setting("WALK_BULK_GROUP_SIZE", 500),
            setting("WALK_HISTORY_COMMANDS", 1_000),
        )
        .await?;
    measure_changes("large history", source, arrived, photo, samples).await?;

    let (owned, nodes) = (setting("WALK_OWNED", 5_000), setting("WALK_NODES", 200));
    run(
        source,
        Populate {
            albums: owned,
            nodes,
        },
    )?;
    println!("the source's principal now owns {owned} more albums and has {nodes} more nodes");
    measure_changes(
        "many owned things and nodes",
        source,
        arrived,
        photo,
        samples,
    )
    .await?;

    let export_started = Instant::now();
    let whole = source
        .node()
        .export_walk(&Walk::from::<Album>(&measured.album), None)?;
    println!(
        "first export of the whole album: {} entries read in {:.1} ms with the source's state held",
        whole.groups.iter().map(Vec::len).sum::<usize>(),
        millis(export_started.elapsed())
    );

    measured.measure_live_burst(burst).await?;
    measured.measure_catch_up(burst).await?;

    let Measured {
        source, watcher, ..
    } = measured;
    watcher.shutdown().await?;
    source.shutdown().await?;
    Ok(())
}
