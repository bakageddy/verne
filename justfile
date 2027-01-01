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

# Lint with warnings as errors.
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Run all tests.
test:
    cargo test --workspace

# Build the engine crates for wasm32 (single-threaded, no default features).
wasm-check:
    cargo build --target wasm32-unknown-unknown --no-default-features {{ wasm_crates }}

# Everything CI runs.
ci: fmt-check clippy test wasm-check

# Time the scan and pass 1 on a real dump (path from VERNE_SAMPLE_DUMP unless given).
bench-scan dump=env("VERNE_SAMPLE_DUMP"):
    cargo run --release -p verne-cli -- debug scan "{{ dump }}"

# Build the fixture heap dumps (JDK 21) into target/fixtures and check them.
fixtures *args:
    java fixtures/Generate.java {{ args }}

# Compare verne's dominators, retained sizes, classes and array sizes with MAT's index files
# next to the dump (`<dump>.domIn.index` and friends). Prints counts only.
mat-check dump=env("VERNE_SAMPLE_DUMP"):
    cargo run --release --manifest-path tools/mat-check/Cargo.toml -- "{{ dump }}"

# Lints and unit tests of the MAT cross-check tool (its own workspace, not part of `ci`).
mat-check-test:
    cargo clippy --manifest-path tools/mat-check/Cargo.toml --all-targets -- -D warnings
    cargo test --manifest-path tools/mat-check/Cargo.toml
