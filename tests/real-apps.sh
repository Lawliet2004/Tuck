#!/bin/sh
# Install real, published apps and compare tuck's verdict with reality:
#   installed        -> the command must run
#                       (or tuck must have warned about the very library it lacks)
#   refused for libs -> forcing the install must give a command that fails
# Usage: real-apps.sh <tuck binary> <folder of installers>
# The folder holds apps.txt: one "<file> <command> <version argument>" per line.
set -u
tuck=$1 dir=$2
work=$(mktemp -d) || exit 1
trap 'rm -rf "$work"' EXIT

one() {
    file=$1 cmd=$2 arg=$3
    HOME=$work/$cmd; export HOME
    mkdir -p "$HOME" && cp "$dir/$file" "$HOME/" && cd "$HOME" || exit 1
    bin=$HOME/.local/bin/$cmd
    verdict=FAIL detail=
    if "$tuck" -y "./$file" >log 2>&1; then
        if [ -e "$file" ]; then detail="installer not deleted"
        # Into a file: a mounted AppImage's helper can outlive it and hold a pipe open.
        elif timeout 40 "$bin" "$arg" >out 2>&1 </dev/null; then
            out=$(cat out)
            verdict=ok detail=$(echo "$out" | grep . | head -n 1)
        elif out=$(cat out); lib=$(echo "$out" | sed -n 's/^\(.*: \)\{0,1\}\([^ :]*\.so[^ :]*\): cannot open shared object.*/\2/p' | head -n 1)
            [ -n "$lib" ] && grep "Warning.*libraries that aren't installed" log | grep -qF "$lib"
        then verdict=ok detail="does not run, and tuck warned why: $lib"
        else detail="installed, but does not run: $(echo "$out" | head -n 1)"
        fi
    elif [ ! -e "$file" ]; then detail="refused, but deleted the installer"
    elif grep -q "can't start on this system" log; then
        why=$(sed -n 2p log)
        "$tuck" -y --allow-missing-libs "./$file" >/dev/null 2>&1
        if "$bin" "$arg" >/dev/null 2>&1; then detail="wrongly refused:$why"
        else verdict=ok detail="correctly refused:$why"
        fi
    elif grep -q "this AppImage can't run here" log; then verdict=ok detail="refused: $(cut -d: -f3- log | head -n 1)"
    else detail=$(head -n 1 log)
    fi
    entry=$(ls "$HOME"/.local/share/applications/*.desktop 2>/dev/null)
    if [ -n "$entry" ]; then
        icon=$(sed -n 's/^Icon=//p' "$entry" | head -n 1)
        case $icon in /*) [ -s "$icon" ] && icon=yes || { icon=missing verdict=FAIL; } ;; *) icon=generic ;; esac
        detail="[menu, icon: $icon] $detail"
        if command -v desktop-file-validate >/dev/null && ! desktop-file-validate "$entry" >val 2>&1 && grep -q "error:" val; then
            verdict=FAIL detail="$(grep -m1 error: val)"
        fi
    fi
    id=$("$tuck" list --json | sed -n 's/^    "id": "\(.*\)",$/\1/p')
    if [ -n "$id" ]; then
        "$tuck" rm -y "$id" >/dev/null 2>&1 || { verdict=FAIL detail="$detail; removal failed"; }
        left=$(find "$HOME/.local/bin" "$HOME/.local/share/tuck/apps" "$HOME/.local/share/tuck/staging" "$HOME/.local/share/applications" -mindepth 1 ! -name mimeinfo.cache 2>/dev/null | head -n 3)
        [ -z "$left" ] || { verdict=FAIL detail="$detail; left behind: $left"; }
    fi
    printf '%-4s %-11s %s\n' "$verdict" "$cmd" "$(echo "$detail" | cut -c1-110)" >"$work/$cmd.result"
}

n=0
while read -r file cmd arg; do
    one "$file" "$cmd" "$arg" &
    n=$((n + 1)); [ $((n % 4)) -ne 0 ] || wait
done <"$dir/apps.txt"
wait
cat "$work"/*.result
[ "$(cat "$work"/*.result | wc -l)" -eq "$n" ] && ! grep -q '^FAIL' "$work"/*.result
