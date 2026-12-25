//! Microbenchmark: one connection lookup, by key type.
//!
//!     cargo run --release -p server --example cid_lookup
//!
//! Isolated numbers. The effect on the server is measured by bench/campaign.py.

use rand::{Rng, SeedableRng, rngs::StdRng};
use rustc_hash::FxHashMap;
use server::cid::Cid;
use std::hash::Hash;
use std::hint::black_box;
use std::time::Instant;

const CONNECTIONS: usize = 10_000;
const LOOKUPS: usize = 5_000_000;

fn measure<K: Hash + Eq>(name: &str, ids: &[[u8; 20]], key: impl Fn(&[u8]) -> K) {
    let map: FxHashMap<K, usize> = ids.iter().enumerate().map(|(i, id)| (key(id), i)).collect();
    let mut best = f64::MAX;
    for _ in 0..5 {
        let start = Instant::now();
        for i in 0..LOOKUPS {
            // A stride visits the ids in an order caches cannot predict.
            let id = &ids[i.wrapping_mul(7_919) % ids.len()];
            black_box(map.get(&key(black_box(id))));
        }
        best = best.min(start.elapsed().as_nanos() as f64 / LOOKUPS as f64);
    }
    println!("{name:<10} {best:>6.1} ns per lookup");
}

fn main() {
    let mut rng = StdRng::seed_from_u64(1);
    let ids: Vec<[u8; 20]> = (0..CONNECTIONS).map(|_| rng.r#gen()).collect();
    measure("Vec<u8>", &ids, |id| id.to_vec());
    measure("Cid", &ids, |id| Cid::new(id).unwrap());
}
