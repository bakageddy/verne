#!/usr/bin/env bash
# A screenshot of the browser app as Firefox draws it: serves target/web/site (`just web-build`)
# and <dump> when given (else a scratch file that is not opened), opens the site in a normal
# Firefox on a private Xvfb display (where Mesa's software Vulkan and GL give WebGPU and WebGL2),
# waits until the page says the app started and writes <out.png>. Other arguments go to
# tools/web/drive.mjs (e.g. --settle ms, --click x,y[,after_ms], --ff-log, --timeout ms).
# When VERNE_WEB_GL_ENV names a file, it is sourced for the driver and Firefox (the machine's
# Mesa paths).
# Without a dump the page gets `?nodump`, so the interface stays on the start screen.
# usage: shot.sh <out.png> [dump] [driver arguments]
set -euo pipefail
if [ "$#" -lt 1 ] || [[ "$1" == --* ]]; then
    echo "usage: shot.sh <out.png> [dump] [driver arguments]" >&2
    exit 2
fi
out=$(realpath -m "$1")
shift
dump=
if [ "$#" -gt 0 ] && [ -f "$1" ]; then
    dump=$(realpath "$1")
    shift
fi
if [ -n "${VERNE_WEB_GL_ENV:-}" ] && [ ! -f "$VERNE_WEB_GL_ENV" ]; then
    echo "VERNE_WEB_GL_ENV names no file: $VERNE_WEB_GL_ENV" >&2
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
    # Without a dump the server only needs a file to serve.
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
if [ -z "$dump" ]; then
    url="${url}?nodump"
fi

mkdir -p "$(dirname "$out")"
# Firefox's WebGPU is off by default on Linux (without it the app falls back to WebGL2).
prefs=(--pref dom.webgpu.enabled=true)
# `window.__started` is 1 once the app started, -1 when it failed to. The driver takes an
# option's first value, so the caller's --timeout and --settle come first and win.
status=0
# The GL environment is sourced inside the display, for the driver and Firefox only: its
# libraries can break the system's Xvfb.
env -u WAYLAND_DISPLAY xvfb-run -a -s "-screen 0 1600x1000x24" \
    bash -c 'if [ -n "${VERNE_WEB_GL_ENV:-}" ]; then source "$VERNE_WEB_GL_ENV"; fi; exec "$@"' shot \
    node tools/web/drive.mjs "$url" "${prefs[@]}" ${@+"$@"} --xvfb --timeout 120000 \
    --settle 1000 --until 'window.__started' --eval 'String(window.__started)' --shot "$out" \
    >"$scratch/drive.out" || status=$?
cat "$scratch/drive.out"
if [ "$status" -ne 0 ]; then
    exit "$status"
fi
if [ "$(sed -n 's/^EVAL //p' "$scratch/drive.out")" != 1 ]; then
    echo "the app did not start" >&2
    exit 1
fi
