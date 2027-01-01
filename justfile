# Every project task lives here. No shell scripts.

# Crates that must build for the browser (no threads, no mmap, 32-bit usize).
wasm_crates := "-p verne-hprof -p verne-store -p verne-graph -p verne-index -p verne-engine"

# List the available recipes.
default:
    @just --list

# Format all code.
fmt:
    cargo fmt --all

# Check formatting without changing files.
fmt-check:
    cargo fmt --all -- --check

# Lint with warnings as errors (not the desktop app: CI runners have no GUI libraries).
clippy:
    cargo clippy --workspace --exclude verne-app --all-targets -- -D warnings

# Run all tests (not the desktop app; see `app-check`).
test:
    cargo test --workspace --exclude verne-app

# Build the engine crates for wasm32 (single-threaded, no default features).
wasm-check:
    cargo build --target wasm32-unknown-unknown --no-default-features {{ wasm_crates }}

# Everything CI runs.
ci: fmt-check clippy test wasm-check

# Time the scan and pass 1 on a real dump (path from VERNE_SAMPLE_DUMP unless given).
bench-scan dump=env("VERNE_SAMPLE_DUMP"):
    cargo run --release -p verne-cli -- debug scan "{{ dump }}"

# Run the desktop app (optionally on a dump).
app *args:
    cargo run --release -p verne-app -- {{ args }}

# Lints and unit tests of the desktop app (needs the GUI libraries; not part of `ci`).
app-check:
    cargo clippy -p verne-app --all-targets -- -D warnings
    cargo test -p verne-app

# Scripted run of the desktop app on a dump: checks layout and data, prints JSON, about 5 to 15 s.
app-selfcheck dump:
    cargo run --release -p verne-app -- --selfcheck "{{ dump }}"

# The same for the object views (instances, object panel, path, navigation, threads).
app-selfcheck-views dump:
    cargo run --release -p verne-app -- --selfcheck-views "{{ dump }}"

# Build the fixture heap dumps (JDK 21) into target/fixtures and check them.
fixtures *args:
    java fixtures/Generate.java {{ args }}

# Compare verne's dominators, retained sizes, classes and array sizes with MAT's index files
# next to the dump (`<dump>.domIn.index` and friends). Prints counts only.
mat-check dump=env("VERNE_SAMPLE_DUMP") *args:
    cargo run --release --manifest-path tools/mat-check/Cargo.toml -- "{{ dump }}" {{ args }}

# Lints and unit tests of the MAT cross-check tool (its own workspace, not part of `ci`).
mat-check-test:
    cargo clippy --manifest-path tools/mat-check/Cargo.toml --all-targets -- -D warnings
    cargo test --manifest-path tools/mat-check/Cargo.toml

# Fuzzing. Needs a nightly toolchain and cargo-fuzz (`rustup toolchain install nightly
# --profile minimal`, `cargo install cargo-fuzz`); `fuzz-test` needs neither. Targets: records,
# sub_records, walker, front, index. Corpora and crashes go to fuzz/corpus and fuzz/artifacts.

# Write the seed dumps (made with the testkit builder) into fuzz/corpus/<target>/.
fuzz-seeds:
    cargo run --quiet --release --manifest-path fuzz/Cargo.toml -p verne-fuzz-harness --bin seeds -- fuzz/corpus

# Fuzz one target for `seconds` (one job; extra libFuzzer flags after, e.g. `-jobs=2 -workers=2`).
# Inputs up to 64 KiB, 2 GiB RSS, no single allocation over 512 MiB, 10 s per input.
fuzz target seconds="300" *flags: fuzz-seeds
    cargo +nightly fuzz run {{ target }} fuzz/corpus/{{ target }} -- -max_total_time={{ seconds }} -max_len=65536 -rss_limit_mb=2048 -malloc_limit_mb=512 -timeout=10 -print_final_stats=1 {{ flags }}

# Every target for `seconds` each, one after another: the repeatable smoke run.
fuzz-smoke seconds="30": fuzz-seeds
    just fuzz records {{ seconds }}
    just fuzz sub_records {{ seconds }}
    just fuzz walker {{ seconds }}
    just fuzz front {{ seconds }}
    just fuzz index {{ seconds }}

# Replay one input (a crash from fuzz/artifacts, say) through a target.
fuzz-replay target input:
    cargo +nightly fuzz run {{ target }} {{ input }} -- -rss_limit_mb=2048 -malloc_limit_mb=512 -timeout=10

# The same checks without libFuzzer, on stable: the seeds and seeded mutants of them
# (VERNE_FUZZ_ITERS mutants per seed, VERNE_FUZZ_SEED for the generator).
fuzz-test:
    cargo test --release --manifest-path fuzz/Cargo.toml -p verne-fuzz-harness
