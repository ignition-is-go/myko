//! Each test checks one criterion or hard requirement. Output lines start
//! with `RESULT` so a run can be read as a table.

use std::collections::{BTreeMap, HashSet};

use p2panda_core::{AnyOperation, Body, Header, SigningKey};
use p2panda_envelope_spike::*;

const NODE: [u8; 32] = [7; 32];

fn logs_for(key: &p2panda_core::VerifyingKey, chains: &[ChainId]) -> p2panda_core::logs::Logs<p2panda_core::VerifyingKey, ChainId> {
    BTreeMap::from([(*key, chains.to_vec())])
}

#[test]
fn t1_write_sign_read_verify() {
    let mut w = Writer::new(NODE);
    let c = chain_id(1);
    let e = Entry::new(NODE, "acme_items::Widget@3", b"subject-0001", &change_300());
    let op0 = w.write(c, &e);
    let op1 = w.write(c, &e);
    let (h, back) = verify_raw(&op1.header.encode(), op1.body.as_ref().map(|b| b.as_bytes())).unwrap();
    assert_eq!(back.unwrap(), e);
    assert_eq!(h.backlink, Some(op0.hash));
    assert_eq!(h.seq_num, 1);
    println!("RESULT t1 header_bytes={} body_bytes={}", op1.header.size(), op1.body.unwrap().size());
}

/// Criterion 1: every field is covered by the signature, directly or through the payload hash.
#[test]
fn c1_every_field_signed() {
    let mut w = Writer::new(NODE);
    let e = Entry::new(NODE, "acme_items::Widget@3", b"subject-0001", &change_300());
    let op = w.write(chain_id(1), &e);
    let hb = op.header.encode();
    let bb = op.body.clone().unwrap().to_bytes();
    // Flip each header byte: decode must fail or yield a different hash identity.
    let mut header_ok = 0;
    for i in 0..hb.len() {
        let mut t = hb.clone();
        t[i] ^= 1;
        if verify_raw(&t, Some(&bb)).is_ok() {
            header_ok += 1;
        }
    }
    // Flip each body byte: payload hash must catch it.
    let mut body_ok = 0;
    for i in 0..bb.len() {
        let mut t = bb.clone();
        t[i] ^= 1;
        if verify_raw(&hb, Some(&t)).is_ok() {
            body_ok += 1;
        }
    }
    println!("RESULT c1 header_flips_accepted={header_ok}/{} body_flips_accepted={body_ok}/{}", hb.len(), bb.len());
    assert_eq!(header_ok, 0);
    assert_eq!(body_ok, 0);
}

/// Criterion 2 and Header privacy: a withheld header shows only version, key,
/// signature, padded size, payload hash, seq, backlink and the chain id.
#[test]
fn c2_header_privacy() {
    let mut w = Writer::new(NODE);
    let c = chain_id(1);
    let small = Entry::new(NODE, "a::T@1", b"s", b"x");
    let big = Entry::new(NODE, "acme_items::VeryLongTypeName@12", b"subject-with-long-id-0001", &change_300());
    let a = w.write(c, &small);
    let b = w.write(c, &big);
    assert_eq!(a.header.payload_size, b.header.payload_size, "padding hides size up to the bucket");
    for op in [&a, &b] {
        let hb = op.header.encode();
        for needle in [&b"Widget"[..], b"acme", b"subject", b"VeryLong"] {
            assert!(!hb.windows(needle.len()).any(|x| x == needle));
        }
    }
    // Guess confirmation: same fields, fresh salt, different hash.
    let again = Entry { salt: rand::random(), ..big.clone() };
    assert_ne!(Body::from_bytes(again.encode()).hash(), b.header.payload_hash.unwrap());
    // The header always carries payload_size in clear; only our padding bounds it.
    println!("RESULT c2 payload_size_small={} payload_size_big={} header_fields=version,verifying_key,signature,payload_size,payload_hash,seq_num,backlink,ext.chain", a.header.payload_size, b.header.payload_size);
}

/// Criterion 3 and Forked chain: two entries at one seq are both kept and the key frozen.
/// Then: does LogSync carry the fork to a peer that already holds the other branch?
#[tokio::test]
async fn c3_fork() {
    let key = SigningKey::generate();
    let c = chain_id(1);
    let e = |s: &[u8]| Body::from_bytes(Entry::new(NODE, "t@1", s, b"v").encode());
    let g = sign(&key, c, 0, None, &e(b"g"));
    let x = sign(&key, c, 1, Some(g.hash), &e(b"x"));
    let y = sign(&key, c, 1, Some(g.hash), &e(b"y"));

    let local = MemStore::default();
    assert_eq!(local.ingest(g.clone()), Ingest::New);
    assert_eq!(local.ingest(x.clone()), Ingest::New);
    assert_eq!(local.ingest(y.clone()), Ingest::Fork);
    assert!(local.is_frozen(&key.verifying_key()));
    assert_eq!(local.get(&key.verifying_key(), &c, 1).len(), 2);

    // Two nodes, each with one branch, same height. Sync by height.
    let n1 = MemStore::default();
    let n2 = MemStore::default();
    n1.ingest(g.clone());
    n1.ingest(x);
    n2.ingest(g);
    n2.ingest(y);
    let logs = logs_for(&key.verifying_key(), &[c]);
    let ((m1, r1), (m2, r2)) = sync_in_process(n1.clone(), n1.clone(), n2.clone(), n2.clone(), logs).await.unwrap();
    println!(
        "RESULT c3 local_fork_kept=2 local_frozen=true sync_ops_to_n1={} sync_ops_to_n2={} n1_frozen={} n2_frozen={}",
        r1.len(), r2.len(), n1.is_frozen(&key.verifying_key()), n2.is_frozen(&key.verifying_key())
    );
    let _ = (m1, m2);
    // Measured: LogSync compares heights only, so equal-height forks never travel.
    assert_eq!(r1.len() + r2.len(), 0);
}

/// Filtered replay: A1 visible, B2 private, A3 visible. Peer gets B2 as header only.
/// Then Widening: peer is granted B2 after it has seen seq 3.
#[tokio::test]
async fn h_filtered_replay_and_widening() {
    let mut w = Writer::new(NODE);
    let c = chain_id(1);
    let a1 = w.write(c, &Entry::new(NODE, "t@1", b"A", b"a1"));
    let b2 = w.write(c, &Entry::new(NODE, "t@1", b"B", b"b2"));
    let a3 = w.write(c, &Entry::new(NODE, "t@1", b"A", b"a3"));
    let author = w.key.verifying_key();
    let writer = MemStore::default();
    for op in [&a1, &b2, &a3] {
        writer.ingest(op.clone());
    }
    let peer = MemStore::default();
    let logs = logs_for(&author, &[c]);

    let filtered = writer.view(HashSet::from([b2.hash]));
    sync_in_process(filtered.clone(), writer.clone(), peer.clone(), peer.clone(), logs.clone()).await.unwrap();
    let audit = peer.audit(&author, &c);
    assert_eq!(audit.withheld, vec![1]);
    assert!(audit.lost.is_empty() && audit.broken_links.is_empty());

    // Lost entry: drop seq 1 entirely on a second peer; audit says lost, not withheld.
    let lossy = MemStore::default();
    lossy.ingest(a1.clone());
    lossy.ingest(a3.clone());
    let lossy_audit = lossy.audit(&author, &c);
    assert_eq!(lossy_audit.lost, vec![1]);

    // Widening, plain height sync: peer reports height 2, writer has height 2, nothing moves.
    filtered.set_withheld(HashSet::new());
    let (_, (_, plain)) = sync_in_process(filtered.clone(), writer.clone(), peer.clone(), peer.clone(), logs.clone()).await.unwrap();
    let plain_filled = plain.iter().filter(|r| **r == Ingest::BodyFilled).count();

    // Widening with our store reporting the height of contiguous bodies (seq 0).
    let mut peer_bh = peer.clone();
    peer_bh.body_height = true;
    let (_, (_, widened)) = sync_in_process(filtered.clone(), writer.clone(), peer_bh.clone(), peer.clone(), logs).await.unwrap();
    let widened_filled = widened.iter().filter(|r| **r == Ingest::BodyFilled).count();
    assert!(peer.audit(&author, &c).withheld.is_empty());
    println!(
        "RESULT filtered withheld={:?} lost_case={:?} widening_plain_bodies={plain_filled} widening_body_height_bodies={widened_filled} widening_resent_ops={}",
        audit.withheld, lossy_audit.lost, widened.len()
    );
    assert_eq!(plain_filled, 0);
    assert_eq!(widened_filled, 1);
}

/// Key replacement: a new key keeps the node id but starts a new p2panda log.
#[test]
fn h_key_replacement() {
    let mut w = Writer::new(NODE);
    let c = chain_id(1);
    let old = w.write(c, &Entry::new(NODE, "t@1", b"s", b"1"));
    w.replace_key();
    let new = w.write(c, &Entry::new(NODE, "t@1", b"s", b"2"));
    let s = MemStore::default();
    s.ingest(old.clone());
    s.ingest(new.clone());
    assert_ne!(old.header.verifying_key, new.header.verifying_key);
    assert_eq!(new.header.seq_num, 0, "new key restarts the chain at 0");
    let node_of = |op: &AnyOperation| Entry::decode(op.body.as_ref().unwrap().as_bytes()).unwrap().node_id;
    assert_eq!(node_of(&old), node_of(&new));
    println!("RESULT key_replacement node_id_kept=true new_chain_seq={} same_p2panda_log=false", new.header.seq_num);
}

/// Trimming: p2panda's prune path accepts an entry with no predecessor on the
/// writer's own flag. A checkpoint signed by another node is not in the header.
#[test]
fn h_trim_checkpoint() {
    use p2panda_core::prune::validate_prunable_backlink;
    let key = SigningKey::generate();
    let c = chain_id(1);
    let body = Body::from_bytes(Entry::new(NODE, "t@1", b"s", b"v").encode());
    let h: Header<Ext> = Header::builder().body(body.as_bytes()).seq_num(9).backlink(Some(body.hash())).build(&key, Ext { chain: c });
    let with_flag = validate_prunable_backlink::<Header<Ext>>(None, &h, true).is_ok();
    let without = validate_prunable_backlink::<Header<Ext>>(None, &h, false).is_ok();
    println!("RESULT trim prune_flag_accepts_orphan={with_flag} no_flag_accepts_orphan={without}");
    assert!(with_flag && !without);
}
