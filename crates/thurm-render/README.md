# Experimental Apple terminal renderer

The macOS and iOS hosts use Swift by default. Build with the Rust renderer
enabled to test it. Set `THURM_RENDERER=swift` **before launch** to use the
reference renderer in the same binary. Restart to switch because cached
texture coordinates belong to one atlas. Neither choice changes the daemon
protocol or session storage.

## Reproduce on macOS

From the repository root on an Apple Silicon Mac with Xcode and Metal, run

```sh
cargo build --locked --release -p thurm-ffi --target aarch64-apple-darwin
export THURM_LIB_DIR="$PWD/target/aarch64-apple-darwin/release"
macos/test-rust-renderer.sh
MTL_DEBUG_LAYER=1 cargo test --locked -p thurm-render
```

The script builds with `THURM_RUST_RENDERER=1` and compares offscreen
pixel hashes from separate Swift and Rust processes. Keep the OS, GPU and
fonts constant. A missing fixture set or a pixel difference fails the run.
The same build flag works with the macOS package outside the script.

For iOS, rebuild the core framework with all the headers in this crate's
include directory exposed by CThurm after thurm.h. Compile both app and
test targets with `SWIFT_ACTIVE_COMPILATION_CONDITIONS=$(inherited) THURM_RUST_RENDERER`.
Run RustRendererTests twice, setting THURM_RENDERER to swift and rust in
the respective test actions. Compare hashes within each destination.

## Frame ownership

Swift captures the grid, computes dirty rows and passes borrowed cells,
UTF-8 clusters, metrics and colors through rows.h. Rust shapes and rasterizes
text, manages atlas epochs and returns arrays of quads. Swift copies them
before reusing the row handle, combines retained rows with overlays, and
supplies segment ranges and render targets to the Metal encoder. Keep the
row handle on one render thread. A busy three-buffer ring requests another
frame. A cancelled acquisition must be finished with a null command buffer.
Completion blocks capture only the shared slot flags.

Swift retains image admission, invalidation and retry policy. Rust uploads
textures and downsamples bands. Rust also determines when the renderer needs
another frame. A draw consumes pending work and collects new requests. An
immediate redraw takes priority over an allocation retry. Repeated failures
back off from 250 ms to four seconds. A successful draw clears the backoff.
Swift owns the display link and wake timer, supplies the monotonic clock and
shader sources, and manages the window, transactions and input.
The Apple build links the renderer through thurm-ffi. The existing thurm.h
contract stays intact.

## Rollout criteria

Hold macOS until live resize, input, accessibility, display changes and
sleep/wake pass alongside sustained frame-time and memory checks. Hold iOS
until physical iPhone and iPad tests cover rotation, external keyboards,
backgrounding, memory pressure and surface recreation. Test rollback with
a persistent daemon session on each platform. Keep the Swift path available
if any frame differs, resources grow without bound or latency regresses.

For a local timing sample, use an optimized test build and set
`THURM_RENDER_BENCH=1` for RustRendererTests/testDrawLatency. Disable Metal
validation for timing. Alternate process order and compare the distributions
for DENSE=0 (one row), 1 (fresh rows) and 2 (three repeating screens).
The test serializes through GPU completion. It excludes fixture generation
and readback and does not measure input-to-display latency or energy.
