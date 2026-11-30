//! Nodes of one principal reach what it owns with no grant, and a node of
//! another principal reaches only what a grant names.

// Assertions report what each node held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]

use std::{
    path::Path,
    time::{Duration, Instant},
};

use myko::{
    CommandHandler,
    entities::{
        node::Node,
        principal::{Established, Principal, PrincipalId, Slip},
    },
};
use myko_federation::{
    MadeFor, MykoCommand, MykoCommandContract, MykoItem, PermissionRole, PresentedSlip, Walk,
    entry::EntityRef,
};
use myko_node::{
    Adopt, AnswerJoinNotice, CreatePrincipal, EntityGrant, Grant, Heard, JoinAnswer, JoinNotice,
    JoinNoticeId, Link, NodeRuntime, NoticeAnswer, RemoveSlip, Standing, Vouch, Watch, description,
    presented, principal_walk, slip_walk,
};
use myko_wire::{NodeFrame, NodeRequest, NodeRequestEnvelope};

type TestResult = Result<(), Box<dyn std::error::Error>>;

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

    #[myko_edge(Album => Photo, member)]
    pub struct InAlbum;

    /// Creates an album owned by the principal the node acts for.
    #[myko_command]
    pub struct CreateAlbum {
        pub album: AlbumId,
        pub title: String,
    }

    impl CommandHandler for CreateAlbum {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.own::<Album>(&self.album)?;
            ctx.emit_set(&Album {
                id: self.album,
                title: self.title,
            })
        }
    }

    #[myko_command]
    pub struct AddPhoto {
        pub album: AlbumId,
        pub photo: PhotoId,
        pub caption: String,
    }

    impl CommandHandler for AddPhoto {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.own::<Photo>(&self.photo)?;
            ctx.emit_set(&Photo {
                id: self.photo.clone(),
                caption: self.caption,
            })?;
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

use library::{AddPhoto, Album, AlbumId, CreateAlbum, Photo, PhotoId, SetCaption};

const RETRY: Duration = Duration::from_millis(50);

async fn open(directory: &Path) -> Result<NodeRuntime, myko_node::NodeError> {
    NodeRuntime::open_loopback(directory, RETRY).await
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

/// Long enough for a change to have crossed an open stream.
async fn settled() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

fn link(a: &NodeRuntime, b: &NodeRuntime) -> TestResult {
    for (from, to) in [(a, b), (b, a)] {
        run(
            from,
            Link {
                reference: to.descriptor().into(),
            },
        )?;
    }
    Ok(())
}

/// Starts a principal on a node that acts for nobody.
fn start(node: &NodeRuntime, name: &str) -> Result<PrincipalId, myko::AppError> {
    let principal = PrincipalId::from(format!("principal-{name}"));
    run(
        node,
        CreatePrincipal {
            principal: principal.clone(),
            name: name.to_owned(),
            label: None,
        },
    )?;
    Ok(principal)
}

/// Makes `new` a node of the principal `existing` acts for: the new node
/// asks, and the existing one vouches.
async fn join(new: &NodeRuntime, existing: &NodeRuntime) -> TestResult {
    link(new, existing)?;
    run(
        new,
        Watch {
            walk: slip_walk(&new.node_key()),
        },
    )?;
    run(
        existing,
        Vouch {
            node: new.node_key(),
            role: PermissionRole::Full,
        },
    )?;
    let principal = acting_for(existing);
    eventually("the vouched node carries its slip", || {
        principal.is_some() && acting_for(new) == principal
    })
    .await?;
    Ok(())
}

fn acting_for(node: &NodeRuntime) -> Option<PrincipalId> {
    node.slip()
        .ok()
        .flatten()
        .map(|slip| slip.principal.clone())
}

fn album(node: &NodeRuntime, id: &str, title: &str) -> Result<AlbumId, myko::AppError> {
    let album = AlbumId::from(id);
    run(
        node,
        CreateAlbum {
            album: album.clone(),
            title: title.to_owned(),
        },
    )?;
    Ok(album)
}

fn photo(node: &NodeRuntime, album: &AlbumId, id: &str) -> Result<PhotoId, myko::AppError> {
    let photo = PhotoId::from(id);
    run(
        node,
        AddPhoto {
            album: album.clone(),
            photo: photo.clone(),
            caption: "first".to_owned(),
        },
    )?;
    Ok(photo)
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

fn caption(node: &NodeRuntime, photo: &PhotoId, caption: &str) -> TestResult {
    run(
        node,
        SetCaption {
            photo: photo.clone(),
            caption: caption.to_owned(),
        },
    )?;
    Ok(())
}

fn title(node: &NodeRuntime, album: &AlbumId) -> Option<String> {
    node.node()
        .entity::<Album>(album)
        .ok()
        .flatten()
        .map(|album| album.title.clone())
}

fn captioned(node: &NodeRuntime, photo: &PhotoId) -> Option<String> {
    node.node()
        .entity::<Photo>(photo)
        .ok()
        .flatten()
        .map(|photo| photo.caption.clone())
}

fn names(node: &NodeRuntime, of: &NodeRuntime) -> bool {
    matches!(node.node().entity::<Node>(&of.node_key()), Ok(Some(_)))
}

fn grants(node: &NodeRuntime) -> Vec<EntityGrant> {
    node.node()
        .entities::<EntityGrant>()
        .map(|grants| {
            grants
                .snapshot()
                .into_iter()
                .map(|(_, grant)| EntityGrant::clone(&grant))
                .collect()
        })
        .unwrap_or_default()
}

/// The first frame `caller` is sent when it asks `source` for a walk,
/// showing `slip`.
async fn first_frame(
    caller: &NodeRuntime,
    source: &NodeRuntime,
    walk: Walk,
    slip: Option<PresentedSlip>,
) -> Result<NodeFrame, String> {
    let (frames, received) = flume::unbounded();
    let replicator = caller.replicator().clone();
    let peer = source.address();
    tokio::spawn(async move {
        let request = NodeRequestEnvelope::connected(NodeRequest::FollowWalk {
            walk,
            after: None,
            slip,
            introduction: None,
        });
        let _closed = replicator.forward_request(peer, request, &frames).await;
    });
    tokio::time::timeout(Duration::from_secs(20), received.recv_async())
        .await
        .map_err(|_| "no frame arrived".to_owned())?
        .map_err(|error| error.to_string())
}

fn entries_in(frame: &NodeFrame) -> usize {
    match frame {
        NodeFrame::WalkBatch { part } => part.groups.iter().map(Vec::len).sum(),
        _ => usize::MAX,
    }
}

fn shown(node: &NodeRuntime) -> Option<PresentedSlip> {
    node.slip().ok().flatten().and_then(|slip| presented(&slip))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn nodes_of_one_principal_reach_what_it_owns_with_no_grant() -> TestResult {
    let (desk_dir, pad_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let pad = open(pad_dir.path()).await?;
    let me = start(&desk, "Ada")?;
    let trip = album(&desk, "trip", "Trip")?;
    let shot = photo(&desk, &trip, "shot")?;

    join(&pad, &desk).await?;
    let slip = pad.slip()?.ok_or("the pad carries no slip")?;
    assert_eq!(slip.principal, me);
    assert_eq!(
        slip.established,
        Established::Vouched {
            by: desk.node_key()
        }
    );

    eventually("the pad lists what its principal owns", || {
        title(&pad, &trip).is_some() && names(&pad, &desk) && names(&desk, &pad)
    })
    .await?;
    assert_eq!(
        pad.node()
            .entity::<Principal>(&me)?
            .map(|me| me.name.clone()),
        Some("Ada".to_owned())
    );
    assert_eq!(
        captioned(&pad, &shot).as_deref(),
        Some("first"),
        "the list names every top-level thing, a photo's record included"
    );

    let made_on_pad = album(&pad, "pad-made", "Made on the pad")?;
    eventually("an album made on the pad is listed on the desk", || {
        title(&desk, &made_on_pad).is_some()
    })
    .await?;

    caption(&pad, &shot, "from the pad")?;
    eventually("a change made on the pad reaches the desk", || {
        captioned(&desk, &shot).as_deref() == Some("from the pad")
    })
    .await?;
    caption(&desk, &shot, "from the desk")?;
    eventually("a change made on the desk reaches the pad", || {
        captioned(&pad, &shot).as_deref() == Some("from the desk")
    })
    .await?;

    assert!(
        grants(&desk).is_empty() && grants(&pad).is_empty(),
        "nothing was shared between the two"
    );

    pad.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_principal_reaches_only_what_a_grant_names() -> TestResult {
    let dirs = [
        tempfile::tempdir()?,
        tempfile::tempdir()?,
        tempfile::tempdir()?,
    ];
    let desk = open(dirs[0].path()).await?;
    let friend = open(dirs[1].path()).await?;
    let friends_other = open(dirs[2].path()).await?;
    let me = start(&desk, "Ada")?;
    let them = start(&friend, "Grace")?;
    join(&friends_other, &friend).await?;
    let trip = album(&desk, "trip", "Trip")?;
    let shot = photo(&desk, &trip, "shot")?;
    let private = album(&desk, "private", "Private")?;
    link(&friend, &desk)?;
    watch(&friend, &trip)?;
    watch(&friend, &private)?;

    for (held, missing) in [
        (
            Walk::from::<Album>(&trip),
            Walk::from::<Album>(&"no-such".into()),
        ),
        (principal_walk(&me), principal_walk(&"no-such".into())),
        (
            description(&desk.node_key()),
            description(&"no-such".into()),
        ),
    ] {
        // NOTE(ts): both answers end at the desk's journal end, which moves when the desk
        // rewrites its presence, so a pair read across such a write is asked again.
        let mut answers = Vec::new();
        for _ in 0..20 {
            let (seen, absent) = tokio::join!(
                first_frame(&friend, &desk, held.clone(), shown(&friend)),
                first_frame(&friend, &desk, missing.clone(), shown(&friend)),
            );
            answers = vec![seen?, absent?];
            if answers[0] == answers[1] {
                break;
            }
        }
        assert_eq!(
            serde_json::to_vec(&answers[0])?,
            serde_json::to_vec(&answers[1])?,
            "what another principal owns answers exactly like what does not exist"
        );
        assert_eq!(entries_in(&answers[0]), 0);
    }
    settled().await;
    assert!(title(&friend, &trip).is_none() && !names(&friend, &desk));

    run(
        &desk,
        Grant {
            start: EntityRef::new(Album::TYPE_NAME, trip.as_ref()),
            grantee: them.clone(),
            role: PermissionRole::Viewer,
            what: "Trip".to_owned(),
        },
    )?;
    eventually("the granted album reaches the friend", || {
        captioned(&friend, &shot).is_some()
    })
    .await?;
    eventually("the notice reaches the friend's other node", || {
        grants(&friends_other).iter().any(|grant| {
            grant.grantee == them
                && grant.standing == Standing::Given(PermissionRole::Viewer)
                && grant.notice.as_ref().is_some_and(|notice| {
                    notice.from == me && notice.from_name == "Ada" && notice.what == "Trip"
                })
        })
    })
    .await?;
    assert!(
        title(&friends_other, &trip).is_none(),
        "the notice says what was given without bringing the thing"
    );
    assert!(
        title(&friend, &private).is_none() && title(&friends_other, &private).is_none(),
        "the album no grant names stayed where it was"
    );

    for node in [friends_other, friend, desk] {
        node.shutdown().await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_with_no_slip_is_served_nothing_owned() -> TestResult {
    let (desk_dir, stranger_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let stranger = open(stranger_dir.path()).await?;
    let me = start(&desk, "Ada")?;
    let trip = album(&desk, "trip", "Trip")?;
    link(&stranger, &desk)?;
    watch(&stranger, &trip)?;
    run(
        &stranger,
        Watch {
            walk: principal_walk(&me),
        },
    )?;

    for walk in [
        Walk::from::<Album>(&trip),
        principal_walk(&me),
        description(&desk.node_key()),
    ] {
        assert_eq!(
            entries_in(&first_frame(&stranger, &desk, walk, None).await?),
            0
        );
    }
    settled().await;
    assert!(stranger.slip()?.is_none());
    assert!(
        title(&stranger, &trip).is_none() && !names(&stranger, &desk),
        "a node that acts for nobody was sent nothing a principal owns"
    );
    eventually("a linked node is told whom the desk acts for", || {
        matches!(stranger.node().entity::<Principal>(&me), Ok(Some(_)))
    })
    .await?;

    let made = album(&stranger, "made-here", "Made with no owner")?;
    assert_eq!(
        stranger.ownerless::<Album>()?,
        vec![EntityRef::new(Album::TYPE_NAME, made.as_ref())],
        "a node with no slip makes things that have no owner"
    );

    stranger.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn removing_a_slip_stops_the_node_being_served() -> TestResult {
    let (desk_dir, pad_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let pad = open(pad_dir.path()).await?;
    start(&desk, "Ada")?;
    let trip = album(&desk, "trip", "Trip")?;
    let shot = photo(&desk, &trip, "shot")?;
    join(&pad, &desk).await?;
    watch(&pad, &trip)?;
    eventually("the pad holds the photo", || {
        captioned(&pad, &shot).is_some()
    })
    .await?;

    run(
        &desk,
        RemoveSlip {
            node: pad.node_key(),
        },
    )?;
    eventually("the pad hears that its slip was removed", || {
        matches!(pad.slip(), Ok(None))
    })
    .await?;
    caption(&desk, &shot, "after the removal")?;
    let later = album(&desk, "later", "Made after the removal")?;
    settled().await;
    assert_eq!(
        captioned(&pad, &shot).as_deref(),
        Some("first"),
        "what the pad copied stays, and nothing newer arrives"
    );
    assert!(title(&pad, &later).is_none());
    let NodeFrame::WalkBatch { part } =
        first_frame(&pad, &desk, Walk::from::<Album>(&later), shown(&desk)).await?
    else {
        return Err("expected an open walk stream".into());
    };
    let own_slip = slip_walk(&pad.node_key()).start;
    assert!(
        part.groups.iter().flatten().all(|entry| matches!(
            &entry.subject,
            myko_federation::Subject::Entity(entity) if *entity == own_slip
        )),
        "a removed node is sent what happened to its own slip and nothing else, whatever it presents"
    );

    pad.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_restart_keeps_a_nodes_slip_and_its_principal() -> TestResult {
    let (desk_dir, pad_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let pad = open(pad_dir.path()).await?;
    let me = start(&desk, "Ada")?;
    join(&pad, &desk).await?;
    pad.shutdown().await?;

    let pad = open(pad_dir.path()).await?;
    assert_eq!(acting_for(&pad), Some(me.clone()));
    let after = album(&desk, "after", "Made after the restart")?;
    eventually("the restarted pad still follows its principal", || {
        title(&pad, &after).is_some()
    })
    .await?;

    desk.shutdown().await?;
    let desk = open(desk_dir.path()).await?;
    assert_eq!(acting_for(&desk), Some(me.clone()));
    assert!(desk.node().entity::<Principal>(&me)?.is_some());
    assert!(
        start(&desk, "Someone else").is_err(),
        "a node carries at most one slip"
    );

    pad.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_principal_adopts_what_a_node_made_before() -> TestResult {
    let (desk_dir, pad_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let pad = open(pad_dir.path()).await?;
    let old = album(&desk, "old", "Made before principals")?;
    assert_eq!(desk.ownerless::<Album>()?.len(), 1);
    assert!(
        run(
            &desk,
            Adopt {
                things: desk.ownerless::<Album>()?
            }
        )
        .is_err(),
        "a node that acts for nobody adopts nothing"
    );

    start(&desk, "Ada")?;
    run(
        &desk,
        Adopt {
            things: desk.ownerless::<Album>()?,
        },
    )?;
    assert!(desk.ownerless::<Album>()?.is_empty());
    join(&pad, &desk).await?;
    eventually("the adopted album is listed on the pad", || {
        title(&pad, &old).is_some()
    })
    .await?;

    pad.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_a_node_acting_for_the_owner_vouches_or_shares() -> TestResult {
    let (desk_dir, other_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let other = open(other_dir.path()).await?;
    link(&desk, &other)?;
    let vouch = || {
        run(
            &desk,
            Vouch {
                node: other.node_key(),
                role: PermissionRole::Full,
            },
        )
    };
    assert!(vouch().is_err(), "a node with no slip vouches for nobody");
    let me = start(&desk, "Ada")?;
    let theirs = start(&other, "Grace")?;
    let trip = album(&other, "trip", "Trip")?;
    let share = |grantee: &PrincipalId| {
        run(
            &desk,
            Grant {
                start: EntityRef::new(Album::TYPE_NAME, trip.as_ref()),
                grantee: grantee.clone(),
                role: PermissionRole::Viewer,
                what: String::new(),
            },
        )
    };
    assert!(share(&theirs).is_err(), "a thing is shared by its owner");
    assert!(share(&me).is_err(), "a principal is not granted its own");

    run(
        &other,
        Watch {
            walk: slip_walk(&other.node_key()),
        },
    )?;
    let others_slip = myko::entities::principal::SlipId::from(other.node_key().as_ref());
    eventually("the desk is told whom the other node acts for", || {
        matches!(desk.node().entity::<Slip>(&others_slip), Ok(Some(_)))
    })
    .await?;
    assert!(
        vouch().is_err(),
        "a node that carries a slip for another principal is not vouched for"
    );
    settled().await;
    assert_eq!(
        acting_for(&other),
        Some(theirs),
        "a node that carries a slip takes no other"
    );

    other.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

/// Whom each entry held about a photo was made for, and on which node.
fn made_for(
    node: &NodeRuntime,
    photo: &PhotoId,
) -> Result<Vec<(myko_federation::NodeId, MadeFor)>, myko_federation::NodeError> {
    Ok(node
        .node()
        .held_entries(&myko_federation::Subject::Entity(EntityRef::new(
            Photo::TYPE_NAME,
            photo.as_ref(),
        )))?
        .into_iter()
        .map(|held| (held.entry.id.node, held.entry.made_for))
        .collect())
}

fn full(principal: &PrincipalId) -> MadeFor {
    MadeFor::principal(
        myko_federation::PrincipalId::new(principal.as_ref()),
        PermissionRole::Full,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn each_change_names_the_slip_its_node_carried_when_it_committed() -> TestResult {
    let desk_dir = tempfile::tempdir()?;
    let desk = open(desk_dir.path()).await?;
    let on_desk = desk.node().node_id();
    let trip = AlbumId::from("trip");
    let shot = photo(&desk, &trip, "shot")?;
    let ada = start(&desk, "Ada")?;
    caption(&desk, &shot, "for Ada")?;
    run(
        &desk,
        RemoveSlip {
            node: desk.node_key(),
        },
    )?;
    caption(&desk, &shot, "for nobody again")?;
    assert!(
        start(&desk, "Bea").is_err(),
        "a node whose slip was removed does not take another principal yet"
    );

    let expected = vec![
        (on_desk, MadeFor::Nobody),
        (on_desk, full(&ada)),
        (on_desk, MadeFor::Nobody),
    ];
    assert_eq!(
        made_for(&desk, &shot)?,
        expected,
        "each change names the slip its node carried, and removing it leaves older changes as they were"
    );

    desk.shutdown().await?;
    let desk = open(desk_dir.path()).await?;
    assert_eq!(
        made_for(&desk, &shot)?,
        expected,
        "a restart reads whom from the journal"
    );
    desk.shutdown().await?;
    Ok(())
}

fn notice(node: &NodeRuntime, from: &NodeRuntime) -> Option<JoinNotice> {
    node.node()
        .entity::<JoinNotice>(&JoinNoticeId::from(from.node_key().as_ref()))
        .ok()
        .flatten()
        .map(|notice| JoinNotice::clone(&notice))
}

fn vouched_by(notice: Option<&JoinNotice>, principal: &PrincipalId) -> bool {
    matches!(notice.map(|notice| &notice.heard), Some(Heard::Vouched { principal: named, .. }) if named == principal)
}

fn answer(node: &NodeRuntime, from: &NodeRuntime, answer: JoinAnswer) -> TestResult {
    run(
        node,
        AnswerJoinNotice {
            node: from.node_key(),
            answer,
        },
    )?;
    Ok(())
}

fn vouch(voucher: &NodeRuntime, node: &NodeRuntime) -> TestResult {
    run(
        voucher,
        Vouch {
            node: node.node_key(),
            role: PermissionRole::Full,
        },
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_vouch_reaches_a_node_that_linked_nobody_and_waits_for_its_answer() -> TestResult {
    let (desk_dir, pad_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let mut pad = open(pad_dir.path()).await?;
    let me = start(&desk, "Ada")?;
    let trip = album(&desk, "trip", "Trip")?;
    let sketches = album(&pad, "sketches", "Made on the pad before it joined")?;
    run(
        &desk,
        Link {
            reference: pad.descriptor().into(),
        },
    )?;
    vouch(&desk, &pad)?;

    eventually("the pad hears the vouch without linking the desk", || {
        vouched_by(notice(&pad, &desk).as_ref(), &me)
    })
    .await?;
    let heard = notice(&pad, &desk).ok_or("no notice")?;
    assert_eq!(heard.principal_name.as_deref(), Some("Ada"));
    assert_eq!(heard.reference.endpoint().id, desk.address().id);
    assert_eq!(
        Some(heard.name.as_str()),
        desk.node()
            .entity::<Node>(&desk.node_key())?
            .map(|node| node.name.clone())
            .as_deref()
    );
    assert_eq!(heard.answer, NoticeAnswer::Open);
    assert_eq!(pad.slip()?, None, "a notice is not a slip");

    for (asked, missing) in [
        (
            Walk::from::<Album>(&sketches),
            Walk::from::<Album>(&"no-such".into()),
        ),
        (description(&pad.node_key()), description(&"no-such".into())),
    ] {
        let seen = first_frame(&desk, &pad, asked, shown(&desk)).await?;
        let absent = first_frame(&desk, &pad, missing, shown(&desk)).await?;
        assert_eq!(
            entries_in(&seen),
            0,
            "the voucher reads nothing of the pad's"
        );
        assert_eq!(entries_in(&absent), 0);
    }
    settled().await;
    assert!(title(&desk, &sketches).is_none() && !names(&desk, &pad));

    pad.shutdown().await?;
    pad = open(pad_dir.path()).await?;
    assert_eq!(
        notice(&pad, &desk).map(|notice| notice.answer),
        Some(NoticeAnswer::Open),
        "a restart keeps the notice, unanswered"
    );

    answer(&pad, &desk, JoinAnswer::Accept)?;
    eventually("the pad takes the slip once it answers", || {
        acting_for(&pad).as_ref() == Some(&me)
    })
    .await?;
    let made_after = album(&pad, "pad-trip", "Made on the pad")?;
    eventually("each lists the other's albums and names the other", || {
        title(&pad, &trip).is_some()
            && title(&desk, &made_after).is_some()
            && names(&desk, &pad)
            && names(&pad, &desk)
    })
    .await?;

    pad.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declined_vouch_stays_declined_until_the_node_is_vouched_for_again() -> TestResult {
    let (desk_dir, pad_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let pad = open(pad_dir.path()).await?;
    let me = start(&desk, "Ada")?;
    run(
        &desk,
        Link {
            reference: pad.descriptor().into(),
        },
    )?;
    vouch(&desk, &pad)?;
    eventually("the pad hears the vouch", || {
        vouched_by(notice(&pad, &desk).as_ref(), &me)
    })
    .await?;

    answer(&pad, &desk, JoinAnswer::Decline)?;
    settled().await;
    assert_eq!(pad.slip()?, None);
    assert_eq!(
        notice(&pad, &desk).map(|notice| notice.answer),
        Some(NoticeAnswer::Declined),
        "hearing the same vouch again leaves it declined"
    );
    assert!(
        !names(&desk, &pad),
        "the desk holds nothing the pad sends only once it joins"
    );

    run(
        &desk,
        RemoveSlip {
            node: pad.node_key(),
        },
    )?;
    vouch(&desk, &pad)?;
    eventually("a vouch written again asks again", || {
        notice(&pad, &desk).map(|notice| notice.answer) == Some(NoticeAnswer::Open)
    })
    .await?;

    pad.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_asks_to_join_is_heard_by_the_node_it_asks() -> TestResult {
    let (desk_dir, pad_dir) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let desk = open(desk_dir.path()).await?;
    let pad = open(pad_dir.path()).await?;
    let me = start(&desk, "Ada")?;
    run(
        &pad,
        Link {
            reference: desk.descriptor().into(),
        },
    )?;
    run(
        &pad,
        Watch {
            walk: slip_walk(&pad.node_key()),
        },
    )?;
    eventually("the desk hears the ask without linking the pad", || {
        notice(&desk, &pad).is_some_and(|notice| notice.heard == Heard::AsksToJoin)
    })
    .await?;

    answer(&desk, &pad, JoinAnswer::Accept)?;
    vouch(&desk, &pad)?;
    eventually("the pad takes the slip", || {
        acting_for(&pad).as_ref() == Some(&me)
    })
    .await?;

    pad.shutdown().await?;
    desk.shutdown().await?;
    Ok(())
}
