#!/usr/bin/env bash
# The browser build's self-test: serves target/web/site (`just web-build`) and opens it in
# headless Firefox (tools/web/drive.mjs; other arguments go to it), prints the self-test's JSON
# and exits 0 only when it says ok.
#   selftest.sh                  the plumbing check (a scratch file is served, not opened)
#   selftest.sh <dump>           serves <dump>; the page opens it by URL
#   selftest.sh <dump> --picked  serves <dump>; the page opens it as a file the user picked
# usage: selftest.sh [dump] [--picked] [driver arguments]
set -euo pipefail
dump=
picked=
rest=()
for arg in "$@"; do
    case "$arg" in
        --picked) picked=1 ;;
        *)
            if [ -z "$dump" ] && [ "${#rest[@]}" -eq 0 ] && [ -f "$arg" ]; then
                dump=$(realpath "$arg")
            else
                rest+=("$arg")
            fi
            ;;
    esac
done
if [ -n "$picked" ] && [ -z "$dump" ]; then
    echo "--picked needs a dump" >&2
    exit 2
fi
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
if [ -n "$dump" ]; then
    served=$dump
else
    # The plumbing check opens no dump; the server only needs a file to serve.
    served=$scratch/scratch.hprof
    printf 'JAVA PROFILE 1.0.2\0' >"$served"
fi
./target/debug/verne serve "$served" --port 0 --site "$site" \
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

if [ -n "$picked" ]; then
    drive=("${url}?selftest=picked" --timeout 300000 --set-file "$dump")
elif [ -n "$dump" ]; then
    drive=("${url}?selftest" --timeout 300000)
else
    drive=("${url}?selftest=plumbing" --timeout 20000)
fi
status=0
node tools/web/drive.mjs "${drive[@]}" \
    --until 'window.__verne_selftest' --eval 'window.__verne_selftest' ${rest[@]+"${rest[@]}"} \
    >"$scratch/drive.out" || status=$?
grep -v '^EVAL ' "$scratch/drive.out" >&2 || true
json=$(sed -n 's/^EVAL //p' "$scratch/drive.out")
echo "$json"
if [ "$status" -ne 0 ]; then
    exit "$status"
fi
node -e 'let r; try { r = JSON.parse(process.argv[1]); } catch { process.exit(1); } process.exit(r.ok === true ? 0 : 1)' "$json"
