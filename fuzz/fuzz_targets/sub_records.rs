#![no_main]

use libfuzzer_sys::{fuzz_mutator, fuzz_target, fuzzer_mutate};

fuzz_target!(|data: &[u8]| verne_fuzz_harness::check::sub_records(data));

fuzz_mutator!(|data: &mut [u8], size: usize, max_size: usize, seed: u32| {
    verne_fuzz_harness::mutate::libfuzzer(data, size, max_size, seed, fuzzer_mutate)
});
