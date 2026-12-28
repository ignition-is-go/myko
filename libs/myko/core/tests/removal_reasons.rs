//! A removal that a rule asks for is made only while its reason holds.
//!
//! The rule finds a row, and only later is the row removed. The tests here write
//! in between, and the row says something else by the time of its removal.
//! These are the rows of root. `partition_openings.rs` of the node store has the
//! rows of partitions.

#![allow(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

use std::sync::Arc;

// The macros name `crate::` inside myko's own package, tests included.
pub use myko::*;
use myko::{
    hyphae::MapDiff,
    item::AnyItem,
    prelude::*,
    server::{
        HandlerRegistry, MutationReplacement, MutationRewriterRegistration, MykoServerContext,
        MykoServerRuntime, ProposedState, RelationshipManager, persister::PersisterRouter,
    },
    store::StoreRegistry,
};
use uuid::Uuid;

pub mod folder {
    use myko::prelude::*;

    #[myko_item]
    pub struct RrFolder {}
}

pub mod note {
    use myko::prelude::*;

    use super::folder::{RrFolder, RrFolderId};

    /// Goes with its folder. One of the folder `soft` goes to the folder `bin`.
    #[myko_item]
    pub struct RrNote {
        #[belongs_to(RrFolder)]
        pub folder_id: RrFolderId,
    }
}

pub mod part {
    use myko::prelude::*;

    #[myko_item]
    pub struct RrPart {}
}

pub mod case {
    use myko::prelude::*;

    use super::part::RrPartId;

    /// Is in another case, and owns parts.
    #[myko_item]
    pub struct RrCase {
        #[belongs_to(RrCase)]
        pub outer_id: RrCaseId,
        #[owns_many(RrPart)]
        pub parts: Vec<RrPartId>,
    }
}

pub mod tie {
    use myko::{graph::ConcreteEndpoint, prelude::*};

    use super::{
        folder::{RrFolder, RrFolderId},
        part::{RrPart, RrPartId},
    };

    #[myko_item]
    pub struct RrTie {
        pub folder_id: RrFolderId,
        pub part_id: RrPartId,
    }

    #[myko_edge]
    impl GraphEdge for RrTie {
        type Ends = Directed<ConcreteEndpoint<RrFolder>, ConcreteEndpoint<RrPart>>;

        fn ends(&self) -> (RrFolderId, RrPartId) {
            (self.folder_id.clone(), self.part_id.clone())
        }
    }
}

use case::RrCase;
use folder::RrFolder;
use note::RrNote;
use part::RrPart;
use tie::RrTie;

fn server() -> MykoServerContext {
    MykoServerContext::new(
        Uuid::new_v4(),
        Arc::new(StoreRegistry::new()),
        Arc::new(HandlerRegistry::new()),
        Arc::new(RelationshipManager::new()),
        Arc::new(PersisterRouter::default()),
        Arc::new(myko::search::SearchIndex::new()),
        MykoServerRuntime {
            peer_clients: Arc::new(dashmap::DashMap::new()),
            event_sink: None,
            history_replay: None,
        },
    )
}

fn folder(id: &str) -> RrFolder {
    RrFolder { id: id.into() }
}

fn note(id: &str, folder: &str) -> RrNote {
    RrNote {
        id: id.into(),
        folder_id: folder.into(),
    }
}

fn case(id: &str, outer: &str, parts: &[&str]) -> RrCase {
    RrCase {
        id: id.into(),
        outer_id: outer.into(),
        parts: parts.iter().map(|part| (*part).into()).collect(),
    }
}

fn tie(id: &str, folder: &str) -> RrTie {
    RrTie {
        id: id.into(),
        folder_id: folder.into(),
        part_id: "part".into(),
    }
}

fn shows(server: &MykoServerContext, ty: &str) -> Vec<String> {
    let rows = server.registry.get_or_create(ty).snapshot();
    let mut ids: Vec<_> = rows.into_iter().map(|(id, _)| id.to_string()).collect();
    ids.sort();
    ids
}

fn folder_of(server: &MykoServerContext, ty: &str, id: &str) -> Option<String> {
    let row = server
        .registry
        .get_or_create(ty)
        .get_value(&Arc::from(id))?;
    Some(row.to_value()["folderId"].as_str()?.to_owned())
}

/// Removes `gone`. Whoever watches the folders writes `row` as it goes, which is
/// before the removal of what belongs to it.
fn writes_as_it_goes<T>(server: &MykoServerContext, gone: &RrFolder, row: T)
where
    T: Eventable + Clone + 'static,
{
    let folders = server.registry.get_or_create(RrFolder::ENTITY_NAME_STATIC);
    let (writer, id) = (server.clone(), gone.id.0.clone());
    let watch = folders.subscribe_diffs(move |diff| {
        if matches!(diff, MapDiff::Remove { key, .. } if *key == id) {
            writer.set(&row).unwrap();
        }
    });
    server.del(gone).unwrap();
    drop(watch);
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "the registration gives the signature"
)]
fn to_the_bin(proposed: &ProposedState<'_>) -> Result<Option<MutationReplacement>, String> {
    let is_soft = |row: &Arc<dyn AnyItem>| row.to_value()["folderId"] == "soft";
    let (soft, deletes): (Vec<_>, Vec<_>) = proposed.deletes.iter().cloned().partition(is_soft);
    if soft.is_empty() {
        return Ok(None);
    }
    let binned = soft
        .iter()
        .map(|row| Arc::new(note(&row.id(), "bin")) as Arc<dyn AnyItem>);
    Ok(Some(MutationReplacement {
        upserts: proposed.upserts.iter().cloned().chain(binned).collect(),
        deletes,
    }))
}

myko::submit! {
    MutationRewriterRegistration {
        entity_types: &[RrNote::ENTITY_NAME_STATIC],
        rewrite: to_the_bin,
    }
}

const NOTE: &str = RrNote::ENTITY_NAME_STATIC;
const PART: &str = RrPart::ENTITY_NAME_STATIC;
const TIE: &str = RrTie::ENTITY_NAME_STATIC;

#[test]
fn a_row_that_got_another_parent_stays() {
    let server = server();
    server
        .batch_set(&[folder("goes"), folder("stays")])
        .unwrap();
    server
        .batch_set(&[note("moved", "goes"), note("other", "goes")])
        .unwrap();
    writes_as_it_goes(&server, &folder("goes"), note("moved", "stays"));
    assert_eq!(shows(&server, NOTE), ["moved"]);
}

#[test]
fn a_row_that_is_removed_by_name_goes_with_its_parent_there() {
    let server = server();
    server.set(&folder("stays")).unwrap();
    server.set(&note("named", "stays")).unwrap();
    server.del(&note("named", "stays")).unwrap();
    assert_eq!(shows(&server, NOTE), Vec::<String>::new());
}

/// A rewriter puts the row into the bin in place of its removal. Without a
/// removal it is left where it is.
#[test]
fn a_rewritten_removal_is_left_out_as_well() {
    let server = server();
    server
        .batch_set(&[folder("soft"), folder("bin"), folder("stays")])
        .unwrap();
    server.set(&note("binned", "soft")).unwrap();
    server.del(&folder("soft")).unwrap();
    assert_eq!(folder_of(&server, NOTE, "binned").as_deref(), Some("bin"));

    server.set(&folder("soft")).unwrap();
    server.set(&note("rescued", "soft")).unwrap();
    writes_as_it_goes(&server, &folder("soft"), note("rescued", "stays"));
    assert_eq!(
        folder_of(&server, NOTE, "rescued").as_deref(),
        Some("stays")
    );
}

#[test]
fn an_edge_that_got_another_end_stays() {
    let server = server();
    server
        .batch_set(&[folder("goes"), folder("stays")])
        .unwrap();
    server.set(&RrPart { id: "part".into() }).unwrap();
    server
        .batch_set(&[tie("tied", "goes"), tie("loose", "goes")])
        .unwrap();
    writes_as_it_goes(&server, &folder("goes"), tie("tied", "stays"));
    assert_eq!(shows(&server, TIE), ["tied"]);
}

/// Two cases have the part on their lists. It goes with the last of them, also
/// when one removal takes both, the outer one first.
#[test]
fn a_row_with_two_owners_goes_with_the_last() {
    let server = server();
    let fill = || {
        server
            .set(&RrPart {
                id: "shared".into(),
            })
            .unwrap();
        server
            .batch_set(&[
                case("first", "none", &["shared"]),
                case("second", "first", &[]),
                case("third", "second", &["shared"]),
            ])
            .unwrap();
    };
    fill();
    server.del(&case("third", "second", &["shared"])).unwrap();
    assert_eq!(shows(&server, PART), ["shared"]);
    server.del(&case("first", "none", &["shared"])).unwrap();
    assert_eq!(shows(&server, PART), Vec::<String>::new());
    fill();
    server.del(&case("first", "none", &["shared"])).unwrap();
    assert_eq!(
        shows(&server, RrCase::ENTITY_NAME_STATIC),
        Vec::<String>::new()
    );
    assert_eq!(shows(&server, PART), Vec::<String>::new());
}
