# Apple terminal renderer

Both Apple apps require the native Rust renderer. For rollback install the
previous application build. The daemon protocol and session storage are unchanged.

## Reproduce on macOS

From the repository root on an Apple Silicon Mac with Xcode and Metal, run

```sh
cargo build --locked --release -p thurm-ffi --target aarch64-apple-darwin
export THURM_LIB_DIR="$PWD/target/aarch64-apple-darwin/release"
macos/test-rust-renderer.sh
MTL_DEBUG_LAYER=1 cargo test --locked -p thurm-render
```

The script checks the Rust fixtures. Pass a saved Swift test log as its
first argument to compare all frame hashes. Capture the reference with the
previous build on the same OS, GPU and fonts. Missing or duplicate labels
and pixel differences fail comparison.

For iOS, rebuild the core framework with all the headers in this crate's
include directory exposed by CThurm after thurm.h. Run RustRendererTests
on each simulator and compare with a Swift capture from that simulator.

## Frame ownership

Swift captures the grid. Rust plans shifts and dirty rows against the
previous metadata before Swift moves any cached entries. The last dirty bit
represents all rows from 63 onward. Swift passes changed rows through rows.h.
The input cells, UTF-8 clusters, metrics and colors are borrowed for one
call. Keep the row handle on one render thread. Rust shapes and rasterizes
text, manages atlas epochs and builds immutable batches of quads.

On a cacheable row, thurm_rows_take transfers the three vectors to an
independent batch. Its slice pointers stay live until thurm_batch_free.
Shifting a cached row retains the owner. The host keeps the owners alive
while thurm_pack_rows translates positions directly into the Metal buffer.
For a partial scroll band a row can appear in both the regular and clipped
draws. Each layer group has three validated ranges. Fractional, peek and
exposed edge rows retain their pixel rounding at their final coordinates.
Offsets and capacity are measured in 64-byte quads. Swift fills the gaps
with selection, cursor, images and other overlays in paint order. The GPU
only needs the packed buffer after the call. Local echo and mixed frames can
use the staged path. A render thread can keep one spare batch containing
at most 1,024 quad slots (64 KiB) across all three vectors. Clearing the
cache drops that spare. Rust computes cursor strips, dim and bell layers.
Rust scans ordinary and peek-row selections, builds edge and dominant
padding quads, and positions command rails, badges and fold summaries.
Swift supplies the dominant color and formatted labels. Rust shapes label
glyphs, collects band selection and copy pulse spans, plans clipped draws
and selects resize passes. Rust
applies sorted local echo edits to a private copy of one row. Swift removes
the affected grapheme clusters using the returned mask.

A busy three-buffer ring requests another frame. A cancelled acquisition must be finished with a null command buffer.
Completion blocks capture only the shared slot flags.

Rust combines pending shifts and dirty masks between draws. Swift retains
texture ownership, pinning and cache invalidation.
Rust plans admission and eviction against pending reservations, protecting textures used in the current
draw. It uploads textures, downsamples bands and determines when the
renderer needs another frame. A draw consumes pending work and collects new requests. An
immediate redraw takes priority over an allocation retry. Repeated failures
back off from 250 ms to four seconds. A successful draw clears the backoff.
Swift owns the display link and wake timer, supplies the monotonic clock and
shader sources, and manages the window, transactions and input.
The Apple build links the renderer through thurm-ffi. The existing thurm.h
contract stays intact.

## Reconnect a test pane on macOS

Use an isolated daemon listening on a Unix socket in a private temporary
directory under `$TMPDIR`. Have a pane print `THURM_LIVE_RENDER` and keep the process running
with a stable screen. Set `THURM_RENDER_TEST_SOCKET` to that absolute socket
path and `THURM_RENDER_TEST_PANE` to the pane ID. From macos, run

```sh
swift test --filter RendererReconnectTests/testLivePane
```

Repeat with the previous Swift test bundle and again with this build.
The three live frame hashes should match. This checks separate client
connections to a surviving pane. It does not switch a running window in place.

On a simulator the same test accepts a host daemon socket below
`/private/tmp` in a private directory owned by the test user. Supply the
socket and pane through the test plan environment. Use a fresh simulator
and a disposable pane. Compare live hashes before and after reinstalling
the client on that simulator. Test builds for physical iOS devices omit
this local socket fixture.

## Release checks

Before distributing, exercise macOS live resize, input, accessibility,
display changes and sleep/wake alongside sustained frame-time and memory
checks. On physical iPhone and iPad cover rotation, external keyboards,
backgrounding, memory pressure and surface recreation. Test rollback with
a persistent daemon session on each platform. Retain the previous build for rollback
if any frame differs, resources grow without bound or latency regresses.

For a local timing sample, use an optimized test build and set
`THURM_RENDER_BENCH=1` for RustRendererTests/testDrawLatency. Disable Metal
validation for timing. Alternate process order and compare the distributions
for DENSE=0 (one row), 1 (fresh rows) and 2 (three repeating screens).
The test serializes through GPU completion. It excludes fixture generation
and readback and does not measure input-to-display latency or energy.

## Compare direct and staged packing

Use optimized test builds with DEBUG test hooks enabled. Run
RustRendererTests/testPackingLatency with THURM_PACK_BENCH=1 and Metal
validation off. The Rust process alternates direct and staged draws in six
pairs per workload. Each trial times 100 frames after warmup. The test
checks the actual packing mode and compares final pixels across the pair.
Use an archived Swift build for the reference process.

PACK records contain the trial, workload, mode, metric and p50/p95/p99 in
milliseconds. The draw metric ends when the host draw call returns. It may
include driver waits. The wall metric includes waiting for GPU completion,
and gpu comes from the command buffer timestamps. Compare the metrics
separately because the CPU and GPU can overlap.

## Sustained draws

Run RustRendererTests/testSustainedRendering with THURM_RENDER_STRESS=1
in an optimized build with DEBUG test hooks. It samples the process and
Metal allocations every 1,000 frames for 12,000 draws, including periodic
cache resets. STRESS records contain the renderer, frame, process footprint
and Metal allocation in bytes, raw task energy counter (zero if unavailable),
process CPU seconds, elapsed seconds, cumulative draws over 8.33 ms and
thermal state. The two memory readings can overlap. The budget counter
measures serialized draws, not dropped display frames. The energy counter
does not measure battery life.
