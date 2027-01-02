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

# What `clippy` and `test` cover: everything but the desktop app (CI runners have no GUI
# libraries; see `app-check`) and SQL (DataFusion takes minutes to build; see `sql-check`).
# The CLI is built without its default `sql` feature, separately.
no_sql := "--workspace --exclude verne-app --exclude verne-sql --exclude verne-cli"

# Lint with warnings as errors (not the desktop app, not SQL).
clippy:
    cargo clippy {{ no_sql }} --all-targets -- -D warnings
    cargo clippy -p verne-cli --no-default-features --all-targets -- -D warnings

# Run all tests (not the desktop app, not SQL).
test:
    cargo test {{ no_sql }}
    cargo test -p verne-cli --no-default-features

# Lints and tests of SQL: verne-sql and the CLI with its default `sql` feature (builds
# DataFusion; not part of `ci`).
sql-check:
    cargo clippy -p verne-sql -p verne-cli --all-targets -- -D warnings
    cargo test -p verne-sql -p verne-cli

# Lints and tests of `verne serve`: the CLI with its `web` feature (not part of `ci`).
serve-check:
    cargo clippy -p verne-cli --no-default-features --features web --all-targets -- -D warnings
    cargo test -p verne-cli --no-default-features --features web --test serve

# SQL questions on the fixture dumps (run `just fixtures` first).
sql-fixtures:
    cargo test -p verne-sql --release --test fixtures -- --ignored

# Build the engine crates for wasm32 (single-threaded, no default features).
wasm-check:
    cargo build --target wasm32-unknown-unknown --no-default-features {{ wasm_crates }}

# The browser build's flags: getrandom (under DataFusion) takes its random numbers from the
# Web Crypto API.
web_rustflags := '--cfg getrandom_backend="wasm_js"'

# Lint the desktop app for wasm32 (the browser build, with SQL in the worker).
web-check:
    RUSTFLAGS='{{ web_rustflags }}' cargo clippy -p verne-app --no-default-features --features sql --target wasm32-unknown-unknown -- -D warnings

# Build the browser site into target/web/site (app, glue, page, worker, the kit's icons).
web-build:
    RUSTFLAGS='{{ web_rustflags }}' cargo build --release -p verne-app --no-default-features --features sql --target wasm32-unknown-unknown
    wasm-bindgen --target web --no-typescript --out-dir target/web/site/app target/wasm32-unknown-unknown/release/verne-app.wasm
    cp crates/verne-app/web/index.html crates/verne-app/web/worker.js target/web/site/
    rm -rf target/web/site/assets
    cp -r "$(cargo metadata --format-version 1 | node -e 'let s = ""; process.stdin.on("data", (c) => (s += c)).on("end", () => console.log(require("path").dirname(JSON.parse(s).packages.find((p) => p.name === "gpui-kit-assets").manifest_path)))')/assets" target/web/site/assets

# Check the site's page, worker and codec in headless Firefox (after `web-build`; prints JSON);
# with `<dump>` the page opens that dump by URL, with `<dump> --picked` as a picked file.
web-selftest *args:
    bash tools/web/selftest.sh {{ args }}

# Screenshot the browser app as Firefox draws it on a private Xvfb display (after `web-build`).
web-shot out dump="":
    bash tools/web/shot.sh "{{ out }}" {{ if dump == "" { "" } else { quote(dump) } }}

# Everything CI runs on every platform (`sql-check` runs on Ubuntu as its own job).
ci: fmt-check clippy test wasm-check

# Time the scan and pass 1 on a real dump (path from VERNE_SAMPLE_DUMP unless given).
bench-scan dump=env("VERNE_SAMPLE_DUMP"):
    cargo run --release -p verne-cli -- debug scan "{{ dump }}"

# MALLOC_ARENA_MAX below: glibc otherwise keeps what the parallel queries free in per-thread
# arenas (588 MB against 191 MB of anonymous memory after every view on a 46-million-object
# dump; queries are not slower). Ignored off glibc.

# Run the desktop app (optionally on a dump).
app *args:
    MALLOC_ARENA_MAX="${MALLOC_ARENA_MAX:-2}" cargo run --release -p verne-app -- {{ args }}

# Lints and unit tests of the desktop app (needs the GUI libraries; not part of `ci`).
app-check:
    cargo clippy -p verne-app --all-targets -- -D warnings
    cargo test -p verne-app

# Scripted run of the desktop app on a dump: checks layout and data, prints JSON, about 5 to 15 s.
app-selfcheck dump:
    cargo run --release -p verne-app -- --selfcheck "{{ dump }}"

# The same for the object views (instances, object panel, path, fields, navigation, threads).
app-selfcheck-views dump:
    cargo run --release -p verne-app -- --selfcheck-views "{{ dump }}"

# The error screens on a fixture (locked index, truncated copy, dump changed while indexed).
# Writes scratch indexes under VERNE_INDEX_DIR (default target/selfcheck-index) and removes them.
app-selfcheck-errors fixture:
    VERNE_INDEX_DIR="${VERNE_INDEX_DIR:-{{ justfile_directory() }}/target/selfcheck-index}" cargo run --release -p verne-app -- --selfcheck-errors "{{ fixture }}"

# The self-check on a private X display (Xvfb, software Vulkan): never on the desktop, never
# the real clipboard. Frame timings there are not representative of a GPU. `limit` raises the
# 19 s limit (seconds), honoured only without Wayland. Extra flags (e.g. --in-memory) after.
app-selfcheck-private dump limit="19" *flags:
    cargo build --release -p verne-app
    env -u WAYLAND_DISPLAY VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json VERNE_APP_FIRST_FRAME_TIMEOUT_MS=15000 VERNE_APP_SELFCHECK_LIMIT_S={{ limit }} xvfb-run -a -s "-screen 0 1600x1000x24" ./target/release/verne-app --selfcheck "{{ dump }}" {{ flags }}

# The object views' self-check on the private X display.
app-selfcheck-private-views dump limit="19" *flags:
    cargo build --release -p verne-app
    env -u WAYLAND_DISPLAY VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json VERNE_APP_FIRST_FRAME_TIMEOUT_MS=15000 VERNE_APP_SELFCHECK_LIMIT_S={{ limit }} xvfb-run -a -s "-screen 0 1600x1000x24" ./target/release/verne-app --selfcheck-views "{{ dump }}" {{ flags }}

# The tables' self-check with a baseline on the private X display: the comparison views too.
app-selfcheck-private-compare baseline dump limit="60" *flags:
    cargo build --release -p verne-app
    env -u WAYLAND_DISPLAY VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json VERNE_APP_FIRST_FRAME_TIMEOUT_MS=15000 VERNE_APP_SELFCHECK_LIMIT_S={{ limit }} VERNE_APP_SELFCHECK_BASELINE="{{ baseline }}" xvfb-run -a -s "-screen 0 1600x1000x24" ./target/release/verne-app --selfcheck "{{ dump }}" {{ flags }}

# The error screens' self-check on the private X display.
app-selfcheck-private-errors fixture:
    cargo build --release -p verne-app
    env -u WAYLAND_DISPLAY VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json VERNE_APP_FIRST_FRAME_TIMEOUT_MS=15000 VERNE_INDEX_DIR="${VERNE_INDEX_DIR:-{{ justfile_directory() }}/target/selfcheck-index}" xvfb-run -a -s "-screen 0 1600x1000x24" ./target/release/verne-app --selfcheck-errors "{{ fixture }}"

# Screenshots of every view and state, both themes, on fixture g1 on the private X display:
# one PNG per stop in target/shots/. The app prints `SHOT <name> <x> <y> <w> <h>` at each stop
# and waits for a line on stdin before going on; this script captures the window then.
# With `baseline` (the fixture pair's g1, for example) the comparison views get stops too.
app-shots fixture=(env("VERNE_FIXTURES", justfile_directory() / "target/fixtures") / "graph-g1.hprof") baseline="":
    cargo build --release -p verne-app
    env -u WAYLAND_DISPLAY VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json VERNE_APP_FIRST_FRAME_TIMEOUT_MS=15000 VERNE_APP_SELFCHECK_LIMIT_S=120 VERNE_APP_SELFCHECK_BASELINE="{{ baseline }}" VERNE_INDEX_DIR="${VERNE_INDEX_DIR:-{{ justfile_directory() }}/target/shots-index}" xvfb-run -a -s "-screen 0 1600x1000x24" bash tools/app-shots.sh "{{ fixture }}" target/shots

# The screenshot tour in each theme named (all of them by default), one folder per theme in
# target/shots-themes/<id>/.
app-shots-themes fixture=(env("VERNE_FIXTURES", justfile_directory() / "target/fixtures") / "graph-g1.hprof") themes="gruvbox-dark gruvbox-light github-dark github-light everforest-dark everforest-light one-dark one-light rose-pine rose-pine-moon rose-pine-dawn classic classic-tomorrow":
    cargo build --release -p verne-app
    for t in {{ themes }}; do env -u WAYLAND_DISPLAY VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json VERNE_APP_FIRST_FRAME_TIMEOUT_MS=15000 VERNE_APP_SELFCHECK_LIMIT_S=120 VERNE_INDEX_DIR="${VERNE_INDEX_DIR:-{{ justfile_directory() }}/target/shots-index}" xvfb-run -a -s "-screen 0 1600x1000x24" bash tools/app-shots.sh "{{ fixture }}" "target/shots-themes/$t" --theme "$t" || exit 1; done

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
