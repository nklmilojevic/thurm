#!/bin/bash
# Optional argument is a Swift capture from the same OS, GPU and fonts.
set -euo pipefail
reference=${1:-}
if [[ -n $reference && $reference != /* ]]; then reference=$PWD/$reference; fi
cd "$(dirname "$0")"
export MTL_DEBUG_LAYER=1
unset THURM_RENDER_STRESS THURM_RENDER_BENCH THURM_PACK_BENCH DENSE
logs=$(mktemp -d)
trap 'rm -f "$logs"/{swift,rust}.{log,frames}; rmdir "$logs"' EXIT
frames() {
    awk -v mode="$1" '$1=="FRAME" && $2==mode && length($NF)==64 && $NF ~ /^[a-f0-9]+$/ {
        if (seen[$3]++) exit 1
        print $3, $NF
    }' "$2" | LC_ALL=C sort > "$logs/$1.frames"
    if [[ $(wc -l < "$logs/$1.frames") -lt 30 ]]; then
        echo "Missing $1 frames. Check the capture and Metal availability." >&2
        exit 1
    fi
}
swift test --filter RustRendererTests 2>&1 | tee "$logs/rust.log"
frames rust "$logs/rust.log"
if [[ -n $reference ]]; then
    frames swift "$reference"
    diff -u "$logs/swift.frames" "$logs/rust.frames"
    echo 'All reference frames match.'
fi
