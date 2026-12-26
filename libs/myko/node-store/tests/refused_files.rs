//! A data folder that another process holds, whose journal is damaged or
//! gone, or that another build wrote. The store says what is wrong and
//! changes no file.
#![allow(
    clippy::unwrap_used,
    clippy::panic,
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing
)]

mod common;

use std::{collections::BTreeMap, path::Path, time::Duration};

use common::held::{note, titled};
use myko::item::item_origin;
use myko_entry::{
    Access, Authority, Delivery, Edit, EntryId, FieldEdit, FieldEdits, Grant, Holder, Keypair,
    Payload, Root, Scope, Seen, Statement, Subject, TypeName, WallTime, stored,
};
use myko_journal::{Journal as _, MemoryJournal, Record, Shelf};
use myko_journal_redb::{Options, RedbJournal};
use myko_node::{Build, Draft, Identity, Node};
use myko_node_store::{DataFolder, NodeStore, StoreOptions};
use myko_server::DurableStore as _;

/// Every file of `folder` with its bytes.
fn files(folder: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(folder)
        .unwrap()
        .map(|file| {
            let file = file.unwrap();
            (
                file.file_name().into_string().unwrap(),
                std::fs::read(file.path()).unwrap(),
            )
        })
        .collect()
}

fn refusal(folder: &Path) -> String {
    match NodeStore::open(folder) {
        Ok(_) => panic!("the store opened"),
        Err(error) => error.to_string(),
    }
}

/// A closed store with some rows.
fn written(name: &str) -> std::path::PathBuf {
    let folder = common::folder(name);
    let store = NodeStore::open(&folder).unwrap();
    for number in 0..40 {
        store
            .persister()
            .persist(note(&format!("n{number}")))
            .unwrap();
    }
    store.close().unwrap();
    drop(store);
    folder
}

#[test]
fn a_folder_in_use_is_refused_and_the_store_that_has_it_goes_on() {
    let folder = written("in-use");
    let store = NodeStore::open(&folder).unwrap();
    let before = files(&folder);
    let refused = refusal(&folder);
    assert!(refused.contains("another process holds"), "{refused}");
    assert!(refused.contains(&folder.display().to_string()), "{refused}");
    assert_eq!(files(&folder), before);
    store.persister().persist(note("more")).unwrap();
    store.close().unwrap();
    drop(store);
    assert_eq!(common::ids_on_disk(&folder).len(), 41);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Bytes are flipped at many places, one after another. A page that nothing
/// refers to holds nothing, so the store may open then, with every row.
#[test]
fn a_damaged_journal_is_refused_by_name_and_left_as_it_was() {
    let folder = written("damaged");
    let journal = folder.join("journal.redb");
    let whole = std::fs::read(&journal).unwrap();
    let (mut refusals, mut opened) = (0, 0);
    for step in 0..60 {
        let at = whole.len() / 60 * step + 200;
        let mut damaged = whole.clone();
        damaged[at] ^= 0x40;
        std::fs::write(&journal, &damaged).unwrap();
        let before = files(&folder);
        match NodeStore::open(&folder) {
            Err(error) => {
                let error = error.to_string();
                assert!(
                    error.contains("journal.redb did not open") && error.contains("not changed"),
                    "byte {at}: {error}"
                );
                assert_eq!(files(&folder), before, "byte {at}: a file changed");
                refusals += 1;
            }
            Ok(store) => {
                store.close().unwrap();
                drop(store);
                assert_eq!(common::ids_on_disk(&folder).len(), 40, "byte {at}");
                opened += 1;
            }
        }
    }
    assert!(refusals >= 5, "{refusals} refused, {opened} opened");
    std::fs::write(&journal, &whole).unwrap();
    NodeStore::open(&folder).unwrap().close().unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_journal_that_is_gone_is_not_replaced_by_an_empty_one() {
    let folder = written("gone");
    std::fs::remove_file(folder.join("journal.redb")).unwrap();
    let before = files(&folder);
    let refused = refusal(&folder);
    assert!(refused.contains("The journal is gone"), "{refused}");
    assert_eq!(files(&folder), before);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Layout 2 had no notes, layouts 3 to 5 were forms of them built apart, and
/// the changes in some of those did not name their transaction. Layout 6 was
/// two forms again, with receipts that name removals and with notes of walks.
/// Layout 7 was from before browser sign-in.
#[test]
fn a_journal_of_an_older_layout_is_refused_by_name_and_left_as_it_was() {
    let folder = written("older-layout");
    for older in 1..myko_journal_redb::LAYOUT {
        let says = format!(
            "layout version {older}, and this build knows only {}",
            myko_journal_redb::LAYOUT
        );
        refuses_layout(&folder, older, &says);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

#[test]
fn a_journal_of_a_trial_build_is_refused_by_name_and_left_as_it_was() {
    let folder = written("trial-layout");
    for trial in 8..=10 {
        let says = format!("a trial build of browser sign-in, with trial layout {trial}");
        refuses_layout(&folder, trial, &says);
    }
    std::fs::remove_dir_all(&folder).unwrap();
}

/// Gives the journal in `folder` the layout number, as a build that wrote no
/// mark did, and expects the store to refuse it and to change no file.
fn refuses_layout(folder: &Path, layout: u32, says: &str) {
    let db = redb::Database::create(folder.join("journal.redb")).unwrap();
    let txn = db.begin_write().unwrap();
    {
        let table = redb::TableDefinition::<&str, &[u8]>::new("meta");
        let mut meta = txn.open_table(table).unwrap();
        meta.remove("mark").unwrap();
        meta.insert("layout", layout.to_be_bytes().as_slice())
            .unwrap();
    }
    txn.commit().unwrap();
    drop(db);
    let before = files(folder);
    let refused = refusal(folder);
    assert!(
        refused.contains("journal.redb did not open") && refused.contains(says),
        "{refused}"
    );
    assert_eq!(files(folder), before);
}

/// The file is damaged while the store runs, and a commit fails, so the store
/// opens it again. It says what it finds and keeps what it accepted.
#[test]
fn a_journal_found_damaged_after_a_failure_is_named_and_the_writes_wait() {
    let folder = common::folder("damaged-later");
    let faults = common::faults::Faults::new(3);
    let options = StoreOptions {
        retry_delay: Duration::from_secs(3600),
        ..StoreOptions::default()
    };
    let store = common::faults::open(&folder, &faults, options);
    store.persister().persist(note("n1")).unwrap();
    store.flush().unwrap();
    let journal = folder.join("journal.redb");
    faults
        .commits
        .store(1000, std::sync::atomic::Ordering::SeqCst);
    store.persister().persist(titled("n1", "two")).unwrap();
    store.flush().unwrap_err();
    faults.end();

    let whole = std::fs::read(&journal).unwrap();
    // The head of the file stays, and what the pages hold does not.
    let mut damaged = whole.clone();
    for byte in &mut damaged[4096..] {
        *byte ^= 0x10;
    }
    std::fs::write(&journal, &damaged).unwrap();
    let refused = store.flush().unwrap_err();
    assert!(refused.contains("damaged"), "{refused}");
    let status = store.status();
    assert_eq!(status.pending, 1);
    assert!(status.failure.unwrap().contains("damaged"));
    // The failed handle was closed by that try. The next one only looks.
    let left = std::fs::read(&journal).unwrap();
    assert!(store.flush().unwrap_err().contains("damaged"));
    assert!(std::fs::read(&journal).unwrap() == left, "the file changed");

    std::fs::write(&journal, &whole).unwrap();
    store.flush().unwrap();
    store.close().unwrap();
    drop(store);
    assert_eq!(common::ids_on_disk(&folder), ["n1", "n1"]);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// The first two entries of a store that a build before this one wrote, for
/// the key of [`common::write_key`]: the founding, and a change in the form
/// that build gave a change. This build has no way to write that form.
#[rustfmt::skip]
const OLD_ENTRIES: [(&str, &str); 2] = [
    (
        "entry-blake3:7e30d8b84d6d2082073971bf68c3d13558f061f032d34ad485148ec6b0c4d173",
        "\
     000000000000000f6d796b6f2f64656c69766572792f310100000000000000c1000000000000000c6d796b6f\
     2f656e7472792f31000000010000000100000001010000000000000048656432353531393a36653761316364\
     6432396230623738666431336166346335353938666566663465663261393731363665336361366632653466\
     62666363643830353035626631010000000000000047626c616b65333a613232373366653364366237656235\
     6162353966336136306430333830633465303163616131666536333931643639616331633839336231623930\
     32373539640000000000000088656432353531393a3638323363663235386265393863386534323237623565\
     3062656661623466653331353334663961373966346230626664646263626161356666346363363936323966\
     3234646135313363393231653835383337383662303266383663336237643862303365356632366135396461\
     3834303032303539333230393061643035000000000000002011e9ea024a56dcdadb1a53fd09bd649ad122e1\
     a948180c78adbb427dbcd49c7e00000000000000dc00000000000000166d796b6f2f666f756e642d7072696e\
     636970616c2f310000000000000001000000000000004c6e6f64652d626c616b65333a316430323166383362\
     3662666135393630323062326133643234366338386334653432313864613763356239646362383235336436\
     34643466393537383864380000000000000048656432353531393a3665376131636464323962306237386664\
     3133616634633535393866656666346566326139373136366533636136663265346662666363643830353035\
     626631020000000000000000000000000000000000\
     ",
    ),
    (
        "entry-blake3:c954934c4a8694e8bb17382e06aa87e3f1e5ce264e4bd8174343ac8870042af2",
        "\
     000000000000000f6d796b6f2f64656c69766572792f31010000000000000122000000000000000c6d796b6f\
     2f656e7472792f3100000001000000010000000102000000000000004d636861696e2d626c616b65333a3431\
     6135326435386361383761343335396138356237356239666434336434383163373461666233313663333635\
     3832653432323964313035666666343437370000000000000002000000000000004d656e7472792d626c616b\
     65333a3765333064386238346436643230383230373339373162663638633364313335353866303631663033\
     32643334616434383531343865633662306334643137330000000000000047626c616b65333a343733326135\
     6662383966373237393864653733333066343265643935666566656366376263623236373731613631616338\
     33353765306461663264373765640000000000000088656432353531393a6564323131386362303037623731\
     6333316437616333666430646134663733333162633632343139323035323730306438366530666435386638\
     6530393265363532376639393465623732326532306132353339306234346163653936313265383434373661\
     65613564376538303539393837373330376435363230323530320000000000000020acbced749a9d6fba5d2e\
     dc435858fc022eefb2c27c6c5da36b6d8f051879ac310000000000000284000000000000000d6d796b6f2f63\
     68616e67652f31000000000000004c6e6f64652d626c616b65333a3164303231663833623662666135393630\
     3230623261336432343663383863346534323138646137633562396463623832353364363464346639353738\
     38643800000000000000517072696e636970616c2d626c616b65333a61326138383064666533643362343436\
     6438656565646135323266323163343766343564353035616230653335316661363838646636653039336563\
     6662393801000000000000000100000000000000101f5248cdd3a2b2e8cf186262ccd099e200000000000000\
     0c6d796b6f2d636f6e74726f6c00000000000000064c6576656c73000000010100000000000000066c657665\
     6c7301000000000000000200000000000000046d796b6f010000000000000004000000080000000000000000\
     0000000000000001000000000000000f6d796b6f2d6e6f64652d73746f726501000000000000000400000008\
     0000000000000000000000000000000101000000000000000100000000000000010000000000000001000000\
     000000004c6e6f64652d626c616b65333a316430323166383362366266613539363032306232613364323436\
     6338386334653432313864613763356239646362383235336436346434663935373838643800000000000000\
     88656432353531393a3232343538393163646562623138353036666462373335306365393336616136626436\
     3137643233386433383865343434613262646337633234376234656635613866383935643232366566646633\
     3361336533383334323365356334663339656632656133326366633263366234316538343539613464353233\
     346633303200000001a2a7221358\
     ",
    ),
];

/// The node corrects its journal as it opens, and would decide the levels
/// again after an entry it cannot read. So the store refuses before that.
#[test]
fn a_store_that_another_build_wrote_is_refused_and_left_as_it_was() {
    let folder = common::folder("other-build");
    common::write_key(&folder);
    let journal = folder.join("journal.redb");
    let batch: Vec<_> = OLD_ENTRIES
        .iter()
        .map(|(id, hex)| {
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(hex.get(at..at + 2).unwrap(), 16).unwrap())
                .collect();
            let id = EntryId::parse(id).unwrap();
            let durable = stored::read_own_committed(&id, &bytes).unwrap();
            Record::new(durable, Shelf::Accepted)
        })
        .collect();
    let mut old = RedbJournal::open(&journal, Options::default()).unwrap();
    old.start().unwrap();
    old.commit(batch).unwrap();
    drop(old);
    let key = std::fs::read(folder.join("node.key")).unwrap();
    for _ in 0..2 {
        let refused = refusal(&folder);
        assert!(
            refused.contains("Another build wrote the store"),
            "{refused}"
        );
        assert!(refused.contains("entry 2 of the node's chain"), "{refused}");
        assert!(refused.contains("myko/change/1"), "{refused}");
    }
    assert_eq!(std::fs::read(folder.join("node.key")).unwrap(), key);
    // redb rewrites the head of a file that it opens and closes, so the
    // bytes differ. The entries, their shelves and the start count do not.
    let mut after = RedbJournal::open(&journal, Options::default()).unwrap();
    assert_eq!(after.set_aside().unwrap(), Vec::new());
    let chain = after.chains().unwrap()[0];
    assert_eq!(after.top(&chain).unwrap().unwrap().get(), 2);
    assert_eq!(
        after.start().unwrap().0,
        2,
        "the refused starts were counted"
    );
    drop(after);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// What a store says of a journal whose own chain `change` made wrong.
fn refusal_of(name: &str, change: impl FnOnce(&mut Vec<Record>)) -> String {
    let folder = common::folder(name);
    common::write_key(&folder);
    let options = StoreOptions::default();
    let control = std::sync::Arc::new(common::held::Control::default());
    let store = common::held::open_again(&control, &folder, options);
    for title in ["one", "two", "three"] {
        store.persister().persist(titled("n", title)).unwrap();
    }
    store.close().unwrap();
    drop(store);
    let mut records: Vec<_> = control.records().records().cloned().collect();
    records.sort_by_key(Record::number);
    change(&mut records);
    let mut journal = MemoryJournal::new();
    journal.commit(records).unwrap();
    let refused = NodeStore::start(DataFolder::open(&folder).unwrap(), journal, options)
        .err()
        .map(|error| error.to_string());
    std::fs::remove_dir_all(&folder).unwrap();
    refused.unwrap_or_else(|| panic!("the store opened"))
}

/// The number at the end of the chain is 5: the founding, the levels, and
/// three titles.
#[test]
fn a_chain_with_an_entry_missing_withheld_forked_or_not_in_force_is_refused() {
    let missing = refusal_of("chain-gap", |records| drop(records.remove(3)));
    assert!(missing.contains("entry 4 of"), "{missing}");
    assert!(missing.contains("is missing"), "{missing}");

    let withheld = refusal_of("chain-withheld", |records| {
        let header = Delivery::Withheld(records[3].header().clone());
        let id = records[3].header().id();
        let durable = stored::read_own_committed(&id, &header.encode()).unwrap();
        records[3] = Record::new(durable, Shelf::Accepted);
    });
    assert!(withheld.contains("entry 4 of"), "{withheld}");
    assert!(withheld.contains("without its content"), "{withheld}");

    let forked = refusal_of("chain-forked", |records| {
        let again = mine(records, |node, root| {
            node.write(root, draft("again")).unwrap();
        });
        records.extend(again);
    });
    assert!(forked.contains("entry 5 of"), "{forked}");
    assert!(forked.contains("is forked"), "{forked}");

    // The node's own write under a grant that has ended since.
    let ended = refusal_of("chain-ended", |records| {
        let whole = records.len();
        records.push(records[whole - 1].clone());
        let more = mine(records, |node, root| {
            let grant = Statement::Grant(Grant {
                holder: Holder::Node(node.id()),
                access: Access::Write,
                scope: Scope::Root,
                not_before: None,
                not_after: Some(WallTime(1000)),
            });
            let grant = node.state(root, grant).unwrap().header().id();
            node.write_under(root, grant, draft("under")).unwrap();
        });
        records.extend(more);
    });
    assert!(ended.contains("entry 7 of"), "{ended}");
    assert!(ended.contains("is not accepted"), "{ended}");
}

fn draft(title: &str) -> Draft {
    let here = item_origin("StoreNote").unwrap();
    let edit = FieldEdit {
        field: "title".into(),
        value: Some(Payload::new(format!("\"{title}\"").into_bytes())),
        seen: Seen::default(),
    };
    Draft {
        ty: TypeName::new(here.package, "StoreNote", here.major),
        subject: Subject::Entity("n".into()),
        edit: Edit::Fields(FieldEdits::new(vec![edit]).unwrap()),
        authority: Authority::Relaxed,
    }
}

/// What the store's own node writes after all but the last of `records`.
fn mine(
    records: &[Record],
    write: impl FnOnce(&mut Node<MemoryJournal, Keypair>, Root),
) -> Vec<Record> {
    let (_, before) = records.split_last().unwrap();
    let root = records[0].header().founds().unwrap();
    let mut journal = MemoryJournal::new();
    journal.commit(before.to_vec()).unwrap();
    let key = Keypair::from_seed(&[5; 32]);
    let mut node = Node::open(
        Identity::first(key),
        journal,
        Build::opaque(),
        common::fixed_env(),
    )
    .unwrap();
    write(&mut node, root);
    let held: Vec<_> = before.iter().map(|record| record.header().id()).collect();
    node.close()
        .records()
        .filter(|record| !held.contains(&record.header().id()))
        .cloned()
        .collect()
}
