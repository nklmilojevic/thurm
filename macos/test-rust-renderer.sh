#!/bin/bash
# Compare both renderers on the same GPU, OS and fonts in separate processes.
set -euo pipefail
cd "$(dirname "$0")"
export THURM_RUST_RENDERER=1 MTL_DEBUG_LAYER=1
unset THURM_RENDER_STRESS THURM_RENDER_BENCH THURM_PACK_BENCH DENSE
logs=$(mktemp -d)
trap 'rm -f "$logs"/{swift,rust}.{log,frames}; rmdir "$logs"' EXIT
run_frames() {
    local mode=$1
    shift
    THURM_RENDERER="$mode" swift test "$@" --filter RustRendererTests 2>&1 | tee "$logs/$mode.log"
    awk -v mode="$mode" '$1=="FRAME" && $2==mode && length($NF)==64 {print $3, $NF}' \
        "$logs/$mode.log" | LC_ALL=C sort -u > "$logs/$mode.frames"
    if [[ $(wc -l < "$logs/$mode.frames") -lt 26 ]]; then
        echo "Missing $mode reference frames. Check Metal and the build flag." >&2
        exit 1
    fi
}
run_frames swift
run_frames rust --skip-build
diff -u "$logs/swift.frames" "$logs/rust.frames"
echo 'All reference frames match.'
