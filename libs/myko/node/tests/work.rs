// Assertions report what each node held; a test that only returned `Err` would not.
#![allow(clippy::panic_in_result_fn)]
// A mesh has three nodes, named by their place in it; a place that is not
// there is a mistake in the test.
#![allow(clippy::indexing_slicing)]

use std::{
    collections::HashMap,
    num::NonZeroUsize,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use hyphae::MapDiff;
use myko::{CommandHandler, entities::principal::PrincipalId};
use myko_federation::{
    Candidate, ChangeKind, Line, MykoCommand, MykoCommandContract, MykoItem, NodeId,
    PermissionRole, Subject, Walk, entry::EntityRef,
};
use myko_node::{
    CreatePrincipal, EntityGrant, Link, NodeRuntime, Vouch, Watch, WorkClaim, WorkError, WorkOffer,
    WorkPace, WorkTally, slip_walk,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A photo library whose thumbnails are work: entities, edges, commands, one
/// view of what is missing, and nothing that names a scope or a service.
mod library {
    use std::sync::Arc;

    use hyphae::{LeftJoinExt as _, MapEntriesExt as _, SelectExt as _};
    use myko::{
        CommandContext, CommandError, CommandHandler, WorkRow, myko_command, myko_edge, myko_item,
        myko_view, myko_view_item, myko_work,
        view::{LocalView, ViewBuildArgs, ViewBuildOutput, ViewHandler},
    };

    #[myko_item(filters = false, deletes = false)]
    pub struct Album {
        pub title: String,
    }

    #[myko_item(filters = false, deletes = false)]
    pub struct Photo {
        pub caption: String,
    }

    /// A photo's thumbnail. Its id is the photo's id, so two nodes that make
    /// one for the same photo write to the same entity.
    #[myko_item(filters = false, deletes = false)]
    pub struct Thumbnail {
        pub bytes: Vec<u8>,
    }

    #[myko_edge(Album => Photo, member)]
    pub struct InAlbum;

    #[myko_edge(Photo => Thumbnail, contains)]
    pub struct ThumbnailOf;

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

    #[myko_command]
    pub struct AddPhoto {
        pub album: AlbumId,
        pub photo: PhotoId,
    }

    impl CommandHandler for AddPhoto {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_set(&Photo {
                id: self.photo.clone(),
                caption: String::new(),
            })?;
            ctx.connect(&self.album, &self.photo, InAlbum)
        }
    }

    #[myko_command]
    pub struct RecordThumbnail {
        pub photo: PhotoId,
        pub bytes: Vec<u8>,
    }

    impl CommandHandler for RecordThumbnail {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            let thumbnail = ThumbnailId::from(self.photo.as_ref());
            ctx.emit_set(&Thumbnail {
                id: thumbnail.clone(),
                bytes: self.bytes,
            })?;
            ctx.connect(&self.photo, &thumbnail, ThumbnailOf)
        }
    }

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

    /// Every photo in an album that has no thumbnail.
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
                        |(_, photo): &(Arc<str>, Arc<str>), _| Arc::clone(photo),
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
                                album: AlbumId::from(album.as_ref()),
                                photo: PhotoId::from(photo.as_ref()),
                            }),
                        )
                    }),
            ))
        }
    }

    #[myko_work(list = ThumbnailsMissing)]
    pub struct MakeThumbnail;
}

use library::{
    AddPhoto, Album, AlbumId, CreateAlbum, MakeThumbnail, Photo, PhotoId, RecordThumbnail,
    Thumbnail, ThumbnailId, ThumbnailsMissing,
};

const RETRY: Duration = Duration::from_millis(50);
const RESOURCE: &str = "cpu";

fn run<C>(node: &NodeRuntime, command: C) -> Result<C::Output, myko::AppError>
where
    C: CommandHandler + MykoCommand + MykoCommandContract<Output = C::Result>,
{
    node.application().exec_command(command)
}

async fn eventually(what: &str, done: impl Fn() -> bool) -> Result<(), String> {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > Duration::from_secs(30) {
            return Err(format!("timed out waiting until {what}"));
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    Ok(())
}

/// A pace under which nobody but the first in line acts within a test.
fn patient() -> WorkPace {
    WorkPace {
        parallel: NonZeroUsize::MIN,
        ..WorkPace::every(Duration::from_secs(120))
    }
}

fn quick(step_in: Duration) -> WorkPace {
    WorkPace {
        parallel: NonZeroUsize::MIN,
        ..WorkPace::every(step_in)
    }
}

/// Three nodes of one principal that each link to, watch from, and serve the
/// other two, with one album made on the first. Nothing is granted.
struct Mesh {
    nodes: Vec<NodeRuntime>,
    album: AlbumId,
    _directories: Vec<tempfile::TempDir>,
}

impl Mesh {
    async fn open() -> Result<Self, Box<dyn std::error::Error>> {
        let album = AlbumId::from("a");
        let mut directories = Vec::new();
        let mut nodes = Vec::new();
        for _ in 0..3 {
            let directory = tempfile::tempdir()?;
            nodes.push(NodeRuntime::open_loopback(directory.path(), RETRY).await?);
            directories.push(directory);
        }
        run(
            &nodes[0],
            CreatePrincipal {
                principal: PrincipalId::from("the-owner"),
                name: "Owner".to_owned(),
                label: None,
            },
        )?;
        run(
            &nodes[0],
            CreateAlbum {
                album: album.clone(),
            },
        )?;
        for node in &nodes {
            for other in &nodes {
                if node.node().node_id() == other.node().node_id() {
                    continue;
                }
                run(
                    node,
                    Link {
                        reference: other.descriptor().into(),
                    },
                )?;
            }
            run(
                node,
                Watch {
                    walk: Walk::from::<Album>(&album),
                },
            )?;
        }
        for other in nodes.iter().skip(1) {
            run(
                other,
                Watch {
                    walk: slip_walk(&other.node_key()),
                },
            )?;
            run(
                &nodes[0],
                Vouch {
                    node: other.node_key(),
                    role: PermissionRole::Full,
                },
            )?;
        }
        let mesh = Self {
            nodes,
            album,
            _directories: directories,
        };
        mesh.everywhere("every node holds the album", |node| {
            matches!(node.node().entity::<Album>(&mesh.album), Ok(Some(_)))
        })
        .await?;
        for node in &mesh.nodes {
            assert!(
                node.node().entities::<EntityGrant>()?.snapshot().is_empty(),
                "nodes of one principal work together with nothing granted"
            );
        }
        Ok(mesh)
    }

    fn id(&self, index: usize) -> NodeId {
        self.nodes[index].node().node_id()
    }

    async fn everywhere(
        &self,
        what: &str,
        holds: impl Fn(&NodeRuntime) -> bool + Send + Sync,
    ) -> Result<(), String> {
        eventually(what, || self.nodes.iter().all(&holds)).await
    }

    /// Has each node offer itself at its cost and waits until every node
    /// holds every offer, so all of them compute the same line.
    async fn offer(&self, costs: [u32; 3]) -> TestResult {
        for (node, cost) in self.nodes.iter().zip(costs) {
            node.offer::<MakeThumbnail>(&self.album, RESOURCE, cost)?;
        }
        self.everywhere("every node holds every offer", |node| {
            offers(node).len() == costs.len()
        })
        .await?;
        Ok(())
    }

    fn add_photo(&self, on: usize, photo: &PhotoId) -> TestResult {
        run(
            &self.nodes[on],
            AddPhoto {
                album: self.album.clone(),
                photo: photo.clone(),
            },
        )?;
        Ok(())
    }

    async fn shutdown(self) -> TestResult {
        for node in self.nodes {
            node.shutdown().await?;
        }
        Ok(())
    }
}

fn offers(node: &NodeRuntime) -> Vec<Arc<WorkOffer>> {
    node.node()
        .entities::<WorkOffer>()
        .map(|offers| offers.items_snapshot())
        .unwrap_or_default()
}

fn thumbnail(node: &NodeRuntime, photo: &PhotoId) -> Option<Arc<Thumbnail>> {
    node.node()
        .entity::<Thumbnail>(&ThumbnailId::from(photo.as_ref()))
        .ok()
        .flatten()
}

/// The nodes that wrote the Set entries a node holds for a photo's thumbnail.
fn thumbnail_writers(
    node: &NodeRuntime,
    photo: &PhotoId,
) -> Result<Vec<NodeId>, Box<dyn std::error::Error>> {
    let subject = Subject::Entity(EntityRef::new(Thumbnail::TYPE_NAME, photo.as_ref()));
    Ok(node
        .node()
        .held_entries(&subject)?
        .into_iter()
        .filter(|held| ChangeKind::from(&held.entry.change) == ChangeKind::Set)
        .map(|held| held.entry.id.node)
        .collect())
}

fn claimer(node: &NodeRuntime, photo: &PhotoId) -> Option<NodeId> {
    node.node()
        .entities::<WorkClaim>()
        .ok()?
        .items_snapshot()
        .into_iter()
        .find(|claim| claim.item.id.as_ref() == photo.as_ref())
        .map(|claim| claim.node)
}

fn tally(node: &NodeRuntime) -> WorkTally {
    node.work_tally::<MakeThumbnail>()
        .ok()
        .flatten()
        .unwrap_or_default()
}

fn make(photo: &Photo) -> RecordThumbnail {
    RecordThumbnail {
        photo: photo.id.clone(),
        bytes: photo.id.as_ref().as_bytes().to_vec(),
    }
}

/// The node every holder's line puts first for a photo, from the offers
/// `node` holds.
fn first_in_line(node: &NodeRuntime, photo: &PhotoId) -> Option<NodeId> {
    Line::for_item(
        photo.as_ref(),
        offers(node).iter().map(|offer| Candidate {
            node: offer.node,
            resource: Arc::clone(&offer.resource),
            cost: offer.cost,
        }),
    )
    .candidates()
    .first()
    .map(|candidate| candidate.node)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cheapest_candidate_claims_and_one_result_is_saved() -> TestResult {
    let mesh = Mesh::open().await?;
    mesh.offer([5, 1, 9]).await?;
    for node in &mesh.nodes {
        node.perform_at::<MakeThumbnail, _>(quick(Duration::from_millis(400)), |photo, _| {
            Ok(make(&photo))
        })?;
    }
    let photos = (0..4)
        .map(|index| PhotoId::from(format!("p{index}")))
        .collect::<Vec<_>>();
    for (index, photo) in photos.iter().enumerate() {
        mesh.add_photo(index % 3, photo)?;
    }
    mesh.everywhere("every node holds every thumbnail", |node| {
        photos.iter().all(|photo| thumbnail(node, photo).is_some())
    })
    .await?;
    // Long enough for the second and third in line to have stepped in, had
    // their rows not left with the result.
    tokio::time::sleep(Duration::from_millis(1_000)).await;

    let cheapest = mesh.id(1);
    for node in &mesh.nodes {
        for photo in &photos {
            assert_eq!(
                thumbnail_writers(node, photo)?,
                [cheapest],
                "{} holds one Set entry for {photo}'s thumbnail, written by the cheapest",
                node.node().node_id()
            );
            assert_eq!(claimer(node, photo), Some(cheapest));
        }
    }
    assert_eq!(
        mesh.nodes.iter().map(tally).collect::<Vec<_>>(),
        [
            WorkTally::default(),
            WorkTally {
                saved: 4,
                ..WorkTally::default()
            },
            WorkTally::default()
        ],
        "the other two candidates never started"
    );
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn another_holder_steps_in_when_the_claimer_is_gone() -> TestResult {
    let mut mesh = Mesh::open().await?;
    mesh.offer([1, 2, 3]).await?;
    let pace = quick(Duration::from_millis(400));
    // The claimer starts the work and never finishes it.
    let (release, held) = mpsc::channel::<()>();
    let held = Mutex::new(held);
    mesh.nodes[0].perform_at::<MakeThumbnail, RecordThumbnail>(pace, move |_, _| {
        let _released = held.lock().map(|held| held.recv());
        Err(WorkError::new("the claimer went away"))
    })?;
    for node in &mesh.nodes[1..] {
        node.perform_at::<MakeThumbnail, _>(pace, |photo, _| Ok(make(&photo)))?;
    }

    let photo = PhotoId::from("p");
    mesh.add_photo(1, &photo)?;
    let (claimed_by, next) = (mesh.id(0), mesh.id(1));
    mesh.everywhere("every node saw the first in line claim the photo", |node| {
        claimer(node, &photo) == Some(claimed_by)
    })
    .await?;
    assert!(
        mesh.nodes
            .iter()
            .all(|node| thumbnail(node, &photo).is_none()),
        "nobody made the thumbnail while the claim stood"
    );

    mesh.nodes.remove(0).shutdown().await?;
    drop(release);

    mesh.everywhere("the two nodes left hold the thumbnail", |node| {
        thumbnail(node, &photo).is_some()
    })
    .await?;
    tokio::time::sleep(pace.step_in * 2).await;
    for node in &mesh.nodes {
        assert_eq!(
            thumbnail_writers(node, &photo)?,
            [next],
            "the next in line made the one thumbnail"
        );
        assert_eq!(
            claimer(node, &photo),
            Some(next),
            "its claim replaced the one that ran out"
        );
    }
    assert_eq!(
        (tally(&mesh.nodes[0]).saved, tally(&mesh.nodes[1])),
        (1, WorkTally::default()),
        "the third in line never started"
    );
    mesh.shutdown().await
}

/// An offer outlives the node that made it: a phone that went offline still
/// stands first in line. Nobody claims, so the next candidate takes the item
/// after one `step_in`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_next_in_line_steps_in_when_the_first_never_claims() -> TestResult {
    let mesh = Mesh::open().await?;
    mesh.offer([1, 2, 3]).await?;
    let pace = quick(Duration::from_millis(400));
    for node in &mesh.nodes[1..] {
        node.perform_at::<MakeThumbnail, _>(pace, |photo, _| Ok(make(&photo)))?;
    }

    let photo = PhotoId::from("p");
    let added = Instant::now();
    mesh.add_photo(2, &photo)?;
    mesh.everywhere("every node holds the thumbnail", |node| {
        thumbnail(node, &photo).is_some()
    })
    .await?;
    assert!(
        added.elapsed() >= pace.step_in,
        "the first in line was given its turn before anyone stepped in"
    );
    tokio::time::sleep(pace.step_in * 2).await;
    for node in &mesh.nodes {
        assert_eq!(
            thumbnail_writers(node, &photo)?,
            [mesh.id(1)],
            "the second in line made the one thumbnail"
        );
    }
    assert_eq!(tally(&mesh.nodes[2]), WorkTally::default());
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn equal_costs_break_the_tie_the_same_way_on_every_node() -> TestResult {
    let mesh = Mesh::open().await?;
    mesh.offer([3, 3, 9]).await?;
    for node in &mesh.nodes {
        node.perform_at::<MakeThumbnail, _>(quick(Duration::from_millis(400)), |photo, _| {
            Ok(make(&photo))
        })?;
    }
    let photos = (0..12)
        .map(|index| PhotoId::from(format!("tied-{index}")))
        .collect::<Vec<_>>();
    for photo in &photos {
        mesh.add_photo(2, photo)?;
    }
    mesh.everywhere("every node holds every thumbnail", |node| {
        photos.iter().all(|photo| thumbnail(node, photo).is_some())
    })
    .await?;
    tokio::time::sleep(Duration::from_millis(1_000)).await;

    let tied = [mesh.id(0), mesh.id(1)];
    for photo in &photos {
        let first = first_in_line(&mesh.nodes[0], photo);
        assert!(
            first.is_some_and(|first| tied.contains(&first)),
            "one of the two equal candidates is first for {photo}"
        );
        for node in &mesh.nodes {
            assert_eq!(
                first_in_line(node, photo),
                first,
                "every node puts the same candidate first for {photo}"
            );
            assert_eq!(
                thumbnail_writers(node, photo)?,
                first.into_iter().collect::<Vec<_>>(),
                "and that candidate alone made {photo}'s thumbnail"
            );
        }
    }
    mesh.shutdown().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_result_that_arrives_while_a_node_is_working_makes_it_drop_its_own() -> TestResult {
    let mesh = Mesh::open().await?;
    mesh.offer([5, 1, 9]).await?;
    // The worker says when it started and waits to be let finish.
    let (started, working) = mpsc::channel::<()>();
    let (finish, finishing) = mpsc::channel::<()>();
    let finishing = Mutex::new(finishing);
    mesh.nodes[1].perform_at::<MakeThumbnail, _>(patient(), move |photo, _| {
        let _told = started.send(());
        let _let_go = finishing.lock().map(|finishing| finishing.recv());
        Ok(make(&photo))
    })?;

    let photo = PhotoId::from("p");
    mesh.add_photo(0, &photo)?;
    let worker = &mesh.nodes[1];
    tokio::task::spawn_blocking(move || working.recv_timeout(Duration::from_secs(30))).await??;
    assert_eq!(claimer(worker, &photo), Some(mesh.id(1)));

    // The same result, made somewhere else while the worker is still busy.
    run(
        &mesh.nodes[0],
        RecordThumbnail {
            photo: photo.clone(),
            bytes: b"made elsewhere".to_vec(),
        },
    )?;
    let list = worker.application().watch_view(&ThumbnailsMissing {})?;
    eventually(
        "the result reached the worker and took the photo off its list",
        || thumbnail(worker, &photo).is_some() && list.snapshot().is_empty(),
    )
    .await?;
    finish.send(())?;
    eventually("the worker finished", || {
        tally(worker) != WorkTally::default()
    })
    .await?;

    assert_eq!(
        tally(worker),
        WorkTally {
            dropped: 1,
            ..WorkTally::default()
        },
        "the worker threw its result away unsaved"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    for node in &mesh.nodes {
        assert_eq!(
            thumbnail_writers(node, &photo)?,
            [mesh.id(0)],
            "the thumbnail has the one entry, from the node that saved first"
        );
        assert_eq!(
            thumbnail(node, &photo).map(|thumbnail| thumbnail.bytes.clone()),
            Some(b"made elsewhere".to_vec())
        );
    }
    mesh.shutdown().await
}

/// Two nodes save a result for the same item before either hears of the
/// other. This is what is left when a result arrives after a worker checked
/// its list: two entries, and one thumbnail everywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_results_saved_at_once_converge_to_one_thumbnail() -> TestResult {
    let mesh = Mesh::open().await?;
    let photo = PhotoId::from("p");
    mesh.add_photo(0, &photo)?;
    mesh.everywhere("every node holds the photo", |node| {
        matches!(node.node().entity::<Photo>(&photo), Ok(Some(_)))
    })
    .await?;
    std::thread::scope(|scope| {
        let saves = [0, 2].map(|index| {
            let (node, photo) = (&mesh.nodes[index], photo.clone());
            scope.spawn(move || {
                run(
                    node,
                    RecordThumbnail {
                        photo,
                        bytes: vec![u8::try_from(index).unwrap_or(u8::MAX)],
                    },
                )
                .map_err(|error| error.to_string())
            })
        });
        saves
            .into_iter()
            .try_for_each(|save| save.join().map_err(|_| "a save panicked".to_owned())?)
    })?;

    mesh.everywhere("every node holds both entries", |node| {
        thumbnail_writers(node, &photo).is_ok_and(|writers| writers.len() == 2)
    })
    .await?;
    let held = mesh
        .nodes
        .iter()
        .map(|node| thumbnail(node, &photo).map(|thumbnail| thumbnail.bytes.clone()))
        .collect::<Vec<_>>();
    assert!(held[0].is_some(), "the thumbnail exists");
    assert!(
        held.iter().all(|bytes| bytes == &held[0]),
        "every node settled on the same thumbnail: {held:?}"
    );
    mesh.shutdown().await
}

/// When each node first held each thumbnail and each claim, by its own clock.
#[derive(Clone, Default)]
struct Sightings(Arc<Mutex<FirstSeen>>);

type FirstSeen = HashMap<(NodeId, Arc<str>), Instant>;

/// Calls `visit` with every row a change added or replaced.
fn each_new<T>(diff: &MapDiff<Arc<str>, Arc<T>>, visit: &impl Fn(&T)) {
    match diff {
        MapDiff::Initial { entries } => entries.iter().for_each(|(_, row)| visit(row)),
        MapDiff::Insert { value, .. } => visit(value),
        MapDiff::Update { new_value, .. } => visit(new_value),
        MapDiff::Batch { changes } => changes.iter().for_each(|change| each_new(change, visit)),
        MapDiff::Remove { .. } => {}
    }
}

impl Sightings {
    fn record(&self, node: NodeId, id: &Arc<str>) {
        if let Ok(mut seen) = self.0.lock() {
            seen.entry((node, Arc::clone(id)))
                .or_insert_with(Instant::now);
        }
    }

    fn at(&self, node: NodeId, id: &str) -> Option<Instant> {
        self.0.lock().ok()?.get(&(node, Arc::from(id))).copied()
    }

    /// Records the moment each row of `rows` that `wanted` accepts appears on
    /// `node`. The returned guard keeps the recording going.
    fn watch<T>(
        &self,
        node: &NodeRuntime,
        wanted: impl Fn(&T) -> Option<Arc<str>> + Send + Sync + 'static,
    ) -> Result<hyphae::SubscriptionGuard, Box<dyn std::error::Error>>
    where
        T: MykoItem,
    {
        let (seen, id) = (self.clone(), node.node().node_id());
        Ok(node.node().entities::<T>()?.subscribe_diffs(move |diff| {
            each_new(diff, &|row| {
                if let Some(key) = wanted(row) {
                    seen.record(id, &key);
                }
            });
        }))
    }
}

struct Spread {
    sorted: Vec<Duration>,
}

impl Spread {
    fn of(mut samples: Vec<Duration>) -> Self {
        samples.sort();
        Self { sorted: samples }
    }

    /// The sample `percent` of the way from the smallest to the largest.
    fn at(&self, percent: usize) -> Duration {
        let last = self.sorted.len().saturating_sub(1);
        let index = last.saturating_mul(percent).saturating_add(50) / 100;
        self.sorted.get(index).copied().unwrap_or_default()
    }

    fn report(&self, what: &str, unit: Option<Duration>) {
        let in_unit = |sample: Duration| {
            unit.map_or_else(String::new, |unit| {
                format!(" ({:.2}x)", sample.as_secs_f64() / unit.as_secs_f64())
            })
        };
        println!(
            "{what}: n={} min={:?}{} median={:?}{} p90={:?}{} max={:?}{}",
            self.sorted.len(),
            self.at(0),
            in_unit(self.at(0)),
            self.at(50),
            in_unit(self.at(50)),
            self.at(90),
            in_unit(self.at(90)),
            self.at(100),
            in_unit(self.at(100)),
        );
    }
}

fn since(later: Option<Instant>, earlier: Instant) -> Result<Duration, String> {
    later
        .map(|later| later.saturating_duration_since(earlier))
        .ok_or_else(|| "a sighting was not recorded".to_owned())
}

/// Measures, with nothing failing, how long after a photo is added every node
/// holds its thumbnail.
///
/// `cargo test -p myko-node --release --test work -- --ignored --nocapture measure`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, not a check"]
async fn measure_row_to_result_everywhere() -> TestResult {
    const RUNS: usize = 200;
    let mesh = Mesh::open().await?;
    mesh.offer([5, 1, 9]).await?;
    for node in &mesh.nodes {
        node.perform_at::<MakeThumbnail, _>(patient(), |photo, _| Ok(make(&photo)))?;
    }
    let seen = Sightings::default();
    let worker = &mesh.nodes[1];
    let mut watching = vec![
        seen.watch::<Photo>(worker, |photo| {
            Some(Arc::from(format!("photo {}", photo.id)))
        })?,
        seen.watch::<WorkClaim>(worker, |claim| {
            Some(Arc::from(format!("claim {}", claim.item.id)))
        })?,
    ];
    for node in &mesh.nodes {
        watching.push(seen.watch::<Thumbnail>(node, |thumbnail| {
            Some(Arc::from(format!("thumbnail {}", thumbnail.id)))
        })?);
    }

    let mut stages = [const { Vec::new() }; 5];
    let mut photos = Vec::new();
    for run_index in 0..RUNS {
        let photo = PhotoId::from(format!("m{run_index}"));
        let thumbnail = format!("thumbnail {photo}");
        let added = Instant::now();
        // Added on a node that is not the one that does the work.
        mesh.add_photo(run_index % 2 * 2, &photo)?;
        let committed = added.elapsed();
        mesh.everywhere("every node holds the thumbnail", |node| {
            seen.at(node.node().node_id(), &thumbnail).is_some()
        })
        .await?;
        let at_worker = |what: &str| since(seen.at(worker.node().node_id(), what), added);
        let everywhere = (0..3)
            .map(|index| since(seen.at(mesh.id(index), &thumbnail), added))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .max()
            .unwrap_or_default();
        let sample = [
            committed,
            at_worker(&format!("photo {photo}"))?,
            at_worker(&format!("claim {photo}"))?,
            at_worker(&thumbnail)?,
            everywhere,
        ];
        for (stage, sample) in stages.iter_mut().zip(sample) {
            stage.push(sample);
        }
        photos.push(photo);
    }

    // The timed work happened: the cheapest node made every thumbnail, once.
    for photo in &photos {
        assert_eq!(thumbnail_writers(&mesh.nodes[2], photo)?, [mesh.id(1)]);
    }
    assert_eq!(
        tally(worker),
        WorkTally {
            saved: u64::try_from(RUNS)?,
            ..WorkTally::default()
        }
    );
    let names = [
        "photo added -> the add command returned",
        "photo added -> photo held by the cheapest node",
        "photo added -> its claim saved",
        "photo added -> result saved by the cheapest node",
        "photo added -> result held by all three nodes",
    ];
    for (name, samples) in names.into_iter().zip(stages) {
        Spread::of(samples).report(name, None);
    }
    drop(watching);
    mesh.shutdown().await
}

/// Measures how long after the claimer is killed a third node holds the
/// result the next in line made.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "a measurement, not a check"]
async fn measure_takeover_after_the_claimer_is_killed() -> TestResult {
    const RUNS: usize = 20;
    const STEP_IN: Duration = Duration::from_millis(500);
    let pace = quick(STEP_IN);
    let (mut from_kill, mut from_claim, mut relay, mut kill) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for _ in 0..RUNS {
        let mut mesh = Mesh::open().await?;
        mesh.offer([1, 2, 3]).await?;
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        mesh.nodes[0].perform_at::<MakeThumbnail, RecordThumbnail>(pace, move |_, _| {
            let _released = held.lock().map(|held| held.recv());
            Err(WorkError::new("the claimer went away"))
        })?;
        for node in &mesh.nodes[1..] {
            node.perform_at::<MakeThumbnail, _>(pace, |photo, _| Ok(make(&photo)))?;
        }
        let seen = Sightings::default();
        let claimed_by = mesh.id(0);
        let mut watching = Vec::new();
        for node in &mesh.nodes[1..] {
            watching.push(seen.watch::<Thumbnail>(node, |thumbnail| {
                Some(Arc::from(format!("thumbnail {}", thumbnail.id)))
            })?);
            watching.push(seen.watch::<WorkClaim>(node, move |claim| {
                (claim.node == claimed_by).then(|| Arc::from(format!("claim {}", claim.item.id)))
            })?);
        }

        let photo = PhotoId::from("p");
        mesh.add_photo(1, &photo)?;
        let (next, third) = (mesh.id(1), mesh.id(2));
        mesh.everywhere("the two other nodes saw the claim", |node| {
            node.node().node_id() == claimed_by
                || seen.at(node.node().node_id(), "claim p").is_some()
        })
        .await?;
        let killed = Instant::now();
        mesh.nodes.remove(0).shutdown().await?;
        kill.push(killed.elapsed());
        drop(release);
        mesh.everywhere("the third node holds the thumbnail", |node| {
            seen.at(node.node().node_id(), "thumbnail p").is_some()
        })
        .await?;

        let at_third = seen.at(third, "thumbnail p");
        from_kill.push(since(at_third, killed)?);
        from_claim.push(since(
            at_third,
            seen.at(next, "claim p").ok_or("no claim sighting")?,
        )?);
        relay.push(since(
            at_third,
            seen.at(next, "thumbnail p")
                .ok_or("no thumbnail sighting")?,
        )?);
        assert_eq!(thumbnail_writers(&mesh.nodes[1], &photo)?, [next]);
        drop(watching);
        mesh.shutdown().await?;
    }
    println!("step_in = claim_expiry = {STEP_IN:?}");
    Spread::of(from_kill).report(
        "claimer killed -> result held by the third node",
        Some(STEP_IN),
    );
    Spread::of(from_claim).report(
        "next in line saw the claim -> result held by the third node",
        Some(STEP_IN),
    );
    Spread::of(relay).report("next in line saved -> third node holds it", None);
    Spread::of(kill).report("shutting the claimer down took", None);
    Ok(())
}
