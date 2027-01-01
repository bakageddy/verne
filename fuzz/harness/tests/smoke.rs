//! Deterministic stand-in for the fuzzers: every check on every seed, then on seeded
//! mutations of the seeds (structure-aware and byte-level). `VERNE_FUZZ_ITERS` sets the number
//! of mutants per seed (default 200), `VERNE_FUZZ_SEED` the generator seed.

use verne_fuzz_harness::{check, mutate, rng::Rng, seeds};

type Check = fn(&[u8]);

const CHECKS: &[(&str, Check)] = &[
    ("records", check::records),
    ("sub_records", check::sub_records),
    ("walker", check::walker),
    ("front", check::front),
    ("index", check::index),
];

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
fn seeds_pass_every_check() {
    for (name, data) in seeds::all() {
        for (target, f) in CHECKS {
            eprintln!("{target} {name}");
            f(&data);
        }
        assert!(
            verne_fuzz_harness::layout::layout(&data).id_size.is_some(),
            "{name} is not a dump"
        );
        // Every seed is a valid dump, so the targets see the whole pipeline on it.
        let src = verne_store::MemorySource::new(data.clone());
        let s = verne_index::scan(&src).expect(&name);
        verne_index::build_index(&src, &s, &verne_index::IndexOptions::default(), &mut |_| {})
            .unwrap_or_else(|e| panic!("{name}: {e}"));
    }
}

#[test]
fn seeded_mutants_pass_every_check() {
    let iters = env("VERNE_FUZZ_ITERS", 200);
    let mut rng = Rng::new(env("VERNE_FUZZ_SEED", 1));
    for (name, seed) in seeds::all() {
        for i in 0..iters {
            let mut data = seed.clone();
            for _ in 0..1 + rng.below(4) {
                if rng.chance(4) || !mutate::mutate(&mut data, 1 << 20, &mut rng) {
                    mutate::bytes(&mut data, &mut rng);
                }
            }
            for (target, f) in CHECKS {
                let r = std::panic::catch_unwind(|| f(&data));
                assert!(
                    r.is_ok(),
                    "{target} failed on mutant {i} of {name}: {:02x?}",
                    data
                );
            }
        }
    }
}
