#!/usr/bin/env bash
# The browser build's plumbing check: serves target/web/site (`just web-build`) with a scratch
# file as the dump, opens `<url>?selftest` in headless Firefox (tools/web/drive.mjs; extra
# arguments go to it), prints the self-test's JSON and exits 0 only when it says ok.
set -euo pipefail
cd "$(dirname "$0")/../.."
site=target/web/site
if [ ! -f "$site/index.html" ] || [ ! -f "$site/app/verne-app_bg.wasm" ]; then
    echo "no site in $site: run just web-build first" >&2
    exit 1
fi
cargo build --quiet -p verne-cli --no-default-features --features web

scratch=$(mktemp -d)
pid=
cleanup() {
    if [ -n "$pid" ]; then
        kill "$pid" 2>/dev/null || true
        wait "$pid" 2>/dev/null || true
    fi
    rm -rf "$scratch"
}
trap cleanup EXIT
# The self-test opens no dump; the server only needs a file to serve.
printf 'JAVA PROFILE 1.0.2\0' >"$scratch/scratch.hprof"
./target/debug/verne serve "$scratch/scratch.hprof" --port 0 --site "$site" \
    >"$scratch/serve.out" 2>"$scratch/serve.err" &
pid=$!

url=
for _ in $(seq 100); do
    url=$(head -n 1 "$scratch/serve.out" | grep -o 'http://[^[:space:]]*' || true)
    [ -n "$url" ] && break
    if ! kill -0 "$pid" 2>/dev/null; then
        echo "verne serve exited:" >&2
        cat "$scratch/serve.err" >&2
        exit 1
    fi
    sleep 0.1
done
if [ -z "$url" ]; then
    echo "verne serve printed no URL" >&2
    exit 1
fi

status=0
node tools/web/drive.mjs "${url}?selftest" --timeout 20000 \
    --until 'window.__verne_selftest' --eval 'window.__verne_selftest' "$@" \
    >"$scratch/drive.out" || status=$?
grep -v '^EVAL ' "$scratch/drive.out" >&2 || true
json=$(sed -n 's/^EVAL //p' "$scratch/drive.out")
echo "$json"
if [ "$status" -ne 0 ]; then
    exit "$status"
fi
node -e 'let r; try { r = JSON.parse(process.argv[1]); } catch { process.exit(1); } process.exit(r.ok === true ? 0 : 1)' "$json"
