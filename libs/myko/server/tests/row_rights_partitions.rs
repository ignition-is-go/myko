//! Rows of a partition whose place is decided by shared rows. A shared
//! change reaches a partition some time after it was made, and a row written
//! meanwhile still never goes to a reader who has lost the right to it.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cmp_owned,
    clippy::missing_const_for_fn,
    clippy::type_complexity
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
    time::SystemTime,
};

use myko::{
    hyphae::MapDiff,
    prelude::{AnyItem, Querying},
    report::ReportContext,
    request::RequestContext,
    server::{MykoServerContext, PartitionKey, PartitionSchema},
};
use myko_auth::{
    Access, AuthError, AuthSession, AuthenticatedIdentity, AuthorizationRequest, Authorizer,
    Capability, EntityAction, EntityScope, Principal, PrincipalKind, ResourceRef, RoleKey,
    SubjectRef, Who,
};
use myko_server::MykoServer;

pub mod project {
    use myko::prelude::*;
    #[myko_item(securable)]
    pub struct RpProject {}
}
pub mod folder {
    use super::project::{RpProject, RpProjectId};
    use myko::prelude::*;
    #[myko_item]
    pub struct RpFolder {
        #[belongs_to(RpProject)]
        pub project_id: RpProjectId,
    }
}
pub mod room {
    use myko::prelude::*;
    /// Setting one opens the partition named by its id.
    #[myko_item]
    pub struct RpRoom {}
}
pub mod note {
    use super::folder::{RpFolder, RpFolderId};
    use myko::prelude::*;
    #[myko_item]
    pub struct RpNote {
        #[myko_partition_key]
        pub room: std::sync::Arc<str>,
        #[belongs_to(RpFolder)]
        pub folder_id: RpFolderId,
        pub text: String,
    }
}
use folder::RpFolder;
use note::{GetAllRpNotes, RpNote};
use project::RpProject;
use room::RpRoom;

const TYPES: [&str; 3] = ["RpProject", "RpFolder", "RpNote"];

struct Rng(u64);
impl Rng {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn below(&mut self, end: usize) -> usize {
        (self.next() % end as u64) as usize
    }
}

struct Fixed(Arc<Access>);
impl Authorizer for Fixed {
    fn authorize(
        &self,
        _: &AuthenticatedIdentity,
        _: AuthorizationRequest<'_>,
    ) -> Result<(), AuthError> {
        Ok(())
    }
    fn row_access(&self, _: Option<&AuthenticatedIdentity>) -> Option<Arc<Access>> {
        Some(self.0.clone())
    }
}

/// The context of `who`, who may read what is under `projects`.
fn context(ctx: &MykoServerContext, who: &str, projects: &BTreeSet<String>) -> ReportContext {
    let read = || {
        Capability::new(
            TYPES
                .iter()
                .map(|entity_type| EntityScope {
                    entity_type,
                    action: EntityAction::Read,
                })
                .collect::<Vec<_>>(),
        )
    };
    let access = Access::compile(
        Who {
            principal: who.to_owned().into(),
            roles: Arc::from([RoleKey("reader".into())]),
        },
        [],
        projects.iter().map(|id| {
            (
                ResourceRef {
                    entity_type: "RpProject",
                    id: id.as_str().into(),
                },
                SubjectRef::Principal(who.to_owned().into()),
                read(),
            )
        }),
    );
    let identity = AuthenticatedIdentity {
        user_id: None,
        principal: Principal {
            issuer: "histories".into(),
            kind: PrincipalKind::User,
            subject: who.into(),
        },
        client_id: None,
        scopes: vec![],
        delegation: vec![],
        claims: serde_json::Value::Null,
        expires_at: SystemTime::now() + std::time::Duration::from_hours(1),
    };
    let request = RequestContext::from_client(format!("tx-{who}").into(), who.into(), ctx.host_id)
        .with_auth(Some(AuthSession::new(identity, Arc::new(Fixed(access)))));
    ReportContext::new(Arc::new(request), Arc::new(ctx.clone()))
}

fn folder(n: usize, project: usize) -> RpFolder {
    RpFolder {
        id: format!("f{n}").into(),
        project_id: format!("p{project}").into(),
    }
}

type Frames = Arc<Mutex<Vec<(String, Option<String>)>>>;

/// Every row and removal that `reader` is told of the notes in `partition`,
/// as id and text.
fn watch(partition: &MykoServerContext, reader: &ReportContext) -> (Frames, impl Sized) {
    fn take(diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>, to: &mut Vec<(String, Option<String>)>) {
        let text = |row: &Arc<dyn AnyItem>| {
            let note = row.as_any().downcast_ref::<RpNote>().expect("note");
            Some(note.text.clone())
        };
        match diff {
            MapDiff::Initial { entries } => {
                to.extend(entries.iter().map(|(id, row)| (id.to_string(), text(row))));
            }
            MapDiff::Insert { key, value } => to.push((key.to_string(), text(value))),
            MapDiff::Update { key, new_value, .. } => {
                to.push((key.to_string(), text(new_value)));
            }
            MapDiff::Remove { key, .. } => to.push((key.to_string(), None)),
            MapDiff::Batch { changes } => {
                for change in changes {
                    take(change, to);
                }
            }
        }
    }
    let frames = Frames::default();
    let to = frames.clone();
    let guard = partition.in_domain(|| {
        let answer = reader.query_map_untyped(GetAllRpNotes {});
        let guard = answer.subscribe_diffs(move |diff| {
            take(diff, &mut to.lock().expect("frames"));
        });
        (answer, guard)
    });
    (frames, guard)
}

/// Reader `r` may read what is under `p0`.
fn history(seed: u64) -> Result<(), String> {
    let mut rng = Rng(seed);
    let schema = PartitionSchema::new().lifecycle::<RpRoom>();
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    for n in 0..2 {
        ctx.set(&RpProject {
            id: format!("p{n}").into(),
        })
        .expect("project");
        ctx.set(&folder(n, n)).expect("folder");
    }
    ctx.set(&RpRoom { id: "room".into() }).expect("room");
    ctx.settle();
    let partition = ctx
        .partition(&PartitionKey::new("room"))
        .expect("partition");
    let reader = context(&partition, "r", &BTreeSet::from(["p0".to_owned()]));
    let mut place = [0, 1];
    let mut notes: BTreeMap<String, (usize, String)> = BTreeMap::new();
    let mut held = BTreeMap::new();
    let (frames, guard) = watch(&partition, &reader);
    for step in 0..30 {
        let mut rows: Vec<Arc<dyn AnyItem>> = Vec::new();
        let n = rng.below(2);
        if rng.below(3) != 0 {
            place[n] = rng.below(2);
            rows.push(Arc::new(folder(n, place[n])));
        }
        let readable = |place: [usize; 2], notes: &BTreeMap<String, (usize, String)>| {
            notes
                .iter()
                .filter(|(_, (at, _))| place[*at] == 0)
                .map(|(id, (_, text))| (id.clone(), text.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        // The shared rows of one call are a step of their own, which comes
        // before that of the partition's rows.
        let between = readable(place, &notes);
        if rows.is_empty() || rng.below(3) != 0 {
            let (id, at) = (format!("n{}", rng.below(3)), rng.below(2));
            let text = format!("{id}-{step}");
            notes.insert(id.clone(), (at, text.clone()));
            rows.push(Arc::new(RpNote {
                id: id.as_str().into(),
                room: "room".into(),
                folder_id: format!("f{at}").into(),
                text,
            }));
        }
        if rng.below(2) == 0 {
            ctx.batch_set_dyn(&rows).expect("batch");
        } else {
            // The partition can be about to be told of the first.
            for row in rows {
                ctx.set_dyn(row).expect("set");
            }
        }
        ctx.settle();
        let expected = readable(place, &notes);
        let arrived = std::mem::take(&mut *frames.lock().expect("frames"));
        for (id, text) in arrived {
            match text {
                Some(text)
                    if expected.get(&id) != Some(&text) && between.get(&id) != Some(&text) =>
                {
                    return Err(format!("step {step}: got {text}"));
                }
                Some(text) => drop(held.insert(id, text)),
                None => drop(held.remove(&id)),
            }
        }
        if held != expected {
            return Err(format!("step {step}: holds {held:?}, not {expected:?}"));
        }
    }
    drop(guard);
    Ok(())
}

#[test]
fn a_partition_tells_a_reader_only_what_it_may_read_by_then() {
    let number = |name: &str, default: u64| {
        std::env::var(name).map_or(default, |value| value.parse().expect("a number"))
    };
    let histories = number("ROW_RIGHTS_HISTORIES", 200);
    let start = number("ROW_RIGHTS_SEED", 1);
    println!("histories {histories}, first seed {start}");
    for seed in start..start + histories {
        if let Err(error) = history(seed) {
            panic!("ROW_RIGHTS_SEED={seed} ROW_RIGHTS_HISTORIES=1: {error}");
        }
    }
}

/// Rights that change while a partition opens or closes. Every text says
/// whether the reader may read it at any time after it was written.
#[test]
fn a_partition_that_opens_or_closes_tells_no_hidden_row() {
    let schema = PartitionSchema::new().lifecycle::<RpRoom>();
    let server = MykoServer::builder().with_partitions(schema).build();
    let ctx = server.ctx();
    for n in 0..2 {
        let id = format!("p{n}").into();
        ctx.set(&RpProject { id }).expect("project");
    }
    let note = |id: &str, folder: usize, text: String| -> Arc<dyn AnyItem> {
        Arc::new(RpNote {
            id: id.into(),
            room: "room".into(),
            folder_id: format!("f{folder}").into(),
            text,
        })
    };
    let room = RpRoom { id: "room".into() };
    let mut seen = 0;
    for round in 0..300 {
        // The room opens, and the reader comes, right after f0 became
        // hidden and f1 became readable.
        let rows: [Arc<dyn AnyItem>; 2] = [Arc::new(folder(0, 1)), Arc::new(folder(1, 0))];
        ctx.batch_set_dyn(&rows).expect("folders");
        ctx.set(&room).expect("open");
        let partition = ctx
            .partition(&PartitionKey::new("room"))
            .expect("partition");
        let reader = context(&partition, "r", &BTreeSet::from(["p0".to_owned()]));
        let early = (round % 2 == 0).then(|| watch(&partition, &reader));
        let rows = [
            note("n0", 0, format!("hidden-{round}")),
            note("n1", 1, format!("open-{round}")),
        ];
        ctx.batch_set_dyn(&rows).expect("notes");
        let (frames, guard) = early.unwrap_or_else(|| watch(&partition, &reader));
        ctx.settle();
        // The room closes right after f1 became hidden and was written to.
        ctx.set(&folder(1, 1)).expect("folder");
        ctx.set_dyn(note("n1", 1, format!("hidden-too-{round}")))
            .expect("note");
        ctx.del(&room).expect("close");
        ctx.settle();
        let frames = frames.lock().expect("frames").clone();
        drop(guard);
        let texts: Vec<_> = frames.iter().filter_map(|(_, text)| text.clone()).collect();
        assert!(
            texts.iter().all(|text| text.starts_with("open-")),
            "{round}: {frames:?}"
        );
        seen += usize::from(texts.contains(&format!("open-{round}")));
    }
    assert_eq!(seen, 300);
}
