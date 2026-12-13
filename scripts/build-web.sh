#!/usr/bin/env bash
# Builds the browser client (specs/web.md) into tailnet/internal/web/dist, which thurm-tailnet
# embeds: the wasm session (thurm-web, size-optimized), the lazy-loaded Iroh browser transport
# (thurm-web-iroh, fetched only on #iroh= URLs), their JS bindings, and the page.
#
# Requirements:
# - wasm-bindgen-cli (pinned to match thurm-web), wasm-opt (binaryen), and bun (in devShell)
# - A clang capable of `--target=wasm32-unknown-unknown` (for `ring` inside thurm-web-iroh;
#   auto-detects /usr/bin/clang on macOS or `clang` on Linux, override via CC_wasm32_unknown_unknown)
# - Set THURM_WEB_SKIP_IROH=1 to build only the core WebSocket bundle without the lazy Iroh chunk
# - Set THURM_WEB_BUDGET_KIB to fail the build above that many KiB (brotli) for the core bundle.
set -euo pipefail
cd "$(dirname "$0")/.."

CARGO_PROFILE_RELEASE_OPT_LEVEL=s cargo build -p thurm-web --target wasm32-unknown-unknown --release --locked
wasm-bindgen --target web --out-dir web/pkg --out-name thurm_web \
    target/wasm32-unknown-unknown/release/thurm_web.wasm
wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
    --enable-mutable-globals --enable-reference-types --enable-multivalue --enable-simd \
    -o web/pkg/thurm_web_bg.wasm web/pkg/thurm_web_bg.wasm

if [ "${THURM_WEB_SKIP_IROH:-0}" != "1" ]; then
    # `ring`'s C sources need a clang that accepts `--target=wasm32-unknown-unknown` without
    # macOS-specific wrapper flags from Nix's darwin cc-wrapper.
    if [ -z "${CC_wasm32_unknown_unknown:-}" ]; then
        if [ "$(uname -s)" = "Darwin" ] && [ -x /usr/bin/clang ]; then
            export CC_wasm32_unknown_unknown=/usr/bin/clang
        elif command -v clang >/dev/null 2>&1; then
            export CC_wasm32_unknown_unknown="$(command -v clang)"
        fi
    fi
    IROH_RUSTFLAGS="${RUSTFLAGS:+${RUSTFLAGS} }--cfg getrandom_backend=\"wasm_js\""
    RUSTFLAGS="$IROH_RUSTFLAGS" CARGO_PROFILE_RELEASE_OPT_LEVEL=s \
        cargo build -p thurm-web-iroh --target wasm32-unknown-unknown --release --locked
    wasm-bindgen --target web --out-dir web/pkg-iroh --out-name thurm_web_iroh \
        target/wasm32-unknown-unknown/release/thurm_web_iroh.wasm
    wasm-opt -Oz --enable-bulk-memory --enable-nontrapping-float-to-int --enable-sign-ext \
        --enable-mutable-globals --enable-reference-types --enable-multivalue --enable-simd \
        -o web/pkg-iroh/thurm_web_iroh_bg.wasm web/pkg-iroh/thurm_web_iroh_bg.wasm
else
    rm -rf web/pkg-iroh
fi

cd web
bun install --frozen-lockfile
bun build.ts
