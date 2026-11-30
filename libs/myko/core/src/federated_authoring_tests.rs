use std::sync::Arc;

use myko_federation::{AllowAllAccessPolicy, NodeHandle, NodeId};

use crate::{ApplicationHost, item::Eventable, prelude::*};

mod macro_hygiene {
    use crate::myko_item;

    // This module intentionally does not import the command capability traits.
    // Generated handlers must bring their own extension methods into scope, and
    // disabling arbitrary field filters must leave opaque fields unconstrained.
    #[myko_item(filters = false, deletes = false)]
    pub struct OpaqueRecord {
        external_id: uuid::Uuid,
    }

    #[myko_item(scope_root, deletes = false)]
    pub struct Catalog {
        label: String,
    }

    #[myko_item(
        service = Catalog,
        scoped_by = crate::federated_authoring_tests::macro_hygiene::Catalog,
        deletes = false
    )]
    pub struct CatalogEntry {
        label: String,
    }

    #[test]
    fn generated_ids_keep_the_retained_constructor() {
        assert_eq!(OpaqueRecordId::new("opaque").as_ref(), "opaque");
    }

    #[test]
    fn scoped_items_preserve_the_qualified_parent_path() {
        let item = CatalogEntry {
            id: CatalogEntryId::new("entry"),
            catalog_id: CatalogId::new("catalog"),
            label: "entry".to_owned(),
        };
        assert_eq!(item.catalog_id.as_ref(), "catalog");
    }
}

#[myko_service(Project, Task)]
pub struct Planning;

#[myko_item(service = Planning, scope_root)]
pub struct Project {
    title: String,
}

#[myko_item(service = Planning, scoped_by = Project)]
pub struct Task {
    title: String,
}

#[myko_command(bool, item = Task)]
pub struct CompleteTask {
    task_id: TaskId,
}

impl CommandHandler for CompleteTask {
    fn scope(&self, _node_id: NodeId) -> ProjectId {
        ProjectId::from("project")
    }

    fn execute(self, _ctx: CommandContext) -> Result<bool, crate::command::CommandError> {
        Ok(true)
    }
}

#[myko_query(Task, item = Task)]
#[derive(PartialEq, Eq)]
pub struct TasksNamed {
    title: String,
}

impl QueryHandler for TasksNamed {
    fn test_entity(ctx: QueryTestContext<Self>) -> bool {
        ctx.item.title == ctx.query.title
    }
}

#[test]
fn retained_items_carry_service_and_scope_contracts() {
    let project_id = ProjectId::from("project");
    let task = Task {
        id: TaskId::from("task"),
        project_id: project_id.clone(),
        title: "Ship".to_owned(),
    };

    assert_eq!(Planning::SERVICE_ID, Project::SERVICE_ID);
    assert_eq!(Project::SCOPE, ItemScope::Root);
    assert!(matches!(Task::SCOPE, ItemScope::ScopedBy { .. }));
    assert_eq!(MykoItem::scope_id(&task), &project_id);
    assert_eq!(task.parent_id(), &project_id);
    assert_eq!(Task::ENTITY_NAME_STATIC, "Task");
}

#[test]
fn application_activation_filters_the_retained_inventory() {
    let application = MykoApplication::builder().service::<Planning>().build();

    let service = Some(Planning::SERVICE_ID.as_str());
    assert!(
        application
            .handlers()
            .query(service, "GetAllProjects")
            .is_some()
    );
    assert!(
        application
            .handlers()
            .query(service, "GetAllTasks")
            .is_some()
    );
    assert!(
        application
            .handlers()
            .query(service, "GetProjectsByQuery")
            .is_some()
    );
    assert!(
        application
            .handlers()
            .query(service, "TasksNamed")
            .is_some()
    );
    assert!(
        application
            .handlers()
            .report(service, "CountProjects")
            .is_some()
    );
    assert!(
        application
            .handlers()
            .report(service, "GetProjectById")
            .is_some()
    );
    assert!(
        application
            .handlers()
            .query(service, "GetAllServers")
            .is_none()
    );
    assert!(
        application
            .handlers()
            .command_ids()
            .any(|command| command == "CompleteTask")
    );
}

#[test]
fn retained_commands_carry_typed_service_and_scope_contracts() {
    fn require_typed_command<C>()
    where
        C: MykoCommandContract<Output = bool, Service = Planning, Scope = Project>,
    {
    }

    require_typed_command::<CompleteTask>();
    assert_eq!(CompleteTask::SERVICE_ID, Planning::SERVICE_ID);
    assert_eq!(CompleteTask::ITEM_TYPE, Some(Task::ITEM_TYPE));
}

#[test]
fn item_owned_macro_commands_keep_the_durable_executor() -> Result<(), String> {
    let application = MykoApplication::builder().service::<Planning>().build();
    let host = ApplicationHost::new(NodeHandle::in_memory(), application)?
        .with_access_policy(Arc::new(AllowAllAccessPolicy))
        .map_err(|error| error.to_string())?;

    let completed = host
        .exec_command(CompleteTask {
            task_id: TaskId::from("task"),
        })
        .map_err(|error| error.to_string())?;

    if !completed {
        return Err("durable command did not return its typed completion".to_owned());
    }
    Ok(())
}

/// An application written only with entities, commands and a view: nothing
/// here names a scope or a service.
// Assertions report what the application observed; an `Err` alone would not.
#[allow(clippy::panic_in_result_fn)]
pub mod without_scope_or_service {
    use std::{
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    use hyphae::{InnerJoinExt as _, MapDiff, MapEntriesExt as _};
    use myko_federation::{NodeEvent, NodeHandle, Subject, entry::EntityRef};

    use crate::{
        ApplicationHost, MykoApplication, MykoItem as _, TypeName,
        command::{CommandContext, CommandError, CommandHandler},
        myko_command, myko_item, myko_view, myko_view_item,
        view::{LocalView, ViewBuildArgs, ViewBuildOutput, ViewHandler},
    };

    #[myko_item]
    pub struct Shelf {
        label: String,
    }

    #[myko_item(type_name = "library::Book")]
    pub struct Book {
        title: String,
        shelf: ShelfId,
    }

    #[myko_view_item]
    #[derive(Eq)]
    pub struct ShelvedBook {
        pub id: Arc<str>,
        pub title: String,
        pub shelf_label: String,
    }

    /// Puts a new book on a shelf, labelling the shelf.
    #[myko_command(BookId)]
    pub struct ShelveBook {
        pub shelf: ShelfId,
        pub shelf_label: String,
        pub book: BookId,
        pub title: String,
    }

    impl CommandHandler for ShelveBook {
        fn execute(self, ctx: CommandContext) -> Result<BookId, CommandError> {
            ctx.emit_set(&Shelf {
                id: self.shelf.clone(),
                label: self.shelf_label,
            })?;
            ctx.emit_set(&Book {
                id: self.book.clone(),
                title: self.title,
                shelf: self.shelf,
            })?;
            Ok(self.book)
        }
    }

    /// Retitles a book and returns the title it had.
    #[myko_command(String)]
    pub struct RetitleBook {
        pub book: BookId,
        pub title: String,
    }

    impl CommandHandler for RetitleBook {
        fn execute(self, ctx: CommandContext) -> Result<String, CommandError> {
            let book = ctx
                .get::<Book>(&self.book)?
                .ok_or_else(|| CommandError::reject("no such book"))?;
            ctx.emit_set(&Book {
                title: self.title,
                ..Book::clone(&book)
            })?;
            let saved = ctx
                .get::<Book>(&self.book)?
                .ok_or_else(|| CommandError::reject("the save is not readable"))?;
            if saved.title == book.title {
                return Err(CommandError::reject("the title did not change"));
            }
            Ok(book.title.clone())
        }
    }

    /// Every book with the label of the shelf it is on.
    #[myko_view(ShelvedBook)]
    #[derive(PartialEq, Eq)]
    pub struct ShelvedBooks {}

    impl ViewHandler for ShelvedBooks {
        fn build_cell(
            ctx: ViewBuildArgs<Self>,
        ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
            Ok(LocalView::new(
                ctx.entities::<Book>()?
                    .inner_join_by(
                        ctx.entities::<Shelf>()?,
                        |_, book: &Arc<Book>| Arc::<str>::from(book.shelf.as_ref()),
                        |shelf_id: &Arc<str>, _| Arc::clone(shelf_id),
                    )
                    .map_entries(|(book_id, _), (book, shelf)| {
                        (
                            Arc::clone(book_id),
                            Arc::new(ShelvedBook {
                                id: Arc::clone(book_id),
                                title: book.title.clone(),
                                shelf_label: shelf.label.clone(),
                            }),
                        )
                    }),
            ))
        }
    }

    fn flatten(diff: &MapDiff<Arc<str>, Arc<ShelvedBook>>, into: &mut Vec<String>) {
        match diff {
            MapDiff::Initial { entries } => into.push(format!("initial {}", entries.len())),
            MapDiff::Insert { key, .. } => into.push(format!("insert {key}")),
            MapDiff::Remove { key, .. } => into.push(format!("remove {key}")),
            MapDiff::Update { key, new_value, .. } => {
                into.push(format!("update {key} to {}", new_value.title));
            }
            MapDiff::Batch { changes } => changes.iter().for_each(|change| flatten(change, into)),
        }
    }

    pub(super) fn eventually(what: &str, done: impl Fn() -> bool) -> Result<(), String> {
        let started = Instant::now();
        while !done() {
            if started.elapsed() > Duration::from_secs(10) {
                return Err(format!("timed out waiting until {what}"));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    fn shelve(host: &ApplicationHost, book: &str, title: &str) -> Result<BookId, String> {
        host.exec_command(ShelveBook {
            shelf: ShelfId::from("fiction"),
            shelf_label: "Fiction".to_owned(),
            book: BookId::from(book),
            title: title.to_owned(),
        })
        .map_err(|error| error.to_string())
    }

    #[test]
    fn type_names_come_from_the_crate_unless_pinned() {
        assert_eq!(
            Shelf::TYPE_NAME,
            TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::Shelf"))
        );
        assert_eq!(Book::TYPE_NAME, TypeName::new("library::Book"));
    }

    #[test]
    fn command_and_joined_view_declare_no_scope_or_service() -> Result<(), String> {
        let host = ApplicationHost::new(NodeHandle::in_memory(), MykoApplication::linked())?;
        shelve(&host, "dune", "Dune")?;
        shelve(&host, "emma", "Emma")?;

        let (shelf, book) = host
            .node()
            .read_entities(|store| {
                let current = |subject| store.current(&subject).map(|entry| entry.height);
                (
                    current(Subject::Entity(EntityRef::new(Shelf::TYPE_NAME, "fiction"))),
                    current(Subject::Entity(EntityRef::new(Book::TYPE_NAME, "dune"))),
                )
            })
            .map_err(|error| error.to_string())?;
        assert_eq!(
            (shelf, book),
            (Some(2), Some(1)),
            "each command wrote one entry per entity: the shelf twice, the book once"
        );
        let batches = host
            .node()
            .events_after(None)
            .map_err(|error| error.to_string())?
            .into_iter()
            .filter_map(|envelope| match envelope.event {
                NodeEvent::CommandCommitted { batch, .. } => {
                    Some((batch.entries.len(), batch.changes.len()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            batches,
            [(2, 0), (2, 0)],
            "both entity types were written as entries and nothing as a scoped mutation"
        );

        let rows = host.watch_view(&ShelvedBooks {})?;
        eventually("the view shows both books", || rows.snapshot().len() == 2)?;
        let emma_before = rows
            .get_value(&Arc::from("emma"))
            .ok_or("no row for emma")?;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let _watching = rows.subscribe_diffs(move |diff| {
            if let Ok(mut recorded) = recorded.lock() {
                flatten(diff, &mut recorded);
            }
        });

        let previous = host
            .exec_command(RetitleBook {
                book: BookId::from("dune"),
                title: "Dune Messiah".to_owned(),
            })
            .map_err(|error| error.to_string())?;
        assert_eq!(previous, "Dune", "the handler read the book by id");

        eventually("the view shows the new title", || {
            rows.get_value(&Arc::from("dune"))
                .is_some_and(|row| row.title == "Dune Messiah")
        })?;
        assert_eq!(
            *seen.lock().map_err(|error| error.to_string())?,
            ["initial 2", "update dune to Dune Messiah"],
            "one book changed, so one row changed"
        );
        let emma_after = rows
            .get_value(&Arc::from("emma"))
            .ok_or("emma lost its row")?;
        assert!(
            Arc::ptr_eq(&emma_before, &emma_after),
            "the row of the book that did not change was not rebuilt"
        );
        assert_eq!(emma_after.shelf_label, "Fiction");
        Ok(())
    }
}

/// Entities related by typed edges: the application declares each edge type,
/// its two ends and a preset, and never an edge id or an endpoint field.
// Assertions report what the application observed; an `Err` alone would not.
#[allow(clippy::panic_in_result_fn)]
pub mod edges {
    use std::sync::{Arc, Mutex};

    use hyphae::{InnerJoinExt as _, MapDiff, MapEntriesExt as _};
    use myko_federation::NodeHandle;

    use super::without_scope_or_service::eventually;
    use crate::{
        ApplicationHost, EdgePreset, EdgeRow, MykoApplication, MykoEdge as _, TypeName,
        command::{CommandContext, CommandError, CommandHandler},
        myko_command, myko_edge, myko_item, myko_view, myko_view_item,
        view::{LocalView, ViewBuildArgs, ViewBuildOutput, ViewHandler},
    };

    #[myko_item]
    pub struct Gallery {
        title: String,
    }

    #[myko_item]
    pub struct Picture {
        caption: String,
    }

    #[myko_item]
    pub struct Preview {
        width: u32,
    }

    /// A picture hangs in any number of galleries.
    #[myko_edge(Gallery => Picture, member)]
    pub struct InGallery;

    /// A preview belongs to one picture, at one scale.
    #[myko_edge(Picture => Preview, contains)]
    pub struct PreviewOf {
        pub scale: u32,
    }

    /// A gallery's own preview.
    #[myko_edge(Gallery => Preview, contains, type_name = "exhibit::Poster")]
    pub struct Poster;

    #[myko_view_item]
    #[derive(Eq)]
    pub struct HungPicture {
        pub id: Arc<str>,
        pub gallery_title: String,
        pub caption: String,
    }

    /// Hangs a picture in a gallery and returns whether the command can read
    /// the edge it just connected.
    #[myko_command(bool)]
    pub struct Hang {
        pub gallery: GalleryId,
        pub picture: PictureId,
    }

    impl CommandHandler for Hang {
        fn execute(self, ctx: CommandContext) -> Result<bool, CommandError> {
            ctx.emit_set(&Gallery {
                id: self.gallery.clone(),
                title: format!("Gallery {}", self.gallery),
            })?;
            ctx.emit_set(&Picture {
                id: self.picture.clone(),
                caption: format!("Picture {}", self.picture),
            })?;
            ctx.connect(&self.gallery, &self.picture, InGallery)?;
            Ok(ctx
                .edge::<InGallery>(&self.gallery, &self.picture)?
                .is_some())
        }
    }

    /// Takes a picture down and returns the pictures still hanging there.
    #[myko_command(Vec<PictureId>)]
    pub struct Unhang {
        pub gallery: GalleryId,
        pub picture: PictureId,
    }

    impl CommandHandler for Unhang {
        fn execute(self, ctx: CommandContext) -> Result<Vec<PictureId>, CommandError> {
            ctx.disconnect::<InGallery>(&self.gallery, &self.picture)?;
            Ok(ctx
                .edges_from::<InGallery>(&self.gallery)?
                .iter()
                .map(|edge: &Arc<EdgeRow<InGallery>>| edge.to.clone())
                .collect())
        }
    }

    /// Where a new preview goes.
    #[crate::myko_subtype]
    pub enum PreviewParent {
        Picture(PictureId),
        Gallery(GalleryId),
    }

    /// Saves a preview under one parent and returns the scale it was saved at.
    #[myko_command(Option<u32>)]
    pub struct AttachPreview {
        pub parent: PreviewParent,
        pub preview: PreviewId,
    }

    impl CommandHandler for AttachPreview {
        fn execute(self, ctx: CommandContext) -> Result<Option<u32>, CommandError> {
            ctx.emit_set(&Preview {
                id: self.preview.clone(),
                width: 64,
            })?;
            match self.parent {
                PreviewParent::Picture(picture) => {
                    ctx.connect(&picture, &self.preview, PreviewOf { scale: 2 })?;
                    Ok(ctx
                        .edge::<PreviewOf>(&picture, &self.preview)?
                        .map(|edge| edge.payload.scale))
                }
                PreviewParent::Gallery(gallery) => {
                    ctx.connect(&gallery, &self.preview, Poster)?;
                    Ok(None)
                }
            }
        }
    }

    #[myko_command]
    pub struct RemoveGallery {
        pub gallery: GalleryId,
    }

    impl CommandHandler for RemoveGallery {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_delete::<Gallery>(&self.gallery)
        }
    }

    #[myko_command]
    pub struct RemovePicture {
        pub picture: PictureId,
    }

    impl CommandHandler for RemovePicture {
        fn execute(self, ctx: CommandContext) -> Result<(), CommandError> {
            ctx.emit_delete::<Picture>(&self.picture)
        }
    }

    /// Every picture under every gallery it hangs in.
    #[myko_view(HungPicture)]
    #[derive(PartialEq, Eq)]
    pub struct HungPictures {}

    impl ViewHandler for HungPictures {
        fn build_cell(
            ctx: ViewBuildArgs<Self>,
        ) -> Result<impl ViewBuildOutput<Item = Self::Item>, String> {
            Ok(LocalView::new(
                ctx.edges::<InGallery>()?
                    .inner_join_by(
                        ctx.entities::<Picture>()?,
                        |(_, picture): &(Arc<str>, Arc<str>), _| Arc::clone(picture),
                        |picture: &Arc<str>, _| Arc::clone(picture),
                    )
                    .inner_join_by(
                        ctx.entities::<Gallery>()?,
                        |((gallery, _), _): &((Arc<str>, Arc<str>), Arc<str>), _| {
                            Arc::clone(gallery)
                        },
                        |gallery: &Arc<str>, _| Arc::clone(gallery),
                    )
                    .map_entries(|(((gallery, picture), _), _), ((_, hung), in_gallery)| {
                        let id = Arc::<str>::from(format!("{gallery}/{picture}"));
                        (
                            Arc::clone(&id),
                            Arc::new(HungPicture {
                                id,
                                gallery_title: in_gallery.title.clone(),
                                caption: hung.caption.clone(),
                            }),
                        )
                    }),
            ))
        }
    }

    fn flatten(diff: &MapDiff<Arc<str>, Arc<HungPicture>>, into: &mut Vec<String>) {
        match diff {
            MapDiff::Initial { entries } => into.push(format!("initial {}", entries.len())),
            MapDiff::Insert { key, .. } => into.push(format!("insert {key}")),
            MapDiff::Remove { key, .. } => into.push(format!("remove {key}")),
            MapDiff::Update { key, .. } => into.push(format!("update {key}")),
            MapDiff::Batch { changes } => changes.iter().for_each(|change| flatten(change, into)),
        }
    }

    pub(super) fn hang(
        host: &ApplicationHost,
        gallery: &str,
        picture: &str,
    ) -> Result<bool, String> {
        host.exec_command(Hang {
            gallery: GalleryId::from(gallery),
            picture: PictureId::from(picture),
        })
        .map_err(|error| error.to_string())
    }

    fn attach(host: &ApplicationHost, parent: PreviewParent) -> Result<Option<u32>, String> {
        host.exec_command(AttachPreview {
            parent,
            preview: PreviewId::from("small"),
        })
        .map_err(|error| error.to_string())
    }

    #[test]
    fn edge_types_declare_their_ends_and_preset() {
        assert_eq!(
            InGallery::TYPE,
            TypeName::new(concat!(env!("CARGO_CRATE_NAME"), "::InGallery"))
        );
        assert_eq!(Poster::TYPE, TypeName::new("exhibit::Poster"));
        assert_eq!(
            (InGallery::PRESET, PreviewOf::PRESET),
            (EdgePreset::Member, EdgePreset::Contains)
        );
        assert_eq!(
            EdgePreset::declared(&Poster::TYPE),
            Some(EdgePreset::Contains)
        );
    }

    #[test]
    fn view_joins_through_an_edge() -> Result<(), String> {
        let host = ApplicationHost::new(NodeHandle::in_memory(), MykoApplication::linked())?;
        for (gallery, picture) in [("east", "dawn"), ("west", "dawn"), ("east", "dusk")] {
            assert!(
                hang(&host, gallery, picture)?,
                "the command reads the edge it connected"
            );
        }

        let rows = host.watch_view(&HungPictures {})?;
        let keys = || {
            let mut keys = rows
                .snapshot()
                .into_iter()
                .map(|(key, _)| key.to_string())
                .collect::<Vec<_>>();
            keys.sort();
            keys
        };
        eventually("the view shows every hanging", || keys().len() == 3)?;
        assert_eq!(
            keys(),
            ["east/dawn", "east/dusk", "west/dawn"],
            "the picture in two galleries appears under both"
        );
        let row = |key: &str| {
            rows.get_value(&Arc::from(key))
                .ok_or_else(|| format!("no row for {key}"))
        };
        assert_eq!(row("west/dawn")?.gallery_title, "Gallery west");
        assert_eq!(row("west/dawn")?.caption, "Picture dawn");
        let untouched = ["east/dawn", "east/dusk"];
        let before = [row(untouched[0])?, row(untouched[1])?];
        let seen = Arc::new(Mutex::new(Vec::new()));
        let recorded = Arc::clone(&seen);
        let _watching = rows.subscribe_diffs(move |diff| {
            if let Ok(mut recorded) = recorded.lock() {
                flatten(diff, &mut recorded);
            }
        });

        hang(&host, "west", "dusk")?;
        eventually("the new hanging shows", || keys().len() == 4)?;
        let remaining = host
            .exec_command(Unhang {
                gallery: GalleryId::from("west"),
                picture: PictureId::from("dawn"),
            })
            .map_err(|error| error.to_string())?;
        assert_eq!(
            remaining,
            [PictureId::from("dusk")],
            "the command reads its gallery's edges without the one it just removed"
        );
        eventually("the removed hanging is gone", || keys().len() == 3)?;

        assert_eq!(
            *seen.lock().map_err(|error| error.to_string())?,
            ["initial 3", "insert west/dusk", "remove west/dawn"],
            "one edge added and one removed moved one row each"
        );
        for (key, before) in untouched.iter().zip(&before) {
            assert!(
                Arc::ptr_eq(before, &row(key)?),
                "the row {key} depends on neither edge and was not rebuilt"
            );
        }
        Ok(())
    }

    #[test]
    fn a_contained_child_has_one_parent_and_a_member_outlives_its_gallery() -> Result<(), String> {
        let host = ApplicationHost::new(NodeHandle::in_memory(), MykoApplication::linked())?;
        let (east, dawn, dusk, small) = (
            GalleryId::from("east"),
            PictureId::from("dawn"),
            PictureId::from("dusk"),
            PreviewId::from("small"),
        );
        hang(&host, "east", "dawn")?;
        hang(&host, "east", "dusk")?;
        let node = host.node();
        let read = |error: myko_federation::NodeError| error.to_string();

        assert_eq!(
            attach(&host, PreviewParent::Picture(dawn.clone()))?,
            Some(2),
            "the edge carries its payload"
        );
        assert_eq!(
            attach(&host, PreviewParent::Picture(dawn.clone()))?,
            Some(2),
            "connecting the same parent again is the same edge"
        );
        for second_parent in [
            PreviewParent::Picture(dusk.clone()),
            PreviewParent::Gallery(east.clone()),
        ] {
            let refused = attach(&host, second_parent).err().unwrap_or_default();
            assert!(
                refused.contains("a contained entity has one parent"),
                "a second parent was not refused: {refused:?}"
            );
        }
        assert!(
            node.edge::<PreviewOf>(&dusk, &small)
                .map_err(read)?
                .is_none()
        );
        assert!(node.edge::<Poster>(&east, &small).map_err(read)?.is_none());
        assert!(
            node.edge::<PreviewOf>(&dawn, &small)
                .map_err(read)?
                .is_some()
        );

        host.exec_command(RemoveGallery {
            gallery: east.clone(),
        })
        .map_err(|error| error.to_string())?;
        assert!(node.entity::<Gallery>(&east).map_err(read)?.is_none());
        assert!(
            node.edge::<InGallery>(&east, &dawn)
                .map_err(read)?
                .is_none(),
            "removing the gallery removed its edges"
        );
        assert!(
            node.entity::<Picture>(&dawn).map_err(read)?.is_some()
                && node.entity::<Picture>(&dusk).map_err(read)?.is_some(),
            "a member outlives the gallery it hung in"
        );
        assert!(node.entity::<Preview>(&small).map_err(read)?.is_some());

        host.exec_command(RemovePicture {
            picture: dawn.clone(),
        })
        .map_err(|error| error.to_string())?;
        assert!(node.entity::<Picture>(&dawn).map_err(read)?.is_none());
        assert!(
            node.entity::<Preview>(&small).map_err(read)?.is_none(),
            "removing a parent removed what it contains"
        );
        assert!(
            node.edge::<PreviewOf>(&dawn, &small)
                .map_err(read)?
                .is_none()
        );
        assert_eq!(
            attach(&host, PreviewParent::Gallery(east))?,
            None,
            "a child whose parent is gone can be contained again"
        );
        Ok(())
    }
}

/// What a command with no scope costs as the node's history grows.
// The assertion reports both measurements; an `Err` alone would not.
#[allow(clippy::panic_in_result_fn)]
mod command_cost {
    use std::time::{Duration, Instant};

    use myko_federation::NodeHandle;

    use super::without_scope_or_service::{BookId, RetitleBook, ShelfId, ShelveBook};
    use crate::{ApplicationHost, MykoApplication};

    const SAMPLE: u32 = 200;
    const SHORT_HISTORY: u32 = 200;
    const LONG_HISTORY: u32 = 5_000;

    fn retitle(host: &ApplicationHost, commands: u32) -> Result<Duration, String> {
        let started = Instant::now();
        for number in 0..commands {
            host.exec_command(RetitleBook {
                book: BookId::from("dune"),
                title: format!("Dune {number}"),
            })
            .map_err(|error| error.to_string())?;
        }
        Ok(started.elapsed())
    }

    #[test]
    fn a_command_with_no_scope_costs_the_same_after_a_long_history() -> Result<(), String> {
        let host = ApplicationHost::new(NodeHandle::in_memory(), MykoApplication::linked())?;
        host.exec_command(ShelveBook {
            shelf: ShelfId::from("fiction"),
            shelf_label: "Fiction".to_owned(),
            book: BookId::from("dune"),
            title: "Dune".to_owned(),
        })
        .map_err(|error| error.to_string())?;

        let per_command = |sample: Duration| sample.checked_div(SAMPLE).unwrap_or(sample);
        retitle(&host, SHORT_HISTORY.saturating_sub(1))?;
        let after_short = per_command(retitle(&host, SAMPLE)?);
        retitle(
            &host,
            LONG_HISTORY.saturating_sub(SHORT_HISTORY.saturating_add(SAMPLE)),
        )?;
        let after_long = per_command(retitle(&host, SAMPLE)?);
        println!(
            "per command after {SHORT_HISTORY} prior commands: {after_short:?}; \
             after {LONG_HISTORY}: {after_long:?}"
        );
        // NOTE(ts): a cost that follows history grows 25 times between these two
        // points. The bound leaves room for a noisy machine and still fails that.
        assert!(
            after_long
                < after_short
                    .saturating_mul(4)
                    .saturating_add(Duration::from_micros(200)),
            "a command got slower with history: {after_short:?} after {SHORT_HISTORY}, \
             {after_long:?} after {LONG_HISTORY}"
        );
        Ok(())
    }

    fn hang_pictures(
        host: &ApplicationHost,
        numbers: std::ops::Range<u32>,
    ) -> Result<Duration, String> {
        let started = Instant::now();
        for number in numbers {
            super::edges::hang(host, "east", &format!("picture-{number}"))?;
        }
        Ok(started.elapsed())
    }

    #[test]
    fn connecting_costs_the_same_however_many_edges_exist() -> Result<(), String> {
        let host = ApplicationHost::new(NodeHandle::in_memory(), MykoApplication::linked())?;
        let per_command = |sample: Duration| sample.checked_div(SAMPLE).unwrap_or(sample);
        let few = SHORT_HISTORY;
        let many = LONG_HISTORY.saturating_sub(SAMPLE);
        hang_pictures(&host, 0..few)?;
        let after_few = per_command(hang_pictures(&host, few..few.saturating_add(SAMPLE))?);
        hang_pictures(&host, few.saturating_add(SAMPLE)..many)?;
        let after_many = per_command(hang_pictures(&host, many..LONG_HISTORY)?);
        println!(
            "per connect with {few} edges from the gallery: {after_few:?}; \
             with {many}: {after_many:?}"
        );
        // NOTE(ts): a cost that follows the gallery's edges grows 24 times between
        // these two points. The bound leaves room for a noisy machine and still fails that.
        assert!(
            after_many
                < after_few
                    .saturating_mul(4)
                    .saturating_add(Duration::from_micros(200)),
            "connecting got slower with existing edges: {after_few:?} with {few}, \
             {after_many:?} with {many}"
        );
        Ok(())
    }
}
