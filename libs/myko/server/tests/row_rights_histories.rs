//! Random histories of rows, the rows that say where they sit, and grants.
//!
//! After every step two things hold for every reader and every live answer.
//! No frame of the step carries a row that its reader may not read after the
//! step, or anything but the newest content of a row. And what the reader
//! holds is exactly what the reader may read. What a reader may read is
//! worked out here from the rows alone, not with the code under test.
//!
//! `ROW_RIGHTS_HISTORIES` and `ROW_RIGHTS_SEED` choose how many histories
//! run and where they start. A failure names the seed of its history.
#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::as_conversions,
    clippy::cast_possible_truncation,
    clippy::cmp_owned,
    clippy::missing_const_for_fn,
    clippy::needless_collect,
    clippy::type_complexity
)]

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::SystemTime,
};

use myko::{
    hyphae::{Gettable, MapDiff, SubscriptionGuard, scheduler::Domain},
    prelude::{AnyItem, Eventable, GraphQuerying, Querying, Reporting, ToValue as _},
    query::{FilteredCellMap, IdFilter},
    report::ReportContext,
    request::RequestContext,
    server::MykoServerContext,
    wire::{MEvent, MEventType},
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
    pub struct RhProject {
        pub text: String,
    }
}
pub mod folder {
    use super::project::{RhProject, RhProjectId};
    use myko::prelude::*;
    #[myko_item]
    pub struct RhFolder {
        #[belongs_to(RhProject)]
        pub project_id: RhProjectId,
        pub text: String,
    }
}
pub mod page {
    use super::folder::{RhFolder, RhFolderId};
    use myko::prelude::*;
    /// Two parents below the project.
    #[myko_item]
    pub struct RhPage {
        #[belongs_to(RhFolder)]
        pub folder_id: RhFolderId,
        pub text: String,
    }
}
pub mod source {
    use myko::prelude::*;
    /// Under each project that shares it, and with a rule of its own.
    #[myko_item(row_rule = super::source_rule)]
    #[securable_via(super::share::RhShare, source_id -> project_id)]
    pub struct RhSource {
        pub locked: bool,
        pub text: String,
    }
}
pub mod share {
    use super::{
        project::{RhProject, RhProjectId},
        source::{RhSource, RhSourceId},
    };
    use myko::prelude::*;
    #[myko_item]
    pub struct RhShare {
        #[belongs_to(RhProject)]
        pub project_id: RhProjectId,
        #[belongs_to(RhSource)]
        pub source_id: RhSourceId,
        pub text: String,
    }
}
pub mod link {
    use super::page::{RhPage, RhPageId};
    use myko::prelude::*;
    /// An edge whose own row is not protected. Its ends are.
    #[myko_item]
    pub struct RhLink {
        pub from_id: RhPageId,
        pub to_id: RhPageId,
        pub text: String,
    }
    #[myko_edge]
    impl GraphEdge for RhLink {
        type Ends = Directed<ConcreteEndpoint<RhPage>, ConcreteEndpoint<RhPage>>;
        fn ends(&self) -> (RhPageId, RhPageId) {
            (self.from_id.clone(), self.to_id.clone())
        }
    }
}
use folder::{GetAllRhFolders, RhFolder};
use link::{RhLink, RhLinkGraphTargetsFrom};
use page::{
    CountAllRhPages, GetAllRhPages, GetRhPagesByIds, GetRhPagesByQuery, RhPage, RhPageQuery,
};
use project::{GetAllRhProjects, RhProject};
use share::{GetAllRhShares, RhShare};
use source::{GetAllRhSources, RhSource};

fn source_rule(row: &RhSource, action: EntityAction, who: &Who) -> bool {
    action != EntityAction::Read || !row.locked || &*who.principal == KEEPER
}

/// The one reader who may read a locked source.
const KEEPER: &str = "r0";
const READERS: usize = 3;
const PROJECTS: usize = 3;
const FOLDERS: usize = 3;
const PAGES: usize = 4;
const SOURCES: usize = 3;
const TYPES: [&str; 5] = ["RhProject", "RhFolder", "RhPage", "RhSource", "RhShare"];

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
                    entity_type: "RhProject",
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

/// Row id to content.
type Rows = BTreeMap<String, String>;

/// The stores, and who may read what in them.
struct World {
    stores: BTreeMap<&'static str, BTreeMap<String, serde_json::Value>>,
}

impl World {
    fn read(ctx: &MykoServerContext) -> Self {
        Self {
            stores: TYPES
                .into_iter()
                .chain(["RhLink"])
                .map(|entity_type| {
                    let rows = ctx.registry.get_or_create(entity_type).snapshot();
                    let rows = rows
                        .into_iter()
                        .map(|(id, row)| (id.to_string(), row.to_value()))
                        .collect();
                    (entity_type, rows)
                })
                .collect(),
        }
    }

    fn field<'a>(&'a self, entity_type: &str, id: &str, field: &str) -> Option<&'a str> {
        self.stores[entity_type].get(id)?[field].as_str()
    }

    fn may_read(&self, entity_type: &str, id: &str, who: &str, of: &BTreeSet<String>) -> bool {
        let project = |id: Option<&str>| {
            id.is_some_and(|id| self.stores["RhProject"].contains_key(id) && of.contains(id))
        };
        let folder = |id: &str| project(self.field("RhFolder", id, "projectId"));
        let source = |id: &str| {
            self.stores["RhShare"]
                .values()
                .any(|share| share["sourceId"] == id && project(share["projectId"].as_str()))
        };
        let page = |id: &str| self.field("RhPage", id, "folderId").is_some_and(folder);
        match entity_type {
            "RhProject" => project(Some(id)),
            "RhFolder" => folder(id),
            "RhPage" => page(id),
            "RhSource" => {
                let locked = self.stores["RhSource"].get(id).map(|row| &row["locked"]);
                source(id) && (locked == Some(&false.into()) || who == KEEPER)
            }
            // A share sits under its project, and under its source, which
            // reaches each project that shares it.
            "RhShare" => {
                project(self.field("RhShare", id, "projectId"))
                    || self
                        .field("RhShare", id, "sourceId")
                        .is_some_and(|id| self.stores["RhSource"].contains_key(id) && source(id))
            }
            "RhLink" => ["fromId", "toId"]
                .iter()
                .all(|end| self.field("RhLink", id, end).is_some_and(page)),
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
enum Frame {
    Upsert(String, String),
    Delete(String),
}

fn record(diff: &MapDiff<Arc<str>, Arc<dyn AnyItem>>, to: &mut Vec<Frame>) {
    let upsert = |value: &Arc<dyn AnyItem>| {
        let value = value.to_value();
        Frame::Upsert(
            value["id"].as_str().unwrap_or_default().into(),
            value.to_string(),
        )
    };
    match diff {
        MapDiff::Initial { entries } => to.extend(entries.iter().map(|(_, value)| upsert(value))),
        MapDiff::Insert { value, .. }
        | MapDiff::Update {
            new_value: value, ..
        } => to.push(upsert(value)),
        MapDiff::Remove { key, .. } => to.push(Frame::Delete(key.to_string())),
        MapDiff::Batch { changes } => changes.iter().for_each(|change| record(change, to)),
    }
}

/// For whom an answer is about a row.
struct About<'a> {
    world: &'a World,
    who: &'a str,
    grants: &'a BTreeSet<String>,
}

/// One live answer of one reader, and which rows it is about.
struct Answer {
    name: &'static str,
    entity_type: &'static str,
    /// Whether the answer is about this row, given its content.
    about: Box<dyn Fn(&About<'_>, &str, &serde_json::Value) -> bool + Send>,
    /// Whether it is found through the rows of another type.
    linked: bool,
    held: Rows,
    frames: Arc<Mutex<Vec<Frame>>>,
    _guard: SubscriptionGuard,
    map: FilteredCellMap,
}

impl Answer {
    fn new(
        name: &'static str,
        entity_type: &'static str,
        map: FilteredCellMap,
        about: impl Fn(&About<'_>, &str, &serde_json::Value) -> bool + Send + 'static,
    ) -> Self {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let to = frames.clone();
        let guard = map.subscribe_diffs(move |diff| {
            record(diff, &mut to.lock().expect("frames"));
        });
        Self {
            name,
            entity_type,
            about: Box::new(about),
            linked: name == "pages that g0 links to",
            held: Rows::new(),
            frames,
            _guard: guard,
            map,
        }
    }

    fn check(&mut self, world: &World, who: &str, grants: &BTreeSet<String>) -> Result<(), String> {
        let about = About { world, who, grants };
        let expected: Rows = world.stores[self.entity_type]
            .iter()
            .filter(|(id, row)| {
                (self.about)(&about, id, row) && world.may_read(self.entity_type, id, who, grants)
            })
            .map(|(id, row)| (id.clone(), row.to_string()))
            .collect();
        let frames = std::mem::take(&mut *self.frames.lock().expect("frames"));
        let mut sent = BTreeSet::new();
        for frame in &frames {
            match frame {
                Frame::Upsert(id, content) => {
                    let row = world.stores[self.entity_type].get(id);
                    let newest = row.is_some_and(|row| row.to_string() == *content);
                    if !newest || !world.may_read(self.entity_type, id, who, grants) {
                        return Err(format!("{who} {}: got {content}, in {frames:?}", self.name));
                    }
                    // A row that the reader may read can come and go again
                    // in a step that also ends the link that leads to it.
                    let first = sent.insert(id.clone());
                    if !self.linked && (!first || !expected.contains_key(id)) {
                        return Err(format!(
                            "{who} {}: {id} once too often in {frames:?}",
                            self.name
                        ));
                    }
                    self.held.insert(id.clone(), content.clone());
                }
                Frame::Delete(id) => {
                    if self.held.remove(id).is_none() {
                        return Err(format!("{who} {}: {id} was never sent", self.name));
                    }
                }
            }
        }
        if self.held == expected {
            Ok(())
        } else {
            Err(format!(
                "{who} {}: holds {:?}, should hold {expected:?}",
                self.name, self.held
            ))
        }
    }
}

struct Reader {
    who: String,
    grants: BTreeSet<String>,
    context: ReportContext,
    answers: Vec<Answer>,
    pages: Option<myko::hyphae::Cell<Arc<page::RhPageCount>, myko::hyphae::CellImmutable>>,
}

const ANSWERS: usize = 10;

fn answer(context: &ReportContext, which: usize) -> Answer {
    let all = |_: &About<'_>, _: &str, _: &serde_json::Value| true;
    match which {
        0 => Answer::new(
            "projects",
            "RhProject",
            context.query_map_untyped(GetAllRhProjects {}),
            all,
        ),
        1 => Answer::new(
            "folders",
            "RhFolder",
            context.query_map_untyped(GetAllRhFolders {}),
            all,
        ),
        2 => Answer::new(
            "pages",
            "RhPage",
            context.query_map_untyped(GetAllRhPages {}),
            all,
        ),
        3 => Answer::new(
            "sources",
            "RhSource",
            context.query_map_untyped(GetAllRhSources {}),
            all,
        ),
        4 => Answer::new(
            "shares",
            "RhShare",
            context.query_map_untyped(GetAllRhShares {}),
            all,
        ),
        5 => Answer::new(
            "pages of f0",
            "RhPage",
            context.query_map_untyped(GetRhPagesByQuery(RhPageQuery {
                folder_id: Some(IdFilter::Eq("f0".into())),
                ..RhPageQuery::default()
            })),
            |_, _, row| row["folderId"] == "f0",
        ),
        6 => Answer::new(
            "pages by id",
            "RhPage",
            context.query_map_untyped(GetRhPagesByIds {
                ids: vec!["g0".into(), "g1".into()],
            }),
            |_, id, _| id == "g0" || id == "g1",
        ),
        7 => {
            let links = context
                .edges::<RhLink>()
                .watch_from(&"g0".into())
                .expect("watch");
            Answer::new("links from g0", "RhLink", erased(links), |_, _, row| {
                row["fromId"] == "g0"
            })
        }
        8 => {
            let links = context
                .edges::<RhLink>()
                .watch_to(&"g1".into())
                .expect("watch");
            Answer::new("links to g1", "RhLink", erased(links), |_, _, row| {
                row["toId"] == "g1"
            })
        }
        _ => Answer::new(
            "pages that g0 links to",
            "RhPage",
            context.query_map_untyped(RhLinkGraphTargetsFrom::new("g0".into())),
            |about, id, _| {
                about.world.stores["RhLink"].iter().any(|(link, row)| {
                    row["fromId"] == "g0"
                        && row["toId"] == id
                        && about
                            .world
                            .may_read("RhLink", link, about.who, about.grants)
                })
            },
        ),
    }
}

fn erased(
    links: myko::hyphae::CellMap<Arc<str>, Arc<RhLink>, myko::hyphae::CellImmutable>,
) -> FilteredCellMap {
    use myko::hyphae::{MapQuery as _, MapValuesExt as _};
    links
        .map_values(|_, link: &Arc<RhLink>| -> Arc<dyn AnyItem> { link.clone() })
        .materialize()
}

fn event<T: Eventable + AnyItem>(item: &T, change: MEventType) -> MEvent {
    let mut event = MEvent::set_from_value(T::ENTITY_NAME_STATIC, item.to_value(), "another-node");
    event.change_type = change;
    event
}

/// One random row and whether it is removed, as an event.
fn change(rng: &mut Rng, text: &mut u64) -> MEvent {
    *text += 1;
    let content = format!("text-{text}");
    let kind = if rng.below(4) == 0 {
        MEventType::DEL
    } else {
        MEventType::SET
    };
    let id = |prefix: &str, n: usize| format!("{prefix}{n}");
    let mut any = |prefix: &str, end: usize| id(prefix, rng.below(end));
    match any("", 8).as_str() {
        "0" => event(
            &RhProject {
                id: any("p", PROJECTS).into(),
                text: content,
            },
            kind,
        ),
        "1" | "2" => event(
            &RhFolder {
                id: any("f", FOLDERS).into(),
                project_id: any("p", PROJECTS).into(),
                text: content,
            },
            kind,
        ),
        "3" | "4" => event(
            &RhPage {
                id: any("g", PAGES).into(),
                folder_id: any("f", FOLDERS).into(),
                text: content,
            },
            kind,
        ),
        "5" => event(
            &RhSource {
                id: any("s", SOURCES).into(),
                locked: any("", 3) == "0",
                text: content,
            },
            kind,
        ),
        "6" => event(
            &RhShare {
                id: any("h", 5).into(),
                project_id: any("p", PROJECTS).into(),
                source_id: any("s", SOURCES).into(),
                text: content,
            },
            kind,
        ),
        _ => event(
            &RhLink {
                id: any("l", 4).into(),
                from_id: any("g", 2).into(),
                to_id: any("g", PAGES).into(),
                text: content,
            },
            kind,
        ),
    }
}

/// Write `events` in one step, the way that `way` says. A step that the
/// server refuses has written nothing or part, and the stores say which.
fn write(ctx: &MykoServerContext, way: usize, events: &[MEvent]) {
    let one = |event: &MEvent| -> Arc<dyn AnyItem> {
        let parse = |value: &serde_json::Value| -> Arc<dyn AnyItem> {
            macro_rules! of {
                ($($t:ty),*) => {
                    match &*event.item_type {
                        $(<$t>::ENTITY_NAME_STATIC => Arc::new(
                            serde_json::from_value::<$t>(value.clone()).expect("row"),
                        ),)*
                        other => panic!("{other}"),
                    }
                };
            }
            of!(RhProject, RhFolder, RhPage, RhSource, RhShare, RhLink)
        };
        parse(&event.item)
    };
    match way {
        0 => drop(ctx.peer_rows().show(events, |_, _| false)),
        1 => {
            for event in events.iter().take(1) {
                let _ = match event.change_type {
                    MEventType::SET => ctx.set_dyn(one(event)),
                    MEventType::DEL => ctx.del_dyn(one(event)),
                };
            }
        }
        _ => {
            let kind = events[0].change_type;
            let rows: Vec<_> = events
                .iter()
                .filter(|event| event.change_type == kind)
                .map(one)
                .collect();
            let _ = match kind {
                MEventType::SET => ctx.batch_set_dyn(&rows),
                MEventType::DEL => ctx.batch_del_dyn(&rows),
            };
        }
    }
}

fn random_grants(rng: &mut Rng) -> BTreeSet<String> {
    (0..PROJECTS)
        .filter(|_| rng.below(2) == 0)
        .map(|n| format!("p{n}"))
        .collect()
}

fn history(seed: u64) -> Result<(), String> {
    let mut rng = Rng(seed);
    let mut text = 0;
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    for _ in 0..rng.below(20) {
        write(&ctx, 1, &[change(&mut rng, &mut text)]);
    }
    Domain::root().flush();
    let mut readers: Vec<Reader> = (0..READERS)
        .map(|n| {
            let who = format!("r{n}");
            let grants = random_grants(&mut rng);
            let context = context(&ctx, &who, &grants);
            Reader {
                who,
                grants,
                context,
                answers: Vec::new(),
                pages: None,
            }
        })
        .collect();
    for step in 0..12 {
        for reader in &mut readers {
            // A grant or a role that changes binds the reader anew.
            if rng.below(12) == 0 {
                reader.grants = random_grants(&mut rng);
                reader.context = context(&ctx, &reader.who, &reader.grants);
                reader.answers.clear();
                reader.pages = None;
            }
            if rng.below(2) == 0 {
                reader
                    .answers
                    .push(answer(&reader.context, rng.below(ANSWERS)));
            }
            if reader.pages.is_none() && rng.below(4) == 0 {
                reader.pages = Some(reader.context.report(CountAllRhPages {}));
            }
        }
        let events: Vec<_> = (0..=rng.below(6))
            .map(|_| change(&mut rng, &mut text))
            .collect();
        // What an answer opened with is judged before the step.
        Domain::root().flush();
        check(&ctx, &mut readers).map_err(|e| format!("before step {step}: {e}"))?;
        let way = rng.below(3);
        write(&ctx, way, &events);
        Domain::root().flush();
        check(&ctx, &mut readers)
            .map_err(|e| format!("step {step}, way {way}, {events:?}: {e}"))?;
    }
    Ok(())
}

fn check(ctx: &MykoServerContext, readers: &mut [Reader]) -> Result<(), String> {
    let world = World::read(ctx);
    for reader in readers {
        for answer in &mut reader.answers {
            answer.check(&world, &reader.who, &reader.grants)?;
        }
        let pages = world.stores["RhPage"]
            .keys()
            .filter(|id| world.may_read("RhPage", id, &reader.who, &reader.grants))
            .count();
        if let Some(count) = &reader.pages
            && count.get().count != pages
        {
            return Err(format!(
                "{} counts {} pages of {pages}",
                reader.who,
                count.get().count
            ));
        }
        let read = ctx.query_snapshot(GetAllRhPages {}, reader.context.req.clone());
        if read.len() != pages {
            return Err(format!("{} reads {read:?}, not {pages} pages", reader.who));
        }
    }
    Ok(())
}

fn number(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().expect("a number"))
}

#[test]
fn a_reader_gets_what_it_may_read_and_nothing_else() {
    let histories = number("ROW_RIGHTS_HISTORIES", 400);
    let start = number("ROW_RIGHTS_SEED", 1);
    println!("histories {histories}, first seed {start}");
    for seed in start..start + histories {
        if let Err(error) = history(seed) {
            panic!("ROW_RIGHTS_SEED={seed} ROW_RIGHTS_HISTORIES=1: {error}");
        }
    }
}

/// Answers that are opened, and one-shot reads that are made, while steps
/// are being stored and delivered. Each step puts a hidden text and the loss
/// of the right, or an open text and the right, in one.
#[test]
fn a_reader_that_comes_in_the_middle_of_a_step_sees_no_part_of_it() {
    let rounds = number("ROW_RIGHTS_ROUNDS", 400);
    let server = MykoServer::builder().build();
    let ctx = server.ctx();
    let row = |id: &str, text: String| RhSource {
        id: id.into(),
        locked: false,
        text,
    };
    let source = |text: String| row("s", text);
    let share = RhShare {
        id: "h".into(),
        project_id: "p".into(),
        source_id: "s".into(),
        text: String::new(),
    };
    // Every step writes this one too, and no step hides it.
    let steady = |round: u64| row("steady", format!("steady-{round}"));
    let project = RhProject {
        id: "p".into(),
        text: String::new(),
    };
    ctx.set(&project).expect("project");
    ctx.set(&source("open".into())).expect("source");
    ctx.set(&share).expect("share");
    ctx.set(&steady(0)).expect("source");
    ctx.set(&RhShare {
        id: "steady".into(),
        source_id: "steady".into(),
        ..share.clone()
    })
    .expect("share");
    let done = Arc::new(AtomicBool::new(false));
    let faults = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..3)
            .map(|n| {
                let (ctx, done) = (ctx.clone(), done.clone());
                scope.spawn(move || {
                    let mut faults = BTreeSet::new();
                    let mut opened = 0_u64;
                    let grants = BTreeSet::from(["p".to_owned()]);
                    while !done.load(Ordering::SeqCst) || opened == 0 {
                        // A name of its own each time, so that no graph that
                        // another answer keeps is taken again.
                        let reader = context(&ctx, &format!("r{n}-{opened}"), &grants);
                        opened += 1;
                        let read = ctx.query_snapshot(GetAllRhSources {}, reader.req.clone());
                        if !read.iter().any(|row| &*row.id.0 == "steady") {
                            faults.insert("read without the steady row".to_owned());
                        }
                        for row in read {
                            if row.text.contains("hidden") {
                                faults.insert(format!("read {}", row.text));
                            }
                        }
                        let answer = answer(&reader, 3);
                        // One that changes twice while the answer is built
                        // can come after the first answer, but it comes.
                        let has_steady = || answer.map.contains_key(&"steady".into());
                        if !(0..1000).any(|_| {
                            has_steady() || {
                                Domain::root().flush();
                                false
                            }
                        }) {
                            faults.insert("answer without the steady row".to_owned());
                        }
                        std::thread::yield_now();
                        for frame in answer.frames.lock().expect("frames").iter() {
                            if let Frame::Upsert(_, content) = frame
                                && content.contains("hidden")
                            {
                                faults.insert(format!("answer {content}"));
                            }
                        }
                    }
                    (faults, opened)
                })
            })
            .collect();
        for round in 0..rounds {
            let hide = [
                event(&source(format!("hidden-{round}")), MEventType::SET),
                event(&share, MEventType::DEL),
                event(&steady(round), MEventType::SET),
            ];
            let open = [
                event(&share, MEventType::SET),
                event(&source(format!("open-{round}")), MEventType::SET),
                event(&steady(round), MEventType::SET),
            ];
            for step in [hide, open] {
                ctx.peer_rows().show(&step, |_, _| false).expect("step");
            }
        }
        done.store(true, Ordering::SeqCst);
        readers
            .into_iter()
            .map(|reader| reader.join().expect("reader"))
            .collect::<Vec<_>>()
    });
    for (faults, opened) in faults {
        println!("opened {opened}");
        assert!(faults.is_empty(), "{faults:?}");
    }
}
