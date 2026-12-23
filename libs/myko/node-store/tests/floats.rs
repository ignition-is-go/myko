//! A finite double reads back from the journal bit for bit.
#![allow(clippy::unwrap_used, clippy::panic, clippy::arithmetic_side_effects)]

mod common;

use std::sync::Arc;

use myko_node_store::NodeStore;
use myko_server::MykoServer;

mod floats {
    use myko::prelude::*;

    #[myko_item]
    pub struct StoreFloats {
        pub values: Vec<f64>,
        pub single: f32,
        pub perhaps: Option<f64>,
    }
}
use floats::{StoreFloats, StoreFloatsId};

const ROWS: u64 = 220;
const IN_A_ROW: usize = 1000;

struct Bits(u64);

impl Bits {
    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A finite double: any bits on even rows, and in [0, 1) on odd ones,
    /// where most are printed with 16 or 17 digits.
    fn double(&mut self, row: u64) -> f64 {
        loop {
            let bits = self.next();
            let value = if row.is_multiple_of(2) {
                f64::from_bits(bits)
            } else {
                f64::from_bits((bits >> 12) | 1.0_f64.to_bits()) - 1.0
            };
            if value.is_finite() {
                return value;
            }
        }
    }
}

fn start(folder: &std::path::Path) -> (Arc<NodeStore>, MykoServer) {
    let store = Arc::new(NodeStore::open(folder).unwrap());
    let server = MykoServer::builder().with_store(store.clone()).build();
    server.load_store().unwrap();
    (store, server)
}

fn row(id: &str, values: Vec<f64>) -> StoreFloats {
    StoreFloats {
        id: id.into(),
        single: values.iter().fold(0.1, |_, value| {
            // A single-precision value of the same sign and rough size.
            let text = format!("{value:e}");
            text.parse::<f32>()
                .ok()
                .filter(|value| value.is_finite())
                .unwrap_or(0.1)
        }),
        values,
        perhaps: None,
    }
}

fn read(server: &MykoServer, id: &str) -> Option<Arc<StoreFloats>> {
    server
        .ctx()
        .entity_snapshot::<StoreFloats>(&StoreFloatsId::from(Arc::<str>::from(id)))
}

#[test]
fn every_finite_double_reads_back_bit_for_bit() {
    let folder = common::folder("floats");
    let mut bits = Bits(0x9E37_79B9_7F4A_7C15);
    let mut rows: Vec<StoreFloats> = (0..ROWS)
        .map(|number| {
            let values = (0..IN_A_ROW).map(|_| bits.double(number)).collect();
            row(&format!("row-{number}"), values)
        })
        .collect();
    let edges = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        0.1,
        1.0 / 3.0,
        f64::MIN,
        f64::MAX,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        // The smallest and the largest subnormal.
        f64::from_bits(1),
        f64::from_bits(0x000F_FFFF_FFFF_FFFF),
        f64::EPSILON,
        1.0 + f64::EPSILON,
        1.0 - f64::EPSILON / 2.0,
        9_007_199_254_740_991.0,
        9_007_199_254_740_992.0,
        9_007_199_254_740_994.0,
        1e15,
        1e16,
        1e17,
        1e21,
        1e22,
        1e23,
        5e-324,
        1.797_693_134_862_315_7e308,
    ];
    rows.push(row("edges", edges.to_vec()));

    let (store, server) = start(&folder);
    for row in &rows {
        server.ctx().set(row).unwrap();
    }
    drop(server);
    store.close().unwrap();
    drop(store);

    let (store, server) = start(&folder);
    let (mut compared, mut changed) = (0, 0);
    for written in &rows {
        let held = read(&server, &written.id).unwrap();
        assert_eq!(held.values.len(), written.values.len());
        for (held, written) in held.values.iter().zip(&written.values) {
            compared += 1;
            changed += usize::from(held.to_bits() != written.to_bits());
        }
        assert_eq!(held.single.to_bits(), written.single.to_bits());
    }
    assert!(compared >= 200_000);
    assert_eq!(changed, 0, "of {compared} doubles");
    drop(server);
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&folder).unwrap();
}

/// JSON has no NaN and no infinity. Each is stored as `null`.
#[test]
fn a_nan_or_an_infinity_is_stored_as_null() {
    let folder = common::folder("not-finite");
    let (store, server) = start(&folder);
    for (id, value) in [("nan", f64::NAN), ("infinity", f64::INFINITY)] {
        let mut optional = row(&format!("{id}-optional"), vec![1.0]);
        optional.perhaps = Some(value);
        server.ctx().set(&optional).unwrap();
        server.ctx().set(&row(id, vec![value])).unwrap();
    }
    drop(server);
    store.close().unwrap();
    drop(store);

    let (store, server) = start(&folder);
    for id in ["nan", "infinity"] {
        assert_eq!(
            read(&server, &format!("{id}-optional")).unwrap().perhaps,
            None
        );
        assert!(read(&server, id).is_none(), "a null read as an f64");
    }
    let undecodable = store.status().unwrap().undecodable;
    assert_eq!(undecodable.values().copied().collect::<Vec<_>>(), [2]);
    drop(server);
    store.close().unwrap();
    drop(store);
    std::fs::remove_dir_all(&folder).unwrap();
}
