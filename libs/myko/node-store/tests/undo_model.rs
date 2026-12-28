//! Random work of three people and the server over three rooms, with undos. Rows
//! of one room belong to rows of another, refer to them and move between rooms.
//! The model knows by itself what a start removes. So it says at each undo what
//! that undo dooms, and each history ends in a start.
//!
//! Each of these is read with `MYKO_NODE_STORE_UNDO_MODEL_` before it. `SEED`
//! and `COUNT` choose the histories. `ROOMS=0` keeps the rooms, `MOVES=0` keeps
//! the rows in theirs, `NARROW=1` uses few kinds and ids, `PLAIN=1` leaves out
//! the undos and `ALL=1` prints every fault and not the first of its class.
#![allow(
    clippy::all,
    clippy::pedantic,
    clippy::nursery,
    clippy::restriction,
    unused,
    reason = "a model that indexes and unwraps, so a surprise ends the test"
)]
#[path = "common/mod.rs"]
mod support;
#[path = "common/workshop.rs"]
mod workshop;
use myko::{
    item::AnyItem,
    prelude::{EventPublishing as _, ToValue as _},
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
};
use support::user;
use workshop::*;

type Key = (String, String);
/// Who wrote a row by hand since it began: a transaction and a person, or the server.
type Life = Vec<(String, Option<usize>)>;
const PEOPLE: [&str; 3] = ["ann", "ben", "cid"];
const ROOMS: [&str; 3] = ["r0", "r1", "r2"];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    fn under(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
    fn one<'a, T>(&mut self, of: &'a [T]) -> Option<&'a T> {
        if of.is_empty() {
            None
        } else {
            let n = self.under(of.len());
            of.get(n)
        }
    }
}

fn s(v: &Value, f: &str) -> String {
    v[f].as_str().unwrap_or_default().to_owned()
}

/// The rows that a row names: kind, id, and how.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum How {
    Belongs,
    End,
    Owns,
    Refers,
}
fn names(kind: &str, v: &Value) -> Vec<(How, Key)> {
    let k = |h, kind: &str, f: &str| (h, (kind.to_owned(), s(v, f)));
    match kind {
        "QTag" => vec![k(How::Belongs, "QOwner", "ownerId")],
        "QLeaf" => vec![k(How::Belongs, "QBox", "boxId")],
        "QTwig" => vec![
            k(How::Belongs, "QLeaf", "leafId"),
            k(How::Belongs, "QOwner", "ownerId"),
        ],
        "QWire" => vec![k(How::End, "QBox", "fromId"), k(How::End, "QBox", "toId")],
        "QSetting" => vec![
            k(How::Belongs, "QKind", "kindId"),
            k(How::Belongs, "QRoom", "roomId"),
        ],
        "QRemark" => vec![k(How::Belongs, "QSetting", "settingId")],
        "QMark" => vec![k(How::Belongs, "QOwner", "ownerId")],
        "QPoint" => vec![k(How::Refers, "QBox", "target")],
        "QCase" => list(v, "QPart"),
        "QChain" => list(v, "QBead"),
        _ => vec![],
    }
}
fn list(v: &Value, kind: &str) -> Vec<(How, Key)> {
    v["items"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|i| {
            (
                How::Owns,
                (kind.to_owned(), i.as_str().unwrap_or_default().to_owned()),
            )
        })
        .collect()
}
fn is_shared(kind: &str) -> bool {
    SHARED.contains(&kind)
}

/// What a start would remove, by the rules in the docs, and the edges that stop one.
fn doomed(snap: &Snap) -> (BTreeSet<Key>, BTreeSet<Key>) {
    let mut left: BTreeMap<Key, (String, Value)> = snap
        .iter()
        .filter(|(k, _)| !k.1.ends_with("#dup"))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let mut stops = BTreeSet::new();
    for (k, (room, v)) in &left {
        for (how, to) in names(&k.0, v) {
            if how == How::End && left.get(&to).is_none_or(|(at, _)| at != room) {
                stops.insert(k.clone());
            }
        }
    }
    let mut gone = BTreeSet::new();
    loop {
        let mut now = Vec::new();
        for (k, (room, v)) in &left {
            let orphan = names(&k.0, v)
                .iter()
                .any(|(how, to)| *how == How::Belongs && !left.contains_key(to));
            let owners = match k.0.as_str() {
                "QPart" => Some("QCase"),
                "QBead" => Some("QChain"),
                _ => None,
            };
            let unlisted = owners.is_some_and(|owner| {
                !left.iter().any(|(o, (at, ov))| {
                    o.0 == owner && at == room && names(owner, ov).iter().any(|(_, to)| to == k)
                })
            });
            if orphan || unlisted {
                now.push(k.clone());
            }
        }
        if now.is_empty() {
            return (gone, stops);
        }
        for k in now {
            left.remove(&k);
            gone.insert(k);
        }
    }
}

/// What goes when `first` are removed from `rows`, as the docs say a deletion does.
fn cascade(
    rows: &mut BTreeMap<Key, (String, Value)>,
    first: Vec<(Key, (String, Value))>,
) -> BTreeSet<Key> {
    let mut gone = BTreeSet::new();
    let mut work = first;
    while let Some((k, (room, v))) = work.pop() {
        let mut take = Vec::new();
        for (o, (at, ov)) in rows.iter() {
            let near = room == "root" || *at == room;
            let named = names(&o.0, ov)
                .iter()
                .any(|(how, to)| matches!(how, How::Belongs | How::End) && *to == k);
            if near && named || k.0 == "QRoom" && *at == k.1 {
                take.push(o.clone());
            }
        }
        for (how, to) in names(&k.0, &v) {
            if how == How::Owns && rows.get(&to).is_some_and(|(at, _)| *at == room) {
                take.push(to);
            }
        }
        for t in take {
            if let Some(row) = rows.remove(&t) {
                gone.insert(t.clone());
                work.push((t, row));
            }
        }
    }
    gone
}

struct Tx {
    who: usize,
    /** what it changed: before, after, lives before, by hand */
    rows: BTreeMap<Key, (Option<(String, Value)>, Option<(String, Value)>, Life, bool)>,
    undone: bool,
    is_undo: bool,
    shared: bool,
}

#[derive(Default)]
struct Totals {
    histories: u64,
    commands: u64,
    refused_commands: u64,
    undone: u64,
    ranges: u64,
    refused: u64,
    server: u64,
    moves: u64,
    replaced: u64,
    flags: BTreeMap<String, (u64, String)>,
    refusals: BTreeMap<String, u64>,
}
impl Totals {
    fn flag(&mut self, class: &str, what: String) {
        if ALL.with(|a| *a)
            && ["HARM", "STOPS", "DOOMED: a", "NODE", "node does"]
                .iter()
                .any(|c| class.starts_with(c))
        {
            println!("ALL {class} | {what}");
        }
        let e = self.flags.entry(class.to_owned()).or_insert((0, what));
        e.0 += 1;
    }
}

fn any<T: AnyItem + 'static>(row: T) -> Arc<dyn AnyItem> {
    Arc::new(row)
}

/// A row of `kind`. Names what is there more often than not.
fn make(
    rng: &mut Rng,
    snap: &Snap,
    kind: &str,
    id: &str,
    room: &str,
    n: u64,
) -> Option<Arc<dyn AnyItem>> {
    let ids = |k: &str, at: Option<&str>| -> Vec<String> {
        snap.iter()
            .filter(|(key, (r, _))| {
                key.0 == k && !key.1.ends_with("#dup") && at.is_none_or(|a| a == r)
            })
            .map(|(key, _)| key.1.clone())
            .collect()
    };
    let some = |rng: &mut Rng, ids: Vec<String>| rng.one(&ids).cloned();
    Some(match kind {
        "QRoom" => any(QRoom { id: id.into(), n }),
        "QKind" => any(QKind { id: id.into(), n }),
        "QOwner" => any(QOwner {
            id: id.into(),
            room: room.into(),
            n,
        }),
        "QTag" => any(QTag {
            id: id.into(),
            owner_id: some(rng, ids("QOwner", None))?.as_str().into(),
            n,
        }),
        "QBead" => any(QBead { id: id.into(), n }),
        "QBox" => any(QBox {
            id: id.into(),
            room_id: room.into(),
            n,
        }),
        "QLeaf" => any(QLeaf {
            id: id.into(),
            room_id: room.into(),
            box_id: some(rng, ids("QBox", None))?.as_str().into(),
            n,
        }),
        "QTwig" => any(QTwig {
            id: id.into(),
            room_id: room.into(),
            leaf_id: some(rng, ids("QLeaf", None))?.as_str().into(),
            owner_id: some(rng, ids("QOwner", None))?.as_str().into(),
            n,
        }),
        "QWire" => {
            let near = ids("QBox", Some(room));
            any(QWire {
                id: id.into(),
                room_id: room.into(),
                from_id: some(rng, near.clone())?.as_str().into(),
                to_id: some(rng, near)?.as_str().into(),
                n,
            })
        }
        "QPart" => any(QPart {
            id: id.into(),
            room_id: room.into(),
            n,
        }),
        "QCase" => {
            let near = ids("QPart", Some(room));
            let items = near
                .into_iter()
                .filter(|_| rng.under(3) > 0)
                .map(|i| i.as_str().into())
                .collect();
            any(QCase {
                id: id.into(),
                room_id: room.into(),
                items,
                n,
            })
        }
        "QChain" => {
            let near = ids("QBead", None);
            let items = near
                .into_iter()
                .filter(|_| rng.under(3) > 0)
                .map(|i| i.as_str().into())
                .collect();
            any(QChain {
                id: id.into(),
                items,
                n,
            })
        }
        "QSetting" => {
            let id = some(rng, ids("QSetting", None))?;
            let (_, v) = snap.get(&("QSetting".into(), id.clone()))?;
            any(QSetting {
                id: id.as_str().into(),
                kind_id: s(v, "kindId").as_str().into(),
                room_id: s(v, "roomId").as_str().into(),
                n: Some(n),
            })
        }
        "QRemark" => any(QRemark {
            id: id.into(),
            room_id: room.into(),
            setting_id: some(rng, ids("QSetting", None))?.as_str().into(),
            n,
        }),
        "QPoint" => any(QPoint {
            id: id.into(),
            room_id: room.into(),
            target: some(rng, ids("QBox", None))?.as_str().into(),
            n,
        }),
        "QMark" => any(QMark {
            id: id.into(),
            owner_id: some(rng, ids("QOwner", None))?.as_str().into(),
            n,
        }),
        _ => return None,
    })
}
fn read(kind: &str, v: &Value) -> Option<Arc<dyn AnyItem>> {
    fn of<T: AnyItem + serde::de::DeserializeOwned + 'static>(
        v: &Value,
    ) -> Option<Arc<dyn AnyItem>> {
        serde_json::from_value::<T>(v.clone()).ok().map(any)
    }
    match kind {
        "QRoom" => of::<QRoom>(v),
        "QKind" => of::<QKind>(v),
        "QOwner" => of::<QOwner>(v),
        "QTag" => of::<QTag>(v),
        "QBead" => of::<QBead>(v),
        "QChain" => of::<QChain>(v),
        "QBox" => of::<QBox>(v),
        "QLeaf" => of::<QLeaf>(v),
        "QTwig" => of::<QTwig>(v),
        "QWire" => of::<QWire>(v),
        "QPart" => of::<QPart>(v),
        "QCase" => of::<QCase>(v),
        "QSetting" => of::<QSetting>(v),
        "QRemark" => of::<QRemark>(v),
        "QPoint" => of::<QPoint>(v),
        "QMark" => of::<QMark>(v),
        _ => None,
    }
}
const KINDS: [(&str, usize); 16] = [
    ("QRoom", 1),
    ("QKind", 1),
    ("QOwner", 2),
    ("QTag", 2),
    ("QBead", 2),
    ("QChain", 2),
    ("QBox", 5),
    ("QLeaf", 5),
    ("QTwig", 3),
    ("QWire", 3),
    ("QPart", 3),
    ("QCase", 3),
    ("QSetting", 2),
    ("QRemark", 3),
    ("QPoint", 3),
    ("QMark", 3),
];

fn is_a_persons(life: &Life, without: &[String]) -> bool {
    life.iter()
        .any(|(tx, who)| who.is_some() && !without.contains(tx))
}
fn anothers(life: &Life, me: usize) -> bool {
    life.iter().any(|(_, who)| who.is_some_and(|w| w != me))
}

/// One command. Rows leave their old room first. As one replacement where the
/// rows are all shared or all of one room.
fn write(
    w: &World,
    who: &str,
    tx: &str,
    pre: &Snap,
    set: &[Arc<dyn AnyItem>],
    del: &[Arc<dyn AnyItem>],
    leaves: &[Arc<dyn AnyItem>],
    as_one: bool,
    totals: &mut Totals,
) -> Result<(), String> {
    let place = |row: &Arc<dyn AnyItem>| {
        let kind = row.entity_type();
        if is_shared(kind) || kind == "QMark" {
            String::new()
        } else {
            s(&row.to_value(), "roomId")
        }
    };
    let places: BTreeSet<String> = set.iter().chain(del).map(&place).collect();
    if as_one
        && leaves.is_empty()
        && places.len() == 1
        && !set.is_empty()
        && !del.is_empty()
        && !set.iter().chain(del).any(|r| r.entity_type() == "QMark")
    {
        totals.replaced += 1;
        let at = w.at(places.first().unwrap())?;
        return user::command(&at, who, tx)
            .emit_replace_any_batch(set.to_vec(), del.to_vec())
            .map_err(|e| e.message);
    }
    let c = user::command(w.ctx(), who, tx);
    for row in leaves.iter().chain(del) {
        macro_rules! del {
            ($($t:ident),*) => {
                match row.entity_type() {
                    $(stringify!($t) => c.emit_del(row.as_any().downcast_ref::<$t>().unwrap()),)*
                    other => panic!("{other}"),
                }
            };
        }
        del!(
            QRoom, QKind, QOwner, QTag, QBead, QChain, QBox, QLeaf, QTwig, QWire, QPart, QCase,
            QSetting, QRemark, QPoint, QMark
        )
        .map_err(|e| e.message)?;
    }
    if set.is_empty() {
        return Ok(());
    }
    c.emit_set_any_batch(set.to_vec()).map_err(|e| e.message)
}

fn history(seed: u64, totals: &mut Totals, plain: bool) {
    let mut rng = Rng(seed);
    let mut w = World::new(&format!("m{}", seed % 64));
    for r in &ROOMS[..2] {
        w.set(
            "own",
            &format!("mk{r}"),
            "",
            QRoom {
                id: (*r).into(),
                n: 0,
            },
        )
        .unwrap();
    }
    w.set(
        "own",
        "mkk",
        "",
        QKind {
            id: "k0".into(),
            n: 0,
        },
    )
    .unwrap();
    let mut lives: HashMap<Key, Life> = HashMap::new();
    let mut txs: BTreeMap<String, Tx> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut log: Vec<String> = Vec::new();
    let mut ever_closed = false;
    let mut pre = w.snap();
    for k in pre.keys() {
        lives.insert(
            k.clone(),
            vec![("mk".into(), if is_shared(&k.0) { Some(9) } else { None })],
        );
    }
    let steps = 14 + rng.under(14);
    for step in 0..steps {
        let who = rng.under(3);
        let tx = format!("t{step}");
        let mut hand: BTreeSet<Key> = BTreeSet::new();
        let is_undo = !plain && step > 3 && rng.under(3) == 0;
        if !is_undo {
            let by_server = rng.under(8) == 0;
            let mut set: Vec<Arc<dyn AnyItem>> = Vec::new();
            let mut del: Vec<Arc<dyn AnyItem>> = Vec::new();
            let mut leaves: Vec<Arc<dyn AnyItem>> = Vec::new();
            let many = [1, 1, 1, 2, 2, 3][rng.under(6)];
            for _ in 0..many {
                let deletes = rng.under(5) == 0;
                let rooms = ALLOW_ROOMS.with(|a| *a) && rng.under(3) == 0;
                if deletes {
                    let all: Vec<_> = pre
                        .iter()
                        .filter(|(k, _)| !k.1.ends_with("#dup") && (k.0 != "QRoom" || rooms))
                        .collect();
                    if let Some((k, (_, v))) = rng.one(&all) {
                        if hand.insert((*k).clone()) {
                            if k.0 == "QRoom" {
                                ever_closed = true;
                            }
                            del.extend(read(&k.0, v));
                        }
                    }
                } else {
                    let kinds: &[(&str, usize)] = if NARROW.with(|a| *a) {
                        &[
                            ("QBox", 5),
                            ("QWire", 6),
                            ("QLeaf", 5),
                            ("QTwig", 3),
                            ("QPoint", 3),
                            ("QOwner", 2),
                            ("QMark", 2),
                            ("QPart", 2),
                            ("QCase", 2),
                        ]
                    } else {
                        &KINDS
                    };
                    let total: usize = kinds.iter().map(|k| k.1).sum();
                    let mut at = rng.under(total);
                    let kind = kinds
                        .iter()
                        .find(|(_, n)| {
                            if at < *n {
                                true
                            } else {
                                at -= n;
                                false
                            }
                        })
                        .unwrap()
                        .0;
                    let room = ROOMS[rng.under(if step > 6 { 3 } else { 2 })];
                    let id = if kind == "QRoom" {
                        room.to_owned()
                    } else {
                        format!(
                            "{}{}",
                            kind[1..].to_lowercase(),
                            rng.under(if NARROW.with(|a| *a) { 2 } else { 3 })
                        )
                    };
                    let Some(row) = make(&mut rng, &pre, kind, &id, room, step as u64 + 1) else {
                        continue;
                    };
                    let key = (kind.to_owned(), row.id().to_string());
                    if let Some((at, _)) = pre.get(&key) {
                        if IN_ROOMS.contains(&kind)
                            && kind != "QMark"
                            && kind != "QSetting"
                            && at != room
                        {
                            if !MOVES.with(|a| *a)
                                || hand.contains(&key)
                                || kind == "QPart"
                                || kind == "QCase"
                            {
                                continue;
                            }
                            totals.moves += 1;
                            leaves.extend(read(kind, &pre[&key].1));
                        }
                    }
                    // A part is listed by the same command, as an application does.
                    if kind == "QPart" || kind == "QBead" {
                        let owner = if kind == "QPart" { "QCase" } else { "QChain" };
                        let there = pre
                            .iter()
                            .find(|(k, (at, _))| k.0 == owner && (kind == "QBead" || at == room))
                            .map(|(k, (_, v))| (k.clone(), v.clone()));
                        let (ok, mut v) = there.unwrap_or_else(|| {
                            (
                                (
                                    owner.into(),
                                    format!("{}{}", owner[1..].to_lowercase(), rng.under(3)),
                                ),
                                serde_json::json!({"items": [], "n": 1}),
                            )
                        });
                        if hand.contains(&ok)
                            || pre
                                .get(&ok)
                                .is_some_and(|(at, _)| kind == "QPart" && at != room)
                        {
                            continue;
                        }
                        v["id"] = ok.1.clone().into();
                        if kind == "QPart" {
                            v["roomId"] = room.into();
                        }
                        if !v["items"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|i| i.as_str() == Some(&key.1))
                        {
                            v["items"]
                                .as_array_mut()
                                .unwrap()
                                .push(key.1.clone().into());
                        }
                        let Some(o) = read(owner, &v) else { continue };
                        if !hand.insert(key.clone()) {
                            continue;
                        }
                        hand.insert(ok);
                        set.push(o);
                        set.push(row);
                    } else if hand.insert(key) {
                        set.push(row);
                    }
                }
            }
            if set.is_empty() && del.is_empty() {
                continue;
            }
            let what = format!(
                "{tx} {} set {:?} del {:?}",
                if by_server { "server" } else { PEOPLE[who] },
                set.iter()
                    .map(|r| format!("{} {}", r.entity_type(), r.to_value()))
                    .collect::<Vec<_>>(),
                del.iter()
                    .map(|r| format!("{}:{}", r.entity_type(), r.id()))
                    .collect::<Vec<_>>()
            );
            let done = if by_server {
                totals.server += 1;
                let ctx = w.ctx().clone();
                let set: Vec<_> = if leaves.is_empty() {
                    set.clone()
                } else {
                    Vec::new()
                };
                let r = set
                    .iter()
                    .try_for_each(|row| ctx.set_dyn(row.clone()))
                    .map_err(|e| e.to_string());
                hand.retain(|k| {
                    set.iter()
                        .any(|r| r.entity_type() == k.0 && *r.id() == *k.1)
                });
                r
            } else {
                write(
                    &w,
                    PEOPLE[who],
                    &tx,
                    &pre,
                    &set,
                    &del,
                    &leaves,
                    rng.under(2) == 0,
                    totals,
                )
            };
            w.settle();
            log.push(format!("{what} -> {done:?}"));
            totals.commands += 1;
            if done.is_err() {
                totals.refused_commands += 1;
            }
            let post = w.snap();
            let mut rows = BTreeMap::new();
            for k in pre.keys().chain(post.keys()).collect::<BTreeSet<_>>() {
                if pre.get(k) != post.get(k) || hand.contains(k) && post.contains_key(k) {
                    rows.insert(
                        k.clone(),
                        (
                            pre.get(k).cloned(),
                            post.get(k).cloned(),
                            lives.get(k).cloned().unwrap_or_default(),
                            hand.contains(k),
                        ),
                    );
                    if !post.contains_key(k) {
                        lives.remove(k);
                    }
                }
            }
            for k in &hand {
                // One that it deleted can be there again as the server's.
                let is_set = |row: &Arc<dyn AnyItem>| row.entity_type() == k.0 && *row.id() == *k.1;
                if post.contains_key(k) && set.iter().any(is_set) {
                    lives
                        .entry(k.clone())
                        .or_default()
                        .push((tx.clone(), if by_server { None } else { Some(who) }));
                }
            }
            for k in post.keys() {
                lives
                    .entry(k.clone())
                    .or_insert_with(|| vec![(tx.clone(), None)]);
            }
            if !by_server && done.is_ok() {
                let shared = hand.iter().any(|k| is_shared(&k.0));
                txs.insert(
                    tx.clone(),
                    Tx {
                        who,
                        rows,
                        undone: false,
                        is_undo: false,
                        shared,
                    },
                );
                order.push(tx.clone());
            }
            pre = post;
            continue;
        }
        // An undo: one of the latest, or a range from the newest on.
        let mine: Vec<String> = order
            .iter()
            .rev()
            .filter(|t| txs[*t].who == who && !txs[*t].undone && !txs[*t].is_undo)
            .cloned()
            .collect();
        if mine.is_empty() {
            continue;
        }
        let ids: Vec<String> = if rng.under(2) == 0 {
            vec![mine[rng.under(mine.len().min(5))].clone()]
        } else {
            mine[..(1 + rng.under(mine.len().min(4)))].to_vec()
        };
        let done = w.undo(
            PEOPLE[who],
            &tx,
            &ids.iter().map(String::as_str).collect::<Vec<_>>(),
        );
        log.push(format!("{tx} {} undoes {ids:?} -> {done:?}", PEOPLE[who]));
        let post = w.snap();
        let show = |k: &Key| format!("seed {seed} {}:{} | {}", k.0, k.1, log.join(" | "));
        // What each row was before the oldest of them that wrote it, and its life then.
        let mut expected: BTreeMap<Key, (Option<(String, Value)>, Life)> = BTreeMap::new();
        for t in &ids {
            for (k, (before, _, life, _)) in &txs[t].rows {
                expected.insert(k.clone(), (before.clone(), life.clone()));
            }
        }
        match &done {
            Ok(lost) => {
                totals.undone += 1;
                if ids.len() > 1 {
                    totals.ranges += 1;
                }
                let (dead0, stop0) = doomed(&pre);
                let (dead1, stop1) = doomed(&post);
                for (k, before) in &pre {
                    let now = post.get(k);
                    if now == Some(before) || k.1.ends_with("#dup") {
                        continue;
                    }
                    let life = lives.get(k).cloned().unwrap_or_default();
                    match (now, expected.get(k)) {
                        (Some(now), Some((Some(was), _))) if now == was => {}
                        (Some(_), Some(_)) => {
                            totals.flag(&format!("half: {} has another value", k.0), show(k))
                        }
                        (Some(_), None) if k.0 == "QMark" => {
                            totals.flag("QMark of a route moved", show(k))
                        }
                        (Some(_), None) => totals.flag(&format!("HARM: {} changed", k.0), show(k)),
                        (None, _) => {
                            let left = if let Some((_, l)) = expected.get(k) {
                                l.clone()
                            } else {
                                life
                            };
                            if is_a_persons(&left, &ids) {
                                // It went with a shared row and was written again by one
                                // command, see the known limits in docs/undo.md.
                                let went = ids.iter().any(|tx| {
                                    let rows = &txs[tx].rows;
                                    let is_gone = |(kind, now): (&Key, &Option<_>)| {
                                        is_shared(&kind.0) && now.is_none()
                                    };
                                    rows.get(k).is_some_and(|row| row.3)
                                        && rows.iter().any(|(kind, row)| is_gone((kind, &row.1)))
                                });
                                let class = if went {
                                    "went with a shared row"
                                } else if k.0 == "QMark" {
                                    "routed: QMark gone from view"
                                } else if anothers(&left, who) {
                                    "HARM: removed another's"
                                } else {
                                    "own later work removed"
                                };
                                totals.flag(&format!("{class} {}", k.0), show(k));
                            } else if !lost.contains(&format!("{}:{}", k.0, k.1))
                                && !expected.contains_key(k)
                                && !left.is_empty()
                                && k.0 != "QSetting"
                            {
                                totals.flag(&format!("not named in lost: {}", k.0), show(k));
                            }
                        }
                    }
                }
                for (k, (was, life)) in &expected {
                    if let (Some(_), None, None) = (was, pre.get(k), post.get(k)) {
                        if !lost.contains(&format!("{}:{}", k.0, k.1))
                            && !dead1.contains(k)
                            && !ever_closed
                        {
                            totals.flag(&format!("stays away, not named: {}", k.0), show(k));
                        }
                    }
                }
                // Lives of what came back or was set back.
                for (k, (was, life)) in &expected {
                    if post.contains_key(k) && was.is_some() && post.get(k) == was.as_ref() {
                        lives.insert(k.clone(), life.clone());
                    }
                }
                for k in post.keys() {
                    lives
                        .entry(k.clone())
                        .or_insert_with(|| vec![(tx.clone(), None)]);
                }
                lives.retain(|k, _| post.contains_key(k));
                for k in dead1.difference(&dead0) {
                    let l = &lives[k];
                    if anothers(l, who) {
                        totals.flag(
                            &format!("DOOMED: another's {} goes at the next start", k.0),
                            show(k),
                        );
                    } else if is_a_persons(l, &ids) {
                        totals.flag(&format!("doomed: own {}", k.0), show(k));
                    }
                }
                for k in stop1.difference(&stop0) {
                    totals.flag(&format!("STOPS THE NODE: {}", k.0), show(k));
                }
                for t in &ids {
                    txs.get_mut(t).unwrap().undone = true;
                }
            }
            Err(why) => {
                totals.refused += 1;
                if post != pre {
                    totals.flag(
                        "a refused undo changed rows",
                        show(&(String::new(), String::new())),
                    );
                }
                let class: String = why
                    .split(':')
                    .next()
                    .unwrap_or_default()
                    .chars()
                    .take(60)
                    .collect();
                *totals.refusals.entry(class.clone()).or_default() += 1;
                // Would it have harmed anybody?
                let mut rows: BTreeMap<Key, (String, Value)> = pre.clone();
                let mut conflict = false;
                let mut removed = Vec::new();
                let mut seen: BTreeMap<Key, Option<(String, Value)>> = BTreeMap::new();
                for t in &ids {
                    let t = &txs[t];
                    for (k, (before, after, _, by_hand)) in &t.rows {
                        if !by_hand
                            && !(t.shared && is_shared(&k.0))
                            && !(!t.shared && !is_shared(&k.0))
                        {
                            continue;
                        }
                        let now = seen.get(k).cloned().unwrap_or_else(|| pre.get(k).cloned());
                        if now != *after {
                            conflict = true;
                        }
                        seen.insert(k.clone(), before.clone());
                    }
                }
                // Written again with the same value counts as an edit too.
                for (k, _) in &seen {
                    if lives
                        .get(k)
                        .is_some_and(|l| l.last().is_some_and(|(t, _)| !ids.contains(t)))
                        && ids
                            .iter()
                            .any(|t| txs[t].rows.get(k).is_some_and(|r| r.1.is_some()))
                    {
                        conflict = true;
                    }
                }
                if !conflict {
                    for (k, after) in &seen {
                        match after {
                            Some(row) => {
                                rows.insert(k.clone(), row.clone());
                            }
                            None => {
                                if let Some(row) = rows.remove(k) {
                                    removed.push((k.clone(), row));
                                }
                            }
                        }
                    }
                    let gone = cascade(&mut rows, removed.clone());
                    let gone: BTreeSet<Key> = gone
                        .into_iter()
                        .chain(removed.iter().map(|r| r.0.clone()))
                        .collect();
                    let harm = gone.iter().any(|k| {
                        expected.get(k).map_or_else(
                            || lives.get(k).is_some_and(|l| is_a_persons(l, &ids)),
                            |(_, l)| is_a_persons(l, &ids),
                        )
                    });
                    let (dead0, stop0) = doomed(&pre);
                    let (dead1, stop1) = doomed(&rows);
                    let dooms = dead1.difference(&dead0).next().is_some()
                        || stop1.difference(&stop0).next().is_some();
                    let closed = seen.iter().any(|(k, r)| {
                        r.as_ref().is_some_and(|(at, _)| {
                            at != "root" && !rows.contains_key(&("QRoom".into(), at.clone()))
                        })
                    });
                    let leans = rows.iter().any(|(k, (_, v))| {
                        names(&k.0, v).iter().any(|(how, to)| {
                            matches!(how, How::Refers | How::Owns) && gone.contains(to)
                        })
                    });
                    let lacks = seen
                        .iter()
                        .filter_map(|(k, r)| r.as_ref().map(|(_, v)| (k, v)))
                        .any(|(k, v)| {
                            rows.contains_key(k)
                                && names(&k.0, v).iter().any(|(_, to)| !rows.contains_key(to))
                        });
                    if !harm && !dooms && !closed && !leans {
                        totals.flag(
                            &format!(
                                "refused, harms nobody{}: {}",
                                if lacks {
                                    " (names what is not there)"
                                } else {
                                    ""
                                },
                                class
                            ),
                            show(&(String::new(), why.clone())),
                        );
                    }
                }
            }
        }
        pre = post;
    }
    totals.histories += 1;
    // The end: what a start leaves is what the model says it leaves.
    let last = w.snap();
    let (dead, stops) = doomed(&last);
    match w.restart() {
        Err(e) => totals.flag(
            if stops.is_empty() {
                "NODE DOES NOT START, not foreseen"
            } else {
                "node does not start, foreseen"
            },
            format!("seed {seed} {e} {stops:?} | {}", log.join(" | ")),
        ),
        Ok(()) => {
            let now = w.snap();
            if !stops.is_empty() {
                totals.flag(
                    "started although an edge has no end",
                    format!("seed {seed} {stops:?} | {}", log.join(" | ")),
                );
            }
            for (k, v) in &last {
                if k.1.ends_with("#dup") {
                    continue;
                }
                match now.get(k) {
                    None if !dead.contains(k) => totals.flag(
                        &format!(
                            "restart: {} is gone, not foreseen{}",
                            k.0,
                            if ever_closed { ", a room closed" } else { "" }
                        ),
                        format!("seed {seed} {k:?} | {}", log.join(" | ")),
                    ),
                    Some(n) if n != v => totals.flag(
                        &format!(
                            "restart: {} differs{}",
                            k.0,
                            if ever_closed { ", a room closed" } else { "" }
                        ),
                        format!("seed {seed} {k:?} {v:?} {n:?} | {}", log.join(" | ")),
                    ),
                    _ => {}
                }
            }
            for k in now.keys() {
                if !last.contains_key(k) {
                    totals.flag(
                        &format!(
                            "restart: {} appears{}",
                            k.0,
                            if ever_closed { ", a room closed" } else { "" }
                        ),
                        format!("seed {seed} {k:?} | {}", log.join(" | ")),
                    );
                }
            }
            for k in &dead {
                if now.contains_key(k) {
                    totals.flag(
                        &format!("restart: {} stays although doomed", k.0),
                        format!("seed {seed} {k:?} | {}", log.join(" | ")),
                    );
                }
            }
        }
    }
}
fn setting(name: &str, or: u64) -> u64 {
    std::env::var(format!("MYKO_NODE_STORE_UNDO_MODEL_{name}"))
        .map_or(or, |value| value.parse().unwrap())
}

thread_local! {
    static ALL: bool = setting("ALL", 0) == 1;
    static NARROW: bool = setting("NARROW", 0) == 1;
    static ALLOW_ROOMS: bool = setting("ROOMS", 1) == 1;
    static MOVES: bool = setting("MOVES", 1) == 1;
}

#[test]
fn random_histories() {
    let (seed, count) = (setting("SEED", 1), setting("COUNT", 60));
    let mut t = Totals::default();
    for n in 0..count {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            history(seed + n, &mut t, setting("PLAIN", 0) == 1)
        }));
        if let Err(e) = r {
            let e = e.downcast_ref::<String>().cloned().unwrap_or_default();
            t.flag("PANIC", format!("seed {} {e}", seed + n));
        }
    }
    println!("replacements {}", t.replaced);
    println!(
        "\nhistories {} commands {} refused {} by the server {} moves {} undone {} ranges {} undo refused {}",
        t.histories,
        t.commands,
        t.refused_commands,
        t.server,
        t.moves,
        t.undone,
        t.ranges,
        t.refused
    );
    for (c, n) in &t.refusals {
        println!("  refusal {n:7} {c}");
    }
    for (c, (n, _)) in &t.flags {
        println!("  FLAG {n:7} {c}");
    }
    for (c, (_, e)) in &t.flags {
        println!("\nEXAMPLE {c}\n   {}", e.replace(" | ", "\n   "));
    }
    let bad = [
        "HARM",
        "STOPS",
        "DOOMED",
        "NODE",
        "node does not",
        "PANIC",
        "a refused undo",
    ];
    let wrong: Vec<_> = t
        .flags
        .keys()
        .filter(|class| bad.iter().any(|bad| class.starts_with(bad)))
        .collect();
    assert!(wrong.is_empty(), "{wrong:?}");
}
