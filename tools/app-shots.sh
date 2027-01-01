#!/usr/bin/env bash
# Drives `verne-app --shots <fixture>` on the X display in $DISPLAY (see `just app-shots`):
# for each `SHOT <name> <x> <y> <w> <h>` line the app prints, captures the window's area to
# <out>/<name>.png, then tells the app to go on. Only for the synthetic fixtures. Arguments
# after <out> go to the app (`--theme <id>`).
set -euo pipefail
fixture=$1
out=$2
shift 2
mkdir -p "$out"
coproc APP { ./target/release/verne-app --shots "$fixture" "$@"; }
pid=$APP_PID
shots=0
while IFS= read -r line <&"${APP[0]}"; do
    case $line in
    SHOT\ *)
        read -r _ name x y w h <<<"$line"
        import -display "$DISPLAY" -window root -crop "${w}x${h}+${x}+${y}" +repage "$out/$name.png"
        shots=$((shots + 1))
        echo ok >&"${APP[1]}"
        ;;
    *) echo "$line" ;;
    esac
done
status=0
wait "$pid" || status=$?
echo "$shots shots in $out (exit $status)"
exit "$status"
