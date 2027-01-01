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

Each pane's Swift `GridSnapshot` owns a Rust `thurm_grid_cache`. The panes can
share a font shaper and glyph atlas. Keep both handles on one render thread.

1. Call `thurm_grid_record` for every snapshot, even if no draw is due. It
   returns the cluster mask for this snapshot and accumulates shifts and
   dirty rows for the next draw. Bit 63 covers all rows from 63 onward.
2. Call `thurm_grid_begin` with the style, palette, effects and scroll band.
   Rust checks the previous rows, font identity and atlas epochs before
   moving any cached batches. A reversed scroll or resize rebuilds all rows.
3. Answer each request from `thurm_grid_supply` in order, starting with the
   request from `thurm_grid_begin`. Only requested rows cross the boundary.
   Each call borrows cells and UTF-8 clusters until it returns. Rust shapes
   the row, rasterizes missing glyphs and stores the resulting quads.
4. Call `thurm_grid_finish` after the last request. A missing row clears its
   slot and requests a retry. An incomplete frame cannot replace a finished
   one. Clear the cache on reset and free it when the pane goes away.

When typing changes a row, the shaper can look up printable ASCII in a
table for the active font and style. It checks each face against Core Text
on first use. Only Menlo and JetBrains Mono with default features qualify.
If a row contains a symbol or possible ligature, the shaper still checks
each complete style run separately. Core Text handles every unsupported
run. Recreate the row cache when fonts, size or feature settings change.

Rust applies local echo edits and clears the affected grapheme clusters on
a private copy of one row. It places fractional, peek and exposed edge rows
at their final coordinates before rounding. Partial scroll bands can draw a
cached row in both the ordinary and clipped passes.

Swift provides spans for the host quads and a list of borrowed image textures.
`thurm_plan_frame` combines them with the cached backgrounds, glyphs and
decorations in paint order. It returns exact counts for the Metal buffer and
draw segments. `thurm_pack_frame` checks the spans and textures, then writes
both outputs directly. Offsets and capacity count 64-byte quads. Only the
benchmark uses an intermediate buffer to compare packing costs.

Rust computes cursor strips, dim and bell layers, scans ordinary and peek-row
selections, builds padding quads and positions command rails, badges and fold
summaries. Swift supplies the dominant color and formatted labels. Rust shapes
label glyphs, collects selection and copy pulse spans and selects resize passes.

Before consuming a pending resize or asking for a drawable, call
`thurm_ring_begin`. If all three slots are busy, request the next frame and
return. For a frame with quads, call `thurm_ring_buffer` once. Each successful
begin requires one `thurm_ring_finish`. Pass the uncommitted command buffer
even for a clear-only pass. Pass null on every abandoned frame, including a
failed allocation or missing drawable. A completion block holds only the
slot flags, so freeing the renderer cannot invalidate the block.

The macOS cursor overlay uses a separate ring. Both trail draws and transparent
clears reserve a slot before asking for a drawable. A transaction-backed
layer also defers the draw while a previous submission is waiting to be
scheduled. A hidden overlay stays hidden until a new draw succeeds.
These checks avoid waiting on known work. A drawable request and scheduling
the current transaction can still block.

Swift retains texture ownership, pinning and cache invalidation.
Rust plans admission and eviction against pending reservations, protecting textures used in the current
draw. It uploads textures, downsamples bands and determines when the
renderer needs another frame. A draw consumes pending work and collects new requests. An
immediate redraw takes priority over an allocation retry. Repeated failures
back off from 250 ms to four seconds. A successful draw clears the backoff.
The Rust crate embeds the terminal and cursor preset shaders from
`src/pipelines/terminal.metal` and `src/pipelines/cursor.metal`.
Use `BuiltinLibrary::compile` from Rust or `thurm_metal_builtin_library`
from the host. Rebuild the Rust library after changing either shader.
Swift validates and translates user-supplied cursor shaders. It owns the
display link and wake timer, supplies the monotonic clock, and manages
the window, transactions and input.
The Apple build links the renderer through thurm-ffi. The existing thurm.h
contract stays intact.

## Apple bindings and unsafe calls

The generated `objc2` bindings cover the Core Text, Core Graphics and Metal
operations used here. No missing framework method required a custom selector.
`block2` supplies the copied completion block. The host owns its existing queue
and display link, so this path needs no Rust dispatch queue. The C declarations
under [include](include) describe the app's own data and ownership transfers.

| Resource | Owner and lifetime |
| --- | --- |
| Grid, clusters and Kitty pixels | The host copies grid data before unlocking. Each upload or downsample borrows pixels only while the matching image lock is held. A later band takes a new lock. |
| Fonts and glyphs | `thurm_rows_new` retains the device and four style fonts. The host frees the row handle once. A texture lookup borrows the current atlas. Retain it for encoding and invalidate old coordinates when its epoch changes. |
| Quads | Rust keeps grid batches inside the pane cache. Copy borrowed preview rows and labels before mutating the shaper. Release selection allocations with `thurm_selection_free`. |
| Metal objects | ARC consumes retained pipeline and library results. The caller takes ownership of a returned error or uploaded image texture once. Quad buffers belong to the ring. Use retaining command buffers so encoded resources survive until GPU completion. |
| Callbacks | The render thread alone mutates a ring. Its completion block owns just the atomic slot flags. A callback can run after the view, ring and cache have gone away. |

A non-null pointer alone cannot prove that Rust can borrow it. At the call
site, keep objects alive through the call, pass initialized and aligned
arrays of the stated length, and keep mutable output disjoint from all inputs.
[submit.rs](src/submit.rs) borrows 80 bytes of frame uniforms and copies the
128-byte cursor block around the unused SIMD3 lane. [pass.rs](src/pass.rs)
checks segment ranges and clamps clips to the actual target before encoding.
Use resources from a single Metal device and finish encoding before committing.

### Allocation limits

Each terminal owns at most three reusable quad buffers. Each buffer and the
previous-grid buffer used during a resize must fit the device's
`maxBufferLength`. A resize target can use up to 64 MiB. The Kitty cache
reserves pending bytes against its shared 128 MiB budget on iOS or 256 MiB
budget on macOS. A single image can take up to half that budget.

Each row can reuse up to 1,024 quad slots (64 KiB) across its three vectors.
A larger batch releases its storage when the row is rebuilt. Clearing the
pane cache drops all its batches.

Each glyph atlas holds up to 65,536 entries in a 1,024-pixel-wide texture.
Its height tops out at 4,096 pixels on iOS and 8,192 on macOS. The shaped-row
cache retains two generations. Each holds up to 4,096 rows and accounts
for up to 6 MiB of key and glyph data. These are individual resource limits.
A command buffer may keep replaced resources alive until completion.

### What can wait

An ordinary iOS draw queues presentation before commit. A Mac draw defers
if an earlier submission on the shared queue still needs scheduling. Once
admitted, the Mac draw commits and waits for its own command buffer to be
scheduled before presenting in the current Core Animation transaction.
This follows Apple's [transaction presentation sequence](https://developer.apple.com/documentation/quartzcore/cametallayer/presentswithtransaction).
Scheduling and GPU completion are different events.

A draw can still stall during scheduling or while Core Animation supplies
[a drawable](https://developer.apple.com/documentation/quartzcore/cametallayer/allowsnextdrawabletimeout).
The frame ring never waits for a slot. When iOS enters the background, the
host pauses drawing and drains the last committed buffer before suspension.
Returning to the foreground requests a new frame.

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

For a paired comparison of typing with default font features, use the
[macOS typing benchmark](../../macos/Benchmarks/README.md). It exercises
the verified glyph tables with plain text and styled prompts. The unit test
`bundled_jetbrains_mono_uses_verified_glyphs_for_typing` checks table use and
Core Text output without a timing threshold.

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
